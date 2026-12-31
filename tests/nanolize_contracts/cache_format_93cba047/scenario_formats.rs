//! Inputs for the on-disk formats: device sizes, damaged layouts, odd
//! labels, record entries at their limits, and log positions.

use cachedisk_engine::crc32c::{crc32c, update};
use cachedisk_engine::format::{
    checkpoint_header, next_image, pick_image, read_image, read_superblock, write_superblock, ImageHeader, ImageState,
    Layout, Superblock,
};
use cachedisk_engine::log::{data_len_for, scan, Entry, Header, Kind, Ring, Tail};
use cachedisk_engine::storage::{MemStorage, Storage};
use cachedisk_engine::Uuid;
use std::fmt::Write;

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

fn show_layout(size: u64, log: u64) -> String {
    match Layout::compute_with_log(size, log) {
        None => format!("{size} with a log of {log}: none\n"),
        Some(l) => format!(
            "{size} with a log of {log}: total {} line {} block {} slots {} data {} maps {:?} of {} log {} of {}, {}\n",
            l.total,
            l.line_size,
            l.block_size,
            l.slots,
            l.data_offset,
            l.checkpoint_offsets,
            l.checkpoint_size,
            l.log_offset,
            l.log_size,
            l.validate(size).map_or_else(|e| e.to_string(), |()| "valid".into()),
        ),
    }
}

fn layouts_of_small_devices() -> String {
    (0..=24).map(|half| show_layout(half * MIB / 2, 0) + &show_layout(half * MIB / 2, 2 * MIB)).collect()
}

/// Around the sizes at which the saved map's areas grow by 1 MiB.
fn layouts_where_the_map_area_grows() -> String {
    let mut out = String::new();
    for areas in 1..=3 {
        // 32 bytes for each 256 KiB, after a 4 KiB header.
        let about = (areas * MIB - 4096) / 32 * 256 * KIB;
        for mib in 0..12 {
            out += &show_layout(about + mib * MIB, 0);
        }
    }
    out
}

fn layouts_of_large_devices() -> String {
    [128 * GIB, 1000 * GIB + 12345, 1024 * GIB, 4096 * GIB, 64 << 40, 1 << 50, (1 << 50) + GIB, 1 << 51]
        .iter()
        .map(|&s| show_layout(s, 0) + &show_layout(s, 32 * GIB))
        .collect()
}

fn refusals_of_damaged_layouts() -> String {
    let good = Layout::compute_with_log(64 * MIB, 16 * MIB).unwrap();
    let changes: [fn(&mut Layout); 8] = [
        |l| l.line_size = 0,
        |l| l.block_size = 8192,
        |l| l.slots = 0,
        |l| l.slots = 1 << 33,
        |l| l.checkpoint_size = 4096,
        |l| l.log_offset = 0,
        |l| l.data_offset = 1 << 40,
        |l| l.total = 65 * MIB,
    ];
    let mut out = String::new();
    for change in changes {
        let mut l = good;
        change(&mut l);
        let e = l.validate(64 * MIB).unwrap_err();
        writeln!(out, "{:?}: {e}", e.kind()).unwrap();
    }
    out
}

fn image(generation: u64, sequence: u64, label: &str) -> ImageHeader {
    ImageHeader {
        version: 1,
        flags: 1,
        generation,
        image_uuid: Uuid([0x1f; 16]),
        cache_uuid: Uuid::NIL,
        virtual_size: 32 * GIB,
        data_offset: MIB,
        logical_block: 512,
        physical_block: 4096,
        created: 1_700_000_000,
        attached: 1_700_000_001,
        sequence,
        marker: 4096,
        label: label.into(),
    }
}

/// A label area that this version would not write, with a valid checksum.
fn labels_of_other_writers() -> String {
    let mut out = String::new();
    let raw: [&[u8]; 5] = [b"\0hidden", b"ab\0cd", b"\xff\xfe", b"caf\xc3", &[b'x'; 64]];
    for label in raw {
        let mut b = image(1, 1, "").encode();
        b[128..128 + label.len()].copy_from_slice(label);
        let c = crc32c(&b[..4092]);
        b[4092..].copy_from_slice(&c.to_le_bytes());
        writeln!(out, "{:?}", ImageHeader::decode(&b).unwrap().label).unwrap();
    }
    out
}

fn labels_with_wide_characters_around_the_limit() -> String {
    let mut out = String::new();
    for n in 58..=66 {
        for c in ["z", "\u{fc}", "\u{20ac}", "\u{1f4be}"] {
            let label = "-".repeat(n) + c + c;
            let kept = ImageHeader::decode(&image(1, 1, &label).encode()).unwrap().label;
            writeln!(out, "{n} {c}: {} {}", kept.len(), kept.trim_start_matches('-')).unwrap();
        }
    }
    out
}

