//! The control channel: how `cachedisk prefetch` (and the app) talk to a
//! running serve or service. One per drive: on Windows the named pipe
//! `\\.\pipe\cachedisk-control-NAME`, on Linux and macOS a Unix socket beside
//! the status file (`NAME.control`).
//!
//! The channel carries text lines of at most [`MAX_LINE`] bytes. The client
//! opens with [`HELLO`]; the server checks who it is (see the platform
//! modules) and answers `ok` with what it knows of the drive:
//!
//! ```text
//! > cachedisk-control 1
//! < ok name=steam serial=NASDISK0123456789ABCDEF size=1748... cache=... used=... unit=65536 line=262144 jobs=0
//! > count
//! > 1a2b0000 40000          (ranges: hex offset and length on the disk)
//! > end
//! < ok bytes=262144 on_ssd=65536 lines=1 new_lines=0 free_lines=12 slots=4000
//! > prefetch label=Some%20Game parallel=4
//! > ...ranges...
//! > end
//! < ok job=3 total=262144
//! > watch job=3
//! < progress job=3 state=running fetched=... skipped=... missed=... total=... rate=...   (about every second)
//! < done job=3 state=done fetched=... skipped=... missed=... total=... seconds=1.5
//! > jobs
//! < job id=3 state=done label=Some%20Game fetched=... skipped=... missed=... total=... rate=0 ahead=0
//! < ok jobs=1
//! > cancel job=3            (or: cancel all)
//! < ok cancelled=0
//! > keep on                 (keep what reads bring in, until off, the
//! < ok                       connection closes, or 30 minutes pass)
//! ```
//!
//! Errors are `error TEXT`. Labels and error texts are percent-encoded.
//! Nothing on the channel carries disk data: a client can only name ranges
//! to fetch into the cache, count what is cached, and see and cancel jobs.

use crate::config::Config;
use cachedisk_engine::prefetcher::{JobInfo, JobState, Prefetcher, MAX_PARALLEL};
use cachedisk_engine::Engine;
use iscsi_target::info;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(unix)]
#[path = "control/unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "control/win.rs"]
mod platform;

pub(crate) use platform::{connect, list_channels};

/// The first line a client sends.
pub(crate) const HELLO: &str = "cachedisk-control 1";
/// Longest line either side may send, without the newline.
pub(crate) const MAX_LINE: usize = 256;
/// Most ranges in one request (clients merge neighbors first).
pub(crate) const MAX_RANGES: usize = 1_000_000;
/// Connections served at once.
pub(crate) const MAX_CONNECTIONS: usize = 8;
/// How often `watch` reports.
const WATCH_EVERY: Duration = Duration::from_secs(1);
/// How long a new connection may take to send its first line: a client
/// that connects and sends nothing must not hold a place for ever.
pub(crate) const FIRST_LINE_WAIT: Duration = Duration::from_secs(10);

/// Where a drive's channel is: the pipe name (Windows) or socket path.
pub(crate) fn channel_name(cfg: &Config) -> String {
    platform::channel_name(cfg)
}

/// Reads lines of at most [`MAX_LINE`] bytes from a stream.
pub(crate) struct Lines {
    buf: Vec<u8>,
    start: usize,
}

impl Lines {
    pub(crate) fn new() -> Lines {
        Lines { buf: Vec::with_capacity(4096), start: 0 }
    }

    /// The next line without its newline; `None` at the end of the stream.
    pub(crate) fn read(&mut self, r: &mut dyn Read) -> io::Result<Option<String>> {
        loop {
            if let Some(i) = self.buf[self.start..].iter().position(|&b| b == b'\n') {
                let line = &self.buf[self.start..self.start + i];
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                if line.len() > MAX_LINE {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "a line is too long"));
                }
                let s = String::from_utf8(line.to_vec())
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "a line is not UTF-8"))?;
                self.start += i + 1;
                return Ok(Some(s));
            }
            if self.buf.len() - self.start > MAX_LINE + 1 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "a line is too long"));
            }
            if self.start > 0 {
                self.buf.drain(..self.start);
                self.start = 0;
            }
            let have = self.buf.len();
            self.buf.resize(have + 4096, 0);
            let n = loop {
                match r.read(&mut self.buf[have..]) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    other => break other,
                }
            };
            let n = match n {
                Ok(n) => n,
                Err(e) => {
                    self.buf.truncate(have);
                    // A pipe whose other end closed.
                    if e.kind() == io::ErrorKind::BrokenPipe {
                        return Ok(None);
                    }
                    return Err(e);
                }
            };
            self.buf.truncate(have + n);
            if n == 0 {
                return Ok(None);
            }
        }
    }
}

