use std::io;

/// Fills `buf` with the operating system's cryptographically secure random bytes.
#[cfg(unix)]
pub fn fill(buf: &mut [u8]) -> io::Result<()> {
    io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, buf)
}

/// Fills `buf` with the operating system's cryptographically secure random bytes.
#[cfg(windows)]
pub fn fill(buf: &mut [u8]) -> io::Result<()> {
    use std::ffi::c_void;

    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 2;

    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptGenRandom(alg: *mut c_void, buf: *mut u8, len: u32, flags: u32) -> i32;
    }

    for chunk in buf.chunks_mut(1 << 20) {
        let (ptr, len) = (chunk.as_mut_ptr(), chunk.len() as u32);
        // SAFETY: `ptr` is valid for `len` bytes.
        let status = unsafe { BCryptGenRandom(std::ptr::null_mut(), ptr, len, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
        if status != 0 {
            return Err(io::Error::other(format!("BCryptGenRandom failed with status {status:#x}")));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn fills_with_varied_bytes() {
        let mut a = [0u8; 64];
        let mut b = [0u8; 64];
        super::fill(&mut a).unwrap();
        super::fill(&mut b).unwrap();
        assert_ne!(a, b);
        assert!(a.iter().any(|&x| x != 0));
    }
}
