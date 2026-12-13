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
use crate::control::{self, decode, encode, field, num, Client};
use crate::fsmap::{volume_of, Disk, Mapped, Volume};
use crate::shutdown;
use crate::value;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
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

struct Opts {
    paths: Vec<PathBuf>,
    config: Option<PathBuf>,
    drive: Option<String>,
    games: Vec<String>,
    label: Option<String>,
    plan: bool,
    background: bool,
    parallel: u32,
    threads: usize,
    json: bool,
}

pub fn prefetch(args: &[String]) -> Result<(), String> {
    let mut o = Opts {
        paths: Vec::new(),
        config: None,
        drive: None,
        games: Vec::new(),
        label: None,
        plan: false,
        background: false,
        parallel: 0,
        threads: 4,
        json: false,
    };
    let mut status = false;
    let mut cancel = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-c" | "--config" => o.config = Some(PathBuf::from(value(&mut it, a)?)),
            "--drive" => o.drive = Some(value(&mut it, a)?.to_string()),
            "--game" => o.games.push(value(&mut it, a)?.to_string()),
            "--files-from" => {
                let f = value(&mut it, a)?;
                o.paths.extend(read_list(f)?);
            }
            "--label" => o.label = Some(value(&mut it, a)?.to_string()),
            "--plan" => o.plan = true,
            "--background" => o.background = true,
            "--parallel" => {
                o.parallel = value(&mut it, a)?.parse().map_err(|_| format!("{a} needs a number"))?;
                if !(1..=8).contains(&o.parallel) {
                    return Err("--parallel must be 1 to 8".into());
                }
            }
            "--threads" => {
                o.threads = value(&mut it, a)?.parse().map_err(|_| format!("{a} needs a number"))?;
                if !(1..=64).contains(&o.threads) {
                    return Err("--threads must be 1 to 64".into());
                }
            }
            "--json" => o.json = true,
            "--status" => status = true,
            "--cancel" => cancel = Some(value(&mut it, a)?.to_string()),
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(());
            }
            s if s.starts_with('-') && s.len() > 1 => return Err(format!("unknown option {s:?}\n\n{HELP}")),
            s => o.paths.push(PathBuf::from(s)),
        }
    }
    let cfg = match &o.config {
        Some(p) => Some(Config::load(p)?),
        None => None,
    };
    let drive = o.drive.as_deref();
    if status {
        return show_jobs(cfg.as_ref(), drive, o.json);
    }
    if let Some(which) = cancel {
        return cancel_jobs(cfg.as_ref(), drive, &which);
    }
    if !o.games.is_empty() {
        let found = crate::games::find_games(cfg.as_ref(), drive, &o.games)?;
        for g in &found {
            o.paths.extend(g.folders.iter().cloned());
        }
        if o.label.is_none() {
            o.label = Some(match found.as_slice() {
                [one] => one.name.clone(),
                [first, rest @ ..] => format!("{} and {} more", first.name, rest.len()),
                [] => String::new(),
            });
        }
    }
    if o.paths.is_empty() {
        return Err(format!("prefetch needs a folder, file or game\n\n{HELP}"));
    }
    run(&o, cfg.as_ref())
}

/// Paths listed in a file, one per line (`-`: the standard input).
fn read_list(f: &str) -> Result<Vec<PathBuf>, String> {
    let lines: Vec<String> = if f == "-" {
        std::io::stdin().lock().lines().collect::<Result<_, _>>().map_err(|e| format!("reading the paths: {e}"))?
    } else {
        std::fs::read_to_string(f).map_err(|e| format!("cannot read {f}: {e}"))?.lines().map(String::from).collect()
    };
    Ok(lines.iter().map(|l| l.trim_end_matches('\r')).filter(|l| !l.trim().is_empty()).map(PathBuf::from).collect())
}

