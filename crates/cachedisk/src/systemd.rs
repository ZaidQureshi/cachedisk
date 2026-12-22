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
use std::time::{Duration, Instant, SystemTime};

/// Where `service install` puts the program the unit runs.
const BIN: &str = "/usr/local/bin/cachedisk";
/// Where the .deb, .rpm and Arch packages put it: the unit runs that copy
/// itself, so the package manager's upgrades reach the service (at its
/// next `cachedisk service restart` or boot).
const PACKAGED: &str = "/usr/bin/cachedisk";

/// The program the unit runs: the packaged one when this is it, otherwise
/// a copy in [`BIN`].
fn program() -> &'static Path {
    let this = std::env::current_exe().and_then(fs::canonicalize);
    if this.is_ok_and(|p| p == Path::new(PACKAGED)) {
        Path::new(PACKAGED)
    } else {
        Path::new(BIN)
    }
}
const UNIT_DIR: &str = "/etc/systemd/system";
const RULES_DIR: &str = "/etc/udev/rules.d";
const POLKIT_RULES_DIR: &str = "/etc/polkit-1/rules.d";
/// The first line of every file `service install` writes.
const MARK: &str = "# Written by `cachedisk service install`; `cachedisk service uninstall` removes it.";
/// The first line of the stop request's unit: not [`MARK`], so that the
/// drive list does not take it for a drive.
const STOP_MARK: &str =
    "# Written by `cachedisk service install` for `cachedisk unmount`; `cachedisk service uninstall` removes it.";
/// The first line of the permission rule (a JavaScript file).
const RULE_MARK: &str = "// Written by `cachedisk service install`; `cachedisk service uninstall` removes it.";
/// The polkit action systemd asks about to start or stop a unit.
const MANAGE_UNITS: &str = "org.freedesktop.systemd1.manage-units";
/// The exit status of a restart in place; the unit restarts on it.
pub(crate) const RESTART_STATUS: i32 = 75;
/// How long `service start` and `restart` wait for the drive.
const START_WAIT: Duration = Duration::from_secs(120);

pub(crate) fn unit_name(cfg: &Config) -> String {
    format!("cachedisk-{}.service", cfg.name)
}

/// The stop request's unit: `cachedisk stop` as root, for the accounts
/// that mount the drive without a password.
pub(crate) fn stop_unit_name(cfg: &Config) -> String {
    format!("cachedisk-{}.stop.service", cfg.name)
}

fn rule_path(cfg: &Config) -> PathBuf {
    Path::new(RULES_DIR).join(format!("61-cachedisk-{}.rules", cfg.name))
}

fn polkit_rule_path(cfg: &Config) -> PathBuf {
    Path::new(POLKIT_RULES_DIR).join(format!("49-cachedisk-{}.rules", cfg.name))
}

/// The device's name for the drive, from the udev rule.
pub(crate) fn device_link(cfg: &Config) -> String {
    format!("/dev/cachedisk/{}", cfg.name)
}

