//! The write-back log's life: a write into the log, writeback step by step,
//! replay after a crash or a close, a damaged log, what is pending, and the
//! errors that stop the log or writeback.

use cachedisk_engine::format::{self, ImageState, IMAGE_DATA_OFFSET, IMAGE_DIRTY};
use cachedisk_engine::{
    create_cache_with_log, discard_cache, fault_of, format_image, pending_log, release_image, Engine, Fault,
    ImageParams, LogStats, MemStorage, NasDevice, OpenReport, Options, PendingLog, Step, Storage, Uuid,
};
use std::io;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
/// Every record starts with a header of this size.
const HEADER: u64 = 4096;

/// A blank formatted volume of 4 MiB and a cache device with a write log.
fn setup(log_mib: u64) -> (Arc<MemStorage>, Arc<MemStorage>) {
    let nas = Arc::new(MemStorage::new(IMAGE_DATA_OFFSET + 4 * MIB, 4096));
    let p =
        ImageParams { image_uuid: Uuid::from_random([7; 16]), virtual_size: None, label: "log".into(), discard: false };
    format_image(&*nas, &p).unwrap();
    let ssd = Arc::new(MemStorage::new((6 + log_mib) * MIB, 4096));
    create_cache_with_log(&*ssd, Uuid::from_random([9; 16]), log_mib * MIB).unwrap();
    (nas, ssd)
}

/// NAS requests run on the caller's thread, and no step waits for a timer.
fn stepwise() -> Options {
    Options {
        nas_wait: Duration::ZERO,
        nas_writeback_wait: Duration::ZERO,
        verify_interval: Duration::ZERO,
        idle_verify: Duration::ZERO,
        writeback_flush_interval: Duration::ZERO,
        ..Options::default()
    }
}

fn open(nas: &Arc<MemStorage>, ssd: &Arc<MemStorage>) -> (Engine, OpenReport) {
    Engine::open(nas.clone(), ssd.clone(), stepwise()).unwrap()
}

fn refused(nas: &Arc<MemStorage>, ssd: &Arc<MemStorage>) -> io::Error {
    Engine::open(nas.clone(), ssd.clone(), stepwise()).err().expect("the open must be refused")
}

fn read(e: &Engine, off: u64, len: u64) -> Vec<u8> {
    let mut b = vec![0xccu8; len as usize];
    e.read(off, &mut b).unwrap();
    b
}

fn on_nas(nas: &MemStorage, off: u64, len: u64) -> Vec<u8> {
    let mut b = vec![0xccu8; len as usize];
    nas.read_at(IMAGE_DATA_OFFSET + off, &mut b).unwrap();
    b
}

/// Whether the volume is marked as having data in a cache's log.
fn marked(nas: &MemStorage) -> bool {
    match format::read_image(nas).unwrap() {
        ImageState::Formatted { header, .. } => header.flags & IMAGE_DIRTY != 0,
        ImageState::Blank => panic!("the volume is blank"),
    }
}

/// Runs of equal bytes, as (byte, length).
fn runs(b: &[u8]) -> Vec<(u8, usize)> {
    let mut out: Vec<(u8, usize)> = Vec::new();
    for &x in b {
        match out.last_mut() {
            Some(r) if r.0 == x => r.1 += 1,
            _ => out.push((x, 1)),
        }
    }
    out
}

