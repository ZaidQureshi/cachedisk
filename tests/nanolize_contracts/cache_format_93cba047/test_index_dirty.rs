//! The cache index and the dirty map, as the engine shows them: which lines
//! stay cached and in which queue, the map saved at a close, and which
//! ranges of the disk have their newest data in the write log.

use cachedisk_engine::format::{
    checkpoint_header, read_image, read_superblock, write_superblock, ImageState, MapEntry, Superblock,
};
use cachedisk_engine::log::{Entry, Header, Kind};
use cachedisk_engine::storage::{MemStorage, Storage};
use cachedisk_engine::{
    create_cache_with_log, format_image, pending_log, Engine, HitEnd, ImageParams, IndexStats, OpenReport, Options,
    PendingLog, Uuid,
};
use std::sync::Arc;
use std::time::Duration;

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
const LINE: u64 = 256 * KIB;
/// Where the virtual disk starts on the volume.
const DATA: u64 = MIB;
const CACHE: Uuid = Uuid([9; 16]);

fn crc(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0x82f6_3b78 } else { c >> 1 };
        }
    }
    !c
}

struct Rig {
    nas: Arc<MemStorage>,
    ssd: Arc<MemStorage>,
    opts: Options,
}

impl Rig {
    /// A volume of 16 lines, each 4 KiB block filled with a value of its
    /// own, and a cache of 4 slots, with a write log of `log_mib` MiB.
    fn new(log_mib: u64) -> Rig {
        let nas = Arc::new(MemStorage::new(DATA + 16 * LINE, 4096));
        let p = ImageParams { image_uuid: Uuid([7; 16]), virtual_size: None, label: String::new(), discard: false };
        format_image(&*nas, &p).unwrap();
        for block in 0..16 * 64 {
            nas.write_at(DATA + block * 4096, &[original(block * 4096); 4096]).unwrap();
        }
        let ssd = Arc::new(MemStorage::new((4 + log_mib) * MIB, 4096));
        create_cache_with_log(&*ssd, CACHE, log_mib * MIB).unwrap();
        // NAS requests run on this thread, and a quarter of the slots is the small queue's share.
        let opts = Options { nas_wait: Duration::ZERO, small_percent: 25, ..Options::default() };
        Rig { nas, ssd, opts }
    }

    fn open(&self) -> (Engine, OpenReport) {
        Engine::open(self.nas.clone(), self.ssd.clone(), self.opts.clone()).unwrap()
    }

    fn on_nas(&self, off: u64) -> u8 {
        let mut b = [0u8; 4096];
        self.nas.read_at(DATA + off / 4096 * 4096, &mut b).unwrap();
        b[(off % 4096) as usize]
    }
}

/// What the block at `off` of the disk holds at first.
fn original(off: u64) -> u8 {
    (off / 4096 % 100) as u8 + 100
}

/// Reads a range of blocks that were never written.
fn read(e: &Engine, off: u64, len: u64) {
    let mut b = vec![0u8; len as usize];
    e.read(off, &mut b).unwrap();
    for (i, c) in b.chunks(4096).enumerate() {
        let at = off + i as u64 * 4096;
        assert!(c.iter().all(|&x| x == original(at)), "wrong data at {at}");
    }
}

fn read_line(e: &Engine, line: u64) {
    read(e, line * LINE, LINE);
}

/// Bytes of a line that are on the cache device.
fn cached(e: &Engine, line: u64) -> u64 {
    e.count_cached(&[(line * LINE, LINE)]).unwrap().present
}

/// The lines cached whole; every other line must not be cached at all.
fn lines(e: &Engine) -> Vec<u64> {
    (0..16)
        .filter(|&l| match cached(e, l) {
            0 => false,
            LINE => true,
            n => panic!("{n} bytes of line {l} are cached"),
        })
        .collect()
}

/// [used, small, main, ghost, evictions, promotions, ghost hits, failures]
fn index(e: &Engine) -> [u64; 8] {
    let s: IndexStats = e.stats().index;
    assert_eq!(s.slots, 4);
    [s.used, s.small, s.main, s.ghost, s.evictions, s.promotions, s.ghost_hits, s.alloc_failures]
}

