//! The disk backend on Linux. udev names each GPT partition by its unique
//! GUID (`/dev/disk/by-partuuid/`); without that name the kernel's
//! partitions are matched against their disks' tables. The type is checked
//! in the disk's own partition table, and the partition is opened
//! exclusively for direct I/O: the kernel then refuses to mount it, and
//! refuses a second program that asks for it exclusively.
//!
//! Setup lists the disks from sysfs, what udev found on them (lsblk), and
//! what is mounted, swapped on or held by LVM, RAID or encryption; with
//! root's rights it reads the partition tables itself, and asks the kernel
//! whether anything holds a disk (an exclusive open). Partitions are made
//! with sfdisk and announced to the kernel with partx.

use super::gpt::{self, Guid};
use super::setup::{DiskView, MakeKind, Making, PartView, PickId, Table};
use super::{Held, Opened, PARTITION_TYPE};
use crate::admin::fmt_size;
use crate::backend::{contents_of, Contents, UndoStep};
use cachedisk_engine::{unix, IoMode};
use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

const MIB: u64 = 1 << 20;

/// A partition the kernel shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Located {
    /// Its device: `/dev/sdb2`.
    pub dev: PathBuf,
    /// Its disk's name: `sdb`.
    pub disk: String,
    /// Its number on the disk: 2.
    pub number: u32,
    /// Where it starts on the disk, and its size, in bytes.
    pub start: u64,
    pub size: u64,
}

/// A line of sysfs, trimmed.
pub(super) fn sysfs(path: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn block(name: &str) -> PathBuf {
    Path::new("/sys/class/block").join(name)
}

/// The names in a sysfs folder (a disk's holders, a device's slaves).
fn names_in(dir: impl AsRef<Path>) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    v.sort();
    v
}

/// What the kernel shows about the partition called `name` (`sdb2`).
fn partition(name: &str) -> Result<Located, String> {
    let dir = block(name);
    let number = sysfs(dir.join("partition"))
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| format!("/dev/{name} is not a partition"))?;
    // Both in 512-byte units, whatever the disk's sector size.
    let sectors = |f: &str| sysfs(dir.join(f)).and_then(|n| n.parse::<u64>().ok()).map(|n| n * 512);
    let (start, size) =
        sectors("start").zip(sectors("size")).ok_or_else(|| format!("/dev/{name}: no size in sysfs"))?;
    let disk = std::fs::canonicalize(&dir)
        .ok()
        .and_then(|p| p.parent().and_then(|d| d.file_name()).map(|d| d.to_string_lossy().into_owned()))
        .ok_or_else(|| format!("/dev/{name}: cannot tell its disk"))?;
    Ok(Located { dev: Path::new("/dev").join(name), disk, number, start, size })
}

/// The partition `number` of the disk `disk`, as the kernel names it:
/// `sdb2`, `nvme0n1p2`.
fn part_name(disk: &str, number: u32) -> String {
    if disk.ends_with(|c: char| c.is_ascii_digit()) {
        format!("{disk}p{number}")
    } else {
        format!("{disk}{number}")
    }
}

/// Finds the partition with this unique GUID: by udev's name for it, else
/// in every partitioned disk's table.
fn locate(id: Guid) -> Result<Located, String> {
    let link = Path::new("/dev/disk/by-partuuid").join(id.to_string().to_ascii_lowercase());
    if let Ok(dev) = std::fs::canonicalize(&link) {
        let name = dev.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        return partition(&name);
    }
    let mut disks: Vec<String> = Vec::new();
    let mut parts: Vec<Located> = Vec::new();
    for name in names_in("/sys/class/block") {
        if let Ok(p) = partition(&name) {
            if !disks.contains(&p.disk) {
                disks.push(p.disk.clone());
            }
            parts.push(p);
        }
    }
    for d in disks {
        let Ok(table) = read_table(&d) else { continue };
        if let Some(e) = table.entries.iter().find(|e| e.id == id) {
            if let Some(p) = parts.iter().find(|p| p.disk == d && p.number == e.index + 1) {
                return Ok(p.clone());
            }
        }
    }
    Err(format!("no partition has the GUID {id} (is its disk attached?)"))
}

