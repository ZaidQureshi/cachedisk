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
    BackendKind, BackendList, Candidate, DriveInfo, DriveList, FoundContents, Game, GameLine, GameNote, GameShare,
    LocalDisk, LocalDiskList, Prefetch, Question, Status, VolumeList,
};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// The answers given on the Source step, by question key, as typed.
pub type Answers = BTreeMap<String, String>;

/// A backend's questions that go with a search or a setup request, with
/// their answers: each text question answered, and each secret that is
/// wanted (one that goes with an answered question, or one that is always
/// needed), even if it is not given yet. The same rule as `cachedisk
/// volumes`, which reads the wanted secrets from its standard input, a line
/// each, in this order.
pub fn asked<'a>(kind: &'a BackendKind, answers: &Answers) -> Vec<(&'a Question, String)> {
    let answer = |key: &str| answers.get(key).map_or("", String::as_str);
    let questions = kind.setup.as_ref().map_or(&[][..], |s| &s.questions[..]);
    let mut out = Vec::new();
    for q in questions {
        if q.secret() {
            let wanted = q.with.as_deref().map_or(q.needed, |w| !answer(w).trim().is_empty());
            if wanted {
                out.push((q, answer(&q.key).to_string()));
            }
        } else if !answer(&q.key).trim().is_empty() {
            out.push((q, answer(&q.key).trim().to_string()));
        }
    }
    out
}

/// What the Source step still lacks before volumes can be looked for: the
/// first needed question without an answer, or a wanted secret not given.
pub fn missing<'a>(kind: &'a BackendKind, answers: &Answers) -> Option<&'a Question> {
    let given = asked(kind, answers);
    let questions = kind.setup.as_ref().map_or(&[][..], |s| &s.questions[..]);
    questions.iter().find(|q| match given.iter().find(|(g, _)| g.key == q.key) {
        Some((_, v)) => v.is_empty(),
        None => q.needed && !q.secret(),
    })
}

/// `cachedisk volumes KIND --json` with the answers as options, and the
/// wanted secrets for its standard input.
pub fn volumes_command(kind: &BackendKind, answers: &Answers) -> (Vec<String>, Option<String>) {
    let mut args = vec!["volumes".to_string(), kind.name.clone(), "--json".into()];
    let mut secrets = String::new();
    for (q, v) in asked(kind, answers) {
        if q.secret() {
            secrets += &v;
            secrets.push('\n');
        } else {
            args.push(format!("--{}", q.option));
            args.push(v);
        }
    }
    (args, (!secrets.is_empty()).then_some(secrets))
}

/// A new drive, as the Add a drive steps describe it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub name: String,
    /// The backend the volume is on (`iscsi`, `disk`), and the answers its
    /// volumes were found with, in the order of its questions ([`asked`];
    /// secrets too: the request goes to cachedisk's standard input, never
    /// its command line).
    pub backend: String,
    pub answers: Vec<(String, String)>,
    /// The volume picked.
    pub volume: Candidate,
    /// The file system the cache goes on (`C:\`, `/`).
    pub cache_root: String,
    pub cache_size: u64,
    /// Fast writes (a write log on the SSD); without, writes go straight to
    /// the volume.
    pub write_log: u64,
    /// Windows: the drive letter; elsewhere the folder to mount it at.
    pub mount_at: String,
    pub label: String,
    /// The file system a new drive gets.
    pub file_system: FileSystem,
    pub at_startup: bool,
    /// Make a new $disk volume on it (erasing what the volume's `erases`
    /// says), rather than keep the $disk volume it is.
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
    /// The kinds of place a drive's volume can be (`cachedisk backends`).
    fn backends(&self) -> Result<Vec<BackendKind>, String>;
    /// What a backend finds that a drive could be set up on, with these
    /// answers to its questions (`cachedisk volumes`).
    fn find_volumes(&self, kind: &BackendKind, answers: &Answers) -> Result<VolumeList, String>;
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
}

// ---------------------------------------------------------------- system --

/// The real thing: the `cachedisk` program on this computer.
pub struct System {
    cachedisk: PathBuf,
}

