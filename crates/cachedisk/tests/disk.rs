//! End-to-end test of the disk backend: a partition of a loop device
//! (Linux) or of a disk image (macOS) holds the drive's data. `cachedisk
//! serve` runs as a child process and a minimal iSCSI initiator writes,
//! reads back and checks everything against a model of the disk, across a
//! kill; while serve runs, no other program can open the partition; on
//! macOS the disk image is detached while serve is down and attached again,
//! maybe as another disk (macOS ejects no disk while a partition of it is
//! open: a disk pulled out while serve runs takes real hardware, and the
//! Linux and Windows tests pull theirs); detach writes everything back,
//! and the partition itself then holds what the model says. Needs root
//! (and losetup, sfdisk and partx on Linux): skipped
//! without them, unless CACHEDISK_TEST_AS_ROOT is set (as in CI, which runs
//! this test as root).

#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "support/initiator.rs"]
mod initiator;

use initiator::{Initiator, BLOCK};
use std::fs::{self, File};
use std::io::Write;
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const DISK: usize = 32 << 20;
const IQN: &str = "iqn.2026-12.local.cachedisk:e2e";
/// cachedisk's partition type.
const OUR_TYPE: &str = "1CBECC3D-430E-450E-B7CC-65076847DD58";
/// Where the drive's partition starts on the loop device, in sectors: after
/// a partition of another kind.
#[cfg(target_os = "linux")]
const START: u64 = 18432;
const EBUSY: i32 = 16;

extern "C" {
    fn geteuid() -> u32;
}

fn cachedisk(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cachedisk")).args(args).output().expect("cannot run cachedisk")
}

