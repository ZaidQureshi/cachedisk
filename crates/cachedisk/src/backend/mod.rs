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

/// Every backend in this build. Adding one is one line here.
static KINDS: [&dyn BackendKind; 4] = [&iscsi::KIND, &disk::KIND, &nbd::KIND, &file::KIND];

/// Every backend in this build.
pub(crate) fn kinds() -> &'static [&'static dyn BackendKind] {
    &KINDS
}

/// The backend of a setup request without `backend`: iSCSI, as before there
/// were backends.
pub(crate) fn setup_default() -> &'static dyn BackendKind {
    &iscsi::KIND
}

/// The backend called `name` (`backend = NAME`), in any case.
pub(crate) fn kind(name: &str) -> Option<&'static dyn BackendKind> {
    kinds().iter().copied().find(|k| k.name().eq_ignore_ascii_case(name))
}

/// "iscsi or file": the backends' names, for messages.
pub(crate) fn kind_names() -> String {
    let names: Vec<&str> = kinds().iter().map(|k| k.name()).collect();
    match names.split_last() {
        Some((last, [])) => last.to_string(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
        None => String::new(),
    }
}

/// The backend a settings key belongs to, and its description.
pub(crate) fn setting(key: &str) -> Option<(&'static dyn BackendKind, &'static Setting)> {
    kinds().iter().find_map(|k| k.settings().iter().find(|s| s.key == key).map(|s| (*k, s)))
}

/// Whether settings files from before there were backends can use this
/// backend without naming it: iSCSI and file.
pub(crate) fn is_legacy(kind: &dyn BackendKind) -> bool {
    kind.name() == iscsi::KIND.name() || kind.name() == file::KIND.name()
}

/// The backend of a settings file without a `backend` line, from the keys
/// it has: the files written before there were backends name an iSCSI disk
/// with `nas_serial`, or a file with `nas_path`.
pub(crate) fn legacy_kind(has: impl Fn(&str) -> bool) -> Result<&'static dyn BackendKind, String> {
    match (has("nas_serial"), has("nas_path")) {
        (true, false) => Ok(&iscsi::KIND),
        (false, true) => Ok(&file::KIND),
        (false, false) => Err("set nas_serial (or nas_path)".into()),
        (true, true) => Err("set only one of nas_serial and nas_path".into()),
    }
}

/// Which volume a drive uses, as its backend names it: the same at every
/// start, and two drives with the same ID use the same volume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VolumeId {
    /// The backend's name.
    pub backend: &'static str,
    /// The ID within it: an iSCSI volume's serial number, a file's path.
    pub value: String,
}

impl VolumeId {
    /// Whether both name the same volume (IDs are compared without regard
    /// to case: serial numbers and GUIDs are written either way).
    pub fn same(&self, other: &VolumeId) -> bool {
        self.backend == other.backend && self.value.eq_ignore_ascii_case(&other.value)
    }
}

impl fmt::Display for VolumeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.value)
    }
}

/// How a command that uses the volume once opens it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct OpenOptions {
    /// `--any-bus`: the iSCSI backend on Windows takes a disk on any bus,
    /// not only an iSCSI one (for tests with other disks).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub any_bus: bool,
}

/// Values that suit a kind of volume, unless the settings say otherwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Defaults {
    /// Bytes fetched from the volume for a read the cache misses
    /// (`fetch_unit`).
    pub fetch_unit: u32,
    /// The trim granule the served disk reports to the operating system.
    pub trim_granule: u32,
    /// Writes in flight at once while the write log is written back;
    /// `None`: the engine's.
    pub writeback_parallel: Option<u32>,
}

impl Default for Defaults {
    fn default() -> Defaults {
        // 64 KiB: a TrueNAS zvol's block size. A trim of whole blocks frees
        // them on the NAS, a trim of part of one only zeroes it.
        Defaults { fetch_unit: 64 << 10, trim_granule: 64 << 10, writeback_parallel: None }
    }
}

