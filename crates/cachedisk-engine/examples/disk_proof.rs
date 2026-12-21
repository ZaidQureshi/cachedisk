//! Throwaway proofs for the disk backend (Phase 0 of the pluggable backends
//! work): how Windows, Linux and macOS treat a GPT partition of $disk's own
//! type, and whether raw I/O, flush and trim on it work as the design
//! expects. proofs/disk-backend/ runs it on CI machines with virtual disks.
//! Never merged.
//!
//! Every line it prints starts with `ok:`, `note:` or `FAIL:`; it exits
//! with 1 when a line said FAIL.

use cachedisk_engine::align::AlignedBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

static FAILED: AtomicBool = AtomicBool::new(false);

fn ok(s: impl AsRef<str>) {
    println!("ok: {}", s.as_ref());
}

fn note(s: impl AsRef<str>) {
    println!("note: {}", s.as_ref());
}

fn fail(s: impl AsRef<str>) {
    println!("FAIL: {}", s.as_ref());
    FAILED.store(true, Ordering::Relaxed);
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("usage: disk_proof COMMAND ARGS...");
        return ExitCode::from(2);
    }
    if let Err(e) = imp::run(&args) {
        fail(e);
    }
    if FAILED.load(Ordering::Relaxed) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

const MIB: u64 = 1 << 20;

/// A block whose every 16 bytes hold their own offset and a tag, so a block
/// that landed elsewhere, or not at all, is noticed.
fn pattern(off: u64, len: usize, tag: u8) -> AlignedBuf {
    let mut b = AlignedBuf::zeroed(len);
    for (i, c) in b.chunks_mut(16).enumerate() {
        c[..8].copy_from_slice(&(off + i as u64 * 16).to_le_bytes());
        c[8..].fill(tag);
    }
    b
}

/// The three places the read-write proofs use in a range: its first MiB,
/// a MiB in the middle and its last MiB.
fn spots(off: u64, len: u64) -> [u64; 3] {
    [off, off + len / 2 / MIB * MIB, off + len - MIB]
}

#[cfg_attr(unix, allow(dead_code))]
fn num(s: &str) -> Result<u64, String> {
    s.trim().parse().map_err(|_| format!("not a number: {s}"))
}

fn arg(args: &[String], i: usize) -> Result<&str, String> {
    args.get(i).map(String::as_str).ok_or_else(|| format!("{}: missing argument {i}", args[0]))
}

