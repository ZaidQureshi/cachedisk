//! The Linux desktop's part of the window: light or dark as the desktop
//! says, and one window at a time.
//!
//! Both go over the session bus. The desktop's setting comes from the
//! settings portal (`org.freedesktop.appearance` `color-scheme`: 1 dark,
//! 2 light, 0 no preference), read as the window opens and followed as it
//! changes; the title bar follows it too. The window that runs owns the
//! app's name on the bus, and a second start asks it to come forward
//! (`org.freedesktop.Application.Activate`), then ends.

use eframe::egui::{self, Theme};
use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
use zbus::blocking::Connection;
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::zvariant::{OwnedValue, Value};

/// The app's id: its name on the bus, its .desktop file's name and its
/// Wayland app id.
pub const APP_ID: &str = "io.github.zaidqureshi.cachedisk";
/// Where the window answers on the bus.
const APP_PATH: &str = "/io/github/zaidqureshi/cachedisk";
const APPLICATION: &str = "org.freedesktop.Application";

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SETTINGS: &str = "org.freedesktop.portal.Settings";
const APPEARANCE: &str = "org.freedesktop.appearance";
const COLOR_SCHEME: &str = "color-scheme";

/// How long a call on the bus may take: a portal or a window that does
/// not answer is not waited for.
const TIMEOUT: Duration = Duration::from_secs(2);
/// How long the window waits for the desktop's setting before it opens.
const FIRST_ANSWER: Duration = Duration::from_millis(500);

fn session() -> zbus::Result<Connection> {
    zbus::blocking::connection::Builder::session()?.method_timeout(TIMEOUT).build()
}

/// The theme a `color-scheme` value asks for: 1 dark, 2 light; 0 (no
/// preference) and anything else, none. The portal's old `Read` gives the
/// value inside a variant of its own.
pub fn color_scheme(v: &Value) -> Option<Theme> {
    match v {
        Value::U32(1) => Some(Theme::Dark),
        Value::U32(2) => Some(Theme::Light),
        Value::Value(inner) => color_scheme(inner),
        _ => None,
    }
}

/// Reads the desktop's setting and tells `apply` (none: no preference),
/// then tells it each change, until the bus goes away.
pub fn watch_color_scheme(bus: &Connection, apply: impl Fn(Option<Theme>)) -> zbus::Result<()> {
    // Listening before reading: no change between the two is missed.
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(PORTAL)?
        .path(PORTAL_PATH)?
        .interface(SETTINGS)?
        .member("SettingChanged")?
        .add_arg(APPEARANCE)?
        .add_arg(COLOR_SCHEME)?
        .build();
    let changes = zbus::blocking::MessageIterator::for_match_rule(rule, bus, Some(16))?;
    let read =
        |method: &str| bus.call_method(Some(PORTAL), PORTAL_PATH, Some(SETTINGS), method, &(APPEARANCE, COLOR_SCHEME));
    // ReadOne came with version 2 of the portal; Read before it.
    let now = read("ReadOne").or_else(|_| read("Read"))?;
    let v: OwnedValue = now.body().deserialize()?;
    apply(color_scheme(&v));
    for m in changes {
        let (_, _, v): (String, String, OwnedValue) = m?.body().deserialize()?;
        apply(color_scheme(&v));
    }
    Ok(())
}

/// Follows the desktop's light or dark setting from now on: light until
/// it says otherwise, and when it has no preference (as GNOME's default
/// look is). Waits a moment for its first answer, so that the window does
/// not open in the other colours.
pub fn follow_color_scheme(ctx: &egui::Context) {
    apply_theme(ctx, Theme::Light);
    let (first, answered) = mpsc::channel();
    let c = ctx.clone();
    let spawned = std::thread::Builder::new().name("color scheme".into()).spawn(move || {
        let r = session().and_then(|bus| {
            watch_color_scheme(&bus, |t| {
                apply_theme(&c, t.unwrap_or(Theme::Light));
                let _ = first.send(());
            })
        });
        if let Err(e) = r {
            eprintln!("cachedisk-app: the desktop's light or dark setting is unknown, so light: {e}");
        }
    });
    if spawned.is_ok() {
        let _ = answered.recv_timeout(FIRST_ANSWER);
    }
}

