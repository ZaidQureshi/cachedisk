//! The window: the Drives screen, Add a drive (five steps), Manage, and
//! Uninstall (which Installed apps opens).
//!
//! Everything slow (running cachedisk, waiting for the system's permission
//! prompt) happens on threads of its own; the window keeps drawing, and
//! picks the answers up as they come.

use crate::backend::{
    asked, missing, setup_command, Answers, Backend, CacheChange, FileSystem, Install, Plan, Platform, PrefetchTarget,
    TrayState,
};
use crate::icon;
use crate::model::{
    BackendKind, Candidate, DriveInfo, DriveList, Game, GameLine, GameNote, GameShare, LocalDisk, Status, VolumeList,
};
use crate::theme;
use crate::view::{self, drive_view, Bar, DriveView, Health};
use eframe::egui::{
    self, Align, Button, Checkbox, Color32, ComboBox, Frame, Layout, Margin, RadioButton, Rect, RichText, Sense,
    Slider, Stroke, TextEdit, Theme, Ui, UiBuilder,
};
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

const GIB: u64 = 1 << 30;
/// The widest the content gets; wider windows centre it.
const COLUMN: f32 = 780.0;

/// Work done off the drawing thread.
enum Job {
    Drives,
    Statuses(Vec<(String, String)>),
    LocalDisks,
    Mount(DriveInfo),
    Unmount(DriveInfo),
    /// Stop asking for administrator permission to mount and unmount it.
    AllowMount(DriveInfo),
    /// The kinds of place a drive can be kept on (`cachedisk backends`).
    Backends,
    /// What a backend finds with these answers (`cachedisk volumes`).
    FindVolumes(Box<BackendKind>, Answers),
    SetUp(Box<Plan>),
    /// Remove the drive; and its cache?
    Remove(Box<DriveInfo>, bool),
    ResizeCache(Box<DriveInfo>, CacheChange),
    Grow(Box<DriveInfo>),
    InstallState,
    /// Install; and show the icon by the clock?
    Install(bool),
    Uninstall,
    /// Move the drives set up by nasdisk to cachedisk.
    Migrate,
    /// The icon by the clock: its settings, read again.
    Tray,
    ShowTray(bool),
    TrayNotify(bool),
    /// The Steam games on a drive, line by line.
    Games(Box<DriveInfo>),
    /// Prefetch a game or a folder of the drive.
    Prefetch(Box<DriveInfo>, PrefetchTarget),
    /// Cancel the drive's prefetch job.
    CancelPrefetch(Box<DriveInfo>, u64),
    /// The folders in a folder (Prefetch a folder).
    Folders(String),
}

/// What comes back.
enum Reply {
    Drives(Result<DriveList, String>),
    Statuses(Vec<(String, Result<Status, String>)>),
    LocalDisks(Result<Vec<LocalDisk>, String>),
    Changed {
        drive: String,
        result: Result<String, String>,
    },
    Backends(Result<Vec<BackendKind>, String>),
    Volumes(Result<VolumeList, String>),
    SetUp(Result<String, String>),
    Removed {
        drive: String,
        result: Result<String, String>,
    },
    Resized {
        drive: String,
        result: Result<String, String>,
    },
    Grown {
        drive: String,
        result: Result<String, String>,
    },
    InstallState(Option<Install>),
    Installed(Result<String, String>),
    Uninstalled(Result<String, String>),
    Migrated(Result<String, String>),
    /// The icon by the clock's settings: read again, or after a change
    /// (and why the change failed).
    Tray {
        state: Option<TrayState>,
        change: bool,
        failed: Option<String>,
    },
    /// A step of a set up, remove, resize, grow, install, uninstall or
    /// migrate has started.
    Progress(String),
    /// A line of a drive's game list.
    Game {
        drive: String,
        line: GameLine,
    },
    /// The game list is complete (or could not be made).
    GamesDone {
        drive: String,
        result: Result<(), String>,
    },
    /// A prefetch was asked for, or cancelled.
    Prefetched {
        drive: String,
        result: Result<String, String>,
    },
    Folders {
        path: String,
        result: Result<Vec<String>, String>,
    },
}

fn run_job(b: &dyn Backend, job: Job, progress: &dyn Fn(&str), send: &dyn Fn(Reply)) -> Reply {
    match job {
        Job::Drives => Reply::Drives(b.drive_list()),
        Job::Statuses(list) => Reply::Statuses(list.into_iter().map(|(name, path)| (name, b.status(&path))).collect()),
        Job::LocalDisks => Reply::LocalDisks(b.local_disks()),
        Job::Mount(d) => Reply::Changed { result: b.mount(&d), drive: d.name },
        Job::Unmount(d) => Reply::Changed { result: b.unmount(&d), drive: d.name },
        Job::AllowMount(d) => Reply::Changed { result: b.allow_mount(&d), drive: d.name },
        Job::Backends => Reply::Backends(b.backends()),
        Job::FindVolumes(kind, answers) => Reply::Volumes(b.find_volumes(&kind, &answers)),
        Job::SetUp(plan) => Reply::SetUp(b.set_up(&plan, progress)),
        Job::Remove(d, delete_cache) => Reply::Removed { result: b.remove(&d, delete_cache, progress), drive: d.name },
        Job::ResizeCache(d, change) => Reply::Resized { result: b.resize_cache(&d, &change, progress), drive: d.name },
        Job::Grow(d) => Reply::Grown { result: b.grow(&d, progress), drive: d.name },
        Job::InstallState => Reply::InstallState(b.install_state()),
        Job::Install(tray) => Reply::Installed(b.install(progress).map(|done| match tray {
            false => done,
            true => match b.show_tray(true) {
                Ok(()) => format!("{done}; its icon is by the clock"),
                Err(e) => format!("{done}; its icon by the clock did not start: {e}"),
            },
        })),
        Job::Uninstall => Reply::Uninstalled(b.uninstall(progress)),
        Job::Migrate => Reply::Migrated(b.migrate(progress)),
        Job::Tray => Reply::Tray { state: b.tray_state(), change: false, failed: None },
        Job::ShowTray(on) => {
            let failed = b.show_tray(on).err();
            Reply::Tray { state: b.tray_state(), change: true, failed }
        }
        Job::TrayNotify(on) => {
            let failed = b.tray_notify(on).err();
            Reply::Tray { state: b.tray_state(), change: true, failed }
        }
        Job::Games(d) => {
            let drive = d.name.clone();
            let result = b.games(&d, &mut |line| send(Reply::Game { drive: drive.clone(), line }));
            Reply::GamesDone { drive, result }
        }
        Job::Prefetch(d, what) => Reply::Prefetched { result: b.prefetch(&d, &what), drive: d.name },
        Job::CancelPrefetch(d, job) => Reply::Prefetched { result: b.cancel_prefetch(&d, job), drive: d.name },
        Job::Folders(path) => Reply::Folders { result: b.folders(&path), path },
    }
}

/// Runs jobs on threads of their own, or (for tests) at once.
struct Worker {
    backend: Arc<dyn Backend>,
    tx: Sender<Reply>,
    rx: Receiver<Reply>,
    threads: bool,
    ctx: Option<egui::Context>,
}

impl Worker {
    fn send(&self, job: Job) {
        let (backend, tx, ctx) = (self.backend.clone(), self.tx.clone(), self.ctx.clone());
        let work = move || {
            let send = |reply: Reply| {
                let _ = tx.send(reply);
                if let Some(c) = &ctx {
                    c.request_repaint();
                }
            };
            let say = |step: &str| send(Reply::Progress(step.to_string()));
            let reply = run_job(&*backend, job, &say, &send);
            send(reply);
        };
        if self.threads {
            std::thread::spawn(work);
        } else {
            work();
        }
    }
}

/// Which screen is showing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Screen {
    Drives,
    Add,
    /// Manage the drive of this name.
    Manage(String),
    /// Take cachedisk off this computer (Installed apps opens the app here).
    Uninstall,
}

/// What a button on a card asks for.
enum Action {
    Mount(String),
    Unmount(String),
    Manage(String),
}

/// The Add a drive steps' answers.
struct Wizard {
    step: usize,
    /// The kinds of place cachedisk can keep a drive on, once it has said.
    backends: Option<Result<Vec<BackendKind>, String>>,
    /// The one picked, by name.
    backend: Option<String>,
    /// The answers typed to the backends' questions, by key (each backend
    /// has keys of its own).
    answers: Answers,
    finding: bool,
    /// The search under way: its backend, and its answers in the order of
    /// the questions.
    searching: Option<(BackendKind, Vec<(String, String)>)>,
    /// What the last search found.
    found: Option<Found>,
    volume: Option<usize>,
    erase_ok: bool,
    cache_disk: Option<usize>,
    cache_gib: u64,
    /// The volume `cache_gib` was first chosen for.
    cache_sized_for: Option<usize>,
    fast_writes: bool,
    log: LogSize,
    name: String,
    mount_at: String,
    label: String,
    /// The file system a new drive gets (Linux: ext4 or XFS).
    file_system: Option<FileSystem>,
    /// The folder last checked, and what is wrong with it (Linux, macOS).
    folder_check: Option<(String, Result<(), String>)>,
    at_startup: bool,
    setting_up: bool,
    error: Option<String>,
}

impl Default for Wizard {
    fn default() -> Wizard {
        Wizard {
            step: 0,
            backends: None,
            backend: None,
            answers: Answers::new(),
            finding: false,
            searching: None,
            found: None,
            volume: None,
            erase_ok: false,
            cache_disk: None,
            cache_gib: 0,
            cache_sized_for: None,
            fast_writes: true,
            log: LogSize::Suggested,
            name: String::new(),
            mount_at: String::new(),
            label: String::new(),
            file_system: None,
            folder_check: None,
            at_startup: true,
            setting_up: false,
            error: None,
        }
    }
}

/// What a search for volumes found, with the backend and the answers it was
/// made with: a plan names the volume by them.
#[derive(Clone)]
struct Found {
    kind: BackendKind,
    answers: Vec<(String, String)>,
    list: VolumeList,
}

impl Found {
    fn get(&self, i: Option<usize>) -> Option<&Candidate> {
        self.list.volumes.get(i?)
    }
}

const STEPS: [&str; 5] = ["Source", "Volume", "Cache", "Drive", "Review"];

/// Remove, asked for on the Manage screen.
struct Removal {
    name: String,
    delete_cache: bool,
    running: bool,
    error: Option<String>,
    /// Scrolled into view already.
    shown: bool,
}

/// Resize the cache, asked for on the Manage screen.
struct Resizing {
    name: String,
    /// Where the new cache goes: an index into the local disks, once they
    /// are listed.
    disk: Option<usize>,
    cache_gib: u64,
    fast_writes: bool,
    log: LogSize,
    running: bool,
    error: Option<String>,
    /// Scrolled into view already.
    shown: bool,
}

/// Grow the drive, asked for on the Manage screen.
struct Growing {
    name: String,
    running: bool,
    error: Option<String>,
    /// Scrolled into view already.
    shown: bool,
}

/// Installing or uninstalling cachedisk: under way, failed, or done.
#[derive(Default)]
struct AppChange {
    running: bool,
    error: Option<String>,
    /// What it said, once it is done.
    done: Option<String>,
}

/// A drive's Steam games, as `cachedisk games` lists them.
#[derive(Default)]
struct GameList {
    /// Still coming.
    loading: bool,
    games: Vec<Game>,
    /// How much of each is on the SSD, by library and app id.
    shares: HashMap<(String, u64), GameShare>,
    /// What cachedisk could not find out.
    notes: Vec<GameNote>,
    error: Option<String>,
    /// Why the last prefetch or cancel failed.
    failed: Option<String>,
    /// The list being made again, shown once it is complete.
    next: Option<Box<GameList>>,
}

impl GameList {
    /// Where new lines go: the list being made again, if there is one.
    fn target(&mut self) -> &mut GameList {
        match self.next {
            Some(ref mut n) => n,
            None => self,
        }
    }
}

/// The folder list of Prefetch a folder.
struct Picker {
    drive: String,
    /// The drive's file system: the list goes no higher.
    root: String,
    path: String,
    folders: Option<Result<Vec<String>, String>>,
}

/// A line under the top bar: what the last change did.
struct Message {
    text: String,
    error: bool,
}

/// The app.
pub struct App {
    worker: Worker,
    demo: bool,
    /// Which system's screens it shows.
    platform: Platform,
    /// Drives get letters (Windows) rather than folders.
    windows: bool,
    /// The file systems a new drive can get, the usual one first (looked
    /// at again as Add a drive opens).
    file_systems: Vec<FileSystem>,
    /// Whether setup may erase a volume that holds data from here (looked
    /// at again as Add a drive opens).
    may_erase: bool,
    /// Refresh by itself (off in tests, where time stands still).
    live: bool,
    drives: Vec<DriveInfo>,
    /// The drives set up while cachedisk was called nasdisk, still to move.
    nasdisk_drives: Vec<String>,
    /// Moving them: under way, or failed.
    migrating: AppChange,
    loaded: bool,
    error: Option<String>,
    local_disks: Option<Result<Vec<LocalDisk>, String>>,
    pub screen: Screen,
    /// Drives with a change on its way.
    busy: HashSet<String>,
    message: Option<Message>,
    drives_pending: bool,
    statuses_pending: bool,
    next_drives: f64,
    next_statuses: f64,
    wizard: Wizard,
    /// The steps of the set up or remove under way, or of the last one.
    progress: Vec<String>,
    removal: Option<Removal>,
    resizing: Option<Resizing>,
    growing: Option<Growing>,
    /// Where cachedisk is installed, once asked.
    install: Option<Install>,
    install_asked: bool,
    /// Not now: no Install card until the app opens again.
    install_hidden: bool,
    installing: AppChange,
    /// Install shows the icon by the clock too (the box on the Install
    /// card).
    install_tray: bool,
    uninstalling: AppChange,
    /// The Uninstall screen was shown: the Drives screen leads back to it.
    uninstall_seen: bool,
    /// The icon by the clock's settings, where the window offers them.
    tray: Option<TrayState>,
    /// A change to them is on its way.
    tray_pending: bool,
    /// cachedisk's icon beside its name, drawn for the screen's pixels: how
    /// many it is wide, and the picture.
    mark: Option<(u32, egui::TextureHandle)>,
    /// The Steam games of the drives whose Manage screen showed them.
    games: HashMap<String, GameList>,
    /// Prefetch a folder, open.
    picker: Option<Picker>,
    /// Drives with a prefetch or cancel on its way.
    prefetching: HashSet<String>,
    /// The prefetch job seen under way on each drive: once it ends, its
    /// games are counted again.
    jobs_seen: HashMap<String, u64>,
}

impl App {
    /// The app as it runs: work on threads, refreshing by itself.
    pub fn new(backend: Arc<dyn Backend>) -> App {
        App::build(backend, true)
    }

    /// The app for tests: every job runs at once, and nothing refreshes by
    /// itself.
    pub fn for_tests(backend: Arc<dyn Backend>) -> App {
        App::build(backend, false)
    }

