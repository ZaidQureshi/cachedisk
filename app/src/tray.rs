//! What the tray icon shows, worked out from the drives: the icon's state,
//! the text when the pointer rests on it, the menu's drives, and the
//! notifications. Plain functions, the same on every system: each system's
//! tray only draws them (`tray_windows` on Windows).

pub use crate::icon::Icon;
use crate::model::{DriveInfo, Prefetch, Status};
use crate::view::{self, drive_view, Health};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A drive in the tray's menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayDrive {
    /// The drive's name, for Mount and Unmount.
    pub name: String,
    /// `Games (G:)`, as its card's title.
    pub title: String,
    /// `Mounted`, as its card's pill.
    pub pill: String,
    /// `Mounted, 1.2 GiB on its way to the NAS`.
    pub state: String,
    /// Where the drive is mounted, to open it; None while it is not.
    pub open: Option<String>,
    pub can_mount: bool,
    pub can_unmount: bool,
}

/// Everything the tray shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayView {
    pub icon: Icon,
    /// The text where the pointer rests on the icon: `cachedisk`, then a
    /// line per drive.
    pub tooltip: String,
    pub drives: Vec<TrayDrive>,
}

/// Longest tooltip Windows shows (128 UTF-16 units with the closing NUL).
pub const TOOLTIP_MAX: usize = 127;

/// The tray at `now` (Unix seconds).
pub fn tray_view(drives: &[DriveInfo], now: u64) -> TrayView {
    let mut icon = Icon::Off;
    let mut list = Vec::new();
    for d in drives {
        let v = drive_view(d, now);
        let fresh = fresh_status(d, now);
        let running = fresh.filter(|_| d.service_state == "running");
        let unsent = running.and_then(|s| s.log_unsent).unwrap_or(0);
        // A drive that serves while the NAS is out of reach still says
        // Mounted on its card: the tray says it waits for the NAS.
        let nas = running.and_then(|s| s.nas.as_deref()).unwrap_or("up");
        let this = match v.health {
            Health::Problem => Icon::Problem,
            _ if nas.starts_with("fenced") => Icon::Problem,
            Health::Waiting => Icon::Waiting,
            _ if nas.starts_with("down for") => Icon::Waiting,
            Health::Good | Health::Busy if unsent > 0 => Icon::Sending,
            Health::Good | Health::Busy => Icon::Well,
            Health::Off => Icon::Off,
        };
        icon = icon.max(this);
        let mut state = v.pill.clone();
        match this {
            Icon::Waiting | Icon::Problem => {
                if let Some(nas) = v.nas.as_ref().filter(|n| *n != "NAS connected") {
                    state = format!("{state}, {}", lower_first(nas));
                }
            }
            Icon::Sending => state = format!("{state}, {} on its way to the NAS", view::size(unsent)),
            _ => {}
        }
        if let Some(p) = running.and_then(|s| s.prefetch.as_ref()).filter(|p| p.active()) {
            state = format!("{state}, prefetching {} ({}%)", p.label, prefetch_percent(p));
        }
        let open = (d.service_state == "running" && matches!(v.health, Health::Good | Health::Waiting))
            .then(|| d.volumes.iter().find(|x| x.size_bytes.is_some()).or(d.volumes.first()).map(|x| x.at.clone()))
            .flatten();
        list.push(TrayDrive {
            name: d.name.clone(),
            title: v.title,
            pill: v.pill,
            state,
            open,
            can_mount: v.can_mount,
            can_unmount: v.can_unmount,
        });
    }
    let tooltip = tooltip(&list);
    TrayView { icon, tooltip, drives: list }
}

/// The tray when the drives cannot be listed.
pub fn error_view(error: &str) -> TrayView {
    TrayView {
        icon: Icon::Problem,
        tooltip: clip(&format!("$disk cannot list the drives: {error}"), TOOLTIP_MAX),
        drives: Vec::new(),
    }
}