fn describe_zeros(b: &[u8]) -> &'static str {
    if b.iter().all(|&x| x == 0) {
        "zeros"
    } else {
        "the old contents (or something else)"
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use cachedisk_engine::{win as ew, IoMode, Storage};
    use std::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::mem::size_of;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::ptr::{null, null_mut};

    const FILE_SHARE_READ: u32 = 1;
    const FILE_SHARE_WRITE: u32 = 2;
    const IOCTL_DISK_GET_DRIVE_LAYOUT_EX: u32 = 0x0007_0050;
    const IOCTL_DISK_SET_DRIVE_LAYOUT_EX: u32 = 0x0007_c054;
    const IOCTL_DISK_UPDATE_PROPERTIES: u32 = 0x0007_0140;
    const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;
    const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
    const ERROR_MORE_DATA: i32 = 234;
    /// $disk's GPT partition type, as Windows lays out a GUID.
    const TYPE: [u8; 16] = guid_bytes(0x1CBE_CC3D, 0x430E, 0x450E, [0xB7, 0xCC, 0x65, 0x07, 0x68, 0x47, 0xDD, 0x58]);
    /// The layout's header and one entry (DRIVE_LAYOUT_INFORMATION_EX and
    /// PARTITION_INFORMATION_EX on 64-bit Windows).
    const HEAD: usize = 48;
    const ENTRY: usize = 144;

    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(
            h: *mut c_void,
            code: u32,
            inb: *const c_void,
            inlen: u32,
            outb: *mut c_void,
            outlen: u32,
            ret: *mut u32,
            ov: *mut c_void,
        ) -> i32;
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(h: *mut c_void) -> i32;
        fn LocalFree(p: *mut c_void) -> *mut c_void;
        fn FindFirstVolumeW(name: *mut u16, len: u32) -> *mut c_void;
        fn FindNextVolumeW(find: *mut c_void, name: *mut u16, len: u32) -> i32;
        fn FindVolumeClose(find: *mut c_void) -> i32;
        fn GetVolumePathNamesForVolumeNameW(vol: *const u16, names: *mut u16, len: u32, ret: *mut u32) -> i32;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(p: *mut c_void, access: u32, tok: *mut *mut c_void) -> i32;
        fn CreateRestrictedToken(
            tok: *mut c_void,
            flags: u32,
            ndisable: u32,
            disable: *const SidAndAttributes,
            ndelete: u32,
            delete: *const c_void,
            nrestrict: u32,
            restrict: *const c_void,
            out: *mut *mut c_void,
        ) -> i32;
        fn ConvertStringSidToSidW(s: *const u16, sid: *mut *mut c_void) -> i32;
        fn SetTokenInformation(tok: *mut c_void, class: u32, info: *const c_void, len: u32) -> i32;
        fn ImpersonateLoggedOnUser(tok: *mut c_void) -> i32;
        fn RevertToSelf() -> i32;
        fn GetLengthSid(sid: *mut c_void) -> u32;
    }

    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut c_void,
        attributes: u32,
    }

    const fn guid_bytes(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> [u8; 16] {
        let a = d1.to_le_bytes();
        let b = d2.to_le_bytes();
        let c = d3.to_le_bytes();
        [a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d4[0], d4[1], d4[2], d4[3], d4[4], d4[5], d4[6], d4[7]]
    }

    fn le32(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    fn le64(b: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
    }

    fn guid(b: &[u8]) -> String {
        format!(
            "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{}",
            le32(b, 0),
            u16::from_le_bytes([b[4], b[5]]),
            u16::from_le_bytes([b[6], b[7]]),
            b[8],
            b[9],
            b[10..16].iter().map(|x| format!("{x:02X}")).collect::<String>()
        )
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn disk_path(n: u32) -> String {
        format!(r"\\.\PhysicalDrive{n}")
    }

    fn open_query(n: u32) -> io::Result<File> {
        OpenOptions::new().access_mode(0).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(disk_path(n))
    }

    fn ioctl(f: &File, code: u32, input: &[u8], out: &mut [u8]) -> io::Result<usize> {
        let mut n = 0u32;
        // SAFETY: the buffers are valid for the lengths passed; synchronous.
        let r = unsafe {
            DeviceIoControl(
                f.as_raw_handle(),
                code,
                if input.is_empty() { null() } else { input.as_ptr().cast() },
                input.len() as u32,
                if out.is_empty() { null_mut() } else { out.as_mut_ptr().cast() },
                out.len() as u32,
                &mut n,
                null_mut(),
            )
        };
        if r == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n as usize)
    }

    /// IOCTL_DISK_GET_DRIVE_LAYOUT_EX, as Windows returns it.
    fn layout_raw(f: &File) -> io::Result<Vec<u8>> {
        let mut size = HEAD + ENTRY * 16;
        loop {
            let mut b = vec![0u8; size];
            match ioctl(f, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, &[], &mut b) {
                Ok(n) => {
                    b.truncate(n);
                    return Ok(b);
                }
                Err(e)
                    if matches!(e.raw_os_error(), Some(ERROR_INSUFFICIENT_BUFFER | ERROR_MORE_DATA))
                        && size < 1 << 20 =>
                {
                    size *= 2
                }
                Err(e) => return Err(e),
            }
        }
    }

    struct Part {
        number: u32,
        offset: u64,
        length: u64,
        typ: [u8; 16],
        id: [u8; 16],
        attrs: u64,
        name: String,
    }

    /// The layout's style (0 MBR, 1 GPT, 2 raw) and its partitions.
    fn parse(b: &[u8]) -> (u32, Vec<Part>) {
        let style = le32(b, 0);
        let count = le32(b, 4) as usize;
        let mut parts = Vec::new();
        for i in 0..count {
            let at = HEAD + ENTRY * i;
            if at + ENTRY > b.len() {
                break;
            }
            let e = &b[at..at + ENTRY];
            let length = le64(e, 16);
            if length == 0 {
                continue;
            }
            let name: Vec<u16> =
                e[72..144].chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
            parts.push(Part {
                number: le32(e, 24),
                offset: le64(e, 8),
                length,
                typ: e[32..48].try_into().unwrap(),
                id: e[48..64].try_into().unwrap(),
                attrs: le64(e, 64),
                name: String::from_utf16_lossy(&name),
            });
        }
        (style, parts)
    }

    fn print_layout(n: u32, f: &File) -> Result<Vec<Part>, String> {
        let raw = layout_raw(f).map_err(|e| format!("disk {n}: drive layout: {e}"))?;
        let (style, parts) = parse(&raw);
        ok(format!("disk {n}: layout read, style {style} (1 = GPT), {} partitions, {} bytes", parts.len(), raw.len()));
        for p in &parts {
            let ours = if p.typ == TYPE { "  <- $disk's type" } else { "" };
            note(format!(
                "  partition {} at {} length {} type {} id {} attributes {:#018x} name {:?}{ours}",
                p.number,
                p.offset,
                p.length,
                guid(&p.typ),
                guid(&p.id),
                p.attrs,
                p.name
            ));
        }
        Ok(parts)
    }

    /// Every volume Windows enumerates, with its paths (letters, folders)
    /// and its extents (disk, offset, length).
    fn volumes() -> Result<Vec<(String, Vec<String>, Vec<(u32, u64, u64)>)>, String> {
        let mut name = [0u16; 64];
        // SAFETY: the buffer's length is passed.
        let find = unsafe { FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32) };
        if find as isize == -1 {
            return Err(format!("FindFirstVolumeW: {}", io::Error::last_os_error()));
        }
        let mut out = Vec::new();
        loop {
            let full = String::from_utf16_lossy(&name[..name.iter().position(|&c| c == 0).unwrap_or(name.len())]);
            let device = full.trim_end_matches('\\').to_string();
            let mut paths = vec![0u16; 1024];
            let mut got = 0u32;
            let w = wide(&full);
            // SAFETY: the buffers' lengths are passed.
            let have =
                unsafe { GetVolumePathNamesForVolumeNameW(w.as_ptr(), paths.as_mut_ptr(), paths.len() as u32, &mut got) };
            let paths: Vec<String> = if have != 0 {
                paths[..got as usize].split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
            } else {
                Vec::new()
            };
            let mut extents = Vec::new();
            if let Ok(f) = OpenOptions::new().access_mode(0).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(&device) {
                let mut b = vec![0u8; 8 + 24 * 32];
                if let Ok(n) = ioctl(&f, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], &mut b) {
                    let count = if n >= 4 { le32(&b, 0) as usize } else { 0 };
                    for i in 0..count {
                        let at = 8 + i * 24;
                        if at + 24 <= n {
                            extents.push((le32(&b, at), le64(&b, at + 8), le64(&b, at + 16)));
                        }
                    }
                }
            }
            out.push((device, paths, extents));
            // SAFETY: as above, with the handle FindFirstVolumeW returned.
            if unsafe { FindNextVolumeW(find, name.as_mut_ptr(), name.len() as u32) } == 0 {
                break;
            }
        }
        // SAFETY: closes the search handle.
        unsafe { FindVolumeClose(find) };
        Ok(out)
    }

    /// Runs `f` on this thread under a token like a standard user's: the
    /// Administrators group made deny-only, privileges removed, medium
    /// integrity.
    fn as_standard_user<R>(f: impl FnOnce() -> R) -> Result<R, String> {
        let sid = |s: &str| -> Result<*mut c_void, String> {
            let mut p = null_mut();
            // SAFETY: a valid string; the SID is freed with LocalFree.
            if unsafe { ConvertStringSidToSidW(wide(s).as_ptr(), &mut p) } == 0 {
                return Err(format!("ConvertStringSidToSidW({s}): {}", io::Error::last_os_error()));
            }
            Ok(p)
        };
        // SAFETY: plain token calls on handles this function owns; every
        // handle and SID is released before it returns.
        unsafe {
            let mut tok = null_mut();
            if OpenProcessToken(GetCurrentProcess(), 0x000F_01FF, &mut tok) == 0 {
                return Err(format!("OpenProcessToken: {}", io::Error::last_os_error()));
            }
            let admins = sid("S-1-5-32-544")?;
            let medium = sid("S-1-16-8192")?;
            let disable = [SidAndAttributes { sid: admins, attributes: 0 }];
            let mut restricted = null_mut();
            let made = CreateRestrictedToken(tok, 1, 1, disable.as_ptr(), 0, null(), 0, null(), &mut restricted);
            let result = if made == 0 {
                Err(format!("CreateRestrictedToken: {}", io::Error::last_os_error()))
            } else {
                let label = SidAndAttributes { sid: medium, attributes: 0x20 };
                let len = size_of::<SidAndAttributes>() as u32 + GetLengthSid(medium);
                if SetTokenInformation(restricted, 25, (&label as *const SidAndAttributes).cast(), len) == 0 {
                    Err(format!("SetTokenInformation(integrity): {}", io::Error::last_os_error()))
                } else if ImpersonateLoggedOnUser(restricted) == 0 {
                    Err(format!("ImpersonateLoggedOnUser: {}", io::Error::last_os_error()))
                } else {
                    let r = f();
                    RevertToSelf();
                    Ok(r)
                }
            };
            if !restricted.is_null() {
                CloseHandle(restricted);
            }
            CloseHandle(tok);
            LocalFree(admins);
            LocalFree(medium);
            result
        }
    }

    fn ours(parts: &[Part]) -> Option<&Part> {
        parts.iter().find(|p| p.typ == TYPE)
    }

    pub fn run(args: &[String]) -> Result<(), String> {
        let disk = || -> Result<u32, String> { num(arg(args, 1)?).map(|n| n as u32) };
        match args[0].as_str() {
            "layout" => {
                let n = disk()?;
                let f = open_query(n).map_err(|e| format!("open disk {n} for queries: {e}"))?;
                let parts = print_layout(n, &f)?;
                match ours(&parts) {
                    Some(p) => ok(format!("partition {} has $disk's type, name {:?}", p.number, p.name)),
                    None => note("no partition of $disk's type"),
                }
                Ok(())
            }
            "layout-restricted" => {
                let n = disk()?;
                as_standard_user(|| {
                    match open_query(n) {
                        Ok(f) => match print_layout(n, &f) {
                            Ok(parts) if ours(&parts).is_some() => {
                                ok("a standard user reads the layout and sees $disk's partition")
                            }
                            Ok(_) => fail("a standard user reads the layout but sees no $disk partition"),
                            Err(e) => fail(format!("a standard user cannot read the layout: {e}")),
                        },
                        Err(e) => fail(format!("a standard user cannot open disk {n} for queries: {e}")),
                    }
                    match ew::query_disk(n) {
                        Ok(d) => ok(format!(
                            "a standard user queries the disk: {} bytes, {}-byte sectors, {:?} {:?}, bus {}",
                            d.size, d.sector, d.vendor, d.product, d.bus_type
                        )),
                        Err(e) => fail(format!("a standard user cannot query the disk: {e}")),
                    }
                    match OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(disk_path(n)) {
                        Ok(_) => note("a standard user can open the disk for reading (the token may not be restricted)"),
                        Err(e) => ok(format!("a standard user cannot open the disk for reading, as expected: {e}")),
                    }
                })
            }
            "volumes" => {
                let n = disk()?;
                for (dev, paths, extents) in volumes()? {
                    if extents.iter().any(|e| e.0 == n) {
                        note(format!("volume {dev} paths {paths:?} extents {extents:?}"));
                    }
                }
                Ok(())
            }
            "check-free" => {
                // No volume Windows knows has an extent in the range.
                let n = disk()?;
                let off = num(arg(args, 2)?)?;
                let len = num(arg(args, 3)?)?;
                let all = volumes()?;
                note(format!("{} volumes on this machine", all.len()));
                let mut clash = false;
                for (dev, paths, extents) in &all {
                    for &(d, o, l) in extents {
                        if d == n && o < off + len && off < o + l {
                            fail(format!("volume {dev} {paths:?} has an extent at {o} length {l} in the partition"));
                            clash = true;
                        }
                    }
                }
                if !clash {
                    ok(format!("no volume has an extent in disk {n}'s range {off}..{}", off + len));
                }
                Ok(())
            }
            "rw" | "verify" => {
                let n = disk()?;
                let off = num(arg(args, 2)?)?;
                let len = num(arg(args, 3)?)?;
                let write = args[0] == "rw";
                if write {
                    let s = ew::open_disk(n, IoMode::Overlapped).map_err(|e| format!("open disk {n}: {e}"))?;
                    ok(format!("opened disk {n} for raw I/O: {} bytes, {}-byte sectors", s.size(), s.sector_size()));
                    for (i, &at) in spots(off, len).iter().enumerate() {
                        let p = pattern(at, MIB as usize, 0xA0 + i as u8);
                        match s.write_at(at, &p) {
                            Ok(()) => ok(format!("wrote 1 MiB at {at} through the disk handle")),
                            Err(e) => fail(format!("write at {at}: {e}")),
                        }
                    }
                    match s.flush() {
                        Ok(()) => ok("flushed the disk (FlushFileBuffers)"),
                        Err(e) => fail(format!("flush: {e}")),
                    }
                }
                let s = ew::open_disk(n, IoMode::Handles(1)).map_err(|e| format!("open disk {n} again: {e}"))?;
                for (i, &at) in spots(off, len).iter().enumerate() {
                    let want = pattern(at, MIB as usize, 0xA0 + i as u8);
                    let mut got = AlignedBuf::zeroed(MIB as usize);
                    match s.read_at(at, &mut got) {
                        Ok(()) if got[..] == want[..] => ok(format!("read back 1 MiB at {at} through a new handle")),
                        Ok(()) => fail(format!("1 MiB at {at} reads back different")),
                        Err(e) => fail(format!("read at {at}: {e}")),
                    }
                }
                Ok(())
            }
            "deny" => {
                // A write inside a mounted volume, of the bytes already there.
                let n = disk()?;
                let at = num(arg(args, 2)?)?;
                let s = ew::open_disk(n, IoMode::Handles(1)).map_err(|e| format!("open disk {n}: {e}"))?;
                let mut b = AlignedBuf::zeroed(4096);
                match s.read_at(at, &mut b) {
                    Ok(()) => ok(format!("read 4 KiB at {at}, inside the mounted volume")),
                    Err(e) => fail(format!("read at {at} inside the mounted volume: {e}")),
                }
                match s.write_at(at, &b) {
                    Ok(()) => note(format!("a write at {at} inside the mounted volume went through (same bytes written)")),
                    Err(e) => ok(format!("a write at {at} inside the mounted volume is refused: {e}")),
                }
                Ok(())
            }
            "trim" => {
                let n = disk()?;
                let off = num(arg(args, 2)?)?;
                let len = num(arg(args, 3)?)?;
                let s = ew::open_disk(n, IoMode::Handles(1)).map_err(|e| format!("open disk {n}: {e}"))?;
                let p = pattern(off, MIB as usize, 0xEE);
                s.write_at(off, &p).map_err(|e| format!("write at {off}: {e}"))?;
                s.flush().map_err(|e| format!("flush: {e}"))?;
                match s.trim(off, len) {
                    Ok(()) => {
                        let mut b = AlignedBuf::zeroed(MIB as usize);
                        s.read_at(off, &mut b).map_err(|e| format!("read at {off}: {e}"))?;
                        ok(format!("trimmed {len} bytes at {off}; it now reads as {}", describe_zeros(&b)));
                    }
                    Err(e) => note(format!("trim of {len} bytes at {off}: {e}")),
                }
                Ok(())
            }
            "name" => {
                // Sets a partition's GPT name through the drive layout.
                let n = disk()?;
                let number = num(arg(args, 2)?)? as u32;
                let name = arg(args, 3)?;
                let w: Vec<u16> = name.encode_utf16().collect();
                if w.len() > 36 {
                    return Err("a GPT name holds at most 36 UTF-16 units".into());
                }
                let f = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                    .open(disk_path(n))
                    .map_err(|e| format!("open disk {n} read-write: {e}"))?;
                let mut b = layout_raw(&f).map_err(|e| format!("drive layout: {e}"))?;
                let count = le32(&b, 4) as usize;
                let mut found = false;
                for i in 0..count {
                    let at = HEAD + ENTRY * i;
                    if at + ENTRY <= b.len() && le32(&b, at + 24) == number && le64(&b, at + 16) != 0 {
                        for k in 0..36 {
                            let c = w.get(k).copied().unwrap_or(0).to_le_bytes();
                            b[at + 72 + 2 * k..at + 74 + 2 * k].copy_from_slice(&c);
                        }
                        b[at + 28] = 1;
                        found = true;
                    }
                }
                if !found {
                    return Err(format!("disk {n} has no partition {number}"));
                }
                match ioctl(&f, IOCTL_DISK_SET_DRIVE_LAYOUT_EX, &b, &mut []) {
                    Ok(_) => ok(format!("named partition {number} {name:?} through IOCTL_DISK_SET_DRIVE_LAYOUT_EX")),
                    Err(e) => fail(format!("IOCTL_DISK_SET_DRIVE_LAYOUT_EX: {e}")),
                }
                if let Err(e) = ioctl(&f, IOCTL_DISK_UPDATE_PROPERTIES, &[], &mut []) {
                    note(format!("IOCTL_DISK_UPDATE_PROPERTIES: {e}"));
                }
                Ok(())
            }
            other => Err(format!("unknown command {other}")),
        }
    }
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileExt, OpenOptionsExt};

    extern "C" {
        fn ioctl(fd: i32, req: std::ffi::c_ulong, ...) -> i32;
        #[cfg(target_os = "macos")]
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        #[cfg(target_os = "macos")]
        fn fsync(fd: i32) -> i32;
    }

    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    const O_DIRECT: i32 = 0o200_000;
    #[cfg(all(target_os = "linux", not(any(target_arch = "aarch64", target_arch = "arm"))))]
    const O_DIRECT: i32 = 0o40_000;
    #[cfg(target_os = "linux")]
    const O_EXCL: i32 = 0o200;
    #[cfg(target_os = "macos")]
    const O_EXLOCK: i32 = 0x20;
    #[cfg(target_os = "macos")]
    const O_NONBLOCK: i32 = 0x4;

    /// Opens the partition the way the disk backend would.
    fn open_backend(path: &str) -> io::Result<File> {
        #[cfg(target_os = "linux")]
        let flags = O_DIRECT | O_EXCL;
        #[cfg(target_os = "macos")]
        let flags = O_EXLOCK | O_NONBLOCK;
        let f = OpenOptions::new().read(true).write(true).custom_flags(flags).open(path)?;
        #[cfg(target_os = "macos")]
        {
            const F_NOCACHE: i32 = 48;
            // SAFETY: fcntl with an integer argument on an open descriptor.
            let r = unsafe { fcntl(f.as_raw_fd(), F_NOCACHE, 1) };
            if r != 0 {
                note(format!("F_NOCACHE: {}", io::Error::last_os_error()));
            }
        }
        Ok(f)
    }

    fn ioctl_ptr<T>(f: &File, req: std::ffi::c_ulong, arg: *mut T) -> io::Result<()> {
        // SAFETY: the caller passes the argument type the request expects.
        if unsafe { ioctl(f.as_raw_fd(), req, arg) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn write_spots(f: &File, off: u64, len: u64) {
        for (i, &at) in spots(off, len).iter().enumerate() {
            let p = pattern(at, MIB as usize, 0xA0 + i as u8);
            match f.write_all_at(&p, at) {
                Ok(()) => ok(format!("wrote 1 MiB at {at}")),
                Err(e) => fail(format!("write at {at}: {e}")),
            }
        }
    }

    fn verify_spots(f: &File, off: u64, len: u64) {
        for (i, &at) in spots(off, len).iter().enumerate() {
            let want = pattern(at, MIB as usize, 0xA0 + i as u8);
            let mut got = AlignedBuf::zeroed(MIB as usize);
            match f.read_exact_at(&mut got, at) {
                Ok(()) if got[..] == want[..] => ok(format!("read back 1 MiB at {at}")),
                Ok(()) => fail(format!("1 MiB at {at} reads back different")),
                Err(e) => fail(format!("read at {at}: {e}")),
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn flush_and_trim(f: &File, at: u64) {
        match f.sync_data() {
            Ok(()) => ok("fdatasync"),
            Err(e) => fail(format!("fdatasync: {e}")),
        }
        const BLKDISCARD: std::ffi::c_ulong = 0x1277;
        let p = pattern(at, MIB as usize, 0xEE);
        if let Err(e) = f.write_all_at(&p, at).and_then(|()| f.sync_data()) {
            fail(format!("write before the discard: {e}"));
            return;
        }
        let mut range = [at, MIB];
        match ioctl_ptr(f, BLKDISCARD, range.as_mut_ptr()) {
            Ok(()) => {
                let mut b = AlignedBuf::zeroed(MIB as usize);
                match f.read_exact_at(&mut b, at) {
                    Ok(()) => ok(format!("BLKDISCARD of 1 MiB at {at}; it now reads as {}", describe_zeros(&b))),
                    Err(e) => fail(format!("read after the discard: {e}")),
                }
            }
            Err(e) => note(format!("BLKDISCARD: {e}")),
        }
    }

    #[cfg(target_os = "macos")]
    fn flush_and_trim(f: &File, at: u64) {
        // SAFETY: fsync and fcntl on an open descriptor.
        match unsafe { fsync(f.as_raw_fd()) } {
            0 => note("fsync returns 0 (on a raw device it does not reach the disk's cache)"),
            _ => note(format!("fsync: {}", io::Error::last_os_error())),
        }
        const F_FULLFSYNC: i32 = 51;
        // SAFETY: as above.
        match unsafe { fcntl(f.as_raw_fd(), F_FULLFSYNC) } {
            0 => note("F_FULLFSYNC returns 0"),
            _ => note(format!("F_FULLFSYNC: {}", io::Error::last_os_error())),
        }
        match f.sync_data() {
            Ok(()) => note("File::sync_data returns Ok (the engine's flush today)"),
            Err(e) => note(format!("File::sync_data (the engine's flush today): {e}")),
        }
        // dk_synchronize_t: offset, length, options, 4 reserved bytes.
        let mut sync = [0u8; 24];
        const DKIOCSYNCHRONIZE: std::ffi::c_ulong = 0x8018_6416;
        match ioctl_ptr(f, DKIOCSYNCHRONIZE, sync.as_mut_ptr()) {
            Ok(()) => ok("DKIOCSYNCHRONIZE (whole device)"),
            Err(e) => fail(format!("DKIOCSYNCHRONIZE: {e}")),
        }
        const DKIOCSYNCHRONIZECACHE: std::ffi::c_ulong = 0x2000_6416;
        // SAFETY: a request without an argument.
        match unsafe { ioctl(f.as_raw_fd(), DKIOCSYNCHRONIZECACHE) } {
            0 => note("DKIOCSYNCHRONIZECACHE (no argument) returns 0"),
            _ => note(format!("DKIOCSYNCHRONIZECACHE: {}", io::Error::last_os_error())),
        }
        let mut features = 0u32;
        const DKIOCGETFEATURES: std::ffi::c_ulong = 0x4004_644c;
        match ioctl_ptr(f, DKIOCGETFEATURES, &mut features) {
            Ok(()) => note(format!("DKIOCGETFEATURES = {features:#x}")),
            Err(e) => note(format!("DKIOCGETFEATURES: {e}")),
        }
        let mut solid = 0u32;
        const DKIOCISSOLIDSTATE: std::ffi::c_ulong = 0x4004_644f;
        match ioctl_ptr(f, DKIOCISSOLIDSTATE, &mut solid) {
            Ok(()) => note(format!("DKIOCISSOLIDSTATE = {solid}")),
            Err(e) => note(format!("DKIOCISSOLIDSTATE: {e}")),
        }
        let p = pattern(at, MIB as usize, 0xEE);
        if let Err(e) = f.write_all_at(&p, at) {
            fail(format!("write before the unmap: {e}"));
            return;
        }
        // dk_extent_t { offset, length }; dk_unmap_t { extents, count, options }.
        let mut extent = [at, MIB];
        let mut unmap = [0u8; 16];
        unmap[..8].copy_from_slice(&(extent.as_mut_ptr() as u64).to_ne_bytes());
        unmap[8..12].copy_from_slice(&1u32.to_ne_bytes());
        const DKIOCUNMAP: std::ffi::c_ulong = 0x8010_641f;
        match ioctl_ptr(f, DKIOCUNMAP, unmap.as_mut_ptr()) {
            Ok(()) => {
                let mut b = AlignedBuf::zeroed(MIB as usize);
                match f.read_exact_at(&mut b, at) {
                    Ok(()) => ok(format!("DKIOCUNMAP of 1 MiB at {at}; it now reads as {}", describe_zeros(&b))),
                    Err(e) => fail(format!("read after the unmap: {e}")),
                }
            }
            Err(e) => note(format!("DKIOCUNMAP: {e}")),
        }
        let _ = extent;
    }

    pub fn run(args: &[String]) -> Result<(), String> {
        let path = arg(args, 1)?;
        match args[0].as_str() {
            "dev" | "verify" => {
                let f = open_backend(path).map_err(|e| format!("open {path} as the backend would: {e}"))?;
                ok(format!("opened {path} exclusively"));
                let (size, sector) =
                    cachedisk_engine::unix::block_device_size(&f).map_err(|e| format!("size of {path}: {e}"))?;
                ok(format!("{path}: {size} bytes, {sector}-byte sectors"));
                if args[0] == "verify" {
                    verify_spots(&f, 0, size);
                    return Ok(());
                }
                match open_backend(path) {
                    Ok(_) => fail("a second exclusive open of the partition succeeded"),
                    Err(e) => ok(format!("a second exclusive open is refused: {e}")),
                }
                match OpenOptions::new().read(true).open(path) {
                    Ok(_) => note("a plain open for reading still works while it is held"),
                    Err(e) => note(format!("a plain open for reading fails while it is held: {e}")),
                }
                write_spots(&f, 0, size);
                flush_and_trim(&f, size / 4 / MIB * MIB);
                drop(f);
                let f = open_backend(path).map_err(|e| format!("open {path} again: {e}"))?;
                verify_spots(&f, 0, size);
                Ok(())
            }
            "excl" => {
                match open_backend(path) {
                    Ok(_) => fail(format!("{path} (mounted) opens exclusively")),
                    Err(e) => ok(format!("{path} (mounted) does not open exclusively: {e}")),
                }
                Ok(())
            }
            other => Err(format!("unknown command {other}")),
        }
    }
}
