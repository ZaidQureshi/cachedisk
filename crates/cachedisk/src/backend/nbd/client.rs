//! A connection to an NBD export, as the engine's [`Storage`]: one socket,
//! many requests in flight.
//!
//! A request goes out under a lock, header and data in one call; a reader
//! thread matches the replies to the waiting calls by cookie (a server may
//! answer in any order) and reads a read's data straight into its caller's
//! buffer. Any failure of the socket ends the connection: every call that
//! waits fails, and so does every later one. The engine then opens the
//! export again, on a new connection.
//!
//! No timer ends a live connection: a write the server has may still reach
//! the export while its reply is late, so its call waits on (the engine
//! gives up on it at its deadline, and sends no new write until it
//! returns). While calls wait and the server says nothing, a ping (a read
//! of one sector) keeps data in flight, so that TCP notices a server that
//! is gone.
//!
//! When a connection ends while writes are in flight, the server may still
//! carry some of them out. The next writes wait `nbd_settle` seconds (the
//! [`Gate`]), and so do the first writes of the process: one before it may
//! have ended a moment ago.

use super::proto::{self, Address, Export, Stream, CMD_DISC, CMD_FLUSH, CMD_READ, CMD_TRIM, CMD_WRITE, REPLY_LEN};
use cachedisk_engine::Storage;
use iscsi_target::info;
use std::collections::HashMap;
use std::io::{self, Read};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How long calls wait on a silent server before a ping goes out.
pub(super) const PING_AFTER: Duration = Duration::from_secs(5);

/// The most bytes one trim covers, as its length has 32 bits: a multiple of every sector size.
const TRIM_MAX: u64 = 1 << 30;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// When this process began to use NBD exports.
fn started() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

/// Holds writes and trims back for `settle` after a connection ended with some in flight, which the server
/// may still carry out on top of newer ones. The process before this one may have left some too, so the
/// wait also applies after start.
#[derive(Debug)]
pub(crate) struct Gate {
    settle: Duration,
    st: Mutex<GateState>,
}

#[derive(Debug)]
struct GateState {
    until: Instant,
    /// Whether the wait since the last cut was logged.
    told: bool,
}

impl Gate {
    pub fn new(settle: Duration) -> Gate {
        Gate { settle, st: Mutex::new(GateState { until: started() + settle, told: true }) }
    }

    /// A connection ended while writes were in flight.
    fn cut(&self) {
        if !self.settle.is_zero() {
            let mut st = lock(&self.st);
            st.until = st.until.max(Instant::now() + self.settle);
            st.told = false;
        }
    }

    /// Waits until writes may go out.
    fn wait(&self) {
        loop {
            let mut st = lock(&self.st);
            let left = st.until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            if !std::mem::replace(&mut st.told, true) {
                info!(
                    "writes to the NBD export wait {:.1} s: the server may still carry out writes sent before the \
                     connection ended (nbd_settle)",
                    left.as_secs_f64()
                );
            }
            drop(st);
            thread::sleep(left);
        }
    }

    #[cfg(test)]
    pub fn until(&self) -> Instant {
        lock(&self.st).until
    }
}

/// One request that waits for its reply.
struct Waiter {
    cmd: u16,
    /// A read's length in bytes.
    len: usize,
    /// `None` for a ping, as is `slot`: its data is dropped.
    into: Option<Dest>,
    slot: Option<Arc<Slot>>,
}

/// The buffer of a read's caller, which the reader thread fills.
struct Dest(*mut u8);

// SAFETY: it points into the buffer of a call that returns only once its slot is set. Only the reader
// thread writes there, after it took the waiter out of the table and before it sets the slot; whoever else
// ends the connection sets the slots only of waiters still in the table.
unsafe impl Send for Dest {}

/// A call's outcome, and its wake-up.
#[derive(Default)]
struct Slot {
    done: Mutex<Option<io::Result<()>>>,
    cv: Condvar,
}

impl Slot {
    fn set(&self, r: io::Result<()>) {
        *lock(&self.done) = Some(r);
        self.cv.notify_one();
    }

