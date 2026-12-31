//! Writeback: copies the write log to the NAS epoch by epoch, and verifies
//! (flushes the NAS and moves the log tail) to free log space.
//!
//! Only durable records are sent, and a batch never spans two epochs.
//! Batches end on a fixed grid of log positions, and no NAS sector is sent
//! twice after the verified point until a verify has covered the first send
//! (the overlap rule), so that sending again from the verified point after a
//! crash never puts an older value over a newer one. See
//! `docs/write-back.md`.
//!
//! # Pipelining
//!
//! A driver thread reads the next batch from the log and plans its NAS
//! writes while earlier batches are in flight, queues the writes, makes
//! logged data durable, and starts verifies. Sender threads run the queued
//! writes. Batches of one epoch may be in flight together: the overlap rule
//! keeps their sectors apart. The first batch of a new epoch is queued only
//! once every earlier write was acknowledged, so the NAS still sees the
//! epochs in order. A batch counts as sent once all its writes and all
//! earlier batches are acknowledged.
//!
//! A verify thread runs one verify at a time while sending goes on. A
//! verify covers what was sent when it began. A batch that touches sectors
//! sent since the verified point waits: for the running verify if that one
//! covers them, otherwise for one that does.
//!
//! Senders also copy what they write into the read cache, as pending
//! blocks that the first verify covering their batch makes valid (see
//! [`Engine::settle_copies`]).
//!
//! The same state machine runs one step at a time on the caller's thread
//! for [`Engine::writeback_step`], [`Engine::drain`], `close` and the crash
//! simulator.

use super::*;
use crate::dirty::RangeSet;
use crate::index::AddPending;
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Sent,
    /// Flushed the SSD so that logged records can be sent.
    Flushed,
    Verified,
    Idle,
    /// Waiting for the NAS, or to retry after an error.
    Waiting,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum SimAction {
    Drive,
    /// Run one of the queued NAS writes, chosen by the number.
    Send(u64),
    /// Run the next part of the running verify, or start one.
    Verify,
    Flush,
}

/// Guarded by the engine lock.
#[derive(Default)]
pub(super) struct Writeback {
    /// Every record before it was acknowledged by the NAS.
    sent: Mark,
    /// Every record before it is in a batch whose writes were queued.
    queued: Mark,
    /// Queued batches not yet acknowledged as a whole, oldest first, all of one epoch.
    flight: VecDeque<Batch>,
    jobs: VecDeque<Job>,
    running: u32,
    /// NAS ranges acknowledged since the running verify began, or without one since the verified point.
    acked: RangeSet,
    covered: RangeSet,
    verify: Option<Verify>,
    ready: Option<Batch>,
    /// Why writeback must start again from the verified point.
    halt: Option<Halt>,
    /// Counts those starts: a batch read before one is not used.
    gen: u64,
    /// Callers running writeback inline: the threads start nothing new.
    paused: u32,
    /// Blocks copied into the read cache from batches no verify covers yet.
    copies: Vec<CacheCopy>,
    /// The NAS connection and the link's up epoch at the last start from the verified point. If either
    /// changes, the NAS may have lost what was sent since.
    conn: Option<String>,
    link_epoch: u64,
    last_verify: Option<Instant>,
    last_target: u64,
    last_sent: Option<Instant>,
    last_flush: Option<Instant>,
    failures: u32,
    retry_at: Option<Instant>,
}

/// Log records of one epoch, and the NAS writes they merge into.
struct Batch {
    start: u64,
    end: Mark,
    epoch: u64,
    jobs: Vec<Job>,
    /// Queued writes not yet acknowledged.
    left: usize,
    /// What its writes cover on the virtual disk, in whole NAS sectors.
    ranges: Vec<(u64, u64)>,
    counted: [bool; 2],
}

/// One NAS write of whole sectors.
struct Job {
    /// The end of its batch, which names the batch.
    batch: u64,
    start: u64,
    end: u64,
    /// The new data, sorted; sectors it covers in part are read from the NAS first. Empty for a TRIM.
    pieces: Vec<Extent>,
    /// The log from LSN `data_at` on.
    data: Arc<AlignedBuf>,
    data_at: u64,
}

#[derive(Clone)]
struct Verify {
    target: Mark,
    /// The epoch new writes join, for the superblock.
    log_epoch: u64,
    link_epoch: u64,
    conn: Option<String>,
    began: Instant,
    taken: bool,
    /// Parts done; the simulator runs them one at a time.
    done: u8,
    /// Sequence number of the volume header it wrote.
    header_seq: u64,
}

const VERIFY_PARTS: u8 = 3;

enum Halt {
    Failed(io::Error),
    /// The NAS link went down and came back.
    Reconnected,
}

struct CacheCopy {
    slot: u32,
    /// The slot's allocation then.
    epoch: u32,
    line: u64,
    tag: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Blocker {
    /// It begins a new epoch, and earlier writes are in flight.
    Epoch,
    /// It touches sectors that writes in flight cover.
    Flight,
    /// It touches sectors the running verify covers.
    Covered,
    /// It touches sectors a verify must cover first.
    Acked,
    Room,
}

impl Writeback {
    pub(super) fn new(verified: Mark, conn: Option<String>, link_epoch: u64) -> Self {
        Writeback {
            sent: verified,
            queued: verified,
            conn,
            link_epoch,
            last_verify: Some(Instant::now()),
            last_target: verified.lsn,
            ..Default::default()
        }
    }

