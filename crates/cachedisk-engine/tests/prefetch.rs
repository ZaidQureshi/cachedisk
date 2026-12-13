//! Prefetch tests against in-memory devices: what a prefetch fetches and
//! counts, that prefetched data outlives a scan, the keep switch, and that
//! a prefetch racing writes never leaves stale data in the cache (with and
//! without a write log).

use cachedisk_engine::format::IMAGE_DATA_OFFSET;
use cachedisk_engine::storage::{MemStorage, Storage};
use cachedisk_engine::{
    create_cache, create_cache_with_log, format_image, CacheCount, Engine, ImageParams, Options, Prefetched, Uuid,
    MAX_PREFETCH,
};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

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
/// device of `cache_mib` MiB (with a write log of `log_mib` MiB if not 0).
fn setup(virtual_mib: u64, cache_mib: u64, log_mib: u64) -> (Arc<MemStorage>, Arc<MemStorage>, Vec<u8>) {
    let nas = Arc::new(MemStorage::new(IMAGE_DATA_OFFSET + virtual_mib * MIB, 4096));
    let p = ImageParams {
        image_uuid: Uuid::from_random([7; 16]),
        virtual_size: None,
        label: "prefetch".into(),
        discard: false,
    };
    format_image(&*nas, &p).unwrap();
    let mut data = vec![0u8; (virtual_mib * MIB) as usize];
    Rng(0x5eed_1234_5678_9abc).fill(&mut data);
    nas.write_at(IMAGE_DATA_OFFSET, &data).unwrap();
    let ssd = Arc::new(MemStorage::new(cache_mib * MIB, 4096));
    if log_mib == 0 {
        create_cache(&*ssd, Uuid::from_random([9; 16])).unwrap();
    } else {
        create_cache_with_log(&*ssd, Uuid::from_random([9; 16]), log_mib * MIB).unwrap();
    }
    (nas, ssd, data)
}

fn open(nas: &Arc<MemStorage>, ssd: &Arc<MemStorage>) -> Arc<Engine> {
    let opts = Options {
        verify_interval: Duration::from_millis(20),
        idle_verify: Duration::from_millis(2),
        writeback_flush_interval: Duration::from_millis(1),
        ..Options::default()
    };
    let (e, _) = Engine::open(nas.clone() as Arc<dyn Storage>, ssd.clone() as Arc<dyn Storage>, opts).unwrap();
    Arc::new(e)
}

/// Reads a range in 1 MiB requests, as a program would, and returns the
/// bytes of it that came from the SSD.
fn read_hits(e: &Engine, off: u64, len: u64, data: &[u8]) -> u64 {
    let before = e.stats().hit_bytes;
    let mut at = off;
    while at < off + len {
        let n = (off + len - at).min(MIB);
        let mut b = vec![0u8; n as usize];
        e.read(at, &mut b).unwrap();
        assert!(b == data[at as usize..(at + n) as usize], "read of {n} at {at} differs");
        at += n;
    }
    e.stats().hit_bytes - before
}

/// Prefetches a range in pieces the engine takes.
fn prefetch(e: &Engine, off: u64, len: u64) -> Prefetched {
    let mut out = Prefetched::default();
    let mut at = off;
    while at < off + len {
        let n = (off + len - at).min(MAX_PREFETCH);
        let p = e.prefetch(at, n).unwrap();
        out.present += p.present;
        out.fetched += p.fetched;
        out.missed += p.missed;
        at += n;
    }
    out
}

