//! The icon by the clock on Windows: `cachedisk-app --tray`, a process with no
//! window to show and no graphics. It draws what [`crate::tray`] works out:
//! the icon and its text, the menu and the notifications. A hidden window
//! gets the icon's clicks and the news from a thread that reads the drives'
//! status files every 5 seconds, and lists the drives once a minute or when
//! one of them changes.
//!
//! Also here: starting at sign-in (a value under this account's Run key),
//! finding and closing the tray, and the window's single instance.

use crate::backend::Backend;
use crate::icon::{self, Icon};
use crate::model::DriveInfo;
use crate::tray::{self, Does, Item, Notice, Settings, TrayView, Watch};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_FILE_NOT_FOUND, HANDLE, HWND, LPARAM, LRESULT, WAIT_ABANDONED, WAIT_OBJECT_0,
    WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
use windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
use windows_sys::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows_sys::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_DWORD,
    RRF_RT_REG_SZ,
};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, OpenMutexW, OpenProcess, QueryFullProcessImageNameW, ReleaseMutex, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION, SYNCHRONIZATION_SYNCHRONIZE,
};
use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows_sys::Win32::UI::HiDpi::{
    GetDpiForSystem, GetDpiForWindow, GetSystemMetricsForDpi, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_LARGE_ICON,
    NIIF_NOSOUND, NIIF_RESPECT_QUIET_TIME, NIIF_USER, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NINF_KEY,
    NIN_BALLOONUSERCLICK, NIN_SELECT, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, AppendMenuW, ChangeWindowMessageFilterEx, CreateIconIndirect, CreatePopupMenu,
    CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, EnumWindows,
    FindWindowW, GetClassNameW, GetMessageW, GetSystemMetrics, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    KillTimer, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SendMessageW,
    SetForegroundWindow, SetMenuDefaultItem, SetTimer, ShowWindow, SystemParametersInfoW, TrackPopupMenuEx,
    TranslateMessage, ASFW_ANY, HICON, HMENU, ICONINFO, ICON_BIG, ICON_SMALL, MF_CHECKED, MF_GRAYED, MF_POPUP,
    MF_SEPARATOR, MF_STRING, MSG, MSGFLT_ALLOW, SM_CXICON, SM_CXSMICON, SM_MENUDROPALIGNMENT, SPI_GETHIGHCONTRAST,
    SW_RESTORE, SW_SHOWNORMAL, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTALIGN, TPM_RIGHTBUTTON, WM_APP,
    WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_NULL, WM_SETICON, WM_TIMER, WNDCLASSEXW, WS_OVERLAPPED,
};

/// The hidden window's class: how a new tray, and the window, find the
/// tray that runs.
const CLASS: &str = "cachedisk-tray";
/// Held by the tray that runs: one for each account that is signed in.
const TRAY_MUTEX: &str = r"Local\cachedisk-tray";
/// Held by the window that is open.
const WINDOW_MUTEX: &str = r"Local\cachedisk-window";
/// The open window's title and class (winit's own class name).
const WINDOW_TITLE: &str = "$disk";
const DEMO_WINDOW_TITLE: &str = "$disk (demo)";
const WINDOW_CLASS: &str = "Window Class";
/// What starts the tray when this account signs in.
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Where Startup apps (in Settings and Task Manager) marks a Run value as
/// turned off.
const APPROVED_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const RUN_VALUE: &str = "cachedisk";

/// The icon's clicks, and news from the threads.
const WM_TRAY: u32 = WM_APP + 1;
const WM_NEWS: u32 = WM_APP + 2;
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;
const ICON_ID: u32 = 1;
/// Once a minute: the icon is there, and the program file is the same.
const TIMER_CHECK: usize = 1;
const CHECK_MS: u32 = 60_000;
/// The next notification, a few seconds after the last.
const TIMER_NOTICE: usize = 2;
const NOTICE_GAP_MS: u32 = 6_000;
const LOOK_EVERY: Duration = Duration::from_secs(5);
const LIST_EVERY: Duration = Duration::from_secs(60);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}

/// Copies `text` into a fixed buffer of a Windows structure, cut to fit with
/// its closing NUL.
fn fill(buf: &mut [u16], text: &str) {
    let text = tray::clip(text, buf.len() - 1);
    for (d, c) in buf.iter_mut().zip(text.encode_utf16().chain(Some(0))) {
        *d = c;
    }
}

fn last_error() -> std::io::Error {
    std::io::Error::last_os_error()
}

/// A window of this or another process, to post messages to from any
/// thread.
#[derive(Clone, Copy)]
struct PostTo(HWND);

// SAFETY: a window handle is a number that any thread may post to.
unsafe impl Send for PostTo {}

impl PostTo {
    fn post(self, msg: u32) {
        // SAFETY: posting to a window that may be gone only fails.
        unsafe { PostMessageW(self.0, msg, 0, 0) };
    }
}

// ------------------------------------------------------------- instances --

/// A named mutex this process holds while it runs: the tray's, or the
/// window's.
pub struct Instance(HANDLE);

impl Instance {
    /// Takes the mutex, waiting up to `ms` for another process to let it go;
    /// `None` while another holds it.
    fn take(name: &str, ms: u32) -> Option<Instance> {
        let name = wide(name);
        // SAFETY: a NUL-terminated name; no security attributes.
        let h = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
        if h.is_null() {
            // Cannot tell: run.
            return Some(Instance(h));
        }
        // SAFETY: a mutex handle just made.
        match unsafe { WaitForSingleObject(h, ms) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Some(Instance(h)),
            _ => {
                // SAFETY: as above.
                unsafe { CloseHandle(h) };
                None
            }
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the mutex this process holds.
            unsafe {
                ReleaseMutex(self.0);
                CloseHandle(self.0);
            }
        }
    }
}

/// Whether a tray runs for this account.
pub fn tray_running() -> bool {
    let name = wide(TRAY_MUTEX);
    // SAFETY: a NUL-terminated name.
    let h = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) };
    if h.is_null() {
        return false;
    }
    // SAFETY: the handle just opened.
    unsafe { CloseHandle(h) };
    true
}