/// A drive's volume, as its settings describe it.
pub(crate) trait Backend: Send + Sync + fmt::Debug {
    /// Its kind.
    fn kind(&self) -> &'static dyn BackendKind;

    /// The volume's ID.
    fn id(&self) -> VolumeId;

    /// The volume in a few words, for lists (`drives`, the status file, the
    /// app): "iqn.2005-10.org.freenas.ctl:games at nas.lan:3260". Its ID by
    /// default.
    fn describe(&self) -> String {
        self.id().value
    }

    /// What messages call the volume: "NAS volume" ("waiting for the NAS
    /// volume").
    fn noun(&self) -> &'static str;

    /// What messages call the place the volume is on: "NAS" ("everything
    /// is on the NAS", "writes that have not reached the NAS").
    fn place(&self) -> &'static str;

    /// Opens the volume for a command that uses it once (image-format,
    /// image-info, bench-nas), and describes it for the user.
    fn open(&self, how: OpenOptions) -> Result<(Arc<dyn Storage>, String), String>;

    /// Opens the volume for serve: a device the engine opens again after an
    /// outage, and a description of it for the log. `cache_id` is the
    /// cache's ID, the same at every start of this cache (the iSCSI
    /// backend makes its session ID from it).
    fn device(&self, cache_id: Option<&[u8]>) -> Result<(Arc<dyn NasDevice>, String), String> {
        let _ = cache_id;
        let (storage, desc) = self.open(OpenOptions::default())?;
        Ok((Arc::new(FixedNas(storage)), desc))
    }

    /// Keeps other cachedisk processes on this computer off the volume
    /// while it is held: by default a lock named after the volume's ID.
    fn lock(&self) -> Result<Lock, String> {
        let id = self.id();
        lock::lock_named(&format!("cachedisk-{}", id.backend), &id.value, &format!("the {} {id}", self.noun()))
    }

    /// Values that suit this volume.
    fn defaults(&self) -> Defaults {
        Defaults::default()
    }

    /// Whether the volume is reached over the network: then the drive's
    /// service on Linux starts once the network is up (`network-online`),
    /// without holding up the boot. Only systemd units ask this so far.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn needs_network(&self) -> bool {
        true
    }

    /// Called about every second while a service waits for the volume,
    /// with whether the wait is still normal (at boot the network may still
    /// be coming up). The backend may act to bring the volume (the iSCSI
    /// backend logs in to the NAS on Windows), and returns what stands in
    /// the way, if anything.
    fn bring_up(&self, normal: bool) -> Option<String> {
        let _ = normal;
        None
    }

    /// Logs, once serve has opened the device, what the device says about
    /// the connection that carries the volume ([`NasDevice::connection`]).
    fn note_connection(&self, connection: Option<String>) {
        if let Some(c) = connection {
            iscsi_target::info!("connection to the {}: {c}", self.noun());
        }
    }

    /// Called by image-grow before it opens the volume, which was made
    /// bigger: the system learns the new size.
    fn resized(&self) -> Result<(), String> {
        Ok(())
    }

    /// Files of the drive's own that the settings name (secrets): `remove`
    /// deletes them, and `migrate` moves them.
    fn files(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    /// Every path the settings name, for `migrate`: [`Backend::files`], and
    /// those the drive uses but does not own (the `file` backend's file).
    fn paths(&self) -> Vec<PathBuf> {
        self.files()
    }

    /// Settings for `drives` and the status file, as keys and values (no
    /// secrets).
    fn facts(&self) -> Vec<(&'static str, String)> {
        Vec::new()
    }

    /// For the backend's own code, which may look at other drives' volumes
    /// of its kind.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn as_any(&self) -> &dyn Any;
}