    fn build(backend: Arc<dyn Backend>, live: bool) -> App {
        let (tx, rx) = channel();
        let (demo, platform) = (backend.is_demo(), backend.platform());
        App {
            worker: Worker { backend, tx, rx, threads: live, ctx: None },
            demo,
            platform,
            windows: platform.letters(),
            file_systems: Vec::new(),
            may_erase: true,
            live,
            drives: Vec::new(),
            nasdisk_drives: Vec::new(),
            migrating: AppChange::default(),
            loaded: false,
            error: None,
            local_disks: None,
            screen: Screen::Drives,
            busy: HashSet::new(),
            message: None,
            drives_pending: false,
            statuses_pending: false,
            next_drives: 0.0,
            next_statuses: 0.0,
            wizard: Wizard::default(),
            progress: Vec::new(),
            removal: None,
            resizing: None,
            growing: None,
            install: None,
            install_asked: false,
            install_hidden: false,
            installing: AppChange::default(),
            install_tray: true,
            uninstalling: AppChange::default(),
            uninstall_seen: false,
            tray: None,
            tray_pending: false,
            mark: None,
            games: HashMap::new(),
            picker: None,
            prefetching: HashSet::new(),
            jobs_seen: HashMap::new(),
        }
    }

    /// Lists the drive's Steam games (again: the list shown stays until the
    /// new one is complete).
    fn load_games(&mut self, d: &DriveInfo) {
        let list = self.games.entry(d.name.clone()).or_default();
        if list.loading {
            return;
        }
        list.loading = true;
        list.error = None;
        if !list.games.is_empty() {
            list.next = Some(Box::default());
        }
        self.worker.send(Job::Games(Box::new(d.clone())));
    }

    fn refresh(&mut self) {
        if !self.drives_pending {
            self.drives_pending = true;
            self.worker.send(Job::Drives);
        }
    }

