//! Direct reads: READs of data that the device lets the target read itself, straight from a file (see
//! [`DirectRead`]). The connection's reader starts them and its writer, which sleeps on their completions,
//! answers them. No worker takes part, and the pieces of a large read are read at the same time.

use super::{Conn, Response, Task};
use crate::aio::{Aio, Done};
use crate::device::{BlockDevice, DirectRead, Piece, ReadEnd, Ticket};
use crate::scsi::Outcome;
use crate::wire::nanos;
use crate::{lock, pdu, warn};
use aligned_buf::AlignedBuf;
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{fence, AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Job {
    task: Task,
    started: Instant,
    buf: AlignedBuf,
    ticket: Ticket,
    /// Pieces whose completion has not come yet.
    left: usize,
    error: Option<io::Error>,
}

/// A connection's direct reads.
pub(super) struct Fast {
    aio: Aio,
    dev: Arc<dyn BlockDevice>,
    /// Direct reads whose response the writer has not taken, also those that run again on the pool. The
    /// writer stays while there are some.
    jobs: AtomicUsize,
    /// The writer sleeps, or is about to: whoever gives it work clears this and wakes it.
    sleeping: AtomicBool,
    /// The responses of direct reads that failed and ran again on the pool; `None` for an aborted one.
    posted: Mutex<Vec<Option<Response>>>,
}

impl Fast {
    /// `None` if the device offers no direct reads.
    pub(super) fn open(dev: &Arc<dyn BlockDevice>) -> Option<io::Result<Fast>> {
        let aio = dev.direct()?.open().and_then(Aio::new);
        Some(aio.map(|aio| Fast {
            aio,
            dev: dev.clone(),
            jobs: AtomicUsize::new(0),
            sleeping: AtomicBool::new(false),
            posted: Mutex::default(),
        }))
    }

    fn direct(&self) -> &dyn DirectRead {
        self.dev.direct().expect("the device offered direct reads when the connection started")
    }

    pub(super) fn jobs(&self) -> usize {
        self.jobs.load(Ordering::Acquire)
    }

    /// Wakes the writer if it sleeps, after giving it work.
    pub(super) fn poke(&self) {
        fence(Ordering::SeqCst);
        if self.sleeping.swap(false, Ordering::SeqCst) {
            self.aio.wake();
        }
    }

    /// From here on a poke wakes the writer, which has to look for work once more before it sleeps.
    pub(super) fn sleep(&self) {
        self.sleeping.store(true, Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }

    pub(super) fn awake(&self) {
        self.sleeping.store(false, Ordering::SeqCst);
    }

    pub(super) fn has_posted(&self) -> bool {
        !lock(&self.posted).is_empty()
    }

    /// Starts a direct read of a command registered as running. False if it has to go to the pool: it is no
    /// plain read, or not of data that the device can serve this way.
    pub(super) fn start(&self, conn: &Conn, task: Task, pieces: &mut Vec<Piece>) -> bool {
        let (lu, edtl) = (&conn.target.lun, task.edtl as usize);
        let Some((lba, blocks)) = lu.plain_read(pdu::decode_lun(task.lun), &task.cdb, task.edtl) else {
            return false;
        };
        let Some(ticket) = self.direct().plan(lba, blocks, pieces) else {
            return false;
        };
        lu.stats.record(&task.cdb);
        debug_assert!(!pieces.is_empty() && pieces.iter().all(|p| p.at + p.len <= edtl));
        let started = Instant::now();
        let mut buf = conn.pool.take(edtl);
        let base = buf.as_mut_ptr();
        let job = Job { task, started, buf, ticket, left: pieces.len(), error: None };
        let token = Box::into_raw(Box::new(job)) as usize;
        self.jobs.fetch_add(1, Ordering::AcqRel);
        let mut failed = false;
        for p in pieces.iter() {
            let r = if failed {
                Err(io::Error::other("not started after an earlier piece failed to start"))
            } else {
                // SAFETY: the piece lies inside the job's buffer, which is freed only once every piece has
                // completed. The job itself is not touched here any more.
                unsafe { self.aio.read(token, p.file_off, base.add(p.at), p.len) }
            };
            if let Err(e) = r {
                failed = true;
                self.aio.fail(token, e);
            }
        }
        true
    }

    /// Adds the responses that are ready to `out`; with `sleep`, waits for a completion or a poke first
    /// (see [`Aio::collect`]).
    pub(super) fn collect(
        &self,
        conn: &Arc<Conn>,
        done: &mut Vec<Done>,
        sleep: Option<Option<Duration>>,
        out: &mut VecDeque<Response>,
    ) {
        self.aio.collect(done, sleep);
        for d in done.drain(..) {
            self.complete(conn, d, false, out);
        }
        self.take_posted(out);
    }

    /// The last completion of a read ends it: its response joins `out`, or, if a piece failed, the command
    /// runs again on the read pool. With `dropping` (the connection is gone) neither happens.
    fn complete(&self, conn: &Arc<Conn>, done: Done, dropping: bool, out: &mut VecDeque<Response>) {
        let p = done.token as *mut Job;
        // SAFETY: tokens are jobs leaked by `start`, which only the thread that collects completions
        // touches, and which are freed here with their last completion.
        let job = unsafe {
            if let Err(e) = done.result {
                (*p).error.get_or_insert(e);
            }
            (*p).left -= 1;
            if (*p).left > 0 {
                return;
            }
            Box::from_raw(p)
        };
        let Job { task, started, buf, ticket, error, .. } = *job;
        let end = match error {
            Some(e) => ReadEnd::Failed(e),
            None if dropping => ReadEnd::Dropped,
            None => ReadEnd::Read,
        };
        let read = matches!(end, ReadEnd::Read);
        self.direct().finish(ticket, end);
        if !read && !dropping {
            // The device gets the data elsewhere, as it does for the pool.
            conn.pool.put(buf);
            let fast = conn.fast.clone().expect("this is the connection's");
            return conn.spawn(task, AlignedBuf::new(), move |response| {
                lock(&fast.posted).push(response);
                fast.poke();
            });
        }
        if read {
            let c = &conn.target.counters;
            c.direct_reads.fetch_add(1, Ordering::Relaxed);
            c.direct_ns.fetch_add(nanos(started.elapsed()), Ordering::Relaxed);
        }
        let moved = buf.len();
        conn.finish(task.respond(Outcome::GOOD, buf, moved), |response| {
            self.jobs.fetch_sub(1, Ordering::AcqRel);
            match response {
                Some(r) if read => out.push_back(r),
                Some(r) => conn.pool.put(r.data),
                None => {}
            }
        });
    }

    fn take_posted(&self, out: &mut VecDeque<Response>) {
        for response in std::mem::take(&mut *lock(&self.posted)) {
            self.jobs.fetch_sub(1, Ordering::AcqRel);
            out.extend(response);
        }
    }

    /// Once the writer has gone: waits for the reads in flight, so that no buffer is freed while the system
    /// may write into it, and takes their commands off the books. Those that run again on the pool take
    /// themselves off.
    pub(super) fn drain(&self, conn: &Arc<Conn>) {
        if self.aio.outstanding() > 0 {
            self.aio.cancel();
        }
        let (mut done, mut out) = (Vec::new(), VecDeque::new());
        let mut since = Instant::now();
        while self.aio.outstanding() > 0 {
            self.aio.wait(&mut done, Some(Duration::from_millis(100)));
            for d in done.drain(..) {
                self.complete(conn, d, true, &mut out);
            }
            if since.elapsed() >= Duration::from_secs(10) {
                warn!("{} direct reads are still in flight after their connection closed", self.aio.outstanding());
                since = Instant::now();
            }
        }
        self.take_posted(&mut out);
        for r in out {
            conn.pool.put(r.data);
        }
    }
}
