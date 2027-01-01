//! One iSCSI session with one connection (RFC 7143), ErrorRecoveryLevel 0.
//!
//! Login runs on the caller's thread. After it, three threads serve the
//! connection: a reader takes every PDU the target sends (Data-In, SCSI
//! Response, R2T, NOP-In, Async Message, Reject, Logout Response); a sender
//! writes every PDU in the order commands were numbered, so that the reader
//! never blocks on a write and CmdSN order always matches wire order; and a
//! watchdog pings the target when commands wait on a quiet connection.
//!
//! Commands run from any number of threads at once, within the command
//! window the target grants. The connection ends (and every waiting command
//! fails) when the target closes it, a PDU makes no sense, the target asks
//! for a logout or drops the connection, a ping goes unanswered for
//! `ping_timeout`, or a command for `command_timeout`.

use iscsi_target::pdu::{self, op, Bhs, PduReader, RESERVED_TAG};
use iscsi_target::scsi::{be16, be32};
use iscsi_target::{chap, text};
use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct LoginOptions {
    /// `host`, `host:port`, `[v6]:port` or a bare IPv6 address; the port defaults to 3260.
    pub portal: String,
    pub target: String,
    /// Our iSCSI name. Targets that admit only known initiators refuse any other.
    pub initiator: String,
    /// A login with the ISID of a live session of the same initiator makes the target end that one.
    pub isid: [u8; 6],
    pub chap: Option<(String, Vec<u8>)>,
    pub lun: u16,
    pub max_recv: u32,
    pub max_burst: u32,
    pub first_burst: u32,
    /// For the TCP connect, and for each login exchange.
    pub login_timeout: Duration,
    /// A command with no answer for this long ends the connection.
    pub command_timeout: Duration,
    /// The watchdog pings when commands have waited this long and nothing came in...
    pub ping_after: Duration,
    /// ...and ends the connection when the ping has no answer for this long.
    pub ping_timeout: Duration,
}

/// Leaves the CHAP secret out.
impl fmt::Debug for LoginOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let isid: String = self.isid.iter().map(|b| format!("{b:02x}")).collect();
        f.debug_struct("LoginOptions")
            .field("portal", &self.portal)
            .field("target", &self.target)
            .field("initiator", &self.initiator)
            .field("isid", &isid)
            .field("chap_user", &self.chap.as_ref().map(|c| &c.0))
            .field("lun", &self.lun)
            .finish_non_exhaustive()
    }
}

impl LoginOptions {
    /// Options with a random ISID and the usual limits: 256 KiB Data-In segments, 1 MiB bursts, 10 s to log
    /// in, 90 s per command, a ping after 5 quiet seconds that must be answered within 10.
    pub fn new(portal: impl Into<String>, target: impl Into<String>, initiator: impl Into<String>) -> LoginOptions {
        LoginOptions {
            portal: portal.into(),
            target: target.into(),
            initiator: initiator.into(),
            isid: random_isid(),
            chap: None,
            lun: 0,
            max_recv: 256 << 10,
            max_burst: 1 << 20,
            first_burst: 256 << 10,
            login_timeout: Duration::from_secs(10),
            command_timeout: Duration::from_secs(90),
            ping_after: Duration::from_secs(5),
            ping_timeout: Duration::from_secs(10),
        }
    }
}

pub fn random_isid() -> [u8; 6] {
    let mut seed = [0; 5];
    let _ = iscsi_target::random::fill(&mut seed);
    isid_from_seed(&seed)
}

/// The random-format ISID (RFC 7143, 10.12.5, type 10b) of the first five bytes of `seed`, such as an ID
/// the caller keeps for the life of its volume, so that every login replaces its previous session.
pub fn isid_from_seed(seed: &[u8]) -> [u8; 6] {
    let mut isid = [0x80, 0, 0, 0, 0, 0];
    for (to, from) in isid[1..].iter_mut().zip(seed) {
        *to = *from;
    }
    isid
}

#[derive(Clone, Debug, Default)]
pub struct Negotiated {
    pub tsih: u16,
    /// "CHAP" or "None".
    pub auth: String,
    /// The target's MaxRecvDataSegmentLength.
    pub target_max_recv: u32,
    pub first_burst: u32,
    pub max_burst: u32,
    pub immediate_data: bool,
    pub initial_r2t: bool,
    pub max_outstanding_r2t: u32,
    pub target_alias: Option<String>,
    /// Every key the target sent, in order. None is a secret.
    pub target_keys: Vec<(String, String)>,
    pub login_time: Duration,
    /// How many commands could be in flight after login; the target widens this later.
    pub cmd_window: u32,
}

#[derive(Debug)]
pub enum LoginError {
    Io(io::Error),
    /// The target answered with this status (RFC 7143, 11.13.5).
    Refused {
        class: u8,
        detail: u8,
    },
    Protocol(String),
}

impl LoginError {
    pub fn is_transient(&self) -> bool {
        matches!(self, LoginError::Io(_) | LoginError::Refused { class: 1 | 3, .. })
    }
}

impl fmt::Display for LoginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoginError::Io(e) => write!(f, "{e}"),
            LoginError::Refused { class, detail } => {
                let meaning = login_status(*class, *detail);
                write!(f, "the target refused the login: {meaning} (status {class:#04x}{detail:02x})")
            }
            LoginError::Protocol(m) => write!(f, "login protocol error: {m}"),
        }
    }
}

impl std::error::Error for LoginError {}

impl From<io::Error> for LoginError {
    fn from(e: io::Error) -> Self {
        LoginError::Io(e)
    }
}

fn protocol<T>(what: impl Into<String>) -> Result<T, LoginError> {
    Err(LoginError::Protocol(what.into()))
}

