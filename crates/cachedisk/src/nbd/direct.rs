//! Direct reads: a read that the read cache holds entirely is read from the
//! cache file through an io_uring, started by the connection's own thread
//! as it takes the request, and answered by the connection's completion
//! thread, with no worker in between (the iSCSI target's direct reads, for
//! the kernel's NBD driver). The pieces of a large read are read at the
//! same time. Any other read goes to the read workers, as does one past
//! `direct_reads_max` in flight on the connection, and one whose cache read
//! fails: the engine then drops those blocks from the cache, and the worker
//! reads them from the NAS.

use super::server::{reply_head, Request, Shared, CMD_READ};
use crate::outbox::{self, Reply};
use cachedisk_engine::align::AlignedBuf;
use cachedisk_engine::{Engine, HitEnd, HitPiece, HitPlan};
use iscsi_target::aio::{Aio, Done};
use std::cell::RefCell;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// How long the completion thread sleeps at most between looks at whether
/// it should stop (a stop wakes it at once anyway).
const IDLE_WAIT: Duration = Duration::from_millis(500);

/// One connection's direct reads.
pub(super) struct Direct {
    aio: Aio,
    /// The most direct reads in flight at once; 0: no limit.
    max: usize,
    /// Direct reads started and not yet ended.
    jobs: AtomicUsize,
    /// The connection's reader has gone: the completion thread leaves once
    /// every read has ended.
    stop: AtomicBool,
}

/// A request being read directly, and how far its pieces have come.
struct Job {
    conn: usize,
    cookie: [u8; 8],
    from: u64,
    len: u32,
    received: Instant,
    started: Instant,
    buf: AlignedBuf,
    plan: Option<HitPlan>,
    /// Pieces whose completion has not come yet.
    left: usize,
    error: Option<io::Error>,
}

impl Direct {
    /// Direct reads for one connection, with at most `max` in flight (0: no
    /// limit). Fails, saying why, unless the cache is a file that the
    /// kernel can read for us (io_uring): without one, helper threads would
    /// only stand in for the workers.
    pub(super) fn open(engine: &Engine, max: usize) -> Result<Direct, String> {
        let file = match engine.cache_reader() {
            Some(Ok(f)) => f,
            Some(Err(e)) => return Err(format!("the cache file cannot be opened for them: {e}")),
            None => return Err("the cache is not a file".into()),
        };
        let aio = Aio::new(file).map_err(|e| format!("they cannot be set up: {e}"))?;
        if !aio.kernel_async() {
            return Err("this system does not allow io_uring (Linux 5.11 or later, outside a container that \
                        forbids it)"
                .into());
        }
        Ok(Direct { aio, max, jobs: AtomicUsize::new(0), stop: AtomicBool::new(false) })
    }

    /// The most direct reads in flight at once on the connection (0: no
    /// limit).
    pub(super) fn max(&self) -> usize {
        self.max
    }

