//! Direct reads: READs the device lets the target serve itself, straight
//! from a file (see [`DirectRead`](crate::DirectRead)). The connection's
//! reader plans such a read and starts the file reads; the connection's
//! writer, which sleeps on their completion queue between sends, collects
//! the completions, builds the response and sends it. No worker thread takes
//! part, and the pieces of a large read are read at the same time.

use super::{lock, nanos, run_command, scsi_out, Books, Out};
use crate::aio::{Aio, Done};
use crate::device::{BlockDevice, Piece, ReadEnd, Ticket};
use crate::scsi::Outcome;
use crate::{pdu, warn, Target};
use aligned_buf::{AlignedBuf, BufPool};
use std::io;
use std::sync::atomic::{fence, AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A command being read directly: what its response needs, and how far its
/// pieces have come.
struct Job {
    itt: u32,
    lun: u64,
    cdb: [u8; 16],
    edtl: u32,
    ready: Instant,
    started: Instant,
    buf: AlignedBuf,
    ticket: Option<Ticket>,
    /// Pieces whose completion has not come yet.
    left: usize,
    error: Option<io::Error>,
}

/// A connection's direct reads.
pub(super) struct Fast {
    aio: Aio,
    dev: Arc<dyn BlockDevice>,
    /// Direct reads whose response the writer has not taken yet: reading,
    /// or running again on the pool after a piece failed. The writer stays
    /// while there are some.
    jobs: AtomicUsize,
    /// The writer sleeps on the completion queue, or is about to: whoever
    /// gives it work clears this and wakes it.
    sleeping: AtomicBool,
    /// Responses of direct reads that failed and ran again on the pool;
    /// `None` for one that task management aborted.
    posted: Mutex<Vec<Option<Out>>>,
}

impl Fast {
    /// Direct reads for one connection, if the device offers them.
    pub(super) fn open(dev: &Arc<dyn BlockDevice>) -> Option<io::Result<Fast>> {
        let direct = dev.direct()?;
        Some(direct.open().and_then(Aio::new).map(|aio| Fast {
            aio,
            dev: dev.clone(),
            jobs: AtomicUsize::new(0),
            sleeping: AtomicBool::new(false),
            posted: Mutex::new(Vec::new()),
        }))
    }

    /// Direct reads whose response the writer has not taken yet.
    pub(super) fn jobs(&self) -> usize {
        self.jobs.load(Ordering::Acquire)
    }

    /// Wakes the writer if it sleeps. Called after giving it work: a message
    /// on its channel, or a posted response.
    pub(super) fn poke(&self) {
        fence(Ordering::SeqCst);
        if self.sleeping.swap(false, Ordering::SeqCst) {
            self.aio.wake();
        }
    }

    /// The writer is about to sleep: from here on a poke wakes it. It looks
    /// at its channel and [`Fast::has_posted`] once more before it does.
    pub(super) fn sleep(&self) {
        self.sleeping.store(true, Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }

    /// The writer is awake.
    pub(super) fn awake(&self) {
        self.sleeping.store(false, Ordering::SeqCst);
    }

    /// Starts a direct read of a command registered as running, as a command
    /// handed to the pool is. False when the command is not a plain read of
    /// data the device can serve directly: it then goes to the pool.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start(
        &self,
        target: &Target,
        pool: &BufPool,
        itt: u32,
        lun: u64,
        cdb: &[u8; 16],
        edtl: u32,
        ready: Instant,
        pieces: &mut Vec<Piece>,
    ) -> bool {
        let lu = &target.lun;
        let Some((lba, blocks)) = lu.plain_read(pdu::decode_lun(lun), cdb, edtl) else {
            return false;
        };
        let direct = self.dev.direct().expect("checked when the connection started");
        let Some(ticket) = direct.plan(lba, blocks, pieces) else {
            return false;
        };
        lu.stats.record(cdb);
        let started = Instant::now();
        let mut buf = pool.take(edtl as usize);
        let base = buf.as_mut_ptr();
        let n = pieces.len();
        debug_assert!(n > 0 && pieces.iter().all(|p| p.at + p.len <= edtl as usize));
        let job = Box::new(Job {
            itt,
            lun,
            cdb: *cdb,
            edtl,
            ready,
            started,
            buf,
            ticket: Some(ticket),
            left: n,
            error: None,
        });
        let token = Box::into_raw(job) as usize;
        self.jobs.fetch_add(1, Ordering::AcqRel);
        for (i, p) in pieces.iter().enumerate() {
            // SAFETY: the buffer is the job's, which is freed only once every
            // piece has completed (`complete`), and the piece lies inside it.
            // The job is not touched here any more.
            let r = unsafe { self.aio.read(token, p.file_off, base.add(p.at), p.len) };
            if let Err(e) = r {
                // This piece and the ones after it never start: their
                // completions are failures.
                self.aio.fail(token, e);
                for _ in i + 1..n {
                    self.aio.fail(token, io::Error::other("not started after an earlier piece failed to start"));
                }
                break;
            }
        }
        true
    }

    /// Takes the reads that have ended, waiting for one first with `block`,
    /// and ends the direct reads they complete (see [`Fast::complete`]).
    pub(super) fn collect(
        self: &Arc<Self>,
        done: &mut Vec<Done>,
        block: Option<Option<Duration>>,
        books: &Books,
        deliver: &mut dyn FnMut(Out),
    ) {
        match block {
            Some(timeout) => self.aio.wait(done, timeout),
            None => self.aio.poll(done),
        }
        for d in done.drain(..) {
            self.complete(d, books, false, deliver);
        }
        self.take_posted(deliver);
    }

    /// Whether reads are in flight, or failures queued.
    pub(super) fn reading(&self) -> bool {
        self.aio.outstanding() > 0
    }

    /// Takes a completion. When it is the last of its read, ends the read:
    /// hands its response to `deliver` (unless task management aborted the
    /// command), or, if a piece failed, has the command run again on the
    /// read pool, whose response comes back as a posted one. With `dropping`
    /// (the connection is gone) responses are dropped and nothing runs
    /// again.
    fn complete(self: &Arc<Self>, done: Done, books: &Books, dropping: bool, deliver: &mut dyn FnMut(Out)) {
        let p = done.token as *mut Job;
        // SAFETY: tokens are jobs leaked by `start`, freed below after their
        // last completion; only the thread collecting completions touches
        // them meanwhile.
        unsafe {
            if let Err(e) = done.result {
                (*p).error.get_or_insert(e);
            }
            (*p).left -= 1;
            if (*p).left > 0 {
                return;
            }
        }
        // SAFETY: as above; that was the last completion.
        let mut job = unsafe { Box::from_raw(p) };
        let direct = self.dev.direct().expect("checked when the connection started");
        let ticket = job.ticket.take().expect("a job's ticket is taken once");
        let error = job.error.take();
        let Job { itt, lun, cdb, edtl, ready, started, buf, .. } = *job;
        match error {
            Some(e) if !dropping => {
                // As the pool path would: the device gets the data elsewhere.
                direct.finish(ticket, ReadEnd::Failed(e));
                books.pool.put(buf);
                let readers = books.target.readers.as_ref().expect("direct reads need the worker pools");
                let (fast, books) = (self.clone(), books.clone());
                let handed = Instant::now();
                readers.spawn(move || {
                    let waited = nanos(handed.elapsed());
                    let out = run_command(&books.target, &books.pool, itt, lun, &cdb, &[], true, edtl, ready);
                    let c = &books.target.counters;
                    c.commands.fetch_add(1, Ordering::Relaxed);
                    c.reads.fetch_add(1, Ordering::Relaxed);
                    c.queued_ns.fetch_add(waited, Ordering::Relaxed);
                    c.read_queued_ns.fetch_add(waited, Ordering::Relaxed);
                    c.command_ns.fetch_add(nanos(handed.elapsed()), Ordering::Relaxed);
                    let (out, fences) = books.finish(itt, out);
                    lock(&fast.posted).push(out);
                    fast.poke();
                    for f in fences {
                        f.release();
                    }
                });
            }
            error => {
                let end = match error {
                    Some(e) => ReadEnd::Failed(e),
                    None if dropping => ReadEnd::Dropped,
                    None => ReadEnd::Read,
                };
                let read = matches!(end, ReadEnd::Read);
                direct.finish(ticket, end);
                if read {
                    let c = &books.target.counters;
                    c.direct_reads.fetch_add(1, Ordering::Relaxed);
                    c.direct_ns.fetch_add(nanos(started.elapsed()), Ordering::Relaxed);
                }
                let out = scsi_out(itt, lun, Outcome::GOOD, buf, true, edtl, (0, 0), ready);
                let (out, fences) = books.finish(itt, out);
                self.jobs.fetch_sub(1, Ordering::AcqRel);
                match out {
                    Some(out) if read => deliver(out),
                    Some(out) => books.drop_response(out),
                    None => {}
                }
                for f in fences {
                    f.release();
                }
            }
        }
    }

    /// Hands the responses of commands that ran again on the pool to
    /// `deliver`.
    pub(super) fn take_posted(&self, deliver: &mut dyn FnMut(Out)) {
        let posted = std::mem::take(&mut *lock(&self.posted));
        for out in posted {
            self.jobs.fetch_sub(1, Ordering::AcqRel);
            if let Some(out) = out {
                deliver(out);
            }
        }
    }

    pub(super) fn has_posted(&self) -> bool {
        !lock(&self.posted).is_empty()
    }

    /// Once the writer has gone: waits for every read still in flight, so
    /// that no buffer or request is freed while the system may still write
    /// into it, and takes their commands off the books, dropping their
    /// responses. Commands running again on the pool take themselves off.
    pub(super) fn drain(self: &Arc<Self>, books: &Books) {
        if self.reading() {
            self.aio.cancel();
        }
        let mut done = Vec::new();
        let mut since = Instant::now();
        while self.reading() {
            self.aio.wait(&mut done, Some(Duration::from_millis(100)));
            for d in done.drain(..) {
                self.complete(d, books, true, &mut |out| books.drop_response(out));
            }
            if since.elapsed() >= Duration::from_secs(10) {
                warn!("{} direct reads are still in flight after their connection closed", self.aio.outstanding());
                since = Instant::now();
            }
        }
        self.take_posted(&mut |out| books.drop_response(out));
    }
}
