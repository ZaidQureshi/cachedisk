//! The SCSI commands of one direct-access logical unit: what Windows, Linux and libiscsi use of SPC-4
//! and SBC-3.

use crate::device::{BlockDevice, DeviceFailure};
use aligned_buf::AlignedBuf;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;

pub mod status {
    pub const GOOD: u8 = 0x00;
    pub const CHECK_CONDITION: u8 = 0x02;
    pub const BUSY: u8 = 0x08;
    pub const TASK_SET_FULL: u8 = 0x28;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sense {
    pub key: u8,
    pub asc: u8,
    pub ascq: u8,
}

const fn sense(key: u8, asc: u8, ascq: u8) -> Sense {
    Sense { key, asc, ascq }
}

impl Sense {
    pub const NO_SENSE: Sense = sense(0x0, 0x00, 0x00);
    pub const NOT_READY: Sense = sense(0x2, 0x04, 0x00);
    pub const NOT_READY_IN_PROGRESS: Sense = sense(0x2, 0x04, 0x07);
    pub const UNRECOVERED_READ_ERROR: Sense = sense(0x3, 0x11, 0x00);
    pub const WRITE_ERROR: Sense = sense(0x3, 0x0c, 0x00);
    pub const INTERNAL_TARGET_FAILURE: Sense = sense(0x4, 0x44, 0x00);
    pub const PARAMETER_LIST_LENGTH_ERROR: Sense = sense(0x5, 0x1a, 0x00);
    pub const INVALID_OPCODE: Sense = sense(0x5, 0x20, 0x00);
    pub const LBA_OUT_OF_RANGE: Sense = sense(0x5, 0x21, 0x00);
    pub const INVALID_FIELD_IN_CDB: Sense = sense(0x5, 0x24, 0x00);
    pub const LUN_NOT_SUPPORTED: Sense = sense(0x5, 0x25, 0x00);
    pub const INVALID_FIELD_IN_PARAMETER_LIST: Sense = sense(0x5, 0x26, 0x00);
    pub const SAVING_PARAMETERS_NOT_SUPPORTED: Sense = sense(0x5, 0x39, 0x00);
    pub const WRITE_PROTECTED: Sense = sense(0x7, 0x27, 0x00);
    pub const MISCOMPARE_DURING_VERIFY: Sense = sense(0xe, 0x1d, 0x00);
    /// The iSCSI conditions of RFC 7143, 11.4.7.2.
    pub const UNEXPECTED_UNSOLICITED_DATA: Sense = sense(0xb, 0x0c, 0x0c);
    pub const PROTOCOL_SERVICE_CRC_ERROR: Sense = sense(0xb, 0x47, 0x05);

    /// Fixed-format sense data (SPC-4, 4.5.3).
    pub fn fixed(&self) -> [u8; 18] {
        let mut b = [0; 18];
        b[0] = 0x70;
        b[2] = self.key & 0x0f;
        b[7] = 10;
        b[12] = self.asc;
        b[13] = self.ascq;
        b
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub status: u8,
    pub sense: Option<Sense>,
}

impl Outcome {
    pub const GOOD: Outcome = Outcome { status: status::GOOD, sense: None };

    pub fn check(sense: Sense) -> Outcome {
        Outcome { status: status::CHECK_CONDITION, sense: Some(sense) }
    }
}

#[derive(Clone, Debug)]
pub struct Identity {
    pub vendor: String,
    pub product: String,
    pub revision: String,
    pub serial: String,
}

pub struct LogicalUnit {
    dev: Arc<dyn BlockDevice>,
    id: Identity,
    /// The most blocks a READ, WRITE or VERIFY may ask for.
    pub max_transfer_blocks: u32,
    pub optimal_transfer_blocks: u32,
    pub max_unmap_blocks: u32,
    pub max_unmap_descriptors: u32,
    pub stats: CommandStats,
}

/// Counts of the commands a logical unit has been sent, by operation code. They show, for example, whether an
/// initiator sends cache flushes or FUA writes at all.
pub struct CommandStats {
    ops: [AtomicU64; 256],
    fua_writes: AtomicU64,
    not_ready: AtomicU64,
    /// Commands that failed with a medium or hardware error.
    errors: AtomicU64,
}

impl Default for CommandStats {
    fn default() -> Self {
        CommandStats {
            ops: std::array::from_fn(|_| AtomicU64::default()),
            fua_writes: AtomicU64::default(),
            not_ready: AtomicU64::default(),
            errors: AtomicU64::default(),
        }
    }
}

impl CommandStats {
    pub(crate) fn record(&self, cdb: &[u8; 16]) {
        self.ops[cdb[0] as usize].fetch_add(1, Relaxed);
        if matches!(cdb[0], 0x2a | 0xaa | 0x8a) && cdb[1] & 0x08 != 0 {
            self.fua_writes.fetch_add(1, Relaxed);
        }
    }

