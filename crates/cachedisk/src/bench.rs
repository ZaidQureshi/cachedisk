//! `cachedisk bench-read`: random reads from a file, made the way `serve`
//! reads its cache file, so the SSD's own speed can be told apart from the
//! rest of the stack (the engine, the iSCSI target and the initiator).
//!
//! It only reads. It may run on the cache file itself while `serve` is
//! stopped (the cache file is readable by administrators only).

use crate::admin::fmt_size;
use crate::{parse_size, value};
use cachedisk_engine::align::AlignedBuf;
use cachedisk_engine::{Engine, FileStorage, IoMode, Stats, Storage};
use std::fmt;
use std::path::{Path, PathBuf};
use std::slice::Iter;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const MIB: u64 = 1 << 20;

/// The options every benchmark takes.
struct Load {
    threads: usize,
    /// Bytes.
    block: u64,
    seconds: u64,
}

fn number(it: &mut Iter<String>, name: &str) -> Result<u64, String> {
    value(it, name)?.parse().map_err(|_| format!("{name} needs a number"))
}

fn size(it: &mut Iter<String>, name: &str) -> Result<u64, String> {
    parse_size(value(it, name)?)
}

fn within(name: &str, v: u64, most: u64) -> Result<(), String> {
    if !(1..=most).contains(&v) {
        return Err(format!("{name} must be between 1 and {most}"));
    }
    Ok(())
}