/// The GPT of the disk called `disk` (`sdb`), and its sector size.
pub(super) fn read_table(disk: &str) -> Result<TableOf, String> {
    let path = Path::new("/dev").join(disk);
    let f = File::open(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let (size, sector) = unix::block_device_size(&f).map_err(|e| format!("{}: {e}", path.display()))?;
    let table = gpt::read(sector as u64, size, &mut |off, buf| f.read_exact_at(buf, off))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(TableOf {
        sector: sector as u64,
        entries: table.entries,
        first_usable: table.first_usable,
        last_usable: table.last_usable,
    })
}

/// A disk's GPT.
pub(super) struct TableOf {
    pub sector: u64,
    pub entries: Vec<gpt::Entry>,
    /// The first and last sectors partitions may use.
    pub first_usable: u64,
    pub last_usable: u64,
}

/// Refuses the partition unless the disk's own table lists it where the
/// kernel shows it, with this GUID and cachedisk's type.
fn check(p: &Located, id: Guid) -> Result<(), String> {
    let t = read_table(&p.disk)?;
    let e = t.entries.iter().find(|e| e.index + 1 == p.number).ok_or_else(|| {
        format!("the partition table of /dev/{} has no partition {}: refusing {}", p.disk, p.number, p.dev.display())
    })?;
    if e.id != id {
        return Err(format!("partition {} of /dev/{} has the GUID {}, not {id}: refusing it", p.number, p.disk, e.id));
    }
    if e.type_guid != PARTITION_TYPE {
        return Err(format!(
            "the partition {id} ({}) is not of cachedisk's type: its type is {}. A drive's partition always is, so \
             it holds something else: refusing it",
            p.dev.display(),
            e.type_guid
        ));
    }
    if e.range(t.sector) != (p.start, p.size) {
        return Err(format!(
            "the partition table of /dev/{} places partition {} elsewhere than the kernel does: refusing it (has \
             the table changed? partx -u /dev/{} tells the kernel)",
            p.disk, p.number, p.disk
        ));
    }
    Ok(())
}

/// What the disk is, for messages: its model, its bus, SSD or hard disk.
pub(super) struct DiskFacts {
    pub model: String,
    pub bus: &'static str,
    pub rotational: Option<bool>,
    pub discard: bool,
    pub removable: bool,
}

pub(super) fn disk_facts(disk: &str) -> DiskFacts {
    let dir = block(disk);
    let path = std::fs::canonicalize(&dir).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let bus = if path.contains("/usb") {
        "USB"
    } else if path.contains("/nvme") {
        "NVMe"
    } else if path.contains("/ata") {
        "SATA"
    } else if path.contains("/virtio") {
        "virtual"
    } else {
        ""
    };
    let model = sysfs(dir.join("device/model")).unwrap_or_default();
    DiskFacts {
        model,
        bus,
        rotational: sysfs(dir.join("queue/rotational")).map(|r| r == "1"),
        discard: sysfs(dir.join("queue/discard_max_bytes")).and_then(|v| v.parse::<u64>().ok()).is_some_and(|n| n > 0),
        removable: sysfs(dir.join("removable")).is_some_and(|r| r == "1") || bus == "USB",
    }
}

impl DiskFacts {
    /// "WDC WD40EFRX, SATA hard disk".
    pub fn describe(&self) -> String {
        let kind = match self.rotational {
            Some(true) => "hard disk",
            Some(false) => "SSD",
            None => "disk",
        };
        let on = [self.bus, kind].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" ");
        if self.model.is_empty() {
            on
        } else {
            format!("{}, {on}", self.model)
        }
    }
}

pub(super) fn open(id: Guid, io: IoMode) -> Result<Opened, String> {
    open_with(id, io, None)
}

/// As [`open`], with the handle this process may hold on the partition
/// still: a new handle on its open file, if it is still the partition's.
pub(super) fn open_with(id: Guid, _io: IoMode, held: Option<&Held>) -> Result<Opened, String> {
    let p = locate(id)?;
    check(&p, id)?;
    let facts = disk_facts(&p.disk);
    // Trims go to an SSD that takes them, and not to a hard disk.
    let trim = facts.discard && facts.rotational != Some(true);
    let (storage, direct, same) = match held.and_then(|h| Some((h.again(&p.dev)?, h.direct))) {
        Some((s, direct)) => (s, direct, true),
        None => {
            let part =
                unix::open_partition(&p.dev, trim).map_err(|e| format!("cannot open {}: {e}", p.dev.display()))?;
            (part.storage, part.direct, false)
        }
    };
    use cachedisk_engine::Storage;
    if storage.size() != p.size {
        return Err(format!(
            "{} opens as {} bytes, and the kernel shows {}: refusing it",
            p.dev.display(),
            storage.size(),
            p.size
        ));
    }
    let desc = format!(
        "{}, partition {} of /dev/{} ({}), {}, {}-byte sectors{}{}",
        p.dev.display(),
        p.number,
        p.disk,
        facts.describe(),
        fmt_size(p.size),
        storage.sector_size(),
        if direct { "" } else { ", through the page cache" },
        if same { ", on the open file this process held" } else { "" }
    );
    let file = Arc::new(storage);
    let held = Held::new(&file, &p.dev, direct, None);
    Ok(Opened { storage: file, desc, rotational: facts.rotational, held })
}