/// systemd's name for an absolute, normalized path (`systemd-escape
/// --path`); None for any other path.
fn escape_path(at: &Path) -> Option<String> {
    let s = at.to_str()?;
    if !s.starts_with('/') || s == "/" || s.split('/').skip(1).any(|c| c.is_empty() || c == "." || c == "..") {
        return None;
    }
    let mut out = String::new();
    for (i, b) in s[1..].bytes().enumerate() {
        match b {
            b'/' => out.push('-'),
            b'.' if i == 0 => out.push_str("\\x2e"),
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b':' | b'_' | b'.' => out.push(b as char),
            _ => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    Some(out)
}

/// The name of the mount unit for the mount point `at`.
fn mount_unit_name(at: &Path) -> Result<String, String> {
    escape_path(at).map(|n| n + ".mount").ok_or_else(|| {
        format!("{}: the mount point must be an absolute path, other than /, without . or ..", at.display())
    })
}

/// The drop-in that lets a mount wait for the drive's device as long as
/// the service waits for the NAS.
fn device_dropin_path(cfg: &Config) -> Result<PathBuf, String> {
    let unit = escape_path(Path::new(&device_link(cfg)))
        .ok_or_else(|| format!("{:?} cannot name a device; give the drive another name", cfg.name))?;
    Ok(Path::new(UNIT_DIR).join(format!("{unit}.device.d")).join("cachedisk.conf"))
}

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

/// A path for a unit file line: quoted, with systemd's specifiers (%)
/// escaped.
fn quoted(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%");
    format!("\"{s}\"")
}

fn service_unit(cfg: &Config, exe: &Path, conf: &Path) -> String {
    format!(
        "{MARK}
[Unit]
Description=$disk drive {name}
Documentation=https://github.com/ZaidQureshi/cachedisk/blob/main/docs/linux.md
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
        after = if cfg.backend.needs_network() {
            "After=sysinit.target network-online.target\nWants=network-online.target"
        } else {
            "After=sysinit.target"
        },
        exe = quoted(exe),
        conf = quoted(conf),
    )
}

fn mount_unit(cfg: &Config, at: &Path, options: &str) -> String {
    let unit = unit_name(cfg);
    format!(
        "{MARK}
[Unit]
Description=$disk drive {name} at {at}
Documentation=https://github.com/ZaidQureshi/cachedisk/blob/main/docs/linux.md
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
        what = device_link(cfg),
    )
}

/// The stop request: stops the drive as `cachedisk stop` does, refused
/// while something uses it. It never fails, so that a refusal leaves no
/// failed unit behind: `cachedisk unmount` reads how it went from the
/// status file.
fn stop_unit(cfg: &Config, exe: &Path, conf: &Path) -> String {
    format!(
        "{STOP_MARK}
[Unit]
Description=Stop the $disk drive {name}
Documentation=https://github.com/ZaidQureshi/cachedisk/blob/main/docs/linux.md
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
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() || c == '\u{2028}' || c == '\u{2029}' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The polkit rule that lets the accounts `mount_users` names start, stop
/// and reset the drive's mount units, start its service, and start its
/// stop request: nothing else. Kept simple: a rule that fails makes polkit
/// refuse everything.
fn polkit_rule(cfg: &Config, mounts: &[String]) -> String {
    let users: Vec<String> = cfg.mount_users.iter().map(|u| js_string(u)).collect();
    let mut cases: Vec<String> = mounts
        .iter()
        .map(|m| {
            format!("(unit == {} && (verb == \"start\" || verb == \"stop\" || verb == \"reset-failed\"))", js_string(m))
        })
        .collect();
    for u in [unit_name(cfg), stop_unit_name(cfg)] {
        cases.push(format!("(unit == {} && verb == \"start\")", js_string(&u)));
    }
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

/// Whether polkit of this version reads JavaScript rules: 0.106 and later
/// (121 and on, after 0.120). Ubuntu 22.04 has 0.105.
fn polkit_takes_rules(version: &str) -> bool {
    let mut parts = version.trim().split('.').map(|p| p.parse::<u32>().ok());
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(0), Some(minor)) => minor >= 106,
        (Some(major), _) => major >= 1,
        _ => false,
    }
}

/// Why this system takes no polkit rule, if it does not.
fn no_polkit_rules() -> Option<String> {
    let Ok(out) = Command::new("pkaction").arg("--version").output() else {
        return Some("polkit is not installed".into());
    };
    // "pkaction version 124"
    let text = String::from_utf8_lossy(&out.stdout);
    let version = text.split_whitespace().last().unwrap_or("");
    if !polkit_takes_rules(version) {
        return Some(format!("polkit {version} is older than 0.106, which reads rules"));
    }
    if !Path::new(POLKIT_RULES_DIR).is_dir() {
        return Some(format!("{POLKIT_RULES_DIR} does not exist"));
    }
    None
}

/// Whether polkit would let `account` start `unit` without a password: asks
/// it with pkcheck about a process that runs as the account.
fn polkit_yes(account: &Account, unit: &str) -> Result<bool, String> {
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

/// Removes a file `service install` wrote (it starts with `mark`); true
/// if there was one.
fn remove_ours(path: &Path, mark: &str) -> bool {
    fs::read_to_string(path).is_ok_and(|t| t.starts_with(mark)) && fs::remove_file(path).is_ok()
}

/// Writes the stop request's unit, and the permission rule for the
/// accounts the drive's `mount_users` names; then asks polkit whether the
/// rule works: yes for the first mount unit (or the service), and no for a
/// unit that is not the drive's. A rule polkit does not take, or one that
/// lets them do more, goes again: mounting then asks for a password.
fn write_mount_permissions(cfg: &Config, exe: &Path, conf: &Path, mounts: &[String]) -> Result<(), String> {
    write_atomic(&Path::new(UNIT_DIR).join(stop_unit_name(cfg)), stop_unit(cfg, exe, conf).as_bytes(), 0o644)?;
    let rule = polkit_rule_path(cfg);
    if cfg.mount_users.is_empty() {
        if remove_ours(&rule, RULE_MARK) {
            println!("Removed {}: the drive's mount_users setting names nobody.", rule.display());
        }
        return Ok(());
    }
    let who = cfg.mount_users.join(", ");
    if let Some(why) = no_polkit_rules() {
        remove_ours(&rule, RULE_MARK);
        println!("Mounting and unmounting the drive asks {who} for a password: {why}.");
        return Ok(());
    }
    // Checked with the first account that exists.
    let account = cfg.mount_users.iter().find_map(|u| accounts::by_name(u).ok().flatten());
    let other = format!("cachedisk-check-{}.service", std::process::id());
    // An account that may manage every unit already is no sign of a rule
    // that lets it do too much.
    let free_before = account.as_ref().is_some_and(|a| polkit_yes(a, &other) == Ok(true));
    write_atomic(&rule, polkit_rule(cfg, mounts).as_bytes(), 0o644)?;
    let Some(account) = account else {
        println!("Wrote {}: none of the accounts it names ({who}) exists yet, so it is not checked.", rule.display());
        return Ok(());
    };
    let unit = mounts.first().cloned().unwrap_or_else(|| unit_name(cfg));
    // polkit reads its rules again as soon as one changes; give it time.
    let t = Instant::now();
    let works = loop {
        match polkit_yes(&account, &unit) {
            Ok(true) => break Ok(()),
            Ok(false) if t.elapsed() < Duration::from_secs(5) => std::thread::sleep(Duration::from_millis(250)),
            Ok(false) => break Err("polkit did not take it".to_string()),
            Err(e) => break Err(e),
        }
    };
    let works = works.and_then(|()| match polkit_yes(&account, &other) {
        Ok(true) if !free_before => Err("it lets them manage other units too".into()),
        Ok(_) => Ok(()),
        Err(e) => Err(e),
    });
    match works {
        Ok(()) => {
            println!("{who} may mount and unmount the drive without a password ({}).", rule.display());
            Ok(())
        }
        Err(why) => {
            let _ = fs::remove_file(&rule);
            println!(
                "Mounting and unmounting the drive asks {who} for a password: {why}, so {} is removed.",
                rule.display()
            );
            Ok(())
        }
    }
}

/// /dev/cachedisk/NAME for the NBD device whose backend is this drive's;
/// a drive with the names it had before the rename keeps /dev/nasdisk/NAME
/// as well, for what still names the device that way.
fn udev_rule(cfg: &Config) -> String {
    let old = if cfg.names == Names::Nasdisk { format!(", SYMLINK+=\"nasdisk/{}\"", cfg.name) } else { String::new() };
    format!(
        "{MARK}
SUBSYSTEM==\"block\", KERNEL==\"nbd*\", ENV{{DEVTYPE}}==\"disk\", ACTION!=\"remove\", \
ATTR{{backend}}==\"{backend}\", SYMLINK+=\"cachedisk/{name}\"{old}
",
        backend = cfg.names.backend_id(&cfg.name, "*"),
        name = cfg.name
    )
}

pub fn command(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("install") => install(&args[1..]),
        Some("uninstall") => uninstall(&args[1..]),
        Some("start") => start(&args[1..]),
        Some("restart") => restart(&args[1..]),
        _ => Err("service needs install, uninstall, start or restart".into()),
    }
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

pub(crate) fn unit_state(unit: &str) -> String {
    Command::new("systemctl")
        .args(["is-active", unit])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// `systemctl show` for several units: each unit's properties by its Id.
fn parse_show(text: &str) -> HashMap<String, HashMap<String, String>> {
    let mut out = HashMap::new();
    for block in text.split("\n\n") {
        let props: HashMap<String, String> =
            block.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
        if let Some(id) = props.get("Id").cloned() {
            out.insert(id, props);
        }
    }
    out
}

/// The service's state as `cachedisk drives` names it.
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

/// The drives installed as systemd units, for `cachedisk drives`. Needs no
/// root.
pub(crate) fn installed() -> Result<Vec<Installed>, String> {
    units_installed("cachedisk-", MARK)
}

/// The drives whose units are `prefix` + NAME + `.service`, written by
/// a `service install` that marked them with `mark`.
fn units_installed(prefix: &str, mark: &str) -> Result<Vec<Installed>, String> {
    let Ok(dir) = fs::read_dir(UNIT_DIR) else { return Ok(Vec::new()) };
    let mut units: Vec<(String, String, Option<PathBuf>)> = dir
        .flatten()
        .filter_map(|e| {
            let unit = e.file_name().to_string_lossy().into_owned();
            let name = unit.strip_prefix(prefix)?.strip_suffix(".service")?.to_string();
            let text = fs::read_to_string(e.path()).ok()?;
            if !text.starts_with(mark) {
                return None;
            }
            let config =
                text.lines().find_map(|l| l.strip_prefix("ExecStart=")).and_then(|c| config_arg(&split_systemd(c)));
            Some((name, unit, config))
        })
        .collect();
    if units.is_empty() {
        return Ok(Vec::new());
    }
    units.sort();
    // One systemctl for all of them.
    let shown = Command::new("systemctl")
        .args(["show", "--property=Id,ActiveState,UnitFileState,MainPID"])
        .args(units.iter().map(|u| &u.1))
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let props = parse_show(&shown);
    Ok(units
        .into_iter()
        .map(|(name, unit, config)| {
            let p = props.get(&unit);
            let get = |k: &str| p.and_then(|p| p.get(k)).map(String::as_str);
            Installed {
                name,
                state: drive_state(get("ActiveState")),
                pid: get("MainPID").and_then(|v| v.parse().ok()).filter(|&p| p != 0),
                at_boot: get("UnitFileState").map(|s| s == "enabled"),
                config,
                service: unit,
            }
        })
        .collect())
}

// ------------------------------------------------- before the rename --

/// The first line of the files that `service install` wrote while
/// cachedisk was called nasdisk (up to 0.2): `cachedisk migrate` replaces
/// them with cachedisk's.
const OLD_MARK: &str = "# Written by `nasdisk service install`; `nasdisk service uninstall` removes it.";

/// The drives set up as systemd units while cachedisk was called nasdisk
/// (`nasdisk-NAME.service`).
pub(crate) fn old_installed() -> Result<Vec<Installed>, String> {
    units_installed("nasdisk-", OLD_MARK)
}

/// A mount unit that nasdisk's `service install --mount` wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OldMount {
    pub unit: String,
    pub at: PathBuf,
    pub options: String,
    pub active: bool,
    pub enabled: bool,
}

/// The mount units nasdisk wrote for the unit `unit` (nasdisk-NAME.service).
pub(crate) fn old_mounts(unit: &str) -> Vec<OldMount> {
    let Ok(dir) = fs::read_dir(UNIT_DIR) else { return Vec::new() };
    let mut out: Vec<OldMount> = dir
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let text = fs::read_to_string(e.path()).ok()?;
            if !(name.ends_with(".mount")
                && text.starts_with(OLD_MARK)
                && text.lines().any(|l| l == format!("Wants={unit}")))
            {
                return None;
            }
            let field = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)).map(str::to_string);
            Some(OldMount {
                at: PathBuf::from(field("Where=")?),
                options: field("Options=").unwrap_or_else(|| "defaults".into()),
                active: unit_state(&name) == "active",
                enabled: unit_enabled(&name),
                unit: name,
            })
        })
        .collect();
    out.sort_by(|a, b| a.unit.cmp(&b.unit));
    out
}

