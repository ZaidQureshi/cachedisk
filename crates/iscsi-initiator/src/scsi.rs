//! SCSI block commands (SPC-6, SBC-4) over a [`Session`], and a [`Disk`]
//! that splits large requests into what the target accepts.
//!
//! Every command goes through [`run`], which retries what a disk expects an
//! initiator to retry: unit attentions (the first command of a new session
//! gets one), BUSY and TASK SET FULL, a logical unit that is becoming
//! ready, and an aborted command. All the commands here are idempotent, so
//! a retry never changes what the disk ends up holding.

use crate::session::{CommandError, Completion, Dir, Session};
use iscsi_target::scsi::{be16, be32, be64};
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// How long [`run`] keeps retrying a command.
pub const RETRY_FOR: Duration = Duration::from_secs(5);

/// The most bytes of one READ or WRITE.
pub const MAX_IO: usize = 8 << 20;

const DEFAULT_IO: usize = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sense {
    pub key: u8,
    pub asc: u8,
    pub ascq: u8,
}

impl Sense {
    pub const NONE: Sense = Sense { key: 0, asc: 0, ascq: 0 };

    /// From sense data in fixed (70h, 71h) or descriptor (72h, 73h) format.
    pub fn parse(s: &[u8]) -> Option<Sense> {
        let (key, asc, ascq) = match (s.first()? & 0x7f, s.len()) {
            (0x70 | 0x71, 14..) => (s[2], s[12], s[13]),
            (0x70 | 0x71, 3..) => (s[2], 0, 0),
            (0x72 | 0x73, 4..) => (s[1], s[2], s[3]),
            _ => return None,
        };
        Some(Sense { key: key & 0x0f, asc, ascq })
    }

    pub fn describe(&self) -> &'static str {
        match (self.key, self.asc, self.ascq) {
            (0x2, 0x04, 0x01) => "the logical unit is becoming ready",
            (0x2, 0x04, 0x0a..=0x0c) => "the target port is changing state",
            (0x2, 0x04, _) => "the logical unit is not ready",
            (0x2, 0x3a, _) => "no medium",
            (0x2, _, _) => "not ready",
            (0x3, 0x11, _) => "unrecovered read error",
            (0x3, 0x0c, _) => "write error",
            (0x3, _, _) => "medium error",
            (0x4, _, _) => "hardware error",
            (0x5, 0x20, 0x00) => "the target does not know this command",
            (0x5, 0x21, 0x00) => "LBA out of range",
            (0x5, 0x24, 0x00) => "invalid field in the command",
            (0x5, 0x25, 0x00) => "no such logical unit",
            (0x5, 0x26, _) => "invalid field in the parameter list",
            (0x5, 0x1a, 0x00) => "parameter list length error",
            (0x5, _, _) => "illegal request",
            (0x6, 0x28, _) => "the medium may have changed",
            (0x6, 0x29, _) => "power on, reset or a new session",
            (0x6, 0x2a, 0x09) => "the capacity changed",
            (0x6, 0x2a, _) => "parameters changed",
            (0x6, 0x2f, _) => "commands were cleared by another initiator",
            (0x6, 0x3f, _) => "the target's operating conditions changed",
            (0x6, _, _) => "unit attention",
            (0x7, 0x27, 0x07) => "the NAS has no space left for this volume",
            (0x7, 0x27, _) => "the volume is write protected",
            (0x7, _, _) => "data protect",
            (0xb, _, _) => "the target aborted the command",
            (0xd, _, _) => "volume overflow",
            (0xe, _, _) => "miscompare",
            _ => "see SPC-6, 4.4",
        }
    }
}

impl fmt::Display for Sense {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:x}/{:02x}/{:02x} ({})", self.key, self.asc, self.ascq, self.describe())
    }
}