// ------------------------------------------------------------- listing --

/// What udev found on a block device, as lsblk shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Udev {
    pub pttype: String,
    pub ptuuid: String,
    pub parttype: String,
    pub partuuid: String,
    pub partlabel: String,
    pub fstype: String,
    pub label: String,
}

const LSBLK_COLUMNS: &str = "KNAME,PTTYPE,PTUUID,PARTTYPE,PARTUUID,PARTLABEL,FSTYPE,LABEL";

/// Reads `lsblk -P` output: a line of `KEY="value"` pairs per device, with
/// quotes, backslashes and unprintable bytes as `\xHH`.
pub(super) fn parse_lsblk(text: &str) -> HashMap<String, Udev> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let mut rest = line.trim();
        let mut u = Udev::default();
        let mut kname = None;
        while let Some(eq) = rest.find("=\"") {
            let key = rest[..eq].trim();
            let after = &rest[eq + 2..];
            let end = after.find('"').unwrap_or(after.len());
            let value = unhex(&after[..end]);
            match key {
                "KNAME" => kname = Some(value),
                "PTTYPE" => u.pttype = value,
                "PTUUID" => u.ptuuid = value,
                "PARTTYPE" => u.parttype = value,
                "PARTUUID" => u.partuuid = value,
                "PARTLABEL" => u.partlabel = value,
                "FSTYPE" => u.fstype = value,
                "LABEL" => u.label = value,
                _ => {}
            }
            rest = after.get(end + 1..).unwrap_or("");
        }
        if let Some(k) = kname {
            out.insert(k, u);
        }
    }
    out
}

