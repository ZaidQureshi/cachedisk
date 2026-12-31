//! `setup` and `remove`: a drive made, or taken away, in one run of cachedisk
//! with administrator rights; `resize-cache`, which gives a drive a new
//! cache of another size or on another disk; `mount` and `unmount`, which
//! need none for the account that set the drive up; and `allow-mount`,
//! which lets the account that asks mount and unmount a drive without
//! them. The cachedisk
//! app runs them through User Account Control with `--pipe NAME` (the
//! request in, progress out, over a pipe the app made), or, where no
//! administrator rights are needed, with the request on standard input, as
//! from a console.
//!
//! The request is `key = value` lines, up to a line `end` or the end of the
//! input. Nothing in it is trusted: every value is checked, the volume is
//! looked at again, and every path is chosen here. Progress goes out as
//! lines: `step: ...` as each step starts, then `done: ...` or `error: ...`;
//! other lines are details from the steps. A setup that fails undoes what
//! it did, except erasing the volume.
//!
//! The command line may name the drive (and for `setup`, the NAS volume's
//! target) after the command, so that a password prompt that shows the
//! command line says what the run does; the request must then name the
//! same. Through pkexec it must. From a terminal, a command that needs only
//! the drive's name takes it from the command line alone.
//!
//! On Linux the app runs them through pkexec, with the request on standard
//! input; `setup-erase` is `setup` that may erase a volume holding data,
//! which plain `setup` through pkexec may not (its password prompt says
//! less). macOS: later; docs/macos.md sets drives up.

use crate::backend::{self, Pick};
use crate::parse_size;
use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal};
use std::path::PathBuf;

#[derive(Debug)]
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) struct SetupRequest {
    pub name: String,
    pub volume: Box<dyn Pick>,
    /// The root of the local file system for the cache: `D:\`.
    pub cache_dir: PathBuf,
    pub cache_size: u64,
    /// 0: write-through.
    pub log_size: u64,
    /// Make a new cachedisk volume, which erases what the volume holds.
    pub format: bool,
    /// With `format`: also if that is not a cachedisk volume.
    pub erase_other_data: bool,
    /// A folder; on Windows a drive letter (`M:`).
    pub mount_at: String,
    pub label: String,
    #[cfg_attr(windows, allow(dead_code))]
    pub file_system: FileSystem,
    pub at_startup: bool,
}

/// What setup makes on a new drive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileSystem {
    Ntfs,
    Ext4,
    Xfs,
}

impl FileSystem {
    pub(crate) fn name(self) -> &'static str {
        match self {
            FileSystem::Ntfs => "NTFS",
            FileSystem::Ext4 => "ext4",
            FileSystem::Xfs => "XFS",
        }
    }

    /// In bytes.
    fn max_label(self) -> usize {
        match self {
            FileSystem::Ntfs => 128,
            FileSystem::Ext4 => 16,
            FileSystem::Xfs => 12,
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct RemoveRequest {
    pub name: String,
    pub delete_cache: bool,
}

#[derive(Debug, PartialEq)]
pub(crate) struct NameRequest {
    pub name: String,
}

/// For a new, empty cache. What is `None` stays as it is.
#[derive(Debug, PartialEq)]
pub(crate) struct ResizeRequest {
    pub name: String,
    pub cache_size: u64,
    pub log_size: Option<u64>,
    /// As in [`SetupRequest`].
    pub cache_dir: Option<PathBuf>,
}

/// Checks the sizes as `cache-create` will, before anything changes.
fn check_log(log_size: u64, cache_size: u64) -> Result<(), String> {
    const MIB: u64 = 1 << 20;
    if log_size != 0 && (log_size < 64 * MIB || log_size % MIB != 0) {
        return Err("log_size must be 0 (write-through), or whole MiB from 64M".into());
    }
    crate::admin::check_log_room(cache_size, log_size).map_err(|e| format!("log_size is too big: {e}"))
}

fn check_cache(cache_size: u64) -> Result<(), String> {
    if cache_size < 1 << 30 {
        return Err("cache_size must be at least 1G".into());
    }
    Ok(())
}

/// Changes keys in a settings file's text: a key's first line gets the new value and its others go; a key
/// without a line gets one at the end. The rest stays as it is.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) fn set_settings(text: &str, changes: &[(&str, String)]) -> String {
    let mut out = String::new();
    let mut left: Vec<_> = changes.iter().collect();
    for line in text.lines() {
        let key = line.split('#').next().and_then(|s| s.split_once('=')).map(|(k, _)| k.trim());
        if !changes.iter().any(|(k, _)| Some(*k) == key) {
            out += &format!("{line}\n");
        } else if let Some(i) = left.iter().position(|(k, _)| Some(*k) == key) {
            let (k, v) = left.remove(i);
            out += &format!("{k} = {v}\n");
        }
    }
    for (k, v) in left {
        out += &format!("{k} = {v}\n");
    }
    out
}

/// The SDDL rights on a drive's service that `mount` and `unmount` need: query config and status, enumerate
/// dependents, start, interrogate, user controls (cachedisk's stop and detach), read permissions.
const MOUNT_RIGHTS: &str = "CCLCSWRPLOCRRC";

/// A service's DACL in SDDL with those rights for the account `sid` added; `None` if it has them. Windows
/// writes some accounts back by a short name, such as `LA`: `written` is how it writes this one.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn dacl_with_user(dacl: &str, sid: &str, written: &str) -> Result<Option<String>, String> {
    if !is_sid(sid) {
        return Err(format!("{sid:?} is not an account's SID"));
    }
    if !dacl.starts_with("D:") || dacl.contains("NO_ACCESS_CONTROL") {
        return Err(format!("the service's permissions are not what cachedisk expects: {dacl:?}"));
    }
    let entry = |sid: &str| format!("(A;;{MOUNT_RIGHTS};;;{sid})");
    let has = dacl.contains(&entry(sid)) || dacl.contains(&entry(written));
    Ok((!has).then(|| dacl.to_string() + &entry(sid)))
}

/// Whether it is `S-1-` and numbers between dashes.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn is_sid(s: &str) -> bool {
    let number = |n: &str| (1..=10).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit());
    s.strip_prefix("S-1-").is_some_and(|rest| rest.split('-').all(number))
}

/// What a request asks, by its keys; the parsers take out what they know.
struct Keys(BTreeMap<String, String>);

impl Keys {
    fn of(text: &str) -> Result<Keys, String> {
        let mut m = BTreeMap::new();
        for (n, line) in text.lines().map(str::trim).enumerate().take_while(|(_, line)| *line != "end") {
            // Elsewhere, a # belongs to the value: a CHAP secret may hold one.
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (k, v) = line.split_once('=').ok_or_else(|| format!("request line {}: expected key = value", n + 1))?;
            let k = k.trim();
            if m.insert(k.into(), v.trim().into()).is_some() {
                return Err(format!("request line {}: {k} is given twice", n + 1));
            }
        }
        Ok(Keys(m))
    }

    fn take(&mut self, k: &str) -> Option<String> {
        self.0.remove(k)
    }

    fn need(&mut self, k: &str) -> Result<String, String> {
        self.take(k).ok_or_else(|| format!("the request has no {k}"))
    }

    fn name(&mut self) -> Result<String, String> {
        drive_name(&self.need("name")?)
    }

    fn size(&mut self, k: &str) -> Result<Option<u64>, String> {
        self.take(k).map(|v| parse_size(&v)).transpose()
    }

    fn yes_no(&mut self, k: &str, default: bool) -> Result<bool, String> {
        let Some(v) = self.take(k) else { return Ok(default) };
        match v.to_ascii_lowercase().as_str() {
            "yes" | "true" | "1" => Ok(true),
            "no" | "false" | "0" => Ok(false),
            _ => Err(format!("{k} must be yes or no")),
        }
    }

    /// Fails if a key is left.
    fn end(self) -> Result<(), String> {
        match self.0.keys().next() {
            Some(k) => Err(format!("the request has an unknown key {k:?}")),
            None => Ok(()),
        }
    }
}

/// Checks a request that takes no keys.
pub(crate) fn no_keys(text: &str) -> Result<(), String> {
    Keys::of(text)?.end()
}

/// Checks a drive's name, and makes it lower case as the settings have it.
pub(crate) fn drive_name(v: &str) -> Result<String, String> {
    let ok = (1..=32).contains(&v.len())
        && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !v.starts_with('-')
        && !v.ends_with('-');
    if ok {
        Ok(v.to_ascii_lowercase())
    } else {
        Err(format!("{v:?} is not a drive name (1 to 32 letters, digits and dashes)"))
    }
}

/// Checks a value for the settings file, where a `#` would start a comment: a serial number, a CHAP name, a
/// portal.
pub(crate) fn plain(k: &str, v: &str, max: usize) -> Result<String, String> {
    if !(1..=max).contains(&v.len()) || !v.bytes().all(|b| b.is_ascii_graphic() && b != b'#') {
        return Err(format!("{k} must be 1 to {max} printable characters, without spaces or #"));
    }
    Ok(v.into())
}

fn file_system(name: Option<String>) -> Result<FileSystem, String> {
    let name = name.map(|v| v.to_ascii_lowercase());
    match (name.as_deref(), cfg!(windows)) {
        (None | Some("ntfs"), true) => Ok(FileSystem::Ntfs),
        (None | Some("ext4"), false) => Ok(FileSystem::Ext4),
        (Some("xfs"), false) => Ok(FileSystem::Xfs),
        (Some(v), true) => Err(format!("file_system must be ntfs, not {v:?}")),
        (Some(v), false) => Err(format!("file_system must be ext4 or xfs, not {v:?}")),
    }
}

