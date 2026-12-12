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
//! the file system instead, as is everything on other file systems and
//! other systems.

use std::io;
use std::path::Path;

/// The volume a path is on, as far as mapping goes.
pub(crate) struct Volume {
    /// The serial number of the disk the volume is on, if it is on one.
    pub disk_serial: Option<String>,
    /// That disk's number (`\\.\PhysicalDriveN`).
    #[cfg(windows)]
    pub disk_number: Option<u32>,
    /// Why files on it cannot be mapped, if they cannot.
    pub unmappable: Option<String>,
    /// What to call the volume in messages.
    pub name: String,
    #[cfg(windows)]
    start: u64,
    #[cfg(windows)]
    cluster: u64,
}

impl Volume {
    /// Where the data of the file or folder at `path` lies on the disk
    /// (byte offset, length), appended to `out`; returns the bytes found.
    /// A path that cannot be opened is an error.
    pub(crate) fn map(&self, path: &Path, out: &mut Vec<(u64, u64)>) -> io::Result<u64> {
        if self.unmappable.is_some() {
            return Ok(0);
        }
        imp::map(self, path, out)
    }
}

/// The volume `path` is on.
pub(crate) fn volume_of(path: &Path) -> Result<Volume, String> {
    imp::volume_of(path)
}

#[cfg(not(windows))]
mod imp {
    use super::Volume;
    use std::io;
    use std::path::Path;

    pub(super) fn volume_of(path: &Path) -> Result<Volume, String> {
        std::fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Volume {
            disk_serial: None,
            unmappable: Some("finding files' blocks on the disk is not done on this system yet".into()),
            name: path.display().to_string(),
        })
    }

    pub(super) fn map(_v: &Volume, _path: &Path, _out: &mut Vec<(u64, u64)>) -> io::Result<u64> {
        Ok(0)
    }
}

#[cfg(windows)]
mod imp {
    use super::Volume;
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
            disk_serial: None,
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
        v.disk_serial = nasdisk_engine::win::query_disk(disk).ok().map(|d| d.serial);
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

    pub(super) fn map(v: &Volume, path: &Path, out: &mut Vec<(u64, u64)>) -> io::Result<u64> {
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
        let dir = std::env::temp_dir().join(format!("nasdisk-fsmap-{}", std::process::id()));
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
            let mapped = v.map(&dir.join(name), &mut ranges).unwrap();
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
                let mut buf = nasdisk_engine::align::AlignedBuf::zeroed(len as usize);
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
        assert!(v.map(&dir.join("tiny.txt"), &mut r).unwrap() < 4096 * 2);
        // Folders map too (their index, if it is not in the record).
        v.map(&dir, &mut r).unwrap();
        assert!(v.map(&dir.join("missing.bin"), &mut r).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