/// Connects to the drive's channel: the configuration's, or (without one)
/// the drive called `drive`, or the drive whose disk has `serial`, or the
/// only drive being served.
pub(crate) fn connect(
    cfg: Option<&Config>,
    drive: Option<&str>,
    serial: Option<&str>,
) -> Result<(String, Client), String> {
    if let Some(cfg) = cfg {
        let name = control::channel_name(cfg);
        let c = control::connect(&name)?;
        if let (Some(want), Some(got)) = (serial, field(&c.hello, "serial").map(decode)) {
            if want != got {
                return Err(format!("the paths are not on the drive {} (its disk is {got}, theirs {want})", cfg.name));
            }
        }
        return Ok((name, c));
    }
    let channels = control::list_channels();
    if channels.is_empty() {
        return Err(if cfg!(windows) {
            "no drive is being served (or this cachedisk is older than the one serving it)".into()
        } else {
            "no drive's control channel was found: name the drive with -c FILE".into()
        });
    }
    if let Some(want) = drive {
        let mut last_err = None;
        for ch in &channels {
            match control::connect(ch) {
                Ok(c) if field(&c.hello, "name").map(decode).as_deref() == Some(want) => {
                    if let (Some(s), Some(got)) = (serial, field(&c.hello, "serial").map(decode)) {
                        if s != got {
                            return Err(format!(
                                "the paths are not on the drive {want} (its disk is {got}, theirs {s})"
                            ));
                        }
                    }
                    return Ok((ch.clone(), c));
                }
                Ok(_) => {}
                Err(e) => last_err = Some(e),
            }
        }
        return Err(match last_err {
            Some(e) => format!("the drive {want}'s control channel cannot be reached: {e}"),
            None => format!("no drive called {want} is being served"),
        });
    }
    let mut seen = Vec::new();
    let mut last_err = None;
    for ch in &channels {
        match control::connect(ch) {
            Ok(c) => {
                let s = field(&c.hello, "serial").map(decode).unwrap_or_default();
                if serial.map_or(true, |w| w == s) {
                    if serial.is_none() && channels.len() > 1 {
                        return Err("several drives are being served: name one with -c FILE".into());
                    }
                    return Ok((ch.clone(), c));
                }
                seen.push(field(&c.hello, "name").map(decode).unwrap_or_default());
            }
            Err(e) => last_err = Some(e),
        }
    }
    match (last_err, seen.is_empty()) {
        (Some(e), true) => Err(e),
        _ => Err(format!(
            "the paths are not on a drive being served (drives being served: {})",
            if seen.is_empty() { "none".to_string() } else { seen.join(", ") }
        )),
    }
}

/// Every channel to look at for --status and --cancel.
fn all_channels(cfg: Option<&Config>, drive: Option<&str>) -> Result<Vec<String>, String> {
    Ok(match (cfg, drive) {
        (Some(cfg), _) => vec![control::channel_name(cfg)],
        (None, Some(name)) => vec![connect(None, Some(name), None)?.0],
        (None, None) => control::list_channels(),
    })
}

fn show_jobs(cfg: Option<&Config>, drive: Option<&str>, json: bool) -> Result<(), String> {
    let channels = all_channels(cfg, drive)?;
    if channels.is_empty() && !json {
        println!("no drive is being served");
    }
    for ch in channels {
        let mut c = control::connect(&ch)?;
        let name = field(&c.hello, "name").map(decode).unwrap_or_default();
        c.send("jobs")?;
        let mut lines = Vec::new();
        loop {
            let l = c.recv()?;
            if l.starts_with("ok") {
                break;
            }
            if let Some(e) = l.strip_prefix("error ") {
                return Err(decode(e));
            }
            lines.push(l);
        }
        if json {
            for l in &lines {
                println!("{}", job_json(&name, l));
            }
            continue;
        }
        if lines.is_empty() {
            println!("{name}: no prefetch jobs");
        }
        for l in &lines {
            let (done, total) = (done_of(l), num(l, "total").unwrap_or(0));
            let mut t = format!(
                "{name}: job {} {}: {} ({} of {}",
                num(l, "id").unwrap_or(0),
                field(l, "state").unwrap_or("?"),
                field(l, "label").map(decode).unwrap_or_default(),
                control::human(done),
                control::human(total)
            );
            if let Some(r) = num(l, "rate").filter(|&r| r > 0) {
                t += &format!(", {}/s", control::human(r));
            }
            t.push(')');
            if let Some(e) = field(l, "error") {
                t += &format!(": {}", decode(e));
            }
            println!("{t}");
        }
    }
    Ok(())
}

