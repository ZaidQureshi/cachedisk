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
use crate::setup::{finish, no_keys, read_request, step};
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};
#[cfg(windows)]
use std::time::Duration;

/// The settings that hold paths, besides the backends' own (those with
/// [`backend::Setting::path`]).
const PATH_KEYS: [&str; 4] = ["cache_path", "chap_secret_file", "status_path", "log_path"];

/// Whether the setting `key` holds a path.
fn is_path_key(key: &str) -> bool {
    PATH_KEYS.contains(&key) || backend::setting(key).is_some_and(|(_, s)| s.path)
}

/// The line that keeps a drive's names.
const KEEP_NAMES: &str = "names = nasdisk  # set up before the rename: keeps the names other systems know it by";

/// Whether the file system ignores case in names (Windows, macOS).
const CASELESS: bool = cfg!(any(windows, target_os = "macos"));

/// `cachedisk migrate [--yes] [--pipe NAME]`.
pub fn migrate(args: &[String]) -> Result<(), String> {
    let yes = args.iter().any(|a| a == "--yes");
    let rest: Vec<String> = args.iter().filter(|a| *a != "--yes").cloned().collect();
    // With --pipe the app sends an empty request, once the user has said yes.
    let piped = !rest.is_empty();
    let text = if piped { read_request(&rest, false)?.no_names()? } else { String::new() };
    if yes {
        // As read_request does: nobody reading what it prints does not stop it.
        crate::relay::start();
    }
    finish(no_keys(&text).and_then(|()| run(yes || piped)))
}

/// The names of the drives set up while cachedisk was called nasdisk, for
/// `cachedisk drives`, which says how to move them. Needs no
/// administrator rights.
pub(crate) fn old_drive_names() -> Vec<String> {
    let mut names: Vec<String> = os::find_installed().unwrap_or_default().into_iter().map(|i| i.name).collect();
    names.sort();
    names
}

/// A drive set up while cachedisk was called nasdisk, as its service has
/// it.
pub(crate) struct Old {
    pub name: String,
    /// Its service: `nasdisk-NAME`, `nasdisk-NAME.service`, `org.nasdisk.NAME`.
    pub service: String,
    pub running: bool,
    pub at_boot: bool,
    /// Its settings, as the service's command line names them.
    pub config: PathBuf,
    #[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
    pub extra: os::Extra,
}

/// What happens to a drive.
struct Drive {
    old: Old,
    /// Where its settings are now (an earlier run that failed may have
    /// moved them already), and where they will be.
    conf_now: PathBuf,
    conf_new: PathBuf,
    cfg_now: Config,
    cfg_new: Config,
    text_now: String,
    text_new: String,
}

