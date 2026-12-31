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
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Mutex, TryLockError};
use std::time::{Duration, Instant};

/// How long [`finish`] waits in all; a program the run started may still hold the pipe.
const DRAIN: Duration = Duration::from_secs(2);

static RELAYS: Mutex<Option<imp::Relays>> = Mutex::new(None);

/// Sends what this run prints through relays; does so once. Output for which no relay can be made stays as it
/// was, as does output on Windows that does not go into a pipe: a console or a file has no reader to lose.
pub(crate) fn start() {
    if cfg!(test) {
        return;
    }
    {
        let mut relays = RELAYS.lock().unwrap_or_else(|e| e.into_inner());
        if relays.is_some() {
            return;
        }
        *relays = Some(imp::start());
    }
    // A panic of the main thread ends the run: its message has to get through first.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        hook(info);
        if std::thread::current().name() == Some("main") {
            finish();
        }
    }));
}

/// Ends the relays when the run has nothing more to say: what is printed later goes nowhere.
pub(crate) fn finish() {
    let relays = match RELAYS.try_lock() {
        Ok(mut r) => r.take(),
        Err(TryLockError::Poisoned(e)) => e.into_inner().take(),
        Err(TryLockError::WouldBlock) => None,
    };
    let Some(relays) = relays else { return };
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    let until = Instant::now() + DRAIN;
    for ended in imp::end(relays) {
        let _ = ended.recv_timeout(until.saturating_duration_since(Instant::now()));
    }
}

/// Passes on what `from` gives, in a thread; once `to` takes no more, reads on and drops it. The receiver
/// disconnects when `from` has ended.
#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
fn pass_on(mut from: impl Read + Send + 'static, mut to: impl Write + Send + 'static) -> io::Result<Receiver<()>> {
    let (tx, ended) = channel();
    std::thread::Builder::new().name("relay".into()).spawn(move || {
        let _ended = tx;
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
    })?;
    Ok(ended)
}

/// Has `add` relay standard output and error, each with its number in `which`. Where both are the `same`, one
/// relay takes both, which keeps the order of what goes to each.
#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
fn add_both<T, W>(
    [out, err]: [Option<T>; 2],
    which: &[W; 2],
    same: impl Fn(&T, &T) -> bool,
    mut add: impl FnMut(T, &[W]) -> io::Result<()>,
) {
    if out.as_ref().zip(err.as_ref()).is_some_and(|(o, e)| same(o, e)) {
        let _ = out.map(|o| add(o, which));
        return;
    }
    let _ = out.map(|o| add(o, &which[..1]));
    let _ = err.map(|e| add(e, &which[1..]));
}

#[cfg(unix)]
mod imp {
    use super::{add_both, pass_on, Receiver};
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::MetadataExt;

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

    #[derive(Default)]
    pub(super) struct Relays {
        /// 1 and 2, as far as they lead into a relay.
        fds: Vec<i32>,
        ended: Vec<Receiver<()>>,
    }

    /// A copy above the standard three, which pipe(2) may give if one was closed. The programs this run starts
    /// do not get it.
    fn copy_of(fd: i32) -> io::Result<OwnedFd> {
        // SAFETY: fcntl(2) takes integers here.
        let copy = unsafe { fcntl(fd, F_DUPFD, 3) };
        if copy < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the new descriptor is open, and ours alone.
        unsafe {
            fcntl(copy, F_SETFD, FD_CLOEXEC);
            Ok(OwnedFd::from_raw_fd(copy))
        }
    }

    pub(super) fn start() -> Relays {
        // A terminal that closes must not stop a change either: sudo passes its hangup on.
        // SAFETY: SIG_IGN is a valid handler.
        unsafe { signal(SIGHUP, SIG_IGN) };
        let mut relays = Relays::default();
        let id = |f: &File| f.metadata().ok().map(|m| (m.dev(), m.ino()));
        // A closed one stays closed: Rust's printing takes a "bad descriptor" as written.
        let std = [1, 2].map(|fd| copy_of(fd).ok().map(File::from));
        add_both(std, &[1, 2], |o, e| id(o).is_some() && id(o) == id(e), |to, fds| relays.add(to, fds));
        relays
    }

