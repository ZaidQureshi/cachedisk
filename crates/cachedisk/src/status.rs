//! The status file: what `serve` (or the service) is doing, rewritten every
//! second through a temporary file, for `cachedisk status`, `cachedisk stop`,
//! the cachedisk app and scripts. One `key = value` per line; numbers also
//! appear raw (keys ending in `_bytes`, `_unix` for Unix seconds and
//! `_unix_ms` for Unix milliseconds) beside the text meant for people, and
//! so do the details of the prefetch job (`prefetch_*`) beside its
//! `prefetch` line. It holds no secrets, and every user of the computer may
//! read it (on Windows too, where the folder it is in is for administrators
//! only).

use crate::admin::{fmt_size, parse_switches};
use crate::config::Config;
use crate::json::{self, obj};
use cachedisk_engine::format::LINE_SIZE;
use cachedisk_engine::{LinkState, LinkStatus, Stats};
use std::collections::{BTreeMap, VecDeque};
use std::fmt::Display;
use std::io;
use std::path::{absolute, Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Starting,
    WaitingForNas,
    Serving,
    Detaching,
    Stopping,
    Stopped,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Starting => "starting",
            State::WaitingForNas => "waiting for the NAS volume",
            State::Serving => "serving",
            State::Detaching => "detaching",
            State::Stopping => "stopping",
            State::Stopped => "stopped",
        }
    }
}

fn since_epoch(t: SystemTime) -> Duration {
    t.duration_since(UNIX_EPOCH).unwrap_or_default()
}

pub fn unix(t: SystemTime) -> u64 {
    since_epoch(t).as_secs()
}

/// What tells whether a refusal or a detach came after the request: both can fall in one second.
pub fn unix_ms(t: SystemTime) -> u64 {
    since_epoch(t).as_millis() as u64
}

/// Whether a line is only for scripts.
fn is_raw(line: &str) -> bool {
    let key = line.split(" = ").next().unwrap_or("").trim();
    is_raw_key(key) || key.starts_with("prefetch_")
}

pub fn is_raw_key(key: &str) -> bool {
    ["_bytes", "_unix", "_unix_ms"].iter().any(|end| key.ends_with(end))
}

/// `2026-12-11 14:40:12`, in UTC.
fn date_time(t: SystemTime) -> String {
    let t = unix(t);
    // Howard Hinnant's civil_from_days: years start in March, in eras of 400 years.
    let z = (t / 86_400) as i64 + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}", t / 3600 % 24, t / 60 % 60, t % 60)
}

pub fn fmt_time(t: SystemTime) -> String {
    date_time(t) + " UTC"
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn fmt_log_time(t: SystemTime) -> String {
    format!("{}.{:03}Z", date_time(t), since_epoch(t).subsec_millis())
}

pub(crate) fn mib(b: u64) -> String {
    format!("{:.1} MiB", b as f64 / (1 << 20) as f64)
}

/// The last warning or error logged.
fn last_problem() -> MutexGuard<'static, Option<(SystemTime, String)>> {
    static LAST: Mutex<Option<(SystemTime, String)>> = Mutex::new(None);
    LAST.lock().unwrap_or_else(|e| e.into_inner())
}

/// Takes a warning or error line of the log for the status file.
pub fn note_problem(line: &str) {
    // Without the seconds since the start that log lines begin with.
    let text = line.trim_start().split_once(' ').map_or(line, |(_, rest)| rest).trim();
    *last_problem() = Some((SystemTime::now(), text.into()));
}

/// Counters as they were over the last `span`.
struct Window<const N: usize> {
    span: Duration,
    seen: VecDeque<(Instant, [u64; N])>,
}

impl<const N: usize> Window<N> {
    fn new(secs: u64) -> Self {
        Window { span: Duration::from_secs(secs), seen: VecDeque::new() }
    }

    fn push(&mut self, now: Instant, counters: [u64; N]) {
        self.seen.push_back((now, counters));
        while self.seen.len() > 2 && now - self.seen[1].0 >= self.span {
            self.seen.pop_front();
        }
    }

