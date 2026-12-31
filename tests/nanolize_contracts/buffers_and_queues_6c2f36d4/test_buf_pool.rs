//! `BufPool`: which returned buffers it keeps and hands out again. A buffer
//! that comes from the pool shows by its capacity: it keeps the one it was
//! made with, where a fresh buffer has only what was asked for.

use cachedisk_engine::align::{AlignedBuf, BufPool};
use std::sync::Barrier;

pub fn tests() -> Vec<(&'static str, fn())> {
    vec![
        ("buffers_have_the_length_asked_for", buffers_have_the_length_asked_for),
        ("a_borrowed_buffer_returns_when_dropped", a_borrowed_buffer_returns_when_dropped),
        ("a_taken_buffer_returns_only_by_put", a_taken_buffer_returns_only_by_put),
        ("a_kept_buffer_is_handed_out_once", a_kept_buffer_is_handed_out_once),
        ("no_more_than_keep_buffers_are_kept", no_more_than_keep_buffers_are_kept),
        ("a_pool_that_keeps_none", a_pool_that_keeps_none),
        ("max_bytes_limits_the_capacity_kept", max_bytes_limits_the_capacity_kept),
        ("a_large_request_gets_the_kept_buffer_that_fits", a_large_request_gets_the_kept_buffer_that_fits),
        ("a_request_larger_than_every_kept_buffer", a_request_larger_than_every_kept_buffer),
        ("borrowed_buffers_do_not_overlap", borrowed_buffers_do_not_overlap),
        ("threads_share_a_pool", threads_share_a_pool),
    ]
}

const MIB: usize = 1 << 20;

fn buffers_have_the_length_asked_for() {
    let pool = BufPool::new(4, MIB);
    // Twice: the second round gets buffers that were used before.
    for _ in 0..2 {
        for len in [0, 1, 4096, 4097, 100_000, 3] {
            let mut b = pool.get(len);
            assert_eq!(b.len(), len);
            assert_eq!(b.as_ptr() as usize % 4096, 0);
            b.fill(0xa5);
            assert_eq!(b.iter().filter(|&&x| x == 0xa5).count(), len);
            drop(b);
            let b = pool.take(len);
            assert_eq!((b.len(), b.is_empty()), (len, len == 0));
            assert_eq!(b.as_ptr() as usize % 4096, 0);
            pool.put(b);
        }
    }
}

fn a_borrowed_buffer_returns_when_dropped() {
    let pool = BufPool::new(2, MIB);
    let b = pool.get(20_000);
    // Still borrowed, so this one is fresh.
    assert_eq!(pool.take(1).capacity(), 4096);
    drop(b);
    let again = pool.take(1);
    assert_eq!((again.len(), again.capacity()), (1, 20_480));
}

fn a_taken_buffer_returns_only_by_put() {
    let pool = BufPool::new(2, MIB);
    drop(pool.take(20_000));
    let fresh = pool.take(1);
    assert_eq!(fresh.capacity(), 4096);
    drop(fresh);
    pool.put(pool.take(20_000));
    assert_eq!(pool.take(1).capacity(), 20_480);
}

fn a_kept_buffer_is_handed_out_once() {
    let pool = BufPool::new(4, MIB);
    // A buffer the pool did not make is as good as one it did.
    pool.put(AlignedBuf::with_capacity(20_000));
    let first = pool.take(5);
    let second = pool.take(5);
    assert_eq!((first.len(), first.capacity()), (5, 20_480));
    assert_eq!((second.len(), second.capacity()), (5, 4096));
    pool.put(first);
    assert_eq!(pool.take(0).capacity(), 20_480);
}

fn no_more_than_keep_buffers_are_kept() {
    let pool = BufPool::new(2, MIB);
    // Twice: taking buffers makes room for others.
    for _ in 0..2 {
        for _ in 0..3 {
            pool.put(AlignedBuf::with_capacity(20_000));
        }
        let taken = [pool.take(1), pool.take(1), pool.take(1)];
        assert_eq!(taken.map(|b| b.capacity()), [20_480, 20_480, 4096]);
    }
}

fn a_pool_that_keeps_none() {
    let pool = BufPool::new(0, MIB);
    pool.put(AlignedBuf::with_capacity(20_000));
    drop(pool.get(20_000));
    let b = pool.take(10);
    assert_eq!((b.len(), b.capacity()), (10, 4096));
}

fn max_bytes_limits_the_capacity_kept() {
    let pool = BufPool::new(4, 16_384);
    // The capacity counts, not the length.
    pool.put(AlignedBuf::with_capacity(16_385));
    assert_eq!(pool.take(1).capacity(), 4096);
    drop(pool.get(16_385));
    assert_eq!(pool.take(1).capacity(), 4096);
    pool.put(AlignedBuf::with_capacity(16_384));
    assert_eq!(pool.take(1).capacity(), 16_384);
}

fn a_large_request_gets_the_kept_buffer_that_fits() {
    // Whichever was returned first, the large request leaves the small
    // buffer to the small request.
    for sizes in [[4096, 65_536], [65_536, 4096]] {
        let pool = BufPool::new(4, MIB);
        for size in sizes {
            pool.put(AlignedBuf::with_capacity(size));
        }
        let large = pool.take(65_536);
        let small = pool.take(4096);
        assert_eq!((large.len(), large.capacity()), (65_536, 65_536));
        assert_eq!((small.len(), small.capacity()), (4096, 4096));
    }
}

fn a_request_larger_than_every_kept_buffer() {
    let pool = BufPool::new(4, MIB);
    pool.put(AlignedBuf::zeroed(4096));
    let mut b = pool.get(200_000);
    assert_eq!(b.len(), 200_000);
    b[199_999] = 3;
    assert_eq!(b[199_999], 3);
    drop(b);
    // It is kept in turn, and serves a request of the same size.
    let b = pool.take(200_000);
    assert_eq!(b.len(), 200_000);
    assert!(b.capacity() >= 200_000);
}

fn borrowed_buffers_do_not_overlap() {
    let pool = BufPool::new(4, MIB);
    drop((pool.get(9000), pool.get(9000)));
    let mut bufs = [pool.get(9000), pool.get(9000), pool.get(9000)];
    for (i, b) in bufs.iter_mut().enumerate() {
        b.fill(i as u8 + 1);
    }
    for (i, b) in bufs.iter().enumerate() {
        assert_eq!(b.len(), 9000);
        assert!(b.iter().all(|&x| x == i as u8 + 1), "buffer {i} was written through another");
    }
}

fn threads_share_a_pool() {
    let pool = BufPool::new(2, MIB);
    let start = Barrier::new(4);
    let good: usize = std::thread::scope(|s| {
        let threads: Vec<_> = (1..=4u8)
            .map(|id| {
                let (pool, start) = (&pool, &start);
                s.spawn(move || {
                    start.wait();
                    let mut good = 0;
                    for round in 0..200 {
                        let len = 1 + round * 37;
                        let mut b = pool.get(len);
                        b.fill(id);
                        std::thread::yield_now();
                        good += (b.len() == len && b.iter().all(|&x| x == id)) as usize;
                    }
                    good
                })
            })
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).sum()
    });
    assert_eq!(good, 800);
}