    fn take_replies(&mut self) {
        while let Ok(reply) = self.worker.rx.try_recv() {
            match reply {
                Reply::Drives(r) => {
                    self.drives_pending = false;
                    self.loaded = true;
                    match r {
                        Ok(l) => {
                            self.drives = l.drives;
                            self.nasdisk_drives = l.nasdisk_drives;
                            self.error = None;
                            self.jobs_ended();
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
                Reply::Statuses(list) => {
                    self.statuses_pending = false;
                    for (name, st) in list {
                        if let (Ok(st), Some(d)) = (st, self.drives.iter_mut().find(|d| d.name == name)) {
                            d.status = Some(st);
                        }
                    }
                    self.jobs_ended();
                }
                Reply::Game { drive, line } => {
                    let list = self.games.entry(drive).or_default().target();
                    match line {
                        GameLine::Game(g) => list.games.push(g),
                        GameLine::Share(s) => {
                            list.shares.insert((s.library.clone(), s.appid), s);
                        }
                        GameLine::Note(n) => list.notes.push(n),
                        GameLine::Done { .. } | GameLine::Other => {}
                    }
                }
                Reply::GamesDone { drive, result } => {
                    let list = self.games.entry(drive).or_default();
                    if let Some(next) = list.next.take() {
                        let failed = list.failed.take();
                        *list = *next;
                        list.failed = failed;
                    }
                    list.loading = false;
                    list.error = result.err();
                }
                Reply::Prefetched { drive, result } => {
                    self.prefetching.remove(&drive);
                    let list = self.games.entry(drive).or_default();
                    match result {
                        Ok(_) => {
                            list.failed = None;
                            self.picker = None;
                        }
                        Err(e) => list.failed = Some(e),
                    }
                    // The job shows from the status file at once.
                    self.next_statuses = 0.0;
                    self.drives_pending = false;
                    self.refresh();
                }
                Reply::Folders { path, result } => {
                    if let Some(p) = self.picker.as_mut().filter(|p| p.path == path) {
                        p.folders = Some(result);
                    }
                }
                Reply::LocalDisks(r) => self.local_disks = Some(r),
                Reply::Changed { drive, result } => {
                    self.busy.remove(&drive);
                    // Mounted, unmounted or allowed: the games are looked at again.
                    self.games.remove(&drive);
                    self.message = Some(match result {
                        Ok(t) => Message { text: format!("Done: {t}."), error: false },
                        Err(e) => Message { text: format!("{drive}: {e}"), error: true },
                    });
                    self.drives_pending = false;
                    self.refresh();
                }
                Reply::Backends(r) => {
                    let w = &mut self.wizard;
                    // The first one setup sets drives up on, to start with.
                    if let (Ok(kinds), None) = (&r, &w.backend) {
                        w.backend = kinds.iter().find(|k| k.setup.is_some()).map(|k| k.name.clone());
                    }
                    w.backends = Some(r);
                }
                Reply::Volumes(r) => {
                    let w = &mut self.wizard;
                    w.finding = false;
                    match (r, w.searching.take()) {
                        (Ok(list), Some((kind, answers))) => {
                            w.error = None;
                            // A blank one to start with: nothing to erase.
                            w.volume = list.volumes.iter().position(|v| v.usable() && v.is_blank());
                            w.erase_ok = false;
                            w.cache_sized_for = None;
                            w.found = Some(Found { kind, answers, list });
                            w.step = 1;
                        }
                        (Err(e), _) => w.error = Some(e),
                        (Ok(_), None) => {}
                    }
                }
                Reply::InstallState(i) => self.install = i,
                // A look from before a change would undo it on the screen.
                Reply::Tray { change: false, .. } if self.tray_pending => {}
                Reply::Tray { state, change, failed } => {
                    self.tray = state;
                    self.tray_pending &= !change;
                    if let Some(e) = failed {
                        self.message = Some(Message { text: capitalized(&e), error: true });
                    }
                }
                Reply::Installed(r) => {
                    self.installing.running = false;
                    match r {
                        Ok(t) => {
                            self.installing.done = Some(t);
                            self.progress.clear();
                        }
                        Err(e) => self.installing.error = Some(e),
                    }
                }
                Reply::Uninstalled(r) => {
                    self.uninstalling.running = false;
                    match r {
                        Ok(t) => {
                            self.uninstalling.done = Some(t);
                            self.progress.clear();
                        }
                        Err(e) => {
                            self.uninstalling.error = Some(e);
                            // Drives may have been set up meanwhile.
                            self.drives_pending = false;
                            self.refresh();
                        }
                    }
                }
                Reply::Migrated(r) => {
                    match r {
                        Ok(t) => {
                            self.message = Some(Message { text: format!("Done: {t}."), error: false });
                            self.migrating = AppChange::default();
                            self.progress.clear();
                            // It may have installed the app, and shown its icon.
                            self.install_asked = false;
                        }
                        Err(e) => self.migrating = AppChange { error: Some(e), ..AppChange::default() },
                    }
                    self.drives_pending = false;
                    self.refresh();
                }
                Reply::Progress(step) => self.progress.push(step),
                Reply::SetUp(r) => {
                    self.wizard.setting_up = false;
                    match r {
                        Ok(t) => {
                            self.message = Some(Message { text: format!("Done: {t}."), error: false });
                            self.wizard = Wizard::default();
                            self.progress.clear();
                            self.screen = Screen::Drives;
                            self.drives_pending = false;
                            self.refresh();
                        }
                        Err(e) => self.wizard.error = Some(e),
                    }
                }
                Reply::Removed { drive, result } => match result {
                    Ok(t) => {
                        self.message = Some(Message { text: format!("Done: {t}."), error: false });
                        self.removal = None;
                        self.progress.clear();
                        self.drives.retain(|d| d.name != drive);
                        self.screen = Screen::Drives;
                        self.drives_pending = false;
                        self.refresh();
                    }
                    Err(e) => {
                        if let Some(r) = self.removal.as_mut().filter(|r| r.name == drive) {
                            r.running = false;
                            r.error = Some(e);
                        }
                    }
                },
                Reply::Resized { drive, result } => {
                    self.busy.remove(&drive);
                    match result {
                        Ok(t) => {
                            self.message = Some(Message { text: format!("Done: {t}."), error: false });
                            self.resizing = None;
                            self.progress.clear();
                            // A new cache, empty: none of the games is on it.
                            self.games.remove(&drive);
                        }
                        Err(e) => {
                            if let Some(r) = self.resizing.as_mut().filter(|r| r.name == drive) {
                                r.running = false;
                                r.error = Some(e);
                            }
                        }
                    }
                    // Mounted or not, and its cache, as they are now.
                    self.drives_pending = false;
                    self.refresh();
                }
                Reply::Grown { drive, result } => {
                    self.busy.remove(&drive);
                    match result {
                        Ok(t) => {
                            self.message = Some(Message { text: format!("Done: {t}."), error: false });
                            self.growing = None;
                            self.progress.clear();
                        }
                        Err(e) => {
                            if let Some(g) = self.growing.as_mut().filter(|g| g.name == drive) {
                                g.running = false;
                                g.error = Some(e);
                            }
                        }
                    }
                    self.drives_pending = false;
                    self.refresh();
                }
            }
        }
    }

    /// Notes the prefetch jobs under way, and counts a drive's games again
    /// once its job has ended.
    fn jobs_ended(&mut self) {
        let mut again = Vec::new();
        for d in &self.drives {
            let Some(p) = d.status.as_ref().and_then(|s| s.prefetch.as_ref()) else { continue };
            if p.active() {
                self.jobs_seen.insert(d.name.clone(), p.job);
            } else if self.jobs_seen.get(&d.name) == Some(&p.job) {
                self.jobs_seen.remove(&d.name);
                if self.games.contains_key(&d.name) {
                    again.push(d.clone());
                }
            }
        }
        for d in again {
            self.load_games(&d);
        }
    }

    /// Asks for what is due: the drive list every 5 s, the status files of
    /// the drives that are running every second.
    fn schedule(&mut self, now: f64) {
        if self.uninstalling.done.is_some() {
            // cachedisk is gone: nothing to ask.
            return;
        }
        if !self.install_asked {
            self.install_asked = true;
            self.worker.send(Job::InstallState);
            self.worker.send(Job::Tray);
        }
        if !self.loaded && !self.drives_pending {
            self.refresh();
        }
        if !self.live {
            return;
        }
        if now >= self.next_drives {
            self.next_drives = now + 5.0;
            self.refresh();
            // The tray's menu changes them too.
            if self.tray.is_some() && !self.tray_pending {
                self.worker.send(Job::Tray);
            }
        }
        if now >= self.next_statuses && !self.statuses_pending {
            self.next_statuses = now + 1.0;
            let list: Vec<(String, String)> = self
                .drives
                .iter()
                .filter(|d| d.service_state != "stopped")
                .filter_map(|d| Some((d.name.clone(), d.status_path.clone()?)))
                .collect();
            if !list.is_empty() {
                self.statuses_pending = true;
                self.worker.send(Job::Statuses(list));
            }
        }
    }

    /// Draws the window.
    pub fn show(&mut self, ui: &mut Ui) {
        if self.worker.ctx.is_none() {
            self.worker.ctx = Some(ui.ctx().clone());
        }
        self.take_replies();
        self.schedule(ui.input(|i| i.time));
        self.take_replies();
        if self.live {
            ui.ctx().request_repaint_after(Duration::from_millis(1000));
        }
        let theme = ui.ctx().theme();

        egui::Panel::top("top")
            .frame(Frame::side_top_panel(ui.style()).inner_margin(Margin::symmetric(16, 10)))
            .show(ui, |ui| self.top_bar(ui, theme));
        egui::CentralPanel::default_margins().show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                column(ui, |ui| {
                    ui.add_space(8.0);
                    self.banners(ui, theme);
                    match self.screen.clone() {
                        Screen::Drives => self.drives_screen(ui, theme),
                        Screen::Add => self.add_screen(ui, theme),
                        Screen::Manage(name) => self.manage_screen(ui, theme, &name),
                        Screen::Uninstall => self.uninstall_screen(ui, theme),
                    }
                    ui.add_space(16.0);
                });
            });
        });
    }

    fn top_bar(&mut self, ui: &mut Ui, theme: Theme) {
        ui.horizontal(|ui| {
            if self.screen != Screen::Drives {
                if ui.button("\u{2190} Drives").clicked() {
                    self.screen = Screen::Drives;
                    self.picker = None;
                    if !self.removal.as_ref().is_some_and(|r| r.running) {
                        self.removal = None;
                    }
                    if !self.resizing.as_ref().is_some_and(|r| r.running) {
                        self.resizing = None;
                    }
                    if !self.growing.as_ref().is_some_and(|g| g.running) {
                        self.growing = None;
                    }
                }
                ui.add_space(4.0);
            }
            if self.screen == Screen::Drives {
                self.mark(ui);
            }
            let title = match &self.screen {
                Screen::Drives => "$disk".to_string(),
                Screen::Add => "Add a drive".to_string(),
                Screen::Manage(name) => format!("Manage {name}"),
                Screen::Uninstall => "Uninstall $disk".to_string(),
            };
            ui.label(RichText::new(title).family(theme::semibold()).size(18.0));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.screen == Screen::Drives && primary(ui, theme, "Add a drive").clicked() {
                    self.open_add();
                }
            });
        });
    }

    /// cachedisk's icon, beside its name: drawn at the screen's own pixels,
    /// so that it is as sharp as the one by the clock.
    fn mark(&mut self, ui: &mut Ui) {
        const SIDE: f32 = 24.0;
        let per_point = ui.ctx().pixels_per_point();
        let pixels = (SIDE * per_point).round() as u32;
        if self.mark.as_ref().is_none_or(|(at, _)| *at != pixels) {
            let i = icon::app(pixels);
            let image = egui::ColorImage::from_rgba_unmultiplied([i.size as usize; 2], &i.rgba);
            self.mark = Some((pixels, ui.ctx().load_texture("cachedisk-icon", image, egui::TextureOptions::LINEAR)));
        }
        if let Some((_, picture)) = &self.mark {
            ui.add(egui::Image::new((picture.id(), egui::Vec2::splat(pixels as f32 / per_point))));
        }
    }

    fn open_add(&mut self) {
        self.file_systems = self.worker.backend.file_systems();
        self.may_erase = self.worker.backend.may_erase();
        self.wizard = Wizard { file_system: self.file_systems.first().copied(), ..Wizard::default() };
        self.screen = Screen::Add;
        self.local_disks = None;
        self.worker.send(Job::Backends);
        self.worker.send(Job::LocalDisks);
    }

    fn banners(&mut self, ui: &mut Ui, theme: Theme) {
        if self.demo {
            note_frame(ui, theme::accent(theme), |ui| {
                ui.label("Demo: these drives are made up, and nothing on this computer changes.");
            });
        }
        let mut dismiss = false;
        if let Some(m) = &self.message {
            let color = if m.error { theme::danger(theme) } else { theme::health(theme, Health::Good) };
            note_frame(ui, color, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(&m.text);
                    dismiss = ui.button("Dismiss").clicked();
                });
            });
        }
        if dismiss {
            self.message = None;
        }
    }

    // ------------------------------------------------------------ drives --

    fn drives_screen(&mut self, ui: &mut Ui, theme: Theme) {
        if self.uninstall_seen && self.uninstalling.done.is_none() {
            let mut back = false;
            note_frame(ui, theme::accent(theme), |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Once the drives are removed, $disk can be uninstalled.");
                    back = ui.button("Back to Uninstall").clicked();
                });
            });
            if back {
                self.screen = Screen::Uninstall;
                return;
            }
        } else {
            self.install_card(ui, theme);
        }
        if let Some(e) = self.error.clone() {
            card(ui, theme, |ui| {
                ui.label(RichText::new("Cannot list the drives").family(theme::semibold()).size(16.0));
                ui.label(e);
                if ui.button("Try again").clicked() {
                    self.refresh();
                }
            });
            return;
        }
        if !self.loaded {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Looking for drives\u{2026}");
            });
            return;
        }
        self.migrate_card(ui, theme);
        if self.drives.is_empty() {
            if self.nasdisk_drives.is_empty() && !self.migrating.running {
                card(ui, theme, |ui| {
                    ui.label(RichText::new("No drives yet").family(theme::semibold()).size(17.0));
                    ui.label(
                        "A drive is a volume, on a NAS or another disk, that this computer uses like a disk of its \
                         own, with a cache on its SSD that makes it fast.",
                    );
                    ui.add_space(4.0);
                    if primary(ui, theme, "Add a drive").clicked() {
                        self.open_add();
                    }
                });
            }
            return;
        }
        let now = self.worker.backend.now();
        let mut action = None;
        for d in &self.drives {
            let v = drive_view(d, now);
            if let Some(a) = drive_card(ui, theme, &v, &d.name, self.busy.contains(&d.name)) {
                action = Some(a);
            }
            ui.add_space(10.0);
        }
        ui.label(RichText::new(self.drives_note()).color(theme::weak(theme)).size(12.5));
        self.tray_card(ui, theme);
        match action {
            Some(Action::Mount(name)) => self.change(&name, true),
            Some(Action::Unmount(name)) => self.change(&name, false),
            Some(Action::Manage(name)) => self.screen = Screen::Manage(name),
            None => {}
        }
    }

    /// Drives set up while cachedisk was called nasdisk (up to 0.2): the app
    /// manages them once `cachedisk migrate` has moved them.
    fn migrate_card(&mut self, ui: &mut Ui, theme: Theme) {
        let c = &self.migrating;
        if self.nasdisk_drives.is_empty() && !c.running && c.error.is_none() {
            return;
        }
        let names: Vec<&str> = self.nasdisk_drives.iter().map(String::as_str).collect();
        let one = names.len() == 1;
        let mut go = false;
        card(ui, theme, |ui| {
            let title = if one { "Move a drive from nasdisk" } else { "Move drives from nasdisk" };
            ui.label(RichText::new(title).family(theme::semibold()).size(16.0));
            if !names.is_empty() {
                let (it, each) = if one { ("it", "it is") } else { ("them", "each is") };
                ui.label(format!(
                    "$disk was called nasdisk up to version 0.2, and nasdisk set up {} {}. Move {it} to $disk to \
                     manage {it} here: {each} unmounted for a moment and comes back {}, with everything on it, and \
                     nasdisk's program is removed. Close programs that use {} first. {}",
                    if one { "the drive" } else { "the drives" },
                    list_names(&names),
                    if self.windows { "at the same letter" } else { "where it was mounted" },
                    if one { "the drive" } else { "the drives" },
                    match self.platform {
                        Platform::Windows => "Windows asks for an administrator's permission once.",
                        Platform::Linux => "It asks for the password once.",
                        Platform::MacOs => "It asks for administrator permission once.",
                    }
                ));
            }
            steps(ui, theme, &self.progress, c.running, c.error.is_some());
            if let Some(e) = &c.error {
                ui.colored_label(theme::danger(theme), capitalized(e));
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let label = if c.error.is_some() { "Try again" } else { "Move to $disk" };
                go = ui.add_enabled(!c.running, primary_button(theme, label)).clicked();
                if c.running && self.progress.is_empty() {
                    ui.spinner();
                    ui.label("Waiting for permission\u{2026}");
                }
            });
        });
        ui.add_space(10.0);
        if go {
            self.migrating = AppChange { running: true, ..AppChange::default() };
            self.progress.clear();
            self.message = None;
            self.worker.send(Job::Migrate);
        }
    }

    /// The icon by the clock (the installed app on Windows): whether it
    /// shows, and whether it notifies.
    fn tray_card(&mut self, ui: &mut Ui, theme: Theme) {
        let Some(t) = self.tray else { return };
        let (mut shown, mut notify) = (t.shown, t.notify);
        let pending = self.tray_pending;
        ui.add_space(12.0);
        card(ui, theme, |ui| {
            ui.label(RichText::new("Icon by the clock").family(theme::semibold()).size(16.0));
            ui.label(
                "It shows how each drive is doing, mounts and unmounts from its menu, and tells you when a drive \
                 needs attention.",
            );
            ui.add_space(2.0);
            ui.add_enabled(!pending, Checkbox::new(&mut shown, "Show $disk by the clock and start it when I sign in"));
            ui.add_enabled(!pending && shown, Checkbox::new(&mut notify, "Notify me about problems with the drives"));
            ui.label(
                RichText::new(
                    "Windows may keep the icon under the ^ arrow in the taskbar: drag it next to the clock to keep \
                     it in sight.",
                )
                .color(theme::weak(theme))
                .size(12.5),
            );
        });
        if shown != t.shown {
            self.tray = Some(TrayState { shown, ..t });
            self.tray_pending = true;
            self.worker.send(Job::ShowTray(shown));
        } else if notify != t.notify {
            self.tray = Some(TrayState { notify, ..t });
            self.tray_pending = true;
            self.worker.send(Job::TrayNotify(notify));
        }
    }

    /// The note under the drives: which ones ask for administrator
    /// permission to mount and unmount.
    fn drives_note(&self) -> String {
        let manage = "Manage shows a drive's settings, cache and write log.";
        if self.platform == Platform::MacOs {
            return format!("Mount and Unmount ask for administrator permission. {manage}");
        }
        let asking: Vec<&str> =
            self.drives.iter().filter(|d| !d.mount_without_admin).map(|d| d.name.as_str()).collect();
        if asking.is_empty() {
            return manage.to_string();
        }
        let what = if self.windows { "administrator permission" } else { "the password" };
        format!("Mount and Unmount ask for {what} for {}; Manage can stop that. {manage}", list_names(&asking))
    }

    fn change(&mut self, name: &str, mount: bool) {
        let Some(d) = self.drives.iter().find(|d| d.name == name).cloned() else { return };
        self.busy.insert(name.to_string());
        self.message = None;
        self.worker.send(if mount { Job::Mount(d) } else { Job::Unmount(d) });
    }

    fn allow_mount(&mut self, name: &str) {
        let Some(d) = self.drives.iter().find(|d| d.name == name).cloned() else { return };
        self.busy.insert(name.to_string());
        self.message = None;
        self.worker.send(Job::AllowMount(d));
    }

    // ------------------------------------------------------------ manage --

    fn manage_screen(&mut self, ui: &mut Ui, theme: Theme, name: &str) {
        let Some(d) = self.drives.iter().find(|d| d.name == name).cloned() else {
            ui.label(format!("There is no drive called {name} any more."));
            return;
        };
        let v = drive_view(&d, self.worker.backend.now());
        let busy = self.busy.contains(name);
        let mut action = None;
        card(ui, theme, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(&v.title).family(theme::semibold()).size(18.0));
                pill(ui, theme, &v.pill, v.health);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if busy {
                        ui.spinner();
                    } else if v.can_unmount && ui.button("Unmount").clicked() {
                        action = Some(false);
                    } else if v.can_mount && primary(ui, theme, "Mount").clicked() {
                        action = Some(true);
                    }
                });
            });
            ui.add_space(6.0);
            let st = d.status.as_ref();
            let settings = d.settings.as_ref();
            egui::Grid::new("facts").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                let mut row = |k: &str, val: String| {
                    ui.label(RichText::new(k).color(theme::weak(theme)));
                    ui.label(val);
                    ui.end_row();
                };
                row(
                    "Service",
                    match d.pid {
                        Some(pid) => format!("{} ({}, process {pid})", d.service, d.service_state),
                        None => format!("{} ({})", d.service, d.service_state),
                    },
                );
                row(
                    "Mounts at startup",
                    match d.start_at_boot {
                        Some(true) => "Yes".into(),
                        Some(false) => "No".into(),
                        None => "Unknown".into(),
                    },
                );
                if let Some((noun, about)) = d.volume() {
                    row(&capitalized(&noun), about);
                }
                if let Some(n) = &v.nas {
                    row("Connection", n.clone());
                }
                if let Some(p) = st.and_then(|s| s.cache_path.clone()).or(settings.and_then(|s| s.cache_path.clone())) {
                    row("Cache file", p);
                }
                if let Some(c) = &v.cache {
                    row("Cache", c.text.trim_start_matches("Cache on ").to_string());
                }
                if let Some(s) = st {
                    if let Some(size) = s.log_size {
                        row(
                            "Write log",
                            if size == 0 {
                                format!("None: writes go straight to the {}", d.place())
                            } else {
                                format!(
                                    "{}, {} not yet on the {}",
                                    view::size(size),
                                    view::size(s.log_unsent.unwrap_or(0)),
                                    d.place()
                                )
                            },
                        );
                    }
                }
                for vol in &d.volumes {
                    let mut t = vol.at.clone();
                    if let Some(f) = &vol.file_system {
                        t += &format!(", {f}");
                    }
                    if let (Some(size), Some(free)) = (vol.size_bytes, vol.free_bytes) {
                        t += &format!(", {} free of {}", view::size(free), view::size(size));
                    }
                    row("Mounted at", t);
                }
                if let Some(c) = &d.config {
                    row("Configuration", c.clone());
                }
                if let Some(p) = st.and_then(|s| s.last_problem.clone()) {
                    row("Last problem", p);
                }
            });
            for n in &v.notes {
                ui.label(RichText::new(n).color(theme::weak(theme)));
            }
        });
        ui.add_space(10.0);
        let changing = self.removal.as_ref().is_some_and(|r| r.name == name)
            || self.resizing.as_ref().is_some_and(|r| r.name == name)
            || self.growing.as_ref().is_some_and(|g| g.name == name);
        if self.removal.as_ref().is_some_and(|r| r.name == name) {
            self.removal_card(ui, theme, &d);
        } else if self.resizing.as_ref().is_some_and(|r| r.name == name) {
            self.resize_card(ui, theme, &d);
        } else if self.growing.as_ref().is_some_and(|g| g.name == name) {
            self.grow_card(ui, theme, &d);
        } else {
            let mut ask_remove = false;
            let mut ask_resize = false;
            let mut ask_grow = false;
            let mut allow = false;
            let cache = cache_now(&d);
            card(ui, theme, |ui| {
                ui.label(RichText::new("Changes").family(theme::semibold()).size(16.0));
                let changes = self.platform.changes_drives();
                if changes && !d.mount_without_admin {
                    ui.label(if self.windows {
                        format!(
                            "Mounting and unmounting {name} asks for administrator permission each time: it was set \
                             up by hand or by another account. Allowing this account to do it asks once more."
                        )
                    } else {
                        format!(
                            "Mounting and unmounting {name} asks for the password each time: it was set up by hand \
                             or by another account. Allowing this account to do it asks once more."
                        )
                    });
                    allow = ui.add_enabled(!busy, Button::new("Mount and unmount without asking")).clicked();
                    ui.add_space(6.0);
                }
                if !changes {
                    ui.label(
                        RichText::new("Resizing the cache and growing the drive come to macOS later.")
                            .color(theme::weak(theme)),
                    );
                }
                ui.horizontal_wrapped(|ui| {
                    let resize =
                        ui.add_enabled(changes && cache.is_some() && !busy, Button::new("Resize the cache\u{2026}"));
                    ask_resize = resize
                        .on_disabled_hover_text(if !changes {
                            "Comes to macOS later"
                        } else if cache.is_none() {
                            "$disk cannot read where this drive's cache is"
                        } else {
                            "Wait for the change under way"
                        })
                        .clicked();
                    ask_grow = ui
                        .add_enabled(changes && !busy, Button::new("Grow the drive\u{2026}"))
                        .on_disabled_hover_text(if changes {
                            "Wait for the change under way"
                        } else {
                            "Comes to macOS later"
                        })
                        .clicked();
                    ask_remove = ui.add_enabled(!busy, Button::new("Remove\u{2026}")).clicked();
                });
            });
            if allow {
                self.allow_mount(name);
            }
            if ask_remove {
                self.removal = Some(Removal {
                    name: name.to_string(),
                    delete_cache: true,
                    running: false,
                    error: None,
                    shown: false,
                });
                self.progress.clear();
            }
            if ask_grow {
                self.growing = Some(Growing { name: name.to_string(), running: false, error: None, shown: false });
                self.progress.clear();
            }
            if let (true, Some(c)) = (ask_resize, &cache) {
                self.resizing = Some(Resizing {
                    name: name.to_string(),
                    disk: None,
                    cache_gib: (c.size + GIB / 2) / GIB,
                    fast_writes: c.log > 0,
                    log: LogSize::Current(c.log),
                    running: false,
                    error: None,
                    shown: false,
                });
                self.progress.clear();
                self.local_disks = None;
                self.worker.send(Job::LocalDisks);
            }
        }
        // Last: its list of games can be long.
        let served = d.service_state == "running" && !d.volumes.is_empty();
        if !changing && served {
            ui.add_space(10.0);
            self.prefetch_card(ui, theme, &d);
        } else if !served {
            // Counted again once it is back.
            self.games.remove(name);
        }
        if let Some(mount) = action {
            self.change(name, mount);
        }
    }

    /// Prefetch: the drive's prefetch job, its Steam games with how much of
    /// each is on the SSD, and a folder of the drive to prefetch.
    fn prefetch_card(&mut self, ui: &mut Ui, theme: Theme, d: &DriveInfo) {
        let name = d.name.clone();
        if !self.games.contains_key(&name) {
            self.load_games(d);
        }
        // Windows: the accounts allowed to mount and unmount the drive may
        // use its control channel. Linux and macOS: an administrator's
        // password, each time.
        let allowed = !self.windows || d.mount_without_admin;
        let platform = self.platform;
        let pending = self.prefetching.contains(&name) || self.busy.contains(&name);
        let job = d.status.as_ref().and_then(|s| s.prefetch.clone());
        let active = job.as_ref().filter(|p| p.active()).map(|p| p.label.clone());
        let windows = self.windows;
        let sep = if windows { '\\' } else { '/' };
        let at = d.volumes.first().map(|v| v.at.clone()).unwrap_or_default();
        let (weak, danger) = (theme::weak(theme), theme::danger(theme));
        let not_allowed = format!("Let this account mount and unmount {name} without asking first (Changes, above)");
        let mut reload = false;
        let mut cancel = None;
        let mut start = None;
        let mut open_picker = false;
        let mut picker_go = None;
        let mut picker_close = false;
        let Some(list) = self.games.get(&name) else { return };
        let picker = self.picker.as_ref().filter(|p| p.drive == name);
        card(ui, theme, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Prefetch").family(theme::semibold()).size(16.0));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if list.loading {
                        ui.spinner();
                    } else if ui.button("Count again").clicked() {
                        reload = true;
                    }
                });
            });
            ui.label(format!(
                "Prefetch copies a game or a folder from the {} to the SSD cache ahead of time, so that it reads at \
                 the SSD's speed from the start.",
                d.place()
            ));

            if let Some(p) = &job {
                ui.add_space(6.0);
                let v = view::prefetch_view(p, d.place());
                let text = RichText::new(&v.text);
                match p.state.as_str() {
                    "failed" => ui.colored_label(danger, text),
                    "done" | "cancelled" => ui.label(text.color(weak)),
                    _ => ui.label(text),
                };
                if p.active() {
                    bar(ui, theme, &v, theme::accent(theme));
                    ui.add_space(2.0);
                    let r = ui.add_enabled(allowed && !pending, Button::new("Cancel"));
                    if r.on_disabled_hover_text(if allowed { "Wait for the change under way" } else { &not_allowed })
                        .clicked()
                    {
                        cancel = Some(p.job);
                    }
                }
            }

            ui.add_space(8.0);
            ui.label(RichText::new("Steam games").family(theme::semibold()));
            if let Some(e) = &list.error {
                ui.colored_label(danger, capitalized(e));
            } else if list.games.is_empty() {
                if list.loading {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Looking for Steam games\u{2026}");
                    });
                } else {
                    ui.label(
                        RichText::new(format!(
                            "No Steam games on {at}: $disk looks for Steam libraries up to three folders deep."
                        ))
                        .color(weak),
                    );
                }
            } else {
                let mut libraries: Vec<&str> = Vec::new();
                for g in &list.games {
                    if !libraries.contains(&g.library.as_str()) {
                        libraries.push(&g.library);
                    }
                }
                ui.label(RichText::new(format!("In {}", list_names(&libraries))).color(weak));
                ui.add_space(2.0);
                egui::Grid::new(("games", &name)).num_columns(4).spacing([14.0, 6.0]).show(ui, |ui| {
                    for g in &list.games {
                        let share = list.shares.get(&(g.library.clone(), g.appid));
                        let mut title = shortened(&g.name, 34);
                        if !g.installed {
                            title += " (update pending)";
                        }
                        let r = ui.label(&title);
                        if title != g.name {
                            r.on_hover_text(&g.name);
                        }
                        ui.label(view::size(share.map_or(g.size, |s| s.bytes.max(g.size))));
                        let b = view::game_bar(share, list.loading);
                        ui.horizontal(|ui| {
                            bar_sized(ui, theme, &b, theme::health(theme, Health::Good), 110.0);
                            ui.label(RichText::new(&b.text).color(weak));
                        });
                        let all_there = share.is_some_and(|s| s.on_disk > 0 && s.on_ssd >= s.on_disk);
                        let under_way = active.as_deref() == Some(g.name.as_str());
                        let r =
                            ui.add_enabled(allowed && !pending && !all_there && !under_way, Button::new("Prefetch"));
                        let why = if !allowed {
                            not_allowed.as_str()
                        } else if under_way {
                            "Under way"
                        } else if all_there {
                            "All of it is on the SSD"
                        } else {
                            "Wait for the change under way"
                        };
                        if r.on_disabled_hover_text(why).clicked() {
                            start = Some(PrefetchTarget::Game { appid: g.appid, name: g.name.clone() });
                        }
                        ui.end_row();
                    }
                });
            }
            // What cachedisk could not find out: the drive's channel first.
            let channel = |n: &&GameNote| n.library.is_some() && n.appid.is_none();
            let channel_note = list.notes.iter().find(channel);
            if !allowed {
                ui.label(
                    RichText::new(format!(
                        "To see how much of each game is on the SSD, and to prefetch from here, let this account \
                         mount and unmount {name} without asking (Changes, above)."
                    ))
                    .color(weak),
                );
            } else if platform == Platform::Linux && !d.mount_without_admin {
                ui.label(
                    RichText::new(format!(
                        "To see how much of each game is on the SSD, and to prefetch without a password, let this \
                         account mount and unmount {name} without asking (Changes, above). Until then, Prefetch \
                         asks for the password."
                    ))
                    .color(weak),
                );
            } else if platform == Platform::MacOs {
                let mut t = String::new();
                if channel_note.is_some() {
                    t += "Only an administrator can see how much of each game is on the SSD, for now. ";
                }
                t += "Prefetch asks for an administrator's password.";
                ui.label(RichText::new(t).color(weak));
            } else if let Some(n) = channel_note {
                ui.label(RichText::new(capitalized(&n.text)).color(weak));
            }
            for n in list.notes.iter().filter(|n| !channel(n)) {
                ui.label(RichText::new(capitalized(&n.text)).color(weak));
            }
            if let Some(f) = &list.failed {
                ui.colored_label(danger, capitalized(f));
            }

            ui.add_space(8.0);
            match picker {
                None => {
                    let r = ui.add_enabled(allowed && !pending, Button::new("Prefetch a folder\u{2026}"));
                    if r.on_disabled_hover_text(if allowed { "Wait for the change under way" } else { &not_allowed })
                        .clicked()
                    {
                        open_picker = true;
                    }
                }
                Some(p) => {
                    ui.label(RichText::new("Prefetch a folder").family(theme::semibold()));
                    ui.label(
                        RichText::new("Open a folder to look inside; Prefetch this folder loads the one shown, with all it holds.")
                            .color(weak),
                    );
                    ui.horizontal(|ui| {
                        let up = parent_path(&p.path, &p.root, sep);
                        if ui.add_enabled(up.is_some(), Button::new("Up")).clicked() {
                            picker_go = up;
                        }
                        ui.label(&p.path);
                    });
                    let (fill, border) = theme::field(theme);
                    Frame::new()
                        .fill(fill)
                        .stroke(Stroke::new(1.0, border))
                        .corner_radius(6)
                        .inner_margin(Margin::same(6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            egui::ScrollArea::vertical().max_height(180.0).auto_shrink([false, true]).show(ui, |ui| {
                                match &p.folders {
                                    None => {
                                        ui.horizontal(|ui| {
                                            ui.spinner();
                                            ui.label("Listing the folders\u{2026}");
                                        });
                                    }
                                    Some(Err(e)) => {
                                        ui.colored_label(danger, capitalized(e));
                                    }
                                    Some(Ok(v)) if v.is_empty() => {
                                        ui.label(RichText::new("No folders in it").color(weak));
                                    }
                                    Some(Ok(v)) => {
                                        for f in v {
                                            if ui.selectable_label(false, format!("{f}{sep}")).clicked() {
                                                picker_go = Some(child_path(&p.path, f, sep));
                                            }
                                        }
                                    }
                                }
                            });
                        });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        picker_close = ui.button("Cancel").clicked();
                        let r = ui.add_enabled(!pending, primary_button(theme, "Prefetch this folder"));
                        if r.on_disabled_hover_text("Wait for the change under way").clicked() {
                            start = Some(PrefetchTarget::Folder(p.path.clone()));
                        }
                    });
                }
            }
        });
        if reload {
            self.load_games(d);
        }
        if let Some(job) = cancel {
            self.prefetching.insert(name.clone());
            self.worker.send(Job::CancelPrefetch(Box::new(d.clone()), job));
        }
        if let Some(what) = start {
            if let Some(list) = self.games.get_mut(&name) {
                list.failed = None;
            }
            self.prefetching.insert(name.clone());
            self.worker.send(Job::Prefetch(Box::new(d.clone()), what));
        }
        if open_picker && !at.is_empty() {
            self.picker = Some(Picker { drive: name.clone(), root: at.clone(), path: at.clone(), folders: None });
            self.worker.send(Job::Folders(at));
        }
        if picker_close {
            self.picker = None;
        } else if let Some(path) = picker_go {
            if let Some(p) = self.picker.as_mut() {
                p.path = path.clone();
                p.folders = None;
            }
            self.worker.send(Job::Folders(path));
        }
    }

    /// Asks before a drive is removed, then shows how it goes.
    fn removal_card(&mut self, ui: &mut Ui, theme: Theme, d: &DriveInfo) {
        let Some(r) = self.removal.as_mut() else { return };
        let mut go = false;
        let mut cancel = false;
        card(ui, theme, |ui| {
            ui.label(RichText::new(format!("Remove {}?", d.name)).family(theme::semibold()).size(16.0));
            ui.label(format!(
                "$disk first writes everything the cache holds back to the {place}, then takes the drive off this \
                 computer. The volume on the {place} keeps everything it holds: it can be set up again, here or on \
                 another computer.",
                place = d.place()
            ));
            ui.add_space(4.0);
            let cache = match cache_now(d) {
                Some(c) => format!(" ({} on {})", view::size(c.size), view::cache_place(&c.path)),
                None => String::new(),
            };
            ui.add_enabled(
                !r.running,
                egui::Checkbox::new(&mut r.delete_cache, format!("Delete the cache too{cache}")),
            );
            steps(ui, theme, &self.progress, r.running, r.error.is_some());
            if let Some(e) = &r.error {
                ui.colored_label(theme::danger(theme), capitalized(e));
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                cancel = ui.add_enabled(!r.running, Button::new("Cancel")).clicked();
                go = ui.add_enabled(!r.running, danger_button(theme, "Remove the drive")).clicked();
            });
        });
        if !r.shown {
            r.shown = true;
            ui.scroll_to_cursor(Some(Align::Max));
        }
        if cancel {
            self.removal = None;
            self.progress.clear();
        } else if go {
            r.running = true;
            r.error = None;
            let delete_cache = r.delete_cache;
            self.progress.clear();
            self.worker.send(Job::Remove(Box::new(d.clone()), delete_cache));
        }
    }

    /// A new cache for the drive: where it goes, how big, and its writes;
    /// then how the change goes.
    fn resize_card(&mut self, ui: &mut Ui, theme: Theme, d: &DriveInfo) {
        let Some(now) = cache_now(d) else {
            self.resizing = None;
            return;
        };
        let Some(r) = self.resizing.as_mut() else { return };
        let mut change = None;
        let mut go = false;
        let mut cancel = false;
        card(ui, theme, |ui| {
            ui.label(RichText::new(format!("Resize the cache of {}", d.name)).family(theme::semibold()).size(16.0));
            let mut text = format!(
                "$disk first writes everything the cache holds back to the {}, then makes a new, empty cache, which \
                 fills again as the drive is used.",
                d.place()
            );
            if d.service_state == "running" {
                text += " The drive is unmounted for a moment and mounted again: programs must close their files \
                         on it first.";
            }
            ui.label(text);
            ui.add_space(4.0);
            let disks = match &self.local_disks {
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Looking at this computer's disks\u{2026}");
                    });
                    None
                }
                Some(Err(e)) => {
                    ui.colored_label(theme::danger(theme), format!("Cannot list this computer's disks: {e}"));
                    None
                }
                Some(Ok(list)) => Some(list),
            };
            if let Some(disks) = disks {
                let here = disk_holding(disks, &now.path);
                if r.disk.is_none() {
                    r.disk = here;
                }
                ui.label(RichText::new("Where the cache lives").family(theme::semibold()));
                for (i, disk) in disks.iter().enumerate() {
                    let mut label = local_disk_label(disk);
                    if Some(i) == here {
                        label += ", where it is now";
                    }
                    let ok = disk.unsuitable.is_none() && !r.running;
                    if ui.add_enabled(ok, RadioButton::new(r.disk == Some(i), label)).clicked() {
                        r.disk = Some(i);
                    }
                }
                if let Some(disk) = r.disk.and_then(|i| disks.get(i)) {
                    // The old cache's room is free again on its own disk.
                    let freed = if r.disk == here { now.size } else { 0 };
                    let max = max_cache_gib(&LocalDisk { free_bytes: disk.free_bytes + freed, ..disk.clone() });
                    ui.add_space(8.0);
                    let heading = ui.label(RichText::new("Cache size").family(theme::semibold()));
                    if max >= MIN_CACHE_GIB {
                        r.cache_gib = r.cache_gib.clamp(MIN_CACHE_GIB, max);
                        ui.add_enabled(
                            !r.running,
                            Slider::new(&mut r.cache_gib, MIN_CACHE_GIB..=max).suffix(" GiB").logarithmic(true),
                        )
                        .labelled_by(heading.id);
                        let left = (disk.free_bytes + freed).saturating_sub(r.cache_gib * GIB);
                        ui.label(
                            RichText::new(format!(
                                "Leaves {} free on {}.",
                                view::size(left),
                                view::short_place(&disk.root)
                            ))
                            .color(theme::weak(theme)),
                        );
                        ui.add_space(8.0);
                        ui.label(RichText::new("Writes").family(theme::semibold()));
                        let fast = "Fast: a write is done once the SSD has it (recommended)";
                        if ui.add_enabled(!r.running, RadioButton::new(r.fast_writes, fast)).clicked() {
                            r.fast_writes = true;
                        }
                        let size = r.cache_gib * GIB;
                        if r.fast_writes {
                            write_log_control(ui, theme, !r.running, size, &mut r.log);
                        }
                        let safest = format!("Safest: every write waits for the {}", d.place());
                        if ui.add_enabled(!r.running, RadioButton::new(!r.fast_writes, safest)).clicked() {
                            r.fast_writes = false;
                        }
                        let log = if r.fast_writes { r.log.bytes(size) } else { 0 };
                        let moved = r.disk != here;
                        ui.add_space(6.0);
                        egui::Grid::new("resize").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                            ui.label(RichText::new("Now").color(theme::weak(theme)));
                            ui.label(cache_text(now.size, &view::cache_place(&now.path), now.log));
                            ui.end_row();
                            ui.label(RichText::new("New").color(theme::weak(theme)));
                            ui.label(cache_text(size, &view::short_place(&disk.root), log));
                            ui.end_row();
                        });
                        if moved || size != now.size || log != now.log {
                            change = Some(CacheChange {
                                cache_root: moved.then(|| disk.root.clone()),
                                cache_size: size,
                                write_log: log,
                            });
                        }
                    } else {
                        ui.colored_label(theme::danger(theme), "Too little free space here for a cache.");
                    }
                }
            }
            steps(ui, theme, &self.progress, r.running, r.error.is_some());
            if let Some(e) = &r.error {
                ui.colored_label(theme::danger(theme), capitalized(e));
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                cancel = ui.add_enabled(!r.running, Button::new("Cancel")).clicked();
                go = ui
                    .add_enabled(!r.running && change.is_some(), primary_button(theme, "Resize the cache"))
                    .on_disabled_hover_text("Pick another size, place or kind of writes")
                    .clicked();
                if r.running && self.progress.is_empty() {
                    ui.spinner();
                    ui.label("Waiting for permission\u{2026}");
                }
            });
        });
        if !r.shown {
            r.shown = true;
            ui.scroll_to_cursor(Some(Align::Max));
        }
        if cancel {
            self.resizing = None;
            self.progress.clear();
        } else if let (true, Some(change)) = (go, change) {
            r.running = true;
            r.error = None;
            self.progress.clear();
            self.message = None;
            self.busy.insert(d.name.clone());
            self.worker.send(Job::ResizeCache(Box::new(d.clone()), change));
        }
    }

    /// Says what growing the drive takes and does, then how it goes.
    fn grow_card(&mut self, ui: &mut Ui, theme: Theme, d: &DriveInfo) {
        let Some(g) = self.growing.as_mut() else { return };
        let mut go = false;
        let mut cancel = false;
        card(ui, theme, |ui| {
            ui.label(RichText::new(format!("Grow {}", d.name)).family(theme::semibold()).size(16.0));
            let first = match d.backend() {
                // A drive set up before backends is an iSCSI one too.
                Some("iscsi") | None => "First make the drive's volume bigger on the NAS (on TrueNAS, edit the zvol \
                                         under Datasets and give it a bigger size)."
                    .to_string(),
                _ => format!("First make the drive's volume bigger on the {}.", d.place()),
            };
            ui.label(format!(
                "{first} Then Grow makes the drive and its file system fill the volume. What the drive holds stays, \
                 and so does its cache."
            ));
            if d.service_state == "running" {
                ui.label(
                    "The drive is unmounted for a moment and mounted again: programs must close their files on it \
                     first.",
                );
            }
            if let Some(size) = d.volumes.iter().find_map(|v| v.size_bytes) {
                ui.label(RichText::new(format!("The drive is {} now.", view::size(size))).color(theme::weak(theme)));
            }
            steps(ui, theme, &self.progress, g.running, g.error.is_some());
            if let Some(e) = &g.error {
                ui.colored_label(theme::danger(theme), capitalized(e));
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                cancel = ui.add_enabled(!g.running, Button::new("Cancel")).clicked();
                go = ui.add_enabled(!g.running, primary_button(theme, "Grow the drive")).clicked();
                if g.running && self.progress.is_empty() {
                    ui.spinner();
                    ui.label("Waiting for permission\u{2026}");
                }
            });
        });
        if !g.shown {
            g.shown = true;
            ui.scroll_to_cursor(Some(Align::Max));
        }
        if cancel {
            self.growing = None;
            self.progress.clear();
        } else if go {
            g.running = true;
            g.error = None;
            self.progress.clear();
            self.message = None;
            self.busy.insert(d.name.clone());
            self.worker.send(Job::Grow(Box::new(d.clone())));
        }
    }

    // ----------------------------------------------------------- install --

    /// Install, for a copy that runs from where it was unzipped: cachedisk and
    /// the app go to Program Files, with a Start menu entry.
    fn install_card(&mut self, ui: &mut Ui, theme: Theme) {
        let Some(i) = self.install.clone() else { return };
        if i.is_installed || self.install_hidden {
            return;
        }
        let c = &self.installing;
        let same_installed = i.same_cachedisk && i.same_app;
        let (mut install, mut open, mut hide) = (false, false, false);
        card(ui, theme, |ui| {
            if let Some(done) = &c.done {
                ui.label(RichText::new("$disk is installed").family(theme::semibold()).size(16.0));
                ui.label(format!(
                    "{}. From now on, open $disk from the Start menu; this copy in {} is no longer needed.",
                    capitalized(done),
                    i.here
                ));
            } else if same_installed && c.error.is_none() && !c.running {
                ui.label(RichText::new("$disk is installed on this PC").family(theme::semibold()).size(16.0));
                ui.label(format!(
                    "This copy runs from {}. The installed one is the same, and opens from the Start menu.",
                    i.here
                ));
            } else {
                ui.label(RichText::new("Install $disk on this PC").family(theme::semibold()).size(16.0));
                ui.label(format!(
                    "This copy runs from {}. Install puts $disk and this app in {}, and adds $disk to the Start \
                     menu and to Installed apps. Windows asks for an administrator's permission once.",
                    i.here, i.folder
                ));
                if let Some(old) = &i.installed_version {
                    let mut text = match &i.version {
                        _ if i.same_cachedisk => {
                            format!("$disk {old} is there already: Install puts this app beside it.")
                        }
                        Some(new) if new != old => {
                            format!("$disk {old} is there now: Install replaces it with $disk {new}.")
                        }
                        // The same version built from other code (a test
                        // build), or one that does not say.
                        _ => format!(
                            "$disk {old} is there now, built differently: Install replaces it with this copy's."
                        ),
                    };
                    if !i.same_cachedisk && self.drives.iter().any(|d| d.service_state != "stopped") {
                        text += &format!(
                            " Drives that are mounted keep running $disk {old} until they are unmounted or Windows \
                             restarts."
                        );
                    }
                    ui.label(text);
                }
                ui.add_enabled(
                    !c.running,
                    Checkbox::new(&mut self.install_tray, "Show $disk by the clock and start it when I sign in"),
                );
                steps(ui, theme, &self.progress, c.running, c.error.is_some());
                if let Some(e) = &c.error {
                    ui.colored_label(theme::danger(theme), capitalized(e));
                }
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if c.done.is_some() || (same_installed && c.error.is_none() && !c.running) {
                    open = primary(ui, theme, "Open the installed app").clicked();
                } else {
                    let label = if c.error.is_some() { "Try again" } else { "Install $disk" };
                    install = ui.add_enabled(!c.running, primary_button(theme, label)).clicked();
                }
                hide = ui.add_enabled(!c.running, Button::new("Not now")).clicked();
                if c.running && self.progress.is_empty() {
                    ui.spinner();
                    ui.label("Waiting for permission\u{2026}");
                }
            });
        });
        ui.add_space(10.0);
        if install {
            self.installing = AppChange { running: true, ..AppChange::default() };
            self.progress.clear();
            self.message = None;
            self.worker.send(Job::Install(self.install_tray));
        } else if open {
            match self.worker.backend.open_installed() {
                Ok(()) => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
                Err(e) => self.message = Some(Message { text: capitalized(&e), error: true }),
            }
        } else if hide {
            self.install_hidden = true;
        }
    }

    /// Takes cachedisk off this computer, once its drives are removed.
    fn uninstall_screen(&mut self, ui: &mut Ui, theme: Theme) {
        self.uninstall_seen = true;
        let folder = self.install.as_ref().map_or_else(crate::backend::install_folder_text, |i| i.folder.clone());
        let c = &self.uninstalling;
        let (mut go, mut cancel, mut close, mut to_drives) = (false, false, false, false);
        card(ui, theme, |ui| {
            if let Some(done) = &c.done {
                ui.label(RichText::new("$disk is uninstalled").family(theme::semibold()).size(17.0));
                ui.label(format!("{}. You can close this window.", capitalized(done)));
                ui.add_space(6.0);
                close = primary(ui, theme, "Close").clicked();
                return;
            }
            ui.label(RichText::new("Uninstall $disk").family(theme::semibold()).size(17.0));
            ui.label(format!(
                "This takes $disk and this app off this PC: the programs in {folder}, the entry in the Start menu \
                 and the one under Installed apps. Windows asks for an administrator's permission."
            ));
            if !self.loaded {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Looking for drives\u{2026}");
                });
                return;
            }
            if !self.drives.is_empty() && !c.running {
                let names: Vec<&str> = self.drives.iter().map(|d| d.name.as_str()).collect();
                ui.add_space(4.0);
                note_frame(ui, theme::danger(theme), |ui| {
                    ui.label(format!(
                        "Remove the drives first: {}. Removing a drive writes everything its cache holds back to its \
                         volume, which keeps all it holds.",
                        list_names(&names)
                    ));
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    cancel = ui.button("Cancel").clicked();
                    to_drives = primary(ui, theme, "Go to the drives").clicked();
                });
                return;
            }
            steps(ui, theme, &self.progress, c.running, c.error.is_some());
            if let Some(e) = &c.error {
                ui.colored_label(theme::danger(theme), capitalized(e));
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                cancel = ui.add_enabled(!c.running, Button::new("Cancel")).clicked();
                go = ui.add_enabled(!c.running, danger_button(theme, "Uninstall $disk")).clicked();
                if c.running && self.progress.is_empty() {
                    ui.spinner();
                    ui.label("Waiting for permission\u{2026}");
                }
            });
        });
        if go {
            self.uninstalling = AppChange { running: true, ..AppChange::default() };
            self.progress.clear();
            self.message = None;
            self.worker.send(Job::Uninstall);
        } else if cancel {
            self.uninstall_seen = false;
            self.uninstalling = AppChange::default();
            self.progress.clear();
            self.screen = Screen::Drives;
        } else if to_drives {
            self.screen = Screen::Drives;
        } else if close {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    // --------------------------------------------------------------- add --

    fn add_screen(&mut self, ui: &mut Ui, theme: Theme) {
        let mut go_to = None;
        ui.horizontal_top(|ui| {
            // The steps, down the left.
            ui.vertical(|ui| {
                ui.set_width(150.0);
                for (i, name) in STEPS.iter().enumerate() {
                    let current = i == self.wizard.step;
                    let done = i < self.wizard.step;
                    let text = RichText::new(format!("{}  {name}", i + 1));
                    let text = if current {
                        text.family(theme::semibold()).color(theme::accent(theme))
                    } else if done {
                        text
                    } else {
                        text.color(theme::weak(theme))
                    };
                    let r = ui.add(egui::Label::new(text).sense(if done { Sense::click() } else { Sense::hover() }));
                    if done && r.clicked() {
                        go_to = Some(i);
                    }
                    ui.add_space(4.0);
                }
            });
            ui.vertical(|ui| {
                card(ui, theme, |ui| match self.wizard.step {
                    0 => self.step_source(ui, theme),
                    1 => self.step_volume(ui, theme),
                    2 => self.step_cache(ui, theme),
                    3 => self.step_drive(ui, theme),
                    _ => self.step_review(ui, theme),
                });
            });
        });
        if let Some(i) = go_to {
            self.wizard.step = i;
        }
    }

    fn step_heading(ui: &mut Ui, title: &str, text: &str, theme: Theme) {
        ui.label(RichText::new(title).family(theme::semibold()).size(18.0));
        ui.label(RichText::new(text).color(theme::weak(theme)));
        ui.add_space(6.0);
    }

    /// Where the drive is kept: one card per kind of place cachedisk can set
    /// a drive up on, then the questions of the one picked.
    fn step_source(&mut self, ui: &mut Ui, theme: Theme) {
        Self::step_heading(
            ui,
            "Where is the drive kept?",
            "Everything on the drive is kept on a volume there; the cache on this computer's SSD makes it fast.",
            theme,
        );
        let w = &mut self.wizard;
        let kinds = match &w.backends {
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Asking $disk where it can keep drives\u{2026}");
                });
                return;
            }
            Some(Err(e)) => {
                ui.colored_label(theme::danger(theme), format!("$disk cannot say where it can keep drives: {e}"));
                return;
            }
            Some(Ok(k)) => k.clone(),
        };
        // Those set up by hand only (a file) are left out.
        for k in kinds.iter().filter(|k| k.setup.is_some()) {
            let picked = w.backend.as_deref() == Some(k.name.as_str());
            if choice_card(ui, theme, picked, !w.finding, &k.title, &k.about) && !picked {
                w.backend = Some(k.name.clone());
                w.error = None;
            }
        }
        let Some(kind) = kinds.iter().find(|k| k.setup.is_some() && w.backend.as_deref() == Some(k.name.as_str()))
        else {
            return;
        };
        ui.add_space(4.0);
        for q in kind.setup.iter().flat_map(|s| &s.questions) {
            // One that goes with another (a secret with its user name) waits
            // for that one's answer.
            if q.with.as_ref().is_some_and(|with| !w.answers.get(with).is_some_and(|a| !a.trim().is_empty())) {
                continue;
            }
            let answer = w.answers.entry(q.key.clone()).or_default();
            labelled_text(ui, theme, &q.title, answer, q.secret());
            if !q.about.is_empty() {
                ui.label(RichText::new(&q.about).color(theme::weak(theme)).small());
            }
            ui.add_space(2.0);
        }
        if let Some(e) = &w.error {
            ui.colored_label(theme::danger(theme), capitalized(e));
        }
        let ready = missing(kind, &w.answers).is_none() && !w.finding;
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui.add_enabled(ready, primary_button(theme, "Find volumes")).clicked() {
                w.finding = true;
                w.error = None;
                let given = asked(kind, &w.answers).into_iter().map(|(q, v)| (q.key.clone(), v)).collect();
                w.searching = Some((kind.clone(), given));
                // Only this backend's answers go with the search.
                let answers = kind
                    .setup
                    .iter()
                    .flat_map(|s| &s.questions)
                    .filter_map(|q| w.answers.get(&q.key).map(|v| (q.key.clone(), v.clone())))
                    .collect();
                self.worker.send(Job::FindVolumes(Box::new(kind.clone()), answers));
            }
            if w.finding {
                ui.spinner();
                ui.label("Looking for volumes\u{2026}");
            }
        });
    }

    fn step_volume(&mut self, ui: &mut Ui, theme: Theme) {
        Self::step_heading(
            ui,
            "Which volume?",
            "The volume becomes the drive. A volume that is already a $disk drive keeps what it holds.",
            theme,
        );
        let may_erase = self.may_erase;
        let w = &mut self.wizard;
        let Some(found) = w.found.clone() else {
            ui.label("Nothing has been looked for yet.");
            return;
        };
        // What the search was: where it asked. (The iSCSI name this
        // computer logs in as comes below the volumes, with a Copy button.)
        let about: Vec<_> = found.list.about.iter().filter(|(k, _)| k != "initiator").collect();
        if !about.is_empty() {
            egui::Grid::new("found-about").num_columns(2).spacing([12.0, 2.0]).show(ui, |ui| {
                for (k, v) in about {
                    ui.label(RichText::new(capitalized(&k.replace('_', " "))).color(theme::weak(theme)));
                    ui.label(RichText::new(v).color(theme::weak(theme)));
                    ui.end_row();
                }
            });
            ui.add_space(6.0);
        }
        let volumes = &found.list.volumes;
        if volumes.is_empty() {
            ui.label(format!("{} offers nothing to set a drive up on.", found.kind.title));
        }
        // A warning every volume has is said once, above them.
        let common = common_warnings(volumes);
        for warning in &common {
            let text = RichText::new(capitalized(warning)).small();
            ui.colored_label(theme::health(theme, Health::Waiting), text);
        }
        if !common.is_empty() {
            ui.add_space(6.0);
        }
        // Those that can be picked first, then the others, with why not.
        let (open, closed): (Vec<usize>, Vec<usize>) = (0..volumes.len()).partition(|&i| volumes[i].usable());
        for i in open.into_iter().chain(closed) {
            if volume_choice(ui, theme, &volumes[i], &common, w.volume == Some(i)) {
                w.volume = Some(i);
                w.erase_ok = false;
            }
        }
        // A NAS that lets only some computers in needs this computer's
        // iSCSI name: say it, with a way to copy it.
        if let Some((_, iqn)) = found.list.about.iter().find(|(k, _)| k == "initiator") {
            let refused = volumes.is_empty() || volumes.iter().any(|v| v.contents.is_none());
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                let text = if refused {
                    format!(
                        "If the NAS lets only some computers in, allow this one's iSCSI name for the volume on the \
                         NAS, then go back and look again: {iqn}"
                    )
                } else {
                    format!("This computer logs in to the NAS as {iqn}")
                };
                ui.label(RichText::new(text).color(theme::weak(theme)));
                if ui.small_button("Copy").on_hover_text("Copy the name").clicked() {
                    ui.ctx().copy_text(iqn.clone());
                }
            });
        }
        let chosen = found.get(w.volume).filter(|v| v.usable());
        // A $disk volume is kept: nothing is erased.
        let erases = chosen.filter(|v| !v.is_cachedisk()).and_then(|v| v.erases.as_ref());
        if let Some(e) = erases {
            ui.add_space(4.0);
            if may_erase {
                ui.checkbox(&mut w.erase_ok, RichText::new(format!("Erase {e}")).color(theme::danger(theme)));
            } else {
                // Linux, run from the release archive: polkit's generic
                // password prompt would not say that setup erases.
                ui.label(
                    RichText::new(format!(
                        "This $disk was not installed from its packages, so the password prompt could not say that \
                         setting up erases {e}. Install the cachedisk and cachedisk-app packages, or erase it in a \
                         terminal with sudo cachedisk setup-erase (see INSTALL.md)."
                    ))
                    .color(theme::danger(theme)),
                );
            }
        }
        let ok = chosen.is_some() && (erases.is_none() || (may_erase && w.erase_ok));
        match next_back(ui, theme, ok, true) {
            Some(true) => {
                if let Some(v) = chosen {
                    w.name = suggested_name(v, &found.kind.name, &self.drives);
                    w.label = match &v.contents {
                        Some(c) if v.is_cachedisk() => c.label.clone(),
                        _ => capitalized(&w.name),
                    };
                }
                w.step = 2;
            }
            Some(false) => w.step = 0,
            None => {}
        }
    }

    fn step_cache(&mut self, ui: &mut Ui, theme: Theme) {
        Self::step_heading(
            ui,
            "Where does the cache go?",
            "The cache keeps what the drive reads and writes on this computer's SSD. Bigger holds more of the drive.",
            theme,
        );
        let w = &mut self.wizard;
        let disks = match &self.local_disks {
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Looking at this computer's disks\u{2026}");
                });
                return;
            }
            Some(Err(e)) => {
                ui.colored_label(theme::danger(theme), format!("Cannot list this computer's disks: {e}"));
                return;
            }
            Some(Ok(d)) => d.clone(),
        };
        // The volume's size, where the backend told it: a cache need not be
        // bigger than what holds all of it.
        let volume_size = w.found.as_ref().and_then(|f| f.get(w.volume)?.size_bytes).filter(|&s| s > 0);
        let (fast, log) = (w.fast_writes, w.log);
        let whole = volume_size.map(|s| whole_volume_cache_gib(s, |cache| if fast { log.bytes(cache) } else { 0 }));
        if w.cache_disk.is_none() {
            w.cache_disk = disks.iter().position(|d| d.unsuitable.is_none() && d.kind == "ssd");
        }
        if w.cache_sized_for != w.volume {
            if let Some(d) = w.cache_disk.and_then(|i| disks.get(i)) {
                w.cache_gib = default_cache_gib(d, whole);
                w.cache_sized_for = w.volume;
            }
        }
        ui.label(RichText::new("Where the cache lives").family(theme::semibold()));
        for (i, d) in disks.iter().enumerate() {
            let ok = d.unsuitable.is_none();
            let label = local_disk_label(d);
            if ui.add_enabled(ok, egui::RadioButton::new(w.cache_disk == Some(i), label)).clicked() {
                w.cache_disk = Some(i);
                w.cache_gib = default_cache_gib(d, whole);
            }
        }
        let chosen = w.cache_disk.and_then(|i| disks.get(i)).cloned();
        if let Some(d) = &chosen {
            let max = max_cache_gib(d);
            ui.add_space(8.0);
            let heading = ui.label(RichText::new("Cache size").family(theme::semibold()));
            if max >= MIN_CACHE_GIB {
                let max = whole.map_or(max, |whole| max.min(whole.max(MIN_CACHE_GIB)));
                w.cache_gib = w.cache_gib.clamp(MIN_CACHE_GIB, max);
                ui.add(Slider::new(&mut w.cache_gib, MIN_CACHE_GIB..=max).suffix(" GiB").logarithmic(true))
                    .labelled_by(heading.id);
                let left = d.free_bytes.saturating_sub(w.cache_gib * GIB);
                let mut text = format!("Leaves {} free on {}.", view::size(left), view::short_place(&d.root));
                if whole.is_some_and(|whole| w.cache_gib >= whole) {
                    text += " Big enough to hold all of the volume.";
                }
                ui.label(RichText::new(text).color(theme::weak(theme)));
            } else {
                ui.colored_label(theme::danger(theme), "Too little free space here for a cache.");
            }
            ui.add_space(8.0);
            ui.label(RichText::new("Writes").family(theme::semibold()));
            if ui.radio(w.fast_writes, "Fast: a write is done once the SSD has it (recommended)").clicked() {
                w.fast_writes = true;
            }
            if w.fast_writes && max >= MIN_CACHE_GIB {
                write_log_control(ui, theme, true, w.cache_gib * GIB, &mut w.log);
            }
            if ui.radio(!w.fast_writes, "Safest: every write waits until the volume has it").clicked() {
                w.fast_writes = false;
            }
        }
        let ok = chosen.is_some_and(|d| max_cache_gib(&d) >= MIN_CACHE_GIB);
        match next_back(ui, theme, ok, true) {
            Some(true) => {
                if w.mount_at.is_empty() {
                    w.mount_at = default_mount_at(self.windows, &w.name, &disks, &self.drives);
                }
                w.step = 3;
            }
            Some(false) => w.step = 1,
            None => {}
        }
    }

    fn step_drive(&mut self, ui: &mut Ui, theme: Theme) {
        Self::step_heading(ui, "The drive", "How the drive appears on this computer.", theme);
        let w = &mut self.wizard;
        labelled_text(ui, theme, "Name (letters, digits and dashes)", &mut w.name, false);
        let taken = self.drives.iter().any(|d| d.name == w.name.trim());
        let name_ok = valid_name(w.name.trim()) && !taken;
        if taken {
            ui.colored_label(theme::danger(theme), "There is already a drive with this name.");
        } else if !w.name.is_empty() && !name_ok {
            ui.colored_label(theme::danger(theme), "Use letters, digits and dashes (not at either end).");
        }
        if self.windows {
            let used = used_letters(self.local_disks.as_ref(), &self.drives);
            let l = ui.label("Drive letter");
            ComboBox::from_id_salt("letter")
                .selected_text(w.mount_at.clone())
                .show_ui(ui, |ui| {
                    for c in 'D'..='Z' {
                        let letter = format!("{c}:");
                        if !used.contains(&c) {
                            ui.selectable_value(&mut w.mount_at, letter.clone(), letter);
                        }
                    }
                })
                .response
                .labelled_by(l.id);
        } else {
            labelled_text(ui, theme, "Mount at (a folder)", &mut w.mount_at, false);
            // Checked as it is typed: once for each new path.
            let at = w.mount_at.trim().to_string();
            if w.folder_check.as_ref().is_none_or(|(p, _)| *p != at) {
                let r = if at.is_empty() { Ok(()) } else { self.worker.backend.check_mount_folder(&at) };
                w.folder_check = Some((at.clone(), r));
            }
            match &w.folder_check {
                Some((_, Err(why))) => {
                    ui.colored_label(theme::danger(theme), why);
                }
                _ if !at.is_empty() => {
                    ui.label(
                        RichText::new("The drive's files appear in this folder. $disk makes it if it is not there.")
                            .color(theme::weak(theme)),
                    );
                }
                _ => {}
            }
        }
        let formats = w.found.as_ref().and_then(|f| f.get(w.volume)).map(|v| !v.is_cachedisk());
        let fs = w.file_system.unwrap_or(if self.windows { FileSystem::Ntfs } else { FileSystem::Ext4 });
        if formats == Some(true) && !self.windows {
            ui.add_space(2.0);
            if self.file_systems.len() > 1 {
                ui.label("File system");
                ui.horizontal(|ui| {
                    for &f in &self.file_systems {
                        let text = if f == FileSystem::Ext4 { "ext4 (recommended)" } else { f.name() };
                        if ui.radio(w.file_system == Some(f), text).clicked() {
                            w.file_system = Some(f);
                        }
                    }
                });
                ui.label(
                    RichText::new(
                        "ext4 is on every Linux system. XFS skips the one-time background write that ext4 makes on \
                         a new drive.",
                    )
                    .color(theme::weak(theme)),
                );
            } else {
                ui.label(
                    RichText::new("File system: ext4 (XFS too, once its tools, xfsprogs, are installed)")
                        .color(theme::weak(theme)),
                );
            }
        }
        let label = w.label.trim();
        let label_ok = formats != Some(true) || (valid_label(label) && label.len() <= fs.max_label());
        if formats == Some(true) {
            labelled_text(ui, theme, "Label", &mut w.label, false);
            if !label_ok {
                let text = if fs == FileSystem::Ntfs {
                    "At most 32 characters, without \" \\ / * ? < > |".to_string()
                } else {
                    format!(
                        "At most {} characters for {} (an accented letter counts as two), without \" \\ / * ? < > |",
                        fs.max_label(),
                        fs.name()
                    )
                };
                ui.colored_label(theme::danger(theme), text);
            }
        }
        ui.checkbox(&mut w.at_startup, "Mount when the computer starts");
        let folder_ok = self.windows || w.folder_check.as_ref().is_none_or(|(_, r)| r.is_ok());
        let ok = name_ok && label_ok && folder_ok && !w.mount_at.trim().is_empty();
        match next_back(ui, theme, ok, true) {
            Some(true) => w.step = 4,
            Some(false) => w.step = 2,
            None => {}
        }
    }

    /// The plan the steps add up to, if they are complete.
    fn plan(&self) -> Option<Plan> {
        let w = &self.wizard;
        let found = w.found.as_ref()?;
        let volume = found.get(w.volume)?.clone();
        let disk = match &self.local_disks {
            Some(Ok(d)) => d.get(w.cache_disk?)?.clone(),
            _ => return None,
        };
        let cache_size = w.cache_gib * GIB;
        Some(Plan {
            name: w.name.trim().to_string(),
            backend: found.kind.name.clone(),
            answers: found.answers.clone(),
            format: !volume.is_cachedisk(),
            volume,
            cache_root: disk.root,
            cache_size,
            write_log: if w.fast_writes { w.log.bytes(cache_size) } else { 0 },
            mount_at: w.mount_at.trim().to_string(),
            label: w.label.trim().to_string(),
            file_system: w.file_system.unwrap_or(if self.windows { FileSystem::Ntfs } else { FileSystem::Ext4 }),
            at_startup: w.at_startup,
        })
    }

    fn step_review(&mut self, ui: &mut Ui, theme: Theme) {
        Self::step_heading(ui, "Review", "Nothing has changed yet. Set up makes the drive.", theme);
        let Some(plan) = self.plan() else {
            ui.label("A step is not finished yet.");
            return;
        };
        egui::Grid::new("review").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
            let mut row = |k: &str, v: String| {
                ui.label(RichText::new(k).color(theme::weak(theme)));
                ui.label(v);
                ui.end_row();
            };
            if let Some(f) = &self.wizard.found {
                row("Kept on", f.kind.title.clone());
                // What was asked, but for secrets.
                for (q, v) in asked(&f.kind, &self.wizard.answers).into_iter().filter(|(q, _)| !q.secret()) {
                    row(&q.title, v);
                }
            }
            row(
                "Volume",
                match plan.volume.size_bytes {
                    Some(b) if b > 0 => format!("{}, {}", plan.volume.title, view::size(b)),
                    _ => plan.volume.title.clone(),
                },
            );
            row("Cache", format!("{} on {}", view::size(plan.cache_size), view::short_place(&plan.cache_root)));
            row(
                "Writes",
                if plan.write_log > 0 {
                    format!("Fast, with a write log of {} in the cache", view::size(plan.write_log))
                } else {
                    "Safest: each write waits until the volume has it".into()
                },
            );
            row("Drive", format!("{} at {}", plan.name, plan.mount_at));
            row("Mounts at startup", if plan.at_startup { "Yes".into() } else { "No".into() });
        });
        ui.add_space(6.0);
        // On Linux, the file system it makes is named.
        let fs = if self.windows { String::new() } else { format!("{} ", plan.file_system.name()) };
        match (&plan.volume.erases, plan.format) {
            (Some(e), true) => {
                ui.colored_label(
                    theme::danger(theme),
                    format!(
                        "On {}, set up erases {e}, then makes a new {fs}file system labelled \"{}\".",
                        plan.volume.title, plan.label
                    ),
                );
                if setup_command(&plan, self.platform) == "setup-erase" {
                    ui.label(
                        RichText::new("The password prompt asks to erase everything on the volume.")
                            .color(theme::weak(theme)),
                    );
                }
            }
            (None, true) => {
                ui.label(format!(
                    "Set up makes a new $disk volume on {}, then a new {fs}file system labelled \"{}\".",
                    plan.volume.title, plan.label
                ));
            }
            (_, false) => {
                ui.label(format!("{} is already a $disk drive: what it holds stays.", plan.volume.title));
            }
        }
        let w = &mut self.wizard;
        steps(ui, theme, &self.progress, w.setting_up, w.error.is_some());
        if let Some(e) = &w.error {
            ui.colored_label(theme::danger(theme), capitalized(e));
        }
        ui.add_space(8.0);
        let mut set_up = false;
        ui.horizontal(|ui| {
            if ui.add_enabled(!w.setting_up, Button::new("Back")).clicked() {
                w.step = 3;
            }
            if ui.add_enabled(!w.setting_up, primary_button(theme, "Set up")).clicked() {
                set_up = true;
            }
            if w.setting_up && self.progress.is_empty() {
                ui.spinner();
                ui.label("Waiting for permission\u{2026}");
            }
        });
        if set_up {
            w.setting_up = true;
            w.error = None;
            self.progress.clear();
            self.worker.send(Job::SetUp(Box::new(plan)));
        }
    }
}

