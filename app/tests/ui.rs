//! The window, clicked through: the Drives screen, Mount and Unmount,
//! Manage, the five steps of Add a drive, Install and Uninstall, against the
//! demo (whose clock stands still). Screenshots of each screen are compared with
//! tests/snapshots on Linux, where they were made (`UPDATE_SNAPSHOTS=1
//! cargo test` makes them again); other systems draw text slightly
//! differently.

use cachedisk_app::app::Screen;
use cachedisk_app::backend::{Answers, Backend, CacheChange, Demo, Install, Plan, Platform, TrayState};
use cachedisk_app::model::{BackendKind, DriveInfo, DriveList, LocalDisk, Status, VolumeList};
use cachedisk_app::{theme, App};
use eframe::egui::{self, accesskit, accesskit::Role, Theme};
use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::{Harness, SnapshotOptions};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// 2026-12-12 14:00 UTC.
const NOW: u64 = 1_797_084_000;

fn harness_with(backend: Arc<dyn Backend>, theme_: Theme) -> Harness<'static, App> {
    harness_sized(backend, theme_, 720.0)
}

fn harness_sized(backend: Arc<dyn Backend>, theme_: Theme, height: f32) -> Harness<'static, App> {
    Harness::builder()
        .with_size(egui::vec2(900.0, height))
        .with_theme(theme_)
        .with_render_cursor(false)
        .with_context_setup(theme::install)
        .build_ui_state(|ui, app: &mut App| app.show(ui), App::for_tests(backend))
}

/// The demo as it looks on Windows (drive letters), the system the
/// screenshots show.
fn harness() -> Harness<'static, App> {
    harness_with(Arc::new(Demo::at(NOW, Platform::Windows)), Theme::Light)
}

/// Compares with the snapshot on Linux; elsewhere only draws it.
fn snapshot(h: &mut Harness<'_, App>, name: &str) {
    if cfg!(target_os = "linux") {
        h.snapshot_options(name, &SnapshotOptions::new().threshold(1.0).max_failed_pixels(40));
    } else {
        let _ = h.render();
    }
}

fn has(h: &Harness<'_, App>, text: &str) -> bool {
    h.query_all_by_label_contains(text).next().is_some()
}

#[test]
fn the_drives_screen_shows_each_drive() {
    let mut h = harness();
    h.run();
    for text in [
        "Mounted",
        "Unmounted",
        "NAS connected",
        "Space on the drive",
        "1.1 TiB used of 8 TiB",
        "Cache on",
        "96% of reads came from the SSD in the last minute",
        "Not yet on the NAS: 1.2 GiB, being sent at 310 MiB/s",
        "Everything is on the disk",
        "NAS volume iqn.2005-10.org.freenas.ctl:games at nas.local:3260",
        "Disk partition 3F0E9C1A-5B2D-4C8E-9F7A-1B2C3D4E5F60",
        "Mount at startup is off",
        "Demo: these drives are made up",
    ] {
        assert!(has(&h, text), "{text:?} is missing");
    }
    snapshot(&mut h, "drives");
}

#[test]
fn the_drives_screen_in_dark() {
    let mut h = harness_with(Arc::new(Demo::at(NOW, Platform::Windows)), Theme::Dark);
    h.run();
    assert!(has(&h, "NAS connected"));
    snapshot(&mut h, "drives-dark");
}

#[test]
fn unmount_and_mount_change_the_cards() {
    let mut h = harness();
    h.run();
    h.get_by_label("Unmount").click();
    h.run();
    assert_eq!(h.query_all_by_label("Unmounted").count(), 2);
    assert!(has(&h, "Done: games is unmounted."));
    // The first card's Mount now: games.
    h.query_all_by_label("Mount").next().unwrap().click();
    h.run();
    assert!(has(&h, "Done: games is mounted."));
    assert_eq!(h.query_all_by_label("Unmounted").count(), 1);
    h.get_by_label("Dismiss").click();
    h.run();
    assert!(!has(&h, "Done:"));
}

#[test]
fn manage_shows_what_the_drive_is_made_of() {
    let mut h = harness();
    h.run();
    h.query_all_by_label("Manage").next().unwrap().click();
    h.run();
    for text in ["Manage games", "Cache file", "games-cache.bin", "Write log", "32 GiB, 1.2 GiB not yet on the NAS"] {
        assert!(has(&h, text), "{text:?} is missing");
    }
    snapshot(&mut h, "manage");
    h.get_by_label_contains("Drives").click();
    h.run();
    assert!(has(&h, "Add a drive"));
}

const MEDIA: &str = "iqn.2005-10.org.freenas.ctl:media";

#[test]
fn add_a_drive_in_five_steps() {
    let mut h = harness();
    h.run();
    h.get_by_label("Add a drive").click();
    h.run();
    assert!(has(&h, "Where is the drive kept?"));
    // Each backend that sets drives up, the first one picked; not a file,
    // which is set up by hand.
    for title in ["NAS volume (TrueNAS or another iSCSI NAS)", "Disk partition", "NBD export"] {
        assert!(has(&h, title), "{title:?} is missing");
    }
    assert!(!has(&h, "for tests, and for any disk"));
    assert!(has(&h, "CHAP user name"));
    // The CHAP secret is asked for once there is a CHAP user name.
    assert!(h.query_by_label("CHAP secret").is_none());
    // Find volumes waits for an address.
    assert!(h.get_by_label("Find volumes").accesskit_node().is_disabled());
    type_into(&mut h, "NAS address", "nas.local");
    snapshot(&mut h, "add-source");
    h.get_by_label("Find volumes").click();
    h.run();

    assert!(has(&h, "Which volume?"));
    // Where the search looked.
    assert!(has(&h, "nas.local:3260"));
    // The blank volume is picked.
    assert_eq!(h.get_by_label(MEDIA).accesskit_node().toggled(), Some(accesskit::Toggled::True));
    // The volume the games drive uses cannot be picked again.
    assert!(has(&h, "8 TiB, used by the drive games on this computer"));
    assert!(h.get_by_label("iqn.2005-10.org.freenas.ctl:games").accesskit_node().is_disabled());
    // A volume that holds other data needs the erase box ticked.
    h.get_by_label("iqn.2005-10.org.freenas.ctl:backup").click();
    h.run();
    assert!(has(&h, "Setting a drive up here erases what it holds (an NTFS file system)"));
    assert!(h.get_by_label("Next").accesskit_node().is_disabled());
    h.get_by_label("Erase what it holds (an NTFS file system)").click();
    h.run();
    assert!(!h.get_by_label("Next").accesskit_node().is_disabled());
    h.get_by_label(MEDIA).click();
    h.run();
    snapshot(&mut h, "add-volume");
    h.get_by_label("Next").click();
    h.run();

    assert!(has(&h, "Where does the cache go?"));
    assert!(has(&h, "too slow for a cache"));
    snapshot(&mut h, "add-cache");
    h.get_by_label("Next").click();
    h.run();

    assert!(has(&h, "The drive"));
    // Windows: a drive letter, the name's own letter when it is free.
    let letter = h.get_by_role_and_label(Role::ComboBox, "Drive letter");
    assert_eq!(letter.accesskit_node().value().as_deref(), Some("M:"));
    snapshot(&mut h, "add-drive");
    h.get_by_label("Next").click();
    h.run();

    assert!(has(&h, "Review"));
    for text in [
        "NAS volume (TrueNAS or another iSCSI NAS)",
        "nas.local",
        "iqn.2005-10.org.freenas.ctl:media, 4 TiB",
        "Set up makes a new $disk volume on iqn.2005-10.org.freenas.ctl:media, then a new file system labelled \"Media\".",
        "media at M:",
    ] {
        assert!(has(&h, text), "{text:?} is missing");
    }
    snapshot(&mut h, "add-review");
    h.get_by_label("Set up").click();
    h.run();
    assert!(has(&h, "Done: the drive media is set up and mounted at M:."));
    assert_eq!(h.query_all_by_label("Mounted").count(), 2);
    // The new drive says what holds it.
    assert!(has(&h, "NAS volume iqn.2005-10.org.freenas.ctl:media at nas.local:3260"));
}