/// Asks the tray that runs to close, and waits up to 5 s for it to end.
pub fn close_tray() {
    let class = wide(CLASS);
    // SAFETY: a NUL-terminated class name; no title.
    let hwnd = unsafe { FindWindowW(class.as_ptr(), null()) };
    if hwnd.is_null() {
        return;
    }
    PostTo(hwnd).post(WM_CLOSE);
    let until = Instant::now() + Duration::from_secs(5);
    while tray_running() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The window opens once: a second start brings the open window forward
/// and ends (`None`). `Some` holds the window's mutex while it is open.
pub fn window_instance() -> Option<Instance> {
    if let Some(i) = Instance::take(WINDOW_MUTEX, 0) {
        return Some(i);
    }
    // Another window is open, or opening: find it.
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(w) = find_window(false) {
            bring_forward(w);
            return None;
        }
        if Instant::now() >= until {
            // Open but never shown, or stuck: open another rather than none.
            return Some(Instance(null_mut()));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The open cachedisk window (the demo's, for the demo) of another process
/// of this program.
fn find_window(demo: bool) -> Option<HWND> {
    struct Search {
        title: Vec<u16>,
        class: Vec<u16>,
        program: String,
        me: u32,
        found: HWND,
    }
    unsafe extern "system" fn each(hwnd: HWND, lparam: LPARAM) -> i32 {
        // SAFETY: `lparam` is the Search below, alive while EnumWindows
        // runs.
        let s = unsafe { &mut *(lparam as *mut Search) };
        let mut buf = [0u16; 64];
        // SAFETY: a buffer of the size given.
        let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if buf[..n.max(0) as usize] != s.class[..s.class.len() - 1] {
            return 1;
        }
        // SAFETY: as above; for another process's window this reads the
        // title Windows keeps, without waiting for that process.
        let n = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if buf[..n.max(0) as usize] != s.title[..s.title.len() - 1] {
            return 1;
        }
        let mut pid = 0;
        // SAFETY: a window handle from EnumWindows.
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if pid == s.me || !program_of(pid).is_some_and(|p| p.eq_ignore_ascii_case(&s.program)) {
            return 1;
        }
        s.found = hwnd;
        0
    }
    let program = std::env::current_exe().ok()?.file_name()?.to_string_lossy().into_owned();
    let mut s = Search {
        title: wide(if demo { DEMO_WINDOW_TITLE } else { WINDOW_TITLE }),
        class: wide(WINDOW_CLASS),
        program,
        me: std::process::id(),
        found: null_mut(),
    };
    // SAFETY: the callback reads `s` only while EnumWindows runs.
    unsafe { EnumWindows(Some(each), &mut s as *mut Search as LPARAM) };
    (!s.found.is_null()).then_some(s.found)
}

/// The file name of a process's program: `cachedisk-app.exe`.
fn program_of(pid: u32) -> Option<String> {
    // SAFETY: a process id; the handle is closed below.
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        return None;
    }
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: a buffer of the length given.
    let ok = unsafe { QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) };
    // SAFETY: the handle opened above.
    unsafe { CloseHandle(h) };
    if ok == 0 {
        return None;
    }
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    Some(path.rsplit('\\').next().unwrap_or(&path).to_string())
}

fn bring_forward(hwnd: HWND) {
    // SAFETY: a window handle; these only fail if it is gone.
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        SetForegroundWindow(hwnd);
    }
}

// --------------------------------------------------------------- sign-in --

/// A text value of this account's registry.
fn reg_text(key: &str, value: &str) -> Option<String> {
    let (k, v) = (wide(key), wide(value));
    let mut buf = vec![0u16; 2048];
    let mut bytes = (buf.len() * 2) as u32;
    // SAFETY: a buffer of `bytes` bytes.
    let e = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            k.as_ptr(),
            v.as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if e != 0 {
        return None;
    }
    let len = (bytes as usize / 2).min(buf.len());
    let text = &buf[..len];
    let end = text.iter().position(|&c| c == 0).unwrap_or(len);
    Some(String::from_utf16_lossy(&text[..end]))
}

/// A binary value of this account's registry.
fn reg_binary(key: &str, value: &str) -> Option<Vec<u8>> {
    let (k, v) = (wide(key), wide(value));
    let mut buf = vec![0u8; 256];
    let mut bytes = buf.len() as u32;
    // SAFETY: a buffer of `bytes` bytes.
    let e = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            k.as_ptr(),
            v.as_ptr(),
            RRF_RT_REG_BINARY,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if e != 0 {
        return None;
    }
    buf.truncate(bytes as usize);
    Some(buf)
}

/// A number (DWORD) of this account's registry.
fn reg_dword(key: &str, value: &str) -> Option<u32> {
    let (k, v) = (wide(key), wide(value));
    let mut n = 0u32;
    let mut bytes = size_of::<u32>() as u32;
    // SAFETY: room for one DWORD, as `bytes` says.
    let e = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            k.as_ptr(),
            v.as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut n as *mut u32).cast(),
            &mut bytes,
        )
    };
    (e == 0).then_some(n)
}

fn reg_set_text(key: &str, value: &str, text: &str) -> Result<(), String> {
    let (k, v, t) = (wide(key), wide(value), wide(text));
    // SAFETY: NUL-terminated strings; the data's length in bytes.
    let e = unsafe {
        RegSetKeyValueW(HKEY_CURRENT_USER, k.as_ptr(), v.as_ptr(), REG_SZ, t.as_ptr().cast(), (t.len() * 2) as u32)
    };
    if e != 0 {
        return Err(format!("cannot write {value} under HKEY_CURRENT_USER\\{key}: {}", os_error(e)));
    }
    Ok(())
}

/// Deletes a value; one that is not there is fine.
fn reg_delete(key: &str, value: &str) -> Result<(), String> {
    let (k, v) = (wide(key), wide(value));
    // SAFETY: NUL-terminated strings.
    let e = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, k.as_ptr(), v.as_ptr()) };
    if e != 0 && e != ERROR_FILE_NOT_FOUND {
        return Err(format!("cannot delete {value} under HKEY_CURRENT_USER\\{key}: {}", os_error(e)));
    }
    Ok(())
}

fn os_error(code: u32) -> std::io::Error {
    std::io::Error::from_raw_os_error(code as i32)
}

/// Whether a Run value starts something: it is there, and not turned off
/// under Startup apps (which marks it off with an odd first byte).
fn starts(run_key: &str, approved_key: &str, value: &str) -> bool {
    reg_text(run_key, value).is_some()
        && !reg_binary(approved_key, value).is_some_and(|b| b.first().is_some_and(|x| x & 1 == 1))
}

/// Whether the tray starts when this account signs in.
pub fn starts_at_sign_in() -> bool {
    starts(RUN_KEY, APPROVED_KEY, RUN_VALUE)
}

/// The command a Run value holds for the tray of `exe`.
fn run_command(exe: &Path) -> String {
    format!("\"{}\" --tray", exe.display())
}

/// The program a Run value's command runs: the first word, or what the
/// first quotes hold.
fn command_program(command: &str) -> &str {
    let c = command.trim_start();
    match c.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or(rest),
        None => c.split_whitespace().next().unwrap_or(c),
    }
}

/// The Run value of nasdisk's tray (as cachedisk was called up to 0.2).
const OLD_RUN_VALUE: &str = "nasdisk";

/// Whether nasdisk's tray starts when this account signs in.
pub fn old_starts_at_sign_in() -> bool {
    starts(RUN_KEY, APPROVED_KEY, OLD_RUN_VALUE)
}