    pub(super) fn sent(&self) -> u64 {
        self.sent.lsn
    }

    /// Log bytes queued and not yet counted as sent.
    pub(super) fn in_flight(&self) -> u64 {
        self.queued.lsn - self.sent.lsn
    }

    fn quiet(&self) -> bool {
        self.running == 0 && self.verify.is_none()
    }

    fn blocker(&self, b: &Batch, max_flight: u64) -> Option<Blocker> {
        let touches = |set: &RangeSet| !set.is_empty() && b.ranges.iter().any(|&(s, e)| set.overlaps(s, e));
        let crosses = |f: &Batch| f.ranges.iter().any(|&(s, e)| b.ranges.iter().any(|&(s2, e2)| s2 < e && s < e2));
        if self.flight.front().is_some_and(|f| f.epoch != b.epoch) {
            Some(Blocker::Epoch)
        } else if self.flight.iter().any(crosses) {
            Some(Blocker::Flight)
        } else if touches(&self.covered) {
            Some(Blocker::Covered)
        } else if touches(&self.acked) {
            Some(Blocker::Acked)
        } else if !self.flight.is_empty() && self.in_flight() >= max_flight {
            Some(Blocker::Room)
        } else {
            None
        }
    }

    /// Counts batches whose writes were all acknowledged, in order, as sent. Returns how many.
    fn pop_acked(&mut self, now: Instant) -> u64 {
        let mut n = 0;
        while self.flight.front().is_some_and(|b| b.left == 0) {
            let b = self.flight.pop_front().expect("a batch");
            self.sent = b.end;
            for (s, e) in b.ranges {
                self.acked.insert(s, e);
            }
            self.last_sent = Some(now);
            n += 1;
        }
        n
    }

    /// Begins a verify of everything sent so far. Without `taken` the verify thread runs it.
    fn begin_verify(&mut self, log_epoch: u64, now: Instant, taken: bool) {
        debug_assert!(self.verify.is_none());
        self.covered = std::mem::take(&mut self.acked);
        self.verify = Some(Verify {
            target: self.sent,
            log_epoch,
            link_epoch: self.link_epoch,
            conn: self.conn.clone(),
            began: now,
            taken,
            done: 0,
            header_seq: 0,
        });
        self.last_verify = Some(now);
        self.last_target = self.sent.lsn;
    }

    /// Whether there was a verify that nobody runs yet; the caller must then run it.
    fn take_verify(&mut self) -> bool {
        self.verify.as_mut().is_some_and(|v| !std::mem::replace(&mut v.taken, true))
    }

    fn describe(&self, log: &LogState, max_flight: u64) -> String {
        let ready = self.ready.as_ref().map(|b| (b.start, b.end.lsn, b.epoch, self.blocker(b, max_flight)));
        format!(
            "verified {} sent {} queued {} durable {} complete {} head {}; {} batches in flight ({} writes queued, \
             {} running), ready {ready:?}, verify {:?}, halted {}",
            log.verified.lsn,
            self.sent.lsn,
            self.queued.lsn,
            log.durable,
            log.complete,
            log.head.lsn,
            self.flight.len(),
            self.jobs.len(),
            self.running,
            self.verify.as_ref().map(|v| (v.target.lsn, v.done, v.taken)),
            self.halt.is_some()
        )
    }

    #[cfg(test)]
    pub(super) fn check(&self, log: &LogState) {
        let (verified, sent, queued) = (log.verified.lsn, self.sent.lsn, self.queued.lsn);
        assert!(verified <= sent && sent <= queued && queued <= log.durable);
        assert!(self.verify.as_ref().map_or(true, |v| v.target.lsn > verified && v.target.lsn <= sent));
        let mut at = sent;
        for b in &self.flight {
            assert!(b.end.lsn > at);
            at = b.end.lsn;
        }
        assert_eq!(at, queued, "queued batches end where writeback queued up to");
    }
}

const MAX_UNIT: u64 = 1 << 20;

#[derive(Clone, Copy)]
struct Mode {
    /// Flush the SSD and verify as soon as there is cause to, and ignore the pause after an error.
    eager: bool,
    /// Follow the timers that batch up flushes. The simulator's runs must depend on their seed only.
    timers: bool,
    /// Read the next batch while others are in flight, and leave verifies to another thread.
    ahead: bool,
}

const THREADS: Mode = Mode { eager: false, timers: true, ahead: true };
const STEP: Mode = Mode { eager: false, timers: true, ahead: false };
const DRAIN: Mode = Mode { eager: true, timers: true, ahead: false };

enum Action {
    /// Make the log durable up to here.
    Flush(u64),
    Plan {
        from: Mark,
        durable: u64,
        gen: u64,
    },
    Verify,
    Restart,
    /// The NAS is unreachable: look for it.
    Probe,
    /// Nothing to do until then, or until something happens.
    Wait(Option<Instant>),
    /// Waiting for the NAS, or to retry, until then.
    Waiting(Instant),
}

/// A pause of the writeback threads; they go on when it is dropped.
struct Paused<'a> {
    engine: &'a Engine,
    _exec: MutexGuard<'a, ()>,
}

impl Drop for Paused<'_> {
    fn drop(&mut self) {
        self.engine.lock().wb.paused -= 1;
        self.engine.wb_work.notify_all();
        self.engine.progress.notify_all();
    }
}

