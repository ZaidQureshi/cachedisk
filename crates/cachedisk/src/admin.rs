use crate::backend::OpenOptions;
use crate::config::Config;
use crate::lock;
use crate::{parse_size, value};
use cachedisk_engine::format::{self, ImageHeader, ImageState};
use cachedisk_engine::{
    create_cache_with_log, discard_cache, format_image, pending_log, release_image, ImageParams, PendingLog, Storage,
    Uuid,
};
use std::path::Path;
use std::sync::Arc;

const MIB: u64 = 1 << 20;

/// Whether a cache of `size` bytes can have a write log of `log_size`; the error names the biggest that
/// fits.
pub(crate) fn check_log_room(size: u64, log_size: u64) -> Result<(), String> {
    let size = size / MIB * MIB;
    if log_size == 0 || log_leaves_room(size, log_size) {
        return Ok(());
    }
    let cache = fmt_size(size);
    Err(match largest_log(size) {
        Some(most) => format!(
            "a {cache} cache takes a write log of at most {} MiB; one of {} leaves too little room for cached data",
            most / MIB,
            fmt_size(log_size)
        ),
        None => format!("a {cache} cache is too small for a write log"),
    })
}

/// Whether the cache still holds as much cached data as the log.
fn log_leaves_room(size: u64, log_size: u64) -> bool {
    format::Layout::compute_with_log(size, log_size).is_some_and(|l| l.slots * format::LINE_SIZE >= log_size)
}

fn largest_log(size: u64) -> Option<u64> {
    let sizes = format::SUGGESTED_MIN_LOG_SIZE / MIB..=size / 2 / MIB;
    sizes.rev().map(|m| m * MIB).find(|&log| log_leaves_room(size, log))
}

pub(crate) fn fmt_size(b: u64) -> String {
    if b < 1024 {
        return format!("{b} bytes");
    }
    let mut v = b as f64 / 1024.0;
    for unit in ["KiB", "MiB", "GiB"] {
        if v < 1024.0 {
            return format!("{v:.1} {unit}");
        }
        v /= 1024.0;
    }
    format!("{v:.1} TiB")
}

fn fmt_time(unix: u64) -> String {
    if unix == 0 {
        return "never".into();
    }
    // Howard Hinnant's civil_from_days: years start in March, in eras of 400 years.
    let z = (unix / 86_400) as i64 + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC", unix / 3600 % 24, unix / 60 % 60, unix % 60)
}

/// What the backend calls the volume, to start a line with: "NAS volume", "Partition".
pub(crate) fn noun_line(cfg: &Config) -> String {
    let mut c = cfg.backend.noun().chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

pub(crate) fn random<const N: usize>() -> Result<[u8; N], String> {
    let mut b = [0; N];
    iscsi_target::random::fill(&mut b).map_err(|e| format!("cannot get random bytes: {e}"))?;
    Ok(b)
}

pub(crate) fn random_uuid() -> Result<Uuid, String> {
    random().map(Uuid::from_random)
}

/// Loads the configuration `--config FILE` names. `other` takes the command's own options, with their
/// values from the iterator, and returns false for those it does not know.
pub(crate) fn parse_args(
    args: &[String],
    mut other: impl FnMut(&str, &mut std::slice::Iter<'_, String>) -> Result<bool, String>,
) -> Result<Config, String> {
    let mut config = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--config" || a == "-c" {
            config = Some(value(&mut it, a)?);
        } else if !other(a, &mut it)? {
            return Err(format!("unknown option {a:?}"));
        }
    }
    Config::load(Path::new(config.ok_or("--config FILE is required")?))
}

/// [`parse_args`] for options without values: whether each of `names` was given.
pub(crate) fn parse_switches<const N: usize>(
    args: &[String],
    names: [&str; N],
) -> Result<(Config, [bool; N]), String> {
    let mut on = [false; N];
    let cfg = parse_args(args, |a, _| {
        let known = names.iter().position(|n| *n == a);
        if let Some(i) = known {
            on[i] = true;
        }
        Ok(known.is_some())
    })?;
    Ok((cfg, on))
}

pub(crate) fn open_nas(cfg: &Config, any_bus: bool) -> Result<(Arc<dyn Storage>, String), String> {
    cfg.backend.open(OpenOptions { any_bus })
}