    /// What the counters grew by, and in how many seconds.
    fn growth(&self) -> ([u64; N], f64) {
        let (Some(a), Some(b)) = (self.seen.front(), self.seen.back()) else { return ([0; N], 0.0) };
        (std::array::from_fn(|i| b.1[i] - a.1[i]), (b.0 - a.0).as_secs_f64())
    }
}

/// The text of the file.
struct Lines(String);

impl Lines {
    fn add(&mut self, key: &str, value: impl Display) {
        self.0 += &format!("{key} = {}\n", value.to_string().replace(['\r', '\n'], " "));
    }

    fn time(&mut self, key: &str, t: SystemTime) {
        self.add(key, fmt_time(t));
        self.add(&format!("{key}_unix"), unix(t));
    }
}

/// Keeps the status of one serve and writes it out.
pub struct StatusFile {
    path: PathBuf,
    name: String,
    /// The lines that say what is served, from where. No secrets: on Windows only administrators can read the
    /// configuration.
    about: Vec<(&'static str, String)>,
    noun: &'static str,
    place: &'static str,
    state: State,
    since: SystemTime,
    written_back: Window<1>,
    /// Bytes read, and those of them from the SSD.
    reads: Window<2>,
    stop_refused: Option<(SystemTime, String)>,
    detached: Option<SystemTime>,
    error: Option<String>,
    drive: String,
    extra: Vec<(String, String)>,
    last_write: Option<Instant>,
    warned: bool,
}

impl StatusFile {
    /// Writes the file too.
    pub fn new(cfg: &Config) -> StatusFile {
        let full = |p: &Path| absolute(p).unwrap_or_else(|_| p.into()).to_string_lossy().into_owned();
        let (backend, noun, place) = (&cfg.backend, cfg.backend.noun(), cfg.backend.place());
        let mut about = vec![
            ("config", full(&cfg.file)),
            ("cache_path", full(&cfg.cache_path)),
            ("backend", backend.kind().name().into()),
            ("volume", backend.id().value),
            ("volume_about", backend.describe()),
            ("noun", noun.into()),
            ("place", place.into()),
        ];
        about.extend(backend.facts());
        let mut s = StatusFile {
            path: cfg.status_path.clone(),
            name: cfg.name.clone(),
            about,
            noun,
            place,
            state: State::Starting,
            since: SystemTime::now(),
            written_back: Window::new(10),
            reads: Window::new(60),
            stop_refused: None,
            detached: None,
            error: None,
            drive: "-".into(),
            extra: Vec::new(),
            last_write: None,
            warned: false,
        };
        s.write(None);
        s
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// Writes the file at once.
    pub fn set_state(&mut self, state: State, stats: Option<(&Stats, &LinkStatus)>) {
        if state != self.state {
            self.state = state;
            self.since = SystemTime::now();
        }
        self.write(stats);
    }

    /// What the host says about the drive; "-" for nothing. This and the setters below show with the next tick
    /// or state.
    pub fn set_drive(&mut self, drive: &str) {
        self.drive = drive.into();
    }

    pub fn set_extra(&mut self, lines: Vec<(String, String)>) {
        self.extra = lines;
    }

    pub fn stop_refused(&mut self, why: &str) {
        self.stop_refused = Some((SystemTime::now(), why.into()));
        self.last_write = None;
    }

    pub fn set_detached(&mut self) {
        self.detached = Some(SystemTime::now());
    }

    pub fn set_error(&mut self, error: &str) {
        self.error = Some(error.into());
    }

    /// Writes the file if that is a second ago.
    pub fn tick(&mut self, stats: &Stats, link: &LinkStatus) {
        let now = Instant::now();
        self.written_back.push(now, [stats.wb_bytes]);
        self.reads.push(now, [stats.read_bytes, stats.hit_bytes]);
        if !self.last_write.is_some_and(|t| now - t < Duration::from_secs(1)) {
            self.write(Some((stats, link)));
        }
    }

    fn write(&mut self, stats: Option<(&Stats, &LinkStatus)>) {
        self.last_write = Some(Instant::now());
        if let Err(e) = replace_file(&self.path, &self.render(stats)) {
            if !std::mem::replace(&mut self.warned, true) {
                iscsi_target::warn!("cannot write the status file {}: {e}", self.path.display());
            }
        }
    }

    fn render(&self, stats: Option<(&Stats, &LinkStatus)>) -> String {
        let mut l = Lines("# cachedisk status, rewritten every second while serve runs\n".into());
        l.add("name", &self.name);
        match self.state {
            State::WaitingForNas => l.add("state", format!("waiting for the {}", self.noun)),
            s => l.add("state", s.as_str()),
        }
        l.time("state_since", self.since);
        l.add("pid", std::process::id());
        l.add("version", env!("CARGO_PKG_VERSION"));
        l.time("updated", SystemTime::now());
        for (k, v) in &self.about {
            l.add(k, v);
        }
        if let Some((_, link)) = stats {
            let nas = match link.state {
                LinkState::Up => "up".into(),
                LinkState::Down => format!("down for {:.0} s ({})", link.duration.as_secs_f64(), link.reason),
                LinkState::Fenced => format!("fenced ({})", link.reason),
            };
            l.add("nas", nas);
            l.add("nas_outages", link.outages);
        }
        l.add("drive", &self.drive);
        if let Some((stats, _)) = stats {
            self.render_stats(&mut l, stats);
        }
        for (k, v) in &self.extra {
            l.add(k, v);
        }
        if let Some((t, problem)) = &*last_problem() {
            l.add("last_problem", format!("{}: {problem}", fmt_time(*t)));
        }
        if let Some((t, why)) = &self.stop_refused {
            l.add("stop_refused", format!("{}: {why}", fmt_time(*t)));
            l.add("stop_refused_unix_ms", unix_ms(*t));
        }
        if let Some(t) = self.detached {
            let how = format!("{}: everything is on the {}, and the volume is released", fmt_time(t), self.place);
            l.add("detached", how);
            l.add("detached_unix_ms", unix_ms(t));
        }
        if let Some(e) = &self.error {
            l.add("error", e);
        }
        l.0
    }

    fn render_stats(&self, l: &mut Lines, st: &Stats) {
        let percent = |part: u64, all: u64| part as f64 * 100.0 / all as f64;
        let (size, filled) = (st.index.slots * LINE_SIZE, st.index.used * LINE_SIZE);
        if size > 0 {
            l.add("cache", format!("{}, {:.1}% filled", fmt_size(size), percent(filled, size)));
        }
        l.add("cache_size_bytes", size);
        l.add("cache_filled_bytes", filled);
        let log = &st.log;
        if log.size > 0 {
            let (used, size, unsent) = (mib(log.used), mib(log.size), mib(log.unsent));
            let full = percent(log.used, log.size);
            l.add("log", format!("{used} of {size} used ({full:.1}%), {unsent} not yet sent"));
        } else {
            l.add("log", "none (write-through)");
        }
        l.add("log_size_bytes", log.size);
        l.add("log_used_bytes", log.used);
        l.add("log_unsent_bytes", log.unsent);
        let ([sent], secs) = self.written_back.growth();
        let rate = if secs > 0.0 { (sent as f64 / secs) as u64 } else { 0 };
        l.add("writeback", format!("{}/s over the last 10 s, {} in all", mib(rate), mib(st.wb_bytes)));
        l.add("writeback_per_second_bytes", rate);
        l.add("written_back_bytes", st.wb_bytes);
        let ([read, hit], _) = self.reads.growth();
        if read > 0 {
            let from_ssd = percent(hit, read);
            l.add("reads", format!("{from_ssd:.1}% from the SSD over the last minute ({} read)", mib(read)));
        } else {
            l.add("reads", "none in the last minute");
        }
        l.add("reads_last_minute_bytes", read);
        l.add("reads_from_ssd_last_minute_bytes", hit);
        if self.state == State::Detaching {
            l.add("detach_left", mib(log.used));
            l.add("detach_left_bytes", log.used);
        }
    }
}

/// Goes on for a moment while it fails: on Windows a file that another program has open cannot be replaced, nor
/// one that is being replaced be read.
fn persist<T>(tries: u32, mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for _ in 0..tries {
        match f() {
            Err(e) if e.kind() != io::ErrorKind::NotFound => std::thread::sleep(Duration::from_millis(20)),
            done => return done,
        }
    }
    f()
}

/// Writes `path` through a temporary file, so readers never see half of it. On Windows the file gets its own
/// permissions: SYSTEM, Administrators and its owner may change it, and every signed-in user may read it.
fn replace_file(path: &Path, text: &str) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    #[cfg(windows)]
    {
        use std::io::Write as _;
        // Every user may read the file, though its folder is for administrators only. That is set when a file is
        // created, so one that a crash left has to go.
        match std::fs::remove_file(&tmp) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        cachedisk_engine::win::create_readable_file(Path::new(&tmp))?.write_all(text.as_bytes())?;
    }
    #[cfg(not(windows))]
    std::fs::write(&tmp, text)?;
    persist(5, || std::fs::rename(&tmp, path))
}

pub fn read_status(path: &Path) -> Result<BTreeMap<String, String>, String> {
    let text = persist(10, || std::fs::read_to_string(path)).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => {
            format!("no status file at {} (serve has not run with this configuration)", path.display())
        }
        _ => format!("cannot read {}: {e}", path.display()),
    })?;
    Ok(parse_status(&text))
}