    fn wait(&self) -> io::Result<()> {
        let mut g = lock(&self.done);
        loop {
            if let Some(r) = g.take() {
                return r;
            }
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }
}

struct State {
    /// The next request's cookie.
    next: u64,
    waiting: HashMap<u64, Waiter>,
    /// Why the connection ended.
    ended: Option<String>,
    /// Writes and trims among `waiting`.
    changes: usize,
    closing: bool,
    /// When the server last sent something.
    heard: Instant,
    pinging: bool,
}

struct Shared {
    st: Mutex<State>,
    /// Wakes the pinger.
    wake: Condvar,
    /// A request's header and data go out under this lock.
    tx: Mutex<Stream>,
    /// For shutting the connection down from any thread.
    sock: Stream,
    gate: Arc<Gate>,
    /// The server's address, for messages.
    addr: String,
}

/// Whether the export's data changes: such a request waits for the gate.
fn is_change(cmd: u16) -> bool {
    matches!(cmd, CMD_WRITE | CMD_TRIM)
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.st)
    }

    fn ended(&self, why: &str) -> io::Error {
        let msg = format!("the connection to the NBD server at {} ended: {why}", self.addr);
        io::Error::new(io::ErrorKind::ConnectionAborted, msg)
    }

    /// The state of a connection that can still take requests.
    fn live(&self) -> io::Result<MutexGuard<'_, State>> {
        let st = self.lock();
        match &st.ended {
            Some(why) => Err(self.ended(why)),
            None if st.closing => Err(self.ended("it was closed")),
            None => Ok(st),
        }
    }

    /// Lets `w` wait for the reply to the request with the returned cookie.
    fn enter(&self, w: Waiter) -> io::Result<u64> {
        let mut st = self.live()?;
        let cookie = st.next;
        st.next = cookie.wrapping_add(1);
        st.changes += usize::from(is_change(w.cmd));
        st.pinging |= w.slot.is_none();
        st.waiting.insert(cookie, w);
        Ok(cookie)
    }

    fn send(&self, mut tx: MutexGuard<'_, Stream>, header: &[u8], data: &[u8]) {
        let sent = proto::send(&mut *tx, header, data);
        drop(tx);
        if let Err(e) = sent {
            self.end(format!("cannot send to the server: {e}"));
        }
    }

    /// Ends the connection: every waiting call fails, and every later one.
    fn end(&self, why: String) {
        let mut st = self.lock();
        if st.ended.is_some() {
            return;
        }
        if st.changes > 0 {
            self.gate.cut();
        }
        let why = if st.closing { "it was closed".into() } else { why };
        if !st.closing {
            info!("the connection to the NBD server at {} ended: {why}", self.addr);
        }
        st.ended = Some(why.clone());
        st.changes = 0;
        let waiting = std::mem::take(&mut st.waiting);
        drop(st);
        for slot in waiting.into_values().filter_map(|w| w.slot) {
            slot.set(Err(self.ended(&why)));
        }
        self.wake.notify_all();
        self.sock.shutdown();
    }

    /// The reader thread.
    fn read_replies(&self, mut rx: Stream) {
        let why = loop {
            if let Err(why) = self.read_reply(&mut rx) {
                break why;
            }
        };
        self.end(why);
    }

    /// Hands one reply to the call that waits for it. An error is why the connection has to end.
    fn read_reply(&self, rx: &mut Stream) -> Result<(), String> {
        let mut h = [0; REPLY_LEN];
        rx.read_exact(&mut h).map_err(gone)?;
        let (error, cookie) = proto::reply(&h)?;
        let w = {
            let mut st = self.lock();
            st.heard = Instant::now();
            let w = st.waiting.remove(&cookie);
            let w = w.ok_or_else(|| format!("the server answered a request it was not sent (cookie {cookie})"))?;
            st.changes -= usize::from(is_change(w.cmd));
            st.pinging &= w.slot.is_some();
            w
        };
        let set = |r| {
            if let Some(s) = &w.slot {
                s.set(r);
            }
        };
        if error != 0 {
            set(Err(io::Error::other(format!("the NBD server answered {}", proto::errno(error)))));
            return Ok(());
        }
        if w.cmd == CMD_READ {
            let got = match &w.into {
                // SAFETY: see `Dest`; the buffer has `len` bytes.
                Some(d) => rx.read_exact(unsafe { std::slice::from_raw_parts_mut(d.0, w.len) }),
                None => rx.read_exact(&mut vec![0; w.len]),
            };
            if let Err(e) = got {
                let why = gone(e);
                set(Err(self.ended(&why)));
                return Err(why);
            }
            self.lock().heard = Instant::now();
        }
        set(Ok(()));
        Ok(())
    }

    /// The pinger thread: reads the first `len` bytes while calls wait and the server has said nothing for
    /// `after`.
    fn ping(&self, len: u32, after: Duration) {
        let mut st = self.lock();
        while st.ended.is_none() && !st.closing {
            st = self.wake.wait_timeout(st, after.min(Duration::from_secs(1))).unwrap_or_else(|e| e.into_inner()).0;
            if st.pinging || st.waiting.is_empty() || st.heard.elapsed() < after {
                continue;
            }
            drop(st);
            // A call that holds the sending side has data in flight already.
            if let Ok(tx) = self.tx.try_lock() {
                if let Ok(cookie) = self.enter(Waiter { cmd: CMD_READ, len: len as usize, into: None, slot: None }) {
                    self.send(tx, &proto::request(CMD_READ, cookie, 0, len), &[]);
                }
            }
            st = self.lock();
        }
    }
}