/// Percent-encodes text for a field: anything but letters, digits and
/// `-._~/:` becomes `%XX`.
pub(crate) fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/:".contains(&b) {
            out.push(b as char);
        } else {
            out += &format!("%{b:02X}");
        }
    }
    out
}

pub(crate) fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s.get(i + 1..i + 3).filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit()));
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The value of `key=` in a line's fields (after its first word).
pub(crate) fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split(' ').skip(1).find_map(|f| f.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
}

pub(crate) fn num(line: &str, key: &str) -> Option<u64> {
    field(line, key).and_then(|v| v.parse().ok())
}

/// A range line: hex offset and length.
pub(crate) fn parse_range(line: &str) -> Option<(u64, u64)> {
    let (a, b) = line.split_once(' ')?;
    Some((u64::from_str_radix(a, 16).ok()?, u64::from_str_radix(b, 16).ok()?))
}

/// What the server shares between its connections.
pub(crate) struct Shared {
    name: String,
    serial: String,
    engine: Arc<Engine>,
    prefetcher: Prefetcher,
    conns: AtomicUsize,
    next_conn: AtomicU64,
    stop: AtomicBool,
}

impl Shared {
    /// Takes a connection slot; `None` when all are taken.
    fn enter(self: &Arc<Self>) -> Option<Slot> {
        if self.conns.fetch_add(1, SeqCst) >= MAX_CONNECTIONS {
            self.conns.fetch_sub(1, SeqCst);
            return None;
        }
        Some(Slot { shared: self.clone(), id: self.next_conn.fetch_add(1, SeqCst) + 1 })
    }
}

/// A connection's place: lets go of its keep hold when it ends.
pub(crate) struct Slot {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.shared.prefetcher.hold_keep(self.id, false);
        self.shared.conns.fetch_sub(1, SeqCst);
    }
}

fn reply(w: &mut dyn Write, line: &str) -> io::Result<()> {
    let mut b = Vec::with_capacity(line.len() + 1);
    b.extend_from_slice(line.as_bytes());
    b.push(b'\n');
    w.write_all(&b)?;
    w.flush()
}

