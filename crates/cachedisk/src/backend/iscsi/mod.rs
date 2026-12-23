//! The `iscsi` backend: the volume is a LUN that a NAS offers over iSCSI,
//! found by its SCSI unit serial number. TrueNAS is the NAS it is tested
//! with, but nothing here is particular to it.
//!
//! On Windows the volume is the disk that Windows' own initiator makes of
//! the LUN ([`windows`]); on Linux and macOS cachedisk logs in to the NAS
//! itself ([`initiator`]).
//!
//! ```text
//! backend = iscsi             # optional: nas_serial says so
//! nas_serial = 6589cfc000000a1b
//! nas_target = iqn.2005-10.org.freenas.ctl:games
//! nas_portal = 192.0.2.10     # address[:port], 3260 by default
//! nas_chap_user = mypc        # with nas_chap_secret_file, if the target
//! nas_chap_secret_file = games-nas-chap.txt   # uses CHAP
//! ```

mod find;
#[cfg_attr(windows, allow(dead_code))]
pub(crate) mod initiator;
#[cfg(windows)]
mod windows;

pub(crate) use find::nas_find;

use super::{
    any_value, AnswerKind, Answers, Backend, BackendKind, BackendSetup, Candidate, Contents, Found, OpenOptions, Pick,
    PickSettings, Question, Reach, Setting, Settings, UndoStep, VolumeId,
};
use crate::lock::{self, Lock};
use crate::names::Names;
use cachedisk_engine::{IoMode, NasDevice, Storage};
use iscsi_initiator::LoginOptions;
use iscsi_target::{info, warn};
use std::any::Any;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// How cachedisk logs in to the NAS: on Windows the login the service makes
/// when Windows has no session to it; elsewhere the login of cachedisk's own
/// initiator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NasLogin {
    /// The NAS target's IQN.
    pub target: String,
    /// Its portal: address (or host name) and port.
    pub address: String,
    pub port: u16,
    /// One-way CHAP: our CHAP name, and the file holding the target's
    /// secret.
    pub chap: Option<(String, PathBuf)>,
}

pub(crate) struct Kind;

pub(crate) static KIND: Kind = Kind;

static SETTINGS: [Setting; 6] = [
    Setting {
        key: "nas_serial",
        about: "the volume's SCSI serial number, as nas-find shows it",
        needed: true,
        path: false,
        check: any_value,
    },
    Setting {
        key: "nas_target",
        about: "the NAS target's iSCSI name (on Linux and macOS cachedisk logs in to it; on Windows the service \
                does when Windows has no session to it)",
        needed: false,
        path: false,
        check: any_value,
    },
    Setting {
        key: "nas_portal",
        about: "the NAS's address[:port] (port 3260 by default)",
        needed: false,
        path: false,
        check: |v| portal(v).map(|_| ()),
    },
    Setting {
        key: "nas_chap_user",
        about: "the CHAP user name the NAS target takes, with nas_chap_secret_file",
        needed: false,
        path: false,
        check: any_value,
    },
    Setting {
        key: "nas_chap_secret_file",
        about: "the file that holds the NAS target's CHAP secret",
        needed: false,
        path: true,
        check: any_value,
    },
    Setting {
        key: "nas_initiator_name",
        about: "the iSCSI name cachedisk logs in to the NAS with on Linux and macOS (default \
                iqn.2026-12.local.cachedisk.client:HOSTNAME)",
        needed: false,
        path: false,
        check: |v| iscsi_name(v).map(|_| ()),
    },
];

impl BackendKind for Kind {
    fn name(&self) -> &'static str {
        "iscsi"
    }

    fn title(&self) -> &'static str {
        "NAS volume (TrueNAS or another iSCSI NAS)"
    }

    fn about(&self) -> &'static str {
        "A volume a NAS offers over iSCSI, such as a zvol shared by TrueNAS"
    }

    fn settings(&self) -> &'static [Setting] {
        &SETTINGS
    }

    fn configure(&self, s: &Settings) -> Result<Arc<dyn Backend>, String> {
        let serial = s.get("nas_serial").ok_or("set nas_serial")?.to_string();
        let chap = match (s.get("nas_chap_user"), s.path("nas_chap_secret_file")) {
            (Some(u), Some(f)) => Some((u.to_string(), f)),
            (None, None) => None,
            _ => return Err("set both nas_chap_user and nas_chap_secret_file, or neither".into()),
        };
        let login = match (s.get("nas_target"), s.get("nas_portal")) {
            (Some(target), Some(p)) => {
                let (address, port) = portal(p)?;
                Some(NasLogin { target: target.to_string(), address, port, chap })
            }
            (None, None) if chap.is_none() => None,
            (None, _) => return Err("nas_portal and nas_chap_* need nas_target".into()),
            (Some(_), None) => return Err("nas_target needs nas_portal".into()),
        };
        let initiator_name = s.get("nas_initiator_name").map(iscsi_name).transpose()?;
        let volume = Volume { serial, login, initiator_name, names: s.names, io: s.io };
        Ok(Arc::new(Iscsi::new(volume)))
    }

    fn setup(&self) -> Option<&'static dyn BackendSetup> {
        Some(&SETUP)
    }
}

