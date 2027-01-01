//! Requests to end or restart a serve: from Ctrl+C, signals, `cachedisk stop` (a named event on Windows), the
//! Service Control Manager and systemd. The main thread polls for them.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::SeqCst};
use std::time::{Duration, Instant};

/// Weakest first: a stronger request replaces a weaker one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reason {
    /// Write everything back and release the volume first.
    Detach = 1,
    /// Leave the device attached for the next serve, so that a new binary takes over without an unmount.
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
    Restart,
    Stop,
    /// The system goes down: stop, whatever holds the drive.
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Console,
    /// SIGTERM means that the system goes down: systemd refuses to stop the unit by hand.
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
    Service,
}

/// A `Reason`, or 0.
static PENDING: AtomicU8 = AtomicU8::new(0);
static DONE: AtomicBool = AtomicBool::new(false);

/// Safe in a signal handler.
pub fn request(r: Reason) {
    PENDING.fetch_max(r as u8, SeqCst);
}

pub fn reason() -> Option<Reason> {
    let pending = PENDING.load(SeqCst);
    [Reason::Detach, Reason::Restart, Reason::Stop, Reason::Shutdown].into_iter().find(|r| *r as u8 == pending)
}

/// Forgets a request that was refused or taken up, unless a stronger one came meanwhile.
pub fn clear(r: Reason) {
    let _ = PENDING.compare_exchange(r as u8, 0, SeqCst, SeqCst);
}

pub fn requested() -> bool {
    PENDING.load(SeqCst) != 0
}

/// Lets a console handler that waits for the end (Windows) return.
pub fn finished() {
    DONE.store(true, SeqCst);
}

/// Ends early when something is requested.
pub fn sleep(d: Duration) {
    let end = Instant::now() + d;
    while !requested() {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
}

#[cfg(unix)]
mod sig {
    pub const HUP: i32 = 1;
    pub const INT: i32 = 2;
    pub const TERM: i32 = 15;
    #[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
    pub const USR: [i32; 2] = [30, 31];
    #[cfg(not(any(target_os = "macos", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd")))]
    pub const USR: [i32; 2] = [10, 12];
    /// `cachedisk detach` and `cachedisk stop`.
    pub const DETACH: i32 = USR[0];
    pub const STOP: i32 = USR[1];
}

#[cfg(unix)]
pub fn install(mode: Mode) {
    static SERVICE: AtomicBool = AtomicBool::new(false);
    extern "C" fn on_signal(signal: i32) {
        request(match signal {
            sig::DETACH => Reason::Detach,
            sig::HUP => Reason::Restart,
            sig::TERM if SERVICE.load(SeqCst) => Reason::Shutdown,
            _ => Reason::Stop,
        });
    }
    extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
    }
    let service = mode == Mode::Service;
    SERVICE.store(service, SeqCst);
    let handler: extern "C" fn(i32) = on_signal;
    for s in [sig::INT, sig::STOP, sig::DETACH, sig::TERM].into_iter().chain(service.then_some(sig::HUP)) {
        // SAFETY: the handler only uses atomics, which are async-signal-safe.
        unsafe { signal(s, handler as usize) };
    }
}

/// Passes a request on to the serve of this configuration; false if none runs. Only a process that the status
/// file names while the cache is locked gets the signal, and on Linux and macOS only a cachedisk: a stale
/// status file must not have another process signalled.
#[cfg(unix)]
pub fn signal_serve(cfg: &crate::config::Config, r: Reason) -> Result<bool, String> {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const HOLDS: &str = "a cachedisk process holds the cache, but its status file";
    match crate::lock::lock_cache(cfg) {
        Ok(_) => return Ok(false),
        Err(e) if e.contains("in use") => {}
        Err(e) if e.contains("os error 13") => return Err(format!("{e}; run this as the user serve runs as")),
        Err(e) => return Err(e),
    }
    let st = crate::status::read_status(&cfg.status_path).map_err(|e| format!("{HOLDS} is unreadable: {e}"))?;
    let pid = st.get("pid").and_then(|p| p.parse::<i32>().ok()).ok_or_else(|| format!("{HOLDS} names no process"))?;
    // nasdisk is the program's name before 0.3, which older drives run until `cachedisk migrate`.
    #[cfg(target_os = "linux")]
    {
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let mut args = cmdline.split(|&b| b == 0);
        let ours = args.next().is_some_and(|a| a.ends_with(b"cachedisk") || a.ends_with(b"nasdisk"));
        if !ours || !args.any(|a| a == b"serve" || a == b"service-run") {
            return Err(format!(
                "process {pid}, which the status file names, is not a cachedisk serve; the cache is held by another \
                 cachedisk command"
            ));
        }
    }
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn proc_pidpath(pid: i32, buf: *mut std::ffi::c_void, size: u32) -> i32;
        }
        let mut path = [0u8; 4096];
        // SAFETY: a buffer of the size passed, which is PROC_PIDPATHINFO_MAXSIZE.
        let n = unsafe { proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
        let path = &path[..n.max(0) as usize];
        if n > 0 && !(path.ends_with(b"/cachedisk") || path.ends_with(b"/nasdisk")) {
            return Err(format!(
                "process {pid}, which the status file names, is not cachedisk; the cache is held by another program"
            ));
        }
    }
    let signal = match r {
        Reason::Detach => sig::DETACH,
        Reason::Restart => sig::HUP,
        Reason::Stop | Reason::Shutdown => sig::STOP,
    };
    // SAFETY: takes plain integers.
    if unsafe { kill(pid, signal) } == 0 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    let denied = e.kind() == std::io::ErrorKind::PermissionDenied;
    let hint = if denied { "; run this as the user serve runs as" } else { "" };
    Err(format!("cannot signal process {pid}: {e}{hint}"))
}

