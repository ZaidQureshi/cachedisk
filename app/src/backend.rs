//! Where the app's facts come from and where its changes go: the real
//! `cachedisk` program, or the demo (`--demo`), which makes up drives and
//! changes nothing on the computer.
//!
//! The app never has administrator rights. It reads through commands that
//! need none (`cachedisk drives --json`, `cachedisk local-disks --json`) and
//! the drives' status files, which everyone may read. Each change runs
//! cachedisk once with administrator rights, which the system asks the person
//! for (UAC on Windows, polkit on Linux, the password dialog on macOS).

use crate::model::{
    DriveInfo, DriveList, FoundVolume, Game, GameLine, GameNote, GameShare, LocalDisk, LocalDiskList, NasFind,
    Prefetch, Status,
};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// The NAS to look for volumes on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NasAddress {
    /// Host name or address.
    pub host: String,
    pub port: u16,
    /// CHAP sign-in, if the NAS asks for one.
    pub chap_user: String,
    pub chap_secret: String,
}

/// What a NAS volume holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Contents {
    /// Nothing yet: zeros.
    Blank,
    /// A cachedisk drive already, with its label.
    Cachedisk(String),
    /// Something else, which setting it up would erase: what it looks like
    /// ("an NTFS file system").
    Other(String),
    /// cachedisk could not look at it: why.
    Unknown(String),
}

/// A volume (an iSCSI target's disk) on the NAS.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NasVolume {
    /// The iSCSI target's name.
    pub target: String,
    pub size: u64,
    /// Its SCSI serial number: how cachedisk finds it again.
    pub serial: String,
    pub contents: Contents,
    /// The drive on this computer that already uses it.
    pub in_use_by: Option<String>,
}

impl Default for Contents {
    fn default() -> Contents {
        Contents::Unknown(String::new())
    }
}

impl NasVolume {
    /// Whether a new drive can be made from it: cachedisk finds it again by
    /// its serial number.
    pub fn usable(&self) -> bool {
        self.in_use_by.is_none() && !matches!(self.contents, Contents::Unknown(_)) && !self.serial.is_empty()
    }
}

impl NasVolume {
    /// The short name a NAS gives its targets: the IQN's last part.
    pub fn short_name(&self) -> &str {
        self.target.rsplit([':', '.']).next().unwrap_or(&self.target)
    }
}

/// A new drive, as the Add a drive steps describe it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub name: String,
    pub nas: NasAddress,
    pub volume: NasVolume,
    /// The file system the cache goes on (`C:\`, `/`).
    pub cache_root: String,
    pub cache_size: u64,
    /// Fast writes (a write log on the SSD); without, writes go straight to
    /// the NAS.
    pub write_log: u64,
    /// Windows: the drive letter; elsewhere the folder to mount it at.
    pub mount_at: String,
    pub label: String,
    /// The file system a new drive gets.
    pub file_system: FileSystem,
    pub at_startup: bool,
    /// Erase the volume and make a new file system on it.
    pub format: bool,
}

/// A new cache for a drive, as the Resize the cache card describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheChange {
    /// The file system the new cache goes on (`C:\`, `/`); `None` keeps it
    /// where it is.
    pub cache_root: Option<String>,
    pub cache_size: u64,
    /// Fast writes (a write log on the SSD); 0: writes go straight to the
    /// NAS.
    pub write_log: u64,
}

/// Where cachedisk is installed, and whether this copy of the app is the
/// installed one (Windows).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Install {
    /// The folder this copy runs from.
    pub here: String,
    /// Where cachedisk installs itself: `C:\Program Files\cachedisk`.
    pub folder: String,
    /// This copy runs from there.
    pub is_installed: bool,
    /// The version of the cachedisk beside this copy: what Install puts there.
    pub version: Option<String>,
    /// The version of the cachedisk there now, if there is one.
    pub installed_version: Option<String>,
    /// The cachedisk there now is the one beside this copy, byte for byte.
    pub same_cachedisk: bool,
    /// The app there now is this copy, byte for byte.
    pub same_app: bool,
}

/// What to prefetch: a Steam game or a folder of the drive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrefetchTarget {
    /// A game, by its Steam app id; with its name, to show.
    Game { appid: u64, name: String },
    /// A folder, by its full path.
    Folder(String),
}

/// The folders in `path` (not links), sorted, without the system's own
/// (`$RECYCLE.BIN`, `System Volume Information`, `lost+found`).
pub fn list_folders(path: &Path) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = std::fs::read_dir(path)
        .map_err(|e| format!("cannot list {}: {e}", path.display()))?
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir() && !t.is_symlink()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !(n.starts_with('$') || n.eq_ignore_ascii_case("System Volume Information") || n == "lost+found"))
        .collect();
    out.sort_by_key(|n| n.to_lowercase());
    Ok(out)
}

/// The icon by the clock, as the window's Settings card shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrayState {
    /// It shows, and starts when this account signs in.
    pub shown: bool,
    /// It notifies about problems.
    pub notify: bool,
}

/// Which system's screens the app shows: the one it runs on, or, in the
/// demo and the tests, any of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Windows,
    Linux,
    MacOs,
}

impl Platform {
    /// The system the app runs on.
    pub fn this() -> Platform {
        if cfg!(windows) {
            Platform::Windows
        } else if cfg!(target_os = "macos") {
            Platform::MacOs
        } else {
            Platform::Linux
        }
    }

    /// From its name, as `--demo=NAME` gives it.
    pub fn named(name: &str) -> Option<Platform> {
        match name.to_ascii_lowercase().as_str() {
            "windows" => Some(Platform::Windows),
            "linux" => Some(Platform::Linux),
            "macos" | "mac" => Some(Platform::MacOs),
            _ => None,
        }
    }

    /// Drives get letters (Windows) rather than folders.
    pub fn letters(self) -> bool {
        self == Platform::Windows
    }

    /// The app sets drives up, resizes their caches, grows and removes
    /// them (macOS: later).
    pub fn changes_drives(self) -> bool {
        self != Platform::MacOs
    }
}

/// The file system setup makes on a new drive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileSystem {
    /// Windows.
    Ntfs,
    /// Linux, unless asked otherwise.
    Ext4,
    Xfs,
}

impl FileSystem {
    /// As people read it.
    pub fn name(self) -> &'static str {
        match self {
            FileSystem::Ntfs => "NTFS",
            FileSystem::Ext4 => "ext4",
            FileSystem::Xfs => "XFS",
        }
    }

    /// As `cachedisk setup` takes it.
    pub fn request(self) -> &'static str {
        match self {
            FileSystem::Ntfs => "ntfs",
            FileSystem::Ext4 => "ext4",
            FileSystem::Xfs => "xfs",
        }
    }

    /// The longest label it takes, in bytes (NTFS: 32 characters).
    pub fn max_label(self) -> usize {
        match self {
            FileSystem::Ntfs => 32 * 4,
            FileSystem::Ext4 => 16,
            FileSystem::Xfs => 12,
        }
    }
}

/// The program for a file system tool, where root's tools are (as
/// cachedisk setup looks for it).
#[cfg(target_os = "linux")]
fn tool_installed(name: &str) -> bool {
    ["/usr/sbin", "/sbin", "/usr/bin", "/bin"].iter().any(|d| Path::new(d).join(name).is_file())
}

/// The folders at the top of the tree that a drive may not be mounted
/// under (cachedisk setup refuses them too), besides /lib*.
const SYSTEM_FOLDERS: [&str; 14] =
    ["bin", "boot", "dev", "etc", "home", "proc", "root", "run", "sbin", "snap", "sys", "tmp", "usr", "var"];

/// What is wrong with a folder to mount a drive at, from its path alone:
/// a full, plain path, not under the system's folders or `home`. The
/// folder itself is looked at by [`Backend::check_mount_folder`].
pub fn mount_path_problem(at: &str, home: Option<&str>) -> Option<String> {
    if !at.starts_with('/') {
        return Some("Give a full path, starting with /: /mnt/media, say.".into());
    }
    if at == "/" || at.split('/').skip(1).any(|c| c.is_empty() || c == "." || c == "..") {
        return Some("Give a full path such as /mnt/media, without . or .., and without / at the end.".into());
    }
    if at.len() > 200 || at.chars().any(|c| c.is_control() || matches!(c, '%' | '\\' | '"')) {
        return Some("The path is longer than 200 bytes, or holds a control character, %, \\ or \".".into());
    }
    let first = at[1..].split('/').next().unwrap_or("");
    if SYSTEM_FOLDERS.contains(&first) || first.starts_with("lib") {
        return Some(format!("/{first} is one of the system's folders: use /mnt or /srv, say."));
    }
    if let Some(home) = home.map(|h| h.trim_end_matches('/')).filter(|h| !h.is_empty()) {
        if at == home || at.starts_with(&format!("{home}/")) {
            return Some("That is in your home folder: use /mnt or /srv, say.".into());
        }
    }
    None
}