/// Whether systemd starts the unit at boot.
fn unit_enabled(unit: &str) -> bool {
    Command::new("systemctl").args(["is-enabled", "--quiet", unit]).status().is_ok_and(|s| s.success())
}

/// The other files nasdisk's `service install` wrote for the drive `name`:
/// its udev rule and its device's drop-in, where they are.
pub(crate) fn old_files(name: &str) -> Vec<PathBuf> {
    let mut out = vec![Path::new(RULES_DIR).join(format!("61-nasdisk-{name}.rules"))];
    if let Some(dev) = escape_path(&Path::new("/dev/nasdisk").join(name)) {
        out.push(Path::new(UNIT_DIR).join(format!("{dev}.device.d")).join("nasdisk.conf"));
    }
    out.retain(|p| fs::read_to_string(p).is_ok_and(|t| t.starts_with(OLD_MARK)));
    out
}

/// Where the units' files are, for `cachedisk migrate`.
pub(crate) fn unit_path(unit: &str) -> PathBuf {
    Path::new(UNIT_DIR).join(unit)
}

/// Runs systemctl (or another tool) for `cachedisk migrate`.
pub(crate) fn systemctl(args: &[&str]) -> Result<(), String> {
    run_tool("systemctl", args)
}

/// Has udev read its rules again.
pub(crate) fn reload_udev() {
    if let Err(e) = run_tool("udevadm", &["control", "--reload"]) {
        warn!("{e}; udev picks the rules up within a few seconds");
    }
}

