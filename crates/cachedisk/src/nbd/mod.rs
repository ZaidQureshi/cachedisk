//! The Linux frontend: the served disk becomes /dev/nbdN through the
//! kernel's own NBD driver, set up over generic netlink and fed over a Unix
//! socket pair, so nothing listens on any port and no other tool is needed.
//!
//! The device is made with `nbd_connections` connections (one by default),
//! 512-byte blocks (as the Windows frontend's 512e disk, so a partition
//! table works on both), and no request timeout of the driver's own. With
//! one connection the block layer's timer is 5 s: requests a crashed serve
//! took with it are sent again within 5 s of the next serve taking the
//! device back. With more, the driver drops a connection whose request
//! outlasts that timer, so it is set longer than serve may hold a request
//! for the NAS, and such requests come back only after it. The device's
//! backend name ("nasdisk:NAME:VOLUME") is how that next serve finds it, in
//! /sys/block/nbdN/backend; it keeps the number of connections it was made
//! with.
//!
//! A stop or detach is refused while the device is mounted, claimed (device
//! mapper, LVM, RAID, swap) or open in a process: the kernel would fail the
//! file system's I/O once the device goes.

mod direct;
mod netlink;
mod qos;
pub(crate) mod server;

use crate::config::{Config, CpuWake};
use crate::localdisks::unescape;
use crate::names::Names;
use cachedisk_engine::Engine;
use iscsi_target::{debug, info, warn, TargetStats};
use server::Server;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

/// Seconds that requests wait for the next serve, once one ended without detaching the device.
const DEAD_CONN_TIMEOUT: u64 = 120;

/// The block layer's timer with one connection: a request sent on a connection that was replaced since is sent
/// again when it fires.
const IO_TIMEOUT_MS: u32 = 5000;

/// With several connections the timer drops the connection of a request that outlasts it. So it is this much
/// longer than serve may hold a request for the NAS.
const MULTI_CONN_TIMER_MARGIN_S: u64 = 30;

/// The kernel's largest request.
const MAX_SECTORS_KB: u32 = 1024;

const LOGICAL_BLOCK: u64 = 512;

/// How long a stop waits for the requests in flight, and for an open of the device to go away.
const DRAIN_WAIT: Duration = Duration::from_secs(10);
const IN_USE_WAIT: Duration = Duration::from_secs(3);

/// For each file system on the device, at a shutdown.
const SHUTDOWN_SYNC_WAIT: Duration = Duration::from_secs(30);

const O_EXCL: i32 = 0o200;

pub(crate) struct Nbd {
    index: u32,
    backend: String,
    server: Option<Server>,
    /// The device was detached.
    released: bool,
}

fn io_timeout_ms(cfg: &Config, connections: usize) -> u32 {
    if connections <= 1 {
        return IO_TIMEOUT_MS;
    }
    let s = cfg.nas_fail_fast + cfg.nas_wait + MULTI_CONN_TIMER_MARGIN_S;
    s.saturating_mul(1000).min(u32::MAX.into()) as u32
}

/// The number of connections a device was made with: the block layer has a queue for each.
fn connections_of(index: u32) -> Option<usize> {
    let queues = fs::read_dir(sys(index).join("mq")).ok()?.flatten();
    let n = queues.filter(|e| file_name(e).parse::<u32>().is_ok()).count();
    (n > 0).then_some(n)
}

/// The device's backend name for this disk and volume.
pub(crate) fn backend_id(names: Names, name: &str, volume: &cachedisk_engine::Uuid) -> String {
    names.backend_id(name, &volume.to_string())
}

fn sys(index: u32) -> PathBuf {
    format!("/sys/block/nbd{index}").into()
}

fn file_name(e: &fs::DirEntry) -> String {
    e.file_name().to_string_lossy().into_owned()
}

fn find_backend(backend: &str) -> Option<u32> {
    fs::read_dir("/sys/block").ok()?.flatten().find_map(|e| {
        let index = file_name(&e).strip_prefix("nbd")?.parse().ok()?;
        (fs::read_to_string(e.path().join("backend")).ok()?.trim() == backend).then_some(index)
    })
}

/// Best effort.
fn set_queue(index: u32, what: &str, value: u32) {
    let p = sys(index).join("queue").join(what);
    if let Err(e) = fs::write(&p, value.to_string()) {
        warn!("cannot set {} to {value}: {e}", p.display());
    }
}

/// Has the kernel announce the device again: it announces a new one before the backend file is there, which
/// udev's rule for /dev/cachedisk/NAME matches, and a detached one before that file is gone.
fn announce(index: u32) {
    let _ = fs::write(sys(index).join("uevent"), "change");
}

