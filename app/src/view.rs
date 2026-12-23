//! What a drive's card says, worked out from what cachedisk reports: plain
//! functions, so tests can check the wording without drawing anything.

use crate::model::{DriveInfo, GameShare, Prefetch, Status};

/// Sizes as people read them: `8 TiB`, `1.1 TiB`, `612 GiB`, `310 MiB`.
pub fn size(b: u64) -> String {
    const UNITS: [&str; 6] = ["bytes", "KiB", "MiB", "GiB", "TiB", "PiB"];
    if b < 1024 {
        return format!("{b} bytes");
    }
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    let text = if v < 10.0 { format!("{v:.1}") } else { format!("{v:.0}") };
    format!("{} {}", text.strip_suffix(".0").unwrap_or(&text), UNITS[u])
}

/// A whole percentage of `part` in `whole`, never shown as 100 before it
/// is.
pub fn percent(part: u64, whole: u64) -> u64 {
    if whole == 0 {
        return 0;
    }
    let p = (part as f64 * 100.0 / whole as f64).round() as u64;
    if p == 100 && part < whole {
        99
    } else {
        p.min(100)
    }
}

/// A time left as people say it: `45 s`, `7 min`, `1 h 20 min`.
pub fn duration(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs} s"),
        60..=3599 => format!("{} min", (secs + 30) / 60),
        _ => {
            let m = (secs + 30) / 60;
            match m % 60 {
                0 => format!("{} h", m / 60),
                r => format!("{} h {r} min", m / 60),
            }
        }
    }
}

/// What a drive's prefetch job is doing, for its Manage screen; and how far
/// it got, for its bar (while it runs).
pub fn prefetch_view(p: &Prefetch, place: &str) -> Bar {
    let done = p.done().min(p.total);
    let of = format!("{} of {}", size(done), size(p.total));
    let fraction = p.active().then(|| if p.total == 0 { 1.0 } else { done as f32 / p.total as f32 });
    let mut text = match p.state.as_str() {
        "queued" => format!("{} waits for the prefetch before it", p.label),
        "waiting-for-nas" => format!("Prefetching {}: waiting for the {place}, {of}", p.label),
        "running" if p.rate > 0 => format!(
            "Prefetching {}: {of}, {}/s, about {} left",
            p.label,
            size(p.rate),
            duration(p.total.saturating_sub(done) / p.rate)
        ),
        "running" => format!("Prefetching {}: {of}", p.label),
        "done" => {
            let mut t = format!("{} is on the SSD: {} fetched from the {place}", p.label, size(p.fetched));
            if p.skipped > 0 {
                t += &format!(", {} was there already", size(p.skipped));
            }
            if p.missed > 0 {
                t += &format!("; {} could not be fetched (prefetch it again to retry)", size(p.missed));
            }
            t
        }
        "cancelled" => format!("Prefetch of {} cancelled, {} fetched", p.label, size(p.fetched)),
        _ => {
            // The status file's line says why: `failed: label, ... (why)`.
            let why = p.text.rsplit_once(" (").map(|(_, w)| w.trim_end_matches(')').to_string());
            format!("Prefetch of {} failed{}", p.label, why.map_or(String::new(), |w| format!(": {w}")))
        }
    };
    if p.active() && p.queued > 0 {
        text += &format!(", {} more waiting", p.queued);
    }
    Bar { fraction, text }
}

/// A game's bar: how much of it is on the SSD, once counted.
pub fn game_bar(share: Option<&GameShare>, counting: bool) -> Bar {
    match share {
        Some(s) if s.on_disk > 0 => Bar {
            fraction: Some((s.on_ssd as f64 / s.on_disk as f64) as f32),
            text: format!("{}% on the SSD", percent(s.on_ssd, s.on_disk)),
        },
        // Its blocks could not be found: prefetch reads it instead.
        Some(s) if s.read_files > 0 => Bar { fraction: None, text: "Not known".into() },
        Some(_) => Bar { fraction: Some(1.0), text: "100% on the SSD".into() },
        None if counting => Bar { fraction: None, text: "Counting\u{2026}".into() },
        None => Bar { fraction: None, text: String::new() },
    }
}

/// How a drive is doing, for the colour of its pill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    /// Mounted and well.
    Good,
    /// Not mounted, as asked.
    Off,
    /// Starting, stopping, detaching.
    Busy,
    /// Mounted, but waiting for the NAS.
    Waiting,
    /// Something is wrong.
    Problem,
}

/// A bar: how full, and what it says.
#[derive(Clone, Debug, PartialEq)]
pub struct Bar {
    /// None when it is not known (no bar is drawn, only the text).
    pub fraction: Option<f32>,
    pub text: String,
}

