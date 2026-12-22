//! The `file` backend: the volume is a file, or on Linux and macOS a
//! device's path. The tests use it, and it is the smallest backend there
//! is: a worked example for writing another.
//!
//! ```text
//! backend = file              # optional: nas_path says so
//! nas_path = /srv/cachedisk/volume.img
//! nas_sector = 4096           # its sector size (default 4096)
//! ```

use super::{any_value, Backend, BackendKind, OpenOptions, Setting, Settings, VolumeId};
use crate::admin::fmt_size;
use crate::lock::{self, Lock};
use cachedisk_engine::{FileStorage, Storage};
use std::any::Any;
use std::path::PathBuf;
use std::sync::Arc;

pub(crate) struct Kind;

pub(crate) static KIND: Kind = Kind;

static SETTINGS: [Setting; 2] = [
    Setting {
        key: "nas_path",
        about: "the file (or on Linux and macOS a device) that holds the volume",
        needed: true,
        path: true,
        check: any_value,
    },
    Setting {
        key: "nas_sector",
        about: "its sector size: 512, 1024, 2048 or 4096 (default 4096)",
        needed: false,
        path: false,
        check: |v| sector(v).map(|_| ()),
    },
];

fn sector(v: &str) -> Result<u32, String> {
    let s: u32 = v.parse().map_err(|_| "nas_sector must be a number".to_string())?;
    if !s.is_power_of_two() || !(512..=4096).contains(&s) {
        return Err("nas_sector must be 512, 1024, 2048 or 4096".into());
    }
    Ok(s)
}

impl BackendKind for Kind {
    fn name(&self) -> &'static str {
        "file"
    }

    fn title(&self) -> &'static str {
        "File"
    }

    fn about(&self) -> &'static str {
        "A file, or on Linux and macOS a device, holds the volume: for tests, and for any disk the system \
         already shows"
    }

    fn settings(&self) -> &'static [Setting] {
        &SETTINGS
    }

    fn configure(&self, s: &Settings) -> Result<Arc<dyn Backend>, String> {
        let path = s.path("nas_path").ok_or("set nas_path")?;
        let sector = s.get("nas_sector").map(sector).transpose()?.unwrap_or(4096);
        Ok(Arc::new(File { path, sector }))
    }
}

/// A drive's volume in a file.
#[derive(Debug)]
pub(crate) struct File {
    pub path: PathBuf,
    pub sector: u32,
}

impl Backend for File {
    fn kind(&self) -> &'static dyn BackendKind {
        &KIND
    }

    fn id(&self) -> VolumeId {
        VolumeId { backend: KIND.name(), value: self.path.to_string_lossy().into_owned() }
    }

    fn noun(&self) -> &'static str {
        // As before there were backends: the tests read these messages.
        "NAS volume"
    }

    fn place(&self) -> &'static str {
        "NAS"
    }

    fn open(&self, _: OpenOptions) -> Result<(Arc<dyn Storage>, String), String> {
        let f = FileStorage::open(&self.path, self.sector)
            .map_err(|e| format!("cannot open {}: {e}", self.path.display()))?;
        let desc = format!("{} ({}, {}-byte sectors)", self.path.display(), fmt_size(f.size()), self.sector);
        Ok((Arc::new(f), desc))
    }

    fn lock(&self) -> Result<Lock, String> {
        lock::lock_path(&self.path, &format!("the NAS volume {}", self.path.display()))
    }

    fn paths(&self) -> Vec<PathBuf> {
        vec![self.path.clone()]
    }

    fn facts(&self) -> Vec<(&'static str, String)> {
        vec![("nas_path", self.path.to_string_lossy().into_owned())]
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names::Names;
    use cachedisk_engine::IoMode;
    use std::collections::BTreeMap;
    use std::path::Path;

    fn configure(values: &[(&'static str, &str)]) -> Result<Arc<dyn Backend>, String> {
        let values: BTreeMap<_, _> = values.iter().map(|(k, v)| (*k, v.to_string())).collect();
        KIND.configure(&Settings::new(values, Path::new("/etc/cachedisk"), Names::Cachedisk, IoMode::Overlapped))
    }

    #[test]
    fn a_file_and_its_sector_size() {
        let b = configure(&[("nas_path", "vol.img")]).unwrap();
        let f = b.as_any().downcast_ref::<File>().unwrap();
        let vol = Path::new("/etc/cachedisk").join("vol.img");
        assert_eq!((f.path.as_path(), f.sector), (vol.as_path(), 4096));
        assert_eq!(b.id(), VolumeId { backend: "file", value: vol.to_string_lossy().into_owned() });
        assert_eq!(b.paths(), [vol]);
        assert!(b.files().is_empty(), "the volume is never the drive's to delete");
        let b = configure(&[("nas_path", "/v"), ("nas_sector", "512")]).unwrap();
        assert_eq!(b.as_any().downcast_ref::<File>().unwrap().sector, 512);
        for bad in ["0", "513", "8192", "x"] {
            assert!((SETTINGS[1].check)(bad).is_err(), "{bad}");
        }
        assert_eq!((SETTINGS[1].check)("x").unwrap_err(), "nas_sector must be a number");
    }

    #[test]
    fn opens_and_locks_the_file() {
        let p = std::env::temp_dir().join(format!("cachedisk-file-backend-{}", std::process::id()));
        std::fs::write(&p, vec![0u8; 1 << 20]).unwrap();
        let b = configure(&[("nas_path", &p.display().to_string()), ("nas_sector", "512")]).unwrap();
        let (s, desc) = b.open(OpenOptions::default()).unwrap();
        assert_eq!((s.size(), s.sector_size()), (1 << 20, 512));
        assert!(desc.ends_with("(1.0 MiB, 512-byte sectors)"), "{desc}");
        let held = b.lock().unwrap();
        assert!(b.lock().err().unwrap().contains("is in use by another cachedisk process"));
        drop(held);
        let (dev, _) = b.device(Some(&[1; 16])).unwrap();
        assert_eq!(dev.open().unwrap().size(), 1 << 20);
        drop((s, dev));
        std::fs::remove_file(&p).unwrap();
    }
}