/// Where facts come from and changes go.
pub trait Backend: Send + Sync {
    /// The drives installed on this computer.
    fn drives(&self) -> Result<Vec<DriveInfo>, String>;
    /// The same, with the names of the drives set up while cachedisk was
    /// called nasdisk (up to 0.2), which [`Backend::migrate`] moves.
    fn drive_list(&self) -> Result<DriveList, String> {
        self.drives().map(|drives| DriveList { drives, nasdisk_drives: Vec::new() })
    }
    /// Moves the drives set up by nasdisk to cachedisk (`cachedisk
    /// migrate`), telling `progress` each step as it starts, and this
    /// account's settings for the app with them.
    fn migrate(&self, _progress: &dyn Fn(&str)) -> Result<String, String> {
        Err("nothing that nasdisk set up is left to move".into())
    }
    /// A drive's status file, read again.
    fn status(&self, path: &str) -> Result<Status, String>;
    /// Where a cache could go.
    fn local_disks(&self) -> Result<Vec<LocalDisk>, String>;
    /// Starts the drive's service: the drive comes back.
    fn mount(&self, d: &DriveInfo) -> Result<String, String>;
    /// Stops the drive's service, refused while a program uses the drive.
    fn unmount(&self, d: &DriveInfo) -> Result<String, String>;
    /// Lets this account mount and unmount the drive without being asked
    /// for administrator permission each time.
    fn allow_mount(&self, d: &DriveInfo) -> Result<String, String>;
    /// The volumes a NAS offers.
    fn find_volumes(&self, nas: &NasAddress) -> Result<Vec<NasVolume>, String>;
    /// Sets up a new drive, telling `progress` each step as it starts.
    fn set_up(&self, plan: &Plan, progress: &dyn Fn(&str)) -> Result<String, String>;
    /// Takes a drive away: everything is written back first; the volume on
    /// the NAS keeps what it holds.
    fn remove(&self, d: &DriveInfo, delete_cache: bool, progress: &dyn Fn(&str)) -> Result<String, String>;
    /// Gives the drive a new, empty cache: everything is written back
    /// first, and the drive is mounted again if it was.
    fn resize_cache(&self, d: &DriveInfo, change: &CacheChange, progress: &dyn Fn(&str)) -> Result<String, String>;
    /// Makes the drive and its file system fill its volume on the NAS, once
    /// the volume is bigger there. What it holds stays.
    fn grow(&self, d: &DriveInfo, progress: &dyn Fn(&str)) -> Result<String, String>;
    /// The Steam games on a drive being served, passed to `each` line by
    /// line as `cachedisk games --json` prints them: every game with its size
    /// first, then how much of each is on the SSD.
    fn games(&self, _d: &DriveInfo, _each: &mut dyn FnMut(GameLine)) -> Result<(), String> {
        Ok(())
    }
    /// Has the drive fetch a game or a folder into its SSD cache, in the
    /// background; says what it queued.
    fn prefetch(&self, _d: &DriveInfo, _what: &PrefetchTarget) -> Result<String, String> {
        Err("prefetch is not available here".into())
    }
    /// Cancels a prefetch job of the drive.
    fn cancel_prefetch(&self, _d: &DriveInfo, _job: u64) -> Result<String, String> {
        Err("prefetch is not available here".into())
    }
    /// The folders in a folder of a drive (Add a folder).
    fn folders(&self, path: &str) -> Result<Vec<String>, String> {
        list_folders(Path::new(path))
    }
    /// Where cachedisk is installed and whether this copy is that one; `None`
    /// where the app does not install itself (the demo; Linux and macOS for
    /// now).
    fn install_state(&self) -> Option<Install> {
        None
    }
    /// Puts cachedisk and the app in Program Files, with an entry in the Start
    /// menu and one under Installed apps.
    fn install(&self, _progress: &dyn Fn(&str)) -> Result<String, String> {
        Err("the app installs itself on Windows only, for now".into())
    }
    /// Takes cachedisk and the app off this computer, once no drives are left.
    fn uninstall(&self, _progress: &dyn Fn(&str)) -> Result<String, String> {
        Err("the app uninstalls itself on Windows only, for now".into())
    }
    /// Opens the installed app.
    fn open_installed(&self) -> Result<(), String> {
        Err("there is no installed app to open".into())
    }
    /// The icon by the clock, where the window offers its settings: the
    /// installed app on Windows. `None` elsewhere (Linux and macOS have
    /// none yet).
    fn tray_state(&self) -> Option<TrayState> {
        None
    }
    /// Shows the installed app's icon by the clock and has it start when
    /// this account signs in; or closes it and stops that.
    fn show_tray(&self, _on: bool) -> Result<(), String> {
        Err("the icon by the clock is on Windows only, for now".into())
    }
    /// Has the icon by the clock notify about problems, or not.
    fn tray_notify(&self, _on: bool) -> Result<(), String> {
        Err("the icon by the clock is on Windows only, for now".into())
    }
    /// The time, in Unix seconds.
    fn now(&self) -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
    }
    /// Whether nothing real changes (the demo).
    fn is_demo(&self) -> bool {
        false
    }
    /// Which system's screens to show.
    fn platform(&self) -> Platform {
        Platform::this()
    }
    /// The file systems a new drive can get here, the usual one first.
    fn file_systems(&self) -> Vec<FileSystem> {
        match self.platform() {
            Platform::Windows => vec![FileSystem::Ntfs],
            Platform::Linux => vec![FileSystem::Ext4],
            Platform::MacOs => Vec::new(),
        }
    }
    /// Whether setup may erase a volume that holds data from here. On Linux
    /// only the packaged /usr/bin/cachedisk with its polkit actions may
    /// (`packaged_prompt`): any other copy gets polkit's generic password
    /// prompt, which does not say that it erases, so erasing is left to a
    /// terminal.
    fn may_erase(&self) -> bool {
        true
    }
    /// Whether a new drive may be mounted at this folder (Linux, macOS):
    /// what is wrong with it, if anything. cachedisk setup checks it again.
    fn check_mount_folder(&self, at: &str) -> Result<(), String> {
        match mount_path_problem(at, None) {
            Some(why) => Err(why),
            None => Ok(()),
        }
    }
    /// The iSCSI name this computer logs in to the NAS with, once a look
    /// for volumes has told it.
    fn initiator_name(&self) -> Option<String> {
        None
    }
}

// ---------------------------------------------------------------- system --

/// The real thing: the `cachedisk` program on this computer.
pub struct System {
    cachedisk: PathBuf,
    /// This computer's iSCSI name, as the last look for volumes said.
    initiator: Mutex<Option<String>>,
}

impl System {
    pub fn new() -> System {
        System { cachedisk: find_cachedisk(), initiator: Mutex::new(None) }
    }

    /// The program the app runs.
    pub fn program(&self) -> &Path {
        &self.cachedisk
    }

    /// Runs cachedisk (without administrator rights) and returns what it
    /// printed.
    fn run(&self, args: &[&str]) -> Result<String, String> {
        self.run_with_input(args, None)
    }

    /// Runs cachedisk with `input` on its standard input.
    fn run_with_input(&self, args: &[&str], input: Option<&str>) -> Result<String, String> {
        let mut cmd = Command::new(&self.cachedisk);
        cmd.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // No console window flashing up behind the app.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().map_err(|e| format!("cannot run {}: {e}", self.cachedisk.display()))?;
        if let Some(mut stdin) = child.stdin.take() {
            if let Some(text) = input {
                // A program that exits early closes the pipe: its error says why.
                let _ = stdin.write_all(text.as_bytes());
            }
        }
        let out = child.wait_with_output().map_err(|e| format!("cannot run {}: {e}", self.cachedisk.display()))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            let err = String::from_utf8_lossy(&out.stderr);
            Err(err.trim().trim_start_matches("cachedisk: ").to_string())
        }
    }

    /// Runs cachedisk as this account; on Linux, if this account may not
    /// (polkit or the drive's channel said no), once more as root, behind
    /// the password prompt.
    fn run_or_ask(&self, args: &[&str]) -> Result<String, String> {
        match self.run(args) {
            Err(e) if cfg!(target_os = "linux") && needs_password(&e) => crate::elevate::run(&self.cachedisk, args),
            other => other.map(|out| out.trim().to_string()),
        }
    }

    fn config(d: &DriveInfo) -> Result<&str, String> {
        d.config.as_deref().ok_or_else(|| format!("the service {} names no configuration file", d.service))
    }

    /// `cachedisk mount` or `unmount` for the drive: as this account where it
    /// needs no administrator rights for them, else through the system's
    /// prompt. On Linux whether it needs them is only a hint (polkit
    /// decides): it tries as this account first, and asks for the password
    /// if this account may not.
    fn drive_request(&self, command: &str, d: &DriveInfo) -> Result<String, String> {
        let request = format!("name = {}\n", d.name);
        let name = [d.name.as_str()];
        if cfg!(target_os = "linux") {
            return match self.run_request(command, &name, &request) {
                Err(e) if needs_password(&e) => {
                    crate::elevate::run_with_request(&self.cachedisk, command, &name, &request, &|_| {})
                }
                other => other,
            };
        }
        if d.mount_without_admin {
            self.run_request(command, &name, &request)
        } else {
            crate::elevate::run_with_request(&self.cachedisk, command, &name, &request, &|_| {})
        }
    }

    /// Runs `cachedisk COMMAND NAMED...` as this account with a request on
    /// its standard input, and returns what its `done:` line says, or its
    /// `error:` line as the error.
    fn run_request(&self, command: &str, named: &[&str], request: &str) -> Result<String, String> {
        let mut cmd = Command::new(&self.cachedisk);
        cmd.arg(command).args(named).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().map_err(|e| format!("cannot run {}: {e}", self.cachedisk.display()))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(format!("{request}end\n").as_bytes());
        }
        let out = child.wait_with_output().map_err(|e| format!("cannot run {}: {e}", self.cachedisk.display()))?;
        let mut outcome = crate::elevate::Outcome::default();
        outcome.take(&out.stdout, &|_| {});
        // What it said on its error output, for an error it gave no line for.
        outcome.take(&out.stderr, &|_| {});
        outcome.finish(out.status.code().map_or(1, |c| c as u32), &|_| {})
    }
}

impl Default for System {
    fn default() -> System {
        System::new()
    }
}

/// The cachedisk program: `CACHEDISK_BIN`, else beside the app, else where
/// cachedisk installs itself, else on the PATH.
pub fn find_cachedisk() -> PathBuf {
    if let Some(p) = std::env::var_os("CACHEDISK_BIN") {
        return PathBuf::from(p);
    }
    let exe = if cfg!(windows) { "cachedisk.exe" } else { "cachedisk" };
    if let Some(beside) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join(exe))) {
        if beside.is_file() {
            return beside;
        }
    }
    let installed = if cfg!(windows) {
        PathBuf::from(std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into()))
            .join("cachedisk")
            .join(exe)
    } else {
        PathBuf::from("/usr/local/bin/cachedisk")
    };
    if installed.is_file() {
        installed
    } else {
        PathBuf::from(exe)
    }
}

/// Where the Linux packages put cachedisk, and its polkit actions.
pub const PACKAGED_CACHEDISK: &str = "/usr/bin/cachedisk";
pub const POLKIT_ACTIONS: &str = "/usr/share/polkit-1/actions/io.github.zaidqureshi.cachedisk.policy";

/// Whether pkexec asks with cachedisk's own password prompts for `program`,
/// which say what each change does: only for the packaged program with its
/// polkit actions in place. Any other copy (from the release archive, say)
/// gets polkit's generic prompt, which names the program instead.
pub fn packaged_prompt(program: &Path) -> bool {
    program == Path::new(PACKAGED_CACHEDISK) && Path::new(POLKIT_ACTIONS).is_file()
}

/// Where cachedisk installs itself on Windows.
pub fn install_folder() -> PathBuf {
    PathBuf::from(install_folder_text())
}

/// The same, as Windows writes it (also where the demo runs).
pub fn install_folder_text() -> String {
    match std::env::var("ProgramFiles") {
        Ok(p) if !p.is_empty() => format!(r"{}\cachedisk", p.trim_end_matches('\\')),
        _ => r"C:\Program Files\cachedisk".into(),
    }
}

/// Moves this account's settings for the app from where nasdisk (up to
/// 0.2) kept them, once: its `app.conf` and, on Windows, the entry that
/// started its icon by the clock at sign-in, once nasdisk's program is gone
/// (`cachedisk migrate` takes it away): the installed app's icon starts
/// instead, if nasdisk's did. Runs as the app starts, as this account (the
/// migrate itself may run as another administrator).
pub fn move_nasdisk_settings() {
    crate::tray::Settings::move_old();
    #[cfg(windows)]
    let _ = crate::tray_windows::move_old_start_at_sign_in(&install_folder().join("cachedisk-app.exe"));
}

/// Whether two paths name the same folder.
fn same_folder(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a.as_os_str().eq_ignore_ascii_case(b.as_os_str()),
    }
}

/// Two files hold the same bytes (false when either cannot be read).
fn same_contents(a: &Path, b: &Path) -> bool {
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(x), Ok(y)) if x.len() == y.len() => {
            matches!((std::fs::read(a), std::fs::read(b)), (Ok(x), Ok(y)) if x == y)
        }
        _ => false,
    }
}

