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
use crate::setup::plain;
use cachedisk_engine::{IoMode, NasDevice, Storage};
use iscsi_target::{info, warn};
use std::any::Any;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A login to the NAS: on Windows the one the service makes when Windows has no session to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NasLogin {
    /// The NAS target's IQN.
    pub target: String,
    /// Without brackets around an IPv6 address.
    pub address: String,
    pub port: u16,
    /// Our CHAP name, and the file with the target's secret.
    pub chap: Option<(String, PathBuf)>,
}

impl NasLogin {
    /// `address:port`, with an IPv6 address in brackets.
    fn portal(&self) -> String {
        if self.address.contains(':') {
            format!("[{}]:{}", self.address, self.port)
        } else {
            format!("{}:{}", self.address, self.port)
        }
    }
}

pub(crate) struct Kind;

pub(crate) static KIND: Kind = Kind;

const fn optional(key: &'static str, about: &'static str, check: fn(&str) -> Result<(), String>) -> Setting {
    Setting { key, about, needed: false, path: false, check }
}

static SETTINGS: [Setting; 6] = [
    Setting {
        needed: true,
        ..optional("nas_serial", "the volume's SCSI serial number, as nas-find shows it", any_value)
    },
    optional(
        "nas_target",
        "the NAS target's iSCSI name (on Linux and macOS cachedisk logs in to it; on Windows the service does when \
         Windows has no session to it)",
        any_value,
    ),
    optional("nas_portal", "the NAS's address[:port] (port 3260 by default)", |v| portal(v).map(drop)),
    optional("nas_chap_user", "the CHAP user name the NAS target takes, with nas_chap_secret_file", any_value),
    Setting {
        path: true,
        ..optional("nas_chap_secret_file", "the file that holds the NAS target's CHAP secret", any_value)
    },
    optional(
        "nas_initiator_name",
        "the iSCSI name cachedisk logs in to the NAS with on Linux and macOS (default \
         iqn.2026-12.local.cachedisk.client:HOSTNAME)",
        |v| iscsi_name(v).map(drop),
    ),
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
            (None, None) => None,
            (Some(user), Some(file)) => Some((user.to_string(), file)),
            _ => return Err("set both nas_chap_user and nas_chap_secret_file, or neither".into()),
        };
        let login = match (s.get("nas_target"), s.get("nas_portal")) {
            (Some(target), Some(p)) => {
                let (address, port) = portal(p)?;
                Some(NasLogin { target: target.into(), address, port, chap })
            }
            (Some(_), None) => return Err("nas_target needs nas_portal".into()),
            (None, None) if chap.is_none() => None,
            (None, _) => return Err("nas_portal and nas_chap_* need nas_target".into()),
        };
        let initiator_name = s.get("nas_initiator_name").map(iscsi_name).transpose()?;
        Ok(Arc::new(Iscsi {
            volume: Volume { serial, login, initiator_name, names: s.names, io: s.io },
            #[cfg(windows)]
            login_state: std::sync::Mutex::new(windows::LoginState::new()),
        }))
    }

    fn setup(&self) -> Option<&'static dyn BackendSetup> {
        Some(&SETUP)
    }
}

/// What a drive's settings say about its iSCSI volume.
#[derive(Clone, Debug)]
pub(crate) struct Volume {
    pub serial: String,
    /// The login: on Windows the service's own while Windows has none (optional); elsewhere the one cachedisk
    /// makes (needed).
    pub login: Option<NasLogin>,
    /// `None`: one made from the host name.
    #[cfg_attr(windows, allow(dead_code))]
    pub initiator_name: Option<String>,
    #[cfg_attr(windows, allow(dead_code))]
    pub names: Names,
    /// How Windows reads and writes the disk.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub io: IoMode,
}

#[derive(Debug)]
pub(crate) struct Iscsi {
    pub volume: Volume,
    /// The Windows service's own login while it waits for the disk.
    #[cfg(windows)]
    login_state: std::sync::Mutex<windows::LoginState>,
}

fn volume_id(serial: &str) -> VolumeId {
    VolumeId { backend: KIND.name(), value: serial.into() }
}