fn apply_theme(ctx: &egui::Context, theme: Theme) {
    if ctx.options(|o| o.theme_preference) == egui::ThemePreference::from(theme) {
        return;
    }
    ctx.set_theme(theme);
    // The title bar too: the one winit draws on Wayland, or the desktop's
    // on X11.
    ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(match theme {
        Theme::Dark => egui::SystemTheme::Dark,
        Theme::Light => egui::SystemTheme::Light,
    }));
    ctx.request_repaint();
}

/// Where a second start finds the window, once eframe has made it.
#[derive(Clone, Default)]
pub struct WindowSlot(Arc<Mutex<Option<(egui::Context, bool)>>>);

impl WindowSlot {
    /// The window, and whether it is a Wayland one.
    pub fn set(&self, ctx: &egui::Context, wayland: bool) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some((ctx.clone(), wayland));
    }

    fn bring_forward(&self) {
        let Some((ctx, wayland)) = self.0.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
            return;
        };
        if wayland {
            // A Wayland window may not take the focus; the desktop shows
            // that it asks for it (GNOME: "$disk is ready").
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Informational));
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        ctx.request_repaint();
    }
}

/// The window that runs, which a second start brings forward.
pub struct WindowInstance {
    /// Owns the app's name on the bus while the window is open.
    _bus: Option<Connection>,
    pub slot: WindowSlot,
}

/// Claims the app's name on the session bus for this window. None if
/// another window has it: that window was asked to come forward, and this
/// start should end. Without a session bus, or if the window that has the
/// name does not answer, this window opens all the same.
pub fn window_instance() -> Option<WindowInstance> {
    let slot = WindowSlot::default();
    let s = slot.clone();
    match session().and_then(|bus| claim(bus, move || s.bring_forward())) {
        Ok(Claim::Ours(bus)) => Some(WindowInstance { _bus: Some(bus), slot }),
        Ok(Claim::Theirs) => None,
        Err(e) => {
            eprintln!("cachedisk-app: a second start will open a second window: {e}");
            Some(WindowInstance { _bus: None, slot })
        }
    }
}

/// Who has the app's name.
pub enum Claim {
    /// This connection: the window answers there while it is open.
    Ours(Connection),
    /// Another window, which was asked to come forward.
    Theirs,
}

/// Answers `Activate` (and `Open`, `ActivateAction`) at the app's path by
/// calling `activated`, and asks for the app's name; if another window
/// has it, asks that one to come forward instead.
pub fn claim(bus: Connection, activated: impl Fn() + Send + Sync + 'static) -> zbus::Result<Claim> {
    bus.object_server().at(APP_PATH, Application { activated: Box::new(activated) })?;
    // zbus gives a name that has an owner already as NameTaken.
    match bus.request_name_with_flags(APP_ID, RequestNameFlags::DoNotQueue.into()) {
        Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => Ok(Claim::Ours(bus)),
        Ok(RequestNameReply::Exists | RequestNameReply::InQueue) | Err(zbus::Error::NameTaken) => {
            let no_platform_data = HashMap::<&str, Value>::new();
            bus.call_method(Some(APP_ID), APP_PATH, Some(APPLICATION), "Activate", &(no_platform_data,))?;
            Ok(Claim::Theirs)
        }
        Err(e) => Err(e),
    }
}

/// `org.freedesktop.Application`, as desktops and launchers call it.
struct Application {
    activated: Box<dyn Fn() + Send + Sync>,
}

#[zbus::interface(name = "org.freedesktop.Application")]
impl Application {
    fn activate(&self, _platform_data: HashMap<String, OwnedValue>) {
        (self.activated)();
    }

    fn open(&self, _uris: Vec<String>, _platform_data: HashMap<String, OwnedValue>) {
        (self.activated)();
    }

