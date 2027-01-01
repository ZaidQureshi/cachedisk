//! Asynchronous reads of one file whose completions one thread collects,
//! for the direct reads of a connection (see `DirectRead`), and for those
//! of the NBD server on Linux.
//!
//! On Windows the file is bound to an I/O completion port of its own: a read
//! is an overlapped `ReadFile`, and the connection's writer thread sleeps in
//! `GetQueuedCompletionStatusEx` until a read completes or someone wakes it.
//! On Linux an io_uring of its own does the same: the thread that starts a
//! read hands it to the kernel, and the collecting thread sleeps in
//! `io_uring_enter` until one completes. Where io_uring is missing or not
//! allowed (before Linux 5.11, or in a container that forbids it), and on
//! other systems, a few shared helper threads make the reads with `pread`,
//! so the same logic runs, and is tested, on every platform.

use crate::lock;
use std::fs::File;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// A read that ended, or one that never started.
pub struct Done {
    /// As given to [`Aio::read`] or [`Aio::fail`].
    pub token: usize,
    pub result: io::Result<()>,
}

/// What makes the reads for an [`Aio`], which counts them.
trait Backend: Send + Sync {
    /// See [`Aio::read_later`].
    unsafe fn start(&self, token: usize, off: u64, buf: *mut u8, len: usize) -> io::Result<()>;

    fn submit(&self) {}

    /// Ends the sleep of a `collect`, or keeps the next one from sleeping.
    fn wake(&self);

    /// Adds the reads that have ended to `out`. With `sleep`, waits until there is one, a wake, or the
    /// timeout in it.
    fn collect(&self, out: &mut Vec<Done>, sleep: Option<Option<Duration>>);

    /// Nothing where reads of a local file cannot be cancelled: they end on their own.
    fn cancel(&self) {}
}

pub struct Aio {
    backend: Box<dyn Backend>,
    capacity: usize,
    kernel_async: bool,
    failed: Mutex<Vec<Done>>,
    /// Reads started and failures reported, but not handed out yet.
    outstanding: AtomicUsize,
}

impl Aio {
    /// `file` must be open for overlapped I/O and not bound to a completion port.
    #[cfg(windows)]
    pub fn new(file: File) -> io::Result<Aio> {
        Ok(Aio::over(win::Port::new(file)?, usize::MAX, true))
    }

    #[cfg(not(windows))]
    pub fn new(file: File) -> io::Result<Aio> {
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        match uring::Aio::new(file.try_clone()?) {
            Ok(ring) => {
                let capacity = ring.capacity;
                return Ok(Aio::over(ring, capacity, true));
            }
            Err(e) => crate::debug!("io_uring is not available, helper threads make the reads: {e}"),
        }
        Aio::with_threads(file)
    }

    #[cfg(not(windows))]
    pub fn with_threads(file: File) -> io::Result<Aio> {
        Ok(Aio::over(threads::Threads::new(file), usize::MAX, false))
    }

    fn over(backend: impl Backend + 'static, capacity: usize, kernel_async: bool) -> Aio {
        let (failed, outstanding) = (Mutex::default(), AtomicUsize::new(0));
        Aio { backend: Box::new(backend), capacity, kernel_async, failed, outstanding }
    }

    /// Whether the kernel makes the reads, with no thread of ours in between.
    pub fn kernel_async(&self) -> bool {
        self.kernel_async
    }

    /// Starts reading `len` bytes at `off` into `buf`. After an error no completion comes.
    ///
    /// # Safety
    ///
    /// `buf` must stay valid for `len` bytes, and untouched, until [`Aio::poll`] or [`Aio::wait`] has
    /// handed out the completion.
    pub unsafe fn read(&self, token: usize, off: u64, buf: *mut u8, len: usize) -> io::Result<()> {
        self.read_later(token, off, buf, len)?;
        self.submit();
        Ok(())
    }

    /// Like [`Aio::read`], but may leave the start to the next [`Aio::submit`], so that one system call
    /// starts many reads.
    ///
    /// # Safety
    ///
    /// As for [`Aio::read`].
    pub unsafe fn read_later(&self, token: usize, off: u64, buf: *mut u8, len: usize) -> io::Result<()> {
        if self.room() == 0 {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "too many reads in flight"));
        }
        self.outstanding.fetch_add(1, Ordering::AcqRel);
        let started = self.backend.start(token, off, buf, len);
        if started.is_err() {
            self.outstanding.fetch_sub(1, Ordering::AcqRel);
        }
        started
    }

    pub fn submit(&self) {
        self.backend.submit();
    }

    /// Reports a read that never started as a failed one.
    pub fn fail(&self, token: usize, e: io::Error) {
        self.outstanding.fetch_add(1, Ordering::AcqRel);
        lock(&self.failed).push(Done { token, result: Err(e) });
        self.wake();
    }

    /// Ends an [`Aio::wait`], or makes the next one return at once.
    pub fn wake(&self) {
        self.backend.wake();
    }

    /// Adds the reads that have ended to `out`.
    pub fn poll(&self, out: &mut Vec<Done>) {
        self.collect(out, None);
    }

    /// Adds the reads that have ended to `out`, waiting for one, a wake or the timeout. May add none.
    pub fn wait(&self, out: &mut Vec<Done>, timeout: Option<Duration>) {
        self.collect(out, Some(timeout));
    }

    /// Waits with `sleep`, which holds the timeout.
    pub(crate) fn collect(&self, out: &mut Vec<Done>, sleep: Option<Option<Duration>>) {
        let before = out.len();
        self.backend.collect(out, sleep);
        // After the backend took the wake that came with them.
        out.append(&mut lock(&self.failed));
        self.outstanding.fetch_sub(out.len() - before, Ordering::AcqRel);
    }

    /// Asks the reads in flight to end soon; each still completes.
    pub fn cancel(&self) {
        self.backend.cancel();
    }

    /// Reads started and failures reported, but not handed out yet.
    pub fn outstanding(&self) -> usize {
        self.outstanding.load(Ordering::Acquire)
    }

    /// How many more reads may start now.
    pub fn room(&self) -> usize {
        self.capacity.saturating_sub(self.outstanding())
    }
}

