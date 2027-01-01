//! The cache engine.
//!
//! Reads go through the SSD read cache: blocks found there are read from the
//! SSD, the rest are fetched from the NAS in whole aligned units (64 KiB by
//! default, the zvol's block size), returned, and written to the SSD for next
//! time.
//!
//! Without a write log (a write-through cache), writes go straight through
//! to the NAS and drop the cached copies of the blocks they change; the SSD
//! never holds data the NAS lacks, so losing the SSD loses nothing.
//!
//! With a write log (write-back), a write completes once its record is on
//! the SSD, and a flush costs one SSD flush. A background task copies the
//! log to the NAS epoch by epoch. Reads see logged data through the dirty
//! map until the NAS has it durably. See `docs/write-back.md`.
//!
//! # Concurrency
//!
//! One mutex guards the index. Data moves outside it, with the slots in use
//! pinned. A fill may only mark blocks valid if no write to their line
//! started or finished while it read the NAS and no write is still in
//! flight; otherwise it might cache data a write just replaced. Reads that
//! need blocks another read is filling wait for that fill instead of
//! fetching the same data again.
//!
//! A read whose every block is in the read cache can also be planned with
//! [`Engine::plan_hits`] and read from the SSD by the caller itself, with
//! its own asynchronous I/O, then ended with [`Engine::finish_hits`]; its
//! lines stay pinned in between, as they do during [`Engine::read`].
//!
//! # Persistence
//!
//! A clean shutdown saves the cache map after flushing the SSD, and the next
//! start loads it if the volume was not attached anywhere else in between.
//! After a crash the cache starts empty: the map is only trusted when the
//! superblock says it was closed cleanly.

use crate::align::{AlignedBuf, BufPool};
use crate::crc32c;
use crate::dirty::{DirtyMap, Extent, Src};
use crate::format::{
    self, ImageHeader, ImageState, MapEntry, Superblock, Uuid, BLOCK_SIZE as BLOCK, ENTRY_SIZE, FORMAT_VERSION,
    HEADER_SIZE, IMAGE_DATA_OFFSET, IMAGE_DIRTY, IMAGE_HEADER_OFFSETS, LINE_SIZE as LINE, NO_CHECKPOINT, STATE_CLEAN,
    STATE_OPEN,
};
use crate::index::{Index, IndexStats};
use crate::link::{
    fault_error, fault_of, with_deadline, Class, Due, Fault, FixedNas, LinkOptions, LinkState, LinkStatus, NasDevice,
    NasLink,
};
use crate::log::{self, Entry, Header, Kind, Ring, LOG_ALIGN, MAX_RECORD_DATA, RECORD_HEADER};
use crate::storage::Storage;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::File;
use std::io;
use std::ops::{Range, RangeInclusive};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod prefetch;
mod writeback;
pub use prefetch::{CacheCount, Prefetched, MAX_PREFETCH};
#[cfg(test)]
pub(crate) use writeback::SimAction;
pub use writeback::Step;

const MIB: u64 = 1 << 20;
/// A cache flush this slow is logged: every write that waits for a flush waits as long.
const SLOW_CACHE_FLUSH: Duration = Duration::from_secs(2);
const HITS_WAIT: Duration = Duration::from_secs(10);
const MAP_CHUNK: usize = 4 << 20;

/// All I/O on the virtual disk is a multiple of it.
pub const LOGICAL_BLOCK: u64 = 512;

#[derive(Clone, Debug)]
pub struct Options {
    /// Misses are fetched in whole aligned units of this many bytes: a multiple of 4 KiB that divides
    /// 256 KiB.
    pub fetch_unit: u32,
    /// Share of the slots for the small queue.
    pub small_percent: u32,
    /// Reads of already-read blocks that move a line from the small to the main queue (1 to 3).
    pub promote_min_freq: u8,
    pub warm_start: bool,
    /// Reuse a cache that holds another volume's data, unless its write log still holds some.
    pub allow_rebind: bool,
    /// How often writeback flushes the NAS while data flows, to free log space.
    pub verify_interval: Duration,
    /// Writeback also flushes the NAS once it sent this much (at most a quarter of the log).
    pub verify_bytes: u64,
    /// How long after its last batch writeback flushes the NAS.
    pub idle_verify: Duration,
    /// Least time between two SSD flushes that writeback makes.
    pub writeback_flush_interval: Duration,
    pub writeback_parallel: u32,
    pub writeback_batch: u64,
    /// Write-back: data written back is also copied into the read cache, and becomes valid there once the NAS
    /// has it durably.
    pub cache_writes: bool,
    /// How long a request may wait for the NAS before it fails with "not ready". Zero runs NAS requests
    /// on the caller's thread without deadlines (tests).
    pub nas_wait: Duration,
    pub nas_writeback_wait: Duration,
    /// Once the NAS has been away this long, requests that need it fail at once.
    pub nas_fail_fast: Duration,
    pub nas_probe_interval: Duration,
    /// How often the volume header is read back to check that the volume is still ours (zero: never).
    pub nas_check_interval: Duration,
    pub names: Names,
}

/// What messages call the volume and the place it is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Names {
    pub place: &'static str,
    pub noun: &'static str,
}

impl Default for Names {
    fn default() -> Self {
        Names { place: "NAS", noun: "NAS volume" }
    }
}