/// `\xHH` escapes, as lsblk writes them.
fn unhex(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex =
            b.get(i + 2..i + 4).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(c) if b[i] == b'\\' && b.get(i + 1) == Some(&b'x') => {
                out.push(c);
                i += 4;
            }
            _ => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn lsblk() -> HashMap<String, Udev> {
    let Some(program) = tool("lsblk") else { return HashMap::new() };
    match Command::new(program).args(["-P", "-b", "-o", LSBLK_COLUMNS]).stderr(Stdio::null()).output() {
        Ok(o) if o.status.success() => parse_lsblk(&String::from_utf8_lossy(&o.stdout)),
        _ => HashMap::new(),
    }
}

/// Whether udev has looked at the device (`major:minor`): what lsblk shows
/// then is what udev found, and nothing there means nothing found.
fn udev_knows(dev: &str) -> bool {
    Path::new("/run/udev/data").join(format!("b{dev}")).exists()
}

/// What uses which device.
struct Usage {
    /// Mount points, by device name (`sdb1`).
    mounts: HashMap<String, Vec<String>>,
    /// Swap devices in use.
    swaps: Vec<String>,
    /// The disks the system runs from: those under /, /boot, /usr, ...
    system: Vec<String>,
}

/// The kernel's name for a device path: `sdb1` for `/dev/sdb1` and its
/// links, `dm-0` for `/dev/mapper/root`.
fn kname(path: &str) -> Option<String> {
    if !path.starts_with("/dev/") {
        return None;
    }
    let real = std::fs::canonicalize(path).ok()?;
    Some(real.file_name()?.to_string_lossy().into_owned())
}

/// The disks a device lies on: a partition's disk, the devices under a
/// device mapper or RAID device, or the disk itself.
fn disks_under(name: &str, out: &mut Vec<String>) {
    if let Ok(p) = partition(name) {
        if !out.contains(&p.disk) {
            out.push(p.disk);
        }
        return;
    }
    let slaves = names_in(block(name).join("slaves"));
    if slaves.is_empty() && !out.iter().any(|o| o == name) {
        out.push(name.to_string());
    }
    for s in slaves {
        disks_under(&s, out);
    }
}

fn usage() -> Usage {
    let mut mounts: HashMap<String, Vec<String>> = HashMap::new();
    let mut system = Vec::new();
    for (at, _, source) in crate::localdisks::mounts() {
        let Some(name) = kname(&source) else { continue };
        if ["/", "/boot", "/boot/efi", "/efi", "/usr", "/var"].contains(&at.as_str()) {
            disks_under(&name, &mut system);
        }
        let list = mounts.entry(name).or_default();
        if !list.contains(&at) {
            list.push(at);
        }
    }
    let swaps = std::fs::read_to_string("/proc/swaps")
        .unwrap_or_default()
        .lines()
        .skip(1)
        .filter_map(|l| l.split_whitespace().next().and_then(kname))
        .collect();
    Usage { mounts, swaps, system }
}

/// Opening with O_EXCL fails with EBUSY when anything holds the device:
/// a mount, swap, device mapper, RAID, ZFS, or a program that opened it
/// exclusively (a drive's service). A whole disk is held while any of its
/// partitions is.
const O_EXCL: i32 = 0o200;
const EBUSY: i32 = 16;

/// Whether something holds the device; `None` if that cannot be asked
/// (without root's rights).
fn held(dev: &Path) -> Option<bool> {
    match std::fs::OpenOptions::new().read(true).custom_flags(O_EXCL).open(dev) {
        Ok(_) => Some(false),
        Err(e) if e.raw_os_error() == Some(EBUSY) => Some(true),
        Err(_) => None,
    }
}

/// Why a device is in use, if it is, as setup says it (after "it is").
fn busy(name: &str, u: &Usage) -> Option<String> {
    if let Some(at) = u.mounts.get(name) {
        return Some(format!("mounted at {}: unmount it first", at.join(", ")));
    }
    if u.swaps.iter().any(|s| s == name) {
        return Some("swap space in use: swapoff turns it off".into());
    }
    if let Some(h) = names_in(block(name).join("holders")).first() {
        return Some(format!("in use by LVM, RAID or encryption ({h})"));
    }
    if held(&Path::new("/dev").join(name)) == Some(true) {
        return Some("in use (by ZFS, a drive's service, or another program)".into());
    }
    None
}

/// What a file system lsblk names is, in words.
fn fs_words(u: &Udev) -> String {
    let what = match u.fstype.as_str() {
        "swap" => "swap space".to_string(),
        "zfs_member" => "part of a ZFS pool".to_string(),
        "linux_raid_member" => "part of a RAID set".to_string(),
        "LVM2_member" => "part of an LVM volume group".to_string(),
        "crypto_LUKS" => "an encrypted (LUKS) volume".to_string(),
        "bcache" => "part of a bcache".to_string(),
        fs => format!("a file system ({fs})"),
    };
    if u.label.is_empty() {
        what
    } else {
        format!("{what} labelled {:?}", u.label)
    }
}

/// Reads `len` bytes at `off`, if this process may.
fn read_at(f: &File, off: u64, len: usize) -> Option<Vec<u8>> {
    let mut b = vec![0u8; len];
    f.read_exact_at(&mut b, off).ok().map(|_| b)
}

/// A device's first and last MiB, if this process may read it.
fn ends(dev: &Path, size: u64, sector: u64) -> Option<(Vec<u8>, Vec<u8>)> {
    if size < 2 * MIB {
        return None;
    }
    let f = File::open(dev).ok()?;
    let first = read_at(&f, 0, MIB as usize)?;
    let last = read_at(&f, (size - MIB) / sector * sector, MIB as usize)?;
    Some((first, last))
}

/// Whether a device is one setup never offers: memory, compressed swap,
/// network and cachedisk's own drives (NBD), device mapper, RAID, optical
/// drives, ZFS volumes and the like.
fn never(name: &str) -> bool {
    const SKIP: [&str; 11] = ["ram", "zram", "nbd", "dm-", "md", "sr", "fd", "mtdblock", "zd", "rbd", "drbd"];
    SKIP.iter().any(|p| name.starts_with(p))
        || (name.starts_with("mmcblk") && (name.contains("boot") || name.contains("rpmb")))
}

/// The disks setup could put a drive on.
pub(super) fn disks() -> Result<Vec<DiskView>, String> {
    let udev = lsblk();
    let u = usage();
    let names = names_in("/sys/class/block");
    if names.is_empty() {
        return Err("cannot list the disks: /sys/class/block is empty".into());
    }
    Ok(names.iter().filter_map(|n| disk_view(n, &udev, &u)).collect())
}

fn disk_view(name: &str, udev: &HashMap<String, Udev>, u: &Usage) -> Option<DiskView> {
    let dir = block(name);
    if dir.join("partition").exists() || never(name) {
        return None;
    }
    let size = sysfs(dir.join("size"))?.parse::<u64>().ok()? * 512;
    if size == 0 {
        return None;
    }
    let read_only = sysfs(dir.join("ro")).as_deref() == Some("1");
    let mut warnings = Vec::new();
    if name.starts_with("loop") {
        // Only a loop device that has a file, and may be written.
        let file = sysfs(dir.join("loop/backing_file"))?;
        if read_only {
            return None;
        }
        warnings.push(format!("a loop device: what it holds is in the file {file}"));
    }
    let sector: u32 = sysfs(dir.join("queue/logical_block_size")).and_then(|s| s.parse().ok()).unwrap_or(512);
    let facts = disk_facts(name);
    if facts.removable {
        warnings.push("a removable disk: the drive is away while it is unplugged".into());
    }
    let ident = [sysfs(dir.join("device/wwid")), sysfs(dir.join("wwid")), sysfs(dir.join("device/serial"))]
        .into_iter()
        .flatten()
        .chain([facts.model.clone()])
        .collect::<Vec<_>>()
        .join(" ");
    let mut located: Vec<Located> = names_in(&dir)
        .iter()
        .filter(|c| dir.join(c).join("partition").exists())
        .filter_map(|c| partition(c).ok())
        .collect();
    located.sort_by_key(|p| p.number);
    let dev = Path::new("/dev").join(name);
    let mine = udev.get(name).cloned().unwrap_or_default();
    let known = sysfs(dir.join("dev")).is_some_and(|d| udev_knows(&d));

    // The table: read here if this process may (root), else as udev saw it.
    let (table, holds, entries) = match ends(&dev, size, sector as u64) {
        Some((first, last)) => {
            let f = File::open(&dev).ok()?;
            match gpt::read(sector as u64, size, &mut |off, buf| f.read_exact_at(buf, off)) {
                Ok(g) => (Table::Gpt, None, Some(g.entries)),
                Err(_) if !located.is_empty() => (other_table(&mine.pttype), None, None),
                Err(_) => match contents_of(&first, &last, sector as usize) {
                    Contents::Blank => (Table::None, None, None),
                    Contents::Other(what) => (Table::None, Some(what), None),
                    Contents::Cachedisk(h) => (Table::None, Some(format!("the cachedisk volume {:?}", h.label)), None),
                },
            }
        }
        None => match mine.pttype.as_str() {
            "gpt" => (Table::Gpt, None, None),
            "" if !located.is_empty() || !known => (Table::Unknown, None, None),
            "" if !mine.fstype.is_empty() => (Table::None, Some(fs_words(&mine)), None),
            "" => (Table::None, None, None),
            t => (other_table(t), None, None),
        },
    };
    let parts = located
        .iter()
        .map(|l| {
            let pname = l.dev.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let pu = udev.get(&pname).cloned().unwrap_or_default();
            let entry = entries.as_ref().and_then(|es| es.iter().find(|e| e.index + 1 == l.number));
            let (type_guid, id, label) = match (entry, &table) {
                (Some(e), _) => (Some(e.type_guid), Some(e.id), e.name.clone()),
                (None, Table::Gpt) => (Guid::parse(&pu.parttype), Guid::parse(&pu.partuuid), pu.partlabel.clone()),
                _ => (None, None, String::new()),
            };
            let mounted = u.mounts.get(&pname).map(|m| format!(", mounted at {}", m.join(", "))).unwrap_or_default();
            let contents = if !pu.fstype.is_empty() {
                Ok(Contents::Other(format!("{}{mounted}", fs_words(&pu))))
            } else {
                match ends(&l.dev, l.size, sector as u64) {
                    Some((first, last)) => Ok(contents_of(&first, &last, sector as usize)),
                    None => Err("only an administrator can read it".to_string()),
                }
            };
            PartView {
                number: l.number,
                shown: l.dev.display().to_string(),
                start: l.start,
                size: l.size,
                type_guid,
                id,
                name: label,
                contents,
                busy: busy(&pname, u),
            }
        })
        .collect::<Vec<_>>();
    // The whole disk: mounted itself, swap, held by LVM or RAID, or held
    // through a partition the checks above did not name.
    let whole_busy = busy(name, u);
    Some(DiskView {
        key: name.to_string(),
        shown: dev.display().to_string(),
        about: facts.describe(),
        size,
        sector,
        ident,
        table,
        holds,
        parts,
        refused: read_only.then(|| "it is read-only".to_string()),
        system: u.system.iter().any(|s| s == name),
        busy: whole_busy,
        warnings,
    })
}

/// A partition table that is not a GPT, in words.
fn other_table(pttype: &str) -> Table {
    match pttype {
        "dos" | "" => Table::Other("an MBR partition table".into()),
        t => Table::Other(format!("a partition table of the kind {t}")),
    }
}

/// What a pick's command line names: `/dev/sdb`, or `/dev/sdb2`.
pub(super) fn shown(p: &PickId) -> String {
    match p {
        PickId::Whole { key, .. } | PickId::Free { key, .. } => format!("/dev/{key}"),
        PickId::Part { key, number, .. } | PickId::Keep { key, number, .. } => {
            format!("/dev/{}", part_name(key, *number))
        }
    }
}

/// Where on which disks the file system holding `path` lies: disk name,
/// start and length in bytes (a whole disk from 0, to the end).
pub(super) fn under(path: &Path) -> Vec<(String, u64, u64)> {
    let mut real = path.to_path_buf();
    while !real.exists() {
        match real.parent() {
            Some(p) => real = p.to_path_buf(),
            None => return Vec::new(),
        }
    }
    let real = std::fs::canonicalize(&real).unwrap_or(real);
    let Some((_, _, source)) = crate::localdisks::mounts()
        .into_iter()
        .filter(|(at, _, _)| real.starts_with(at))
        .max_by_key(|(at, _, _)| at.len())
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(name) = kname(&source) {
        ranges_under(&name, &mut out);
    }
    out
}

fn ranges_under(name: &str, out: &mut Vec<(String, u64, u64)>) {
    if let Ok(p) = partition(name) {
        out.push((p.disk, p.start, p.size));
        return;
    }
    let slaves = names_in(block(name).join("slaves"));
    if slaves.is_empty() {
        out.push((name.to_string(), 0, u64::MAX));
    }
    for s in slaves {
        ranges_under(&s, out);
    }
}

// -------------------------------------------------------------- making --

/// A program where root's tools are.
fn tool(name: &str) -> Option<PathBuf> {
    ["/usr/sbin", "/sbin", "/usr/bin", "/bin"].iter().map(|d| Path::new(d).join(name)).find(|p| p.is_file())
}

/// Runs a program, with `input` on its standard input, and returns what it
/// printed.
fn run(program: &Path, args: &[&str], input: &str) -> Result<String, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", program.display()))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input.as_bytes()).map_err(|e| format!("cannot run {}: {e}", program.display()))?;
    }
    let out = child.wait_with_output().map_err(|e| format!("cannot run {}: {e}", program.display()))?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if out.status.success() {
        Ok(text)
    } else {
        Err(format!("{} {} failed: {}", program.display(), args.join(" "), text.trim()))
    }
}

