//! Heap buffers aligned for unbuffered I/O, and a pool of them.
//!
//! Windows requires the buffers of unbuffered file and raw disk I/O to be
//! aligned to the sector size; Linux O_DIRECT does too. Every buffer here
//! starts on a 4 KiB boundary.

use std::alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout};
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;
use std::sync::{Mutex, MutexGuard};

/// Unbuffered disk I/O (Windows, Linux O_DIRECT) needs buffers aligned to the sector size, at most 4 KiB.
pub const ALIGN: usize = 4096;

/// A byte buffer whose start is aligned to [`ALIGN`] bytes.
///
/// The allocation is zeroed when it is made, so every byte of the capacity is always initialized: changing
/// the length within the capacity is safe and costs nothing.
pub struct AlignedBuf {
    ptr: NonNull<u8>,
    len: usize,
    cap: usize,
}

// SAFETY: the allocation has one owner, and shared references only read it.
unsafe impl Send for AlignedBuf {}
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    /// Allocates nothing.
    pub const fn new() -> Self {
        // SAFETY: not null; aligned, and with capacity 0 never read through.
        let ptr = unsafe { NonNull::new_unchecked(ALIGN as *mut u8) };
        Self { ptr, len: 0, cap: 0 }
    }

    pub fn with_capacity(cap: usize) -> Self {
        if cap == 0 {
            return Self::new();
        }
        let layout = Layout::from_size_align(cap.next_multiple_of(ALIGN), ALIGN).expect("buffer size overflows");
        // SAFETY: the size is not 0.
        let Some(ptr) = NonNull::new(unsafe { alloc_zeroed(layout) }) else { handle_alloc_error(layout) };
        Self { ptr, len: 0, cap: layout.size() }
    }

    pub fn zeroed(len: usize) -> Self {
        let mut b = Self::with_capacity(len);
        b.len = len;
        b
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// Bytes beyond the old length hold whatever was last written there, or zeros.
    pub fn set_len(&mut self, len: usize) {
        if len > self.cap {
            let mut grown = Self::with_capacity(len.max(self.cap.saturating_mul(2)));
            grown.len = self.len;
            grown.copy_from_slice(self);
            *self = grown;
        }
        self.len = len;
    }

    /// Bytes beyond the old length become zeros.
    pub fn resize_zeroed(&mut self, len: usize) {
        let old = self.len.min(len);
        self.set_len(len);
        self[old..].fill(0);
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }

    pub fn extend_from_slice(&mut self, s: &[u8]) {
        let old = self.len;
        self.set_len(old + s.len());
        self[old..].copy_from_slice(s);
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        if self.cap > 0 {
            // SAFETY: with_capacity allocated it with this layout.
            unsafe { dealloc(self.ptr.as_ptr(), Layout::from_size_align_unchecked(self.cap, ALIGN)) }
        }
    }
}

// SAFETY (both): len <= cap, every byte of the capacity is initialized, and the borrow of self guards it.
impl Deref for AlignedBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl DerefMut for AlignedBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Default for AlignedBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for AlignedBuf {
    fn clone(&self) -> Self {
        let mut copy = Self::new();
        copy.extend_from_slice(self);
        copy
    }
}

impl fmt::Debug for AlignedBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AlignedBuf {{ len: {}, cap: {} }}", self.len, self.cap)
    }
}

/// Reuses buffers, so that large reads don't pay for allocations and page faults every time.
pub struct BufPool {
    free: Mutex<Vec<AlignedBuf>>,
    keep: usize,
    max_bytes: usize,
}

impl BufPool {
    /// Keeps up to `keep` returned buffers of at most `max_bytes` each.
    pub fn new(keep: usize, max_bytes: usize) -> Self {
        Self { free: Mutex::default(), keep, max_bytes }
    }

    fn free(&self) -> MutexGuard<'_, Vec<AlignedBuf>> {
        self.free.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `len` bytes of unspecified contents.
    pub fn get(&self, len: usize) -> PoolBuf<'_> {
        PoolBuf { pool: self, buf: self.take(len) }
    }

    /// Like [`BufPool::get`], but the caller gives the buffer back with [`BufPool::put`].
    pub fn take(&self, len: usize) -> AlignedBuf {
        let mut free = self.free();
        let fits = free.iter().position(|b| b.capacity() >= len);
        let reused = fits.map(|i| free.swap_remove(i)).or_else(|| free.pop());
        drop(free);
        let mut b = reused.unwrap_or_default();
        b.clear(); // growing then copies nothing
        b.set_len(len);
        b
    }

    pub fn put(&self, b: AlignedBuf) {
        if b.capacity() > self.max_bytes {
            return;
        }
        let mut free = self.free();
        if free.len() < self.keep {
            free.push(b);
        }
    }
}

/// Goes back to its [`BufPool`] when dropped.
pub struct PoolBuf<'a> {
    pool: &'a BufPool,
    buf: AlignedBuf,
}

impl Deref for PoolBuf<'_> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.buf
    }
}

impl DerefMut for PoolBuf<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.buf
    }
}

impl Drop for PoolBuf<'_> {
    fn drop(&mut self) {
        self.pool.put(std::mem::take(&mut self.buf));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_and_zeroed() {
        let mut b = AlignedBuf::zeroed(10_000);
        assert_eq!(b.as_ptr() as usize % ALIGN, 0);
        assert!(b.iter().all(|&x| x == 0));
        b[9_999] = 7;
        b.set_len(100_000);
        assert_eq!(b.as_ptr() as usize % ALIGN, 0);
        assert_eq!(b[9_999], 7);
        assert!(b[10_000..].iter().all(|&x| x == 0));
        b.resize_zeroed(5);
        b.resize_zeroed(10_000);
        assert_eq!(b[9_999], 0);
        b.clear();
        b.extend_from_slice(&[1, 2, 3]);
        assert_eq!(&b[..], &[1, 2, 3]);
        assert_eq!(b.clone()[..], b[..]);
    }

    #[test]
    fn an_empty_buffer_allocates_nothing() {
        let mut b = AlignedBuf::default();
        assert_eq!((b.len(), b.capacity()), (0, 0));
        assert_eq!(b.as_ptr() as usize % ALIGN, 0);
        assert!(b.is_empty());
        assert_eq!(b.clone().capacity(), 0);
        b.extend_from_slice(&[5; 10]);
        assert_eq!(b.as_ptr() as usize % ALIGN, 0);
        assert_eq!(&b[..], &[5; 10]);
        assert_eq!(b.capacity(), ALIGN);
        assert_eq!(AlignedBuf::with_capacity(0).capacity(), 0);
        assert_eq!(AlignedBuf::zeroed(0).capacity(), 0);
    }

    #[test]
    fn pool_reuses_buffers() {
        let pool = BufPool::new(2, 1 << 20);
        let p = {
            let mut a = pool.get(8192);
            a[0] = 1;
            a.as_ptr()
        };
        let b = pool.get(4096);
        assert_eq!(b.as_ptr(), p);
        assert_eq!(b.len(), 4096);
        assert_eq!(b.as_ptr() as usize % ALIGN, 0);
        let big = pool.get(2 << 20);
        assert_eq!(big.len(), 2 << 20);
    }
}
