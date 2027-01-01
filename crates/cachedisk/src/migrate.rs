//! `cachedisk migrate`: moves the drives set up while cachedisk was called
//! nasdisk (up to 0.2) to cachedisk's names, and takes the old program
//! away.
//!
//! For each drive set up then:
//!
//! - its service becomes cachedisk's: `nasdisk-NAME` becomes
//!   `cachedisk-NAME` on Windows, with the old one's start type and
//!   permissions (an account that could mount the drive still can);
//!   `nasdisk-NAME.service` becomes `cachedisk-NAME.service` on Linux, with
//!   its mount unit, its udev rule, and whether each starts at boot;
//!   `org.nasdisk.NAME` becomes `io.github.zaidqureshi.cachedisk.NAME` on
//!   macOS;
//! - the folders named nasdisk that hold its settings, secrets, status, log
//!   or cache, where setup and the guides put them (`%ProgramData%\nasdisk`
//!   and `X:\nasdisk`; `/etc/nasdisk` and `/var/lib/nasdisk`;
//!   `/Library/Application Support/nasdisk`), are renamed cachedisk, so even
//!   a large cache moves at once, and the settings' paths follow;
//! - `names = nasdisk` goes into its settings: the drive keeps the names
//!   other systems know it by (its iSCSI names, its disk's serial number and
//!   vendor), so Windows sees the same disk with the same letter, and the
//!   NAS lets the same initiator in.
//!
//! The drives that run are stopped first, which is refused while a program
//! has one open (as `cachedisk stop` is), and their new services mount them
//! again. If a step fails, what was done is undone in reverse and the old
//! services start again: everything is as it was. Once every drive runs
//! under its new service, the old services go, then the old program (on
//! Windows with its Start menu entry and its entry under Installed apps;
//! the app is installed again if it was there).
//!
//! Without `--yes` it only says what it would do. The app runs it with
//! `--pipe NAME`, after asking.

use crate::backend;
use crate::config::Config;
use crate::drives::Installed;
#[cfg(windows)]
use crate::install::{old_install, remove_old_install, OldInstall};
use crate::setup::{finish, no_keys, read_request, step};
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};

const KEEP_NAMES: &str = "names = nasdisk  # set up before the rename: keeps the names other systems know it by";

/// `cachedisk migrate [--yes] [--pipe NAME]`; without either it only says what it would do. The app gives
/// `--pipe` once the user has said yes, and sends an empty request.
pub fn migrate(args: &[String]) -> Result<(), String> {
    let (yes, rest): (Vec<String>, Vec<String>) = args.iter().cloned().partition(|a| a == "--yes");
    let act = !args.is_empty();
    let text = if rest.is_empty() { String::new() } else { read_request(&rest, false)?.no_names()? };
    if !yes.is_empty() {
        crate::relay::start();
    }
    finish(no_keys(&text).and_then(|()| run(act)))
}

/// The drives that nasdisk set up, in order. Needs no admin rights.
pub(crate) fn old_drive_names() -> Vec<String> {
    let mut names: Vec<String> = os::find_installed().unwrap_or_default().into_iter().map(|i| i.name).collect();
    names.sort();
    names
}

/// A drive that nasdisk set up.
struct Old {
    name: String,
    service: String,
    running: bool,
    at_boot: bool,
    /// The settings file, where the service has it.
    config: PathBuf,
    #[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
    extra: os::Extra,
}

struct Drive {
    old: Old,
    /// The settings file: where it is, which is its new place if an earlier run failed after moving it, and
    /// where it will be.
    conf_now: PathBuf,
    conf_new: PathBuf,
    cfg_now: Config,
    cfg_new: Config,
    text_now: String,
    text_new: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum How {
    /// Renamed.
    Whole,
    /// The new folder is there: these move into it, and the old one goes.
    Entries(Vec<OsString>),
    /// An earlier run moved it.
    Done,
}

/// How a folder moves.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Move {
    from: PathBuf,
    to: PathBuf,
    how: How,
}

struct Plan {
    drives: Vec<Drive>,
    moves: Vec<Move>,
    /// The folders named nasdisk that stay, and why.
    kept: Vec<String>,
    leftovers: OldInstall,
}

fn run(act: bool) -> Result<String, String> {
    step("Looking for what nasdisk set up");
    let plan = plan(find()?, old_install())?;
    if plan.drives.is_empty() && plan.leftovers.is_empty() {
        return Ok("nothing that nasdisk set up is left on this computer".into());
    }
    plan.print();
    if !act {
        return Ok("nothing has changed yet: cachedisk migrate --yes does what is listed above".into());
    }
    execute(plan)
}

fn find() -> Result<Vec<Old>, String> {
    let old = |i: Installed| {
        let (running, extra) = os::look(&i);
        let config = i.config.ok_or_else(|| format!("the {} {} names no configuration file", os::NOUN, i.service))?;
        Ok(Old { running, extra, at_boot: i.at_boot.unwrap_or(true), name: i.name, service: i.service, config })
    };
    os::find_installed()?.into_iter().map(old).collect()
}

/// Compares names as the file system does.
fn same_name(a: Component, b: Component) -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        a.as_os_str().to_string_lossy().to_lowercase() == b.as_os_str().to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

