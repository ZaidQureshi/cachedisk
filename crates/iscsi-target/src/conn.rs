//! One iSCSI connection: login, then the full feature phase.
//!
//! The reading thread parses PDUs, collects Data-Out, executes SCSI commands
//! and hands everything it wants to send to a writer thread. Only the writer
//! assigns StatSN, so status numbers always go out in order. A connection
//! may share its session with others (see the `session` module). Reads the
//! device can serve straight from a file skip the worker pools (see the
//! `fast` module).

mod fast;

use crate::aio::Done;
use crate::device::Piece;
use crate::params::{self, Params};
use crate::pdu::{self, op, reject, Bhs, RESERVED_TAG};
use crate::scsi::{status, Outcome, Sense};
use crate::sendq::{self, SendQueue};
use crate::session::{Fence, Membership, Running, Seq, Session, Sn};
use crate::wire::{self, nanos};
use crate::{chap, debug, info, lock, text, trace, warn, Target};
use aligned_buf::{AlignedBuf, BufPool};
use fast::Fast;
use std::cmp::Ordering::{Equal, Greater, Less};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// More than the 8192 bytes a login PDU may carry (RFC 7143, 6.1).
const LOGIN_MAX_DATA: usize = 64 * 1024;

/// How long a closed connection waits for its commands before it leaves a session of several connections,
/// for which a new session of the same initiator waits (see `Target::reinstate`).
const DRAIN_WAIT: Duration = Duration::from_secs(60);

/// A batch of this many bytes keeps the connection busy, so it does not wait for more responses.
const COALESCE_MAX_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionType {
    Normal,
    Discovery,
}

pub struct LoginResult {
    pub session_type: SessionType,
    pub params: Params,
    pub initiator: String,
    /// The next one to send.
    pub stat_sn: u32,
    /// Of the first command in the full feature phase.
    pub cmd_sn: u32,
    pub tsih: u16,
    pub cid: u16,
    /// Whether another connection started the session.
    pub joined: bool,
    /// Set if the session may have several connections.
    pub(crate) member: Option<Membership>,
}

/// What a connection works on, to time the pauses between commands.
#[derive(Default)]
struct Flow {
    /// Commands ready to run or running whose response has not been sent.
    busy: u32,
    /// When `busy` last dropped to zero, until the pause is counted.
    idle_since: Option<Instant>,
}

impl Flow {
    /// `n` responses were sent, or dropped.
    fn done(&mut self, n: u32, now: Instant) {
        self.busy = self.busy.saturating_sub(n);
        if self.busy == 0 {
            self.idle_since = Some(now);
        }
    }
}

#[derive(Clone, Copy)]
struct Task {
    itt: u32,
    lun: u64,
    cdb: [u8; 16],
    is_read: bool,
    edtl: u32,
    /// When it had arrived with all of its data.
    ready: Instant,
}

/// The end of a SCSI command. With GOOD status its data goes out as Data-In PDUs, the last of which
/// carries the status.
struct Response {
    task: Task,
    outcome: Outcome,
    data: AlignedBuf,
    /// The flag (0x02 underflow, 0x04 overflow) and the count.
    residual: (u8, u32),
    queued: Instant,
}

impl Task {
    /// `moved`: the bytes the command has to transfer, which may not be what the initiator expects.
    fn respond(self, outcome: Outcome, data: AlignedBuf, moved: usize) -> Response {
        let edtl = self.edtl as usize;
        let residual = match edtl.cmp(&moved) {
            Greater => (0x02, (edtl - moved) as u32),
            Less => (0x04, (moved - edtl) as u32),
            Equal => (0, 0),
        };
        Response { task: self, outcome, data, residual, queued: Instant::now() }
    }
}

/// Something for the writer to send.
enum Out {
    Scsi(Response),
    /// Any other PDU, but for its sequence numbers and data length. `close` ends the connection after it.
    Pdu {
        header: Bhs,
        data: Vec<u8>,
        close: bool,
    },
}

fn final_pdu(opcode: u8, itt: u32) -> Bhs {
    let mut h = Bhs::new(opcode);
    h.set_flags(0x80);
    h.set_itt(itt);
    h
}

/// Sends to the writer. With direct reads the writer sleeps on their completions rather than on the
/// channel, so each send, and the drop of a sender, wakes it.
#[derive(Clone)]
struct Tx {
    tx: Sender<Out>,
    /// Dropped after `tx`, so that the writer finds the channel closed.
    poke: PokeOnDrop,
}

#[derive(Clone)]
struct PokeOnDrop(Option<Arc<Fast>>);

impl PokeOnDrop {
    fn poke(&self) {
        if let Some(fast) = &self.0 {
            fast.poke();
        }
    }
}

impl Drop for PokeOnDrop {
    fn drop(&mut self) {
        self.poke();
    }
}

impl Tx {
    /// The writer only goes away after an I/O error, which the reader then sees too.
    fn send(&self, out: Out) {
        let _ = self.tx.send(out);
        self.poke.poke();
    }

    fn pdu(&self, header: Bhs, data: Vec<u8>) {
        self.send(Out::Pdu { header, data, close: false });
    }
}

/// What a connection's reader, its writer and its commands on the pools share.
struct Conn {
    target: Arc<Target>,
    pool: BufPool,
    running: Arc<Running>,
    seq: Arc<Seq>,
    flow: Mutex<Flow>,
    fast: Option<Arc<Fast>>,
}

impl Conn {
    fn execute(&self, task: Task, dout: &[u8], fail: Option<Sense>) -> Response {
        let lu = &self.target.lun;
        let mut din = if task.is_read { self.pool.take(task.edtl as usize) } else { AlignedBuf::new() };
        let outcome = match fail {
            Some(sense) => Outcome::check(sense),
            None => lu.execute(pdu::decode_lun(task.lun), &task.cdb, dout, &mut din),
        };
        let good = outcome.status == status::GOOD;
        if !good {
            debug!("command {:02x?} -> status {:#04x} sense {:?}", &task.cdb[..10], outcome.status, outcome.sense);
        }
        let moved = match (task.is_read, good) {
            (true, true) => din.len(),
            (true, false) => 0,
            (false, _) => lu.expected_data_out(&task.cdb).unwrap_or(task.edtl as usize),
        };
        task.respond(outcome, din, moved)
    }

    /// Runs a command registered as running on the pool for its kind, then hands `deliver` its response,
    /// as [`Conn::finish`] does.
    fn spawn(self: &Arc<Self>, task: Task, dout: AlignedBuf, deliver: impl FnOnce(Option<Response>) + Send + 'static) {
        let reads = reads_medium(task.cdb[0]);
        let pool = if reads { &self.target.readers } else { &self.target.workers };
        let conn = self.clone();
        let handed = Instant::now();
        pool.as_ref().expect("the target has worker pools").spawn(move || {
            let queued = nanos(handed.elapsed());
            let run = || conn.execute(task, &dout, None);
            let response = catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|_| {
                crate::error!("command {:02x?} panicked", &task.cdb[..10]);
                let moved = if task.is_read { 0 } else { task.edtl as usize };
                task.respond(Outcome::check(Sense::INTERNAL_TARGET_FAILURE), AlignedBuf::new(), moved)
            });
            conn.pool.put(dout);
            let c = &conn.target.counters;
            c.commands.fetch_add(1, Ordering::Relaxed);
            c.queued_ns.fetch_add(queued, Ordering::Relaxed);
            c.command_ns.fetch_add(nanos(handed.elapsed()), Ordering::Relaxed);
            if reads {
                c.reads.fetch_add(1, Ordering::Relaxed);
                c.read_queued_ns.fetch_add(queued, Ordering::Relaxed);
            }
            conn.finish(response, deliver);
        });
    }

    /// Takes a running command off the books before `deliver` queues its response, as the initiator may
    /// reuse the ITT once it sees that. `None`: task management aborted the command, and the response is
    /// dropped. Then releases the task management responses that waited for this command last.
    fn finish(&self, response: Response, deliver: impl FnOnce(Option<Response>)) {
        let (aborted, fences) = {
            let mut tasks = self.running.lock();
            let finished = tasks.finished(response.task.itt);
            self.seq.running.fetch_sub(1, Ordering::AcqRel);
            finished
        };
        if aborted {
            self.pool.put(response.data);
            lock(&self.flow).done(1, Instant::now());
            deliver(None);
        } else {
            deliver(Some(response));
        }
        for fence in fences {
            fence.release();
        }
    }
}