/// Guards serve against the deadlock of a disk served from user space when memory is low: the kernel writes to
/// the disk to free memory, and serve needs memory to take the writes. Call before any thread starts.
pub(crate) fn harden() {
    extern "C" {
        fn prctl(option: i32, arg2: u64, arg3: u64, arg4: u64, arg5: u64) -> i32;
        fn mlockall(flags: i32) -> i32;
    }
    const PR_SET_IO_FLUSHER: i32 = 57;
    const MCL_CURRENT: i32 = 1;
    const MCL_FUTURE: i32 = 2;
    const MCL_ONFAULT: i32 = 4;
    let check = |ok: bool, what: &str| {
        if !ok {
            let e = io::Error::last_os_error();
            warn!("cannot {what} ({e}): under memory pressure the drive may stall");
        }
    };
    // Memory reclaim must not wait on this process (Linux 5.6): serve answers the block I/O that reclaim itself
    // may be waiting for.
    // SAFETY: only integers.
    check(unsafe { prctl(PR_SET_IO_FLUSHER, 1, 0, 0, 0) } == 0, "mark cachedisk as an I/O flusher");
    // What is mapped now, then what will be, once it is first used (Linux 4.4). The second call leaves the pages
    // of the first locked.
    // SAFETY: only integers.
    let locked = unsafe { mlockall(MCL_CURRENT) == 0 && mlockall(MCL_FUTURE | MCL_ONFAULT) == 0 };
    check(locked, "lock cachedisk's memory");
    if let Err(e) = fs::write("/proc/self/oom_score_adj", "-1000") {
        warn!("cannot keep the OOM killer away from cachedisk: {e}");
    }
}

/// Keeps the CPUs awake while requests come in, if the settings and the system let it.
fn cpu_latency(cfg: &Config) -> Option<Arc<qos::CpuLatency>> {
    let us = match cfg.cpu_latency_us {
        CpuWake::Off => return None,
        CpuWake::Within(us) => us,
        CpuWake::Auto => qos::shallowest_idle_us().or_else(|| {
            debug!("the CPUs list no idle states: nothing to keep them out of while the drive is busy");
            None
        })?,
    };
    qos::CpuLatency::start(us)
        .map_err(|e| warn!("cannot keep the CPUs awake while the drive is busy: {e}"))
        .ok()
        .map(Arc::new)
}

/// Gives the device a serve left new connections. False if the kernel kept nothing of it: it takes a new device
/// then.
fn take_back(index: u32, size: u64, backend: &str, fds: &[RawFd]) -> io::Result<bool> {
    let sectors = fs::read_to_string(sys(index).join("size")).ok().and_then(|s| s.trim().parse::<u64>().ok());
    let was = sectors.unwrap_or(0) * 512;
    if was != size {
        return Err(io::Error::other(format!(
            "/dev/nbd{index} was left by an earlier serve of this volume with {was} bytes, not {size}; detach it \
             (nbd-client -d /dev/nbd{index}) once nothing uses it"
        )));
    }
    match netlink::reconfigure(index, backend, fds) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Err(e),
        Err(e) => {
            warn!("cannot take back /dev/nbd{index} ({e}); attaching a new device");
            Ok(false)
        }
    }
}