/// `path` without `base` in front.
fn under(path: &Path, base: &Path) -> Option<PathBuf> {
    let mut rest = path.components();
    base.components().all(|b| rest.next().is_some_and(|p| same_name(p, b))).then(|| rest.as_path().into())
}

fn same_path(a: &Path, b: &Path) -> bool {
    under(a, b).is_some_and(|rest| rest.as_os_str().is_empty())
}

/// Whether it is `D:\`.
fn is_drive_root(p: &Path) -> bool {
    let c: Vec<Component> = p.components().collect();
    cfg!(windows) && matches!(c[..], [Component::Prefix(_), Component::RootDir])
}

/// The folder named nasdisk that `path` is in, if it is where setup or the guides put one: in one of `roots`, or
/// at the top of a drive on Windows. Others (a copy of the source code, say) are not cachedisk's to move.
fn old_folder(path: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    let nasdisk = Component::Normal("nasdisk".as_ref());
    let moves = |folder: &&Path| {
        folder.components().next_back().is_some_and(|n| same_name(n, nasdisk))
            && folder.parent().is_some_and(|p| is_drive_root(p) || roots.iter().any(|r| same_path(r, p)))
    };
    path.ancestors().skip(1).find(moves).map(Path::to_path_buf)
}

/// `path` once `folder`, which it is in, is called cachedisk.
fn renamed(path: &Path, folder: &Path) -> Option<PathBuf> {
    let rest = under(path, folder)?;
    let to = folder.with_file_name("cachedisk");
    Some(if rest.as_os_str().is_empty() { to } else { to.join(rest) })
}

/// Where `path` is after the moves; `None` if none of them moves it.
fn moved(path: &Path, moves: &[Move]) -> Option<PathBuf> {
    moves.iter().find_map(|m| renamed(path, &m.from))
}

/// Every path that a drive's settings name.
fn paths_of(c: &Config) -> Vec<PathBuf> {
    let mut out = vec![c.cache_path.clone(), c.status_path.clone(), c.log_path.clone()];
    out.extend(c.chap_secret_file.clone());
    out.extend(c.backend.paths());
    out
}

fn is_path_key(key: &str) -> bool {
    ["cache_path", "chap_secret_file", "status_path", "log_path"].contains(&key)
        || backend::setting(key).is_some_and(|(_, s)| s.path)
}

/// The settings' text after the moves. Without a `names` line it gets one that keeps the drive's names, below
/// `name`. Everything else stays, comments and line ends too.
fn rewrite(text: &str, moves: &[Move]) -> String {
    let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::new();
    let (mut has_names, mut after_name) = (false, None);
    for line in text.lines() {
        let mut line = line.to_string();
        let setting = line.split('#').next().unwrap_or("");
        let (key, value) = setting.split_once('=').unwrap_or_default();
        let (key, path) = (key.trim().to_string(), value.trim());
        let to = if is_path_key(&key) { moved(Path::new(path), moves) } else { None };
        if let Some(to) = to {
            let start = setting.len() - value.trim_start().len();
            let end = start + path.len();
            line.replace_range(start..end, &to.display().to_string());
        }
        out += &line;
        out += nl;
        has_names |= key == "names";
        if key == "name" {
            after_name = Some(out.len());
        }
    }
    if !has_names {
        out.insert_str(after_name.unwrap_or(out.len()), &format!("{KEEP_NAMES}{nl}"));
    }
    out
}

/// Whether a folder can be renamed: it is not a mount point or a link.
fn movable(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let parent = dir.parent().and_then(|p| fs::metadata(p).ok());
        fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && parent.is_some_and(|p| p.dev() == m.dev()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = dir;
        false
    }
}

/// How each folder moves, and what is said of those that stay.
fn moves_for(folders: &[PathBuf]) -> Result<(Vec<Move>, Vec<String>), String> {
    let (mut moves, mut kept) = (Vec::new(), Vec::new());
    for from in folders {
        let to = from.with_file_name("cachedisk");
        let how = match (from.exists(), to.exists()) {
            (false, true) => How::Done,
            (false, false) => continue,
            (true, _) if !movable(from) => {
                kept.push(format!("{} stays where it is (it is a mount point or a link)", from.display()));
                continue;
            }
            (true, false) => How::Whole,
            (true, true) => {
                let entries = fs::read_dir(from).map_err(|e| format!("cannot read {}: {e}", from.display()))?;
                let mut names: Vec<OsString> = entries.flatten().map(|e| e.file_name()).collect();
                names.sort();
                if let Some(n) = names.iter().find(|n| to.join(n).exists()) {
                    return Err(format!(
                        "both {} and {} hold {}: move or delete one of them first",
                        from.display(),
                        to.display(),
                        n.to_string_lossy()
                    ));
                }
                How::Entries(names)
            }
        };
        moves.push(Move { from: from.clone(), to, how });
    }
    Ok((moves, kept))
}