/// Types over what the text box labelled `label` holds (a password box
/// too).
fn type_into(h: &mut Harness<'_, App>, label: &str, text: &str) {
    let secret = h.query_by_role_and_label(Role::PasswordInput, label).is_some();
    let role = if secret { Role::PasswordInput } else { Role::TextInput };
    h.get_by_role_and_label(role, label).focus();
    h.run();
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run();
    h.get_by_role_and_label(role, label).type_text(text);
    h.run();
}

#[test]
fn a_chap_secret_goes_with_a_chap_user_name() {
    let mut h = harness();
    h.run();
    h.get_by_label("Add a drive").click();
    h.run();
    type_into(&mut h, "NAS address", "nas.local");
    type_into(&mut h, "CHAP user name", "cachedisk");
    // Now the secret too.
    assert!(h.get_by_label("Find volumes").accesskit_node().is_disabled());
    type_into(&mut h, "CHAP secret", "a-chap-secret-1");
    // Below the window's edge now: scrolled to first.
    h.get_by_label("Find volumes").scroll_to_me();
    h.run();
    h.get_by_label("Find volumes").click();
    h.run();
    assert!(has(&h, "Which volume?"));
    for _ in 0..3 {
        h.get_by_label("Next").click();
        h.run();
    }
    // The review names the user but never shows the secret.
    assert!(has(&h, "CHAP user name"));
    assert!(!has(&h, "a-chap-secret-1"));
}

#[test]
fn add_a_drive_on_a_disk_of_this_computer() {
    let mut h = harness();
    h.run();
    h.get_by_label("Add a drive").click();
    h.run();
    h.get_by_label("Disk partition").click();
    h.run();
    // Nothing to ask: the disks are this computer's.
    assert!(h.query_by_label("NAS address").is_none());
    h.get_by_label("Find volumes").click();
    h.run();
    assert!(has(&h, "Which volume?"));
    // The disk the computer runs from is never offered.
    assert!(h.get_by_label("disk 0 (the whole disk)").accesskit_node().is_disabled());
    assert!(has(&h, "Cannot be used: disk 0 is the disk this computer runs from"));
    // The free space is picked: nothing is erased.
    let free = "disk 1 (free space from 1.5 TiB)";
    assert_eq!(h.get_by_label(free).accesskit_node().toggled(), Some(accesskit::Toggled::True));
    assert!(has(&h, "a new partition in free space; nothing is erased"));
    // The old backup partition, replaced, erases what it holds.
    h.get_by_label("disk 1, partition 1").click();
    h.run();
    assert!(has(&h, "Setting a drive up here erases the partition disk 1, partition 1 and what it holds"));
    assert!(h.get_by_label("Next").accesskit_node().is_disabled());
    // A USB disk is away while it is unplugged.
    assert!(has(&h, "A removable disk: the drive is away while it is unplugged"));
    h.get_by_label(free).click();
    h.run();
    snapshot(&mut h, "add-volume-disk");
    for _ in 0..3 {
        h.get_by_label("Next").click();
        h.run();
    }
    assert!(has(&h, "Review"));
    // A name, though free space has none: the backend's; D: is the SSD's.
    assert!(has(&h, "disk at H:"));
    assert!(has(&h, "Set up makes a new $disk volume on disk 1 (free space from 1.5 TiB)"));
    h.get_by_label("Set up").click();
    h.run();
    assert!(has(&h, "Done: the drive disk is set up and mounted at H:."));
    assert!(has(&h, "Waiting for the disk") || has(&h, "Disk connected"));
}

#[test]
fn add_a_drive_on_an_nbd_server() {
    let mut h = harness();
    h.run();
    h.get_by_label("Add a drive").click();
    h.run();
    h.get_by_label("NBD export").click();
    h.run();
    assert!(h.get_by_label("Find volumes").accesskit_node().is_disabled());
    type_into(&mut h, "NBD server", "nbd.lan");
    h.get_by_label("Find volumes").click();
    h.run();
    assert!(has(&h, "Which volume?"));
    // Over the network, NBD is neither private nor signed in.
    assert!(has(&h, "NBD has no login and is not encrypted"));
    assert!(has(&h, "nbd://nbd.lan:10809/vm-images"));
    for _ in 0..3 {
        h.get_by_label("Next").click();
        h.run();
    }
    assert!(has(&h, "vm-images at V:"));
    h.get_by_label("Set up").click();
    h.run();
    assert!(has(&h, "Done: the drive vm-images is set up and mounted at V:."));
    assert!(has(&h, "NBD export vm-images at nbd.lan:10809"));
}

#[test]
fn a_search_that_fails_says_why() {
    let mut h = harness();
    h.run();
    h.get_by_label("Add a drive").click();
    h.run();
    type_into(&mut h, "NAS address", "nowhere.invalid");
    h.get_by_label("Find volumes").click();
    h.run();
    // Still on the first step, to fix the address.
    assert!(has(&h, "Where is the drive kept?"));
    assert!(has(&h, "Cannot find nowhere.invalid: no such name"));
    assert!(!h.get_by_label("Find volumes").accesskit_node().is_disabled());
}

/// The demo, but setting up fails at the login to the NAS.
struct LoginFails(Demo);

impl Backend for LoginFails {
    fn drives(&self) -> Result<Vec<DriveInfo>, String> {
        self.0.drives()
    }
    fn status(&self, path: &str) -> Result<Status, String> {
        self.0.status(path)
    }
    fn local_disks(&self) -> Result<Vec<LocalDisk>, String> {
        self.0.local_disks()
    }
    fn mount(&self, d: &DriveInfo) -> Result<String, String> {
        self.0.mount(d)
    }
    fn unmount(&self, d: &DriveInfo) -> Result<String, String> {
        self.0.unmount(d)
    }
    fn allow_mount(&self, d: &DriveInfo) -> Result<String, String> {
        self.0.allow_mount(d)
    }
    fn backends(&self) -> Result<Vec<BackendKind>, String> {
        self.0.backends()
    }
    fn find_volumes(&self, kind: &BackendKind, answers: &Answers) -> Result<VolumeList, String> {
        self.0.find_volumes(kind, answers)
    }
    fn set_up(&self, _: &Plan, progress: &dyn Fn(&str)) -> Result<String, String> {
        progress("Checking the request");
        progress("Writing the drive's settings");
        progress("Logging in to the volume on the NAS");
        Err("cannot log in to the NAS volume: authentication failed (CHAP name or secret)".into())
    }
    fn remove(&self, d: &DriveInfo, delete_cache: bool, progress: &dyn Fn(&str)) -> Result<String, String> {
        self.0.remove(d, delete_cache, progress)
    }
    fn resize_cache(&self, _: &DriveInfo, _: &CacheChange, progress: &dyn Fn(&str)) -> Result<String, String> {
        progress("Writing everything back to the NAS and releasing the volume");
        Err("cachedisk-games refused to detach: game.exe has G:\\save.dat open. Close it and try again.".into())
    }
    fn grow(&self, _: &DriveInfo, progress: &dyn Fn(&str)) -> Result<String, String> {
        progress("Unmounting the drive");
        progress("Growing the drive to fill its volume on the NAS");
        Err("the NAS volume (8.0 TiB) has no room for a bigger drive than the 8.0 TiB it is: make the volume bigger \
             on the NAS first"
            .into())
    }
    fn platform(&self) -> Platform {
        Platform::Windows
    }
}

