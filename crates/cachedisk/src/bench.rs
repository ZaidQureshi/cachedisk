//! `cachedisk bench-read`: random reads from a file, made the way `serve`
//! reads its cache file, so the SSD's own speed can be told apart from the
//! rest of the stack (the engine, the iSCSI target and the initiator).
//!
//! It only reads. It may run on the cache file itself while `serve` is
//! stopped (the cache file is readable by administrators only).

use crate::admin::fmt_size;
use crate::{parse_size, value};
use cachedisk_engine::align::AlignedBuf;
use cachedisk_engine::{IoMode, Storage};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Opts {
    threads: usize,
    block: u64,
    span: Option<u64>,
    seconds: u64,
    aligned: bool,
    modes: Vec<IoMode>,
}

pub fn bench_read(args: &[String]) -> Result<(), String> {
    let mut path = None;
    let mut handles = 16usize;
    let mut mode = "both".to_string();
    let mut o = Opts { threads: 8, block: 4096, span: None, seconds: 10, aligned: false, modes: Vec::new() };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let number = |v: &str| v.parse::<u64>().map_err(|_| format!("{a} needs a number"));
        match a.as_str() {
            "--threads" => o.threads = number(value(&mut it, a)?)? as usize,
            "--handles" => handles = number(value(&mut it, a)?)? as usize,
            "--mode" => mode = value(&mut it, a)?.to_string(),
            "--block" => o.block = parse_size(value(&mut it, a)?)?,
            "--span" => o.span = Some(parse_size(value(&mut it, a)?)?),
            "--seconds" => o.seconds = number(value(&mut it, a)?)?,
            "--aligned" => o.aligned = true,
            s if s.starts_with('-') => return Err(format!("unknown option {s:?}")),
            s => {
                if path.replace(s.to_string()).is_some() {
                    return Err("bench-read takes one file".into());
                }
            }
        }
    }
    let path = path.ok_or("bench-read needs a file to read")?;
    if !(1..=256).contains(&o.threads) {
        return Err("--threads must be between 1 and 256".into());
    }
    if !(1..=64).contains(&handles) {
        return Err("--handles must be between 1 and 64".into());
    }
    if o.block == 0 || o.block % 4096 != 0 || o.block > 16 << 20 {
        return Err("--block must be a multiple of 4K, at most 16M".into());
    }
    if !(1..=3600).contains(&o.seconds) {
        return Err("--seconds must be between 1 and 3600".into());
    }
    o.modes = match mode.as_str() {
        "handles" => vec![IoMode::Handles(handles)],
        "overlapped" => vec![IoMode::Overlapped],
        "both" => vec![IoMode::Handles(handles), IoMode::Overlapped],
        _ => return Err("--mode must be handles, overlapped or both".into()),
    };
    if !cfg!(windows) {
        // One file descriptor serves every thread; the modes are the same.
        o.modes.truncate(1);
    }

    let mut first = true;
    for &m in &o.modes {
        let storage = open(Path::new(&path), m)?;
        let span = o.span.unwrap_or(2 << 30).min(storage.size()) / o.block * o.block;
        if span == 0 {
            return Err(format!("{path} is smaller than one {} block", fmt_size(o.block)));
        }
        if first {
            println!(
                "bench-read {path}: {} thread{}, {} random reads within the first {}, {} s per mode, {} buffers",
                o.threads,
                if o.threads == 1 { "" } else { "s" },
                fmt_size(o.block),
                fmt_size(span),
                o.seconds,
                if o.aligned { "aligned" } else { "unaligned (copied through aligned ones, as in serve)" }
            );
            first = false;
        }
        let r = run(Arc::new(storage), &o, span);
        let label = if cfg!(windows) { m.to_string() } else { "positional I/O".to_string() };
        println!("  {label}: {}", r);
    }
    Ok(())
}

