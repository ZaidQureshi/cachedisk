//! The configuration file: one `key = value` per line; `#` starts a comment.
//!
//! ```text
//! # The NAS volume: the iSCSI disk with this SCSI serial number (Windows),
//! # or a file (for tests).
//! nas_serial = 0123456789abcdef
//! cache_path = C:\ProgramData\cachedisk\cache.bin
//! cache_size = 48G
//! name = steam
//! chap_secret_file = C:\ProgramData\cachedisk\loopback-chap.txt
//! ```
//!
//! Where the drive's data lives is its backend's: `backend = NAME` and that
//! backend's own keys (see [`crate::backend`]). Without a `backend` line,
//! `nas_serial` makes an iSCSI drive and `nas_path` a file one, as before
//! there were backends.

use crate::backend::{self, Backend, BackendKind, Settings};
use crate::names::Names;
use crate::parse_size;
use cachedisk_engine::IoMode;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// How the served disk reaches this computer's programs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frontend {
    /// An iSCSI target on the loopback address (Windows).
    Iscsi,
    /// /dev/nbdN (Linux).
    Nbd,
    /// A disk image on serve's own NFS server (macOS).
    Nfs,
}

impl Frontend {
    pub fn native() -> Frontend {
        if cfg!(target_os = "linux") {
            Frontend::Nbd
        } else if cfg!(target_os = "macos") {
            Frontend::Nfs
        } else {
            Frontend::Iscsi
        }
    }
}

/// `tcp_send_buffer` on Windows unless set.
pub(crate) const DEFAULT_SEND_BUFFER: usize = 8 << 20;
/// `tcp_send_gap_us` on Windows unless set.
pub(crate) const DEFAULT_SEND_GAP_US: u32 = 60;
/// `tcp_coalesce_us` on Windows unless set, when the send gap is off.
pub(crate) const COALESCE_WITHOUT_GAP_US: u32 = 100;
/// `nbd_send_buffer` unless set.
pub const DEFAULT_NBD_SEND_BUFFER: usize = 4 << 20;

/// The settings; `cachedisk --help` describes each.
#[derive(Clone, Debug)]
pub struct Config {
    pub file: PathBuf,
    pub backend: Arc<dyn Backend>,
    pub cache_path: PathBuf,
    pub frontend: Frontend,
    pub cache_size: Option<u64>,
    /// 0: a write-through cache.
    pub log_size: u64,
    pub listen: SocketAddr,
    pub name: String,
    pub names: Names,
    pub iqn: String,
    pub chap_user: String,
    pub chap_secret_file: Option<PathBuf>,
    /// `None`: any process may connect.
    pub allowed_pids: Option<Vec<u32>>,
    /// Windows services whose process may also own it (when `allowed_pids` is set).
    pub allowed_services: Vec<String>,
    /// Threads for reads, and as many again for the other disk commands.
    pub workers: usize,
    /// How the NAS disk and the cache file are read and written (Windows; one file descriptor serves any
    /// number of threads elsewhere).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub io: IoMode,
    /// `None`: what suits the volume, as its backend says.
    pub fetch_unit: Option<u32>,
    /// Seconds; 0: no statistics.
    pub stats_interval: u64,
    pub warm_start: bool,
    /// Whether data written back stays in the read cache.
    pub cache_writes: bool,
    /// How long a request that needs the volume may wait for it before Windows is told to try again (seconds;
    /// kept under Windows' 25 s command timeout): `nas_wait`, or `volume_wait`.
    pub nas_wait: u64,
    pub nas_fail_fast: u64,
    pub status_path: PathBuf,
    #[cfg_attr(not(windows), allow(dead_code))]
    pub log_path: PathBuf,
    /// `None`: the system sizes it. With the size Windows picks, large reads wait for the initiator's
    /// acknowledgements at half the speed.
    pub tcp_send_buffer: Option<usize>,
    /// Wait up to this many microseconds for the responses of the commands running and send them together; 0:
    /// send what is ready at once. 0 by default, but 100 on Windows when the send gap is off: Windows' iSCSI
    /// initiator stops reading the connection for one or two 15.6 ms timer ticks when responses arrive
    /// microseconds apart, which made parallel reads 2 to 6 times slower. The send gap does better.
    pub tcp_coalesce_us: u32,
    /// The most one send call to the initiator carries, in whole PDUs. 256 KiB by default: Windows' initiator
    /// held its window shut most of the time when a send carried megabytes, which made 1 MiB reads 3 times
    /// slower.
    pub tcp_send_chunk: usize,
    /// The least time in microseconds from the end of one send of responses to the start of the next, waited
    /// for while more responses join the batch; 0: none. With Windows' loopback, responses that land while
    /// the initiator sends its next commands can hold the connection up for a timer tick. 60 on Windows by
    /// default (0 elsewhere): with no coalescing, 32 workers and direct reads, it doubled 4 KiB reads at QD8
    /// on G:.
    pub tcp_send_gap_us: u32,
    #[cfg_attr(not(unix), allow(dead_code))]
    pub reply_batching: bool,
    /// `None`: the system's.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub nbd_send_buffer: Option<usize>,
    /// Connections between the kernel and serve (NBD). More than one help only programs that read with
    /// several threads at once; the request timer then has to outlast the longest wait for the NAS.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub nbd_connections: usize,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub cpu_latency_us: CpuWake,
    /// Connections per iSCSI session (MC/S): how many the target allows, and on Windows how many the service
    /// opens for the drive. 1, the default, keeps the one connection Windows makes.
    pub iscsi_connections: u32,
    /// iSCSI and NBD: reads that are wholly in the read cache are read from the cache file by the
    /// connection's own threads, with asynchronous I/O, instead of by a worker. On by default on Windows and
    /// Linux (macOS's NFS server has none): with the send gap, 12% more 4 KiB reads at QD1 on G:, 32% more at
    /// QD8 and 26% more at QD32.
    pub direct_reads: bool,
    /// The most direct reads in flight on one connection; more reads go to the read workers, which read in
    /// parallel (0: no limit). One thread starts every direct read of a connection, which capped 4 threads x
    /// QD32 at about 164k reads/s on G:; 16, the default, gave 211k and never acts at QD16 or less. On Linux
    /// (20 Arm cores, NVMe) 4 jobs x QD32 went from 306k reads/s without direct reads to 331k with no limit
    /// and 391k with 16.
    pub direct_reads_max: usize,
    /// Linux and macOS: the accounts that may mount and unmount the drive, and prefetch into it, without a
    /// password (`cachedisk service install` writes the permission rule for them on Linux; `cachedisk
    /// allow-mount` adds one). The service's own permissions say who may on Windows.
    #[cfg_attr(windows, allow(dead_code))]
    pub mount_users: Vec<String>,
}

