//! Where files' data lies on the disk under them, so that prefetch can name
//! disk ranges instead of reading the files.
//!
//! On Windows, for NTFS volumes on one disk extent, the file system tells:
//! `FSCTL_GET_RETRIEVAL_POINTERS` gives each file's (and folder index's)
//! runs of clusters, which become byte ranges of the disk through the
//! volume's cluster size and where the volume starts on the disk. It needs
//! no special rights. Runs without clusters (sparse holes, the unused part
//! of compression units) are skipped; NTFS-compressed and encrypted files
//! map to the clusters NTFS reads them from. Files whose data the file
//! system keeps elsewhere (files Windows compressed with `compact /exe`,
//! deduplicated files, cloud files) map to nothing and are read through
//! the file system instead.
//!
//! On Linux, for ext4 and XFS straight on a disk or one of its partitions,
//! the kernel's FIEMAP call gives each file's (and ext4 folder's) extents
//! as byte offsets on that device, which become offsets on the disk through
//! where the partition starts. It needs no special rights either. Extents
//! not on the disk yet (delayed allocation: the data is in memory and goes
//! to the drive when the kernel writes it) and extents never written (they
//! read as zeros) are skipped. A file with an extent the disk's blocks
//! cannot name (data inside the inode, compressed) is read through the file
//! system instead, as is everything on other file systems (on btrfs, FIEMAP
//! gives btrfs's own addresses, not offsets on the disk), on device mapper
//! (LVM, LUKS) or RAID, and on other systems. Which drive a volume is on
//! comes from the backend name serve gives its NBD device.

use std::io;
use std::path::Path;

/// The disk a volume is on, as far as it can be told.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) enum Disk {
    /// The disk with this serial number (a drive's channel says its own).
    Serial(String),
    /// A disk that no cachedisk drive is: what the volume is on, for messages.
    Other(String),
    /// Cannot tell.
    Unknown,
}

/// What mapping a file found.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Mapped {
    /// Its data lies in the ranges appended: this many bytes of them.
    Ranges(u64),
    /// The file system keeps its data where ranges of the disk cannot name
    /// it: read the file through the file system instead.
    ReadThrough,
}

/// The volume a path is on, as far as mapping goes.
pub(crate) struct Volume {
    /// The disk the volume is on.
    pub disk: Disk,
    /// That disk's number (`\\.\PhysicalDriveN`).
    #[cfg(windows)]
    pub disk_number: Option<u32>,
    /// The whole disk (`/dev/nbd0`), when files on the volume can be mapped.
    #[cfg(target_os = "linux")]
    pub disk_device: Option<String>,
    /// Why files on it cannot be mapped, if they cannot.
    pub unmappable: Option<String>,
    /// What to call the volume in messages.
    pub name: String,
    /// The file system's device number: a folder with another one is a
    /// different file system mounted there.
    #[cfg(unix)]
    pub dev: u64,
    #[cfg(any(windows, target_os = "linux"))]
    start: u64,
    #[cfg(windows)]
    cluster: u64,
    /// The size of the device the file system is on (a partition, say).
    #[cfg(target_os = "linux")]
    size: u64,
}

impl Volume {
    /// Where the data of the file (`size` bytes) or folder (`size` 0) at
    /// `path` lies on the disk, as (byte offset, length) appended to `out`.
    /// A path that cannot be opened is an error.
    pub(crate) fn map(&self, path: &Path, size: u64, out: &mut Vec<(u64, u64)>) -> io::Result<Mapped> {
        if self.unmappable.is_some() {
            return Ok(if size > 0 { Mapped::ReadThrough } else { Mapped::Ranges(0) });
        }
        imp::map(self, path, size, out)
    }
}

