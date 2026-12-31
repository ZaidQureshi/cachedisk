//! Setting a drive up on a disk partition, on Windows and Linux (on macOS
//! the partition is made by hand). `volumes disk` lists what setup can do
//! with each disk of this computer that could hold a drive:
//!
//! - `keep`: a partition of cachedisk's type that is there already (a drive
//!   removed earlier, or one made by hand): setup keeps what it holds;
//! - `free`: free space in a GPT partition table, which becomes a new
//!   partition: nothing is erased;
//! - `whole`: the whole disk, with a new GPT partition table and one
//!   partition: everything on it is erased;
//! - `part`: a partition, replaced by a new one in its place: what it
//!   holds is erased.
//!
//! A pick names the disk as the system names it now (`sdb`, disk 2), with
//! a fingerprint of the disk's size, identity and partitions. Setup looks
//! at the disks again, with administrator rights, and goes on only if it
//! finds the very same candidate: a disk that changed in between is never
//! what gets erased. The partition table is changed by the system's own
//! tools (sfdisk and partx, Windows' Storage cmdlets).

// macOS lists nothing: its tests use the rules all the same.
#![cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]

use super::gpt::{self, Guid};
use super::PARTITION_TYPE;
use crate::admin::fmt_size;
use crate::backend::{drive_name_from, Candidate, Contents, VolumeId};
use std::fmt;

const MIB: u64 = 1 << 20;

/// The smallest partition setup makes or takes, in bytes.
pub(super) const MIN_SIZE: u64 = 1 << 30;

/// A disk, as setup sees it.
#[derive(Clone, Debug)]
pub(super) struct DiskView {
    /// What a pick names it by: `sdb` on Linux, `2` on Windows.
    pub key: String,
    /// What lists show: `/dev/sdb`, `disk 2`.
    pub shown: String,
    /// "WDC WD40EFRX, SATA hard disk".
    pub about: String,
    pub size: u64,
    pub sector: u32,
    /// Its serial number and model, as far as known, for the fingerprint.
    pub ident: String,
    pub table: Table,
    /// Without a partition table: what the disk holds, if anything can be seen.
    pub holds: Option<String>,
    pub parts: Vec<PartView>,
    /// Why nothing on it can be picked: read-only, offline, ...
    pub refused: Option<String>,
    /// This computer runs from it: setup never changes its partitions, but can keep a cachedisk one.
    pub system: bool,
    /// Why the whole disk is in use, beyond its partitions; follows "it is".
    pub busy: Option<String>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Table {
    None,
    Gpt,
    /// In words ("an MBR partition table"): only the whole disk can be used.
    Other(String),
    /// Cannot be told without admin rights. Windows always can.
    #[cfg_attr(windows, allow(dead_code))]
    Unknown,
}

/// A partition, as setup sees it.
#[derive(Clone, Debug)]
pub(super) struct PartView {
    pub number: u32,
    /// What lists show: `/dev/sdb2`, `disk 2, partition 3`.
    pub shown: String,
    /// On the disk, in bytes, as is `size`.
    pub start: u64,
    pub size: u64,
    /// GPT: its type, unique GUID and name, if they can be told.
    pub type_guid: Option<Guid>,
    pub id: Option<Guid>,
    pub name: String,
    pub contents: Result<Contents, String>,
    /// Why it cannot be erased now; follows "it is".
    pub busy: Option<String>,
}

/// What a `disk_pick` names: a disk's `key`, with the fingerprint `fp` it had when listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PickId {
    Whole {
        key: String,
        fp: String,
    },
    /// `start` and `len` in bytes.
    Free {
        key: String,
        start: u64,
        len: u64,
        fp: String,
    },
    Part {
        key: String,
        number: u32,
        fp: String,
    },
    Keep {
        key: String,
        number: u32,
        id: Guid,
    },
}

impl fmt::Display for PickId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PickId::Whole { key, fp } => write!(f, "whole:{key}:{fp}"),
            PickId::Free { key, start, len, fp } => write!(f, "free:{key}:{start}:{len}:{fp}"),
            PickId::Part { key, number, fp } => write!(f, "part:{key}:{number}:{fp}"),
            PickId::Keep { key, number, id } => write!(f, "keep:{key}:{number}:{id}"),
        }
    }
}

impl PickId {
    pub fn parse(v: &str) -> Result<PickId, String> {
        PickId::read(v).ok_or_else(|| format!("disk_pick {v:?} is not one that cachedisk volumes disk lists"))
    }

