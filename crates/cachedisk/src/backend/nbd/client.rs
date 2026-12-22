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

/// The most one trim covers (its length is 32 bits).
const TRIM_MAX: u64 = 1 << 30;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// When this process began to use NBD exports.
fn started() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

/// Holds writes and trims back while the server may still carry out ones
/// sent on a connection that ended: for `nbd_settle` after such an end,
/// and after the process started.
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
        if self.settle.is_zero() {
            return;
        }
        let mut st = lock(&self.st);
        st.until = st.until.max(Instant::now() + self.settle);
        st.told = false;
    }

    /// Waits until writes may go out.
    fn wait(&self) {
        loop {
            let mut st = lock(&self.st);
            let now = Instant::now();
            if now >= st.until {
                return;
            }
            let left = st.until - now;
            if !st.told {
                st.told = true;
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

    /// When writes may go out again (for tests).
    #[cfg(test)]
    pub fn until(&self) -> Instant {
        lock(&self.st).until
    }
}

/// One request that waits for its reply.
struct Waiter {
    cmd: u16,
    /// A read's length.
    len: usize,
    /// Where a read's data goes: its caller's buffer. `None` for a ping,
    /// whose data is dropped.
    into: Option<Dest>,
    /// Where the outcome goes; `None` for a ping.
    slot: Option<Arc<Slot>>,
}

/// A caller's buffer, which the reader thread fills.
struct Dest(*mut u8);

// SAFETY: a `Dest` points into the buffer of a call that waits for its
// slot (`Conn::call` returns only once the slot is set). Only the reader
// thread writes there, after it took the waiter out of the table and
// before it sets the slot; whoever else ends the connection sets the slots
// only of waiters still in the table.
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
    next: u64,
    waiting: HashMap<u64, Waiter>,
    /// Why the connection ended.
    ended: Option<String>,
    /// Writes and trims that wait for their replies.
    changes: usize,
    /// The connection is being closed.
    closing: bool,
    /// When the server last sent something.
    heard: Instant,
    /// A ping waits for its reply.
    pinging: bool,
}

struct Shared {
    st: Mutex<State>,
    /// Wakes the pinger.
    wake: Condvar,
    /// The sending side: a request's header and data go out under it.
    tx: Mutex<Stream>,
    /// For shutting the connection down from any thread.
    sock: Stream,
    gate: Arc<Gate>,
    /// The server's address, for messages.
    addr: String,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.st)
    }

    fn ended(&self, why: &str) -> io::Error {
        io::Error::new(
            io::ErrorKind::ConnectionAborted,
            format!("the connection to the NBD server at {} ended: {why}", self.addr),
        )
    }

    /// Ends the connection: every waiting call fails, and every later one.
    fn end(&self, why: String) {
        let (waiting, why) = {
            let mut st = self.lock();
            if st.ended.is_some() {
                return;
            }
            if st.changes > 0 {
                self.gate.cut();
            }
            let why = if st.closing { "it was closed".to_string() } else { why };
            if !st.closing {
                info!("the connection to the NBD server at {} ended: {why}", self.addr);
            }
            st.ended = Some(why.clone());
            st.changes = 0;
            (std::mem::take(&mut st.waiting), why)
        };
        for w in waiting.into_values() {
            if let Some(s) = w.slot {
                s.set(Err(self.ended(&why)));
            }
        }
        self.wake.notify_all();
        self.sock.shutdown();
    }

    /// The reader thread: replies, until the connection ends.
    fn read_replies(&self, mut rx: Stream) {
        let why = loop {
            let mut h = [0u8; REPLY_LEN];
            if let Err(e) = rx.read_exact(&mut h) {
                break gone(e);
            }
            let (error, cookie) = match proto::reply(&h) {
                Ok(x) => x,
                Err(e) => break e,
            };
            let w = {
                let mut st = self.lock();
                st.heard = Instant::now();
                match st.waiting.remove(&cookie) {
                    Some(w) => {
                        if matches!(w.cmd, CMD_WRITE | CMD_TRIM) {
                            st.changes -= 1;
                        }
                        if w.slot.is_none() {
                            st.pinging = false;
                        }
                        w
                    }
                    None => break format!("the server answered a request it was not sent (cookie {cookie})"),
                }
            };
            let outcome = if error != 0 {
                Err(io::Error::other(format!("the NBD server answered {}", proto::errno(error))))
            } else if w.cmd == CMD_READ {
                let got = match &w.into {
                    // SAFETY: see `Dest`.
                    Some(d) => rx.read_exact(unsafe { std::slice::from_raw_parts_mut(d.0, w.len) }),
                    None => rx.read_exact(&mut vec![0u8; w.len]),
                };
                if let Err(e) = got {
                    let why = gone(e);
                    if let Some(s) = &w.slot {
                        s.set(Err(self.ended(&why)));
                    }
                    break why;
                }
                self.lock().heard = Instant::now();
                Ok(())
            } else {
                Ok(())
            };
            if let Some(s) = &w.slot {
                s.set(outcome);
            }
        };
        self.end(why);
    }

    /// The pinger thread: while calls wait and the server has said nothing
    /// for `after`, a read of one sector (of `len` bytes) at 0 goes out.
    fn ping(&self, len: u32, after: Duration) {
        let mut st = self.lock();
        loop {
            if st.ended.is_some() || st.closing {
                return;
            }
            st = self.wake.wait_timeout(st, after.min(Duration::from_secs(1))).unwrap_or_else(|e| e.into_inner()).0;
            if st.ended.is_some() || st.closing {
                return;
            }
            if st.pinging || st.waiting.is_empty() || st.heard.elapsed() < after {
                continue;
            }
            drop(st);
            // A call that holds the sending side has data in flight already.
            if let Ok(mut tx) = self.tx.try_lock() {
                let cookie = {
                    let mut st = self.lock();
                    if st.ended.is_some() || st.closing {
                        return;
                    }
                    let c = st.next;
                    st.next = st.next.wrapping_add(1);
                    let w = Waiter { cmd: CMD_READ, len: len as usize, into: None, slot: None };
                    st.waiting.insert(c, w);
                    st.pinging = true;
                    c
                };
                if let Err(e) = proto::write_parts(&mut *tx, &[&proto::request(CMD_READ, cookie, 0, len)]) {
                    drop(tx);
                    self.end(format!("cannot send to the server: {e}"));
                    return;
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
    size: u64,
    sector: u32,
    max_io: usize,
    threads: Vec<JoinHandle<()>>,
}

impl Conn {
    /// Connects and opens the export, refusing one cachedisk cannot use.
    pub fn open(addr: &Address, name: &str, timeout: Duration, gate: Arc<Gate>) -> Result<Conn, String> {
        let (s, export) = proto::open(addr, name, timeout)?;
        if let Some(why) = export.unusable() {
            return Err(format!("cachedisk cannot use {}: {why}", addr.uri(name)));
        }
        Conn::start(s, export, gate, addr.to_string(), PING_AFTER)
    }

    /// Connects and opens the export to look at it: also one cachedisk
    /// cannot use.
    pub fn look(addr: &Address, name: &str, timeout: Duration) -> Result<Conn, String> {
        let (s, export) = proto::open(addr, name, timeout)?;
        Conn::start(s, export, Arc::new(Gate::new(Duration::ZERO)), addr.to_string(), PING_AFTER)
    }

    fn start(s: Stream, export: Export, gate: Arc<Gate>, addr: String, ping_after: Duration) -> Result<Conn, String> {
        let set_up = {
            let addr = addr.clone();
            move |e: io::Error| format!("cannot set up the connection to the NBD server at {addr}: {e}")
        };
        let (rx, sock) = (s.try_clone().map_err(&set_up)?, s.try_clone().map_err(&set_up)?);
        let st = State {
            next: 1,
            waiting: HashMap::new(),
            ended: None,
            changes: 0,
            closing: false,
            heard: Instant::now(),
            pinging: false,
        };
        let sh = Arc::new(Shared { st: Mutex::new(st), wake: Condvar::new(), tx: Mutex::new(s), sock, gate, addr });
        let mut c = Conn {
            sh: sh.clone(),
            export,
            size: export.usable_size(),
            sector: export.sector(),
            max_io: export.max_io(),
            threads: Vec::new(),
        };
        let reader = sh.clone();
        c.threads.push(
            thread::Builder::new()
                .name("nbd-replies".into())
                .spawn(move || reader.read_replies(rx))
                .map_err(&set_up)?,
        );
        let sector = c.sector;
        c.threads.push(
            thread::Builder::new()
                .name("nbd-ping".into())
                .spawn(move || sh.ping(sector, ping_after))
                .map_err(&set_up)?,
        );
        Ok(c)
    }

    pub fn export(&self) -> &Export {
        &self.export
    }

    /// Sends one request and waits for its reply. `data`: a write's;
    /// `into`: where a read's goes.
    fn call(&self, cmd: u16, off: u64, len: u32, data: &[u8], into: Option<&mut [u8]>) -> io::Result<()> {
        let changes = matches!(cmd, CMD_WRITE | CMD_TRIM);
        if changes {
            if let Some(why) = self.sh.lock().ended.clone() {
                return Err(self.sh.ended(&why));
            }
            self.sh.gate.wait();
        }
        let slot = Arc::new(Slot::default());
        let cookie = {
            let mut st = self.sh.lock();
            if let Some(why) = st.ended.clone() {
                return Err(self.sh.ended(&why));
            }
            let c = st.next;
            st.next = st.next.wrapping_add(1);
            let into = into.map(|b| Dest(b.as_mut_ptr()));
            st.waiting.insert(c, Waiter { cmd, len: len as usize, into, slot: Some(slot.clone()) });
            st.changes += changes as usize;
            c
        };
        let header = proto::request(cmd, cookie, off, len);
        let sent = proto::write_parts(&mut *lock(&self.sh.tx), &[&header, data]);
        if let Err(e) = sent {
            self.sh.end(format!("cannot send to the server: {e}"));
        }
        slot.wait()
    }

    fn check(&self, off: u64, len: u64) -> io::Result<()> {
        let s = u64::from(self.sector);
        if off % s != 0 || len % s != 0 || off.checked_add(len).map_or(true, |end| end > self.size) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "I/O at {off} of {len} bytes does not fit the export ({} bytes of {s}-byte sectors)",
                    self.size
                ),
            ));
        }
        Ok(())
    }
}