/// A computer where nasdisk 0.2 set up the drive games: migrate moves it,
/// or is refused while a program has it open.
struct FromNasdisk {
    demo: Demo,
    moved: AtomicBool,
    refused: bool,
}

impl FromNasdisk {
    fn new(refused: bool) -> FromNasdisk {
        FromNasdisk { demo: Demo::at(NOW, Platform::Windows), moved: AtomicBool::new(false), refused }
    }
}

impl Backend for FromNasdisk {
    fn drives(&self) -> Result<Vec<DriveInfo>, String> {
        let moved = self.moved.load(Ordering::SeqCst);
        Ok(self.demo.drives()?.into_iter().filter(|d| moved && d.name == "games").collect())
    }
    fn drive_list(&self) -> Result<DriveList, String> {
        let nasdisk_drives = if self.moved.load(Ordering::SeqCst) { Vec::new() } else { vec!["games".to_string()] };
        Ok(DriveList { drives: self.drives()?, nasdisk_drives })
    }
    fn migrate(&self, progress: &dyn Fn(&str)) -> Result<String, String> {
        progress("Looking for what nasdisk set up");
        progress("Stopping games (nasdisk-games)");
        if self.refused {
            return Err("nasdisk-games refused to stop: explorer.exe has G:\\ open. Close it and stop again \
                        (everything is as it was before)"
                .into());
        }
        progress("Moving C:\\ProgramData\\nasdisk to C:\\ProgramData\\cachedisk");
        self.moved.store(true, Ordering::SeqCst);
        Ok("the drive games runs as cachedisk-games".into())
    }
    fn status(&self, path: &str) -> Result<Status, String> {
        self.demo.status(path)
    }
    fn local_disks(&self) -> Result<Vec<LocalDisk>, String> {
        self.demo.local_disks()
    }
    fn mount(&self, d: &DriveInfo) -> Result<String, String> {
        self.demo.mount(d)
    }
    fn unmount(&self, d: &DriveInfo) -> Result<String, String> {
        self.demo.unmount(d)
    }
    fn allow_mount(&self, d: &DriveInfo) -> Result<String, String> {
        self.demo.allow_mount(d)
    }
    fn backends(&self) -> Result<Vec<BackendKind>, String> {
        self.demo.backends()
    }
    fn find_volumes(&self, kind: &BackendKind, answers: &Answers) -> Result<VolumeList, String> {
        self.demo.find_volumes(kind, answers)
    }
    fn set_up(&self, plan: &Plan, progress: &dyn Fn(&str)) -> Result<String, String> {
        self.demo.set_up(plan, progress)
    }
    fn remove(&self, d: &DriveInfo, delete_cache: bool, progress: &dyn Fn(&str)) -> Result<String, String> {
        self.demo.remove(d, delete_cache, progress)
    }
    fn resize_cache(&self, d: &DriveInfo, c: &CacheChange, progress: &dyn Fn(&str)) -> Result<String, String> {
        self.demo.resize_cache(d, c, progress)
    }
    fn grow(&self, d: &DriveInfo, progress: &dyn Fn(&str)) -> Result<String, String> {
        self.demo.grow(d, progress)
    }
    fn now(&self) -> u64 {
        self.demo.now()
    }
    fn platform(&self) -> Platform {
        Platform::Windows
    }
}

#[test]
fn a_drive_nasdisk_set_up_moves_to_cachedisk() {
    let mut h = harness_with(Arc::new(FromNasdisk::new(false)), Theme::Light);
    h.run();
    assert!(has(&h, "Move a drive from nasdisk"));
    assert!(has(&h, "nasdisk set up the drive games. Move it to $disk"));
    assert!(has(&h, "comes back at the same letter"));
    assert!(!has(&h, "No drives yet"), "a drive to move is not no drive");
    snapshot(&mut h, "drives-migrate");
    h.get_by_label("Move to $disk").click();
    h.run();
    assert!(has(&h, "Done: the drive games runs as cachedisk-games."));
    assert!(!has(&h, "Move a drive from nasdisk"));
    assert!(has(&h, "Games (G:)"), "the drive is listed once moved");
}

#[test]
fn a_move_that_is_refused_says_why() {
    let mut h = harness_with(Arc::new(FromNasdisk::new(true)), Theme::Light);
    h.run();
    h.get_by_label("Move to $disk").click();
    h.run();
    assert!(has(&h, "nasdisk-games refused to stop: explorer.exe has G:\\ open"));
    assert!(has(&h, "Stopping games (nasdisk-games)"));
    assert!(has(&h, "(everything is as it was before)"));
    assert!(has(&h, "Try again"));
    snapshot(&mut h, "drives-migrate-refused");
}

#[test]
fn a_set_up_that_fails_shows_where() {
    let mut h = harness_with(Arc::new(LoginFails(Demo::at(NOW, Platform::Windows))), Theme::Light);
    to_the_drive_step(&mut h);
    h.get_by_label("Next").click();
    h.run();
    h.get_by_label("Set up").click();
    h.run();
    assert!(has(&h, "Checking the request: done"));
    assert!(has(&h, "Logging in to the volume on the NAS: failed"));
    assert!(has(&h, "authentication failed (CHAP name or secret)"));
    // Still on the review, to go back and fix the sign-in.
    assert!(!h.get_by_label("Set up").accesskit_node().is_disabled());
    snapshot(&mut h, "add-failed");
}

#[test]
fn remove_a_drive() {
    let mut h = harness();
    h.run();
    h.query_all_by_label("Manage").next().unwrap().click();
    h.run();
    h.get_by_label("Remove\u{2026}").click();
    h.run();
    assert!(has(&h, "Remove games?"));
    assert!(has(&h, "Delete the cache too (1 TiB on C:)"));
    snapshot(&mut h, "manage-remove");
    // Cancel changes nothing.
    h.get_by_label("Cancel").click();
    h.run();
    assert!(!has(&h, "Remove games?"));
    h.get_by_label("Remove\u{2026}").click();
    h.run();
    h.get_by_label("Remove the drive").click();
    h.run();
    assert!(has(&h, "Done: the drive games is removed; its volume on the NAS keeps everything it holds."));
    assert!(has(&h, "Add a drive"));
    assert_eq!(h.query_all_by_label("Manage").count(), 1);
}