/// An error like `e`, for a second report of it.
fn again(e: &io::Error) -> io::Error {
    match fault_of(e) {
        Some(f) => fault_error(f, e.to_string()),
        None => io::Error::new(e.kind(), e.to_string()),
    }
}

impl Engine {
    /// Starts writeback's threads, unless they run or the cache is write-through. They stop at
    /// [`Engine::close`], or soon after the engine is dropped.
    pub fn start_writeback(self: &Arc<Self>) -> io::Result<()> {
        let mut threads = lock_any(&self.wb_threads);
        if self.wlog.is_none() || !threads.is_empty() {
            return Ok(());
        }
        // A thread holds the engine only for one round, so that dropping the engine ends it.
        let mut spawn = |name: &str, round: fn(&Engine, &LogCfg) -> bool| -> io::Result<()> {
            let engine = Arc::downgrade(self);
            let run = move || while engine.upgrade().is_some_and(|e| e.wlog.as_ref().is_some_and(|c| round(&e, c))) {};
            threads.push(std::thread::Builder::new().name(name.into()).spawn(run)?);
            Ok(())
        };
        spawn("cachedisk-writeback", Engine::drive)?;
        spawn("cachedisk-wb-verify", Engine::verify_next)?;
        for _ in 0..self.senders() {
            spawn("cachedisk-wb-send", Engine::send_next)?;
        }
        Ok(())
    }

    /// Stops the threads once they have finished what they run. Queued writes stay unsent, and a verify
    /// that began but was not taken stays for [`Engine::final_verify`].
    pub(super) fn stop_writeback(&self) {
        self.lock().log.stop = true;
        self.progress.notify_all();
        self.wb_work.notify_all();
        let threads = std::mem::take(&mut *lock_any(&self.wb_threads));
        for t in threads {
            let _ = t.join();
        }
    }

    fn senders(&self) -> u32 {
        self.opts.writeback_parallel.max(1)
    }

    fn batch_size(&self) -> u64 {
        self.opts.writeback_batch.max(LOG_ALIGN)
    }

    /// Does one piece of writeback work on the caller's thread. After an error writeback starts again from
    /// the verified point, after a pause that grows with repeated errors.
    pub fn writeback_step(&self) -> io::Result<Step> {
        let Some(cfg) = &self.wlog else { return Ok(Step::Idle) };
        let _paused = self.pause();
        self.step(cfg, STEP)
    }

