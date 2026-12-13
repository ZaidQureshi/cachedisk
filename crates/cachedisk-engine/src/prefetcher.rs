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

use crate::engine::{Engine, MAX_PREFETCH};
use crate::link::{fault_of, Fault, LinkState};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Workers: the most chunks a job can have in flight.
pub const MAX_PARALLEL: u32 = 8;
/// Chunks in flight by default.
pub const DEFAULT_PARALLEL: u32 = 4;
/// Jobs queued or running at once.
pub const MAX_JOBS: usize = 16;
/// Finished jobs remembered for `jobs` and `watch`.
const HISTORY: usize = 16;
/// Bytes per chunk.
const CHUNK: u64 = 1 << 20;
/// Pause after a chunk failed with the link up, and the most tries.
const RETRY_PAUSE: Duration = Duration::from_secs(5);
const TRIES: u32 = 3;
/// How long a hold of the keep switch lasts unless renewed.
pub const KEEP_MAX: Duration = Duration::from_secs(30 * 60);
/// How often the NAS and log state is looked at, at most.
const PACE_EVERY: Duration = Duration::from_millis(100);
/// The rate is measured over this long.
const RATE_WINDOW: Duration = Duration::from_secs(5);

/// Where a job is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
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

/// A job as seen from outside.
#[derive(Clone, Debug, PartialEq)]
pub struct JobInfo {
    pub id: u64,
    pub label: String,
    pub state: JobState,
    /// Bytes of the job's ranges (whole fetch units).
    pub total: u64,
    /// Bytes found already on the SSD.
    pub present: u64,
    /// Bytes fetched from the NAS into the cache.
    pub fetched: u64,
    /// Bytes left out (see [`crate::Prefetched::missed`]).
    pub missed: u64,
    /// Fetch rate over the last few seconds, bytes per second.
    pub rate: u64,
    /// Time since the job started running (or ran, once finished).
    pub elapsed: Duration,
    /// Jobs ahead of it in the queue.
    pub ahead: usize,
    /// Why it failed, or the last error it worked around.
    pub error: Option<String>,
}

impl JobInfo {
    /// Bytes dealt with so far.
    pub fn done(&self) -> u64 {
        self.present + self.fetched + self.missed
    }
}

struct Job {
    id: u64,
    label: String,
    parallel: u32,
    /// Sorted, not overlapping, in whole fetch units.
    ranges: Vec<(u64, u64)>,
    total: u64,
    /// The next chunk to hand out: range index and offset in the disk.
    next: (usize, u64),
    /// Chunks that failed: (offset, length, tries).
    retry: VecDeque<(u64, u64, u32)>,
    /// No chunk is handed out before this (after an error).
    pause_until: Option<Instant>,
    in_flight: u32,
    present: u64,
    fetched: u64,
    missed: u64,
    state: JobState,
    cancel: bool,
    /// A fatal error: the job ends as failed.
    fatal: bool,
    started: Option<Instant>,
    ended: Option<Instant>,
    samples: VecDeque<(Instant, u64)>,
    error: Option<String>,
}

impl Job {
    fn info(&self, ahead: usize) -> JobInfo {
        let elapsed = match (self.started, self.ended) {
            (Some(s), Some(e)) => e - s,
            (Some(s), None) => s.elapsed(),
            _ => Duration::ZERO,
        };
        JobInfo {
            id: self.id,
            label: self.label.clone(),
            state: self.state,
            total: self.total,
            present: self.present,
            fetched: self.fetched,
            missed: self.missed,
            rate: if self.state.finished() { 0 } else { self.rate() },
            elapsed,
            ahead,
            error: self.error.clone(),
        }
    }

    fn rate(&self) -> u64 {
        let (Some(first), Some(last)) = (self.samples.front(), self.samples.back()) else { return 0 };
        // Over the window, counted up to now: a stall shows as a falling
        // rate, not the last good one.
        let secs = first.0.elapsed().as_secs_f64();
        if secs < 0.5 {
            return 0;
        }
        ((last.1 - first.1) as f64 / secs) as u64
    }

    fn sample(&mut self, now: Instant) {
        self.samples.push_back((now, self.fetched));
        while self.samples.len() > 2 && now - self.samples[1].0 >= RATE_WINDOW {
            self.samples.pop_front();
        }
    }