fn open(path: &Path, mode: IoMode) -> Result<cachedisk_engine::FileStorage, String> {
    #[cfg(windows)]
    let f = cachedisk_engine::win::open_cache_file(path, mode);
    #[cfg(not(windows))]
    let f = {
        let _ = mode;
        cachedisk_engine::FileStorage::open(path, 4096)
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

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let iops = self.reads as f64 / self.secs;
        let ms = |v: u32| v as f64 / 1e4;
        let pct = |p: f64| self.lat.get(((self.lat.len() as f64 * p) as usize).min(self.lat.len().saturating_sub(1)));
        let avg = if self.lat.is_empty() {
            0.0
        } else {
            self.lat.iter().map(|&v| v as f64).sum::<f64>() / self.lat.len() as f64 / 1e4
        };
        write!(
            f,
            "{:.0} IOPS, {:.1} MiB/s; latency avg {:.3} ms, p50 {:.3} ms, p99 {:.3} ms, max {:.3} ms",
            iops,
            iops * self.block as f64 / (1u64 << 20) as f64,
            avg,
            pct(0.50).map_or(0.0, |&v| ms(v)),
            pct(0.99).map_or(0.0, |&v| ms(v)),
            self.lat.last().map_or(0.0, |&v| ms(v))
        )?;
        if self.errors > 0 {
            write!(f, "; {} READS FAILED", self.errors)?;
        }
        Ok(())
    }
}

/// xorshift64*.
fn next(x: &mut u64) -> u64 {
    *x ^= *x >> 12;
    *x ^= *x << 25;
    *x ^= *x >> 27;
    x.wrapping_mul(0x2545_f491_4f6c_dd1d)
}

fn run(s: Arc<cachedisk_engine::FileStorage>, o: &Opts, span: u64) -> Report {
    let blocks = span / o.block;
    let measuring = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let workers: Vec<_> = (0..o.threads)
        .map(|t| {
            let (s, measuring, stop) = (s.clone(), measuring.clone(), stop.clone());
            let (block, aligned) = (o.block as usize, o.aligned);
            std::thread::spawn(move || {
                let mut rng = 0x9e37_79b9_7f4a_7c15u64 ^ ((t as u64 + 1) << 32);
                let mut abuf = AlignedBuf::zeroed(block);
                // A heap buffer 16 bytes into its allocation: not 4 KiB
                // aligned, like the buffers serve gets from the target.
                let mut vbuf = vec![0u8; block + 64];
                let mut lat: Vec<u32> = Vec::with_capacity(1 << 20);
                let mut errors = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let off = next(&mut rng) % blocks * block as u64;
                    let t0 = Instant::now();
                    let r = if aligned { s.read_at(off, &mut abuf) } else { s.read_at(off, &mut vbuf[16..16 + block]) };
                    let us10 = (t0.elapsed().as_nanos() / 100).min(u32::MAX as u128) as u32;
                    if measuring.load(Ordering::Relaxed) {
                        lat.push(us10);
                        if r.is_err() {
                            errors += 1;
                        }
                    }
                }
                (lat, errors)
            })
        })
        .collect();
    // One second of warm-up, then the measured part.
    std::thread::sleep(Duration::from_secs(1));
    measuring.store(true, Ordering::Relaxed);
    let t0 = Instant::now();
    std::thread::sleep(Duration::from_secs(o.seconds));
    measuring.store(false, Ordering::Relaxed);
    let secs = t0.elapsed().as_secs_f64();
    stop.store(true, Ordering::Relaxed);
    let mut lat = Vec::new();
    let mut errors = 0;
    for w in workers {
        if let Ok((l, e)) = w.join() {
            lat.extend(l);
            errors += e;
        }
    }
    lat.sort_unstable();
    Report { reads: lat.len() as u64, secs, block: o.block, errors, lat }
}

