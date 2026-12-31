//! The NAS link. Every NAS request goes through it.
//!
//! Requests run on a pool of threads with buffers of their own, and the
//! caller waits for the result with a deadline, so a NAS that stops
//! answering never holds a request longer than Windows allows. A request
//! past its deadline is abandoned: its thread finishes it whenever the
//! system completes it and drops the result.
//!
//! The link is up, down or fenced. A request that fails or times out takes
//! it down; requests then probe it (at most once per probe interval, and
//! not before every abandoned write has finished, so a late write never
//! lands on top of a newer one): a probe reads the volume header, through a
//! newly opened handle if the old one failed, and brings the link up again
//! if the header is the one this process wrote. A header that is not fences
//! the link: the volume was rolled back, reformatted or attached elsewhere,
//! and nothing is written to it again. See `docs/hardening.md`, section 1.

use crate::align::{AlignedBuf, BufPool};
use crate::engine::{warn_now, Names};
use crate::format::{next_image, parse_image, ImageHeader, ImageState, HEADER_SIZE, IMAGE_HEADER_OFFSETS};
use crate::storage::Storage;
use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::ops::Deref;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::{Builder, JoinHandle};
use std::time::{Duration, Instant};

/// The NAS volume, which can go away and come back.
pub trait NasDevice: Send + Sync {
    /// Called at start, and again when the open handle fails: the disk may come back under another
    /// number.
    fn open(&self) -> io::Result<Arc<dyn Storage>>;

    /// Names the network connection that carries the volume, and changes when that is made again, as
    /// after a NAS reboot. `None` when it cannot be told.
    fn connection(&self) -> Option<String> {
        None
    }
}

pub struct FixedNas(pub Arc<dyn Storage>);

impl NasDevice for FixedNas {
    fn open(&self) -> io::Result<Arc<dyn Storage>> {
        Ok(self.0.clone())
    }
}

/// What a failed request means for the initiator, when no device returned the error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The NAS may come back: retry later.
    NasWaiting,
    /// The NAS has been away for long, or must not be used: retrying soon will not help.
    NasDown,
    CacheDevice,
}

#[derive(Debug)]
struct FaultError {
    fault: Fault,
    msg: String,
}

impl fmt::Display for FaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for FaultError {}

pub fn fault_error(fault: Fault, msg: impl Into<String>) -> io::Error {
    let kind = match fault {
        Fault::NasWaiting => io::ErrorKind::TimedOut,
        Fault::NasDown => io::ErrorKind::NotConnected,
        Fault::CacheDevice => io::ErrorKind::Other,
    };
    io::Error::new(kind, FaultError { fault, msg: msg.into() })
}

pub fn fault_of(e: &io::Error) -> Option<Fault> {
    Some(e.get_ref()?.downcast_ref::<FaultError>()?.fault)
}

fn spawn_nas(f: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    Builder::new().name("cachedisk-nas".into()).spawn(f)
}

