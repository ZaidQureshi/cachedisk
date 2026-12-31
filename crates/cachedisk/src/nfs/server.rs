//! Serves the engine's disk to the operating system's own NFS client as one
//! file in one directory: NFSv3 (RFC 1813) and its MOUNT protocol, over ONC
//! RPC (RFC 5531) on a stream socket, a Unix socket that only root can open.
//!
//! The file, `disk.img`, is the disk: its size is the disk's size, and its
//! bytes are the disk's bytes. Nothing can be made, removed or renamed, and
//! only root (AUTH_SYS uid 0) may read or write the file. The attributes
//! never change, not even the times, so the client keeps what it has cached
//! across a restart of this server.
//!
//! Reads go to workers of their own and writes and commits to others, as in
//! the NBD server; every other request is answered by the thread that read
//! it, so the client always hears back at once. A request that finds the NAS
//! away for now (the engine's NasWaiting, after `nas_wait`) is answered "try
//! later" (NFS3ERR_JUKEBOX): the client sends it again after 4 seconds, then
//! after up to 30, and with the `mutejukebox` mount option it never calls the
//! server unresponsive (holding the request instead would, after 30 seconds
//! without an answer, and could put up a dialog that offers to disconnect).
//! Once the engine gives up on the NAS (NasDown) the request fails (EIO).
//!
//! Unstable writes are answered once they are in the write log, which keeps
//! them through a crash of this program: the write verifier stays the same
//! for as long as the machine runs with the same volume and cache, so a
//! serve started after a crash takes over the mount, and the client need
//! not send again the writes it had not committed yet.

use super::xdr::{pad, Dec, Enc, Short};
use crate::outbox::{self, Outbox, Reply};
use cachedisk_engine::align::{AlignedBuf, BufPool};
use cachedisk_engine::{fault_of, Engine, Fault};
use iscsi_target::{debug, info, warn, TargetStats};
use std::collections::BTreeSet;
use std::io::{self, BufReader, Read};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use work_queue::WorkQueue;

pub(crate) const NFS_PROG: u32 = 100_003;
pub(crate) const MOUNT_PROG: u32 = 100_005;

pub(crate) const FILE_NAME: &str = "disk.img";
/// The directory that holds the file, as the mount names it.
pub(crate) const EXPORT: &str = "/cachedisk";

/// The largest read or write, which is also the most that Apple's client uses.
pub(crate) const MAX_IO: u32 = 1 << 20;

/// Caps the client's writes: Apple's builds each in the kernel's scarce 16 KB network buffers.
pub(crate) const WRITE_PREF: u32 = 128 << 10;

/// A write of MAX_IO with its header.
const MAX_RECORD: usize = MAX_IO as usize + (64 << 10);

/// The largest buffer of the small pool.
const SMALL_RECORD: usize = 64 << 10;

/// Bytes of writes that wait for the workers, past which the readers wait too.
const MAX_QUEUED_BYTES: usize = 256 << 20;

/// macOS gives local sockets 8 KiB, in which a 1 MiB read would take 128 steps.
const SOCKET_BUFFER: i32 = 4 << 20;

const SECTOR: usize = 512;

const NFS3_OK: u32 = 0;
const NFS3ERR_NOENT: u32 = 2;
const NFS3ERR_IO: u32 = 5;
const NFS3ERR_ACCES: u32 = 13;
const NFS3ERR_NOTDIR: u32 = 20;
const NFS3ERR_ISDIR: u32 = 21;
const NFS3ERR_INVAL: u32 = 22;
const NFS3ERR_FBIG: u32 = 27;
const NFS3ERR_STALE: u32 = 70;
const NFS3ERR_BADHANDLE: u32 = 10_001;
const NFS3ERR_JUKEBOX: u32 = 10_008;

const UNSTABLE: u32 = 0;
const FILE_SYNC: u32 = 2;

const PROC_GETATTR: u32 = 1;
const PROC_SETATTR: u32 = 2;
const PROC_LOOKUP: u32 = 3;
const PROC_ACCESS: u32 = 4;
const PROC_READLINK: u32 = 5;
const PROC_READ: u32 = 6;
const PROC_WRITE: u32 = 7;
const PROC_CREATE: u32 = 8;
const PROC_RENAME: u32 = 14;
const PROC_LINK: u32 = 15;
const PROC_READDIR: u32 = 16;
const PROC_READDIRPLUS: u32 = 17;
const PROC_FSSTAT: u32 = 18;
const PROC_FSINFO: u32 = 19;
const PROC_COMMIT: u32 = 21;

const ACCESS_READ: u32 = 0x01;
const ACCESS_LOOKUP: u32 = 0x02;
const ACCESS_MODIFY: u32 = 0x04;
const ACCESS_EXTEND: u32 = 0x08;
const ACCESS_EXECUTE: u32 = 0x20;

/// How a call that reached the server was accepted.
const SUCCESS: u32 = 0;
const PROG_UNAVAIL: u32 = 1;
const PROG_MISMATCH: u32 = 2;
const PROC_UNAVAIL: u32 = 3;
const GARBAGE_ARGS: u32 = 4;

const AUTH_NONE: u32 = 0;
const AUTH_SYS: u32 = 1;
const AUTH_TOOWEAK: u32 = 5;

/// The directory and the file, in file handles and as file ids.
const ROOT_ID: u64 = 1;
const FILE_ID: u64 = 2;

/// Of every attribute: 2026-01-01.
const TIME: u32 = 1_767_225_600;

/// Why a call is not done: its status, and the object whose attributes the answer shows.
type Refusal = (u32, Option<u64>);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the client knows the disk by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    /// Starts every file handle: those of another volume are stale here.
    pub key: [u8; 8],
    pub fsid: u64,
    /// Has to change when unstable writes may have been lost.
    pub verifier: [u8; 8],
}