/// What a drive's settings say about its iSCSI volume.
#[derive(Clone, Debug)]
pub(crate) struct Volume {
    /// The LUN's SCSI unit serial number.
    pub serial: String,
    /// The login: on Windows the service's own while Windows has none
    /// (optional); elsewhere the one cachedisk makes (needed).
    pub login: Option<NasLogin>,
    /// The iSCSI name cachedisk logs in with (Linux and macOS); `None`: one
    /// made from the host name.
    #[cfg_attr(windows, allow(dead_code))]
    pub initiator_name: Option<String>,
    #[cfg_attr(windows, allow(dead_code))]
    pub names: Names,
    /// How the disk is read and written (Windows).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub io: IoMode,
}

/// A drive's iSCSI volume.
#[derive(Debug)]
pub(crate) struct Iscsi {
    pub volume: Volume,
    /// The Windows service's own login while it waits for the disk.
    #[cfg(windows)]
    login_state: std::sync::Mutex<windows::LoginState>,
}

impl Iscsi {
    fn new(volume: Volume) -> Iscsi {
        Iscsi {
            volume,
            #[cfg(windows)]
            login_state: std::sync::Mutex::new(windows::LoginState::new()),
        }
    }
}

impl Backend for Iscsi {
    fn kind(&self) -> &'static dyn BackendKind {
        &KIND
    }

    fn id(&self) -> VolumeId {
        VolumeId { backend: KIND.name(), value: self.volume.serial.clone() }
    }

    fn describe(&self) -> String {
        match &self.volume.login {
            Some(l) if l.address.contains(':') => format!("{} at [{}]:{}", l.target, l.address, l.port),
            Some(l) => format!("{} at {}:{}", l.target, l.address, l.port),
            None => format!("serial {}", self.volume.serial),
        }
    }

    fn noun(&self) -> &'static str {
        "NAS volume"
    }

    fn place(&self) -> &'static str {
        "NAS"
    }

    /// On Windows the disk is taken offline first if it is not already; on
    /// Linux and macOS cachedisk logs in to it, with an ISID of its own
    /// (not `serve`'s).
    fn open(&self, how: OpenOptions) -> Result<(Arc<dyn Storage>, String), String> {
        #[cfg(windows)]
        {
            let (f, d) = windows::open_serial_disk(&self.volume.serial, self.volume.io, how.any_bus)?;
            Ok((Arc::new(f), windows::describe(&d)))
        }
        #[cfg(not(windows))]
        {
            let _ = how;
            initiator::open_once(&self.volume, &self.volume.serial)
        }
    }

    /// On Linux and macOS every login of this cache uses the ISID made from
    /// the cache's ID (see [`initiator`]).
    fn device(&self, cache_id: Option<&[u8]>) -> Result<(Arc<dyn NasDevice>, String), String> {
        #[cfg(windows)]
        {
            let _ = cache_id;
            let dev = windows::SerialDisk::new(self.volume.serial.clone(), self.volume.io);
            let desc = dev.open_first()?;
            Ok((Arc::new(dev), desc))
        }
        #[cfg(not(windows))]
        {
            let dev = initiator::IscsiNas::new(&self.volume, &self.volume.serial, cache_id)?;
            let desc = dev.open_first()?;
            Ok((Arc::new(dev), desc))
        }
    }

    /// The volume has no file to lock: a lock named after its serial
    /// number, as before there were backends.
    fn lock(&self) -> Result<Lock, String> {
        lock::lock_name(&self.volume.serial)
    }

    fn bring_up(&self, normal: bool) -> Option<String> {
        #[cfg(windows)]
        {
            let login = self.volume.login.as_ref()?;
            self.login_state.lock().unwrap_or_else(|e| e.into_inner()).tick(login, normal)
        }
        #[cfg(not(windows))]
        {
            let _ = normal;
            None
        }
    }

    fn note_connection(&self, connection: Option<String>) {
        match connection {
            Some(c) => info!("NAS login: {c}"),
            None => warn!(
                "cannot find the NAS disk's iSCSI session: a NAS restart that the initiator rides out will not be \
                 noticed"
            ),
        }
    }

    fn resized(&self) -> Result<(), String> {
        #[cfg(windows)]
        return windows::update_size(&self.volume.serial);
        #[cfg(not(windows))]
        Ok(())
    }

    fn files(&self) -> Vec<PathBuf> {
        self.volume.login.iter().filter_map(|l| l.chap.as_ref()).map(|(_, f)| f.clone()).collect()
    }

    fn facts(&self) -> Vec<(&'static str, String)> {
        let mut v = vec![("nas_serial", self.volume.serial.clone())];
        if let Some(l) = &self.volume.login {
            v.push(("nas_target", l.target.clone()));
            v.push(("nas_portal", format!("{}:{}", l.address, l.port)));
        }
        v
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// `address[:port]`, the port 3260 by default; an IPv6 address goes in
/// brackets when a port follows.
pub(crate) fn portal(v: &str) -> Result<(String, u16), String> {
    let bad = || format!("{v:?} is not address[:port]");
    let (host, port) = if let Some(rest) = v.strip_prefix('[') {
        let (h, after) = rest.split_once(']').ok_or_else(bad)?;
        match after.strip_prefix(':') {
            Some(p) => (h, Some(p)),
            None if after.is_empty() => (h, None),
            None => return Err(bad()),
        }
    } else {
        match v.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => (h, Some(p)),
            _ => (v, None),
        }
    };
    let port = match port {
        Some(p) => p.parse::<u16>().ok().filter(|&p| p > 0).ok_or_else(bad)?,
        None => 3260,
    };
    if host.is_empty() || host.contains(char::is_whitespace) {
        return Err(bad());
    }
    Ok((host.to_string(), port))
}