/// Takes nasdisk's Run value away once the program it runs is gone
/// (`cachedisk migrate` removed it), and has the tray of `app` start at
/// sign-in instead if nasdisk's did and nothing is set for it yet.
pub fn move_old_start_at_sign_in(app: &Path) -> Result<(), String> {
    move_run_value(RUN_KEY, APPROVED_KEY, OLD_RUN_VALUE, RUN_VALUE, app)
}

fn move_run_value(run_key: &str, approved_key: &str, old: &str, new: &str, app: &Path) -> Result<(), String> {
    let Some(command) = reg_text(run_key, old) else { return Ok(()) };
    if Path::new(command_program(&command)).is_file() {
        // nasdisk is still installed: not moved yet.
        return Ok(());
    }
    if starts(run_key, approved_key, old) && app.is_file() && reg_text(run_key, new).is_none() {
        reg_set_text(run_key, new, &run_command(app))?;
        reg_delete(approved_key, new)?;
    }
    reg_delete(run_key, old)?;
    reg_delete(approved_key, old)
}

/// Has `exe --tray` start when this account signs in (`None`: stops that).
/// Turning it on also clears a mark under Startup apps that turned it off.
pub fn set_start_at_sign_in(exe: Option<&Path>) -> Result<(), String> {
    match exe {
        Some(exe) => {
            reg_set_text(RUN_KEY, RUN_VALUE, &run_command(exe))?;
            reg_delete(APPROVED_KEY, RUN_VALUE)
        }
        None => reg_delete(RUN_KEY, RUN_VALUE),
    }
}

/// Shows the tray of `exe` and has it start at sign-in, replacing one that
/// runs; or (`None`) stops both.
pub fn show(exe: Option<&Path>) -> Result<(), String> {
    match exe {
        Some(exe) => {
            if !exe.is_file() {
                return Err(format!("there is no {}", exe.display()));
            }
            set_start_at_sign_in(Some(exe))?;
            Command::new(exe)
                .args(["--tray", "--restart"])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .map(|_| ())
                .map_err(|e| format!("cannot start {}: {e}", exe.display()))
        }
        None => {
            let r = set_start_at_sign_in(None);
            close_tray();
            r
        }
    }
}

/// For the window as it opens: starts the tray, if it should run and does
/// not.
pub fn start_if_wanted(exe: &Path) {
    if starts_at_sign_in() && !tray_running() {
        let _ = Command::new(exe).arg("--tray").creation_flags(CREATE_NO_WINDOW).spawn();
    }
}

// ----------------------------------------------------------------- icons --

/// A Windows icon of the image.
fn make_icon(img: &icon::Image) -> HICON {
    let s = img.size as i32;
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: s,
            // From the top down.
            biHeight: -s,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = null_mut();
    // SAFETY: a 32-bit bitmap of the size given; `bits` gets its pixels.
    let color = unsafe { CreateDIBSection(null_mut(), &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
    if color.is_null() || bits.is_null() {
        return null_mut();
    }
    // SAFETY: the bitmap's s * s pixels of 4 bytes.
    let pixels = unsafe { std::slice::from_raw_parts_mut(bits.cast::<u8>(), (s * s * 4) as usize) };
    for (d, p) in pixels.chunks_exact_mut(4).zip(img.rgba.chunks_exact(4)) {
        d.copy_from_slice(&[p[2], p[1], p[0], p[3]]);
    }
    // The mask says nothing: the pixels' alpha does (rows of whole 16-bit
    // words).
    let mask_bits = vec![0u8; (s as usize).div_ceil(16) * 2 * s as usize];
    // SAFETY: a 1-bit bitmap from `mask_bits`, which is big enough.
    let mask = unsafe { CreateBitmap(s, s, 1, 1, mask_bits.as_ptr().cast()) };
    let ii = ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
    // SAFETY: the two bitmaps above, which the icon copies.
    let icon = unsafe { CreateIconIndirect(&ii) };
    // SAFETY: bitmaps this function made.
    unsafe {
        DeleteObject(color);
        DeleteObject(mask);
    }
    icon
}

/// The window's icons, drawn at the sizes Windows uses for its title bar
/// and taskbar. `hwnd` is the window's handle.
pub fn set_window_icons(hwnd: isize) {
    let hwnd = hwnd as HWND;
    // SAFETY: a window of this process; the icons stay while it is open.
    unsafe {
        let dpi = match GetDpiForWindow(hwnd) {
            0 => GetDpiForSystem(),
            d => d,
        };
        for (kind, metric) in [(ICON_SMALL, SM_CXSMICON), (ICON_BIG, SM_CXICON)] {
            let size = GetSystemMetricsForDpi(metric, dpi).clamp(16, 256);
            let icon = make_icon(&icon::app(size as u32));
            if !icon.is_null() {
                SendMessageW(hwnd, WM_SETICON, kind as WPARAM, icon as LPARAM);
            }
        }
    }
}

/// Identifies a program file: a new file in its place (an update) differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileId {
    volume: u32,
    index: u64,
    size: u64,
    written: u64,
}

fn file_id(path: &Path) -> Option<FileId> {
    let f = std::fs::File::open(path).ok()?;
    // SAFETY: plain data.
    let mut i: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: an open file's handle.
    if unsafe { GetFileInformationByHandle(f.as_raw_handle() as HANDLE, &mut i) } == 0 {
        return None;
    }
    let pair = |hi: u32, lo: u32| (hi as u64) << 32 | lo as u64;
    Some(FileId {
        volume: i.dwVolumeSerialNumber,
        index: pair(i.nFileIndexHigh, i.nFileIndexLow),
        size: pair(i.nFileSizeHigh, i.nFileSizeLow),
        written: pair(i.ftLastWriteTime.dwHighDateTime, i.ftLastWriteTime.dwLowDateTime),
    })
}

// ------------------------------------------------------------------ tray --

/// How `--tray` runs.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// Replaces a tray that runs (after an update).
    pub restart: bool,
    /// Adds the icon, shows what it would, takes it away again, and says
    /// how that went: for CI, where nobody looks.
    pub smoke_test: bool,
    /// The demo's drives.
    pub demo: bool,
}

/// What the threads tell the tray.
enum Event {
    /// A new look at the drives.
    /// `notices` tell of problems; `news` of what the person asked for (a
    /// prefetch that ended).
    Looked { drives: Vec<DriveInfo>, view: TrayView, notices: Vec<Notice>, news: Vec<Notice> },
    /// A mount or unmount from the menu has ended.
    Done { name: String, title: String, mount: bool, result: Result<String, String> },
}

