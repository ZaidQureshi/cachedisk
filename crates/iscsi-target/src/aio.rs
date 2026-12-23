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

use std::io;
use std::sync::{Mutex, MutexGuard};

/// A read that ended, or a piece that never started.
pub struct Done {
    /// What the caller passed to [`Aio::read`] or [`Aio::fail`].
    pub token: usize,
    pub result: io::Result<()>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(windows)]
pub use win::Aio;

#[cfg(not(windows))]
pub use unix::Aio;

#[cfg(windows)]
mod win {
    use super::{lock, Done};
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::ptr::null_mut;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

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

    /// One read in flight; the OVERLAPPED comes first, so the pointer a
    /// completion carries is the request's.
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

    pub struct Aio {
        port: *mut c_void,
        file: File,
        /// Pieces that never started, reported as failed reads.
        failed: Mutex<Vec<Done>>,
        /// Reads started, and failures queued, not yet handed out.
        outstanding: AtomicUsize,
    }

    // SAFETY: a completion port and a file handle may be used from any
    // thread; the OVERLAPPED blocks are owned by the requests.
    unsafe impl Send for Aio {}
    unsafe impl Sync for Aio {}

    impl Aio {
        /// Binds `file`, opened for overlapped I/O, to a completion port of
        /// its own.
        pub fn new(file: File) -> io::Result<Aio> {
            // SAFETY: INVALID_HANDLE_VALUE asks for a new port.
            let port = unsafe { CreateIoCompletionPort(-1isize as *mut c_void, null_mut(), 0, 1) };
            if port.is_null() {
                return Err(io::Error::last_os_error());
            }
            let aio = Aio { port, file, failed: Mutex::new(Vec::new()), outstanding: AtomicUsize::new(0) };
            // SAFETY: both handles are valid; a file can be bound once.
            if unsafe { CreateIoCompletionPort(aio.file.as_raw_handle(), port, KEY_READ, 0) }.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(aio)
        }

        /// Starts reading `len` bytes at `off` into `buf`; its completion
        /// comes with `token`. An error means the read did not start, and
        /// no completion will come for it.
        ///
        /// # Safety
        ///
        /// `buf` must stay valid for `len` bytes, and untouched, until the
        /// completion has been handed out by [`Aio::poll`] or [`Aio::wait`].
        pub unsafe fn read(&self, token: usize, off: u64, buf: *mut u8, len: usize) -> io::Result<()> {
            let len = u32::try_from(len).map_err(|_| io::Error::other("read too large"))?;
            let op = Box::into_raw(Box::new(Op {
                ov: Overlapped {
                    internal: 0,
                    internal_high: 0,
                    offset: off as u32,
                    offset_high: (off >> 32) as u32,
                    event: null_mut(),
                },
                token,
                len,
            }));
            self.outstanding.fetch_add(1, Ordering::AcqRel);
            // SAFETY: the caller keeps buf valid; the Op lives until its
            // completion is dequeued. With the file bound to the port and no
            // FILE_SKIP_COMPLETION_PORT_ON_SUCCESS, a read that completes at
            // once still queues a completion.
            if ReadFile(self.file.as_raw_handle(), buf.cast(), len, null_mut(), &mut (*op).ov) == 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(ERROR_IO_PENDING) {
                    // It did not start: nothing will be queued for it.
                    drop(Box::from_raw(op));
                    self.outstanding.fetch_sub(1, Ordering::AcqRel);
                    return Err(e);
                }
            }
            Ok(())
        }

        /// Reports a failed read with `token`, for a piece that never started,
        /// and wakes the collecting thread.
        pub fn fail(&self, token: usize, e: io::Error) {
            self.outstanding.fetch_add(1, Ordering::AcqRel);
            lock(&self.failed).push(Done { token, result: Err(e) });
            self.wake();
        }

        /// Wakes the thread in [`Aio::wait`], or makes its next wait return
        /// at once.
        pub fn wake(&self) {
            // SAFETY: a valid port; a packet without an OVERLAPPED.
            unsafe { PostQueuedCompletionStatus(self.port, 0, KEY_WAKE, null_mut()) };
        }

