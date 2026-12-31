//! The write log: a record's bytes, what makes a record invalid, how the
//! ring maps log positions to the device, and where a scan stops.

use cachedisk_engine::log::{data_len_for, scan, Entry, Header, Kind, Ring, ScanEnd, Tail};
use cachedisk_engine::storage::{MemStorage, Storage};
use cachedisk_engine::Uuid;
use std::sync::atomic::Ordering::SeqCst;

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
const CACHE: Uuid = Uuid([0xc3; 16]);

/// CRC-32C from a table built here, so that the expected records owe
/// nothing to the code under test.
fn crc(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, t) in table.iter_mut().enumerate() {
        *t = (0..8).fold(i as u32, |c, _| if c & 1 != 0 { (c >> 1) ^ 0x82f6_3b78 } else { c >> 1 });
    }
    !data.iter().fold(!0u32, |c, &b| table[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8))
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn put64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

fn reseal(b: &mut [u8]) {
    let c = crc(&b[..4092]);
    put32(b, 4092, c);
}

fn write(off: u64, len: u64) -> Entry {
    Entry { off, len, kind: Kind::Write }
}

fn trim(off: u64, len: u64) -> Entry {
    Entry { off, len, kind: Kind::Trim }
}

fn header() -> Header {
    Header {
        cache_uuid: CACHE,
        seq: 0x0102_0304_0506_0708,
        lsn: 0x1112_1314_1516_1000,
        epoch: 0x2122_2324_2526_2728,
        boot: 0x3132_3334_3536_3738,
        data_len: 8192,
        data_crc: 0x4142_4344,
        entries: vec![write(512, 4096), trim(1 << 40, 0xffff_ffff * 512), write(1 << 20, 1024)],
    }
}

/// The header above as its documented layout puts it on the device.
fn header_block() -> Vec<u8> {
    let mut b = vec![0u8; 4096];
    b[..16].copy_from_slice(b"nasdisk log\0\0\0\0\0");
    put32(&mut b, 16, 1);
    put32(&mut b, 20, 3);
    put64(&mut b, 24, 0x0102_0304_0506_0708);
    put64(&mut b, 32, 0x1112_1314_1516_1000);
    put64(&mut b, 40, 0x2122_2324_2526_2728);
    put64(&mut b, 48, 0x3132_3334_3536_3738);
    b[56..72].copy_from_slice(&[0xc3; 16]);
    put32(&mut b, 72, 8192);
    put32(&mut b, 76, 0x4142_4344);
    for (i, (off, sectors)) in [(512, 8), ((1 << 40) + 1, 0xffff_ffff), (1 << 20, 2)].into_iter().enumerate() {
        put64(&mut b, 80 + 16 * i, off);
        put32(&mut b, 88 + 16 * i, sectors);
    }
    reseal(&mut b);
    b
}

fn record_header_bytes() {
    let mut b = vec![0xffu8; 4096 + 512];
    header().encode(&mut b);
    assert!(b[..4096] == header_block()[..], "the encoded header differs from the documented layout");
    assert!(b[4096..].iter().all(|&x| x == 0xff), "the data behind the header is not touched");
    // The data may follow in the same buffer.
    assert_eq!(Header::decode(&b), Ok(header()));
}

fn record_header_refusals() {
    let decode = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut b = header_block();
        change(&mut b);
        reseal(&mut b);
        Header::decode(&b).expect_err("must be refused")
    };
    assert_eq!(Header::decode(&header_block()[..4095]), Err("no record header"));
    assert_eq!(Header::decode(&[]), Err("no record header"));
    assert_eq!(Header::decode(&[0u8; 4096]), Err("no record header"));
    let mut b = header_block();
    b[4000] = 1;
    assert_eq!(Header::decode(&b), Err("record header checksum mismatch"));

    assert_eq!(decode(&|b| b[0] = b'N'), "no record header");
    assert_eq!(decode(&|b| put32(b, 16, 2)), "unknown record version");
    assert_eq!(decode(&|b| put32(b, 20, 0)), "record header out of range");
    assert_eq!(decode(&|b| put32(b, 20, 251)), "record header out of range");
    assert_eq!(decode(&|b| put32(b, 72, 8191)), "record header out of range");
    assert_eq!(decode(&|b| put32(b, 72, (8 << 20) + 4096)), "record header out of range");
    // Entries: an offset inside a sector, no length, an end past 2^64.
    assert_eq!(decode(&|b| put64(b, 80, 512 + 2)), "bad record entry");
    assert_eq!(decode(&|b| put64(b, 80, 256)), "bad record entry");
    assert_eq!(decode(&|b| put32(b, 88, 0)), "bad record entry");
    assert_eq!(decode(&|b| put64(b, 80, u64::MAX - 511)), "bad record entry");
    // The writes take 5120 bytes, padded to 8192.
    assert_eq!(decode(&|b| put32(b, 72, 4096)), "record data length does not match its entries");
    assert_eq!(decode(&|b| put32(b, 72, 12288)), "record data length does not match its entries");
    assert_eq!(decode(&|b| put32(b, 88, 15)), "record data length does not match its entries");
}