/// What the tray keeps, on the thread of its window.
struct Tray {
    hwnd: HWND,
    backend: Arc<dyn Backend>,
    demo: bool,
    /// The icon is in the notification area (adding it fails while there
    /// is no taskbar, as early in a sign-in).
    added: bool,
    view: TrayView,
    drives: Vec<DriveInfo>,
    settings: Settings,
    /// Drives with a mount or unmount on its way, and what they say
    /// meanwhile.
    busy: BTreeMap<String, String>,
    /// Notifications to show, and whether the person asked for them (the
    /// result of a mount from the menu).
    notices: VecDeque<(Notice, bool)>,
    /// A notification was shown less than NOTICE_GAP_MS ago.
    noticed: bool,
    icons: HashMap<(Icon, i32), HICON>,
    events: Receiver<Event>,
    tell: Sender<Event>,
    /// Asks the looking thread to look (and list the drives) now.
    look: Sender<()>,
    exe: PathBuf,
    exe_id: Option<FileId>,
    /// A change to the program file seen at the last check: acted on if it
    /// is still there at the next.
    exe_change: Option<Option<FileId>>,
}

thread_local! {
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
}

/// Runs `f` on the tray, unless it is busy further up the stack (a menu
/// open): then the message waits for the next one.
fn with_tray<R>(f: impl FnOnce(&mut Tray) -> R) -> Option<R> {
    TRAY.with(|t| t.try_borrow_mut().ok().and_then(|mut t| t.as_mut().map(f)))
}

static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

/// The message Explorer sends when the taskbar comes (back): after a
/// restart of Explorer, the icons have to be added again.
fn taskbar_created() -> u32 {
    let m = TASKBAR_CREATED.load(Ordering::Relaxed);
    if m != 0 {
        return m;
    }
    let name = wide("TaskbarCreated");
    // SAFETY: a NUL-terminated name.
    let m = unsafe { RegisterWindowMessageW(name.as_ptr()) };
    TASKBAR_CREATED.store(m, Ordering::Relaxed);
    m
}

/// Runs the tray until it is closed (Quit, a new tray after an update, or
/// the end of the session).
pub fn run(backend: Arc<dyn Backend>, opts: Options) -> Result<(), String> {
    // SAFETY: no arguments to check; fails on old Windows, which is fine.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    // ShellExecuteW (Open G:) may hand the work to shell extensions, which
    // want COM on the thread; this thread has a message loop, as an
    // apartment needs.
    // SAFETY: no pointers; once, on the thread that runs the tray.
    unsafe { CoInitializeEx(null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32) };
    // Before any window, as Windows wants it.
    follow_system_theme();
    let _instance = if opts.smoke_test {
        None
    } else {
        if opts.restart {
            close_tray();
        }
        match Instance::take(TRAY_MUTEX, if opts.restart { 10_000 } else { 0 }) {
            Some(i) => Some(i),
            // A tray runs already.
            None => return Ok(()),
        }
    };
    let hwnd = create_window()?;
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this program's path: {e}"))?;
    let (tell, events) = channel();
    let (look, asked) = channel();
    let mut t = Tray {
        hwnd,
        backend: backend.clone(),
        demo: opts.demo,
        added: false,
        // Windows keeps the first tooltip it sees with the icon (as
        // InitialTooltip, under HKCU\Control Panel\NotifyIconSettings): the
        // program's name alone. The first look, a moment later, fills in
        // the drives.
        view: TrayView { icon: Icon::Off, tooltip: "$disk".into(), drives: Vec::new() },
        drives: Vec::new(),
        settings: Settings::load(),
        busy: BTreeMap::new(),
        notices: VecDeque::new(),
        noticed: false,
        icons: HashMap::new(),
        events,
        tell: tell.clone(),
        look,
        exe_id: file_id(&exe),
        exe,
        exe_change: None,
    };
    if opts.smoke_test {
        let result = smoke_test(&mut t);
        drop(t);
        // SAFETY: the window made above.
        unsafe { DestroyWindow(hwnd) };
        return result;
    }
    let added = t.add_icon();
    if !t.settings.welcomed {
        t.settings.welcomed = true;
        let _ = t.settings.save();
        t.queue(tray::welcome(), false);
    }
    TRAY.with(|c| *c.borrow_mut() = Some(t));
    // SAFETY: the window made above.
    unsafe { SetTimer(hwnd, TIMER_CHECK, CHECK_MS, None) };
    let window = PostTo(hwnd);
    std::thread::spawn(move || look_at_drives(backend, tell, asked, window));
    if let Err(e) = added {
        eprintln!("cachedisk-app: {e}; trying again when the taskbar is there");
    }
    // SAFETY: a standard message loop for the thread's window.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    TRAY.with(|c| c.borrow_mut().take());
    Ok(())
}

fn create_window() -> Result<HWND, String> {
    let class = wide(CLASS);
    // SAFETY: this program's own module.
    let instance = unsafe { GetModuleHandleW(null()) };
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        lpszClassName: class.as_ptr(),
        ..Default::default()
    };
    // SAFETY: a class whose name lives through the call.
    if unsafe { RegisterClassExW(&wc) } == 0 {
        return Err(format!("cannot register the tray's window class: {}", last_error()));
    }
    let title = wide("cachedisk");
    // SAFETY: the class registered above. A top-level window that is never
    // shown: unlike a message-only window, it gets TaskbarCreated.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            instance,
            null(),
        )
    };
    if hwnd.is_null() {
        return Err(format!("cannot make the tray's window: {}", last_error()));
    }
    // Explorer runs without administrator rights: its messages reach a
    // tray that has them only if let through.
    for m in [WM_TRAY, taskbar_created()] {
        // SAFETY: the window above.
        unsafe { ChangeWindowMessageFilterEx(hwnd, m, MSGFLT_ALLOW, null_mut()) };
    }
    Ok(hwnd)
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            // NOTIFYICON_VERSION_4: the event in lParam's low word, the
            // point (for a menu) in wParam.
            let event = (lparam & 0xFFFF) as u32;
            let (x, y) = ((wparam & 0xFFFF) as u16 as i16 as i32, ((wparam >> 16) & 0xFFFF) as u16 as i16 as i32);
            match event {
                NIN_SELECT | NIN_KEYSELECT | NIN_BALLOONUSERCLICK => {
                    with_tray(|t| t.act(Does::Window));
                }
                WM_CONTEXTMENU => show_menu(hwnd, x, y),
                _ => {}
            }
            0
        }
        WM_NEWS => {
            with_tray(|t| t.news());
            0
        }
        WM_TIMER => {
            match wparam {
                TIMER_CHECK => with_tray(|t| t.check()),
                TIMER_NOTICE => with_tray(|t| t.next_notice()),
                _ => None,
            };
            0
        }
        WM_CLOSE => {
            with_tray(|t| t.remove_icon());
            // SAFETY: this window.
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            0
        }
        m if m != 0 && m == taskbar_created() => {
            with_tray(|t| {
                t.added = false;
                if t.add_icon().is_ok() && !t.noticed {
                    t.next_notice();
                }
            });
            0
        }
        // SAFETY: the window's other messages, as Windows handles them.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// The menu, at the point the icon gave; what is chosen is done once it