/// An iSCSI name (RFC 3720, 3.2.6): `iqn.`, `eui.` or `naa.` and then
/// letters, digits, `-`, `.` and `:`. Names are compared without regard to
/// case, so it is kept in lower case.
pub(crate) fn iscsi_name(v: &str) -> Result<String, String> {
    let n = v.to_ascii_lowercase();
    let ok_prefix = ["iqn.", "eui.", "naa."].iter().any(|p| n.starts_with(p) && n.len() > p.len());
    let ok_chars = n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | ':'));
    if !ok_prefix || !ok_chars || n.len() > 223 {
        return Err(format!(
            "{v:?} is not an iSCSI name (such as iqn.2026-12.local.cachedisk.client:mybox: letters, digits, '-', \
             '.' and ':')"
        ));
    }
    Ok(n)
}

struct Setup;

static SETUP: Setup = Setup;

static QUESTIONS: [Question; 3] = [
    Question {
        key: "nas_portal",
        title: "NAS address",
        about: "The NAS's address or host name, and its iSCSI port if not 3260",
        answer: AnswerKind::Text,
        needed: true,
        with: None,
    },
    Question {
        key: "nas_chap_user",
        title: "CHAP user name",
        about: "If the NAS target asks for CHAP: the user name set on it",
        answer: AnswerKind::Text,
        needed: false,
        with: None,
    },
    Question {
        key: "nas_chap_secret",
        title: "CHAP secret",
        about: "The CHAP secret set on the NAS target, 12 to 16 characters",
        answer: AnswerKind::Secret,
        needed: false,
        with: Some("nas_chap_user"),
    },
];