#[test]
fn prefetch_fetches_what_is_missing_and_counts_the_rest() {
    let (nas, ssd, data) = setup(16, 32, 0);
    let e = open(&nas, &ssd);
    assert_eq!(e.fetch_unit(), 64 << 10);
    let count = |ranges: &[(u64, u64)]| e.count_cached(ranges).unwrap();
    assert_eq!(count(&[(0, 4 * MIB)]), CacheCount { bytes: 4 * MIB, present: 0, lines: 16, new_lines: 16 });

    // A read caches whole fetch units around what it reads.
    read_hits(&e, 4096, 8192, &data);
    let c = count(&[(0, 4 * MIB)]);
    assert_eq!((c.present, c.lines, c.new_lines), (64 << 10, 16, 15), "{c:?}");

    // A prefetch fetches the rest, in whole units, from the NAS.
    let before = e.stats();
    let p = prefetch(&e, 0, 4 * MIB);
    assert_eq!(p, Prefetched { present: 64 << 10, fetched: 4 * MIB - (64 << 10), missed: 0 });
    let d = e.stats().since(&before);
    assert_eq!((d.prefetch_nas_bytes, d.prefetch_fill_bytes), (p.fetched, p.fetched));
    assert_eq!((d.read_ops, d.hit_bytes, d.miss_bytes), (0, 0, 0), "a prefetch is not a read");
    assert_eq!(count(&[(0, 4 * MIB)]).present, 4 * MIB);
    assert_eq!(read_hits(&e, 0, 4 * MIB, &data), 4 * MIB);

    // Again: nothing to do.
    assert_eq!(prefetch(&e, 0, 4 * MIB), Prefetched { present: 4 * MIB, fetched: 0, missed: 0 });

    // Ranges are widened to whole units and cut at the end of the disk;
    // ranges sharing a line count it once.
    let p = e.prefetch(16 * MIB - 4096, 4096).unwrap();
    assert_eq!(p.fetched, 64 << 10);
    let c = count(&[(8 * MIB, 4096), (8 * MIB + 8192, 4096), (8 * MIB + LINE, 1), (15 * MIB, 4 * MIB)]);
    assert_eq!((c.bytes, c.lines, c.new_lines), (3 * 4096 + MIB, 6, 5), "{c:?}");
    assert!(e.prefetch(16 * MIB, 4096).is_err());
    assert!(e.prefetch(0, MAX_PREFETCH + 4096).is_err());
    e.close().unwrap();
}

/// A cache of about 100 lines (25 MiB) in front of 128 MiB, whose main
/// queue holds a hot set read twice: the first 70% of the cache's size.
/// Ranges at 32 and 48 MiB are free for the tests; 64 to 128 MiB is the
/// scan.
fn busy_cache() -> (Arc<MemStorage>, Arc<MemStorage>, Vec<u8>, Arc<Engine>) {
    let (nas, ssd, data) = setup(128, 28, 0);
    let e = open(&nas, &ssd);
    let slots = e.stats().index.slots;
    assert!((90..=110).contains(&slots), "{slots} slots");
    let hot = (slots * 7 / 10) * LINE;
    for _ in 0..2 {
        read_hits(&e, 0, hot, &data);
    }
    (nas, ssd, data, e)
}

#[test]
fn prefetched_data_outlives_a_scan_that_read_data_does_not() {
    let (_nas, _ssd, data, e) = busy_cache();
    let slots = e.stats().index.slots;
    let len = (slots * 3 / 10) * LINE;
    let (a, b) = (32 * MIB, 48 * MIB);
    // Range a is prefetched, range b only read once.
    prefetch(&e, a, len);
    read_hits(&e, b, len, &data);
    // A scan of other data, more than twice the cache, read once.
    read_hits(&e, 64 * MIB, 64 * MIB, &data);
    assert_eq!(e.count_cached(&[(a, len)]).unwrap().present, len, "{:?}", e.stats().index);
    assert_eq!(e.count_cached(&[(b, len)]).unwrap().present, 0, "{:?}", e.stats().index);
    assert_eq!(read_hits(&e, a, len, &data), len);
    e.close().unwrap();
}

#[test]
fn reads_while_keep_is_on_are_kept_like_prefetched_data() {
    let (_nas, _ssd, data, e) = busy_cache();
    let slots = e.stats().index.slots;
    let len = (slots * 3 / 10) * LINE;
    let a = 32 * MIB;
    e.set_keep_reads(true);
    assert!(e.keep_reads());
    read_hits(&e, a, len, &data);
    e.set_keep_reads(false);
    read_hits(&e, 64 * MIB, 64 * MIB, &data);
    assert_eq!(read_hits(&e, a, len, &data), len, "{:?}", e.stats().index);
    e.close().unwrap();
}

#[test]
fn prefetched_lines_stay_kept_across_a_clean_restart() {
    let (nas, ssd, data, e) = busy_cache();
    let slots = e.stats().index.slots;
    let len = (slots * 3 / 10) * LINE;
    let a = 32 * MIB;
    prefetch(&e, a, len);
    e.close().unwrap();
    drop(e);
    let e = open(&nas, &ssd);
    assert_eq!(e.count_cached(&[(a, len)]).unwrap().present, len);
    read_hits(&e, 64 * MIB, 64 * MIB, &data);
    assert_eq!(read_hits(&e, a, len, &data), len, "{:?}", e.stats().index);
    e.close().unwrap();
}

