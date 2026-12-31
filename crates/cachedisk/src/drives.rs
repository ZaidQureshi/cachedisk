//! `cachedisk drives`: the drives installed on this computer as services, each
//! with its service's state, its settings, its status file and where its
//! file systems are mounted, for people and (with `--json`) for the cachedisk
//! app. Needs no administrator rights: where the configuration is for
//! administrators only (Windows), the status file, which everyone may read,
//! still says what the drive is doing and where its cache is.

use crate::admin::fmt_size;
use crate::backend::{self, VolumeId};
use crate::config::Config;
use crate::json::{self, obj, Json};
use crate::status::{age, read_status};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// A drive's service, as the service manager reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    pub name: String,
    /// The Windows service, systemd unit or launchd label.
    pub service: String,
    /// running, stopped, starting, stopping, failed or unknown.
    pub state: &'static str,
    pub pid: Option<u32>,
    pub at_boot: Option<bool>,
    /// The settings file that the service's command line names.
    pub config: Option<PathBuf>,
}

fn installed() -> Result<Vec<Installed>, String> {
    #[cfg(windows)]
    return crate::service::installed();
    #[cfg(target_os = "linux")]
    return crate::systemd::installed();
    #[cfg(target_os = "macos")]
    return crate::launchd::installed();
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    Ok(Vec::new())
}

/// NAME in lower case, of a service called `prefix` + NAME in any case, as Windows compares them.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn drive_of(service: &str, prefix: &str) -> Option<String> {
    let (start, name) = (service.get(..prefix.len())?, &service[prefix.len()..]);
    (start.eq_ignore_ascii_case(prefix) && !name.is_empty()).then(|| name.to_ascii_lowercase())
}

/// The settings file that a command line names.
pub(crate) fn config_arg(args: &[String]) -> Option<PathBuf> {
    let at = args.iter().position(|a| a == "-c" || a == "--config")?;
    args.get(at + 1).map(PathBuf::from)
}

/// Splits at whitespace outside double quotes, which are dropped. With `escapes`, a backslash takes the next
/// character as it is.
fn split(cmd: &str, escapes: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut word: Option<String> = None;
    let mut quoted = false;
    let mut chars = cmd.chars();
    while let Some(c) = chars.next() {
        if c.is_whitespace() && !quoted {
            out.extend(word.take());
            continue;
        }
        let w = word.get_or_insert_with(String::new);
        match c {
            '"' => quoted = !quoted,
            '\\' if escapes => w.extend(chars.next()),
            _ => w.push(c),
        }
    }
    out.extend(word);
    out
}

/// A Windows service's command line. The paths that `service install` writes never end in a backslash.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn split_command_line(cmd: &str) -> Vec<String> {
    split(cmd, false)
}

/// The value of a systemd `ExecStart=` line, where `%%` stands for `%`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn split_systemd(cmd: &str) -> Vec<String> {
    split(cmd, true).iter().map(|w| w.replace("%%", "%")).collect()
}

/// A mounted file system of a drive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    /// `G:\`, `/mnt/data`.
    pub at: String,
    pub label: Option<String>,
    pub file_system: Option<String>,
    pub size: Option<u64>,
    pub free: Option<u64>,
}

struct Drive {
    installed: Installed,
    config: Result<Config, String>,
    status_path: Option<PathBuf>,
    status: Result<BTreeMap<String, String>, String>,
    volumes: Vec<Volume>,
    mount_without_admin: bool,
}

/// Whether `cachedisk mount` and `unmount` work for this account without admin rights.
#[cfg(windows)]
fn mount_without_admin(inst: &Installed, config: &Result<Config, String>) -> bool {
    config.is_ok() && crate::service::may_start_and_stop(&inst.service)
}