    fn read(v: &str) -> Option<PickId> {
        let fields: Vec<&str> = v.trim().split(':').collect();
        let key = fields.get(1)?.to_string();
        if !(1..=32).contains(&key.len()) || !key.chars().all(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        let fp = |s: &str| (s.len() == 8 && s.chars().all(|c| c.is_ascii_hexdigit())).then(|| s.to_ascii_lowercase());
        let number = |s: &str| s.parse().ok().filter(|&n| n > 0);
        Some(match fields[..] {
            ["whole", _, p] => PickId::Whole { key, fp: fp(p)? },
            ["free", _, s, l, p] => PickId::Free { key, start: s.parse().ok()?, len: l.parse().ok()?, fp: fp(p)? },
            ["part", _, n, p] => PickId::Part { key, number: number(n)?, fp: fp(p)? },
            ["keep", _, n, id] => PickId::Keep { key, number: number(n)?, id: Guid::parse(id)? },
            _ => return None,
        })
    }

    pub fn key(&self) -> &str {
        let (PickId::Whole { key, .. }
        | PickId::Free { key, .. }
        | PickId::Part { key, .. }
        | PickId::Keep { key, .. }) = self;
        key
    }

    /// The start and length, in bytes, of what setting the drive up changes or erases.
    pub fn region(&self, d: &DiskView) -> Option<(u64, u64)> {
        match self {
            PickId::Whole { .. } => Some((0, d.size)),
            PickId::Free { start, len, .. } => Some((*start, *len)),
            PickId::Part { number, .. } | PickId::Keep { number, .. } => {
                d.parts.iter().find(|p| p.number == *number).map(|p| (p.start, p.size))
            }
        }
    }
}

/// Of what the disk is and how it is divided, but not of what takes admin rights to read.
pub(super) fn fingerprint(d: &DiskView) -> String {
    let mut b = format!("{}\0{}\0", d.key, d.ident).into_bytes();
    b.extend(d.size.to_le_bytes());
    b.extend(d.sector.to_le_bytes());
    for p in &d.parts {
        b.extend(p.number.to_le_bytes());
        b.extend(p.start.to_le_bytes());
        b.extend(p.size.to_le_bytes());
    }
    format!("{:08x}", gpt::crc32(&b))
}

/// The first byte partitions can take on a disk of `size` bytes, and the one after the last: whole MiBs,
/// with room at the end for the GPT's backup.
pub(super) fn usable(size: u64) -> (u64, u64) {
    let hi = size.saturating_sub(MIB) / MIB * MIB;
    (MIB, hi.max(MIB))
}

/// The starts and lengths of a GPT disk's free regions that could hold a drive, in whole MiBs.
pub(super) fn free_regions(d: &DiskView) -> Vec<(u64, u64)> {
    let (mut at, hi) = usable(d.size);
    let mut taken: Vec<(u64, u64)> = d.parts.iter().map(|p| (p.start, p.start.saturating_add(p.size))).collect();
    taken.sort_unstable();
    taken.push((hi, hi));
    let mut out = Vec::new();
    for (s, e) in taken {
        let start = at.div_ceil(MIB) * MIB;
        let len = (s.min(hi) / MIB * MIB).saturating_sub(start);
        if len >= MIN_SIZE {
            out.push((start, len));
        }
        at = at.max(e);
    }
    out
}

/// What a partition that setup never replaces is.
fn protected(t: Guid) -> Option<String> {
    const KNOWN: [(&str, &str); 7] = [
        ("C12A7328-F81F-11D2-BA4B-00A0C93EC93B", "an EFI system partition, which this computer may need to start"),
        ("21686148-6449-6E6F-744E-656564454649", "a BIOS boot partition, which this computer may need to start"),
        ("E3C9E316-0B5C-4DB8-817D-F92DF00215AE", "Windows' reserved partition"),
        ("DE94BBA4-06D1-4D40-A16A-BFD50179D6AC", "Windows' recovery partition"),
        ("5808C8AA-7E8F-42E0-85D2-E1E90434CFB3", "part of a Windows dynamic disk"),
        ("AF9B60A0-1431-4F62-BC68-3311714A69AD", "part of a Windows dynamic disk"),
        ("E75CAF8F-F680-4CEE-AFA3-B001E56EFC2D", "part of a Windows storage pool"),
    ];
    KNOWN.iter().find(|(g, _)| Guid::parse(g) == Some(t)).map(|(_, what)| format!("it is {what}"))
}

fn too_small(len: u64) -> Option<String> {
    (len < MIN_SIZE).then(|| format!("it is too small: a drive needs at least {}", fmt_size(MIN_SIZE)))
}

fn it_is(busy: &Option<String>) -> Option<String> {
    busy.as_ref().map(|b| format!("it is {b}"))
}

/// Why nothing new can be made on the disk.
fn untouchable(d: &DiskView) -> Option<String> {
    let system = || format!("{} is the disk this computer runs from, which setup never changes", d.shown);
    d.refused.clone().or_else(|| d.system.then(system))
}

/// What a partition holds, in a few words.
fn short(p: &PartView) -> String {
    match &p.contents {
        Ok(Contents::Blank) => "blank".into(),
        Ok(Contents::Cachedisk(h)) => format!("the cachedisk volume {:?}", h.label),
        Ok(Contents::Other(what)) => what.clone(),
        Err(_) => "what it holds is not known".into(),
    }
}

fn named(p: &PartView) -> String {
    if p.name.is_empty() {
        return String::new();
    }
    format!(" named {:?}", p.name)
}

/// What setup can do with a disk, in the order `volumes disk` lists it.
pub(super) fn candidates(d: &DiskView) -> Vec<Candidate> {
    let fp = fingerprint(d);
    if d.table != Table::Gpt {
        return vec![whole(d, &fp)];
    }
    let of_type =
        |ours: bool| d.parts.iter().filter(move |p| p.type_guid.is_some_and(|t| (t == PARTITION_TYPE) == ours));
    let mut out: Vec<Candidate> = of_type(true).filter_map(|p| Some(keep(d, p, p.id?))).collect();
    out.extend(free_regions(d).into_iter().map(|region| free(d, &fp, region)));
    // An empty GPT disk is free space already.
    if !d.parts.is_empty() {
        out.push(whole(d, &fp));
    }
    out.extend(of_type(false).map(|p| replace(d, &fp, p)));
    out
}

/// What setup's command line names a pick by.
#[cfg(any(windows, target_os = "linux"))]
fn named_by(pick: &PickId) -> String {
    super::sys::shown(pick)
}

/// macOS sets no drive up on a disk; its tests name a pick by its text.
#[cfg(not(any(windows, target_os = "linux")))]
fn named_by(pick: &PickId) -> String {
    pick.to_string()
}

fn candidate(d: &DiskView, pick: PickId, title: String, detail: String, size: u64) -> Candidate {
    Candidate {
        pick: vec![("disk_pick", pick.to_string())],
        title,
        detail,
        named: named_by(&pick),
        size: Some(size),
        sector: Some(d.sector),
        contents: Ok(Contents::Blank),
        erases: None,
        warnings: d.warnings.clone(),
        blocked: None,
        volume: None,
        in_use_by: None,
        name: None,
    }
}

fn keep(d: &DiskView, p: &PartView, id: Guid) -> Candidate {
    let pick = PickId::Keep { key: d.key.clone(), number: p.number, id };
    let detail = format!("cachedisk's partition{}, on {} ({}, {})", named(p), d.shown, d.about, fmt_size(d.size));
    Candidate {
        contents: p.contents.clone(),
        blocked: d.refused.clone().or_else(|| it_is(&p.busy)).or_else(|| too_small(p.size)),
        volume: Some(VolumeId { backend: super::KIND_NAME, value: id.to_string() }),
        // See `partition_name`.
        name: p.name.strip_prefix("cachedisk ").and_then(drive_name_from),
        ..candidate(d, pick, p.shown.clone(), detail, p.size)
    }
}

fn free(d: &DiskView, fp: &str, (start, len): (u64, u64)) -> Candidate {
    let pick = PickId::Free { key: d.key.clone(), start, len, fp: fp.into() };
    let title = format!("{} (free space from {})", d.shown, fmt_size(start));
    let detail = format!("{}, {}: a new partition in free space; nothing is erased", d.about, fmt_size(d.size));
    Candidate { blocked: untouchable(d), ..candidate(d, pick, title, detail, len) }
}

fn whole(d: &DiskView, fp: &str) -> Candidate {
    let pick = PickId::Whole { key: d.key.clone(), fp: fp.into() };
    let (lo, hi) = usable(d.size);
    let title = format!("{} (the whole disk)", d.shown);
    let detail = format!("{}, {}: a new GPT partition table with one partition", d.about, fmt_size(d.size));
    let count = match d.parts.len() {
        1 => "1 partition".to_string(),
        n => format!("{n} partitions"),
    };
    let divided = |table: &str| {
        let parts = if d.parts.is_empty() { ", empty".into() } else { format!(" with {count}") };
        Ok(Contents::Other(format!("{table}{parts}")))
    };
    let contents = match &d.table {
        Table::None => Ok(d.holds.clone().map_or(Contents::Blank, Contents::Other)),
        Table::Unknown if d.parts.is_empty() => Err("only an administrator can read it".into()),
        Table::Unknown => Ok(Contents::Other(count)),
        Table::Gpt => divided("a GPT partition table"),
        Table::Other(what) => divided(what),
    };
    let erases = match (&d.table, &d.holds) {
        _ if !d.parts.is_empty() => {
            let list: Vec<String> = d.parts.iter().map(|p| format!("{} ({})", p.shown, short(p))).collect();
            Some(format!("everything on it: {}", list.join(", ")))
        }
        (Table::None, Some(what)) => Some(format!("what it holds ({what})")),
        (Table::Unknown, _) => Some("whatever it holds (only an administrator can tell)".into()),
        _ => None,
    };
    let busy_part = || d.parts.iter().find_map(|p| Some(format!("{} is {}", p.shown, p.busy.as_ref()?)));
    let blocked = untouchable(d).or_else(busy_part).or_else(|| it_is(&d.busy)).or_else(|| too_small(hi - lo));
    Candidate { contents, erases, blocked, ..candidate(d, pick, title, detail, hi - lo) }
}

fn replace(d: &DiskView, fp: &str, p: &PartView) -> Candidate {
    let pick = PickId::Part { key: d.key.clone(), number: p.number, fp: fp.into() };
    let detail = format!(
        "partition {}{} of {} ({}, {}): replaced by a new partition",
        p.number,
        named(p),
        d.shown,
        d.about,
        fmt_size(d.size)
    );
    Candidate {
        contents: p.contents.clone(),
        erases: Some(format!("the partition {} and what it holds ({})", p.shown, short(p))),
        blocked: untouchable(d)
            .or_else(|| it_is(&p.busy))
            .or_else(|| p.type_guid.and_then(protected))
            .or_else(|| too_small(p.size)),
        ..candidate(d, pick, p.shown.clone(), detail, p.size)
    }
}

#[cfg(any(windows, target_os = "linux"))]
pub(super) use imp::SETUP;

#[cfg(any(windows, target_os = "linux"))]
mod imp {
    use super::super::{partition_name, sys};
    use super::*;
    use crate::backend::{Answers, BackendSetup, Found, Pick, PickSettings, Question, Reach, UndoStep};
    use crate::setup::step;
    use cachedisk_engine::align::AlignedBuf;
    use cachedisk_engine::{IoMode, Storage};
    use std::collections::BTreeMap;
    use std::io;
    use std::path::Path;
    use std::time::{Duration, Instant};

