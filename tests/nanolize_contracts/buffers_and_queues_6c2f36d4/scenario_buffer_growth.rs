//! Lengths and capacities that a buffer reports, step by step.

use cachedisk_engine::align::{AlignedBuf, BufPool};

pub fn scenarios() -> Vec<(&'static str, fn() -> String)> {
    vec![
        ("set_len_one_past_the_capacity", set_len_one_past_the_capacity),
        ("set_len_far_past_the_capacity", set_len_far_past_the_capacity),
        ("extend_an_empty_buffer_piece_by_piece", extend_an_empty_buffer_piece_by_piece),
        ("resize_down_up_and_past_the_capacity", resize_down_up_and_past_the_capacity),
        ("clone_a_short_buffer_with_a_large_capacity", clone_a_short_buffer_with_a_large_capacity),
        ("take_grow_put_and_take_again", take_grow_put_and_take_again),
    ]
}

fn set_len_one_past_the_capacity() -> String {
    let mut b = AlignedBuf::zeroed(12_288);
    b.set_len(12_289);
    format!("{b:?}")
}

fn set_len_far_past_the_capacity() -> String {
    let mut b = AlignedBuf::zeroed(1);
    b.set_len(100_000);
    format!("{b:?}")
}

fn extend_an_empty_buffer_piece_by_piece() -> String {
    let mut b = AlignedBuf::new();
    let mut shown = vec![format!("{b:?}")];
    for i in 0..12u8 {
        b.extend_from_slice(&[i; 3000]);
        shown.push(format!("{b:?} first {} last {}", b[0], b[b.len() - 1]));
    }
    shown.join("\n")
}

fn resize_down_up_and_past_the_capacity() -> String {
    let mut b = AlignedBuf::zeroed(5000);
    b.fill(1);
    let mut shown = Vec::new();
    for len in [0, 5000, 8192, 8193, 1, 40_000] {
        b.resize_zeroed(len);
        shown.push(format!("{b:?} ones {}", b.iter().filter(|&&x| x == 1).count()));
        b.fill(1);
    }
    shown.join("\n")
}

fn clone_a_short_buffer_with_a_large_capacity() -> String {
    let mut b = AlignedBuf::with_capacity(100_000);
    b.extend_from_slice(b"short");
    let c = b.clone();
    format!("{b:?} {:?}\n{c:?} {:?}", &b[..], &c[..])
}

fn take_grow_put_and_take_again() -> String {
    let pool = BufPool::new(1, 1 << 20);
    let mut b = pool.take(10);
    let mut shown = vec![format!("{b:?}")];
    b.set_len(30_000);
    shown.push(format!("{b:?}"));
    pool.put(b);
    for _ in 0..2 {
        shown.push(format!("{:?}", pool.take(10)));
    }
    shown.join("\n")
}