/// sfdisk, and what this one takes: `--lock` keeps udev off the disk while
/// its table changes, and `--no-tell-kernel` leaves telling the kernel to
/// partx, one partition at a time (sfdisk would have the kernel read the
/// whole table again, which fails while another partition of the disk is
/// in use, and where the kernel may not read it, drops the partitions).
struct Sfdisk {
    program: PathBuf,
    lock: bool,
    no_tell: bool,
}

impl Sfdisk {
    fn find() -> Result<Sfdisk, String> {
        let program = tool("sfdisk").ok_or("sfdisk is not installed (the util-linux or fdisk package has it)")?;
        let help = Command::new(&program).arg("--help").output();
        let help = help.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        Ok(Sfdisk { lock: help.contains("--lock"), no_tell: help.contains("--no-tell-kernel"), program })
    }

    /// Runs sfdisk on a disk whose other partitions may be in use, telling
    /// the kernel nothing ([`tell_kernel`] does).
    fn quietly(&self, args: &[&str], input: &str) -> Result<String, String> {
        let mut all: Vec<&str> = Vec::new();
        if self.lock {
            all.push("--lock");
        }
        all.push("--no-reread");
        if self.no_tell {
            all.push("--no-tell-kernel");
        }
        all.extend_from_slice(args);
        run(&self.program, &all, input)
    }
}

