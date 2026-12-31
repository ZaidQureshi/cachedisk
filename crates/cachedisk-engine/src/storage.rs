use crate::align::{BufPool, ALIGN};
use std::collections::HashMap;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, RwLock};
use std::time::Duration;

/// A device addressed in bytes, used from many threads at once. Offsets and lengths are multiples of
/// the sector size and within the size. Buffers may have any alignment; [`ALIGN`] is fastest.
pub trait Storage: Send + Sync {
    fn size(&self) -> u64;

    /// A power of two from 512 to 4096.
    fn sector_size(&self) -> u32;

    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()>;

    /// Later reads see the data when this returns, but it is durable only after [`Storage::flush`].
    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()>;

    fn flush(&self) -> io::Result<()>;

    /// Best effort: the range then reads as zeros or as its old contents.
    fn trim(&self, _off: u64, _len: u64) -> io::Result<()> {
        Ok(())
    }

    /// A new handle for reads made outside this object that see its writes, or `None` without a file
    /// behind it. On Windows it is opened anew, for unbuffered overlapped reads, so that it can have a
    /// completion port of its own; elsewhere it is a duplicate, in the same caching mode. Buffers,
    /// offsets and lengths of its reads must be aligned to 4 KiB.
    fn reader(&self) -> Option<io::Result<File>> {
        None
    }
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

fn check_range(dev: &impl Storage, off: u64, len: u64) -> io::Result<()> {
    let (sector, size) = (dev.sector_size() as u64, dev.size());
    if off % sector != 0 || len % sector != 0 {
        return Err(invalid(format!("I/O at {off} of {len} bytes is not aligned to {sector}-byte sectors")));
    }
    if off.checked_add(len).map_or(true, |end| end > size) {
        return Err(invalid(format!("I/O at {off} of {len} bytes is beyond the end ({size} bytes)")));
    }
    Ok(())
}

/// Make a [`MemStorage`] fail.
#[derive(Default)]
pub struct Faults {
    pub fail_reads: AtomicBool,
    pub fail_writes: AtomicBool,
    pub fail_flushes: AtomicBool,
    pub fail_trims: AtomicBool,
    /// Reads that overlap these bytes, `[start, end)`, fail.
    pub bad_range: Mutex<Option<(u64, u64)>>,
}

#[derive(Default)]
pub struct IoCounters {
    pub reads: AtomicU64,
    pub read_bytes: AtomicU64,
    pub writes: AtomicU64,
    pub write_bytes: AtomicU64,
    pub flushes: AtomicU64,
    pub trims: AtomicU64,
}

const CHUNK: u64 = 1 << 20;

/// What a power loss needs to know about the time since the last flush.
#[derive(Default)]
struct Volatile {
    log: Vec<(u64, Vec<u8>)>,
    /// The flushed contents of every sector written.
    durable: HashMap<u64, Vec<u8>>,
}

/// Sparse memory, allocated in 1 MiB chunks on first write, for tests and the RAM disk target. It can
/// inject faults, add latency, and simulate a write cache that a power loss empties.
pub struct MemStorage {
    size: u64,
    sector: u32,
    chunks: Vec<RwLock<Option<Box<[u8]>>>>,
    pub faults: Faults,
    pub io: IoCounters,
    delay_us: AtomicU64,
    volatile: Option<Mutex<Volatile>>,
}

impl MemStorage {
    pub fn new(size: u64, sector: u32) -> Self {
        assert!(sector.is_power_of_two() && (512..=4096).contains(&sector));
        assert_eq!(size % sector as u64, 0, "size must be a whole number of sectors");
        MemStorage {
            size,
            sector,
            chunks: (0..size.div_ceil(CHUNK)).map(|_| RwLock::default()).collect(),
            faults: Faults::default(),
            io: IoCounters::default(),
            delay_us: AtomicU64::new(0),
            volatile: None,
        }
    }

    pub fn with_volatile_cache(self) -> Self {
        Self { volatile: Some(Mutex::default()), ..self }
    }

    pub fn set_delay(&self, d: Duration) {
        self.delay_us.store(d.as_micros() as u64, Relaxed);
    }

    fn begin(&self, off: u64, len: usize, fail: &AtomicBool, what: &str) -> io::Result<()> {
        check_range(self, off, len as u64)?;
        let us = self.delay_us.load(Relaxed);
        if us > 0 {
            std::thread::sleep(Duration::from_micros(us));
        }
        injected(fail.load(Relaxed), what)
    }

