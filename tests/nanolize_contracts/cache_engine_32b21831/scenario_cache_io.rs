//! Reads, writes, TRIMs and prefetches through a small cache: each case
//! gives one sequence of calls and shows what came back and what it counted.

use cachedisk_engine::format::IMAGE_DATA_OFFSET;
use cachedisk_engine::prefetcher::{JobInfo, Prefetcher};
use cachedisk_engine::{
    create_cache_with_log, format_image, Engine, HitEnd, ImageParams, MemStorage, Options, Stats, Storage, Uuid,
};
use std::fmt::Write;
use std::io;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;
use std::time::Duration;

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
const LINE: u64 = 256 * KIB;
const LONG: Duration = Duration::from_secs(40);

struct Rig {
    nas: Arc<MemStorage>,
    ssd: Arc<MemStorage>,
    e: Arc<Engine>,
    last: Stats,
    out: String,
}

/// A volume whose 4 KiB block n holds the byte n % 251 + 1, and an engine
/// over an empty cache that runs NAS requests on the caller's thread.
fn rig_with(virtual_mib: u64, cache_mib: u64, log_mib: u64, sector: u32, opts: Options) -> Rig {
    let nas = Arc::new(MemStorage::new(IMAGE_DATA_OFFSET + virtual_mib * MIB, sector));
    let p = ImageParams { image_uuid: Uuid::from_random([7; 16]), virtual_size: None, label: "s".into(), discard: false };
    format_image(&*nas, &p).unwrap();
    let data: Vec<u8> = (0..virtual_mib * MIB).map(|i| (i / 4096 % 251) as u8 + 1).collect();
    nas.write_at(IMAGE_DATA_OFFSET, &data).unwrap();
    let ssd = Arc::new(MemStorage::new(cache_mib * MIB, 4096));
    create_cache_with_log(&*ssd, Uuid::from_random([9; 16]), log_mib * MIB).unwrap();
    let opts = Options {
        nas_wait: Duration::ZERO,
        nas_writeback_wait: Duration::ZERO,
        // A NAS once found down stays so for the whole case.
        nas_probe_interval: Duration::from_secs(3600),
        ..opts
    };
    let e = Arc::new(Engine::open(nas.clone(), ssd.clone(), opts).unwrap().0);
    let last = e.stats();
    Rig { nas, ssd, e, last, out: String::new() }
}