impl Nbd {
    /// Serves the engine's disk as a new device, or as the one that a serve of the same disk and volume left.
    pub(crate) fn attach(engine: Arc<Engine>, cfg: &Config) -> Result<Nbd, String> {
        let size = engine.virtual_size();
        let backend = backend_id(cfg.names, &cfg.name, &engine.image().image_uuid);
        let left = find_backend(&backend);
        let mut connections = cfg.nbd_connections;
        if let Some((index, n)) = left.and_then(|i| Some((i, connections_of(i)?))) {
            if n != connections {
                info!(
                    "/dev/nbd{index} was made with {n} connection(s): nbd_connections = {connections} takes effect \
                     once it is detached"
                );
                connections = n;
            }
        }
        let qos = cpu_latency(cfg);
        let pairs = (0..connections).map(|_| UnixStream::pair()).collect::<io::Result<Vec<_>>>();
        let (kernel, ours): (Vec<_>, Vec<_>) =
            pairs.map_err(|e| format!("cannot make a socket pair: {e}"))?.into_iter().unzip();
        let probes = ours.iter().map(UnixStream::try_clone).collect::<io::Result<Vec<_>>>();
        let probes = probes.map_err(|e| format!("cannot duplicate a socket: {e}"))?;
        let tuning = server::Tuning {
            workers: cfg.workers,
            batching: cfg.reply_batching,
            send_buffer: cfg.nbd_send_buffer,
            qos,
            direct: cfg.direct_reads.then_some(cfg.direct_reads_max),
        };
        // Before the device exists: the kernel may read the partition table at once.
        let server = Server::start(engine, ours, tuning).map_err(|e| format!("cannot start the NBD threads: {e}"))?;
        let fds: Vec<RawFd> = kernel.iter().map(AsRawFd::as_raw_fd).collect();
        let attach = || {
            if let Some(index) = left {
                if take_back(index, size, &backend, &fds)? {
                    return Ok((index, true));
                }
            }
            let multi = if connections > 1 { server::FLAG_CAN_MULTI_CONN } else { 0 };
            let index = netlink::connect(&netlink::Connect {
                size,
                block: LOGICAL_BLOCK,
                timeout: 0,
                dead_timeout: DEAD_CONN_TIMEOUT,
                server_flags: server::FLAG_HAS_FLAGS
                    | server::FLAG_SEND_FLUSH
                    | server::FLAG_SEND_FUA
                    | server::FLAG_SEND_TRIM
                    | multi,
                backend: &backend,
                fds: &fds,
            })?;
            Ok((index, false))
        };
        let attached: io::Result<_> = attach();
        // The kernel holds the sockets it kept: with ours gone, the others are closed.
        drop(kernel);
        let attached = attached.and_then(|(index, took_back)| {
            if probes.iter().any(peer_closed) {
                return Err(io::Error::other(format!(
                    "/dev/nbd{index} is still served by another process (its connection is alive); stop that \
                     process first"
                )));
            }
            Ok((index, took_back))
        });
        drop(probes);
        let (index, took_back) = match attached {
            Ok(a) => a,
            Err(e) => {
                server.stop("the device could not be attached");
                return Err(e.to_string());
            }
        };
        let timeout = io_timeout_ms(cfg, connections);
        if took_back {
            // It has its queue settings. Setting max_sectors_kb again would freeze the queue until the requests
            // that the old serve took with it are sent again.
            info!("took back /dev/nbd{index}, which an earlier serve left attached");
        } else {
            set_queue(index, "io_timeout", timeout);
            set_queue(index, "max_sectors_kb", MAX_SECTORS_KB);
        }
        if connections > 1 {
            info!(
                "/dev/nbd{index} has {connections} connections; requests a crashed serve took with it come back \
                 after {} s",
                timeout / 1000
            );
        }
        announce(index);
        Ok(Nbd { index, backend, server: Some(server), released: false })
    }

    pub(crate) fn device(&self) -> String {
        format!("/dev/nbd{}", self.index)
    }

    pub(crate) fn backend(&self) -> &str {
        &self.backend
    }

    pub(crate) fn stats(&self) -> TargetStats {
        self.server.as_ref().map(Server::stats).unwrap_or_default()
    }

    /// See [`Server::direct_reads`].
    pub(crate) fn direct_reads(&self) -> Option<usize> {
        self.server.as_ref()?.direct_reads()
    }

    /// Why the kernel ended the connections, if it did without our detach: nothing is left to serve.
    pub(crate) fn lost(&self) -> Option<String> {
        self.server.as_ref().filter(|_| !self.released)?.ended()
    }

    /// The device and where it is mounted, for the status file.
    pub(crate) fn describe(&self) -> String {
        let dev = self.device();
        if self.released {
            return format!("{dev} detached");
        }
        match &mount_points(self.index)[..] {
            [] => format!("{dev} (not mounted)"),
            mounts => format!("{dev} mounted at {}", mounts.join(", ")),
        }
    }

    /// Detaches the device. Refused, saying why, while it is in use or requests are in flight.
    pub(crate) fn release(&mut self) -> Result<(), String> {
        if self.released {
            return Ok(());
        }
        let t = Instant::now();
        while let Some(why) = in_use(self.index) {
            // udev and blkid open a device for a moment after every change: only an open that lasts counts.
            if t.elapsed() >= IN_USE_WAIT || !mount_points(self.index).is_empty() {
                return Err(why);
            }
            sleep(Duration::from_millis(100));
        }
        // Nothing can mount the device while it is claimed.
        let claim = open_exclusive(&self.device()).ok();
        self.drain()?;
        self.detach_now("detached")?;
        drop(claim);
        announce(self.index);
        Ok(())
    }