/// How soon the CPUs are asked to wake from idle while requests are in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuWake {
    Off,
    /// As soon as their shallowest idle state that is not a busy loop allows.
    Auto,
    /// Microseconds.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Within(u32),
}

fn yes_no(key: &str, v: &str) -> Result<bool, String> {
    match v.to_ascii_lowercase().as_str() {
        "yes" | "true" | "on" | "1" => Ok(true),
        "no" | "false" | "off" | "0" => Ok(false),
        _ => Err(format!("{key} must be yes or no")),
    }
}

fn number<T: std::str::FromStr>(key: &str, v: &str) -> Result<T, String> {
    v.parse().map_err(|_| format!("{key} must be a number"))
}

fn within<T: PartialOrd>(key: &str, v: T, range: RangeInclusive<T>, must_be: &str) -> Result<T, String> {
    if range.contains(&v) {
        Ok(v)
    } else {
        Err(format!("{key} must be {must_be}"))
    }
}

/// `None` for `auto`.
fn send_buffer(key: &str, v: &str) -> Result<Option<usize>, String> {
    if v.eq_ignore_ascii_case("auto") {
        return Ok(None);
    }
    within(key, parse_size(v)?, 64 << 10..=64 << 20, "auto, or 64K to 64M").map(|b| Some(b as usize))
}

/// The parts of a list between commas, without the empty ones.
fn parts(v: &str) -> impl Iterator<Item = &str> {
    v.split(',').map(str::trim).filter(|s| !s.is_empty())
}