/// Whether systemd has a job queued or running for the unit.
fn has_job(unit: &str) -> bool {
    Command::new("systemctl")
        .args(["show", "-p", "Job", "--value", unit])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u32>().is_ok_and(|j| j > 0))
        .unwrap_or(false)
}

/// Where a mount unit `service install` wrote mounts the drive.
pub(crate) fn mount_point(mount_unit: &str) -> Option<PathBuf> {
    let text = fs::read_to_string(Path::new(UNIT_DIR).join(mount_unit)).ok()?;
    text.lines().find_map(|l| l.strip_prefix("Where=")).map(PathBuf::from)
}

/// Whether there is a mount unit for the mount point `at` (a full, plain
/// path, as `service install` makes it).
pub(crate) fn mount_unit_exists(at: &Path) -> bool {
    mount_unit_name(at).is_ok_and(|n| Path::new(UNIT_DIR).join(n).exists())
}

/// The mount units `service install` wrote for the unit `unit`.
pub(crate) fn our_mount_units(unit: &str) -> Vec<String> {
    let Ok(dir) = fs::read_dir(UNIT_DIR) else { return Vec::new() };
    let mut out: Vec<String> = dir
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let text = fs::read_to_string(e.path()).ok()?;
            (name.ends_with(".mount") && text.starts_with(MARK) && text.lines().any(|l| l == format!("Wants={unit}")))
                .then_some(name)
        })
        .collect();
    out.sort();
    out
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
    if cfg.frontend != Frontend::Nbd {
        return Err("the Linux service serves the drive through the NBD driver: set frontend = nbd".into());
    }
    // cachedisk-NAME.stop.service is the stop request of the drive NAME.
    if cfg.name.ends_with(".stop") {
        return Err(format!("a drive's name may not end in .stop ({:?}): give it another name", cfg.name));
    }
    if options.is_empty() || options.chars().any(|c| c.is_whitespace() || c == '%') {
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
    // The drive is mounted in one place: a new mount point replaces the
    // old one, which must not be in use.
    let old_mounts = our_mount_units(&unit);
    let mount = match mount {
        None => None,
        Some(at) => {
            if !at.is_absolute() {
                return Err(format!("{}: the mount point must be an absolute path", at.display()));
            }
            fs::create_dir_all(&at).map_err(|e| format!("cannot create {}: {e}", at.display()))?;
            let at = fs::canonicalize(&at).map_err(|e| format!("{}: {e}", at.display()))?;
            let name = mount_unit_name(&at)?;
            let path = Path::new(UNIT_DIR).join(&name);
            if path.exists() && !fs::read_to_string(&path).unwrap_or_default().starts_with(MARK) {
                return Err(format!("{} exists and was not written by cachedisk; leaving it alone", path.display()));
            }
            if let Some(old) = old_mounts.iter().find(|m| **m != name && unit_state(m) == "active") {
                return Err(format!(
                    "the drive is mounted by {old}: unmount it first (systemctl stop {old}), then install again"
                ));
            }
            Some((at, name))
        }
    };
    // The program, where only root can change it. A running service keeps
    // the one it started with until `cachedisk service restart`.
    let bin = program();
    let copied = install_program(bin)?;
    let unit_path = Path::new(UNIT_DIR).join(&unit);
    let had = unit_path.exists();
    write_atomic(&unit_path, service_unit(&cfg, bin, &conf).as_bytes(), 0o644)?;
    write_atomic(&rule_path(&cfg), udev_rule(&cfg).as_bytes(), 0o644)?;
    let mounts = match &mount {
        Some((at, name)) => {
            for old in old_mounts.iter().filter(|m| *m != name) {
                let _ = run_tool("systemctl", &["disable", "--quiet", old]);
                let p = Path::new(UNIT_DIR).join(old);
                fs::remove_file(&p).map_err(|e| format!("cannot remove {}: {e}", p.display()))?;
                println!("Removed {old}: the drive is mounted at {} instead.", at.display());
            }
            write_atomic(&Path::new(UNIT_DIR).join(name), mount_unit(&cfg, at, &options).as_bytes(), 0o644)?;
            vec![name.clone()]
        }
        None => old_mounts,
    };
    if !mounts.is_empty() {
        write_atomic(&dropin, device_dropin().as_bytes(), 0o644)?;
    }
    write_mount_permissions(&cfg, bin, &conf, &mounts)?;
    run_tool("systemctl", &["daemon-reload"])?;
    if let Err(e) = run_tool("udevadm", &["control", "--reload"]) {
        warn!("{e}; udev picks the new rule up within a few seconds");
    }
    let mut units = vec![unit.clone()];
    units.extend(mounts.iter().cloned());
    let mut enable = vec!["enable", "--quiet"];
    enable.extend(units.iter().map(String::as_str));
    run_tool("systemctl", &enable)?;
    println!(
        "{} {}: it starts at boot{}.",
        if had { "Updated" } else { "Installed" },
        units.join(" and "),
        if mounts.is_empty() { "" } else { " and mounts the drive" }
    );
    println!("The drive's device is {} while it is served.", device_link(&cfg));
    let running = unit_state(&unit) == "active";
    if start_after || (running && mount.is_some()) {
        // A running service only needs its new mount started.
        start_units(&cfg, &units)?;
    } else if !running {
        println!("Start it with: cachedisk service start -c {}", conf.display());
    }
    if running && copied {
        println!("The service runs its old program until: cachedisk service restart -c {}", conf.display());
    }
    Ok(())
}

