//! The write log over crashes, closes, power losses and errors: each case
//! gives one history of a cache and its volume and shows every step of it.

use cachedisk_engine::format::{self, ImageState, IMAGE_DATA_OFFSET, IMAGE_DIRTY};
use cachedisk_engine::{
    create_cache_with_log, discard_cache, fault_of, format_image, pending_log, release_image, Engine, ImageParams,
    MemStorage, Options, Step, Storage, Uuid,
};
use std::fmt::Write;
use std::io;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;
use std::time::Duration;

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;

struct Life {
    nas: Arc<MemStorage>,
    ssd: Arc<MemStorage>,
    e: Option<Engine>,
    opts: Options,
    out: String,
}

fn volume(id: u8) -> Arc<MemStorage> {
    let nas = Arc::new(MemStorage::new(IMAGE_DATA_OFFSET + 4 * MIB, 4096));
    let p =
        ImageParams { image_uuid: Uuid::from_random([id; 16]), virtual_size: None, label: "l".into(), discard: false };
    format_image(&*nas, &p).unwrap();
    nas
}

fn cache(id: u8, log_mib: u64) -> Arc<MemStorage> {
    let ssd = Arc::new(MemStorage::new(8 * MIB, 4096).with_volatile_cache());
    create_cache_with_log(&*ssd, Uuid::from_random([id; 16]), log_mib * MIB).unwrap();
    ssd
}

/// A blank volume and a cache with a 1 MiB log, not opened yet. NAS
/// requests run on the caller's thread and no step waits for a timer.
fn life() -> Life {
    let opts = Options {
        nas_wait: Duration::ZERO,
        nas_writeback_wait: Duration::ZERO,
        nas_probe_interval: Duration::from_secs(3600),
        verify_interval: Duration::ZERO,
        idle_verify: Duration::ZERO,
        writeback_flush_interval: Duration::ZERO,
        ..Options::default()
    };
    Life { nas: volume(7), ssd: cache(9, 1), e: None, opts, out: String::new() }
}

/// Runs of equal bytes, as length x byte.
fn runs(b: &[u8]) -> String {
    let mut r: Vec<(u8, usize)> = Vec::new();
    for &x in b {
        match r.last_mut() {
            Some(l) if l.0 == x => l.1 += 1,
            _ => r.push((x, 1)),
        }
    }
    r.iter().map(|(x, n)| format!("{n}x{x}")).collect::<Vec<_>>().join(" ")
}

fn error(e: io::Error) -> String {
    format!("{:?}, fault {:?}: {e}", e.kind(), fault_of(&e))
}

fn result(r: io::Result<()>) -> String {
    r.map_or_else(error, |()| "ok".into())
}

impl Life {
    fn say(&mut self, s: String) {
        writeln!(self.out, "{s}").unwrap();
    }

    fn open(&mut self) {
        self.e = None;
        let s = match Engine::open(self.nas.clone(), self.ssd.clone(), self.opts.clone()) {
            Ok((e, r)) => {
                self.e = Some(e);
                format!(
                    "warm {} ({}) lines {} generation {} marker {} previous {:?} log {} records {} dirty {}",
                    r.warm,
                    r.cold_reason,
                    r.lines,
                    r.image.generation,
                    r.image.marker,
                    r.previous_cache,
                    r.log_size,
                    r.log_records,
                    r.log_dirty_bytes
                )
            }
            Err(e) => error(e),
        };
        self.say(format!("open: {s}"));
    }

    fn engine(&self) -> &Engine {
        self.e.as_ref().expect("an open engine")
    }

    fn write(&mut self, off: u64, len: u64, v: u8, fua: bool) {
        let r = result(self.engine().write(off, &vec![v; len as usize], fua));
        self.say(format!("write {off}+{len} fua {fua}: {r}"));
    }

    fn unmap(&mut self, off: u64, len: u64) {
        let r = result(self.engine().unmap(off, len));
        self.say(format!("unmap {off}+{len}: {r}"));
    }

    fn flush(&mut self) {
        let r = result(self.engine().flush());
        self.say(format!("flush: {r}"));
    }

    fn drain(&mut self) {
        let r = result(self.engine().drain());
        self.say(format!("drain: {r}"));
    }

    fn close(&mut self) {
        let r = result(self.engine().close());
        self.say(format!("close: {r}"));
    }

