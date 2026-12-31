//! The read cache of a write-through engine: what a miss brings in, what a
//! write or a TRIM drops, reads planned for the caller, and the errors.

use cachedisk_engine::format::{self, IMAGE_DATA_OFFSET};
use cachedisk_engine::{
    create_cache, fault_of, format_image, set_warning_sink, Engine, HitEnd, HitPiece, ImageParams, MemStorage, Options,
    Stats, Storage, Uuid,
};
use std::io;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
const LINE: u64 = 256 * KIB;

/// The byte the disk holds at `i` before anything is written.
fn byte_at(i: u64) -> u8 {
    ((i / 512) * 7 + i % 251) as u8
}

fn pattern(off: u64, len: u64) -> Vec<u8> {
    (off..off + len).map(byte_at).collect()
}

/// A volume of `virtual_mib` MiB that holds the pattern, and an empty
/// write-through cache device.
fn setup(virtual_mib: u64, cache_mib: u64) -> (Arc<MemStorage>, Arc<MemStorage>) {
    let nas = Arc::new(MemStorage::new(IMAGE_DATA_OFFSET + virtual_mib * MIB, 4096));
    let p = ImageParams {
        image_uuid: Uuid::from_random([7; 16]),
        virtual_size: None,
        label: "reads".into(),
        discard: false,
    };
    format_image(&*nas, &p).unwrap();
    nas.write_at(IMAGE_DATA_OFFSET, &pattern(0, virtual_mib * MIB)).unwrap();
    let ssd = Arc::new(MemStorage::new(cache_mib * MIB, 4096));
    create_cache(&*ssd, Uuid::from_random([9; 16])).unwrap();
    (nas, ssd)
}

/// NAS requests run on the caller's thread.
fn inline() -> Options {
    Options { nas_wait: Duration::ZERO, ..Options::default() }
}

fn open(nas: &Arc<MemStorage>, ssd: &Arc<MemStorage>, opts: Options) -> Engine {
    Engine::open(nas.clone(), ssd.clone(), opts).unwrap().0
}

fn read(e: &Engine, off: u64, len: u64) -> Vec<u8> {
    let mut b = vec![0xccu8; len as usize];
    e.read(off, &mut b).unwrap();
    b
}

/// Reads a range, checks it against `want`, and returns what the read added
/// to the counters.
fn counted(e: &Engine, off: u64, want: &[u8]) -> Stats {
    let before = e.stats();
    assert!(read(e, off, want.len() as u64) == want, "{} bytes at {off} differ", want.len());
    e.stats().since(&before)
}

fn a_miss_brings_in_whole_units_and_the_next_read_hits() {
    let (nas, ssd) = setup(4, 8);
    let e = open(&nas, &ssd, inline());
    assert_eq!((e.virtual_size(), e.fetch_unit(), e.write_back()), (4 * MIB, 64 * KIB, false));

    let d = counted(&e, 4096, &pattern(4096, 8192));
    assert_eq!((d.read_ops, d.read_bytes), (1, 8192));
    assert_eq!((d.miss_bytes, d.hit_bytes), (8192, 0));
    assert_eq!((d.nas_read_bytes, d.fill_bytes), (64 * KIB, 64 * KIB));

    // Another part of the unit, then 512 bytes inside a block.
    let d = counted(&e, 32 * KIB, &pattern(32 * KIB, 32 * KIB));
    assert_eq!((d.miss_bytes, d.hit_bytes, d.nas_read_bytes), (0, 32 * KIB, 0));
    let d = counted(&e, 4096 + 512, &pattern(4096 + 512, 512));
    assert_eq!((d.miss_bytes, d.hit_bytes, d.nas_read_bytes), (0, 512, 0));

    // Half in the cached unit, half in the next one.
    let d = counted(&e, 60 * KIB, &pattern(60 * KIB, 8 * KIB));
    assert_eq!((d.miss_bytes, d.hit_bytes, d.nas_read_bytes), (4096, 4096, 64 * KIB));

    // Across a cache line's end: a unit of each line.
    let d = counted(&e, LINE - 512, &pattern(LINE - 512, 1024));
    assert_eq!((d.miss_bytes, d.nas_read_bytes), (1024, 128 * KIB));
    assert_eq!(e.stats().index.used, 2);
    e.close().unwrap();
}

