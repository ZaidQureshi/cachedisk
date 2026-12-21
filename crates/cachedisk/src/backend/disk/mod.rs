//! The `disk` backend: a drive's data in a partition on a disk of this
//! computer. A big, slow disk and a small, fast SSD become one big, fast
//! drive; nothing goes over a network.
//!
//! ```text
//! backend = disk
//! disk_partition = 3F2504E0-4F89-41D3-9A0C-0305E82C3301   # its unique GUID
//! ```
//!
//! The partition is a GPT partition of cachedisk's own type
//! ([`PARTITION_TYPE`]), named "cachedisk NAME", and holds the same image as
//! a NAS volume. Operating systems leave a partition of a type they do not
//! know alone: Windows gives it no drive letter and no volume, Linux and
//! macOS mount nothing from it.
//!
//! At every open the partition is looked for by its unique GUID (never by
//! a disk's number or name, which change), refused unless its type is
//! cachedisk's, and opened for direct I/O with every request kept inside
//! it. A disk that goes away is an outage, as a NAS that goes down is: the
//! engine opens the device again, and the partition is looked for afresh.

// Windows reads partition tables through its own calls.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) mod gpt;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod setup;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as sys;
#[cfg(target_os = "macos")]
use macos as sys;
#[cfg(windows)]
use windows as sys;

use super::{Backend, BackendKind, BackendSetup, Defaults, OpenOptions, Setting, Settings, VolumeId};
#[cfg(unix)]
use cachedisk_engine::FileStorage;
use cachedisk_engine::{IoMode, NasDevice, Storage};
pub(crate) use gpt::Guid;
use iscsi_target::info;
use std::any::Any;
use std::io;
#[cfg(unix)]
use std::sync::Weak;
use std::sync::{Arc, Mutex};

/// cachedisk's GPT partition type: 1CBECC3D-430E-450E-B7CC-65076847DD58.
/// Fixed for good: every partition a drive was set up on carries it.
pub(crate) const PARTITION_TYPE: Guid =
    Guid([0x1C, 0xBE, 0xCC, 0x3D, 0x43, 0x0E, 0x45, 0x0E, 0xB7, 0xCC, 0x65, 0x07, 0x68, 0x47, 0xDD, 0x58]);

/// A partition's name: "cachedisk" and the drive's name, so that partition
/// tools show whose it is.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) fn partition_name(drive: &str) -> String {
    format!("cachedisk {drive}")
}

/// The backend's name in settings (`backend = disk`) and volume IDs.
const KIND_NAME: &str = "disk";

/// Bytes fetched for a read the cache misses on a hard disk: a seek costs
/// milliseconds, and reading more per seek is nearly free.
const HARD_DISK_FETCH: u32 = 256 << 10;

pub(crate) struct Kind;

pub(crate) static KIND: Kind = Kind;

static SETTINGS: [Setting; 1] = [Setting {
    key: "disk_partition",
    about: "the partition's unique GUID, as partition tools show it",
    needed: true,
    path: false,
    check: |v| guid(v).map(|_| ()),
}];

fn guid(v: &str) -> Result<Guid, String> {
    Guid::parse(v).ok_or_else(|| "disk_partition must be a GUID, such as 3F2504E0-4F89-41D3-9A0C-0305E82C3301".into())
}

impl BackendKind for Kind {
    fn name(&self) -> &'static str {
        KIND_NAME
    }

    fn title(&self) -> &'static str {
        "Disk partition"
    }

    fn about(&self) -> &'static str {
        "A partition of cachedisk's own type on a disk in this computer: a big, slow disk made fast by the SSD \
         cache"
    }

    fn settings(&self) -> &'static [Setting] {
        &SETTINGS
    }

    fn configure(&self, s: &Settings) -> Result<Arc<dyn Backend>, String> {
        let partition = guid(s.get("disk_partition").ok_or("set disk_partition")?)?;
        Ok(Arc::new(Disk::new(partition, s.io)))
    }

    /// On Windows and Linux; on macOS the partition is made by hand.
    fn setup(&self) -> Option<&'static dyn BackendSetup> {
        #[cfg(any(windows, target_os = "linux"))]
        return Some(&setup::SETUP);
        #[cfg(not(any(windows, target_os = "linux")))]
        None
    }
}

