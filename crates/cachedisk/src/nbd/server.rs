//! Serves the kernel's NBD requests (include/uapi/linux/nbd.h, simple
//! replies) from the engine, over one or more Unix sockets.
//!
//! One thread per connection reads requests, with the data of writes; reads
//! go to workers of their own and everything else to the others, so a read
//! never waits behind writes that wait for room in the write log. The
//! workers serve every connection, and each reply goes back on the
//! connection its request came on, as requests finish, in any order. A
//! request that fails because the NAS is away for now (the engine's
//! NasWaiting) is held and tried again, the way Windows retries the iSCSI
//! path's NOT READY, until the engine gives up on the NAS (NasDown) and it
//! fails: the kernel turns any error reply into an I/O error for the file
//! system above, with no retry of its own.

use super::direct::Direct;
use super::qos::CpuLatency;
use crate::outbox::{self, Done as _, Outbox, Reply};
use cachedisk_engine::align::{AlignedBuf, BufPool};
use cachedisk_engine::{fault_of, Engine, Fault};
use iscsi_target::{debug, info, warn, TargetStats};
use std::io::{self, BufReader, Read};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use work_queue::WorkQueue;

pub(crate) const REQUEST_MAGIC: u32 = 0x2560_9513;
pub(crate) const REPLY_MAGIC: u32 = 0x6744_6698;
pub(crate) const REQUEST_LEN: usize = 28;
pub(crate) const REPLY_LEN: usize = 16;

pub(crate) const CMD_READ: u16 = 0;
pub(crate) const CMD_WRITE: u16 = 1;
pub(crate) const CMD_DISC: u16 = 2;
pub(crate) const CMD_FLUSH: u16 = 3;
pub(crate) const CMD_TRIM: u16 = 4;
pub(crate) const CMD_FLAG_FUA: u16 = 1;

pub(crate) const FLAG_HAS_FLAGS: u64 = 1 << 0;
pub(crate) const FLAG_SEND_FLUSH: u64 = 1 << 2;
pub(crate) const FLAG_SEND_FUA: u64 = 1 << 3;
pub(crate) const FLAG_SEND_TRIM: u64 = 1 << 5;
/// The kernel may spread a device's requests over several connections.
pub(crate) const FLAG_CAN_MULTI_CONN: u64 = 1 << 8;

const EIO: u32 = 5;
const EINVAL: u32 = 22;

/// The most of a request that the engine gets at once.
const MAX_ENGINE_IO: usize = 8 << 20;

/// The largest read or write taken; the kernel sends at most 32 MiB. A trim, without data, can have 4 GiB.
const MAX_REQUEST: u32 = 64 << 20;

/// Bytes of writes that wait for the workers, past which the readers wait too.
const MAX_QUEUED_BYTES: usize = 256 << 20;

/// Between two tries of a held request. The engine has waited `nas_wait` for the NAS before each fails.
const HOLD_RETRY: Duration = Duration::from_millis(100);

/// The largest read buffer of the small pool.
const SMALL_READ: usize = 128 << 10;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone)]
pub(crate) struct Tuning {
    /// Threads for reads, and as many again for the other requests.
    pub workers: usize,
    /// See [`Outbox`].
    pub batching: bool,
    /// In bytes; `None`: the system's default.
    pub send_buffer: Option<usize>,
    /// Told of every request.
    pub qos: Option<Arc<CpuLatency>>,
    /// The most direct reads at once on each connection (0: no limit); `None` turns them off.
    pub direct: Option<usize>,
}

impl Default for Tuning {
    fn default() -> Tuning {
        Tuning { workers: 2, batching: true, send_buffer: None, qos: None, direct: None }
    }
}

pub(super) struct Request {
    conn: usize,
    cmd: u16,
    flags: u16,
    pub cookie: [u8; 8],
    pub from: u64,
    pub len: u32,
    /// Of a write.
    data: AlignedBuf,
    received: Instant,
}

/// See [`TargetStats`] for most of these.
#[derive(Default)]
pub(super) struct Counters {
    commands: AtomicU64,
    command_ns: AtomicU64,
    queued_ns: AtomicU64,
    reads: AtomicU64,
    read_queued_ns: AtomicU64,
    pub direct_reads: AtomicU64,
    pub direct_ns: AtomicU64,
    pub direct_full: AtomicU64,
    pub direct_large: AtomicU64,
    errors: AtomicU64,
    /// Requests that were held.
    holds: AtomicU64,
}

/// What the outboxes report back to: the requests in flight, and the pools of read buffers.
pub(super) struct Replied {
    /// Requests taken and not yet answered.
    pub in_flight: AtomicUsize,
    small: BufPool,
    large: BufPool,
}

impl Replied {
    fn pool(&self, size: usize) -> &BufPool {
        if size <= SMALL_READ {
            &self.small
        } else {
            &self.large
        }
    }

    pub(super) fn take(&self, len: usize) -> AlignedBuf {
        self.pool(len).take(len)
    }
}

impl outbox::Done for Replied {
    fn replied(&self, n: usize) {
        self.in_flight.fetch_sub(n, Relaxed);
    }

    fn recycle(&self, buf: AlignedBuf) {
        if buf.capacity() > 0 {
            self.pool(buf.capacity()).put(buf);
        }
    }
}

pub(super) struct Conn {
    sock: UnixStream,
    pub out: Outbox,
    requests: AtomicU64,
}

pub(super) struct Shared {
    pub engine: Arc<Engine>,
    pub conns: Vec<Conn>,
    pub reads: WorkQueue<Request>,
    others: WorkQueue<Request>,
    pub replied: Arc<Replied>,
    /// Requests in flight that wait for the NAS.
    held: AtomicUsize,
    /// Bytes of writes that wait for a worker, and that they became fewer.
    queued: Mutex<usize>,
    queued_cv: Condvar,
    /// Why the connections ended: with the first, all do.
    ended: Mutex<Option<String>>,
    write_bufs: BufPool,
    qos: Option<Arc<CpuLatency>>,
    pub n: Counters,
    /// One per connection, or none at all.
    direct: Vec<Direct>,
}

/// The server of one device.
pub(crate) struct Server {
    shared: Arc<Shared>,
    receivers: Vec<JoinHandle<()>>,
    /// The threads of the direct reads and the workers.
    others: Vec<JoinHandle<()>>,
}

fn spawn(name: String, f: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().name(name).spawn(f)
}