/// Decides everything, and checks it, before anything changes.
fn plan(old: Vec<Old>, leftovers: OldInstall) -> Result<Plan, String> {
    let roots = os::roots();
    let mut found = Vec::new();
    let mut folders: Vec<PathBuf> = Vec::new();
    for o in old {
        // An earlier run that failed may have moved the settings already.
        let new = old_folder(&o.config, &roots).and_then(|f| renamed(&o.config, &f));
        let conf = new.filter(|n| !o.config.exists() && n.exists()).unwrap_or_else(|| o.config.clone());
        let text = fs::read_to_string(&conf).map_err(|e| {
            format!(
                "cannot read {}, the settings of {}: {e} (if that drive is gone, remove its service first)",
                conf.display(),
                o.service
            )
        })?;
        let cfg = Config::parse(&text, &conf).map_err(|e| format!("{}: {e}", conf.display()))?;
        for path in [o.config.clone(), conf.clone()].into_iter().chain(paths_of(&cfg)) {
            if let Some(f) = old_folder(&path, &roots).filter(|f| !folders.iter().any(|g| same_path(g, f))) {
                folders.push(f);
            }
        }
        found.push((o, conf, text, cfg));
    }
    let (moves, kept) = moves_for(&folders)?;
    let mut drives = Vec::new();
    for (old, conf_now, text_now, cfg_now) in found {
        let after = |p: &Path| moved(p, &moves).unwrap_or_else(|| p.into());
        let conf_new = after(&conf_now);
        let text_new = rewrite(&text_now, &moves);
        let cfg_new = Config::parse(&text_new, &conf_new)
            .map_err(|e| format!("the new settings of {} would not work: {e}", old.name))?;
        for (a, b) in paths_of(&cfg_now).into_iter().zip(paths_of(&cfg_new)) {
            let want = after(&a);
            if !same_path(&want, &b) {
                return Err(format!(
                    "cannot change the paths in {}: {} would become {}, not {}",
                    conf_now.display(),
                    a.display(),
                    b.display(),
                    want.display()
                ));
            }
        }
        if cfg_new.name != old.name {
            return Err(format!("{} names the drive {}, not {}", conf_now.display(), cfg_new.name, old.name));
        }
        check_new(&old, &cfg_new, &conf_new)?;
        drives.push(Drive { old, conf_now, conf_new, cfg_now, cfg_new, text_now, text_new });
    }
    Ok(Plan { drives, moves, kept, leftovers })
}

/// Fails if another drive has the new service. One with these settings is left from a run that failed:
/// installing updates it.
fn check_new(old: &Old, cfg: &Config, conf: &Path) -> Result<(), String> {
    let new = os::new_service(cfg);
    let same = |i: &Installed| i.service == new || cfg!(windows) && i.service.eq_ignore_ascii_case(&new);
    match os::new_installed()?.into_iter().find(same) {
        Some(i) if !i.config.as_deref().is_some_and(|c| same_path(c, conf)) => {
            Err(format!("there is a cachedisk drive called {} already, besides {}", cfg.name, old.service))
        }
        _ => Ok(()),
    }
}

impl Plan {
    fn print(&self) {
        if !self.drives.is_empty() {
            println!("Drives set up by nasdisk:");
            for d in &self.drives {
                println!(
                    "  {}: {} ({}{}), settings {}",
                    d.old.name,
                    d.old.service,
                    if d.old.running { "running" } else { "stopped" },
                    if d.old.at_boot { ", starts with the computer" } else { "" },
                    d.conf_now.display()
                );
            }
        }
        println!("What migrate does:");
        let running: Vec<&str> = self.drives.iter().filter(|d| d.old.running).map(|d| d.old.name.as_str()).collect();
        if !running.is_empty() {
            println!(
                "  - stops {} (refused while a program has a drive open: close what uses it first)",
                running.join(", ")
            );
        }
        for m in &self.moves {
            let what = match m.how {
                How::Done => continue,
                How::Entries(_) => "what is in ",
                How::Whole => "",
            };
            println!("  - moves {what}{} to {}", m.from.display(), m.to.display());
        }
        for k in &self.kept {
            println!("  - leaves {k}");
        }
        for d in self.drives.iter().filter(|d| d.text_new != d.text_now) {
            let named = d.cfg_now.names == crate::names::Names::Nasdisk && !d.text_now.contains("names");
            println!(
                "  - changes the paths in {}{}",
                d.conf_new.display(),
                if named {
                    ", with names = nasdisk: the drive keeps its iSCSI names and its disk's identity"
                } else {
                    ""
                }
            );
        }
        for d in &self.drives {
            println!(
                "  - installs {}{} in place of {}",
                os::new_service(&d.cfg_new),
                if d.old.running { ", which mounts the drive again," } else { "" },
                d.old.service
            );
        }
        for l in self.leftovers.describe() {
            println!("  - {l}");
        }
        if !self.drives.is_empty() {
            println!("If a step fails, what was done is undone and the drives run as before.");
        }
    }
}

/// How to undo a step; the numbers count the plan's drives and moves.
enum Undo {
    Restart(usize),
    Move(usize),
    /// A settings file and its old text.
    Text(PathBuf, String),
    /// A unit file that was removed, its text, and the unit to enable again.
    #[cfg(target_os = "linux")]
    Restore(PathBuf, String, Option<String>),
    Installed(usize),
}