#[test]
fn a_drive_set_up_by_hand_can_stop_asking_for_permission() {
    let mut h = harness();
    h.run();
    // The games drive was set up by hand; scratch from the app.
    assert!(has(
        &h,
        "Mount and Unmount ask for administrator permission for games; Manage can stop that. Manage \
                     shows a drive's settings, cache and write log."
    ));
    h.query_all_by_label("Manage").next().unwrap().click();
    h.run();
    assert!(has(&h, "Mounting and unmounting games asks for administrator permission each time"));
    h.get_by_label("Mount and unmount without asking").click();
    h.run();
    assert!(has(&h, "Done: this account can mount and unmount the drive games without administrator rights."));
    assert!(h.query_by_label("Mount and unmount without asking").is_none());
    h.get_by_label("\u{2190} Drives").click();
    h.run();
    assert!(has(&h, "Manage shows a drive's settings, cache and write log."));
}

#[test]
fn resize_a_cache() {
    let mut h = harness();
    h.run();
    // scratch: 200 GiB on D:, with a write log of 8 GiB.
    h.query_all_by_label("Manage").nth(1).unwrap().click();
    h.run();
    h.get_by_label("Resize the cache\u{2026}").click();
    h.run();
    assert!(has(&h, "Resize the cache of scratch"));
    assert!(has(&h, "D: SATA SSD, 201 GiB free, where it is now"));
    assert!(has(&h, "200 GiB on D:, with a write log of 8 GiB"));
    // Nothing changes yet.
    assert!(h.get_by_label("Resize the cache").accesskit_node().is_disabled());
    h.get_by_role_and_label(Role::Slider, "Cache size").set_value_accesskit(300.0);
    h.run();
    assert!(has(&h, "300 GiB on D:, with a write log of 8 GiB"));
    assert!(has(&h, "Leaves 101 GiB free on D:."));
    snapshot(&mut h, "manage-resize");
    // Onto C:, without a write log.
    h.get_by_label_contains("C: NVMe SSD").click();
    h.run();
    h.get_by_label("Safest: every write waits for the disk").click();
    h.run();
    assert!(has(&h, "300 GiB on C:, without a write log"));
    h.get_by_label("Resize the cache").click();
    h.run();
    assert!(has(&h, "Done: the cache of scratch is now 300 GiB on C:, empty: it fills again as the drive is used."));
    assert!(has(&h, r"C:\ProgramData\cachedisk\scratch-cache.bin"));
    assert!(h.query_by_label("Resize the cache of scratch").is_none());
}

#[test]
fn resize_with_another_write_log() {
    let mut h = harness();
    h.run();
    // scratch: 200 GiB on D:, with a write log of 8 GiB.
    h.query_all_by_label("Manage").nth(1).unwrap().click();
    h.run();
    h.get_by_label("Resize the cache\u{2026}").click();
    h.run();
    assert!(has(&h, "8 GiB for writes waiting for the volume, 192 GiB for cached reads."));
    // Only the write log changes: that is a change too.
    h.get_by_role_and_label(Role::Slider, "Write log").set_value_accesskit(24.0);
    h.run();
    assert!(has(&h, "200 GiB on D:, with a write log of 24 GiB"));
    assert!(has(&h, "24 GiB for writes waiting for the volume, 176 GiB for cached reads."));
    assert!(!h.get_by_label("Resize the cache").accesskit_node().is_disabled());
    h.get_by_label("Use 12 GiB (suggested)").click();
    h.run();
    assert!(has(&h, "200 GiB on D:, with a write log of 12 GiB"));
    assert!(h.query_by_label("Use 12 GiB (suggested)").is_none());
    h.get_by_label("Resize the cache").click();
    h.run();
    assert!(has(&h, "Done: the cache of scratch is now 200 GiB on D:"));
}

#[test]
fn add_a_drive_with_a_bigger_write_log() {
    let mut h = harness();
    h.run();
    h.get_by_label("Add a drive").click();
    h.run();
    type_into(&mut h, "NAS address", "nas.local");
    h.get_by_label("Find volumes").click();
    h.run();
    h.get_by_label(MEDIA).click();
    h.run();
    h.get_by_label("Next").click();
    h.run();
    // 204 GiB on C:: a write log of 12 GiB is suggested, and follows the cache.
    assert!(has(&h, "12 GiB for writes waiting for the volume, 192 GiB for cached reads."));
    h.get_by_role_and_label(Role::Slider, "Cache size").set_value_accesskit(512.0);
    h.run();
    assert!(has(&h, "32 GiB for writes waiting for the volume, 480 GiB for cached reads."));
    h.get_by_role_and_label(Role::Slider, "Write log").set_value_accesskit(100.0);
    h.run();
    assert!(has(&h, "100 GiB for writes waiting for the volume, 412 GiB for cached reads."));
    // Safest writes have no write log, and no slider for it.
    h.get_by_label("Safest: every write waits until the volume has it").click();
    h.run();
    assert!(h.query_by_label("Write log").is_none());
    h.get_by_label("Fast: a write is done once the SSD has it (recommended)").click();
    h.run();
    h.get_by_label("Next").click();
    h.run();
    h.get_by_label("Next").click();
    h.run();
    assert!(has(&h, "Fast, with a write log of 100 GiB in the cache"));
}

#[test]
fn a_resize_that_fails_says_why() {
    let mut h = harness_with(Arc::new(LoginFails(Demo::at(NOW, Platform::Windows))), Theme::Light);
    h.run();
    h.query_all_by_label("Manage").next().unwrap().click();
    h.run();
    h.get_by_label("Resize the cache\u{2026}").click();
    h.run();
    // games is mounted: it is unmounted for a moment.
    assert!(has(&h, "programs must close their files on it first"));
    h.get_by_role_and_label(Role::Slider, "Cache size").set_value_accesskit(512.0);
    h.run();
    h.get_by_label("Resize the cache").click();
    h.run();
    assert!(has(&h, "Writing everything back to the NAS and releasing the volume: failed"));
    assert!(has(&h, "game.exe has G:\\save.dat open"));
    // Still there, to try again once the program is closed.
    assert!(!h.get_by_label("Resize the cache").accesskit_node().is_disabled());
}

#[test]
fn grow_a_drive() {
    let mut h = harness();
    h.run();
    h.query_all_by_label("Manage").next().unwrap().click();
    h.run();
    h.get_by_label("Grow the drive\u{2026}").click();
    h.run();
    assert!(has(&h, "Grow games"));
    assert!(has(&h, "First make the drive's volume bigger on the NAS"));
    assert!(has(&h, "The drive is 8 TiB now."));
    snapshot(&mut h, "manage-grow");
    h.get_by_label("Grow the drive").click();
    h.run();
    assert!(has(&h, "Done: the drive games is now 12 TiB, and so is its file system."));
    assert!(has(&h, "12 TiB"));
    assert!(h.query_by_label("Grow games").is_none());
}