    /// The next chunk to fetch, if one is due: chunks that failed first.
    fn take(&mut self, now: Instant) -> Option<(u64, u64, u32)> {
        if self.pause_until.is_some_and(|t| now < t) {
            return None;
        }
        if let Some(c) = self.retry.pop_front() {
            return Some(c);
        }
        let (i, at) = self.next;
        let &(off, len) = self.ranges.get(i)?;
        let end = off + len;
        let at = at.max(off);
        // Chunks end on chunk boundaries, so neighbors stay aligned.
        let n = ((at / CHUNK + 1) * CHUNK).min(end) - at;
        self.next = if at + n >= end { (i + 1, 0) } else { (i, at + n) };
        Some((at, n, 0))
    }

    fn exhausted(&self) -> bool {
        self.next.0 >= self.ranges.len() && self.retry.is_empty()
    }
}

#[derive(Default)]
struct State {
    /// The running job first, then the queue.
    jobs: VecDeque<Job>,
    history: VecDeque<JobInfo>,
    next_id: u64,
    stop: bool,
    /// Holders of the keep switch and when their hold ends.
    keep: HashMap<u64, Instant>,
    /// The last look at the NAS and log, and how many chunks it allows.
    paced: Option<(Instant, u32, bool)>,
}

struct Inner {
    engine: Arc<Engine>,
    st: Mutex<State>,
    /// Workers wait here for chunks.
    work: Condvar,
    /// A job made progress or finished.
    changed: Condvar,
}