    pub struct Setup;

    pub static SETUP: Setup = Setup;

    impl BackendSetup for Setup {
        fn questions(&self) -> &'static [Question] {
            &[]
        }

        fn find(&self, _: &Answers) -> Result<Found, String> {
            Ok(Found { about: Vec::new(), candidates: sys::disks()?.iter().flat_map(candidates).collect() })
        }

        fn request(&self, m: &mut BTreeMap<String, String>) -> Result<Box<dyn Pick>, String> {
            let v = m.remove("disk_pick").ok_or("the request has no disk_pick (cachedisk volumes disk lists them)")?;
            let pick = PickId::parse(&v)?;
            // A new partition gets its GUID now: the drive's settings are written before it is made.
            let id = match pick {
                PickId::Keep { id, .. } => id,
                _ => Guid(crate::admin::random_uuid()?.0),
            };
            Ok(Box::new(Picked { named: sys::shown(&pick), pick, id }))
        }
    }

    #[derive(Debug)]
    struct Picked {
        pick: PickId,
        /// The kept partition's unique GUID, or the new one's.
        id: Guid,
        named: String,
    }

    impl Pick for Picked {
        fn named(&self) -> &str {
            &self.named
        }

        fn id(&self) -> VolumeId {
            VolumeId { backend: super::super::KIND_NAME, value: self.id.to_string() }
        }

