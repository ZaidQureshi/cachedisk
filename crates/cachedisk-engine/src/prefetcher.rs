//! Prefetch jobs: lists of ranges of the virtual disk to bring into the read
//! cache in the background, one job at a time, in disk order, at the NAS's
//! lowest priority.
//!
//! Worker threads take a job's ranges in chunks (1 MiB) and hand each to
//! [`Engine::prefetch`]. Before a chunk they look at what else the NAS is
//! doing:
//!
//! - while the NAS link is not up, nothing is sent and the job shows
//!   "waiting-for-nas" until it is back;
//! - while a program waits for a NAS read, only one chunk is in flight;
//! - while writeback has data to send, only one chunk is in flight, and
//!   none while the write log is more than half full.
//!
//! A chunk that fails is tried again after a pause, at most three times;
//! after that its bytes count as missed. Cancelling a job stops it between
//! chunks. [`Prefetcher::stop`] cancels everything and waits for the
//! workers; it must run before the engine closes.
//!
//! The prefetcher also holds the engine's keep switch for programs that
//! read files to prefetch them ([`Prefetcher::hold_keep`]): on while anyone
//! holds it, and each hold ends by itself after [`KEEP_MAX`].

use crate::engine::{lock_any, merge_ranges, Engine, MAX_PREFETCH};
use crate::link::{fault_of, Fault, LinkState};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Workers: the most chunks a job can have in flight.
pub const MAX_PARALLEL: u32 = 8;
pub const DEFAULT_PARALLEL: u32 = 4;
pub const MAX_JOBS: usize = 16;
const HISTORY: usize = 16;
const CHUNK: u64 = 1 << 20;
const RETRY_PAUSE: Duration = Duration::from_secs(5);
/// Of a chunk that fails while the link is up.
const TRIES: u32 = 3;
/// How long a hold of the keep switch lasts unless renewed.
pub const KEEP_MAX: Duration = Duration::from_secs(30 * 60);
/// Least time between two looks at the NAS and the log.
const PACE_EVERY: Duration = Duration::from_millis(100);
/// The rate is measured over this long.
const RATE_WINDOW: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JobState {
    #[default]
    Queued,
    Running,
    /// The NAS link is down: the job goes on once it is back.
    WaitingForNas,
    Done,
    Cancelled,
    Failed,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Running => "running",
            JobState::WaitingForNas => "waiting-for-nas",
            JobState::Done => "done",
            JobState::Cancelled => "cancelled",
            JobState::Failed => "failed",
        }
    }

    pub fn finished(self) -> bool {
        matches!(self, JobState::Done | JobState::Cancelled | JobState::Failed)
    }
}

/// Counts are bytes of whole fetch units.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JobInfo {
    pub id: u64,
    pub label: String,
    pub state: JobState,
    pub total: u64,
    pub present: u64,
    pub fetched: u64,
    /// See [`crate::Prefetched::missed`].
    pub missed: u64,
    /// Bytes fetched per second over the last few seconds.
    pub rate: u64,
    /// Since the job started running, or how long it ran.
    pub elapsed: Duration,
    pub ahead: usize,
    /// Why it failed, or the last error it worked around.
    pub error: Option<String>,
}

impl JobInfo {
    pub fn done(&self) -> u64 {
        self.present + self.fetched + self.missed
    }
}

/// Offset, length, and how often it failed.
type Chunk = (u64, u64, u32);

#[derive(Default)]
struct Job {
    /// Without `rate`, `elapsed` and `ahead`, which [`Job::info`] fills in.
    info: JobInfo,
    parallel: u32,
    /// `(start, end)`, sorted and apart, in whole fetch units.
    ranges: Vec<(u64, u64)>,
    /// The next chunk to hand out: range index, and offset on the disk unless that is before the range.
    next: (usize, u64),
    retry: VecDeque<Chunk>,
    /// No chunk is handed out before this (after an error).
    pause_until: Option<Instant>,
    in_flight: u32,
    cancel: bool,
    fatal: bool,
    started: Option<Instant>,
    samples: VecDeque<(Instant, u64)>,
}

