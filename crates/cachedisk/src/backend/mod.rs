//! Backends: where a drive's data lives. A backend is one kind of volume
//! (an iSCSI LUN on a NAS, a disk partition, an NBD export, a file) with its
//! own settings, its own way of opening the volume and of setting a drive up
//! on one. The cache engine
//! sees only the [`Storage`] and [`NasDevice`] a backend opens; the rest of
//! cachedisk asks the drive's [`Backend`] for everything else.
//!
//! Adding a backend is one module that implements [`Backend`] and
//! [`BackendKind`] (and [`BackendSetup`] for `setup` and `volumes`), and
//! one line in [`kinds`]. What a backend must guarantee:
//!
//! 1. Calls arrive from many threads at once; offsets and lengths are whole
//!    sectors.
//! 2. A write that returned is accepted, not yet safe.
//! 3. A flush that returned means every write that returned before it began
//!    survives a power cut of the volume. Write-back frees space in the SSD
//!    log only after such a flush. A backend that cannot promise it must
//!    refuse to open.
//! 4. Any error fails the request; the engine opens the device again later.
//! 5. A write returns only when it is done, or certain never to reach the
//!    volume later: the engine may abandon a call at its deadline, and
//!    sends no new write until every abandoned one has returned.
//! 6. Opening again gives the same volume (the engine checks the image
//!    header after every open).
//! 7. [`NasDevice::connection`] changes when unflushed writes may be gone.
//! 8. Size and sector size do not change under an open handle.
//! 9. Trim is advice: afterwards the range reads as zeros or as before.
//! 10. One user at a time: [`Backend::lock`] keeps other cachedisk processes
//!     on this computer off the volume.

mod check;
mod commands;
pub(crate) mod disk;
pub(crate) mod file;
pub(crate) mod iscsi;
pub(crate) mod nbd;

pub(crate) use check::backend_check;
pub(crate) use commands::{backends, volumes};

use crate::json::{obj, Json};
use crate::lock::{self, Lock};
use crate::names::Names;
use cachedisk_engine::format::{self, ImageHeader};
use cachedisk_engine::{FixedNas, IoMode, NasDevice, Storage};
use std::any::Any;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

static KINDS: [&dyn BackendKind; 4] = [&iscsi::KIND, &disk::KIND, &nbd::KIND, &file::KIND];

pub(crate) fn kinds() -> &'static [&'static dyn BackendKind] {
    &KINDS
}

/// The backend of a setup request that names none.
pub(crate) fn setup_default() -> &'static dyn BackendKind {
    &iscsi::KIND
}

/// By name, in any case.
pub(crate) fn kind(name: &str) -> Option<&'static dyn BackendKind> {
    KINDS.into_iter().find(|k| k.name().eq_ignore_ascii_case(name))
}

/// "iscsi, disk, nbd or file", for messages.
pub(crate) fn kind_names() -> String {
    let names = KINDS.map(|k| k.name());
    let [rest @ .., last] = &names;
    format!("{} or {last}", rest.join(", "))
}

/// The backend a settings key belongs to, and its description.
pub(crate) fn setting(key: &str) -> Option<(&'static dyn BackendKind, &'static Setting)> {
    KINDS.into_iter().find_map(|k| Some((k, k.settings().iter().find(|s| s.key == key)?)))
}

/// Whether settings files from before there were backends can mean this one without naming it.
pub(crate) fn is_legacy(kind: &dyn BackendKind) -> bool {
    [iscsi::KIND.name(), file::KIND.name()].contains(&kind.name())
}

/// The backend of a settings file without a `backend` line, by the keys it has.
pub(crate) fn legacy_kind(has: impl Fn(&str) -> bool) -> Result<&'static dyn BackendKind, String> {
    match (has("nas_serial"), has("nas_path")) {
        (true, false) => Ok(&iscsi::KIND),
        (false, true) => Ok(&file::KIND),
        (false, false) => Err("set nas_serial (or nas_path)".into()),
        (true, true) => Err("set only one of nas_serial and nas_path".into()),
    }
}

/// Which volume a drive uses: the same at every start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VolumeId {
    pub backend: &'static str,
    /// An iSCSI volume's serial number, a partition's GUID, a file's path.
    pub value: String,
}