fn lines_read_again_outlive_a_scan() {
    let rig = Rig::new(0);
    let (e, _) = rig.open();
    assert_eq!(index(&e), [0; 8]);
    for l in 0..4 {
        read_line(&e, l);
    }
    read_line(&e, 0);
    assert_eq!(index(&e), [4, 4, 0, 0, 0, 0, 0, 0]);
    // The scan needs a slot: line 0 was read again and moves to the main queue, line 1 leaves.
    read_line(&e, 4);
    assert_eq!(index(&e), [4, 3, 1, 1, 1, 1, 0, 0]);
    assert_eq!(lines(&e), [0, 2, 3, 4]);
    for l in 5..9 {
        read_line(&e, l);
    }
    assert_eq!(lines(&e), [0, 6, 7, 8]);
    // Three lines are remembered after they left the small queue: 3, 4 and 5.
    assert_eq!(index(&e), [4, 3, 1, 3, 5, 1, 0, 0]);
    // One of them read again goes straight to the main queue and is taken off
    // that list, as line 6 comes on it and line 3 falls off; one forgotten
    // does not.
    read_line(&e, 5);
    assert_eq!(index(&e), [4, 2, 2, 2, 6, 1, 1, 0]);
    read_line(&e, 1);
    assert_eq!(index(&e), [4, 2, 2, 3, 7, 1, 1, 0]);
    assert_eq!(lines(&e), [0, 1, 5, 8]);
}

fn reading_through_a_line_in_pieces_counts_once() {
    let rig = Rig::new(0);
    let (e, _) = rig.open();
    // Line 0 block by block, lines 1 to 3 whole; then a fifth line.
    for i in 0..64 {
        read(&e, i * 4 * KIB, 4 * KIB);
    }
    for l in 1..5 {
        read_line(&e, l);
    }
    assert_eq!(lines(&e), [1, 2, 3, 4], "no block of line 0 was read twice");
    // One block of line 1 read again is enough.
    read(&e, LINE + 8 * KIB, 4 * KIB);
    read_line(&e, 5);
    assert_eq!(lines(&e), [1, 3, 4, 5]);
}

fn a_line_may_need_more_reads_to_be_promoted() {
    let mut rig = Rig::new(0);
    rig.opts.promote_min_freq = 2;
    let (e, _) = rig.open();
    for l in 0..4 {
        read_line(&e, l);
    }
    read_line(&e, 0);
    read_line(&e, 1);
    read_line(&e, 1);
    read_line(&e, 4);
    assert_eq!(lines(&e), [1, 2, 3, 4], "line 0 was read again only once");
    read_line(&e, 5);
    assert_eq!(lines(&e), [1, 3, 4, 5]);
    assert_eq!(index(&e), [4, 3, 1, 2, 2, 1, 0, 0]);
}

fn the_main_queue_gives_up_what_is_read_least() {
    let rig = Rig::new(0);
    let (e, _) = rig.open();
    // Prefetched lines go to the main queue at once; nothing is left for the small one.
    for l in 0..4 {
        e.prefetch(l * LINE, LINE).unwrap();
    }
    assert_eq!(index(&e), [4, 0, 4, 0, 0, 0, 0, 0]);
    for l in [0, 0, 2, 2] {
        read_line(&e, l); // the first read of a prefetched block is no second one
    }
    e.prefetch(4 * LINE, LINE).unwrap();
    assert_eq!(lines(&e), [0, 2, 3, 4], "line 1 is the oldest of those never read");
    e.prefetch(5 * LINE, LINE).unwrap();
    assert_eq!(lines(&e), [0, 2, 4, 5]);
    // Lines that leave the main queue are not remembered.
    assert_eq!(index(&e), [4, 0, 4, 0, 2, 0, 0, 0]);
}

fn writes_and_trims_drop_the_blocks_they_touch() {
    let rig = Rig::new(0);
    let (e, _) = rig.open();
    read(&e, 0, 2 * LINE);
    // 512 bytes over a block boundary's two sides: two blocks.
    e.write(8 * KIB - 512, &[1u8; 1024], false).unwrap();
    assert_eq!((cached(&e, 0), cached(&e, 1)), (LINE - 8 * KIB, LINE));
    e.unmap(LINE - 4 * KIB, 8 * KIB).unwrap();
    assert_eq!((cached(&e, 0), cached(&e, 1)), (LINE - 12 * KIB, LINE - 4 * KIB));
    assert_eq!(index(&e)[0], 2);
    // The last block gone, the slot is free again.
    e.write(LINE, &vec![2u8; LINE as usize], false).unwrap();
    assert_eq!(cached(&e, 1), 0);
    assert_eq!(index(&e), [1, 1, 0, 0, 0, 0, 0, 0]);
    // What was dropped comes back with a read; a whole fetch unit is 64 KiB.
    let mut b = vec![0u8; 512];
    e.read(LINE, &mut b).unwrap();
    assert_eq!((b[0], cached(&e, 1)), (2, 64 * KIB));
}