/// Everything a drive's card shows.
#[derive(Clone, Debug, PartialEq)]
pub struct DriveView {
    pub title: String,
    pub pill: String,
    pub health: Health,
    /// What the drive keeps everything on: "NAS volume iqn.…:games at
    /// nas.lan:3260".
    pub source: Option<String>,
    /// How the link to it is: "NAS connected".
    pub nas: Option<String>,
    pub space: Option<Bar>,
    pub cache: Option<Bar>,
    pub reads: Option<String>,
    pub writes: Option<String>,
    pub notes: Vec<String>,
    pub can_mount: bool,
    pub can_unmount: bool,
}

/// `G:` from `G:\`; a folder as it is.
pub fn short_place(at: &str) -> String {
    let b = at.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        at[..2].to_ascii_uppercase()
    } else {
        at.to_string()
    }
}

/// Where a cache file is: its drive letter (`C:`) or its folder.
pub fn cache_place(path: &str) -> String {
    let b = path.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return path[..2].to_ascii_uppercase();
    }
    match path.rsplit_once('/') {
        Some(("", _)) => "/".to_string(),
        Some((dir, _)) => dir.to_string(),
        None => path.to_string(),
    }
}

/// The text after a status file's time stamp (`2026-12-12 10:00:00 UTC: why`).
fn after_time(s: &str) -> &str {
    s.split_once(" UTC: ").map_or(s, |(_, why)| why)
}

/// The first letter in capitals.
fn capital(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or_else(String::new, |f| f.to_uppercase().chain(c).collect())
}

/// What the link line says, from the status file's `nas`, in the words of
/// the drive's backend: the place its volume is on ("NAS", "disk") and what
/// it calls the volume.
fn nas_line(nas: &str, place: &str, noun: &str) -> String {
    let place = capital(place);
    if nas == "up" {
        format!("{place} connected")
    } else if let Some(rest) = nas.strip_prefix("down for ") {
        format!("{place} unreachable for {rest}")
    } else if let Some(rest) = nas.strip_prefix("fenced ") {
        format!("{} fenced {rest}: another computer may be using it", capital(noun))
    } else {
        format!("{place}: {nas}")
    }
}

