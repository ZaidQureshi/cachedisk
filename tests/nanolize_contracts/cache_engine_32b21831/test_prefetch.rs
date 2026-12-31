//! Prefetch: ranges fetched ahead of use, what counts as cached, and the
//! jobs that prefetch lists of ranges in the background.

use cachedisk_engine::format::{self, IMAGE_DATA_OFFSET};
use cachedisk_engine::prefetcher::{JobState, Prefetcher, DEFAULT_PARALLEL, MAX_JOBS, MAX_PARALLEL};
use cachedisk_engine::{
    create_cache_with_log, format_image, CacheCount, Engine, ImageParams, MemStorage, Options, Prefetched, Storage,
    Uuid, MAX_PREFETCH,
};
use std::io;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;
use std::time::Duration;

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
const LINE: u64 = 256 * KIB;
const UNIT: u64 = 64 * KIB;
/// Longer than any job here takes.
const LONG: Duration = Duration::from_secs(40);

fn pattern(off: u64, len: u64) -> Vec<u8> {
    (off..off + len).map(|i| ((i / 512) * 3 + i % 253) as u8).collect()
}

/// A volume of `virtual_mib` MiB that holds the pattern, and an engine with
/// an empty cache of `cache_mib` MiB (with a write log if `log_mib` is not
/// 0) that runs NAS requests on the caller's thread.
fn engine(virtual_mib: u64, cache_mib: u64, log_mib: u64) -> (Arc<MemStorage>, Arc<MemStorage>, Arc<Engine>) {
    let nas = Arc::new(MemStorage::new(IMAGE_DATA_OFFSET + virtual_mib * MIB, 4096));
    let p = ImageParams {
        image_uuid: Uuid::from_random([7; 16]),
        virtual_size: None,
        label: "ahead".into(),
        discard: false,
    };
    format_image(&*nas, &p).unwrap();
    nas.write_at(IMAGE_DATA_OFFSET, &pattern(0, virtual_mib * MIB)).unwrap();
    let ssd = Arc::new(MemStorage::new(cache_mib * MIB, 4096));
    create_cache_with_log(&*ssd, Uuid::from_random([9; 16]), log_mib * MIB).unwrap();
    let opts = Options { nas_wait: Duration::ZERO, nas_writeback_wait: Duration::ZERO, ..Options::default() };
    let (e, _) = Engine::open(nas.clone(), ssd.clone(), opts).unwrap();
    (nas, ssd, Arc::new(e))
}

fn done(present: u64, fetched: u64, missed: u64) -> Prefetched {
    Prefetched { present, fetched, missed }
}

fn a_prefetch_takes_whole_units_up_to_its_limit() {
    let (_, _, e) = engine(9, 16, 0);
    assert_eq!((MAX_PREFETCH, Engine::LINE_SIZE), (4 * MIB, LINE));
    assert_eq!(e.prefetch(0, 0).unwrap(), done(0, 0, 0));
    assert_eq!(e.prefetch(UNIT - 1, 2).unwrap(), done(0, 2 * UNIT, 0));
    assert_eq!(e.prefetch(UNIT, UNIT).unwrap(), done(UNIT, 0, 0));
    assert_eq!(e.prefetch(0, MAX_PREFETCH).unwrap(), done(2 * UNIT, MAX_PREFETCH - 2 * UNIT, 0));
    // Cut at the end of the disk.
    assert_eq!(e.prefetch(9 * MIB - 1, MAX_PREFETCH).unwrap(), done(0, UNIT, 0));
    for (off, len) in [(0, MAX_PREFETCH + 1), (9 * MIB, 1)] {
        let err = e.prefetch(off, len).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(err.to_string(), format!("prefetch of {len} bytes at {off}: at most 4194304 bytes inside the disk"));
    }
    let st = e.stats();
    assert_eq!((st.prefetch_nas_bytes, st.prefetch_fill_bytes), (4 * MIB + UNIT, 4 * MIB + UNIT));
    assert_eq!((st.read_ops, st.miss_bytes), (0, 0));
    let mut b = vec![0u8; MIB as usize];
    e.read(3 * MIB, &mut b).unwrap();
    assert!(b == pattern(3 * MIB, MIB));
    assert_eq!(e.stats().hit_bytes, MIB);
    e.close().unwrap();
}