impl Server {
    /// Serves `socks`, one per connection of the device.
    pub(crate) fn start(engine: Arc<Engine>, socks: Vec<UnixStream>, tuning: Tuning) -> io::Result<Server> {
        assert!(!socks.is_empty(), "no connection to serve");
        let replied = Arc::new(Replied {
            in_flight: AtomicUsize::new(0),
            small: BufPool::new(512, SMALL_READ),
            large: BufPool::new(64, 8 << 20),
        });
        let mut conns = Vec::new();
        for sock in socks {
            if let Some(b) = tuning.send_buffer {
                if let Err(e) = outbox::set_send_buffer(&sock, b) {
                    warn!("cannot set an NBD connection's send buffer to {b} bytes: {e}");
                }
            }
            let out = Outbox::new(sock.try_clone()?, tuning.batching, replied.clone());
            conns.push(Conn { sock, out, requests: AtomicU64::new(0) });
        }
        let direct = match tuning.direct {
            Some(max) => (0..conns.len()).map(|conn| Direct::open(&engine, conn, max)).collect(),
            None => Ok(Vec::new()),
        };
        let shared = Arc::new(Shared {
            engine,
            conns,
            reads: WorkQueue::new(),
            others: WorkQueue::new(),
            replied,
            held: AtomicUsize::new(0),
            queued: Mutex::default(),
            queued_cv: Condvar::new(),
            ended: Mutex::default(),
            write_bufs: BufPool::new(256, 8 << 20),
            qos: tuning.qos,
            n: Counters::default(),
            direct: direct.unwrap_or_else(|why| {
                warn!("NBD reads of cache hits go to the workers: {why}");
                Vec::new()
            }),
        });
        let mut server = Server { shared, receivers: Vec::new(), others: Vec::new() };
        if let Err(e) = server.start_threads(tuning.workers.max(1)) {
            server.stop("a thread did not start");
            return Err(e);
        }
        Ok(server)
    }

    fn start_threads(&mut self, workers: usize) -> io::Result<()> {
        for _ in 0..workers {
            let sh = self.shared.clone();
            self.others.push(spawn("nbd-read".into(), move || work(&sh, &sh.reads))?);
            let sh = self.shared.clone();
            self.others.push(spawn("nbd-exec".into(), move || work(&sh, &sh.others))?);
        }
        for i in 0..self.shared.direct.len() {
            let sh = self.shared.clone();
            self.others.push(spawn(format!("nbd-direct-{i}"), move || sh.direct[i].run(&sh))?);
        }
        for i in 0..self.shared.conns.len() {
            let sh = self.shared.clone();
            let run = move || {
                let direct = sh.direct.get(i);
                let why = receive(&sh, i, direct);
                if let Some(d) = direct {
                    d.submit();
                }
                sh.end(&why);
            };
            self.receivers.push(spawn(format!("nbd-rx-{i}"), run)?);
        }
        Ok(())
    }

    /// The limit of direct reads on each connection (0: none); `None` when they are off.
    pub(crate) fn direct_reads(&self) -> Option<usize> {
        self.shared.direct.first().map(|d| d.max)
    }

    /// Why the connections ended, once one has.
    pub(crate) fn ended(&self) -> Option<String> {
        lock(&self.shared.ended).clone()
    }

    /// Requests taken and not yet answered, and how many of them wait for the NAS.
    pub(crate) fn in_flight(&self) -> (usize, usize) {
        (self.shared.replied.in_flight.load(Relaxed), self.shared.held.load(Relaxed))
    }

    pub(crate) fn stats(&self) -> TargetStats {
        let n = &self.shared.n;
        TargetStats {
            commands: n.commands.load(Relaxed),
            command_ns: n.command_ns.load(Relaxed),
            queued_ns: n.queued_ns.load(Relaxed),
            reads: n.reads.load(Relaxed),
            read_queued_ns: n.read_queued_ns.load(Relaxed),
            direct_reads: n.direct_reads.load(Relaxed),
            direct_ns: n.direct_ns.load(Relaxed),
            direct_full: n.direct_full.load(Relaxed),
            direct_large: n.direct_large.load(Relaxed),
        }
    }

    /// Requests that failed, and requests that waited for the NAS.
    pub(crate) fn errors_and_holds(&self) -> (u64, u64) {
        (self.shared.n.errors.load(Relaxed), self.shared.n.holds.load(Relaxed))
    }

    /// Requests taken on each connection, and the replies on all of them with the rounds they were sent in.
    pub(crate) fn connection_counts(&self) -> (Vec<u64>, u64, u64) {
        let conns = &self.shared.conns;
        let (replies, rounds): (Vec<u64>, Vec<u64>) = conns.iter().map(|c| c.out.counts()).unzip();
        let requests = conns.iter().map(|c| c.requests.load(Relaxed)).collect();
        (requests, replies.iter().sum(), rounds.iter().sum())
    }

    /// Ends the connections and waits for the threads. The kernel sends requests that were not answered again on
    /// its next connection.
    pub(crate) fn stop(mut self, why: &str) {
        self.shared.end(why);
        self.shared.shutdown();
        let join = |threads: &mut Vec<JoinHandle<()>>| threads.drain(..).for_each(|t| drop(t.join()));
        join(&mut self.receivers);
        // Only now, as no direct read starts any more.
        self.shared.direct.iter().for_each(Direct::stop);
        join(&mut self.others);
        let (requests, replies, rounds) = self.connection_counts();
        if replies > 0 {
            let per = if requests.len() > 1 {
                format!(" ({} on each connection)", requests.iter().map(u64::to_string).collect::<Vec<_>>().join(", "))
            } else {
                String::new()
            };
            info!("NBD: {} requests{per}, {replies} replies in {rounds} sends", requests.iter().sum::<u64>());
        }
    }
}

impl Shared {
    /// Ends all connections. Only the first reason counts.
    fn end(&self, why: &str) {
        lock(&self.ended).get_or_insert_with(|| {
            debug!("NBD connection ended: {why}");
            why.into()
        });
        self.reads.close();
        self.others.close();
        self.queued_cv.notify_all();
    }

    fn shutdown(&self) {
        for c in &self.conns {
            let _ = c.sock.shutdown(Shutdown::Both);
        }
    }

    /// Takes the result of sending replies: a failure ends the connections.
    pub(super) fn sent(&self, result: io::Result<()>) {
        if let Err(e) = result {
            self.end(&format!("sending a reply failed: {e}"));
            self.shutdown();
        }
    }

    pub(super) fn ending(&self) -> bool {
        lock(&self.ended).is_some()
    }

