//! Sequences of reads, writes, TRIMs, prefetches and restarts, and what the
//! cache index and the dirty map are after them. The sequences come from a
//! fixed generator, requests run on one thread, and nothing that depends on
//! the clock is shown.

use cachedisk_engine::format::{read_superblock, MapEntry};
use cachedisk_engine::storage::{MemStorage, Storage};
use cachedisk_engine::{create_cache_with_log, format_image, pending_log, Engine, HitEnd, ImageParams, Options, Uuid};
use std::fmt::Write;
use std::sync::Arc;
use std::time::Duration;

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
const LINE: u64 = 256 * KIB;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

struct Rig {
    nas: Arc<MemStorage>,
    ssd: Arc<MemStorage>,
    opts: Options,
    lines: u64,
}

fn rig(lines: u64, cache_mib: u64, log_mib: u64) -> Rig {
    let nas = Arc::new(MemStorage::new(MIB + lines * LINE, 4096));
    let p = ImageParams { image_uuid: Uuid([7; 16]), virtual_size: None, label: "s".into(), discard: false };
    format_image(&*nas, &p).unwrap();
    let ssd = Arc::new(MemStorage::new(cache_mib * MIB, 4096));
    create_cache_with_log(&*ssd, Uuid([9; 16]), log_mib * MIB).unwrap();
    Rig { nas, ssd, opts: Options { nas_wait: Duration::ZERO, ..Options::default() }, lines }
}

impl Rig {
    fn open(&self, out: &mut String) -> Engine {
        let (e, r) = Engine::open(self.nas.clone(), self.ssd.clone(), self.opts.clone()).unwrap();
        writeln!(
            out,
            "open: warm {} ({}) lines {} records {} dirty {}",
            r.warm, r.cold_reason, r.lines, r.log_records, r.log_dirty_bytes
        )
        .unwrap();
        e
    }

    /// The saved cache map, in its order on the device.
    fn map(&self) -> String {
        let sb = read_superblock(&*self.ssd).unwrap();
        let mut b = vec![0u8; (sb.checkpoint_entries * 32).next_multiple_of(4096) as usize];
        self.ssd.read_at(sb.layout.checkpoint_offsets[sb.checkpoint_copy as usize] + 4096, &mut b).unwrap();
        let mut out = format!("saved {} {:08x}:", sb.checkpoint_entries, sb.checkpoint_crc);
        for c in b.chunks(32).take(sb.checkpoint_entries as usize) {
            let e = MapEntry::decode(c);
            write!(out, " {}:{:x}/{:x}@{}q{}f{}", e.line, e.valid, e.referenced, e.slot, e.queue, e.freq).unwrap();
        }
        out + "\n"
    }
}

/// The index's counters, and the 4 KiB blocks cached or in the log of each line that has some.
fn state(e: &Engine, lines: u64) -> String {
    let s = e.stats().index;
    let mut out = format!(
        "used {}/{} small {} main {} ghost {} evicted {} promoted {} ghost hits {} failures {};",
        s.used, s.slots, s.small, s.main, s.ghost, s.evictions, s.promotions, s.ghost_hits, s.alloc_failures
    );
    for l in 0..lines {
        let n = e.count_cached(&[(l * LINE, LINE)]).unwrap().present / 4096;
        if n > 0 {
            write!(out, " {l}:{n}").unwrap();
        }
    }
    out + "\n"
}

