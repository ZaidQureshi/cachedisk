//! End-to-end tests of the nbd backend against NBD servers people run:
//! nbdkit and qemu-nbd, each serving a file. `volumes nbd` lists the
//! export, backend-check passes, and a drive served from it keeps every
//! write while the server is killed and started again, checked through a
//! minimal iSCSI initiator against a model of the disk and, at the end, in
//! the server's file itself.
//!
//! Skipped where nbdkit or qemu-nbd is not installed, unless
//! CACHEDISK_TEST_NBD is set (the Linux CI job sets it, so that a missing
//! server fails instead).

#![cfg(unix)]

#[path = "support/initiator.rs"]
mod initiator;

use initiator::{Initiator, BLOCK};
use std::fs::{self, File};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const DISK: usize = 32 << 20;
const IQN: &str = "iqn.2026-12.local.cachedisk:e2enbd";

fn cachedisk(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cachedisk")).args(args).output().expect("cannot run cachedisk")
}

fn cachedisk_ok(args: &[&str]) -> String {
    let out = cachedisk(args);
    assert!(
        out.status.success(),
        "cachedisk {args:?} failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// The program on PATH, or `None` (and the test is skipped) where it is not
/// installed and CACHEDISK_TEST_NBD does not ask for it.
fn tool(name: &str) -> Option<PathBuf> {
    let found = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|d| d.join(name))
        .find(|p| p.is_file());
    if found.is_none() {
        assert!(std::env::var_os("CACHEDISK_TEST_NBD").is_none(), "{name} is not installed");
        eprintln!("skipped: {name} is not installed");
    }
    found
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Nbdkit,
    QemuNbd,
}

/// An NBD server serving `file` on 127.0.0.1.
struct NbdServer {
    kind: Kind,
    program: PathBuf,
    file: PathBuf,
    port: u16,
    log: PathBuf,
    pid_file: PathBuf,
    child: Option<Child>,
}

impl NbdServer {
    fn start(kind: Kind, program: PathBuf, file: &Path, dir: &Path) -> NbdServer {
        let mut s = NbdServer {
            kind,
            program,
            file: file.to_path_buf(),
            port: 0,
            log: dir.join("nbd-server.log"),
            pid_file: dir.join("nbd-server.pid"),
            child: None,
        };
        // A port that was free a moment ago can be taken before the server
        // binds it (the other test runs at the same time): then another.
        for _ in 0..5 {
            s.port = free_port();
            if s.try_run() {
                return s;
            }
        }
        panic!("the NBD server found no free port: {}", s.log());
    }

    /// The export's name.
    fn export(&self) -> &'static str {
        match self.kind {
            Kind::Nbdkit => "",
            Kind::QemuNbd => "e2e",
        }
    }

    /// Starts the server again, on the same port.
    fn run(&mut self) {
        assert!(self.try_run(), "the NBD server cannot listen on port {} again: {}", self.port, self.log());
    }

    /// Starts the server on `self.port`: true once it serves there, false
    /// if the port is taken.
    fn try_run(&mut self) -> bool {
        let (port, file) = (self.port.to_string(), self.file.to_str().unwrap().to_string());
        let pid_file = self.pid_file.to_str().unwrap().to_string();
        let args: Vec<String> = match self.kind {
            Kind::Nbdkit => {
                ["--foreground", "--exit-with-parent", "-i", "127.0.0.1", "-p", &port, "-P", &pid_file, "file", &file]
                    .map(String::from)
                    .to_vec()
            }
            Kind::QemuNbd => [
                "--persistent",
                "-f",
                "raw",
                "-x",
                "e2e",
                "-b",
                "127.0.0.1",
                "-p",
                &port,
                "--pid-file",
                &pid_file,
                "--discard=unmap",
                &file,
            ]
            .map(String::from)
            .to_vec(),
        };
        let _ = fs::remove_file(&self.pid_file);
        let logged = self.log().len();
        let log = fs::OpenOptions::new().create(true).append(true).open(&self.log).unwrap();
        let mut child = Command::new(&self.program).args(&args).stdout(Stdio::null()).stderr(log).spawn().unwrap();
        // Up once it has written its process ID, which both servers do only
        // once they listen: a connection that gets through may reach
        // another program that holds the port.
        let t = Instant::now();
        loop {
            let pid = fs::read_to_string(&self.pid_file).ok().and_then(|p| p.trim().parse::<u32>().ok());
            if pid == Some(child.id()) {
                self.child = Some(child);
                return true;
            }
            if let Some(status) = child.try_wait().unwrap() {
                let said = self.log().get(logged..).unwrap_or_default().to_string();
                assert!(said.contains("Address already in use"), "the NBD server exited with {status}: {said}");
                return false;
            }
            assert!(t.elapsed() < Duration::from_secs(20), "the NBD server did not start: {}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Kills the server at once (SIGKILL), as a crash does.
    fn kill(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for NbdServer {
    fn drop(&mut self) {
        self.kill();
    }
}

/// A running `cachedisk serve`.
struct Serve {
    child: Child,
    log: PathBuf,
}

impl Serve {
    fn start(conf: &Path, log: &Path) -> Serve {
        let child = Command::new(env!("CARGO_BIN_EXE_cachedisk"))
            .args(["serve", "-c", conf.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(File::create(log).unwrap())
            .spawn()
            .unwrap();
        let s = Serve { child, log: log.to_path_buf() };
        s.wait_for("serving ", 30);
        s
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn wait_for(&self, what: &str, secs: u64) {
        let t = Instant::now();
        while !self.log().contains(what) {
            assert!(t.elapsed() < Duration::from_secs(secs), "no {what:?} in the log:\n{}", self.log());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Waits until a statistics line says the write log is empty.
    fn wait_written_back(&self) {
        let t = Instant::now();
        loop {
            let log = self.log();
            if log.lines().rev().find(|l| l.contains(" used (")).is_some_and(|l| l.contains("; log 0.0 MiB of ")) {
                return;
            }
            assert!(t.elapsed() < Duration::from_secs(60), "writeback did not finish:\n{log}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Stops it with SIGTERM; returns its log.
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
            assert!(t.elapsed() < Duration::from_secs(60), "serve did not stop:\n{}", self.log());
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Serve {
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

/// What the disk should hold; unmapped blocks are unknown until written
/// again.
struct Model {
    data: Vec<u8>,
    known: Vec<bool>,
}

impl Model {
    fn check(&self, lba: u64, got: &[u8], context: &str) {
        for (i, chunk) in got.chunks(BLOCK).enumerate() {
            let b = lba as usize + i;
            if self.known[b] {
                assert!(chunk == &self.data[b * BLOCK..(b + 1) * BLOCK], "{context}: block {b} differs");
            }
        }
    }

    fn verify_all(&self, ini: &mut Initiator, context: &str) {
        let per = (256 << 10) / BLOCK;
        for lba in (0..DISK / BLOCK).step_by(per) {
            let got = ini.read(lba as u64, per as u32).unwrap();
            self.check(lba as u64, &got, context);
        }
    }

    /// Checks the server's file itself: the virtual disk starts 1 MiB in.
    fn verify_file(&self, file: &Path) {
        let mut got = vec![0u8; DISK];
        File::open(file).unwrap().read_exact_at(&mut got, 1 << 20).unwrap();
        self.check(0, &got, "the NBD server's file");
    }
}

fn write(ini: &mut Initiator, model: &mut Model, rng: &mut Rng) {
    let blocks = (DISK / BLOCK) as u64;
    let len = 1 + rng.below(64);
    let start = rng.below(blocks - len);
    let (s, n) = (start as usize, len as usize);
    let mut buf = vec![0u8; n * BLOCK];
    rng.fill(&mut buf);
    ini.write(start, &buf).unwrap_or_else(|e| panic!("write at {start}: {e}"));
    model.data[s * BLOCK..(s + n) * BLOCK].copy_from_slice(&buf);
    model.known[s..s + n].fill(true);
}

/// Random writes, reads, unmaps and flushes.
fn random_io(ini: &mut Initiator, model: &mut Model, rng: &mut Rng, ops: usize) {
    let blocks = (DISK / BLOCK) as u64;
    for op in 0..ops {
        let len = 1 + rng.below(64);
        let start = rng.below(blocks - len);
        let (s, n) = (start as usize, len as usize);
        match rng.below(20) {
            0..=8 => write(ini, model, rng),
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

/// A drive on the server's export, from `volumes nbd` to a clean stop, with
/// the server killed and started again while the drive is served.
fn drive_rides_out_a_server_restart(kind: Kind, program: &str) {
    let Some(program) = tool(program) else { return };
    let name = if kind == Kind::Nbdkit { "nbdkit" } else { "qemu-nbd" };
    let dir = std::env::temp_dir().join(format!("cachedisk-e2e-nbd-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("export.img");
    File::create(&file).unwrap().set_len(DISK as u64 + (1 << 20)).unwrap();
    let mut server = NbdServer::start(kind, program, &file, &dir);
    let address = format!("127.0.0.1:{}", server.port);

    // The export is listed, blank.
    let listed = cachedisk_ok(&["volumes", "nbd", "--nbd-address", &address, "--json"]);
    assert!(listed.contains(&format!("\"nbd_export\": \"{}\"", server.export())), "{listed}");
    assert!(listed.contains("\"kind\": \"blank\""), "{listed}");
    // What setup's command line names it by: the export's URI.
    assert!(listed.contains(&format!("\"named\": \"nbd://{address}/")), "{listed}");

    let addr: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let conf = dir.join("cachedisk.conf");
    let export = match server.export() {
        "" => String::new(),
        e => format!("nbd_export = {e}\n"),
    };
    fs::write(
        &conf,
        format!(
            "backend = nbd\nnbd_address = {address}\n{export}nbd_settle = 1\ncache_path = {}\ncache_size = 160M\n\
             log_size = 64M\nlisten = {addr}\nallowed_pids = any\nchap_secret_file = {}\nname = e2enbd\n\
             names = cachedisk\nstats_interval = 1\nfrontend = iscsi\n",
            dir.join("cache.bin").display(),
            dir.join("chap.txt").display()
        ),
    )
    .unwrap();
    let c = conf.to_str().unwrap();
    let check = cachedisk_ok(&["backend-check", "-c", c]);
    assert!(check.contains("\nbackend-check passed"), "{check}");
    cachedisk_ok(&["chap-create", "-c", c]);
    cachedisk_ok(&["cache-create", "-c", c]);
    cachedisk_ok(&["image-format", "-c", c, "--yes-destroy-data", "--label", "e2e"]);
    let secret = fs::read_to_string(dir.join("chap.txt")).unwrap().trim().as_bytes().to_vec();
    let login = || Initiator::login(addr, IQN, "cachedisk", &secret).expect("login failed");

    let mut model = Model { data: vec![0; DISK], known: vec![true; DISK / BLOCK] };
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let serve = Serve::start(&conf, &dir.join("serve.log"));
    assert!(serve.log().contains(&format!("nbd://{address}/")), "{}", serve.log());
    let mut ini = login();
    random_io(&mut ini, &mut model, &mut rng, 300);
    model.verify_all(&mut ini, "first run");

    // The server dies. Writes still land in the write log; write-back
    // finds the server gone.
    server.kill();
    for _ in 0..40 {
        write(&mut ini, &mut model, &mut rng);
    }
    serve.wait_for("link down", 30);
    // It comes back, and the drive with it.
    server.run();
    serve.wait_for("link up again", 30);
    random_io(&mut ini, &mut model, &mut rng, 300);
    model.verify_all(&mut ini, "after the server came back");
    ini.logout().unwrap();
    serve.wait_written_back();
    let log = serve.stop();
    assert!(log.contains("connected to the NBD server again"), "{log}");
    // The drive's messages name the NBD server, not a NAS.
    assert!(log.contains(" NBD server link down: ") && log.contains(" NBD server link up again after "), "{log}");
    assert!(!log.contains("NAS link down") && !log.contains("the NAS did not answer"), "{log}");
    // Write-back failed while the server was gone, and nothing else did.
    let totals = log.lines().find(|l| l.contains("totals: ")).expect("no totals line");
    assert!(totals.contains("1 outage(s) in all"), "{totals}");
    assert!(totals.contains("ERRORS: SSD reads 0, SSD writes 0, NAS trims 0, writeback "), "{totals}");
    drop(server);
    model.verify_file(&file);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_drive_on_nbdkit_rides_out_a_server_restart() {
    drive_rides_out_a_server_restart(Kind::Nbdkit, "nbdkit");
}

#[test]
fn a_drive_on_qemu_nbd_rides_out_a_server_restart() {
    drive_rides_out_a_server_restart(Kind::QemuNbd, "qemu-nbd");
}