/// `text` cut to `max` UTF-16 units (what Windows counts), ending in an
/// ellipsis where it was cut.
pub fn clip(text: &str, max: usize) -> String {
    if text.encode_utf16().count() <= max {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        if used + c.len_utf16() > max.saturating_sub(1) {
            break;
        }
        used += c.len_utf16();
        out.push(c);
    }
    out.truncate(out.trim_end().len());
    out.push('\u{2026}');
    out
}

/// `cachedisk`, then `Games (G:): Mounted` per drive, as many whole lines as
/// fit.
fn tooltip(drives: &[TrayDrive]) -> String {
    if drives.is_empty() {
        return "$disk: no drives yet".into();
    }
    let mut text = String::from("$disk");
    for (i, d) in drives.iter().enumerate() {
        let line = format!("\n{}: {}", d.title, d.state);
        let more = drives.len() - i - 1;
        let room = TOOLTIP_MAX - if more > 0 { 16 } else { 0 };
        if text.encode_utf16().count() + line.encode_utf16().count() > room {
            text += &format!("\nand {} more", drives.len() - i);
            break;
        }
        text += &line;
    }
    // A single line too long for the box: cut it.
    while text.encode_utf16().count() > TOOLTIP_MAX {
        text.pop();
    }
    text
}

fn lower_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) if !s.starts_with("NAS") => f.to_lowercase().chain(c).collect(),
        _ => s.to_string(),
    }
}

/// How far a prefetch job got, in whole percent (99 until it is done).
fn prefetch_percent(p: &Prefetch) -> u64 {
    match p.total {
        0 => 0,
        t => (p.done().min(t) * 100 / t).min(99),
    }
}

/// The drive's status, if it is fresh (written in the last 5 s) or says the
/// drive stopped.
fn fresh_status(d: &DriveInfo, now: u64) -> Option<&Status> {
    d.status.as_ref().filter(|s| s.state == "stopped" || s.age(now).is_some_and(|a| a <= 5))
}

/// How long the NAS has been out of reach, from a status file's `nas`
/// (`down for 45 s (timed out)`).
fn nas_down_for(nas: &str) -> Option<u64> {
    nas.strip_prefix("down for ")?.split_once(" s")?.0.parse().ok()
}

/// A notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub title: String,
    pub body: String,
    /// The icon it shows: the tray's, in the state it tells of.
    pub icon: Icon,
}

impl Notice {
    /// Something is wrong (it may make a sound), rather than news.
    pub fn warns(&self) -> bool {
        matches!(self.icon, Icon::Waiting | Icon::Problem)
    }
}

/// After how long without the NAS a drive's tray says so.
pub const NAS_LOST_AFTER_S: u64 = 30;

/// What the tray told already, so that each event is told once.
#[derive(Default)]
pub struct Watch {
    told: BTreeMap<String, Told>,
}

#[derive(Default)]
struct Told {
    nas_lost: bool,
    stopped: bool,
    stuck: bool,
    /// The prefetch job seen under way.
    prefetch: Option<u64>,
}

