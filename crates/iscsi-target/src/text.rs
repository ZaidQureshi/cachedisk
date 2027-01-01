//! Text data segments (RFC 7143, section 6): `key=value` pairs, each ended by a NUL.

/// Skips what has no `=`.
pub fn parse(data: &[u8]) -> Vec<(String, String)> {
    let pair = |kv| String::from_utf8_lossy(kv).split_once('=').map(|(k, v)| (k.to_string(), v.to_string()));
    data.split(|&b| b == 0).filter_map(pair).collect()
}

pub fn encode<K: AsRef<str>, V: AsRef<str>>(pairs: &[(K, V)]) -> Vec<u8> {
    pairs.iter().flat_map(|(k, v)| format!("{}={}\0", k.as_ref(), v.as_ref()).into_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let pairs = vec![
            ("InitiatorName".to_string(), "iqn.1991-05.com.microsoft:pc1".to_string()),
            ("SessionType".to_string(), "Normal".to_string()),
        ];
        let enc = encode(&pairs);
        assert_eq!(parse(&enc), pairs);
    }

    #[test]
    fn tolerates_garbage() {
        let parsed = parse(b"A=1\0junk\0\0B=x=y\0");
        assert_eq!(parsed, vec![("A".into(), "1".into()), ("B".into(), "x=y".into())]);
    }
}