pub fn parse_status(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| l.split_once(" = "))
        .map(|(k, v)| (k.trim().into(), v.trim().into()))
        .collect()
}

/// Seconds since the file was written, if it says.
pub fn age(st: &BTreeMap<String, String>) -> Option<u64> {
    let written: u64 = st.get("updated_unix")?.parse().ok()?;
    Some(unix(SystemTime::now()).saturating_sub(written))
}

pub fn status(args: &[String]) -> Result<(), String> {
    let (cfg, [as_json]) = parse_switches(args, ["--json"])?;
    if as_json {
        let st = read_status(&cfg.status_path);
        let out = obj()
            .add("name", cfg.name.as_str())
            .add("config", cfg.file.as_path())
            .add("status_path", cfg.status_path.as_path())
            .add("status", st.as_ref().ok().map(json::status_object))
            .add("status_error", st.as_ref().err().cloned())
            .add("status_age_seconds", st.as_ref().ok().and_then(age));
        print!("{}", out.pretty());
        return Ok(());
    }
    #[cfg(windows)]
    if let Some(s) = crate::service::describe(&cfg) {
        println!("service = {s}");
    }
    let st = read_status(&cfg.status_path)?;
    // As it stands in the file: the lines are in an order for people.
    let text = std::fs::read_to_string(&cfg.status_path).unwrap_or_default();
    for line in text.lines().filter(|l| !l.starts_with('#') && !is_raw(l)) {
        println!("{line}");
    }
    if st.get("state").is_some_and(|s| s == "stopped") {
        return Ok(());
    }
    match age(&st) {
        Some(a) if a > 5 => {
            println!("(this was written {a} s ago and not since: serve is not running, or is stuck)")
        }
        None => println!("(the file does not say when it was written)"),
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cachedisk_engine::LogStats;

    #[test]
    fn dates() {
        assert_eq!(fmt_time(UNIX_EPOCH), "1970-01-01 00:00:00 UTC");
        let t = UNIX_EPOCH + Duration::from_secs(1_796_999_612);
        assert_eq!(fmt_time(t), "2026-12-11 14:33:32 UTC");
        assert_eq!(fmt_time(UNIX_EPOCH + Duration::from_secs(951_782_400)), "2000-02-29 00:00:00 UTC");
        assert_eq!(fmt_log_time(UNIX_EPOCH + Duration::from_millis(4_102_444_799_999)), "2099-12-31 23:59:59.999Z");
    }

    fn cfg(dir: &Path) -> Config {
        Config::parse("nas_path = n\ncache_path = c\nname = t\n", &dir.join("t.conf")).unwrap()
    }

    #[test]
    fn says_what_a_backend_calls_its_volume() {
        let dir = std::env::temp_dir().join(format!("cachedisk-status-words-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let text = "backend = disk\ndisk_partition = 3f0e9c1a-5b2d-4c8e-9f7a-1b2c3d4e5f60\ncache_path = c\nname = t\n";
        let c = Config::parse(text, &dir.join("t.conf")).unwrap();
        let mut s = StatusFile::new(&c);
        s.set_state(State::WaitingForNas, None);
        let st = read_status(&c.status_path).unwrap();
        assert_eq!(st["state"], "waiting for the disk partition");
        assert_eq!((st["noun"].as_str(), st["place"].as_str()), ("disk partition", "disk"));
        assert_eq!(st["volume_about"], "3F0E9C1A-5B2D-4C8E-9F7A-1B2C3D4E5F60");
        assert_eq!(st["disk_partition"], "3F0E9C1A-5B2D-4C8E-9F7A-1B2C3D4E5F60");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_and_reads_back() {
        let dir = std::env::temp_dir().join(format!("cachedisk-status-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let c = cfg(&dir);
        let mut s = StatusFile::new(&c);
        let st = read_status(&c.status_path).unwrap();
        assert_eq!(st["state"], "starting");
        assert_eq!(st["pid"], std::process::id().to_string());
        assert!(age(&st).unwrap() <= 1);
        // The volume, and the words the app uses for it.
        assert_eq!((st["backend"].as_str(), st["noun"].as_str(), st["place"].as_str()), ("file", "NAS volume", "NAS"));
        assert_eq!(st["volume_about"], st["volume"]);

        let link = LinkStatus {
            state: LinkState::Down,
            duration: Duration::from_secs(12),
            reason: "timed out".into(),
            outages: 3,
            abandoned: 0,
            timeouts: 1,
            connection_checks: 0,
            connection_check_time: Duration::ZERO,
        };
        let mut stats = Stats {
            log: LogStats { size: 4 << 30, used: 1 << 30, unsent: 512 << 20, ..LogStats::default() },
            ..Stats::default()
        };
        s.set_drive("logged in, disk 5");
        s.set_state(State::Detaching, Some((&stats, &link)));
        // The rates are measured from the first tick.
        s.tick(&stats, &link);
        std::thread::sleep(Duration::from_millis(20));
        stats.wb_bytes = 100 << 20;
        stats.read_bytes = 10 << 20;
        stats.hit_bytes = 9 << 20;
        std::thread::sleep(Duration::from_millis(50));
        s.stop_refused("powershell.exe (process 42) has the drive open");
        s.tick(&stats, &link);
        let st = read_status(&c.status_path).unwrap();
        assert_eq!(st["state"], "detaching");
        assert_eq!(st["drive"], "logged in, disk 5");
        assert_eq!(st["nas"], "down for 12 s (timed out)");
        assert_eq!(st["log_used_bytes"], (1u64 << 30).to_string());
        assert!(st["log"].starts_with("1024.0 MiB of 4096.0 MiB used (25.0%)"), "{}", st["log"]);
        assert_eq!(st["detach_left_bytes"], (1u64 << 30).to_string());
        assert!(st["stop_refused"].ends_with("powershell.exe (process 42) has the drive open"));
        let refused: u64 = st["stop_refused_unix_ms"].parse().unwrap();
        assert!(refused.abs_diff(unix_ms(SystemTime::now())) < 5_000);
        assert!(!st.contains_key("detached"));
        assert!(st["writeback"].ends_with("100.0 MiB in all"), "{}", st["writeback"]);
        assert!(st["reads"].starts_with("90.0% from the SSD"), "{}", st["reads"]);

        note_problem("   12.345 WARN  the NAS did not answer\nin time");
        s.set_error("cannot attach");
        s.set_detached();
        s.set_state(State::Stopped, None);
        let st = read_status(&c.status_path).unwrap();
        assert_eq!(st["state"], "stopped");
        assert!(st["detached"].ends_with("the volume is released"));
        assert!(st["detached_unix_ms"].parse::<u64>().unwrap() >= refused);
        assert!(is_raw("detached_unix_ms = 5") && is_raw("log_used_bytes = 0") && is_raw("updated_unix = 1"));
        assert!(!is_raw("detached = x") && !is_raw("drive = logged in, disk 5"));
        assert!(is_raw("prefetch_state = done") && !is_raw("prefetch = done: Some Game, 1.0 GiB fetched"));
        assert!(st["last_problem"].ends_with("WARN  the NAS did not answer in time"), "{}", st["last_problem"]);
        assert_eq!(st["error"], "cannot attach");
        assert!(!st.contains_key("log"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
