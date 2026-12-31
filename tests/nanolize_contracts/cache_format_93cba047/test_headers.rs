//! The volume header, the cache superblock, the saved map's header and
//! entries, byte by byte; their two copies; and the cache device's layout.

use cachedisk_engine::format::{
    checkpoint_header, next_image, parse_checkpoint_header, pick_image, read_image, read_superblock, write_next_image,
    write_superblock, ImageHeader, ImageState, Layout, MapEntry, Superblock,
};
use cachedisk_engine::storage::{MemStorage, Storage};
use cachedisk_engine::Uuid;
use std::io;
use std::sync::atomic::Ordering::SeqCst;

const MIB: u64 = 1 << 20;
const COPY_B: u64 = 64 << 10;

/// CRC-32C one bit at a time, so that the expected blocks owe nothing to
/// the code under test.
fn crc(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0x82f6_3b78 } else { c >> 1 };
        }
    }
    !c
}

/// A 4 KiB block with these fields, zeros elsewhere, and its CRC at 4092.
fn block(fields: &[(usize, &[u8])]) -> Vec<u8> {
    let mut b = vec![0u8; 4096];
    for (at, v) in fields {
        b[*at..at + v.len()].copy_from_slice(v);
    }
    reseal(&mut b);
    b
}

fn reseal(b: &mut [u8]) {
    let c = crc(&b[..4092]);
    b[4092..4096].copy_from_slice(&c.to_le_bytes());
}

fn refused<T>(r: io::Result<T>) -> String {
    let e = r.err().expect("must be refused");
    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    e.to_string()
}

fn image() -> ImageHeader {
    ImageHeader {
        version: 1,
        flags: 0x8000_0001,
        generation: 0x1112_1314_1516_1718,
        image_uuid: Uuid([0xa1; 16]),
        cache_uuid: Uuid([0xb2; 16]),
        virtual_size: 0x2122_2324_2526_2728,
        data_offset: 0x3132_3334_3536_3738,
        logical_block: 0x4142_4344,
        physical_block: 0x5152_5354,
        created: 0x6162_6364_6566_6768,
        attached: 0x7172_7374_7576_7778,
        sequence: 0x0102_0304_0506_0708,
        marker: 0x8182_8384_8586_8788,
        label: "games".into(),
    }
}

fn image_block() -> Vec<u8> {
    block(&[
        (0, b"nasdisk image\0\0\0"),
        (16, &1u32.to_le_bytes()),
        (20, &0x8000_0001u32.to_le_bytes()),
        (24, &0x1112_1314_1516_1718u64.to_le_bytes()),
        (32, &[0xa1; 16]),
        (48, &[0xb2; 16]),
        (64, &0x2122_2324_2526_2728u64.to_le_bytes()),
        (72, &0x3132_3334_3536_3738u64.to_le_bytes()),
        (80, &0x4142_4344u32.to_le_bytes()),
        (84, &0x5152_5354u32.to_le_bytes()),
        (88, &0x6162_6364_6566_6768u64.to_le_bytes()),
        (96, &0x7172_7374_7576_7778u64.to_le_bytes()),
        (104, &0x0102_0304_0506_0708u64.to_le_bytes()),
        (112, &0x8182_8384_8586_8788u64.to_le_bytes()),
        (128, b"games"),
    ])
}

fn volume_header_bytes() {
    let b = image_block();
    assert!(image().encode() == b, "the encoded block differs from the documented layout");
    assert_eq!(ImageHeader::decode(&b).unwrap(), image());
}

