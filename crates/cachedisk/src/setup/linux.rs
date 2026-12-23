//! `setup`, `remove`, `mount`, `unmount`, `allow-mount`, `resize-cache` and
//! `grow` on Linux, under systemd. They run as root (the app runs them
//! through pkexec), except `mount` and `unmount`, which an account that the
//! drive's `mount_users` setting names runs as itself: polkit lets it start
//! and stop the drive's units (see systemd.rs). A drive's settings go in
//! /etc/cachedisk, readable by everyone (its NAS secret goes in a file of
//! its own, root's alone); its cache in /var/lib/cachedisk on the root file
//! system, else in a folder `cachedisk` at the top of the file system
//! asked for.

use super::*;
use crate::accounts::{self, Account};
use crate::backend::{Reach, UndoStep};
use crate::config::Config;
use crate::drives::Installed;
use crate::rootfiles::{check_root_only, must_be_root, write_atomic};
use crate::status::{self, read_status};
use crate::systemd;
use cachedisk_engine::format::{self, ImageState};
use std::fs;
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

/// Where drives' settings go.
const CONF_DIR: &str = "/etc/cachedisk";
/// Where a cache on the root file system goes.
const VAR_DIR: &str = "/var/lib/cachedisk";
/// How a drive's file system is mounted: no set-user-ID programs or device
/// files from it, and shown in file managers.
const MOUNT_OPTIONS: &str = "nosuid,nodev,x-gvfs-show";
/// The first folders of paths a drive is never mounted under: the system's
/// own (and lib, lib64 and the like), and home folders.
const SYSTEM_FOLDERS: [&str; 14] =
    ["bin", "boot", "dev", "etc", "home", "proc", "root", "run", "sbin", "snap", "sys", "tmp", "usr", "var"];
/// How much of the drive's start setup reads to see what it holds.
const HEAD: usize = 1 << 20;

/// A size as the app shows sizes: `300 GiB`, `1.5 TiB`.
fn fmt_size(b: u64) -> String {
    crate::admin::fmt_size(b).replacen(".0 ", " ", 1)
}

fn is_root() -> bool {
    extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: no arguments, no failure.
    unsafe { geteuid() == 0 }
}

/// The account that asked for this run as root (through pkexec or sudo);
/// none from a root shell.
fn asker() -> Result<Option<Account>, String> {
    match accounts::asker_uid() {
        None => Ok(None),
        Some(uid) => match accounts::by_uid(uid)? {
            Some(a) => Ok(Some(a)),
            None => Err(format!("the account (uid {uid}) that asked is not in the account database")),
        },
    }
}

/// The settings of the installed drives (those that can be read).
fn configs_of(installed: &[Installed]) -> Vec<Config> {
    installed.iter().filter_map(|i| i.config.as_deref()).filter_map(|c| Config::load(c).ok()).collect()
}

/// An installed drive by its name, and its settings file.
fn find(name: &str) -> Result<(Installed, PathBuf), String> {
    let i = systemd::installed()?
        .into_iter()
        .find(|i| i.name == name)
        .ok_or_else(|| format!("there is no drive called {name}"))?;
    let conf = i.config.clone().ok_or_else(|| format!("{} names no settings file", i.service))?;
    Ok((i, conf))
}

/// `-c FILE` and more, for the commands setup runs.
fn with_conf(conf: &Path, cmd: &[&str]) -> Vec<String> {
    cmd.iter().map(|s| s.to_string()).chain(["-c".to_string(), conf.display().to_string()]).collect()
}

/// The folder for a cache on the file system mounted at `root`.
fn cache_folder(root: &str) -> PathBuf {
    if root == "/" {
        PathBuf::from(VAR_DIR)
    } else {
        Path::new(root).join("cachedisk")
    }
}