/// The smallest cache the steps offer.
const MIN_CACHE_GIB: u64 = 8;

/// The most cache a file system can take: nine tenths of its free space,
/// leaving at least 8 GiB.
fn max_cache_gib(d: &LocalDisk) -> u64 {
    (d.free_bytes / 10 * 9).min(d.free_bytes.saturating_sub(8 * GIB)) / GIB
}

/// A first guess at the cache's size: a third of the free space, at most
/// 1 TiB, and no more than holds all of the volume (`whole` GiB, where
/// known).
fn default_cache_gib(d: &LocalDisk, whole: Option<u64>) -> u64 {
    let gib = (d.free_bytes / 3 / GIB).clamp(MIN_CACHE_GIB, 1024).min(max_cache_gib(d).max(MIN_CACHE_GIB));
    whole.map_or(gib, |whole| gib.min(whole.max(MIN_CACHE_GIB)))
}

/// The cache that holds all of a volume of `size` bytes, in GiB: room for
/// all of it, the two maps of that room (a 8192nd each, see
/// cachedisk_engine::format; counted twice to be safe), a few MiB of headers,
/// and the write log `log_for` gives a cache of a size (in bytes).
fn whole_volume_cache_gib(size: u64, log_for: impl Fn(u64) -> u64) -> u64 {
    let mut gib = 0;
    loop {
        let log = log_for(gib * GIB);
        let need = (size + size / 2048 + log + (4 << 20)).div_ceil(GIB);
        if need <= gib {
            return gib;
        }
        gib = need;
    }
}

