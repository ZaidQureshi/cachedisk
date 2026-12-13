//! The control channel on Windows: the named pipe
//! `\\.\pipe\cachedisk-control-NAME`.
//!
//! - The serve creates the pipe's first instance with
//!   `FILE_FLAG_FIRST_PIPE_INSTANCE`, so it fails rather than share a name
//!   another program took first, and refuses clients on other computers.
//! - The pipe's DACL gives authenticated users only what a client needs
//!   (read and write data, read attributes, synchronize), not the right to
//!   create instances of it; SYSTEM and administrators get full control.
//! - Each client is then checked on its own: once it has sent its first
//!   line, the serve takes its identity (clients connect at identification
//!   level, so the serve can check but not act as them) and asks Windows
//!   whether that identity may start the drive's service, as
//!   administrators, and accounts given that right on the service, may.
//!   Without a service, only administrators may.

use super::{serve_conn, Client, Shared, FIRST_LINE_WAIT, MAX_CONNECTIONS};
use crate::config::Config;
use iscsi_target::{info, warn};
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::ptr::{null, null_mut};
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

type Handle = *mut c_void;

const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
const PIPE_ACCESS_DUPLEX: u32 = 3;
const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
const PIPE_REJECT_REMOTE_CLIENTS: u32 = 8;
/// Instances at once: the connections served, and a few waiting.
const INSTANCES: u32 = MAX_CONNECTIONS as u32 + 4;
const ERROR_PIPE_CONNECTED: i32 = 535;
const ERROR_PIPE_BUSY: i32 = 231;
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_FILE_NOT_FOUND: i32 = 2;
const SDDL_REVISION_1: u32 = 1;
const TOKEN_QUERY: u32 = 8;
const READ_CONTROL: u32 = 0x0002_0000;
const SC_MANAGER_CONNECT: u32 = 1;
const OWNER_SECURITY_INFORMATION: u32 = 1;
const GROUP_SECURITY_INFORMATION: u32 = 2;
const DACL_SECURITY_INFORMATION: u32 = 4;
const SERVICE_START: u32 = 0x10;
/// What a client opens the pipe with: read and write data, read
/// attributes, synchronize.
const CLIENT_ACCESS: u32 = 0x0010_0083;
const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;

/// The pipe's DACL: full control for SYSTEM and administrators, a
/// client's rights (see [`CLIENT_ACCESS`]) for authenticated users.
const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x00100083;;;AU)";
/// Who may use the channel when the drive has no service: SYSTEM and
/// administrators.
const NO_SERVICE_SDDL: &str = "O:SYG:SYD:(A;;0x10;;;SY)(A;;0x10;;;BA)";

#[repr(C)]
struct SecurityAttributes {
    length: u32,
    descriptor: *mut c_void,
    inherit: i32,
}

#[repr(C)]
struct GenericMapping {
    read: u32,
    write: u32,
    execute: u32,
    all: u32,
}

/// The generic rights of service objects (winsvc.h).
const SERVICE_MAPPING: GenericMapping = GenericMapping {
    read: READ_CONTROL | 0x1 | 0x4 | 0x8 | 0x80,
    write: READ_CONTROL | 0x2,
    execute: READ_CONTROL | 0x10 | 0x20 | 0x40 | 0x100,
    all: 0x000F_01FF,
};

#[repr(C)]
struct FindData {
    attributes: u32,
    times: [u32; 6],
    size_high: u32,
    size_low: u32,
    reserved: [u32; 2],
    name: [u16; 260],
    alternate: [u16; 14],
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateNamedPipeW(
        name: *const u16,
        open_mode: u32,
        pipe_mode: u32,
        max_instances: u32,
        out_size: u32,
        in_size: u32,
        timeout: u32,
        sa: *const SecurityAttributes,
    ) -> Handle;
    fn ConnectNamedPipe(h: Handle, overlapped: *mut c_void) -> i32;
    fn ReadFile(h: Handle, buf: *mut u8, len: u32, read: *mut u32, overlapped: *mut c_void) -> i32;
    fn WriteFile(h: Handle, buf: *const u8, len: u32, written: *mut u32, overlapped: *mut c_void) -> i32;
    fn PeekNamedPipe(
        h: Handle,
        buf: *mut c_void,
        len: u32,
        read: *mut u32,
        available: *mut u32,
        left_in_message: *mut u32,
    ) -> i32;
    fn CloseHandle(h: Handle) -> i32;
    fn GetCurrentThread() -> Handle;
    fn LocalFree(p: *mut c_void) -> *mut c_void;
    fn WaitNamedPipeW(name: *const u16, timeout: u32) -> i32;
    fn FindFirstFileW(pattern: *const u16, data: *mut FindData) -> Handle;
    fn FindNextFileW(h: Handle, data: *mut FindData) -> i32;
    fn FindClose(h: Handle) -> i32;
}