/// The volume `path` is on.
pub(crate) fn volume_of(path: &Path) -> Result<Volume, String> {
    imp::volume_of(path)
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use super::{Disk, Mapped, Volume};
    use std::io;
    use std::path::Path;

    pub(super) fn volume_of(path: &Path) -> Result<Volume, String> {
        let m = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        #[cfg(unix)]
        let dev = std::os::unix::fs::MetadataExt::dev(&m);
        #[cfg(not(unix))]
        let dev = {
            let _ = m;
            0u64
        };
        Ok(Volume {
            disk: Disk::Unknown,
            unmappable: Some("finding files' blocks on the disk is not done on this system yet".into()),
            name: format!("device {dev}"),
            #[cfg(unix)]
            dev,
        })
    }

    pub(super) fn map(_v: &Volume, _path: &Path, _size: u64, _out: &mut Vec<(u64, u64)>) -> io::Result<Mapped> {
        Ok(Mapped::Ranges(0))
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::{Disk, Mapped, Volume};
    use crate::names::Names;
    use std::ffi::c_ulong;
    use std::fs;
    use std::io;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
    use std::os::unix::io::AsRawFd;
    use std::path::{Path, PathBuf};

    /// File systems whose FIEMAP extents are byte offsets on their device.
    const MAPPED: [&str; 2] = ["ext4", "xfs"];
    /// How deep device mapper and RAID devices may be stacked.
    const MAX_DEPTH: u32 = 8;

    /// `_IOWR('f', 11, struct fiemap)`.
    const FS_IOC_FIEMAP: c_ulong = 0xC020_660B;
    const EXTENT_LAST: u32 = 0x1;
    const EXTENT_UNKNOWN: u32 = 0x2;
    const EXTENT_DELALLOC: u32 = 0x4;
    const EXTENT_ENCODED: u32 = 0x8;
    const EXTENT_NOT_ALIGNED: u32 = 0x100;
    const EXTENT_DATA_INLINE: u32 = 0x200;
    const EXTENT_DATA_TAIL: u32 = 0x400;
    const EXTENT_UNWRITTEN: u32 = 0x800;
    /// struct fiemap without its extents, and one struct fiemap_extent.
    const HEADER: usize = 32;
    const EXTENT: usize = 56;
    /// Extents asked for in one call.
    const EXTENTS: usize = 256;
    /// The same on every Linux architecture cachedisk is built for.
    const O_NONBLOCK: i32 = 0o4000;
    const ENOTTY: i32 = 25;
    const EFBIG: i32 = 27;
    const EOPNOTSUPP: i32 = 95;

    extern "C" {
        fn ioctl(fd: i32, request: c_ulong, ...) -> i32;
    }

    pub(super) fn major(dev: u64) -> u32 {
        (((dev >> 32) & 0xffff_f000) | ((dev >> 8) & 0xfff)) as u32
    }

    pub(super) fn minor(dev: u64) -> u32 {
        (((dev >> 12) & 0xffff_ff00) | (dev & 0xff)) as u32
    }

    pub(super) fn volume_of(path: &Path) -> Result<Volume, String> {
        let m = fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mountinfo = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        let rdev = |dev: &str| fs::metadata(dev).ok().filter(|m| m.file_type().is_block_device()).map(|m| m.rdev());
        Ok(volume(path, m.dev(), &mountinfo, Path::new("/sys"), &rdev))
    }

    /// What `/proc/self/mountinfo` says of a file system.
    pub(super) struct Mount {
        pub fstype: String,
        pub source: String,
        pub options: String,
    }

    /// The file system of `path`, whose device number is `dev`, in
    /// mountinfo's text: the one with that number, or else (btrfs gives its
    /// files numbers other than the one mountinfo shows) the one mounted
    /// nearest above the path.
    pub(super) fn find_mount(mountinfo: &str, dev: (u32, u32), path: &Path) -> Option<Mount> {
        let want = format!("{}:{}", dev.0, dev.1);
        let mut best: Option<(usize, Mount)> = None;
        for l in mountinfo.lines() {
            // Mount id, parent id, major:minor, root, mount point, options,
            // optional fields, then "-", type, source, super options.
            let Some((left, right)) = l.split_once(" - ") else { continue };
            let left: Vec<&str> = left.split(' ').collect();
            let mut r = right.splitn(3, ' ');
            let (Some(num), Some(at), Some(fstype), Some(source)) = (left.get(2), left.get(4), r.next(), r.next())
            else {
                continue;
            };
            let m = Mount {
                fstype: crate::localdisks::unescape(fstype),
                source: crate::localdisks::unescape(source),
                options: r.next().unwrap_or("").to_string(),
            };
            if *num == want {
                return Some(m);
            }
            let at = PathBuf::from(crate::localdisks::unescape(at));
            let depth = at.components().count();
            // A later mount on the same place hides the earlier one.
            if path.starts_with(&at) && best.as_ref().map_or(true, |b| depth >= b.0) {
                best = Some((depth, m));
            }
        }
        best.map(|b| b.1)
    }

    /// A block device as sysfs shows it.
    #[derive(Clone, Debug)]
    pub(super) struct Block {
        /// Its name in /dev (`nbd0p1`).
        pub name: String,
        /// The whole disk's name (`nbd0`) and sysfs folder.
        pub disk: String,
        pub disk_dir: PathBuf,
        /// Where it starts on the whole disk, and its size, in bytes.
        pub start: u64,
        pub size: u64,
    }

    fn sectors(p: &Path) -> Option<u64> {
        fs::read_to_string(p).ok()?.trim().parse::<u64>().ok()?.checked_mul(512)
    }

    /// The block device whose sysfs folder is `dir`.
    fn block_at(dir: &Path) -> Option<Block> {
        let name = dir.file_name()?.to_str()?.to_string();
        let size = sectors(&dir.join("size"))?;
        if dir.join("partition").exists() {
            let disk_dir = dir.parent()?.to_path_buf();
            let disk = disk_dir.file_name()?.to_str()?.to_string();
            Some(Block { name, disk, disk_dir, start: sectors(&dir.join("start"))?, size })
        } else {
            Some(Block { disk: name.clone(), name, disk_dir: dir.to_path_buf(), start: 0, size })
        }
    }

    fn block(sys: &Path, dev: (u32, u32)) -> Option<Block> {
        block_at(&fs::canonicalize(sys.join(format!("dev/block/{}:{}", dev.0, dev.1))).ok()?)
    }

    /// The devices a block device is on: itself, or what device mapper or
    /// RAID builds it from.
    fn disks_under(b: &Block, depth: u32, out: &mut Vec<Block>) {
        let parts: Vec<PathBuf> = fs::read_dir(b.disk_dir.join("slaves"))
            .map(|d| d.flatten().filter_map(|e| fs::canonicalize(e.path()).ok()).collect())
            .unwrap_or_default();
        if parts.is_empty() || depth == 0 {
            out.push(b.clone());
            return;
        }
        for p in parts {
            if let Some(pb) = block_at(&p) {
                disks_under(&pb, depth - 1, out);
            }
        }
    }

    /// The serial number of a cachedisk drive's disk, from the backend name
    /// serve gives its NBD device (`cachedisk:NAME:VOLUME`, or `nasdisk:` for
    /// a drive with the names it had before the rename).
    pub(super) fn drive_serial(disk_dir: &Path) -> Option<String> {
        let b = fs::read_to_string(disk_dir.join("backend")).ok()?;
        let (names, volume) = Names::of_backend(&b)?;
        names.serial(volume)
    }

    /// The volume of `path`, whose device number is `dev`, from mountinfo's
    /// text and the sysfs tree at `sys`; `rdev` gives a device file's
    /// device number.
    pub(super) fn volume(
        path: &Path,
        dev: u64,
        mountinfo: &str,
        sys: &Path,
        rdev: &dyn Fn(&str) -> Option<u64>,
    ) -> Volume {
        let num = (major(dev), minor(dev));
        let mount = find_mount(mountinfo, num, path);
        let fstype = mount.as_ref().map_or_else(|| "an unknown file system".to_string(), |m| m.fstype.clone());
        let mut v = Volume {
            disk: Disk::Unknown,
            disk_device: None,
            unmappable: None,
            name: format!("device {}:{}", num.0, num.1),
            dev,
            start: 0,
            size: 0,
        };
        // The device under the file system: its own number, or (btrfs gives
        // its files numbers of its own) the device it was mounted from.
        let b = if num.0 != 0 {
            block(sys, num)
        } else {
            mount
                .as_ref()
                .filter(|m| m.source.starts_with("/dev/"))
                .and_then(|m| rdev(&m.source))
                .and_then(|r| block(sys, (major(r), minor(r))))
        };
        let Some(b) = b else {
            let from = mount.as_ref().map_or(String::new(), |m| format!(" ({})", m.source));
            v.unmappable = Some(format!("{} is on {fstype}{from}, not on a disk", path.display()));
            return v;
        };
        v.name = format!("/dev/{}", b.name);
        let mut disks = Vec::new();
        disks_under(&b, MAX_DEPTH, &mut disks);
        let mut serials: Vec<String> = disks.iter().filter_map(|d| drive_serial(&d.disk_dir)).collect();
        serials.sort();
        serials.dedup();
        match serials.as_slice() {
            [] => v.disk = Disk::Other(v.name.clone()),
            [s] => v.disk = Disk::Serial(s.clone()),
            _ => {
                v.unmappable = Some(format!("{} spans {} drives", v.name, serials.len()));
                return v;
            }
        }
        if disks.len() != 1 || disks[0].disk != b.disk {
            let on: Vec<String> = disks.iter().map(|d| format!("/dev/{}", d.name)).collect();
            v.unmappable = Some(format!("{} is built on {} (device mapper, LVM, LUKS or RAID)", v.name, on.join(", ")));
            return v;
        }
        if !MAPPED.contains(&fstype.as_str()) {
            v.unmappable = Some(format!("{} holds {fstype}, whose files' blocks prefetch cannot find", v.name));
            return v;
        }
        if fstype == "xfs" && mount.as_ref().is_some_and(|m| m.options.split(',').any(|o| o.starts_with("rtdev="))) {
            v.unmappable = Some(format!("{} is XFS with a realtime device", v.name));
            return v;
        }
        v.start = b.start;
        v.size = b.size;
        v.disk_device = Some(format!("/dev/{}", b.disk));
        v
    }

    /// What to do with an extent, by its flags.
    #[derive(Debug, PartialEq)]
    pub(super) enum Take {
        Map,
        /// Not on the disk yet, or never written.
        Skip,
        /// Stored where the disk's blocks cannot name it.
        ReadFile,
    }

    pub(super) fn take(flags: u32) -> Take {
        if flags & (EXTENT_ENCODED | EXTENT_NOT_ALIGNED | EXTENT_DATA_INLINE | EXTENT_DATA_TAIL) != 0 {
            Take::ReadFile
        } else if flags & (EXTENT_DELALLOC | EXTENT_UNWRITTEN) != 0 {
            Take::Skip
        } else if flags & EXTENT_UNKNOWN != 0 {
            Take::ReadFile
        } else {
            Take::Map
        }
    }

    fn get64(b: &[u8], at: usize) -> u64 {
        u64::from_ne_bytes(b[at..at + 8].try_into().unwrap())
    }

    fn get32(b: &[u8], at: usize) -> u32 {
        u32::from_ne_bytes(b[at..at + 4].try_into().unwrap())
    }

    pub(super) fn map(v: &Volume, path: &Path, size: u64, out: &mut Vec<(u64, u64)>) -> io::Result<Mapped> {
        // Not held up by whatever may have taken the file's place since the
        // walk saw it (a FIFO, say), and not mapped if it is not a file or
        // folder of this file system.
        let f = fs::OpenOptions::new().read(true).custom_flags(O_NONBLOCK).open(path)?;
        let m = f.metadata()?;
        if m.dev() != v.dev || !(m.is_file() || m.is_dir()) {
            return Ok(Mapped::Ranges(0));
        }
        let first = out.len();
        let instead = |out: &mut Vec<(u64, u64)>| -> io::Result<Mapped> {
            out.truncate(first);
            Ok(if size > 0 { Mapped::ReadThrough } else { Mapped::Ranges(0) })
        };
        let mut buf = vec![0u8; HEADER + EXTENT * EXTENTS];
        let (mut from, mut mapped) = (0u64, 0u64);
        loop {
            buf.fill(0);
            buf[0..8].copy_from_slice(&from.to_ne_bytes());
            buf[8..16].copy_from_slice(&u64::MAX.to_ne_bytes());
            buf[24..28].copy_from_slice(&(EXTENTS as u32).to_ne_bytes());
            // SAFETY: the buffer holds a struct fiemap with room for the
            // EXTENTS extents its fm_extent_count says.
            if unsafe { ioctl(f.as_raw_fd(), FS_IOC_FIEMAP, buf.as_mut_ptr()) } != 0 {
                let e = io::Error::last_os_error();
                match e.raw_os_error() {
                    // Past the largest offset the file system allows.
                    Some(EFBIG) if from > 0 => break,
                    // Not for this kind of file (folders on XFS, say).
                    Some(EOPNOTSUPP | ENOTTY) => return instead(out),
                    _ => return Err(e),
                }
            }
            let n = (get32(&buf, 20) as usize).min(EXTENTS);
            let mut last = n == 0;
            let mut next = from;
            for i in 0..n {
                let at = HEADER + EXTENT * i;
                let (logical, physical, len, flags) =
                    (get64(&buf, at), get64(&buf, at + 8), get64(&buf, at + 16), get32(&buf, at + 40));
                last |= flags & EXTENT_LAST != 0;
                next = next.max(logical.saturating_add(len));
                match take(flags) {
                    Take::ReadFile => return instead(out),
                    Take::Skip => {}
                    Take::Map if len == 0 => {}
                    Take::Map => {
                        // An extent outside the device: the file system is
                        // not what it seems, so its offsets are not trusted.
                        if physical.checked_add(len).map_or(true, |end| end > v.size) {
                            return instead(out);
                        }
                        out.push((v.start + physical, len));
                        mapped += len;
                    }
                }
            }
            if last || n < EXTENTS || next <= from {
                break;
            }
            from = next;
        }
        Ok(Mapped::Ranges(mapped))
    }
}

#[cfg(windows)]
mod imp {
    use super::{Disk, Mapped, Volume};
    use std::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;
    use std::ptr::null_mut;

    const FSCTL_GET_RETRIEVAL_POINTERS: u32 = 0x0009_0073;
    const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const FILE_SHARE_ALL: u32 = 7;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const ERROR_HANDLE_EOF: i32 = 38;
    const ERROR_MORE_DATA: i32 = 234;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetVolumePathNameW(path: *const u16, out: *mut u16, len: u32) -> i32;
        fn GetVolumeNameForVolumeMountPointW(mount: *const u16, out: *mut u16, len: u32) -> i32;
        fn GetVolumeInformationW(
            root: *const u16,
            name: *mut u16,
            name_len: u32,
            serial: *mut u32,
            max_component: *mut u32,
            flags: *mut u32,
            fs_name: *mut u16,
            fs_name_len: u32,
        ) -> i32;
        fn GetDiskFreeSpaceW(
            root: *const u16,
            sectors_per_cluster: *mut u32,
            bytes_per_sector: *mut u32,
            free_clusters: *mut u32,
            total_clusters: *mut u32,
        ) -> i32;
        fn DeviceIoControl(
            h: *mut c_void,
            code: u32,
            input: *const c_void,
            input_len: u32,
            output: *mut c_void,
            output_len: u32,
            returned: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
    }

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }

    fn until_nul(b: &[u16]) -> String {
        String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())])
    }

    fn ioctl(f: &File, code: u32, input: &[u8], out: &mut [u8]) -> io::Result<usize> {
        let mut n = 0u32;
        // SAFETY: the buffers are valid for their lengths; synchronous call.
        let ok = unsafe {
            DeviceIoControl(
                f.as_raw_handle(),
                code,
                input.as_ptr().cast(),
                input.len() as u32,
                out.as_mut_ptr().cast(),
                out.len() as u32,
                &mut n,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n as usize)
    }

    fn le32(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    fn le64(b: &[u8], at: usize) -> i64 {
        i64::from_le_bytes(b[at..at + 8].try_into().unwrap())
    }

    pub(super) fn volume_of(path: &Path) -> Result<Volume, String> {
        let p = wide(path.as_os_str());
        let mut root = vec![0u16; 1024];
        // SAFETY: the buffer's length is passed.
        if unsafe { GetVolumePathNameW(p.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
            return Err(format!("cannot find the volume of {}: {}", path.display(), io::Error::last_os_error()));
        }
        let root_s = until_nul(&root);
        let root_w = wide(std::ffi::OsStr::new(&root_s));
        let mut fs = [0u16; 64];
        // SAFETY: as above.
        let ok = unsafe {
            GetVolumeInformationW(
                root_w.as_ptr(),
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                null_mut(),
                fs.as_mut_ptr(),
                fs.len() as u32,
            )
        };
        let fs = if ok != 0 { until_nul(&fs) } else { String::new() };
        let mut guid = [0u16; 64];
        // SAFETY: as above.
        let has_guid =
            unsafe { GetVolumeNameForVolumeMountPointW(root_w.as_ptr(), guid.as_mut_ptr(), guid.len() as u32) } != 0;
        let mut v = Volume {
            disk: Disk::Unknown,
            disk_number: None,
            unmappable: None,
            name: root_s.clone(),
            start: 0,
            cluster: 0,
        };
        if !has_guid {
            v.unmappable = Some(format!("{root_s} is not a local volume"));
            return Ok(v);
        }
        let device = until_nul(&guid).trim_end_matches('\\').to_string();
        // Where the volume lies: it must be one extent of one disk.
        let extents = OpenOptions::new().access_mode(0).share_mode(FILE_SHARE_ALL).open(&device).and_then(|f| {
            let mut out = vec![0u8; 8 + 24 * 16];
            let n = ioctl(&f, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], &mut out)?;
            let count = if n >= 4 { le32(&out, 0) as usize } else { 0 };
            Ok((0..count)
                .map(|i| 8 + i * 24)
                .filter(|at| at + 24 <= n)
                .map(|at| (le32(&out, at), le64(&out, at + 8) as u64))
                .collect::<Vec<_>>())
        });
        let extents = match extents {
            Ok(e) => e,
            Err(e) => {
                v.unmappable = Some(format!("cannot tell where {root_s} lies on its disk: {e}"));
                return Ok(v);
            }
        };
        let [(disk, start)] = extents[..] else {
            v.unmappable = Some(format!("{root_s} spans {} disk extents", extents.len()));
            return Ok(v);
        };
        v.disk_number = Some(disk);
        if let Ok(d) = cachedisk_engine::win::query_disk(disk) {
            v.disk = Disk::Serial(d.serial);
        }
        if !fs.eq_ignore_ascii_case("NTFS") {
            v.unmappable = Some(format!(
                "{root_s} is {}, not NTFS",
                if fs.is_empty() { "of an unknown file system" } else { &fs }
            ));
            return Ok(v);
        }
        let (mut spc, mut bps, mut free, mut total) = (0u32, 0u32, 0u32, 0u32);
        // SAFETY: plain out parameters.
        if unsafe { GetDiskFreeSpaceW(root_w.as_ptr(), &mut spc, &mut bps, &mut free, &mut total) } == 0 {
            v.unmappable = Some(format!("cannot read the cluster size of {root_s}: {}", io::Error::last_os_error()));
            return Ok(v);
        }
        v.start = start;
        v.cluster = spc as u64 * bps as u64;
        if v.cluster == 0 || !v.cluster.is_power_of_two() {
            v.unmappable = Some(format!("{root_s} has an odd cluster size ({} bytes)", v.cluster));
        }
        Ok(v)
    }

    pub(super) fn map(v: &Volume, path: &Path, size: u64, out: &mut Vec<(u64, u64)>) -> io::Result<Mapped> {
        // A file with data but no clusters keeps its data elsewhere (compact
        // /exe, deduplication, cloud files) or inside its file record.
        match clusters(v, path, out)? {
            0 if size > 0 => Ok(Mapped::ReadThrough),
            n => Ok(Mapped::Ranges(n)),
        }
    }

    fn clusters(v: &Volume, path: &Path, out: &mut Vec<(u64, u64)>) -> io::Result<u64> {
        // Reading attributes is all FSCTL_GET_RETRIEVAL_POINTERS needs; a
        // reparse point (a link, or a file whose data a filter keeps
        // elsewhere) is opened as itself.
        let f = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | SYNCHRONIZE)
            .share_mode(FILE_SHARE_ALL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let mut buf = vec![0u8; 64 << 10];
        let mut vcn: i64 = 0;
        let mut mapped = 0u64;
        loop {
            let r = ioctl(&f, FSCTL_GET_RETRIEVAL_POINTERS, &vcn.to_le_bytes(), &mut buf);
            let (n, more) = match r {
                Ok(n) => (n, false),
                Err(e) if e.raw_os_error() == Some(ERROR_MORE_DATA) => (buf.len(), true),
                // Nothing outside the file record: empty or resident.
                Err(e) if e.raw_os_error() == Some(ERROR_HANDLE_EOF) => return Ok(mapped),
                Err(e) => return Err(e),
            };
            if n < 16 {
                return Ok(mapped);
            }
            // RETRIEVAL_POINTERS_BUFFER: ExtentCount, StartingVcn at 8,
            // then (NextVcn, Lcn) pairs from 16.
            let count = le32(&buf, 0) as usize;
            let mut cur = le64(&buf, 8);
            let mut last = None;
            for i in 0..count {
                let at = 16 + 16 * i;
                if at + 16 > n {
                    break;
                }
                let (next, lcn) = (le64(&buf, at), le64(&buf, at + 8));
                if next <= cur {
                    break;
                }
                // LCN -1: a sparse hole, or the unused tail of a
                // compression unit.
                if lcn >= 0 {
                    let len = (next - cur) as u64 * v.cluster;
                    out.push((v.start + lcn as u64 * v.cluster, len));
                    mapped += len;
                }
                cur = next;
                last = Some(next);
            }
            match (more, last) {
                (true, Some(next)) if next > vcn => vcn = next,
                _ => return Ok(mapped),
            }
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::windows::fs::OpenOptionsExt;

    /// Reads mapped ranges straight from the disk and compares them with
    /// the files. Needs an elevated run; skipped otherwise, but not in CI,
    /// which runs elevated with its temporary folder on NTFS.
    #[test]
    fn mapped_ranges_hold_the_files_data() {
        let in_ci = std::env::var_os("CI").is_some();
        let dir = std::env::temp_dir().join(format!("cachedisk-fsmap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let v = volume_of(&dir).unwrap();
        if let Some(why) = &v.unmappable {
            assert!(!in_ci, "{} cannot be mapped in CI: {why}", dir.display());
            eprintln!("skipped: {why}");
            return;
        }
        let disk = v.disk_number.map(|n| format!(r"\\.\PhysicalDrive{n}"));
        // A plain file, a fragmented one (written in turns with another),
        // a tiny (resident) one, and a hard link.
        let mut rng = 0x1234_5678_9abc_def1u64;
        let mut data = |n: usize| -> Vec<u8> {
            (0..n)
                .map(|_| {
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    rng as u8
                })
                .collect()
        };
        let plain = data(3 << 20);
        std::fs::write(dir.join("plain.bin"), &plain).unwrap();
        let (mut a, mut b) = (
            std::fs::File::create(dir.join("sub/frag-a.bin")).unwrap(),
            std::fs::File::create(dir.join("sub/frag-b.bin")).unwrap(),
        );
        let (mut da, mut db) = (Vec::new(), Vec::new());
        for _ in 0..64 {
            let x = data(64 << 10);
            a.write_all(&x).unwrap();
            a.sync_all().unwrap();
            da.extend_from_slice(&x);
            let y = data(64 << 10);
            b.write_all(&y).unwrap();
            b.sync_all().unwrap();
            db.extend_from_slice(&y);
        }
        drop((a, b));
        std::fs::write(dir.join("tiny.txt"), b"hello").unwrap();
        std::fs::hard_link(dir.join("plain.bin"), dir.join("link.bin")).unwrap();
        for f in ["plain.bin", "sub/frag-a.bin", "sub/frag-b.bin"] {
            OpenOptions::new().write(true).open(dir.join(f)).unwrap().sync_all().unwrap();
        }
        let compared = std::cell::Cell::new(0u64);
        let check = |name: &str, want: &[u8]| {
            let mut ranges = Vec::new();
            let Mapped::Ranges(mapped) = v.map(&dir.join(name), want.len() as u64, &mut ranges).unwrap() else {
                panic!("{name} is to be read through");
            };
            assert!(mapped >= want.len() as u64, "{name}: {mapped} of {} bytes mapped", want.len());
            assert!(mapped < want.len() as u64 + (1 << 20), "{name}: {mapped} bytes mapped");
            let Some(disk) = &disk else { return ranges };
            let mut d = match OpenOptions::new().read(true).share_mode(7).custom_flags(0x2000_0000).open(disk) {
                Ok(d) => d,
                Err(e) => {
                    assert!(!in_ci, "cannot open {disk} in CI: {e}");
                    eprintln!("not comparing {name}: cannot open {disk}: {e}");
                    return ranges;
                }
            };
            let mut at = 0usize;
            for &(off, len) in &ranges {
                let mut buf = cachedisk_engine::align::AlignedBuf::zeroed(len as usize);
                d.seek(SeekFrom::Start(off)).unwrap();
                d.read_exact(&mut buf).unwrap();
                let n = (len as usize).min(want.len().saturating_sub(at));
                assert!(buf[..n] == want[at..at + n], "{name}: the range at {off} differs at file offset {at}");
                at += len as usize;
                compared.set(compared.get() + n as u64);
            }
            ranges
        };
        let p = check("plain.bin", &plain);
        assert_eq!(check("link.bin", &plain), p);
        let fa = check("sub/frag-a.bin", &da);
        check("sub/frag-b.bin", &db);
        eprintln!("plain.bin: {} ranges, frag-a.bin: {} ranges; {} bytes compared", p.len(), fa.len(), compared.get());
        // plain.bin (twice, through the hard link) and both fragmented files.
        if in_ci {
            assert_eq!(compared.get(), 2 * plain.len() as u64 + da.len() as u64 + db.len() as u64);
        }
        let mut r = Vec::new();
        // Data inside the file record is read through.
        assert!(matches!(
            v.map(&dir.join("tiny.txt"), 5, &mut r).unwrap(),
            Mapped::ReadThrough | Mapped::Ranges(0..8192)
        ));
        // Folders map too (their index, if it is not in the record).
        assert!(matches!(v.map(&dir, 0, &mut r).unwrap(), Mapped::Ranges(_)));
        assert!(v.map(&dir.join("missing.bin"), 0, &mut r).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::imp::{drive_serial, find_mount, major, minor, take, volume, Take};
    use super::*;
    use crate::names::Names;
    use std::fs::{self, File};
    use std::io::Write;
    use std::os::unix::fs::FileExt;
    use std::os::unix::io::AsRawFd;
    use std::path::PathBuf;
    use std::process::Command;

    extern "C" {
        fn geteuid() -> u32;
        fn fallocate(fd: i32, mode: i32, offset: i64, len: i64) -> i32;
    }

    fn makedev(maj: u32, min: u32) -> u64 {
        let (maj, min) = (maj as u64, min as u64);
        ((maj & 0xffff_f000) << 32) | ((maj & 0xfff) << 8) | ((min & 0xffff_ff00) << 12) | (min & 0xff)
    }

    fn data(seed: u64, n: usize) -> Vec<u8> {
        let mut x = seed | 1;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    #[test]
    fn device_numbers_split_like_the_c_library() {
        for (a, b) in [(8, 1), (43, 0), (259, 3), (4095, 1_048_575), (0, 51), (253, 300)] {
            let d = makedev(a, b);
            assert_eq!((major(d), minor(d)), (a, b));
        }
        assert_eq!((major(0x803), minor(0x803)), (8, 3));
    }

    #[test]
    fn extents_are_taken_by_their_flags() {
        assert_eq!(take(0), Take::Map);
        assert_eq!(take(0x1), Take::Map); // the last one
        assert_eq!(take(0x80 | 0x1), Take::Map); // encrypted: the disk holds what reads fetch
        assert_eq!(take(0x2000), Take::Map); // shared (reflinked)
        assert_eq!(take(0x1000), Take::Map); // merged
        assert_eq!(take(0x800), Take::Skip); // never written
        assert_eq!(take(0x4 | 0x2), Take::Skip); // delayed allocation
        assert_eq!(take(0x2), Take::ReadFile); // location unknown
        assert_eq!(take(0x8), Take::ReadFile); // compressed
        assert_eq!(take(0x200 | 0x100), Take::ReadFile); // inside the inode
        assert_eq!(take(0x400 | 0x100), Take::ReadFile); // packed tail
        assert_eq!(take(0x8 | 0x800), Take::ReadFile);
    }

    #[test]
    fn mountinfo_lines_are_read() {
        let text = "22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw,errors=remount-ro\n\
                    40 22 43:1 / /mnt/my\\040games rw,relatime shared:5 master:2 - xfs /dev/nbd0p1 rw,attr2,rtdev=/dev/sdb1\n\
                    41 22 0:52 /@home /home rw - btrfs /dev/my\\040disk rw,space_cache=v2\n";
        let p = std::path::Path::new("/somewhere");
        let m = find_mount(text, (43, 1), p).unwrap();
        assert_eq!((m.fstype.as_str(), m.source.as_str()), ("xfs", "/dev/nbd0p1"));
        assert!(m.options.contains("rtdev="));
        let m = find_mount(text, (0, 52), p).unwrap();
        assert_eq!((m.fstype.as_str(), m.source.as_str()), ("btrfs", "/dev/my disk"));
        // A number mountinfo does not show: the mount nearest above.
        let home = std::path::Path::new("/home/me/games");
        assert_eq!(find_mount(text, (0, 53), home).unwrap().fstype, "btrfs");
        let games = std::path::Path::new("/mnt/my games/steam");
        assert_eq!(find_mount(text, (0, 53), games).unwrap().fstype, "xfs");
        assert_eq!(find_mount(text, (8, 2), p).unwrap().fstype, "ext4");
        assert!(find_mount("garbage\n\n1 2 3\n", (8, 1), p).is_none());
    }

    #[test]
    fn the_backend_name_gives_the_serial_serve_uses() {
        let uuid = cachedisk_engine::Uuid([
            0x01, 0x23, 0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x23, 0x45,
        ]);
        let dir = std::env::temp_dir().join(format!("cachedisk-backend-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for (names, serial) in
            [(Names::Nasdisk, "NASDISK0123ABCDEF012345"), (Names::Cachedisk, "CACHEDISK0123ABCDEF012345")]
        {
            let backend = crate::nbd::backend_id(names, "my-games:2", &uuid);
            fs::write(dir.join("backend"), format!("{backend}\n")).unwrap();
            assert_eq!(names.serial(&uuid.to_string()).as_deref(), Some(serial));
            assert_eq!(drive_serial(&dir).as_deref(), Some(serial));
        }
        fs::write(dir.join("backend"), "some-other-server\n").unwrap();
        assert_eq!(drive_serial(&dir), None);
        fs::write(dir.join("backend"), "nasdisk:x:not-a-uuid\n").unwrap();
        assert_eq!(drive_serial(&dir), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A made-up sysfs tree: the cachedisk drive nbd0 with nbd0p1 1 MiB in,
    /// dm-0 on nbd0p1, sda with sda1, nbd1 (another server's disk), nbd2
    /// (a second cachedisk drive) and md0 on nbd0p1 and nbd2.
    struct FakeSys {
        root: PathBuf,
    }

    impl FakeSys {
        fn new() -> FakeSys {
            let root = std::env::temp_dir().join(format!("cachedisk-fakesys-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let s = FakeSys { root };
            let virt = s.root.join("devices/virtual/block");
            let nbd0 = s.disk(&virt, "nbd0", (43, 0), Some("nasdisk:games:0123abcd-ef01-2345-6789-abcdef012345"));
            let p1 = s.part(&nbd0, "nbd0p1", (43, 1), 2048);
            let dm = s.disk(&virt, "dm-0", (253, 0), None);
            s.link(&dm.join("slaves/nbd0p1"), &p1);
            let sda = s.disk(&s.root.join("devices/pci0000:00/0000:00:01.0/block"), "sda", (8, 0), None);
            s.part(&sda, "sda1", (8, 1), 4096);
            s.disk(&virt, "nbd1", (43, 32), Some("some-other-server"));
            let nbd2 = s.disk(&virt, "nbd2", (43, 64), Some("nasdisk:music:fedcba98-7654-3210-fedc-ba9876543210"));
            let md = s.disk(&virt, "md0", (9, 0), None);
            s.link(&md.join("slaves/nbd0p1"), &p1);
            s.link(&md.join("slaves/nbd2"), &nbd2);
            s
        }

        fn write(&self, p: &std::path::Path, text: &str) {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }

        fn link(&self, at: &std::path::Path, to: &std::path::Path) {
            fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(to, at).unwrap();
        }

        fn disk(&self, parent: &std::path::Path, name: &str, dev: (u32, u32), backend: Option<&str>) -> PathBuf {
            let d = parent.join(name);
            self.write(&d.join("size"), "41943040\n");
            if let Some(b) = backend {
                self.write(&d.join("backend"), &format!("{b}\n"));
            }
            self.link(&self.root.join(format!("dev/block/{}:{}", dev.0, dev.1)), &d);
            d
        }

        fn part(&self, disk: &std::path::Path, name: &str, dev: (u32, u32), start: u64) -> PathBuf {
            let p = disk.join(name);
            self.write(&p.join("size"), "40000000\n");
            self.write(&p.join("start"), &format!("{start}\n"));
            self.write(&p.join("partition"), "1\n");
            self.link(&self.root.join(format!("dev/block/{}:{}", dev.0, dev.1)), &p);
            p
        }

        fn volume(&self, dev: (u32, u32), line: &str) -> Volume {
            let mountinfo = format!("22 1 {}:{} / /mnt rw - {line}\n", dev.0, dev.1);
            let rdev = |d: &str| (d == "/dev/nbd0p1").then(|| makedev(43, 1));
            volume(std::path::Path::new("/mnt/x"), makedev(dev.0, dev.1), &mountinfo, &self.root, &rdev)
        }
    }

    impl Drop for FakeSys {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn the_volume_and_its_drive_are_found_in_sysfs() {
        let s = FakeSys::new();
        let serial = Disk::Serial("NASDISK0123ABCDEF012345".into());
        // ext4 on a partition of the drive: mapped, 1 MiB in.
        let v = s.volume((43, 1), "ext4 /dev/nbd0p1 rw");
        assert_eq!((&v.disk, &v.unmappable, v.name.as_str()), (&serial, &None, "/dev/nbd0p1"));
        assert_eq!((v.start, v.size, v.disk_device.as_deref()), (1 << 20, 40_000_000 * 512, Some("/dev/nbd0")));
        // XFS on the drive itself.
        let v = s.volume((43, 0), "xfs /dev/nbd0 rw,attr2");
        assert_eq!((&v.disk, &v.unmappable, v.start), (&serial, &None, 0));
        // ...but not with a realtime device.
        let v = s.volume((43, 0), "xfs /dev/nbd0 rw,rtdev=/dev/sdb1");
        assert!(v.unmappable.as_deref().is_some_and(|w| w.contains("realtime")), "{:?}", v.unmappable);
        // btrfs gives its files numbers of its own: the drive is found from
        // the device it was mounted from, and its files are read through.
        let v = s.volume((0, 52), "btrfs /dev/nbd0p1 rw");
        assert_eq!(v.disk, serial);
        assert!(v.unmappable.as_deref().is_some_and(|w| w.contains("btrfs")), "{:?}", v.unmappable);
        // LVM or LUKS on the drive: read through.
        let v = s.volume((253, 0), "ext4 /dev/mapper/vg-games rw");
        assert_eq!(v.disk, serial);
        assert!(v.unmappable.as_deref().is_some_and(|w| w.contains("built on /dev/nbd0p1")), "{:?}", v.unmappable);
        // Not a drive: this machine's own disk, or another NBD server's.
        let v = s.volume((8, 1), "ext4 /dev/sda1 rw");
        assert_eq!((&v.disk, &v.unmappable, v.start), (&Disk::Other("/dev/sda1".into()), &None, 2 << 20));
        let v = s.volume((43, 32), "ext4 /dev/nbd1 rw");
        assert_eq!(v.disk, Disk::Other("/dev/nbd1".into()));
        // Not on a disk at all.
        let v = s.volume((0, 30), "tmpfs tmpfs rw");
        assert_eq!(v.disk, Disk::Unknown);
        assert!(v.unmappable.as_deref().is_some_and(|w| w.contains("not on a disk")), "{:?}", v.unmappable);
        // RAID across two drives: which one cannot be told.
        let v = s.volume((9, 0), "ext4 /dev/md0 rw");
        assert_eq!(v.disk, Disk::Unknown);
        assert!(v.unmappable.as_deref().is_some_and(|w| w.contains("spans 2 drives")), "{:?}", v.unmappable);
        // A device sysfs does not know.
        let v = s.volume((8, 99), "ext4 /dev/sdz9 rw");
        assert_eq!(v.disk, Disk::Unknown);
    }

    fn written(f: &File, at: u64, bytes: &[u8]) {
        f.write_all_at(bytes, at).unwrap();
    }

    fn ranges_of(v: &Volume, path: &std::path::Path, size: u64) -> (Mapped, Vec<(u64, u64)>) {
        let mut r = Vec::new();
        let m = v.map(path, size, &mut r).unwrap();
        (m, r)
    }

    /// FIEMAP on this machine's own file system, if it is ext4 or XFS on a
    /// plain disk or partition: written data maps, holes and preallocated
    /// space do not, data not yet written to the disk does not.
    #[test]
    fn files_here_map_to_their_written_extents() {
        let dir = std::env::temp_dir().join(format!("cachedisk-fiemap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let v = volume_of(&dir).unwrap();
        if let Some(why) = &v.unmappable {
            eprintln!("skipped: {why}");
            fs::remove_dir_all(&dir).unwrap();
            return;
        }
        let inside = |r: &[(u64, u64)]| r.iter().all(|&(o, l)| o >= v.start && o + l <= v.start + v.size);
        let plain = dir.join("plain.bin");
        fs::write(&plain, data(1, 1 << 20)).unwrap();
        File::open(&plain).unwrap().sync_all().unwrap();
        let (m, r) = ranges_of(&v, &plain, 1 << 20);
        assert_eq!(m, Mapped::Ranges(1 << 20));
        assert!(inside(&r), "{r:?}");
        // Holes do not map.
        let sparse = dir.join("sparse.bin");
        let f = File::create(&sparse).unwrap();
        f.set_len(4 << 20).unwrap();
        written(&f, 0, &data(2, 64 << 10));
        written(&f, 2 << 20, &data(3, 64 << 10));
        f.sync_all().unwrap();
        assert_eq!(ranges_of(&v, &sparse, 4 << 20).0, Mapped::Ranges(128 << 10));
        // Preallocated space reads as zeros: only what was written maps.
        let pre = dir.join("prealloc.bin");
        let f = File::create(&pre).unwrap();
        // SAFETY: an open descriptor.
        if unsafe { fallocate(f.as_raw_fd(), 0, 0, 2 << 20) } == 0 {
            f.sync_all().unwrap();
            assert_eq!(ranges_of(&v, &pre, 2 << 20).0, Mapped::Ranges(0));
            written(&f, 0, &data(4, 64 << 10));
            f.sync_all().unwrap();
            assert_eq!(ranges_of(&v, &pre, 2 << 20).0, Mapped::Ranges(64 << 10));
        }
        // Not yet on the disk (delayed allocation): nothing to fetch, unless
        // the file system allocates at once.
        let fresh = dir.join("fresh.bin");
        let mut f = File::create(&fresh).unwrap();
        f.write_all(&data(5, 256 << 10)).unwrap();
        let (m, _) = ranges_of(&v, &fresh, 256 << 10);
        assert!(matches!(m, Mapped::Ranges(0) | Mapped::Ranges(262_144)), "{m:?}");
        f.sync_all().unwrap();
        assert_eq!(ranges_of(&v, &fresh, 256 << 10).0, Mapped::Ranges(256 << 10));
        // Folders map where the file system can tell (ext4), and are left
        // to the walk's own reads otherwise (XFS).
        assert!(matches!(ranges_of(&v, &dir, 0).0, Mapped::Ranges(_)));
        assert!(v.map(&dir.join("missing.bin"), 1, &mut Vec::new()).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    fn have(tool: &str) -> bool {
        let path = std::env::var("PATH").unwrap_or_default();
        let found = path.split(':').chain(["/usr/sbin", "/sbin"]).any(|d| std::path::Path::new(d).join(tool).is_file());
        found
    }

    fn run(cmd: &str, args: &[&str]) -> String {
        let out = Command::new(cmd).args(args).output().unwrap_or_else(|e| panic!("{cmd}: {e}"));
        assert!(out.status.success(), "{cmd} {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Disk images on loop devices, file systems mounted on them; all
    /// undone when dropped.
    struct Lab {
        dir: PathBuf,
        loopdevs: Vec<String>,
        mounts: Vec<PathBuf>,
    }

    impl Drop for Lab {
        fn drop(&mut self) {
            for m in self.mounts.iter().rev() {
                let _ = Command::new("umount").arg(m).status();
            }
            for d in &self.loopdevs {
                let _ = Command::new("losetup").args(["-d", d]).status();
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn image(path: &std::path::Path, size: u64, table: Option<&str>) {
        File::create(path).unwrap().set_len(size).unwrap();
        if let Some(table) = table {
            let mut sf = Command::new("sfdisk")
                .args(["-q", path.to_str().unwrap()])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            sf.stdin.take().unwrap().write_all(table.as_bytes()).unwrap();
            assert!(sf.wait().unwrap().success());
        }
    }

    /// ext4 (keeping small files' data inside their inodes), XFS (starting
    /// at an odd sector, with a reflinked copy) and btrfs on partitions of
    /// a loop device. Every mapped range is read from the disk image and
    /// compared with what the file holds. Needs root and the file systems'
    /// tools: skipped without them, unless CACHEDISK_TEST_AS_ROOT is set (as
    /// in CI, which runs this test as root). Where the kernel reads no
    /// partition tables, each file system gets a loop device of its own.
    #[test]
    fn mapped_ranges_hold_the_files_data_on_ext4_and_xfs() {
        let must = std::env::var_os("CACHEDISK_TEST_AS_ROOT").is_some();
        // SAFETY: no arguments.
        let root = unsafe { geteuid() } == 0;
        let tools = ["losetup", "sfdisk", "mkfs.ext4", "mkfs.xfs", "mkfs.btrfs", "mount", "umount", "cp", "sync"];
        let missing: Vec<&str> = tools.iter().copied().filter(|t| !have(t)).collect();
        if !root || !missing.is_empty() {
            assert!(!must, "cannot run: root {root}, missing {missing:?}");
            eprintln!("skipped: needs root (root: {root}) and {missing:?}");
            return;
        }
        let dir = std::env::temp_dir().join(format!("cachedisk-fsmap-root-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut lab = Lab { dir: dir.clone(), loopdevs: Vec::new(), mounts: Vec::new() };
        // Sectors: ext4 1 MiB in, XFS at an odd sector, btrfs after it.
        let (p1, p2, p3) = (2048u64, 411_651u64, 1_069_056u64);
        let img = dir.join("disk.img");
        image(
            &img,
            800 << 20,
            Some(&format!(
                "label: gpt\nstart={p1}, size=409600, type=linux\nstart={p2}, size=655360, type=linux\n\
                 start={p3}, size=524288, type=linux\n"
            )),
        );
        let dev = run("losetup", &["-f", "--show", "-P", img.to_str().unwrap()]).trim().to_string();
        lab.loopdevs.push(dev.clone());
        let name = dev.trim_start_matches("/dev/").to_string();
        let mut parted = false;
        for _ in 0..50 {
            parted = (1..=3).all(|n| std::path::Path::new(&format!("{dev}p{n}")).exists());
            if parted {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        // Each file system: its device, where it starts on its disk, the
        // disk, and the image that holds that disk.
        let mut fss: Vec<(String, u64, String, PathBuf)> = Vec::new();
        if parted {
            for (n, start) in [p1, p2, p3].into_iter().enumerate() {
                fss.push((format!("{dev}p{}", n + 1), start * 512, dev.clone(), img.clone()));
            }
        } else {
            assert!(!must, "the kernel made no partitions of {dev} (/sys/block/{name})");
            eprintln!("the kernel reads no partition tables here: one loop device per file system");
            run("losetup", &["-d", &dev]);
            lab.loopdevs.clear();
            for (n, size) in [200u64 << 20, 320 << 20, 256 << 20].into_iter().enumerate() {
                let img = dir.join(format!("fs{n}.img"));
                image(&img, size, None);
                let d = run("losetup", &["-f", "--show", img.to_str().unwrap()]).trim().to_string();
                lab.loopdevs.push(d.clone());
                fss.push((d.clone(), 0, d, img));
            }
        }
        run("mkfs.ext4", &["-q", "-F", "-O", "inline_data", &fss[0].0]);
        run("mkfs.xfs", &["-q", "-f", &fss[1].0]);
        run("mkfs.btrfs", &["-q", "-f", &fss[2].0]);
        let mnt: Vec<PathBuf> = (1..=3).map(|n| dir.join(format!("m{n}"))).collect();
        for (m, fs_) in mnt.iter().zip(&fss) {
            fs::create_dir_all(m).unwrap();
            run("mount", &[&fs_.0, m.to_str().unwrap()]);
            lab.mounts.push(m.clone());
        }
        let mut compared = 0u64;
        for (n, (m, (fsdev, start, disk, img))) in mnt.iter().zip(&fss).take(2).enumerate() {
            let xfs = n == 1;
            let image = File::open(img).unwrap();
            let v = volume_of(m).unwrap();
            assert_eq!(v.unmappable, None, "{}", m.display());
            assert_eq!(v.disk, Disk::Other(fsdev.clone()));
            assert_eq!((v.start, v.disk_device.as_deref()), (*start, Some(disk.as_str())));
            // Plain, fragmented (written in turns with another file),
            // sparse, preallocated and partly written, tiny, a hard link,
            // and on XFS a reflinked copy.
            let plain = data(10 + n as u64, 3 << 20);
            fs::write(m.join("plain.bin"), &plain).unwrap();
            let (fa, fb) = (File::create(m.join("frag-a.bin")).unwrap(), File::create(m.join("frag-b.bin")).unwrap());
            let (mut da, mut db) = (Vec::new(), Vec::new());
            for i in 0..32u64 {
                let (x, y) = (data(100 + i, 64 << 10), data(200 + i, 64 << 10));
                written(&fa, i * (64 << 10), &x);
                fa.sync_all().unwrap();
                written(&fb, i * (64 << 10), &y);
                fb.sync_all().unwrap();
                da.extend_from_slice(&x);
                db.extend_from_slice(&y);
            }
            let sparse = File::create(m.join("sparse.bin")).unwrap();
            sparse.set_len(8 << 20).unwrap();
            let (s1, s2) = (data(300, 64 << 10), data(301, 64 << 10));
            written(&sparse, 0, &s1);
            written(&sparse, 5 << 20, &s2);
            let pre = File::create(m.join("prealloc.bin")).unwrap();
            // SAFETY: an open descriptor.
            assert_eq!(unsafe { fallocate(pre.as_raw_fd(), 0, 0, 2 << 20) }, 0);
            let p = data(400, 64 << 10);
            written(&pre, 0, &p);
            fs::write(m.join("tiny.txt"), b"hello").unwrap();
            fs::hard_link(m.join("plain.bin"), m.join("link.bin")).unwrap();
            if xfs {
                run(
                    "cp",
                    &["--reflink=always", m.join("plain.bin").to_str().unwrap(), m.join("clone.bin").to_str().unwrap()],
                );
            }
            run("sync", &[]);
            let mut check = |name: &str, want: &[u8], size: u64| -> Vec<(u64, u64)> {
                let (got, ranges) = ranges_of(&v, &m.join(name), size);
                assert_eq!(got, Mapped::Ranges(ranges.iter().map(|r| r.1).sum()), "{name}");
                let total: u64 = ranges.iter().map(|r| r.1).sum();
                assert!(total >= want.len() as u64 && total < want.len() as u64 + 4096, "{name}: {total} bytes mapped");
                let mut at = 0usize;
                for &(off, len) in &ranges {
                    assert!(off >= v.start && off + len <= v.start + v.size, "{name}: {off} {len}");
                    let mut buf = vec![0u8; len as usize];
                    image.read_exact_at(&mut buf, off).unwrap();
                    let k = (len as usize).min(want.len() - at);
                    assert!(buf[..k] == want[at..at + k], "{name}: the range at {off} differs at {at}");
                    at += k;
                    compared += k as u64;
                }
                ranges
            };
            let pr = check("plain.bin", &plain, 3 << 20);
            assert_eq!(check("link.bin", &plain, 3 << 20), pr);
            let ra = check("frag-a.bin", &da, 2 << 20);
            check("frag-b.bin", &db, 2 << 20);
            check("sparse.bin", &[s1.as_slice(), s2.as_slice()].concat(), 8 << 20);
            check("prealloc.bin", &p, 2 << 20);
            if xfs {
                assert_eq!(check("clone.bin", &plain, 3 << 20), pr);
                assert_eq!(check("tiny.txt", b"hello", 5).len(), 1);
            } else {
                // Inside its inode.
                assert_eq!(ranges_of(&v, &m.join("tiny.txt"), 5).0, Mapped::ReadThrough);
            }
            assert!(matches!(ranges_of(&v, m, 0).0, Mapped::Ranges(_)));
            eprintln!(
                "{}: plain.bin in {} range(s), frag-a.bin in {}",
                if xfs { "XFS" } else { "ext4" },
                pr.len(),
                ra.len()
            );
        }
        // Both file systems: plain.bin (twice: by its other name), both
        // fragmented files, the two written parts of sparse.bin, the written
        // part of prealloc.bin; and on XFS the clone and tiny.txt.
        let one = (3 << 20) * 2 + (2 << 20) * 2 + (128 << 10) + (64 << 10);
        assert_eq!(compared, one * 2 + (3 << 20) + 5);
        // btrfs: read through.
        let v = volume_of(&mnt[2]).unwrap();
        assert_eq!(v.disk, Disk::Other(fss[2].0.clone()));
        assert!(v.unmappable.as_deref().is_some_and(|w| w.contains("btrfs")), "{:?}", v.unmappable);
        fs::write(mnt[2].join("a.bin"), data(500, 100_000)).unwrap();
        assert_eq!(ranges_of(&v, &mnt[2].join("a.bin"), 100_000).0, Mapped::ReadThrough);
        drop(lab);
    }
}