fn volume_header_refusals() {
    let good = image_block();
    for b in [&good[..4095], &good[..0], &[good.clone(), vec![0]].concat()[..], &[0u8; 4096][..]] {
        assert_eq!(refused(ImageHeader::decode(b)), "not a cachedisk volume header", "{} bytes", b.len());
    }
    // One wrong bit in the magic, in a field, in unused space, in the CRC.
    for (at, why) in [
        (15, "not a cachedisk volume header"),
        (16, "volume header checksum mismatch"),
        (4091, "volume header checksum mismatch"),
        (4095, "volume header checksum mismatch"),
    ] {
        let mut b = good.clone();
        b[at] ^= 0x10;
        assert_eq!(refused(ImageHeader::decode(&b)), why, "byte {at}");
    }
    for v in [0u32, 2] {
        let mut b = good.clone();
        b[16..20].copy_from_slice(&v.to_le_bytes());
        reseal(&mut b);
        assert_eq!(refused(ImageHeader::decode(&b)), format!("volume header version {v} is not supported"));
    }
}

fn labels_are_cut_at_64_bytes_between_characters() {
    let a = |n: usize| "a".repeat(n);
    for (label, kept) in [
        (String::new(), String::new()),
        (a(63), a(63)),
        (a(64), a(64)),
        (a(65), a(64)),
        (a(62) + "\u{e9}", a(62) + "\u{e9}"),
        (a(63) + "\u{e9}", a(63)),
        (a(61) + "\u{1f3ae}", a(61)),
    ] {
        let mut h = image();
        h.label = label;
        let b = h.encode();
        assert_eq!(&b[128..128 + kept.len()], kept.as_bytes());
        assert!(b[128 + kept.len()..4092].iter().all(|&x| x == 0));
        assert_eq!(ImageHeader::decode(&b).unwrap().label, kept);
    }
}

fn superblock() -> Superblock {
    Superblock {
        version: 1,
        state: 2,
        sequence: 0x1011_1213_1415_1617,
        cache_uuid: Uuid([0xc3; 16]),
        image_uuid: Uuid([0xd4; 16]),
        image_generation: 0x2021_2223_2425_2627,
        layout: Layout {
            total: 0x3031_3233_3435_3637,
            line_size: 0x4041_4243,
            block_size: 0x5051_5253,
            slots: 0x6061_6263_6465_6667,
            data_offset: 0x7071_7273_7475_7677,
            checkpoint_offsets: [0x0001_0203_0405_0607, 0x0809_0a0b_0c0d_0e0f],
            checkpoint_size: 0x8081_8283_8485_8687,
            log_offset: 0x9091_9293_9495_9697,
            log_size: 0xa0a1_a2a3_a4a5_a6a7,
        },
        checkpoint_copy: 0xb0b1_b2b3,
        checkpoint_entries: 0xc0c1_c2c3_c4c5_c6c7,
        checkpoint_crc: 0xd0d1_d2d3,
        created: 0xe0e1_e2e3_e4e5_e6e7,
        closed: 0xf0f1_f2f3_f4f5_f6f7,
        log_tail: 0x1819_1a1b_1c1d_1e1f,
        log_tail_seq: 0x2829_2a2b_2c2d_2e2f,
        log_epoch: 0x3839_3a3b_3c3d_3e3f,
        log_head: 0x4849_4a4b_4c4d_4e4f,
        boot: 0x5859_5a5b_5c5d_5e5f,
        log_tail_boot: 0x6869_6a6b_6c6d_6e6f,
    }
}

fn superblock_block() -> Vec<u8> {
    let words: [(usize, u64); 19] = [
        (24, 0x1011_1213_1415_1617),
        (64, 0x2021_2223_2425_2627),
        (72, 0x3031_3233_3435_3637),
        (88, 0x6061_6263_6465_6667),
        (96, 0x7071_7273_7475_7677),
        (104, 0x0001_0203_0405_0607),
        (112, 0x0809_0a0b_0c0d_0e0f),
        (120, 0x8081_8283_8485_8687),
        (136, 0xc0c1_c2c3_c4c5_c6c7),
        (152, 0x9091_9293_9495_9697),
        (160, 0xa0a1_a2a3_a4a5_a6a7),
        (168, 0xe0e1_e2e3_e4e5_e6e7),
        (176, 0xf0f1_f2f3_f4f5_f6f7),
        (184, 0x1819_1a1b_1c1d_1e1f),
        (192, 0x2829_2a2b_2c2d_2e2f),
        (200, 0x3839_3a3b_3c3d_3e3f),
        (208, 0x4849_4a4b_4c4d_4e4f),
        (216, 0x5859_5a5b_5c5d_5e5f),
        (224, 0x6869_6a6b_6c6d_6e6f),
    ];
    let mut b = block(&[
        (0, b"nasdisk cache\0\0\0"),
        (16, &1u32.to_le_bytes()),
        (20, &2u32.to_le_bytes()),
        (32, &[0xc3; 16]),
        (48, &[0xd4; 16]),
        (80, &0x4041_4243u32.to_le_bytes()),
        (84, &0x5051_5253u32.to_le_bytes()),
        (128, &0xb0b1_b2b3u32.to_le_bytes()),
        (144, &0xd0d1_d2d3u32.to_le_bytes()),
    ]);
    for (at, v) in words {
        b[at..at + 8].copy_from_slice(&v.to_le_bytes());
    }
    reseal(&mut b);
    b
}