impl Drop for Aio {
    fn drop(&mut self) {
        debug_assert_eq!(self.outstanding(), 0, "direct reads still in flight");
    }
}

#[cfg(any(windows, all(target_os = "linux", target_pointer_width = "64")))]
fn short_read(n: usize, len: usize) -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, format!("read {n} of {len} bytes"))
}

/// Keeps a wait that fails at once from spinning.
#[cfg(any(windows, all(target_os = "linux", target_pointer_width = "64")))]
fn wait_failed(e: io::Error) {
    crate::warn!("waiting for direct reads failed: {e}");
    std::thread::sleep(Duration::from_millis(1));
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::ptr::null_mut;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: *mut c_void,
    }

    /// OVERLAPPED_ENTRY.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Entry {
        key: usize,
        overlapped: *mut Overlapped,
        internal: usize,
        bytes: u32,
    }

    /// One read in flight. The OVERLAPPED comes first, so that a completion's pointer is the Op's.
    #[repr(C)]
    struct Op {
        ov: Overlapped,
        token: usize,
        len: u32,
    }

    const KEY_READ: usize = 1;
    const KEY_WAKE: usize = 2;
    const INFINITE: u32 = u32::MAX;
    const WAIT_TIMEOUT: i32 = 258;
    const ERROR_IO_PENDING: i32 = 997;
    const BATCH: usize = 64;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateIoCompletionPort(file: *mut c_void, existing: *mut c_void, key: usize, threads: u32) -> *mut c_void;
        fn GetQueuedCompletionStatusEx(
            port: *mut c_void,
            entries: *mut Entry,
            count: u32,
            removed: *mut u32,
            timeout_ms: u32,
            alertable: i32,
        ) -> i32;
        fn PostQueuedCompletionStatus(port: *mut c_void, bytes: u32, key: usize, ov: *mut Overlapped) -> i32;
        fn ReadFile(file: *mut c_void, buf: *mut c_void, len: u32, read: *mut u32, ov: *mut Overlapped) -> i32;
        fn GetOverlappedResult(file: *mut c_void, ov: *const Overlapped, done: *mut u32, wait: i32) -> i32;
        fn CancelIoEx(file: *mut c_void, ov: *mut Overlapped) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    /// A completion port of the file's own.
    pub struct Port {
        port: *mut c_void,
        file: File,
    }

    // SAFETY: any thread may use a completion port and a file handle.
    unsafe impl Send for Port {}
    unsafe impl Sync for Port {}

    impl Port {
        pub fn new(file: File) -> io::Result<Port> {
            // SAFETY: INVALID_HANDLE_VALUE asks for a new port.
            let port = unsafe { CreateIoCompletionPort(-1isize as *mut c_void, null_mut(), 0, 1) };
            if port.is_null() {
                return Err(io::Error::last_os_error());
            }
            let this = Port { port, file };
            // SAFETY: both handles are valid.
            if unsafe { CreateIoCompletionPort(this.file.as_raw_handle(), port, KEY_READ, 0) }.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(this)
        }

        fn result(&self, op: &Op) -> io::Result<()> {
            let mut n = 0;
            // SAFETY: the read has completed; this only looks at its status.
            if unsafe { GetOverlappedResult(self.file.as_raw_handle(), &op.ov, &mut n, 0) } == 0 {
                return Err(io::Error::last_os_error());
            }
            if n != op.len {
                return Err(short_read(n as usize, op.len as usize));
            }
            Ok(())
        }
    }

    impl Backend for Port {
        unsafe fn start(&self, token: usize, off: u64, buf: *mut u8, len: usize) -> io::Result<()> {
            let len = u32::try_from(len).map_err(|_| io::Error::other("read too large"))?;
            let (offset, offset_high) = (off as u32, (off >> 32) as u32);
            let ov = Overlapped { internal: 0, internal_high: 0, offset, offset_high, event: null_mut() };
            let op = Box::into_raw(Box::new(Op { ov, token, len }));
            // SAFETY: the caller keeps `buf` valid, and the Op lives until its completion is dequeued. A read
            // that ends at once queues one too, as the file has no FILE_SKIP_COMPLETION_PORT_ON_SUCCESS.
            if ReadFile(self.file.as_raw_handle(), buf.cast(), len, null_mut(), op.cast()) == 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(ERROR_IO_PENDING) {
                    // It did not start, so nothing is queued for it.
                    drop(Box::from_raw(op));
                    return Err(e);
                }
            }
            Ok(())
        }

        fn wake(&self) {
            // SAFETY: a valid port, and a packet without an OVERLAPPED.
            unsafe { PostQueuedCompletionStatus(self.port, 0, KEY_WAKE, null_mut()) };
        }

        fn collect(&self, out: &mut Vec<Done>, sleep: Option<Option<Duration>>) {
            let ms = |timeout: Duration| timeout.as_millis().min(INFINITE as u128 - 1) as u32;
            let timeout_ms = sleep.map_or(0, |timeout| timeout.map_or(INFINITE, ms));
            let mut entries = [Entry { key: 0, overlapped: null_mut(), internal: 0, bytes: 0 }; BATCH];
            let mut n = 0;
            // SAFETY: a valid port, and room for BATCH entries.
            let ok = unsafe {
                GetQueuedCompletionStatusEx(self.port, entries.as_mut_ptr(), BATCH as u32, &mut n, timeout_ms, 0)
            };
            if ok == 0 {
                let e = io::Error::last_os_error();
                if timeout_ms != 0 && e.raw_os_error() != Some(WAIT_TIMEOUT) {
                    wait_failed(e);
                }
                return;
            }
            for e in &entries[..n as usize] {
                if e.key != KEY_READ || e.overlapped.is_null() {
                    continue; // a wake
                }
                // SAFETY: every read's OVERLAPPED is that of an Op leaked by `start`, and completes once.
                let op = unsafe { Box::from_raw(e.overlapped.cast::<Op>()) };
                let result = if e.internal == 0 && e.bytes == op.len { Ok(()) } else { self.result(&op) };
                out.push(Done { token: op.token, result });
            }
        }

        fn cancel(&self) {
            // SAFETY: a valid handle; NULL stands for every read on it.
            unsafe { CancelIoEx(self.file.as_raw_handle(), null_mut()) };
        }
    }

    impl Drop for Port {
        fn drop(&mut self) {
            // SAFETY: the port is ours; the file closes after it.
            unsafe { CloseHandle(self.port) };
        }
    }
}

