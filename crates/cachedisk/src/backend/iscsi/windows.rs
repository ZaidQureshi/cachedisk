//! The iSCSI backend on Windows: the NAS volume is the disk that Windows'
//! own initiator makes of the LUN, found by its serial number. The service
//! logs in to the NAS itself while it waits, if Windows has no session to
//! it, and setup logs in once and leaves the login to the service.

use super::{NasLogin, Volume};
use crate::admin::fmt_size;
use crate::config::read_chap_secret;
use cachedisk_engine::{win, FileStorage, IoMode, NasDevice, Storage};
use iscsi_target::{info, warn};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Finds the iSCSI disk with this serial number, takes it offline and
/// clears Windows' read-only mark if needed, and opens it. A disk that
/// came back after a NAS outage can be marked read-only (Windows' SAN
/// policy for disks it finds anew).
pub(crate) fn open_serial_disk(
    serial: &str,
    io: IoMode,
    any_bus: bool,
) -> Result<(FileStorage, win::DiskInfo), String> {
    let d = win::find_disk_by_serial(serial).map_err(|e| e.to_string())?;
    if d.bus_type != win::BUS_TYPE_ISCSI && !any_bus {
        return Err(format!(
            "disk {} with serial {serial:?} is not an iSCSI disk (bus type {}); refusing to use it",
            d.number, d.bus_type
        ));
    }
    if d.read_only || !d.offline {
        info!(
            "{} disk {} so that Windows leaves it alone",
            match (d.offline, d.read_only) {
                (false, true) => "taking offline and clearing the read-only mark of",
                (false, false) => "taking offline",
                (true, _) => "clearing the read-only mark of",
            },
            d.number
        );
        win::set_disk_offline_writable(d.number)
            .map_err(|e| format!("cannot set disk {} offline and writable (run as administrator): {e}", d.number))?;
    }
    let f = win::open_disk(d.number, io)
        .map_err(|e| format!("cannot open disk {} (run as administrator): {e}", d.number))?;
    Ok((f, d))
}

/// "disk 5 (TrueNAS iSCSI Disk, serial 6589cfc000000a1b, 200.0 GiB,
/// 512-byte sectors)".
pub(crate) fn describe(d: &win::DiskInfo) -> String {
    format!(
        "disk {} ({} {}, serial {}, {}, {}-byte sectors)",
        d.number,
        d.vendor,
        d.product,
        d.serial,
        fmt_size(d.size),
        d.sector
    )
}

/// Has Windows read the size of the disk with this serial number again,
/// once the volume is bigger on the NAS.
pub(crate) fn update_size(serial: &str) -> Result<(), String> {
    let d = win::find_disk_by_serial(serial).map_err(|e| e.to_string())?;
    win::update_disk_size(d.number)
        .map_err(|e| format!("cannot have Windows read the size of disk {} again: {e}", d.number))
}

/// The iSCSI disk with a given serial number. Opening it again finds
/// it anew, since a disk that went away can come back under another
/// number.
pub(crate) struct SerialDisk {
    serial: String,
    io: IoMode,
    /// The first open's handle, handed to the engine's first open.
    first: Mutex<Option<FileStorage>>,
    /// Number of the disk as last opened.
    number: Mutex<Option<u32>>,
}

impl SerialDisk {
    pub(crate) fn new(serial: String, io: IoMode) -> SerialDisk {
        SerialDisk { serial, io, first: Mutex::new(None), number: Mutex::new(None) }
    }

    /// Opens the disk for the engine's first open and describes it.
    pub(crate) fn open_first(&self) -> Result<String, String> {
        let (f, d) = open_serial_disk(&self.serial, self.io, false)?;
        *self.number.lock().unwrap() = Some(d.number);
        *self.first.lock().unwrap() = Some(f);
        Ok(describe(&d))
    }
}

