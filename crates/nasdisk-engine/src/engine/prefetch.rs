//! Prefetch: fetching ranges of the virtual disk into the read cache ahead
//! of use, at the NAS's lowest priority.
//!
//! A prefetch is a read without a reader. The blocks of a range that are
//! not on the SSD (valid in the read cache, or with newer data in the write
//! log) are fetched from the NAS in whole fetch units and written to the
//! SSD under the same claims and generation check as a read's fill, so a
//! write that races the fetch wins and the fetched copy is dropped. The
//! lines go to the main queue (see `Index::keep`): data fetched ahead of
//! use must not leave with the next one-time scan.
//!
//! Prefetch reads use their own NAS class: they never wait for the link or
//! probe it, their errors do not take it down, and they do not count as
//! foreground reads, so writeback does not hold back for them.

use super::{block_mask, dirty_masks, nanos, runs, Engine, Extent, State, BLOCK_SHIFT, LINE, LINE_SHIFT, MIB};
use crate::link::Class;
use std::io;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;

/// Most bytes one [`Engine::prefetch`] call may cover.
pub const MAX_PREFETCH: u64 = 4 * MIB;

/// Lines [`Engine::count_cached`] looks at per hold of the engine lock.
const COUNT_SLICE: u64 = 4096;

/// What [`Engine::prefetch`] did with a range (whole fetch units).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Prefetched {
    /// Bytes already on the SSD, or being fetched by a read right now.
    pub present: u64,
    /// Bytes fetched from the NAS and now valid in the read cache.
    pub fetched: u64,
    /// Bytes left out: a write to their line was in flight or raced the
    /// fetch, no slot could be freed, or writing them to the SSD failed.
    pub missed: u64,
}

/// What [`Engine::count_cached`] found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheCount {
    /// Bytes of the ranges, in whole 4 KiB blocks.
    pub bytes: u64,
    /// Of them, bytes on the SSD: valid in the read cache, or with newer
    /// data in the write log.
    pub present: u64,
    /// Cache lines (256 KiB) the ranges touch, and of them those with
    /// nothing cached: a prefetch needs a free or evicted slot for each.
    pub lines: u64,
    pub new_lines: u64,
}

fn block_bytes(mask: u64) -> u64 {
    (mask.count_ones() as u64) << BLOCK_SHIFT
}

/// A line a prefetch fills.
struct Fill {
    line: u64,
    slot: u32,
    /// Blocks claimed: fetched from the NAS and written to the SSD.
    fill: u64,
    /// The line's write generation at the claim.
    gen: u64,
    /// Of `fill`, blocks written to the SSD.
    done: u64,
}

impl Engine {
    /// Size of a cache line: the cache holds whole lines' worth of slots.
    pub const LINE_SIZE: u64 = LINE;

    /// The unit misses and prefetches are fetched from the NAS in.
    pub fn fetch_unit(&self) -> u64 {
        (self.unit_blocks as u64) << BLOCK_SHIFT
    }

    /// Foreground NAS reads in progress (reads a program is waiting for).
    pub fn nas_reads_in_flight(&self) -> u64 {
        self.nas_readers.load(Relaxed)
    }

    /// While on, data that reads bring in is kept like prefetched data:
    /// new lines go to the main queue, and lines read while still in the
    /// small queue move there. For programs that read files to prefetch
    /// them (when their blocks can't be found on the disk).
    pub fn set_keep_reads(&self, on: bool) {
        self.keep_reads.store(on, Relaxed);
    }

    pub fn keep_reads(&self) -> bool {
        self.keep_reads.load(Relaxed)
    }