fn check_mount_at(at: String) -> Result<String, String> {
    if !cfg!(windows) {
        return if at.starts_with('/') { Ok(at) } else { Err(format!("mount_at must be a full path, not {at:?}")) };
    }
    let letter = at.trim_end_matches('\\').to_ascii_uppercase();
    match letter.as_bytes() {
        [b'D'..=b'Z', b':'] => Ok(letter),
        _ => Err(format!("mount_at must be a drive letter from D: to Z:, not {at:?}")),
    }
}

impl SetupRequest {
    pub(crate) fn parse(text: &str) -> Result<SetupRequest, String> {
        let mut keys = Keys::of(text)?;
        let name = keys.name()?;
        let kind = match keys.take("backend") {
            Some(v) => {
                backend::kind(&v).ok_or_else(|| format!("backend must be {}, not {v:?}", backend::kind_names()))?
            }
            None => backend::setup_default(),
        };
        let setup =
            kind.setup().ok_or_else(|| format!("setup cannot set a drive up on the {} backend", kind.name()))?;
        let r = SetupRequest {
            volume: setup.request(&mut keys.0)?,
            cache_dir: keys.need("cache_dir")?.into(),
            cache_size: parse_size(&keys.need("cache_size")?)?,
            mount_at: keys.need("mount_at")?,
            log_size: keys.size("log_size")?.unwrap_or(0),
            format: keys.yes_no("format", false)?,
            erase_other_data: keys.yes_no("erase_other_data", false)?,
            at_startup: keys.yes_no("at_startup", true)?,
            label: keys.take("label").unwrap_or_else(|| name.clone()),
            file_system: file_system(keys.take("file_system"))?,
            name,
        };
        keys.end()?;

        if !r.cache_dir.is_absolute() {
            return Err(format!("cache_dir must be a full path, not {:?}", r.cache_dir.display()));
        }
        check_cache(r.cache_size)?;
        check_log(r.log_size, r.cache_size)?;
        let (label, fs) = (&r.label, r.file_system);
        if label.chars().count() > 32 || label.contains(|c: char| c.is_control() || "\"\\/*?<>|".contains(c)) {
            return Err("label must be at most 32 characters, without \" \\ / * ? < > |".into());
        }
        if label.len() > fs.max_label() {
            return Err(format!(
                "an {} label takes at most {} bytes; {label:?} has {}",
                fs.name(),
                fs.max_label(),
                label.len()
            ));
        }
        Ok(SetupRequest { mount_at: check_mount_at(r.mount_at)?, ..r })
    }
}

impl RemoveRequest {
    pub(crate) fn parse(text: &str) -> Result<RemoveRequest, String> {
        let mut keys = Keys::of(text)?;
        let r = RemoveRequest { name: keys.name()?, delete_cache: keys.yes_no("delete_cache", true)? };
        keys.end().map(|()| r)
    }
}

impl NameRequest {
    pub(crate) fn parse(text: &str) -> Result<NameRequest, String> {
        let mut keys = Keys::of(text)?;
        let r = NameRequest { name: keys.name()? };
        keys.end().map(|()| r)
    }
}

impl ResizeRequest {
    pub(crate) fn parse(text: &str) -> Result<ResizeRequest, String> {
        let mut keys = Keys::of(text)?;
        let r = ResizeRequest {
            name: keys.name()?,
            cache_size: parse_size(&keys.need("cache_size")?)?,
            log_size: keys.size("log_size")?,
            cache_dir: keys.take("cache_dir").map(PathBuf::from),
        };
        keys.end()?;
        check_cache(r.cache_size)?;
        check_log(r.log_size.unwrap_or(0), r.cache_size)?;
        if r.cache_dir.as_ref().is_some_and(|d| !d.is_absolute()) {
            return Err("cache_dir must be a full path".into());
        }
        Ok(r)
    }
}

/// Says that a step starts.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) fn step(text: &str) {
    println!("step: {text}");
}

pub(crate) struct Request {
    pub text: String,
    /// What the command line names after the command: the drive, and for setup [`Pick::named`].
    pub named: Vec<String>,
}

impl Request {
    /// Checks that the command line names what the request does: the drive `name`, and for setup the volume
    /// `target`. Through pkexec it must name them: its password prompt shows the command line.
    pub(crate) fn names(&self, name: &str, target: Option<&str>) -> Result<(), String> {
        let want = 1 + usize::from(target.is_some());
        if let Some(extra) = self.named.get(want) {
            return Err(format!("unexpected argument {extra:?}"));
        }
        #[cfg(target_os = "linux")]
        if self.named.len() < want && crate::accounts::through_pkexec() {
            return Err(format!(
                "through pkexec, name the drive{} after the command, as the password prompt shows them",
                if target.is_some() { " and the volume (as cachedisk volumes names it)" } else { "" }
            ));
        }
        for ((what, asked), named) in [("drive", Some(name)), ("volume", target)].into_iter().zip(&self.named) {
            if let Some(asked) = asked.filter(|a| !a.eq_ignore_ascii_case(named)) {
                return Err(format!("the command line names the {what} {named:?}, but the request {asked:?}"));
            }
        }
        Ok(())
    }

    /// The text, for a command that names nothing on its command line.
    pub(crate) fn no_names(self) -> Result<String, String> {
        match self.named.first() {
            Some(a) => Err(format!("unexpected argument {a:?}")),
            None => Ok(self.text),
        }
    }
}

/// Reads the request, from the app's pipe or standard input. Where it only has to name the drive
/// (`name_only`), the name on the command line will do, and standard input is not read from a terminal. From
/// here on, what the run prints goes into the pipe, and through a relay.
pub(crate) fn read_request(args: &[String], name_only: bool) -> Result<Request, String> {
    let mut it = args.iter();
    let mut pipe = None;
    let mut named = Vec::new();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--pipe" => pipe = Some(crate::value(&mut it, a)?),
            _ if a.starts_with('-') => return Err(format!("unknown option {a:?}")),
            _ => named.push(a.clone()),
        }
    }
    let name = named.first().filter(|_| name_only).map(|n| format!("name = {n}\n"));
    let text = match (pipe, name) {
        (None, Some(name)) if std::io::stdin().is_terminal() => name,
        (pipe, name) => {
            let text = match pipe {
                #[cfg(windows)]
                Some(pipe) => read_text(std::io::BufReader::new(imp::connect_pipe(pipe)?))?,
                #[cfg(not(windows))]
                Some(_) => return Err("--pipe is for Windows".into()),
                None => read_text(std::io::stdin().lock())?,
            };
            match name {
                Some(name) if !Keys::of(&text)?.0.contains_key("name") => name + &text,
                _ => text,
            }
        }
    };
    crate::relay::start();
    Ok(Request { text, named })
}

/// Up to a line `end`, which a pipe that stays open needs.
fn read_text(mut from: impl BufRead) -> Result<String, String> {
    let mut text = String::new();
    loop {
        let start = text.len();
        let n = from.read_line(&mut text).map_err(|e| format!("cannot read the request: {e}"))?;
        if n == 0 || text[start..].trim() == "end" {
            text.truncate(start);
            return Ok(text);
        }
        if start > 64 << 10 {
            return Err("the request is too long".into());
        }
    }
}

/// Reports how a request ended.
pub(crate) fn finish(r: Result<String, String>) -> Result<(), String> {
    match &r {
        Ok(text) => println!("done: {text}"),
        Err(e) => println!("error: {e}"),
    }
    r.map(|_| ())
}

pub fn setup(args: &[String]) -> Result<(), String> {
    setup_as(args, false)
}

/// `cachedisk setup-erase`: a setup whose password prompt says that it may erase a volume holding data, which
/// plain setup through pkexec may not.
pub fn setup_erase(args: &[String]) -> Result<(), String> {
    setup_as(args, true)
}

fn setup_as(args: &[String], erase: bool) -> Result<(), String> {
    let req = read_request(args, false)?;
    finish(SetupRequest::parse(&req.text).and_then(|r| {
        req.names(&r.name, Some(r.volume.named()))?;
        imp::setup(&r, erase)
    }))
}

pub fn remove(args: &[String]) -> Result<(), String> {
    let req = read_request(args, true)?;
    finish(RemoveRequest::parse(&req.text).and_then(|r| {
        req.names(&r.name, None)?;
        imp::remove(&r)
    }))
}

pub fn resize_cache(args: &[String]) -> Result<(), String> {
    let req = read_request(args, false)?;
    finish(ResizeRequest::parse(&req.text).and_then(|r| {
        req.names(&r.name, None)?;
        imp::resize_cache(&r)
    }))
}

fn name_command(args: &[String], run: fn(&NameRequest) -> Result<String, String>) -> Result<(), String> {
    let req = read_request(args, true)?;
    finish(NameRequest::parse(&req.text).and_then(|r| {
        req.names(&r.name, None)?;
        run(&r)
    }))
}

pub fn mount(args: &[String]) -> Result<(), String> {
    name_command(args, imp::mount)
}

pub fn unmount(args: &[String]) -> Result<(), String> {
    name_command(args, imp::unmount)
}

/// `cachedisk allow-mount`: for the account that asks.
pub fn allow_mount(args: &[String]) -> Result<(), String> {
    name_command(args, imp::allow_mount)
}

/// `cachedisk grow`: makes the drive and its file system fill a volume that was made bigger.
pub fn grow(args: &[String]) -> Result<(), String> {
    name_command(args, imp::grow)
}