fn uninstall(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    must_be_root()?;
    let unit = unit_name(&cfg);
    let unit_path = Path::new(UNIT_DIR).join(&unit);
    if !unit_path.exists() {
        return Err(format!("{unit} is not installed"));
    }
    let mounts = our_mount_units(&unit);
    for m in &mounts {
        if unit_state(m) == "active" {
            run_tool("systemctl", &["stop", m])
                .map_err(|e| format!("cannot unmount the drive ({e}); close what uses it and try again"))?;
            println!("Unmounted ({m}).");
        }
    }
    if serve::stop_and_wait(&cfg)? {
        println!("Stopped.");
    }
    let mut disable = vec!["disable", "--quiet", unit.as_str()];
    disable.extend(mounts.iter().map(String::as_str));
    if let Err(e) = run_tool("systemctl", &disable) {
        warn!("{e}");
    }
    for p in std::iter::once(unit_path).chain(mounts.iter().map(|m| Path::new(UNIT_DIR).join(m))) {
        fs::remove_file(&p).map_err(|e| format!("cannot remove {}: {e}", p.display()))?;
    }
    let stop_unit = stop_unit_name(&cfg);
    remove_ours(&Path::new(UNIT_DIR).join(&stop_unit), STOP_MARK);
    remove_ours(&polkit_rule_path(&cfg), RULE_MARK);
    let _ = fs::remove_file(rule_path(&cfg));
    if let Ok(dropin) = device_dropin_path(&cfg) {
        if fs::read_to_string(&dropin).is_ok_and(|t| t.starts_with(MARK)) {
            let _ = fs::remove_file(&dropin);
            // The folder goes too, unless it holds someone else's file.
            let _ = dropin.parent().map(fs::remove_dir);
        }
    }
    run_tool("systemctl", &["daemon-reload"])?;
    let _ = run_tool("systemctl", &["reset-failed", &unit, &stop_unit]);
    let _ = run_tool("udevadm", &["control", "--reload"]);
    println!(
        "Uninstalled {}. The program stays in {}; the cache and the volume are untouched.",
        unit,
        program().display()
    );
    Ok(())
}