#[link(name = "advapi32")]
extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        sddl: *const u16,
        revision: u32,
        sd: *mut *mut c_void,
        size: *mut u32,
    ) -> i32;
    fn ImpersonateNamedPipeClient(h: Handle) -> i32;
    fn RevertToSelf() -> i32;
    fn OpenThreadToken(thread: Handle, access: u32, open_as_self: i32, token: *mut Handle) -> i32;
    fn AccessCheck(
        sd: *const c_void,
        token: Handle,
        desired: u32,
        mapping: *const GenericMapping,
        privileges: *mut c_void,
        privileges_len: *mut u32,
        granted: *mut u32,
        status: *mut i32,
    ) -> i32;
    fn OpenSCManagerW(machine: *const u16, database: *const u16, access: u32) -> Handle;
    fn OpenServiceW(scm: Handle, name: *const u16, access: u32) -> Handle;
    fn QueryServiceObjectSecurity(svc: Handle, info: u32, sd: *mut c_void, size: u32, needed: *mut u32) -> i32;
    fn CloseServiceHandle(h: Handle) -> i32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub(crate) fn channel_name(cfg: &Config) -> String {
    pipe_name(&cfg.name)
}

fn pipe_name(name: &str) -> String {
    format!(r"\\.\pipe\cachedisk-control-{name}")
}

/// A security descriptor from SDDL, freed on drop.
struct Sd(*mut c_void);

impl Sd {
    fn from_sddl(sddl: &str) -> io::Result<Sd> {
        let w = wide(sddl);
        let mut sd = null_mut();
        // SAFETY: valid string; the descriptor is freed with LocalFree.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(w.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut())
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Sd(sd))
    }
}

impl Drop for Sd {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe { LocalFree(self.0) };
    }
}

/// An owned handle.
struct Owned(Handle);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle is owned and closed only here.
        unsafe { CloseHandle(self.0) };
    }
}

struct Service(Handle);

impl Drop for Service {
    fn drop(&mut self) {
        // SAFETY: the handle is owned and closed only here.
        unsafe { CloseServiceHandle(self.0) };
    }
}

/// The security descriptor of the drive's service (owner, group and
/// DACL), read anew for every client so that a right given on the service
/// takes effect at once; `None` if there is no such service.
fn service_sd(service: &str) -> io::Result<Option<Vec<u8>>> {
    // SAFETY: plain calls; the handles are closed by their guards.
    let scm = unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT) };
    if scm.is_null() {
        return Err(io::Error::last_os_error());
    }
    let scm = Service(scm);
    let name = wide(service);
    // SAFETY: as above.
    let svc = unsafe { OpenServiceW(scm.0, name.as_ptr(), READ_CONTROL) };
    if svc.is_null() {
        let e = io::Error::last_os_error();
        // ERROR_SERVICE_DOES_NOT_EXIST.
        if e.raw_os_error() == Some(1060) {
            return Ok(None);
        }
        return Err(e);
    }
    let svc = Service(svc);
    let info = OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut buf = vec![0u8; 1024];
    loop {
        let mut needed = 0u32;
        // SAFETY: the buffer's length is passed.
        let ok =
            unsafe { QueryServiceObjectSecurity(svc.0, info, buf.as_mut_ptr().cast(), buf.len() as u32, &mut needed) };
        if ok != 0 {
            return Ok(Some(buf));
        }
        let e = io::Error::last_os_error();
        // ERROR_INSUFFICIENT_BUFFER.
        if e.raw_os_error() == Some(122) && needed as usize > buf.len() && needed < 1 << 20 {
            buf.resize(needed as usize, 0);
            continue;
        }
        return Err(e);
    }
}