/// What the commands have in common on Windows and Linux.
#[cfg(any(windows, target_os = "linux"))]
mod common {
    use super::*;
    use crate::backend::{PickSettings, Reach, UndoStep};
    use crate::config::Config;
    use crate::drives::Installed;
    use crate::localdisks::LocalDisk;
    #[cfg(windows)]
    use crate::service as services;
    #[cfg(target_os = "linux")]
    use crate::systemd as services;
    use cachedisk_engine::format::{self, ImageState};
    use std::fmt::Display;
    use std::fs;
    use std::io;
    use std::path::Path;

    const GIB: u64 = 1 << 30;

    /// As the app shows sizes: `300 GiB`, `1.5 TiB`.
    pub fn fmt_size(b: u64) -> String {
        crate::admin::fmt_size(b).replacen(".0 ", " ", 1)
    }

    /// Windows ignores the case of names and paths.
    fn same(a: &str, b: &str) -> bool {
        a == b || cfg!(windows) && a.eq_ignore_ascii_case(b)
    }

    fn same_path(a: &Path, b: &Path) -> bool {
        if cfg!(windows) {
            a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
        } else {
            a == b
        }
    }

    /// A file system's root without the separator at its end.
    pub fn bare(root: &str) -> &str {
        if root == "/" {
            root
        } else {
            root.trim_end_matches(std::path::MAIN_SEPARATOR)
        }
    }

    /// The settings of the drives whose settings can be read.
    fn configs_of(installed: &[Installed]) -> Vec<Config> {
        installed.iter().filter_map(|i| Config::load(i.config.as_deref()?).ok()).collect()
    }

    pub fn find_in(installed: &[Installed], name: &str) -> Result<(Installed, PathBuf), String> {
        let i =
            installed.iter().find(|i| same(&i.name, name)).ok_or_else(|| format!("there is no drive called {name}"))?;
        let the = if cfg!(windows) { "the service " } else { "" };
        let conf = i.config.clone().ok_or_else(|| format!("{the}{} names no settings file", i.service))?;
        Ok((i.clone(), conf))
    }

    /// The drive, and its settings file.
    pub fn find(name: &str) -> Result<(Installed, PathBuf), String> {
        find_in(&services::installed()?, name)
    }

    pub fn with_conf(conf: &Path, cmd: &[&str]) -> Vec<String> {
        cmd.iter().map(|s| s.to_string()).chain(["-c".into(), conf.display().to_string()]).collect()
    }

    /// What was done so far.
    pub enum Undo {
        File(PathBuf),
        #[cfg_attr(windows, allow(dead_code))]
        Dir(PathBuf),
        /// The backend's.
        Volume(UndoStep),
        /// By its settings file.
        Service(PathBuf),
    }

    /// Runs setup's steps. If one fails, undoes in reverse what is in the list they fill.
    pub fn or_undo(steps: impl FnOnce(&mut Vec<Undo>) -> Result<String, String>) -> Result<String, String> {
        let mut done = Vec::new();
        let result = steps(&mut done);
        if result.is_ok() || done.is_empty() {
            return result;
        }
        step("Undoing what was done");
        for u in done.into_iter().rev() {
            match u {
                Undo::File(p) => {
                    if fs::remove_file(&p).is_ok() {
                        println!("Deleted {}.", p.display());
                    }
                }
                Undo::Dir(p) => {
                    if fs::remove_dir(&p).is_ok() {
                        println!("Deleted the folder {}.", p.display());
                    }
                }
                Undo::Volume(step) => step(),
                Undo::Service(conf) => {
                    if let Err(e) = services::command(&with_conf(&conf, &["uninstall"])) {
                        println!("Could not remove the service: {e}");
                    }
                }
            }
        }
        result
    }

    /// Fails if a drive has the new one's name or volume; else gives the settings of the others.
    pub fn other_drives(r: &SetupRequest, conf: &Path) -> Result<Vec<Config>, String> {
        let installed = services::installed()?;
        if installed.iter().any(|i| same(&i.name, &r.name)) || conf.exists() {
            return Err(format!("there is a drive called {} already", r.name));
        }
        let configs = configs_of(&installed);
        let id = r.volume.id();
        match configs.iter().find(|c| c.backend.id().same(&id)) {
            Some(c) => Err(format!("the drive {} uses this volume already", c.name)),
            None => Ok(configs),
        }
    }