#[test]
fn growing_before_the_volume_is_bigger_says_so() {
    let mut h = harness_with(Arc::new(LoginFails(Demo::at(NOW, Platform::Windows))), Theme::Light);
    h.run();
    h.query_all_by_label("Manage").next().unwrap().click();
    h.run();
    h.get_by_label("Grow the drive\u{2026}").click();
    h.run();
    h.get_by_label("Grow the drive").click();
    h.run();
    assert!(has(&h, "Unmounting the drive: done"));
    assert!(has(&h, "Growing the drive to fill its volume on the NAS: failed"));
    assert!(has(&h, "make the volume bigger on the NAS first"));
    assert!(!h.get_by_label("Grow the drive").accesskit_node().is_disabled());
}

/// Goes to the drive step of Add a drive, with the blank volume.
fn to_the_drive_step(h: &mut Harness<'_, App>) {
    h.run();
    h.get_by_label("Add a drive").click();
    h.run();
    type_into(h, "NAS address", "nas.local");
    h.get_by_label("Find volumes").click();
    h.run();
    h.get_by_label(MEDIA).click();
    h.run();
    h.get_by_label("Next").click();
    h.run();
    h.get_by_label("Next").click();
    h.run();
    assert!(has(h, "The drive"));
}

/// The Linux demo, as the screenshots of the Linux screens show it.
fn linux() -> Harness<'static, App> {
    harness_with(Arc::new(Demo::at(NOW, Platform::Linux)), Theme::Light)
}

#[test]
fn linux_shows_the_drives_with_their_folders() {
    let mut h = linux();
    h.run();
    for text in ["/mnt/games", "Mount and Unmount ask for the password for games; Manage can stop that."] {
        assert!(has(&h, text), "{text:?} is missing");
    }
    snapshot(&mut h, "linux-drives");
    h.query_all_by_label("Manage").next().unwrap().click();
    h.run();
    // Linux resizes, grows and removes from the app.
    for button in ["Resize the cache\u{2026}", "Grow the drive\u{2026}", "Remove\u{2026}"] {
        assert!(!h.get_by_label(button).accesskit_node().is_disabled(), "{button} is greyed out");
    }
    assert!(!has(&h, "come to Linux"));
    snapshot(&mut h, "linux-manage");
}

#[test]
fn linux_checks_the_folder_as_it_is_typed() {
    let mut h = linux();
    to_the_drive_step(&mut h);
    let folder = "Mount at (a folder)";
    assert!(has(&h, "The drive's files appear in this folder."));
    for (path, why) in [
        ("/home/alex/media", "is one of the system's folders"),
        ("/media/alex/media", "Only root may change the folders above a drive"),
        ("/mnt/games", "Something is mounted there already."),
        ("mnt/media", "Give a full path"),
    ] {
        type_into(&mut h, folder, path);
        assert!(has(&h, why), "{path}: {why:?} is missing");
        assert!(h.get_by_label("Next").accesskit_node().is_disabled(), "{path}");
    }
    type_into(&mut h, folder, "/srv/drives/media");
    assert!(!h.get_by_label("Next").accesskit_node().is_disabled());
    h.get_by_label("Next").click();
    h.run();
    assert!(has(&h, "media at /srv/drives/media"));
}

#[test]
fn linux_makes_ext4_or_xfs_with_a_label_that_fits() {
    let mut h = linux();
    to_the_drive_step(&mut h);
    assert_eq!(h.get_by_label("ext4 (recommended)").accesskit_node().toggled(), Some(accesskit::Toggled::True));
    snapshot(&mut h, "linux-add-drive");
    // XFS takes 12 characters, ext4 16.
    type_into(&mut h, "Label", "Media Library");
    assert!(!h.get_by_label("Next").accesskit_node().is_disabled());
    h.get_by_label("XFS").click();
    h.run();
    assert!(has(&h, "At most 12 characters for XFS"));
    assert!(h.get_by_label("Next").accesskit_node().is_disabled());
    type_into(&mut h, "Label", "Media");
    h.get_by_label("Next").click();
    h.run();
    assert!(has(
        &h,
        "Set up makes a new $disk volume on iqn.2005-10.org.freenas.ctl:media, then a new XFS file system labelled \
         \"Media\"."
    ));
    snapshot(&mut h, "linux-add-review");
    h.get_by_label("Set up").click();
    h.run();
    assert!(has(&h, "Done: the drive media is set up and mounted at /mnt/media."));
    h.query_all_by_label("Manage").nth(2).unwrap().click();
    h.run();
    assert!(has(&h, "/mnt/media, XFS"));
}

#[test]
fn the_volume_step_shows_this_computers_iscsi_name() {
    let mut h = linux();
    h.run();
    h.get_by_label("Add a drive").click();
    h.run();
    type_into(&mut h, "NAS address", "nas.local");
    h.get_by_label("Find volumes").click();
    h.run();
    assert!(has(&h, "This computer logs in to the NAS as iqn.2026-12.local.cachedisk.client:desktop"));
    assert!(h.query_by_label("Copy").is_some());
}

/// The Linux demo, run from the release archive: setup may not erase a
/// volume that holds data (polkit's generic password prompt would not say
/// so).
struct FromTheArchive(Demo);

impl Backend for FromTheArchive {
    fn drives(&self) -> Result<Vec<DriveInfo>, String> {
        self.0.drives()
    }
    fn status(&self, path: &str) -> Result<Status, String> {
        self.0.status(path)
    }
    fn local_disks(&self) -> Result<Vec<LocalDisk>, String> {
        self.0.local_disks()
    }
    fn mount(&self, d: &DriveInfo) -> Result<String, String> {
        self.0.mount(d)
    }
    fn unmount(&self, d: &DriveInfo) -> Result<String, String> {
        self.0.unmount(d)
    }
    fn allow_mount(&self, d: &DriveInfo) -> Result<String, String> {
        self.0.allow_mount(d)
    }
    fn backends(&self) -> Result<Vec<BackendKind>, String> {
        self.0.backends()
    }
    fn find_volumes(&self, kind: &BackendKind, answers: &Answers) -> Result<VolumeList, String> {
        self.0.find_volumes(kind, answers)
    }
    fn set_up(&self, plan: &Plan, progress: &dyn Fn(&str)) -> Result<String, String> {
        self.0.set_up(plan, progress)
    }
    fn remove(&self, d: &DriveInfo, delete_cache: bool, progress: &dyn Fn(&str)) -> Result<String, String> {
        self.0.remove(d, delete_cache, progress)
    }
    fn resize_cache(&self, d: &DriveInfo, c: &CacheChange, progress: &dyn Fn(&str)) -> Result<String, String> {
        self.0.resize_cache(d, c, progress)
    }
    fn grow(&self, d: &DriveInfo, progress: &dyn Fn(&str)) -> Result<String, String> {
        self.0.grow(d, progress)
    }
    fn platform(&self) -> Platform {
        Platform::Linux
    }
    fn may_erase(&self) -> bool {
        false
    }
}

#[test]
fn linux_from_the_archive_leaves_erasing_to_a_terminal() {
    let mut h = harness_with(Arc::new(FromTheArchive(Demo::at(NOW, Platform::Linux))), Theme::Light);
    h.run();
    h.get_by_label("Add a drive").click();
    h.run();
    type_into(&mut h, "NAS address", "nas.local");
    h.get_by_label("Find volumes").click();
    h.run();
    h.get_by_label("iqn.2005-10.org.freenas.ctl:backup").click();
    h.run();
    assert!(has(&h, "erase it in a terminal with sudo cachedisk setup-erase"));
    assert_eq!(h.query_all_by_label("Erase what it holds (an NTFS file system)").count(), 0);
    assert!(h.get_by_label("Next").accesskit_node().is_disabled());
    // A blank volume needs no erasing.
    h.get_by_label(MEDIA).click();
    h.run();
    assert!(!h.get_by_label("Next").accesskit_node().is_disabled());
}