/// A kind of backend.
pub(crate) trait BackendKind: Sync {
    /// Its name: the settings' `backend = NAME`.
    fn name(&self) -> &'static str;
    /// What the app's card says: "NAS volume (iSCSI)".
    fn title(&self) -> &'static str;
    /// One sentence on what it is for.
    fn about(&self) -> &'static str;
    /// The settings keys it owns.
    fn settings(&self) -> &'static [Setting];
    /// The volume its settings describe. Each value has passed its
    /// setting's check, and every needed one is there.
    fn configure(&self, s: &Settings) -> Result<Arc<dyn Backend>, String>;
    /// How a drive is set up on it, if `setup` and `volumes` can.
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
    /// What it holds, for `backends`.
    pub about: &'static str,
    /// Whether a drive of this backend must set it.
    pub needed: bool,
    /// A path: taken from the settings file's folder when relative, and
    /// moved by `migrate`.
    pub path: bool,
    /// Checks a value as one line gives it (its error goes out with the
    /// line's number).
    pub check: fn(&str) -> Result<(), String>,
}

/// A check that takes any value.
pub(crate) fn any_value(_: &str) -> Result<(), String> {
    Ok(())
}

/// A backend's settings as a drive's settings file gives them, for
/// [`BackendKind::configure`].
pub(crate) struct Settings<'a> {
    values: BTreeMap<&'static str, String>,
    /// The settings file's folder.
    dir: &'a Path,
    /// The names the drive gives itself (`names`).
    pub names: Names,
    /// How the drive reads and writes disks on Windows (`io`).
    pub io: IoMode,
}

impl<'a> Settings<'a> {
    pub fn new(values: BTreeMap<&'static str, String>, dir: &'a Path, names: Names, io: IoMode) -> Settings<'a> {
        Settings { values, dir, names, io }
    }

    /// The key's value.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    /// The key's value as a path: a relative one is taken from the settings
    /// file's folder (the service runs elsewhere).
    pub fn path(&self, key: &str) -> Option<PathBuf> {
        self.get(key).map(PathBuf::from).map(|p| if p.is_relative() { self.dir.join(p) } else { p })
    }
}

/// How a drive is set up on a backend: ask, find, pick, then the backend's
/// own admin steps and the ones every drive shares (`setup`).
pub(crate) trait BackendSetup: Sync {
    /// What the person is asked before the volumes can be found. The keys
    /// are those of a setup request (and `volumes KIND --KEY VALUE`).
    fn questions(&self) -> &'static [Question];

    /// The volumes that could hold a drive. Needs no admin rights, and
    /// changes nothing.
    fn find(&self, answers: &Answers) -> Result<Found, String>;

    /// The backend's part of a setup request: takes its keys out of `keys`
    /// and checks them. Changes nothing.
    fn request(&self, keys: &mut BTreeMap<String, String>) -> Result<Box<dyn Pick>, String>;

    /// At removal, once the drive's service is gone: lets go of the volume,
    /// and never erases it. `others`: the volumes of the other drives set
    /// up here.
    #[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
    fn release(&self, backend: &dyn Backend, others: &[Arc<dyn Backend>]) {
        let _ = (backend, others);
    }
}

/// A question setup asks.
pub(crate) struct Question {
    /// Its key in a setup request: `nas_portal`.
    pub key: &'static str,
    /// What a form shows: "NAS address".
    pub title: &'static str,
    /// One line of help.
    pub about: &'static str,
    pub answer: AnswerKind,
    /// Whether the volumes cannot be found without it.
    pub needed: bool,
    /// A question that is only asked when this one was answered (a secret
    /// goes with its user name).
    pub with: Option<&'static str>,
}

/// What kind of answer a question takes.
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

/// The answers to a backend's questions, by key.
pub(crate) type Answers = BTreeMap<&'static str, String>;

