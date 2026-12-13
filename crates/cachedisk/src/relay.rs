//! Keeps a change going when nobody reads what it prints.
//!
//! The app runs a change with pipes for what it prints: pkexec's on Linux,
//! its own named pipe on Windows. If the app goes away mid-way (its window
//! closed, or the app ended), the next write to them fails, and a failed
//! write makes `println!` panic: the change would stop half done, with
//! nothing undone. So once a change has its request, what it and the
//! programs it starts print goes into a pipe of our own, which a thread
//! empties into the real one; once that fails, the thread reads on and
//! drops what it reads. At the end of the run, [`finish`] waits a moment
//! for the thread to pass on what is left.

use std::io::{self, Read, Write};
use std::sync::{Mutex, TryLockError};
use std::time::Duration;

/// How long [`finish`] waits for the last of what was printed to be passed
/// on (a program the run started may still hold the pipe).
const DRAIN: Duration = Duration::from_secs(2);

/// The relays, once [`start`] has run.
static RELAYS: Mutex<Option<imp::Relays>> = Mutex::new(None);

/// Sends what this run prints through relays (on Windows, only what goes
/// into a pipe: a console or a file has no reader to lose). Once is
/// enough; a relay that cannot be made leaves its output as it was.
pub(crate) fn start() {
    if cfg!(test) {
        return;
    }
    let mut relays = RELAYS.lock().unwrap_or_else(|e| e.into_inner());
    if relays.is_some() {
        return;
    }
    *relays = Some(imp::start());
    drop(relays);
    // A panic of the run itself ends it: its message is passed on first.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        hook(info);
        if std::thread::current().name() == Some("main") {
            finish();
        }
    }));
}

/// Ends the relays, once the run has nothing more to say: what is printed
/// from here on goes nowhere.
pub(crate) fn finish() {
    let relays = match RELAYS.try_lock() {
        Ok(mut r) => r.take(),
        Err(TryLockError::Poisoned(e)) => e.into_inner().take(),
        Err(TryLockError::WouldBlock) => None,
    };
    if let Some(r) = relays {
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        imp::finish(r);
    }
}