    /// The counters above zero, such as `WRITE(10) 300, FUA writes 100`.
    pub fn summary(&self) -> String {
        let ops = self.ops.iter().enumerate().map(|(op, n)| (op as u8, "", n));
        let rest = [("FUA writes", &self.fua_writes), ("not ready", &self.not_ready), ("errors", &self.errors)];
        let mut parts = Vec::new();
        for (op, name, n) in ops.chain(rest.map(|(name, n)| (0, name, n))) {
            match (n.load(Relaxed), name) {
                (0, _) => {}
                (n, "") => parts.push(format!("{} {n}", op_name(op))),
                (n, name) => parts.push(format!("{name} {n}")),
            }
        }
        parts.join(", ")
    }
}

fn op_name(op: u8) -> String {
    let name = match op {
        0x00 => "TEST UNIT READY",
        0x03 => "REQUEST SENSE",
        0x08 => "READ(6)",
        0x0a => "WRITE(6)",
        0x12 => "INQUIRY",
        0x15 => "MODE SELECT(6)",
        0x1a => "MODE SENSE(6)",
        0x1b => "START STOP UNIT",
        0x1e => "PREVENT ALLOW MEDIUM REMOVAL",
        0x25 => "READ CAPACITY(10)",
        0x28 => "READ(10)",
        0x2a => "WRITE(10)",
        0x2e => "WRITE AND VERIFY(10)",
        0x2f => "VERIFY(10)",
        0x35 => "SYNCHRONIZE CACHE(10)",
        0x42 => "UNMAP",
        0x55 => "MODE SELECT(10)",
        0x5a => "MODE SENSE(10)",
        0x88 => "READ(16)",
        0x8a => "WRITE(16)",
        0x8e => "WRITE AND VERIFY(16)",
        0x8f => "VERIFY(16)",
        0x91 => "SYNCHRONIZE CACHE(16)",
        0x9e => "SERVICE ACTION IN(16)",
        0xa0 => "REPORT LUNS",
        0xa3 => "MAINTENANCE IN",
        0xa8 => "READ(12)",
        0xaa => "WRITE(12)",
        0xae => "WRITE AND VERIFY(12)",
        0xaf => "VERIFY(12)",
        _ => return format!("opcode {op:#04x}"),
    };
    name.to_string()
}

pub fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

pub fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes(b[..4].try_into().unwrap())
}

pub fn be64(b: &[u8]) -> u64 {
    u64::from_be_bytes(b[..8].try_into().unwrap())
}

/// The printable ASCII of `s`, cut or filled with spaces to N bytes.
fn padded<const N: usize>(s: &str) -> [u8; N] {
    let mut out = [b' '; N];
    for (o, c) in out.iter_mut().zip(s.bytes().filter(|c| (0x20..0x7f).contains(c))) {
        *o = c;
    }
    out
}

/// The fields that READ, WRITE, VERIFY, and WRITE AND VERIFY have in common.
struct Rw {
    lba: u64,
    blocks: u32,
    fua: bool,
    /// RDPROTECT, WRPROTECT or VRPROTECT. We report no protection information, so it must be 0.
    protect: u8,
}

impl Rw {
    fn parse(cdb: &[u8]) -> Rw {
        let (lba, blocks) = match cdb[0] {
            0x08 | 0x0a => {
                // A 21-bit LBA, and 0 means 256 blocks.
                let blocks = if cdb[4] == 0 { 256 } else { cdb[4] as u32 };
                return Rw { lba: be32(cdb) as u64 & 0x1f_ffff, blocks, fua: false, protect: 0 };
            }
            0x28 | 0x2a | 0x2e | 0x2f => (be32(&cdb[2..]) as u64, be16(&cdb[7..]) as u32),
            0xa8 | 0xaa | 0xae | 0xaf => (be32(&cdb[2..]) as u64, be32(&cdb[6..])),
            _ => (be64(&cdb[2..]), be32(&cdb[10..])),
        };
        Rw { lba, blocks, fua: cdb[1] & 0x08 != 0, protect: cdb[1] >> 5 }
    }
}

/// BYTCHK of the VERIFY commands: 0 compares nothing, 1 the whole range, 3 one block with every block.
fn bytchk(cdb: &[u8]) -> u8 {
    (cdb[1] >> 1) & 0x3
}

impl LogicalUnit {
    pub fn new(dev: Arc<dyn BlockDevice>, id: &Identity) -> Self {
        LogicalUnit {
            dev,
            id: id.clone(),
            max_transfer_blocks: 16384,
            optimal_transfer_blocks: 2048,
            max_unmap_blocks: 1 << 20,
            max_unmap_descriptors: 256,
            stats: CommandStats::default(),
        }
    }

    pub fn device(&self) -> &Arc<dyn BlockDevice> {
        &self.dev
    }

    fn block_size(&self) -> usize {
        self.dev.block_size() as usize
    }