#[test]
fn linux_and_macos_mount_at_a_folder() {
    let mut h = harness_with(Arc::new(Demo::at(NOW, Platform::Linux)), Theme::Light);
    to_the_drive_step(&mut h);
    assert!(h.query_by_label("Drive letter").is_none());
    let folder = h.get_by_role_and_label(Role::TextInput, "Mount at (a folder)");
    assert_eq!(folder.accesskit_node().value().as_deref(), Some("/mnt/media"));
    h.get_by_label("Next").click();
    h.run();
    assert!(has(&h, "media at /mnt/media"));
}

#[test]
fn a_name_in_use_is_refused() {
    let mut h = harness();
    to_the_drive_step(&mut h);
    let name = "Name (letters, digits and dashes)";
    h.get_by_role_and_label(Role::TextInput, name).focus();
    h.run();
    // Select the suggested name and type over it.
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run();
    h.get_by_role_and_label(Role::TextInput, name).type_text("games");
    h.run();
    assert!(has(&h, "There is already a drive with this name."));
    assert!(h.get_by_label("Next").accesskit_node().is_disabled());
}

/// A backend that cannot list anything.
struct Broken;

impl Backend for Broken {
    fn drives(&self) -> Result<Vec<DriveInfo>, String> {
        Err("cannot run cachedisk: not found".into())
    }
    fn status(&self, _: &str) -> Result<Status, String> {
        Err("no".into())
    }
    fn local_disks(&self) -> Result<Vec<LocalDisk>, String> {
        Err("no".into())
    }
    fn mount(&self, _: &DriveInfo) -> Result<String, String> {
        Err("no".into())
    }
    fn unmount(&self, _: &DriveInfo) -> Result<String, String> {
        Err("no".into())
    }
    fn allow_mount(&self, _: &DriveInfo) -> Result<String, String> {
        Err("no".into())
    }
    fn backends(&self) -> Result<Vec<BackendKind>, String> {
        Err("cannot run cachedisk: not found".into())
    }
    fn find_volumes(&self, _: &BackendKind, _: &Answers) -> Result<VolumeList, String> {
        Err("no".into())
    }
    fn set_up(&self, _: &Plan, _: &dyn Fn(&str)) -> Result<String, String> {
        Err("no".into())
    }
    fn remove(&self, _: &DriveInfo, _: bool, _: &dyn Fn(&str)) -> Result<String, String> {
        Err("no".into())
    }
    fn resize_cache(&self, _: &DriveInfo, _: &CacheChange, _: &dyn Fn(&str)) -> Result<String, String> {
        Err("no".into())
    }
    fn grow(&self, _: &DriveInfo, _: &dyn Fn(&str)) -> Result<String, String> {
        Err("no".into())
    }
}

#[test]
fn an_error_says_what_went_wrong() {
    let mut h = harness_with(Arc::new(Broken), Theme::Light);
    h.run();
    assert!(has(&h, "Cannot list the drives"));
    assert!(has(&h, "cannot run cachedisk: not found"));
    h.get_by_label("Try again").click();
    h.run();
    assert!(has(&h, "Cannot list the drives"));
}

/// The demo, as a copy of the app run from where it was unzipped (or, with
/// `is_installed`, the installed one).
struct Unzipped {
    demo: Demo,
    state: Install,
    install_fails: bool,
    opened: Arc<AtomicBool>,
    /// The icon by the clock: its settings, and the changes asked for
    /// (`shown: on`, `notify: on`).
    tray: Arc<Mutex<(TrayState, Vec<String>)>>,
}

impl Unzipped {
    fn new(installed_version: Option<&str>, version: &str) -> Unzipped {
        Unzipped {
            demo: Demo::at(NOW, Platform::Windows),
            state: Install {
                here: r"C:\Users\sam\Downloads\cachedisk-v0.2.0-windows-x64".into(),
                folder: r"C:\Program Files\cachedisk".into(),
                is_installed: false,
                version: Some(version.into()),
                installed_version: installed_version.map(Into::into),
                same_cachedisk: installed_version == Some(version),
                same_app: installed_version == Some(version),
            },
            install_fails: false,
            opened: Arc::new(AtomicBool::new(false)),
            tray: Arc::new(Mutex::new((TrayState { shown: true, notify: true }, Vec::new()))),
        }
    }
}

impl Backend for Unzipped {
    fn drives(&self) -> Result<Vec<DriveInfo>, String> {
        self.demo.drives()
    }
    fn status(&self, path: &str) -> Result<Status, String> {
        self.demo.status(path)
    }
    fn local_disks(&self) -> Result<Vec<LocalDisk>, String> {
        self.demo.local_disks()
    }
    fn mount(&self, d: &DriveInfo) -> Result<String, String> {
        self.demo.mount(d)
    }
    fn unmount(&self, d: &DriveInfo) -> Result<String, String> {
        self.demo.unmount(d)
    }
    fn allow_mount(&self, d: &DriveInfo) -> Result<String, String> {
        self.demo.allow_mount(d)
    }
    fn backends(&self) -> Result<Vec<BackendKind>, String> {
        self.demo.backends()
    }
    fn find_volumes(&self, kind: &BackendKind, answers: &Answers) -> Result<VolumeList, String> {
        self.demo.find_volumes(kind, answers)
    }
    fn set_up(&self, plan: &Plan, progress: &dyn Fn(&str)) -> Result<String, String> {
        self.demo.set_up(plan, progress)
    }
    fn remove(&self, d: &DriveInfo, delete_cache: bool, progress: &dyn Fn(&str)) -> Result<String, String> {
        self.demo.remove(d, delete_cache, progress)
    }
    fn resize_cache(&self, d: &DriveInfo, change: &CacheChange, progress: &dyn Fn(&str)) -> Result<String, String> {
        self.demo.resize_cache(d, change, progress)
    }
    fn grow(&self, d: &DriveInfo, progress: &dyn Fn(&str)) -> Result<String, String> {
        self.demo.grow(d, progress)
    }
    fn install_state(&self) -> Option<Install> {
        Some(self.state.clone())
    }
    fn install(&self, progress: &dyn Fn(&str)) -> Result<String, String> {
        if self.install_fails {
            progress("Checking the files");
            progress(r"Copying cachedisk and the app to C:\Program Files\cachedisk");
            return Err(
                r"cannot move C:\Program Files\cachedisk\cachedisk.exe aside: The process cannot access the file \
                         because it is being used by another process. (os error 32)"
                    .into(),
            );
        }
        self.demo.install(progress)
    }
    fn uninstall(&self, progress: &dyn Fn(&str)) -> Result<String, String> {
        self.demo.uninstall(progress)
    }
    fn open_installed(&self) -> Result<(), String> {
        self.opened.store(true, Ordering::SeqCst);
        Ok(())
    }
    fn tray_state(&self) -> Option<TrayState> {
        self.state.is_installed.then(|| self.tray.lock().unwrap().0)
    }
    fn show_tray(&self, on: bool) -> Result<(), String> {
        let mut t = self.tray.lock().unwrap();
        t.0.shown = on;
        t.1.push(format!("shown: {on}"));
        Ok(())
    }
    fn tray_notify(&self, on: bool) -> Result<(), String> {
        let mut t = self.tray.lock().unwrap();
        t.0.notify = on;
        t.1.push(format!("notify: {on}"));
        Ok(())
    }
    fn now(&self) -> u64 {
        self.demo.now()
    }
    fn platform(&self) -> Platform {
        Platform::Windows
    }
}