/// The media commands that only read. They have workers of their own, so that a read never waits behind
/// writes that wait for the device: a full write log holds those for seconds.
fn reads_medium(opcode: u8) -> bool {
    matches!(
        opcode,
        0x08 | 0x28 | 0xa8 | 0x88 // READ
            | 0x2f | 0xaf | 0x8f // VERIFY
    )
}

/// The commands that may block on the device.
fn runs_on_pool(opcode: u8) -> bool {
    reads_medium(opcode)
        || matches!(
            opcode,
            0x0a | 0x2a | 0xaa | 0x8a // WRITE
                | 0x2e | 0xae | 0x8e // WRITE AND VERIFY
                | 0x35 | 0x91 // SYNCHRONIZE CACHE
                | 0x42 // UNMAP
        )
}

fn protocol_error(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// The socket as the reader sees it, with its read calls counted.
struct Counted<'a>(&'a TcpStream, &'a Target);

impl Read for Counted<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.1.counters.wire.socket_reads.fetch_add(1, Ordering::Relaxed);
        self.0.read(buf)
    }
}

fn size_send_buffer(stream: &TcpStream, wanted: Option<usize>, peer: SocketAddr) {
    if let Some(n) = wanted {
        if let Err(e) = wire::set_send_buffer(stream, n) {
            warn!("{peer}: cannot set the send buffer to {n} bytes: {e}");
        }
    }
    let buffer = match wire::send_buffer(stream) {
        Ok(n) => format!("{n} bytes"),
        Err(e) => format!("unknown ({e})"),
    };
    let level = if wanted.is_some() { crate::logging::INFO } else { crate::logging::DEBUG };
    crate::log_at!(level, "{peer}: TCP send buffer {buffer}");
}

fn direct_reads(target: &Target, session_type: SessionType, peer: SocketAddr) -> Option<Arc<Fast>> {
    if !target.config.direct_reads || session_type != SessionType::Normal || target.readers.is_none() {
        return None;
    }
    match Fast::open(target.lun.device())? {
        Ok(fast) => {
            debug!("{peer}: reads of cached data go straight to the cache file");
            Some(Arc::new(fast))
        }
        Err(e) => {
            warn!("{peer}: cannot open the cache file for direct reads; reads go through the worker pool: {e}");
            None
        }
    }
}

/// Serves one connection until it logs out or disconnects.
pub fn run(stream: TcpStream, target: Arc<Target>) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let local = stream.local_addr()?;
    let peer = stream.peer_addr()?;
    size_send_buffer(&stream, target.config.send_buffer, peer);
    let mut rd = pdu::PduReader::new(Counted(&stream, &target), 256 * 1024);
    let Some(login) = login(&mut rd, &mut &stream, &target)? else {
        let _ = stream.shutdown(Shutdown::Both);
        return Ok(());
    };
    let LoginResult { session_type, params: p, initiator, stat_sn, cmd_sn, tsih, cid, joined, member } = login;
    if joined {
        info!(
            "{}: connection {} joins session TSIH {} of {}, data segments {}/{}",
            peer, cid, tsih, initiator, p.target_mrdsl, p.initiator_mrdsl
        );
    } else {
        info!(
            "{}: {:?} session from {} (TSIH {}), burst {}/{}, data segments {}/{}, InitialR2T {}, ImmediateData {}",
            peer,
            session_type,
            initiator,
            tsih,
            p.first_burst_length,
            p.max_burst_length,
            p.target_mrdsl,
            p.initiator_mrdsl,
            p.initial_r2t,
            p.immediate_data
        );
    }
    let running = Arc::new(Running::default());
    let seq = match &member {
        None => Arc::new(Seq::new(cmd_sn, target.config.cmd_window, false)),
        Some(m) => {
            if !joined {
                info!("{}: session TSIH {} may have {} connections", peer, tsih, p.max_connections);
            }
            if !m.attach(stream.try_clone()?, running.clone()) {
                info!("{peer}: session TSIH {tsih} ended during the login");
                let _ = stream.shutdown(Shutdown::Both);
                return Ok(());
            }
            m.session().seq.clone()
        }
    };
    let fast = direct_reads(&target, session_type, peer);
    let conn = Arc::new(Conn {
        target: target.clone(),
        pool: BufPool::new(64, 32 * 1024 * 1024),
        running,
        seq,
        flow: Mutex::default(),
        fast: fast.clone(),
    });
    let (tx, rx) = mpsc::channel();
    let tx = Tx { tx, poke: PokeOnDrop(fast) };
    let writer = Writer {
        w: SendQueue::new(stream.try_clone()?, target.config.send_chunk),
        rx,
        conn: conn.clone(),
        stat_sn,
        mrdsl: p.initiator_mrdsl as usize,
        max_burst: p.max_burst_length as usize,
        ready: Vec::new(),
        direct: VecDeque::new(),
        done: Vec::new(),
    };
    let writer = std::thread::Builder::new().name("iscsi-writer".into()).spawn(move || writer.run())?;
    let mut reader = Reader {
        conn: conn.clone(),
        params: p,
        session_type,
        tx,
        pending: HashMap::new(),
        next_ttt: 1,
        local,
        text: Vec::new(),
        arrived: Instant::now(),
        member: member.as_ref(),
        cid,
        pieces: Vec::new(),
    };
    let res = reader.run(&mut rd);
    if let Err(e) = &res {
        debug!("{peer}: reader stopped: {e}");
        let _ = stream.shutdown(Shutdown::Both);
    }
    // At ErrorRecoveryLevel 0 a connection that ends without a logout while it has tasks takes its session
    // with it: the initiator then logs in again rather than wait for what was lost. This tells whether it
    // closed between requests, with nothing waiting or running; the last responses may still be on their
    // way, which is checked once the writer has finished.
    let quiet = member.is_some() && res.is_ok() && {
        reader.drop_doomed();
        reader.pending.is_empty() && conn.running.lock().running.is_empty()
    };
    if let (Some(m), false) = (&member, quiet) {
        m.end_unless_logged_out();
    }
    drop(reader); // with its sender, so that the writer finishes
    match writer.join() {
        Ok(Ok(())) => {}
        Ok(Err(e)) => debug!("{peer}: writer stopped: {e}"),
        Err(_) => warn!("{peer}: writer thread panicked"),
    }
    if let Some(fast) = &conn.fast {
        // After a send error or a logout there may be direct reads in flight, which their buffers must outlive.
        fast.drain(&conn);
    }
    let _ = stream.shutdown(Shutdown::Both);
    info!("{peer}: connection closed");
    if let Some(m) = member {
        if quiet && lock(&conn.flow).busy == 0 {
            // Every response went out: the session goes on without this connection.
            m.logged_out().store(true, Ordering::Release);
        } else if quiet {
            m.end_unless_logged_out();
        }
        // It keeps its place until its commands have finished, so that none changes the disk after a new
        // session of the same initiator has started.
        if !conn.running.wait_finished(DRAIN_WAIT) {
            warn!("{}: commands still running after {} s; leaving the session anyway", peer, DRAIN_WAIT.as_secs());
        }
    }
    if session_type == SessionType::Normal {
        info!("{}: commands since the target started: {}", peer, target.lun.stats.summary());
    }
    res
}