fn cachedisk_ok(args: &[&str]) -> String {
    let out = cachedisk(args);
    assert!(out.status.success(), "cachedisk {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn have(tool: &str) -> bool {
    std::env::var_os("PATH")
        .into_iter()
        .chain([std::ffi::OsString::from("/usr/sbin:/sbin")])
        .any(|p| std::env::split_paths(&p).any(|d| d.join(tool).is_file()))
}

/// Runs a tool, with `input` on its standard input; its output.
fn run(program: &str, args: &[&str], input: &str) -> String {
    let mut child = Command::new(program)
        .args(args)
        .env("PATH", format!("{}:/usr/sbin:/sbin", std::env::var("PATH").unwrap_or_default()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("cannot run {program}: {e}"));
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{program} {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A disk with a GPT: a partition of another kind, then the drive's
/// partition, of cachedisk's type. The disk and the folder go at the end
/// (the folder stays if the test fails).
struct Lab {
    dir: PathBuf,
    /// The whole disk: `/dev/loop3`, `/dev/disk4`.
    dev: String,
    /// The partition's node for reads: `/dev/loop3p2`, `/dev/rdisk4s2`.
    part: String,
    guid: String,
    conf: PathBuf,
    addr: SocketAddr,
    secret: Vec<u8>,
}

impl Lab {
    fn new() -> Lab {
        let dir = std::env::temp_dir().join(format!("cachedisk-disk-e2e-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (dev, part, guid) = Self::disk(&dir);
        let mut lab = Lab {
            dir: dir.clone(),
            dev,
            part,
            guid: guid.clone(),
            conf: dir.join("cachedisk.conf"),
            addr: format!("127.0.0.1:{}", TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port())
                .parse()
                .unwrap(),
            secret: Vec::new(),
        };
        fs::write(
            &lab.conf,
            format!(
                "backend = disk\ndisk_partition = {guid}\ncache_path = {}\ncache_size = 160M\nlog_size = 64M\n\
                 listen = {}\nallowed_pids = any\nchap_secret_file = {}\nname = e2e\nnames = cachedisk\n\
                 stats_interval = 1\nfrontend = iscsi\n",
                dir.join("cache.bin").display(),
                lab.addr,
                dir.join("chap.txt").display()
            ),
        )
        .unwrap();
        let c = lab.conf.to_str().unwrap();
        cachedisk_ok(&["chap-create", "-c", c]);
        cachedisk_ok(&["cache-create", "-c", c]);
        // The new partition passes backend-check, which leaves it blank.
        let check = cachedisk_ok(&["backend-check", "-c", c]);
        assert!(check.contains("\nbackend-check passed"), "{check}");
        cachedisk_ok(&["image-format", "-c", c, "--yes-destroy-data", "--label", "e2e"]);
        lab.secret = fs::read_to_string(dir.join("chap.txt")).unwrap().trim().as_bytes().to_vec();
        lab
    }

    /// A loop device on a sparse file, with the drive's partition at
    /// [`START`], exactly as big as the virtual disk needs, with a unique
    /// GUID of this run's.
    #[cfg(target_os = "linux")]
    fn disk(dir: &Path) -> (String, String, String) {
        let image = dir.join("disk.img");
        File::create(&image).unwrap().set_len(128 << 20).unwrap();
        let dev = run("losetup", &["-f", "--show", "-P", image.to_str().unwrap()], "").trim().to_string();
        let guid = format!("5EC0D1E2-0B1A-4C3D-9E8F-{:012X}", std::process::id());
        let size = (DISK as u64 + (1 << 20)) / 512;
        let table = format!(
            "label: gpt\nstart=2048, size=16384, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name=data\n\
             start={START}, size={size}, type={OUR_TYPE}, uuid={guid}, name=\"cachedisk e2e\"\n"
        );
        run("sfdisk", &["--quiet", &dev], &table);
        // Where the kernel does not read the new table itself (a container).
        run("partx", &["--update", &dev], "");
        let part = format!("{dev}p2");
        let t = Instant::now();
        while !Path::new(&part).exists() {
            assert!(t.elapsed() < Duration::from_secs(10), "{part} did not appear");
            std::thread::sleep(Duration::from_millis(50));
        }
        (dev, part, guid)
    }

    /// A disk image, attached without mounting, with an HFS+ partition and
    /// the drive's partition, which diskutil makes (with a GUID of its own).
    #[cfg(target_os = "macos")]
    fn disk(dir: &Path) -> (String, String, String) {
        let image = dir.join("disk.dmg");
        let base = dir.join("disk");
        run("hdiutil", &["create", "-quiet", "-size", "256m", "-layout", "NONE", "-o", base.to_str().unwrap()], "");
        let dev = attach(&image);
        let ty = format!("%{OUR_TYPE}%");
        run(
            "diskutil",
            &[
                "partitionDisk",
                &dev,
                "GPT",
                "JHFS+",
                "Neighbour",
                "64M",
                &ty,
                "%noformat%",
                "48M",
                "Free Space",
                "Free",
                "R",
            ],
            "",
        );
        let name = dev.trim_start_matches("/dev/");
        let slice = (1..=4)
            .map(|i| format!("{name}s{i}"))
            .find(|s| plist(&run("diskutil", &["info", "-plist", s], ""), "Content").eq_ignore_ascii_case(OUR_TYPE))
            .expect("diskutil made no partition of cachedisk's type");
        let guid = plist(&run("diskutil", &["info", "-plist", &slice], ""), "DiskUUID");
        (dev, format!("/dev/r{slice}"), guid)
    }

    /// The partition's node for reads, found again by its GUID (macOS: a
    /// disk image attached again may be another disk).
    #[cfg(target_os = "macos")]
    fn find_again(&mut self) {
        let id = plist(&run("diskutil", &["info", "-plist", &self.guid], ""), "DeviceIdentifier");
        let whole = plist(&run("diskutil", &["info", "-plist", &self.guid], ""), "ParentWholeDisk");
        self.part = format!("/dev/r{id}");
        self.dev = format!("/dev/{whole}");
    }

    fn status(&self) -> String {
        fs::read_to_string(self.dir.join("e2e.status")).unwrap_or_default()
    }

    /// Waits until the status file has `line`.
    fn wait_status(&self, line: &str, secs: u64) {
        let t = Instant::now();
        while !self.status().lines().any(|l| l.starts_with(line)) {
            assert!(
                t.elapsed() < Duration::from_secs(secs),
                "the status file never showed {line:?}: {}",
                self.status()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn start(&self, n: usize) -> Server {
        let log = self.dir.join(format!("serve-{n}.log"));
        let child = Command::new(env!("CARGO_BIN_EXE_cachedisk"))
            .args(["serve", "-c", self.conf.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let s = Server { child, log };
        s.wait_for("serving ");
        s
    }

    fn login(&self) -> Initiator {
        Initiator::login(self.addr, IQN, "cachedisk", &self.secret).expect("login failed")
    }

    fn info(&self) -> String {
        cachedisk_ok(&["image-info", "-c", self.conf.to_str().unwrap()])
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        let _ = Command::new("losetup").args(["-d", &self.dev]).status();
        #[cfg(target_os = "macos")]
        let _ = Command::new("hdiutil").args(["detach", "-force", &self.dev]).output();
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

/// Attaches a disk image without mounting anything; its whole disk.
#[cfg(target_os = "macos")]
fn attach(image: &Path) -> String {
    let out = run("hdiutil", &["attach", "-noverify", "-nomount", image.to_str().unwrap()], "");
    out.lines().next().and_then(|l| l.split_whitespace().next()).expect("hdiutil names no disk").to_string()
}

/// Detaches a disk image whose partition a process that just ended had
/// open: tried for a while, as the system lets go of it.
#[cfg(target_os = "macos")]
fn detach_image(dev: &str) {
    let t = Instant::now();
    loop {
        let out = Command::new("hdiutil").args(["detach", dev]).output().expect("cannot run hdiutil");
        if out.status.success() {
            return;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "hdiutil detach {dev}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The value of `key` in a plist that diskutil wrote (a string or a
/// number).
#[cfg(target_os = "macos")]
fn plist(text: &str, key: &str) -> String {
    let tag = format!("<key>{key}</key>");
    let Some(at) = text.find(&tag) else { return String::new() };
    let rest = text[at + tag.len()..].trim_start();
    let body = &rest[rest.find('>').map_or(0, |i| i + 1)..];
    body[..body.find('<').unwrap_or(0)].to_string()
}

/// A running `cachedisk serve`.
struct Server {
    child: Child,
    log: PathBuf,
}

impl Server {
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

    /// Waits for serve to end by itself; its log.
    fn wait_exit(mut self) -> String {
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

    /// Kills serve at once (SIGKILL), like a crash or power loss of the
    /// service; its log.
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
}

/// Random writes, reads, unmaps and flushes, half of them in a 4 MiB hot
/// spot so that reads hit the cache.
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

#[test]
fn a_drive_on_a_partition_keeps_its_data_through_a_kill_and_a_detach() {
    let must = std::env::var_os("CACHEDISK_TEST_AS_ROOT").is_some();
    // SAFETY: no arguments.
    let root = unsafe { geteuid() } == 0;
    let tools: &[&str] =
        if cfg!(target_os = "linux") { &["losetup", "sfdisk", "partx"] } else { &["hdiutil", "diskutil"] };
    let missing: Vec<&str> = tools.iter().copied().filter(|t| !have(t)).collect();
    if !root || !missing.is_empty() {
        assert!(!must, "cannot run: root {root}, missing {missing:?}");
        eprintln!("skipped: needs root (root: {root}) and {missing:?}");
        return;
    }
    #[allow(unused_mut)]
    let mut lab = Lab::new();
    let c = lab.conf.to_str().unwrap().to_string();
    let c = c.as_str();
    let info = lab.info();
    assert!(info.contains(&lab.part), "image-info names the partition: {info}");
    // A new partition (of a sparse file, or a new disk image) reads as
    // zeros.
    let mut model = Model { data: vec![0; DISK], known: vec![true; DISK / BLOCK] };
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);

    // 1. Random I/O; while serve runs, the partition is its alone.
    let server = lab.start(0);
    let log = server.log();
    assert!(log.contains(&lab.part), "the log names the partition:\n{log}");
    // The status file names the backend and the partition's GUID.
    lab.wait_status("state = serving", 10);
    let status = lab.status();
    assert!(status.contains("\nbackend = disk\n"), "{status}");
    assert!(status.contains(&format!("\nvolume = {}\n", lab.guid)), "{status}");
    let mut ini = lab.login();
    random_io(&mut ini, &mut model, &mut rng, 600);
    model.verify_all(&mut ini, "first run");
    // Linux: serve's exclusive open keeps out another exclusive one; macOS:
    // its exclusive lock keeps out any other open.
    #[cfg(target_os = "linux")]
    let e = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().read(true).custom_flags(0o200).open(&lab.part).unwrap_err()
    };
    #[cfg(target_os = "macos")]
    let e = File::open(&lab.part).unwrap_err();
    assert_eq!(e.raw_os_error(), Some(EBUSY), "another open of {}: {e}", lab.part);
    let out = cachedisk(&["image-format", "-c", c, "--yes-destroy-data"]);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("in use"), "{out:?}");
    let out = cachedisk(&["backend-check", "-c", c, "--yes-destroy-data"]);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("in use"), "{out:?}");

    // 2. More I/O, then serve is killed without logging out: every
    // acknowledged write is there after it starts again.
    random_io(&mut ini, &mut model, &mut rng, 300);
    drop(ini);
    server.kill();
    let server = lab.start(1);
    let log = server.log();
    assert!(log.contains("cold start: the cache was not closed cleanly"), "{log}");
    let mut ini = lab.login();
    model.verify_all(&mut ini, "after a kill");
    random_io(&mut ini, &mut model, &mut rng, 200);
    model.verify_all(&mut ini, "after more I/O");

    // 3. macOS: serve is killed with writes in its cache, and the disk
    // image is detached and attached again, maybe as another disk: serve
    // finds the partition by its GUID wherever it is now, and every write
    // is there. (macOS refuses to eject a disk while a partition of it is
    // open, even with -force.)
    #[cfg(target_os = "macos")]
    let (server, ini) = {
        random_io(&mut ini, &mut model, &mut rng, 100);
        drop(ini);
        server.kill();
        detach_image(&lab.dev);
        attach(&lab.dir.join("disk.dmg"));
        lab.find_again();
        let server = lab.start(2);
        let log = server.log();
        assert!(log.contains(&lab.part), "the log names the partition where it is now:\n{log}");
        let mut ini = lab.login();
        model.verify_all(&mut ini, "after the disk came back");
        random_io(&mut ini, &mut model, &mut rng, 200);
        model.verify_all(&mut ini, "after more I/O on the disk that came back");
        (server, ini)
    };
    ini.logout().unwrap();

    // 4. Detach: everything is written back, the image is released, and
    // the partition holds what the model says.
    cachedisk_ok(&["detach", "-c", c]);
    let log = server.wait_exit();
    assert!(log.contains("detached: everything is on the disk, and the volume is released"), "{log}");
    assert!(!log.contains("ERRORS"), "{log}");
    let info = lab.info();
    assert!(info.lines().any(|l| l.starts_with("dirty:") && l.ends_with("false")), "{info}");
    let mut got = cachedisk_engine::align::AlignedBuf::zeroed(DISK);
    File::open(&lab.part).unwrap().read_exact_at(&mut got, 1 << 20).unwrap();
    model.check(0, &got, "the partition itself");
}