#[test]
fn install_from_where_it_was_unzipped() {
    let backend = Unzipped::new(None, "0.2.0");
    let (opened, tray) = (backend.opened.clone(), backend.tray.clone());
    let mut h = harness_with(Arc::new(backend), Theme::Light);
    h.run();
    assert!(has(&h, "Install $disk on this PC"));
    assert!(has(&h, r"This copy runs from C:\Users\sam\Downloads\cachedisk-v0.2.0-windows-x64."));
    assert!(has(&h, r"Install puts $disk and this app in C:\Program Files\cachedisk"));
    // Asked before the icon by the clock stays: ticked to start with.
    let tick = h.get_by_label("Show $disk by the clock and start it when I sign in");
    assert_eq!(tick.accesskit_node().toggled(), Some(egui::accesskit::Toggled::True));
    snapshot(&mut h, "drives-install");
    h.get_by_label("Install $disk").click();
    h.run();
    assert!(has(&h, "$disk is installed"));
    assert!(has(
        &h,
        concat!(
            "$disk ",
            env!("CARGO_PKG_VERSION"),
            r" is installed in C:\Program Files\cachedisk, with an entry in the Start menu; ",
            "its icon is by the clock."
        )
    ));
    assert!(has(&h, "From now on, open $disk from the Start menu"));
    assert_eq!(tray.lock().unwrap().1, ["shown: true"]);
    h.get_by_label("Open the installed app").click();
    h.run();
    assert!(opened.load(Ordering::SeqCst));
}

#[test]
fn install_without_the_icon_by_the_clock() {
    let backend = Unzipped::new(None, "0.2.0");
    let tray = backend.tray.clone();
    let mut h = harness_with(Arc::new(backend), Theme::Light);
    h.run();
    h.get_by_label("Show $disk by the clock and start it when I sign in").click();
    h.run();
    h.get_by_label("Install $disk").click();
    h.run();
    assert!(has(
        &h,
        concat!(
            "$disk ",
            env!("CARGO_PKG_VERSION"),
            r" is installed in C:\Program Files\cachedisk, with an entry in the Start menu."
        )
    ));
    assert!(tray.lock().unwrap().1.is_empty());
}

#[test]
fn the_installed_app_has_settings_for_its_icon_by_the_clock() {
    let mut backend = Unzipped::new(Some("0.2.0"), "0.2.0");
    backend.state.is_installed = true;
    let tray = backend.tray.clone();
    let mut h = harness_sized(Arc::new(backend), Theme::Light, 1000.0);
    h.run();
    assert!(has(&h, "Icon by the clock"));
    assert!(has(&h, "drag it next to the clock"));
    snapshot(&mut h, "drives-tray");
    let notify = "Notify me about problems with the drives";
    h.get_by_label(notify).click();
    h.run();
    assert_eq!(tray.lock().unwrap().1, ["notify: false"]);
    assert_eq!(h.get_by_label(notify).accesskit_node().toggled(), Some(egui::accesskit::Toggled::False));
    // Hidden, it cannot notify: that box waits until it shows again.
    h.get_by_label("Show $disk by the clock and start it when I sign in").click();
    h.run();
    assert_eq!(tray.lock().unwrap().1, ["notify: false", "shown: false"]);
    assert!(h.get_by_label(notify).accesskit_node().is_disabled());
}

#[test]
fn a_copy_that_is_not_installed_has_no_icon_settings() {
    let mut h = harness_sized(Arc::new(Unzipped::new(None, "0.2.0")), Theme::Light, 1000.0);
    h.run();
    assert!(!has(&h, "Icon by the clock"));
}

#[test]
fn install_over_another_version_says_what_changes() {
    let mut backend = Unzipped::new(Some("0.1.0"), "0.2.0");
    backend.install_fails = true;
    let mut h = harness_with(Arc::new(backend), Theme::Light);
    h.run();
    assert!(has(&h, "$disk 0.1.0 is there now: Install replaces it with $disk 0.2.0."));
    // games is mounted.
    assert!(has(&h, "Drives that are mounted keep running $disk 0.1.0 until they are unmounted or Windows restarts."));
    h.get_by_label("Install $disk").click();
    h.run();
    assert!(has(&h, r"Copying cachedisk and the app to C:\Program Files\cachedisk: failed"));
    assert!(has(&h, "being used by another process"));
    assert!(!h.get_by_label("Try again").accesskit_node().is_disabled());
    // Not now: the card goes until the app opens again.
    h.get_by_label("Not now").click();
    h.run();
    assert!(!has(&h, "Install $disk on this PC"));
    assert!(has(&h, "NAS connected"));
}

#[test]
fn the_same_version_installed_opens_from_the_start_menu() {
    let mut h = harness_with(Arc::new(Unzipped::new(Some("0.2.0"), "0.2.0")), Theme::Light);
    h.run();
    assert!(has(&h, "$disk is installed on this PC"));
    assert!(has(&h, "The installed one is the same, and opens from the Start menu."));
    assert!(h.query_by_label("Install $disk").is_none());
}

#[test]
fn the_same_version_built_differently_is_replaced() {
    // A test build of the version that is installed, with no app there yet.
    let mut backend = Unzipped::new(Some("0.2.0"), "0.2.0");
    (backend.state.same_cachedisk, backend.state.same_app) = (false, false);
    let mut h = harness_with(Arc::new(backend), Theme::Light);
    h.run();
    assert!(has(&h, "$disk 0.2.0 is there now, built differently: Install replaces it with this copy's."));
    assert!(has(&h, "Drives that are mounted keep running $disk 0.2.0 until they are unmounted or Windows restarts."));
    assert!(h.query_by_label("Install $disk").is_some());
}

#[test]
fn the_same_cachedisk_installed_gets_the_app_beside_it() {
    let mut backend = Unzipped::new(Some("0.2.0"), "0.2.0");
    backend.state.same_app = false;
    let mut h = harness_with(Arc::new(backend), Theme::Light);
    h.run();
    assert!(has(&h, "$disk 0.2.0 is there already: Install puts this app beside it."));
    assert!(!has(&h, "keep running"));
    assert!(h.query_by_label("Install $disk").is_some());
}

#[test]
fn the_installed_app_offers_no_install() {
    let mut backend = Unzipped::new(Some("0.2.0"), "0.2.0");
    backend.state.is_installed = true;
    let mut h = harness_with(Arc::new(backend), Theme::Light);
    h.run();
    assert!(!has(&h, "Install $disk"));
    assert!(!has(&h, "$disk is installed"));
}

