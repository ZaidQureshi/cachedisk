//! The Linux service, under systemd: `cachedisk service install`,
//! `uninstall`, `start` and `restart`, and the entry point the unit runs
//! (`cachedisk service-run`). See docs/linux.md, "Run it as a service".
//!
//! The unit starts the drive at boot without holding the boot up while the
//! NAS is away; restarts it after a crash (the next serve takes the device
//! back, so a mount survives); refuses a plain `systemctl stop`, so that
//! nobody pulls the drive by accident (`cachedisk stop` asks the drive and is
//! refused while it is in use); and is stopped by the system at shutdown,
//! after the mount unit that `--mount` adds has unmounted the drive. If
//! something still holds the drive then, serve syncs its file systems
//! through itself and detaches it (SIGTERM means a shutdown here). A udev
//! rule names the drive's device /dev/cachedisk/NAME.
//!
//! The accounts that the drive's `mount_users` setting names mount and
//! unmount it without a password: a polkit rule lets them start and stop
//! its mount unit, start its service, and start its stop request, a unit
//! that runs `cachedisk stop` as root (they cannot stop the service
//! itself: nobody can).

use crate::accounts::{self, Account};
use crate::admin::parse_args;
use crate::config::{Config, Frontend};
use crate::drives::{config_arg, split_systemd, Installed};
use crate::names::Names;
use crate::rootfiles::{check_root_only, install_program, must_be_root, write_atomic};
use crate::serve::{self, Cx, Host};
use crate::shutdown::{self, Mode, Reason};
use crate::status::{self, read_status, State};
use crate::value;
use iscsi_target::{info, logging, warn};
use std::collections::HashMap;
use std::fs;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime};

/// Where `service install` copies the program for the unit.
const BIN: &str = "/usr/local/bin/cachedisk";
/// Where packages put it. The unit then runs that very file, so that it gets the package manager's upgrades.
const PACKAGED: &str = "/usr/bin/cachedisk";

const UNIT_DIR: &str = "/etc/systemd/system";
const RULES_DIR: &str = "/etc/udev/rules.d";
const POLKIT_RULES_DIR: &str = "/etc/polkit-1/rules.d";

/// Each file starts with one of these, which tells it from files of others.
const MARK: &str = "# Written by `cachedisk service install`; `cachedisk service uninstall` removes it.";
/// Of the stop request, which the list of drives must not take for a drive.
const STOP_MARK: &str =
    "# Written by `cachedisk service install` for `cachedisk unmount`; `cachedisk service uninstall` removes it.";
const RULE_MARK: &str = "// Written by `cachedisk service install`; `cachedisk service uninstall` removes it.";
/// Of what `service install` wrote while cachedisk was called nasdisk, up to 0.2.
const OLD_MARK: &str = "# Written by `nasdisk service install`; `nasdisk service uninstall` removes it.";

const DOC: &str = "https://github.com/ZaidQureshi/cachedisk/blob/main/docs/linux.md";
/// The polkit action to start or stop a unit.
const MANAGE_UNITS: &str = "org.freedesktop.systemd1.manage-units";
/// The exit status that has the unit start the program again.
pub(crate) const RESTART_STATUS: i32 = 75;
/// How long `service start` and `restart` wait for the drive.
const START_WAIT: Duration = Duration::from_secs(120);

/// The program that the unit runs.
fn program() -> &'static Path {
    let this = std::env::current_exe().and_then(fs::canonicalize);
    Path::new(if this.is_ok_and(|p| p == Path::new(PACKAGED)) { PACKAGED } else { BIN })
}

pub(crate) fn unit_name(cfg: &Config) -> String {
    format!("cachedisk-{}.service", cfg.name)
}

pub(crate) fn stop_unit_name(cfg: &Config) -> String {
    format!("cachedisk-{}.stop.service", cfg.name)
}

pub(crate) fn unit_path(unit: &str) -> PathBuf {
    Path::new(UNIT_DIR).join(unit)
}

fn rule_path(cfg: &Config) -> PathBuf {
    Path::new(RULES_DIR).join(format!("61-cachedisk-{}.rules", cfg.name))
}

fn polkit_rule_path(cfg: &Config) -> PathBuf {
    Path::new(POLKIT_RULES_DIR).join(format!("49-cachedisk-{}.rules", cfg.name))
}

/// What the udev rule names the drive's device.
pub(crate) fn device_link(cfg: &Config) -> String {
    format!("/dev/cachedisk/{}", cfg.name)
}

/// systemd's name for a path, as `systemd-escape --path` gives it; `None` unless it is absolute, normalized and
/// not /.
fn escape_path(at: &Path) -> Option<String> {
    let s = at.to_str()?.strip_prefix('/')?;
    if s.split('/').any(|c| matches!(c, "" | "." | "..")) {
        return None;
    }
    let mut out = String::new();
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'/' => out.push('-'),
            b':' | b'_' => out.push(b.into()),
            b'.' if i > 0 => out.push('.'),
            _ if b.is_ascii_alphanumeric() => out.push(b.into()),
            _ => out += &format!("\\x{b:02x}"),
        }
    }
    Some(out)
}

fn mount_unit_name(at: &Path) -> Result<String, String> {
    let name = escape_path(at).ok_or_else(|| {
        format!("{}: the mount point must be an absolute path, other than /, without . or ..", at.display())
    })?;
    Ok(name + ".mount")
}

/// The path of [`device_dropin`].
fn device_dropin_path(cfg: &Config) -> Result<PathBuf, String> {
    let unit = escape_path(Path::new(&device_link(cfg)))
        .ok_or_else(|| format!("{:?} cannot name a device; give the drive another name", cfg.name))?;
    Ok(unit_path(&format!("{unit}.device.d/cachedisk.conf")))
}

/// Lets a mount wait for the drive's device as long as the service waits for the NAS.
fn device_dropin() -> String {
    format!(
        "{MARK}
[Unit]
# The drive's device appears once the service serves it, which may be long
# after boot while the NAS is away. A mount of it waits as long as that
# takes, instead of failing after systemd's usual 90 s.
JobRunningTimeoutSec=infinity
"
    )
}

