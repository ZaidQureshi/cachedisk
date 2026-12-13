//! Runs cachedisk once with administrator rights, which the system asks the
//! person for: UAC on Windows, polkit (pkexec) on Linux, the password
//! dialog on macOS. The app itself never has them.

use std::path::{Path, PathBuf};

/// Runs `program args` as an administrator and waits for it: returns what
/// it printed (on Linux and macOS; Windows does not pass it on). An error
/// says what went wrong, or that the person said no.
pub fn run(program: &Path, args: &[&str]) -> Result<String, String> {
    let program = absolute(program)?;
    imp::run(&program, args)
}

/// Runs `program command named...` as an administrator, as `cachedisk
/// setup` and `cachedisk remove` take a request: sends it the request (over
/// a pipe of the app's on Windows, on standard input elsewhere), passes
/// each step it starts on to `progress`, and returns what its `done:` line
/// says, or its `error:` line as the error. `named` (the drive, and for a
/// setup the NAS volume; for migrate elsewhere than Windows, `--yes`) goes
/// on the command line, which the password prompt shows on Linux.
pub fn run_with_request(
    program: &Path,
    command: &str,
    named: &[&str],
    request: &str,
    progress: &dyn Fn(&str),
) -> Result<String, String> {
    let program = absolute(program)?;
    imp::run_with_request(&program, command, named, request, progress)
}

/// Reads the lines a `setup` or `remove` run sends back: `step: ...` as
/// each step starts, then `done: ...` or `error: ...`; other lines are
/// details.
#[derive(Default)]
pub struct Outcome {
    partial: Vec<u8>,
    result: Option<Result<String, String>>,
    /// The last detail lines, for an error that says too little.
    details: Vec<String>,
}

impl Outcome {
    /// Whether a `done:` or `error:` line has arrived.
    pub fn said(&self) -> bool {
        self.result.is_some()
    }

    /// Takes what arrived, which may end in the middle of a line.
    pub fn take(&mut self, bytes: &[u8], progress: &dyn Fn(&str)) {
        self.partial.extend_from_slice(bytes);
        while let Some(end) = self.partial.iter().position(|&b| b == b'\n' || b == b'\r') {
            let line: Vec<u8> = self.partial.drain(..=end).collect();
            self.line(String::from_utf8_lossy(&line).trim(), progress);
        }
    }

    fn line(&mut self, line: &str, progress: &dyn Fn(&str)) {
        if self.result.is_some() || line.is_empty() {
            return;
        }
        if let Some(step) = line.strip_prefix("step: ") {
            progress(step.trim());
        } else if let Some(done) = line.strip_prefix("done: ") {
            self.result = Some(Ok(done.trim().to_string()));
        } else if let Some(error) = line.strip_prefix("error: ") {
            self.result = Some(Err(error.trim().to_string()));
        } else {
            if self.details.len() == 3 {
                self.details.remove(0);
            }
            self.details.push(line.to_string());
        }
    }

    /// How the run ended, once its output has ended and it exited with
    /// `code`.
    pub fn finish(mut self, code: u32, progress: &dyn Fn(&str)) -> Result<String, String> {
        let rest = std::mem::take(&mut self.partial);
        self.line(String::from_utf8_lossy(&rest).trim(), progress);
        match self.result {
            Some(r) => r,
            None if self.details.iter().any(|d| d.contains("unknown command")) => {
                Err("the cachedisk program on this computer is older than the app: install the new one".into())
            }
            None => {
                let said = self.details.join(" ");
                let said = said.trim_start_matches("cachedisk: ");
                Err(format!(
                    "cachedisk stopped (exit code {code}) without saying how it went{}",
                    if said.is_empty() { String::new() } else { format!(": {said}") }
                ))
            }
        }
    }
}

/// The program's full path: the system's prompt shows it, and pkexec
/// needs it.
fn absolute(program: &Path) -> Result<PathBuf, String> {
    if program.is_absolute() {
        return Ok(program.to_path_buf());
    }
    if program.components().count() > 1 {
        return std::path::absolute(program).map_err(|e| format!("{}: {e}", program.display()));
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|p| p.is_file())
        .ok_or_else(|| format!("cannot find {}: install cachedisk, or put it beside the app", program.display()))
}