impl Load {
    /// Takes the option `a`, unless it is not one of these.
    fn option(&mut self, a: &str, it: &mut Iter<String>) -> Result<bool, String> {
        match a {
            "--threads" => self.threads = number(it, a)? as usize,
            "--block" => self.block = size(it, a)?,
            "--seconds" => self.seconds = number(it, a)?,
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Reads a command line with one path; `other` takes the command's own options, as [`Load::option`]
    /// does. `twice` is the error for a second path.
    fn parse(
        &mut self,
        args: &[String],
        twice: &str,
        mut other: impl FnMut(&str, &mut Iter<String>) -> Result<bool, String>,
    ) -> Result<Option<PathBuf>, String> {
        let mut path = None;
        let mut it = args.iter();
        while let Some(a) = it.next() {
            if self.option(a, &mut it)? || other(a, &mut it)? {
                continue;
            }
            if a.starts_with('-') {
                return Err(format!("unknown option {a:?}"));
            }
            if path.replace(a.into()).is_some() {
                return Err(twice.into());
            }
        }
        Ok(path)
    }

    fn check_block(&self, most_mib: u64) -> Result<(), String> {
        if self.block == 0 || self.block % 4096 != 0 || self.block > most_mib * MIB {
            return Err(format!("--block must be a multiple of 4K, at most {most_mib}M"));
        }
        Ok(())
    }

    fn check_seconds(&self) -> Result<(), String> {
        within("--seconds", self.seconds, 3600)
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

fn io_name(mode: IoMode) -> String {
    if cfg!(windows) {
        return mode.to_string();
    }
    "positional I/O".into()
}

/// What the workers did in the measured part.
struct Measured<S> {
    errors: u64,
    secs: f64,
    /// Latencies in units of 100 ns, sorted.
    lat: Vec<u32>,
    /// `snapshot`'s results at the start and at the end.
    snapshots: (S, S),
}

/// Runs the operations `worker` makes for each thread, over and over: a second of warm-up, then `seconds`
/// measured. An operation returns whether it succeeded.
fn measure<S, Op: FnMut() -> bool>(
    threads: usize,
    seconds: u64,
    worker: impl Fn(u64) -> Op + Sync,
    snapshot: impl Fn() -> S,
) -> Measured<S> {
    let (measuring, stop) = (AtomicBool::new(false), AtomicBool::new(false));
    let work = |t| {
        let mut op = worker(t);
        let mut lat: Vec<u32> = Vec::with_capacity(1 << 20);
        let mut errors = 0;
        while !stop.load(Relaxed) {
            let t0 = Instant::now();
            let ok = op();
            let took = (t0.elapsed().as_nanos() / 100).min(u32::MAX.into()) as u32;
            if measuring.load(Relaxed) {
                lat.push(took);
                errors += u64::from(!ok);
            }
        }
        (lat, errors)
    };
    thread::scope(|scope| {
        let work = &work;
        let workers: Vec<_> = (0..threads as u64).map(|t| scope.spawn(move || work(t))).collect();
        thread::sleep(Duration::from_secs(1));
        let before = snapshot();
        measuring.store(true, Relaxed);
        let t0 = Instant::now();
        thread::sleep(Duration::from_secs(seconds));
        measuring.store(false, Relaxed);
        let secs = t0.elapsed().as_secs_f64();
        let snapshots = (before, snapshot());
        stop.store(true, Relaxed);
        let (mut lat, mut errors) = (Vec::new(), 0);
        for (l, e) in workers.into_iter().filter_map(|w| w.join().ok()) {
            lat.extend(l);
            errors += e;
        }
        lat.sort_unstable();
        Measured { errors, secs, lat, snapshots }
    })
}

/// In milliseconds, from sorted latencies; `p` 1.0 is the maximum.
fn percentile(lat: &[u32], p: f64) -> f64 {
    let i = ((lat.len() as f64 * p) as usize).min(lat.len().saturating_sub(1));
    lat.get(i).map_or(0.0, |&v| f64::from(v) / 1e4)
}

fn average(lat: &[u32]) -> f64 {
    lat.iter().map(|&v| f64::from(v)).sum::<f64>() / lat.len().max(1) as f64 / 1e4
}

/// xorshift64*.
fn next(x: &mut u64) -> u64 {
    *x ^= *x >> 12;
    *x ^= *x << 25;
    *x ^= *x >> 27;
    x.wrapping_mul(0x2545_f491_4f6c_dd1d)
}

/// The state [`next`] starts from in thread `t`.
fn seed(t: u64) -> u64 {
    0x9e37_79b9_7f4a_7c15 ^ ((t + 1) << 32)
}

struct Opts {
    threads: usize,
    block: u64,
    /// Bytes from the file's start.
    span: Option<u64>,
    seconds: u64,
    aligned: bool,
    modes: Vec<IoMode>,
}

/// `cachedisk bench-read`: random reads from a file, made the way serve reads its cache file.
pub fn bench_read(args: &[String]) -> Result<(), String> {
    let mut load = Load { threads: 8, block: 4096, seconds: 10 };
    let (mut handles, mut mode, mut span, mut aligned) = (16, "both".to_string(), None, false);
    let path = load.parse(args, "bench-read takes one file", |a, it| {
        match a {
            "--handles" => handles = number(it, a)?,
            "--mode" => mode = value(it, a)?.into(),
            "--span" => span = Some(size(it, a)?),
            "--aligned" => aligned = true,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    let path = path.ok_or("bench-read needs a file to read")?;
    within("--threads", load.threads as u64, 256)?;
    within("--handles", handles, 64)?;
    load.check_block(16)?;
    load.check_seconds()?;
    let handles = IoMode::Handles(handles as usize);
    let mut modes = match mode.as_str() {
        "handles" => vec![handles],
        "overlapped" => vec![IoMode::Overlapped],
        "both" => vec![handles, IoMode::Overlapped],
        _ => return Err("--mode must be handles, overlapped or both".into()),
    };
    if !cfg!(windows) {
        // One file descriptor serves every thread: the modes are the same.
        modes.truncate(1);
    }
    let Load { threads, block, seconds } = load;
    let o = Opts { threads, block, span, seconds, aligned, modes };

    for (i, &m) in o.modes.iter().enumerate() {
        let storage = open(&path, m)?;
        let span = o.span.unwrap_or(2 << 30).min(storage.size()) / block * block;
        if span == 0 {
            return Err(format!("{} is smaller than one {} block", path.display(), fmt_size(block)));
        }
        if i == 0 {
            println!(
                "bench-read {}: {threads} thread{}, {} random reads within the first {}, {seconds} s per mode, {} \
                 buffers",
                path.display(),
                plural(threads),
                fmt_size(block),
                fmt_size(span),
                if aligned { "aligned" } else { "unaligned (copied through aligned ones, as in serve)" }
            );
        }
        println!("  {}: {}", io_name(m), run(Arc::new(storage), &o, span));
    }
    Ok(())
}

fn open(path: &Path, mode: IoMode) -> Result<FileStorage, String> {
    #[cfg(windows)]
    let f = cachedisk_engine::win::open_cache_file(path, mode);
    #[cfg(not(windows))]
    let f = {
        let _ = mode;
        FileStorage::open(path, 4096)
    };
    f.map_err(|e| format!("cannot open {}: {e}", path.display()))
}

struct Report {
    reads: u64,
    secs: f64,
    block: u64,
    errors: u64,
    /// Latencies in units of 100 ns, sorted.
    lat: Vec<u32>,
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let iops = self.reads as f64 / self.secs;
        write!(
            f,
            "{iops:.0} IOPS, {:.1} MiB/s; latency avg {:.3} ms, p50 {:.3} ms, p99 {:.3} ms, max {:.3} ms",
            iops * self.block as f64 / MIB as f64,
            average(&self.lat),
            percentile(&self.lat, 0.50),
            percentile(&self.lat, 0.99),
            percentile(&self.lat, 1.0)
        )?;
        if self.errors > 0 {
            write!(f, "; {} READS FAILED", self.errors)?;
        }
        Ok(())
    }
}

fn run(s: Arc<FileStorage>, o: &Opts, span: u64) -> Report {
    let (s, size, blocks) = (&*s, o.block as usize, span / o.block);
    let worker = |t| {
        let mut rng = seed(t);
        // 16 bytes into its allocation, a heap buffer is not 4 KiB aligned, like those serve gets from the
        // target.
        let (mut aligned, mut heap) = (AlignedBuf::zeroed(size), vec![0; size + 64]);
        move || {
            let buf = if o.aligned { &mut aligned[..] } else { &mut heap[16..16 + size] };
            s.read_at(next(&mut rng) % blocks * size as u64, buf).is_ok()
        }
    };
    let Measured { errors, secs, lat, .. } = measure(o.threads, o.seconds, worker, || ());
    Report { reads: lat.len() as u64, secs, block: o.block, errors, lat }
}

struct WriteOpts {
    threads: usize,
    block: u64,
    /// Bytes, as is `log`.
    span: u64,
    seconds: u64,
    log: u64,
    fua: bool,
    sequential: bool,
}

/// `cachedisk bench-write`: writes through the engine's write log as serve makes them, into a scratch cache
/// file, with the NAS volume in memory.
pub fn bench_write(args: &[String]) -> Result<(), String> {
    let mut load = Load { threads: 8, block: 4096, seconds: 10 };
    let (mut span, mut log, mut fua, mut sequential) = (1 << 30, 1 << 30, false, false);
    let (mut handles, mut mode) = (16, "overlapped".to_string());
    let folder = load.parse(args, "bench-write takes one folder", |a, it| {
        match a {
            "--span" => span = size(it, a)?,
            "--log" => log = size(it, a)?,
            "--fua" => fua = true,
            "--sequential" => sequential = true,
            "--mode" => mode = value(it, a)?.into(),
            "--handles" => handles = number(it, a)?,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    let folder = folder.ok_or("bench-write needs a folder for its scratch file")?;
    within("--threads", load.threads as u64, 256)?;
    load.check_block(8)?;
    let Load { threads, block, seconds } = load;
    if span % block != 0 || span < block * threads as u64 || span > 1 << 40 {
        return Err("--span must be a whole number of blocks, at least one per thread".into());
    }
    if !(16 * MIB..=64 << 30).contains(&log) || log % MIB != 0 {
        return Err("--log must be whole MiB, 16M to 64G".into());
    }
    load.check_seconds()?;
    let mode = match mode.as_str() {
        "overlapped" => IoMode::Overlapped,
        "handles" => {
            within("--handles", handles, 64)?;
            IoMode::Handles(handles as usize)
        }
        _ => return Err("--mode must be handles or overlapped".into()),
    };
    if !folder.is_dir() {
        return Err(format!("{} is not a folder", folder.display()));
    }
    let o = WriteOpts { threads, block, span, seconds, log, fua, sequential };
    let scratch = Scratch(folder.join(format!("cachedisk-bench-write-{}.bin", std::process::id())));
    let engine = write_engine(&scratch.0, &o, mode)?;
    println!(
        "bench-write {}: {threads} thread{}, {} {} writes{} within {}, {seconds} s; a {} write log in {} ({}); the \
         NAS volume is in memory",
        folder.display(),
        plural(threads),
        fmt_size(block),
        if sequential { "sequential" } else { "random" },
        if fua { " with FUA" } else { "" },
        fmt_size(span),
        fmt_size(log),
        scratch.0.display(),
        io_name(mode)
    );
    let r = run_writes(&engine, &o);
    let closed = engine.close();
    drop(engine);
    println!("{r}");
    closed.map_err(|e| format!("closing the scratch cache failed: {e}"))
}

/// A file deleted when this goes out of scope.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn random_uuid() -> Result<cachedisk_engine::Uuid, String> {
    let mut b = [0; 16];
    iscsi_target::random::fill(&mut b).map_err(|e| format!("no random numbers: {e}"))?;
    Ok(cachedisk_engine::Uuid::from_random(b))
}

/// An engine with writeback running, on a new cache file at `path`.
fn write_engine(path: &Path, o: &WriteOpts, mode: IoMode) -> Result<Arc<Engine>, String> {
    use cachedisk_engine::{create_cache_with_log, format_image, ImageParams, MemStorage, Options};
    let fail = |what: &'static str| move |e: std::io::Error| format!("{what} {}: {e}", path.display());
    // Room for the cache's own lines besides the log, as serve has.
    let size = o.log + 256 * MIB;
    #[cfg(windows)]
    let ssd = {
        // Only SYSTEM and Administrators could open again what create_cache_file makes, and the benchmark may
        // run without those rights.
        cachedisk_engine::win::create_scratch_cache_file(path, size).map_err(fail("cannot create"))?;
        cachedisk_engine::win::open_cache_file(path, mode).map_err(fail("cannot open"))?
    };
    #[cfg(not(windows))]
    let ssd = {
        let _ = mode;
        cachedisk_engine::unix::create_cache_file(path, size).map_err(fail("cannot create"))?;
        cachedisk_engine::unix::open_cache_file(path).map_err(fail("cannot open"))?.0
    };
    create_cache_with_log(&ssd, random_uuid()?, o.log).map_err(fail("cannot set up a cache in"))?;
    ssd.flush().map_err(fail("cannot flush"))?;
    let nas = Arc::new(MemStorage::new(cachedisk_engine::format::IMAGE_DATA_OFFSET + o.span, 4096));
    let p = ImageParams { image_uuid: random_uuid()?, virtual_size: None, label: "bench-write".into(), discard: false };
    format_image(&*nas, &p).map_err(|e| format!("cannot format the volume in memory: {e}"))?;
    cachedisk_engine::set_warning_sink(|m| eprintln!("warning: {m}"));
    let opened = Engine::open(nas, Arc::new(ssd), Options::default());
    let (engine, report) = opened.map_err(fail("cannot open a cache on"))?;
    if !report.write_back {
        return Err("the scratch cache has no write log".into());
    }
    let engine = Arc::new(engine);
    engine.start().map_err(|e| format!("cannot start writeback: {e}"))?;
    Ok(engine)
}

struct WriteReport {
    writes: u64,
    errors: u64,
    secs: f64,
    block: u64,
    /// Latencies in units of 100 ns, sorted.
    lat: Vec<u32>,
    stats: Stats,
}

impl fmt::Display for WriteReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let WriteReport { lat, stats: s, .. } = self;
        let per_s = self.writes as f64 / self.secs;
        writeln!(
            f,
            "  {per_s:.0} writes/s, {:.1} MiB/s; inside the engine avg {:.3} ms, p50 {:.3} ms, p99 {:.3} ms, \
             p99.9 {:.3} ms, max {:.3} ms",
            per_s * self.block as f64 / MIB as f64,
            average(lat),
            percentile(lat, 0.50),
            percentile(lat, 0.99),
            percentile(lat, 0.999),
            percentile(lat, 1.0)
        )?;
        let over = |ms: u32| lat.len() - lat.partition_point(|&v| v < ms * 10_000);
        writeln!(
            f,
            "  writes that took 1 ms or more: {}, 4 ms or more: {}, 15 ms or more (a Windows timer tick): {}",
            over(1),
            over(4),
            over(15)
        )?;
        write!(
            f,
            "  waited for log order {} times, for log space {}; SSD flushes {}, avg {:.3} ms; written back to the \
             NAS {}",
            s.log_order_waits,
            s.log_waits,
            s.log_flushes,
            s.log_flush_ns as f64 / s.log_flushes.max(1) as f64 / 1e6,
            fmt_size(s.wb_bytes)
        )?;
        if self.errors > 0 {
            write!(f, "; {} WRITES FAILED", self.errors)?;
        }
        Ok(())
    }
}

fn run_writes(engine: &Arc<Engine>, o: &WriteOpts) -> WriteReport {
    let (block, blocks) = (o.block, o.span / o.block);
    // Sequential writes: each thread has its own stretch of the span.
    let per_thread = blocks / o.threads as u64;
    let worker = |t| {
        let (mut rng, mut k) = (seed(t), 0);
        let mut buf = AlignedBuf::zeroed(block as usize);
        buf.fill(t as u8 + 1);
        move || {
            let b = if o.sequential { t * per_thread + k % per_thread } else { next(&mut rng) % blocks };
            k += 1;
            engine.write(b * block, &buf, o.fua).is_ok()
        }
    };
    let Measured { errors, secs, lat, snapshots } = measure(o.threads, o.seconds, worker, || engine.stats());
    let stats = snapshots.1.since(&snapshots.0);
    WriteReport { writes: lat.len() as u64, errors, secs, block, lat, stats }
}

/// `cachedisk bench-nas`: sequential reads straight from the NAS volume. Refuses while serve uses it.
pub fn bench_nas(args: &[String]) -> Result<(), String> {
    let (mut load, mut span) = (Load { threads: 4, block: MIB, seconds: 10 }, None);
    let cfg = crate::admin::parse_args(args, |a, it| {
        if a == "--span" {
            span = Some(size(it, a)?);
            return Ok(true);
        }
        load.option(a, it)
    })?;
    within("--threads", load.threads as u64, 64)?;
    load.check_block(8)?;
    load.check_seconds()?;
    let Load { threads, block, seconds } = load;
    let _lock = crate::lock::lock_volume(&cfg)?;
    let (nas, desc) = crate::admin::open_nas(&cfg, false)?;
    // The virtual disk starts 1 MiB in.
    let end = span.map_or(nas.size(), |s| (s + MIB).min(nas.size())) / block * block;
    if end < MIB + block * threads as u64 {
        return Err(format!("the volume is too small for {threads} streams of {}", fmt_size(block)));
    }
    println!(
        "bench-nas: {desc}\n  {threads} stream{} of sequential {} reads over {}, {seconds} s",
        plural(threads),
        fmt_size(block),
        fmt_size(end - MIB)
    );
    let stop = Arc::new(AtomicBool::new(false));
    let per_thread = (end - MIB) / threads as u64 / block * block;
    let workers: Vec<_> = (0..threads as u64)
        .map(|i| {
            let (nas, stop) = (nas.clone(), stop.clone());
            thread::spawn(move || {
                let mut buf = AlignedBuf::zeroed(block as usize);
                let start = MIB + i * per_thread;
                let (mut at, mut reads, mut busy) = (start, 0, Duration::ZERO);
                while !stop.load(Relaxed) {
                    let t = Instant::now();
                    nas.read_at(at, &mut buf).map_err(|e| format!("a read at {at} failed: {e}"))?;
                    busy += t.elapsed();
                    reads += 1;
                    at += block;
                    if at + block > start + per_thread {
                        at = start;
                    }
                }
                Ok::<(u64, Duration), String>((reads, busy))
            })
        })
        .collect();
    let t = Instant::now();
    thread::sleep(Duration::from_secs(seconds));
    stop.store(true, Relaxed);
    let (mut reads, mut busy) = (0, Duration::ZERO);
    for w in workers {
        let (n, b) = w.join().map_err(|_| "a reading thread panicked")??;
        reads += n;
        busy += b;
    }
    let secs = t.elapsed().as_secs_f64();
    println!(
        "  {:.0} MiB/s, {:.0} reads/s, {:.2} ms per read",
        (reads * block) as f64 / secs / MIB as f64,
        reads as f64 / secs,
        busy.as_secs_f64() * 1e3 / reads.max(1) as f64
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_through_a_scratch_cache_and_deletes_it() {
        let dir = std::env::temp_dir().join(format!("cachedisk-bench-write-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let o = WriteOpts {
            threads: 4,
            block: 4096,
            span: 16 << 20,
            seconds: 1,
            log: 16 << 20,
            fua: false,
            sequential: false,
        };
        let scratch = Scratch(dir.join("w.bin"));
        let e = write_engine(&scratch.0, &o, IoMode::Overlapped).unwrap();
        let r = run_writes(&e, &o);
        e.close().unwrap();
        drop(e);
        assert!(r.writes > 0 && r.errors == 0, "{r}");
        let text = r.to_string();
        assert!(text.contains("writes/s") && text.contains("p99.9") && text.contains("log order"), "{text}");
        drop(scratch);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "the scratch file is gone");
        // FUA and sequential writes too.
        let o = WriteOpts { fua: true, sequential: true, ..o };
        let scratch = Scratch(dir.join("w.bin"));
        let e = write_engine(&scratch.0, &o, IoMode::Handles(2)).unwrap();
        let r = run_writes(&e, &o);
        e.close().unwrap();
        assert!(r.writes > 0 && r.errors == 0 && r.stats.log_flushes > 0, "{r}");
        drop((e, scratch));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reads_a_file() {
        let dir = std::env::temp_dir().join(format!("cachedisk-bench-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f.bin");
        std::fs::write(&p, vec![7u8; 4 << 20]).unwrap();
        let o = Opts { threads: 2, block: 4096, span: None, seconds: 1, aligned: false, modes: vec![] };
        let s = Arc::new(open(&p, IoMode::Handles(2)).unwrap());
        let r = run(s, &o, 4 << 20);
        assert!(r.reads > 0 && r.errors == 0);
        let line = r.to_string();
        assert!(line.contains("IOPS") && line.contains("p99"), "{line}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