fn a_logged_write_goes_through_flush_send_and_verify() {
    let (nas, ssd) = setup(1);
    let (e, rep) = open(&nas, &ssd);
    assert!(e.write_back() && rep.write_back);
    assert_eq!((rep.log_size, rep.log_records, rep.log_dirty_bytes), (MIB, 0, 0));
    let first = e.stats().log;
    assert_eq!(first, LogStats { size: MIB, epoch: first.epoch, ..LogStats::default() });
    assert_eq!(e.writeback_step().unwrap(), Step::Idle);

    e.write(8192, &[5; 4096], false).unwrap();
    let rec = HEADER + 4096;
    let l = e.stats().log;
    assert_eq!((l.used, l.unsent, l.unverified, l.head, l.sent), (rec, rec, 0, rec, 0));
    assert_eq!((l.dirty_extents, l.dirty_bytes), (1, 4096));
    assert_eq!(runs(&on_nas(&nas, 8192, 4096)), [(0, 4096)], "only in the log so far");
    assert_eq!(runs(&read(&e, 4096, 12288)), [(0, 4096), (5, 4096), (0, 4096)]);

    assert_eq!(e.writeback_step().unwrap(), Step::Flushed);
    assert_eq!(e.stats().log.unsent, rec);
    assert_eq!(e.writeback_step().unwrap(), Step::Sent);
    let l = e.stats().log;
    assert_eq!((l.used, l.unsent, l.unverified, l.dirty_bytes), (rec, 0, rec, 4096));
    assert_eq!(runs(&on_nas(&nas, 8192, 4096)), [(5, 4096)]);
    assert_eq!(e.writeback_step().unwrap(), Step::Verified);
    let l = e.stats().log;
    assert_eq!((l.used, l.unsent, l.unverified, l.dirty_extents, l.dirty_bytes), (0, 0, 0, 0, 0));
    assert_eq!((l.head, l.sent), (rec, rec), "positions only grow");
    assert_eq!(e.writeback_step().unwrap(), Step::Idle);
    let st = e.stats();
    assert_eq!((st.wb_batches, st.wb_bytes, st.wb_verifies, st.wb_errors), (1, 4096, 1, 0));
    // The block written back is in the read cache.
    assert_eq!(runs(&read(&e, 8192, 4096)), [(5, 4096)]);
    assert_eq!(e.stats().since(&st).hit_bytes, 4096);
    e.close().unwrap();
    assert!(!marked(&nas));
}

fn flushes_and_fua_writes_end_epochs_that_are_sent_apart() {
    let (nas, ssd) = setup(1);
    let (e, _) = open(&nas, &ssd);
    let epoch = e.stats().log.epoch;
    e.write(0, &[1; 4096], false).unwrap();
    e.write(4096, &[2; 4096], false).unwrap();
    e.flush().unwrap();
    assert_eq!(e.stats().log.epoch, epoch + 1);
    e.flush().unwrap();
    assert_eq!(e.stats().log.epoch, epoch + 1, "an empty epoch is not ended");
    e.write(8192, &[3; 4096], true).unwrap();
    assert_eq!(e.stats().log.epoch, epoch + 2);
    e.write(12288, &[4; 4096], false).unwrap();
    let st = e.stats();
    assert_eq!((st.flush_ops, st.log_fua, st.log_records, st.log_bytes), (2, 1, 4, 4 * 4096));
    e.drain().unwrap();
    assert_eq!(e.stats().wb_batches, 3, "no batch spans two epochs");
    assert_eq!(runs(&on_nas(&nas, 0, 20480)), [(1, 4096), (2, 4096), (3, 4096), (4, 4096), (0, 4096)]);
    e.drain().unwrap();
    assert_eq!(e.stats().wb_batches, 3, "a second drain has nothing to send");
    e.close().unwrap();
}

fn a_large_write_is_split_and_small_ones_are_merged() {
    let (nas, ssd) = setup(1);
    let (e, _) = open(&nas, &ssd);
    // A record holds at most a quarter of the log.
    let big: Vec<u8> = (0..512 * KIB + 512).map(|i| (i / 512 % 255) as u8 + 1).collect();
    e.write(MIB, &big, false).unwrap();
    let st = e.stats();
    assert_eq!((st.write_ops, st.log_records, st.log_bytes), (1, 3, big.len() as u64));
    assert_eq!(st.log.used, 3 * HEADER + 512 * KIB + 4096, "records fill whole 4 KiB");
    assert!(read(&e, MIB, big.len() as u64) == big);
    e.drain().unwrap();
    // 512-byte writes into sectors that hold data keep the rest of them.
    e.write(MIB + 1024, &[0xaa; 512], false).unwrap();
    e.write(MIB + 3584, &[0xbb; 1024], false).unwrap();
    e.write(MIB + 4096, &[0xdd; 512], false).unwrap();
    let mut want = big[..8192].to_vec();
    want[1024..1536].fill(0xaa);
    want[3584..4096].fill(0xbb);
    want[4096..4608].fill(0xdd);
    assert!(read(&e, MIB, 8192) == want);
    e.drain().unwrap();
    assert!(on_nas(&nas, MIB, 8192) == want);
    assert!(read(&e, MIB, 8192) == want);
    e.close().unwrap();
}

