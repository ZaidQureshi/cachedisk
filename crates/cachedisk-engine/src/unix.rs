//! Opens cache files and partitions so that their I/O bypasses the page cache, which would only hold a
//! second copy of what the engine reads.

use crate::align::AlignedBuf;
#[cfg(target_os = "macos")]
use crate::storage::FlushMode;
use crate::storage::{FileStorage, TrimMode};
use std::ffi::c_ulong;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, FileTypeExt, OpenOptionsExt};
use std::path::Path;

/// Suits direct I/O on any device with sectors up to 4 KiB.
const SECTOR: u32 = 4096;

const LINUX: bool = cfg!(target_os = "linux");
const MACOS: bool = cfg!(target_os = "macos");

const EBUSY: i32 = 16;
const EINVAL: i32 = 22;
const EWOULDBLOCK: i32 = if LINUX { 11 } else { 35 };

const O_EXCL: i32 = 0o200;
/// The flag is Linux's and differs by architecture.
const O_DIRECT: Option<i32> = if !LINUX {
    None
} else if cfg!(any(target_arch = "aarch64", target_arch = "arm")) {
    Some(0o200_000)
} else if cfg!(any(target_arch = "x86_64", target_arch = "x86", target_arch = "riscv64")) {
    Some(0o40_000)
} else {
    None
};
const CAN_DIRECT: bool = MACOS || O_DIRECT.is_some();

extern "C" {
    fn ioctl(fd: i32, request: c_ulong, ...) -> i32;
    #[cfg(target_os = "linux")]
    fn fallocate(fd: i32, mode: i32, offset: i64, len: i64) -> i32;
    #[cfg(target_os = "linux")]
    fn fstatfs(fd: i32, buf: *mut u8) -> i32;
    #[cfg(target_os = "macos")]
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Allocation {
    Preallocated,
    Sparse,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CacheIo {
    Direct,
    /// Through the page cache, and why.
    Buffered(String),
}

pub fn is_block_device(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.file_type().is_block_device())
}

/// A block device or, on macOS, also its raw node, a character device.
pub fn is_disk_device(path: &Path) -> bool {
    is_block_device(path) || (MACOS && std::fs::metadata(path).is_ok_and(|m| m.file_type().is_char_device()))
}

fn unsupported(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, msg)
}

fn in_use(path: &Path, how: &str, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{} is in use (mounted, or {how}): {e}", path.display()))
}