fn largest_records() {
    // 250 entries fill the header up to its CRC.
    let mut h = header();
    h.entries = (0..250).map(|i| write(i * 1024, 512)).collect();
    h.data_len = 128 << 10; // 128000 bytes in whole 4 KiB
    let mut b = vec![0u8; 4096];
    h.encode(&mut b);
    assert_eq!(Header::decode(&b), Ok(h.clone()));
    h.entries.push(write(0, 512));
    assert!(std::panic::catch_unwind(move || h.encode(&mut [0u8; 4096])).is_err(), "251 entries");

    // 8 MiB of data.
    let mut h = header();
    h.entries = vec![write(0, 8 * MIB)];
    h.data_len = 8 * MIB;
    h.encode(&mut b);
    assert_eq!(Header::decode(&b), Ok(h.clone()));
    h.data_len += 4096;
    assert!(std::panic::catch_unwind(move || h.encode(&mut [0u8; 4096])).is_err(), "more than 8 MiB");
}

fn sizes_and_places_of_data() {
    for (bytes, padded) in [(0, 0), (1, 4096), (4096, 4096), (4097, 8192), (8 * MIB, 8 * MIB)] {
        assert_eq!(data_len_for(bytes), padded, "{bytes} bytes");
    }
    let mut h = header();
    h.lsn = MIB;
    assert_eq!(h.record_len(), 4096 + 8192);
    // Data is packed back to back; a TRIM takes no room.
    let [a, t, c] = [h.entries[0], h.entries[1], h.entries[2]];
    let at = MIB + 4096;
    assert_eq!(h.placed().collect::<Vec<_>>(), vec![(a, at), (t, at + 4096), (c, at + 4096)]);
    h.entries = vec![t];
    h.data_len = 0;
    assert_eq!(h.record_len(), 4096);
}

fn ring_pieces() {
    let ring = Ring { offset: MIB, size: 64 * KIB };
    let pieces = |lsn, len| ring.pieces(lsn, len).collect::<Vec<_>>();
    assert_eq!(pieces(0, 4096), vec![(MIB, 0, 4096)]);
    // Up to the end of the region, and one block over it.
    assert_eq!(pieces(56 * KIB, 8192), vec![(MIB + 56 * KIB, 0, 8192)]);
    assert_eq!(pieces(60 * KIB, 8192), vec![(MIB + 60 * KIB, 0, 4096), (MIB, 4096, 4096)]);
    // Later laps, and a whole lap from the middle.
    assert_eq!(pieces(64 * KIB * 5, 4096), vec![(MIB, 0, 4096)]);
    assert_eq!(pieces(64 * KIB * 5 + 16 * KIB, 64 * KIB), vec![(MIB + 16 * KIB, 0, 49152), (MIB, 49152, 16384)]);
}