    impl Relays {
        fn add(&mut self, to: File, fds: &[i32]) -> io::Result<()> {
            let mut p = [-1; 2];
            // SAFETY: there is room for the two descriptors.
            if unsafe { pipe(p.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: pipe(2) opened both for us.
            let [read, write] = p.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
            let (from, write) = (copy_of(read.as_raw_fd())?, copy_of(write.as_raw_fd())?);
            drop(read);
            let ended = pass_on(File::from(from), to)?;
            for &fd in fds {
                // SAFETY: `write` is open. The programs this run starts do get the copy.
                if unsafe { dup2(write.as_raw_fd(), fd) } < 0 {
                    return Err(io::Error::last_os_error());
                }
                self.fds.push(fd);
            }
            self.ended.push(ended);
            Ok(())
        }
    }

    /// Closes the pipes' write ends, so that each relay ends once its pipe is empty.
    pub(super) fn end(relays: Relays) -> Vec<Receiver<()>> {
        let null = File::options().write(true).open("/dev/null");
        for &fd in &relays.fds {
            match &null {
                // SAFETY: `null` is open.
                Ok(null) => unsafe { dup2(null.as_raw_fd(), fd) },
                // SAFETY: only the relay used it.
                Err(_) => unsafe { close(fd) },
            };
        }
        relays.ended
    }
}

#[cfg(windows)]
mod imp {
    use super::{add_both, pass_on, Receiver};
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::{null, null_mut};

    #[link(name = "kernel32")]
    extern "system" {
        fn CreatePipe(read: *mut *mut c_void, write: *mut *mut c_void, attributes: *const c_void, size: u32) -> i32;
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn SetStdHandle(which: u32, handle: *mut c_void) -> i32;
        fn GetFileType(handle: *mut c_void) -> u32;
    }
    /// STD_OUTPUT_HANDLE and STD_ERROR_HANDLE.
    const STD: [u32; 2] = [-11i32 as u32, -12i32 as u32];
    const FILE_TYPE_PIPE: u32 = 3;

    #[derive(Default)]
    pub(super) struct Relays {
        /// Those of `STD` that lead into a relay.
        which: Vec<u32>,
        /// The pipes' write ends.
        ends: Vec<OwnedHandle>,
        ended: Vec<Receiver<()>>,
    }

    /// The standard handle, if it is a pipe; as a number, which can go to another thread.
    fn piped(which: u32) -> Option<usize> {
        // SAFETY: takes no pointers.
        let h = unsafe { GetStdHandle(which) };
        // SAFETY: a handle this process holds.
        let pipe = !h.is_null() && h as isize != -1 && unsafe { GetFileType(h) } == FILE_TYPE_PIPE;
        pipe.then_some(h as usize)
    }

    pub(super) fn start() -> Relays {
        let mut relays = Relays::default();
        add_both(STD.map(piped), &STD, |o, e| o == e, |to, which| relays.add(to, which));
        relays
    }

    impl Relays {
        fn add(&mut self, to: usize, which: &[u32]) -> io::Result<()> {
            let (mut read, mut write) = (null_mut(), null_mut());
            // SAFETY: valid pointers for the two handles; default security and size.
            if unsafe { CreatePipe(&mut read, &mut write, null(), 0) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: CreatePipe opened both for us.
            let (from, write) = unsafe { (File::from_raw_handle(read), OwnedHandle::from_raw_handle(write)) };
            // SAFETY: the standard handle is open, and stays so: leaked, this file never closes it.
            let to = Box::leak(Box::new(unsafe { File::from_raw_handle(to as *mut c_void) }));
            let ended = pass_on(from, to)?;
            for &w in which {
                // SAFETY: a handle we hold until end().
                unsafe { SetStdHandle(w, write.as_raw_handle()) };
                self.which.push(w);
            }
            self.ends.push(write);
            self.ended.push(ended);
            Ok(())
        }
    }

    /// Closes the pipes' write ends, so that each relay ends once its pipe is empty.
    pub(super) fn end(relays: Relays) -> Vec<Receiver<()>> {
        for &w in &relays.which {
            // SAFETY: without a handle, Rust's printing drops what goes there.
            unsafe { SetStdHandle(w, null_mut()) };
        }
        drop(relays.ends);
        relays.ended
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    pub(super) struct Relays;

    pub(super) fn start() -> Relays {
        Relays
    }

    pub(super) fn end(_: Relays) -> Vec<super::Receiver<()>> {
        Vec::new()
    }
}