/// 0 is success for every call made here.
fn check(result: i32) -> io::Result<()> {
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn ioctl_ptr<T>(f: &File, request: c_ulong, arg: &mut T) -> io::Result<()> {
    // SAFETY: the callers pass the argument type of the request.
    check(unsafe { ioctl(f.as_raw_fd(), request, arg as *mut T) })
}

/// The size of the block device open as `f`, and its logical sector size.
pub fn block_device_size(f: &File) -> io::Result<(u64, u32)> {
    #[cfg(target_os = "linux")]
    {
        const BLKSSZGET: c_ulong = 0x1268;
        const BLKGETSIZE64: c_ulong = 0x8008_1272;
        let (mut size, mut sector) = (0u64, 0i32);
        ioctl_ptr(f, BLKGETSIZE64, &mut size)?;
        ioctl_ptr(f, BLKSSZGET, &mut sector)?;
        Ok((size, sector as u32))
    }
    #[cfg(target_os = "macos")]
    {
        const DKIOCGETBLOCKSIZE: c_ulong = 0x4004_6418;
        const DKIOCGETBLOCKCOUNT: c_ulong = 0x4008_6419;
        let (mut sector, mut count) = (0u32, 0u64);
        ioctl_ptr(f, DKIOCGETBLOCKSIZE, &mut sector)?;
        ioctl_ptr(f, DKIOCGETBLOCKCOUNT, &mut count)?;
        Ok((count * sector as u64, sector))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = f;
        Err(unsupported("block devices as caches work on Linux and macOS only".into()))
    }
}

/// Flushes a macOS disk's cache, which fsync does not do on a device.
#[cfg(target_os = "macos")]
pub(crate) fn synchronize(f: &File) -> io::Result<()> {
    const DKIOCSYNCHRONIZE: c_ulong = 0x8018_6416;
    // dk_synchronize_t: offset and length (0: the whole device), options (0: a flush, not only a
    // barrier), reserved.
    ioctl_ptr(f, DKIOCSYNCHRONIZE, &mut [0u8; 24])
}

#[cfg(target_os = "linux")]
pub(crate) fn discard(f: &File, off: u64, len: u64) -> io::Result<()> {
    const BLKDISCARD: c_ulong = 0x1277;
    ioctl_ptr(f, BLKDISCARD, &mut [off, len])
}

#[cfg(target_os = "macos")]
pub(crate) fn unmap(f: &File, off: u64, len: u64) -> io::Result<()> {
    const DKIOCUNMAP: c_ulong = 0x8010_641f;
    let mut extent = [off, len];
    // dk_unmap_t: a pointer to the extents, their count (u32), options (u32).
    let mut req = [0u8; 16];
    req[..8].copy_from_slice(&(extent.as_mut_ptr() as u64).to_ne_bytes());
    req[8..12].copy_from_slice(&1u32.to_ne_bytes());
    ioctl_ptr(f, DKIOCUNMAP, &mut req)
}

#[cfg(target_os = "macos")]
pub fn is_solid_state(f: &File) -> Option<bool> {
    const DKIOCISSOLIDSTATE: c_ulong = 0x4004_644f;
    let mut solid = 0u32;
    ioctl_ptr(f, DKIOCISSOLIDSTATE, &mut solid).ok()?;
    Some(solid != 0)
}

/// Where a macOS partition starts on its disk, in bytes.
#[cfg(target_os = "macos")]
pub fn partition_base(f: &File) -> io::Result<u64> {
    const DKIOCGETBASE: c_ulong = 0x4008_6449;
    let mut base = 0u64;
    ioctl_ptr(f, DKIOCGETBASE, &mut base)?;
    Ok(base)
}

fn open_rw(path: &Path, flags: i32) -> io::Result<File> {
    OpenOptions::new().read(true).write(true).custom_flags(flags).open(path)
}

/// Keeps a macOS file's I/O out of the buffer cache; Linux does that with [`O_DIRECT`] at open.
fn no_cache(f: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        const F_NOCACHE: i32 = 48;
        // SAFETY: fcntl on an open descriptor with an integer argument.
        check(unsafe { fcntl(f.as_raw_fd(), F_NOCACHE, 1) })?;
    }
    let _ = f;
    Ok(())
}

pub struct Partition {
    pub storage: FileStorage,
    pub sector: u32,
    pub direct: bool,
    /// macOS: where the partition starts on its disk, in bytes.
    pub base: Option<u64>,
}

/// Opens a partition for a drive's data and claims it: with an exclusive open on Linux, which the
/// kernel also refuses while it is mounted, and an exclusive lock on macOS, which keeps out readers
/// too. `trim` passes trims on as discards.
pub fn open_partition(path: &Path, trim: bool) -> io::Result<Partition> {
    // macOS. Non-blocking, to take the lock at once or not at all, and left so: the disk driver ignores
    // it for I/O and refuses F_SETFL with ENOTTY.
    const O_EXLOCK: i32 = 0x20;
    const O_NONBLOCK: i32 = 0x4;
    let flags = if LINUX { O_DIRECT.unwrap_or(0) | O_EXCL } else { O_EXLOCK | O_NONBLOCK };
    if !LINUX && !MACOS {
        return Err(unsupported("disk partitions work on Linux and macOS here".into()));
    }
    let f = open_rw(path, flags).map_err(|e| match e.raw_os_error() {
        Some(EBUSY | EWOULDBLOCK) => in_use(path, "open in another program", e),
        _ => e,
    })?;
    no_cache(&f)?;
    let (size, sector) = block_device_size(&f)?;
    if !sector.is_power_of_two() || !(512..=SECTOR).contains(&sector) {
        let path = path.display();
        return Err(unsupported(format!("{path} has {sector}-byte sectors; 512 to {SECTOR} are supported")));
    }
    #[cfg(target_os = "macos")]
    let base = Some(partition_base(&f)?);
    #[cfg(not(target_os = "macos"))]
    let base = None;
    let trim = match trim {
        #[cfg(target_os = "linux")]
        true => TrimMode::Discard,
        #[cfg(target_os = "macos")]
        true => TrimMode::Unmap,
        _ => TrimMode::Ignore,
    };
    let storage = FileStorage::from_files(vec![f], size - size % sector as u64, sector, CAN_DIRECT, trim);
    #[cfg(target_os = "macos")]
    let storage = storage.with_flush(FlushMode::Disk);
    Ok(Partition { storage, sector, direct: CAN_DIRECT, base })
}

