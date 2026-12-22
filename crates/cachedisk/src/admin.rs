//! Setup commands: list disks, format the NAS volume, create the cache file
//! and the loopback CHAP secret, and show what is on them.

use crate::backend::OpenOptions;
use crate::config::Config;
use crate::lock;
use crate::{parse_size, value};
use cachedisk_engine::format::{self, ImageState};
use cachedisk_engine::{
    create_cache_with_log, discard_cache, format_image, pending_log, release_image, ImageParams, PendingLog, Storage,
    Uuid,
};
use std::path::Path;
use std::sync::Arc;

/// Whether a write log of `log_size` bytes leaves enough of a cache of
/// `size` bytes for cached data: at least as much as the log holds, which
/// cache-create needs. Setup checks this before it changes anything. The
/// error names the biggest log that fits.
pub(crate) fn check_log_room(size: u64, log_size: u64) -> Result<(), String> {
    let size = size / (1 << 20) * (1 << 20);
    if log_size == 0 || log_leaves_room(size, log_size) {
        return Ok(());
    }
    Err(match largest_log(size) {
        Some(most) => format!(
            "a {} cache takes a write log of at most {} MiB; one of {} leaves too little room for cached data",
            fmt_size(size),
            most >> 20,
            fmt_size(log_size)
        ),
        None => format!("a {} cache is too small for a write log", fmt_size(size)),
    })
}

/// A cache of `size` bytes (whole MiB) with a write log of `log_size` holds
/// at least as much cached data as the log.
fn log_leaves_room(size: u64, log_size: u64) -> bool {
    format::Layout::compute_with_log(size, log_size).is_some_and(|l| l.slots * format::LINE_SIZE >= log_size)
}

/// The biggest write log, in whole MiB and at least 64 MiB, that leaves
/// enough of a cache of `size` bytes (whole MiB) for cached data. Just
/// under half of it: the cache also holds its map.
fn largest_log(size: u64) -> Option<u64> {
    let mut log = size / 2 / (1 << 20) * (1 << 20);
    while log >= format::SUGGESTED_MIN_LOG_SIZE {
        if log_leaves_room(size, log) {
            return Some(log);
        }
        log -= 1 << 20;
    }
    None
}

