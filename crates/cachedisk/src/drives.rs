//! `cachedisk drives`: the drives installed on this computer as services, each
//! with its service's state, its settings, its status file and where its
//! file systems are mounted, for people and (with `--json`) for the cachedisk
//! app. Needs no administrator rights: where the configuration is for
//! administrators only (Windows), the status file, which everyone may read,
//! still says what the drive is doing and where its cache is.

use crate::admin::fmt_size;
use crate::config::Config;
use crate::json::{self, obj, Json};
use crate::status::{age, read_status};
use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;

/// A drive installed as a service, as the service manager reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    /// The drive's name (the configuration's `name`).
    pub name: String,
    /// The service: a Windows service, a systemd unit or a launchd label.
    pub service: String,
    /// running, stopped, starting, stopping, failed or unknown.
    pub state: &'static str,
    pub pid: Option<u32>,
    /// Whether the drive starts with the computer.
    pub at_boot: Option<bool>,
    /// The configuration file, from the service's command line.
    pub config: Option<PathBuf>,
}

/// The drives the service manager knows.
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

/// The drive a service named `prefix` + NAME serves, in lower case, if
/// the service's name starts that way: Windows compares service names
/// without regard to case.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn drive_of(service: &str, prefix: &str) -> Option<String> {
    let rest = service.get(prefix.len()..)?;
    (service[..prefix.len()].eq_ignore_ascii_case(prefix) && !rest.is_empty()).then(|| rest.to_ascii_lowercase())
}

/// The configuration file a command line names with `-c` or `--config`.
pub(crate) fn config_arg(args: &[String]) -> Option<PathBuf> {
    args.windows(2).find(|w| w[0] == "-c" || w[0] == "--config").map(|w| PathBuf::from(&w[1]))
}

/// A Windows service's command line as arguments: double quotes group, and
/// are dropped (the paths `service install` writes never end in a
/// backslash).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn split_command_line(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let (mut cur, mut quoted, mut any) = (String::new(), false, false);
    for c in cmd.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(cur);
    }
    out
}

/// A systemd `ExecStart=` line as arguments: double quotes group, a
/// backslash takes the next character as it is, and `%%` is a `%`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn split_systemd(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let (mut cur, mut quoted, mut any) = (String::new(), false, false);
    let mut chars = cmd.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
                any = true;
            }
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    out.push(std::mem::take(&mut cur).replace("%%", "%"));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(cur.replace("%%", "%"));
    }
    out
}

/// A mounted file system of a drive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    /// Where: `G:\`, `/mnt/data`.
    pub at: String,
    pub label: Option<String>,
    pub file_system: Option<String>,
    pub size: Option<u64>,
    pub free: Option<u64>,
}

/// One installed drive, with everything that can be found out about it.
struct Drive {
    installed: Installed,
    config: Result<Config, String>,
    status_path: Option<PathBuf>,
    status: Result<BTreeMap<String, String>, String>,
    volumes: Vec<Volume>,
    /// Whether this account can mount and unmount it (`cachedisk mount` and
    /// `unmount`) without administrator rights.
    mount_without_admin: bool,
}

/// Whether `cachedisk mount` and `unmount` work for this account without
/// administrator rights: it can read the settings, start the service and
/// send it cachedisk's stop request.
#[cfg(windows)]
fn mount_without_admin(inst: &Installed, config: &Result<Config, String>) -> bool {
    config.is_ok() && crate::service::may_start_and_stop(&inst.service)
}

