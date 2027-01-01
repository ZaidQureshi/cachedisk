//! The NAS volume through cachedisk's own iSCSI initiator (Linux and macOS,
//! which have no initiator cachedisk can use the way it uses Windows'): one
//! session to the NAS target, logged in again when it fails.
//!
//! `serve` logs in with an ISID made from its cache's ID, the same at every
//! login for the life of that cache. A new login then reinstates the old
//! session at the NAS (RFC 7143, 6.3.5): the NAS ends it, and drops any of
//! its writes still queued, before it accepts the new one. So a write the
//! engine gave up on can never reach the volume after a write that came
//! later. Setup commands use a random ISID, so that one run while `serve`
//! runs never ends `serve`'s session.

use super::Volume;
use crate::admin::fmt_size;
use crate::config::read_chap_secret;
use crate::names::Names;
use cachedisk_engine::{NasDevice, Storage};
use iscsi_initiator::{isid_from_seed, random_isid, Disk, DiskInfo, LoginError, LoginOptions, Session};
use iscsi_target::{info, warn};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, TryLockError, Weak};
use std::time::{Duration, Instant};

const LOGOUT_WAIT: Duration = Duration::from_secs(2);

/// The iSCSI name cachedisk logs in to the NAS with unless the settings name one: from the first label of
/// this computer's host name.
pub(crate) fn default_initiator_name(names: Names) -> String {
    let mut label = hostname().unwrap_or_default().to_ascii_lowercase();
    label.truncate(label.find('.').unwrap_or(label.len()));
    label.retain(|c| c.is_ascii_alphanumeric() || c == '-');
    names.initiator_iqn(if label.is_empty() { "host" } else { &label })
}

/// The local host name of System Settings, Sharing: the host name proper can come from the network the Mac
/// is on, and change with it.
#[cfg(target_os = "macos")]
fn hostname() -> Option<String> {
    let out = std::process::Command::new("/usr/sbin/scutil").args(["--get", "LocalHostName"]).output();
    let local = out.ok().filter(|o| o.status.success());
    let local = local.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    local.filter(|name| !name.is_empty()).or_else(unix_hostname)
}

#[cfg(all(unix, not(target_os = "macos")))]
use unix_hostname as hostname;