/// Why a login ends early.
enum Stop {
    Io(io::Error),
    /// The status detail of an initiator error (status class 2).
    Refused(u8),
}

impl From<io::Error> for Stop {
    fn from(e: io::Error) -> Stop {
        Stop::Io(e)
    }
}

const AUTHENTICATION_FAILURE: Stop = Stop::Refused(0x01);
const TARGET_NOT_FOUND: Stop = Stop::Refused(0x03);
const UNSUPPORTED_VERSION: Stop = Stop::Refused(0x05);
const MISSING_PARAMETER: Stop = Stop::Refused(0x07);
const SESSION_TYPE_NOT_SUPPORTED: Stop = Stop::Refused(0x09);
const NO_SUCH_SESSION: Stop = Stop::Refused(0x0a);
const INVALID_DURING_LOGIN: Stop = Stop::Refused(0x0b);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Auth {
    Pending,
    /// We chose CHAP, and the initiator has to offer its algorithms.
    Chosen,
    Challenged {
        id: u8,
        challenge: [u8; 16],
    },
    /// Also when none is needed.
    Done,
}

#[derive(Default)]
struct LoginReply {
    flags: u8,
    tsih: u16,
    data: Vec<u8>,
    done: bool,
    member: Option<Membership>,
}

struct Login<'a> {
    target: &'a Arc<Target>,
    params: Params,
    /// Until the first response.
    first: bool,
    stat_sn: u32,
    cmd_sn: u32,
    initiator: Option<String>,
    session_type: SessionType,
    target_name: Option<String>,
    text: Vec<u8>,
    auth: Auth,
    isid: [u8; 6],
    cid: u16,
    /// The session that the connection is being added to.
    joining: Option<Arc<Session>>,
    sent_portal_group: bool,
    sent_mrdsl: bool,
}

/// Runs the login phase. `None`: the login was refused, and the initiator has been told.
pub fn login<R: Read, W: Write>(rd: &mut R, wr: &mut W, target: &Arc<Target>) -> io::Result<Option<LoginResult>> {
    let mut l = Login {
        target,
        params: Params::rfc_defaults(target.config.prefs.max_recv_data_segment_length),
        first: true,
        stat_sn: 1,
        cmd_sn: 0,
        initiator: None,
        session_type: SessionType::Normal,
        target_name: None,
        text: Vec::new(),
        auth: Auth::Pending,
        isid: [0; 6],
        cid: 0,
        joining: None,
        sent_portal_group: false,
        sent_mrdsl: false,
    };
    loop {
        let req = pdu::read_bhs(rd)?;
        if req.opcode() != op::LOGIN_REQ {
            return Err(protocol_error(format!("expected a login request, got {req:?}")));
        }
        pdu::skip(rd, req.ahs_len())?;
        if req.data_len() > LOGIN_MAX_DATA {
            return Err(protocol_error("login data segment too long"));
        }
        let mut data = vec![0; req.data_len()];
        pdu::read_data(rd, &mut data)?;
        let reply = match l.answer(&req, &data) {
            Ok(reply) => reply,
            Err(Stop::Io(e)) => return Err(e),
            Err(Stop::Refused(detail)) => {
                warn!("login refused: status {:#04x}{:02x}", 2, detail);
                l.joining = None;
                l.send(wr, &req, &LoginReply::default(), (2, detail))?;
                return Ok(None);
            }
        };
        // If this fails, dropping the reply's membership takes the connection out of its session.
        l.send(wr, &req, &reply, (0, 0))?;
        l.stat_sn = l.stat_sn.wrapping_add(1);
        l.first = false;
        if reply.done {
            return Ok(Some(LoginResult {
                session_type: l.session_type,
                params: l.params,
                initiator: l.initiator.unwrap_or_default(),
                stat_sn: l.stat_sn,
                cmd_sn: l.cmd_sn,
                tsih: reply.tsih,
                cid: l.cid,
                joined: l.joining.is_some(),
                member: reply.member,
            }));
        }
    }
}