/// Only a hint: polkit decides, by a rule this account may not be able to read.
#[cfg(target_os = "linux")]
fn mount_without_admin(_: &Installed, config: &Result<Config, String>) -> bool {
    extern "C" {
        fn geteuid() -> u32;
    }
    let Ok(cfg) = config else { return false };
    // SAFETY: takes nothing and cannot fail.
    let uid = unsafe { geteuid() };
    let named = || crate::accounts::by_uid(uid).ok().flatten().is_some_and(|a| cfg.mount_users.contains(&a.name));
    uid == 0 || named() && crate::systemd::unit_path(&crate::systemd::stop_unit_name(cfg)).exists()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn mount_without_admin(_: &Installed, _: &Result<Config, String>) -> bool {
    false
}

fn config_of(inst: &Installed) -> Result<Config, String> {
    let file = inst.config.as_ref().ok_or("the service's command line names no configuration file")?;
    Config::load(file)
}

/// Where the settings put the status file, or if they cannot be read, its default place beside them.
fn status_path(inst: &Installed, config: &Result<Config, String>) -> Option<PathBuf> {
    match config {
        Ok(c) => Some(c.status_path.clone()),
        Err(_) => Some(inst.config.as_ref()?.with_file_name(format!("{}.status", inst.name))),
    }
}

/// The file systems of a drive that is being served; `None` if it is not. An old status file may name a disk
/// that is gone.
fn served_volumes(st: &BTreeMap<String, String>) -> Option<Vec<Volume>> {
    let serving = st.get("state").is_some_and(|s| s == "serving") && age(st).is_some_and(|a| a <= 5);
    serving.then(|| st.get("drive").map(|d| volumes(d)).unwrap_or_default())
}

fn look(installed: Installed) -> Drive {
    let config = config_of(&installed);
    let status_path = status_path(&installed, &config);
    let status = status_path.as_deref().ok_or("no status file".to_string()).and_then(read_status);
    let running = status.as_ref().ok().filter(|_| installed.state == "running");
    Drive {
        volumes: running.and_then(served_volumes).unwrap_or_default(),
        mount_without_admin: mount_without_admin(&installed, &config),
        installed,
        config,
        status_path,
        status,
    }
}

/// The volume each drive set up here uses: its name and volume ID, from its settings, or where those are for
/// administrators only (Windows) from its status file, which every account may read.
pub(crate) fn volumes_in_use() -> Vec<(String, VolumeId)> {
    let volume = |inst: Installed| {
        let config = config_of(&inst);
        let id = match &config {
            Ok(c) => c.backend.id(),
            Err(_) => volume_in_status(&read_status(&status_path(&inst, &config)?).ok()?)?,
        };
        Some((inst.name, id))
    };
    installed().unwrap_or_default().into_iter().filter_map(volume).collect()
}

/// The volume that a status file names; up to 0.4 it had only an iSCSI volume's serial number or a file's path.
fn volume_in_status(st: &BTreeMap<String, String>) -> Option<VolumeId> {
    let (backend, value) = match (st.get("backend"), st.get("nas_serial")) {
        (Some(b), _) => (backend::kind(b)?.name(), st.get("volume")?),
        (None, Some(serial)) => ("iscsi", serial),
        (None, None) => ("file", st.get("nas_path")?),
    };
    Some(VolumeId { backend, value: value.clone() })
}

/// A drive being served.
pub(crate) struct Served {
    pub name: String,
    pub volumes: Vec<Volume>,
}

/// The drives that their services serve and that are mounted.
pub(crate) fn served() -> Result<Vec<Served>, String> {
    let drives = installed()?.into_iter().map(look).filter(|d| !d.volumes.is_empty());
    Ok(drives.map(|d| Served { name: d.installed.name, volumes: d.volumes }).collect())
}

/// The drive of this configuration, whether its service or a console serves it.
pub(crate) fn served_with(cfg: &Config) -> Result<Served, String> {
    let volumes = served_volumes(&read_status(&cfg.status_path)?)
        .ok_or_else(|| format!("the drive {} is not being served", cfg.name))?;
    Ok(Served { name: cfg.name.clone(), volumes })
}

/// From a Windows status file's drive line: `logged in, disk 5, 4 of 4 connections`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn disk_number(drive: &str) -> Option<u32> {
    let rest = drive.strip_prefix("logged in, disk ")?;
    rest.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// From a Linux or macOS status file's drive line: `/dev/nbd0 mounted at /mnt/a, /mnt/b`.
#[cfg_attr(windows, allow(dead_code))]
fn mount_points(drive: &str) -> Vec<String> {
    let at = drive.split_once(" mounted at ").map(|(_, at)| at.split(", ").map(str::to_string));
    at.into_iter().flatten().collect()
}

#[cfg(windows)]
fn volumes(drive: &str) -> Vec<Volume> {
    use cachedisk_engine::win;
    let devices = disk_number(drive).and_then(|disk| win::volumes_on_disk(disk).ok()).unwrap_or_default();
    let mut out = Vec::new();
    for at in devices.iter().flat_map(|d| win::volume_mount_points(d).unwrap_or_default()) {
        let space = win::volume_space(&at).ok();
        out.push(Volume {
            label: space.as_ref().map(|s| s.label.clone()),
            file_system: space.as_ref().map(|s| s.file_system.clone()),
            size: space.as_ref().map(|s| s.size),
            free: space.as_ref().map(|s| s.free),
            at,
        });
    }
    out
}

#[cfg(not(windows))]
fn volumes(drive: &str) -> Vec<Volume> {
    let volume = |at: String| {
        let (size, free, file_system) = crate::localdisks::fs_space(&at)
            .map_or((None, None, None), |(size, free, fs)| (Some(size), Some(free), Some(fs)));
        Volume { at, label: None, file_system, size, free }
    };
    mount_points(drive).into_iter().map(volume).collect()
}

/// The settings the app shows; secrets are in files of their own.
fn settings(c: &Config) -> Json {
    let b = &c.backend;
    let o = obj()
        .add("name", c.name.as_str())
        .add("backend", b.kind().name())
        .add("volume", b.id().value)
        .add("volume_about", b.describe())
        .add("noun", b.noun())
        .add("place", b.place());
    b.facts()
        .into_iter()
        .fold(o, |o, (k, v)| o.add(k, v))
        .add("cache_path", c.cache_path.as_path())
        .add("cache_size_bytes", c.cache_size)
        .add("log_size_bytes", c.log_size)
        .add("status_path", c.status_path.as_path())
        .add("log_path", c.log_path.as_path())
}

impl Drive {
    fn json(&self) -> Json {
        let i = &self.installed;
        let status = self.status.as_ref();
        let volume = |v: &Volume| {
            obj()
                .add("at", v.at.as_str())
                .add("label", v.label.as_deref())
                .add("file_system", v.file_system.as_deref())
                .add("size_bytes", v.size)
                .add("free_bytes", v.free)
        };
        obj()
            .add("name", i.name.as_str())
            .add("service", i.service.as_str())
            .add("service_state", i.state)
            .add("pid", i.pid)
            .add("start_at_boot", i.at_boot)
            .add("mount_without_admin", self.mount_without_admin)
            .add("config", i.config.as_deref())
            .add("config_error", self.config.as_ref().err().cloned())
            .add("settings", self.config.as_ref().ok().map(settings))
            .add("status_path", self.status_path.as_deref())
            .add("status", status.ok().map(json::status_object))
            .add("status_error", status.err().cloned())
            .add("status_age_seconds", status.ok().and_then(age))
            .add("volumes", self.volumes.iter().map(volume).collect::<Vec<_>>())
    }

    fn print(&self) {
        let i = &self.installed;
        let pid = i.pid.map(|p| format!(" (process {p})")).unwrap_or_default();
        let boot = match i.at_boot {
            Some(true) => ", starts with the computer",
            Some(false) => ", does not start with the computer",
            None => "",
        };
        println!("{}: service {} is {}{pid}{boot}", i.name, i.service, i.state);
        if let Some(c) = &i.config {
            println!("  config  {}", c.display());
        }
        match &self.status {
            Ok(st) => {
                let state = st.get("state").map_or("?", String::as_str);
                let stale = match age(st) {
                    Some(a) if a > 5 && state != "stopped" => format!(" (written {a} s ago and not since)"),
                    _ => String::new(),
                };
                println!("  state   {state}{stale}");
                for key in ["nas", "drive", "cache", "reads", "log"] {
                    if let Some(v) = st.get(key) {
                        println!("  {key:<7} {v}");
                    }
                }
            }
            Err(e) => println!("  status  {e}"),
        }
        for v in &self.volumes {
            let mut line = format!("  mounted {}", v.at);
            if let Some(l) = v.label.as_deref().filter(|l| !l.is_empty()) {
                line += &format!(" \"{l}\"");
            }
            if let Some(f) = &v.file_system {
                line += &format!(", {f}");
            }
            if let (Some(size), Some(free)) = (v.size, v.free) {
                line += &format!(", {} used of {}", fmt_size(size.saturating_sub(free)), fmt_size(size));
            }
            println!("{line}");
        }
    }
}

/// Whether `--json`, the one option of a command, was given.
pub(crate) fn json_flag(args: &[String]) -> Result<bool, String> {
    match args.iter().find(|a| *a != "--json") {
        Some(a) => Err(format!("unknown option {a:?}")),
        None => Ok(!args.is_empty()),
    }
}

pub fn drives(args: &[String]) -> Result<(), String> {
    let as_json = json_flag(args)?;
    let list: Vec<Drive> = installed()?.into_iter().map(look).collect();
    let old = crate::migrate::old_drive_names();
    if as_json {
        let drives: Vec<Json> = list.iter().map(Drive::json).collect();
        print!("{}", obj().add("drives", drives).add("nasdisk_drives", old).pretty());
        return Ok(());
    }
    if list.is_empty() && old.is_empty() {
        println!("No drives are installed (cachedisk service install sets one up to start with the computer).");
    }
    for (n, d) in list.iter().enumerate() {
        if n > 0 {
            println!();
        }
        d.print();
    }
    if !old.is_empty() {
        if !list.is_empty() {
            println!();
        }
        println!(
            "Set up by nasdisk, as cachedisk was called up to 0.2: {}. To move {} to cachedisk, run cachedisk \
             migrate {}.",
            old.join(", "),
            if old.len() == 1 { "it" } else { "them" },
            if cfg!(windows) { "as administrator" } else { "as root" }
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn status_files_name_their_volume() {
        let st = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let id = |b: &'static str, v: &str| Some(crate::backend::VolumeId { backend: b, value: v.into() });
        let now = st(&[("backend", "disk"), ("volume", "3F0E9C1A-5B2D-4C8E-9F7A-1B2C3D4E5F60"), ("nas_serial", "x")]);
        assert_eq!(volume_in_status(&now), id("disk", "3F0E9C1A-5B2D-4C8E-9F7A-1B2C3D4E5F60"));
        // Written by cachedisk 0.4 or before.
        assert_eq!(volume_in_status(&st(&[("nas_serial", "6589CFC"), ("nas_target", "t")])), id("iscsi", "6589CFC"));
        assert_eq!(volume_in_status(&st(&[("nas_path", "/srv/n.img")])), id("file", "/srv/n.img"));
        assert_eq!(volume_in_status(&st(&[("state", "stopped")])), None);
        assert_eq!(volume_in_status(&st(&[("backend", "floppy"), ("volume", "a")])), None);
    }

    #[test]
    fn service_names_give_their_drive() {
        assert_eq!(drive_of("cachedisk-games", "cachedisk-"), Some("games".into()));
        assert_eq!(drive_of("CacheDisk-Games", "cachedisk-"), Some("games".into()));
        assert_eq!(drive_of("nasdisk-games", "nasdisk-"), Some("games".into()));
        assert_eq!(drive_of("nasdisk-games", "cachedisk-"), None);
        assert_eq!(drive_of("cachedisk-", "cachedisk-"), None);
        assert_eq!(drive_of("cache", "cachedisk-"), None);
        assert_eq!(drive_of("cachedisé-x", "cachedisk-"), None);
    }

    #[test]
    fn windows_command_lines() {
        let args = split_command_line(
            r#""C:\Program Files\cachedisk\cachedisk.exe" service-run -c "C:\ProgramData\cachedisk\games.conf""#,
        );
        assert_eq!(
            args,
            strings(&[
                r"C:\Program Files\cachedisk\cachedisk.exe",
                "service-run",
                "-c",
                r"C:\ProgramData\cachedisk\games.conf"
            ])
        );
        assert_eq!(config_arg(&args), Some(PathBuf::from(r"C:\ProgramData\cachedisk\games.conf")));
        assert_eq!(split_command_line("  a  \"\"  b "), strings(&["a", "", "b"]));
        assert_eq!(config_arg(&strings(&["x", "--config", "y"])), Some(PathBuf::from("y")));
        assert_eq!(config_arg(&strings(&["x", "-c"])), None);
    }

    #[test]
    fn systemd_command_lines() {
        let args = split_systemd(r#""/usr/local/bin/cachedisk" service-run -c "/etc/nas disk/a\"b\\c%%d.conf""#);
        assert_eq!(args, strings(&["/usr/local/bin/cachedisk", "service-run", "-c", r#"/etc/nas disk/a"b\c%d.conf"#]));
    }

    #[test]
    fn drive_lines() {
        assert_eq!(disk_number("logged in, disk 5"), Some(5));
        assert_eq!(disk_number("logged in, disk 12"), Some(12));
        // With several connections, the service says how many it has.
        assert_eq!(disk_number("logged in, disk 5, 4 of 4 connections"), Some(5));
        assert_eq!(disk_number("logged in, disk 7, 1 of 2 connections"), Some(7));
        assert_eq!(disk_number("logged in, waiting for its disk"), None);
        assert_eq!(disk_number("logged in, waiting for its disk, 1 of 2 connections"), None);
        assert_eq!(disk_number("logged in, disk "), None);
        assert_eq!(disk_number("not logged in (refused)"), None);
        assert_eq!(disk_number("-"), None);
        assert_eq!(mount_points("/dev/nbd0 mounted at /mnt/a, /mnt/b c"), strings(&["/mnt/a", "/mnt/b c"]));
        assert!(mount_points("/dev/nbd0 (not mounted)").is_empty());
        assert!(mount_points("/dev/disk5 ejected").is_empty());
    }

    #[test]
    fn unreadable_configuration_uses_the_default_status_path() {
        let inst = Installed {
            name: "games".into(),
            service: "cachedisk-games".into(),
            state: "running",
            pid: Some(7),
            at_boot: Some(true),
            config: Some(PathBuf::from("/nowhere/cachedisk/games.conf")),
        };
        let d = look(inst.clone());
        assert!(d.config.is_err());
        assert_eq!(d.status_path, Some(PathBuf::from("/nowhere/cachedisk/games.status")));
        assert!(d.status.is_err());
        assert!(d.volumes.is_empty());
        let j = d.json().pretty();
        for want in [
            "\"name\": \"games\"",
            "\"service_state\": \"running\"",
            "\"pid\": 7",
            "\"start_at_boot\": true",
            "\"settings\": null",
            "\"status\": null",
            "\"volumes\": []",
        ] {
            assert!(j.contains(want), "{want} in {j}");
        }
    }

    #[test]
    fn readable_drive_with_its_status() {
        let dir = std::env::temp_dir().join(format!("cachedisk-drives-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let conf = dir.join("t.conf");
        std::fs::write(&conf, "nas_path = n\ncache_path = c.bin\ncache_size = 2G\nname = t\n").unwrap();
        let cfg = Config::load(&conf).unwrap();
        crate::status::StatusFile::new(&cfg);
        let inst = Installed {
            name: "t".into(),
            service: "cachedisk-t".into(),
            state: "stopped",
            pid: None,
            at_boot: Some(false),
            config: Some(conf.clone()),
        };
        let d = look(inst);
        assert_eq!(d.status.as_ref().unwrap()["state"], "starting");
        let j = d.json().pretty();
        for want in ["\"cache_size_bytes\": 2147483648", "\"state\": \"starting\"", "\"config_error\": null"] {
            assert!(j.contains(want), "{want} in {j}");
        }
        assert!(j.contains("c.bin"), "{j}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lists_without_failing() {
        // Whatever is installed here (normally nothing); needs no rights.
        installed().unwrap();
    }
}