impl Default for Options {
    fn default() -> Self {
        let secs = Duration::from_secs;
        Options {
            fetch_unit: 64 << 10,
            small_percent: 10,
            promote_min_freq: 1,
            warm_start: true,
            allow_rebind: false,
            verify_interval: secs(5),
            verify_bytes: 1 << 30,
            idle_verify: secs(1),
            writeback_flush_interval: Duration::from_millis(10),
            writeback_parallel: 8,
            writeback_batch: 32 << 20,
            cache_writes: true,
            nas_wait: secs(15),
            nas_writeback_wait: secs(60),
            nas_fail_fast: secs(120),
            nas_probe_interval: secs(1),
            nas_check_interval: secs(10),
            names: Names::default(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct OpenReport {
    pub warm: bool,
    /// Empty when warm.
    pub cold_reason: String,
    pub lines: u64,
    pub image: ImageHeader,
    pub cache_uuid: Uuid,
    /// The cache that had attached the volume before, if another one.
    pub previous_cache: Option<Uuid>,
    pub write_back: bool,
    pub log_size: u64,
    /// Found in the write log and not yet verified on the NAS.
    pub log_records: u64,
    pub log_dirty_bytes: u64,
}

static WARN_SINK: OnceLock<fn(&str)> = OnceLock::new();

/// Where the engine's warnings go. Only the first call has an effect.
pub fn set_warning_sink(f: fn(&str)) {
    let _ = WARN_SINK.set(f);
}

/// Warns without rate limiting (rare events).
pub(crate) fn warn_now(msg: &str) {
    if let Some(f) = WARN_SINK.get() {
        f(msg);
    }
}

macro_rules! counters {
    ($($(#[$m:meta])* $name:ident),* $(,)?) => {
        #[derive(Default)]
        struct Counters { $($name: AtomicU64,)* }

        /// Times are sums over requests, in nanoseconds.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct Stats {
            $($(#[$m])* pub $name: u64,)*
            pub index: IndexStats,
            pub log: LogStats,
        }

        impl Counters {
            fn snapshot(&self, index: IndexStats, log: LogStats) -> Stats {
                Stats { $($name: self.$name.load(Relaxed),)* index, log }
            }
        }

        impl Stats {
            /// The counters' growth since `earlier`, with this snapshot's index and log figures.
            pub fn since(&self, earlier: &Stats) -> Stats {
                Stats { $($name: self.$name.wrapping_sub(earlier.$name),)* ..*self }
            }
        }
    };
}

counters! {
    read_ops,
    read_bytes,
    read_ns,
    hit_bytes,
    miss_bytes,
    nas_read_bytes,
    ssd_read_bytes,
    ssd_reads,
    ssd_read_ns,
    nas_reads,
    nas_read_ns,
    fill_bytes,
    /// Fills thrown away because a write to their line raced them.
    fills_dropped,
    waits,
    write_ops,
    write_bytes,
    write_ns,
    rmw_ops,
    unmap_ops,
    flush_ops,
    ssd_read_errors,
    ssd_write_errors,
    trim_errors,
    warnings,
    log_records,
    /// Without headers and padding.
    log_bytes,
    log_fua,
    log_flushes,
    log_flush_ns,
    log_waits,
    log_order_waits,
    wb_batches,
    wb_bytes,
    wb_writes,
    wb_trims,
    wb_rmw_reads,
    wb_verifies,
    /// Verifies that the overlap rule forced.
    wb_overlap_verifies,
    wb_errors,
    /// Verifies that found the NAS connection made again.
    wb_reconnects,
    wb_verify_ns,
    wb_flush_ns,
    wb_send_ns,
    wb_epoch_waits,
    wb_verify_waits,
    wb_cache_bytes,
    wb_cache_dropped,
    /// Also in `nas_read_bytes`.
    prefetch_nas_bytes,
    /// Also in `fill_bytes`.
    prefetch_fill_bytes,
    /// Of `read_ops`, those planned with [`Engine::plan_hits`].
    direct_reads,
}

/// In log bytes unless noted; all zero for a write-through cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LogStats {
    pub size: u64,
    pub used: u64,
    pub unsent: u64,
    /// Sent, but not yet verified on the NAS.
    pub unverified: u64,
    /// Of `unsent`, in batches whose NAS writes were queued.
    pub in_flight: u64,
    /// Ranges of the virtual disk whose newest data is in the log, and their bytes.
    pub dirty_extents: u64,
    pub dirty_bytes: u64,
    pub epoch: u64,
    /// Log bytes writeback must send again before the NAS image alone is known to be consistent (after a
    /// restart, or a NAS restart that lost writes it had acknowledged).
    pub resending: u64,
    /// Log positions: of the next record, and how far writeback has sent.
    pub head: u64,
    pub sent: u64,
}

fn add(counter: &AtomicU64, n: u64) {
    counter.fetch_add(n, Relaxed);
}

/// Lines that the byte range `[start, end)`, which is not empty, touches.
fn lines(start: u64, end: u64) -> RangeInclusive<u64> {
    start / LINE..=(end - 1) / LINE
}

/// Blocks of `line` that overlap the byte range `[start, end)`.
fn block_mask(line: u64, start: u64, end: u64) -> u64 {
    let base = line * LINE;
    let (s, e) = (start.max(base), end.min(base + LINE));
    if s >= e {
        return 0;
    }
    bits((s - base) / BLOCK, (e - base).div_ceil(BLOCK))
}

fn bits(b0: u64, b1: u64) -> u64 {
    debug_assert!(b0 <= b1 && b1 <= 64);
    if b0 >= b1 {
        return 0;
    }
    (u64::MAX >> (64 - (b1 - b0))) << b0
}

/// Widens a block mask to whole fetch units of `unit` blocks.
fn expand(mask: u64, unit: u32) -> u64 {
    let one = bits(0, unit as u64);
    (0..64).step_by(unit as usize).map(|i| one << i).filter(|u| mask & u != 0).sum()
}

/// The runs of set bits of a mask, as `(first, end)` pairs.
fn runs(mut mask: u64) -> impl Iterator<Item = (u64, u64)> {
    std::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let first = mask.trailing_zeros() as u64;
        let end = first + (mask >> first).trailing_ones() as u64;
        mask &= !bits(first, end);
        Some((first, end))
    })
}

/// The byte ranges of the virtual disk that runs of blocks of `line` cover.
fn spans(line: u64, blocks: u64) -> impl Iterator<Item = (u64, u64)> {
    runs(blocks).map(move |(b0, b1)| (line * LINE + b0 * BLOCK, line * LINE + b1 * BLOCK))
}

/// Where `[start, end)` is in a buffer that begins at `base`.
fn within(start: u64, end: u64, base: u64) -> Range<usize> {
    (start - base) as usize..(end - base) as usize
}

fn widen(start: u64, end: u64, unit: u64) -> (u64, u64) {
    (start / unit * unit, end.div_ceil(unit) * unit)
}

/// The whole units inside `[start, end)`: none if the result's start is not below its end.
fn narrow(start: u64, end: u64, unit: u64) -> (u64, u64) {
    (start.div_ceil(unit) * unit, end / unit * unit)
}

/// Joins `(start, end)` ranges, sorted by start, that touch or overlap.
pub(crate) fn merge_ranges(ranges: impl IntoIterator<Item = (u64, u64)>) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (s, e) in ranges {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

/// Blocks of `line` fully inside dirty extents, and blocks touched by them.
fn dirty_masks(line: u64, dirty: &[Extent]) -> (u64, u64) {
    let (mut full, mut any) = (0, 0);
    for x in dirty {
        any |= block_mask(line, x.start, x.end);
        let (s, e) = narrow(x.start, x.end, BLOCK);
        full |= block_mask(line, s, e);
    }
    (full, any)
}

/// Blocks of `line` with data in the log.
fn dirty_blocks(dirty: &DirtyMap, line: u64) -> u64 {
    dirty_masks(line, &dirty.overlapping(line * LINE, (line + 1) * LINE)).1
}

fn nanos(since: Instant) -> u64 {
    since.elapsed().as_nanos() as u64
}

fn timed<R>(ops: &AtomicU64, ns: &AtomicU64, request: impl FnOnce() -> R) -> R {
    let t0 = Instant::now();
    let r = request();
    add(ops, 1);
    add(ns, nanos(t0));
    r
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// For state that stays consistent when a thread panics while it holds the lock.
pub(crate) fn lock_any<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

const POISONED: &str = "cache engine lock poisoned";

fn wait<'a>(cv: &Condvar, st: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
    cv.wait(st).expect(POISONED)
}

fn wait_for<'a>(cv: &Condvar, st: MutexGuard<'a, State>, d: Duration) -> MutexGuard<'a, State> {
    cv.wait_timeout(st, d).expect(POISONED).0
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

fn closed_error() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "the cache engine is closed")
}

fn broken_error() -> io::Error {
    fault_error(Fault::CacheDevice, "the write log is unusable after a cache device error")
}

fn cache_error(what: &str, e: io::Error) -> io::Error {
    match fault_of(&e) {
        Some(_) => e,
        None => fault_error(Fault::CacheDevice, format!("{what}: {e}")),
    }
}

/// Blocks of a line being written to its slot, which is pinned. Reads that need them wait.
struct Fill {
    line: u64,
    slot: u32,
    blocks: u64,
    done: u64,
    /// The line's write generation when the blocks were claimed.
    gen: u64,
}

/// Claims those of `blocks` that no other fill has.
fn begin_fill(idx: &mut Index, line: u64, slot: u32, blocks: u64) -> Option<Fill> {
    idx.pin(slot);
    let b = idx.busy_mut(line);
    let blocks = blocks & !b.filling;
    if blocks == 0 {
        idx.busy_done(line);
        idx.unpin(slot);
        return None;
    }
    b.fills += 1;
    b.filling |= blocks;
    Some(Fill { line, slot, blocks, done: 0, gen: b.gen })
}

/// Gives up the claim but not the pin. False if a write to the line raced the fill.
fn end_fill(idx: &mut Index, f: &Fill) -> bool {
    let b = idx.busy_mut(f.line);
    b.filling &= !f.blocks;
    b.fills -= 1;
    let current = b.writes == 0 && b.gen == f.gen;
    idx.busy_done(f.line);
    current
}

/// Registers a write on its lines and drops their cached blocks, so that no fill racing it counts.
fn begin_write(idx: &mut Index, start: u64, end: u64) {
    for line in lines(start, end) {
        let b = idx.busy_mut(line);
        b.writes += 1;
        b.gen += 1;
        idx.invalidate(line, block_mask(line, start, end));
    }
}

fn end_write(idx: &mut Index, start: u64, end: u64) {
    for line in lines(start, end) {
        let b = idx.busy_mut(line);
        b.writes -= 1;
        b.gen += 1;
        idx.busy_done(line);
    }
}

/// What one read does with one line. Fields but `line` are block masks.
struct LineRead {
    line: u64,
    slot: Option<u32>,
    /// Without the blocks the log has entirely.
    need: u64,
    /// Of `need`, valid on the SSD.
    hits: u64,
    /// Of `hits`, those the SSD failed to read.
    failed: u64,
    /// Whole fetch units to read from the NAS.
    fetch: u64,
    fill: Option<Fill>,
}

/// `len` bytes at `dev_off` on the cache device are the bytes at `at` of the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HitPiece {
    pub dev_off: u64,
    pub at: usize,
    pub len: usize,
}

#[derive(Debug)]
pub enum HitEnd {
    Read,
    /// The planned blocks are dropped from the cache, so that [`Engine::read`] gets them from the NAS.
    Failed(io::Error),
    Dropped,
}

/// A read whose every block is in the read cache, planned with [`Engine::plan_hits`]. Its lines stay pinned
/// until it is given to [`Engine::finish_hits`], which must happen exactly once.
#[must_use = "a planned read must be ended with Engine::finish_hits"]
#[derive(Debug)]
pub struct HitPlan {
    off: u64,
    bytes: u64,
    /// The pinned slots, and the blocks the read takes from each.
    slots: Vec<(u32, u64)>,
    pieces: u64,
    started: Instant,
}

impl Drop for HitPlan {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            debug_assert!(self.slots.is_empty(), "a planned cache read was never finished");
        }
    }
}

struct LogCfg {
    ring: Ring,
    cache_uuid: Uuid,
    boot: u64,
    /// Of a record's data; larger writes are split, so that a record always fits in the log.
    max_data: u64,
    /// End of the records found at open: those after it are this boot's.
    recovered_head: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Mark {
    lsn: u64,
    /// Sequence number of the record there.
    seq: u64,
}

/// Every position but the marks is an LSN.
#[derive(Default)]
struct LogState {
    head: Mark,
    /// The epoch new records join, and whether one has.
    epoch: u64,
    epoch_used: bool,
    /// Starts of the records being written to the SSD.
    in_flight: BTreeSet<u64>,
    /// Every record before it is written.
    complete: u64,
    /// Every record before it is written and covered by an SSD flush.
    durable: u64,
    flushing: bool,
    /// After a failed write or SSD flush: nothing from here on can become durable.
    broken: Option<u64>,
    /// Every record before it is durable on the NAS.
    verified: Mark,
    /// The NAS may hold data from the log up to here, some of it out of epoch order, until writeback has
    /// sent past it again.
    resend_until: u64,
    /// The space before it is free: `verified`, or the oldest record a read uses if that is earlier.
    tail: u64,
    /// Records that reads use, by start, with the number of reads.
    pins: BTreeMap<u64, u32>,
    /// Writers whose record is written but waits for an earlier one, by the end of their record.
    order_waiters: BTreeMap<u64, Arc<Waiter>>,
    /// `close` has begun: writes that wait for space give up.
    closing: bool,
    stop: bool,
}

impl LogState {
    fn advance_complete(&mut self) {
        let written = self.in_flight.first().copied().unwrap_or(self.head.lsn);
        self.complete = written.min(self.broken.unwrap_or(u64::MAX));
    }

    fn break_at(&mut self, lsn: u64) {
        self.broken = Some(self.broken.map_or(lsn, |b| b.min(lsn)));
    }

    /// Whether what is before `end` can never all become durable.
    fn lost(&self, end: u64) -> bool {
        self.broken.is_some_and(|b| b < end)
    }