#[derive(Clone, Debug)]
pub enum ScsiError {
    Transport(CommandError),
    /// CHECK CONDITION; [`Sense::NONE`] if the target sent no sense.
    Check(Sense),
    /// Another SCSI status, such as BUSY after the retries.
    Status(u8),
    /// The iSCSI response was not "command completed at target".
    Response(u8),
    /// The target moved less data than asked for.
    Short {
        wanted: usize,
        residual: i64,
    },
    Invalid(String),
}

impl fmt::Display for ScsiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(e) => e.fmt(f),
            Self::Check(s) => write!(f, "CHECK CONDITION {s}"),
            Self::Status(s) => write!(f, "SCSI status {s:#04x} ({})", status_name(*s)),
            Self::Response(r) => write!(f, "iSCSI response {r:#04x}: the target could not run the command"),
            Self::Short { wanted, residual } => {
                write!(f, "the target moved {residual} bytes fewer than the {wanted} asked for")
            }
            Self::Invalid(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ScsiError {}

impl ScsiError {
    pub fn is_unit_attention(&self) -> bool {
        matches!(self, Self::Check(Sense { key: 0x6, .. }))
    }

    /// `NotConnected`: log in again. `TimedOut`: no answer, busy or not ready; try again later.
    /// `InvalidInput`: the request was wrong. `PermissionDenied`: the volume is write protected.
    pub fn kind(&self) -> io::ErrorKind {
        match self {
            Self::Transport(CommandError::Closed(_)) => io::ErrorKind::NotConnected,
            Self::Transport(CommandError::TimedOut(_)) => io::ErrorKind::TimedOut,
            Self::Check(Sense { key: 0x2, .. }) | Self::Status(0x08 | 0x28) => io::ErrorKind::TimedOut,
            Self::Check(Sense { key: 0x5, .. }) | Self::Invalid(_) => io::ErrorKind::InvalidInput,
            Self::Check(Sense { key: 0x7, asc: 0x27, ascq: 0x07 }) => io::ErrorKind::Other,
            Self::Check(Sense { key: 0x7, .. }) => io::ErrorKind::PermissionDenied,
            _ => io::ErrorKind::Other,
        }
    }
}

impl From<ScsiError> for io::Error {
    fn from(e: ScsiError) -> io::Error {
        io::Error::new(e.kind(), e)
    }
}

fn status_name(s: u8) -> &'static str {
    match s {
        0x02 => "CHECK CONDITION",
        0x04 => "CONDITION MET",
        0x08 => "BUSY",
        0x18 => "RESERVATION CONFLICT",
        0x28 => "TASK SET FULL",
        0x30 => "ACA ACTIVE",
        0x40 => "TASK ABORTED",
        _ => "unexpected",
    }
}

/// Turns a completion that is not a success into an error.
pub fn check(r: Result<Completion, CommandError>) -> Result<Completion, ScsiError> {
    let c = r.map_err(ScsiError::Transport)?;
    match (c.response, c.status) {
        (0, 0x00 | 0x04) => Ok(c),
        (0, 0x02) => Err(ScsiError::Check(Sense::parse(&c.sense).unwrap_or(Sense::NONE))),
        (0, s) => Err(ScsiError::Status(s)),
        (r, _) => Err(ScsiError::Response(r)),
    }
}

/// Runs a command, with `dir` making its direction and data for each try. Retries unit attentions (every
/// new session starts with one), aborted commands, and a target that is busy or becoming ready. Only for
/// idempotent commands, as all of this module are.
pub fn run(s: &Session, cdb: &[u8], dir: impl Fn() -> Dir) -> Result<Completion, ScsiError> {
    let started = Instant::now();
    let (mut attentions, mut aborts) = (0, 0);
    let mut backoff = Duration::from_millis(10);
    loop {
        let r = check(s.command(cdb, dir()));
        let wait = match &r {
            Err(ScsiError::Check(Sense { key: 0x6, .. })) if attentions < 8 => {
                attentions += 1;
                Duration::ZERO
            }
            Err(ScsiError::Check(Sense { key: 0xb, .. })) if aborts < 3 => {
                aborts += 1;
                backoff
            }
            Err(ScsiError::Check(Sense { key: 0x2, asc: 0x04, ascq: 0x01 | 0x0a..=0x0c })) => backoff,
            Err(ScsiError::Status(0x08 | 0x28)) => backoff,
            _ => return r,
        };
        if started.elapsed() + wait > RETRY_FOR {
            return r;
        }
        if !wait.is_zero() {
            thread::sleep(wait);
            backoff = (backoff * 2).min(Duration::from_secs(1));
        }
    }
}