impl Login<'_> {
    fn send<W: Write>(&self, wr: &mut W, req: &Bhs, reply: &LoginReply, status: (u8, u8)) -> io::Result<()> {
        // A connection being added gets the session's numbers.
        let (exp_cmd_sn, max_cmd_sn) = match &self.joining {
            Some(s) => (s.seq.exp(), s.seq.max()),
            None => (self.cmd_sn, self.cmd_sn.wrapping_add(self.target.config.cmd_window.saturating_sub(1))),
        };
        let mut h = Bhs::new(op::LOGIN_RSP);
        h.set_flags(reply.flags);
        h.set_data_len(reply.data.len());
        h.0[8..14].copy_from_slice(&req.0[8..14]); // ISID
        h.set_u16(14, reply.tsih);
        h.set_itt(req.itt());
        h.set_u32(24, self.stat_sn);
        h.set_u32(28, exp_cmd_sn);
        h.set_u32(32, max_cmd_sn);
        h.set_u8(36, status.0);
        h.set_u8(37, status.1);
        pdu::write_pdu(wr, &h, &reply.data)?;
        wr.flush()
    }

    fn who(&self) -> &str {
        self.initiator.as_deref().unwrap_or("an initiator that sent no name")
    }

    fn answer(&mut self, req: &Bhs, data: &[u8]) -> Result<LoginReply, Stop> {
        let (transit, more) = (req.flags() & 0x80 != 0, req.flags() & 0x40 != 0);
        let (stage, next) = (req.flags() >> 2 & 3, req.flags() & 3);
        if self.first {
            self.start(req)?;
        }
        let tsih = self.joining.as_ref().map_or(0, |s| s.tsih);
        let mut reply = LoginReply { flags: stage << 2, tsih, ..Default::default() };
        self.text.extend_from_slice(data);
        if more {
            return Ok(reply);
        }

        let config = &self.target.config;
        let mut auth_method = None;
        let mut chap_keys = HashMap::new();
        for (k, v) in text::parse(&std::mem::take(&mut self.text)) {
            if k.starts_with("CHAP_") {
                trace!("login key {k}");
                chap_keys.insert(k, v);
                continue;
            }
            trace!("login key {k}={v}");
            if k == "MaxConnections" && config.prefs.max_connections > 1 {
                info!("login offers MaxConnections={} (this target allows {})", v, config.prefs.max_connections);
            }
            match k.as_str() {
                "InitiatorName" => self.initiator = Some(v),
                "SessionType" => {
                    self.session_type = match v.as_str() {
                        "Normal" => SessionType::Normal,
                        "Discovery" => SessionType::Discovery,
                        _ => return Err(SESSION_TYPE_NOT_SUPPORTED),
                    }
                }
                "TargetName" => self.target_name = Some(v),
                "AuthMethod" => auth_method = Some(v),
                "InitiatorAlias" | "TargetAlias" | "TargetAddress" | "TargetPortalGroupTag" => {}
                _ => {
                    if let Some(value) = params::negotiate(&mut self.params, &config.prefs, &k, &v) {
                        reply.data.extend(text::encode(&[(k, value)]));
                    }
                }
            }
        }
        if self.first && self.initiator.is_none() {
            return Err(MISSING_PARAMETER);
        }
        let normal = self.session_type == SessionType::Normal;
        if let (true, Some(s)) = (self.first, &self.joining) {
            if self.initiator.as_ref() != Some(&s.initiator) || !normal {
                info!("refusing the added connection: another initiator name or session type");
                return Err(NO_SUCH_SESSION);
            }
        }
        let chap_required = config.chap.is_some() && normal;
        if stage == 0 {
            self.authenticate(auth_method, &chap_keys, &mut reply.data)?;
            if transit && self.auth == Auth::Pending && !chap_required {
                self.auth = Auth::Done; // AuthMethod defaults to None
            }
        } else if self.auth != Auth::Done {
            if chap_required {
                warn!("login from {} skipped authentication", self.who());
                return Err(AUTHENTICATION_FAILURE);
            }
            self.auth = Auth::Done;
        }
        if normal {
            match &self.target_name {
                None if self.first => return Err(MISSING_PARAMETER),
                Some(name) if name != &config.iqn => {
                    warn!("login for unknown target {name}");
                    return Err(TARGET_NOT_FOUND);
                }
                _ => {}
            }
            if !std::mem::replace(&mut self.sent_portal_group, true) {
                reply.data.extend(text::encode(&[("TargetPortalGroupTag", "1")]));
                if let Some(alias) = &config.alias {
                    reply.data.extend(text::encode(&[("TargetAlias", alias)]));
                }
            }
        }
        if stage == 1 && !std::mem::replace(&mut self.sent_mrdsl, true) {
            let mrdsl = config.prefs.max_recv_data_segment_length.to_string();
            reply.data.extend(text::encode(&[("MaxRecvDataSegmentLength", mrdsl)]));
        }

        if transit {
            match (stage, next) {
                // Stay in the security stage until the authentication is done.
                (0, 1 | 3) if self.auth != Auth::Done => {}
                (0, 1 | 3) | (1, 3) => {
                    reply.flags |= 0x80 | next;
                    reply.done = next == 3;
                }
                _ => return Err(INVALID_DURING_LOGIN),
            }
        }
        if reply.done {
            self.enter_session(&mut reply)?;
        }
        Ok(reply)
    }

    fn start(&mut self, req: &Bhs) -> Result<(), Stop> {
        self.cmd_sn = req.u32_at(24);
        if req.u8_at(3) > 0 {
            return Err(UNSUPPORTED_VERSION); // the lowest the initiator speaks
        }
        self.isid.copy_from_slice(&req.0[8..14]);
        self.cid = req.u16_at(20);
        let tsih = req.u16_at(14);
        if tsih == 0 {
            return Ok(());
        }
        self.joining = self.target.session(tsih);
        let verdict = match &self.joining {
            None => Err((0x0a, "no such session open to more connections")),
            Some(s) => s.may_join(&self.isid, self.cid),
        };
        let (cid, isid, why) = (self.cid, self.isid, verdict.map_or_else(|(_, why)| why, |()| "joining"));
        info!("login adds connection {cid} to session TSIH {tsih} (ISID {isid:02x?}): {why}");
        verdict.map_err(|(detail, _)| Stop::Refused(detail))
    }

    /// The security stage (RFC 7143, 12.1.3). With CHAP configured, normal sessions must pass it.
    fn authenticate(
        &mut self,
        method: Option<String>,
        keys: &HashMap<String, String>,
        resp: &mut Vec<u8>,
    ) -> Result<(), Stop> {
        let creds = self.target.config.chap.as_ref();
        if let Some(m) = method {
            let offers = |method| m.split(',').any(|x| x.trim() == method);
            let chosen = if creds.is_some() && self.auth == Auth::Pending && offers("CHAP") {
                self.auth = Auth::Chosen;
                "CHAP"
            } else if (creds.is_none() || self.session_type != SessionType::Normal) && offers("None") {
                self.auth = Auth::Done;
                "None"
            } else {
                warn!("login from {} offers no usable authentication method ({})", self.who(), m);
                return Err(AUTHENTICATION_FAILURE);
            };
            resp.extend(text::encode(&[("AuthMethod", chosen)]));
        }
        if let Some(algorithms) = keys.get("CHAP_A") {
            // 5 is MD5.
            if self.auth != Auth::Chosen || !algorithms.split(',').any(|x| x.trim() == "5") {
                return Err(AUTHENTICATION_FAILURE);
            }
            let (mut id, mut challenge) = ([0], [0; 16]);
            crate::random::fill(&mut id)?;
            crate::random::fill(&mut challenge)?;
            let [id] = id;
            let (i, c) = (id.to_string(), chap::encode_hex(&challenge));
            resp.extend(text::encode(&[("CHAP_A", "5"), ("CHAP_I", &i), ("CHAP_C", &c)]));
            self.auth = Auth::Challenged { id, challenge };
        }
        let (name, answer) = (keys.get("CHAP_N"), keys.get("CHAP_R"));
        if name.is_none() && answer.is_none() {
            return Ok(());
        }
        let (Auth::Challenged { id, challenge }, Some(creds)) = (self.auth, creds) else {
            return Err(AUTHENTICATION_FAILURE);
        };
        if keys.contains_key("CHAP_I") || keys.contains_key("CHAP_C") {
            warn!("login from {} asks for mutual CHAP, which is not supported", self.who());
            return Err(AUTHENTICATION_FAILURE);
        }
        let name = name.map_or("", String::as_str);
        let expected = chap::response(id, &creds.secret, &challenge);
        let answered = answer.and_then(|r| chap::decode_binary(r)).is_some_and(|r| chap::same(&r, &expected));
        if !answered || !chap::same(name.as_bytes(), creds.user.as_bytes()) {
            warn!("CHAP authentication failed for user {:?} from {}", name, self.who());
            return Err(AUTHENTICATION_FAILURE);
        }
        debug!("CHAP authentication succeeded for {name:?}");
        self.auth = Auth::Done;
        Ok(())
    }

    /// Ends the login. This comes before the last response, after which the initiator may add connections.
    fn enter_session(&mut self, reply: &mut LoginReply) -> Result<(), Stop> {
        if let Some(s) = &self.joining {
            reply.member = Some(s.join(self.target, self.cid).map_err(Stop::Refused)?);
            // The session's values, but for what each connection declares.
            self.params = Params { initiator_mrdsl: self.params.initiator_mrdsl, ..s.params.clone() };
            return Ok(());
        }
        reply.tsih = self.target.alloc_tsih();
        self.params.finalize();
        if self.session_type == SessionType::Normal {
            let name = self.initiator.clone().unwrap_or_default();
            self.target.reinstate(&name, &self.isid);
            if self.params.max_connections > 1 {
                let seq = Seq::new(self.cmd_sn, self.target.config.cmd_window, true);
                let params = self.params.clone();
                reply.member = Some(self.target.open_session(reply.tsih, name, self.isid, params, seq, self.cid));
            }
        }
        Ok(())
    }
}