fn lines_in_use_are_never_evicted() {
    let rig = Rig::new(0);
    let (e, _) = rig.open();
    for l in 0..4 {
        read_line(&e, l);
    }
    let mut pieces = Vec::new();
    let all = e.plan_hits(0, 4 * LINE, &mut pieces).expect("everything is cached");
    read_line(&e, 4); // served, but there is no slot to keep it in
    assert_eq!(lines(&e), [0, 1, 2, 3]);
    assert_eq!(index(&e), [4, 4, 0, 0, 0, 0, 0, 1]);
    e.finish_hits(all, HitEnd::Read);

    let one = e.plan_hits(LINE, 4 * KIB, &mut pieces).expect("line 1 is cached");
    for l in 4..12 {
        read_line(&e, l);
    }
    assert!(lines(&e).contains(&1));
    e.finish_hits(one, HitEnd::Dropped);
    assert_eq!(index(&e)[7], 1);
}

/// The saved map as it is on the device: the superblock that points to it, and its entries' bytes.
fn saved(ssd: &MemStorage) -> (Superblock, Vec<u8>) {
    let sb = read_superblock(ssd).unwrap();
    let area = sb.layout.checkpoint_offsets[sb.checkpoint_copy as usize];
    let mut b = vec![0u8; 8192];
    ssd.read_at(area, &mut b).unwrap();
    let entries = b.split_off(4096);
    assert!(b == checkpoint_header(sb.sequence, sb.checkpoint_entries, sb.checkpoint_crc));
    let (used, rest) = entries.split_at(sb.checkpoint_entries as usize * 32);
    assert_eq!(crc(used), sb.checkpoint_crc);
    assert!(rest.iter().all(|&x| x == 0));
    (sb, used.to_vec())
}

/// The (line, queue, frequency) of each saved entry; queue 1 is the small one, 2 the main one.
fn queues(rig: &Rig) -> Vec<(u64, u8, u8)> {
    let (_, map) = saved(&rig.ssd);
    map.chunks(32).map(MapEntry::decode).map(|e| (e.line, e.queue, e.freq)).collect()
}

fn the_map_keeps_queues_and_frequencies() {
    let rig = Rig::new(0);
    let (e, _) = rig.open();
    for l in [0, 0, 0, 0, 0, 0, 1, 2, 2] {
        read_line(&e, l);
    }
    // Prefetched: a new line, and one that was read.
    e.prefetch(3 * LINE, LINE).unwrap();
    e.prefetch(2 * LINE, LINE).unwrap();
    assert_eq!(index(&e), [4, 2, 2, 0, 0, 1, 0, 0]);
    e.close().unwrap();
    // Reading again counts up to 3, and a prefetched line has at least 2.
    assert_eq!(queues(&rig), [(0, 1, 3), (1, 1, 0), (3, 2, 2), (2, 2, 2)]);
}

/// Lines 0 to 4 as in `lines_read_again_outlive_a_scan`, with line 3 read in part.
fn fill_and_close(rig: &Rig) {
    let (e, _) = rig.open();
    for l in 0..3 {
        read_line(&e, l);
    }
    read(&e, 3 * LINE + 64 * KIB, 4 * KIB);
    read_line(&e, 0);
    read_line(&e, 4);
    e.close().unwrap();
    e.close().unwrap(); // closing again changes nothing
}

fn a_close_saves_the_map() {
    let rig = Rig::new(0);
    fill_and_close(&rig);
    let (sb, map) = saved(&rig.ssd);
    // Created with sequence 1, opened with 2, closed with 3: an odd one's map is in the second area.
    assert_eq!((sb.sequence, sb.state, sb.checkpoint_copy, sb.checkpoint_entries), (3, 1, 1, 4));
    // Slots are given out from 0 up; line 4 got line 1's.
    let mut want = Vec::new();
    for (line, valid, referenced, slot, freq, queue) in [
        (2u64, u64::MAX, u64::MAX, 2u32, 0u8, 1u8),
        (3, 0xffff << 16, 1 << 16, 3, 0, 1),
        (4, u64::MAX, u64::MAX, 1, 0, 1),
        (0, u64::MAX, u64::MAX, 0, 1, 2),
    ] {
        want.extend(line.to_le_bytes());
        want.extend(valid.to_le_bytes());
        want.extend(referenced.to_le_bytes());
        want.extend(slot.to_le_bytes());
        want.extend([freq, queue, 0, 0]);
    }
    assert_eq!(map, want);
}

