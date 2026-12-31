//! `cachedisk prefetch`: loads folders and files of a served drive into its
//! SSD cache ahead of use, so that a game, say, starts and loads at SSD
//! speed the first time.
//!
//! The command runs as the user. It walks the paths (without following
//! links), finds where each file's data lies on the drive's disk (see
//! [`crate::fsmap`]), and hands the ranges to the drive's serve or service
//! over its control channel (see [`crate::control`]), which fetches the
//! missing blocks from the NAS in the background, in disk order, at the
//! NAS's lowest priority, and keeps them in the cache's main queue. Files
//! whose blocks cannot be found are read through the file system while the
//! serve keeps what those reads bring in.
//!
//! Without `--background` it shows progress until the job is done; Ctrl+C
//! cancels the job.

use crate::config::Config;
use crate::control::{self, decode, duration, encode, field, human, num, Client};
use crate::fsmap::{volume_of, Mapped, Volume};
use crate::shutdown;
use crate::value;
use cachedisk_engine::align::AlignedBuf;
use std::fmt::Display;
use std::fs::{self, File, Metadata};
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const HELP: &str = "\
Usage: cachedisk prefetch PATH... [options]
       cachedisk prefetch --game NAME [options]
       cachedisk prefetch --status | --cancel JOB|all [-c FILE | --drive NAME]

Loads folders and files of a served drive into its SSD cache, so that they
are read at SSD speed the first time. The drive's serve or service fetches
what is missing from the NAS in the background, at the NAS's lowest
priority, and keeps it in the cache like data that is used often. Ctrl+C
cancels.

Options:
  -c, --config FILE   The drive's configuration (without it the drive is
                      found from the paths: on Windows, and on Linux for
                      drives set up in /etc/cachedisk)
  --drive NAME        The installed drive of this name
  --game NAME         A Steam game on the drive (its name, part of it, or
                      its Steam app id; see cachedisk games): its folder,
                      workshop items, shader cache and Proton prefix
  --files-from FILE   Also prefetch the paths listed in FILE, one per line
                      (- reads them from the standard input)
  --label TEXT        What to call the job (default: the first path)
  --plan              Only show what would be fetched
  --background        Return once the job is queued (files that must be
                      read through the file system are read first)
  --parallel N        NAS reads in flight at once, 1 to 8 (default 4)
  --threads N         Files read at once for files read through the file
                      system (default 4)
  --json              Print the plan, progress and result as JSON lines
  --status            Show the prefetch jobs of the drives being served
  --cancel JOB|all    Cancel a job, or every job
";

#[derive(Default)]
struct Opts {
    paths: Vec<PathBuf>,
    drive: Option<String>,
    label: Option<String>,
    plan: bool,
    background: bool,
    /// 0: the serve's default.
    parallel: u32,
    threads: usize,
    json: bool,
}

pub fn prefetch(args: &[String]) -> Result<(), String> {
    let mut o = Opts { threads: 4, ..Opts::default() };
    let (mut config, mut games) = (None, Vec::new());
    let (mut status, mut cancel) = (false, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-c" | "--config" => config = Some(Path::new(value(&mut it, a)?)),
            "--drive" => o.drive = Some(value(&mut it, a)?.into()),
            "--game" => games.push(value(&mut it, a)?.to_string()),
            "--files-from" => o.paths.extend(read_list(value(&mut it, a)?)?),
            "--label" => o.label = Some(value(&mut it, a)?.into()),
            "--plan" => o.plan = true,
            "--background" => o.background = true,
            "--parallel" => o.parallel = up_to(8, a, value(&mut it, a)?)?,
            "--threads" => o.threads = up_to(64, a, value(&mut it, a)?)?,
            "--json" => o.json = true,
            "--status" => status = true,
            "--cancel" => cancel = Some(value(&mut it, a)?),
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(());
            }
            _ if a.starts_with('-') && a.len() > 1 => return Err(format!("unknown option {a:?}\n\n{HELP}")),
            _ => o.paths.push(a.into()),
        }
    }
    let cfg = config.map(Config::load).transpose()?;
    let (cfg, drive) = (cfg.as_ref(), o.drive.as_deref());
    if status {
        return show_jobs(cfg, drive, o.json);
    }
    if let Some(which) = cancel {
        return cancel_jobs(cfg, drive, which);
    }
    if !games.is_empty() {
        let found = crate::games::find_games(cfg, drive, &games)?;
        o.paths.extend(found.iter().flat_map(|g| g.folders.iter().cloned()));
        if let (None, [first, rest @ ..]) = (&o.label, &found[..]) {
            o.label = Some(and_more(&first.name, rest.len()));
        }
    }
    if o.paths.is_empty() {
        return Err(format!("prefetch needs a folder, file or game\n\n{HELP}"));
    }
    run(&o, cfg)
}