/// Makes a folder of root's with this mode where none is; true if it made
/// one. Its parent is there already.
fn make_dir(dir: &Path, mode: u32) -> Result<bool, String> {
    if fs::symlink_metadata(dir).is_ok() {
        return Ok(false);
    }
    fs::DirBuilder::new().mode(mode).create(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    // The mode as asked, whatever the umask took away.
    fs::set_permissions(dir, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("cannot set the permissions of {}: {e}", dir.display()))?;
    Ok(true)
}

/// Writes a new file with this mode (failing if it exists).
fn write_new(path: &Path, data: &[u8], mode: u32) -> Result<(), String> {
    use std::io::Write;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    f.set_permissions(fs::Permissions::from_mode(mode))
        .and_then(|_| f.write_all(data))
        .and_then(|_| f.sync_all())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Rewrites a settings file, keeping its mode.
fn rewrite(conf: &Path, text: &str) -> Result<(), String> {
    let mode = fs::metadata(conf).map(|m| m.permissions().mode() & 0o7777).unwrap_or(0o644);
    write_atomic(conf, text.as_bytes(), mode)
}

/// Whether a file system is mounted at `at`.
fn mounted_on(at: &Path) -> bool {
    crate::localdisks::mounts().iter().any(|(m, _, _)| Path::new(m) == at)
}

/// The file system mounted at `at`: its type and its device.
fn mount_of(at: &Path) -> Option<(String, String)> {
    crate::localdisks::mounts().into_iter().rev().find(|(m, _, _)| Path::new(m) == at).map(|(_, t, s)| (t, s))
}

/// Checks where a drive is to be mounted: a full, plain path, not under
/// the system's folders or a home folder, under folders only root can
/// change (the service mounts it there as root). A folder there already
/// must be an empty one of root's with nothing mounted on it. Returns the
/// path with the folders above it as they really are, and the folders to
/// make, top first.
fn check_mount_point(at: &Path, asker: Option<&Account>) -> Result<(PathBuf, Vec<PathBuf>), String> {
    let s = at.to_str().ok_or("mount_at must be text")?;
    let bad = |why: &str| Err(format!("cannot mount the drive at {s}: {why}"));
    if s == "/" || s.split('/').skip(1).any(|c| c.is_empty() || c == "." || c == "..") {
        return bad("give a full path such as /mnt/media, without . or .., and without / at the end");
    }
    if s.len() > 200 || s.chars().any(|c| c.is_control() || matches!(c, '%' | '\\' | '"')) {
        return bad("the path is longer than 200 bytes, or holds a control character, %, \\ or \"");
    }
    let first = s[1..].split('/').next().unwrap_or("");
    if SYSTEM_FOLDERS.contains(&first) || first.starts_with("lib") {
        return bad(&format!("/{first} is one of the system's folders; use /mnt or /srv, say"));
    }
    if let Some(a) = asker.filter(|a| a.home.as_os_str().len() > 1) {
        if at.starts_with(&a.home) {
            return bad("that is in a home folder; use /mnt or /srv, say");
        }
    }
    // The deepest folder there, and the folders to make below it.
    let mut make = Vec::new();
    let mut have = at.to_path_buf();
    while fs::symlink_metadata(&have).is_err() {
        make.push(have.clone());
        have = have.parent().map(Path::to_path_buf).ok_or("no folder above the mount point")?;
    }
    let real = fs::canonicalize(&have).map_err(|e| format!("{}: {e}", have.display()))?;
    check_root_only(&real, "the mount point").map_err(|e| format!("cannot mount the drive at {s}: {e}"))?;
    if make.is_empty() {
        let m = fs::symlink_metadata(at).map_err(|e| format!("{s}: {e}"))?;
        if !m.is_dir() {
            return bad("that is not a folder");
        }
        if fs::read_dir(at).map_err(|e| format!("{s}: {e}"))?.next().is_some() {
            return bad("the folder is not empty");
        }
        if mounted_on(at) {
            return bad("something is mounted there");
        }
    }
    make.reverse();
    let rest = at.strip_prefix(&have).unwrap_or(Path::new(""));
    let real_at = if rest.as_os_str().is_empty() { real } else { real.join(rest) };
    Ok((real_at, make))
}

/// The program for a file system tool, where root's tools are.
fn tool(name: &str) -> Option<PathBuf> {
    ["/usr/sbin", "/sbin", "/usr/bin", "/bin"].iter().map(|d| Path::new(d).join(name)).find(|p| p.is_file())
}

/// The package that has a file system's tools.
fn package_of(fs: FileSystem) -> &'static str {
    match fs {
        FileSystem::Xfs => "xfsprogs",
        _ => "e2fsprogs",
    }
}

/// Runs a program and returns what it printed.
fn run(program: &Path, args: &[&str]) -> Result<String, String> {
    let out =
        Command::new(program).args(args).output().map_err(|e| format!("cannot run {}: {e}", program.display()))?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if out.status.success() {
        Ok(text)
    } else {
        Err(format!("{} failed: {}", program.display(), text.trim()))
    }
}

/// The start of a disk.
fn read_head(dev: &str) -> Result<Vec<u8>, String> {
    let mut f = fs::File::open(dev).map_err(|e| format!("cannot open {dev}: {e}"))?;
    let mut buf = vec![0u8; HEAD];
    f.read_exact(&mut buf).map_err(|e| format!("cannot read {dev}: {e}"))?;
    Ok(buf)
}

/// The file system at the start of a disk, if it is one setup mounts.
fn probe(head: &[u8]) -> Option<FileSystem> {
    if head.len() >= 0x43A && head[0x438..0x43A] == [0x53, 0xEF] {
        Some(FileSystem::Ext4)
    } else if head.starts_with(b"XFSB") {
        Some(FileSystem::Xfs)
    } else {
        None
    }
}

/// The device in the status file's `drive` line, which says where it is
/// mounted too: `/dev/nbd0 (not mounted)`, `/dev/nbd0 mounted at /mnt/a`.
fn device_of(drive: &str) -> Option<&str> {
    drive.split(' ').next().filter(|d| d.starts_with("/dev/nbd"))
}

/// The drive's device while it is served: /dev/nbdN, from its status file.
fn served_device(cfg: &Config) -> Result<String, String> {
    read_status(&cfg.status_path)?
        .get("drive")
        .and_then(|d| device_of(d))
        .map(str::to_string)
        .ok_or_else(|| "the service does not say which device the drive is".into())
}

/// Whether the first and last MiB of a volume that read_image calls blank
/// are all zeros, as a new volume's are: one that holds data past its first
/// sectors is not blank.
fn really_blank(cfg: &Config) -> Result<bool, String> {
    let (nas, _) = crate::admin::open_nas(cfg, false)?;
    let size = nas.size();
    let mut buf = vec![0u8; HEAD];
    for at in [0, size.saturating_sub(HEAD as u64)] {
        nas.read_at(at, &mut buf).map_err(|e| format!("cannot read the {}: {e}", cfg.backend.noun()))?;
        if buf.iter().any(|&b| b != 0) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// systemctl, never asking for a password: an account without the right
/// gets an error.
fn systemctl(args: &[&str]) -> Result<(), String> {
    let mut all = vec!["--no-ask-password"];
    all.extend_from_slice(args);
    systemd::systemctl(&all)
}

/// An error from systemctl, said plainly when it means that this account
/// may not do it without a password.
fn plainly(e: String, name: &str) -> String {
    if e.contains("Interactive authentication required") || e.contains("Access denied") {
        format!(
            "this account may not mount and unmount the drive {name} without a password (sudo cachedisk allow-mount \
             {name} lets it)"
        )
    } else {
        e
    }
}

/// The programs that use files under `at`, as far as this account can
/// see: `name (process N)`.
fn holders(at: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(procs) = fs::read_dir("/proc") else { return out };
    for p in procs.flatten() {
        let Some(pid) = p.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let dir = p.path();
        let under = |l: &Path| l.starts_with(at);
        let uses = ["cwd", "root", "exe"].iter().any(|k| fs::read_link(dir.join(k)).is_ok_and(|l| under(&l)))
            || fs::read_dir(dir.join("fd"))
                .is_ok_and(|fds| fds.flatten().any(|f| fs::read_link(f.path()).is_ok_and(|l| under(&l))))
            || fs::read_to_string(dir.join("maps"))
                .is_ok_and(|m| m.lines().filter_map(|l| l.find('/').map(|i| &l[i..])).any(|f| under(Path::new(f))));
        if uses {
            let name = fs::read_to_string(dir.join("comm")).map(|c| c.trim().to_string()).unwrap_or_default();
            out.push(format!("{name} (process {pid})"));
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Unmounts the drive's mount units, as this account. Fails, saying what
/// holds it, while something uses the drive. Returns the units that were
/// mounted.
fn unmount_units(service: &str, name: &str) -> Result<Vec<String>, String> {
    let mut stopped = Vec::new();
    for m in systemd::our_mount_units(service) {
        if matches!(systemd::unit_state(&m).as_str(), "inactive" | "failed" | "") {
            continue;
        }
        if let Err(e) = systemctl(&["stop", &m]) {
            // The mount stays; so would the unit's failed state.
            let _ = systemctl(&["reset-failed", &m]);
            let e = plainly(e, name);
            if e.starts_with("this account") {
                return Err(e);
            }
            let at = systemd::mount_point(&m).unwrap_or_default();
            let who = holders(&at);
            return Err(if who.is_empty() {
                format!(
                    "the drive is in use at {} (by a program of another account?); close it and try again",
                    at.display()
                )
            } else {
                format!("the drive is in use at {} by {}; close them and try again", at.display(), who.join(", "))
            });
        }
        println!("Unmounted {}.", systemd::mount_point(&m).unwrap_or_default().display());
        stopped.push(m);
    }
    Ok(stopped)
}

/// Stops the drive's service as `cachedisk stop` does (refused while the
/// drive is in use): itself as root; otherwise through the drive's stop
/// request, which the permission rule lets the accounts its mount_users
/// names start.
fn stop_drive(cfg: &Config, service: &str) -> Result<(), String> {
    if matches!(systemd::unit_state(service).as_str(), "inactive" | "failed") {
        println!("It is not running.");
        return Ok(());
    }
    if is_root() {
        crate::serve::stop_and_wait(cfg)?;
        return Ok(());
    }
    let stop = systemd::stop_unit_name(cfg);
    if !Path::new("/etc/systemd/system").join(&stop).exists() {
        return Err(format!(
            "the drive was installed by an older cachedisk, without its stop request: sudo cachedisk service install \
             -c {} adds it",
            cfg.file.display()
        ));
    }
    let asked = status::unix_ms(SystemTime::now());
    systemctl(&["start", &stop]).map_err(|e| plainly(e, &cfg.name))?;
    // systemd sees the service end a moment after it does.
    let t = Instant::now();
    loop {
        if matches!(systemd::unit_state(service).as_str(), "inactive" | "failed") {
            return Ok(());
        }
        if let Some(why) = crate::serve::refusal(cfg, asked) {
            return Err(format!("the drive did not stop: {why}"));
        }
        if t.elapsed() > Duration::from_secs(10) {
            return Err(format!("the drive did not stop; see cachedisk status -c {}", cfg.file.display()));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Starts the drive's service and mount units, as this account.
fn start_drive(cfg: &Config, service: &str) -> Result<(), String> {
    let mut units = vec![service.to_string()];
    units.extend(systemd::our_mount_units(service));
    systemd::start_units(cfg, &units).map_err(|e| plainly(e, &cfg.name))
}

pub(super) fn mount(r: &NameRequest) -> Result<String, String> {
    step("Finding the drive");
    systemd::must_have_systemd()?;
    let (i, conf) = find(&r.name)?;
    let cfg = Config::load(&conf)?;
    let at = systemd::our_mount_units(&i.service).first().and_then(|m| systemd::mount_point(m));
    step(if at.is_some() { "Mounting the drive" } else { "Starting the drive" });
    start_drive(&cfg, &i.service)?;
    Ok(match at {
        Some(at) => format!("the drive {} is mounted at {}", r.name, at.display()),
        None => format!("the drive {} is served as {}", r.name, systemd::device_link(&cfg)),
    })
}

pub(super) fn unmount(r: &NameRequest) -> Result<String, String> {
    step("Finding the drive");
    systemd::must_have_systemd()?;
    let (i, conf) = find(&r.name)?;
    let cfg = Config::load(&conf)?;
    step("Unmounting the drive");
    unmount_units(&i.service, &r.name)?;
    step("Stopping the drive");
    stop_drive(&cfg, &i.service)?;
    Ok(format!("the drive {} is unmounted", r.name))
}

pub(super) fn allow_mount(r: &NameRequest) -> Result<String, String> {
    step("Finding the drive");
    must_be_root()?;
    let (_, conf) = find(&r.name)?;
    let account = asker()?.ok_or("cannot tell which account asks: run it through sudo or pkexec from that account")?;
    let name = crate::config::account_name(&account.name)?;
    step(&format!("Letting {name} mount and unmount the drive without a password"));
    let text = fs::read_to_string(&conf).map_err(|e| format!("cannot read {}: {e}", conf.display()))?;
    let mut cfg = Config::parse(&text, &conf)?;
    if cfg.mount_users.contains(&name) {
        println!("The drive's mount_users names {name} already.");
    } else {
        let mut users = cfg.mount_users.clone();
        users.push(name.clone());
        let new_text = set_settings(&text, &[("mount_users", users.join(", "))]);
        cfg = Config::parse(&new_text, &conf).map_err(|e| format!("the new settings are not valid: {e}"))?;
        rewrite(&conf, &new_text)?;
        println!("Added {name} to the drive's mount_users in {}.", conf.display());
    }
    systemd::update_mount_permissions(&cfg)?;
    // A running drive's control channel lets them in too (it checks each
    // account itself).
    let socket = crate::control::channel_name(&cfg);
    if Path::new(&socket).exists() {
        if let Err(e) = fs::set_permissions(&socket, fs::Permissions::from_mode(0o666)) {
            println!("Could not open {socket} to {name} ({e}): prefetch asks for a password until the drive restarts.");
        }
    }
    Ok(format!("{name} can mount and unmount the drive {} without a password", r.name))
}

/// Things done so far, undone in reverse if a later step fails.
enum Undo {
    File(PathBuf),
    Dir(PathBuf),
    /// The backend's own step.
    Volume(UndoStep),
    Service(PathBuf),
}

fn undo(done: Vec<Undo>) {
    for u in done.into_iter().rev() {
        match u {
            Undo::File(p) => {
                if fs::remove_file(&p).is_ok() {
                    println!("Deleted {}.", p.display());
                }
            }
            Undo::Volume(step) => step(),
            Undo::Dir(p) => {
                if fs::remove_dir(&p).is_ok() {
                    println!("Deleted the folder {}.", p.display());
                }
            }
            Undo::Service(conf) => {
                if let Err(e) = systemd::command(&with_conf(&conf, &["uninstall"])) {
                    println!("Could not remove the service: {e}");
                }
            }
        }
    }
}

pub(super) fn setup(r: &SetupRequest, erase_command: bool) -> Result<String, String> {
    let mut done = Vec::new();
    let result = setup_steps(r, erase_command, &mut done);
    if result.is_err() && !done.is_empty() {
        step("Undoing what was done");
        undo(done);
    }
    result
}

/// Whether setup may erase a volume that holds data, and if not, what
/// would. Through pkexec, only setup-erase erases it, as its password
/// prompt says so, and only the packaged /usr/bin/cachedisk gets that
/// prompt (`own_prompt`): from any other copy erasing is left to sudo in a
/// terminal. From a terminal, the request's erase lines decide.
fn erase_rule(through_pkexec: bool, erase_command: bool, own_prompt: bool) -> (bool, &'static str) {
    match (through_pkexec, erase_command, own_prompt) {
        (false, _, _) | (true, true, true) => (true, ""),
        (true, false, _) => (false, "erasing it needs cachedisk setup-erase"),
        (true, true, false) => (
            false,
            "only the packaged /usr/bin/cachedisk erases it through pkexec, as only its password prompt says so: \
             erase it with sudo cachedisk setup-erase in a terminal",
        ),
    }
}

fn setup_steps(r: &SetupRequest, erase_command: bool, done: &mut Vec<Undo>) -> Result<String, String> {
    step("Checking the request");
    must_be_root()?;
    systemd::must_have_systemd()?;
    let asker = asker()?;
    let dir = Path::new(CONF_DIR);
    let conf = dir.join(format!("{}.conf", r.name));
    let installed = systemd::installed()?;
    if installed.iter().any(|i| i.name == r.name) || conf.exists() {
        return Err(format!("there is a drive called {} already", r.name));
    }
    let configs = configs_of(&installed);
    let id = r.volume.id();
    if let Some(c) = configs.iter().find(|c| c.backend.id().same(&id)) {
        return Err(format!("the drive {} uses this volume already", c.name));
    }
    // The cache goes on one of the file systems local-disks lists.
    let want = r.cache_dir.to_string_lossy();
    let want = if want == "/" { "/" } else { want.trim_end_matches('/') };
    let disks = crate::localdisks::list();
    let disk = disks
        .iter()
        .find(|d| d.root == want)
        .ok_or_else(|| format!("{want} is not one of this computer's own file systems"))?;
    if let Some(why) = disk.unsuitable() {
        return Err(format!("{} cannot hold the cache: {why}", disk.root));
    }
    if disk.free < r.cache_size + (1 << 30) {
        return Err(format!(
            "{} has {} free: too little for a cache of {}",
            disk.root,
            fmt_size(disk.free),
            fmt_size(r.cache_size)
        ));
    }
    let (mount_at, make) = check_mount_point(Path::new(&r.mount_at), asker.as_ref())?;
    if systemd::mount_unit_exists(&mount_at) {
        return Err(format!("another drive is mounted at {} when it runs", mount_at.display()));
    }
    // A blank volume gets a new file system: its tool must be there.
    if r.format && tool(&format!("mkfs.{}", r.file_system.name().to_ascii_lowercase())).is_none() {
        return Err(format!(
            "mkfs.{} is not installed (the {} package has it)",
            r.file_system.name().to_ascii_lowercase(),
            package_of(r.file_system)
        ));
    }
    let cache_dir = cache_folder(&disk.root);
    let cache_path = cache_dir.join(format!("{}-cache.bin", r.name));
    let volume = r.volume.settings(dir, &r.name);
    let volume_files: Vec<&Path> = volume.files.iter().map(|(f, _)| f.as_path()).collect();
    if let Some(f) = [cache_path.as_path()].into_iter().chain(volume_files.iter().copied()).find(|f| f.exists()) {
        return Err(format!("{} exists already", f.display()));
    }
    let mut text = format!(
        "# Written by cachedisk setup. cachedisk --help lists every setting.\nname = {}\nnames = cachedisk\n\
         frontend = nbd\n",
        r.name
    );
    text += &volume.lines;
    text +=
        &format!("cache_path = {}\ncache_size = {}\nlog_size = {}\n", cache_path.display(), r.cache_size, r.log_size);
    // The account that asked mounts the drive without a password.
    match asker.as_ref().map(|a| crate::config::account_name(&a.name)) {
        Some(Ok(n)) => text += &format!("mount_users = {n}\n"),
        Some(Err(e)) => println!("Mounting the drive asks for a password: {e}."),
        None => {}
    }
    let cfg = Config::parse(&text, &conf).map_err(|e| format!("the request makes no valid settings: {e}"))?;
    if cfg.cache_path != cache_path || cfg.backend.files() != volume_files {
        return Err("the drive's files cannot be named in its settings (a # in a folder's name?)".into());
    }

    r.volume.start()?;

    step("Writing the drive's settings");
    if make_dir(dir, 0o755)? {
        done.push(Undo::Dir(dir.to_path_buf()));
    }
    check_root_only(dir, "the settings folder")?;
    if make_dir(&cache_dir, 0o700)? {
        done.push(Undo::Dir(cache_dir.clone()));
    }
    for (file, secret) in &volume.files {
        write_new(file, secret.as_bytes(), 0o600)?;
        done.push(Undo::File(file.clone()));
    }
    write_new(&conf, text.as_bytes(), 0o644)?;
    done.push(Undo::File(conf.clone()));
    println!("Wrote {}.", conf.display());
    // The mount point's folders, so that undoing takes them away after the
    // service.
    for d in &make {
        make_dir(d, 0o755)?;
        done.push(Undo::Dir(d.clone()));
    }

    // The backend's steps (iSCSI: the login to the NAS, which opening the
    // volume makes here), each undone with the rest if a later step fails.
    // Plain setup through pkexec erases nothing that holds data: its
    // password prompt does not say that it would. Nor does setup-erase
    // through pkexec, unless it runs as the packaged program (whose
    // prompt says so).
    let (may_erase, erase_needs) = erase_rule(accounts::through_pkexec(), erase_command, accounts::own_prompt());
    let mut steps = Vec::new();
    // The new drive's cache folder and the other drives' caches stay.
    let protected: Vec<PathBuf> =
        [cache_dir.clone()].into_iter().chain(configs.iter().map(|c| c.cache_path.clone())).collect();
    let how = Reach {
        drive: &r.name,
        may_erase: may_erase && r.format && r.erase_other_data,
        protected: &protected,
        confirm: &|_| Ok(()),
    };
    let reached = r.volume.reach(&how, &mut steps);
    done.extend(steps.into_iter().map(Undo::Volume));
    reached?;
    let (nas, desc) = crate::admin::open_nas(&cfg, false)?;
    println!("The {}: {desc}.", cfg.backend.noun());
    // What the volume holds, looked at here (not as the request says).
    let state = format::read_image(&*nas);
    drop(nas);
    let new_volume = match state {
        Ok(ImageState::Formatted { header, .. }) if !r.format => {
            if header.flags & format::IMAGE_DIRTY != 0 {
                return Err(format!(
                    "the cachedisk volume {:?} is tied to the write log of a cache elsewhere, which may hold \
                     writes the volume lacks; remove that drive where it is set up first",
                    header.label
                ));
            }
            println!("It is the cachedisk volume {:?}: keeping what it holds.", header.label);
            false
        }
        Ok(ImageState::Formatted { header, .. }) if !may_erase => {
            return Err(format!(
                "the volume is the cachedisk volume {:?}, with what it holds; {erase_needs}",
                header.label
            ))
        }
        Ok(ImageState::Formatted { .. }) => true,
        Ok(ImageState::Blank) if !r.format => {
            return Err("the volume is blank: making a drive of it needs format = yes".into())
        }
        Ok(ImageState::Blank) if may_erase || really_blank(&cfg)? => true,
        Ok(ImageState::Blank) => return Err(format!("the volume holds data past its first sectors; {erase_needs}")),
        Err(_) if r.format && r.erase_other_data && may_erase => true,
        Err(_) if r.format && r.erase_other_data => {
            return Err(format!("the volume holds data that is not a cachedisk volume; {erase_needs}"))
        }
        Err(_) => {
            return Err("the volume holds data that is not a cachedisk volume; erasing it needs format = yes and \
                        erase_other_data = yes"
                .into())
        }
    };
    if new_volume {
        step("Erasing the volume and making a new cachedisk volume");
        crate::admin::image_format(&with_conf(&conf, &["--yes-destroy-data", "--label", &r.label]))?;
    }

    step(&format!("Creating the cache: {} on {}", fmt_size(r.cache_size), disk.root));
    done.push(Undo::File(cache_path.clone()));
    crate::admin::cache_create(&with_conf(&conf, &[]))?;

    step("Installing and starting the drive's service");
    // What the service leaves beside the settings goes after it.
    for f in [cfg.status_path.clone(), cfg.log_path.clone(), PathBuf::from(crate::control::channel_name(&cfg))] {
        done.push(Undo::File(f));
    }
    done.push(Undo::Service(conf.clone()));
    systemd::command(&with_conf(&conf, &["install", "--start"]))?;
    // The service keeps the volume ready from now on.
    done.retain(|u| !matches!(u, Undo::Volume(_)));

    // What the drive holds: a new drive's first MiB is zeros.
    let dev = served_device(&cfg)?;
    let head = read_head(&dev)?;
    let (file_system, made) = if head.iter().all(|&b| b == 0) {
        let fs = r.file_system;
        let mkfs = format!("mkfs.{}", fs.name().to_ascii_lowercase());
        let mkfs =
            tool(&mkfs).ok_or_else(|| format!("{mkfs} is not installed (the {} package has it)", package_of(fs)))?;
        step(&format!("Making an {} file system on the drive", fs.name()));
        let owner = asker.as_ref().map(|a| format!("root_owner={}:{},", a.uid, a.gid)).unwrap_or_default();
        let ext4_options = format!("{owner}nodiscard");
        let mut args: Vec<&str> = match fs {
            // No blocks kept for root: the drive holds data, not a system.
            FileSystem::Ext4 => vec!["-q", "-m", "0", "-E", &ext4_options],
            _ => vec!["-q", "-K"],
        };
        if !r.label.is_empty() {
            args.extend(["-L", &r.label]);
        }
        args.push(&dev);
        run(&mkfs, &args)?;
        (Some(fs), true)
    } else {
        match probe(&head) {
            Some(fs) => {
                println!("The drive holds an {} file system: keeping it.", fs.name());
                (Some(fs), false)
            }
            None => {
                println!(
                    "The drive holds no ext4 or XFS file system (one made on Windows, say): it is served as {}, \
                     and not mounted.",
                    systemd::device_link(&cfg)
                );
                (None, false)
            }
        }
    };

    let at = mount_at.display().to_string();
    if file_system.is_some() {
        step(&format!("Mounting the drive at {at}"));
        systemd::command(&with_conf(&conf, &["install", "--mount", &at, "--mount-options", MOUNT_OPTIONS]))?;
        if made && file_system == Some(FileSystem::Xfs) {
            if let Some(a) = &asker {
                std::os::unix::fs::chown(&mount_at, Some(a.uid), Some(a.gid))
                    .map_err(|e| format!("cannot give {} to {}: {e}", at, a.name))?;
            }
        }
    } else {
        for d in make.iter().rev() {
            let _ = fs::remove_dir(d);
        }
    }
    if !r.at_startup {
        let service = systemd::unit_name(&cfg);
        let mut units = vec![service.clone()];
        units.extend(systemd::our_mount_units(&service));
        let mut args = vec!["disable", "--quiet"];
        args.extend(units.iter().map(String::as_str));
        systemd::systemctl(&args)?;
        println!("It mounts when asked, not at startup.");
    }
    done.clear();
    Ok(match file_system {
        Some(_) => format!("the drive {} is set up and mounted at {at}", r.name),
        None => format!(
            "the drive {} is set up and served as {}; it holds no file system that setup mounts",
            r.name,
            systemd::device_link(&cfg)
        ),
    })
}

/// The files a drive's settings name, the settings file, and the files
/// beside it.
fn files_of(c: &Config) -> Vec<PathBuf> {
    let mut v = vec![c.cache_path.clone(), c.status_path.clone(), c.log_path.clone(), c.file.clone()];
    v.push(PathBuf::from(crate::control::channel_name(c)));
    v.extend(c.chap_secret_file.clone());
    v.extend(c.backend.files());
    v
}

/// Deletes a folder setup made if it is empty (and nothing is mounted on
/// it).
fn remove_empty_dir(dir: &Path) {
    let empty = fs::read_dir(dir).is_ok_and(|mut d| d.next().is_none());
    if empty && !mounted_on(dir) && fs::remove_dir(dir).is_ok() {
        println!("Deleted the empty folder {}.", dir.display());
    }
}

pub(super) fn remove(r: &RemoveRequest) -> Result<String, String> {
    step("Finding the drive");
    must_be_root()?;
    systemd::must_have_systemd()?;
    let installed = systemd::installed()?;
    let i =
        installed.iter().find(|i| i.name == r.name).ok_or_else(|| format!("there is no drive called {}", r.name))?;
    let conf = i.config.clone().ok_or_else(|| format!("{} names no settings file", i.service))?;
    let cfg = Config::load(&conf)?;
    // Files that another drive's settings name too are kept.
    let shared: Vec<PathBuf> =
        configs_of(&installed).iter().filter(|c| c.name != cfg.name).flat_map(files_of).collect();
    let points: Vec<PathBuf> =
        systemd::our_mount_units(&i.service).iter().filter_map(|m| systemd::mount_point(m)).collect();
    step("Unmounting the drive");
    unmount_units(&i.service, &r.name)?;
    if systemd::unit_state(&i.service) != "active" {
        step("Starting the drive, to write everything back");
        systemd::start_units(&cfg, std::slice::from_ref(&i.service))?;
    }
    step(&format!("Writing everything back to the {} and releasing the volume", cfg.backend.place()));
    crate::serve::detach(&with_conf(&conf, &[]))?;
    step("Removing the drive's service");
    systemd::command(&with_conf(&conf, &["uninstall"]))?;
    // The backend lets go of the volume (the iSCSI login ended with the
    // service).
    if let Some(setup) = cfg.backend.kind().setup() {
        let others: Vec<_> =
            configs_of(&installed).into_iter().filter(|c| c.name != cfg.name).map(|c| c.backend).collect();
        setup.release(&*cfg.backend, &others);
    }
    step(if r.delete_cache { "Deleting the drive's cache and settings" } else { "Deleting the drive's settings" });
    for f in files_of(&cfg) {
        if !r.delete_cache && f == cfg.cache_path {
            println!("Kept the cache {}.", f.display());
        } else if shared.contains(&f) {
            println!("Kept {}: another drive uses it.", f.display());
        } else {
            match fs::remove_file(&f) {
                Ok(()) => println!("Deleted {}.", f.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => println!("Could not delete {}: {e}", f.display()),
            }
        }
    }
    for p in &points {
        remove_empty_dir(p);
    }
    if let Some(d) = cfg.cache_path.parent().filter(|d| d.file_name().is_some_and(|n| n == "cachedisk")) {
        remove_empty_dir(d);
    }
    Ok(format!("the drive {} is removed; its volume on the {} keeps everything it holds", r.name, cfg.backend.place()))
}

/// The local file system a path is on: the one whose root is the longest
/// start of it.
fn disk_of<'a>(disks: &'a [crate::localdisks::LocalDisk], path: &Path) -> Option<&'a crate::localdisks::LocalDisk> {
    disks.iter().filter(|d| path.starts_with(&d.root)).max_by_key(|d| d.root.len())
}

pub(super) fn resize_cache(r: &ResizeRequest) -> Result<String, String> {
    step("Checking the request");
    must_be_root()?;
    systemd::must_have_systemd()?;
    let (i, conf) = find(&r.name)?;
    let old_text = fs::read_to_string(&conf).map_err(|e| format!("cannot read {}: {e}", conf.display()))?;
    let cfg = Config::parse(&old_text, &conf)?;
    let meta = fs::metadata(&cfg.cache_path)
        .map_err(|e| format!("cannot look at the cache {}: {e}", cfg.cache_path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "the cache {} is not a file; a cache on a partition of its own is resized by hand",
            cfg.cache_path.display()
        ));
    }
    let old_size = meta.len();
    let disks = crate::localdisks::list();
    let here = disk_of(&disks, &cfg.cache_path)
        .ok_or_else(|| format!("the cache {} is not on one of this computer's own disks", cfg.cache_path.display()))?;
    let disk = match &r.cache_dir {
        None => here,
        Some(dir) => {
            let want = dir.to_string_lossy();
            let want = if want == "/" { "/" } else { want.trim_end_matches('/') };
            disks
                .iter()
                .find(|d| d.root == want)
                .ok_or_else(|| format!("{want} is not one of this computer's own file systems"))?
        }
    };
    if let Some(why) = disk.unsuitable() {
        return Err(format!("{} cannot hold the cache: {why}", disk.root));
    }
    let same_disk = disk.root == here.root;
    let new_path = if same_disk {
        cfg.cache_path.clone()
    } else {
        cache_folder(&disk.root).join(format!("{}-cache.bin", cfg.name))
    };
    if !same_disk && new_path.exists() {
        return Err(format!("{} exists already", new_path.display()));
    }
    let room = disk.free + if same_disk { meta.blocks() * 512 } else { 0 };
    if room < r.cache_size + (1 << 30) {
        return Err(format!(
            "{} has room for a cache of at most {}",
            disk.root,
            fmt_size(room.saturating_sub(1 << 30))
        ));
    }
    let log_size = r.log_size.unwrap_or(cfg.log_size);
    check_log(log_size, r.cache_size)?;
    if same_disk && r.cache_size == old_size && log_size == cfg.log_size {
        return Err(format!("the cache is {} with this write log already", fmt_size(old_size)));
    }
    let new_text = set_settings(
        &old_text,
        &[
            ("cache_path", new_path.display().to_string()),
            ("cache_size", r.cache_size.to_string()),
            ("log_size", log_size.to_string()),
        ],
    );
    let new_cfg = Config::parse(&new_text, &conf).map_err(|e| format!("the new settings are not valid: {e}"))?;
    if new_cfg.cache_path != new_path {
        return Err("the cache's path cannot be named in the settings (a # in a folder's name?)".into());
    }

    let running = systemd::unit_state(&i.service) == "active";
    step("Unmounting the drive");
    let mounted = unmount_units(&i.service, &r.name)?;
    if !running {
        step("Starting the drive, to write everything back");
        systemd::start_units(&cfg, std::slice::from_ref(&i.service))?;
    }
    step(&format!("Writing everything back to the {} and releasing the volume", cfg.backend.place()));
    if let Err(e) = crate::serve::detach(&with_conf(&conf, &[])) {
        if running {
            let units: Vec<String> = std::iter::once(i.service.clone()).chain(mounted.iter().cloned()).collect();
            if let Err(e) = systemd::start_units(&cfg, &units) {
                println!("Could not mount the drive again: {e}");
            }
        }
        return Err(e);
    }

    step(&format!("Making a new {} cache on {}", fmt_size(r.cache_size), disk.root));
    if !same_disk {
        make_dir(new_path.parent().unwrap_or(Path::new(&disk.root)), 0o700)?;
    }
    rewrite(&conf, &new_text)?;
    // As it was: served, and mounted where it was.
    let restart = |cfg: &Config| {
        if running {
            step("Mounting the drive again");
            let units: Vec<String> = std::iter::once(i.service.clone()).chain(mounted.iter().cloned()).collect();
            systemd::start_units(cfg, &units)
        } else {
            Ok(())
        }
    };
    if let Err(e) = crate::admin::cache_create(&with_conf(&conf, &["--replace"])) {
        println!("Could not make the new cache: {e}");
        step("Putting the old settings back");
        if let Err(e) = rewrite(&conf, &old_text) {
            println!("Could not write {}: {e}", conf.display());
        }
        if !same_disk {
            let _ = fs::remove_file(&new_path);
        }
        // Everything is on the NAS: an empty cache of the old size will do
        // where the old one is gone.
        if !cfg.cache_path.exists() {
            if let Err(e) = crate::admin::cache_create(&with_conf(&conf, &[])) {
                println!("Could not make a cache of the old size either: {e}");
            }
        }
        if let Err(e) = restart(&cfg) {
            println!("Could not mount the drive again: {e}");
        }
        return Err(format!("cannot make the new cache: {e}"));
    }
    if !same_disk {
        match fs::remove_file(&cfg.cache_path) {
            Ok(()) => println!("Deleted the old cache {}.", cfg.cache_path.display()),
            Err(e) => println!("Could not delete the old cache {}: {e}", cfg.cache_path.display()),
        }
        if let Some(d) = cfg.cache_path.parent().filter(|d| d.file_name().is_some_and(|n| n == "cachedisk")) {
            remove_empty_dir(d);
        }
    }
    restart(&new_cfg)?;
    Ok(format!(
        "the cache of {} is now {} on {}, empty: it fills again as the drive is used",
        r.name,
        fmt_size(r.cache_size),
        disk.root
    ))
}

pub(super) fn grow(r: &NameRequest) -> Result<String, String> {
    step("Finding the drive");
    must_be_root()?;
    systemd::must_have_systemd()?;
    let (i, conf) = find(&r.name)?;
    let cfg = Config::load(&conf)?;
    let c = with_conf(&conf, &[]);
    let at = systemd::our_mount_units(&i.service).first().and_then(|m| systemd::mount_point(m));
    let running = systemd::unit_state(&i.service) == "active";
    if running {
        step("Unmounting the drive");
        unmount_units(&i.service, &r.name)?;
        stop_drive(&cfg, &i.service)?;
    }
    let place = cfg.backend.place();
    step(&format!("Growing the drive to fill its volume on the {place}"));
    if let Err(e) = crate::admin::image_grow(&c) {
        if running {
            if let Err(e) = start_drive(&cfg, &i.service) {
                println!("Could not mount the drive again: {e}");
            }
        }
        return Err(e);
    }
    step(if at.is_some() { "Mounting the drive" } else { "Starting the drive" });
    start_drive(&cfg, &i.service)?;
    let grown = match &at {
        None => {
            println!("The drive is not mounted here: grow its file system where it is used.");
            false
        }
        Some(at) => {
            step("Growing its file system");
            let (fs_type, dev) =
                mount_of(at).ok_or_else(|| format!("the drive grew, but {} is not mounted", at.display()))?;
            let (name, args): (&str, Vec<String>) = match fs_type.as_str() {
                "ext4" | "ext3" | "ext2" => ("resize2fs", vec![dev]),
                "xfs" => ("xfs_growfs", vec![at.display().to_string()]),
                other => return Err(format!("the drive grew, but cachedisk does not grow {other} file systems")),
            };
            let program = tool(name).ok_or_else(|| format!("the drive grew, but {name} is not installed"))?;
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            run(&program, &args).map_err(|e| format!("the drive grew, but its file system did not: {e}"))?;
            true
        }
    };
    if !running {
        step("Unmounting the drive again");
        unmount_units(&i.service, &r.name)?;
        stop_drive(&cfg, &i.service)?;
    }
    Ok(if grown {
        format!("the drive {} and its file system now fill its volume on the {place}", r.name)
    } else {
        format!("the drive {} now fills its volume on the {place}", r.name)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn through_pkexec_only_the_packaged_setup_erase_erases() {
        // From a terminal (sudo), the request decides.
        assert!(erase_rule(false, false, false).0);
        assert!(erase_rule(false, true, false).0);
        // Plain setup's prompt never says that it erases.
        assert_eq!(erase_rule(true, false, true), (false, "erasing it needs cachedisk setup-erase"));
        // setup-erase's own prompt does; polkit's generic one may not.
        assert!(erase_rule(true, true, true).0);
        let (may, needs) = erase_rule(true, true, false);
        assert!(!may);
        assert!(needs.contains("sudo cachedisk setup-erase in a terminal"), "{needs}");
    }

    #[test]
    fn mount_points_stay_out_of_the_systems_folders() {
        let home = Account { name: "alice".into(), uid: 1000, gid: 1000, home: "/srv/people/alice".into() };
        for (at, why) in [
            ("/", "full path"),
            ("/mnt/", "full path"),
            ("/mnt//x", "full path"),
            ("/mnt/../etc", "full path"),
            ("/etc/media", "system's folders"),
            ("/usr/local/media", "system's folders"),
            ("/home/alice/media", "system's folders"),
            ("/lib64/x", "system's folders"),
            ("/var/media", "system's folders"),
            ("/srv/people/alice/media", "home folder"),
            ("/mnt/a%b", "control character"),
            ("/mnt/a\nb", "control character"),
            ("/mnt/a\"b", "control character"),
        ] {
            let e = check_mount_point(Path::new(at), Some(&home)).unwrap_err();
            assert!(e.contains(why), "{at:?}: {e}");
        }
        // Folders others can change are no place for root's mounts.
        let dir = std::env::temp_dir().join(format!("cachedisk-mnt-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        if !dir.starts_with("/tmp") && !dir.starts_with("/var") {
            let e = check_mount_point(&dir.join("x"), None).unwrap_err();
            assert!(e.contains("someone other than root"), "{e}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_new_folder_under_roots_folders() {
        if !is_root() {
            return;
        }
        let top = PathBuf::from(format!("/cachedisk-test-{}", std::process::id()));
        fs::create_dir(&top).unwrap();
        fs::set_permissions(&top, fs::Permissions::from_mode(0o755)).unwrap();
        let (real, make) = check_mount_point(&top.join("a/b"), None).unwrap();
        assert_eq!(real, top.join("a/b"));
        assert_eq!(make, [top.join("a"), top.join("a/b")]);
        // A folder there must be empty.
        fs::create_dir(top.join("a")).unwrap();
        fs::write(top.join("a/f"), "x").unwrap();
        assert!(check_mount_point(&top.join("a"), None).unwrap_err().contains("not empty"));
        assert!(check_mount_point(&top.join("a/f"), None).unwrap_err().contains("not a folder"));
        fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn file_systems_by_their_start() {
        let mut head = vec![0u8; 4096];
        assert_eq!(probe(&head), None);
        head[0x438] = 0x53;
        head[0x439] = 0xEF;
        assert_eq!(probe(&head), Some(FileSystem::Ext4));
        let mut head = vec![0u8; 4096];
        head[..4].copy_from_slice(b"XFSB");
        assert_eq!(probe(&head), Some(FileSystem::Xfs));
        // NTFS, as Windows makes it on a cachedisk drive: GPT first.
        let mut head = vec![0u8; 4096];
        head[510] = 0x55;
        head[511] = 0xAA;
        head[512..520].copy_from_slice(b"EFI PART");
        assert_eq!(probe(&head), None);
    }

    #[test]
    fn the_device_from_the_status_files_drive_line() {
        assert_eq!(device_of("/dev/nbd0 (not mounted)"), Some("/dev/nbd0"));
        assert_eq!(device_of("/dev/nbd12 mounted at /srv/media, /mnt/x"), Some("/dev/nbd12"));
        assert_eq!(device_of("/dev/nbd3"), Some("/dev/nbd3"));
        assert_eq!(device_of("logged in, disk 5"), None);
        assert_eq!(device_of(""), None);
    }

    #[test]
    fn caches_go_beside_the_system_or_on_their_own_disk() {
        assert_eq!(cache_folder("/"), Path::new("/var/lib/cachedisk"));
        assert_eq!(cache_folder("/mnt/fast"), Path::new("/mnt/fast/cachedisk"));
    }

    #[test]
    fn systemctl_refusals_are_said_plainly() {
        let e = plainly("systemctl failed: Failed to start x.mount: Interactive authentication required.".into(), "m");
        assert!(e.starts_with("this account may not mount") && e.contains("allow-mount m"), "{e}");
        assert_eq!(plainly("other".into(), "m"), "other");
    }
}