/// Tells the kernel of one partition that was added or deleted, unless it
/// knows already (an sfdisk without `--no-tell-kernel` told it).
fn tell_kernel(disk: &str, number: u32, added: bool) -> Result<(), String> {
    let shown = block(&part_name(disk, number)).join("partition").exists();
    if shown == added {
        return Ok(());
    }
    let p = tool("partx").ok_or("partx is not installed (the util-linux package has it)")?;
    let n = number.to_string();
    let dev = format!("/dev/{disk}");
    run(&p, &[if added { "--add" } else { "--delete" }, "--nr", &n, &dev], "").map(|_| ())
}

/// Lets udev catch up, so that /dev/disk/by-partuuid names the new
/// partition (a missing udevadm or a timeout is no error: the partition is
/// found without it).
fn settle(change: Option<&str>) {
    let Some(udevadm) = tool("udevadm") else { return };
    if let Some(dev) = change {
        let _ = run(&udevadm, &["trigger", "--action=change", dev], "");
    }
    let _ = run(&udevadm, &["settle", "--timeout=10"], "");
}

/// Refuses to change a device that something holds.
fn not_held(dev: &str) -> Result<(), String> {
    match std::fs::OpenOptions::new().read(true).custom_flags(O_EXCL).open(dev) {
        Ok(_) => Ok(()),
        Err(e) if e.raw_os_error() == Some(EBUSY) => {
            Err(format!("{dev} is in use (mounted, swap, LVM, RAID, ZFS or another program): it was left as it is"))
        }
        Err(e) => Err(format!("cannot open {dev}: {e}")),
    }
}