/// A path in a line of a unit file.
fn quoted(p: &Path) -> String {
    // % starts a specifier of systemd's.
    format!("\"{}\"", p.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%"))
}

fn service_unit(cfg: &Config, exe: &Path, conf: &Path) -> String {
    let after = if cfg.backend.needs_network() {
        "After=sysinit.target network-online.target\nWants=network-online.target"
    } else {
        "After=sysinit.target"
    };
    format!(
        "{MARK}
[Unit]
Description=$disk drive {name}
Documentation={DOC}
# A wait for the {place} must not hold up the boot: no ordering against the
# boot targets, which the default dependencies would add.
DefaultDependencies=no
Requires=sysinit.target
{after}
Conflicts=shutdown.target
Before=shutdown.target
# `cachedisk stop -c FILE` stops the drive, and is refused while it is in
# use. A plain `systemctl stop` is refused; the system still stops the
# drive at shutdown.
RefuseManualStop=yes
StartLimitIntervalSec=120
StartLimitBurst=10

[Service]
Type=notify
NotifyAccess=main
ExecStart={exe} service-run -c {conf}
Restart=on-failure
RestartSec=2
# `cachedisk service restart` exits with this status: a new serve takes the
# device back.
RestartForceExitStatus={RESTART_STATUS}
TimeoutStartSec=infinity
TimeoutStopSec=60
WatchdogSec=60
OOMScoreAdjust=-1000
LimitMEMLOCK=infinity

[Install]
WantedBy=multi-user.target
",
        name = cfg.name,
        place = cfg.backend.place(),
        exe = quoted(exe),
        conf = quoted(conf),
    )
}

fn mount_unit(cfg: &Config, at: &Path, options: &str) -> String {
    format!(
        "{MARK}
[Unit]
Description=$disk drive {name} at {at}
Documentation={DOC}
# Mounted once the drive serves, and never holding up the boot. Wants=,
# not Requires=: systemd would unmount and mount again at every automatic
# restart of a unit this one requires, and a restart of the drive's
# service (after a crash, or in place) leaves the mount as it is.
DefaultDependencies=no
Wants={unit}
After={unit}
Conflicts=umount.target
Before=umount.target

[Mount]
What={what}
Where={at}
Options={options}

[Install]
WantedBy=multi-user.target
",
        name = cfg.name,
        at = at.display(),
        unit = unit_name(cfg),
        what = device_link(cfg),
    )
}

/// The stop request never fails, so that a refusal leaves no failed unit behind: `cachedisk unmount` reads from
/// the status file how it went.
fn stop_unit(cfg: &Config, exe: &Path, conf: &Path) -> String {
    format!(
        "{STOP_MARK}
[Unit]
Description=Stop the $disk drive {name}
Documentation={DOC}
# Started by `cachedisk unmount` once the drive is unmounted, by root or by
# an account that the drive's mount_users setting names (the permission
# rule lets them start this unit, not stop the drive's service).
DefaultDependencies=no
StartLimitIntervalSec=0

[Service]
Type=oneshot
ExecStart=-{exe} stop -c {conf}
TimeoutStartSec=150
",
        name = cfg.name,
        exe = quoted(exe),
        conf = quoted(conf),
    )
}

/// A JavaScript string literal.
fn js_string(s: &str) -> String {
    let mut out = String::from('"');
    for c in s.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            // JavaScript takes the last two for line ends.
            _ if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => out += &format!("\\u{:04x}", c as u32),
            _ => out.push(c),
        }
    }
    out + "\""
}

/// Simple on purpose: a rule that fails makes polkit refuse everything.
fn polkit_rule(cfg: &Config, mounts: &[String]) -> String {
    let users: Vec<String> = cfg.mount_users.iter().map(|u| js_string(u)).collect();
    let mount = |m: &String| {
        let m = js_string(m);
        format!("(unit == {m} && (verb == \"start\" || verb == \"stop\" || verb == \"reset-failed\"))")
    };
    let start = |u| format!("(unit == {} && verb == \"start\")", js_string(u));
    let mut cases: Vec<String> = mounts.iter().map(mount).collect();
    cases.extend([start(&unit_name(cfg)), start(&stop_unit_name(cfg))]);
    format!(
        "{RULE_MARK}
// Lets the accounts that the $disk drive {name}'s mount_users setting
// names mount and unmount it without a password.
polkit.addRule(function(action, subject) {{
    if (action.id != \"{MANAGE_UNITS}\" || [{users}].indexOf(subject.user) < 0) {{
        return polkit.Result.NOT_HANDLED;
    }}
    var unit = action.lookup(\"unit\"), verb = action.lookup(\"verb\");
    if ({cases}) {{
        return polkit.Result.YES;
    }}
    return polkit.Result.NOT_HANDLED;
}});
",
        name = cfg.name,
        users = users.join(", "),
        cases = cases.join(" ||\n        "),
    )
}

/// Whether this version of polkit reads rules in JavaScript: 0.106 and later do. 121 followed 0.120.
fn polkit_takes_rules(version: &str) -> bool {
    let mut parts = version.trim().split('.').map(|p| p.parse::<u32>().ok());
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(0), minor) => minor >= Some(106),
        (major, _) => major.is_some(),
    }
}

/// Why this system takes no polkit rule, if it does not.
fn no_polkit_rules() -> Option<String> {
    let Ok(out) = Command::new("pkaction").arg("--version").output() else {
        return Some("polkit is not installed".into());
    };
    // It says "pkaction version 124".
    let text = String::from_utf8_lossy(&out.stdout);
    let version = text.split_whitespace().last().unwrap_or_default();
    if !polkit_takes_rules(version) {
        return Some(format!("polkit {version} is older than 0.106, which reads rules"));
    }
    (!Path::new(POLKIT_RULES_DIR).is_dir()).then(|| format!("{POLKIT_RULES_DIR} does not exist"))
}