fn checksums_at_the_ends_of_headers() -> String {
    let mut out = String::new();
    for h in [image(0, 0, ""), image(u64::MAX, u64::MAX - 1, "x"), next_image(&image(3, 3, "y"), |h| h.flags = 0)] {
        let b = h.encode();
        writeln!(out, "{:02x?}", &b[4088..]).unwrap();
    }
    for (s, n, c) in [(0, 0, 0), (1, 2, 3), (u64::MAX, u64::MAX, u32::MAX)] {
        writeln!(out, "{:02x?}", &checkpoint_header(s, n, c)[4088..]).unwrap();
    }
    out
}

fn checksums_of_growing_data() -> String {
    let mut data = Vec::new();
    let mut running = 0;
    let mut out = String::new();
    for i in 0..40u32 {
        let piece: Vec<u8> = (0..i * 7 % 23).map(|k| (k * 31 + i * 17) as u8).collect();
        data.extend_from_slice(&piece);
        running = update(running, &piece);
        writeln!(out, "{} {:08x} {running:08x}", data.len(), crc32c(&data)).unwrap();
    }
    out
}

fn show_image(nas: &MemStorage) -> String {
    match read_image(nas) {
        Ok(ImageState::Blank) => "blank".into(),
        Ok(ImageState::Formatted { header, copy }) => {
            format!("copy {copy}: generation {} sequence {}", header.generation, header.sequence)
        }
        Err(e) => format!("{:?}: {e}", e.kind()),
    }
}

/// Every pair of copies: blank, junk, torn, of another version, older, newer.
fn volumes_with_every_pair_of_header_copies() -> String {
    let mut torn = image(5, 5, "torn").encode();
    torn[1024..].fill(0xaa);
    let other = ImageHeader { version: 7, ..image(9, 9, "") }.encode();
    let kinds = [
        ("blank", vec![0u8; 4096]),
        ("junk", vec![0x5a; 4096]),
        ("torn", torn),
        ("version 7", other),
        ("2.8", image(2, 8, "").encode()),
        ("2.9", image(2, 9, "").encode()),
        ("3.0", image(3, 0, "").encode()),
    ];
    let mut out = String::new();
    for (na, a) in &kinds {
        for (nb, b) in &kinds {
            let nas = MemStorage::new(MIB, 4096);
            nas.write_at(0, a).unwrap();
            nas.write_at(64 * KIB, b).unwrap();
            writeln!(out, "{na}, {nb}: {}", show_image(&nas)).unwrap();
        }
    }
    let both = pick_image([Ok(image(1, 1, "a")), Ok(image(1, 1, "b"))]);
    if let Ok(ImageState::Formatted { header, copy }) = both {
        writeln!(out, "equal: {} {copy}", header.label).unwrap();
    }
    out
}

fn superblocks_written_in_turn_and_lost() -> String {
    let ssd = MemStorage::new(8 * MIB, 512);
    let mut out = String::new();
    let mut sb = Superblock {
        version: 1,
        state: 1,
        sequence: 0,
        cache_uuid: Uuid([2; 16]),
        image_uuid: Uuid::NIL,
        image_generation: 0,
        layout: Layout::compute(8 * MIB).unwrap(),
        checkpoint_copy: u32::MAX,
        checkpoint_entries: 0,
        checkpoint_crc: 0,
        created: 1,
        closed: 0,
        log_tail: 0,
        log_tail_seq: 1,
        log_epoch: 1,
        log_head: 0,
        boot: 0,
        log_tail_boot: 0,
    };
    let show = |ssd: &MemStorage| match read_superblock(ssd) {
        Ok(s) => format!("sequence {} boot {}", s.sequence, s.boot),
        Err(e) => format!("{:?}: {e}", e.kind()),
    };
    writeln!(out, "empty: {}", show(&ssd)).unwrap();
    for (sequence, boot) in [(1, 1), (2, 1), (2, 2), (5, 3), (4, 4), (3, 5)] {
        (sb.sequence, sb.boot) = (sequence, boot);
        write_superblock(&ssd, &sb).unwrap();
        writeln!(out, "wrote {sequence}: {}", show(&ssd)).unwrap();
    }
    for off in [0, 64 * KIB] {
        ssd.write_at(off + 512, &[1; 512]).unwrap();
        writeln!(out, "damaged the one at {off}: {}", show(&ssd)).unwrap();
    }
    out
}