impl Watch {
    /// The notifications that a new look at the drives brings.
    pub fn look(&mut self, drives: &[DriveInfo], now: u64) -> Vec<Notice> {
        let mut out = Vec::new();
        self.told.retain(|name, _| drives.iter().any(|d| &d.name == name));
        for d in drives {
            let v = drive_view(d, now);
            let told = self.told.entry(d.name.clone()).or_default();
            let running = d.service_state == "running";
            let st = fresh_status(d, now).filter(|_| running);
            let down = st.and_then(|s| s.nas.as_deref()).and_then(nas_down_for);
            let up = st.and_then(|s| s.nas.as_deref()) == Some("up");
            if down.is_some_and(|s| s >= NAS_LOST_AFTER_S) && !told.nas_lost {
                told.nas_lost = true;
                out.push(Notice {
                    title: format!("{} cannot reach the NAS", v.title),
                    body: "Writes, and reads of what the cache holds, go on. Other reads wait until the NAS is \
                           back. $disk keeps trying."
                        .into(),
                    icon: Icon::Waiting,
                });
            } else if told.nas_lost && up {
                told.nas_lost = false;
                let unsent = st.and_then(|s| s.log_unsent).unwrap_or(0);
                out.push(Notice {
                    title: format!("{} reached the NAS again", v.title),
                    body: if unsent > 0 {
                        format!("{} written meanwhile is on its way to the NAS.", view::size(unsent))
                    } else {
                        "Everything works as before.".into()
                    },
                    icon: if unsent > 0 { Icon::Sending } else { Icon::Well },
                });
            } else if !running {
                told.nas_lost = false;
            }
            let stopped = matches!(v.pill.as_str(), "Stopped by an error" | "Failed");
            if stopped && !told.stopped {
                let why = d.status.as_ref().and_then(|s| s.error.clone());
                out.push(Notice {
                    title: format!("{} stopped", v.title),
                    body: why.map_or_else(
                        || "Its service failed. Open $disk to see more.".into(),
                        |e| format!("{}. Open $disk to see more.", e.trim_end_matches('.')),
                    ),
                    icon: Icon::Problem,
                });
            }
            told.stopped = stopped;
            let stuck = v.pill == "Not responding";
            if stuck && !told.stuck {
                out.push(Notice {
                    title: format!("{} is not responding", v.title),
                    body: "It has not reported for a while: $disk may be stuck. Open $disk to see more.".into(),
                    icon: Icon::Problem,
                });
            }
            told.stuck = stuck;
        }
        out
    }

    /// The prefetch jobs seen under way that have ended since: a game or a
    /// folder is on the SSD, or could not all be fetched. News the person
    /// asked for (a cancelled job is not told), so the tray tells it
    /// whether or not it tells of problems.
    pub fn prefetched(&mut self, drives: &[DriveInfo], now: u64) -> Vec<Notice> {
        let mut out = Vec::new();
        for d in drives {
            let told = self.told.entry(d.name.clone()).or_default();
            let running = d.service_state == "running";
            let Some(p) = fresh_status(d, now).filter(|_| running).and_then(|s| s.prefetch.as_ref()) else {
                continue;
            };
            if p.active() {
                told.prefetch = Some(p.job);
                continue;
            }
            if told.prefetch.take() != Some(p.job) {
                continue;
            }
            let title = drive_view(d, now).title;
            match p.state.as_str() {
                "done" if p.missed == 0 => out.push(Notice {
                    title: format!("{} is on the SSD", p.label),
                    body: format!(
                        "{} fetched from the NAS to the cache of {title}{}.",
                        view::size(p.fetched),
                        if p.skipped > 0 {
                            format!("; {} was there already", view::size(p.skipped))
                        } else {
                            String::new()
                        }
                    ),
                    icon: Icon::Well,
                }),
                "done" => out.push(Notice {
                    title: format!("{} is on the SSD, but for {}", p.label, view::size(p.missed)),
                    body: format!(
                        "{} could not be fetched from the NAS to the cache of {title}: prefetch it again to retry.",
                        view::size(p.missed)
                    ),
                    icon: Icon::Waiting,
                }),
                "failed" => out.push(Notice {
                    title: format!("Prefetch of {} failed", p.label),
                    body: match p.text.rsplit_once(" (") {
                        Some((_, why)) => format!("{title}: {}.", why.trim_end_matches(')')),
                        None => "Open $disk to see more.".into(),
                    },
                    icon: Icon::Waiting,
                }),
                _ => {}
            }
        }
        out
    }
}

/// The text `--tray-model` prints: the icon, then a line per drive (name,
/// title, state, what the menu offers), then the tooltip. Tests and the
/// end-to-end test read it.
pub fn model_text(v: &TrayView) -> String {
    let mut out = format!("icon: {}\n", v.icon.word());
    for d in &v.drives {
        let mut offers = Vec::new();
        if let Some(at) = &d.open {
            offers.push(format!("open {at}"));
        }
        if d.can_mount {
            offers.push("mount".into());
        }
        if d.can_unmount {
            offers.push("unmount".into());
        }
        out += &format!("drive: {} | {} | {} | {}\n", d.name, d.title, d.state, offers.join(", "));
    }
    for line in v.tooltip.lines() {
        out += &format!("tooltip: {line}\n");
    }
    out
}