fn the_fetch_unit_option_sets_what_a_miss_brings_in() {
    for unit in [4 * KIB, 256 * KIB] {
        let (nas, ssd) = setup(4, 8);
        let e = open(&nas, &ssd, Options { fetch_unit: unit as u32, ..inline() });
        assert_eq!(e.fetch_unit(), unit);
        let d = counted(&e, MIB + 8192, &pattern(MIB + 8192, 512));
        assert_eq!((d.miss_bytes, d.nas_read_bytes), (512, unit));
        let c = e.count_cached(&[(MIB, MIB)]).unwrap();
        assert_eq!((c.bytes, c.present), (MIB, unit));
        e.close().unwrap();
    }
}

fn requests_at_the_edges_of_the_disk() {
    let (nas, ssd) = setup(2, 8);
    let e = open(&nas, &ssd, inline());
    assert_eq!(read(&e, 2 * MIB - 512, 512), pattern(2 * MIB - 512, 512));
    let before = e.stats();
    // Empty requests are taken anywhere on the disk, its end included, and
    // are not counted.
    e.read(0, &mut []).unwrap();
    e.read(2 * MIB, &mut []).unwrap();
    e.write(2 * MIB, &[], false).unwrap();
    e.unmap(2 * MIB, 0).unwrap();
    assert_eq!(e.stats().since(&before).read_ops, 0);
    assert_eq!(e.stats().since(&before).write_ops, 0);
    assert_eq!(e.stats().since(&before).unmap_ops, 0);

    let mut b = [0u8; 1024];
    let refused = |r: io::Result<()>, msg: &str| {
        let err = r.unwrap_err();
        assert_eq!((err.kind(), err.to_string().as_str()), (io::ErrorKind::InvalidInput, msg));
    };
    refused(e.read(100, &mut b[..512]), "I/O at 100 of 512 bytes is not in whole 512-byte blocks");
    refused(e.read(512, &mut b[..100]), "I/O at 512 of 100 bytes is not in whole 512-byte blocks");
    refused(e.read(2 * MIB - 512, &mut b), "I/O at 2096640 of 1024 bytes is beyond the end of the disk");
    refused(e.write(2 * MIB, &b[..512], false), "I/O at 2097152 of 512 bytes is beyond the end of the disk");
    refused(e.unmap(0, 2 * MIB + 512), "I/O at 0 of 2097664 bytes is beyond the end of the disk");
    refused(
        e.unmap(u64::MAX - 511, 1024),
        "I/O at 18446744073709551104 of 1024 bytes is beyond the end of the disk",
    );
    e.close().unwrap();
}

fn a_write_drops_only_the_blocks_it_changes() {
    let (nas, ssd) = setup(2, 8);
    let e = open(&nas, &ssd, inline());
    let mut model = pattern(0, 64 * KIB);
    read(&e, 0, 64 * KIB);
    e.write(8192, &[0x11; 4096], false).unwrap();
    model[8192..12288].fill(0x11);
    let mut on_nas = vec![0u8; 64 * KIB as usize];
    nas.read_at(IMAGE_DATA_OFFSET, &mut on_nas).unwrap();
    assert!(on_nas == model, "a write-through write is on the NAS when it returns");
    let d = counted(&e, 0, &model);
    assert_eq!((d.hit_bytes, d.miss_bytes), (60 * KIB, 4096));
    let d = counted(&e, 0, &model);
    assert_eq!((d.hit_bytes, d.miss_bytes), (64 * KIB, 0));

    // 1 KiB across a block's end: both blocks are dropped, and the rest of
    // both NAS sectors keeps its data.
    e.write(16384 - 512, &[0x22; 1024], true).unwrap();
    model[16384 - 512..16384 + 512].fill(0x22);
    let st = e.stats();
    assert_eq!((st.write_ops, st.write_bytes, st.rmw_ops), (2, 5120, 1));
    let d = counted(&e, 0, &model);
    assert_eq!((d.hit_bytes, d.miss_bytes), (56 * KIB, 8192));
    nas.read_at(IMAGE_DATA_OFFSET, &mut on_nas).unwrap();
    assert!(on_nas == model);
    e.close().unwrap();
}

fn a_trim_drops_cached_blocks_and_trims_whole_sectors() {
    let (nas, ssd) = setup(2, 8);
    let e = open(&nas, &ssd, inline());
    let mut model = pattern(0, 64 * KIB);
    read(&e, 0, 64 * KIB);
    // From the middle of block 1 to the middle of block 4.
    e.unmap(4096 + 512, 3 * 4096).unwrap();
    model[8192..16384].fill(0);
    let d = counted(&e, 0, &model);
    assert_eq!((d.hit_bytes, d.miss_bytes), (48 * KIB, 16 * KIB));
    // Inside one sector there is nothing to trim.
    e.unmap(32 * KIB + 512, 1024).unwrap();
    counted(&e, 0, &model);
    assert_eq!((e.stats().unmap_ops, e.stats().trim_errors), (2, 0));
    // A TRIM the NAS refuses is not an error.
    nas.faults.fail_trims.store(true, SeqCst);
    e.unmap(0, 4096).unwrap();
    assert_eq!(e.stats().trim_errors, 1);
    counted(&e, 0, &model);
    e.close().unwrap();
}

