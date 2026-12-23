//! The `nbd` backend: a drive's data on an export of an NBD server. The
//! Network Block Device protocol is what nbdkit, qemu-nbd and nbd-server
//! speak, and what many storage systems can serve: through it cachedisk
//! reaches storage it has no backend of its own for.
//!
//! ```text
//! backend = nbd
//! nbd_address = nbd.lan:10809     # or [IPv6 address]:port, or unix:/run/nbd.sock
//! nbd_export = media              # optional: the server's default export
//! nbd_settle = 5                  # optional: seconds, see below
//! ```
//!
//! The server is someone else's program, started by the system's service
//! manager; serve waits for it as for a NAS. The export must take flushes
//! (`NBD_FLAG_SEND_FLUSH`): cachedisk frees space in its write log only once
//! the server has said that what was written is safe. NBD has no login and
//! is not encrypted here, so the server belongs on this computer (a Unix
//! socket, or a loopback address) or on a network you trust.
//!
//! A connection that ends while writes are in flight leaves the server
//! free to carry some of them out later: writes on the next connection,
//! and the first ones after start, wait `nbd_settle` seconds first, so
//! that no late write lands on top of a newer one.

mod client;
pub(crate) mod proto;
#[cfg(test)]
pub(crate) mod testserver;

use super::{
    contents_of, drive_name_from, Answers, Backend, BackendKind, BackendSetup, Candidate, Contents, Defaults, Found,
    OpenOptions, Pick, PickSettings, Question, Reach, Setting, Settings, UndoStep, VolumeId,
};
use crate::admin::fmt_size;
use cachedisk_engine::{NasDevice, Storage};
use client::{Conn, Gate};
use iscsi_target::info;
use proto::{Address, Export, Listed};
use std::any::Any;
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The backend's name in settings and volume IDs.
const KIND_NAME: &str = "nbd";

/// How long connecting and opening an export may take.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// The same, when the engine opens the export again: it gives up on the
/// attempt after 5 s at most.
const REOPEN_TIMEOUT: Duration = Duration::from_secs(4);

/// `nbd_settle`'s default.
const SETTLE: Duration = Duration::from_secs(5);

/// Bytes fetched for a read the cache misses when the server says its
/// export is on a hard disk.
const HARD_DISK_FETCH: u32 = 256 << 10;

/// The most exports `volumes nbd` looks into.
const MAX_LOOKED: usize = 64;

const MIB: u64 = 1 << 20;

pub(crate) struct Kind;

pub(crate) static KIND: Kind = Kind;

static SETTINGS: [Setting; 3] = [
    Setting {
        key: "nbd_address",
        about: "the NBD server: host[:port] (port 10809 by default), [IPv6 address]:port, or on Linux and macOS \
                unix:/path/to/socket",
        needed: true,
        path: false,
        check: |v| Address::parse(v).map(|_| ()),
    },
    Setting {
        key: "nbd_export",
        about: "the export's name (default: the server's default export)",
        needed: false,
        path: false,
        check: export_name,
    },
    Setting {
        key: "nbd_settle",
        about: "seconds that writes wait after a connection ended with writes in flight, and after start, so that \
                the server carries out the ones it has first (default 5; 0 to 60)",
        needed: false,
        path: false,
        check: |v| settle(v).map(|_| ()),
    },
];

/// An export name a settings file can hold.
fn export_name(v: &str) -> Result<(), String> {
    if v.len() > proto::MAX_NAME {
        return Err(format!("nbd_export is longer than NBD allows ({} bytes)", proto::MAX_NAME));
    }
    if v.contains(['#', '\n', '\r']) || v.trim() != v {
        return Err("nbd_export cannot hold \"#\", a line break, or spaces at either end (a settings file could not \
                    keep them)"
            .into());
    }
    Ok(())
}

fn settle(v: &str) -> Result<Duration, String> {
    match v.parse::<u64>() {
        Ok(s) if s <= 60 => Ok(Duration::from_secs(s)),
        _ => Err("nbd_settle must be a number of seconds from 0 to 60".into()),
    }
}