/// closes.
fn show_menu(hwnd: HWND, x: i32, y: i32) {
    let Some(items) = with_tray(|t| {
        t.look_now();
        t.menu()
    }) else {
        return;
    };
    // The setting may have changed since the last menu.
    follow_system_theme();
    let mut does = Vec::new();
    // SAFETY: menus made and destroyed here; the window is ours.
    let chosen = unsafe {
        let menu = build_menu(&items, &mut does);
        if menu.is_null() {
            return;
        }
        // Without this, the menu stays open when the person clicks away.
        SetForegroundWindow(hwnd);
        let align = if GetSystemMetrics(SM_MENUDROPALIGNMENT) != 0 { TPM_RIGHTALIGN } else { TPM_LEFTALIGN };
        let chosen = TrackPopupMenuEx(menu, align | TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY, x, y, hwnd, null());
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        chosen
    };
    if let Some(d) = usize::try_from(chosen).ok().and_then(|c| c.checked_sub(1)).and_then(|i| does.get(i)) {
        let d = d.clone();
        with_tray(|t| t.act(d));
    }
}

// ------------------------------------------------------------ menu theme --

/// Where Windows keeps the Personalization > Colors choices.
const PERSONALIZE_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";

/// How Windows draws this program's menus (uxtheme.dll's PreferredAppMode).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuTheme {
    /// As for any program that asks for nothing: light, or a contrast
    /// theme's own colours.
    System = 0,
    /// Dark, as File Explorer's menus in dark mode.
    Dark = 2,
}

/// The menus' theme for the system's settings: dark when apps are dark
/// (`AppsUseLightTheme` 0), except under a contrast theme, which draws
/// menus in its own colours.
fn menu_theme(apps_use_light_theme: Option<u32>, high_contrast: bool) -> MenuTheme {
    match (apps_use_light_theme, high_contrast) {
        (Some(0), false) => MenuTheme::Dark,
        _ => MenuTheme::System,
    }
}

/// uxtheme.dll's SetPreferredAppMode and FlushMenuThemes: the only way a
/// program's own menus can be dark. Windows documents neither; they have
/// numbers, not names (135 and 136, since Windows 10 1903), and many
/// programs use them. Older Windows keeps light menus.
struct Uxtheme {
    set_preferred_app_mode: unsafe extern "system" fn(i32) -> i32,
    flush_menu_themes: unsafe extern "system" fn(),
}

fn uxtheme() -> Option<&'static Uxtheme> {
    static UXTHEME: OnceLock<Option<Uxtheme>> = OnceLock::new();
    UXTHEME
        .get_or_init(|| {
            if windows_build()? < 18362 {
                return None;
            }
            // SAFETY: a system library, from System32 only, kept loaded for
            // good; the two functions have these signatures from 1903 on.
            unsafe {
                let lib = LoadLibraryExW(wide("uxtheme.dll").as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
                if lib.is_null() {
                    return None;
                }
                let set = GetProcAddress(lib, 135usize as *const u8)?;
                let flush = GetProcAddress(lib, 136usize as *const u8)?;
                Some(Uxtheme {
                    set_preferred_app_mode: std::mem::transmute::<
                        unsafe extern "system" fn() -> isize,
                        unsafe extern "system" fn(i32) -> i32,
                    >(set),
                    flush_menu_themes: std::mem::transmute::<
                        unsafe extern "system" fn() -> isize,
                        unsafe extern "system" fn(),
                    >(flush),
                })
            }
        })
        .as_ref()
}

/// Windows' build number, from RtlGetVersion (GetVersionEx answers for the
/// newest Windows a program's manifest names).
fn windows_build() -> Option<u32> {
    #[repr(C)]
    struct OsVersionInfo {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
        service_pack: [u16; 128],
    }
    // SAFETY: ntdll.dll is in every process; RtlGetVersion fills the
    // structure whose size it is given.
    unsafe {
        let ntdll = GetModuleHandleW(wide("ntdll.dll").as_ptr());
        if ntdll.is_null() {
            return None;
        }
        let f = GetProcAddress(ntdll, c"RtlGetVersion".as_ptr().cast())?;
        let get = std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            unsafe extern "system" fn(*mut OsVersionInfo) -> i32,
        >(f);
        let mut v = OsVersionInfo {
            size: size_of::<OsVersionInfo>() as u32,
            major: 0,
            minor: 0,
            build: 0,
            platform: 0,
            service_pack: [0; 128],
        };
        (get(&mut v) == 0).then_some(v.build)
    }
}

/// A contrast theme is on.
fn high_contrast() -> bool {
    let mut hc = HIGHCONTRASTW { cbSize: size_of::<HIGHCONTRASTW>() as u32, ..Default::default() };
    // SAFETY: a HIGHCONTRASTW with its size, as SPI_GETHIGHCONTRAST wants.
    let ok =
        unsafe { SystemParametersInfoW(SPI_GETHIGHCONTRAST, hc.cbSize, (&mut hc as *mut HIGHCONTRASTW).cast(), 0) };
    ok != 0 && hc.dwFlags & HCF_HIGHCONTRASTON != 0
}

/// Menus in the system's colours: asks Windows for dark ones while apps
/// are dark, and for the usual ones otherwise. What it asked for last
/// stays until the setting changes; the menu checks each time it opens.
/// The theme now, or none where Windows cannot draw dark menus.
fn follow_system_theme() -> Option<MenuTheme> {
    static ASKED: AtomicI32 = AtomicI32::new(-1);
    let ux = uxtheme()?;
    let theme = menu_theme(reg_dword(PERSONALIZE_KEY, "AppsUseLightTheme"), high_contrast());
    if ASKED.swap(theme as i32, Ordering::Relaxed) != theme as i32 {
        // SAFETY: a PreferredAppMode; no arguments.
        unsafe {
            (ux.set_preferred_app_mode)(theme as i32);
            (ux.flush_menu_themes)();
        }
    }
    Some(theme)
}

/// A Windows menu of the items; `does` gets what each command number
/// does (number n at n - 1).
///
/// # Safety
/// The menu returned is the caller's to destroy.
unsafe fn build_menu(items: &[Item], does: &mut Vec<Does>) -> HMENU {
    let escape = |s: &str| s.replace('&', "&&");
    // SAFETY: as the function says.
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return menu;
        }
        for item in items {
            match item {
                Item::Submenu { label, state, items } => {
                    let sub = build_menu(items, does);
                    // A tab puts the state at the right of the line.
                    let text = wide(format!("{}\t{}", escape(label), escape(state)));
                    AppendMenuW(menu, MF_STRING | MF_POPUP, sub as usize, text.as_ptr());
                }
                Item::Choice { label, does: d, checked, default } => {
                    does.push(d.clone());
                    let id = does.len();
                    let flags = MF_STRING | if *checked == Some(true) { MF_CHECKED } else { 0 };
                    AppendMenuW(menu, flags, id, wide(escape(label)).as_ptr());
                    if *default {
                        SetMenuDefaultItem(menu, id as u32, 0);
                    }
                }
                Item::Text(t) => {
                    AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, wide(escape(t)).as_ptr());
                }
                Item::Separator => {
                    AppendMenuW(menu, MF_SEPARATOR, 0, null());
                }
            }
        }
        menu
    }
}