/// Writers own interleaved 4 KiB blocks; prefetchers fetch random ranges
/// across all of them at once, through a cache too small to hold the disk.
/// Every read must see the owner's last write.
fn prefetch_races_writes(log_mib: u64) {
    const WRITERS: usize = 6;
    let size = 8 * MIB;
    let (nas, ssd, base) = setup(8, 6 + log_mib, log_mib);
    nas.set_delay(Duration::from_micros(30));
    let e = open(&nas, &ssd);
    e.start().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let blocks = (size / 4096) as usize;
    let prefetchers: Vec<_> = (0..3)
        .map(|p| {
            let (e, stop) = (e.clone(), stop.clone());
            thread::spawn(move || {
                let mut rng = Rng(0xfeed_0000 + p);
                let mut n = 0u64;
                while !stop.load(SeqCst) {
                    let len = (1 + rng.below(16)) * (64 << 10);
                    let off = rng.below((size - len) / 4096 + 1) * 4096;
                    let r = e.prefetch(off, len).unwrap();
                    n += r.fetched;
                }
                n
            })
        })
        .collect();
    let writers: Vec<_> = (0..WRITERS)
        .map(|t| {
            let e = e.clone();
            let base = base.clone();
            thread::spawn(move || {
                let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ ((t as u64 + 1) * 0x1000_0001));
                let mine: Vec<usize> = (0..blocks).filter(|b| b % WRITERS == t).collect();
                let mut model: Vec<Vec<u8>> = mine.iter().map(|&b| base[b * 4096..(b + 1) * 4096].to_vec()).collect();
                for i in 0..2500u64 {
                    let k = rng.below(mine.len() as u64) as usize;
                    let at = mine[k] as u64 * 4096;
                    match rng.below(10) {
                        0..=4 => {
                            let v = ((t as u64) << 48) | (i + 1);
                            let b: Vec<u8> = (0..4096).map(|j| (v >> (8 * (j % 8))) as u8).collect();
                            e.write(at, &b, false).unwrap();
                            model[k] = b;
                        }
                        5 => {
                            e.unmap(at, 4096).unwrap();
                            // Write-through TRIMs the NAS (zeros here);
                            // the write log reads TRIMmed ranges as zeros.
                            model[k] = vec![0u8; 4096];
                        }
                        _ => {
                            let mut b = vec![0u8; 4096];
                            e.read(at, &mut b).unwrap();
                            assert!(b == model[k], "writer {t}: block {} is stale (op {i})", mine[k]);
                        }
                    }
                }
                (mine, model)
            })
        })
        .collect();
    let mut want = base.clone();
    for w in writers {
        let (mine, model) = w.join().unwrap();
        for (b, m) in mine.into_iter().zip(model) {
            want[b * 4096..(b + 1) * 4096].copy_from_slice(&m);
        }
    }
    stop.store(true, SeqCst);
    let fetched: u64 = prefetchers.into_iter().map(|p| p.join().unwrap()).sum();
    assert!(fetched > 0);
    nas.set_delay(Duration::ZERO);
    let mut got = vec![0u8; size as usize];
    e.read(0, &mut got).unwrap();
    for b in 0..blocks {
        assert!(got[b * 4096..(b + 1) * 4096] == want[b * 4096..(b + 1) * 4096], "block {b} differs at the end");
    }
    // Everything prefetched again, then read from the SSD, still matches.
    prefetch(&e, 0, size);
    e.read(0, &mut got).unwrap();
    assert!(got == want);
    e.close().unwrap();
}

#[test]
fn prefetch_racing_writes_never_caches_stale_data() {
    prefetch_races_writes(0);
}

#[test]
fn prefetch_racing_logged_writes_never_caches_stale_data() {
    prefetch_races_writes(4);
}

mod jobs {
    use super::*;
    use cachedisk_engine::prefetcher::{JobState, Prefetcher, MAX_JOBS};

    #[test]
    fn a_job_fetches_its_ranges_in_the_background() {
        let (nas, ssd, data) = setup(32, 64, 0);
        let e = open(&nas, &ssd);
        e.start().unwrap();
        read_hits(&e, 0, MIB, &data);
        let p = Prefetcher::start(e.clone()).unwrap();
        // Unsorted, overlapping, not aligned: widened to 64 KiB units and
        // merged.
        let ranges = [(8 * MIB, MIB), (100, 4096), (8 * MIB + 4096, 2 * MIB), (MIB - 4096, 8192), (31 * MIB, MIB)];
        let (id, total) = p.submit("test \u{1}job", &ranges, 0).unwrap();
        // [0, 64K) + [1M - 64K, 1M + 64K) + [8M, 10M + 64K) + [31M, 32M).
        assert_eq!(total, 3 * MIB + (256 << 10));
        let j = p.wait(id, Duration::from_secs(30)).unwrap();
        assert_eq!(j.state, JobState::Done, "{j:?}");
        assert_eq!(j.label, "test job");
        assert_eq!((j.done(), j.missed), (total, 0), "{j:?}");
        assert_eq!(j.present, 128 << 10, "the units read before were there already");
        assert_eq!(e.count_cached(&[(8 * MIB, 2 * MIB + 4096)]).unwrap().present, 2 * MIB + 4096);
        assert_eq!(read_hits(&e, 31 * MIB, MIB, &data), MIB);
        // Finished jobs are listed after running ones.
        let (id2, _) = p.submit("second", &[(16 * MIB, MIB)], 2).unwrap();
        p.wait(id2, Duration::from_secs(30)).unwrap();
        let ids: Vec<u64> = p.jobs().iter().map(|j| j.id).collect();
        assert_eq!(ids, vec![id2, id]);
        assert!(p.submit("bad", &[(32 * MIB, 4096)], 0).is_err());
        p.stop();
        e.close().unwrap();
    }