/// Setting drives up and removing them from the app: Windows and Linux
/// first.
#[cfg_attr(any(windows, target_os = "linux"), allow(dead_code))]
pub const LATER: &str =
    "setting drives up and removing them from the app comes to macOS later: for now, docs/macos.md shows the commands";

/// One argument for a Windows command line, quoted as CommandLineToArgvW
/// reads it back.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn quote_windows(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut out = String::from('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            c => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// One argument for a shell command line inside AppleScript's `do shell
/// script "..."`: single-quoted for the shell, then escaped for the
/// AppleScript string.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn quote_applescript_shell(arg: &str) -> String {
    let shell = format!("'{}'", arg.replace('\'', r"'\''"));
    shell.replace('\\', r"\\").replace('"', r#"\""#)
}

#[cfg(windows)]
mod imp {
    use super::{quote_windows, Outcome};
    use std::ffi::{c_void, OsStr};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr::{null, null_mut};

    type Handle = *mut c_void;

    /// SHELLEXECUTEINFOW.
    #[repr(C)]
    struct ShellExecuteInfo {
        size: u32,
        mask: u32,
        window: *mut c_void,
        verb: *const u16,
        file: *const u16,
        parameters: *const u16,
        directory: *const u16,
        show: i32,
        instance: *mut c_void,
        id_list: *mut c_void,
        class: *const u16,
        class_key: *mut c_void,
        hot_key: u32,
        icon_or_monitor: *mut c_void,
        process: *mut c_void,
    }