fn a_warm_start_goes_on_where_the_close_was() {
    let rig = Rig::new(0);
    fill_and_close(&rig);
    let (e, rep) = rig.open();
    assert_eq!((rep.warm, rep.cold_reason.as_str(), rep.lines), (true, "", 4));
    assert_eq!(index(&e), [4, 3, 1, 0, 0, 0, 0, 0]);
    read_line(&e, 0);
    read_line(&e, 4);
    assert_eq!(e.stats().nas_reads, 0, "both came from the cache");
    // Line 2 is the oldest of the small queue, and line 3 the next.
    read_line(&e, 5);
    read_line(&e, 6);
    assert_eq!(lines(&e), [0, 4, 5, 6]);
    // A start after a crash trusts no map.
    drop(e);
    let (e, rep) = rig.open();
    assert_eq!((rep.warm, rep.cold_reason.as_str(), rep.lines), (false, "the cache was not closed cleanly", 0));
    assert_eq!(index(&e), [0; 8]);
}

fn entry(line: u64, slot: u32) -> MapEntry {
    MapEntry { line, valid: 0xff, referenced: 0x0f, slot, freq: 3, queue: 2 }
}

/// Opens a cache whose saved map holds `entries`.
fn open_with_map(entries: &[MapEntry]) -> (Engine, OpenReport) {
    let rig = Rig::new(0);
    rig.open().0.close().unwrap();
    let (mut sb, _) = saved(&rig.ssd);
    let mut map = vec![0u8; entries.len() * 32];
    for (e, b) in entries.iter().zip(map.chunks_mut(32)) {
        e.encode(b);
    }
    sb.checkpoint_entries = entries.len() as u64;
    sb.checkpoint_crc = crc(&map);
    map.resize(4096, 0);
    let area = sb.layout.checkpoint_offsets[sb.checkpoint_copy as usize];
    let header = checkpoint_header(sb.sequence, sb.checkpoint_entries, sb.checkpoint_crc);
    rig.ssd.write_at(area, &header).unwrap();
    rig.ssd.write_at(area + 4096, &map).unwrap();
    write_superblock(&*rig.ssd, &sb).unwrap();
    rig.open()
}

fn a_saved_map_is_checked_before_it_is_used() {
    let (e, rep) = open_with_map(&[]);
    assert_eq!((rep.warm, rep.lines, index(&e)), (true, 0, [0; 8]));
    // The last line and the last slot there are.
    let (e, rep) = open_with_map(&[MapEntry { queue: 1, ..entry(15, 3) }, entry(0, 0)]);
    assert_eq!((rep.warm, rep.lines, index(&e)), (true, 2, [2, 1, 1, 0, 0, 0, 0, 0]));
    assert_eq!((cached(&e, 15), cached(&e, 0)), (32 * KIB, 32 * KIB));

    let ok = entry(1, 1);
    for (bad, why) in [
        (entry(2, 4), "slot 4 is out of range or used twice"),
        (entry(2, 1), "slot 1 is out of range or used twice"),
        (entry(16, 0), "line 16 is out of range or cached twice"),
        (entry(1, 0), "line 1 is out of range or cached twice"),
        (MapEntry { valid: 0, referenced: 0, ..entry(2, 0) }, "line 2 has an invalid entry"),
        (MapEntry { freq: 4, ..entry(2, 0) }, "line 2 has an invalid entry"),
        (MapEntry { referenced: 0x100, ..entry(2, 0) }, "line 2 has an invalid entry"),
        (MapEntry { queue: 0, ..entry(2, 0) }, "line 2 is in unknown queue 0"),
        (MapEntry { queue: 3, ..entry(2, 0) }, "line 2 is in unknown queue 3"),
    ] {
        let (e, rep) = open_with_map(&[ok, bad]);
        assert_eq!(rep.cold_reason, format!("the saved cache map is invalid: {why}"));
        assert_eq!((rep.warm, rep.lines, index(&e)), (false, 0, [0; 8]), "nothing of it is kept: {why}");
        read_line(&e, 1);
    }
}