fn a_logged_trim_reads_as_zeros_to_the_byte() {
    let (nas, ssd) = setup(1);
    let (e, _) = open(&nas, &ssd);
    e.write(0, &[6; 32768], false).unwrap();
    e.drain().unwrap();
    e.unmap(4096 + 512, 8192).unwrap();
    let want = [(6u8, 4608usize), (0, 8192), (6, 19968)];
    assert_eq!(runs(&read(&e, 0, 32768)), want);
    assert_eq!(e.stats().log.dirty_bytes, 8192);
    assert_eq!(runs(&on_nas(&nas, 0, 32768)), [(6, 32768)]);
    e.write(8192, &[7; 512], false).unwrap();
    e.drain().unwrap();
    let want = [(6u8, 4608usize), (0, 3584), (7, 512), (0, 4096), (6, 19968)];
    assert_eq!(runs(&on_nas(&nas, 0, 32768)), want);
    assert_eq!(runs(&read(&e, 0, 32768)), want);
    assert_eq!((e.stats().unmap_ops, e.stats().trim_errors), (1, 0));
    e.close().unwrap();
}

fn a_crash_replays_the_log_in_order_and_a_close_ends_it() {
    let (nas, ssd) = setup(1);
    let (e, _) = open(&nas, &ssd);
    e.write(0, &[1; 16384], false).unwrap();
    e.write(4096, &[2; 4096], false).unwrap();
    e.unmap(8192, 4096).unwrap();
    e.write(8192, &[3; 512], false).unwrap();
    let want = [(1u8, 4096usize), (2, 4096), (3, 512), (0, 3584), (1, 4096)];
    drop(e); // a crash
    assert_eq!(pending_log(&*ssd).unwrap().1, PendingLog { records: 4, dirty_bytes: 16384 });

    let (e, rep) = open(&nas, &ssd);
    assert!(!rep.warm);
    assert_eq!(rep.cold_reason, "the cache was not closed cleanly");
    assert_eq!((rep.log_records, rep.log_dirty_bytes, rep.previous_cache), (4, 16384, None));
    let l = e.stats().log;
    assert_eq!((l.resending, l.unsent), (l.used, l.used), "all of it is sent again");
    assert_eq!(runs(&read(&e, 0, 16384)), want);
    // A write after the replay goes over what was replayed.
    e.write(12288, &[4; 4096], false).unwrap();
    drop(e); // and another crash
    let (e, rep) = open(&nas, &ssd);
    assert_eq!((rep.log_records, rep.log_dirty_bytes), (5, 16384));
    let want = [want[0], want[1], want[2], want[3], (4, 4096)];
    assert_eq!(runs(&read(&e, 0, 16384)), want);
    assert_eq!(runs(&on_nas(&nas, 0, 16384)), [(0, 16384)]);
    e.drain().unwrap();
    assert_eq!(runs(&on_nas(&nas, 0, 16384)), want);
    assert_eq!(e.stats().log.resending, 0);
    e.close().unwrap();
    assert!(!marked(&nas));

    let (e, rep) = open(&nas, &ssd);
    assert!(rep.warm, "{}", rep.cold_reason);
    assert_eq!((rep.cold_reason.as_str(), rep.log_records, rep.log_dirty_bytes), ("", 0, 0));
    assert_eq!(runs(&read(&e, 0, 16384)), want);
    e.close().unwrap();
}

/// Overwrites a byte of the log at position `at` on the cache device.
fn damage_log(ssd: &MemStorage, at: u64) {
    let off = format::read_superblock(ssd).unwrap().layout.log_offset + at;
    let mut b = vec![0u8; 4096];
    ssd.read_at(off / 4096 * 4096, &mut b).unwrap();
    b[(off % 4096) as usize] ^= 0xff;
    ssd.write_at(off / 4096 * 4096, &b).unwrap();
}

fn replay_ends_at_the_first_damaged_record() {
    let (nas, ssd) = setup(1);
    let (e, _) = open(&nas, &ssd);
    for i in 0..3u8 {
        e.write(i as u64 * 4096, &[i + 1; 4096], false).unwrap();
    }
    drop(e);
    // The second record's data; the third is intact but comes after it.
    damage_log(&ssd, (HEADER + 4096) + HEADER + 17);
    assert_eq!(pending_log(&*ssd).unwrap().1, PendingLog { records: 1, dirty_bytes: 4096 });
    let (e, rep) = open(&nas, &ssd);
    assert_eq!((rep.log_records, rep.log_dirty_bytes), (1, 4096));
    assert_eq!(runs(&read(&e, 0, 12288)), [(1, 4096), (0, 8192)]);
    // What is logged next takes the lost records' place, for good.
    e.write(4096, &[9; 4096], false).unwrap();
    drop(e);
    let (e, rep) = open(&nas, &ssd);
    assert_eq!(rep.log_records, 2);
    assert_eq!(runs(&read(&e, 0, 12288)), [(1, 4096), (9, 4096), (0, 4096)]);
    e.close().unwrap();
}