impl BackendSetup for Setup {
    fn questions(&self) -> &'static [Question] {
        &QUESTIONS
    }

    /// Discovery, then a look at each target's LUN 0 (as nas-find does).
    fn find(&self, answers: &Answers) -> Result<Found, String> {
        let portal = answers.get("nas_portal").ok_or("the NAS's address is needed (nas_portal)")?;
        let mut o = LoginOptions::new(portal.trim(), "", find::initiator_name());
        o.login_timeout = Duration::from_secs(10);
        o.command_timeout = Duration::from_secs(30);
        if let Some(user) = answers.get("nas_chap_user") {
            let secret = answers.get("nas_chap_secret").ok_or("with a CHAP user name, give its secret too")?;
            chap_secret(secret)?;
            o.chap = Some((user.clone(), secret.as_bytes().to_vec()));
        }
        let found = find::find(&o)?;
        Ok(Found {
            about: vec![("portal", find::iscsi_initiator_portal(&o.portal)), ("initiator", o.initiator.clone())],
            candidates: found.into_iter().map(candidate).collect(),
        })
    }

    fn request(&self, m: &mut BTreeMap<String, String>) -> Result<Box<dyn Pick>, String> {
        let mut need = |k: &str| m.remove(k).ok_or_else(|| format!("the request has no {k}"));
        let portal = crate::setup::plain("nas_portal", &need("nas_portal")?, 255)?;
        let target = iscsi_name(&need("nas_target")?)?;
        let serial = crate::setup::plain("nas_serial", &need("nas_serial")?, 64)?;
        let chap = match (m.remove("nas_chap_user"), m.remove("nas_chap_secret")) {
            (Some(u), Some(s)) => {
                let u = crate::setup::plain("nas_chap_user", &u, 223)?;
                chap_secret(&s)?;
                Some((u, s))
            }
            (None, None) => None,
            _ => return Err("give both nas_chap_user and nas_chap_secret, or neither".into()),
        };
        Ok(Box::new(Picked { portal, target, serial, chap }))
    }

    /// On Windows the login to the NAS target ends too, unless another
    /// drive uses the same target. On Linux and macOS the service's own
    /// login ended with it.
    fn release(&self, backend: &dyn Backend, others: &[Arc<dyn Backend>]) {
        #[cfg(windows)]
        if let Some(me) = backend.as_any().downcast_ref::<Iscsi>() {
            let others: Vec<&Volume> =
                others.iter().filter_map(|b| b.as_any().downcast_ref::<Iscsi>()).map(|i| &i.volume).collect();
            windows::release(&me.volume, &others);
        }
        #[cfg(not(windows))]
        let _ = (backend, others);
    }
}

/// One target as `volumes iscsi` lists it.
/// A CHAP secret as the Windows initiator and TrueNAS take it; checked
/// before a search too, where one they cannot take would only show as a
/// refused login.
fn chap_secret(s: &str) -> Result<(), String> {
    if !(12..=16).contains(&s.len()) || !s.chars().all(|c| c.is_ascii_graphic()) {
        return Err("nas_chap_secret must be 12 to 16 printable characters without spaces".into());
    }
    Ok(())
}

/// A drive name from a target's name: its last part (TrueNAS's target
/// name, after the IQN's colon).
fn target_name(target: &str) -> Option<String> {
    super::drive_name_from(target.rsplit([':', '.']).next().unwrap_or(target))
}

fn candidate(f: find::Found) -> Candidate {
    let addresses = f.addresses.join(", ");
    let name = target_name(&f.target);
    match f.volume {
        Ok((info, contents)) => {
            let serial = info.serial.clone().filter(|s| !s.is_empty());
            let blocked = if !info.block_size.is_power_of_two() || !(512..=4096).contains(&info.block_size) {
                Some(format!("it has {}-byte blocks; cachedisk needs 512 to 4096", info.block_size))
            } else if serial.is_none() {
                Some("it has no serial number, which cachedisk finds it by".to_string())
            } else if matches!(&contents, Contents::Other(w) if w.starts_with("too small")) {
                Some("it is too small".to_string())
            } else {
                None
            };
            let mut pick = vec![("nas_target", f.target.clone())];
            pick.extend(serial.clone().map(|s| ("nas_serial", s)));
            Candidate {
                pick,
                named: f.target.clone(),
                detail: format!(
                    "{} {}, serial {}, at {addresses}",
                    info.vendor,
                    info.product,
                    serial.as_deref().unwrap_or("?")
                ),
                title: f.target,
                size: Some(info.size()),
                sector: Some(info.block_size),
                erases: match &contents {
                    Contents::Other(what) => Some(format!("what it holds ({what})")),
                    _ => None,
                },
                warnings: if info.unmap {
                    Vec::new()
                } else {
                    vec!["not thin: deleted files will not free space on the NAS".to_string()]
                },
                contents: Ok(contents),
                blocked,
                volume: serial.map(|s| VolumeId { backend: KIND.name(), value: s }),
                in_use_by: None,
                name,
            }
        }
        Err(e) => Candidate {
            name,
            pick: vec![("nas_target", f.target.clone())],
            named: f.target.clone(),
            title: f.target,
            detail: format!("at {addresses}"),
            size: None,
            sector: None,
            contents: Err(e.clone()),
            erases: None,
            warnings: Vec::new(),
            blocked: Some(e),
            volume: None,
            in_use_by: None,
        },
    }
}