pub fn login_status(class: u8, detail: u8) -> &'static str {
    match (class, detail) {
        (1, 1) => "target moved temporarily",
        (1, 2) => "target moved permanently",
        (2, 0) => "initiator error",
        (2, 1) => "authentication failure",
        (2, 2) => "authorization failure (this initiator name may not use the target)",
        (2, 3) => "target not found (or this initiator name is not on its list)",
        (2, 4) => "target removed",
        (2, 5) => "unsupported version",
        (2, 6) => "too many connections",
        (2, 7) => "missing parameter",
        (2, 8) => "cannot include in session",
        (2, 9) => "session type not supported",
        (2, 10) => "session does not exist",
        (2, 11) => "invalid request during login",
        (3, 0) => "target error",
        (3, 1) => "service unavailable",
        (3, 2) => "out of resources",
        _ => "unknown status",
    }
}

#[derive(Clone, Debug, Default)]
pub struct Completion {
    /// iSCSI response: 0 if the target completed the command.
    pub response: u8,
    pub status: u8,
    pub sense: Vec<u8>,
    pub data: Vec<u8>,
    /// Bytes the target did not transfer (underflow), or, negative, could not (overflow).
    pub residual: i64,
}

pub enum Dir {
    None,
    /// The expected length in bytes.
    Read(usize),
    Write(Arc<Vec<u8>>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandError {
    /// The connection ended, and the command may or may not have run. After a login with the same ISID it
    /// is over.
    Closed(String),
    /// No answer in time; the connection was ended.
    TimedOut(Duration),
    /// With the reason of RFC 7143, 11.17.1.
    Rejected(u8),
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommandError::Closed(why) => write!(f, "{why}"),
            CommandError::TimedOut(d) => write!(f, "no answer within {} s; the connection was ended", d.as_secs()),
            CommandError::Rejected(r) => write!(f, "the target rejected the request (reason {r:#04x})"),
        }
    }
}

impl std::error::Error for CommandError {}

/// An Async Message from the target (RFC 7143, 11.9).
#[derive(Clone, Debug)]
pub struct AsyncEvent {
    pub event: u8,
    pub params: [u16; 3],
}

impl AsyncEvent {
    pub fn describe(&self) -> String {
        let what = match self.event {
            0 => "SCSI asynchronous event",
            1 => "the target asks for a logout",
            2 => "the target will drop this connection",
            3 => "the target will drop every connection of the session",
            4 => "the target asks for a renegotiation",
            _ => "vendor-specific event",
        };
        format!("{what} (event {}, parameters {:?})", self.event, self.params)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub commands: u64,
    pub r2ts: u64,
    pub data_out_pdus: u64,
    /// NOP-Ins the target sent unasked.
    pub target_pings: u64,
    pub pings: u64,
    pub async_events: Vec<AsyncEvent>,
    pub rejects: u64,
}

type Answer = Result<Completion, CommandError>;

struct Task {
    /// A SCSI command, not a ping or a logout.
    command: bool,
    /// Filled by Data-In.
    buf: Mutex<Vec<u8>>,
    write: Option<Arc<Vec<u8>>>,
    done: SyncSender<Answer>,
}

impl Task {
    fn new(command: bool, read_len: usize, write: Option<Arc<Vec<u8>>>) -> (Arc<Task>, Receiver<Answer>) {
        let (done, answer) = mpsc::sync_channel(1);
        (Arc::new(Task { command, buf: Mutex::new(vec![0; read_len]), write, done }), answer)
    }
}

struct State {
    cmd_sn: u32,
    exp_cmd_sn: u32,
    max_cmd_sn: u32,
    next_itt: u32,
    tasks: HashMap<u32, Arc<Task>>,
    commands: usize,
    /// When `commands` last rose from 0.
    busy_since: Instant,
    /// The watchdog's unanswered ping, and when it was sent.
    ping: Option<(u32, Instant)>,
    closed: Option<String>,
}

impl State {
    fn check_open(&self) -> Result<(), CommandError> {
        match &self.closed {
            Some(why) => Err(CommandError::Closed(why.clone())),
            None => Ok(()),
        }
    }

    fn insert(&mut self, t: Arc<Task>) -> u32 {
        while self.next_itt == RESERVED_TAG || self.tasks.contains_key(&self.next_itt) {
            self.next_itt = self.next_itt.wrapping_add(1);
        }
        let itt = self.next_itt;
        self.next_itt = itt.wrapping_add(1);
        if t.command {
            if self.commands == 0 {
                self.busy_since = Instant::now();
            }
            self.commands += 1;
        }
        self.tasks.insert(itt, t);
        itt
    }

    fn remove(&mut self, itt: u32) -> Option<Arc<Task>> {
        let t = self.tasks.remove(&itt)?;
        self.commands -= t.command as usize;
        Some(t)
    }
}

/// What the sender writes; it fills in the ExpStatSN.
enum Out {
    /// The header's data length says how much of the data goes with it.
    Pdu(Bhs, Option<Arc<Vec<u8>>>),
    /// The Data-Out that this R2T asks for, from the command's data.
    Solicited(Bhs, Arc<Vec<u8>>),
}

struct Inner {
    stream: TcpStream,
    /// Without the CHAP secret, and with a port in the portal.
    options: LoginOptions,
    neg: Negotiated,
    started: Instant,
    state: Mutex<State>,
    /// Signalled when the command window opens and when the connection ends.
    window: Condvar,
    exp_stat_sn: AtomicU32,
    /// `None` once the connection ended, which ends the sender.
    out: Mutex<Option<Sender<Out>>>,
    /// When the last PDU came in, in ms since `started`.
    last_rx_ms: AtomicU64,
    stats: Mutex<Stats>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// a < b in serial number arithmetic (RFC 1982).
fn sn_lt(a: u32, b: u32) -> bool {
    b.wrapping_sub(a) as i32 > 0
}

fn sn_le(a: u32, b: u32) -> bool {
    a == b || sn_lt(a, b)
}

impl Inner {
    /// Takes in a PDU's sequence numbers. `used`: whether it uses up its StatSN; `None` if the field is
    /// reserved (RFC 7143, 11.7.4 and 11.19).
    fn update_sn(&self, b: &Bhs, used: Option<bool>) {
        if let Some(used) = used {
            // Only the reader thread raises it.
            let next = b.u32_at(24).wrapping_add(used as u32);
            if sn_lt(self.exp_stat_sn.load(Relaxed), next) {
                self.exp_stat_sn.store(next, Relaxed);
            }
        }
        let (exp, max) = (b.u32_at(28), b.u32_at(32));
        // Then both are to be ignored.
        if sn_lt(max, exp.wrapping_sub(1)) {
            return;
        }
        let mut st = lock(&self.state);
        if sn_lt(st.exp_cmd_sn, exp) {
            st.exp_cmd_sn = exp;
        }
        if sn_lt(st.max_cmd_sn, max) {
            st.max_cmd_sn = max;
            self.window.notify_all();
        }
    }