impl Backend for Iscsi {
    fn kind(&self) -> &'static dyn BackendKind {
        &KIND
    }

    fn id(&self) -> VolumeId {
        volume_id(&self.volume.serial)
    }

    fn describe(&self) -> String {
        match &self.volume.login {
            Some(l) => format!("{} at {}", l.target, l.portal()),
            None => format!("serial {}", self.volume.serial),
        }
    }

    fn noun(&self) -> &'static str {
        "NAS volume"
    }

    fn place(&self) -> &'static str {
        "NAS"
    }

    /// On Windows this takes the disk offline first.
    #[cfg(windows)]
    fn open(&self, how: OpenOptions) -> Result<(Arc<dyn Storage>, String), String> {
        let (f, d) = windows::open_serial_disk(&self.volume.serial, self.volume.io, how.any_bus)?;
        Ok((Arc::new(f), windows::describe(&d)))
    }

    #[cfg(not(windows))]
    fn open(&self, _: OpenOptions) -> Result<(Arc<dyn Storage>, String), String> {
        initiator::open_once(&self.volume, &self.volume.serial)
    }

    /// On Linux and macOS every login of this cache uses the ISID made from the cache's ID (see
    /// [`initiator`]).
    fn device(&self, cache_id: Option<&[u8]>) -> Result<(Arc<dyn NasDevice>, String), String> {
        #[cfg(windows)]
        let dev = {
            let _ = cache_id;
            windows::SerialDisk::new(self.volume.serial.clone(), self.volume.io)
        };
        #[cfg(not(windows))]
        let dev = initiator::IscsiNas::new(&self.volume, &self.volume.serial, cache_id)?;
        let desc = dev.open_first()?;
        Ok((Arc::new(dev), desc))
    }

    /// The lock's name is from before there were backends, so that older versions respect it.
    fn lock(&self) -> Result<Lock, String> {
        lock::lock_name(&self.volume.serial)
    }

    #[cfg(windows)]
    fn bring_up(&self, normal: bool) -> Option<String> {
        let login = self.volume.login.as_ref()?;
        self.login_state.lock().unwrap_or_else(|e| e.into_inner()).tick(login, normal)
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

    #[cfg(windows)]
    fn resized(&self) -> Result<(), String> {
        windows::update_size(&self.volume.serial)
    }

    fn files(&self) -> Vec<PathBuf> {
        let chap = self.volume.login.as_ref().and_then(|l| l.chap.as_ref());
        chap.map(|(_, file)| file.clone()).into_iter().collect()
    }

    fn facts(&self) -> Vec<(&'static str, String)> {
        let mut facts = vec![("nas_serial", self.volume.serial.clone())];
        if let Some(l) = &self.volume.login {
            facts.push(("nas_target", l.target.clone()));
            facts.push(("nas_portal", format!("{}:{}", l.address, l.port)));
        }
        facts
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Splits `address[:port]`, port 3260 by default. An IPv6 address needs brackets only before a port, and
/// loses them.
pub(crate) fn portal(v: &str) -> Result<(String, u16), String> {
    let split = || {
        let (host, port) = match v.strip_prefix('[') {
            Some(rest) => match rest.split_once(']')? {
                (host, "") => (host, None),
                (host, after) => (host, Some(after.strip_prefix(':')?)),
            },
            None => match v.split_once(':') {
                Some((host, port)) if !port.contains(':') => (host, Some(port)),
                _ => (v, None),
            },
        };
        let port = port.map_or(Some(3260), |p| p.parse().ok().filter(|&p| p > 0))?;
        (!host.is_empty() && !host.contains(char::is_whitespace)).then(|| (host.to_string(), port))
    };
    split().ok_or_else(|| format!("{v:?} is not address[:port]"))
}

/// An iSCSI name (RFC 3720, 3.2.6), in lower case: names compare without regard to case.
pub(crate) fn iscsi_name(v: &str) -> Result<String, String> {
    let n = v.to_ascii_lowercase();
    let known = ["iqn.", "eui.", "naa."].iter().any(|p| n.strip_prefix(p).is_some_and(|rest| !rest.is_empty()));
    if known && n.len() <= 223 && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"-.:".contains(&b)) {
        return Ok(n);
    }
    Err(format!(
        "{v:?} is not an iSCSI name (such as iqn.2026-12.local.cachedisk.client:mybox: letters, digits, '-', '.' and \
         ':')"
    ))
}

fn usable_blocks(size: u32) -> bool {
    size.is_power_of_two() && (512..=4096).contains(&size)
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

    fn find(&self, answers: &Answers) -> Result<Found, String> {
        let portal = answers.get("nas_portal").ok_or("the NAS's address is needed (nas_portal)")?;
        let initiator = find::initiator_name();
        let chap = match answers.get("nas_chap_user") {
            Some(user) => {
                let secret = answers.get("nas_chap_secret").ok_or("with a CHAP user name, give its secret too")?;
                check_secret(secret)?;
                Some((user.clone(), secret.clone().into_bytes()))
            }
            None => None,
        };
        let o = find::search(portal, initiator, chap);
        let candidates = find::find(&o)?.into_iter().map(candidate).collect();
        let about = vec![("portal", find::iscsi_initiator_portal(&o.portal)), ("initiator", o.initiator)];
        Ok(Found { about, candidates })
    }

    fn request(&self, m: &mut BTreeMap<String, String>) -> Result<Box<dyn Pick>, String> {
        let mut need = |k: &str| m.remove(k).ok_or_else(|| format!("the request has no {k}"));
        let portal = plain("nas_portal", &need("nas_portal")?, 255)?;
        let target = iscsi_name(&need("nas_target")?)?;
        let serial = plain("nas_serial", &need("nas_serial")?, 64)?;
        let chap = match (m.remove("nas_chap_user"), m.remove("nas_chap_secret")) {
            (None, None) => None,
            (Some(user), Some(secret)) => {
                let user = plain("nas_chap_user", &user, 223)?;
                check_secret(&secret)?;
                Some((user, secret))
            }
            _ => return Err("give both nas_chap_user and nas_chap_secret, or neither".into()),
        };
        Ok(Box::new(Picked { portal, target, serial, chap }))
    }

    /// On Windows the login to the NAS target ends too, unless another drive uses the same target. On Linux
    /// and macOS the service's own login ended with it.
    #[cfg(windows)]
    fn release(&self, backend: &dyn Backend, others: &[Arc<dyn Backend>]) {
        fn volume(b: &dyn Backend) -> Option<&Volume> {
            b.as_any().downcast_ref::<Iscsi>().map(|i| &i.volume)
        }
        if let Some(me) = volume(backend) {
            let others: Vec<&Volume> = others.iter().filter_map(|b| volume(&**b)).collect();
            windows::release(me, &others);
        }
    }
}

/// What the Windows initiator and TrueNAS take. A search checks it too: there a bad one would only show as
/// a refused login.
fn check_secret(s: &str) -> Result<(), String> {
    if (12..=16).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic()) {
        return Ok(());
    }
    Err("nas_chap_secret must be 12 to 16 printable characters without spaces".into())
}