fn logged_data_counts_as_present_and_is_not_fetched_over() {
    let (nas, _, e) = engine(4, 12, 2);
    e.write(4096, &[0xee; 8192], false).unwrap();
    // Two blocks of line 0 and nothing of line 1 are on the SSD; logged
    // data has no slot yet.
    let c = e.count_cached(&[(0, 2 * LINE)]).unwrap();
    assert_eq!(c, CacheCount { bytes: 2 * LINE, present: 8192, lines: 2, new_lines: 2 });
    let c = e.count_cached(&[(4096, 8192)]).unwrap();
    assert_eq!(c, CacheCount { bytes: 8192, present: 8192, lines: 1, new_lines: 0 });
    assert_eq!(e.prefetch(0, UNIT).unwrap(), done(8192, UNIT - 8192, 0));
    let c = e.count_cached(&[(0, 2 * LINE)]).unwrap();
    assert_eq!(c, CacheCount { bytes: 2 * LINE, present: UNIT, lines: 2, new_lines: 1 });
    let mut want = pattern(0, UNIT);
    want[4096..12288].fill(0xee);
    let mut b = vec![0u8; UNIT as usize];
    e.read(0, &mut b).unwrap();
    assert!(b == want, "the newest data, not the NAS's");
    e.drain().unwrap();
    e.read(0, &mut b).unwrap();
    assert!(b == want);
    nas.read_at(IMAGE_DATA_OFFSET, &mut b).unwrap();
    assert!(b == want);
    e.close().unwrap();
}

fn counting_rounds_to_blocks_and_counts_a_line_once() {
    let (_, _, e) = engine(4, 8, 0);
    assert_eq!(e.count_cached(&[]).unwrap(), CacheCount::default());
    assert_eq!(e.count_cached(&[(0, 0), (4 * MIB, 4096)]).unwrap(), CacheCount::default());
    e.prefetch(LINE, UNIT).unwrap();
    let c = e.count_cached(&[(1, 1), (8191, 2), (LINE + UNIT - 1, 2), (4 * MIB - 1, u64::MAX)]).unwrap();
    // Blocks 0, 1 and 2 of line 0, two of line 1 (one cached), the last one.
    assert_eq!(c, CacheCount { bytes: 6 * 4096, present: 4096, lines: 3, new_lines: 2 });
    e.close().unwrap();
}

fn a_prefetch_the_cache_device_refuses_is_missed() {
    let (_, ssd, e) = engine(4, 8, 0);
    ssd.faults.fail_writes.store(true, SeqCst);
    assert_eq!(e.prefetch(0, UNIT).unwrap(), done(0, 0, UNIT));
    ssd.faults.fail_writes.store(false, SeqCst);
    assert_eq!(e.count_cached(&[(0, UNIT)]).unwrap().present, 0);
    assert_eq!((e.stats().ssd_write_errors, e.stats().index.used), (1, 0));
    assert_eq!(e.prefetch(0, UNIT).unwrap(), done(0, UNIT, 0));
    e.close().unwrap();
}

fn a_prefetch_the_nas_refuses_fails_and_can_be_repeated() {
    let (nas, _, e) = engine(4, 8, 0);
    let bad = IMAGE_DATA_OFFSET + MIB;
    *nas.faults.bad_range.lock().unwrap() = Some((bad, bad + 4096));
    assert_eq!(e.prefetch(MIB, UNIT).unwrap_err().to_string(), "injected read failure");
    assert_eq!(e.count_cached(&[(MIB, UNIT)]).unwrap().present, 0);
    *nas.faults.bad_range.lock().unwrap() = None;
    assert_eq!(e.prefetch(MIB, UNIT).unwrap(), done(0, UNIT, 0));
    let mut b = vec![0u8; UNIT as usize];
    e.read(MIB, &mut b).unwrap();
    assert!(b == pattern(MIB, UNIT));
    e.close().unwrap();
}

fn job_states_have_names() {
    let all = [
        (JobState::Queued, "queued", false),
        (JobState::Running, "running", false),
        (JobState::WaitingForNas, "waiting-for-nas", false),
        (JobState::Done, "done", true),
        (JobState::Cancelled, "cancelled", true),
        (JobState::Failed, "failed", true),
    ];
    for (s, name, finished) in all {
        assert_eq!((s.as_str(), s.finished()), (name, finished));
    }
    assert_eq!((DEFAULT_PARALLEL, MAX_PARALLEL, MAX_JOBS), (4, 8, 16));
}