    /// The one of `disks` whose root is `dir`.
    fn disk_at<'a>(disks: &'a [LocalDisk], dir: &Path) -> Result<&'a LocalDisk, String> {
        let dir = dir.to_string_lossy();
        disks.iter().find(|d| same(bare(&d.root), bare(&dir))).ok_or_else(|| {
            if cfg!(windows) {
                format!("{dir} is not one of this computer's own disks")
            } else {
                format!("{} is not one of this computer's own file systems", bare(&dir))
            }
        })
    }

    /// The one of `disks` that `path` is on.
    fn disk_of<'a>(disks: &'a [LocalDisk], path: &Path) -> Option<&'a LocalDisk> {
        let lower = path.to_string_lossy().to_ascii_lowercase();
        let holds = |d: &&LocalDisk| {
            if cfg!(windows) {
                let rest = lower.strip_prefix(&bare(&d.root).to_ascii_lowercase());
                rest.is_some_and(|rest| rest.starts_with('\\'))
            } else {
                path.starts_with(&d.root)
            }
        };
        disks.iter().filter(holds).max_by_key(|d| d.root.len())
    }

    fn check_suitable(disk: &LocalDisk) -> Result<(), String> {
        disk.unsuitable().map_or(Ok(()), |why| Err(format!("{} cannot hold the cache: {why}", disk.root)))
    }

    /// Where the new drive's cache goes.
    pub fn cache_disk(r: &SetupRequest) -> Result<LocalDisk, String> {
        let disks = crate::localdisks::list();
        let disk = disk_at(&disks, &r.cache_dir)?;
        check_suitable(disk)?;
        if disk.free < r.cache_size + GIB {
            return Err(format!(
                "{} has {} free: too little for a cache of {}",
                disk.root,
                fmt_size(disk.free),
                fmt_size(r.cache_size)
            ));
        }
        Ok(disk.clone())
    }

    pub fn cache_path(disk: &LocalDisk, name: &str) -> PathBuf {
        imp::cache_folder(&disk.root).join(format!("{name}-cache.bin"))
    }

    pub fn check_none_exist<'a>(files: impl IntoIterator<Item = &'a Path>) -> Result<(), String> {
        match files.into_iter().find(|f| f.exists()) {
            Some(f) => Err(format!("{} exists already", f.display())),
            None => Ok(()),
        }
    }

    pub fn secret_files(volume: &PickSettings) -> Vec<&Path> {
        volume.files.iter().map(|(f, _)| f.as_path()).collect()
    }

    /// The new drive's settings, and their text. `head` and `tail` go before the volume's lines and after the
    /// cache's; `secret` is the loopback's CHAP secret.
    pub fn new_settings(
        r: &SetupRequest,
        conf: &Path,
        volume: &PickSettings,
        cache_path: &Path,
        [head, tail]: [&str; 2],
        secret: Option<&Path>,
    ) -> Result<(Config, String), String> {
        let mut text = format!(
            "# Written by cachedisk setup. cachedisk --help lists every setting.\nname = {}\nnames = cachedisk\n\
             {head}{}cache_path = {}\ncache_size = {}\nlog_size = {}\n{tail}",
            r.name,
            volume.lines,
            cache_path.display(),
            r.cache_size,
            r.log_size
        );
        if let Some(s) = secret {
            text += &format!("chap_secret_file = {}\n", s.display());
        }
        let cfg = Config::parse(&text, conf).map_err(|e| format!("the request makes no valid settings: {e}"))?;
        if cfg.cache_path != cache_path
            || cfg.chap_secret_file.as_deref() != secret
            || cfg.backend.files() != secret_files(volume)
        {
            return Err("the drive's files cannot be named in its settings (a # in a folder's name?)".into());
        }
        Ok((cfg, text))
    }

    /// The backend's own steps. `may_erase` as in [`is_new`]; `confirm` asks before data is erased.
    pub fn reach(
        r: &SetupRequest,
        cache_path: &Path,
        configs: &[Config],
        may_erase: bool,
        confirm: &dyn Fn(&str) -> Result<(), String>,
        done: &mut Vec<Undo>,
    ) -> Result<(), String> {
        let folder = cache_path.parent().map(Path::to_path_buf);
        let protected: Vec<_> = folder.into_iter().chain(configs.iter().map(|c| c.cache_path.clone())).collect();
        let how = Reach {
            drive: &r.name,
            may_erase: may_erase && r.format && r.erase_other_data,
            protected: &protected,
            confirm,
        };
        let mut steps = Vec::new();
        let reached = r.volume.reach(&how, &mut steps);
        done.extend(steps.into_iter().map(Undo::Volume));
        reached
    }

    /// Whether the volume is to be erased and get a new header, by what it holds now: what the request says
    /// may be wrong. `may_erase`: this run may erase data that the request says to erase; if not,
    /// `erase_needs` says what could.
    pub fn is_new(
        r: &SetupRequest,
        cfg: &Config,
        state: &io::Result<ImageState>,
        may_erase: bool,
        erase_needs: &str,
    ) -> Result<bool, String> {
        match state {
            Ok(ImageState::Formatted { header, .. }) if !r.format => {
                if header.flags & format::IMAGE_DIRTY != 0 {
                    return Err(format!(
                        "the cachedisk volume {:?} is tied to the write log of a cache elsewhere, which may hold \
                         writes the volume lacks; remove that drive where it is set up first",
                        header.label
                    ));
                }
                println!("It is the cachedisk volume {:?}: keeping what it holds.", header.label);
                Ok(false)
            }
            Ok(ImageState::Formatted { header, .. }) if !may_erase => {
                Err(format!("the volume is the cachedisk volume {:?}, with what it holds; {erase_needs}", header.label))
            }
            Ok(ImageState::Blank) if !r.format => {
                Err("the volume is blank: making a drive of it needs format = yes".into())
            }
            Ok(ImageState::Blank) if !may_erase && !ends_are_zeros(cfg)? => {
                Err(format!("the volume holds data past its first sectors; {erase_needs}"))
            }
            Ok(_) => Ok(true),
            Err(_) if !r.format || !r.erase_other_data => {
                Err("the volume holds data that is not a cachedisk volume; erasing it needs format = yes and \
                     erase_other_data = yes"
                    .into())
            }
            Err(_) if !may_erase => Err(format!("the volume holds data that is not a cachedisk volume; {erase_needs}")),
            Err(_) => Ok(true),
        }
    }

    /// Whether the volume's first and last MiB are all zeros: read_image looks only at the first sectors.
    fn ends_are_zeros(cfg: &Config) -> Result<bool, String> {
        let (nas, _) = crate::admin::open_nas(cfg, false)?;
        let mut buf = vec![0u8; 1 << 20];
        for at in [0, nas.size().saturating_sub(buf.len() as u64)] {
            nas.read_at(at, &mut buf).map_err(|e| format!("cannot read the {}: {e}", cfg.backend.noun()))?;
            if buf.iter().any(|&b| b != 0) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn format_volume(r: &SetupRequest, conf: &Path) -> Result<(), String> {
        step("Erasing the volume and making a new cachedisk volume");
        crate::admin::image_format(&with_conf(conf, &["--yes-destroy-data", "--label", &r.label]))
    }

    pub fn create_cache(
        r: &SetupRequest,
        disk: &LocalDisk,
        path: &Path,
        conf: &Path,
        done: &mut Vec<Undo>,
    ) -> Result<(), String> {
        step(&format!("Creating the cache: {} on {}", fmt_size(r.cache_size), disk.root));
        done.push(Undo::File(path.into()));
        crate::admin::cache_create(&with_conf(conf, &[]))
    }

    /// Makes an unmounted drive fill its volume; if it cannot, mounts it `again`.
    pub fn grow_volume(conf: &Path, place: &str, again: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        step(&format!("Growing the drive to fill its volume on the {place}"));
        crate::admin::image_grow(&with_conf(conf, &[])).inspect_err(|_| {
            if let Err(e) = again() {
                println!("Could not mount the drive again: {e}");
            }
        })
    }

    /// Every file that a drive's settings name, those next to them, and the settings file.
    fn files_of(c: &Config) -> Vec<PathBuf> {
        let mut v = vec![c.cache_path.clone(), c.status_path.clone(), c.log_path.clone(), c.file.clone()];
        #[cfg(target_os = "linux")]
        v.push(crate::control::channel_name(c).into());
        v.extend(c.chap_secret_file.clone());
        v.extend(c.backend.files());
        v
    }

    /// Lets go of the volume of a drive whose service is gone, and deletes the drive's files, except those that
    /// another drive uses too. `installed` is from before the service went.
    pub fn delete_drive(r: &RemoveRequest, cfg: &Config, installed: &[Installed]) {
        let mut others = configs_of(installed);
        others.retain(|c| !same(&c.name, &cfg.name));
        if let Some(setup) = cfg.backend.kind().setup() {
            let volumes: Vec<_> = others.iter().map(|c| c.backend.clone()).collect();
            setup.release(&*cfg.backend, &volumes);
        }
        step(if r.delete_cache { "Deleting the drive's cache and settings" } else { "Deleting the drive's settings" });
        let shared: Vec<PathBuf> = others.iter().flat_map(files_of).collect();
        for f in files_of(cfg) {
            if !r.delete_cache && same_path(&f, &cfg.cache_path) {
                println!("Kept the cache {}.", f.display());
            } else if shared.iter().any(|s| same_path(s, &f)) {
                println!("Kept {}: another drive uses it.", f.display());
            } else {
                match fs::remove_file(&f) {
                    Ok(()) => println!("Deleted {}.", f.display()),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => println!("Could not delete {}: {e}", f.display()),
                }
            }
        }
    }

    pub fn removed(name: &str, place: &str) -> String {
        format!("the drive {name} is removed; its volume on the {place} keeps everything it holds")
    }

    /// A checked `resize-cache` request.
    pub struct Resize {
        pub drive: Installed,
        pub conf: PathBuf,
        pub cfg: Config,
        old_text: String,
        /// The new cache's file, on `disk`.
        pub path: PathBuf,
        pub disk: LocalDisk,
        /// Whether that is the old one's file too.
        pub same_disk: bool,
        size: u64,
        #[cfg_attr(windows, allow(dead_code))]
        pub new_cfg: Config,
        pub new_text: String,
    }

    impl Resize {
        pub fn check(r: &ResizeRequest) -> Result<Resize, String> {
            let (drive, conf) = find(&r.name)?;
            let old_text = fs::read_to_string(&conf).map_err(|e| format!("cannot read {}: {e}", conf.display()))?;
            let cfg = Config::parse(&old_text, &conf)?;
            let old = &cfg.cache_path;
            let meta = fs::metadata(old).map_err(|e| format!("cannot look at the cache {}: {e}", old.display()))?;
            if !meta.is_file() {
                return Err(format!(
                    "the cache {} is not a file; a cache on a partition of its own is resized by hand",
                    old.display()
                ));
            }
            let disks = crate::localdisks::list();
            let here = disk_of(&disks, old)
                .ok_or_else(|| format!("the cache {} is not on one of this computer's own disks", old.display()))?;
            let disk = r.cache_dir.as_deref().map_or(Ok(here), |dir| disk_at(&disks, dir))?.clone();
            check_suitable(&disk)?;
            let same_disk = same(bare(&disk.root), bare(&here.root));
            let path = if same_disk { old.clone() } else { cache_path(&disk, &cfg.name) };
            if !same_disk {
                check_none_exist([&*path])?;
            }
            // What the old cache takes on its disk, which can be less than its length.
            #[cfg(windows)]
            let taken = meta.len();
            #[cfg(unix)]
            let taken = std::os::unix::fs::MetadataExt::blocks(&meta) * 512;
            let room = disk.free + if same_disk { taken } else { 0 };
            if room < r.cache_size + GIB {
                return Err(format!(
                    "{} has room for a cache of at most {}",
                    disk.root,
                    fmt_size(room.saturating_sub(GIB))
                ));
            }
            let log_size = r.log_size.unwrap_or(cfg.log_size);
            check_log(log_size, r.cache_size)?;
            if same_disk && r.cache_size == meta.len() && log_size == cfg.log_size {
                return Err(format!("the cache is {} with this write log already", fmt_size(meta.len())));
            }
            let changes = [
                ("cache_path", path.display().to_string()),
                ("cache_size", r.cache_size.to_string()),
                ("log_size", log_size.to_string()),
            ];
            let new_text = set_settings(&old_text, &changes);
            let new_cfg =
                Config::parse(&new_text, &conf).map_err(|e| format!("the new settings are not valid: {e}"))?;
            if new_cfg.cache_path != path {
                return Err("the cache's path cannot be named in the settings (a # in a folder's name?)".into());
            }
            Ok(Resize { drive, conf, cfg, old_text, path, disk, same_disk, size: r.cache_size, new_cfg, new_text })
        }

        pub fn say_making(&self) {
            step(&format!("Making a new {} cache on {}", fmt_size(self.size), bare(&self.disk.root)));
        }

        /// Makes the new cache, once its settings are written, and deletes the old one. If it cannot, `write`s
        /// the old settings back and mounts the drive `again`.
        pub fn replace<E: Display>(
            &self,
            write: impl FnOnce(&Path, &str) -> Result<(), E>,
            again: impl FnOnce() -> Result<(), String>,
        ) -> Result<(), String> {
            let old = &self.cfg.cache_path;
            if let Err(e) = crate::admin::cache_create(&with_conf(&self.conf, &["--replace"])) {
                println!("Could not make the new cache: {e}");
                step("Putting the old settings back");
                if let Err(e) = write(&self.conf, &self.old_text) {
                    println!("Could not write {}: {e}", self.conf.display());
                }
                if !self.same_disk {
                    let _ = fs::remove_file(&self.path);
                }
                // Everything was written back, so an empty cache will do.
                if !old.exists() {
                    if let Err(e) = crate::admin::cache_create(&with_conf(&self.conf, &[])) {
                        println!("Could not make a cache of the old size either: {e}");
                    }
                }
                if let Err(e) = again() {
                    println!("Could not mount the drive again: {e}");
                }
                return Err(format!("cannot make the new cache: {e}"));
            }
            if !self.same_disk {
                match fs::remove_file(old) {
                    Ok(()) => println!("Deleted the old cache {}.", old.display()),
                    Err(e) => println!("Could not delete the old cache {}: {e}", old.display()),
                }
            }
            Ok(())
        }

        pub fn done(&self, name: &str) -> String {
            format!(
                "the cache of {name} is now {} on {}, empty: it fills again as the drive is used",
                fmt_size(self.size),
                bare(&self.disk.root)
            )
        }
    }
}

#[cfg(target_os = "linux")]
#[path = "setup/linux.rs"]
mod imp;

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use super::*;

    const LATER: &str = "setting drives up and removing them this way comes to macOS later; see docs/macos.md";

    pub(super) fn setup(_: &SetupRequest, _: bool) -> Result<String, String> {
        Err(LATER.into())
    }

    pub(super) fn remove(_: &RemoveRequest) -> Result<String, String> {
        Err(LATER.into())
    }

    pub(super) fn mount(_: &NameRequest) -> Result<String, String> {
        Err("cachedisk mount comes to macOS later; use cachedisk service start".into())
    }

    pub(super) fn unmount(_: &NameRequest) -> Result<String, String> {
        Err("cachedisk unmount comes to macOS later; use cachedisk stop".into())
    }

    pub(super) fn allow_mount(_: &NameRequest) -> Result<String, String> {
        Err(LATER.into())
    }

    pub(super) fn resize_cache(_: &ResizeRequest) -> Result<String, String> {
        Err(LATER.into())
    }

    pub(super) fn grow(_: &NameRequest) -> Result<String, String> {
        Err("growing a drive this way comes to macOS later; cachedisk image-grow grows the drive, then grow its \
             file system by hand"
            .into())
    }
}