impl BackendKind for Kind {
    fn name(&self) -> &'static str {
        KIND_NAME
    }

    fn title(&self) -> &'static str {
        "NBD export"
    }

    fn about(&self) -> &'static str {
        "An export of an NBD server (nbdkit, qemu-nbd, nbd-server and others): any storage served over the Network \
         Block Device protocol"
    }

    fn settings(&self) -> &'static [Setting] {
        &SETTINGS
    }

    fn configure(&self, s: &Settings) -> Result<Arc<dyn Backend>, String> {
        let addr = Address::parse(s.get("nbd_address").ok_or("set nbd_address")?)?;
        let export = s.get("nbd_export").unwrap_or("").to_string();
        let settle = s.get("nbd_settle").map(settle).transpose()?.unwrap_or(SETTLE);
        Ok(Arc::new(Nbd { addr, export, gate: Arc::new(Gate::new(settle)), rotational: Mutex::new(None) }))
    }

    fn setup(&self) -> Option<&'static dyn BackendSetup> {
        Some(&SETUP)
    }
}

/// A drive's volume on an NBD export.
#[derive(Debug)]
pub(crate) struct Nbd {
    pub addr: Address,
    /// "" for the server's default export.
    pub export: String,
    gate: Arc<Gate>,
    /// Whether the server says the export is on a hard disk, as last opened.
    rotational: Mutex<Option<bool>>,
}

impl Nbd {
    fn connect(&self, timeout: Duration) -> Result<(Conn, String), String> {
        let c = Conn::open(&self.addr, &self.export, timeout, self.gate.clone())?;
        *self.rotational.lock().unwrap() = Some(c.export().rotational());
        let desc = describe(&self.addr.uri(&self.export), c.export());
        Ok((c, desc))
    }
}

/// "nbd://nbd.lan:10809/media (100.0 GiB, 512-byte sectors)".
fn describe(uri: &str, e: &Export) -> String {
    let mut s = format!("{uri} ({}, {}-byte sectors", fmt_size(e.usable_size()), e.sector());
    if e.rotational() {
        s += ", on a hard disk";
    }
    if !e.trims() {
        s += ", without trims";
    }
    s + ")"
}

