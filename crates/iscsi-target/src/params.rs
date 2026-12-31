//! Negotiation of the operational parameters (RFC 7143, sections 6 and 13).

use std::ops::RangeInclusive;

/// What this target would like. Lengths are in bytes, times in seconds.
#[derive(Clone, Debug)]
pub struct Prefs {
    pub initial_r2t: bool,
    pub immediate_data: bool,
    pub max_burst_length: u32,
    pub first_burst_length: u32,
    pub max_outstanding_r2t: u32,
    pub default_time2wait: u32,
    pub default_time2retain: u32,
    /// The largest data segment this target accepts; declared, not negotiated.
    pub max_recv_data_segment_length: u32,
    /// Above 1, an initiator may add connections to a session (MC/S).
    pub max_connections: u32,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            initial_r2t: false,
            immediate_data: true,
            max_burst_length: (16 << 20) - 1024,
            first_burst_length: 256 << 10,
            max_outstanding_r2t: 16,
            default_time2wait: 2,
            default_time2retain: 0,
            max_recv_data_segment_length: 256 << 10,
            max_connections: 1,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Params {
    pub initial_r2t: bool,
    pub immediate_data: bool,
    pub max_burst_length: u32,
    pub first_burst_length: u32,
    pub max_outstanding_r2t: u32,
    pub data_pdu_in_order: bool,
    pub data_sequence_in_order: bool,
    pub default_time2wait: u32,
    pub default_time2retain: u32,
    pub error_recovery_level: u32,
    pub max_connections: u32,
    /// The largest data segment the initiator accepts.
    pub initiator_mrdsl: u32,
    /// The largest data segment we accept.
    pub target_mrdsl: u32,
}

impl Params {
    pub fn rfc_defaults(target_mrdsl: u32) -> Self {
        Params {
            initial_r2t: true,
            immediate_data: true,
            max_burst_length: 256 << 10,
            first_burst_length: 64 << 10,
            max_outstanding_r2t: 1,
            data_pdu_in_order: true,
            data_sequence_in_order: true,
            default_time2wait: 2,
            default_time2retain: 20,
            error_recovery_level: 0,
            max_connections: 1,
            initiator_mrdsl: 8192,
            target_mrdsl,
        }
    }

    /// Restores what must hold between the values, after negotiation.
    pub fn finalize(&mut self) {
        self.first_burst_length = self.first_burst_length.min(self.max_burst_length);
        self.max_outstanding_r2t = self.max_outstanding_r2t.max(1);
    }
}

fn parse_num(v: &str) -> Option<u64> {
    let v = v.trim();
    match v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => v.parse().ok(),
    }
}

/// Stores what `agree` makes of the initiator's offer; `None` if the offer is not valid.
fn number(slot: &mut u32, val: &str, valid: RangeInclusive<u64>, agree: impl Fn(u32) -> u32) -> Option<String> {
    let offer = parse_num(val).filter(|n| valid.contains(n))?;
    *slot = agree(offer as u32);
    Some(slot.to_string())
}

fn flag(slot: &mut bool, val: &str, agree: impl Fn(bool) -> bool) -> Option<String> {
    *slot = agree(match val.trim() {
        "Yes" => true,
        "No" => false,
        _ => return None,
    });
    Some(if *slot { "Yes" } else { "No" }.into())
}