/// Linux: a hint, not a promise. Root may; another account may when the
/// drive's `mount_users` names it and its stop request is installed (the
/// permission rule may not be readable to check, and polkit decides).
#[cfg(target_os = "linux")]
fn mount_without_admin(_: &Installed, config: &Result<Config, String>) -> bool {
    extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: no arguments, no failure.
    let uid = unsafe { geteuid() };
    let Ok(cfg) = config else { return false };
    if uid == 0 {
        return true;
    }
    let me = crate::accounts::by_uid(uid).ok().flatten();
    me.is_some_and(|a| cfg.mount_users.contains(&a.name))
        && Path::new("/etc/systemd/system").join(crate::systemd::stop_unit_name(cfg)).exists()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn mount_without_admin(_: &Installed, _: &Result<Config, String>) -> bool {
    false
}

/// The status file's path: from the configuration, or where it is by
/// default (beside the configuration) when that cannot be read.
fn status_path(inst: &Installed, cfg: &Result<Config, String>) -> Option<PathBuf> {
    match cfg {
        Ok(c) => Some(c.status_path.clone()),
        Err(_) => inst.config.as_ref().map(|f| f.with_file_name(format!("{}.status", inst.name))),
    }
}

fn look(inst: Installed) -> Drive {
    let config = match &inst.config {
        Some(f) => Config::load(f),
        None => Err("the service's command line names no configuration file".to_string()),
    };
    let status_path = status_path(&inst, &config);
    let status = match &status_path {
        Some(p) => read_status(p),
        None => Err("no status file".to_string()),
    };
    // Only a drive being served has file systems to ask about; a stale
    // status file would point at a disk that is gone.
    let volumes = match &status {
        Ok(st)
            if inst.state == "running"
                && st.get("state").is_some_and(|s| s == "serving")
                && age(st).is_some_and(|a| a <= 5) =>
        {
            st.get("drive").map(|d| volumes(d)).unwrap_or_default()
        }
        _ => Vec::new(),
    };
    let mount_without_admin = mount_without_admin(&inst, &config);
    Drive { installed: inst, config, status_path, status, volumes, mount_without_admin }
}

/// The volume each drive set up here uses: its name and volume ID, from its
/// settings, or where those are for administrators only (Windows) from its
/// status file, which every account may read.
pub(crate) fn volumes_in_use() -> Vec<(String, crate::backend::VolumeId)> {
    let Ok(all) = installed() else { return Vec::new() };
    all.into_iter()
        .filter_map(|inst| {
            let config = match &inst.config {
                Some(f) => Config::load(f),
                None => Err(String::new()),
            };
            let id = match &config {
                Ok(c) => c.backend.id(),
                Err(_) => volume_in_status(&read_status(&status_path(&inst, &config)?).ok()?)?,
            };
            Some((inst.name, id))
        })
        .collect()
}

/// The volume a status file names. One written before backends (up to 0.4)
/// names none, but its iSCSI volume's serial number or its file.
fn volume_in_status(st: &BTreeMap<String, String>) -> Option<crate::backend::VolumeId> {
    use crate::backend::{kind, VolumeId};
    match (st.get("backend"), st.get("volume"), st.get("nas_serial"), st.get("nas_path")) {
        (Some(b), Some(v), _, _) => Some(VolumeId { backend: kind(b)?.name(), value: v.clone() }),
        (None, _, Some(serial), _) => Some(VolumeId { backend: "iscsi", value: serial.clone() }),
        (None, _, None, Some(path)) => Some(VolumeId { backend: "file", value: path.clone() }),
        _ => None,
    }
}

/// A drive being served, and where its file systems are mounted (for
/// `cachedisk games` and `cachedisk prefetch --game`).
pub(crate) struct Served {
    pub name: String,
    pub volumes: Vec<Volume>,
}

/// The drives installed as services that are being served.
pub(crate) fn served() -> Result<Vec<Served>, String> {
    Ok(installed()?
        .into_iter()
        .map(look)
        .filter(|d| !d.volumes.is_empty())
        .map(|d| Served { name: d.installed.name, volumes: d.volumes })
        .collect())
}

/// The drive of this configuration, served by its service or from a
/// console, with where its file systems are mounted (from its status
/// file).
pub(crate) fn served_with(cfg: &Config) -> Result<Served, String> {
    let st = read_status(&cfg.status_path)?;
    let serving = st.get("state").is_some_and(|s| s == "serving") && age(&st).is_some_and(|a| a <= 5);
    if !serving {
        return Err(format!("the drive {} is not being served", cfg.name));
    }
    Ok(Served { name: cfg.name.clone(), volumes: st.get("drive").map(|d| volumes(d)).unwrap_or_default() })
}

/// The disk number in a Windows status file's drive line: the 5 of
/// `logged in, disk 5`, and of `logged in, disk 5, 4 of 4 connections`
/// (a drive with `iscsi_connections` above 1).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn disk_number(drive: &str) -> Option<u32> {
    let rest = drive.strip_prefix("logged in, disk ")?;
    let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    rest[..digits].parse().ok()
}

/// Where the mount points are in a Linux or macOS status file's drive line
/// (`/dev/nbd0 mounted at /mnt/a, /mnt/b`).
#[cfg_attr(windows, allow(dead_code))]
fn mount_points(drive: &str) -> Vec<String> {
    match drive.split_once(" mounted at ") {
        Some((_, at)) => at.split(", ").map(str::to_string).collect(),
        None => Vec::new(),
    }
}