/// Passes on what `from` gives until it ends; once writing to `to` fails
/// (nobody reads it any more), reads on and drops what it reads.
fn pass_on(from: &mut impl Read, to: &mut impl Write) {
    let mut buf = [0u8; 8192];
    let mut gone = false;
    loop {
        match from.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => gone = gone || to.write_all(&buf[..n]).and_then(|()| to.flush()).is_err(),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

/// Waits until each relay has ended, for [`DRAIN`] at most in all.
fn wait(ended: Vec<std::sync::mpsc::Receiver<()>>) {
    let until = std::time::Instant::now() + DRAIN;
    for e in ended {
        let _ = e.recv_timeout(until.saturating_duration_since(std::time::Instant::now()));
    }
}

#[cfg(unix)]
mod imp {
    use super::{pass_on, wait};
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::MetadataExt;
    use std::sync::mpsc;

    extern "C" {
        fn pipe(fds: *mut i32) -> i32;
        fn dup2(from: i32, to: i32) -> i32;
        fn close(fd: i32) -> i32;
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        fn signal(signum: i32, handler: usize) -> usize;
    }
    const F_DUPFD: i32 = 0;
    const F_SETFD: i32 = 2;
    const FD_CLOEXEC: i32 = 1;
    const SIGHUP: i32 = 1;
    const SIG_IGN: usize = 1;

    pub(crate) struct Relays {
        /// Standard output and error, as they point into the relays.
        fds: Vec<i32>,
        /// Each disconnects when its relay ends.
        ended: Vec<mpsc::Receiver<()>>,
    }

    /// A copy of `fd` above the standard three (one of which pipe(2) may
    /// give if it was closed), closed in the programs this run starts.
    fn copy_of(fd: i32) -> io::Result<OwnedFd> {
        // SAFETY: fcntl(2) with integer arguments.
        let n = unsafe { fcntl(fd, F_DUPFD, 3) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: as above, on the new descriptor, which is ours alone.
        unsafe {
            fcntl(n, F_SETFD, FD_CLOEXEC);
            Ok(OwnedFd::from_raw_fd(n))
        }
    }

    pub(super) fn start() -> Relays {
        // A terminal that closes does not stop a change either (sudo
        // passes its hangup on to the command).
        // SAFETY: signal(2) with SIG_IGN.
        unsafe { signal(SIGHUP, SIG_IGN) };
        let mut r = Relays { fds: Vec::new(), ended: Vec::new() };
        // A closed one stays closed: writing there fails as "bad
        // descriptor", which Rust's printing takes as written.
        let out = copy_of(1).map(File::from).ok();
        let err = copy_of(2).map(File::from).ok();
        let id = |f: &File| f.metadata().ok().map(|m| (m.dev(), m.ino()));
        match (out, err) {
            // The same pipe or terminal: one relay keeps the order of
            // what goes to each.
            (Some(o), Some(e)) if id(&o).is_some() && id(&o) == id(&e) => {
                let _ = r.add(o, &[1, 2]);
            }
            (o, e) => {
                if let Some(o) = o {
                    let _ = r.add(o, &[1]);
                }
                if let Some(e) = e {
                    let _ = r.add(e, &[2]);
                }
            }
        }
        r
    }

    impl Relays {
        /// Points `fds` into a new pipe, which a thread empties into `to`.
        fn add(&mut self, mut to: File, fds: &[i32]) -> io::Result<()> {
            let mut p = [-1i32; 2];
            // SAFETY: room for the two descriptors pipe(2) gives.
            if unsafe { pipe(p.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: pipe(2) gave us both.
            let (r, w) = unsafe { (OwnedFd::from_raw_fd(p[0]), OwnedFd::from_raw_fd(p[1])) };
            let (mut from, w) = (File::from(copy_of(r.as_raw_fd())?), copy_of(w.as_raw_fd())?);
            drop(r);
            let (tx, ended) = mpsc::channel::<()>();
            std::thread::Builder::new().name("relay".into()).spawn(move || {
                let _ended = tx;
                pass_on(&mut from, &mut to);
            })?;
            for &fd in fds {
                // SAFETY: dup2(2) on open descriptors: fd now writes into
                // the pipe (and is not closed in the programs we start).
                if unsafe { dup2(w.as_raw_fd(), fd) } < 0 {
                    return Err(io::Error::last_os_error());
                }
                self.fds.push(fd);
            }
            self.ended.push(ended);
            Ok(())
        }
    }

    pub(super) fn finish(r: Relays) {
        // Pointing the descriptors elsewhere closes the pipes' write ends:
        // each relay ends once it has passed on what is in its pipe.
        let null = File::options().write(true).open("/dev/null");
        for &fd in &r.fds {
            // SAFETY: dup2(2) on open descriptors, or close(2) on ours.
            match &null {
                Ok(n) => unsafe { dup2(n.as_raw_fd(), fd) },
                Err(_) => unsafe { close(fd) },
            };
        }
        wait(r.ended);
    }
}

#[cfg(windows)]
mod imp {
    use super::{pass_on, wait};
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::mem::ManuallyDrop;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::{null, null_mut};
    use std::sync::mpsc;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreatePipe(read: *mut *mut c_void, write: *mut *mut c_void, attributes: *const c_void, size: u32) -> i32;
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn SetStdHandle(which: u32, handle: *mut c_void) -> i32;
        fn GetFileType(handle: *mut c_void) -> u32;
    }
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    const FILE_TYPE_PIPE: u32 = 3;

    pub(crate) struct Relays {
        /// Standard output and error, as they point into the relays.
        which: Vec<u32>,
        /// The pipes' write ends.
        ends: Vec<OwnedHandle>,
        /// Each disconnects when its relay ends.
        ended: Vec<mpsc::Receiver<()>>,
    }

    /// The standard handle `which`, if it is a pipe.
    fn piped(which: u32) -> Option<usize> {
        // SAFETY: plain calls, on a handle the process holds.
        let h = unsafe { GetStdHandle(which) };
        let pipe = !h.is_null() && h as isize != -1 && unsafe { GetFileType(h) } == FILE_TYPE_PIPE;
        pipe.then_some(h as usize)
    }

    pub(super) fn start() -> Relays {
        let mut r = Relays { which: Vec::new(), ends: Vec::new(), ended: Vec::new() };
        match (piped(STD_OUTPUT_HANDLE), piped(STD_ERROR_HANDLE)) {
            // The same pipe (the app's): one relay keeps the order.
            (Some(o), Some(e)) if o == e => {
                let _ = r.add(o, &[STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]);
            }
            (o, e) => {
                if let Some(o) = o {
                    let _ = r.add(o, &[STD_OUTPUT_HANDLE]);
                }
                if let Some(e) = e {
                    let _ = r.add(e, &[STD_ERROR_HANDLE]);
                }
            }
        }
        r
    }

    impl Relays {
        /// Points the standard handles `which` into a new pipe, which a
        /// thread empties into `to`.
        fn add(&mut self, to: usize, which: &[u32]) -> io::Result<()> {
            let (mut read, mut write) = (null_mut(), null_mut());
            // SAFETY: out pointers for the two handles; default security
            // and size.
            if unsafe { CreatePipe(&mut read, &mut write, null(), 0) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: CreatePipe gave us both. The standard handle stays
            // open for the life of the process: not ours to close.
            let (mut from, write, mut to) = unsafe {
                (
                    File::from_raw_handle(read),
                    OwnedHandle::from_raw_handle(write),
                    ManuallyDrop::new(File::from_raw_handle(to as *mut c_void)),
                )
            };
            let (tx, ended) = mpsc::channel::<()>();
            std::thread::Builder::new().name("relay".into()).spawn(move || {
                let _ended = tx;
                pass_on(&mut from, &mut *to);
            })?;
            for &w in which {
                // SAFETY: a handle we hold until finish().
                unsafe { SetStdHandle(w, write.as_raw_handle()) };
                self.which.push(w);
            }
            self.ends.push(write);
            self.ended.push(ended);
            Ok(())
        }
    }

    pub(super) fn finish(r: Relays) {
        for &w in &r.which {
            // SAFETY: no handle: Rust's printing drops what goes there.
            unsafe { SetStdHandle(w, null_mut()) };
        }
        // Closing the write ends ends each relay once it has passed on
        // what is in its pipe.
        drop(r.ends);
        wait(r.ended);
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    pub(crate) struct Relays;

    pub(super) fn start() -> Relays {
        Relays
    }

    pub(super) fn finish(_: Relays) {}
}