/// Linux claims a block device, so that it cannot be mounted meanwhile.
fn open_cache(path: &Path, direct: bool, block: bool) -> io::Result<File> {
    let claim = if block && LINUX { O_EXCL } else { 0 };
    let cache = if direct { O_DIRECT.unwrap_or(0) } else { 0 };
    let f = open_rw(path, claim | cache)?;
    if direct {
        no_cache(&f)?;
    }
    Ok(f)
}

/// Opens the cache file or partition, with buffered I/O if the file system refuses direct I/O.
pub fn open_cache_file(path: &Path) -> io::Result<(FileStorage, CacheIo)> {
    let block = is_disk_device(path);
    let buffered = |why: &str, e: io::Error| -> io::Result<_> {
        Ok((open_cache(path, false, block)?, CacheIo::Buffered(format!("{why}: {e}"))))
    };
    let refused = |e: &io::Error| CAN_DIRECT && e.raw_os_error() == Some(EINVAL);
    let (f, io) = match open_cache(path, CAN_DIRECT, block) {
        Ok(f) if !CAN_DIRECT => (f, CacheIo::Buffered("this platform has no direct I/O here".into())),
        // Some file systems accept O_DIRECT at open and refuse it at the first I/O.
        Ok(f) => match f.read_at(&mut AlignedBuf::zeroed(SECTOR as usize), 0) {
            Ok(_) => (f, CacheIo::Direct),
            Err(e) if refused(&e) => {
                drop(f); // its claim would keep the device from being opened again
                buffered("direct reads fail", e)?
            }
            Err(e) => return Err(e),
        },
        Err(e) if refused(&e) => buffered("the file system refuses direct I/O", e)?,
        Err(e) if block && e.raw_os_error() == Some(EBUSY) => {
            return Err(in_use(path, "claimed by another program", e))
        }
        Err(e) => return Err(e),
    };
    let size = if block {
        let (size, sector) = block_device_size(&f)?;
        if sector > SECTOR {
            let path = path.display();
            return Err(unsupported(format!("{path} has {sector}-byte sectors; at most {SECTOR} are supported")));
        }
        size
    } else {
        f.metadata()?.len()
    };
    let size = size - size % SECTOR as u64;
    let storage = FileStorage::from_files(vec![f], size, SECTOR, io == CacheIo::Direct, TrimMode::Ignore);
    #[cfg(target_os = "macos")]
    let storage = if block { storage.with_flush(FlushMode::Disk) } else { storage };
    Ok((storage, io))
}

/// Creates a cache file of `size` bytes, whole 4 KiB, that only its owner can read, with its space
/// reserved where the file system can.
pub fn create_cache_file(path: &Path, size: u64) -> io::Result<Allocation> {
    if size % SECTOR as u64 != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the cache file size must be a multiple of 4 KiB"));
    }
    let file = OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(path)?;
    let fill = || {
        #[cfg(target_os = "linux")]
        no_cow_on_btrfs(&file);
        let allocation = preallocate(&file, size)?;
        file.set_len(size)?;
        file.sync_all()?;
        // The new name must survive a power loss too.
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            File::open(dir)?.sync_all()?;
        }
        Ok(allocation)
    };
    let result = fill();
    if result.is_err() {
        let _ = std::fs::remove_file(path);
    }
    result
}