/// Whether polkit lets `account` start `unit` without a password.
fn polkit_yes(account: &Account, unit: &str) -> Result<bool, String> {
    // pkcheck asks about a process, so one runs as the account meanwhile.
    let mut helper = Command::new("sleep")
        .arg("30")
        .uid(account.uid)
        .gid(account.gid)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start a process as {}: {e}", account.name))?;
    let out = Command::new("pkcheck")
        .args(["--action-id", MANAGE_UNITS, "--process", &helper.id().to_string()])
        .args(["--detail", "unit", unit, "--detail", "verb", "start"])
        .stdin(Stdio::null())
        .output();
    let _ = helper.kill();
    let _ = helper.wait();
    let out = out.map_err(|e| format!("cannot run pkcheck: {e}"))?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1 | 2) => Ok(false),
        _ => Err(format!("pkcheck failed: {}", String::from_utf8_lossy(&out.stderr).trim())),
    }
}

fn is_ours(path: &Path, mark: &str) -> bool {
    fs::read_to_string(path).is_ok_and(|t| t.starts_with(mark))
}

/// Removes a file that `service install` wrote. False if there was none.
fn remove_ours(path: &Path, mark: &str) -> bool {
    is_ours(path, mark) && fs::remove_file(path).is_ok()
}

fn write_file(path: &Path, text: &str) -> Result<(), String> {
    write_atomic(path, text.as_bytes(), 0o644)
}

fn remove_file(path: &Path) -> Result<(), String> {
    fs::remove_file(path).map_err(|e| format!("cannot remove {}: {e}", path.display()))
}

/// Whether polkit does with the drive's rule what it should: lets `account` start `unit`, but not `other`, a unit
/// that is not the drive's. `free_before`: the account may start any unit without the rule.
fn check_rule(account: &Account, unit: &str, other: &str, free_before: bool) -> Result<(), String> {
    // polkit takes a moment to read a rule that changed.
    let t = Instant::now();
    while !polkit_yes(account, unit)? {
        if t.elapsed() >= Duration::from_secs(5) {
            return Err("polkit did not take it".into());
        }
        sleep(Duration::from_millis(250));
    }
    if polkit_yes(account, other)? && !free_before {
        return Err("it lets them manage other units too".into());
    }
    Ok(())
}

/// Writes the stop request's unit and the permission rule. A rule that polkit does not take, or that allows too
/// much, is removed again: mounting then asks for a password.
fn write_mount_permissions(cfg: &Config, exe: &Path, conf: &Path, mounts: &[String]) -> Result<(), String> {
    write_file(&unit_path(&stop_unit_name(cfg)), &stop_unit(cfg, exe, conf))?;
    let path = polkit_rule_path(cfg);
    let rule = path.display();
    if cfg.mount_users.is_empty() {
        if remove_ours(&path, RULE_MARK) {
            println!("Removed {rule}: the drive's mount_users setting names nobody.");
        }
        return Ok(());
    }
    let who = cfg.mount_users.join(", ");
    if let Some(why) = no_polkit_rules() {
        remove_ours(&path, RULE_MARK);
        println!("Mounting and unmounting the drive asks {who} for a password: {why}.");
        return Ok(());
    }
    // The first account that exists stands for all.
    let account = cfg.mount_users.iter().find_map(|u| accounts::by_name(u).ok().flatten());
    let other = format!("cachedisk-check-{}.service", std::process::id());
    let free_before = account.as_ref().is_some_and(|a| polkit_yes(a, &other) == Ok(true));
    write_file(&path, &polkit_rule(cfg, mounts))?;
    let Some(account) = account else {
        println!("Wrote {rule}: none of the accounts it names ({who}) exists yet, so it is not checked.");
        return Ok(());
    };
    let unit = mounts.first().cloned().unwrap_or_else(|| unit_name(cfg));
    if let Err(why) = check_rule(&account, &unit, &other, free_before) {
        let _ = fs::remove_file(&path);
        println!("Mounting and unmounting the drive asks {who} for a password: {why}, so {rule} is removed.");
    } else {
        println!("{who} may mount and unmount the drive without a password ({rule}).");
    }
    Ok(())
}

/// Names the NBD device that has the drive's backend name. A drive from before the rename keeps
/// /dev/nasdisk/NAME too.
fn udev_rule(cfg: &Config) -> String {
    let name = &cfg.name;
    let old = if cfg.names == Names::Nasdisk { format!(", SYMLINK+=\"nasdisk/{name}\"") } else { String::new() };
    format!(
        "{MARK}
SUBSYSTEM==\"block\", KERNEL==\"nbd*\", ENV{{DEVTYPE}}==\"disk\", ACTION!=\"remove\", \
ATTR{{backend}}==\"{}\", SYMLINK+=\"cachedisk/{name}\"{old}
",
        cfg.names.backend_id(name, "*")
    )
}

pub fn command(args: &[String]) -> Result<(), String> {
    let run = match args.first().map(String::as_str) {
        Some("install") => install,
        Some("uninstall") => uninstall,
        Some("start") => start,
        Some("restart") => restart,
        _ => return Err("service needs install, uninstall, start or restart".into()),
    };
    run(&args[1..])
}

pub(crate) fn must_have_systemd() -> Result<(), String> {
    if !Path::new("/run/systemd/system").is_dir() {
        return Err("this system does not run systemd; run cachedisk serve instead (docs/linux.md)".into());
    }
    Ok(())
}

fn run_tool(tool: &str, args: &[&str]) -> Result<(), String> {
    let out = Command::new(tool).args(args).output().map_err(|e| format!("cannot run {tool}: {e}"))?;
    if !out.status.success() {
        return Err(format!("{tool} {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(())
}

pub(crate) fn systemctl(args: &[&str]) -> Result<(), String> {
    run_tool("systemctl", args)
}

/// What systemctl prints, whatever its exit status; nothing if it cannot run.
fn ask_systemctl(args: &[&str]) -> String {
    let out = Command::new("systemctl").args(args).output();
    out.map(|o| String::from_utf8_lossy(&o.stdout).trim().into()).unwrap_or_default()
}

fn reload_rules() -> Result<(), String> {
    run_tool("udevadm", &["control", "--reload"])
}

pub(crate) fn reload_udev() {
    if let Err(e) = reload_rules() {
        warn!("{e}; udev picks the rules up within a few seconds");
    }
}

/// "active", "failed" and so on.
pub(crate) fn unit_state(unit: &str) -> String {
    ask_systemctl(&["is-active", unit])
}

fn is_active(unit: &str) -> bool {
    unit_state(unit) == "active"
}

/// Whether systemd has a job queued or running for the unit.
fn has_job(unit: &str) -> bool {
    ask_systemctl(&["show", "-p", "Job", "--value", unit]).parse::<u32>().is_ok_and(|job| job > 0)
}

/// The properties that `systemctl show` prints for several units, by each unit's Id.
fn parse_show(text: &str) -> HashMap<String, HashMap<String, String>> {
    let unit = |block: &str| {
        let props = block.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.into(), v.into()));
        let props: HashMap<String, String> = props.collect();
        Some((props.get("Id")?.clone(), props))
    };
    text.split("\n\n").filter_map(unit).collect()
}

/// What `cachedisk drives` calls systemd's ActiveState.
fn drive_state(active: Option<&str>) -> &'static str {
    match active {
        Some("active" | "reloading") => "running",
        Some("inactive") => "stopped",
        Some("activating") => "starting",
        Some("deactivating") => "stopping",
        Some("failed") => "failed",
        _ => "unknown",
    }
}