/// A cachedisk program's version, from `cachedisk --version`.
fn version_of(program: &Path) -> Option<String> {
    if !program.is_file() {
        return None;
    }
    let mut cmd = Command::new(program);
    cmd.arg("--version").stdin(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok().filter(|o| o.status.success())?;
    version_in(&String::from_utf8_lossy(&out.stdout))
}

/// The version in what `cachedisk --version` printed: `cachedisk 0.1.0`.
pub fn version_in(text: &str) -> Option<String> {
    let v = text.trim().strip_prefix("cachedisk ")?.trim();
    (!v.is_empty() && !v.contains(char::is_whitespace)).then(|| v.to_string())
}

/// `host:port`, an IPv6 address in brackets.
fn portal(host: &str, port: u16) -> String {
    let host = host.trim();
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn volume_from(v: FoundVolume) -> NasVolume {
    let contents = match (&v.error, &v.contents) {
        (Some(e), _) => Contents::Unknown(e.clone()),
        (None, Some(c)) if c.kind == "blank" => Contents::Blank,
        (None, Some(c)) if c.kind == "cachedisk" => Contents::Cachedisk(c.label.clone()),
        (None, Some(c)) => Contents::Other(if c.what.is_empty() { "data".into() } else { c.what.clone() }),
        (None, None) => Contents::Unknown("cachedisk said nothing about it".into()),
    };
    NasVolume { target: v.target, size: v.size_bytes, serial: v.serial.unwrap_or_default(), contents, in_use_by: None }
}

impl Backend for System {
    fn drives(&self) -> Result<Vec<DriveInfo>, String> {
        self.drive_list().map(|l| l.drives)
    }

    fn drive_list(&self) -> Result<DriveList, String> {
        let text = self.run(&["drives", "--json"])?;
        serde_json::from_str(&text).map_err(|e| format!("cannot read what cachedisk drives printed: {e}"))
    }

    fn migrate(&self, progress: &dyn Fn(&str)) -> Result<String, String> {
        // Read first: nasdisk's icon by the clock takes its sign-in entry
        // away once its program is gone.
        #[cfg(windows)]
        let tray_was_on = crate::tray_windows::old_starts_at_sign_in();
        // On Windows the request through the app's pipe says yes; elsewhere
        // --yes does (the person said yes on the Move card).
        let yes: &[&str] = if cfg!(windows) { &[] } else { &["--yes"] };
        let done = crate::elevate::run_with_request(&self.cachedisk, "migrate", yes, "", progress)?;
        move_nasdisk_settings();
        #[cfg(windows)]
        {
            let app = install_folder().join("cachedisk-app.exe");
            if tray_was_on && app.is_file() {
                return Ok(match crate::tray_windows::show(Some(&app)) {
                    Ok(()) => format!("{done}; its icon is by the clock"),
                    Err(e) => format!("{done}; its icon by the clock did not start: {e}"),
                });
            }
        }
        Ok(done)
    }

    fn status(&self, path: &str) -> Result<Status, String> {
        std::fs::read_to_string(path).map(|t| Status::parse(&t)).map_err(|e| format!("cannot read {path}: {e}"))
    }

    fn local_disks(&self) -> Result<Vec<LocalDisk>, String> {
        let text = self.run(&["local-disks", "--json"])?;
        let list: LocalDiskList =
            serde_json::from_str(&text).map_err(|e| format!("cannot read what cachedisk local-disks printed: {e}"))?;
        Ok(list.disks)
    }

    fn mount(&self, d: &DriveInfo) -> Result<String, String> {
        if !cfg!(target_os = "macos") {
            return self.drive_request("mount", d);
        }
        let conf = System::config(d)?;
        crate::elevate::run(&self.cachedisk, &["service", "start", "-c", conf])?;
        Ok(format!("{} is mounted", d.name))
    }

    fn unmount(&self, d: &DriveInfo) -> Result<String, String> {
        if !cfg!(target_os = "macos") {
            return self.drive_request("unmount", d);
        }
        let conf = System::config(d)?;
        crate::elevate::run(&self.cachedisk, &["stop", "-c", conf])?;
        Ok(format!("{} is unmounted", d.name))
    }

    fn allow_mount(&self, d: &DriveInfo) -> Result<String, String> {
        let request = format!("name = {}\n", d.name);
        crate::elevate::run_with_request(&self.cachedisk, "allow-mount", &[&d.name], &request, &|_| {})
    }

    fn games(&self, d: &DriveInfo, each: &mut dyn FnMut(GameLine)) -> Result<(), String> {
        use std::io::{BufRead, Read};
        let mut cmd = Command::new(&self.cachedisk);
        cmd.args(["games", "--json", "--drive", d.name.as_str()])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().map_err(|e| format!("cannot run {}: {e}", self.cachedisk.display()))?;
        // Its error output on a thread of its own, so that neither pipe
        // fills while the other is read.
        let err = child.stderr.take().map(|mut e| {
            std::thread::spawn(move || {
                let mut t = String::new();
                let _ = e.read_to_string(&mut t);
                t
            })
        });
        if let Some(out) = child.stdout.take() {
            for line in std::io::BufReader::new(out).lines() {
                let Ok(line) = line else { break };
                if let Ok(l) = serde_json::from_str::<GameLine>(&line) {
                    each(l);
                }
            }
        }
        let status = child.wait().map_err(|e| format!("cannot run {}: {e}", self.cachedisk.display()))?;
        let err = err.and_then(|t| t.join().ok()).unwrap_or_default();
        if status.success() {
            Ok(())
        } else {
            Err(err.trim().trim_start_matches("cachedisk: ").to_string())
        }
    }

    fn prefetch(&self, d: &DriveInfo, what: &PrefetchTarget) -> Result<String, String> {
        let appid;
        let target: Vec<&str> = match what {
            PrefetchTarget::Game { appid: id, .. } => {
                appid = id.to_string();
                vec!["--game", appid.as_str()]
            }
            PrefetchTarget::Folder(path) => vec![path.as_str()],
        };
        if !cfg!(target_os = "macos") {
            // The accounts allowed to mount and unmount the drive may use
            // its channel (on Linux, those its mount_users names); others
            // give the password.
            let mut args = vec!["prefetch", "--background", "--drive", d.name.as_str()];
            args.extend(target);
            return self.run_or_ask(&args);
        }
        // macOS: root only, for now.
        let conf = System::config(d)?;
        let mut args = vec!["prefetch", "--background", "-c", conf];
        args.extend(target);
        crate::elevate::run(&self.cachedisk, &args)?;
        Ok(String::new())
    }

    fn cancel_prefetch(&self, d: &DriveInfo, job: u64) -> Result<String, String> {
        let job = job.to_string();
        if !cfg!(target_os = "macos") {
            return self.run_or_ask(&["prefetch", "--cancel", job.as_str(), "--drive", d.name.as_str()]);
        }
        let conf = System::config(d)?;
        crate::elevate::run(&self.cachedisk, &["prefetch", "--cancel", job.as_str(), "-c", conf])?;
        Ok(String::new())
    }

    fn find_volumes(&self, nas: &NasAddress) -> Result<Vec<NasVolume>, String> {
        let portal = portal(&nas.host, nas.port);
        let mut args = vec!["nas-find", "--json", "--portal", portal.as_str()];
        // The secret goes on standard input, never on the command line.
        let secret = if nas.chap_user.is_empty() {
            None
        } else {
            args.extend(["--chap-user", nas.chap_user.as_str()]);
            Some(format!("{}\n", nas.chap_secret))
        };
        let text = self.run_with_input(&args, secret.as_deref())?;
        let found: NasFind =
            serde_json::from_str(&text).map_err(|e| format!("cannot read what cachedisk nas-find printed: {e}"))?;
        if !found.initiator.is_empty() {
            *self.initiator.lock().unwrap_or_else(|e| e.into_inner()) = Some(found.initiator);
        }
        Ok(found.volumes.into_iter().map(volume_from).collect())
    }

    fn set_up(&self, plan: &Plan, progress: &dyn Fn(&str)) -> Result<String, String> {
        let request = setup_request(plan)?;
        let command = setup_command(plan, Platform::this());
        let named = [plan.name.as_str(), plan.volume.target.as_str()];
        crate::elevate::run_with_request(&self.cachedisk, command, &named, &request, progress)
    }

    fn remove(&self, d: &DriveInfo, delete_cache: bool, progress: &dyn Fn(&str)) -> Result<String, String> {
        let request = format!("name = {}\ndelete_cache = {}\n", d.name, yes(delete_cache));
        crate::elevate::run_with_request(&self.cachedisk, "remove", &[&d.name], &request, progress)
    }

    fn resize_cache(&self, d: &DriveInfo, change: &CacheChange, progress: &dyn Fn(&str)) -> Result<String, String> {
        let request = resize_request(&d.name, change)?;
        crate::elevate::run_with_request(&self.cachedisk, "resize-cache", &[&d.name], &request, progress)
    }

    fn grow(&self, d: &DriveInfo, progress: &dyn Fn(&str)) -> Result<String, String> {
        let request = format!("name = {}\n", d.name);
        crate::elevate::run_with_request(&self.cachedisk, "grow", &[&d.name], &request, progress)
    }

    fn may_erase(&self) -> bool {
        self.platform() != Platform::Linux || packaged_prompt(&self.cachedisk)
    }

    fn file_systems(&self) -> Vec<FileSystem> {
        #[cfg(target_os = "linux")]
        {
            let mut v = vec![FileSystem::Ext4];
            if tool_installed("mkfs.xfs") {
                v.push(FileSystem::Xfs);
            }
            v
        }
        #[cfg(windows)]
        return vec![FileSystem::Ntfs];
        #[cfg(not(any(windows, target_os = "linux")))]
        Vec::new()
    }

    fn check_mount_folder(&self, at: &str) -> Result<(), String> {
        let home = std::env::var("HOME").ok();
        if let Some(why) = mount_path_problem(at, home.as_deref()) {
            return Err(why);
        }
        #[cfg(unix)]
        mount_folder_problem(Path::new(at))?;
        Ok(())
    }

    fn initiator_name(&self) -> Option<String> {
        self.initiator.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn install_state(&self) -> Option<Install> {
        if !cfg!(windows) {
            return None;
        }
        let here = std::env::current_exe().ok()?.parent()?.to_path_buf();
        // Install copies this copy and the cachedisk beside it: without one
        // beside it, there is nothing to install.
        if !self.cachedisk.parent().is_some_and(|d| same_folder(d, &here)) {
            return None;
        }
        let folder = install_folder();
        let is_installed = same_folder(&here, &folder);
        let version = version_of(&self.cachedisk);
        let installed_version = if is_installed { version.clone() } else { version_of(&folder.join("cachedisk.exe")) };
        let app = std::env::current_exe().ok()?;
        Some(Install {
            here: here.display().to_string(),
            folder: folder.display().to_string(),
            is_installed,
            version,
            installed_version,
            same_cachedisk: is_installed || same_contents(&self.cachedisk, &folder.join("cachedisk.exe")),
            same_app: is_installed || same_contents(&app, &folder.join("cachedisk-app.exe")),
        })
    }

    fn install(&self, progress: &dyn Fn(&str)) -> Result<String, String> {
        crate::elevate::run_with_request(&self.cachedisk, "app-install", &[], "", progress)
    }

    fn uninstall(&self, progress: &dyn Fn(&str)) -> Result<String, String> {
        // The icon by the clock goes first: its program is about to be
        // deleted. It comes back if the uninstall does not happen.
        #[cfg(windows)]
        let shown = crate::tray_windows::starts_at_sign_in();
        #[cfg(windows)]
        let _ = crate::tray_windows::show(None);
        let result = crate::elevate::run_with_request(&self.cachedisk, "app-uninstall", &[], "", progress);
        #[cfg(windows)]
        match &result {
            Err(_) if shown => {
                let _ = crate::tray_windows::show(Some(&install_folder().join("cachedisk-app.exe")));
            }
            Err(_) => {}
            // This account's settings for the app go too.
            Ok(_) => {
                if let Some(conf) = crate::tray::Settings::path() {
                    let _ = std::fs::remove_file(&conf);
                    if let Some(dir) = conf.parent() {
                        let _ = std::fs::remove_dir(dir);
                    }
                }
            }
        }
        result
    }

    fn open_installed(&self) -> Result<(), String> {
        let app = install_folder().join("cachedisk-app.exe");
        Command::new(&app).spawn().map(|_| ()).map_err(|e| format!("cannot open {}: {e}", app.display()))
    }

    fn tray_state(&self) -> Option<TrayState> {
        if !cfg!(windows) {
            return None;
        }
        let here = std::env::current_exe().ok()?.parent()?.to_path_buf();
        if !same_folder(&here, &install_folder()) {
            return None;
        }
        #[cfg(windows)]
        let shown = crate::tray_windows::starts_at_sign_in();
        #[cfg(not(windows))]
        let shown = false;
        Some(TrayState { shown, notify: crate::tray::Settings::load().notify })
    }

    fn show_tray(&self, on: bool) -> Result<(), String> {
        #[cfg(windows)]
        {
            let app = install_folder().join("cachedisk-app.exe");
            crate::tray_windows::show(on.then_some(app.as_path()))
        }
        #[cfg(not(windows))]
        {
            let _ = on;
            Err("the icon by the clock is on Windows only, for now".into())
        }
    }

    fn tray_notify(&self, on: bool) -> Result<(), String> {
        let settings = crate::tray::Settings::load();
        crate::tray::Settings { notify: on, ..settings }.save()
    }
}

/// The request `cachedisk resize-cache` takes: `key = value` lines.
pub fn resize_request(name: &str, change: &CacheChange) -> Result<String, String> {
    let mut text = format!("name = {name}\ncache_size = {}\nlog_size = {}\n", change.cache_size, change.write_log);
    if let Some(root) = &change.cache_root {
        if root.contains(['\n', '\r']) {
            return Err("cache_dir cannot hold a line break".into());
        }
        text += &format!("cache_dir = {root}\n");
    }
    Ok(text)
}

/// The command a plan runs as: on Linux, `setup-erase` when it erases a
/// volume that holds data (its password prompt says so; plain `setup`
/// through pkexec may not erase one), else `setup`.
pub fn setup_command(plan: &Plan, platform: Platform) -> &'static str {
    let erases = plan.format && matches!(plan.volume.contents, Contents::Other(_));
    if erases && platform == Platform::Linux {
        "setup-erase"
    } else {
        "setup"
    }
}

/// Whether a command run as this account failed only because this account
/// may not do it without a password (Linux: polkit said no).
pub fn needs_password(e: &str) -> bool {
    e.starts_with("this account may not")
        || (e.contains("control channel cannot be reached") && e.contains("mount_users"))
}

/// What is wrong with a folder to mount a new drive at, as far as this
/// account can see: every folder above it must be root's and closed to
/// other writers (the service mounts it there as root), and a folder there
/// already must be an empty one with nothing mounted on it.
#[cfg(unix)]
fn mount_folder_problem(at: &Path) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let mut have = at;
    while std::fs::symlink_metadata(have).is_err() {
        have = have.parent().ok_or("There is no folder above it.")?;
    }
    let real = std::fs::canonicalize(have).map_err(|e| format!("{}: {e}", have.display()))?;
    let mut up = Some(real.as_path());
    while let Some(x) = up {
        let m = std::fs::metadata(x).map_err(|e| format!("{}: {e}", x.display()))?;
        if m.uid() != 0 || m.permissions().mode() & 0o022 != 0 {
            return Err(format!(
                "Only root may change the folders above a drive, and {} is not one of those: use /mnt or /srv, say.",
                x.display()
            ));
        }
        up = x.parent();
    }
    if have == at {
        let m = std::fs::symlink_metadata(at).map_err(|e| format!("{}: {e}", at.display()))?;
        if !m.is_dir() {
            return Err("That is not a folder.".into());
        }
        if std::fs::read_dir(at).map_err(|e| format!("{}: {e}", at.display()))?.next().is_some() {
            return Err("The folder is not empty.".into());
        }
        let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
        let real_at = std::fs::canonicalize(at).unwrap_or_else(|_| at.to_path_buf());
        // Spaces and the like are written as \NNN there.
        let unescape = |s: &str| s.replace("\\040", " ").replace("\\011", "\t").replace("\\134", "\\");
        if mounts.lines().filter_map(|l| l.split(' ').nth(1)).any(|m| Path::new(&unescape(m)) == real_at) {
            return Err("Something is mounted there already.".into());
        }
    }
    Ok(())
}

fn yes(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

/// The request `cachedisk setup` takes for a plan: `key = value` lines.
pub fn setup_request(plan: &Plan) -> Result<String, String> {
    let mut pairs = vec![
        ("name", plan.name.clone()),
        ("nas_portal", portal(&plan.nas.host, plan.nas.port)),
        ("nas_target", plan.volume.target.clone()),
        ("nas_serial", plan.volume.serial.clone()),
    ];
    if !plan.nas.chap_user.is_empty() {
        pairs.push(("nas_chap_user", plan.nas.chap_user.clone()));
        pairs.push(("nas_chap_secret", plan.nas.chap_secret.clone()));
    }
    pairs.extend([
        ("cache_dir", plan.cache_root.clone()),
        ("cache_size", plan.cache_size.to_string()),
        ("log_size", plan.write_log.to_string()),
        ("format", yes(plan.format).into()),
        ("erase_other_data", yes(plan.format && matches!(plan.volume.contents, Contents::Other(_))).into()),
        ("mount_at", plan.mount_at.clone()),
        ("at_startup", yes(plan.at_startup).into()),
    ]);
    if !plan.label.is_empty() {
        pairs.push(("label", plan.label.clone()));
    }
    // NTFS goes without saying (and older Windows cachedisk programs do
    // not know the key).
    if plan.file_system != FileSystem::Ntfs {
        pairs.push(("file_system", plan.file_system.request().into()));
    }
    let mut text = String::new();
    for (k, v) in pairs {
        if v.contains(['\n', '\r']) {
            return Err(format!("{k} cannot hold a line break"));
        }
        text += &format!("{k} = {v}\n");
    }
    Ok(text)
}

// ------------------------------------------------------------------ demo --

const GIB: u64 = 1 << 30;
const TIB: u64 = 1 << 40;

/// Made-up drives and disks, for trying the app: nothing on this computer
/// changes. The time can stand still (for tests and screenshots).
pub struct Demo {
    state: Mutex<DemoState>,
    fixed_time: Option<u64>,
    platform: Platform,
    /// Drives get letters.
    windows: bool,
}

struct DemoState {
    drives: Vec<DriveInfo>,
    /// When the numbers last moved on.
    last: u64,
    /// The games drive's Steam games, and how much of each is on the SSD.
    games: Vec<(Game, GameShare)>,
    /// The game the prefetch job loads, if it is one.
    prefetching: Option<u64>,
}

impl Demo {
    /// Demo drives whose numbers move on with the clock, as this system
    /// shows them.
    pub fn new() -> Demo {
        Demo::showing(Platform::this())
    }

    /// The same, as another system shows them (`--demo=linux` on Windows,
    /// say).
    pub fn showing(platform: Platform) -> Demo {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        Demo::make(now, None, platform)
    }

    /// Demo drives at a time that stands still, as a system shows them:
    /// drive letters on Windows, folders elsewhere.
    pub fn at(now: u64, platform: Platform) -> Demo {
        Demo::make(now, Some(now), platform)
    }

    fn make(now: u64, fixed_time: Option<u64>, platform: Platform) -> Demo {
        let windows = platform.letters();
        Demo {
            state: Mutex::new(DemoState {
                drives: demo_drives(now, windows),
                last: now,
                games: demo_games(now, windows),
                prefetching: None,
            }),
            fixed_time,
            platform,
            windows,
        }
    }

    /// A moment between the steps of a change, unless time stands still.
    fn pause(&self) {
        if self.fixed_time.is_none() {
            std::thread::sleep(std::time::Duration::from_millis(400));
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DemoState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Moves the numbers on: write-back drains the log, status files are
    /// rewritten.
    fn tick(&self) {
        let now = self.now();
        let mut s = self.lock();
        let dt = now.saturating_sub(s.last);
        s.last = now;
        let mut finished = false;
        for d in &mut s.drives {
            if let Some(p) = d.status.as_mut().and_then(|st| st.prefetch.as_mut()).filter(|p| p.active()) {
                p.state = "running".into();
                p.fetched = (p.fetched + p.rate.saturating_mul(dt)).min(p.total.saturating_sub(p.skipped));
                if p.done() >= p.total {
                    p.state = "done".into();
                    p.text = format!("done: {}, {} fetched, in a moment", p.label, crate::view::size(p.fetched));
                    finished = true;
                }
            }
        }
        if finished {
            if let Some(id) = s.prefetching.take() {
                for (_, share) in s.games.iter_mut().filter(|(g, _)| g.appid == id) {
                    share.on_ssd = share.on_disk;
                }
            }
        }
        for d in &mut s.drives {
            let running = d.service_state == "running";
            if let Some(st) = d.status.as_mut() {
                if running {
                    st.updated_unix = Some(now);
                    if let (Some(unsent), Some(rate)) = (st.log_unsent, st.writeback_rate) {
                        let left = unsent.saturating_sub(rate.saturating_mul(dt));
                        st.log_unsent = Some(left);
                        st.log_used = Some(left);
                        if left == 0 {
                            st.writeback_rate = Some(0);
                        }
                    }
                }
            }
        }
    }
}

impl Default for Demo {
    fn default() -> Demo {
        Demo::new()
    }
}

/// The demo's games drive's NAS volume.
const GAMES_SERIAL: &str = "6589cfc000000e7c";

/// The demo's Steam games (made-up names): the games drive's library.
fn demo_games(now: u64, windows: bool) -> Vec<(Game, GameShare)> {
    let library = if windows { r"G:\SteamLibrary" } else { "/mnt/games/SteamLibrary" };
    let sep = if windows { '\\' } else { '/' };
    // App id, name, size, last played, percent on the SSD, installed.
    type DemoGame<'a> = (u64, &'a str, u64, Option<u64>, u64, bool);
    let list: [DemoGame; 5] = [
        (2_210_430, "Skyward Raid", 166 * GIB / 10 * 9, Some(now.saturating_sub(3_600)), 12, true),
        (1_840_120, "Iron Harbor", 71 * GIB, Some(now.saturating_sub(2 * 86_400)), 100, true),
        (1_502_870, "Lumen Drift", 33 * GIB, Some(now.saturating_sub(9 * 86_400)), 41, true),
        (1_288_600, "Atlas Frontier", 92 * GIB, None, 0, true),
        (1_066_840, "Ember Hollow", 148 * GIB, Some(now.saturating_sub(40 * 86_400)), 0, false),
    ];
    list.iter()
        .map(|&(appid, name, size, last_played, pct, installed)| {
            let folder = format!("{library}{sep}steamapps{sep}common{sep}{name}");
            let on_disk = size + size / 200;
            (
                Game {
                    drive: "games".into(),
                    library: library.into(),
                    appid,
                    name: name.into(),
                    installdir: name.into(),
                    size,
                    last_played,
                    installed,
                    folders: vec![folder],
                },
                GameShare {
                    library: library.into(),
                    appid,
                    files: size / (24 << 20),
                    bytes: size,
                    on_disk,
                    on_ssd: if pct >= 100 { on_disk } else { on_disk / 100 * pct },
                    read_files: 0,
                },
            )
        })
        .collect()
}

fn demo_drives(now: u64, windows: bool) -> Vec<DriveInfo> {
    use crate::model::Volume;
    let (conf_dir, games_at, games_cache, scratch_cache) = if windows {
        (
            r"C:\ProgramData\cachedisk\",
            r"G:\",
            r"C:\ProgramData\cachedisk\games-cache.bin",
            r"D:\cachedisk\scratch-cache.bin",
        )
    } else {
        ("/etc/cachedisk/", "/mnt/games", "/var/lib/cachedisk/games-cache.bin", "/srv/fast/scratch-cache.bin")
    };
    let games = DriveInfo {
        name: "games".into(),
        service: "cachedisk-games".into(),
        service_state: "running".into(),
        pid: Some(4242),
        start_at_boot: Some(true),
        config: Some(format!("{conf_dir}games.conf")),
        status_path: Some(format!("{conf_dir}games.status")),
        status: Some(Status {
            state: "serving".into(),
            nas: Some("up".into()),
            drive: Some("logged in, disk 5".into()),
            cache_path: Some(games_cache.into()),
            nas_serial: Some(GAMES_SERIAL.into()),
            cache_size: Some(TIB),
            cache_filled: Some(TIB * 88 / 100),
            log_size: Some(32 * GIB),
            log_used: Some(1_288_490_188),
            log_unsent: Some(1_288_490_188),
            writeback_rate: Some(310 << 20),
            reads: Some(48 * GIB),
            reads_from_ssd: Some(48 * GIB * 96 / 100),
            updated_unix: Some(now),
            ..Status::default()
        }),
        volumes: vec![Volume {
            at: games_at.into(),
            label: Some("Games".into()),
            file_system: Some(if windows { "NTFS" } else { "ext4" }.into()),
            size_bytes: Some(8 * TIB),
            free_bytes: Some(8 * TIB - TIB * 11 / 10),
        }],
        ..DriveInfo::default()
    };
    // Set up from the app: this account mounts it without a prompt. The
    // games drive was set up by hand.
    let scratch = DriveInfo {
        name: "scratch".into(),
        service: "cachedisk-scratch".into(),
        service_state: "stopped".into(),
        start_at_boot: Some(false),
        mount_without_admin: true,
        config: Some(format!("{conf_dir}scratch.conf")),
        status_path: Some(format!("{conf_dir}scratch.status")),
        status: Some(Status {
            state: "stopped".into(),
            cache_path: Some(scratch_cache.into()),
            cache_size: Some(200 * GIB),
            cache_filled: Some(37 * GIB),
            log_size: Some(8 * GIB),
            log_used: Some(0),
            log_unsent: Some(0),
            updated_unix: Some(now.saturating_sub(86_400)),
            ..Status::default()
        }),
        ..DriveInfo::default()
    };
    vec![games, scratch]
}

impl Backend for Demo {
    fn drives(&self) -> Result<Vec<DriveInfo>, String> {
        self.tick();
        Ok(self.lock().drives.clone())
    }

    fn status(&self, path: &str) -> Result<Status, String> {
        self.tick();
        let s = self.lock();
        s.drives
            .iter()
            .find(|d| d.status_path.as_deref() == Some(path))
            .and_then(|d| d.status.clone())
            .ok_or_else(|| format!("no status file at {path}"))
    }

    fn local_disks(&self) -> Result<Vec<LocalDisk>, String> {
        let disk = |root: &str, label: &str, size: u64, free: u64, model: &str, bus: &str, kind: &str| LocalDisk {
            root: root.into(),
            label: label.into(),
            file_system: if self.windows { "NTFS" } else { "ext4" }.into(),
            size_bytes: size,
            free_bytes: free,
            device: String::new(),
            model: model.into(),
            bus: bus.into(),
            kind: kind.into(),
            unsuitable: (kind == "hdd").then(|| "a hard disk: too slow for a cache".to_string()),
        };
        let (c, d, e, system) =
            if self.windows { (r"C:\", r"D:\", r"E:\", "Windows") } else { ("/", "/srv/fast", "/srv/archive", "") };
        Ok(vec![
            disk(c, system, 2 * TIB, 612 * GIB, "Samsung SSD 990 PRO 2TB", "NVMe", "ssd"),
            disk(d, "Fast", TIB, 201 * GIB, "Crucial MX500 1TB", "SATA", "ssd"),
            disk(e, "Archive", 8 * TIB, TIB * 24 / 10, "WDC WD80EFZZ", "SATA", "hdd"),
        ])
    }

    fn mount(&self, d: &DriveInfo) -> Result<String, String> {
        let now = self.now();
        let mut s = self.lock();
        let drive = s.drives.iter_mut().find(|x| x.name == d.name).ok_or("no such drive")?;
        drive.service_state = "running".into();
        drive.pid = Some(5150);
        if let Some(st) = drive.status.as_mut() {
            st.state = "serving".into();
            st.nas = Some("up".into());
            st.reads = Some(0);
            st.reads_from_ssd = Some(0);
            st.writeback_rate = Some(0);
            st.updated_unix = Some(now);
        }
        if drive.volumes.is_empty() {
            drive.volumes.push(crate::model::Volume {
                at: if self.windows { r"S:\" } else { "/mnt/scratch" }.into(),
                label: Some("Scratch".into()),
                file_system: Some(if self.windows { "NTFS" } else { "ext4" }.into()),
                size_bytes: Some(2 * TIB),
                free_bytes: Some(2 * TIB - 310 * GIB),
            });
        }
        Ok(format!("{} is mounted", d.name))
    }

    fn unmount(&self, d: &DriveInfo) -> Result<String, String> {
        let mut s = self.lock();
        let drive = s.drives.iter_mut().find(|x| x.name == d.name).ok_or("no such drive")?;
        // As cachedisk does, writes not yet sent stay in the write log and go
        // to the NAS when the drive is mounted again.
        drive.service_state = "stopped".into();
        drive.pid = None;
        drive.volumes.clear();
        if let Some(st) = drive.status.as_mut() {
            st.state = "stopped".into();
            st.nas = None;
            st.writeback_rate = None;
        }
        Ok(format!("{} is unmounted", d.name))
    }

    fn allow_mount(&self, d: &DriveInfo) -> Result<String, String> {
        let mut s = self.lock();
        let drive = s.drives.iter_mut().find(|x| x.name == d.name).ok_or("no such drive")?;
        drive.mount_without_admin = true;
        Ok(format!("this account can mount and unmount the drive {} without administrator rights", d.name))
    }

    fn games(&self, d: &DriveInfo, each: &mut dyn FnMut(GameLine)) -> Result<(), String> {
        self.pause();
        let s = self.lock();
        let Some(drive) =
            s.drives.iter().find(|x| x.name == d.name && x.service_state == "running" && !x.volumes.is_empty())
        else {
            return Err(format!("no drive called {} is being served", d.name));
        };
        // As cachedisk does: only the accounts allowed to start the drive's
        // service (on Linux, those its mount_users names) may use its
        // channel, which counts what is on the SSD.
        let counted = self.platform == Platform::MacOs || drive.mount_without_admin;
        let service = drive.service.clone();
        let games: Vec<(Game, GameShare)> = s.games.iter().filter(|(g, _)| g.drive == d.name).cloned().collect();
        drop(s);
        for (g, _) in &games {
            each(GameLine::Game(g.clone()));
        }
        if !counted {
            if let Some((g, _)) = games.first() {
                let why = if self.windows {
                    format!(
                        "only administrators, and accounts allowed to start the drive's service {service}, may use \
                         its control channel; run this from an elevated prompt"
                    )
                } else {
                    "only root, the user the drive runs as and the accounts its mount_users setting names may use \
                     this drive's control channel"
                        .to_string()
                };
                each(GameLine::Note(GameNote {
                    library: Some(g.library.clone()),
                    appid: None,
                    text: format!("the drive {}'s control channel cannot be reached: {why}", d.name),
                }));
            }
        }
        for (_, share) in games.iter().filter(|_| counted) {
            each(GameLine::Share(share.clone()));
        }
        each(GameLine::Done { games: games.len() as u64 });
        Ok(())
    }

    fn prefetch(&self, d: &DriveInfo, what: &PrefetchTarget) -> Result<String, String> {
        self.pause();
        let mut s = self.lock();
        let (label, total, skipped, game) = match what {
            PrefetchTarget::Game { appid, name } => {
                let share = s.games.iter().find(|(g, _)| g.appid == *appid).map(|(_, x)| x.clone());
                let share = share.ok_or_else(|| format!("no Steam game {appid} on the drive"))?;
                (name.clone(), share.on_disk, share.on_ssd, Some(*appid))
            }
            PrefetchTarget::Folder(path) => {
                let name = path.trim_end_matches(['\\', '/']).rsplit(['\\', '/']).next().unwrap_or(path);
                (name.to_string(), 12 * GIB, 0, None)
            }
        };
        let drive = s.drives.iter_mut().find(|x| x.name == d.name).ok_or("no such drive")?;
        let st = drive.status.as_mut().ok_or("the drive is not being served")?;
        let job = st.prefetch.as_ref().map_or(1, |p| p.job + 1);
        // A quarter of it fetched, as if a moment had passed (the clock of
        // the tests stands still).
        let fetched = (total - skipped) / 4;
        st.prefetch = Some(Prefetch {
            job,
            state: "running".into(),
            label: label.clone(),
            total,
            fetched,
            skipped,
            missed: 0,
            rate: 280 << 20,
            queued: 0,
            text: format!("running: {label}"),
        });
        s.prefetching = game;
        Ok(format!("job {job} queued: {} to fetch", crate::view::size(total - skipped)))
    }

    fn cancel_prefetch(&self, d: &DriveInfo, job: u64) -> Result<String, String> {
        let mut s = self.lock();
        let p = s
            .drives
            .iter_mut()
            .find(|x| x.name == d.name)
            .and_then(|x| x.status.as_mut())
            .and_then(|st| st.prefetch.as_mut())
            .filter(|p| p.job == job && p.active());
        let Some(p) = p else { return Err(format!("there is no prefetch job {job} under way")) };
        p.state = "cancelled".into();
        p.text = format!("cancelled: {}, {} fetched", p.label, crate::view::size(p.fetched));
        s.prefetching = None;
        Ok("cancelled 1 job".into())
    }

    fn folders(&self, path: &str) -> Result<Vec<String>, String> {
        let last = path.trim_end_matches(['\\', '/']).rsplit(['\\', '/']).next().unwrap_or("");
        let s = self.lock();
        let list: Vec<String> = match last {
            "G:" | "games" => vec!["Backups".into(), "SteamLibrary".into(), "Videos".into()],
            "SteamLibrary" => vec!["steamapps".into()],
            "steamapps" => vec!["common".into(), "shadercache".into(), "workshop".into()],
            "common" => {
                let mut names: Vec<String> = s.games.iter().map(|(g, _)| g.installdir.clone()).collect();
                names.sort_by_key(|n| n.to_lowercase());
                names
            }
            "Videos" => vec!["2025".into(), "2026".into()],
            _ => Vec::new(),
        };
        Ok(list)
    }

    fn find_volumes(&self, nas: &NasAddress) -> Result<Vec<NasVolume>, String> {
        if nas.host.trim().is_empty() {
            return Err("enter the NAS's address".into());
        }
        let iqn = |n: &str| format!("iqn.2005-10.org.freenas.ctl:{n}");
        Ok(vec![
            NasVolume {
                target: iqn("media"),
                size: 4 * TIB,
                serial: "6589cfc000000a1b".into(),
                contents: Contents::Blank,
                in_use_by: None,
            },
            NasVolume {
                target: iqn("games"),
                size: 8 * TIB,
                serial: GAMES_SERIAL.into(),
                contents: Contents::Cachedisk("Games".into()),
                in_use_by: None,
            },
            NasVolume {
                target: iqn("backup"),
                size: 2 * TIB,
                serial: "6589cfc0000003f2".into(),
                contents: Contents::Other("an NTFS file system".into()),
                in_use_by: None,
            },
        ])
    }

    fn set_up(&self, plan: &Plan, progress: &dyn Fn(&str)) -> Result<String, String> {
        if self.lock().drives.iter().any(|d| d.name == plan.name) {
            return Err(format!("there is a drive called {} already", plan.name));
        }
        let mut steps: Vec<String> = vec!["Checking the request".into(), "Writing the drive's settings".into()];
        if self.windows {
            steps.push("Logging in to the volume on the NAS".into());
            if plan.format {
                steps.push("Erasing the volume and making a new cachedisk volume".into());
            }
            steps.extend([
                "Creating the cache".into(),
                "Installing and starting the drive's service".into(),
                "Letting this account mount and unmount the drive".into(),
            ]);
            steps.push(if plan.format { "Making a file system on the drive" } else { "Mounting the drive" }.into());
        } else {
            // As cachedisk setup says them on Linux.
            steps.push(format!("Logging in to {} on the NAS", plan.volume.target));
            if plan.format {
                steps.push("Erasing the volume and making a new cachedisk volume".into());
            }
            steps.push(format!("Creating the cache: {} on {}", crate::view::size(plan.cache_size), plan.cache_root));
            steps.push("Installing and starting the drive's service".into());
            if plan.format {
                steps.push(format!("Making an {} file system on the drive", plan.file_system.name()));
            }
            steps.push(format!("Mounting the drive at {}", plan.mount_at));
        }
        for step in &steps {
            progress(step);
            self.pause();
        }
        let now = self.now();
        let mut s = self.lock();
        let conf_dir = if self.windows { r"C:\ProgramData\cachedisk\" } else { "/etc/cachedisk/" };
        let cache_path = if self.windows {
            format!("{}cachedisk\\{}-cache.bin", plan.cache_root, plan.name)
        } else {
            format!("{}/cachedisk/{}-cache.bin", plan.cache_root.trim_end_matches('/'), plan.name)
        };
        s.drives.push(DriveInfo {
            name: plan.name.clone(),
            service: format!("cachedisk-{}", plan.name),
            service_state: "running".into(),
            pid: Some(6000),
            start_at_boot: Some(plan.at_startup),
            mount_without_admin: true,
            config: Some(format!("{conf_dir}{}.conf", plan.name)),
            status_path: Some(format!("{conf_dir}{}.status", plan.name)),
            status: Some(Status {
                state: "serving".into(),
                nas: Some("up".into()),
                cache_path: Some(cache_path),
                nas_serial: Some(plan.volume.serial.clone()),
                cache_size: Some(plan.cache_size),
                cache_filled: Some(0),
                log_size: Some(plan.write_log),
                log_used: Some(0),
                log_unsent: Some(0),
                writeback_rate: Some(0),
                reads: Some(0),
                reads_from_ssd: Some(0),
                updated_unix: Some(now),
                ..Status::default()
            }),
            volumes: vec![crate::model::Volume {
                at: plan.mount_at.clone(),
                label: Some(plan.label.clone()),
                file_system: Some(plan.file_system.name().into()),
                size_bytes: Some(plan.volume.size),
                free_bytes: Some(plan.volume.size - plan.volume.size / 100),
            }],
            ..DriveInfo::default()
        });
        Ok(format!("the drive {} is set up and mounted at {}", plan.name, plan.mount_at))
    }

    fn remove(&self, d: &DriveInfo, delete_cache: bool, progress: &dyn Fn(&str)) -> Result<String, String> {
        if !self.lock().drives.iter().any(|x| x.name == d.name) {
            return Err(format!("there is no drive called {}", d.name));
        }
        let mut steps = vec![];
        if d.service_state != "running" {
            steps.push("Starting the drive, to write everything back");
        }
        steps.extend(["Writing everything back to the NAS and releasing the volume", "Removing the drive's service"]);
        steps.push(if delete_cache {
            "Deleting the drive's cache and settings"
        } else {
            "Deleting the drive's settings"
        });
        for step in steps {
            progress(step);
            self.pause();
        }
        self.lock().drives.retain(|x| x.name != d.name);
        Ok(format!("the drive {} is removed; its volume on the NAS keeps everything it holds", d.name))
    }

    fn resize_cache(&self, d: &DriveInfo, change: &CacheChange, progress: &dyn Fn(&str)) -> Result<String, String> {
        let (old_path, mounted) = {
            let s = self.lock();
            let x = s.drives.iter().find(|x| x.name == d.name).ok_or(format!("there is no drive called {}", d.name))?;
            (x.status.as_ref().and_then(|st| st.cache_path.clone()).unwrap_or_default(), x.service_state == "running")
        };
        // Where cachedisk puts a cache on another file system: beside the
        // settings on the system drive, else in a folder of its own.
        let (path, root) = match &change.cache_root {
            None => (old_path.clone(), crate::view::cache_place(&old_path)),
            Some(root) => {
                let file = format!("{}-cache.bin", d.name);
                let path = if !self.windows {
                    format!("{}/cachedisk/{file}", root.trim_end_matches('/'))
                } else if root.eq_ignore_ascii_case(r"C:\") {
                    format!(r"C:\ProgramData\cachedisk\{file}")
                } else {
                    format!(r"{root}cachedisk\{file}")
                };
                (path, crate::view::short_place(root))
            }
        };
        let mut steps = vec![];
        if !mounted {
            steps.push("Starting the drive, to write everything back".to_string());
        }
        steps.push("Writing everything back to the NAS and releasing the volume".into());
        steps.push(format!("Making a new {} cache on {root}", crate::view::size(change.cache_size)));
        if mounted {
            steps.push("Mounting the drive again".into());
        }
        for step in &steps {
            progress(step);
            self.pause();
        }
        let mut s = self.lock();
        let drive = s.drives.iter_mut().find(|x| x.name == d.name).ok_or("no such drive")?;
        if let Some(st) = drive.status.as_mut() {
            st.cache_path = Some(path.clone());
            st.cache_size = Some(change.cache_size);
            st.cache_filled = Some(0);
            st.log_size = Some(change.write_log);
            st.log_used = Some(0);
            st.log_unsent = Some(0);
            st.writeback_rate = mounted.then_some(0);
        }
        if let Some(set) = drive.settings.as_mut() {
            set.cache_path = Some(path);
            set.cache_size_bytes = Some(change.cache_size);
            set.log_size_bytes = Some(change.write_log);
        }
        Ok(format!(
            "the cache of {} is now {} on {root}, empty: it fills again as the drive is used",
            d.name,
            crate::view::size(change.cache_size)
        ))
    }

    fn grow(&self, d: &DriveInfo, progress: &dyn Fn(&str)) -> Result<String, String> {
        let mounted = {
            let s = self.lock();
            let x = s.drives.iter().find(|x| x.name == d.name).ok_or(format!("there is no drive called {}", d.name))?;
            x.service_state == "running"
        };
        let mut steps = vec![];
        if mounted {
            steps.push("Unmounting the drive");
        }
        steps.extend([
            "Growing the drive to fill its volume on the NAS",
            "Mounting the drive",
            "Growing its file system",
        ]);
        if !mounted {
            steps.push("Unmounting the drive again");
        }
        for step in steps {
            progress(step);
            self.pause();
        }
        // The demo's volumes grew by half on the NAS.
        let mut s = self.lock();
        let drive = s.drives.iter_mut().find(|x| x.name == d.name).ok_or("no such drive")?;
        let mut size = None;
        for v in &mut drive.volumes {
            if let (Some(total), Some(free)) = (v.size_bytes, v.free_bytes) {
                v.size_bytes = Some(total / 2 * 3);
                v.free_bytes = Some(free + total / 2);
                size = v.size_bytes;
            }
        }
        Ok(match size {
            Some(b) => format!("the drive {} is now {}, and so is its file system", d.name, crate::view::size(b)),
            None => format!("the drive {} and its file system now fill its volume on the NAS", d.name),
        })
    }

    fn install(&self, progress: &dyn Fn(&str)) -> Result<String, String> {
        for s in [
            "Checking the files",
            r"Copying cachedisk and the app to C:\Program Files\cachedisk",
            "Adding $disk to the Start menu and to Installed apps",
        ] {
            progress(s);
            self.pause();
        }
        Ok(format!(
            r"$disk {} is installed in C:\Program Files\cachedisk, with an entry in the Start menu",
            env!("CARGO_PKG_VERSION")
        ))
    }

    fn uninstall(&self, progress: &dyn Fn(&str)) -> Result<String, String> {
        progress("Checking that no drives are left");
        self.pause();
        let names: Vec<String> = self.lock().drives.iter().map(|d| d.name.clone()).collect();
        if !names.is_empty() {
            return Err(format!(
                "remove the drives first: {} (in the app: Manage, then Remove); a drive's volume on the NAS keeps \
                 everything it holds",
                names.join(", ")
            ));
        }
        for s in ["Removing $disk from the Start menu and from Installed apps", r"Deleting C:\Program Files\cachedisk"]
        {
            progress(s);
            self.pause();
        }
        Ok("$disk is uninstalled; Windows deletes its last files when it restarts".into())
    }

    fn now(&self) -> u64 {
        self.fixed_time.unwrap_or_else(|| SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()))
    }

    fn is_demo(&self) -> bool {
        true
    }

    fn platform(&self) -> Platform {
        self.platform
    }

    fn file_systems(&self) -> Vec<FileSystem> {
        match self.platform {
            Platform::Windows => vec![FileSystem::Ntfs],
            Platform::Linux => vec![FileSystem::Ext4, FileSystem::Xfs],
            Platform::MacOs => Vec::new(),
        }
    }

    /// As on a Linux desktop of someone called alex: /mnt and /srv are
    /// root's, /mnt/games holds the games drive, /media/alex is theirs.
    fn check_mount_folder(&self, at: &str) -> Result<(), String> {
        if let Some(why) = mount_path_problem(at, Some("/home/alex")) {
            return Err(why);
        }
        if at == "/media/alex" || at.starts_with("/media/alex/") {
            return Err(
                "Only root may change the folders above a drive, and /media/alex is not one of those: use /mnt or \
                 /srv, say."
                    .into(),
            );
        }
        let s = self.lock();
        if s.drives.iter().flat_map(|d| &d.volumes).any(|v| v.at == at) || at == "/srv/fast" || at == "/srv/archive" {
            return Err("Something is mounted there already.".into());
        }
        Ok(())
    }

    fn initiator_name(&self) -> Option<String> {
        Some(
            if self.windows {
                "iqn.1991-05.com.microsoft:desktop"
            } else {
                "iqn.2026-12.local.cachedisk.client:desktop"
            }
            .into(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The app reads what the real cachedisk prints. CI builds cachedisk and
    /// names it in CACHEDISK_BIN; without it there is nothing to run.
    #[test]
    fn the_real_cachedisk_answers() {
        if std::env::var_os("CACHEDISK_BIN").is_none() {
            eprintln!("CACHEDISK_BIN is not set: no cachedisk to run");
            return;
        }
        let system = System::new();
        // No drives on a test machine, but the list must read.
        system.drives().unwrap();
        let disks = system.local_disks().unwrap();
        assert!(!disks.is_empty(), "no local disk for a cache");
        for d in &disks {
            assert!(!d.root.is_empty() && d.size_bytes > 0, "{d:?}");
        }

        // A NAS: cachedisk's RAM disk target, on a free port.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let listen = format!("127.0.0.1:{port}");
        let mut nas = Command::new(system.program())
            .args(["ram-target", "--listen", &listen, "--size", "64M", "-q"])
            .spawn()
            .unwrap();
        let up = (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            std::net::TcpStream::connect(&listen).is_ok()
        });
        let found = system.find_volumes(&NasAddress { host: "127.0.0.1".into(), port, ..NasAddress::default() });
        let _ = nas.kill();
        let _ = nas.wait();
        assert!(up, "the RAM disk target did not start");
        let found = found.unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].target, "iqn.2026-12.local.cachedisk:ramdisk");
        assert_eq!(found[0].size, 64 << 20);
        assert_eq!(found[0].serial, "CACHEDISKRAM0001");
        assert_eq!(found[0].contents, Contents::Blank);
        // Nothing listens there now.
        let e = system.find_volumes(&NasAddress { host: "127.0.0.1".into(), port, ..NasAddress::default() });
        assert!(e.unwrap_err().contains("cannot ask"));

        // A Steam library: its game with its size, then why how much of it
        // is on the SSD cannot be counted (it is on no drive cachedisk
        // serves), then the end.
        let lib = std::env::temp_dir().join(format!("cachedisk-app-steam-{}", std::process::id()));
        let game = lib.join("steamapps").join("common").join("Space War");
        std::fs::create_dir_all(&game).unwrap();
        std::fs::write(game.join("data.bin"), vec![1u8; 5000]).unwrap();
        std::fs::write(
            lib.join("steamapps").join("appmanifest_480.acf"),
            "\"AppState\"\n{\n\t\"appid\"\t\t\"480\"\n\t\"name\"\t\t\"Spacewar\"\n\t\"StateFlags\"\t\t\"4\"\n\
             \t\"installdir\"\t\t\"Space War\"\n\t\"SizeOnDisk\"\t\t\"5000\"\n}\n",
        )
        .unwrap();
        let out = Command::new(system.program()).args(["games", "--json", "--library"]).arg(&lib).output().unwrap();
        let _ = std::fs::remove_dir_all(&lib);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let lines: Vec<GameLine> =
            String::from_utf8_lossy(&out.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let GameLine::Game(g) = &lines[0] else { panic!("{lines:?}") };
        assert_eq!((g.appid, g.name.as_str(), g.size, g.installed), (480, "Spacewar", 5000, true));
        assert!(matches!(&lines[1], GameLine::Note(n) if n.library.is_some() && n.appid.is_none()), "{lines:?}");
        assert_eq!(lines.last(), Some(&GameLine::Done { games: 1 }));
        // A drive that is not being served: cachedisk says so.
        let d = DriveInfo { name: "nosuch".into(), ..DriveInfo::default() };
        let e = system.games(&d, &mut |_| {}).unwrap_err();
        assert!(e.contains("nosuch"), "{e}");
    }

    /// The way in to an elevated cachedisk (the pipe, the request, the steps
    /// and the outcome), where the tests run as an administrator, as on CI:
    /// then Windows asks nothing. cachedisk refuses both requests before it
    /// changes anything.
    #[cfg(windows)]
    #[test]
    fn requests_reach_an_elevated_cachedisk_through_the_pipe() {
        #[link(name = "shell32")]
        extern "system" {
            fn IsUserAnAdmin() -> i32;
        }
        // SAFETY: no arguments.
        let elevated = unsafe { IsUserAnAdmin() } != 0;
        if std::env::var_os("CACHEDISK_BIN").is_none() || !elevated {
            eprintln!("skipped: needs CACHEDISK_BIN and administrator rights (elevated: {elevated})");
            return;
        }
        let system = System::new();
        let steps = std::cell::RefCell::new(Vec::new());
        let plan = Plan {
            name: "pipe-test".into(),
            nas: NasAddress { host: "127.0.0.1".into(), port: 3260, ..NasAddress::default() },
            volume: NasVolume {
                target: "iqn.2026-12.test:pipe".into(),
                size: TIB,
                serial: "PIPETEST0001".into(),
                contents: Contents::Blank,
                in_use_by: None,
            },
            cache_root: r"Q:\".into(),
            cache_size: 8 * GIB,
            write_log: GIB,
            mount_at: "P:".into(),
            label: "Pipe test".into(),
            file_system: FileSystem::Ntfs,
            at_startup: false,
            format: true,
        };
        let e = system.set_up(&plan, &|s| steps.borrow_mut().push(s.to_string())).unwrap_err();
        assert!(e.contains(r"Q:\ is not one of this computer's own disks"), "{e}");
        assert_eq!(steps.borrow().as_slice(), ["Checking the request"]);
        eprintln!("setup through the pipe: {e}");

        steps.borrow_mut().clear();
        let d = DriveInfo { name: "no-such-drive".into(), ..DriveInfo::default() };
        let e = system.remove(&d, true, &|s| steps.borrow_mut().push(s.to_string())).unwrap_err();
        assert_eq!(e, "there is no drive called no-such-drive");
        assert_eq!(steps.borrow().as_slice(), ["Finding the drive"]);

        // Mount and unmount: through the pipe for a drive this account
        // needs administrator rights for, else as this account.
        for (without_admin, how) in [(false, "through the pipe"), (true, "as this account")] {
            let d = DriveInfo { mount_without_admin: without_admin, ..d.clone() };
            assert_eq!(system.mount(&d).unwrap_err(), "there is no drive called no-such-drive", "mount {how}");
            assert_eq!(system.unmount(&d).unwrap_err(), "there is no drive called no-such-drive", "unmount {how}");
        }
        assert_eq!(system.allow_mount(&d).unwrap_err(), "there is no drive called no-such-drive");

        steps.borrow_mut().clear();
        let change = CacheChange { cache_root: None, cache_size: 8 * GIB, write_log: GIB };
        let e = system.resize_cache(&d, &change, &|s| steps.borrow_mut().push(s.to_string())).unwrap_err();
        assert_eq!(e, "there is no drive called no-such-drive");
        assert_eq!(steps.borrow().as_slice(), ["Checking the request"]);

        steps.borrow_mut().clear();
        let e = system.grow(&d, &|s| steps.borrow_mut().push(s.to_string())).unwrap_err();
        assert_eq!(e, "there is no drive called no-such-drive");
        assert_eq!(steps.borrow().as_slice(), ["Finding the drive"]);

        // The cachedisk built for the tests has no app beside it: install
        // stops before it changes anything. (Uninstall is not tried: it
        // would take an installed cachedisk away.)
        steps.borrow_mut().clear();
        let e = system.install(&|s| steps.borrow_mut().push(s.to_string())).unwrap_err();
        assert!(e.starts_with("there is no cachedisk-app.exe beside "), "{e}");
        assert_eq!(steps.borrow().as_slice(), ["Checking the files"]);
    }

    #[test]
    fn the_demo_mounts_and_unmounts() {
        let demo = Demo::at(1_000, Platform::Windows);
        let drives = demo.drives().unwrap();
        assert_eq!(drives.len(), 2);
        let scratch = drives.iter().find(|d| d.name == "scratch").unwrap().clone();
        assert_eq!(scratch.service_state, "stopped");
        demo.mount(&scratch).unwrap();
        let st = demo.status(scratch.status_path.as_deref().unwrap()).unwrap();
        assert_eq!(st.state, "serving");
        demo.unmount(&scratch).unwrap();
        assert_eq!(demo.drives().unwrap()[1].service_state, "stopped");
    }

    #[test]
    fn the_demo_sends_writes_back_as_time_passes() {
        let demo = Demo::new();
        {
            let mut s = demo.lock();
            s.last -= 10;
        }
        let games = demo.drives().unwrap().remove(0);
        let st = games.status.unwrap();
        assert!(st.log_unsent.unwrap() < 1_288_490_188, "{st:?}");
    }

    #[test]
    fn a_plan_makes_a_request() {
        let plan = Plan {
            name: "media".into(),
            nas: NasAddress {
                host: "nas.local".into(),
                port: 3260,
                chap_user: "pc".into(),
                chap_secret: "abcdefghijkl".into(),
            },
            volume: NasVolume {
                target: "iqn.2005-10.org.freenas.ctl:media".into(),
                size: 4 * TIB,
                serial: "6589cfc000000a1b".into(),
                contents: Contents::Other("an NTFS file system".into()),
                in_use_by: None,
            },
            cache_root: r"D:\".into(),
            cache_size: 200 * GIB,
            write_log: 12 * GIB,
            mount_at: "M:".into(),
            label: "Media".into(),
            file_system: FileSystem::Ntfs,
            at_startup: true,
            format: true,
        };
        assert_eq!(
            setup_request(&plan).unwrap(),
            "name = media\nnas_portal = nas.local:3260\nnas_target = iqn.2005-10.org.freenas.ctl:media\n\
             nas_serial = 6589cfc000000a1b\nnas_chap_user = pc\nnas_chap_secret = abcdefghijkl\ncache_dir = D:\\\n\
             cache_size = 214748364800\nlog_size = 12884901888\nformat = yes\nerase_other_data = yes\nmount_at = M:\n\
             at_startup = yes\nlabel = Media\n"
        );
        let no_chap = Plan { nas: NasAddress { chap_user: String::new(), ..plan.nas.clone() }, ..plan.clone() };
        assert!(!setup_request(&no_chap).unwrap().contains("chap"));
        let sneaky = Plan { label: "a\nformat = yes".into(), ..plan.clone() };
        assert!(setup_request(&sneaky).unwrap_err().contains("line break"));
        // Linux: the file system goes in the request, and erasing a volume
        // that holds data is a command of its own.
        let linux = Plan {
            cache_root: "/".into(),
            mount_at: "/mnt/media".into(),
            file_system: FileSystem::Xfs,
            ..plan.clone()
        };
        let text = setup_request(&linux).unwrap();
        assert!(text.contains("cache_dir = /\n") && text.ends_with("label = Media\nfile_system = xfs\n"), "{text}");
        assert_eq!(setup_command(&linux, Platform::Linux), "setup-erase");
        assert_eq!(setup_command(&linux, Platform::Windows), "setup");
        let blank = Plan { volume: NasVolume { contents: Contents::Blank, ..linux.volume.clone() }, ..linux.clone() };
        assert_eq!(setup_command(&blank, Platform::Linux), "setup");
        let kept = Plan {
            volume: NasVolume { contents: Contents::Cachedisk("Media".into()), ..linux.volume.clone() },
            format: false,
            ..linux
        };
        assert_eq!(setup_command(&kept, Platform::Linux), "setup");
    }

    #[test]
    fn only_the_packaged_cachedisk_gets_its_own_password_prompts() {
        assert!(!packaged_prompt(Path::new("/home/me/cachedisk-v1.0.0-linux-x86_64/cachedisk")));
        assert!(!packaged_prompt(Path::new("/usr/local/bin/cachedisk")));
        assert_eq!(packaged_prompt(Path::new(PACKAGED_CACHEDISK)), Path::new(POLKIT_ACTIONS).is_file());
    }

    #[test]
    fn mount_folders_are_checked_by_their_path() {
        assert_eq!(mount_path_problem("/mnt/media", Some("/home/alex")), None);
        assert_eq!(mount_path_problem("/srv/drives/media", None), None);
        for bad in ["mnt/media", "/", "/mnt/", "/mnt//media", "/mnt/./media", "/mnt/../etc", "/mnt/50%", "/mnt/a\\b"] {
            assert!(mount_path_problem(bad, None).is_some(), "{bad}");
        }
        for system in ["/etc/media", "/usr/local/media", "/lib64/x", "/var/media", "/home/media", "/tmp/m"] {
            assert!(mount_path_problem(system, None).unwrap().contains("system's folders"), "{system}");
        }
        let home = mount_path_problem("/data/alex/drive", Some("/data/alex/")).unwrap();
        assert!(home.contains("home folder"), "{home}");
        assert_eq!(mount_path_problem("/data/alexander", Some("/data/alex")), None);
    }

    #[test]
    fn a_password_is_asked_for_only_when_this_account_may_not() {
        assert!(needs_password(
            "this account may not mount and unmount the drive media without a password (sudo cachedisk allow-mount \
             media lets it)"
        ));
        assert!(needs_password(
            "the drive media's control channel cannot be reached: only root, the user the drive runs as and the \
             accounts its mount_users setting names may use this drive's control channel"
        ));
        assert!(!needs_password("the drive media's control channel cannot be reached: the drive is not being served"));
        assert!(!needs_password("the drive is in use at /mnt/media by bash (process 12); close them and try again"));
    }

    /// What the demo shows as Linux does: folders, ext4 or XFS, and the
    /// steps of the Linux setup.
    #[test]
    fn the_demo_sets_up_as_linux_does() {
        let demo = Demo::at(1_000, Platform::Linux);
        assert_eq!(demo.platform(), Platform::Linux);
        assert_eq!(demo.file_systems(), [FileSystem::Ext4, FileSystem::Xfs]);
        assert!(demo.check_mount_folder("/mnt/media").is_ok());
        assert!(demo.check_mount_folder("/mnt/games").unwrap_err().contains("mounted there"));
        assert!(demo.check_mount_folder("/home/alex/media").unwrap_err().contains("system's folders"));
        assert!(demo.check_mount_folder("/media/alex/x").unwrap_err().contains("Only root"));
        let steps = std::cell::RefCell::new(Vec::new());
        let plan = Plan {
            name: "media".into(),
            nas: NasAddress { host: "nas".into(), port: 3260, ..NasAddress::default() },
            volume: NasVolume {
                target: "iqn.2005-10.org.freenas.ctl:media".into(),
                size: 4 * TIB,
                serial: "6589cfc000000a1b".into(),
                contents: Contents::Blank,
                in_use_by: None,
            },
            cache_root: "/srv/fast".into(),
            cache_size: 200 * GIB,
            write_log: 8 * GIB,
            mount_at: "/mnt/media".into(),
            label: "Media".into(),
            file_system: FileSystem::Xfs,
            at_startup: true,
            format: true,
        };
        demo.set_up(&plan, &|s| steps.borrow_mut().push(s.to_string())).unwrap();
        let steps = steps.into_inner();
        assert_eq!(
            steps[steps.len() - 2..],
            ["Making an XFS file system on the drive", "Mounting the drive at /mnt/media"]
        );
        let d = demo.drives().unwrap().into_iter().find(|d| d.name == "media").unwrap();
        assert_eq!(d.volumes[0].file_system.as_deref(), Some("XFS"));
        assert!(demo.initiator_name().unwrap().starts_with("iqn.2026-12.local.cachedisk.client:"));
    }

    #[test]
    fn the_demo_sets_up_and_removes_with_steps() {
        let demo = Demo::at(1_000, Platform::Windows);
        let steps = std::cell::RefCell::new(Vec::new());
        let plan = Plan {
            name: "media".into(),
            nas: NasAddress::default(),
            volume: NasVolume { size: TIB, serial: "x".into(), contents: Contents::Blank, ..NasVolume::default() },
            cache_root: r"C:\".into(),
            cache_size: 64 * GIB,
            write_log: 4 * GIB,
            mount_at: "M:".into(),
            label: "Media".into(),
            file_system: FileSystem::Ntfs,
            at_startup: true,
            format: true,
        };
        demo.set_up(&plan, &|s| steps.borrow_mut().push(s.to_string())).unwrap();
        assert!(steps.borrow().iter().any(|s| s.contains("Erasing")));
        let media = demo.drives().unwrap().into_iter().find(|d| d.name == "media").unwrap();
        steps.borrow_mut().clear();
        demo.remove(&media, true, &|s| steps.borrow_mut().push(s.to_string())).unwrap();
        assert!(steps.borrow().last().unwrap().contains("cache"));
        assert!(demo.drives().unwrap().iter().all(|d| d.name != "media"));
        assert!(demo.remove(&media, true, &|_| {}).unwrap_err().contains("no drive"));
    }

    #[test]
    fn a_cache_change_makes_a_request() {
        let change = CacheChange { cache_root: None, cache_size: 300 * GIB, write_log: 8 * GIB };
        assert_eq!(
            resize_request("scratch", &change).unwrap(),
            "name = scratch\ncache_size = 322122547200\nlog_size = 8589934592\n"
        );
        let moved = CacheChange { cache_root: Some(r"C:\".into()), write_log: 0, ..change.clone() };
        assert!(resize_request("scratch", &moved).unwrap().ends_with("log_size = 0\ncache_dir = C:\\\n"));
        let sneaky = CacheChange { cache_root: Some("C:\\\nformat = yes".into()), ..change };
        assert!(resize_request("scratch", &sneaky).unwrap_err().contains("line break"));
    }

    #[test]
    fn the_demo_resizes_a_cache_with_steps() {
        let demo = Demo::at(1_000, Platform::Windows);
        let steps = std::cell::RefCell::new(Vec::new());
        let scratch = demo.drives().unwrap().into_iter().find(|d| d.name == "scratch").unwrap();
        let change = CacheChange { cache_root: Some(r"C:\".into()), cache_size: 300 * GIB, write_log: 0 };
        let done = demo.resize_cache(&scratch, &change, &|s| steps.borrow_mut().push(s.to_string())).unwrap();
        assert_eq!(done, "the cache of scratch is now 300 GiB on C:, empty: it fills again as the drive is used");
        // Unmounted: started to write everything back, and left unmounted.
        assert_eq!(steps.borrow()[0], "Starting the drive, to write everything back");
        assert_eq!(steps.borrow().last().unwrap(), "Making a new 300 GiB cache on C:");
        let st = demo.drives().unwrap().into_iter().find(|d| d.name == "scratch").unwrap().status.unwrap();
        assert_eq!(st.cache_path.as_deref(), Some(r"C:\ProgramData\cachedisk\scratch-cache.bin"));
        assert_eq!((st.cache_size, st.cache_filled, st.log_size), (Some(300 * GIB), Some(0), Some(0)));
        // Mounted: mounted again; staying where it is.
        let games = demo.drives().unwrap().into_iter().find(|d| d.name == "games").unwrap();
        steps.borrow_mut().clear();
        let change = CacheChange { cache_root: None, cache_size: 512 * GIB, write_log: 32 * GIB };
        assert!(demo
            .resize_cache(&games, &change, &|s| steps.borrow_mut().push(s.to_string()))
            .unwrap()
            .contains("on C:"));
        assert_eq!(steps.borrow().last().unwrap(), "Mounting the drive again");
    }

    #[test]
    fn the_demo_grows_a_drive_with_steps() {
        let demo = Demo::at(1_000, Platform::Windows);
        let steps = std::cell::RefCell::new(Vec::new());
        let games = demo.drives().unwrap().into_iter().find(|d| d.name == "games").unwrap();
        let done = demo.grow(&games, &|s| steps.borrow_mut().push(s.to_string())).unwrap();
        assert_eq!(done, "the drive games is now 12 TiB, and so is its file system");
        assert_eq!(steps.borrow()[0], "Unmounting the drive");
        assert_eq!(steps.borrow().last().unwrap(), "Growing its file system");
        let games = demo.drives().unwrap().into_iter().find(|d| d.name == "games").unwrap();
        assert_eq!(games.volumes[0].size_bytes, Some(12 * TIB));
    }

    #[test]
    fn the_demo_uninstalls_once_no_drives_are_left() {
        let demo = Demo::at(1_000, Platform::Windows);
        let steps = std::cell::RefCell::new(Vec::new());
        let e = demo.uninstall(&|s| steps.borrow_mut().push(s.to_string())).unwrap_err();
        assert!(e.starts_with("remove the drives first: games, "), "{e}");
        for d in demo.drives().unwrap() {
            demo.remove(&d, true, &|_| {}).unwrap();
        }
        steps.borrow_mut().clear();
        let done = demo.uninstall(&|s| steps.borrow_mut().push(s.to_string())).unwrap();
        assert!(done.starts_with("$disk is uninstalled"), "{done}");
        assert_eq!(steps.borrow().len(), 3);
    }

    #[test]
    fn versions_are_read_from_what_cachedisk_prints() {
        assert_eq!(version_in("cachedisk 0.1.0\n").as_deref(), Some("0.1.0"));
        assert_eq!(version_in("cachedisk-app 0.1.0"), None);
        assert_eq!(version_in("cachedisk "), None);
        assert_eq!(version_in("cachedisk 0.1.0 extra"), None);
    }

    #[test]
    fn volumes_have_short_names() {
        let v = NasVolume { target: "iqn.2005-10.org.freenas.ctl:games".into(), size: 1, ..NasVolume::default() };
        assert_eq!(v.short_name(), "games");
    }
}