#[cfg(windows)]
pub(crate) mod imp {
    use super::common::*;
    use super::*;
    use crate::config::Config;
    use crate::service;
    use crate::status::read_status;
    use cachedisk_engine::format::{self, ImageState};
    use cachedisk_engine::win;
    use std::ffi::{c_void, OsStr};
    use std::fs::{File, OpenOptions};
    use std::io::{self, Write as _};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, IntoRawHandle};
    use std::path::Path;
    use std::process::Command;
    use std::ptr::null_mut;
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    #[link(name = "kernel32")]
    extern "system" {
        fn SetStdHandle(which: u32, handle: *mut c_void) -> i32;
        fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
        fn GetNamedPipeServerProcessId(pipe: *mut c_void, pid: *mut u32) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(window: *mut c_void, text: *const u16, caption: *const u16, kind: u32) -> i32;
    }
    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
        fn GetTokenInformation(token: *mut c_void, class: u32, info: *mut c_void, len: u32, ret: *mut u32) -> i32;
        fn ConvertSidToStringSidW(sid: *mut c_void, text: *mut *mut u16) -> i32;
    }
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    /// SecurityIdentification << 16: the pipe's other end may learn who we are, but not act as us.
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const TOKEN_QUERY: u32 = 0x8;
    /// The TOKEN_INFORMATION_CLASS TokenUser.
    const TOKEN_USER: u32 = 1;
    /// MB_YESNO, MB_ICONWARNING, MB_DEFBUTTON2, MB_SETFOREGROUND and MB_TOPMOST: in front of the app, and No
    /// unless Yes is chosen.
    const BOX_KIND: u32 = 0x4 | 0x30 | 0x100 | 0x1_0000 | 0x4_0000;
    const IDYES: i32 = 6;

    /// The app's process, if the request came through its pipe.
    static APP_PROCESS: OnceLock<u32> = OnceLock::new();

    /// Opens the app's pipe, to read the request from, and sends what this run prints into it.
    pub(super) fn connect_pipe(name: &str) -> Result<File, String> {
        // Only pipes named as the app names its own.
        let hex = name.strip_prefix("cachedisk-").unwrap_or("");
        if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("{name:?} is not a cachedisk pipe"));
        }
        let path = format!(r"\\.\pipe\{name}");
        let mut how = OpenOptions::new();
        how.read(true).write(true).security_qos_flags(SECURITY_IDENTIFICATION);
        let pipe = how.open(&path).map_err(|e| format!("cannot open {path}: {e}"))?;
        let mut pid = 0;
        // SAFETY: the pipe is open, and `pid` can be written.
        if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } != 0 {
            let _ = APP_PROCESS.set(pid);
        }
        let out = pipe.try_clone().map_err(|e| format!("cannot use {path}: {e}"))?.into_raw_handle();
        for which in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: the handle is open, and nothing closes it while the process lives.
            unsafe { SetStdHandle(which, out) };
        }
        Ok(pipe)
    }

    /// Asks, before a step that cannot be undone, in a box that the program that sent the request cannot
    /// answer; User Account Control's prompt does not say what goes. A request typed in a console is not asked
    /// about again.
    fn confirm(asking: &str, text: &str) -> Result<(), String> {
        if APP_PROCESS.get().is_none() {
            return Ok(());
        }
        step(asking);
        let [text, caption] = [text, "$disk"].map(|s| s.encode_utf16().chain([0]).collect::<Vec<u16>>());
        // SAFETY: both strings end in a NUL and outlive the call; the box needs no owner window.
        match unsafe { MessageBoxW(null_mut(), text.as_ptr(), caption.as_ptr(), BOX_KIND) } {
            IDYES => Ok(()),
            _ => Err("you said no in cachedisk's box, so nothing was changed".into()),
        }
    }

    fn os_error() -> String {
        io::Error::last_os_error().to_string()
    }

    /// The SID of the account that a process runs as.
    fn user_of(process: *mut c_void) -> Result<String, String> {
        let mut token = null_mut();
        // SAFETY: the process handle has query access, and `token` can be written.
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
            return Err(os_error());
        }
        // Takes TOKEN_USER and its SID with room to spare, aligned for the pointer it starts with.
        let mut buf = [0u64; 64];
        let mut len = 0;
        // SAFETY: the size is the buffer's.
        let ok = unsafe { GetTokenInformation(token, TOKEN_USER, buf.as_mut_ptr().cast(), 512, &mut len) };
        let err = os_error();
        // SAFETY: opened above, closed once.
        unsafe { CloseHandle(token) };
        if ok == 0 {
            return Err(err);
        }
        // SAFETY: TOKEN_USER starts with a pointer to the SID, which is in the buffer too.
        let sid = unsafe { *buf.as_ptr().cast::<*mut c_void>() };
        let mut text = null_mut();
        // SAFETY: a valid SID, and `text` can be written.
        if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
            return Err(os_error());
        }
        // SAFETY: the string ends in a NUL. It is freed once, after its last use.
        let s = unsafe {
            let len = (0..).take_while(|&n| *text.add(n) != 0).count();
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            LocalFree(text.cast());
            s
        };
        if !is_sid(&s) {
            return Err(format!("Windows gave the SID {s:?}"));
        }
        Ok(s)
    }

    /// The SID of the account that asked: the app's, which need not be the administrator's that this runs as.
    fn requester() -> Result<String, String> {
        if let Some(&pid) = APP_PROCESS.get() {
            // SAFETY: takes no pointers.
            let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if process.is_null() {
                println!("Cannot open the app's process: {}.", os_error());
            } else {
                let user = user_of(process);
                // SAFETY: opened above, closed once.
                unsafe { CloseHandle(process) };
                match user {
                    Ok(sid) => return Ok(sid),
                    Err(e) => println!("Cannot tell which account runs the app: {e}."),
                }
            }
        }
        // SAFETY: gives a pseudo handle that needs no closing.
        user_of(unsafe { GetCurrentProcess() }).map_err(|e| format!("cannot tell which account this is: {e}"))
    }

    /// Lets the account mount and unmount the drive without admin rights: start and stop its service, and read
    /// its settings.
    fn allow(service: &str, conf: &Path, sid: &str) -> Result<(), String> {
        service::allow_start_and_stop(service, sid)?;
        let grant = format!("*{sid}:(R)");
        run("icacls.exe", &[conf.as_os_str(), OsStr::new("/grant"), OsStr::new(&grant)], &[])?;
        println!("The account {sid} may start and stop {service}, and read {}.", conf.display());
        Ok(())
    }

    /// Runs a program of the system folder, by its full path, as whoever started this chose the PATH. Returns
    /// what it printed.
    fn run(exe: &str, args: &[&OsStr], env: &[(&str, &str)]) -> Result<String, String> {
        let mut buf = [0u16; 260];
        // SAFETY: the size is the buffer's.
        let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        let system = match buf.get(..n) {
            Some(dir) if n > 0 && n < buf.len() => String::from_utf16_lossy(dir),
            _ => r"C:\Windows\System32".into(),
        };
        let program = Path::new(&system).join(exe);
        let out = Command::new(&program)
            .args(args)
            .envs(env.iter().copied())
            .output()
            .map_err(|e| format!("cannot run {}: {e}", program.display()))?;
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        if out.status.success() {
            Ok(text)
        } else {
            Err(format!("{} failed: {}", program.display(), text.trim()))
        }
    }

    /// Values go in through the environment, where they cannot change the script.
    pub(crate) fn powershell(script: &str, env: &[(&str, &str)]) -> Result<String, String> {
        let args = ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script];
        run(r"WindowsPowerShell\v1.0\powershell.exe", &args.map(OsStr::new), env)
    }

    /// Makes a folder for SYSTEM and administrators only. One that is there keeps its permissions: an older
    /// cachedisk's drives may write their status files there, for everyone to read. Secrets and caches have
    /// permissions of their own.
    fn private_dir(dir: &Path) -> Result<(), String> {
        if dir.is_dir() {
            return Ok(());
        }
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let [inherit, grant, system, admins] =
            ["/inheritance:r", "/grant:r", "*S-1-5-18:(OI)(CI)F", "*S-1-5-32-544:(OI)(CI)F"].map(OsStr::new);
        run("icacls.exe", &[dir.as_os_str(), inherit, grant, system, admins], &[]).map(|_| ())
    }

    pub(crate) fn program_data() -> PathBuf {
        PathBuf::from(std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into())).join("cachedisk")
    }

    /// The folder for a cache on the file system at `root`: on the system drive, the settings'.
    pub(super) fn cache_folder(root: &str) -> PathBuf {
        let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        if bare(root).eq_ignore_ascii_case(bare(&system)) {
            program_data()
        } else {
            Path::new(root).join("cachedisk")
        }
    }

    /// A loopback port that no drive's settings name and nothing listens on.
    fn free_port(configs: &[Config]) -> Result<u16, String> {
        let free = |&p: &u16| {
            let at = SocketAddr::from(([127, 0, 0, 1], p));
            !configs.iter().any(|c| c.listen.port() == p)
                && TcpListener::bind(at).is_ok()
                && TcpStream::connect_timeout(&at, Duration::from_millis(200)).is_err()
        };
        (3260..3360).find(free).ok_or_else(|| "no loopback port from 3260 to 3359 is free".into())
    }

    /// Fills a file just created at `path`.
    fn fill(path: &Path, file: Result<File, impl std::fmt::Display>, data: &str) -> Result<(), String> {
        let mut f = file.map_err(|e| format!("cannot create {}: {e}", path.display()))?;
        f.write_all(data.as_bytes())
            .and_then(|()| f.sync_all())
            .map_err(|e| format!("cannot write {}: {e}", path.display()))
    }

    /// Setup-erase is the same here: a box asks before a volume that holds data is erased.
    pub(super) fn setup(r: &SetupRequest, _: bool) -> Result<String, String> {
        or_undo(|done| setup_steps(r, done))
    }

    fn setup_steps(r: &SetupRequest, done: &mut Vec<Undo>) -> Result<String, String> {
        step("Checking the request");
        let dir = program_data();
        let conf = dir.join(format!("{}.conf", r.name));
        let configs = other_drives(r, &conf)?;
        let disk = cache_disk(r)?;
        if Path::new(&format!("{}\\", r.mount_at)).exists() {
            return Err(format!("{} is in use", r.mount_at));
        }
        let cache = cache_path(&disk, &r.name);
        let loop_secret = dir.join(format!("{}-chap.txt", r.name));
        let volume = r.volume.settings(&dir, &r.name);
        check_none_exist([&*cache].into_iter().chain(secret_files(&volume)).chain([&*loop_secret]))?;
        let listen = format!("listen = 127.0.0.1:{}\n", free_port(&configs)?);
        let (cfg, text) = new_settings(r, &conf, &volume, &cache, ["", &listen], Some(&loop_secret))?;

        r.volume.start()?;

        step("Writing the drive's settings");
        private_dir(&dir)?;
        private_dir(&cache_folder(&disk.root))?;
        for (file, secret) in &volume.files {
            check_none_exist([&**file])?;
            fill(file, win::create_private_file(file), secret)?;
            done.push(Undo::File(file.clone()));
        }
        fill(&conf, OpenOptions::new().write(true).create_new(true).open(&conf), &text)?;
        done.push(Undo::File(conf.clone()));
        println!("Wrote {}.", conf.display());

        let ask = |text: &str| confirm("Asking you before data is erased", text);
        reach(r, &cache, &configs, true, &ask, done)?;

        let (nas, _) = crate::admin::open_nas(&cfg, false)?;
        let state = format::read_image(&*nas);
        drop(nas);
        let new_volume = is_new(r, &cfg, &state, true, "")?;
        if new_volume {
            let holds = match &state {
                Ok(ImageState::Formatted { header, .. }) => Some(format!("the cachedisk volume {:?}", header.label)),
                Ok(ImageState::Blank) => None,
                Err(_) => Some("data that is not a cachedisk volume".into()),
            };
            if let Some(what) = holds {
                confirm(
                    "Asking you before the volume is erased",
                    &format!(
                        "Erase the {} {} and set up the drive {} on it?\n\nThe volume holds {what}. \
                         Everything on it will be lost, and this cannot be undone.",
                        cfg.backend.noun(),
                        r.volume.named(),
                        r.name
                    ),
                )?;
            }
            format_volume(r, &conf)?;
        }

        create_cache(r, &disk, &cache, &conf, done)?;
        done.push(Undo::File(loop_secret));
        crate::admin::chap_create(&with_conf(&conf, &[]))?;

        step("Installing and starting the drive's service");
        done.push(Undo::Service(conf.clone()));
        service::command(&[with_conf(&conf, &["install"]), vec!["--start".into()]].concat())?;
        // From now on the service keeps the volume ready.
        done.retain(|u| !matches!(u, Undo::Volume(_)));

        step("Letting this account mount and unmount the drive");
        let service = service::service_name(&cfg);
        if let Err(e) = requester().and_then(|sid| allow(&service, &conf, &sid)) {
            println!("Mounting and unmounting the drive will ask for administrator rights: {e}");
        }

        let number = disk_number(&cfg, "the service does not say which disk the drive is")?;
        let env = [
            ("CACHEDISK_DISK", number.as_str()),
            ("CACHEDISK_LETTER", r.mount_at.trim_end_matches(':')),
            ("CACHEDISK_LABEL", &r.label),
        ];
        if new_volume {
            step(&format!("Making an NTFS file system on the drive, at {}", r.mount_at));
            powershell(NEW_FILE_SYSTEM, &env)?;
        } else {
            step(&format!("Mounting the drive at {}", r.mount_at));
            // Windows mounts the volume a moment after the disk appears.
            let t = Instant::now();
            while let Err(e) = powershell(SET_LETTER, &env) {
                if t.elapsed() > Duration::from_secs(60) {
                    return Err(format!("cannot give the drive the letter {}: {e}", r.mount_at));
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        }
        if !r.at_startup {
            service::set_start_at_boot(&service, false)?;
            println!("It mounts when asked, not at startup.");
        }
        Ok(format!("the drive {} is set up and mounted at {}", r.name, r.mount_at))
    }

    /// The number of the disk that the drive is, as its service has it.
    fn disk_number(cfg: &Config, missing: &str) -> Result<String, String> {
        let number = read_status(&cfg.status_path)?.get("drive").and_then(|d| crate::drives::disk_number(d));
        number.map(|n| n.to_string()).ok_or_else(|| missing.into())
    }

    /// Waits for the disk, as Windows' storage view lags behind its arrival. Fails if it is not one of ours.
    macro_rules! find_disk {
        () => {
            "$ErrorActionPreference = 'Stop'
$n = [int]$env:CACHEDISK_DISK
$d = $null
for ($i = 0; $i -lt 30 -and -not $d; $i++) {
  $d = Get-Disk -Number $n -ErrorAction SilentlyContinue
  if (-not $d) { Start-Sleep -Seconds 1; Update-HostStorageCache }
}
if (-not $d) { throw \"Windows does not show disk $n\" }
if ($d.Manufacturer -notmatch '^(CACHEDSK|NASDISK)') { throw \"disk $n is not a cachedisk drive ($($d.Manufacturer))\" }
"
        };
    }

    /// The largest partition that can have a file system.
    macro_rules! find_partition {
        () => {
            "$p = Get-Partition -DiskNumber $n | Where-Object { $_.Type -eq 'Basic' -or $_.Type -eq 'IFS' } | \
             Sort-Object Size -Descending | Select-Object -First 1\n"
        };
    }

    macro_rules! set_letter {
        () => {
            "if ([string]$p.DriveLetter -ne $env:CACHEDISK_LETTER) { \
             Set-Partition -InputObject $p -NewDriveLetter $env:CACHEDISK_LETTER }\n"
        };
    }

    /// One NTFS volume on all of a blank drive. It gets its letter last, so that Explorer never offers to
    /// format it.
    const NEW_FILE_SYSTEM: &str = concat!(
        find_disk!(),
        "if ($d.PartitionStyle -ne 'RAW') { throw \"disk $n is not blank ($($d.PartitionStyle)); nothing was changed\" }
if ($d.IsOffline) { Set-Disk -Number $n -IsOffline $false }
if ($d.IsReadOnly) { Set-Disk -Number $n -IsReadOnly $false }
Initialize-Disk -Number $n -PartitionStyle GPT
$p = New-Partition -DiskNumber $n -UseMaximumSize
Format-Volume -Partition $p -FileSystem NTFS -AllocationUnitSize 16384 -NewFileSystemLabel $env:CACHEDISK_LABEL \
         -Confirm:$false | Out-Null
$p = Get-Partition -DiskNumber $n -PartitionNumber $p.PartitionNumber
",
        set_letter!()
    );

    const SET_LETTER: &str = concat!(
        find_disk!(),
        find_partition!(),
        "if (-not $p) { throw \"disk $n has no partition with a file system yet\" }\n",
        set_letter!()
    );

    /// Prints the partition's new size.
    const GROW_FILE_SYSTEM: &str = concat!(
        find_disk!(),
        "Update-Disk -Number $n\n",
        find_partition!(),
        "if (-not $p) { throw \"disk $n has no partition with a file system\" }
$max = (Get-PartitionSupportedSize -DiskNumber $n -PartitionNumber $p.PartitionNumber).SizeMax
if ($max -gt $p.Size + 1MB) { Resize-Partition -DiskNumber $n -PartitionNumber $p.PartitionNumber -Size $max }
(Get-Partition -DiskNumber $n -PartitionNumber $p.PartitionNumber).Size
"
    );

    fn start(conf: &Path) -> Result<(), String> {
        service::command(&with_conf(conf, &["start"]))
    }

    fn stop(cfg: &Config) -> Result<bool, String> {
        service::stop_service(cfg)?.map_or(Ok(false), |stopped| stopped.map(|_| true))
    }

    /// Takes the drive away once everything is written back; it has to run for that.
    fn write_back(running: bool, conf: &Path, place: &str) -> Result<(), String> {
        if !running {
            step("Starting the drive, to write everything back");
            start(conf)?;
        }
        step(&format!("Writing everything back to the {place} and releasing the volume"));
        service::detach(&with_conf(conf, &[]))
    }

    pub(super) fn remove(r: &RemoveRequest) -> Result<String, String> {
        step("Finding the drive");
        let installed = service::installed()?;
        let (i, conf) = find_in(&installed, &r.name)?;
        let cfg = Config::load(&conf)?;
        let place = cfg.backend.place();
        confirm(
            "Asking you before the drive is removed",
            &format!(
                "Remove the drive {}?\n\nWhat it has not yet written to the {place} is written first, and its volume \
                 on the {place} keeps everything it holds. Its cache on this computer is {}.",
                r.name,
                if r.delete_cache { "deleted" } else { "kept" }
            ),
        )?;
        write_back(i.state == "running", &conf, place)?;
        step("Removing the drive's service");
        service::command(&with_conf(&conf, &["uninstall"]))?;
        delete_drive(r, &cfg, &installed);
        Ok(removed(&r.name, place))
    }

    pub(super) fn mount(r: &NameRequest) -> Result<String, String> {
        step("Finding the drive");
        let (_, conf) = find(&r.name)?;
        step("Starting the drive's service");
        start(&conf)?;
        Ok(format!("the drive {} is mounted", r.name))
    }

    pub(super) fn unmount(r: &NameRequest) -> Result<String, String> {
        step("Finding the drive");
        let (_, conf) = find(&r.name)?;
        let cfg = Config::load(&conf)?;
        step("Stopping the drive's service");
        if !stop(&cfg)? {
            println!("It is not running.");
        }
        Ok(format!("the drive {} is unmounted", r.name))
    }

    pub(super) fn allow_mount(r: &NameRequest) -> Result<String, String> {
        step("Finding the drive");
        let (i, conf) = find(&r.name)?;
        let sid = requester()?;
        step("Letting this account mount and unmount the drive");
        allow(&i.service, &conf, &sid)?;
        Ok(format!("this account can mount and unmount the drive {} without administrator rights", r.name))
    }

    pub(super) fn resize_cache(r: &ResizeRequest) -> Result<String, String> {
        step("Checking the request");
        let new = Resize::check(r)?;
        let conf = &new.conf;
        let mounted = new.drive.state == "running";
        write_back(mounted, conf, new.cfg.backend.place())?;
        new.say_making();
        if !new.same_disk {
            private_dir(&cache_folder(&new.disk.root))?;
        }
        // In place, so that the file keeps its permissions.
        std::fs::write(conf, &new.new_text).map_err(|e| format!("cannot write {}: {e}", conf.display()))?;
        new.replace(|conf, text| std::fs::write(conf, text), || if mounted { start(conf) } else { Ok(()) })?;
        if mounted {
            step("Mounting the drive again");
            start(conf)?;
        }
        Ok(new.done(&r.name))
    }

    pub(super) fn grow(r: &NameRequest) -> Result<String, String> {
        step("Finding the drive");
        let (i, conf) = find(&r.name)?;
        let cfg = Config::load(&conf)?;
        let mounted = i.state == "running";
        if mounted {
            step("Unmounting the drive");
            stop(&cfg)?;
        }
        let place = cfg.backend.place();
        grow_volume(&conf, place, || if mounted { start(&conf) } else { Ok(()) })?;
        step("Mounting the drive");
        start(&conf)?;
        step("Growing its file system");
        let missing = "the drive grew, but the service does not say which disk it is, to grow its file system";
        let number = disk_number(&cfg, missing)?;
        let printed = powershell(GROW_FILE_SYSTEM, &[("CACHEDISK_DISK", &number)]).map_err(|e| {
            format!("the drive grew, but its file system did not ({e}); Disk Management's Extend Volume grows it")
        })?;
        if !mounted {
            step("Unmounting the drive again");
            stop(&cfg)?;
        }
        Ok(match printed.lines().rev().find_map(|l| l.trim().parse().ok()) {
            Some(size) => format!("the drive {} is now {}, and so is its file system", r.name, fmt_size(size)),
            None => format!("the drive {} and its file system now fill its volume on the {place}", r.name),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = "# from the app
name = Media
nas_portal = 192.0.2.10:3260
nas_target = iqn.2005-10.org.freenas.ctl:media
nas_serial = 6589cfc000000a1b
nas_chap_user = mypc
nas_chap_secret = abc#def=ghi123
cache_dir = /
cache_size = 200G
log_size = 12G
format = yes
mount_at = /mnt/media
label = Media
at_startup = no
end
name = ignored after end
";

    fn windows_mount(text: &str) -> String {
        if cfg!(windows) {
            text.replace("mount_at = /mnt/media", "mount_at = m:").replace("cache_dir = /", "cache_dir = C:\\")
        } else {
            text.to_string()
        }
    }

    #[test]
    fn a_full_request() {
        let r = SetupRequest::parse(&windows_mount(FULL)).unwrap();
        assert_eq!(r.name, "media");
        // The NAS volume's part, as the settings it makes.
        let v = r.volume.settings(&PathBuf::from("/etc/cachedisk"), &r.name);
        assert!(v.lines.contains("\nnas_portal = 192.0.2.10:3260\n"), "{}", v.lines);
        assert_eq!(r.volume.named(), "iqn.2005-10.org.freenas.ctl:media");
        // A secret keeps its # and =.
        assert!(v.lines.contains("\nnas_chap_user = mypc\n"), "{}", v.lines);
        assert_eq!(v.files.iter().map(|(_, s)| s.as_str()).collect::<Vec<_>>(), ["abc#def=ghi123"]);
        assert_eq!(r.cache_size, 200 << 30);
        assert_eq!(r.log_size, 12 << 30);
        assert!(r.format && !r.erase_other_data && !r.at_startup);
        assert_eq!(r.mount_at, if cfg!(windows) { "M:" } else { "/mnt/media" });
    }

    #[test]
    fn bad_requests() {
        let base = windows_mount(FULL);
        let with = |from: &str, to: &str| {
            assert!(base.contains(from), "{from}");
            SetupRequest::parse(&base.replace(from, to)).unwrap_err()
        };
        assert!(with("name = Media", "name = my drive").contains("drive name"));
        assert!(with("name = Media", "name = -x").contains("drive name"));
        assert!(with("nas_target = iqn.2005-10.org.freenas.ctl:media", "nas_target = media").contains("iSCSI name"));
        assert!(with("nas_chap_secret = abc#def=ghi123", "nas_chap_secret = short").contains("12 to 16"));
        assert!(with("nas_chap_secret = abc#def=ghi123\n", "").contains("both"));
        assert!(with("cache_size = 200G", "cache_size = 100M").contains("at least 1G"));
        assert!(with("log_size = 12G", "log_size = 1M").contains("log_size"));
        assert!(with("log_size = 12G", "log_size = 150G").contains("log_size"));
        // Half of the cache is too much, refused before setup changes
        // anything (cache-create refused it once setup had made the drive's
        // partition).
        let e = with("cache_size = 200G\nlog_size = 12G", "cache_size = 2G\nlog_size = 1G");
        assert!(e.starts_with("log_size is too big: ") && e.contains("at most 1022 MiB"), "{e}");
        assert!(SetupRequest::parse(
            &base.replace("cache_size = 200G\nlog_size = 12G", "cache_size = 2G\nlog_size = 1022M")
        )
        .is_ok());
        assert!(with("format = yes", "format = maybe").contains("yes or no"));
        assert!(with("label = Media", "label = a\"b").contains("label"));
        assert!(with("label = Media", "label = Media\nlabel = Again").contains("twice"));
        assert!(with("label = Media", "colour = blue").contains("unknown key"));
        assert!(with("nas_serial = 6589cfc000000a1b\n", "").contains("no nas_serial"));
        if cfg!(windows) {
            assert!(with("mount_at = m:", "mount_at = C:").contains("D: to Z:"));
            assert!(with("mount_at = m:", "mount_at = M:\\x").contains("drive letter"));
        } else {
            assert!(with("mount_at = /mnt/media", "mount_at = media").contains("full path"));
        }
        assert!(SetupRequest::parse("no equals sign").unwrap_err().contains("key = value"));
    }

    #[test]
    fn requests_name_their_backend() {
        let base = windows_mount(FULL);
        let with =
            |line: &str| SetupRequest::parse(&base.replace("name = Media\n", &format!("name = Media\n{line}\n")));
        // Without one, the volume is an iSCSI one, as before there were
        // backends.
        let id = SetupRequest::parse(&base).unwrap().volume.id();
        assert_eq!(id, crate::backend::VolumeId { backend: "iscsi", value: "6589cfc000000a1b".into() });
        assert_eq!(with("backend = iSCSI").unwrap().volume.id(), id);
        assert!(with("backend = file").unwrap_err().contains("cannot set a drive up on the file backend"));
        assert!(with("backend = floppy").unwrap_err().contains("backend must be iscsi, disk, nbd or file"));
        // An NBD export, by its server and name.
        let mut nbd: String = base.lines().filter(|l| !l.starts_with("nas_")).map(|l| format!("{l}\n")).collect();
        nbd =
            nbd.replace("name = Media\n", "name = Media\nbackend = nbd\nnbd_address = 192.0.2.7\nnbd_export = media\n");
        let id = SetupRequest::parse(&nbd).unwrap().volume.id();
        assert_eq!(id, crate::backend::VolumeId { backend: "nbd", value: "nbd://192.0.2.7:10809/media".into() });
        let e = SetupRequest::parse(&format!("nas_target = x\n{nbd}")).unwrap_err();
        assert!(e.contains("nas_target"), "{e}");
    }

    #[test]
    fn file_systems() {
        let base = windows_mount(FULL);
        let with =
            |line: &str| SetupRequest::parse(&base.replace("label = Media\n", &format!("label = Media\n{line}\n")));
        if cfg!(windows) {
            assert_eq!(with("file_system = NTFS").unwrap().file_system, FileSystem::Ntfs);
            assert!(with("file_system = ext4").unwrap_err().contains("must be ntfs"));
        } else {
            assert_eq!(SetupRequest::parse(&base).unwrap().file_system, FileSystem::Ext4);
            assert_eq!(with("file_system = XFS").unwrap().file_system, FileSystem::Xfs);
            assert!(with("file_system = btrfs").unwrap_err().contains("ext4 or xfs"));
            // Each takes labels of its own length.
            let long = base.replace("label = Media", "label = Sixteen-bytes-ab");
            assert!(SetupRequest::parse(&long).is_ok());
            let e = SetupRequest::parse(
                &long.replace("label = Sixteen-bytes-ab\n", "label = Sixteen-bytes-ab\nfile_system = xfs\n"),
            )
            .unwrap_err();
            assert!(e.contains("at most 12 bytes"), "{e}");
            let e = SetupRequest::parse(&long.replace("Sixteen-bytes-ab", "Seventeen-bytes-x")).unwrap_err();
            assert!(e.contains("at most 16 bytes"), "{e}");
        }
    }

    #[test]
    fn the_command_line_names_what_the_request_does() {
        let req =
            |named: &[&str]| Request { text: String::new(), named: named.iter().map(|s| s.to_string()).collect() };
        req(&[]).names("media", None).unwrap();
        req(&["Media"]).names("media", None).unwrap();
        req(&["media", "IQN.2005-10.org.freenas.ctl:Media"])
            .names("media", Some("iqn.2005-10.org.freenas.ctl:media"))
            .unwrap();
        assert!(req(&["games"]).names("media", None).unwrap_err().contains("names the drive \"games\""));
        assert!(req(&["media", "x"]).names("media", None).unwrap_err().contains("unexpected argument"));
        let e = req(&["media", "iqn.x:other"]).names("media", Some("iqn.x:media")).unwrap_err();
        assert!(e.contains("names the volume \"iqn.x:other\""), "{e}");
        assert_eq!(req(&[]).no_names(), Ok(String::new()));
        assert!(req(&["x"]).no_names().is_err());
    }

    /// The polkit policy the Linux packages install: one action for each
    /// command the app runs through pkexec, each showing the command line.
    #[test]
    fn each_command_has_its_own_password_prompt() {
        let policy = include_str!("../linux/io.github.zaidqureshi.cachedisk.policy");
        let commands = [
            "setup",
            "setup-erase",
            "remove",
            "resize-cache",
            "grow",
            "mount",
            "unmount",
            "allow-mount",
            "prefetch",
            "migrate",
        ];
        let actions: Vec<&str> = policy.split("<action id=\"").skip(1).collect();
        assert_eq!(actions.len(), commands.len());
        for (a, cmd) in actions.iter().zip(commands) {
            let a = &a[..a.find("</action>").unwrap()];
            assert!(a.starts_with(&format!("io.github.zaidqureshi.cachedisk.{cmd}\"")), "{a}");
            for part in [
                "<annotate key=\"org.freedesktop.policykit.exec.path\">/usr/bin/cachedisk</annotate>".to_string(),
                format!("<annotate key=\"org.freedesktop.policykit.exec.argv1\">{cmd}</annotate>"),
                ": $(command_line)</message>".to_string(),
                "<allow_active>auth_admin</allow_active>".to_string(),
                "<allow_inactive>auth_admin</allow_inactive>".to_string(),
                "<allow_any>auth_admin</allow_any>".to_string(),
            ] {
                assert!(a.contains(&part), "{cmd}: {part}");
            }
        }
        // Only what the policy's parser takes as text.
        assert!(!policy.contains('&') && policy.matches('<').count() == policy.matches('>').count());
    }

    #[test]
    fn defaults() {
        let text = windows_mount(FULL)
            .replace("log_size = 12G\n", "")
            .replace("format = yes\n", "")
            .replace("label = Media\n", "")
            .replace("at_startup = no\n", "");
        let r = SetupRequest::parse(&text).unwrap();
        assert_eq!(r.log_size, 0);
        assert!(!r.format && r.at_startup);
        assert_eq!(r.label, "media");
    }

    #[test]
    fn remove_requests() {
        assert_eq!(
            RemoveRequest::parse("name = Games\n").unwrap(),
            RemoveRequest { name: "games".into(), delete_cache: true }
        );
        assert!(!RemoveRequest::parse("name = games\ndelete_cache = no").unwrap().delete_cache);
        assert!(RemoveRequest::parse("delete_cache = no").unwrap_err().contains("no name"));
        assert!(RemoveRequest::parse("name = games\nforce = yes").unwrap_err().contains("unknown key"));
    }

    #[test]
    fn requests_without_keys() {
        assert_eq!(no_keys(""), Ok(()));
        assert_eq!(no_keys("# nothing\nend\n"), Ok(()));
        assert!(no_keys("name = games\n").unwrap_err().contains("unknown key"));
    }

    #[test]
    fn name_requests() {
        assert_eq!(NameRequest::parse("name = Games\nend\n").unwrap(), NameRequest { name: "games".into() });
        assert!(NameRequest::parse("").unwrap_err().contains("no name"));
        assert!(NameRequest::parse("name = games\nletter = G:").unwrap_err().contains("unknown key"));
        assert!(NameRequest::parse("name = ../x").is_err());
    }

    #[test]
    fn resize_requests() {
        let r = ResizeRequest::parse("name = Games\ncache_size = 300G\nend\n").unwrap();
        assert_eq!(r, ResizeRequest { name: "games".into(), cache_size: 300 << 30, log_size: None, cache_dir: None });
        let r = ResizeRequest::parse(&windows_mount("name = games\ncache_size = 2G\nlog_size = 0\ncache_dir = /\n"))
            .unwrap();
        assert_eq!((r.log_size, r.cache_dir.is_some()), (Some(0), true));
        for (bad, why) in [
            ("cache_size = 2G", "no name"),
            ("name = games", "no cache_size"),
            ("name = games\ncache_size = 512M", "at least 1G"),
            ("name = games\ncache_size = 2G\nlog_size = 2G", "at most 1022 MiB"),
            ("name = games\ncache_size = 2G\nlog_size = 1G", "at most 1022 MiB"),
            ("name = games\ncache_size = 2G\nlog_size = 100K", "whole MiB from 64M"),
            ("name = games\ncache_size = 2G\ncache_dir = cachedisk", "full path"),
            ("name = games\ncache_size = 2G\nformat = yes", "unknown key"),
        ] {
            assert!(ResizeRequest::parse(bad).unwrap_err().contains(why), "{bad:?}");
        }
    }

    #[test]
    fn settings_are_changed_in_place() {
        let text = "# games\r\nname = games\r\ncache_path = C:\\old\\games.bin   # the SSD\r\ncache_size=48G\r\n\
                    cache_size = 50G\r\nlisten = 127.0.0.1:3261\r\n";
        let changed = set_settings(
            text,
            &[
                ("cache_path", r"D:\cachedisk\games-cache.bin".into()),
                ("cache_size", "300G".into()),
                ("log_size", "8G".into()),
            ],
        );
        assert_eq!(
            changed,
            "# games\nname = games\ncache_path = D:\\cachedisk\\games-cache.bin\ncache_size = 300G\nlisten = \
             127.0.0.1:3261\nlog_size = 8G\n"
        );
        // A key in a comment is not a setting.
        assert_eq!(
            set_settings("# cache_size = 1G\n", &[("cache_size", "2G".into())]),
            "# cache_size = 1G\ncache_size = 2G\n"
        );
    }

    #[test]
    fn service_permissions_gain_an_entry_for_the_account() {
        // What sc sdshow shows for a new service on Windows 11.
        let default = "D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCSWLOCRRC;;;IU)\
                       (A;;CCLCSWLOCRRC;;;SU)";
        let sid = "S-1-5-21-1004336348-1177238915-682003330-1001";
        let with = dacl_with_user(default, sid, sid).unwrap().unwrap();
        assert_eq!(with, format!("{default}(A;;CCLCSWRPLOCRRC;;;{sid})"));
        // Once is enough; another account gets its own entry.
        assert_eq!(dacl_with_user(&with, sid, sid).unwrap(), None);
        let other = "S-1-5-21-1004336348-1177238915-682003330-1002";
        assert!(dacl_with_user(&with, other, other)
            .unwrap()
            .unwrap()
            .ends_with(&format!(";;;{sid})(A;;CCLCSWRPLOCRRC;;;{other})")));
        // Windows writes the computer's own Administrator account back as
        // LA: that entry is the same one.
        let admin = "S-1-5-21-1004336348-1177238915-682003330-500";
        let shown = format!("{default}(A;;CCLCSWRPLOCRRC;;;LA)");
        assert_eq!(dacl_with_user(&shown, admin, "LA").unwrap(), None);
        assert!(dacl_with_user(&shown, sid, sid).unwrap().is_some());
        // Nothing but a SID goes into the permissions.
        for bad in ["", "BA", "S-1-5-21-1)(A;;GA;;;WD", "S-1-", "S-1-5--1", "s-1-5-18"] {
            assert!(dacl_with_user(default, bad, bad).is_err(), "{bad:?}");
        }
        assert!(dacl_with_user("D:NO_ACCESS_CONTROL", sid, sid).is_err());
        assert!(dacl_with_user("O:BAG:SY", sid, sid).is_err());
    }
}
