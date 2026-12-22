//! The disk backend on Windows. Each disk's drive layout lists its
//! partitions with their unique GUIDs, types and ranges, and can be read
//! without administrator rights. Windows makes no volume for a partition of
//! a type it does not know, so the partition has no device of its own: the
//! physical disk is opened, and every request is kept inside the
//! partition's range. A named lock keeps other cachedisk processes off it.
//!
//! Setup lists the disks from their layouts and Windows' volumes (with an
//! administrator's rights it also reads what partitions without a volume
//! hold), and makes partitions with Windows' Storage cmdlets; the
//! partition's unique GUID and name are then set in the layout.

use super::gpt::Guid;
use super::setup::{DiskView, MakeKind, Making, PartView, PickId, Table};
use super::{Confined, Opened, PARTITION_TYPE};
use crate::admin::fmt_size;
use crate::backend::{contents_of, Contents, UndoStep};
use cachedisk_engine::{win, IoMode, Storage};
use std::path::Path;
use std::sync::Arc;

const MIB: u64 = 1 << 20;

/// A partition found in a disk's layout.
pub(super) struct Located {
    pub disk: u32,
    pub part: win::LayoutPartition,
    pub identity: win::DiskIdentity,
}

/// Whether a disk can hold a drive's partition: not one of cachedisk's own
/// drives, and not an iSCSI disk (the iscsi backend's). Neither is asked
/// anything more, so a NAS that is away holds nothing up.
pub(super) fn local_disk(identity: &win::DiskIdentity) -> bool {
    identity.bus_type != win::BUS_TYPE_ISCSI && !win::is_loopback_vendor(&identity.vendor)
}

/// "WDC WD40EFRX, SATA hard disk".
pub(super) fn describe(identity: &win::DiskIdentity, rotational: Option<bool>) -> String {
    let kind = match rotational {
        Some(true) => "hard disk",
        Some(false) => "SSD",
        None => "disk",
    };
    let bus = crate::localdisks::bus_name(identity.bus_type);
    let on = [bus, kind].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" ");
    let model = format!("{} {}", identity.vendor, identity.product).trim().to_string();
    if model.is_empty() {
        on
    } else {
        format!("{model}, {on}")
    }
}

fn locate(id: Guid) -> Result<Located, String> {
    let want = id.to_gpt();
    for disk in 0..128 {
        let Ok(identity) = win::disk_identity(disk) else { continue };
        if !local_disk(&identity) {
            continue;
        }
        let Ok(layout) = win::drive_layout(disk) else { continue };
        if layout.style != win::PARTITION_STYLE_GPT {
            continue;
        }
        if let Some(part) = layout.partitions.into_iter().find(|p| p.gpt_id == want) {
            return Ok(Located { disk, part, identity });
        }
    }
    Err(format!("no partition has the GUID {id} (is its disk attached?)"))
}

pub(super) fn open(id: Guid, io: IoMode) -> Result<Opened, String> {
    let l = locate(id)?;
    let what = format!("partition {} of disk {}", l.part.number, l.disk);
    let typ = Guid::from_gpt(l.part.gpt_type);
    if typ != PARTITION_TYPE {
        return Err(format!(
            "the partition {id} ({what}) is not of cachedisk's type: its type is {typ}. A drive's partition always \
             is, so it holds something else: refusing it"
        ));
    }
    // Windows makes no volume for cachedisk's type. One that lies in the
    // partition all the same is someone else's data.
    let (start, len) = (l.part.offset, l.part.length);
    let volumes = win::volume_extents().map_err(|e| format!("cannot list Windows' volumes: {e}"))?;
    if let Some(v) =
        volumes.iter().find(|v| v.extents.iter().any(|&(d, o, n)| d == l.disk && o < start + len && start < o + n))
    {
        return Err(format!("Windows has the volume {} in the partition {id} ({what}): refusing it", v.device));
    }
    let rotational = win::disk_seek_penalty(l.disk);
    let whole = win::open_disk(l.disk, io).map_err(|e| format!("cannot open disk {}: {e}", l.disk))?;
    let sector = whole.sector_size();
    // Trims go to an SSD, and not to a hard disk.
    let part = Confined::new(whole, start, len, rotational != Some(true)).map_err(|e| format!("{what}: {e}"))?;
    let desc = format!("{what} ({}), {}, {sector}-byte sectors", describe(&l.identity, rotational), fmt_size(len));
    Ok(Opened { storage: Arc::new(part), desc, rotational })
}

// ------------------------------------------------------------- listing --

/// GPT types a dynamic disk's partitions have, and a storage pool's.
const LDM_METADATA: Guid =
    Guid([0x58, 0x08, 0xC8, 0xAA, 0x7E, 0x8F, 0x42, 0xE0, 0x85, 0xD2, 0xE1, 0xE9, 0x04, 0x34, 0xCF, 0xB3]);