/// Runs a command for up to `len` bytes of Data-In, and returns those the target sent.
fn fetch(s: &Session, cdb: &[u8], len: usize) -> Result<Vec<u8>, ScsiError> {
    let mut c = run(s, cdb, || Dir::Read(len))?;
    if c.residual > 0 {
        c.data.truncate(c.data.len().saturating_sub(c.residual as usize));
    }
    Ok(c.data)
}

/// Fails if `d` has fewer than `needed` bytes of the `wanted`.
fn at_least(needed: usize, wanted: usize, d: Vec<u8>) -> Result<Vec<u8>, ScsiError> {
    if d.len() < needed {
        return Err(ScsiError::Short { wanted, residual: wanted as i64 - d.len() as i64 });
    }
    Ok(d)
}

/// `None` if the target answered ILLEGAL REQUEST: it lacks what was asked for.
fn if_supported<T>(r: Result<T, ScsiError>) -> Result<Option<T>, ScsiError> {
    match r {
        Err(ScsiError::Check(Sense { key: 0x5, .. })) => Ok(None),
        r => r.map(Some),
    }
}

pub fn ascii(b: &[u8]) -> String {
    let text: String = String::from_utf8_lossy(b).chars().filter(|c| !c.is_control()).collect();
    text.trim().to_string()
}

pub fn test_unit_ready(s: &Session) -> Result<(), ScsiError> {
    run(s, &[0; 6], || Dir::None).map(drop)
}

/// The standard INQUIRY data, or a VPD page.
pub fn inquiry(s: &Session, vpd: Option<u8>) -> Result<Vec<u8>, ScsiError> {
    const LEN: u16 = 1024;
    let [hi, lo] = LEN.to_be_bytes();
    fetch(s, &[0x12, vpd.is_some() as u8, vpd.unwrap_or(0), hi, lo, 0], LEN as usize)
}

/// The LUNs the target reports, as 8-byte LUN fields.
pub fn report_luns(s: &Session) -> Result<Vec<u64>, ScsiError> {
    const LEN: u32 = 4096;
    let mut cdb = [0; 12];
    cdb[0] = 0xa0;
    cdb[6..10].copy_from_slice(&LEN.to_be_bytes());
    let d = at_least(8, 8, fetch(s, &cdb, LEN as usize)?)?;
    Ok(d[8..].chunks_exact(8).take(be32(&d) as usize / 8).map(be64).collect())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capacity {
    /// In bytes.
    pub block_size: u32,
    pub blocks: u64,
    /// log2 of the logical blocks per physical block.
    pub physical_exponent: u8,
    pub lbpme: bool,
    /// Unmapped blocks read as zeros.
    pub lbprz: bool,
}

/// READ CAPACITY(16), or (10) where the target lacks it.
pub fn read_capacity(s: &Session) -> Result<Capacity, ScsiError> {
    let mut cdb = [0; 16];
    (cdb[0], cdb[1], cdb[13]) = (0x9e, 0x10, 32);
    if let Some(d) = if_supported(fetch(s, &cdb, 32))? {
        let d = at_least(15, 32, d)?;
        return Ok(Capacity {
            blocks: be64(&d).wrapping_add(1),
            block_size: be32(&d[8..]),
            physical_exponent: d[13] & 0x0f,
            lbpme: d[14] & 0x80 != 0,
            lbprz: d[14] & 0x40 != 0,
        });
    }
    let d = at_least(8, 8, fetch(s, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0], 8)?)?;
    Ok(Capacity { blocks: be32(&d) as u64 + 1, block_size: be32(&d[4..]), ..Default::default() })
}

