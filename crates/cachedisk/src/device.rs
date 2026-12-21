//! The cache engine as the iSCSI target's block device: a 512e disk with
//! 4 KiB physical sectors, and the unmap granule of the drive's backend
//! (64 KiB for a NAS volume). Reads that are wholly
//! in the read cache can be served by the target itself, straight from the
//! cache file ([`DirectRead`], with `direct_reads = yes`).

use cachedisk_engine::{fault_of, Engine, Fault, HitEnd, HitPiece, HitPlan};
use iscsi_target::{BlockDevice, DeviceFailure, DirectRead, Piece, ReadEnd, Ticket};
use std::cell::RefCell;
use std::fs::File;
use std::io;
use std::sync::Arc;

const LOGICAL: u64 = 512;

/// The engine, and the volume's unmap granule in bytes (the backend's
/// [`crate::backend::Defaults::trim_granule`]): a NAS volume's block size
/// (the zvol's volblocksize), where a TRIM of whole blocks frees them on the
/// NAS and a TRIM of part of one only zeroes it.
pub struct EngineDevice(pub Arc<Engine>, pub u32);

/// Gives an engine fault the sense data the initiator should see: NOT
/// READY while the NAS is away (Windows retries), NOT READY that it does
/// not retry once the NAS has been away long or is fenced, HARDWARE ERROR
/// when the cache device failed.
fn sense(r: io::Result<()>) -> io::Result<()> {
    r.map_err(|e| match fault_of(&e) {
        Some(Fault::NasWaiting) => DeviceFailure::NotReadyRetry.error(e.to_string()),
        Some(Fault::NasDown) => DeviceFailure::NotReady.error(e.to_string()),
        Some(Fault::CacheDevice) => DeviceFailure::Hardware.error(e.to_string()),
        None => e,
    })
}

impl BlockDevice for EngineDevice {
    fn block_size(&self) -> u32 {
        LOGICAL as u32
    }

    fn physical_exponent(&self) -> u8 {
        3
    }

    fn num_blocks(&self) -> u64 {
        self.0.virtual_size() / LOGICAL
    }

    fn read(&self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        sense(self.0.read(lba * LOGICAL, buf))
    }

    fn write(&self, lba: u64, buf: &[u8], fua: bool) -> io::Result<()> {
        sense(self.0.write(lba * LOGICAL, buf, fua))
    }

    fn flush(&self) -> io::Result<()> {
        sense(self.0.flush())
    }

    fn unmap(&self, lba: u64, blocks: u64) -> io::Result<()> {
        sense(self.0.unmap(lba * LOGICAL, blocks * LOGICAL))
    }

    fn optimal_unmap_blocks(&self) -> u32 {
        (u64::from(self.1) / LOGICAL).max(1) as u32
    }

    fn direct(&self) -> Option<&dyn DirectRead> {
        Some(self)
    }
}

impl DirectRead for EngineDevice {
    fn open(&self) -> io::Result<File> {
        self.0.cache_reader().unwrap_or_else(|| {
            Err(io::Error::new(io::ErrorKind::Unsupported, "the cache device cannot be read directly"))
        })
    }

    fn plan(&self, lba: u64, blocks: u32, pieces: &mut Vec<Piece>) -> Option<Ticket> {
        thread_local! {
            static HITS: RefCell<Vec<HitPiece>> = const { RefCell::new(Vec::new()) };
        }
        pieces.clear();
        HITS.with(|hits| {
            let hits = &mut *hits.borrow_mut();
            let plan = self.0.plan_hits(lba * LOGICAL, u64::from(blocks) * LOGICAL, hits)?;
            pieces.extend(hits.iter().map(|h| Piece { file_off: h.dev_off, at: h.at, len: h.len }));
            Some(Ticket(Box::new(plan)))
        })
    }

    fn finish(&self, ticket: Ticket, end: ReadEnd) {
        let Ok(plan) = ticket.0.downcast::<HitPlan>() else {
            unreachable!("a ticket that plan did not hand out");
        };
        let end = match end {
            ReadEnd::Read => HitEnd::Read,
            ReadEnd::Failed(e) => HitEnd::Failed(e),
            ReadEnd::Dropped => HitEnd::Dropped,
        };
        self.0.finish_hits(*plan, end);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cachedisk_engine::fault_error;

    #[test]
    fn engine_faults_become_sense_data() {
        let cases = [
            (Fault::NasWaiting, DeviceFailure::NotReadyRetry),
            (Fault::NasDown, DeviceFailure::NotReady),
            (Fault::CacheDevice, DeviceFailure::Hardware),
        ];
        for (fault, failure) in cases {
            let e = sense(Err(fault_error(fault, "x"))).unwrap_err();
            assert_eq!(DeviceFailure::of(&e), Some(failure));
        }
        let e = sense(Err(io::Error::other("bad block"))).unwrap_err();
        assert_eq!(DeviceFailure::of(&e), None);
        assert_eq!(e.to_string(), "bad block");
    }
}