/// Opens the volume and prints what it is.
pub(crate) fn open_shown(cfg: &Config, any_bus: bool) -> Result<Arc<dyn Storage>, String> {
    let (nas, desc) = open_nas(cfg, any_bus)?;
    println!("{}: {desc}", noun_line(cfg));
    Ok(nas)
}

/// The volume's header and the number of its copy; `None` when the volume is blank.
fn read_header(nas: &dyn Storage) -> Result<Option<(ImageHeader, usize)>, String> {
    match format::read_image(nas).map_err(|e| format!("no valid cachedisk header: {e}"))? {
        ImageState::Blank => Ok(None),
        ImageState::Formatted { header, copy } => Ok(Some((header, copy))),
    }
}

const BLANK: &str = "the volume is blank (not formatted)";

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
            "--label" => label = value(it, a)?.into(),
            "--no-discard" => discard = false,
            "--any-bus" => any_bus = true,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    let _lock = lock::lock_volume(&cfg)?;
    let nas = open_shown(&cfg, any_bus)?;
    match format::read_image(&*nas) {
        Ok(ImageState::Formatted { header: h, .. }) => println!(
            "It holds cachedisk volume {} ({:?}, {}). Formatting destroys it.",
            h.image_uuid,
            h.label,
            fmt_size(h.virtual_size)
        ),
        Ok(ImageState::Blank) => println!("Its first sectors are blank."),
        Err(_) => println!("It holds data that is not a cachedisk volume. Formatting destroys it."),
    }
    if !yes {
        return Err("nothing was written; add --yes-destroy-data to format the volume".into());
    }
    if discard {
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

fn uuid_or(id: Uuid, none: &str) -> String {
    if id.is_nil() {
        none.into()
    } else {
        id.to_string()
    }
}

pub fn image_info(args: &[String]) -> Result<(), String> {
    let (cfg, [any_bus]) = parse_switches(args, ["--any-bus"])?;
    let nas = open_shown(&cfg, any_bus)?;
    let Some((h, copy)) = read_header(&*nas)? else {
        println!("blank (not formatted)");
        return Ok(());
    };
    let size = h.virtual_size;
    println!("volume:        {}", h.image_uuid);
    println!("label:         {:?}", h.label);
    println!("virtual disk:  {} ({size} bytes), starts at {}", fmt_size(size), h.data_offset);
    println!("generation:    {} (header copy {})", h.generation, ["A", "B"][copy]);
    println!("last cache:    {}", uuid_or(h.cache_uuid, "none"));
    println!("dirty:         {}", h.flags & format::IMAGE_DIRTY != 0);
    println!("created:       {}", fmt_time(h.created));
    println!("last attached: {}", fmt_time(h.attached));
    Ok(())
}

fn fmt_pending(p: &PendingLog) -> String {
    format!("{} record(s) ({} of the disk's data)", p.records, fmt_size(p.dirty_bytes))
}

fn create_parent(path: &Path) -> Result<(), String> {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => {
            std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))
        }
        _ => Ok(()),
    }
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
    let shown = path.display();
    let cannot = |what: &str, e: std::io::Error| format!("cannot {what} {shown}: {e}");
    let size = size.or(cfg.cache_size);
    // A disk or partition is used whole.
    #[cfg(unix)]
    let device_size = if cachedisk_engine::unix::is_block_device(path) {
        // Opening it while serve holds it would only say "busy".
        drop(lock::lock_cache(&cfg)?);
        let n = cachedisk_engine::unix::open_cache_file(path).map_err(|e| cannot("open", e))?.0.size();
        if size.is_some_and(|s| s.abs_diff(n) >= MIB) {
            println!("{shown} is a disk or partition: the cache takes all of it ({}).", fmt_size(n));
        }
        Some(n)
    } else {
        None
    };
    #[cfg(not(unix))]
    let device_size: Option<u64> = None;
    let is_device = device_size.is_some();
    let size = device_size.or(size).ok_or("set cache_size in the configuration or pass --size")? / MIB * MIB;
    if size < 64 * MIB {
        return Err("the cache must be at least 64 MiB".into());
    }
    let log_size = log_size.unwrap_or(cfg.log_size);
    if log_size != 0 {
        if log_size % MIB != 0 || log_size < format::SUGGESTED_MIN_LOG_SIZE {
            return Err("the write log must be a whole number of MiB, at least 64M (or 0: write-through)".into());
        }
        check_log_room(size, log_size)?;
    }
    if path.exists() {
        if !replace {
            let why = if is_device {
                "is a disk or partition, and cache-create overwrites all of it; add --replace to confirm"
            } else {
                "exists; add --replace to create it again (its cached data is lost)"
            };
            return Err(format!("{shown} {why}"));
        }
        let lock = lock::lock_cache(&cfg)?;
        give_up_cache(&cfg, discard_unwritten)?;
        drop(lock);
        if !is_device {
            std::fs::remove_file(path).map_err(|e| cannot("remove", e))?;
        }
    }
    if !is_device {
        create_parent(path)?;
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
        .map_err(|e| cannot("create", e))?;
        if alloc == cachedisk_engine::win::Allocation::ZeroFilled {
            eprintln!();
        }
        println!("Created {shown} ({}, {alloc:?}).", fmt_size(size));
    }
    #[cfg(unix)]
    if !is_device {
        use cachedisk_engine::unix::{create_cache_file, Allocation};
        let how = match create_cache_file(path, size).map_err(|e| cannot("create", e))? {
            Allocation::Preallocated => "space reserved",
            Allocation::Sparse => "sparse: this file system cannot reserve space",
        };
        println!("Created {shown} ({}, {how}).", fmt_size(size));
    }
    let ssd = open_cache(&cfg)?;
    let sb = create_cache_with_log(&*ssd, random_uuid()?, log_size)
        .map_err(|e| format!("cannot initialize the cache: {e}"))?;
    let writes = match log_size {
        0 => "write-through (no write log)".into(),
        _ => format!("write-back with a {} write log", fmt_size(log_size)),
    };
    let slots = sb.layout.slots;
    println!(
        "Cache {}: {slots} slots of 256 KiB ({} of cached data), {writes}.",
        sb.cache_uuid,
        fmt_size(slots * format::LINE_SIZE)
    );
    Ok(())
}