fn superblock_bytes() {
    let b = superblock_block();
    assert!(superblock().encode() == b, "the encoded block differs from the documented layout");
    assert_eq!(Superblock::decode(&b).unwrap(), superblock());
}

fn superblock_refusals() {
    let good = superblock_block();
    assert_eq!(refused(Superblock::decode(&good[..4095])), "not a cachedisk cache");
    assert_eq!(refused(Superblock::decode(&image_block())), "not a cachedisk cache");
    let mut b = good.clone();
    b[300] = 1;
    assert_eq!(refused(Superblock::decode(&b)), "cache superblock checksum mismatch");
    let mut b = good;
    b[16] = 2;
    reseal(&mut b);
    assert_eq!(refused(Superblock::decode(&b)), "cache version 2 is not supported; create the cache again");
}

fn map_entry_bytes() {
    let e = MapEntry {
        line: 0x0102_0304_0506_0708,
        valid: 0x1112_1314_1516_1718,
        referenced: 0x2122_2324_2526_2728,
        slot: 0x3132_3334,
        freq: 3,
        queue: 2,
    };
    let mut want = Vec::new();
    want.extend(0x0102_0304_0506_0708u64.to_le_bytes());
    want.extend(0x1112_1314_1516_1718u64.to_le_bytes());
    want.extend(0x2122_2324_2526_2728u64.to_le_bytes());
    want.extend(0x3132_3334u32.to_le_bytes());
    want.extend([3, 2, 0, 0]);
    // Whatever the buffer held is replaced, the two spare bytes included.
    let mut b = [0xffu8; 32];
    e.encode(&mut b);
    assert_eq!(b.to_vec(), want);
    assert_eq!(MapEntry::decode(&b), e);
}

fn saved_map_header_bytes_and_refusals() {
    let want = block(&[
        (0, b"nasdisk map\0\0\0\0\0"),
        (16, &0x0102_0304_0506_0708u64.to_le_bytes()),
        (24, &0x1112_1314_1516_1718u64.to_le_bytes()),
        (32, &0x2122_2324u32.to_le_bytes()),
    ]);
    let b = checkpoint_header(0x0102_0304_0506_0708, 0x1112_1314_1516_1718, 0x2122_2324);
    assert!(b == want, "the encoded block differs from the documented layout");
    let fields = parse_checkpoint_header(&want).unwrap();
    assert_eq!(fields, (0x0102_0304_0506_0708, 0x1112_1314_1516_1718, 0x2122_2324));

    let damaged = "saved cache map header is damaged";
    assert_eq!(refused(parse_checkpoint_header(&want[..4095])), damaged);
    assert_eq!(refused(parse_checkpoint_header(&superblock_block())), damaged);
    let mut b = want;
    b[24] ^= 1;
    assert_eq!(refused(parse_checkpoint_header(&b)), damaged);
}