/// A drive's volume in a disk partition.
#[derive(Debug)]
pub(crate) struct Disk {
    pub partition: Guid,
    #[cfg_attr(not(windows), allow(dead_code))]
    io: IoMode,
    /// Whether the partition is on a hard disk, as last opened.
    rotational: Mutex<Option<bool>>,
}

/// A partition, found and opened.
pub(crate) struct Opened {
    pub storage: Arc<dyn Storage>,
    /// For the log: where it is and what disk it is on.
    pub desc: String,
    /// Whether the disk is a hard disk, if it says.
    pub rotational: Option<bool>,
    /// The handle, which holds the partition for this process alone while
    /// it lives.
    #[cfg(unix)]
    pub held: Option<Held>,
}

/// A handle that holds its partition for this process alone (Linux opens it
/// exclusively, macOS locks it): another open of the partition fails while
/// the handle lives.
#[cfg(unix)]
#[derive(Clone)]
pub(crate) struct Held {
    file: Weak<FileStorage>,
    /// The device it opened (`st_rdev`).
    rdev: u64,
    /// Linux: whether it does direct I/O.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub direct: bool,
    /// macOS: where the partition starts, as its driver said.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub base: Option<u64>,
}

#[cfg(unix)]
impl Held {
    /// `file`, opened on `node`.
    pub fn new(file: &Arc<FileStorage>, node: &std::path::Path, direct: bool, base: Option<u64>) -> Option<Held> {
        Some(Held { file: Arc::downgrade(file), rdev: rdev(node).ok()?, direct, base })
    }

    /// Another handle on the same open file, if the handle still lives, is
    /// on `node`'s device and answers a read. The engine keeps its last
    /// handle while it opens the device again (after an I/O error on a disk
    /// that stayed), and a second open of the partition would fail.
    pub fn again(&self, node: &std::path::Path) -> Option<FileStorage> {
        let file = self.file.upgrade()?;
        if rdev(node).ok()? != self.rdev {
            return None;
        }
        let mut first = vec![0u8; file.sector_size() as usize];
        file.read_at(0, &mut first).ok()?;
        file.try_clone().ok()
    }
}

#[cfg(unix)]
fn rdev(node: &std::path::Path) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(node).map(|m| m.rdev())
}

impl Disk {
    pub fn new(partition: Guid, io: IoMode) -> Disk {
        Disk { partition, io, rotational: Mutex::new(None) }
    }

    fn open_now(&self) -> Result<Opened, String> {
        let o = sys::open(self.partition, self.io)?;
        *self.rotational.lock().unwrap() = o.rotational;
        Ok(o)
    }
}