impl VolumeId {
    /// Whether both name the same volume: serial numbers and GUIDs are written in either case.
    pub fn same(&self, other: &VolumeId) -> bool {
        self.backend == other.backend && self.value.eq_ignore_ascii_case(&other.value)
    }
}

impl fmt::Display for VolumeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.value)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct OpenOptions {
    /// The iSCSI backend on Windows takes a disk on any bus, not only an iSCSI one.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub any_bus: bool,
}

/// What suits a volume, unless the settings say otherwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Defaults {
    /// Bytes, as is `trim_granule`, which the served disk reports to the operating system.
    pub fetch_unit: u32,
    pub trim_granule: u32,
    /// Writes in flight during write-back; `None`: the engine's default.
    pub writeback_parallel: Option<u32>,
}

impl Default for Defaults {
    fn default() -> Defaults {
        // A TrueNAS zvol's block size: only a trim of whole blocks frees them on the NAS.
        Defaults { fetch_unit: 64 << 10, trim_granule: 64 << 10, writeback_parallel: None }
    }
}

/// A drive's volume, as its settings describe it.
pub(crate) trait Backend: Send + Sync + fmt::Debug {
    fn kind(&self) -> &'static dyn BackendKind;

    fn id(&self) -> VolumeId;

    /// The volume in a few words, for lists.
    fn describe(&self) -> String {
        self.id().value
    }

    /// What messages call the volume: "NAS volume".
    fn noun(&self) -> &'static str;

    /// What messages call where the volume is: "NAS".
    fn place(&self) -> &'static str;

    /// Opens the volume for a command that uses it once, and describes it for the user.
    fn open(&self, how: OpenOptions) -> Result<(Arc<dyn Storage>, String), String>;

    /// Opens the volume for serve, as a device the engine can open again, and describes it for the log.
    /// `cache_id` is the same at every start with the same cache.
    fn device(&self, cache_id: Option<&[u8]>) -> Result<(Arc<dyn NasDevice>, String), String> {
        let _ = cache_id;
        let (storage, desc) = self.open(OpenOptions::default())?;
        Ok((Arc::new(FixedNas(storage)), desc))
    }

    /// Keeps other cachedisk processes on this computer off the volume while it is held.
    fn lock(&self) -> Result<Lock, String> {
        let id = self.id();
        lock::lock_named(&format!("cachedisk-{}", id.backend), &id.value, &format!("the {} {id}", self.noun()))
    }

    fn defaults(&self) -> Defaults {
        Defaults::default()
    }

    /// Whether the drive's service on Linux starts only once the network is up.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn needs_network(&self) -> bool {
        true
    }

    /// Called about every second while a service waits for the volume; `normal`: the wait is still to be
    /// expected (at boot). May act to bring the volume, and returns what stands in the way.
    fn bring_up(&self, normal: bool) -> Option<String> {
        let _ = normal;
        None
    }

    /// Logs [`NasDevice::connection`] once serve has opened the device.
    fn note_connection(&self, connection: Option<String>) {
        if let Some(c) = connection {
            iscsi_target::info!("connection to the {}: {c}", self.noun());
        }
    }

    /// Called before a volume that was made bigger is opened, so that the system learns the new size.
    fn resized(&self) -> Result<(), String> {
        Ok(())
    }

    /// The drive's own files that the settings name (secrets), which `remove` deletes.
    fn files(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    /// Every path the settings name, for `migrate`: also those the drive does not own.
    fn paths(&self) -> Vec<PathBuf> {
        self.files()
    }

    /// Settings to show, as keys and values; no secrets.
    fn facts(&self) -> Vec<(&'static str, String)> {
        Vec::new()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    fn as_any(&self) -> &dyn Any;
}

pub(crate) trait BackendKind: Sync {
    /// As `backend = NAME` has it.
    fn name(&self) -> &'static str;
    fn title(&self) -> &'static str;
    fn about(&self) -> &'static str;
    fn settings(&self) -> &'static [Setting];
    /// Every value has passed its setting's check, and every needed one is there.
    fn configure(&self, s: &Settings) -> Result<Arc<dyn Backend>, String>;
    /// `None` if `setup` and `volumes` do not know it.
    fn setup(&self) -> Option<&'static dyn BackendSetup> {
        None
    }
}