/// Makes cachedisk's partition, as `m` says. Each change goes into `undo`
/// as it is made: the partition is deleted again if setup fails later.
pub(super) fn make(m: &Making, undo: &mut Vec<UndoStep>) -> Result<(), String> {
    let sfdisk = Sfdisk::find()?;
    let disk = format!("/dev/{}", m.disk.key);
    let s = m.disk.sector as u64;
    let id = m.id;
    let line = format!(
        "start={}, size={}, type={PARTITION_TYPE}, uuid={id}, name=\"{}\"\n",
        m.start / s,
        m.len / s,
        m.name.replace('"', "")
    );
    match m.kind {
        MakeKind::Whole => {
            // Nothing on the disk is in use: the kernel reads the new table
            // when sfdisk is done, and where it may not (in a container,
            // say), partx tells it partition by partition.
            not_held(&disk)?;
            let mut args: Vec<&str> = if sfdisk.lock { vec!["--lock"] } else { Vec::new() };
            args.extend(["--wipe", "always", "--wipe-partitions", "always", disk.as_str()]);
            run(&sfdisk.program, &args, &format!("label: gpt\n{line}"))?;
            undo.push(Box::new(move || delete(id)));
            let partx = tool("partx").ok_or("partx is not installed (the util-linux package has it)")?;
            run(&partx, &["--update", &disk], "")?;
            settle(None);
        }
        MakeKind::Free => {
            // The disk may have partitions in use: the kernel cannot read
            // its table again, so it is told of the new partition alone.
            let t = read_table(&m.disk.key)?;
            let (first, last) = (m.start / s, (m.start + m.len) / s - 1);
            if first < t.first_usable || last > t.last_usable {
                return Err(format!("the free space is not where the partition table of {disk} lets partitions go"));
            }
            if let Some(e) = t.entries.iter().find(|e| e.first <= last && first <= e.last) {
                return Err(format!("partition {} of {disk} is where the free space was", e.index + 1));
            }
            sfdisk.quietly(&["--append", &disk], &line)?;
            undo.push(Box::new(move || delete(id)));
            let n = read_table(&m.disk.key)?
                .entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.index + 1)
                .ok_or_else(|| format!("sfdisk made no partition {id} on {disk}"))?;
            tell_kernel(&m.disk.key, n, true)?;
            settle(None);
        }
        MakeKind::Replace { number } => {
            let part = format!("/dev/{}", part_name(&m.disk.key, number));
            not_held(&part)?;
            let n = number.to_string();
            let name = m.name.replace('"', "");
            // Its GUID first: from then on, undoing finds it by that GUID
            // (and deletes it once its type is cachedisk's). The kernel
            // keeps the partition: its place does not change.
            for (option, value) in
                [("--part-uuid", id.to_string()), ("--part-type", PARTITION_TYPE.to_string()), ("--part-label", name)]
            {
                sfdisk.quietly(&[option, &disk, &n, &value], "")?;
                if option == "--part-uuid" {
                    undo.push(Box::new(move || delete(id)));
                }
            }
            settle(Some(&part));
        }
    }
    shows(&m.disk.key, id)
}

