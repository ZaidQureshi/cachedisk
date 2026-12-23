//! `cachedisk backend-check`: tests the volume a drive's settings name,
//! through its backend, against what the engine relies on (the contract at
//! the top of [`crate::backend`]), as far as a program can: its sizes, that
//! reads and writes land where they should (the first and the last sector
//! too), many threads at once, flushes, opening it again and trims; with
//! `--outage`, that it fails and comes back when the person cuts it off and
//! brings it back. Whoever writes a backend runs it until it passes.
//!
//! It writes to the volume, so it refuses one that holds anything unless
//! told that its data may go, and writes zeros where it wrote at the end. What it
//! cannot test is rule 3 itself, that a flushed write survives a power cut
//! of the volume: it only flags flushes too fast to have reached a disk.

use super::{contents_of, Contents, OpenOptions};
use crate::admin::{self, fmt_size};
use crate::lock;
use cachedisk_engine::align::AlignedBuf;
use cachedisk_engine::{NasDevice, Storage};
use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
/// The bytes each stamp covers: the smallest sector there is.
const UNIT: u64 = 512;
/// The smallest volume the checks fit on.
const MIN_SIZE: u64 = 16 * MIB;
/// What each unit a check writes starts with.
const MAGIC: [u8; 8] = *b"cdcheck1";
/// What a read's buffer holds before the read: a read that leaves part of
/// it alone shows up.
const CANARY: u8 = 0xA5;
/// Threads of the check of many threads at once.
const THREADS: usize = 16;
/// Rounds of writes of each of those threads.
const ROUNDS: usize = 4;

pub(crate) fn backend_check(args: &[String]) -> Result<(), String> {
    let (mut yes, mut outage, mut any_bus) = (false, false, false);
    let cfg = admin::parse_args(args, |a, _| {
        match a {
            "--yes-destroy-data" => yes = true,
            "--outage" => outage = true,
            "--any-bus" => any_bus = true,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    let _lock = lock::lock_volume(&cfg)?;
    let backend = cfg.backend.clone();
    let how = OpenOptions { any_bus };
    let (vol, desc) = backend.open(how)?;
    println!("{}: {desc}", admin::noun_line(&cfg));
    let open = || backend.open(how).map(|(s, _)| s);
    let mut say = |f: &Finding| {
        println!("{:<8} {}: {}", f.level.word(), f.check, f.text);
        let _ = io::stdout().flush();
    };
    let mut nonce = [0u8; 8];
    iscsi_target::random::fill(&mut nonce).map_err(|e| format!("cannot get random bytes: {e}"))?;
    let mut ch = Checker::new(vol, &open, u64::from_le_bytes(nonce), &mut say);
    if ch.sizes_step() {
        match ch.contents()? {
            Contents::Blank => println!("Its first and last MiB are blank."),
            other if !yes => {
                return Err(format!(
                    "the {} {}. backend-check writes over parts of it: nothing was written; add \
                     --yes-destroy-data to check it anyway (what it holds is lost)",
                    backend.noun(),
                    held(&other)
                ))
            }
            other => println!("It {}: --yes-destroy-data, so it is written over.", held(&other)),
        }
        ch.run();
        if outage && ch.findings.iter().all(|f| f.level != Level::Failed) {
            // Serve's way to the volume: opened again after an outage.
            ch.close();
            match backend.device(None) {
                Ok((dev, _)) => ch.outage_step(&*dev, &mut ask),
                Err(e) => ch.report(Level::Failed, "outage", format!("cannot open the volume as serve does: {e}")),
            }
        }
        ch.blank_step();
    }
    let failed = ch.findings.iter().filter(|f| f.level == Level::Failed).count();
    let warnings = ch.findings.iter().filter(|f| f.level == Level::Warning).count();
    if failed > 0 {
        return Err(format!(
            "backend-check: {failed} check{} failed; the {} does not meet what cachedisk needs of a volume",
            if failed == 1 { "" } else { "s" },
            backend.noun()
        ));
    }
    let left = if ch.blanked {
        "Where it wrote, the volume holds zeros again: image-format prepares it for a drive."
    } else {
        "It holds test data now: image-format prepares it for a drive."
    };
    match warnings {
        0 => println!("backend-check passed. {left}"),
        1 => println!("backend-check passed, with a warning. {left}"),
        n => println!("backend-check passed, with {n} warnings. {left}"),
    }
    if !outage {
        println!("With --outage it also asks you to cut the volume off and bring it back, and checks both.");
    }
    Ok(())
}

/// "holds cachedisk volume ...", "holds other data (...)".
fn held(c: &Contents) -> String {
    match c {
        Contents::Cachedisk(h) => format!(
            "holds cachedisk volume {} ({:?}, {} virtual disk)",
            h.image_uuid,
            h.label,
            fmt_size(h.virtual_size)
        ),
        other => other.describe(),
    }
}

/// Asks the person at the keyboard to do something, and waits for Enter.
fn ask(text: &str) -> Result<(), String> {
    println!("\n{text}");
    print!("Press Enter once that is done: ");
    let _ = io::stdout().flush();
    let mut line = String::new();
    match io::stdin().lock().read_line(&mut line) {
        Ok(0) => Err("--outage needs someone to press Enter, and standard input is closed".into()),
        Ok(_) => Ok(()),
        Err(e) => Err(format!("cannot read standard input: {e}")),
    }
}

/// How a check came out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Level {
    Ok,
    /// Something a program cannot tell is wrong, but often is.
    Warning,
    Failed,
}

impl Level {
    fn word(self) -> &'static str {
        match self {
            Level::Ok => "ok",
            Level::Warning => "warning",
            Level::Failed => "FAILED",
        }
    }
}

/// One check's outcome.
#[derive(Clone, Debug)]
pub(crate) struct Finding {
    pub level: Level,
    pub check: &'static str,
    pub text: String,
}

/// How long the outage check waits.
pub(crate) struct Limits {
    /// For errors after the volume was cut off.
    pub cut: Duration,
    /// For the volume to open again once it is back.
    pub back: Duration,
    /// For a call made during the outage to return once the volume is back.
    pub answer: Duration,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits { cut: Duration::from_secs(60), back: Duration::from_secs(120), answer: Duration::from_secs(60) }
    }
}

/// What a unit should read as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    /// What the write of this generation put there.
    Stamp(u64),
    /// Zeros, or what that write put there: it was trimmed.
    ZeroOr(u64),
}