    /// Runs `op`, again and again while the NAS is away for now.
    fn hold<R>(&self, mut op: impl FnMut() -> io::Result<R>) -> io::Result<R> {
        let mut holding = false;
        let r = loop {
            match op() {
                Err(e) if fault_of(&e) == Some(Fault::NasWaiting) && !self.ending() => {}
                r => break r,
            }
            if !holding {
                holding = true;
                self.held.fetch_add(1, Relaxed);
                self.n.holds.fetch_add(1, Relaxed);
            }
            thread::sleep(HOLD_RETRY);
        };
        if holding {
            self.held.fetch_sub(1, Relaxed);
        }
        r
    }

    /// A read's data goes to `read_buf`, which has the request's length.
    fn execute(&self, r: &Request, read_buf: &mut AlignedBuf) -> io::Result<()> {
        let len = r.len as usize;
        let mut parts = (0..len).step_by(MAX_ENGINE_IO).map(|at| (r.from + at as u64, at..len.min(at + MAX_ENGINE_IO)));
        match r.cmd {
            CMD_READ => {
                parts.try_for_each(|(at, part)| self.hold(|| self.engine.read(at, &mut read_buf[part.clone()])))
            }
            CMD_WRITE => {
                let fua = r.flags & CMD_FLAG_FUA != 0;
                parts.try_for_each(|(at, part)| self.hold(|| self.engine.write(at, &r.data[part.clone()], fua)))
            }
            CMD_FLUSH => self.hold(|| self.engine.flush()),
            CMD_TRIM => self.hold(|| self.engine.unmap(r.from, len as u64)),
            _ => Err(io::Error::new(io::ErrorKind::InvalidInput, format!("unknown NBD command {}", r.cmd))),
        }
    }
}

fn errno(e: &io::Error) -> u32 {
    match (fault_of(e), e.kind()) {
        (None, io::ErrorKind::InvalidInput) => EINVAL,
        _ => EIO,
    }
}

fn name(cmd: u16) -> &'static str {
    match cmd {
        CMD_READ => "read",
        CMD_WRITE => "write",
        CMD_FLUSH => "flush",
        CMD_TRIM => "trim",
        _ => "request",
    }
}

pub(super) fn reply_head(cookie: &[u8; 8], error: u32) -> [u8; REPLY_LEN] {
    let mut h = [0u8; REPLY_LEN];
    h[0..4].copy_from_slice(&REPLY_MAGIC.to_be_bytes());
    h[4..8].copy_from_slice(&error.to_be_bytes());
    h[8..16].copy_from_slice(cookie);
    h
}

/// Reads the requests of connection `conn` until it ends, and returns why it did.
fn receive(sh: &Shared, conn: usize, direct: Option<&Direct>) -> String {
    let mut rd = BufReader::with_capacity(64 << 10, &sh.conns[conn].sock);
    loop {
        if let (Some(d), true) = (direct, rd.buffer().len() < REQUEST_LEN) {
            // The reads taken so far start before this thread waits for more requests.
            d.submit();
        }
        let mut h = [0u8; REQUEST_LEN];
        match rd.read_exact(&mut h) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return "the kernel closed the connection".into(),
            Err(e) => return format!("reading a request failed: {e}"),
        }
        let word = |at: usize| u32::from_be_bytes([h[at], h[at + 1], h[at + 2], h[at + 3]]);
        let (magic, ty, len) = (word(0), word(4), word(24));
        if magic != REQUEST_MAGIC {
            return format!("a request with magic {magic:#x}");
        }
        let mut req = Request {
            conn,
            cmd: ty as u16,
            flags: (ty >> 16) as u16,
            cookie: [h[8], h[9], h[10], h[11], h[12], h[13], h[14], h[15]],
            from: u64::from(word(16)) << 32 | u64::from(word(20)),
            len,
            data: AlignedBuf::new(),
            received: Instant::now(),
        };
        if let Some(q) = &sh.qos {
            q.touch();
        }
        match req.cmd {
            CMD_DISC => return "the kernel disconnected the device".into(),
            CMD_READ | CMD_WRITE if len > MAX_REQUEST => return format!("a {} of {len} bytes", name(req.cmd)),
            CMD_WRITE => {
                if let Some(d) = direct {
                    d.submit();
                }
                let full = |queued: &mut usize| *queued > MAX_QUEUED_BYTES && !sh.ending();
                *sh.queued_cv.wait_while(lock(&sh.queued), full).unwrap_or_else(|e| e.into_inner()) += len as usize;
                req.data = sh.write_bufs.take(len as usize);
                if let Err(e) = rd.read_exact(&mut req.data) {
                    return format!("reading a write's data failed: {e}");
                }
                req.received = Instant::now();
            }
            _ => {}
        }
        sh.replied.in_flight.fetch_add(1, Relaxed);
        sh.conns[conn].requests.fetch_add(1, Relaxed);
        if req.cmd != CMD_READ {
            sh.others.push(req);
            continue;
        }
        let left = match direct {
            Some(d) => d.start(sh, req),
            None => Some(req),
        };
        if let Some(req) = left {
            sh.reads.push(req);
        }
    }
}