impl fmt::Debug for dyn BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A settings key a backend owns.
pub(crate) struct Setting {
    pub key: &'static str,
    pub about: &'static str,
    pub needed: bool,
    /// Whether it is a path: `migrate` moves those.
    pub path: bool,
    /// Its error is shown with the line's number.
    pub check: fn(&str) -> Result<(), String>,
}

pub(crate) fn any_value(_: &str) -> Result<(), String> {
    Ok(())
}

/// The values of a backend's settings in a drive's settings file.
pub(crate) struct Settings<'a> {
    values: BTreeMap<&'static str, String>,
    /// The settings file's folder.
    dir: &'a Path,
    pub names: Names,
    pub io: IoMode,
}

impl<'a> Settings<'a> {
    pub fn new(values: BTreeMap<&'static str, String>, dir: &'a Path, names: Names, io: IoMode) -> Settings<'a> {
        Settings { values, dir, names, io }
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    /// A relative path starts at the settings file's folder.
    pub fn path(&self, key: &str) -> Option<PathBuf> {
        self.get(key).map(|p| self.dir.join(p))
    }
}

/// How a drive is set up on a backend.
pub(crate) trait BackendSetup: Sync {
    /// What to ask before the volumes can be found.
    fn questions(&self) -> &'static [Question];

    /// The volumes that could hold a drive. Needs no admin rights and changes nothing.
    fn find(&self, answers: &Answers) -> Result<Found, String>;

    /// Takes the backend's keys out of a setup request's and checks them. Changes nothing.
    fn request(&self, keys: &mut BTreeMap<String, String>) -> Result<Box<dyn Pick>, String>;

    /// Lets go of the volume, without erasing it, once the drive's service is gone. `others`: the volumes
    /// of the other drives set up here.
    #[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
    fn release(&self, backend: &dyn Backend, others: &[Arc<dyn Backend>]) {
        let _ = (backend, others);
    }
}

pub(crate) struct Question {
    /// Its key in a setup request; `volumes` takes it as an option.
    pub key: &'static str,
    pub title: &'static str,
    pub about: &'static str,
    pub answer: AnswerKind,
    pub needed: bool,
    /// Asked only when the question with this key was answered.
    pub with: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnswerKind {
    Text,
    /// Never on a command line: `volumes` reads it from standard input.
    Secret,
}

impl AnswerKind {
    pub fn name(self) -> &'static str {
        match self {
            AnswerKind::Text => "text",
            AnswerKind::Secret => "secret",
        }
    }
}

/// By the questions' keys.
pub(crate) type Answers = BTreeMap<&'static str, String>;

pub(crate) struct Found {
    /// Facts about the search itself, such as the address asked.
    pub about: Vec<(&'static str, String)>,
    pub candidates: Vec<Candidate>,
}

/// A volume that can be picked to hold a drive.
pub(crate) struct Candidate {
    /// The keys and values that name it in a setup request.
    pub pick: Vec<(&'static str, String)>,
    pub title: String,
    pub detail: String,
    /// What [`Pick::named`] gives once it is picked.
    pub named: String,
    /// Bytes, as is `sector`.
    pub size: Option<u64>,
    pub sector: Option<u32>,
    /// An error says why that cannot be told.
    pub contents: Result<Contents, String>,
    /// What setting a drive up on it would destroy, in words.
    pub erases: Option<String>,
    pub warnings: Vec<String>,
    /// Why it cannot be picked.
    pub blocked: Option<String>,
    pub volume: Option<VolumeId>,
    /// The drive that uses it; [`Found::mark_in_use`] fills it in.
    pub in_use_by: Option<String>,
    /// A drive name to suggest.
    pub name: Option<String>,
}

/// A drive name made from a volume's own name, without the prefix scripts/setup-drive.ps1 gives volumes.
pub(crate) fn drive_name_from(volume_name: &str) -> Option<String> {
    let n = volume_name.trim().to_ascii_lowercase();
    let bare = n.strip_prefix("cachedisk-").or_else(|| n.strip_prefix("nasdisk-"));
    crate::setup::drive_name(bare.filter(|b| !b.is_empty()).unwrap_or(&n)).ok()
}

impl Found {
    /// Blocks the candidates that drives set up here use; `in_use` has each drive's name and volume.
    pub fn mark_in_use(&mut self, in_use: &[(String, VolumeId)]) {
        for c in &mut self.candidates {
            let Some(v) = &c.volume else { continue };
            if let Some((name, _)) = in_use.iter().find(|(_, id)| id.same(v)) {
                c.blocked = Some(format!("the drive {name} uses it"));
                c.in_use_by = Some(name.clone());
            }
        }
    }
}

/// A volume picked for a new drive, checked. Nothing changes until setup runs the steps.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) trait Pick: fmt::Debug {
    /// What setup's command line names after the drive, as the password prompt shows it: "/dev/sdb1".
    fn named(&self) -> &str;