fn a_log_damaged_after_a_clean_close_is_refused() {
    let (nas, ssd) = setup(1);
    let (e, _) = open(&nas, &ssd);
    e.write(0, &[1; 4096], false).unwrap();
    e.write(4096, &[2; 4096], false).unwrap();
    e.close().unwrap();
    assert!(marked(&nas), "the log still holds data");
    damage_log(&ssd, (HEADER + 4096) + HEADER + 17);
    for _ in 0..2 {
        let err = refused(&nas, &ssd);
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let want = "the write log is damaged: it was closed with records up to 16384 but they end at 8192 (";
        assert!(err.to_string().starts_with(want), "{err}");
    }
}

fn a_discard_drops_the_log_and_releases_the_volume_once() {
    let (nas, ssd) = setup(1);
    let (e, _) = open(&nas, &ssd);
    e.write(0, &[1; 4096], false).unwrap();
    e.drain().unwrap();
    e.write(0, &[2; 8192], false).unwrap();
    e.unmap(MIB, 4096).unwrap();
    drop(e);
    let (sb, pending) = pending_log(&*ssd).unwrap();
    assert_eq!(sb.cache_uuid, Uuid::from_random([9; 16]));
    assert_eq!(pending, PendingLog { records: 2, dirty_bytes: 12288 });

    let r = discard_cache(&*nas, &*ssd, Uuid::from_random([4; 16])).unwrap();
    assert_eq!((r.pending, r.released), (pending, true));
    assert!(!marked(&nas));
    let (sb, left) = pending_log(&*ssd).unwrap();
    assert_eq!((sb.cache_uuid, sb.layout.log_size), (Uuid::from_random([4; 16]), MIB));
    assert_eq!(left, PendingLog::default());
    let r = discard_cache(&*nas, &*ssd, Uuid::from_random([5; 16])).unwrap();
    assert_eq!((r.pending, r.released), (PendingLog::default(), false));

    let (e, rep) = open(&nas, &ssd);
    assert_eq!((rep.warm, rep.log_records), (false, 0));
    assert_eq!(rep.previous_cache, Some(Uuid::from_random([9; 16])));
    assert_eq!(runs(&read(&e, 0, 8192)), [(1, 4096), (0, 4096)], "what the NAS had");
    e.close().unwrap();
}

fn a_released_volume_does_not_get_the_old_log_back() {
    let (nas, ssd) = setup(1);
    let (e, _) = open(&nas, &ssd);
    e.write(0, &[1; 4096], false).unwrap();
    drop(e);
    // Another cache's superblock does not release it.
    let other = MemStorage::new(8 * MIB, 4096);
    let sb = create_cache_with_log(&other, Uuid::from_random([3; 16]), MIB).unwrap();
    assert!(release_image(&*nas, Some(&sb)).unwrap().is_none());
    assert!(marked(&nas));
    let was = release_image(&*nas, None).unwrap().expect("it was marked");
    assert_eq!((was.flags & IMAGE_DIRTY, was.cache_uuid), (IMAGE_DIRTY, Uuid::from_random([9; 16])));
    assert!(!marked(&nas));
    assert!(release_image(&*nas, None).unwrap().is_none(), "nothing to release any more");
    assert_eq!(
        refused(&nas, &ssd).to_string(),
        "this cache's write log holds 1 records for the volume, but the volume was released since; they are not \
         replayed over what it holds now (cachedisk cache-discard drops them)"
    );
    // The refusal changed nothing.
    assert_eq!(pending_log(&*ssd).unwrap().1.records, 1);
    assert_eq!(runs(&on_nas(&nas, 0, 4096)), [(0, 4096)]);
}