    /// Calls `f` with the chunk, the offset in it and the range in the buffer of each piece.
    fn split(&self, off: u64, len: usize, mut f: impl FnMut(&RwLock<Option<Box<[u8]>>>, usize, Range<usize>)) {
        let mut pos = 0;
        while pos < len {
            let at = off + pos as u64;
            let in_chunk = (at % CHUNK) as usize;
            let n = (CHUNK as usize - in_chunk).min(len - pos);
            f(&self.chunks[(at / CHUNK) as usize], in_chunk, pos..pos + n);
            pos += n;
        }
    }

    fn raw_read(&self, off: u64, buf: &mut [u8]) {
        self.split(off, buf.len(), |chunk, at, r| match chunk.read().unwrap().as_deref() {
            Some(c) => buf[r.clone()].copy_from_slice(&c[at..at + r.len()]),
            None => buf[r].fill(0),
        });
    }

    fn raw_write(&self, off: u64, buf: &[u8]) {
        self.split(off, buf.len(), |chunk, at, r| {
            let mut c = chunk.write().unwrap();
            let c = c.get_or_insert_with(|| vec![0; CHUNK as usize].into());
            c[at..at + r.len()].copy_from_slice(&buf[r]);
        });
    }

    /// Applies a write, remembering the flushed contents of the sectors it covers when a volatile cache is
    /// simulated.
    fn tracked_write(&self, off: u64, buf: &[u8]) {
        let Some(v) = &self.volatile else { return self.raw_write(off, buf) };
        let mut v = v.lock().unwrap();
        let sector = self.sector as u64;
        for at in (off..off + buf.len() as u64).step_by(sector as usize) {
            v.durable.entry(at).or_insert_with(|| {
                let mut old = vec![0; sector as usize];
                self.raw_read(at, &mut old);
                old
            });
        }
        self.raw_write(off, buf);
        v.log.push((off, buf.to_vec()));
    }

    pub fn unflushed_writes(&self) -> usize {
        self.volatile.as_ref().map_or(0, |v| v.lock().unwrap().log.len())
    }

    /// Goes back to the flushed contents and calls `replay` for each write since the flush, in order.
    fn lose_power(&self, mut replay: impl FnMut(usize, u64, &[u8])) {
        let v = self.volatile.as_ref().expect("power_loss needs with_volatile_cache");
        let mut v = v.lock().unwrap();
        let Volatile { log, durable } = std::mem::take(&mut *v);
        for (at, old) in durable {
            self.raw_write(at, &old);
        }
        for (i, (off, data)) in log.iter().enumerate() {
            replay(i, *off, data);
        }
    }

    /// Of the writes since the last flush, only those for which `keep(index, offset, length)` is true
    /// survive. Needs [`MemStorage::with_volatile_cache`].
    pub fn power_loss(&self, mut keep: impl FnMut(usize, u64, usize) -> bool) {
        self.lose_power(|i, off, data| {
            if keep(i, off, data.len()) {
                self.raw_write(off, data);
            }
        });
    }

    /// Like [`MemStorage::power_loss`], but tears writes: `keep(index, offset)` decides on each sector.
    pub fn power_loss_torn(&self, mut keep: impl FnMut(usize, u64) -> bool) {
        self.lose_power(|i, off, data| {
            for (at, piece) in (off..).step_by(self.sector as usize).zip(data.chunks(self.sector as usize)) {
                if keep(i, at) {
                    self.raw_write(at, piece);
                }
            }
        });
    }
}

fn injected(fail: bool, what: &str) -> io::Result<()> {
    if fail {
        return Err(io::Error::other(format!("injected {what} failure")));
    }
    Ok(())
}

impl Storage for MemStorage {
    fn size(&self) -> u64 {
        self.size
    }

    fn sector_size(&self) -> u32 {
        self.sector
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let len = buf.len() as u64;
        self.begin(off, buf.len(), &self.faults.fail_reads, "read")?;
        let bad = *self.faults.bad_range.lock().unwrap();
        injected(bad.is_some_and(|(start, end)| off < end && start < off + len), "read")?;
        self.raw_read(off, buf);
        self.io.reads.fetch_add(1, Relaxed);
        self.io.read_bytes.fetch_add(len, Relaxed);
        Ok(())
    }

    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        self.begin(off, buf.len(), &self.faults.fail_writes, "write")?;
        self.tracked_write(off, buf);
        self.io.writes.fetch_add(1, Relaxed);
        self.io.write_bytes.fetch_add(buf.len() as u64, Relaxed);
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        injected(self.faults.fail_flushes.load(Relaxed), "flush")?;
        if let Some(v) = &self.volatile {
            *v.lock().unwrap() = Volatile::default();
        }
        self.io.flushes.fetch_add(1, Relaxed);
        Ok(())
    }

