//! `cachedisk-setup.exe [--quiet]`: the Windows installer.
//!
//! It holds cachedisk.exe, the app and their licences. It unpacks them to a
//! new folder in this account's temporary folder and opens the app there
//! with `--setup`: the app's Install screen alone, which installs them as
//! the app always has (one administrator prompt for `cachedisk
//! app-install`), then opens the installed app and closes. The unpacked
//! folder is deleted once the app has closed.
//!
//! `--quiet` installs without a window (for scripts and package managers):
//! `cachedisk app-install`, run as administrator (Windows asks, unless the
//! installer already runs as one), and its exit code.
//!
//! Upgrades and uninstalls are the app's and cachedisk's as before: a newer
//! installer replaces what is installed, and Installed apps' Uninstall
//! opens the installed app.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The files, as build.rs put them in.
const FILES: [(&str, &[u8]); 5] = [
    ("cachedisk.exe", include_bytes!(concat!(env!("OUT_DIR"), "/cachedisk.exe"))),
    ("cachedisk-app.exe", include_bytes!(concat!(env!("OUT_DIR"), "/cachedisk-app.exe"))),
    ("LICENSE-MIT", include_bytes!(concat!(env!("OUT_DIR"), "/LICENSE-MIT"))),
    ("LICENSE-APACHE", include_bytes!(concat!(env!("OUT_DIR"), "/LICENSE-APACHE"))),
    ("THIRD-PARTY-NOTICES.txt", include_bytes!(concat!(env!("OUT_DIR"), "/THIRD-PARTY-NOTICES.txt"))),
];

const USAGE: &str = "Usage: cachedisk-setup [--quiet]