fn a_job_fetches_merged_ranges_and_a_second_one_finds_them() {
    let (_, _, e) = engine(4, 8, 0);
    let p = Prefetcher::start(e.clone()).unwrap();
    e.prefetch(0, UNIT).unwrap();
    // The first two touch, the next overlaps them, the last is the disk's end.
    let ranges = [(UNIT, UNIT), (0, 1), (UNIT + 5, 2 * UNIT), (4 * MIB - 1, 1), (7, 0)];
    let (id, total) = p.submit("one", &ranges, 1).unwrap();
    assert_eq!((id, total), (1, 5 * UNIT));
    let j = p.wait(id, LONG).unwrap();
    assert_eq!((j.id, j.label.as_str(), j.state, j.ahead), (1, "one", JobState::Done, 0));
    assert_eq!((j.total, j.present, j.fetched, j.missed), (5 * UNIT, UNIT, 4 * UNIT, 0));
    assert_eq!((j.done(), j.rate, j.error.clone()), (j.total, 0, None));
    assert_eq!(p.job(id).unwrap(), j, "a finished job does not change");

    let (id, total) = p.submit("two", &ranges, 99).unwrap();
    assert_eq!((id, total), (2, 5 * UNIT));
    let j = p.wait(id, LONG).unwrap();
    assert_eq!((j.state, j.present, j.fetched), (JobState::Done, 5 * UNIT, 0));
    p.stop();
    e.close().unwrap();
}

fn empty_and_refused_jobs() {
    let (_, _, e) = engine(4, 8, 0);
    let p = Prefetcher::start(e.clone()).unwrap();
    assert!(p.jobs().is_empty());
    assert!(p.job(1).is_none() && p.wait(1, LONG).is_none());
    assert_eq!((p.cancel(None), p.cancel(Some(1))), (0, 0));
    // A job with nothing to fetch is done when it is submitted.
    assert_eq!(p.submit("nothing", &[(0, 0)], 0), Ok((1, 0)));
    let j = p.job(1).unwrap();
    assert_eq!((j.state, j.total, j.done()), (JobState::Done, 0, 0));
    for (off, len) in [(4 * MIB, 1), (4 * MIB - 4096, 4097), (u64::MAX, 2)] {
        let want = format!("the range of {len} bytes at {off} is not inside the disk (4194304 bytes)");
        assert_eq!(p.submit("bad", &[(0, 1), (off, len)], 0), Err(want));
    }
    assert_eq!(p.jobs().len(), 1, "a refused job leaves no trace");
    // Labels lose control characters and what is over 200 characters.
    let label = format!("a\tb\n{}", "\u{e9}".repeat(300));
    assert_eq!(p.submit(&label, &[], 0), Ok((2, 0)));
    assert_eq!(p.job(2).unwrap().label, format!("ab{}", "\u{e9}".repeat(198)));
    assert_eq!(p.cancel(Some(2)), 0, "it is finished");
    p.stop();
    e.close().unwrap();
}

fn the_last_sixteen_finished_jobs_are_remembered() {
    let (_, _, e) = engine(4, 8, 0);
    let p = Prefetcher::start(e.clone()).unwrap();
    for i in 1..=18u64 {
        assert_eq!(p.submit(&format!("job {i}"), &[], 0), Ok((i, 0)));
    }
    let ids: Vec<u64> = p.jobs().iter().map(|j| j.id).collect();
    assert_eq!(ids, (3..=18).rev().collect::<Vec<u64>>());
    assert!(p.job(2).is_none());
    assert_eq!(p.job(3).unwrap().label, "job 3");
    p.stop();
    e.close().unwrap();
}

fn a_full_queue_refuses_a_job_until_one_is_cancelled() {
    let (nas, _, e) = engine(20, 32, 0);
    // Slow enough that the first job outlasts this test's other steps.
    nas.set_delay(Duration::from_millis(500));
    let p = Prefetcher::start(e.clone()).unwrap();
    p.submit("first", &[(0, 19 * MIB)], 1).unwrap();
    for i in 1..MAX_JOBS {
        p.submit(&format!("queued {i}"), &[(19 * MIB, 4096)], 0).unwrap();
    }
    assert_eq!(p.submit("over", &[(0, 1)], 0), Err("16 jobs are queued already".to_string()));
    let j = p.wait(5, Duration::ZERO).unwrap();
    assert_eq!((j.state, j.ahead, j.done()), (JobState::Queued, 4, 0), "a wait that ran out shows it as it is");
    assert_eq!((p.cancel(Some(5)), p.cancel(Some(5))), (1, 0));
    assert_eq!(p.job(5).unwrap().state, JobState::Cancelled);
    assert_eq!(p.job(6).unwrap().ahead, 4, "it moved up");
    // The refused job took no number.
    assert_eq!(p.submit("again", &[(0, 1)], 0).unwrap().0, 17);
    nas.set_delay(Duration::ZERO);
    assert_eq!(p.wait(17, LONG).unwrap().state, JobState::Done);
    assert!((1..=17).filter(|&i| i != 5).filter_map(|i| p.job(i)).all(|j| j.state == JobState::Done));
    p.stop();
    e.close().unwrap();
}