#[cfg(not(windows))]
mod threads {
    use super::*;
    use crate::exec::Pool;
    use std::os::unix::fs::FileExt;
    use std::sync::atomic::AtomicPtr;
    use std::sync::{Arc, Condvar, OnceLock, PoisonError};

    /// Reads made with `pread` by threads that all connections share.
    pub struct Threads(Arc<Shared>);

    struct Shared {
        file: File,
        state: Mutex<State>,
        changed: Condvar,
    }

    #[derive(Default)]
    struct State {
        done: Vec<Done>,
        woken: bool,
    }

    impl Threads {
        pub fn new(file: File) -> Threads {
            Threads(Arc::new(Shared { file, state: Mutex::default(), changed: Condvar::new() }))
        }
    }

    impl Backend for Threads {
        unsafe fn start(&self, token: usize, off: u64, buf: *mut u8, len: usize) -> io::Result<()> {
            static POOL: OnceLock<Pool> = OnceLock::new();
            let shared = self.0.clone();
            let buf = AtomicPtr::new(buf); // only because a plain pointer is not Send
            POOL.get_or_init(|| Pool::new(8, "iscsi-aio")).spawn(move || {
                // SAFETY: the caller keeps the buffer valid until the completion pushed below is handed out.
                let buf = unsafe { std::slice::from_raw_parts_mut(buf.into_inner(), len) };
                let result = shared.file.read_exact_at(buf, off);
                lock(&shared.state).done.push(Done { token, result });
                shared.changed.notify_one();
            });
            Ok(())
        }

        fn wake(&self) {
            lock(&self.0.state).woken = true;
            self.0.changed.notify_one();
        }

        fn collect(&self, out: &mut Vec<Done>, sleep: Option<Option<Duration>>) {
            let Shared { state, changed, .. } = &*self.0;
            let idle = |s: &mut State| s.done.is_empty() && !s.woken;
            let mut st = lock(state);
            st = match sleep {
                None => st,
                Some(None) => changed.wait_while(st, idle).unwrap_or_else(PoisonError::into_inner),
                Some(Some(t)) => changed.wait_timeout_while(st, t, idle).unwrap_or_else(PoisonError::into_inner).0,
            };
            st.woken = false;
            out.append(&mut st.done);
        }
    }
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
mod uring {
    //! io_uring wants one producer and one consumer, so one lock serializes the starting of reads and
    //! another the taking of completions. A wake is a no-op entry, whose completion ends the sleep.

    use super::*;
    use std::ffi::c_void;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::ptr::null_mut;
    use std::sync::atomic::{AtomicBool, AtomicU32};