Installs $disk (cachedisk and its app) in Program Files, with an entry in
the Start menu and one under Installed apps.

  --quiet       Install without a window (Windows still asks for an
                administrator's permission, unless this runs as one)
  -V, --version Print the version
  -h, --help    Print this help";

fn main() {
    let mut quiet = false;
    for a in std::env::args().skip(1) {
        match a.as_str() {
            "--quiet" | "/quiet" | "/S" => quiet = true,
            "-V" | "--version" => {
                say(&format!("cachedisk-setup {}", env!("CARGO_PKG_VERSION")), false);
                return;
            }
            "-h" | "--help" | "/?" => {
                say(USAGE, false);
                return;
            }
            other => {
                say(&format!("Unknown option {other:?}.\n\n{USAGE}"), true);
                std::process::exit(2);
            }
        }
    }
    let code = match run(quiet) {
        Ok(code) => code,
        // A quiet install shows no box: its exit code says it failed.
        Err(e) if quiet => {
            eprintln!("$disk cannot be installed: {e}.");
            1
        }
        Err(e) => {
            say(&format!("$disk cannot be installed: {e}."), true);
            1
        }
    };
    std::process::exit(code);
}

fn run(quiet: bool) -> Result<i32, String> {
    if !cfg!(windows) {
        return Err("this installer is for Windows; on Linux and macOS, see INSTALL.md in the download".into());
    }
    if FILES.iter().any(|(_, bytes)| bytes.is_empty()) {
        return Err("this installer was built without the programs it installs (CACHEDISK_SETUP_FILES)".into());
    }
    let dir = unpack()?;
    let result = if quiet {
        imp::run_as_admin(&dir.join("cachedisk.exe"), "app-install")
    } else {
        std::process::Command::new(dir.join("cachedisk-app.exe"))
            .arg("--setup")
            .status()
            .map(|s| s.code().unwrap_or(1))
            .map_err(|e| format!("cannot open the app: {e}"))
    };
    remove(&dir);
    result
}

/// Writes the files to a new folder of their own.
fn unpack() -> Result<PathBuf, String> {
    let base = std::env::temp_dir();
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    // A new folder, never one that is there already (with files someone
    // else put in it).
    let dir = (0u32..100)
        .map(|i| base.join(format!("cachedisk-setup-{}-{stamp:x}-{i}", std::process::id())))
        .find(|d| std::fs::create_dir(d).is_ok())
        .ok_or_else(|| format!("cannot make a folder in {}", base.display()))?;
    for (name, bytes) in FILES {
        if let Err(e) = std::fs::write(dir.join(name), bytes) {
            remove(&dir);
            return Err(format!("cannot write {}: {e}", dir.join(name).display()));
        }
    }
    Ok(dir)
}

/// Deletes the unpacked folder: a program that has just closed can hold its
/// file a moment longer.
fn remove(dir: &Path) {
    for _ in 0..20 {
        if std::fs::remove_dir_all(dir).is_ok() || !dir.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Shows a message: in a box, as a program with no console does.
fn say(text: &str, error: bool) {
    #[cfg(windows)]
    imp::message_box(text, error);
    #[cfg(not(windows))]
    if error {
        eprintln!("{text}");
    } else {
        println!("{text}");
    }
}

#[cfg(not(windows))]
mod imp {
    pub(super) fn run_as_admin(_: &std::path::Path, _: &str) -> Result<i32, String> {
        Err("Windows only".into())
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
        s.as_ref().encode_wide().chain(Some(0)).collect()
    }

    #[repr(C)]
    struct ShellExecuteInfoW {
        cb_size: u32,
        f_mask: u32,
        hwnd: *mut c_void,
        lp_verb: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show: i32,
        h_inst_app: *mut c_void,
        lp_id_list: *mut c_void,
        lp_class: *const u16,
        hkey_class: *mut c_void,
        dw_hot_key: u32,
        h_icon_or_monitor: *mut c_void,
        h_process: *mut c_void,
    }

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteExW(info: *mut ShellExecuteInfoW) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn WaitForSingleObject(handle: *mut c_void, ms: u32) -> u32;
        fn GetExitCodeProcess(handle: *mut c_void, code: *mut u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(window: *mut c_void, text: *const u16, caption: *const u16, kind: u32) -> i32;
    }

    const SEE_MASK_NOCLOSEPROCESS: u32 = 0x40;
    const SEE_MASK_NOASYNC: u32 = 0x100;
    const SW_HIDE: i32 = 0;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const ERROR_CANCELLED: i32 = 1223;

    /// Runs `program args` as administrator (the permission prompt, unless
    /// this already runs as one) and waits for it: its exit code.
    pub(super) fn run_as_admin(program: &Path, args: &str) -> Result<i32, String> {
        let (verb, file, params) = (wide("runas"), wide(program), wide(args));
        let mut info = ShellExecuteInfoW {
            cb_size: std::mem::size_of::<ShellExecuteInfoW>() as u32,
            f_mask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            hwnd: std::ptr::null_mut(),
            lp_verb: verb.as_ptr(),
            lp_file: file.as_ptr(),
            lp_parameters: params.as_ptr(),
            lp_directory: std::ptr::null(),
            n_show: SW_HIDE,
            h_inst_app: std::ptr::null_mut(),
            lp_id_list: std::ptr::null_mut(),
            lp_class: std::ptr::null(),
            hkey_class: std::ptr::null_mut(),
            dw_hot_key: 0,
            h_icon_or_monitor: std::ptr::null_mut(),
            h_process: std::ptr::null_mut(),
        };
        // SAFETY: the strings outlive the call; the struct is the size it says.
        if unsafe { ShellExecuteExW(&mut info) } == 0 {
            let e = std::io::Error::last_os_error();
            return Err(if e.raw_os_error() == Some(ERROR_CANCELLED) {
                "the administrator's permission was not given".into()
            } else {
                format!("cannot run {} as administrator: {e}", program.display())
            });
        }
        if info.h_process.is_null() {
            return Err(format!("{} did not start", program.display()));
        }
        let mut code = 1u32;
        // SAFETY: a process handle ShellExecuteExW opened for us, closed once.
        unsafe {
            WaitForSingleObject(info.h_process, INFINITE);
            GetExitCodeProcess(info.h_process, &mut code);
            CloseHandle(info.h_process);
        }
        Ok(code as i32)
    }

    pub(super) fn message_box(text: &str, error: bool) {
        const MB_OK: u32 = 0;
        const MB_ICONERROR: u32 = 0x10;
        const MB_ICONINFORMATION: u32 = 0x40;
        let (text, caption) = (wide(text), wide("$disk setup"));
        let kind = MB_OK | if error { MB_ICONERROR } else { MB_ICONINFORMATION };
        // SAFETY: NUL-terminated strings; no owner window.
        unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), kind) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpacks_to_a_new_folder_each_time_and_removes_it() {
        let (a, b) = (unpack().unwrap(), unpack().unwrap());
        assert_ne!(a, b);
        for (name, bytes) in FILES {
            assert_eq!(std::fs::read(a.join(name)).unwrap(), bytes);
        }
        remove(&a);
        remove(&b);
        assert!(!a.exists() && !b.exists());
    }

    #[cfg(empty)]
    #[test]
    fn an_empty_installer_says_so() {
        let e = run(true).unwrap_err();
        assert!(e.contains("Windows") || e.contains("CACHEDISK_SETUP_FILES"), "{e}");
    }
}
