//! `cachedisk serve`: attaches the volume and the cache, and serves the virtual disk to this computer until
//! stopped. The services run the same code with a [`Host`] of their own.

use crate::admin::{fmt_size, noun_line, open_cache, parse_args};
use crate::config::{read_chap_secret, Config, Frontend};
use crate::control::Control;
use crate::device::EngineDevice;
use crate::lock;
use crate::shutdown::{self, Reason};
use crate::status::{self, mib, unix_ms, State, StatusFile};
use cachedisk_engine::{Engine, LinkState, LinkStatus, Names, NasDevice, Options, Stats};
use iscsi_target::chap::ChapCredentials;
use iscsi_target::{error, info, logging, warn, Target, TargetConfig, TargetStats};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

/// The system's own block device: /dev/nbdN, or /dev/diskN from a disk image on serve's NFS export.
#[cfg(target_os = "linux")]
use crate::nbd::Nbd as Device;
#[cfg(target_os = "macos")]
use crate::nfs::Nfs as Device;

/// What runs around the served disk: a console or a service. The defaults are a console `serve` without
/// `--login`.
pub(crate) trait Host {
    /// Whether to wait for a volume that cannot be opened yet, rather than fail.
    fn waits_for_nas(&self) -> bool {
        false
    }
    /// About every second of that wait. `why` says what fails; `normal` ends with [`NAS_WAIT_NORMAL`]. Returns
    /// what stands in the way of the host's own login to the NAS, if anything.
    fn waiting_for_nas(&mut self, _cfg: &Config, _why: &str, _normal: bool) -> Option<String> {
        None
    }
    fn state(&mut self, _state: State) {}
    /// The disk is there: a host that logs the drive in does so now.
    fn serving(&mut self, _cx: &Cx) {}
    /// About every 250 ms while serving.
    fn tick(&mut self, _cx: &Cx) {}
    /// For the status file; "-" for nothing.
    fn drive(&self) -> String {
        "-".into()
    }
    /// Logs the drive out for a stop or detach, without force. An error says what holds the drive.
    fn release_drive(&mut self, _cx: &Cx) -> Result<(), String> {
        Ok(())
    }
    /// The system goes down: flushes, dismounts and logs out, with force.
    fn shutdown_drive(&mut self, _cx: &Cx) {}
    /// `why` names what holds the drive.
    fn refused(&mut self, reason: Reason, why: &str) {
        warn!("{} refused: {why}", if reason == Reason::Detach { "detach" } else { "stop" });
    }
    /// A detach has released the volume.
    fn detached(&mut self) {}
}

/// The served disk, for a [`Host`].
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct Cx<'a> {
    pub cfg: &'a Config,
    pub engine: &'a Arc<Engine>,
    /// Of the SCSI disk.
    pub serial: &'a str,
}

struct Console {
    /// With `--login`.
    #[cfg(windows)]
    drive: Option<crate::drive::Drive>,
}

impl Host for Console {
    #[cfg(windows)]
    fn serving(&mut self, cx: &Cx) {
        if let Some(d) = &mut self.drive {
            d.log_in(cx);
        }
    }
    #[cfg(windows)]
    fn tick(&mut self, cx: &Cx) {
        if let Some(d) = &mut self.drive {
            d.tick(cx);
        }
    }
    #[cfg(windows)]
    fn drive(&self) -> String {
        self.drive.as_ref().map_or_else(|| "-".into(), |d| d.describe())
    }
    #[cfg(windows)]
    fn release_drive(&mut self, cx: &Cx) -> Result<(), String> {
        self.drive.as_mut().map_or(Ok(()), |d| d.log_out(cx))
    }
}