#[cfg(windows)]
pub fn install(_mode: Mode) {
    const CTRL_CLOSE_EVENT: u32 = 2;
    const CTRL_LOGOFF_EVENT: u32 = 5;
    const CTRL_SHUTDOWN_EVENT: u32 = 6;

    extern "system" fn on_ctrl(kind: u32) -> i32 {
        request(Reason::Stop);
        if matches!(kind, CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT) {
            // Windows ends the process on return: the main thread has to save the cache map before.
            for _ in 0..45 {
                if DONE.load(SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        1
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<extern "system" fn(u32) -> i32>, add: i32) -> i32;
    }
    // SAFETY: the handler has the signature Windows calls.
    unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) };
}

#[cfg(windows)]
mod event {
    use std::ffi::c_void;

    pub type Handle = *mut c_void;
    pub const EVENT_MODIFY_STATE: u32 = 2;
    pub const ERROR_FILE_NOT_FOUND: u32 = 2;
    pub const ERROR_ALREADY_EXISTS: u32 = 183;
    pub const INFINITE: u32 = u32::MAX;

    #[link(name = "kernel32")]
    extern "system" {
        pub fn CreateEventW(attributes: *const c_void, manual_reset: i32, initial: i32, name: *const u16) -> Handle;
        pub fn OpenEventW(access: u32, inherit: i32, name: *const u16) -> Handle;
        pub fn SetEvent(event: Handle) -> i32;
        pub fn ResetEvent(event: Handle) -> i32;
        pub fn WaitForSingleObject(handle: Handle, ms: u32) -> u32;
        pub fn CloseHandle(handle: Handle) -> i32;
        pub fn GetLastError() -> u32;
    }

    /// Ends in a NUL.
    pub fn name(disk: &str) -> Vec<u16> {
        format!("Global\\cachedisk-stop-{disk}\0").encode_utf16().collect()
    }

    pub fn failed(what: &str, err: u32) -> String {
        format!("cannot {what} the stop event: {}", std::io::Error::from_raw_os_error(err as i32))
    }
}

/// Makes the event by which `cachedisk stop` reaches this process. Only administrators can open it.
#[cfg(windows)]
pub fn listen_for_stop(disk: &str) -> Result<(), String> {
    let name = event::name(disk);
    // SAFETY: the name ends in a NUL; null means default security.
    let (h, err) = unsafe { (event::CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()), event::GetLastError()) };
    if h.is_null() {
        return Err(event::failed("create", err));
    }
    if err == event::ERROR_ALREADY_EXISTS {
        // SAFETY: the handle was just opened, and nothing else has it.
        unsafe { event::CloseHandle(h) };
        return Err(format!("another cachedisk serve for the disk named {disk:?} is running"));
    }
    let h = h as usize;
    let wait = move || loop {
        // SAFETY: the handle stays open for the life of the process. The event is reset each time, so that a
        // stop that was refused can be asked for again.
        unsafe {
            event::WaitForSingleObject(h as event::Handle, event::INFINITE);
            event::ResetEvent(h as event::Handle);
        }
        request(Reason::Stop);
    };
    std::thread::Builder::new().name("stop-event".into()).spawn(wait).map_err(|e| e.to_string())?;
    Ok(())
}

/// Has the serve of the disk named `disk` stop; false if none runs.
#[cfg(windows)]
pub fn request_stop(disk: &str) -> Result<bool, String> {
    let name = event::name(disk);
    // SAFETY: the name ends in a NUL.
    let (h, err) = unsafe { (event::OpenEventW(event::EVENT_MODIFY_STATE, 0, name.as_ptr()), event::GetLastError()) };
    if h.is_null() {
        return if err == event::ERROR_FILE_NOT_FOUND { Ok(false) } else { Err(event::failed("open", err)) };
    }
    // SAFETY: an open event handle, which nothing uses after this.
    unsafe {
        event::SetEvent(h);
        event::CloseHandle(h);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stronger_requests_win_and_clear_only_their_own() {
        assert_eq!(reason(), None);
        request(Reason::Detach);
        assert_eq!(reason(), Some(Reason::Detach));
        request(Reason::Stop);
        request(Reason::Detach);
        assert_eq!(reason(), Some(Reason::Stop));
        clear(Reason::Detach);
        assert_eq!(reason(), Some(Reason::Stop));
        clear(Reason::Stop);
        assert!(!requested());
        request(Reason::Shutdown);
        request(Reason::Stop);
        assert_eq!(reason(), Some(Reason::Shutdown));
        clear(Reason::Shutdown);
        assert_eq!(reason(), None);
        request(Reason::Restart);
        request(Reason::Detach);
        assert_eq!(reason(), Some(Reason::Restart));
        request(Reason::Stop);
        assert_eq!(reason(), Some(Reason::Stop));
        clear(Reason::Stop);
    }
}