impl Config {
    pub fn load(path: &Path) -> Result<Config, String> {
        let text = read(path)?;
        Self::parse(&text, path).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn parse(text: &str, file: &Path) -> Result<Config, String> {
        // Relative paths start at the file's folder: the service runs in System32.
        let dir = file.parent().unwrap_or(Path::new(""));
        let mut kind = None;
        // The lines of the backends' own keys: number, the backend whose key it is, key, value.
        let mut volume: Vec<(usize, &'static dyn BackendKind, &'static str, String)> = Vec::new();
        let mut cache_path = None;
        let mut frontend = Frontend::native();
        let mut cache_size = None;
        let mut log_size = 0;
        let mut listen: SocketAddr = ([127, 0, 0, 1], 3260).into();
        let mut listen_anywhere = false;
        let mut name = None;
        let mut names = Names::default();
        let mut iqn = None;
        let mut chap_user = None;
        let mut chap_secret_file = None;
        let mut allowed_pids = cfg!(windows).then(|| vec![4]);
        let mut allowed_services = if cfg!(windows) { vec!["MSiSCSI".to_string()] } else { Vec::new() };
        let mut workers = None;
        let mut overlapped = true;
        let mut handles = None;
        let mut fetch_unit = None;
        let mut stats_interval = 60;
        let mut warm_start = true;
        let mut cache_writes = true;
        let mut nas_wait = 15;
        let mut nas_fail_fast = 120;
        let mut status_path = None;
        let mut log_path = None;
        let mut tcp_send_buffer = cfg!(windows).then_some(DEFAULT_SEND_BUFFER);
        let mut tcp_coalesce_us = None;
        let mut tcp_send_chunk = 256 << 10;
        let mut tcp_send_gap_us = if cfg!(windows) { DEFAULT_SEND_GAP_US } else { 0 };
        let mut reply_batching = true;
        let mut nbd_send_buffer = Some(DEFAULT_NBD_SEND_BUFFER);
        let mut nbd_connections = 1;
        // Waking from the deeper idle states takes most of a small read's time.
        let mut cpu_latency_us = CpuWake::Auto;
        let mut iscsi_connections = 1;
        // They need asynchronous reads of the cache file, which macOS's NFS server has not.
        let mut direct_reads = cfg!(any(windows, target_os = "linux"));
        let mut direct_reads_max = 16;
        let mut mount_users = Vec::new();

        for (n, raw) in (1..).zip(text.lines()) {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let mut set = || -> Result<(), String> {
                let (k, v) = line.split_once('=').ok_or("expected key = value")?;
                let (k, v) = (k.trim(), v.trim());
                match k {
                    "backend" => {
                        let unknown = || format!("backend must be {}, not {v:?}", backend::kind_names());
                        kind = Some(backend::kind(v).ok_or_else(unknown)?);
                    }
                    "cache_path" => cache_path = Some(dir.join(v)),
                    "cache_size" => cache_size = Some(parse_size(v)?),
                    "log_size" => log_size = parse_size(v)?,
                    "listen" => listen = v.parse().map_err(|_| format!("{v:?} is not an address:port"))?,
                    "listen_anywhere" => listen_anywhere = yes_no(k, v)?,
                    "name" => {
                        if v.is_empty() || !v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.') {
                            return Err("name may contain letters, digits, '-' and '.'".into());
                        }
                        name = Some(v.to_ascii_lowercase());
                    }
                    "names" => names = Names::parse(v)?,
                    "iqn" => iqn = Some(v.to_string()),
                    "chap_user" => chap_user = Some(v.to_string()),
                    "chap_secret_file" => chap_secret_file = Some(dir.join(v)),
                    "allowed_pids" if v.eq_ignore_ascii_case("any") => allowed_pids = None,
                    "allowed_pids" => {
                        allowed_pids = Some(v.split(',').map(|p| number(k, p.trim())).collect::<Result<_, _>>()?);
                    }
                    "allowed_services" => {
                        let named = parts(v).filter(|s| !s.eq_ignore_ascii_case("none"));
                        allowed_services = named.map(str::to_string).collect();
                    }
                    "workers" => workers = Some(number(k, v)?),
                    "handles" => handles = Some(number(k, v)?),
                    "io" => {
                        overlapped = match v.to_ascii_lowercase().as_str() {
                            "overlapped" => true,
                            "handles" => false,
                            _ => return Err("io must be overlapped or handles".into()),
                        }
                    }
                    "fetch_unit" => {
                        let u = parse_size(v)?;
                        if !u.is_power_of_two() || !(4 << 10..=256 << 10).contains(&u) {
                            return Err("fetch_unit must be 4K, 8K, 16K, 32K, 64K, 128K or 256K".into());
                        }
                        fetch_unit = Some(u as u32);
                    }
                    "stats_interval" => stats_interval = number(k, v)?,
                    "warm_start" => warm_start = yes_no(k, v)?,
                    "cache_writes" => cache_writes = yes_no(k, v)?,
                    "nas_wait" | "volume_wait" => {
                        let must_be = "1 to 20 seconds (Windows gives up on a command after 25)";
                        nas_wait = within(k, number(k, v)?, 1..=20, must_be)?;
                    }
                    "nas_fail_fast" | "volume_fail_fast" => nas_fail_fast = number(k, v)?,
                    "frontend" => {
                        frontend = match v.to_ascii_lowercase().as_str() {
                            "iscsi" => Frontend::Iscsi,
                            "nbd" if cfg!(target_os = "linux") => Frontend::Nbd,
                            "nbd" => return Err("frontend nbd works on Linux only".into()),
                            "nfs" if cfg!(target_os = "macos") => Frontend::Nfs,
                            "nfs" => return Err("frontend nfs works on macOS only".into()),
                            _ => return Err("frontend must be iscsi, nbd or nfs".into()),
                        }
                    }
                    "status_path" => status_path = Some(dir.join(v)),
                    "log_path" => log_path = Some(dir.join(v)),
                    "tcp_coalesce_us" => {
                        let us = within(k, number(k, v)?, 0..=10_000, "0 (off) to 10000 microseconds")?;
                        tcp_coalesce_us = Some(us);
                    }
                    "tcp_send_chunk" => {
                        tcp_send_chunk = within(k, parse_size(v)?, 4 << 10..=64 << 20, "4K to 64M")? as usize;
                    }
                    "tcp_send_gap_us" => {
                        tcp_send_gap_us = within(k, number(k, v)?, 0..=1000, "0 (off) to 1000 microseconds")?;
                    }
                    "tcp_send_buffer" => tcp_send_buffer = send_buffer(k, v)?,
                    "reply_batching" => reply_batching = yes_no(k, v)?,
                    "nbd_send_buffer" => nbd_send_buffer = send_buffer(k, v)?,
                    "nbd_connections" => nbd_connections = within(k, number(k, v)?, 1..=16, "1 to 16")?,
                    "cpu_latency_us" => {
                        let must_be = "auto, off, or 0 to 10000 microseconds";
                        cpu_latency_us = match v.to_ascii_lowercase().as_str() {
                            "off" => CpuWake::Off,
                            "auto" => CpuWake::Auto,
                            us => CpuWake::Within(within(k, us.parse().unwrap_or(u32::MAX), 0..=10_000, must_be)?),
                        }
                    }
                    "iscsi_connections" => iscsi_connections = within(k, number(k, v)?, 1..=8, "1 to 8")?,
                    "direct_reads" => direct_reads = yes_no(k, v)?,
                    "direct_reads_max" => {
                        direct_reads_max = within(k, number(k, v)?, 0..=4096, "0 (no limit) to 4096")?;
                    }
                    "mount_users" => {
                        mount_users.clear();
                        for u in parts(v) {
                            let u = account_name(u)?;
                            if !mount_users.contains(&u) {
                                mount_users.push(u);
                            }
                        }
                    }
                    _ => {
                        let (owner, s) = backend::setting(k).ok_or_else(|| format!("unknown setting {k:?}"))?;
                        (s.check)(v)?;
                        volume.push((n, owner, s.key, v.to_string()));
                    }
                }
                Ok(())
            };
            set().map_err(|e| format!("line {n}: {e}"))?;
        }

        let kind = match kind {
            Some(k) => {
                if let Some((n, owner, key, _)) = volume.iter().find(|l| l.1.name() != k.name()) {
                    return Err(format!(
                        "line {n}: {key} belongs to the {} backend, and this drive's backend is {}",
                        owner.name(),
                        k.name()
                    ));
                }
                k
            }
            None => {
                if let Some((n, owner, key, _)) = volume.iter().find(|l| !backend::is_legacy(l.1)) {
                    return Err(format!(
                        "line {n}: {key} belongs to the {0} backend: name it with backend = {0}",
                        owner.name()
                    ));
                }
                let k = backend::legacy_kind(|key| volume.iter().any(|l| l.2 == key))?;
                // Files without a backend line could always hold keys of the other kind, unused.
                volume.retain(|l| l.1.name() == k.name());
                k
            }
        };
        // The last line of a key wins.
        let values: BTreeMap<_, _> = volume.into_iter().map(|(_, _, k, v)| (k, v)).collect();
        if let Some(s) = kind.settings().iter().find(|s| s.needed && !values.contains_key(s.key)) {
            return Err(format!("set {} (the {} backend needs it)", s.key, kind.name()));
        }
        if !listen.ip().is_loopback() && !listen_anywhere {
            return Err(format!(
                "listen = {listen} is not a loopback address; the target must only be reachable from this computer \
                 (set listen_anywhere = yes to override)"
            ));
        }
        // The kernel's NBD driver, and Windows' initiator with the send gap, keep 32 busy.
        // 32 for the kernel's NBD driver: on the test machine 4 KiB reads at queue depth 32 were 1.5 times as fast
        // as with 8 (2 with batched replies). 32 on Windows too, since the send gap: on G:, 4 KiB reads from 4
        // threads at QD32 went from about 104k/s (8 workers, responses held) to 241k (32, with the gap).
        let workers = workers.unwrap_or(if frontend == Frontend::Nbd || cfg!(windows) { 32 } else { 8 });
        let workers = within("workers", workers, 1..=256, "between 1 and 256")?;
        let gap_off = cfg!(windows) && tcp_send_gap_us == 0;
        // With the send gap on, the responses that become ready meanwhile go out together already; without it,
        // Windows' initiator needs them held.
        let tcp_coalesce_us = tcp_coalesce_us.unwrap_or(if gap_off { COALESCE_WITHOUT_GAP_US } else { 0 });
        if overlapped && handles.is_some() {
            return Err("handles applies only with io = handles".into());
        }
        let handles = within("handles", handles.unwrap_or(16), 1..=64, "between 1 and 64")?;
        let io = if overlapped { IoMode::Overlapped } else { IoMode::Handles(handles) };
        let name = name.unwrap_or_else(|| names.word().into());
        let backend = kind.configure(&Settings::new(values, dir, names, io))?;
        let beside = |ext: &str| file.with_file_name(format!("{name}.{ext}"));
        Ok(Config {
            file: file.into(),
            backend,
            cache_path: cache_path.ok_or("set cache_path")?,
            frontend,
            cache_size,
            log_size,
            listen,
            names,
            iqn: iqn.unwrap_or_else(|| names.target_iqn(&name)),
            chap_user: chap_user.unwrap_or_else(|| names.word().into()),
            chap_secret_file,
            allowed_pids,
            allowed_services,
            workers,
            io,
            fetch_unit,
            stats_interval,
            warm_start,
            cache_writes,
            nas_wait,
            nas_fail_fast,
            status_path: status_path.unwrap_or_else(|| beside("status")),
            log_path: log_path.unwrap_or_else(|| beside("log")),
            name,
            tcp_send_buffer,
            tcp_coalesce_us,
            tcp_send_chunk,
            tcp_send_gap_us,
            reply_batching,
            nbd_send_buffer,
            nbd_connections,
            cpu_latency_us,
            iscsi_connections,
            direct_reads,
            direct_reads_max,
            mount_users,
        })
    }
}