/// The name a drive on a volume gets at first: the one its backend
/// suggests (the volume's own name), else the label of the $disk volume it
/// is, else the backend's name; with a number after it when a drive here has
/// that name already.
fn suggested_name(v: &Candidate, backend: &str, drives: &[DriveInfo]) -> String {
    let label = v.contents.as_ref().filter(|_| v.is_cachedisk()).map(|c| c.label.to_ascii_lowercase());
    let base = [v.name.clone(), label, Some(backend.to_ascii_lowercase())]
        .into_iter()
        .flatten()
        .find(|n| valid_name(n))
        .unwrap_or_else(|| "drive".into());
    let free = |n: &String| valid_name(n) && !drives.iter().any(|d| d.name == *n);
    std::iter::once(base.clone()).chain((2..100).map(|i| format!("{base}{i}"))).find(free).unwrap_or(base)
}

/// The write log for fast writes: a sixteenth of the cache, 1 to 64 GiB.
pub fn write_log_size(cache: u64) -> u64 {
    (cache / 16 / GIB).clamp(1, 64) * GIB
}

/// The smallest write log cachedisk setup takes.
const MIN_LOG: u64 = 64 << 20;

/// The biggest write log a cache of `cache` bytes takes, in whole MiB: a
/// little under half of it. cachedisk setup takes a log only if the cache
/// keeps at least as much room for cached data, besides its map (two
/// copies of 32 bytes per 256 KiB line, in whole MiB, after its first MiB).
/// This leaves room for the biggest map such a cache can have, so it never
/// offers more than setup takes.
fn max_log(cache: u64) -> u64 {
    const MIB: u64 = 1 << 20;
    let cache = cache / MIB * MIB;
    let map = (4096 + cache / (256 << 10) * 32).next_multiple_of(MIB);
    (cache.saturating_sub(MIB + 2 * map + (256 << 10)) / 2) / MIB * MIB
}

