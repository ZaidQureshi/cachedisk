//! The write log's record format, and the ring that maps log positions to
//! the cache device.
//!
//! A record is a 4 KiB header followed by the data of its write entries,
//! back to back and padded to 4 KiB. Positions in the log (LSNs) count bytes
//! from the start of the log's life and never wrap; the record at LSN `x`
//! lives at `x % size` within the log region, and may continue at its start.
//!
//! Header layout (little-endian): magic 0..16, version 16, entry count 20,
//! sequence 24, LSN 32, epoch 40, boot 48, cache uuid 56..72, data length
//! 72, data CRC 76, entries from 80 (16 bytes each: byte offset on the
//! virtual disk with bit 0 set for a TRIM, then the length in 512-byte
//! sectors, then 4 reserved bytes), header CRC 4092.
//!
//! See `docs/write-back.md` for how records are written and replayed.

use crate::align::AlignedBuf;
use crate::crc32c::crc32c;
use crate::format::{get, get_u32, get_u64, put, seal, sealed, Uuid};
use crate::storage::Storage;
use std::io;

pub const LOG_MAGIC: [u8; 16] = *b"nasdisk log\0\0\0\0\0";
const LOG_VERSION: u32 = 1;
pub const RECORD_HEADER: u64 = 4096;
const ENTRY_AT: usize = 80;
/// Offset with bit 0 set for a TRIM (8 bytes), length in sectors (4), reserved (4).
const ENTRY_SIZE: usize = 16;
/// Of one record; the header's CRC follows them.
pub const MAX_ENTRIES: usize = (RECORD_HEADER as usize - 4 - ENTRY_AT) / ENTRY_SIZE;
pub const MAX_RECORD_DATA: u64 = 8 << 20;
/// The virtual disk's logical block; entries are whole sectors.
pub const SECTOR: u64 = 512;
/// Records start on, and their data is padded to, this boundary.
pub const LOG_ALIGN: u64 = 4096;
pub const MAX_TRIM: u64 = u32::MAX as u64 * SECTOR;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Write,
    Trim,
}

/// In bytes of the virtual disk, whole [`SECTOR`]s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub off: u64,
    pub len: u64,
    pub kind: Kind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub cache_uuid: Uuid,
    pub seq: u64,
    pub lsn: u64,
    /// Records of one epoch may reach the NAS in any order; epochs reach it in order.
    pub epoch: u64,
    /// The cache's open count when the record was written.
    pub boot: u64,
    /// With the padding to [`LOG_ALIGN`], as `data_crc`.
    pub data_len: u64,
    pub data_crc: u32,
    pub entries: Vec<Entry>,
}

pub fn data_len_for(bytes: u64) -> u64 {
    bytes.next_multiple_of(LOG_ALIGN)
}

impl Header {
    pub fn record_len(&self) -> u64 {
        RECORD_HEADER + self.data_len
    }

    /// Fills the first 4 KiB of `b`.
    pub fn encode(&self, b: &mut [u8]) {
        assert!(self.entries.len() <= MAX_ENTRIES && self.data_len <= MAX_RECORD_DATA);
        let b = &mut b[..RECORD_HEADER as usize];
        b.fill(0);
        put(b, 0, LOG_MAGIC);
        put(b, 16, LOG_VERSION.to_le_bytes());
        put(b, 20, (self.entries.len() as u32).to_le_bytes());
        put(b, 24, self.seq.to_le_bytes());
        put(b, 32, self.lsn.to_le_bytes());
        put(b, 40, self.epoch.to_le_bytes());
        put(b, 48, self.boot.to_le_bytes());
        put(b, 56, self.cache_uuid.0);
        put(b, 72, (self.data_len as u32).to_le_bytes());
        put(b, 76, self.data_crc.to_le_bytes());
        for (e, raw) in self.entries.iter().zip(b[ENTRY_AT..].chunks_exact_mut(ENTRY_SIZE)) {
            debug_assert!(e.off % SECTOR == 0 && e.len % SECTOR == 0 && e.len > 0);
            put(raw, 0, (e.off | (e.kind == Kind::Trim) as u64).to_le_bytes());
            put(raw, 8, ((e.len / SECTOR) as u32).to_le_bytes());
        }
        seal(b);
    }

