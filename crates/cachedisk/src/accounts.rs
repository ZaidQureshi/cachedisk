//! Accounts as the system's database has them, those from LDAP or systemd-homed too, and which one asked
//! for a run as root.
#![cfg_attr(target_os = "macos", allow(dead_code))]

use std::ffi::{c_char, c_int, CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Account {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
}

#[repr(C)]
struct Passwd {
    name: *mut c_char,
    passwd: *mut c_char,
    uid: u32,
    gid: u32,
    #[cfg(target_os = "macos")]
    change: i64,
    #[cfg(target_os = "macos")]
    class: *mut c_char,
    gecos: *mut c_char,
    dir: *mut c_char,
    shell: *mut c_char,
    #[cfg(target_os = "macos")]
    expire: i64,
}

type Found = *mut *mut Passwd;

extern "C" {
    fn getpwuid_r(uid: u32, pwd: *mut Passwd, buf: *mut c_char, len: usize, found: Found) -> c_int;
    fn getpwnam_r(name: *const c_char, pwd: *mut Passwd, buf: *mut c_char, len: usize, found: Found) -> c_int;
}

/// `get` is one of the calls above, given what follows its key.
fn look_up(get: impl Fn(*mut Passwd, *mut c_char, usize, Found) -> c_int) -> Result<Option<Account>, String> {
    /// The buffer is too small, on Linux and macOS.
    const ERANGE: c_int = 34;
    // SAFETY: null pointers and zeros are a valid Passwd.
    let mut pwd: Passwd = unsafe { std::mem::zeroed() };
    let mut found = ptr::null_mut();
    let mut buf: Vec<c_char> = vec![0; 1024];
    loop {
        match get(&mut pwd, buf.as_mut_ptr(), buf.len(), &mut found) {
            0 => break,
            ERANGE if buf.len() < 1 << 20 => buf = vec![0; buf.len() * 4],
            e => return Err(format!("cannot read the account database: {}", std::io::Error::from_raw_os_error(e))),
        }
    }
    if found.is_null() {
        return Ok(None);
    }
    let text = |s: *mut c_char| {
        if s.is_null() {
            return String::new();
        }
        // SAFETY: a string of an account that was found: it ends in a NUL and lies in `buf`.
        unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned()
    };
    Ok(Some(Account { name: text(pwd.name), uid: pwd.uid, gid: pwd.gid, home: text(pwd.dir).into() }))
}

pub(crate) fn by_uid(uid: u32) -> Result<Option<Account>, String> {
    // SAFETY: look_up passes valid pointers and the buffer's length.
    look_up(|pwd, buf, len, found| unsafe { getpwuid_r(uid, pwd, buf, len, found) })
}

pub(crate) fn by_name(name: &str) -> Result<Option<Account>, String> {
    let Ok(name) = CString::new(name) else { return Ok(None) };
    // SAFETY: as in by_uid, and the name ends in a NUL.
    look_up(|pwd, buf, len, found| unsafe { getpwnam_r(name.as_ptr(), pwd, buf, len, found) })
}

/// Who asked for this run as root, by pkexec or sudo. For root's runs only: anyone else can set these
/// variables too.
pub(crate) fn asker_uid() -> Option<u32> {
    let uid = std::env::var("PKEXEC_UID").or_else(|_| std::env::var("SUDO_UID")).ok()?;
    uid.trim().parse().ok().filter(|&uid| uid != 0)
}

pub(crate) fn through_pkexec() -> bool {
    std::env::var_os("PKEXEC_UID").is_some()
}

/// Whether pkexec asked with cachedisk's own prompt, which says what the command does. It does so only for
/// the packaged program with its polkit actions; others get a generic prompt that may cut the command short.
pub(crate) fn own_prompt() -> bool {
    std::env::current_exe().is_ok_and(|p| p == Path::new("/usr/bin/cachedisk"))
        && Path::new("/usr/share/polkit-1/actions/io.github.zaidqureshi.cachedisk.policy").is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_is_found_by_uid_and_name() {
        let root = by_uid(0).unwrap().expect("uid 0");
        assert_eq!((root.uid, root.gid), (0, 0));
        assert_eq!(by_name(&root.name).unwrap().unwrap().uid, 0);
        assert_eq!(by_name("no-such-account-cachedisk-test").unwrap(), None);
        assert_eq!(by_name("a\0b").unwrap(), None);
        // Not every uid has an account.
        assert_eq!(by_uid(3_999_999_999).unwrap(), None);
    }
}