    fn crash(&mut self) {
        self.e = None;
        self.say("crash".into());
    }

    /// The disk through the engine, and what the NAS holds of it.
    fn data(&mut self, off: u64, len: u64) {
        let mut b = vec![0u8; len as usize];
        let r = self.engine().read(off, &mut b);
        let disk = r.map_or_else(error, |()| runs(&b));
        self.nas.read_at(IMAGE_DATA_OFFSET + off, &mut b).unwrap();
        self.say(format!("disk {off}+{len}: {disk}\n nas {off}+{len}: {}", runs(&b)));
    }

    fn log(&mut self) {
        let st = self.engine().stats();
        let l = st.log;
        self.say(format!(
            "log: used {} unsent {} unverified {} extents {} dirty {} epoch {} resending {} head {} sent {}",
            l.used, l.unsent, l.unverified, l.dirty_extents, l.dirty_bytes, l.epoch, l.resending, l.head, l.sent
        ));
        self.say(format!(
            "written back: batches {} bytes {} trims {} verifies {} errors {} reconnects {}",
            st.wb_batches, st.wb_bytes, st.wb_trims, st.wb_verifies, st.wb_errors, st.wb_reconnects
        ));
    }

    /// Steps writeback until it has nothing to do (or fails).
    fn steps(&mut self) {
        let mut s = Vec::new();
        for _ in 0..50 {
            match self.engine().writeback_step() {
                Ok(step) => {
                    s.push(format!("{step:?}"));
                    if matches!(step, Step::Idle | Step::Waiting) {
                        break;
                    }
                }
                Err(e) => {
                    s.push(error(e));
                    break;
                }
            }
        }
        self.say(format!("steps: {}", s.join(", ")));
    }

    fn pending(&mut self) {
        let s = match pending_log(&*self.ssd) {
            Ok((sb, p)) => format!("cache {} records {} dirty {}", sb.cache_uuid, p.records, p.dirty_bytes),
            Err(e) => error(e),
        };
        self.say(format!("pending: {s}"));
    }

    fn volume(&mut self) {
        let s = match format::read_image(&*self.nas).unwrap() {
            ImageState::Blank => "blank".to_string(),
            ImageState::Formatted { header: h, .. } => {
                format!("generation {} marked {} cache {}", h.generation, h.flags & IMAGE_DIRTY != 0, h.cache_uuid)
            }
        };
        self.say(format!("volume: {s}"));
    }
}

fn step_by_step_over_three_epochs() -> String {
    let mut l = life();
    l.open();
    l.steps();
    l.write(0, 8192, 1, false);
    l.flush();
    l.write(4096, 8192, 2, true);
    l.unmap(0, 4096);
    l.log();
    l.steps();
    l.log();
    l.data(0, 16 * KIB);
    l.close();
    l.volume();
    l.out
}

fn close_with_data_in_the_log_then_reopen_and_drain() -> String {
    let mut l = life();
    l.open();
    l.write(512, 1024, 1, false);
    l.unmap(MIB, 64 * KIB);
    l.close();
    l.volume();
    l.pending();
    l.open();
    l.log();
    l.data(0, 4096);
    l.drain();
    l.drain();
    l.log();
    l.data(0, 4096);
    l.close();
    l.volume();
    l.open();
    l.data(0, 4096);
    l.out
}

fn power_loss_with_nothing_unflushed_kept() -> String {
    let mut l = life();
    l.open();
    l.write(0, 4096, 1, false);
    l.flush();
    l.write(4096, 4096, 2, true);
    l.write(8192, 4096, 3, false);
    l.unmap(0, 4096);
    l.crash();
    l.ssd.power_loss(|_, _, _| false);
    l.pending();
    l.open();
    l.data(0, 16 * KIB);
    l.log();
    l.out
}

fn power_loss_that_keeps_only_the_later_record() -> String {
    let mut l = life();
    l.open();
    l.write(0, 4096, 1, true);
    l.write(4096, 4096, 2, false);
    l.write(8192, 4096, 3, false);
    l.crash();
    l.ssd.power_loss(|i, _, _| i == 1);
    l.pending();
    l.open();
    l.data(0, 16 * KIB);
    l.write(4096, 4096, 4, false);
    l.crash();
    l.open();
    l.data(0, 16 * KIB);
    l.out
}