/// A line of the tray's menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    /// A drive's own menu: its title and state, and its lines.
    Submenu {
        label: String,
        state: String,
        items: Vec<Item>,
    },
    /// A line to choose.
    Choice {
        label: String,
        does: Does,
        checked: Option<bool>,
        default: bool,
    },
    /// A line that cannot be chosen.
    Text(String),
    Separator,
}

/// What choosing a line of the menu does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Does {
    /// Opens where a drive is mounted, in the file manager.
    Open(String),
    Mount(String),
    Unmount(String),
    /// Opens the cachedisk window.
    Window,
    /// Notifications about problems on or off.
    Notify(bool),
    /// Starting when this account signs in on or off.
    StartAtSignIn(bool),
    /// Closes the tray; the drives stay mounted.
    Quit,
}

fn choice(label: impl Into<String>, does: Does) -> Item {
    Item::Choice { label: label.into(), does, checked: None, default: false }
}

/// `G:\` as a menu says it: `G:`.
fn place(at: &str) -> &str {
    match at.as_bytes() {
        [_, b':', b'\\'] => &at[..2],
        _ => at,
    }
}

/// The menu: a line per drive, with its own menu (Open, Mount or Unmount),
/// then Open $disk, the two switches and Quit. `busy` has the drives with
/// a mount or unmount on its way, and what to say meanwhile.
pub fn menu(v: &TrayView, s: Settings, start_at_sign_in: bool, busy: &BTreeMap<String, String>) -> Vec<Item> {
    let mut items = Vec::new();
    if v.drives.is_empty() {
        items.push(Item::Text(if v.icon == Icon::Problem { "Cannot list the drives" } else { "No drives yet" }.into()));
    }
    for d in &v.drives {
        let mut lines = Vec::new();
        if let Some(b) = busy.get(&d.name) {
            lines.push(Item::Text(b.clone()));
        } else {
            if d.state != d.pill {
                lines.push(Item::Text(d.state.clone()));
            }
            if let Some(at) = &d.open {
                lines.push(choice(format!("Open {}", place(at)), Does::Open(at.clone())));
            }
            if d.can_unmount {
                lines.push(choice("Unmount", Does::Unmount(d.name.clone())));
            }
            if d.can_mount {
                lines.push(choice("Mount", Does::Mount(d.name.clone())));
            }
            if lines.is_empty() {
                lines.push(Item::Text(d.state.clone()));
            }
        }
        let state = busy.get(&d.name).cloned().unwrap_or_else(|| d.pill.clone());
        items.push(Item::Submenu { label: d.title.clone(), state, items: lines });
    }
    items.push(Item::Separator);
    items.push(Item::Choice { label: "Open $disk".into(), does: Does::Window, checked: None, default: true });
    items.push(Item::Separator);
    items.push(Item::Choice {
        label: "Notify me about problems".into(),
        does: Does::Notify(!s.notify),
        checked: Some(s.notify),
        default: false,
    });
    items.push(Item::Choice {
        label: "Start when I sign in".into(),
        does: Does::StartAtSignIn(!start_at_sign_in),
        checked: Some(start_at_sign_in),
        default: false,
    });
    items.push(Item::Separator);
    items.push(choice("Quit (drives stay mounted)", Does::Quit));
    items
}

/// The menu as text, a line each (a drive's own lines indented), for tests
/// and `--tray --smoke-test`.
pub fn menu_text(items: &[Item]) -> String {
    fn add(out: &mut String, items: &[Item], indent: &str) {
        for i in items {
            match i {
                Item::Submenu { label, state, items } => {
                    *out += &format!("{indent}{label}: {state} >\n");
                    add(out, items, &format!("{indent}    "));
                }
                Item::Choice { label, checked, default, .. } => {
                    let mark = match checked {
                        Some(true) => "[x] ",
                        Some(false) => "[ ] ",
                        None => "",
                    };
                    *out += &format!("{indent}{mark}{label}{}\n", if *default { " (default)" } else { "" });
                }
                Item::Text(t) => *out += &format!("{indent}({t})\n"),
                Item::Separator => *out += &format!("{indent}---\n"),
            }
        }
    }
    let mut out = String::new();
    add(&mut out, items, "");
    out
}