impl Job {
    fn info(&self, ahead: usize) -> JobInfo {
        let elapsed = self.started.map_or(Duration::ZERO, |t| t.elapsed());
        JobInfo { rate: self.rate(), elapsed, ahead, ..self.info.clone() }
    }

    /// Counted up to now, so that a stall shows as a falling rate.
    fn rate(&self) -> u64 {
        let (Some(first), Some(last)) = (self.samples.front(), self.samples.back()) else { return 0 };
        let secs = first.0.elapsed().as_secs_f64();
        if secs < 0.5 || self.info.state.finished() {
            return 0;
        }
        ((last.1 - first.1) as f64 / secs) as u64
    }

    fn sample(&mut self, now: Instant) {
        self.samples.push_back((now, self.info.fetched));
        while self.samples.len() > 2 && now - self.samples[1].0 >= RATE_WINDOW {
            self.samples.pop_front();
        }
    }

    fn start(&mut self, now: Instant) {
        self.info.state = JobState::Running;
        self.started = Some(now);
        self.sample(now);
    }

    /// The next chunk to fetch, if one is due: those that failed first.
    fn take(&mut self, now: Instant) -> Option<Chunk> {
        if self.pause_until.is_some_and(|t| now < t) {
            return None;
        }
        if let Some(chunk) = self.retry.pop_front() {
            return Some(chunk);
        }
        let (i, at) = self.next;
        let &(start, end) = self.ranges.get(i)?;
        let at = at.max(start);
        // Chunks end on chunk boundaries, so that neighbors stay aligned.
        let chunk_end = ((at / CHUNK + 1) * CHUNK).min(end);
        self.next = if chunk_end == end { (i + 1, 0) } else { (i, chunk_end) };
        Some((at, chunk_end - at, 0))
    }

    fn over(&self, front: bool) -> bool {
        let exhausted = self.next.0 >= self.ranges.len() && self.retry.is_empty();
        self.in_flight == 0 && (self.cancel || front && exhausted)
    }

    fn note_error(&mut self, e: &io::Error, (off, len, tries): Chunk, now: Instant) {
        self.info.error = Some(e.to_string());
        let closing = e.kind() == io::ErrorKind::NotConnected;
        let fault = fault_of(e);
        if closing || fault == Some(Fault::CacheDevice) {
            self.info.missed += len;
            self.cancel = true;
            self.fatal = !closing;
        } else if fault.is_some() {
            // The NAS is away: tried again once the link is back, which uses up no tries.
            self.retry.push_back((off, len, tries));
        } else if tries + 1 < TRIES {
            // The NAS answered with an error, or its connection died unnoticed so far.
            self.retry.push_back((off, len, tries + 1));
            self.pause_until = Some(now + RETRY_PAUSE);
        } else {
            self.info.missed += len;
        }
    }
}

#[derive(Default)]
struct State {
    /// The running job first, then the queue.
    jobs: VecDeque<Job>,
    history: VecDeque<JobInfo>,
    last_id: u64,
    stop: bool,
    /// Holders of the keep switch and when their hold ends.
    keep: HashMap<u64, Instant>,
    /// The last look at the NAS and the log: when, how many chunks it allows, and whether the link was up.
    paced: Option<(Instant, u32, bool)>,
}

impl State {
    fn find(&self, id: u64) -> Option<JobInfo> {
        match self.jobs.iter().position(|j| j.info.id == id) {
            Some(i) => Some(self.jobs[i].info(i)),
            None => self.history.iter().find(|j| j.id == id).cloned(),
        }
    }
}

struct Inner {
    engine: Arc<Engine>,
    st: Mutex<State>,
    work: Condvar,
    changed: Condvar,
}