impl Tray {
    fn data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: ICON_ID,
            ..Default::default()
        }
    }

    /// The size Windows draws the icon at, by the clock (`big`: in a
    /// notification).
    fn icon_size(&self, big: bool) -> i32 {
        // SAFETY: the tray's own window.
        unsafe {
            let dpi = match GetDpiForWindow(self.hwnd) {
                0 => GetDpiForSystem(),
                d => d,
            };
            let s = GetSystemMetricsForDpi(if big { SM_CXICON } else { SM_CXSMICON }, dpi);
            if s > 0 {
                s.min(256)
            } else if big {
                32
            } else {
                16
            }
        }
    }

    fn icon(&mut self, state: Icon, size: i32) -> HICON {
        *self.icons.entry((state, size)).or_insert_with(|| make_icon(&icon::tray(size as u32, state)))
    }

    /// Adds the icon by the clock.
    fn add_icon(&mut self) -> Result<(), String> {
        let size = self.icon_size(false);
        let mut n = self.data();
        n.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        n.uCallbackMessage = WM_TRAY;
        n.hIcon = self.icon(self.view.icon, size);
        fill(&mut n.szTip, &self.view.tooltip);
        // SAFETY: a filled structure of the size it says.
        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &n) } != 0
            // Added already, though the call said otherwise (Explorer was
            // slow to answer)?
            || unsafe { Shell_NotifyIconW(NIM_MODIFY, &n) } != 0;
        if !ok {
            return Err(format!("cannot add the icon by the clock: {}", last_error()));
        }
        n.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        // SAFETY: as above.
        unsafe { Shell_NotifyIconW(NIM_SETVERSION, &n) };
        self.added = true;
        Ok(())
    }

    /// Shows the icon and text of `self.view`.
    fn update_icon(&mut self) {
        if !self.added {
            return;
        }
        let size = self.icon_size(false);
        let mut n = self.data();
        n.uFlags = NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        n.hIcon = self.icon(self.view.icon, size);
        fill(&mut n.szTip, &self.view.tooltip);
        // SAFETY: as in add_icon.
        if unsafe { Shell_NotifyIconW(NIM_MODIFY, &n) } == 0 {
            // Gone with Explorer: the next check adds it again.
            self.added = false;
        }
    }

    fn remove_icon(&mut self) {
        if self.added {
            let n = self.data();
            // SAFETY: as in add_icon.
            unsafe { Shell_NotifyIconW(NIM_DELETE, &n) };
            self.added = false;
        }
    }

    fn queue(&mut self, n: Notice, asked: bool) {
        self.notices.push_back((n, asked));
        if !self.noticed {
            self.next_notice();
        }
    }

    /// Shows the next notification, if any, and waits a few seconds before
    /// the one after.
    fn next_notice(&mut self) {
        // SAFETY: the tray's own window and timer.
        unsafe { KillTimer(self.hwnd, TIMER_NOTICE) };
        self.noticed = false;
        if !self.added {
            return;
        }
        let Some((n, asked)) = self.notices.pop_front() else { return };
        let size = self.icon_size(true);
        let mut d = self.data();
        // The tip again, with NIF_SHOWTIP: a change without it can leave the
        // icon with no tooltip.
        d.uFlags = NIF_INFO | NIF_TIP | NIF_SHOWTIP;
        fill(&mut d.szTip, &self.view.tooltip);
        fill(&mut d.szInfoTitle, &n.title);
        fill(&mut d.szInfo, &n.body);
        d.hBalloonIcon = self.icon(n.icon, size);
        d.dwInfoFlags = NIIF_USER
            | NIIF_LARGE_ICON
            | if asked { 0 } else { NIIF_RESPECT_QUIET_TIME }
            | if n.warns() { 0 } else { NIIF_NOSOUND };
        // SAFETY: as in add_icon.
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &d) };
        self.noticed = true;
        // SAFETY: the tray's own window.
        unsafe { SetTimer(self.hwnd, TIMER_NOTICE, NOTICE_GAP_MS, None) };
    }

    /// Takes what the threads have told.
    fn news(&mut self) {
        let mut changed = false;
        while let Ok(e) = self.events.try_recv() {
            match e {
                Event::Looked { drives, view, notices, news } => {
                    // The window may have changed them.
                    self.settings = Settings { welcomed: true, ..Settings::load() };
                    changed |= view.icon != self.view.icon || view.tooltip != self.view.tooltip;
                    self.view = view;
                    self.drives = drives;
                    if self.settings.notify {
                        for n in notices {
                            self.queue(n, false);
                        }
                    }
                    for n in news {
                        self.queue(n, false);
                    }
                }
                Event::Done { name, title, mount, result } => {
                    self.busy.remove(&name);
                    let n = match result {
                        Ok(text) => Notice {
                            title: format!("{title} is {}", if mount { "mounted" } else { "unmounted" }),
                            body: sentence(&text),
                            icon: Icon::Well,
                        },
                        Err(e) => Notice {
                            title: format!("{title} did not {}", if mount { "mount" } else { "unmount" }),
                            body: sentence(&e),
                            icon: Icon::Problem,
                        },
                    };
                    self.queue(n, true);
                    self.look_now();
                }
            }
        }
        if changed {
            self.update_icon();
        }
    }

    fn look_now(&self) {
        let _ = self.look.send(());
    }

    fn menu(&self) -> Vec<Item> {
        tray::menu(&self.view, self.settings, starts_at_sign_in(), &self.busy)
    }

    fn act(&mut self, d: Does) {
        let failed = match d {
            Does::Open(at) => open_place(&at).err(),
            Does::Mount(name) => self.change(name, true).err(),
            Does::Unmount(name) => self.change(name, false).err(),
            Does::Window => self.open_window().err(),
            Does::Notify(on) => {
                self.settings.notify = on;
                self.settings.save().err()
            }
            Does::StartAtSignIn(on) => set_start_at_sign_in(on.then_some(self.exe.as_path())).err(),
            Does::Quit => {
                PostTo(self.hwnd).post(WM_CLOSE);
                None
            }
        };
        if let Some(e) = failed {
            self.queue(
                Notice { title: "$disk could not do that".into(), body: sentence(&e), icon: Icon::Problem },
                true,
            );
        }
    }

    /// Mounts or unmounts a drive on a thread of its own (it may ask for
    /// administrator permission); the result comes back as news.
    fn change(&mut self, name: String, mount: bool) -> Result<(), String> {
        let d = self.drives.iter().find(|d| d.name == name).cloned().ok_or(format!("there is no drive {name} now"))?;
        let title = self.view.drives.iter().find(|x| x.name == name).map_or_else(|| name.clone(), |x| x.title.clone());
        self.busy.insert(name.clone(), if mount { "Mounting\u{2026}" } else { "Unmounting\u{2026}" }.into());
        let (backend, tell, window) = (self.backend.clone(), self.tell.clone(), PostTo(self.hwnd));
        std::thread::spawn(move || {
            let result = if mount { backend.mount(&d) } else { backend.unmount(&d) };
            let _ = tell.send(Event::Done { name, title, mount, result });
            window.post(WM_NEWS);
        });
        Ok(())
    }

    /// Brings the open window forward, or opens it.
    fn open_window(&self) -> Result<(), String> {
        if let Some(w) = find_window(self.demo) {
            bring_forward(w);
            return Ok(());
        }
        // The new window may come forward: the person just clicked here.
        // SAFETY: no pointers.
        unsafe { AllowSetForegroundWindow(ASFW_ANY) };
        let mut cmd = Command::new(&self.exe);
        if self.demo {
            cmd.arg("--demo");
        }
        cmd.creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("cannot open {}: {e}", self.exe.display()))
    }

    /// Once a minute: adds the icon if it is missing, and looks at the
    /// program file. An update puts a new one in its place: the new tray
    /// starts and closes this one. A program file gone for two checks in a
    /// row means cachedisk was uninstalled: the tray closes.
    fn check(&mut self) {
        if !self.added && self.add_icon().is_ok() && !self.noticed {
            self.next_notice();
        }
        let now = file_id(&self.exe);
        if now == self.exe_id {
            self.exe_change = None;
            return;
        }
        if self.exe_change != Some(now) {
            // Seen once: an update may be half way.
            self.exe_change = Some(now);
            return;
        }
        self.exe_change = None;
        if now.is_some() {
            let mut cmd = Command::new(&self.exe);
            cmd.args(["--tray", "--restart"]);
            if self.demo {
                cmd.arg("--demo");
            }
            if cmd.creation_flags(CREATE_NO_WINDOW).spawn().is_ok() {
                // Not again while the new one closes this one.
                self.exe_id = now;
            }
        } else {
            if reg_text(RUN_KEY, RUN_VALUE).is_some_and(|c| c.eq_ignore_ascii_case(&run_command(&self.exe))) {
                let _ = set_start_at_sign_in(None);
            }
            PostTo(self.hwnd).post(WM_CLOSE);
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.remove_icon();
        for (_, i) in self.icons.drain() {
            // SAFETY: icons this tray made.
            unsafe { DestroyIcon(i) };
        }
    }
}