/// Serves one connection until the client closes it. `authorize` runs
/// once the first line has arrived (a named pipe's client can only be
/// identified after it sent something) and before anything is answered.
pub(crate) fn serve_conn<S: Read + Write>(
    shared: &Arc<Shared>,
    s: &mut S,
    authorize: impl FnOnce(&mut S) -> Result<(), String>,
) -> io::Result<()> {
    let mut lines = Lines::new();
    let Some(first) = lines.read(s)? else { return Ok(()) };
    if let Err(why) = authorize(s) {
        return reply(s, &format!("error {}", encode(&why)));
    }
    if first != HELLO {
        return reply(s, "error unknown%20protocol");
    }
    let Some(slot) = shared.enter() else {
        return reply(s, "error too%20many%20connections");
    };
    reply(s, &greeting(shared))?;
    while let Some(line) = lines.read(s)? {
        let word = line.split(' ').next().unwrap_or("");
        match word {
            "count" => {
                let Some(ranges) = read_ranges(&mut lines, s)? else { continue };
                let mut r = ranges;
                r.sort_unstable();
                let r = merge(r);
                match shared.engine.count_cached(&r) {
                    Ok(c) => {
                        let ix = shared.engine.stats().index;
                        reply(
                            s,
                            &format!(
                                "ok bytes={} on_ssd={} lines={} new_lines={} free_lines={} slots={}",
                                c.bytes,
                                c.present,
                                c.lines,
                                c.new_lines,
                                ix.slots - ix.used,
                                ix.slots
                            ),
                        )?
                    }
                    Err(e) => reply(s, &format!("error {}", encode(&e.to_string())))?,
                }
            }
            "prefetch" => {
                let label = field(&line, "label").map(decode).unwrap_or_default();
                let parallel = num(&line, "parallel").unwrap_or(0).min(MAX_PARALLEL as u64) as u32;
                let Some(ranges) = read_ranges(&mut lines, s)? else { continue };
                match shared.prefetcher.submit(&label, &ranges, parallel) {
                    Ok((id, total)) => {
                        info!(
                            "prefetch job {id} queued: {}, {} in {} range{}",
                            label.chars().filter(|c| !c.is_control()).collect::<String>(),
                            human(total),
                            ranges.len(),
                            if ranges.len() == 1 { "" } else { "s" }
                        );
                        reply(s, &format!("ok job={id} total={total}"))?
                    }
                    Err(e) => reply(s, &format!("error {}", encode(&e)))?,
                }
            }
            "watch" => {
                let Some(id) = num(&line, "job") else {
                    reply(s, "error watch%20needs%20job=ID")?;
                    continue;
                };
                loop {
                    let Some(j) = shared.prefetcher.wait(id, WATCH_EVERY) else {
                        reply(s, &format!("error no%20job%20{id}"))?;
                        break;
                    };
                    if j.state.finished() {
                        reply(s, &done_line(&j))?;
                        break;
                    }
                    reply(s, &progress_line(&j))?;
                }
            }
            "jobs" => {
                let jobs = shared.prefetcher.jobs();
                for j in &jobs {
                    reply(s, &job_line(j))?;
                }
                reply(s, &format!("ok jobs={}", jobs.len()))?;
            }
            "cancel" => {
                let n = match (field(&line, "job"), line.split(' ').nth(1)) {
                    (Some(id), _) => match id.parse() {
                        Ok(id) => shared.prefetcher.cancel(Some(id)),
                        Err(_) => {
                            reply(s, "error bad%20job%20id")?;
                            continue;
                        }
                    },
                    (None, Some("all")) => shared.prefetcher.cancel(None),
                    _ => {
                        reply(s, "error cancel%20needs%20job=ID%20or%20all")?;
                        continue;
                    }
                };
                reply(s, &format!("ok cancelled={n}"))?;
            }
            "keep" => match line.split(' ').nth(1) {
                Some("on") => {
                    shared.prefetcher.hold_keep(slot.id, true);
                    reply(s, "ok")?;
                }
                Some("off") => {
                    shared.prefetcher.hold_keep(slot.id, false);
                    reply(s, "ok")?;
                }
                _ => reply(s, "error keep%20needs%20on%20or%20off")?,
            },
            "hello" => reply(s, &greeting(shared))?,
            "quit" => {
                reply(s, "ok")?;
                break;
            }
            _ => reply(s, &format!("error unknown%20command%20{}", encode(word)))?,
        }
    }
    Ok(())
}

/// Reads range lines up to `end`. `None` (after answering with an error)
/// when they are malformed or too many.
fn read_ranges<S: Read + Write>(lines: &mut Lines, s: &mut S) -> io::Result<Option<Vec<(u64, u64)>>> {
    let mut ranges = Vec::new();
    let mut bad = None;
    loop {
        let Some(line) = lines.read(s)? else {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the client left in the middle of a request"));
        };
        if line == "end" {
            break;
        }
        if bad.is_some() {
            continue;
        }
        match parse_range(&line) {
            Some(r) if ranges.len() < MAX_RANGES => ranges.push(r),
            Some(_) => bad = Some(format!("more than {MAX_RANGES} ranges")),
            None => bad = Some(format!("bad range line {line:?}")),
        }
    }
    if let Some(why) = bad {
        reply(s, &format!("error {}", encode(&why)))?;
        return Ok(None);
    }
    Ok(Some(ranges))
}