fn up_to<T>(max: T, option: &str, v: &str) -> Result<T, String>
where
    T: std::str::FromStr + PartialOrd + From<u8> + Display,
{
    let n = v.parse().map_err(|_| format!("{option} needs a number"))?;
    if n < T::from(1) || n > max {
        return Err(format!("{option} must be 1 to {max}"));
    }
    Ok(n)
}

fn and_more(first: &str, others: usize) -> String {
    match others {
        0 => first.into(),
        n => format!("{first} and {n} more"),
    }
}

/// The paths a file (`-`: standard input) lists, one per line.
fn read_list(file: &str) -> Result<Vec<PathBuf>, String> {
    let text = if file == "-" {
        let lines: io::Result<Vec<String>> = io::stdin().lock().lines().collect();
        lines.map_err(|e| format!("reading the paths: {e}"))?.join("\n")
    } else {
        fs::read_to_string(file).map_err(|e| format!("cannot read {file}: {e}"))?
    };
    let lines = text.lines().map(|l| l.trim_end_matches('\r'));
    Ok(lines.filter(|l| !l.trim().is_empty()).map(PathBuf::from).collect())
}

/// A number in a line from the serve; 0 if it is missing.
fn count_in(line: &str, key: &str) -> u64 {
    num(line, key).unwrap_or(0)
}

fn text_in(line: &str, key: &str) -> String {
    field(line, key).map(decode).unwrap_or_default()
}

/// Of a job: the bytes it is through with.
fn done_of(line: &str) -> u64 {
    ["fetched", "skipped", "missed"].map(|key| count_in(line, key)).iter().sum()
}

/// Connects to the channel of the configuration's drive, or else of the served drive called `drive`, or
/// whose disk has `serial`, or the only one. Gives the channel's name too.
pub(crate) fn connect(
    cfg: Option<&Config>,
    drive: Option<&str>,
    serial: Option<&str>,
) -> Result<(String, Client), String> {
    let check_disk = |name: &str, c: &Client| match (serial, field(&c.hello, "serial").map(decode)) {
        (Some(want), Some(got)) if want != got => {
            Err(format!("the paths are not on the drive {name} (its disk is {got}, theirs {want})"))
        }
        _ => Ok(()),
    };
    if let Some(cfg) = cfg {
        let channel = control::channel_name(cfg);
        let c = control::connect(&channel)?;
        check_disk(&cfg.name, &c)?;
        return Ok((channel, c));
    }
    let channels = control::list_channels();
    if channels.is_empty() {
        return Err(if cfg!(windows) {
            "no drive is being served (or this cachedisk is older than the one serving it)".into()
        } else {
            "no drive's control channel was found: name the drive with -c FILE".into()
        });
    }
    let several = channels.len() > 1;
    let (mut others, mut last_err) = (Vec::new(), None);
    for channel in channels {
        let c = match control::connect(&channel) {
            Ok(c) => c,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };
        let name = text_in(&c.hello, "name");
        let found = match (drive, serial) {
            (Some(want), _) => want == name,
            (None, Some(want)) => want == text_in(&c.hello, "serial"),
            (None, None) if several => return Err("several drives are being served: name one with -c FILE".into()),
            (None, None) => true,
        };
        if found {
            check_disk(&name, &c)?;
            return Ok((channel, c));
        }
        others.push(name);
    }
    Err(match (drive, last_err) {
        (Some(want), Some(e)) => format!("the drive {want}'s control channel cannot be reached: {e}"),
        (Some(want), None) => format!("no drive called {want} is being served"),
        (None, Some(e)) if others.is_empty() => e,
        _ => format!("the paths are not on a drive being served (drives being served: {})", others.join(", ")),
    })
}

fn channels(cfg: Option<&Config>, drive: Option<&str>) -> Result<Vec<String>, String> {
    match (cfg, drive) {
        (Some(cfg), _) => Ok(vec![control::channel_name(cfg)]),
        (None, Some(_)) => Ok(vec![connect(None, drive, None)?.0]),
        (None, None) => Ok(control::list_channels()),
    }
}