/// `text` as a sentence: a capital first, a full stop at the end.
fn sentence(text: &str) -> String {
    let t = text.trim().trim_end_matches('.');
    let mut c = t.chars();
    match c.next() {
        Some(f) => format!("{}{}.", f.to_uppercase(), c.as_str()),
        None => String::new(),
    }
}

/// Opens a place (`G:\`) in File Explorer.
fn open_place(at: &str) -> Result<(), String> {
    let (verb, file) = (wide("open"), wide(at));
    // SAFETY: NUL-terminated strings; File Explorer may come forward.
    let r = unsafe {
        AllowSetForegroundWindow(ASFW_ANY);
        ShellExecuteW(null_mut(), verb.as_ptr(), file.as_ptr(), null(), null(), SW_SHOWNORMAL)
    };
    // Above 32 is success.
    if r as usize > 32 {
        Ok(())
    } else {
        Err(format!("cannot open {at}: {}", last_error()))
    }
}

/// The looking thread: the status files every 5 s, the drive list every
/// minute, when a drive's state changes, and when asked.
fn look_at_drives(backend: Arc<dyn Backend>, tell: Sender<Event>, asked: Receiver<()>, window: PostTo) {
    let mut drives: Vec<DriveInfo> = Vec::new();
    let mut error = None;
    let mut watch = Watch::default();
    let mut listed: Option<Instant> = None;
    loop {
        if listed.is_some_and(|t| t.elapsed() < LIST_EVERY) {
            let mut changed = false;
            for d in drives.iter_mut() {
                let Some(path) = d.status_path.clone() else { continue };
                if let Ok(st) = backend.status(&path) {
                    changed |= d.status.as_ref().is_none_or(|old| old.state != st.state);
                    d.status = Some(st);
                }
            }
            if changed {
                listed = None;
            }
        }
        if listed.is_none_or(|t| t.elapsed() >= LIST_EVERY) {
            match backend.drives() {
                Ok(d) => {
                    drives = d;
                    error = None;
                }
                Err(e) => error = Some(e),
            }
            listed = Some(Instant::now());
        }
        let now = backend.now();
        let (view, notices, news) = match &error {
            Some(e) => (tray::error_view(e), Vec::new(), Vec::new()),
            None => (tray::tray_view(&drives, now), watch.look(&drives, now), watch.prefetched(&drives, now)),
        };
        if tell.send(Event::Looked { drives: drives.clone(), view, notices, news }).is_err() {
            return;
        }
        window.post(WM_NEWS);
        match asked.recv_timeout(LOOK_EVERY) {
            Ok(()) => {
                while asked.try_recv().is_ok() {}
                listed = None;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// `--tray --smoke-test`: the icon added, one look at the drives, the menu
/// made, every icon drawn, the icon taken away. A runner with no taskbar
/// cannot add the icon: that is said, and is no failure.
fn smoke_test(t: &mut Tray) -> Result<(), String> {
    match t.add_icon() {
        Ok(()) => println!("cachedisk-app: tray: icon added ({} px)", t.icon_size(false)),
        // SAFETY: no arguments.
        Err(e) => println!("cachedisk-app: tray: no notification area here ({e}; error {})", unsafe { GetLastError() }),
    }
    let now = t.backend.now();
    match t.backend.drives() {
        Ok(d) => {
            t.view = tray::tray_view(&d, now);
            t.drives = d;
        }
        Err(e) => t.view = tray::error_view(&e),
    }
    t.update_icon();
    for line in tray::model_text(&t.view).lines() {
        println!("cachedisk-app: tray: {line}");
    }
    let items = t.menu();
    let mut does = Vec::new();
    // SAFETY: a menu made and destroyed here.
    unsafe {
        let menu = build_menu(&items, &mut does);
        if menu.is_null() {
            return Err(format!("cannot make the tray's menu: {}", last_error()));
        }
        DestroyMenu(menu);
    }
    println!("cachedisk-app: tray: menu with {} lines to choose:", does.len());
    match follow_system_theme() {
        Some(theme) => println!("cachedisk-app: tray: menus follow the system's theme ({theme:?} now)"),
        None => println!("cachedisk-app: tray: menus stay light (Windows build {:?})", windows_build()),
    }
    for line in tray::menu_text(&items).lines() {
        println!("cachedisk-app: tray:   {line}");
    }
    for state in [Icon::Off, Icon::Well, Icon::Sending, Icon::Waiting, Icon::Problem] {
        for big in [false, true] {
            let size = t.icon_size(big);
            if t.icon(state, size).is_null() {
                return Err(format!("cannot make the {} icon at {size} px: {}", state.word(), last_error()));
            }
        }
    }
    println!("cachedisk-app: tray: icons drawn for each state, {} and {} px", t.icon_size(false), t.icon_size(true));
    if t.added {
        t.remove_icon();
        println!("cachedisk-app: tray: icon removed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_menu_follows_the_system_theme() {
        assert_eq!(menu_theme(Some(0), false), MenuTheme::Dark);
        assert_eq!(menu_theme(Some(1), false), MenuTheme::System);
        // Not set: Windows' default, light.
        assert_eq!(menu_theme(None, false), MenuTheme::System);
        // A contrast theme draws menus its own way.
        assert_eq!(menu_theme(Some(0), true), MenuTheme::System);
        // Every Windows cachedisk runs on in CI can draw dark menus.
        assert!(windows_build().is_some_and(|b| b >= 18362), "{:?}", windows_build());
        assert!(uxtheme().is_some());
        assert!(follow_system_theme().is_some());
    }

    /// A key of this account's registry for the test alone.
    const KEY: &str = r"Software\cachedisk-test";

    #[test]
    fn registry_values_are_written_read_and_deleted() {
        let (run, approved) = (format!(r"{KEY}\Run"), format!(r"{KEY}\Approved"));
        let value = format!("v{}", std::process::id());
        assert!(!starts(&run, &approved, &value));
        reg_set_text(&run, &value, r#""C:\Program Files\cachedisk\cachedisk-app.exe" --tray"#).unwrap();
        assert_eq!(reg_text(&run, &value).as_deref(), Some(r#""C:\Program Files\cachedisk\cachedisk-app.exe" --tray"#));
        assert!(starts(&run, &approved, &value));
        // Turned off under Startup apps: 3, then when (a FILETIME).
        let off = [3u8, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8];
        let (k, v) = (wide(&approved), wide(&value));
        // SAFETY: NUL-terminated strings; the data's length in bytes.
        let e = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                k.as_ptr(),
                v.as_ptr(),
                windows_sys::Win32::System::Registry::REG_BINARY,
                off.as_ptr().cast(),
                off.len() as u32,
            )
        };
        assert_eq!(e, 0);
        assert_eq!(reg_binary(&approved, &value).as_deref(), Some(&off[..]));
        assert!(!starts(&run, &approved, &value));
        reg_delete(&approved, &value).unwrap();
        assert!(starts(&run, &approved, &value));
        reg_delete(&run, &value).unwrap();
        assert!(!starts(&run, &approved, &value));
        // Deleting what is not there is fine.
        reg_delete(&run, &value).unwrap();
        let k = wide(KEY);
        // SAFETY: a NUL-terminated key name.
        unsafe { windows_sys::Win32::System::Registry::RegDeleteTreeW(HKEY_CURRENT_USER, k.as_ptr()) };
    }

    #[test]
    fn nasdisk_s_sign_in_entry_moves_once_its_program_is_gone() {
        assert_eq!(
            command_program(r#""C:\Program Files\nasdisk\nasdisk-app.exe" --tray"#),
            r"C:\Program Files\nasdisk\nasdisk-app.exe"
        );
        assert_eq!(command_program(r"C:\apps\nasdisk-app.exe --tray"), r"C:\apps\nasdisk-app.exe");
        // A key of its own: the test above deletes its key when it ends.
        let base = format!(r"Software\cachedisk-test-move-{}", std::process::id());
        let (run, approved) = (format!(r"{base}\Run"), format!(r"{base}\Approved"));
        let app = std::env::current_exe().unwrap();
        let gone = std::env::temp_dir().join("cachedisk-test-no-such-folder").join("nasdisk-app.exe");
        // nasdisk is still installed: nothing moves.
        reg_set_text(&run, "old", &run_command(&app)).unwrap();
        move_run_value(&run, &approved, "old", "new", &app).unwrap();
        assert!(reg_text(&run, "old").is_some() && reg_text(&run, "new").is_none());
        // Its program is gone: the app's tray starts at sign-in instead.
        reg_set_text(&run, "old", &run_command(&gone)).unwrap();
        move_run_value(&run, &approved, "old", "new", &app).unwrap();
        assert_eq!(reg_text(&run, "old"), None);
        assert_eq!(reg_text(&run, "new"), Some(run_command(&app)));
        // Turned off under Startup apps: it goes, and nothing starts instead.
        reg_delete(&run, "new").unwrap();
        reg_set_text(&run, "old", &run_command(&gone)).unwrap();
        let off = [3u8, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8];
        let (k, v) = (wide(&approved), wide("old"));
        // SAFETY: NUL-terminated strings; the data's length in bytes.
        let e = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                k.as_ptr(),
                v.as_ptr(),
                windows_sys::Win32::System::Registry::REG_BINARY,
                off.as_ptr().cast(),
                off.len() as u32,
            )
        };
        assert_eq!(e, 0);
        move_run_value(&run, &approved, "old", "new", &app).unwrap();
        assert_eq!(reg_text(&run, "old"), None);
        assert_eq!(reg_text(&run, "new"), None);
        assert_eq!(reg_binary(&approved, "old"), None);
        let k = wide(&base);
        // SAFETY: a NUL-terminated key name.
        unsafe { windows_sys::Win32::System::Registry::RegDeleteTreeW(HKEY_CURRENT_USER, k.as_ptr()) };
    }

    #[test]
    fn icons_are_made_at_each_size() {
        for size in [16, 20, 24, 32, 40, 48, 64, 256] {
            let i = make_icon(&icon::tray(size, Icon::Sending));
            assert!(!i.is_null(), "{size}: {}", last_error());
            // SAFETY: the icon just made.
            unsafe { DestroyIcon(i) };
        }
    }

    #[test]
    fn a_program_file_is_known_by_its_identity() {
        let exe = std::env::current_exe().unwrap();
        let a = file_id(&exe).unwrap();
        assert_eq!(file_id(&exe), Some(a));
        let copy = std::env::temp_dir().join(format!("cachedisk-file-id-{}.bin", std::process::id()));
        std::fs::copy(&exe, &copy).unwrap();
        let b = file_id(&copy).unwrap();
        assert_ne!(a, b, "a copy is another file");
        std::fs::remove_file(&copy).unwrap();
        assert_eq!(file_id(&copy), None);
    }

    #[test]
    fn results_read_as_sentences() {
        assert_eq!(sentence("games is mounted at G:\\"), "Games is mounted at G:\\.");
        assert_eq!(sentence("the drive is in use."), "The drive is in use.");
        assert_eq!(sentence(""), "");
    }
}
