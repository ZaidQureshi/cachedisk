//! An NBD server in memory, for tests: exports with the flags and block
//! sizes a test picks, and faults it switches on while the server runs.
//! Writes reach the export's memory at once and its "disk" at a flush; a
//! crash loses what was not flushed.

use super::proto::{
    CLISERV_MAGIC, CMD_DISC, CMD_FLUSH, CMD_READ, CMD_TRIM, CMD_WRITE, ERR_POLICY, ERR_UNKNOWN, ERR_UNSUP,
    FLAG_HAS_FLAGS, FLAG_READ_ONLY, FLAG_ROTATIONAL, FLAG_SEND_FLUSH, FLAG_SEND_TRIM, HS_FIXED_NEWSTYLE, HS_NO_ZEROES,
    IHAVEOPT, INFO_BLOCK_SIZE, INFO_EXPORT, NBDMAGIC, OPTION_REPLY_MAGIC, OPT_ABORT, OPT_GO, OPT_LIST, REP_ACK,
    REP_INFO, REP_SERVER, REQUEST_LEN, REQUEST_MAGIC, SIMPLE_REPLY_MAGIC,
};
use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// What a flush and a crash copy at a time.
const BLOCK: usize = 4096;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// An export.
pub(crate) struct Vol {
    name: String,
    about: String,
    /// What reads see.
    live: Vec<u8>,
    /// What survives a crash.
    durable: Vec<u8>,
    /// Blocks written since the last flush.
    dirty: BTreeSet<usize>,
    flags: u16,
    /// Least, preferred and most bytes per request, if the server says.
    block: Option<(u32, u32, u32)>,
}

impl Vol {
    pub fn new(name: &str, size: u64) -> Vol {
        Vol {
            name: name.into(),
            about: String::new(),
            live: vec![0; size as usize],
            durable: vec![0; size as usize],
            dirty: BTreeSet::new(),
            flags: FLAG_HAS_FLAGS | FLAG_SEND_FLUSH | FLAG_SEND_TRIM,
            block: None,
        }
    }

    pub fn about(mut self, text: &str) -> Vol {
        self.about = text.into();
        self
    }

    pub fn read_only(mut self) -> Vol {
        self.flags |= FLAG_READ_ONLY;
        self
    }

    pub fn flush(mut self, on: bool) -> Vol {
        self.flags = if on { self.flags | FLAG_SEND_FLUSH } else { self.flags & !FLAG_SEND_FLUSH };
        self
    }

    pub fn trims(mut self, on: bool) -> Vol {
        self.flags = if on { self.flags | FLAG_SEND_TRIM } else { self.flags & !FLAG_SEND_TRIM };
        self
    }

    pub fn rotational(mut self) -> Vol {
        self.flags |= FLAG_ROTATIONAL;
        self
    }

    pub fn block(mut self, min: u32, preferred: u32, max: u32) -> Vol {
        self.block = Some((min, preferred, max));
        self
    }

    /// Data that is there from the start.
    pub fn holding(mut self, off: u64, data: &[u8]) -> Vol {
        let o = off as usize;
        self.live[o..o + data.len()].copy_from_slice(data);
        self.durable[o..o + data.len()].copy_from_slice(data);
        self
    }

    fn fits(&self, off: u64, len: u32) -> bool {
        off.checked_add(u64::from(len)).is_some_and(|end| end <= self.live.len() as u64)
    }

    fn write(&mut self, off: u64, data: &[u8]) {
        let o = off as usize;
        self.live[o..o + data.len()].copy_from_slice(data);
        self.dirty.extend(o / BLOCK..(o + data.len()).div_ceil(BLOCK));
    }

    fn flushed(&mut self) {
        for b in std::mem::take(&mut self.dirty) {
            let r = b * BLOCK..((b + 1) * BLOCK).min(self.live.len());
            self.durable[r.clone()].copy_from_slice(&self.live[r]);
        }
    }

    fn crashed(&mut self) {
        for b in std::mem::take(&mut self.dirty) {
            let r = b * BLOCK..((b + 1) * BLOCK).min(self.live.len());
            self.live[r.clone()].copy_from_slice(&self.durable[r]);
        }
    }
}