    /// Waits for the requests in flight.
    fn drain(&self) -> Result<(), String> {
        let Some(server) = &self.server else { return Ok(()) };
        let t = Instant::now();
        loop {
            let (n, held) = server.in_flight();
            if n == 0 {
                return Ok(());
            }
            if t.elapsed() >= DRAIN_WAIT {
                let held = if held > 0 { format!(", {held} of them waiting for the NAS") } else { String::new() };
                return Err(format!("{n} request(s) to {} are still in flight{held}", self.device()));
            }
            sleep(Duration::from_millis(20));
        }
    }

    /// The server, to stop it, once it logged its failed requests.
    fn take_server(&mut self) -> Option<Server> {
        let server = self.server.take()?;
        let (errors, holds) = server.errors_and_holds();
        if errors + holds > 0 {
            info!("NBD requests that failed: {errors}; that waited for the NAS: {holds}");
        }
        Some(server)
    }

    fn detach_now(&mut self, why: &str) -> Result<(), String> {
        netlink::disconnect(self.index).map_err(|e| e.to_string())?;
        self.released = true;
        if let Some(server) = self.take_server() {
            // The kernel closes the connections.
            let t = Instant::now();
            while server.ended().is_none() && t.elapsed() < Duration::from_secs(5) {
                sleep(Duration::from_millis(10));
            }
            server.stop(why);
        }
        info!("detached {}", self.device());
        Ok(())
    }

    /// The system goes down: the file systems on the device write what they hold through this serve, into the
    /// cache, and the device is detached whatever uses it. Later writes fail, but nothing acknowledged is lost: a
    /// file system that stayed mounted replays its journal at its next mount.
    pub(crate) fn shutdown(&mut self) {
        if self.released {
            return;
        }
        let dev = self.device();
        let mounts = mount_points(self.index);
        if mounts.is_empty() {
            match self.release() {
                Ok(()) => return,
                Err(why) => warn!("{why}; detaching {dev} anyway, as the system is shutting down"),
            }
        } else {
            warn!("{dev} is still mounted at {}; syncing, then detaching it anyway", mounts.join(", "));
            for m in &mounts {
                match sync_file_system(m, SHUTDOWN_SYNC_WAIT) {
                    Ok(()) => info!("synced {m}"),
                    Err(e) => warn!("{e}"),
                }
            }
        }
        if let Err(e) = self.drain() {
            warn!("{e}; they fail");
        }
        if let Err(e) = self.detach_now("the system is shutting down") {
            warn!("cannot detach {dev}: {e}");
        }
    }

    /// Stops serving. A device that was not detached stays, for the next serve to take back.
    pub(crate) fn stop(mut self) -> TargetStats {
        let stats = self.stats();
        if let Some(server) = self.take_server() {
            if !self.released {
                warn!(
                    "{} stays attached without a server: its requests wait up to {DEAD_CONN_TIMEOUT} s for the next \
                     serve",
                    self.device()
                );
            }
            server.stop("serve is stopping");
        }
        stats
    }
}

/// Fails with EBUSY while something claims the device: a mount, swap, or another exclusive open.
fn open_exclusive(dev: &str) -> io::Result<fs::File> {
    fs::OpenOptions::new().read(true).custom_flags(O_EXCL).open(dev)
}

/// Has the file system mounted at `at` write what it holds.
fn sync_file_system(at: &str, wait: Duration) -> Result<(), String> {
    extern "C" {
        fn syncfs(fd: i32) -> i32;
    }
    let dir = fs::File::open(at).map_err(|e| format!("cannot open {at} to sync it: {e}"))?;
    let (tx, rx) = std::sync::mpsc::channel();
    let sync = move || {
        // SAFETY: a descriptor that is open during the call.
        let r = unsafe { syncfs(dir.as_raw_fd()) };
        let _ = tx.send(if r == 0 { Ok(()) } else { Err(io::Error::last_os_error()) });
    };
    let thread = std::thread::Builder::new().name("syncfs".into()).spawn(sync);
    thread.map_err(|e| format!("cannot sync {at}: {e}"))?;
    rx.recv_timeout(wait)
        .map_err(|_| format!("{at} did not finish syncing within {} s", wait.as_secs()))?
        .map_err(|e| format!("syncing {at} failed: {e}"))
}

/// Whether the other end of a stream socket was closed.
fn peer_closed(sock: &UnixStream) -> bool {
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    extern "C" {
        fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
    }
    const POLLHUP: i16 = 0x10;
    const POLLRDHUP: i16 = 0x2000;
    let mut p = PollFd { fd: sock.as_raw_fd(), events: POLLRDHUP, revents: 0 };
    // SAFETY: one valid pollfd, and no waiting.
    unsafe { poll(&mut p, 1, 0) == 1 && p.revents & (POLLHUP | POLLRDHUP) != 0 }
}