fn record(lsn: u64, seq: u64, entries: Vec<Entry>) -> Vec<u8> {
    let bytes: u64 = entries.iter().filter(|e| e.kind == Kind::Write).map(|e| e.len).sum();
    let data = vec![seq as u8; data_len_for(bytes) as usize];
    let h = Header {
        cache_uuid: Uuid([3; 16]),
        seq,
        lsn,
        epoch: seq / 2,
        boot: 1,
        data_len: data.len() as u64,
        data_crc: crc32c(&data),
        entries,
    };
    let mut b = vec![0u8; 4096];
    h.encode(&mut b);
    b.extend(data);
    b
}

fn entries_at_their_limits() -> String {
    let max_trim = u32::MAX as u64 * 512;
    let mut out = String::new();
    for (off, len, kind) in [
        (0, 512, Kind::Write),
        (0, 512, Kind::Trim),
        (0, max_trim, Kind::Trim),
        (u64::MAX - 1023, 512, Kind::Write),
        (u64::MAX - 1023, 512, Kind::Trim),
        (u64::MAX - 1023, 1024, Kind::Trim),
        (4096, 8 * MIB, Kind::Write),
    ] {
        let b = record(0, 1, vec![Entry { off, len, kind }]);
        match Header::decode(&b) {
            Ok(h) => writeln!(out, "{:?} {} {:02x?}", h.entries, h.record_len(), &b[80..96]).unwrap(),
            Err(e) => writeln!(out, "{off} {len}: {e}").unwrap(),
        }
    }
    out
}

fn positions_around_the_end_of_the_ring() -> String {
    let ring = Ring { offset: 3 * MIB, size: 32 * KIB };
    let mut out = String::new();
    for lsn in (0..=40).step_by(4).map(|k| k * KIB + 5 * ring.size) {
        for len in [0, 4 * KIB, 12 * KIB, 32 * KIB] {
            writeln!(out, "{lsn}+{len}: {:?}", ring.pieces(lsn, len).collect::<Vec<_>>()).unwrap();
        }
    }
    out
}

/// A log of small records over two laps, scanned from each of the newest lap's records.
fn scans_from_every_record_of_a_wrapped_log() -> String {
    let dev = MemStorage::new(4 * MIB, 4096);
    let ring = Ring { offset: MIB, size: 96 * KIB };
    let mut at = 0;
    let mut starts = Vec::new();
    for seq in 1..=20u64 {
        let w = |k: u64| Entry { off: (seq * 8 + k) * 512, len: (1 + (seq + k) % 9) * 512, kind: Kind::Write };
        let t = Entry { off: seq * MIB, len: seq * 4096, kind: Kind::Trim };
        let b = record(at, seq, if seq % 4 == 0 { vec![t] } else { vec![w(0), t, w(1)] });
        ring.write(&dev, at, &b).unwrap();
        starts.push((at, seq));
        at += b.len() as u64;
    }
    let mut out = String::new();
    for (lsn, seq) in starts {
        let mut found = String::new();
        let end = scan(&dev, ring, Uuid([3; 16]), Tail { lsn, seq, boot: 0 }, 2, |h| {
            let places: Vec<u64> = h.placed().map(|(_, pos)| pos - h.lsn).collect();
            write!(found, " {}@{}{places:?}", h.seq, h.lsn).unwrap();
        })
        .unwrap();
        writeln!(out, "from {seq}: {end:?}{found}").unwrap();
    }
    out
}

pub fn scenarios() -> Vec<(&'static str, fn() -> String)> {
    vec![
        ("layouts_of_small_devices", layouts_of_small_devices),
        ("layouts_where_the_map_area_grows", layouts_where_the_map_area_grows),
        ("layouts_of_large_devices", layouts_of_large_devices),
        ("refusals_of_damaged_layouts", refusals_of_damaged_layouts),
        ("labels_of_other_writers", labels_of_other_writers),
        ("labels_with_wide_characters_around_the_limit", labels_with_wide_characters_around_the_limit),
        ("checksums_at_the_ends_of_headers", checksums_at_the_ends_of_headers),
        ("checksums_of_growing_data", checksums_of_growing_data),
        ("volumes_with_every_pair_of_header_copies", volumes_with_every_pair_of_header_copies),
        ("superblocks_written_in_turn_and_lost", superblocks_written_in_turn_and_lost),
        ("entries_at_their_limits", entries_at_their_limits),
        ("positions_around_the_end_of_the_ring", positions_around_the_end_of_the_ring),
        ("scans_from_every_record_of_a_wrapped_log", scans_from_every_record_of_a_wrapped_log),
    ]
}