/// What [`BackendSetup::find`] found.
pub(crate) struct Found {
    /// Facts about the search itself (the address asked, the name this
    /// computer logs in as), as keys and values.
    pub about: Vec<(&'static str, String)>,
    pub candidates: Vec<Candidate>,
}

/// One thing the person can pick to hold a drive.
pub(crate) struct Candidate {
    /// What a setup request names it by: keys and values that go into the
    /// request along with the answers.
    pub pick: Vec<(&'static str, String)>,
    /// What a list shows: a title, and a line of details.
    pub title: String,
    pub detail: String,
    /// What setup's command line names it by, after the drive, as the
    /// password prompt shows it ([`Pick::named`] once it is picked).
    pub named: String,
    /// Its size in bytes, and bytes per sector, if known.
    pub size: Option<u64>,
    pub sector: Option<u32>,
    /// What it holds; an error says why that cannot be told.
    pub contents: Result<Contents, String>,
    /// What setting a drive up on it would destroy, in words.
    pub erases: Option<String>,
    /// Reasons to think twice.
    pub warnings: Vec<String>,
    /// Why it cannot be picked.
    pub blocked: Option<String>,
    /// The volume it is already, if it is one (a drive set up here may use
    /// it): `volumes` says which drive does.
    pub volume: Option<VolumeId>,
    /// The drive set up here that uses it (`volumes` fills it in).
    pub in_use_by: Option<String>,
    /// A name to suggest for a drive on it, if the backend has one: the
    /// volume's own name, as a drive name ([`drive_name_from`]).
    pub name: Option<String>,
}

/// A drive name made from a volume's own name ("Media", "cachedisk-games"):
/// in lower case, without the "cachedisk-" (or "nasdisk-") that
/// scripts/setup-drive.ps1 names volumes with; `None` when what is left is
/// not a drive name.
pub(crate) fn drive_name_from(volume_name: &str) -> Option<String> {
    let n = volume_name.trim().to_ascii_lowercase();
    let n = match n.strip_prefix("cachedisk-").or_else(|| n.strip_prefix("nasdisk-")) {
        Some(rest) if !rest.is_empty() => rest.to_string(),
        _ => n,
    };
    crate::setup::drive_name(&n).ok()
}

impl Found {
    /// Marks the candidates that drives set up here use, from each drive's
    /// name and volume: they cannot be picked.
    pub fn mark_in_use(&mut self, in_use: &[(String, VolumeId)]) {
        for c in &mut self.candidates {
            let Some(v) = &c.volume else { continue };
            if let Some((name, _)) = in_use.iter().find(|(_, id)| id.same(v)) {
                // The drive using it is the reason, whatever else the
                // backend saw (a partition its service holds open).
                c.blocked = Some(format!("the drive {name} uses it"));
                c.in_use_by = Some(name.clone());
            }
        }
    }
}

/// The backend's part of a setup request: a volume picked for a new
/// drive, checked. Nothing changes until setup runs its steps. (Setup runs
/// on Windows and Linux.)
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) trait Pick: fmt::Debug {
    /// What the command line names after the drive, as the password prompt
    /// shows it (iSCSI: the NAS volume's target; disk: `/dev/sdb1`, `disk 2,
    /// partition 3`; NBD: the export's URI).
    fn named(&self) -> &str;

    /// The volume's ID: setup refuses one that another drive uses.
    fn id(&self) -> VolumeId;

    /// The settings lines for the volume, for the drive `name` whose
    /// settings go in `dir`, and the private files they name, with what
    /// goes in them (secrets). Setup writes those files with the settings.
    fn settings(&self, dir: &Path, name: &str) -> PickSettings;

    /// Admin steps before the settings are written (Windows' iSCSI: start
    /// the initiator service).
    fn start(&self) -> Result<(), String> {
        Ok(())
    }

    /// Admin steps once the settings are written, which make the volume
    /// ready to open (iSCSI: log in to the NAS; disk: make the partition).
    /// Each change goes into `undo` as it is made, also when a later one
    /// fails: setup undoes them in reverse if it fails before the drive's
    /// service is installed. From then on the service keeps the volume
    /// ready.
    fn reach(&self, how: &Reach, undo: &mut Vec<UndoStep>) -> Result<(), String>;
}

/// What setup tells a backend's admin steps.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) struct Reach<'a> {
    /// The drive's name.
    pub drive: &'a str,
    /// Whether the request lets setup erase data that is there: format =
    /// yes and erase_other_data = yes, and on Linux the setup-erase command
    /// (or a terminal).
    pub may_erase: bool,
    /// What must stay where it is: the new drive's cache folder, and the
    /// other drives' caches. A backend that erases or partitions a local
    /// disk refuses to touch where they are.
    pub protected: &'a [PathBuf],
    /// Asks the person, with this text, before data is erased: Windows
    /// shows its own box (User Account Control's prompt does not say what
    /// goes); Linux's password prompt named the erase command already.
    pub confirm: &'a dyn Fn(&str) -> Result<(), String>,
}