/// (ranges, bytes) of the disk whose newest data is in the log.
fn dirty(e: &Engine) -> (u64, u64) {
    let l = e.stats().log;
    (l.dirty_extents, l.dirty_bytes)
}

/// Writes `len` bytes whose sectors hold `v`, `v + 1` and so on, so that data
/// taken from the wrong place in the log is seen.
fn put(e: &Engine, off: u64, len: u64, v: u8) {
    let data: Vec<u8> = (0..len).map(|i| v + (i / 512) as u8).collect();
    e.write(off, &data, false).unwrap();
}

/// Reads `[0, len)`: the value each 512-byte sector holds.
fn sectors(e: &Engine, len: u64) -> Vec<u8> {
    let mut b = vec![0u8; len as usize];
    e.read(0, &mut b).unwrap();
    b.chunks(512)
        .map(|c| {
            assert!(c.iter().all(|&x| x == c[0]), "a torn sector");
            c[0]
        })
        .collect()
}

/// Reads `[0, len)` and gives its runs of equal bytes as (value, length in 512-byte sectors).
fn runs(e: &Engine, len: u64) -> Vec<(u8, u64)> {
    let mut b = vec![0u8; len as usize];
    e.read(0, &mut b).unwrap();
    let mut out: Vec<(u8, u64)> = Vec::new();
    for c in b.chunks(512) {
        assert!(c.iter().all(|&x| x == c[0]));
        match out.last_mut() {
            Some(l) if l.0 == c[0] => l.1 += 1,
            _ => out.push((c[0], 1)),
        }
    }
    out
}

fn newer_writes_and_trims_split_older_ones() {
    let rig = Rig::new(1);
    let (e, rep) = rig.open();
    assert_eq!((rep.write_back, rep.log_records, dirty(&e)), (true, 0, (0, 0)));
    let nas = original(8 * KIB);
    put(&e, 0, 8 * KIB, 10);
    assert_eq!(dirty(&e), (1, 8 * KIB));
    put(&e, 2 * KIB, 2 * KIB, 30); // inside: three ranges
    assert_eq!(dirty(&e), (3, 8 * KIB));
    e.unmap(3 * KIB, 2 * KIB).unwrap(); // over the end of one and the start of the next
    assert_eq!(dirty(&e), (4, 8 * KIB));
    put(&e, 8 * KIB, 512, 40); // next to it, not over it
    assert_eq!(dirty(&e), (5, 8 * KIB + 512));
    let mut want = vec![10, 11, 12, 13, 30, 31, 0, 0, 0, 0, 20, 21, 22, 23, 24, 25, 40];
    want.extend([nas; 7]);
    assert_eq!(sectors(&e, 12 * KIB), want);
    put(&e, 1536, 4 * KIB, 50); // over whole ranges and parts of two
    assert_eq!(dirty(&e), (4, 8 * KIB + 512));
    want.splice(3..11, 50..58);
    assert_eq!(sectors(&e, 12 * KIB), want);
    assert_eq!(rig.on_nas(0), original(0), "nothing was written back yet");

    // The log alone gives the same map after a crash.
    drop(e);
    let (_, pending) = pending_log(&*rig.ssd).unwrap();
    assert_eq!(pending, PendingLog { records: 5, dirty_bytes: 8 * KIB + 512 });
    let (e, rep) = rig.open();
    assert_eq!((rep.log_records, rep.log_dirty_bytes, dirty(&e)), (5, 8 * KIB + 512, (4, 8 * KIB + 512)));
    assert_eq!(sectors(&e, 12 * KIB), want);

    // Written back, no range is dirty, and the NAS has what was read.
    e.drain().unwrap();
    assert_eq!(dirty(&e), (0, 0));
    assert_eq!(sectors(&e, 12 * KIB), want);
    let on_nas: Vec<u8> = (0..24).map(|i| rig.on_nas(i * 512)).collect();
    assert_eq!(on_nas, want);
    e.close().unwrap();
    match read_image(&*rig.nas).unwrap() {
        ImageState::Formatted { header, .. } => assert_eq!(header.flags, 0, "the volume is released"),
        ImageState::Blank => panic!("the volume header is gone"),
    }
    assert_eq!(pending_log(&*rig.ssd).unwrap().1, PendingLog::default());
}