        fn settings(&self, _: &Path, _: &str) -> PickSettings {
            PickSettings { lines: format!("backend = disk\ndisk_partition = {}\n", self.id), files: Vec::new() }
        }

        fn reach(&self, how: &Reach, undo: &mut Vec<UndoStep>) -> Result<(), String> {
            let named = &self.named;
            step(&format!("Looking at {named} again"));
            let want = self.pick.to_string();
            let disks = sys::disks()?;
            let found = disks.iter().find(|d| d.key == self.pick.key()).and_then(|d| {
                let c = candidates(d).into_iter().find(|c| c.pick[0].1 == want)?;
                Some((d, c))
            });
            let (d, c) = found.ok_or_else(|| {
                format!("{named} is not as it was when its disk was listed (or it is gone): list the disks again")
            })?;
            if let Some(b) = &c.blocked {
                return Err(format!("{named} cannot hold a drive: {b}"));
            }
            let (mut start, mut len) = self.pick.region(d).ok_or("the partition is gone")?;
            let overlaps = |(key, s, l): &(String, u64, u64)| {
                *key == d.key && *s < start.saturating_add(len) && start < s.saturating_add(*l)
            };
            if let Some(path) = how.protected.iter().find(|p| sys::under(p).iter().any(overlaps)) {
                return Err(format!("{} is on {named}, where the drive's partition would go", path.display()));
            }
            let kind = match self.pick {
                PickId::Keep { .. } => return Ok(()),
                PickId::Whole { .. } => MakeKind::Whole,
                PickId::Free { .. } => MakeKind::Free,
                PickId::Part { number, .. } => MakeKind::Replace { number },
            };
            if let Some(what) = &c.erases {
                if !how.may_erase {
                    return Err(format!(
                        "setting the drive up on {named} erases {what}: that needs format = yes and \
                         erase_other_data = yes{}",
                        if cfg!(windows) { "" } else { " (through pkexec: cachedisk setup-erase)" }
                    ));
                }
                (how.confirm)(&format!(
                    "Erase {what}, and set up the drive {} on {named}?\n\nEverything there will be lost, and this \
                     cannot be undone.",
                    how.drive
                ))?;
            }
            if kind == MakeKind::Whole {
                let (lo, hi) = usable(d.size);
                (start, len) = (lo, hi - lo);
            }
            step(&format!("Making cachedisk's partition on {}", d.shown));
            let m = Making { disk: d, kind, start, len, id: self.id, name: partition_name(how.drive) };
            sys::make(&m, undo)?;
            step("Clearing the start and end of the new partition");
            clear_ends(&*sys::open(self.id, IoMode::Handles(1))?.storage)
                .map_err(|e| format!("cannot clear the new partition: {e}"))
        }
    }