/// A NAS volume picked for a new drive.
#[derive(Debug)]
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
struct Picked {
    /// `address[:port]`, as the request gives it (the settings check it).
    portal: String,
    target: String,
    /// The volume's SCSI serial number, as nas-find showed it: setup checks
    /// that the target's disk has it.
    serial: String,
    /// One-way CHAP: our CHAP name and the target's secret.
    chap: Option<(String, String)>,
}

impl Pick for Picked {
    fn named(&self) -> &str {
        &self.target
    }

    fn id(&self) -> VolumeId {
        VolumeId { backend: KIND.name(), value: self.serial.clone() }
    }

    fn settings(&self, dir: &Path, name: &str) -> PickSettings {
        let mut lines =
            format!("nas_serial = {}\nnas_target = {}\nnas_portal = {}\n", self.serial, self.target, self.portal);
        let mut files = Vec::new();
        if let Some((user, secret)) = &self.chap {
            let file = dir.join(format!("{name}-nas-chap.txt"));
            lines += &format!("nas_chap_user = {user}\nnas_chap_secret_file = {}\n", file.display());
            files.push((file, secret.clone()));
        }
        PickSettings { lines, files }
    }

    fn start(&self) -> Result<(), String> {
        #[cfg(windows)]
        return windows::start_initiator();
        #[cfg(not(windows))]
        Ok(())
    }