/// What a failed read of the socket means.
fn gone(e: io::Error) -> String {
    match e.kind() {
        io::ErrorKind::UnexpectedEof => "the server closed the connection".into(),
        _ => e.to_string(),
    }
}

/// A connection to an export.
pub(crate) struct Conn {
    sh: Arc<Shared>,
    export: Export,
    max_io: usize,
    threads: Vec<JoinHandle<()>>,
}

impl Conn {
    /// Refuses an export cachedisk cannot use.
    pub fn open(addr: &Address, name: &str, timeout: Duration, gate: Arc<Gate>) -> Result<Conn, String> {
        let (s, export) = proto::open(addr, name, timeout)?;
        if let Some(why) = export.unusable() {
            return Err(format!("cachedisk cannot use {}: {why}", addr.uri(name)));
        }
        Conn::start(s, export, gate, addr.to_string(), PING_AFTER)
    }

    /// Opens any export, only to look at it.
    pub fn look(addr: &Address, name: &str, timeout: Duration) -> Result<Conn, String> {
        let (s, export) = proto::open(addr, name, timeout)?;
        Conn::start(s, export, Arc::new(Gate::new(Duration::ZERO)), addr.to_string(), PING_AFTER)
    }

    fn start(s: Stream, export: Export, gate: Arc<Gate>, addr: String, ping_after: Duration) -> Result<Conn, String> {
        let failed = format!("cannot set up the connection to the NBD server at {addr}");
        let set_up = |e: io::Error| format!("{failed}: {e}");
        let rx = s.try_clone().map_err(set_up)?;
        let sock = s.try_clone().map_err(set_up)?;
        let st = Mutex::new(State {
            next: 1,
            waiting: HashMap::new(),
            ended: None,
            changes: 0,
            closing: false,
            heard: Instant::now(),
            pinging: false,
        });
        let sh = Arc::new(Shared { st, wake: Condvar::new(), tx: Mutex::new(s), sock, gate, addr });
        // Dropping it ends the first thread if the second cannot start.
        let mut c = Conn { sh: sh.clone(), export, max_io: export.max_io(), threads: Vec::new() };
        let reader = sh.clone();
        let mut spawn = |name: &str, body: Box<dyn FnOnce() + Send>| {
            let thread = thread::Builder::new().name(name.into()).spawn(body).map_err(set_up)?;
            c.threads.push(thread);
            Ok::<_, String>(())
        };
        spawn("nbd-replies", Box::new(move || reader.read_replies(rx)))?;
        spawn("nbd-ping", Box::new(move || sh.ping(export.sector(), ping_after)))?;
        Ok(c)
    }