    /// Zeros a new partition's first and last MiB, where a partition table, a file system or a cachedisk
    /// header would be, so that setup finds it blank.
    fn clear_ends(s: &dyn Storage) -> io::Result<()> {
        let (size, sector) = (s.size(), u64::from(s.sector_size()));
        let zeros = AlignedBuf::zeroed(MIB as usize);
        let until = Instant::now() + Duration::from_secs(10);
        for at in [0, size.saturating_sub(MIB) / sector * sector] {
            let len = (size - at).min(MIB) as usize;
            again_while(until, not_ready, || s.write_at(at, &zeros[..len]))?;
        }
        again_while(until, not_ready, || s.flush())
    }

    /// Windows' "the device is not ready" (ERROR_NOT_READY). A disk said it once in CI to the first write
    /// after setup changed its partition table: it says so for as long as it is taking a change in.
    pub fn not_ready(e: &io::Error) -> bool {
        cfg!(windows) && e.raw_os_error() == Some(21)
    }

    /// Runs `f` every 100 ms for as long as it fails with a `transient` error, until `until` has passed.
    pub fn again_while<T>(
        until: Instant,
        transient: fn(&io::Error) -> bool,
        mut f: impl FnMut() -> io::Result<T>,
    ) -> io::Result<T> {
        loop {
            match f() {
                Err(e) if transient(&e) && Instant::now() < until => std::thread::sleep(Duration::from_millis(100)),
                r => return r,
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MakeKind {
    /// A new GPT with this one partition.
    Whole,
    /// A new partition in free space.
    Free,
    /// Partition `number`, replaced in place.
    Replace { number: u32 },
}

/// The partition setup makes.
pub(super) struct Making<'a> {
    pub disk: &'a DiskView,
    pub kind: MakeKind,
    /// On the disk, in bytes, as is `len`. Windows' own tools place a whole disk's partition after the one
    /// Windows reserves.
    pub start: u64,
    pub len: u64,
    pub id: Guid,
    pub name: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the disk calls not ready is asked again until it lands, or the
    /// wait is over; any other error ends it at once.
    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn a_disk_that_is_not_ready_is_asked_again() {
        use std::io;
        use std::time::{Duration, Instant};
        let busy = |e: &io::Error| e.kind() == io::ErrorKind::WouldBlock;
        let later = Instant::now() + Duration::from_secs(5);
        let mut calls = 0;
        let r = imp::again_while(later, busy, || {
            calls += 1;
            if calls < 3 {
                Err(io::ErrorKind::WouldBlock.into())
            } else {
                Ok(7)
            }
        });
        assert_eq!((r.unwrap(), calls), (7, 3));
        calls = 0;
        let r: io::Result<()> = imp::again_while(later, busy, || {
            calls += 1;
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert_eq!((r.unwrap_err().kind(), calls), (io::ErrorKind::PermissionDenied, 1));
        let (t0, wait) = (Instant::now(), Duration::from_millis(250));
        calls = 0;
        let r: io::Result<()> = imp::again_while(t0 + wait, busy, || {
            calls += 1;
            Err(io::ErrorKind::WouldBlock.into())
        });
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert!(calls >= 2 && t0.elapsed() >= wait && t0.elapsed() < Duration::from_secs(3), "{calls} calls");
        // ERROR_NOT_READY is 21 on Windows; elsewhere 21 is another error.
        assert_eq!(imp::not_ready(&io::Error::from_raw_os_error(21)), cfg!(windows));
        assert!(!imp::not_ready(&io::Error::from_raw_os_error(5)));
    }

    fn part(number: u32, start: u64, size: u64, typ: &str) -> PartView {
        PartView {
            number,
            shown: format!("/dev/sdb{number}"),
            start,
            size,
            type_guid: Guid::parse(typ),
            id: Guid::parse(&format!("00000000-0000-4000-8000-00000000000{number}")),
            name: String::new(),
            contents: Ok(Contents::Other("a file system (ext4)".into())),
            busy: None,
        }
    }

    const LINUX_DATA: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";
    const OURS: &str = "1CBECC3D-430E-450E-B7CC-65076847DD58";
    const GIB: u64 = 1 << 30;

    fn disk(parts: Vec<PartView>) -> DiskView {
        DiskView {
            key: "sdb".into(),
            shown: "/dev/sdb".into(),
            about: "WDC WD40EFRX, SATA hard disk".into(),
            size: 100 * GIB,
            sector: 512,
            ident: "WD-123".into(),
            table: Table::Gpt,
            holds: None,
            parts,
            refused: None,
            system: false,
            busy: None,
            warnings: Vec::new(),
        }
    }

    fn picks(d: &DiskView) -> Vec<String> {
        candidates(d).into_iter().map(|c| c.pick[0].1.clone()).collect()
    }

    #[test]
    fn picks_are_read_back_as_written() {
        let id = Guid::parse(OURS).unwrap();
        for p in [
            PickId::Whole { key: "nvme1n1".into(), fp: "0a1b2c3d".into() },
            PickId::Free { key: "2".into(), start: 1 << 20, len: 5 << 30, fp: "ffffffff".into() },
            PickId::Part { key: "sdb".into(), number: 3, fp: "00000000".into() },
            PickId::Keep { key: "sdb".into(), number: 1, id },
        ] {
            assert_eq!(PickId::parse(&p.to_string()).unwrap(), p);
        }
        assert_eq!(
            PickId::parse("keep:sdb:1:1cbecc3d-430e-450e-b7cc-65076847dd58").unwrap(),
            PickId::Keep { key: "sdb".into(), number: 1, id }
        );
        for bad in [
            "",
            "whole:sdb",
            "whole:sd/b:0a1b2c3d",
            "whole:sdb:0a1b2c3",
            "whole:sdb:0a1b2c3g",
            "part:sdb:0:0a1b2c3d",
            "free:sdb:x:1:0a1b2c3d",
            "keep:sdb:1:not-a-guid",
            "erase:sdb:0a1b2c3d",
        ] {
            assert!(PickId::parse(bad).unwrap_err().contains("volumes disk lists"), "{bad}");
        }
    }

    #[test]
    fn a_blank_disk_and_one_without_partitions() {
        let mut d = disk(Vec::new());
        d.table = Table::None;
        let c = candidates(&d);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].title, "/dev/sdb (the whole disk)");
        assert_eq!(c[0].contents, Ok(Contents::Blank));
        assert_eq!((c[0].erases.as_deref(), c[0].blocked.as_deref()), (None, None));
        assert_eq!(c[0].size, Some(100 * GIB - 2 * MIB));
        assert!(c[0].pick[0].1.starts_with("whole:sdb:"), "{:?}", c[0].pick);
        d.holds = Some("a file system (ext4)".into());
        let c = candidates(&d);
        assert_eq!(c[0].erases.as_deref(), Some("what it holds (a file system (ext4))"));
        // An empty GPT is free space: nothing is erased.
        let d = disk(Vec::new());
        let c = candidates(&d);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].pick[0].1, format!("free:sdb:{}:{}:{}", MIB, 100 * GIB - 2 * MIB, fingerprint(&d)));
        assert_eq!(c[0].erases, None);
        // Unknown without administrator rights: erasing may lose data.
        let mut d = disk(Vec::new());
        d.table = Table::Unknown;
        let c = candidates(&d);
        assert_eq!(c.len(), 1);
        assert!(c[0].contents.is_err());
        assert!(c[0].erases.as_deref().unwrap().contains("only an administrator can tell"));
    }

    #[test]
    fn partitions_free_space_and_what_each_pick_erases() {
        let mut ours = part(2, 40 * GIB, 20 * GIB, OURS);
        ours.contents = Ok(Contents::Blank);
        ours.name = "cachedisk media".into();
        let d = disk(vec![part(1, MIB, 10 * GIB, LINUX_DATA), ours, part(3, 70 * GIB, 512 * MIB, LINUX_DATA)]);
        let fp = fingerprint(&d);
        let c = candidates(&d);
        let p = picks(&d);
        assert_eq!(
            p,
            [
                "keep:sdb:2:00000000-0000-4000-8000-000000000002".to_string(),
                format!("free:sdb:{}:{}:{fp}", 10 * GIB + MIB, 30 * GIB - MIB),
                format!("free:sdb:{}:{}:{fp}", 60 * GIB, 10 * GIB),
                format!("free:sdb:{}:{}:{fp}", 70 * GIB + 512 * MIB, 30 * GIB - 512 * MIB - MIB),
                format!("whole:sdb:{fp}"),
                format!("part:sdb:1:{fp}"),
                format!("part:sdb:3:{fp}"),
            ]
        );
        let keep = &c[0];
        assert_eq!(
            keep.volume,
            Some(VolumeId { backend: "disk", value: "00000000-0000-4000-8000-000000000002".into() })
        );
        assert_eq!((keep.erases.as_deref(), keep.blocked.as_deref()), (None, None));
        // The drive it was made for gives its name; the others have none.
        assert_eq!(keep.name.as_deref(), Some("media"));
        assert!(c[1..].iter().all(|c| c.name.is_none()));
        assert!(
            keep.detail.starts_with("cachedisk's partition named \"cachedisk media\", on /dev/sdb"),
            "{}",
            keep.detail
        );
        assert_eq!(c[1].title, "/dev/sdb (free space from 10.0 GiB)");
        assert_eq!(c[1].erases, None);
        let whole = &c[4];
        assert_eq!(
            whole.erases.as_deref(),
            Some(
                "everything on it: /dev/sdb1 (a file system (ext4)), /dev/sdb2 (blank), /dev/sdb3 (a file system \
                 (ext4))"
            )
        );
        assert_eq!(whole.contents, Ok(Contents::Other("a GPT partition table with 3 partitions".into())));
        assert_eq!(c[5].erases.as_deref(), Some("the partition /dev/sdb1 and what it holds (a file system (ext4))"));
        assert_eq!(c[5].blocked, None);
        assert_eq!(c[6].blocked.as_deref(), Some("it is too small: a drive needs at least 1.0 GiB"));
    }

    #[test]
    fn what_cannot_be_picked() {
        let mut busy = part(1, MIB, 10 * GIB, LINUX_DATA);
        busy.busy = Some("mounted at /data: unmount it first".into());
        let esp = part(2, 10 * GIB + MIB, 2 * GIB, "C12A7328-F81F-11D2-BA4B-00A0C93EC93B");
        let mut d = disk(vec![busy, esp]);
        let c = candidates(&d);
        let blocked =
            |pick: &str| c.iter().find(|c| c.pick[0].1.starts_with(pick)).map(|c| c.blocked.clone()).expect(pick);
        assert_eq!(blocked("whole").as_deref(), Some("/dev/sdb1 is mounted at /data: unmount it first"));
        assert_eq!(blocked("part:sdb:1").as_deref(), Some("it is mounted at /data: unmount it first"));
        assert!(blocked("part:sdb:2").unwrap().contains("EFI system partition"));
        assert_eq!(blocked("free"), None, "free space beside a mounted partition can be used");
        // The system disk: nothing is made or erased there; a cachedisk
        // partition on it can be kept.
        d.parts.push(part(3, 20 * GIB, 10 * GIB, OURS));
        d.system = true;
        for c in candidates(&d) {
            let b = c.blocked.unwrap_or_default();
            if c.pick[0].1.starts_with("keep") {
                assert_eq!(b, "");
            } else {
                assert!(b.contains("runs from") || b.contains("EFI") || b.contains("mounted"), "{b}");
            }
        }
        // A read-only disk: nothing at all.
        d.refused = Some("it is read-only".into());
        assert!(candidates(&d).iter().all(|c| c.blocked.as_deref() == Some("it is read-only")));
        // A whole disk in use by LVM.
        let mut d = disk(Vec::new());
        d.table = Table::None;
        d.busy = Some("in use by LVM, RAID or encryption (dm-0)".into());
        assert_eq!(candidates(&d)[0].blocked.as_deref(), Some("it is in use by LVM, RAID or encryption (dm-0)"));
        // MBR: only the whole disk.
        let mut d = disk(vec![part(1, MIB, 10 * GIB, LINUX_DATA)]);
        d.table = Table::Other("an MBR partition table".into());
        let p = picks(&d);
        assert_eq!(p.len(), 1);
        assert!(p[0].starts_with("whole:"));
        assert_eq!(candidates(&d)[0].contents, Ok(Contents::Other("an MBR partition table with 1 partition".into())));
        // Too small for a drive.
        let mut d = disk(Vec::new());
        d.table = Table::None;
        d.size = 512 * MIB;
        assert!(candidates(&d)[0].blocked.as_deref().unwrap().contains("too small"));
    }

    #[test]
    fn the_fingerprint_follows_the_disk() {
        let d = disk(vec![part(1, MIB, 10 * GIB, LINUX_DATA)]);
        let fp = fingerprint(&d);
        assert_eq!(fp.len(), 8);
        let mut e = d.clone();
        e.parts[0].size += MIB;
        assert_ne!(fingerprint(&e), fp, "a resized partition");
        let mut e = d.clone();
        e.ident = "WD-456".into();
        assert_ne!(fingerprint(&e), fp, "another disk under the same name");
        let mut e = d.clone();
        e.parts[0].contents = Err("x".into());
        e.table = Table::Unknown;
        assert_eq!(fingerprint(&e), fp, "what can be read with or without rights is left out");
    }

    /// A loop device on a sparse file of its own, let go at the end.
    #[cfg(target_os = "linux")]
    struct Spare {
        dev: String,
        image: std::path::PathBuf,
    }

    #[cfg(target_os = "linux")]
    impl Drop for Spare {
        fn drop(&mut self) {
            let _ = std::process::Command::new("losetup").args(["-d", &self.dev]).status();
            let _ = std::fs::remove_file(&self.image);
        }
    }

    /// With root's rights, makes each kind of partition on a loop device of
    /// 4 GiB of its own, and undoes it. Needs root, losetup, sfdisk and
    /// partx: skipped without them, unless CACHEDISK_TEST_AS_ROOT is set
    /// (as in CI, which runs this test as root).
    #[cfg(target_os = "linux")]
    #[test]
    fn makes_and_undoes_partitions_on_a_spare_disk() {
        use super::super::sys;
        use crate::backend::{BackendSetup, Reach, UndoStep};
        use cachedisk_engine::IoMode;
        use std::collections::BTreeMap;
        let must = std::env::var_os("CACHEDISK_TEST_AS_ROOT").is_some();
        extern "C" {
            fn geteuid() -> u32;
        }
        // SAFETY: no arguments.
        let root = unsafe { geteuid() } == 0;
        let missing: Vec<&str> = ["losetup", "sfdisk", "partx"]
            .into_iter()
            .filter(|t| std::process::Command::new(t).arg("--version").output().is_err())
            .collect();
        if !root || !missing.is_empty() {
            assert!(!must, "cannot run: root {root}, missing {missing:?}");
            eprintln!("skipped: needs root (root: {root}) and {missing:?}");
            return;
        }
        let image = std::env::temp_dir().join(format!("cachedisk-spare-{}.img", std::process::id()));
        std::fs::File::create(&image).unwrap().set_len(4 << 30).unwrap();
        let out = std::process::Command::new("losetup")
            .args(["-f", "--show", "-P", image.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(out.status.success(), "losetup: {}", String::from_utf8_lossy(&out.stderr));
        let spare = Spare { dev: String::from_utf8_lossy(&out.stdout).trim().to_string(), image };
        let key = spare.dev.trim_start_matches("/dev/").to_string();
        let view = || sys::disks().unwrap().into_iter().find(|d| d.key == key).expect("the spare disk is listed");
        let pick = |prefix: &str| {
            let d = view();
            let c = candidates(&d).into_iter().find(|c| c.pick[0].1.starts_with(prefix));
            c.unwrap_or_else(|| panic!("no {prefix} pick in {:?}", picks(&d)))
        };
        let reach = |c: &Candidate| -> (Guid, Vec<UndoStep>) {
            assert_eq!(c.blocked, None, "{}", c.title);
            let mut m = BTreeMap::from([("disk_pick".to_string(), c.pick[0].1.clone())]);
            let p = SETUP.request(&mut m).unwrap();
            let how = Reach { drive: "test", may_erase: true, protected: &[], confirm: &|_| Ok(()) };
            let mut undo = Vec::new();
            let r = p.reach(&how, &mut undo);
            assert!(r.is_ok(), "{}: {r:?}", c.title);
            (Guid::parse(&p.id().value).unwrap(), undo)
        };
        let blank_ends = |id: Guid| {
            let o = sys::open(id, IoMode::Handles(1)).unwrap();
            let mut b = vec![1u8; MIB as usize];
            o.storage.read_at(0, &mut b).unwrap();
            assert!(b.iter().all(|&x| x == 0), "the new partition's first MiB is zeros");
            o.desc
        };
        let undo_all = |undo: Vec<UndoStep>, id: Guid| {
            for u in undo.into_iter().rev() {
                u();
            }
            assert!(sys::open(id, IoMode::Handles(1)).is_err(), "the partition is gone again");
        };

        // The whole disk (blank: a new sparse file): a new GPT with one
        // partition.
        let dev = spare.dev.clone();
        let (id, undo) = reach(&pick("whole:"));
        println!("whole: {}", blank_ends(id));
        assert!(picks(&view())[0].starts_with("keep:"), "it is listed as cachedisk's");
        // Opened again while this process holds it, as the engine does after
        // an I/O error (it keeps its last handle meanwhile): a handle on the
        // same open file, and the partition stays this process's alone.
        {
            use crate::backend::Backend;
            let (dev, _) = super::super::Disk::new(id, IoMode::Handles(1)).device(None).unwrap();
            let a = dev.open().unwrap();
            let b = dev.open().expect("opened again while the first handle lives");
            b.write_at(0, &[5u8; 4096]).unwrap();
            let mut back = vec![0u8; 4096];
            a.read_at(0, &mut back).unwrap();
            assert!(back.iter().all(|&x| x == 5), "both handles are on the same partition");
            assert!(sys::open(id, IoMode::Handles(1)).is_err(), "nothing else opens it meanwhile");
            drop(a);
            b.read_at(0, &mut back).unwrap();
            assert!(sys::open(id, IoMode::Handles(1)).is_err(), "the second handle holds it alone");
            drop(b);
            let c = dev.open().expect("opened afresh once both are gone");
            c.write_at(0, &[0u8; 4096]).unwrap();
            drop((c, dev));
            assert!(sys::open(id, IoMode::Handles(1)).is_ok(), "nothing holds it any more");
        }
        undo_all(undo, id);

        // Free space on the GPT left behind.
        let free = pick("free:");
        let (id, undo) = reach(&free);
        println!("free: {}", blank_ends(id));
        undo_all(undo, id);

        // A partition of another kind, with data, replaced in its place.
        let mut child = std::process::Command::new("sfdisk")
            .args(["--append", &dev])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"start=2048, size=2097152, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4\n")
            .unwrap();
        assert!(child.wait().unwrap().success());
        // Where the kernel may not read a table again (a container).
        assert!(std::process::Command::new("partx").args(["--update", &dev]).status().unwrap().success());
        let part = pick("part:");
        assert_eq!(part.contents, Ok(Contents::Blank));
        let (id, undo) = reach(&part);
        println!("part: {}", blank_ends(id));
        let keep = pick("keep:");
        assert_eq!(keep.volume.as_ref().map(|v| v.value.clone()), Some(id.to_string()));
        assert!(keep.detail.contains("\"cachedisk test\""), "{}", keep.detail);
        // A kept partition is left as it is.
        let (kept, nothing) = reach(&keep);
        assert_eq!((kept, nothing.len()), (id, 0));
        undo_all(undo, id);
    }

    #[test]
    fn regions_each_pick_changes() {
        let d = disk(vec![part(1, MIB, 10 * GIB, LINUX_DATA)]);
        assert_eq!(PickId::Whole { key: "sdb".into(), fp: "0".repeat(8) }.region(&d), Some((0, 100 * GIB)));
        assert_eq!(PickId::Part { key: "sdb".into(), number: 1, fp: "0".repeat(8) }.region(&d), Some((MIB, 10 * GIB)));
        assert_eq!(PickId::Part { key: "sdb".into(), number: 2, fp: "0".repeat(8) }.region(&d), None);
        assert_eq!(usable(100 * GIB), (MIB, 100 * GIB - MIB));
        assert_eq!(usable(100 * GIB + 1234), (MIB, 100 * GIB - MIB));
    }
}