pub struct Prefetcher {
    inner: Arc<Inner>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl Prefetcher {
    pub fn start(engine: Arc<Engine>) -> io::Result<Prefetcher> {
        let inner = Inner { engine, st: Mutex::default(), work: Condvar::new(), changed: Condvar::new() };
        // Dropped on an error, it stops the workers started so far.
        let p = Prefetcher { inner: Arc::new(inner), workers: Mutex::default() };
        for i in 0..MAX_PARALLEL {
            let inner = p.inner.clone();
            let thread = std::thread::Builder::new().name(format!("cachedisk-prefetch-{i}"));
            lock_any(&p.workers).push(thread.spawn(move || inner.worker())?);
        }
        Ok(p)
    }

    /// Queues a job for `ranges` of the virtual disk (byte offset and length, in any order), widened to
    /// whole fetch units. `parallel` is the most chunks in flight, 0 for the default. Returns the job's id
    /// and size.
    pub fn submit(&self, label: &str, ranges: &[(u64, u64)], parallel: u32) -> Result<(u64, u64), String> {
        let engine = &self.inner.engine;
        let (size, unit) = (engine.virtual_size(), engine.fetch_unit());
        let mut wide = Vec::with_capacity(ranges.len());
        for &(off, len) in ranges.iter().filter(|r| r.1 != 0) {
            let Some(end) = off.checked_add(len).filter(|&end| end <= size) else {
                return Err(format!("the range of {len} bytes at {off} is not inside the disk ({size} bytes)"));
            };
            wide.push((off / unit * unit, (end.div_ceil(unit) * unit).min(size)));
        }
        wide.sort_unstable();
        let ranges = merge_ranges(wide);
        let total = ranges.iter().map(|(start, end)| end - start).sum();
        let mut st = self.inner.lock();
        if st.stop {
            return Err("the drive is stopping".into());
        }
        if st.jobs.len() >= MAX_JOBS {
            return Err(format!("{MAX_JOBS} jobs are queued already"));
        }
        st.last_id += 1;
        let id = st.last_id;
        let info = JobInfo {
            id,
            label: label.chars().filter(|c| !c.is_control()).take(200).collect(),
            total,
            ..Default::default()
        };
        st.jobs.push_back(Job {
            info,
            parallel: if parallel == 0 { DEFAULT_PARALLEL } else { parallel.min(MAX_PARALLEL) },
            ranges,
            ..Default::default()
        });
        self.inner.settle(&mut st);
        drop(st);
        self.inner.work.notify_all();
        Ok((id, total))
    }

    pub fn cancel(&self, id: Option<u64>) -> usize {
        let mut st = self.inner.lock();
        let mut n = 0;
        for j in st.jobs.iter_mut().filter(|j| !j.cancel && id.map_or(true, |id| id == j.info.id)) {
            j.cancel = true;
            n += 1;
        }
        self.inner.settle(&mut st);
        drop(st);
        self.inner.work.notify_all();
        n
    }

    /// The running job, the queue, then finished jobs, newest first.
    pub fn jobs(&self) -> Vec<JobInfo> {
        let st = self.inner.lock();
        let live = st.jobs.iter().enumerate().map(|(i, j)| j.info(i));
        live.chain(st.history.iter().rev().cloned()).collect()
    }

    pub fn job(&self, id: u64) -> Option<JobInfo> {
        self.inner.lock().find(id)
    }

    /// Waits until a job finishes or `timeout` passes, and returns it as it is then. `None` if it is not
    /// known.
    pub fn wait(&self, id: u64, timeout: Duration) -> Option<JobInfo> {
        let until = Instant::now() + timeout;
        let mut st = self.inner.lock();
        loop {
            let info = st.find(id)?;
            let left = until.saturating_duration_since(Instant::now());
            if info.state.finished() || left.is_zero() {
                return Some(info);
            }
            st = self.inner.changed.wait_timeout(st, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Turns the engine's keep switch on for `holder`, until [`KEEP_MAX`] passes or it lets go, or lets go.
    pub fn hold_keep(&self, holder: u64, on: bool) {
        let mut st = self.inner.lock();
        if on {
            st.keep.insert(holder, Instant::now() + KEEP_MAX);
        } else {
            st.keep.remove(&holder);
        }
        self.inner.engine.set_keep_reads(!st.keep.is_empty());
    }

    /// Ends holds of the keep switch that ran out. Call now and then.
    pub fn tick(&self) {
        let mut st = self.inner.lock();
        let (now, before) = (Instant::now(), st.keep.len());
        st.keep.retain(|_, until| *until > now);
        if st.keep.len() != before {
            self.inner.engine.set_keep_reads(!st.keep.is_empty());
        }
    }

    /// Cancels every job and waits for the workers. Must run before the engine closes.
    pub fn stop(&self) {
        let mut st = self.inner.lock();
        st.stop = true;
        for j in &mut st.jobs {
            j.cancel = true;
            j.info.error.get_or_insert_with(|| "the drive stopped".into());
        }
        st.keep.clear();
        self.inner.engine.set_keep_reads(false);
        drop(st);
        self.inner.work.notify_all();
        let workers = std::mem::take(&mut *lock_any(&self.workers));
        for w in workers {
            let _ = w.join();
        }
        self.inner.settle(&mut self.inner.lock());
    }
}

impl Drop for Prefetcher {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        lock_any(&self.st)
    }

    /// Moves finished jobs to the history and starts the next one.
    fn settle(&self, st: &mut State) {
        let mut i = 0;
        while i < st.jobs.len() {
            if !st.jobs[i].over(i == 0) {
                i += 1;
                continue;
            }
            let mut j = st.jobs.remove(i).expect("job");
            j.info.state = match j.cancel {
                _ if j.fatal => JobState::Failed,
                true => JobState::Cancelled,
                false => JobState::Done,
            };
            st.history.push_back(j.info(0));
            if st.history.len() > HISTORY {
                st.history.pop_front();
            }
        }
        if let Some(j) = st.jobs.front_mut().filter(|j| j.info.state == JobState::Queued) {
            j.start(Instant::now());
        }
        self.changed.notify_all();
    }

    /// How many chunks may be in flight now, and whether the link is up.
    fn allowance(&self, st: &mut State, now: Instant) -> (u32, bool) {
        let engine = &self.engine;
        let (mut n, up) = match st.paced {
            Some((t, n, up)) if now - t < PACE_EVERY => (n, up),
            _ => {
                let up = engine.link_status().state == LinkState::Up;
                let log = engine.stats().log;
                let n = if !up || log.used > log.size / 2 {
                    0
                } else if log.unsent > 0 {
                    1
                } else {
                    MAX_PARALLEL
                };
                st.paced = Some((now, n, up));
                (n, up)
            }
        };
        // Foreground reads change from one request to the next.
        if engine.nas_reads_in_flight() > 0 {
            n = n.min(1);
        }
        (n, up)
    }

    /// The running job's next chunk with the job's id, or how long to wait before looking again.
    fn next_chunk(&self, st: &mut State, now: Instant) -> Result<(u64, Chunk), Duration> {
        let (allowed, up) = self.allowance(st, now);
        let idle = Err(Duration::from_millis(250));
        let Some(j) = st.jobs.front_mut().filter(|j| !j.cancel) else { return idle };
        let state = if up { JobState::Running } else { JobState::WaitingForNas };
        if j.info.state != state {
            j.info.state = state;
            self.changed.notify_all();
        }
        if j.in_flight >= allowed.min(j.parallel) {
            return Err(if allowed == 0 { PACE_EVERY } else { Duration::from_millis(20) });
        }
        let Some(chunk) = j.take(now) else {
            let paused = |t: Instant| t.saturating_duration_since(now).max(Duration::from_millis(10));
            return j.pause_until.map_or(idle, |t| Err(paused(t)));
        };
        j.in_flight += 1;
        Ok((j.info.id, chunk))
    }

    fn worker(&self) {
        let mut st = self.lock();
        while !st.stop {
            let (id, chunk) = match self.next_chunk(&mut st, Instant::now()) {
                Ok(next) => next,
                Err(wait) => {
                    st = self.work.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner()).0;
                    continue;
                }
            };
            drop(st);
            let r = self.engine.prefetch(chunk.0, chunk.1.min(MAX_PREFETCH));
            st = self.lock();
            let now = Instant::now();
            // Not over while its chunk was in flight.
            let j = st.jobs.iter_mut().find(|j| j.info.id == id).expect("job");
            j.in_flight -= 1;
            match r {
                Ok(p) => {
                    j.info.present += p.present;
                    j.info.fetched += p.fetched;
                    j.info.missed += p.missed;
                    j.sample(now);
                }
                Err(e) => {
                    j.note_error(&e, chunk, now);
                    st.paced = None;
                }
            }
            self.settle(&mut st);
            self.work.notify_all();
        }
    }
}
