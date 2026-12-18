//! Reads planned with `Engine::plan_hits` and read from the cache device by
//! the caller: which reads qualify, where their pieces are, what the plan
//! pins, and that such reads always return what `Engine::read` would.

use cachedisk_engine::format::IMAGE_DATA_OFFSET;
use cachedisk_engine::storage::{MemStorage, Storage};
use cachedisk_engine::{
    create_cache, create_cache_with_log, format_image, Engine, HitEnd, HitPiece, HitPlan, ImageParams, Options, Step,
    Uuid,
};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const MIB: u64 = 1 << 20;
const LINE: u64 = 256 << 10;

/// xorshift64*.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn fill(&mut self, b: &mut [u8]) {
        for c in b.chunks_mut(8) {
            let v = self.next().to_le_bytes();
            c.copy_from_slice(&v[..c.len()]);
        }
    }
}

/// A NAS volume of `virtual_mib` MiB filled with random data, and a cache
/// device of `cache_mib` MiB, with a write log of `log_mib` MiB unless 0.
fn setup(virtual_mib: u64, cache_mib: u64, log_mib: u64) -> (Arc<MemStorage>, Arc<MemStorage>, Vec<u8>) {
    let nas = Arc::new(MemStorage::new(IMAGE_DATA_OFFSET + virtual_mib * MIB, 4096));
    let p = ImageParams {
        image_uuid: Uuid::from_random([7; 16]),
        virtual_size: None,
        label: "direct".into(),
        discard: false,
    };
    format_image(&*nas, &p).unwrap();
    let mut data = vec![0u8; (virtual_mib * MIB) as usize];
    Rng(0x5eed).fill(&mut data);
    nas.write_at(IMAGE_DATA_OFFSET, &data).unwrap();
    let ssd = Arc::new(MemStorage::new(cache_mib * MIB, 4096));
    if log_mib > 0 {
        create_cache_with_log(&*ssd, Uuid::from_random([9; 16]), log_mib * MIB).unwrap();
    } else {
        create_cache(&*ssd, Uuid::from_random([9; 16])).unwrap();
    }
    ssd.flush().unwrap();
    (nas, ssd, data)
}

/// Writeback timers short enough for tests.
fn fast() -> Options {
    Options {
        verify_interval: Duration::from_millis(20),
        idle_verify: Duration::from_millis(2),
        writeback_flush_interval: Duration::from_millis(1),
        ..Options::default()
    }
}

fn open(nas: &Arc<MemStorage>, ssd: &Arc<MemStorage>, opts: Options) -> Arc<Engine> {
    let (e, _) = Engine::open(nas.clone() as Arc<dyn Storage>, ssd.clone() as Arc<dyn Storage>, opts).unwrap();
    Arc::new(e)
}

fn read(e: &Engine, off: u64, len: u64) -> Vec<u8> {
    let mut b = vec![0u8; len as usize];
    e.read(off, &mut b).unwrap();
    b
}

/// Plans a read and, if it qualifies, reads its pieces from `ssd` as a
/// caller with its own I/O would, and finishes it.
fn direct(e: &Engine, ssd: &MemStorage, off: u64, len: u64) -> Option<Vec<u8>> {
    let mut pieces = Vec::new();
    let plan = e.plan_hits(off, len, &mut pieces)?;
    let mut b = vec![0u8; len as usize];
    check_pieces(&pieces, len);
    for p in &pieces {
        ssd.read_at(p.dev_off, &mut b[p.at..p.at + p.len]).unwrap();
    }
    e.finish_hits(plan, HitEnd::Read);
    Some(b)
}

/// The pieces cover the request once, in order, and are 4 KiB-aligned.
fn check_pieces(pieces: &[HitPiece], len: u64) {
    let mut at = 0;
    for p in pieces {
        assert_eq!(p.at, at, "{pieces:?}");
        assert!(p.len > 0 && p.len % 4096 == 0 && p.dev_off % 4096 == 0, "{pieces:?}");
        at += p.len;
    }
    assert_eq!(at as u64, len, "{pieces:?}");
}

fn plan(e: &Engine, off: u64, len: u64) -> Option<HitPlan> {
    e.plan_hits(off, len, &mut Vec::new())
}

