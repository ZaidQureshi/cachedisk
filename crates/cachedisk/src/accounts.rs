//! Linux and macOS accounts: an account's name, uid, group and home folder
//! from the system's account database (`getpwuid_r`, `getpwnam_r`, so that
//! accounts from LDAP or systemd-homed are found too), and which account
//! asked for a run as root.

// macOS only checks who may use a drive's control channel, for now.
#![cfg_attr(target_os = "macos", allow(dead_code))]

use std::ffi::{c_char, c_int, CStr, CString};
use std::path::{Path, PathBuf};

/// An account, as the system's account database has it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Account {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct Passwd {
    name: *mut c_char,
    passwd: *mut c_char,
    uid: u32,
    gid: u32,
    gecos: *mut c_char,
    dir: *mut c_char,
    shell: *mut c_char,
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct Passwd {
    name: *mut c_char,
    passwd: *mut c_char,
    uid: u32,
    gid: u32,
    change: i64,
    class: *mut c_char,
    gecos: *mut c_char,
    dir: *mut c_char,
    shell: *mut c_char,
    expire: i64,
}

extern "C" {
    fn getpwuid_r(uid: u32, pwd: *mut Passwd, buf: *mut c_char, len: usize, result: *mut *mut Passwd) -> c_int;
    fn getpwnam_r(
        name: *const c_char,
        pwd: *mut Passwd,
        buf: *mut c_char,
        len: usize,
        result: *mut *mut Passwd,
    ) -> c_int;
}

/// ERANGE on Linux and macOS: the buffer is too small.
const ERANGE: c_int = 34;

/// Calls `getpwuid_r` or `getpwnam_r` with a growing buffer.
fn look(call: impl Fn(*mut Passwd, *mut c_char, usize, *mut *mut Passwd) -> c_int) -> Result<Option<Account>, String> {
    let mut len = 1024;
    loop {
        let mut buf = vec![0 as c_char; len];
        // SAFETY: all-zero is a valid Passwd (null pointers and zeros);
        // the call fills it in.
        let mut pwd: Passwd = unsafe { std::mem::zeroed() };
        let mut result = std::ptr::null_mut();
        let r = call(&mut pwd, buf.as_mut_ptr(), buf.len(), &mut result);
        if r == ERANGE && len < 1 << 20 {
            len *= 4;
            continue;
        }
        if r != 0 {
            return Err(format!("cannot read the account database: {}", std::io::Error::from_raw_os_error(r)));
        }
        if result.is_null() {
            return Ok(None);
        }
        // SAFETY: on success the strings point into `buf`, NUL-terminated,
        // and stay valid while it lives.
        let text = |p: *mut c_char| {
            if p.is_null() {
                String::new()
            } else {
                unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
            }
        };
        return Ok(Some(Account {
            name: text(pwd.name),
            uid: pwd.uid,
            gid: pwd.gid,
            home: PathBuf::from(text(pwd.dir)),
        }));
    }
}

/// The account with this uid, if there is one.
pub(crate) fn by_uid(uid: u32) -> Result<Option<Account>, String> {
    // SAFETY: valid pointers and the buffer's length, from look().
    look(|pwd, buf, len, result| unsafe { getpwuid_r(uid, pwd, buf, len, result) })
}

/// The account with this name, if there is one.
pub(crate) fn by_name(name: &str) -> Result<Option<Account>, String> {
    let Ok(c) = CString::new(name) else { return Ok(None) };
    // SAFETY: a NUL-terminated name, valid pointers and the buffer's length.
    look(|pwd, buf, len, result| unsafe { getpwnam_r(c.as_ptr(), pwd, buf, len, result) })
}

/// The uid that asked for this run as root: pkexec says it in PKEXEC_UID,
/// sudo in SUDO_UID. Only root's runs ask: pkexec and sudo set these
/// themselves, and anyone else who can set them is root already.
pub(crate) fn asker_uid() -> Option<u32> {
    ["PKEXEC_UID", "SUDO_UID"]
        .iter()
        .find_map(|k| std::env::var(k).ok())
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|&uid| uid != 0)
}

/// Whether this run came through pkexec.
pub(crate) fn through_pkexec() -> bool {
    std::env::var_os("PKEXEC_UID").is_some()
}

/// Where the packages put cachedisk, and its polkit actions. pkexec asks
/// with a command's own password prompt, which says what the command does,
/// only for this program with that file in place. Any other copy (one run
/// from the release archive, say) gets polkit's generic prompt, which names
/// the program and may cut its command line short.
const PACKAGED: &str = "/usr/bin/cachedisk";
const ACTIONS: &str = "/usr/share/polkit-1/actions/io.github.zaidqureshi.cachedisk.policy";

/// Whether pkexec asked with cachedisk's own prompt (see PACKAGED).
pub(crate) fn own_prompt() -> bool {
    std::env::current_exe().is_ok_and(|p| p == Path::new(PACKAGED)) && Path::new(ACTIONS).is_file()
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