fn rig() -> Rig {
    rig_with(4, 8, 0, 4096, Options::default())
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

fn result(r: io::Result<()>) -> String {
    match r {
        Ok(()) => "ok".into(),
        Err(e) => format!("{:?}: {e}", e.kind()),
    }
}

impl Rig {
    /// Shows `what` and what the counters grew by since the last line.
    fn show(&mut self, what: &str, r: String) {
        let now = self.e.stats();
        let d = now.since(&self.last);
        self.last = now;
        writeln!(self.out, "{what}: {r}").unwrap();
        for (name, n) in [
            ("reads", d.read_ops),
            ("hit", d.hit_bytes),
            ("miss", d.miss_bytes),
            ("nas read", d.nas_read_bytes),
            ("filled", d.fill_bytes),
            ("writes", d.write_ops),
            ("written", d.write_bytes),
            ("rmw", d.rmw_ops),
            ("trims", d.unmap_ops),
            ("flushes", d.flush_ops),
            ("direct", d.direct_reads),
            ("prefetched", d.prefetch_nas_bytes),
            ("ssd read errors", d.ssd_read_errors),
            ("ssd write errors", d.ssd_write_errors),
            ("trim errors", d.trim_errors),
            ("warnings", d.warnings),
        ] {
            if n != 0 {
                writeln!(self.out, "  {name} {n}").unwrap();
            }
        }
    }

    fn read(&mut self, off: u64, len: u64) {
        let mut b = vec![0u8; len as usize];
        let r = match self.e.read(off, &mut b) {
            Ok(()) => runs(&b),
            Err(e) => result(Err(e)),
        };
        self.show(&format!("read {off}+{len}"), r);
    }

    fn write(&mut self, off: u64, len: u64, v: u8, fua: bool) {
        let r = result(self.e.write(off, &vec![v; len as usize], fua));
        self.show(&format!("write {off}+{len} fua {fua}"), r);
    }

    fn unmap(&mut self, off: u64, len: u64) {
        let r = result(self.e.unmap(off, len));
        self.show(&format!("unmap {off}+{len}"), r);
    }

    fn flush(&mut self) {
        let r = result(self.e.flush());
        self.show("flush", r);
    }

    fn close(&mut self) {
        let r = result(self.e.close());
        self.show("close", r);
    }

    fn prefetch(&mut self, off: u64, len: u64) {
        let r = match self.e.prefetch(off, len) {
            Ok(p) => format!("present {} fetched {} missed {}", p.present, p.fetched, p.missed),
            Err(e) => result(Err(e)),
        };
        self.show(&format!("prefetch {off}+{len}"), r);
    }

    fn count(&mut self, ranges: &[(u64, u64)]) {
        let r = match self.e.count_cached(ranges) {
            Ok(c) => format!("bytes {} present {} lines {} new {}", c.bytes, c.present, c.lines, c.new_lines),
            Err(e) => result(Err(e)),
        };
        self.show(&format!("count {ranges:?}"), r);
    }

    fn index(&mut self) {
        let i = self.e.stats().index;
        writeln!(
            self.out,
            "index: slots {} used {} small {} main {} ghost {} evictions {} promotions {} ghost hits {} failures {}",
            i.slots, i.used, i.small, i.main, i.ghost, i.evictions, i.promotions, i.ghost_hits, i.alloc_failures
        )
        .unwrap();
    }

    fn job(&mut self, r: Option<JobInfo>) {
        let s = match r {
            None => "no such job".to_string(),
            Some(j) => format!(
                "{} {:?} {} total {} present {} fetched {} missed {} ahead {} error {:?}",
                j.id, j.label, j.state.as_str(), j.total, j.present, j.fetched, j.missed, j.ahead, j.error
            ),
        };
        writeln!(self.out, "job: {s}").unwrap();
    }
}

fn single_512_byte_read_then_its_neighbours() -> String {
    let mut r = rig();
    for off in [0, 512, 4096, 64 * KIB - 512, 64 * KIB] {
        r.read(off, 512);
    }
    r.index();
    r.out
}

fn read_across_three_lines_partly_cached() -> String {
    let mut r = rig();
    r.read(LINE + 8192, 4096);
    r.read(LINE - 512, LINE + 1024);
    r.read(LINE - 512, LINE + 1024);
    r.index();
    r.out
}

fn whole_disk_in_one_read_twice() -> String {
    let mut r = rig_with(2, 8, 0, 4096, Options::default());
    r.read(0, 2 * MIB);
    r.read(0, 2 * MIB);
    r.out
}

fn read_larger_than_the_cache() -> String {
    let mut r = rig_with(8, 4, 0, 4096, Options::default());
    r.read(0, 8 * MIB);
    r.index();
    r.read(0, 8 * MIB);
    r.index();
    r.count(&[(0, 8 * MIB)]);
    r.out
}

fn unaligned_writes_of_all_kinds() -> String {
    let mut r = rig();
    r.read(0, 32 * KIB);
    r.write(512, 512, 201, false);
    r.write(4096 - 512, 1024, 202, false);
    r.write(8192 + 512, 8192, 203, true);
    r.write(20480, 4096, 204, false);
    r.write(0, 0, 0, true);
    r.write(0, 0, 0, false);
    r.read(0, 32 * KIB);
    r.flush();
    r.out
}

fn writes_to_a_volume_with_512_byte_sectors() -> String {
    let mut r = rig_with(2, 8, 0, 512, Options::default());
    r.read(0, 16 * KIB);
    r.write(512, 512, 201, false);
    r.write(4096 - 512, 1024, 202, false);
    r.unmap(8192 + 512, 1024);
    r.read(0, 16 * KIB);
    r.out
}

fn trims_of_whole_and_partial_sectors() -> String {
    let mut r = rig();
    r.read(0, 32 * KIB);
    r.unmap(4096, 4096);
    r.unmap(8192 + 512, 512);
    r.unmap(12288 + 512, 8192);
    r.unmap(0, 0);
    r.read(0, 32 * KIB);
    r.nas.faults.fail_trims.store(true, SeqCst);
    r.unmap(0, 4096);
    r.read(0, 4096);
    r.out
}

fn requests_out_of_range_or_out_of_step() -> String {
    let mut r = rig();
    r.read(1, 512);
    r.read(0, 1);
    r.read(4 * MIB, 512);
    r.read(4 * MIB, 0);
    r.read(4 * MIB + 512, 0);
    r.write(4 * MIB - 512, 1024, 1, false);
    r.write(3, 512, 1, false);
    r.unmap(4 * MIB, 512);
    r.unmap(0, 100);
    r.out
}

fn nas_failures_on_read_write_and_flush() -> String {
    let mut r = rig();
    r.read(0, 4096);
    r.nas.faults.fail_reads.store(true, SeqCst);
    r.read(0, 4096);
    r.read(MIB, 4096);
    r.nas.faults.fail_reads.store(false, SeqCst);
    r.nas.faults.fail_writes.store(true, SeqCst);
    r.write(0, 4096, 200, false);
    r.nas.faults.fail_writes.store(false, SeqCst);
    r.nas.faults.fail_flushes.store(true, SeqCst);
    r.flush();
    r.write(4096, 4096, 201, true);
    r.nas.faults.fail_flushes.store(false, SeqCst);
    r.read(0, 12288);
    r.read(MIB, 4096);
    r.out
}

fn cache_device_failures_on_fill_and_hit() -> String {
    let mut r = rig();
    r.ssd.faults.fail_writes.store(true, SeqCst);
    r.read(0, 4096);
    r.ssd.faults.fail_writes.store(false, SeqCst);
    r.read(0, 4096);
    r.ssd.faults.fail_reads.store(true, SeqCst);
    r.read(512, 8192);
    r.ssd.faults.fail_reads.store(false, SeqCst);
    r.read(0, 16 * KIB);
    r.index();
    r.out
}

fn calls_after_close_and_a_second_close() -> String {
    let mut r = rig();
    r.read(0, 4096);
    r.close();
    r.close();
    r.read(0, 512);
    r.write(0, 512, 1, false);
    r.unmap(0, 512);
    r.flush();
    r.prefetch(0, 4096);
    r.count(&[(0, 4096)]);
    r.read(1, 512);
    r.out
}

fn planned_reads_and_their_ends() -> String {
    let mut r = rig();
    r.read(LINE, 2 * LINE);
    let mut pieces = Vec::new();
    for (off, len, end) in [
        (LINE + 4096, 8192, Some(HitEnd::Read)),
        (2 * LINE - 4096, 8192, Some(HitEnd::Dropped)),
        (2 * LINE, 4096, Some(HitEnd::Failed(io::Error::other("lost")))),
        (2 * LINE, 4096, None),
        (LINE + 512, 4096, None),
        (LINE, 0, None),
        (0, 4096, None),
    ] {
        let s = match (r.e.plan_hits(off, len, &mut pieces), end) {
            (Some(p), Some(end)) => {
                r.e.finish_hits(p, end);
                format!("{} bytes planned", pieces.iter().map(|p| p.len).sum::<usize>())
            }
            (Some(p), None) => {
                r.e.finish_hits(p, HitEnd::Dropped);
                "planned".to_string()
            }
            (None, _) => format!("not planned, {} pieces", pieces.len()),
        };
        r.show(&format!("plan {off}+{len}"), s);
    }
    r.close();
    r.out
}

fn prefetches_of_every_shape() -> String {
    let mut r = rig_with(9, 16, 0, 4096, Options::default());
    for (off, len) in [
        (0, 0),
        (100, 0),
        (1, 1),
        (64 * KIB - 1, 2),
        (LINE - 4096, LINE),
        (MIB, 4 * MIB),
        (MIB, 4 * MIB + 1),
        (9 * MIB - 512, 4 * MIB),
        (9 * MIB, 0),
    ] {
        r.prefetch(off, len);
    }
    r.index();
    r.count(&[(0, MIB), (MIB + 1, 1), (8 * MIB, 8 * MIB)]);
    r.out
}

fn prefetch_into_a_cache_with_too_few_slots() -> String {
    let mut r = rig_with(8, 4, 0, 4096, Options::default());
    r.prefetch(0, 4 * MIB);
    r.index();
    r.count(&[(0, 8 * MIB)]);
    r.read(0, 4096);
    r.out
}

fn lines_read_twice_stay_through_a_scan() -> String {
    let mut r = rig_with(32, 8, 0, 4096, Options::default());
    for _ in 0..3 {
        for i in 0..8 {
            r.e.read(i * LINE, &mut [0; 4096]).unwrap();
        }
    }
    r.index();
    for i in 8..128 {
        r.e.read(i * LINE, &mut [0; 4096]).unwrap();
    }
    r.index();
    r.count(&[(0, 8 * LINE)]);
    r.out
}

fn promotion_needing_three_more_reads() -> String {
    let opts = Options { promote_min_freq: 3, small_percent: 50, ..Options::default() };
    let mut r = rig_with(32, 8, 0, 4096, opts);
    for (line, times) in [(0, 1), (1, 2), (2, 3), (3, 4), (4, 5)] {
        for _ in 0..times {
            r.e.read(line * LINE, &mut [0; 4096]).unwrap();
        }
    }
    for i in 8..64 {
        r.e.read(i * LINE, &mut [0; 4096]).unwrap();
    }
    r.index();
    for line in 0..5 {
        r.count(&[(line * LINE, LINE)]);
    }
    r.out
}

fn jobs_done_empty_and_refused() -> String {
    let mut r = rig();
    let p = Prefetcher::start(r.e.clone()).unwrap();
    for (label, ranges) in [
        ("two ranges", vec![(MIB, 3 * 64 * KIB), (0, 1)]),
        ("nothing", vec![]),
        ("same again", vec![(0, 2 * MIB)]),
        ("too far", vec![(4 * MIB - 1, 2)]),
        ("line\r\nend\u{7f}", vec![(4 * MIB - 1, 1)]),
    ] {
        match p.submit(label, &ranges, 1) {
            Ok((id, total)) => {
                writeln!(r.out, "submitted {id} of {total} bytes").unwrap();
                r.job(p.wait(id, LONG));
            }
            Err(e) => writeln!(r.out, "refused: {e}").unwrap(),
        }
    }
    r.job(p.job(77));
    for j in p.jobs() {
        r.job(Some(j));
    }
    p.stop();
    let late = p.submit("late", &[], 0);
    writeln!(r.out, "{late:?}, cancelled {}", p.cancel(None)).unwrap();
    r.close();
    r.out
}

pub fn scenarios() -> Vec<(&'static str, fn() -> String)> {
    vec![
        ("single_512_byte_read_then_its_neighbours", single_512_byte_read_then_its_neighbours),
        ("read_across_three_lines_partly_cached", read_across_three_lines_partly_cached),
        ("whole_disk_in_one_read_twice", whole_disk_in_one_read_twice),
        ("read_larger_than_the_cache", read_larger_than_the_cache),
        ("unaligned_writes_of_all_kinds", unaligned_writes_of_all_kinds),
        ("writes_to_a_volume_with_512_byte_sectors", writes_to_a_volume_with_512_byte_sectors),
        ("trims_of_whole_and_partial_sectors", trims_of_whole_and_partial_sectors),
        ("requests_out_of_range_or_out_of_step", requests_out_of_range_or_out_of_step),
        ("nas_failures_on_read_write_and_flush", nas_failures_on_read_write_and_flush),
        ("cache_device_failures_on_fill_and_hit", cache_device_failures_on_fill_and_hit),
        ("calls_after_close_and_a_second_close", calls_after_close_and_a_second_close),
        ("planned_reads_and_their_ends", planned_reads_and_their_ends),
        ("prefetches_of_every_shape", prefetches_of_every_shape),
        ("prefetch_into_a_cache_with_too_few_slots", prefetch_into_a_cache_with_too_few_slots),
        ("lines_read_twice_stay_through_a_scan", lines_read_twice_stay_through_a_scan),
        ("promotion_needing_three_more_reads", promotion_needing_three_more_reads),
        ("jobs_done_empty_and_refused", jobs_done_empty_and_refused),
    ]
}