    pub fn export(&self) -> &Export {
        &self.export
    }

    /// Sends one request and waits for its reply. `data` is a write's; a read's goes `into` its buffer of
    /// `len` bytes.
    fn call(&self, cmd: u16, off: u64, len: u32, data: &[u8], into: Option<&mut [u8]>) -> io::Result<()> {
        if is_change(cmd) {
            // A connection that ended fails the write at once, not after the wait.
            drop(self.sh.live()?);
            self.sh.gate.wait();
        }
        let slot = Arc::new(Slot::default());
        let into = into.map(|b| Dest(b.as_mut_ptr()));
        let cookie = self.sh.enter(Waiter { cmd, len: len as usize, into, slot: Some(slot.clone()) })?;
        self.sh.send(lock(&self.sh.tx), &proto::request(cmd, cookie, off, len), data);
        slot.wait()
    }

    fn check(&self, off: u64, len: u64) -> io::Result<()> {
        let (size, s) = (self.size(), u64::from(self.sector_size()));
        if off % s == 0 && len % s == 0 && off.checked_add(len).is_some_and(|end| end <= size) {
            return Ok(());
        }
        let msg = format!("I/O at {off} of {len} bytes does not fit the export ({size} bytes of {s}-byte sectors)");
        Err(io::Error::new(io::ErrorKind::InvalidInput, msg))
    }
}

impl Storage for Conn {
    fn size(&self) -> u64 {
        self.export.usable_size()
    }

    fn sector_size(&self) -> u32 {
        self.export.sector()
    }

    fn read_at(&self, mut off: u64, buf: &mut [u8]) -> io::Result<()> {
        self.check(off, buf.len() as u64)?;
        for chunk in buf.chunks_mut(self.max_io) {
            let len = chunk.len() as u32;
            self.call(CMD_READ, off, len, &[], Some(chunk))?;
            off += u64::from(len);
        }
        Ok(())
    }

    fn write_at(&self, mut off: u64, buf: &[u8]) -> io::Result<()> {
        self.check(off, buf.len() as u64)?;
        for chunk in buf.chunks(self.max_io) {
            self.call(CMD_WRITE, off, chunk.len() as u32, chunk, None)?;
            off += chunk.len() as u64;
        }
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        self.call(CMD_FLUSH, 0, 0, &[], None)
    }

    /// Does nothing if the server takes no trims.
    fn trim(&self, mut off: u64, len: u64) -> io::Result<()> {
        self.check(off, len)?;
        if !self.export.trims() {
            return Ok(());
        }
        let end = off + len;
        while off < end {
            let n = (end - off).min(TRIM_MAX);
            self.call(CMD_TRIM, off, n as u32, &[], None)?;
            off += n;
        }
        Ok(())
    }
}