impl Storage for Conn {
    fn size(&self) -> u64 {
        self.size
    }

    fn sector_size(&self) -> u32 {
        self.sector
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        self.check(off, buf.len() as u64)?;
        let mut at = off;
        for chunk in buf.chunks_mut(self.max_io) {
            let n = chunk.len();
            self.call(CMD_READ, at, n as u32, &[], Some(chunk))?;
            at += n as u64;
        }
        Ok(())
    }

    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        self.check(off, buf.len() as u64)?;
        let mut at = off;
        for chunk in buf.chunks(self.max_io) {
            self.call(CMD_WRITE, at, chunk.len() as u32, chunk, None)?;
            at += chunk.len() as u64;
        }
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        self.call(CMD_FLUSH, 0, 0, &[], None)
    }

    /// Trims only if the server takes them; otherwise nothing changes,
    /// which a trim allows.
    fn trim(&self, off: u64, len: u64) -> io::Result<()> {
        self.check(off, len)?;
        if !self.export.trims() {
            return Ok(());
        }
        let step = TRIM_MAX / u64::from(self.sector) * u64::from(self.sector);
        let (mut at, end) = (off, off + len);
        while at < end {
            let n = (end - at).min(step);
            self.call(CMD_TRIM, at, n as u32, &[], None)?;
            at += n;
        }
        Ok(())
    }
}

impl Drop for Conn {
    /// Says goodbye (`NBD_CMD_DISC`) when nothing is in flight, then closes
    /// the connection.
    fn drop(&mut self) {
        let idle = {
            let mut st = self.sh.lock();
            st.closing = true;
            st.ended.is_none() && st.waiting.is_empty()
        };
        if idle {
            if let Ok(mut tx) = self.sh.tx.try_lock() {
                let _ = proto::write_parts(&mut *tx, &[&proto::request(CMD_DISC, 0, 0, 0)]);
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