impl Identity {
    /// `boot` names the time since the machine started.
    pub(crate) fn new(volume: &[u8; 16], cache: &[u8; 16], boot: &[u8]) -> Identity {
        let id = u128::from_be_bytes(*volume);
        // FNV-1a.
        let mut verifier = 0xcbf2_9ce4_8422_2325_u64;
        for &b in [b"cachedisk write verifier", boot, volume, cache].into_iter().flatten() {
            verifier = (verifier ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
        Identity { key: ((id >> 64) as u64).to_be_bytes(), fsid: id as u64, verifier: verifier.to_be_bytes() }
    }
}

/// A data call for a worker.
enum Op {
    Read {
        off: u64,
        count: u32,
    },
    /// The data is at `at` in the call's record.
    Write {
        off: u64,
        stable: u32,
        at: usize,
        len: usize,
    },
    Commit,
}

struct Call {
    conn: Arc<Conn>,
    xid: u32,
    op: Op,
    rec: AlignedBuf,
    received: Instant,
}

struct Conn {
    sock: UnixStream,
    out: Outbox,
    pools: Arc<Pools>,
}

impl Conn {
    fn close(&self) {
        let _ = self.sock.shutdown(Shutdown::Both);
    }

    /// Sends a reply that the thread reading the connection made.
    fn send(&self, mut head: Enc) -> io::Result<()> {
        finish(&mut head, 0);
        self.out.send(Reply::long(head.buf).uncounted())
    }

    /// Sends a worker's reply; `data` is what was read.
    fn send_data(&self, mut head: Enc, data: Option<AlignedBuf>) -> io::Result<()> {
        let len = data.as_ref().map_or(0, |d| d.len());
        finish(&mut head, len);
        let reply = Reply::long(head.buf);
        self.out.send(match data {
            Some(d) => reply.with_data(d, pad(len).len()),
            None => reply,
        })
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        let (replies, sends) = self.out.counts();
        self.pools.replies.fetch_add(replies, Relaxed);
        self.pools.sends.fetch_add(sends, Relaxed);
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Tuning {
    /// Threads for reads, and as many again for writes and commits.
    pub workers: usize,
    /// See [`Outbox`].
    pub batching: bool,
}

impl Default for Tuning {
    fn default() -> Tuning {
        Tuning { workers: 2, batching: true }
    }
}

/// The buffers of records and replies, and what the connections report back.
struct Pools {
    small: BufPool,
    large: BufPool,
    /// Data calls taken and not yet answered.
    in_flight: AtomicUsize,
    /// Replies on the connections that ended, and the rounds they were sent in.
    replies: AtomicU64,
    sends: AtomicU64,
}

impl Pools {
    fn of(&self, size: usize) -> &BufPool {
        if size <= SMALL_RECORD {
            &self.small
        } else {
            &self.large
        }
    }

    fn take(&self, len: usize) -> AlignedBuf {
        self.of(len).take(len)
    }
}

impl outbox::Done for Pools {
    fn replied(&self, n: usize) {
        self.in_flight.fetch_sub(n, Relaxed);
    }

    fn recycle(&self, buf: AlignedBuf) {
        if buf.capacity() > 0 {
            self.of(buf.capacity()).put(buf);
        }
    }
}

struct Shared {
    engine: Arc<Engine>,
    size: u64,
    id: Identity,
    reads: WorkQueue<Call>,
    others: WorkQueue<Call>,
    /// Bytes of writes that wait for a worker, and that they became fewer.
    queued: Mutex<usize>,
    queued_cv: Condvar,
    stopping: AtomicBool,
    conns: Mutex<Vec<Arc<Conn>>>,
    readers: Mutex<Vec<JoinHandle<()>>>,
    pools: Arc<Pools>,
    batching: bool,
    /// Held alone by a write of partial sectors, which reads them first.
    order: RwLock<()>,
    /// The users refused so far: each is logged once.
    refused: Mutex<BTreeSet<u32>>,
    /// Of the data calls.
    stats: Mutex<TargetStats>,
    errors: AtomicU64,
    /// Data calls answered "try later".
    retries: AtomicU64,
    connections: AtomicU64,
}

/// The NFS server of one disk. Dropping it stops it.
pub(crate) struct Server {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
    listener: Option<(JoinHandle<()>, PathBuf)>,
}

impl Server {
    pub(crate) fn start(engine: Arc<Engine>, id: Identity, tuning: Tuning) -> io::Result<Server> {
        let shared = Arc::new(Shared {
            size: engine.virtual_size(),
            engine,
            id,
            reads: WorkQueue::new(),
            others: WorkQueue::new(),
            queued: Mutex::default(),
            queued_cv: Condvar::new(),
            stopping: AtomicBool::new(false),
            conns: Mutex::default(),
            readers: Mutex::default(),
            pools: Arc::new(Pools {
                small: BufPool::new(256, SMALL_RECORD),
                large: BufPool::new(64, MAX_RECORD),
                in_flight: AtomicUsize::new(0),
                replies: AtomicU64::new(0),
                sends: AtomicU64::new(0),
            }),
            batching: tuning.batching,
            order: RwLock::default(),
            refused: Mutex::default(),
            stats: Mutex::default(),
            errors: AtomicU64::new(0),
            retries: AtomicU64::new(0),
            connections: AtomicU64::new(0),
        });
        let mut server = Server { shared, workers: Vec::new(), listener: None };
        for _ in 0..tuning.workers.max(1) {
            for name in ["nfs-read", "nfs-exec"] {
                let sh = server.shared.clone();
                let work = move || work(&sh, if name == "nfs-read" { &sh.reads } else { &sh.others });
                server.workers.push(thread::Builder::new().name(name.into()).spawn(work)?);
            }
        }
        Ok(server)
    }

    /// Accepts connections on `listener`, which is bound at `path`.
    pub(crate) fn listen(&mut self, listener: UnixListener, path: PathBuf) -> io::Result<()> {
        let sh = self.shared.clone();
        let accept = move || {
            for s in listener.incoming() {
                if sh.stopping.load(Relaxed) {
                    break;
                }
                match s.map(|s| start_reader(&sh, s)) {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => warn!("cannot serve an NFS connection: {e}"),
                    Err(e) => {
                        warn!("accepting an NFS connection failed: {e}");
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        };
        self.listener = Some((thread::Builder::new().name("nfs-accept".into()).spawn(accept)?, path));
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn connection(&self, s: UnixStream) -> io::Result<()> {
        start_reader(&self.shared, s)
    }

    pub(crate) fn stats(&self) -> TargetStats {
        *lock(&self.shared.stats)
    }

    /// Data calls taken and not yet answered.
    #[cfg(test)]
    pub(crate) fn in_flight(&self) -> usize {
        self.shared.pools.in_flight.load(Relaxed)
    }

    /// Calls that failed, and data calls answered "try later".
    pub(crate) fn errors_and_retries(&self) -> (u64, u64) {
        (self.shared.errors.load(Relaxed), self.shared.retries.load(Relaxed))
    }

    /// Connections made so far.
    pub(crate) fn connections(&self) -> u64 {
        self.shared.connections.load(Relaxed)
    }

    /// Ends the connections and the threads. Calls that are still open get no answer: a client that stays
    /// mounted sends them again to the next server.
    pub(crate) fn stop(mut self) {
        self.shut();
        let p = &self.shared.pools;
        let (replies, sends) = (p.replies.load(Relaxed), p.sends.load(Relaxed));
        if replies > 0 {
            info!("NFS: {replies} replies in {sends} sends");
        }
    }

    fn shut(&mut self) {
        let sh = &self.shared;
        sh.stopping.store(true, Relaxed);
        if let Some((thread, path)) = self.listener.take() {
            // Wakes it, to see the flag.
            let _ = UnixStream::connect(path);
            let _ = thread.join();
        }
        for c in lock(&sh.conns).drain(..) {
            c.close();
        }
        drop((sh.reads.close_and_take(), sh.others.close_and_take()));
        sh.queued_cv.notify_all();
        // Not under the lock while joining.
        let readers = std::mem::take(&mut *lock(&sh.readers));
        for t in readers.into_iter().chain(self.workers.drain(..)) {
            let _ = t.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shut();
    }
}

fn big_buffers(s: &UnixStream) {
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn setsockopt(fd: i32, level: i32, name: i32, value: *const std::ffi::c_void, len: u32) -> i32;
    }
    // SOL_SOCKET, SO_SNDBUF and SO_RCVBUF.
    #[cfg(target_os = "linux")]
    const OPTS: (i32, [i32; 2]) = (1, [7, 8]);
    #[cfg(not(target_os = "linux"))]
    const OPTS: (i32, [i32; 2]) = (0xffff, [0x1001, 0x1002]);
    for name in OPTS.1 {
        // SAFETY: an open socket, and a pointer to an integer of the length given. If the system allows less,
        // less will do.
        unsafe { setsockopt(s.as_raw_fd(), OPTS.0, name, std::ptr::from_ref(&SOCKET_BUFFER).cast(), 4) };
    }
}

fn start_reader(sh: &Arc<Shared>, s: UnixStream) -> io::Result<()> {
    big_buffers(&s);
    let out = Outbox::new(s.try_clone()?, sh.batching, sh.pools.clone());
    let conn = Arc::new(Conn { sock: s.try_clone()?, out, pools: sh.pools.clone() });
    sh.connections.fetch_add(1, Relaxed);
    lock(&sh.conns).push(conn.clone());
    if sh.stopping.load(Relaxed) {
        conn.close();
    }
    let shared = sh.clone();
    let reader = move || {
        let why = receive(&shared, &conn, s);
        debug!("NFS connection ended: {why}");
        conn.close();
        lock(&shared.conns).retain(|c| !Arc::ptr_eq(c, &conn));
    };
    let reader = thread::Builder::new().name("nfs-rx".into()).spawn(reader)?;
    lock(&sh.readers).push(reader);
    Ok(())
}

/// Handles calls until the connection ends; returns why it did.
fn receive(sh: &Shared, conn: &Arc<Conn>, s: UnixStream) -> String {
    let mut rd = BufReader::with_capacity(64 << 10, s);
    loop {
        let rec = match read_record(&mut rd, &sh.pools) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return "the client closed it".into(),
            Err(e) => return format!("reading a call failed: {e}"),
        };
        if sh.stopping.load(Relaxed) {
            return "the server is stopping".into();
        }
        if let Err(e) = sh.handle(conn, rec) {
            return e.to_string();
        }
    }
}

/// Joins the fragments of one RPC record. Each starts with its length; the top bit marks the last.
fn read_record(rd: &mut impl Read, pools: &Pools) -> io::Result<AlignedBuf> {
    let mut rec = AlignedBuf::new();
    loop {
        let mut mark = [0; 4];
        rd.read_exact(&mut mark)?;
        let mark = u32::from_be_bytes(mark);
        let have = rec.len();
        let len = have + (mark & 0x7fff_ffff) as usize;
        if len > MAX_RECORD {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("an RPC record of {len} bytes")));
        }
        if rec.capacity() == 0 {
            rec = pools.take(len);
        }
        rec.set_len(len);
        rd.read_exact(&mut rec[have..])?;
        if mark >> 31 == 1 {
            return Ok(rec);
        }
    }
}

/// The start of any reply: room for the record mark, xid and REPLY.
fn reply_to(xid: u32) -> Enc {
    let mut e = Enc::new();
    e.u32(0).u32(xid).u32(1);
    e
}

fn accepted(xid: u32, stat: u32) -> Enc {
    let mut e = reply_to(xid);
    // MSG_ACCEPTED, and a verifier without content.
    e.u32(0).u32(AUTH_NONE).u32(0).u32(stat);
    e
}

/// Sets the record mark. `data` bytes and their padding follow `head`.
fn finish(head: &mut Enc, data: usize) {
    let len = head.buf.len() - 4 + data + pad(data).len();
    head.buf[..4].copy_from_slice(&(0x8000_0000 | len as u32).to_be_bytes());
}

struct Head {
    xid: u32,
    prog: u32,
    vers: u32,
    procedure: u32,
    /// `None` for AUTH_NONE.
    uid: Option<u32>,
    /// Where the arguments start in the record.
    args: usize,
}

enum Header {
    Call(Head),
    /// With the reply that says so.
    Refused(Enc),
    /// Not a call.
    Other,
}

fn parse_head(rec: &[u8]) -> Result<Header, Short> {
    let mut d = Dec::new(rec);
    let xid = d.u32()?;
    if d.u32()? != 0 {
        return Ok(Header::Other);
    }
    // Both start with MSG_DENIED.
    if d.u32()? != 2 {
        let mut e = reply_to(xid);
        e.u32(1).u32(0).u32(2).u32(2); // RPC_MISMATCH: versions 2 to 2
        return Ok(Header::Refused(e));
    }
    let (prog, vers, procedure) = (d.u32()?, d.u32()?, d.u32()?);
    let flavor = d.u32()?;
    let mut credentials = Dec::new(d.opaque(400)?);
    d.u32()?;
    d.opaque(400)?;
    let uid = match flavor {
        AUTH_NONE => None,
        AUTH_SYS => {
            credentials.u32()?; // stamp
            credentials.opaque(255)?; // machine name
            Some(credentials.u32()?)
        }
        _ => {
            let mut e = reply_to(xid);
            e.u32(1).u32(1).u32(AUTH_TOOWEAK); // AUTH_ERROR
            return Ok(Header::Refused(e));
        }
    };
    Ok(Header::Call(Head { xid, prog, vers, procedure, uid, args: d.pos() }))
}

/// The sectors that hold `len` bytes at `off`: where they start on the disk, their length, and where the bytes
/// are in them.
fn sectors(off: u64, len: usize) -> (u64, usize, usize) {
    let skip = (off % SECTOR as u64) as usize;
    (off - skip as u64, (skip + len).next_multiple_of(SECTOR), skip)
}

impl Shared {
    fn recycle(&self, buf: AlignedBuf) {
        outbox::Done::recycle(&*self.pools, buf);
    }

    /// An error ends the connection.
    fn handle(&self, conn: &Arc<Conn>, rec: AlignedBuf) -> io::Result<()> {
        let header = parse_head(&rec);
        let reply = match header {
            Ok(Header::Call(h))
                if (h.prog, h.vers) == (NFS_PROG, 3) && matches!(h.procedure, PROC_READ | PROC_WRITE | PROC_COMMIT) =>
            {
                match self.data_call(&h, &rec) {
                    Ok(op) => {
                        self.queue(Call { conn: conn.clone(), xid: h.xid, op, rec, received: Instant::now() });
                        return Ok(());
                    }
                    Err(e) => Some(e),
                }
            }
            Ok(Header::Call(h)) => Some(self.answer(&h, &rec[h.args..])),
            Ok(Header::Refused(e)) => Some(e),
            Ok(Header::Other) => None,
            Err(Short) => return Err(io::Error::new(io::ErrorKind::InvalidData, "a call with a broken header")),
        };
        self.recycle(rec);
        reply.map_or(Ok(()), |e| conn.send(e))
    }

    /// Answers a call that needs no worker.
    fn answer(&self, h: &Head, args: &[u8]) -> Enc {
        let body = match (h.prog, h.vers) {
            (NFS_PROG, 3) => self.nfs(h.procedure, args, h.uid),
            (MOUNT_PROG, 3) => self.mount(h.procedure, args, h.uid),
            (NFS_PROG | MOUNT_PROG, _) => {
                let mut e = accepted(h.xid, PROG_MISMATCH);
                e.u32(3).u32(3); // versions 3 to 3
                return e;
            }
            _ => return accepted(h.xid, PROG_UNAVAIL),
        };
        match body {
            Ok(Some(body)) => {
                let mut e = accepted(h.xid, SUCCESS);
                e.buf.extend_from_slice(&body.buf);
                e
            }
            Ok(None) => accepted(h.xid, PROC_UNAVAIL),
            Err(Short) => self.garbage(h.xid),
        }
    }

    fn garbage(&self, xid: u32) -> Enc {
        self.errors.fetch_add(1, Relaxed);
        accepted(xid, GARBAGE_ARGS)
    }

    /// Only root may use the disk.
    fn allowed(&self, uid: Option<u32>) -> bool {
        if uid == Some(0) {
            return true;
        }
        if lock(&self.refused).insert(uid.unwrap_or(u32::MAX)) {
            let who = uid.map_or("a call without credentials".into(), |u| format!("uid {u}"));
            warn!("refused the disk to {who}: only root may use it");
        }
        false
    }

    fn handle_of(&self, id: u64) -> [u8; 16] {
        let mut h = [0; 16];
        h[..8].copy_from_slice(&self.id.key);
        h[8..].copy_from_slice(&id.to_be_bytes());
        h
    }

    /// The object of the file handle that comes next.
    fn object(&self, d: &mut Dec) -> Result<Result<u64, Refusal>, Short> {
        let fh = d.opaque(64)?;
        if fh.len() != 16 {
            return Ok(Err((NFS3ERR_BADHANDLE, None)));
        }
        let ours = [ROOT_ID, FILE_ID].into_iter().find(|&id| self.handle_of(id) == fh);
        Ok(ours.ok_or((NFS3ERR_STALE, None)))
    }

    fn size_of(&self, id: u64) -> u64 {
        if id == ROOT_ID {
            4096
        } else {
            self.size
        }
    }

    fn fattr(&self, e: &mut Enc, id: u64) {
        // Type, mode and links: a directory (NF3DIR) or a file (NF3REG).
        let [kind, mode, links] = if id == ROOT_ID { [2, 0o700, 2] } else { [1, 0o600, 1] };
        e.u32(kind).u32(mode).u32(links);
        e.u32(0).u32(0); // of root
        e.u64(self.size_of(id)).u64(self.size_of(id));
        e.u64(0).u64(self.id.fsid).u64(id);
        for _ in 0..3 {
            e.u32(TIME).u32(0);
        }
    }

    fn post_attr(&self, e: &mut Enc, id: Option<u64>) {
        e.bool(id.is_some());
        if let Some(id) = id {
            self.fattr(e, id);
        }
    }

    /// wcc_data: the attributes before and after the call.
    fn wcc(&self, e: &mut Enc, id: Option<u64>) {
        e.bool(id.is_some());
        if let Some(id) = id {
            e.u64(self.size_of(id)).u32(TIME).u32(0).u32(TIME).u32(0);
        }
        self.post_attr(e, id);
    }

    /// Results of a MOUNT procedure; `None` if there is no such one.
    fn mount(&self, procedure: u32, args: &[u8], uid: Option<u32>) -> Result<Option<Enc>, Short> {
        let mut d = Dec::new(args);
        let mut r = Enc::new();
        match procedure {
            0 | 4 => {} // NULL, UMNTALL
            1 => {
                // MNT gives the one directory, whatever path is asked for.
                d.opaque(1024)?;
                if self.allowed(uid) {
                    r.u32(NFS3_OK).opaque(&self.handle_of(ROOT_ID)).u32(1).u32(AUTH_SYS);
                } else {
                    r.u32(NFS3ERR_ACCES);
                }
            }
            2 => {
                r.bool(false); // DUMP lists nobody
            }
            3 => {
                d.opaque(1024)?; // UMNT
            }
            5 => {
                // EXPORT: one directory, for no groups.
                r.bool(true).opaque(EXPORT.as_bytes()).bool(false).bool(false);
            }
            _ => return Ok(None),
        }
        Ok(Some(r))
    }

    /// Results of an NFS procedure other than the data calls; `None` if there is no such one.
    fn nfs(&self, procedure: u32, args: &[u8], uid: Option<u32>) -> Result<Option<Enc>, Short> {
        let mut d = Dec::new(args);
        let mut r = Enc::new();
        match procedure {
            0 => return Ok(Some(r)),
            PROC_CREATE..=PROC_LINK => {
                // Whatever would make, remove or rename something. The attributes are left out: two sets of
                // wcc_data for RENAME, post_op_attr and wcc_data for LINK, else one wcc_data.
                r.u32(NFS3ERR_ACCES);
                let absent = match procedure {
                    PROC_RENAME => 4,
                    PROC_LINK => 3,
                    _ => 2,
                };
                for _ in 0..absent {
                    r.bool(false);
                }
                return Ok(Some(r));
            }
            PROC_COMMIT.. => return Ok(None),
            _ => {}
        }
        let id = self.object(&mut d)?;
        let directory = || match id? {
            ROOT_ID => Ok(()),
            id => Err((NFS3ERR_NOTDIR, Some(id))),
        };
        let done: Result<(), Refusal> = match procedure {
            PROC_GETATTR => {
                r.u32(id.map_or_else(|(status, _)| status, |_| NFS3_OK));
                if let Ok(id) = id {
                    self.fattr(&mut r, id);
                }
                Ok(())
            }
            PROC_SETATTR => {
                let size = sattr_size(&mut d)?;
                if d.bool()? {
                    d.u64()?; // the ctime to guard against changes
                }
                // Only the size matters, which cannot change; the rest is ignored.
                r.u32(match id {
                    Err((status, _)) => status,
                    Ok(_) if !self.allowed(uid) => NFS3ERR_ACCES,
                    Ok(id) if size.is_some_and(|s| id != FILE_ID || s != self.size) => NFS3ERR_INVAL,
                    Ok(_) => NFS3_OK,
                });
                self.wcc(&mut r, id.ok());
                Ok(())
            }
            PROC_LOOKUP => {
                let name = d.opaque(255)?;
                let found = directory().and_then(|()| match name {
                    b"." | b".." => Ok(ROOT_ID),
                    n if n == FILE_NAME.as_bytes() => Ok(FILE_ID),
                    _ => Err((NFS3ERR_NOENT, Some(ROOT_ID))),
                });
                found.map(|id| {
                    r.u32(NFS3_OK).opaque(&self.handle_of(id));
                    self.post_attr(&mut r, Some(id));
                    self.post_attr(&mut r, Some(ROOT_ID));
                })
            }
            PROC_ACCESS => {
                let want = d.u32()?;
                id.map(|id| {
                    let allowed = match id {
                        _ if !self.allowed(uid) => 0,
                        ROOT_ID => ACCESS_READ | ACCESS_LOOKUP | ACCESS_EXECUTE,
                        _ => ACCESS_READ | ACCESS_MODIFY | ACCESS_EXTEND,
                    };
                    r.u32(NFS3_OK);
                    self.post_attr(&mut r, Some(id));
                    r.u32(want & allowed);
                })
            }
            // Nothing here is a link.
            PROC_READLINK => id.and_then(|id| Err((NFS3ERR_INVAL, Some(id)))),
            PROC_READDIR | PROC_READDIRPLUS => {
                let cookie = d.u64()?;
                d.fixed(8)?;
                directory().map(|()| {
                    r.u32(NFS3_OK);
                    self.post_attr(&mut r, Some(ROOT_ID));
                    r.u64(0); // cookie verifier
                    for (at, name, id) in [(1, ".", ROOT_ID), (2, "..", ROOT_ID), (3, FILE_NAME, FILE_ID)] {
                        if at <= cookie {
                            continue;
                        }
                        r.bool(true).u64(id).opaque(name.as_bytes()).u64(at);
                        if procedure == PROC_READDIRPLUS {
                            self.post_attr(&mut r, Some(id));
                            r.bool(true).opaque(&self.handle_of(id));
                        }
                    }
                    r.bool(false).bool(true); // no other entry, and the end
                })
            }
            _ => id.map(|id| {
                r.u32(NFS3_OK);
                self.post_attr(&mut r, Some(id));
                match procedure {
                    PROC_FSSTAT => {
                        // Bytes in all, free and available; files likewise; for how long this holds.
                        r.u64(self.size * 2).u64(self.size).u64(self.size).u64(16).u64(0).u64(0).u32(0);
                    }
                    PROC_FSINFO => {
                        // The most, the preferred and the unit: of reads, then of writes.
                        r.u32(MAX_IO).u32(MAX_IO).u32(4096).u32(MAX_IO).u32(WRITE_PREF).u32(4096);
                        // Preferred READDIR size, largest file, resolution of times (1 ns).
                        r.u32(8192).u64(self.size).u32(0).u32(1);
                        r.u32(0x08 | 0x10); // FSF3_HOMOGENEOUS, FSF3_CANSETTIME
                    }
                    _ => {
                        // PATHCONF: linkmax, name_max, no_trunc, chown_restricted, case_insensitive, case_preserving
                        r.u32(1).u32(255).bool(true).bool(true).bool(false).bool(true);
                    }
                }
            }),
        };
        if let Err((status, id)) = done {
            r.u32(status);
            self.post_attr(&mut r, id);
        }
        Ok(Some(r))
    }

    /// Reads the arguments of a READ, WRITE or COMMIT; an error is the reply to one that cannot be done.
    fn data_call(&self, h: &Head, rec: &[u8]) -> Result<Op, Enc> {
        let checked = self.data_op(h, &rec[h.args..]).map_err(|Short| self.garbage(h.xid))?;
        checked.map_err(|(status, id)| {
            let mut e = accepted(h.xid, SUCCESS);
            e.u32(status);
            if h.procedure == PROC_READ {
                self.post_attr(&mut e, id);
            } else {
                self.wcc(&mut e, id);
            }
            e
        })
    }

    fn data_op(&self, h: &Head, args: &[u8]) -> Result<Result<Op, Refusal>, Short> {
        let mut d = Dec::new(args);
        let id = self.object(&mut d)?;
        let off = d.u64()?;
        let count = d.u32()?;
        let mut end = Some(0);
        let op = match h.procedure {
            PROC_READ => Op::Read { off, count },
            PROC_WRITE => {
                let stable = d.u32()?;
                let data = d.opaque(MAX_IO as usize)?;
                end = off.checked_add(data.len() as u64);
                let at = h.args + d.pos() - data.len() - pad(data.len()).len();
                Op::Write { off, stable, at, len: data.len() }
            }
            _ => Op::Commit,
        };
        Ok(id.and_then(|id| match id {
            _ if !self.allowed(h.uid) => Err((NFS3ERR_ACCES, Some(id))),
            ROOT_ID => Err((NFS3ERR_ISDIR, Some(id))),
            _ if !end.is_some_and(|e| e <= self.size) => Err((NFS3ERR_FBIG, Some(id))),
            _ => Ok(op),
        }))
    }

    fn queue(&self, call: Call) {
        if let Op::Write { len, .. } = call.op {
            let full = |q: &mut usize| *q > MAX_QUEUED_BYTES && !self.stopping.load(Relaxed);
            *self.queued_cv.wait_while(lock(&self.queued), full).unwrap_or_else(|e| e.into_inner()) += len;
        }
        self.pools.in_flight.fetch_add(1, Relaxed);
        match call.op {
            Op::Read { .. } => self.reads.push(call),
            _ => self.others.push(call),
        }
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let (start, len, skip) = sectors(off, buf.len());
        if len == buf.len() {
            return self.engine.read(off, buf);
        }
        let mut whole = self.pools.large.take(len);
        let res = self.engine.read(start, &mut whole);
        if res.is_ok() {
            buf.copy_from_slice(&whole[skip..skip + buf.len()]);
        }
        self.pools.large.put(whole);
        res
    }

    fn write_at(&self, off: u64, data: &[u8], fua: bool) -> io::Result<()> {
        let (start, len, skip) = sectors(off, data.len());
        if len == data.len() {
            let _shared = self.order.read().unwrap_or_else(|e| e.into_inner());
            return self.engine.write(off, data, fua);
        }
        let _alone = self.order.write().unwrap_or_else(|e| e.into_inner());
        let mut whole = self.pools.large.take(len);
        let mut merge = || {
            // Only the first and the last sector hold bytes that stay.
            self.engine.read(start, &mut whole[..SECTOR])?;
            let last = len - SECTOR;
            if last > 0 {
                self.engine.read(start + last as u64, &mut whole[last..])?;
            }
            whole[skip..skip + data.len()].copy_from_slice(data);
            self.engine.write(start, &whole, fua)
        };
        let res = merge();
        self.pools.large.put(whole);
        res
    }

    /// Runs a data call; returns its reply and what was read.
    fn execute(&self, c: &Call) -> (Enc, Option<AlignedBuf>) {
        let mut e = accepted(c.xid, SUCCESS);
        match c.op {
            Op::Read { off, count } => {
                let n = u64::from(count.min(MAX_IO)).min(self.size.saturating_sub(off)) as usize;
                let mut buf = self.pools.take(n);
                let res = self.read_at(off, &mut buf);
                e.u32(self.status("read", n, off, &res));
                self.post_attr(&mut e, Some(FILE_ID));
                if res.is_ok() {
                    e.u32(n as u32).bool(off.saturating_add(n as u64) >= self.size).u32(n as u32);
                    return (e, Some(buf));
                }
                self.recycle(buf);
            }
            Op::Write { off, stable, at, len } => {
                let fua = stable != UNSTABLE;
                let res = self.write_at(off, &c.rec[at..at + len], fua);
                e.u32(self.status("write", len, off, &res));
                self.wcc(&mut e, Some(FILE_ID));
                if res.is_ok() {
                    e.u32(len as u32).u32(if fua { FILE_SYNC } else { UNSTABLE }).fixed(&self.id.verifier);
                }
            }
            Op::Commit => {
                let res = self.engine.flush();
                e.u32(self.status("commit", 0, 0, &res));
                self.wcc(&mut e, Some(FILE_ID));
                if res.is_ok() {
                    e.fixed(&self.id.verifier);
                }
            }
        }
        (e, None)
    }

    /// The status for how a data call went; counts and logs a failure.
    fn status(&self, what: &str, len: usize, off: u64, res: &io::Result<()>) -> u32 {
        let Err(e) = res else { return NFS3_OK };
        let fault = fault_of(e);
        if fault == Some(Fault::NasWaiting) {
            self.retries.fetch_add(1, Relaxed);
            debug!("NFS {what} of {len} bytes at {off}: the NAS is away, the client tries again later ({e})");
            return NFS3ERR_JUKEBOX;
        }
        self.errors.fetch_add(1, Relaxed);
        warn!("NFS {what} of {len} bytes at {off} failed: {e}");
        if fault.is_none() && e.kind() == io::ErrorKind::InvalidInput {
            NFS3ERR_INVAL
        } else {
            NFS3ERR_IO
        }
    }
}

/// The size that a sattr3 sets, if any; reads past the rest.
fn sattr_size(d: &mut Dec) -> Result<Option<u64>, Short> {
    // Mode, uid and gid.
    for _ in 0..3 {
        if d.bool()? {
            d.u32()?;
        }
    }
    let size = if d.bool()? { Some(d.u64()?) } else { None };
    // atime and mtime: 2 is SET_TO_CLIENT_TIME, which a time follows.
    for _ in 0..2 {
        if d.u32()? == 2 {
            d.u64()?;
        }
    }
    Ok(size)
}

fn work(sh: &Shared, calls: &WorkQueue<Call>) {
    let mut calls = calls.worker();
    while let Some(c) = calls.pop() {
        let queued = c.received.elapsed().as_nanos() as u64;
        let (reply, data) = sh.execute(&c);
        if let Op::Write { len, .. } = c.op {
            *lock(&sh.queued) -= len;
            sh.queued_cv.notify_all();
        }
        sh.recycle(c.rec);
        let mut n = lock(&sh.stats);
        n.commands += 1;
        n.command_ns += c.received.elapsed().as_nanos() as u64;
        n.queued_ns += queued;
        if matches!(c.op, Op::Read { .. }) {
            n.reads += 1;
            n.read_queued_ns += queued;
        }
        drop(n);
        if let Err(e) = c.conn.send_data(reply, data) {
            debug!("cannot send an NFS reply: {e}");
            c.conn.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cachedisk_engine::{FixedNas, ImageParams, MemStorage, Options, Storage, Uuid};
    use std::io::Write;
    use std::sync::atomic::Ordering::SeqCst;
    use std::time::Duration;

    const SIZE: u64 = 64 << 20;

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

    /// A minimal RPC client, playing the NFS client.
    struct Client {
        s: UnixStream,
        xid: u32,
        uid: Option<u32>,
    }

    impl Client {
        fn send(&mut self, prog: u32, vers: u32, procedure: u32, args: &[u8]) -> u32 {
            self.xid += 1;
            let mut e = Enc::new();
            e.u32(0).u32(self.xid).u32(0).u32(2).u32(prog).u32(vers).u32(procedure);
            match self.uid {
                Some(uid) => {
                    let mut body = Enc::new();
                    body.u32(1).opaque(b"mac").u32(uid).u32(0).u32(0);
                    e.u32(AUTH_SYS).opaque(&body.buf);
                }
                None => {
                    e.u32(AUTH_NONE).opaque(&[]);
                }
            }
            e.u32(AUTH_NONE).opaque(&[]);
            e.buf.extend_from_slice(args);
            finish(&mut e, 0);
            self.s.write_all(&e.buf).unwrap();
            self.xid
        }

        /// The next reply: xid, accept status, and the rest.
        fn reply(&mut self) -> (u32, u32, Vec<u8>) {
            let mut h = [0u8; 4];
            self.s.read_exact(&mut h).unwrap();
            let len = (u32::from_be_bytes(h) & 0x7fff_ffff) as usize;
            let mut rec = vec![0u8; len];
            self.s.read_exact(&mut rec).unwrap();
            let mut d = Dec::new(&rec);
            let xid = d.u32().unwrap();
            assert_eq!(d.u32().unwrap(), 1, "REPLY");
            assert_eq!(d.u32().unwrap(), 0, "MSG_ACCEPTED");
            d.u32().unwrap();
            d.opaque(400).unwrap();
            let accept = d.u32().unwrap();
            let at = d.pos();
            (xid, accept, rec[at..].to_vec())
        }

        fn call(&mut self, prog: u32, vers: u32, procedure: u32, args: &[u8]) -> (u32, Vec<u8>) {
            let xid = self.send(prog, vers, procedure, args);
            let (x, accept, body) = self.reply();
            assert_eq!(x, xid);
            (accept, body)
        }
    }

    fn setup(opts: Options) -> (Server, Client, Arc<Engine>, Arc<MemStorage>) {
        let (e, nas) = engine(opts);
        let id = Identity::new(&e.image().image_uuid.0, &e.image().cache_uuid.0, b"boot-1");
        let srv = Server::start(e.clone(), id, Tuning::default()).unwrap();
        let client = connect(&srv);
        (srv, client, e, nas)
    }

    fn connect(srv: &Server) -> Client {
        let (a, b) = UnixStream::pair().unwrap();
        // As the kernel's NFS client does: room for many replies at once.
        big_buffers(&a);
        srv.connection(b).unwrap();
        Client { s: a, xid: 0, uid: Some(0) }
    }

    fn fh(h: &[u8]) -> Enc {
        let mut e = Enc::new();
        e.opaque(h);
        e
    }

    fn file(srv: &Server) -> [u8; 16] {
        srv.shared.handle_of(FILE_ID)
    }

    fn write_args(h: &[u8], off: u64, data: &[u8], stable: u32) -> Vec<u8> {
        let mut a = fh(h);
        a.u64(off).u32(data.len() as u32).u32(stable).opaque(data);
        a.buf
    }

    /// Skips wcc_data: attributes before (24 bytes) and after (84 bytes),
    /// each there or not; a successful call has both.
    fn skip_wcc(d: &mut Dec, status: u32) {
        let before = d.bool().unwrap();
        if before {
            d.fixed(24).unwrap();
        }
        let after = d.bool().unwrap();
        if after {
            d.fixed(84).unwrap();
        }
        assert!(status != NFS3_OK || (before && after), "a success carries the attributes");
    }

    /// WRITE: status, and (on success) committed and verifier.
    fn write(c: &mut Client, h: &[u8], off: u64, data: &[u8], stable: u32) -> (u32, u32, [u8; 8]) {
        let (acc, body) = c.call(NFS_PROG, 3, PROC_WRITE, &write_args(h, off, data, stable));
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        let status = d.u32().unwrap();
        skip_wcc(&mut d, status);
        if status != NFS3_OK {
            return (status, 0, [0; 8]);
        }
        assert_eq!(d.u32().unwrap() as usize, data.len());
        let committed = d.u32().unwrap();
        (status, committed, d.fixed(8).unwrap().try_into().unwrap())
    }

    /// READ: status, data, eof.
    fn read(c: &mut Client, h: &[u8], off: u64, count: u32) -> (u32, Vec<u8>, bool) {
        let mut a = fh(h);
        a.u64(off).u32(count);
        let (acc, body) = c.call(NFS_PROG, 3, PROC_READ, &a.buf);
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        let status = d.u32().unwrap();
        let has = d.bool().unwrap();
        if has {
            d.fixed(84).unwrap();
        }
        if status != NFS3_OK {
            return (status, vec![], false);
        }
        let n = d.u32().unwrap();
        let eof = d.bool().unwrap();
        let data = d.opaque(MAX_IO as usize).unwrap().to_vec();
        assert_eq!(n as usize, data.len());
        (status, data, eof)
    }

    fn commit(c: &mut Client, h: &[u8]) -> (u32, [u8; 8]) {
        let mut a = fh(h);
        a.u64(0).u32(0);
        let (acc, body) = c.call(NFS_PROG, 3, PROC_COMMIT, &a.buf);
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        let status = d.u32().unwrap();
        skip_wcc(&mut d, status);
        if status != NFS3_OK {
            return (status, [0; 8]);
        }
        (status, d.fixed(8).unwrap().try_into().unwrap())
    }

    fn lookup(c: &mut Client, dir: &[u8], name: &[u8]) -> (u32, Vec<u8>) {
        let mut a = fh(dir);
        a.opaque(name);
        let (acc, body) = c.call(NFS_PROG, 3, PROC_LOOKUP, &a.buf);
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        let status = d.u32().unwrap();
        let h = if status == NFS3_OK { d.opaque(64).unwrap().to_vec() } else { vec![] };
        (status, h)
    }

    fn access(c: &mut Client, h: &[u8], want: u32) -> u32 {
        let mut a = fh(h);
        a.u32(want);
        let (_, body) = c.call(NFS_PROG, 3, PROC_ACCESS, &a.buf);
        let mut d = Dec::new(&body);
        assert_eq!(d.u32().unwrap(), NFS3_OK);
        assert!(d.bool().unwrap());
        d.fixed(84).unwrap();
        d.u32().unwrap()
    }

    #[test]
    fn mount_lookup_attributes_and_listing() {
        let (srv, mut c, e, _nas) = setup(Options::default());
        assert_eq!(c.call(NFS_PROG, 3, 0, &[]).0, 0, "NULL");
        let mut a = Enc::new();
        a.opaque(EXPORT.as_bytes());
        let (acc, body) = c.call(MOUNT_PROG, 3, 1, &a.buf);
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        assert_eq!(d.u32().unwrap(), 0);
        let root = d.opaque(64).unwrap().to_vec();
        assert_eq!(root, srv.shared.handle_of(ROOT_ID));
        assert_eq!(&root[..8], &e.image().image_uuid.0[..8], "handles name the volume");

        let (status, f) = lookup(&mut c, &root, FILE_NAME.as_bytes());
        assert_eq!(status, NFS3_OK);
        assert_eq!(f, file(&srv));
        assert_eq!(lookup(&mut c, &root, b"other").0, NFS3ERR_NOENT);
        assert_eq!(lookup(&mut c, &f, b"x").0, NFS3ERR_NOTDIR);

        let (acc, body) = c.call(NFS_PROG, 3, PROC_GETATTR, &fh(&f).buf);
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        assert_eq!(d.u32().unwrap(), NFS3_OK);
        assert_eq!(d.u32().unwrap(), 1, "a regular file");
        assert_eq!(d.u32().unwrap(), 0o600);
        d.u32().unwrap();
        assert_eq!((d.u32().unwrap(), d.u32().unwrap()), (0, 0), "owned by root");
        assert_eq!(d.u64().unwrap(), e.virtual_size(), "the disk's size");

        // READDIRPLUS lists ., .. and the file.
        let mut a = fh(&root);
        a.u64(0).fixed(&[0u8; 8]).u32(4096).u32(65536);
        let (acc, body) = c.call(NFS_PROG, 3, PROC_READDIRPLUS, &a.buf);
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        assert_eq!(d.u32().unwrap(), NFS3_OK);
        assert!(d.bool().unwrap());
        d.fixed(84).unwrap();
        d.fixed(8).unwrap();
        let mut names = vec![];
        while d.bool().unwrap() {
            d.u64().unwrap();
            names.push(String::from_utf8(d.opaque(255).unwrap().to_vec()).unwrap());
            d.u64().unwrap();
            assert!(d.bool().unwrap());
            d.fixed(84).unwrap();
            assert!(d.bool().unwrap());
            d.opaque(64).unwrap();
        }
        assert!(d.bool().unwrap(), "eof");
        assert_eq!(names, [".", "..", FILE_NAME]);

        // FSINFO offers 1 MiB transfers, and prefers writes of 128 KiB.
        let (_, body) = c.call(NFS_PROG, 3, PROC_FSINFO, &fh(&root).buf);
        let mut d = Dec::new(&body);
        assert_eq!(d.u32().unwrap(), NFS3_OK);
        assert!(d.bool().unwrap());
        d.fixed(84).unwrap();
        assert_eq!(
            [d.u32(), d.u32(), d.u32(), d.u32(), d.u32()].map(Result::unwrap),
            [MAX_IO, MAX_IO, 4096, MAX_IO, WRITE_PREF]
        );

        // Nothing can be made or removed.
        let mut a = fh(&root);
        a.opaque(b"new").u32(0);
        let (_, body) = c.call(NFS_PROG, 3, 8, &a.buf);
        assert_eq!(Dec::new(&body).u32().unwrap(), NFS3ERR_ACCES, "CREATE");

        // A handle of another volume is stale; a short one is bad.
        let mut other = file(&srv);
        other[0] ^= 1;
        assert_eq!(Dec::new(&c.call(NFS_PROG, 3, PROC_GETATTR, &fh(&other).buf).1).u32().unwrap(), NFS3ERR_STALE);
        assert_eq!(Dec::new(&c.call(NFS_PROG, 3, PROC_GETATTR, &fh(&[1, 2]).buf).1).u32().unwrap(), NFS3ERR_BADHANDLE);

        // Unknown procedure, program and version.
        assert_eq!(c.call(NFS_PROG, 3, 99, &[]).0, 3);
        assert_eq!(c.call(100_021, 4, 0, &[]).0, 1, "no lock manager: the mount uses local locks");
        assert_eq!(c.call(NFS_PROG, 4, 0, &[]).0, 2);
        // Truncated arguments.
        assert_eq!(c.call(NFS_PROG, 3, PROC_LOOKUP, &[0, 0]).0, 4);
        srv.stop();
    }

    #[test]
    fn writes_reads_and_commits_reach_the_engine() {
        let (srv, mut c, e, _nas) = setup(Options::default());
        let f = file(&srv);
        let data: Vec<u8> = (0..(1 << 20)).map(|i| (i % 251) as u8).collect();
        let (status, committed, verf) = write(&mut c, &f, 4 << 20, &data, UNSTABLE);
        assert_eq!((status, committed), (NFS3_OK, UNSTABLE));
        assert_eq!(verf, srv.shared.id.verifier);
        let (status, back, eof) = read(&mut c, &f, 4 << 20, 1 << 20);
        assert_eq!(status, NFS3_OK);
        assert!(back == data && !eof);
        assert_eq!(commit(&mut c, &f), (NFS3_OK, verf));
        // A stable write is durable when answered.
        let (status, committed, _) = write(&mut c, &f, 0, &[5u8; 4096], FILE_SYNC);
        assert_eq!((status, committed), (NFS3_OK, FILE_SYNC));
        let mut direct = vec![0u8; 4096];
        e.read(0, &mut direct).unwrap();
        assert!(direct.iter().all(|&b| b == 5));
        // Reads stop at the end of the disk, and say so.
        let size = e.virtual_size();
        let (status, tail, eof) = read(&mut c, &f, size - 1024, 4096);
        assert_eq!((status, tail.len(), eof), (NFS3_OK, 1024, true));
        let (status, none, eof) = read(&mut c, &f, size, 4096);
        assert_eq!((status, none.len(), eof), (NFS3_OK, 0, true));
        // Writes past the end are refused.
        assert_eq!(write(&mut c, &f, size - 512, &[1u8; 1024], UNSTABLE).0, NFS3ERR_FBIG);
        // The directory is not a file.
        let root = srv.shared.handle_of(ROOT_ID);
        assert_eq!(read(&mut c, &root, 0, 512).0, NFS3ERR_ISDIR);
        // Six reached the workers; the refused two were answered at once.
        assert_eq!(srv.stats().commands, 6);
        srv.stop();
    }

    #[test]
    fn unaligned_reads_and_writes_keep_the_bytes_around_them() {
        let (srv, mut c, _e, _nas) = setup(Options::default());
        let f = file(&srv);
        write(&mut c, &f, 0, &[0xaa; 8192], UNSTABLE);
        write(&mut c, &f, 100, &[0x11; 1000], UNSTABLE);
        write(&mut c, &f, 4095, &[0x22; 2], FILE_SYNC);
        let (_, back, _) = read(&mut c, &f, 0, 8192);
        let mut expect = vec![0xaau8; 8192];
        expect[100..1100].fill(0x11);
        expect[4095..4097].fill(0x22);
        assert!(back == expect);
        let (status, part, _) = read(&mut c, &f, 99, 3);
        assert_eq!((status, part), (NFS3_OK, vec![0xaa, 0x11, 0x11]));
        srv.stop();
    }

    #[test]
    fn many_calls_at_once_are_answered_out_of_order() {
        let (srv, mut c, _e, _nas) = setup(Options::default());
        let f = file(&srv);
        let mut sent = std::collections::HashMap::new();
        for i in 0..64u64 {
            let x = c.send(NFS_PROG, 3, PROC_WRITE, &write_args(&f, i * (64 << 10), &vec![i as u8 + 1; 64 << 10], 0));
            sent.insert(x, ());
            // Metadata calls in between are answered at once.
            let x = c.send(NFS_PROG, 3, PROC_GETATTR, &fh(&f).buf);
            sent.insert(x, ());
        }
        for _ in 0..128 {
            let (x, acc, _) = c.reply();
            assert_eq!(acc, 0);
            assert!(sent.remove(&x).is_some(), "xid {x} twice or unknown");
        }
        for i in 0..64u64 {
            let (_, d, _) = read(&mut c, &f, i * (64 << 10), 64 << 10);
            assert!(d.iter().all(|&b| b == i as u8 + 1), "block {i}");
        }
        let t = Instant::now();
        while srv.in_flight() != 0 && t.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(srv.in_flight(), 0);
        srv.stop();
    }

    #[test]
    fn only_root_may_use_the_disk() {
        let (srv, mut c, _e, _nas) = setup(Options::default());
        let f = file(&srv);
        let root = srv.shared.handle_of(ROOT_ID);
        assert_eq!(access(&mut c, &f, 0x3f), ACCESS_READ | ACCESS_MODIFY | ACCESS_EXTEND);
        c.uid = Some(501);
        assert_eq!(access(&mut c, &f, 0x3f), 0);
        assert_eq!(access(&mut c, &root, 0x3f), 0);
        assert_eq!(read(&mut c, &f, 0, 512).0, NFS3ERR_ACCES);
        assert_eq!(write(&mut c, &f, 0, &[1u8; 512], UNSTABLE).0, NFS3ERR_ACCES);
        assert_eq!(commit(&mut c, &f).0, NFS3ERR_ACCES);
        let mut a = Enc::new();
        a.opaque(EXPORT.as_bytes());
        assert_eq!(Dec::new(&c.call(MOUNT_PROG, 3, 1, &a.buf).1).u32().unwrap(), NFS3ERR_ACCES);
        c.uid = None;
        assert_eq!(read(&mut c, &f, 0, 512).0, NFS3ERR_ACCES);
        // Credentials of another kind are refused before anything else.
        c.xid += 1;
        let mut e = Enc::new();
        e.u32(0).u32(c.xid).u32(0).u32(2).u32(NFS_PROG).u32(3).u32(0).u32(6).opaque(&[0; 8]).u32(0).opaque(&[]);
        finish(&mut e, 0);
        c.s.write_all(&e.buf).unwrap();
        let mut rec = [0u8; 24];
        c.s.read_exact(&mut rec).unwrap();
        assert_eq!(u32::from_be_bytes(rec[..4].try_into().unwrap()), 0x8000_0000 | 20);
        let mut d = Dec::new(&rec[4..]);
        assert_eq!((d.u32().unwrap(), d.u32().unwrap(), d.u32().unwrap()), (c.xid, 1, 1), "MSG_DENIED");
        assert_eq!((d.u32().unwrap(), d.u32().unwrap()), (1, AUTH_TOOWEAK));
        srv.stop();
    }

    #[test]
    fn the_nas_away_for_now_means_try_later() {
        let opts = Options {
            nas_wait: Duration::from_millis(200),
            nas_fail_fast: Duration::from_secs(30),
            nas_probe_interval: Duration::from_millis(50),
            ..Options::default()
        };
        let (srv, mut c, _e, nas) = setup(opts);
        let f = file(&srv);
        // Nothing is cached: reads need the NAS, which fails for now.
        nas.faults.fail_reads.store(true, SeqCst);
        let t = Instant::now();
        assert_eq!(read(&mut c, &f, 8 << 20, 4096).0, NFS3ERR_JUKEBOX);
        assert!(t.elapsed() >= Duration::from_millis(150), "{:?}", t.elapsed());
        // Metadata needs no NAS.
        assert_eq!(lookup(&mut c, &srv.shared.handle_of(ROOT_ID), FILE_NAME.as_bytes()).0, NFS3_OK);
        nas.faults.fail_reads.store(false, SeqCst);
        let t = Instant::now();
        loop {
            let (status, _, _) = read(&mut c, &f, 8 << 20, 4096);
            if status == NFS3_OK {
                break;
            }
            assert!(t.elapsed() < Duration::from_secs(10), "the NAS did not come back");
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(srv.errors_and_retries().0, 0);
        assert!(srv.errors_and_retries().1 >= 1);
        srv.stop();
    }

    #[test]
    fn a_nas_that_stays_away_fails_calls() {
        let opts = Options {
            nas_wait: Duration::from_millis(200),
            nas_fail_fast: Duration::from_millis(800),
            nas_probe_interval: Duration::from_millis(50),
            ..Options::default()
        };
        let (srv, mut c, _e, nas) = setup(opts);
        let f = file(&srv);
        nas.faults.fail_reads.store(true, SeqCst);
        let t = Instant::now();
        let status = loop {
            let s = read(&mut c, &f, 8 << 20, 4096).0;
            if s != NFS3ERR_JUKEBOX {
                break s;
            }
            assert!(t.elapsed() < Duration::from_secs(10));
        };
        assert_eq!(status, NFS3ERR_IO);
        assert!(srv.errors_and_retries().0 >= 1);
        srv.stop();
    }

    #[test]
    fn the_verifier_lasts_as_long_as_the_boot_and_the_cache() {
        let (v, c) = ([1u8; 16], [2u8; 16]);
        let a = Identity::new(&v, &c, b"boot-1");
        assert_eq!(a, Identity::new(&v, &c, b"boot-1"), "a restarted serve keeps it");
        assert_ne!(a.verifier, Identity::new(&v, &c, b"boot-2").verifier);
        assert_ne!(a.verifier, Identity::new(&v, &[3u8; 16], b"boot-1").verifier);
        assert_eq!(a.key, [1u8; 8]);
    }

    #[test]
    fn a_new_server_takes_over_a_mount() {
        let (srv, mut c, e, _nas) = setup(Options::default());
        let f = file(&srv);
        let (_, _, verf) = write(&mut c, &f, 0, &[9u8; 4096], UNSTABLE);
        srv.stop();
        // The client's connection is gone.
        let mut b = [0u8; 4];
        assert_eq!(c.s.read(&mut b).unwrap(), 0);
        let id = Identity::new(&e.image().image_uuid.0, &e.image().cache_uuid.0, b"boot-1");
        let srv = Server::start(e.clone(), id, Tuning::default()).unwrap();
        let mut c = connect(&srv);
        assert_eq!(file(&srv), f, "the same handles");
        let (_, back, _) = read(&mut c, &f, 0, 4096);
        assert!(back.iter().all(|&b| b == 9));
        assert_eq!(commit(&mut c, &f), (NFS3_OK, verf), "the same verifier: nothing to send again");
        srv.stop();
    }

    #[test]
    fn records_in_fragments_and_oversized_records() {
        let (srv, mut c, _e, _nas) = setup(Options::default());
        // A NULL call in two fragments.
        let mut e = Enc::new();
        e.u32(77).u32(0).u32(2).u32(NFS_PROG).u32(3).u32(0).u32(0).opaque(&[]).u32(0).opaque(&[]);
        let (one, two) = e.buf.split_at(10);
        let mut w = Vec::new();
        w.extend_from_slice(&(one.len() as u32).to_be_bytes());
        w.extend_from_slice(one);
        w.extend_from_slice(&(0x8000_0000u32 | two.len() as u32).to_be_bytes());
        w.extend_from_slice(two);
        c.s.write_all(&w).unwrap();
        let (xid, acc, _) = c.reply();
        assert_eq!((xid, acc), (77, 0));
        // A record larger than any call ends the connection.
        c.s.write_all(&(0x8000_0000u32 | (MAX_RECORD as u32 + 1)).to_be_bytes()).unwrap();
        let mut b = [0u8; 4];
        assert_eq!(c.s.read(&mut b).unwrap_or(0), 0);
        srv.stop();
    }
}