/// Reads with a hot set and scans, some prefetches, writes and TRIMs, and a clean restart in the middle.
fn mixed_use(small_percent: u32, promote_min_freq: u8, seed: u64) -> String {
    let mut r = rig(64, 6, 0);
    r.opts.small_percent = small_percent;
    r.opts.promote_min_freq = promote_min_freq;
    let mut out = String::new();
    let mut rng = Rng(seed);
    let mut e = r.open(&mut out);
    let mut b = vec![0u8; LINE as usize];
    let mut scan = 0;
    for op in 1..=400 {
        let block = |rng: &mut Rng| rng.below(64) * 4096;
        match rng.below(20) {
            0..=7 => {
                let off = rng.below(6) * LINE + block(&mut rng) / 4;
                e.read(off, &mut b[..4096 * 4]).unwrap();
            }
            8..=14 => {
                scan = (scan + 1) % 58;
                e.read((6 + scan) * LINE, &mut b).unwrap();
            }
            15 => {
                e.prefetch(rng.below(64) * LINE, 64 * KIB).unwrap();
            }
            16..=17 => {
                let off = rng.below(64) * LINE + block(&mut rng);
                e.write(off, &[op as u8; 4096], false).unwrap();
            }
            18 => e.unmap(rng.below(63) * LINE + block(&mut rng), LINE).unwrap(),
            _ => {
                e.set_keep_reads(true);
                e.read(rng.below(64) * LINE, &mut b[..64 << 10]).unwrap();
                e.set_keep_reads(false);
            }
        }
        if op % 20 == 0 {
            write!(out, "{op}: {}", state(&e, r.lines)).unwrap();
        }
        if op == 200 {
            e.close().unwrap();
            out += &r.map();
            e = r.open(&mut out);
        }
    }
    e.close().unwrap();
    out + &r.map()
}

fn mixed_use_with_a_tenth_for_new_lines() -> String {
    mixed_use(10, 1, 0x9e37_79b9_7f4a_7c15)
}

fn mixed_use_with_half_for_new_lines() -> String {
    mixed_use(50, 1, 0x1234_5678_9abc_def1)
}

fn mixed_use_promoting_after_three_reads() -> String {
    mixed_use(25, 3, 0x0bad_cafe_dead_beef)
}

fn promotion_settings_outside_one_to_three() -> String {
    let mut out = String::new();
    for min in [0, 1, 3, 4, 255] {
        let mut r = rig(32, 4, 0);
        r.opts.promote_min_freq = min;
        let e = r.open(&mut out);
        let mut b = vec![0u8; LINE as usize];
        for l in [0, 1, 2, 3, 0, 0, 0, 0, 1, 2, 2, 4, 5, 6, 7] {
            e.read(l * LINE, &mut b).unwrap();
        }
        write!(out, "{min}: {}", state(&e, r.lines)).unwrap();
    }
    out
}

/// The slots a map leaves free are used after the restart; the next map shows which.
fn a_warm_start_with_free_slots() -> String {
    let r = rig(32, 5, 0);
    let mut out = String::new();
    let mut b = vec![0u8; LINE as usize];
    for lines in [&[3, 4, 5][..], &[9, 8], &[7], &[1, 2, 3]] {
        let e = r.open(&mut out);
        for l in lines {
            e.read(l * LINE, &mut b).unwrap();
        }
        e.write(4 * LINE, &b, false).unwrap();
        out += &state(&e, r.lines);
        e.close().unwrap();
        out += &r.map();
    }
    out
}

fn lines_pinned_while_others_come_and_go() -> String {
    let r = rig(32, 4, 0);
    let mut out = String::new();
    let e = r.open(&mut out);
    let mut b = vec![0u8; LINE as usize];
    let mut pieces = Vec::new();
    let mut plans = Vec::new();
    for l in 0..12 {
        e.read(l * LINE, &mut b).unwrap();
        if let Some(p) = e.plan_hits(l * LINE, 8192, &mut pieces) {
            write!(out, "pinned {l} {pieces:?}; ").unwrap();
            plans.push(p);
        }
        out += &state(&e, r.lines);
        if l == 7 {
            e.finish_hits(plans.remove(1), HitEnd::Read);
            e.finish_hits(plans.remove(0), HitEnd::Dropped);
        }
    }
    e.write(2 * LINE, &b, false).unwrap(); // over a pinned line
    out += &state(&e, r.lines);
    for p in plans {
        e.finish_hits(p, HitEnd::Read);
        out += &state(&e, r.lines);
    }
    out
}