/// Sorted ranges with neighbors and overlaps joined.
pub(crate) fn merge(sorted: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(sorted.len());
    for (off, len) in sorted {
        if len == 0 {
            continue;
        }
        let end = off.saturating_add(len);
        match out.last_mut() {
            Some(last) if off <= last.0 + last.1 => last.1 = last.1.max(end - last.0),
            _ => out.push((off, len)),
        }
    }
    out
}

fn greeting(sh: &Shared) -> String {
    let st = sh.engine.stats();
    let jobs = sh.prefetcher.jobs().iter().filter(|j| !j.state.finished()).count();
    format!(
        "ok name={} serial={} size={} cache={} used={} unit={} line={} jobs={jobs} version={}",
        encode(&sh.name),
        encode(&sh.serial),
        sh.engine.virtual_size(),
        st.index.slots * Engine::LINE_SIZE,
        st.index.used * Engine::LINE_SIZE,
        sh.engine.fetch_unit(),
        Engine::LINE_SIZE,
        env!("CARGO_PKG_VERSION")
    )
}

fn progress_line(j: &JobInfo) -> String {
    format!(
        "progress job={} state={} fetched={} skipped={} missed={} total={} rate={}",
        j.id,
        j.state.as_str(),
        j.fetched,
        j.present,
        j.missed,
        j.total,
        j.rate
    )
}

fn done_line(j: &JobInfo) -> String {
    let mut s = format!(
        "done job={} state={} fetched={} skipped={} missed={} total={} seconds={:.1}",
        j.id,
        j.state.as_str(),
        j.fetched,
        j.present,
        j.missed,
        j.total,
        j.elapsed.as_secs_f64()
    );
    if let Some(e) = &j.error {
        s += &format!(" error={}", encode(e));
    }
    s
}

fn job_line(j: &JobInfo) -> String {
    let mut s = format!(
        "job id={} state={} label={} fetched={} skipped={} missed={} total={} rate={} ahead={} seconds={:.1}",
        j.id,
        j.state.as_str(),
        encode(&j.label),
        j.fetched,
        j.present,
        j.missed,
        j.total,
        j.rate,
        j.ahead,
        j.elapsed.as_secs_f64()
    );
    if let Some(e) = &j.error {
        s += &format!(" error={}", encode(e));
    }
    s
}

/// `12.3 GiB`, `850 MiB`.
pub(crate) fn human(b: u64) -> String {
    const GIB: f64 = (1u64 << 30) as f64;
    const MIB: f64 = (1u64 << 20) as f64;
    let f = b as f64;
    if f >= 100.0 * GIB {
        format!("{:.0} GiB", f / GIB)
    } else if f >= GIB {
        format!("{:.1} GiB", f / GIB)
    } else if f >= 10.0 * MIB {
        format!("{:.0} MiB", f / MIB)
    } else {
        format!("{:.1} MiB", f / MIB)
    }
}

/// `1 h 02 min`, `3 min 05 s`, `12 s`.
pub(crate) fn duration(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s >= 3600 {
        format!("{} h {:02} min", s / 3600, s / 60 % 60)
    } else if s >= 60 {
        format!("{} min {:02} s", s / 60, s % 60)
    } else {
        format!("{s} s")
    }
}

/// The status file's prefetch lines for these jobs (as
/// [`Prefetcher::jobs`] lists them): the running job, or the last one to
/// finish.
pub(crate) fn status_lines(jobs: &[JobInfo]) -> Vec<(String, String)> {
    let queued = jobs.iter().filter(|j| j.state == JobState::Queued).count();
    let Some(j) = jobs.first() else { return vec![("prefetch".into(), "none".into())] };
    let text = job_text(j, queued);
    let kv = |k: &str, v: String| (k.to_string(), v);
    vec![
        kv("prefetch", text),
        kv("prefetch_job", j.id.to_string()),
        kv("prefetch_state", j.state.as_str().into()),
        kv("prefetch_label", j.label.clone()),
        kv("prefetch_total_bytes", j.total.to_string()),
        kv("prefetch_fetched_bytes", j.fetched.to_string()),
        kv("prefetch_skipped_bytes", j.present.to_string()),
        kv("prefetch_missed_bytes", j.missed.to_string()),
        kv("prefetch_rate_bytes", j.rate.to_string()),
        kv("prefetch_queued", queued.to_string()),
    ]
}