        /// Adds the reads that have ended to `out`, without waiting.
        pub fn poll(&self, out: &mut Vec<Done>) {
            self.dequeue(out, 0);
        }

        /// Adds the reads that have ended to `out`, waiting until there is
        /// one, a wake, or `timeout`. May return with none.
        pub fn wait(&self, out: &mut Vec<Done>, timeout: Option<Duration>) {
            let ms = timeout.map_or(INFINITE, |d| d.as_millis().min(INFINITE as u128 - 1) as u32);
            self.dequeue(out, ms);
        }

        fn dequeue(&self, out: &mut Vec<Done>, timeout_ms: u32) {
            let mut entries = [Entry { key: 0, overlapped: null_mut(), internal: 0, bytes: 0 }; BATCH];
            let mut n = 0u32;
            // SAFETY: a valid port and room for BATCH entries.
            let ok = unsafe {
                GetQueuedCompletionStatusEx(self.port, entries.as_mut_ptr(), BATCH as u32, &mut n, timeout_ms, 0)
            };
            if ok != 0 {
                for e in &entries[..n as usize] {
                    if e.key != KEY_READ || e.overlapped.is_null() {
                        continue; // a wake
                    }
                    // SAFETY: every OVERLAPPED bound to the port is an Op
                    // leaked by `read`, and each completes once.
                    let op = unsafe { Box::from_raw(e.overlapped.cast::<Op>()) };
                    let result = if e.internal == 0 && e.bytes == op.len { Ok(()) } else { self.result(&op) };
                    self.outstanding.fetch_sub(1, Ordering::AcqRel);
                    out.push(Done { token: op.token, result });
                }
            } else if timeout_ms != 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(WAIT_TIMEOUT) {
                    crate::warn!("waiting for direct reads failed: {}", e);
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            let mut failed = lock(&self.failed);
            if !failed.is_empty() {
                self.outstanding.fetch_sub(failed.len(), Ordering::AcqRel);
                out.append(&mut failed);
            }
        }

        /// The error of a read that did not read all it asked for.
        fn result(&self, op: &Op) -> io::Result<()> {
            let mut n = 0u32;
            // SAFETY: the request has completed; this only reads its status.
            if unsafe { GetOverlappedResult(self.file.as_raw_handle(), &op.ov, &mut n, 0) } == 0 {
                return Err(io::Error::last_os_error());
            }
            if n != op.len {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("read {} of {} bytes", n, op.len)));
            }
            Ok(())
        }

        /// Asks the reads in flight to end soon; each still completes.
        pub fn cancel(&self) {
            // SAFETY: a valid handle; NULL cancels every request on it.
            unsafe { CancelIoEx(self.file.as_raw_handle(), null_mut()) };
        }

        /// Reads started, and failures reported, not yet handed out.
        pub fn outstanding(&self) -> usize {
            self.outstanding.load(Ordering::Acquire)
        }

        /// True: the system makes the reads, with no thread of ours in
        /// between.
        pub fn kernel_async(&self) -> bool {
            true
        }

        /// How many more reads may start now: no limit here.
        pub fn room(&self) -> usize {
            usize::MAX
        }
    }

    impl Drop for Aio {
        fn drop(&mut self) {
            debug_assert_eq!(self.outstanding(), 0, "direct reads still in flight");
            // SAFETY: the port is ours; the file closes after it.
            unsafe { CloseHandle(self.port) };
        }
    }
}

#[cfg(not(windows))]
mod helpers {
    use super::{lock, Done};
    use crate::exec::Pool;
    use std::fs::File;
    use std::io;
    use std::os::unix::fs::FileExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    use std::time::Duration;