const LDM_DATA: Guid =
    Guid([0xAF, 0x9B, 0x60, 0xA0, 0x14, 0x31, 0x4F, 0x62, 0xBC, 0x68, 0x33, 0x11, 0x71, 0x4A, 0x69, 0xAD]);
const STORAGE_SPACES: Guid =
    Guid([0xE7, 0x5C, 0xAF, 0x8F, 0xF6, 0x80, 0x4C, 0xEE, 0xAF, 0xA3, 0xB0, 0x01, 0xE5, 0x6E, 0xFC, 0x2D]);
/// An MBR dynamic disk's partition type.
const MBR_LDM: u8 = 0x42;

/// What Windows' own partitions are, without a look inside.
fn known_type(t: Guid) -> Option<&'static str> {
    const KNOWN: [(&str, &str); 3] = [
        ("C12A7328-F81F-11D2-BA4B-00A0C93EC93B", "an EFI system partition"),
        ("E3C9E316-0B5C-4DB8-817D-F92DF00215AE", "Windows' reserved partition"),
        ("DE94BBA4-06D1-4D40-A16A-BFD50179D6AC", "Windows' recovery tools"),
    ];
    KNOWN.iter().find(|(g, _)| Guid::parse(g) == Some(t)).map(|(_, w)| *w)
}

/// The disks setup could put a drive on: the local ones, not cachedisk's
/// own drives and not iSCSI disks.
pub(super) fn disks() -> Result<Vec<DiskView>, String> {
    let volumes = win::volume_extents().map_err(|e| format!("cannot list Windows' volumes: {e}"))?;
    let system = system_disks();
    let mut out = Vec::new();
    for n in 0..128u32 {
        let Ok(identity) = win::disk_identity(n) else { continue };
        if !local_disk(&identity) {
            continue;
        }
        let (Ok(info), Ok(layout)) = (win::query_disk(n), win::drive_layout(n)) else { continue };
        out.push(view(n, &identity, &info, &layout, &volumes, system.contains(&n)));
    }
    Ok(out)
}

/// The disks of the volume Windows runs from.
fn system_disks() -> Vec<u32> {
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    win::drive_storage(&format!("{}\\", drive.trim_end_matches('\\'))).map(|s| s.disks).unwrap_or_default()
}

/// A volume, in words: "a file system (NTFS) labelled "Data", at E:\".
fn volume_words(device: &str) -> String {
    let space = win::volume_space(&format!("{device}\\")).ok();
    let mut s = match &space {
        Some(v) if !v.file_system.is_empty() => format!("a file system ({})", v.file_system),
        _ => "a volume".to_string(),
    };
    if let Some(v) = space.as_ref().filter(|v| !v.label.is_empty()) {
        s += &format!(" labelled {:?}", v.label);
    }
    let mounts = win::volume_mount_points(device).unwrap_or_default();
    if !mounts.is_empty() {
        s += &format!(", at {}", mounts.join(", "));
    }
    s
}

/// The first and last MiB of a range of disk `n`, if this process may
/// read the disk (an administrator's).
fn ends(n: u32, offset: u64, len: u64, sector: u32) -> Option<(Vec<u8>, Vec<u8>)> {
    use std::os::windows::fs::{FileExt, OpenOptionsExt};
    if len < 2 * MIB || sector == 0 {
        return None;
    }
    // FILE_SHARE_READ | FILE_SHARE_WRITE: a drive's service may have the
    // disk open.
    let f = std::fs::OpenOptions::new().read(true).share_mode(1 | 2).open(format!(r"\\.\PhysicalDrive{n}")).ok()?;
    let read = |at: u64| -> Option<Vec<u8>> {
        let mut b = vec![0u8; MIB as usize];
        let mut done = 0;
        while done < b.len() {
            match f.seek_read(&mut b[done..], at + done as u64) {
                Ok(0) | Err(_) => return None,
                Ok(k) => done += k,
            }
        }
        Some(b)
    };
    let s = sector as u64;
    Some((read(offset)?, read(offset + (len - MIB) / s * s)?))
}