/// Something setup undoes if a later step fails.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) type UndoStep = Box<dyn FnOnce()>;

/// A picked volume's settings lines, and the private files they name.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) struct PickSettings {
    pub lines: String,
    pub files: Vec<(PathBuf, String)>,
}

/// What a volume holds, as far as its first and last sectors tell.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Contents {
    /// Zeros where a partition table, a file system or a cachedisk header
    /// would be.
    Blank,
    Cachedisk(ImageHeader),
    /// Something else, as far as can be told: "an NTFS file system".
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

    /// "blank", "a cachedisk volume, labelled "Games"", "holds other data
    /// (an NTFS file system)".
    pub fn describe(&self) -> String {
        match self {
            Contents::Blank => "blank".into(),
            Contents::Cachedisk(h) if h.label.is_empty() => "a cachedisk volume".into(),
            Contents::Cachedisk(h) => format!("a cachedisk volume, labelled {:?}", h.label),
            Contents::Other(what) => format!("holds other data ({what})"),
        }
    }
}

/// What a volume holds, from its first and last MiB: a cachedisk volume (a
/// valid header copy), blank (zeros; a GPT keeps a copy of itself in the
/// last sectors), or something else.
pub(crate) fn contents_of(first: &[u8], last: &[u8], block: usize) -> Contents {
    let copies =
        format::IMAGE_HEADER_OFFSETS.map(|at| match first.get(at as usize..at as usize + format::HEADER_SIZE) {
            Some(b) => ImageHeader::decode(b),
            None => Err(std::io::Error::other("short")),
        });
    if copies.iter().any(|c| c.is_ok()) {
        if let Ok(format::ImageState::Formatted { header, .. }) = format::pick_image(copies) {
            return Contents::Cachedisk(header);
        }
    }
    if first.iter().chain(last).all(|&b| b == 0) {
        Contents::Blank
    } else {
        Contents::Other(what_is(first, block))
    }
}

/// A guess at what a volume holds, from its first MiB.
pub(crate) fn what_is(first: &[u8], block: usize) -> String {
    let at = |off: usize, magic: &[u8]| first.get(off..off + magic.len()) == Some(magic);
    let what = if at(block, b"EFI PART") {
        "a GPT partition table"
    } else if at(3, b"NTFS    ") {
        "an NTFS file system"
    } else if at(3, b"EXFAT   ") {
        "an exFAT file system"
    } else if at(1024 + 56, &[0x53, 0xef]) {
        "an ext2, ext3 or ext4 file system"
    } else if at(0, b"XFSB") {
        "an XFS file system"
    } else if at(32, b"NXSB") {
        "an APFS container"
    } else if at(1024, b"H+") || at(1024, b"HX") {
        "an HFS+ file system"
    } else if at(510, &[0x55, 0xaa]) {
        "an MBR partition table or a FAT file system"
    } else {
        "data"
    };
    what.to_string()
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