impl Backend for Nbd {
    fn kind(&self) -> &'static dyn BackendKind {
        &KIND
    }

    /// The export's NBD URI.
    fn id(&self) -> VolumeId {
        VolumeId { backend: KIND_NAME, value: self.addr.uri(&self.export) }
    }

    fn describe(&self) -> String {
        match self.export.as_str() {
            "" => format!("the default export at {}", self.addr),
            e => format!("{e} at {}", self.addr),
        }
    }

    fn noun(&self) -> &'static str {
        "NBD export"
    }

    fn place(&self) -> &'static str {
        "NBD server"
    }

    /// A server on a Unix socket or a loopback address needs no network.
    fn needs_network(&self) -> bool {
        !self.addr.is_local()
    }

    fn open(&self, _: OpenOptions) -> Result<(Arc<dyn Storage>, String), String> {
        let (c, desc) = self.connect(OPEN_TIMEOUT)?;
        Ok((Arc::new(c), desc))
    }

    fn device(&self, _cache_id: Option<&[u8]>) -> Result<(Arc<dyn NasDevice>, String), String> {
        let (c, desc) = self.connect(OPEN_TIMEOUT)?;
        let device = NbdDevice {
            addr: self.addr.clone(),
            export: self.export.clone(),
            gate: self.gate.clone(),
            first: Mutex::new(Some(Arc::new(c))),
        };
        Ok((Arc::new(device), desc))
    }

    fn defaults(&self) -> Defaults {
        match *self.rotational.lock().unwrap() {
            Some(true) => Defaults { fetch_unit: HARD_DISK_FETCH, ..Defaults::default() },
            _ => Defaults::default(),
        }
    }

    fn facts(&self) -> Vec<(&'static str, String)> {
        vec![("nbd_address", self.addr.to_string()), ("nbd_export", self.export.clone())]
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The export for serve: every open after the first is a new connection,
/// which the engine treats as a new incarnation (the server may have lost
/// what was not flushed), and writes on it wait for the gate.
struct NbdDevice {
    addr: Address,
    export: String,
    gate: Arc<Gate>,
    /// The first connection, handed to the engine's first open.
    first: Mutex<Option<Arc<dyn Storage>>>,
}

impl NasDevice for NbdDevice {
    fn open(&self) -> io::Result<Arc<dyn Storage>> {
        if let Some(s) = self.first.lock().unwrap().take() {
            return Ok(s);
        }
        let c = Conn::open(&self.addr, &self.export, REOPEN_TIMEOUT, self.gate.clone()).map_err(io::Error::other)?;
        info!("connected to the NBD server again: {}", describe(&self.addr.uri(&self.export), c.export()));
        Ok(Arc::new(c))
    }
}

static QUESTIONS: [Question; 2] = [
    Question {
        key: "nbd_address",
        title: "NBD server",
        about: "The server's address or host name, and its port if not 10809 (on Linux and macOS also \
                unix:/path/to/socket)",
        answer: super::AnswerKind::Text,
        needed: true,
        with: None,
    },
    Question {
        key: "nbd_export",
        title: "Export name",
        about: "If the server does not list its exports: the name of the one to use (none: its default export)",
        answer: super::AnswerKind::Text,
        needed: false,
        with: None,
    },
];

pub(crate) struct Setup;

pub(crate) static SETUP: Setup = Setup;

impl BackendSetup for Setup {
    fn questions(&self) -> &'static [Question] {
        &QUESTIONS
    }

    /// The exports the server lists (or the one named), each opened to see
    /// what it is and what it holds.
    fn find(&self, answers: &Answers) -> Result<Found, String> {
        let addr = answers.get("nbd_address").ok_or("the NBD server's address is needed (nbd_address)")?;
        let addr = Address::parse(addr)?;
        let mut about = vec![("server", addr.to_string())];
        let default = || vec![Listed { name: String::new(), about: String::new() }];
        let listed = match answers.get("nbd_export") {
            Some(name) => vec![Listed { name: name.clone(), about: String::new() }],
            None => match proto::list(&addr, OPEN_TIMEOUT)? {
                Ok(l) if !l.is_empty() => l,
                Ok(_) => {
                    about.push(("listed", "the server lists no exports: this is its default export".into()));
                    default()
                }
                Err(r) => {
                    let said = if r.text.is_empty() { String::new() } else { format!(" ({})", r.text) };
                    about.push((
                        "listed",
                        format!(
                            "the server does not list its exports{said}: this is its default export; name another \
                             one to see it"
                        ),
                    ));
                    default()
                }
            },
        };
        if listed.len() > MAX_LOOKED {
            about.push(("shown", format!("the first {MAX_LOOKED} of the {} exports it lists", listed.len())));
        }
        let candidates = listed.iter().take(MAX_LOOKED).map(|l| candidate(&addr, l, look(&addr, &l.name))).collect();
        Ok(Found { about, candidates })
    }

    fn request(&self, m: &mut BTreeMap<String, String>) -> Result<Box<dyn Pick>, String> {
        let addr = m.remove("nbd_address").ok_or("the request has no nbd_address")?;
        let addr = Address::parse(&addr)?;
        let export = m.remove("nbd_export").unwrap_or_default();
        export_name(&export)?;
        Ok(Box::new(Picked { named: addr.uri(&export), addr, export }))
    }
}

/// Opens an export to see what it is and what its first and last MiB hold
/// (only reads).
fn look(addr: &Address, name: &str) -> Result<(Export, Contents), String> {
    let c = Conn::look(addr, name, OPEN_TIMEOUT)?;
    let e = *c.export();
    let (size, s) = (c.size(), u64::from(c.sector_size()));
    if size < 2 * MIB {
        return Ok((e, Contents::Other(format!("too small ({})", fmt_size(size)))));
    }
    let read = |off: u64| -> Result<Vec<u8>, String> {
        let mut b = vec![0u8; MIB as usize];
        c.read_at(off, &mut b).map_err(|e| format!("cannot read the export at {off}: {e}"))?;
        Ok(b)
    };
    let (first, last) = (read(0)?, read((size - MIB) / s * s)?);
    Ok((e, contents_of(&first, &last, s as usize)))
}