    fn trim(&self, off: u64, len: u64) -> io::Result<()> {
        check_range(self, off, len)?;
        injected(self.faults.fail_trims.load(Relaxed), "trim")?;
        self.io.trims.fetch_add(1, Relaxed);
        if self.volatile.is_some() {
            // Writes zeros, so that a power loss can undo it.
            let zeros = vec![0; CHUNK as usize];
            for at in (off..off + len).step_by(CHUNK as usize) {
                self.tracked_write(at, &zeros[..CHUNK.min(off + len - at) as usize]);
            }
            return Ok(());
        }
        self.split(off, len as usize, |chunk, at, r| {
            let mut c = chunk.write().unwrap();
            if r.len() as u64 == CHUNK {
                *c = None;
            } else if let Some(c) = c.as_deref_mut() {
                c[at..at + r.len()].fill(0);
            }
        });
        Ok(())
    }
}

/// A file or device opened with the platform's positional I/O.
///
/// On Windows, I/O on one synchronous handle is serialized by the I/O manager, so the file is either opened
/// several times, each request borrowing a handle ([`IoMode::Handles`]), or opened once for overlapped I/O,
/// where requests never wait for each other ([`IoMode::Overlapped`]).
pub struct FileStorage {
    io: Io,
    size: u64,
    sector: u32,
    /// Unbuffered I/O, which needs aligned buffers: others are copied through `bounce`.
    aligned: bool,
    bounce: BufPool,
    trim: TrimMode,
    flush: FlushMode,
}

/// How a [`FileStorage`] on Windows issues its I/O; the I/O manager serializes requests on one
/// synchronous handle. Elsewhere both modes use one descriptor, which never serializes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoMode {
    /// This many synchronous handles; each request borrows one.
    Handles(usize),
    /// One handle; each request waits for its own completion.
    Overlapped,
}

impl IoMode {
    /// Takes `handles` (for `default_handles`), `handles:N` with N from 1 to 64, or `overlapped`.
    pub fn parse(s: &str, default_handles: usize) -> Option<IoMode> {
        match s.trim() {
            "overlapped" => Some(IoMode::Overlapped),
            "handles" => Some(IoMode::Handles(default_handles)),
            s => {
                let n = s.strip_prefix("handles:")?.parse().ok()?;
                (1..=64).contains(&n).then_some(IoMode::Handles(n))
            }
        }
    }
}

impl fmt::Display for IoMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IoMode::Handles(n) => write!(f, "{n} synchronous handles"),
            IoMode::Overlapped => write!(f, "overlapped I/O"),
        }
    }
}