    // The same on every architecture.
    const SYS_IO_URING_SETUP: i64 = 425;
    const SYS_IO_URING_ENTER: i64 = 426;

    const OP_NOP: u8 = 0;
    const OP_READV: u8 = 1;
    const SETUP_CQSIZE: u32 = 1 << 3;
    const SETUP_CLAMP: u32 = 1 << 4;
    const FEAT_SINGLE_MMAP: u32 = 1 << 0;
    const FEAT_NODROP: u32 = 1 << 1;
    const FEAT_EXT_ARG: u32 = 1 << 8;
    const ENTER_GETEVENTS: i64 = 1 << 0;
    const ENTER_EXT_ARG: i64 = 1 << 3;
    const OFF_RINGS: i64 = 0;
    const OFF_SQES: i64 = 0x1000_0000;

    const PROT_READ: i32 = 1;
    const PROT_WRITE: i32 = 2;
    const MAP_SHARED: i32 = 1;
    const MAP_POPULATE: i32 = 0x8000;
    const ETIME: i32 = 62;

    /// Few, as the kernel gets most entries as soon as they are queued.
    const SQ_ENTRIES: u32 = 128;
    const CQ_ENTRIES: u32 = 4096;
    /// The `user_data` of a wake. A read's is the address of its Op.
    const WAKE: u64 = 0;

    extern "C" {
        fn syscall(num: i64, ...) -> i64;
        fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
        fn munmap(addr: *mut c_void, len: usize) -> i32;
    }

    /// struct io_sqring_offsets and struct io_cqring_offsets.
    #[repr(C)]
    #[derive(Default)]
    struct Offsets {
        head: u32,
        tail: u32,
        mask: u32,
        entries: u32,
        _flags_or_overflow: u32,
        /// Of the completion queue only.
        cqes: u32,
        /// Of the submission queue only.
        array: u32,
        _rest: [u32; 3],
    }

    /// struct io_uring_params.
    #[repr(C)]
    #[derive(Default)]
    struct Params {
        sq_entries: u32,
        cq_entries: u32,
        flags: u32,
        sq_thread_cpu: u32,
        sq_thread_idle: u32,
        features: u32,
        wq_fd: u32,
        resv: [u32; 3],
        sq_off: Offsets,
        cq_off: Offsets,
    }

    /// struct io_uring_sqe.
    #[repr(C)]
    #[derive(Default)]
    struct Sqe {
        opcode: u8,
        flags: u8,
        ioprio: u16,
        fd: i32,
        off: u64,
        addr: u64,
        len: u32,
        rw_flags: u32,
        user_data: u64,
        _rest: [u64; 3],
    }

    /// struct io_uring_cqe.
    #[repr(C)]
    struct Cqe {
        user_data: u64,
        res: i32,
        flags: u32,
    }

    /// struct io_uring_getevents_arg.
    #[repr(C)]
    #[derive(Default)]
    struct GeteventsArg {
        sigmask: u64,
        sigmask_sz: u32,
        min_wait_usec: u32,
        ts: u64,
    }

    /// struct __kernel_timespec.
    #[repr(C)]
    struct Timespec {
        sec: i64,
        nsec: i64,
    }

    #[repr(C)]
    struct Iovec {
        base: *mut u8,
        len: usize,
    }

    const _: () = assert!(
        size_of::<Params>() == 120
            && size_of::<Sqe>() == 64
            && size_of::<Cqe>() == 16
            && size_of::<GeteventsArg>() == 24
            && size_of::<Timespec>() == 16
    );

    /// One read in flight. The kernel reads its iovec.
    struct Op {
        iov: Iovec,
        token: usize,
    }

    /// A shared mapping of the ring's memory.
    struct Map {
        at: *mut u8,
        len: usize,
    }

    impl Map {
        fn new(ring: &OwnedFd, len: usize, off: i64) -> io::Result<Map> {
            let (prot, flags) = (PROT_READ | PROT_WRITE, MAP_SHARED | MAP_POPULATE);
            // SAFETY: a new mapping, of memory that the kernel made for the ring.
            let at = unsafe { mmap(null_mut(), len, prot, flags, ring.as_raw_fd(), off) };
            if at as isize == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(Map { at: at.cast(), len })
        }

        /// The address of what the kernel says is `off` bytes in.
        fn field<T>(&self, off: u32) -> *mut T {
            assert!(off as usize + size_of::<T>() <= self.len, "a ring field outside the mapping");
            // SAFETY: inside the mapping.
            unsafe { self.at.add(off as usize).cast() }
        }

        fn queue<T>(&self, off: &Offsets, entries: *mut T) -> Queue<T> {
            // SAFETY: the kernel has set the mask, inside the mapping, and does not change it.
            let mask = unsafe { *self.field::<u32>(off.mask) };
            Queue { head: self.field(off.head), tail: self.field(off.tail), mask, entries }
        }
    }

    impl Drop for Map {
        fn drop(&mut self) {
            // SAFETY: our own mapping, which nothing uses any more.
            unsafe { munmap(self.at.cast(), self.len) };
        }
    }

