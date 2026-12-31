//! One-way CHAP with MD5 (RFC 1994; RFC 7143, 12.1.3).

use crate::md5::md5;
use std::fmt;

#[derive(Clone)]
pub struct ChapCredentials {
    pub user: String,
    pub secret: Vec<u8>,
}

impl fmt::Debug for ChapCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChapCredentials").field("user", &self.user).field("secret", &"<hidden>").finish()
    }
}

pub fn response(id: u8, secret: &[u8], challenge: &[u8]) -> [u8; 16] {
    md5(&[&[id], secret, challenge].concat())
}

pub fn encode_hex(b: &[u8]) -> String {
    b.iter().fold("0x".to_string(), |hex, x| hex + &format!("{x:02x}"))
}

/// Decodes `0x` hex, where an odd number of digits implies a leading zero, or `0b` base64 (RFC 7143, 6.1).
pub fn decode_binary(v: &str) -> Option<Vec<u8>> {
    let (prefix, digits) = v.trim().split_at_checked(2)?;
    let bytes = match prefix {
        "0x" | "0X" => digits
            .as_bytes()
            .rchunks(2)
            .rev()
            .map(|pair| pair.iter().try_fold(0, |n, &c| Some(n << 4 | (c as char).to_digit(16)? as u8)))
            .collect(),
        "0b" | "0B" => decode_base64(digits.trim_end_matches('=').as_bytes()),
        _ => None,
    };
    bytes.filter(|b| !b.is_empty())
}

fn decode_base64(digits: &[u8]) -> Option<Vec<u8>> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    if digits.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::new();
    for chunk in digits.chunks(4) {
        let mut bits = 0;
        for c in chunk {
            bits = bits << 6 | ALPHABET.iter().position(|a| a == c)? as u32;
        }
        bits <<= 6 * (4 - chunk.len());
        out.extend_from_slice(&bits.to_be_bytes()[1..chunk.len()]);
    }
    Some(out)
}

/// Compares in time that does not depend on where the inputs differ.
pub fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_values() {
        assert_eq!(decode_binary("0x00ff10"), Some(vec![0, 255, 16]));
        assert_eq!(decode_binary("0XABC"), Some(vec![0x0a, 0xbc]));
        assert_eq!(decode_binary("0bAAEC/w=="), Some(vec![0, 1, 2, 255]));
        assert_eq!(decode_binary("0bAAEC/w"), Some(vec![0, 1, 2, 255]));
        assert_eq!(decode_binary("0x"), None);
        assert_eq!(decode_binary("0xzz"), None);
        assert_eq!(decode_binary("1234"), None);
        assert_eq!(encode_hex(&[0, 1, 0xab]), "0x0001ab");
        assert_eq!(decode_binary(&encode_hex(&[9; 16])), Some(vec![9; 16]));
    }

    #[test]
    fn response_matches_a_known_exchange() {
        // MD5(0x01 || "secret" || 16 bytes 0..15).
        let challenge: Vec<u8> = (0..16).collect();
        let mut input = vec![1u8];
        input.extend_from_slice(b"secret");
        input.extend_from_slice(&challenge);
        assert_eq!(response(1, b"secret", &challenge), crate::md5::md5(&input));
        assert!(same(&[1, 2], &[1, 2]));
        assert!(!same(&[1, 2], &[1, 3]));
        assert!(!same(&[1], &[1, 2]));
    }

    #[test]
    fn debug_hides_the_secret() {
        let c = ChapCredentials { user: "u".into(), secret: b"hunter2hunter2".to_vec() };
        assert!(!format!("{c:?}").contains("hunter2"));
    }
}