#[cfg(unix)]
fn unix_hostname() -> Option<String> {
    extern "C" {
        fn gethostname(name: *mut std::ffi::c_char, len: usize) -> i32;
    }
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is as long as the call is told.
    if unsafe { gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let name = buf.split(|&b| b == 0).next()?;
    Some(String::from_utf8_lossy(name).into_owned())
}

#[cfg(windows)]
fn hostname() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

fn login_options(v: &Volume, isid: [u8; 6]) -> Result<LoginOptions, String> {
    let login = v.login.as_ref().ok_or(
        "cachedisk logs in to the NAS itself here: set nas_target and nas_portal (and nas_chap_user and \
         nas_chap_secret_file if the target uses CHAP) along with nas_serial",
    )?;
    let initiator = v.initiator_name.clone().unwrap_or_else(|| default_initiator_name(v.names));
    let mut o = LoginOptions::new(login.portal(), &login.target, initiator);
    o.isid = isid;
    if let Some((user, file)) = &login.chap {
        o.chap = Some((user.clone(), read_chap_secret(file)?));
    }
    // A login on the LAN takes milliseconds, and the engine tries again a second after one that failed.
    o.login_timeout = Duration::from_secs(5);
    Ok(o)
}

fn login_error(o: &LoginOptions, e: LoginError) -> io::Error {
    let hint = match &e {
        LoginError::Refused { class: 2, detail: 1 } => {
            " Check nas_chap_user, and the secret in nas_chap_secret_file, against the NAS target's CHAP settings."
                .to_string()
        }
        LoginError::Refused { class: 2, detail: 2 | 3 } => format!(
            " Check nas_target, and that the NAS target allows the initiator {} (on TrueNAS: the target's \
             initiator group).",
            o.initiator
        ),
        _ => String::new(),
    };
    let (kind, what) = match &e {
        // How macOS reports a socket's timeout.
        LoginError::Io(x) if x.kind() == io::ErrorKind::WouldBlock => {
            (io::ErrorKind::TimedOut, format!("no answer within {} s", o.login_timeout.as_secs()))
        }
        LoginError::Io(x) => (x.kind(), e.to_string()),
        _ if e.is_transient() => (io::ErrorKind::TimedOut, e.to_string()),
        _ => (io::ErrorKind::Other, e.to_string()),
    };
    io::Error::new(kind, format!("cannot log in to {} at {}: {what}.{hint}", o.target, o.portal))
}

/// Logs in, and refuses a LUN that is not the volume with this serial number.
fn login(o: &LoginOptions, serial: &str) -> io::Result<(Arc<Session>, DiskInfo)> {
    let start = Instant::now();
    let s = Arc::new(Session::login(o).map_err(|e| login_error(o, e))?);
    s.logout_on_drop(LOGOUT_WAIT);
    let lun = format!("LUN {} of {}", o.lun, o.target);
    let info = DiskInfo::probe(&s).map_err(|e| io::Error::new(e.kind(), format!("cannot read what {lun} is: {e}")))?;
    let found = info.serial.as_deref().unwrap_or("");
    let invalid = |what| Err(io::Error::new(io::ErrorKind::InvalidData, what));
    if !found.eq_ignore_ascii_case(serial) {
        return invalid(format!("{lun} has serial number {found:?}, not {serial:?} (nas_serial): refusing to use it"));
    }
    if !super::usable_blocks(info.block_size) {
        return invalid(format!("the NAS volume has {}-byte blocks; cachedisk needs 512 to 4096", info.block_size));
    }
    let n = s.negotiated();
    info!(
        "logged in to {} at {} as {} (ISID {}, TSIH {:#06x}, {}) in {} ms",
        o.target,
        s.portal(),
        o.initiator,
        s.isid().map(|b| format!("{b:02x}")).concat(),
        n.tsih,
        if n.auth == "CHAP" { "CHAP" } else { "no authentication" },
        start.elapsed().as_millis()
    );
    Ok((s, info))
}

fn describe(o: &LoginOptions, info: &DiskInfo) -> String {
    format!(
        "LUN {} of {} at {} ({} {}, serial {}, {}, {}-byte blocks{})",
        o.lun,
        o.target,
        o.portal,
        info.vendor,
        info.product,
        info.serial.as_deref().unwrap_or("?"),
        fmt_size(info.size()),
        info.block_size,
        if info.unmap { ", thin" } else { "" }
    )
}

struct IscsiStorage(Disk);

impl Storage for IscsiStorage {
    fn size(&self) -> u64 {
        self.0.info().size()
    }

    fn sector_size(&self) -> u32 {
        self.0.info().block_size
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        Ok(self.0.read(off, buf)?)
    }

    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        Ok(self.0.write(off, buf, false)?)
    }

    fn flush(&self) -> io::Result<()> {
        Ok(self.0.flush()?)
    }

    fn trim(&self, off: u64, len: u64) -> io::Result<()> {
        Ok(self.0.unmap(off, len)?)
    }
}

/// Logs in once, for a setup command, and describes the volume.
pub(crate) fn open_once(v: &Volume, serial: &str) -> Result<(Arc<dyn Storage>, String), String> {
    let o = login_options(v, random_isid())?;
    let (s, info) = login(&o, serial).map_err(|e| e.to_string())?;
    let desc = describe(&o, &info);
    Ok((Arc::new(IscsiStorage(Disk::with_info(s, info))), desc))
}

/// The NAS volume for `serve`, which logs in again when the engine opens it again.
pub(crate) struct IscsiNas {
    opts: LoginOptions,
    serial: String,
    /// Held during a login: a second open fails rather than wait for it.
    logging_in: Mutex<()>,
    state: Mutex<NasState>,
}

struct NasState {
    /// The last login.
    current: Option<(Arc<Session>, DiskInfo)>,
    /// The storage last handed out on `current`: while someone holds it, an open logs in again.
    handed: Weak<IscsiStorage>,
    /// `current` is from [`IscsiNas::open_first`], for the engine's first open.
    first: bool,
    logins: u64,
}

impl IscsiNas {
    /// The ISID comes from `isid_seed`, the cache's ID, or is random.
    pub(crate) fn new(v: &Volume, serial: &str, isid_seed: Option<&[u8]>) -> Result<IscsiNas, String> {
        let state = NasState { current: None, handed: Weak::new(), first: false, logins: 0 };
        Ok(IscsiNas {
            opts: login_options(v, isid_seed.map_or_else(random_isid, isid_from_seed))?,
            serial: serial.into(),
            logging_in: Mutex::new(()),
            state: Mutex::new(state),
        })
    }

