//! `cachedisk local-disks`: the file systems on this computer's own disks
//! where a cache could go, with their free space and whether each is on an
//! SSD, for people and (with `--json`) for the cachedisk app. Needs no
//! administrator rights, and sends no disk anything (Windows answers from
//! what it read when the disk arrived), so a NAS that is away holds
//! nothing up. Network disks, cachedisk's own drives and read-only file
//! systems are left out.

use crate::admin::fmt_size;
use crate::json::{obj, Json};

/// A file system where a cache could go.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalDisk {
    /// Where it is mounted: `C:\`, `/`, `/Volumes/Fast`.
    pub root: String,
    pub label: String,
    pub file_system: String,
    pub size: u64,
    pub free: u64,
    /// `PhysicalDrive0`, `/dev/nvme0n1p2`, `/dev/disk3s5`.
    pub device: String,
    /// Empty if unknown, as is `bus`.
    pub model: String,
    pub bus: String,
    pub ssd: Option<bool>,
}

impl LocalDisk {
    /// Why no cache should go here.
    pub fn unsuitable(&self) -> Option<String> {
        if self.ssd == Some(false) {
            return Some("a hard disk: too slow for a cache".into());
        }
        let fat = ["fat", "fat32", "vfat", "msdos"].iter().any(|f| self.file_system.eq_ignore_ascii_case(f));
        fat.then(|| format!("{} holds files of at most 4 GiB", self.file_system))
    }

    fn json(&self) -> Json {
        obj()
            .add("root", self.root.as_str())
            .add("label", self.label.as_str())
            .add("file_system", self.file_system.as_str())
            .add("size_bytes", self.size)
            .add("free_bytes", self.free)
            .add("device", self.device.as_str())
            .add("model", self.model.as_str())
            .add("bus", self.bus.as_str())
            .add("kind", self.ssd.map_or("unknown", |ssd| if ssd { "ssd" } else { "hdd" }))
            .add("unsuitable", self.unsuitable())
    }

    fn describe(&self) -> String {
        let mut s = self.root.clone();
        if !self.label.is_empty() {
            s += &format!(" \"{}\"", self.label);
        }
        s += &format!(", {}, {} free of {}, on", self.file_system, fmt_size(self.free), fmt_size(self.size));
        let kind = self.ssd.map_or("disk", |ssd| if ssd { "SSD" } else { "hard disk" });
        for word in [self.bus.as_str(), kind, &self.model].into_iter().filter(|w| !w.is_empty()) {
            s += &format!(" {word}");
        }
        if !self.device.is_empty() {
            s += &format!(" ({})", self.device);
        }
        if let Some(why) = self.unsuitable() {
            s += &format!(": {why}");
        }
        s
    }
}

pub fn local_disks(args: &[String]) -> Result<(), String> {
    let as_json = crate::drives::json_flag(args)?;
    let list = list();
    if as_json {
        print!("{}", obj().add("disks", list.iter().map(LocalDisk::json).collect::<Vec<_>>()).pretty());
        return Ok(());
    }
    if list.is_empty() {
        println!("No file systems on this computer's own disks were found.");
    }
    for d in &list {
        println!("{}", d.describe());
    }
    Ok(())
}

/// The name of a Windows STORAGE_BUS_TYPE.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn bus_name(bus: u32) -> &'static str {
    match bus {
        1 => "SCSI",
        3 => "ATA",
        7 => "USB",
        8 => "RAID",
        9 => "iSCSI",
        10 => "SAS",
        11 => "SATA",
        12 => "SD",
        13 => "MMC",
        14 | 15 => "virtual",
        16 => "Storage Spaces",
        17 => "NVMe",
        _ => "",
    }
}

/// The fixed drives, except iSCSI disks: those are NAS volumes and cachedisk's own drives.
#[cfg(windows)]
pub fn list() -> Vec<LocalDisk> {
    use cachedisk_engine::win;
    let disk = |root: String| {
        let st = win::drive_storage(&root).ok()?;
        if st.bus_type == win::BUS_TYPE_ISCSI || win::is_loopback_vendor(&st.vendor) {
            return None;
        }
        let space = win::volume_space(&root).ok()?;
        Some(LocalDisk {
            root,
            label: space.label,
            file_system: space.file_system,
            size: space.size,
            free: space.free,
            device: st.disks.iter().map(|n| format!("PhysicalDrive{n}")).collect::<Vec<_>>().join(", "),
            model: format!("{} {}", st.vendor, st.product).trim().to_string(),
            bus: bus_name(st.bus_type).to_string(),
            ssd: st.seek_penalty.map(|p| !p),
        })
    };
    win::fixed_drive_roots().into_iter().filter_map(disk).collect()
}

/// A line of /proc/self/mountinfo.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
struct MountInfo {
    /// `major:minor`.
    dev: String,
    /// The folder of the file system that is mounted: `/` except for bind mounts.
    root: String,
    at: String,
    read_only: bool,
    fs_type: String,
    source: String,
}

