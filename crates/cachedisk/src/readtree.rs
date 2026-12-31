//! `cachedisk read-tree`: reads every file under a folder once, with several
//! threads, the way a game loads its files, and reports the rate.
//!
//! The trial's hash checks open one file at a time and hash it, so on a
//! folder of many small files they mostly time Windows' per-file costs. This
//! command reads the same files without hashing, one file per thread at a
//! time, so it shows what the drive under the folder delivers to parallel
//! readers. With `--unbuffered` (Windows) it bypasses the file cache, so
//! repeated runs read the drive every time.
//!
//! It only reads, and it does not follow symbolic links or junctions.

use crate::admin::fmt_size;
use crate::{parse_size, value};
use cachedisk_engine::align::AlignedBuf;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;
use std::thread;
use std::time::Instant;

struct Opts {
    threads: usize,
    /// Bytes read at once.
    block: usize,
    /// Past Windows' file cache.
    unbuffered: bool,
}

pub fn read_tree(args: &[String]) -> Result<(), String> {
    let mut dirs = Vec::new();
    let mut o = Opts { threads: 8, block: 1 << 20, unbuffered: false };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--threads" => o.threads = value(&mut it, a)?.parse().map_err(|_| format!("{a} needs a number"))?,
            "--block" => o.block = parse_size(value(&mut it, a)?)? as usize,
            "--unbuffered" => o.unbuffered = true,
            _ if a.starts_with('-') => return Err(format!("unknown option {a:?}")),
            _ => dirs.push(Path::new(a)),
        }
    }
    if dirs.is_empty() {
        return Err("read-tree needs a folder to read".into());
    }
    if !(1..=256).contains(&o.threads) {
        return Err("--threads must be between 1 and 256".into());
    }
    if o.block == 0 || o.block % 4096 != 0 || o.block > 64 << 20 {
        return Err("--block must be a multiple of 4K, at most 64M".into());
    }
    if o.unbuffered && !cfg!(windows) {
        return Err("--unbuffered is only available on Windows".into());
    }
    for dir in dirs {
        let files = list_files(dir).map_err(|e| format!("cannot list {}: {e}", dir.display()))?;
        let r = run(files, &o);
        println!(
            "read-tree {}: {r} with {} thread{}, {} {} reads",
            dir.display(),
            o.threads,
            if o.threads == 1 { "" } else { "s" },
            if o.unbuffered { "unbuffered" } else { "buffered" },
            fmt_size(o.block as u64)
        );
        if let Some(e) = r.first_error {
            return Err(format!("{} file(s) could not be read; the first: {e}", r.errors));
        }
    }
    Ok(())
}

/// The regular files under `dir` with their sizes: a folder's files by name, then its folders' by name.
fn list_files(dir: &Path) -> io::Result<Vec<(PathBuf, u64)>> {
    let mut files = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let mut entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());
        let above = dirs.len();
        for e in entries {
            let t = e.file_type()?;
            if t.is_dir() {
                dirs.push(e.path());
            } else if t.is_file() {
                files.push((e.path(), e.metadata()?.len()));
            }
        }
        dirs[above..].reverse();
    }
    Ok(files)
}

struct Report {
    files: usize,
    bytes: u64,
    secs: f64,
    errors: u64,
    first_error: Option<String>,
    /// How long each file took, in units of 10 us, sorted.
    per_file: Vec<u32>,
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let n = self.per_file.len();
        let ms = |part: f64| {
            let at = ((n as f64 * part) as usize).min(n.saturating_sub(1));
            self.per_file.get(at).map_or(0.0, |&t| f64::from(t) / 100.0)
        };
        let secs = self.secs.max(1e-9);
        write!(
            f,
            "{} files, {} in {:.1} s: {:.0} MiB/s, {:.0} files/s; per file p50 {:.2} ms, p99 {:.2} ms",
            self.files,
            fmt_size(self.bytes),
            self.secs,
            self.bytes as f64 / (1 << 20) as f64 / secs,
            self.files as f64 / secs,
            ms(0.50),
            ms(0.99)
        )?;
        if self.errors > 0 {
            write!(f, "; {} FILES FAILED", self.errors)?;
        }
        Ok(())
    }
}