    /// The bytes of Data-Out the CDB asks for; `None` for a command that takes none.
    pub fn expected_data_out(&self, cdb: &[u8]) -> Option<usize> {
        let range = || Rw::parse(cdb).blocks as usize * self.block_size();
        match cdb[0] {
            0x0a | 0x2a | 0xaa | 0x8a | 0x2e | 0xae | 0x8e => Some(range()),
            0x2f | 0xaf | 0x8f => match bytchk(cdb) {
                1 => Some(range()),
                3 => Some(self.block_size()),
                _ => None,
            },
            0x42 | 0x55 => Some(be16(&cdb[7..]) as usize),
            0x15 => Some(cdb[4] as usize),
            _ => None,
        }
    }

    /// Runs a command sent to `lun` with the Data-Out in `dout`; `din` becomes the Data-In.
    pub fn execute(&self, lun: Option<u16>, cdb: &[u8; 16], dout: &[u8], din: &mut AlignedBuf) -> Outcome {
        din.clear();
        self.stats.record(cdb);
        match self.dispatch(lun == Some(0), cdb, dout, din) {
            Ok(()) => Outcome::GOOD,
            Err(sense) => {
                din.clear();
                Outcome::check(sense)
            }
        }
    }

    fn dispatch(&self, exists: bool, cdb: &[u8; 16], dout: &[u8], din: &mut AlignedBuf) -> Result<(), Sense> {
        // The reply, and the allocation length that cuts it.
        let (reply, alloc) = match cdb[0] {
            0x03 if cdb[1] & 0x01 != 0 => (vec![0x72, 0, 0, 0, 0, 0, 0, 0], cdb[4] as usize),
            0x03 => (Sense::NO_SENSE.fixed().to_vec(), cdb[4] as usize),
            0xa0 => {
                let alloc = be32(&cdb[6..]) as usize;
                if alloc < 16 {
                    return Err(Sense::INVALID_FIELD_IN_CDB);
                }
                // An 8-byte list: LUN 0.
                (vec![0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], alloc)
            }
            0x12 if !exists => {
                // Peripheral qualifier 3: no logical unit here.
                let mut b = vec![0x7f, 0, 0x06, 0x02, 31];
                b.resize(36, 0);
                (b, be16(&cdb[3..]) as usize)
            }
            _ if !exists => return Err(Sense::LUN_NOT_SUPPORTED),
            0x12 => (self.inquiry(cdb)?, be16(&cdb[3..]) as usize),
            0x1a => (self.mode_sense(cdb)?, cdb[4] as usize),
            0x5a => (self.mode_sense(cdb)?, be16(&cdb[7..]) as usize),
            0x25 => {
                let last = self.dev.num_blocks().saturating_sub(1).min(0xffff_ffff) as u32;
                ([last.to_be_bytes(), self.dev.block_size().to_be_bytes()].concat(), 8)
            }
            0x9e if cdb[1] & 0x1f == 0x10 => (self.read_capacity16(), be32(&cdb[10..]) as usize),
            // TEST UNIT READY, START STOP UNIT, PREVENT ALLOW MEDIUM REMOVAL, and MODE SELECT, which has
            // nothing to change.
            0x00 | 0x1b | 0x1e | 0x15 | 0x55 => return Ok(()),
            0x08 | 0x28 | 0xa8 | 0x88 => return self.read(cdb, din),
            0x0a | 0x2a | 0xaa | 0x8a | 0x2e | 0xae | 0x8e => return self.write(cdb, dout),
            0x2f | 0xaf | 0x8f => return self.verify(cdb, dout),
            0x35 | 0x91 => return self.sync_cache(cdb),
            0x42 => return self.unmap(cdb, dout),
            0x9e | 0xa3 => return Err(Sense::INVALID_FIELD_IN_CDB), // another service action
            _ => return Err(Sense::INVALID_OPCODE),
        };
        din.extend_from_slice(&reply[..alloc.min(reply.len())]);
        Ok(())
    }

    /// Counts and logs a failed device request; returns the sense the device asks for, or `medium`.
    fn failed(&self, e: &io::Error, medium: Sense, what: std::fmt::Arguments<'_>) -> Sense {
        let failure = DeviceFailure::of(e);
        if let Some(DeviceFailure::NotReadyRetry | DeviceFailure::NotReady) = failure {
            // The device reports outages itself; a warning per command would flood the log.
            self.stats.not_ready.fetch_add(1, Relaxed);
            crate::debug!("{} failed (not ready): {}", what, e);
        } else {
            self.stats.errors.fetch_add(1, Relaxed);
            crate::warn!("{} failed: {}", what, e);
        }
        failure.map_or(medium, DeviceFailure::sense)
    }

    /// The LBA and blocks of a READ that needs no error answer and whose Expected Data Transfer Length
    /// `edtl` is exactly its data, so that it may bypass [`LogicalUnit::execute`].
    pub(crate) fn plain_read(&self, lun: Option<u16>, cdb: &[u8; 16], edtl: u32) -> Option<(u64, u32)> {
        if lun != Some(0) || !matches!(cdb[0], 0x08 | 0x28 | 0xa8 | 0x88) {
            return None;
        }
        let rw = self.checked_rw(cdb, false).ok()?;
        let bytes = rw.blocks as u64 * self.block_size() as u64;
        (rw.blocks > 0 && bytes == edtl as u64).then_some((rw.lba, rw.blocks))
    }