pub(crate) fn fmt_size(b: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{b} bytes")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

fn fmt_time(unix: u64) -> String {
    if unix == 0 {
        return "never".into();
    }
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let days = (unix / 86_400) as i64;
    let secs = unix % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC", secs / 3600, secs / 60 % 60, secs % 60)
}

/// "NAS volume", as the start of a line: what the drive's backend calls
/// its volume, with a capital letter.
pub(crate) fn noun_line(cfg: &Config) -> String {
    let n = cfg.backend.noun();
    let mut c = n.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

pub(crate) fn random_uuid() -> Result<Uuid, String> {
    let mut b = [0u8; 16];
    iscsi_target::random::fill(&mut b).map_err(|e| format!("cannot get random bytes: {e}"))?;
    Ok(Uuid::from_random(b))
}

/// Parses `--config FILE` plus command-specific options handled by `other`.
pub(crate) fn parse_args(
    args: &[String],
    mut other: impl FnMut(&str, &mut std::slice::Iter<'_, String>) -> Result<bool, String>,
) -> Result<Config, String> {
    let mut config = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--config" || a == "-c" {
            config = Some(value(&mut it, a)?.to_string());
        } else if !other(a, &mut it)? {
            return Err(format!("unknown option {a:?}"));
        }
    }
    Config::load(Path::new(&config.ok_or("--config FILE is required")?))
}

/// Opens the volume the configuration names, through its backend, for a
/// command that uses it once. `any_bus`: `--any-bus` (see
/// [`OpenOptions`]).
pub(crate) fn open_nas(cfg: &Config, any_bus: bool) -> Result<(Arc<dyn Storage>, String), String> {
    cfg.backend.open(OpenOptions { any_bus })
}

pub(crate) fn open_cache(cfg: &Config) -> Result<Arc<dyn Storage>, String> {
    let p = &cfg.cache_path;
    #[cfg(windows)]
    let f = cachedisk_engine::win::open_cache_file(p, cfg.io);
    #[cfg(unix)]
    let f = cachedisk_engine::unix::open_cache_file(p).map(|(f, io)| {
        if let cachedisk_engine::unix::CacheIo::Buffered(why) = io {
            iscsi_target::warn!("the cache {} goes through the page cache ({why})", p.display());
        }
        f
    });
    Ok(Arc::new(f.map_err(|e| format!("cannot open the cache {}: {e}", p.display()))?))
}

pub fn list_disks(args: &[String]) -> Result<(), String> {
    if !args.is_empty() {
        return Err("list-disks takes no options".into());
    }
    #[cfg(windows)]
    {
        use cachedisk_engine::win;
        println!(
            "{:>4}  {:>10}  {:>6}  {:<5}  {:<8}  {:<24}  {:<20}  state",
            "disk", "size", "sector", "bus", "vendor", "product", "serial"
        );
        for d in win::list_disks() {
            let bus = if d.bus_type == win::BUS_TYPE_ISCSI { "iSCSI".to_string() } else { d.bus_type.to_string() };
            let state = match (d.offline, d.read_only) {
                (true, _) => "offline",
                (false, true) => "read-only",
                _ => "online",
            };
            println!(
                "{:>4}  {:>10}  {:>6}  {:<5}  {:<8}  {:<24}  {:<20}  {state}",
                d.number,
                fmt_size(d.size),
                d.sector,
                bus,
                d.vendor,
                d.product,
                d.serial
            );
        }
        Ok(())
    }
    #[cfg(not(windows))]
    Err("list-disks works on Windows only".into())
}

pub fn image_format(args: &[String]) -> Result<(), String> {
    let (mut yes, mut size, mut label, mut discard, mut any_bus) = (false, None, String::new(), true, false);
    let cfg = parse_args(args, |a, it| {
        match a {
            "--yes-destroy-data" => yes = true,
            "--size" => size = Some(parse_size(value(it, a)?)?),
            "--label" => label = value(it, a)?.to_string(),
            "--no-discard" => discard = false,
            "--any-bus" => any_bus = true,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    let _lock = lock::lock_volume(&cfg)?;
    let (nas, desc) = open_nas(&cfg, any_bus)?;
    println!("{}: {desc}", noun_line(&cfg));
    match format::read_image(&*nas) {
        Ok(ImageState::Formatted { header, .. }) => println!(
            "It holds cachedisk volume {} ({:?}, {}). Formatting destroys it.",
            header.image_uuid,
            header.label,
            fmt_size(header.virtual_size)
        ),
        Ok(ImageState::Blank) => println!("Its first sectors are blank."),
        Err(_) => println!("It holds data that is not a cachedisk volume. Formatting destroys it."),
    }
    if !yes {
        return Err("nothing was written; add --yes-destroy-data to format the volume".into());
    }
    if discard {
        // Best effort: a volume that cannot be trimmed is still usable.
        let t = std::time::Instant::now();
        match nas.trim(0, nas.size()) {
            Ok(()) => println!("Trimmed the whole volume in {:.1} s.", t.elapsed().as_secs_f64()),
            Err(e) => println!("Could not trim the volume ({e}); formatting without it."),
        }
    }
    let p = ImageParams { image_uuid: random_uuid()?, virtual_size: size, label, discard: false };
    let h = format_image(&*nas, &p).map_err(|e| format!("format failed: {e}"))?;
    println!("Formatted: volume {} with a {} virtual disk.", h.image_uuid, fmt_size(h.virtual_size));
    Ok(())
}

pub fn image_info(args: &[String]) -> Result<(), String> {
    let mut any_bus = false;
    let cfg = parse_args(args, |a, _| {
        if a == "--any-bus" {
            any_bus = true;
            return Ok(true);
        }
        Ok(false)
    })?;
    let (nas, desc) = open_nas(&cfg, any_bus)?;
    println!("{}: {desc}", noun_line(&cfg));
    match format::read_image(&*nas).map_err(|e| format!("no valid cachedisk header: {e}"))? {
        ImageState::Blank => println!("blank (not formatted)"),
        ImageState::Formatted { header: h, copy } => {
            println!("volume:        {}", h.image_uuid);
            println!("label:         {:?}", h.label);
            println!(
                "virtual disk:  {} ({} bytes), starts at {}",
                fmt_size(h.virtual_size),
                h.virtual_size,
                h.data_offset
            );
            println!("generation:    {} (header copy {})", h.generation, ["A", "B"][copy]);
            println!("last cache:    {}", if h.cache_uuid.is_nil() { "none".into() } else { h.cache_uuid.to_string() });
            println!("dirty:         {}", h.flags & format::IMAGE_DIRTY != 0);
            println!("created:       {}", fmt_time(h.created));
            println!("last attached: {}", fmt_time(h.attached));
        }
    }
    Ok(())
}

/// "N records (SIZE of data)".
fn fmt_pending(p: &PendingLog) -> String {
    format!("{} record(s) ({} of the disk's data)", p.records, fmt_size(p.dirty_bytes))
}

pub fn cache_create(args: &[String]) -> Result<(), String> {
    let (mut size, mut log_size, mut replace, mut discard_unwritten) = (None, None, false, false);
    let cfg = parse_args(args, |a, it| {
        match a {
            "--size" => size = Some(parse_size(value(it, a)?)?),
            "--log-size" => log_size = Some(parse_size(value(it, a)?)?),
            "--replace" => replace = true,
            "--discard-unwritten" => discard_unwritten = true,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    let path = &cfg.cache_path;
    // A disk or partition is used whole.
    #[cfg(unix)]
    let device_size = if cachedisk_engine::unix::is_block_device(path) {
        // A running serve holds it: say so rather than "busy".
        drop(lock::lock_cache(&cfg)?);
        let (f, _) = cachedisk_engine::unix::open_cache_file(path)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        let n = f.size();
        if size.or(cfg.cache_size).is_some_and(|s| s.abs_diff(n) >= 1 << 20) {
            println!("{} is a disk or partition: the cache takes all of it ({}).", path.display(), fmt_size(n));
        }
        Some(n)
    } else {
        None
    };
    #[cfg(not(unix))]
    let device_size: Option<u64> = None;
    let size = device_size.or(size).or(cfg.cache_size).ok_or("set cache_size in the configuration or pass --size")?;
    let size = size / (1 << 20) * (1 << 20);
    if size < 64 << 20 {
        return Err("the cache must be at least 64 MiB".into());
    }
    let log_size = log_size.unwrap_or(cfg.log_size);
    if log_size != 0 {
        if log_size % (1 << 20) != 0 || log_size < format::SUGGESTED_MIN_LOG_SIZE {
            return Err("the write log must be a whole number of MiB, at least 64M (or 0: write-through)".into());
        }
        check_log_room(size, log_size)?;
    }
    if path.exists() {
        if !replace && device_size.is_some() {
            return Err(format!(
                "{} is a disk or partition, and cache-create overwrites all of it; add --replace to confirm",
                path.display()
            ));
        }
        if !replace {
            return Err(format!(
                "{} exists; add --replace to create it again (its cached data is lost)",
                path.display()
            ));
        }
        // Fails while a running cachedisk uses the cache.
        let lock = lock::lock_cache(&cfg)?;
        if let Some((sb, pending)) = open_cache(&cfg).ok().and_then(|ssd| pending_log(&*ssd).ok()) {
            if pending.records > 0 && !discard_unwritten {
                return Err(format!(
                    "the write log of {} holds writes that have not reached the {} yet ({}); run serve until \
                     they are written back (cache-info shows how far it got), or add --discard-unwritten to drop \
                     them",
                    path.display(),
                    cfg.backend.place(),
                    fmt_pending(&pending)
                ));
            }
            if sb.layout.log_size > 0 {
                // The volume may be tied to the old cache's log; then no other
                // cache could attach it.
                let release = || -> Result<_, String> {
                    let _nas_lock = lock::lock_volume(&cfg)?;
                    let (nas, _) = open_nas(&cfg, false)?;
                    release_image(&*nas, Some(&sb)).map_err(|e| e.to_string())
                };
                let released = release();
                match released {
                    Ok(Some(_)) => println!("Released the {} from the old cache.", cfg.backend.noun()),
                    Ok(None) => {}
                    Err(e) => println!(
                        "Could not check whether the {} is tied to the old cache ({e}). If serve refuses the \
                         volume later, run image-release --force.",
                        cfg.backend.noun()
                    ),
                }
            }
            if pending.records > 0 {
                println!("Dropped writes that had not reached the {}: {}.", cfg.backend.place(), fmt_pending(&pending));
            }
        }
        drop(lock);
        if device_size.is_none() {
            std::fs::remove_file(path).map_err(|e| format!("cannot remove {}: {e}", path.display()))?;
        }
    }
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() && device_size.is_none() {
            std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
    }
    #[cfg(windows)]
    {
        let mut next = 0u64;
        let alloc = cachedisk_engine::win::create_cache_file(path, size, &mut |done| {
            if done >= next {
                eprint!("\rzero-filling: {}%   ", done * 100 / size);
                next = done + size / 20;
            }
        })
        .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
        if alloc == cachedisk_engine::win::Allocation::ZeroFilled {
            eprintln!();
        }
        println!("Created {} ({}, {:?}).", path.display(), fmt_size(size), alloc);
    }
    #[cfg(unix)]
    if device_size.is_none() {
        let alloc = cachedisk_engine::unix::create_cache_file(path, size)
            .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
        println!(
            "Created {} ({}, {}).",
            path.display(),
            fmt_size(size),
            match alloc {
                cachedisk_engine::unix::Allocation::Preallocated => "space reserved",
                cachedisk_engine::unix::Allocation::Sparse => "sparse: this file system cannot reserve space",
            }
        );
    }
    let ssd = open_cache(&cfg)?;
    let sb = create_cache_with_log(&*ssd, random_uuid()?, log_size)
        .map_err(|e| format!("cannot initialize the cache: {e}"))?;
    println!(
        "Cache {}: {} slots of 256 KiB ({} of cached data), {}.",
        sb.cache_uuid,
        sb.layout.slots,
        fmt_size(sb.layout.slots * format::LINE_SIZE),
        if log_size == 0 {
            "write-through (no write log)".to_string()
        } else {
            format!("write-back with a {} write log", fmt_size(log_size))
        }
    );
    Ok(())
}

/// `cache-discard`: drops everything a cache holds, including data its
/// write log has not yet written back, and releases the volume from it. For
/// a volume that was rolled back or restored on the NAS, which the cache
/// refuses because its log no longer fits the volume.
pub fn cache_discard(args: &[String]) -> Result<(), String> {
    let mut yes = false;
    let cfg = parse_args(args, |a, _| {
        if a == "--yes" {
            yes = true;
            return Ok(true);
        }
        Ok(false)
    })?;
    let _locks = (lock::lock_volume(&cfg)?, lock::lock_cache(&cfg)?);
    let ssd = open_cache(&cfg)?;
    let (_, pending) = pending_log(&*ssd).map_err(|e| format!("no valid cache: {e}"))?;
    if pending.records > 0 {
        println!(
            "The cache's write log holds writes that have not reached the {}: {}.",
            cfg.backend.place(),
            fmt_pending(&pending)
        );
    } else {
        println!("The cache's write log holds nothing the {} lacks.", cfg.backend.place());
    }
    if !yes {
        return Err("nothing was changed; add --yes to drop the cache's contents (and the data above)".into());
    }
    let (nas, desc) = open_nas(&cfg, false)?;
    println!("{}: {desc}", noun_line(&cfg));
    let r = discard_cache(&*nas, &*ssd, random_uuid()?).map_err(|e| format!("cannot discard the cache: {e}"))?;
    println!(
        "Discarded the cache's contents{}. The next serve starts with an empty cache.",
        if r.released { " and released the volume, which was tied to it" } else { "" }
    );
    Ok(())
}

/// `image-grow`: once the volume is bigger on the NAS, makes the drive as
/// big as the volume allows. What the drive holds stays, and so does its
/// cache (the generation is kept, so it starts warm). Only while nothing
/// serves the drive; its file system is grown afterwards, once it is
/// mounted.
pub fn image_grow(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    let _lock = lock::lock_volume(&cfg)?;
    cfg.backend.resized()?;
    let (nas, desc) = open_nas(&cfg, false)?;
    println!("{}: {desc}", noun_line(&cfg));
    let (header, copy) = match format::read_image(&*nas).map_err(|e| format!("no valid cachedisk header: {e}"))? {
        ImageState::Blank => return Err("the volume is blank (not formatted)".into()),
        ImageState::Formatted { header, copy } => (header, copy),
    };
    let line = format::LINE_SIZE;
    let room = nas.size().saturating_sub(header.data_offset) / line * line;
    if room <= header.virtual_size {
        return Err(format!(
            "the {} ({}) has no room for a bigger drive than the {} it is: make the volume bigger on the {} first",
            cfg.backend.noun(),
            fmt_size(nas.size()),
            fmt_size(header.virtual_size),
            cfg.backend.place()
        ));
    }
    let (grown, _) = format::write_next_image(&*nas, &header, copy, |h| h.virtual_size = room)
        .map_err(|e| format!("cannot write the volume's header: {e}"))?;
    nas.flush().map_err(|e| format!("cannot flush the volume: {e}"))?;
    println!("Grew the drive from {} to {}.", fmt_size(header.virtual_size), fmt_size(grown.virtual_size));
    Ok(())
}

/// `image-release`: unties a volume from the cache whose write log it is
/// marked as depending on, for when that cache is lost.
pub fn image_release(args: &[String]) -> Result<(), String> {
    let (mut force, mut any_bus) = (false, false);
    let cfg = parse_args(args, |a, _| {
        match a {
            "--force" => force = true,
            "--any-bus" => any_bus = true,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    let _lock = lock::lock_volume(&cfg)?;
    let (nas, desc) = open_nas(&cfg, any_bus)?;
    println!("{}: {desc}", noun_line(&cfg));
    match format::read_image(&*nas).map_err(|e| format!("no valid cachedisk header: {e}"))? {
        ImageState::Blank => return Err("the volume is blank (not formatted)".into()),
        ImageState::Formatted { header, .. } if header.flags & format::IMAGE_DIRTY == 0 => {
            println!("The volume is not tied to any cache's write log; nothing to do.");
            return Ok(());
        }
        ImageState::Formatted { header, .. } => println!(
            "The volume is tied to cache {} (generation {}): that cache's write log may hold writes the volume \
             lacks.",
            header.cache_uuid, header.generation
        ),
    }
    if !force {
        return Err("nothing was changed; add --force to release it. Writes only that cache's log holds are lost, \
                    and the file system on the volume may need a repair"
            .into());
    }
    release_image(&*nas, None).map_err(|e| format!("cannot release the volume: {e}"))?;
    println!("Released: any cache may attach the volume; caches that knew it start empty.");
    Ok(())
}

pub fn cache_info(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    let ssd = open_cache(&cfg)?;
    let sb = format::read_superblock(&*ssd).map_err(|e| format!("no valid cache superblock: {e}"))?;
    let l = &sb.layout;
    println!("cache:         {}", sb.cache_uuid);
    println!(
        "state:         {}",
        match sb.state {
            format::STATE_CLEAN => "closed cleanly",
            format::STATE_OPEN => "in use, or the last run did not close it",
            _ => "unknown",
        }
    );
    println!("volume:        {}", if sb.image_uuid.is_nil() { "none yet".into() } else { sb.image_uuid.to_string() });
    println!("slots:         {} of 256 KiB ({})", l.slots, fmt_size(l.slots * format::LINE_SIZE));
    if l.log_size == 0 {
        println!("writes:        write-through (no write log)");
    } else {
        println!("writes:        write-back, {} write log", fmt_size(l.log_size));
        println!(
            "log:           written back up to {} (record {}); {}",
            sb.log_tail,
            sb.log_tail_seq,
            if sb.state == format::STATE_CLEAN {
                format!("{} not yet written back at the last close", fmt_size(sb.log_head - sb.log_tail))
            } else {
                "records after it are replayed at the next start".to_string()
            }
        );
        println!("starts:        {}", sb.boot);
    }
    println!(
        "saved map:     {}",
        if sb.checkpoint_copy == format::NO_CHECKPOINT {
            "none".to_string()
        } else {
            format!("{} lines", sb.checkpoint_entries)
        }
    );
    println!("created:       {}", fmt_time(sb.created));
    println!("last closed:   {}", fmt_time(sb.closed));
    Ok(())
}

pub fn chap_create(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    let path = cfg.chap_secret_file.as_ref().ok_or("set chap_secret_file in the configuration")?;
    if path.exists() {
        println!("{} already exists; keeping it.", path.display());
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
    }
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let mut raw = [0u8; 16];
    iscsi_target::random::fill(&mut raw).map_err(|e| e.to_string())?;
    let secret: String = raw.iter().map(|&b| ALPHABET[b as usize % ALPHABET.len()] as char).collect();
    write_private(path, secret.as_bytes()).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    let who = if cfg!(windows) { "administrators" } else { "its owner" };
    println!("Wrote a new 16-character CHAP secret to {} (only {who} can read it).", path.display());
    Ok(())
}

#[cfg(windows)]
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = cachedisk_engine::win::create_private_file(path)?;
    f.write_all(data)?;
    f.sync_all()
}

#[cfg(unix)]
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    f.write_all(data)?;
    f.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_and_sizes() {
        assert_eq!(fmt_time(0), "never");
        assert_eq!(fmt_time(1_765_324_800), "2025-12-10 00:00:00 UTC");
        assert_eq!(fmt_time(951_782_400 + 3_661), "2000-02-29 01:01:01 UTC");
        assert_eq!(fmt_size(512), "512 bytes");
        assert_eq!(fmt_size(48 << 30), "48.0 GiB");
    }

    #[test]
    fn a_write_log_leaves_room_for_cached_data() {
        const MIB: u64 = 1 << 20;
        const GIB: u64 = 1 << 30;
        // Half of the cache is too much: the cache also holds its map. A
        // 2 GiB cache with a 1 GiB log was refused only once setup had made
        // the drive's partition (the trial on a PC in use, 2026-12-22).
        assert_eq!(
            check_log_room(2 * GIB, GIB).unwrap_err(),
            "a 2.0 GiB cache takes a write log of at most 1022 MiB; one of 1.0 GiB leaves too little room for cached data"
        );
        assert!(check_log_room(2 * GIB, 1022 * MIB).is_ok());
        assert!(check_log_room(2 * GIB, 1023 * MIB).is_err());
        assert!(check_log_room(3 * GIB, GIB).is_ok());
        assert!(check_log_room(2 * GIB, 0).is_ok(), "write-through");
        // The app's write log slider stays at or under these (its tests).
        assert_eq!(largest_log(GIB), Some(510 * MIB));
        assert_eq!(largest_log(2 * GIB), Some(1022 * MIB));
        assert_eq!(largest_log(8 * GIB), Some(4094 * MIB));
        // The biggest log fits, and 1 MiB more does not, at every size.
        for size in [64 * MIB, GIB, 8 * GIB, 17 * GIB, 100 * GIB + 7 * MIB, 3 << 40, 40 << 40] {
            match largest_log(size) {
                Some(most) => {
                    assert!(log_leaves_room(size, most), "{size}: {most}");
                    assert!(check_log_room(size, most).is_ok());
                    assert!(check_log_room(size, most + MIB).is_err(), "{size}: {most}");
                    assert!(most < size / 2 && most > size / 2 - size / 2048 - 8 * MIB, "{size}: {most}");
                }
                None => assert!(check_log_room(size, 64 * MIB).unwrap_err().contains("too small"), "{size}"),
            }
        }
        // cache-create rounds the size down to whole MiB first.
        assert!(check_log_room(2 * GIB + 1000, 1022 * MIB).is_ok());
    }
}
