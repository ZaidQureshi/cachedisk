//! The control channel on Linux and macOS: a Unix socket beside the status
//! file (`NAME.control`), and a check of each client's user: root, the user
//! serve runs as, or an account the drive's `mount_users` setting names
//! (read again for each connection, so that `cachedisk allow-mount` counts
//! at once). The socket is its owner's alone while that setting names
//! nobody; when it names someone, anyone may connect, to be checked.

use super::{serve_conn, Client, Shared, FIRST_LINE_WAIT};
use crate::config::Config;
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Open connections from accounts other than root and serve's own, so that they cannot tie the serve up.
const MAX_OTHERS: usize = 16;

/// Its owner's alone until `mount_users` names someone; then anyone may connect, to be checked.
pub(crate) fn socket_mode(cfg: &Config) -> u32 {
    if cfg.mount_users.is_empty() {
        0o600
    } else {
        0o666
    }
}

fn socket_path(cfg: &Config) -> PathBuf {
    cfg.status_path.with_extension("control")
}

pub(crate) fn channel_name(cfg: &Config) -> String {
    socket_path(cfg).display().to_string()
}

pub(crate) struct Listener {
    path: PathBuf,
    thread: JoinHandle<()>,
}

impl Listener {
    pub(crate) fn start(cfg: &Config, shared: Arc<Shared>) -> Result<Listener, String> {
        let path = socket_path(cfg);
        let shown = path.display();
        if let Ok(m) = fs::symlink_metadata(&path) {
            if !m.file_type().is_socket() {
                return Err(format!("{shown} is in the way of the control socket"));
            }
            if UnixStream::connect(&path).is_ok() {
                return Err(format!("{shown} is in use: is another serve of this drive running?"));
            }
            // A serve that did not stop cleanly left it.
            fs::remove_file(&path).map_err(|e| format!("cannot remove the old {shown}: {e}"))?;
        }
        let listener = UnixListener::bind(&path).map_err(|e| format!("cannot listen on {shown}: {e}"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(socket_mode(cfg))).map_err(|e| {
            let _ = fs::remove_file(&path);
            format!("cannot set the permissions of {shown}: {e}")
        })?;
        let conf = cfg.file.clone();
        let thread = thread::Builder::new()
            .name("cachedisk-control".into())
            .spawn(move || accept(listener, conf, shared))
            .map_err(|e| format!("cannot start the control thread: {e}"))?;
        Ok(Listener { path, thread })
    }

    pub(crate) fn describe(&self) -> String {
        self.path.display().to_string()
    }

    /// The caller has set the stop flag.
    pub(crate) fn stop(self) {
        // Wakes the accepting thread, which then sees the flag.
        let _ = UnixStream::connect(&self.path);
        let _ = self.thread.join();
        let _ = fs::remove_file(&self.path);
    }
}

fn accept(listener: UnixListener, conf: PathBuf, shared: Arc<Shared>) {
    // Each connection from another account holds a clone while it is open.
    let others = Arc::new(());
    // SAFETY: takes nothing.
    let me = unsafe { geteuid() };
    for conn in listener.incoming() {
        if shared.stop.load(SeqCst) {
            break;
        }
        let Ok(mut s) = conn else {
            // Out of descriptors, say: don't spin.
            thread::sleep(Duration::from_millis(100));
            continue;
        };
        let uid = peer_uid(&s);
        let is_other = !matches!(uid, Ok(u) if u == 0 || u == me);
        if is_other && Arc::strong_count(&others) > MAX_OTHERS {
            continue;
        }
        let place = is_other.then(|| others.clone());
        let (shared, conf) = (shared.clone(), conf.clone());
        let _ = s.set_read_timeout(Some(FIRST_LINE_WAIT));
        let _ = thread::Builder::new().name("cachedisk-control-conn".into()).spawn(move || {
            let _place = place;
            let _ = serve_conn(&shared, &mut s, |s| {
                allowed(uid, me, &conf)?;
                // Between requests a client may take as long as it likes.
                s.set_read_timeout(None).map_err(|e| e.to_string())
            });
        });
    }
}

extern "C" {
    fn geteuid() -> u32;
    #[cfg(target_os = "linux")]
    fn getsockopt(fd: i32, level: i32, name: i32, value: *mut std::ffi::c_void, len: *mut u32) -> i32;
    #[cfg(target_os = "macos")]
    fn getpeereid(fd: i32, uid: *mut u32, gid: *mut u32) -> i32;
}

/// The user of the process at the other end.
#[cfg(target_os = "linux")]
fn peer_uid(s: &UnixStream) -> io::Result<u32> {
    const SOL_SOCKET: i32 = 1;
    const SO_PEERCRED: i32 = 17;
    // struct ucred: pid, uid, gid.
    let mut cred = [0u32; 3];
    let mut len = std::mem::size_of_val(&cred) as u32;
    // SAFETY: an open socket, and a buffer of the length given.
    match unsafe { getsockopt(s.as_raw_fd(), SOL_SOCKET, SO_PEERCRED, cred.as_mut_ptr().cast(), &mut len) } {
        0 => Ok(cred[1]),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(target_os = "macos")]
fn peer_uid(s: &UnixStream) -> io::Result<u32> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: an open socket, and pointers to two integers.
    match unsafe { getpeereid(s.as_raw_fd(), &mut uid, &mut gid) } {
        0 => Ok(uid),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn peer_uid(_s: &UnixStream) -> io::Result<u32> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "cannot tell who the client is on this system"))
}

