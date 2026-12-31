//! `AlignedBuf`: where its bytes start, what they hold, and how its length
//! and capacity change.

use cachedisk_engine::align::{AlignedBuf, ALIGN};
use std::panic::{catch_unwind, AssertUnwindSafe};

pub fn tests() -> Vec<(&'static str, fn())> {
    vec![
        ("new_buffer_is_empty_and_has_no_capacity", new_buffer_is_empty_and_has_no_capacity),
        ("new_buffer_can_be_a_static", new_buffer_can_be_a_static),
        ("capacity_is_rounded_up_to_the_alignment", capacity_is_rounded_up_to_the_alignment),
        ("zeroed_has_the_length_and_only_zeros", zeroed_has_the_length_and_only_zeros),
        ("every_allocation_starts_on_a_4_kib_boundary", every_allocation_starts_on_a_4_kib_boundary),
        ("set_len_within_the_capacity_keeps_the_bytes", set_len_within_the_capacity_keeps_the_bytes),
        ("set_len_past_the_capacity_moves_the_bytes_along", set_len_past_the_capacity_moves_the_bytes_along),
        ("resize_zeroed_clears_bytes_written_before", resize_zeroed_clears_bytes_written_before),
        ("resize_zeroed_past_the_capacity", resize_zeroed_past_the_capacity),
        ("extend_appends_within_and_past_the_capacity", extend_appends_within_and_past_the_capacity),
        ("clear_keeps_the_capacity_for_the_next_use", clear_keeps_the_capacity_for_the_next_use),
        ("a_clone_has_its_own_bytes", a_clone_has_its_own_bytes),
        ("debug_shows_length_and_capacity", debug_shows_length_and_capacity),
        ("a_buffer_moves_to_another_thread", a_buffer_moves_to_another_thread),
        ("a_size_that_overflows_panics", a_size_that_overflows_panics),
        ("a_failed_growth_leaves_the_buffer_as_it_was", a_failed_growth_leaves_the_buffer_as_it_was),
    ]
}

/// `len` bytes that differ from their neighbours and are never zero.
fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8 + 1).collect()
}

fn is_aligned(b: &AlignedBuf) -> bool {
    b.as_ptr() as usize % 4096 == 0
}

/// The message of the panic that `f` must end with.
fn panic_message(f: impl FnOnce()) -> String {
    let payload = catch_unwind(AssertUnwindSafe(f)).expect_err("the call must panic");
    match payload.downcast::<String>() {
        Ok(s) => *s,
        Err(p) => p.downcast_ref::<&str>().expect("a panic with a text").to_string(),
    }
}

fn new_buffer_is_empty_and_has_no_capacity() {
    for b in [AlignedBuf::new(), AlignedBuf::default(), AlignedBuf::with_capacity(0), AlignedBuf::zeroed(0)] {
        assert_eq!((b.len(), b.capacity(), b.is_empty()), (0, 0, true));
        assert_eq!(&b[..], &[] as &[u8]);
        assert!(is_aligned(&b));
    }
}

fn new_buffer_can_be_a_static() {
    static EMPTY: AlignedBuf = AlignedBuf::new();
    assert_eq!((EMPTY.len(), EMPTY.capacity()), (0, 0));
    let mut b = EMPTY.clone();
    assert_eq!((b.len(), b.capacity()), (0, 0));
    b.extend_from_slice(b"abc");
    assert_eq!(&b[..], b"abc");
    assert!(EMPTY.is_empty());
}

fn capacity_is_rounded_up_to_the_alignment() {
    assert_eq!(ALIGN, 4096);
    for (asked, got) in [(1, 4096), (4095, 4096), (4096, 4096), (4097, 8192), (8192, 8192), (1_000_000, 1_003_520)] {
        let b = AlignedBuf::with_capacity(asked);
        assert_eq!((b.len(), b.capacity(), b.is_empty()), (0, got, true), "with_capacity({asked})");
        let b = AlignedBuf::zeroed(asked);
        assert_eq!((b.len(), b.capacity(), b.is_empty()), (asked, got, false), "zeroed({asked})");
    }
}

fn zeroed_has_the_length_and_only_zeros() {
    for len in [1, 4095, 4096, 4097, 70_000] {
        // Leaves memory behind that is not zero, for the allocator to reuse.
        let mut dirty = AlignedBuf::zeroed(len);
        dirty.fill(0xff);
        drop(dirty);
        let b = AlignedBuf::zeroed(len);
        assert_eq!(b.len(), len);
        assert!(b.iter().all(|&x| x == 0), "zeroed({len}) holds a byte that is not zero");
    }
}

fn every_allocation_starts_on_a_4_kib_boundary() {
    // All of them are alive at once, so no two share an address.
    let mut all: Vec<AlignedBuf> = [1, 2, 511, 4095, 4096, 4097, 12_289, 100_000].map(AlignedBuf::zeroed).into();
    let copies: Vec<AlignedBuf> = all.to_vec();
    all.extend(copies);
    assert_eq!(all.len(), 16);
    for b in &mut all {
        assert!(is_aligned(b), "{} bytes", b.len());
        let grown = b.capacity() + 1;
        b.set_len(grown);
        assert_eq!(b.len(), grown);
        assert!(is_aligned(b), "grown to {grown} bytes");
    }
}

fn set_len_within_the_capacity_keeps_the_bytes() {
    let mut b = AlignedBuf::with_capacity(4096);
    let start = b.as_ptr();
    // Never written: zeros.
    b.set_len(4096);
    assert!(b.iter().all(|&x| x == 0));
    let want = pattern(4096);
    b.copy_from_slice(&want);
    b.set_len(3);
    assert_eq!(&b[..], &[1, 2, 3]);
    b.set_len(0);
    assert!(b.is_empty());
    // The bytes past a shorter length are still there.
    b.set_len(4096);
    assert_eq!(&b[..], &want[..]);
    // The same allocation all along.
    assert_eq!((b.as_ptr(), b.capacity()), (start, 4096));
}