    /// Takes the writers that wait no longer, with what each gets: their record is complete, or never
    /// will be. Give them to [`release`] once the engine lock is released.
    fn released(&mut self) -> Vec<(Arc<Waiter>, io::Result<u64>)> {
        let mut waiters = std::mem::take(&mut self.order_waiters);
        let mut out = Vec::new();
        waiters.retain(|&end, w| {
            let r = match end <= self.complete {
                true => Ok(end),
                false if self.lost(end) => Err(broken_error()),
                false => return true,
            };
            out.push((w.clone(), r));
            false
        });
        self.order_waiters = waiters;
        out
    }

    /// Moves the tail as far as pinned records allow. True if it moved.
    fn update_tail(&mut self) -> bool {
        let free = self.pins.keys().next().map_or(self.verified.lsn, |&p| p.min(self.verified.lsn));
        let moved = free > self.tail;
        self.tail = self.tail.max(free);
        moved
    }
}

struct State {
    index: Index,
    dirty: DirtyMap,
    log: LogState,
    wb: writeback::Writeback,
    /// Reads planned with [`Engine::plan_hits`] and not yet finished.
    hits: u64,
}

pub struct Engine {
    link: NasLink,
    ssd: Arc<dyn Storage>,
    /// Where the virtual disk starts on the NAS volume.
    nas_base: u64,
    nas_sector: u64,
    virtual_size: u64,
    ssd_data: u64,
    unit_blocks: u32,
    image: ImageHeader,
    sb: Mutex<Superblock>,
    state: Mutex<State>,
    filled: Condvar,
    hits_done: Condvar,
    /// Log space was freed, or `close` began.
    space: Condvar,
    /// Records completed, an SSD flush ended, or writeback should look for work.
    progress: Condvar,
    /// Writes that read-modify-write NAS sectors run alone.
    order: RwLock<()>,
    /// True once closed. Every request holds it shared.
    gate: RwLock<bool>,
    bufs: BufPool,
    count: Counters,
    /// `None` for a write-through cache.
    wlog: Option<LogCfg>,
    wb_threads: Mutex<Vec<JoinHandle<()>>>,
    /// Held by whoever decides what writeback does next: its driver thread, or a caller running it inline.
    wb_exec: Mutex<()>,
    /// Writeback's senders and verify thread wait here.
    wb_work: Condvar,
    wb_bufs: BufPool,
    nas_readers: AtomicU64,
    keep_reads: AtomicBool,
    opts: Options,
}

/// Where a writer waits for the records before its own: one per thread, as a thread appends one record at
/// a time.
#[derive(Default)]
struct Waiter {
    done: Mutex<Option<io::Result<u64>>>,
    cv: Condvar,
}

impl Waiter {
    fn wait(&self) -> io::Result<u64> {
        let mut done = lock_any(&self.done);
        loop {
            if let Some(r) = done.take() {
                return r;
            }
            done = self.cv.wait(done).unwrap_or_else(|e| e.into_inner());
        }
    }
}

thread_local! {
    static WAITER: Arc<Waiter> = Arc::default();
}

fn release(waiters: Vec<(Arc<Waiter>, io::Result<u64>)>) {
    for (w, r) in waiters {
        *lock_any(&w.done) = Some(r);
        w.cv.notify_one();
    }
}

fn note_record(dirty: &mut DirtyMap, h: &Header) {
    for (e, pos) in h.placed() {
        let src = if e.kind == Kind::Write { Src::Log { pos } } else { Src::Zero };
        dirty.insert(e.off, e.off + e.len, h.lsn, src);
    }
}

fn log_ring(sb: &Superblock) -> Ring {
    Ring { offset: sb.layout.log_offset, size: sb.layout.log_size }
}

/// Reads the intact records after the verified point (none without a log).
fn replay(ssd: &dyn Storage, sb: &Superblock) -> io::Result<(DirtyMap, log::ScanEnd)> {
    let mut dirty = DirtyMap::new();
    let tail = log::Tail { lsn: sb.log_tail, seq: sb.log_tail_seq, boot: sb.log_tail_boot };
    let scan = log::scan(ssd, log_ring(sb), sb.cache_uuid, tail, sb.boot + 1, |h| note_record(&mut dirty, h))?;
    Ok((dirty, scan))
}

/// Reads the volume's header, which must describe a disk that fits the volume, and its copy.
fn read_volume(nas: &Arc<dyn Storage>, opts: &Options) -> io::Result<(ImageHeader, usize)> {
    let Names { place, noun } = opts.names;
    let probe = nas.clone();
    let read = with_deadline(opts.nas_wait, move || format::read_image(&*probe)).ok_or_else(|| {
        fault_error(Fault::NasWaiting, format!("the {place} did not answer when its volume header was read"))
    })?;
    let ImageState::Formatted { header, copy } = read? else {
        return Err(invalid(format!("the {noun} is blank; format it first")));
    };
    let fits = header.data_offset.checked_add(header.virtual_size).is_some_and(|e| e <= nas.size());
    if header.logical_block as u64 != LOGICAL_BLOCK
        || header.data_offset % LINE != 0
        || header.data_offset < IMAGE_HEADER_OFFSETS[1] + HEADER_SIZE as u64
        || header.virtual_size == 0
        || header.virtual_size % LINE != 0
        || !fits
    {
        return Err(invalid(format!("the volume header does not fit this {} byte volume: {header:?}", nas.size())));
    }
    Ok((header, copy))
}

/// Why the volume looks older than this cache's record of it, if it does. Headers of sequence 0 predate
/// the marker and are checked by generation only.
fn older_than_cache(image: &ImageHeader, sb: &Superblock) -> Option<String> {
    if sb.image_uuid != image.image_uuid {
        return None;
    }
    if image.generation < sb.image_generation {
        return Some(format!(
            "its generation is {}, but this cache attached generation {}",
            image.generation, sb.image_generation
        ));
    }
    let ours = sb.layout.log_size > 0 && image.cache_uuid == sb.cache_uuid;
    (ours && image.sequence > 0 && image.marker < sb.log_tail).then(|| {
        format!(
            "its header says it holds the write log up to position {}, but this cache verified it up to {}",
            image.marker, sb.log_tail
        )
    })
}

/// The saved cache map, or why it must not be used.
fn usable_map(ssd: &dyn Storage, sb: &Superblock, image: &ImageHeader, warm: bool) -> Result<Vec<MapEntry>, String> {
    let why = if !warm {
        "warm start is turned off"
    } else if sb.image_uuid != image.image_uuid {
        "the cache held no data of this volume"
    } else if let Some(why) = older_than_cache(image, sb) {
        return Err(format!(
            "the volume is older than this cache's record of it ({why}); was it rolled back or restored?"
        ));
    } else if sb.state != STATE_CLEAN {
        "the cache was not closed cleanly"
    } else if sb.image_generation != image.generation {
        "the volume was attached elsewhere since the cache was closed"
    } else if sb.checkpoint_copy == NO_CHECKPOINT {
        "no cache map was saved"
    } else {
        return load_map(ssd, sb).map_err(|e| format!("cannot read the saved cache map: {e}"));
    };
    Err(why.into())
}

impl Engine {
    /// Attaches a formatted NAS volume and a cache device. The log's data that is not yet verified on
    /// the NAS is served from the log; [`Engine::start`] or [`Engine::writeback_step`] write it back.
    pub fn open(nas: Arc<dyn Storage>, ssd: Arc<dyn Storage>, opts: Options) -> io::Result<(Engine, OpenReport)> {
        Engine::open_device(Arc::new(FixedNas(nas)), ssd, opts)
    }

