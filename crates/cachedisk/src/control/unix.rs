//! The control channel on Linux and macOS: a Unix socket beside the status
//! file (`NAME.control`), readable and writable by its owner only, and a
//! check of each client's user: root, or the user serve runs as.

use super::{serve_conn, Client, Shared, FIRST_LINE_WAIT};
use crate::config::Config;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

/// Where serves made with the usual setup keep their configuration.
const CONF_DIR: &str = "/etc/cachedisk";

pub(crate) fn channel_name(cfg: &Config) -> String {
    socket_path(cfg).display().to_string()
}

fn socket_path(cfg: &Config) -> PathBuf {
    cfg.status_path.with_extension("control")
}

pub(crate) struct Listener {
    path: PathBuf,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    pub(crate) fn start(cfg: &Config, shared: Arc<Shared>) -> Result<Listener, String> {
        let path = socket_path(cfg);
        if let Ok(m) = std::fs::symlink_metadata(&path) {
            if !m.file_type().is_socket() {
                return Err(format!("{} is in the way of the control socket", path.display()));
            }
            if UnixStream::connect(&path).is_ok() {
                return Err(format!("{} is in use: is another serve of this drive running?", path.display()));
            }
            // Left behind by a serve that did not stop cleanly.
            std::fs::remove_file(&path).map_err(|e| format!("cannot remove the old {}: {e}", path.display()))?;
        }
        let l = UnixListener::bind(&path).map_err(|e| format!("cannot listen on {}: {e}", path.display()))?;
        if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
            let _ = std::fs::remove_file(&path);
            return Err(format!("cannot make {} private: {e}", path.display()));
        }
        let thread = std::thread::Builder::new()
            .name("cachedisk-control".into())
            .spawn(move || accept_loop(l, shared))
            .map_err(|e| format!("cannot start the control thread: {e}"))?;
        Ok(Listener { path, thread: Some(thread) })
    }

    pub(crate) fn describe(&self) -> String {
        self.path.display().to_string()
    }

    /// Stops accepting (the caller set the stop flag) and removes the
    /// socket.
    pub(crate) fn stop(mut self) {
        // Wakes the accepting thread.
        let _ = UnixStream::connect(&self.path);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

fn accept_loop(l: UnixListener, shared: Arc<Shared>) {
    for conn in l.incoming() {
        if shared.stop.load(SeqCst) {
            break;
        }
        let mut s = match conn {
            Ok(s) => s,
            Err(_) => {
                // Out of descriptors, say: don't spin.
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let sh = shared.clone();
        let _ = s.set_read_timeout(Some(FIRST_LINE_WAIT));
        let _ = std::thread::Builder::new().name("cachedisk-control-conn".into()).spawn(move || {
            let _ = serve_conn(&sh, &mut s, |s| {
                // A client may wait between requests as long as it likes.
                s.set_read_timeout(None).map_err(|e| e.to_string())?;
                peer_allowed(s)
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
    // SAFETY: the buffer and its length are valid for the call.
    let r = unsafe { getsockopt(s.as_raw_fd(), SOL_SOCKET, SO_PEERCRED, cred.as_mut_ptr().cast(), &mut len) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cred[1])
}

#[cfg(target_os = "macos")]
fn peer_uid(s: &UnixStream) -> io::Result<u32> {
    let (mut uid, mut gid) = (0u32, 0u32);
    // SAFETY: plain out parameters.
    if unsafe { getpeereid(s.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn peer_uid(_s: &UnixStream) -> io::Result<u32> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "cannot tell who the client is on this system"))
}

fn peer_allowed(s: &UnixStream) -> Result<(), String> {
    let uid = peer_uid(s).map_err(|e| format!("cannot tell who you are: {e}"))?;
    // SAFETY: no arguments.
    let me = unsafe { geteuid() };
    if uid == 0 || uid == me {
        Ok(())
    } else {
        Err("only root, or the user the drive runs as, may use this drive's control channel".into())
    }
}

/// Connects to a drive's channel (a socket path).
pub(crate) fn connect(channel: &str) -> Result<Client, String> {
    let s = UnixStream::connect(channel).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
            format!("the drive is not being served ({channel}: {e})")
        }
        io::ErrorKind::PermissionDenied => format!("{channel}: {e} (run as root)"),
        _ => format!("cannot connect to {channel}: {e}"),
    })?;
    Client::over(Box::new(s))
}

/// The channels of drives set up in the usual place.
pub(crate) fn list_channels() -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(Path::new(CONF_DIR))
        .map(|d| {
            d.filter_map(|e| e.ok())
                .filter(|e| e.path().extension().is_some_and(|x| x == "control"))
                .filter(|e| e.file_type().is_ok_and(|t| t.is_socket()))
                .map(|e| e.path().display().to_string())
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn our_own_user_is_allowed() {
        let (a, _b) = UnixStream::pair().unwrap();
        peer_allowed(&a).unwrap();
        // SAFETY: no arguments.
        assert_eq!(peer_uid(&a).unwrap(), unsafe { geteuid() });
    }
}