fn done_of(l: &str) -> u64 {
    num(l, "fetched").unwrap_or(0) + num(l, "skipped").unwrap_or(0) + num(l, "missed").unwrap_or(0)
}

fn cancel_jobs(cfg: Option<&Config>, drive: Option<&str>, which: &str) -> Result<(), String> {
    let req = if which == "all" {
        "cancel all".to_string()
    } else {
        let id: u64 = which.parse().map_err(|_| format!("--cancel needs a job number or all, not {which:?}"))?;
        format!("cancel job={id}")
    };
    let mut n = 0;
    for ch in all_channels(cfg, drive)? {
        let mut c = control::connect(&ch)?;
        n += num(&c.ask(&req)?, "cancelled").unwrap_or(0);
    }
    println!("cancelled {n} job{}", if n == 1 { "" } else { "s" });
    Ok(())
}

/// What the walk found.
#[derive(Default)]
pub(crate) struct Walk {
    /// Disk ranges of the files' and folders' data.
    pub ranges: Vec<(u64, u64)>,
    /// Files to read through the file system, with their sizes.
    pub read: Vec<(PathBuf, u64)>,
    pub files: u64,
    pub folders: u64,
    /// The files' sizes.
    pub bytes: u64,
    links: u64,
    /// Folders on other file systems, not entered.
    mounts: u64,
    pub errors: u64,
    first_error: Option<String>,
    /// Files with more than one name, by (device, inode): counted once.
    #[cfg(unix)]
    seen: std::collections::HashSet<(u64, u64)>,
}

impl Walk {
    fn error(&mut self, path: &Path, e: impl std::fmt::Display) {
        self.errors += 1;
        if self.first_error.is_none() {
            self.first_error = Some(format!("{}: {e}", path.display()));
        }
    }

    fn file(&mut self, vol: &Volume, path: &Path, m: &std::fs::Metadata) {
        // Not pipes, sockets or devices.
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
        let size = m.len();
        self.files += 1;
        self.bytes += size;
        match vol.map(path, size, &mut self.ranges) {
            Ok(Mapped::ReadThrough) => self.read.push((path.to_path_buf(), size)),
            Ok(Mapped::Ranges(_)) => {}
            Err(e) => self.error(path, e),
        }
    }

    fn folder(&mut self, vol: &Volume, path: &Path) {
        self.folders += 1;
        if let Err(e) = vol.map(path, 0, &mut self.ranges) {
            self.error(path, e);
        }
    }
}

/// Walks the paths without following links or entering other file
/// systems, mapping what it finds.
pub(crate) fn walk(vol: &Volume, roots: &[PathBuf], tick: &mut dyn FnMut(&Walk)) -> Walk {
    let mut w = Walk::default();
    let mut last = Instant::now();
    let mut stack: Vec<PathBuf> = Vec::new();
    for root in roots {
        match std::fs::symlink_metadata(root) {
            Ok(m) if m.file_type().is_symlink() => w.links += 1,
            Ok(m) if m.is_dir() => stack.push(root.clone()),
            Ok(m) => w.file(vol, root, &m),
            Err(e) => w.error(root, e),
        }
        while let Some(dir) = stack.pop() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                match std::fs::symlink_metadata(&dir) {
                    Ok(m) if m.dev() != vol.dev => {
                        w.mounts += 1;
                        continue;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        w.error(&dir, e);
                        continue;
                    }
                }
            }
            w.folder(vol, &dir);
            let entries = match std::fs::read_dir(&dir) {
                Ok(d) => d,
                Err(e) => {
                    w.error(&dir, e);
                    continue;
                }
            };
            let mut subdirs = Vec::new();
            for e in entries {
                let e = match e {
                    Ok(e) => e,
                    Err(e) => {
                        w.error(&dir, e);
                        continue;
                    }
                };
                let path = e.path();
                match e.file_type() {
                    Ok(t) if t.is_symlink() => w.links += 1,
                    Ok(t) if t.is_dir() => subdirs.push(path),
                    Ok(t) if t.is_file() => match e.metadata() {
                        Ok(m) => w.file(vol, &path, &m),
                        Err(err) => w.error(&path, err),
                    },
                    // Pipes, sockets and devices.
                    Ok(_) => {}
                    Err(err) => w.error(&path, err),
                }
                if last.elapsed() >= Duration::from_millis(500) {
                    tick(&w);
                    last = Instant::now();
                }
            }
            subdirs.sort();
            stack.extend(subdirs.into_iter().rev());
        }
    }
    w
}

