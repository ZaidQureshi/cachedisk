//! CRC-32C (Castagnoli), the checksum of every on-disk structure.

const POLY: u32 = 0x82f6_3b78; // reflected 0x1EDC6F41

/// `TABLES[n][b]` is the CRC of byte `b` followed by `n` zero bytes (slicing-by-8).
static TABLES: [[u32; 256]; 8] = {
    let mut t = [[0; 256]; 8];
    let mut byte = 0;
    while byte < 256 {
        let mut c = byte as u32;
        let mut bits = 0;
        while bits < 64 {
            c = (c >> 1) ^ (POLY * (c & 1));
            bits += 1;
            if bits % 8 == 0 {
                t[bits / 8 - 1][byte] = c;
            }
        }
        byte += 1;
    }
    t
};

pub fn crc32c(data: &[u8]) -> u32 {
    update(0, data)
}

/// Continues a CRC: `update(crc32c(a), b)` is the CRC of `a` followed by `b`.
pub fn update(crc: u32, data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("sse4.2") {
        // SAFETY: the CPU supports SSE 4.2.
        return unsafe { update_sse42(crc, data) };
    }
    update_soft(crc, data)
}

fn update_soft(crc: u32, data: &[u8]) -> u32 {
    let t = &TABLES;
    let mut c = !crc;
    let words = data.chunks_exact(8);
    let tail = words.remainder();
    for w in words {
        let x = (u64::from_le_bytes(w.try_into().unwrap()) ^ c as u64).to_le_bytes();
        c = t[7][x[0] as usize]
            ^ t[6][x[1] as usize]
            ^ t[5][x[2] as usize]
            ^ t[4][x[3] as usize]
            ^ t[3][x[4] as usize]
            ^ t[2][x[5] as usize]
            ^ t[1][x[6] as usize]
            ^ t[0][x[7] as usize];
    }
    for &b in tail {
        c = t[0][(c as u8 ^ b) as usize] ^ (c >> 8);
    }
    !c
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
unsafe fn update_sse42(crc: u32, data: &[u8]) -> u32 {
    use std::arch::x86_64::{_mm_crc32_u64, _mm_crc32_u8};
    let words = data.chunks_exact(8);
    let tail = words.remainder();
    let mut c = !crc as u64;
    for w in words {
        c = _mm_crc32_u64(c, u64::from_le_bytes(w.try_into().unwrap()));
    }
    let mut c = c as u32;
    for &b in tail {
        c = _mm_crc32_u8(c, b);
    }
    !c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_values() {
        assert_eq!(crc32c(b""), 0);
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
        assert_eq!(update_soft(0, b"123456789"), 0xe306_9283);
        // RFC 3720 B.4: 32 bytes of zeros.
        assert_eq!(crc32c(&[0u8; 32]), 0x8a91_36aa);
        assert_eq!(crc32c(&[0xffu8; 32]), 0x62a8_ab43);
    }

    #[test]
    fn hardware_matches_software_and_chains() {
        let data: Vec<u8> = (0..10_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        for len in [0, 1, 7, 8, 9, 63, 64, 1000, 10_000] {
            assert_eq!(crc32c(&data[..len]), update_soft(0, &data[..len]), "len {len}");
        }
        let (a, b) = data.split_at(3333);
        assert_eq!(update(crc32c(a), b), crc32c(&data));
        assert_eq!(update_soft(update_soft(0, a), b), crc32c(&data));
    }
}