fn dirty_blocks_are_not_cached_from_the_nas() {
    let rig = Rig::new(1);
    let (e, _) = rig.open();
    read_line(&e, 0);
    put(&e, 4 * KIB, 512, 1);
    let s = e.stats();
    assert_eq!((s.index.used, s.log.dirty_extents), (1, 1));
    let mut pieces = Vec::new();
    assert!(e.plan_hits(4 * KIB, 4 * KIB, &mut pieces).is_none(), "its newest data is in the log");
    let clean = e.plan_hits(8 * KIB, 4 * KIB, &mut pieces).expect("the block after it is cached");
    e.finish_hits(clean, HitEnd::Read);
    // The rest of the block comes from the NAS, again and again, until the write is on it.
    for _ in 0..2 {
        let before = e.stats().nas_reads;
        assert_eq!(runs(&e, 8 * KIB), [(original(0), 8), (1, 1), (original(4 * KIB), 7)]);
        assert_eq!(e.stats().nas_reads, before + 1);
    }
    // Written back, the block is cached as it is on the NAS.
    e.drain().unwrap();
    let before = e.stats().nas_reads;
    assert_eq!(runs(&e, 8 * KIB), [(original(0), 8), (1, 1), (original(4 * KIB), 7)]);
    assert_eq!((dirty(&e), e.stats().nas_reads), ((0, 0), before));
}

/// A log written by hand, byte for byte what the format says, with several entries in one record.
fn a_record_of_several_entries_is_replayed_in_order() {
    let rig = Rig::new(1);
    drop(rig.open()); // ties the volume to this cache; the first boot
    let mut data = vec![5u8; 4096];
    data.extend([6u8; 1024]);
    data.resize(8192, 0);
    let kinds = [(0, 4096, Kind::Write), (1024, 1024, Kind::Trim), (1536, 1024, Kind::Write)];
    let h = Header {
        cache_uuid: CACHE,
        seq: 1,
        lsn: 0,
        epoch: 1,
        boot: 1,
        data_len: 8192,
        data_crc: crc(&data),
        entries: kinds.map(|(off, len, kind)| Entry { off, len, kind }).to_vec(),
    };
    let mut b = vec![0u8; 4096];
    h.encode(&mut b);
    b.extend(data);
    let log = read_superblock(&*rig.ssd).unwrap().layout.log_offset;
    rig.ssd.write_at(log, &b).unwrap();

    let (e, rep) = rig.open();
    assert_eq!((rep.log_records, rep.log_dirty_bytes), (1, 4096));
    // The later entry of a record wins over the earlier ones.
    let want = [(5, 2), (0, 1), (6, 2), (5, 3)];
    assert_eq!(runs(&e, 4 * KIB), want);
    e.drain().unwrap();
    assert_eq!(runs(&e, 4 * KIB), want);
    assert_eq!([0, 1024, 1536, 2560].map(|at| rig.on_nas(at)), [5, 0, 6, 5]);
}

pub fn tests() -> Vec<(&'static str, fn())> {
    vec![
        ("lines_read_again_outlive_a_scan", lines_read_again_outlive_a_scan),
        ("reading_through_a_line_in_pieces_counts_once", reading_through_a_line_in_pieces_counts_once),
        ("a_line_may_need_more_reads_to_be_promoted", a_line_may_need_more_reads_to_be_promoted),
        ("the_main_queue_gives_up_what_is_read_least", the_main_queue_gives_up_what_is_read_least),
        ("writes_and_trims_drop_the_blocks_they_touch", writes_and_trims_drop_the_blocks_they_touch),
        ("lines_in_use_are_never_evicted", lines_in_use_are_never_evicted),
        ("the_map_keeps_queues_and_frequencies", the_map_keeps_queues_and_frequencies),
        ("a_close_saves_the_map", a_close_saves_the_map),
        ("a_warm_start_goes_on_where_the_close_was", a_warm_start_goes_on_where_the_close_was),
        ("a_saved_map_is_checked_before_it_is_used", a_saved_map_is_checked_before_it_is_used),
        ("newer_writes_and_trims_split_older_ones", newer_writes_and_trims_split_older_ones),
        ("dirty_blocks_are_not_cached_from_the_nas", dirty_blocks_are_not_cached_from_the_nas),
        ("a_record_of_several_entries_is_replayed_in_order", a_record_of_several_entries_is_replayed_in_order),
    ]
}