    fn activate_action(
        &self,
        _action: String,
        _parameter: Vec<OwnedValue>,
        _platform_data: HashMap<String, OwnedValue>,
    ) {
        (self.activated)();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    /// A bus of the test's own, without the system's services; None where
    /// dbus-daemon is not installed.
    struct Bus {
        daemon: Child,
        address: String,
        _config: std::path::PathBuf,
    }

    impl Bus {
        fn start(name: &str) -> Option<Bus> {
            let config = std::env::temp_dir().join(format!("cachedisk-app-{name}-{}.conf", std::process::id()));
            let mut f = std::fs::File::create(&config).ok()?;
            f.write_all(
                br#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
            )
            .ok()?;
            let mut daemon = Command::new("dbus-daemon")
                .arg(format!("--config-file={}", config.display()))
                .args(["--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let mut address = String::new();
            BufReader::new(daemon.stdout.take()?).read_line(&mut address).ok()?;
            Some(Bus { daemon, address: address.trim().to_string(), _config: config })
        }

        fn connect(&self) -> Connection {
            zbus::blocking::connection::Builder::address(self.address.as_str())
                .unwrap()
                .method_timeout(TIMEOUT)
                .build()
                .unwrap()
        }
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
            let _ = std::fs::remove_file(&self._config);
        }
    }

    #[test]
    fn color_scheme_values() {
        assert_eq!(color_scheme(&Value::U32(1)), Some(Theme::Dark));
        assert_eq!(color_scheme(&Value::U32(2)), Some(Theme::Light));
        assert_eq!(color_scheme(&Value::U32(0)), None);
        assert_eq!(color_scheme(&Value::U32(7)), None);
        assert_eq!(color_scheme(&Value::from("dark")), None);
        // As the portal's old Read gives it.
        assert_eq!(color_scheme(&Value::Value(Box::new(Value::U32(1)))), Some(Theme::Dark));
    }

    /// The settings portal, as far as the app uses it.
    struct Portal {
        scheme: u32,
    }

    #[zbus::interface(name = "org.freedesktop.portal.Settings")]
    impl Portal {
        fn read_one(&self, namespace: String, key: String) -> zbus::fdo::Result<Value<'static>> {
            if namespace == APPEARANCE && key == COLOR_SCHEME {
                Ok(Value::from(self.scheme))
            } else {
                Err(zbus::fdo::Error::Failed(format!("no setting {namespace} {key}")))
            }
        }
    }

    #[test]
    fn the_desktops_light_or_dark_setting_is_read_then_followed() {
        let Some(bus) = Bus::start("portal") else {
            eprintln!("skipped: needs dbus-daemon");
            return;
        };
        let portal = bus.connect();
        portal.object_server().at(PORTAL_PATH, Portal { scheme: 2 }).unwrap();
        portal.request_name(PORTAL).unwrap();
        let (tx, rx) = mpsc::channel();
        let app = bus.connect();
        let watcher = std::thread::spawn(move || {
            let _ = watch_color_scheme(&app, |t| tx.send(t).unwrap());
        });
        let next = || rx.recv_timeout(Duration::from_secs(5)).expect("no answer from the watcher");
        assert_eq!(next(), Some(Theme::Light));
        let change = |namespace: &str, key: &str, v: u32| {
            portal
                .emit_signal(None::<&str>, PORTAL_PATH, SETTINGS, "SettingChanged", &(namespace, key, Value::from(v)))
                .unwrap();
        };
        change(APPEARANCE, COLOR_SCHEME, 1);
        assert_eq!(next(), Some(Theme::Dark));
        // Another setting changes nothing.
        change(APPEARANCE, "accent-color", 2);
        change(APPEARANCE, COLOR_SCHEME, 0);
        assert_eq!(next(), None);
        drop(bus);
        watcher.join().unwrap();
    }

    #[test]
    fn a_second_start_brings_the_first_window_forward() {
        let Some(bus) = Bus::start("instance") else {
            eprintln!("skipped: needs dbus-daemon");
            return;
        };
        let asked = Arc::new(AtomicUsize::new(0));
        let a = asked.clone();
        let first = claim(bus.connect(), move || {
            a.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
        assert!(matches!(first, Claim::Ours(_)));
        let second = claim(bus.connect(), || panic!("the second start was asked to come forward")).unwrap();
        assert!(matches!(second, Claim::Theirs));
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        // A desktop's launcher may call it too.
        let launcher = bus.connect();
        let data = HashMap::<&str, Value>::new();
        launcher.call_method(Some(APP_ID), APP_PATH, Some(APPLICATION), "Activate", &(data,)).unwrap();
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        // Once the first window has closed, the next start opens a window.
        drop(first);
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            match claim(bus.connect(), || {}) {
                Ok(Claim::Ours(_)) => break,
                // The bus has not seen the first window go yet.
                Ok(Claim::Theirs) | Err(_) if Instant::now() < until => std::thread::sleep(Duration::from_millis(50)),
                Ok(Claim::Theirs) => panic!("the name stayed taken after the first window closed"),
                Err(e) => panic!("{e}"),
            }
        }
    }
}