/// Refuses to lose what only the old cache's write log holds, unless told to, and unties the volume from
/// that log: no other cache could attach the volume.
fn give_up_cache(cfg: &Config, discard_unwritten: bool) -> Result<(), String> {
    let Some((sb, pending)) = open_cache(cfg).ok().and_then(|ssd| pending_log(&*ssd).ok()) else { return Ok(()) };
    let (noun, place) = (cfg.backend.noun(), cfg.backend.place());
    if pending.records > 0 && !discard_unwritten {
        return Err(format!(
            "the write log of {} holds writes that have not reached the {place} yet ({}); run serve until they are \
             written back (cache-info shows how far it got), or add --discard-unwritten to drop them",
            cfg.cache_path.display(),
            fmt_pending(&pending)
        ));
    }
    if sb.layout.log_size > 0 {
        let release = || {
            let _lock = lock::lock_volume(cfg)?;
            let (nas, _) = open_nas(cfg, false)?;
            release_image(&*nas, Some(&sb)).map_err(|e| e.to_string())
        };
        match release() {
            Ok(Some(_)) => println!("Released the {noun} from the old cache."),
            Ok(None) => {}
            Err(e) => println!(
                "Could not check whether the {noun} is tied to the old cache ({e}). If serve refuses the volume \
                 later, run image-release --force."
            ),
        }
    }
    if pending.records > 0 {
        println!("Dropped writes that had not reached the {place}: {}.", fmt_pending(&pending));
    }
    Ok(())
}

/// For a volume that was rolled back or restored on the NAS: the cache's log no longer fits it.
pub fn cache_discard(args: &[String]) -> Result<(), String> {
    let (cfg, [yes]) = parse_switches(args, ["--yes"])?;
    let _locks = (lock::lock_volume(&cfg)?, lock::lock_cache(&cfg)?);
    let ssd = open_cache(&cfg)?;
    let (_, pending) = pending_log(&*ssd).map_err(|e| format!("no valid cache: {e}"))?;
    let place = cfg.backend.place();
    if pending.records > 0 {
        println!("The cache's write log holds writes that have not reached the {place}: {}.", fmt_pending(&pending));
    } else {
        println!("The cache's write log holds nothing the {place} lacks.");
    }
    if !yes {
        return Err("nothing was changed; add --yes to drop the cache's contents (and the data above)".into());
    }
    let nas = open_shown(&cfg, false)?;
    let r = discard_cache(&*nas, &*ssd, random_uuid()?).map_err(|e| format!("cannot discard the cache: {e}"))?;
    println!(
        "Discarded the cache's contents{}. The next serve starts with an empty cache.",
        if r.released { " and released the volume, which was tied to it" } else { "" }
    );
    Ok(())
}