fn set_len_past_the_capacity_moves_the_bytes_along() {
    let want = pattern(4096);
    let mut b = AlignedBuf::zeroed(4096);
    b.copy_from_slice(&want);
    b.set_len(4097);
    assert_eq!(b.len(), 4097);
    assert!(b.capacity() >= 4097);
    assert_eq!(&b[..4096], &want[..]);
    assert_eq!(b[4096], 0);
    b.set_len(300_000);
    assert_eq!(b.len(), 300_000);
    assert!(b.capacity() >= 300_000);
    assert_eq!(&b[..4096], &want[..]);
    assert!(b[4096..].iter().all(|&x| x == 0));
}

fn resize_zeroed_clears_bytes_written_before() {
    let mut b = AlignedBuf::zeroed(10);
    b.copy_from_slice(&[9; 10]);
    b.resize_zeroed(4);
    assert_eq!(&b[..], &[9; 4]);
    b.resize_zeroed(4);
    assert_eq!(&b[..], &[9; 4]);
    b.resize_zeroed(10);
    assert_eq!(&b[..], &[9, 9, 9, 9, 0, 0, 0, 0, 0, 0]);
    b.resize_zeroed(0);
    assert!(b.is_empty());
    b.resize_zeroed(2);
    assert_eq!(&b[..], &[0, 0]);
}

fn resize_zeroed_past_the_capacity() {
    let mut b = AlignedBuf::zeroed(4096);
    b.fill(7);
    b.resize_zeroed(4000);
    b.resize_zeroed(9000);
    assert_eq!(b.len(), 9000);
    assert!(b[..4000].iter().all(|&x| x == 7));
    assert!(b[4000..].iter().all(|&x| x == 0));
}

fn extend_appends_within_and_past_the_capacity() {
    let mut b = AlignedBuf::new();
    b.extend_from_slice(&[]);
    assert_eq!((b.len(), b.capacity()), (0, 0));
    let mut want = Vec::new();
    // Up to the capacity, exactly full, one byte past it, and far past it.
    for n in [1, 4094, 1, 1, 0, 50_000] {
        let piece = pattern(n);
        b.extend_from_slice(&piece);
        want.extend_from_slice(&piece);
        assert_eq!(b.len(), want.len());
        assert!(b.capacity() >= b.len());
        assert!(b[..] == want[..], "wrong bytes after {} in all", want.len());
    }
    // After a shorter length the next piece starts there.
    b.set_len(2);
    b.extend_from_slice(&[40, 41]);
    assert_eq!(&b[..], &[1, 1, 40, 41]);
}

fn clear_keeps_the_capacity_for_the_next_use() {
    let mut b = AlignedBuf::zeroed(10_000);
    let start = b.as_ptr();
    b.clear();
    assert_eq!((b.len(), b.capacity(), b.is_empty()), (0, 12_288, true));
    b.clear();
    assert_eq!((b.len(), b.capacity()), (0, 12_288));
    b.extend_from_slice(&[5; 12_288]);
    assert_eq!((b.as_ptr(), b.len(), b.capacity()), (start, 12_288, 12_288));
    assert!(b.iter().all(|&x| x == 5));
}

fn a_clone_has_its_own_bytes() {
    let want = pattern(5000);
    let mut a = AlignedBuf::new();
    a.extend_from_slice(&want);
    let mut c = a.clone();
    assert_eq!(c.len(), 5000);
    assert!(is_aligned(&c));
    assert_eq!(&c[..], &want[..]);
    c[0] = 200;
    a[1] = 201;
    assert_eq!((a[0], a[1]), (1, 201));
    assert_eq!((c[0], c[1]), (200, 2));
    drop(a);
    assert_eq!(&c[1..], &want[1..]);
}

fn debug_shows_length_and_capacity() {
    let mut b = AlignedBuf::new();
    assert_eq!(format!("{b:?}"), "AlignedBuf { len: 0, cap: 0 }");
    b.extend_from_slice(b"xyz");
    assert_eq!(format!("{b:?}"), "AlignedBuf { len: 3, cap: 4096 }");
    b.clear();
    assert_eq!(format!("{b:?}"), "AlignedBuf { len: 0, cap: 4096 }");
}

fn a_buffer_moves_to_another_thread() {
    let mut b = AlignedBuf::zeroed(3);
    b[2] = 1;
    let b = std::thread::spawn(move || {
        b[0] = 8;
        b.extend_from_slice(&[4]);
        b
    })
    .join()
    .unwrap();
    assert_eq!(&b[..], &[8, 0, 1, 4]);
}

fn a_size_that_overflows_panics() {
    // Rounded up to the alignment, this is more than an allocation may have.
    let too_big = isize::MAX as usize;
    for text in [
        panic_message(|| drop(AlignedBuf::with_capacity(too_big))),
        panic_message(|| drop(AlignedBuf::zeroed(too_big))),
        panic_message(|| AlignedBuf::new().set_len(too_big)),
    ] {
        assert!(text.contains("buffer size overflows"), "{text}");
    }
}

fn a_failed_growth_leaves_the_buffer_as_it_was() {
    let mut b = AlignedBuf::new();
    b.extend_from_slice(b"kept");
    let text = panic_message(|| b.resize_zeroed(isize::MAX as usize));
    assert!(text.contains("buffer size overflows"), "{text}");
    assert_eq!((&b[..], b.capacity()), (&b"kept"[..], 4096));
    b.extend_from_slice(b"!");
    assert_eq!(&b[..], b"kept!");
}