impl NasDevice for SerialDisk {
    fn open(&self) -> io::Result<Arc<dyn Storage>> {
        if let Some(f) = self.first.lock().unwrap().take() {
            return Ok(Arc::new(f));
        }
        let (f, d) = open_serial_disk(&self.serial, self.io, false).map_err(io::Error::other)?;
        *self.number.lock().unwrap() = Some(d.number);
        info!("opened the NAS volume again: disk {}", d.number);
        Ok(Arc::new(f))
    }

    fn connection(&self) -> Option<String> {
        let n = (*self.number.lock().unwrap())?;
        match win::iscsi_connection(n) {
            Ok(c) => c,
            Err(e) => {
                iscsi_target::debug!("cannot read the NAS disk's iSCSI session: {e}");
                None
            }
        }
    }
}

/// How long a persistent login to the NAS target, which Windows makes by
/// itself at boot, gets before the service logs in itself.
const PERSISTENT_LOGIN_WAIT: Duration = Duration::from_secs(20);

/// The service's own login to the NAS while it waits for the NAS volume:
/// made only if the initiator has no session to that target at all, so the
/// NAS is never logged in twice. If Windows has a persistent login to the
/// target, that login gets 20 s first; otherwise the service logs in at
/// once and tries again every 5 s.
#[derive(Debug)]
pub(crate) struct LoginState {
    first: Option<Instant>,
    next: Option<Instant>,
    windows_logs_in: Option<bool>,
    announced: bool,
    problem: Option<String>,
}

impl LoginState {
    pub(crate) fn new() -> LoginState {
        LoginState { first: None, next: None, windows_logs_in: None, announced: false, problem: None }
    }

    /// Called about every second while waiting. Problems are logged when
    /// they change, as information while the wait is `normal` (at boot the
    /// network may still be coming up) and as warnings after it. Returns
    /// what stands in the way of the login now, if anything.
    pub(crate) fn tick(&mut self, login: &NasLogin, normal: bool) -> Option<String> {
        let now = Instant::now();
        let first = *self.first.get_or_insert(now);
        let due = self.next.map_or(true, |t| now >= t);
        if due && !(now - first < PERSISTENT_LOGIN_WAIT && self.windows_logs_in(login)) {
            self.next = Some(now + Duration::from_secs(5));
            match self.try_login(login) {
                Ok(()) => self.problem = None,
                Err(e) => {
                    if self.problem.as_ref() != Some(&e) {
                        if normal {
                            info!("{e}");
                        } else {
                            warn!("{e}");
                        }
                    }
                    self.problem = Some(e);
                }
            }
        }
        self.problem.clone()
    }

    fn try_login(&mut self, login: &NasLogin) -> Result<(), String> {
        let sessions = win::iscsi_sessions().map_err(|e| format!("cannot list the initiator's sessions: {e}"))?;
        if let Some(s) = sessions.iter().find(|s| s.target.eq_ignore_ascii_case(&login.target)) {
            // Reconnecting, or its disk is on its way: the initiator's job.
            return Err(format!(
                "the initiator has a session to {} ({} connection(s)) but its disk is not there yet",
                login.target, s.connections
            ));
        }
        let secret = match &login.chap {
            Some((user, file)) => Some((user.clone(), read_chap_secret(file)?)),
            None => None,
        };
        let chap = secret.as_ref().map(|(u, s)| (u.as_str(), s.as_slice()));
        if !self.announced {
            info!("logging in to the NAS: {} at {}:{}", login.target, login.address, login.port);
            self.announced = true;
        }
        let id = win::add_static_target(&login.target, &login.address, login.port)
            .and_then(|_| win::login_target(&login.target, &login.address, login.port, chap))
            .map_err(|e| format!("cannot log in to the NAS (trying again every 5 s): {e}"))?;
        info!("logged in to the NAS (session {id})");
        self.announced = false;
        Ok(())
    }