/// The generation is kept, so the drive's cache starts warm.
pub fn image_grow(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    let _lock = lock::lock_volume(&cfg)?;
    cfg.backend.resized()?;
    let nas = open_shown(&cfg, false)?;
    let (header, copy) = read_header(&*nas)?.ok_or(BLANK)?;
    let line = format::LINE_SIZE;
    let room = nas.size().saturating_sub(header.data_offset) / line * line;
    let old = fmt_size(header.virtual_size);
    if room <= header.virtual_size {
        return Err(format!(
            "the {} ({}) has no room for a bigger drive than the {old} it is: make the volume bigger on the {} first",
            cfg.backend.noun(),
            fmt_size(nas.size()),
            cfg.backend.place()
        ));
    }
    format::write_next_image(&*nas, &header, copy, |h| h.virtual_size = room)
        .map_err(|e| format!("cannot write the volume's header: {e}"))?;
    nas.flush().map_err(|e| format!("cannot flush the volume: {e}"))?;
    println!("Grew the drive from {old} to {}.", fmt_size(room));
    Ok(())
}

/// For a volume tied to the write log of a cache that is lost.
pub fn image_release(args: &[String]) -> Result<(), String> {
    let (cfg, [force, any_bus]) = parse_switches(args, ["--force", "--any-bus"])?;
    let _lock = lock::lock_volume(&cfg)?;
    let nas = open_shown(&cfg, any_bus)?;
    let (header, _) = read_header(&*nas)?.ok_or(BLANK)?;
    if header.flags & format::IMAGE_DIRTY == 0 {
        println!("The volume is not tied to any cache's write log; nothing to do.");
        return Ok(());
    }
    println!(
        "The volume is tied to cache {} (generation {}): that cache's write log may hold writes the volume lacks.",
        header.cache_uuid, header.generation
    );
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
    let clean = sb.state == format::STATE_CLEAN;
    let state = match sb.state {
        format::STATE_CLEAN => "closed cleanly",
        format::STATE_OPEN => "in use, or the last run did not close it",
        _ => "unknown",
    };
    println!("cache:         {}", sb.cache_uuid);
    println!("state:         {state}");
    println!("volume:        {}", uuid_or(sb.image_uuid, "none yet"));
    println!("slots:         {} of 256 KiB ({})", l.slots, fmt_size(l.slots * format::LINE_SIZE));
    if l.log_size == 0 {
        println!("writes:        write-through (no write log)");
    } else {
        let rest = if clean {
            format!("{} not yet written back at the last close", fmt_size(sb.log_head - sb.log_tail))
        } else {
            "records after it are replayed at the next start".into()
        };
        println!("writes:        write-back, {} write log", fmt_size(l.log_size));
        println!("log:           written back up to {} (record {}); {rest}", sb.log_tail, sb.log_tail_seq);
        println!("starts:        {}", sb.boot);
    }
    let map = match sb.checkpoint_copy {
        format::NO_CHECKPOINT => "none".into(),
        _ => format!("{} lines", sb.checkpoint_entries),
    };
    println!("saved map:     {map}");
    println!("created:       {}", fmt_time(sb.created));
    println!("last closed:   {}", fmt_time(sb.closed));
    Ok(())
}

pub fn chap_create(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    let path = cfg.chap_secret_file.as_ref().ok_or("set chap_secret_file in the configuration")?;
    let shown = path.display();
    if path.exists() {
        println!("{shown} already exists; keeping it.");
        return Ok(());
    }
    create_parent(path)?;
    // Without the characters that look alike.
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let mut raw = [0u8; 16];
    iscsi_target::random::fill(&mut raw).map_err(|e| e.to_string())?;
    let secret = raw.map(|b| ALPHABET[b as usize % ALPHABET.len()]);
    write_private(path, &secret).map_err(|e| format!("cannot write {shown}: {e}"))?;
    let who = if cfg!(windows) { "administrators" } else { "its owner" };
    println!("Wrote a new 16-character CHAP secret to {shown} (only {who} can read it).");
    Ok(())
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    #[cfg(windows)]
    let mut f = cachedisk_engine::win::create_private_file(path)?;
    #[cfg(unix)]
    let mut f = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?
    };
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