/// A drive name from the last part of a target's name.
fn target_name(target: &str) -> Option<String> {
    super::drive_name_from(target.rsplit([':', '.']).next()?)
}

fn candidate(f: find::Found) -> Candidate {
    let addresses = f.addresses.join(", ");
    let mut c = Candidate {
        name: target_name(&f.target),
        pick: vec![("nas_target", f.target.clone())],
        named: f.target.clone(),
        title: f.target,
        detail: format!("at {addresses}"),
        size: None,
        sector: None,
        contents: Err(String::new()),
        erases: None,
        warnings: Vec::new(),
        blocked: None,
        volume: None,
        in_use_by: None,
    };
    let (info, contents) = match f.volume {
        Ok(volume) => volume,
        Err(e) => {
            c.blocked = Some(e.clone());
            c.contents = Err(e);
            return c;
        }
    };
    let serial = info.serial.as_deref().filter(|s| !s.is_empty());
    let shown = serial.unwrap_or("?");
    c.detail = format!("{} {}, serial {shown}, at {addresses}", info.vendor, info.product);
    c.size = Some(info.size());
    c.sector = Some(info.block_size);
    let other = match &contents {
        Contents::Other(what) => Some(what),
        _ => None,
    };
    c.erases = other.map(|what| format!("what it holds ({what})"));
    if !info.unmap {
        c.warnings.push("not thin: deleted files will not free space on the NAS".into());
    }
    c.blocked = if !usable_blocks(info.block_size) {
        Some(format!("it has {}-byte blocks; cachedisk needs 512 to 4096", info.block_size))
    } else if serial.is_none() {
        Some("it has no serial number, which cachedisk finds it by".into())
    } else if other.is_some_and(|what| what.starts_with("too small")) {
        Some("it is too small".into())
    } else {
        None
    };
    c.pick.extend(serial.map(|s| ("nas_serial", s.into())));
    c.volume = serial.map(volume_id);
    c.contents = Ok(contents);
    c
}

/// A NAS volume picked for a new drive.
#[derive(Debug)]
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
struct Picked {
    /// `address[:port]`, not checked: the settings check it.
    portal: String,
    target: String,
    serial: String,
    /// Our CHAP name and the target's secret.
    chap: Option<(String, String)>,
}

impl Pick for Picked {
    fn named(&self) -> &str {
        &self.target
    }

    fn id(&self) -> VolumeId {
        volume_id(&self.serial)
    }

    fn settings(&self, dir: &Path, name: &str) -> PickSettings {
        let Picked { portal, target, serial, chap } = self;
        let mut s = PickSettings {
            lines: format!("nas_serial = {serial}\nnas_target = {target}\nnas_portal = {portal}\n"),
            files: Vec::new(),
        };
        if let Some((user, secret)) = chap {
            let file = dir.join(format!("{name}-nas-chap.txt"));
            s.lines += &format!("nas_chap_user = {user}\nnas_chap_secret_file = {}\n", file.display());
            s.files.push((file, secret.clone()));
        }
        s
    }

    #[cfg(windows)]
    fn start(&self) -> Result<(), String> {
        windows::start_initiator()
    }

    #[cfg(windows)]
    fn reach(&self, _: &Reach, undo: &mut Vec<UndoStep>) -> Result<(), String> {
        let (address, port) = portal(&self.portal)?;
        let chap = self.chap.as_ref().map(|(user, secret)| (user.as_str(), secret.as_bytes()));
        if let Some(id) = windows::log_in(&self.target, &address, port, chap)? {
            undo.push(Box::new(move || windows::log_out(&id)));
        }
        windows::wait_for_disk(&self.serial)
    }

    /// The login itself comes with opening the volume, right after.
    #[cfg(not(windows))]
    fn reach(&self, _: &Reach, _: &mut Vec<UndoStep>) -> Result<(), String> {
        crate::setup::step(&format!("Logging in to {} on the NAS", self.target));
        Ok(())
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