#[test]
fn only_reads_wholly_in_the_cache_in_whole_blocks_qualify() {
    let (nas, ssd, data) = setup(16, 64, 0);
    let e = open(&nas, &ssd, Options::default());
    let size = data.len() as u64;
    // Nothing is cached yet.
    assert!(plan(&e, 0, 4096).is_none());
    // Cache 1 MiB at 1 MiB.
    assert_eq!(read(&e, MIB, MIB), &data[MIB as usize..2 * MIB as usize]);
    for (off, len) in [
        (MIB, 4096),
        (MIB, MIB),
        (MIB + LINE - 4096, 8192),
        (MIB + 3 * LINE + 4096, LINE - 4096),
        (2 * MIB - 4096, 4096),
    ] {
        let got = direct(&e, &ssd, off, len).unwrap_or_else(|| panic!("{len} bytes at {off} should be a direct read"));
        assert!(got == data[off as usize..(off + len) as usize], "{len} bytes at {off}");
    }
    for (off, len, why) in [
        (MIB + 512, 4096, "not at a 4 KiB boundary"),
        (MIB, 512, "not whole 4 KiB blocks"),
        (MIB, 0, "empty"),
        (MIB - 4096, 8192, "starts before the cached range"),
        (2 * MIB - 4096, 8192, "ends after the cached range"),
        (size - 4096, 8192, "beyond the end of the disk"),
        (u64::MAX - 4095, 4096, "beyond any disk"),
    ] {
        assert!(plan(&e, off, len).is_none(), "{len} bytes at {off}: {why}");
    }
    let st = e.stats();
    assert_eq!(st.direct_reads, 5);
    assert_eq!(st.ssd_read_errors, 0);
    // close() also checks, in debug builds, that nothing is pinned.
    e.close().unwrap();
}

#[test]
fn a_read_over_consecutive_slots_is_one_piece() {
    let (nas, ssd, data) = setup(16, 64, 0);
    let e = open(&nas, &ssd, Options::default());
    // A fresh cache hands out slots in order, so these lines are adjacent
    // on the cache device too.
    read(&e, 0, 4 * MIB);
    let mut pieces = Vec::new();
    let p = e.plan_hits(LINE / 2, 2 * MIB, &mut pieces).unwrap();
    check_pieces(&pieces, 2 * MIB);
    assert_eq!(pieces.len(), 1, "{pieces:?}");
    let mut b = vec![0u8; 2 * MIB as usize];
    ssd.read_at(pieces[0].dev_off, &mut b).unwrap();
    assert!(b == data[(LINE / 2) as usize..(LINE / 2 + 2 * MIB) as usize]);
    e.finish_hits(p, HitEnd::Read);
    // Lines cached in another order are separate pieces, each still right.
    for line in [9u64, 7, 8] {
        read(&e, 8 * MIB + line * LINE, LINE);
    }
    let got = direct(&e, &ssd, 8 * MIB + 7 * LINE, 3 * LINE).unwrap();
    assert!(got == data[(8 * MIB + 7 * LINE) as usize..(8 * MIB + 10 * LINE) as usize]);
    e.close().unwrap();
}

#[test]
fn data_in_the_write_log_is_never_read_directly() {
    let (nas, ssd, data) = setup(16, 64, 8);
    let e = open(&nas, &ssd, fast());
    read(&e, 0, 2 * MIB);
    assert!(direct(&e, &ssd, 0, 2 * MIB).is_some());
    // A write drops the cached copy of its blocks and puts its data in the log.
    let new = vec![0xabu8; 8192];
    e.write(LINE + 4096, &new, false).unwrap();
    assert!(plan(&e, LINE, LINE).is_none(), "the line holds logged data");
    assert!(plan(&e, LINE + 4096, 4096).is_none(), "logged data");
    // The rest of the cache is still read directly.
    assert!(direct(&e, &ssd, 0, LINE).unwrap() == data[..LINE as usize]);
    // Once written back, the blocks come back through a read.
    e.start().unwrap();
    let t0 = Instant::now();
    while e.stats().log.dirty_bytes > 0 {
        assert!(t0.elapsed() < Duration::from_secs(10), "writeback did not finish");
        thread::sleep(Duration::from_millis(2));
    }
    let mut model = data[LINE as usize..2 * LINE as usize].to_vec();
    model[4096..4096 + 8192].copy_from_slice(&new);
    assert!(read(&e, LINE, LINE) == model);
    assert!(direct(&e, &ssd, LINE, LINE).unwrap() == model);
    e.close().unwrap();
}