fn a_planned_read_is_counted_by_how_it_ended() {
    let (nas, ssd) = setup(2, 8);
    let e = open(&nas, &ssd, inline());
    let mut pieces = vec![HitPiece { dev_off: 1, at: 2, len: 3 }];
    assert!(e.plan_hits(0, 8192, &mut pieces).is_none());
    assert!(pieces.is_empty(), "a refused plan leaves no piece");
    read(&e, 0, 64 * KIB);
    let start = e.stats();

    let plan = e.plan_hits(4096, 8192, &mut pieces).unwrap();
    let mut got = vec![0u8; 8192];
    for p in &pieces {
        ssd.read_at(p.dev_off, &mut got[p.at..p.at + p.len]).unwrap();
    }
    assert!(got == pattern(4096, 8192));
    assert_eq!(e.stats().since(&start).read_ops, 0, "not counted before it ends");
    e.finish_hits(plan, HitEnd::Read);
    let d = e.stats().since(&start);
    assert_eq!((d.read_ops, d.direct_reads, d.read_bytes, d.hit_bytes), (1, 1, 8192, 8192));

    let plan = e.plan_hits(0, 4096, &mut pieces).unwrap();
    e.finish_hits(plan, HitEnd::Dropped);
    assert_eq!(e.stats().since(&start).read_ops, 1);

    let plan = e.plan_hits(4096, 4096, &mut pieces).unwrap();
    e.finish_hits(plan, HitEnd::Failed(io::Error::other("gone")));
    let d = e.stats().since(&start);
    assert_eq!((d.read_ops, d.direct_reads, d.ssd_read_errors), (1, 1, 1));
    // Only the failed block left the cache.
    assert!(e.plan_hits(4096, 4096, &mut pieces).is_none());
    let d = counted(&e, 0, &pattern(0, 64 * KIB));
    assert_eq!((d.hit_bytes, d.miss_bytes), (60 * KIB, 4096));
    // A plan refused after a good one empties the list again.
    let plan = e.plan_hits(4096, 4096, &mut pieces).unwrap();
    assert_eq!(pieces.iter().map(|p| p.len).sum::<usize>(), 4096);
    e.finish_hits(plan, HitEnd::Read);
    assert!(e.plan_hits(MIB, 4096, &mut pieces).is_none() && pieces.is_empty());
    assert!(e.cache_reader().is_none(), "memory has no file to hand out");
    e.close().unwrap();
}

fn a_closed_engine_refuses_requests_and_closes_again() {
    let (nas, ssd) = setup(2, 8);
    let e = open(&nas, &ssd, inline());
    read(&e, 0, 4096);
    e.close().unwrap();
    let flushes = ssd.io.flushes.load(SeqCst);
    e.close().unwrap();
    assert_eq!(ssd.io.flushes.load(SeqCst), flushes, "the second close does nothing");
    let mut b = [0u8; 512];
    for r in [
        e.read(0, &mut b),
        e.read(0, &mut []),
        e.write(0, &b, false),
        e.flush(),
        e.unmap(0, 512),
        e.prefetch(0, 4096).map(|_| ()),
        e.count_cached(&[]).map(|_| ()),
    ] {
        let err = r.unwrap_err();
        assert_eq!((err.kind(), err.to_string().as_str()), (io::ErrorKind::NotConnected, "the cache engine is closed"));
    }
    assert!(e.plan_hits(0, 4096, &mut Vec::new()).is_none());
    // A request that is wrong in itself is still refused as such.
    assert_eq!(e.read(1, &mut b).unwrap_err().kind(), io::ErrorKind::InvalidInput);
}