/// `cachedisk bench-write FOLDER`: writes through the engine's write log as
/// serve's write workers do, into a scratch cache file in FOLDER, with a
/// stand-in for the NAS volume in memory: how many writes the log takes, and
/// how long each takes inside the engine, apart from the iSCSI target and
/// the initiator. It touches nothing but its own file, which it deletes.
pub fn bench_write(args: &[String]) -> Result<(), String> {
    let mut folder = None;
    let mut o =
        WriteOpts { threads: 8, block: 4096, span: 1 << 30, seconds: 10, log: 1 << 30, fua: false, sequential: false };
    let mut mode = "overlapped".to_string();
    let mut handles = 16usize;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let number = |v: &str| v.parse::<u64>().map_err(|_| format!("{a} needs a number"));
        match a.as_str() {
            "--threads" => o.threads = number(value(&mut it, a)?)? as usize,
            "--block" => o.block = parse_size(value(&mut it, a)?)?,
            "--span" => o.span = parse_size(value(&mut it, a)?)?,
            "--seconds" => o.seconds = number(value(&mut it, a)?)?,
            "--log" => o.log = parse_size(value(&mut it, a)?)?,
            "--fua" => o.fua = true,
            "--sequential" => o.sequential = true,
            "--mode" => mode = value(&mut it, a)?.to_string(),
            "--handles" => handles = number(value(&mut it, a)?)? as usize,
            s if s.starts_with('-') => return Err(format!("unknown option {s:?}")),
            s => {
                if folder.replace(s.to_string()).is_some() {
                    return Err("bench-write takes one folder".into());
                }
            }
        }
    }
    let folder = std::path::PathBuf::from(folder.ok_or("bench-write needs a folder for its scratch file")?);
    if !(1..=256).contains(&o.threads) {
        return Err("--threads must be between 1 and 256".into());
    }
    if o.block == 0 || o.block % 4096 != 0 || o.block > 8 << 20 {
        return Err("--block must be a multiple of 4K, at most 8M".into());
    }
    if o.span % o.block != 0 || o.span < o.block * o.threads as u64 || o.span > 1 << 40 {
        return Err("--span must be a whole number of blocks, at least one per thread".into());
    }
    if !(16 << 20..=64 << 30).contains(&o.log) || o.log % (1 << 20) != 0 {
        return Err("--log must be whole MiB, 16M to 64G".into());
    }
    if !(1..=3600).contains(&o.seconds) {
        return Err("--seconds must be between 1 and 3600".into());
    }
    let mode = match mode.as_str() {
        "overlapped" => IoMode::Overlapped,
        "handles" if (1..=64).contains(&handles) => IoMode::Handles(handles),
        "handles" => return Err("--handles must be between 1 and 64".into()),
        _ => return Err("--mode must be handles or overlapped".into()),
    };
    if !folder.is_dir() {
        return Err(format!("{} is not a folder", folder.display()));
    }
    let scratch = Scratch(folder.join(format!("cachedisk-bench-write-{}.bin", std::process::id())));
    let engine = write_engine(&scratch.0, &o, mode)?;
    println!(
        "bench-write {}: {} thread{}, {} {} writes{} within {}, {} s; a {} write log in {} ({}); the NAS volume is in memory",
        folder.display(),
        o.threads,
        if o.threads == 1 { "" } else { "s" },
        fmt_size(o.block),
        if o.sequential { "sequential" } else { "random" },
        if o.fua { " with FUA" } else { "" },
        fmt_size(o.span),
        o.seconds,
        fmt_size(o.log),
        scratch.0.display(),
        if cfg!(windows) { mode.to_string() } else { "positional I/O".to_string() }
    );
    let r = run_writes(&engine, &o);
    let closed = engine.close();
    drop(engine);
    println!("{r}");
    closed.map_err(|e| format!("closing the scratch cache failed: {e}"))
}

struct WriteOpts {
    threads: usize,
    block: u64,
    span: u64,
    seconds: u64,
    log: u64,
    fua: bool,
    sequential: bool,
}