fn execute(plan: Plan) -> Result<String, String> {
    let mut undo = Vec::new();
    if let Err(e) = steps(&plan, &mut undo) {
        if undo.is_empty() {
            return Err(e);
        }
        // Not a step: the app shows the last one as the one that failed.
        println!("Undoing what was done.");
        let e = e.trim_end_matches('.');
        return Err(match undo_all(&plan, undo) {
            0 => format!("{e} (everything is as it was before)"),
            n => format!("{e}; {n} of the steps that undo it failed, as said above"),
        });
    }
    let names: Vec<&str> = plan.drives.iter().map(|d| d.old.name.as_str()).collect();
    let mut done = match &plan.drives[..] {
        [] => "nothing that nasdisk set up is left".to_string(),
        [d] => format!("the drive {} runs as {}", d.old.name, os::new_service(&d.cfg_new)),
        _ => format!("the drives {} run as cachedisk's services", names.join(", ")),
    };
    // From here on nothing is undone; what fails is added to the outcome.
    for d in &plan.drives {
        step(&format!("Removing {}", d.old.service));
        if let Err(e) = os::remove_old(d) {
            done += &format!("; {} is still there ({e}); remove it by hand", d.old.service);
        }
    }
    if !plan.leftovers.is_empty() {
        for note in remove_old_install(&plan.leftovers) {
            done += &format!("; {note}");
        }
    }
    Ok(done)
}

/// Runs a service command on the new settings.
fn command(name: &str, d: &Drive, more: &[&str]) -> Result<(), String> {
    let conf = d.conf_new.display().to_string();
    let args = [&[name, "-c", &conf], more].concat();
    os::command(&args.into_iter().map(String::from).collect::<Vec<_>>())
}

fn steps(plan: &Plan, undo: &mut Vec<Undo>) -> Result<(), String> {
    for (i, d) in plan.drives.iter().enumerate().filter(|(_, d)| d.old.running) {
        step(&format!("Stopping {} ({})", d.old.name, d.old.service));
        // Before the step: a drive that is only half stopped has to start again too.
        undo.push(Undo::Restart(i));
        os::stop(d)?;
    }
    for (i, m) in plan.moves.iter().enumerate().filter(|(_, m)| m.how != How::Done) {
        step(&format!("Moving {} to {}", m.from.display(), m.to.display()));
        #[cfg(target_os = "macos")]
        let excluded = os::excluded(&m.from);
        move_folder(m)?;
        undo.push(Undo::Move(i));
        #[cfg(target_os = "macos")]
        if excluded {
            os::exclude_moved(m);
        }
    }
    for d in plan.drives.iter().filter(|d| d.text_new != d.text_now) {
        step(&format!("Changing the paths in {}", d.conf_new.display()));
        write_in_place(&d.conf_new, &d.text_new)?;
        undo.push(Undo::Text(d.conf_new.clone(), d.text_now.clone()));
    }
    for (i, d) in plan.drives.iter().enumerate() {
        step(&format!("Installing {}", os::new_service(&d.cfg_new)));
        #[cfg(target_os = "linux")]
        os::make_room(d, undo)?;
        undo.push(Undo::Installed(i));
        os::install_new(d)?;
    }
    // The end-to-end tests see with it that a failure leaves everything as it was.
    if std::env::var_os("CACHEDISK_MIGRATE_FAIL").is_some_and(|v| v == "start") {
        return Err("stopped before starting the new services, as CACHEDISK_MIGRATE_FAIL=start asks".into());
    }
    for d in plan.drives.iter().filter(|d| d.old.running) {
        step(&format!("Starting {} and mounting the drive", os::new_service(&d.cfg_new)));
        command("start", d, &[])?;
    }
    Ok(())
}

/// Returns how many could not be undone.
fn undo_all(plan: &Plan, undo: Vec<Undo>) -> usize {
    let mut failed = 0;
    for u in undo.into_iter().rev() {
        let r = match u {
            Undo::Installed(i) => command("uninstall", &plan.drives[i], &[]),
            Undo::Text(path, text) => write_in_place(&path, &text),
            #[cfg(target_os = "linux")]
            Undo::Restore(path, text, enable) => os::restore(&path, &text, enable.as_deref()),
            Undo::Move(i) => unmove_folder(&plan.moves[i]),
            Undo::Restart(i) => os::restart_old(&plan.drives[i]),
        };
        if let Err(e) = r {
            println!("Could not undo a step: {e}");
            failed += 1;
        }
    }
    failed
}

/// Writes over a file that is there, so that it keeps its permissions: on Windows, an account that may mount the
/// drive may read its settings.
fn write_in_place(path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write as _;
    let write = || {
        let mut f = fs::OpenOptions::new().write(true).truncate(true).open(path)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()
    };
    write().map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// On Windows tries for five seconds, as a virus scanner or the search indexer may have a file open for a moment.
fn rename(from: &Path, to: &Path) -> Result<(), String> {
    let mut tries = if cfg!(windows) { 20 } else { 1 };
    let e = loop {
        tries -= 1;
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if tries == 0 => break e,
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(250)),
        }
    };
    let hint = if cfg!(windows) && from.is_dir() {
        " (a program has a file in it open: close the windows and programs that show it, such as File Explorer \
         or an editor)"
    } else {
        ""
    };
    Err(format!("cannot move {} to {}: {e}{hint}", from.display(), to.display()))
}