fn show_jobs(cfg: Option<&Config>, drive: Option<&str>, json: bool) -> Result<(), String> {
    let channels = channels(cfg, drive)?;
    if channels.is_empty() && !json {
        println!("no drive is being served");
    }
    for channel in channels {
        let mut c = control::connect(&channel)?;
        let name = text_in(&c.hello, "name");
        c.send("jobs")?;
        let mut jobs = Vec::new();
        loop {
            let line = c.recv()?;
            if let Some(e) = line.strip_prefix("error ") {
                return Err(decode(e));
            }
            if line.starts_with("ok") {
                break;
            }
            jobs.push(line);
        }
        if jobs.is_empty() && !json {
            println!("{name}: no prefetch jobs");
        }
        for job in &jobs {
            println!("{}", if json { job_json(&name, job) } else { job_text(&name, job) });
        }
    }
    Ok(())
}

fn job_text(drive: &str, job: &str) -> String {
    let rate = match count_in(job, "rate") {
        0 => String::new(),
        rate => format!(", {}/s", human(rate)),
    };
    format!(
        "{drive}: job {} {}: {} ({} of {}{rate}){}",
        count_in(job, "id"),
        field(job, "state").unwrap_or("?"),
        text_in(job, "label"),
        human(done_of(job)),
        human(count_in(job, "total")),
        field(job, "error").map(|e| format!(": {}", decode(e))).unwrap_or_default()
    )
}

fn job_json(drive: &str, job: &str) -> String {
    let e = Event::new("job").text("drive", drive).add("job", count_in(job, "id"));
    let e = e.text("state", &text_in(job, "state")).text("label", &text_in(job, "label"));
    e.amounts(job).add("rate", count_in(job, "rate")).error(job).end()
}

fn cancel_jobs(cfg: Option<&Config>, drive: Option<&str>, which: &str) -> Result<(), String> {
    let request = match which.parse::<u64>() {
        _ if which == "all" => "cancel all".into(),
        Ok(id) => format!("cancel job={id}"),
        Err(_) => return Err(format!("--cancel needs a job number or all, not {which:?}")),
    };
    let mut n = 0;
    for channel in channels(cfg, drive)? {
        n += count_in(&control::connect(&channel)?.ask(&request)?, "cancelled");
    }
    println!("cancelled {}", plural(n, "job"));
    Ok(())
}

/// What [`walk`] found.
#[derive(Default)]
pub(crate) struct Walk {
    /// Of the files' and folders' data on the disk, as byte offsets and lengths.
    pub ranges: Vec<(u64, u64)>,
    /// Files to read through the file system, with their sizes.
    pub read: Vec<(PathBuf, u64)>,
    pub files: u64,
    pub folders: u64,
    /// The files' sizes together.
    pub bytes: u64,
    links: u64,
    /// Folders where other file systems are mounted, which are not entered.
    mounts: u64,
    pub errors: u64,
    first_error: Option<String>,
    /// Device and inode of files with several names, to count them once.
    #[cfg(unix)]
    seen: std::collections::HashSet<(u64, u64)>,
}

impl Walk {
    fn error(&mut self, path: &Path, e: impl Display) {
        self.errors += 1;
        self.first_error.get_or_insert_with(|| format!("{}: {e}", path.display()));
    }

    /// Leaves out pipes, sockets and devices.
    fn file(&mut self, vol: &Volume, path: &Path, m: &Metadata) {
        if !m.is_file() {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if m.nlink() > 1 && !self.seen.insert((m.dev(), m.ino())) {
                return;
            }
        }
        self.files += 1;
        self.bytes += m.len();
        self.map(vol, path, m.len());
    }

    fn map(&mut self, vol: &Volume, path: &Path, size: u64) {
        match vol.map(path, size, &mut self.ranges) {
            Ok(Mapped::Ranges(_)) => {}
            Ok(Mapped::ReadThrough) => self.read.push((path.into(), size)),
            Err(e) => self.error(path, e),
        }
    }

    /// Whether the folder is on the volume.
    #[cfg(unix)]
    fn enters(&mut self, vol: &Volume, dir: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        match fs::symlink_metadata(dir) {
            Ok(m) if m.dev() == vol.dev => return true,
            Ok(_) => self.mounts += 1,
            Err(e) => self.error(dir, e),
        }
        false
    }

    #[cfg(not(unix))]
    fn enters(&mut self, _vol: &Volume, _dir: &Path) -> bool {
        true
    }
}