    /// Like [`Engine::open`], for a volume that can go away and come back through `device`.
    pub fn open_device(
        device: Arc<dyn NasDevice>,
        ssd: Arc<dyn Storage>,
        opts: Options,
    ) -> io::Result<(Engine, OpenReport)> {
        let nas = device.open()?;
        let nas_sector = nas.sector_size() as u64;
        if !nas_sector.is_power_of_two() || !(512..=4096).contains(&nas_sector) {
            return Err(invalid(format!("the {}'s sector size {nas_sector} is not supported", opts.names.noun)));
        }
        let unit = opts.fetch_unit as u64;
        if unit % BLOCK != 0 || unit == 0 || LINE % unit != 0 {
            return Err(invalid("the fetch unit must be a multiple of 4 KiB that divides 256 KiB"));
        }
        if !(1..=50).contains(&opts.small_percent) {
            return Err(invalid("the small queue share must be 1 to 50 percent"));
        }
        check_cache_sectors(&*ssd)?;
        let (image, image_copy) = read_volume(&nas, &opts)?;

        let mut sb = format::read_superblock(&*ssd)?;
        sb.layout.validate(ssd.size())?;
        let write_back = sb.layout.log_size > 0;
        let same_image = sb.image_uuid == image.image_uuid;
        let dirty_flag = image.flags & IMAGE_DIRTY != 0;
        if dirty_flag && !(write_back && same_image && image.cache_uuid == sb.cache_uuid) {
            return Err(invalid(format!(
                "cache {} still holds data for this volume that has not reached the NAS; attach that cache (if it \
                 is lost, cachedisk image-release --force unties the volume from it)",
                image.cache_uuid
            )));
        }
        if !sb.image_uuid.is_nil() && !same_image && !opts.allow_rebind {
            return Err(invalid(format!(
                "this cache holds data of volume {}, not {}; create the cache again to reuse it",
                sb.image_uuid, image.image_uuid
            )));
        }

        let (dirty, scan) = replay(&*ssd, &sb)?;
        if scan.records > 0 {
            if !same_image {
                return Err(invalid(format!(
                    "this cache's write log holds data of volume {} that has not reached it; attach that volume",
                    sb.image_uuid
                )));
            }
            if let Some(why) = older_than_cache(&image, &sb) {
                return Err(invalid(format!(
                    "the NAS volume is older than this cache's record of it ({why}): it was rolled back to a \
                     snapshot or restored. The {} records in the write log cannot be written back over it. Either \
                     keep the volume as it is and drop what the cache holds for it (cachedisk cache-discard), or roll \
                     the zvol forward to its newest snapshot and start again",
                    scan.records
                )));
            }
            if !dirty_flag {
                // Only a close with an empty log releases the volume, so something else did, and the
                // volume may hold newer data than the log.
                return Err(invalid(format!(
                    "this cache's write log holds {} records for the volume, but the volume was released since; \
                     they are not replayed over what it holds now (cachedisk cache-discard drops them)",
                    scan.records
                )));
            }
        }
        if sb.state == STATE_CLEAN && scan.head < sb.log_head {
            return Err(damaged(format!(
                "the write log is damaged: it was closed with records up to {} but they end at {} ({})",
                sb.log_head, scan.head, scan.reason
            )));
        }
        if dirty.extents().any(|e| e.end > image.virtual_size) {
            return Err(invalid("the write log holds data beyond the end of the volume"));
        }
        if scan.records > 0 {
            // After a process crash records may still sit in the SSD's volatile cache; they must be
            // durable before others are written after them.
            ssd.flush()?;
        }
        let verified = Mark { lsn: sb.log_tail, seq: sb.log_tail_seq };
        let log = LogState {
            head: Mark { lsn: scan.head, seq: scan.next_seq },
            epoch: sb.log_epoch.max(scan.last_epoch.map_or(0, |e| e + 1)),
            complete: scan.head,
            durable: scan.head,
            verified,
            resend_until: scan.head,
            tail: verified.lsn,
            ..LogState::default()
        };

        let new_index = || Index::new(sb.layout.slots as u32, opts.small_percent, opts.promote_min_freq);
        let mut index = new_index();
        let mut cold_reason = String::new();
        match usable_map(&*ssd, &sb, &image, opts.warm_start) {
            Err(why) => cold_reason = why,
            Ok(entries) => {
                if let Err(e) = index.import(&entries, image.virtual_size / LINE) {
                    index = new_index();
                    cold_reason = format!("the saved cache map is invalid: {e}");
                }
            }
        }

        // Claim the volume. The new generation tells other caches that their copy may be stale; the dirty
        // flag keeps them away while this one may hold data the NAS lacks.
        let previous = image.cache_uuid;
        let link_opts = LinkOptions {
            wait: opts.nas_wait,
            writeback_wait: opts.nas_writeback_wait,
            fail_fast: opts.nas_fail_fast,
            probe_interval: opts.nas_probe_interval,
            check_interval: opts.nas_check_interval,
            write_back,
            names: opts.names,
        };
        let link = NasLink::new(device, nas, image, image_copy, link_opts);
        let due = link.due_flush(Class::Foreground);
        let claim = |h: &mut ImageHeader| {
            h.generation += 1;
            h.cache_uuid = sb.cache_uuid;
            h.attached = unix_now();
            h.marker = 0;
            if write_back {
                h.marker = sb.log_tail;
                h.flags |= IMAGE_DIRTY;
            }
        };
        let image = link.write_header(claim, due)?;
        link.flush(due)?;
        link.header_durable(image.sequence);

        // From here until a clean close the saved map is not trusted.
        sb.sequence += 1;
        sb.state = STATE_OPEN;
        sb.image_uuid = image.image_uuid;
        sb.image_generation = image.generation;
        sb.boot += 1;
        sb.log_head = 0;
        set_map(&mut sb, NO_CHECKPOINT, 0, 0);
        format::write_superblock(&*ssd, &sb)?;
        ssd.flush()?;

        let ring = log_ring(&sb);
        let report = OpenReport {
            warm: cold_reason.is_empty(),
            cold_reason,
            lines: index.stats().used,
            image: image.clone(),
            cache_uuid: sb.cache_uuid,
            previous_cache: (!previous.is_nil() && previous != sb.cache_uuid).then_some(previous),
            write_back,
            log_size: ring.size,
            log_records: scan.records,
            log_dirty_bytes: dirty.bytes(),
        };
        let conn = if write_back { link.connection() } else { None };
        let wb = writeback::Writeback::new(verified, conn, link.up_epoch());
        let wlog = write_back.then(|| LogCfg {
            ring,
            cache_uuid: sb.cache_uuid,
            boot: sb.boot,
            max_data: MAX_RECORD_DATA.min(ring.size / 4 / LOG_ALIGN * LOG_ALIGN),
            recovered_head: scan.head,
        });
        let engine = Engine {
            link,
            ssd,
            nas_base: image.data_offset,
            nas_sector,
            virtual_size: image.virtual_size,
            ssd_data: sb.layout.data_offset,
            unit_blocks: (unit / BLOCK) as u32,
            image,
            sb: Mutex::new(sb),
            state: Mutex::new(State { index, dirty, log, wb, hits: 0 }),
            filled: Condvar::new(),
            hits_done: Condvar::new(),
            space: Condvar::new(),
            progress: Condvar::new(),
            order: RwLock::default(),
            gate: RwLock::default(),
            bufs: BufPool::new(64, 16 * MIB as usize),
            count: Counters::default(),
            wlog,
            wb_threads: Mutex::default(),
            wb_exec: Mutex::default(),
            wb_work: Condvar::new(),
            wb_bufs: BufPool::new(4, 64 * MIB as usize),
            nas_readers: AtomicU64::default(),
            keep_reads: AtomicBool::default(),
            opts,
        };
        Ok((engine, report))
    }

    pub fn virtual_size(&self) -> u64 {
        self.virtual_size
    }

    pub fn image(&self) -> &ImageHeader {
        &self.image
    }

    pub fn write_back(&self) -> bool {
        self.wlog.is_some()
    }

    pub fn link_status(&self) -> LinkStatus {
        self.link.status()
    }

    /// Starts the background threads: the one that watches the NAS link, and writeback's. They stop at
    /// [`Engine::close`].
    pub fn start(self: &Arc<Self>) -> io::Result<()> {
        self.link.start_monitor()?;
        self.start_writeback()
    }

    pub fn stats(&self) -> Stats {
        let st = self.lock();
        let mut stats = LogStats::default();
        if let Some(cfg) = &self.wlog {
            let (head, sent) = (st.log.head.lsn, st.wb.sent());
            stats = LogStats {
                size: cfg.ring.size,
                used: head - st.log.tail,
                unsent: head - sent,
                unverified: sent - st.log.verified.lsn,
                in_flight: st.wb.in_flight(),
                dirty_extents: st.dirty.len() as u64,
                dirty_bytes: st.dirty.bytes(),
                epoch: st.log.epoch,
                resending: st.log.resend_until.saturating_sub(sent),
                head,
                sent,
            };
        }
        let index = st.index.stats();
        drop(st);
        self.count.snapshot(index, stats)
    }

    #[cfg(test)]
    pub(crate) fn check_invariants(&self) {
        let st = self.lock();
        for x in st.dirty.extents() {
            for line in lines(x.start, x.end) {
                let valid = st.index.lookup(line).map_or(0, |s| st.index.slot(s).valid);
                let both = valid & block_mask(line, x.start, x.end);
                assert_eq!(both, 0, "line {line} caches blocks {both:#x} that have data in the log: {x:?}");
            }
        }
        let log = &st.log;
        assert!(log.tail <= log.verified.lsn && log.verified.lsn <= log.durable);
        assert!(log.durable <= log.complete && log.complete <= log.head.lsn);
        assert!(log.head.lsn - log.tail <= self.wlog.as_ref().map_or(0, |c| c.ring.size));
        if self.wlog.is_some() {
            st.wb.check(log);
        }
    }