/// Where each check writes, in a volume of `size` bytes (at least
/// [`MIN_SIZE`]): none overlaps another.
struct Layout {
    /// 16 stretches of 256 KiB, one per thread, then 256 KiB the threads
    /// share sector by sector.
    threads: u64,
    flush: u64,
    outage: u64,
    /// 2 MiB in the middle of the volume, then a write from a buffer that
    /// is not aligned.
    middle: u64,
    /// 2 MiB, trimmed in parts.
    trim: u64,
    /// The last MiB.
    last: u64,
}

fn layout(size: u64) -> Layout {
    let middle = (size / 2 / MIB * MIB).max(8 * MIB);
    Layout {
        threads: 2 * MIB,
        flush: 7 * MIB,
        outage: 7 * MIB + 512 * KIB,
        middle,
        trim: middle + 5 * MIB,
        last: size - MIB,
    }
}

/// Fills `out` (whole units) with what a write of generation `gen` at
/// `off` puts there: each unit starts with [`MAGIC`], the run's nonce, its
/// own offset and the generation, then bytes that follow from those.
fn stamp(nonce: u64, off: u64, gen: u64, out: &mut [u8]) {
    for (i, u) in out.chunks_mut(UNIT as usize).enumerate() {
        let at = off + i as u64 * UNIT;
        u[..8].copy_from_slice(&MAGIC);
        u[8..16].copy_from_slice(&nonce.to_le_bytes());
        u[16..24].copy_from_slice(&at.to_le_bytes());
        u[24..32].copy_from_slice(&gen.to_le_bytes());
        let mut x = (nonce ^ at.rotate_left(17) ^ gen.rotate_left(41)) | 1;
        for c in u[32..].chunks_mut(8) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            c.copy_from_slice(&x.to_le_bytes()[..c.len()]);
        }
    }
}

/// What a unit at `at` holds, in words, when it is not what `want` says;
/// `None` when it is.
fn wrong(nonce: u64, at: u64, got: &[u8], want: Expect) -> Option<String> {
    let mut b = [0u8; UNIT as usize];
    let is = |g: u64, b: &mut [u8; UNIT as usize]| {
        stamp(nonce, at, g, b);
        got == &b[..]
    };
    let zero = got.iter().all(|&x| x == 0);
    let (fine, g) = match want {
        Expect::Stamp(g) => (is(g, &mut b), g),
        Expect::ZeroOr(g) => (zero || is(g, &mut b), g),
    };
    if fine {
        return None;
    }
    let num = |r: std::ops::Range<usize>| u64::from_le_bytes(got[r].try_into().unwrap());
    let found = if zero {
        "zeros".to_string()
    } else if got.iter().all(|&x| x == CANARY) {
        "what the buffer held before the read: the read did not fill it".to_string()
    } else if got[..8] == MAGIC && num(8..16) == nonce {
        let (off, gen) = (num(16..24), num(24..32));
        if off != at {
            format!("the data of a write to offset {off}")
        } else if gen < g {
            "the data of an earlier write there".to_string()
        } else if gen > g {
            "the data of a later write there".to_string()
        } else {
            "the right write's data, damaged".to_string()
        }
    } else if got[..8] == MAGIC {
        "data an earlier backend-check left".to_string()
    } else {
        "data no write of this check put there".to_string()
    };
    let wanted = match want {
        Expect::Stamp(_) => "the data written there",
        Expect::ZeroOr(_) => "zeros or the data written there (it was trimmed)",
    };
    Some(format!("the 512 bytes at offset {at} hold {found}, not {wanted}"))
}

/// Compares `got`, read at `off`, with what the units that were written
/// should hold; units never written are not compared.
fn compare(nonce: u64, model: &BTreeMap<u64, Expect>, off: u64, got: &[u8]) -> Result<(), String> {
    let (mut first, mut bad, mut seen) = (None, 0u64, 0u64);
    for (i, u) in got.chunks(UNIT as usize).enumerate() {
        let at = off + i as u64 * UNIT;
        let Some(&want) = model.get(&at) else { continue };
        seen += 1;
        if let Some(w) = wrong(nonce, at, u, want) {
            bad += 1;
            first.get_or_insert(w);
        }
    }
    match first {
        None => Ok(()),
        Some(w) if bad == 1 => Err(format!("after a read of {} at {off}: {w}", fmt_size(got.len() as u64))),
        Some(w) => Err(format!(
            "after a read of {} at {off}: {w}; {} more of its {seen} written units are wrong too",
            fmt_size(got.len() as u64),
            bad - 1
        )),
    }
}

fn median(v: &mut [Duration]) -> Duration {
    v.sort();
    v[v.len() / 2]
}