fn work(sh: &Shared, q: &WorkQueue<Request>) {
    let mut w = q.worker();
    while let Some(mut r) = w.pop() {
        let queued = r.received.elapsed().as_nanos() as u64;
        let mut read_buf = if r.cmd == CMD_READ { sh.replied.take(r.len as usize) } else { AlignedBuf::new() };
        let result = sh.execute(&r, &mut read_buf);
        if r.cmd == CMD_WRITE {
            sh.write_bufs.put(std::mem::take(&mut r.data));
            *lock(&sh.queued) -= r.len as usize;
            sh.queued_cv.notify_all();
        }
        // Before the reply goes out, so that the counters include every request the kernel has an answer to.
        let n = &sh.n;
        n.commands.fetch_add(1, Relaxed);
        n.command_ns.fetch_add(r.received.elapsed().as_nanos() as u64, Relaxed);
        n.queued_ns.fetch_add(queued, Relaxed);
        if r.cmd == CMD_READ {
            n.reads.fetch_add(1, Relaxed);
            n.read_queued_ns.fetch_add(queued, Relaxed);
        }
        let reply = match result {
            Ok(()) => Reply::short(reply_head(&r.cookie, 0)).with_data(read_buf, 0),
            Err(e) => {
                n.errors.fetch_add(1, Relaxed);
                warn!("NBD {} of {} bytes at {} failed: {e}", name(r.cmd), r.len, r.from);
                sh.replied.recycle(read_buf);
                Reply::short(reply_head(&r.cookie, errno(&e)))
            }
        };
        sh.sent(sh.conns[r.conn].out.send(reply));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cachedisk_engine::format::IMAGE_DATA_OFFSET;
    use cachedisk_engine::{FileStorage, FixedNas, HitEnd, ImageParams, MemStorage, Options, Storage, Uuid};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering::SeqCst;

    const SIZE: u64 = 64 << 20;

    /// An engine on a NAS and a cache in memory (write-back, 16 MiB log).
    fn engine(opts: Options) -> (Arc<Engine>, Arc<MemStorage>) {
        let nas = Arc::new(MemStorage::new(SIZE + (1 << 20), 4096));
        let ssd = Arc::new(MemStorage::new(128 << 20, 4096));
        let p = ImageParams {
            image_uuid: Uuid::from_random([7; 16]),
            virtual_size: None,
            label: "t".into(),
            discard: false,
        };
        cachedisk_engine::format_image(&*nas, &p).unwrap();
        cachedisk_engine::create_cache_with_log(&*ssd, Uuid::from_random([9; 16]), 16 << 20).unwrap();
        let (e, _) = Engine::open_device(Arc::new(FixedNas(nas.clone() as Arc<dyn Storage>)), ssd, opts).unwrap();
        let e = Arc::new(e);
        e.start().unwrap();
        (e, nas)
    }

    /// Plays the kernel: sends requests, reads replies.
    struct Kernel {
        s: UnixStream,
    }

    impl Kernel {
        fn send(&mut self, cmd: u16, flags: u16, cookie: u64, from: u64, data: &[u8], len: u32) {
            let mut h = [0u8; REQUEST_LEN];
            h[0..4].copy_from_slice(&REQUEST_MAGIC.to_be_bytes());
            h[4..8].copy_from_slice(&(((flags as u32) << 16) | cmd as u32).to_be_bytes());
            h[8..16].copy_from_slice(&cookie.to_be_bytes());
            h[16..24].copy_from_slice(&from.to_be_bytes());
            h[24..28].copy_from_slice(&len.to_be_bytes());
            self.s.write_all(&h).unwrap();
            self.s.write_all(data).unwrap();
        }

        /// The next reply: cookie, error, and `data_len` bytes of data if it
        /// succeeded.
        fn reply(&mut self, data_len: usize) -> (u64, u32, Vec<u8>) {
            let mut h = [0u8; REPLY_LEN];
            self.s.read_exact(&mut h).unwrap();
            assert_eq!(u32::from_be_bytes(h[0..4].try_into().unwrap()), REPLY_MAGIC);
            let error = u32::from_be_bytes(h[4..8].try_into().unwrap());
            let cookie = u64::from_be_bytes(h[8..16].try_into().unwrap());
            let mut d = vec![0u8; if error == 0 { data_len } else { 0 }];
            self.s.read_exact(&mut d).unwrap();
            (cookie, error, d)
        }
    }

    fn setup(opts: Options) -> (Kernel, Server, Arc<Engine>, Arc<MemStorage>) {
        let (e, nas) = engine(opts);
        let (k, ours) = UnixStream::pair().unwrap();
        let s = Server::start(e.clone(), vec![ours], Tuning::default()).unwrap();
        (Kernel { s: k }, s, e, nas)
    }

    /// A server of `n` connections.
    fn setup_many(n: usize, tuning: Tuning) -> (Vec<Kernel>, Server) {
        let (e, _nas) = engine(Options::default());
        let (mut ks, mut ours) = (Vec::new(), Vec::new());
        for _ in 0..n {
            let (k, o) = UnixStream::pair().unwrap();
            ks.push(Kernel { s: k });
            ours.push(o);
        }
        (ks, Server::start(e, ours, tuning).unwrap())
    }

    #[test]
    fn each_connection_gets_the_replies_of_its_own_requests() {
        for batching in [true, false] {
            let (ks, s) = setup_many(4, Tuning { workers: 3, batching, ..Tuning::default() });
            // Each connection writes its own 64 KiB blocks, then reads them
            // all back at once; all four at the same time.
            let threads: Vec<_> = ks
                .into_iter()
                .enumerate()
                .map(|(c, mut k)| {
                    thread::spawn(move || {
                        let base = c as u64 * (4 << 20);
                        for i in 0..16u64 {
                            let block = vec![(c * 16 + i as usize) as u8; 64 << 10];
                            k.send(CMD_WRITE, 0, ((c as u64) << 32) | i, base + i * (64 << 10), &block, 64 << 10);
                        }
                        for _ in 0..16 {
                            let (cookie, err, _) = k.reply(0);
                            assert_eq!((cookie >> 32, err), (c as u64, 0), "a write's reply on connection {c}");
                        }
                        for i in 0..16u64 {
                            k.send(CMD_READ, 0, ((c as u64) << 32) | (100 + i), base + i * (64 << 10), &[], 64 << 10);
                        }
                        let mut seen = std::collections::HashSet::new();
                        for _ in 0..16 {
                            let (cookie, err, d) = k.reply(64 << 10);
                            assert_eq!((cookie >> 32, err), (c as u64, 0), "a read's reply on connection {c}");
                            let i = (cookie & 0xffff_ffff) - 100;
                            assert!(seen.insert(i), "read {i} answered twice");
                            assert!(d.iter().all(|&b| b == (c * 16 + i as usize) as u8), "read {i} on {c}");
                        }
                        k
                    })
                })
                .collect();
            let ks: Vec<Kernel> = threads.into_iter().map(|t| t.join().unwrap()).collect();
            let t = Instant::now();
            while s.in_flight() != (0, 0) && t.elapsed() < Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(s.in_flight(), (0, 0));
            let (per, replies, rounds) = s.connection_counts();
            assert_eq!(per, vec![32; 4]);
            assert_eq!(replies, 128);
            assert!((1..=128).contains(&rounds), "{rounds} sends");
            assert_eq!(s.stats().commands, 128);
            // The end of one connection ends them all.
            drop(ks);
            let t = Instant::now();
            while s.ended().is_none() && t.elapsed() < Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(s.ended().as_deref(), Some("the kernel closed the connection"));
            s.stop("test over");
        }
    }

    #[test]
    fn reads_writes_flushes_and_trims() {
        let (mut k, s, _e, _nas) = setup(Options::default());
        let data: Vec<u8> = (0..(3 << 20)).map(|i| (i % 251) as u8).collect();
        k.send(CMD_WRITE, CMD_FLAG_FUA, 1, 1 << 20, &data, data.len() as u32);
        assert_eq!(k.reply(0), (1, 0, vec![]));
        k.send(CMD_FLUSH, 0, 2, 0, &[], 0);
        assert_eq!(k.reply(0).1, 0);
        k.send(CMD_READ, 0, 3, 1 << 20, &[], data.len() as u32);
        let (c, err, back) = k.reply(data.len());
        assert_eq!((c, err), (3, 0));
        assert!(back == data);
        k.send(CMD_TRIM, 0, 4, 1 << 20, &[], 1 << 20);
        assert_eq!(k.reply(0).1, 0);
        k.send(CMD_READ, 0, 5, 1 << 20, &[], 4096);
        assert!(k.reply(4096).2.iter().all(|&b| b == 0));
        // A trim of the whole disk, as mkfs sends: far larger than any read
        // or write.
        k.send(CMD_TRIM, 0, 40, 0, &[], SIZE as u32);
        assert_eq!(k.reply(0).1, 0);
        // Past the end, and an unknown command: errors, and the connection
        // goes on.
        k.send(CMD_READ, 0, 6, _e.virtual_size(), &[], 4096);
        assert_eq!(k.reply(4096).1, EINVAL);
        k.send(9, 0, 7, 0, &[], 0);
        assert_eq!(k.reply(0).1, EINVAL);
        k.send(CMD_READ, 0, 8, 0, &[], 512);
        assert_eq!(k.reply(512).1, 0);
        assert_eq!(s.stats().commands, 9);
        assert_eq!(s.errors_and_holds().0, 2);
        // DISC ends the connection.
        k.send(CMD_DISC, 0, 9, 0, &[], 0);
        let t = Instant::now();
        while s.ended().is_none() && t.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(s.ended().as_deref(), Some("the kernel disconnected the device"));
        s.stop("test over");
    }

    #[test]
    fn many_requests_at_once_answer_out_of_order() {
        let (mut k, s, _e, _nas) = setup(Options::default());
        let mut expect = std::collections::HashMap::new();
        for i in 0..64u64 {
            let block = vec![i as u8 + 1; 64 << 10];
            k.send(CMD_WRITE, 0, 1000 + i, i * (64 << 10), &block, block.len() as u32);
            expect.insert(1000 + i, ());
        }
        for _ in 0..64 {
            let (c, err, _) = k.reply(0);
            assert_eq!(err, 0);
            assert!(expect.remove(&c).is_some(), "cookie {c} twice or unknown");
        }
        for i in 0..64u64 {
            k.send(CMD_READ, 0, 2000 + i, i * (64 << 10), &[], 64 << 10);
        }
        let mut seen = 0;
        for _ in 0..64 {
            let (c, err, d) = k.reply(64 << 10);
            assert_eq!(err, 0);
            let i = c - 2000;
            assert!(d.iter().all(|&b| b == i as u8 + 1), "read {i}");
            seen += 1;
        }
        assert_eq!(seen, 64);
        // A worker counts its request done just after the reply went out.
        let t = Instant::now();
        while s.in_flight() != (0, 0) && t.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(s.in_flight(), (0, 0));
        s.stop("test over");
    }

    #[test]
    fn requests_are_held_while_the_nas_is_away_for_now() {
        let opts = Options {
            nas_wait: Duration::from_millis(300),
            nas_fail_fast: Duration::from_secs(30),
            nas_probe_interval: Duration::from_millis(50),
            ..Options::default()
        };
        let (mut k, s, _e, nas) = setup(opts);
        // Nothing is cached: reads need the NAS, which fails for 1.5 s.
        nas.faults.fail_reads.store(true, SeqCst);
        k.send(CMD_READ, 0, 1, 8 << 20, &[], 4096);
        let t = Instant::now();
        thread::sleep(Duration::from_millis(1500));
        assert_eq!(s.in_flight(), (1, 1), "the read is held");
        nas.faults.fail_reads.store(false, SeqCst);
        let (c, err, _) = k.reply(4096);
        assert_eq!((c, err), (1, 0), "the held read succeeded once the NAS was back");
        assert!(t.elapsed() >= Duration::from_millis(1500));
        assert_eq!(s.errors_and_holds(), (0, 1));
        s.stop("test over");
    }

    #[test]
    fn a_nas_that_stays_away_fails_held_requests() {
        let opts = Options {
            nas_wait: Duration::from_millis(200),
            nas_fail_fast: Duration::from_millis(1200),
            nas_probe_interval: Duration::from_millis(50),
            ..Options::default()
        };
        let (mut k, s, _e, nas) = setup(opts);
        nas.faults.fail_reads.store(true, SeqCst);
        k.send(CMD_READ, 0, 1, 8 << 20, &[], 4096);
        let t = Instant::now();
        let (c, err, _) = k.reply(4096);
        assert_eq!((c, err), (1, EIO));
        assert!(t.elapsed() >= Duration::from_millis(1000), "{:?}", t.elapsed());
        assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
        s.stop("test over");
    }

    /// A fresh directory for one test's files.
    fn test_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cachedisk-nbd-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// `len` bytes that differ from block to block.
    fn random(len: usize) -> Vec<u8> {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut v = Vec::with_capacity(len);
        while v.len() < len {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            v.extend_from_slice(&x.to_le_bytes());
        }
        v.truncate(len);
        v
    }

    /// An engine whose cache is a file in `dir` (no write log), so that reads
    /// of cache hits can be read straight from it, on a NAS holding `data`.
    /// Also the cache file's path.
    fn file_engine(dir: &Path, data: &[u8]) -> (Arc<Engine>, PathBuf) {
        let nas = Arc::new(MemStorage::new(SIZE + IMAGE_DATA_OFFSET, 4096));
        let p = ImageParams {
            image_uuid: Uuid::from_random([7; 16]),
            virtual_size: None,
            label: "t".into(),
            discard: false,
        };
        cachedisk_engine::format_image(&*nas, &p).unwrap();
        nas.write_at(IMAGE_DATA_OFFSET, data).unwrap();
        let path = dir.join("cache");
        let ssd = Arc::new(FileStorage::create(&path, 128 << 20, 4096).unwrap());
        cachedisk_engine::create_cache(&*ssd, Uuid::from_random([9; 16])).unwrap();
        let (e, _) = Engine::open_device(Arc::new(FixedNas(nas as Arc<dyn Storage>)), ssd, Options::default()).unwrap();
        let e = Arc::new(e);
        e.start().unwrap();
        (e, path)
    }

    /// A server of `n` connections on `e`.
    fn serve(e: &Arc<Engine>, n: usize, tuning: Tuning) -> (Vec<Kernel>, Server) {
        let (mut ks, mut ours) = (Vec::new(), Vec::new());
        for _ in 0..n {
            let (k, o) = UnixStream::pair().unwrap();
            ks.push(Kernel { s: k });
            ours.push(o);
        }
        (ks, Server::start(e.clone(), ours, tuning).unwrap())
    }

    /// Waits for every request to be answered and counted.
    fn settle(s: &Server) {
        let t = Instant::now();
        while s.in_flight() != (0, 0) && t.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(s.in_flight(), (0, 0));
    }

    /// Whether this system lets the server read the cache file through an
    /// io_uring; some containers forbid it, and then the workers read.
    fn direct_reads_allowed(s: &Server) -> bool {
        if s.direct_reads().is_none() {
            eprintln!("io_uring is not available here: the direct reads were not tested");
            return false;
        }
        true
    }

    #[test]
    fn reads_wholly_in_the_cache_are_read_straight_from_the_cache_file() {
        const PART: u64 = 2 << 20;
        const READ: u64 = 64 << 10;
        let dir = test_dir("direct");
        let data = Arc::new(random(6 << 20));
        let (e, _) = file_engine(&dir, &data);
        let (ks, s) = serve(&e, 3, Tuning { direct: Some(16), ..Tuning::default() });
        if !direct_reads_allowed(&s) {
            s.stop("test over");
            return;
        }
        assert_eq!(s.direct_reads(), Some(16));
        // Each connection reads its own part twice: the first time from the
        // NAS (the workers fill the cache), the second from the cache file.
        // All three at once; each reply comes on its own connection.
        let threads: Vec<_> = ks
            .into_iter()
            .enumerate()
            .map(|(c, mut k)| {
                let data = data.clone();
                thread::spawn(move || {
                    for round in 0..2u64 {
                        for i in 0..PART / READ {
                            let cookie = ((c as u64) << 32) | (round << 16) | i;
                            k.send(CMD_READ, 0, cookie, c as u64 * PART + i * READ, &[], READ as u32);
                        }
                        for _ in 0..PART / READ {
                            let (cookie, err, d) = k.reply(READ as usize);
                            assert_eq!((cookie >> 32, (cookie >> 16) & 0xffff, err), (c as u64, round, 0));
                            let at = (c as u64 * PART + (cookie & 0xffff) * READ) as usize;
                            assert!(d == data[at..at + READ as usize], "read at {at}, round {round}");
                        }
                    }
                    k
                })
            })
            .collect();
        let mut ks: Vec<Kernel> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        settle(&s);
        let t = s.stats();
        assert!(t.direct_reads > 0, "no read was read directly");
        assert_eq!(t.direct_reads + t.reads, 3 * 2 * PART / READ, "every read was answered once");
        assert_eq!(t.commands, t.reads, "direct reads are not counted as commands");
        // One read of many pieces, and one not in whole 4 KiB blocks (the
        // workers read that).
        let k = &mut ks[0];
        let before = s.stats();
        k.send(CMD_READ, 0, 7, 0, &[], 2 << 20);
        let (c, err, d) = k.reply(2 << 20);
        assert!((c, err) == (7, 0) && d == data[..2 << 20]);
        k.send(CMD_READ, 0, 8, 512, &[], 1024);
        let (c, err, d) = k.reply(1024);
        assert!((c, err) == (8, 0) && d == data[512..1536]);
        settle(&s);
        let t = s.stats().since(&before);
        assert_eq!((t.direct_reads, t.reads), (1, 1));
        s.stop("test over");
        let t = Instant::now();
        e.close().unwrap();
        assert!(t.elapsed() < Duration::from_secs(5), "a direct read was left planned");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_past_the_limit_go_to_the_workers() {
        let dir = test_dir("direct-limit");
        let data = random(4 << 20);
        let (e, _) = file_engine(&dir, &data);
        let (mut ks, s) = serve(&e, 1, Tuning { direct: Some(1), ..Tuning::default() });
        if !direct_reads_allowed(&s) {
            s.stop("test over");
            return;
        }
        let k = &mut ks[0];
        k.send(CMD_READ, 0, 1, 0, &[], 4 << 20);
        assert!(k.reply(4 << 20).2 == data);
        settle(&s);
        let before = s.stats();
        // Many at once, at most one of them read directly at a time.
        for i in 0..512u64 {
            k.send(CMD_READ, 0, i, (i * 7 % 1024) * 4096, &[], 4096);
        }
        for _ in 0..512 {
            let (i, err, d) = k.reply(4096);
            let at = ((i * 7 % 1024) * 4096) as usize;
            assert!(err == 0 && d == data[at..at + 4096], "read {i}");
        }
        settle(&s);
        let t = s.stats().since(&before);
        assert!(t.direct_reads > 0, "no read was read directly");
        assert_eq!(t.direct_reads + t.reads, 512);
        s.stop("test over");
        e.close().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn direct_reads_that_end_together_are_answered_together() {
        let dir = test_dir("direct-together");
        let data = random(4 << 20);
        let (e, _) = file_engine(&dir, &data);
        let (mut ks, s) = serve(&e, 1, Tuning { direct: Some(0), ..Tuning::default() });
        if !direct_reads_allowed(&s) {
            s.stop("test over");
            return;
        }
        let k = &mut ks[0];
        k.send(CMD_READ, 0, 1, 0, &[], 4 << 20);
        assert!(k.reply(4 << 20).2 == data);
        settle(&s);
        let (before, (_, replies_before, sends_before)) = (s.stats(), s.connection_counts());
        // 256 requests in one go: the connection's thread takes them all in
        // before it hands the kernel their reads, which end close together.
        let mut burst = Vec::new();
        for i in 0..256u64 {
            burst.extend_from_slice(&REQUEST_MAGIC.to_be_bytes());
            burst.extend_from_slice(&u32::from(CMD_READ).to_be_bytes());
            burst.extend_from_slice(&i.to_be_bytes());
            burst.extend_from_slice(&((i * 13 % 1024) * 4096).to_be_bytes());
            burst.extend_from_slice(&4096u32.to_be_bytes());
        }
        assert_eq!(burst.len(), 256 * REQUEST_LEN);
        k.s.write_all(&burst).unwrap();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..256 {
            let (i, err, d) = k.reply(4096);
            let at = ((i * 13 % 1024) * 4096) as usize;
            assert!(err == 0 && d == data[at..at + 4096], "read {i}");
            assert!(seen.insert(i), "read {i} answered twice");
        }
        settle(&s);
        let t = s.stats().since(&before);
        assert_eq!((t.direct_reads, t.reads), (256, 0), "all read directly, with no limit");
        let (_, replies, sends) = s.connection_counts();
        let (replies, sends) = (replies - replies_before, sends - sends_before);
        assert_eq!(replies, 256);
        assert!(sends < replies, "{sends} sends for {replies} replies: each went out alone");
        s.stop("test over");
        e.close().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn large_reads_go_to_the_workers_while_others_are_in_flight() {
        let dir = test_dir("direct-large");
        let data = random(8 << 20);
        let (e, _) = file_engine(&dir, &data);
        let (mut ks, s) = serve(&e, 1, Tuning { direct: Some(16), ..Tuning::default() });
        if !direct_reads_allowed(&s) {
            s.stop("test over");
            return;
        }
        let k = &mut ks[0];
        k.send(CMD_READ, 0, 1, 0, &[], 8 << 20);
        assert!(k.reply(8 << 20).2 == data);
        settle(&s);
        let check = |i: u64, len: usize, d: &[u8]| {
            let at = (i as usize % 8) << 20;
            assert!(d == &data[at..at + len], "read {i}");
        };
        // One at a time, large or not, each is read directly.
        let before = s.stats();
        for (i, len) in [(0u64, 128usize << 10), (1, 1 << 20), (2, 64 << 10)] {
            k.send(CMD_READ, 0, i, (i % 8) << 20, &[], len as u32);
            let (c, err, d) = k.reply(len);
            assert_eq!((c, err), (i, 0));
            check(i, len, &d);
        }
        settle(&s);
        let t = s.stats().since(&before);
        assert_eq!((t.direct_reads, t.reads, t.direct_large), (3, 0, 0));
        // Eight 1 MiB reads at once, their replies not taken until all eight
        // are in: the first two are read directly (one other in flight at
        // most), the other six by the workers.
        let (before, taken) = (s.stats(), s.connection_counts().0[0]);
        for i in 0..8u64 {
            k.send(CMD_READ, 0, 10 + i, i << 20, &[], 1 << 20);
        }
        let t0 = Instant::now();
        while s.connection_counts().0[0] < taken + 8 {
            assert!(t0.elapsed() < Duration::from_secs(5), "the requests were not taken");
            thread::sleep(Duration::from_millis(1));
        }
        for _ in 0..8 {
            let (c, err, d) = k.reply(1 << 20);
            assert_eq!(err, 0);
            check(c - 10, 1 << 20, &d);
        }
        settle(&s);
        let t = s.stats().since(&before);
        assert_eq!((t.direct_reads, t.reads, t.direct_large), (2, 6, 6));
        // Reads of 64 KiB are not large: eight at once are all read directly.
        let before = s.stats();
        for i in 0..8u64 {
            k.send(CMD_READ, 0, 20 + i, i << 20, &[], 64 << 10);
        }
        for _ in 0..8 {
            let (c, err, d) = k.reply(64 << 10);
            assert_eq!(err, 0);
            check(c - 20, 64 << 10, &d);
        }
        settle(&s);
        let t = s.stats().since(&before);
        assert_eq!((t.direct_reads, t.reads, t.direct_large), (8, 0, 0));
        s.stop("test over");
        e.close().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_lone_direct_read_starts_at_once() {
        let dir = test_dir("direct-lone");
        let data = random(1 << 20);
        let (e, _) = file_engine(&dir, &data);
        let (mut ks, s) = serve(&e, 1, Tuning { direct: Some(0), ..Tuning::default() });
        if !direct_reads_allowed(&s) {
            s.stop("test over");
            return;
        }
        let k = &mut ks[0];
        k.send(CMD_READ, 0, 1, 0, &[], 1 << 20);
        assert!(k.reply(1 << 20).2 == data);
        settle(&s);
        // One at a time: the connection's thread hands each read to the
        // kernel before it waits for the next request. Left for the
        // completion thread's next look, each would take half a second.
        let t = Instant::now();
        for i in 0..20u64 {
            k.send(CMD_READ, 0, i, i * 4096, &[], 4096);
            let (c, err, d) = k.reply(4096);
            assert!((c, err) == (i, 0) && d == data[i as usize * 4096..(i as usize + 1) * 4096]);
        }
        assert!(t.elapsed() < Duration::from_secs(3), "20 reads one at a time took {:?}", t.elapsed());
        settle(&s);
        assert_eq!(s.stats().direct_reads, 20);
        s.stop("test over");
        e.close().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_cache_read_is_answered_from_the_nas() {
        let dir = test_dir("direct-fail");
        let data = random(4 << 20);
        let (e, path) = file_engine(&dir, &data);
        let (mut ks, s) = serve(&e, 1, Tuning { direct: Some(16), ..Tuning::default() });
        if !direct_reads_allowed(&s) {
            s.stop("test over");
            return;
        }
        let k = &mut ks[0];
        k.send(CMD_READ, 0, 1, 0, &[], 1 << 20);
        assert!(k.reply(1 << 20).2 == data[..1 << 20]);
        settle(&s);
        // Cut the cache file where the block at 512 KiB is: reading it fails.
        let mut pieces = Vec::new();
        let plan = e.plan_hits(512 << 10, 4096, &mut pieces).expect("the block is cached");
        let cut = pieces[0].dev_off;
        e.finish_hits(plan, HitEnd::Dropped);
        std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(cut).unwrap();
        let (before, engine_before) = (s.stats(), e.stats());
        k.send(CMD_READ, 0, 2, 512 << 10, &[], 4096);
        let (c, err, d) = k.reply(4096);
        assert!((c, err) == (2, 0) && d == data[512 << 10..(512 << 10) + 4096], "the NAS's data");
        settle(&s);
        let (t, n) = (s.stats().since(&before), e.stats().since(&engine_before));
        assert_eq!((t.direct_reads, t.reads, t.commands), (0, 1, 1), "the workers answered it");
        assert_eq!(n.ssd_read_errors, 1);
        assert!(n.miss_bytes >= 4096, "read from the NAS");
        assert_eq!(s.errors_and_holds().0, 0, "no error went to the kernel");
        s.stop("test over");
        e.close().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stop_with_direct_reads_in_flight_ends_them_all() {
        let dir = test_dir("direct-stop");
        let data = random(4 << 20);
        let (e, _) = file_engine(&dir, &data);
        let (mut ks, s) = serve(&e, 2, Tuning { direct: Some(0), ..Tuning::default() });
        if !direct_reads_allowed(&s) {
            s.stop("test over");
            return;
        }
        assert_eq!(s.direct_reads(), Some(0));
        ks[0].send(CMD_READ, 0, 1, 0, &[], 4 << 20);
        assert!(ks[0].reply(4 << 20).2 == data);
        // Far more replies than the sockets hold, none of them taken: the
        // senders block, and reads keep starting behind them.
        for k in &mut ks {
            for i in 0..1024u64 {
                k.send(CMD_READ, 0, i, (i % 64) * (64 << 10), &[], 64 << 10);
            }
        }
        thread::sleep(Duration::from_millis(200));
        assert!(s.stats().direct_reads > 0);
        let t = Instant::now();
        s.stop("test over");
        e.close().unwrap();
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}: a direct read was left planned", t.elapsed());
        drop(ks);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_a_cache_file_every_read_goes_to_the_workers() {
        let (e, _nas) = engine(Options::default());
        let (mut ks, s) = serve(&e, 1, Tuning { direct: Some(16), ..Tuning::default() });
        assert_eq!(s.direct_reads(), None);
        let k = &mut ks[0];
        let data = random(256 << 10);
        k.send(CMD_WRITE, 0, 1, 0, &data, data.len() as u32);
        assert_eq!(k.reply(0).1, 0);
        for i in 2..4 {
            k.send(CMD_READ, 0, i, 0, &[], data.len() as u32);
            assert!(k.reply(data.len()).2 == data);
        }
        settle(&s);
        assert_eq!((s.stats().direct_reads, s.stats().reads), (0, 2));
        s.stop("test over");
    }

    /// Not a test: how fast reads of cached data go, with and without
    /// direct reads, with the cache on a real file or device, from a client
    /// that keeps BENCH_QD reads in flight. Run by hand (as root for a
    /// block device):
    ///
    /// BENCH_CACHE=/dev/loop0 cargo test -p cachedisk --release bench_cached_reads -- --ignored --nocapture
    ///
    /// Also BENCH_QD (32), BENCH_BS (4096), BENCH_SECS (3), BENCH_SPAN_MIB
    /// (256), BENCH_ROUNDS (2), BENCH_WORKERS (32), BENCH_MODES
    /// ("workers,direct").
    #[test]
    #[ignore]
    fn bench_cached_reads() {
        use std::sync::mpsc;
        let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
        let path = PathBuf::from(env("BENCH_CACHE", ""));
        assert!(!path.as_os_str().is_empty(), "set BENCH_CACHE to a file or device for the cache");
        let qd: usize = env("BENCH_QD", "32").parse().unwrap();
        let bs: u32 = env("BENCH_BS", "4096").parse().unwrap();
        let secs: f64 = env("BENCH_SECS", "3").parse().unwrap();
        let span: u64 = env("BENCH_SPAN_MIB", "256").parse::<u64>().unwrap() << 20;
        let rounds: usize = env("BENCH_ROUNDS", "2").parse().unwrap();
        let workers: usize = env("BENCH_WORKERS", "32").parse().unwrap();
        let modes = env("BENCH_MODES", "workers,direct");
        let nas = Arc::new(MemStorage::new(span + IMAGE_DATA_OFFSET, 4096));
        let p = ImageParams {
            image_uuid: Uuid::from_random([7; 16]),
            virtual_size: None,
            label: "t".into(),
            discard: false,
        };
        cachedisk_engine::format_image(&*nas, &p).unwrap();
        let (ssd, how) = cachedisk_engine::unix::open_cache_file(&path).unwrap();
        eprintln!("cache {}: {how:?}", path.display());
        let ssd = Arc::new(ssd);
        cachedisk_engine::create_cache(&*ssd, Uuid::from_random([9; 16])).unwrap();
        let (e, _) = Engine::open_device(Arc::new(FixedNas(nas as Arc<dyn Storage>)), ssd, Options::default()).unwrap();
        let e = Arc::new(e);
        e.start().unwrap();
        let mut buf = vec![0u8; 1 << 20];
        for off in (0..span).step_by(1 << 20) {
            e.read(off, &mut buf).unwrap();
        }
        let cpu = || {
            let st = std::fs::read_to_string("/proc/self/stat").unwrap();
            let f: Vec<&str> = st.rsplit(')').next().unwrap().split_whitespace().collect();
            (f[11].parse::<u64>().unwrap() + f[12].parse::<u64>().unwrap()) as f64 / 100.0
        };
        for round in 0..rounds {
            for mode in modes.split(',') {
                let direct = match mode {
                    "workers" => None,
                    "direct" => Some(16),
                    m => match m.strip_prefix("direct") {
                        Some(n) => Some(n.parse().expect("direct<limit>")),
                        None => panic!("mode {m}: workers, direct or direct<limit>"),
                    },
                };
                let (mut ks, s) = serve(&e, 1, Tuning { workers, batching: true, direct, ..Tuning::default() });
                let k = ks.pop().unwrap();
                let mut rd = Kernel { s: k.s.try_clone().unwrap() };
                let (credit, credits) = mpsc::channel::<()>();
                for _ in 0..qd {
                    credit.send(()).unwrap();
                }
                let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let sender = {
                    let stop = stop.clone();
                    let mut k = k;
                    thread::spawn(move || {
                        let (mut x, mut sent) = (0x9e37_79b9_7f4a_7c15u64 ^ round as u64, 0u64);
                        let blocks = span / u64::from(bs);
                        while credits.recv().is_ok() && !stop.load(SeqCst) {
                            x ^= x << 13;
                            x ^= x >> 7;
                            x ^= x << 17;
                            k.send(CMD_READ, 0, sent, (x % blocks) * u64::from(bs), &[], bs);
                            sent += 1;
                        }
                        (k, sent)
                    })
                };
                let before = s.stats();
                let (c0, t0) = (cpu(), Instant::now());
                let mut got = 0u64;
                while t0.elapsed().as_secs_f64() < secs {
                    let (_, err, _) = rd.reply(bs as usize);
                    assert_eq!(err, 0);
                    got += 1;
                    let _ = credit.send(());
                }
                let el = t0.elapsed().as_secs_f64();
                let used = cpu() - c0;
                stop.store(true, SeqCst);
                drop(credit);
                let (_k, sent) = sender.join().unwrap();
                for _ in got..sent {
                    rd.reply(bs as usize);
                }
                settle(&s);
                let t = s.stats().since(&before);
                let (_, replies, sends) = s.connection_counts();
                eprintln!(
                    "round {round} {mode:>7}: {:>8.0} reads/s, {:>5.0} MiB/s, CPU {:>4.0}%, {:.2} replies per send, \
                     direct {} / workers {}",
                    got as f64 / el,
                    got as f64 * f64::from(bs) / el / 1048576.0,
                    used / el * 100.0,
                    replies as f64 / sends.max(1) as f64,
                    t.direct_reads,
                    t.reads
                );
                s.stop("bench over");
            }
        }
        e.close().unwrap();
    }
}