    /// Checks that every valid cached block without newer data in the log holds what the NAS holds. `ssd`
    /// and `nas` are the devices' contents.
    #[cfg(test)]
    pub(crate) fn check_read_cache(&self, ssd: &dyn Storage, nas: &dyn Storage) {
        let st = self.lock();
        let (mut a, mut b) = ([0; BLOCK as usize], [0; BLOCK as usize]);
        for (s, line, valid) in st.index.cached() {
            for (start, end) in spans(line, valid & !dirty_blocks(&st.dirty, line)) {
                for off in (start..end).step_by(BLOCK as usize) {
                    ssd.read_at(self.slot_at(s, off), &mut a).unwrap();
                    nas.read_at(self.nas_base + off, &mut b).unwrap();
                    assert!(a == b, "line {line} at {off} (slot {s}) differs from the NAS");
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn debug_where(&self, off: u64) -> String {
        let st = self.lock();
        let dirty = st.dirty.overlapping(off, off + 512);
        let (line, block) = (off / LINE, off % LINE / BLOCK);
        let slot = st.index.lookup(line);
        let valid = slot.map(|s| st.index.slot(s).valid >> block & 1);
        format!(
            "dirty {dirty:?}, line {line} slot {slot:?} block {block} valid {valid:?}, log head {} durable {} \
             verified {} tail {}",
            st.log.head.lsn, st.log.durable, st.log.verified.lsn, st.log.tail
        )
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect(POISONED)
    }

    fn enter(&self) -> io::Result<RwLockReadGuard<'_, bool>> {
        let closed = self.gate.read().expect("gate lock poisoned");
        if *closed {
            return Err(closed_error());
        }
        Ok(closed)
    }

    fn check_io(&self, off: u64, len: u64) -> io::Result<()> {
        if off % LOGICAL_BLOCK != 0 || len % LOGICAL_BLOCK != 0 {
            return Err(invalid(format!("I/O at {off} of {len} bytes is not in whole 512-byte blocks")));
        }
        if off.checked_add(len).map_or(true, |e| e > self.virtual_size) {
            return Err(invalid(format!("I/O at {off} of {len} bytes is beyond the end of the disk")));
        }
        Ok(())
    }

    /// Warns, but after the first 20 warnings only every 1000th time.
    fn warn(&self, msg: fmt::Arguments<'_>) {
        let n = self.count.warnings.fetch_add(1, Relaxed);
        if n < 20 || n % 1000 == 0 {
            warn_now(&msg.to_string());
        }
    }

    /// Where the byte at `off` of the virtual disk is on the cache device if `slot` holds its line.
    fn slot_at(&self, slot: u32, off: u64) -> u64 {
        self.ssd_data + slot as u64 * LINE + off % LINE
    }

    /// A handle for reading the pieces of planned reads, or `None` when the cache device is not a file.
    pub fn cache_reader(&self) -> Option<io::Result<File>> {
        self.ssd.reader()
    }

    /// Plans a read that the read cache holds entirely, for a caller that reads the cache device itself:
    /// pins its lines and puts in `pieces` where its bytes are, adjacent ones merged. `None` when only
    /// [`Engine::read`] can serve it: it is not in whole 4 KiB blocks inside the disk, a block is missing,
    /// being filled or in the write log, or the engine is closed.
    ///
    /// The plan must go to [`Engine::finish_hits`], also when the caller gives up. A write that overlaps
    /// the read while it is in flight may or may not be seen.
    pub fn plan_hits(&self, off: u64, len: u64, pieces: &mut Vec<HitPiece>) -> Option<HitPlan> {
        pieces.clear();
        let end = off.checked_add(len)?;
        if len == 0 || off % BLOCK != 0 || len % BLOCK != 0 || end > self.virtual_size {
            return None;
        }
        let started = Instant::now();
        // close() waits for the plans counted in `hits` once it has the gate, so a plan is counted before
        // the gate is let go. Once close() has begun, try_read fails at once.
        let gate = self.gate.try_read().ok().filter(|closed| !**closed)?;
        let mut st = self.lock();
        let st = &mut *st;
        if st.dirty.overlaps(off, end) {
            return None;
        }
        let idx = &mut st.index;
        // All lines are checked before any is pinned.
        let mut slots = Vec::with_capacity(((end - 1) / LINE - off / LINE + 1) as usize);
        for line in lines(off, end) {
            let need = block_mask(line, off, end);
            let s = idx.lookup(line)?;
            if idx.slot(s).valid & need != need || idx.busy(line).is_some_and(|b| b.filling & need != 0) {
                return None;
            }
            slots.push((s, need));
        }
        let keep = self.keep_reads.load(Relaxed);
        let mut at = off;
        for &(s, need) in &slots {
            idx.pin(s);
            idx.touch(s, need);
            if keep {
                idx.keep(s);
            }
            let dev_off = self.slot_at(s, at);
            let len = need.count_ones() as usize * BLOCK as usize;
            match pieces.last_mut() {
                Some(p) if p.dev_off + p.len as u64 == dev_off => p.len += len,
                _ => pieces.push(HitPiece { dev_off, at: (at - off) as usize, len }),
            }
            at += len as u64;
        }
        st.hits += 1;
        drop(gate);
        Some(HitPlan { off, bytes: len, slots, pieces: pieces.len() as u64, started })
    }

    pub fn finish_hits(&self, mut plan: HitPlan, end: HitEnd) {
        let took = nanos(plan.started);
        let mut st = self.lock();
        for (s, need) in std::mem::take(&mut plan.slots) {
            if let HitEnd::Failed(_) = end {
                st.index.drop_blocks(s, need);
            }
            st.index.unpin(s);
        }
        st.hits -= 1;
        if st.hits == 0 {
            self.hits_done.notify_all();
        }
        drop(st);
        let c = &self.count;
        match end {
            HitEnd::Read => {
                add(&c.read_ops, 1);
                add(&c.direct_reads, 1);
                add(&c.read_bytes, plan.bytes);
                add(&c.read_ns, took);
                add(&c.hit_bytes, plan.bytes);
                add(&c.ssd_read_bytes, plan.bytes);
                // The pieces were read at the same time, so each took about as long as the whole.
                add(&c.ssd_reads, plan.pieces);
                add(&c.ssd_read_ns, took * plan.pieces);
            }
            HitEnd::Failed(e) => {
                add(&c.ssd_read_errors, 1);
                self.warn(format_args!(
                    "cache read of {} bytes at {} of the disk failed, reading the {} instead: {e}",
                    plan.bytes, plan.off, self.opts.names.place
                ));
            }
            HitEnd::Dropped => {}
        }
    }

    /// Waits for planned reads to be finished (`close`, with the gate closed).
    fn wait_for_hits(&self) {
        let deadline = Instant::now() + HITS_WAIT;
        let mut st = self.lock();
        while st.hits > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let n = st.hits;
                drop(st);
                self.warn(format_args!("{n} cache reads were still in flight at close; closing without them"));
                return;
            }
            st = wait_for(&self.hits_done, st, left);
        }
    }

    /// Reads the virtual disk. `off` and the length are multiples of 512, here and in [`Engine::write`]
    /// and [`Engine::unmap`].
    pub fn read(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let len = buf.len() as u64;
        self.check_io(off, len)?;
        let _gate = self.enter()?;
        if buf.is_empty() {
            return Ok(());
        }
        let t0 = Instant::now();
        add(&self.count.read_ops, 1);
        add(&self.count.read_bytes, len);
        let (mut plan, dirty) = self.plan_read(off, off + len);
        let due = self.link.due(Class::Foreground);
        let r = self
            .read_hits(off, buf, &mut plan, due)
            .and_then(|()| self.read_misses(off, buf, &mut plan, due))
            .and_then(|()| self.read_dirty(off, buf, &dirty));
        self.finish_read(&plan, &dirty);
        add(&self.count.read_ns, nanos(t0));
        r
    }

    /// Decides where each block of a read comes from: pins the log records and slots it uses, allocates
    /// slots for misses, and claims the blocks this read will fill. Blocks with data in the log are never
    /// filled: the NAS copy of them is stale.
    fn plan_read(&self, start: u64, end: u64) -> (Vec<LineRead>, Vec<Extent>) {
        let mut st = self.lock();
        while lines(start, end)
            .any(|line| st.index.busy(line).is_some_and(|b| b.filling & block_mask(line, start, end) != 0))
        {
            add(&self.count.waits, 1);
            st = wait(&self.filled, st);
        }
        let st = &mut *st;
        let dirty = st.dirty.overlapping(start, end);
        // The units fetched may reach beyond the read.
        let (unit_start, unit_end) = widen(start, end, self.fetch_unit());
        let near = st.dirty.overlapping(unit_start, unit_end);
        for x in dirty.iter().filter(|x| x.src != Src::Zero) {
            *st.log.pins.entry(x.lsn).or_default() += 1;
        }
        let idx = &mut st.index;
        let keep = self.keep_reads.load(Relaxed);
        let mut plan = Vec::with_capacity(((end - 1) / LINE - start / LINE + 1) as usize);
        for line in lines(start, end) {
            let need = block_mask(line, start, end) & !dirty_masks(line, &dirty).0;
            if need == 0 {
                continue;
            }
            let mut slot = idx.lookup(line);
            let valid = slot.map_or(0, |s| idx.slot(s).valid);
            let hits = need & valid;
            let fetch = expand(need & !valid, self.unit_blocks);
            if slot.is_none() {
                slot = idx.allocate_in(line, keep);
            }
            let mut fill = None;
            if let Some(s) = slot {
                idx.pin(s);
                if hits != 0 {
                    idx.touch(s, hits);
                }
                if keep {
                    idx.keep(s);
                }
                if fetch != 0 {
                    fill = begin_fill(idx, line, s, fetch & !valid & !dirty_masks(line, &near).1);
                }
            }
            plan.push(LineRead { line, slot, need, hits, failed: 0, fetch, fill });
        }
        (plan, dirty)
    }

    fn ssd_read(&self, bytes: u64, request: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let r = timed(&self.count.ssd_reads, &self.count.ssd_read_ns, request);
        match r {
            Ok(()) => add(&self.count.ssd_read_bytes, bytes),
            Err(_) => add(&self.count.ssd_read_errors, 1),
        }
        r
    }

    /// Copies the blocks found in the cache. Blocks the SSD fails to read come from the NAS instead.
    fn read_hits(&self, start: u64, buf: &mut [u8], plan: &mut [LineRead], due: Due) -> io::Result<()> {
        let end = start + buf.len() as u64;
        for l in plan {
            let Some(slot) = l.slot else { continue };
            for (s, e) in spans(l.line, l.hits) {
                // The part requested.
                let (rs, re) = (s.max(start), e.min(end));
                let dst = &mut buf[within(rs, re, start)];
                let at = self.slot_at(slot, s);
                let r = if (rs, re) == (s, e) {
                    self.ssd_read(e - s, || self.ssd.read_at(at, dst))
                } else {
                    let mut t = self.bufs.get((e - s) as usize);
                    let r = self.ssd_read(e - s, || self.ssd.read_at(at, &mut t));
                    r.map(|()| dst.copy_from_slice(&t[within(rs, re, s)]))
                };
                let Err(err) = r else {
                    add(&self.count.hit_bytes, re - rs);
                    continue;
                };
                self.warn(format_args!(
                    "cache read of {} bytes at {at} failed, reading the {} instead: {err}",
                    e - s,
                    self.opts.names.place
                ));
                l.failed |= block_mask(l.line, s, e);
                let (a0, a1) = widen(rs, re, self.nas_sector);
                let mut t = self.bufs.get((a1 - a0) as usize);
                self.nas_read(a0, &mut t, due)?;
                dst.copy_from_slice(&t[within(rs, re, a0)]);
                add(&self.count.miss_bytes, re - rs);
            }
        }
        Ok(())
    }

    /// Fetches the missing units, copies what the request needs and writes the claimed blocks to the SSD.
    fn read_misses(&self, start: u64, buf: &mut [u8], plan: &mut [LineRead], due: Due) -> io::Result<()> {
        let end = start + buf.len() as u64;
        let units = merge_ranges(plan.iter().flat_map(|l| spans(l.line, l.fetch)));
        self.fetch(units, due, |at, data| {
            let data_end = at + data.len() as u64;
            for l in plan.iter_mut() {
                for (s, e) in spans(l.line, l.need & !l.hits & block_mask(l.line, at, data_end)) {
                    let (rs, re) = (s.max(start), e.min(end));
                    buf[within(rs, re, start)].copy_from_slice(&data[within(rs, re, at)]);
                    add(&self.count.miss_bytes, re - rs);
                }
                if let Some(f) = &mut l.fill {
                    add(&self.count.fill_bytes, self.write_fill(f, at, data));
                }
            }
        })
    }

    /// Reads ranges of whole fetch units from the NAS; `f` gets the offset and data of each.
    fn fetch(&self, units: Vec<(u64, u64)>, due: Due, mut f: impl FnMut(u64, &[u8])) -> io::Result<()> {
        for (s, e) in units {
            let mut t = self.bufs.get((e - s) as usize);
            self.nas_read(s, &mut t, due)?;
            add(&self.count.nas_read_bytes, e - s);
            f(s, &t);
        }
        Ok(())
    }

    /// Reads whole NAS sectors at an offset of the virtual disk, counting the request and its time.
    fn nas_read(&self, off: u64, buf: &mut [u8], due: Due) -> io::Result<()> {
        let foreground = (due.class == Class::Foreground) as u64;
        add(&self.nas_readers, foreground);
        let read = || self.link.read(self.nas_base + off, buf, due);
        let r = timed(&self.count.nas_reads, &self.count.nas_read_ns, read);
        self.nas_readers.fetch_sub(foreground, Relaxed);
        r
    }

    /// Writes the part of a fill that `data` holds, the disk's bytes from `at` on, to its slot. Returns
    /// the bytes written.
    fn write_fill(&self, f: &mut Fill, at: u64, data: &[u8]) -> u64 {
        let mut written = 0;
        for (s, e) in spans(f.line, f.blocks & block_mask(f.line, at, at + data.len() as u64)) {
            let dev = self.slot_at(f.slot, s);
            match self.ssd.write_at(dev, &data[within(s, e, at)]) {
                Ok(()) => {
                    f.done |= block_mask(f.line, s, e);
                    written += e - s;
                }
                Err(err) => {
                    add(&self.count.ssd_write_errors, 1);
                    self.warn(format_args!("cache write of {} bytes at {dev} failed: {err}", e - s));
                }
            }
        }
        written
    }

    fn publish(&self, idx: &mut Index, f: &Fill, referenced: u64) -> u64 {
        let mut valid = 0;
        if end_fill(idx, f) {
            valid = f.done;
            idx.add_valid(f.slot, valid, referenced);
        } else if f.done != 0 {
            add(&self.count.fills_dropped, 1);
        }
        idx.unpin(f.slot);
        valid
    }

    fn read_dirty(&self, start: u64, buf: &mut [u8], dirty: &[Extent]) -> io::Result<()> {
        for x in dirty {
            let dst = &mut buf[within(x.start, x.end, start)];
            let Src::Log { pos } = x.src else {
                dst.fill(0);
                continue;
            };
            let cfg = self.wlog.as_ref().expect("dirty data without a write log");
            let end = pos + dst.len() as u64;
            let (a0, a1) = widen(pos, end, LOG_ALIGN);
            let mut t = self.bufs.get((a1 - a0) as usize);
            self.ssd_read(a1 - a0, || cfg.ring.read(&*self.ssd, a0, &mut t))
                .map_err(|e| cache_error("reading the write log failed", e))?;
            add(&self.count.hit_bytes, dst.len() as u64);
            dst.copy_from_slice(&t[within(pos, end, a0)]);
        }
        Ok(())
    }

    fn finish_read(&self, plan: &[LineRead], dirty: &[Extent]) {
        let mut st = self.lock();
        let State { index, log, .. } = &mut *st;
        for l in plan {
            let Some(s) = l.slot else { continue };
            if let Some(f) = &l.fill {
                self.publish(index, f, l.need);
                self.filled.notify_all();
            }
            index.drop_blocks(s, l.failed);
            index.unpin(s);
        }
        for x in dirty.iter().filter(|x| x.src != Src::Zero) {
            let n = log.pins.get_mut(&x.lsn).expect("pinned record");
            *n -= 1;
            if *n == 0 {
                log.pins.remove(&x.lsn);
            }
        }
        if !dirty.is_empty() && log.update_tail() {
            self.space.notify_all();
        }
    }

    /// Writes to the NAS at any 512-byte alignment, reading and merging the partial sectors at the ends.
    fn nas_write(&self, off: u64, data: &[u8], due: Due) -> io::Result<()> {
        let s = self.nas_sector;
        let end = off + data.len() as u64;
        let (a0, a1) = widen(off, end, s);
        if (a0, a1) == (off, end) {
            return self.link.write(self.nas_base + off, data, due);
        }
        let mut t = self.bufs.get((a1 - a0) as usize);
        let last = a1 - s;
        if a0 != off {
            self.link.read(self.nas_base + a0, &mut t[..s as usize], due)?;
        }
        if a1 != end && (last != a0 || a0 == off) {
            self.link.read(self.nas_base + last, &mut t[within(last, a1, a0)], due)?;
        }
        t[within(off, end, a0)].copy_from_slice(data);
        self.link.write(self.nas_base + a0, &t, due)
    }

    /// Writes to the virtual disk: to the NAS, or into the log, where the write completes when the SSD
    /// has it. With `fua` the data is durable on return.
    pub fn write(&self, off: u64, data: &[u8], fua: bool) -> io::Result<()> {
        self.check_io(off, data.len() as u64)?;
        let _gate = self.enter()?;
        let t0 = Instant::now();
        if !data.is_empty() {
            add(&self.count.write_ops, 1);
            add(&self.count.write_bytes, data.len() as u64);
        }
        let r = match &self.wlog {
            Some(cfg) => self.log_write(cfg, off, data, fua),
            None => self.write_through(off, data, fua),
        };
        add(&self.count.write_ns, nanos(t0));
        r
    }

    fn during_write<R>(&self, off: u64, end: u64, write: impl FnOnce() -> R) -> R {
        begin_write(&mut self.lock().index, off, end);
        let r = write();
        end_write(&mut self.lock().index, off, end);
        r
    }

    fn write_through(&self, off: u64, data: &[u8], fua: bool) -> io::Result<()> {
        let due = if fua { self.link.due_flush(Class::Foreground) } else { self.link.due(Class::Foreground) };
        if !data.is_empty() {
            let end = off + data.len() as u64;
            let (_shared, _alone);
            if off % self.nas_sector == 0 && end % self.nas_sector == 0 {
                _shared = self.order.read().expect("order lock poisoned");
            } else {
                add(&self.count.rmw_ops, 1);
                _alone = self.order.write().expect("order lock poisoned");
            }
            self.during_write(off, end, || self.nas_write(off, data, due))?;
        }
        if fua {
            self.link.flush(due)?;
        }
        Ok(())
    }

    fn log_write(&self, cfg: &LogCfg, off: u64, data: &[u8], fua: bool) -> io::Result<()> {
        let mut done = 0;
        let mut rec_end = None;
        for chunk in data.chunks(cfg.max_data as usize) {
            let at = off + done as u64;
            done += chunk.len();
            rec_end = Some(self.append(cfg, at, chunk.len() as u64, Some(chunk), fua && done == data.len())?);
        }
        if !fua {
            return Ok(());
        }
        add(&self.count.log_fua, 1);
        match rec_end {
            Some(end) => self.make_durable(end),
            None => self.log_flush(),
        }
    }

    /// Waits until the log has room for `len` bytes, but no longer than a request may take.
    fn log_space(&self, cfg: &LogCfg, len: u64) -> io::Result<MutexGuard<'_, State>> {
        let mut st = self.lock();
        let mut deadline = None;
        loop {
            if st.log.closing {
                return Err(closed_error());
            }
            if st.log.broken.is_some() {
                return Err(broken_error());
            }
            if st.log.head.lsn + len - st.log.tail <= cfg.ring.size {
                return Ok(st);
            }
            let now = Instant::now();
            let deadline = *deadline.get_or_insert_with(|| {
                add(&self.count.log_waits, 1);
                now + self.opts.nas_wait
            });
            self.progress.notify_all();
            if self.opts.nas_wait.is_zero() {
                st = wait(&self.space, st);
                continue;
            }
            let link = self.link.status();
            let gone = match link.state {
                LinkState::Fenced => true,
                LinkState::Down => link.duration >= self.opts.nas_fail_fast,
                LinkState::Up => false,
            };
            if gone || now >= deadline {
                let why = match link.state {
                    LinkState::Up => "writeback has not freed space in time".into(),
                    _ => format!("the {} is not reachable ({})", self.opts.names.place, link.reason),
                };
                let fault = if gone { Fault::NasDown } else { Fault::NasWaiting };
                return Err(fault_error(fault, format!("the write log is full: {why}")));
            }
            st = wait_for(&self.space, st, deadline - now);
        }
    }

