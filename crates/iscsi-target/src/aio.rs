//! Asynchronous reads of one file whose completions one thread collects,
//! for the direct reads of a connection (see `DirectRead`).
//!
//! On Windows the file is bound to an I/O completion port of its own: a read
//! is an overlapped `ReadFile`, and the connection's writer thread sleeps in
//! `GetQueuedCompletionStatusEx` until a read completes or someone wakes it.
//! Elsewhere a few shared helper threads make the reads with `pread`, so the
//! same logic runs, and is tested, on every platform.

use std::io;
use std::sync::{Mutex, MutexGuard};

/// A read that ended, or a piece that never started.
pub(crate) struct Done {
    /// What the caller passed to [`Aio::read`] or [`Aio::fail`].
    pub token: usize,
    pub result: io::Result<()>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(windows)]
pub(crate) use win::Aio;

#[cfg(not(windows))]
pub(crate) use helpers::Aio;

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

    pub(crate) struct Aio {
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

    #[test]
    fn reads_complete_with_their_tokens_and_failures_come_too() {
        let data: Vec<u8> = (0..1 << 20).map(|i: u32| (i % 253) as u8).collect();
        let (path, f) = file_with(&data);
        let aio = Aio::new(f).unwrap();
        let mut bufs: Vec<AlignedBuf> = (0..8).map(|_| AlignedBuf::zeroed(64 << 10)).collect();
        for (i, b) in bufs.iter_mut().enumerate() {
            // SAFETY: the buffers outlive the completions collected below.
            unsafe { aio.read(100 + i, (i as u64) << 16, b.as_mut_ptr(), b.len()).unwrap() };
        }
        aio.fail(7, io::Error::other("never started"));
        let mut done = collect(&aio, 9);
        assert_eq!(aio.outstanding(), 0);
        done.sort_by_key(|d| d.token);
        assert_eq!(done[0].token, 7);
        assert!(done[0].result.is_err());
        for (i, d) in done[1..].iter().enumerate() {
            assert_eq!(d.token, 100 + i);
            assert!(d.result.is_ok(), "{:?}", d.result);
            assert!(bufs[i][..] == data[i << 16..(i + 1) << 16]);
        }
        // A read past the end fails.
        let mut b = AlignedBuf::zeroed(4096);
        // SAFETY: as above.
        unsafe { aio.read(1, 1 << 20, b.as_mut_ptr(), 4096).unwrap() };
        let done = collect(&aio, 1);
        assert!(done[0].result.is_err());
        drop(aio);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_wake_ends_a_wait() {
        let (path, f) = file_with(&[0u8; 4096]);
        let aio = std::sync::Arc::new(Aio::new(f).unwrap());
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
        drop(aio);
        let _ = std::fs::remove_file(path);
    }
}