fn a_small_cache_evicts_and_still_reads_right() {
    let (nas, ssd) = setup(16, 5);
    let e = open(&nas, &ssd, inline());
    let slots = format::read_superblock(&*ssd).unwrap().layout.slots;
    assert_eq!(e.stats().index.slots, slots);
    assert!(slots < 64, "the disk's 64 lines do not fit");
    for _ in 0..2 {
        for at in (0..16 * MIB).step_by(LINE as usize) {
            assert!(read(&e, at, LINE) == pattern(at, LINE), "line at {at}");
        }
    }
    let ix = e.stats().index;
    assert_eq!(ix.used, slots);
    assert!(ix.evictions >= 64 - slots, "{ix:?}");
    let c = e.count_cached(&[(0, 16 * MIB)]).unwrap();
    assert_eq!((c.present, c.lines, c.new_lines), (slots * LINE, 64, 64 - slots));
    e.close().unwrap();
}

static WARNED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn warned(msg: &str) {
    WARNED.lock().unwrap().push(msg.to_string());
}

fn cache_device_errors_are_worked_around_with_a_warning() {
    set_warning_sink(warned);
    set_warning_sink(|_| panic!("only the first sink counts"));
    let (nas, ssd) = setup(2, 8);
    let e = open(&nas, &ssd, inline());
    let data = format::read_superblock(&*ssd).unwrap().layout.data_offset;
    ssd.faults.fail_writes.store(true, SeqCst);
    assert_eq!(read(&e, 0, 4096), pattern(0, 4096));
    ssd.faults.fail_writes.store(false, SeqCst);
    assert_eq!(e.count_cached(&[(0, 64 * KIB)]).unwrap().present, 0);
    assert_eq!(read(&e, 0, 4096), pattern(0, 4096));
    ssd.faults.fail_reads.store(true, SeqCst);
    assert_eq!(read(&e, 0, 8192), pattern(0, 8192));
    ssd.faults.fail_reads.store(false, SeqCst);
    let st = e.stats();
    assert_eq!((st.ssd_write_errors, st.ssd_read_errors, st.warnings), (1, 1, 2));
    // The first line of an empty cache is in the first slot.
    assert_eq!(
        *WARNED.lock().unwrap(),
        [
            format!("cache write of 65536 bytes at {data} failed: injected write failure"),
            format!("cache read of 8192 bytes at {data} failed, reading the NAS instead: injected read failure"),
        ]
    );
    let d = counted(&e, 0, &pattern(0, 64 * KIB));
    assert_eq!((d.hit_bytes, d.miss_bytes), (56 * KIB, 8192));
    e.close().unwrap();
}

fn a_nas_read_error_reaches_the_reader_and_caches_nothing() {
    let (nas, ssd) = setup(2, 8);
    let e = open(&nas, &ssd, inline());
    read(&e, 0, 4096);
    *nas.faults.bad_range.lock().unwrap() = Some((IMAGE_DATA_OFFSET, IMAGE_DATA_OFFSET + 2 * MIB));
    let mut b = [0u8; 4096];
    let err = e.read(MIB, &mut b).unwrap_err();
    assert_eq!((fault_of(&err), err.to_string().as_str()), (None, "injected read failure"));
    assert_eq!(e.count_cached(&[(MIB, 64 * KIB)]).unwrap().present, 0);
    assert_eq!(read(&e, 4096, 4096), pattern(4096, 4096), "cached data needs no NAS");
    *nas.faults.bad_range.lock().unwrap() = None;
    assert_eq!(read(&e, MIB, 4096), pattern(MIB, 4096));
    e.close().unwrap();
}

pub fn tests() -> Vec<(&'static str, fn())> {
    vec![
        ("a_miss_brings_in_whole_units_and_the_next_read_hits", a_miss_brings_in_whole_units_and_the_next_read_hits),
        ("the_fetch_unit_option_sets_what_a_miss_brings_in", the_fetch_unit_option_sets_what_a_miss_brings_in),
        ("requests_at_the_edges_of_the_disk", requests_at_the_edges_of_the_disk),
        ("a_write_drops_only_the_blocks_it_changes", a_write_drops_only_the_blocks_it_changes),
        ("a_trim_drops_cached_blocks_and_trims_whole_sectors", a_trim_drops_cached_blocks_and_trims_whole_sectors),
        ("a_planned_read_is_counted_by_how_it_ended", a_planned_read_is_counted_by_how_it_ended),
        ("a_closed_engine_refuses_requests_and_closes_again", a_closed_engine_refuses_requests_and_closes_again),
        ("a_small_cache_evicts_and_still_reads_right", a_small_cache_evicts_and_still_reads_right),
        ("cache_device_errors_are_worked_around_with_a_warning", cache_device_errors_are_worked_around_with_a_warning),
        ("a_nas_read_error_reaches_the_reader_and_caches_nothing", a_nas_read_error_reaches_the_reader_and_caches_nothing),
    ]
}