/// Settles one key the initiator offers, and returns the value to answer. `None`: the key is a
/// declaration, which takes no answer.
pub fn negotiate(p: &mut Params, prefs: &Prefs, key: &str, val: &str) -> Option<String> {
    const LENGTHS: RangeInclusive<u64> = 512..=0xff_ffff;
    const COUNTS: RangeInclusive<u64> = 1..=65535;
    const SECONDS: RangeInclusive<u64> = 0..=3600;
    let answer = match key {
        "HeaderDigest" | "DataDigest" => val.split(',').any(|v| v.trim() == "None").then(|| "None".into()),
        "MaxConnections" => number(&mut p.max_connections, val, COUNTS, |n| n.min(prefs.max_connections.max(1))),
        "InitialR2T" => flag(&mut p.initial_r2t, val, |b| b || prefs.initial_r2t),
        "ImmediateData" => flag(&mut p.immediate_data, val, |b| b && prefs.immediate_data),
        "MaxBurstLength" => number(&mut p.max_burst_length, val, LENGTHS, |n| n.min(prefs.max_burst_length)),
        "FirstBurstLength" => number(&mut p.first_burst_length, val, LENGTHS, |n| n.min(prefs.first_burst_length)),
        "MaxOutstandingR2T" => number(&mut p.max_outstanding_r2t, val, COUNTS, |n| n.min(prefs.max_outstanding_r2t)),
        "DataPDUInOrder" => flag(&mut p.data_pdu_in_order, val, |b| b),
        "DataSequenceInOrder" => flag(&mut p.data_sequence_in_order, val, |b| b),
        "DefaultTime2Wait" => number(&mut p.default_time2wait, val, SECONDS, |n| n.max(prefs.default_time2wait)),
        "DefaultTime2Retain" => number(&mut p.default_time2retain, val, SECONDS, |n| n.min(prefs.default_time2retain)),
        "ErrorRecoveryLevel" => number(&mut p.error_recovery_level, val, 0..=2, |_| 0),
        // RFC 7143 removed markers; answer as RFC 3720 targets did.
        "IFMarker" | "OFMarker" => Some("No".into()),
        "IFMarkInt" | "OFMarkInt" => Some("Irrelevant".into()),
        "MaxRecvDataSegmentLength" => {
            if let Some(n) = parse_num(val) {
                p.initiator_mrdsl = n.clamp(*LENGTHS.start(), *LENGTHS.end()) as u32;
            }
            return None;
        }
        _ => Some("NotUnderstood".into()),
    };
    Some(answer.unwrap_or_else(|| "Reject".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_like_offer() {
        let prefs = Prefs::default();
        let mut p = Params::rfc_defaults(prefs.max_recv_data_segment_length);
        let offer = [
            ("HeaderDigest", "None"),
            ("DataDigest", "None"),
            ("ErrorRecoveryLevel", "2"),
            ("InitialR2T", "No"),
            ("ImmediateData", "Yes"),
            ("MaxBurstLength", "262144"),
            ("FirstBurstLength", "65536"),
            ("MaxOutstandingR2T", "1"),
            ("MaxConnections", "1"),
            ("DataPDUInOrder", "Yes"),
            ("DataSequenceInOrder", "Yes"),
            ("DefaultTime2Wait", "2"),
            ("DefaultTime2Retain", "20"),
            ("IFMarker", "No"),
            ("OFMarker", "No"),
            ("MaxRecvDataSegmentLength", "262144"),
            ("X-com.example:Foo", "1"),
        ];
        let replies: Vec<_> =
            offer.iter().filter_map(|(k, v)| negotiate(&mut p, &prefs, k, v).map(|r| (*k, r))).collect();
        p.finalize();
        assert!(replies.contains(&("ErrorRecoveryLevel", "0".to_string())));
        assert!(replies.contains(&("InitialR2T", "No".to_string())));
        assert!(replies.contains(&("X-com.example:Foo", "NotUnderstood".to_string())));
        assert!(!replies.iter().any(|(k, _)| *k == "MaxRecvDataSegmentLength"));
        assert_eq!(p.max_burst_length, 262_144);
        assert_eq!(p.first_burst_length, 65_536);
        assert_eq!(p.initiator_mrdsl, 262_144);
        assert_eq!(p.default_time2retain, 0);
        assert!(!p.initial_r2t);
    }

    #[test]
    fn max_connections_is_the_smaller_of_the_two() {
        let mut prefs = Prefs::default();
        let mut p = Params::rfc_defaults(8192);
        assert_eq!(negotiate(&mut p, &prefs, "MaxConnections", "4").unwrap(), "1");
        assert_eq!(p.max_connections, 1);
        prefs.max_connections = 4;
        assert_eq!(negotiate(&mut p, &prefs, "MaxConnections", "8").unwrap(), "4");
        assert_eq!(negotiate(&mut p, &prefs, "MaxConnections", "2").unwrap(), "2");
        assert_eq!(p.max_connections, 2);
        assert_eq!(negotiate(&mut p, &prefs, "MaxConnections", "0").unwrap(), "Reject");
    }

    #[test]
    fn digests_need_none() {
        let prefs = Prefs::default();
        let mut p = Params::rfc_defaults(8192);
        assert_eq!(negotiate(&mut p, &prefs, "HeaderDigest", "CRC32C,None").unwrap(), "None");
        assert_eq!(negotiate(&mut p, &prefs, "DataDigest", "CRC32C").unwrap(), "Reject");
    }
}