fn holders_share_the_keep_switch_and_a_stop_ends_it() {
    let (_, _, e) = engine(4, 8, 0);
    assert!(!e.keep_reads());
    let p = Prefetcher::start(e.clone()).unwrap();
    p.hold_keep(1, true);
    p.hold_keep(1, true);
    p.hold_keep(2, true);
    p.tick();
    assert!(e.keep_reads());
    p.hold_keep(3, false);
    p.hold_keep(1, false);
    assert!(e.keep_reads(), "2 still holds it");
    p.hold_keep(2, false);
    assert!(!e.keep_reads());
    p.hold_keep(4, true);
    p.submit("before", &[], 0).unwrap();
    p.stop();
    p.stop();
    assert!(!e.keep_reads());
    assert_eq!(p.submit("after", &[(0, 1)], 0), Err("the drive is stopping".to_string()));
    assert_eq!(p.jobs().iter().map(|j| j.label.clone()).collect::<Vec<_>>(), ["before"]);
    e.close().unwrap();
}

fn a_job_on_a_closed_engine_ends_as_cancelled() {
    let (_, _, e) = engine(4, 8, 0);
    let p = Prefetcher::start(e.clone()).unwrap();
    e.close().unwrap();
    let (id, _) = p.submit("late", &[(0, UNIT)], 1).unwrap();
    let j = p.wait(id, LONG).unwrap();
    assert_eq!((j.state, j.missed), (JobState::Cancelled, UNIT));
    assert_eq!(j.error.as_deref(), Some("the cache engine is closed"));
    p.stop();
}

fn kept_lines_are_in_the_main_queue() {
    let (_, ssd, e) = engine(4, 12, 0);
    let slots = format::read_superblock(&*ssd).unwrap().layout.slots;
    let mut b = vec![0u8; 4096];
    e.read(0, &mut b).unwrap();
    let ix = e.stats().index;
    assert_eq!((ix.slots, ix.used, ix.small, ix.main), (slots, 1, 1, 0));
    e.prefetch(LINE, UNIT).unwrap();
    let ix = e.stats().index;
    assert_eq!((ix.used, ix.small, ix.main), (2, 1, 1));
    // A prefetch that finds a line read before keeps it too.
    assert_eq!(e.prefetch(0, UNIT).unwrap(), done(UNIT, 0, 0));
    assert_eq!((e.stats().index.small, e.stats().index.main), (0, 2));
    // So does a read while the switch is on, and one after it does not.
    e.set_keep_reads(true);
    e.read(2 * LINE, &mut b).unwrap();
    e.set_keep_reads(false);
    e.read(3 * LINE, &mut b).unwrap();
    assert_eq!((e.stats().index.small, e.stats().index.main), (1, 3));
    e.close().unwrap();
}

pub fn tests() -> Vec<(&'static str, fn())> {
    vec![
        ("a_prefetch_takes_whole_units_up_to_its_limit", a_prefetch_takes_whole_units_up_to_its_limit),
        ("logged_data_counts_as_present_and_is_not_fetched_over", logged_data_counts_as_present_and_is_not_fetched_over),
        ("counting_rounds_to_blocks_and_counts_a_line_once", counting_rounds_to_blocks_and_counts_a_line_once),
        ("a_prefetch_the_cache_device_refuses_is_missed", a_prefetch_the_cache_device_refuses_is_missed),
        ("a_prefetch_the_nas_refuses_fails_and_can_be_repeated", a_prefetch_the_nas_refuses_fails_and_can_be_repeated),
        ("job_states_have_names", job_states_have_names),
        ("a_job_fetches_merged_ranges_and_a_second_one_finds_them", a_job_fetches_merged_ranges_and_a_second_one_finds_them),
        ("empty_and_refused_jobs", empty_and_refused_jobs),
        ("the_last_sixteen_finished_jobs_are_remembered", the_last_sixteen_finished_jobs_are_remembered),
        ("a_full_queue_refuses_a_job_until_one_is_cancelled", a_full_queue_refuses_a_job_until_one_is_cancelled),
        ("holders_share_the_keep_switch_and_a_stop_ends_it", holders_share_the_keep_switch_and_a_stop_ends_it),
        ("a_job_on_a_closed_engine_ends_as_cancelled", a_job_on_a_closed_engine_ends_as_cancelled),
        ("kept_lines_are_in_the_main_queue", kept_lines_are_in_the_main_queue),
    ]
}