/// Widens ranges to whole units, sorts and merges them; if there are too
/// many for one request, also joins those less than `gap` apart, with a
/// growing gap.
pub(crate) fn prepare(mut ranges: Vec<(u64, u64)>, unit: u64, size: u64) -> Vec<(u64, u64)> {
    let unit = unit.max(4096);
    for r in ranges.iter_mut() {
        let s = r.0 / unit * unit;
        let e = (r.0 + r.1).div_ceil(unit) * unit;
        *r = (s, e.min(size).saturating_sub(s));
    }
    ranges.retain(|r| r.1 > 0 && r.0 < size);
    ranges.sort_unstable();
    let mut out = control::merge(ranges);
    let mut gap = 1u64 << 20;
    while out.len() > control::MAX_RANGES {
        let mut joined: Vec<(u64, u64)> = Vec::with_capacity(out.len());
        for (off, len) in out {
            match joined.last_mut() {
                Some(last) if off <= last.0 + last.1 + gap => last.1 = off + len - last.0,
                _ => joined.push((off, len)),
            }
        }
        out = joined;
        gap *= 4;
    }
    out
}

/// A string as a JSON string.
pub(crate) fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out += "\\\"",
            '\\' => out += "\\\\",
            '\n' => out += "\\n",
            '\r' => out += "\\r",
            '\t' => out += "\\t",
            c if (c as u32) < 0x20 => out += &format!("\\u{:04x}", c as u32),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn job_json(drive: &str, l: &str) -> String {
    format!(
        "{{\"event\":\"job\",\"drive\":{},\"job\":{},\"state\":{},\"label\":{},\"fetched\":{},\"skipped\":{},\
         \"missed\":{},\"total\":{},\"rate\":{}{}}}",
        json_str(drive),
        num(l, "id").unwrap_or(0),
        json_str(field(l, "state").unwrap_or("")),
        json_str(&field(l, "label").map(decode).unwrap_or_default()),
        num(l, "fetched").unwrap_or(0),
        num(l, "skipped").unwrap_or(0),
        num(l, "missed").unwrap_or(0),
        num(l, "total").unwrap_or(0),
        num(l, "rate").unwrap_or(0),
        field(l, "error").map_or(String::new(), |e| format!(",\"error\":{}", json_str(&decode(e))))
    )
}

/// Prints progress on one line that rewrites itself on a terminal, and
/// every 10 s otherwise; nothing in JSON mode.
struct Out {
    json: bool,
    tty: bool,
    last: Option<Instant>,
    width: usize,
}

impl Out {
    fn progress(&mut self, line: &str) {
        if self.json {
            return;
        }
        let mut e = std::io::stderr().lock();
        if self.tty {
            let pad = self.width.saturating_sub(line.chars().count());
            let _ = write!(e, "\r{line}{}", " ".repeat(pad));
            self.width = line.chars().count();
            let _ = e.flush();
        } else if self.last.map_or(true, |t| t.elapsed() >= Duration::from_secs(10)) {
            let _ = writeln!(e, "{line}");
            self.last = Some(Instant::now());
        }
    }