    /// The threads that make the reads, shared by every connection.
    fn helpers() -> &'static Pool {
        static POOL: OnceLock<Pool> = OnceLock::new();
        POOL.get_or_init(|| Pool::new(8, "iscsi-aio"))
    }

    struct Shared {
        file: File,
        state: Mutex<State>,
        cv: Condvar,
        outstanding: AtomicUsize,
    }

    #[derive(Default)]
    struct State {
        done: Vec<Done>,
        woken: bool,
    }

    impl Shared {
        fn push(&self, d: Done) {
            lock(&self.state).done.push(d);
            self.cv.notify_one();
        }
    }

    /// A buffer pointer a helper thread may write through (see `Aio::read`).
    struct Buf(*mut u8);

    // SAFETY: the caller of `Aio::read` lends the buffer to the read.
    unsafe impl Send for Buf {}

    impl Buf {
        fn get(&self) -> *mut u8 {
            self.0
        }
    }

    pub(crate) struct Aio {
        shared: Arc<Shared>,
    }

    impl Aio {
        pub fn new(file: File) -> io::Result<Aio> {
            Ok(Aio {
                shared: Arc::new(Shared {
                    file,
                    state: Mutex::new(State::default()),
                    cv: Condvar::new(),
                    outstanding: AtomicUsize::new(0),
                }),
            })
        }

        /// See the Windows version.
        ///
        /// # Safety
        ///
        /// `buf` must stay valid for `len` bytes, and untouched, until the
        /// completion has been handed out by [`Aio::poll`] or [`Aio::wait`].
        pub unsafe fn read(&self, token: usize, off: u64, buf: *mut u8, len: usize) -> io::Result<()> {
            self.shared.outstanding.fetch_add(1, Ordering::AcqRel);
            let (shared, buf) = (self.shared.clone(), Buf(buf));
            helpers().spawn(move || {
                // SAFETY: the caller keeps the buffer valid until this read's
                // completion is handed out, which is after this push.
                let b = unsafe { std::slice::from_raw_parts_mut(buf.get(), len) };
                let result = shared.file.read_exact_at(b, off);
                shared.push(Done { token, result });
            });
            Ok(())
        }

        pub fn fail(&self, token: usize, e: io::Error) {
            self.shared.outstanding.fetch_add(1, Ordering::AcqRel);
            self.shared.push(Done { token, result: Err(e) });
        }

        pub fn wake(&self) {
            lock(&self.shared.state).woken = true;
            self.shared.cv.notify_one();
        }

        pub fn poll(&self, out: &mut Vec<Done>) {
            let mut st = lock(&self.shared.state);
            self.take(&mut st, out);
        }

        pub fn wait(&self, out: &mut Vec<Done>, timeout: Option<Duration>) {
            let mut st = lock(&self.shared.state);
            if st.done.is_empty() && !st.woken {
                let idle = |s: &mut State| s.done.is_empty() && !s.woken;
                st = match timeout {
                    None => self.shared.cv.wait_while(st, idle).unwrap_or_else(|e| e.into_inner()),
                    Some(t) => self.shared.cv.wait_timeout_while(st, t, idle).unwrap_or_else(|e| e.into_inner()).0,
                };
            }
            self.take(&mut st, out);
        }

        fn take(&self, st: &mut State, out: &mut Vec<Done>) {
            st.woken = false;
            self.shared.outstanding.fetch_sub(st.done.len(), Ordering::AcqRel);
            out.append(&mut st.done);
        }

        /// Reads made with `pread` cannot be cancelled; they end on their own.
        pub fn cancel(&self) {}

        pub fn outstanding(&self) -> usize {
            self.shared.outstanding.load(Ordering::Acquire)
        }
    }

    impl Drop for Aio {
        fn drop(&mut self) {
            debug_assert_eq!(self.outstanding(), 0, "direct reads still in flight");
        }
    }
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
mod uring {
    //! An io_uring of one file's reads. The thread that starts a read puts it
    //! in the submission queue and hands it to the kernel; the collecting
    //! thread takes completions off the completion queue, sleeping in
    //! `io_uring_enter` while there are none. Starting is serialized by one
    //! lock and collecting by another: io_uring wants one producer and one
    //! consumer. A wake is a no-op entry whose completion ends the sleep.
    //! Needs Linux 5.11 or later, for waits with a timeout.

    use super::{lock, Done};
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::mem::size_of;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    // The io_uring system calls have these numbers on every architecture.
    const SYS_IO_URING_SETUP: i64 = 425;
    const SYS_IO_URING_ENTER: i64 = 426;