    fn id(&self) -> VolumeId;

    /// For the drive `name` whose settings go in `dir`.
    fn settings(&self, dir: &Path, name: &str) -> PickSettings;

    /// Admin steps before the settings are written.
    fn start(&self) -> Result<(), String> {
        Ok(())
    }

    /// Admin steps after the settings are written that make the volume ready to open. Each change goes
    /// into `undo` as it is made, also when a later one fails: setup undoes them in reverse if it fails
    /// before the drive's service is installed.
    fn reach(&self, how: &Reach, undo: &mut Vec<UndoStep>) -> Result<(), String>;
}

#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) struct Reach<'a> {
    pub drive: &'a str,
    pub may_erase: bool,
    /// What must stay where it is: the new drive's cache folder, and the other drives' caches. A backend that
    /// erases or partitions a local disk refuses to touch where they are.
    pub protected: &'a [PathBuf],
    /// Asks the person, with this text, before data is erased: Windows shows its own box (User Account
    /// Control's prompt does not say what goes); Linux's password prompt named the erase command already.
    pub confirm: &'a dyn Fn(&str) -> Result<(), String>,
}

#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) type UndoStep = Box<dyn FnOnce()>;

#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) struct PickSettings {
    pub lines: String,
    /// The private files the lines name, with what goes in them.
    pub files: Vec<(PathBuf, String)>,
}

/// What a volume holds, as far as its first and last sectors tell.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Contents {
    Blank,
    Cachedisk(ImageHeader),
    /// In words: "an NTFS file system".
    Other(String),
}

impl Contents {
    pub fn json(&self) -> Json {
        match self {
            Contents::Blank => obj().add("kind", "blank"),
            Contents::Cachedisk(h) => obj()
                .add("kind", "cachedisk")
                .add("label", h.label.as_str())
                .add("uuid", h.image_uuid.to_string())
                .add("virtual_size_bytes", h.virtual_size)
                .add("dirty", h.flags & format::IMAGE_DIRTY != 0)
                .add("last_attached_unix", h.attached),
            Contents::Other(what) => obj().add("kind", "other").add("what", what.as_str()),
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Contents::Blank => "blank".into(),
            Contents::Cachedisk(h) if h.label.is_empty() => "a cachedisk volume".into(),
            Contents::Cachedisk(h) => format!("a cachedisk volume, labelled {:?}", h.label),
            Contents::Other(what) => format!("holds other data ({what})"),
        }
    }
}

/// From the volume's first and last MiB (a GPT keeps a copy of itself in the last sectors); `block` is
/// the sector size.
pub(crate) fn contents_of(first: &[u8], last: &[u8], block: usize) -> Contents {
    let copies =
        format::IMAGE_HEADER_OFFSETS.map(|at| match first.get(at as usize..at as usize + format::HEADER_SIZE) {
            Some(b) => ImageHeader::decode(b),
            None => Err(std::io::ErrorKind::UnexpectedEof.into()),
        });
    if let Ok(format::ImageState::Formatted { header, .. }) = format::pick_image(copies) {
        return Contents::Cachedisk(header);
    }
    if first.iter().chain(last).all(|&b| b == 0) {
        return Contents::Blank;
    }
    Contents::Other(what_is(first, block))
}