enum Io {
    Handles(Handles),
    #[cfg(windows)]
    Overlapped(crate::win::OverlappedFile),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrimMode {
    Ignore,
    #[cfg(windows)]
    Disk,
    #[cfg(target_os = "linux")]
    Discard,
    #[cfg(target_os = "macos")]
    Unmap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FlushMode {
    /// fdatasync, F_FULLFSYNC on macOS, FlushFileBuffers on Windows; on a Linux or Windows disk they
    /// flush the disk's cache too.
    Data,
    /// A macOS disk's own synchronize request: on a device node fsync does not reach the disk's cache
    /// and F_FULLFSYNC fails with ENOTTY.
    #[cfg(target_os = "macos")]
    Disk,
}

struct Handles {
    files: Vec<File>,
    free: Mutex<Vec<usize>>,
    returned: Condvar,
}

impl Handles {
    fn new(files: Vec<File>) -> Self {
        Handles { free: Mutex::new((0..files.len()).collect()), files, returned: Condvar::new() }
    }

    fn with<R>(&self, f: impl FnOnce(&File) -> R) -> R {
        if let [only] = &self.files[..] {
            return f(only);
        }
        let free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        let mut free = self.returned.wait_while(free, |free| free.is_empty()).unwrap_or_else(|e| e.into_inner());
        let i = free.pop().expect("a free handle");
        drop(free);
        let r = f(&self.files[i]);
        self.free.lock().unwrap_or_else(|e| e.into_inner()).push(i);
        self.returned.notify_one();
        r
    }
}

impl FileStorage {
    /// Opens an existing regular file for reading and writing. Its size must be a whole number of sectors.
    pub fn open(path: &Path, sector: u32) -> io::Result<Self> {
        let handles = if cfg!(windows) { 16 } else { 1 };
        let open = |_| OpenOptions::new().read(true).write(true).open(path);
        let files = (0..handles).map(open).collect::<io::Result<Vec<File>>>()?;
        let size = files[0].metadata()?.len();
        if !sector.is_power_of_two() || !(512..=4096).contains(&sector) || size % sector as u64 != 0 {
            let path = path.display();
            return Err(invalid(format!("{path}: size {size} is not a whole number of {sector}-byte sectors")));
        }
        Ok(Self::from_files(files, size, sector, false, TrimMode::Ignore))
    }

    /// `files` are all open on the same file or device; `aligned` says that they are unbuffered.
    pub(crate) fn from_files(files: Vec<File>, size: u64, sector: u32, aligned: bool, trim: TrimMode) -> Self {
        assert!(!files.is_empty());
        Self::with_io(Io::Handles(Handles::new(files)), size, sector, aligned, trim)
    }

    #[cfg(windows)]
    pub(crate) fn from_overlapped(
        file: crate::win::OverlappedFile,
        size: u64,
        sector: u32,
        aligned: bool,
        trim: TrimMode,
    ) -> Self {
        Self::with_io(Io::Overlapped(file), size, sector, aligned, trim)
    }

    fn with_io(io: Io, size: u64, sector: u32, aligned: bool, trim: TrimMode) -> Self {
        FileStorage { io, size, sector, aligned, bounce: BufPool::new(32, 16 << 20), trim, flush: FlushMode::Data }
    }

    /// Shares the open files: an exclusive open or a lock lasts until the last clone is closed.
    pub fn try_clone(&self) -> io::Result<Self> {
        let files = match &self.io {
            Io::Handles(h) => h.files.iter().map(File::try_clone).collect::<io::Result<_>>()?,
            #[cfg(windows)]
            Io::Overlapped(_) => {
                return Err(io::Error::new(io::ErrorKind::Unsupported, "a handle for overlapped I/O is not cloned"))
            }
        };
        Ok(Self::from_files(files, self.size, self.sector, self.aligned, self.trim).with_flush(self.flush))
    }

    pub(crate) fn with_flush(self, flush: FlushMode) -> Self {
        Self { flush, ..self }
    }

    fn pread(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        match &self.io {
            Io::Handles(h) => h.with(|f| pread(f, off, buf)),
            #[cfg(windows)]
            Io::Overlapped(f) => f.read_at(off, buf),
        }
    }

    fn pwrite(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        match &self.io {
            Io::Handles(h) => h.with(|f| pwrite(f, off, buf)),
            #[cfg(windows)]
            Io::Overlapped(f) => f.write_at(off, buf),
        }
    }

    fn misaligned(&self, buf: &[u8]) -> bool {
        self.aligned && buf.as_ptr() as usize % ALIGN != 0
    }

    pub fn create(path: &Path, size: u64, sector: u32) -> io::Result<Self> {
        OpenOptions::new().write(true).create_new(true).open(path)?.set_len(size)?;
        Self::open(path, sector)
    }
}

#[cfg(unix)]
fn pread(f: &File, off: u64, buf: &mut [u8]) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(f, buf, off)
}

#[cfg(unix)]
fn pwrite(f: &File, off: u64, buf: &[u8]) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, buf, off)
}