/// What the tray says the first time it runs: where to find it.
pub fn welcome() -> Notice {
    Notice {
        title: "$disk is by the clock".into(),
        body: "Windows may keep its icon under the ^ arrow in the taskbar. Drag it next to the clock to keep your \
               drives in sight."
            .into(),
        icon: Icon::Well,
    }
}

/// The tray's settings for this account: `notify = yes|no` and `welcomed =
/// yes|no` in
/// `cachedisk/app.conf` under the account's settings folder (`%APPDATA%` on
/// Windows, `$XDG_CONFIG_HOME` or `~/.config` on Linux, `~/Library/Application
/// Support` on macOS).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Notify about problems and the NAS coming back.
    pub notify: bool,
    /// The tray has said where it is (once).
    pub welcomed: bool,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings { notify: true, welcomed: false }
    }
}

impl Settings {
    /// The file the settings are in.
    pub fn path() -> Option<PathBuf> {
        let dir = if cfg!(windows) {
            PathBuf::from(std::env::var_os("APPDATA")?)
        } else if cfg!(target_os = "macos") {
            PathBuf::from(std::env::var_os("HOME")?).join("Library/Application Support")
        } else {
            std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")))?
        };
        Some(dir.join("cachedisk").join("app.conf"))
    }

    /// Moves the settings nasdisk (as cachedisk was called up to 0.2) saved,
    /// `nasdisk/app.conf` in the same settings folder, to [`Settings::path`],
    /// unless settings are there already.
    pub fn move_old() {
        let Some(path) = Settings::path() else { return };
        let Some(old) = path.parent().and_then(Path::parent).map(|d| d.join("nasdisk").join("app.conf")) else {
            return;
        };
        if path.exists() || !old.is_file() {
            return;
        }
        if path.parent().is_some_and(|d| std::fs::create_dir_all(d).is_ok()) && std::fs::rename(&old, &path).is_ok() {
            // The folder goes too, unless it holds something else.
            if let Some(dir) = old.parent() {
                let _ = std::fs::remove_dir(dir);
            }
        }
    }

    /// The settings saved, or the defaults.
    pub fn load() -> Settings {
        Settings::path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map_or_else(Settings::default, |t| Settings::parse(&t))
    }

    fn parse(text: &str) -> Settings {
        let mut s = Settings::default();
        for line in text.lines() {
            match line.split_once('=').map(|(k, v)| (k.trim(), v.trim())) {
                Some(("notify", v)) => s.notify = v != "no",
                Some(("welcomed", v)) => s.welcomed = v == "yes",
                _ => {}
            }
        }
        s
    }