    const OP_NOP: u8 = 0;
    const OP_READV: u8 = 1;
    const SETUP_CQSIZE: u32 = 1 << 3;
    const SETUP_CLAMP: u32 = 1 << 4;
    const FEAT_SINGLE_MMAP: u32 = 1 << 0;
    const FEAT_NODROP: u32 = 1 << 1;
    const FEAT_EXT_ARG: u32 = 1 << 8;
    const ENTER_GETEVENTS: u32 = 1 << 0;
    const ENTER_EXT_ARG: u32 = 1 << 3;
    const OFF_SQ_RING: i64 = 0;
    const OFF_SQES: i64 = 0x1000_0000;

    const PROT_READ: i32 = 1;
    const PROT_WRITE: i32 = 2;
    const MAP_SHARED: i32 = 1;
    const MAP_POPULATE: i32 = 0x8000;
    const EINTR: i32 = 4;
    const ETIME: i32 = 62;

    /// Entries are handed to the kernel as they are queued, so few wait.
    const SQ_ENTRIES: u32 = 128;
    /// Completions the queue holds: one fewer reads may be in flight, so
    /// that a wake's always fits too.
    const CQ_ENTRIES: u32 = 4096;
    /// The `user_data` of a wake; a read's is the address of its `Op`.
    const WAKE: u64 = 0;

    extern "C" {
        fn syscall(num: i64, ...) -> i64;
        fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
        fn munmap(addr: *mut c_void, len: usize) -> i32;
    }

    /// struct io_sqring_offsets.
    #[repr(C)]
    #[derive(Default)]
    struct SqOffsets {
        head: u32,
        tail: u32,
        ring_mask: u32,
        ring_entries: u32,
        flags: u32,
        dropped: u32,
        array: u32,
        resv1: u32,
        user_addr: u64,
    }

    /// struct io_cqring_offsets.
    #[repr(C)]
    #[derive(Default)]
    struct CqOffsets {
        head: u32,
        tail: u32,
        ring_mask: u32,
        ring_entries: u32,
        overflow: u32,
        cqes: u32,
        flags: u32,
        resv1: u32,
        user_addr: u64,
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
        sq_off: SqOffsets,
        cq_off: CqOffsets,
    }