pub fn serve(args: &[String]) -> Result<(), String> {
    let mut level = logging::INFO;
    let mut login = false;
    let cfg = parse_args(args, |a, _| {
        match a {
            "-v" | "--verbose" => level = (level + 1).min(logging::TRACE),
            "-vv" => level = logging::TRACE,
            "-q" | "--quiet" => level = logging::WARN,
            "--login" => login = true,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    if login && !cfg!(windows) {
        return Err("--login works on Windows only".into());
    }
    logging::set_level(level);
    logging::set_sink(Box::new(|level, line| {
        eprintln!("{line}");
        if level <= logging::WARN {
            status::note_problem(line);
        }
    }));
    cachedisk_engine::set_warning_sink(|m| warn!("{m}"));
    // Before any thread starts: a thread inherits what this sets, but does not share it.
    #[cfg(target_os = "linux")]
    if cfg.frontend == Frontend::Nbd {
        crate::nbd::harden();
    }
    shutdown::install(shutdown::Mode::Console);
    #[cfg(windows)]
    shutdown::listen_for_stop(&cfg.name)?;
    let mut host = Console {
        #[cfg(windows)]
        drive: login.then(|| crate::drive::Drive::new(&cfg)).transpose()?,
    };
    run(&cfg, &mut host)
}

/// Serves until a stop, with `host` around it, and keeps the status file up to date.
pub(crate) fn run(cfg: &Config, host: &mut dyn Host) -> Result<(), String> {
    let mut status = StatusFile::new(cfg);
    host.state(State::Starting);
    info!("cachedisk {} starting with {}", env!("CARGO_PKG_VERSION"), cfg.file.display());
    let result = attach_and_serve(cfg, host, &mut status);
    // It failed before it had the locks.
    if status.state() != State::Stopped {
        finish(&mut status, &result);
    }
    host.state(State::Stopped);
    shutdown::finished();
    result
}

fn finish(status: &mut StatusFile, result: &Result<(), String>) {
    if let Err(e) = result {
        status.set_error(e);
    }
    status.set_state(State::Stopped, None);
}

/// Tells the status file and the host.
fn enter(state: State, host: &mut dyn Host, status: &mut StatusFile, engine: Option<&Engine>) {
    let stats = engine.map(|e| (e.stats(), e.link_status()));
    status.set_state(state, stats.as_ref().map(|(stats, link)| (stats, link)));
    host.state(state);
}

/// At boot the network may still be coming up while a service logs in to the NAS: a wait this long is logged as
/// information, a longer one as a warning.
const NAS_WAIT_NORMAL: Duration = Duration::from_secs(60);

/// What to log about the wait for the volume.
#[derive(Debug, PartialEq, Eq)]
enum WaitNote {
    Nothing,
    Info,
    Warn,
    /// Once, when the wait stops being normal.
    StillWaiting,
}

fn wait_note(waited: Duration, reason_changed: bool, warned: bool) -> WaitNote {
    match (warned, reason_changed) {
        (false, _) if waited >= NAS_WAIT_NORMAL => WaitNote::StillWaiting,
        (_, false) => WaitNote::Nothing,
        (true, true) => WaitNote::Warn,
        (false, true) => WaitNote::Info,
    }
}

type Volume = (Arc<dyn NasDevice>, String);

/// Opens the volume, and waits for it if the host does. `None` if a stop came first.
fn open_volume(
    cfg: &Config,
    cache_id: Option<&[u8]>,
    host: &mut dyn Host,
    status: &mut StatusFile,
) -> Result<Option<Volume>, String> {
    let noun = cfg.backend.noun();
    let mut last = String::new();
    let mut since: Option<Instant> = None;
    let mut warned = false;
    loop {
        let e = match cfg.backend.device(cache_id) {
            Ok(volume) => {
                if let Some(t) = since {
                    info!("the {noun} is there, after waiting {} s", t.elapsed().as_secs());
                }
                return Ok(Some(volume));
            }
            Err(e) if !host.waits_for_nas() => return Err(e),
            Err(e) => e,
        };
        let waited = since.get_or_insert_with(Instant::now).elapsed();
        let note = wait_note(waited, e != last, warned);
        match note {
            WaitNote::Info => info!("waiting for the {noun}: {e}"),
            WaitNote::Warn => warn!("waiting for the {noun}: {e}"),
            WaitNote::Nothing | WaitNote::StillWaiting => {}
        }
        if status.state() != State::WaitingForNas {
            enter(State::WaitingForNas, host, status, None);
        }
        let login = host.waiting_for_nas(cfg, &e, waited < NAS_WAIT_NORMAL);
        if note == WaitNote::StillWaiting {
            warned = true;
            let login = login.map(|l| format!("; {l}")).unwrap_or_default();
            warn!("still waiting for the {noun} after {} s: {e}{login}", waited.as_secs());
        }
        shutdown::sleep(Duration::from_secs(1));
        match shutdown::reason() {
            Some(Reason::Detach) => {
                let why = format!("the {noun} is not there yet, and the log can only be written back to it ({e})");
                status.stop_refused(&why);
                status.set_state(State::WaitingForNas, None);
                host.refused(Reason::Detach, &why);
                shutdown::clear(Reason::Detach);
            }
            Some(_) => {
                info!("stopped while waiting for the {noun}");
                return Ok(None);
            }
            None => {}
        }
        last = e;
    }
}

fn attach_and_serve(cfg: &Config, host: &mut dyn Host, status: &mut StatusFile) -> Result<(), String> {
    let chap = match &cfg.chap_secret_file {
        _ if cfg.frontend != Frontend::Iscsi => None,
        Some(p) => Some(ChapCredentials { user: cfg.chap_user.clone(), secret: read_chap_secret(p)? }),
        None => {
            warn!("no chap_secret_file is set: logins to the disk need no password");
            None
        }
    };
    let _locks = (lock::lock_volume(cfg)?, lock::lock_cache(cfg)?);
    let result = attach_locked(cfg, chap, host, status);
    // Before the locks go: a stop or detach command that finds the cache free reads how this ended.
    finish(status, &result);
    result
}

fn attach_locked(
    cfg: &Config,
    chap: Option<ChapCredentials>,
    host: &mut dyn Host,
    status: &mut StatusFile,
) -> Result<(), String> {
    let (noun, place) = (cfg.backend.noun(), cfg.backend.place());
    let ssd = open_cache(cfg)?;
    // It goes into the ISID of cachedisk's own logins to the NAS.
    let cache_id = cachedisk_engine::format::read_superblock(&*ssd).ok().map(|sb| sb.cache_uuid.0);
    let Some((nas, desc)) = open_volume(cfg, cache_id.as_ref().map(|c| &c[..]), host, status)? else {
        return Ok(());
    };
    info!("{}: {desc}", noun_line(cfg));
    cfg.backend.note_connection(nas.connection());
    info!("cache: {} ({})", cfg.cache_path.display(), fmt_size(ssd.size()));
    #[cfg(windows)]
    info!("I/O to the {noun} and the cache file: {}", cfg.io);
    // Only now: they can depend on what the volume turned out to be.
    let defaults = cfg.backend.defaults();
    let mut opts = Options {
        fetch_unit: cfg.fetch_unit.unwrap_or(defaults.fetch_unit),
        warm_start: cfg.warm_start,
        cache_writes: cfg.cache_writes,
        nas_wait: Duration::from_secs(cfg.nas_wait),
        nas_fail_fast: Duration::from_secs(cfg.nas_fail_fast),
        names: Names { place, noun },
        ..Options::default()
    };
    opts.writeback_parallel = defaults.writeback_parallel.unwrap_or(opts.writeback_parallel);
    let (engine, report) = Engine::open_device(nas, ssd, opts).map_err(|e| format!("cannot attach the volume: {e}"))?;
    let engine = Arc::new(engine);
    let img = engine.image();
    let size = fmt_size(img.virtual_size);
    info!("volume {} {:?}: {size} virtual disk, generation {}", img.image_uuid, img.label, img.generation);
    if let Some(cache) = report.previous_cache {
        info!("the volume was last attached with another cache ({cache})");
    }
    if report.warm {
        info!("warm start: {} cached lines ({}) loaded", report.lines, fmt_size(report.lines * Engine::LINE_SIZE));
    } else {
        info!("cold start: {}", report.cold_reason);
    }
    if report.write_back {
        info!(
            "write-back: {} write log; {} records ({}) from earlier runs still to be written back",
            fmt_size(report.log_size),
            report.log_records,
            fmt_size(report.log_dirty_bytes)
        );
    } else {
        info!("write-through: writes go straight to the {place}");
    }
    engine.start().map_err(|e| format!("cannot start the background threads: {e}"))?;

    let started = Instant::now();
    let result = serve_disk(cfg, &engine, chap, host, status);
    let closed = engine.close();
    let total = engine.stats();
    let link = engine.link_status();
    let target = result.as_ref().map(|r| r.0).unwrap_or_default();
    info!(
        "totals: {}{}; NAS login checks {} (avg {})",
        activity(&total, total.index.evictions, &target, started.elapsed().as_secs_f64()),
        link_note(&link, 0),
        link.connection_checks,
        ms_each(link.connection_check_time.as_nanos() as u64, link.connection_checks)
    );
    let (_, detached) = result?;
    closed.map_err(|e| format!("cannot close the cache cleanly (the next start will be cold): {e}"))?;
    info!("closed: the cache map was saved");
    if total.log.used > 0 {
        info!(
            "{} of the write log is not yet on the {place}; writeback continues at the next start, and the volume \
             stays tied to this cache until then",
            fmt_size(total.log.used)
        );
    } else if detached {
        info!("detached: everything is on the {place}, and the volume is released");
        status.set_detached();
        host.detached();
    }
    Ok(())
}

/// What brings the disk to this computer's programs.
enum Served {
    /// An iSCSI target on the loopback address. `stop` ends the thread that accepts connections.
    Iscsi { target: Arc<Target>, server: JoinHandle<std::io::Result<()>>, stop: Arc<AtomicBool> },
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Device(Device),
}

/// `limit`: of the direct reads per connection, 0 for none; `None` when they are off.
fn direct_note(limit: Option<String>) -> String {
    match limit.as_deref() {
        None => String::new(),
        Some("0") => ", cache hits read directly".into(),
        Some(n) => format!(", cache hits read directly ({n} at most per connection)"),
    }
}

impl Served {
    fn start(
        cfg: &Config,
        engine: &Arc<Engine>,
        chap: Option<ChapCredentials>,
        serial: &str,
    ) -> Result<Served, String> {
        match cfg.frontend {
            Frontend::Iscsi => Served::start_iscsi(cfg, engine, chap, serial),
            #[cfg(target_os = "linux")]
            Frontend::Nbd => {
                let nbd = Device::attach(engine.clone(), cfg)?;
                let direct = direct_note(nbd.direct_reads().map(|n| n.to_string()));
                info!("serving the disk as {} (backend {}){direct}", nbd.device(), nbd.backend());
                Ok(Served::Device(nbd))
            }
            #[cfg(not(target_os = "linux"))]
            Frontend::Nbd => Err("frontend nbd works on Linux only".into()),
            #[cfg(target_os = "macos")]
            Frontend::Nfs => {
                let nfs = Device::attach(engine.clone(), cfg)?;
                info!("serving the disk as {}", nfs.device());
                Ok(Served::Device(nfs))
            }
            #[cfg(not(target_os = "macos"))]
            Frontend::Nfs => Err("frontend nfs works on macOS only".into()),
        }
    }

    fn start_iscsi(
        cfg: &Config,
        engine: &Arc<Engine>,
        chap: Option<ChapCredentials>,
        serial: &str,
    ) -> Result<Served, String> {
        let micros = |us: u32| (us > 0).then(|| Duration::from_micros(us.into()));
        let with_chap = if chap.is_some() { " with CHAP" } else { "" };
        let mut tc = TargetConfig {
            alias: Some(format!("{} {}", cfg.names, cfg.name)),
            vendor: cfg.names.vendor().into(),
            product: cfg.names.product().into(),
            workers: cfg.workers,
            chap,
            allowed_peer_pids: cfg.allowed_pids.clone(),
            allowed_peer_services: cfg.allowed_services.clone(),
            send_buffer: cfg.tcp_send_buffer,
            coalesce: micros(cfg.tcp_coalesce_us),
            send_chunk: cfg.tcp_send_chunk,
            send_gap: micros(cfg.tcp_send_gap_us),
            direct_reads: cfg.direct_reads,
            direct_max: cfg.direct_reads_max,
            ..TargetConfig::new(cfg.iqn.clone(), serial)
        };
        tc.prefs.max_connections = cfg.iscsi_connections;
        let device = EngineDevice(engine.clone(), cfg.backend.defaults().trim_granule);
        let target = Target::new(tc, Arc::new(device));
        let listener = bind(cfg.listen)?;
        let direct = direct_note(cfg.direct_reads.then(|| cfg.direct_reads_max.to_string()));
        let gap = match cfg.tcp_send_gap_us {
            0 => String::new(),
            us => format!(", {us} us between sends"),
        };
        info!("serving {} (serial {serial}) on {}{with_chap}{direct}{gap}", cfg.iqn, cfg.listen);
        let stop = Arc::new(AtomicBool::new(false));
        let accept = {
            let (target, stop) = (target.clone(), stop.clone());
            move || iscsi_target::serve_until(listener, target, stop)
        };
        let server = thread::Builder::new().name("iscsi-accept".into()).spawn(accept).map_err(|e| e.to_string())?;
        Ok(Served::Iscsi { target, server, stop })
    }

    fn iscsi(&self) -> Option<&Target> {
        match self {
            Served::Iscsi { target, .. } => Some(target),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Served::Device(_) => None,
        }
    }

    fn stats(&self) -> TargetStats {
        match self {
            Served::Iscsi { target, .. } => target.stats(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Served::Device(d) => d.stats(),
        }
    }

    /// Why serving ended by itself, if it did.
    fn ended(&self) -> Option<String> {
        match self {
            Served::Iscsi { server, .. } => server.is_finished().then(|| "the listener stopped".into()),
            #[cfg(target_os = "linux")]
            Served::Device(d) => d.lost().map(|why| format!("{} went away: {why}", d.device())),
            #[cfg(target_os = "macos")]
            Served::Device(d) => d.lost(),
        }
    }

    /// Takes the disk away from this computer's programs, or says which of them use it. With iSCSI that is the
    /// host's to do, as is [`Served::shutdown`].
    fn release(&mut self) -> Result<(), String> {
        match self {
            Served::Iscsi { .. } => Ok(()),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Served::Device(d) => d.release(),
        }
    }

    /// The system is shutting down: whatever still uses the disk, push what it has written to the cache, then
    /// take the disk away. (On Windows the host dismounts the drive and logs it out.)
    fn shutdown(&mut self) {
        match self {
            Served::Iscsi { .. } => {}
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Served::Device(d) => d.shutdown(),
        }
    }

    /// For the status file, if the host says nothing.
    fn drive(&self) -> Option<String> {
        match self {
            Served::Iscsi { .. } => None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Served::Device(d) => Some(d.describe()),
        }
    }

    /// Returns the final counters, or why the listener failed.
    fn close(self, cfg: &Config) -> Result<TargetStats, String> {
        let (target, server, stop) = match self {
            Served::Iscsi { target, server, stop } => (target, server, stop),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Served::Device(d) => {
                info!("stopping");
                return Ok(d.stop());
            }
        };
        stop.store(true, Ordering::SeqCst);
        let failed = if server.is_finished() {
            match server.join() {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(format!("the listener failed: {e}")),
                Err(_) => Some("the listener thread panicked".into()),
            }
        } else {
            info!("stopping");
            // It looks at the flag after each connection.
            let _ = TcpStream::connect_timeout(&wake_address(cfg.listen), Duration::from_secs(2));
            let _ = server.join();
            None
        };
        let open = target.connections();
        if open > 0 {
            warn!(
                "closing {open} open connection(s); log the initiator out before stopping (Disconnect-IscsiTarget), \
                 or Windows may report failed writes"
            );
            target.disconnect_all();
            let t = Instant::now();
            while target.connections() > 0 && t.elapsed() < Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(20));
            }
            if target.connections() > 0 {
                error!("{} connection(s) did not end; closing the cache anyway", target.connections());
            }
        }
        failed.map_or_else(|| Ok(target.stats()), Err)
    }
}

/// Serves until a stop, or until serving ends by itself. Returns the final counters, and whether a detach has
/// written everything back.
fn serve_disk(
    cfg: &Config,
    engine: &Arc<Engine>,
    chap: Option<ChapCredentials>,
    host: &mut dyn Host,
    status: &mut StatusFile,
) -> Result<(TargetStats, bool), String> {
    let serial = cfg.names.serial(&engine.image().image_uuid.to_string()).expect("a UUID has 32 hex digits");
    let mut served = Served::start(cfg, engine, chap, &serial)?;
    // The disk is served without prefetch if that cannot start.
    let control = Control::start(cfg, engine, &serial);
    match &control {
        Ok(c) => info!("control channel: {}", c.describe()),
        Err(e) => warn!("prefetch is not available: {e}"),
    }

    let cx = Cx { cfg, engine, serial: &serial };
    enter(State::Serving, host, status, Some(engine));
    host.serving(&cx);
    let show_drive = |status: &mut StatusFile, host: &dyn Host, served: &Served| {
        let host = host.drive();
        status.set_drive(&served.drive().filter(|_| host == "-").unwrap_or(host));
    };

    let mut log = StatsLog::start(cfg, engine, &served);
    let mut detaching = false;
    let detached = loop {
        if let Some(why) = served.ended() {
            warn!("{why}; stopping");
            break false;
        }
        match shutdown::reason() {
            None => {}
            Some(Reason::Shutdown) => {
                info!("the system is shutting down: releasing the drive, whatever holds it");
                enter(State::Stopping, host, status, None);
                host.shutdown_drive(&cx);
                served.shutdown();
                show_drive(status, host, &served);
                break false;
            }
            Some(Reason::Restart) => {
                info!("restarting in place: the drive stays attached for the next serve to take back");
                enter(State::Stopping, host, status, None);
                break false;
            }
            Some(reason) => {
                let released = if detaching { Ok(()) } else { served.release().and_then(|()| host.release_drive(&cx)) };
                show_drive(status, host, &served);
                if let Err(why) = released {
                    status.stop_refused(&why);
                    host.refused(reason, &why);
                    shutdown::clear(reason);
                } else if reason == Reason::Stop {
                    enter(State::Stopping, host, status, None);
                    break false;
                } else {
                    shutdown::clear(Reason::Detach);
                    if !detaching {
                        detaching = true;
                        if let Ok(c) = &control {
                            c.stop_jobs();
                        }
                        info!(
                            "detaching: the drive is logged out; writing back the {} left in the log, then releasing \
                             the volume",
                            fmt_size(engine.stats().log.used)
                        );
                        enter(State::Detaching, host, status, Some(engine));
                    }
                }
            }
        }
        if detaching && engine.stats().log.used == 0 {
            break true;
        }
        shutdown::sleep(Duration::from_millis(250));
        host.tick(&cx);
        show_drive(status, host, &served);
        let (now, link) = (engine.stats(), engine.link_status());
        if let Ok(c) = &control {
            status.set_extra(c.tick());
        }
        status.tick(&now, &link);
        log.tick(now, &link, &served);
    };
    if control.is_ok() {
        status.set_extra(Vec::new());
    }
    drop(control);
    Ok((served.close(cfg)?, detached))
}

/// Logs the statistics of each `stats_interval`.
struct StatsLog {
    interval: Duration,
    next: Instant,
    /// The counters at the last interval's end.
    at: Instant,
    stats: Stats,
    target: TargetStats,
    wire: Option<iscsi_target::wire::WireStats>,
    outages: u64,
}

impl StatsLog {
    fn start(cfg: &Config, engine: &Engine, served: &Served) -> StatsLog {
        let interval = Duration::from_secs(cfg.stats_interval);
        let at = Instant::now();
        StatsLog {
            interval,
            next: at + interval,
            at,
            stats: engine.stats(),
            target: served.stats(),
            wire: served.iscsi().map(|t| t.wire_stats()),
            outages: 0,
        }
    }

    fn tick(&mut self, stats: Stats, link: &LinkStatus, served: &Served) {
        let at = Instant::now();
        if self.interval.is_zero() || at < self.next {
            return;
        }
        let secs = self.interval.as_secs();
        let target = served.stats();
        let d = stats.since(&self.stats);
        let note = link_note(link, self.outages);
        let ops = [d.read_ops, d.write_ops, d.flush_ops, d.unmap_ops, d.wb_writes, d.wb_batches, d.wb_verifies];
        if ops.iter().any(|&n| n > 0) || !note.is_empty() {
            let evictions = stats.index.evictions.saturating_sub(self.stats.index.evictions);
            let elapsed = (at - self.at).as_secs_f64();
            info!("last {secs} s: {}{note}", activity(&d, evictions, &target.since(&self.target), elapsed));
        }
        // Where the time of the loopback connections went.
        if let Some(t) = served.iscsi() {
            let (wire, tcp) = (t.wire_stats(), t.tcp_report());
            let d = self.wire.as_ref().map(|last| wire.since(last)).filter(|d| d.scsi_pdus > 0);
            if let Some(d) = d {
                let parts: Vec<String> = [d.describe()].into_iter().chain(tcp).collect();
                info!("last {secs} s connection: {}", parts.join("; "));
            }
            self.wire = Some(wire);
        }
        (self.at, self.stats, self.target, self.outages) = (at, stats, target, link.outages);
        // Without the intervals that the machine slept through.
        while self.next <= at {
            self.next += self.interval;
        }
    }
}

/// Where a listener on `listen` can be reached.
fn wake_address(mut listen: SocketAddr) -> SocketAddr {
    if listen.ip().is_unspecified() {
        listen.set_ip(match listen {
            SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
    }
    listen
}

/// Tries again for a while when the port is busy: a serve that was just killed holds it until its process has
/// ended. The initiator holds its requests meanwhile.
fn bind(addr: SocketAddr) -> Result<TcpListener, String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut warned = false;
    loop {
        match TcpListener::bind(addr) {
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && Instant::now() < deadline => {
                if !std::mem::replace(&mut warned, true) {
                    warn!("{addr} is in use; trying again for up to 5 s");
                }
                thread::sleep(Duration::from_millis(100));
            }
            done => return done.map_err(|e| format!("cannot listen on {addr}: {e}")),
        }
    }
}

/// The average of `count` requests that took `ns` together.
fn ms_each(ns: u64, count: u64) -> String {
    if count == 0 {
        return "-".into();
    }
    format!("{:.3} ms", ns as f64 / count as f64 / 1e6)
}

/// Average latencies, and how many requests were in flight on average: their time together over `secs`.
fn timing(d: &Stats, t: &TargetStats, secs: f64) -> String {
    let flight = |ns: u64| format!("{:.1} in flight", ns as f64 / 1e9 / secs.max(1e-3));
    let mut disk = Vec::new();
    if d.read_ops > 0 {
        disk.push(format!(
            "reads avg {} ({}; SSD {} per request x{}, NAS {} per request x{})",
            ms_each(d.read_ns, d.read_ops),
            flight(d.read_ns),
            ms_each(d.ssd_read_ns, d.ssd_reads),
            d.ssd_reads,
            ms_each(d.nas_read_ns, d.nas_reads),
            d.nas_reads
        ));
    }
    if d.write_ops > 0 {
        disk.push(format!("writes avg {} ({})", ms_each(d.write_ns, d.write_ops), flight(d.write_ns)));
    }
    let mut parts = vec![disk.join(", ")];
    if t.commands > 0 {
        let mut s = format!(
            "target: {} commands, avg {} ({} waiting for a worker), {}",
            t.commands,
            ms_each(t.command_ns, t.commands),
            ms_each(t.queued_ns, t.commands),
            flight(t.command_ns)
        );
        // Reads have workers of their own, so that only other reads can make them wait.
        if t.reads > 0 {
            s += &format!(", reads {} waiting for a worker", ms_each(t.read_queued_ns, t.reads));
        }
        parts.push(s);
    }
    if t.direct_reads > 0 {
        let avg = ms_each(t.direct_ns, t.direct_reads);
        let mut s = format!("direct reads: {}, avg {avg}, {}", t.direct_reads, flight(t.direct_ns));
        if t.direct_full > 0 {
            s += &format!(", {} more to the workers past the limit", t.direct_full);
        }
        if t.direct_large > 0 {
            s += &format!(", {} large ones to the workers with others in flight", t.direct_large);
        }
        parts.push(s);
    }
    parts.retain(|p| !p.is_empty());
    parts.join("; ")
}

/// Empty while the link is up and has not gone down since `outages_before` outages.
fn link_note(l: &LinkStatus, outages_before: u64) -> String {
    let secs = l.duration.as_secs_f64();
    let state = match l.state {
        LinkState::Up if l.outages == outages_before => return String::new(),
        LinkState::Up => format!("up for {secs:.0} s"),
        LinkState::Down => format!("DOWN for {secs:.0} s ({})", l.reason),
        LinkState::Fenced => format!("FENCED ({})", l.reason),
    };
    format!(
        "; NAS link {state}, {} outage(s) in all, {} request(s) past their deadline ({} still running)",
        l.outages, l.timeouts, l.abandoned
    )
}

/// One line on the counters in `d`, which `secs` seconds brought.
fn activity(d: &Stats, evictions: u64, t: &TargetStats, secs: f64) -> String {
    let mut s = format!("reads {} ({}", d.read_ops, mib(d.read_bytes));
    if d.read_bytes > 0 {
        s += &format!(", {:.1}% from the SSD", d.hit_bytes as f64 * 100.0 / d.read_bytes as f64);
    }
    s += &format!(
        "), NAS reads {}, SSD reads {}, SSD fills {}; writes {} ({}), flushes {}, trims {}; cache {}/{} lines \
         (small {}, main {}), evictions {evictions}",
        mib(d.nas_read_bytes),
        mib(d.ssd_read_bytes),
        mib(d.fill_bytes),
        d.write_ops,
        mib(d.write_bytes),
        d.flush_ops,
        d.unmap_ops,
        d.index.used,
        d.index.slots,
        d.index.small,
        d.index.main
    );
    for (what, n) in [
        ("partial-sector writes", d.rmw_ops),
        ("fills dropped", d.fills_dropped),
        ("NAS reconnects noticed by writeback", d.wb_reconnects),
    ] {
        if n > 0 {
            s += &format!(", {what} {n}");
        }
    }
    if d.log.size > 0 {
        s += &format!(
            "; log {} of {} used ({} unsent, {} unverified, {} dirty), {} records, cache flushes {} (avg {}), waits \
             for space {}, for order {}; written back {} in {} writes ({} batches, {} trims, {} partial-sector reads), \
             NAS flushes {} ({} for overlaps), NAS flush avg {} (verify avg {}), {:.1} writes in flight, waits at \
             epoch ends {} and for verifies {}, copied to the read cache {} ({} dropped), {} of the log in flight",
            mib(d.log.used),
            mib(d.log.size),
            mib(d.log.unsent),
            mib(d.log.unverified),
            mib(d.log.dirty_bytes),
            d.log_records,
            d.log_flushes,
            ms_each(d.log_flush_ns, d.log_flushes),
            d.log_waits,
            d.log_order_waits,
            mib(d.wb_bytes),
            d.wb_writes,
            d.wb_batches,
            d.wb_trims,
            d.wb_rmw_reads,
            d.wb_verifies,
            d.wb_overlap_verifies,
            ms_each(d.wb_flush_ns, d.wb_verifies),
            ms_each(d.wb_verify_ns, d.wb_verifies),
            d.wb_send_ns as f64 / 1e9 / secs.max(1e-3),
            d.wb_epoch_waits,
            d.wb_verify_waits,
            mib(d.wb_cache_bytes),
            mib(d.wb_cache_dropped),
            mib(d.log.in_flight)
        );
    }
    if d.ssd_read_errors + d.ssd_write_errors + d.trim_errors + d.wb_errors > 0 {
        s += &format!(
            "; ERRORS: SSD reads {}, SSD writes {}, NAS trims {}, writeback {}",
            d.ssd_read_errors, d.ssd_write_errors, d.trim_errors, d.wb_errors
        );
    }
    let timing = timing(d, t, secs);
    if !timing.is_empty() {
        s += &format!("; timing: {timing}");
    }
    s
}

/// `cachedisk stop`: of the service if it runs, else of a console serve.
pub fn stop(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    #[cfg(windows)]
    if let Some(r) = crate::service::stop_service(&cfg)? {
        return r;
    }
    if stop_and_wait(&cfg)? {
        println!("Stopped.");
    } else {
        println!("cachedisk serve for {:?} is not running.", cfg.name);
    }
    Ok(())
}

/// Has the serve of this configuration stop, console or service, and waits until it has saved the cache map and
/// ended; false if none runs.
#[cfg(unix)]
pub(crate) fn stop_and_wait(cfg: &Config) -> Result<bool, String> {
    let asked = unix_ms(SystemTime::now());
    if !shutdown::signal_serve(cfg, Reason::Stop)? {
        return Ok(false);
    }
    let t = Instant::now();
    // It holds the lock until it ends.
    while lock::lock_cache(cfg).is_err() {
        if let Some(why) = refusal(cfg, asked) {
            return Err(format!("serve refused to stop: {why}"));
        }
        if t.elapsed() > Duration::from_secs(120) {
            return Err("serve was asked to stop two minutes ago and is still running; see cachedisk status".into());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(true)
}

/// Has the console serve of this configuration stop, and waits until it has saved the cache map and ended;
/// false if none runs.
#[cfg(windows)]
fn stop_and_wait(cfg: &Config) -> Result<bool, String> {
    let asked = unix_ms(SystemTime::now());
    if !shutdown::request_stop(&cfg.name)? {
        return Ok(false);
    }
    let t = Instant::now();
    // It holds the lock until it ends.
    while let Err(e) = lock::lock_cache(cfg) {
        if !e.contains("in use") || t.elapsed() >= Duration::from_secs(120) {
            return Err(format!("serve was asked to stop, but: {e}"));
        }
        if let Some(why) = refusal(cfg, asked) {
            return Err(format!("serve refused to stop: {why}. Close it and stop again."));
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(true)
}

/// Why a stop or detach asked for at `asked` (Unix ms) was refused, if it was.
pub(crate) fn refusal(cfg: &Config, asked: u64) -> Option<String> {
    let mut st = status::read_status(&cfg.status_path).ok()?;
    let at: u64 = st.get("stop_refused_unix_ms")?.parse().ok()?;
    (at >= asked).then(|| st.remove("stop_refused").unwrap_or_default())
}

/// `cachedisk detach` for a console serve (Linux, macOS): takes the drive away, writes everything back,
/// releases the volume and stops, then says how it went. Refused while the drive is in use.
#[cfg(unix)]
pub fn detach(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    let place = cfg.backend.place();
    let asked = unix_ms(SystemTime::now());
    if !shutdown::signal_serve(&cfg, Reason::Detach)? {
        return Err(format!("cachedisk serve for {:?} is not running", cfg.name));
    }
    println!("Asked serve to detach...");
    let t = Instant::now();
    let mut last_print: Option<Instant> = None;
    while lock::lock_cache(&cfg).is_err() {
        if let Some(why) = refusal(&cfg, asked) {
            return Err(format!("serve refused to detach: {why}"));
        }
        let st = status::read_status(&cfg.status_path).unwrap_or_default();
        let get = |key| st.get(key).map_or("?", String::as_str);
        if get("state") == "detaching" && !last_print.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
            println!("  {} left to write back; {place} {}", get("detach_left"), get("nas"));
            last_print = Some(Instant::now());
        }
        if t.elapsed() > Duration::from_secs(3600) {
            return Err("serve has been detaching for an hour; see cachedisk status".into());
        }
        thread::sleep(Duration::from_millis(500));
    }
    // It wrote how it ended before it let go of the lock.
    let st = status::read_status(&cfg.status_path).unwrap_or_default();
    if let Some(e) = st.get("error") {
        return Err(format!("serve stopped with an error: {e}"));
    }
    let detached = st.get("detached_unix_ms").and_then(|v| v.parse::<u64>().ok());
    if !detached.is_some_and(|at| at >= asked) {
        return Err("serve stopped before everything was written back (another stop came first?); the rest is \
                    written back when it starts again"
            .into());
    }
    println!("Detached: everything is on the {place}, and the volume is released.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nas_wait_is_information_for_a_minute() {
        let s = Duration::from_secs;
        // At boot: the first reason and its changes are information.
        assert_eq!(wait_note(s(0), true, false), WaitNote::Info);
        assert_eq!(wait_note(s(5), false, false), WaitNote::Nothing);
        assert_eq!(wait_note(s(59), true, false), WaitNote::Info);
        // After a minute, one warning that says so, whether or not the
        // reason changed then; after it, each change is a warning.
        assert_eq!(wait_note(s(60), false, false), WaitNote::StillWaiting);
        assert_eq!(wait_note(s(60), true, false), WaitNote::StillWaiting);
        assert_eq!(wait_note(s(61), false, true), WaitNote::Nothing);
        assert_eq!(wait_note(s(3600), true, true), WaitNote::Warn);
    }

    #[test]
    fn wake_addresses() {
        assert_eq!(wake_address("0.0.0.0:3260".parse().unwrap()).to_string(), "127.0.0.1:3260");
        assert_eq!(wake_address("[::]:3261".parse().unwrap()).to_string(), "[::1]:3261");
        assert_eq!(wake_address("127.0.0.2:3260".parse().unwrap()).to_string(), "127.0.0.2:3260");
    }

    #[test]
    fn activity_line() {
        let d = Stats { read_ops: 2, read_bytes: 4 << 20, hit_bytes: 1 << 20, ..Stats::default() };
        let s = activity(&d, 0, &TargetStats::default(), 1.0);
        assert!(s.starts_with("reads 2 (4.0 MiB, 25.0% from the SSD)"), "{s}");
        assert!(!s.contains("ERRORS") && !s.contains("; log "));
    }

    #[test]
    fn writeback_part() {
        use cachedisk_engine::LogStats;
        let log = LogStats { size: 1 << 30, used: 300 << 20, in_flight: 64 << 20, ..LogStats::default() };
        let d = Stats {
            wb_bytes: 256 << 20,
            wb_writes: 512,
            wb_batches: 8,
            wb_verifies: 2,
            wb_verify_ns: 500_000_000,
            wb_flush_ns: 400_000_000,
            wb_send_ns: 4_000_000_000,
            wb_epoch_waits: 3,
            wb_verify_waits: 1,
            wb_cache_bytes: 200 << 20,
            wb_cache_dropped: 1 << 20,
            log,
            ..Stats::default()
        };
        let s = activity(&d, 0, &TargetStats::default(), 1.0);
        // The trial scripts read these parts.
        assert!(s.contains("; log 300.0 MiB of 1024.0 MiB used ("), "{s}");
        assert!(s.contains("written back 256.0 MiB in 512 writes (8 batches,"), "{s}");
        assert!(
            s.contains(
                "NAS flushes 2 (0 for overlaps), NAS flush avg 200.000 ms (verify avg 250.000 ms), 4.0 writes in \
                 flight, waits at epoch ends 3 and for verifies 1, copied to the read cache 200.0 MiB (1.0 MiB \
                 dropped), 64.0 MiB of the log in flight"
            ),
            "{s}"
        );
    }

    #[test]
    fn timing_part() {
        let d = Stats {
            read_ops: 1000,
            read_ns: 2_000_000_000,
            ssd_reads: 1000,
            ssd_read_ns: 1_500_000_000,
            ..Stats::default()
        };
        let t = TargetStats {
            commands: 1000,
            command_ns: 8_000_000_000,
            queued_ns: 6_000_000_000,
            reads: 400,
            read_queued_ns: 20_000_000,
            ..TargetStats::default()
        };
        let s = activity(&d, 0, &t, 0.25);
        assert!(
            s.contains(
                "timing: reads avg 2.000 ms (8.0 in flight; SSD 1.500 ms per request x1000, NAS - per request x0)"
            ),
            "{s}"
        );
        assert!(
            s.contains(
                "target: 1000 commands, avg 8.000 ms (6.000 ms waiting for a worker), 32.0 in flight, \
                 reads 0.050 ms waiting for a worker"
            ),
            "{s}"
        );
        let t = TargetStats { reads: 0, read_queued_ns: 0, ..t };
        assert!(activity(&d, 0, &t, 0.25).ends_with("32.0 in flight"), "no reads, no read part");
        let t = TargetStats { direct_reads: 3000, direct_ns: 450_000_000, ..t };
        assert!(
            activity(&d, 0, &t, 0.25).ends_with("32.0 in flight; direct reads: 3000, avg 0.150 ms, 1.8 in flight"),
            "{}",
            activity(&d, 0, &t, 0.25)
        );
        let t = TargetStats { direct_full: 700, ..t };
        assert!(
            activity(&d, 0, &t, 0.25).ends_with("1.8 in flight, 700 more to the workers past the limit"),
            "{}",
            activity(&d, 0, &t, 0.25)
        );
        let t = TargetStats { direct_large: 90, ..t };
        assert!(
            activity(&d, 0, &t, 0.25).ends_with("past the limit, 90 large ones to the workers with others in flight"),
            "{}",
            activity(&d, 0, &t, 0.25)
        );
        assert!(!activity(&Stats::default(), 0, &TargetStats::default(), 1.0).contains("timing"));
    }
}