/// What each 512-byte sector of the disk's first `len` bytes holds.
fn contents(e: &Engine, len: u64) -> String {
    let mut b = vec![0u8; len as usize];
    e.read(0, &mut b).unwrap();
    let mut out = String::new();
    for c in b.chunks(512) {
        assert!(c.iter().all(|&x| x == c[0]), "a torn sector");
        write!(out, " {}", c[0]).unwrap();
    }
    out + "\n"
}

/// Overlapping writes and TRIMs into a log, with a crash, a clean close or a drain now and then.
fn logged_use(seed: u64, trims: u64) -> String {
    // The log has room for all records between two drains: a write into a full one waits.
    let r = rig(8, 7, 2);
    let mut out = String::new();
    let mut rng = Rng(seed);
    let mut e = r.open(&mut out);
    let area = 128; // sectors
    for op in 1..=120u32 {
        let first = rng.below(area - 1);
        let n = 1 + rng.below((area - first).min(24));
        if rng.below(10) < trims {
            e.unmap(first * 512, n * 512).unwrap();
        } else {
            // Every sector of a write differs from its neighbours.
            let data: Vec<u8> = (0..n as u32 * 512).map(|i| (op * 7 + i / 512 * 31) as u8).collect();
            e.write(first * 512, &data, rng.below(8) == 0).unwrap();
        }
        let l = e.stats().log;
        writeln!(out, "{op}: {first}+{n} ranges {} bytes {} log {}", l.dirty_extents, l.dirty_bytes, l.used).unwrap();
        if op % 30 == 0 {
            out += &contents(&e, area * 512);
            match op / 30 {
                1 => drop(e),
                2 => e.close().unwrap(),
                _ => {
                    e.drain().unwrap();
                    let l = e.stats().log;
                    writeln!(out, "drained: ranges {} bytes {} log {}", l.dirty_extents, l.dirty_bytes, l.used)
                        .unwrap();
                    e.close().unwrap();
                }
            }
            let p = pending_log(&*r.ssd).unwrap().1;
            writeln!(out, "pending: records {} bytes {}", p.records, p.dirty_bytes).unwrap();
            e = r.open(&mut out);
            out += &contents(&e, area * 512);
        }
    }
    out
}

fn overlapping_logged_writes() -> String {
    logged_use(0x5151_5151_0000_0001, 0)
}

fn overlapping_logged_writes_and_trims() -> String {
    logged_use(0x7777_0000_7777_0003, 4)
}

fn the_same_block_logged_over_and_over() -> String {
    let r = rig(8, 6, 1);
    let mut out = String::new();
    let e = r.open(&mut out);
    for i in 1..=12u8 {
        e.write(4096, &[i; 4096], false).unwrap();
        e.flush().unwrap();
        if i % 5 == 0 {
            e.drain().unwrap();
        }
        let s = e.stats();
        let l = s.log;
        write!(out, "{i}: ranges {} bytes {} log {}", l.dirty_extents, l.dirty_bytes, l.used).unwrap();
        write!(out, " verifies for overlaps {};", s.wb_overlap_verifies).unwrap();
        out += &contents(&e, 12288);
    }
    out
}

pub fn scenarios() -> Vec<(&'static str, fn() -> String)> {
    vec![
        ("mixed_use_with_a_tenth_for_new_lines", mixed_use_with_a_tenth_for_new_lines),
        ("mixed_use_with_half_for_new_lines", mixed_use_with_half_for_new_lines),
        ("mixed_use_promoting_after_three_reads", mixed_use_promoting_after_three_reads),
        ("promotion_settings_outside_one_to_three", promotion_settings_outside_one_to_three),
        ("a_warm_start_with_free_slots", a_warm_start_with_free_slots),
        ("lines_pinned_while_others_come_and_go", lines_pinned_while_others_come_and_go),
        ("overlapping_logged_writes", overlapping_logged_writes),
        ("overlapping_logged_writes_and_trims", overlapping_logged_writes_and_trims),
        ("the_same_block_logged_over_and_over", the_same_block_logged_over_and_over),
    ]
}