fn a_failed_log_write_stops_the_log_until_the_next_open() {
    let (nas, ssd) = setup(1);
    let (e, _) = open(&nas, &ssd);
    e.write(0, &[1; 4096], false).unwrap();
    ssd.faults.fail_writes.store(true, SeqCst);
    let err = e.write(4096, &[2; 4096], false).unwrap_err();
    assert_eq!(fault_of(&err), Some(Fault::CacheDevice));
    assert_eq!(err.to_string(), "writing the write log failed: injected write failure");
    ssd.faults.fail_writes.store(false, SeqCst);
    for r in [e.write(8192, &[3; 4096], false), e.unmap(0, 4096)] {
        let err = r.unwrap_err();
        assert_eq!(fault_of(&err), Some(Fault::CacheDevice));
        assert_eq!(err.to_string(), "the write log is unusable after a cache device error");
    }
    assert_eq!(runs(&read(&e, 0, 12288)), [(1, 4096), (0, 8192)]);
    drop(e);
    let (e, rep) = open(&nas, &ssd);
    assert_eq!(rep.log_records, 1);
    e.write(4096, &[4; 4096], false).unwrap();
    assert_eq!(runs(&read(&e, 0, 12288)), [(1, 4096), (4, 4096), (0, 4096)]);
    e.close().unwrap();
}

fn a_failed_flush_fails_the_flush_and_later_writes() {
    let (nas, ssd) = setup(1);
    let (e, _) = open(&nas, &ssd);
    e.write(0, &[1; 4096], false).unwrap();
    ssd.faults.fail_flushes.store(true, SeqCst);
    let err = e.flush().unwrap_err();
    assert_eq!(fault_of(&err), Some(Fault::CacheDevice));
    assert_eq!(err.to_string(), "flushing the cache device failed: injected flush failure");
    ssd.faults.fail_flushes.store(false, SeqCst);
    for r in [e.flush(), e.write(4096, &[2; 4096], false)] {
        assert_eq!(r.unwrap_err().to_string(), "the write log is unusable after a cache device error");
    }
    assert_eq!(runs(&read(&e, 0, 4096)), [(1, 4096)]);
}

fn a_full_log_refuses_writes_until_writeback_frees_it() {
    let (nas, ssd) = setup(1);
    let opts =
        Options { nas_wait: Duration::from_secs(1), nas_writeback_wait: Duration::from_secs(30), ..stepwise() };
    let (e, _) = Engine::open(nas.clone(), ssd.clone(), opts).unwrap();
    // 128 records of 8 KiB fill 1 MiB to the byte.
    for i in 0..128u64 {
        e.write(i * 4096, &[i as u8 + 1; 4096], false).unwrap();
    }
    let l = e.stats().log;
    assert_eq!((l.used, l.size, l.dirty_bytes), (MIB, MIB, 512 * KIB));
    assert_eq!(e.stats().log_waits, 0);
    let err = e.write(MIB, &[200; 4096], false).unwrap_err();
    assert_eq!(fault_of(&err), Some(Fault::NasWaiting));
    assert_eq!(err.to_string(), "the write log is full: writeback has not freed space in time");
    assert_eq!((e.stats().log_waits, e.stats().log_records), (1, 128));
    assert_eq!(runs(&read(&e, MIB, 4096)), [(0, 4096)], "the refused write left nothing");
    e.drain().unwrap();
    assert_eq!(e.stats().log.used, 0);
    // The log goes round: this record lies at its start again.
    e.write(MIB, &[201; 4096], false).unwrap();
    assert_eq!(e.stats().log.head, MIB + 8192);
    drop(e);
    let (e, rep) = open(&nas, &ssd);
    assert_eq!((rep.log_records, rep.log_dirty_bytes), (1, 4096));
    assert_eq!(runs(&read(&e, MIB, 8192)), [(201, 4096), (0, 4096)]);
    assert_eq!(runs(&read(&e, 127 * 4096, 8192)), [(128, 4096), (0, 4096)]);
    e.close().unwrap();
}

fn a_nas_error_ends_a_drain_and_the_next_one_sends_again() {
    let (nas, ssd) = setup(1);
    let (e, _) = open(&nas, &ssd);
    e.write(0, &[1; 8192], false).unwrap();
    nas.faults.fail_writes.store(true, SeqCst);
    for n in 1..=2 {
        assert!(e.drain().unwrap_err().to_string().contains("injected write failure"));
        let st = e.stats();
        assert_eq!((st.wb_errors, st.wb_verifies, st.log.sent, st.log.dirty_bytes), (n, 0, 0, 8192));
    }
    assert_eq!(runs(&read(&e, 0, 8192)), [(1, 8192)]);
    nas.faults.fail_writes.store(false, SeqCst);
    e.drain().unwrap();
    assert_eq!(runs(&on_nas(&nas, 0, 8192)), [(1, 8192)]);
    let l = e.stats().log;
    assert_eq!((l.used, l.unsent, l.dirty_bytes, l.resending), (0, 0, 0, 0));
    e.close().unwrap();
}