    /// Appends one record, a write of `data` or without it a TRIM. Returns the record's end once the SSD
    /// has it. With `close_epoch`, records reserved after this one join the next epoch.
    fn append(&self, cfg: &LogCfg, off: u64, len: u64, data: Option<&[u8]>, close_epoch: bool) -> io::Result<u64> {
        let bytes = data.unwrap_or_default();
        let data_len = log::data_len_for(bytes.len() as u64);
        let rec_len = RECORD_HEADER + data_len;
        let mut buf = self.bufs.get(rec_len as usize);
        let body = &mut buf[RECORD_HEADER as usize..];
        body[..bytes.len()].copy_from_slice(bytes);
        body[bytes.len()..].fill(0);
        let data_crc = crc32c::crc32c(body);
        let end = off + len;
        let kind = if data.is_some() { Kind::Write } else { Kind::Trim };

        let mut st = self.log_space(cfg, rec_len)?;
        let Mark { lsn, seq } = st.log.head;
        let epoch = st.log.epoch;
        let rec_end = lsn + rec_len;
        st.log.head = Mark { lsn: rec_end, seq: seq + 1 };
        st.log.epoch += close_epoch as u64;
        st.log.epoch_used = !close_epoch;
        st.log.in_flight.insert(lsn);
        begin_write(&mut st.index, off, end);
        drop(st);

        let entries = vec![Entry { off, len, kind }];
        let h = Header { cache_uuid: cfg.cache_uuid, seq, lsn, epoch, boot: cfg.boot, data_len, data_crc, entries };
        h.encode(&mut buf);
        let written = cfg.ring.write(&*self.ssd, lsn, &buf);
        drop(buf);

        // Writes complete in log order: recovery replays only the unbroken start of the log, and if this
        // process dies while Windows runs on, Windows counts on every write it was told had completed,
        // flushed or not. A writer that must wait for earlier records is woken alone, by the writer that
        // completes them.
        let me = WAITER.with(Arc::clone);
        let mut st = self.lock();
        let State { index, dirty, log, .. } = &mut *st;
        log.in_flight.remove(&lsn);
        match &written {
            Ok(()) => note_record(dirty, &h),
            Err(_) => log.break_at(lsn),
        }
        log.advance_complete();
        end_write(index, off, end);
        let lost = log.lost(rec_end);
        let waits = !lost && log.complete < rec_end;
        if waits {
            log.order_waiters.insert(rec_end, me.clone());
        }
        let released = log.released();
        drop(st);
        self.progress.notify_all();
        release(released);
        if let Err(e) = written {
            add(&self.count.ssd_write_errors, 1);
            self.warn(format_args!("write log record at {lsn} failed; the log takes no more writes: {e}"));
            return Err(cache_error("writing the write log failed", e));
        }
        add(&self.count.log_records, 1);
        add(&self.count.log_bytes, bytes.len() as u64);
        if lost {
            return Err(broken_error());
        }
        if waits {
            add(&self.count.log_order_waits, 1);
            return me.wait();
        }
        Ok(rec_end)
    }