    /// Writes back and verifies everything logged so far, on the caller's thread. Errors are returned,
    /// not retried.
    pub fn drain(&self) -> io::Result<()> {
        let Some(cfg) = &self.wlog else { return Ok(()) };
        let target = self.lock().log.head.lsn;
        self.make_durable(target)?;
        let _paused = self.pause();
        self.clear_halt();
        while self.lock().log.verified.lsn < target {
            match self.step(cfg, DRAIN)? {
                Step::Idle => {
                    let st = self.lock();
                    let why = st.wb.describe(&st.log, 2 * self.batch_size());
                    return Err(io::Error::other(format!("writeback made no progress: {why}")));
                }
                Step::Waiting => {
                    let link = self.link.status();
                    return Err(fault_error(
                        Fault::NasWaiting,
                        format!("writeback is waiting for the NAS ({:?}: {})", link.state, link.reason),
                    ));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// At close, with the threads stopped: verifies what was sent.
    pub(super) fn final_verify(&self) -> io::Result<()> {
        let _paused = self.pause();
        self.clear_halt();
        let mut st = self.lock();
        if st.wb.sent.lsn <= st.log.verified.lsn {
            return Ok(());
        }
        let epoch = st.log.epoch;
        st.wb.begin_verify(epoch, Instant::now(), true);
        drop(st);
        self.run_verify()
    }

    /// Starts again after an error that the threads met before the caller took over.
    fn clear_halt(&self) {
        if self.lock().wb.halt.is_some() {
            self.restart();
        }
    }

    /// Pauses the threads so that the caller can run writeback itself: waits for what they run, and runs
    /// a verify none has taken.
    fn pause(&self) -> Paused<'_> {
        let exec = lock_any(&self.wb_exec);
        let mut st = self.lock();
        st.wb.paused += 1;
        while !st.wb.quiet() {
            if st.wb.running == 0 && st.wb.take_verify() {
                drop(st);
                // Its error, if any, halts writeback; the caller sees it.
                let _ = self.run_verify();
                st = self.lock();
            } else {
                st = wait(&self.progress, st);
            }
        }
        Paused { engine: self, _exec: exec }
    }

    /// Runs writeback one step on the caller's thread, with the threads paused.
    fn step(&self, cfg: &LogCfg, mode: Mode) -> io::Result<Step> {
        let start_again = || Err(self.restart().unwrap_or_else(|| io::Error::other("writeback started again")));
        loop {
            let mut st = self.lock();
            let mut action = Action::Wait(None);
            if st.wb.jobs.is_empty() {
                action = self.next_action(cfg, &mut st, mode, Instant::now());
            }
            // The decision may have queued a batch.
            let queued = !st.wb.jobs.is_empty();
            drop(st);
            match action {
                Action::Wait(_) if queued => {
                    self.send_queued();
                    let halted = self.lock().wb.halt.is_some();
                    return if halted { start_again() } else { Ok(Step::Sent) };
                }
                Action::Wait(_) => return Ok(Step::Idle),
                Action::Waiting(_) => return Ok(Step::Waiting),
                Action::Verify => {
                    return match self.run_verify() {
                        Ok(()) => Ok(Step::Verified),
                        Err(_) => start_again(),
                    };
                }
                _ if !self.perform(cfg, &action)? => return Ok(Step::Waiting),
                Action::Flush(_) => return Ok(Step::Flushed),
                _ => {}
            }
        }
    }

    /// Does what was decided, unless that is to wait or to verify. False if the NAS is still away.
    fn perform(&self, cfg: &LogCfg, action: &Action) -> io::Result<bool> {
        match *action {
            Action::Flush(end) => self.make_durable(end)?,
            Action::Plan { from, durable, gen } => {
                let batch = self.read_batch(cfg, from, durable);
                let wb = &mut self.lock().wb;
                match batch {
                    // Unless writeback moved on meanwhile.
                    Ok(b) if wb.ready.is_none() && wb.gen == gen && wb.queued == from && wb.halt.is_none() => {
                        wb.ready = Some(b);
                    }
                    Ok(_) => {}
                    Err(e) => {
                        wb.halt.get_or_insert(Halt::Failed(e));
                    }
                }
            }
            Action::Restart => {
                if let Some(e) = self.restart() {
                    return Err(e);
                }
            }
            Action::Probe => return Ok(self.link.probe_if_due() == LinkState::Up),
            Action::Verify | Action::Wait(_) | Action::Waiting(_) => {}
        }
        Ok(true)
    }

    /// Runs every queued write, on the caller's thread and helpers, until one fails.
    fn send_queued(&self) {
        let threads = self.senders().min(self.lock().wb.jobs.len() as u32);
        let work = || loop {
            let mut st = self.lock();
            if st.wb.halt.is_some() {
                break;
            }
            let Some(job) = st.wb.jobs.pop_front() else { break };
            st.wb.running += 1;
            drop(st);
            self.send(job);
        };
        std::thread::scope(|scope| {
            for _ in 1..threads {
                scope.spawn(work);
            }
            work();
        });
        self.progress.notify_all();
    }

    /// Runs the parts of the verify this thread took, and ends it.
    fn run_verify(&self) -> io::Result<()> {
        let mut v = self.lock().wb.verify.clone().expect("a verify");
        let mut r = Ok(());
        while r.is_ok() && v.done < VERIFY_PARTS {
            r = self.verify_part(&mut v);
        }
        self.end_verify(&v, r)
    }

    /// Decides what writeback does next. Queuing the ready batch and starting a verify happen here; the
    /// rest is for the caller.
    fn next_action(&self, cfg: &LogCfg, st: &mut State, mode: Mode, now: Instant) -> Action {
        let State { log, wb, .. } = st;
        let opts = &self.opts;
        if wb.halt.is_none() {
            if !mode.eager {
                if let Some(t) = wb.retry_at.filter(|&t| now < t) {
                    return Action::Waiting(t);
                }
                wb.retry_at = None;
            }
            match self.link.state() {
                LinkState::Up => {}
                LinkState::Down => return Action::Probe,
                LinkState::Fenced => return Action::Waiting(now + Duration::from_secs(1)),
            }
            if self.link.up_epoch() != wb.link_epoch {
                // The NAS may have lost what it had not flushed.
                wb.halt = Some(Halt::Reconnected);
            }
        }
        if wb.halt.is_some() {
            return if wb.quiet() { Action::Restart } else { Action::Wait(None) };
        }
        let pressure = (log.head.lsn - log.tail) * 2 > cfg.ring.size;
        let max_flight = 2 * self.batch_size();

        let blocked = wb.ready.as_ref().and_then(|b| wb.blocker(b, max_flight));
        if let Some(mut b) = wb.ready.take() {
            let waits = match blocked {
                Some(Blocker::Epoch) => Some((0, &self.count.wb_epoch_waits)),
                Some(Blocker::Covered | Blocker::Acked) if wb.verify.is_some() => {
                    Some((1, &self.count.wb_verify_waits))
                }
                _ => None,
            };
            if let Some((kind, counter)) = waits {
                add(counter, !std::mem::replace(&mut b.counted[kind], true) as u64);
            }
            if blocked.is_some() {
                wb.ready = Some(b);
            } else {
                b.left = b.jobs.len();
                wb.jobs.extend(b.jobs.drain(..));
                wb.queued = b.end;
                wb.flight.push_back(b);
                self.wb_work.notify_all();
            }
        }

        let unverified = wb.verify.is_none() && wb.sent.lsn > log.verified.lsn;
        let all_sent = wb.ready.is_none() && wb.flight.is_empty() && wb.queued.lsn >= log.durable;
        let idle = all_sent && log.complete == log.durable;
        // When the timers call for a verify.
        let mut verify_at = wb.last_verify.unwrap_or(now) + opts.verify_interval;
        if idle {
            verify_at = verify_at.min(wb.last_sent.map_or(now, |t| t + opts.idle_verify));
        }
        if unverified {
            let overlap = blocked == Some(Blocker::Acked);
            let verify_bytes = opts.verify_bytes.min(cfg.ring.size / 4).max(LOG_ALIGN);
            if overlap
                || pressure
                || wb.sent.lsn - wb.last_target >= verify_bytes
                || mode.eager && all_sent
                || mode.timers && now >= verify_at
            {
                add(&self.count.wb_overlap_verifies, overlap as u64);
                wb.begin_verify(log.epoch, now, !mode.ahead);
                return Action::Verify;
            }
        }

        let room = wb.flight.is_empty() || mode.ahead && wb.in_flight() < max_flight;
        if wb.ready.is_none() && wb.queued.lsn < log.durable && room {
            return Action::Plan { from: wb.queued, durable: log.durable, gen: wb.gen };
        }

        let mut wake = (mode.timers && unverified).then_some(verify_at);
        if log.complete > log.durable && mode.timers {
            // Logged data must be durable before it is sent.
            let flush_at = wb.last_flush.map_or(now, |t| t + opts.writeback_flush_interval);
            if mode.eager || pressure || now >= flush_at {
                wb.last_flush = Some(now);
                return Action::Flush(log.complete);
            }
            wake = Some(wake.map_or(flush_at, |t| t.min(flush_at)));
        }
        Action::Wait(wake)
    }

    /// Reads durable records from `from` on: those of one epoch that start before the next multiple of the
    /// batch size. Batch ends depend only on the log's contents and on how much of it is durable, so a
    /// batch sent again is always a union of whole batches sent before. The records are durable, so any damage
    /// is an error.
    fn read_batch(&self, cfg: &LogCfg, from: Mark, durable: u64) -> io::Result<Batch> {
        let start = from.lsn;
        let starts_before = self.batch_size() - start % self.batch_size();
        let len = (durable - start).min(starts_before + RECORD_HEADER + cfg.max_data) as usize;
        let mut buf = self.wb_bufs.take(len);
        cfg.ring.read(&*self.ssd, start, &mut buf)?;
        let mut merged = DirtyMap::new();
        let mut end = from;
        let mut epoch = None;
        loop {
            let lsn = end.lsn;
            let corrupt = |why: &str| damaged(format!("write log record at {lsn}: {why}"));
            let rest = &buf[(lsn - start) as usize..];
            if rest.len() < RECORD_HEADER as usize || lsn - start >= starts_before {
                break;
            }
            let h = Header::decode(rest).map_err(corrupt)?;
            if h.cache_uuid != cfg.cache_uuid || h.lsn != lsn || h.seq != end.seq {
                return Err(corrupt("not the record expected there"));
            }
            if *epoch.get_or_insert(h.epoch) != h.epoch {
                break;
            }
            let Some(data) = rest.get(RECORD_HEADER as usize..h.record_len() as usize) else {
                return Err(corrupt("record runs past the durable log"));
            };
            if crc32c::crc32c(data) != h.data_crc {
                return Err(corrupt("data checksum mismatch"));
            }
            note_record(&mut merged, &h);
            end = Mark { lsn: lsn + h.record_len(), seq: end.seq + 1 };
        }
        let epoch = epoch.ok_or_else(|| damaged(format!("write log record at {start}: no record")))?;
        let jobs = self.plan_jobs(&merged, start, end.lsn, Arc::new(buf));
        let ranges = jobs.iter().map(|j| (j.start, j.end)).collect();
        Ok(Batch { start, end, epoch, jobs, left: 0, ranges, counted: [false; 2] })
    }

    /// The NAS writes for a batch. Parts of a TRIM that cover only part of a sector are written as zeros.
    fn plan_jobs(&self, merged: &DirtyMap, data_at: u64, batch: u64, data: Arc<AlignedBuf>) -> Vec<Job> {
        let sector = self.nas_sector;
        let job = |start, end, pieces| Job { batch, start, end, pieces, data: data.clone(), data_at };
        let mut pieces = Vec::new();
        let mut trims = Vec::new();
        for x in merged.extents() {
            let (s, e) = narrow(x.start, x.end, sector);
            if x.src != Src::Zero || s >= e {
                pieces.push(x);
                continue;
            }
            if x.start < s {
                pieces.push(Extent { end: s, ..x });
            }
            trims.push((s, e));
            if e < x.end {
                pieces.push(Extent { start: e, ..x });
            }
        }
        let mut jobs: Vec<Job> = Vec::new();
        for x in pieces {
            let (s, e) = widen(x.start, x.end, sector);
            match jobs.last_mut() {
                // Pieces that share a sector must go in one write; neighbors may, up to the size limit.
                Some(j) if s < j.end || s == j.end && e - j.start <= MAX_UNIT => {
                    j.end = e;
                    j.pieces.push(x);
                }
                _ => jobs.push(job(s, e, vec![x])),
            }
        }
        jobs.extend(merge_ranges(trims).into_iter().map(|(s, e)| job(s, e, Vec::new())));
        jobs
    }

    /// Runs a NAS write that is counted as running, and records its result. A failure halts writeback.
    fn send(&self, job: Job) {
        let t0 = Instant::now();
        let r = self.run_job(&job);
        add(&self.count.wb_send_ns, nanos(t0));
        let wb = &mut self.lock().wb;
        wb.running -= 1;
        if let Ok(buf) = Arc::try_unwrap(job.data) {
            self.wb_bufs.put(buf);
        }
        if let Err(e) = r {
            wb.halt.get_or_insert(Halt::Failed(e));
        } else if let Some(b) = wb.flight.iter_mut().find(|b| b.end.lsn == job.batch) {
            b.left -= 1;
            add(&self.count.wb_batches, wb.pop_acked(Instant::now()));
        }
    }

    fn run_job(&self, job: &Job) -> io::Result<()> {
        let &Job { start, end, .. } = job;
        let link_epoch = self.lock().wb.link_epoch;
        let due = |class| self.link.due(class).in_epoch(link_epoch);
        if job.pieces.is_empty() {
            return self.send_trim(start, end, due);
        }
        let due = due(Class::Writeback);
        let mut t = self.bufs.get((end - start) as usize);
        let mut gaps = Vec::new();
        let mut at = start;
        for x in &job.pieces {
            gaps.push((at, x.start));
            at = x.end;
        }
        gaps.push((at, end));
        let gaps = gaps.into_iter().filter(|(s, e)| s < e).map(|(s, e)| widen(s, e, self.nas_sector));
        for (s, e) in merge_ranges(gaps) {
            self.link.read(self.nas_base + s, &mut t[within(s, e, start)], due)?;
            add(&self.count.wb_rmw_reads, 1);
        }
        for x in &job.pieces {
            let dst = &mut t[within(x.start, x.end, start)];
            match x.src {
                Src::Log { pos } => dst.copy_from_slice(&job.data[(pos - job.data_at) as usize..][..dst.len()]),
                Src::Zero => dst.fill(0),
            }
        }
        if self.opts.cache_writes {
            self.copy_to_cache(start, &t, job.batch);
        }
        self.send_data(start, &t, due)
    }

    fn send_data(&self, off: u64, data: &[u8], due: Due) -> io::Result<()> {
        self.link.write(self.nas_base + off, data, due)?;
        add(&self.count.wb_writes, 1);
        add(&self.count.wb_bytes, data.len() as u64);
        Ok(())
    }

    /// Trims whole NAS sectors of the virtual disk. A trim is never skipped: the range read as zeros from
    /// the log, and must on the NAS too, or the NAS image would not be a state the disk was in (a trim that
    /// replaced earlier writes of its batch would bring back data older than them, next to later epochs).
    /// So a NAS that refuses the trim gets zeros written there instead (ZFS keeps compressed zero blocks as
    /// holes, which frees the space as well), and an unreachable NAS fails the job like a failed write.
    fn send_trim(&self, start: u64, end: u64, due: impl Fn(Class) -> Due) -> io::Result<()> {
        let len = end - start;
        let Err(e) = self.link.trim(self.nas_base + start, len, due(Class::Advisory)) else {
            add(&self.count.wb_trims, 1);
            return Ok(());
        };
        if fault_of(&e).is_some() {
            return Err(e);
        }
        add(&self.count.trim_errors, 1);
        let place = self.opts.names.place;
        self.warn(format_args!("{place} trim of {len} bytes at {start} failed ({e}); writing zeros there instead"));
        let zeros = AlignedBuf::zeroed(len.min(MAX_UNIT) as usize);
        for at in (start..end).step_by(MAX_UNIT as usize) {
            self.send_data(at, &zeros[..(end - at).min(MAX_UNIT) as usize], due(Class::Writeback))?;
        }
        Ok(())
    }

    /// Copies the whole blocks of a NAS write into the read cache, as pending blocks of the batch ending
    /// at `batch`. Claimed like a read's fill, so that reads wait for them and a write to their line
    /// voids them.
    fn copy_to_cache(&self, start: u64, data: &[u8], batch: u64) {
        let (s, e) = narrow(start, start + data.len() as u64, BLOCK);
        if s >= e {
            return;
        }
        let mut fills = Vec::new();
        let mut st = self.lock();
        let idx = &mut st.index;
        for line in lines(s, e) {
            if idx.busy(line).is_some_and(|b| b.writes > 0) {
                continue;
            }
            let Some(slot) = idx.lookup(line).or_else(|| idx.allocate(line)) else { continue };
            let blocks = block_mask(line, s, e) & !idx.slot(slot).valid;
            fills.extend(begin_fill(idx, line, slot, blocks));
        }
        drop(st);
        for f in &mut fills {
            self.write_fill(f, start, data);
        }
        let (mut copied, mut dropped) = (0, 0);
        let mut st = self.lock();
        let State { index, wb, .. } = &mut *st;
        for f in &fills {
            let blocks = f.done.count_ones();
            if !end_fill(index, f) {
                dropped += blocks;
            } else if blocks != 0 {
                copied += blocks;
                let added = index.add_pending(f.slot, f.done, batch);
                match added {
                    AddPending::Replaced(old) => dropped += old.count_ones(),
                    AddPending::Refused => dropped += blocks,
                    AddPending::New | AddPending::Added => {}
                }
                if matches!(added, AddPending::New | AddPending::Replaced(_)) {
                    let epoch = index.slot(f.slot).epoch;
                    wb.copies.push(CacheCopy { slot: f.slot, epoch, line: f.line, tag: batch });
                }
            }
            index.unpin(f.slot);
        }
        drop(st);
        add(&self.count.wb_cache_bytes, copied as u64 * BLOCK);
        add(&self.count.wb_cache_dropped, dropped as u64 * BLOCK);
        self.filled.notify_all();
    }

    /// Settles the read-cache copies of the batches that a verify up to `upto` covers: blocks with no
    /// write in flight and no newer data in the log become valid, the rest are dropped. With `None` all
    /// copies are dropped.
    ///
    /// This is safe because a write to a block after it was copied drops the copy, and one logged before
    /// but newer than the batch is still in the log: the overlap rule kept it from being sent before.
    fn settle_copies(&self, st: &mut State, upto: Option<u64>) {
        let State { index, dirty, wb, .. } = st;
        let mut dropped = 0;
        wb.copies.retain(|c| {
            if upto.is_some_and(|u| c.tag > u) {
                return true;
            }
            let pending = index.pending_of(c.slot, c.epoch, c.line, c.tag);
            if pending != 0 {
                let settles = upto.is_some() && index.busy(c.line).map_or(true, |b| b.writes == 0);
                let valid = if settles { pending & !dirty_blocks(dirty, c.line) } else { 0 };
                dropped += (pending & !valid).count_ones() as u64;
                index.settle_pending(c.slot, valid);
            }
            false
        });
        add(&self.count.wb_cache_dropped, dropped * BLOCK);
    }

    /// Runs part `v.done` of a verify, which makes everything before its target durable on the NAS and
    /// records the new verified point on the SSD. The order matters:
    ///
    /// 0. The volume header is read back (it must still be the one this process wrote) and written again
    ///    with the target as its marker, so that the flush makes both durable.
    /// 1. The NAS is flushed.
    /// 2. The NAS connection must be the one writeback started from: if the NAS restarted meanwhile, it may
    ///    have lost writes it had acknowledged without any error showing, and writeback sends again from
    ///    the verified point. Only then the superblock gets the new verified point.
    ///
    /// [`Engine::end_verify`] then forgets the dirty ranges the NAS now holds and frees their log space.
    fn verify_part(&self, v: &mut Verify) -> io::Result<()> {
        let due = self.link.due_flush(Class::Writeback).in_epoch(v.link_epoch);
        match v.done {
            0 => {
                self.link.check_header(due)?;
                v.header_seq = self.link.write_header(|h| h.marker = v.target.lsn, due)?.sequence;
            }
            1 => {
                let t0 = Instant::now();
                self.link.flush(due)?;
                add(&self.count.wb_flush_ns, nanos(t0));
            }
            _ => {
                let conn = self.link.connection();
                let place = self.opts.names.place;
                let mut lost = None;
                if conn != v.conn {
                    let name = |c: &Option<String>| c.clone().unwrap_or_else(|| "unknown".into());
                    let (old, new) = (name(&v.conn), name(&conn));
                    lost =
                        Some(format!("the {place} connection changed since writeback last verified ({old} -> {new})"));
                } else if self.link.up_epoch() != v.link_epoch {
                    lost = Some(format!("the {place} was unreachable since writeback last verified"));
                }
                if let Some(why) = lost {
                    add(&self.count.wb_reconnects, 1);
                    return Err(io::Error::other(format!("{why}: it may have lost writes, so they are sent again")));
                }
                self.link.header_durable(v.header_seq);
                let cfg = self.wlog.as_ref().expect("verify without a write log");
                let mut sb = self.sb.lock().expect("superblock lock poisoned");
                let mut next = sb.clone();
                next.sequence += 1;
                next.log_tail = v.target.lsn;
                next.log_tail_seq = v.target.seq;
                next.log_epoch = v.log_epoch;
                // A record at the new tail is this boot's unless it was found at open; an older one there
                // (when the log is empty) is stale.
                if v.target.lsn >= cfg.recovered_head {
                    next.log_tail_boot = cfg.boot;
                }
                format::write_superblock(&*self.ssd, &next)?;
                self.ssd.flush()?;
                *sb = next;
            }
        }
        v.done += 1;
        Ok(())
    }

    /// Ends a verify with its result: frees the log space it covered, or halts writeback.
    fn end_verify(&self, v: &Verify, r: io::Result<()>) -> io::Result<()> {
        add(&self.count.wb_verify_ns, nanos(v.began));
        let mut st = self.lock();
        st.wb.verify = None;
        let reported = r.as_ref().map_err(again).copied();
        if let Err(e) = r {
            st.wb.halt.get_or_insert(Halt::Failed(e));
        } else {
            st.log.verified = v.target;
            st.dirty.remove_before(v.target.lsn);
            self.settle_copies(&mut st, Some(v.target.lsn));
            st.wb.covered.clear();
            st.wb.failures = 0;
            add(&self.count.wb_verifies, 1);
            if st.log.update_tail() {
                self.space.notify_all();
            }
        }
        drop(st);
        self.progress.notify_all();
        reported
    }

    /// Goes back to the verified point once nothing runs. Returns the error that stopped writeback, if one
    /// did; it is counted, and the next attempt waits longer after each.
    fn restart(&self) -> Option<io::Error> {
        let (conn, link_epoch) = (self.link.connection(), self.link.up_epoch());
        let mut st = self.lock();
        debug_assert!(st.wb.quiet());
        self.settle_copies(&mut st, None);
        let State { log, wb, .. } = &mut *st;
        log.resend_until = log.resend_until.max(wb.queued.lsn);
        let halt = wb.halt.take();
        let failures = wb.failures;
        *wb = Writeback {
            gen: wb.gen + 1,
            paused: wb.paused,
            last_verify: wb.last_verify,
            last_sent: wb.last_sent,
            last_flush: wb.last_flush,
            failures,
            retry_at: wb.retry_at,
            ..Writeback::new(log.verified, conn, link_epoch)
        };
        let Some(Halt::Failed(e)) = halt else { return None };
        add(&self.count.wb_errors, 1);
        wb.failures = (failures + 1).min(16);
        let delay = Duration::from_millis(100 << wb.failures.min(9)).min(Duration::from_secs(30));
        wb.retry_at = Some(Instant::now() + delay);
        self.warn(format_args!(
            "writeback failed; retrying from the last verified point in {} ms: {e}",
            delay.as_millis()
        ));
        Some(e)
    }

    /// Lets the crash simulator drive writeback one piece at a time. False if there was nothing to do. A
    /// failure is returned when it happens; a later [`SimAction::Drive`] starts again.
    #[cfg(test)]
    pub(crate) fn sim_writeback(&self, action: SimAction) -> io::Result<bool> {
        let Some(cfg) = &self.wlog else { return Ok(false) };
        const SIM: Mode = Mode { eager: false, timers: false, ahead: true };
        let failure = |done: bool| match &self.lock().wb.halt {
            Some(Halt::Failed(e)) => Err(again(e)),
            _ => Ok(done),
        };
        let mut st = self.lock();
        match action {
            SimAction::Flush => {
                let complete = st.log.complete;
                drop(st);
                self.make_durable(complete).map(|()| true)
            }
            SimAction::Drive => {
                let action = self.next_action(cfg, &mut st, SIM, Instant::now());
                drop(st);
                match action {
                    Action::Wait(_) | Action::Waiting(_) => Ok(false),
                    // The failure was reported when it happened.
                    Action::Restart => {
                        self.restart();
                        Ok(true)
                    }
                    _ => failure(self.perform(cfg, &action)?),
                }
            }
            SimAction::Send(n) => {
                if st.wb.halt.is_some() || st.wb.jobs.is_empty() {
                    return Ok(false);
                }
                let i = (n % st.wb.jobs.len() as u64) as usize;
                let job = st.wb.jobs.remove(i).expect("a job");
                st.wb.running += 1;
                drop(st);
                self.send(job);
                failure(true)
            }
            SimAction::Verify => {
                let Some(mut v) = st.wb.verify.clone() else {
                    let begins = st.wb.halt.is_none() && st.wb.sent.lsn > st.log.verified.lsn;
                    if begins {
                        let epoch = st.log.epoch;
                        st.wb.begin_verify(epoch, Instant::now(), false);
                    }
                    return Ok(begins);
                };
                drop(st);
                let r = self.verify_part(&mut v);
                if r.is_ok() && v.done < VERIFY_PARTS {
                    self.lock().wb.verify = Some(v);
                    return Ok(true);
                }
                self.end_verify(&v, r).map(|()| true)
            }
        }
    }

    /// The driver thread's round: works until there is nothing to do, then waits a little for something to
    /// happen. False once writeback stops, here and in the other threads' rounds.
    fn drive(&self, cfg: &LogCfg) -> bool {
        const LONGEST: Duration = Duration::from_millis(50);
        loop {
            let exec = lock_any(&self.wb_exec);
            let mut st = self.lock();
            if st.log.stop {
                return false;
            }
            let now = Instant::now();
            let mut action = Action::Wait(None);
            if st.wb.paused == 0 {
                action = self.next_action(cfg, &mut st, THREADS, now);
            }
            let (until, least) = match action {
                Action::Wait(t) => (t, Duration::from_micros(200)),
                Action::Waiting(t) => (Some(t), Duration::from_millis(1)),
                Action::Verify => {
                    self.wb_work.notify_all();
                    continue;
                }
                _ => {
                    drop(st);
                    // Errors were noted: a failed flush stops the log, and what is durable is still sent.
                    if self.perform(cfg, &action).unwrap_or(true) {
                        continue;
                    }
                    st = self.lock();
                    (None, LONGEST)
                }
            };
            drop(exec);
            let d = until.map_or(LONGEST, |t| t.saturating_duration_since(now)).clamp(least, LONGEST);
            drop(wait_for(&self.progress, st, d));
            return true;
        }
    }

    /// A sender's round: runs a queued NAS write. Fewer are in flight while foreground reads wait for the
    /// NAS, unless the log is filling up.
    fn send_next(&self, cfg: &LogCfg) -> bool {
        let mut st = self.lock();
        if st.log.stop {
            return false;
        }
        let used = st.log.head.lsn - st.log.tail;
        let yields = self.nas_readers.load(Relaxed) > 0 && used * 4 < cfg.ring.size * 3;
        let limit = if yields { self.senders().min(2) } else { self.senders() };
        let wb = &mut st.wb;
        let held = wb.running >= limit && !wb.jobs.is_empty();
        let free = wb.paused == 0 && wb.halt.is_none() && !held;
        let Some(job) = free.then(|| wb.jobs.pop_front()).flatten() else {
            // Held back for reads: look again soon.
            let ms = if held { 2 } else { 100 };
            drop(wait_for(&self.wb_work, st, Duration::from_millis(ms)));
            return true;
        };
        wb.running += 1;
        drop(st);
        self.send(job);
        self.progress.notify_all();
        self.wb_work.notify_one();
        true
    }

    /// The verify thread's round: runs a verify the driver began.
    fn verify_next(&self, _: &LogCfg) -> bool {
        let mut st = self.lock();
        if st.log.stop {
            return false;
        }
        if st.wb.take_verify() {
            drop(st);
            // Its error, if any, halts writeback.
            let _ = self.run_verify();
        } else {
            drop(wait_for(&self.wb_work, st, Duration::from_millis(100)));
        }
        true
    }
}
