//! Inputs for the storage: a write cache that loses power, files and cache
//! files of odd sizes, and how their errors read.

use cachedisk_engine::storage::{FileStorage, IoMode, MemStorage, Storage};
use cachedisk_engine::unix;
use std::fmt::Write;
use std::io;
use std::path::PathBuf;

/// A directory of its own for one case, removed when the case ends.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("cache-format-scenario-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    fn file(&self, name: &str, len: usize) -> PathBuf {
        let p = self.0.join(name);
        std::fs::write(&p, vec![6u8; len]).unwrap();
        p
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An error by its kind, and by its text where the text is the project's own.
fn show<T>(r: io::Result<T>, ok: impl FnOnce(T) -> String) -> String {
    match r {
        Ok(v) => ok(v),
        Err(e) if e.raw_os_error().is_some() => format!("{:?}", e.kind()),
        Err(e) => format!("{:?}: {e}", e.kind()),
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Random writes, TRIMs and flushes, then a power loss that keeps some of them; four times.
fn power_losses(torn: bool) -> String {
    let m = MemStorage::new(16 * 512, 512).with_volatile_cache();
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut out = String::new();
    let line = |m: &MemStorage| {
        let mut b = vec![0u8; 16 * 512];
        m.read_at(0, &mut b).unwrap();
        b.chunks(512).map(|c| format!(" {}", c[0])).collect::<String>()
    };
    for round in 0..4u64 {
        for i in 0..12 {
            let first = rng.below(16);
            let n = 1 + rng.below((16 - first).min(5));
            match rng.below(10) {
                0 => m.flush().unwrap(),
                1..=2 => m.trim(first * 512, n * 512).unwrap(),
                _ => m.write_at(first * 512, &vec![(round * 16 + i + 1) as u8; n as usize * 512]).unwrap(),
            }
        }
        writeln!(out, "{} unflushed:{}", m.unflushed_writes(), line(&m)).unwrap();
        if torn {
            m.power_loss_torn(|i, off| (i as u64 + off / 512) % 3 != 0);
        } else {
            m.power_loss(|i, _, _| i % 2 == 0);
        }
        writeln!(out, "{} after the loss:{}", m.unflushed_writes(), line(&m)).unwrap();
    }
    out
}

fn power_losses_that_drop_whole_writes() -> String {
    power_losses(false)
}

fn power_losses_that_tear_writes() -> String {
    power_losses(true)
}

fn ranges_around_the_end_in_every_sector_size() -> String {
    let mut out = String::new();
    for sector in [512u32, 1024, 2048, 4096] {
        let m = MemStorage::new(8192, sector);
        for off in [0, 256, 1024, 6144, 8192, 1 << 63] {
            for len in [0usize, 512, 2048, 8192] {
                let w = show(m.write_at(off, &vec![1; len]), |()| "ok".into());
                let t = show(m.trim(off, len as u64), |()| "ok".into());
                writeln!(out, "{sector}: write {w}; trim {t}").unwrap();
            }
        }
    }
    out
}

fn cache_files_of_odd_sizes() -> String {
    let d = Dir::new("odd");
    let mut out = String::new();
    for len in [0, 1, 4095, 4096, 4097, 20480 + 511] {
        let r = unix::open_cache_file(&d.file("c", len));
        let s = show(r, |(f, _)| {
            let mut b = vec![0u8; f.size() as usize];
            f.read_at(0, &mut b).unwrap();
            let sixes = b.iter().filter(|&&x| x == 6).count();
            let past = show(f.read_at(f.size(), &mut [0u8; 4096]), |()| "read".into());
            format!("{} in {}, {sixes} bytes read; past the end {past}", f.size(), f.sector_size())
        });
        writeln!(out, "{len}: {s}").unwrap();
    }
    out
}

fn cache_file_sizes_and_places_refused_at_creation() -> String {
    let d = Dir::new("create");
    let taken = d.file("taken", 3);
    let mut out = String::new();
    for (p, size) in [
        (d.0.join("a"), 1),
        (d.0.join("b"), 4095),
        (d.0.join("c"), 4096 + 512),
        (d.0.join("d"), 4096),
        (d.0.join("d"), 8192),
        (taken.clone(), 4096),
        (d.0.join("missing").join("e"), 4096),
    ] {
        let r = show(unix::create_cache_file(&p, size), |_| "created".into());
        let left = std::fs::metadata(&p).map_or("no file".into(), |m| format!("{} bytes", m.len()));
        writeln!(out, "{} {size}: {r}; {left}", p.strip_prefix(&d.0).unwrap().display()).unwrap();
    }
    out
}

fn a_file_through_create_clone_and_reopen() -> String {
    let d = Dir::new("reopen");
    let p = d.0.join("f");
    let mut out = String::new();
    let sum = |f: &FileStorage| {
        let mut b = vec![0u8; f.size() as usize];
        f.read_at(0, &mut b).unwrap();
        b.chunks(1024).map(|c| format!(" {}", c[0])).collect::<String>()
    };
    let f = FileStorage::create(&p, 8192, 1024).unwrap();
    f.write_at(1024, &[1; 2048]).unwrap();
    let c = f.try_clone().unwrap();
    c.write_at(2048, &[2; 1024]).unwrap();
    f.trim(1024, 1024).unwrap();
    writeln!(out, "{}{}", f.sector_size(), sum(&f)).unwrap();
    drop(f);
    c.write_at(7168, &[3; 1024]).unwrap();
    c.flush().unwrap();
    writeln!(out, "{}{}", c.sector_size(), sum(&c)).unwrap();
    drop(c);
    writeln!(out, "again: {}", show(FileStorage::create(&p, 4096, 1024), |_| "created".into())).unwrap();
    writeln!(out, "{}", sum(&FileStorage::open(&p, 4096).unwrap())).unwrap();
    out
}

fn io_mode_spellings() -> String {
    let texts = ["handles", "handles:2", " handles:2 ", "handles: 2", "handles:+3", "handles:-1", "handles:064"];
    texts
        .iter()
        .chain(&["HANDLES", "overlapped:1"])
        .map(|s| format!("{s:?}: {}\n", IoMode::parse(s, 16).map_or("refused".into(), |m| m.to_string())))
        .collect()
}

pub fn scenarios() -> Vec<(&'static str, fn() -> String)> {
    vec![
        ("power_losses_that_drop_whole_writes", power_losses_that_drop_whole_writes),
        ("power_losses_that_tear_writes", power_losses_that_tear_writes),
        ("ranges_around_the_end_in_every_sector_size", ranges_around_the_end_in_every_sector_size),
        ("cache_files_of_odd_sizes", cache_files_of_odd_sizes),
        ("cache_file_sizes_and_places_refused_at_creation", cache_file_sizes_and_places_refused_at_creation),
        ("a_file_through_create_clone_and_reopen", a_file_through_create_clone_and_reopen),
        ("io_mode_spellings", io_mode_spellings),
    ]
}