/// A job for people: `done: Some Game, 12.0 GiB fetched, ...` or
/// `running: Some Game, 1.2 GiB of 13.0 GiB (9%), ...`, with `queued` jobs
/// waiting behind it.
fn job_text(j: &JobInfo, queued: usize) -> String {
    let done = j.done();
    let pct = if j.total > 0 { done as f64 * 100.0 / j.total as f64 } else { 100.0 };
    if j.state.finished() {
        let what = match j.state {
            JobState::Done => "done",
            JobState::Cancelled => "cancelled",
            _ => "failed",
        };
        let mut t = format!(
            "{what}: {}, {} fetched, {} already on the SSD, in {}",
            j.label,
            human(j.fetched),
            human(j.present),
            duration(j.elapsed.as_secs_f64())
        );
        if j.missed > 0 {
            t += &format!(", {} left out", human(j.missed));
        }
        if let (JobState::Failed | JobState::Cancelled, Some(e)) = (j.state, &j.error) {
            t += &format!(" ({e})");
        }
        t
    } else {
        let mut t = format!("{}: {}, {} of {} ({pct:.0}%)", j.state.as_str(), j.label, human(done), human(j.total));
        if j.state == JobState::Running && j.rate > 0 {
            t += &format!(", {}/s", human(j.rate));
            let left = j.total.saturating_sub(done);
            t += &format!(", about {} left", duration(left as f64 / j.rate as f64));
        }
        if queued > 0 {
            t += &format!(", {queued} more queued");
        }
        t
    }
}

/// The control channel of a serve: the prefetcher and the listener.
pub(crate) struct Control {
    shared: Arc<Shared>,
    listener: Option<platform::Listener>,
    /// Jobs whose end is in the log.
    logged: Mutex<Vec<u64>>,
}

impl Control {
    /// Starts the prefetcher and listens on the drive's channel.
    pub(crate) fn start(cfg: &Config, engine: &Arc<Engine>, serial: &str) -> Result<Control, String> {
        let prefetcher =
            Prefetcher::start(engine.clone()).map_err(|e| format!("cannot start the prefetch threads: {e}"))?;
        let shared = Arc::new(Shared {
            name: cfg.name.clone(),
            serial: serial.to_string(),
            engine: engine.clone(),
            prefetcher,
            conns: AtomicUsize::new(0),
            next_conn: AtomicU64::new(0),
            stop: AtomicBool::new(false),
        });
        let listener = match platform::Listener::start(cfg, shared.clone()) {
            Ok(l) => l,
            Err(e) => {
                shared.prefetcher.stop();
                return Err(e);
            }
        };
        Ok(Control { shared, listener: Some(listener), logged: Mutex::new(Vec::new()) })
    }

    /// Where clients connect.
    pub(crate) fn describe(&self) -> String {
        self.listener.as_ref().map_or_else(String::new, |l| l.describe())
    }

    /// Ends keep holds that ran out and logs the jobs that ended; returns
    /// the status file's lines.
    pub(crate) fn tick(&self) -> Vec<(String, String)> {
        self.shared.prefetcher.tick();
        let jobs = self.shared.prefetcher.jobs();
        let mut logged = self.logged.lock().unwrap_or_else(|e| e.into_inner());
        // Oldest first.
        for j in jobs.iter().rev().filter(|j| j.state.finished()) {
            if !logged.contains(&j.id) {
                logged.push(j.id);
                info!("prefetch job {}: {}", j.id, job_text(j, 0));
            }
        }
        logged.retain(|id| jobs.iter().any(|j| j.id == *id));
        drop(logged);
        status_lines(&jobs)
    }

    /// Cancels the jobs and takes no more (a detach began).
    pub(crate) fn stop_jobs(&self) {
        self.shared.prefetcher.stop();
    }