    /// On Windows: logs in and waits for the disk. On Linux and macOS the
    /// login comes with opening the volume, right after.
    fn reach(&self, _: &Reach, undo: &mut Vec<UndoStep>) -> Result<(), String> {
        #[cfg(windows)]
        {
            let (address, port) = portal(&self.portal)?;
            let chap = self.chap.as_ref().map(|(u, s)| (u.as_str(), s.as_bytes()));
            if let Some(id) = windows::log_in(&self.target, &address, port, chap)? {
                undo.push(Box::new(move || windows::log_out(&id)));
            }
            windows::wait_for_disk(&self.serial)
        }
        #[cfg(not(windows))]
        {
            let _ = undo;
            crate::setup::step(&format!("Logging in to {} on the NAS", self.target));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configure(values: &[(&'static str, &str)]) -> Result<Arc<dyn Backend>, String> {
        let values: BTreeMap<_, _> = values.iter().map(|(k, v)| (*k, v.to_string())).collect();
        KIND.configure(&Settings::new(values, Path::new("/etc/cachedisk"), Names::Cachedisk, IoMode::Overlapped))
    }

    fn volume(b: &Arc<dyn Backend>) -> &Volume {
        &b.as_any().downcast_ref::<Iscsi>().unwrap().volume
    }

    #[test]
    fn a_volume_and_its_login() {
        let b = configure(&[
            ("nas_serial", "6589CFC000000A1B"),
            ("nas_target", "iqn.2005-10.org.freenas.ctl:media"),
            ("nas_portal", "[fd00::6]:3261"),
            ("nas_chap_user", "mypc"),
            ("nas_chap_secret_file", "media-nas-chap.txt"),
            ("nas_initiator_name", "IQN.2026-12.local.cachedisk.client:Box"),
        ])
        .unwrap();
        let v = volume(&b);
        let secret = PathBuf::from("/etc/cachedisk/media-nas-chap.txt");
        assert_eq!(
            v.login,
            Some(NasLogin {
                target: "iqn.2005-10.org.freenas.ctl:media".into(),
                address: "fd00::6".into(),
                port: 3261,
                chap: Some(("mypc".into(), secret.clone())),
            })
        );
        assert_eq!(v.initiator_name.as_deref(), Some("iqn.2026-12.local.cachedisk.client:box"));
        assert_eq!(b.id(), VolumeId { backend: "iscsi", value: "6589CFC000000A1B".into() });
        assert_eq!((b.files(), b.paths()), (vec![secret.clone()], vec![secret]));
        assert_eq!(
            b.facts(),
            [
                ("nas_serial", "6589CFC000000A1B".to_string()),
                ("nas_target", "iqn.2005-10.org.freenas.ctl:media".into()),
                ("nas_portal", "fd00::6:3261".into()),
            ]
        );
        assert_eq!(b.describe(), "iqn.2005-10.org.freenas.ctl:media at [fd00::6]:3261");
        let b = configure(&[("nas_serial", "a")]).unwrap();
        assert_eq!((volume(&b).login.as_ref(), b.files(), b.facts().len()), (None, vec![], 1));
        assert_eq!(b.describe(), "serial a");
        assert!(configure(&[("nas_serial", "a"), ("nas_target", "t")]).unwrap_err().contains("needs nas_portal"));
        assert!(configure(&[("nas_serial", "a"), ("nas_chap_user", "u")]).unwrap_err().contains("both"));
    }

    fn request(text: &str) -> Result<Box<dyn Pick>, String> {
        let mut m: BTreeMap<String, String> = text
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
            .collect();
        let p = SETUP.request(&mut m)?;
        assert!(m.is_empty(), "keys left: {m:?}");
        Ok(p)
    }

    #[test]
    fn a_picked_volume_and_the_settings_it_makes() {
        let p = request(
            "nas_portal = 192.0.2.10:3260\nnas_target = IQN.2005-10.org.freenas.ctl:Media\nnas_serial = 6589cfc\n\
             nas_chap_user = mypc\nnas_chap_secret = abc#def=ghi123",
        )
        .unwrap();
        assert_eq!(p.named(), "iqn.2005-10.org.freenas.ctl:media");
        assert_eq!(p.id(), VolumeId { backend: "iscsi", value: "6589cfc".into() });
        let s = p.settings(Path::new("/etc/cachedisk"), "media");
        let secret = Path::new("/etc/cachedisk").join("media-nas-chap.txt");
        assert_eq!(
            s.lines,
            format!(
                "nas_serial = 6589cfc\nnas_target = iqn.2005-10.org.freenas.ctl:media\nnas_portal = 192.0.2.10:3260\n\
                 nas_chap_user = mypc\nnas_chap_secret_file = {}\n",
                secret.display()
            )
        );
        assert_eq!(s.files, [(secret, "abc#def=ghi123".to_string())]);
        let p = request("nas_portal = nas.lan\nnas_target = iqn.x:y\nnas_serial = s").unwrap();
        assert!(p.settings(Path::new("/c"), "d").files.is_empty());
        assert!(request("nas_target = iqn.x:y\nnas_serial = s").unwrap_err().contains("no nas_portal"));
        assert!(request("nas_portal = a b\nnas_target = iqn.x:y\nnas_serial = s").unwrap_err().contains("printable"));
        assert!(request("nas_portal = n\nnas_target = y\nnas_serial = s").unwrap_err().contains("iSCSI name"));
    }

    #[test]
    fn a_search_checks_the_chap_secret_first() {
        let answers = |secret: &str| {
            Answers::from([
                ("nas_portal", "192.0.2.10".to_string()),
                ("nas_chap_user", "mypc".into()),
                ("nas_chap_secret", secret.into()),
            ])
        };
        // Refused before any login is tried (192.0.2.10 answers nobody).
        for bad in ["short", "seventeen-chars-x", "twelve chars"] {
            let e = SETUP.find(&answers(bad)).err().unwrap();
            assert!(e.contains("12 to 16 printable characters"), "{bad:?}: {e}");
        }
        let mut no_secret = answers("x");
        no_secret.remove("nas_chap_secret");
        assert!(SETUP.find(&no_secret).err().unwrap().contains("give its secret too"));
    }

    #[test]
    fn drive_names_from_target_names() {
        assert_eq!(target_name("iqn.2005-10.org.freenas.ctl:media").as_deref(), Some("media"));
        assert_eq!(target_name("iqn.2005-10.org.freenas.ctl:cachedisk-games").as_deref(), Some("games"));
        assert_eq!(target_name("iqn.2000-01.com.synology:ds918.Target-1").as_deref(), Some("target-1"));
        assert_eq!(target_name("iqn.2005-10.org.freenas.ctl:my_media"), None);
    }

    #[test]
    fn names_and_portals() {
        assert_eq!(portal("nas.lan").unwrap(), ("nas.lan".to_string(), 3260));
        assert_eq!(portal("[fd00::6]").unwrap(), ("fd00::6".to_string(), 3260));
        for bad in ["", "a:0", "a:x", "[fd00::6", "[fd00::6]x", "a b"] {
            assert!(portal(bad).is_err(), "{bad:?}");
        }
        assert!(iscsi_name("iqn.").is_err() && iscsi_name("naa.60a98000").is_ok());
    }
}