fn uuid_text_and_version_bits() {
    let u = Uuid([0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32, 0x10]);
    let text = "01234567-89ab-cdef-fedc-ba9876543210";
    assert_eq!(u.to_string(), text);
    assert_eq!(format!("{u:?}"), text);
    for s in [text, "0123456789abcdeffedcba9876543210", "01234567-89AB-CDEF-FEDC-BA9876543210"] {
        assert_eq!(Uuid::parse(s), Some(u), "{s}");
    }
    let digits = "0123456789abcdeffedcba98765432";
    for s in [String::new(), format!("{digits}1"), format!("{digits}100"), format!("{digits}1g")] {
        assert_eq!(Uuid::parse(&s), None, "{s}");
    }
    // Only the version and variant bits are not random.
    assert_eq!(Uuid::from_random([0; 16]).to_string(), "00000000-0000-4000-8000-000000000000");
    assert_eq!(Uuid::from_random([0xff; 16]).to_string(), "ffffffff-ffff-4fff-bfff-ffffffffffff");
    assert!(Uuid::NIL.is_nil() && Uuid([0; 16]).is_nil());
    assert!(!Uuid::from_random([0; 16]).is_nil());
}

fn plain(generation: u64, sequence: u64, marker: u64) -> ImageHeader {
    ImageHeader { generation, sequence, marker, ..image() }
}

fn formatted(s: io::Result<ImageState>) -> (ImageHeader, usize) {
    match s.unwrap() {
        ImageState::Formatted { header, copy } => (header, copy),
        ImageState::Blank => panic!("a formatted volume was taken for a blank one"),
    }
}

fn the_newest_volume_header_is_picked() {
    // ((generation, sequence) of A, of B) and the copy picked.
    for (a, b, copy) in [
        ((3, 5), (3, 6), 1),
        ((3, 6), (3, 5), 0),
        ((3, 5), (3, 5), 0),
        ((4, 0), (3, 9), 0),
        ((3, 9), (4, 0), 1),
    ] {
        // The marker tells the copies apart.
        let (ha, hb) = (plain(a.0, a.1, 100), plain(b.0, b.1, 101));
        let want = if copy == 0 { ha.clone() } else { hb.clone() };
        assert_eq!(formatted(pick_image([Ok(ha), Ok(hb)])), (want, copy), "{a:?} and {b:?}");
    }
    let bad = |m: &str| Err(io::Error::new(io::ErrorKind::InvalidData, m.to_string()));
    assert_eq!(formatted(pick_image([bad("a"), Ok(plain(1, 1, 7))])), (plain(1, 1, 7), 1));
    assert_eq!(formatted(pick_image([Ok(plain(1, 1, 7)), bad("b")])), (plain(1, 1, 7), 0));
    assert_eq!(refused(pick_image([bad("a"), bad("b")])), "a", "copy A's error is the one reported");
}

fn volume_headers_on_a_device() {
    let nas = MemStorage::new(MIB, 4096);
    assert!(matches!(read_image(&nas).unwrap(), ImageState::Blank));
    // Anything in either copy makes it not blank.
    nas.write_at(COPY_B, &[1u8; 4096]).unwrap();
    assert_eq!(refused(read_image(&nas)), "not a cachedisk volume header");
    nas.write_at(COPY_B, &image_block()).unwrap();
    assert_eq!(formatted(read_image(&nas)), (image(), 1));

    // A read error is not taken for a missing copy.
    nas.faults.fail_reads.store(true, SeqCst);
    assert_eq!(read_image(&nas).err().unwrap().to_string(), "injected read failure");
    nas.faults.fail_reads.store(false, SeqCst);
    assert_eq!(formatted(read_image(&nas)), (image(), 1));
}