fn run(files: Vec<(PathBuf, u64)>, o: &Opts) -> Report {
    let (next, bytes) = (AtomicUsize::new(0), AtomicU64::new(0));
    let first_error = Mutex::new(None);
    let read_files = || {
        let mut buf = AlignedBuf::zeroed(o.block);
        let (mut times, mut errors) = (Vec::new(), 0);
        while let Some((path, _)) = files.get(next.fetch_add(1, Relaxed)) {
            let start = Instant::now();
            match read_whole(path, o.unbuffered, &mut buf) {
                Ok(n) => {
                    bytes.fetch_add(n, Relaxed);
                    times.push(u32::try_from(start.elapsed().as_micros() / 10).unwrap_or(u32::MAX));
                }
                Err(e) => {
                    errors += 1;
                    first_error.lock().unwrap().get_or_insert_with(|| format!("{}: {e}", path.display()));
                }
            }
        }
        (times, errors)
    };
    let start = Instant::now();
    let done: Vec<(Vec<u32>, u64)> = thread::scope(|s| {
        let threads: Vec<_> = (0..o.threads.min(files.len().max(1))).map(|_| s.spawn(read_files)).collect();
        threads.into_iter().map(|t| t.join().expect("a read-tree thread panicked")).collect()
    });
    let secs = start.elapsed().as_secs_f64();
    let errors = done.iter().map(|d| d.1).sum();
    let mut per_file: Vec<u32> = done.into_iter().flat_map(|d| d.0).collect();
    per_file.sort_unstable();
    let first_error = first_error.into_inner().unwrap();
    Report { files: files.len(), bytes: bytes.into_inner(), secs, errors, first_error, per_file }
}

/// Reads a file to its end, and returns its length.
fn read_whole(path: &Path, unbuffered: bool, buf: &mut [u8]) -> io::Result<u64> {
    let mut f = open(path, unbuffered)?;
    let mut total = 0;
    loop {
        match f.read(buf)? {
            0 => return Ok(total),
            n => total += n as u64,
        }
    }
}

#[cfg(windows)]
fn open(path: &Path, unbuffered: bool) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
    let flags = if unbuffered { FILE_FLAG_NO_BUFFERING } else { FILE_FLAG_SEQUENTIAL_SCAN };
    fs::OpenOptions::new().read(true).custom_flags(flags).open(path)
}

#[cfg(not(windows))]
fn open(path: &Path, unbuffered: bool) -> io::Result<File> {
    debug_assert!(!unbuffered);
    File::open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_file_once_and_skips_nothing() {
        let dir = std::env::temp_dir().join(format!("cachedisk-readtree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        std::fs::create_dir_all(dir.join("c")).unwrap();
        let sizes = [0usize, 1, 4095, 4096, 4097, 3 << 20];
        let mut want = 0u64;
        for (i, &n) in sizes.iter().enumerate() {
            let sub = ["", "a", "a/b", "c"][i % 4];
            std::fs::write(dir.join(sub).join(format!("f{i}.bin")), vec![i as u8; n]).unwrap();
            want += n as u64;
        }
        let files = list_files(&dir).unwrap();
        assert_eq!(files.len(), sizes.len());
        assert_eq!(files.iter().map(|f| f.1).sum::<u64>(), want);
        for threads in [1, 3, 16] {
            let r = run(files.clone(), &Opts { threads, block: 1 << 20, unbuffered: false });
            assert_eq!((r.files, r.bytes, r.errors), (sizes.len(), want, 0));
            assert_eq!(r.per_file.len(), sizes.len());
            let line = r.to_string();
            assert!(line.contains("files/s") && line.contains("p99"), "{line}");
        }
        // A file that disappears is reported, not skipped.
        let mut missing = files.clone();
        missing.push((dir.join("gone.bin"), 1));
        let r = run(missing, &Opts { threads: 2, block: 4096, unbuffered: false });
        assert_eq!(r.errors, 1);
        assert!(r.first_error.unwrap().contains("gone.bin"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn options_are_checked() {
        let a = |v: &[&str]| read_tree(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(a(&[]).unwrap_err().contains("needs a folder"));
        assert!(a(&["--threads", "0", "x"]).unwrap_err().contains("--threads"));
        assert!(a(&["--block", "1000", "x"]).unwrap_err().contains("--block"));
        assert!(a(&["--bogus", "x"]).unwrap_err().contains("unknown option"));
        if !cfg!(windows) {
            assert!(a(&["--unbuffered", "x"]).unwrap_err().contains("only available on Windows"));
        }
        assert!(a(&["/nonexistent/cachedisk/folder"]).unwrap_err().contains("cannot list"));
    }
}
