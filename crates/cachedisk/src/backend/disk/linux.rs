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
use cachedisk_engine::{unix, IoMode, Storage};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MIB: u64 = 1 << 20;

/// A partition the kernel shows.
struct Located {
    /// The kernel's name for it, `sdb2`, and for its disk, `sdb`.
    name: String,
    disk: String,
    /// Linux counts from 1.
    number: u32,
    /// On the disk, in bytes, as is `size`.
    start: u64,
    size: u64,
}

fn sysfs(path: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn block(name: &str) -> PathBuf {
    Path::new("/sys/class/block").join(name)
}

fn is_partition(name: &str) -> bool {
    block(name).join("partition").exists()
}

fn dev(name: &str) -> PathBuf {
    Path::new("/dev").join(name)
}

fn file_name(path: &Path) -> Option<String> {
    Some(path.file_name()?.to_string_lossy().into_owned())
}

/// Sorted; none if the folder cannot be read.
fn names_in(dir: impl AsRef<Path>) -> Vec<String> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let mut names: Vec<String> = entries.map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

fn partition(name: &str) -> Result<Located, String> {
    let dir = block(name);
    let number = sysfs(dir.join("partition"))
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| format!("/dev/{name} is not a partition"))?;
    // In 512-byte units, whatever the disk's sector size.
    let bytes = |f: &str| Some(sysfs(dir.join(f))?.parse::<u64>().ok()? * 512);
    let (start, size) = bytes("start").zip(bytes("size")).ok_or_else(|| format!("/dev/{name}: no size in sysfs"))?;
    let disk = std::fs::canonicalize(&dir)
        .ok()
        .and_then(|p| file_name(p.parent()?))
        .ok_or_else(|| format!("/dev/{name}: cannot tell its disk"))?;
    Ok(Located { name: name.into(), disk, number, start, size })
}

/// As the kernel names it: `sdb2`, `nvme0n1p2`.
fn part_name(disk: &str, number: u32) -> String {
    let p = if disk.ends_with(|c: char| c.is_ascii_digit()) { "p" } else { "" };
    format!("{disk}{p}{number}")
}

/// Finds the partition by udev's name for it, or else in every partitioned disk's table.
fn locate(id: Guid) -> Result<Located, String> {
    let link = Path::new("/dev/disk/by-partuuid").join(id.to_string().to_ascii_lowercase());
    if let Ok(dev) = std::fs::canonicalize(link) {
        return partition(&file_name(&dev).unwrap_or_default());
    }
    let mut tables = HashMap::new();
    for name in names_in("/sys/class/block") {
        let Ok(p) = partition(&name) else { continue };
        let table = tables.entry(p.disk.clone()).or_insert_with(|| read_table(&p.disk).ok());
        let entry = table.as_ref().and_then(|(_, t)| t.entries.iter().find(|e| e.id == id));
        if entry.is_some_and(|e| e.index + 1 == p.number) {
            return Ok(p);
        }
    }
    Err(format!("no partition has the GUID {id} (is its disk attached?)"))
}

/// The disk's sector size and GPT.
fn read_table(disk: &str) -> Result<(u64, gpt::Gpt), String> {
    let path = dev(disk);
    let at = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let f = File::open(&path).map_err(|e| format!("cannot read {}", at(&e)))?;
    let (size, sector) = unix::block_device_size(&f).map_err(|e| at(&e))?;
    let table = gpt::read(sector.into(), size, &mut |off, buf| f.read_exact_at(buf, off)).map_err(|e| at(&e))?;
    Ok((sector.into(), table))
}