/// Runs `f` on a thread of its own, or inline when `wait` is zero; `None` if it did not finish in time.
pub(crate) fn with_deadline<R: Send + 'static>(wait: Duration, f: impl FnOnce() -> R + Send + 'static) -> Option<R> {
    if wait.is_zero() {
        return Some(f());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let run = move || {
        let _ = tx.send(f());
    };
    spawn_nas(run).ok()?;
    rx.recv_timeout(wait).ok()
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct LinkOptions {
    /// Deadline of the requests that are not writeback's. Zero runs every request on the caller's
    /// thread, without deadlines (tests).
    pub wait: Duration,
    pub writeback_wait: Duration,
    /// Once the link has been down this long, foreground requests fail at once.
    pub fail_fast: Duration,
    /// Least time between two probes.
    pub probe_interval: Duration,
    /// Time between two header checks while the link is up; zero starts no monitor.
    pub check_interval: Duration,
    pub write_back: bool,
    pub names: Names,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    /// Windows waits for it: waits for the link up to its deadline, and is tried again once if the NAS
    /// came back through a new handle or connection.
    Foreground,
    /// Never waits for the link.
    Writeback,
    /// May be skipped (TRIMs): fails at once when the link is not up, never probes it, and its errors do
    /// not take it down.
    Advisory,
    /// Reads ahead of use (prefetch): like `Advisory`, it fails at once when the link is not up, never probes
    /// it, and its errors do not take it down (the monitor's header checks notice a dead connection).
    Prefetch,
}

impl Class {
    fn skippable(self) -> bool {
        matches!(self, Class::Advisory | Class::Prefetch)
    }
}

/// When a request must be answered. The requests of one operation share one.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Due {
    pub class: Class,
    pub deadline: Instant,
    /// Fail unless this is still the link's up epoch: after an outage writeback must start again from
    /// the verified point before it sends more.
    pub epoch: Option<u64>,
}

impl Due {
    pub(crate) fn in_epoch(self, epoch: u64) -> Due {
        Due { epoch: Some(epoch), ..self }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LinkState {
    #[default]
    Up,
    Down,
    /// The volume is not the one this process attached: nothing is written to it again.
    Fenced,
}

#[derive(Clone, Debug, Default)]
pub struct LinkStatus {
    pub state: LinkState,
    pub duration: Duration,
    /// Why the link last went down or was fenced.
    pub reason: String,
    pub outages: u64,
    /// Requests past their deadline that are still running.
    pub abandoned: u64,
    /// Requests that outlived their deadline, in all.
    pub timeouts: u64,
    /// Times the connection was asked for, and the time that took.
    pub connection_checks: u64,
    pub connection_check_time: Duration,
}

struct State {
    /// Without `duration`, which `since` gives.
    status: LinkStatus,
    since: Instant,
    up_epoch: u64,
    /// Counts the new handles and connections that probes found.
    incarnation: u64,
    dev: Arc<dyn Storage>,
    abandoned_writes: u64,
    probing: bool,
    next_probe: Instant,
    conn: Option<String>,
    stop: bool,
}

impl State {
    fn enter(&mut self, state: LinkState) {
        self.status.state = state;
        self.since = Instant::now();
    }

    fn can_probe(&self) -> bool {
        self.status.state == LinkState::Down && !self.probing && self.abandoned_writes == 0
    }

    fn probe_due(&self) -> bool {
        self.can_probe() && Instant::now() >= self.next_probe
    }
}

/// The volume header as this process wrote it.
struct HeaderTrack {
    /// The newest one written successfully, and its copy.
    current: ImageHeader,
    copy: usize,
    /// The newest one a write was started for, which may have landed.
    attempt: ImageHeader,
    /// Sequence of the newest one known to be durable on the NAS.
    durable_seq: u64,
    /// A write failed: find out which copy is newest before the next one.
    resync: bool,
    /// What the volume must keep, in bytes.
    min_size: u64,
    sector: u32,
}

/// Whether `found` can be what this process left on the volume, which messages call `noun`.
fn verdict(found: &ImageHeader, t: &HeaderTrack, noun: &str) -> Result<(), String> {
    let (cur, seq) = (&t.current, found.sequence);
    let rolled_back = "(was the zvol rolled back to a snapshot, or restored?)";
    let changed = |ours: &ImageHeader| seq == ours.sequence && found != ours;
    let why = if found.image_uuid != cur.image_uuid {
        format!("the {noun} now holds another cachedisk volume ({})", found.image_uuid)
    } else if found.generation < cur.generation {
        format!(
            "the volume went back in time: its generation is {}, but this cache attached generation {} {rolled_back}",
            found.generation, cur.generation
        )
    } else if (found.generation, found.cache_uuid) != (cur.generation, cur.cache_uuid) {
        format!(
            "the volume was attached by cache {} since (generation {}, this cache attached {})",
            found.cache_uuid, found.generation, cur.generation
        )
    } else if seq < t.durable_seq {
        format!(
            "the volume went back in time: its header is write {seq} of this attach, but write {} was flushed \
             {rolled_back}",
            t.durable_seq
        )
    } else if seq > t.attempt.sequence {
        format!(
            "the volume header was written by something else (write {seq}, this process wrote up to {})",
            t.attempt.sequence
        )
    } else if changed(cur) || changed(&t.attempt) {
        format!("the volume header (write {seq}) was changed by something else")
    } else {
        return Ok(());
    };
    Err(why)
}

type Job = Box<dyn FnOnce() + Send>;

/// Threads that run NAS requests. One stuck in a request that never finishes only costs a thread.
struct Pool {
    q: Mutex<PoolQ>,
    work: Condvar,
}

#[derive(Default)]
struct PoolQ {
    jobs: VecDeque<Job>,
    idle: usize,
    threads: usize,
    stop: bool,
}

const POOL_MAX: usize = 96;
/// Idle threads beyond these exit after `POOL_IDLE`.
const POOL_KEEP: usize = 4;
const POOL_IDLE: Duration = Duration::from_secs(30);

impl Pool {
    fn submit(self: &Arc<Self>, job: Job) {
        let mut q = lock(&self.q);
        q.jobs.push_back(job);
        if q.idle < q.jobs.len() && q.threads < POOL_MAX {
            let me = self.clone();
            q.threads += spawn_nas(move || me.work()).is_ok() as usize;
        }
        drop(q);
        self.work.notify_one();
    }

    fn work(&self) {
        let mut q = lock(&self.q);
        loop {
            if let Some(job) = q.jobs.pop_front() {
                drop(q);
                job();
                q = lock(&self.q);
                continue;
            }
            if q.stop {
                break;
            }
            q.idle += 1;
            let (guard, waited) = self.work.wait_timeout(q, POOL_IDLE).unwrap_or_else(|e| e.into_inner());
            q = guard;
            q.idle -= 1;
            if waited.timed_out() && q.jobs.is_empty() && q.threads > POOL_KEEP {
                break;
            }
        }
        q.threads -= 1;
    }
}

/// A job on the pool, shared with the caller that waits for it.
enum Call<R> {
    Queued,
    Running,
    Done(R),
    /// The caller has the result or gave up.
    Left,
}

/// The NAS link of one engine; its requests are methods of [`Inner`].
pub(crate) struct NasLink {
    inner: Arc<Inner>,
    monitor: Mutex<Option<JoinHandle<()>>>,
}

pub(crate) struct Inner {
    device: Arc<dyn NasDevice>,
    opts: LinkOptions,
    st: Mutex<State>,
    /// The state changed, or an abandoned request finished.
    changed: Condvar,
    header: Mutex<HeaderTrack>,
    header_io: Mutex<()>,
    /// `None` runs requests inline.
    pool: Option<Arc<Pool>>,
    bufs: BufPool,
    probes: AtomicU64,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(p) = &self.pool {
            lock(&p.q).stop = true;
            p.work.notify_all();
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn secs(d: Duration) -> String {
    format!("{:.1} s", d.as_secs_f64())
}

impl NasLink {
    /// `dev` is the volume as `device` opened it, `header` its newest header and `copy` where that is.
    pub(crate) fn new(
        device: Arc<dyn NasDevice>,
        dev: Arc<dyn Storage>,
        header: ImageHeader,
        copy: usize,
        opts: LinkOptions,
    ) -> NasLink {
        let now = Instant::now();
        let track = HeaderTrack {
            min_size: header.data_offset + header.virtual_size,
            sector: dev.sector_size(),
            current: header.clone(),
            copy,
            attempt: header,
            durable_seq: 0,
            resync: false,
        };
        let state = State {
            status: LinkStatus::default(),
            since: now,
            up_epoch: 0,
            incarnation: 0,
            dev,
            abandoned_writes: 0,
            probing: false,
            next_probe: now,
            conn: None,
            stop: false,
        };
        let inner = Inner {
            device,
            opts,
            st: Mutex::new(state),
            changed: Condvar::new(),
            header: Mutex::new(track),
            header_io: Mutex::new(()),
            pool: (!opts.wait.is_zero()).then(|| Arc::new(Pool { q: Mutex::default(), work: Condvar::new() })),
            bufs: BufPool::new(32, 16 << 20),
            probes: AtomicU64::new(0),
        };
        let conn = inner.connection();
        inner.lock().conn = conn;
        NasLink { inner: Arc::new(inner), monitor: Mutex::new(None) }
    }

    /// Starts the thread that probes while the link is down and checks the header while it is up.
    pub(crate) fn start_monitor(&self) -> io::Result<()> {
        let mut thread = lock(&self.monitor);
        if thread.is_none() && !self.opts.check_interval.is_zero() {
            let link = Arc::downgrade(&self.inner);
            *thread = Some(Builder::new().name("cachedisk-link".into()).spawn(move || monitor(link))?);
        }
        Ok(())
    }

    pub(crate) fn stop_monitor(&self) {
        self.inner.lock().stop = true;
        self.changed.notify_all();
        if let Some(thread) = lock(&self.monitor).take() {
            let _ = thread.join();
        }
    }
}

impl Deref for NasLink {
    type Target = Arc<Inner>;
    fn deref(&self) -> &Arc<Inner> {
        &self.inner
    }
}

impl Drop for NasLink {
    fn drop(&mut self) {
        self.stop_monitor();
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.st)
    }

    fn wait_of(&self, class: Class) -> Duration {
        match class {
            Class::Writeback => self.opts.writeback_wait,
            _ => self.opts.wait,
        }
    }

    pub(crate) fn due(&self, class: Class) -> Due {
        Due { class, deadline: Instant::now() + self.wait_of(class), epoch: None }
    }

    /// A third longer than [`Inner::due`], for a flush, which waits for everything the NAS holds
    /// unflushed.
    pub(crate) fn due_flush(&self, class: Class) -> Due {
        let due = self.due(class);
        Due { deadline: due.deadline + self.wait_of(class) / 3, ..due }
    }

    pub(crate) fn state(&self) -> LinkState {
        self.lock().status.state
    }

    /// Counts the times the link came up again; see [`Due::epoch`].
    pub(crate) fn up_epoch(&self) -> u64 {
        self.lock().up_epoch
    }

    pub(crate) fn status(&self) -> LinkStatus {
        let st = self.lock();
        LinkStatus { duration: st.since.elapsed(), ..st.status.clone() }
    }

    pub(crate) fn read(self: &Arc<Self>, off: u64, buf: &mut [u8], due: Due) -> io::Result<()> {
        let b = self.read_buf(off, buf.len(), due)?;
        buf.copy_from_slice(&b);
        self.bufs.put(b);
        Ok(())
    }

    // Requests have buffers of their own, since an abandoned one outlives its caller's.
    fn read_buf(self: &Arc<Self>, off: u64, len: usize, due: Due) -> io::Result<AlignedBuf> {
        let me = self.clone();
        self.request(due, false, move |dev| {
            let mut b = me.bufs.take(len);
            dev.read_at(off, &mut b).map(|()| b)
        })
    }

    pub(crate) fn write(self: &Arc<Self>, off: u64, data: &[u8], due: Due) -> io::Result<()> {
        let mut b = self.bufs.take(data.len());
        b.copy_from_slice(data);
        let b = Arc::new(b);
        let sent = b.clone();
        self.request(due, true, move |dev| dev.write_at(off, &sent))?;
        if let Ok(b) = Arc::try_unwrap(b) {
            self.bufs.put(b);
        }
        Ok(())
    }

    /// A header written before is durable afterwards only if the connection did not change meanwhile;
    /// the caller then calls [`Inner::header_durable`].
    pub(crate) fn flush(self: &Arc<Self>, due: Due) -> io::Result<()> {
        self.request(due, false, |dev| dev.flush())
    }

    pub(crate) fn trim(self: &Arc<Self>, off: u64, len: u64, due: Due) -> io::Result<()> {
        self.request(due, true, move |dev| dev.trim(off, len))
    }

    /// The connection that carries the volume now, if it can be told within a few seconds.
    pub(crate) fn connection(&self) -> Option<String> {
        let t = Instant::now();
        let device = self.device.clone();
        let conn = self.run(self.probe_deadline(), None, move || device.connection()).flatten();
        let mut st = self.lock();
        st.status.connection_checks += 1;
        st.status.connection_check_time += t.elapsed();
        conn
    }

    pub(crate) fn header_durable(&self, seq: u64) {
        let mut t = lock(&self.header);
        t.durable_seq = t.durable_seq.max(seq);
    }

    /// Writes the header that follows the newest one after `change`, into the other copy. It is durable
    /// after the next flush.
    pub(crate) fn write_header(
        self: &Arc<Self>,
        change: impl FnOnce(&mut ImageHeader),
        due: Due,
    ) -> io::Result<ImageHeader> {
        let _io = lock(&self.header_io);
        if lock(&self.header).resync {
            let (current, copy) = self.checked_header(due)?;
            let mut t = lock(&self.header);
            t.current = current;
            t.copy = copy;
            t.resync = false;
        }
        let t = lock(&self.header);
        let (current, other, attempted) = (t.current.clone(), 1 - t.copy.min(1), t.attempt.sequence);
        drop(t);
        let mut next = next_image(&current, change);
        next.sequence = next.sequence.max(attempted + 1);
        lock(&self.header).attempt = next.clone();
        let written = self.write(IMAGE_HEADER_OFFSETS[other], &next.encode(), due);
        let mut t = lock(&self.header);
        t.resync = written.is_err(); // it may have landed all the same
        written?;
        t.current = next.clone();
        t.copy = other;
        Ok(next)
    }

    /// Fences the link if the header on the volume is not the one this process wrote.
    pub(crate) fn check_header(self: &Arc<Self>, due: Due) -> io::Result<()> {
        let _io = lock(&self.header_io);
        self.checked_header(due).map(|_| ())
    }

    /// The newest header on the volume, which is ours, and its copy.
    fn checked_header(self: &Arc<Self>, due: Due) -> io::Result<(ImageHeader, usize)> {
        let found = newest_header(|off| self.read_buf(off, HEADER_SIZE, due))?;
        let ours = verdict(&found.0, &lock(&self.header), self.opts.names.noun);
        ours.map_err(|why| fault_error(Fault::NasDown, self.fence(&why)))?;
        Ok(found)
    }

    /// Runs `op` when the link admits its class, and takes the link down if it fails or times out.
    /// `changes` says that it writes. A foreground request that failed waits for a probe: if that finds
    /// the link as it was, the error was the request's own.
    fn request<R: Send + 'static>(
        self: &Arc<Self>,
        due: Due,
        changes: bool,
        op: impl Fn(&dyn Storage) -> io::Result<R> + Send + Sync + 'static,
    ) -> io::Result<R> {
        let place = self.opts.names.place;
        let op = Arc::new(op);
        let mut retried = false;
        loop {
            let (dev, incarnation) = self.admit(due)?;
            let op = op.clone();
            let Some(result) = self.run(due.deadline, Some((self, changes)), move || op(&*dev)) else {
                self.lock().status.timeouts += 1;
                let msg = format!("the {place} did not answer within {}", secs(self.wait_of(due.class)));
                self.go_down(msg.clone());
                return Err(fault_error(Fault::NasWaiting, msg));
            };
            let e = match result {
                Err(e) if !due.class.skippable() => e,
                result => return result,
            };
            self.go_down(format!("a {place} request failed: {e}"));
            if due.class != Class::Foreground || retried || self.admit(due)?.1 == incarnation {
                return Err(e);
            }
            retried = true;
        }
    }

    /// Waits until the link is up, as the class allows; returns its handle and incarnation.
    fn admit(&self, due: Due) -> io::Result<(Arc<dyn Storage>, u64)> {
        let names = &self.opts.names;
        let waiting = |msg| Err(fault_error(Fault::NasWaiting, msg));
        let down = |msg| Err(fault_error(Fault::NasDown, msg));
        let foreground = due.class == Class::Foreground;
        let mut probed = false;
        let mut st = self.lock();
        loop {
            match st.status.state {
                LinkState::Up if due.epoch.is_some_and(|e| e != st.up_epoch) => {
                    return waiting(format!(
                        "the {} was unreachable since writeback last started from its verified point",
                        names.place
                    ))
                }
                LinkState::Up => return Ok((st.dev.clone(), st.incarnation)),
                LinkState::Fenced => return down(format!("the {} is not used: {}", names.noun, st.status.reason)),
                LinkState::Down => {}
            }
            let down_for = st.since.elapsed();
            if foreground && down_for >= self.opts.fail_fast {
                let down_for = secs(down_for);
                return down(format!("the {} has not answered for {down_for}: {}", names.place, st.status.reason));
            }
            // Without a pool nothing waits, so one probe has to do.
            if !due.class.skippable() && (self.pool.is_some() || !probed) && st.probe_due() {
                drop(st);
                self.probe();
                probed = true;
                st = self.lock();
                continue;
            }
            let now = Instant::now();
            if !foreground || self.pool.is_none() || now >= due.deadline {
                return waiting(format!("the {} is not reachable: {}", names.place, st.status.reason));
            }
            let until = if st.can_probe() { st.next_probe.min(due.deadline) } else { due.deadline };
            let wait = until.saturating_duration_since(now).max(Duration::from_millis(1));
            st = self.changed.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Runs `f` on the pool, or inline without one; `None` if it did not finish by `deadline`. It then
    /// never starts if it had not yet; if it had, it counts as abandoned until it finishes when `track`
    /// gives the link and whether `f` writes.
    fn run<R: Send + 'static>(
        &self,
        deadline: Instant,
        track: Option<(&Arc<Inner>, bool)>,
        f: impl FnOnce() -> R + Send + 'static,
    ) -> Option<R> {
        let Some(pool) = &self.pool else { return Some(f()) };
        let call = Arc::new((Mutex::new(Call::Queued), Condvar::new()));
        let (shared, tracked) = (call.clone(), track.map(|(link, writes)| (link.clone(), writes)));
        pool.submit(Box::new(move || {
            let (call, done) = &*shared;
            {
                let mut c = lock(call);
                if matches!(*c, Call::Left) {
                    return;
                }
                *c = Call::Running;
            }
            let r = f();
            let mut c = lock(call);
            if !matches!(*c, Call::Left) {
                *c = Call::Done(r);
                drop(c);
                done.notify_all();
                return;
            }
            drop(c);
            if let Some((link, writes)) = tracked {
                let mut st = link.lock();
                st.status.abandoned -= 1;
                st.abandoned_writes -= writes as u64;
                drop(st);
                link.changed.notify_all();
            }
        }));
        let (call, done) = &*call;
        let left = deadline.saturating_duration_since(Instant::now());
        let waited = done.wait_timeout_while(lock(call), left, |c| !matches!(c, Call::Done(_)));
        let mut c = waited.unwrap_or_else(|e| e.into_inner()).0;
        match std::mem::replace(&mut *c, Call::Left) {
            Call::Done(r) => return Some(r),
            // Counted under the call's lock, so that its thread cannot report it finished first.
            Call::Running => {
                if let Some((_, writes)) = track {
                    let mut st = self.lock();
                    st.status.abandoned += 1;
                    st.abandoned_writes += writes as u64;
                }
            }
            _ => {}
        }
        None
    }

    fn go_down(&self, reason: String) {
        let mut st = self.lock();
        if st.status.state == LinkState::Up {
            st.enter(LinkState::Down);
            st.status.outages += 1;
            st.next_probe = st.since;
            warn_now(&format!("{} link down: {reason}", self.opts.names.place));
            st.status.reason = reason;
        }
        drop(st);
        self.changed.notify_all();
    }

    /// Nothing is written to the volume again. Returns `why`.
    pub(crate) fn fence(&self, why: &str) -> String {
        let mut st = self.lock();
        if st.status.state != LinkState::Fenced {
            st.enter(LinkState::Fenced);
            warn_now(&format!(
                "the NAS volume is no longer used (fenced): {why}. Writes stay in the cache's write log until \
                 cachedisk is restarted"
            ));
            st.status.reason = why.into();
        }
        drop(st);
        self.changed.notify_all();
        why.into()
    }

    pub(crate) fn probe_if_due(&self) -> LinkState {
        let st = self.lock();
        if !st.probe_due() {
            return st.status.state;
        }
        drop(st);
        self.probe()
    }

    fn probe_deadline(&self) -> Instant {
        Instant::now() + self.opts.wait.min(Duration::from_secs(5))
    }

    /// One attempt to bring the link up; returns the state afterwards.
    fn probe(&self) -> LinkState {
        let mut st = self.lock();
        if !st.can_probe() {
            return st.status.state;
        }
        st.probing = true;
        let dev = st.dev.clone();
        drop(st);
        self.probes.fetch_add(1, Relaxed);
        let result = self.probe_with(dev).map(|(dev, reopened)| (dev, reopened, self.connection()));
        let mut st = self.lock();
        st.probing = false;
        st.next_probe = Instant::now() + self.opts.probe_interval;
        match result {
            _ if st.status.state != LinkState::Down => {}
            Err(why) => st.status.reason = why,
            Ok((dev, reopened, conn)) => {
                let reconnected = self.note_connection(&mut st, conn);
                st.incarnation += (reopened || reconnected) as u64;
                st.dev = dev;
                st.up_epoch += 1;
                let names = &self.opts.names;
                let how = if reopened { format!(" (the {} was opened again)", names.noun) } else { String::new() };
                warn_now(&format!("{} link up again after {}{how}", names.place, secs(st.since.elapsed())));
                st.enter(LinkState::Up);
            }
        }
        let state = st.status.state;
        drop(st);
        self.changed.notify_all();
        state
    }

    /// Reads and checks the header; returns the handle to use and whether it is a new one, or why the
    /// link stays down. The disk is opened again only if the handle fails: if it times out the NAS is
    /// not answering, and a new handle would reach it the same way.
    fn probe_with(&self, dev: Arc<dyn Storage>) -> Result<(Arc<dyn Storage>, bool), String> {
        let names = &self.opts.names;
        let deadline = self.probe_deadline();
        let read = |dev: &Arc<dyn Storage>| {
            newest_header(|off| {
                let dev = dev.clone();
                let read = move || {
                    let mut b = AlignedBuf::zeroed(HEADER_SIZE);
                    dev.read_at(off, &mut b).map(|()| b)
                };
                self.run(deadline, None, read).unwrap_or_else(|| {
                    self.lock().status.timeouts += 1;
                    Err(io::Error::new(io::ErrorKind::TimedOut, "the NAS did not answer"))
                })
            })
        };
        let (found, dev, reopened) = match read(&dev) {
            Ok(found) => (Ok(found), dev, false),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                return Err(format!("the {} did not answer a read of the volume header", names.place))
            }
            Err(_) => {
                let device = self.device.clone();
                let new = self
                    .run(deadline, None, move || device.open())
                    .ok_or_else(|| format!("opening the {} again did not finish in time", names.noun))?
                    .map_err(|e| format!("cannot open the {} again: {e}", names.noun))?;
                (read(&new), new, true)
            }
        };
        let (found, _) = found.map_err(|e| format!("cannot read the volume header: {e}"))?;
        let (size, sector) = (dev.size(), dev.sector_size());
        let t = lock(&self.header);
        let ours = if sector != t.sector || size < t.min_size {
            Err(format!(
                "the NAS disk came back with {size} bytes of {sector}-byte sectors; the volume needs {} bytes of \
                 {}-byte sectors",
                t.min_size, t.sector
            ))
        } else {
            verdict(&found, &t, names.noun)
        };
        drop(t);
        ours.map_err(|why| self.fence(&why))?;
        Ok((dev, reopened))
    }

    /// Records the connection; true if it changed. One that cannot be told keeps the last one and counts
    /// as changed, so that a failed request is tried once more.
    fn note_connection(&self, st: &mut State, now: Option<String>) -> bool {
        let Some(now) = now else { return st.conn.is_some() };
        let Some(before) = st.conn.replace(now.clone()).filter(|b| *b != now) else { return false };
        // With write-back, the header check notices what a restart of the NAS lost.
        if !self.opts.write_back {
            warn_now(&format!(
                "the NAS connection was made again ({before} -> {now}): writes the NAS had not yet flushed may be \
                 lost if the NAS restarted"
            ));
        }
        true
    }
}

/// The newest of the two header copies that `read` gets by offset, and which it is.
fn newest_header(mut read: impl FnMut(u64) -> io::Result<AlignedBuf>) -> io::Result<(ImageHeader, usize)> {
    let (a, b) = (read(IMAGE_HEADER_OFFSETS[0])?, read(IMAGE_HEADER_OFFSETS[1])?);
    match parse_image([&a, &b])? {
        ImageState::Formatted { header, copy } => Ok((header, copy)),
        ImageState::Blank => Err(io::Error::new(io::ErrorKind::InvalidData, "the volume header is blank")),
    }
}

/// Holds the link only while it works, so that dropping the link ends it.
fn monitor(link: Weak<Inner>) {
    let mut last_check = Instant::now();
    while let Some(link) = link.upgrade() {
        let st = link.lock();
        let (state, stop) = (st.status.state, st.stop);
        drop(st);
        if stop {
            return;
        }
        if state == LinkState::Down {
            link.probe_if_due();
        }
        if state == LinkState::Up && last_check.elapsed() >= link.opts.check_interval {
            last_check = Instant::now();
            let due = Due { deadline: last_check + link.opts.wait, ..link.due(Class::Writeback) };
            let _ = link.check_header(due);
            let conn = link.connection();
            link.note_connection(&mut link.lock(), conn);
        }
        drop(link);
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{ImageHeader, FORMAT_VERSION, IMAGE_DATA_OFFSET};
    use crate::storage::MemStorage;
    use crate::Uuid;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    const MS: Duration = Duration::from_millis(1);

    fn header() -> ImageHeader {
        ImageHeader {
            version: FORMAT_VERSION,
            flags: 0,
            generation: 3,
            image_uuid: Uuid::from_random([1; 16]),
            cache_uuid: Uuid::from_random([2; 16]),
            virtual_size: 4 << 20,
            data_offset: IMAGE_DATA_OFFSET,
            logical_block: 512,
            physical_block: 4096,
            created: 0,
            attached: 0,
            sequence: 1,
            marker: 0,
            label: "t".into(),
        }
    }

    /// A NAS volume whose requests can be held until released, can fail,
    /// and records the writes that reached it, in order.
    struct Nas {
        mem: MemStorage,
        hold: Mutex<bool>,
        released: Condvar,
        fail: AtomicBool,
        fail_once: AtomicBool,
        bad: Mutex<Option<(u64, u64)>>,
        writes: Mutex<Vec<(u64, u8)>>,
        running: AtomicUsize,
    }

    impl Nas {
        fn new() -> Arc<Nas> {
            let mem = MemStorage::new(IMAGE_DATA_OFFSET + (4 << 20), 512);
            mem.write_at(0, &header().encode()).unwrap();
            Arc::new(Nas {
                mem,
                hold: Mutex::new(false),
                released: Condvar::new(),
                fail: AtomicBool::new(false),
                fail_once: AtomicBool::new(false),
                bad: Mutex::new(None),
                writes: Mutex::new(Vec::new()),
                running: AtomicUsize::new(0),
            })
        }

        fn hold(&self, on: bool) {
            *lock(&self.hold) = on;
            self.released.notify_all();
        }

        fn gate(&self, off: u64, len: usize) -> io::Result<()> {
            self.running.fetch_add(1, Relaxed);
            let mut h = lock(&self.hold);
            while *h {
                h = self.released.wait(h).unwrap();
            }
            drop(h);
            self.running.fetch_sub(1, Relaxed);
            if self.fail.load(Relaxed) {
                return Err(io::Error::other("the device is gone"));
            }
            if self.fail_once.swap(false, Relaxed) {
                return Err(io::Error::other("the connection was reset"));
            }
            if lock(&self.bad).is_some_and(|(s, e)| off < e && off + len as u64 > s) {
                return Err(io::Error::other("bad block"));
            }
            Ok(())
        }
    }

    impl Storage for Nas {
        fn size(&self) -> u64 {
            self.mem.size()
        }
        fn sector_size(&self) -> u32 {
            512
        }
        fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
            self.gate(off, buf.len())?;
            self.mem.read_at(off, buf)
        }
        fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
            self.gate(off, buf.len())?;
            lock(&self.writes).push((off, buf[0]));
            self.mem.write_at(off, buf)
        }
        fn flush(&self) -> io::Result<()> {
            self.gate(0, 0)
        }
    }

    /// Opens `handles` in turn (the last one again once they run out).
    struct Device {
        handles: Mutex<Vec<Arc<Nas>>>,
        opens: AtomicUsize,
        conn: Mutex<Option<String>>,
    }

    impl NasDevice for Device {
        fn open(&self) -> io::Result<Arc<dyn Storage>> {
            self.opens.fetch_add(1, Relaxed);
            let mut h = lock(&self.handles);
            let n = if h.len() > 1 { h.remove(0) } else { h[0].clone() };
            Ok(n)
        }
        fn connection(&self) -> Option<String> {
            lock(&self.conn).clone()
        }
    }

    fn opts() -> LinkOptions {
        LinkOptions {
            wait: 150 * MS,
            writeback_wait: 150 * MS,
            fail_fast: Duration::from_secs(60),
            probe_interval: 10 * MS,
            check_interval: Duration::ZERO,
            write_back: true,
            names: Names::default(),
        }
    }

    fn link_over(handles: Vec<Arc<Nas>>, opts: LinkOptions) -> (NasLink, Arc<Device>) {
        let device =
            Arc::new(Device { handles: Mutex::new(handles), opens: AtomicUsize::new(0), conn: Mutex::new(None) });
        let dev = device.open().unwrap();
        (NasLink::new(device.clone(), dev, header(), 0, opts), device)
    }

    fn fault(r: io::Result<()>) -> Option<Fault> {
        r.err().and_then(|e| fault_of(&e))
    }

    #[test]
    fn a_request_past_its_deadline_fails_with_not_ready_and_takes_the_link_down() {
        let nas = Nas::new();
        let (link, _) = link_over(vec![nas.clone()], opts());
        nas.hold(true);
        let t0 = Instant::now();
        let mut b = vec![0u8; 4096];
        assert_eq!(fault(link.read(IMAGE_DATA_OFFSET, &mut b, link.due(Class::Foreground))), Some(Fault::NasWaiting));
        assert!(t0.elapsed() >= 150 * MS && t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        let st = link.status();
        assert_eq!((st.state, st.abandoned, st.timeouts), (LinkState::Down, 1, 1));
        nas.hold(false);
        // The next request probes and finds the NAS back.
        link.read(IMAGE_DATA_OFFSET, &mut b, link.due(Class::Foreground)).unwrap();
        assert_eq!(link.state(), LinkState::Up);
        assert_eq!(link.up_epoch(), 1);
        let deadline = Instant::now() + Duration::from_secs(2);
        while link.status().abandoned > 0 && Instant::now() < deadline {
            std::thread::sleep(MS);
        }
        assert_eq!(link.status().abandoned, 0);
    }

    #[test]
    fn no_write_reaches_the_nas_before_an_abandoned_one_has_finished() {
        let nas = Nas::new();
        let (link, _) = link_over(vec![nas.clone()], opts());
        let at = IMAGE_DATA_OFFSET;
        nas.hold(true);
        assert_eq!(fault(link.write(at, &[1u8; 4096], link.due(Class::Writeback))), Some(Fault::NasWaiting));
        assert_eq!(link.status().abandoned, 1);
        // A newer write to the same place waits instead of overtaking it,
        // and gives up at its deadline without having been sent.
        assert_eq!(fault(link.write(at, &[2u8; 4096], link.due(Class::Foreground))), Some(Fault::NasWaiting));
        assert_eq!(nas.running.load(Relaxed), 1, "only the abandoned write is at the NAS");
        nas.hold(false);
        link.write(at, &[3u8; 4096], link.due(Class::Foreground)).unwrap();
        assert_eq!(*lock(&nas.writes), vec![(at, 1), (at, 3)]);
    }

    #[test]
    fn a_failed_request_is_tried_again_through_the_disk_opened_anew() {
        let (old, new) = (Nas::new(), Nas::new());
        new.mem.write_at(IMAGE_DATA_OFFSET, &[7u8; 4096]).unwrap();
        old.fail.store(true, Relaxed);
        let (link, device) = link_over(vec![old, new], opts());
        let mut b = vec![0u8; 4096];
        link.read(IMAGE_DATA_OFFSET, &mut b, link.due(Class::Foreground)).unwrap();
        assert_eq!(b, vec![7u8; 4096]);
        assert_eq!(device.opens.load(Relaxed), 2);
        let st = link.status();
        assert_eq!((st.state, st.outages), (LinkState::Up, 1));
    }

    #[test]
    fn an_error_of_the_request_itself_is_returned_and_the_link_comes_back() {
        let nas = Nas::new();
        *lock(&nas.bad) = Some((IMAGE_DATA_OFFSET, IMAGE_DATA_OFFSET + 4096));
        let (link, device) = link_over(vec![nas.clone()], opts());
        let mut b = vec![0u8; 4096];
        let e = link.read(IMAGE_DATA_OFFSET, &mut b, link.due(Class::Foreground)).unwrap_err();
        assert!(fault_of(&e).is_none() && e.to_string().contains("bad block"), "{e}");
        assert_eq!(link.state(), LinkState::Up);
        assert_eq!(device.opens.load(Relaxed), 1, "the same disk serves on");
        link.read(IMAGE_DATA_OFFSET + 4096, &mut b, link.due(Class::Foreground)).unwrap();
    }

    #[test]
    fn prefetch_reads_never_wait_for_probe_or_take_down_the_link() {
        let nas = Nas::new();
        *lock(&nas.bad) = Some((IMAGE_DATA_OFFSET, IMAGE_DATA_OFFSET + 4096));
        let (link, device) = link_over(vec![nas.clone()], opts());
        let mut b = vec![0u8; 4096];
        // A failed prefetch read leaves the link up and the disk as it was.
        let e = link.read(IMAGE_DATA_OFFSET, &mut b, link.due(Class::Prefetch)).unwrap_err();
        assert!(fault_of(&e).is_none() && e.to_string().contains("bad block"), "{e}");
        nas.fail.store(true, Relaxed);
        assert!(link.read(IMAGE_DATA_OFFSET + 4096, &mut b, link.due(Class::Prefetch)).is_err());
        assert_eq!((link.state(), link.status().outages), (LinkState::Up, 0));
        // Once the link is down, prefetch fails at once and does not probe.
        assert!(link.read(IMAGE_DATA_OFFSET + 4096, &mut b, link.due(Class::Foreground)).is_err());
        assert_eq!(link.state(), LinkState::Down);
        nas.fail.store(false, Relaxed);
        let (opens, probes) = (device.opens.load(Relaxed), link.inner.probes.load(Relaxed));
        std::thread::sleep(20 * MS);
        let t0 = Instant::now();
        let e = link.read(IMAGE_DATA_OFFSET + 4096, &mut b, link.due(Class::Prefetch)).unwrap_err();
        assert_eq!(fault_of(&e), Some(Fault::NasWaiting));
        assert!(t0.elapsed() < 50 * MS);
        assert_eq!((device.opens.load(Relaxed), link.inner.probes.load(Relaxed)), (opens, probes));
        // A foreground request brings it back; prefetch reads then work.
        link.read(IMAGE_DATA_OFFSET + 4096, &mut b, link.due(Class::Foreground)).unwrap();
        link.read(IMAGE_DATA_OFFSET + 4096, &mut b, link.due(Class::Prefetch)).unwrap();
    }

    #[test]
    fn requests_fail_at_once_once_the_nas_has_been_away_long() {
        let nas = Nas::new();
        nas.fail.store(true, Relaxed);
        let (link, _) = link_over(vec![nas.clone()], LinkOptions { fail_fast: 300 * MS, ..opts() });
        let mut b = vec![0u8; 512];
        assert_eq!(fault(link.read(IMAGE_DATA_OFFSET, &mut b, link.due(Class::Foreground))), Some(Fault::NasWaiting));
        std::thread::sleep(350 * MS);
        let t0 = Instant::now();
        assert_eq!(fault(link.read(IMAGE_DATA_OFFSET, &mut b, link.due(Class::Foreground))), Some(Fault::NasDown));
        assert!(t0.elapsed() < 50 * MS);
        // Writeback and TRIMs never wait for the link.
        let t0 = Instant::now();
        assert_eq!(fault(link.trim(IMAGE_DATA_OFFSET, 512, link.due(Class::Advisory))), Some(Fault::NasWaiting));
        assert!(t0.elapsed() < 50 * MS);
    }

    #[test]
    fn writeback_requests_fail_after_the_link_went_down_and_came_back() {
        let nas = Nas::new();
        let (link, _) = link_over(vec![nas.clone()], opts());
        let epoch = link.up_epoch();
        nas.fail.store(true, Relaxed);
        assert!(link.write(IMAGE_DATA_OFFSET, &[1u8; 512], link.due(Class::Writeback)).is_err());
        nas.fail.store(false, Relaxed);
        std::thread::sleep(20 * MS);
        let mut b = vec![0u8; 512];
        link.read(IMAGE_DATA_OFFSET, &mut b, link.due(Class::Foreground)).unwrap();
        assert_ne!(link.up_epoch(), epoch);
        let due = link.due(Class::Writeback).in_epoch(epoch);
        assert_eq!(fault(link.write(IMAGE_DATA_OFFSET, &[2u8; 512], due)), Some(Fault::NasWaiting));
        let due = link.due(Class::Writeback).in_epoch(link.up_epoch());
        link.write(IMAGE_DATA_OFFSET, &[3u8; 512], due).unwrap();
    }

    #[test]
    fn a_failed_request_is_tried_again_if_the_nas_connection_changed() {
        let nas = Nas::new();
        let device = Arc::new(Device {
            handles: Mutex::new(vec![nas.clone()]),
            opens: AtomicUsize::new(0),
            conn: Mutex::new(Some("session 1".into())),
        });
        let dev = device.open().unwrap();
        let link = NasLink::new(device.clone(), dev, header(), 0, opts());
        let mut b = AlignedBuf::zeroed(4096);
        // The same connection: the error was the request's own.
        nas.fail_once.store(true, Relaxed);
        let e = link.read(IMAGE_DATA_OFFSET, &mut b, link.due(Class::Foreground)).unwrap_err();
        assert!(e.to_string().contains("reset"), "{e}");
        // A new connection (the NAS came back): tried once more, through
        // the same handle.
        nas.fail_once.store(true, Relaxed);
        *lock(&device.conn) = Some("session 2".into());
        link.read(IMAGE_DATA_OFFSET, &mut b, link.due(Class::Foreground)).unwrap();
        assert_eq!(link.state(), LinkState::Up);
        assert_eq!(device.opens.load(Relaxed), 1);
        assert_eq!(link.status().outages, 2);
    }

    #[test]
    fn a_fenced_link_writes_nothing_and_never_comes_back() {
        let nas = Nas::new();
        let (link, _) = link_over(vec![nas.clone()], opts());
        link.fence("the volume was rolled back");
        let b = AlignedBuf::zeroed(4096);
        let mut r = AlignedBuf::zeroed(4096);
        for class in [Class::Foreground, Class::Writeback, Class::Advisory] {
            assert_eq!(fault(link.write(IMAGE_DATA_OFFSET, &b, link.due(class))), Some(Fault::NasDown));
            assert_eq!(fault(link.flush(link.due(class))), Some(Fault::NasDown));
            assert_eq!(fault(link.read(IMAGE_DATA_OFFSET, &mut r, link.due(class))), Some(Fault::NasDown));
        }
        assert_eq!(fault(link.trim(IMAGE_DATA_OFFSET, 4096, link.due(Class::Advisory))), Some(Fault::NasDown));
        assert_eq!(link.probe_if_due(), LinkState::Fenced);
        assert!(lock(&nas.writes).is_empty());
        let s = link.status();
        assert_eq!(s.state, LinkState::Fenced);
        assert!(s.reason.contains("rolled back"), "{}", s.reason);
    }

    #[test]
    fn a_header_written_by_another_cache_or_older_than_ours_fences_the_link() {
        let nas = Nas::new();
        let (link, _) = link_over(vec![nas.clone()], opts());
        let due = || link.due(Class::Foreground);
        let h = link.write_header(|h| h.marker = 10, due()).unwrap();
        assert_eq!((h.sequence, h.marker), (2, 10));
        link.flush(due()).unwrap();
        link.header_durable(h.sequence);
        link.check_header(due()).unwrap();
        let h2 = link.write_header(|h| h.marker = 20, due()).unwrap();
        link.check_header(due()).unwrap();
        // The NAS loses the unflushed header write: still ours.
        nas.mem.write_at(0, &h.encode()).unwrap();
        nas.mem.write_at(64 << 10, &h.encode()).unwrap();
        link.check_header(due()).unwrap();
        // An older header than the last durable one: rolled back.
        let mut old = h.clone();
        old.sequence = 1;
        nas.mem.write_at(0, &old.encode()).unwrap();
        nas.mem.write_at(64 << 10, &old.encode()).unwrap();
        let e = link.check_header(due()).unwrap_err();
        assert_eq!(fault_of(&e), Some(Fault::NasDown));
        assert!(e.to_string().contains("back in time"), "{e}");
        assert_eq!(link.state(), LinkState::Fenced);
        let mut b = vec![0u8; 512];
        assert_eq!(fault(link.read(IMAGE_DATA_OFFSET, &mut b, due())), Some(Fault::NasDown));
        assert_eq!(link.probe_if_due(), LinkState::Fenced);
        let _ = h2;
    }

    #[test]
    fn header_verdicts() {
        let cur = header();
        let mut t = HeaderTrack {
            current: cur.clone(),
            copy: 0,
            attempt: cur.clone(),
            durable_seq: 1,
            resync: false,
            min_size: 0,
            sector: 512,
        };
        assert!(verdict(&cur, &t, "NAS volume").is_ok());
        let mut other = cur.clone();
        other.cache_uuid = Uuid::from_random([5; 16]);
        assert!(verdict(&other, &t, "NAS volume").unwrap_err().contains("attached by cache"));
        let mut newer = cur.clone();
        newer.generation += 1;
        assert!(verdict(&newer, &t, "NAS volume").unwrap_err().contains("attached by cache"));
        let mut older = cur.clone();
        older.generation -= 1;
        assert!(verdict(&older, &t, "NAS volume").unwrap_err().contains("back in time"));
        let mut ahead = cur.clone();
        ahead.sequence += 1;
        assert!(verdict(&ahead, &t, "NAS volume").unwrap_err().contains("something else"));
        // A write was started for sequence 2 and may have landed.
        t.attempt.sequence = 2;
        t.attempt.marker = 9;
        let mut landed = cur.clone();
        landed.sequence = 2;
        landed.marker = 9;
        assert!(verdict(&landed, &t, "NAS volume").is_ok());
        landed.marker = 8;
        assert!(verdict(&landed, &t, "NAS volume").unwrap_err().contains("changed by something else"));
        let mut gone = cur.clone();
        gone.image_uuid = Uuid::from_random([6; 16]);
        assert!(verdict(&gone, &t, "NAS volume")
            .unwrap_err()
            .contains("the NAS volume now holds another cachedisk volume"));
        assert!(verdict(&gone, &t, "disk partition").unwrap_err().starts_with("the disk partition now holds another"));
    }
}