/// A file deleted when this goes out of scope.
struct Scratch(std::path::PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn random_uuid() -> Result<cachedisk_engine::Uuid, String> {
    let mut b = [0u8; 16];
    iscsi_target::random::fill(&mut b).map_err(|e| format!("no random numbers: {e}"))?;
    Ok(cachedisk_engine::Uuid::from_random(b))
}

/// A write-back engine on a new cache file at `path`, the NAS volume in
/// memory, with writeback running.
fn write_engine(path: &Path, o: &WriteOpts, mode: IoMode) -> Result<Arc<cachedisk_engine::Engine>, String> {
    use cachedisk_engine::{create_cache_with_log, format_image, Engine, ImageParams, MemStorage, Options};
    fn fail<'a>(what: &'a str, path: &'a Path) -> impl FnOnce(std::io::Error) -> String + 'a {
        move |e| format!("{what} {}: {e}", path.display())
    }
    // Room for the cache's own lines besides the log, as serve has.
    let size = o.log + (256 << 20);
    #[cfg(windows)]
    let ssd = {
        // Not create_cache_file: only SYSTEM and Administrators could open
        // that one again, so an unelevated benchmark could not.
        cachedisk_engine::win::create_scratch_cache_file(path, size).map_err(fail("cannot create", path))?;
        cachedisk_engine::win::open_cache_file(path, mode).map_err(fail("cannot open", path))?
    };
    #[cfg(not(windows))]
    let ssd = {
        let _ = mode;
        cachedisk_engine::unix::create_cache_file(path, size).map_err(fail("cannot create", path))?;
        cachedisk_engine::unix::open_cache_file(path).map_err(fail("cannot open", path))?.0
    };
    create_cache_with_log(&ssd, random_uuid()?, o.log).map_err(fail("cannot set up a cache in", path))?;
    ssd.flush().map_err(fail("cannot flush", path))?;
    let nas = Arc::new(MemStorage::new(cachedisk_engine::format::IMAGE_DATA_OFFSET + o.span, 4096));
    let p = ImageParams { image_uuid: random_uuid()?, virtual_size: None, label: "bench-write".into(), discard: false };
    format_image(&*nas, &p).map_err(|e| format!("cannot format the volume in memory: {e}"))?;
    cachedisk_engine::set_warning_sink(|m| eprintln!("warning: {m}"));
    let (engine, report) =
        Engine::open(nas, Arc::new(ssd), Options::default()).map_err(fail("cannot open a cache on", path))?;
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
    stats: cachedisk_engine::Stats,
}

impl std::fmt::Display for WriteReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let per_s = self.writes as f64 / self.secs;
        let ms = |v: u32| v as f64 / 1e4;
        let pct = |p: f64| {
            let i = ((self.lat.len() as f64 * p) as usize).min(self.lat.len().saturating_sub(1));
            self.lat.get(i).map_or(0.0, |&v| ms(v))
        };
        let avg = self.lat.iter().map(|&v| v as f64).sum::<f64>() / self.lat.len().max(1) as f64 / 1e4;
        let over = |limit_ms: u32| self.lat.len() - self.lat.partition_point(|&v| v < limit_ms * 10_000);
        let s = &self.stats;
        writeln!(
            f,
            "  {:.0} writes/s, {:.1} MiB/s; inside the engine avg {:.3} ms, p50 {:.3} ms, p99 {:.3} ms, p99.9 {:.3} ms, \
             max {:.3} ms",
            per_s,
            per_s * self.block as f64 / (1u64 << 20) as f64,
            avg,
            pct(0.50),
            pct(0.99),
            pct(0.999),
            self.lat.last().map_or(0.0, |&v| ms(v))
        )?;
        writeln!(
            f,
            "  writes that took 1 ms or more: {}, 4 ms or more: {}, 15 ms or more (a Windows timer tick): {}",
            over(1),
            over(4),
            over(15)
        )?;
        write!(
            f,
            "  waited for log order {} times, for log space {}; SSD flushes {}, avg {:.3} ms; written back to the NAS {}",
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

fn run_writes(engine: &Arc<cachedisk_engine::Engine>, o: &WriteOpts) -> WriteReport {
    let blocks = o.span / o.block;
    let measuring = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let workers: Vec<_> = (0..o.threads)
        .map(|t| {
            let (e, measuring, stop) = (engine.clone(), measuring.clone(), stop.clone());
            let (block, fua, sequential, threads) = (o.block, o.fua, o.sequential, o.threads as u64);
            std::thread::spawn(move || {
                let mut rng = 0x9e37_79b9_7f4a_7c15u64 ^ ((t as u64 + 1) << 32);
                let mut buf = AlignedBuf::zeroed(block as usize);
                buf.fill(t as u8 + 1);
                // Sequential: each thread its own stretch of the span.
                let (start, per) = (t as u64 * (blocks / threads), blocks / threads);
                let mut k = 0u64;
                let mut lat: Vec<u32> = Vec::with_capacity(1 << 20);
                let mut errors = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let b = if sequential { start + k % per } else { next(&mut rng) % blocks };
                    k += 1;
                    let t0 = Instant::now();
                    let r = e.write(b * block, &buf, fua);
                    let us10 = (t0.elapsed().as_nanos() / 100).min(u32::MAX as u128) as u32;
                    if measuring.load(Ordering::Relaxed) {
                        lat.push(us10);
                        errors += r.is_err() as u64;
                    }
                }
                (lat, errors)
            })
        })
        .collect();
    // One second of warm-up, then the measured part.
    std::thread::sleep(Duration::from_secs(1));
    let before = engine.stats();
    measuring.store(true, Ordering::Relaxed);
    let t0 = Instant::now();
    std::thread::sleep(Duration::from_secs(o.seconds));
    measuring.store(false, Ordering::Relaxed);
    let secs = t0.elapsed().as_secs_f64();
    let stats = engine.stats().since(&before);
    stop.store(true, Ordering::Relaxed);
    let (mut lat, mut errors) = (Vec::new(), 0);
    for w in workers {
        if let Ok((l, e)) = w.join() {
            lat.extend(l);
            errors += e;
        }
    }
    lat.sort_unstable();
    WriteReport { writes: lat.len() as u64, errors, secs, block: o.block, lat, stats }
}

/// `cachedisk bench-nas`: sequential reads straight from the NAS volume, the
/// way serve logs in to it, so that serve's own cold reads can be compared
/// with what the NAS and the network give. It only reads, and refuses while
/// serve uses the volume.
pub fn bench_nas(args: &[String]) -> Result<(), String> {
    let (mut threads, mut block, mut seconds, mut span) = (4usize, 1u64 << 20, 10u64, None);
    let cfg = crate::admin::parse_args(args, |a, it| {
        let number = |v: &str| v.parse::<u64>().map_err(|_| format!("{a} needs a number"));
        match a {
            "--threads" => threads = number(value(it, a)?)? as usize,
            "--block" => block = parse_size(value(it, a)?)?,
            "--seconds" => seconds = number(value(it, a)?)?,
            "--span" => span = Some(parse_size(value(it, a)?)?),
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    if !(1..=64).contains(&threads) {
        return Err("--threads must be between 1 and 64".into());
    }
    if block == 0 || block % 4096 != 0 || block > 8 << 20 {
        return Err("--block must be a multiple of 4K, at most 8M".into());
    }
    if !(1..=3600).contains(&seconds) {
        return Err("--seconds must be between 1 and 3600".into());
    }
    let _lock = crate::lock::lock_volume(&cfg)?;
    let (nas, desc) = crate::admin::open_nas(&cfg, false)?;
    // The virtual disk starts 1 MiB in.
    let end = span.map_or(nas.size(), |s| (s + (1 << 20)).min(nas.size())) / block * block;
    if end < (1 << 20) + block * threads as u64 {
        return Err(format!("the volume is too small for {threads} streams of {}", fmt_size(block)));
    }
    println!(
        "bench-nas: {desc}\n  {threads} stream{} of sequential {} reads over {}, {seconds} s",
        if threads == 1 { "" } else { "s" },
        fmt_size(block),
        fmt_size(end - (1 << 20))
    );
    let stop = Arc::new(AtomicBool::new(false));
    let per = (end - (1 << 20)) / threads as u64 / block * block;
    let workers: Vec<_> = (0..threads as u64)
        .map(|i| {
            let (nas, stop) = (nas.clone(), stop.clone());
            std::thread::spawn(move || -> Result<(u64, Duration), String> {
                let mut buf = AlignedBuf::zeroed(block as usize);
                let start = (1 << 20) + i * per;
                let (mut at, mut n, mut busy) = (start, 0u64, Duration::ZERO);
                while !stop.load(Ordering::Relaxed) {
                    let t = Instant::now();
                    nas.read_at(at, &mut buf).map_err(|e| format!("a read at {at} failed: {e}"))?;
                    busy += t.elapsed();
                    n += 1;
                    at += block;
                    if at + block > start + per {
                        at = start;
                    }
                }
                Ok((n, busy))
            })
        })
        .collect();
    let t = Instant::now();
    std::thread::sleep(Duration::from_secs(seconds));
    stop.store(true, Ordering::Relaxed);
    let (mut reads, mut busy) = (0u64, Duration::ZERO);
    for w in workers {
        let (n, b) = w.join().map_err(|_| "a reading thread panicked".to_string())??;
        reads += n;
        busy += b;
    }
    let secs = t.elapsed().as_secs_f64();
    println!(
        "  {:.0} MiB/s, {:.0} reads/s, {:.2} ms per read",
        (reads * block) as f64 / secs / (1 << 20) as f64,
        reads as f64 / secs,
        if reads == 0 { 0.0 } else { busy.as_secs_f64() * 1e3 / reads as f64 }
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
