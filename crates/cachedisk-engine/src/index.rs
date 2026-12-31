//! The in-memory index of the read cache: which virtual-disk line each SSD
//! slot holds, which 4 KiB blocks of it are valid, the S3-FIFO replacement
//! queues, and the writes and fills in flight on each line.
//!
//! S3-FIFO (Yang et al., SOSP 2023) keeps a small FIFO queue for new lines
//! (10% of the slots), a main FIFO queue, and a ghost queue of lines recently
//! evicted from the small queue. A line read again while in the small queue
//! moves to the main queue; others leave quickly, so a one-time scan (a game
//! install, a virus scan, a backup) can't flush out the data that is used
//! often.
//!
//! A read counts as "again" only when it touches blocks that were already
//! read since they were cached. Several requests reading through one 256 KiB
//! line in sequence therefore count once, not four times.

use crate::format::{MapEntry, QUEUE_MAIN, QUEUE_SMALL};
use std::collections::{HashMap, VecDeque};

/// The frequency a prefetched line starts with: above data merely read again (1), so that the clock
/// passes it twice before it is evicted, but below data read often (3).
pub(crate) const KEEP_FREQ: u8 = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Queue {
    #[default]
    Free,
    Small,
    Main,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Slot {
    pub line: u64,
    /// Blocks whose data on the SSD matches the NAS.
    pub valid: u64,
    /// Valid blocks that have been read since they were cached.
    pub referenced: u64,
    /// Changes with each allocation, so that stale queue entries can be told.
    pub epoch: u32,
    /// Requests using the slot's data right now, which keep it from being evicted.
    pub pins: u32,
    pub freq: u8,
    pub queue: Queue,
    /// Blocks that writeback copied here from the batch ending at `pending_tag`, not valid until a
    /// verify covers that batch.
    pub pending: u64,
    pub pending_tag: u64,
}

impl Slot {
    /// Whether an entry of queue `q` made at `epoch` still stands for this slot.
    fn current(&self, epoch: u32, q: Queue) -> bool {
        self.epoch == epoch && self.queue == q
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AddPending {
    New,
    Added,
    /// These pending blocks of an older batch were dropped.
    Replaced(u64),
    /// The slot has pending blocks of a newer batch: nothing was added.
    Refused,
}

#[derive(Default, Debug)]
pub(crate) struct Busy {
    pub writes: u32,
    pub fills: u32,
    /// Changes when a write to the line starts or ends: a fill that sees it change may have raced the
    /// write and is discarded.
    pub gen: u64,
    pub filling: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IndexStats {
    pub slots: u64,
    pub used: u64,
    pub small: u64,
    pub main: u64,
    pub ghost: u64,
    pub evictions: u64,
    pub promotions: u64,
    pub ghost_hits: u64,
    pub alloc_failures: u64,
}

#[derive(Default)]
struct Ghost {
    /// (line, tag); stale unless `map` has the same tag.
    fifo: VecDeque<(u64, u64)>,
    map: HashMap<u64, u64>,
    next: u64,
    cap: usize,
}

impl Ghost {
    fn insert(&mut self, line: u64) {
        self.map.insert(line, self.next);
        self.fifo.push_back((line, self.next));
        self.next += 1;
        while self.map.len() > self.cap || self.fifo.len() > 2 * self.cap + 16 {
            let Some((line, tag)) = self.fifo.pop_front() else { break };
            if self.map.get(&line) == Some(&tag) {
                self.map.remove(&line);
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Index {
    slots: Vec<Slot>,
    map: HashMap<u64, u32>,
    free: Vec<u32>,
    /// (slot, epoch), oldest first; [`Slot::current`] tells the stale entries.
    small: VecDeque<(u32, u32)>,
    main: VecDeque<(u32, u32)>,
    small_target: u64,
    main_cap: u64,
    ghost: Ghost,
    busy: HashMap<u64, Busy>,
    promote_min_freq: u8,
    /// Without `used` and `ghost`; `small` and `main` count the current entries of the queues.
    stats: IndexStats,
}

impl Index {
    pub fn new(slots: u32, small_percent: u32, promote_min_freq: u8) -> Index {
        let n = slots as usize;
        let small_target = (n * small_percent as usize / 100).max(1);
        let main_cap = n.saturating_sub(small_target).max(1);
        Index {
            slots: vec![Slot::default(); n],
            map: HashMap::with_capacity(n),
            free: (0..slots).rev().collect(),
            small_target: small_target as u64,
            main_cap: main_cap as u64,
            ghost: Ghost { cap: main_cap, ..Default::default() },
            promote_min_freq: promote_min_freq.clamp(1, 3),
            stats: IndexStats { slots: slots as u64, ..Default::default() },
            ..Default::default()
        }
    }

    pub fn lookup(&self, line: u64) -> Option<u32> {
        self.map.get(&line).copied()
    }

    pub fn slot(&self, s: u32) -> &Slot {
        &self.slots[s as usize]
    }

    fn slot_mut(&mut self, s: u32) -> &mut Slot {
        &mut self.slots[s as usize]
    }

    /// Gives `line`, which has none, a slot without valid blocks, evicting another line if needed.
    /// `None` if every slot is pinned.
    pub fn allocate(&mut self, line: u64) -> Option<u32> {
        self.allocate_in(line, false)
    }

    /// Like [`Index::allocate`]; with `keep` the line goes straight to the main queue with frequency
    /// [`KEEP_FREQ`]: data fetched ahead of use (prefetch) must not leave with the next scan.
    pub fn allocate_in(&mut self, line: u64, keep: bool) -> Option<u32> {
        debug_assert!(!self.map.contains_key(&line));
        let s = match self.free.pop() {
            Some(s) => s,
            None => self.evict()?,
        };
        let ghost = self.ghost.map.remove(&line).is_some();
        self.stats.ghost_hits += ghost as u64;
        let slot = self.slot_mut(s);
        debug_assert_eq!(slot.pins, 0);
        let freq = if keep { KEEP_FREQ } else { 0 };
        *slot = Slot { line, epoch: slot.epoch.wrapping_add(1), freq, ..Slot::default() };
        self.enqueue(s, if ghost || keep { Queue::Main } else { Queue::Small });
        self.map.insert(line, s);
        Some(s)
    }

    /// Puts a slot that is in no queue at the end of `q`.
    fn enqueue(&mut self, s: u32, q: Queue) {
        let slot = self.slot_mut(s);
        slot.queue = q;
        let entry = (s, slot.epoch);
        if q == Queue::Main {
            self.main.push_back(entry);
            self.stats.main += 1;
        } else {
            self.small.push_back(entry);
            self.stats.small += 1;
        }
    }

    /// Moves a slot from the small queue, where its entry becomes stale, to the main queue.
    fn promote(&mut self, s: u32) {
        self.stats.small -= 1;
        self.stats.promotions += 1;
        self.enqueue(s, Queue::Main);
    }

    fn evict(&mut self) -> Option<u32> {
        let small_first = self.stats.small >= self.small_target || self.stats.main == 0;
        let found = if small_first {
            self.evict_small().or_else(|| self.evict_main())
        } else {
            self.evict_main().or_else(|| self.evict_small())
        };
        self.stats.alloc_failures += found.is_none() as u64;
        found
    }

    /// Takes the oldest unpinned slot off queue `q`, moving pinned ones to its end. Each entry looked
    /// at costs one of `budget`; `None` once that or the queue is used up.
    fn pop_oldest(&mut self, q: Queue, budget: &mut usize) -> Option<u32> {
        let queue = if q == Queue::Main { &mut self.main } else { &mut self.small };
        while *budget > 0 {
            *budget -= 1;
            let (s, epoch) = queue.pop_front()?;
            let slot = &self.slots[s as usize];
            if !slot.current(epoch, q) {
                continue;
            }
            if slot.pins == 0 {
                return Some(s);
            }
            queue.push_back((s, epoch));
        }
        None
    }

    /// Lines read again move to the main queue; the first other one is evicted and becomes a ghost.
    fn evict_small(&mut self) -> Option<u32> {
        let mut budget = self.small.len();
        while let Some(s) = self.pop_oldest(Queue::Small, &mut budget) {
            if self.slot(s).freq < self.promote_min_freq {
                self.ghost.insert(self.slots[s as usize].line);
                return Some(self.evicted(s));
            }
            self.promote(s);
            if self.stats.main > self.main_cap {
                if let Some(s) = self.evict_main() {
                    return Some(s);
                }
            }
        }
        None
    }

    /// Lines read since their last pass go round again, with a lower frequency.
    fn evict_main(&mut self) -> Option<u32> {
        let mut budget = 4 * self.main.len() + 1;
        while let Some(s) = self.pop_oldest(Queue::Main, &mut budget) {
            let slot = self.slot_mut(s);
            if slot.freq == 0 {
                return Some(self.evicted(s));
            }
            slot.freq -= 1;
            let epoch = slot.epoch;
            self.main.push_back((s, epoch));
        }
        None
    }

    fn evicted(&mut self, s: u32) -> u32 {
        self.unmap(s);
        self.stats.evictions += 1;
        s
    }

    /// Takes a slot from its line; the caller puts it on the free list or uses it.
    fn unmap(&mut self, s: u32) {
        let slot = &mut self.slots[s as usize];
        match slot.queue {
            Queue::Main => self.stats.main -= 1,
            _ => self.stats.small -= 1,
        }
        self.map.remove(&slot.line);
        *slot = Slot { line: slot.line, epoch: slot.epoch, pending_tag: slot.pending_tag, ..Slot::default() };
    }

    /// Frees a slot that is not pinned and has neither valid nor pending blocks.
    fn free_if_empty(&mut self, s: u32) {
        let slot = self.slot(s);
        if slot.pins > 0 || slot.valid | slot.pending != 0 || slot.queue == Queue::Free {
            return;
        }
        self.unmap(s);
        self.free.push(s);
        self.compact();
    }

    /// Drops stale queue entries before the queues grow much beyond the live lines.
    fn compact(&mut self) {
        let small = (&mut self.small, Queue::Small, self.stats.small);
        let main = (&mut self.main, Queue::Main, self.stats.main);
        for (queue, q, live) in [small, main] {
            if queue.len() as u64 > 2 * live + 1024 {
                queue.retain(|&(s, epoch)| self.slots[s as usize].current(epoch, q));
            }
        }
    }

    pub fn pin(&mut self, s: u32) {
        self.slot_mut(s).pins += 1;
    }

    /// Frees the slot if that was the last pin and no valid or pending block is left.
    pub fn unpin(&mut self, s: u32) {
        self.slot_mut(s).pins -= 1;
        self.free_if_empty(s);
    }

    /// Moves a cached line to the main queue, with a frequency of at least [`KEEP_FREQ`].
    pub fn keep(&mut self, s: u32) {
        let slot = self.slot_mut(s);
        debug_assert_ne!(slot.queue, Queue::Free);
        slot.freq = slot.freq.max(KEEP_FREQ);
        if slot.queue == Queue::Small {
            self.promote(s);
            self.compact();
        }
    }

    /// Records a read that found `hits` valid. Only blocks read before raise the frequency, so reading
    /// through a line in several requests counts once.
    pub fn touch(&mut self, s: u32, hits: u64) {
        let slot = self.slot_mut(s);
        if hits & slot.referenced != 0 {
            slot.freq = (slot.freq + 1).min(3);
        }
        slot.referenced |= hits;
    }

    pub fn add_valid(&mut self, s: u32, blocks: u64, referenced: u64) {
        let slot = self.slot_mut(s);
        debug_assert!(slot.pins > 0);
        slot.valid |= blocks;
        slot.referenced |= blocks & referenced;
    }

    pub fn drop_blocks(&mut self, s: u32, blocks: u64) {
        let slot = self.slot_mut(s);
        slot.valid &= !blocks;
        slot.referenced &= !blocks;
    }

    pub fn invalidate(&mut self, line: u64, blocks: u64) {
        if let Some(s) = self.lookup(line) {
            self.drop_blocks(s, blocks);
            self.slot_mut(s).pending &= !blocks;
            self.free_if_empty(s);
        }
    }

    /// Adds pending blocks of the batch ending at `tag` to a pinned slot, which holds those of the
    /// newest batch only.
    pub fn add_pending(&mut self, s: u32, blocks: u64, tag: u64) -> AddPending {
        let slot = self.slot_mut(s);
        debug_assert!(slot.pins > 0);
        let done = match slot.pending {
            0 => AddPending::New,
            _ if slot.pending_tag > tag => return AddPending::Refused,
            _ if slot.pending_tag == tag => {
                slot.pending |= blocks;
                return AddPending::Added;
            }
            older => AddPending::Replaced(older),
        };
        slot.pending = blocks;
        slot.pending_tag = tag;
        done
    }

    /// The pending blocks of the batch ending at `tag`, if the slot still holds `line` as allocated at
    /// `epoch`.
    pub fn pending_of(&self, s: u32, epoch: u32, line: u64, tag: u64) -> u64 {
        let slot = self.slot(s);
        if slot.epoch == epoch && slot.line == line && slot.pending_tag == tag {
            slot.pending // none in a free slot
        } else {
            0
        }
    }

    pub fn settle_pending(&mut self, s: u32, blocks: u64) {
        let slot = self.slot_mut(s);
        slot.valid |= blocks & slot.pending;
        slot.pending = 0;
        self.free_if_empty(s);
    }

    pub fn busy(&self, line: u64) -> Option<&Busy> {
        self.busy.get(&line)
    }

    pub fn busy_mut(&mut self, line: u64) -> &mut Busy {
        self.busy.entry(line).or_default()
    }

    pub fn busy_done(&mut self, line: u64) {
        if self.busy(line).is_some_and(|b| b.writes == 0 && b.fills == 0) {
            let done = self.busy.remove(&line);
            debug_assert!(done.is_some_and(|b| b.filling == 0));
        }
    }

    #[cfg(test)]
    pub fn cached(&self) -> Vec<(u32, u64, u64)> {
        self.map.iter().map(|(&line, &s)| (s, line, self.slot(s).valid)).collect()
    }

    pub fn idle(&self) -> bool {
        self.busy.is_empty() && self.slots.iter().all(|s| s.pins == 0)
    }

    pub fn stats(&self) -> IndexStats {
        IndexStats { used: self.map.len() as u64, ghost: self.ghost.map.len() as u64, ..self.stats }
    }

    /// The lines with valid blocks: small queue then main queue, oldest first.
    pub fn export(&self) -> Vec<MapEntry> {
        let mut out = Vec::with_capacity(self.map.len());
        for (entries, q, queue) in [(&self.small, Queue::Small, QUEUE_SMALL), (&self.main, Queue::Main, QUEUE_MAIN)] {
            for &(slot, epoch) in entries {
                let &Slot { line, valid, referenced, freq, .. } = self.slot(slot);
                if valid != 0 && self.slot(slot).current(epoch, q) {
                    out.push(MapEntry { line, valid, referenced, slot, freq, queue });
                }
            }
        }
        out
    }

    /// Loads a saved map of a disk of `lines` lines into an empty index, which is unusable after an error.
    pub fn import(&mut self, entries: &[MapEntry], lines: u64) -> Result<(), String> {
        assert!(self.map.is_empty(), "import into a used index");
        for &MapEntry { line, valid, referenced, slot, freq, queue } in entries {
            if self.slots.get(slot as usize).map_or(true, |s| s.queue != Queue::Free) {
                return Err(format!("slot {slot} is out of range or used twice"));
            }
            if line >= lines || self.map.contains_key(&line) {
                return Err(format!("line {line} is out of range or cached twice"));
            }
            if valid == 0 || freq > 3 || referenced & !valid != 0 {
                return Err(format!("line {line} has an invalid entry"));
            }
            let q = match queue {
                QUEUE_SMALL => Queue::Small,
                QUEUE_MAIN => Queue::Main,
                _ => return Err(format!("line {line} is in unknown queue {queue}")),
            };
            *self.slot_mut(slot) = Slot { line, valid, referenced, freq, epoch: 1, ..Slot::default() };
            self.enqueue(slot, q);
            self.map.insert(line, slot);
        }
        self.free.retain(|&s| self.slots[s as usize].queue == Queue::Free);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads a line as the engine would: allocate on a miss, fill all its
    /// blocks, and count the read.
    fn read(ix: &mut Index, line: u64) -> bool {
        match ix.lookup(line) {
            Some(s) => {
                ix.touch(s, u64::MAX);
                true
            }
            None => {
                let s = ix.allocate(line).expect("a slot");
                ix.pin(s);
                ix.add_valid(s, u64::MAX, u64::MAX);
                ix.unpin(s);
                false
            }
        }
    }

    #[test]
    fn scan_does_not_flush_hot_lines() {
        let mut ix = Index::new(100, 10, 1);
        // A hot set of 50 lines, read twice so they reach the main queue.
        for _ in 0..3 {
            for l in 0..50 {
                read(&mut ix, l);
            }
        }
        // A long one-time scan.
        for l in 1000..11_000 {
            read(&mut ix, l);
        }
        let hits = (0..50).filter(|&l| ix.lookup(l).is_some()).count();
        assert_eq!(hits, 50, "{:?}", ix.stats());
        // The hot lines sit in the main queue; the scan only cycles through
        // the small queue, which keeps whatever space the main queue doesn't
        // need.
        let st = ix.stats();
        assert_eq!((st.used, st.main, st.small), (100, 50, 50), "{st:?}");
        assert_eq!(st.evictions, 9_950);
    }

    /// Fetches a line ahead of use as prefetch does: into the main queue,
    /// its blocks valid but not yet read.
    fn prefetch(ix: &mut Index, line: u64) {
        match ix.lookup(line) {
            Some(s) => ix.keep(s),
            None => {
                let s = ix.allocate_in(line, true).expect("a slot");
                ix.pin(s);
                ix.add_valid(s, u64::MAX, 0);
                ix.unpin(s);
            }
        }
    }

    /// A full cache: 9,000 lines read twice (main queue) and 1,000 read
    /// once (small queue).
    fn full_cache() -> Index {
        let mut ix = Index::new(10_000, 10, 1);
        for _ in 0..2 {
            for l in 0..9_000 {
                read(&mut ix, l);
            }
        }
        for l in 100_000..110_000 {
            read(&mut ix, l);
        }
        let st = ix.stats();
        assert_eq!((st.used, st.main, st.small), (10_000, 9_000, 1_000), "{st:?}");
        ix
    }

    #[test]
    fn prefetched_lines_survive_a_scan() {
        let mut ix = full_cache();
        // Prefetch 30% of the cache, then read 20,000 new lines once.
        for l in 50_000..53_000 {
            prefetch(&mut ix, l);
        }
        for l in 200_000..220_000 {
            read(&mut ix, l);
        }
        let kept = (50_000..53_000).filter(|&l| ix.lookup(l).is_some()).count();
        assert_eq!(kept, 3_000, "{:?}", ix.stats());
        // They make room by evicting the main queue's coldest lines; the scan
        // only cycles through the small queue.
        let st = ix.stats();
        assert_eq!((st.used, st.main, st.small), (10_000, 9_000, 1_000), "{st:?}");
    }

    #[test]
    fn data_read_once_leaves_with_a_scan() {
        // Why prefetch needs the main queue: the same 3,000 lines read once
        // keep only what the small queue holds, and a scan then takes that.
        let mut ix = full_cache();
        for l in 50_000..53_000 {
            read(&mut ix, l);
        }
        let kept = (50_000..53_000).filter(|&l| ix.lookup(l).is_some()).count();
        assert!(kept <= 1_000, "{kept}");
        for l in 200_000..202_000 {
            read(&mut ix, l);
        }
        let kept = (50_000..53_000).filter(|&l| ix.lookup(l).is_some()).count();
        assert_eq!(kept, 0, "{:?}", ix.stats());
    }

    #[test]
    fn keep_moves_a_line_to_main() {
        let mut ix = Index::new(100, 10, 1);
        read(&mut ix, 5);
        let s = ix.lookup(5).unwrap();
        assert_eq!((ix.slot(s).queue, ix.slot(s).freq), (Queue::Small, 0));
        ix.keep(s);
        assert_eq!((ix.slot(s).queue, ix.slot(s).freq), (Queue::Main, KEEP_FREQ));
        assert_eq!((ix.stats().small, ix.stats().main, ix.stats().promotions), (0, 1, 1));
        // Again: nothing changes; a hotter line keeps its frequency.
        ix.keep(s);
        assert_eq!((ix.stats().main, ix.stats().promotions), (1, 1));
        read(&mut ix, 5);
        read(&mut ix, 5);
        ix.keep(s);
        assert_eq!(ix.slot(s).freq, 3);
        // The stale small-queue entry is skipped, and the map saves the line
        // in the main queue.
        let saved = ix.export();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].queue, QUEUE_MAIN);
        // Many moves leave the small queue compact.
        let mut ix = Index::new(10_000, 10, 1);
        for l in 0..5_000 {
            read(&mut ix, l);
            let s = ix.lookup(l).unwrap();
            ix.keep(s);
        }
        assert!(ix.small.len() < 2_000, "{}", ix.small.len());
    }

    #[test]
    fn ghost_hit_goes_to_main() {
        let mut ix = Index::new(10, 10, 1);
        for l in 0..10 {
            read(&mut ix, l);
        }
        read(&mut ix, 100); // evicts line 0 (oldest in small) into the ghost queue
        assert!(ix.lookup(0).is_none());
        read(&mut ix, 0);
        let s = ix.lookup(0).unwrap();
        assert_eq!(ix.slot(s).queue, Queue::Main);
        assert_eq!(ix.stats().ghost_hits, 1);
    }

    #[test]
    fn pinned_slots_are_never_evicted() {
        let mut ix = Index::new(4, 25, 1);
        let mut slots = vec![];
        for l in 0..4 {
            let s = ix.allocate(l).unwrap();
            ix.pin(s);
            ix.add_valid(s, 1, 0);
            slots.push(s);
        }
        assert!(ix.allocate(99).is_none());
        assert_eq!(ix.stats().alloc_failures, 1);
        ix.unpin(slots[2]);
        let s = ix.allocate(99).unwrap();
        assert_eq!(s, slots[2]);
        assert!(ix.lookup(2).is_none());
    }

    #[test]
    fn invalidating_every_block_frees_the_slot() {
        let mut ix = Index::new(4, 25, 1);
        read(&mut ix, 7);
        let s = ix.lookup(7).unwrap();
        ix.invalidate(7, 0b1111);
        assert_eq!(ix.slot(s).valid, !0b1111);
        ix.invalidate(7, u64::MAX);
        assert!(ix.lookup(7).is_none());
        assert_eq!(ix.stats().used, 0);
        // A pinned slot stays until unpinned.
        read(&mut ix, 8);
        let s = ix.lookup(8).unwrap();
        ix.pin(s);
        ix.invalidate(8, u64::MAX);
        assert!(ix.lookup(8).is_some());
        ix.unpin(s);
        assert!(ix.lookup(8).is_none());
    }

    #[test]
    fn pending_blocks_keep_a_slot_until_settled_or_invalidated() {
        let mut ix = Index::new(4, 25, 1);
        let s = ix.allocate(5).unwrap();
        ix.pin(s);
        assert_eq!(ix.add_pending(s, 0b0110, 100), AddPending::New);
        assert_eq!(ix.add_pending(s, 0b1000, 100), AddPending::Added);
        ix.unpin(s);
        // Pending blocks are not valid, but the slot stays.
        assert_eq!((ix.lookup(5), ix.slot(s).valid), (Some(s), 0));
        let ep = ix.slot(s).epoch;
        assert_eq!(ix.pending_of(s, ep, 5, 100), 0b1110);
        assert_eq!(ix.pending_of(s, ep, 5, 99), 0);
        // A write clears pending blocks as it clears valid ones.
        ix.invalidate(5, 0b0010);
        assert_eq!(ix.pending_of(s, ep, 5, 100), 0b1100);
        ix.settle_pending(s, 0b0100);
        assert_eq!((ix.slot(s).valid, ix.slot(s).pending), (0b0100, 0));
        // A newer batch replaces an older one's pending blocks; an older
        // batch's never replace a newer one's.
        ix.pin(s);
        assert_eq!(ix.add_pending(s, 0b1, 200), AddPending::New);
        assert_eq!(ix.add_pending(s, 0b10000, 300), AddPending::Replaced(0b1));
        assert_eq!(ix.add_pending(s, 0b100000, 250), AddPending::Refused);
        ix.unpin(s);
        // Dropping every pending block of a slot with nothing valid frees it.
        ix.invalidate(5, 0b0100);
        assert!(ix.lookup(5).is_some());
        ix.settle_pending(s, 0);
        assert!(ix.lookup(5).is_none());
    }

    #[test]
    fn stale_queue_entries_are_compacted() {
        let mut ix = Index::new(8, 25, 1);
        for i in 0..10_000u64 {
            read(&mut ix, i % 4);
            ix.invalidate(i % 4, u64::MAX);
        }
        assert!(ix.small.len() < 2_000, "{}", ix.small.len());
    }

    #[test]
    fn export_import_keeps_order_and_state() {
        let mut ix = Index::new(20, 10, 1);
        for l in 0..30 {
            read(&mut ix, l % 25);
        }
        read(&mut ix, 3);
        let saved = ix.export();
        assert_eq!(saved.len() as u64, ix.stats().used);
        let mut ix2 = Index::new(20, 10, 1);
        ix2.import(&saved, 1000).unwrap();
        assert_eq!(ix2.export(), saved);
        assert_eq!(ix2.stats().small, ix.stats().small);
        assert_eq!(ix2.stats().main, ix.stats().main);
        // Allocation continues from the free slots.
        let used = ix2.stats().used;
        let s = ix2.allocate(500).unwrap();
        assert!(saved.iter().all(|e| e.slot != s) || used == 20);

        let mut bad = saved.clone();
        bad[1].slot = bad[0].slot;
        assert!(Index::new(20, 10, 1).import(&bad, 1000).is_err());
        assert!(Index::new(20, 10, 1).import(&saved, 10).is_err());
    }
}