    #[test]
    fn jobs_run_one_at_a_time_and_can_be_cancelled() {
        let (nas, ssd, _) = setup(32, 64, 0);
        // A slow NAS keeps the first job running.
        nas.set_delay(Duration::from_millis(20));
        let e = open(&nas, &ssd);
        e.start().unwrap();
        let p = Prefetcher::start(e.clone()).unwrap();
        let (a, _) = p.submit("a", &[(0, 16 * MIB)], 1).unwrap();
        let (b, _) = p.submit("b", &[(16 * MIB, MIB)], 0).unwrap();
        let (c, _) = p.submit("c", &[(17 * MIB, MIB)], 0).unwrap();
        let jobs = p.jobs();
        let states: Vec<_> = jobs.iter().map(|j| (j.id, j.state, j.ahead)).collect();
        assert_eq!(states, vec![(a, JobState::Running, 0), (b, JobState::Queued, 1), (c, JobState::Queued, 2)]);
        assert_eq!(p.cancel(Some(b)), 1);
        assert_eq!(p.job(b).unwrap().state, JobState::Cancelled);
        // Cancelling the running job stops it between chunks; the next one
        // starts.
        assert_eq!(p.cancel(Some(a)), 1);
        let ja = p.wait(a, Duration::from_secs(10)).unwrap();
        assert_eq!(ja.state, JobState::Cancelled);
        assert!(ja.done() < 16 * MIB, "{ja:?}");
        nas.set_delay(Duration::ZERO);
        assert_eq!(p.wait(c, Duration::from_secs(30)).unwrap().state, JobState::Done);
        // The queue is bounded.
        nas.set_delay(Duration::from_millis(200));
        let n = (0..MAX_JOBS as u64 + 1).filter(|&i| p.submit("x", &[(18 * MIB + (i << 16), 4096)], 1).is_ok()).count();
        assert_eq!(n, MAX_JOBS);
        assert_eq!(p.cancel(None), MAX_JOBS);
        p.stop();
        assert!(p.jobs().iter().all(|j| j.state.finished()));
        e.close().unwrap();
    }

    #[test]
    fn stopping_cancels_jobs_and_lets_go_of_keep() {
        let (nas, ssd, _) = setup(32, 64, 0);
        nas.set_delay(Duration::from_millis(20));
        let e = open(&nas, &ssd);
        e.start().unwrap();
        let p = Prefetcher::start(e.clone()).unwrap();
        p.hold_keep(1, true);
        p.hold_keep(2, true);
        assert!(e.keep_reads());
        p.hold_keep(1, false);
        assert!(e.keep_reads(), "2 still holds it");
        let (id, _) = p.submit("long", &[(0, 32 * MIB)], 0).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        p.stop();
        let j = p.job(id).unwrap();
        assert_eq!(j.state, JobState::Cancelled);
        assert_eq!(j.error.as_deref(), Some("the drive stopped"));
        assert!(!e.keep_reads());
        assert!(p.submit("late", &[(0, MIB)], 0).is_err());
        e.close().unwrap();
    }

    #[test]
    fn a_job_holds_back_while_the_write_log_is_busy() {
        // With data waiting in the log, one chunk at a time; jobs still end.
        let (nas, ssd, _) = setup(32, 64, 8);
        let e = open(&nas, &ssd);
        e.start().unwrap();
        let p = Prefetcher::start(e.clone()).unwrap();
        let (id, total) = p.submit("wb", &[(0, 16 * MIB)], 0).unwrap();
        for i in 0..64u64 {
            e.write(16 * MIB + i * 4096, &[i as u8; 4096], false).unwrap();
        }
        let j = p.wait(id, Duration::from_secs(60)).unwrap();
        assert_eq!((j.state, j.done()), (JobState::Done, total), "{j:?}");
        p.stop();
        e.close().unwrap();
    }
}