/// Lines such as `36 35 98:0 / /mnt rw,noatime master:1 - ext4 /dev/sda1 rw`, with any number of fields
/// before the dash.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_mountinfo(text: &str) -> Vec<MountInfo> {
    let mount = |line: &str| {
        let (mount, fs) = line.split_once(" - ")?;
        let mut mount = mount.split(' ').skip(2);
        let mut fs = fs.split(' ');
        Some(MountInfo {
            dev: mount.next()?.to_string(),
            root: unescape(mount.next()?),
            at: unescape(mount.next()?),
            read_only: mount.next()?.split(',').any(|o| o == "ro"),
            fs_type: fs.next()?.to_string(),
            source: unescape(fs.next()?),
        })
    };
    text.lines().filter_map(mount).collect()
}

#[cfg(target_os = "linux")]
fn mount_info() -> Option<Vec<MountInfo>> {
    std::fs::read_to_string("/proc/self/mountinfo").ok().map(|text| parse_mountinfo(&text))
}

/// Each mount point, with its file system's type and its source.
#[cfg(target_os = "linux")]
pub(crate) fn mounts() -> Vec<(String, String, String)> {
    mount_info().unwrap_or_default().into_iter().map(|m| (m.at, m.fs_type, m.source)).collect()
}

/// Undoes mountinfo's `\ooo` for space, tab, newline and backslash.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn unescape(s: &str) -> String {
    let mut rest = s.as_bytes();
    let mut out = Vec::with_capacity(rest.len());
    while let Some((&first, tail)) = rest.split_first() {
        if let [b'\\', a @ b'0'..=b'7', b @ b'0'..=b'7', c @ b'0'..=b'7', tail @ ..] = rest {
            out.push((a - b'0') << 6 | (b - b'0') << 3 | (c - b'0'));
            rest = tail;
        } else {
            out.push(first);
            rest = tail;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The file systems that Linux keeps on a disk of its own and that can hold a cache.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const LINUX_DISK_FS: [&str; 9] = ["ext4", "ext3", "ext2", "xfs", "btrfs", "f2fs", "bcachefs", "jfs", "nilfs2"];

/// The writable file systems on local disks, each device once, at its shortest mount point. Major 7 is loop
/// devices, 43 is NBD: cachedisk's own drives.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linux_candidates(all: Vec<MountInfo>) -> Vec<MountInfo> {
    let mut out: Vec<MountInfo> = Vec::new();
    for m in all {
        let fits = !m.read_only
            && m.root == "/"
            && m.source.starts_with("/dev/")
            && LINUX_DISK_FS.contains(&m.fs_type.as_str())
            && !matches!(m.dev.split(':').next(), Some("7" | "43"))
            && !m.at.starts_with("/boot")
            && !m.at.starts_with("/snap/");
        if !fits {
            continue;
        }
        match out.iter_mut().find(|o| o.dev == m.dev) {
            Some(o) if m.at.len() < o.at.len() => *o = m,
            Some(_) => {}
            None => out.push(m),
        }
    }
    out
}

#[cfg(target_os = "linux")]
pub fn list() -> Vec<LocalDisk> {
    let disk = |m: MountInfo| {
        let (size, free) = statvfs(&m.at)?;
        let sys = std::fs::canonicalize(format!("/sys/dev/block/{}", m.dev)).ok();
        // For a partition, its disk's folder, one up, has these.
        let read = |name: &str| {
            let mut dirs = sys.as_ref()?.ancestors().take(2);
            let text = dirs.find_map(|d| std::fs::read_to_string(d.join(name)).ok())?;
            Some(text.trim().to_string())
        };
        let path = sys.as_ref().map(|p| p.to_string_lossy()).unwrap_or_default();
        let buses = [("/nvme", "NVMe"), ("/usb", "USB"), ("/ata", "SATA"), ("/virtio", "virtual")];
        Some(LocalDisk {
            root: m.at,
            label: String::new(),
            file_system: m.fs_type,
            size,
            free,
            device: m.source,
            model: read("device/model").or_else(|| read("dm/name")).unwrap_or_default(),
            bus: buses.iter().find(|(part, _)| path.contains(part)).map_or("", |b| b.1).into(),
            ssd: read("queue/rotational").map(|r| r == "0"),
        })
    };
    linux_candidates(mount_info().unwrap_or_default()).into_iter().filter_map(disk).collect()
}

/// The size of the file system mounted at `path`, and what is free for anyone, in bytes.
#[cfg(target_os = "linux")]
fn statvfs(path: &str) -> Option<(u64, u64)> {
    use std::ffi::{c_char, CString};
    extern "C" {
        fn statvfs(path: *const c_char, buf: *mut u64) -> i32;
    }
    if cfg!(not(target_pointer_width = "64")) {
        return None;
    }
    let path = CString::new(path).ok()?;
    // struct statvfs on 64-bit glibc and musl, 112 bytes: f_bsize, f_frsize, f_blocks, f_bfree, f_bavail, ...
    let mut b = [0u64; 32];
    // SAFETY: the path ends in a NUL, and the buffer is larger than the struct.
    if unsafe { statvfs(path.as_ptr(), b.as_mut_ptr()) } != 0 {
        return None;
    }
    Some((b[2].saturating_mul(b[1]), b[4].saturating_mul(b[1])))
}

/// This Mac's data volume, as `/` (a cache under /Library goes there), and the volumes under /Volumes.
#[cfg(target_os = "macos")]
pub fn list() -> Vec<LocalDisk> {
    let local = crate::nfs::mounts().into_iter();
    let disks = local.filter_map(|m| {
        if !m.local || m.read_only || !matches!(m.fs_type.as_str(), "apfs" | "hfs" | "exfat" | "msdos") {
            return None;
        }
        let (root, label) = match m.on.strip_prefix("/Volumes/") {
            Some(label) => (m.on.clone(), label.to_string()),
            None if m.on == "/System/Volumes/Data" => ("/".into(), String::new()),
            None => return None,
        };
        Some(LocalDisk {
            root,
            label,
            file_system: m.fs_type,
            size: m.size,
            free: m.free,
            device: m.from,
            ..LocalDisk::default()
        })
    });
    disks.collect()
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn list() -> Vec<LocalDisk> {
    Vec::new()
}

/// The size, free space and type of the file system mounted at `path`.
#[cfg(target_os = "linux")]
pub fn fs_space(path: &str) -> Option<(u64, u64, String)> {
    let (size, free) = statvfs(path)?;
    let fs = mount_info()?.into_iter().rev().find(|m| m.at == path).map(|m| m.fs_type);
    Some((size, free, fs.unwrap_or_default()))
}

#[cfg(target_os = "macos")]
pub fn fs_space(path: &str) -> Option<(u64, u64, String)> {
    crate::nfs::mounts().into_iter().rev().find(|m| m.on == path).map(|m| (m.size, m.free, m.fs_type))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn fs_space(_path: &str) -> Option<(u64, u64, String)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mountinfo_lines() {
        let text = "\
22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
23 22 259:1 / /boot/efi rw,relatime shared:2 - vfat /dev/nvme0n1p1 rw
24 22 8:17 / /mnt/old\\040disk rw,noatime shared:3 - xfs /dev/sdb1 rw
25 22 8:17 /sub /srv/bind rw shared:3 - xfs /dev/sdb1 rw
26 22 8:33 / /media/ro ro,relatime - ext4 /dev/sdc1 ro
27 22 43:0 / /mnt/nas rw - ext4 /dev/nbd0 rw
28 22 7:0 / /snap/core/1 ro - squashfs /dev/loop0 ro
29 22 0:25 / /tmp rw - tmpfs tmpfs rw
30 22 259:2 / /var/lib/docker rw - ext4 /dev/nvme0n1p2 rw
";
        let all = parse_mountinfo(text);
        assert_eq!(all.len(), 9);
        assert_eq!(all[2].at, "/mnt/old disk");
        assert!(all[4].read_only);
        let c = linux_candidates(all);
        let at: Vec<&str> = c.iter().map(|m| m.at.as_str()).collect();
        assert_eq!(at, ["/", "/mnt/old disk"]);
    }

    #[test]
    fn suitability() {
        let mut d = LocalDisk { file_system: "NTFS".into(), ssd: Some(true), ..LocalDisk::default() };
        assert_eq!(d.unsuitable(), None);
        d.ssd = None;
        assert_eq!(d.unsuitable(), None);
        d.ssd = Some(false);
        assert!(d.unsuitable().unwrap().contains("too slow"));
        d.ssd = Some(true);
        d.file_system = "FAT32".into();
        assert!(d.unsuitable().unwrap().contains("4 GiB"));
    }

    #[test]
    fn describes_a_disk() {
        let d = LocalDisk {
            root: r"C:\".into(),
            label: "Windows".into(),
            file_system: "NTFS".into(),
            size: 2 << 40,
            free: 612 << 30,
            device: "PhysicalDrive0".into(),
            model: "Samsung SSD 990 PRO 2TB".into(),
            bus: "NVMe".into(),
            ssd: Some(true),
        };
        assert_eq!(
            d.describe(),
            r#"C:\ "Windows", NTFS, 612.0 GiB free of 2.0 TiB, on NVMe SSD Samsung SSD 990 PRO 2TB (PhysicalDrive0)"#
        );
        assert!(d.json().pretty().contains("\"kind\": \"ssd\""));
    }

    #[test]
    fn lists_without_failing() {
        // On every CI runner there is at least the system's own disk, but a
        // container's may be an overlay: only Windows is sure to list one.
        let list = list();
        if cfg!(windows) {
            assert!(list.iter().any(|d| d.size > 0), "{list:?}");
        }
    }
}