    fn log_flush(&self) -> io::Result<()> {
        let mut st = self.lock();
        st.log.epoch += st.log.epoch_used as u64;
        st.log.epoch_used = false;
        let head = st.log.head.lsn;
        drop(st);
        self.make_durable(head)
    }

    /// Waits until every record before `target` is written, then makes them durable with an SSD flush,
    /// shared with concurrent callers.
    fn make_durable(&self, target: u64) -> io::Result<()> {
        let mut st = self.lock();
        loop {
            if st.log.durable >= target {
                return Ok(());
            }
            if st.log.lost(target) {
                return Err(broken_error());
            }
            if st.log.complete < target || st.log.flushing {
                st = wait(&self.progress, st);
                continue;
            }
            st.log.flushing = true;
            let covered = st.log.complete;
            drop(st);
            let t0 = Instant::now();
            let r = self.ssd.flush();
            let took = t0.elapsed();
            add(&self.count.log_flushes, 1);
            add(&self.count.log_flush_ns, took.as_nanos() as u64);
            if took >= SLOW_CACHE_FLUSH {
                self.warn(format_args!(
                    "flushing the cache device took {:.1} s; writes that wait for a flush waited as long",
                    took.as_secs_f64()
                ));
            }
            st = self.lock();
            st.log.flushing = false;
            if let Err(e) = r {
                let durable = st.log.durable;
                st.log.break_at(durable);
                let released = st.log.released();
                drop(st);
                self.progress.notify_all();
                release(released);
                self.warn(format_args!("cache flush failed; the log takes no more writes: {e}"));
                return Err(cache_error("flushing the cache device failed", e));
            }
            st.log.durable = st.log.durable.max(covered);
            self.progress.notify_all();
        }
    }

    /// Makes every completed write durable, on the NAS or in the log.
    pub fn flush(&self) -> io::Result<()> {
        let _gate = self.enter()?;
        add(&self.count.flush_ops, 1);
        if self.wlog.is_some() {
            return self.log_flush();
        }
        self.link.flush(self.link.due_flush(Class::Foreground))
    }

    /// Deallocates a range (TRIM), which then reads as zeros or as its old contents. Only the whole NAS
    /// sectors inside it are trimmed.
    pub fn unmap(&self, off: u64, len: u64) -> io::Result<()> {
        self.check_io(off, len)?;
        let _gate = self.enter()?;
        if len == 0 {
            return Ok(());
        }
        add(&self.count.unmap_ops, 1);
        let end = off + len;
        if let Some(cfg) = &self.wlog {
            let mut at = off;
            while at < end {
                let n = (end - at).min(log::MAX_TRIM / MIB * MIB);
                self.append(cfg, at, n, None, false)?;
                at += n;
            }
            return Ok(());
        }
        let _order = self.order.read().expect("order lock poisoned");
        let (s, e) = narrow(off, end, self.nas_sector);
        let trim = || match s < e {
            true => self.link.trim(self.nas_base + s, e - s, self.link.due(Class::Advisory)),
            false => Ok(()),
        };
        if let Err(err) = self.during_write(off, end, trim) {
            add(&self.count.trim_errors, 1);
            if self.link.state() == LinkState::Up {
                let place = self.opts.names.place;
                self.warn(format_args!("{place} trim of {} bytes at {s} failed: {err}", e - s));
            }
        }
        Ok(())
    }