/// After `cachedisk allow-mount` changed the drive's `mount_users`: writes
/// the stop request and the permission rule again from its settings, for
/// the program and settings file its service runs with. Nothing else
/// changes (whether the units start at boot, say).
pub(crate) fn update_mount_permissions(cfg: &Config) -> Result<(), String> {
    must_be_root()?;
    let unit = unit_name(cfg);
    let path = Path::new(UNIT_DIR).join(&unit);
    let text = fs::read_to_string(&path).map_err(|_| format!("{unit} is not installed"))?;
    let words = text.lines().find_map(|l| l.strip_prefix("ExecStart=")).map(split_systemd).unwrap_or_default();
    let (Some(exe), Some(conf)) = (words.first(), config_arg(&words)) else {
        return Err(format!("{} names no program and settings file", path.display()));
    };
    write_mount_permissions(cfg, Path::new(exe), &conf, &our_mount_units(&unit))?;
    run_tool("systemctl", &["daemon-reload"])
}

fn start(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    must_be_root()?;
    let unit = unit_name(&cfg);
    if !Path::new(UNIT_DIR).join(&unit).exists() {
        return Err(format!("{unit} is not installed (cachedisk service install -c {})", cfg.file.display()));
    }
    let mut units = vec![unit.clone()];
    units.extend(our_mount_units(&unit));
    start_units(&cfg, &units)
}

