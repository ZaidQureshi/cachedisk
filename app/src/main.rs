//! `cachedisk-app [--demo] [--uninstall]`: the window; `cachedisk-app --tray`:
//! the icon by the clock (Windows).

// No console window behind the app on Windows (debug builds keep one, for
// their messages).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use cachedisk_app::app::Screen;
use cachedisk_app::backend::{Backend, Demo, Platform, System};
use cachedisk_app::{icon, theme, tray, App, Window};
use eframe::egui;
use std::sync::Arc;

/// The app's id: its Wayland app id, its .desktop file's name and (on
/// Linux) its name on the session bus.
const APP_ID: &str = "io.github.zaidqureshi.cachedisk";

const USAGE: &str = "Usage: cachedisk-app [--demo[=SYSTEM]] [--uninstall | --tray | --tray-model]

The $disk app: set up, mount and unmount $disk drives.

  --demo        Show made-up drives; nothing on this computer changes
  --demo=SYSTEM The same, as windows, linux or macos shows them
  --uninstall   Open at Uninstall $disk (as Installed apps does)
  --tray        Show $disk by the clock (Windows): how each drive is doing,
                a menu to mount and unmount, notifications about problems
  --tray-model  Print what the icon by the clock shows, and exit
  -V, --version Print the version
  -h, --help    Print this help

The app runs the cachedisk program beside it (or CACHEDISK_BIN, or the one
cachedisk installs) and asks for administrator permission for each change.
Run from where it was unzipped, it offers to install itself and cachedisk.
";