    /// OVERLAPPED.
    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: Handle,
    }

    /// SECURITY_ATTRIBUTES.
    #[repr(C)]
    struct SecurityAttributes {
        length: u32,
        descriptor: *mut c_void,
        inherit: i32,
    }

    const SEE_MASK_NOCLOSEPROCESS: u32 = 0x40;
    const SEE_MASK_NOASYNC: u32 = 0x100;
    const SW_HIDE: i32 = 0;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const ERROR_CANCELLED: i32 = 1223;
    const PIPE_ACCESS_DUPLEX: u32 = 0x3;
    const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x8;
    const ERROR_BROKEN_PIPE: i32 = 109;
    const ERROR_PIPE_CONNECTED: i32 = 535;
    const ERROR_IO_PENDING: i32 = 997;
    const WAIT_OBJECT_0: u32 = 0;
    const SDDL_REVISION_1: u32 = 1;
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 2;
    /// How long cachedisk may take to connect once it runs.
    const CONNECT_MS: u32 = 120_000;
    /// Only SYSTEM and administrators (cachedisk with the rights the person
    /// gave it) may open the pipe: not the person's other programs, which
    /// run without them.
    const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)";

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteExW(info: *mut ShellExecuteInfo) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn WaitForSingleObject(handle: Handle, ms: u32) -> u32;
        fn WaitForMultipleObjects(count: u32, handles: *const Handle, all: i32, ms: u32) -> u32;
        fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
        fn GetProcessId(process: Handle) -> u32;
        fn CloseHandle(handle: Handle) -> i32;
        fn CreateNamedPipeW(
            name: *const u16,
            open_mode: u32,
            pipe_mode: u32,
            instances: u32,
            out_size: u32,
            in_size: u32,
            timeout: u32,
            security: *const SecurityAttributes,
        ) -> Handle;
        fn ConnectNamedPipe(pipe: Handle, overlapped: *mut Overlapped) -> i32;
        fn GetNamedPipeClientProcessId(pipe: Handle, id: *mut u32) -> i32;
        fn CreateEventW(security: *const c_void, manual: i32, initial: i32, name: *const u16) -> Handle;
        fn ReadFile(file: Handle, buf: *mut u8, len: u32, read: *mut u32, overlapped: *mut Overlapped) -> i32;
        fn WriteFile(file: Handle, buf: *const u8, len: u32, written: *mut u32, overlapped: *mut Overlapped) -> i32;
        fn GetOverlappedResult(file: Handle, overlapped: *mut Overlapped, done: *mut u32, wait: i32) -> i32;
        fn CancelIoEx(file: Handle, overlapped: *mut Overlapped) -> i32;
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl: *const u16,
            revision: u32,
            descriptor: *mut *mut c_void,
            size: *mut u32,
        ) -> i32;
    }

    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptGenRandom(algorithm: *mut c_void, buf: *mut u8, len: u32, flags: u32) -> i32;
    }

    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }

    /// A handle closed when dropped.
    struct Owned(Handle);

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: a handle this module opened, closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Starts `program parameters` as an administrator: the system asks the
    /// person first. Returns the process.
    fn launch(program: &Path, parameters: &str) -> Result<Owned, String> {
        let verb = wide(OsStr::new("runas"));
        let file = wide(program.as_os_str());
        let params = wide(OsStr::new(parameters));
        let mut info = ShellExecuteInfo {
            size: size_of::<ShellExecuteInfo>() as u32,
            mask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            window: null_mut(),
            verb: verb.as_ptr(),
            file: file.as_ptr(),
            parameters: params.as_ptr(),
            directory: null(),
            show: SW_HIDE,
            instance: null_mut(),
            id_list: null_mut(),
            class: null(),
            class_key: null_mut(),
            hot_key: 0,
            icon_or_monitor: null_mut(),
            process: null_mut(),
        };
        // SAFETY: the structure is filled in and its strings outlive the
        // call.
        if unsafe { ShellExecuteExW(&mut info) } == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(ERROR_CANCELLED) {
                return Err("Windows did not get permission (the prompt was cancelled)".into());
            }
            return Err(format!("cannot run {}: {e}", program.display()));
        }
        if info.process.is_null() {
            return Err(format!("{} did not start", program.display()));
        }
        Ok(Owned(info.process))
    }

    fn exit_code(process: &Owned) -> u32 {
        let mut code = 1u32;
        // SAFETY: a process handle with the rights ShellExecuteExW gave.
        unsafe {
            WaitForSingleObject(process.0, INFINITE);
            GetExitCodeProcess(process.0, &mut code);
        }
        code
    }

    pub fn run(program: &Path, args: &[&str]) -> Result<String, String> {
        let process = launch(program, &args.iter().map(|a| quote_windows(a)).collect::<Vec<_>>().join(" "))?;
        match exit_code(&process) {
            0 => Ok(String::new()),
            code => Err(format!("cachedisk {} failed (exit code {code})", args.first().copied().unwrap_or(""))),
        }
    }

    /// `cachedisk-` and 32 random hexadecimal digits.
    fn pipe_name() -> Result<String, String> {
        let mut b = [0u8; 16];
        // SAFETY: the buffer's length is passed; no algorithm handle with
        // the system's preferred generator.
        let status =
            unsafe { BCryptGenRandom(null_mut(), b.as_mut_ptr(), b.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
        if status != 0 {
            return Err(format!("cannot get random bytes (status {status:#x})"));
        }
        Ok(format!("cachedisk-{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>()))
    }

    /// The pipe: one instance, local clients only, overlapped.
    fn create_pipe(name: &str) -> Result<Owned, String> {
        let sddl = wide(OsStr::new(PIPE_SDDL));
        let mut descriptor = null_mut();
        // SAFETY: a NUL-terminated SDDL string; the descriptor is freed
        // below with LocalFree, as the call requires.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        } == 0
        {
            return Err(format!("cannot make the pipe's permissions: {}", io::Error::last_os_error()));
        }
        let sa = SecurityAttributes { length: size_of::<SecurityAttributes>() as u32, descriptor, inherit: 0 };
        let path = wide(OsStr::new(&format!(r"\\.\pipe\{name}")));
        // SAFETY: valid name and security attributes, alive for the call.
        let h = unsafe {
            CreateNamedPipeW(
                path.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                PIPE_REJECT_REMOTE_CLIENTS,
                1,
                64 << 10,
                64 << 10,
                0,
                &sa,
            )
        };
        let e = io::Error::last_os_error();
        // SAFETY: the descriptor ConvertStringSecurityDescriptor... made.
        unsafe { LocalFree(descriptor) };
        if h.is_null() || h as isize == -1 {
            return Err(format!("cannot make a pipe for cachedisk: {e}"));
        }
        Ok(Owned(h))
    }

    /// An event for overlapped I/O, set when an operation completes.
    fn event() -> Result<Owned, String> {
        // SAFETY: no name or security attributes; manual reset, as
        // overlapped I/O needs.
        let h = unsafe { CreateEventW(null(), 1, 0, null()) };
        if h.is_null() {
            return Err(format!("cannot make an event: {}", io::Error::last_os_error()));
        }
        Ok(Owned(h))
    }

    fn overlapped(ev: &Owned) -> Overlapped {
        Overlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, event: ev.0 }
    }

    /// Waits for cachedisk to connect, or to end first.
    fn connect(pipe: &Owned, process: &Owned, ev: &Owned) -> Result<(), String> {
        let mut ov = overlapped(ev);
        // SAFETY: an overlapped pipe handle; `ov` lives until the operation
        // has completed or been cancelled and waited for.
        if unsafe { ConnectNamedPipe(pipe.0, &mut ov) } != 0 {
            return Ok(());
        }
        match io::Error::last_os_error().raw_os_error() {
            Some(ERROR_PIPE_CONNECTED) => return Ok(()),
            Some(ERROR_IO_PENDING) => {}
            _ => return Err(format!("cannot wait for cachedisk: {}", io::Error::last_os_error())),
        }
        let handles = [ev.0, process.0];
        // SAFETY: two valid handles.
        let r = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, CONNECT_MS) };
        let mut n = 0u32;
        if r == WAIT_OBJECT_0 {
            // SAFETY: the operation has completed.
            if unsafe { GetOverlappedResult(pipe.0, &mut ov, &mut n, 0) } != 0 {
                return Ok(());
            }
            return Err(format!("cachedisk could not connect: {}", io::Error::last_os_error()));
        }
        // SAFETY: cancels the connect and waits until Windows is done with
        // `ov`.
        unsafe {
            CancelIoEx(pipe.0, &mut ov);
            GetOverlappedResult(pipe.0, &mut ov, &mut n, 1);
        }
        if r == WAIT_OBJECT_0 + 1 {
            Err(format!("cachedisk stopped before it read the request (exit code {})", exit_code(process)))
        } else {
            Err("cachedisk did not connect within 2 minutes".into())
        }
    }

    /// Reads what arrived; 0 once cachedisk has closed its end.
    fn read(pipe: &Owned, ev: &Owned, buf: &mut [u8]) -> Result<usize, String> {
        let mut ov = overlapped(ev);
        let mut n = 0u32;
        // SAFETY: the buffer outlives the operation, which is waited for.
        let ok = unsafe { ReadFile(pipe.0, buf.as_mut_ptr(), buf.len() as u32, null_mut(), &mut ov) } != 0
            || io::Error::last_os_error().raw_os_error() == Some(ERROR_IO_PENDING);
        // SAFETY: waits for the operation started above.
        if ok && unsafe { GetOverlappedResult(pipe.0, &mut ov, &mut n, 1) } != 0 {
            return Ok(n as usize);
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(ERROR_BROKEN_PIPE) {
            return Ok(0);
        }
        Err(format!("cannot read from cachedisk: {e}"))
    }

    fn write_all(pipe: &Owned, ev: &Owned, mut data: &[u8]) -> Result<(), String> {
        while !data.is_empty() {
            let mut ov = overlapped(ev);
            let mut n = 0u32;
            // SAFETY: the data outlives the operation, which is waited for.
            let ok = unsafe { WriteFile(pipe.0, data.as_ptr(), data.len() as u32, null_mut(), &mut ov) } != 0
                || io::Error::last_os_error().raw_os_error() == Some(ERROR_IO_PENDING);
            // SAFETY: waits for the operation started above.
            if !ok || unsafe { GetOverlappedResult(pipe.0, &mut ov, &mut n, 1) } == 0 {
                return Err(format!("cannot send cachedisk the request: {}", io::Error::last_os_error()));
            }
            data = &data[n as usize..];
        }
        Ok(())
    }

    pub fn run_with_request(
        program: &Path,
        command: &str,
        named: &[&str],
        request: &str,
        progress: &dyn Fn(&str),
    ) -> Result<String, String> {
        let name = pipe_name()?;
        let pipe = create_pipe(&name)?;
        let ev = event()?;
        let mut line = command.to_string();
        for n in named {
            line.push(' ');
            line.push_str(&quote_windows(n));
        }
        let process = launch(program, &format!("{line} --pipe {name}"))?;
        connect(&pipe, &process, &ev)?;
        // Only the cachedisk just started may be at the other end.
        let mut client = 0u32;
        // SAFETY: a connected pipe and a process handle.
        let ok = unsafe { GetNamedPipeClientProcessId(pipe.0, &mut client) } != 0;
        // SAFETY: as above.
        if !ok || client != unsafe { GetProcessId(process.0) } {
            return Err("another program connected to the app's pipe; nothing was sent".into());
        }
        write_all(&pipe, &ev, format!("{}\nend\n", request.trim_end()).as_bytes())?;
        let mut out = Outcome::default();
        let mut buf = [0u8; 4096];
        loop {
            let n = read(&pipe, &ev, &mut buf)?;
            if n == 0 {
                break;
            }
            out.take(&buf[..n], progress);
        }
        out.finish(exit_code(&process), progress)
    }

    const _: () = assert!(size_of::<ShellExecuteInfo>() == if cfg!(target_pointer_width = "64") { 112 } else { 60 });
    const _: () = assert!(size_of::<Overlapped>() == if cfg!(target_pointer_width = "64") { 32 } else { 20 });
}

#[cfg(target_os = "linux")]
mod imp {
    use super::Outcome;
    use std::io::{Read, Write};
    use std::path::Path;
    use std::process::{Command, Stdio};

    /// The program that asks for the password.
    const PKEXEC: &str = "pkexec";

    /// pkexec PROGRAM ARGS: the desktop's password prompt asks first, then
    /// PROGRAM runs as root with this process's input and output.
    fn command(pkexec: &Path, program: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(pkexec);
        // The desktop's prompt only: pkexec's own asks in the terminal the
        // app was started from, if any, where nobody sees it.
        c.arg("--disable-internal-agent").arg(program).args(args);
        c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        c
    }

    /// What pkexec's own exit codes mean, when the program it was to run
    /// said nothing: 126, the prompt was dismissed; 127, no prompt could be
    /// shown or the password did not give the right.
    pub(super) fn refusal(code: Option<i32>, err: &str) -> Option<String> {
        match code {
            Some(126) => Some("the password prompt was cancelled: nothing changed".into()),
            Some(127) if err.contains("authentication agent") => Some(
                "no program here shows the password prompt (a polkit authentication agent, which desktops start): \
                 run the command in a terminal with sudo instead"
                    .into(),
            ),
            Some(127) if err.contains("Not authorized") => Some(
                "polkit did not give the right (a wrong password, or an account that may not): nothing changed".into(),
            ),
            Some(127) if err.contains("pkexec") || err.contains("polkit") || err.contains("as another user") => {
                Some(format!("pkexec could not run cachedisk: {}", err.trim()))
            }
            _ => None,
        }
    }

    /// Reads standard error on a thread of its own, so that neither pipe
    /// fills while the other is read.
    fn collect(child: &mut std::process::Child) -> Option<std::thread::JoinHandle<String>> {
        child.stderr.take().map(|mut e| {
            std::thread::spawn(move || {
                let mut t = String::new();
                let _ = e.read_to_string(&mut t);
                t
            })
        })
    }

    pub fn run_with_request(
        program: &Path,
        command: &str,
        named: &[&str],
        request: &str,
        progress: &dyn Fn(&str),
    ) -> Result<String, String> {
        run_with_request_via(Path::new(PKEXEC), program, command, named, request, progress)
    }

    /// The same, with `pkexec` as the program that asks (a stand-in, in
    /// tests).
    pub(super) fn run_with_request_via(
        pkexec: &Path,
        program: &Path,
        command: &str,
        named: &[&str],
        request: &str,
        progress: &dyn Fn(&str),
    ) -> Result<String, String> {
        let mut args = vec![command];
        args.extend_from_slice(named);
        let mut child = self::command(pkexec, program, &args)
            .spawn()
            .map_err(|e| format!("cannot run pkexec, which asks for the password: {e}"))?;
        // The request waits in the pipe while the prompt is up: cachedisk
        // reads it once it runs. It is small enough for the pipe to hold.
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(format!("{}\nend\n", request.trim_end()).as_bytes());
        }
        let err = collect(&mut child);
        let mut out = Outcome::default();
        if let Some(mut stdout) = child.stdout.take() {
            let mut buf = [0u8; 4096];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => out.take(&buf[..n], progress),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        }
        let status = child.wait().map_err(|e| format!("cannot wait for pkexec: {e}"))?;
        let err = err.and_then(|t| t.join().ok()).unwrap_or_default();
        if !out.said() {
            if let Some(why) = refusal(status.code(), &err) {
                return Err(why);
            }
            // What cachedisk said on its error output, for an error it gave
            // no line for.
            out.take(err.as_bytes(), &|_| {});
        }
        out.finish(status.code().map_or(1, |c| c as u32), progress)
    }

    pub fn run(program: &Path, args: &[&str]) -> Result<String, String> {
        run_via(Path::new(PKEXEC), program, args)
    }

    pub(super) fn run_via(pkexec: &Path, program: &Path, args: &[&str]) -> Result<String, String> {
        let mut c = command(pkexec, program, args);
        c.stdin(Stdio::null());
        let out = c.output().map_err(|e| format!("cannot run pkexec, which asks for the password: {e}"))?;
        let err = String::from_utf8_lossy(&out.stderr);
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
        }
        if let Some(why) = refusal(out.status.code(), &err) {
            return Err(why);
        }
        Err(err.trim().trim_start_matches("cachedisk: ").to_string())
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::quote_applescript_shell;
    use std::path::Path;
    use std::process::Command;

    pub fn run_with_request(_: &Path, _: &str, _: &[&str], _: &str, _: &dyn Fn(&str)) -> Result<String, String> {
        Err(super::LATER.into())
    }

    pub fn run(program: &Path, args: &[&str]) -> Result<String, String> {
        let mut line = quote_applescript_shell(&program.to_string_lossy());
        for a in args {
            line.push(' ');
            line.push_str(&quote_applescript_shell(a));
        }
        let script = format!("do shell script \"{line}\" with administrator privileges");
        let out = Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .output()
            .map_err(|e| format!("cannot run osascript, which asks for administrator rights: {e}"))?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
        }
        let err = String::from_utf8_lossy(&out.stderr);
        if err.contains("(-128)") {
            return Err("macOS did not get permission (the prompt was cancelled)".into());
        }
        Err(err.trim().trim_start_matches("cachedisk: ").to_string())
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod imp {
    use std::path::Path;

    pub fn run_with_request(_: &Path, _: &str, _: &[&str], _: &str, _: &dyn Fn(&str)) -> Result<String, String> {
        Err(super::LATER.into())
    }

    pub fn run(_program: &Path, _args: &[&str]) -> Result<String, String> {
        Err("cachedisk runs on Windows, Linux and macOS only".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_quoting() {
        assert_eq!(quote_windows("stop"), "stop");
        assert_eq!(quote_windows(r"C:\ProgramData\cachedisk\games.conf"), r"C:\ProgramData\cachedisk\games.conf");
        assert_eq!(quote_windows(r"C:\My Drives\a.conf"), r#""C:\My Drives\a.conf""#);
        assert_eq!(quote_windows(r"C:\dir with space\"), r#""C:\dir with space\\""#);
        assert_eq!(quote_windows(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote_windows(""), r#""""#);
    }

    #[test]
    fn outcomes() {
        let steps = std::cell::RefCell::new(Vec::new());
        let say = |s: &str| steps.borrow_mut().push(s.to_string());
        let mut o = Outcome::default();
        // Lines arrive in pieces, with Windows line ends and progress
        // that rewrites its line.
        o.take(b"step: Checking the request\r\nWrote C:\\ProgramData\\cachedisk\\m.conf.\r\nstep: Creat", &say);
        o.take(b"ing the cache\r\nzero-filling: 5%\rzero-filling: 10%\r\n", &say);
        o.take(b"done: the drive m is set up", &say);
        assert_eq!(o.finish(0, &say).unwrap(), "the drive m is set up");
        assert_eq!(steps.borrow().as_slice(), ["Checking the request", "Creating the cache"]);

        let mut o = Outcome::default();
        o.take(
            b"step: Finding the drive\nerror: there is no drive called x\ncachedisk: there is no drive called x\n",
            &say,
        );
        assert_eq!(o.finish(1, &say).unwrap_err(), "there is no drive called x");

        let mut o = Outcome::default();
        o.take(b"cachedisk: unknown command \"setup\"\n\nUsage: cachedisk <command> [options]\n", &say);
        assert!(o.finish(1, &say).unwrap_err().contains("older than the app"));

        let o = Outcome::default();
        assert_eq!(o.finish(3, &say).unwrap_err(), "cachedisk stopped (exit code 3) without saying how it went");
    }

    #[test]
    fn applescript_quoting() {
        assert_eq!(quote_applescript_shell("/usr/local/bin/cachedisk"), "'/usr/local/bin/cachedisk'");
        assert_eq!(quote_applescript_shell("it's"), r"'it'\\''s'");
        assert_eq!(quote_applescript_shell(r#"a "b""#), r#"'a \"b\"'"#);
    }

    /// Writes an executable shell script. A child process writes it: had
    /// this process written it, a program that another test thread starts
    /// at that moment could inherit the open file until it runs, and
    /// running the script would then fail with "text file busy".
    #[cfg(target_os = "linux")]
    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let p = dir.join(name);
        let mut writer = Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(&p)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        writer.stdin.take().unwrap().write_all(format!("#!/bin/sh\n{body}").as_bytes()).unwrap();
        assert!(writer.wait().unwrap().success());
        p
    }

    #[cfg(target_os = "linux")]
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cachedisk-app-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// pkexec gets its flag, the program, the command and the names; the
    /// program gets the request on its input; the steps come back.
    #[cfg(target_os = "linux")]
    #[test]
    fn pkexec_runs_cachedisk_with_the_request_on_its_input() {
        let dir = scratch("pkexec");
        // A stand-in for pkexec that checks its flag and runs the program
        // as this account.
        let pkexec = script(&dir, "pkexec", "[ \"$1\" = --disable-internal-agent ] || exit 99\nshift\nexec \"$@\"\n");
        let program = script(
            &dir,
            "cachedisk",
            "echo \"step: Checking $1 for $2 on $3\"\nread -r a\nread -r b\nread -r c\n\
             [ \"$a\" = 'name = media' ] && [ \"$b\" = 'cache_size = 8G' ] && [ \"$c\" = end ] || \
             { echo \"error: the request was $a/$b/$c\"; exit 1; }\necho 'Wrote the settings.'\n\
             echo 'step: Creating the cache'\necho 'done: the drive media is set up'\n",
        );
        let steps = std::cell::RefCell::new(Vec::new());
        let say = |s: &str| steps.borrow_mut().push(s.to_string());
        let done = imp::run_with_request_via(
            &pkexec,
            &program,
            "setup",
            &["media", "iqn.2005-10.org.freenas.ctl:media"],
            "name = media\ncache_size = 8G\n",
            &say,
        );
        assert_eq!(done.unwrap(), "the drive media is set up");
        assert_eq!(
            steps.borrow().as_slice(),
            ["Checking setup for media on iqn.2005-10.org.freenas.ctl:media", "Creating the cache"]
        );
        // A command without a request: what it printed comes back.
        let prefetcher = script(&dir, "prefetcher", "echo \"job 3 queued: $3\"\n");
        assert_eq!(
            imp::run_via(&pkexec, &prefetcher, &["prefetch", "--drive", "media"]).unwrap(),
            "job 3 queued: media"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// pkexec's own answers: the prompt dismissed (126), no prompt to show
    /// or no right given (127). An error cachedisk printed wins over them.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_cancelled_or_missing_prompt_says_so() {
        let dir = scratch("refused");
        let program = script(&dir, "cachedisk", "echo 'done: nothing'\n");
        let run = |body: &str| {
            let pkexec = script(&dir, "pkexec", body);
            imp::run_with_request_via(&pkexec, &program, "grow", &["media"], "name = media\n", &|_| {})
        };
        let e = run("echo 'Error executing command as another user: Request dismissed' >&2\nexit 126\n").unwrap_err();
        assert!(e.contains("cancelled"), "{e}");
        let e = run("echo 'Error executing command as another user: No authentication agent found.' >&2\nexit 127\n")
            .unwrap_err();
        assert!(e.contains("no program here shows the password prompt"), "{e}");
        let e = run("echo 'Error executing command as another user: Not authorized' >&2\nexit 127\n").unwrap_err();
        assert!(e.contains("did not give the right"), "{e}");
        // cachedisk ran and said why it failed, with an exit code of 127
        // of its own: its line is the answer.
        let e = run("echo 'error: there is no drive called media'\nexit 127\n").unwrap_err();
        assert_eq!(e, "there is no drive called media");
        // A cachedisk older than the app.
        let e = run("echo 'cachedisk: unknown command \"grow\"' >&2\nexit 2\n").unwrap_err();
        assert!(e.contains("older than the app"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn programs_are_found_by_their_full_path() {
        let sh = if cfg!(windows) { "cmd.exe" } else { "sh" };
        assert!(absolute(Path::new(sh)).unwrap().is_absolute());
        assert!(absolute(Path::new("no-such-program-cachedisk")).is_err());
    }
}