    /// Fetches the blocks of `[off, off + len)` (widened to whole fetch
    /// units, cut at the end of the disk) that are not on the SSD into the
    /// read cache, and keeps the range's lines in the main queue. At most
    /// [`MAX_PREFETCH`] bytes. Fails at once when the NAS link is not up.
    pub fn prefetch(&self, off: u64, len: u64) -> io::Result<Prefetched> {
        if len > MAX_PREFETCH || off >= self.virtual_size {
            return Err(super::invalid(format!(
                "prefetch of {len} bytes at {off}: at most {MAX_PREFETCH} bytes inside the disk"
            )));
        }
        let _gate = self.enter()?;
        let unit = self.fetch_unit();
        let start = off / unit * unit;
        let end = (off + len).div_ceil(unit).saturating_mul(unit).min(self.virtual_size);
        if start >= end {
            return Ok(Prefetched::default());
        }
        let mut out = Prefetched::default();
        let mut fills = self.plan_prefetch(start, end, &mut out);
        let r = self.fetch_fills(&mut fills);
        self.finish_prefetch(&fills, &mut out);
        r.map(|()| out)
    }

    /// Finds what to fetch and claims it, under the engine lock.
    fn plan_prefetch(&self, start: u64, end: u64, out: &mut Prefetched) -> Vec<Fill> {
        let mut st = self.lock();
        let st = &mut *st;
        let near: Vec<Extent> =
            if self.wlog.is_some() && st.dirty.len() > 0 { st.dirty.overlapping(start, end) } else { Vec::new() };
        let idx = &mut st.index;
        let mut fills = Vec::new();
        for line in start >> LINE_SHIFT..=(end - 1) >> LINE_SHIFT {
            let range = block_mask(line, start, end);
            let (_, dirty) = dirty_masks(line, &near);
            let slot = idx.lookup(line);
            let valid = slot.map_or(0, |s| idx.slot(s).valid);
            let (writing, filling) = idx.busy(line).map_or((false, 0), |b| (b.writes > 0, b.filling));
            let present = range & (valid | dirty | filling);
            out.present += block_bytes(present);
            if let Some(s) = slot {
                idx.keep(s);
            }
            let want = range & !present;
            if want == 0 {
                continue;
            }
            // A fill that overlaps a write in flight would be dropped.
            if writing {
                out.missed += block_bytes(want);
                continue;
            }
            let Some(s) = slot.or_else(|| idx.allocate_in(line, true)) else {
                out.missed += block_bytes(want);
                continue;
            };
            let b = idx.busy_mut(line);
            b.fills += 1;
            b.filling |= want;
            let gen = b.gen;
            idx.pin(s);
            fills.push(Fill { line, slot: s, fill: want, gen, done: 0 });
        }
        fills
    }