    fn check_range(&self, lba: u64, blocks: u64) -> Result<(), Sense> {
        match lba.checked_add(blocks) {
            Some(end) if end <= self.dev.num_blocks() => Ok(()),
            _ => Err(Sense::LBA_OUT_OF_RANGE),
        }
    }

    fn checked_rw(&self, cdb: &[u8], writes: bool) -> Result<Rw, Sense> {
        let rw = Rw::parse(cdb);
        if rw.protect != 0 {
            return Err(Sense::INVALID_FIELD_IN_CDB);
        }
        self.check_range(rw.lba, rw.blocks as u64)?;
        if writes && self.dev.read_only() {
            return Err(Sense::WRITE_PROTECTED);
        }
        if rw.blocks > self.max_transfer_blocks {
            return Err(Sense::INVALID_FIELD_IN_CDB);
        }
        Ok(rw)
    }

    fn read(&self, cdb: &[u8], din: &mut AlignedBuf) -> Result<(), Sense> {
        let Rw { lba, blocks, .. } = self.checked_rw(cdb, false)?;
        if blocks == 0 {
            return Ok(());
        }
        // Not zeroed: the device fills all of it, and a failed read sends none of it.
        din.set_len(blocks as usize * self.block_size());
        self.dev.read(lba, din).map_err(|e| {
            self.failed(&e, Sense::UNRECOVERED_READ_ERROR, format_args!("read of {blocks} blocks at {lba}"))
        })
    }

    /// If the transport delivered less than the CDB asks for, writes the whole blocks received; the
    /// transport reports the rest as a residual overflow (RFC 7143, 11.4.5.1).
    fn write(&self, cdb: &[u8], dout: &[u8]) -> Result<(), Sense> {
        let Rw { lba, blocks, fua, .. } = self.checked_rw(cdb, true)?;
        let bs = self.block_size();
        let blocks = (blocks as usize).min(dout.len() / bs);
        if blocks == 0 {
            return Ok(());
        }
        self.dev
            .write(lba, &dout[..blocks * bs], fua)
            .map_err(|e| self.failed(&e, Sense::WRITE_ERROR, format_args!("write of {blocks} blocks at {lba}")))
    }

    fn verify(&self, cdb: &[u8], dout: &[u8]) -> Result<(), Sense> {
        let Rw { lba, blocks, .. } = self.checked_rw(cdb, false)?;
        let bs = self.block_size();
        let check = bytchk(cdb);
        // As for writes, only the whole blocks received are compared.
        let blocks = match check {
            0 => 0,
            1 => (blocks as usize).min(dout.len() / bs),
            3 if dout.len() < bs => 0,
            3 => blocks as usize,
            _ => return Err(Sense::INVALID_FIELD_IN_CDB),
        };
        if blocks == 0 {
            return Ok(());
        }
        let mut stored = vec![0; blocks * bs];
        self.dev.read(lba, &mut stored).map_err(|e| {
            self.failed(&e, Sense::UNRECOVERED_READ_ERROR, format_args!("verify of {blocks} blocks at {lba}"))
        })?;
        let same = match check {
            1 => stored[..] == dout[..stored.len()],
            _ => stored.chunks_exact(bs).all(|b| b == &dout[..bs]),
        };
        same.then_some(()).ok_or(Sense::MISCOMPARE_DURING_VERIFY)
    }

    fn sync_cache(&self, cdb: &[u8]) -> Result<(), Sense> {
        let (lba, blocks) = match cdb[0] {
            0x35 => (be32(&cdb[2..]) as u64, be16(&cdb[7..]) as u64),
            _ => (be64(&cdb[2..]), be32(&cdb[10..]) as u64),
        };
        self.check_range(lba, blocks)?;
        self.dev.flush().map_err(|e| self.failed(&e, Sense::WRITE_ERROR, format_args!("flush")))
    }