/// Finds and maps what is under the paths, without following links or leaving the volume. Calls `tick`
/// every half second.
pub(crate) fn walk(vol: &Volume, roots: &[PathBuf], tick: &mut dyn FnMut(&Walk)) -> Walk {
    let mut w = Walk::default();
    let mut last = Instant::now();
    for root in roots {
        let mut dirs = Vec::new();
        match fs::symlink_metadata(root) {
            Ok(m) if m.is_symlink() => w.links += 1,
            Ok(m) if m.is_dir() => dirs.push(root.clone()),
            Ok(m) => w.file(vol, root, &m),
            Err(e) => w.error(root, e),
        }
        while let Some(dir) = dirs.pop() {
            if !w.enters(vol, &dir) {
                continue;
            }
            w.folders += 1;
            w.map(vol, &dir, 0);
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) => {
                    w.error(&dir, e);
                    continue;
                }
            };
            let above = dirs.len();
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        w.error(&dir, e);
                        continue;
                    }
                };
                let path = entry.path();
                match entry.file_type() {
                    Ok(t) if t.is_symlink() => w.links += 1,
                    Ok(t) if t.is_dir() => dirs.push(path),
                    // Asks nothing of pipes, sockets and devices.
                    Ok(t) if !t.is_file() => {}
                    Ok(_) => match entry.metadata() {
                        Ok(m) => w.file(vol, &path, &m),
                        Err(e) => w.error(&path, e),
                    },
                    Err(e) => w.error(&path, e),
                }
                if last.elapsed() >= Duration::from_millis(500) {
                    tick(&w);
                    last = Instant::now();
                }
            }
            dirs[above..].sort_by(|a, b| b.cmp(a));
        }
    }
    w
}

/// Widens ranges to whole units of a disk of `size` bytes, sorts and merges them. If they are too many for
/// one request, it also joins those that are close, by a gap that grows until they are few enough.
pub(crate) fn prepare(mut ranges: Vec<(u64, u64)>, unit: u64, size: u64) -> Vec<(u64, u64)> {
    let unit = unit.max(4096);
    for (off, len) in &mut ranges {
        let end = (*off + *len).div_ceil(unit) * unit;
        *off = *off / unit * unit;
        *len = end.min(size).saturating_sub(*off);
    }
    ranges.sort_unstable();
    let mut ranges = control::merge(ranges);
    let mut gap = 1 << 20;
    while ranges.len() > control::MAX_RANGES {
        ranges.dedup_by(|next, last| {
            let near = next.0 <= last.0 + last.1 + gap;
            if near {
                last.1 = next.0 + next.1 - last.0;
            }
            near
        });
        gap *= 4;
    }
    ranges
}

/// The ranges as the drive takes them, and its answer on how much of them it has.
pub(crate) fn count(c: &mut Client, ranges: Vec<(u64, u64)>) -> Result<(Vec<(u64, u64)>, String), String> {
    let unit = num(&c.hello, "unit").unwrap_or(64 << 10);
    let ranges = prepare(ranges, unit, num(&c.hello, "size").unwrap_or(u64::MAX));
    let answer = c.ask_ranges("count", &ranges)?;
    Ok((ranges, answer))
}

pub(crate) fn json_str(s: &str) -> String {
    let mut out = String::from('"');
    for c in s.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            '\n' => out += "\\n",
            '\r' => out += "\\r",
            '\t' => out += "\\t",
            '\0'..='\x1f' => out += &format!("\\u{:04x}", c as u32),
            _ => out.push(c),
        }
    }
    out + "\""
}

/// A line of `--json` output: an object that starts with its `event`.
pub(crate) struct Event(String);

impl Event {
    pub(crate) fn new(name: &str) -> Event {
        Event(format!("{{\"event\":\"{name}\""))
    }

    /// `v` must be JSON as it prints.
    pub(crate) fn add(mut self, key: &str, v: impl Display) -> Event {
        self.0 += &format!(",\"{key}\":{v}");
        self
    }

    pub(crate) fn text(self, key: &str, v: &str) -> Event {
        self.add(key, json_str(v))
    }

    /// A job's bytes, from the serve's line on it.
    fn amounts(self, job: &str) -> Event {
        ["fetched", "skipped", "missed", "total"].iter().fold(self, |e, key| e.add(key, count_in(job, key)))
    }

    fn error(self, job: &str) -> Event {
        match field(job, "error") {
            Some(e) => self.text("error", &decode(e)),
            None => self,
        }
    }

    pub(crate) fn end(self) -> String {
        self.0 + "}"
    }
}

/// Text for people, or events with `--json`. Progress goes to standard error: on a terminal one line that
/// rewrites itself, elsewhere a line every 10 s.
struct Out {
    json: bool,
    tty: bool,
    last: Option<Instant>,
    /// Of the progress line on the terminal, in characters.
    width: usize,
}