/// Refuses the partition unless the disk's own table lists it where the kernel shows it, with this GUID
/// and cachedisk's type.
fn check(p: &Located, id: Guid) -> Result<(), String> {
    let Located { name, disk, number, .. } = p;
    let (sector, table) = read_table(disk)?;
    let e =
        table.entries.iter().find(|e| e.index + 1 == *number).ok_or_else(|| {
            format!("the partition table of /dev/{disk} has no partition {number}: refusing /dev/{name}")
        })?;
    if e.id != id {
        return Err(format!("partition {number} of /dev/{disk} has the GUID {}, not {id}: refusing it", e.id));
    }
    if e.type_guid != PARTITION_TYPE {
        return Err(format!(
            "the partition {id} (/dev/{name}) is not of cachedisk's type: its type is {}. A drive's partition \
             always is, so it holds something else: refusing it",
            e.type_guid
        ));
    }
    if e.range(sector) != (p.start, p.size) {
        return Err(format!(
            "the partition table of /dev/{disk} places partition {number} elsewhere than the kernel does: refusing \
             it (has the table changed? partx -u /dev/{disk} tells the kernel)"
        ));
    }
    Ok(())
}

struct DiskFacts {
    model: String,
    /// "" if not known.
    bus: &'static str,
    rotational: Option<bool>,
    discard: bool,
    removable: bool,
}

fn disk_facts(disk: &str) -> DiskFacts {
    let dir = block(disk);
    let path = std::fs::canonicalize(&dir).unwrap_or_default().to_string_lossy().into_owned();
    let buses = [("/usb", "USB"), ("/nvme", "NVMe"), ("/ata", "SATA"), ("/virtio", "virtual")];
    let bus = buses.iter().find(|(part, _)| path.contains(part)).map_or("", |b| b.1);
    let flag = |f: &str| sysfs(dir.join(f)).map(|v| v == "1");
    DiskFacts {
        model: sysfs(dir.join("device/model")).unwrap_or_default(),
        bus,
        rotational: flag("queue/rotational"),
        discard: sysfs(dir.join("queue/discard_max_bytes")).is_some_and(|v| v.parse::<u64>().is_ok_and(|n| n > 0)),
        removable: flag("removable") == Some(true) || bus == "USB",
    }
}

impl DiskFacts {
    /// "WDC WD40EFRX, SATA hard disk".
    fn describe(&self) -> String {
        let kind = match self.rotational {
            Some(true) => "hard disk",
            Some(false) => "SSD",
            None => "disk",
        };
        let model = if self.model.is_empty() { String::new() } else { format!("{}, ", self.model) };
        let space = if self.bus.is_empty() { "" } else { " " };
        format!("{model}{}{space}{kind}", self.bus)
    }
}

pub(super) fn open(id: Guid, io: IoMode) -> Result<Opened, String> {
    open_with(id, io, None)
}

/// `held`: what this process may still hold on the partition. If it does, the new handle is on that open
/// file.
pub(super) fn open_with(id: Guid, _io: IoMode, held: Option<&Held>) -> Result<Opened, String> {
    let p = locate(id)?;
    check(&p, id)?;
    let facts = disk_facts(&p.disk);
    let trim = facts.discard && facts.rotational != Some(true);
    let node = dev(&p.name);
    let shown = node.display();
    let again = held.and_then(|h| Some((h.again(&node)?, h.direct)));
    let same = if again.is_some() { ", on the open file this process held" } else { "" };
    let (storage, direct) = match again {
        Some(a) => a,
        None => {
            let part = unix::open_partition(&node, trim).map_err(|e| format!("cannot open {shown}: {e}"))?;
            (part.storage, part.direct)
        }
    };
    if storage.size() != p.size {
        let size = storage.size();
        return Err(format!("{shown} opens as {size} bytes, and the kernel shows {}: refusing it", p.size));
    }
    let desc = format!(
        "{shown}, partition {} of /dev/{} ({}), {}, {}-byte sectors{}{same}",
        p.number,
        p.disk,
        facts.describe(),
        fmt_size(p.size),
        storage.sector_size(),
        if direct { "" } else { ", through the page cache" }
    );
    let storage = Arc::new(storage);
    let held = Held::new(&storage, &node, direct, None);
    Ok(Opened { storage, desc, rotational: facts.rotational, held })
}