/// Moves all of it or, if it fails, nothing.
fn move_folder(m: &Move) -> Result<(), String> {
    let names = match &m.how {
        How::Done => return Ok(()),
        How::Whole => return rename(&m.from, &m.to),
        How::Entries(names) => names,
    };
    for (i, n) in names.iter().enumerate() {
        rename(&m.from.join(n), &m.to.join(n)).inspect_err(|_| {
            for n in names[..i].iter().rev() {
                let _ = fs::rename(m.to.join(n), m.from.join(n));
            }
        })?;
    }
    let _ = fs::remove_dir(&m.from);
    Ok(())
}

fn unmove_folder(m: &Move) -> Result<(), String> {
    match &m.how {
        How::Done => Ok(()),
        How::Whole => rename(&m.to, &m.from),
        How::Entries(names) => {
            let _ = fs::create_dir(&m.from);
            names.iter().try_for_each(|n| rename(&m.to.join(n), &m.from.join(n)))
        }
    }
}

/// The program that nasdisk's `service install` copied, and on Linux the one that its packages installed.
#[cfg(not(windows))]
struct OldInstall {
    copied: Option<PathBuf>,
    packaged: Option<PathBuf>,
}

#[cfg(not(windows))]
impl OldInstall {
    fn is_empty(&self) -> bool {
        self.copied.is_none() && self.packaged.is_none()
    }

    fn describe(&self) -> Vec<String> {
        let copied = self.copied.iter().map(|p| format!("deletes {}, the old program", p.display()));
        let packaged = self.packaged.iter().map(|p| {
            format!("leaves {}: the nasdisk package installed it, and removing that package removes it", p.display())
        });
        copied.chain(packaged).collect()
    }
}

#[cfg(not(windows))]
fn old_install() -> OldInstall {
    let there = |on: bool, path: &str| Some(PathBuf::from(path)).filter(|p| on && p.exists());
    OldInstall {
        copied: there(cfg!(any(target_os = "linux", target_os = "macos")), "/usr/local/bin/nasdisk"),
        packaged: there(cfg!(target_os = "linux"), "/usr/bin/nasdisk"),
    }
}

/// Returns what is left to say.
#[cfg(not(windows))]
fn remove_old_install(old: &OldInstall) -> Vec<String> {
    let mut notes = Vec::new();
    if let Some(p) = &old.copied {
        step(&format!("Deleting {}", p.display()));
        if let Err(e) = fs::remove_file(p) {
            notes.push(format!("cannot delete {}: {e}", p.display()));
        }
    }
    if old.packaged.is_some() {
        let how = "apt remove nasdisk, dnf remove nasdisk or pacman -R nasdisk";
        notes.push(format!("remove the nasdisk package now ({how})"));
    }
    notes
}

/// What differs by system. `look` tells whether an old drive runs, and what else its new service needs.
#[cfg(windows)]
mod os {
    use super::*;
    use crate::service;
    pub(super) use crate::service::{command, installed as new_installed, service_name as new_service};
    use std::time::Duration;

    pub const NOUN: &str = "service";

    /// The old service's permissions, in SDDL.
    pub struct Extra(Option<String>);

    /// Where a folder named nasdisk moves, besides the top of a drive.
    pub fn roots() -> Vec<PathBuf> {
        vec![std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into()).into()]
    }

    pub fn find_installed() -> Result<Vec<Installed>, String> {
        service::installed_as("nasdisk-")
    }

    pub fn look(i: &Installed) -> (bool, Extra) {
        (i.state != "stopped", Extra(service::permissions(&i.service).ok()))
    }

    pub fn stop(d: &Drive) -> Result<(), String> {
        service::stop_by_name(&d.old.service, &d.cfg_now.status_path)?.unwrap_or(Ok(()))
    }

    pub fn restart_old(d: &Drive) -> Result<(), String> {
        service::start_by_name(&d.old.service, Duration::from_secs(120))?;
        println!("Started {} again.", d.old.service);
        Ok(())
    }

    pub fn install_new(d: &Drive) -> Result<(), String> {
        super::command("install", d, &[])?;
        let new = new_service(&d.cfg_new);
        if !d.old.at_boot {
            service::set_start_at_boot(&new, false)?;
        }
        // So that an account that could mount the drive still can.
        if let Some(dacl) = &d.old.extra.0 {
            service::set_permissions(&new, dacl)?;
        }
        Ok(())
    }

    pub fn remove_old(d: &Drive) -> Result<(), String> {
        service::delete_by_name(&d.old.service)
    }
}

#[cfg(target_os = "linux")]
mod os {
    use super::*;
    use crate::systemd::{self, systemctl, OldMount};
    pub(super) use crate::systemd::{command, old_installed as find_installed, unit_name as new_service};

    pub const NOUN: &str = "unit";

    pub struct Extra {
        mounts: Vec<OldMount>,
        /// The udev rule and the device's drop-in.
        files: Vec<PathBuf>,
    }

    /// Where a folder named nasdisk moves.
    pub fn roots() -> Vec<PathBuf> {
        ["/etc", "/var/lib", "/var/cache", "/var/log", "/opt", "/srv", "/usr/local/etc", "/usr/local/var"]
            .map(PathBuf::from)
            .into()
    }

