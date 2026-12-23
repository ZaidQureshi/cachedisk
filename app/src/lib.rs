//! The cachedisk app: a window for setting up and using cachedisk drives. It
//! never has administrator rights: it reads through cachedisk commands that
//! need none and the drives' status files, and each change runs cachedisk
//! once with administrator rights, which the system asks the person for.
//! `cachedisk-app --demo` shows made-up drives and changes nothing.

pub mod app;
pub mod backend;
pub mod elevate;
#[path = "../../crates/cachedisk/icon/icon.rs"]
pub mod icon;
pub mod icon_files;
#[cfg(target_os = "linux")]
pub mod linux_desktop;
pub mod model;
pub mod theme;
pub mod tray;
#[cfg(windows)]
pub mod tray_windows;
pub mod view;
#[cfg(test)]
#[path = "../../crates/cachedisk/icon/winres.rs"]
mod winres;

pub use app::App;

/// The eframe side of the app.
pub struct Window {
    pub app: App,
    /// `--smoke-test`: frames drawn so far; the window closes after
    /// [`SMOKE_FRAMES`].
    pub smoke_test: Option<u32>,
}

/// How many frames `--smoke-test` draws before it closes the window.
pub const SMOKE_FRAMES: u32 = 5;

impl eframe::App for Window {
    fn ui(&mut self, ui: &mut eframe::egui::Ui, frame: &mut eframe::Frame) {
        self.app.show(ui);
        if let Some(n) = &mut self.smoke_test {
            *n += 1;
            if *n == SMOKE_FRAMES {
                let drew_with = frame.wgpu_render_state().map(|s| s.adapter.get_info()).map_or_else(
                    || "no graphics adapter".to_string(),
                    |i| format!("{} ({:?}, {:?})", i.name, i.backend, i.device_type),
                );
                println!("cachedisk-app: drew {n} frames with {drew_with}");
                ui.ctx().send_viewport_cmd(eframe::egui::ViewportCommand::Close);
            } else {
                ui.ctx().request_repaint();
            }
        }
    }
}