    /// Whether Windows logs in to the NAS target by itself at boot (asked
    /// once; if the initiator cannot say, it is given the time anyway).
    fn windows_logs_in(&mut self, login: &NasLogin) -> bool {
        *self.windows_logs_in.get_or_insert_with(|| match win::persistent_login_targets() {
            Ok(t) if t.iter().any(|t| t.eq_ignore_ascii_case(&login.target)) => {
                info!(
                    "Windows logs in to {} by itself at boot (a persistent login): giving it {} s before cachedisk \
                     does",
                    login.target,
                    PERSISTENT_LOGIN_WAIT.as_secs()
                );
                true
            }
            Ok(_) => false,
            Err(e) => {
                info!(
                    "cannot list the initiator's persistent logins ({e}): giving Windows {} s to log in to the NAS \
                     first",
                    PERSISTENT_LOGIN_WAIT.as_secs()
                );
                true
            }
        })
    }
}

/// Setup: starts the Microsoft iSCSI Initiator service, at boot too.
pub(crate) fn start_initiator() -> Result<(), String> {
    crate::setup::step("Starting the Microsoft iSCSI Initiator service");
    crate::service::set_start_at_boot("MSiSCSI", true)?;
    crate::service::start_by_name("MSiSCSI", Duration::from_secs(60))
}

/// Setup: logs in to the NAS target. Returns the session to log out of
/// if setup fails before the drive's service takes the login over; `None`
/// if Windows was logged in already.
pub(crate) fn log_in(
    target: &str,
    address: &str,
    port: u16,
    chap: Option<(&str, &[u8])>,
) -> Result<Option<win::SessionId>, String> {
    crate::setup::step(&format!("Logging in to {target} on the NAS"));
    win::add_static_target(target, address, port).map_err(|e| format!("cannot add the NAS target: {e}"))?;
    match win::login_target(target, address, port, chap) {
        Ok(id) => Ok(Some(id)),
        Err(e) if win::iscsi_code(&e) == Some(win::ISDSC_TARGET_ALREADY_LOGGED_IN) => {
            println!("Windows is logged in to it already.");
            Ok(None)
        }
        Err(e) => Err(format!("cannot log in to the NAS volume: {e}")),
    }
}

/// Setup: waits for the volume's disk to appear once logged in.
pub(crate) fn wait_for_disk(serial: &str) -> Result<(), String> {
    let t = Instant::now();
    let nas_disk = loop {
        match win::find_disk_by_serial(serial) {
            Ok(d) => break d,
            Err(_) if t.elapsed() < Duration::from_secs(30) => std::thread::sleep(Duration::from_millis(500)),
            Err(e) => return Err(format!("the NAS volume's disk (serial {serial}) did not appear: {e}")),
        }
    };
    // A size as the app shows sizes: `300 GiB`, `1.5 TiB`.
    let size = fmt_size(nas_disk.size).replacen(".0 ", " ", 1);
    println!("The NAS volume is disk {} ({size}).", nas_disk.number);
    Ok(())
}

/// Undoes setup's login.
pub(crate) fn log_out(id: &win::SessionId) {
    match win::logout_session(id) {
        Ok(()) => println!("Logged out of the NAS volume."),
        Err(e) => println!("Could not log out of the NAS volume: {e}"),
    }
}

/// At removal: ends the login to the NAS target, unless another drive
/// uses the same target.
pub(crate) fn release(v: &Volume, others: &[&Volume]) {
    let Some(l) = &v.login else { return };
    let same_target = |o: &&Volume| o.login.as_ref().is_some_and(|o| o.target.eq_ignore_ascii_case(&l.target));
    if others.iter().any(same_target) {
        return;
    }
    for s in win::iscsi_sessions().unwrap_or_default() {
        if s.target.eq_ignore_ascii_case(&l.target) {
            match win::logout_session(&s.id) {
                Ok(()) => println!("Logged out of {} on the NAS.", l.target),
                Err(e) => println!("Could not log out of {} on the NAS: {e}", l.target),
            }
        }
    }
}
