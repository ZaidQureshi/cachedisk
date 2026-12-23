//! End-to-end tests of the `cachedisk` binary with a file as the NAS volume:
//! the setup commands prepare a volume and a cache, `cachedisk serve` runs as
//! a child process, and a minimal iSCSI initiator logs in with CHAP, writes,
//! reads back and checks everything against a model of the disk, across
//! clean restarts (warm cache) and kills (cold cache).

#![cfg(unix)]

#[path = "support/initiator.rs"]
mod initiator;

use initiator::{Initiator, BLOCK};
use std::fs::{self, File};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const DISK: usize = 32 << 20;
const IQN: &str = "iqn.2026-12.local.cachedisk:e2e";

fn cachedisk(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cachedisk")).args(args).output().expect("cannot run cachedisk")
}

fn cachedisk_ok(args: &[&str]) -> String {
    let out = cachedisk(args);
    assert!(out.status.success(), "cachedisk {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// A NAS volume file, a cache file, a CHAP secret and a configuration in a
/// temporary directory. The directory is kept if the test fails.
struct Env {
    dir: PathBuf,
    conf: PathBuf,
    nas: PathBuf,
    addr: SocketAddr,
    secret: Vec<u8>,
}

impl Env {
    fn new(name: &str) -> Env {
        Self::with_log(name, 0)
    }

    /// With `log_mib` > 0, a write-back cache with a write log that size.
    fn with_log(name: &str, log_mib: u64) -> Env {
        let dir = std::env::temp_dir().join(format!("cachedisk-e2e-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let nas = dir.join("nas.img");
        File::create(&nas).unwrap().set_len(DISK as u64 + (1 << 20)).unwrap();
        let addr: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
        let conf = dir.join("cachedisk.conf");
        Self::write_conf(&conf, &dir, &nas, addr);
        if log_mib > 0 {
            let text = fs::read_to_string(&conf).unwrap().replace("cache_size = 64M", "cache_size = 160M");
            fs::write(&conf, format!("{text}log_size = {log_mib}M\n")).unwrap();
        }
        let c = conf.to_str().unwrap();
        cachedisk_ok(&["chap-create", "-c", c]);
        cachedisk_ok(&["cache-create", "-c", c]);
        cachedisk_ok(&["image-format", "-c", c, "--yes-destroy-data", "--label", "e2e"]);
        let secret = fs::read_to_string(dir.join("chap.txt")).unwrap().trim().as_bytes().to_vec();
        Env { dir, conf, nas, addr, secret }
    }

    fn write_conf(conf: &PathBuf, dir: &std::path::Path, nas: &std::path::Path, addr: SocketAddr) {
        fs::write(
            conf,
            format!(
                "nas_path = {}\nnas_sector = 4096\ncache_path = {}\ncache_size = 64M\nlisten = {addr}\n\
                 allowed_pids = any\nchap_secret_file = {}\nname = e2e\nnames = cachedisk\nstats_interval = 1\n\
                 frontend = iscsi\n",
                nas.display(),
                dir.join("cache.bin").display(),
                dir.join("chap.txt").display()
            ),
        )
        .unwrap();
    }

    fn start(&self) -> Server {
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        let n = RUNS.fetch_add(1, Ordering::Relaxed);
        Server::start(&self.conf, &self.dir.join(format!("serve-{n}.log")))
    }

    fn login(&self) -> Initiator {
        Initiator::login(self.addr, IQN, "cachedisk", &self.secret).expect("login failed")
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

/// A running `cachedisk serve`.
struct Server {
    child: Child,
    log: PathBuf,
}

impl Server {
    fn start(conf: &std::path::Path, log: &std::path::Path) -> Server {
        let child = Command::new(env!("CARGO_BIN_EXE_cachedisk"))
            .args(["serve", "-c", conf.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(File::create(log).unwrap())
            .spawn()
            .unwrap();
        let s = Server { child, log: log.to_path_buf() };
        s.wait_for("serving ");
        s
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn wait_for(&self, what: &str) {
        let t = Instant::now();
        while !self.log().contains(what) {
            assert!(t.elapsed() < Duration::from_secs(20), "no {what:?} in the log:\n{}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Stops the server with SIGTERM; returns its log.
    fn stop(mut self) -> String {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // SAFETY: sends a signal to our own child.
        unsafe { kill(self.child.id() as i32, 15) };
        let t = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "serve exited with {status}:\n{}", self.log());
                return self.log();
            }
            assert!(t.elapsed() < Duration::from_secs(30), "serve did not stop:\n{}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Kills the server at once (SIGKILL), like a crash or power loss of the
    /// service; returns its log.
    fn kill(mut self) -> String {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        self.log()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn fill(&mut self, b: &mut [u8]) {
        for c in b.chunks_mut(8) {
            let v = self.next().to_le_bytes();
            c.copy_from_slice(&v[..c.len()]);
        }
    }
}

/// What the disk should hold. Blocks that were unmapped are unknown until
/// written again: they may read as zeros or as their old contents.
struct Model {
    data: Vec<u8>,
    known: Vec<bool>,
}

impl Model {
    fn new() -> Model {
        // The volume file starts sparse, so a new disk reads as zeros.
        Model { data: vec![0; DISK], known: vec![true; DISK / BLOCK] }
    }

    fn check(&self, lba: u64, got: &[u8], context: &str) {
        for (i, chunk) in got.chunks(BLOCK).enumerate() {
            let b = lba as usize + i;
            if self.known[b] {
                assert!(chunk == &self.data[b * BLOCK..(b + 1) * BLOCK], "{context}: block {b} differs");
            }
        }
    }

    /// Reads the whole disk through the initiator and checks it.
    fn verify_all(&self, ini: &mut Initiator, context: &str) {
        let per = (256 << 10) / BLOCK;
        for lba in (0..DISK / BLOCK).step_by(per) {
            let got = ini.read(lba as u64, per as u32).unwrap();
            self.check(lba as u64, &got, context);
        }
    }

    /// Checks the NAS volume file itself: the virtual disk starts 1 MiB in.
    fn verify_nas_file(&self, nas: &std::path::Path) {
        let f = File::open(nas).unwrap();
        let mut got = vec![0u8; DISK];
        f.read_exact_at(&mut got, 1 << 20).unwrap();
        self.check(0, &got, "NAS volume file");
    }
}

/// Random writes, reads, unmaps and flushes, half of them in a 4 MiB hot
/// spot so that reads hit the cache. Offsets and lengths are in 512-byte
/// blocks, so many writes cover only part of a 4 KiB NAS sector.
fn random_io(ini: &mut Initiator, model: &mut Model, rng: &mut Rng, ops: usize) {
    let blocks = (DISK / BLOCK) as u64;
    for op in 0..ops {
        let max = if rng.below(4) == 0 { 512 } else { 64 };
        let len = 1 + rng.below(max);
        let start = if rng.below(2) == 0 { rng.below((4 << 20) / BLOCK as u64) } else { rng.below(blocks) };
        let start = start.min(blocks - len);
        let (s, n) = (start as usize, len as usize);
        match rng.below(20) {
            0..=8 => {
                let mut buf = vec![0u8; n * BLOCK];
                rng.fill(&mut buf);
                ini.write(start, &buf).unwrap_or_else(|e| panic!("op {op}: write at {start}: {e}"));
                model.data[s * BLOCK..(s + n) * BLOCK].copy_from_slice(&buf);
                model.known[s..s + n].fill(true);
            }
            9..=17 => {
                let got = ini.read(start, len as u32).unwrap_or_else(|e| panic!("op {op}: read at {start}: {e}"));
                model.check(start, &got, &format!("op {op}: read of {len} blocks at {start}"));
            }
            18 => {
                ini.unmap(start, len as u32).unwrap();
                model.known[s..s + n].fill(false);
            }
            _ => ini.sync_cache().unwrap(),
        }
    }
}

/// The percentage in "N% from the SSD" of the log's totals line.
fn total_hit_percent(log: &str) -> f64 {
    let line = log.lines().find(|l| l.contains("totals: ")).expect("no totals line");
    let end = line.find("% from the SSD").expect("no hit percentage");
    let start = line[..end].rfind(' ').unwrap() + 1;
    line[start..end].parse().unwrap()
}

#[test]
fn data_survives_clean_restarts_and_kills() {
    let env = Env::new("restarts");
    let mut model = Model::new();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);

    // 1. A new cache: cold start, random I/O, clean stop.
    let server = env.start();
    let mut ini = env.login();
    random_io(&mut ini, &mut model, &mut rng, 600);
    model.verify_all(&mut ini, "first run");
    ini.logout().unwrap();
    let log = server.stop();
    assert!(log.contains("cold start: the cache held no data of this volume"), "{log}");
    assert!(log.contains("closed: the cache map was saved"), "{log}");
    assert!(!log.contains("ERRORS"), "{log}");
    // Writes go through: the NAS volume alone holds everything.
    model.verify_nas_file(&env.nas);

    // 2. Warm start: the saved map is loaded and reads hit the SSD.
    let server = env.start();
    let log = server.log();
    assert!(log.contains("warm start: "), "{log}");
    let mut ini = env.login();
    model.verify_all(&mut ini, "after a clean restart");
    ini.logout().unwrap();
    let log = server.stop();
    let hits = total_hit_percent(&log);
    assert!(hits > 50.0, "only {hits}% of the reads after a warm start came from the SSD:\n{log}");

    // 3. More I/O, then the service is killed without logging out.
    let server = env.start();
    let mut ini = env.login();
    random_io(&mut ini, &mut model, &mut rng, 400);
    drop(ini);
    server.kill();

    // 4. After the kill the saved map is not trusted: cold start, and every
    // acknowledged write is there.
    let server = env.start();
    let log = server.log();
    assert!(log.contains("cold start: the cache was not closed cleanly"), "{log}");
    let mut ini = env.login();
    model.verify_all(&mut ini, "after a kill");
    random_io(&mut ini, &mut model, &mut rng, 200);
    ini.logout().unwrap();
    server.stop();
    model.verify_nas_file(&env.nas);
}

/// Waits until a statistics line says the write log is empty.
fn wait_written_back(server: &Server) {
    let t = Instant::now();
    loop {
        let log = server.log();
        if log.lines().rev().find(|l| l.contains(" used (")).is_some_and(|l| l.contains("; log 0.0 MiB of ")) {
            return;
        }
        assert!(t.elapsed() < Duration::from_secs(30), "writeback did not finish:\n{log}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn image_dirty(env: &Env) -> bool {
    let out = cachedisk_ok(&["image-info", "-c", env.conf.to_str().unwrap()]);
    out.lines().any(|l| l.starts_with("dirty:") && l.ends_with("true"))
}

#[test]
fn write_back_data_survives_clean_restarts_and_kills() {
    let env = Env::with_log("write-back", 64);
    let info = cachedisk_ok(&["cache-info", "-c", env.conf.to_str().unwrap()]);
    assert!(info.contains("write-back, 64.0 MiB write log"), "{info}");
    let mut model = Model::new();
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);

    // 1. Writes go to the log; writeback copies them to the NAS.
    let server = env.start();
    let log = server.log();
    assert!(log.contains("write-back: 64.0 MiB write log; 0 records"), "{log}");
    let mut ini = env.login();
    random_io(&mut ini, &mut model, &mut rng, 600);
    model.verify_all(&mut ini, "first run");
    wait_written_back(&server);
    ini.logout().unwrap();
    let log = server.stop();
    assert!(log.contains("closed: the cache map was saved"), "{log}");
    assert!(!log.contains("ERRORS"), "{log}");
    assert!(!log.contains("not yet on the NAS"), "{log}");
    model.verify_nas_file(&env.nas);
    assert!(!image_dirty(&env), "an empty log releases the volume at close");

    // 2. Killed with data in the log: the next start replays it.
    let server = env.start();
    let mut ini = env.login();
    random_io(&mut ini, &mut model, &mut rng, 400);
    drop(ini);
    server.kill();
    assert!(image_dirty(&env), "the volume stays tied to the cache while its log holds data");
    let server = env.start();
    let log = server.log();
    assert!(log.contains("cold start: the cache was not closed cleanly"), "{log}");
    let mut ini = env.login();
    model.verify_all(&mut ini, "after a kill");
    random_io(&mut ini, &mut model, &mut rng, 200);
    model.verify_all(&mut ini, "after more I/O");
    wait_written_back(&server);
    ini.logout().unwrap();
    server.stop();
    model.verify_nas_file(&env.nas);

    // 3. Warm start: the saved map is loaded and reads hit the SSD.
    let server = env.start();
    assert!(server.log().contains("warm start: "), "{}", server.log());
    let mut ini = env.login();
    model.verify_all(&mut ini, "after a clean restart");
    ini.logout().unwrap();
    server.stop();
}

/// The number in "direct reads: N" of the log's totals line, 0 if none.
fn total_direct_reads(log: &str) -> u64 {
    let line = log.lines().find(|l| l.contains("totals: ")).expect("no totals line");
    line.split_once("direct reads: ")
        .map_or(0, |(_, rest)| rest.split(|c: char| !c.is_ascii_digit()).next().unwrap().parse().unwrap())
}

#[test]
fn reads_straight_from_the_cache_file_return_the_right_data() {
    // Write-through, then write-back: there reads of data still in the log
    // must not be read from the cache's lines.
    for log_mib in [0, 64] {
        let env = Env::with_log(&format!("direct-{log_mib}"), log_mib);
        let text = fs::read_to_string(&env.conf).unwrap();
        fs::write(&env.conf, format!("{text}direct_reads = yes\n")).unwrap();
        let mut model = Model::new();
        let mut rng = Rng(0x5851_f42d_4c95_7f2d ^ log_mib);

        let server = env.start();
        assert!(server.log().contains(", cache hits read directly"), "{}", server.log());
        let mut ini = env.login();
        random_io(&mut ini, &mut model, &mut rng, 600);
        for pass in 0..3 {
            model.verify_all(&mut ini, &format!("pass {pass}"));
        }
        random_io(&mut ini, &mut model, &mut rng, 600);
        model.verify_all(&mut ini, "after more I/O");
        if log_mib > 0 {
            wait_written_back(&server);
            model.verify_all(&mut ini, "after writeback");
        }
        ini.logout().unwrap();
        let log = server.stop();
        assert!(!log.contains("ERRORS"), "{log}");
        let direct = total_direct_reads(&log);
        assert!(direct >= 128, "only {direct} reads were read straight from the cache file:\n{log}");
        model.verify_nas_file(&env.nas);

        // Warm start: the cache holds the whole disk, so every read of it
        // goes straight to the file.
        let server = env.start();
        let mut ini = env.login();
        model.verify_all(&mut ini, "after a clean restart");
        ini.logout().unwrap();
        let log = server.stop();
        let direct = total_direct_reads(&log);
        assert_eq!(direct, (DISK / (256 << 10)) as u64, "after a warm start:\n{log}");
    }
}

fn status_of(env: &Env) -> std::collections::BTreeMap<String, String> {
    let text = fs::read_to_string(env.dir.join("e2e.status")).unwrap();
    text.lines().filter_map(|l| l.split_once(" = ")).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// The status file once it shows `state`. serve logs that it is serving a
/// moment before it writes the file, so a test that saw the log line waits.
fn status_once(env: &Env, state: &str) -> std::collections::BTreeMap<String, String> {
    let t = Instant::now();
    loop {
        let st = status_of(env);
        if st.get("state").map(String::as_str) == Some(state) {
            return st;
        }
        assert!(t.elapsed() < Duration::from_secs(10), "the status file never showed {state}: {st:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(target_os = "linux")]
const SIGUSR1: i32 = 10;
#[cfg(not(target_os = "linux"))]
const SIGUSR1: i32 = 30;

fn signal(server: &Server, sig: i32) {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: signals our own child.
    unsafe { kill(server.child.id() as i32, sig) };
}

#[test]
fn the_status_file_follows_serve() {
    let env = Env::with_log("status", 64);
    let c = env.conf.to_str().unwrap();
    let server = env.start();
    let st = status_once(&env, "serving");
    assert_eq!(st["nas"], "up");
    assert_eq!(st["pid"], server.child.id().to_string());
    let mut ini = env.login();
    let mut model = Model::new();
    let mut rng = Rng(7);
    random_io(&mut ini, &mut model, &mut rng, 200);
    wait_written_back(&server);
    std::thread::sleep(Duration::from_millis(1200));
    let st = status_of(&env);
    assert!(st["written_back_bytes"].parse::<u64>().unwrap() > 0, "{st:?}");
    assert_eq!(st["log_size_bytes"], (64u64 << 20).to_string());
    let shown = cachedisk_ok(&["status", "-c", c]);
    assert!(shown.contains("state = serving") && shown.contains("log = ") && !shown.contains("_bytes"), "{shown}");
    ini.logout().unwrap();
    server.stop();
    let st = status_of(&env);
    assert_eq!(st["state"], "stopped");
    assert!(!st.contains_key("error"), "{st:?}");

    // A serve that cannot attach says why.
    fs::rename(&env.nas, env.dir.join("nas.moved")).unwrap();
    let out = cachedisk(&["serve", "-c", c]);
    assert!(!out.status.success());
    let st = status_of(&env);
    assert_eq!(st["state"], "stopped");
    assert!(st["error"].contains("nas.img"), "{st:?}");
    fs::rename(env.dir.join("nas.moved"), &env.nas).unwrap();
}

#[test]
fn a_drive_grows_with_its_volume_and_keeps_its_data_and_warm_cache() {
    let env = Env::with_log("grow", 64);
    let c = env.conf.to_str().unwrap();
    let mut model = Model::new();
    let mut rng = Rng(5);
    let server = env.start();
    let mut ini = env.login();
    random_io(&mut ini, &mut model, &mut rng, 300);
    ini.logout().unwrap();
    // Not while the drive is served.
    assert!(!cachedisk(&["image-grow", "-c", c]).status.success());
    server.stop();

    // The volume is no bigger on the NAS yet.
    let out = cachedisk(&["image-grow", "-c", c]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && err.contains("make the volume bigger on the NAS first"), "{err}");

    // 16 MiB more on the NAS: the drive takes all of it.
    File::options().write(true).open(&env.nas).unwrap().set_len(DISK as u64 + (17 << 20)).unwrap();
    let out = cachedisk_ok(&["image-grow", "-c", c]);
    assert!(out.contains("Grew the drive from 32.0 MiB to 48.0 MiB."), "{out}");
    assert!(cachedisk_ok(&["image-info", "-c", c]).contains("virtual disk:  48.0 MiB"));

    // It starts warm, holds what it held, and takes writes past its old end.
    let server = env.start();
    assert!(server.log().contains("warm start: "), "{}", server.log());
    let mut ini = env.login();
    model.verify_all(&mut ini, "after growing");
    let past = (DISK as u64 + (8 << 20)) / BLOCK as u64;
    let mut data = vec![0u8; 64 << 10];
    rng.fill(&mut data);
    ini.write(past, &data).unwrap();
    assert_eq!(ini.read(past, (data.len() / BLOCK) as u32).unwrap(), data);
    ini.logout().unwrap();
    let log = server.stop();
    assert!(!log.contains("ERRORS"), "{log}");
}

#[test]
fn detach_writes_everything_back_and_releases_the_volume() {
    let env = Env::with_log("detach", 64);
    let server = env.start();
    let mut ini = env.login();
    let mut model = Model::new();
    let mut rng = Rng(11);
    random_io(&mut ini, &mut model, &mut rng, 400);
    ini.logout().unwrap();
    assert!(image_dirty(&env));
    signal(&server, SIGUSR1);
    // serve stops by itself once the log is empty.
    let t = Instant::now();
    let mut server = server;
    let status = loop {
        if let Some(s) = server.child.try_wait().unwrap() {
            break s;
        }
        assert!(t.elapsed() < Duration::from_secs(30), "serve did not finish detaching:\n{}", server.log());
        std::thread::sleep(Duration::from_millis(50));
    };
    let log = server.log();
    assert!(status.success(), "{log}");
    assert!(log.contains("detaching: the drive is logged out"), "{log}");
    assert!(log.contains("detached: everything is on the NAS, and the volume is released"), "{log}");
    assert!(!image_dirty(&env), "{log}");
    model.verify_nas_file(&env.nas);
    let st = status_of(&env);
    assert_eq!(st["state"], "stopped");
    assert!(st["detached"].ends_with("everything is on the NAS, and the volume is released"), "{st:?}");
    assert!(st["detached_unix_ms"].parse::<u64>().is_ok(), "{st:?}");
}

/// Waits for a serve that was asked to stop by a command; returns its log.
fn wait_exit(mut server: Server) -> String {
    let t = Instant::now();
    loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            assert!(status.success(), "serve exited with {status}:\n{}", server.log());
            return server.log();
        }
        assert!(t.elapsed() < Duration::from_secs(30), "serve did not stop:\n{}", server.log());
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_stop_and_detach_commands_reach_a_console_serve() {
    let env = Env::with_log("commands", 64);
    let c = env.conf.to_str().unwrap();
    // Nothing runs yet.
    assert!(cachedisk_ok(&["stop", "-c", c]).contains("is not running"));
    let out = cachedisk(&["detach", "-c", c]);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("is not running"), "{out:?}");

    // stop: serve saves the cache map and exits; the writes stay in the log.
    let server = env.start();
    let mut ini = env.login();
    let mut model = Model::new();
    let mut rng = Rng(13);
    random_io(&mut ini, &mut model, &mut rng, 200);
    ini.logout().unwrap();
    let out = cachedisk_ok(&["stop", "-c", c]);
    assert!(out.contains("Stopped."), "{out}");
    let log = wait_exit(server);
    assert!(log.contains("closed: the cache map was saved"), "{log}");
    assert_eq!(status_of(&env)["state"], "stopped");

    // detach: everything is written back and the volume released.
    let server = env.start();
    let mut ini = env.login();
    random_io(&mut ini, &mut model, &mut rng, 200);
    ini.logout().unwrap();
    assert!(image_dirty(&env));
    let out = cachedisk_ok(&["detach", "-c", c]);
    assert!(out.contains("Detached: everything is on the NAS"), "{out}");
    let log = wait_exit(server);
    assert!(log.contains("detached: everything is on the NAS, and the volume is released"), "{log}");
    assert!(!image_dirty(&env), "{log}");
    model.verify_nas_file(&env.nas);

    // A stale status file never gets another process signalled.
    assert!(cachedisk_ok(&["stop", "-c", c]).contains("is not running"));
}

#[test]
fn logins_need_the_right_secret_and_target_name() {
    let env = Env::new("login");
    let server = env.start();
    assert!(Initiator::login(env.addr, IQN, "cachedisk", b"wrong-secret-123").is_err());
    assert!(Initiator::login(env.addr, IQN, "someone", &env.secret).is_err());
    assert!(Initiator::login(env.addr, "iqn.2026-12.local.cachedisk:other", "cachedisk", &env.secret).is_err());
    let mut ini = env.login();
    assert_eq!(ini.read(0, 8).unwrap(), vec![0u8; 8 * BLOCK]);
    ini.logout().unwrap();
    let log = server.stop();
    assert!(log.contains("CHAP authentication failed"), "{log}");
}

#[test]
fn a_second_process_cannot_use_the_same_cache_or_volume() {
    let env = Env::new("locks");
    let server = env.start();
    let mut ini = env.login();
    ini.write(8, &[0x5a; 4096]).unwrap();

    // The same configuration on another port: both files are in use.
    let other = env.dir.join("other.conf");
    Env::write_conf(&other, &env.dir, &env.nas, format!("127.0.0.1:{}", free_port()).parse().unwrap());
    let out = cachedisk(&["serve", "-c", other.to_str().unwrap()]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("in use by another cachedisk process"));
    // Neither may the volume be formatted or the cache replaced under it.
    let out = cachedisk(&["image-format", "-c", other.to_str().unwrap(), "--yes-destroy-data"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("in use"), "{out:?}");
    let out = cachedisk(&["cache-create", "-c", other.to_str().unwrap(), "--replace"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("in use"), "{out:?}");

    // The running server was not disturbed.
    assert_eq!(ini.read(8, 8).unwrap(), vec![0x5a; 4096]);
    ini.logout().unwrap();
    let log = server.stop();
    assert!(log.contains("closed: the cache map was saved"), "{log}");
}

/// Runs serve and expects it to refuse to start; returns its log.
fn serve_refuses(env: &Env) -> String {
    let log = env.dir.join("refused.log");
    let mut child = Command::new(env!("CARGO_BIN_EXE_cachedisk"))
        .args(["serve", "-c", env.conf.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let t = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            let text = fs::read_to_string(&log).unwrap_or_default();
            assert!(!status.success(), "serve started:\n{text}");
            return text;
        }
        if t.elapsed() > Duration::from_secs(20) {
            let _ = child.kill();
            panic!("serve neither started nor refused:\n{}", fs::read_to_string(&log).unwrap_or_default());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Writes `data` at `lba` and kills serve at once, before writeback has
/// verified it, so the write log holds it.
fn write_and_kill(env: &Env, lba: u64, data: &[u8]) {
    let server = env.start();
    let mut ini = env.login();
    ini.write(lba, data).unwrap();
    drop(ini);
    server.kill();
}

#[test]
fn cache_commands_keep_unwritten_writes_and_recover_from_a_rolled_back_volume() {
    let env = Env::with_log("cache-commands", 64);
    let c = env.conf.to_str().unwrap();
    // A clean run, then a snapshot of the volume.
    let server = env.start();
    let mut ini = env.login();
    ini.write(0, &[1u8; 4096]).unwrap();
    wait_written_back(&server);
    ini.logout().unwrap();
    server.stop();
    let snapshot = fs::read(&env.nas).unwrap();
    // More writes, the last one still in the log when serve dies; then the
    // volume is rolled back to the snapshot.
    write_and_kill(&env, 0, &[2u8; 4096]);
    write_and_kill(&env, 8, &[3u8; 4096]);
    fs::write(&env.nas, &snapshot).unwrap();
    let log = serve_refuses(&env);
    assert!(log.contains("older than this cache"), "{log}");
    // The log's writes are not dropped without being told to.
    let out = cachedisk(&["cache-create", "-c", c, "--replace"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("have not reached the NAS"), "{out:?}");
    let out = cachedisk(&["cache-discard", "-c", c]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("have not reached the NAS: "), "{out:?}");
    let out = cachedisk_ok(&["cache-discard", "-c", c, "--yes"]);
    // The snapshot was taken after a clean close, so no cache held it.
    assert!(out.contains("Discarded") && !out.contains("released"), "{out}");
    // The volume is used as the snapshot left it.
    let server = env.start();
    assert!(server.log().contains("cold start"), "{}", server.log());
    let mut ini = env.login();
    assert_eq!(ini.read(0, 8).unwrap(), vec![1u8; 4096]);
    assert_eq!(ini.read(8, 8).unwrap(), vec![0u8; 4096]);
    ini.logout().unwrap();
    server.stop();

    // A cache replaced with writes in its log: only when told to, and the
    // volume is released from it.
    write_and_kill(&env, 16, &[4u8; 4096]);
    assert!(image_dirty(&env));
    let out = cachedisk(&["cache-create", "-c", c, "--replace"]);
    assert!(!out.status.success(), "{out:?}");
    let out = cachedisk_ok(&["cache-create", "-c", c, "--replace", "--discard-unwritten"]);
    assert!(out.contains("Released the NAS volume") && out.contains("NAS: 1 record(s)"), "{out}");
    assert!(!image_dirty(&env));

    // A lost cache: the volume stays tied to it until released by force.
    write_and_kill(&env, 24, &[5u8; 4096]);
    fs::remove_file(env.dir.join("cache.bin")).unwrap();
    cachedisk_ok(&["cache-create", "-c", c]);
    let log = serve_refuses(&env);
    assert!(log.contains("has not reached the NAS"), "{log}");
    let out = cachedisk(&["image-release", "-c", c]);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stdout).contains("tied to cache"), "{out:?}");
    cachedisk_ok(&["image-release", "-c", c, "--force"]);
    assert!(!image_dirty(&env));
    let server = env.start();
    let mut ini = env.login();
    assert_eq!(ini.read(0, 8).unwrap(), vec![1u8; 4096]);
    ini.logout().unwrap();
    server.stop();
}

/// The signals that pause and resume a process.
#[cfg(target_os = "linux")]
const SIGSTOP_SIGCONT: (i32, i32) = (19, 18);
#[cfg(not(target_os = "linux"))]
const SIGSTOP_SIGCONT: (i32, i32) = (17, 19);

/// `cachedisk ram-target` standing in for the NAS: an iSCSI target with
/// 4 KiB blocks and CHAP, as a TrueNAS zvol, that serve logs in to with its
/// built-in initiator.
struct RamNas {
    child: Child,
    addr: SocketAddr,
    secret_file: PathBuf,
}

const NAS_IQN: &str = "iqn.2026-12.local.cachedisk:ci-nas";
const NAS_SERIAL: &str = "NASDISKCI0001";

impl RamNas {
    fn start(dir: &std::path::Path) -> RamNas {
        let addr: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
        let secret_file = dir.join("nas-chap.txt");
        fs::write(&secret_file, "nas-secret-0123\n").unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_cachedisk"))
            .args(["ram-target", "--listen", &addr.to_string(), "--size", "33M", "--block-size", "4096"])
            .args(["--serial", NAS_SERIAL, "--iqn", NAS_IQN, "--chap-user", "nas", "--chap-secret-file"])
            .arg(&secret_file)
            .stdout(Stdio::null())
            .stderr(File::create(dir.join("ram-target.log")).unwrap())
            .spawn()
            .unwrap();
        let t = Instant::now();
        while std::net::TcpStream::connect(addr).is_err() {
            assert!(t.elapsed() < Duration::from_secs(10), "ram-target did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        RamNas { child, addr, secret_file }
    }

    fn signal(&self, sig: i32) {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // SAFETY: signals our own child.
        unsafe { kill(self.child.id() as i32, sig) };
    }
}

impl Drop for RamNas {
    fn drop(&mut self) {
        self.signal(SIGSTOP_SIGCONT.1);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn serve_logs_in_to_the_nas_itself() {
    let env_dir = std::env::temp_dir().join(format!("cachedisk-e2e-initiator-{}", std::process::id()));
    let _ = fs::remove_dir_all(&env_dir);
    fs::create_dir_all(&env_dir).unwrap();
    let nas = RamNas::start(&env_dir);
    let addr: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let conf = env_dir.join("cachedisk.conf");
    fs::write(
        &conf,
        format!(
            "nas_serial = {}\nnas_target = {NAS_IQN}\nnas_portal = {}\nnas_chap_user = nas\nnas_chap_secret_file = {}\n\
             nas_initiator_name = iqn.2026-12.local.cachedisk.client:ci\ncache_path = {}\ncache_size = 160M\n\
             log_size = 64M\nlisten = {addr}\nallowed_pids = any\nchap_secret_file = {}\nname = e2e\n\
             stats_interval = 1\nfrontend = iscsi\n",
            NAS_SERIAL.to_lowercase(),
            nas.addr,
            nas.secret_file.display(),
            env_dir.join("cache.bin").display(),
            env_dir.join("chap.txt").display()
        ),
    )
    .unwrap();
    let c = conf.to_str().unwrap();
    cachedisk_ok(&["chap-create", "-c", c]);
    cachedisk_ok(&["cache-create", "-c", c]);
    // The NAS volume passes backend-check, which leaves it blank.
    let check = cachedisk_ok(&["backend-check", "-c", c]);
    assert!(check.contains("\nbackend-check passed") && check.contains("Its first and last MiB are blank."), "{check}");
    cachedisk_ok(&["image-format", "-c", c, "--yes-destroy-data", "--label", "e2e"]);
    // Now it holds a drive: backend-check refuses it.
    let out = cachedisk(&["backend-check", "-c", c]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && err.contains("holds cachedisk volume") && err.contains("\"e2e\""), "{err}");
    // bench-nas reads the volume the way serve reaches it.
    let bench = cachedisk_ok(&["bench-nas", "-c", c, "--seconds", "1", "--threads", "2", "--block", "64K"]);
    assert!(bench.contains("2 streams of sequential 64.0 KiB reads") && bench.contains(" MiB/s, "), "{bench}");
    let secret = fs::read_to_string(env_dir.join("chap.txt")).unwrap().trim().as_bytes().to_vec();
    // Without `names`, as a drive set up before the rename: its old names.
    let login = || Initiator::login(addr, "iqn.2026-12.local.nasdisk:e2e", "nasdisk", &secret).expect("login failed");
    let start = |n: usize| Server::start(&conf, &env_dir.join(format!("serve-{n}.log")));

    let server = start(0);
    assert!(server.log().contains("logged in to"), "{}", server.log());
    let mut ini = login();
    let mut model = Model::new();
    let mut rng = Rng(17);
    random_io(&mut ini, &mut model, &mut rng, 300);
    model.verify_all(&mut ini, "first run");

    // The NAS stops answering for 3 s: writes go on into the log, reads
    // that need the NAS wait for it.
    nas.signal(SIGSTOP_SIGCONT.0);
    let resume = {
        let pid = nas.child.id() as i32;
        std::thread::spawn(move || {
            extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            std::thread::sleep(Duration::from_secs(3));
            // SAFETY: signals our own child.
            unsafe { kill(pid, SIGSTOP_SIGCONT.1) };
        })
    };
    random_io(&mut ini, &mut model, &mut rng, 200);
    resume.join().unwrap();
    model.verify_all(&mut ini, "after a NAS pause");

    // A crash: the next serve logs in again with the same ISID, which ends
    // any session the old one left on the NAS.
    let log = server.kill();
    drop(ini);
    let isid = |log: &str| log.split("ISID ").nth(1).map(|s| s.split(',').next().unwrap().to_string());
    let first = isid(&log).expect("no ISID in the log");
    let server = start(1);
    assert_eq!(isid(&server.log()), Some(first), "{}", server.log());
    let mut ini = login();
    model.verify_all(&mut ini, "after a kill");
    random_io(&mut ini, &mut model, &mut rng, 200);
    ini.logout().unwrap();

    // Detach writes everything back; then a cold start from an emptied
    // cache reads it all from the NAS.
    let out = cachedisk_ok(&["detach", "-c", c]);
    assert!(out.contains("Detached"), "{out}");
    wait_exit(server);
    cachedisk_ok(&["cache-discard", "-c", c, "--yes"]);
    let server = start(2);
    let mut ini = login();
    model.verify_all(&mut ini, "cold, from the NAS");
    ini.logout().unwrap();
    let log = server.stop();
    assert!(log.contains("closed: the cache map was saved"), "{log}");
    drop(nas);
    let _ = fs::remove_dir_all(&env_dir);
}

/// A client of serve's control channel, the Unix socket beside the status
/// file, speaking its text lines (see the `control` module).
struct Control {
    r: std::io::BufReader<std::os::unix::net::UnixStream>,
    w: std::os::unix::net::UnixStream,
    hello: String,
}

impl Control {
    fn open(env: &Env) -> Result<Control, String> {
        Control::open_with(env, "cachedisk-control 1")
    }

    fn open_with(env: &Env, first: &str) -> Result<Control, String> {
        use std::os::unix::net::UnixStream;
        let s = UnixStream::connect(env.dir.join("e2e.control")).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let mut c = Control { r: std::io::BufReader::new(s.try_clone().unwrap()), w: s, hello: String::new() };
        c.hello = c.ask(first);
        if c.hello.starts_with("ok ") {
            Ok(c)
        } else {
            Err(c.hello)
        }
    }

    fn connect(env: &Env) -> Control {
        Control::open(env).unwrap_or_else(|e| panic!("cannot use the control channel: {e}"))
    }

    fn send(&mut self, line: &str) {
        use std::io::Write;
        self.w.write_all(format!("{line}\n").as_bytes()).unwrap();
    }

    /// The next line; empty when serve closed the connection.
    fn recv(&mut self) -> String {
        use std::io::BufRead;
        let mut l = String::new();
        self.r.read_line(&mut l).unwrap();
        l.trim_end().to_string()
    }

    fn ask(&mut self, line: &str) -> String {
        self.send(line);
        self.recv()
    }

    fn ask_ranges(&mut self, req: &str, ranges: &[(u64, u64)]) -> String {
        let mut t = format!("{req}\n");
        for (off, len) in ranges {
            t += &format!("{off:x} {len:x}\n");
        }
        t += "end";
        self.ask(&t)
    }

    /// Watches a job until it ends; returns its `done` line.
    fn watch(&mut self, job: u64) -> String {
        self.send(&format!("watch job={job}"));
        loop {
            let l = self.recv();
            if l.starts_with("done ") {
                return l;
            }
            assert!(l.starts_with("progress "), "{l}");
        }
    }
}

fn field<'a>(line: &'a str, key: &str) -> &'a str {
    line.split(' ')
        .skip(1)
        .find_map(|f| f.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
        .unwrap_or_else(|| panic!("no {key} in {line:?}"))
}

fn num(line: &str, key: &str) -> u64 {
    field(line, key).parse().unwrap_or_else(|_| panic!("{key} is not a number in {line:?}"))
}

/// The status file once `key` shows `value` (it is rewritten every second).
fn status_shows(env: &Env, key: &str, value: &str) -> std::collections::BTreeMap<String, String> {
    let t = Instant::now();
    loop {
        let st = status_of(env);
        if st.get(key).map(String::as_str) == Some(value) {
            return st;
        }
        assert!(t.elapsed() < Duration::from_secs(10), "the status file never showed {key} = {value}: {st:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn prefetch_brings_nas_data_into_the_cache() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new("prefetch");
    let c = env.conf.to_str().unwrap();
    let sock = env.dir.join("e2e.control");
    // Data the cache has never seen, written to the NAS volume itself (the
    // virtual disk starts 1 MiB into the file).
    let mut model = Model::new();
    Rng(0x0bad_cafe).fill(&mut model.data);
    fs::OpenOptions::new().write(true).open(&env.nas).unwrap().write_all_at(&model.data, 1 << 20).unwrap();

    let server = env.start();
    server.wait_for("control channel: ");
    assert_eq!(fs::metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600, "the socket is not private");
    let mut ctl = Control::connect(&env);
    let hello = ctl.hello.clone();
    assert_eq!(field(&hello, "name"), "e2e");
    assert_eq!(num(&hello, "size"), DISK as u64);
    assert_eq!(num(&hello, "used"), 0);
    assert_eq!(num(&hello, "jobs"), 0);
    assert!(field(&hello, "serial").starts_with("CACHEDISK"), "{hello}");
    assert!(server.log().contains(&format!("(serial {})", field(&hello, "serial"))), "{}", server.log());
    let line = num(&hello, "line");

    // Count, then fetch two ranges; a range past the end is refused.
    let ranges = [(0u64, 8u64 << 20), (16 << 20, 4 << 20)];
    let count = ctl.ask_ranges("count", &ranges);
    assert_eq!((num(&count, "bytes"), num(&count, "on_ssd")), (12 << 20, 0), "{count}");
    assert_eq!(num(&count, "new_lines"), (12 << 20) / line, "{count}");
    let bad = ctl.ask_ranges("prefetch label=bad", &[(DISK as u64 - 4096, 8192)]);
    assert!(bad.starts_with("error ") && bad.contains("not%20inside%20the%20disk"), "{bad}");
    let ok = ctl.ask_ranges("prefetch label=e2e%20test parallel=2", &ranges);
    assert_eq!(num(&ok, "total"), 12 << 20, "{ok}");
    let job = num(&ok, "job");
    let done = ctl.watch(job);
    assert_eq!((field(&done, "state"), num(&done, "fetched"), num(&done, "skipped")), ("done", 12 << 20, 0), "{done}");
    let count = ctl.ask_ranges("count", &ranges);
    assert_eq!((num(&count, "on_ssd"), num(&count, "new_lines")), (12 << 20, 0), "{count}");

    // Again: everything is there already.
    let ok = ctl.ask_ranges("prefetch label=again", &ranges[..1]);
    let done = ctl.watch(num(&ok, "job"));
    assert_eq!((field(&done, "state"), num(&done, "fetched"), num(&done, "skipped")), ("done", 0, 8 << 20), "{done}");
    ctl.send("jobs");
    let (newest, oldest, end) = (ctl.recv(), ctl.recv(), ctl.recv());
    assert!(newest.starts_with("job ") && field(&newest, "label") == "again", "{newest}");
    assert_eq!((num(&oldest, "id"), field(&oldest, "label"), field(&oldest, "state")), (job, "e2e%20test", "done"));
    assert_eq!(end, "ok jobs=2");

    // The status file, the log and the command line show the jobs.
    let st = status_shows(&env, "prefetch_label", "again");
    assert_eq!((st["prefetch_state"].as_str(), st["prefetch_skipped_bytes"].as_str()), ("done", "8388608"), "{st:?}");
    assert!(st["prefetch"].starts_with("done: again, 0.0 MiB fetched, 8.0 MiB already on the SSD"), "{st:?}");
    let shown = cachedisk_ok(&["status", "-c", c]);
    assert!(shown.contains("prefetch = done: again") && !shown.contains("prefetch_"), "{shown}");
    server.wait_for(&format!("prefetch job {job} queued: e2e test, 12 MiB in 2 ranges"));
    server.wait_for(&format!("prefetch job {job}: done: e2e test, 12 MiB fetched, 0.0 MiB already on the SSD"));
    let jobs = cachedisk_ok(&["prefetch", "--status", "-c", c]);
    assert!(jobs.contains(&format!("e2e: job {job} done: e2e test (12 MiB of 12 MiB)")), "{jobs}");
    let json = cachedisk_ok(&["prefetch", "--status", "--json", "-c", c]);
    assert!(json.lines().any(|l| l.contains("\"label\":\"e2e test\"") && l.contains("\"fetched\":12582912")), "{json}");
    assert_eq!(cachedisk_ok(&["prefetch", "--cancel", "all", "-c", c]).trim(), "cancelled 0 jobs");

    // The protocol's other answers.
    assert_eq!(ctl.ask("keep on"), "ok");
    assert_eq!(ctl.ask("keep off"), "ok");
    assert!(ctl.ask("keep maybe").starts_with("error "));
    assert!(ctl.ask("format c:").starts_with("error unknown%20command"));
    assert!(ctl.ask_ranges("count", &[(0, 4096)]).starts_with("ok "));
    assert!(ctl.ask("count\nzz 10\nend").starts_with("error bad%20range"));
    assert_eq!(ctl.ask(&format!("cancel job={}", job + 99)), "ok cancelled=0");
    assert!(ctl.ask(&"x".repeat(300)).is_empty(), "a long line must end the connection");
    let mut wrong = Control::connect(&env);
    assert_eq!(wrong.ask("hello"), wrong.hello, "hello repeats the greeting");
    drop(wrong);
    let wrong = Control::open_with(&env, "cachedisk-control 2");
    assert_eq!(wrong.err().as_deref(), Some("error unknown%20protocol"));
    // At most 8 connections at once.
    let mut open: Vec<Control> = (0..8).map(|_| Control::connect(&env)).collect();
    assert_eq!(Control::open(&env).err().as_deref(), Some("error too%20many%20connections"));
    open.pop();
    let t = Instant::now();
    while Control::open(&env).is_err() {
        assert!(t.elapsed() < Duration::from_secs(5), "a closed connection did not free its place");
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(open);

    // The prefetched data reads back right, from the SSD.
    let mut ini = env.login();
    let per = (256 << 10) / BLOCK;
    for &(off, len) in &ranges {
        let (first, last) = (off as usize / BLOCK, (off + len) as usize / BLOCK);
        for lba in (first..last).step_by(per) {
            let got = ini.read(lba as u64, per as u32).unwrap();
            model.check(lba as u64, &got, "prefetched data");
        }
    }
    ini.logout().unwrap();
    let log = server.stop();
    let hits = total_hit_percent(&log);
    assert!(hits > 99.0, "only {hits}% of the reads of prefetched data came from the SSD:\n{log}");
    assert!(!log.contains("ERRORS"), "{log}");
    assert!(!sock.exists(), "the socket was left behind");
    let st = status_of(&env);
    assert!(!st.contains_key("prefetch"), "{st:?}");

    // A clean restart keeps what was prefetched; after a kill the cache
    // starts empty, and the socket the kill left behind is replaced.
    let server = env.start();
    server.wait_for("control channel: ");
    let count = Control::connect(&env).ask_ranges("count", &ranges);
    assert_eq!(num(&count, "on_ssd"), 12 << 20, "{count}");
    server.kill();
    assert!(sock.exists());
    let server = env.start();
    server.wait_for("control channel: ");
    let count = Control::connect(&env).ask_ranges("count", &ranges);
    assert_eq!(num(&count, "on_ssd"), 0, "{count}");
    server.stop();
}

#[test]
fn prefetch_needs_a_served_drive() {
    let env = Env::new("prefetch-off");
    let c = env.conf.to_str().unwrap();
    let out = cachedisk(&["prefetch", "--status", "-c", c]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("the drive is not being served"), "{err}");
    let out = cachedisk(&["prefetch", env.dir.to_str().unwrap(), "-c", c]);
    assert!(!out.status.success());
}

/// Without a way to find files' blocks on the disk (on macOS), the command
/// reads the files through the file system while serve keeps what those
/// reads bring in. On Linux it can tell that these files are on this
/// machine's own disk, not on the drive, and refuses.
#[test]
fn prefetch_reads_files_through_where_it_cannot_map_them() {
    let env = Env::new("prefetch-read");
    let c = env.conf.to_str().unwrap();
    let files = env.dir.join("files");
    fs::create_dir_all(files.join("sub")).unwrap();
    fs::write(files.join("a.bin"), vec![7u8; 300_000]).unwrap();
    fs::write(files.join("sub/b.bin"), vec![8u8; 5000]).unwrap();
    let server = env.start();
    server.wait_for("control channel: ");
    if cfg!(target_os = "linux") {
        // Refused without -c, whether the folder is on this machine's disk
        // or (a temporary folder in memory) on no disk at all.
        let out = cachedisk(&["prefetch", files.to_str().unwrap()]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{err}");
        assert!(
            err.contains("not on a drive cachedisk serves") || err.contains("name the drive with -c FILE"),
            "{err}"
        );
        // With -c: refused on a disk, read through on no disk.
        let out = cachedisk(&["prefetch", files.to_str().unwrap(), "-c", c]);
        let (text, err) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        if out.status.success() {
            assert!(text.contains("done: read 0.3 MiB through the file system"), "{text}");
        } else {
            assert!(err.contains("not on a drive cachedisk serves"), "{err}");
        }
        server.stop();
        return;
    }
    let plan = cachedisk_ok(&["prefetch", files.to_str().unwrap(), "-c", c, "--plan", "--json"]);
    let plan = plan.lines().find(|l| l.contains("\"event\":\"plan\"")).unwrap_or_else(|| panic!("{plan}"));
    assert!(
        plan.contains("\"files\":2") && plan.contains("\"read_files\":2") && plan.contains("\"to_fetch\":0"),
        "{plan}"
    );
    let out = cachedisk_ok(&["prefetch", files.to_str().unwrap(), "-c", c]);
    assert!(out.contains("2 files (0.3 MiB) to read through the file system"), "{out}");
    assert!(out.contains("done: read 0.3 MiB through the file system"), "{out}");
    server.stop();
}