#[test]
fn uninstall_waits_until_the_drives_are_removed() {
    let mut h = harness();
    h.state_mut().screen = Screen::Uninstall;
    h.run();
    assert!(has(&h, "Uninstall $disk"));
    assert!(has(&h, "Remove the drives first: games and scratch."));
    assert!(h.query_by_role_and_label(Role::Button, "Uninstall $disk").is_none());
    snapshot(&mut h, "uninstall-drives-left");
    h.get_by_label("Go to the drives").click();
    h.run();
    assert!(has(&h, "Once the drives are removed, $disk can be uninstalled."));
    for _ in 0..2 {
        h.query_all_by_label("Manage").next().unwrap().click();
        h.run();
        h.get_by_label("Remove\u{2026}").click();
        h.run();
        h.get_by_label("Remove the drive").click();
        h.run();
    }
    assert!(has(&h, "No drives yet"));
    h.get_by_label("Back to Uninstall").click();
    h.run();
    assert!(has(&h, r"the programs in C:\Program Files\cachedisk"));
    snapshot(&mut h, "uninstall");
    h.get_by_role_and_label(Role::Button, "Uninstall $disk").click();
    h.run();
    assert!(has(&h, "$disk is uninstalled"));
    assert!(has(
        &h,
        "$disk is uninstalled; Windows deletes its last files when it restarts. You can close this window."
    ));
}

#[test]
fn cancel_leaves_uninstall() {
    let mut h = harness();
    h.state_mut().screen = Screen::Uninstall;
    h.run();
    h.get_by_label("Cancel").click();
    h.run();
    assert!(has(&h, "NAS connected"));
    assert!(!has(&h, "Back to Uninstall"));
}

/// The Manage screen of the games drive, tall enough to show its Prefetch
/// card whole.
fn manage_games(platform: Platform) -> Harness<'static, App> {
    let mut h = harness_sized(Arc::new(Demo::at(NOW, platform)), Theme::Light, 1300.0);
    h.run();
    h.query_all_by_label("Manage").next().unwrap().click();
    h.run();
    h
}

fn prefetch_buttons(h: &Harness<'_, App>) -> Vec<bool> {
    h.query_all_by_role_and_label(Role::Button, "Prefetch").map(|b| !b.accesskit_node().is_disabled()).collect()
}

#[test]
fn manage_lists_the_steam_games_of_the_drive() {
    let mut h = manage_games(Platform::Windows);
    for text in ["Steam games", r"In G:\SteamLibrary", "Skyward Raid", "Iron Harbor", "Ember Hollow (update pending)"] {
        assert!(has(&h, text), "{text:?} is missing");
    }
    // Set up by hand: its channel is for administrators until this
    // account may mount and unmount it.
    assert!(has(&h, "To see how much of each game is on the SSD, and to prefetch from here, let this account mount"));
    assert_eq!(prefetch_buttons(&h), [false; 5]);
    assert!(h.get_by_label("Prefetch a folder\u{2026}").accesskit_node().is_disabled());
    h.get_by_label("Mount and unmount without asking").click();
    h.run();
    for text in ["12% on the SSD", "100% on the SSD", "41% on the SSD", "0% on the SSD", "Count again"] {
        assert!(has(&h, text), "{text:?} is missing");
    }
    assert!(!has(&h, "To see how much of each game is on the SSD"));
    // Iron Harbor is on the SSD already.
    assert_eq!(prefetch_buttons(&h), [true, false, true, true, true]);
    snapshot(&mut h, "manage-prefetch");
}

#[test]
fn prefetch_a_game_then_cancel_it() {
    let mut h = manage_games(Platform::Windows);
    h.get_by_label("Mount and unmount without asking").click();
    h.run();
    h.query_all_by_role_and_label(Role::Button, "Prefetch").next().unwrap().click();
    h.run();
    assert!(has(&h, "Prefetching Skyward Raid: "), "the job is not shown");
    assert!(has(&h, ", 280 MiB/s, about "));
    // Under way: its button waits.
    assert_eq!(prefetch_buttons(&h), [false, false, true, true, true]);
    snapshot(&mut h, "manage-prefetching");
    h.get_by_role_and_label(Role::Button, "Cancel").click();
    h.run();
    assert!(has(&h, "Prefetch of Skyward Raid cancelled, "));
    assert!(h.query_by_role_and_label(Role::Button, "Cancel").is_none());
    assert_eq!(prefetch_buttons(&h), [true, false, true, true, true]);
}

#[test]
fn prefetch_a_folder_of_the_drive() {
    let mut h = manage_games(Platform::Windows);
    h.get_by_label("Mount and unmount without asking").click();
    h.run();
    h.get_by_label("Prefetch a folder\u{2026}").click();
    h.run();
    assert!(h.query_by_label(r"G:\").is_some());
    assert!(h.get_by_role_and_label(Role::Button, "Up").accesskit_node().is_disabled());
    for f in [r"Backups\", r"SteamLibrary\", r"Videos\"] {
        assert!(h.query_by_label(f).is_some(), "{f:?} is missing");
    }
    h.get_by_label(r"SteamLibrary\").click();
    h.run();
    assert!(h.query_by_label(r"G:\SteamLibrary").is_some());
    assert!(h.query_by_label(r"steamapps\").is_some());
    h.get_by_role_and_label(Role::Button, "Up").click();
    h.run();
    assert!(h.query_by_label(r"G:\").is_some());
    h.get_by_label(r"Videos\").click();
    h.run();
    assert!(h.query_by_label(r"2026\").is_some());
    h.get_by_label("Prefetch this folder").click();
    h.run();
    assert!(has(&h, "Prefetching Videos: "));
    // Done with the folder list.
    assert!(h.query_by_label("Prefetch this folder").is_none());
    // Cancel closes it too.
    h.get_by_label("Prefetch a folder\u{2026}").click();
    h.run();
    // The folder list's, below the job's (and below the window's edge).
    h.query_all_by_role_and_label(Role::Button, "Cancel").last().unwrap().scroll_to_me();
    h.run();
    h.query_all_by_role_and_label(Role::Button, "Cancel").last().unwrap().click();
    h.run();
    assert!(h.query_by_label("Prefetch this folder").is_none());
    assert!(has(&h, "Prefetching Videos: "));
}

#[test]
fn linux_asks_for_a_password_to_prefetch_until_the_account_may_mount() {
    let mut h = manage_games(Platform::Linux);
    // Set up by hand: Prefetch asks for the password, and the drive's
    // channel does not count what is on the SSD for this account.
    for text in ["In /mnt/games/SteamLibrary", "Until then, Prefetch asks for the password."] {
        assert!(has(&h, text), "{text:?} is missing");
    }
    assert!(!has(&h, "12% on the SSD"));
    assert_eq!(prefetch_buttons(&h), [true, true, true, true, true]);
    assert!(has(&h, "Mounting and unmounting games asks for the password each time"));
    h.get_by_label("Mount and unmount without asking").click();
    h.run();
    assert!(has(&h, "12% on the SSD"));
    assert!(!has(&h, "Prefetch asks for the password"));
    assert_eq!(prefetch_buttons(&h), [true, false, true, true, true]);
    h.get_by_label("Prefetch a folder\u{2026}").click();
    h.run();
    assert!(h.query_by_label("/mnt/games").is_some());
    h.get_by_label("SteamLibrary/").click();
    h.run();
    assert!(h.query_by_label("/mnt/games/SteamLibrary").is_some());
}