/// Runs prefetch jobs on one engine.
pub struct Prefetcher {
    inner: Arc<Inner>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Prefetcher {
    /// Starts the workers. They idle until a job comes.
    pub fn start(engine: Arc<Engine>) -> io::Result<Prefetcher> {
        let inner = Arc::new(Inner {
            engine,
            st: Mutex::new(State { next_id: 1, ..State::default() }),
            work: Condvar::new(),
            changed: Condvar::new(),
        });
        let p = Prefetcher { inner: inner.clone(), workers: Mutex::new(Vec::new()) };
        for i in 0..MAX_PARALLEL {
            let inner = inner.clone();
            let h = std::thread::Builder::new().name(format!("cachedisk-prefetch-{i}")).spawn(move || inner.worker());
            match h {
                Ok(h) => p.workers.lock().unwrap_or_else(|e| e.into_inner()).push(h),
                Err(e) => {
                    p.stop();
                    return Err(e);
                }
            }
        }
        Ok(p)
    }

    /// Queues a job for `ranges` of the virtual disk (byte offset, length;
    /// any order). They are widened to whole fetch units, sorted and
    /// merged. `parallel` is the most chunks in flight (1 to
    /// [`MAX_PARALLEL`]; 0 for the default). Returns its id and size.
    pub fn submit(&self, label: &str, ranges: &[(u64, u64)], parallel: u32) -> Result<(u64, u64), String> {
        let e = &self.inner.engine;
        let (size, unit) = (e.virtual_size(), e.fetch_unit());
        let mut r = Vec::with_capacity(ranges.len());
        for &(off, len) in ranges {
            if len == 0 {
                continue;
            }
            if off.checked_add(len).map_or(true, |end| end > size) {
                return Err(format!("the range of {len} bytes at {off} is not inside the disk ({size} bytes)"));
            }
            r.push((off / unit * unit, (off + len).div_ceil(unit) * unit));
        }
        r.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(r.len());
        for (s, end) in r {
            match merged.last_mut() {
                Some(last) if s <= last.1 => last.1 = last.1.max(end),
                _ => merged.push((s, end)),
            }
        }
        let ranges: Vec<(u64, u64)> = merged.into_iter().map(|(s, end)| (s, end.min(size) - s)).collect();
        let total = ranges.iter().map(|r| r.1).sum();
        let mut st = lock(&self.inner.st);
        if st.stop {
            return Err("the drive is stopping".into());
        }
        if st.jobs.len() >= MAX_JOBS {
            return Err(format!("{MAX_JOBS} jobs are queued already"));
        }
        let id = st.next_id;
        st.next_id += 1;
        let parallel = if parallel == 0 { DEFAULT_PARALLEL } else { parallel.min(MAX_PARALLEL) };
        let state = if st.jobs.is_empty() { JobState::Running } else { JobState::Queued };
        let label: String = label.chars().filter(|c| !c.is_control()).take(200).collect();
        let now = Instant::now();
        let mut job = Job {
            id,
            label,
            parallel,
            ranges,
            total,
            next: (0, 0),
            retry: VecDeque::new(),
            pause_until: None,
            in_flight: 0,
            present: 0,
            fetched: 0,
            missed: 0,
            state,
            cancel: false,
            fatal: false,
            started: (state == JobState::Running).then_some(now),
            ended: None,
            samples: VecDeque::new(),
            error: None,
        };
        job.sample(now);
        st.jobs.push_back(job);
        // An empty job is done at once.
        self.inner.settle(&mut st);
        drop(st);
        self.inner.work.notify_all();
        Ok((id, total))
    }

    /// Cancels a job, or every job (`None`). Returns how many it cancelled.
    pub fn cancel(&self, id: Option<u64>) -> usize {
        let mut st = lock(&self.inner.st);
        let mut n = 0;
        for j in st.jobs.iter_mut() {
            if id.map_or(true, |id| id == j.id) && !j.cancel {
                j.cancel = true;
                n += 1;
            }
        }
        self.inner.settle(&mut st);
        drop(st);
        self.inner.changed.notify_all();
        self.inner.work.notify_all();
        n
    }

    /// The running job, the queue, then finished jobs, newest first.
    pub fn jobs(&self) -> Vec<JobInfo> {
        let st = lock(&self.inner.st);
        let mut out: Vec<JobInfo> = st.jobs.iter().enumerate().map(|(i, j)| j.info(i)).collect();
        out.extend(st.history.iter().rev().cloned());
        out
    }

    pub fn job(&self, id: u64) -> Option<JobInfo> {
        let st = lock(&self.inner.st);
        Inner::find(&st, id)
    }

    /// Waits until job `id` finishes or `timeout` passes, and returns it
    /// as it is then (`None` if it is not known).
    pub fn wait(&self, id: u64, timeout: Duration) -> Option<JobInfo> {
        let until = Instant::now() + timeout;
        let mut st = lock(&self.inner.st);
        loop {
            let j = Inner::find(&st, id)?;
            let now = Instant::now();
            if j.state.finished() || now >= until {
                return Some(j);
            }
            st = self.inner.changed.wait_timeout(st, until - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Turns the engine's keep switch on for `holder` (until
    /// [`KEEP_MAX`] passes or it lets go), or lets go.
    pub fn hold_keep(&self, holder: u64, on: bool) {
        let mut st = lock(&self.inner.st);
        if on {
            st.keep.insert(holder, Instant::now() + KEEP_MAX);
        } else {
            st.keep.remove(&holder);
        }
        self.inner.engine.set_keep_reads(!st.keep.is_empty());
    }

    /// Ends holds of the keep switch that ran out. Call now and then.
    pub fn tick(&self) {
        let mut st = lock(&self.inner.st);
        let now = Instant::now();
        let before = st.keep.len();
        st.keep.retain(|_, until| *until > now);
        if st.keep.len() != before {
            self.inner.engine.set_keep_reads(!st.keep.is_empty());
        }
    }

    /// Cancels every job, lets go of the keep switch and waits for the
    /// workers to finish their chunks. Must run before the engine closes.
    pub fn stop(&self) {
        {
            let mut st = lock(&self.inner.st);
            st.stop = true;
            for j in st.jobs.iter_mut() {
                j.cancel = true;
                j.error.get_or_insert_with(|| "the drive stopped".into());
            }
            st.keep.clear();
            self.inner.engine.set_keep_reads(false);
        }
        self.inner.work.notify_all();
        let workers = std::mem::take(&mut *self.workers.lock().unwrap_or_else(|e| e.into_inner()));
        for h in workers {
            let _ = h.join();
        }
        let mut st = lock(&self.inner.st);
        self.inner.settle(&mut st);
        drop(st);
        self.inner.changed.notify_all();
    }
}

impl Drop for Prefetcher {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Inner {
    fn find(st: &State, id: u64) -> Option<JobInfo> {
        if let Some((i, j)) = st.jobs.iter().enumerate().find(|(_, j)| j.id == id) {
            return Some(j.info(i));
        }
        st.history.iter().find(|j| j.id == id).cloned()
    }

    /// Moves finished jobs to the history and starts the next one.
    fn settle(&self, st: &mut State) {
        let now = Instant::now();
        let mut i = 0;
        while i < st.jobs.len() {
            let j = &mut st.jobs[i];
            let over = j.in_flight == 0 && (j.cancel || (i == 0 && j.exhausted()));
            if !over {
                i += 1;
                continue;
            }
            let mut j = st.jobs.remove(i).expect("job");
            j.state = if j.fatal {
                JobState::Failed
            } else if j.cancel {
                JobState::Cancelled
            } else {
                JobState::Done
            };
            j.ended = Some(now);
            j.started.get_or_insert(now);
            st.history.push_back(j.info(0));
            while st.history.len() > HISTORY {
                st.history.pop_front();
            }
        }
        if let Some(j) = st.jobs.front_mut() {
            if j.state == JobState::Queued {
                j.state = JobState::Running;
                j.started = Some(now);
                j.samples.clear();
                j.sample(now);
            }
        }
        self.changed.notify_all();
    }

    /// How many chunks may be in flight now, and whether the link is up.
    fn allowance(&self, st: &mut State, now: Instant) -> (u32, bool) {
        let e = &self.engine;
        let (base, up) = match st.paced {
            Some((t, n, up)) if now - t < PACE_EVERY => (n, up),
            _ => {
                let up = e.link_status().state == LinkState::Up;
                let log = e.stats().log;
                let n = if !up || (log.size > 0 && log.used > log.size / 2) {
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
        let n = if base > 1 && e.nas_reads_in_flight() > 0 { 1 } else { base };
        (n, up)
    }

    fn worker(&self) {
        let mut st = lock(&self.st);
        loop {
            if st.stop {
                return;
            }
            let now = Instant::now();
            let (allowed, up) = self.allowance(&mut st, now);
            let mut wait = Duration::from_millis(250);
            let mut chunk = None;
            if let Some(j) = st.jobs.front_mut() {
                if !j.cancel && j.state != JobState::Queued {
                    let state = if up { JobState::Running } else { JobState::WaitingForNas };
                    if j.state != state {
                        j.state = state;
                        self.changed.notify_all();
                    }
                    if j.in_flight < allowed.min(j.parallel) {
                        chunk = j.take(now).map(|c| (j.id, c));
                        if let (None, Some(t)) = (chunk, j.pause_until) {
                            wait = t.saturating_duration_since(now).max(Duration::from_millis(10));
                        }
                    } else if allowed == 0 {
                        wait = PACE_EVERY;
                    } else {
                        wait = Duration::from_millis(20);
                    }
                }
            }
            let Some((id, (off, len, tries))) = chunk else {
                st = self.work.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner()).0;
                continue;
            };
            let j = st.jobs.front_mut().expect("job");
            j.in_flight += 1;
            drop(st);
            let r = self.engine.prefetch(off, len.min(MAX_PREFETCH));
            st = lock(&self.st);
            let now = Instant::now();
            let Some(j) = st.jobs.iter_mut().find(|j| j.id == id) else { continue };
            j.in_flight -= 1;
            match r {
                Ok(p) => {
                    j.present += p.present;
                    j.fetched += p.fetched;
                    j.missed += p.missed;
                    j.sample(now);
                }
                Err(e) => {
                    let nas_away = matches!(fault_of(&e), Some(Fault::NasWaiting | Fault::NasDown));
                    j.error = Some(e.to_string());
                    if e.kind() == io::ErrorKind::NotConnected || matches!(fault_of(&e), Some(Fault::CacheDevice)) {
                        // The engine is closing, or the cache device failed.
                        j.missed += len;
                        j.cancel = true;
                        j.fatal = e.kind() != io::ErrorKind::NotConnected;
                    } else if nas_away {
                        // Tried again once the link is back; tries are not
                        // used up meanwhile.
                        j.retry.push_back((off, len, tries));
                        st.paced = None;
                    } else if tries + 1 < TRIES {
                        // The NAS answered with an error, or its connection
                        // died unnoticed so far: pause the job a while.
                        j.retry.push_back((off, len, tries + 1));
                        j.pause_until = Some(now + RETRY_PAUSE);
                        st.paced = None;
                    } else {
                        j.missed += len;
                    }
                }
            }
            self.settle(&mut st);
            self.work.notify_all();
        }
    }
}