fn view(
    n: u32,
    identity: &win::DiskIdentity,
    info: &win::DiskInfo,
    layout: &win::DriveLayout,
    volumes: &[win::VolumeExtents],
    system: bool,
) -> DiskView {
    let gpt = layout.style == win::PARTITION_STYLE_GPT;
    let table = match layout.style {
        win::PARTITION_STYLE_GPT => Table::Gpt,
        win::PARTITION_STYLE_MBR => Table::Other("an MBR partition table".into()),
        _ => Table::None,
    };
    // The volumes with a piece on this disk.
    let here: Vec<(&str, u64, u64)> = volumes
        .iter()
        .flat_map(|v| v.extents.iter().filter(|e| e.0 == n).map(move |e| (v.device.as_str(), e.1, e.2)))
        .collect();
    let parts: Vec<PartView> = layout.partitions.iter().map(|p| part_view(n, p, gpt, info.sector, &here)).collect();
    let holds = match (&table, here.first()) {
        (Table::None, Some((device, _, _))) => Some(volume_words(device)),
        (Table::None, None) => {
            ends(n, 0, info.size, info.sector).and_then(|(f, l)| match contents_of(&f, &l, info.sector as usize) {
                Contents::Blank => None,
                Contents::Other(what) => Some(what),
                Contents::Cachedisk(h) => Some(format!("the cachedisk volume {:?}", h.label)),
            })
        }
        _ => None,
    };
    let dynamic = layout.partitions.iter().any(|p| {
        if gpt {
            [LDM_METADATA, LDM_DATA].contains(&Guid::from_gpt(p.gpt_type))
        } else {
            p.mbr_type == MBR_LDM
        }
    });
    let pool = gpt && layout.partitions.iter().any(|p| Guid::from_gpt(p.gpt_type) == STORAGE_SPACES);
    let refused = if info.read_only {
        Some("it is read-only")
    } else if info.offline {
        Some("it is offline: bring it online in Disk Management first")
    } else if dynamic {
        Some("it is a dynamic disk, which setup does not change")
    } else if pool {
        Some("it is part of a storage pool")
    } else {
        None
    };
    let mut warnings = Vec::new();
    // USB, SD, MMC.
    if [7, 12, 13].contains(&identity.bus_type) {
        warnings.push("a removable disk: the drive is away while it is unplugged".to_string());
    }
    DiskView {
        key: n.to_string(),
        shown: format!("disk {n}"),
        about: describe(identity, win::disk_seek_penalty(n)),
        size: info.size,
        sector: info.sector,
        ident: format!("{} {} {}", identity.vendor, identity.product, identity.serial).trim().to_string(),
        table,
        holds,
        parts,
        refused: refused.map(String::from),
        system,
        // Windows dismounts a volume it is told to erase.
        busy: None,
        warnings,
    }
}

fn part_view(n: u32, p: &win::LayoutPartition, gpt: bool, sector: u32, here: &[(&str, u64, u64)]) -> PartView {
    let typ = gpt.then(|| Guid::from_gpt(p.gpt_type));
    let volume = here.iter().find(|(_, off, len)| *off >= p.offset && off + len <= p.offset + p.length);
    let contents = match volume {
        Some((device, _, _)) => Ok(Contents::Other(volume_words(device))),
        None => match ends(n, p.offset, p.length, sector) {
            Some((first, last)) => Ok(contents_of(&first, &last, sector as usize)),
            None => match typ.and_then(known_type) {
                Some(what) => Ok(Contents::Other(what.into())),
                None => Err("only an administrator can read it".to_string()),
            },
        },
    };
    PartView {
        number: p.number,
        shown: format!("disk {n}, partition {}", p.number),
        start: p.offset,
        size: p.length,
        type_guid: typ,
        id: gpt.then(|| Guid::from_gpt(p.gpt_id)),
        name: p.name.clone(),
        contents,
        busy: None,
    }
}

/// What a pick's command line names: `disk 2`, `disk 2, partition 3`.
pub(super) fn shown(p: &PickId) -> String {
    match p {
        PickId::Whole { key, .. } | PickId::Free { key, .. } => format!("disk {key}"),
        PickId::Part { key, number, .. } | PickId::Keep { key, number, .. } => {
            format!("disk {key}, partition {number}")
        }
    }
}

/// Where the volume holding `path` lies: disk number, start and length.
pub(super) fn under(path: &Path) -> Vec<(String, u64, u64)> {
    win::path_extents(path).map(|v| v.into_iter().map(|(d, o, l)| (d.to_string(), o, l)).collect()).unwrap_or_default()
}

// -------------------------------------------------------------- making --

/// A whole disk: erased if it has a partition table, then a GPT with the
/// partition after the one Windows reserves.
const WHOLE: &str = r#"
$ErrorActionPreference = 'Stop'
$n = [uint32]$env:CACHEDISK_DISK
if ((Get-Disk -Number $n).PartitionStyle -ne 'RAW') {
    Clear-Disk -Number $n -RemoveData -RemoveOEM -Confirm:$false
}
Initialize-Disk -Number $n -PartitionStyle GPT
$p = New-Partition -DiskNumber $n -UseMaximumSize -GptType $env:CACHEDISK_TYPE
"made $($p.PartitionNumber) $($p.Offset) $($p.Size)"
"#;