fn preallocate(f: &File, size: u64) -> io::Result<Allocation> {
    #[cfg(target_os = "linux")]
    {
        const ENOSYS: i32 = 38;
        const EOPNOTSUPP: i32 = 95;
        // SAFETY: fallocate on an open descriptor.
        match check(unsafe { fallocate(f.as_raw_fd(), 0, 0, size as i64) }) {
            Err(e) if matches!(e.raw_os_error(), Some(EOPNOTSUPP | ENOSYS)) => Ok(Allocation::Sparse),
            r => r.map(|()| Allocation::Preallocated),
        }
    }
    #[cfg(target_os = "macos")]
    {
        /// fstore_t
        #[repr(C)]
        struct FStore {
            flags: u32,
            posmode: i32,
            offset: i64,
            length: i64,
            bytesalloc: i64,
        }
        const F_PREALLOCATE: i32 = 42;
        const F_ALLOCATECONTIG: u32 = 0x2;
        const F_ALLOCATEALL: u32 = 0x4;
        const F_PEOFPOSMODE: i32 = 3;
        const ENOTSUP: i32 = 45;
        let reserve = |flags| {
            let mut st = FStore { flags, posmode: F_PEOFPOSMODE, offset: 0, length: size as i64, bytesalloc: 0 };
            // SAFETY: F_PREALLOCATE reads and writes one fstore_t.
            check(unsafe { fcntl(f.as_raw_fd(), F_PREALLOCATE, &mut st as *mut FStore) })
        };
        match reserve(F_ALLOCATECONTIG | F_ALLOCATEALL).or_else(|_| reserve(F_ALLOCATEALL)) {
            Err(e) if e.raw_os_error() == Some(ENOTSUP) => Ok(Allocation::Sparse),
            r => r.map(|()| Allocation::Preallocated),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (f, size);
        Ok(Allocation::Sparse)
    }
}

/// Turns copy-on-write off on btrfs, best effort: rewriting slots in place would fragment the file and
/// checksum every block. btrfs allows it only while the file is empty.
#[cfg(target_os = "linux")]
fn no_cow_on_btrfs(f: &File) {
    const BTRFS_SUPER_MAGIC: u64 = 0x9123_683e;
    const FS_IOC_GETFLAGS: c_ulong = 0x8008_6601;
    const FS_IOC_SETFLAGS: c_ulong = 0x4008_6602;
    const FS_NOCOW_FL: i32 = 0x0080_0000;
    // struct statfs starts with f_type, a long on every 64-bit Linux.
    let mut st = [0u64; 32];
    // SAFETY: the buffer is larger than struct statfs on every Linux.
    let known = check(unsafe { fstatfs(f.as_raw_fd(), st.as_mut_ptr().cast()) });
    let mut flags = 0i32;
    if known.is_ok() && st[0] == BTRFS_SUPER_MAGIC && ioctl_ptr(f, FS_IOC_GETFLAGS, &mut flags).is_ok() {
        flags |= FS_NOCOW_FL;
        let _ = ioctl_ptr(f, FS_IOC_SETFLAGS, &mut flags);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Storage;

    #[test]
    fn a_cache_file_is_created_private_and_opened() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("cachedisk-unix-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("cache.bin");
        let _ = std::fs::remove_file(&p);
        let alloc = create_cache_file(&p, 8 << 20).unwrap();
        let meta = std::fs::metadata(&p).unwrap();
        assert_eq!(meta.len(), 8 << 20);
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert!(create_cache_file(&p, 8 << 20).is_err(), "an existing file is never replaced");
        assert!(create_cache_file(&dir.join("odd.bin"), 4097).is_err());
        assert!(!dir.join("odd.bin").exists());

        let (f, io) = open_cache_file(&p).unwrap();
        eprintln!("allocation {alloc:?}, I/O {io:?}");
        assert_eq!(f.size(), 8 << 20);
        assert_eq!(f.sector_size(), 4096);
        // Unaligned buffers are copied through aligned ones.
        let data: Vec<u8> = (0..12288).map(|i| (i % 249) as u8).collect();
        f.write_at(4096, &data[..8192]).unwrap();
        let mut back = vec![0u8; 8192 + 1];
        f.read_at(4096, &mut back[1..]).unwrap();
        assert!(back[1..] == data[..8192]);
        assert!(f.write_at(100, &data[..4096]).is_err());
        f.flush().unwrap();
        drop(f);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_regular_file_is_not_a_block_device() {
        assert!(!is_block_device(&std::env::current_exe().unwrap()));
        assert!(!is_block_device(Path::new("/no/such/file")));
    }
}