/// The value of a unit file's first line that starts with `key`, "Where=" say.
fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|l| l.strip_prefix(key))
}

/// The names, sorted, and texts of the files in [`UNIT_DIR`] that start with `mark`.
fn our_units(mark: &str) -> Vec<(String, String)> {
    let files = fs::read_dir(UNIT_DIR).into_iter().flatten().flatten();
    let mut units: Vec<_> = files
        .filter_map(|e| Some((e.file_name().to_string_lossy().into_owned(), fs::read_to_string(e.path()).ok()?)))
        .filter(|(_, text)| text.starts_with(mark))
        .collect();
    units.sort();
    units
}

/// Of these, the mount units for the drive's unit `unit`.
fn mount_units(mark: &str, unit: &str) -> impl Iterator<Item = (String, String)> {
    let wants = format!("Wants={unit}");
    our_units(mark).into_iter().filter(move |(name, text)| name.ends_with(".mount") && text.lines().any(|l| l == wants))
}

/// The drives with a unit of ours, for `cachedisk drives`. Works without root.
pub(crate) fn installed() -> Result<Vec<Installed>, String> {
    units_installed("cachedisk-", MARK)
}

/// The drives set up while cachedisk was called nasdisk.
pub(crate) fn old_installed() -> Result<Vec<Installed>, String> {
    units_installed("nasdisk-", OLD_MARK)
}

/// The drives whose unit is `prefix` + NAME + ".service".
fn units_installed(prefix: &str, mark: &str) -> Result<Vec<Installed>, String> {
    let name_of = |unit: &str| Some(unit.strip_prefix(prefix)?.strip_suffix(".service")?.to_string());
    let mut units: Vec<_> =
        our_units(mark).into_iter().filter_map(|(unit, text)| Some((name_of(&unit)?, unit, text))).collect();
    if units.is_empty() {
        return Ok(Vec::new());
    }
    units.sort();
    let mut show = vec!["show", "--property=Id,ActiveState,UnitFileState,MainPID"];
    show.extend(units.iter().map(|u| u.1.as_str()));
    let mut shown = parse_show(&ask_systemctl(&show));
    let drive = |(name, service, text): (String, String, String)| {
        let props = shown.remove(&service).unwrap_or_default();
        let get = |k: &str| props.get(k).map(String::as_str);
        Installed {
            name,
            state: drive_state(get("ActiveState")),
            pid: get("MainPID").and_then(|v| v.parse().ok()).filter(|&p| p != 0),
            at_boot: get("UnitFileState").map(|s| s == "enabled"),
            config: field(&text, "ExecStart=").and_then(|c| config_arg(&split_systemd(c))),
            service,
        }
    };
    Ok(units.into_iter().map(drive).collect())
}

/// A mount unit that nasdisk wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OldMount {
    pub unit: String,
    pub at: PathBuf,
    pub options: String,
    pub active: bool,
    /// systemd starts it at boot.
    pub enabled: bool,
}

/// The mount units for nasdisk's unit `unit`.
pub(crate) fn old_mounts(unit: &str) -> Vec<OldMount> {
    let mount = |(unit, text): (String, String)| {
        let enabled = Command::new("systemctl").args(["is-enabled", "--quiet", &unit]).status();
        Some(OldMount {
            at: field(&text, "Where=")?.into(),
            options: field(&text, "Options=").unwrap_or("defaults").into(),
            active: is_active(&unit),
            enabled: enabled.is_ok_and(|s| s.success()),
            unit,
        })
    };
    mount_units(OLD_MARK, unit).filter_map(mount).collect()
}

/// The udev rule and the device's drop-in that nasdisk wrote for the drive `name`, as far as they are there.
pub(crate) fn old_files(name: &str) -> Vec<PathBuf> {
    let dev = escape_path(&Path::new("/dev/nasdisk").join(name));
    let dropin = dev.map(|dev| unit_path(&format!("{dev}.device.d/nasdisk.conf")));
    let rule = Path::new(RULES_DIR).join(format!("61-nasdisk-{name}.rules"));
    std::iter::once(rule).chain(dropin).filter(|p| is_ours(p, OLD_MARK)).collect()
}

/// Where a mount unit mounts the drive.
pub(crate) fn mount_point(mount_unit: &str) -> Option<PathBuf> {
    field(&fs::read_to_string(unit_path(mount_unit)).ok()?, "Where=").map(PathBuf::from)
}

/// `at` is a full, plain path, as `service install` makes it.
pub(crate) fn mount_unit_exists(at: &Path) -> bool {
    mount_unit_name(at).is_ok_and(|n| unit_path(&n).exists())
}

/// The mount units that `service install` wrote for the drive's unit `unit`.
pub(crate) fn our_mount_units(unit: &str) -> Vec<String> {
    mount_units(MARK, unit).map(|(name, _)| name).collect()
}

fn must_be_nbd(cfg: &Config) -> Result<(), String> {
    if cfg.frontend != Frontend::Nbd {
        return Err("the Linux service serves the drive through the NBD driver: set frontend = nbd".into());
    }
    Ok(())
}