/// The device or one of its partitions.
struct Part {
    /// Its name in /dev.
    name: String,
    /// Its directory in sysfs.
    dir: PathBuf,
    /// `major:minor`.
    number: String,
}

/// The device, then its partitions.
fn parts(index: u32) -> Vec<Part> {
    let (disk, dir) = (format!("nbd{index}"), sys(index));
    let inside = fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| (file_name(&e), e.path()));
    let partitions: Vec<_> = inside.filter(|(name, _)| name.starts_with(&disk)).collect();
    std::iter::once((disk, dir))
        .chain(partitions)
        .filter_map(|(name, dir)| {
            let number = fs::read_to_string(dir.join("dev")).ok()?.trim().to_string();
            Some(Part { name, dir, number })
        })
        .collect()
}

/// Where the device or its partitions are mounted, in this mount namespace.
fn mount_points(index: u32) -> Vec<String> {
    let parts = parts(index);
    let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let at = |line: &str| {
        let mut fields = line.split(' ').skip(2);
        let (number, at) = (fields.next()?, fields.nth(1)?);
        parts.iter().any(|p| p.number == number).then(|| unescape(at))
    };
    mounts.lines().filter_map(at).collect()
}

/// Why the device cannot be detached now, if it cannot.
fn in_use(index: u32) -> Option<String> {
    const EBUSY: i32 = 16;
    let dev = format!("/dev/nbd{index}");
    let mounts = mount_points(index);
    if !mounts.is_empty() {
        return Some(format!("{dev} is mounted at {}; unmount it first", mounts.join(", ")));
    }
    let parts = parts(index);
    let holders = parts.iter().filter_map(|p| fs::read_dir(p.dir.join("holders")).ok()).flatten().flatten();
    let holders: Vec<String> = holders.map(|e| file_name(&e)).collect();
    if !holders.is_empty() {
        return Some(format!("{dev} is held by {} (device mapper, LVM or RAID)", holders.join(", ")));
    }
    if open_exclusive(&dev).is_err_and(|e| e.raw_os_error() == Some(EBUSY)) {
        return Some(format!(
            "{dev} is in use (mounted in another mount namespace, used as swap, or opened exclusively)"
        ));
    }
    let (pid, comm) = opened_by(&parts)?;
    Some(format!("{dev} is open in process {pid} ({comm})"))
}

/// Another process that has one of `parts` open.
fn opened_by(parts: &[Part]) -> Option<(u32, String)> {
    let paths: Vec<PathBuf> = parts.iter().map(|p| Path::new("/dev").join(&p.name)).collect();
    fs::read_dir("/proc").ok()?.flatten().find_map(|e| {
        let pid = file_name(&e).parse().ok().filter(|&pid| pid != std::process::id())?;
        let mut open = fs::read_dir(e.path().join("fd")).ok()?.flatten();
        open.find(|fd| fs::read_link(fd.path()).is_ok_and(|to| paths.contains(&to)))?;
        let comm = fs::read_to_string(e.path().join("comm")).unwrap_or_default();
        Some((pid, comm.trim().into()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_points_are_unescaped() {
        assert_eq!(unescape(r"/mnt/my\040games"), "/mnt/my games");
        assert_eq!(unescape(r"/a\134b"), r"/a\b");
        assert_eq!(unescape("/plain"), "/plain");
        assert_eq!(unescape(r"/odd\04"), r"/odd\04");
    }

    #[test]
    fn backend_names_name_disk_and_volume() {
        let u = cachedisk_engine::Uuid::from_random([3; 16]);
        let b = backend_id(Names::Nasdisk, "games", &u);
        assert!(b.starts_with("nasdisk:games:") && b.ends_with(&u.to_string()), "{b}");
        let b = backend_id(Names::Cachedisk, "games", &u);
        assert!(b.starts_with("cachedisk:games:") && b.ends_with(&u.to_string()), "{b}");
    }

    #[test]
    fn a_closed_peer_is_seen_at_once() {
        let (a, b) = UnixStream::pair().unwrap();
        let c = b.try_clone().unwrap();
        assert!(!peer_closed(&a));
        drop(b);
        assert!(!peer_closed(&a), "a duplicate still holds the socket");
        drop(c);
        assert!(peer_closed(&a));
    }

    #[test]
    fn a_device_that_does_not_exist_is_not_in_use() {
        assert_eq!(in_use(999_999), None);
        assert!(mount_points(999_999).is_empty());
        assert_eq!(find_backend("nasdisk:no-such-disk:0"), None);
    }
}