/// The write log's size in a cache's settings, for fast writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogSize {
    /// The suggested size: a sixteenth of the cache, 1 to 64 GiB.
    Suggested,
    /// The drive's write log as it is (bytes; 0 for none), kept while it
    /// takes at most an eighth of the cache, else the suggested size.
    Current(u64),
    /// A size chosen with the slider, in bytes.
    Chosen(u64),
}

impl LogSize {
    /// The write log a cache of `cache` bytes gets.
    pub fn bytes(self, cache: u64) -> u64 {
        match self {
            LogSize::Current(now) if now > 0 && now <= cache / 8 => now,
            LogSize::Suggested | LogSize::Current(_) => write_log_size(cache),
            LogSize::Chosen(b) => b.clamp(MIN_LOG, max_log(cache).max(MIN_LOG)),
        }
    }
}

/// The write log's slider, under Fast: whole GiB, from 1 GiB to a little
/// under half of the cache, with what it leaves for cached reads.
fn write_log_control(ui: &mut Ui, theme: Theme, enabled: bool, cache: u64, log: &mut LogSize) {
    let now = log.bytes(cache);
    let suggested = write_log_size(cache);
    let max = (max_log(cache) / GIB).max(1);
    ui.indent("write-log", |ui| {
        ui.horizontal(|ui| {
            let label = ui.label("Write log");
            let mut gib = ((now + GIB / 2) / GIB).clamp(1, max);
            let slider = Slider::new(&mut gib, 1..=max).suffix(" GiB").logarithmic(true);
            let r = ui.add_enabled(enabled, slider).labelled_by(label.id).on_hover_text(
                "Writes wait here until the volume has them. Once it is full, writes go at the volume's speed.",
            );
            if r.changed() {
                *log = LogSize::Chosen(gib * GIB);
            }
            if now != suggested {
                let text = format!("Use {} (suggested)", view::size(suggested));
                if ui.add_enabled(enabled, Button::new(text)).clicked() {
                    *log = LogSize::Suggested;
                }
            }
        });
        let now = log.bytes(cache);
        ui.label(
            RichText::new(format!(
                "{} for writes waiting for the volume, {} for cached reads.",
                view::size(now),
                view::size(cache.saturating_sub(now))
            ))
            .color(theme::weak(theme)),
        );
    });
}