    /// Stops listening and stops the jobs. Connections still open get
    /// errors from here on and end when their clients leave.
    pub(crate) fn stop(mut self) {
        self.shared.stop.store(true, SeqCst);
        if let Some(l) = self.listener.take() {
            l.stop();
        }
        self.shared.prefetcher.stop();
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        self.shared.stop.store(true, SeqCst);
        if let Some(l) = self.listener.take() {
            l.stop();
        }
    }
}

/// A connection to a drive's channel, from the client side.
pub(crate) struct Client {
    s: Box<dyn Duplex>,
    lines: Lines,
    /// The server's greeting.
    pub hello: String,
}

/// A byte stream both ways.
pub(crate) trait Duplex: Read + Write + Send {}
impl<T: Read + Write + Send> Duplex for T {}

impl Client {
    /// Says hello over an open stream.
    pub(crate) fn over(s: Box<dyn Duplex>) -> Result<Client, String> {
        let mut c = Client { s, lines: Lines::new(), hello: String::new() };
        c.hello = c.ask(HELLO)?;
        Ok(c)
    }

    pub(crate) fn send(&mut self, line: &str) -> Result<(), String> {
        reply(&mut self.s, line).map_err(|e| format!("the drive's control channel closed: {e}"))
    }

    pub(crate) fn recv(&mut self) -> Result<String, String> {
        match self.lines.read(&mut self.s) {
            Ok(Some(l)) => Ok(l),
            Ok(None) => Err("the drive's control channel closed".into()),
            Err(e) => Err(format!("reading the drive's control channel failed: {e}")),
        }
    }

    /// Sends a line and returns the answer, which must start with `ok`.
    pub(crate) fn ask(&mut self, line: &str) -> Result<String, String> {
        self.send(line)?;
        self.answer()
    }

    fn answer(&mut self) -> Result<String, String> {
        let a = self.recv()?;
        if a == "ok" || a.starts_with("ok ") {
            Ok(a)
        } else if let Some(e) = a.strip_prefix("error ") {
            Err(decode(e))
        } else {
            Err(format!("unexpected answer {a:?}"))
        }
    }