/// Makes the mount point, and returns its full path and its unit's name. The drive is mounted in one place: a new
/// one replaces those of `old`, which must not be in use.
fn new_mount(at: &Path, old: &[String]) -> Result<(PathBuf, String), String> {
    if !at.is_absolute() {
        return Err(format!("{}: the mount point must be an absolute path", at.display()));
    }
    fs::create_dir_all(at).map_err(|e| format!("cannot create {}: {e}", at.display()))?;
    let at = fs::canonicalize(at).map_err(|e| format!("{}: {e}", at.display()))?;
    let name = mount_unit_name(&at)?;
    let path = unit_path(&name);
    if path.exists() && !is_ours(&path, MARK) {
        return Err(format!("{} exists and was not written by cachedisk; leaving it alone", path.display()));
    }
    if let Some(old) = old.iter().find(|m| **m != name && is_active(m)) {
        return Err(format!(
            "the drive is mounted by {old}: unmount it first (systemctl stop {old}), then install again"
        ));
    }
    Ok((at, name))
}

fn install(args: &[String]) -> Result<(), String> {
    let (mut start_after, mut mount, mut options) = (false, None, "defaults".to_string());
    let cfg = parse_args(args, |a, it| {
        match a {
            "--start" => start_after = true,
            "--mount" => mount = Some(PathBuf::from(value(it, a)?)),
            "--mount-options" => options = value(it, a)?.to_string(),
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    must_be_root()?;
    must_have_systemd()?;
    must_be_nbd(&cfg)?;
    if cfg.name.ends_with(".stop") {
        // Its unit would have the name of another drive's stop request.
        return Err(format!("a drive's name may not end in .stop ({:?}): give it another name", cfg.name));
    }
    if options.is_empty() || options.contains(|c: char| c.is_whitespace() || c == '%') {
        return Err("--mount-options takes options as mount -o does, without spaces".into());
    }
    let conf = fs::canonicalize(&cfg.file).map_err(|e| format!("{}: {e}", cfg.file.display()))?;
    check_root_only(&conf, "the configuration")?;
    if !cfg.cache_path.exists() {
        return Err(format!(
            "the cache {} does not exist yet: make it first (cachedisk cache-create -c {})",
            cfg.cache_path.display(),
            conf.display()
        ));
    }
    if let Err(e) = cfg.cache_path.parent().map_or(Ok(()), |d| check_root_only(d, "the cache's folder")) {
        warn!("{e}");
    }
    let unit = unit_name(&cfg);
    let dropin = device_dropin_path(&cfg)?;
    let old_mounts = our_mount_units(&unit);
    let mount = mount.map(|at| new_mount(&at, &old_mounts)).transpose()?;
    // A running service keeps the program it started with.
    let bin = program();
    let copied = install_program(bin)?;
    let path = unit_path(&unit);
    let done = if path.exists() { "Updated" } else { "Installed" };
    write_file(&path, &service_unit(&cfg, bin, &conf))?;
    write_file(&rule_path(&cfg), &udev_rule(&cfg))?;
    let remounts = mount.is_some();
    let mounts = match mount {
        Some((at, name)) => {
            for old in old_mounts.iter().filter(|m| **m != name) {
                let _ = systemctl(&["disable", "--quiet", old]);
                remove_file(&unit_path(old))?;
                println!("Removed {old}: the drive is mounted at {} instead.", at.display());
            }
            write_file(&unit_path(&name), &mount_unit(&cfg, &at, &options))?;
            vec![name]
        }
        None => old_mounts,
    };
    if !mounts.is_empty() {
        write_file(&dropin, &device_dropin())?;
    }
    write_mount_permissions(&cfg, bin, &conf, &mounts)?;
    systemctl(&["daemon-reload"])?;
    if let Err(e) = reload_rules() {
        warn!("{e}; udev picks the new rule up within a few seconds");
    }
    let and_mounts = if mounts.is_empty() { "" } else { " and mounts the drive" };
    let units = with_mounts(unit, mounts);
    systemctl_all(&["enable", "--quiet"], &units)?;
    println!("{done} {}: it starts at boot{and_mounts}.", units.join(" and "));
    println!("The drive's device is {} while it is served.", device_link(&cfg));
    let running = is_active(&units[0]);
    if start_after || running && remounts {
        start_units(&cfg, &units)?;
    } else if !running {
        println!("Start it with: cachedisk service start -c {}", conf.display());
    }
    if running && copied {
        println!("The service runs its old program until: cachedisk service restart -c {}", conf.display());
    }
    Ok(())
}

fn with_mounts(unit: String, mounts: Vec<String>) -> Vec<String> {
    std::iter::once(unit).chain(mounts).collect()
}

fn systemctl_all(args: &[&str], units: &[String]) -> Result<(), String> {
    systemctl(&args.iter().copied().chain(units.iter().map(String::as_str)).collect::<Vec<_>>())
}

fn uninstall(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    must_be_root()?;
    let unit = unit_name(&cfg);
    if !unit_path(&unit).exists() {
        return Err(format!("{unit} is not installed"));
    }
    let mounts = our_mount_units(&unit);
    for m in mounts.iter().filter(|m| is_active(m)) {
        systemctl(&["stop", m])
            .map_err(|e| format!("cannot unmount the drive ({e}); close what uses it and try again"))?;
        println!("Unmounted ({m}).");
    }
    if serve::stop_and_wait(&cfg)? {
        println!("Stopped.");
    }
    let units = with_mounts(unit, mounts);
    if let Err(e) = systemctl_all(&["disable", "--quiet"], &units) {
        warn!("{e}");
    }
    for u in &units {
        remove_file(&unit_path(u))?;
    }
    let stop_unit = stop_unit_name(&cfg);
    remove_ours(&unit_path(&stop_unit), STOP_MARK);
    remove_ours(&polkit_rule_path(&cfg), RULE_MARK);
    let _ = fs::remove_file(rule_path(&cfg));
    if let Ok(dropin) = device_dropin_path(&cfg) {
        if is_ours(&dropin, MARK) {
            let _ = fs::remove_file(&dropin);
            // The folder stays if it holds someone else's file.
            let _ = dropin.parent().map(fs::remove_dir);
        }
    }
    systemctl(&["daemon-reload"])?;
    let _ = systemctl(&["reset-failed", &units[0], &stop_unit]);
    let _ = reload_rules();
    println!(
        "Uninstalled {}. The program stays in {}; the cache and the volume are untouched.",
        units[0],
        program().display()
    );
    Ok(())
}

/// Writes the stop request and the permission rule again, after `cachedisk allow-mount` changed `mount_users`,
/// for the program and the settings file that the service runs with.
pub(crate) fn update_mount_permissions(cfg: &Config) -> Result<(), String> {
    must_be_root()?;
    let unit = unit_name(cfg);
    let path = unit_path(&unit);
    let text = fs::read_to_string(&path).map_err(|_| format!("{unit} is not installed"))?;
    let words = field(&text, "ExecStart=").map(split_systemd).unwrap_or_default();
    let (Some(exe), Some(conf)) = (words.first(), config_arg(&words)) else {
        return Err(format!("{} names no program and settings file", path.display()));
    };
    write_mount_permissions(cfg, Path::new(exe), &conf, &our_mount_units(&unit))?;
    systemctl(&["daemon-reload"])
}

fn start(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    must_be_root()?;
    let unit = unit_name(&cfg);
    if !unit_path(&unit).exists() {
        return Err(format!("{unit} is not installed (cachedisk service install -c {})", cfg.file.display()));
    }
    let mounts = our_mount_units(&unit);
    start_units(&cfg, &with_mounts(unit, mounts))
}

/// The process that the status file names.
fn serve_pid(cfg: &Config) -> Option<String> {
    read_status(&cfg.status_path).ok()?.remove("pid")
}

/// Starts `units`, the drive's service first, and waits until the drive is served and mounted. An account without
/// the right to start them gets an error, never a question for a password.
pub(crate) fn start_units(cfg: &Config, units: &[String]) -> Result<(), String> {
    let old_pid = serve_pid(cfg).filter(|_| !is_active(&units[0]));
    let asked = status::unix(SystemTime::now());
    // systemd would wait for the service, which waits for the NAS as long as it takes.
    systemctl_all(&["--no-ask-password", "start", "--no-block"], units)?;
    println!("Starting {}...", units[0]);
    wait_serving(cfg, &units[0], &units[1..], old_pid, asked)
}

/// Follows the status file until a serve other than `old_pid` serves the drive, `unit` is active and the units
/// `mounts` have mounted the drive. What the file said before `asked`, in Unix seconds, does not count.
fn wait_serving(
    cfg: &Config,
    unit: &str,
    mounts: &[String],
    old_pid: Option<String>,
    asked: u64,
) -> Result<(), String> {
    let t = Instant::now();
    let mut said = String::new();
    loop {
        let fresh = read_status(&cfg.status_path).ok().filter(|st| {
            let updated = st.get("updated_unix").and_then(|v| v.parse::<u64>().ok());
            updated >= Some(asked) && (old_pid.is_none() || st.get("pid") != old_pid.as_ref())
        });
        if let Some(st) = &fresh {
            let state = st.get("state").map_or("?", String::as_str);
            let drive = st.get("drive").map_or("-", String::as_str);
            let now = format!("{state}; drive: {drive}");
            if now != said {
                println!("  {now}");
                said = now;
            }
            // systemd calls the unit active once serve has told it so.
            if state == "serving" && drive.starts_with("/dev/nbd") && is_active(unit) {
                let states: Vec<String> = mounts.iter().map(|m| unit_state(m)).collect();
                // An inactive one without a job was not even tried: a unit that it needs has failed, the mount of
                // a folder above it say.
                let failed = |(m, s): &(&String, &String)| *s == "failed" || *s == "inactive" && !has_job(m);
                if let Some((m, _)) = mounts.iter().zip(&states).find(failed) {
                    return Err(format!(
                        "the drive is served, but {m} did not mount it; see systemctl status {m} and journalctl -b \
                         -u {m}"
                    ));
                }
                if states.iter().all(|s| s == "active") {
                    println!("{unit} is serving the drive as {drive} ({}).", device_link(cfg));
                    return Ok(());
                }
            }
        }
        if t.elapsed() > Duration::from_secs(2) && unit_state(unit) == "failed" {
            let why = fresh.and_then(|mut st| st.remove("error")).unwrap_or_else(|| "see its log".into());
            return Err(format!("{unit} failed: {why} (journalctl -u {unit})"));
        }
        if t.elapsed() > START_WAIT {
            return Err(format!(
                "{unit} has not served the drive after {} s; see cachedisk status -c {} and journalctl -u {unit}",
                START_WAIT.as_secs(),
                cfg.file.display()
            ));
        }
        sleep(Duration::from_millis(250));
    }
}

/// The running serve leaves the device attached, and the program that systemd starts next takes it back: a mount
/// stays mounted.
fn restart(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    must_be_root()?;
    let unit = unit_name(&cfg);
    if !is_active(&unit) {
        return Err(format!("{unit} is not running; start it with cachedisk service start -c {}", cfg.file.display()));
    }
    let old_pid = serve_pid(&cfg).unwrap_or_default();
    let asked = status::unix(SystemTime::now());
    if !shutdown::signal_serve(&cfg, Reason::Restart)? {
        return Err(format!("{unit} is running, but holds no cache lock: see journalctl -u {unit}"));
    }
    println!("Restarting {unit} in place...");
    wait_serving(&cfg, &unit, &[], Some(old_pid), asked)
}

/// `cachedisk service-run`, which the unit runs.
pub fn run(args: &[String]) -> Result<(), String> {
    let mut level = logging::INFO;
    let cfg = parse_args(args, |a, _| {
        match a {
            "-v" | "--verbose" => level = (level + 1).min(logging::TRACE),
            "-q" | "--quiet" => level = logging::WARN,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    logging::set_level(level);
    logging::set_sink(Box::new(|level, line| {
        // journald takes a line's priority from such a prefix.
        let priority = match level {
            logging::ERROR => 3,
            logging::WARN => 4,
            logging::INFO => 6,
            _ => 7,
        };
        eprintln!("<{priority}>{line}");
        if level <= logging::WARN {
            status::note_problem(line);
        }
    }));
    cachedisk_engine::set_warning_sink(|m| warn!("{m}"));
    must_be_nbd(&cfg)?;
    crate::nbd::harden();
    shutdown::install(Mode::Service);
    serve::run(&cfg, &mut Systemd::new(cfg.backend.place()))?;
    if shutdown::reason() == Some(Reason::Restart) {
        info!("exiting with status {RESTART_STATUS}: systemd starts cachedisk again, and it takes the device back");
        std::process::exit(RESTART_STATUS);
    }
    Ok(())
}

/// Tells systemd how the service is doing, by sd_notify(3)'s protocol: datagrams to $NOTIFY_SOCKET.
struct Systemd {
    notify: Option<(UnixDatagram, SocketAddr)>,
    watchdog: Option<Duration>,
    last_ping: Instant,
    last_status: Instant,
    /// Where the backend's volume is: "NAS".
    place: &'static str,
}

impl Systemd {
    fn new(place: &'static str) -> Systemd {
        let var = |name: &str| std::env::var(name).ok();
        let notify = var("NOTIFY_SOCKET").and_then(|p| {
            let addr = match p.strip_prefix('@') {
                Some(name) => SocketAddr::from_abstract_name(name),
                None => SocketAddr::from_pathname(&p),
            };
            Some((UnixDatagram::unbound().ok()?, addr.ok()?))
        });
        // WATCHDOG_PID can name another process.
        let ours = std::env::var("WATCHDOG_PID").map_or(true, |p| p == std::process::id().to_string());
        let usec = var("WATCHDOG_USEC").and_then(|u| u.parse().ok()).filter(|&u| ours && u > 0);
        let now = Instant::now();
        Systemd { notify, watchdog: usec.map(Duration::from_micros), last_ping: now, last_status: now, place }
    }

    fn send(&self, msg: &str) {
        if let Some((sock, addr)) = &self.notify {
            if let Err(e) = sock.send_to_addr(msg.as_bytes(), addr) {
                warn!("cannot notify systemd ({msg:?}): {e}");
            }
        }
    }

    fn ping(&mut self) {
        if self.watchdog.is_some_and(|w| self.last_ping.elapsed() >= w / 4) {
            self.send("WATCHDOG=1");
            self.last_ping = Instant::now();
        }
    }
}

impl Host for Systemd {
    fn waits_for_nas(&self) -> bool {
        true
    }

    fn waiting_for_nas(&mut self, cfg: &Config, why: &str, normal: bool) -> Option<String> {
        self.send(&format!("STATUS=waiting for the {}: {why}", cfg.backend.noun()));
        self.ping();
        cfg.backend.bring_up(normal)
    }

    fn state(&mut self, state: State) {
        match state {
            State::Starting => self.send("STATUS=starting"),
            State::Detaching => {
                self.send(&format!("STATUS=detaching: writing the write log back to the {}", self.place));
            }
            // STOPPING=1 would keep systemd from starting it again.
            State::Stopping if shutdown::reason() == Some(Reason::Restart) => self.send("STATUS=restarting in place"),
            State::Stopping => self.send("STOPPING=1\nSTATUS=stopping"),
            State::WaitingForNas | State::Serving | State::Stopped => {}
        }
    }

    fn serving(&mut self, _cx: &Cx) {
        self.send("READY=1\nSTATUS=serving");
        self.last_ping = Instant::now();
    }

    fn tick(&mut self, cx: &Cx) {
        self.ping();
        if self.last_status.elapsed() < Duration::from_secs(10) {
            return;
        }
        self.last_status = Instant::now();
        let link = match cx.engine.link_status().state {
            cachedisk_engine::LinkState::Up => "reachable",
            cachedisk_engine::LinkState::Down => "away",
            cachedisk_engine::LinkState::Fenced => "fenced",
        };
        let log = cx.engine.stats().log.used >> 20;
        self.send(&format!("STATUS=serving; {log} MiB in the write log; {} {link}", self.place));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(name: &str) -> Config {
        Config::parse(
            &format!("nas_serial = a\ncache_path = /var/lib/cachedisk/c.bin\nname = {name}\n"),
            Path::new("t"),
        )
        .unwrap()
    }

    #[test]
    fn mount_unit_names_follow_systemd_escape() {
        let n = |p: &str| mount_unit_name(Path::new(p));
        assert_eq!(n("/mnt/data").unwrap(), "mnt-data.mount");
        assert_eq!(n("/srv/my-disk").unwrap(), "srv-my\\x2ddisk.mount");
        assert_eq!(n("/mnt/a b/.x").unwrap(), "mnt-a\\x20b-.x.mount");
        assert_eq!(n("/.hidden").unwrap(), "\\x2ehidden.mount");
        assert_eq!(n("/mnt/ünï").unwrap(), "mnt-\\xc3\\xbcn\\xc3\\xaf.mount");
        assert!(n("/").is_err() && n("mnt").is_err() && n("/mnt//x").is_err() && n("/mnt/../x").is_err());
        assert!(n("/mnt/x/").is_err());
    }

    #[test]
    fn the_drive_list_reads_back_what_install_writes() {
        let c = cfg("data");
        let conf = r#"/etc/nas disk/my "100%" \x.conf"#;
        let s = service_unit(&c, Path::new("/usr/local/bin/cachedisk"), Path::new(conf));
        let exec = s.lines().find_map(|l| l.strip_prefix("ExecStart=")).unwrap();
        assert_eq!(config_arg(&split_systemd(exec)), Some(PathBuf::from(conf)));

        let shown = "Id=cachedisk-a.service\nActiveState=active\nUnitFileState=enabled\nMainPID=42\n\n\
                     MainPID=0\nId=cachedisk-b.service\nActiveState=inactive\nUnitFileState=disabled\n";
        let p = parse_show(shown);
        assert_eq!(p["cachedisk-a.service"]["MainPID"], "42");
        assert_eq!(p["cachedisk-b.service"]["UnitFileState"], "disabled");
        assert_eq!(drive_state(p["cachedisk-a.service"].get("ActiveState").map(String::as_str)), "running");
        assert_eq!(drive_state(Some("activating")), "starting");
        assert_eq!(drive_state(None), "unknown");
    }

    #[test]
    fn only_a_drive_on_the_network_waits_for_it() {
        let (exe, conf) = (Path::new("/usr/bin/cachedisk"), Path::new("/etc/cachedisk/data.conf"));
        let nas = service_unit(&cfg("data"), exe, conf);
        for line in ["After=sysinit.target network-online.target", "Wants=network-online.target"] {
            assert!(nas.lines().any(|l| l == line), "{line}: {nas}");
        }
        let disk = Config::parse(
            "backend = disk\ndisk_partition = 0F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0\n\
             cache_path = /var/lib/cachedisk/c.bin\nname = data\n",
            Path::new("t"),
        )
        .unwrap();
        let disk = service_unit(&disk, exe, conf);
        assert!(!disk.contains("network-online"), "{disk}");
        assert!(disk.lines().any(|l| l == "After=sysinit.target"), "{disk}");
        assert!(disk.contains("\n# A wait for the disk must not hold up the boot"), "{disk}");
    }

    #[test]
    fn units_tie_the_mount_to_the_service() {
        let c = cfg("data");
        let s = service_unit(&c, Path::new("/usr/local/bin/cachedisk"), Path::new("/etc/cachedisk/my 100%.conf"));
        assert!(s.starts_with(MARK));
        assert!(
            s.contains("\nExecStart=\"/usr/local/bin/cachedisk\" service-run -c \"/etc/cachedisk/my 100%%.conf\"\n")
        );
        for line in ["RefuseManualStop=yes", "Type=notify", "DefaultDependencies=no", "RestartForceExitStatus=75"] {
            assert!(s.lines().any(|l| l == line), "{line}");
        }
        let m = mount_unit(&c, Path::new("/mnt/data"), "noatime");
        for line in [
            "Wants=cachedisk-data.service",
            "After=cachedisk-data.service",
            "What=/dev/cachedisk/data",
            "Where=/mnt/data",
            "Options=noatime",
            "DefaultDependencies=no",
        ] {
            assert!(m.lines().any(|l| l == line), "{line}");
        }
        let r = udev_rule(&c);
        assert!(r.contains("ATTR{backend}==\"nasdisk:data:*\""), "{r}");
        assert!(r.contains("SYMLINK+=\"cachedisk/data\", SYMLINK+=\"nasdisk/data\"\n"), "{r}");
        let mut new = c.clone();
        new.names = Names::Cachedisk;
        let r = udev_rule(&new);
        assert!(r.contains("ATTR{backend}==\"cachedisk:data:*\", SYMLINK+=\"cachedisk/data\"\n"), "{r}");
        assert_eq!(unit_name(&c), "cachedisk-data.service");
    }

    #[test]
    fn the_stop_request_is_no_drive_and_never_fails() {
        let c = cfg("data");
        assert_eq!(stop_unit_name(&c), "cachedisk-data.stop.service");
        // The drive list takes only files that start with MARK.
        assert!(!STOP_MARK.starts_with(MARK));
        let u = stop_unit(&c, Path::new("/usr/bin/cachedisk"), Path::new("/etc/cachedisk/my 100%.conf"));
        assert!(u.starts_with(STOP_MARK), "{u}");
        for line in [
            "Type=oneshot",
            "ExecStart=-\"/usr/bin/cachedisk\" stop -c \"/etc/cachedisk/my 100%%.conf\"",
            "StartLimitIntervalSec=0",
            "DefaultDependencies=no",
        ] {
            assert!(u.lines().any(|l| l == line), "{line}\n{u}");
        }
        // Started on request only.
        assert!(!u.contains("[Install]"), "{u}");
        let exec = u.lines().find_map(|l| l.strip_prefix("ExecStart=-")).unwrap();
        assert_eq!(config_arg(&split_systemd(exec)), Some(PathBuf::from("/etc/cachedisk/my 100%.conf")));
    }

    #[test]
    fn the_permission_rule_names_the_drives_units_alone() {
        let mut c = cfg("data");
        c.mount_users = vec!["alice".into(), "svc-b$".into()];
        let r = polkit_rule(&c, &["srv-my\\x2ddisk.mount".to_string()]);
        assert!(r.starts_with(RULE_MARK), "{r}");
        for part in [
            "action.id != \"org.freedesktop.systemd1.manage-units\"",
            "[\"alice\", \"svc-b$\"].indexOf(subject.user) < 0",
            // A backslash in a unit's name is a backslash in JavaScript.
            "(unit == \"srv-my\\\\x2ddisk.mount\" && (verb == \"start\" || verb == \"stop\" || verb == \"reset-failed\"))",
            "(unit == \"cachedisk-data.service\" && verb == \"start\")",
            "(unit == \"cachedisk-data.stop.service\" && verb == \"start\")",
            "return polkit.Result.YES;",
        ] {
            assert!(r.contains(part), "{part}\n{r}");
        }
        // The service itself is never stopped, nor any other verb allowed.
        assert!(!r.contains("\"cachedisk-data.service\" && (verb"), "{r}");
        assert_eq!(r.matches("polkit.Result.YES").count(), 1);
        // Without a mount, the service and the stop request alone.
        let r = polkit_rule(&c, &[]);
        assert!(!r.contains(".mount"), "{r}");
        assert_eq!(js_string("a\"b\\c\nd\u{2028}"), "\"a\\\"b\\\\c\\u000ad\\u2028\"");
    }

    #[test]
    fn polkit_versions_that_read_rules() {
        for v in ["0.106", "0.113", "0.120", "121", "124", "126\n"] {
            assert!(polkit_takes_rules(v), "{v}");
        }
        for v in ["0.105", "0.96", "", "x", "version"] {
            assert!(!polkit_takes_rules(v), "{v}");
        }
    }

    #[test]
    fn the_device_waits_as_long_as_the_service() {
        let p = device_dropin_path(&cfg("my-disk.2")).unwrap();
        assert_eq!(p, Path::new("/etc/systemd/system/dev-cachedisk-my\\x2ddisk.2.device.d/cachedisk.conf"));
        let d = device_dropin();
        assert!(d.starts_with(MARK) && d.lines().any(|l| l == "JobRunningTimeoutSec=infinity"), "{d}");
        assert!(device_dropin_path(&cfg("..")).is_err());
    }
}