/// A drive's cache as it is.
struct CacheNow {
    path: String,
    size: u64,
    /// Its write log; 0 for none.
    log: u64,
}

/// A drive's cache, from its settings (what cachedisk reads when it starts),
/// else from its status file.
fn cache_now(d: &DriveInfo) -> Option<CacheNow> {
    let (set, st) = (d.settings.as_ref(), d.status.as_ref());
    Some(CacheNow {
        path: set.and_then(|s| s.cache_path.clone()).or_else(|| st.and_then(|s| s.cache_path.clone()))?,
        size: set.and_then(|s| s.cache_size_bytes).or_else(|| st.and_then(|s| s.cache_size))?,
        log: set.and_then(|s| s.log_size_bytes).or_else(|| st.and_then(|s| s.log_size)).unwrap_or(0),
    })
}

/// `300 GiB on C:, with a write log of 8 GiB`.
fn cache_text(size: u64, place: &str, log: u64) -> String {
    if log > 0 {
        format!("{} on {place}, with a write log of {}", view::size(size), view::size(log))
    } else {
        format!("{} on {place}, without a write log", view::size(size))
    }
}

/// The local file system a path is on: the one whose root is the longest
/// start of it.
fn disk_holding(disks: &[LocalDisk], path: &str) -> Option<usize> {
    let path = path.to_ascii_lowercase();
    disks
        .iter()
        .enumerate()
        .filter(|(_, d)| {
            let root = d.root.to_ascii_lowercase();
            let root = root.trim_end_matches(['\\', '/']);
            path.strip_prefix(root).is_some_and(|rest| rest.starts_with(['\\', '/']))
        })
        .max_by_key(|(_, d)| d.root.len())
        .map(|(i, _)| i)
}

/// A place for a cache, as the Cache step lists it: `C: NVMe SSD, 612 GiB
/// free`.
fn local_disk_label(d: &LocalDisk) -> String {
    let place = view::short_place(&d.root);
    let kind = match d.kind.as_str() {
        "ssd" => "SSD",
        "hdd" => "hard disk",
        _ => "disk",
    };
    let on = [d.bus.as_str(), kind].iter().filter(|x| !x.is_empty()).copied().collect::<Vec<_>>().join(" ");
    let mut text = format!("{place} {on}, {} free", view::size(d.free_bytes));
    match d.unsuitable.as_deref() {
        Some(why) if d.kind == "hdd" => text += &format!(" ({})", why.trim_start_matches("a hard disk: ")),
        Some(why) => text += &format!(" ({why})"),
        None => {}
    }
    text
}

/// A drive name cachedisk setup takes: letters, digits and dashes, not at
/// either end.
pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

/// A file system label Windows takes: at most 32 characters, none of
/// `" \ / * ? < > |`.
pub fn valid_label(s: &str) -> bool {
    s.chars().count() <= 32 && !s.chars().any(|c| c.is_control() || "\"\\/*?<>|".contains(c))
}

/// The steps of a set up or remove so far: the ones done, then the one
/// under way, or the one that failed.
fn steps(ui: &mut Ui, theme: Theme, steps: &[String], running: bool, failed: bool) {
    if steps.is_empty() {
        return;
    }
    ui.add_space(6.0);
    for (i, step) in steps.iter().enumerate() {
        let last = i + 1 == steps.len();
        ui.horizontal(|ui| {
            if last && running {
                ui.spinner();
                ui.label(format!("{step}\u{2026}"));
            } else if last && failed {
                ui.colored_label(theme::danger(theme), format!("{step}: failed"));
            } else {
                ui.label(RichText::new(format!("{step}: done")).color(theme::weak(theme)));
            }
        });
    }
}

fn danger_button(theme: Theme, text: &str) -> Button<'static> {
    Button::new(RichText::new(text.to_string()).color(Color32::WHITE)).fill(theme::danger(theme))
}

/// Drive letters in use by local disks and by drives.
fn used_letters(disks: Option<&Result<Vec<LocalDisk>, String>>, drives: &[DriveInfo]) -> HashSet<char> {
    let mut used: HashSet<char> = ['A', 'B', 'C'].into();
    if let Some(Ok(d)) = disks {
        used.extend(d.iter().filter_map(|d| d.root.chars().next()).map(|c| c.to_ascii_uppercase()));
    }
    for d in drives {
        used.extend(d.volumes.iter().filter_map(|v| v.at.chars().next()).map(|c| c.to_ascii_uppercase()));
    }
    used
}

/// Where a new drive goes by default: the free letter the name starts
/// with, else the first free one from G; or /mnt/NAME.
fn default_mount_at(windows: bool, name: &str, disks: &[LocalDisk], drives: &[DriveInfo]) -> String {
    if windows {
        let used = used_letters(Some(&Ok(disks.to_vec())), drives);
        let first = name.chars().next().map(|c| c.to_ascii_uppercase()).filter(|c| ('D'..='Z').contains(c));
        first
            .into_iter()
            .chain('G'..='Z')
            .chain('D'..='F')
            .find(|c| !used.contains(c))
            .map(|c| format!("{c}:"))
            .unwrap_or_default()
    } else {
        format!("/mnt/{name}")
    }
}

/// Puts the content in a centred column of at most [`COLUMN`] points.
fn column(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    let r = ui.available_rect_before_wrap();
    let w = r.width().min(COLUMN);
    let rect = Rect::from_min_size(egui::pos2(r.center().x - w / 2.0, r.top()), egui::vec2(w, r.height()));
    ui.scope_builder(UiBuilder::new().max_rect(rect).layout(Layout::top_down(Align::Min)), add);
}

/// A card: a rounded, bordered box.
fn card<R>(ui: &mut Ui, theme: Theme, add: impl FnOnce(&mut Ui) -> R) -> R {
    let (fill, border) = theme::card(theme);
    Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(10)
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// A coloured note across the column.
fn note_frame(ui: &mut Ui, color: Color32, add: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(color.gamma_multiply(0.12))
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.5)))
        .corner_radius(8)
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        });
    ui.add_space(8.0);
}

fn primary_button(theme: Theme, text: &str) -> Button<'static> {
    let fg = if theme == Theme::Dark { Color32::from_rgb(10, 20, 40) } else { Color32::WHITE };
    Button::new(RichText::new(text.to_string()).color(fg)).fill(theme::accent(theme))
}

fn primary(ui: &mut Ui, theme: Theme, text: &str) -> egui::Response {
    ui.add(primary_button(theme, text))
}

/// A small rounded label in the health's colour.
fn pill(ui: &mut Ui, theme: Theme, text: &str, h: Health) {
    let c = theme::health(theme, h);
    Frame::new().fill(c.gamma_multiply(0.15)).corner_radius(10).inner_margin(Margin::symmetric(8, 2)).show(ui, |ui| {
        ui.label(RichText::new(text).color(c).size(12.5));
    });
}

/// A thin bar filled to `fraction`; nothing when that is not known.
fn bar(ui: &mut Ui, theme: Theme, b: &Bar, color: Color32) {
    let Some(f) = b.fraction else { return };
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 8.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 4.0, theme::track(theme));
    let f = f.clamp(0.0, 1.0);
    if f > 0.0 {
        let w = (rect.width() * f).max(8.0).min(rect.width());
        p.rect_filled(Rect::from_min_size(rect.min, egui::vec2(w, rect.height())), 4.0, color);
    }
}

/// A bar of a given width, filled to `fraction`; its track only when that
/// is not known (so that what follows lines up).
fn bar_sized(ui: &mut Ui, theme: Theme, b: &Bar, color: Color32, width: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 8.0), Sense::hover());
    let Some(f) = b.fraction else { return };
    let p = ui.painter();
    p.rect_filled(rect, 4.0, theme::track(theme));
    let f = f.clamp(0.0, 1.0);
    if f > 0.0 {
        let w = (rect.width() * f).max(8.0).min(rect.width());
        p.rect_filled(Rect::from_min_size(rect.min, egui::vec2(w, rect.height())), 4.0, color);
    }
}

/// At most `max` characters, the last of them `…` when it is cut.
fn shortened(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
    t.push('\u{2026}');
    t
}

/// A folder in `path`.
fn child_path(path: &str, name: &str, sep: char) -> String {
    if path.ends_with(sep) {
        format!("{path}{name}")
    } else {
        format!("{path}{sep}{name}")
    }
}

/// The folder holding `path`, but none above `root`.
fn parent_path(path: &str, root: &str, sep: char) -> Option<String> {
    let (p, r) = (path.trim_end_matches(sep), root.trim_end_matches(sep));
    if p.len() <= r.len() {
        return None;
    }
    let head = &p[..p.rfind(sep)?];
    Some(if head.len() <= r.len() { root.to_string() } else { head.to_string() })
}