/// The card for a drive, at `now` (Unix seconds).
pub fn drive_view(d: &DriveInfo, now: u64) -> DriveView {
    let st: Option<&Status> = d.status.as_ref();
    let fresh = st.is_some_and(|s| s.state == "stopped" || s.age(now).is_some_and(|a| a <= 5));
    let live = st.filter(|_| fresh);
    let running = d.service_state == "running";
    let place = d.place();
    let noun = d.volume().map_or_else(|| "NAS volume".to_string(), |(noun, _)| noun);
    let waiting = format!("Waiting for the {place}");

    let (pill, health) = match d.service_state.as_str() {
        "running" => match live.map(|s| s.state.as_str()) {
            Some("serving") => ("Mounted", Health::Good),
            Some("starting") => ("Starting", Health::Busy),
            // "waiting for the NAS volume", "waiting for the disk partition".
            Some(s) if s.starts_with("waiting for the ") => (waiting.as_str(), Health::Waiting),
            Some("detaching") => ("Detaching", Health::Busy),
            Some("stopping" | "stopped") => ("Unmounting", Health::Busy),
            Some(_) => ("Running", Health::Busy),
            None if st.is_none() => ("Running", Health::Good),
            None => ("Not responding", Health::Problem),
        },
        "starting" => ("Starting", Health::Busy),
        "stopping" => ("Unmounting", Health::Busy),
        "stopped" if st.is_some_and(|s| s.error.is_some()) => ("Stopped by an error", Health::Problem),
        "stopped" => ("Unmounted", Health::Off),
        "failed" => ("Failed", Health::Problem),
        _ => ("Unknown", Health::Problem),
    };

    let volume = d.volumes.iter().find(|v| v.size_bytes.is_some()).or(d.volumes.first());
    let mut title = volume.and_then(|v| v.label.clone()).filter(|l| !l.is_empty()).unwrap_or_else(|| d.name.clone());
    if let Some(v) = volume {
        title += &format!(" ({})", short_place(&v.at));
    }

    let space = volume.and_then(|v| {
        let (size, free) = (v.size_bytes?, v.free_bytes?);
        let used = size.saturating_sub(free);
        Some(Bar {
            fraction: Some(if size > 0 { used as f32 / size as f32 } else { 0.0 }),
            text: format!("{} used of {}", self::size(used), self::size(size)),
        })
    });

    // The cache's size as it was set up (the file, write log included);
    // the status file counts only what it can hold besides the write log.
    let holds = st.and_then(|s| s.cache_size);
    let cache_size = d.settings.as_ref().and_then(|s| s.cache_size_bytes).or(holds);
    let cache_path = st.and_then(|s| s.cache_path.clone()).or(d.settings.as_ref().and_then(|s| s.cache_path.clone()));
    let cache = match (cache_size, cache_path) {
        (Some(size), Some(path)) if size > 0 => {
            let place = format!("Cache on {}, {}", cache_place(&path), self::size(size));
            // A drive still running an older cachedisk (until it restarts
            // after an upgrade) does not say how full its cache is.
            Some(match (st.and_then(|s| s.cache_filled), holds) {
                (Some(filled), Some(holds)) if holds > 0 => Bar {
                    fraction: Some(filled as f32 / holds as f32),
                    text: format!("{place}: {}% filled", percent(filled, holds)),
                },
                _ => Bar { fraction: None, text: place },
            })
        }
        _ => None,
    };

    let reads = live.filter(|s| s.state == "serving").and_then(|s| match (s.reads, s.reads_from_ssd) {
        (Some(r), Some(h)) if r > 0 => {
            Some(format!("{}% of reads came from the SSD in the last minute", percent(h, r)))
        }
        (Some(_), Some(_)) => Some("No reads in the last minute".to_string()),
        _ => None,
    });

    let writes = st.and_then(|s| {
        if s.log_size == Some(0) {
            return Some(format!("Writes go straight to the {place}"));
        }
        let unsent = s.log_unsent?;
        Some(if unsent == 0 {
            format!("Everything is on the {place}")
        } else if running && fresh {
            match s.writeback_rate {
                Some(r) if r > 0 => format!("Not yet on the {place}: {}, being sent at {}/s", size(unsent), size(r)),
                _ => format!("Not yet on the {place}: {}, waiting to be sent", size(unsent)),
            }
        } else {
            format!("Not yet on the {place}: {}, sent once the drive is mounted again", size(unsent))
        })
    });

    let mut notes = Vec::new();
    if let Some(e) = st.and_then(|s| s.error.as_ref()) {
        notes.push(format!("Error: {e}"));
    }
    if let Some(why) = st.and_then(|s| {
        let at = s.stop_refused_unix_ms? / 1000;
        (now.saturating_sub(at) <= 300).then_some(s.stop_refused.as_ref()?)
    }) {
        notes.push(format!("Unmount was refused: {}", after_time(why)));
    }
    if st.is_none() {
        if let Some(e) = &d.status_error {
            if e.contains("os error 5") || e.contains("ermission denied") {
                notes.push(
                    "Update $disk to see this drive's details: its status file is for administrators only.".into(),
                );
            } else if running {
                notes.push(format!("No status: {e}"));
            }
        }
    }
    if health == Health::Problem && pill == "Not responding" {
        notes.push("The drive has not reported for a while: $disk may be stuck.".into());
    }
    if d.start_at_boot == Some(false) {
        notes.push("Mount at startup is off".into());
    }

    DriveView {
        title,
        pill: pill.to_string(),
        health,
        source: d.volume().map(|(noun, about)| format!("{} {about}", capital(&noun))),
        nas: live.filter(|_| running).and_then(|s| s.nas.as_deref()).map(|n| nas_line(n, place, &noun)),
        space,
        cache,
        reads,
        writes,
        notes,
        can_mount: matches!(d.service_state.as_str(), "stopped" | "failed"),
        can_unmount: running && !matches!(live.map(|s| s.state.as_str()), Some("stopping" | "detaching")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Settings, Volume};

    #[test]
    fn sizes() {
        assert_eq!(size(512), "512 bytes");
        assert_eq!(size(8 << 40), "8 TiB");
        assert_eq!(size((11 << 40) / 10), "1.1 TiB");
        assert_eq!(size(612 << 30), "612 GiB");
        assert_eq!(size(310 << 20), "310 MiB");
        assert_eq!(size(1_288_490_188), "1.2 GiB");
        assert_eq!(percent(960, 1000), 96);
        assert_eq!(percent(9999, 10000), 99);
        assert_eq!(percent(5, 0), 0);
    }

    fn serving(now: u64) -> DriveInfo {
        DriveInfo {
            name: "games".into(),
            service_state: "running".into(),
            start_at_boot: Some(true),
            status: Some(Status {
                state: "serving".into(),
                nas: Some("up".into()),
                cache_path: Some(r"C:\ProgramData\cachedisk\games-cache.bin".into()),
                cache_size: Some(1 << 40),
                cache_filled: Some(900 << 30),
                log_size: Some(16 << 30),
                log_unsent: Some(1_288_490_188),
                writeback_rate: Some(310 << 20),
                reads: Some(1000),
                reads_from_ssd: Some(960),
                updated_unix: Some(now),
                ..Status::default()
            }),
            volumes: vec![Volume {
                at: r"G:\".into(),
                label: Some("Games".into()),
                file_system: Some("NTFS".into()),
                size_bytes: Some(8 << 40),
                free_bytes: Some((8 << 40) - (11 << 40) / 10),
            }],
            ..DriveInfo::default()
        }
    }

    #[test]
    fn a_mounted_drive() {
        let v = drive_view(&serving(100), 101);
        assert_eq!(v.title, "Games (G:)");
        assert_eq!((v.pill.as_str(), v.health), ("Mounted", Health::Good));
        assert_eq!(v.nas.as_deref(), Some("NAS connected"));
        assert_eq!(v.space.unwrap().text, "1.1 TiB used of 8 TiB");
        assert_eq!(
            v.cache.unwrap(),
            Bar { fraction: Some(900.0 / 1024.0), text: "Cache on C:, 1 TiB: 88% filled".into() }
        );
        assert_eq!(v.reads.as_deref(), Some("96% of reads came from the SSD in the last minute"));
        assert_eq!(v.writes.as_deref(), Some("Not yet on the NAS: 1.2 GiB, being sent at 310 MiB/s"));
        assert!(v.notes.is_empty(), "{:?}", v.notes);
        assert!(v.can_unmount && !v.can_mount);
    }

    #[test]
    fn a_stale_status_file_is_not_trusted() {
        let v = drive_view(&serving(100), 120);
        assert_eq!((v.pill.as_str(), v.health), ("Not responding", Health::Problem));
        assert_eq!(v.nas, None);
        assert_eq!(v.reads, None);
        assert!(v.notes[0].contains("has not reported"));
    }

    #[test]
    fn the_cache_is_as_big_as_it_was_set_up() {
        // 11 GiB with a write log of 1 GiB: the status file says it holds
        // 10 GiB besides the log, half of it filled.
        let mut d = serving(100);
        let st = d.status.as_mut().unwrap();
        (st.cache_size, st.cache_filled) = (Some(10 << 30), Some(5 << 30));
        d.settings =
            Some(Settings { cache_size_bytes: Some(11 << 30), log_size_bytes: Some(1 << 30), ..Settings::default() });
        let v = drive_view(&d, 101);
        assert_eq!(v.cache, Some(Bar { fraction: Some(0.5), text: "Cache on C:, 11 GiB: 50% filled".into() }));
    }

    #[test]
    fn a_drive_on_an_older_cachedisk_shows_no_cache_fill() {
        // Before an upgrade's restart, the running cachedisk writes no
        // cache_filled_bytes: the size comes from the settings, and the
        // card says nothing about how full the cache is.
        let mut d = serving(100);
        let st = d.status.as_mut().unwrap();
        st.cache_filled = None;
        st.cache_size = None;
        d.settings = Some(Settings { cache_size_bytes: Some(1 << 40), ..Settings::default() });
        let v = drive_view(&d, 101);
        assert_eq!(v.cache, Some(Bar { fraction: None, text: "Cache on C:, 1 TiB".into() }));
    }

    #[test]
    fn an_unmounted_drive() {
        let mut d = serving(100);
        d.service_state = "stopped".into();
        d.start_at_boot = Some(false);
        d.volumes.clear();
        let st = d.status.as_mut().unwrap();
        st.state = "stopped".into();
        st.log_unsent = Some(0);
        let v = drive_view(&d, 5000);
        assert_eq!(v.title, "games");
        assert_eq!((v.pill.as_str(), v.health), ("Unmounted", Health::Off));
        assert_eq!(v.writes.as_deref(), Some("Everything is on the NAS"));
        assert_eq!(v.notes, ["Mount at startup is off"]);
        assert!(v.can_mount && !v.can_unmount);
    }

    #[test]
    fn waiting_refused_and_unreadable() {
        let mut d = serving(100);
        let st = d.status.as_mut().unwrap();
        st.state = "waiting for the NAS volume".into();
        st.nas = Some("down for 12 s (timed out)".into());
        st.stop_refused = Some("2026-12-12 10:00:00 UTC: explorer.exe (process 4) has the drive open".into());
        st.stop_refused_unix_ms = Some(90_000);
        st.writeback_rate = Some(0);
        let v = drive_view(&d, 101);
        assert_eq!((v.pill.as_str(), v.health), ("Waiting for the NAS", Health::Waiting));
        assert_eq!(v.nas.as_deref(), Some("NAS unreachable for 12 s (timed out)"));
        assert_eq!(v.writes.as_deref(), Some("Not yet on the NAS: 1.2 GiB, waiting to be sent"));
        assert_eq!(v.notes, ["Unmount was refused: explorer.exe (process 4) has the drive open"]);

        d.status = None;
        d.status_error = Some(r"cannot read C:\x.status: Access is denied. (os error 5)".into());
        let v = drive_view(&d, 101);
        assert_eq!(v.pill, "Running");
        assert!(v.notes[0].starts_with("Update $disk"));
    }

    #[test]
    fn places() {
        assert_eq!(short_place(r"g:\"), "G:");
        assert_eq!(short_place("/mnt/data"), "/mnt/data");
        assert_eq!(cache_place("/var/lib/cachedisk/c.bin"), "/var/lib/cachedisk");
        assert_eq!(cache_place("/c.bin"), "/");
    }
}

#[cfg(test)]
mod prefetch_tests {
    use super::*;

    fn job(state: &str, total: u64, fetched: u64, skipped: u64, rate: u64) -> Prefetch {
        Prefetch {
            job: 3,
            state: state.into(),
            label: "Skyward Raid".into(),
            total,
            fetched,
            skipped,
            rate,
            ..Prefetch::default()
        }
    }

    #[test]
    fn a_prefetch_job_says_how_far_it_got() {
        const GIB: u64 = 1 << 30;
        let b = prefetch_view(&job("running", 100 * GIB, 30 * GIB, 10 * GIB, 300 << 20), "NAS");
        assert_eq!(b.text, "Prefetching Skyward Raid: 40 GiB of 100 GiB, 300 MiB/s, about 3 min left");
        assert_eq!(b.fraction, Some(0.4));
        let mut q = job("queued", GIB, 0, 0, 0);
        q.queued = 2;
        assert_eq!(prefetch_view(&q, "NAS").text, "Skyward Raid waits for the prefetch before it, 2 more waiting");
        let b = prefetch_view(&job("done", 100 * GIB, 90 * GIB, 10 * GIB, 0), "NAS");
        assert_eq!(b.text, "Skyward Raid is on the SSD: 90 GiB fetched from the NAS, 10 GiB was there already");
        assert_eq!(b.fraction, None);
        assert_eq!(
            prefetch_view(&job("cancelled", GIB, 0, 0, 0), "NAS").text,
            "Prefetch of Skyward Raid cancelled, 0 bytes fetched"
        );
        let mut f = job("failed", GIB, 0, 0, 0);
        f.text = "failed: Skyward Raid, 0 bytes fetched, 0 bytes already on the SSD, in 2 s (the NAS failed)".into();
        assert_eq!(prefetch_view(&f, "NAS").text, "Prefetch of Skyward Raid failed: the NAS failed");
        // A drive on a disk of this computer fetches from that disk.
        let b = prefetch_view(&job("done", 100 * GIB, 90 * GIB, 10 * GIB, 0), "disk");
        assert_eq!(b.text, "Skyward Raid is on the SSD: 90 GiB fetched from the disk, 10 GiB was there already");
        let mut w = job("waiting-for-nas", GIB, 0, 0, 0);
        w.label = "Skyward Raid".into();
        assert_eq!(
            prefetch_view(&w, "NBD server").text,
            "Prefetching Skyward Raid: waiting for the NBD server, 0 bytes of 1 GiB"
        );
        assert_eq!(
            (duration(45), duration(420), duration(4_800), duration(7_200)),
            ("45 s".into(), "7 min".into(), "1 h 20 min".into(), "2 h".into())
        );
    }

    #[test]
    fn a_game_shows_its_share_on_the_ssd() {
        let s = |on_disk, on_ssd, read_files| GameShare { on_disk, on_ssd, read_files, ..GameShare::default() };
        assert_eq!(
            game_bar(Some(&s(1000, 415, 0)), false),
            Bar { fraction: Some(0.415), text: "42% on the SSD".into() }
        );
        assert_eq!(game_bar(Some(&s(100_000, 99_999, 0)), false).text, "99% on the SSD");
        assert_eq!(game_bar(Some(&s(0, 0, 4)), false).text, "Not known");
        assert_eq!(game_bar(None, true).text, "Counting\u{2026}");
        assert_eq!(game_bar(None, false).fraction, None);
    }
}