    /// Sends a request with ranges and returns the answer.
    pub(crate) fn ask_ranges(&mut self, line: &str, ranges: &[(u64, u64)]) -> Result<String, String> {
        // One write per few thousand lines.
        let mut buf = String::with_capacity(64 * 1024);
        buf += line;
        buf.push('\n');
        for &(off, len) in ranges {
            buf += &format!("{off:x} {len:x}\n");
            if buf.len() > 60 * 1024 {
                self.s.write_all(buf.as_bytes()).map_err(|e| format!("the drive's control channel closed: {e}"))?;
                buf.clear();
            }
        }
        buf += "end\n";
        self.s.write_all(buf.as_bytes()).map_err(|e| format!("the drive's control channel closed: {e}"))?;
        let _ = self.s.flush();
        self.answer()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cachedisk_engine::format::IMAGE_DATA_OFFSET;
    use cachedisk_engine::storage::{MemStorage, Storage};
    use cachedisk_engine::{create_cache, format_image, ImageParams, Uuid};
    use std::io::Cursor;
    use std::time::Instant;

    #[test]
    fn lines_split_and_limit() {
        let mut l = Lines::new();
        let mut r = Cursor::new(b"one\r\ntwo\n\nthree".to_vec());
        assert_eq!(l.read(&mut r).unwrap().as_deref(), Some("one"));
        assert_eq!(l.read(&mut r).unwrap().as_deref(), Some("two"));
        assert_eq!(l.read(&mut r).unwrap().as_deref(), Some(""));
        // A last line without a newline is dropped with the stream's end.
        assert_eq!(l.read(&mut r).unwrap(), None);
        let long = format!("{}\n", "x".repeat(MAX_LINE + 1));
        assert!(Lines::new().read(&mut Cursor::new(long.into_bytes())).is_err());
        let endless = vec![b'x'; 100_000];
        assert!(Lines::new().read(&mut Cursor::new(endless)).is_err());
        let ok = format!("{}\n", "y".repeat(MAX_LINE));
        assert_eq!(Lines::new().read(&mut Cursor::new(ok.into_bytes())).unwrap().unwrap().len(), MAX_LINE);
    }

    #[test]
    fn fields_and_encoding() {
        assert_eq!(encode("Half-Life 2: Ep. 1/α%"), "Half-Life%202:%20Ep.%201/%CE%B1%25");
        assert_eq!(decode(&encode("Half-Life 2: Ep. 1/α%")), "Half-Life 2: Ep. 1/α%");
        assert_eq!(decode("100%"), "100%");
        assert_eq!(decode("%zz%4%+1"), "%zz%4%+1");
        let l = "ok job=12 total=4096 label=a%20b";
        assert_eq!((num(l, "job"), num(l, "total"), field(l, "label")), (Some(12), Some(4096), Some("a%20b")));
        assert_eq!(field(l, "jo"), None);
        assert_eq!(parse_range("1a 40000"), Some((0x1a, 0x40000)));
        assert_eq!(parse_range("1a"), None);
        assert_eq!(parse_range("x 1"), None);
        assert_eq!(merge(vec![(0, 10), (5, 10), (15, 5), (30, 0), (40, 1)]), vec![(0, 20), (40, 1)]);
    }

    #[test]
    fn status_lines_describe_the_job() {
        assert_eq!(status_lines(&[]), vec![("prefetch".to_string(), "none".to_string())]);
        let j = JobInfo {
            id: 4,
            label: "Game".into(),
            state: JobState::Running,
            total: 10 << 30,
            present: 1 << 30,
            fetched: 4 << 30,
            missed: 0,
            rate: 500 << 20,
            elapsed: Duration::from_secs(9),
            ahead: 0,
            error: None,
        };
        let mut q = j.clone();
        q.state = JobState::Queued;
        let l = status_lines(&[j.clone(), q]);
        assert_eq!(l[0].1, "running: Game, 5.0 GiB of 10.0 GiB (50%), 500 MiB/s, about 10 s left, 1 more queued");
        assert!(l.contains(&("prefetch_queued".into(), "1".into())));
        assert!(l.contains(&("prefetch_total_bytes".into(), (10u64 << 30).to_string())));
        let mut d = j;
        d.state = JobState::Done;
        d.missed = 5 << 30;
        assert_eq!(
            status_lines(&[d])[0].1,
            "done: Game, 4.0 GiB fetched, 1.0 GiB already on the SSD, in 9 s, 5.0 GiB left out"
        );
    }

    /// A request stream played into the server, whose answers are kept.
    struct Script {
        input: Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl Read for Script {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            self.input.read(b)
        }
    }

    impl Write for Script {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub(super) fn shared() -> Arc<Shared> {
        let nas = Arc::new(MemStorage::new(IMAGE_DATA_OFFSET + (16 << 20), 4096));
        let p = ImageParams {
            image_uuid: Uuid::from_random([7; 16]),
            virtual_size: None,
            label: "t".into(),
            discard: false,
        };
        format_image(&*nas, &p).unwrap();
        let ssd = Arc::new(MemStorage::new(32 << 20, 4096));
        create_cache(&*ssd, Uuid::from_random([9; 16])).unwrap();
        let (e, _) = Engine::open(nas as Arc<dyn Storage>, ssd as Arc<dyn Storage>, Default::default()).unwrap();
        let engine = Arc::new(e);
        Arc::new(Shared {
            name: "test".into(),
            serial: "NASDISKTEST".into(),
            prefetcher: Prefetcher::start(engine.clone()).unwrap(),
            engine,
            conns: AtomicUsize::new(0),
            next_conn: AtomicU64::new(0),
            stop: AtomicBool::new(false),
        })
    }

    fn run(sh: &Arc<Shared>, input: &str, allow: bool) -> Vec<String> {
        let mut s = Script { input: Cursor::new(input.as_bytes().to_vec()), output: Vec::new() };
        serve_conn(sh, &mut s, |_| if allow { Ok(()) } else { Err("not allowed".into()) }).unwrap();
        String::from_utf8(s.output).unwrap().lines().map(String::from).collect()
    }

    #[test]
    fn the_server_answers_requests() {
        let sh = shared();
        let out = run(&sh, "cachedisk-control 1\ncount\n0 40000\n10000 1000\nend\nbogus\nquit\n", true);
        assert!(out[0].starts_with("ok name=test serial=NASDISKTEST size=16777216 "), "{}", out[0]);
        assert_eq!(field(&out[0], "unit"), Some("65536"));
        assert!(out[1].starts_with("ok bytes=262144 on_ssd=0 lines=1 new_lines=1 "), "{}", out[1]);
        assert_eq!(out[2], "error unknown%20command%20bogus");
        assert_eq!(out[3], "ok");

        let t0 = Instant::now();
        let out = run(&sh, "cachedisk-control 1\nprefetch label=My%20Game\n0 100000\nend\nwatch job=1\njobs\n", true);
        assert_eq!(out[1], "ok job=1 total=1048576");
        let done = out.iter().find(|l| l.starts_with("done ")).unwrap();
        assert!(done.starts_with("done job=1 state=done fetched=1048576 skipped=0 missed=0 total=1048576 "), "{done}");
        assert!(out.iter().any(|l| l.starts_with("job id=1 state=done label=My%20Game ")), "{out:?}");
        assert_eq!(out.last().unwrap(), "ok jobs=1");
        assert!(t0.elapsed() < Duration::from_secs(10));
        assert_eq!(sh.engine.count_cached(&[(0, 1 << 20)]).unwrap().present, 1 << 20);

        // Bad requests are answered and the connection goes on.
        let out = run(
            &sh,
            "cachedisk-control 1\ncount\nxyz\nend\nprefetch label=x\nffffffffff 1000\nend\nwatch job=99\ncancel\n\
             cancel job=x\ncancel all\nkeep on\nkeep maybe\n",
            true,
        );
        assert_eq!(out[1], "error bad%20range%20line%20%22xyz%22");
        assert!(out[2].starts_with("error the%20range%20of%204096%20bytes"), "{}", out[2]);
        assert_eq!(out[3], "error no%20job%2099");
        assert_eq!(out[4], "error cancel%20needs%20job=ID%20or%20all");
        assert_eq!(out[5], "error bad%20job%20id");
        assert_eq!(out[6], "ok cancelled=0");
        assert_eq!(out[7], "ok");
        assert_eq!(out[8], "error keep%20needs%20on%20or%20off");
        // The keep hold ended with the connection.
        assert!(!sh.engine.keep_reads());
        assert_eq!(sh.conns.load(SeqCst), 0);
    }

    #[test]
    fn the_server_checks_the_client_first() {
        let sh = shared();
        assert_eq!(run(&sh, "cachedisk-control 1\njobs\n", false), vec!["error not%20allowed"]);
        assert_eq!(run(&sh, "hello there\njobs\n", true), vec!["error unknown%20protocol"]);
        // Every slot taken: the next client is turned away.
        let slots: Vec<_> = (0..MAX_CONNECTIONS).map(|_| sh.enter().unwrap()).collect();
        assert_eq!(run(&sh, "cachedisk-control 1\n", true), vec!["error too%20many%20connections"]);
        drop(slots);
        assert!(run(&sh, "cachedisk-control 1\n", true)[0].starts_with("ok name="));
    }

    #[test]
    fn the_client_reads_answers_and_errors() {
        let input = "ok name=x\nok job=1 total=5\nerror no%20such%20thing\nhuh\n";
        let s = Script { input: Cursor::new(input.as_bytes().to_vec()), output: Vec::new() };
        let mut c = Client::over(Box::new(s)).unwrap();
        assert_eq!(c.hello, "ok name=x");
        assert_eq!(c.ask_ranges("prefetch label=a", &[(0x10, 0x20), (0x1000, 1)]).unwrap(), "ok job=1 total=5");
        assert_eq!(c.ask("cancel all").unwrap_err(), "no such thing");
        assert!(c.ask("jobs").unwrap_err().contains("unexpected"));
        assert!(c.ask("jobs").is_err());
    }
}
