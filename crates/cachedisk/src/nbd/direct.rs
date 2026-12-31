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

use super::server::{reply_head, Request, Shared};
use crate::outbox::{Done as _, Reply, MAX_HANDED_OVER};
use cachedisk_engine::align::AlignedBuf;
use cachedisk_engine::{Engine, HitEnd, HitPiece, HitPlan};
use iscsi_target::aio::{Aio, Done};
use std::cell::RefCell;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The longest sleep of the completion thread, which a stop wakes anyway.
const IDLE_WAIT: Duration = Duration::from_millis(500);

/// With more requests in flight on all connections, this one included, a read larger than [`MAX_HANDED_OVER`] is
/// left to the workers: they copy replies into the socket in parallel, and one completion thread copying all of
/// them made deep queues of 1 MiB reads 29% slower.
const LARGE_DEPTH: usize = 2;

/// One connection's direct reads.
pub(super) struct Direct {
    aio: Aio,
    conn: usize,
    /// The most in flight at once; 0: no limit.
    pub max: usize,
    jobs: AtomicUsize,
    stop: AtomicBool,
}

struct Job {
    req: Request,
    started: Instant,
    buf: AlignedBuf,
    plan: HitPlan,
    /// Pieces whose completion has not come yet.
    left: usize,
    error: Option<io::Error>,
}

impl Direct {
    /// Fails, saying why, without a cache file or io_uring: helper threads would only stand in for the workers.
    pub(super) fn open(engine: &Engine, conn: usize, max: usize) -> Result<Direct, String> {
        let file = engine
            .cache_reader()
            .ok_or("the cache is not a file")?
            .map_err(|e| format!("the cache file cannot be opened for them: {e}"))?;
        let aio = Aio::new(file).map_err(|e| format!("they cannot be set up: {e}"))?;
        if !aio.kernel_async() {
            return Err("this system does not allow io_uring (Linux 5.11 or later, outside a container that \
                        forbids it)"
                .into());
        }
        Ok(Direct { aio, conn, max, jobs: AtomicUsize::new(0), stop: AtomicBool::new(false) })
    }

    /// Starts reading `r` directly when the read cache holds all of it, fewer than `max` direct reads are in
    /// flight and, for a large read, at most one other request; otherwise gives it back, for the workers. The
    /// kernel gets the read with the next [`Direct::submit`] (or sooner).
    pub(super) fn start(&self, sh: &Shared, r: Request) -> Option<Request> {
        thread_local! {
            static PIECES: RefCell<Vec<HitPiece>> = const { RefCell::new(Vec::new()) };
        }
        let len = r.len as usize;
        if len > MAX_HANDED_OVER && sh.replied.in_flight.load(Ordering::Relaxed) > LARGE_DEPTH {
            sh.n.direct_large.fetch_add(1, Ordering::Relaxed);
            return Some(r);
        }
        if self.max != 0 && self.jobs.load(Ordering::Acquire) >= self.max {
            sh.n.direct_full.fetch_add(1, Ordering::Relaxed);
            return Some(r);
        }
        PIECES.with_borrow_mut(|pieces| {
            let Some(plan) = sh.engine.plan_hits(r.from, r.len.into(), pieces) else {
                return Some(r);
            };
            if pieces.len() > self.aio.room() {
                sh.engine.finish_hits(plan, HitEnd::Dropped);
                return Some(r);
            }
            debug_assert!(!pieces.is_empty() && pieces.iter().all(|p| p.at + p.len <= len));
            let mut buf = sh.replied.take(len);
            let base = buf.as_mut_ptr();
            let job = Job { req: r, started: Instant::now(), buf, plan, left: pieces.len(), error: None };
            let token = Box::into_raw(Box::new(job)) as usize;
            self.jobs.fetch_add(1, Ordering::AcqRel);
            let mut failed = false;
            for p in pieces.iter() {
                let started = if failed {
                    Err(io::Error::other("not started after an earlier piece failed to start"))
                } else {
                    // SAFETY: the piece lies inside the job's buffer, which is freed only once every piece has
                    // completed. The job itself is not touched here any more.
                    unsafe { self.aio.read_later(token, p.dev_off, base.add(p.at), p.len) }
                };
                if let Err(e) = started {
                    failed = true;
                    self.aio.fail(token, e);
                }
            }
            None
        })
    }

    pub(super) fn submit(&self) {
        self.aio.submit();
    }

    /// The completion thread. Returns after [`Direct::stop`], once every read has ended.
    pub(super) fn run(&self, sh: &Shared) {
        let (mut done, mut replies) = (Vec::new(), Vec::new());
        loop {
            self.aio.wait(&mut done, Some(IDLE_WAIT));
            for d in done.drain(..) {
                self.complete(sh, d, &mut replies);
            }
            if !replies.is_empty() {
                sh.sent(sh.conns[self.conn].out.send_all(std::mem::take(&mut replies)));
            }
            if self.stop.load(Ordering::Acquire) && self.aio.outstanding() == 0 {
                debug_assert_eq!(self.jobs.load(Ordering::Acquire), 0);
                return;
            }
        }
    }

    /// Only once the connection's reader has gone, so that no read starts any more.
    pub(super) fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.aio.wake();
    }

    /// The last completion of a read ends it: with a reply, or, if a piece failed, on the read workers. Once the
    /// connections are ending it gets no answer, and the kernel asks again on the next connection.
    fn complete(&self, sh: &Shared, d: Done, replies: &mut Vec<Reply>) {
        let p = d.token as *mut Job;
        // SAFETY: tokens are jobs leaked by `start`, which only this thread touches, and which are freed here with
        // their last completion.
        let job = unsafe {
            if let Err(e) = d.result {
                (*p).error.get_or_insert(e);
            }
            (*p).left -= 1;
            if (*p).left > 0 {
                return;
            }
            Box::from_raw(p)
        };
        let Job { req, started, buf, plan, error, .. } = *job;
        self.jobs.fetch_sub(1, Ordering::AcqRel);
        let ending = sh.ending();
        let end = match error {
            Some(e) => HitEnd::Failed(e),
            None if ending => HitEnd::Dropped,
            None => HitEnd::Read,
        };
        let read = matches!(end, HitEnd::Read);
        sh.engine.finish_hits(plan, end);
        if read {
            sh.n.direct_reads.fetch_add(1, Ordering::Relaxed);
            sh.n.direct_ns.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
            replies.push(Reply::short(reply_head(&req.cookie, 0)).with_data(buf, 0));
            return;
        }
        sh.replied.recycle(buf);
        if ending {
            sh.replied.in_flight.fetch_sub(1, Ordering::Relaxed);
        } else {
            sh.reads.push(req);
        }
    }
}