/// Repeats `step`, which does I/O from a position on, until `len` bytes are done; `end` is the error
/// for a step that does nothing.
#[cfg(windows)]
fn whole(len: usize, end: io::ErrorKind, mut step: impl FnMut(usize) -> io::Result<usize>) -> io::Result<()> {
    let mut done = 0;
    while done < len {
        match step(done) {
            Ok(0) => return Err(end.into()),
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn pread(f: &File, off: u64, buf: &mut [u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    whole(buf.len(), io::ErrorKind::UnexpectedEof, |at| f.seek_read(&mut buf[at..], off + at as u64))
}

#[cfg(windows)]
fn pwrite(f: &File, off: u64, buf: &[u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    whole(buf.len(), io::ErrorKind::WriteZero, |at| f.seek_write(&buf[at..], off + at as u64))
}

impl Storage for FileStorage {
    fn size(&self) -> u64 {
        self.size
    }

    fn sector_size(&self) -> u32 {
        self.sector
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        check_range(self, off, buf.len() as u64)?;
        if !self.misaligned(buf) {
            return self.pread(off, buf);
        }
        let mut t = self.bounce.get(buf.len());
        self.pread(off, &mut t)?;
        buf.copy_from_slice(&t);
        Ok(())
    }

    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        check_range(self, off, buf.len() as u64)?;
        if !self.misaligned(buf) {
            return self.pwrite(off, buf);
        }
        let mut t = self.bounce.get(buf.len());
        t.copy_from_slice(buf);
        self.pwrite(off, &t)
    }

    #[cfg(windows)]
    fn reader(&self) -> Option<io::Result<File>> {
        let f = match &self.io {
            Io::Handles(h) => &h.files[0],
            Io::Overlapped(f) => f.file(),
        };
        // An unbuffered reader would not see a buffered handle's writes, which sit in the system cache.
        self.aligned.then(|| crate::win::reopen_for_overlapped_reads(f))
    }

    #[cfg(not(windows))]
    fn reader(&self) -> Option<io::Result<File>> {
        let Io::Handles(h) = &self.io;
        Some(h.files[0].try_clone())
    }

    fn flush(&self) -> io::Result<()> {
        match (&self.io, self.flush) {
            (Io::Handles(h), FlushMode::Data) => h.files[0].sync_data(),
            #[cfg(target_os = "macos")]
            (Io::Handles(h), FlushMode::Disk) => crate::unix::synchronize(&h.files[0]),
            #[cfg(windows)]
            (Io::Overlapped(f), _) => f.flush(),
        }
    }

    fn trim(&self, off: u64, len: u64) -> io::Result<()> {
        check_range(self, off, len)?;
        match (&self.io, self.trim) {
            (_, TrimMode::Ignore) => Ok(()),
            #[cfg(windows)]
            (Io::Handles(h), TrimMode::Disk) => {
                h.with(|f| crate::win::trim_disk(&crate::win::Ioctl::Sync(f), off, len))
            }
            #[cfg(windows)]
            (Io::Overlapped(f), TrimMode::Disk) => crate::win::trim_disk(&crate::win::Ioctl::Overlapped(f), off, len),
            #[cfg(target_os = "linux")]
            (Io::Handles(h), TrimMode::Discard) => h.with(|f| crate::unix::discard(f, off, len)),
            #[cfg(target_os = "macos")]
            (Io::Handles(h), TrimMode::Unmap) => h.with(|f| crate::unix::unmap(f, off, len)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mem_storage_roundtrip_and_alignment() {
        let m = MemStorage::new(4 << 20, 4096);
        let data: Vec<u8> = (0..8192).map(|i| (i % 253) as u8).collect();
        m.write_at(CHUNK - 4096, &data).unwrap();
        let mut back = vec![0u8; 8192];
        m.read_at(CHUNK - 4096, &mut back).unwrap();
        assert_eq!(back, data);
        assert!(m.read_at(512, &mut back[..512]).is_err());
        assert!(m.read_at(4 << 20, &mut back[..4096]).is_err());
        m.trim(CHUNK - 4096, 8192).unwrap();
        m.read_at(CHUNK - 4096, &mut back).unwrap();
        assert!(back.iter().all(|&b| b == 0));
    }

    #[test]
    fn power_loss_drops_unflushed_writes() {
        let m = MemStorage::new(1 << 20, 512).with_volatile_cache();
        m.write_at(0, &[1u8; 1024]).unwrap();
        m.flush().unwrap();
        m.write_at(512, &[2u8; 1024]).unwrap(); // sectors 1 and 2
        m.write_at(1024, &[3u8; 512]).unwrap(); // sector 2
        assert_eq!(m.unflushed_writes(), 2);
        // Keep only the second write.
        m.power_loss(|i, _, _| i == 1);
        let mut b = vec![0u8; 1536];
        m.read_at(0, &mut b).unwrap();
        assert!(b[..1024].iter().all(|&x| x == 1), "sector 1 reverts to its flushed contents");
        assert!(b[1024..].iter().all(|&x| x == 3));
    }

    #[test]
    fn file_storage_roundtrip() {
        let dir = std::env::temp_dir().join(format!("cachedisk-fs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f.img");
        let _ = std::fs::remove_file(&p);
        let f = FileStorage::create(&p, 1 << 20, 4096).unwrap();
        assert_eq!(f.size(), 1 << 20);
        f.write_at(8192, &[9u8; 4096]).unwrap();
        let mut b = vec![0u8; 4096];
        f.read_at(8192, &mut b).unwrap();
        assert!(b.iter().all(|&x| x == 9));
        assert!(f.write_at(100, &b).is_err());
        f.flush().unwrap();
        // A clone shares the open file, and outlives the first handle.
        let c = f.try_clone().unwrap();
        assert_eq!((c.size(), c.sector_size()), (f.size(), f.sector_size()));
        drop(f);
        c.write_at(0, &[7u8; 4096]).unwrap();
        c.read_at(8192, &mut b).unwrap();
        assert!(b.iter().all(|&x| x == 9));
        c.flush().unwrap();
        drop(c);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