fn header_writes_alternate_and_count() {
    let nas = MemStorage::new(MIB, 4096);
    let h = plain(7, 3, 0);
    nas.write_at(0, &h.encode()).unwrap();

    let next = next_image(&h, |n| n.marker = 9);
    assert_eq!(next, plain(7, 4, 9));
    assert_eq!(h, plain(7, 3, 0), "the header it follows is not changed");

    // The sequence counts from the header followed, whatever the change does to it.
    let (h1, copy) = write_next_image(&nas, &h, 0, |n| {
        n.marker = 1;
        n.sequence = 99;
    })
    .unwrap();
    assert_eq!((h1.clone(), copy), (plain(7, 4, 1), 1));
    let mut b = vec![0u8; 4096];
    nas.read_at(COPY_B, &mut b).unwrap();
    assert!(b == h1.encode());
    nas.read_at(0, &mut b).unwrap();
    assert!(b == h.encode(), "the previous header stays in the other copy");

    // A failed write leaves the newest header; the same write made again succeeds.
    nas.faults.fail_writes.store(true, SeqCst);
    let e = write_next_image(&nas, &h1, 1, |n| n.generation += 1).unwrap_err();
    assert_eq!(e.to_string(), "injected write failure");
    assert_eq!(formatted(read_image(&nas)), (h1.clone(), 1));
    nas.faults.fail_writes.store(false, SeqCst);
    let (h2, copy) = write_next_image(&nas, &h1, 1, |n| n.generation += 1).unwrap();
    assert_eq!((h2.clone(), copy), (plain(8, 5, 1), 0));
    assert_eq!(formatted(read_image(&nas)), (h2, 0));
}

fn superblock_copies_alternate_with_the_sequence() {
    let ssd = MemStorage::new(MIB, 4096);
    assert_eq!(refused(read_superblock(&ssd)), "not a cachedisk cache");
    let sb = |sequence: u64, boot: u64| Superblock { sequence, boot, ..superblock() };
    let mut b = vec![0u8; 4096];

    write_superblock(&ssd, &sb(5, 1)).unwrap(); // odd: copy B
    ssd.read_at(0, &mut b).unwrap();
    assert!(b.iter().all(|&x| x == 0), "copy A is not touched");
    ssd.read_at(COPY_B, &mut b).unwrap();
    assert!(b == sb(5, 1).encode());
    assert_eq!(read_superblock(&ssd).unwrap(), sb(5, 1));

    write_superblock(&ssd, &sb(6, 2)).unwrap(); // even: copy A
    assert_eq!(read_superblock(&ssd).unwrap(), sb(6, 2));
    write_superblock(&ssd, &sb(7, 3)).unwrap();
    assert_eq!(read_superblock(&ssd).unwrap(), sb(7, 3));

    // A copy that cannot be read counts as damaged.
    *ssd.faults.bad_range.lock().unwrap() = Some((COPY_B, COPY_B + 1));
    assert_eq!(read_superblock(&ssd).unwrap(), sb(6, 2));
    *ssd.faults.bad_range.lock().unwrap() = None;

    // Two copies with one sequence number: A.
    ssd.write_at(0, &sb(7, 4).encode()).unwrap();
    assert_eq!(read_superblock(&ssd).unwrap(), sb(7, 4));
    // Both damaged: A's error.
    ssd.write_at(COPY_B, &[0u8; 4096]).unwrap();
    let mut torn = sb(7, 4).encode();
    torn[2048..].fill(0);
    ssd.write_at(0, &torn).unwrap();
    assert_eq!(refused(read_superblock(&ssd)), "cache superblock checksum mismatch");
}

fn layout(total: u64, slots: u64, checkpoint_size: u64, log_size: u64) -> Layout {
    let log_offset = MIB + 2 * checkpoint_size;
    Layout {
        total,
        line_size: 256 << 10,
        block_size: 4096,
        slots,
        data_offset: log_offset + log_size,
        checkpoint_offsets: [MIB, MIB + checkpoint_size],
        checkpoint_size,
        log_offset,
        log_size,
    }
}