    /// The producer moves `tail`, the consumer `head`. Entry `n` is at `n & mask`.
    struct Queue<T> {
        head: *const AtomicU32,
        tail: *const AtomicU32,
        mask: u32,
        entries: *mut T,
    }

    /// Asynchronous reads of one file: through an io_uring where Linux allows one, otherwise by a few shared
    /// helper threads.
    pub struct Aio {
        sq: Queue<Sqe>,
        cq: Queue<Cqe>,
        sq_lock: Mutex<()>,
        cq_lock: Mutex<()>,
        /// What `sq` and `cq` point into; unmapped before `ring` closes.
        _maps: [Map; 2],
        ring: OwnedFd,
        file: File,
        /// A wake that no `collect` has taken yet.
        woken: AtomicBool,
        /// A wake's no-op is in the ring, or its completion.
        nop: AtomicBool,
        /// Reads for which the completion queue has room, along with a wake.
        pub capacity: usize,
    }

    // SAFETY: the pointers lead into the mappings, which live as long as the Aio. Only the holder of
    // `sq_lock` queues entries and only that of `cq_lock` takes completions; the kernel's side of each
    // queue is read and written with atomics.
    unsafe impl Send for Aio {}
    unsafe impl Sync for Aio {}

    impl Aio {
        pub fn new(file: File) -> io::Result<Aio> {
            let mut p = Params { flags: SETUP_CQSIZE | SETUP_CLAMP, cq_entries: CQ_ENTRIES, ..Params::default() };
            // SAFETY: valid parameters.
            let fd = unsafe { syscall(SYS_IO_URING_SETUP, i64::from(SQ_ENTRIES), &mut p as *mut Params) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: a new descriptor, which nothing else owns.
            let ring = unsafe { OwnedFd::from_raw_fd(fd as i32) };
            let want = FEAT_SINGLE_MMAP | FEAT_NODROP | FEAT_EXT_ARG;
            if p.features & want != want {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "this system's io_uring cannot wait with a timeout (Linux 5.11 or later can)",
                ));
            }
            let (sq_len, cq_len) = (p.sq_entries as usize, p.cq_entries as usize);
            let array_end = p.sq_off.array as usize + sq_len * size_of::<u32>();
            let cqes_end = p.cq_off.cqes as usize + cq_len * size_of::<Cqe>();
            let rings = Map::new(&ring, array_end.max(cqes_end), OFF_RINGS)?;
            let sqes = Map::new(&ring, sq_len * size_of::<Sqe>(), OFF_SQES)?;
            // The array says which entry each place in the queue stands for: always the one with its index.
            for i in 0..p.sq_entries {
                // SAFETY: inside the mapping, and the kernel does not read it before entries are queued.
                unsafe { rings.field::<u32>(p.sq_off.array + i * 4).write(i) };
            }
            Ok(Aio {
                sq: rings.queue(&p.sq_off, sqes.field(0)),
                cq: rings.queue(&p.cq_off, rings.field(p.cq_off.cqes)),
                sq_lock: Mutex::default(),
                cq_lock: Mutex::default(),
                _maps: [rings, sqes],
                ring,
                file,
                woken: AtomicBool::new(false),
                nop: AtomicBool::new(false),
                capacity: cq_len - 1,
            })
        }

        /// Entries that the kernel has not taken from the submission queue.
        fn unsubmitted(&self) -> u32 {
            // SAFETY: atomics in the mapped ring.
            unsafe { (*self.sq.tail).load(Ordering::Acquire).wrapping_sub((*self.sq.head).load(Ordering::Acquire)) }
        }

        /// Hands the kernel the unsubmitted entries. With `sleep`, also waits for a completion or the
        /// timeout in it.
        fn enter(&self, sleep: Option<Option<Duration>>) -> io::Result<()> {
            let ts = sleep.flatten().map(|t| Timespec { sec: t.as_secs() as i64, nsec: t.subsec_nanos().into() });
            let arg = ts.as_ref().map(|ts| GeteventsArg { ts: ts as *const Timespec as u64, ..Default::default() });
            let (arg, arg_len) = arg.as_ref().map_or((0, 0), |a| (a as *const GeteventsArg as i64, size_of_val(a)));
            let min_complete = i64::from(sleep.is_some());
            let mut flags = min_complete * ENTER_GETEVENTS;
            if arg != 0 {
                flags |= ENTER_EXT_ARG;
            }
            loop {
                let (fd, submit) = (i64::from(self.ring.as_raw_fd()), i64::from(self.unsubmitted()));
                // SAFETY: our ring; `arg` is 0 or the address of a valid argument.
                let r = unsafe { syscall(SYS_IO_URING_ENTER, fd, submit, min_complete, flags, arg, arg_len) };
                if r >= 0 {
                    return Ok(());
                }
                let e = io::Error::last_os_error();
                if sleep.is_some() || e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }

        /// Queues an entry; an error means that it did not go in. Once it is in, any `enter` hands it to the
        /// kernel, so its completion comes even if the next one fails.
        fn push(&self, entry: Sqe) -> io::Result<()> {
            let _held = lock(&self.sq_lock);
            let full = || self.unsubmitted() > self.sq.mask;
            if full() {
                if let Err(e) = self.enter(None) {
                    crate::debug!("handing reads to the kernel failed: {e}");
                }
                if full() {
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, "the io_uring submission queue is full"));
                }
            }
            // SAFETY: the ring stays mapped. Only this code moves the tail, under the lock, and the entry at
            // the tail is ours until the tail has moved past it.
            unsafe {
                let tail = (*self.sq.tail).load(Ordering::Relaxed);
                self.sq.entries.add((tail & self.sq.mask) as usize).write(entry);
                (*self.sq.tail).store(tail.wrapping_add(1), Ordering::Release);
            }
            Ok(())
        }