fn crash_between_send_and_verify() -> String {
    let mut l = life();
    l.open();
    l.write(0, 8192, 1, true);
    let s = format!("step: {:?}", l.engine().writeback_step().unwrap());
    l.say(s);
    l.log();
    l.crash();
    l.open();
    l.log();
    l.data(0, 12 * KIB);
    l.steps();
    l.log();
    l.close();
    l.volume();
    l.out
}

fn same_block_written_again_and_again() -> String {
    let mut l = life();
    l.open();
    for v in 1..=4 {
        l.write(4096, 4096, v, v % 2 == 0);
    }
    l.log();
    l.drain();
    l.log();
    l.data(0, 12 * KIB);
    l.write(4096, 512, 9, false);
    l.data(0, 12 * KIB);
    l.drain();
    l.data(0, 12 * KIB);
    l.out
}

fn log_that_goes_round_twice_with_a_crash() -> String {
    let mut l = life();
    l.open();
    for v in 1..=9u8 {
        l.write(v as u64 * 256 * KIB, 252 * KIB, v, false);
        if v != 9 {
            l.drain();
        }
    }
    l.log();
    l.crash();
    l.pending();
    l.open();
    l.data(8 * 256 * KIB, 512 * KIB);
    l.drain();
    l.log();
    l.out
}

fn write_of_nothing_and_flush_of_an_empty_log() -> String {
    let mut l = life();
    l.open();
    l.write(0, 0, 0, false);
    l.write(0, 0, 0, true);
    l.flush();
    l.unmap(0, 0);
    l.drain();
    l.log();
    l.close();
    l.close();
    l.volume();
    l.pending();
    l.out
}

fn requests_after_a_close() -> String {
    let mut l = life();
    l.open();
    l.write(0, 4096, 1, false);
    l.close();
    l.write(0, 4096, 2, false);
    l.unmap(0, 4096);
    l.flush();
    l.data(0, 4096);
    l.pending();
    l.out
}

fn log_write_failure_then_reopen() -> String {
    let mut l = life();
    l.open();
    l.write(0, 4096, 1, false);
    l.ssd.faults.fail_writes.store(true, SeqCst);
    l.write(4096, 4096, 2, false);
    l.ssd.faults.fail_writes.store(false, SeqCst);
    l.write(4096, 4096, 3, false);
    l.write(4096, 4096, 3, true);
    l.unmap(4096, 4096);
    l.flush();
    l.data(0, 8192);
    l.close();
    l.volume();
    l.open();
    l.data(0, 8192);
    l.write(4096, 4096, 4, true);
    l.drain();
    l.data(0, 8192);
    l.out
}

fn log_read_failure() -> String {
    let mut l = life();
    l.open();
    l.write(0, 4096, 1, false);
    l.ssd.faults.fail_reads.store(true, SeqCst);
    l.data(0, 4096);
    l.drain();
    l.pending();
    l.ssd.faults.fail_reads.store(false, SeqCst);
    l.data(0, 4096);
    l.drain();
    l.data(0, 4096);
    l.out
}

fn nas_that_refuses_trims() -> String {
    let mut l = life();
    l.open();
    l.write(0, 32 * KIB, 5, false);
    l.drain();
    l.nas.faults.fail_trims.store(true, SeqCst);
    l.unmap(4096 + 512, 16 * KIB);
    l.data(0, 32 * KIB);
    l.drain();
    l.data(0, 32 * KIB);
    let s = format!("trim errors {} warnings {}", l.engine().stats().trim_errors, l.engine().stats().warnings);
    l.say(s);
    l.log();
    l.out
}

fn close_while_the_nas_refuses_writes() -> String {
    let mut l = life();
    l.open();
    l.write(0, 4096, 1, false);
    l.nas.faults.fail_writes.store(true, SeqCst);
    l.close();
    l.nas.faults.fail_writes.store(false, SeqCst);
    l.volume();
    l.open();
    l.drain();
    l.close();
    l.volume();
    l.data_on_nas();
    l.out
}

impl Life {
    fn data_on_nas(&mut self) {
        let mut b = vec![0u8; 8192];
        self.nas.read_at(IMAGE_DATA_OFFSET, &mut b).unwrap();
        self.say(format!("nas 0+8192: {}", runs(&b)));
    }
}