/// How a folder moves.
#[derive(Clone, Debug, PartialEq, Eq)]
enum How {
    /// Renamed.
    Whole,
    /// The new folder is there already: what the old one holds moves into
    /// it, then the old one goes.
    Entries(Vec<OsString>),
    /// An earlier run moved it.
    Done,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Move {
    from: PathBuf,
    to: PathBuf,
    how: How,
}

struct Plan {
    drives: Vec<Drive>,
    moves: Vec<Move>,
    /// Folders named nasdisk that stay, and why.
    kept: Vec<String>,
    leftovers: os::Leftovers,
}

fn run(act: bool) -> Result<String, String> {
    step("Looking for what nasdisk set up");
    let plan = plan(os::find()?, os::leftovers())?;
    if plan.drives.is_empty() && plan.leftovers.is_empty() {
        return Ok("nothing that nasdisk set up is left on this computer".into());
    }
    plan.print();
    if !act {
        return Ok("nothing has changed yet: cachedisk migrate --yes does what is listed above".into());
    }
    execute(plan)
}

// ------------------------------------------------------------- the plan --

fn fold(s: &str) -> String {
    if CASELESS {
        s.to_lowercase()
    } else {
        s.to_string()
    }
}

fn same_component(a: Component, b: Component) -> bool {
    fold(&a.as_os_str().to_string_lossy()) == fold(&b.as_os_str().to_string_lossy())
}

/// Whether two paths are the same, as the file system compares names.
fn same_path(a: &Path, b: &Path) -> bool {
    a.components().count() == b.components().count()
        && a.components().zip(b.components()).all(|(x, y)| same_component(x, y))
}

/// `path` without `base` in front, comparing names as the file system does.
fn under(path: &Path, base: &Path) -> Option<PathBuf> {
    let mut p = path.components();
    for b in base.components() {
        if !same_component(p.next()?, b) {
            return None;
        }
    }
    Some(p.as_path().to_path_buf())
}

/// Whether `p` is the root of a drive (`D:\`).
fn is_drive_root(p: &Path) -> bool {
    let mut c = p.components();
    cfg!(windows)
        && matches!((c.next(), c.next(), c.next()), (Some(Component::Prefix(_)), Some(Component::RootDir), None))
}

/// The folder named nasdisk that `path` is in, if it is one that moves:
/// one in a place where setup or the guides put it (its parent is one of
/// `roots`, or a drive's root on Windows). A nasdisk folder anywhere else
/// (a copy of the source code, say) stays as it is.
fn old_folder(path: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    path.ancestors()
        .skip(1)
        .find(|a| {
            a.file_name().is_some_and(|n| fold(&n.to_string_lossy()) == "nasdisk")
                && a.parent().is_some_and(|p| is_drive_root(p) || roots.iter().any(|r| same_path(r, p)))
        })
        .map(Path::to_path_buf)
}

/// `path` once its nasdisk folder is called cachedisk.
fn renamed(path: &Path, folder: &Path) -> Option<PathBuf> {
    let rest = under(path, folder)?;
    let to = folder.with_file_name("cachedisk");
    Some(if rest.as_os_str().is_empty() { to } else { to.join(rest) })
}

/// `path` once the folders have moved; `None` if it does not move.
fn moved(path: &Path, moves: &[Move]) -> Option<PathBuf> {
    moves.iter().find_map(|m| renamed(path, &m.from))
}

/// The paths of a drive's files, as its settings name them.
fn paths_of(c: &Config) -> Vec<PathBuf> {
    let mut out = vec![c.cache_path.clone(), c.status_path.clone(), c.log_path.clone()];
    out.extend(c.chap_secret_file.clone());
    out.extend(c.backend.paths());
    out
}

/// The settings' text with the paths that move changed, and
/// `names = nasdisk` added after the name if it has no `names`: the drive
/// keeps the names it has. Everything else stays as it is, comments too.
fn rewrite(text: &str, moves: &[Move]) -> String {
    let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::new();
    let (mut has_names, mut after_name) = (false, None);
    for line in text.lines() {
        let setting = line.split('#').next().unwrap_or("");
        let mut new = line.to_string();
        if let Some((k, v)) = setting.split_once('=') {
            let (k, v) = (k.trim(), v.trim());
            has_names |= k == "names";
            if is_path_key(k) && !v.is_empty() {
                if let Some(to) = moved(Path::new(v), moves) {
                    let eq = setting.find('=').unwrap_or(0) + 1;
                    let start = eq + setting[eq..].find(v).unwrap_or(0);
                    new = format!("{}{}{}", &line[..start], to.display(), &line[start + v.len()..]);
                }
            }
            out += &new;
            out += nl;
            if k == "name" {
                after_name = Some(out.len());
            }
            continue;
        }
        out += &new;
        out += nl;
    }
    if !has_names {
        let add = format!("{KEEP_NAMES}{nl}");
        match after_name {
            Some(at) => out.insert_str(at, &add),
            None => out += &add,
        }
    }
    out
}

/// Whether a folder can be renamed where it is: not a mount point, not a
/// link.
fn movable(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::symlink_metadata(dir), dir.parent().map(fs::metadata)) {
            (Ok(a), Some(Ok(b))) => a.is_dir() && a.dev() == b.dev(),
            _ => false,
        }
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

/// Decides how each folder moves, and refuses before anything changes if
/// a folder cannot.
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
                let mut names: Vec<OsString> = fs::read_dir(from)
                    .map_err(|e| format!("cannot read {}: {e}", from.display()))?
                    .flatten()
                    .map(|e| e.file_name())
                    .collect();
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

fn plan(old: Vec<Old>, leftovers: os::Leftovers) -> Result<Plan, String> {
    let roots = os::roots();
    // Where each drive's settings are: as its service says, or where an
    // earlier run that failed moved them.
    let mut found = Vec::new();
    for o in old {
        let conf_now = match old_folder(&o.config, &roots).and_then(|f| renamed(&o.config, &f)) {
            Some(n) if !o.config.exists() && n.exists() => n,
            _ => o.config.clone(),
        };
        let text_now = fs::read_to_string(&conf_now).map_err(|e| {
            format!(
                "cannot read {}, the settings of {}: {e} (if that drive is gone, remove its service first)",
                conf_now.display(),
                o.service
            )
        })?;
        let cfg_now = Config::parse(&text_now, &conf_now).map_err(|e| format!("{}: {e}", conf_now.display()))?;
        found.push((o, conf_now, text_now, cfg_now));
    }
    let mut folders: Vec<PathBuf> = Vec::new();
    for (o, conf_now, _, cfg) in &found {
        let paths = [o.config.clone(), conf_now.clone()].into_iter().chain(paths_of(cfg));
        for f in paths.filter_map(|p| old_folder(&p, &roots)) {
            if !folders.iter().any(|g| same_path(g, &f)) {
                folders.push(f);
            }
        }
    }
    let (moves, kept) = moves_for(&folders)?;
    let mut drives = Vec::new();
    for (o, conf_now, text_now, cfg_now) in found {
        let conf_new = moved(&conf_now, &moves).unwrap_or_else(|| conf_now.clone());
        let text_new = rewrite(&text_now, &moves);
        let cfg_new = Config::parse(&text_new, &conf_new)
            .map_err(|e| format!("the new settings of {} would not work: {e}", o.name))?;
        // Every path where the move takes it, and the drive's own name.
        for (a, b) in paths_of(&cfg_now).into_iter().zip(paths_of(&cfg_new)) {
            let want = moved(&a, &moves).unwrap_or_else(|| a.clone());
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
        if cfg_new.name != o.name {
            return Err(format!("{} names the drive {}, not {}", conf_now.display(), cfg_new.name, o.name));
        }
        os::check_new(&o, &cfg_new, &conf_new)?;
        drives.push(Drive { old: o, conf_now, conf_new, cfg_now, cfg_new, text_now, text_new });
    }
    Ok(Plan { drives, moves, kept, leftovers })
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
        for m in self.moves.iter().filter(|m| m.how != How::Done) {
            let what = if matches!(m.how, How::Entries(_)) { "what is in " } else { "" };
            println!("  - moves {what}{} to {}", m.from.display(), m.to.display());
        }
        for k in &self.kept {
            println!("  - leaves {k}");
        }
        for d in &self.drives {
            if d.text_new != d.text_now {
                println!(
                    "  - changes the paths in {}{}",
                    d.conf_new.display(),
                    if d.cfg_now.names == crate::names::Names::Nasdisk && !d.text_now.contains("names") {
                        ", with names = nasdisk: the drive keeps its iSCSI names and its disk's identity"
                    } else {
                        ""
                    }
                );
            }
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

// ------------------------------------------------------------- doing it --

/// What was done, undone in reverse if a later step fails.
enum Undo {
    /// A drive's old service was stopped: start it again.
    Restart(usize),
    /// A folder moved: move it back.
    Move(usize),
    /// Settings were changed: write their old text back.
    Text(PathBuf, String),
    /// A file was taken away (a Linux mount unit of the old service): write
    /// it back, and enable the unit again if it was.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Restore(PathBuf, String, Option<String>),
    /// A drive's new service was installed: remove it (stopping it if it
    /// runs).
    Installed(usize),
}

fn execute(plan: Plan) -> Result<String, String> {
    let mut undo = Vec::new();
    if let Err(e) = steps(&plan, &mut undo) {
        if undo.is_empty() {
            return Err(e);
        }
        // Not a step of its own: the step that failed stays the last one.
        println!("Undoing what was done.");
        return Err(match undo_all(&plan, undo) {
            0 => format!("{} (everything is as it was before)", e.trim_end_matches('.')),
            n => format!("{}; {n} of the steps that undo it failed, as said above", e.trim_end_matches('.')),
        });
    }
    // Every drive runs under its new service: the old ones go, then the
    // old program. Nothing here is undone; what fails is said.
    let mut notes = Vec::new();
    for d in &plan.drives {
        step(&format!("Removing {}", d.old.service));
        if let Err(e) = os::remove_old(d) {
            notes.push(format!("{} is still there ({e}); remove it by hand", d.old.service));
        }
    }
    if !plan.leftovers.is_empty() {
        notes.extend(plan.leftovers.clean());
    }
    let mut done = match plan.drives.len() {
        0 => "nothing that nasdisk set up is left".to_string(),
        1 => format!("the drive {} runs as {}", plan.drives[0].old.name, os::new_service(&plan.drives[0].cfg_new)),
        _ => format!(
            "the drives {} run as cachedisk's services",
            plan.drives.iter().map(|d| d.old.name.as_str()).collect::<Vec<_>>().join(", ")
        ),
    };
    for n in notes {
        done += "; ";
        done += &n;
    }
    Ok(done)
}

fn steps(plan: &Plan, undo: &mut Vec<Undo>) -> Result<(), String> {
    for (i, d) in plan.drives.iter().enumerate().filter(|(_, d)| d.old.running) {
        step(&format!("Stopping {} ({})", d.old.name, d.old.service));
        // First: a drive half stopped (Linux: unmounted, still served) is
        // started again too.
        undo.push(Undo::Restart(i));
        os::stop(d)?;
    }
    for (i, m) in plan.moves.iter().enumerate().filter(|(_, m)| m.how != How::Done) {
        step(&format!("Moving {} to {}", m.from.display(), m.to.display()));
        os::before_move(m);
        move_folder(m)?;
        undo.push(Undo::Move(i));
        os::after_move(m);
    }
    for d in plan.drives.iter().filter(|d| d.text_new != d.text_now) {
        step(&format!("Changing the paths in {}", d.conf_new.display()));
        write_in_place(&d.conf_new, &d.text_new)?;
        undo.push(Undo::Text(d.conf_new.clone(), d.text_now.clone()));
    }
    for (i, d) in plan.drives.iter().enumerate() {
        step(&format!("Installing {}", os::new_service(&d.cfg_new)));
        os::make_room(d, undo)?;
        undo.push(Undo::Installed(i));
        os::install_new(d)?;
    }
    // For the end-to-end tests: a step that fails here must leave
    // everything as it was.
    if std::env::var_os("CACHEDISK_MIGRATE_FAIL").is_some_and(|v| v == "start") {
        return Err("stopped before starting the new services, as CACHEDISK_MIGRATE_FAIL=start asks".into());
    }
    for d in plan.drives.iter().filter(|d| d.old.running) {
        step(&format!("Starting {} and mounting the drive", os::new_service(&d.cfg_new)));
        os::start_new(d)?;
    }
    Ok(())
}

/// Undoes in reverse; returns how many steps failed, which it says.
fn undo_all(plan: &Plan, undo: Vec<Undo>) -> usize {
    let mut failed = 0;
    for u in undo.into_iter().rev() {
        let r = match u {
            Undo::Installed(i) => os::uninstall_new(&plan.drives[i]),
            Undo::Text(path, text) => write_in_place(&path, &text),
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

/// Writes a file over in place: it keeps its permissions (on Windows the
/// account that may mount the drive may read its settings).
fn write_in_place(path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write as _;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    f.write_all(text.as_bytes())
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Renames, trying again for a few seconds on Windows, where a virus
/// scanner or the search indexer may have a file open for a moment.
fn rename(from: &Path, to: &Path) -> Result<(), String> {
    let tries = if cfg!(windows) { 20 } else { 1 };
    let mut last = None;
    for n in 0..tries {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => last = Some(e),
        }
        if n + 1 < tries {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }
    let e = last.expect("tried at least once");
    let hint = if cfg!(windows) && from.is_dir() {
        " (a program has a file in it open: close the windows and programs that show it, such as File Explorer \
         or an editor)"
    } else {
        ""
    };
    Err(format!("cannot move {} to {}: {e}{hint}", from.display(), to.display()))
}

fn move_folder(m: &Move) -> Result<(), String> {
    match &m.how {
        How::Done => Ok(()),
        How::Whole => rename(&m.from, &m.to),
        How::Entries(names) => {
            for (i, n) in names.iter().enumerate() {
                if let Err(e) = rename(&m.from.join(n), &m.to.join(n)) {
                    for n in names[..i].iter().rev() {
                        let _ = fs::rename(m.to.join(n), m.from.join(n));
                    }
                    return Err(e);
                }
            }
            let _ = fs::remove_dir(&m.from);
            Ok(())
        }
    }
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

// ------------------------------------------------------------- Windows --

#[cfg(windows)]
mod os {
    use super::*;
    use crate::drives::Installed;
    use crate::service;

    pub(crate) struct Extra {
        /// The old service's permissions (SDDL), which the new one gets.
        pub dacl: Option<String>,
    }

    /// Where a nasdisk folder moves from, besides a drive's root.
    pub(super) fn roots() -> Vec<PathBuf> {
        vec![PathBuf::from(std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into()))]
    }

    pub(super) fn find_installed() -> Result<Vec<Installed>, String> {
        service::installed_as("nasdisk-")
    }

    pub(super) fn find() -> Result<Vec<Old>, String> {
        let mut out = Vec::new();
        for i in find_installed()? {
            let config = i.config.ok_or_else(|| format!("the service {} names no configuration file", i.service))?;
            out.push(Old {
                running: i.state != "stopped",
                at_boot: i.at_boot.unwrap_or(true),
                extra: Extra { dacl: service::permissions(&i.service).ok() },
                name: i.name,
                service: i.service,
                config,
            });
        }
        Ok(out)
    }

    pub(super) fn new_service(cfg: &Config) -> String {
        service::service_name(cfg)
    }

    /// Refuses a drive whose new service would be another drive's.
    pub(super) fn check_new(old: &Old, cfg: &Config, conf: &Path) -> Result<(), String> {
        let new = new_service(cfg);
        match service::installed()?.into_iter().find(|i| i.service.eq_ignore_ascii_case(&new)) {
            // Left by an earlier run that failed: installing again updates it.
            Some(i) if i.config.as_deref().is_some_and(|c| same_path(c, conf)) => Ok(()),
            Some(_) => Err(format!("there is a cachedisk drive called {} already, besides {}", cfg.name, old.service)),
            None => Ok(()),
        }
    }

    pub(super) fn stop(d: &Drive) -> Result<(), String> {
        service::stop_by_name(&d.old.service, &d.cfg_now.status_path)?.unwrap_or(Ok(()))
    }

    pub(super) fn restart_old(d: &Drive) -> Result<(), String> {
        service::start_by_name(&d.old.service, Duration::from_secs(120))?;
        println!("Started {} again.", d.old.service);
        Ok(())
    }

    pub(super) fn before_move(_: &Move) {}
    pub(super) fn after_move(_: &Move) {}

    pub(super) fn make_room(_: &Drive, _: &mut Vec<Undo>) -> Result<(), String> {
        Ok(())
    }

    pub(super) fn restore(path: &Path, text: &str, _: Option<&str>) -> Result<(), String> {
        fs::write(path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))
    }

    fn conf_args(command: &str, d: &Drive) -> Vec<String> {
        vec![command.to_string(), "-c".into(), d.conf_new.display().to_string()]
    }

    pub(super) fn install_new(d: &Drive) -> Result<(), String> {
        service::command(&conf_args("install", d))?;
        let new = new_service(&d.cfg_new);
        if !d.old.at_boot {
            service::set_start_at_boot(&new, false)?;
        }
        if let Some(dacl) = &d.old.extra.dacl {
            service::set_permissions(&new, dacl)?;
        }
        Ok(())
    }

    pub(super) fn start_new(d: &Drive) -> Result<(), String> {
        service::command(&conf_args("start", d))
    }

    pub(super) fn uninstall_new(d: &Drive) -> Result<(), String> {
        service::command(&conf_args("uninstall", d))
    }

    pub(super) fn remove_old(d: &Drive) -> Result<(), String> {
        service::delete_by_name(&d.old.service)
    }

    /// The old program in Program Files, its Start menu entry and its entry
    /// under Installed apps.
    pub(crate) struct Leftovers {
        old: crate::install::OldInstall,
    }

    pub(super) fn leftovers() -> Leftovers {
        Leftovers { old: crate::install::old_install() }
    }

    impl Leftovers {
        pub(super) fn is_empty(&self) -> bool {
            self.old.is_empty()
        }

        pub(super) fn describe(&self) -> Vec<String> {
            self.old.describe()
        }

        pub(super) fn clean(&self) -> Vec<String> {
            crate::install::remove_old_install(&self.old)
        }
    }
}

// --------------------------------------------------------------- Linux --

#[cfg(target_os = "linux")]
mod os {
    use super::*;
    use crate::drives::Installed;
    use crate::systemd::{self, OldMount};

    pub(crate) struct Extra {
        pub mounts: Vec<OldMount>,
        /// Its udev rule and its device's drop-in.
        pub files: Vec<PathBuf>,
    }

    /// Where a nasdisk folder moves from: where the guide and the usual
    /// places for settings and data put it.
    pub(super) fn roots() -> Vec<PathBuf> {
        ["/etc", "/var/lib", "/var/cache", "/var/log", "/opt", "/srv", "/usr/local/etc", "/usr/local/var"]
            .map(PathBuf::from)
            .to_vec()
    }

    pub(super) fn find_installed() -> Result<Vec<Installed>, String> {
        systemd::old_installed()
    }

    pub(super) fn find() -> Result<Vec<Old>, String> {
        let mut out = Vec::new();
        for i in find_installed()? {
            let config = i.config.ok_or_else(|| format!("the unit {} names no configuration file", i.service))?;
            let mounts = systemd::old_mounts(&i.service);
            out.push(Old {
                running: matches!(i.state, "running" | "starting") || mounts.iter().any(|m| m.active),
                at_boot: i.at_boot.unwrap_or(true),
                extra: Extra { files: systemd::old_files(&i.name), mounts },
                name: i.name,
                service: i.service,
                config,
            });
        }
        Ok(out)
    }

    pub(super) fn new_service(cfg: &Config) -> String {
        systemd::unit_name(cfg)
    }

    pub(super) fn check_new(old: &Old, cfg: &Config, conf: &Path) -> Result<(), String> {
        crate::rootfiles::must_be_root()?;
        let new = new_service(cfg);
        match systemd::installed()?.into_iter().find(|i| i.service == new) {
            Some(i) if i.config.as_deref().is_some_and(|c| same_path(c, conf)) => Ok(()),
            Some(_) => Err(format!("there is a cachedisk drive called {} already, besides {}", cfg.name, old.service)),
            None => Ok(()),
        }
    }

    pub(super) fn stop(d: &Drive) -> Result<(), String> {
        for m in d.old.extra.mounts.iter().filter(|m| m.active) {
            systemd::systemctl(&["stop", &m.unit]).map_err(|e| {
                format!("cannot unmount the drive {} at {} ({e}); close what uses it", d.old.name, m.at.display())
            })?;
            println!("Unmounted {} ({}).", m.at.display(), m.unit);
        }
        if crate::serve::stop_and_wait(&d.cfg_now)? {
            println!("Stopped {}.", d.old.service);
        }
        Ok(())
    }

    pub(super) fn restart_old(d: &Drive) -> Result<(), String> {
        systemd::systemctl(&["daemon-reload"])?;
        let mut units = vec!["start", "--no-block", d.old.service.as_str()];
        units.extend(d.old.extra.mounts.iter().filter(|m| m.active).map(|m| m.unit.as_str()));
        systemd::systemctl(&units)?;
        println!("Started {} again.", units[2..].join(" and "));
        Ok(())
    }

    pub(super) fn before_move(_: &Move) {}
    pub(super) fn after_move(_: &Move) {}

    /// Takes the old service's mount unit away: the new one has its name
    /// (both are named after the mount point).
    pub(super) fn make_room(d: &Drive, undo: &mut Vec<Undo>) -> Result<(), String> {
        for m in &d.old.extra.mounts {
            let path = systemd::unit_path(&m.unit);
            let text = fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            if m.enabled {
                systemd::systemctl(&["disable", "--quiet", &m.unit])?;
            }
            fs::remove_file(&path).map_err(|e| format!("cannot remove {}: {e}", path.display()))?;
            undo.push(Undo::Restore(path, text, m.enabled.then(|| m.unit.clone())));
        }
        Ok(())
    }

    pub(super) fn restore(path: &Path, text: &str, enable: Option<&str>) -> Result<(), String> {
        crate::rootfiles::write_atomic(path, text.as_bytes(), 0o644)?;
        systemd::systemctl(&["daemon-reload"])?;
        if let Some(unit) = enable {
            systemd::systemctl(&["enable", "--quiet", unit])?;
        }
        Ok(())
    }

    fn conf_args(command: &str, d: &Drive) -> Vec<String> {
        vec![command.to_string(), "-c".into(), d.conf_new.display().to_string()]
    }

    pub(super) fn install_new(d: &Drive) -> Result<(), String> {
        let mut args = conf_args("install", d);
        // The drive is mounted in one place: where the first of its mount
        // units mounted it.
        let mount = d.old.extra.mounts.first();
        if let Some(m) = mount {
            args.extend(["--mount".into(), m.at.display().to_string(), "--mount-options".into(), m.options.clone()]);
        }
        systemd::command(&args)?;
        if !d.old.at_boot {
            systemd::systemctl(&["disable", "--quiet", &new_service(&d.cfg_new)])?;
        }
        if let Some(m) = mount.filter(|m| !m.enabled) {
            systemd::systemctl(&["disable", "--quiet", &m.unit])?;
        }
        Ok(())
    }

    pub(super) fn start_new(d: &Drive) -> Result<(), String> {
        systemd::command(&conf_args("start", d))
    }

    pub(super) fn uninstall_new(d: &Drive) -> Result<(), String> {
        systemd::command(&conf_args("uninstall", d))
    }

    pub(super) fn remove_old(d: &Drive) -> Result<(), String> {
        let _ = systemd::systemctl(&["disable", "--quiet", &d.old.service]);
        let unit = systemd::unit_path(&d.old.service);
        fs::remove_file(&unit).map_err(|e| format!("cannot remove {}: {e}", unit.display()))?;
        for f in &d.old.extra.files {
            let _ = fs::remove_file(f);
            // A drop-in's folder goes too, unless it holds someone else's file.
            if f.extension().is_some_and(|e| e == "conf") {
                let _ = f.parent().map(fs::remove_dir);
            }
        }
        systemd::systemctl(&["daemon-reload"])?;
        let _ = systemd::systemctl(&["reset-failed", &d.old.service]);
        systemd::reload_udev();
        Ok(())
    }

    /// The program that nasdisk's `service install` copied, and the one
    /// its packages installed.
    pub(crate) struct Leftovers {
        copied: Option<PathBuf>,
        packaged: Option<PathBuf>,
    }

    pub(super) fn leftovers() -> Leftovers {
        let there = |p: &str| Some(PathBuf::from(p)).filter(|p| p.exists());
        Leftovers { copied: there("/usr/local/bin/nasdisk"), packaged: there("/usr/bin/nasdisk") }
    }

    impl Leftovers {
        pub(super) fn is_empty(&self) -> bool {
            self.copied.is_none() && self.packaged.is_none()
        }

        pub(super) fn describe(&self) -> Vec<String> {
            let mut out = Vec::new();
            if let Some(p) = &self.copied {
                out.push(format!("deletes {}, the old program", p.display()));
            }
            if let Some(p) = &self.packaged {
                out.push(format!(
                    "leaves {}: the nasdisk package installed it, and removing that package removes it",
                    p.display()
                ));
            }
            out
        }

        pub(super) fn clean(&self) -> Vec<String> {
            let mut notes = Vec::new();
            if let Some(p) = &self.copied {
                step(&format!("Deleting {}", p.display()));
                if let Err(e) = fs::remove_file(p) {
                    notes.push(format!("cannot delete {}: {e}", p.display()));
                }
            }
            if self.packaged.is_some() {
                notes.push(
                    "remove the nasdisk package now (apt remove nasdisk, dnf remove nasdisk or pacman -R nasdisk)"
                        .into(),
                );
            }
            notes
        }
    }
}

// --------------------------------------------------------------- macOS --

#[cfg(target_os = "macos")]
mod os {
    use super::*;
    use crate::drives::Installed;
    use crate::launchd;

    pub(crate) struct Extra;

    /// Where a nasdisk folder moves from: where the guide and the usual
    /// places for settings and data put it.
    pub(super) fn roots() -> Vec<PathBuf> {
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
        .to_vec()
    }

    pub(super) fn find_installed() -> Result<Vec<Installed>, String> {
        launchd::old_installed()
    }

    pub(super) fn find() -> Result<Vec<Old>, String> {
        let mut out = Vec::new();
        for i in find_installed()? {
            let config = i.config.ok_or_else(|| format!("the daemon {} names no configuration file", i.service))?;
            out.push(Old {
                running: i.state == "running",
                at_boot: i.at_boot.unwrap_or(true),
                extra: Extra,
                name: i.name,
                service: i.service,
                config,
            });
        }
        Ok(out)
    }

    pub(super) fn new_service(cfg: &Config) -> String {
        launchd::label(cfg)
    }

    pub(super) fn check_new(old: &Old, cfg: &Config, conf: &Path) -> Result<(), String> {
        crate::rootfiles::must_be_root()?;
        let new = new_service(cfg);
        match launchd::installed()?.into_iter().find(|i| i.service == new) {
            Some(i) if i.config.as_deref().is_some_and(|c| same_path(c, conf)) => Ok(()),
            Some(_) => Err(format!("there is a cachedisk drive called {} already, besides {}", cfg.name, old.service)),
            None => Ok(()),
        }
    }

    pub(super) fn stop(d: &Drive) -> Result<(), String> {
        if crate::serve::stop_and_wait(&d.cfg_now)? {
            println!("Stopped {}.", d.old.service);
        }
        Ok(())
    }

    pub(super) fn restart_old(d: &Drive) -> Result<(), String> {
        launchd::start_label(&d.old.service)?;
        println!("Started {} again.", d.old.service);
        Ok(())
    }

    fn excluded(p: &Path) -> bool {
        std::process::Command::new("/usr/bin/tmutil")
            .arg("isexcluded")
            .arg(p)
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("[Excluded]"))
    }

    thread_local! {
        static WAS_EXCLUDED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Time Machine keeps a folder out by its path when the guide's
    /// `tmutil addexclusion -p` put it there: the new path is kept out too.
    pub(super) fn before_move(m: &Move) {
        WAS_EXCLUDED.with(|w| w.set(excluded(&m.from)));
    }

    pub(super) fn after_move(m: &Move) {
        if !WAS_EXCLUDED.with(|w| w.get()) || excluded(&m.to) {
            return;
        }
        let tm = |args: &[&std::ffi::OsStr]| std::process::Command::new("/usr/bin/tmutil").args(args).status();
        let (from, to) = (m.from.as_os_str(), m.to.as_os_str());
        match tm(&["addexclusion".as_ref(), "-p".as_ref(), to]) {
            Ok(s) if s.success() => {
                let _ = tm(&["removeexclusion".as_ref(), "-p".as_ref(), from]);
                println!("Time Machine leaves {} out, as it did {}.", m.to.display(), m.from.display());
            }
            _ => println!("Keep {} out of Time Machine: sudo tmutil addexclusion -p {:?}", m.to.display(), m.to),
        }
    }

    pub(super) fn make_room(_: &Drive, _: &mut Vec<Undo>) -> Result<(), String> {
        Ok(())
    }

    pub(super) fn restore(path: &Path, text: &str, _: Option<&str>) -> Result<(), String> {
        fs::write(path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))
    }

    fn conf_args(command: &str, d: &Drive) -> Vec<String> {
        vec![command.to_string(), "-c".into(), d.conf_new.display().to_string()]
    }

    pub(super) fn install_new(d: &Drive) -> Result<(), String> {
        launchd::command(&conf_args("install", d))?;
        if !d.old.at_boot {
            launchd::disable_label(&new_service(&d.cfg_new))?;
        }
        Ok(())
    }

    pub(super) fn start_new(d: &Drive) -> Result<(), String> {
        launchd::command(&conf_args("start", d))
    }

    pub(super) fn uninstall_new(d: &Drive) -> Result<(), String> {
        launchd::command(&conf_args("uninstall", d))
    }

    pub(super) fn remove_old(d: &Drive) -> Result<(), String> {
        launchd::remove_label(&d.old.service)
    }

    /// The program that nasdisk's `service install` copied.
    pub(crate) struct Leftovers {
        copied: Option<PathBuf>,
    }

    pub(super) fn leftovers() -> Leftovers {
        Leftovers { copied: Some(PathBuf::from("/usr/local/bin/nasdisk")).filter(|p| p.exists()) }
    }

    impl Leftovers {
        pub(super) fn is_empty(&self) -> bool {
            self.copied.is_none()
        }

        pub(super) fn describe(&self) -> Vec<String> {
            self.copied.iter().map(|p| format!("deletes {}, the old program", p.display())).collect()
        }

        pub(super) fn clean(&self) -> Vec<String> {
            let mut notes = Vec::new();
            if let Some(p) = &self.copied {
                step(&format!("Deleting {}", p.display()));
                if let Err(e) = fs::remove_file(p) {
                    notes.push(format!("cannot delete {}: {e}", p.display()));
                }
            }
            notes
        }
    }
}

// ---------------------------------------------------------- elsewhere --

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod os {
    use super::*;
    use crate::drives::Installed;

    pub(crate) struct Extra;
    pub(crate) struct Leftovers;

    pub(super) fn roots() -> Vec<PathBuf> {
        Vec::new()
    }
    pub(super) fn find_installed() -> Result<Vec<Installed>, String> {
        Ok(Vec::new())
    }
    pub(super) fn find() -> Result<Vec<Old>, String> {
        Ok(Vec::new())
    }
    pub(super) fn leftovers() -> Leftovers {
        Leftovers
    }
    pub(super) fn new_service(cfg: &Config) -> String {
        cfg.name.clone()
    }
    pub(super) fn check_new(_: &Old, _: &Config, _: &Path) -> Result<(), String> {
        Ok(())
    }
    pub(super) fn stop(_: &Drive) -> Result<(), String> {
        Ok(())
    }
    pub(super) fn restart_old(_: &Drive) -> Result<(), String> {
        Ok(())
    }
    pub(super) fn before_move(_: &Move) {}
    pub(super) fn after_move(_: &Move) {}
    pub(super) fn make_room(_: &Drive, _: &mut Vec<Undo>) -> Result<(), String> {
        Ok(())
    }
    pub(super) fn restore(_: &Path, _: &str, _: Option<&str>) -> Result<(), String> {
        Ok(())
    }
    pub(super) fn install_new(_: &Drive) -> Result<(), String> {
        Ok(())
    }
    pub(super) fn start_new(_: &Drive) -> Result<(), String> {
        Ok(())
    }
    pub(super) fn uninstall_new(_: &Drive) -> Result<(), String> {
        Ok(())
    }
    pub(super) fn remove_old(_: &Drive) -> Result<(), String> {
        Ok(())
    }
    impl Leftovers {
        pub(super) fn is_empty(&self) -> bool {
            true
        }
        pub(super) fn describe(&self) -> Vec<String> {
            Vec::new()
        }
        pub(super) fn clean(&self) -> Vec<String> {
            Vec::new()
        }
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