/// Data-Out PDUs with one tag: DataSN counts from 0 and the offsets are contiguous. At ErrorRecoveryLevel 0
/// a PDU out of sequence, which implies a lost one, fails the task (RFC 7143, 7.8).
struct DataSequence {
    /// RESERVED_TAG for the unsolicited data.
    ttt: u32,
    next_offset: usize,
    end: usize,
    next_data_sn: u32,
}

/// A command waiting for its Data-Out.
struct Pending {
    task: Task,
    buf: AlignedBuf,
    received: usize,
    /// Those still open: the unsolicited one, or, once that has ended, one per R2T.
    sequences: Vec<DataSequence>,
    /// Up to where the data has been sent unsolicited or asked for.
    requested: usize,
    r2tsn: u32,
    /// What a task out of sequence reports once all its sequences have ended (RFC 7143, 7.7, option b).
    failed: Option<Sense>,
}

/// The reading side of the full feature phase.
struct Reader<'a> {
    conn: Arc<Conn>,
    params: Params,
    session_type: SessionType,
    tx: Tx,
    pending: HashMap<u32, Pending>,
    next_ttt: u32,
    local: SocketAddr,
    text: Vec<u8>,
    /// When the header of the PDU being handled had been read.
    arrived: Instant,
    /// Set in a session that may have several connections.
    member: Option<&'a Membership>,
    cid: u16,
    /// Scratch space for direct reads.
    pieces: Vec<Piece>,
}