/// Lets in root, `me` (whom the serve runs as) and the accounts that `mount_users` in the settings file
/// `conf` names now: `cachedisk allow-mount` counts at once.
fn allowed(uid: io::Result<u32>, me: u32, conf: &Path) -> Result<(), String> {
    let uid = uid.map_err(|e| format!("cannot tell who you are: {e}"))?;
    if uid == 0 || uid == me {
        return Ok(());
    }
    let users = Config::load(conf).map(|c| c.mount_users).unwrap_or_default();
    if !users.is_empty() && matches!(crate::accounts::by_uid(uid), Ok(Some(a)) if users.contains(&a.name)) {
        return Ok(());
    }
    Err("only root, the user the drive runs as and the accounts its mount_users setting names may use this \
         drive's control channel"
        .into())
}

/// `channel` is the socket's path.
pub(crate) fn connect(channel: &str) -> Result<Client, String> {
    let s = UnixStream::connect(channel).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
            format!("the drive is not being served ({channel}: {e})")
        }
        io::ErrorKind::PermissionDenied => {
            format!("{channel}: {e} (run as root, or as an account the drive's mount_users setting names)")
        }
        _ => format!("cannot connect to {channel}: {e}"),
    })?;
    Client::over(Box::new(s))
}

/// The channels of the drives that are set up in the usual place.
pub(crate) fn list_channels() -> Vec<String> {
    let mut found: Vec<String> = fs::read_dir("/etc/cachedisk")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_socket()))
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "control"))
        .map(|p| p.display().to_string())
        .collect();
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn our_own_user_is_allowed() {
        let (a, _b) = UnixStream::pair().unwrap();
        // SAFETY: no arguments.
        let me = unsafe { geteuid() };
        assert_eq!(peer_uid(&a).unwrap(), me);
        allowed(peer_uid(&a), me, Path::new("/nonexistent/x.conf")).unwrap();
        allowed(Ok(0), 4_000_000_000, Path::new("/nonexistent/x.conf")).unwrap();
    }

    #[test]
    fn accounts_the_settings_name_are_allowed() {
        // Another account than this one: daemon (uid 1) on Linux and macOS.
        let Some(other) = crate::accounts::by_uid(1).unwrap() else { return };
        let dir = std::env::temp_dir().join(format!("cachedisk-control-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let conf = dir.join("t.conf");
        let base = "nas_serial = a\ncache_path = x\n";
        let me = 4_000_000_000;
        std::fs::write(&conf, base).unwrap();
        assert!(allowed(Ok(1), me, &conf).unwrap_err().contains("mount_users"));
        assert_eq!(socket_mode(&Config::load(&conf).unwrap()), 0o600);
        // Read again for each connection: a change counts at once.
        std::fs::write(&conf, format!("{base}mount_users = someone-else, {}\n", other.name)).unwrap();
        allowed(Ok(1), me, &conf).unwrap();
        assert_eq!(socket_mode(&Config::load(&conf).unwrap()), 0o666);
        std::fs::write(&conf, format!("{base}mount_users = someone-else\n")).unwrap();
        assert!(allowed(Ok(1), me, &conf).is_err());
        // Settings that cannot be read allow nobody else.
        std::fs::write(&conf, format!("{base}mount_users = {}\nbogus = 1\n", other.name)).unwrap();
        assert!(allowed(Ok(1), me, &conf).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