/// A drive's card on the Drives screen.
fn drive_card(ui: &mut Ui, theme: Theme, v: &DriveView, name: &str, busy: bool) -> Option<Action> {
    let mut action = None;
    card(ui, theme, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new(&v.title).family(theme::semibold()).size(17.0));
            pill(ui, theme, &v.pill, v.health);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Manage").clicked() {
                    action = Some(Action::Manage(name.to_string()));
                }
                if busy {
                    ui.spinner();
                    ui.label(RichText::new("Waiting for permission\u{2026}").color(theme::weak(theme)));
                } else if v.can_unmount {
                    if ui.button("Unmount").clicked() {
                        action = Some(Action::Unmount(name.to_string()));
                    }
                } else if v.can_mount && primary(ui, theme, "Mount").clicked() {
                    action = Some(Action::Mount(name.to_string()));
                }
            });
        });
        // What holds the drive, then how it is reached.
        if let Some(s) = &v.source {
            ui.label(RichText::new(s).color(theme::weak(theme)).small());
        }
        if let Some(n) = &v.nas {
            ui.label(RichText::new(n).color(theme::weak(theme)));
        }
        if let Some(s) = &v.space {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label("Space on the drive");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(&s.text).color(theme::weak(theme)));
                });
            });
            bar(ui, theme, s, theme::accent(theme));
        }
        if let Some(c) = &v.cache {
            ui.add_space(4.0);
            ui.label(&c.text);
            bar(ui, theme, c, theme::health(theme, Health::Good));
        }
        let mut lines: Vec<&str> = Vec::new();
        lines.extend(v.reads.as_deref());
        lines.extend(v.writes.as_deref());
        lines.extend(v.notes.iter().map(String::as_str));
        if !lines.is_empty() {
            ui.add_space(2.0);
        }
        for l in lines {
            ui.label(RichText::new(l).color(theme::weak(theme)));
        }
    });
    action
}

/// A text field with a label that screen readers announce with it.
fn labelled_text(ui: &mut Ui, theme: Theme, label: &str, value: &mut String, password: bool) {
    let l = ui.label(label);
    // A box of its own: egui's plain field is white on the white card.
    let id = ui.make_persistent_id(("field", label));
    let (fill, border) = theme::field(theme);
    let border = if ui.memory(|m| m.has_focus(id)) { theme::accent(theme) } else { border };
    let frame =
        Frame::new().fill(fill).stroke(Stroke::new(1.0, border)).corner_radius(6).inner_margin(Margin::symmetric(8, 5));
    ui.add(TextEdit::singleline(value).id(id).password(password).frame(frame).desired_width(320.0)).labelled_by(l.id);
}

/// A choice drawn as a card: a radio button with its title, and a line on
/// what it is. True when it was clicked.
fn choice_card(ui: &mut Ui, theme: Theme, picked: bool, enabled: bool, title: &str, about: &str) -> bool {
    let (fill, border) = theme::field(theme);
    let stroke = if picked { Stroke::new(1.5, theme::accent(theme)) } else { Stroke::new(1.0, border) };
    let mut clicked = false;
    Frame::new().fill(fill).stroke(stroke).corner_radius(8).inner_margin(Margin::symmetric(10, 8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        let title = RichText::new(title).family(theme::semibold());
        clicked = ui.add_enabled(enabled, RadioButton::new(picked, title)).clicked();
        // Under the title, and wrapped to the card.
        Frame::new().inner_margin(Margin { left: 22, right: 0, top: 0, bottom: 0 }).show(ui, |ui| {
            ui.label(RichText::new(about).color(theme::weak(theme)));
        });
    });
    ui.add_space(4.0);
    clicked
}

/// What a volume holds, or why it cannot be used, in a few words.
fn volume_state(v: &Candidate) -> String {
    let state = match (&v.in_use_by, &v.blocked, &v.contents) {
        (Some(d), _, _) => format!("used by the drive {d} on this computer"),
        (None, Some(_), _) => "cannot be used".to_string(),
        (None, None, Some(c)) if c.kind == "blank" => "blank".to_string(),
        (None, None, Some(c)) if c.kind == "cachedisk" && c.label.is_empty() => "already a $disk drive".to_string(),
        (None, None, Some(c)) if c.kind == "cachedisk" => format!("already a $disk drive (\"{}\")", c.label),
        (None, None, Some(c)) if c.what.is_empty() => "holds other data".to_string(),
        (None, None, Some(c)) => format!("holds other data ({})", c.what),
        (None, None, None) => "what it holds is not known".to_string(),
    };
    match v.size_bytes {
        Some(b) if b > 0 => format!("{}, {state}", view::size(b)),
        _ => state,
    }
}

/// The warnings that every one of two or more volumes has.
fn common_warnings(volumes: &[Candidate]) -> Vec<String> {
    match volumes {
        [first, rest @ ..] if !rest.is_empty() => {
            first.warnings.iter().filter(|w| rest.iter().all(|v| v.warnings.contains(w))).cloned().collect()
        }
        _ => Vec::new(),
    }
}

/// A volume on the Volume step: a radio button with its title, then its
/// size and what it holds; its details; what picking it erases; reasons to
/// think twice (but those said above all of them); and why it cannot be
/// picked. True when it was clicked.
fn volume_choice(ui: &mut Ui, theme: Theme, v: &Candidate, said: &[String], picked: bool) -> bool {
    let mut clicked = false;
    ui.horizontal_wrapped(|ui| {
        clicked = ui.add_enabled(v.usable(), RadioButton::new(picked, &v.title)).clicked();
        ui.label(RichText::new(volume_state(v)).color(theme::weak(theme)));
    });
    ui.horizontal(|ui| {
        ui.add_space(22.0);
        ui.vertical(|ui| {
            let weak = theme::weak(theme);
            if !v.detail.is_empty() {
                ui.label(RichText::new(&v.detail).color(weak).small());
            }
            match (&v.blocked, &v.in_use_by) {
                (Some(why), None) => {
                    ui.label(RichText::new(format!("Cannot be used: {why}")).color(weak).small());
                }
                (None, None) => {
                    if let (Some(e), false) = (&v.erases, v.is_cachedisk()) {
                        let text = RichText::new(format!("Setting a drive up here erases {e}")).small();
                        ui.colored_label(theme::danger(theme), text);
                    }
                    if let (None, Some(why)) = (&v.contents, &v.contents_error) {
                        ui.label(RichText::new(format!("What it holds is not known: {why}")).color(weak).small());
                    }
                    for warning in v.warnings.iter().filter(|w| !said.contains(w)) {
                        let text = RichText::new(capitalized(warning)).small();
                        ui.colored_label(theme::health(theme, Health::Waiting), text);
                    }
                }
                _ => {}
            }
        });
    });
    ui.add_space(4.0);
    clicked
}

/// Back and Next; `Some(true)` for Next, `Some(false)` for Back.
fn next_back(ui: &mut Ui, theme: Theme, next_ok: bool, has_back: bool) -> Option<bool> {
    let mut out = None;
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        if has_back && ui.button("Back").clicked() {
            out = Some(false);
        }
        if ui.add_enabled(next_ok, primary_button(theme, "Next")).clicked() {
            out = Some(true);
        }
    });
    out
}

/// `a`, `a and b`, `a, b and c`.
fn list_names(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => one.to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// The first letter in capitals, but for cachedisk's own name (and its
/// services' names), which stays as it is written.
fn capitalized(s: &str) -> String {
    // Names of programs and services stay as they are written.
    if s.starts_with("cachedisk") || s.starts_with("nasdisk") {
        return s.to_string();
    }
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FoundContents;

    fn candidate(name: Option<&str>, kind: &str, label: &str) -> Candidate {
        let contents = FoundContents { kind: kind.into(), label: label.into(), ..FoundContents::default() };
        Candidate { name: name.map(Into::into), contents: Some(contents), ..Candidate::default() }
    }

    #[test]
    fn a_drive_is_named_after_its_volume() {
        let none: [DriveInfo; 0] = [];
        let blank = |name| candidate(name, "blank", "");
        assert_eq!(suggested_name(&blank(Some("apptest")), "iscsi", &none), "apptest");
        assert_eq!(capitalized(&suggested_name(&blank(Some("apptest")), "iscsi", &none)), "Apptest");
        // A $disk volume: its label.
        assert_eq!(suggested_name(&candidate(None, "cachedisk", "Games"), "disk", &none), "games");
        // Neither: the backend's name, with a number where a drive has it.
        assert_eq!(suggested_name(&blank(None), "disk", &none), "disk");
        let taken = ["disk", "disk2"].map(|n| DriveInfo { name: n.into(), ..DriveInfo::default() });
        assert_eq!(suggested_name(&blank(None), "disk", &taken), "disk3");
        // A label that is no drive name is passed over.
        assert_eq!(suggested_name(&candidate(None, "cachedisk", "My games"), "nbd", &none), "nbd");
    }

    #[test]
    fn a_warning_all_volumes_have_is_said_once() {
        let warned =
            |w: &[&str]| Candidate { warnings: w.iter().map(|w| w.to_string()).collect(), ..Candidate::default() };
        let open = "not encrypted";
        assert_eq!(common_warnings(&[warned(&[open]), warned(&["removable", open])]), [open]);
        assert!(common_warnings(&[warned(&[open]), warned(&[])]).is_empty());
        // One volume keeps its own.
        assert!(common_warnings(&[warned(&[open])]).is_empty());
        assert!(common_warnings(&[]).is_empty());
    }

    #[test]
    fn a_volume_says_what_it_holds() {
        let sized = |c: Candidate| Candidate { size_bytes: Some(4 << 40), ..c };
        assert_eq!(volume_state(&sized(candidate(None, "blank", ""))), "4 TiB, blank");
        assert_eq!(volume_state(&candidate(None, "cachedisk", "Games")), "already a $disk drive (\"Games\")");
        let other = Candidate {
            contents: Some(FoundContents {
                kind: "other".into(),
                what: "an NTFS file system".into(),
                ..Default::default()
            }),
            ..Candidate::default()
        };
        assert_eq!(volume_state(&other), "holds other data (an NTFS file system)");
        let used =
            Candidate { in_use_by: Some("games".into()), blocked: Some("the drive games uses it".into()), ..other };
        assert_eq!(volume_state(&used), "used by the drive games on this computer");
        let locked =
            Candidate { blocked: Some("login refused".into()), contents_error: Some("x".into()), ..Default::default() };
        assert_eq!(volume_state(&locked), "cannot be used");
        let unread =
            Candidate { contents_error: Some("only an administrator can read it".into()), ..Default::default() };
        assert_eq!(volume_state(&unread), "what it holds is not known");
    }

    #[test]
    fn the_cache_suggested_fits_the_volume() {
        let c = LocalDisk { free_bytes: 633 * GIB, kind: "ssd".into(), ..LocalDisk::default() };
        // A third of the free space, where the volume is bigger.
        assert_eq!(default_cache_gib(&c, None), 211);
        let fast = |cache| write_log_size(cache);
        assert_eq!(default_cache_gib(&c, Some(whole_volume_cache_gib(8 << 40, fast))), 211);
        // 16 GiB: room for it and a 1 GiB write log for fast writes.
        assert_eq!(whole_volume_cache_gib(16 * GIB, fast), 18);
        // 47 GiB: a 50 GiB cache gets a 3 GiB write log, so 51.
        assert_eq!(whole_volume_cache_gib(47 * GIB, fast), 51);
        assert_eq!(whole_volume_cache_gib(16 * GIB, |_| 0), 17);
        // A write log of 8 GiB chosen: 16 + 8, and a GiB for the maps.
        assert_eq!(whole_volume_cache_gib(16 * GIB, |cache| LogSize::Chosen(8 * GIB).bytes(cache)), 25);
        assert_eq!(default_cache_gib(&c, Some(18)), 18);
        // Never under the smallest cache the steps offer.
        assert_eq!(default_cache_gib(&c, Some(whole_volume_cache_gib(GIB, fast))), MIN_CACHE_GIB);
        // 8 TiB: its maps take 4 GiB.
        assert_eq!(whole_volume_cache_gib(8 << 40, |_| 0), 8192 + 4 + 1);
    }

    #[test]
    fn the_folder_list_goes_in_and_out_of_folders_but_not_above_the_drive() {
        assert_eq!(child_path(r"G:\", "SteamLibrary", '\\'), r"G:\SteamLibrary");
        assert_eq!(child_path(r"G:\SteamLibrary", "steamapps", '\\'), r"G:\SteamLibrary\steamapps");
        assert_eq!(child_path("/mnt/games", "SteamLibrary", '/'), "/mnt/games/SteamLibrary");
        assert_eq!(parent_path(r"G:\SteamLibrary\steamapps", r"G:\", '\\').as_deref(), Some(r"G:\SteamLibrary"));
        assert_eq!(parent_path(r"G:\SteamLibrary", r"G:\", '\\').as_deref(), Some(r"G:\"));
        assert_eq!(parent_path(r"G:\", r"G:\", '\\'), None);
        assert_eq!(parent_path("/mnt/games/SteamLibrary", "/mnt/games", '/').as_deref(), Some("/mnt/games"));
        assert_eq!(parent_path("/mnt/games/", "/mnt/games", '/'), None);
        assert_eq!(shortened("Iron Harbor", 34), "Iron Harbor");
        assert_eq!(shortened("A Very Long Name Indeed", 10), "A Very Lo\u{2026}");
    }

    #[test]
    fn the_write_log_size() {
        // Suggested: a sixteenth of the cache, 1 to 64 GiB.
        assert_eq!(LogSize::Suggested.bytes(8 * GIB), GIB);
        assert_eq!(LogSize::Suggested.bytes(512 * GIB), 32 * GIB);
        assert_eq!(LogSize::Suggested.bytes(4096 * GIB), 64 * GIB);
        // The drive's own, while it takes at most an eighth of the cache.
        assert_eq!(LogSize::Current(8 * GIB).bytes(200 * GIB), 8 * GIB);
        assert_eq!(LogSize::Current(8 * GIB).bytes(32 * GIB), 2 * GIB);
        assert_eq!(LogSize::Current(0).bytes(200 * GIB), 12 * GIB);
        // Chosen: a little under half of the cache at most, at least 64 MiB.
        assert_eq!(LogSize::Chosen(100 * GIB).bytes(1024 * GIB), 100 * GIB);
        assert_eq!(LogSize::Chosen(100 * GIB).bytes(150 * GIB), 76780 << 20);
        assert_eq!(LogSize::Chosen(1).bytes(150 * GIB), MIN_LOG);
    }

    #[test]
    fn the_biggest_write_log_is_one_setup_takes() {
        // cachedisk setup takes a write log of at most 510 MiB for a 1 GiB
        // cache, 1022 MiB for 2 GiB and 4094 MiB for 8 GiB (its own tests
        // say so): half of the cache is too much. A 2 GiB cache with a 1 GiB
        // log was refused on a PC in use (2026-12-22). max_log stays at or
        // under what setup takes.
        assert_eq!(max_log(GIB + 3), 510 << 20);
        assert_eq!(max_log(2 * GIB), 1022 << 20);
        assert_eq!(max_log(8 * GIB), 4093 << 20);
        // The slider's top for the smallest cache it offers: 3 GiB, not 4.
        assert_eq!(max_log(MIN_CACHE_GIB * GIB) / GIB, 3);
        assert_eq!(max_log(9 * GIB) / GIB, 4);
        assert!(max_log(40 << 40) < 20 << 40);
    }
}
