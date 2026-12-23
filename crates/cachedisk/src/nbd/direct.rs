//! Direct reads: a read that the read cache holds entirely is read from the
//! cache file through an io_uring, started by the connection's own thread
//! as it takes the request, and answered by the connection's completion
//! thread, with no worker in between (the iSCSI target's direct reads, for
//! the kernel's NBD driver). The pieces of a large read are read at the
//! same time. Any other read goes to the read workers, as does one past
//! `direct_reads_max` in flight on the connection, and one whose cache read
//! fails: the engine then drops those blocks from the cache, and the worker
//! reads them from the NAS.
//!
//! A large read (more than 64 KiB) is read directly only while at most one
//! other request is in flight; otherwise the workers read it. The
//! completion thread copies the reply of every direct read into the socket
//! itself, and one thread copying every large reply made 1 MiB reads at
//! queue depth 8 29% slower than the workers, which each copy their own,
//! on the test machine (20 Arm cores, an NVMe SSD), while sequential reads
//! through the page cache, one or two requests at a time, were 36% faster
//! directly.
//!
//! The connection's thread hands the kernel the reads of all the requests
//! it has taken in one go ([`Direct::submit`], once no more are waiting in
//! its buffer), and the completion thread sends the replies of all the
//! reads it finds ended in one go: one system call each way for a burst of
//! reads, rather than one per read.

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

/// A read larger than this is large: its reply is one the outbox's sending
/// thread would not take along either.
const LARGE: u32 = outbox::MAX_HANDED_OVER as u32;

/// The most requests in flight on all connections, this one included, with
/// which a large read is still read directly.
const LARGE_DEPTH: usize = 2;

/// One connection's direct reads.
pub(super) struct Direct {
    aio: Aio,
    /// The connection, which the replies go back on.
    conn: usize,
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
    /// Direct reads for connection `conn`, with at most `max` in flight (0:
    /// no limit). Fails, saying why, unless the cache is a file that the
    /// kernel can read for us (io_uring): without one, helper threads would
    /// only stand in for the workers.
    pub(super) fn open(engine: &Engine, conn: usize, max: usize) -> Result<Direct, String> {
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
        Ok(Direct { aio, conn, max, jobs: AtomicUsize::new(0), stop: AtomicBool::new(false) })
    }

    /// The most direct reads in flight at once on the connection (0: no
    /// limit).
    pub(super) fn max(&self) -> usize {
        self.max
    }

    /// Starts reading `r` directly when the read cache holds all of it,
    /// fewer than `max` direct reads are in flight and, for a large read, at
    /// most one other request; otherwise gives it back, for the workers.
    /// The kernel gets the read with the next [`Direct::submit`] (or
    /// sooner).
    pub(super) fn start(&self, sh: &Shared, r: Request) -> Option<Request> {
        thread_local! {
            static PIECES: RefCell<Vec<HitPiece>> = const { RefCell::new(Vec::new()) };
        }
        if r.len > LARGE && sh.replied.in_flight.load(Ordering::Relaxed) > LARGE_DEPTH {
            sh.n.direct_large.fetch_add(1, Ordering::Relaxed);
            return Some(r);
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
            debug_assert_eq!(r.conn, self.conn);
            let job = Box::new(Job {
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
                let started = unsafe { self.aio.read_later(token, p.dev_off, base.add(p.at), p.len) };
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

    /// Hands the kernel the reads started since the last call.
    pub(super) fn submit(&self) {
        self.aio.submit();
    }

    /// The completion thread: ends each direct read once its last piece has
    /// completed, and sends the replies of those that ended together.
    /// Returns after [`Direct::stop`], once every read has ended.
    pub(super) fn run(&self, sh: &Shared) {
        let (mut done, mut replies) = (Vec::new(), Vec::new());
        loop {
            self.aio.wait(&mut done, Some(IDLE_WAIT));
            for d in done.drain(..) {
                self.complete(sh, d, &mut replies);
            }
            if !replies.is_empty() {
                if let Err(e) = sh.conns[self.conn].out.send_all(std::mem::take(&mut replies)) {
                    sh.end(&format!("sending a reply failed: {e}"));
                    sh.shutdown();
                }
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
    /// adds its reply to `replies`; or, if a piece failed, hands the
    /// request to the read workers, after the engine has dropped the blocks
    /// from the cache. Once the connections are ending, nothing is
    /// answered: the kernel asks again on its next connection.
    fn complete(&self, sh: &Shared, d: Done, replies: &mut Vec<Reply>) {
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
        let Job { cookie, from, len, received, started, buf, .. } = *job;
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
                replies.push(Reply::short(reply_head(&cookie, 0)).with_data(buf, 0));
            }
            Some(e) => {
                sh.engine.finish_hits(plan, HitEnd::Failed(e));
                outbox::Done::recycle(&*sh.replied, buf);
                let conn = self.conn;
                sh.reads.push(Request { conn, cmd: CMD_READ, flags: 0, cookie, from, len, data: None, received });
            }
        }
    }
}
