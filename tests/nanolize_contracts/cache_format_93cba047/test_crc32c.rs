//! CRC-32C: the checksum of every header, log record and saved cache map.

use cachedisk_engine::crc32c::{crc32c, update};

/// CRC-32C one bit at a time, straight from its definition.
fn by_bits(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0x82f6_3b78 } else { c >> 1 };
        }
    }
    !c
}

fn sample(len: usize) -> Vec<u8> {
    (0..len as u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 11) as u8).collect()
}

fn published_check_values() {
    assert_eq!(crc32c(b""), 0);
    assert_eq!(crc32c(b"a"), 0xc1d0_4330);
    assert_eq!(crc32c(b"123456789"), 0xe306_9283);
    // RFC 3720 B.4.
    assert_eq!(crc32c(&[0u8; 32]), 0x8a91_36aa);
    assert_eq!(crc32c(&[0xffu8; 32]), 0x62a8_ab43);
    let up: Vec<u8> = (0..32).collect();
    let down: Vec<u8> = (0..32).rev().collect();
    assert_eq!(crc32c(&up), 0x46dd_794e);
    assert_eq!(crc32c(&down), 0x113f_db5c);
}

fn every_short_length_and_alignment() {
    let data = sample(80);
    for start in 0..8 {
        for end in start..=data.len() {
            assert_eq!(crc32c(&data[start..end]), by_bits(&data[start..end]), "bytes {start}..{end}");
        }
    }
    let block = sample(4092);
    assert_eq!(crc32c(&block), by_bits(&block));
}

fn a_crc_continues_over_any_split() {
    let data = sample(61);
    let whole = by_bits(&data);
    for cut in 0..=data.len() {
        let (a, b) = data.split_at(cut);
        assert_eq!(update(crc32c(a), b), whole, "cut at {cut}");
    }
    // Byte by byte, with empty pieces in between.
    let mut c = 0;
    for b in &data {
        c = update(c, &[]);
        c = update(c, &[*b]);
    }
    assert_eq!(c, whole);
}

fn updating_with_nothing_keeps_the_crc() {
    for c in [0, 1, 0xe306_9283, u32::MAX] {
        assert_eq!(update(c, &[]), c);
    }
}

pub fn tests() -> Vec<(&'static str, fn())> {
    vec![
        ("published_check_values", published_check_values),
        ("every_short_length_and_alignment", every_short_length_and_alignment),
        ("a_crc_continues_over_any_split", a_crc_continues_over_any_split),
        ("updating_with_nothing_keeps_the_crc", updating_with_nothing_keeps_the_crc),
    ]
}