fn ring_io_wraps_inside_its_region() {
    let dev = MemStorage::new(192 * KIB, 4096);
    dev.write_at(0, &vec![0xee; 192 << 10]).unwrap();
    let ring = Ring { offset: 64 * KIB, size: 64 * KIB };
    let data: Vec<u8> = (0..12288u32).map(|i| (i % 251) as u8).collect();
    let lsn = 7 * ring.size + 60 * KIB;
    ring.write(&dev, lsn, &data).unwrap();
    let mut back = vec![0u8; 12288];
    ring.read(&dev, lsn, &mut back).unwrap();
    assert!(back == data);
    let mut all = vec![0u8; 192 << 10];
    dev.read_at(0, &mut all).unwrap();
    let mut want = vec![0xee; 192 << 10];
    want[124 << 10..128 << 10].copy_from_slice(&data[..4096]);
    want[64 << 10..72 << 10].copy_from_slice(&data[4096..]);
    assert!(all == want, "only the record's own bytes change");

    dev.faults.fail_writes.store(true, SeqCst);
    assert_eq!(ring.write(&dev, lsn, &data).unwrap_err().to_string(), "injected write failure");
    dev.faults.fail_reads.store(true, SeqCst);
    assert_eq!(ring.read(&dev, lsn, &mut back).unwrap_err().to_string(), "injected read failure");
}

/// A record with one write entry of `len` bytes, as bytes.
fn record(lsn: u64, seq: u64, epoch: u64, boot: u64, len: u64) -> Vec<u8> {
    let padded = len.div_ceil(4096) * 4096;
    let mut b = vec![0u8; 4096 + padded as usize];
    b[4096..4096 + len as usize].fill(seq as u8);
    let c = crc(&b[4096..]);
    b[..16].copy_from_slice(b"nasdisk log\0\0\0\0\0");
    put32(&mut b, 16, 1);
    put32(&mut b, 20, 1);
    put64(&mut b, 24, seq);
    put64(&mut b, 32, lsn);
    put64(&mut b, 40, epoch);
    put64(&mut b, 48, boot);
    b[56..72].copy_from_slice(&CACHE.0);
    put32(&mut b, 72, padded as u32);
    put32(&mut b, 76, c);
    put64(&mut b, 80, seq * MIB);
    put32(&mut b, 88, (len / 512) as u32);
    reseal(&mut b);
    b
}

const RING: Ring = Ring { offset: MIB, size: 64 * KIB };

/// Scans [`RING`] from its start for records from sequence number 1 and
/// boot 1 on, written before boot 5: the sequence numbers found, and the end.
fn scan_ring(dev: &MemStorage) -> (Vec<u64>, ScanEnd) {
    let mut seqs = Vec::new();
    let end = scan(dev, RING, CACHE, Tail { lsn: 0, seq: 1, boot: 1 }, 5, |h| seqs.push(h.seq)).unwrap();
    (seqs, end)
}

fn end(head: u64, next_seq: u64, records: u64, last_epoch: Option<u64>, reason: &'static str) -> ScanEnd {
    ScanEnd { head, next_seq, records, last_epoch, reason }
}

fn a_scan_stops_at_the_first_invalid_record() {
    let dev = MemStorage::new(2 * MIB, 4096);
    assert_eq!(scan_ring(&dev), (vec![], end(0, 1, 0, None, "no record header")));
    dev.write_at(MIB, &record(0, 1, 7, 2, 4096)).unwrap();
    assert_eq!(scan_ring(&dev), (vec![1], end(8192, 2, 1, Some(7), "no record header")));

    // What follows the first record: a valid record, or one wrong in one way.
    let next = |lsn, seq, epoch, boot| record(lsn, seq, epoch, boot, 512);
    let damaged = |at: usize| {
        let mut b = next(8192, 2, 7, 2);
        b[at] ^= 1;
        b
    };
    let mut other = next(8192, 2, 7, 2);
    other[56] ^= 1;
    reseal(&mut other);
    for (b, why) in [
        (other, "record of another cache"),
        (next(8192 + RING.size, 2, 7, 2), "stale record"),
        (next(8192, 3, 7, 2), "stale record"),
        (next(8192, 1, 7, 2), "stale record"),
        (next(8192, 2, 6, 2), "record out of order"),
        (next(8192, 2, 7, 1), "record out of order"),
        (next(8192, 2, 7, 5), "record out of order"),
        (damaged(0), "no record header"),
        (damaged(24), "record header checksum mismatch"),
        // The data's CRC covers its padding too.
        (damaged(4096), "record data checksum mismatch"),
        (damaged(8191), "record data checksum mismatch"),
    ] {
        dev.write_at(MIB + 8192, &b).unwrap();
        assert_eq!(scan_ring(&dev), (vec![1], end(8192, 2, 1, Some(7), why)));
    }
    // The same place with a valid record, of a later epoch and boot.
    dev.write_at(MIB + 8192, &next(8192, 2, 9, 4)).unwrap();
    assert_eq!(scan_ring(&dev), (vec![1, 2], end(16384, 3, 2, Some(9), "no record header")));

    // The first record's boot has the tail's as its lower bound.
    let tail = Tail { lsn: 0, seq: 1, boot: 3 };
    let got = scan(&dev, RING, CACHE, tail, 5, |_| panic!("no record is valid")).unwrap();
    assert_eq!(got, end(0, 1, 0, None, "record out of order"));
}