impl Out {
    fn progress(&mut self, line: &str) {
        if self.json {
            return;
        }
        let mut e = io::stderr().lock();
        if self.tty {
            let old = std::mem::replace(&mut self.width, line.chars().count());
            let _ = write!(e, "\r{line}{}", " ".repeat(old.saturating_sub(self.width)));
            let _ = e.flush();
        } else if self.last.map_or(true, |t| t.elapsed() >= Duration::from_secs(10)) {
            let _ = writeln!(e, "{line}");
            self.last = Some(Instant::now());
        }
    }

    fn end_line(&mut self) {
        if self.width > 0 {
            eprintln!();
            self.width = 0;
        }
    }

    fn say(&mut self, line: &str) {
        if !self.json {
            self.end_line();
            println!("{line}");
        }
    }

    fn event(&self, e: Event) {
        if self.json {
            println!("{}", e.end());
        }
    }
}

/// Reads files through the file system with a few threads.
struct Reader {
    shared: Arc<Reading>,
    threads: Vec<thread::JoinHandle<()>>,
}

struct Reading {
    files: Vec<(PathBuf, u64)>,
    next: AtomicUsize,
    /// Bytes read.
    done: AtomicU64,
    stop: AtomicBool,
    /// How many files failed, and why the first did.
    errors: Mutex<(u64, Option<String>)>,
}

impl Reader {
    fn start(files: Vec<(PathBuf, u64)>, threads: usize) -> Reader {
        let n = threads.min(files.len());
        let shared = Arc::new(Reading {
            files,
            next: AtomicUsize::new(0),
            done: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            errors: Mutex::default(),
        });
        let read = |_| {
            let r = shared.clone();
            thread::spawn(move || r.run())
        };
        Reader { threads: (0..n).map(read).collect(), shared }
    }

    fn finished(&self) -> bool {
        self.threads.iter().all(|t| t.is_finished())
    }

    fn done(&self) -> u64 {
        self.shared.done.load(Relaxed)
    }

    fn stop(&self) {
        self.shared.stop.store(true, Relaxed);
    }

    /// Waits for the threads.
    fn finish(&mut self) -> Result<(), String> {
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        match &*self.shared.errors.lock().unwrap_or_else(|e| e.into_inner()) {
            (n, Some(e)) => Err(format!("{} could not be read; the first: {e}", plural(*n, "file"))),
            _ => Ok(()),
        }
    }
}

impl Reading {
    fn run(&self) {
        let mut buf = AlignedBuf::zeroed(1 << 20);
        while !self.stop.load(Relaxed) {
            let Some((path, _)) = self.files.get(self.next.fetch_add(1, Relaxed)) else { break };
            if let Err(e) = read_through(path, &mut buf, &self.done, &self.stop) {
                let mut errors = self.errors.lock().unwrap_or_else(|e| e.into_inner());
                errors.0 += 1;
                errors.1.get_or_insert_with(|| format!("{}: {e}", path.display()));
            }
        }
    }
}

/// Reads a file to its end past the system's file cache, so that the reads reach the drive.
fn read_through(path: &Path, buf: &mut [u8], done: &AtomicU64, stop: &AtomicBool) -> io::Result<()> {
    let mut f = open_uncached(path)?;
    while !stop.load(Relaxed) {
        match f.read(buf)? {
            0 => break,
            n => done.fetch_add(n as u64, Relaxed),
        };
    }
    Ok(())
}

#[cfg(windows)]
fn open_uncached(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    fs::OpenOptions::new().read(true).custom_flags(FILE_FLAG_NO_BUFFERING).open(path)
}

#[cfg(not(windows))]
fn open_uncached(path: &Path) -> io::Result<File> {
    let f = File::open(path)?;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        extern "C" {
            fn posix_fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> i32;
        }
        const POSIX_FADV_DONTNEED: i32 = 4;
        // It drops the file's clean pages from the page cache.
        // SAFETY: an open descriptor.
        unsafe { posix_fadvise(f.as_raw_fd(), 0, 0, POSIX_FADV_DONTNEED) };
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::io::AsRawFd;
        extern "C" {
            fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        }
        const F_NOCACHE: i32 = 48;
        // SAFETY: an open descriptor.
        unsafe { fcntl(f.as_raw_fd(), F_NOCACHE, 1) };
    }
    Ok(f)
}