#[test]
fn a_failed_read_drops_its_blocks_so_the_next_read_gets_them_from_the_nas() {
    let (nas, ssd, data) = setup(16, 64, 0);
    let e = open(&nas, &ssd, Options::default());
    read(&e, 0, MIB);
    let p = plan(&e, LINE, 2 * LINE).unwrap();
    e.finish_hits(p, HitEnd::Failed(io::Error::other("bad sector")));
    assert!(plan(&e, LINE, 4096).is_none(), "the failed blocks are no longer cached");
    assert!(plan(&e, 3 * LINE - 4096, 4096).is_none());
    assert!(direct(&e, &ssd, 0, LINE).is_some(), "the rest still is");
    let before = e.stats();
    assert!(read(&e, LINE, 2 * LINE) == data[LINE as usize..3 * LINE as usize]);
    let after = e.stats().since(&before);
    assert_eq!(after.miss_bytes, 2 * LINE);
    assert!(direct(&e, &ssd, LINE, 2 * LINE).unwrap() == data[LINE as usize..3 * LINE as usize]);
    assert_eq!(e.stats().ssd_read_errors, 1);
    e.close().unwrap();
}

#[test]
fn a_dropped_read_only_unpins() {
    let (nas, ssd, _) = setup(16, 64, 0);
    let e = open(&nas, &ssd, Options::default());
    read(&e, 0, MIB);
    let before = e.stats();
    let p = plan(&e, 0, MIB).unwrap();
    e.finish_hits(p, HitEnd::Dropped);
    let after = e.stats().since(&before);
    assert_eq!((after.read_ops, after.direct_reads, after.hit_bytes), (0, 0, 0));
    assert!(plan(&e, 0, MIB).map(|p| e.finish_hits(p, HitEnd::Read)).is_some());
    // close() also checks, in debug builds, that nothing is pinned.
    e.close().unwrap();
}

#[test]
fn planned_lines_stay_cached_while_a_scan_evicts_everything_else() {
    // 8 MiB of cache for a 64 MiB disk.
    let (nas, ssd, data) = setup(64, 8 + 1, 0);
    let e = open(&nas, &ssd, Options::default());
    read(&e, 0, LINE);
    let mut pieces = Vec::new();
    let p = e.plan_hits(0, LINE, &mut pieces).unwrap();
    // Read the whole disk: every other line comes and goes.
    for off in (LINE..64 * MIB).step_by(MIB as usize) {
        read(&e, off, MIB.min(64 * MIB - off));
    }
    let mut b = vec![0u8; LINE as usize];
    ssd.read_at(pieces[0].dev_off, &mut b).unwrap();
    assert!(b == data[..LINE as usize], "the pinned line was reused while planned");
    e.finish_hits(p, HitEnd::Read);
    e.close().unwrap();
}

#[test]
fn close_waits_for_planned_reads_and_later_plans_are_refused() {
    let (nas, ssd, _) = setup(16, 64, 0);
    let e = open(&nas, &ssd, Options::default());
    read(&e, 0, MIB);
    let p = plan(&e, 0, MIB).unwrap();
    let closed = Arc::new(AtomicBool::new(false));
    let closer = {
        let (e, closed) = (e.clone(), closed.clone());
        thread::spawn(move || {
            e.close().unwrap();
            closed.store(true, SeqCst);
        })
    };
    thread::sleep(Duration::from_millis(100));
    assert!(!closed.load(SeqCst), "close went on while a planned read was in flight");
    assert!(plan(&e, 0, 4096).is_none(), "a read planned while closing");
    e.finish_hits(p, HitEnd::Read);
    closer.join().unwrap();
    assert!(closed.load(SeqCst));
    assert!(plan(&e, 0, 4096).is_none(), "a read planned after close");
}