fn a_scan_covers_at_most_one_lap() {
    let dev = MemStorage::new(2 * MIB, 4096);
    // Eight records of 8 KiB from the middle of a later lap fill the ring.
    let tail = 3 * RING.size + 20 * KIB;
    for i in 0..8 {
        let lsn = tail + i * 8192;
        RING.write(&dev, lsn, &record(lsn, 40 + i, 1, 1, 4096)).unwrap();
    }
    let run = || {
        let mut found = Vec::new();
        let t = Tail { lsn: tail, seq: 40, boot: 0 };
        let e = scan(&dev, RING, CACHE, t, 2, |h| found.push((h.seq, h.lsn, h.entries.clone()))).unwrap();
        (found, e)
    };
    let want = |n: u64| {
        (0..n).map(|i| (40 + i, tail + i * 8192, vec![write((40 + i) * MIB, 4096)])).collect::<Vec<_>>()
    };
    assert_eq!(run(), (want(8), end(tail + RING.size, 48, 8, Some(1), "the log is full")));
    // A last record that would reach past the tail.
    let lsn = tail + 7 * 8192;
    let long = record(lsn, 47, 1, 1, 8192);
    RING.write(&dev, lsn, &long[..8192]).unwrap();
    assert_eq!(run(), (want(7), end(lsn, 47, 7, Some(1), "record overruns the log")));
}

fn a_scan_of_large_records() {
    // Records of the largest size, more of them than any buffer of a few MiB holds.
    let ring = Ring { offset: 0, size: 40 * MIB };
    let dev = MemStorage::new(ring.size, 4096);
    let mut lsn = 28 * MIB; // the second one wraps
    for seq in 1..=3 {
        let b = record(lsn, seq, seq, 1, 8 * MIB);
        ring.write(&dev, lsn, &b).unwrap();
        lsn += b.len() as u64;
    }
    let mut found = Vec::new();
    let tail = Tail { lsn: 28 * MIB, seq: 1, boot: 1 };
    let got = scan(&dev, ring, CACHE, tail, 2, |h| found.push(h.entries[0])).unwrap();
    assert_eq!(found, (1..=3).map(|s| write(s * MIB, 8 * MIB)).collect::<Vec<_>>());
    assert_eq!(got, end(lsn, 4, 3, Some(3), "no record header"));
}

fn a_scan_reports_a_device_error() {
    let dev = MemStorage::new(2 * MIB, 4096);
    dev.write_at(MIB, &record(0, 1, 1, 1, 512)).unwrap();
    dev.faults.fail_reads.store(true, SeqCst);
    let mut calls = 0;
    let e = scan(&dev, RING, CACHE, Tail { lsn: 0, seq: 1, boot: 0 }, 5, |_| calls += 1).unwrap_err();
    assert_eq!((e.to_string().as_str(), calls), ("injected read failure", 0));
    dev.faults.fail_reads.store(false, SeqCst);
    assert_eq!(scan_ring(&dev), (vec![1], end(8192, 2, 1, Some(1), "no record header")));
}

pub fn tests() -> Vec<(&'static str, fn())> {
    vec![
        ("record_header_bytes", record_header_bytes),
        ("record_header_refusals", record_header_refusals),
        ("largest_records", largest_records),
        ("sizes_and_places_of_data", sizes_and_places_of_data),
        ("ring_pieces", ring_pieces),
        ("ring_io_wraps_inside_its_region", ring_io_wraps_inside_its_region),
        ("a_scan_stops_at_the_first_invalid_record", a_scan_stops_at_the_first_invalid_record),
        ("a_scan_covers_at_most_one_lap", a_scan_covers_at_most_one_lap),
        ("a_scan_of_large_records", a_scan_of_large_records),
        ("a_scan_reports_a_device_error", a_scan_reports_a_device_error),
    ]
}