fn layouts_of_devices() {
    // The smallest device with and without a log, and one byte less.
    assert_eq!(Layout::compute(4 * MIB), Some(layout(4 * MIB, 4, MIB, 0)));
    assert_eq!(Layout::compute(4 * MIB - 1), None);
    assert_eq!(Layout::compute(0), None);
    assert_eq!(Layout::compute_with_log(5 * MIB, MIB), Some(layout(5 * MIB, 4, MIB, MIB)));
    assert_eq!(Layout::compute_with_log(5 * MIB - 1, MIB), None);
    // Only whole MiB of the device are used.
    assert_eq!(Layout::compute(5 * MIB - 1), Some(layout(4 * MIB, 4, MIB, 0)));
    assert_eq!(Layout::compute_with_log(64 * MIB + 4096, 16 * MIB), Some(layout(64 * MIB, 180, MIB, 16 * MIB)));
    // The log is whole MiB.
    for log in [1, 4096, MIB / 2, MIB - 1, MIB + 4096] {
        assert_eq!(Layout::compute_with_log(64 * MIB, log), None, "a log of {log} bytes");
    }
    // The saved map's areas grow with the device: 4 KiB and 32 bytes a line, in whole MiB.
    let gib = 1024 * MIB;
    assert_eq!(Layout::compute(48 * gib), Some(layout(48 * gib, 196_548, 7 * MIB, 0)));
    assert_eq!(Layout::compute_with_log(48 * gib, 8 * gib), Some(layout(48 * gib, 163_788, 6 * MIB, 8 * gib)));
    // More lines than a slot number can count.
    assert_eq!(Layout::compute(2 << 50), None);
}

fn layouts_read_from_a_disk_are_checked() {
    let good = Layout::compute_with_log(64 * MIB, 16 * MIB).unwrap();
    good.validate(64 * MIB).unwrap();
    good.validate(u64::MAX).unwrap();
    assert_eq!(
        refused(good.validate(64 * MIB - 1)),
        "the cache was made for 67108864 bytes but the device has only 67108863"
    );
    let changes: [(&str, fn(&mut Layout)); 14] = [
        ("line size", |l| l.line_size *= 2),
        ("block size", |l| l.block_size = 512),
        ("one slot", |l| l.slots = 1),
        ("one slot too many", |l| l.slots += 1),
        ("slots that overflow", |l| l.slots = u32::MAX as u64),
        ("a log of half a MiB", |l| l.log_size = MIB / 2),
        ("a log into the data", |l| l.log_size += MIB),
        ("a log that overflows", |l| l.log_size = u64::MAX - MIB + 1),
        ("a log over the start of the data", |l| l.log_offset += 4096),
        ("an unaligned log", |l| (l.log_offset, l.data_offset, l.slots) = (3 * MIB + 4096, 20 * MIB, 176)),
        ("unaligned data", |l| l.data_offset += 4096),
        ("a map over the superblocks", |l| l.checkpoint_offsets[0] = 0),
        ("maps that overlap", |l| l.checkpoint_offsets[1] = l.checkpoint_offsets[0]),
        ("a map into the log", |l| l.checkpoint_offsets[1] += MIB),
    ];
    for (what, change) in changes {
        let mut l = good;
        change(&mut l);
        let why = refused(l.validate(64 * MIB));
        assert!(why.starts_with("unsupported cache layout"), "{what}: {why}");
    }
}

pub fn tests() -> Vec<(&'static str, fn())> {
    vec![
        ("volume_header_bytes", volume_header_bytes),
        ("volume_header_refusals", volume_header_refusals),
        ("labels_are_cut_at_64_bytes_between_characters", labels_are_cut_at_64_bytes_between_characters),
        ("superblock_bytes", superblock_bytes),
        ("superblock_refusals", superblock_refusals),
        ("map_entry_bytes", map_entry_bytes),
        ("saved_map_header_bytes_and_refusals", saved_map_header_bytes_and_refusals),
        ("uuid_text_and_version_bits", uuid_text_and_version_bits),
        ("the_newest_volume_header_is_picked", the_newest_volume_header_is_picked),
        ("volume_headers_on_a_device", volume_headers_on_a_device),
        ("header_writes_alternate_and_count", header_writes_alternate_and_count),
        ("superblock_copies_alternate_with_the_sequence", superblock_copies_alternate_with_the_sequence),
        ("layouts_of_devices", layouts_of_devices),
        ("layouts_read_from_a_disk_are_checked", layouts_read_from_a_disk_are_checked),
    ]
}
