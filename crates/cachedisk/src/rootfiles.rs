//! Files of the Linux and macOS services. The service runs as root and does what they say, so only root may
//! be able to change them.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

pub(crate) fn must_be_root() -> Result<(), String> {
    extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: takes nothing and cannot fail.
    match unsafe { geteuid() } {
        0 => Ok(()),
        _ => Err("the service is managed as root (sudo)".into()),
    }
}

/// Fails if someone other than root can change the file or a folder above it. That goes for folders like
/// /tmp too: others cannot replace our files there, but the service has no business in them.
pub(crate) fn check_root_only(p: &Path, what: &str) -> Result<(), String> {
    for at in p.ancestors() {
        let m = fs::metadata(at).map_err(|e| format!("{}: {e}", at.display()))?;
        let mode = m.permissions().mode() & 0o7777;
        if m.uid() != 0 || mode & 0o022 != 0 {
            return Err(format!(
                "{what} {} can be changed by someone other than root ({} is owned by uid {} with mode {mode:o}); the \
                 service runs as root, so keep it where only root can write",
                p.display(),
                at.display(),
                m.uid()
            ));
        }
    }
    Ok(())
}

/// Makes the folder if needed, and replaces the file: a reader never sees half of it, and a program that
/// runs from the old one is not disturbed.
pub(crate) fn write_atomic(path: &Path, text: &[u8], mode: u32) -> Result<(), String> {
    let dir = path.parent().ok_or_else(|| format!("{} has no folder", path.display()))?;
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let new = dir.join(format!(".{}.new", path.file_name().unwrap_or_default().to_string_lossy()));
    let write = || {
        let mut f = fs::File::create(&new)?;
        f.write_all(text)?;
        f.set_permissions(fs::Permissions::from_mode(mode))?;
        f.sync_all()?;
        fs::rename(&new, path)
    };
    write().map_err(|e| {
        let _ = fs::remove_file(&new);
        format!("cannot write {}: {e}", path.display())
    })
}

/// Copies this program to `bin`; false if it runs from there.
pub(crate) fn install_program(bin: &Path) -> Result<bool, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this program's path: {e}"))?;
    if fs::canonicalize(&exe).ok() == fs::canonicalize(bin).ok() {
        return Ok(false);
    }
    let program = fs::read(&exe).map_err(|e| format!("cannot read {}: {e}", exe.display()))?;
    write_atomic(bin, &program, 0o755)?;
    println!("Copied the program to {}.", bin.display());
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_only_paths() {
        // The root folder is root's; a fresh temporary folder is not.
        assert!(check_root_only(Path::new("/"), "x").is_ok());
        let dir = std::env::temp_dir().join(format!("cachedisk-rootfiles-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        let e = check_root_only(&dir, "the configuration").unwrap_err();
        assert!(e.contains("can be changed by someone other than root"), "{e}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn writes_whole_files() {
        let dir = std::env::temp_dir().join(format!("cachedisk-rootfiles-w-{}", std::process::id()));
        let p = dir.join("sub").join("f.txt");
        write_atomic(&p, b"one", 0o640).unwrap();
        write_atomic(&p, b"two", 0o640).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"two");
        assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o640);
        assert_eq!(fs::read_dir(p.parent().unwrap()).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }
}