    /// struct io_uring_sqe.
    #[repr(C)]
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
        buf_index: u16,
        personality: u16,
        splice_fd_in: i32,
        addr3: u64,
        pad: u64,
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
        base: *mut c_void,
        len: usize,
    }

    const _: () = assert!(
        size_of::<Params>() == 120
            && size_of::<Sqe>() == 64
            && size_of::<Cqe>() == 16
            && size_of::<GeteventsArg>() == 24
            && size_of::<Timespec>() == 16
    );

    /// One read in flight. Its iovec stays where it is until the read
    /// completes.
    struct Op {
        iov: Iovec,
        token: usize,
        len: usize,
    }

    /// A shared mapping of the ring's memory.
    struct Map {
        at: *mut u8,
        len: usize,
    }

    impl Map {
        fn new(fd: i32, len: usize, off: i64) -> io::Result<Map> {
            // SAFETY: a new mapping, of memory the kernel made for the ring.
            let p = unsafe { mmap(null_mut(), len, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_POPULATE, fd, off) };
            if p as isize == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(Map { at: p.cast(), len })
        }

        /// The field `off` bytes in, where the kernel said it is.
        fn field<T>(&self, off: u32) -> *mut T {
            assert!(off as usize + size_of::<T>() <= self.len, "a ring field outside the mapping");
            // SAFETY: inside the mapping, as checked.
            unsafe { self.at.add(off as usize).cast() }
        }
    }

    impl Drop for Map {
        fn drop(&mut self) {
            // SAFETY: our own mapping, which nothing uses any more.
            unsafe { munmap(self.at.cast(), self.len) };
        }
    }

    /// Where the submission queue is: the kernel moves `head`, we `tail`.
    struct Sq {
        head: *const AtomicU32,
        tail: *const AtomicU32,
        mask: u32,
        entries: u32,
        array: *mut u32,
        sqes: *mut Sqe,
    }

    /// Where the completion queue is: the kernel moves `tail`, we `head`.
    struct Cq {
        head: *const AtomicU32,
        tail: *const AtomicU32,
        mask: u32,
        cqes: *const Cqe,
    }

    pub(crate) struct Aio {
        sq: Sq,
        cq: Cq,
        /// Held while putting an entry in the submission queue.
        sq_lock: Mutex<()>,
        /// Held while taking completions.
        cq_lock: Mutex<()>,
        /// What `sq` and `cq` point into; unmapped before `ring` closes.
        _maps: [Map; 2],
        ring: OwnedFd,
        file: File,
        /// Pieces that never started, reported as failed reads.
        failed: Mutex<Vec<Done>>,
        /// A wake that no wait or poll has taken yet.
        woken: AtomicBool,
        /// A wake's no-op is in the ring and its completion not taken yet.
        nop: AtomicBool,
        /// Reads started, and failures queued, not yet handed out.
        outstanding: AtomicUsize,
        capacity: usize,
    }

    // SAFETY: the pointers lead into the ring's mapping, which lives as
    // long as the Aio. Entries are put in the submission queue only under
    // `sq_lock` and completions taken only under `cq_lock`, so each queue
    // has one producer and one consumer at a time; the kernel's side of
    // each is read and written with atomics.
    unsafe impl Send for Aio {}
    unsafe impl Sync for Aio {}

    impl Aio {
        /// A new io_uring for reads of `file`. Fails where io_uring is
        /// missing, forbidden, or older than Linux 5.11.
        pub fn new(file: File) -> io::Result<Aio> {
            let mut p = Params { flags: SETUP_CQSIZE | SETUP_CLAMP, cq_entries: CQ_ENTRIES, ..Params::default() };
            // SAFETY: io_uring_setup with a valid io_uring_params.
            let fd = unsafe { syscall(SYS_IO_URING_SETUP, i64::from(SQ_ENTRIES), &mut p as *mut Params as i64) };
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
            let rings_len = (p.sq_off.array as usize + p.sq_entries as usize * size_of::<u32>())
                .max(p.cq_off.cqes as usize + p.cq_entries as usize * size_of::<Cqe>());
            let rings = Map::new(ring.as_raw_fd(), rings_len, OFF_SQ_RING)?;
            let sqes = Map::new(ring.as_raw_fd(), p.sq_entries as usize * size_of::<Sqe>(), OFF_SQES)?;
            // SAFETY: the masks are fields of the mapped rings.
            let (sq_mask, cq_mask) =
                unsafe { (*rings.field::<u32>(p.sq_off.ring_mask), *rings.field::<u32>(p.cq_off.ring_mask)) };
            let sq = Sq {
                head: rings.field(p.sq_off.head),
                tail: rings.field(p.sq_off.tail),
                mask: sq_mask,
                entries: p.sq_entries,
                array: rings.field(p.sq_off.array),
                sqes: sqes.field(0),
            };
            let cq = Cq {
                head: rings.field(p.cq_off.head),
                tail: rings.field(p.cq_off.tail),
                mask: cq_mask,
                cqes: rings.field(p.cq_off.cqes),
            };
            Ok(Aio {
                sq,
                cq,
                sq_lock: Mutex::new(()),
                cq_lock: Mutex::new(()),
                _maps: [rings, sqes],
                ring,
                file,
                failed: Mutex::new(Vec::new()),
                woken: AtomicBool::new(false),
                nop: AtomicBool::new(false),
                outstanding: AtomicUsize::new(0),
                capacity: p.cq_entries as usize - 1,
            })
        }

        /// Entries in the submission queue that the kernel has not taken.
        fn unsubmitted(&self) -> u32 {
            // SAFETY: atomics in the mapped ring.
            unsafe { (*self.sq.tail).load(Ordering::Acquire).wrapping_sub((*self.sq.head).load(Ordering::Acquire)) }
        }

        /// io_uring_enter: hands the kernel the entries it has not taken
        /// yet (it takes those there are), and with `wait` sleeps until a
        /// completion comes, or the timeout in `arg`.
        fn enter(&self, wait: bool, arg: Option<&GeteventsArg>) -> io::Result<()> {
            let (min, mut flags) = if wait { (1, ENTER_GETEVENTS) } else { (0, 0) };
            let (argp, argsz) = match arg {
                Some(a) => {
                    flags |= ENTER_EXT_ARG;
                    (a as *const GeteventsArg as *const c_void, size_of::<GeteventsArg>())
                }
                None => (null(), 0),
            };
            loop {
                let fd = self.ring.as_raw_fd();
                // SAFETY: our ring; argp is null or a valid getevents arg.
                let r = unsafe {
                    syscall(
                        SYS_IO_URING_ENTER,
                        i64::from(fd),
                        i64::from(self.unsubmitted()),
                        min,
                        i64::from(flags),
                        argp as i64,
                        argsz as i64,
                    )
                };
                if r >= 0 {
                    return Ok(());
                }
                let e = io::Error::last_os_error();
                if wait || e.raw_os_error() != Some(EINTR) {
                    return Err(e);
                }
            }
        }

        /// Puts an entry in the submission queue and, with `now`, hands the
        /// queue to the kernel (otherwise [`Aio::submit`] does, or any
        /// `enter` before it). A full queue is handed over first. An error
        /// means the entry did not go in; once it is in, a failed hand-over
        /// is made good by the next `enter` (a wait's included), so its
        /// completion still comes.
        fn push(&self, now: bool, fill: impl FnOnce(&mut Sqe)) -> io::Result<()> {
            {
                let _held = lock(&self.sq_lock);
                let sq = &self.sq;
                if self.unsubmitted() >= sq.entries {
                    // Entries waiting for a submit: the kernel takes them now.
                    if let Err(e) = self.enter(false, None) {
                        crate::debug!("handing reads to the kernel failed: {}", e);
                    }
                }
                // SAFETY: the ring stays mapped while self lives; the kernel
                // moves head, and only this code, under the lock, tail. The
                // entry at tail is ours until tail moves past it.
                unsafe {
                    let tail = (*sq.tail).load(Ordering::Relaxed);
                    if tail.wrapping_sub((*sq.head).load(Ordering::Acquire)) >= sq.entries {
                        return Err(io::Error::new(io::ErrorKind::WouldBlock, "the io_uring submission queue is full"));
                    }
                    let i = tail & sq.mask;
                    let e = sq.sqes.add(i as usize);
                    e.write(std::mem::zeroed());
                    fill(&mut *e);
                    sq.array.add(i as usize).write(i);
                    (*sq.tail).store(tail.wrapping_add(1), Ordering::Release);
                }
            }
            if now {
                self.submit();
            }
            Ok(())
        }

        /// Hands the kernel the entries it has not taken yet, if any.
        pub fn submit(&self) {
            if self.unsubmitted() == 0 {
                return;
            }
            if let Err(e) = self.enter(false, None) {
                crate::debug!("handing reads to the kernel failed, trying again later: {}", e);
            }
        }

        /// See the Windows version.
        ///
        /// # Safety
        ///
        /// `buf` must stay valid for `len` bytes, and untouched, until the
        /// completion has been handed out by [`Aio::poll`] or [`Aio::wait`].
        pub unsafe fn read(&self, token: usize, off: u64, buf: *mut u8, len: usize) -> io::Result<()> {
            self.start_read(true, token, off, buf, len)
        }

        /// As [`Aio::read`], but the kernel gets the read with the next
        /// [`Aio::submit`] (or anything else that enters the ring).
        ///
        /// # Safety
        ///
        /// As for [`Aio::read`].
        pub unsafe fn read_later(&self, token: usize, off: u64, buf: *mut u8, len: usize) -> io::Result<()> {
            self.start_read(false, token, off, buf, len)
        }

        unsafe fn start_read(&self, now: bool, token: usize, off: u64, buf: *mut u8, len: usize) -> io::Result<()> {
            if self.outstanding.load(Ordering::Acquire) >= self.capacity {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "too many reads in flight"));
            }
            let op = Box::into_raw(Box::new(Op { iov: Iovec { base: buf.cast(), len }, token, len }));
            self.outstanding.fetch_add(1, Ordering::AcqRel);
            let fd = self.file.as_raw_fd();
            // The Op, with its iovec, lives until its completion is taken.
            let iov = std::ptr::addr_of!((*op).iov) as u64;
            let pushed = self.push(now, |e| {
                e.opcode = OP_READV;
                e.fd = fd;
                e.off = off;
                e.addr = iov;
                e.len = 1;
                e.user_data = op as u64;
            });
            if let Err(e) = pushed {
                drop(Box::from_raw(op));
                self.outstanding.fetch_sub(1, Ordering::AcqRel);
                return Err(e);
            }
            Ok(())
        }

        pub fn fail(&self, token: usize, e: io::Error) {
            self.outstanding.fetch_add(1, Ordering::AcqRel);
            lock(&self.failed).push(Done { token, result: Err(e) });
            self.wake();
        }

        pub fn wake(&self) {
            self.woken.store(true, Ordering::SeqCst);
            // One no-op in the ring is enough: its completion ends a sleep,
            // and a wait that finds `woken` set does not sleep.
            if self.nop.swap(true, Ordering::AcqRel) {
                return;
            }
            let pushed = self.push(true, |e| {
                e.opcode = OP_NOP;
                e.user_data = WAKE;
            });
            if pushed.is_err() {
                // The queue is full of entries not handed over yet: a wait
                // hands them over before it sleeps, and their completions
                // end the sleep.
                self.nop.store(false, Ordering::Release);
            }
        }

        /// Takes the completions there are, and the failures queued. True
        /// when a wake's no-op was among them.
        fn reap(&self, out: &mut Vec<Done>) -> bool {
            let (mut n, mut woke) = (0, false);
            {
                let _held = lock(&self.cq_lock);
                let cq = &self.cq;
                // SAFETY: the ring stays mapped while self lives; the kernel
                // moves tail, and only this code, under the lock, head. The
                // entries between head and tail are the kernel's finished
                // ones.
                unsafe {
                    let mut head = (*cq.head).load(Ordering::Relaxed);
                    let tail = (*cq.tail).load(Ordering::Acquire);
                    while head != tail {
                        let c = cq.cqes.add((head & cq.mask) as usize).read();
                        head = head.wrapping_add(1);
                        if c.user_data == WAKE {
                            self.nop.store(false, Ordering::Release);
                            woke = true;
                            continue;
                        }
                        // SAFETY: every other entry is a read's Op, leaked by
                        // `read`, and completes once.
                        let op = Box::from_raw(c.user_data as *mut Op);
                        let result = match c.res {
                            r if r >= 0 && r as usize == op.len => Ok(()),
                            r if r < 0 => Err(io::Error::from_raw_os_error(-r)),
                            r => Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                format!("read {} of {} bytes", r, op.len),
                            )),
                        };
                        out.push(Done { token: op.token, result });
                        n += 1;
                    }
                    (*cq.head).store(head, Ordering::Release);
                }
            }
            if n > 0 {
                self.outstanding.fetch_sub(n, Ordering::AcqRel);
            }
            let mut failed = lock(&self.failed);
            if !failed.is_empty() {
                self.outstanding.fetch_sub(failed.len(), Ordering::AcqRel);
                out.append(&mut failed);
            }
            woke
        }

        pub fn poll(&self, out: &mut Vec<Done>) {
            self.reap(out);
            // A swap, not a store: it reads the waker's flag, so what the
            // waker did before waking is seen after this returns.
            self.woken.swap(false, Ordering::SeqCst);
        }

        pub fn wait(&self, out: &mut Vec<Done>, timeout: Option<Duration>) {
            let before = out.len();
            // A wake's no-op taken here counts as the wake, even when its
            // flag was taken by the wait before: a wake that came while that
            // wait was ending leaves its no-op for this one.
            let woke = self.reap(out);
            if out.len() == before && !woke && !self.woken.load(Ordering::SeqCst) {
                let ts = timeout.map(|t| Timespec { sec: t.as_secs() as i64, nsec: i64::from(t.subsec_nanos()) });
                let arg = ts.as_ref().map(|ts| GeteventsArg {
                    sigmask: 0,
                    sigmask_sz: 0,
                    min_wait_usec: 0,
                    ts: ts as *const Timespec as u64,
                });
                if let Err(e) = self.enter(true, arg.as_ref()) {
                    if !matches!(e.raw_os_error(), Some(EINTR) | Some(ETIME)) {
                        crate::warn!("waiting for direct reads failed: {}", e);
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                self.reap(out);
            }
            self.woken.swap(false, Ordering::SeqCst);
        }

        /// The reads end on their own: they read a local file.
        pub fn cancel(&self) {}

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
}

#[cfg(not(windows))]
mod unix {
    use super::Done;
    use std::fs::File;
    use std::io;
    use std::time::Duration;

    enum Inner {
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        Ring(super::uring::Aio),
        Threads(super::helpers::Aio),
    }

    /// Asynchronous reads of one file: through an io_uring where Linux
    /// allows one, otherwise by a few shared helper threads.
    pub struct Aio(Inner);

    macro_rules! each {
        ($s:expr, $a:ident => $e:expr) => {
            match &$s.0 {
                #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
                Inner::Ring($a) => $e,
                Inner::Threads($a) => $e,
            }
        };
    }

    impl Aio {
        /// Reads of `file`, through an io_uring if this system allows one.
        pub fn new(file: File) -> io::Result<Aio> {
            #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
            match super::uring::Aio::new(file.try_clone()?) {
                Ok(a) => return Ok(Aio(Inner::Ring(a))),
                Err(e) => crate::debug!("io_uring is not available, helper threads make the reads: {}", e),
            }
            Aio::with_threads(file)
        }

        /// Reads of `file` made by the shared helper threads.
        pub fn with_threads(file: File) -> io::Result<Aio> {
            super::helpers::Aio::new(file).map(|a| Aio(Inner::Threads(a)))
        }

        /// True when the kernel makes the reads, with no thread of ours in
        /// between (io_uring).
        pub fn kernel_async(&self) -> bool {
            !matches!(self.0, Inner::Threads(_))
        }

        /// Starts reading `len` bytes at `off` into `buf`; its completion
        /// comes with `token`. An error means the read did not start, and
        /// no completion will come for it.
        ///
        /// # Safety
        ///
        /// `buf` must stay valid for `len` bytes, and untouched, until the
        /// completion has been handed out by [`Aio::poll`] or [`Aio::wait`].
        pub unsafe fn read(&self, token: usize, off: u64, buf: *mut u8, len: usize) -> io::Result<()> {
            each!(self, a => a.read(token, off, buf, len))
        }

        /// As [`Aio::read`], but an io_uring gets the read with the next
        /// [`Aio::submit`] (or sooner), so that one system call starts a
        /// burst of reads; the helper threads start it at once.
        ///
        /// # Safety
        ///
        /// As for [`Aio::read`].
        pub unsafe fn read_later(&self, token: usize, off: u64, buf: *mut u8, len: usize) -> io::Result<()> {
            match &self.0 {
                #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
                Inner::Ring(a) => a.read_later(token, off, buf, len),
                Inner::Threads(a) => a.read(token, off, buf, len),
            }
        }

        /// Starts the reads that [`Aio::read_later`] left for it.
        pub fn submit(&self) {
            match &self.0 {
                #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
                Inner::Ring(a) => a.submit(),
                Inner::Threads(_) => {}
            }
        }

        /// Reports a failed read with `token`, for a piece that never
        /// started, and wakes the collecting thread.
        pub fn fail(&self, token: usize, e: io::Error) {
            each!(self, a => a.fail(token, e))
        }

        /// Wakes the thread in [`Aio::wait`], or makes its next wait return
        /// at once.
        pub fn wake(&self) {
            each!(self, a => a.wake())
        }

        /// Adds the reads that have ended to `out`, without waiting.
        pub fn poll(&self, out: &mut Vec<Done>) {
            each!(self, a => a.poll(out))
        }

        /// Adds the reads that have ended to `out`, waiting until there is
        /// one, a wake, or `timeout`. May return with none.
        pub fn wait(&self, out: &mut Vec<Done>, timeout: Option<Duration>) {
            each!(self, a => a.wait(out, timeout))
        }

        /// Asks the reads in flight to end soon; each still completes.
        pub fn cancel(&self) {
            each!(self, a => a.cancel())
        }

        /// Reads started, and failures reported, not yet handed out.
        pub fn outstanding(&self) -> usize {
            each!(self, a => a.outstanding())
        }

        /// How many more reads may start now (beyond it, [`Aio::read`]
        /// refuses).
        pub fn room(&self) -> usize {
            match &self.0 {
                #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
                Inner::Ring(a) => a.room(),
                Inner::Threads(_) => usize::MAX,
            }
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