/// Free space.
const FREE: &str = r#"
$ErrorActionPreference = 'Stop'
$p = New-Partition -DiskNumber ([uint32]$env:CACHEDISK_DISK) -Offset ([uint64]$env:CACHEDISK_OFFSET) `
    -Size ([uint64]$env:CACHEDISK_SIZE) -GptType $env:CACHEDISK_TYPE
"made $($p.PartitionNumber) $($p.Offset) $($p.Size)"
"#;

/// A partition, replaced in its place (Windows dismounts its volume).
const REPLACE: &str = r#"
$ErrorActionPreference = 'Stop'
$n = [uint32]$env:CACHEDISK_DISK
$old = Get-Partition -DiskNumber $n -PartitionNumber ([uint32]$env:CACHEDISK_PART)
if ($old.Offset -ne [uint64]$env:CACHEDISK_OFFSET -or $old.Size -ne [uint64]$env:CACHEDISK_SIZE) {
    throw "partition $($old.PartitionNumber) of disk $n is not where it was listed"
}
Remove-Partition -DiskNumber $n -PartitionNumber $old.PartitionNumber -Confirm:$false
$p = New-Partition -DiskNumber $n -Offset $old.Offset -Size $old.Size -GptType $env:CACHEDISK_TYPE
"made $($p.PartitionNumber) $($p.Offset) $($p.Size)"
"#;

/// Makes cachedisk's partition, as `m` says, and gives it its unique GUID
/// and name. Each change goes into `undo` as it is made: the partition is
/// deleted again if setup fails later.
pub(super) fn make(m: &Making, undo: &mut Vec<UndoStep>) -> Result<(), String> {
    let disk: u32 = m.disk.key.parse().map_err(|_| format!("{} is not a disk number", m.disk.key))?;
    let (script, old) = match m.kind {
        MakeKind::Whole => (WHOLE, 0),
        MakeKind::Free => (FREE, 0),
        MakeKind::Replace { number } => (REPLACE, number),
    };
    let values = [
        ("CACHEDISK_DISK", disk.to_string()),
        ("CACHEDISK_TYPE", format!("{{{}}}", PARTITION_TYPE.to_string().to_ascii_lowercase())),
        ("CACHEDISK_OFFSET", m.start.to_string()),
        ("CACHEDISK_SIZE", m.len.to_string()),
        ("CACHEDISK_PART", old.to_string()),
    ];
    let env: Vec<(&str, &str)> = values.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let out = crate::setup::imp::powershell(script, &env)?;
    let made: Vec<u64> = out
        .lines()
        .rev()
        .find_map(|l| l.trim().strip_prefix("made "))
        .map(|l| l.split_whitespace().filter_map(|x| x.parse().ok()).collect())
        .unwrap_or_default();
    let [number, offset, size] = made[..] else {
        return Err(format!("Windows said nothing of a new partition: {}", out.trim()));
    };
    let number = number as u32;
    undo.push(Box::new(move || remove(disk, number, offset)));
    win::set_partition_id(disk, number, offset, PARTITION_TYPE.to_gpt(), m.id.to_gpt(), &m.name)
        .map_err(|e| format!("cannot give partition {number} of disk {disk} its GUID and name: {e}"))?;
    println!("Made partition {number} of disk {disk}: {} from {}.", fmt_size(size), fmt_size(offset));
    Ok(())
}

/// Deletes the partition setup made (undoing a setup that failed), if it
/// is still there, of cachedisk's type.
fn remove(disk: u32, number: u32, offset: u64) {
    let ours = win::drive_layout(disk).ok().is_some_and(|l| {
        l.partitions
            .iter()
            .any(|p| p.number == number && p.offset == offset && Guid::from_gpt(p.gpt_type) == PARTITION_TYPE)
    });
    if !ours {
        println!("Left partition {number} of disk {disk} as it is: it is not the one setup made.");
        return;
    }
    let values = [("CACHEDISK_DISK", disk.to_string()), ("CACHEDISK_PART", number.to_string())];
    let env: Vec<(&str, &str)> = values.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let script = "$ErrorActionPreference = 'Stop'; Remove-Partition -DiskNumber ([uint32]$env:CACHEDISK_DISK) \
                  -PartitionNumber ([uint32]$env:CACHEDISK_PART) -Confirm:$false";
    match crate::setup::imp::powershell(script, &env) {
        Ok(_) => println!("Deleted the new partition {number} of disk {disk}."),
        Err(e) => println!("Could not delete the new partition {number} of disk {disk}: {e}"),
    }
}