/// One export as `volumes nbd` lists it.
fn candidate(addr: &Address, l: &Listed, looked: Result<(Export, Contents), String>) -> Candidate {
    let uri = addr.uri(&l.name);
    let title = if l.name.is_empty() { "the default export".to_string() } else { l.name.clone() };
    let detail = if l.about.is_empty() { uri.clone() } else { format!("{}, {uri}", l.about) };
    let mut warnings = Vec::new();
    if !addr.is_local() {
        warnings.push(
            "NBD has no login and is not encrypted: anyone on the network who can reach the server can read and \
             change the export"
                .to_string(),
        );
    }
    let volume = Some(VolumeId { backend: KIND_NAME, value: uri.clone() });
    let pick = vec![("nbd_export", l.name.clone())];
    let name = drive_name_from(&l.name);
    match looked {
        Ok((e, contents)) => {
            if !e.trims() {
                warnings.push("the server takes no trims: deleted files will not free space on it".to_string());
            }
            let blocked = e
                .unusable()
                .or_else(|| {
                    matches!(&contents, Contents::Other(w) if w.starts_with("too small"))
                        .then(|| "it is too small".to_string())
                })
                .or_else(|| export_name(&l.name).err());
            Candidate {
                pick,
                title,
                detail,
                named: uri,
                size: Some(e.usable_size()),
                sector: Some(e.sector()),
                erases: match &contents {
                    Contents::Other(what) => Some(format!("what it holds ({what})")),
                    _ => None,
                },
                warnings,
                contents: Ok(contents),
                blocked,
                volume,
                in_use_by: None,
                name,
            }
        }
        Err(e) => Candidate {
            pick,
            title,
            detail,
            named: uri,
            size: None,
            sector: None,
            contents: Err(e.clone()),
            erases: None,
            warnings,
            blocked: Some(e),
            volume,
            in_use_by: None,
            name,
        },
    }
}

/// An export picked for a new drive.
#[derive(Debug)]
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
struct Picked {
    addr: Address,
    export: String,
    /// The export's URI.
    named: String,
}

impl Pick for Picked {
    fn named(&self) -> &str {
        &self.named
    }

    fn id(&self) -> VolumeId {
        VolumeId { backend: KIND_NAME, value: self.named.clone() }
    }

    fn settings(&self, _: &Path, _: &str) -> PickSettings {
        let mut lines = format!("backend = nbd\nnbd_address = {}\n", self.addr);
        if !self.export.is_empty() {
            lines += &format!("nbd_export = {}\n", self.export);
        }
        PickSettings { lines, files: Vec::new() }
    }

    /// Nothing to prepare: the server serves the export, and setup opens
    /// it next.
    fn reach(&self, _: &Reach, _: &mut Vec<UndoStep>) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::testserver::{Server, Vol};
    use super::*;
    use crate::names::Names;
    use cachedisk_engine::{IoMode, MemStorage};
    use std::sync::atomic::Ordering::Relaxed;

