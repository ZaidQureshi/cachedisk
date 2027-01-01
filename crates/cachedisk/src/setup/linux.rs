//! `setup`, `remove`, `mount`, `unmount`, `allow-mount`, `resize-cache` and
//! `grow` on Linux, under systemd. They run as root (the app runs them
//! through pkexec), except `mount` and `unmount`, which an account that the
//! drive's `mount_users` setting names runs as itself: polkit lets it start
//! and stop the drive's units (see systemd.rs). A drive's settings go in
//! /etc/cachedisk, readable by everyone (its NAS secret goes in a file of
//! its own, root's alone); its cache in /var/lib/cachedisk on the root file
//! system, else in a folder `cachedisk` at the top of the file system
//! asked for.

use super::common::*;
use super::*;
use crate::accounts::{self, Account};
use crate::config::{account_name, Config};
use crate::localdisks::mounts;
use crate::rootfiles::{check_root_only, must_be_root, write_atomic};
use crate::status::{self, read_status};
use crate::systemd;
use cachedisk_engine::format;
use std::fs;
use std::io::{Read, Write as _};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

const CONF_DIR: &str = "/etc/cachedisk";
/// For caches on the root file system.
const VAR_DIR: &str = "/var/lib/cachedisk";
/// No set-user-ID programs or device files from a drive; x-gvfs-show: file managers show it.
const MOUNT_OPTIONS: &str = "nosuid,nodev,x-gvfs-show";
/// The first folders of paths a drive is never mounted under: the system's own (and lib, lib64 and the like),
/// and home folders.
const SYSTEM_FOLDERS: [&str; 14] =
    ["bin", "boot", "dev", "etc", "home", "proc", "root", "run", "sbin", "snap", "sys", "tmp", "usr", "var"];

fn is_root() -> bool {
    must_be_root().is_ok()
}

/// The account that asked for this run through pkexec or sudo; `None` from a root shell.
fn asker() -> Result<Option<Account>, String> {
    let Some(uid) = accounts::asker_uid() else { return Ok(None) };
    let account = accounts::by_uid(uid)?;
    account.map(Some).ok_or_else(|| format!("the account (uid {uid}) that asked is not in the account database"))
}

pub(super) fn cache_folder(root: &str) -> PathBuf {
    if root == "/" {
        VAR_DIR.into()
    } else {
        Path::new(root).join("cachedisk")
    }
}