/// Starts the units without waiting on systemd (the service waits for the
/// NAS as long as it takes), and follows the status file until the drive
/// is served. Never asks for a password: an account without the right to
/// start them gets an error.
pub(crate) fn start_units(cfg: &Config, units: &[String]) -> Result<(), String> {
    let old_pid = read_status(&cfg.status_path).ok().and_then(|st| st.get("pid").cloned());
    let running = unit_state(&units[0]) == "active";
    let asked = status::unix(SystemTime::now());
    let mut args = vec!["--no-ask-password", "start", "--no-block"];
    args.extend(units.iter().map(String::as_str));
    run_tool("systemctl", &args)?;
    println!("Starting {}...", units[0]);
    wait_serving(cfg, &units[0], &units[1..], if running { None } else { old_pid }, asked)
}

/// Follows the status file until a serve other than `old_pid`, started at
/// or after `asked`, serves the drive, systemd has its word for it, and the
/// `mounts` are mounted.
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
        let st = read_status(&cfg.status_path).ok();
        let fresh = st.filter(|m| {
            m.get("updated_unix").and_then(|v| v.parse::<u64>().ok()) >= Some(asked)
                && (old_pid.is_none() || m.get("pid") != old_pid.as_ref())
        });
        if let Some(m) = &fresh {
            let state = m.get("state").map_or("?", |s| s.as_str());
            let drive = m.get("drive").map_or("-", |s| s.as_str());
            let now = format!("{state}; drive: {drive}");
            if now != said {
                println!("  {now}");
                said = now;
            }
            // systemd calls the unit active once serve has told it so.
            if state == "serving" && drive.starts_with("/dev/nbd") && unit_state(unit) == "active" {
                let states: Vec<String> = mounts.iter().map(|m| unit_state(m)).collect();
                // Failed, or its start job ended without mounting (a unit it
                // needs, such as the mount of a folder above it, failed).
                if let Some(i) = (0..mounts.len())
                    .find(|&i| states[i] == "failed" || states[i] == "inactive" && !has_job(&mounts[i]))
                {
                    return Err(format!(
                        "the drive is served, but {m} did not mount it; see systemctl status {m} and journalctl -b -u {m}",
                        m = mounts[i]
                    ));
                }
                if states.iter().all(|s| s == "active") {
                    println!("{unit} is serving the drive as {} ({}).", drive, device_link(cfg));
                    return Ok(());
                }
            }
        }
        if t.elapsed() > Duration::from_secs(2) && unit_state(unit) == "failed" {
            let why = fresh.and_then(|m| m.get("error").cloned()).unwrap_or_else(|| "see its log".into());
            return Err(format!("{unit} failed: {why} (journalctl -u {unit})"));
        }
        if t.elapsed() > START_WAIT {
            return Err(format!(
                "{unit} has not served the drive after {} s; see cachedisk status -c {} and journalctl -u {unit}",
                START_WAIT.as_secs(),
                cfg.file.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// `service restart`: the running serve stops without detaching the
/// device, systemd starts the program again (a new one, after an
/// upgrade), and it takes the device back. A mount stays mounted.
fn restart(args: &[String]) -> Result<(), String> {
    let cfg = parse_args(args, |_, _| Ok(false))?;
    must_be_root()?;
    let unit = unit_name(&cfg);
    if unit_state(&unit) != "active" {
        return Err(format!("{unit} is not running; start it with cachedisk service start -c {}", cfg.file.display()));
    }
    let old_pid = read_status(&cfg.status_path).ok().and_then(|st| st.get("pid").cloned());
    let asked = status::unix(SystemTime::now());
    if !shutdown::signal_serve(&cfg, Reason::Restart)? {
        return Err(format!("{unit} is running, but holds no cache lock: see journalctl -u {unit}"));
    }
    println!("Restarting {unit} in place...");
    wait_serving(&cfg, &unit, &[], old_pid.or(Some(String::new())), asked)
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
    // journald takes each line's priority from its "<N>" prefix.
    logging::set_sink(Box::new(|level, line| {
        let prio = match level {
            logging::ERROR => 3,
            logging::WARN => 4,
            logging::INFO => 6,
            _ => 7,
        };
        eprintln!("<{prio}>{line}");
        if level <= logging::WARN {
            status::note_problem(line);
        }
    }));
    cachedisk_engine::set_warning_sink(|m| warn!("{}", m));
    if cfg.frontend != Frontend::Nbd {
        return Err("the Linux service serves the drive through the NBD driver: set frontend = nbd".into());
    }
    crate::nbd::harden();
    shutdown::install(Mode::Service);
    let mut host = Systemd::new(cfg.backend.place());
    serve::run(&cfg, &mut host)?;
    if shutdown::reason() == Some(Reason::Restart) {
        info!("exiting with status {RESTART_STATUS}: systemd starts cachedisk again, and it takes the device back");
        std::process::exit(RESTART_STATUS);
    }
    Ok(())
}

/// The service's side of systemd's notify protocol (sd_notify(3)), without
/// libsystemd: datagrams to $NOTIFY_SOCKET.
struct Systemd {
    notify: Option<(UnixDatagram, SocketAddr)>,
    watchdog: Option<Duration>,
    last_ping: Instant,
    last_status: Instant,
    /// Where the backend's volume is, for the status line ("NAS").
    place: &'static str,
}

impl Systemd {
    fn new(place: &'static str) -> Systemd {
        let notify = std::env::var("NOTIFY_SOCKET").ok().and_then(|p| {
            let addr = match p.strip_prefix('@') {
                Some(name) => SocketAddr::from_abstract_name(name.as_bytes()).ok()?,
                None => SocketAddr::from_pathname(&p).ok()?,
            };
            Some((UnixDatagram::unbound().ok()?, addr))
        });
        // The watchdog is ours only if WATCHDOG_PID is unset or names us.
        let ours = std::env::var("WATCHDOG_PID").map_or(true, |p| p == std::process::id().to_string());
        let watchdog = std::env::var("WATCHDOG_USEC")
            .ok()
            .and_then(|u| u.parse::<u64>().ok())
            .filter(|&u| ours && u > 0)
            .map(Duration::from_micros);
        let now = Instant::now();
        Systemd { notify, watchdog, last_ping: now, last_status: now, place }
    }

    fn send(&self, msg: &str) {
        if let Some((sock, addr)) = &self.notify {
            if let Err(e) = sock.send_to_addr(msg.as_bytes(), addr) {
                warn!("cannot notify systemd ({msg:?}): {e}");
            }
        }
    }

    fn ping(&mut self) {
        if let Some(w) = self.watchdog {
            if self.last_ping.elapsed() >= w / 4 {
                self.send("WATCHDOG=1");
                self.last_ping = Instant::now();
            }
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
                let text = format!("STATUS=detaching: writing the write log back to the {}", self.place);
                self.send(&text)
            }
            // A restart in place is not a stop: systemd must start it again.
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
        if self.last_status.elapsed() >= Duration::from_secs(10) {
            self.last_status = Instant::now();
            let s = cx.engine.stats();
            let link = cx.engine.link_status();
            self.send(&format!(
                "STATUS=serving; {} MiB in the write log; {} {}",
                s.log.used >> 20,
                self.place,
                match link.state {
                    cachedisk_engine::LinkState::Up => "reachable",
                    cachedisk_engine::LinkState::Down => "away",
                    cachedisk_engine::LinkState::Fenced => "fenced",
                }
            ));
        }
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