/// Checks an account's name as useradd and systemd take it. It goes into a permission rule, so nothing
/// else may pass.
pub(crate) fn account_name(v: &str) -> Result<String, String> {
    let body = v.strip_suffix('$').unwrap_or(v);
    let ok = !body.is_empty()
        && v.len() <= 32
        && body.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        && !body.starts_with(['-', '.'])
        && !body.bytes().all(|b| b.is_ascii_digit());
    if ok {
        Ok(v.into())
    } else {
        Err(format!("{v:?} is not an account's name (letters, digits, '_', '.' and '-', up to 32)"))
    }
}

fn read(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))
}

/// 12 to 16 characters, as the Microsoft initiator requires, without the whitespace around them.
pub fn read_chap_secret(path: &Path) -> Result<Vec<u8>, String> {
    let text = read(path)?;
    let secret = text.trim().as_bytes();
    if !(12..=16).contains(&secret.len()) {
        return Err(format!("the CHAP secret in {} must be 12 to 16 characters", path.display()));
    }
    Ok(secret.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(t: &str) -> Result<Config, String> {
        Config::parse(t, Path::new("test.conf"))
    }

    /// Where the drive's data is, as these tests knew it before there were
    /// backends: the iSCSI and file backends' settings.
    #[derive(Debug, PartialEq)]
    enum NasSource {
        Serial(String),
        Path { path: PathBuf, sector: u32 },
    }

    fn iscsi(c: &Config) -> Option<&crate::backend::iscsi::Volume> {
        c.backend.as_any().downcast_ref::<crate::backend::iscsi::Iscsi>().map(|i| &i.volume)
    }

    fn nas(c: &Config) -> NasSource {
        if let Some(v) = iscsi(c) {
            return NasSource::Serial(v.serial.clone());
        }
        let f = c.backend.as_any().downcast_ref::<crate::backend::file::File>().expect("an iscsi or file backend");
        NasSource::Path { path: f.path.clone(), sector: f.sector }
    }

    fn nas_login(c: &Config) -> Option<crate::backend::iscsi::NasLogin> {
        iscsi(c).and_then(|v| v.login.clone())
    }

    fn nas_initiator_name(c: &Config) -> Option<String> {
        iscsi(c).and_then(|v| v.initiator_name.clone())
    }

    #[test]
    fn names_give_the_defaults_of_the_names_a_drive_shows() {
        let base = "nas_serial = a\ncache_path = x\n";
        let c = parse(&format!("{base}names = cachedisk\nname = games\n")).unwrap();
        assert_eq!(
            (c.names, c.iqn.as_str(), c.chap_user.as_str()),
            (Names::Cachedisk, "iqn.2026-12.local.cachedisk:games", "cachedisk")
        );
        // `names` may come after `name`; what is set stays as it is.
        let c = parse(&format!("{base}name = games\niqn = iqn.x:y\nchap_user = me\nnames = CacheDisk\n")).unwrap();
        assert_eq!((c.names, c.iqn.as_str(), c.chap_user.as_str()), (Names::Cachedisk, "iqn.x:y", "me"));
        let c = parse(base).unwrap();
        assert_eq!((c.name.as_str(), c.iqn.as_str()), ("nasdisk", "iqn.2026-12.local.nasdisk:nasdisk"));
        let c = parse(&format!("{base}names = cachedisk\n")).unwrap();
        assert_eq!((c.name.as_str(), c.iqn.as_str()), ("cachedisk", "iqn.2026-12.local.cachedisk:cachedisk"));
        assert!(parse(&format!("{base}names = other\n")).unwrap_err().contains("line 3: names must be cachedisk"));
    }

    #[test]
    fn full_config() {
        let c = parse(
            "# comment\n nas_serial = 0123456789abcdef \ncache_path = C:\\x\\cache.bin\ncache_size = 48G # test\n\
             name = Steam\nchap_secret_file = s.txt\nallowed_pids = 4, 8\nfetch_unit = 128K\nwarm_start = no\n",
        )
        .unwrap();
        assert_eq!(nas(&c), NasSource::Serial("0123456789abcdef".into()));
        assert_eq!(c.cache_size, Some(48 << 30));
        // Without `names`, the names a drive set up before the rename had.
        assert_eq!(c.names, Names::Nasdisk);
        assert_eq!(c.iqn, "iqn.2026-12.local.nasdisk:steam");
        assert_eq!(c.chap_user, "nasdisk");
        assert_eq!(c.allowed_pids, Some(vec![4, 8]));
        assert_eq!(c.allowed_services, if cfg!(windows) { vec!["MSiSCSI".to_string()] } else { vec![] });
        assert_eq!(c.io, IoMode::Overlapped);
        assert_eq!(c.fetch_unit, Some(128 << 10));
        assert!(!c.warm_start && c.cache_writes);
        assert_eq!(c.listen.to_string(), "127.0.0.1:3260");
        assert_eq!(c.frontend, Frontend::native());
        assert_eq!(parse("nas_serial = a\ncache_path = x\nfrontend = iSCSI").unwrap().frontend, Frontend::Iscsi);
        assert!(parse("nas_serial = a\ncache_path = x\nfrontend = ublk").unwrap_err().contains("iscsi, nbd or nfs"));
        let nbd = parse("nas_serial = a\ncache_path = x\nfrontend = nbd");
        if cfg!(target_os = "linux") {
            assert_eq!(nbd.unwrap().frontend, Frontend::Nbd);
        } else {
            assert!(nbd.unwrap_err().contains("Linux only"));
        }
        let nfs = parse("nas_serial = a\ncache_path = x\nfrontend = NFS");
        if cfg!(target_os = "macos") {
            assert_eq!(nfs.unwrap().frontend, Frontend::Nfs);
        } else {
            assert!(nfs.unwrap_err().contains("macOS only"));
        }
        assert!(!parse("nas_serial = a\ncache_path = x\ncache_writes = no").unwrap().cache_writes);
    }

    #[test]
    fn mistakes_are_reported() {
        assert!(parse("cache_path = x").unwrap_err().contains("nas_serial"));
        assert!(parse("nas_serial = a\ncache_path = x\nbogus = 1").unwrap_err().contains("unknown setting"));
        assert!(parse("nas_serial = a\ncache_path = x\nlisten = 0.0.0.0:3260").unwrap_err().contains("loopback"));
        assert!(parse("nas_serial = a\nnas_path = b\ncache_path = x").is_err());
        assert!(parse("nas_serial = a\ncache_path = x\nfetch_unit = 48K").is_err());
        assert!(parse("nas_serial = a\ncache_path = x\nname = a b").is_err());
        let c = parse("nas_path = /tmp/n\nnas_sector = 512\ncache_path = x\nallowed_pids = any").unwrap();
        assert_eq!(nas(&c), NasSource::Path { path: "/tmp/n".into(), sector: 512 });
        assert_eq!(c.allowed_pids, None);
        let c = parse("nas_serial = a\ncache_path = x\nallowed_services = MSiSCSI, Other\nio = overlapped").unwrap();
        assert_eq!(c.allowed_services, vec!["MSiSCSI".to_string(), "Other".to_string()]);
        assert_eq!(c.io, IoMode::Overlapped);
        let c = parse("nas_serial = a\ncache_path = x\nallowed_services = none\nio = handles\nhandles = 4").unwrap();
        assert!(c.allowed_services.is_empty());
        assert_eq!(c.io, IoMode::Handles(4));
        assert_eq!(parse("nas_serial = a\ncache_path = x\nio = handles").unwrap().io, IoMode::Handles(16));
        assert!(parse("nas_serial = a\ncache_path = x\nhandles = 4").unwrap_err().contains("only with io = handles"));
        assert!(parse("nas_serial = a\ncache_path = x\nio = handles\nhandles = 65").is_err());
        assert!(parse("nas_serial = a\ncache_path = x\nio = async").unwrap_err().contains("io must be"));
        let c = parse("nas_serial = a\ncache_path = x\nnas_wait = 10\nnas_fail_fast = 300").unwrap();
        assert_eq!((c.nas_wait, c.nas_fail_fast), (10, 300));
        assert!(parse("nas_serial = a\ncache_path = x\nnas_wait = 30").unwrap_err().contains("25"));
        assert!(parse("nas_serial = a\ncache_path = x\nnas_wait = 0").is_err());
    }

    #[test]
    fn loopback_connection_settings() {
        let base = "nas_serial = a\ncache_path = x\n";
        let c = parse(base).unwrap();
        // Windows' initiator needs the 8 MiB send buffer and a gap between
        // sends; elsewhere the system's defaults stand.
        let (buffer, gap) = if cfg!(windows) { (Some(8 << 20), 60) } else { (None, 0) };
        assert_eq!((c.tcp_send_buffer, c.tcp_send_gap_us), (buffer, gap));
        assert_eq!((c.tcp_coalesce_us, c.tcp_send_chunk), (0, 256 << 10));
        // With the gap off, Windows gets its responses held instead, unless
        // the configuration says otherwise.
        let c = parse(&format!("{base}tcp_send_gap_us = 0")).unwrap();
        assert_eq!((c.tcp_send_gap_us, c.tcp_coalesce_us), (0, if cfg!(windows) { 100 } else { 0 }));
        let c = parse(&format!("{base}tcp_coalesce_us = 0\ntcp_send_gap_us = 0")).unwrap();
        assert_eq!((c.tcp_send_gap_us, c.tcp_coalesce_us), (0, 0));
        let c = parse(&format!("{base}tcp_coalesce_us = 0\ntcp_send_buffer = auto")).unwrap();
        assert_eq!((c.tcp_coalesce_us, c.tcp_send_buffer), (0, None));
        let c = parse(&format!("{base}tcp_send_buffer = 8M\ntcp_coalesce_us = 200\ntcp_send_chunk = 1M")).unwrap();
        assert_eq!((c.tcp_send_buffer, c.tcp_coalesce_us, c.tcp_send_chunk), (Some(8 << 20), 200, 1 << 20));
        assert!(parse(&format!("{base}tcp_send_chunk = 1K")).unwrap_err().contains("4K"));
        assert!(parse(&format!("{base}tcp_send_buffer = 0")).unwrap_err().contains("64K"));
        assert!(parse(&format!("{base}tcp_send_buffer = 1G")).is_err());
        assert!(parse(&format!("{base}tcp_coalesce_us = 10001")).unwrap_err().contains("10000"));
        let c = parse(&format!("{base}tcp_send_gap_us = 30")).unwrap();
        assert_eq!((c.tcp_send_gap_us, c.tcp_coalesce_us), (30, 0));
        assert!(parse(&format!("{base}tcp_send_gap_us = 1001")).unwrap_err().contains("1000"));
        assert_eq!(c.iscsi_connections, 1);
        assert_eq!(parse(&format!("{base}iscsi_connections = 4")).unwrap().iscsi_connections, 4);
        for bad in ["0", "9", "two"] {
            assert!(parse(&format!("{base}iscsi_connections = {bad}")).is_err(), "{bad}");
        }
        assert_eq!(c.direct_reads, cfg!(any(windows, target_os = "linux")), "on by default on Windows and Linux");
        assert!(parse(&format!("{base}direct_reads = yes")).unwrap().direct_reads);
        assert!(!parse(&format!("{base}direct_reads = no")).unwrap().direct_reads);
        assert!(parse(&format!("{base}direct_reads = maybe")).unwrap_err().contains("yes or no"));
        assert_eq!(c.direct_reads_max, 16);
        assert_eq!(parse(&format!("{base}direct_reads_max = 32")).unwrap().direct_reads_max, 32);
        assert_eq!(parse(&format!("{base}direct_reads_max = 0")).unwrap().direct_reads_max, 0);
        assert_eq!(parse(&format!("{base}direct_reads_max = 16")).unwrap().direct_reads_max, 16);
        assert!(parse(&format!("{base}direct_reads_max = 4097")).unwrap_err().contains("4096"));
        // The switches of the speed tests that did not help are gone.
        assert!(parse(&format!("{base}tcp_quick_ack = yes")).is_err());
        assert!(parse(&format!("{base}priority = high")).is_err());
        assert!(parse(&format!("{base}worker_wake = oldest")).is_err());
        assert!(parse(&format!("{base}worker_spin_us = 50")).is_err());
        assert!(parse(&format!("{base}tcp_send_gap_shared = yes")).is_err());
    }

    #[test]
    fn worker_and_reply_settings() {
        let base = "nas_serial = a\ncache_path = x\n";
        let c = parse(base).unwrap();
        assert!(c.reply_batching);
        assert_eq!((c.nbd_send_buffer, c.nbd_connections, c.cpu_latency_us), (Some(4 << 20), 1, CpuWake::Auto));
        // More threads for the kernel's NBD driver (Linux's frontend) and
        // for Windows' initiator.
        assert_eq!(c.workers, if cfg!(any(target_os = "linux", windows)) { 32 } else { 8 });
        assert_eq!(parse(&format!("{base}frontend = iscsi")).unwrap().workers, if cfg!(windows) { 32 } else { 8 });
        assert_eq!(parse(&format!("{base}workers = 12")).unwrap().workers, 12);
        let c = parse(&format!(
            "{base}reply_batching = no\nnbd_send_buffer = auto\n\
             nbd_connections = 4\ncpu_latency_us = 0"
        ))
        .unwrap();
        assert!(!c.reply_batching);
        assert_eq!((c.nbd_send_buffer, c.nbd_connections, c.cpu_latency_us), (None, 4, CpuWake::Within(0)));
        let c = parse(&format!("{base}nbd_send_buffer = 16M\ncpu_latency_us = off")).unwrap();
        assert_eq!((c.nbd_send_buffer, c.cpu_latency_us), (Some(16 << 20), CpuWake::Off));
        assert_eq!(parse(&format!("{base}cpu_latency_us = Auto")).unwrap().cpu_latency_us, CpuWake::Auto);
        assert!(parse(&format!("{base}cpu_latency_us = soon")).unwrap_err().contains("auto, off"));
        assert!(parse(&format!("{base}nbd_connections = 0")).unwrap_err().contains("1 to 16"));
        assert!(parse(&format!("{base}nbd_connections = 17")).is_err());
        assert!(parse(&format!("{base}nbd_send_buffer = 1K")).unwrap_err().contains("64K"));
        assert!(parse(&format!("{base}cpu_latency_us = 20000")).unwrap_err().contains("10000"));
    }

    #[test]
    fn nas_login_and_paths() {
        let base = "nas_serial = a\ncache_path = x\nname = trial\n";
        let c = Config::parse(base, Path::new("/etc/cachedisk/trial.conf")).unwrap();
        assert_eq!(nas_login(&c), None);
        assert_eq!(c.status_path, PathBuf::from("/etc/cachedisk/trial.status"));
        assert_eq!(c.log_path, PathBuf::from("/etc/cachedisk/trial.log"));
        // Relative paths are taken from the configuration file's folder.
        assert_eq!(c.cache_path, PathBuf::from("/etc/cachedisk/x"));
        let c = Config::parse(
            "nas_path = img/nas.img\ncache_path = /var/c.bin\nchap_secret_file = s.txt\nlog_path = l.log",
            Path::new("/etc/cachedisk/t.conf"),
        )
        .unwrap();
        assert_eq!(nas(&c), NasSource::Path { path: "/etc/cachedisk/img/nas.img".into(), sector: 4096 });
        assert_eq!(c.cache_path, PathBuf::from("/var/c.bin"));
        assert_eq!(c.chap_secret_file, Some(PathBuf::from("/etc/cachedisk/s.txt")));
        assert_eq!(c.log_path, PathBuf::from("/etc/cachedisk/l.log"));
        let c = parse(&format!(
            "{base}nas_target = iqn.2005-10.org.freenas.ctl:x\nnas_portal = 192.0.2.10\nnas_chap_user = mypc\n\
             nas_chap_secret_file = s.txt\nstatus_path = st\nlog_path = lg"
        ))
        .unwrap();
        let l = nas_login(&c).unwrap();
        assert_eq!(
            (l.target.as_str(), l.address.as_str(), l.port),
            ("iqn.2005-10.org.freenas.ctl:x", "192.0.2.10", 3260)
        );
        assert_eq!(l.chap, Some(("mypc".to_string(), PathBuf::from("s.txt"))));
        assert_eq!((c.status_path, c.log_path), (PathBuf::from("st"), PathBuf::from("lg")));
        let l = nas_login(&parse(&format!("{base}nas_target = t\nnas_portal = nas.lan:3261")).unwrap()).unwrap();
        assert_eq!((l.address.as_str(), l.port, l.chap), ("nas.lan", 3261, None));
        let l = nas_login(&parse(&format!("{base}nas_target = t\nnas_portal = [fd00::6]:3262")).unwrap()).unwrap();
        assert_eq!((l.address.as_str(), l.port), ("fd00::6", 3262));
        let l = nas_login(&parse(&format!("{base}nas_target = t\nnas_portal = fd00::6")).unwrap()).unwrap();
        assert_eq!((l.address.as_str(), l.port), ("fd00::6", 3260));
        assert!(parse(&format!("{base}nas_target = t")).unwrap_err().contains("nas_portal"));
        assert!(parse(&format!("{base}nas_portal = 192.0.2.10")).unwrap_err().contains("nas_target"));
        assert!(parse(&format!("{base}nas_target = t\nnas_portal = 192.0.2.10\nnas_chap_user = b")).is_err());
        assert!(parse(&format!("{base}nas_target = t\nnas_portal = 192.0.2.10:0")).is_err());
        assert!(parse(&format!("{base}nas_target = t\nnas_portal = 192.0.2.10:x")).is_err());
        assert_eq!(nas_initiator_name(&parse(base).unwrap()), None);
        let c = parse(&format!("{base}nas_initiator_name = IQN.2026-12.local.cachedisk.client:MyBox")).unwrap();
        assert_eq!(nas_initiator_name(&c).as_deref(), Some("iqn.2026-12.local.cachedisk.client:mybox"));
        assert!(parse(&format!("{base}nas_initiator_name = mybox")).unwrap_err().contains("iSCSI name"));
        assert!(parse(&format!("{base}nas_initiator_name = iqn.x y")).is_err());
        assert!(parse(&format!("{base}nas_initiator_name = iqn.")).is_err());
    }

    #[test]
    fn accounts_that_mount_without_a_password() {
        let base = "nas_serial = a\ncache_path = x\n";
        assert!(parse(base).unwrap().mount_users.is_empty());
        let c = parse(&format!("{base}mount_users = alice, bob_2,alice ,, svc-backup$, j.doe")).unwrap();
        assert_eq!(c.mount_users, ["alice", "bob_2", "svc-backup$", "j.doe"]);
        assert!(parse(&format!("{base}mount_users =")).unwrap().mount_users.is_empty());
        // The last line wins, as for every setting.
        assert_eq!(parse(&format!("{base}mount_users = a1\nmount_users = b2")).unwrap().mount_users, ["b2"]);
        // Nothing that could change the permission rule written from it.
        for bad in [
            "al ice",
            "\"a\"",
            "a\\b",
            "-x",
            ".x",
            "1000",
            "$",
            "a$b",
            "a)||true||(",
            "ünï",
            "abcdefghijklmnopqrstuvwxyz0123456",
        ] {
            let e = parse(&format!("{base}mount_users = {bad}")).unwrap_err();
            assert!(e.contains("account's name"), "{bad:?}: {e}");
        }
        assert_eq!(account_name("abcdefghijklmnopqrstuvwxyz012345").unwrap().len(), 32);
        assert_eq!(account_name("Admin.User-1").unwrap(), "Admin.User-1");
    }

    #[test]
    fn backends_by_name_and_by_their_keys() {
        // Named, in any case.
        let c = parse("backend = ISCSI\nnas_serial = a\ncache_path = x").unwrap();
        assert_eq!((c.backend.kind().name(), nas(&c)), ("iscsi", NasSource::Serial("a".into())));
        let c = parse("backend = file\nnas_path = /tmp/n\ncache_path = x").unwrap();
        assert_eq!(nas(&c), NasSource::Path { path: "/tmp/n".into(), sector: 4096 });
        let e = parse("backend = floppy\nnas_serial = a\ncache_path = x").unwrap_err();
        assert_eq!(e, "line 1: backend must be iscsi, disk, nbd or file, not \"floppy\"");
        // The disk backend, named; its key without the name is a mistake.
        let c = parse("backend = disk\ndisk_partition = 3f2504e0-4f89-41d3-9a0c-0305e82c3301\ncache_path = x").unwrap();
        assert_eq!(c.backend.id().to_string(), "3F2504E0-4F89-41D3-9A0C-0305E82C3301");
        assert_eq!(
            parse("backend = disk\ncache_path = x").unwrap_err(),
            "set disk_partition (the disk backend needs it)"
        );
        let e = parse("disk_partition = 3f2504e0-4f89-41d3-9a0c-0305e82c3301\ncache_path = x").unwrap_err();
        assert_eq!(e, "line 1: disk_partition belongs to the disk backend: name it with backend = disk");
        let e = parse("nas_serial = a\ndisk_partition = 3f2504e0-4f89-41d3-9a0c-0305e82c3301\ncache_path = x");
        assert!(e.unwrap_err().contains("name it with backend = disk"));
        let e = parse("backend = disk\ndisk_partition = sdb2\ncache_path = x").unwrap_err();
        assert!(e.starts_with("line 2: disk_partition must be a GUID"), "{e}");
        // A key of another backend is a mistake once the backend is named.
        let e = parse("backend = file\nnas_path = n\ncache_path = x\nnas_target = t").unwrap_err();
        assert_eq!(e, "line 4: nas_target belongs to the iscsi backend, and this drive's backend is file");
        let e = parse("cache_path = x\nbackend = iscsi\nnas_serial = a\nnas_sector = 512").unwrap_err();
        assert_eq!(e, "line 4: nas_sector belongs to the file backend, and this drive's backend is iscsi");
        assert_eq!(
            parse("backend = iscsi\ncache_path = x").unwrap_err(),
            "set nas_serial (the iscsi backend needs it)"
        );
        assert_eq!(parse("backend = file\ncache_path = x").unwrap_err(), "set nas_path (the file backend needs it)");
        // Values are checked on their line, whatever the backend.
        let e = parse("backend = file\nnas_path = n\ncache_path = x\nnas_sector = 300").unwrap_err();
        assert_eq!(e, "line 4: nas_sector must be 512, 1024, 2048 or 4096");
    }

    /// Settings files written before there were backends read as they did:
    /// the same volume, the same login, the same paths.
    #[test]
    fn settings_from_before_backends() {
        let dir = Path::new("/etc/cachedisk");
        let read = |t: &str| Config::parse(t, &dir.join("media.conf"));
        // As setup writes them on Windows (0.3, 0.4) and on Linux.
        let windows = "# Written by cachedisk setup. cachedisk --help lists every setting.\nname = media\n\
                       names = cachedisk\nnas_serial = 6589cfc000000a1b\n\
                       nas_target = iqn.2005-10.org.freenas.ctl:media\nnas_portal = 192.0.2.10:3260\n\
                       nas_chap_user = pc\nnas_chap_secret_file = /etc/cachedisk/media-nas-chap.txt\n\
                       cache_path = /var/lib/cachedisk/media-cache.bin\ncache_size = 214748364800\n\
                       log_size = 12884901888\nlisten = 127.0.0.1:3261\nchap_secret_file = /etc/cachedisk/media-chap.txt\n";
        let c = read(windows).unwrap();
        assert_eq!(c.backend.kind().name(), "iscsi");
        assert_eq!(c.backend.id().value, "6589cfc000000a1b");
        assert_eq!(
            nas_login(&c),
            Some(crate::backend::iscsi::NasLogin {
                target: "iqn.2005-10.org.freenas.ctl:media".into(),
                address: "192.0.2.10".into(),
                port: 3260,
                chap: Some(("pc".into(), dir.join("media-nas-chap.txt"))),
            })
        );
        assert_eq!(c.backend.files(), [dir.join("media-nas-chap.txt")]);
        assert_eq!((c.fetch_unit, c.nas_wait, c.nas_fail_fast), (None, 15, 120));
        assert_eq!(c.backend.defaults().fetch_unit, 64 << 10);
        // The NBD frontend is Linux's alone, so only Linux reads its layout.
        #[cfg(target_os = "linux")]
        {
            let linux = windows.replace("names = cachedisk\n", "names = cachedisk\nfrontend = nbd\n").replace(
                "listen = 127.0.0.1:3261\nchap_secret_file = /etc/cachedisk/media-chap.txt\n",
                "mount_users = alice\n",
            );
            let l = read(&linux).unwrap();
            assert_eq!((l.backend.id(), nas_login(&l)), (c.backend.id(), nas_login(&c)));
        }
        // A drive without the NAS login (Windows logs in by itself), and a
        // file for tests.
        let c = read("nas_serial = 0123456789abcdef\ncache_path = c.bin\nnas_wait = 5").unwrap();
        assert_eq!((nas_login(&c), c.backend.files(), c.nas_wait), (None, vec![], 5));
        let c = read("nas_path = img/nas.img\nnas_sector = 512\ncache_path = c.bin").unwrap();
        assert_eq!(nas(&c), NasSource::Path { path: dir.join("img/nas.img"), sector: 512 });
        assert_eq!((c.backend.files(), c.backend.paths()), (vec![], vec![dir.join("img/nas.img")]));
        // A key of the other kind was never used, and still is not (it is
        // still checked).
        let c = read("nas_serial = a\nnas_sector = 512\ncache_path = x").unwrap();
        assert_eq!(nas(&c), NasSource::Serial("a".into()));
        let c = read("nas_path = n\nnas_portal = 192.0.2.10\nnas_target = t\ncache_path = x").unwrap();
        assert_eq!(nas(&c), NasSource::Path { path: dir.join("n"), sector: 4096 });
        assert!(read("nas_serial = a\nnas_sector = 300\ncache_path = x").unwrap_err().contains("nas_sector must be"));
        assert_eq!(read("cache_path = x").unwrap_err(), "set nas_serial (or nas_path)");
        assert_eq!(
            read("nas_serial = a\nnas_path = n\ncache_path = x").unwrap_err(),
            "set only one of nas_serial and nas_path"
        );
    }

    #[test]
    fn waits_by_either_name() {
        let base = "nas_serial = a\ncache_path = x\n";
        let c = parse(&format!("{base}volume_wait = 7\nvolume_fail_fast = 60")).unwrap();
        assert_eq!((c.nas_wait, c.nas_fail_fast), (7, 60));
        let e = parse(&format!("{base}volume_wait = 21")).unwrap_err();
        assert_eq!(e, "line 3: volume_wait must be 1 to 20 seconds (Windows gives up on a command after 25)");
        let e = parse(&format!("{base}nas_wait = 0")).unwrap_err();
        assert_eq!(e, "line 3: nas_wait must be 1 to 20 seconds (Windows gives up on a command after 25)");
        // The last line wins, as for every setting.
        assert_eq!(parse(&format!("{base}nas_wait = 3\nvolume_wait = 4")).unwrap().nas_wait, 4);
    }
}