impl Backend for Disk {
    fn kind(&self) -> &'static dyn BackendKind {
        &KIND
    }

    fn id(&self) -> VolumeId {
        VolumeId { backend: KIND_NAME, value: self.partition.to_string() }
    }

    fn noun(&self) -> &'static str {
        "disk partition"
    }

    fn place(&self) -> &'static str {
        "disk"
    }

    /// A disk of this computer: its service starts without waiting for the
    /// network.
    fn needs_network(&self) -> bool {
        false
    }

    fn open(&self, _: OpenOptions) -> Result<(Arc<dyn Storage>, String), String> {
        let o = self.open_now()?;
        Ok((o.storage, o.desc))
    }

    fn device(&self, _cache_id: Option<&[u8]>) -> Result<(Arc<dyn NasDevice>, String), String> {
        let o = self.open_now()?;
        let device = PartitionDevice {
            partition: self.partition,
            io: self.io,
            first: Mutex::new(Some(o.storage)),
            #[cfg(unix)]
            held: Mutex::new(o.held),
        };
        Ok((Arc::new(device), o.desc))
    }

    fn defaults(&self) -> Defaults {
        match *self.rotational.lock().unwrap() {
            Some(true) => Defaults { fetch_unit: HARD_DISK_FETCH, ..Defaults::default() },
            _ => Defaults::default(),
        }
    }

    fn resized(&self) -> Result<(), String> {
        Err("a drive on a disk partition cannot grow yet: it keeps the size it was set up with".into())
    }

    fn facts(&self) -> Vec<(&'static str, String)> {
        vec![("disk_partition", self.partition.to_string())]
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The partition for serve: opened again after an outage, which a disk
/// that was unplugged and plugged in again needs (it comes back as another
/// device). A new handle is a new incarnation to the engine, which then
/// writes back again what was not yet flushed: a disk that lost power may
/// have lost it.
struct PartitionDevice {
    partition: Guid,
    io: IoMode,
    /// The first open's handle, handed to the engine's first open.
    first: Mutex<Option<Arc<dyn Storage>>>,
    /// The last handle handed to the engine.
    #[cfg(unix)]
    held: Mutex<Option<Held>>,
}

impl NasDevice for PartitionDevice {
    fn open(&self) -> io::Result<Arc<dyn Storage>> {
        if let Some(s) = self.first.lock().unwrap().take() {
            return Ok(s);
        }
        #[cfg(unix)]
        let o = {
            let held = self.held.lock().unwrap().clone();
            let o = sys::open_with(self.partition, self.io, held.as_ref()).map_err(io::Error::other)?;
            self.held.lock().unwrap().clone_from(&o.held);
            o
        };
        #[cfg(not(unix))]
        let o = sys::open(self.partition, self.io).map_err(io::Error::other)?;
        info!("opened the disk partition again: {}", o.desc);
        Ok(o.storage)
    }
}

/// A partition of a whole disk that was opened: every request is kept
/// inside the partition's range (Windows opens the physical disk, as no
/// device of the partition's own exists for a type Windows does not know).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct Confined<S> {
    disk: S,
    start: u64,
    len: u64,
    /// Whether trims are passed on (to an SSD) or dropped (a hard disk).
    trim: bool,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl<S: Storage> Confined<S> {
    /// `start` and `len` must be whole sectors inside the disk.
    pub fn new(disk: S, start: u64, len: u64, trim: bool) -> io::Result<Confined<S>> {
        let s = disk.sector_size() as u64;
        if start % s != 0 || len % s != 0 || len == 0 || start.checked_add(len).map_or(true, |end| end > disk.size()) {
            return Err(io::Error::other(format!(
                "the partition at {start} of {len} bytes does not fit the disk ({} bytes, {s}-byte sectors)",
                disk.size()
            )));
        }
        Ok(Confined { disk, start, len, trim })
    }

    fn inside(&self, off: u64, len: u64) -> io::Result<u64> {
        match off.checked_add(len) {
            Some(end) if end <= self.len => Ok(self.start + off),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("I/O at {off} of {len} bytes is beyond the partition's end ({} bytes)", self.len),
            )),
        }
    }
}

impl<S: Storage> Storage for Confined<S> {
    fn size(&self) -> u64 {
        self.len
    }