    /// Saves the settings.
    pub fn save(self) -> Result<(), String> {
        let path = Settings::path().ok_or("there is no settings folder for this account")?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        let yes = |b: bool| if b { "yes" } else { "no" };
        let text = format!(
            "# The $disk app's settings for this account.\nnotify = {}\nwelcomed = {}\n",
            yes(self.notify),
            yes(self.welcomed)
        );
        std::fs::write(&path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Volume;

    const NOW: u64 = 1_000_000;

    fn drive(name: &str, state: &str, nas: &str, unsent: u64) -> DriveInfo {
        let running = state != "stopped";
        let status = Status {
            state: if running { "serving".into() } else { "stopped".into() },
            nas: running.then(|| nas.to_string()),
            log_size: Some(32 << 30),
            log_unsent: Some(unsent),
            updated_unix: Some(NOW),
            ..Status::default()
        };
        DriveInfo {
            name: name.into(),
            service: format!("cachedisk-{name}"),
            service_state: state.into(),
            status: Some(status),
            volumes: vec![Volume {
                at: format!("{}:\\", name[..1].to_ascii_uppercase()),
                label: Some(format!("{}{}", name[..1].to_ascii_uppercase(), &name[1..])),
                size_bytes: Some(8 << 40),
                free_bytes: Some(7 << 40),
                ..Volume::default()
            }],
            ..DriveInfo::default()
        }
    }

    #[test]
    fn the_icon_shows_the_most_urgent_drive() {
        assert_eq!(tray_view(&[], NOW).icon, Icon::Off);
        let well = drive("games", "running", "up", 0);
        let off = drive("scratch", "stopped", "", 0);
        assert_eq!(tray_view(std::slice::from_ref(&off), NOW).icon, Icon::Off);
        assert_eq!(tray_view(&[well.clone(), off.clone()], NOW).icon, Icon::Well);
        let sending = drive("games", "running", "up", 1 << 30);
        assert_eq!(tray_view(&[sending.clone(), off.clone()], NOW).icon, Icon::Sending);
        let waiting = drive("media", "running", "down for 45 s (timed out)", 0);
        assert_eq!(tray_view(&[sending.clone(), waiting.clone()], NOW).icon, Icon::Waiting);
        let mut failed = drive("old", "stopped", "", 0);
        failed.status.as_mut().unwrap().error = Some("the NAS volume is gone".into());
        assert_eq!(tray_view(&[sending, waiting, failed], NOW).icon, Icon::Problem);
        // A status that stopped being written: not responding.
        let mut stale = drive("games", "running", "up", 0);
        stale.status.as_mut().unwrap().updated_unix = Some(NOW - 60);
        assert_eq!(tray_view(&[stale], NOW).icon, Icon::Problem);
    }

    #[test]
    fn the_menu_and_tooltip_list_each_drive() {
        let v = tray_view(&[drive("games", "running", "up", 1288490188), drive("scratch", "stopped", "", 0)], NOW);
        assert_eq!(
            model_text(&v),
            "icon: sending\n\
             drive: games | Games (G:) | Mounted, 1.2 GiB on its way to the NAS | open G:\\, unmount\n\
             drive: scratch | Scratch (S:) | Unmounted | mount\n\
             tooltip: $disk\n\
             tooltip: Games (G:): Mounted, 1.2 GiB on its way to the NAS\n\
             tooltip: Scratch (S:): Unmounted\n"
        );
        let v = tray_view(&[drive("media", "running", "down for 45 s (timed out)", 0)], NOW);
        assert_eq!(v.drives[0].state, "Mounted, NAS unreachable for 45 s (timed out)");
        assert_eq!(v.drives[0].open.as_deref(), Some("M:\\"));
    }

    #[test]
    fn a_long_tooltip_keeps_whole_lines() {
        let names = ["alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf"];
        let drives: Vec<_> = names.iter().map(|n| drive(n, "running", "up", 5 << 30)).collect();
        let t = tray_view(&drives, NOW).tooltip;
        assert!(t.encode_utf16().count() <= TOOLTIP_MAX, "{t}");
        assert!(t.ends_with(" more"), "{t}");
        assert!(t.lines().all(|l| l == "$disk" || l.contains("on its way") || l.ends_with(" more")), "{t}");
    }

    #[test]
    fn each_event_is_told_once() {
        let mut w = Watch::default();
        let well = drive("games", "running", "up", 0);
        assert!(w.look(std::slice::from_ref(&well), NOW).is_empty());
        // Down for 10 s: not yet.
        assert!(w.look(&[drive("games", "running", "down for 10 s (timed out)", 0)], NOW).is_empty());
        let n = w.look(&[drive("games", "running", "down for 31 s (timed out)", 0)], NOW);
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].title, "Games (G:) cannot reach the NAS");
        // Amber, as the tray: the drive works on, waiting for the NAS.
        assert_eq!(n[0].icon, Icon::Waiting);
        assert!(n[0].warns());
        assert!(w.look(&[drive("games", "running", "down for 90 s (timed out)", 0)], NOW).is_empty());
        let n = w.look(&[drive("games", "running", "up", 3 << 30)], NOW);
        assert_eq!(n[0].title, "Games (G:) reached the NAS again");
        assert_eq!(n[0].body, "3 GiB written meanwhile is on its way to the NAS.");
        assert_eq!(n[0].icon, Icon::Sending);
        assert!(!n[0].warns());
        assert!(w.look(std::slice::from_ref(&well), NOW).is_empty());
        // Stopped by an error, once.
        let mut failed = drive("games", "stopped", "", 0);
        failed.status.as_mut().unwrap().error = Some("the NAS volume is gone.".into());
        let n = w.look(&[failed.clone()], NOW);
        assert_eq!(n[0].title, "Games (G:) stopped");
        assert_eq!(n[0].body, "the NAS volume is gone. Open $disk to see more.");
        assert_eq!(n[0].icon, Icon::Problem);
        assert!(w.look(&[failed], NOW).is_empty());
        // Not responding, once.
        let mut stale = well.clone();
        stale.status.as_mut().unwrap().updated_unix = Some(NOW - 60);
        let n = w.look(&[stale.clone()], NOW);
        assert_eq!((n[0].title.as_str(), n[0].icon), ("Games (G:) is not responding", Icon::Problem));
        assert!(w.look(&[stale], NOW).is_empty());
        assert!(w.look(&[well], NOW).is_empty());
    }