    fn task(&self, itt: u32) -> Option<Arc<Task>> {
        lock(&self.state).tasks.get(&itt).cloned()
    }

    fn complete(&self, itt: u32, answer: Answer) {
        let task = lock(&self.state).remove(itt);
        if let Some(t) = task {
            let _ = t.done.try_send(answer);
        }
    }

    /// Nothing is lost silently: if the connection has ended, [`Inner::close`] fails the tasks.
    fn send(&self, o: Out) {
        if let Some(tx) = &*lock(&self.out) {
            let _ = tx.send(o);
        }
    }

    /// Ends the connection and fails every task. Only the first reason is kept.
    fn close(&self, why: impl Into<String>) {
        let mut st = lock(&self.state);
        let why = CommandError::Closed(st.closed.get_or_insert_with(|| why.into()).clone());
        self.window.notify_all();
        st.commands = 0;
        st.ping = None;
        let tasks = std::mem::take(&mut st.tasks);
        drop(st);
        for t in tasks.into_values() {
            let _ = t.done.try_send(Err(why.clone()));
        }
        lock(&self.out).take();
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    fn ms_since_start(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Queues a NOP-Out ping. `st` is locked, so that no close comes in between.
    fn send_ping(&self, st: &mut State, task: Arc<Task>) -> u32 {
        let itt = st.insert(task);
        let mut b = immediate(op::NOP_OUT, itt, st.cmd_sn);
        b.set_lun(lun_field(self.options.lun));
        b.set_u32(20, RESERVED_TAG);
        self.send(Out::Pdu(b, None));
        itt
    }
}

/// The header of a request that uses no CmdSN, with the F bit set.
fn immediate(opcode: u8, itt: u32, cmd_sn: u32) -> Bhs {
    let mut b = Bhs::new(opcode);
    b.0[0] |= 0x40;
    b.set_flags(0x80);
    b.set_itt(itt);
    b.set_u32(24, cmd_sn);
    b
}

/// A logged-in session. Dropping it ends the connection; see [`Session::logout_on_drop`].
pub struct Session {
    inner: Arc<Inner>,
    threads: Vec<JoinHandle<()>>,
    /// 0: no logout at drop.
    logout_ms: AtomicU64,
}

/// The LUN field, in peripheral or, from 256 on, flat addressing (14 bits).
pub(crate) fn lun_field(lun: u16) -> u64 {
    let field = if lun < 256 { lun } else { 0x4000 | lun & 0x3fff };
    (field as u64) << 48
}

/// Adds port 3260 where none is given, and brackets to a bare IPv6 address.
pub fn with_port(p: &str) -> String {
    let bracketed = p.starts_with('[');
    match p.matches(':').count() {
        _ if bracketed && p.contains("]:") => p.to_string(),
        1 if !bracketed => p.to_string(),
        2.. if !bracketed => format!("[{p}]:3260"),
        _ => format!("{p}:3260"),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveredTarget {
    pub name: String,
    /// `address:port`, with IPv6 in brackets. They may be unreachable from here; the portal that was asked
    /// works.
    pub addresses: Vec<String>,
}

/// Asks the portal in `o` for its targets, in a discovery session (RFC 7143, 4.3). `o.target` is not used.
pub fn discover(o: &LoginOptions) -> Result<Vec<DiscoveredTarget>, LoginError> {
    let mut l = Login::connect(o)?;
    l.security(o, None)?;
    l.operational(&[("MaxRecvDataSegmentLength", &o.max_recv.to_string())], |_, _, _| Ok(true))?;
    l.cmd_sn = l.exp_cmd_sn;
    let keys = l.text(&[("SendTargets", "All")])?;
    l.logout();
    Ok(parse_send_targets(&keys))
}

/// Each `TargetName` comes with the `TargetAddress` keys that follow it.
fn parse_send_targets(keys: &[(String, String)]) -> Vec<DiscoveredTarget> {
    let mut out: Vec<DiscoveredTarget> = Vec::new();
    for (k, v) in keys {
        match (k.as_str(), out.last_mut()) {
            ("TargetName", _) => out.push(DiscoveredTarget { name: v.clone(), addresses: Vec::new() }),
            ("TargetAddress", Some(t)) => {
                // `address[:port][,portal group tag]`
                let address = match v.rsplit_once(',') {
                    Some((address, tag)) if !tag.contains(']') => address,
                    _ => v,
                };
                if !address.is_empty() {
                    t.addresses.push(with_port(address));
                }
            }
            _ => {}
        }
    }
    out
}

impl Session {
    pub fn login(o: &LoginOptions) -> Result<Session, LoginError> {
        let started = Instant::now();
        let mut l = Login::connect(o)?;
        l.security(o, Some(&o.target))?;
        // The defaults of RFC 7143, for keys the target leaves out.
        l.neg.target_max_recv = 8192;
        l.neg.first_burst = o.first_burst.min(65536);
        l.neg.max_burst = o.max_burst.min(262_144);
        l.neg.immediate_data = true;
        l.neg.initial_r2t = true;
        l.neg.max_outstanding_r2t = 1;
        let ours = [
            ("MaxConnections", "1"),
            ("InitialR2T", "Yes"),
            ("ImmediateData", "Yes"),
            ("MaxRecvDataSegmentLength", &o.max_recv.to_string()),
            ("MaxBurstLength", &o.max_burst.to_string()),
            ("FirstBurstLength", &o.first_burst.to_string()),
            ("DefaultTime2Wait", "0"),
            ("DefaultTime2Retain", "0"),
            ("MaxOutstandingR2T", "1"),
            ("DataPDUInOrder", "Yes"),
            ("DataSequenceInOrder", "Yes"),
            ("ErrorRecoveryLevel", "0"),
        ];
        l.operational(&ours, |neg, k, v| {
            let num = v.trim().parse::<u32>().ok();
            match k {
                "MaxRecvDataSegmentLength" => neg.target_max_recv = num.unwrap_or(8192).clamp(512, 0xff_ffff),
                "FirstBurstLength" => neg.first_burst = num.map_or(neg.first_burst, |n| n.min(o.first_burst)),
                "MaxBurstLength" => neg.max_burst = num.map_or(neg.max_burst, |n| n.min(o.max_burst)),
                "MaxOutstandingR2T" => neg.max_outstanding_r2t = num.unwrap_or(1).max(1),
                "ImmediateData" => neg.immediate_data = v == "Yes",
                "InitialR2T" => neg.initial_r2t = v != "No",
                "ErrorRecoveryLevel" if v != "0" => {
                    return protocol(format!("the target insists on ErrorRecoveryLevel {v}"))
                }
                "TargetAlias" => neg.target_alias = Some(v.to_string()),
                "TargetAddress" | "TargetPortalGroupTag" | "TargetName" => {}
                _ => return Ok(true),
            }
            Ok(false)
        })?;
        let Login { s, exp_stat_sn, exp_cmd_sn, max_cmd_sn, mut neg, .. } = l;
        if neg.tsih == 0 {
            return protocol("the final login response has no TSIH");
        }
        neg.login_time = started.elapsed();
        neg.cmd_window = max_cmd_sn.wrapping_sub(exp_cmd_sn).wrapping_add(1);

        // The reader waits for as long as it takes; a write that cannot go out means the target is gone.
        s.set_read_timeout(None)?;
        s.set_write_timeout(Some(o.command_timeout.max(Duration::from_secs(10))))?;
        let (tx, rx) = mpsc::channel();
        let inner = Arc::new(Inner {
            stream: s.try_clone()?,
            options: LoginOptions { chap: None, portal: with_port(&o.portal), ..o.clone() },
            neg,
            started: Instant::now(),
            state: Mutex::new(State {
                cmd_sn: exp_cmd_sn,
                exp_cmd_sn,
                max_cmd_sn,
                next_itt: 1,
                tasks: HashMap::new(),
                commands: 0,
                busy_since: Instant::now(),
                ping: None,
                closed: None,
            }),
            window: Condvar::new(),
            exp_stat_sn: AtomicU32::new(exp_stat_sn),
            out: Mutex::new(Some(tx)),
            last_rx_ms: AtomicU64::new(0),
            stats: Mutex::default(),
        });
        let r = PduReader::new(s.try_clone()?, 256 * 1024);
        let mut threads = Vec::new();
        let mut spawn = |name: &str, run: Box<dyn FnOnce(&Inner) + Send>| {
            let inner = inner.clone();
            threads.push(thread::Builder::new().name(name.into()).spawn(move || run(&inner))?);
            io::Result::Ok(())
        };
        spawn("iscsi-rx", Box::new(move |inner| reader(inner, r)))?;
        spawn("iscsi-tx", Box::new(move |inner| sender(inner, s, rx)))?;
        spawn("iscsi-watchdog", Box::new(watchdog))?;
        Ok(Session { inner, threads, logout_ms: AtomicU64::new(0) })
    }

    pub fn negotiated(&self) -> &Negotiated {
        &self.inner.neg
    }

    pub fn isid(&self) -> [u8; 6] {
        self.inner.options.isid
    }

    pub fn portal(&self) -> &str {
        &self.inner.options.portal
    }

    /// Runs one SCSI command. If it has no answer within the command timeout, ends the connection.
    pub fn command(&self, cdb: &[u8], dir: Dir) -> Result<Completion, CommandError> {
        assert!(cdb.len() <= 16, "CDBs longer than 16 bytes need an AHS");
        let Inner { options, neg, window, .. } = &*self.inner;
        // F, R or W, and the simple task attribute.
        let (flags, read_len, write) = match dir {
            Dir::None => (0x81, 0, None),
            Dir::Read(n) => (0xc1, n, None),
            Dir::Write(d) => (0xa1, 0, Some(d)),
        };
        let write_len = write.as_ref().map_or(0, |d| d.len());
        let timeout = options.command_timeout;
        let deadline = Instant::now() + timeout;
        let (task, answer) = Task::new(true, read_len, write.clone());
        let full = |st: &mut State| st.closed.is_none() && !sn_le(st.cmd_sn, st.max_cmd_sn);
        let (mut st, wait) =
            window.wait_timeout_while(lock(&self.inner.state), timeout, full).unwrap_or_else(|e| e.into_inner());
        st.check_open()?;
        if wait.timed_out() {
            drop(st);
            self.inner.close(format!("the target's command window stayed closed for {} s", timeout.as_secs()));
            return Err(CommandError::TimedOut(timeout));
        }
        let mut b = Bhs::new(op::SCSI_CMD);
        b.set_flags(flags);
        b.set_lun(lun_field(options.lun));
        b.set_itt(st.insert(task.clone()));
        b.set_u32(20, (read_len + write_len) as u32);
        b.set_u32(24, st.cmd_sn);
        b.0[32..32 + cdb.len()].copy_from_slice(cdb);
        if neg.immediate_data {
            b.set_data_len(write_len.min(neg.first_burst as usize).min(neg.target_max_recv as usize));
        }
        st.cmd_sn = st.cmd_sn.wrapping_add(1);
        // Sent while the state is locked, so that wire order is CmdSN order.
        self.inner.send(Out::Pdu(b, write));
        drop(st);
        lock(&self.inner.stats).commands += 1;
        let Ok(answer) = answer.recv_timeout(deadline.saturating_duration_since(Instant::now())) else {
            self.inner.close(format!("a command had no answer for {} s", timeout.as_secs()));
            return Err(CommandError::TimedOut(timeout));
        };
        let data = std::mem::take(&mut *lock(&task.buf));
        Ok(Completion { data, ..answer? })
    }

    /// Returns the round trip time of a NOP-Out ping. One without an answer does not end the connection.
    pub fn ping(&self, timeout: Duration) -> Result<Duration, CommandError> {
        let (task, answer) = Task::new(false, 0, None);
        let started = Instant::now();
        let mut st = lock(&self.inner.state);
        st.check_open()?;
        let itt = self.inner.send_ping(&mut st, task);
        drop(st);
        let Ok(answer) = answer.recv_timeout(timeout) else {
            lock(&self.inner.state).remove(itt);
            return Err(CommandError::TimedOut(timeout));
        };
        answer.map(|_| started.elapsed())
    }

    /// Closes the session at the target, and ends the connection. Returns the logout response (0:
    /// closed successfully).
    pub fn logout(&self, timeout: Duration) -> Result<u8, CommandError> {
        let (task, answer) = Task::new(false, 0, None);
        let mut st = lock(&self.inner.state);
        st.check_open()?;
        let itt = st.insert(task);
        self.inner.send(Out::Pdu(immediate(op::LOGOUT_REQ, itt, st.cmd_sn), None));
        drop(st);
        let answer = answer.recv_timeout(timeout);
        self.inner.close("logged out");
        answer.unwrap_or(Err(CommandError::TimedOut(timeout))).map(|c| c.response)
    }

    /// Makes dropping the session log out first, for up to `timeout`, so that the target ends it at once.
    pub fn logout_on_drop(&self, timeout: Duration) {
        self.logout_ms.store(timeout.as_millis().max(1) as u64, Relaxed);
    }

    /// Ends the connection with no logout, as a crash would; waiting commands fail with `why`.
    pub fn close(&self, why: &str) {
        self.inner.close(why);
    }

    pub fn closed(&self) -> Option<String> {
        lock(&self.inner.state).closed.clone()
    }

    pub fn stats(&self) -> Stats {
        lock(&self.inner.stats).clone()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let ms = self.logout_ms.load(Relaxed);
        if ms > 0 {
            let _ = self.logout(Duration::from_millis(ms));
        }
        self.inner.close("the session was dropped");
        for t in self.threads.drain(..) {
            if t.thread().id() != thread::current().id() {
                let _ = t.join();
            }
        }
    }
}

type Keys = Vec<(String, String)>;

fn get<'a>(keys: &'a Keys, k: &str) -> Option<&'a str> {
    keys.iter().rev().find(|(key, _)| key == k).map(|(_, v)| v.as_str())
}

fn segment(r: &mut impl Read, len: usize) -> io::Result<Vec<u8>> {
    let mut d = vec![0; len];
    pdu::read_data(r, &mut d)?;
    Ok(d)
}

struct Login {
    s: TcpStream,
    isid: [u8; 6],
    cmd_sn: u32,
    exp_stat_sn: u32,
    exp_cmd_sn: u32,
    max_cmd_sn: u32,
    neg: Negotiated,
}

impl Login {
    /// To the first address of the portal that answers.
    fn connect(o: &LoginOptions) -> Result<Login, LoginError> {
        let portal = with_port(&o.portal);
        let mut result = protocol(format!("{portal} has no address"));
        for a in portal.to_socket_addrs()? {
            match TcpStream::connect_timeout(&a, o.login_timeout) {
                Ok(s) => {
                    result = Ok(s);
                    break;
                }
                Err(e) => result = Err(io::Error::new(e.kind(), format!("cannot connect to {a}: {e}")).into()),
            }
        }
        let s = result?;
        s.set_nodelay(true)?;
        s.set_read_timeout(Some(o.login_timeout))?;
        s.set_write_timeout(Some(o.login_timeout))?;
        let neg = Negotiated::default();
        Ok(Login { s, isid: o.isid, cmd_sn: 1, exp_stat_sn: 0, exp_cmd_sn: 1, max_cmd_sn: 1, neg })
    }

    /// The security stage, until the target agrees to leave it. No `target`: a discovery session.
    fn security(&mut self, o: &LoginOptions, target: Option<&str>) -> Result<(), LoginError> {
        let mut keys = vec![
            ("InitiatorName", o.initiator.as_str()),
            ("SessionType", if target.is_some() { "Normal" } else { "Discovery" }),
        ];
        keys.extend(target.map(|t| ("TargetName", t)));
        keys.push(("AuthMethod", if o.chap.is_some() { "CHAP,None" } else { "None" }));
        let (mut flags, got) = self.exchange(0, 1, o.chap.is_none(), text::encode(&keys))?;
        self.neg.auth = get(&got, "AuthMethod").unwrap_or("None").to_string();
        match self.neg.auth.as_str() {
            "CHAP" => {
                let Some((user, secret)) = &o.chap else {
                    return protocol("the target wants CHAP and no CHAP secret was given");
                };
                let (_, got) = self.exchange(0, 1, false, text::encode(&[("CHAP_A", "5")]))?;
                let algorithm = get(&got, "CHAP_A");
                if algorithm != Some("5") {
                    return protocol(format!("the target chose CHAP algorithm {algorithm:?}, not MD5"));
                }
                let Some(id) = get(&got, "CHAP_I").and_then(|v| v.trim().parse().ok()) else {
                    return protocol("no usable CHAP_I");
                };
                let Some(challenge) = get(&got, "CHAP_C").and_then(chap::decode_binary) else {
                    return protocol("no usable CHAP_C");
                };
                let answer = chap::encode_hex(&chap::response(id, secret, &challenge));
                (flags, _) = self.exchange(0, 1, true, text::encode(&[("CHAP_N", user), ("CHAP_R", &answer)]))?;
            }
            "None" => {}
            m => return protocol(format!("the target chose authentication method {m:?}")),
        }
        let mut rounds = 0;
        while flags & 0x83 != 0x81 {
            if rounds == 4 {
                return protocol("the target never left the security stage");
            }
            rounds += 1;
            (flags, _) = self.exchange(0, 1, true, Vec::new())?;
        }
        Ok(())
    }

    /// The operational stage: offers `ours` and no digests, until the target enters the full feature
    /// phase. `note` sees each key of the target, and returns whether one we did not offer takes an answer.
    fn operational(
        &mut self,
        ours: &[(&str, &str)],
        mut note: impl FnMut(&mut Negotiated, &str, &str) -> Result<bool, LoginError>,
    ) -> Result<(), LoginError> {
        let ours = [&[("HeaderDigest", "None"), ("DataDigest", "None")], ours].concat();
        let mut data = text::encode(&ours);
        for _ in 0..6 {
            let (flags, got) = self.exchange(1, 3, true, data)?;
            let mut answers = Vec::new();
            for (k, v) in &got {
                if matches!(k.as_str(), "HeaderDigest" | "DataDigest") && v != "None" {
                    return protocol(format!("the target insists on {k} {v}"));
                }
                let answerable = note(&mut self.neg, k, v)?;
                let refusal = matches!(v.as_str(), "Reject" | "Irrelevant" | "NotUnderstood");
                if !answerable || refusal || ours.iter().any(|(key, _)| key == k) {
                    continue;
                }
                // Accept None, or else the first choice.
                let choice = v.split(',').find(|c| *c == "None").or_else(|| v.split(',').next());
                answers.push((k, choice.unwrap_or_default()));
            }
            if flags & 0x83 == 0x83 {
                return Ok(());
            }
            data = text::encode(&answers);
        }
        protocol("operational negotiation did not finish")
    }

    fn request(&mut self, mut b: Bhs, data: &[u8]) -> io::Result<()> {
        b.set_data_len(data.len());
        b.set_u32(24, self.cmd_sn);
        b.set_u32(28, self.exp_stat_sn);
        pdu::write_pdu(&mut self.s, &b, data)
    }

    /// Reads what follows the header `r`, and returns the data.
    fn body(&mut self, r: &Bhs, what: &str) -> Result<Vec<u8>, LoginError> {
        pdu::skip(&mut self.s, r.ahs_len())?;
        if r.data_len() > 1 << 20 {
            return protocol(format!("a {what} response of {} bytes", r.data_len()));
        }
        Ok(segment(&mut self.s, r.data_len())?)
    }

    /// One text exchange in the full feature phase, for as many rounds as the answer takes.
    fn text(&mut self, keys: &[(&str, &str)]) -> Result<Keys, LoginError> {
        const ITT: u32 = 1;
        let mut data = text::encode(keys);
        let mut ttt = RESERVED_TAG;
        let mut collected = Vec::new();
        for _ in 0..256 {
            let mut b = Bhs::new(op::TEXT_REQ);
            b.set_flags(0x80);
            b.set_itt(ITT);
            b.set_u32(20, ttt);
            self.request(b, &data)?;
            self.cmd_sn = self.cmd_sn.wrapping_add(1);
            let r = loop {
                let r = pdu::read_bhs(&mut self.s)?;
                let d = self.body(&r, "text")?;
                match r.opcode() {
                    op::TEXT_RSP if r.itt() == ITT => {
                        collected.extend(d);
                        break r;
                    }
                    // Nothing to do about them in the moment a discovery session lasts.
                    op::NOP_IN | op::ASYNC_MSG => {}
                    op::REJECT => {
                        return protocol(format!("the target rejected the text request ({:#04x})", r.flags()))
                    }
                    other => return protocol(format!("expected a text response, got opcode {other:#04x}")),
                }
            };
            self.exp_stat_sn = r.u32_at(24).wrapping_add(1);
            if r.flags() & 0x80 != 0 {
                return Ok(text::parse(&collected));
            }
            // An empty request asks for the rest.
            ttt = r.u32_at(20);
            data.clear();
        }
        protocol("the target's text response never ended")
    }

    /// Best effort: the connection closes anyway.
    fn logout(&mut self) {
        if self.request(immediate(op::LOGOUT_REQ, 2, self.cmd_sn), &[]).is_ok() {
            if let Ok(r) = pdu::read_bhs(&mut self.s) {
                let _ = pdu::skip(&mut self.s, r.ahs_len() + r.data_len());
            }
        }
        let _ = self.s.shutdown(Shutdown::Both);
    }

    /// Sends encoded keys in stage `csg`, with `transit` asking to move on to `nsg`. Returns the flags and
    /// keys of the whole answer.
    fn exchange(&mut self, csg: u8, nsg: u8, mut transit: bool, mut data: Vec<u8>) -> Result<(u8, Keys), LoginError> {
        let mut collected = Vec::new();
        loop {
            let mut b = immediate(op::LOGIN_REQ, 0, self.cmd_sn);
            b.set_flags(if transit { 0x80 | csg << 2 | nsg } else { csg << 2 });
            b.0[8..14].copy_from_slice(&self.isid);
            b.set_u16(14, self.neg.tsih);
            self.request(b, &data)?;

            let r = pdu::read_bhs(&mut self.s)?;
            if r.opcode() != op::LOGIN_RSP {
                return protocol(format!("expected a login response, got opcode {:#04x}", r.opcode()));
            }
            let d = self.body(&r, "login")?;
            let (class, detail) = (r.u8_at(36), r.u8_at(37));
            if class != 0 {
                return Err(LoginError::Refused { class, detail });
            }
            self.exp_stat_sn = r.u32_at(24).wrapping_add(1);
            self.exp_cmd_sn = r.u32_at(28);
            self.max_cmd_sn = r.u32_at(32);
            if r.u16_at(14) != 0 {
                self.neg.tsih = r.u16_at(14);
            }
            collected.extend(d);
            // The C bit: an empty request asks for the rest.
            if r.flags() & 0x40 == 0 {
                let keys = text::parse(&collected);
                self.neg.target_keys.extend(keys.iter().cloned());
                return Ok((r.flags(), keys));
            }
            data.clear();
            transit = false;
        }
    }
}

fn reader(inner: &Inner, mut r: PduReader<TcpStream>) {
    let e = loop {
        if let Err(e) = read_one(inner, &mut r) {
            break e;
        }
        inner.last_rx_ms.store(inner.ms_since_start(), Relaxed);
    };
    inner.close(match e.kind() {
        io::ErrorKind::UnexpectedEof => "the target closed the connection".to_string(),
        _ => format!("connection lost: {e}"),
    });
}

fn bad<T>(what: impl Into<String>) -> io::Result<T> {
    Err(io::Error::new(io::ErrorKind::InvalidData, what.into()))
}

fn read_one(inner: &Inner, r: &mut PduReader<TcpStream>) -> io::Result<()> {
    let b = pdu::read_bhs(r)?;
    if b.ahs_len() > 0 {
        pdu::skip(r, b.ahs_len())?;
    }
    let len = b.data_len();
    if len > 16 << 20 {
        return bad(format!("a PDU with {len} bytes of data"));
    }
    let (opcode, itt) = (b.opcode(), b.itt());
    // Data-In may carry the status of its command. R2T and the target's own pings only tell the next StatSN.
    let has_status = opcode == op::DATA_IN && b.flags() & 0x01 != 0;
    let used = match opcode {
        op::DATA_IN => has_status.then_some(true),
        op::R2T => Some(false),
        op::NOP_IN => Some(itt != RESERVED_TAG),
        op::SCSI_RSP | op::ASYNC_MSG | op::REJECT | op::LOGOUT_RSP | op::TMF_RSP | op::TEXT_RSP => Some(true),
        other => return bad(format!("unexpected PDU opcode {other:#04x}")),
    };
    inner.update_sn(&b, used);
    let residual = match b.flags() {
        f if f & 0x02 != 0 => b.u32_at(44) as i64,
        f if f & 0x04 != 0 => -(b.u32_at(44) as i64),
        _ => 0,
    };
    if opcode == op::DATA_IN {
        let off = b.u32_at(40) as usize;
        match inner.task(itt) {
            Some(t) => match lock(&t.buf).get_mut(off..off + len) {
                Some(part) => pdu::read_data(r, part)?,
                None => return bad("Data-In past the end of the read buffer"),
            },
            None => pdu::skip_data(r, len)?,
        }
        if has_status {
            inner.complete(itt, Ok(Completion { status: b.u8_at(3), residual, ..Default::default() }));
        }
        return Ok(());
    }
    let d = segment(r, len)?;
    match opcode {
        op::SCSI_RSP => {
            let sense = if len >= 2 { d.get(2..2 + be16(&d) as usize) } else { None };
            let sense = sense.unwrap_or_default().to_vec();
            let (response, status) = (b.u8_at(2), b.u8_at(3));
            inner.complete(itt, Ok(Completion { response, status, sense, residual, data: Vec::new() }));
        }
        op::R2T => {
            lock(&inner.stats).r2ts += 1;
            if let Some(t) = inner.task(itt) {
                let Some(data) = &t.write else { return bad("an R2T for a command that writes nothing") };
                if b.u32_at(40) as usize + b.u32_at(44) as usize > data.len() {
                    return bad("an R2T past the end of the write");
                }
                inner.send(Out::Solicited(b, data.clone()));
            }
        }
        op::NOP_IN if itt == RESERVED_TAG => {
            lock(&inner.stats).target_pings += 1;
            // A Target Transfer Tag asks for an answer with the same data.
            if b.u32_at(20) != RESERVED_TAG {
                let mut answer = immediate(op::NOP_OUT, itt, lock(&inner.state).cmd_sn);
                answer.set_lun(b.lun());
                answer.set_u32(20, b.u32_at(20));
                answer.set_data_len(len);
                inner.send(Out::Pdu(answer, Some(Arc::new(d))));
            }
        }
        op::NOP_IN => inner.complete(itt, Ok(Completion::default())),
        op::ASYNC_MSG => {
            let event = AsyncEvent { event: b.u8_at(36), params: [b.u16_at(38), b.u16_at(40), b.u16_at(42)] };
            lock(&inner.stats).async_events.push(event.clone());
            // The session cannot outlive its only connection; the owner logs in again.
            if matches!(event.event, 1..=3) {
                return Err(io::Error::new(io::ErrorKind::ConnectionAborted, event.describe()));
            }
        }
        op::REJECT => {
            lock(&inner.stats).rejects += 1;
            let reason = b.u8_at(2);
            // The data is the header of the rejected PDU.
            let itt = if len >= 20 { be32(&d[16..]) } else { RESERVED_TAG };
            if inner.task(itt).is_none() {
                return bad(format!("the target rejected a PDU (reason {reason:#04x})"));
            }
            inner.complete(itt, Err(CommandError::Rejected(reason)));
        }
        // The answers to a logout, a task management function or a text request.
        _ => inner.complete(itt, Ok(Completion { response: b.u8_at(2), ..Default::default() })),
    }
    Ok(())
}

fn sender(inner: &Inner, mut w: TcpStream, queue: Receiver<Out>) {
    for o in queue {
        if let Err(e) = write_out(inner, &mut w, o) {
            return inner.close(format!("sending to the target failed: {e}"));
        }
    }
}

fn write_out(inner: &Inner, w: &mut TcpStream, o: Out) -> io::Result<()> {
    let (r2t, data) = match o {
        Out::Pdu(mut b, data) => {
            b.set_u32(28, inner.exp_stat_sn.load(Relaxed));
            return pdu::write_pdu(w, &b, data.as_ref().map_or(&[], |d| &d[..b.data_len()]));
        }
        Out::Solicited(r2t, data) => (r2t, data),
    };
    let mut off = r2t.u32_at(40) as usize;
    let end = off + r2t.u32_at(44) as usize;
    let mut data_sn = 0;
    while off < end {
        let next = end.min(off + inner.neg.target_max_recv as usize);
        let mut b = Bhs::new(op::DATA_OUT);
        b.set_flags(if next == end { 0x80 } else { 0 });
        // The LUN, and the tags of the initiator and the target.
        b.0[8..24].copy_from_slice(&r2t.0[8..24]);
        b.set_u32(28, inner.exp_stat_sn.load(Relaxed));
        b.set_u32(36, data_sn);
        b.set_u32(40, off as u32);
        b.set_data_len(next - off);
        pdu::write_pdu(w, &b, &data[off..next])?;
        lock(&inner.stats).data_out_pdus += 1;
        data_sn += 1;
        off = next;
    }
    Ok(())
}

fn watchdog(inner: &Inner) {
    let LoginOptions { ping_after, ping_timeout, .. } = inner.options;
    let tick = Duration::from_millis(200).min(ping_after / 2).max(Duration::from_millis(10));
    let mut st = lock(&inner.state);
    while st.closed.is_none() {
        let now = Instant::now();
        match st.ping {
            Some((itt, _)) if !st.tasks.contains_key(&itt) => st.ping = None,
            Some((_, sent)) if now - sent >= ping_timeout => {
                drop(st);
                let limit = ping_timeout.as_secs_f64();
                return inner.close(format!("the target did not answer a ping within {limit} s"));
            }
            Some(_) => {}
            None => {
                let silent = inner.ms_since_start().saturating_sub(inner.last_rx_ms.load(Relaxed));
                let quiet = Duration::from_millis(silent).min(now - st.busy_since);
                if st.commands > 0 && quiet >= ping_after {
                    let itt = inner.send_ping(&mut st, Task::new(false, 0, None).0);
                    st.ping = Some((itt, now));
                    lock(&inner.stats).pings += 1;
                }
            }
        }
        st = inner.window.wait_timeout(st, tick).unwrap_or_else(|e| e.into_inner()).0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_numbers_wrap() {
        assert!(sn_lt(1, 2));
        assert!(sn_lt(u32::MAX, 0));
        assert!(!sn_lt(0, u32::MAX));
        assert!(sn_le(5, 5));
        assert!(!sn_le(6, 5));
    }

    #[test]
    fn lun_fields() {
        assert_eq!(lun_field(0), 0);
        assert_eq!(lun_field(1), 0x0001_0000_0000_0000);
        assert_eq!(lun_field(300), 0x412c_0000_0000_0000);
        assert_eq!(iscsi_target::pdu::decode_lun(lun_field(300)), Some(300));
    }

    #[test]
    fn portals_get_the_default_port() {
        assert_eq!(with_port("192.0.2.1"), "192.0.2.1:3260");
        assert_eq!(with_port("nas.lan:3261"), "nas.lan:3261");
        assert_eq!(with_port("fd00::6"), "[fd00::6]:3260");
        assert_eq!(with_port("[fd00::6]"), "[fd00::6]:3260");
        assert_eq!(with_port("[fd00::6]:3262"), "[fd00::6]:3262");
    }

    #[test]
    fn send_targets_answers() {
        let keys: Vec<(String, String)> = [
            ("TargetName", "iqn.2005-10.org.freenas.ctl:games"),
            ("TargetAddress", "192.0.2.10:3260,1"),
            ("TargetAddress", "[fd00::6]:3260,1"),
            ("TargetName", "iqn.2005-10.org.freenas.ctl:media"),
            ("TargetAddress", "nas.lan,2"),
            ("TargetName", "iqn.2005-10.org.freenas.ctl:bare"),
            ("TargetAddress", "[fd00::7]"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let t = parse_send_targets(&keys);
        assert_eq!(t.len(), 3);
        assert_eq!(t[0].name, "iqn.2005-10.org.freenas.ctl:games");
        assert_eq!(t[0].addresses, ["192.0.2.10:3260", "[fd00::6]:3260"]);
        assert_eq!(t[1].addresses, ["nas.lan:3260"]);
        assert_eq!(t[2].addresses, ["[fd00::7]:3260"]);
        // An address before any target name belongs to nothing.
        assert!(parse_send_targets(&keys[1..2]).is_empty());
    }

    #[test]
    fn isids_are_random_format() {
        let i = isid_from_seed(&[1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(i, [0x80, 1, 2, 3, 4, 5]);
        assert_eq!(random_isid()[0], 0x80);
        assert_eq!(isid_from_seed(&[9]), [0x80, 9, 0, 0, 0, 0]);
    }

    #[test]
    fn options_never_show_the_secret() {
        let mut o = LoginOptions::new("192.0.2.1", "iqn.x:t", "iqn.x:i");
        o.chap = Some(("me".into(), b"very-secret-123".to_vec()));
        let shown = format!("{o:?}");
        assert!(shown.contains("me") && !shown.contains("very-secret"), "{shown}");
    }
}