fn main() {
    let mut demo = false;
    let mut demo_as = Platform::this();
    let mut uninstall = false;
    let mut tray = false;
    let mut tray_model = false;
    // Not in the help: CI's check that the window opens and draws, on
    // machines with no graphics card (exits 0 once it has drawn), or that
    // the tray adds its icon and takes it away.
    let mut smoke_test = false;
    // Not in the help either: a new tray replaces the one that runs (after
    // an update).
    let mut restart = false;
    for a in std::env::args().skip(1) {
        match a.as_str() {
            "--demo" => demo = true,
            other if other.starts_with("--demo=") => match Platform::named(&other["--demo=".len()..]) {
                Some(p) => (demo, demo_as) = (true, p),
                None => {
                    fail(&format!("--demo takes windows, linux or macos, not {:?}", &other["--demo=".len()..]));
                    std::process::exit(2);
                }
            },
            "--uninstall" => uninstall = true,
            "--tray" => tray = true,
            "--tray-model" => tray_model = true,
            "--restart" => restart = true,
            "--smoke-test" => smoke_test = true,
            // Not in the help: the icon's files, as the Linux packages
            // install them under /usr/share/icons/hicolor.
            other if other.starts_with("--write-icons=") => {
                let dir = std::path::Path::new(&other["--write-icons=".len()..]);
                if let Err(e) = cachedisk_app::icon_files::write_theme(dir, APP_ID) {
                    fail(&format!("cannot write the icons in {}: {e}", dir.display()));
                    std::process::exit(1);
                }
                return;
            }
            "-V" | "--version" => {
                println!("cachedisk-app {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                return;
            }
            other => {
                fail(&format!("unknown option {other:?}\n\n{USAGE}"));
                std::process::exit(2);
            }
        }
    }
    if smoke_test {
        // A window that never draws (or a tray that hangs) fails the check
        // instead of hanging it.
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(120));
            eprintln!("cachedisk-app: the smoke test did not end within 2 minutes");
            std::process::exit(3);
        });
    }
    let backend: Arc<dyn Backend> = if demo { Arc::new(Demo::showing(demo_as)) } else { Arc::new(System::new()) };
    if tray_model {
        let now = backend.now();
        match backend.drives() {
            Ok(d) => print!("{}", tray::model_text(&tray::tray_view(&d, now))),
            Err(e) => {
                eprintln!("cachedisk-app: cannot list the drives: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    // Settings this account kept while cachedisk was called nasdisk (up to
    // 0.2) move once.
    if !demo && !smoke_test {
        cachedisk_app::backend::move_nasdisk_settings();
    }
    if tray {
        run_tray(backend, demo, restart, smoke_test);
        return;
    }
    // The window opens once: a second start brings it forward.
    #[cfg(windows)]
    let _window = if demo || uninstall || smoke_test {
        None
    } else {
        match cachedisk_app::tray_windows::window_instance() {
            Some(i) => Some(i),
            None => return,
        }
    };
    #[cfg(target_os = "linux")]
    let linux_window = if demo || uninstall || smoke_test {
        None
    } else {
        match cachedisk_app::linux_desktop::window_instance() {
            Some(w) => Some(w),
            None => return,
        }
    };
    #[cfg(target_os = "linux")]
    let window_slot = linux_window.as_ref().map(|w| w.slot.clone());
    // The installed app brings its icon by the clock along, if it is set to
    // show and does not run (closed from its menu, say).
    #[cfg(windows)]
    if !demo && !smoke_test && backend.tray_state().is_some() {
        if let Ok(exe) = std::env::current_exe() {
            cachedisk_app::tray_windows::start_if_wanted(&exe);
        }
    }
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(if demo { "$disk (demo)" } else { "$disk" })
        .with_app_id(APP_ID)
        .with_inner_size([900.0, 720.0])
        .with_min_inner_size([640.0, 480.0]);
    // On Windows the window's icons are set once it is there, drawn at the
    // sizes Windows asks for (an empty icon keeps eframe from setting its
    // own); elsewhere eframe scales this one.
    viewport = viewport.with_icon(if cfg!(windows) {
        egui::IconData::default()
    } else {
        let i = icon::app(256);
        egui::IconData { rgba: i.rgba, width: i.size, height: i.size }
    });
    let options = eframe::NativeOptions { viewport, wgpu_options: light_graphics(), ..Default::default() };
    let result = eframe::run_native(
        "cachedisk",
        options,
        Box::new(move |cc| {
            #[cfg(windows)]
            {
                use eframe::wgpu::rwh::{HasWindowHandle, RawWindowHandle};
                if let Ok(RawWindowHandle::Win32(w)) = cc.window_handle().map(|h| h.as_raw()) {
                    cachedisk_app::tray_windows::set_window_icons(w.hwnd.get());
                }
            }
            #[cfg(target_os = "linux")]
            {
                use eframe::wgpu::rwh::{HasWindowHandle, RawWindowHandle};
                let wayland = matches!(cc.window_handle().map(|h| h.as_raw()), Ok(RawWindowHandle::Wayland(_)));
                if let Some(s) = &window_slot {
                    s.set(&cc.egui_ctx, wayland);
                }
                cachedisk_app::linux_desktop::follow_color_scheme(&cc.egui_ctx);
            }
            theme::install(&cc.egui_ctx);
            let mut app = App::new(backend);
            if uninstall {
                app.screen = Screen::Uninstall;
            }
            Ok(Box::new(Window { app, smoke_test: smoke_test.then_some(0) }))
        }),
    );
    #[cfg(target_os = "linux")]
    drop(linux_window);
    if let Err(e) = result {
        let text = format!("The $disk window cannot open: {e}");
        if smoke_test {
            eprintln!("cachedisk-app: {text}");
        } else {
            fail(&text);
        }
        std::process::exit(1);
    }
}

/// `--tray`: the icon by the clock, until it is closed.
fn run_tray(backend: Arc<dyn Backend>, demo: bool, restart: bool, smoke_test: bool) {
    #[cfg(windows)]
    {
        let opts = cachedisk_app::tray_windows::Options { restart, smoke_test, demo };
        if let Err(e) = cachedisk_app::tray_windows::run(backend, opts) {
            if smoke_test {
                eprintln!("cachedisk-app: {e}");
            } else {
                fail(&e);
            }
            std::process::exit(1);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (backend, demo, restart, smoke_test);
        fail("the icon by the clock is on Windows only, for now");
        std::process::exit(1);
    }
}

/// The graphics settings of a window with little to draw: small blocks of
/// graphics memory (wgpu's default reserves blocks of 64 to 256 MiB, made
/// for games) and one frame queued at a time.
fn light_graphics() -> eframe::egui_wgpu::WgpuConfiguration {
    use eframe::egui_wgpu::{SurfaceConfig, WgpuConfiguration, WgpuSetup, WgpuSetupCreateNew};
    use eframe::wgpu;
    let mut setup = WgpuSetupCreateNew::without_display_handle();
    let usual = setup.device_descriptor.clone();
    setup.device_descriptor = Arc::new(move |adapter| wgpu::DeviceDescriptor {
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        ..usual(adapter)
    });
    WgpuConfiguration {
        surface: SurfaceConfig::LOW_LATENCY,
        wgpu_setup: WgpuSetup::CreateNew(setup),
        ..Default::default()
    }
}

/// Says what went wrong where the person can see it: a message box on
/// Windows (where the app has no console), else on standard error.
fn fail(text: &str) {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "user32")]
        extern "system" {
            fn MessageBoxW(window: *mut std::ffi::c_void, text: *const u16, caption: *const u16, kind: u32) -> i32;
        }
        let wide = |s: &str| std::ffi::OsStr::new(s).encode_wide().chain(Some(0)).collect::<Vec<u16>>();
        let (t, c) = (wide(text), wide("$disk"));
        const MB_ICONERROR: u32 = 0x10;
        // SAFETY: NUL-terminated strings; no owner window.
        unsafe { MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), MB_ICONERROR) };
    }
    eprintln!("cachedisk-app: {text}");
}