    /// Ends a progress line before other output.
    fn end_line(&mut self) {
        if !self.json && self.tty && self.width > 0 {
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

    fn event(&self, json: String) {
        if self.json {
            println!("{json}");
        }
    }
}

/// Files read through the file system by a few threads.
struct Reader {
    done: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    errors: Arc<Mutex<(u64, Option<String>)>>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Reader {
    fn start(files: Vec<(PathBuf, u64)>, threads: usize) -> Reader {
        let files = Arc::new(files);
        let next = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let errors = Arc::new(Mutex::new((0u64, None::<String>)));
        let n = threads.min(files.len());
        let threads = (0..n)
            .map(|_| {
                let (files, next, done, stop, errors) =
                    (files.clone(), next.clone(), done.clone(), stop.clone(), errors.clone());
                std::thread::spawn(move || {
                    let mut buf = cachedisk_engine::align::AlignedBuf::zeroed(1 << 20);
                    while !stop.load(Relaxed) {
                        let i = next.fetch_add(1, Relaxed);
                        let Some((path, _)) = files.get(i) else { break };
                        if let Err(e) = read_through(path, &mut buf, &done, &stop) {
                            let mut g = errors.lock().unwrap_or_else(|e| e.into_inner());
                            g.0 += 1;
                            if g.1.is_none() {
                                g.1 = Some(format!("{}: {e}", path.display()));
                            }
                        }
                    }
                })
            })
            .collect();
        Reader { done, stop, errors, threads }
    }

    fn finished(&self) -> bool {
        self.threads.iter().all(|t| t.is_finished())
    }

    fn finish(self) -> (u64, Option<String>) {
        for t in self.threads {
            let _ = t.join();
        }
        let g = self.errors.lock().unwrap_or_else(|e| e.into_inner());
        (g.0, g.1.clone())
    }
}

/// Reads a file to its end past the system's file cache, so that the
/// reads reach the drive (and its cache keeps what they bring in).
fn read_through(path: &Path, buf: &mut [u8], done: &AtomicU64, stop: &AtomicBool) -> std::io::Result<()> {
    use std::io::Read;
    let mut f = open_uncached(path)?;
    loop {
        if stop.load(Relaxed) {
            return Ok(());
        }
        let n = f.read(buf)?;
        if n == 0 {
            return Ok(());
        }
        done.fetch_add(n as u64, Relaxed);
    }
}

#[cfg(windows)]
fn open_uncached(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    std::fs::OpenOptions::new().read(true).custom_flags(FILE_FLAG_NO_BUFFERING).open(path)
}

#[cfg(target_os = "linux")]
fn open_uncached(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn posix_fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> i32;
    }
    const POSIX_FADV_DONTNEED: i32 = 4;
    let f = std::fs::File::open(path)?;
    // Drops the file's clean pages from the page cache, so the reads that
    // follow reach the drive.
    // SAFETY: an open descriptor.
    unsafe { posix_fadvise(f.as_raw_fd(), 0, 0, POSIX_FADV_DONTNEED) };
    Ok(f)
}

#[cfg(target_os = "macos")]
fn open_uncached(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }
    const F_NOCACHE: i32 = 48;
    let f = std::fs::File::open(path)?;
    // SAFETY: an open descriptor.
    unsafe { fcntl(f.as_raw_fd(), F_NOCACHE, 1) };
    Ok(f)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn open_uncached(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn run(o: &Opts, cfg: Option<&Config>) -> Result<(), String> {
    let mut out = Out { json: o.json, tty: std::io::stderr().is_terminal(), last: None, width: 0 };
    let roots: Vec<PathBuf> = o
        .paths
        .iter()
        .map(|p| std::fs::canonicalize(p).map_err(|e| format!("{}: {e}", p.display())))
        .collect::<Result<_, _>>()?;
    let vol = volume_of(&roots[0])?;
    for r in &roots[1..] {
        let v = volume_of(r)?;
        if v.name != vol.name {
            return Err(format!("{} and {} are on different volumes", o.paths[0].display(), r.display()));
        }
    }
    let serial = match &vol.disk {
        Disk::Serial(s) => Some(s.as_str()),
        Disk::Other(what) => {
            return Err(format!("{} is on {what}, not on a drive cachedisk serves", o.paths[0].display()));
        }
        Disk::Unknown => None,
    };
    // On Linux a drive is found from the path whenever the path is on one:
    // without -c or --drive, an unknown disk is not taken to be the only
    // drive served.
    if serial.is_none() && cfg.is_none() && o.drive.is_none() && cfg!(target_os = "linux") {
        return Err(format!(
            "{}: name the drive with -c FILE to prefetch these files anyway",
            vol.unmappable.as_deref().unwrap_or("cannot tell which drive the paths are on")
        ));
    }
    let (_, mut c) = connect(cfg, o.drive.as_deref(), serial)?;
    let drive = field(&c.hello, "name").map(decode).unwrap_or_default();
    let unit = num(&c.hello, "unit").unwrap_or(64 << 10);
    let size = num(&c.hello, "size").unwrap_or(u64::MAX);
    let line = num(&c.hello, "line").unwrap_or(256 << 10);
    if let Some(why) = &vol.unmappable {
        out.say(&format!("note: {why}; the files are read through the file system instead"));
    }

    // While the walk reads the file system's records, and while files are
    // read through, the serve keeps what those reads bring in.
    if !o.plan {
        c.ask("keep on")?;
    }
    out.progress(&format!("looking at {} ...", o.paths[0].display()));
    let w = walk(&vol, &roots, &mut |w| {
        let mut p = Out { json: o.json, tty: out.tty, last: None, width: out.width };
        p.progress(&format!("looking at files: {}, {}", plural(w.files, "file", "files"), control::human(w.bytes)));
        out.width = p.width;
    });
    let ranges = prepare(w.ranges.clone(), unit, size);
    let count = c.ask_ranges("count", &ranges)?;
    let (on_ssd, mapped) = (num(&count, "on_ssd").unwrap_or(0), num(&count, "bytes").unwrap_or(0));
    let (new_lines, free_lines, slots) = (
        num(&count, "new_lines").unwrap_or(0),
        num(&count, "free_lines").unwrap_or(0),
        num(&count, "slots").unwrap_or(0),
    );
    let read_bytes: u64 = w.read.iter().map(|r| r.1).sum();
    let fetch = mapped.saturating_sub(on_ssd);
    let label = o.label.clone().unwrap_or_else(|| {
        let p = &o.paths[0];
        let name = p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned());
        if o.paths.len() > 1 {
            format!("{name} and {} more", o.paths.len() - 1)
        } else {
            name
        }
    });
    out.end_line();
    out.event(format!(
        "{{\"event\":\"plan\",\"drive\":{},\"label\":{},\"files\":{},\"folders\":{},\"bytes\":{},\"on_disk\":{},\
         \"on_ssd\":{},\"to_fetch\":{},\"read_files\":{},\"read_bytes\":{},\"cache\":{},\"cache_free\":{},\
         \"cache_needed\":{},\"links\":{},\"errors\":{}}}",
        json_str(&drive),
        json_str(&label),
        w.files,
        w.folders,
        w.bytes,
        mapped,
        on_ssd,
        fetch,
        w.read.len(),
        read_bytes,
        slots * line,
        free_lines * line,
        new_lines * line,
        w.links,
        w.errors
    ));
    out.say(&format!(
        "{label} on {drive}: {} in {}, {}",
        plural(w.files, "file", "files"),
        plural(w.folders, "folder", "folders"),
        control::human(w.bytes)
    ));
    if mapped > 0 {
        out.say(&format!(
            "  {} on the SSD already, {} to fetch from the NAS",
            control::human(on_ssd),
            control::human(fetch)
        ));
    }
    if !w.read.is_empty() {
        out.say(&format!(
            "  {} ({}) to read through the file system: their blocks cannot be found on the disk",
            plural(w.read.len() as u64, "file", "files"),
            control::human(read_bytes)
        ));
    }
    out.say(&format!(
        "  cache: {}, {} free; this needs {} more of it{}",
        control::human(slots * line),
        control::human(free_lines * line),
        control::human(new_lines * line),
        if new_lines > free_lines { " (less often used data makes room)" } else { "" }
    ));
    if w.links > 0 {
        out.say(&format!("  {} not followed", plural(w.links, "link", "links")));
    }
    if w.mounts > 0 {
        out.say(&format!(
            "  {} not entered: other file systems are mounted there",
            plural(w.mounts, "folder", "folders")
        ));
    }
    if let Some(e) = &w.first_error {
        out.say(&format!("  {} could not be looked at; the first: {e}", plural(w.errors, "path", "paths")));
    }
    if new_lines > slots {
        return Err(format!(
            "this needs {} of cache, but the cache holds {}",
            control::human(new_lines * line),
            control::human(slots * line)
        ));
    }
    if o.plan {
        return Ok(());
    }

    shutdown::install(shutdown::Mode::Console);
    let (job, total) = if ranges.is_empty() {
        (None, 0)
    } else {
        let a = c.ask_ranges(&format!("prefetch label={} parallel={}", encode(&label), o.parallel), &ranges)?;
        let (id, total) = (num(&a, "job").unwrap_or(0), num(&a, "total").unwrap_or(0));
        out.event(format!("{{\"event\":\"queued\",\"job\":{id},\"total\":{total}}}"));
        (Some(id), total)
    };
    let reader = Reader::start(w.read.clone(), o.threads);
    if o.background {
        if let Some(id) = job {
            out.say(&format!(
                "job {id} queued: {} to fetch; see cachedisk prefetch --status",
                control::human(total.saturating_sub(on_ssd))
            ));
        }
        if read_bytes > 0 {
            while !reader.finished() {
                if shutdown::requested() {
                    reader.stop.store(true, Relaxed);
                    break;
                }
                out.progress(&format!(
                    "reading through the file system: {} of {}",
                    control::human(reader.done.load(Relaxed)),
                    control::human(read_bytes)
                ));
                std::thread::sleep(Duration::from_millis(250));
            }
        }
        let (errors, first) = reader.finish();
        out.end_line();
        shutdown::finished();
        if let Some(e) = first {
            return Err(format!("{} could not be read; the first: {e}", plural(errors, "file", "files")));
        }
        return Ok(());
    }

    // Watch the job on a second connection while this one stays free for a
    // cancel.
    let mut watch = match job {
        Some(id) => {
            let mut wc = control::connect(&control_name(cfg, &c)?)?;
            wc.send(&format!("watch job={id}"))?;
            Some(wc)
        }
        None => None,
    };
    let t0 = Instant::now();
    let mut result: Option<String> = None;
    let mut cancelled = false;
    loop {
        if shutdown::requested() && !cancelled {
            cancelled = true;
            reader.stop.store(true, Relaxed);
            if let Some(id) = job {
                let _ = c.ask(&format!("cancel job={id}"));
            }
            if job.is_none() {
                break;
            }
        }
        let read = reader.done.load(Relaxed);
        let reading = if read_bytes > 0 && !reader.finished() {
            format!("; read {} of {} through the file system", control::human(read), control::human(read_bytes))
        } else {
            String::new()
        };
        match watch.as_mut() {
            Some(wc) => {
                let l = wc.recv()?;
                if let Some(e) = l.strip_prefix("error ") {
                    return Err(decode(e));
                }
                let (done, total) = (done_of(&l), num(&l, "total").unwrap_or(0));
                let state = field(&l, "state").unwrap_or("");
                if l.starts_with("done ") {
                    out.event(format!(
                        "{{\"event\":\"done\",\"job\":{},\"state\":{},\"fetched\":{},\"skipped\":{},\"missed\":{},\
                         \"total\":{},\"seconds\":{}{}}}",
                        num(&l, "job").unwrap_or(0),
                        json_str(state),
                        num(&l, "fetched").unwrap_or(0),
                        num(&l, "skipped").unwrap_or(0),
                        num(&l, "missed").unwrap_or(0),
                        total,
                        field(&l, "seconds").unwrap_or("0"),
                        field(&l, "error").map_or(String::new(), |e| format!(",\"error\":{}", json_str(&decode(e))))
                    ));
                    result = Some(l);
                    watch = None;
                    continue;
                }
                out.event(format!(
                    "{{\"event\":\"progress\",\"job\":{},\"state\":{},\"fetched\":{},\"skipped\":{},\"missed\":{},\
                     \"total\":{},\"rate\":{},\"read\":{read},\"read_total\":{read_bytes}}}",
                    num(&l, "job").unwrap_or(0),
                    json_str(state),
                    num(&l, "fetched").unwrap_or(0),
                    num(&l, "skipped").unwrap_or(0),
                    num(&l, "missed").unwrap_or(0),
                    total,
                    num(&l, "rate").unwrap_or(0)
                ));
                let pct = (done * 100).checked_div(total).unwrap_or(100);
                let rate = num(&l, "rate").unwrap_or(0);
                let what = match state {
                    "queued" => "waiting for the jobs before it".to_string(),
                    "waiting-for-nas" => "waiting for the NAS".to_string(),
                    _ if rate > 0 => format!(
                        "{}/s, about {} left",
                        control::human(rate),
                        control::duration(total.saturating_sub(done) as f64 / rate as f64)
                    ),
                    _ => "starting".to_string(),
                };
                out.progress(&format!(
                    "prefetch: {} of {} ({pct}%), {what}{reading}",
                    control::human(done),
                    control::human(total)
                ));
            }
            None => {
                if reader.finished() {
                    break;
                }
                out.progress(&format!("prefetch: the NAS part is done{reading}"));
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
    reader.stop.store(cancelled, Relaxed);
    let read_count = reader.done.clone();
    let (read_errors, first_read_error) = reader.finish();
    let read = read_count.load(Relaxed);
    let _ = c.ask("keep off");
    out.end_line();
    shutdown::finished();
    let secs = t0.elapsed().as_secs_f64();
    let Some(l) = result else {
        if cancelled {
            return Err("cancelled".into());
        }
        if let Some(e) = first_read_error {
            return Err(format!("{} could not be read; the first: {e}", plural(read_errors, "file", "files")));
        }
        out.say(&format!("done: read {} through the file system in {}", control::human(read), control::duration(secs)));
        return Ok(());
    };
    let (fetched, skipped, missed) =
        (num(&l, "fetched").unwrap_or(0), num(&l, "skipped").unwrap_or(0), num(&l, "missed").unwrap_or(0));
    let state = field(&l, "state").unwrap_or("");
    let error = field(&l, "error").map(decode);
    match state {
        "done" => {
            let mut t = format!(
                "done: {} fetched from the NAS in {}{}",
                control::human(fetched),
                control::duration(secs),
                if secs > 0.5 && fetched > 0 {
                    format!(" ({}/s)", control::human((fetched as f64 / secs) as u64))
                } else {
                    String::new()
                }
            );
            if skipped > 0 {
                t += &format!("; {} was on the SSD already", control::human(skipped));
            }
            if read_bytes > 0 {
                t += &format!("; {} read through the file system", control::human(read));
            }
            out.say(&t);
            if missed > 0 {
                out.say(&format!(
                    "{} could not be fetched (written meanwhile, the NAS failed, or no room); run again to retry",
                    control::human(missed)
                ));
            }
            if let Some(e) = first_read_error {
                return Err(format!("{} could not be read; the first: {e}", plural(read_errors, "file", "files")));
            }
            Ok(())
        }
        "cancelled" => Err(format!("cancelled{}", error.map_or(String::new(), |e| format!(" ({e})")))),
        _ => Err(format!("the prefetch failed{}", error.map_or(String::new(), |e| format!(": {e}")))),
    }
}

/// The channel the client `c` came from, to open a second connection.
fn control_name(cfg: Option<&Config>, c: &Client) -> Result<String, String> {
    if let Some(cfg) = cfg {
        return Ok(control::channel_name(cfg));
    }
    let serial = field(&c.hello, "serial").map(decode).unwrap_or_default();
    for ch in control::list_channels() {
        if let Ok(other) = control::connect(&ch) {
            if field(&other.hello, "serial").map(decode).as_deref() == Some(serial.as_str()) {
                return Ok(ch);
            }
        }
    }
    Err("the drive's control channel went away".into())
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