    /// Reads the claimed blocks from the NAS, in whole fetch units and as
    /// few requests as possible, and writes them to their slots.
    fn fetch_fills(&self, fills: &mut [Fill]) -> io::Result<()> {
        let mut reads: Vec<(u64, u64)> = Vec::new();
        for f in fills.iter() {
            let base = f.line << LINE_SHIFT;
            for (b0, b1) in runs(super::expand(f.fill, self.unit_blocks)) {
                let (s, e) = (base + (b0 << BLOCK_SHIFT), base + (b1 << BLOCK_SHIFT));
                match reads.last_mut() {
                    Some(last) if last.1 == s => last.1 = e,
                    _ => reads.push((s, e)),
                }
            }
        }
        let due = self.link.due(Class::Prefetch);
        for (rs, re) in reads {
            let mut t = self.bufs.get((re - rs) as usize);
            let t0 = Instant::now();
            let r = self.link.read(self.nas_base + rs, &mut t, due);
            self.st.nas_reads.fetch_add(1, Relaxed);
            self.st.nas_read_ns.fetch_add(nanos(t0), Relaxed);
            r?;
            self.st.nas_read_bytes.fetch_add(re - rs, Relaxed);
            self.st.prefetch_nas_bytes.fetch_add(re - rs, Relaxed);
            for f in fills.iter_mut() {
                let in_run = block_mask(f.line, rs, re);
                if in_run == 0 {
                    continue;
                }
                let base = f.line << LINE_SHIFT;
                for (b0, b1) in runs(f.fill & in_run) {
                    let (vs, ve) = (base + (b0 << BLOCK_SHIFT), base + (b1 << BLOCK_SHIFT));
                    let at = self.slot_offset(f.slot, b0);
                    match self.ssd.write_at(at, &t[(vs - rs) as usize..(ve - rs) as usize]) {
                        Ok(()) => {
                            f.done |= super::bits(b0, b1);
                            self.st.fill_bytes.fetch_add(ve - vs, Relaxed);
                            self.st.prefetch_fill_bytes.fetch_add(ve - vs, Relaxed);
                        }
                        Err(e) => {
                            self.st.ssd_write_errors.fetch_add(1, Relaxed);
                            self.warn(|| format!("cache write of {} bytes at {at} failed: {e}", ve - vs));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Publishes the fills no write raced, releases the claims and pins,
    /// and wakes reads waiting for these blocks.
    fn finish_prefetch(&self, fills: &[Fill], out: &mut Prefetched) {
        if fills.is_empty() {
            return;
        }
        let mut st = self.lock();
        let idx = &mut st.index;
        for f in fills {
            let b = idx.busy_mut(f.line);
            b.filling &= !f.fill;
            b.fills -= 1;
            let current = b.writes == 0 && b.gen == f.gen;
            idx.busy_done(f.line);
            if current {
                // Fetched ahead of use: valid, but not yet read.
                idx.add_valid(f.slot, f.done, 0);
                out.fetched += block_bytes(f.done);
                out.missed += block_bytes(f.fill & !f.done);
            } else {
                if f.done != 0 {
                    self.st.fills_dropped.fetch_add(1, Relaxed);
                }
                out.missed += block_bytes(f.fill);
            }
            idx.unpin(f.slot);
        }
        drop(st);
        self.filled.notify_all();
    }

    /// Counts how much of `ranges` (byte ranges of the virtual disk, sorted
    /// by offset and not overlapping) is on the SSD, and the cache lines
    /// they need. Ranges past the end of the disk are cut there.
    pub fn count_cached(&self, ranges: &[(u64, u64)]) -> io::Result<CacheCount> {
        let _gate = self.enter()?;
        let mut out = CacheCount::default();
        // The line being counted and the blocks of it the ranges cover, so
        // that ranges sharing a line count it once.
        let mut cur: Option<(u64, u64)> = None;
        let mut st = self.lock();
        let mut counted = 0u64;
        for &(off, len) in ranges {
            let end = off.saturating_add(len).min(self.virtual_size);
            if off >= end {
                continue;
            }
            for line in off >> LINE_SHIFT..=(end - 1) >> LINE_SHIFT {
                let mask = block_mask(line, off, end);
                if let Some((l, m)) = &mut cur {
                    if *l == line {
                        *m |= mask;
                        continue;
                    }
                }
                if let Some((l, m)) = cur.replace((line, mask)) {
                    self.count_line(&st, l, m, &mut out);
                    counted += 1;
                    if counted % COUNT_SLICE == 0 {
                        // Let requests in.
                        drop(st);
                        std::thread::yield_now();
                        st = self.lock();
                    }
                }
            }
        }
        if let Some((l, m)) = cur {
            self.count_line(&st, l, m, &mut out);
        }
        Ok(out)
    }

    fn count_line(&self, st: &State, line: u64, mask: u64, out: &mut CacheCount) {
        let slot = st.index.lookup(line);
        let valid = slot.map_or(0, |s| st.index.slot(s).valid);
        let dirty = if self.wlog.is_some() && st.dirty.len() > 0 {
            let base = line << LINE_SHIFT;
            dirty_masks(line, &st.dirty.overlapping(base, base + LINE)).1
        } else {
            0
        };
        out.bytes += block_bytes(mask);
        out.present += block_bytes(mask & (valid | dirty));
        out.lines += 1;
        if slot.is_none() && mask & !dirty != 0 {
            out.new_lines += 1;
        }
    }
}