/// Makes a folder in one that is there; false if something has its name.
fn make_dir(dir: &Path, mode: u32) -> Result<bool, String> {
    if fs::symlink_metadata(dir).is_ok() {
        return Ok(false);
    }
    fs::DirBuilder::new().mode(mode).create(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    // Again, for what the umask took away.
    fs::set_permissions(dir, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("cannot set the permissions of {}: {e}", dir.display()))?;
    Ok(true)
}

fn write_new(path: &Path, text: &str, mode: u32) -> Result<(), String> {
    let mut how = fs::OpenOptions::new();
    how.write(true).create_new(true).mode(mode);
    let mut f = how.open(path).map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    f.set_permissions(fs::Permissions::from_mode(mode))
        .and_then(|()| f.write_all(text.as_bytes()))
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Keeps the settings file's mode.
fn rewrite(conf: &Path, text: &str) -> Result<(), String> {
    let mode = fs::metadata(conf).map_or(0o644, |m| m.permissions().mode() & 0o7777);
    write_atomic(conf, text.as_bytes(), mode)
}

fn mounted_on(at: &Path) -> bool {
    mounts().iter().any(|(m, _, _)| Path::new(m) == at)
}

/// Checks where a drive is to be mounted: root's service does it, so only root may be able to change the folders
/// above, and a folder that is there must be empty. Returns the path without links, and the folders to make, top
/// first.
fn check_mount_point(at: &Path, asker: Option<&Account>) -> Result<(PathBuf, Vec<PathBuf>), String> {
    let s = at.to_str().ok_or("mount_at must be text")?;
    let bad = |why: &str| format!("cannot mount the drive at {s}: {why}");
    let mut names = s.split('/').skip(1);
    if names.clone().any(|n| matches!(n, "" | "." | "..")) {
        return Err(bad("give a full path such as /mnt/media, without . or .., and without / at the end"));
    }
    if s.len() > 200 || s.contains(|c: char| c.is_control() || "%\\\"".contains(c)) {
        return Err(bad("the path is longer than 200 bytes, or holds a control character, %, \\ or \""));
    }
    let first = names.next().unwrap_or("");
    if SYSTEM_FOLDERS.contains(&first) || first.starts_with("lib") {
        return Err(bad(&format!("/{first} is one of the system's folders; use /mnt or /srv, say")));
    }
    // Some system accounts have / for a home.
    if asker.is_some_and(|a| a.home.as_os_str().len() > 1 && at.starts_with(&a.home)) {
        return Err(bad("that is in a home folder; use /mnt or /srv, say"));
    }
    let mut make: Vec<PathBuf> =
        at.ancestors().take_while(|p| fs::symlink_metadata(p).is_err()).map(Path::to_path_buf).collect();
    make.reverse();
    let have = at.ancestors().nth(make.len()).ok_or("no folder above the mount point")?;
    let real = fs::canonicalize(have).map_err(|e| format!("{}: {e}", have.display()))?;
    check_root_only(&real, "the mount point").map_err(|e| bad(&e))?;
    if make.is_empty() {
        let look = |e: std::io::Error| format!("{s}: {e}");
        if !fs::symlink_metadata(at).map_err(look)?.is_dir() {
            return Err(bad("that is not a folder"));
        }
        if fs::read_dir(at).map_err(look)?.next().is_some() {
            return Err(bad("the folder is not empty"));
        }
        if mounted_on(at) {
            return Err(bad("something is mounted there"));
        }
    }
    // Not joined with an empty rest, which would add a / at the end.
    let real = at.strip_prefix(have).into_iter().flatten().fold(real, |p, name| p.join(name));
    Ok((real, make))
}

/// A file system tool, from where root's tools are.
fn tool(name: &str) -> Option<PathBuf> {
    ["/usr/sbin", "/sbin", "/usr/bin", "/bin"].iter().map(|d| Path::new(d).join(name)).find(|p| p.is_file())
}

fn mkfs(fs: FileSystem) -> Result<PathBuf, String> {
    let name = format!("mkfs.{}", fs.name().to_ascii_lowercase());
    let package = if fs == FileSystem::Xfs { "xfsprogs" } else { "e2fsprogs" };
    tool(&name).ok_or_else(|| format!("{name} is not installed (the {package} package has it)"))
}

fn run(program: &Path, args: &[&str]) -> Result<(), String> {
    let out =
        Command::new(program).args(args).output().map_err(|e| format!("cannot run {}: {e}", program.display()))?;
    if out.status.success() {
        return Ok(());
    }
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    Err(format!("{} failed: {}", program.display(), text.trim()))
}

/// The first MiB.
fn read_head(dev: &str) -> Result<Vec<u8>, String> {
    let mut f = fs::File::open(dev).map_err(|e| format!("cannot open {dev}: {e}"))?;
    let mut buf = vec![0u8; 1 << 20];
    f.read_exact(&mut buf).map_err(|e| format!("cannot read {dev}: {e}"))?;
    Ok(buf)
}

/// The file system that a disk starts with, if it is one that setup mounts.
fn probe(head: &[u8]) -> Option<FileSystem> {
    if head.get(0x438..0x43A) == Some(&[0x53, 0xEF]) {
        return Some(FileSystem::Ext4);
    }
    head.starts_with(b"XFSB").then_some(FileSystem::Xfs)
}

/// From a status file's drive line: `/dev/nbd0 (not mounted)`, `/dev/nbd0 mounted at /mnt/a`.
fn device_of(drive: &str) -> Option<&str> {
    drive.split(' ').next().filter(|d| d.starts_with("/dev/nbd"))
}

/// systemctl for any account: one without the right gets an error, not a question for a password.
fn systemctl(args: &[&str]) -> Result<(), String> {
    systemd::systemctl(&[&["--no-ask-password"], args].concat())
}

/// Makes systemctl's error plain where it means that this account needs a password.
fn plainly(e: String, name: &str) -> String {
    if !e.contains("Interactive authentication required") && !e.contains("Access denied") {
        return e;
    }
    format!(
        "this account may not mount and unmount the drive {name} without a password (sudo cachedisk allow-mount \
         {name} lets it)"
    )
}

/// `name (process N)` for each program that uses files under `at`, as far as this account can see.
fn holders(at: &Path) -> Vec<String> {
    let links_there = |p: PathBuf| fs::read_link(p).is_ok_and(|l| l.starts_with(at));
    let holder = |entry: fs::DirEntry| {
        let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
        let dir = entry.path();
        let maps_there =
            |text: String| text.lines().any(|l| l.find('/').is_some_and(|i| Path::new(&l[i..]).starts_with(at)));
        let uses = ["cwd", "root", "exe"].iter().any(|k| links_there(dir.join(k)))
            || fs::read_dir(dir.join("fd")).is_ok_and(|fds| fds.flatten().any(|f| links_there(f.path())))
            || fs::read_to_string(dir.join("maps")).is_ok_and(maps_there);
        let name = || fs::read_to_string(dir.join("comm")).unwrap_or_default();
        uses.then(|| format!("{} (process {pid})", name().trim()))
    };
    let mut out: Vec<String> = fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(holder).collect();
    out.sort();
    out
}

/// Where the first of the drive's mount units mounts it.
fn mount_point(service: &str) -> Option<PathBuf> {
    systemd::mount_point(systemd::our_mount_units(service).first()?)
}

/// Unmounts the drive, unless something uses it. Returns the mount units that this stopped.
fn unmount_units(service: &str, name: &str) -> Result<Vec<String>, String> {
    let mut stopped = Vec::new();
    for m in systemd::our_mount_units(service) {
        if matches!(systemd::unit_state(&m).as_str(), "inactive" | "failed" | "") {
            continue;
        }
        let at = systemd::mount_point(&m).unwrap_or_default();
        if let Err(e) = systemctl(&["stop", &m]) {
            // The drive stays mounted, but the unit would stay failed.
            let _ = systemctl(&["reset-failed", &m]);
            let e = plainly(e, name);
            if e.starts_with("this account") {
                return Err(e);
            }
            let who = holders(&at).join(", ");
            let (by, them) = match who.as_str() {
                "" => (" (by a program of another account?)".into(), "it"),
                who => (format!(" by {who}"), "them"),
            };
            return Err(format!("the drive is in use at {}{by}; close {them} and try again", at.display()));
        }
        println!("Unmounted {}.", at.display());
        stopped.push(m);
    }
    Ok(stopped)
}

fn is_stopped(service: &str) -> bool {
    matches!(systemd::unit_state(service).as_str(), "inactive" | "failed")
}

/// Stops the unmounted drive's service, as `cachedisk stop` does. An account that is not root starts the unit
/// with the drive's stop request, as the permission rule allows.
fn stop_drive(cfg: &Config, service: &str) -> Result<(), String> {
    if is_stopped(service) {
        println!("It is not running.");
        return Ok(());
    }
    if is_root() {
        return crate::serve::stop_and_wait(cfg).map(|_| ());
    }
    let stop = systemd::stop_unit_name(cfg);
    let conf = cfg.file.display();
    if !systemd::unit_path(&stop).exists() {
        return Err(format!(
            "the drive was installed by an older cachedisk, without its stop request: sudo cachedisk service install \
             -c {conf} adds it"
        ));
    }
    let asked = status::unix_ms(SystemTime::now());
    systemctl(&["start", &stop]).map_err(|e| plainly(e, &cfg.name))?;
    // systemd sees the service end a moment after it does.
    let t = Instant::now();
    while !is_stopped(service) {
        if let Some(why) = crate::serve::refusal(cfg, asked) {
            return Err(format!("the drive did not stop: {why}"));
        }
        if t.elapsed() > Duration::from_secs(10) {
            return Err(format!("the drive did not stop; see cachedisk status -c {conf}"));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

fn units_of(service: &str) -> Vec<String> {
    [vec![service.to_string()], systemd::our_mount_units(service)].concat()
}

/// Starts and mounts the drive.
fn start_drive(cfg: &Config, service: &str) -> Result<(), String> {
    systemd::start_units(cfg, &units_of(service)).map_err(|e| plainly(e, &cfg.name))
}

pub(super) fn mount(r: &NameRequest) -> Result<String, String> {
    step("Finding the drive");
    systemd::must_have_systemd()?;
    let (i, conf) = find(&r.name)?;
    let cfg = Config::load(&conf)?;
    let at = mount_point(&i.service);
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
    let name = account_name(&account.name)?;
    step(&format!("Letting {name} mount and unmount the drive without a password"));
    let text = fs::read_to_string(&conf).map_err(|e| format!("cannot read {}: {e}", conf.display()))?;
    let mut cfg = Config::parse(&text, &conf)?;
    if cfg.mount_users.contains(&name) {
        println!("The drive's mount_users names {name} already.");
    } else {
        cfg.mount_users.push(name.clone());
        let new_text = set_settings(&text, &[("mount_users", cfg.mount_users.join(", "))]);
        cfg = Config::parse(&new_text, &conf).map_err(|e| format!("the new settings are not valid: {e}"))?;
        rewrite(&conf, &new_text)?;
        println!("Added {name} to the drive's mount_users in {}.", conf.display());
    }
    systemd::update_mount_permissions(&cfg)?;
    // For a drive that runs. Its control channel checks each account itself.
    let socket = crate::control::channel_name(&cfg);
    if Path::new(&socket).exists() {
        if let Err(e) = fs::set_permissions(&socket, fs::Permissions::from_mode(0o666)) {
            println!("Could not open {socket} to {name} ({e}): prefetch asks for a password until the drive restarts.");
        }
    }
    Ok(format!("{name} can mount and unmount the drive {} without a password", r.name))
}

/// Whether setup may erase a volume that holds data, and if not, what could. Through pkexec, its password prompt
/// has to say so: that takes setup-erase, and the packaged program, the only one with a prompt of its own
/// (`own_prompt`).
fn erase_rule(through_pkexec: bool, erase_command: bool, own_prompt: bool) -> (bool, &'static str) {
    if !through_pkexec {
        return (true, "");
    }
    match (erase_command, own_prompt) {
        (true, true) => (true, ""),
        (false, _) => (false, "erasing it needs cachedisk setup-erase"),
        (true, false) => (
            false,
            "only the packaged /usr/bin/cachedisk erases it through pkexec, as only its password prompt says so: \
             erase it with sudo cachedisk setup-erase in a terminal",
        ),
    }
}

pub(super) fn setup(r: &SetupRequest, erase_command: bool) -> Result<String, String> {
    or_undo(|done| setup_steps(r, erase_command, done))
}

fn setup_steps(r: &SetupRequest, erase_command: bool, done: &mut Vec<Undo>) -> Result<String, String> {
    step("Checking the request");
    must_be_root()?;
    systemd::must_have_systemd()?;
    let asker = asker()?;
    let dir = Path::new(CONF_DIR);
    let conf = dir.join(format!("{}.conf", r.name));
    let configs = other_drives(r, &conf)?;
    let disk = cache_disk(r)?;
    let (mount_at, make) = check_mount_point(Path::new(&r.mount_at), asker.as_ref())?;
    let at = mount_at.display().to_string();
    if systemd::mount_unit_exists(&mount_at) {
        return Err(format!("another drive is mounted at {at} when it runs"));
    }
    if r.format {
        mkfs(r.file_system)?;
    }
    let cache = cache_path(&disk, &r.name);
    let volume = r.volume.settings(dir, &r.name);
    check_none_exist([&*cache].into_iter().chain(secret_files(&volume)))?;
    let mount_users = match asker.as_ref().map(|a| account_name(&a.name)) {
        Some(Ok(n)) => format!("mount_users = {n}\n"),
        Some(Err(e)) => {
            println!("Mounting the drive asks for a password: {e}.");
            String::new()
        }
        None => String::new(),
    };
    let (cfg, text) = new_settings(r, &conf, &volume, &cache, ["frontend = nbd\n", &mount_users], None)?;

    r.volume.start()?;

    step("Writing the drive's settings");
    let mut folder = |dir: &Path, mode| {
        if make_dir(dir, mode)? {
            done.push(Undo::Dir(dir.into()));
        }
        Ok::<_, String>(())
    };
    folder(dir, 0o755)?;
    check_root_only(dir, "the settings folder")?;
    folder(&cache_folder(&disk.root), 0o700)?;
    for (file, secret) in &volume.files {
        write_new(file, secret, 0o600)?;
        done.push(Undo::File(file.clone()));
    }
    write_new(&conf, &text, 0o644)?;
    done.push(Undo::File(conf.clone()));
    println!("Wrote {}.", conf.display());
    // Not left to the service: undoing takes them away again.
    for d in &make {
        make_dir(d, 0o755)?;
        done.push(Undo::Dir(d.clone()));
    }

    let (may_erase, erase_needs) = erase_rule(accounts::through_pkexec(), erase_command, accounts::own_prompt());
    reach(r, &cache, &configs, may_erase, &|_| Ok(()), done)?;
    let (nas, desc) = crate::admin::open_nas(&cfg, false)?;
    println!("The {}: {desc}.", cfg.backend.noun());
    let state = format::read_image(&*nas);
    drop(nas);
    if is_new(r, &cfg, &state, may_erase, erase_needs)? {
        format_volume(r, &conf)?;
    }

    create_cache(r, &disk, &cache, &conf, done)?;

    step("Installing and starting the drive's service");
    // What the service leaves goes after it.
    let left = [cfg.status_path.clone(), cfg.log_path.clone(), crate::control::channel_name(&cfg).into()];
    done.extend(left.map(Undo::File));
    done.push(Undo::Service(conf.clone()));
    systemd::command(&with_conf(&conf, &["install", "--start"]))?;
    // From now on the service keeps the volume ready.
    done.retain(|u| !matches!(u, Undo::Volume(_)));

    let st = read_status(&cfg.status_path)?;
    let dev = st.get("drive").and_then(|d| device_of(d)).ok_or("the service does not say which device the drive is")?;
    let head = read_head(dev)?;
    let is_blank = head.iter().all(|&b| b == 0);
    let file_system = if is_blank { Some(r.file_system) } else { probe(&head) };
    let service = systemd::unit_name(&cfg);
    let link = systemd::device_link(&cfg);
    match file_system {
        Some(fs) if is_blank => make_file_system(fs, dev, &r.label, asker.as_ref())?,
        Some(fs) => println!("The drive holds an {} file system: keeping it.", fs.name()),
        None => println!(
            "The drive holds no ext4 or XFS file system (one made on Windows, say): it is served as {link}, and not \
             mounted."
        ),
    }
    if file_system.is_some() {
        step(&format!("Mounting the drive at {at}"));
        systemd::command(&with_conf(&conf, &["install", "--mount", &at, "--mount-options", MOUNT_OPTIONS]))?;
        // mkfs.ext4 has given a new file system its owner.
        if let (true, Some(FileSystem::Xfs), Some(a)) = (is_blank, file_system, &asker) {
            std::os::unix::fs::chown(&mount_at, Some(a.uid), Some(a.gid))
                .map_err(|e| format!("cannot give {at} to {}: {e}", a.name))?;
        }
    } else {
        for d in make.iter().rev() {
            let _ = fs::remove_dir(d);
        }
    }
    if !r.at_startup {
        let units = units_of(&service);
        let args: Vec<&str> = ["disable", "--quiet"].into_iter().chain(units.iter().map(String::as_str)).collect();
        systemd::systemctl(&args)?;
        println!("It mounts when asked, not at startup.");
    }
    Ok(match file_system {
        Some(_) => format!("the drive {} is set up and mounted at {at}", r.name),
        None => {
            format!("the drive {} is set up and served as {link}; it holds no file system that setup mounts", r.name)
        }
    })
}

fn make_file_system(fs: FileSystem, dev: &str, label: &str, owner: Option<&Account>) -> Result<(), String> {
    let mkfs = mkfs(fs)?;
    step(&format!("Making an {} file system on the drive", fs.name()));
    let owner = owner.map(|a| format!("root_owner={}:{},", a.uid, a.gid)).unwrap_or_default();
    let options = format!("{owner}nodiscard");
    let mut args = match fs {
        // -m 0: no blocks kept for root, as the drive holds data, not a system.
        FileSystem::Ext4 => vec!["-q", "-m", "0", "-E", &options],
        _ => vec!["-q", "-K"],
    };
    if !label.is_empty() {
        args.extend(["-L", label]);
    }
    args.push(dev);
    run(&mkfs, &args)
}

/// Takes away a folder that setup made, once nothing is in it or mounted on it.
fn remove_empty_dir(dir: &Path) {
    let empty = fs::read_dir(dir).is_ok_and(|mut d| d.next().is_none());
    if empty && !mounted_on(dir) && fs::remove_dir(dir).is_ok() {
        println!("Deleted the empty folder {}.", dir.display());
    }
}

/// The same for the folder a cache was in, if it is cachedisk's.
fn remove_cache_dir(cfg: &Config) {
    if let Some(d) = cfg.cache_path.parent().filter(|d| d.ends_with("cachedisk")) {
        remove_empty_dir(d);
    }
}

/// Starts an unmounted drive that does not run, as writing everything back takes a running one.
fn start_to_write_back(cfg: &Config, service: &str) -> Result<(), String> {
    step("Starting the drive, to write everything back");
    systemd::start_units(cfg, &[service.to_string()])
}

/// Takes the unmounted drive away once everything is written back.
fn write_back(conf: &Path, place: &str) -> Result<(), String> {
    step(&format!("Writing everything back to the {place} and releasing the volume"));
    crate::serve::detach(&with_conf(conf, &[]))
}

pub(super) fn remove(r: &RemoveRequest) -> Result<String, String> {
    step("Finding the drive");
    must_be_root()?;
    systemd::must_have_systemd()?;
    let installed = systemd::installed()?;
    let (i, conf) = find_in(&installed, &r.name)?;
    let cfg = Config::load(&conf)?;
    let place = cfg.backend.place();
    let points: Vec<_> = systemd::our_mount_units(&i.service).iter().filter_map(|m| systemd::mount_point(m)).collect();
    step("Unmounting the drive");
    unmount_units(&i.service, &r.name)?;
    if systemd::unit_state(&i.service) != "active" {
        start_to_write_back(&cfg, &i.service)?;
    }
    write_back(&conf, place)?;
    step("Removing the drive's service");
    systemd::command(&with_conf(&conf, &["uninstall"]))?;
    delete_drive(r, &cfg, &installed);
    points.iter().for_each(|p| remove_empty_dir(p));
    remove_cache_dir(&cfg);
    Ok(removed(&r.name, place))
}

pub(super) fn resize_cache(r: &ResizeRequest) -> Result<String, String> {
    step("Checking the request");
    must_be_root()?;
    systemd::must_have_systemd()?;
    let new = Resize::check(r)?;
    let (cfg, conf, service) = (&new.cfg, &new.conf, &new.drive.service);

    let running = systemd::unit_state(service) == "active";
    step("Unmounting the drive");
    let mounted = unmount_units(service, &r.name)?;
    if !running {
        start_to_write_back(cfg, service)?;
    }
    let units = [vec![service.clone()], mounted].concat();
    if let Err(e) = write_back(conf, cfg.backend.place()) {
        if running {
            if let Err(e) = systemd::start_units(cfg, &units) {
                println!("Could not mount the drive again: {e}");
            }
        }
        return Err(e);
    }

    new.say_making();
    if !new.same_disk {
        make_dir(&cache_folder(&new.disk.root), 0o700)?;
    }
    rewrite(conf, &new.new_text)?;
    let again = |cfg: &Config| {
        if !running {
            return Ok(());
        }
        step("Mounting the drive again");
        systemd::start_units(cfg, &units)
    };
    new.replace(rewrite, || again(cfg))?;
    if !new.same_disk {
        remove_cache_dir(cfg);
    }
    again(&new.new_cfg)?;
    Ok(new.done(&r.name))
}

pub(super) fn grow(r: &NameRequest) -> Result<String, String> {
    step("Finding the drive");
    must_be_root()?;
    systemd::must_have_systemd()?;
    let (i, conf) = find(&r.name)?;
    let cfg = Config::load(&conf)?;
    let at = mount_point(&i.service);
    let running = systemd::unit_state(&i.service) == "active";
    let stop = || {
        unmount_units(&i.service, &r.name)?;
        stop_drive(&cfg, &i.service)
    };
    if running {
        step("Unmounting the drive");
        stop()?;
    }
    let place = cfg.backend.place();
    grow_volume(&conf, place, || if running { start_drive(&cfg, &i.service) } else { Ok(()) })?;
    step(if at.is_some() { "Mounting the drive" } else { "Starting the drive" });
    start_drive(&cfg, &i.service)?;
    if let Some(at) = &at {
        step("Growing its file system");
        grow_file_system(at)?;
    } else {
        println!("The drive is not mounted here: grow its file system where it is used.");
    }
    if !running {
        step("Unmounting the drive again");
        stop()?;
    }
    Ok(match at {
        Some(_) => format!("the drive {} and its file system now fill its volume on the {place}", r.name),
        None => format!("the drive {} now fills its volume on the {place}", r.name),
    })
}

fn grow_file_system(at: &Path) -> Result<(), String> {
    let (at, fs_type, dev) = mounts()
        .into_iter()
        .rev()
        .find(|(m, _, _)| Path::new(m) == at)
        .ok_or_else(|| format!("the drive grew, but {} is not mounted", at.display()))?;
    let (name, arg) = match fs_type.as_str() {
        "ext4" | "ext3" | "ext2" => ("resize2fs", &dev),
        "xfs" => ("xfs_growfs", &at),
        other => return Err(format!("the drive grew, but cachedisk does not grow {other} file systems")),
    };
    let program = tool(name).ok_or_else(|| format!("the drive grew, but {name} is not installed"))?;
    run(&program, &[arg]).map_err(|e| format!("the drive grew, but its file system did not: {e}"))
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