/// Waits for the kernel to show the new partition: a disk whose partitions
/// the kernel does not scan (a loop device without `losetup -P`) never
/// does.
fn shows(disk: &str, id: Guid) -> Result<(), String> {
    let t = std::time::Instant::now();
    loop {
        match locate(id) {
            Ok(_) => return Ok(()),
            Err(_) if t.elapsed() < std::time::Duration::from_secs(10) => {
                std::thread::sleep(std::time::Duration::from_millis(200))
            }
            Err(_) => {
                let scan = if disk.starts_with("loop") { " (a loop device shows them with losetup -P)" } else { "" };
                return Err(format!("the kernel does not show the new partition on /dev/{disk}{scan}"));
            }
        }
    }
}

/// Deletes the partition setup made (undoing a setup that failed). It is
/// found by its GUID, and left alone unless it is of cachedisk's type.
fn delete(id: Guid) {
    let result = locate(id).and_then(|p| check(&p, id).map(|_| p)).and_then(|p| {
        let disk = format!("/dev/{}", p.disk);
        Sfdisk::find()?.quietly(&["--delete", &disk, &p.number.to_string()], "")?;
        tell_kernel(&p.disk, p.number, false)?;
        settle(None);
        Ok(p)
    });
    match result {
        Ok(p) => println!("Deleted the new partition {}.", p.dev.display()),
        Err(e) => println!("Could not delete the new partition {id}: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_lsblk_shows() {
        let text = "KNAME=\"sda\" PTTYPE=\"gpt\" PTUUID=\"5c1e0f3a-1b2c-4d5e-8f90-a1b2c3d4e5f6\" PARTTYPE=\"\" \
                    PARTUUID=\"\" PARTLABEL=\"\" FSTYPE=\"\" LABEL=\"\"\n\
                    KNAME=\"sda1\" PTTYPE=\"gpt\" PTUUID=\"5c1e0f3a-1b2c-4d5e-8f90-a1b2c3d4e5f6\" \
                    PARTTYPE=\"1cbecc3d-430e-450e-b7cc-65076847dd58\" PARTUUID=\"0b6a3f4c-9d2e-4c11-8f0a-2b3c4d5e6f70\" \
                    PARTLABEL=\"cachedisk media\" FSTYPE=\"\" LABEL=\"\"\n\
                    KNAME=\"sdb1\" PTTYPE=\"dos\" PTUUID=\"\" PARTTYPE=\"0x83\" PARTUUID=\"\" PARTLABEL=\"\" \
                    FSTYPE=\"ext4\" LABEL=\"my \\x22data\\x22\\x5cx\"\n";
        let m = parse_lsblk(text);
        assert_eq!(m.len(), 3);
        assert_eq!(m["sda"].pttype, "gpt");
        let p = &m["sda1"];
        assert_eq!(Guid::parse(&p.parttype), Some(PARTITION_TYPE));
        assert_eq!(p.partlabel, "cachedisk media");
        assert_eq!(m["sdb1"].label, "my \"data\"\\x");
        assert_eq!(fs_words(&m["sdb1"]), "a file system (ext4) labelled \"my \\\"data\\\"\\\\x\"");
        assert_eq!(fs_words(&Udev { fstype: "zfs_member".into(), ..Udev::default() }), "part of a ZFS pool");
        assert_eq!(unhex("a\\x2"), "a\\x2");
    }

    #[test]
    fn names_of_partitions_and_picks() {
        assert_eq!(part_name("sdb", 2), "sdb2");
        assert_eq!(part_name("nvme0n1", 2), "nvme0n1p2");
        assert_eq!(part_name("loop0", 1), "loop0p1");
        let id = PARTITION_TYPE;
        assert_eq!(shown(&PickId::Keep { key: "nvme1n1".into(), number: 3, id }), "/dev/nvme1n1p3");
        assert_eq!(shown(&PickId::Whole { key: "sdc".into(), fp: "00000000".into() }), "/dev/sdc");
        for n in ["ram0", "zram0", "nbd3", "dm-1", "md127", "sr0", "zd16", "mmcblk0boot0"] {
            assert!(never(n), "{n}");
        }
        for n in ["sda", "nvme0n1", "vdb", "xvdf", "mmcblk0", "loop0"] {
            assert!(!never(n), "{n}");
        }
    }

    #[test]
    fn lists_without_failing() {
        // Whatever this computer has: no disk listed may be a partition.
        if let Ok(list) = disks() {
            for d in &list {
                assert!(!block(&d.key).join("partition").exists(), "{}", d.key);
                assert!(d.size > 0);
            }
        }
    }
}