    pub fn look(i: &Installed) -> (bool, Extra) {
        let mounts = systemd::old_mounts(&i.service);
        let running = matches!(i.state, "running" | "starting") || mounts.iter().any(|m| m.active);
        (running, Extra { files: systemd::old_files(&i.name), mounts })
    }

    pub fn new_installed() -> Result<Vec<Installed>, String> {
        crate::rootfiles::must_be_root()?;
        systemd::installed()
    }

    pub fn stop(d: &Drive) -> Result<(), String> {
        for m in d.old.extra.mounts.iter().filter(|m| m.active) {
            systemctl(&["stop", &m.unit]).map_err(|e| {
                format!("cannot unmount the drive {} at {} ({e}); close what uses it", d.old.name, m.at.display())
            })?;
            println!("Unmounted {} ({}).", m.at.display(), m.unit);
        }
        if crate::serve::stop_and_wait(&d.cfg_now)? {
            println!("Stopped {}.", d.old.service);
        }
        Ok(())
    }

    pub fn restart_old(d: &Drive) -> Result<(), String> {
        systemctl(&["daemon-reload"])?;
        let mounts = d.old.extra.mounts.iter().filter(|m| m.active).map(|m| m.unit.as_str());
        let units: Vec<&str> = [d.old.service.as_str()].into_iter().chain(mounts).collect();
        systemctl(&[&["start", "--no-block"], &units[..]].concat())?;
        println!("Started {} again.", units.join(" and "));
        Ok(())
    }

    /// Removes the old mount units: the new one is named after the mount point too.
    pub fn make_room(d: &Drive, undo: &mut Vec<Undo>) -> Result<(), String> {
        for m in &d.old.extra.mounts {
            let path = systemd::unit_path(&m.unit);
            let text = fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            if m.enabled {
                disable(&m.unit)?;
            }
            fs::remove_file(&path).map_err(|e| format!("cannot remove {}: {e}", path.display()))?;
            undo.push(Undo::Restore(path, text, m.enabled.then(|| m.unit.clone())));
        }
        Ok(())
    }

    pub fn restore(path: &Path, text: &str, enable: Option<&str>) -> Result<(), String> {
        crate::rootfiles::write_atomic(path, text.as_bytes(), 0o644)?;
        systemctl(&["daemon-reload"])?;
        enable.map_or(Ok(()), |unit| systemctl(&["enable", "--quiet", unit]))
    }

    fn disable(unit: &str) -> Result<(), String> {
        systemctl(&["disable", "--quiet", unit])
    }

    pub fn install_new(d: &Drive) -> Result<(), String> {
        // A cachedisk drive is mounted in one place only: where the first of the old units mounted it.
        let mount = d.old.extra.mounts.first();
        let at = mount.map(|m| m.at.display().to_string());
        let more = mount.zip(at.as_deref()).map(|(m, at)| ["--mount", at, "--mount-options", &m.options]);
        super::command("install", d, more.as_ref().map_or(&[], |m| m))?;
        if !d.old.at_boot {
            disable(&new_service(&d.cfg_new))?;
        }
        mount.filter(|m| !m.enabled).map_or(Ok(()), |m| disable(&m.unit))
    }