impl Reader<'_> {
    /// Ok after a logout, or a close between requests.
    fn run<R: Read>(&mut self, rd: &mut R) -> io::Result<()> {
        while let Some(bhs) = pdu::next_bhs(rd)? {
            self.arrived = Instant::now();
            if self.conn.running.doomed.load(Ordering::Acquire) {
                self.drop_doomed();
            }
            pdu::skip(rd, bhs.ahs_len())?;
            let len = bhs.data_len();
            if len > self.params.target_mrdsl as usize {
                return Err(protocol_error(format!("data segment of {len} bytes exceeds our limit")));
            }
            trace!("rx {bhs:?}");
            match bhs.opcode() {
                op::SCSI_CMD => {
                    self.note_command();
                    self.scsi_cmd(&bhs, rd)?;
                }
                op::DATA_OUT => self.data_out(&bhs, rd)?,
                _ => {
                    let mut data = vec![0; len];
                    pdu::read_data(rd, &mut data)?;
                    if self.request(&bhs, data)? {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    /// Handles what is neither a SCSI command nor its data. Returns whether the connection closes.
    fn request(&mut self, bhs: &Bhs, data: Vec<u8>) -> io::Result<bool> {
        let opcode = bhs.opcode();
        if opcode == op::NOP_OUT && bhs.itt() == RESERVED_TAG {
            return Ok(false); // the answer to a NOP-In, or a ping that wants no reply
        }
        let numbered = matches!(opcode, op::NOP_OUT | op::TEXT_REQ | op::TMF_REQ | op::LOGOUT_REQ);
        if numbered && self.cmd_sn(bhs) == Sn::Ignore {
            return Ok(false);
        }
        match opcode {
            op::NOP_OUT => self.nop_out(bhs, data),
            op::TEXT_REQ => self.text_req(bhs, &data),
            op::TMF_REQ => self.tmf(bhs),
            op::LOGOUT_REQ => return Ok(self.logout(bhs)),
            op::SNACK_REQ => self.reject(reject::COMMAND_NOT_SUPPORTED, bhs),
            other => {
                self.reject(reject::PROTOCOL_ERROR, bhs);
                return Err(protocol_error(format!("unexpected opcode {other:#04x}")));
            }
        }
        Ok(false)
    }

    /// Counts the pause since the last response, if the connection had nothing to work on.
    fn note_command(&self) {
        let wire = &self.conn.target.counters.wire;
        wire.scsi_pdus.fetch_add(1, Ordering::Relaxed);
        let mut flow = lock(&self.conn.flow);
        if flow.busy == 0 {
            if let Some(since) = flow.idle_since.take() {
                wire.idle.record(self.arrived.saturating_duration_since(since));
            }
        }
    }

    fn reject(&self, reason: u8, bhs: &Bhs) {
        debug!("rejecting {bhs:?} with reason {reason:#04x}");
        let mut h = final_pdu(op::REJECT, RESERVED_TAG);
        h.set_u8(2, reason);
        self.tx.pdu(h, bhs.0.to_vec());
    }

    /// Checks the CmdSN of a request and advances ExpCmdSN for a non-immediate one. The request must be
    /// silently ignored when its CmdSN lies outside [ExpCmdSN, MaxCmdSN] (RFC 7143, 4.2.2.1) or, in a session
    /// of several connections, has arrived already. Immediate requests are always taken.
    fn cmd_sn(&self, bhs: &Bhs) -> Sn {
        if bhs.is_immediate() {
            return Sn::Take;
        }
        let (seq, cmd_sn) = (&self.conn.seq, bhs.u32_at(24));
        let sn = seq.accept(cmd_sn);
        if sn == Sn::Ignore {
            let (exp, window) = (seq.exp(), seq.window());
            debug!("ignoring {bhs:?}: CmdSN {cmd_sn} outside window {exp}..+{window} or received already");
        }
        sn
    }

    /// Drops the waiting writes that task management on another connection aborted.
    fn drop_doomed(&mut self) {
        let doomed = {
            let mut tasks = self.conn.running.lock();
            self.conn.running.doomed.store(false, Ordering::Release);
            std::mem::take(&mut tasks.doomed)
        };
        for itt in doomed {
            if let Some(p) = self.pending.remove(&itt) {
                self.drop_aborted(itt, p.buf);
            }
        }
    }

    fn drop_aborted(&self, itt: u32, buf: AlignedBuf) {
        debug!("dropping ITT {itt:#x}: aborted by task management on another connection");
        self.conn.pool.put(buf);
    }

    fn alloc_ttt(&mut self) -> u32 {
        let ttt = self.next_ttt;
        self.next_ttt = if ttt + 1 == RESERVED_TAG { 1 } else { ttt + 1 };
        ttt
    }

    fn scsi_cmd<R: Read>(&mut self, bhs: &Bhs, rd: &mut R) -> io::Result<()> {
        let imm = bhs.data_len();
        let itt = bhs.itt();
        if self.session_type == SessionType::Discovery {
            pdu::skip_data(rd, imm)?;
            self.reject(reject::PROTOCOL_ERROR, bhs);
            return Ok(());
        }
        let sn = self.cmd_sn(bhs);
        if sn == Sn::Aborted {
            debug!("dropping ITT {itt:#x}: task management aborted it before it arrived");
        }
        if sn != Sn::Take {
            return pdu::skip_data(rd, imm);
        }
        let (fin, is_read, is_write) = (bhs.flags() & 0x80 != 0, bhs.flags() & 0x40 != 0, bhs.flags() & 0x20 != 0);
        let edtl = bhs.u32_at(20);
        let cdb = bhs.0[32..].try_into().unwrap();
        let task = Task { itt, lun: bhs.lun(), cdb, is_read, edtl, ready: self.arrived };
        if !is_write {
            pdu::skip_data(rd, imm)?;
            self.complete(task, AlignedBuf::new(), None);
            return Ok(());
        }
        if is_read {
            pdu::skip_data(rd, imm)?;
            let task = Task { is_read: false, edtl: 0, ..task };
            self.complete(task, AlignedBuf::new(), Some(Sense::INVALID_FIELD_IN_CDB));
            return Ok(());
        }
        let edtl = edtl as usize;
        if imm > edtl || edtl > self.conn.target.max_edtl() {
            pdu::skip_data(rd, imm)?;
            self.reject(reject::PROTOCOL_ERROR, bhs);
            return Ok(());
        }
        if self.pending.contains_key(&itt) || self.conn.running.lock().running.contains_key(&itt) {
            pdu::skip_data(rd, imm)?;
            return Err(protocol_error(format!("ITT {itt:#x} is already in use")));
        }
        if self.member.is_some() {
            // Where task management on another connection finds it.
            self.conn.running.lock().waiting.insert(itt);
        }
        // Not zeroed: the command runs only once its data has filled the buffer.
        let mut buf = self.conn.pool.take(edtl);
        pdu::read_data(rd, &mut buf[..imm])?;
        let mut p = Pending { task, buf, received: imm, sequences: Vec::new(), requested: imm, r2tsn: 0, failed: None };
        let burst_end = (self.params.first_burst_length as usize).min(edtl);
        if !fin && !self.params.initial_r2t && imm < burst_end {
            p.sequences.push(DataSequence { ttt: RESERVED_TAG, next_offset: imm, end: burst_end, next_data_sn: 0 });
        }
        self.advance(p);
        Ok(())
    }

    /// Runs a write that has all its data, or asks for more once the unsolicited data has ended.
    fn advance(&mut self, mut p: Pending) {
        let edtl = p.task.edtl as usize;
        let unsolicited = p.sequences.iter().any(|s| s.ttt == RESERVED_TAG);
        match p.failed {
            Some(_) if !p.sequences.is_empty() => {}
            Some(sense) => {
                self.conn.pool.put(p.buf);
                return self.complete(p.task, AlignedBuf::new(), Some(sense));
            }
            None if p.received >= edtl => return self.complete(p.task, p.buf, None),
            None if unsolicited => {}
            None => {
                while p.sequences.len() < self.params.max_outstanding_r2t as usize && p.requested < edtl {
                    let len = (self.params.max_burst_length as usize).min(edtl - p.requested);
                    let ttt = self.alloc_ttt();
                    let mut h = final_pdu(op::R2T, p.task.itt);
                    h.set_lun(p.task.lun);
                    h.set_u32(20, ttt);
                    h.set_u32(36, p.r2tsn);
                    h.set_u32(40, p.requested as u32);
                    h.set_u32(44, len as u32);
                    self.tx.pdu(h, Vec::new());
                    let (next_offset, end) = (p.requested, p.requested + len);
                    p.sequences.push(DataSequence { ttt, next_offset, end, next_data_sn: 0 });
                    p.r2tsn += 1;
                    p.requested = end;
                }
            }
        }
        self.pending.insert(p.task.itt, p);
    }

    fn data_out<R: Read>(&mut self, bhs: &Bhs, rd: &mut R) -> io::Result<()> {
        let (itt, ttt, data_sn) = (bhs.itt(), bhs.u32_at(20), bhs.u32_at(36));
        let (offset, len) = (bhs.u32_at(40) as usize, bhs.data_len());
        let fin = bhs.flags() & 0x80 != 0;
        let Some(mut p) = self.pending.remove(&itt) else {
            // Usually a task that was just aborted.
            debug!("Data-Out for unknown task {itt:#x}");
            return pdu::skip_data(rd, len);
        };
        let end = offset.saturating_add(len);
        let unsolicited = ttt == RESERVED_TAG;
        let sequence = p.sequences.iter().position(|s| s.ttt == ttt);
        let fault = match sequence.map(|i| &p.sequences[i]) {
            None if !unsolicited => {
                // Without its sequence there is no telling when the task's data ends.
                pdu::skip_data(rd, len)?;
                self.conn.pool.put(p.buf);
                return Err(protocol_error(format!(
                    "Data-Out with unknown Target Transfer Tag {ttt:#x} for ITT {itt:#x}"
                )));
            }
            None => Some(Sense::UNEXPECTED_UNSOLICITED_DATA),
            Some(s) if unsolicited && end > s.end => Some(Sense::UNEXPECTED_UNSOLICITED_DATA),
            Some(s) => {
                let in_order = data_sn == s.next_data_sn && offset == s.next_offset;
                let ends_well = unsolicited || (end <= s.end && (!fin || end == s.end));
                (!in_order || !ends_well).then_some(Sense::PROTOCOL_SERVICE_CRC_ERROR)
            }
        };
        if let Some(sense) = fault {
            debug!(
                "Data-Out out of sequence (ITT {itt:#x}, TTT {ttt:#x}, DataSN {data_sn}, offset {offset}, \
                 length {len}): failing the task"
            );
            p.failed.get_or_insert(sense);
        }
        if p.failed.is_some() {
            pdu::skip_data(rd, len)?;
        } else {
            pdu::read_data(rd, &mut p.buf[offset..end])?;
            p.received += len;
        }
        // Also for a failed task, which ends with its sequences.
        if let Some(i) = sequence {
            let s = &mut p.sequences[i];
            s.next_offset = end;
            s.next_data_sn = data_sn.wrapping_add(1);
            if fin || (unsolicited && p.failed.is_none() && end == s.end) {
                p.sequences.swap_remove(i);
                if unsolicited {
                    p.requested = end.min(p.task.edtl as usize);
                }
            }
        }
        self.advance(p);
        Ok(())
    }

    /// Runs a command that has all its data, or fails it with `fail`. Those that may block on the device go
    /// to the pools.
    fn complete(&mut self, task: Task, dout: AlignedBuf, fail: Option<Sense>) {
        let (conn, itt) = (&self.conn, task.itt);
        let on_pool = fail.is_none() && runs_on_pool(task.cdb[0]) && conn.target.workers.is_some();
        if self.member.is_some() || on_pool {
            let mut tasks = conn.running.lock();
            tasks.waiting.remove(&itt);
            if tasks.doomed.remove(&itt) {
                drop(tasks);
                return self.drop_aborted(itt, dout);
            }
            if on_pool {
                tasks.running.insert(itt, false);
            }
        }
        // From here on there is one response, sent or dropped, which takes the command off again.
        lock(&conn.flow).busy += 1;
        let task = Task { ready: self.arrived, ..task };
        if !on_pool {
            let response = conn.execute(task, &dout, fail);
            conn.pool.put(dout);
            return self.tx.send(Out::Scsi(response));
        }
        conn.seq.running.fetch_add(1, Ordering::AcqRel);
        if let (true, Some(fast)) = (task.is_read, &conn.fast) {
            let max = conn.target.config.direct_max;
            if max == 0 || fast.jobs() < max {
                if fast.start(conn, task, &mut self.pieces) {
                    return;
                }
            } else if reads_medium(task.cdb[0]) {
                // This connection's threads have enough to do: the workers read in parallel.
                conn.target.counters.direct_full.fetch_add(1, Ordering::Relaxed);
            }
        }
        let tx = self.tx.clone();
        conn.spawn(task, dout, move |response| {
            if let Some(r) = response {
                tx.send(Out::Scsi(r));
            }
        });
    }

    fn nop_out(&self, bhs: &Bhs, mut data: Vec<u8>) {
        let mut h = final_pdu(op::NOP_IN, bhs.itt());
        h.set_lun(bhs.lun());
        h.set_u32(20, RESERVED_TAG);
        data.truncate(self.params.initiator_mrdsl as usize);
        self.tx.pdu(h, data);
    }

    fn text_req(&mut self, bhs: &Bhs, data: &[u8]) {
        let mut h = final_pdu(op::TEXT_RSP, bhs.itt());
        self.text.extend_from_slice(data);
        if bhs.flags() & 0x40 != 0 {
            // More text follows.
            h.set_flags(0);
            h.set_u32(20, self.alloc_ttt());
            return self.tx.pdu(h, Vec::new());
        }
        h.set_u32(20, RESERVED_TAG);
        let iqn = &self.conn.target.config.iqn;
        let mut resp = Vec::new();
        for (k, v) in text::parse(&std::mem::take(&mut self.text)) {
            if k != "SendTargets" {
                resp.extend(text::encode(&[(k.as_str(), "NotUnderstood")]));
            } else if v == "All" || &v == iqn || (v.is_empty() && self.session_type == SessionType::Normal) {
                let address = match self.local {
                    SocketAddr::V4(a) => format!("{a},1"),
                    SocketAddr::V6(a) => format!("[{}]:{},1", a.ip(), a.port()), // without the scope
                };
                resp.extend(text::encode(&[("TargetName", iqn), ("TargetAddress", &address)]));
            }
        }
        self.tx.pdu(h, resp);
    }

    fn tmf(&mut self, bhs: &Bhs) {
        let function = bhs.flags() & 0x7f;
        let lun_ok = pdu::decode_lun(bhs.lun()) == Some(0);
        // TARGET COLD RESET closes the connection after the response, and ends the session.
        let close = function == 7;
        let mut header = final_pdu(op::TMF_RSP, bhs.itt());
        // Sends the response, function complete, once the last command it waits for has finished.
        let tx = self.tx.clone();
        let fence = Fence::new(move || tx.send(Out::Pdu { header, data: Vec::new(), close }));
        let response = match function {
            1 => self.abort_task(bhs, &fence),
            // ABORT TASK SET, CLEAR TASK SET, LOGICAL UNIT RESET.
            2 | 4 | 5 if !lun_ok => Some(2),
            2 | 4 | 5 | 6 | 7 => {
                self.abort_all(bhs, &fence);
                (!fence.waits()).then_some(0)
            }
            8 => Some(4), // task reassignment needs ErrorRecoveryLevel 2
            _ => Some(5),
        };
        match response {
            None => {
                info!("task management function {function}: response once the commands it aborted have finished");
                fence.release();
            }
            Some(response) => {
                info!("task management function {function} -> response {response}");
                header.set_u8(2, response);
                self.tx.send(Out::Pdu { header, data: Vec::new(), close });
            }
        }
        if let (true, Some(m)) = (close, self.member) {
            m.session().end(Some(m.id()), "target cold reset");
        }
    }

    /// ABORT TASK (RFC 7143, 11.5.1). Commands run to completion as they arrive, so only writes still waiting
    /// for Data-Out can be stopped; an aborted task gets no SCSI Response. In a session of several
    /// connections the task may be on any of them. Returns the response, or `None` if `fence` waits for the
    /// task to finish.
    fn abort_task(&mut self, bhs: &Bhs, fence: &Arc<Fence>) -> Option<u8> {
        let rtt = bhs.u32_at(20);
        if let Some(p) = self.pending.remove(&rtt) {
            self.conn.running.lock().waiting.remove(&rtt);
            self.conn.pool.put(p.buf);
            return Some(0);
        }
        if self.conn.running.lock().abort([rtt], fence) {
            return None;
        }
        for other in self.member.map_or(Vec::new(), |m| m.session().others(m.id())) {
            let mut tasks = other.lock();
            if tasks.abort([rtt], fence) {
                return None;
            }
            if tasks.waiting.remove(&rtt) {
                // Its own connection drops it.
                tasks.doomed.insert(rtt);
                other.doomed.store(true, Ordering::Release);
                return Some(0);
            }
        }
        // There is no such task. If its CmdSN is in the window and before this request's, the command never
        // arrived: it counts as received, and is ignored should it still come on another connection.
        // Otherwise it has already finished.
        let (seq, ref_cmd_sn) = (&self.conn.seq, bhs.u32_at(32));
        let before_us = (ref_cmd_sn.wrapping_sub(bhs.u32_at(24)) as i32) < 0;
        if !seq.in_window(ref_cmd_sn) || !before_us {
            return Some(1);
        }
        if seq.gaps() || ref_cmd_sn == seq.exp() {
            seq.accept(ref_cmd_sn);
        }
        Some(0)
    }

    /// Aborts every task of the session. `fence` waits for those running, and for the commands sent before
    /// this request that have not arrived.
    fn abort_all(&mut self, bhs: &Bhs, fence: &Arc<Fence>) {
        for (_, p) in self.pending.drain() {
            self.conn.pool.put(p.buf);
        }
        {
            let mut tasks = self.conn.running.lock();
            tasks.abort_all(fence);
            tasks.doomed.clear();
        }
        let Some(m) = self.member else { return };
        for other in m.session().others(m.id()) {
            if other.lock().abort_all(fence) {
                other.doomed.store(true, Ordering::Release);
            }
        }
        // A cold reset (7) ends the session, so what is on its way never comes; RFC 7143, 4.2.3.3, lets
        // target resets not wait for it.
        if bhs.flags() & 0x7f != 7 {
            self.conn.seq.abort_below(bhs.u32_at(24), fence);
        }
    }

    /// Returns whether this connection closes.
    fn logout(&self, bhs: &Bhs) -> bool {
        let reason = bhs.flags() & 0x7f;
        debug!("logout, reason {reason}");
        let (mut response, mut close) = (0, true);
        match (reason, self.member) {
            // Recovery needs ErrorRecoveryLevel 2; the connection closes all the same.
            (2, None) => response = 2,
            (_, None) => {}
            (0, Some(m)) => {
                m.logged_out().store(true, Ordering::Release);
                m.session().end(Some(m.id()), "logout");
            }
            (1, Some(m)) if bhs.u16_at(20) == self.cid => m.logged_out().store(true, Ordering::Release),
            (1, Some(m)) => {
                // Another connection; 1 means that there is none with that CID.
                response = u8::from(!m.session().close_connection(bhs.u16_at(20)));
                close = false;
            }
            (_, Some(_)) => response = 2,
        }
        let mut header = final_pdu(op::LOGOUT_RSP, bhs.itt());
        header.set_u8(2, response);
        self.tx.send(Out::Pdu { header, data: Vec::new(), close });
        close
    }
}

/// The writing side of the full feature phase.
struct Writer {
    w: SendQueue<TcpStream>,
    rx: Receiver<Out>,
    conn: Arc<Conn>,
    stat_sn: u32,
    /// The initiator's MaxRecvDataSegmentLength.
    mrdsl: usize,
    max_burst: usize,
    /// When each command whose response is in the batch was ready to run.
    ready: Vec<Instant>,
    /// Responses of direct reads, to send.
    direct: VecDeque<Response>,
    /// Scratch space for completions.
    done: Vec<Done>,
}

impl Writer {
    fn run(mut self) -> io::Result<()> {
        let r = self.pump();
        if r.is_err() {
            let _ = self.w.get_ref().shutdown(Shutdown::Both);
        }
        r
    }

    fn pump(&mut self) -> io::Result<()> {
        let mut sent = None;
        while let Ok(out) = self.next(true) {
            let start = Instant::now();
            let mut close = self.take(out) || self.gather(start);
            if let (false, Some(gap), Some(sent)) = (close, self.conn.target.config.send_gap, sent) {
                close = self.hold(sent + gap);
            }
            self.w.send(|buf| self.conn.pool.put(buf))?;
            let now = Instant::now();
            sent = Some(now);
            let wire = &self.conn.target.counters.wire;
            wire.send.record(now - start);
            if !self.ready.is_empty() {
                let n = self.ready.len() as u32;
                for ready in self.ready.drain(..) {
                    wire.turnaround.record(now.saturating_duration_since(ready));
                }
                lock(&self.conn.flow).done(n, now);
            }
            if close {
                let _ = self.w.get_ref().shutdown(Shutdown::Write);
                break;
            }
        }
        Ok(())
    }

    /// The next thing to send, waiting for it with `block`. Disconnected: there will be none.
    fn next(&mut self, block: bool) -> Result<Out, TryRecvError> {
        loop {
            if let Some(r) = self.direct.pop_front() {
                return Ok(Out::Scsi(r));
            }
            let Some(fast) = &self.conn.fast else {
                return if block { self.rx.recv().map_err(|_| TryRecvError::Disconnected) } else { self.rx.try_recv() };
            };
            let received = || match self.rx.try_recv() {
                // Direct reads in flight are answered first, as the commands on the pools are.
                Err(TryRecvError::Disconnected) if fast.jobs() > 0 => Err(TryRecvError::Empty),
                r => r,
            };
            let r = received();
            if !matches!(r, Err(TryRecvError::Empty)) {
                return r;
            }
            fast.collect(&self.conn, &mut self.done, None, &mut self.direct);
            if !self.direct.is_empty() {
                continue;
            }
            if !block {
                return r;
            }
            // Announces the sleep, then looks once more at what a poke would be about.
            fast.sleep();
            let r = received();
            let idle = matches!(r, Err(TryRecvError::Empty));
            if idle && !fast.has_posted() {
                fast.collect(&self.conn, &mut self.done, Some(None), &mut self.direct);
            }
            fast.awake();
            if !idle {
                return r;
            }
        }
    }

    /// Adds what is ready to the batch. With `coalesce`, also waits that long for the responses of the
    /// commands still running, spinning, as the system's timers are too coarse for it. Returns whether the
    /// connection closes after the batch, as `hold` and `take` do.
    fn gather(&mut self, start: Instant) -> bool {
        let coalesce = self.conn.target.config.coalesce;
        let wait = coalesce.map(|c| (start + c, lock(&self.conn.flow).busy as usize));
        let wait = wait.filter(|&(_, busy)| busy > self.ready.len());
        loop {
            match self.next(false) {
                Ok(out) => {
                    if self.take(out) {
                        return true;
                    }
                    continue;
                }
                Err(TryRecvError::Disconnected) => return false,
                Err(TryRecvError::Empty) => {}
            }
            let Some((until, busy)) = wait else { return false };
            if self.ready.len() >= busy || Instant::now() >= until || self.w.len() >= COALESCE_MAX_BYTES {
                return false;
            }
            std::hint::spin_loop();
        }
    }

    /// Keeps the batch until `until`, spinning, while the messages that are ready join it: the send gap. A
    /// batch that holds 256 KiB, or grows to it, goes at once. Returns true when the connection should close.
    fn hold(&mut self, until: Instant) -> bool {
        let began = Instant::now();
        if began >= until || self.w.len() >= COALESCE_MAX_BYTES {
            return false;
        }
        let mut close = false;
        while !close && Instant::now() < until && self.w.len() < COALESCE_MAX_BYTES {
            match self.next(false) {
                Ok(out) => close = self.take(out),
                Err(TryRecvError::Empty) => std::hint::spin_loop(),
                Err(TryRecvError::Disconnected) => break,
            }
        }
        self.conn.target.counters.wire.gap.record(began.elapsed());
        close
    }

    /// Takes a message from the reader or a worker into the batch, timing how long a SCSI response waited for
    /// the writer. Returns true when the connection should close.
    fn take(&mut self, out: Out) -> bool {
        match out {
            Out::Scsi(r) => {
                self.conn.target.counters.wire.writer_wait.record(r.queued.elapsed());
                self.ready.push(r.task.ready);
                self.scsi(r);
                false
            }
            Out::Pdu { mut header, data, close } => {
                header.set_data_len(data.len());
                // An R2T carries the next StatSN without using it up.
                let advance = header.opcode() != op::R2T;
                self.number(&mut header, advance);
                self.w.pdu(&header, &data);
                close
            }
        }
    }

    fn number(&mut self, h: &mut Bhs, advance: bool) {
        h.set_u32(24, self.stat_sn);
        h.set_u32(28, self.conn.seq.exp());
        h.set_u32(32, self.conn.seq.max());
        self.stat_sn = self.stat_sn.wrapping_add(advance.into());
    }

    fn scsi(&mut self, r: Response) {
        let Response { task, outcome, data, residual: (residual_flag, residual), .. } = r;
        let send = task.is_read && outcome.status == status::GOOD;
        let len = if send { data.len().min(task.edtl as usize) } else { 0 };
        if len == 0 {
            self.conn.pool.put(data);
            let mut h = final_pdu(op::SCSI_RSP, task.itt);
            h.set_flags(0x80 | residual_flag);
            h.set_u8(3, outcome.status);
            h.set_u32(44, residual);
            let mut body = Vec::new();
            if let Some(sense) = outcome.sense {
                let sense = sense.fixed();
                body.extend_from_slice(&(sense.len() as u16).to_be_bytes());
                body.extend_from_slice(&sense);
            }
            h.set_data_len(body.len());
            self.number(&mut h, true);
            self.w.pdu(&h, &body);
            return;
        }
        // A large read goes out from its own buffer, a small one is copied.
        let (kept, copied) = if len >= sendq::DIRECT_MIN { (self.w.keep(data), None) } else { (0, Some(data)) };
        let (mut offset, mut data_sn, mut burst_left) = (0, 0, self.max_burst);
        while offset < len {
            let chunk = self.mrdsl.min(len - offset).min(burst_left);
            let end = offset + chunk;
            let last = end == len;
            burst_left -= chunk;
            let mut h = Bhs::new(op::DATA_IN);
            h.set_lun(task.lun);
            h.set_itt(task.itt);
            h.set_u32(20, RESERVED_TAG);
            self.number(&mut h, last);
            if last {
                h.set_flags(0x81 | residual_flag);
                h.set_u8(3, outcome.status);
                h.set_u32(44, residual);
            } else {
                h.set_flags(if burst_left == 0 { 0x80 } else { 0 });
                h.set_u32(24, 0);
            }
            h.set_u32(36, data_sn);
            h.set_u32(40, offset as u32);
            h.set_data_len(chunk);
            match &copied {
                Some(data) => self.w.pdu(&h, &data[offset..end]),
                None => self.w.pdu_kept(&h, kept, offset, end),
            }
            data_sn += 1;
            offset = end;
            if burst_left == 0 {
                burst_left = self.max_burst;
            }
        }
        if let Some(data) = copied {
            self.conn.pool.put(data);
        }
    }
}