/// A guess at what a volume holds, from its first MiB.
pub(crate) fn what_is(first: &[u8], block: usize) -> String {
    let signs: [(usize, &[u8], &str); 9] = [
        (block, b"EFI PART", "a GPT partition table"),
        (3, b"NTFS    ", "an NTFS file system"),
        (3, b"EXFAT   ", "an exFAT file system"),
        (1024 + 56, &[0x53, 0xef], "an ext2, ext3 or ext4 file system"),
        (0, b"XFSB", "an XFS file system"),
        (32, b"NXSB", "an APFS container"),
        (1024, b"H+", "an HFS+ file system"),
        (1024, b"HX", "an HFS+ file system"),
        (510, &[0x55, 0xaa], "an MBR partition table or a FAT file system"),
    ];
    let known = signs.iter().find(|(at, magic, _)| first.get(*at..).is_some_and(|b| b.starts_with(magic)));
    known.map_or("data", |k| k.2).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_belongs_to_one_backend() {
        let mut seen = std::collections::BTreeSet::new();
        for k in kinds() {
            assert!(kind(k.name()).is_some_and(|f| f.name() == k.name()));
            assert!(kind(&k.name().to_ascii_uppercase()).is_some(), "names are taken in any case");
            for s in k.settings() {
                assert!(seen.insert(s.key), "{} is a key of two backends", s.key);
                assert_eq!(setting(s.key).map(|(o, _)| o.name()), Some(k.name()));
            }
            if let Some(setup) = k.setup() {
                for q in setup.questions() {
                    if let Some(w) = q.with {
                        assert!(setup.questions().iter().any(|o| o.key == w), "{} goes with {w}", q.key);
                    }
                }
            }
        }
        // Keys of every drive are no backend's.
        for k in ["name", "cache_path", "nas_wait", "volume_wait", "backend", "frontend"] {
            assert!(setting(k).is_none(), "{k}");
        }
        assert_eq!(kind_names(), "iscsi, disk, nbd or file");
        assert!(kind("floppy").is_none());
    }

    #[test]
    fn settings_files_without_a_backend_line() {
        let has = |keys: &'static [&'static str]| move |k: &str| keys.contains(&k);
        assert_eq!(legacy_kind(has(&["nas_serial", "nas_target"])).unwrap().name(), "iscsi");
        assert_eq!(legacy_kind(has(&["nas_path", "nas_sector"])).unwrap().name(), "file");
        assert!(legacy_kind(has(&["cache_path"])).unwrap_err().contains("nas_serial"));
        assert!(legacy_kind(has(&["nas_serial", "nas_path"])).unwrap_err().contains("only one"));
    }

    #[test]
    fn volume_ids() {
        let a = VolumeId { backend: "iscsi", value: "6589CFC000000A1B".into() };
        assert!(a.same(&VolumeId { backend: "iscsi", value: "6589cfc000000a1b".into() }));
        assert!(!a.same(&VolumeId { backend: "file", value: "6589cfc000000a1b".into() }));
        assert_eq!(a.to_string(), "6589CFC000000A1B");
    }

    #[test]
    fn drive_names_from_volume_names() {
        assert_eq!(drive_name_from("Media").as_deref(), Some("media"));
        assert_eq!(drive_name_from("cachedisk-games").as_deref(), Some("games"));
        assert_eq!(drive_name_from("nasdisk-scratch").as_deref(), Some("scratch"));
        for not_a_name in ["", "cachedisk-", "my media", "a.b", "-x", &"x".repeat(33)] {
            assert_eq!(drive_name_from(not_a_name), None, "{not_a_name:?}");
        }
    }

    #[test]
    fn relative_paths_are_taken_from_the_settings_folder() {
        let values = BTreeMap::from([("nas_path", "img/n.img".to_string()), ("nas_chap_secret_file", "/s".into())]);
        let s = Settings::new(values, Path::new("/etc/cachedisk"), Names::Cachedisk, IoMode::Overlapped);
        assert_eq!(s.path("nas_path"), Some(PathBuf::from("/etc/cachedisk/img/n.img")));
        assert_eq!(s.path("nas_chap_secret_file"), Some(PathBuf::from("/s")));
        assert_eq!((s.path("nas_target"), s.get("nas_path").is_some(), s.get("nas_sector")), (None, true, None));
    }

    #[test]
    fn contents_in_words() {
        assert_eq!(Contents::Blank.describe(), "blank");
        assert_eq!(Contents::Other("data".into()).describe(), "holds other data (data)");
        assert_eq!(Contents::Other("data".into()).json(), obj().add("kind", "other").add("what", "data"));
    }
}