    pub fn remove_old(d: &Drive) -> Result<(), String> {
        let _ = disable(&d.old.service);
        let unit = systemd::unit_path(&d.old.service);
        fs::remove_file(&unit).map_err(|e| format!("cannot remove {}: {e}", unit.display()))?;
        for f in &d.old.extra.files {
            let _ = fs::remove_file(f);
            // The drop-in's folder, unless another file is in it.
            if f.extension().is_some_and(|e| e == "conf") {
                let _ = f.parent().map(fs::remove_dir);
            }
        }
        systemctl(&["daemon-reload"])?;
        let _ = systemctl(&["reset-failed", &d.old.service]);
        systemd::reload_udev();
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod os {
    use super::*;
    use crate::launchd;
    pub(super) use crate::launchd::{command, label as new_service, old_installed as find_installed};
    use std::process::Command;

    pub const NOUN: &str = "daemon";

    pub struct Extra;

    /// Where a folder named nasdisk moves.
    pub fn roots() -> Vec<PathBuf> {
        [
            "/etc",
            "/private/etc",
            "/Library/Application Support",
            "/usr/local/etc",
            "/usr/local/var",
            "/var/db",
            "/private/var/db",
        ]
        .map(PathBuf::from)
        .into()
    }

    pub fn look(i: &Installed) -> (bool, Extra) {
        (i.state == "running", Extra)
    }

    pub fn new_installed() -> Result<Vec<Installed>, String> {
        crate::rootfiles::must_be_root()?;
        launchd::installed()
    }

    pub fn stop(d: &Drive) -> Result<(), String> {
        if crate::serve::stop_and_wait(&d.cfg_now)? {
            println!("Stopped {}.", d.old.service);
        }
        Ok(())
    }

    pub fn restart_old(d: &Drive) -> Result<(), String> {
        launchd::start_label(&d.old.service)?;
        println!("Started {} again.", d.old.service);
        Ok(())
    }

    /// Whether Time Machine leaves the folder out, which it does by its path if `tmutil addexclusion -p` said so.
    pub fn excluded(p: &Path) -> bool {
        let out = Command::new("/usr/bin/tmutil").arg("isexcluded").arg(p).output();
        out.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("[Excluded]"))
    }

    /// Has Time Machine leave the new folder out, as it did the old one.
    pub fn exclude_moved(m: &Move) {
        if excluded(&m.to) {
            return;
        }
        let tm = |what: &str, p: &Path| Command::new("/usr/bin/tmutil").args([what, "-p"]).arg(p).status();
        if tm("addexclusion", &m.to).is_ok_and(|s| s.success()) {
            let _ = tm("removeexclusion", &m.from);
            println!("Time Machine leaves {} out, as it did {}.", m.to.display(), m.from.display());
        } else {
            println!("Keep {} out of Time Machine: sudo tmutil addexclusion -p {:?}", m.to.display(), m.to);
        }
    }

    pub fn install_new(d: &Drive) -> Result<(), String> {
        super::command("install", d, &[])?;
        if !d.old.at_boot {
            launchd::disable_label(&new_service(&d.cfg_new))?;
        }
        Ok(())
    }

    pub fn remove_old(d: &Drive) -> Result<(), String> {
        launchd::remove_label(&d.old.service)
    }
}

/// Elsewhere there are no services, so no drives either.
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod os {
    use super::*;

    pub const NOUN: &str = "service";

    pub struct Extra;

    pub fn roots() -> Vec<PathBuf> {
        Vec::new()
    }
    pub fn find_installed() -> Result<Vec<Installed>, String> {
        Ok(Vec::new())
    }
    pub fn new_installed() -> Result<Vec<Installed>, String> {
        Ok(Vec::new())
    }
    pub fn look(_: &Installed) -> (bool, Extra) {
        (false, Extra)
    }
    pub fn new_service(cfg: &Config) -> String {
        cfg.name.clone()
    }
    pub fn command(_: &[String]) -> Result<(), String> {
        Ok(())
    }
    pub fn stop(_: &Drive) -> Result<(), String> {
        Ok(())
    }
    pub fn restart_old(_: &Drive) -> Result<(), String> {
        Ok(())
    }
    pub fn install_new(_: &Drive) -> Result<(), String> {
        Ok(())
    }
    pub fn remove_old(_: &Drive) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(r"C:\ProgramData")
        } else {
            PathBuf::from("/etc")
        }
    }

    fn whole(from: &Path) -> Move {
        Move { from: from.to_path_buf(), to: from.with_file_name("cachedisk"), how: How::Whole }
    }

    #[test]
    fn only_nasdisk_folders_where_setup_puts_them_move() {
        let roots = [root()];
        let conf = root().join("nasdisk").join("games.conf");
        assert_eq!(old_folder(&conf, &roots), Some(root().join("nasdisk")));
        let deeper = root().join("nasdisk").join("sub").join("games.conf");
        assert_eq!(old_folder(&deeper, &roots), Some(root().join("nasdisk")));
        // A folder called nasdisk elsewhere (a copy of the source code) stays.
        let elsewhere = root().join("src").join("nasdisk").join("games.conf");
        assert_eq!(old_folder(&elsewhere, &roots), None);
        assert_eq!(old_folder(&root().join("nasdisk-trial").join("a.conf"), &roots), None);
        assert_eq!(old_folder(&root().join("nasdisk"), &roots), None, "the folder itself is not in itself");
        if cfg!(windows) {
            // A cache on another drive: X:\nasdisk.
            assert_eq!(
                old_folder(Path::new(r"D:\nasdisk\games-cache.bin"), &roots),
                Some(PathBuf::from(r"D:\nasdisk"))
            );
            assert_eq!(
                old_folder(Path::new(r"D:\NasDisk\games-cache.bin"), &roots),
                Some(PathBuf::from(r"D:\NasDisk"))
            );
            assert_eq!(
                old_folder(Path::new(r"c:\programdata\NASDISK\x.conf"), &roots),
                Some(PathBuf::from(r"c:\programdata\NASDISK"))
            );
        } else {
            assert_eq!(old_folder(Path::new("/nasdisk/games-cache.bin"), &roots), None);
        }
    }

    #[test]
    fn paths_follow_their_folder() {
        let from = root().join("nasdisk");
        let moves = [whole(&from)];
        assert_eq!(moved(&from.join("games.conf"), &moves), Some(root().join("cachedisk").join("games.conf")));
        assert_eq!(moved(&from, &moves), Some(root().join("cachedisk")));
        assert_eq!(moved(&root().join("other").join("games.conf"), &moves), None);
        assert_eq!(moved(Path::new("games-cache.bin"), &moves), None, "relative paths follow the settings");
        assert_eq!(moved(&root().join("nasdisk2").join("x"), &moves), None);
    }

    #[test]
    fn settings_get_new_paths_and_keep_their_names() {
        let (etc, lib) = if cfg!(windows) {
            (PathBuf::from(r"C:\ProgramData\nasdisk"), PathBuf::from(r"D:\nasdisk"))
        } else {
            (PathBuf::from("/etc/nasdisk"), PathBuf::from("/var/lib/nasdisk"))
        };
        let moves = [whole(&etc), whole(&lib)];
        let text = format!(
            "# Written by nasdisk setup.\nname = games\nnas_serial = abc\ncache_path = {}\nchap_secret_file =   {}   # \
             the loopback secret\nstatus_path = games.status\nlisten = 127.0.0.1:3261\n",
            lib.join("games-cache.bin").display(),
            etc.join("games-chap.txt").display(),
        );
        let new = rewrite(&text, &moves);
        let want = format!(
            "# Written by nasdisk setup.\nname = games\n{KEEP_NAMES}\nnas_serial = abc\ncache_path = {}\n\
             chap_secret_file =   {}   # the loopback secret\nstatus_path = games.status\nlisten = 127.0.0.1:3261\n",
            lib.with_file_name("cachedisk").join("games-cache.bin").display(),
            etc.with_file_name("cachedisk").join("games-chap.txt").display(),
        );
        assert_eq!(new, want);
        // Run again (an earlier run changed them): nothing more changes.
        assert_eq!(rewrite(&new, &moves), new);
        // The drive keeps nasdisk's names.
        let conf = etc.with_file_name("cachedisk").join("games.conf");
        let c = Config::parse(&new, &conf).unwrap();
        assert_eq!(c.names, crate::names::Names::Nasdisk);
        assert_eq!(c.iqn, "iqn.2026-12.local.nasdisk:games");
        assert_eq!(c.status_path, etc.with_file_name("cachedisk").join("games.status"));
        // Windows' line ends stay; a file without a name gets the line at
        // the end; one that says its names keeps them.
        assert_eq!(rewrite("nas_serial = a\r\n", &moves), format!("nas_serial = a\r\n{KEEP_NAMES}\r\n"));
        assert_eq!(rewrite("names = cachedisk\n", &moves), "names = cachedisk\n");
    }

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cachedisk-migrate-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn folders_move_whole_or_into_one_that_is_there() {
        let d = temp("moves");
        let a = d.join("a").join("nasdisk");
        fs::create_dir_all(&a).unwrap();
        fs::write(a.join("x.conf"), "x").unwrap();
        // Not there yet: renamed.
        let (moves, kept) = moves_for(std::slice::from_ref(&a)).unwrap();
        assert!(kept.is_empty());
        assert_eq!(moves, [Move { from: a.clone(), to: d.join("a").join("cachedisk"), how: How::Whole }]);
        move_folder(&moves[0]).unwrap();
        assert!(!a.exists() && d.join("a").join("cachedisk").join("x.conf").exists());
        // Moved by an earlier run.
        assert_eq!(moves_for(std::slice::from_ref(&a)).unwrap().0[0].how, How::Done);
        unmove_folder(&moves[0]).unwrap();
        assert!(a.join("x.conf").exists());

        // The new folder is there: what the old one holds moves into it,
        // and a name in both is refused before anything moves.
        let b = d.join("b").join("nasdisk");
        let b_new = d.join("b").join("cachedisk");
        fs::create_dir_all(&b).unwrap();
        fs::create_dir_all(&b_new).unwrap();
        fs::write(b.join("old.conf"), "old").unwrap();
        fs::write(b_new.join("new.conf"), "new").unwrap();
        let (moves, _) = moves_for(std::slice::from_ref(&b)).unwrap();
        assert_eq!(moves[0].how, How::Entries(vec!["old.conf".into()]));
        move_folder(&moves[0]).unwrap();
        assert!(!b.exists() && b_new.join("old.conf").exists() && b_new.join("new.conf").exists());
        unmove_folder(&moves[0]).unwrap();
        assert!(b.join("old.conf").exists() && !b_new.join("old.conf").exists());
        fs::write(b_new.join("old.conf"), "clash").unwrap();
        let e = moves_for(std::slice::from_ref(&b)).unwrap_err();
        assert!(e.contains("hold old.conf"), "{e}");
        // Neither there: nothing to move.
        assert!(moves_for(&[d.join("c").join("nasdisk")]).unwrap().0.is_empty());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_plan_moves_the_folders_and_checks_the_new_settings() {
        let d = temp("plan");
        let etc = d.join("nasdisk");
        fs::create_dir_all(&etc).unwrap();
        let conf = etc.join("games.conf");
        let cache = etc.join("games-cache.bin");
        fs::write(&cache, b"").unwrap();
        fs::write(&conf, format!("name = games\nnas_serial = abc\ncache_path = {}\n", cache.display())).unwrap();
        let folders = [old_folder(&conf, std::slice::from_ref(&d)).unwrap()];
        let (moves, _) = moves_for(&folders).unwrap();
        let text = fs::read_to_string(&conf).unwrap();
        let new = rewrite(&text, &moves);
        let new_conf = moved(&conf, &moves).unwrap();
        let c = Config::parse(&new, &new_conf).unwrap();
        assert_eq!(c.cache_path, d.join("cachedisk").join("games-cache.bin"));
        assert_eq!(c.status_path, d.join("cachedisk").join("games.status"));
        assert_eq!(c.name, "games");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn settings_are_written_over_in_place() {
        let d = temp("write");
        let f = d.join("x.conf");
        fs::write(&f, "a long first text\n").unwrap();
        write_in_place(&f, "short\n").unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), "short\n");
        assert!(write_in_place(&d.join("missing.conf"), "x").is_err(), "only files that are there");
        let _ = fs::remove_dir_all(&d);
    }
}