/// Faults to switch on and off while the server runs.
#[derive(Default)]
pub(crate) struct Faults {
    /// 0: fixed newstyle; 1: oldstyle; 2: newstyle that is not fixed; 3:
    /// no greeting at all (a server busy with another client).
    pub greeting: AtomicU8,
    pub refuse_list: AtomicBool,
    /// An error to answer `NBD_OPT_GO` with (0: none).
    pub refuse_go: AtomicU32,
    /// Each reply waits up to this long, its own time (so replies come in
    /// any order).
    pub delay_us: AtomicU64,
    /// Writes fail with this errno (0: none).
    pub errno_writes: AtomicU32,
    /// The next write ends its connection without a reply, and lands in
    /// the export `late_ms` later.
    pub cut_on_write: AtomicBool,
    pub late_ms: AtomicU64,
    /// Writes get no reply until this is cleared.
    pub hold_writes: AtomicBool,
    /// New connections are closed at once.
    pub away: AtomicBool,
}

struct Inner {
    vols: Mutex<Vec<Vol>>,
    f: Arc<Faults>,
    /// Every connection, for a crash.
    conns: Mutex<Vec<TcpStream>>,
    /// Every request: its command, offset and length.
    log: Mutex<Vec<(u16, u64, u32)>>,
    logged: Condvar,
    out_of_order: AtomicUsize,
    stop: AtomicBool,
}

/// The server: listens on 127.0.0.1 until dropped.
pub(crate) struct Server {
    pub addr: SocketAddr,
    pub f: Arc<Faults>,
    inner: Arc<Inner>,
    accept: Option<JoinHandle<()>>,
}

impl Server {
    pub fn start(vols: Vec<Vol>) -> Server {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let f = Arc::new(Faults::default());
        let inner = Arc::new(Inner {
            vols: Mutex::new(vols),
            f: f.clone(),
            conns: Mutex::new(Vec::new()),
            log: Mutex::new(Vec::new()),
            logged: Condvar::new(),
            out_of_order: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
        });
        let i = inner.clone();
        let accept = thread::spawn(move || {
            for s in l.incoming() {
                if i.stop.load(Relaxed) {
                    return;
                }
                let Ok(s) = s else { continue };
                if i.f.away.load(Relaxed) {
                    continue;
                }
                if let Ok(c) = s.try_clone() {
                    lock(&i.conns).push(c);
                }
                let i = i.clone();
                thread::spawn(move || {
                    let _ = i.handle(s);
                });
            }
        });
        Server { addr, f, inner, accept: Some(accept) }
    }

    /// What an export's disk holds (survives a crash).
    pub fn durable(&self, name: &str, off: u64, len: usize) -> Vec<u8> {
        let vols = lock(&self.inner.vols);
        let v = vols.iter().find(|v| v.name == name).unwrap();
        v.durable[off as usize..off as usize + len].to_vec()
    }

    /// The requests so far: command, offset, length.
    pub fn requests(&self) -> Vec<(u16, u64, u32)> {
        lock(&self.inner.log).clone()
    }

    /// Waits until the requests so far meet `done` (at most 10 s).
    pub fn wait_for(&self, done: impl Fn(&[(u16, u64, u32)]) -> bool) {
        let t = Instant::now();
        let mut log = lock(&self.inner.log);
        while !done(&log) {
            assert!(t.elapsed() < Duration::from_secs(10), "the server did not see what the test waits for: {log:?}");
            log = self.inner.logged.wait_timeout(log, Duration::from_millis(50)).unwrap().0;
        }
    }

    /// Replies sent before that of a request that arrived earlier.
    pub fn out_of_order(&self) -> usize {
        self.inner.out_of_order.load(Relaxed)
    }

