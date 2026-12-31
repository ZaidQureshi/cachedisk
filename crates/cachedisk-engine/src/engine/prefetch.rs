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

use super::*;

/// Most bytes one [`Engine::prefetch`] call may cover.
pub const MAX_PREFETCH: u64 = 4 * MIB;

/// Lines [`Engine::count_cached`] looks at per hold of the engine lock.
const COUNT_SLICE: u64 = 4096;

/// What [`Engine::prefetch`] did with a range (whole fetch units), in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Prefetched {
    /// Already on the SSD, or being fetched by a read.
    pub present: u64,
    /// Fetched and now valid in the read cache.
    pub fetched: u64,
    /// Left out: raced by a write, without a slot, or not written to the SSD because of an error.
    pub missed: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheCount {
    /// Of the ranges, in whole 4 KiB blocks.
    pub bytes: u64,
    /// Of them, on the SSD: in the read cache or the write log.
    pub present: u64,
    /// Cache lines the ranges touch, and those of them that need a new slot.
    pub lines: u64,
    pub new_lines: u64,
}

fn block_bytes(mask: u64) -> u64 {
    mask.count_ones() as u64 * BLOCK
}

impl Engine {
    pub const LINE_SIZE: u64 = LINE;

    /// The unit in which misses and prefetches are fetched.
    pub fn fetch_unit(&self) -> u64 {
        self.unit_blocks as u64 * BLOCK
    }

    /// NAS reads that a program is waiting for.
    pub fn nas_reads_in_flight(&self) -> u64 {
        self.nas_readers.load(Relaxed)
    }

    /// While on, data that reads bring in is kept like prefetched data. For programs that read files to
    /// prefetch them.
    pub fn set_keep_reads(&self, on: bool) {
        self.keep_reads.store(on, Relaxed);
    }

    pub fn keep_reads(&self) -> bool {
        self.keep_reads.load(Relaxed)
    }

    /// Fetches what is not on the SSD of a range, widened to whole fetch units and cut at the end of the
    /// disk, into the read cache. Fails at once when the NAS link is not up.
    pub fn prefetch(&self, off: u64, len: u64) -> io::Result<Prefetched> {
        if len > MAX_PREFETCH || off >= self.virtual_size {
            return Err(invalid(format!(
                "prefetch of {len} bytes at {off}: at most {MAX_PREFETCH} bytes inside the disk"
            )));
        }
        let _gate = self.enter()?;
        let mut out = Prefetched::default();
        let (start, end) = widen(off, off + len, self.fetch_unit());
        let end = end.min(self.virtual_size);
        if start >= end {
            return Ok(out);
        }
        let mut fills = self.plan_prefetch(start, end, &mut out);
        let units = merge_ranges(fills.iter().flat_map(|f| spans(f.line, expand(f.blocks, self.unit_blocks))));
        let r = self.fetch(units, self.link.due(Class::Prefetch), |at, data| {
            add(&self.count.prefetch_nas_bytes, data.len() as u64);
            for f in &mut fills {
                let written = self.write_fill(f, at, data);
                add(&self.count.fill_bytes, written);
                add(&self.count.prefetch_fill_bytes, written);
            }
        });
        let mut st = self.lock();
        for f in &fills {
            let valid = self.publish(&mut st.index, f, 0);
            out.fetched += block_bytes(valid);
            out.missed += block_bytes(f.blocks & !valid);
        }
        drop(st);
        self.filled.notify_all();
        r.map(|()| out)
    }

    fn plan_prefetch(&self, start: u64, end: u64, out: &mut Prefetched) -> Vec<Fill> {
        let mut st = self.lock();
        let State { index: idx, dirty, .. } = &mut *st;
        let mut fills = Vec::new();
        for line in lines(start, end) {
            let range = block_mask(line, start, end);
            let slot = idx.lookup(line);
            let valid = slot.map_or(0, |s| idx.slot(s).valid);
            let (writing, filling) = idx.busy(line).map_or((false, 0), |b| (b.writes > 0, b.filling));
            let want = range & !(valid | filling | dirty_blocks(dirty, line));
            out.present += block_bytes(range & !want);
            if let Some(s) = slot {
                idx.keep(s);
            }
            if want == 0 {
                continue;
            }
            // A fill that overlaps a write in flight would be dropped.
            let slot = if writing { None } else { slot.or_else(|| idx.allocate_in(line, true)) };
            match slot {
                Some(s) => fills.extend(begin_fill(idx, line, s, want)),
                None => out.missed += block_bytes(want),
            }
        }
        fills
    }

    /// Counts how much of `ranges` (offset and length, sorted by offset, not overlapping) is on the SSD.
    /// Ranges past the end of the disk are cut there.
    pub fn count_cached(&self, ranges: &[(u64, u64)]) -> io::Result<CacheCount> {
        let _gate = self.enter()?;
        let mut out = CacheCount::default();
        // The last line seen and its blocks in the ranges, so that ranges sharing a line count it once.
        let mut last: Option<(u64, u64)> = None;
        let mut st = self.lock();
        for &(off, len) in ranges {
            let end = off.saturating_add(len).min(self.virtual_size);
            if off >= end {
                continue;
            }
            for line in lines(off, end) {
                let mask = block_mask(line, off, end);
                match &mut last {
                    Some((l, m)) if *l == line => *m |= mask,
                    _ => {
                        let Some(done) = last.replace((line, mask)) else { continue };
                        out.count_line(&st, done);
                        if out.lines % COUNT_SLICE == 0 {
                            // Let requests in.
                            drop(st);
                            std::thread::yield_now();
                            st = self.lock();
                        }
                    }
                }
            }
        }
        if let Some(done) = last {
            out.count_line(&st, done);
        }
        Ok(out)
    }
}

impl CacheCount {
    fn count_line(&mut self, st: &State, (line, mask): (u64, u64)) {
        let slot = st.index.lookup(line);
        let valid = slot.map_or(0, |s| st.index.slot(s).valid);
        let dirty = dirty_blocks(&st.dirty, line);
        self.bytes += block_bytes(mask);
        self.present += block_bytes(mask & (valid | dirty));
        self.lines += 1;
        self.new_lines += (slot.is_none() && mask & !dirty != 0) as u64;
    }
}