    #[test]
    fn the_menu_offers_what_each_drive_can_do() {
        let v = tray_view(&[drive("games", "running", "up", 1288490188), drive("scratch", "stopped", "", 0)], NOW);
        let on = Settings::default();
        assert_eq!(
            menu_text(&menu(&v, on, true, &BTreeMap::new())),
            "Games (G:): Mounted >\n\
             \x20   (Mounted, 1.2 GiB on its way to the NAS)\n\
             \x20   Open G:\n\
             \x20   Unmount\n\
             Scratch (S:): Unmounted >\n\
             \x20   Mount\n\
             ---\n\
             Open $disk (default)\n\
             ---\n\
             [x] Notify me about problems\n\
             [x] Start when I sign in\n\
             ---\n\
             Quit (drives stay mounted)\n"
        );
        // While a mount is on its way, the drive says so and offers nothing.
        let busy = BTreeMap::from([("scratch".to_string(), "Mounting\u{2026}".to_string())]);
        let off = Settings { notify: false, ..on };
        let m = menu(&v, off, false, &busy);
        assert!(
            menu_text(&m).contains("Scratch (S:): Mounting\u{2026} >\n    (Mounting\u{2026})\n---"),
            "{}",
            menu_text(&m)
        );
        assert!(m.contains(&Item::Choice {
            label: "Notify me about problems".into(),
            does: Does::Notify(true),
            checked: Some(false),
            default: false
        }));
        assert!(m
            .iter()
            .any(|i| matches!(i, Item::Choice { does: Does::StartAtSignIn(true), checked: Some(false), .. })));
        assert!(m.iter().any(|i| matches!(i, Item::Submenu { items, .. } if items.contains(&choice("Unmount", Does::Unmount("games".into()))))));
        // No drives, or none listed.
        assert!(menu_text(&menu(&tray_view(&[], NOW), on, true, &busy)).starts_with("(No drives yet)\n---\n"));
        let e = error_view("cannot run cachedisk.exe: not found");
        assert_eq!(e.icon, Icon::Problem);
        assert_eq!(e.tooltip, "$disk cannot list the drives: cannot run cachedisk.exe: not found");
        assert!(menu_text(&menu(&e, on, true, &busy)).starts_with("(Cannot list the drives)\n"));
    }

    #[test]
    fn long_texts_are_cut_with_an_ellipsis() {
        assert_eq!(clip("short", 10), "short");
        assert_eq!(clip("exactly 10", 10), "exactly 10");
        assert_eq!(clip("a bit too long", 10), "a bit too\u{2026}");
        assert_eq!(clip("one two three", 8), "one two\u{2026}");
        // Windows counts UTF-16 units: an emoji takes two.
        let t = clip("\u{1F600}\u{1F600}\u{1F600}", 5);
        assert!(t.encode_utf16().count() <= 5, "{t}");
        assert_eq!(t, "\u{1F600}\u{1F600}\u{2026}");
        assert!(welcome().title.encode_utf16().count() <= 48);
        assert!(welcome().body.encode_utf16().count() <= 200);
    }