// Listing.

/// What udev found on a block device, as lsblk shows it.
#[derive(Default)]
struct Udev {
    pttype: String,
    parttype: String,
    partuuid: String,
    partlabel: String,
    fstype: String,
    label: String,
}

/// By device name, from the `KEY="value"` pairs `lsblk -P` prints, one device to a line.
fn parse_lsblk(text: &str) -> HashMap<String, Udev> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let (mut kname, mut u) = (String::new(), Udev::default());
        // A quote in a value is escaped as \x22.
        let mut pieces = line.split('"');
        while let (Some(key), Some(value)) = (pieces.next(), pieces.next()) {
            let field = match key.trim() {
                "KNAME=" => &mut kname,
                "PTTYPE=" => &mut u.pttype,
                "PARTTYPE=" => &mut u.parttype,
                "PARTUUID=" => &mut u.partuuid,
                "PARTLABEL=" => &mut u.partlabel,
                "FSTYPE=" => &mut u.fstype,
                "LABEL=" => &mut u.label,
                _ => continue,
            };
            *field = unhex(value);
        }
        if !kname.is_empty() {
            out.insert(kname, u);
        }
    }
    out
}

/// Undoes the `\xHH` escapes lsblk writes.
fn unhex(s: &str) -> String {
    let mut pieces = s.split("\\x");
    let mut out = pieces.next().unwrap_or_default().as_bytes().to_vec();
    for p in pieces {
        match p.get(..2).and_then(|h| u8::from_str_radix(h, 16).ok()) {
            Some(byte) => {
                out.push(byte);
                out.extend(&p.as_bytes()[2..]);
            }
            None => {
                out.extend(b"\\x");
                out.extend(p.as_bytes());
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn lsblk() -> HashMap<String, Udev> {
    let Some(program) = tool("lsblk") else { return HashMap::new() };
    let columns = "KNAME,PTTYPE,PTUUID,PARTTYPE,PARTUUID,PARTLABEL,FSTYPE,LABEL";
    match Command::new(program).args(["-P", "-b", "-o", columns]).stderr(Stdio::null()).output() {
        Ok(o) if o.status.success() => parse_lsblk(&String::from_utf8_lossy(&o.stdout)),
        _ => HashMap::new(),
    }
}

struct Usage {
    /// Mount points, by device name (`sdb1`).
    mounts: HashMap<String, Vec<String>>,
    swaps: Vec<String>,
    /// The disks this computer runs from.
    system: Vec<String>,
}

/// The kernel's name for a device path: `dm-0` for `/dev/mapper/root`.
fn kname(path: &str) -> Option<String> {
    if !path.starts_with("/dev/") {
        return None;
    }
    file_name(&std::fs::canonicalize(path).ok()?)
}

/// Where a device lies on which disks, through device mapper and RAID: disk name, start and length in
/// bytes (a whole disk from 0, to the end).
fn ranges_under(name: &str) -> Vec<(String, u64, u64)> {
    if let Ok(p) = partition(name) {
        return vec![(p.disk, p.start, p.size)];
    }
    let slaves = names_in(block(name).join("slaves"));
    if slaves.is_empty() {
        return vec![(name.into(), 0, u64::MAX)];
    }
    slaves.iter().flat_map(|s| ranges_under(s)).collect()
}

fn usage() -> Usage {
    let mut mounts: HashMap<String, Vec<String>> = HashMap::new();
    let mut system = Vec::new();
    for (at, _, source) in crate::localdisks::mounts() {
        let Some(name) = kname(&source) else { continue };
        if ["/", "/boot", "/boot/efi", "/efi", "/usr", "/var"].contains(&at.as_str()) {
            system.extend(ranges_under(&name).into_iter().map(|r| r.0));
        }
        let list = mounts.entry(name).or_default();
        if !list.contains(&at) {
            list.push(at);
        }
    }
    let swaps = std::fs::read_to_string("/proc/swaps").unwrap_or_default();
    let swaps = swaps.lines().skip(1).filter_map(|l| kname(l.split_whitespace().next()?)).collect();
    Usage { mounts, swaps, system }
}

/// Whether nothing holds the device: no mount, swap, device mapper, RAID or ZFS, and no program that
/// opened it exclusively. A whole disk is held while any of its partitions is. Asking takes admin rights.
fn is_free(dev: &Path) -> io::Result<bool> {
    const O_EXCL: i32 = 0o200;
    const EBUSY: i32 = 16;
    match std::fs::OpenOptions::new().read(true).custom_flags(O_EXCL).open(dev) {
        Ok(_) => Ok(true),
        Err(e) if e.raw_os_error() == Some(EBUSY) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Why a device is in use, if it is, to follow "it is".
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
    let held = matches!(is_free(&dev(name)), Ok(false));
    held.then(|| "in use (by ZFS, a drive's service, or another program)".into())
}

fn fs_words(u: &Udev) -> String {
    let what = match u.fstype.as_str() {
        "swap" => "swap space",
        "zfs_member" => "part of a ZFS pool",
        "linux_raid_member" => "part of a RAID set",
        "LVM2_member" => "part of an LVM volume group",
        "crypto_LUKS" => "an encrypted (LUKS) volume",
        "bcache" => "part of a bcache",
        fs => &format!("a file system ({fs})"),
    };
    if u.label.is_empty() {
        return what.into();
    }
    format!("{what} labelled {:?}", u.label)
}

/// A device and its first and last MiB, if this process may read it.
fn read_ends(dev: &Path, size: u64, sector: u64) -> Option<(File, Vec<u8>, Vec<u8>)> {
    let last = size.checked_sub(MIB).filter(|&last| last >= MIB)? / sector * sector;
    let f = File::open(dev).ok()?;
    let read = |off| {
        let mut b = vec![0; MIB as usize];
        f.read_exact_at(&mut b, off).ok().map(|_| b)
    };
    let (first, last) = (read(0)?, read(last)?);
    Some((f, first, last))
}

/// Whether setup never offers the device: memory, NBD (cachedisk's own drives among them), device mapper,
/// RAID, optical drives, ZFS volumes and the like.
fn never(name: &str) -> bool {
    const SKIP: [&str; 11] = ["ram", "zram", "nbd", "dm-", "md", "sr", "fd", "mtdblock", "zd", "rbd", "drbd"];
    SKIP.iter().any(|p| name.starts_with(p))
        || (name.starts_with("mmcblk") && (name.contains("boot") || name.contains("rpmb")))
}

/// The disks setup could put a drive on.
pub(super) fn disks() -> Result<Vec<DiskView>, String> {
    let (udev, u) = (lsblk(), usage());
    let names = names_in("/sys/class/block");
    if names.is_empty() {
        return Err("cannot list the disks: /sys/class/block is empty".into());
    }
    Ok(names.iter().filter_map(|n| disk_view(n, &udev, &u)).collect())
}

fn disk_view(name: &str, udev: &HashMap<String, Udev>, u: &Usage) -> Option<DiskView> {
    if is_partition(name) || never(name) {
        return None;
    }
    let dir = block(name);
    let attr = |f: &str| sysfs(dir.join(f));
    let size = attr("size")?.parse::<u64>().ok()? * 512;
    if size == 0 {
        return None;
    }
    let read_only = attr("ro").as_deref() == Some("1");
    let mut warnings = Vec::new();
    if name.starts_with("loop") {
        let file = attr("loop/backing_file").filter(|_| !read_only)?;
        warnings.push(format!("a loop device: what it holds is in the file {file}"));
    }
    let sector: u32 = attr("queue/logical_block_size").and_then(|s| s.parse().ok()).unwrap_or(512);
    let facts = disk_facts(name);
    if facts.removable {
        warnings.push("a removable disk: the drive is away while it is unplugged".into());
    }
    let ids = ["device/wwid", "wwid", "device/serial"].into_iter().filter_map(attr);
    let ident = ids.chain([facts.model.clone()]).collect::<Vec<_>>().join(" ");
    let children = names_in(&dir).into_iter().filter(|c| dir.join(c).join("partition").exists());
    let mut located: Vec<Located> = children.filter_map(|c| partition(&c).ok()).collect();
    located.sort_by_key(|p| p.number);

    let none = Udev::default();
    let mine = udev.get(name).unwrap_or(&none);
    // Whether udev has looked at the disk: if so, what lsblk does not show is not there.
    let known = attr("dev").is_some_and(|d| Path::new("/run/udev/data").join(format!("b{d}")).exists());
    let mut entries = Vec::new();
    let (table, holds) = match read_ends(&dev(name), size, sector.into()) {
        Some((f, first, last)) => match gpt::read(sector.into(), size, &mut |off, buf| f.read_exact_at(buf, off)) {
            Ok(g) => {
                entries = g.entries;
                (Table::Gpt, None)
            }
            Err(_) if !located.is_empty() => (other_table(&mine.pttype), None),
            Err(_) => match contents_of(&first, &last, sector as usize) {
                Contents::Blank => (Table::None, None),
                Contents::Other(what) => (Table::None, Some(what)),
                Contents::Cachedisk(h) => (Table::None, Some(format!("the cachedisk volume {:?}", h.label))),
            },
        },
        None => match mine.pttype.as_str() {
            "gpt" => (Table::Gpt, None),
            "" if !located.is_empty() || !known => (Table::Unknown, None),
            "" => (Table::None, (!mine.fstype.is_empty()).then(|| fs_words(mine))),
            t => (other_table(t), None),
        },
    };
    let part = |l: &Located| {
        let pu = udev.get(&l.name).unwrap_or(&none);
        let (type_guid, id, label) = match entries.iter().find(|e| e.index + 1 == l.number) {
            Some(e) => (Some(e.type_guid), Some(e.id), e.name.clone()),
            None if table == Table::Gpt => (Guid::parse(&pu.parttype), Guid::parse(&pu.partuuid), pu.partlabel.clone()),
            None => (None, None, String::new()),
        };
        let node = dev(&l.name);
        let contents = if !pu.fstype.is_empty() {
            let mounted = u.mounts.get(&l.name).map(|m| format!(", mounted at {}", m.join(", "))).unwrap_or_default();
            Ok(Contents::Other(format!("{}{mounted}", fs_words(pu))))
        } else {
            read_ends(&node, l.size, sector.into())
                .map(|(_, first, last)| contents_of(&first, &last, sector as usize))
                .ok_or_else(|| "only an administrator can read it".into())
        };
        PartView {
            number: l.number,
            shown: node.display().to_string(),
            start: l.start,
            size: l.size,
            type_guid,
            id,
            name: label,
            contents,
            busy: busy(&l.name, u),
        }
    };
    let parts = located.iter().map(part).collect();
    Some(DiskView {
        key: name.into(),
        shown: format!("/dev/{name}"),
        about: facts.describe(),
        size,
        sector,
        ident,
        table,
        holds,
        parts,
        refused: read_only.then(|| "it is read-only".into()),
        system: u.system.iter().any(|s| s == name),
        busy: busy(name, u),
        warnings,
    })
}

/// A partition table that is not a GPT, by udev's name for its kind.
fn other_table(pttype: &str) -> Table {
    Table::Other(match pttype {
        "dos" | "" => "an MBR partition table".into(),
        t => format!("a partition table of the kind {t}"),
    })
}

/// What setup's command line calls a pick: `/dev/sdb`, or `/dev/sdb2`.
pub(super) fn shown(p: &PickId) -> String {
    match p {
        PickId::Whole { key, .. } | PickId::Free { key, .. } => format!("/dev/{key}"),
        PickId::Part { key, number, .. } | PickId::Keep { key, number, .. } => {
            format!("/dev/{}", part_name(key, *number))
        }
    }
}

/// [`ranges_under`] the file system that holds `path`, or will once it is made.
pub(super) fn under(path: &Path) -> Vec<(String, u64, u64)> {
    let Some(there) = path.ancestors().find(|p| p.exists()) else { return Vec::new() };
    let real = std::fs::canonicalize(there).unwrap_or_else(|_| there.into());
    let mounts = crate::localdisks::mounts().into_iter().filter(|(at, _, _)| real.starts_with(at));
    let source = mounts.max_by_key(|(at, _, _)| at.len()).and_then(|(_, _, source)| kname(&source));
    source.map(|name| ranges_under(&name)).unwrap_or_default()
}

// Making.

/// A program where root's tools are.
fn tool(name: &str) -> Option<PathBuf> {
    ["/usr/sbin", "/sbin", "/usr/bin", "/bin"].iter().map(|d| Path::new(d).join(name)).find(|p| p.is_file())
}

fn needed(name: &str, packages: &str) -> Result<PathBuf, String> {
    tool(name).ok_or_else(|| format!("{name} is not installed (the {packages} package has it)"))
}

fn run(program: &Path, args: &[&str], input: &str) -> Result<(), String> {
    let output = || {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child.stdin.take().map_or(Ok(()), |mut stdin| stdin.write_all(input.as_bytes()))?;
        child.wait_with_output()
    };
    let out = output().map_err(|e: io::Error| format!("cannot run {}: {e}", program.display()))?;
    if out.status.success() {
        return Ok(());
    }
    let text = [out.stdout, out.stderr].map(|b| String::from_utf8_lossy(&b).into_owned()).concat();
    Err(format!("{} {} failed: {}", program.display(), args.join(" "), text.trim()))
}

fn partx(args: &[&str]) -> Result<(), String> {
    run(&needed("partx", "util-linux")?, args, "")
}

struct Sfdisk {
    program: PathBuf,
    /// `--lock` if this one has it: it keeps udev off the disk while its table changes.
    lock: Option<&'static str>,
    no_tell: Option<&'static str>,
}

impl Sfdisk {
    fn find() -> Result<Sfdisk, String> {
        let program = needed("sfdisk", "util-linux or fdisk")?;
        let help = Command::new(&program).arg("--help").output().map(|o| o.stdout).unwrap_or_default();
        let help = String::from_utf8_lossy(&help);
        let option = |o: &'static str| help.contains(o).then_some(o);
        Ok(Sfdisk { lock: option("--lock"), no_tell: option("--no-tell-kernel"), program })
    }

    fn run(&self, options: &[&str], args: &[&str], input: &str) -> Result<(), String> {
        let all: Vec<&str> = self.lock.into_iter().chain(options.iter().chain(args).copied()).collect();
        run(&self.program, &all, input)
    }

    /// Changes a disk whose other partitions may be in use, and leaves telling the kernel to
    /// [`tell_kernel`]: sfdisk would have it read the whole table again, which fails while a partition is in
    /// use, and drops the partitions where the kernel may not read the table.
    fn quietly(&self, args: &[&str], input: &str) -> Result<(), String> {
        let options: Vec<&str> = ["--no-reread"].into_iter().chain(self.no_tell).collect();
        self.run(&options, args, input)
    }
}

/// Tells the kernel of a partition that was added or deleted, unless an sfdisk without `--no-tell-kernel`
/// did.
fn tell_kernel(disk: &str, number: u32, added: bool) -> Result<(), String> {
    if is_partition(&part_name(disk, number)) == added {
        return Ok(());
    }
    let change = if added { "--add" } else { "--delete" };
    partx(&[change, "--nr", &number.to_string(), &format!("/dev/{disk}")])
}

/// Lets udev name the new partition, after an event for `changed`. No failure counts: the partition is
/// found without that name.
fn settle(changed: Option<&str>) {
    let Some(udevadm) = tool("udevadm") else { return };
    if let Some(dev) = changed {
        let _ = run(&udevadm, &["trigger", "--action=change", dev], "");
    }
    let _ = run(&udevadm, &["settle", "--timeout=10"], "");
}

fn not_held(dev: &str) -> Result<(), String> {
    match is_free(Path::new(dev)) {
        Ok(true) => Ok(()),
        Ok(false) => {
            Err(format!("{dev} is in use (mounted, swap, LVM, RAID, ZFS or another program): it was left as it is"))
        }
        Err(e) => Err(format!("cannot open {dev}: {e}")),
    }
}

/// Makes cachedisk's partition. The step that deletes it again goes into `undo` as soon as it is there.
pub(super) fn make(m: &Making, undo: &mut Vec<UndoStep>) -> Result<(), String> {
    let sfdisk = Sfdisk::find()?;
    let key = &m.disk.key;
    let disk = &*format!("/dev/{key}");
    let (s, id) = (u64::from(m.disk.sector), m.id);
    let name = m.name.replace('"', "");
    let (first, sectors) = (m.start / s, m.len / s);
    let line = format!("start={first}, size={sectors}, type={PARTITION_TYPE}, uuid={id}, name=\"{name}\"\n");
    let undoing: UndoStep = Box::new(move || delete(id));
    match m.kind {
        MakeKind::Whole => {
            not_held(disk)?;
            let wipe = ["--wipe", "always", "--wipe-partitions", "always"];
            sfdisk.run(&wipe, &[disk], &format!("label: gpt\n{line}"))?;
            undo.push(undoing);
            // For where the kernel may not read the new table itself (in a container, say).
            partx(&["--update", disk])?;
            settle(None);
        }
        MakeKind::Free => {
            let (_, t) = read_table(key)?;
            let last = (m.start + m.len) / s - 1;
            if first < t.first_usable || last > t.last_usable {
                return Err(format!("the free space is not where the partition table of {disk} lets partitions go"));
            }
            if let Some(e) = t.entries.iter().find(|e| e.first <= last && first <= e.last) {
                return Err(format!("partition {} of {disk} is where the free space was", e.index + 1));
            }
            sfdisk.quietly(&["--append", disk], &line)?;
            undo.push(undoing);
            let (_, t) = read_table(key)?;
            let e = t.entries.iter().find(|e| e.id == id);
            let e = e.ok_or_else(|| format!("sfdisk made no partition {id} on {disk}"))?;
            tell_kernel(key, e.index + 1, true)?;
            settle(None);
        }
        MakeKind::Replace { number } => {
            let part = format!("/dev/{}", part_name(key, number));
            not_held(&part)?;
            let set = |option, value: &str| sfdisk.quietly(&[option, disk, &number.to_string(), value], "");
            // The GUID first, by which undoing finds the partition once its type is cachedisk's too. The
            // kernel keeps the partition: its place does not change.
            set("--part-uuid", &id.to_string())?;
            undo.push(undoing);
            set("--part-type", &PARTITION_TYPE.to_string())?;
            set("--part-label", &name)?;
            settle(Some(&part));
        }
    }
    let until = Instant::now() + Duration::from_secs(10);
    while locate(id).is_err() {
        if Instant::now() >= until {
            let scan = if key.starts_with("loop") { " (a loop device shows them with losetup -P)" } else { "" };
            return Err(format!("the kernel does not show the new partition on {disk}{scan}"));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// Undoes [`make`]. A partition that is not of cachedisk's type is left alone.
fn delete(id: Guid) {
    let deleted = || {
        let p = locate(id)?;
        check(&p, id)?;
        Sfdisk::find()?.quietly(&["--delete", &format!("/dev/{}", p.disk), &p.number.to_string()], "")?;
        tell_kernel(&p.disk, p.number, false)?;
        settle(None);
        Ok::<_, String>(p.name)
    };
    match deleted() {
        Ok(name) => println!("Deleted the new partition /dev/{name}."),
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