    fn sector_size(&self) -> u32 {
        self.disk.sector_size()
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let at = self.inside(off, buf.len() as u64)?;
        self.disk.read_at(at, buf)
    }

    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        let at = self.inside(off, buf.len() as u64)?;
        self.disk.write_at(at, buf)
    }

    fn flush(&self) -> io::Result<()> {
        self.disk.flush()
    }

    fn trim(&self, off: u64, len: u64) -> io::Result<()> {
        let at = self.inside(off, len)?;
        if self.trim {
            self.disk.trim(at, len)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names::Names;
    use cachedisk_engine::MemStorage;
    use std::collections::BTreeMap;
    use std::path::Path;

    fn configure(values: &[(&'static str, &str)]) -> Result<Arc<dyn Backend>, String> {
        let values: BTreeMap<_, _> = values.iter().map(|(k, v)| (*k, v.to_string())).collect();
        KIND.configure(&Settings::new(values, Path::new("/etc/cachedisk"), Names::Cachedisk, IoMode::Overlapped))
    }

    #[test]
    fn a_partition_by_its_guid() {
        let b = configure(&[("disk_partition", "3f2504e0-4f89-41d3-9a0c-0305e82c3301")]).unwrap();
        let id = VolumeId { backend: "disk", value: "3F2504E0-4F89-41D3-9A0C-0305E82C3301".into() };
        assert_eq!(b.id(), id);
        assert!(b.id().same(&VolumeId { backend: "disk", value: "3f2504e0-4f89-41d3-9a0c-0305e82c3301".into() }));
        assert_eq!(b.noun(), "disk partition");
        assert_eq!(b.facts(), [("disk_partition", "3F2504E0-4F89-41D3-9A0C-0305E82C3301".to_string())]);
        assert!(b.files().is_empty() && b.paths().is_empty(), "the partition is never the drive's to delete");
        assert!(b.resized().unwrap_err().contains("cannot grow"));
        assert_eq!(b.defaults(), Defaults::default());
        let d = b.as_any().downcast_ref::<Disk>().unwrap();
        *d.rotational.lock().unwrap() = Some(true);
        assert_eq!(b.defaults().fetch_unit, HARD_DISK_FETCH);
        assert!((SETTINGS[0].check)("sdb2").unwrap_err().contains("must be a GUID"));
        assert_eq!(PARTITION_TYPE.to_string(), "1CBECC3D-430E-450E-B7CC-65076847DD58");
        assert_eq!(partition_name("media"), "cachedisk media");
    }

    #[test]
    fn requests_stay_inside_the_partition() {
        let disk = MemStorage::new(64 << 20, 512);
        disk.write_at(0, &[7u8; 4096]).unwrap();
        disk.write_at(48 << 20, &[9u8; 4096]).unwrap();
        let p = Confined::new(disk, 16 << 20, 32 << 20, true).unwrap();
        assert_eq!((p.size(), p.sector_size()), (32 << 20, 512));
        // The partition's first and last sectors land at its own offsets.
        p.write_at(0, &[1u8; 512]).unwrap();
        p.write_at((32 << 20) - 512, &[2u8; 512]).unwrap();
        let mut b = [0u8; 512];
        p.disk.read_at(16 << 20, &mut b).unwrap();
        assert_eq!(b, [1u8; 512]);
        p.disk.read_at((48 << 20) - 512, &mut b).unwrap();
        assert_eq!(b, [2u8; 512]);
        // Nothing reaches beyond it, on either side.
        assert!(p.write_at(32 << 20, &[3u8; 512]).is_err());
        assert!(p.write_at((32 << 20) - 512, &[3u8; 1024]).is_err());
        assert!(p.read_at(u64::MAX - 511, &mut b).is_err());
        assert!(p.trim(0, (32 << 20) + 512).is_err());
        p.disk.read_at(48 << 20, &mut b).unwrap();
        assert_eq!(b, [9u8; 512], "the next partition is untouched");
        p.disk.read_at(0, &mut b).unwrap();
        assert_eq!(b, [7u8; 512]);
        // A partition that does not fit the disk is refused.
        let disk = MemStorage::new(64 << 20, 512);
        assert!(Confined::new(disk, 48 << 20, 32 << 20, true).is_err());
        let disk = MemStorage::new(64 << 20, 4096);
        assert!(Confined::new(disk, 512, 4096, true).is_err());
        // A hard disk's trims are dropped (and still checked).
        let disk = MemStorage::new(64 << 20, 512);
        disk.write_at(1 << 20, &[5u8; 512]).unwrap();
        let p = Confined::new(disk, 1 << 20, 1 << 20, false).unwrap();
        p.trim(0, 4096).unwrap();
        p.read_at(0, &mut b).unwrap();
        assert_eq!(b, [5u8; 512]);
    }
}