/// The WCE bit of the caching mode page, if the target has the page.
pub fn write_cache_enabled(s: &Session) -> Result<Option<bool>, ScsiError> {
    // MODE SENSE(10) of the current values, without block descriptors, for up to 256 bytes.
    let d = if_supported(fetch(s, &[0x5a, 0x08, 0x08, 0, 0, 0, 0, 1, 0, 0], 256))?.unwrap_or_default();
    if d.len() < 8 {
        return Ok(None);
    }
    Ok(match d.get(8 + be16(&d[6..]) as usize..) {
        Some([page, _, flags, ..]) if page & 0x3f == 0x08 => Some(flags & 0x04 != 0),
        _ => None,
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiskInfo {
    pub vendor: String,
    pub product: String,
    pub revision: String,
    pub serial: Option<String>,
    /// In bytes.
    pub block_size: u32,
    pub blocks: u64,
    /// log2 of the logical blocks per physical block.
    pub physical_exponent: u8,
    /// The volume is thin and takes UNMAP.
    pub unmap: bool,
    pub unmap_reads_zero: bool,
    /// The limits are in blocks, and 0 if the target states none.
    pub max_transfer_blocks: u32,
    pub optimal_transfer_blocks: u32,
    pub max_unmap_blocks: u32,
    pub max_unmap_descriptors: u32,
    pub unmap_granularity: u32,
    /// WCE: writes are durable only after a flush. `None` if the target does not say.
    pub write_cache: Option<bool>,
}

/// What follows the 4-byte header of a VPD page, as far as the target sent it.
fn page_body(d: &[u8]) -> &[u8] {
    match d.get(4..) {
        Some(body) => &body[..body.len().min(be16(&d[2..]) as usize)],
        None => &[],
    }
}

impl DiskInfo {
    pub fn size(&self) -> u64 {
        self.blocks * self.block_size as u64
    }

    /// Asks the LUN of `s` what it is. Fails if it is not a block device.
    pub fn probe(s: &Session) -> Result<DiskInfo, ScsiError> {
        test_unit_ready(s)?;
        let std = at_least(36, 36, inquiry(s, None)?)?;
        let (qualifier, kind) = (std[0] >> 5, std[0] & 0x1f);
        if qualifier != 0 {
            return Err(ScsiError::Invalid(format!(
                "the target has no logical unit at this LUN (peripheral qualifier {qualifier})"
            )));
        }
        if kind != 0 {
            return Err(ScsiError::Invalid(format!("the logical unit is not a disk (device type {kind:#04x})")));
        }
        let pages = if_supported(inquiry(s, Some(0x00)))?.unwrap_or_default();
        // Empty where the target lacks the page.
        let vpd = |page: u8| match page_body(&pages).contains(&page) {
            true => inquiry(s, Some(page)),
            false => Ok(Vec::new()),
        };
        let serial = ascii(page_body(&vpd(0x80)?));
        let Capacity { block_size, blocks, physical_exponent, lbpme, lbprz } = read_capacity(s)?;
        if block_size == 0 || blocks == 0 {
            return Err(ScsiError::Invalid(format!("the logical unit reports {blocks} blocks of {block_size} bytes")));
        }
        let mut info = DiskInfo {
            vendor: ascii(&std[8..16]),
            product: ascii(&std[16..32]),
            revision: ascii(&std[32..36]),
            serial: (!serial.is_empty()).then_some(serial),
            block_size,
            blocks,
            physical_exponent,
            unmap: lbpme,
            unmap_reads_zero: lbprz,
            ..Default::default()
        };
        let limits = vpd(0xb0)?;
        if limits.len() >= 16 {
            info.max_transfer_blocks = be32(&limits[8..]);
            info.optimal_transfer_blocks = be32(&limits[12..]);
        }
        if limits.len() >= 32 {
            info.max_unmap_blocks = be32(&limits[20..]);
            info.max_unmap_descriptors = be32(&limits[24..]);
            info.unmap_granularity = be32(&limits[28..]);
        }
        if let Some(provisioning) = vpd(0xb2)?.get(5) {
            // LBPU, and LBPRZ: bit 2 in SBC-3, bits 4:2 in SBC-4.
            info.unmap &= provisioning & 0x80 != 0;
            info.unmap_reads_zero |= provisioning & 0x1c != 0;
        }
        info.unmap_reads_zero &= info.unmap;
        info.write_cache = write_cache_enabled(s)?;
        Ok(info)
    }
}

/// One LUN, addressed in bytes, from any number of threads at once.
pub struct Disk {
    session: Arc<Session>,
    info: DiskInfo,
    /// Bytes per READ or WRITE command, a multiple of the block size.
    max_io: usize,
    /// Cleared when the target refuses SYNCHRONIZE CACHE(16).
    sync16: AtomicBool,
}

impl Disk {
    pub fn open(session: Arc<Session>) -> Result<Disk, ScsiError> {
        let info = DiskInfo::probe(&session)?;
        Ok(Disk::with_info(session, info))
    }

    /// Sends nothing to the target.
    pub fn with_info(session: Arc<Session>, info: DiskInfo) -> Disk {
        let bs = info.block_size.max(1) as usize;
        let limit = match info.max_transfer_blocks {
            0 => DEFAULT_IO,
            n => (n as usize).saturating_mul(bs).min(MAX_IO),
        };
        Disk { session, info, max_io: (limit / bs * bs).max(bs), sync16: AtomicBool::new(true) }
    }

    pub fn info(&self) -> &DiskInfo {
        &self.info
    }

    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }

    pub fn max_io(&self) -> usize {
        self.max_io
    }

    fn check_range(&self, off: u64, len: u64) -> Result<(), ScsiError> {
        let (bs, size) = (self.info.block_size as u64, self.info.size());
        if off % bs != 0 || len % bs != 0 {
            return Err(ScsiError::Invalid(format!("I/O at {off} of {len} bytes is not in whole {bs}-byte blocks")));
        }
        if !off.checked_add(len).is_some_and(|end| end <= size) {
            return Err(ScsiError::Invalid(format!(
                "I/O at {off} of {len} bytes goes past the end of the disk ({size} bytes)"
            )));
        }
        Ok(())
    }

    /// READ(16) or WRITE(16) of command `index` of a request that starts at `off`.
    fn rw_cdb(&self, opcode: u8, flags: u8, off: u64, index: usize, len: usize) -> [u8; 16] {
        let bs = self.info.block_size as u64;
        let lba = (off + (index * self.max_io) as u64) / bs;
        let mut cdb = [0; 16];
        (cdb[0], cdb[1]) = (opcode, flags);
        cdb[2..10].copy_from_slice(&lba.to_be_bytes());
        cdb[10..14].copy_from_slice(&((len as u64 / bs) as u32).to_be_bytes());
        cdb
    }

    pub fn read(&self, off: u64, buf: &mut [u8]) -> Result<(), ScsiError> {
        self.check_range(off, buf.len() as u64)?;
        for (i, chunk) in buf.chunks_mut(self.max_io).enumerate() {
            let wanted = chunk.len();
            let c = run(&self.session, &self.rw_cdb(0x88, 0, off, i, wanted), || Dir::Read(wanted))?;
            if c.residual != 0 || c.data.len() != wanted {
                return Err(ScsiError::Short { wanted, residual: c.residual });
            }
            chunk.copy_from_slice(&c.data);
        }
        Ok(())
    }

    /// With `fua` each command is durable when it completes.
    pub fn write(&self, off: u64, data: &[u8], fua: bool) -> Result<(), ScsiError> {
        self.check_range(off, data.len() as u64)?;
        for (i, chunk) in data.chunks(self.max_io).enumerate() {
            let cdb = self.rw_cdb(0x8a, (fua as u8) << 3, off, i, chunk.len());
            // The session's sender thread needs data it owns.
            let chunk = Arc::new(chunk.to_vec());
            run(&self.session, &cdb, || Dir::Write(chunk.clone()))?;
        }
        Ok(())
    }

    /// Makes every completed write durable: SYNCHRONIZE CACHE(16), or (10) where the target lacks it.
    pub fn flush(&self) -> Result<(), ScsiError> {
        let sync = |opcode, len| {
            let mut cdb = [0; 16];
            cdb[0] = opcode;
            run(&self.session, &cdb[..len], || Dir::None).map(drop)
        };
        if self.sync16.load(Relaxed) {
            match sync(0x91, 16) {
                Err(ScsiError::Check(Sense { key: 0x5, asc: 0x20, ascq: 0 })) => self.sync16.store(false, Relaxed),
                r => return r,
            }
        }
        sync(0x35, 10)
    }

    /// Does nothing on a disk that does not take UNMAP.
    pub fn unmap(&self, off: u64, len: u64) -> Result<(), ScsiError> {
        self.check_range(off, len)?;
        if !self.info.unmap {
            return Ok(());
        }
        let bs = self.info.block_size as u64;
        let per_command = match self.info.max_unmap_blocks {
            0 | u32::MAX => 1 << 22,
            n => n,
        };
        let end = (off + len) / bs;
        for lba in (off / bs..end).step_by(per_command as usize) {
            let blocks = (end - lba).min(per_command as u64) as u32;
            // One descriptor of 16 bytes after a header of 8.
            let mut list = vec![0, 22, 0, 16, 0, 0, 0, 0];
            list.extend_from_slice(&lba.to_be_bytes());
            list.extend_from_slice(&blocks.to_be_bytes());
            list.resize(24, 0);
            let list = Arc::new(list);
            run(&self.session, &[0x42, 0, 0, 0, 0, 0, 0, 0, 24, 0], || Dir::Write(list.clone()))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sense_formats() {
        let mut fixed = [0u8; 18];
        fixed[0] = 0xf0; // valid bit set
        fixed[2] = 0x05;
        fixed[12] = 0x24;
        assert_eq!(Sense::parse(&fixed), Some(Sense { key: 5, asc: 0x24, ascq: 0 }));
        assert_eq!(Sense::parse(&[0x72, 0x06, 0x29, 0x01]), Some(Sense { key: 6, asc: 0x29, ascq: 1 }));
        assert_eq!(Sense::parse(&[0x70, 0, 0x02]), Some(Sense { key: 2, asc: 0, ascq: 0 }));
        assert_eq!(Sense::parse(&[]), None);
        assert_eq!(Sense::parse(&[0x12, 0, 0, 0]), None);
    }

    #[test]
    fn statuses_become_errors() {
        let ok = Completion::default();
        assert!(check(Ok(ok.clone())).is_ok());
        let busy = Completion { status: 0x08, ..Default::default() };
        let e = check(Ok(busy)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        let mut sense = vec![0u8; 18];
        sense[0] = 0x70;
        sense[2] = 0x07;
        sense[12] = 0x27;
        let wp = Completion { status: 0x02, sense, ..Default::default() };
        let e = check(Ok(wp)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert!(e.to_string().contains("write protected"), "{e}");
        let e = check(Err(CommandError::Closed("gone".into()))).unwrap_err();
        assert_eq!(io::Error::from(e).kind(), io::ErrorKind::NotConnected);
        let e = check(Ok(Completion { response: 1, ..Default::default() })).unwrap_err();
        assert!(matches!(e, ScsiError::Response(1)));
    }
}