fn plural(n: u64, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

fn run(o: &Opts, cfg: Option<&Config>) -> Result<(), String> {
    let mut out = Out { json: o.json, tty: io::stderr().is_terminal(), last: None, width: 0 };
    let first = o.paths[0].display();
    let real = |p: &PathBuf| fs::canonicalize(p).map_err(|e| format!("{}: {e}", p.display()));
    let roots = o.paths.iter().map(real).collect::<Result<Vec<_>, _>>()?;
    let vol = volume_of(&roots[0])?;
    for r in &roots[1..] {
        if volume_of(r)?.name != vol.name {
            return Err(format!("{first} and {} are on different volumes", r.display()));
        }
    }
    let serial = vol.serial().map_err(|e| format!("{first} is {e}"))?;
    // Linux can tell which drive a path is on: an unknown disk is not taken to be the only drive's.
    if cfg!(target_os = "linux") && serial.is_none() && cfg.is_none() && o.drive.is_none() {
        return Err(format!(
            "{}: name the drive with -c FILE to prefetch these files anyway",
            vol.unmappable.as_deref().unwrap_or("cannot tell which drive the paths are on")
        ));
    }
    let (channel, mut c) = connect(cfg, o.drive.as_deref(), serial)?;
    if let Some(why) = &vol.unmappable {
        out.say(&format!("note: {why}; the files are read through the file system instead"));
    }
    // The walk's own reads of the file system's records are worth keeping too.
    if !o.plan {
        c.ask("keep on")?;
    }
    out.progress(&format!("looking at {first} ..."));
    let mut w = walk(&vol, &roots, &mut |w| {
        // Each of these is shown, also where progress is a line every 10 s.
        let last = out.last.take();
        out.progress(&format!("looking at files: {}, {}", plural(w.files, "file"), human(w.bytes)));
        out.last = last;
    });
    let (ranges, counted) = count(&mut c, std::mem::take(&mut w.ranges))?;
    let label = o.label.clone().unwrap_or_else(|| {
        let name = o.paths[0].file_name().map_or(first.to_string(), |n| n.to_string_lossy().into());
        and_more(&name, o.paths.len() - 1)
    });
    let on_ssd = count_in(&counted, "on_ssd");
    let read_bytes = w.read.iter().map(|r| r.1).sum();
    out.end_line();
    show_plan(&mut out, &c.hello, &label, &w, &counted, read_bytes)?;
    if o.plan {
        return Ok(());
    }

    shutdown::install(shutdown::Mode::Console);
    let mut job = None;
    if !ranges.is_empty() {
        let request = format!("prefetch label={} parallel={}", encode(&label), o.parallel);
        let a = c.ask_ranges(&request, &ranges)?;
        let (id, total) = (count_in(&a, "job"), count_in(&a, "total"));
        out.event(Event::new("queued").add("job", id).add("total", total));
        job = Some(id);
        if o.background {
            let left = human(total.saturating_sub(on_ssd));
            out.say(&format!("job {id} queued: {left} to fetch; see cachedisk prefetch --status"));
        }
    }
    let mut reader = Reader::start(w.read, o.threads);
    if o.background {
        while read_bytes > 0 && !reader.finished() {
            if shutdown::requested() {
                reader.stop();
                break;
            }
            let done = human(reader.done());
            out.progress(&format!("reading through the file system: {done} of {}", human(read_bytes)));
            thread::sleep(Duration::from_millis(250));
        }
        let read = reader.finish();
        out.end_line();
        shutdown::finished();
        return read;
    }

    let start = Instant::now();
    let (end, cancelled) = follow(&mut out, &mut c, &channel, job, &reader, read_bytes)?;
    let all_read = reader.finish();
    let read = human(reader.done());
    let _ = c.ask("keep off");
    out.end_line();
    shutdown::finished();
    let secs = start.elapsed().as_secs_f64();
    let Some(end) = end else {
        if cancelled {
            return Err("cancelled".into());
        }
        all_read?;
        out.say(&format!("done: read {read} through the file system in {}", duration(secs)));
        return Ok(());
    };
    let error = field(&end, "error").map(decode);
    match field(&end, "state") {
        Some("done") => {}
        Some("cancelled") => return Err(format!("cancelled{}", error.map(|e| format!(" ({e})")).unwrap_or_default())),
        _ => return Err(format!("the prefetch failed{}", error.map(|e| format!(": {e}")).unwrap_or_default())),
    }
    let [fetched, skipped, missed] = ["fetched", "skipped", "missed"].map(|key| count_in(&end, key));
    let mut t = format!("done: {} fetched from the NAS in {}", human(fetched), duration(secs));
    if secs > 0.5 && fetched > 0 {
        t += &format!(" ({}/s)", human((fetched as f64 / secs) as u64));
    }
    if skipped > 0 {
        t += &format!("; {} was on the SSD already", human(skipped));
    }
    if read_bytes > 0 {
        t += &format!("; {read} read through the file system");
    }
    out.say(&t);
    if missed > 0 {
        out.say(&format!(
            "{} could not be fetched (written meanwhile, the NAS failed, or no room); run again to retry",
            human(missed)
        ));
    }
    all_read
}

/// `hello` is the drive's greeting and `counted` its answer on the ranges. Fails if the cache is too small.
fn show_plan(out: &mut Out, hello: &str, label: &str, w: &Walk, counted: &str, read_bytes: u64) -> Result<(), String> {
    let drive = text_in(hello, "name");
    let line = num(hello, "line").unwrap_or(256 << 10);
    let [mapped, on_ssd] = ["bytes", "on_ssd"].map(|key| count_in(counted, key));
    let [cache, free, needed] = ["slots", "free_lines", "new_lines"].map(|key| count_in(counted, key) * line);
    let fetch = mapped.saturating_sub(on_ssd);
    let e = Event::new("plan").text("drive", &drive).text("label", label);
    let e = e.add("files", w.files).add("folders", w.folders).add("bytes", w.bytes);
    let e = e.add("on_disk", mapped).add("on_ssd", on_ssd).add("to_fetch", fetch);
    let e = e.add("read_files", w.read.len()).add("read_bytes", read_bytes);
    let e = e.add("cache", cache).add("cache_free", free).add("cache_needed", needed);
    out.event(e.add("links", w.links).add("errors", w.errors));

    let (files, folders) = (plural(w.files, "file"), plural(w.folders, "folder"));
    out.say(&format!("{label} on {drive}: {files} in {folders}, {}", human(w.bytes)));
    if mapped > 0 {
        out.say(&format!("  {} on the SSD already, {} to fetch from the NAS", human(on_ssd), human(fetch)));
    }
    if !w.read.is_empty() {
        out.say(&format!(
            "  {} ({}) to read through the file system: their blocks cannot be found on the disk",
            plural(w.read.len() as u64, "file"),
            human(read_bytes)
        ));
    }
    out.say(&format!(
        "  cache: {}, {} free; this needs {} more of it{}",
        human(cache),
        human(free),
        human(needed),
        if needed > free { " (less often used data makes room)" } else { "" }
    ));
    if w.links > 0 {
        out.say(&format!("  {} not followed", plural(w.links, "link")));
    }
    if w.mounts > 0 {
        out.say(&format!("  {} not entered: other file systems are mounted there", plural(w.mounts, "folder")));
    }
    if let Some(e) = &w.first_error {
        out.say(&format!("  {} could not be looked at; the first: {e}", plural(w.errors, "path")));
    }
    if needed > cache {
        return Err(format!("this needs {} of cache, but the cache holds {}", human(needed), human(cache)));
    }
    Ok(())
}

/// Shows progress until the job and the reader are done, and cancels them on Ctrl+C. Returns the serve's
/// last line on the job, and whether they were cancelled.
fn follow(
    out: &mut Out,
    c: &mut Client,
    channel: &str,
    job: Option<u64>,
    reader: &Reader,
    read_bytes: u64,
) -> Result<(Option<String>, bool), String> {
    // A connection of its own: `c` stays free for a cancel.
    let mut watch = None;
    if let Some(id) = job {
        let w = watch.insert(control::connect(channel)?);
        w.send(&format!("watch job={id}"))?;
    }
    let (mut end, mut cancelled) = (None, false);
    loop {
        if shutdown::requested() && !cancelled {
            cancelled = true;
            reader.stop();
            match job {
                Some(id) => drop(c.ask(&format!("cancel job={id}"))),
                None => break,
            }
        }
        let read = reader.done();
        let reading = if read_bytes > 0 && !reader.finished() {
            format!("; read {} of {} through the file system", human(read), human(read_bytes))
        } else {
            String::new()
        };
        let Some(w) = &mut watch else {
            if reader.finished() {
                break;
            }
            out.progress(&format!("prefetch: the NAS part is done{reading}"));
            thread::sleep(Duration::from_millis(500));
            continue;
        };
        let l = w.recv()?;
        if let Some(e) = l.strip_prefix("error ") {
            return Err(decode(e));
        }
        let state = field(&l, "state").unwrap_or("");
        let event = |name| Event::new(name).add("job", count_in(&l, "job")).text("state", state).amounts(&l);
        if l.starts_with("done ") {
            out.event(event("done").add("seconds", field(&l, "seconds").unwrap_or("0")).error(&l));
            end = Some(l);
            watch = None;
            continue;
        }
        let (done, total, rate) = (done_of(&l), count_in(&l, "total"), count_in(&l, "rate"));
        out.event(event("progress").add("rate", rate).add("read", read).add("read_total", read_bytes));
        let what = match state {
            "queued" => "waiting for the jobs before it".into(),
            "waiting-for-nas" => "waiting for the NAS".into(),
            _ if rate > 0 => {
                let left = duration(total.saturating_sub(done) as f64 / rate as f64);
                format!("{}/s, about {left} left", human(rate))
            }
            _ => "starting".into(),
        };
        let percent = (done * 100).checked_div(total).unwrap_or(100);
        out.progress(&format!("prefetch: {} of {} ({percent}%), {what}{reading}", human(done), human(total)));
    }
    Ok((end, cancelled))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_widened_merged_and_capped() {
        let r = prepare(vec![(70_000, 10), (0, 1), (65_536, 1), (200_000, 100_000), (10_000_000, 5)], 65_536, 1 << 30);
        assert_eq!(r, vec![(0, 131_072), (196_608, 131_072), (9_961_472, 65_536)]);
        // Cut at the end of the disk.
        assert_eq!(prepare(vec![(1 << 20, 100)], 65_536, (1 << 20) + 4096), vec![(1 << 20, 4096)]);
        assert!(prepare(vec![(1 << 20, 100)], 65_536, 1 << 20).is_empty());
        // Too many ranges: neighbors are joined.
        let many: Vec<(u64, u64)> = (0..control::MAX_RANGES as u64 + 10).map(|i| (i * (128 << 10), 4096)).collect();
        let r = prepare(many, 65_536, u64::MAX / 2);
        assert!(r.len() <= control::MAX_RANGES, "{}", r.len());
        assert_eq!(r[0].0, 0);
    }

    #[test]
    fn json_strings_are_escaped() {
        assert_eq!(json_str("a\"b\\c\n\u{1}é"), "\"a\\\"b\\\\c\\n\\u0001é\"");
    }

    #[test]
    fn the_walk_finds_files_folders_and_links() {
        let dir = std::env::temp_dir().join(format!("cachedisk-prefetch-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        std::fs::write(dir.join("one.bin"), vec![1u8; 10_000]).unwrap();
        std::fs::write(dir.join("a/two.bin"), vec![2u8; 5]).unwrap();
        std::fs::write(dir.join("a/b/empty.bin"), b"").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("a"), dir.join("link")).unwrap();
            // A second name for one.bin counts once, and a pipe is left
            // alone (opening it would wait for a writer).
            std::fs::hard_link(dir.join("one.bin"), dir.join("a/one-again.bin")).unwrap();
            assert!(std::process::Command::new("mkfifo").arg(dir.join("a/pipe")).status().unwrap().success());
        }
        for f in ["one.bin", "a/two.bin"] {
            std::fs::OpenOptions::new().write(true).open(dir.join(f)).unwrap().sync_all().unwrap();
        }
        let vol = volume_of(&dir).unwrap();
        let w = walk(&vol, std::slice::from_ref(&dir), &mut |_| {});
        assert_eq!((w.files, w.folders, w.bytes, w.errors, w.mounts), (3, 3, 10_005, 0, 0));
        #[cfg(unix)]
        {
            assert_eq!(w.links, 1);
            if vol.unmappable.is_some() {
                // Files with data are read through.
                assert_eq!(w.read.len(), 2, "{:?}", w.read);
            } else {
                // Mapped (on Linux, on ext4 or XFS): only a tiny file kept
                // inside its inode may be read through.
                assert!(w.read.iter().all(|r| r.1 < 4096), "{:?}", w.read);
                let mapped: u64 = w.ranges.iter().map(|r| r.1).sum();
                assert!(mapped >= 10_000, "{mapped} bytes mapped");
            }
            let done = AtomicU64::new(0);
            let mut buf = vec![0u8; 4096];
            read_through(&dir.join("one.bin"), &mut buf, &done, &AtomicBool::new(false)).unwrap();
            assert_eq!(done.load(Relaxed), 10_000);
        }
        let w = walk(&vol, &[dir.join("missing")], &mut |_| {});
        assert_eq!(w.errors, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