    /// Waits for requests in flight and saves the cache map so that the next start is warm. Later requests
    /// fail. Write-through: flushes the NAS. Write-back: makes the log durable and verifies what was sent;
    /// the next open continues with the rest of the log.
    ///
    /// A volume left with nothing in the log gets a new generation, and the map is only used again with
    /// that one: a rollback to a snapshot taken while the cache was attached then means a cold start.
    pub fn close(&self) -> io::Result<()> {
        self.lock().log.closing = true;
        self.space.notify_all();
        let mut closed = self.gate.write().expect("gate lock poisoned");
        if std::mem::replace(&mut *closed, true) {
            return Ok(());
        }
        self.wait_for_hits();
        self.stop_writeback();
        self.link.stop_monitor();
        let place = self.opts.names.place;
        let new_generation = |flags_off: u32| -> io::Result<u64> {
            let due = self.link.due_flush(Class::Writeback);
            let change = |h: &mut ImageHeader| {
                h.flags &= !flags_off;
                h.generation += 1;
            };
            let h = self.link.write_header(change, due)?;
            self.link.flush(due)?;
            self.link.header_durable(h.sequence);
            Ok(h.generation)
        };
        let mut generation = None;
        let result;
        if self.wlog.is_some() {
            let complete = self.lock().log.complete;
            result = self.make_durable(complete);
            if let Err(e) = self.final_verify() {
                self.warn(format_args!(
                    "could not flush the {place} at close (writeback continues at the next start): {e}"
                ));
            }
            let st = self.lock();
            let empty = st.log.verified.lsn == st.log.head.lsn;
            drop(st);
            if empty && result.is_ok() {
                generation = new_generation(IMAGE_DIRTY).ok();
            }
        } else {
            result = self.link.flush(self.link.due_flush(Class::Foreground));
            if result.is_ok() {
                match new_generation(0) {
                    Ok(g) => generation = Some(g),
                    Err(e) => {
                        self.warn(format_args!("could not give the volume a new generation at close: {e}"));
                    }
                }
            }
        }
        let st = self.lock();
        debug_assert!(st.index.idle());
        let (entries, epoch, durable) = (st.index.export(), st.log.epoch, st.log.durable);
        drop(st);
        let mut sb = self.sb.lock().expect("superblock lock poisoned");
        // The cached data must be durable before the map that describes it, and the map before the
        // superblock that points to it.
        self.ssd.flush()?;
        sb.sequence += 1;
        // Write-through: without a new generation the volume may later be rolled back to a state the map
        // does not describe.
        if self.wlog.is_some() || generation.is_some() {
            save_map(&*self.ssd, &mut sb, &entries)?;
            self.ssd.flush()?;
        } else {
            set_map(&mut sb, NO_CHECKPOINT, 0, 0);
        }
        sb.state = STATE_CLEAN;
        sb.closed = unix_now();
        sb.image_generation = generation.unwrap_or(sb.image_generation);
        if self.wlog.is_some() {
            // Every record before it must be found again at the next open.
            sb.log_epoch = epoch;
            sb.log_head = durable;
        }
        format::write_superblock(&*self.ssd, &sb)?;
        self.ssd.flush()?;
        result
    }
}

fn damaged(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn check_cache_sectors(ssd: &dyn Storage) -> io::Result<()> {
    if ssd.sector_size() > 4096 {
        return Err(invalid("the cache device's sectors are larger than 4 KiB"));
    }
    Ok(())
}

fn set_map(sb: &mut Superblock, copy: u32, entries: u64, crc: u32) {
    sb.checkpoint_copy = copy;
    sb.checkpoint_entries = entries;
    sb.checkpoint_crc = crc;
}

/// Writes a cache map into the area that goes with the superblock's sequence number, and notes it there.
fn save_map(ssd: &dyn Storage, sb: &mut Superblock, entries: &[MapEntry]) -> io::Result<()> {
    let copy = (sb.sequence % 2) as u32;
    let area = sb.layout.checkpoint_offsets[copy as usize];
    if (HEADER_SIZE + entries.len() * ENTRY_SIZE) as u64 > sb.layout.checkpoint_size {
        return Err(io::Error::other("the cache map does not fit its area"));
    }
    let mut crc = 0;
    let mut buf = AlignedBuf::with_capacity(MAP_CHUNK);
    let mut at = area + HEADER_SIZE as u64;
    for chunk in entries.chunks(MAP_CHUNK / ENTRY_SIZE) {
        let len = chunk.len() * ENTRY_SIZE;
        buf.set_len(len.next_multiple_of(HEADER_SIZE));
        for (e, b) in chunk.iter().zip(buf.chunks_exact_mut(ENTRY_SIZE)) {
            e.encode(b);
        }
        buf[len..].fill(0);
        crc = crc32c::update(crc, &buf[..len]);
        ssd.write_at(at, &buf)?;
        at += buf.len() as u64;
    }
    ssd.write_at(area, &format::checkpoint_header(sb.sequence, entries.len() as u64, crc))?;
    set_map(sb, copy, entries.len() as u64, crc);
    Ok(())
}

/// Reads the cache map the superblock points to and checks it.
fn load_map(ssd: &dyn Storage, sb: &Superblock) -> io::Result<Vec<MapEntry>> {
    let Some(&area) = sb.layout.checkpoint_offsets.get(sb.checkpoint_copy as usize) else {
        return Err(damaged("no such checkpoint area"));
    };
    let mut header = AlignedBuf::zeroed(HEADER_SIZE);
    ssd.read_at(area, &mut header)?;
    let (sequence, n, crc) = format::parse_checkpoint_header(&header)?;
    if (sequence, n, crc) != (sb.sequence, sb.checkpoint_entries, sb.checkpoint_crc) {
        return Err(damaged("the saved cache map does not match the superblock"));
    }
    let total = n.checked_mul(ENTRY_SIZE as u64).ok_or_else(|| damaged("entry count overflows"))?;
    if total > sb.layout.checkpoint_size - HEADER_SIZE as u64 {
        return Err(damaged("the saved cache map is larger than its area"));
    }
    let mut entries = Vec::with_capacity(n as usize);
    let mut found = 0;
    let mut buf = AlignedBuf::with_capacity(MAP_CHUNK);
    for done in (0..total).step_by(MAP_CHUNK) {
        let len = (total - done).min(MAP_CHUNK as u64) as usize;
        buf.set_len(len.next_multiple_of(HEADER_SIZE));
        ssd.read_at(area + HEADER_SIZE as u64 + done, &mut buf)?;
        found = crc32c::update(found, &buf[..len]);
        entries.extend(buf[..len].chunks_exact(ENTRY_SIZE).map(MapEntry::decode));
    }
    if found != crc {
        return Err(damaged("the saved cache map's checksum does not match"));
    }
    Ok(entries)
}

#[derive(Clone, Debug)]
pub struct ImageParams {
    pub image_uuid: Uuid,
    /// Of the virtual disk, a multiple of 1 MiB; by default as large as the volume allows.
    pub virtual_size: Option<u64>,
    pub label: String,
    pub discard: bool,
}

/// Writes a new volume header and clears the places where partition tables live. Every byte the volume
/// held is lost.
pub fn format_image(nas: &dyn Storage, p: &ImageParams) -> io::Result<ImageHeader> {
    let max = nas.size().saturating_sub(IMAGE_DATA_OFFSET) / MIB * MIB;
    let size = p.virtual_size.unwrap_or(max);
    if size % MIB != 0 || size == 0 || size > max {
        return Err(invalid(format!(
            "the virtual disk must be a multiple of 1 MiB, at most {max} bytes for this volume"
        )));
    }
    if nas.sector_size() > 4096 {
        return Err(invalid("the volume's sectors are larger than 4 KiB"));
    }
    if p.discard {
        nas.trim(IMAGE_DATA_OFFSET, size)?;
    }
    let zeros = AlignedBuf::zeroed(MIB as usize);
    for off in [0, IMAGE_DATA_OFFSET, IMAGE_DATA_OFFSET + size - MIB] {
        nas.write_at(off, &zeros)?;
    }
    let h = ImageHeader {
        version: FORMAT_VERSION,
        generation: 1,
        image_uuid: p.image_uuid,
        virtual_size: size,
        data_offset: IMAGE_DATA_OFFSET,
        logical_block: LOGICAL_BLOCK as u32,
        physical_block: 4096,
        created: unix_now(),
        label: p.label.clone(),
        ..Default::default()
    };
    write_copies(nas, IMAGE_HEADER_OFFSETS, &h.encode())?;
    Ok(h)
}

fn write_copies(dev: &dyn Storage, offsets: [u64; 2], block: &[u8]) -> io::Result<()> {
    for off in offsets {
        dev.write_at(off, block)?;
    }
    dev.flush()
}

/// What a write log holds that is not yet verified on the NAS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PendingLog {
    pub records: u64,
    /// Bytes of the virtual disk whose newest data is in them.
    pub dirty_bytes: u64,
}

/// Reads a cache device's superblock and what its write log holds, changing nothing.
pub fn pending_log(ssd: &dyn Storage) -> io::Result<(Superblock, PendingLog)> {
    let sb = format::read_superblock(ssd)?;
    sb.layout.validate(ssd.size())?;
    let (dirty, scan) = replay(ssd, &sb)?;
    Ok((sb, PendingLog { records: scan.records, dirty_bytes: dirty.bytes() }))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiscardReport {
    pub pending: PendingLog,
    /// The volume was marked as having data in this cache and was released.
    pub released: bool,
}

/// Drops everything a cache holds, also data not yet on the NAS, after it released a volume marked as
/// having data in it. With the identity `new_uuid` nothing left in its log can pass for a new record.
pub fn discard_cache(nas: &dyn Storage, ssd: &dyn Storage, new_uuid: Uuid) -> io::Result<DiscardReport> {
    let (sb, pending) = pending_log(ssd)?;
    let released = release_image(nas, Some(&sb))?.is_some();
    create_cache_with_log(ssd, new_uuid, sb.layout.log_size)?;
    ssd.flush()?;
    Ok(DiscardReport { pending, released })
}

/// Clears a volume's mark that a cache's write log has data for it, so that any cache may attach it, and
/// starts a new generation, so that caches that knew it start cold. With `cache`, only if the mark is for
/// that cache. Returns the header as it was, if there was a mark to clear.
pub fn release_image(nas: &dyn Storage, cache: Option<&Superblock>) -> io::Result<Option<ImageHeader>> {
    let ImageState::Formatted { header, copy } = format::read_image(nas)? else { return Ok(None) };
    let ours = cache.map_or(true, |sb| (header.cache_uuid, header.image_uuid) == (sb.cache_uuid, sb.image_uuid));
    if !ours || header.flags & IMAGE_DIRTY == 0 {
        return Ok(None);
    }
    format::write_next_image(nas, &header, copy, |h| {
        h.flags &= !IMAGE_DIRTY;
        h.generation += 1;
    })?;
    nas.flush()?;
    Ok(Some(header))
}

/// Initializes a write-through cache device; whatever it held is forgotten.
pub fn create_cache(ssd: &dyn Storage, cache_uuid: Uuid) -> io::Result<Superblock> {
    create_cache_with_log(ssd, cache_uuid, 0)
}

/// Initializes a cache device with a write log of `log_size` bytes (0 for write-through; otherwise a multiple
/// of 1 MiB of at least 64 MiB). Any cached data on it is forgotten.
pub fn create_cache_with_log(ssd: &dyn Storage, cache_uuid: Uuid, log_size: u64) -> io::Result<Superblock> {
    let layout = format::Layout::compute_with_log(ssd.size(), log_size).ok_or_else(|| {
        invalid(format!("a cache device of {} bytes is too small for a write log of {log_size} bytes", ssd.size()))
    })?;
    check_cache_sectors(ssd)?;
    let sb = Superblock {
        version: FORMAT_VERSION,
        state: STATE_CLEAN,
        sequence: 1,
        cache_uuid,
        layout,
        checkpoint_copy: NO_CHECKPOINT,
        created: unix_now(),
        log_tail_seq: 1,
        log_epoch: 1,
        ..Default::default()
    };
    ssd.write_at(0, &AlignedBuf::zeroed(MIB as usize))?;
    if log_size > 0 {
        // A fresh log must not start on a valid-looking record.
        ssd.write_at(layout.log_offset, &AlignedBuf::zeroed(RECORD_HEADER as usize))?;
    }
    write_copies(ssd, format::SUPERBLOCK_OFFSETS, &sb.encode())?;
    Ok(sb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bit_helpers() {
        assert_eq!(bits(0, 64), u64::MAX);
        assert_eq!(bits(0, 1), 1);
        assert_eq!(bits(63, 64), 1 << 63);
        assert_eq!(bits(3, 3), 0);
        assert_eq!(block_mask(0, 0, LINE), u64::MAX);
        assert_eq!(block_mask(1, 0, LINE), 0);
        assert_eq!(block_mask(0, 512, 1024), 1);
        assert_eq!(block_mask(0, 4096 - 512, 4096 + 512), 0b11);
        assert_eq!(block_mask(2, 2 * LINE + 8192, 3 * LINE + 4096), bits(2, 64));
        assert_eq!(expand(1 << 17, 16), bits(16, 32));
        assert_eq!(expand((1 << 3) | (1 << 63), 16), bits(0, 16) | bits(48, 64));
        assert_eq!(expand(0, 16), 0);
        assert_eq!(expand(1 << 5, 64), u64::MAX);
        let r: Vec<_> = runs(0b1110_0110 | (1 << 63)).collect();
        assert_eq!(r, vec![(1, 3), (5, 8), (63, 64)]);
        assert_eq!(runs(u64::MAX).collect::<Vec<_>>(), vec![(0, 64)]);
        assert_eq!(runs(0).count(), 0);
    }
}