#[cfg(windows)]
fn volumes(drive: &str) -> Vec<Volume> {
    use cachedisk_engine::win;
    let Some(disk) = disk_number(drive) else { return Vec::new() };
    let mut out = Vec::new();
    for device in win::volumes_on_disk(disk).unwrap_or_default() {
        for at in win::volume_mount_points(&device).unwrap_or_default() {
            let space = win::volume_space(&at).ok();
            out.push(Volume {
                label: space.as_ref().map(|s| s.label.clone()),
                file_system: space.as_ref().map(|s| s.file_system.clone()),
                size: space.as_ref().map(|s| s.size),
                free: space.as_ref().map(|s| s.free),
                at,
            });
        }
    }
    out
}

#[cfg(not(windows))]
fn volumes(drive: &str) -> Vec<Volume> {
    mount_points(drive)
        .into_iter()
        .map(|at| {
            let space = crate::localdisks::fs_space(&at);
            Volume {
                label: None,
                file_system: space.as_ref().map(|s| s.2.clone()),
                size: space.as_ref().map(|s| s.0),
                free: space.as_ref().map(|s| s.1),
                at,
            }
        })
        .collect()
}

/// The settings the app shows (no secrets: those are in files of their
/// own).
fn settings(c: &Config) -> Json {
    let b = &c.backend;
    let mut o = obj()
        .add("name", c.name.as_str())
        .add("backend", b.kind().name())
        .add("volume", b.id().value)
        .add("volume_about", b.describe())
        .add("noun", b.noun())
        .add("place", b.place());
    for (k, v) in b.facts() {
        o = o.add(k, v);
    }
    o.add("cache_path", c.cache_path.as_path())
        .add("cache_size_bytes", c.cache_size)
        .add("log_size_bytes", c.log_size)
        .add("status_path", c.status_path.as_path())
        .add("log_path", c.log_path.as_path())
}

impl Drive {
    fn json(&self) -> Json {
        let i = &self.installed;
        let (st, st_err) = match &self.status {
            Ok(st) => (Some(st), None),
            Err(e) => (None, Some(e.as_str())),
        };
        obj()
            .add("name", i.name.as_str())
            .add("service", i.service.as_str())
            .add("service_state", i.state)
            .add("pid", i.pid)
            .add("start_at_boot", i.at_boot)
            .add("mount_without_admin", self.mount_without_admin)
            .add("config", i.config.as_deref())
            .add("config_error", self.config.as_ref().err().map(String::as_str))
            .add("settings", self.config.as_ref().ok().map(settings))
            .add("status_path", self.status_path.as_deref())
            .add("status", st.map(json::status_object))
            .add("status_error", st_err)
            .add("status_age_seconds", st.and_then(age))
            .add(
                "volumes",
                self.volumes
                    .iter()
                    .map(|v| {
                        obj()
                            .add("at", v.at.as_str())
                            .add("label", v.label.as_deref())
                            .add("file_system", v.file_system.as_deref())
                            .add("size_bytes", v.size)
                            .add("free_bytes", v.free)
                    })
                    .collect::<Vec<_>>(),
            )
    }

    fn print(&self) {
        let i = &self.installed;
        let mut head = format!("{}: service {} is {}", i.name, i.service, i.state);
        if let Some(p) = i.pid {
            head += &format!(" (process {p})");
        }
        match i.at_boot {
            Some(true) => head += ", starts with the computer",
            Some(false) => head += ", does not start with the computer",
            None => {}
        }
        println!("{head}");
        if let Some(c) = &i.config {
            println!("  config  {}", c.display());
        }
        match &self.status {
            Ok(st) => {
                let state = st.get("state").map_or("?", String::as_str);
                let stale = match (state, age(st)) {
                    ("stopped", _) => String::new(),
                    (_, Some(a)) if a > 5 => format!(" (written {a} s ago and not since)"),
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

/// `cachedisk drives [--json]`.
pub fn drives(args: &[String]) -> Result<(), String> {
    let mut as_json = false;
    for a in args {
        match a.as_str() {
            "--json" => as_json = true,
            _ => return Err(format!("unknown option {a:?}")),
        }
    }
    let list: Vec<Drive> = installed()?.into_iter().map(look).collect();
    // Drives set up while cachedisk was called nasdisk: `cachedisk migrate`
    // moves them, and they are listed once it has.
    let old = crate::migrate::old_drive_names();
    if as_json {
        let o = obj().add("drives", list.iter().map(Drive::json).collect::<Vec<_>>()).add("nasdisk_drives", old);
        print!("{}", o.pretty());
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