    /// Starts reading `r` directly when the read cache holds all of it and
    /// fewer than `max` direct reads are in flight; otherwise gives it back,
    /// for the workers.
    pub(super) fn start(&self, sh: &Shared, r: Request) -> Option<Request> {
        thread_local! {
            static PIECES: RefCell<Vec<HitPiece>> = const { RefCell::new(Vec::new()) };
        }
        if self.max != 0 && self.jobs.load(Ordering::Acquire) >= self.max {
            sh.n.direct_full.fetch_add(1, Ordering::Relaxed);
            return Some(r);
        }
        PIECES.with(|pieces| {
            let pieces = &mut *pieces.borrow_mut();
            let Some(plan) = sh.engine.plan_hits(r.from, u64::from(r.len), pieces) else {
                return Some(r);
            };
            if pieces.len() > self.aio.room() {
                sh.engine.finish_hits(plan, HitEnd::Dropped);
                return Some(r);
            }
            let mut buf = sh.replied.take(r.len as usize);
            let base = buf.as_mut_ptr();
            let n = pieces.len();
            debug_assert!(n > 0 && pieces.iter().all(|p| p.at + p.len <= r.len as usize));
            let job = Box::new(Job {
                conn: r.conn,
                cookie: r.cookie,
                from: r.from,
                len: r.len,
                received: r.received,
                started: Instant::now(),
                buf,
                plan: Some(plan),
                left: n,
                error: None,
            });
            let token = Box::into_raw(job) as usize;
            self.jobs.fetch_add(1, Ordering::AcqRel);
            for (i, p) in pieces.iter().enumerate() {
                // SAFETY: the buffer is the job's, which is freed only once
                // every piece has completed (`complete`), and the piece lies
                // inside it. The job is not touched here any more.
                let started = unsafe { self.aio.read(token, p.dev_off, base.add(p.at), p.len) };
                if let Err(e) = started {
                    // This piece and the ones after it never start: their
                    // completions are failures.
                    self.aio.fail(token, e);
                    for _ in i + 1..n {
                        self.aio.fail(token, io::Error::other("not started after an earlier piece failed to start"));
                    }
                    break;
                }
            }
            None
        })
    }

    /// The completion thread: ends each direct read once its last piece has
    /// completed. Returns after [`Direct::stop`], once every read has ended.
    pub(super) fn run(&self, sh: &Shared) {
        let mut done = Vec::new();
        loop {
            self.aio.wait(&mut done, Some(IDLE_WAIT));
            for d in done.drain(..) {
                self.complete(sh, d);
            }
            // No read starts after the stop: the reader has gone.
            if self.stop.load(Ordering::Acquire) && self.aio.outstanding() == 0 {
                debug_assert_eq!(self.jobs.load(Ordering::Acquire), 0);
                break;
            }
        }
    }

    /// Tells the completion thread to leave once every read has ended. The
    /// connection's reader must have gone.
    pub(super) fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.aio.wake();
    }

    /// Takes a completion. When it is the last of its read, ends the read:
    /// sends its reply; or, if a piece failed, hands the request to the
    /// read workers, after the engine has dropped the blocks from the
    /// cache. Once the connections are ending, nothing is answered: the
    /// kernel asks again on its next connection.
    fn complete(&self, sh: &Shared, d: Done) {
        let p = d.token as *mut Job;
        // SAFETY: tokens are jobs leaked by `start`, freed below after their
        // last completion; only this thread touches them meanwhile.
        unsafe {
            if let Err(e) = d.result {
                (*p).error.get_or_insert(e);
            }
            (*p).left -= 1;
            if (*p).left > 0 {
                return;
            }
        }
        // SAFETY: as above; that was the last completion.
        let mut job = unsafe { Box::from_raw(p) };
        let plan = job.plan.take().expect("a job's plan is taken once");
        let error = job.error.take();
        let Job { conn, cookie, from, len, received, started, buf, .. } = *job;
        self.jobs.fetch_sub(1, Ordering::AcqRel);
        if sh.ending() {
            sh.engine.finish_hits(plan, error.map_or(HitEnd::Dropped, HitEnd::Failed));
            outbox::Done::recycle(&*sh.replied, buf);
            sh.replied.not_answered();
            return;
        }
        match error {
            None => {
                sh.engine.finish_hits(plan, HitEnd::Read);
                sh.n.direct_reads.fetch_add(1, Ordering::Relaxed);
                sh.n.direct_ns.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
                let reply = Reply::short(reply_head(&cookie, 0)).with_data(buf, 0);
                if let Err(e) = sh.conns[conn].out.send(reply) {
                    sh.end(&format!("sending a reply failed: {e}"));
                    sh.shutdown();
                }
            }
            Some(e) => {
                sh.engine.finish_hits(plan, HitEnd::Failed(e));
                outbox::Done::recycle(&*sh.replied, buf);
                sh.reads.push(Request { conn, cmd: CMD_READ, flags: 0, cookie, from, len, data: None, received });
            }
        }
    }
}