/// The client's token at identification level, taken while the thread
/// impersonates it.
fn client_token(pipe: Handle) -> io::Result<Owned> {
    // SAFETY: the pipe is connected and the client has sent data.
    if unsafe { ImpersonateNamedPipeClient(pipe) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut tok = null_mut();
    // SAFETY: opens this thread's token; as self, since an identification
    // level token cannot open objects.
    let ok = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut tok) };
    let err = io::Error::last_os_error();
    // SAFETY: ends the impersonation. Going on as the client is never
    // acceptable.
    if unsafe { RevertToSelf() } == 0 {
        std::process::abort();
    }
    if ok == 0 {
        return Err(err);
    }
    Ok(Owned(tok))
}

/// Whether `token` has `SERVICE_START` under `sd`.
fn may_start(sd: *const c_void, token: &Owned) -> io::Result<bool> {
    let mut privileges = [0u8; 256];
    let mut len = privileges.len() as u32;
    let (mut granted, mut status) = (0u32, 0i32);
    // SAFETY: the buffers are valid for the lengths passed.
    let ok = unsafe {
        AccessCheck(
            sd,
            token.0,
            SERVICE_START,
            &SERVICE_MAPPING,
            privileges.as_mut_ptr().cast(),
            &mut len,
            &mut granted,
            &mut status,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(status != 0)
}

/// Decides whether the client on `pipe` may use the channel.
fn authorize(pipe: Handle, service: &str) -> Result<(), String> {
    let token = client_token(pipe).map_err(|e| format!("cannot tell who you are: {e}"))?;
    let allowed = match service_sd(service) {
        Ok(Some(sd)) => may_start(sd.as_ptr().cast(), &token),
        Ok(None) => Sd::from_sddl(NO_SERVICE_SDDL).and_then(|sd| may_start(sd.0, &token)),
        Err(e) => return Err(format!("cannot read the rights on the service {service}: {e}")),
    };
    match allowed {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!(
            "only administrators, and accounts allowed to start the drive's service {service}, may use its control \
             channel; run this from an elevated prompt"
        )),
        Err(e) => Err(format!("cannot check your rights: {e}")),
    }
}

/// One server end of the pipe, connected to a client.
struct Pipe {
    h: Handle,
    /// Until the client has sent its first line: when reads give up.
    deadline: Option<Instant>,
}

// SAFETY: a pipe handle may be used from any thread; this one is used by
// one at a time.
unsafe impl Send for Pipe {}

impl Pipe {
    fn new(h: Handle) -> Pipe {
        Pipe { h, deadline: None }
    }

    /// Waits until the client has sent something or the deadline passed
    /// (a synchronous read of a pipe cannot time out by itself).
    fn wait_for_data(&self, deadline: Instant) -> io::Result<()> {
        loop {
            let mut available = 0u32;
            // SAFETY: only the count is asked for.
            let ok = unsafe { PeekNamedPipe(self.h, null_mut(), 0, null_mut(), &mut available, null_mut()) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            if available > 0 {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "the client sent nothing"));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Read for Pipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(d) = self.deadline {
            self.wait_for_data(d)?;
        }
        let mut n = 0u32;
        let len = buf.len().min(1 << 20) as u32;
        // SAFETY: the buffer is valid for `len` bytes; synchronous handle.
        if unsafe { ReadFile(self.h, buf.as_mut_ptr(), len, &mut n, null_mut()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n as usize)
    }
}

impl Write for Pipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut n = 0u32;
        let len = buf.len().min(1 << 20) as u32;
        // SAFETY: as above.
        if unsafe { WriteFile(self.h, buf.as_ptr(), len, &mut n, null_mut()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        // Closing (rather than disconnecting) the server end leaves what
        // was written readable: the client gets the last answer, then
        // ERROR_BROKEN_PIPE. No FlushFileBuffers: it would wait for as long
        // as a client chose not to read.
        // SAFETY: the handle is owned and closed only here.
        unsafe { CloseHandle(self.h) };
    }
}

/// The pipe's name and DACL, for creating its instances.
struct Instances {
    name: Vec<u16>,
    sd: Sd,
}

// SAFETY: the descriptor is only read after creation.
unsafe impl Send for Instances {}

impl Instances {
    fn create(&self, first: bool) -> io::Result<Handle> {
        let sa = SecurityAttributes {
            length: std::mem::size_of::<SecurityAttributes>() as u32,
            descriptor: self.sd.0,
            inherit: 0,
        };
        let mode = PIPE_ACCESS_DUPLEX | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
        // SAFETY: valid name and attributes for the call.
        let h = unsafe {
            CreateNamedPipeW(
                self.name.as_ptr(),
                mode,
                PIPE_REJECT_REMOTE_CLIENTS,
                INSTANCES,
                64 << 10,
                64 << 10,
                0,
                &sa,
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(h)
    }
}

pub(crate) struct Listener {
    name: String,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    pub(crate) fn start(cfg: &Config, shared: Arc<Shared>) -> Result<Listener, String> {
        let name = pipe_name(&cfg.name);
        let sd = Sd::from_sddl(PIPE_SDDL).map_err(|e| format!("cannot make the control pipe's DACL: {e}"))?;
        let inst = Instances { name: wide(&name), sd };
        let first = inst.create(true).map_err(|e| {
            if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) {
                format!("the pipe {name} exists already: is another serve of this drive running?")
            } else {
                format!("cannot create the pipe {name}: {e}")
            }
        })?;
        let service = crate::service::service_name(cfg);
        let first = Pipe::new(first);
        let thread = std::thread::Builder::new()
            .name("cachedisk-control".into())
            .spawn(move || listen(inst, first, shared, service))
            .map_err(|e| format!("cannot start the control thread: {e}"))?;
        Ok(Listener { name, thread: Some(thread) })
    }

    pub(crate) fn describe(&self) -> String {
        self.name.clone()
    }

    /// Stops listening (the caller set the stop flag).
    pub(crate) fn stop(mut self) {
        let Some(t) = self.thread.take() else { return };
        // Wakes the listening thread with connections of our own, until it
        // has seen the flag (an instance may be in the making).
        for _ in 0..100 {
            if t.is_finished() {
                let _ = t.join();
                return;
            }
            let _ = OpenOptions::new().access_mode(CLIENT_ACCESS).open(&self.name);
            std::thread::sleep(Duration::from_millis(20));
        }
        warn!("control channel: the listening thread did not stop; leaving it");
    }
}

fn listen(inst: Instances, first: Pipe, shared: Arc<Shared>, service: String) {
    let mut next = Some(first);
    loop {
        let pipe = match next.take() {
            Some(p) => p,
            None => match inst.create(false) {
                Ok(h) => Pipe::new(h),
                Err(e) => {
                    if shared.stop.load(SeqCst) {
                        return;
                    }
                    // Every instance is taken: wait for one to close.
                    if e.raw_os_error() != Some(ERROR_PIPE_BUSY) {
                        warn!("control channel: cannot create another pipe instance: {e}");
                    }
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                }
            },
        };
        // SAFETY: a fresh instance, waited on synchronously.
        let ok = unsafe { ConnectNamedPipe(pipe.h, null_mut()) } != 0
            || io::Error::last_os_error().raw_os_error() == Some(ERROR_PIPE_CONNECTED);
        if shared.stop.load(SeqCst) {
            return;
        }
        if !ok {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        let (sh, svc) = (shared.clone(), service.clone());
        let mut pipe = pipe;
        pipe.deadline = Some(Instant::now() + FIRST_LINE_WAIT);
        let spawned = std::thread::Builder::new().name("cachedisk-control-conn".into()).spawn(move || {
            let r = serve_conn(&sh, &mut pipe, |p| {
                // A client may wait between requests as long as it likes.
                p.deadline = None;
                let r = authorize(p.h, &svc);
                if let Err(why) = &r {
                    info!("control channel: refused a client: {why}");
                }
                r
            });
            if let Err(e) = r {
                info!("control channel: a connection ended with an error: {e}");
            }
        });
        if spawned.is_err() {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// Opens the client end of a pipe, at identification level, waiting a
/// while for a free instance when all are busy.
fn open_pipe(channel: &str) -> io::Result<std::fs::File> {
    let mut tries = 0;
    loop {
        let r = OpenOptions::new()
            .access_mode(CLIENT_ACCESS)
            .security_qos_flags(SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION)
            .open(channel);
        match r {
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && tries < 5 => {
                tries += 1;
                let w = wide(channel);
                // SAFETY: valid name.
                unsafe { WaitNamedPipeW(w.as_ptr(), 2000) };
            }
            other => return other,
        }
    }
}

/// Connects to a drive's channel (a pipe name).
pub(crate) fn connect(channel: &str) -> Result<Client, String> {
    let f = open_pipe(channel).map_err(|e| {
        if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) {
            format!("the drive is not being served (no pipe {channel})")
        } else {
            format!("cannot connect to {channel}: {e}")
        }
    })?;
    Client::over(Box::new(f))
}

/// The control pipes of the drives being served on this computer.
pub(crate) fn list_channels() -> Vec<String> {
    let pattern = wide(r"\\.\pipe\*");
    // SAFETY: zeroed plain data.
    let mut data: FindData = unsafe { std::mem::zeroed() };
    // SAFETY: valid pattern and output.
    let h = unsafe { FindFirstFileW(pattern.as_ptr(), &mut data) };
    if h == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    let mut out = Vec::new();
    loop {
        let end = data.name.iter().position(|&c| c == 0).unwrap_or(data.name.len());
        let name = String::from_utf16_lossy(&data.name[..end]);
        if name.starts_with("cachedisk-control-") {
            out.push(format!(r"\\.\pipe\{name}"));
        }
        // SAFETY: as above.
        if unsafe { FindNextFileW(h, &mut data) } == 0 {
            break;
        }
    }
    // SAFETY: closes the search.
    unsafe { FindClose(h) };
    out.sort();
    out
}

const _: () = assert!(std::mem::size_of::<FindData>() == 592);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::tests::shared;
    use crate::control::HELLO;
    use std::path::Path;

    fn cfg(name: &str) -> Config {
        Config::parse(&format!("nas_serial = a\ncache_path = x\nname = {name}\n"), Path::new(r"C:\cachedisk\t.conf"))
            .unwrap()
    }

    /// Sends one line on a new connection and returns everything the serve
    /// wrote before it closed the pipe.
    fn raw(ch: &str, line: &str) -> String {
        let mut f = open_pipe(ch).unwrap();
        f.write_all(format!("{line}\n").as_bytes()).unwrap();
        let mut out = String::new();
        let _ = f.read_to_string(&mut out);
        out
    }

    /// The pipe in this process, used as `cachedisk prefetch` uses it. CI
    /// runs elevated, so this process may use it; otherwise it must be
    /// told how to get the right.
    #[test]
    fn the_pipe_serves_clients_under_one_name() {
        let c = cfg(&format!("test-{}", std::process::id()));
        let ch = channel_name(&c);
        let sh = shared();
        let l = Listener::start(&c, sh.clone()).unwrap();
        assert_eq!(l.describe(), ch);
        assert!(list_channels().contains(&ch), "{:?}", list_channels());
        let again = Listener::start(&c, sh.clone()).err().unwrap();
        assert!(again.contains("exists already"), "{again}");
        match connect(&ch) {
            Ok(mut client) => {
                // The greeting names the drive the serve was started for.
                assert!(client.hello.starts_with("ok name=test serial=NASDISKTEST "), "{}", client.hello);
                let a = client.ask_ranges("count", &[(0, 1 << 20)]).unwrap();
                assert!(a.starts_with("ok bytes=1048576 on_ssd=0 "), "{a}");
                assert_eq!(client.ask("keep on").unwrap(), "ok");
                assert!(sh.engine.keep_reads());
                // The last answer arrives before the pipe closes.
                assert_eq!(raw(&ch, "hello there"), "error unknown%20protocol\n");
                let others: Vec<Client> = (1..MAX_CONNECTIONS).map(|_| connect(&ch).unwrap()).collect();
                assert_eq!(raw(&ch, HELLO), "error too%20many%20connections\n");
                drop(others);
                drop(client);
                // The keep hold ends with its connection.
                let t = Instant::now();
                while sh.engine.keep_reads() {
                    assert!(t.elapsed() < Duration::from_secs(5), "the keep hold outlived its connection");
                    std::thread::sleep(Duration::from_millis(10));
                }
                while connect(&ch).is_err() {
                    assert!(t.elapsed() < Duration::from_secs(5), "the closed connections did not free their places");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            Err(e) => {
                eprintln!("not elevated: {e}");
                assert!(e.contains("elevated prompt"), "{e}");
            }
        }
        sh.stop.store(true, SeqCst);
        l.stop();
        let gone = connect(&ch).err().unwrap();
        assert!(gone.contains("not being served"), "{gone}");
    }
}