    #[test]
    fn settings_read_back() {
        let on = Settings { notify: true, welcomed: false };
        assert_eq!(Settings::parse(""), on);
        assert_eq!(Settings::parse("# x\nnotify = no\n"), Settings { notify: false, ..on });
        assert_eq!(Settings::parse("notify=yes\nwelcomed = yes"), Settings { welcomed: true, ..on });
        assert_eq!(nas_down_for("down for 45 s (timed out)"), Some(45));
        assert_eq!(nas_down_for("up"), None);
    }

    fn prefetching(state: &str, fetched: u64, skipped: u64, missed: u64) -> DriveInfo {
        let mut d = drive("games", "running", "up", 0);
        d.status.as_mut().unwrap().prefetch = Some(Prefetch {
            job: 7,
            state: state.into(),
            label: "Skyward Raid".into(),
            total: 100 << 30,
            fetched,
            skipped,
            missed,
            rate: 280 << 20,
            text: format!("{state}: Skyward Raid"),
            ..Prefetch::default()
        });
        d
    }

    #[test]
    fn a_prefetch_under_way_shows_in_the_tooltip() {
        let v = tray_view(&[prefetching("running", 30 << 30, 10 << 30, 0)], NOW);
        assert_eq!(v.drives[0].state, "Mounted, prefetching Skyward Raid (40%)");
        assert_eq!(v.tooltip, "$disk\nGames (G:): Mounted, prefetching Skyward Raid (40%)");
        assert_eq!(v.icon, Icon::Well);
        // 99% until it is done; nothing once it is.
        let v = tray_view(&[prefetching("running", (100 << 30) - (1 << 20), 0, 0)], NOW);
        assert_eq!(v.drives[0].state, "Mounted, prefetching Skyward Raid (99%)");
        assert_eq!(tray_view(&[prefetching("done", 90 << 30, 10 << 30, 0)], NOW).drives[0].state, "Mounted");
    }

    #[test]
    fn a_prefetch_that_ends_is_told_once() {
        let mut w = Watch::default();
        // Done before the tray saw it under way: an old job, not told.
        assert!(w.prefetched(&[prefetching("done", 90 << 30, 10 << 30, 0)], NOW).is_empty());
        assert!(w.prefetched(&[prefetching("running", 1 << 30, 0, 0)], NOW).is_empty());
        let n = w.prefetched(&[prefetching("done", 90 << 30, 10 << 30, 0)], NOW);
        assert_eq!(
            n,
            [Notice {
                title: "Skyward Raid is on the SSD".into(),
                body: "90 GiB fetched from the NAS to the cache of Games (G:); 10 GiB was there already.".into(),
                icon: Icon::Well,
            }]
        );
        assert!(!n[0].warns());
        assert!(w.prefetched(&[prefetching("done", 90 << 30, 10 << 30, 0)], NOW).is_empty());
        // Some could not be fetched.
        w.prefetched(&[prefetching("running", 1 << 30, 0, 0)], NOW);
        let n = w.prefetched(&[prefetching("done", 90 << 30, 9 << 30, 1 << 30)], NOW);
        assert_eq!(n[0].title, "Skyward Raid is on the SSD, but for 1 GiB");
        assert!(n[0].warns());
        // Failed: why; cancelled: nothing.
        w.prefetched(&[prefetching("queued", 0, 0, 0)], NOW);
        let mut failed = prefetching("failed", 0, 0, 0);
        failed.status.as_mut().unwrap().prefetch.as_mut().unwrap().text =
            "failed: Skyward Raid, 0 bytes fetched, in 2 s (the NAS failed)".into();
        let n = w.prefetched(&[failed], NOW);
        assert_eq!(
            (n[0].title.as_str(), n[0].body.as_str()),
            ("Prefetch of Skyward Raid failed", "Games (G:): the NAS failed.")
        );
        w.prefetched(&[prefetching("running", 0, 0, 0)], NOW);
        assert!(w.prefetched(&[prefetching("cancelled", 0, 0, 0)], NOW).is_empty());
        // What a Windows notification holds.
        assert!(n[0].title.encode_utf16().count() <= 63 && n[0].body.encode_utf16().count() <= 255);
    }
}