impl System {
    pub fn new() -> System {
        System { cachedisk: find_cachedisk() }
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

    fn backends(&self) -> Result<Vec<BackendKind>, String> {
        let text = self.run(&["backends", "--json"])?;
        let list: BackendList =
            serde_json::from_str(&text).map_err(|e| format!("cannot read what cachedisk backends printed: {e}"))?;
        Ok(list.backends)
    }

    fn find_volumes(&self, kind: &BackendKind, answers: &Answers) -> Result<VolumeList, String> {
        // Secrets go on standard input, never on the command line.
        let (args, secrets) = volumes_command(kind, answers);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let text = self.run_with_input(&args, secrets.as_deref())?;
        serde_json::from_str(&text).map_err(|e| format!("cannot read what cachedisk volumes printed: {e}"))
    }

    fn set_up(&self, plan: &Plan, progress: &dyn Fn(&str)) -> Result<String, String> {
        let request = setup_request(plan)?;
        let command = setup_command(plan, Platform::this());
        // The drive and the volume, as the password prompt shows them (a
        // volume `volumes` gave no name is not named: setup says what it
        // needs then).
        let volume = Some(plan.volume.named.as_str()).filter(|n| !n.is_empty());
        let named: Vec<&str> = std::iter::once(plan.name.as_str()).chain(volume).collect();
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

/// The command a plan runs as: on Linux, `setup-erase` when it erases what
/// a volume holds (its password prompt says so; plain `setup` through
/// pkexec may not erase it), else `setup`.
pub fn setup_command(plan: &Plan, platform: Platform) -> &'static str {
    let erases = plan.format && plan.volume.erases.is_some() && !plan.volume.is_cachedisk();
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

/// The request `cachedisk setup` takes for a plan: `key = value` lines. The
/// volume's keys are the answers it was found with and the keys it is
/// picked by; where both name a key, the pick's wins (the export a server
/// listed, rather than the name typed).
pub fn setup_request(plan: &Plan) -> Result<String, String> {
    let mut pairs = vec![("name".to_string(), plan.name.clone()), ("backend".to_string(), plan.backend.clone())];
    let mut volume: Vec<(String, String)> = plan.answers.clone();
    for (k, v) in &plan.volume.pick {
        match volume.iter_mut().find(|(key, _)| key == k) {
            Some(e) => e.1 = v.clone(),
            None => volume.push((k.clone(), v.clone())),
        }
    }
    pairs.extend(volume);
    let mut more = vec![
        ("cache_dir", plan.cache_root.clone()),
        ("cache_size", plan.cache_size.to_string()),
        ("log_size", plan.write_log.to_string()),
        ("format", yes(plan.format).into()),
        ("erase_other_data", yes(plan.format && plan.volume.erases.is_some()).into()),
        ("mount_at", plan.mount_at.clone()),
        ("at_startup", yes(plan.at_startup).into()),
    ];
    if !plan.label.is_empty() {
        more.push(("label", plan.label.clone()));
    }
    // NTFS goes without saying (and older Windows cachedisk programs do
    // not know the key).
    if plan.file_system != FileSystem::Ntfs {
        more.push(("file_system", plan.file_system.request().into()));
    }
    pairs.extend(more.into_iter().map(|(k, v)| (k.to_string(), v)));
    let mut text = String::new();
    for (k, v) in pairs {
        if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(format!("{k:?} is not a key a request can hold"));
        }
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
const GAMES_TARGET: &str = "iqn.2005-10.org.freenas.ctl:games";
/// The demo's scratch drive's partition, on a disk of the computer.
const SCRATCH_PARTITION: &str = "3F0E9C1A-5B2D-4C8E-9F7A-1B2C3D4E5F60";

/// The backends the demo offers: what `cachedisk backends --json` prints on
/// Windows and Linux (without the settings keys, which the app does not
/// show). A test that runs the real program checks that they still match.
pub const DEMO_BACKENDS: &str = include_str!("demo-backends.json");

/// What a backend calls its volume and the place it is on, as the
/// program's status files say.
fn demo_words(backend: &str) -> (&'static str, &'static str) {
    match backend {
        "disk" => ("disk partition", "disk"),
        "nbd" => ("NBD export", "NBD server"),
        _ => ("NAS volume", "NAS"),
    }
}

/// Where a demo drive's volume is: "NAS", "disk".
fn demo_place(d: &DriveInfo) -> String {
    d.status.as_ref().and_then(|s| s.place.clone()).unwrap_or_else(|| "NAS".into())
}

/// A volume's facts in a status file, as the program writes them.
fn demo_volume(st: Status, backend: &str, volume: &str, about: &str) -> Status {
    let (noun, place) = demo_words(backend);
    Status {
        backend: Some(backend.into()),
        volume: Some(volume.into()),
        volume_about: Some(about.into()),
        noun: Some(noun.into()),
        place: Some(place.into()),
        ..st
    }
}

fn contents(kind: &str, what: &str) -> Option<FoundContents> {
    let (label, what) = if kind == "cachedisk" { (what, "") } else { ("", what) };
    Some(FoundContents { kind: kind.into(), label: label.into(), what: what.into() })
}

/// The demo's NAS: three volumes, one the games drive's.
fn demo_nas(portal: &str, windows: bool) -> VolumeList {
    let at = if portal.contains(':') { portal.to_string() } else { format!("{portal}:3260") };
    let volume = |name: &str, size: u64, serial: &str, holds: Option<FoundContents>| {
        let target = format!("iqn.2005-10.org.freenas.ctl:{name}");
        Candidate {
            pick: vec![("nas_target".into(), target.clone()), ("nas_serial".into(), serial.into())],
            named: target.clone(),
            title: target,
            detail: format!("TrueNAS iSCSI Disk, serial {serial}, at {at}"),
            size_bytes: Some(size),
            sector: Some(512),
            contents: holds,
            name: Some(name.into()),
            ..Candidate::default()
        }
    };
    VolumeList {
        backend: "iscsi".into(),
        about: vec![
            ("portal".into(), at.clone()),
            (
                "initiator".into(),
                if windows {
                    "iqn.1991-05.com.microsoft:desktop"
                } else {
                    "iqn.2026-12.local.cachedisk.client:desktop"
                }
                .into(),
            ),
        ],
        volumes: vec![
            volume("media", 4 * TIB, "6589cfc000000a1b", contents("blank", "")),
            Candidate {
                blocked: Some("the drive games uses it".into()),
                in_use_by: Some("games".into()),
                ..volume("games", 8 * TIB, GAMES_SERIAL, contents("cachedisk", "Games"))
            },
            Candidate {
                erases: Some("what it holds (an NTFS file system)".into()),
                ..volume("backup", 2 * TIB, "6589cfc0000003f2", contents("other", "an NTFS file system"))
            },
        ],
    }
}

/// The demo's disks, as `volumes disk` lists them: the disk the computer
/// runs from, which cannot be picked; a hard disk with an old backup
/// partition and free space; and a blank USB disk.
fn demo_disks(windows: bool) -> Vec<Candidate> {
    const MIB: u64 = 1 << 20;
    // An 8 TB hard disk, a 2 TB SSD and a 4 TB USB disk.
    let (hdd, ssd, usb) = (8_001_563_222_016, 2_000_398_934_016, 4_000_787_030_016);
    let backup = 3 * TIB / 2;
    let (system, data, part, external) = if windows {
        ("disk 0", "disk 1", "disk 1, partition 1", "disk 2")
    } else {
        ("/dev/nvme0n1", "/dev/sda", "/dev/sda1", "/dev/sdb")
    };
    let (ssd_about, hdd_about, usb_about) = (
        "Samsung SSD 990 PRO 2TB, NVMe SSD",
        "WDC WD80EFZZ-68BTXN0, SATA hard disk",
        "Seagate Expansion HDD, USB hard disk",
    );
    let fs = if windows { "an NTFS file system" } else { "an ext2, ext3 or ext4 file system" };
    let pick = |p: String| vec![("disk_pick".to_string(), p)];
    let size = |b: u64| crate::view::size(b);
    let whole_detail =
        |about: &str, b: u64| format!("{about}, {}: a new GPT partition table with one partition", size(b));
    let free_start = MIB + backup;
    let free_len = (hdd - MIB) / MIB * MIB - free_start;
    vec![
        Candidate {
            pick: pick("whole:nvme0n1:5e1f0a77".into()),
            title: format!("{system} (the whole disk)"),
            named: system.into(),
            detail: whole_detail(ssd_about, ssd),
            size_bytes: Some(ssd - 2 * MIB),
            sector: Some(512),
            contents: contents("other", "a GPT partition table with 4 partitions"),
            erases: Some("everything on it".into()),
            blocked: Some(format!("{system} is the disk this computer runs from, which setup never changes")),
            ..Candidate::default()
        },
        Candidate {
            pick: pick(format!("free:sda:{free_start}:{free_len}:9b31c6d2")),
            title: format!("{data} (free space from {})", size(free_start)),
            named: data.into(),
            detail: format!("{hdd_about}, {}: a new partition in free space; nothing is erased", size(hdd)),
            size_bytes: Some(free_len),
            sector: Some(512),
            contents: contents("blank", ""),
            ..Candidate::default()
        },
        Candidate {
            pick: pick("whole:sda:9b31c6d2".into()),
            title: format!("{data} (the whole disk)"),
            named: data.into(),
            detail: whole_detail(hdd_about, hdd),
            size_bytes: Some((hdd - MIB) / MIB * MIB - MIB),
            sector: Some(512),
            contents: contents("other", "a GPT partition table with 1 partition"),
            erases: Some(format!("everything on it: {part} ({fs})")),
            ..Candidate::default()
        },
        Candidate {
            pick: pick("part:sda:1:9b31c6d2".into()),
            title: part.into(),
            named: part.into(),
            detail: format!(
                "partition 1 named \"Old backups\" of {data} ({hdd_about}, {}): replaced by a new partition",
                size(hdd)
            ),
            size_bytes: Some(backup),
            sector: Some(512),
            contents: contents("other", fs),
            erases: Some(format!("the partition {part} and what it holds ({fs})")),
            ..Candidate::default()
        },
        Candidate {
            pick: pick("whole:sdb:40c2e8a1".into()),
            title: format!("{external} (the whole disk)"),
            named: external.into(),
            detail: whole_detail(usb_about, usb),
            size_bytes: Some((usb - MIB) / MIB * MIB - MIB),
            sector: Some(512),
            contents: contents("blank", ""),
            warnings: vec!["a removable disk: the drive is away while it is unplugged".into()],
            ..Candidate::default()
        },
    ]
}

/// The demo's NBD server: two exports.
fn demo_nbd(address: &str) -> VolumeList {
    let at = if address.contains(':') { address.to_string() } else { format!("{address}:10809") };
    let local = ["127.", "localhost", "[::1]", "unix:"].iter().any(|l| at.starts_with(l));
    let warnings: Vec<String> = if local {
        Vec::new()
    } else {
        vec!["NBD has no login and is not encrypted: anyone on the network who can reach the server can read and \
              change the export"
            .into()]
    };
    let export = |name: &str, size: u64, holds: Option<FoundContents>| Candidate {
        pick: vec![("nbd_export".into(), name.into())],
        title: name.into(),
        detail: format!("nbd://{at}/{name}"),
        named: format!("nbd://{at}/{name}"),
        size_bytes: Some(size),
        sector: Some(512),
        contents: holds,
        warnings: warnings.clone(),
        name: Some(name.into()),
        ..Candidate::default()
    };
    VolumeList {
        backend: "nbd".into(),
        about: Vec::new(),
        volumes: vec![
            export("vm-images", 2 * TIB, contents("blank", "")),
            Candidate {
                erases: Some("what it holds (an ext2, ext3 or ext4 file system)".into()),
                ..export("archive", 6 * TIB, contents("other", "an ext2, ext3 or ext4 file system"))
            },
        ],
    }
}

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
            cache_size: Some(TIB),
            cache_filled: Some(TIB * 88 / 100),
            log_size: Some(32 * GIB),
            log_used: Some(1_288_490_188),
            log_unsent: Some(1_288_490_188),
            writeback_rate: Some(310 << 20),
            reads: Some(48 * GIB),
            reads_from_ssd: Some(48 * GIB * 96 / 100),
            updated_unix: Some(now),
            ..demo_volume(Status::default(), "iscsi", GAMES_SERIAL, &format!("{GAMES_TARGET} at nas.local:3260"))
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
            ..demo_volume(Status::default(), "disk", SCRATCH_PARTITION, SCRATCH_PARTITION)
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

    fn backends(&self) -> Result<Vec<BackendKind>, String> {
        serde_json::from_str::<BackendList>(DEMO_BACKENDS).map(|l| l.backends).map_err(|e| e.to_string())
    }

    fn find_volumes(&self, kind: &BackendKind, answers: &Answers) -> Result<VolumeList, String> {
        let answer = |k: &str| answers.get(k).map_or("", |v| v.trim());
        if let Some(q) = missing(kind, answers) {
            return Err(format!("cachedisk volumes {} needs --{} ({})", kind.name, q.option, q.title));
        }
        self.pause();
        // A name under .invalid, kept for names that never exist, is not found.
        let address = answer(if kind.name == "nbd" { "nbd_address" } else { "nas_portal" });
        let host = address.rsplit_once(':').map_or(address, |(host, _)| host);
        if host.ends_with(".invalid") {
            return Err(format!("cannot find {host}: no such name"));
        }
        match kind.name.as_str() {
            "iscsi" => Ok(demo_nas(answer("nas_portal"), self.windows)),
            "disk" => Ok(VolumeList { backend: "disk".into(), about: Vec::new(), volumes: demo_disks(self.windows) }),
            "nbd" => Ok(demo_nbd(answer("nbd_address"))),
            other => Err(format!("the demo has no {other} volumes")),
        }
    }

    fn set_up(&self, plan: &Plan, progress: &dyn Fn(&str)) -> Result<String, String> {
        if self.lock().drives.iter().any(|d| d.name == plan.name) {
            return Err(format!("there is a drive called {} already", plan.name));
        }
        let answer = |k: &str| plan.answers.iter().find(|(key, _)| key == k).map_or("", |(_, v)| v.as_str());
        let picked = |k: &str| plan.volume.pick.iter().find(|(key, _)| key == k).map_or("", |(_, v)| v.as_str());
        // As cachedisk setup says them: the request, the settings, what the
        // backend does to reach the volume, then what every drive shares.
        let mut steps = vec!["Checking the request".to_string(), "Writing the drive's settings".to_string()];
        let (volume, about) = match plan.backend.as_str() {
            "disk" => {
                steps.push(format!("Looking at {} again", plan.volume.title));
                let id = if plan.format { "7D2B4F1E-0C3A-4E59-8B16-2F9A6C0D5E47" } else { SCRATCH_PARTITION };
                if plan.format {
                    steps.push("Making cachedisk's partition".into());
                    steps.push("Clearing the start and end of the new partition".into());
                }
                (id.to_string(), id.to_string())
            }
            "nbd" => {
                let at = answer("nbd_address");
                let at = if at.contains(':') { at.to_string() } else { format!("{at}:10809") };
                let export = picked("nbd_export");
                (format!("nbd://{at}/{export}"), format!("{export} at {at}"))
            }
            _ => {
                let target = picked("nas_target");
                steps.push(format!("Logging in to {target} on the NAS"));
                let at = answer("nas_portal");
                let at = if at.contains(':') { at.to_string() } else { format!("{at}:3260") };
                (picked("nas_serial").to_string(), format!("{target} at {at}"))
            }
        };
        if plan.format {
            steps.push("Erasing the volume and making a new cachedisk volume".into());
        }
        let root = crate::view::short_place(&plan.cache_root);
        steps.push(format!("Creating the cache: {} on {root}", crate::view::size(plan.cache_size)));
        steps.push("Installing and starting the drive's service".into());
        if self.windows {
            steps.push("Letting this account mount and unmount the drive".into());
            steps.push(if plan.format {
                format!("Making a file system on the drive, at {}", plan.mount_at)
            } else {
                format!("Mounting the drive at {}", plan.mount_at)
            });
        } else {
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
        let size = plan.volume.size_bytes.unwrap_or(TIB);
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
                cache_size: Some(plan.cache_size),
                cache_filled: Some(0),
                log_size: Some(plan.write_log),
                log_used: Some(0),
                log_unsent: Some(0),
                writeback_rate: Some(0),
                reads: Some(0),
                reads_from_ssd: Some(0),
                updated_unix: Some(now),
                ..demo_volume(Status::default(), &plan.backend, &volume, &about)
            }),
            volumes: vec![crate::model::Volume {
                at: plan.mount_at.clone(),
                label: Some(plan.label.clone()),
                file_system: Some(plan.file_system.name().into()),
                size_bytes: Some(size),
                free_bytes: Some(size - size / 100),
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
        let place = demo_place(d);
        let write_back = format!("Writing everything back to the {place} and releasing the volume");
        steps.extend([write_back.as_str(), "Removing the drive's service"]);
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
        Ok(format!("the drive {} is removed; its volume on the {place} keeps everything it holds", d.name))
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
        steps.push(format!("Writing everything back to the {} and releasing the volume", demo_place(d)));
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
        let growing = format!("Growing the drive to fill its volume on the {}", demo_place(d));
        steps.extend([growing.as_str(), "Mounting the drive", "Growing its file system"]);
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
            None => format!("the drive {} and its file system now fill its volume on the {}", d.name, demo_place(d)),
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
        let kinds = system.backends().unwrap();
        let iscsi = kinds.iter().find(|k| k.name == "iscsi").unwrap();
        let answers = Answers::from([("nas_portal".to_string(), listen.clone())]);
        let found = system.find_volumes(iscsi, &answers);
        let _ = nas.kill();
        let _ = nas.wait();
        assert!(up, "the RAM disk target did not start");
        let found = found.unwrap().volumes;
        assert_eq!(found.len(), 1, "{found:?}");
        let v = &found[0];
        assert_eq!(v.title, "iqn.2026-12.local.cachedisk:ramdisk");
        assert_eq!(v.size_bytes, Some(64 << 20));
        assert!(v.pick.contains(&("nas_serial".to_string(), "CACHEDISKRAM0001".to_string())), "{:?}", v.pick);
        assert!(v.is_blank() && v.usable(), "{v:?}");
        assert_eq!(v.name.as_deref(), Some("ramdisk"));
        // Nothing listens there now.
        let e = system.find_volumes(iscsi, &answers);
        assert!(e.unwrap_err().contains("cannot ask"));
        // A CHAP secret goes on standard input; one the NAS cannot take is
        // refused before any login.
        let mut chap = answers.clone();
        chap.extend([("nas_chap_user".to_string(), "pc".to_string()), ("nas_chap_secret".into(), "short".into())]);
        let e = system.find_volumes(iscsi, &chap).unwrap_err();
        assert!(e.contains("12 to 16"), "{e}");
        // This computer's disks, which take no answers (macOS sets no disk
        // drive up yet).
        if let Some(disk) = kinds.iter().find(|k| k.name == "disk" && k.setup.is_some()) {
            system.find_volumes(disk, &Answers::new()).unwrap();
        }
        // The demo offers what the program does.
        let names: Vec<&str> = kinds.iter().map(|k| k.name.as_str()).collect();
        assert_eq!(names, ["iscsi", "disk", "nbd", "file"]);
        if cfg!(any(windows, target_os = "linux")) {
            let demo = serde_json::from_str::<BackendList>(DEMO_BACKENDS).unwrap().backends;
            assert_eq!(kinds, demo, "app/src/demo-backends.json is not what cachedisk backends --json prints");
        }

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
            backend: "iscsi".into(),
            answers: vec![("nas_portal".into(), "127.0.0.1:3260".into())],
            volume: Candidate {
                pick: vec![
                    ("nas_target".into(), "iqn.2026-12.test:pipe".into()),
                    ("nas_serial".into(), "PIPETEST0001".into()),
                ],
                // As `volumes iscsi` names it: the target.
                named: "iqn.2026-12.test:pipe".into(),
                size_bytes: Some(TIB),
                contents: contents("blank", ""),
                ..Candidate::default()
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
            backend: "iscsi".into(),
            answers: vec![
                ("nas_portal".into(), "nas.local".into()),
                ("nas_chap_user".into(), "pc".into()),
                ("nas_chap_secret".into(), "abcdefghijkl".into()),
            ],
            volume: Candidate {
                pick: vec![
                    ("nas_target".into(), "iqn.2005-10.org.freenas.ctl:media".into()),
                    ("nas_serial".into(), "6589cfc000000a1b".into()),
                ],
                size_bytes: Some(4 * TIB),
                contents: contents("other", "an NTFS file system"),
                erases: Some("what it holds (an NTFS file system)".into()),
                ..Candidate::default()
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
            "name = media\nbackend = iscsi\nnas_portal = nas.local\nnas_chap_user = pc\nnas_chap_secret = abcdefghijkl\n\
             nas_target = iqn.2005-10.org.freenas.ctl:media\nnas_serial = 6589cfc000000a1b\ncache_dir = D:\\\n\
             cache_size = 214748364800\nlog_size = 12884901888\nformat = yes\nerase_other_data = yes\nmount_at = M:\n\
             at_startup = yes\nlabel = Media\n"
        );
        // A blank volume: nothing to erase.
        let blank = Candidate { contents: contents("blank", ""), erases: None, ..plan.volume.clone() };
        let r = setup_request(&Plan { volume: blank, ..plan.clone() }).unwrap();
        assert!(r.contains("\nformat = yes\nerase_other_data = no\n"), "{r}");
        // The pick's keys win over the answers': the export the server
        // listed (its default one), not the name typed.
        let nbd = Plan {
            backend: "nbd".into(),
            answers: vec![("nbd_address".into(), "192.0.2.7".into()), ("nbd_export".into(), "typed".into())],
            volume: Candidate { pick: vec![("nbd_export".into(), String::new())], ..Candidate::default() },
            format: false,
            ..plan.clone()
        };
        let r = setup_request(&nbd).unwrap();
        assert!(r.starts_with("name = media\nbackend = nbd\nnbd_address = 192.0.2.7\nnbd_export = \ncache_dir"), "{r}");
        assert!(r.contains("\nformat = no\nerase_other_data = no\n"), "{r}");
        let sneaky = Plan { label: "a\nformat = yes".into(), ..plan.clone() };
        assert!(setup_request(&sneaky).unwrap_err().contains("line break"));
        let odd = Plan { answers: vec![("a = b".into(), "c".into())], ..plan.clone() };
        assert!(setup_request(&odd).unwrap_err().contains("not a key"));
        // Linux: the file system goes in the request, and erasing what a
        // volume holds is a command of its own.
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
        let blank = Plan {
            volume: Candidate { contents: contents("blank", ""), erases: None, ..linux.volume.clone() },
            ..linux.clone()
        };
        assert_eq!(setup_command(&blank, Platform::Linux), "setup");
        let kept = Plan {
            volume: Candidate {
                contents: Some(FoundContents { kind: "cachedisk".into(), label: "Media".into(), what: String::new() }),
                erases: None,
                ..linux.volume.clone()
            },
            format: false,
            ..linux.clone()
        };
        assert_eq!(setup_command(&kept, Platform::Linux), "setup");
        // A disk's partition that holds data is erased the same way; its
        // free space is not.
        let partition = Plan {
            backend: "disk".into(),
            answers: Vec::new(),
            volume: Candidate {
                pick: vec![("disk_pick".into(), "part:sdb:1:2963cf91".into())],
                erases: Some("the partition /dev/sdb1 and what it holds".into()),
                ..Candidate::default()
            },
            ..linux.clone()
        };
        assert_eq!(setup_command(&partition, Platform::Linux), "setup-erase");
        let free = Plan { volume: Candidate { erases: None, ..partition.volume.clone() }, ..partition };
        assert_eq!(setup_command(&free, Platform::Linux), "setup");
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
        let kinds = serde_json::from_str::<BackendList>(DEMO_BACKENDS).unwrap().backends;
        let iscsi = kinds.iter().find(|k| k.name == "iscsi").unwrap();
        let answers: Answers = [("nas_portal".to_string(), "nas".to_string())].into_iter().collect();
        let found = demo.find_volumes(iscsi, &answers).unwrap();
        let initiator = found.about.iter().find(|(k, _)| k == "initiator").map(|(_, v)| v.as_str());
        assert!(initiator.unwrap().starts_with("iqn.2026-12.local.cachedisk.client:"), "{:?}", found.about);
        let steps = std::cell::RefCell::new(Vec::new());
        let plan = Plan {
            name: "media".into(),
            backend: "iscsi".into(),
            answers: vec![("nas_portal".into(), "nas".into())],
            volume: Candidate {
                pick: vec![
                    ("nas_target".into(), "iqn.2005-10.org.freenas.ctl:media".into()),
                    ("nas_serial".into(), "6589cfc000000a1b".into()),
                ],
                title: "iqn.2005-10.org.freenas.ctl:media".into(),
                size_bytes: Some(4 * TIB),
                contents: contents("blank", ""),
                ..Candidate::default()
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
    }

    #[test]
    fn questions_become_options_and_secrets() {
        let kinds = serde_json::from_str::<BackendList>(DEMO_BACKENDS).unwrap().backends;
        let kind = |n: &str| kinds.iter().find(|k| k.name == n).unwrap();
        let a = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Answers>();
        let iscsi = kind("iscsi");
        assert_eq!(missing(iscsi, &a(&[])).map(|q| q.key.as_str()), Some("nas_portal"));
        let (args, secrets) = volumes_command(iscsi, &a(&[("nas_portal", " nas.local ")]));
        assert_eq!(args, ["volumes", "iscsi", "--json", "--nas-portal", "nas.local"]);
        assert_eq!(secrets, None);
        // A user name wants its secret, which goes on standard input.
        let no_secret = a(&[("nas_portal", "nas.local"), ("nas_chap_user", "pc"), ("nas_chap_secret", "")]);
        assert_eq!(missing(iscsi, &no_secret).map(|q| q.key.as_str()), Some("nas_chap_secret"));
        let full = a(&[("nas_portal", "nas.local"), ("nas_chap_user", "pc"), ("nas_chap_secret", " abcdefghijkl")]);
        assert!(missing(iscsi, &full).is_none());
        let (args, secrets) = volumes_command(iscsi, &full);
        assert_eq!(args, ["volumes", "iscsi", "--json", "--nas-portal", "nas.local", "--nas-chap-user", "pc"]);
        assert_eq!(secrets.as_deref(), Some(" abcdefghijkl\n"), "a secret is sent as typed");
        // A secret without its user name is not sent.
        let (_, secrets) = volumes_command(iscsi, &a(&[("nas_portal", "n"), ("nas_chap_secret", "abcdefghijkl")]));
        assert_eq!(secrets, None);
        // The disk backend asks nothing; the file backend is set up by hand.
        assert!(missing(kind("disk"), &a(&[])).is_none());
        assert_eq!(volumes_command(kind("disk"), &a(&[])).0, ["volumes", "disk", "--json"]);
        assert!(kind("file").setup.is_none());
        let nbd = volumes_command(kind("nbd"), &a(&[("nbd_address", "192.0.2.7"), ("nbd_export", "")])).0;
        assert_eq!(nbd, ["volumes", "nbd", "--json", "--nbd-address", "192.0.2.7"]);
    }

    #[test]
    fn volume_lists_keep_their_order() {
        let text = r#"{"backend": "iscsi", "about": {"portal": "192.0.2.10:3260", "initiator": "iqn.x:pc"},
            "volumes": [{"pick": {"nas_target": "iqn.x:media", "nas_serial": "6589"}, "title": "iqn.x:media",
            "detail": "d", "size_bytes": 4398046511104, "sector": 512, "contents": {"kind": "cachedisk",
            "label": "Media", "uuid": "u", "dirty": false}, "contents_error": null, "erases": null,
            "warnings": ["not thin"], "blocked": null, "in_use_by": null, "name": "media"}]}"#;
        let l: VolumeList = serde_json::from_str(text).unwrap();
        assert_eq!(l.about[0], ("portal".to_string(), "192.0.2.10:3260".to_string()));
        let v = &l.volumes[0];
        assert_eq!(
            v.pick,
            [("nas_target".to_string(), "iqn.x:media".to_string()), ("nas_serial".into(), "6589".into())]
        );
        assert!(v.is_cachedisk() && v.usable() && !v.is_blank());
        assert_eq!((v.size_bytes, v.name.as_deref(), v.warnings.len()), (Some(4 * TIB), Some("media"), 1));
    }

    #[test]
    fn the_demo_sets_up_and_removes_with_steps() {
        let demo = Demo::at(1_000, Platform::Windows);
        let steps = std::cell::RefCell::new(Vec::new());
        let plan = Plan {
            name: "media".into(),
            backend: "iscsi".into(),
            answers: vec![("nas_portal".into(), "nas.local".into())],
            volume: demo_nas("nas.local", true).volumes.remove(0),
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
        assert!(steps.borrow().iter().any(|s| s == "Logging in to iqn.2005-10.org.freenas.ctl:media on the NAS"));
        let media = demo.drives().unwrap().into_iter().find(|d| d.name == "media").unwrap();
        let about = "iqn.2005-10.org.freenas.ctl:media at nas.local:3260".to_string();
        assert_eq!(media.volume(), Some(("NAS volume".into(), about)));
        steps.borrow_mut().clear();
        demo.remove(&media, true, &|s| steps.borrow_mut().push(s.to_string())).unwrap();
        assert!(steps.borrow().last().unwrap().contains("cache"));
        assert!(demo.drives().unwrap().iter().all(|d| d.name != "media"));
        assert!(demo.remove(&media, true, &|_| {}).unwrap_err().contains("no drive"));

        // A drive in the sample disk's free space.
        let free = demo_disks(true).into_iter().find(|c| c.title.contains("free space")).unwrap();
        let plan = Plan { name: "big".into(), backend: "disk".into(), answers: Vec::new(), volume: free, ..plan };
        steps.borrow_mut().clear();
        demo.set_up(&plan, &|s| steps.borrow_mut().push(s.to_string())).unwrap();
        assert!(steps.borrow().iter().any(|s| s == "Making cachedisk's partition"), "{:?}", steps.borrow());
        let big = demo.drives().unwrap().into_iter().find(|d| d.name == "big").unwrap();
        assert_eq!(big.volume().unwrap().0, "disk partition");
        assert_eq!(big.backend(), Some("disk"));
        steps.borrow_mut().clear();
        let done = demo.remove(&big, false, &|s| steps.borrow_mut().push(s.to_string())).unwrap();
        assert!(steps.borrow().iter().any(|s| s == "Writing everything back to the disk and releasing the volume"));
        assert!(done.ends_with("its volume on the disk keeps everything it holds"), "{done}");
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
    fn the_demo_finds_volumes_for_each_backend() {
        let demo = Demo::at(1_000, Platform::Windows);
        let kinds = demo.backends().unwrap();
        let kind = |n: &str| kinds.iter().find(|k| k.name == n).unwrap();
        let none = Answers::new();
        assert!(demo.find_volumes(kind("iscsi"), &none).unwrap_err().contains("--nas-portal"));
        let nas =
            demo.find_volumes(kind("iscsi"), &Answers::from([("nas_portal".into(), "nas.local".into())])).unwrap();
        assert_eq!(nas.volumes.iter().filter(|v| v.usable()).count(), 2);
        assert_eq!(nas.volumes[1].in_use_by.as_deref(), Some("games"));
        let disks = demo.find_volumes(kind("disk"), &none).unwrap().volumes;
        assert!(disks[0].blocked.as_deref().unwrap().contains("runs from"));
        assert!(disks.iter().any(|d| d.is_blank() && d.usable()));
        assert!(disks.iter().any(|d| d.erases.is_some() && d.usable()));
        assert!(disks.iter().any(|d| !d.warnings.is_empty()));
        let linux = Demo::at(1_000, Platform::Linux).find_volumes(kind("disk"), &none).unwrap().volumes;
        assert_eq!(linux[1].title, "/dev/sda (free space from 1.5 TiB)");
        let nbd = demo.find_volumes(kind("nbd"), &Answers::from([("nbd_address".into(), "192.0.2.7".into())])).unwrap();
        assert!(nbd.volumes.iter().all(|v| v.warnings[0].contains("not encrypted")));
        let local =
            demo.find_volumes(kind("nbd"), &Answers::from([("nbd_address".into(), "127.0.0.1".into())])).unwrap();
        assert!(local.volumes.iter().all(|v| v.warnings.is_empty()));
    }
}