    pub fn decode(b: &[u8]) -> Result<Header, &'static str> {
        if b.len() < RECORD_HEADER as usize || b[..16] != LOG_MAGIC {
            return Err("no record header");
        }
        if !sealed(b) {
            return Err("record header checksum mismatch");
        }
        if get_u32(b, 16) != LOG_VERSION {
            return Err("unknown record version");
        }
        let count = get_u32(b, 20) as usize;
        let data_len = get_u32(b, 72) as u64;
        if !(1..=MAX_ENTRIES).contains(&count) || data_len > MAX_RECORD_DATA || data_len % LOG_ALIGN != 0 {
            return Err("record header out of range");
        }
        let mut entries = Vec::with_capacity(count);
        let mut written = 0;
        for raw in b[ENTRY_AT..].chunks_exact(ENTRY_SIZE).take(count) {
            let (tagged, len) = (get_u64(raw, 0), get_u32(raw, 8) as u64 * SECTOR);
            let off = tagged & !1;
            if off % SECTOR != 0 || len == 0 || off.checked_add(len).is_none() {
                return Err("bad record entry");
            }
            let kind = if tagged != off { Kind::Trim } else { Kind::Write };
            if kind == Kind::Write {
                written += len;
            }
            entries.push(Entry { off, len, kind });
        }
        if data_len_for(written) != data_len {
            return Err("record data length does not match its entries");
        }
        Ok(Header {
            cache_uuid: Uuid(get(b, 56)),
            seq: get_u64(b, 24),
            lsn: get_u64(b, 32),
            epoch: get_u64(b, 40),
            boot: get_u64(b, 48),
            data_len,
            data_crc: get_u32(b, 76),
            entries,
        })
    }

    /// The entries, each with the LSN where its data starts (a TRIM has none).
    pub fn placed(&self) -> impl Iterator<Item = (Entry, u64)> + '_ {
        let mut next = self.lsn + RECORD_HEADER;
        self.entries.iter().map(move |&e| {
            let at = next;
            if e.kind == Kind::Write {
                next += e.len;
            }
            (e, at)
        })
    }
}

/// The log region of the cache device, a multiple of [`LOG_ALIGN`] long.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ring {
    pub offset: u64,
    pub size: u64,
}

impl Ring {
    /// Where `len` bytes from `lsn` are: (device offset, offset into the bytes, length), twice if they wrap.
    pub fn pieces(&self, lsn: u64, len: u64) -> impl Iterator<Item = (u64, usize, usize)> {
        debug_assert!(len <= self.size);
        let at = lsn % self.size;
        let first = len.min(self.size - at);
        let split = first as usize;
        [(self.offset + at, 0, split), (self.offset, split, len as usize - split)]
            .into_iter()
            .take(1 + (len > first) as usize)
    }

    /// `buf` and `lsn` are aligned to 4 KiB, here and in [`Ring::read`].
    pub fn write(&self, dev: &dyn Storage, lsn: u64, buf: &[u8]) -> io::Result<()> {
        for (off, at, n) in self.pieces(lsn, buf.len() as u64) {
            dev.write_at(off, &buf[at..at + n])?;
        }
        Ok(())
    }