impl Drop for Conn {
    /// Says goodbye to the server if nothing is in flight.
    fn drop(&mut self) {
        let idle = {
            let mut st = self.sh.lock();
            st.closing = true;
            st.ended.is_none() && st.waiting.is_empty()
        };
        if idle {
            if let Ok(mut tx) = self.sh.tx.try_lock() {
                let _ = proto::send(&mut *tx, &proto::request(CMD_DISC, 0, 0, 0), &[]);
            }
        }
        self.sh.end(String::new());
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testserver::{Server, Vol};
    use super::*;
    use cachedisk_engine::MemStorage;
    use std::sync::atomic::Ordering::Relaxed;

    const MIB: u64 = 1 << 20;

    fn connect(s: &Server, name: &str) -> Conn {
        let addr = Address::parse(&s.addr.to_string()).unwrap();
        Conn::open(&addr, name, Duration::from_secs(5), Arc::new(Gate::new(Duration::ZERO))).unwrap()
    }

    #[test]
    fn reads_writes_flushes_and_trims_reach_the_export() {
        let s = Server::start(vec![Vol::new("m", 8 * MIB)]);
        let c = connect(&s, "m");
        assert_eq!((c.size(), c.sector_size()), (8 * MIB, 512));
        let data: Vec<u8> = (0..64 << 10).map(|i| (i * 7 % 251) as u8).collect();
        c.write_at(4096, &data).unwrap();
        let mut back = vec![0u8; data.len()];
        c.read_at(4096, &mut back).unwrap();
        assert_eq!(back, data);
        assert!(!s.durable("m", 4096, 512).iter().any(|&b| b != 0), "not yet flushed");
        c.flush().unwrap();
        assert_eq!(s.durable("m", 4096, 512), &data[..512]);
        c.trim(4096, 4096).unwrap();
        c.read_at(4096, &mut back[..4096]).unwrap();
        assert!(back[..4096].iter().all(|&b| b == 0));
        // Requests that do not fit fail before they are sent.
        assert_eq!(c.write_at(100, &[0; 512]).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert!(c.read_at(8 * MIB - 512, &mut [0; 1024]).is_err());
        let n = s.requests().len();
        drop(c);
        // A goodbye, once nothing is in flight.
        s.wait_for(|r| r.len() == n + 1);
        assert_eq!(s.requests()[n].0, CMD_DISC);
    }

    #[test]
    fn many_threads_with_replies_in_any_order() {
        let s = Server::start(vec![Vol::new("", 16 * MIB)]);
        s.f.delay_us.store(2000, Relaxed);
        let c = Arc::new(connect(&s, ""));
        let model = Arc::new(MemStorage::new(16 * MIB, 512));
        let threads: Vec<_> = (0..16u64)
            .map(|t| {
                let (c, model) = (c.clone(), model.clone());
                thread::spawn(move || {
                    // Each thread has its own MiB.
                    let mut x = t + 1;
                    for _ in 0..40 {
                        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                        let off = t * MIB + (x >> 33) % 120 * 8192;
                        let len = ((x >> 20) % 16 + 1) as usize * 512;
                        let data = vec![(x >> 40) as u8 | 1; len];
                        c.write_at(off, &data).unwrap();
                        model.write_at(off, &data).unwrap();
                        let mut b = vec![0u8; len];
                        c.read_at(off, &mut b).unwrap();
                        assert_eq!(b, data);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let (mut a, mut b) = (vec![0u8; 16 * MIB as usize], vec![0u8; 16 * MIB as usize]);
        c.read_at(0, &mut a).unwrap();
        model.read_at(0, &mut b).unwrap();
        assert!(a == b, "the export holds what the threads wrote");
        assert!(s.out_of_order() > 0, "the server answered out of order");
    }

    #[test]
    fn requests_larger_than_the_server_takes_are_split() {
        let s = Server::start(vec![Vol::new("m", 4 * MIB).block(4096, 4096, 64 << 10).trims(false)]);
        let c = connect(&s, "m");
        assert_eq!((c.sector_size(), c.max_io), (4096, 64 << 10));
        let data = vec![9u8; MIB as usize];
        c.write_at(MIB, &data).unwrap();
        let mut back = vec![0u8; data.len()];
        c.read_at(MIB, &mut back).unwrap();
        assert_eq!(back, data);
        let r = s.requests();
        assert_eq!(r.iter().filter(|q| q.0 == CMD_WRITE).count(), 16);
        assert!(r.iter().all(|q| q.2 <= 64 << 10 && q.1 % 4096 == 0));
        // A server without trims gets none.
        c.trim(MIB, MIB).unwrap();
        assert!(s.requests().iter().all(|q| q.0 != CMD_TRIM));
        c.read_at(MIB, &mut back).unwrap();
        assert_eq!(back, data);
    }

    #[test]
    fn errors_fail_the_request_and_a_lost_connection_fails_everything() {
        let s = Server::start(vec![Vol::new("m", 4 * MIB)]);
        let gate = Arc::new(Gate::new(Duration::from_millis(300)));
        // Past the start's settle time.
        thread::sleep(Duration::from_millis(300).saturating_sub(started().elapsed()));
        let addr = Address::parse(&s.addr.to_string()).unwrap();
        let c = Conn::open(&addr, "m", Duration::from_secs(5), gate.clone()).unwrap();
        s.f.errno_writes.store(28, Relaxed);
        let e = c.write_at(0, &[1; 512]).unwrap_err();
        assert_eq!(e.to_string(), "the NBD server answered ENOSPC: no space left");
        s.f.errno_writes.store(0, Relaxed);
        c.write_at(0, &[1; 512]).unwrap();
        // The server drops the connection with a write in flight, and
        // carries the write out later.
        s.f.late_ms.store(150, Relaxed);
        s.f.cut_on_write.store(true, Relaxed);
        let t0 = Instant::now();
        let e = c.write_at(4096, &[2; 512]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted);
        assert!(e.to_string().contains("ended: the server closed the connection"), "{e}");
        assert!(gate.until() >= t0 + Duration::from_millis(300), "writes wait for the late one");
        // The connection stays dead.
        assert_eq!(c.read_at(0, &mut [0; 512]).unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
        // A new one: reads go at once, writes wait the settle time, and
        // land after the late write.
        let c = Conn::open(&addr, "m", Duration::from_secs(5), gate.clone()).unwrap();
        let mut b = [0u8; 512];
        c.read_at(0, &mut b).unwrap();
        assert!(t0.elapsed() < Duration::from_millis(250), "reads do not wait");
        c.write_at(4096, &[3; 512]).unwrap();
        assert!(t0.elapsed() >= Duration::from_millis(300), "{:?}", t0.elapsed());
        thread::sleep(Duration::from_millis(100));
        c.read_at(4096, &mut b).unwrap();
        assert_eq!(b, [3; 512], "the newer write is the one that stays");
    }

    #[test]
    fn a_silent_server_gets_pings_and_calls_wait_for_it() {
        let s = Server::start(vec![Vol::new("m", 4 * MIB)]);
        let addr = Address::parse(&s.addr.to_string()).unwrap();
        let (st, e) = proto::open(&addr, "m", Duration::from_secs(5)).unwrap();
        let gate = Arc::new(Gate::new(Duration::ZERO));
        let c = Arc::new(Conn::start(st, e, gate, addr.to_string(), Duration::from_millis(200)).unwrap());
        s.f.hold_writes.store(true, Relaxed);
        let w = {
            let c = c.clone();
            thread::spawn(move || c.write_at(0, &[5; 512]))
        };
        // The write waits; the pinger reads the first sector meanwhile.
        s.wait_for(|r| r.iter().any(|q| q.0 == CMD_READ && q.1 == 0 && q.2 == 512));
        thread::sleep(Duration::from_millis(300));
        assert!(!w.is_finished(), "no timer ends a write the server has");
        s.f.hold_writes.store(false, Relaxed);
        w.join().unwrap().unwrap();
        let mut b = [0u8; 512];
        c.read_at(0, &mut b).unwrap();
        assert_eq!(b, [5; 512]);
    }

    #[test]
    fn exports_cachedisk_cannot_use_are_refused() {
        let s = Server::start(vec![
            Vol::new("ro", 4 * MIB).read_only(),
            Vol::new("noflush", 4 * MIB).flush(false),
            Vol::new("big", 4 * MIB).block(8192, 8192, MIB as u32),
        ]);
        let addr = Address::parse(&s.addr.to_string()).unwrap();
        let open = |n: &str| Conn::open(&addr, n, Duration::from_secs(5), Arc::new(Gate::new(Duration::ZERO)));
        assert!(open("ro").err().unwrap().ends_with("/ro: the server offers it read-only"));
        assert!(open("noflush").err().unwrap().contains("takes no flushes"));
        assert!(open("big").err().unwrap().contains("8192 bytes"));
        assert!(open("nope").err().unwrap().contains("has no export named \"nope\""));
        // Looking at one is fine.
        let c = Conn::look(&addr, "ro", Duration::from_secs(5)).unwrap();
        assert_eq!(c.export().unusable().unwrap(), "the server offers it read-only");
    }
}