    /// The server crashes: every connection ends, and what was not flushed
    /// is lost.
    pub fn crash(&self) {
        for v in lock(&self.inner.vols).iter_mut() {
            v.crashed();
        }
        for c in lock(&self.inner.conns).drain(..) {
            let _ = c.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.inner.stop.store(true, Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(t) = self.accept.take() {
            let _ = t.join();
        }
        for c in lock(&self.inner.conns).drain(..) {
            let _ = c.shutdown(Shutdown::Both);
        }
    }
}

fn opt_reply(s: &mut TcpStream, opt: u32, typ: u32, data: &[u8]) -> io::Result<()> {
    let mut b = Vec::with_capacity(20 + data.len());
    b.extend_from_slice(&OPTION_REPLY_MAGIC.to_be_bytes());
    b.extend_from_slice(&opt.to_be_bytes());
    b.extend_from_slice(&typ.to_be_bytes());
    b.extend_from_slice(&(data.len() as u32).to_be_bytes());
    b.extend_from_slice(data);
    s.write_all(&b)
}

fn read_n(s: &mut TcpStream, n: usize) -> io::Result<Vec<u8>> {
    let mut b = vec![0u8; n];
    s.read_exact(&mut b)?;
    Ok(b)
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes(b[..4].try_into().unwrap())
}

impl Inner {
    fn handle(self: &Arc<Self>, mut s: TcpStream) -> io::Result<()> {
        s.set_nodelay(true)?;
        let silent = |s: &mut TcpStream| {
            let mut sink = Vec::new();
            let _ = s.read_to_end(&mut sink);
        };
        match self.f.greeting.load(Relaxed) {
            1 => {
                s.write_all(&NBDMAGIC.to_be_bytes())?;
                s.write_all(&CLISERV_MAGIC.to_be_bytes())?;
                silent(&mut s);
                return Ok(());
            }
            2 => {
                s.write_all(&NBDMAGIC.to_be_bytes())?;
                s.write_all(&IHAVEOPT.to_be_bytes())?;
                s.write_all(&0u16.to_be_bytes())?;
                silent(&mut s);
                return Ok(());
            }
            3 => {
                silent(&mut s);
                return Ok(());
            }
            _ => {
                s.write_all(&NBDMAGIC.to_be_bytes())?;
                s.write_all(&IHAVEOPT.to_be_bytes())?;
                s.write_all(&(HS_FIXED_NEWSTYLE | HS_NO_ZEROES).to_be_bytes())?;
            }
        }
        read_n(&mut s, 4)?;
        let vol = loop {
            let h = read_n(&mut s, 16)?;
            assert_eq!(h[..8], IHAVEOPT.to_be_bytes(), "an option without IHAVEOPT");
            let (opt, len) = (be32(&h[8..12]), be32(&h[12..16]));
            let d = read_n(&mut s, len as usize)?;
            match opt {
                OPT_LIST if self.f.refuse_list.load(Relaxed) => opt_reply(&mut s, opt, ERR_POLICY, b"listing is off")?,
                OPT_LIST => {
                    let vols = lock(&self.vols);
                    for v in vols.iter() {
                        let mut r = (v.name.len() as u32).to_be_bytes().to_vec();
                        r.extend_from_slice(v.name.as_bytes());
                        r.extend_from_slice(v.about.as_bytes());
                        opt_reply(&mut s, opt, REP_SERVER, &r)?;
                    }
                    drop(vols);
                    opt_reply(&mut s, opt, REP_ACK, &[])?;
                }
                OPT_ABORT => {
                    let _ = opt_reply(&mut s, opt, REP_ACK, &[]);
                    return Ok(());
                }
                OPT_GO => {
                    let n = be32(&d) as usize;
                    let name = String::from_utf8(d[4..4 + n].to_vec()).unwrap();
                    let count = u16::from_be_bytes([d[4 + n], d[5 + n]]) as usize;
                    let asked: Vec<u16> =
                        (0..count).map(|i| u16::from_be_bytes([d[6 + n + 2 * i], d[7 + n + 2 * i]])).collect();
                    let refuse = self.f.refuse_go.load(Relaxed);
                    if refuse != 0 {
                        opt_reply(&mut s, opt, refuse, b"")?;
                        continue;
                    }
                    let vols = lock(&self.vols);
                    let Some(i) = vols.iter().position(|v| v.name == name) else {
                        drop(vols);
                        opt_reply(&mut s, opt, ERR_UNKNOWN, b"no such export")?;
                        continue;
                    };
                    let v = &vols[i];
                    let mut info = INFO_EXPORT.to_be_bytes().to_vec();
                    info.extend_from_slice(&(v.live.len() as u64).to_be_bytes());
                    info.extend_from_slice(&v.flags.to_be_bytes());
                    let block = v.block.filter(|_| asked.contains(&INFO_BLOCK_SIZE));
                    drop(vols);
                    opt_reply(&mut s, opt, REP_INFO, &info)?;
                    if let Some((min, pref, max)) = block {
                        let mut b = INFO_BLOCK_SIZE.to_be_bytes().to_vec();
                        for x in [min, pref, max] {
                            b.extend_from_slice(&x.to_be_bytes());
                        }
                        opt_reply(&mut s, opt, REP_INFO, &b)?;
                    }
                    opt_reply(&mut s, opt, REP_ACK, &[])?;
                    break i;
                }
                _ => opt_reply(&mut s, opt, ERR_UNSUP, b"")?,
            }
        };
        self.transmission(s, vol)
    }

    fn transmission(self: &Arc<Self>, s: TcpStream, vol: usize) -> io::Result<()> {
        let tx = Arc::new(Mutex::new(s.try_clone()?));
        let replied = Arc::new(Mutex::new(0u64));
        let mut rx = s;
        let mut seq = 0u64;
        loop {
            let h = read_n(&mut rx, REQUEST_LEN)?;
            assert_eq!(be32(&h[..4]), REQUEST_MAGIC, "a request without NBD's magic");
            let cmd = u16::from_be_bytes([h[6], h[7]]);
            let cookie = u64::from_be_bytes(h[8..16].try_into().unwrap());
            let off = u64::from_be_bytes(h[16..24].try_into().unwrap());
            let len = be32(&h[24..28]);
            let data = if cmd == CMD_WRITE { read_n(&mut rx, len as usize)? } else { Vec::new() };
            lock(&self.log).push((cmd, off, len));
            self.logged.notify_all();
            if cmd == CMD_DISC {
                return Ok(());
            }
            if cmd == CMD_WRITE && self.f.cut_on_write.swap(false, Relaxed) {
                let (me, late) = (self.clone(), Duration::from_millis(self.f.late_ms.load(Relaxed)));
                thread::spawn(move || {
                    thread::sleep(late);
                    lock(&me.vols)[vol].write(off, &data);
                });
                let _ = rx.shutdown(Shutdown::Both);
                return Ok(());
            }
            seq += 1;
            let (me, tx, replied, my) = (self.clone(), tx.clone(), replied.clone(), seq);
            let job = move || {
                let delay = me.f.delay_us.load(Relaxed);
                if delay > 0 {
                    let wait = cookie.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32;
                    thread::sleep(Duration::from_micros(wait % delay));
                }
                while cmd == CMD_WRITE && me.f.hold_writes.load(Relaxed) {
                    thread::sleep(Duration::from_millis(5));
                }
                let (error, payload) = me.execute(vol, cmd, off, len, &data);
                let mut r = SIMPLE_REPLY_MAGIC.to_be_bytes().to_vec();
                r.extend_from_slice(&error.to_be_bytes());
                r.extend_from_slice(&cookie.to_be_bytes());
                r.extend_from_slice(&payload);
                let mut tx = lock(&tx);
                let mut last = lock(&replied);
                if my < *last {
                    me.out_of_order.fetch_add(1, Relaxed);
                }
                *last = (*last).max(my);
                drop(last);
                let _ = tx.write_all(&r);
            };
            if self.f.delay_us.load(Relaxed) > 0 || self.f.hold_writes.load(Relaxed) {
                thread::spawn(job);
            } else {
                job();
            }
        }
    }

    /// A request's error and data.
    fn execute(&self, vol: usize, cmd: u16, off: u64, len: u32, data: &[u8]) -> (u32, Vec<u8>) {
        const EINVAL: u32 = 22;
        let mut vols = lock(&self.vols);
        let v = &mut vols[vol];
        match cmd {
            CMD_READ if v.fits(off, len) => (0, v.live[off as usize..off as usize + len as usize].to_vec()),
            CMD_WRITE if v.flags & FLAG_READ_ONLY != 0 => (1, Vec::new()),
            CMD_WRITE if v.fits(off, len) => match self.f.errno_writes.load(Relaxed) {
                0 => {
                    v.write(off, data);
                    (0, Vec::new())
                }
                e => (e, Vec::new()),
            },
            CMD_FLUSH => {
                v.flushed();
                (0, Vec::new())
            }
            CMD_TRIM if v.fits(off, len) => {
                v.write(off, &vec![0u8; len as usize]);
                (0, Vec::new())
            }
            _ => (EINVAL, Vec::new()),
        }
    }
}