    fn unmap(&self, cdb: &[u8], dout: &[u8]) -> Result<(), Sense> {
        if !self.dev.supports_unmap() {
            return Err(Sense::INVALID_OPCODE);
        }
        if self.dev.read_only() {
            return Err(Sense::WRITE_PROTECTED);
        }
        let len = be16(&cdb[7..]) as usize;
        if len == 0 {
            return Ok(());
        }
        if len < 8 || dout.len() < len {
            return Err(Sense::PARAMETER_LIST_LENGTH_ERROR);
        }
        let list = &dout[8..len];
        let list = &list[..list.len().min(be16(&dout[2..]) as usize)];
        if list.len() / 16 > self.max_unmap_descriptors as usize {
            return Err(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
        }
        let ranges = || list.chunks_exact(16).map(|d| (be64(d), be32(&d[8..]) as u64));
        // Nothing is unmapped unless every range is valid.
        for (lba, blocks) in ranges() {
            self.check_range(lba, blocks)?;
            if blocks > self.max_unmap_blocks as u64 {
                return Err(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
            }
        }
        for (lba, blocks) in ranges().filter(|r| r.1 > 0) {
            self.dev
                .unmap(lba, blocks)
                .map_err(|e| self.failed(&e, Sense::WRITE_ERROR, format_args!("unmap of {blocks} blocks at {lba}")))?;
        }
        Ok(())
    }

    fn read_capacity16(&self) -> Vec<u8> {
        let mut b = vec![0; 32];
        b[..8].copy_from_slice(&self.dev.num_blocks().saturating_sub(1).to_be_bytes());
        b[8..12].copy_from_slice(&self.dev.block_size().to_be_bytes());
        b[13] = self.dev.physical_exponent() & 0x0f;
        // LBPME and LBPRZ.
        b[14] = match (self.dev.supports_unmap(), self.dev.unmap_reads_zero()) {
            (false, _) => 0,
            (true, zeros) => 0x80 | (zeros as u8) << 6,
        };
        b
    }

    fn inquiry(&self, cdb: &[u8]) -> Result<Vec<u8>, Sense> {
        // Byte 1: EVPD in bit 0, the obsolete CMDDT in bit 1.
        match (cdb[1] & 0x03, cdb[2]) {
            (0, 0) => Ok(self.standard_inquiry()),
            (1, page) => self.vital_product_data(page),
            _ => Err(Sense::INVALID_FIELD_IN_CDB),
        }
    }

    fn standard_inquiry(&self) -> Vec<u8> {
        // A fixed disk, SPC-4, HiSup, response data format 2, additional length, CmdQue.
        let mut b = vec![0, 0, 0x06, 0x12, 74 - 5, 0, 0, 0x02];
        b.extend_from_slice(&padded::<8>(&self.id.vendor));
        b.extend_from_slice(&padded::<16>(&self.id.product));
        b.extend_from_slice(&padded::<4>(&self.id.revision));
        b.resize(58, 0);
        // Version descriptors: SAM-5, iSCSI, SPC-4, SBC-3.
        b.extend_from_slice(&[0x00, 0xa0, 0x09, 0x60, 0x04, 0x60, 0x04, 0xc0]);
        b.resize(74, 0);
        b
    }

    fn vital_product_data(&self, page: u8) -> Result<Vec<u8>, Sense> {
        let serial = self.id.serial.as_bytes();
        let unmap = self.dev.supports_unmap();
        let mut b = vec![0, page, 0, 0];
        match page {
            0x00 => b.extend_from_slice(&[0x00, 0x80, 0x83, 0xb0, 0xb1, 0xb2]),
            0x80 => b.extend_from_slice(serial),
            0x83 => {
                // FNV-1a of the serial gives the 60 bits of a locally assigned NAA (type 3).
                let hash = serial
                    .iter()
                    .fold(0xcbf2_9ce4_8422_2325, |h: u64, &c| (h ^ c as u64).wrapping_mul(0x0000_0100_0000_01b3));
                b.extend_from_slice(&[0x01, 0x03, 0x00, 0x08]);
                b.extend_from_slice(&(3 << 60 | hash & (u64::MAX >> 4)).to_be_bytes());
                b.extend_from_slice(&[0x02, 0x01, 0x00, (8 + serial.len()) as u8]);
                b.extend_from_slice(&padded::<8>(&self.id.vendor));
                b.extend_from_slice(serial);
                b.extend_from_slice(&[0x51, 0x94, 0x00, 0x04, 0, 0, 0, 1]);
                b[2] = ((b.len() - 4) >> 8) as u8;
            }
            0xb0 => {
                b.resize(64, 0);
                let granularity = 1u32 << self.dev.physical_exponent();
                b[6..8].copy_from_slice(&(granularity as u16).to_be_bytes());
                b[8..12].copy_from_slice(&self.max_transfer_blocks.to_be_bytes());
                b[12..16].copy_from_slice(&self.optimal_transfer_blocks.to_be_bytes());
                if unmap {
                    b[20..24].copy_from_slice(&self.max_unmap_blocks.to_be_bytes());
                    b[24..28].copy_from_slice(&self.max_unmap_descriptors.to_be_bytes());
                    b[28..32].copy_from_slice(&self.dev.optimal_unmap_blocks().max(1).to_be_bytes());
                    b[32] = 0x80; // UGAVALID: granules start at LBA 0
                }
            }
            0xb1 => {
                b.resize(64, 0);
                b[5] = 1; // non-rotating medium
            }
            0xb2 if unmap => {
                // LBPU, LBPRZ, and thin provisioned.
                b.extend_from_slice(&[0, 0x80 | (self.dev.unmap_reads_zero() as u8) << 2, 0x02, 0]);
            }
            0xb2 => b.resize(8, 0),
            _ => return Err(Sense::INVALID_FIELD_IN_CDB),
        }
        b[3] = (b.len() - 4) as u8;
        Ok(b)
    }

    /// MODE SENSE(6) and (10): a header, a block descriptor unless DBD is set, and the pages.
    fn mode_sense(&self, cdb: &[u8]) -> Result<Vec<u8>, Sense> {
        const PAGES: [&[u8]; 3] = [
            // Caching, with WCE: writes are cached until SYNCHRONIZE CACHE.
            &[0x08, 0x12, 0x04, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            // Control: unrestricted reordering, unlimited busy timeout.
            &[0x0a, 0x0a, 0, 0x10, 0, 0, 0, 0, 0xff, 0xff, 0, 0],
            // Informational exceptions.
            &[0x1c, 0x0a, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        ];
        // Page control: 0 current, 1 changeable, 2 default, 3 saved values.
        let (control, page) = (cdb[2] >> 6, cdb[2] & 0x3f);
        if control == 3 {
            return Err(Sense::SAVING_PARAMETERS_NOT_SUPPORTED);
        }
        if !(cdb[3] == 0 || page == 0x3f && cdb[3] == 0xff) {
            return Err(Sense::INVALID_FIELD_IN_CDB);
        }

        let ten = cdb[0] == 0x5a;
        let header = if ten { 8 } else { 4 };
        let mut b = vec![0; header];
        // DPOFUA, and WP.
        b[header / 4 + 1] = 0x10 | (self.dev.read_only() as u8) << 7;
        if cdb[1] & 0x08 == 0 {
            let (blocks, bs) = (self.dev.num_blocks(), self.dev.block_size().to_be_bytes());
            if ten && cdb[1] & 0x10 != 0 {
                b[4] = 0x01; // LONGLBA, as LLBAA allows
                b.extend_from_slice(&blocks.to_be_bytes());
                b.extend_from_slice(&[0; 4]);
                b.extend_from_slice(&bs);
            } else {
                let most = if ten { 0xffff_ffff } else { 0xff_ffff };
                b.extend_from_slice(&(blocks.min(most) as u32).to_be_bytes());
                b.push(0);
                b.extend_from_slice(&bs[1..]);
            }
            b[header - 1] = (b.len() - header) as u8;
        }

        let before = b.len();
        for p in PAGES.iter().filter(|p| page == 0x3f || page == p[0]) {
            b.extend_from_slice(&p[..2]);
            // Nothing is changeable.
            b.extend(p[2..].iter().map(|v| if control == 1 { 0 } else { *v }));
        }
        if b.len() == before {
            return Err(Sense::INVALID_FIELD_IN_CDB);
        }
        if ten {
            b[1] = (b.len() - 2) as u8;
        } else {
            b[0] = (b.len() - 1) as u8;
        }
        Ok(b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::Mutex;

    struct Mem {
        data: Mutex<Vec<u8>>,
    }

    impl BlockDevice for Mem {
        fn block_size(&self) -> u32 {
            512
        }
        fn physical_exponent(&self) -> u8 {
            3
        }
        fn num_blocks(&self) -> u64 {
            (self.data.lock().unwrap().len() / 512) as u64
        }
        fn read(&self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
            let d = self.data.lock().unwrap();
            let o = lba as usize * 512;
            buf.copy_from_slice(&d[o..o + buf.len()]);
            Ok(())
        }
        fn write(&self, lba: u64, buf: &[u8], _fua: bool) -> io::Result<()> {
            let mut d = self.data.lock().unwrap();
            let o = lba as usize * 512;
            d[o..o + buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&self) -> io::Result<()> {
            Ok(())
        }
        fn unmap(&self, lba: u64, blocks: u64) -> io::Result<()> {
            let mut d = self.data.lock().unwrap();
            let o = lba as usize * 512;
            d[o..o + blocks as usize * 512].fill(0);
            Ok(())
        }
        fn unmap_reads_zero(&self) -> bool {
            true
        }
        fn optimal_unmap_blocks(&self) -> u32 {
            128
        }
    }

    fn lu(blocks: usize) -> LogicalUnit {
        let dev = Arc::new(Mem { data: Mutex::new(vec![0; blocks * 512]) });
        LogicalUnit::new(
            dev,
            &Identity {
                vendor: "NASDISK".into(),
                product: "test".into(),
                revision: "0001".into(),
                serial: "TEST0001".into(),
            },
        )
    }

    fn cdb(bytes: &[u8]) -> [u8; 16] {
        let mut c = [0u8; 16];
        c[..bytes.len()].copy_from_slice(bytes);
        c
    }

    #[test]
    fn inquiry_standard() {
        let lu = lu(64);
        let mut din = AlignedBuf::new();
        let o = lu.execute(Some(0), &cdb(&[0x12, 0, 0, 0, 255, 0]), &[], &mut din);
        assert_eq!(o, Outcome::GOOD);
        assert_eq!(din.len(), 74);
        assert_eq!(&din[8..15], b"NASDISK");
        assert_eq!(din[7] & 0x02, 0x02);
    }

    #[test]
    fn inquiry_vpd_pages() {
        let lu = lu(64);
        let mut din = AlignedBuf::new();
        for page in [0x00u8, 0x80, 0x83, 0xb0, 0xb1, 0xb2] {
            let o = lu.execute(Some(0), &cdb(&[0x12, 1, page, 0, 255, 0]), &[], &mut din);
            assert_eq!(o, Outcome::GOOD, "page {page:#x}");
            assert_eq!(din[1], page);
            let len = u16::from_be_bytes([din[2], din[3]]) as usize;
            assert_eq!(din.len(), len + 4, "page {page:#x}");
        }
        let o = lu.execute(Some(0), &cdb(&[0x12, 1, 0x89, 0, 255, 0]), &[], &mut din);
        assert_eq!(o, Outcome::check(Sense::INVALID_FIELD_IN_CDB));
    }

    #[test]
    fn block_limits_report_the_unmap_granularity() {
        let lu = lu(64);
        let mut din = AlignedBuf::new();
        assert_eq!(lu.execute(Some(0), &cdb(&[0x12, 1, 0xb0, 0, 255, 0]), &[], &mut din), Outcome::GOOD);
        let be32 = |at: usize| u32::from_be_bytes(din[at..at + 4].try_into().unwrap());
        // Optimal transfer length granularity: the physical block.
        assert_eq!(u16::from_be_bytes([din[6], din[7]]), 8);
        // The device's optimal unmap granularity, valid and aligned to LBA 0.
        assert_eq!(be32(28), 128);
        assert_eq!(be32(32), 0x8000_0000);
    }

    #[test]
    fn read_capacity() {
        let lu = lu(64);
        let mut din = AlignedBuf::new();
        lu.execute(Some(0), &cdb(&[0x25]), &[], &mut din);
        assert_eq!(din[..], [0, 0, 0, 63, 0, 0, 2, 0]);
        lu.execute(Some(0), &cdb(&[0x9e, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 32]), &[], &mut din);
        assert_eq!(din.len(), 32);
        assert_eq!(din[7], 63);
        assert_eq!(din[13], 3);
        assert_eq!(din[14], 0xc0);
    }

    #[test]
    fn write_read_unmap() {
        let lu = lu(64);
        let mut din = AlignedBuf::new();
        let data = vec![0xabu8; 1024];
        let w = cdb(&[0x2a, 0, 0, 0, 0, 4, 0, 0, 2, 0]);
        assert_eq!(lu.expected_data_out(&w), Some(1024));
        assert_eq!(lu.execute(Some(0), &w, &data, &mut din), Outcome::GOOD);
        let r = cdb(&[0x88, 0, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 2, 0, 0]);
        assert_eq!(lu.execute(Some(0), &r, &[], &mut din), Outcome::GOOD);
        assert_eq!(din[..], data[..]);
        // UNMAP one block at LBA 4.
        let mut param = vec![0u8; 24];
        param[1] = 22;
        param[3] = 16;
        param[15] = 4;
        param[19] = 1;
        let u = cdb(&[0x42, 0, 0, 0, 0, 0, 0, 0, 24, 0]);
        assert_eq!(lu.execute(Some(0), &u, &param, &mut din), Outcome::GOOD);
        assert_eq!(lu.execute(Some(0), &r, &[], &mut din), Outcome::GOOD);
        assert!(din[..512].iter().all(|&b| b == 0));
        assert!(din[512..].iter().all(|&b| b == 0xab));
    }

    #[test]
    fn out_of_range() {
        let lu = lu(64);
        let mut din = AlignedBuf::new();
        let r = cdb(&[0x28, 0, 0, 0, 0, 63, 0, 0, 2, 0]);
        assert_eq!(lu.execute(Some(0), &r, &[], &mut din), Outcome::check(Sense::LBA_OUT_OF_RANGE));
    }

    #[test]
    fn mode_sense_caching() {
        let lu = lu(64);
        let mut din = AlignedBuf::new();
        let o = lu.execute(Some(0), &cdb(&[0x5a, 0x08, 0x08, 0, 0, 0, 0, 0, 255, 0]), &[], &mut din);
        assert_eq!(o, Outcome::GOOD);
        assert_eq!(din[3], 0x10);
        assert_eq!(din[8], 0x08);
        assert_eq!(din[10] & 0x04, 0x04);
        let o = lu.execute(Some(0), &cdb(&[0x1a, 0, 0x3f, 0, 255, 0]), &[], &mut din);
        assert_eq!(o, Outcome::GOOD);
        assert_eq!(din[0] as usize, din.len() - 1);
    }

    /// A device whose every request fails with `fail`.
    struct Failing(Option<DeviceFailure>);

    impl BlockDevice for Failing {
        fn block_size(&self) -> u32 {
            512
        }
        fn num_blocks(&self) -> u64 {
            64
        }
        fn read(&self, _: u64, _: &mut [u8]) -> io::Result<()> {
            Err(self.err())
        }
        fn write(&self, _: u64, _: &[u8], _: bool) -> io::Result<()> {
            Err(self.err())
        }
        fn flush(&self) -> io::Result<()> {
            Err(self.err())
        }
        fn unmap(&self, _: u64, _: u64) -> io::Result<()> {
            Err(self.err())
        }
    }

    impl Failing {
        fn err(&self) -> io::Error {
            match self.0 {
                Some(f) => f.error("the NAS is not reachable"),
                None => io::Error::other("bad block"),
            }
        }
    }

    #[test]
    fn device_failures_report_their_own_sense_data() {
        let ident = Identity {
            vendor: "NASDISK".into(),
            product: "test".into(),
            revision: "0001".into(),
            serial: "TEST0001".into(),
        };
        let unmap_list = {
            let mut p = vec![0u8; 24];
            p[1] = 22;
            p[3] = 16;
            p[8..16].copy_from_slice(&0u64.to_be_bytes());
            p[16..20].copy_from_slice(&8u32.to_be_bytes());
            p
        };
        let cases = [
            (None, None),
            (Some(DeviceFailure::NotReadyRetry), Some(Sense::NOT_READY_IN_PROGRESS)),
            (Some(DeviceFailure::NotReady), Some(Sense::NOT_READY)),
            (Some(DeviceFailure::Hardware), Some(Sense::INTERNAL_TARGET_FAILURE)),
        ];
        for (failure, want) in cases {
            let lu = LogicalUnit::new(Arc::new(Failing(failure)), &ident);
            let block = [0u8; 512];
            let commands: [(&[u8], &[u8], Sense); 5] = [
                (&[0x28, 0, 0, 0, 0, 0, 0, 0, 1, 0], &[], Sense::UNRECOVERED_READ_ERROR),
                (&[0x2a, 0, 0, 0, 0, 0, 0, 0, 1, 0], &block, Sense::WRITE_ERROR),
                (&[0x2f, 0x02, 0, 0, 0, 0, 0, 0, 1, 0], &block, Sense::UNRECOVERED_READ_ERROR),
                (&[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], &[], Sense::WRITE_ERROR),
                (&[0x42, 0, 0, 0, 0, 0, 0, 0, 24, 0], &unmap_list, Sense::WRITE_ERROR),
            ];
            for (c, dout, medium) in commands {
                let mut din = AlignedBuf::new();
                let o = lu.execute(Some(0), &cdb(c), dout, &mut din);
                assert_eq!(o, Outcome::check(want.unwrap_or(medium)), "{failure:?}, opcode {:#04x}", c[0]);
            }
            let summary = lu.stats.summary();
            match failure {
                Some(DeviceFailure::NotReadyRetry | DeviceFailure::NotReady) => {
                    assert!(summary.contains("not ready 5") && !summary.contains("errors"), "{summary}")
                }
                _ => assert!(summary.contains("errors 5") && !summary.contains("not ready"), "{summary}"),
            }
        }
        let e = DeviceFailure::NotReady.error("away");
        assert_eq!(DeviceFailure::of(&e), Some(DeviceFailure::NotReady));
        assert_eq!(e.to_string(), "away");
        assert_eq!(DeviceFailure::of(&io::Error::other("x")), None);
    }

    #[test]
    fn command_stats_count_flushes_and_fua_writes() {
        let lu = lu(64);
        let mut din = AlignedBuf::new();
        assert_eq!(lu.stats.summary(), "");
        let data = vec![0u8; 512];
        // WRITE(10) with FUA, a plain WRITE(10), and SYNCHRONIZE CACHE(10).
        lu.execute(Some(0), &cdb(&[0x2a, 0x08, 0, 0, 0, 1, 0, 0, 1, 0]), &data, &mut din);
        lu.execute(Some(0), &cdb(&[0x2a, 0, 0, 0, 0, 2, 0, 0, 1, 0]), &data, &mut din);
        lu.execute(Some(0), &cdb(&[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0]), &[], &mut din);
        lu.execute(Some(0), &cdb(&[0xc1]), &[], &mut din);
        assert_eq!(lu.stats.summary(), "WRITE(10) 2, SYNCHRONIZE CACHE(10) 1, opcode 0xc1 1, FUA writes 1");
    }

    #[test]
    fn other_lun() {
        let lu = lu(64);
        let mut din = AlignedBuf::new();
        assert_eq!(lu.execute(Some(1), &cdb(&[0x12, 0, 0, 0, 36, 0]), &[], &mut din), Outcome::GOOD);
        assert_eq!(din[0], 0x7f);
        assert_eq!(lu.execute(Some(1), &cdb(&[0x00]), &[], &mut din), Outcome::check(Sense::LUN_NOT_SUPPORTED));
    }
}