fn volume_rolled_back_with_data_in_the_log() -> String {
    let mut l = life();
    l.open();
    l.write(0, 4096, 1, false);
    l.drain();
    let mut snap = vec![0u8; l.nas.size() as usize];
    l.nas.read_at(0, &mut snap).unwrap();
    l.write(0, 4096, 2, false);
    l.drain();
    l.write(4096, 4096, 3, false);
    l.crash();
    l.nas.write_at(0, &snap).unwrap();
    l.open();
    l.pending();
    let r = discard_cache(&*l.nas, &*l.ssd, Uuid::from_random([4; 16])).unwrap();
    l.say(format!("discard: records {} dirty {} released {}", r.pending.records, r.pending.dirty_bytes, r.released));
    l.volume();
    l.open();
    l.data(0, 8192);
    l.out
}

fn release_by_force_then_reopen() -> String {
    let mut l = life();
    l.open();
    l.write(0, 4096, 1, false);
    l.crash();
    for _ in 0..2 {
        let r = release_image(&*l.nas, None).unwrap();
        l.say(format!("release: {:?}", r.map(|h| (h.generation, h.flags, h.cache_uuid))));
        l.volume();
    }
    l.open();
    l.open();
    l.pending();
    l.out
}

fn caches_that_take_turns_on_one_volume() -> String {
    let mut l = life();
    l.open();
    l.write(0, 4096, 1, false);
    let first = std::mem::replace(&mut l.ssd, cache(3, 0));
    l.e = None;
    l.open();
    let second = std::mem::replace(&mut l.ssd, first);
    l.open();
    l.drain();
    l.close();
    let first = std::mem::replace(&mut l.ssd, second);
    l.open();
    l.data(0, 8192);
    l.write(4096, 4096, 2, false);
    l.close();
    l.ssd = first;
    l.open();
    l.data(0, 8192);
    l.out
}

fn cache_with_a_log_moved_to_another_volume() -> String {
    let mut l = life();
    l.open();
    l.write(0, 4096, 1, false);
    l.close();
    let old = std::mem::replace(&mut l.nas, volume(1));
    l.open();
    l.opts.allow_rebind = true;
    l.open();
    let new = std::mem::replace(&mut l.nas, old);
    l.open();
    l.drain();
    l.close();
    l.nas = new;
    l.open();
    l.data(0, 4096);
    l.out
}

fn cache_device_that_is_no_cache() -> String {
    let mut l = life();
    l.ssd = Arc::new(MemStorage::new(8 * MIB, 4096));
    l.open();
    l.pending();
    l.volume();
    l.out
}

pub fn scenarios() -> Vec<(&'static str, fn() -> String)> {
    vec![
        ("step_by_step_over_three_epochs", step_by_step_over_three_epochs),
        ("close_with_data_in_the_log_then_reopen_and_drain", close_with_data_in_the_log_then_reopen_and_drain),
        ("power_loss_with_nothing_unflushed_kept", power_loss_with_nothing_unflushed_kept),
        ("power_loss_that_keeps_only_the_later_record", power_loss_that_keeps_only_the_later_record),
        ("crash_between_send_and_verify", crash_between_send_and_verify),
        ("same_block_written_again_and_again", same_block_written_again_and_again),
        ("log_that_goes_round_twice_with_a_crash", log_that_goes_round_twice_with_a_crash),
        ("write_of_nothing_and_flush_of_an_empty_log", write_of_nothing_and_flush_of_an_empty_log),
        ("requests_after_a_close", requests_after_a_close),
        ("log_write_failure_then_reopen", log_write_failure_then_reopen),
        ("log_read_failure", log_read_failure),
        ("nas_that_refuses_trims", nas_that_refuses_trims),
        ("close_while_the_nas_refuses_writes", close_while_the_nas_refuses_writes),
        ("volume_rolled_back_with_data_in_the_log", volume_rolled_back_with_data_in_the_log),
        ("release_by_force_then_reopen", release_by_force_then_reopen),
        ("caches_that_take_turns_on_one_volume", caches_that_take_turns_on_one_volume),
        ("cache_with_a_log_moved_to_another_volume", cache_with_a_log_moved_to_another_volume),
        ("cache_device_that_is_no_cache", cache_device_that_is_no_cache),
    ]
}