    fn configure(values: &[(&'static str, &str)]) -> Result<Arc<dyn Backend>, String> {
        let values: BTreeMap<_, _> = values.iter().map(|(k, v)| (*k, v.to_string())).collect();
        KIND.configure(&Settings::new(values, Path::new("/etc/cachedisk"), Names::Cachedisk, IoMode::Overlapped))
    }

    #[test]
    fn an_export_by_its_server_and_name() {
        let b = configure(&[("nbd_address", "nbd.lan"), ("nbd_export", "media")]).unwrap();
        assert_eq!(b.id(), VolumeId { backend: "nbd", value: "nbd://nbd.lan:10809/media".into() });
        assert_eq!((b.noun(), b.place(), b.needs_network()), ("NBD export", "NBD server", true));
        assert_eq!(b.facts(), [("nbd_address", "nbd.lan:10809".to_string()), ("nbd_export", "media".into())]);
        assert_eq!(b.describe(), "media at nbd.lan:10809");
        assert!(b.files().is_empty() && b.paths().is_empty());
        assert_eq!(b.defaults(), Defaults::default());
        let n = b.as_any().downcast_ref::<Nbd>().unwrap();
        *n.rotational.lock().unwrap() = Some(true);
        assert_eq!(b.defaults().fetch_unit, HARD_DISK_FETCH);
        let b = configure(&[("nbd_address", "127.0.0.1:10900"), ("nbd_settle", "0")]).unwrap();
        assert_eq!(b.id().value, "nbd://127.0.0.1:10900/");
        assert_eq!(b.describe(), "the default export at 127.0.0.1:10900");
        assert!(!b.needs_network());
        // The settings' checks.
        let check = |k: &str, v: &str| (SETTINGS.iter().find(|s| s.key == k).unwrap().check)(v);
        assert!(check("nbd_address", "nbd.lan:x").is_err());
        assert!(check("nbd_settle", "61").unwrap_err().contains("0 to 60"));
        assert!(check("nbd_settle", "x").is_err());
        assert!(check("nbd_export", "a#b").unwrap_err().contains("cannot hold"));
        assert!(check("nbd_export", &"x".repeat(4097)).unwrap_err().contains("longer"));
        assert!(check("nbd_export", "media/2026").is_ok());
        assert!(configure(&[("nbd_export", "m")]).unwrap_err().contains("set nbd_address"));
    }

    /// The first MiB of a formatted volume.
    fn formatted(label: &str) -> Vec<u8> {
        let mem = MemStorage::new(8 * MIB, 512);
        let p = cachedisk_engine::ImageParams {
            image_uuid: cachedisk_engine::Uuid::from_random([9; 16]),
            virtual_size: None,
            label: label.into(),
            discard: false,
        };
        cachedisk_engine::format_image(&mem, &p).unwrap();
        let mut first = vec![0u8; MIB as usize];
        mem.read_at(0, &mut first).unwrap();
        first
    }

    fn answers(s: &Server, export: Option<&str>) -> Answers {
        let mut a = Answers::from([("nbd_address", s.addr.to_string())]);
        if let Some(e) = export {
            a.insert("nbd_export", e.into());
        }
        a
    }

    #[test]
    fn volumes_lists_the_exports_and_what_they_hold() {
        let mut ntfs = vec![0u8; 512];
        ntfs[3..11].copy_from_slice(b"NTFS    ");
        let s = Server::start(vec![
            Vol::new("blank", 8 * MIB).about("a new one"),
            Vol::new("games", 8 * MIB).holding(0, &formatted("Games")),
            Vol::new("windows", 8 * MIB).holding(0, &ntfs).trims(false),
            Vol::new("ro", 8 * MIB).read_only(),
            Vol::new("tiny", MIB),
        ]);
        let f = SETUP.find(&answers(&s, None)).unwrap();
        assert_eq!(f.about, [("server", s.addr.to_string())]);
        let c: BTreeMap<&str, &Candidate> = f.candidates.iter().map(|c| (c.title.as_str(), c)).collect();
        assert_eq!(c.len(), 5);
        let blank = c["blank"];
        assert_eq!(blank.contents, Ok(Contents::Blank));
        assert_eq!(blank.detail, format!("a new one, nbd://{}/blank", s.addr));
        assert_eq!((blank.size, blank.sector), (Some(8 * MIB), Some(512)));
        assert_eq!(blank.pick, [("nbd_export", "blank".to_string())]);
        assert_eq!(blank.name.as_deref(), Some("blank"));
        assert_eq!(blank.volume.as_ref().unwrap().value, format!("nbd://{}/blank", s.addr));
        assert!(blank.warnings.is_empty() && blank.blocked.is_none() && blank.erases.is_none(), "a local server");
        assert!(matches!(&c["games"].contents, Ok(Contents::Cachedisk(h)) if h.label == "Games"));
        assert_eq!(c["games"].erases, None);
        let w = c["windows"];
        assert_eq!(w.contents, Ok(Contents::Other("an NTFS file system".into())));
        assert_eq!(w.erases.as_deref(), Some("what it holds (an NTFS file system)"));
        assert!(w.warnings[0].contains("takes no trims"));
        assert_eq!(c["ro"].blocked.as_deref(), Some("the server offers it read-only"));
        assert_eq!(c["tiny"].blocked.as_deref(), Some("it is too small"));
        // A server that does not list its exports: its default one, or the
        // one named.
        s.f.refuse_list.store(true, Relaxed);
        let f = SETUP.find(&answers(&s, None)).unwrap();
        assert!(f.about[1].1.starts_with("the server does not list its exports (listing is off)"), "{:?}", f.about);
        assert_eq!(f.candidates.len(), 1);
        assert_eq!(f.candidates[0].title, "the default export");
        assert!(f.candidates[0].blocked.as_ref().unwrap().contains("has no default export"));
        let f = SETUP.find(&answers(&s, Some("games"))).unwrap();
        assert_eq!(f.candidates.len(), 1);
        assert!(matches!(&f.candidates[0].contents, Ok(Contents::Cachedisk(_))));
        // A server that cannot be reached.
        drop(s);
        let gone = Answers::from([("nbd_address", "127.0.0.1:1".to_string())]);
        assert!(SETUP.find(&gone).err().unwrap().starts_with("cannot connect to the NBD server at 127.0.0.1:1"));
    }

    #[test]
    fn exports_of_a_server_elsewhere_carry_a_warning() {
        let addr = Address::parse("192.0.2.7").unwrap();
        let l = Listed { name: "m".into(), about: String::new() };
        let e = Export { size: 8 * MIB, flags: 0b10_0101, min_block: 512, max_payload: MIB as u32 };
        let c = candidate(&addr, &l, Ok((e, Contents::Blank)));
        assert!(c.warnings[0].contains("not encrypted"), "{:?}", c.warnings);
        let c = candidate(&addr, &l, Err("no answer".into()));
        assert_eq!(
            (c.blocked.as_deref(), c.volume.unwrap().value.as_str()),
            (Some("no answer"), "nbd://192.0.2.7:10809/m")
        );
    }

    #[test]
    fn a_picked_export_and_its_settings() {
        let mut m = BTreeMap::from([("nbd_address".to_string(), "nbd.lan".to_string())]);
        let p = SETUP.request(&mut m).unwrap();
        assert!(m.is_empty());
        assert_eq!(p.named(), "nbd://nbd.lan:10809/");
        assert_eq!(p.settings(Path::new("/etc"), "m").lines, "backend = nbd\nnbd_address = nbd.lan:10809\n");
        let mut m = BTreeMap::from([
            ("nbd_address".to_string(), "[2001:db8::1]:10900".to_string()),
            ("nbd_export".to_string(), "media".to_string()),
        ]);
        let p = SETUP.request(&mut m).unwrap();
        assert_eq!(p.id(), VolumeId { backend: "nbd", value: "nbd://[2001:db8::1]:10900/media".into() });
        assert_eq!(
            p.settings(Path::new("/etc"), "m").lines,
            "backend = nbd\nnbd_address = [2001:db8::1]:10900\nnbd_export = media\n"
        );
        let mut m = BTreeMap::from([("nbd_export".to_string(), "media".to_string())]);
        assert!(SETUP.request(&mut m).unwrap_err().contains("no nbd_address"));
    }

    #[test]
    fn serve_opens_the_export_again_after_the_server_crashed() {
        let s = Server::start(vec![Vol::new("m", 8 * MIB).rotational()]);
        let b = configure(&[("nbd_address", &s.addr.to_string()), ("nbd_export", "m"), ("nbd_settle", "0")]).unwrap();
        let (dev, desc) = b.device(None).unwrap();
        assert_eq!(desc, format!("nbd://{}/m (8.0 MiB, 512-byte sectors, on a hard disk)", s.addr));
        assert_eq!(b.defaults().fetch_unit, HARD_DISK_FETCH);
        let v = dev.open().unwrap();
        v.write_at(0, &[1; 512]).unwrap();
        v.flush().unwrap();
        v.write_at(512, &[2; 512]).unwrap();
        s.crash();
        let mut b512 = [0u8; 512];
        assert_eq!(v.read_at(0, &mut b512).unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
        let v = dev.open().unwrap();
        v.read_at(0, &mut b512).unwrap();
        assert_eq!(b512, [1; 512], "what was flushed is there");
        v.read_at(512, &mut b512).unwrap();
        assert_eq!(b512, [0; 512], "what was not is gone");
        // While the server is away, opening fails.
        s.f.away.store(true, Relaxed);
        s.crash();
        assert!(dev.open().err().unwrap().to_string().contains("closed the connection"));
        s.f.away.store(false, Relaxed);
        dev.open().unwrap();
    }
}