#[test]
fn a_file_cache_device_hands_out_a_reader() {
    let mem = MemStorage::new(MIB, 4096);
    assert!(mem.reader().is_none());
    let dir = std::env::temp_dir().join(format!("cachedisk-direct-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = cachedisk_engine::FileStorage::create(&dir.join("cache"), MIB, 4096).unwrap();
    let block: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
    f.write_at(8192, &block).unwrap();
    match f.reader() {
        // A buffered Windows handle has no reader.
        None if cfg!(windows) => {}
        None => panic!("a file cache device has a reader"),
        Some(r) => {
            let r = r.unwrap();
            #[cfg(unix)]
            {
                let mut b = vec![0u8; 4096];
                std::os::unix::fs::FileExt::read_exact_at(&r, &mut b, 8192).unwrap();
                assert_eq!(b, block);
            }
            drop(r);
        }
    }
    drop(f);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Direct reads, plain reads and writes in random order, with writeback
/// running: a direct read, when there is one, always returns what a plain
/// read returns.
#[test]
fn random_direct_reads_match_a_model_with_writeback_running() {
    let (nas, ssd, mut model) = setup(16, 12, 4);
    let e = open(&nas, &ssd, fast());
    let stop = Arc::new(AtomicBool::new(false));
    let driver = {
        let (e, stop) = (e.clone(), stop.clone());
        thread::spawn(move || {
            while !stop.load(SeqCst) {
                match e.writeback_step() {
                    Ok(Step::Sent | Step::Flushed | Step::Verified) => {}
                    _ => thread::sleep(Duration::from_micros(200)),
                }
            }
        })
    };
    let size = model.len() as u64;
    let mut rng = Rng(0xd1ec7);
    let (mut direct_reads, mut refused) = (0, 0);
    for i in 0..6000 {
        let blocks = [1, 1, 2, 16, 64, 300][rng.below(6) as usize];
        let len = (blocks * 4096).min(size);
        let off = rng.below((size - len) / 4096 + 1) * 4096;
        match rng.below(10) {
            0..=1 => {
                let mut b = vec![0u8; len as usize];
                rng.fill(&mut b);
                e.write(off, &b, rng.below(8) == 0).unwrap();
                model[off as usize..(off + len) as usize].copy_from_slice(&b);
            }
            2..=4 => {
                assert!(read(&e, off, len) == model[off as usize..(off + len) as usize], "read {len} at {off}");
            }
            _ => match direct(&e, &ssd, off, len) {
                Some(b) => {
                    assert!(b == model[off as usize..(off + len) as usize], "direct read {len} at {off} (op {i})");
                    direct_reads += 1;
                }
                None => refused += 1,
            },
        }
    }
    stop.store(true, SeqCst);
    driver.join().unwrap();
    assert!(direct_reads > 300 && refused > 300, "{direct_reads} direct reads, {refused} refused");
    // close() also checks, in debug builds, that nothing is pinned.
    e.close().unwrap();
}

/// Direct reads of one region from several threads while other threads
/// scan and write the rest of the disk, evicting and filling lines all the
/// time: a direct read never returns another line's data.
fn direct_reads_race_evictions(log_mib: u64) {
    let (nas, ssd, data) = setup(64, 10, log_mib);
    let e = open(&nas, &ssd, if log_mib > 0 { fast() } else { Options::default() });
    if log_mib > 0 {
        e.start().unwrap();
    }
    let data = Arc::new(data);
    let hot = 2 * MIB; // [0, 2 MiB) is only ever read
    let stop = Arc::new(AtomicBool::new(false));
    let mut threads = Vec::new();
    for t in 0..3u64 {
        let (e, ssd, data, stop) = (e.clone(), ssd.clone(), data.clone(), stop.clone());
        threads.push(thread::spawn(move || {
            let mut rng = Rng(0xabc + t);
            let (mut hits, mut misses) = (0u64, 0u64);
            while !stop.load(SeqCst) {
                let len = [4096, 16384, 65536, 262144][rng.below(4) as usize];
                let off = rng.below((hot - len) / 4096 + 1) * 4096;
                let want = &data[off as usize..(off + len) as usize];
                match direct(&e, &ssd, off, len) {
                    Some(b) => {
                        assert!(b == want, "direct read of {len} bytes at {off}");
                        hits += 1;
                    }
                    None => {
                        assert!(read(&e, off, len) == want, "read of {len} bytes at {off}");
                        misses += 1;
                    }
                }
            }
            (hits, misses)
        }));
    }
    let churn = {
        let (e, stop) = (e.clone(), stop.clone());
        thread::spawn(move || {
            let mut rng = Rng(0x5ca7);
            let size = 64 * MIB;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let len = [65536, 262144, MIB][rng.below(3) as usize];
                let off = hot + rng.below((size - hot - len) / 4096 + 1) * 4096;
                if rng.below(4) == 0 {
                    let mut b = vec![0u8; len as usize];
                    rng.fill(&mut b);
                    e.write(off, &b, false).unwrap();
                } else {
                    read(&e, off, len);
                }
            }
            stop.store(true, SeqCst);
        })
    };
    churn.join().unwrap();
    let (mut hits, mut misses) = (0, 0);
    for t in threads {
        let (h, m) = t.join().unwrap();
        hits += h;
        misses += m;
    }
    assert!(hits > 100, "{hits} direct reads, {misses} plain reads");
    assert!(e.stats().index.evictions > 0);
    e.close().unwrap();
}

#[test]
fn direct_reads_race_evictions_write_through() {
    direct_reads_race_evictions(0);
}

#[test]
fn direct_reads_race_evictions_write_back() {
    direct_reads_race_evictions(4);
}