    fn state(&self) -> MutexGuard<'_, NasState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Leaves the state unlocked during the login.
    fn log_in(&self) -> io::Result<MutexGuard<'_, NasState>> {
        let login = login(&self.opts, &self.serial)?;
        let mut st = self.state();
        st.current = Some(login);
        st.logins += 1;
        Ok(st)
    }

    /// Logs in ahead of the engine's first open, and describes the volume.
    pub(crate) fn open_first(&self) -> Result<String, String> {
        let mut st = self.log_in().map_err(|e| e.to_string())?;
        st.first = true;
        Ok(st.current.as_ref().map(|(_, info)| describe(&self.opts, info)).unwrap_or_default())
    }
}

impl NasState {
    /// Whether nobody has the session of the last login: the engine may have given up on the open that
    /// logged in, because it took too long.
    fn unused(&self) -> bool {
        let live = self.current.as_ref().is_some_and(|(s, _)| s.closed().is_none());
        self.first || live && self.handed.strong_count() == 0
    }
}

impl NasDevice for IscsiNas {
    fn open(&self) -> io::Result<Arc<dyn Storage>> {
        let _login = match self.logging_in.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "a login to the NAS is already under way"))
            }
        };
        let mut st = self.state();
        if !st.unused() {
            // What still waits on the old session fails now; the new login ends it at the NAS.
            if let Some((s, _)) = st.current.take() {
                s.close("the NAS volume is being opened again");
            }
            drop(st);
            st = self.log_in().inspect_err(|e| warn!("{e}"))?;
        }
        st.first = false;
        let (s, info) = st.current.clone().ok_or(io::ErrorKind::NotConnected)?;
        let storage = Arc::new(IscsiStorage(Disk::with_info(s, info)));
        st.handed = Arc::downgrade(&storage);
        Ok(storage)
    }

    fn connection(&self) -> Option<String> {
        let st = self.state();
        let (s, _) = st.current.as_ref()?;
        Some(format!("{} TSIH {:#06x}, login {}", s.portal(), s.negotiated().tsih, st.logins))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ramdisk::RamDisk;
    use iscsi_target::chap::ChapCredentials;
    use iscsi_target::{Target, TargetConfig};
    use std::net::TcpListener;
    use std::path::Path;

    const SERIAL: &str = "NASDISKTEST0001";

    /// A RAM disk target with CHAP; returns its port and the target.
    fn nas(block: u32) -> (u16, Arc<Target>) {
        iscsi_target::logging::set_level(iscsi_target::logging::ERROR);
        let mut tc = TargetConfig::new("iqn.2026-12.local.cachedisk:nas-test", SERIAL);
        tc.chap = Some(ChapCredentials { user: "client".into(), secret: b"nas-secret-0001".to_vec() });
        let target = Target::new(tc, Arc::new(RamDisk::new(256 << 20, block, 0)));
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let t = target.clone();
        std::thread::spawn(move || iscsi_target::serve(l, t));
        (port, target)
    }

    fn config(port: u16, serial: &str, secret_file: &Path) -> Volume {
        let text = format!(
            "nas_serial = {serial}\nnas_target = iqn.2026-12.local.cachedisk:nas-test\nnas_portal = 127.0.0.1:{port}\n\
             nas_chap_user = client\nnas_chap_secret_file = {}\ncache_path = /nonexistent/cache.bin\n\
             nas_initiator_name = iqn.2026-12.local.cachedisk.client:test\n",
            secret_file.display()
        );
        let cfg = crate::config::Config::parse(&text, Path::new("/etc/cachedisk/test.conf")).unwrap();
        cfg.backend.as_any().downcast_ref::<super::super::Iscsi>().unwrap().volume.clone()
    }

    fn secret_file(name: &str, secret: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("cachedisk-{name}-{}.txt", std::process::id()));
        std::fs::write(&p, secret).unwrap();
        p
    }

    #[test]
    fn default_names_are_iscsi_names() {
        assert!(default_initiator_name(Names::Nasdisk).starts_with("iqn.2026-12.local.nasdisk.client:"));
        let n = default_initiator_name(Names::Cachedisk);
        assert!(n.starts_with("iqn.2026-12.local.cachedisk.client:"), "{n}");
        let label = n.rsplit(':').next().unwrap();
        assert!(!label.is_empty() && label.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));
    }

    #[test]
    fn opens_reopens_and_checks_the_serial() {
        let (port, target) = nas(4096);
        let secret = secret_file("chap-ok", "nas-secret-0001\n");
        let cfg = config(port, &SERIAL.to_ascii_lowercase(), &secret);
        let nas = IscsiNas::new(&cfg, &SERIAL.to_ascii_lowercase(), Some(&[1, 2, 3, 4, 5, 6])).unwrap();
        assert_eq!(nas.opts.isid, [0x80, 1, 2, 3, 4, 5]);
        let desc = nas.open_first().unwrap();
        assert!(desc.contains(SERIAL) && desc.contains("4096-byte blocks") && desc.contains("thin"), "{desc}");
        let first_conn = nas.connection().unwrap();
        assert!(first_conn.ends_with("login 1"), "{first_conn}");

        let a = nas.open().unwrap();
        assert_eq!((a.size(), a.sector_size()), (256 << 20, 4096));
        let data = vec![0x5au8; 64 << 10];
        a.write_at(1 << 20, &data).unwrap();
        a.flush().unwrap();
        let mut back = vec![0u8; data.len()];
        a.read_at(1 << 20, &mut back).unwrap();
        assert!(back == data);
        a.trim(1 << 20, 64 << 10).unwrap();

        // The session fails: waiting requests fail, and the next open logs
        // in again.
        target.disconnect_all();
        let t = Instant::now();
        let e = loop {
            match a.read_at(0, &mut back[..4096]) {
                Err(e) => break e,
                Ok(()) if t.elapsed() < Duration::from_secs(2) => std::thread::sleep(Duration::from_millis(10)),
                Ok(()) => panic!("reads still work on a dropped session"),
            }
        };
        assert_eq!(e.kind(), io::ErrorKind::NotConnected, "{e}");
        let b = nas.open().unwrap();
        b.read_at(1 << 20, &mut back).unwrap();
        assert!(back.iter().all(|&x| x == 0), "the trimmed range reads as zeros");
        let second_conn = nas.connection().unwrap();
        assert!(second_conn.ends_with("login 2") && second_conn != first_conn, "{second_conn}");

        // While `b` is held, an open logs in again; once nobody holds the
        // storage of a live session, an open hands it out with no login.
        let c = nas.open().unwrap();
        assert!(nas.connection().unwrap().ends_with("login 3"));
        assert!(b.read_at(0, &mut back[..4096]).is_err(), "the replaced session is closed");
        drop(c);
        let d = nas.open().unwrap();
        assert!(nas.connection().unwrap().ends_with("login 3"));
        d.read_at(0, &mut back[..4096]).unwrap();

        // Another LUN serial is refused.
        let other = IscsiNas::new(&cfg, "SOMETHINGELSE", None).unwrap();
        let e = other.open_first().unwrap_err();
        assert!(e.contains("serial number") && e.contains("SOMETHINGELSE"), "{e}");
        let _ = std::fs::remove_file(secret);
    }

    #[test]
    fn a_wrong_secret_says_what_to_check() {
        let (port, _target) = nas(512);
        let secret = secret_file("chap-bad", "not-the-secret1");
        let cfg = config(port, SERIAL, &secret);
        let e = open_once(&cfg, SERIAL).err().unwrap();
        assert!(e.contains("authentication failure") && e.contains("nas_chap_user"), "{e}");
        let _ = std::fs::remove_file(secret);
    }

    #[test]
    fn setup_logins_use_their_own_isid() {
        let (port, target) = nas(512);
        let secret = secret_file("chap-once", "nas-secret-0001");
        let cfg = config(port, SERIAL, &secret);
        let (s, desc) = open_once(&cfg, SERIAL).unwrap();
        assert!(desc.contains("512-byte blocks"), "{desc}");
        assert_eq!(target.connections(), 1);
        drop(s);
        // Dropping the last handle logs out.
        let t = Instant::now();
        while target.connections() > 0 && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(target.connections(), 0);
        let _ = std::fs::remove_file(secret);
    }
}