fn fmt_dur(d: Duration) -> String {
    let us = d.as_secs_f64() * 1e6;
    if us < 1000.0 {
        format!("{us:.0} us")
    } else {
        format!("{:.2} ms", us / 1000.0)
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

/// What a check returns: how it came out and what it found, or why it
/// failed.
type Outcome = Result<(Level, String), String>;

/// Runs the checks on one volume.
pub(crate) struct Checker<'a> {
    /// Opens the volume again, as a command that uses it once does.
    open: &'a dyn Fn() -> Result<Arc<dyn Storage>, String>,
    vol: Option<Arc<dyn Storage>>,
    size: u64,
    sector: u64,
    /// This run's own: what earlier runs left differs.
    nonce: u64,
    gen: u64,
    /// What each unit that was written should hold, by offset.
    model: BTreeMap<u64, Expect>,
    say: &'a mut dyn FnMut(&Finding),
    pub findings: Vec<Finding>,
    pub limits: Limits,
    /// Whether what the checks wrote is zeros again.
    pub blanked: bool,
}

impl<'a> Checker<'a> {
    pub fn new(
        vol: Arc<dyn Storage>,
        open: &'a dyn Fn() -> Result<Arc<dyn Storage>, String>,
        nonce: u64,
        say: &'a mut dyn FnMut(&Finding),
    ) -> Checker<'a> {
        Checker {
            open,
            vol: Some(vol),
            size: 0,
            sector: 0,
            nonce,
            gen: 0,
            model: BTreeMap::new(),
            say,
            findings: Vec::new(),
            limits: Limits::default(),
            blanked: false,
        }
    }

    pub fn report(&mut self, level: Level, check: &'static str, text: String) {
        let f = Finding { level, check, text };
        (self.say)(&f);
        self.findings.push(f);
    }

    /// Runs a check and reports it; whether it did not fail.
    fn step(&mut self, check: &'static str, f: fn(&mut Self) -> Outcome) -> bool {
        let (level, text) = f(self).unwrap_or_else(|e| (Level::Failed, e));
        self.report(level, check, text);
        level != Level::Failed
    }

    /// The sizes: whether the other checks can run.
    pub fn sizes_step(&mut self) -> bool {
        self.step("sizes", Self::sizes)
    }

    /// The checks that write, once the sizes passed and the volume may be
    /// written.
    pub fn run(&mut self) {
        self.step("reads and writes", Self::placement);
        self.step("threads", Self::threads);
        self.step("flushes", Self::flushes);
        self.step("opening again", Self::reopen);
        if self.vol.is_some() {
            self.step("trims", Self::trims);
        }
    }

    /// Lets go of the volume.
    pub fn close(&mut self) {
        self.vol = None;
    }

    pub fn outage_step(&mut self, dev: &dyn NasDevice, ask: &mut dyn FnMut(&str) -> Result<(), String>) {
        let (level, text) = self.outage(dev, ask).unwrap_or_else(|e| (Level::Failed, e));
        self.report(level, "outage", text);
    }

    /// Writes zeros over everything the checks wrote, and flushes: a
    /// volume that was all zeros before is all zeros again, and any reads
    /// as blank.
    pub fn blank_step(&mut self) {
        if self.model.is_empty() {
            return;
        }
        if self.vol.is_none() {
            match (self.open)() {
                Ok(v) => self.vol = Some(v),
                Err(_) => return,
            }
        }
        let l = layout(self.size);
        let spans = [(0, 8 * MIB), (l.middle, 3 * MIB), (l.trim, 2 * MIB), (l.last, MIB)];
        let zeros = AlignedBuf::zeroed(MIB as usize);
        let v = self.vol().clone();
        let r = spans
            .iter()
            .flat_map(|&(off, len)| (off..off + len).step_by(MIB as usize))
            .try_for_each(|at| v.write_at(at, &zeros))
            .and_then(|_| v.flush());
        match r {
            Ok(()) => self.blanked = true,
            Err(e) => self.report(Level::Failed, "blank again", format!("cannot write zeros where it wrote: {e}")),
        }
    }

    fn vol(&self) -> &Arc<dyn Storage> {
        self.vol.as_ref().expect("the volume is open")
    }

    /// What the volume holds, from its first and last MiB.
    pub fn contents(&self) -> Result<Contents, String> {
        let mut first = AlignedBuf::zeroed(MIB as usize);
        let mut last = AlignedBuf::zeroed(MIB as usize);
        let v = self.vol();
        v.read_at(0, &mut first)
            .and_then(|_| v.read_at(self.size - MIB, &mut last))
            .map_err(|e| format!("cannot read the volume: {e}"))?;
        Ok(contents_of(&first, &last, self.sector as usize))
    }

    fn next_gen(&mut self) -> u64 {
        self.gen += 1;
        self.gen
    }

    fn expect(&mut self, off: u64, len: u64, e: Expect) {
        for u in (off..off + len).step_by(UNIT as usize) {
            self.model.insert(u, e);
        }
    }

    /// Writes data of a new generation over `len` bytes at `off`, and notes
    /// what they should read as.
    fn write(&mut self, off: u64, len: u64) -> Result<Duration, String> {
        let gen = self.next_gen();
        let mut b = AlignedBuf::zeroed(len as usize);
        stamp(self.nonce, off, gen, &mut b);
        let t = Instant::now();
        self.vol().write_at(off, &b).map_err(|e| format!("a write of {} at {off} failed: {e}", fmt_size(len)))?;
        let took = t.elapsed();
        self.expect(off, len, Expect::Stamp(gen));
        Ok(took)
    }

    /// Reads `len` bytes at `off` in one call into a buffer full of
    /// [`CANARY`], and compares what was written there.
    fn read(&self, off: u64, len: u64) -> Result<(), String> {
        let mut b = AlignedBuf::zeroed(len as usize);
        b.fill(CANARY);
        self.vol().read_at(off, &mut b).map_err(|e| format!("a read of {} at {off} failed: {e}", fmt_size(len)))?;
        compare(self.nonce, &self.model, off, &b)
    }

    fn flush(&self) -> Result<Duration, String> {
        let t = Instant::now();
        self.vol().flush().map_err(|e| format!("a flush failed: {e}"))?;
        Ok(t.elapsed())
    }

    /// Reads everything that was written, in reads of up to 1 MiB.
    fn verify_all(&self) -> Result<u64, String> {
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        for &u in self.model.keys() {
            match ranges.last_mut() {
                Some((s, e)) if *e == u && *e - *s < MIB => *e += UNIT,
                _ => ranges.push((u, u + UNIT)),
            }
        }
        for &(s, e) in &ranges {
            self.read(s, e - s)?;
        }
        Ok(ranges.iter().map(|(s, e)| e - s).sum())
    }

    fn sizes(&mut self) -> Outcome {
        let v = self.vol();
        let (size, s) = (v.size(), v.sector_size() as u64);
        if !s.is_power_of_two() || !(512..=4096).contains(&s) {
            return Err(format!("its sector size is {s} bytes; it must be 512, 1024, 2048 or 4096"));
        }
        if size % s != 0 {
            return Err(format!("its size, {size} bytes, is not a whole number of {s}-byte sectors"));
        }
        if size < MIN_SIZE {
            return Err(format!("it holds {}; backend-check needs at least {}", fmt_size(size), fmt_size(MIN_SIZE)));
        }
        (self.size, self.sector) = (size, s);
        Ok((Level::Ok, format!("{} ({size} bytes) in {s}-byte sectors", fmt_size(size))))
    }

    /// Writes and reads at the edges and in the middle, of several sizes,
    /// and through buffers that are not aligned.
    fn placement(&mut self) -> Outcome {
        let (size, s) = (self.size, self.sector);
        let l = layout(size);
        self.write(0, s)?;
        self.write(s, 64 * KIB)?;
        self.write(size - s, s)?;
        self.write(l.last + s, MIB - 2 * s)?;
        self.write(l.middle, 2 * MIB)?;
        let mut rng = Rng(self.nonce | 1);
        let span = 2 * MIB / s;
        for _ in 0..32 {
            self.write(l.middle + s * rng.below(span), s)?;
        }
        // From a buffer at an odd address: the engine's buffers are not
        // always aligned.
        let odd = l.middle + 2 * MIB;
        let len = 16 * s;
        let gen = self.next_gen();
        let mut v = vec![0u8; len as usize + 1];
        stamp(self.nonce, odd, gen, &mut v[1..]);
        self.vol()
            .write_at(odd, &v[1..])
            .map_err(|e| format!("a write from a buffer that is not aligned failed: {e}"))?;
        self.expect(odd, len, Expect::Stamp(gen));

        self.read(0, 128 * KIB)?;
        self.read(0, s)?;
        self.read(size - s, s)?;
        self.read(l.last, MIB)?;
        self.read(l.middle, 2 * MIB)?;
        for _ in 0..64 {
            self.read(l.middle + s * rng.below(span), s)?;
        }
        // Across 64 KiB boundaries, where requests are often split.
        for k in 1..8 {
            self.read(l.middle + k * 64 * KIB - s, 3 * s)?;
        }
        let mut v = vec![CANARY; len as usize + 1];
        self.vol()
            .read_at(odd, &mut v[1..])
            .map_err(|e| format!("a read into a buffer that is not aligned failed: {e}"))?;
        compare(self.nonce, &self.model, odd, &v[1..])?;
        Ok((
            Level::Ok,
            "they land where they should: the first and the last sector, 2 MiB in one request, single sectors, \
             and buffers that are not aligned"
                .into(),
        ))
    }

    /// Many threads at once, each in a stretch of its own and in sectors
    /// between the others' sectors; after each round, one thread reads it
    /// all (a later round would hide a write an earlier one lost).
    fn threads(&mut self) -> Outcome {
        let base = layout(self.size).threads;
        let s = self.sector;
        let chunk = 256 * KIB;
        let shared = base + THREADS as u64 * chunk;
        let shared_len = 256 * KIB;
        let end = shared + shared_len;
        let gens = Arc::new(AtomicU64::new(self.gen + 1));
        let nonce = self.nonce;
        let (mut writes, mut reads) = (0, 0);
        for round in 0..ROUNDS as u64 {
            let workers: Vec<_> = (0..THREADS as u64)
                .map(|t| {
                    let vol = self.vol().clone();
                    let gens = gens.clone();
                    thread::spawn(move || -> Result<(BTreeMap<u64, Expect>, u64, u64), String> {
                        let mut rng = Rng((nonce ^ (round * 64 + t + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)) | 1);
                        let mut model = BTreeMap::new();
                        let (mut writes, mut reads) = (0, 0);
                        let mut put = |model: &mut BTreeMap<u64, Expect>, off: u64, len: u64| {
                            let gen = gens.fetch_add(1, Relaxed);
                            let mut b = AlignedBuf::zeroed(len as usize);
                            stamp(nonce, off, gen, &mut b);
                            vol.write_at(off, &b).map_err(|e| {
                                format!("thread {t}: a write of {} at {off} failed: {e}", fmt_size(len))
                            })?;
                            for u in (off..off + len).step_by(UNIT as usize) {
                                model.insert(u, Expect::Stamp(gen));
                            }
                            writes += 1;
                            Ok::<_, String>(())
                        };
                        // Its sectors among the others' first, while every
                        // thread is at it.
                        let mut j = t;
                        while j * s < shared_len {
                            put(&mut model, shared + j * s, s)?;
                            j += THREADS as u64;
                        }
                        let own = base + t * chunk;
                        for _ in 0..4 {
                            let len = s * (1 + rng.below((64 * KIB / s).max(1)));
                            let off = own + s * rng.below((chunk - len) / s + 1);
                            put(&mut model, off, len)?;
                            // What a thread wrote, it reads back at once.
                            let mut r = AlignedBuf::zeroed(len as usize);
                            r.fill(CANARY);
                            vol.read_at(off, &mut r)
                                .map_err(|e| format!("thread {t}: a read of {} at {off} failed: {e}", fmt_size(len)))?;
                            reads += 1;
                            compare(nonce, &model, off, &r)
                                .map_err(|e| format!("thread {t} read back its own write at once: {e}"))?;
                        }
                        Ok((model, writes, reads))
                    })
                })
                .collect();
            let mut failed = None;
            for w in workers {
                match w.join() {
                    Ok(Ok((m, w, r))) => {
                        self.model.extend(m);
                        writes += w;
                        reads += r;
                    }
                    Ok(Err(e)) => {
                        failed.get_or_insert(e);
                    }
                    Err(_) => {
                        failed.get_or_insert("a thread panicked".to_string());
                    }
                }
            }
            self.gen = gens.load(Relaxed);
            if let Some(e) = failed {
                return Err(e);
            }
            for off in (base..end).step_by(chunk as usize) {
                self.read(off, chunk.min(end - off))
                    .map_err(|e| format!("one thread read it all after round {} of {ROUNDS}: {e}", round + 1))?;
            }
        }
        Ok((
            Level::Ok,
            format!(
                "{THREADS} threads at once, {writes} writes and {reads} reads, the threads' sectors side by side: \
                 the same results as one thread"
            ),
        ))
    }

    /// Flushes return, and take longer than a plain write.
    fn flushes(&mut self) -> Outcome {
        let l = layout(self.size);
        let small = self.sector.max(4 * KIB);
        let at = |i: u64| l.flush + i * small;
        for i in 0..2 {
            self.write(at(i), small)?;
            self.flush()?;
        }
        let mut plain = Vec::new();
        for i in 0..16 {
            plain.push(self.write(at(i), small)?);
        }
        let mut flushes = Vec::new();
        for i in 16..32 {
            self.write(at(i), small)?;
            flushes.push(self.flush()?);
        }
        // With nothing to flush, too.
        self.flush()?;
        let (w, f) = (median(&mut plain), median(&mut flushes));
        let text = format!("a write of {} takes {}, a flush after it {}", fmt_size(small), fmt_dur(w), fmt_dur(f));
        if f <= w.max(Duration::from_micros(20)) {
            return Ok((
                Level::Warning,
                format!(
                    "{text}: no longer than the write. Either the volume keeps what it took through a power cut \
                     (as a disk with power-loss protection does), or flushes do not reach stable storage, and a \
                     power cut can lose writes the drive took for safe (as with a NAS volume whose sync writes \
                     are turned off). Make sure it is the first"
                ),
            ));
        }
        Ok((Level::Ok, text))
    }

    /// Lets go of the volume and opens it again: the same volume, with
    /// everything written so far.
    fn reopen(&mut self) -> Outcome {
        self.flush()?;
        let (size, sector) = (self.size, self.sector);
        self.vol = None;
        let v = (self.open)().map_err(|e| format!("cannot open the volume again: {e}"))?;
        let (s2, sec2) = (v.size(), v.sector_size() as u64);
        self.vol = Some(v);
        if (s2, sec2) != (size, sector) {
            return Err(format!(
                "opened again, it has {s2} bytes in {sec2}-byte sectors, not {size} bytes in {sector}-byte sectors"
            ));
        }
        let n = self.verify_all().map_err(|e| format!("opened again, it lost writes: {e}"))?;
        Ok((Level::Ok, format!("the same size, and all {} written so far is there", fmt_size(n))))
    }

    /// Trims leave zeros or the old data, only where they reach.
    fn trims(&mut self) -> Outcome {
        let l = layout(self.size);
        let s = self.sector;
        self.write(l.trim, 2 * MIB)?;
        self.flush()?;
        let ranges = [(l.trim + 256 * KIB, MIB), (l.trim + 3 * MIB / 2 + 3 * s, 5 * s)];
        let mut failed = None;
        for (off, len) in ranges {
            match self.vol().trim(off, len) {
                Ok(()) => {
                    for u in (off..off + len).step_by(UNIT as usize) {
                        if let Some(Expect::Stamp(g)) = self.model.get(&u).copied() {
                            self.model.insert(u, Expect::ZeroOr(g));
                        }
                    }
                }
                Err(e) => {
                    failed.get_or_insert(e);
                }
            }
        }
        self.read(l.trim, 2 * MIB).map_err(|e| format!("after trims: {e}"))?;
        if let Some(e) = failed {
            return Ok((
                Level::Warning,
                format!("a trim failed ({e}), and left the data as it was: the drive's trims never free space on the volume"),
            ));
        }
        let (off, len) = ranges[0];
        let mut b = AlignedBuf::zeroed(len as usize);
        self.vol().read_at(off, &mut b).map_err(|e| format!("a read of {} at {off} failed: {e}", fmt_size(len)))?;
        let units = len / UNIT;
        let zeros = b.chunks(UNIT as usize).filter(|u| u.iter().all(|&x| x == 0)).count() as u64;
        let how = match zeros {
            0 => "read as before (the volume takes trims as advice, or drops them)".to_string(),
            z if z == units => "read as zeros".to_string(),
            z => format!("read as zeros in {z} of {units} places, and as before in the rest"),
        };
        Ok((Level::Ok, format!("trimmed sectors {how}, and nothing else changed")))
    }

    /// The person cuts the volume off and brings it back: calls fail (or
    /// stop answering) while it is away; it opens again, as serve opens it,
    /// with what was flushed before the cut.
    fn outage(&mut self, dev: &dyn NasDevice, ask: &mut dyn FnMut(&str) -> Result<(), String>) -> Outcome {
        let l = layout(self.size);
        let s = self.sector;
        let old = dev.open().map_err(|e| format!("cannot open the volume as serve does: {e}"))?;
        self.vol = Some(old.clone());
        self.write(l.outage, 64 * KIB)?;
        self.flush()?;
        ask("Cut the volume off now, the way it fails for real: pull the disk out, turn the NAS off or unplug its \
             network, or stop the server.")?;
        // Calls through the old handle, on a thread of their own: they may
        // not answer at all while the volume is away.
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let ended = Arc::new(AtomicBool::new(false));
        let gen = self.next_gen();
        {
            let (vol, stop, ended, nonce, cut) =
                (old.clone(), stop.clone(), ended.clone(), self.nonce, self.limits.cut);
            let at = l.outage + 64 * KIB;
            thread::spawn(move || {
                let start = Instant::now();
                let mut b = AlignedBuf::zeroed(s as usize);
                stamp(nonce, at, gen, &mut b);
                let mut r = AlignedBuf::zeroed(64 * KIB as usize);
                let outcome = loop {
                    let res =
                        vol.write_at(at, &b).and_then(|_| vol.flush()).and_then(|_| vol.read_at(at - 64 * KIB, &mut r));
                    if let Err(e) = res {
                        break Some(e.to_string());
                    }
                    if start.elapsed() > cut || stop.load(Relaxed) {
                        break None;
                    }
                    thread::sleep(Duration::from_millis(100));
                };
                let _ = tx.send(outcome);
                ended.store(true, Relaxed);
            });
        }
        let during = match rx.recv_timeout(self.limits.cut + self.limits.answer) {
            Ok(Some(e)) => format!("calls failed while it was away ({e})"),
            Ok(None) => {
                stop.store(true, Relaxed);
                return Err(format!(
                    "for {} s after the cut, writes, flushes and reads still succeeded: either the volume was not \
                     cut off, or its backend hides an outage, and a flush that succeeds then is no promise",
                    self.limits.cut.as_secs()
                ));
            }
            Err(_) => "calls stopped answering while it was away (the engine gives up on them at its deadlines)".into(),
        };
        ask("Bring the volume back now: plug the disk in, turn the NAS on or plug its network in, or start the \
             server.")?;
        // Opened again as the engine does, while the old handle is still
        // held.
        let start = Instant::now();
        let new = loop {
            match dev.open() {
                Ok(v) => break v,
                Err(e) if start.elapsed() >= self.limits.back => {
                    stop.store(true, Relaxed);
                    return Err(format!(
                        "the volume did not open again within {} s of coming back: {e}",
                        self.limits.back.as_secs()
                    ));
                }
                Err(_) => thread::sleep(Duration::from_millis(500)),
            }
        };
        let back = start.elapsed().as_secs_f64();
        stop.store(true, Relaxed);
        self.vol = Some(new);
        drop(old);
        self.read(l.outage, 64 * KIB).map_err(|e| format!("once it was back: {e}"))?;
        self.write(l.outage + 128 * KIB, 64 * KIB)?;
        self.flush()?;
        self.read(l.outage + 128 * KIB, 64 * KIB)?;
        let t = Instant::now();
        while !ended.load(Relaxed) && t.elapsed() < self.limits.answer {
            thread::sleep(Duration::from_millis(50));
        }
        let text = format!(
            "{during}; it opened again {back:.0} s after it was back, with all that was flushed before the cut"
        );
        if !ended.load(Relaxed) {
            return Ok((
                Level::Warning,
                format!(
                    "{text}. But a call made while it was away had not returned {} s later: the engine sends no \
                     new write until such a call returns",
                    self.limits.answer.as_secs()
                ),
            ));
        }
        Ok((Level::Ok, text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cachedisk_engine::MemStorage;
    use std::sync::Mutex;

    /// Runs every check but the outage; the findings by check.
    fn run(vol: Arc<dyn Storage>, open: &dyn Fn() -> Result<Arc<dyn Storage>, String>) -> Vec<Finding> {
        let mut say = |f: &Finding| eprintln!("{:<8} {}: {}", f.level.word(), f.check, f.text);
        let mut ch = Checker::new(vol, open, 0x5EED_0123_4567_89AB, &mut say);
        if ch.sizes_step() {
            assert_eq!(ch.contents().unwrap(), Contents::Blank);
            ch.run();
            ch.blank_step();
            if ch.findings.iter().all(|f| f.level != Level::Failed) {
                assert!(ch.blanked);
                assert_eq!(ch.contents().unwrap(), Contents::Blank, "it reads as blank again");
            }
        }
        ch.findings
    }

    fn level(f: &[Finding], check: &str) -> Option<Level> {
        f.iter().find(|x| x.check == check).map(|x| x.level)
    }

    fn text<'a>(f: &'a [Finding], check: &str) -> &'a str {
        f.iter().find(|x| x.check == check).map_or("", |x| x.text.as_str())
    }

    /// A volume that is always the same memory.
    fn same(m: Arc<dyn Storage>) -> impl Fn() -> Result<Arc<dyn Storage>, String> {
        move || Ok(m.clone())
    }

    #[test]
    fn a_good_volume_passes_and_its_instant_flushes_are_flagged() {
        let m: Arc<dyn Storage> = Arc::new(MemStorage::new(32 * MIB, 512));
        let f = run(m.clone(), &same(m.clone()));
        assert!(f.iter().all(|x| x.level != Level::Failed), "{f:?}");
        for c in ["sizes", "reads and writes", "threads", "opening again", "trims"] {
            assert_eq!(level(&f, c), Some(Level::Ok), "{c}");
        }
        assert!(text(&f, "sizes").starts_with("32.0 MiB (33554432 bytes) in 512-byte sectors"));
        // Memory forgets everything at a power cut: its flushes do nothing.
        assert_eq!(level(&f, "flushes"), Some(Level::Warning));
        assert!(text(&f, "flushes").contains("no longer than the write"));
        assert!(text(&f, "trims").contains("read as zeros"), "{}", text(&f, "trims"));
        // What was all zeros is all zeros again.
        let mut b = AlignedBuf::zeroed((32 * MIB) as usize);
        m.read_at(0, &mut b).unwrap();
        assert!(b.iter().all(|&x| x == 0));
        // 4 KiB sectors, and the smallest volume.
        let m: Arc<dyn Storage> = Arc::new(MemStorage::new(MIN_SIZE, 4096));
        let f = run(m.clone(), &same(m));
        assert!(f.iter().all(|x| x.level != Level::Failed), "{f:?}");
        assert_eq!(f.len(), 6, "{f:?}");
    }

    #[test]
    fn sizes_that_do_not_fit_stop_the_check_before_any_write() {
        let m: Arc<dyn Storage> = Arc::new(MemStorage::new(8 * MIB, 512));
        let f = run(m.clone(), &same(m.clone()));
        assert_eq!((f.len(), f[0].level), (1, Level::Failed), "{f:?}");
        assert!(f[0].text.contains("needs at least 16.0 MiB"), "{}", f[0].text);
        let mut b = vec![1u8; 512];
        m.read_at(0, &mut b).unwrap();
        assert_eq!(b, vec![0u8; 512], "nothing was written");
        let odd: Arc<dyn Storage> = Arc::new(Odd(MemStorage::new(32 * MIB, 512)));
        let f = run(odd.clone(), &same(odd));
        assert_eq!((f.len(), f[0].level), (1, Level::Failed), "{f:?}");
        assert!(f[0].text.contains("sector size is 520 bytes"), "{}", f[0].text);
    }

    /// Says its sectors are 520 bytes.
    struct Odd(MemStorage);

    impl Storage for Odd {
        fn size(&self) -> u64 {
            self.0.size()
        }
        fn sector_size(&self) -> u32 {
            520
        }
        fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
            self.0.read_at(off, buf)
        }
        fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
            self.0.write_at(off, buf)
        }
        fn flush(&self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A volume with a fault: `Fake::with(fault)`.
    struct Fake {
        mem: MemStorage,
        fault: Fault,
        /// The read-modify-write of [`Fault::Racy`]: no lock.
        sleep: Duration,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Fault {
        /// Writes from 8 MiB on land one sector early.
        Shifted,
        /// Reads of more than 4 KiB fill only half the buffer.
        Short,
        /// Writes go through 4 KiB blocks, read and written back whole,
        /// with no lock (and slowly, for single sectors): writes of sectors
        /// side by side undo each other.
        Racy,
        /// A write takes 300 us, a flush nothing: it does not reach a disk.
        NoFlush,
        /// A write takes 30 us, a flush 3 ms.
        RealFlush,
        /// Flushes fail.
        FailingFlush,
        /// Trims fill with 0xFF.
        BadTrim,
        /// Trims fail.
        TrimError,
    }

    impl Fake {
        fn with(fault: Fault) -> Arc<dyn Storage> {
            Arc::new(Fake { mem: MemStorage::new(32 * MIB, 512), fault, sleep: Duration::from_micros(50) })
        }
    }

    impl Storage for Fake {
        fn size(&self) -> u64 {
            self.mem.size()
        }
        fn sector_size(&self) -> u32 {
            512
        }
        fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
            if self.fault == Fault::Short && buf.len() > 4096 {
                let half = buf.len() / 2;
                return self.mem.read_at(off, &mut buf[..half]);
            }
            self.mem.read_at(off, buf)
        }
        fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
            match self.fault {
                Fault::Shifted if off >= 8 * MIB => self.mem.write_at(off - 512, buf),
                Fault::Racy => {
                    for (i, piece) in buf.chunks(512).enumerate() {
                        let at = off + i as u64 * 512;
                        let block = at / 4096 * 4096;
                        let mut b = vec![0u8; 4096];
                        self.mem.read_at(block, &mut b)?;
                        // Slow where sectors of other threads are near.
                        if buf.len() == 512 {
                            thread::sleep(self.sleep);
                        }
                        let o = (at - block) as usize;
                        b[o..o + 512].copy_from_slice(piece);
                        self.mem.write_at(block, &b)?;
                    }
                    Ok(())
                }
                Fault::NoFlush => {
                    thread::sleep(Duration::from_micros(300));
                    self.mem.write_at(off, buf)
                }
                Fault::RealFlush => {
                    thread::sleep(Duration::from_micros(30));
                    self.mem.write_at(off, buf)
                }
                _ => self.mem.write_at(off, buf),
            }
        }
        fn flush(&self) -> io::Result<()> {
            match self.fault {
                Fault::FailingFlush => Err(io::Error::other("the cache could not be flushed")),
                Fault::RealFlush => {
                    thread::sleep(Duration::from_millis(3));
                    Ok(())
                }
                _ => Ok(()),
            }
        }
        fn trim(&self, off: u64, len: u64) -> io::Result<()> {
            match self.fault {
                Fault::BadTrim => self.mem.write_at(off, &vec![0xFF; len as usize]),
                Fault::TrimError => Err(io::Error::other("trim is not supported")),
                _ => self.mem.trim(off, len),
            }
        }
    }

    fn with(fault: Fault) -> Vec<Finding> {
        let v = Fake::with(fault);
        run(v.clone(), &same(v))
    }

    #[test]
    fn writes_that_land_elsewhere_fail() {
        let f = with(Fault::Shifted);
        // The last sector's write went one sector early.
        assert_eq!(level(&f, "reads and writes"), Some(Level::Failed));
        assert_eq!(
            text(&f, "reads and writes"),
            "after a read of 512 bytes at 33553920: the 512 bytes at offset 33553920 hold zeros, not the data \
             written there"
        );
        // And the 2 MiB written in the middle, opened again.
        assert!(text(&f, "opening again").contains("hold the data of a write to offset 16777728"), "{f:?}");
    }

    #[test]
    fn reads_that_fill_part_of_the_buffer_fail() {
        let f = with(Fault::Short);
        assert_eq!(level(&f, "reads and writes"), Some(Level::Failed));
        assert!(text(&f, "reads and writes").contains("the read did not fill it"), "{f:?}");
    }

    #[test]
    fn writes_that_undo_each_other_from_several_threads_fail() {
        let f = with(Fault::Racy);
        assert_eq!(level(&f, "reads and writes"), Some(Level::Ok), "one thread is fine: {f:?}");
        assert_eq!(level(&f, "threads"), Some(Level::Failed), "{f:?}");
        let t = text(&f, "threads");
        assert!(t.contains("the data of an earlier write there") || t.contains("hold zeros"), "{t}");
    }

    #[test]
    fn flushes_too_fast_for_a_disk_are_flagged_and_failing_ones_fail() {
        let f = with(Fault::NoFlush);
        assert_eq!(level(&f, "flushes"), Some(Level::Warning), "{f:?}");
        let f = with(Fault::RealFlush);
        assert_eq!(level(&f, "flushes"), Some(Level::Ok), "{f:?}");
        assert!(text(&f, "flushes").contains("a flush after it"), "{f:?}");
        let f = with(Fault::FailingFlush);
        assert_eq!(level(&f, "flushes"), Some(Level::Failed));
        assert!(text(&f, "flushes").contains("a flush failed: the cache could not be flushed"), "{f:?}");
    }

    #[test]
    fn trims_must_leave_zeros_or_the_old_data() {
        let f = with(Fault::BadTrim);
        assert_eq!(level(&f, "trims"), Some(Level::Failed));
        assert!(text(&f, "trims").contains("not zeros or the data written there"), "{f:?}");
        let f = with(Fault::TrimError);
        assert_eq!(level(&f, "trims"), Some(Level::Warning), "{f:?}");
        assert!(text(&f, "trims").contains("trim is not supported"), "{f:?}");
    }

    #[test]
    fn a_volume_that_forgets_when_opened_again_fails() {
        let first: Arc<dyn Storage> = Arc::new(MemStorage::new(32 * MIB, 512));
        let fresh = || Ok(Arc::new(MemStorage::new(32 * MIB, 512)) as Arc<dyn Storage>);
        let f = run(first, &fresh);
        assert_eq!(level(&f, "opening again"), Some(Level::Failed));
        assert!(text(&f, "opening again").contains("it lost writes"), "{f:?}");
        let smaller = || Ok(Arc::new(MemStorage::new(16 * MIB, 512)) as Arc<dyn Storage>);
        let f = run(Arc::new(MemStorage::new(32 * MIB, 512)), &smaller);
        assert!(text(&f, "opening again").contains("not 33554432 bytes"), "{f:?}");
        let gone = || Err("no such volume".to_string());
        let f = run(Arc::new(MemStorage::new(32 * MIB, 512)), &gone);
        assert_eq!(text(&f, "opening again"), "cannot open the volume again: no such volume");
        assert_eq!(level(&f, "trims"), None, "nothing to check without the volume");
    }

    #[test]
    fn the_file_backend_passes() {
        use crate::backend::{file, BackendKind, Settings};
        use crate::names::Names;
        use cachedisk_engine::IoMode;
        let p = std::env::temp_dir().join(format!("cachedisk-check-{}.img", std::process::id()));
        std::fs::File::create(&p).unwrap().set_len(24 * MIB).unwrap();
        let values = BTreeMap::from([("nas_path", p.display().to_string()), ("nas_sector", "512".into())]);
        let s = Settings::new(values, std::path::Path::new("/"), Names::Cachedisk, IoMode::Overlapped);
        let b = file::KIND.configure(&s).unwrap();
        let open = || b.open(OpenOptions::default()).map(|(s, _)| s);
        let f = run(open().unwrap(), &open);
        assert!(f.iter().all(|x| x.level != Level::Failed), "{f:?}");
        std::fs::remove_file(&p).unwrap();
    }

    /// The nbd backend on the test server, which answers out of order and
    /// takes at most 256 KiB per request.
    fn nbd(s: &crate::backend::nbd::testserver::Server) -> Arc<dyn crate::backend::Backend> {
        use crate::backend::{nbd, BackendKind, Settings};
        use crate::names::Names;
        use cachedisk_engine::IoMode;
        let values = BTreeMap::from([
            ("nbd_address", s.addr.to_string()),
            ("nbd_export", "check".into()),
            ("nbd_settle", "0".into()),
        ]);
        let set = Settings::new(values, std::path::Path::new("/"), Names::Cachedisk, IoMode::Overlapped);
        nbd::KIND.configure(&set).unwrap()
    }

    #[test]
    fn the_nbd_backend_passes() {
        use crate::backend::nbd::testserver::{Server, Vol};
        let s = Server::start(vec![Vol::new("check", 24 * MIB).block(512, 4096, 256 << 10)]);
        s.f.delay_us.store(300, Relaxed);
        let b = nbd(&s);
        let open = || b.open(OpenOptions::default()).map(|(s, _)| s);
        let f = run(open().unwrap(), &open);
        assert!(f.iter().all(|x| x.level != Level::Failed), "{f:?}");
        assert_eq!(level(&f, "trims"), Some(Level::Ok), "{f:?}");
        assert!(s.out_of_order() > 0);
    }

    #[test]
    fn an_nbd_server_that_crashes_comes_back_with_what_was_flushed() {
        use crate::backend::nbd::testserver::{Server, Vol};
        let s = Server::start(vec![Vol::new("check", 24 * MIB)]);
        let b = nbd(&s);
        let open = || b.open(OpenOptions::default()).map(|(s, _)| s);
        let mut say = |f: &Finding| eprintln!("{:<8} {}: {}", f.level.word(), f.check, f.text);
        let mut ch = Checker::new(open().unwrap(), &open, 5, &mut say);
        ch.limits =
            Limits { cut: Duration::from_secs(2), back: Duration::from_secs(5), answer: Duration::from_secs(2) };
        assert!(ch.sizes_step());
        ch.close();
        let (dev, _) = b.device(None).unwrap();
        let mut asked = 0;
        let mut ask = |_: &str| {
            asked += 1;
            // Cut: the server crashes and stays away; then it is back.
            s.f.away.store(asked == 1, Relaxed);
            if asked == 1 {
                s.crash();
            }
            Ok(())
        };
        ch.outage_step(&*dev, &mut ask);
        let f = ch.findings.pop().unwrap();
        assert_eq!(f.level, Level::Ok, "{f:?}");
        assert!(f.text.starts_with("calls failed while it was away (the connection to the NBD server"), "{}", f.text);
    }

    /// A volume that can be cut off: while `cut`, its calls fail, or wait,
    /// or go on as if nothing happened.
    struct Cuttable {
        mem: Arc<MemStorage>,
        cut: Arc<AtomicBool>,
        how: Cut,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Cut {
        Fails,
        Waits,
        Hides,
    }

    impl Cuttable {
        fn gate(&self) -> io::Result<()> {
            match self.how {
                Cut::Fails if self.cut.load(Relaxed) => Err(io::Error::other("the device is gone")),
                Cut::Waits => {
                    while self.cut.load(Relaxed) {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Ok(())
                }
                _ => Ok(()),
            }
        }
    }

    impl Storage for Cuttable {
        fn size(&self) -> u64 {
            self.mem.size()
        }
        fn sector_size(&self) -> u32 {
            512
        }
        fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
            self.gate()?;
            self.mem.read_at(off, buf)
        }
        fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
            self.gate()?;
            self.mem.write_at(off, buf)
        }
        fn flush(&self) -> io::Result<()> {
            self.gate()
        }
    }

    /// Serve's way to a [`Cuttable`]: it cannot be opened while cut; when
    /// `forgets`, it comes back empty.
    struct Dev {
        mem: Mutex<Arc<MemStorage>>,
        cut: Arc<AtomicBool>,
        how: Cut,
        forgets: bool,
        opens: AtomicU64,
    }

    impl NasDevice for Dev {
        fn open(&self) -> io::Result<Arc<dyn Storage>> {
            if self.cut.load(Relaxed) && self.how != Cut::Hides {
                return Err(io::Error::other("no such device"));
            }
            if self.opens.fetch_add(1, Relaxed) > 0 && self.forgets {
                *self.mem.lock().unwrap() = Arc::new(MemStorage::new(32 * MIB, 512));
            }
            let mem = self.mem.lock().unwrap().clone();
            Ok(Arc::new(Cuttable { mem, cut: self.cut.clone(), how: self.how }))
        }
    }

    fn outage(how: Cut, forgets: bool) -> Finding {
        let mem = Arc::new(MemStorage::new(32 * MIB, 512));
        let cut = Arc::new(AtomicBool::new(false));
        let dev = Dev { mem: Mutex::new(mem.clone()), cut: cut.clone(), how, forgets, opens: AtomicU64::new(0) };
        let open = || dev.open().map_err(|e| e.to_string());
        let mut say = |f: &Finding| eprintln!("{:<8} {}: {}", f.level.word(), f.check, f.text);
        let mut ch = Checker::new(open().unwrap(), &open, 3, &mut say);
        ch.limits = Limits {
            cut: Duration::from_millis(500),
            back: Duration::from_secs(2),
            answer: Duration::from_millis(500),
        };
        assert!(ch.sizes_step());
        ch.close();
        let mut asked = Vec::new();
        let mut ask = |t: &str| {
            asked.push(t.to_string());
            // Cut first, then back.
            cut.store(asked.len() == 1, Relaxed);
            Ok(())
        };
        ch.outage_step(&dev, &mut ask);
        assert_eq!(asked.len(), if how == Cut::Hides { 1 } else { 2 }, "{asked:?}");
        assert!(asked[0].starts_with("Cut the volume off now"));
        ch.findings.pop().unwrap()
    }

    #[test]
    fn a_volume_cut_off_must_fail_and_come_back_with_what_was_flushed() {
        let f = outage(Cut::Fails, false);
        assert_eq!(f.level, Level::Ok, "{f:?}");
        assert!(f.text.starts_with("calls failed while it was away (the device is gone)"), "{}", f.text);
        let f = outage(Cut::Waits, false);
        assert_eq!(f.level, Level::Ok, "{f:?}");
        assert!(f.text.starts_with("calls stopped answering"), "{}", f.text);
        let f = outage(Cut::Hides, false);
        assert_eq!(f.level, Level::Failed, "{f:?}");
        assert!(f.text.contains("still succeeded"), "{}", f.text);
        let f = outage(Cut::Fails, true);
        assert_eq!(f.level, Level::Failed, "{f:?}");
        assert!(f.text.starts_with("once it was back: after a read of 64.0 KiB"), "{}", f.text);
    }

    #[test]
    fn stamps_say_what_went_wrong() {
        let mut b = vec![0u8; 512];
        stamp(9, 4096, 2, &mut b);
        assert_eq!(wrong(9, 4096, &b, Expect::Stamp(2)), None);
        assert!(wrong(9, 4096, &b, Expect::Stamp(3)).unwrap().contains("the data of an earlier write there"));
        assert!(wrong(9, 4096, &b, Expect::Stamp(1)).unwrap().contains("the data of a later write there"));
        assert!(wrong(9, 8192, &b, Expect::Stamp(2)).unwrap().contains("the data of a write to offset 4096"));
        assert!(wrong(8, 4096, &b, Expect::Stamp(2)).unwrap().contains("data an earlier backend-check left"));
        assert_eq!(wrong(9, 4096, &[0; 512], Expect::ZeroOr(2)), None);
        assert_eq!(wrong(9, 4096, &b, Expect::ZeroOr(2)), None);
        b[100] ^= 1;
        assert!(wrong(9, 4096, &b, Expect::Stamp(2)).unwrap().contains("the right write's data, damaged"));
        assert!(wrong(9, 4096, &[7; 512], Expect::Stamp(2)).unwrap().contains("data no write of this check put there"));
        let model = BTreeMap::from([(0, Expect::Stamp(1)), (512, Expect::Stamp(1))]);
        let e = compare(9, &model, 0, &[0; 1536]).unwrap_err();
        assert_eq!(
            e,
            "after a read of 1.5 KiB at 0: the 512 bytes at offset 0 hold zeros, not the data written there; 1 more \
             of its 2 written units are wrong too"
        );
    }
}