        /// Takes the completions there are. True if a wake's no-op was among them.
        fn reap(&self, out: &mut Vec<Done>) -> bool {
            let mut woke = false;
            let _held = lock(&self.cq_lock);
            // SAFETY: the ring stays mapped. Only this code moves the head, under the lock, and the entries
            // before the tail are the kernel's finished ones.
            unsafe {
                let mut head = (*self.cq.head).load(Ordering::Relaxed);
                let tail = (*self.cq.tail).load(Ordering::Acquire);
                while head != tail {
                    let c = self.cq.entries.add((head & self.cq.mask) as usize).read();
                    head = head.wrapping_add(1);
                    if c.user_data == WAKE {
                        self.nop.store(false, Ordering::Release);
                        woke = true;
                        continue;
                    }
                    // SAFETY: the others are Ops leaked by `start`, each of which completes once.
                    let op = Box::from_raw(c.user_data as *mut Op);
                    let result = match usize::try_from(c.res) {
                        Ok(n) if n == op.iov.len => Ok(()),
                        Ok(n) => Err(short_read(n, op.iov.len)),
                        Err(_) => Err(io::Error::from_raw_os_error(-c.res)),
                    };
                    out.push(Done { token: op.token, result });
                }
                (*self.cq.head).store(head, Ordering::Release);
            }
            woke
        }
    }

    impl Backend for Aio {
        unsafe fn start(&self, token: usize, off: u64, buf: *mut u8, len: usize) -> io::Result<()> {
            let op = Box::into_raw(Box::new(Op { iov: Iovec { base: buf, len }, token }));
            let queued = self.push(Sqe {
                opcode: OP_READV,
                fd: self.file.as_raw_fd(),
                off,
                addr: std::ptr::addr_of!((*op).iov) as u64,
                len: 1,
                user_data: op as u64,
                ..Default::default()
            });
            if queued.is_err() {
                drop(Box::from_raw(op));
            }
            queued
        }

        fn submit(&self) {
            if self.unsubmitted() == 0 {
                return;
            }
            if let Err(e) = self.enter(None) {
                crate::debug!("handing reads to the kernel failed, trying again later: {e}");
            }
        }

        fn wake(&self) {
            self.woken.store(true, Ordering::SeqCst);
            // One no-op is enough: it ends a sleep, and a `collect` that finds `woken` set does not sleep.
            if self.nop.swap(true, Ordering::AcqRel) {
                return;
            }
            match self.push(Sqe { opcode: OP_NOP, user_data: WAKE, ..Default::default() }) {
                Ok(()) => self.submit(),
                // The queue is full of entries that a `collect` hands over before it sleeps, and their
                // completions end the sleep.
                Err(_) => self.nop.store(false, Ordering::Release),
            }
        }

        fn collect(&self, out: &mut Vec<Done>, sleep: Option<Option<Duration>>) {
            let before = out.len();
            // A no-op taken here counts as a wake even if the `collect` before took the flag: a wake that
            // came as that one ended leaves its no-op for this one.
            let woke = self.reap(out) || self.woken.load(Ordering::SeqCst);
            if sleep.is_some() && !woke && out.len() == before {
                match self.enter(sleep) {
                    Err(e) if e.kind() != io::ErrorKind::Interrupted && e.raw_os_error() != Some(ETIME) => {
                        wait_failed(e)
                    }
                    _ => {}
                }
                self.reap(out);
            }
            // A swap, not a store: it reads the waker's flag, so that what the waker did before is seen.
            self.woken.swap(false, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aligned_buf::AlignedBuf;
    use std::fs::File;
    use std::time::{Duration, Instant};

    fn file_with(data: &[u8]) -> (std::path::PathBuf, File) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("iscsi-aio-{}-{}", std::process::id(), n));
        std::fs::write(&p, data).unwrap();
        let f = open_overlapped(&p);
        (p, f)
    }

    #[cfg(windows)]
    pub(crate) fn open_overlapped(p: &std::path::Path) -> File {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
        std::fs::OpenOptions::new().read(true).custom_flags(FILE_FLAG_OVERLAPPED).open(p).unwrap()
    }

    #[cfg(not(windows))]
    pub(crate) fn open_overlapped(p: &std::path::Path) -> File {
        File::open(p).unwrap()
    }

    fn collect(aio: &Aio, n: usize) -> Vec<Done> {
        let mut out = Vec::new();
        let t0 = Instant::now();
        while out.len() < n {
            assert!(t0.elapsed() < Duration::from_secs(10), "only {} of {} completions", out.len(), n);
            aio.wait(&mut out, Some(Duration::from_millis(100)));
        }
        out
    }

    type Maker = fn(File) -> io::Result<Aio>;

    /// Each way this system can make the reads.
    fn makers() -> Vec<(&'static str, Maker)> {
        #[cfg_attr(windows, allow(unused_mut))]
        let mut v: Vec<(&'static str, Maker)> = vec![("default", Aio::new)];
        #[cfg(not(windows))]
        v.push(("helper threads", Aio::with_threads));
        v
    }

    #[test]
    fn reads_complete_with_their_tokens_and_failures_come_too() {
        for (kind, make) in makers() {
            reads_complete(kind, make);
        }
    }

    fn reads_complete(kind: &str, make: Maker) {
        let data: Vec<u8> = (0..1 << 20).map(|i: u32| (i % 253) as u8).collect();
        let (path, f) = file_with(&data);
        let aio = make(f).unwrap();
        let mut bufs: Vec<AlignedBuf> = (0..8).map(|_| AlignedBuf::zeroed(64 << 10)).collect();
        for (i, b) in bufs.iter_mut().enumerate() {
            // SAFETY: the buffers outlive the completions collected below.
            unsafe { aio.read(100 + i, (i as u64) << 16, b.as_mut_ptr(), b.len()).unwrap() };
        }
        aio.fail(7, io::Error::other("never started"));
        let mut done = collect(&aio, 9);
        assert_eq!(aio.outstanding(), 0, "{kind}");
        done.sort_by_key(|d| d.token);
        assert_eq!(done[0].token, 7, "{kind}");
        assert!(done[0].result.is_err(), "{kind}");
        for (i, d) in done[1..].iter().enumerate() {
            assert_eq!(d.token, 100 + i, "{kind}");
            assert!(d.result.is_ok(), "{kind}: {:?}", d.result);
            assert!(bufs[i][..] == data[i << 16..(i + 1) << 16], "{kind}: read {i}");
        }
        // A read past the end fails.
        let mut b = AlignedBuf::zeroed(4096);
        // SAFETY: as above.
        unsafe { aio.read(1, 1 << 20, b.as_mut_ptr(), 4096).unwrap() };
        let done = collect(&aio, 1);
        assert!(done[0].result.is_err(), "{kind}");
        drop(aio);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_wake_ends_a_wait() {
        for (_, make) in makers() {
            a_wake_ends(make);
        }
    }

    fn a_wake_ends(make: Maker) {
        let (path, f) = file_with(&[0u8; 4096]);
        let aio = std::sync::Arc::new(make(f).unwrap());
        let waker = {
            let aio = aio.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                aio.wake();
            })
        };
        let t0 = Instant::now();
        let mut out = Vec::new();
        aio.wait(&mut out, None);
        assert!(out.is_empty());
        assert!(t0.elapsed() >= Duration::from_millis(40));
        waker.join().unwrap();
        // A wait with nothing to wait for times out.
        let t0 = Instant::now();
        aio.wait(&mut out, Some(Duration::from_millis(30)));
        assert!(out.is_empty() && t0.elapsed() >= Duration::from_millis(20));
        // A wake before the wait makes it return at once, once.
        aio.wake();
        aio.wake();
        let t0 = Instant::now();
        aio.wait(&mut out, Some(Duration::from_secs(5)));
        assert!(out.is_empty() && t0.elapsed() < Duration::from_secs(1));
        let t0 = Instant::now();
        aio.wait(&mut out, Some(Duration::from_millis(30)));
        assert!(out.is_empty() && t0.elapsed() >= Duration::from_millis(20), "the wake was taken once");
        drop(aio);
        let _ = std::fs::remove_file(path);
    }

    /// One thread starts reads while another collects them, as a connection's
    /// reader and writer do, many times over.
    #[test]
    fn reads_started_on_one_thread_complete_on_another() {
        for (kind, make) in makers() {
            started_and_collected(kind, make);
        }
    }

    fn started_and_collected(kind: &str, make: Maker) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
        use std::sync::{Arc, Mutex};
        const BLOCKS: usize = 1024;
        const SLOTS: usize = 64;
        const READS: usize = 20_000;
        let data: Vec<u8> = (0..BLOCKS * 4096).map(|i| (i / 4096 * 7 + i % 251) as u8).collect();
        let (path, f) = file_with(&data);
        let aio = Arc::new(make(f).unwrap());
        // Slots hold a buffer each; a slot is free again once its read has
        // been collected and checked.
        struct Slot(std::cell::UnsafeCell<AlignedBuf>, AtomicUsize);
        // SAFETY: a slot's buffer is written by one read at a time, and read
        // by the collector only after that read completed.
        unsafe impl Sync for Slot {}
        let slots: Arc<Vec<Slot>> =
            Arc::new((0..SLOTS).map(|_| Slot(AlignedBuf::zeroed(4096).into(), AtomicUsize::new(0))).collect());
        let free = Arc::new(Mutex::new((0..SLOTS).collect::<Vec<_>>()));
        let stop = Arc::new(AtomicBool::new(false));
        let collector = {
            let (aio, slots, free, stop) = (aio.clone(), slots.clone(), free.clone(), stop.clone());
            std::thread::spawn(move || {
                let (mut seen, mut out) = (0usize, Vec::new());
                let t0 = Instant::now();
                while seen < READS {
                    assert!(t0.elapsed() < Duration::from_secs(60), "only {seen} of {READS} completions");
                    aio.wait(&mut out, Some(Duration::from_millis(50)));
                    for d in out.drain(..) {
                        assert!(d.result.is_ok(), "{:?}", d.result);
                        let s = &slots[d.token];
                        let block = s.1.load(SeqCst);
                        // SAFETY: the read into this slot has completed.
                        let b = unsafe { &*s.0.get() };
                        assert!(b[..] == data[block * 4096..(block + 1) * 4096], "block {block}");
                        free.lock().unwrap().push(d.token);
                        seen += 1;
                    }
                }
                stop.store(true, SeqCst);
            })
        };
        let mut x = 0x2545_f491_u64;
        for _ in 0..READS {
            let slot = loop {
                if let Some(s) = free.lock().unwrap().pop() {
                    break s;
                }
                std::thread::yield_now();
            };
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let block = (x % BLOCKS as u64) as usize;
            slots[slot].1.store(block, SeqCst);
            // SAFETY: the slot is free: no read is in flight into it, and the
            // collector looks at it only after this read completes.
            let r = unsafe { aio.read(slot, (block * 4096) as u64, (*slots[slot].0.get()).as_mut_ptr(), 4096) };
            r.unwrap();
            if x % 97 == 0 {
                aio.wake();
            }
        }
        collector.join().unwrap();
        assert!(stop.load(SeqCst));
        assert_eq!(aio.outstanding(), 0, "{kind}");
        drop(aio);
        let _ = std::fs::remove_file(path);
    }

    #[cfg(not(windows))]
    #[test]
    fn reads_started_later_start_with_a_submit() {
        let data: Vec<u8> = (0..64 * 4096).map(|i| (i / 4096 * 7 + i % 251) as u8).collect();
        for (kind, make) in makers() {
            let (path, f) = file_with(&data);
            let aio = make(f).unwrap();
            let mut bufs: Vec<AlignedBuf> = (0..64).map(|_| AlignedBuf::zeroed(4096)).collect();
            for (i, b) in bufs.iter_mut().enumerate() {
                // SAFETY: each buffer outlives its read, collected below.
                unsafe { aio.read_later(i, (i * 4096) as u64, b.as_mut_ptr(), 4096) }.unwrap();
            }
            let mut out = Vec::new();
            if aio.kernel_async() {
                // The kernel has not been handed them: nothing can end.
                std::thread::sleep(Duration::from_millis(50));
                aio.poll(&mut out);
                assert!(out.is_empty(), "{kind}: {} reads ended before the submit", out.len());
                assert_eq!(aio.outstanding(), 64);
            }
            aio.submit();
            let mut done = collect(&aio, 64);
            done.sort_by_key(|d| d.token);
            for (i, d) in done.iter().enumerate() {
                assert!(d.token == i && d.result.is_ok(), "{kind}: {:?}", d.result);
                assert!(bufs[i][..] == data[i * 4096..(i + 1) * 4096], "{kind}: read {i}");
            }
            // More than the submission queue holds: a full queue is handed
            // over as the next read goes in.
            let mut many: Vec<AlignedBuf> = (0..300).map(|_| AlignedBuf::zeroed(4096)).collect();
            for (i, b) in many.iter_mut().enumerate() {
                let at = (i % 64 * 4096) as u64;
                // SAFETY: as above.
                unsafe { aio.read_later(i, at, b.as_mut_ptr(), 4096) }.unwrap();
            }
            aio.submit();
            let done = collect(&aio, 300);
            assert!(done.iter().all(|d| d.result.is_ok()), "{kind}");
            for (i, b) in many.iter().enumerate() {
                assert!(b[..] == data[i % 64 * 4096..(i % 64 + 1) * 4096], "{kind}: read {i} of 300");
            }
            assert_eq!(aio.outstanding(), 0, "{kind}");
            drop(aio);
            let _ = std::fs::remove_file(path);
        }
    }

    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn linux_reads_through_io_uring_where_it_is_allowed() {
        let (path, f) = file_with(&[1u8; 8192]);
        match uring::Aio::new(f.try_clone().unwrap()) {
            Ok(_) => assert!(Aio::new(f).unwrap().kernel_async()),
            // Some containers forbid io_uring: then the helper threads read.
            Err(e) => {
                eprintln!("io_uring is not available here: {e}");
                assert!(!Aio::new(f).unwrap().kernel_async());
            }
        }
        let _ = std::fs::remove_file(path);
    }
}