    pub fn read(&self, dev: &dyn Storage, lsn: u64, buf: &mut [u8]) -> io::Result<()> {
        for (off, at, n) in self.pieces(lsn, buf.len() as u64) {
            dev.read_at(off, &mut buf[at..at + n])?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanEnd {
    pub head: u64,
    pub next_seq: u64,
    pub records: u64,
    pub last_epoch: Option<u64>,
    pub reason: &'static str,
}

#[derive(Clone, Copy, Debug)]
pub struct Tail {
    pub lsn: u64,
    pub seq: u64,
    /// The lowest boot the record here may carry.
    pub boot: u64,
}

/// Calls `f` for each valid record from the tail on, and stops at the first that is torn, stale, from
/// another cache, or not in order of boot and epoch. All must be from before boot `boot_limit`.
pub fn scan(
    dev: &dyn Storage,
    ring: Ring,
    cache_uuid: Uuid,
    tail: Tail,
    boot_limit: u64,
    mut f: impl FnMut(&Header),
) -> io::Result<ScanEnd> {
    const CHUNK: u64 = 16 << 20; // holds the largest record
    let limit = tail.lsn + ring.size; // records never reach a full lap
    let mut buf = AlignedBuf::with_capacity(CHUNK as usize);
    let mut buf_lsn = tail.lsn;
    // Makes `buf` hold the log from `lsn` to `end`; returns the index of `lsn` in it.
    let mut load = |buf: &mut AlignedBuf, lsn: u64, end: u64| -> io::Result<usize> {
        if end > buf_lsn + buf.len() as u64 {
            buf.set_len(CHUNK.min(limit - lsn) as usize);
            ring.read(dev, lsn, buf)?;
            buf_lsn = lsn;
        }
        Ok((lsn - buf_lsn) as usize)
    };
    let mut end = ScanEnd { head: tail.lsn, next_seq: tail.seq, records: 0, last_epoch: None, reason: "" };
    let mut boot = tail.boot;
    end.reason = loop {
        let lsn = end.head;
        let data_lsn = lsn + RECORD_HEADER;
        if data_lsn > limit {
            break "the log is full";
        }
        let at = load(&mut buf, lsn, data_lsn)?;
        let h = match Header::decode(&buf[at..]) {
            Ok(h) => h,
            Err(why) => break why,
        };
        if h.cache_uuid != cache_uuid {
            break "record of another cache";
        }
        if h.lsn != lsn || h.seq != end.next_seq {
            break "stale record";
        }
        if !(boot..boot_limit).contains(&h.boot) || Some(h.epoch) < end.last_epoch {
            break "record out of order";
        }
        let next = lsn + h.record_len();
        if next > limit {
            break "record overruns the log";
        }
        let at = load(&mut buf, lsn, next)?;
        if crc32c(&buf[at..][RECORD_HEADER as usize..h.record_len() as usize]) != h.data_crc {
            break "record data checksum mismatch";
        }
        f(&h);
        boot = h.boot;
        end.last_epoch = Some(h.epoch);
        end.records += 1;
        end.next_seq += 1;
        end.head = next;
    };
    Ok(end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::MemStorage;

    fn header() -> Header {
        Header {
            cache_uuid: Uuid::from_random([3; 16]),
            seq: 41,
            lsn: 7 << 20,
            epoch: 5,
            boot: 2,
            data_len: 12288,
            data_crc: 0xdead_beef,
            entries: vec![
                Entry { off: 512, len: 4096, kind: Kind::Write },
                Entry { off: 1 << 30, len: 1 << 29, kind: Kind::Trim },
                Entry { off: 8192, len: 4608, kind: Kind::Write },
            ],
        }
    }

    #[test]
    fn header_roundtrip_and_checks() {
        let h = header();
        let mut b = vec![0u8; 4096];
        h.encode(&mut b);
        assert_eq!(Header::decode(&b).unwrap(), h);
        assert_eq!(h.record_len(), 4096 + 12288);
        let placed: Vec<_> = h.placed().map(|(e, pos)| (e.off, pos)).collect();
        let base = h.lsn + 4096;
        assert_eq!(placed, vec![(512, base), (1 << 30, base + 4096), (8192, base + 4096)]);

        let mut bad = b.clone();
        bad[30] ^= 1;
        assert!(Header::decode(&bad).is_err(), "checksum");
        let mut wrong_len = h.clone();
        wrong_len.data_len = 4096;
        wrong_len.encode(&mut bad);
        assert!(Header::decode(&bad).is_err(), "data length must match the entries");
        let mut empty = h.clone();
        empty.entries.clear();
        empty.data_len = 0;
        empty.encode(&mut bad);
        assert!(Header::decode(&bad).is_err(), "no entries");
        assert!(Header::decode(&[0u8; 4096]).is_err());
    }

    #[test]
    fn as_many_entries_as_fit() {
        let mut h = header();
        h.entries = (0..MAX_ENTRIES as u64).map(|i| Entry { off: i * 512, len: 512, kind: Kind::Write }).collect();
        h.data_len = data_len_for(MAX_ENTRIES as u64 * 512);
        let mut b = vec![0u8; 4096];
        h.encode(&mut b);
        assert_eq!(Header::decode(&b).unwrap().entries.len(), MAX_ENTRIES);
    }

    #[test]
    fn ring_wraps() {
        let dev = MemStorage::new(1 << 20, 4096);
        let ring = Ring { offset: 64 << 10, size: 256 << 10 };
        let pieces: Vec<_> = ring.pieces(ring.size * 3 + (240 << 10), 32 << 10).collect();
        assert_eq!(pieces, vec![((64 + 240) << 10, 0, 16 << 10), (64 << 10, 16 << 10, 16 << 10)]);
        let data: Vec<u8> = (0..32 << 10).map(|i| (i * 7 % 251) as u8).collect();
        let lsn = ring.size + (240 << 10);
        ring.write(&dev, lsn, &data).unwrap();
        let mut back = vec![0u8; data.len()];
        ring.read(&dev, lsn, &mut back).unwrap();
        assert_eq!(back, data);
        // Nothing outside the region was touched.
        let mut outside = vec![0u8; 64 << 10];
        dev.read_at(0, &mut outside).unwrap();
        assert!(outside.iter().all(|&b| b == 0));
    }

    /// Writes a record with one write entry of `len` bytes of `fill`.
    #[allow(clippy::too_many_arguments)]
    fn put(dev: &MemStorage, ring: Ring, lsn: u64, seq: u64, epoch: u64, boot: u64, len: u64, fill: u8) -> u64 {
        let data_len = data_len_for(len);
        let mut b = vec![0u8; (RECORD_HEADER + data_len) as usize];
        b[RECORD_HEADER as usize..(RECORD_HEADER + len) as usize].fill(fill);
        let h = Header {
            cache_uuid: Uuid::from_random([3; 16]),
            seq,
            lsn,
            epoch,
            boot,
            data_len,
            data_crc: crc32c(&b[RECORD_HEADER as usize..]),
            entries: vec![Entry { off: seq * 4096, len, kind: Kind::Write }],
        };
        h.encode(&mut b);
        ring.write(dev, lsn, &b).unwrap();
        lsn + b.len() as u64
    }

    fn run(dev: &MemStorage, ring: Ring, tail: u64, seq: u64, boot_limit: u64) -> (ScanEnd, Vec<u64>) {
        run_from(dev, ring, tail, seq, 0, boot_limit)
    }

    fn run_from(dev: &MemStorage, ring: Ring, tail: u64, seq: u64, tail_boot: u64, limit: u64) -> (ScanEnd, Vec<u64>) {
        let mut seqs = Vec::new();
        let uuid = Uuid::from_random([3; 16]);
        let end = scan(dev, ring, uuid, Tail { lsn: tail, seq, boot: tail_boot }, limit, |h| seqs.push(h.seq)).unwrap();
        (end, seqs)
    }

    #[test]
    fn scan_stops_at_the_first_bad_record_and_wraps() {
        let dev = MemStorage::new(4 << 20, 4096);
        let ring = Ring { offset: 1 << 20, size: 64 << 10 };
        // Start near the end of a later lap so records wrap.
        let tail = 3 * ring.size + (48 << 10);
        let mut at = tail;
        at = put(&dev, ring, at, 10, 1, 1, 8192, 1);
        at = put(&dev, ring, at, 11, 1, 1, 4096, 2); // wraps
        let third = at;
        at = put(&dev, ring, at, 12, 2, 2, 512, 3);
        let (end, seqs) = run(&dev, ring, tail, 10, 3);
        assert_eq!(seqs, vec![10, 11, 12]);
        assert_eq!((end.head, end.next_seq, end.records, end.last_epoch), (at, 13, 3, Some(2)));

        // A torn third record: the scan keeps the first two.
        let mut raw = vec![0u8; 4096];
        ring.read(&dev, third + RECORD_HEADER, &mut raw).unwrap();
        raw[0] ^= 0xff;
        ring.write(&dev, third + RECORD_HEADER, &raw).unwrap();
        let (end, seqs) = run(&dev, ring, tail, 10, 3);
        assert_eq!(seqs, vec![10, 11]);
        assert_eq!((end.head, end.reason), (third, "record data checksum mismatch"));

        // Records from boot 2 are not accepted while recovering boot 2.
        put(&dev, ring, third, 12, 2, 2, 512, 3);
        assert_eq!(run(&dev, ring, tail, 10, 2).1, vec![10, 11]);
        // The wrong expected sequence number finds nothing.
        assert_eq!(run(&dev, ring, tail, 9, 3).0.reason, "stale record");
    }

    #[test]
    fn a_stale_record_behind_a_rewritten_one_is_not_replayed() {
        let dev = MemStorage::new(4 << 20, 4096);
        let ring = Ring { offset: 0, size: 1 << 20 };
        // Boot 1 wrote three records; the second was torn by a crash.
        let a = put(&dev, ring, 0, 1, 1, 1, 4096, 1);
        let b = put(&dev, ring, a, 2, 1, 1, 4096, 2);
        put(&dev, ring, b, 3, 1, 1, 4096, 3);
        let junk = vec![0u8; 4096];
        ring.write(&dev, a + RECORD_HEADER, &junk).unwrap();
        assert_eq!(run(&dev, ring, 0, 1, 2).1, vec![1]);
        // Boot 2 rewrote the second record, the same size, then crashed.
        put(&dev, ring, a, 2, 1, 2, 4096, 9);
        // Boot 1's third record sits right after it with the expected
        // sequence number, but an older boot.
        let (end, seqs) = run(&dev, ring, 0, 1, 3);
        assert_eq!(seqs, vec![1, 2]);
        assert_eq!((end.head, end.reason), (b, "record out of order"));
    }

    #[test]
    fn a_stale_record_at_the_tail_is_not_replayed() {
        let dev = MemStorage::new(4 << 20, 4096);
        let ring = Ring { offset: 0, size: 1 << 20 };
        // Boot 1 wrote three records; the second was torn by a crash, so
        // boot 2 continued from it.
        let a = put(&dev, ring, 0, 1, 1, 1, 4096, 1);
        let b = put(&dev, ring, a, 2, 1, 1, 4096, 2);
        put(&dev, ring, b, 3, 1, 1, 4096, 3);
        ring.write(&dev, a + RECORD_HEADER, &vec![0u8; 4096]).unwrap();
        // Boot 2 wrote a record of the same size there, and writeback
        // verified it: the tail is now where boot 1's third record sits.
        put(&dev, ring, a, 2, 1, 2, 4096, 9);
        assert_eq!(run_from(&dev, ring, b, 3, 0, 3).1, vec![3], "without a lower bound it is taken");
        let (end, seqs) = run_from(&dev, ring, b, 3, 2, 3);
        assert!(seqs.is_empty());
        assert_eq!((end.head, end.reason), (b, "record out of order"));
    }
}