/// A volume whose connection has a name that a test can change.
struct Named(Arc<MemStorage>, Mutex<&'static str>);

impl NasDevice for Named {
    fn open(&self) -> io::Result<Arc<dyn Storage>> {
        Ok(self.0.clone())
    }

    fn connection(&self) -> Option<String> {
        Some(self.1.lock().unwrap().to_string())
    }
}

fn a_new_nas_connection_makes_writeback_send_again() {
    let (nas, ssd) = setup(1);
    let dev = Arc::new(Named(nas.clone(), Mutex::new("one")));
    let (e, _) = Engine::open_device(dev.clone(), ssd.clone(), stepwise()).unwrap();
    e.write(0, &[1; 4096], false).unwrap();
    *dev.1.lock().unwrap() = "two";
    assert_eq!(
        e.drain().unwrap_err().to_string(),
        "the NAS connection changed since writeback last verified (one -> two): it may have lost writes, so they are \
         sent again"
    );
    let st = e.stats();
    assert_eq!((st.wb_reconnects, st.wb_verifies, st.log.sent, st.log.resending), (1, 0, 0, 8192));
    // The restarted NAS lost the write it had acknowledged.
    nas.write_at(IMAGE_DATA_OFFSET, &[0; 4096]).unwrap();
    e.drain().unwrap();
    assert_eq!(runs(&on_nas(&nas, 0, 4096)), [(1, 4096)]);
    let st = e.stats();
    assert_eq!((st.wb_reconnects, st.wb_verifies, st.log.resending, st.log.used), (1, 1, 0, 0));
    e.close().unwrap();
}

fn a_write_through_cache_has_no_log_to_write_back() {
    let (nas, _) = setup(1);
    let ssd = Arc::new(MemStorage::new(8 * MIB, 4096));
    create_cache_with_log(&*ssd, Uuid::from_random([9; 16]), 0).unwrap();
    let (e, rep) = open(&nas, &ssd);
    assert!(!e.write_back() && !rep.write_back);
    e.write(0, &[1; 4096], false).unwrap();
    assert_eq!(e.writeback_step().unwrap(), Step::Idle);
    e.drain().unwrap();
    assert_eq!(e.stats().log, LogStats::default());
    assert_eq!(e.stats().log_records, 0);
    assert_eq!(runs(&on_nas(&nas, 0, 4096)), [(1, 4096)]);
    assert!(!marked(&nas));
    drop(e);
    assert_eq!(pending_log(&*ssd).unwrap().1, PendingLog::default());
}

pub fn tests() -> Vec<(&'static str, fn())> {
    vec![
        ("a_logged_write_goes_through_flush_send_and_verify", a_logged_write_goes_through_flush_send_and_verify),
        ("flushes_and_fua_writes_end_epochs_that_are_sent_apart", flushes_and_fua_writes_end_epochs_that_are_sent_apart),
        ("a_large_write_is_split_and_small_ones_are_merged", a_large_write_is_split_and_small_ones_are_merged),
        ("a_logged_trim_reads_as_zeros_to_the_byte", a_logged_trim_reads_as_zeros_to_the_byte),
        ("a_crash_replays_the_log_in_order_and_a_close_ends_it", a_crash_replays_the_log_in_order_and_a_close_ends_it),
        ("replay_ends_at_the_first_damaged_record", replay_ends_at_the_first_damaged_record),
        ("a_log_damaged_after_a_clean_close_is_refused", a_log_damaged_after_a_clean_close_is_refused),
        ("a_discard_drops_the_log_and_releases_the_volume_once", a_discard_drops_the_log_and_releases_the_volume_once),
        ("a_released_volume_does_not_get_the_old_log_back", a_released_volume_does_not_get_the_old_log_back),
        ("a_failed_log_write_stops_the_log_until_the_next_open", a_failed_log_write_stops_the_log_until_the_next_open),
        ("a_failed_flush_fails_the_flush_and_later_writes", a_failed_flush_fails_the_flush_and_later_writes),
        ("a_full_log_refuses_writes_until_writeback_frees_it", a_full_log_refuses_writes_until_writeback_frees_it),
        ("a_nas_error_ends_a_drain_and_the_next_one_sends_again", a_nas_error_ends_a_drain_and_the_next_one_sends_again),
        ("a_new_nas_connection_makes_writeback_send_again", a_new_nas_connection_makes_writeback_send_again),
        ("a_write_through_cache_has_no_log_to_write_back", a_write_through_cache_has_no_log_to_write_back),
    ]
}
