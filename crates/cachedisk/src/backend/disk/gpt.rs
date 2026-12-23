//! GUIDs, and reading a disk's GPT partition table: to check that the
//! partition a drive names is of cachedisk's type (Linux, macOS), and to
//! list a disk's partitions where the system has no list (Linux, when udev
//! is not running).

use std::fmt;

/// A GUID, held in the order people write it:
/// `1CBECC3D-430E-450E-B7CC-65076847DD58`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Guid(pub [u8; 16]);

impl Guid {
    /// Reads `1CBECC3D-430E-450E-B7CC-65076847DD58`, in any case, with or
    /// without braces.
    pub fn parse(s: &str) -> Option<Guid> {
        let s = s.trim();
        let s = s.strip_prefix('{').and_then(|t| t.strip_suffix('}')).unwrap_or(s);
        let groups: Vec<&str> = s.split('-').collect();
        if groups.iter().map(|g| g.len()).collect::<Vec<_>>() != [8, 4, 4, 4, 12] {
            return None;
        }
        let hex: String = groups.concat();
        let mut out = [0u8; 16];
        for (i, o) in out.iter_mut().enumerate() {
            *o = u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()?;
        }
        Some(Guid(out))
    }

    /// As a GPT (and Windows) stores it: the first three fields
    /// little-endian.
    pub fn to_gpt(self) -> [u8; 16] {
        let b = self.0;
        [b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]
    }

    /// From the bytes a GPT (or Windows) stores.
    pub fn from_gpt(b: [u8; 16]) -> Guid {
        // The swap is its own inverse.
        Guid(Guid(b).to_gpt())
    }

    pub fn is_nil(&self) -> bool {
        self.0 == [0; 16]
    }
}

impl fmt::Display for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, x) in self.0.iter().enumerate() {
            if matches!(i, 4 | 6 | 8 | 10) {
                f.write_str("-")?;
            }
            write!(f, "{x:02X}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// A GPT partition table.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Gpt {
    pub disk: Guid,
    /// The first and last sectors partitions may use.
    pub first_usable: u64,
    pub last_usable: u64,
    /// The used entries.
    pub entries: Vec<Entry>,
}

/// A partition in a [`Gpt`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    /// Its place in the table, from 0. Linux numbers partitions from 1 in
    /// this order.
    pub index: u32,
    pub type_guid: Guid,
    pub id: Guid,
    /// First and last sector, both inside the partition.
    pub first: u64,
    pub last: u64,
    pub attributes: u64,
    pub name: String,
}

impl Entry {
    /// Where it starts and how long it is, in bytes.
    pub fn range(&self, sector: u64) -> (u64, u64) {
        (self.first * sector, (self.last + 1 - self.first) * sector)
    }
}

/// At most this many bytes of entries are read: 128 entries of 128 bytes is
/// the usual table, and no tool makes one beyond a few thousand.
const MAX_ENTRY_BYTES: u64 = 4 << 20;

/// Reads the GPT of a disk of `size` bytes with `sector`-byte logical
/// sectors through `read`, which fills a buffer from a byte offset (whole
/// sectors only). The primary header is used if its checksums hold, else
/// the backup at the disk's end.
pub(crate) fn read(
    sector: u64,
    size: u64,
    read: &mut dyn FnMut(u64, &mut [u8]) -> std::io::Result<()>,
) -> Result<Gpt, String> {
    if !(512..=4096).contains(&sector) || !sector.is_power_of_two() || size < 3 * sector {
        return Err(format!("a disk of {size} bytes with {sector}-byte sectors holds no GPT"));
    }
    let last = size / sector - 1;
    let primary = read_at(sector, 1, last, read);
    match primary {
        Ok(g) => Ok(g),
        Err(first) => match read_at(sector, last, last, read) {
            Ok(g) => Ok(g),
            Err(_) => Err(first),
        },
    }
}

fn read_at(
    sector: u64,
    lba: u64,
    last: u64,
    read: &mut dyn FnMut(u64, &mut [u8]) -> std::io::Result<()>,
) -> Result<Gpt, String> {
    let mut h = vec![0u8; sector as usize];
    read(lba * sector, &mut h).map_err(|e| format!("cannot read the partition table: {e}"))?;
    if &h[..8] != b"EFI PART" {
        return Err("the disk has no GPT partition table".into());
    }
    let header_size = le32(&h, 12) as usize;
    if !(92..=sector as usize).contains(&header_size) {
        return Err("the GPT header is damaged (its size)".into());
    }
    let mut check = h[..header_size].to_vec();
    check[16..20].fill(0);
    if crc32(&check) != le32(&h, 16) {
        return Err("the GPT header is damaged (its checksum)".into());
    }
    if le64(&h, 24) != lba {
        return Err("the GPT header is not where it says it is".into());
    }
    let first_usable = le64(&h, 40);
    let last_usable = le64(&h, 48);
    let entries_lba = le64(&h, 72);
    let count = le32(&h, 80) as u64;
    let entry_size = le32(&h, 84) as u64;
    if entry_size < 128 || entry_size % 8 != 0 || count * entry_size > MAX_ENTRY_BYTES {
        return Err("the GPT header is damaged (its entries)".into());
    }
    if first_usable > last_usable || last_usable > last || entries_lba > last {
        return Err("the GPT header is damaged (its ranges)".into());
    }
    let bytes = (count * entry_size).div_ceil(sector) * sector;
    let mut e = vec![0u8; bytes as usize];
    if bytes > 0 {
        read(entries_lba * sector, &mut e).map_err(|e| format!("cannot read the partition table: {e}"))?;
    }
    let table = &e[..(count * entry_size) as usize];
    if crc32(table) != le32(&h, 88) {
        return Err("the GPT partition entries are damaged (their checksum)".into());
    }
    let mut entries = Vec::new();
    for i in 0..count {
        let x = &table[(i * entry_size) as usize..((i + 1) * entry_size) as usize];
        let type_guid = Guid::from_gpt(x[0..16].try_into().unwrap());
        if type_guid.is_nil() {
            continue;
        }
        let name: Vec<u16> =
            x[56..128].chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
        let (first, last) = (le64(x, 32), le64(x, 40));
        if first > last {
            return Err(format!("GPT entry {i} is damaged (it ends before it starts)"));
        }
        entries.push(Entry {
            index: i as u32,
            type_guid,
            id: Guid::from_gpt(x[16..32].try_into().unwrap()),
            first,
            last,
            attributes: le64(x, 48),
            name: String::from_utf16_lossy(&name),
        });
    }
    Ok(Gpt { disk: Guid::from_gpt(h[56..72].try_into().unwrap()), first_usable, last_usable, entries })
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// CRC-32 (IEEE 802.3), the GPT's checksum.
pub(crate) fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A disk image of `sectors` sectors with a GPT holding `parts`: type,
    /// unique GUID, first and last sector, name. As sfdisk makes one: 128
    /// entries from sector 2, a backup at the end.
    pub(crate) fn image(sector: u64, sectors: u64, disk: Guid, parts: &[(Guid, Guid, u64, u64, &str)]) -> Vec<u8> {
        let mut img = vec![0u8; (sector * sectors) as usize];
        let mut entries = vec![0u8; 128 * 128];
        for (i, (t, id, first, last, name)) in parts.iter().enumerate() {
            let e = &mut entries[i * 128..(i + 1) * 128];
            e[0..16].copy_from_slice(&t.to_gpt());
            e[16..32].copy_from_slice(&id.to_gpt());
            e[32..40].copy_from_slice(&first.to_le_bytes());
            e[40..48].copy_from_slice(&last.to_le_bytes());
            for (k, c) in name.encode_utf16().enumerate() {
                e[56 + 2 * k..58 + 2 * k].copy_from_slice(&c.to_le_bytes());
            }
        }
        let entry_sectors = (entries.len() as u64).div_ceil(sector);
        let last = sectors - 1;
        let header = |at: u64, other: u64, table: u64| -> Vec<u8> {
            let mut h = vec![0u8; sector as usize];
            h[..8].copy_from_slice(b"EFI PART");
            h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
            h[12..16].copy_from_slice(&92u32.to_le_bytes());
            h[24..32].copy_from_slice(&at.to_le_bytes());
            h[32..40].copy_from_slice(&other.to_le_bytes());
            h[40..48].copy_from_slice(&(2 + entry_sectors).to_le_bytes());
            h[48..56].copy_from_slice(&(last - 1 - entry_sectors).to_le_bytes());
            h[56..72].copy_from_slice(&disk.to_gpt());
            h[72..80].copy_from_slice(&table.to_le_bytes());
            h[80..84].copy_from_slice(&128u32.to_le_bytes());
            h[84..88].copy_from_slice(&128u32.to_le_bytes());
            h[88..92].copy_from_slice(&crc32(&entries).to_le_bytes());
            let c = crc32(&h[..92]);
            h[16..20].copy_from_slice(&c.to_le_bytes());
            h
        };
        let put = |img: &mut Vec<u8>, lba: u64, b: &[u8]| {
            let at = (lba * sector) as usize;
            img[at..at + b.len()].copy_from_slice(b);
        };
        put(&mut img, 1, &header(1, last, 2));
        put(&mut img, 2, &entries);
        put(&mut img, last - entry_sectors, &entries);
        put(&mut img, last, &header(last, 1, last - entry_sectors));
        img
    }

    pub(crate) fn reader(img: &[u8]) -> impl FnMut(u64, &mut [u8]) -> std::io::Result<()> + '_ {
        move |off, buf| {
            let at = off as usize;
            let src = img.get(at..at + buf.len()).ok_or(std::io::ErrorKind::UnexpectedEof)?;
            buf.copy_from_slice(src);
            Ok(())
        }
    }

    #[test]
    fn guids_as_people_and_tables_write_them() {
        let g = Guid::parse("1cbecc3d-430e-450e-b7cc-65076847dd58").unwrap();
        assert_eq!(g.to_string(), "1CBECC3D-430E-450E-B7CC-65076847DD58");
        assert_eq!(Guid::parse("{1CBECC3D-430E-450E-B7CC-65076847DD58}"), Some(g));
        assert_eq!(g.to_gpt()[..4], [0x3D, 0xCC, 0xBE, 0x1C]);
        assert_eq!(g.to_gpt()[4..8], [0x0E, 0x43, 0x0E, 0x45]);
        assert_eq!(g.to_gpt()[8..], g.0[8..]);
        assert_eq!(Guid::from_gpt(g.to_gpt()), g);
        for bad in [
            "",
            "1CBECC3D430E450EB7CC65076847DD58",
            "1CBECC3D-430E-450E-B7CC-65076847DD5",
            "XCBECC3D-430E-450E-B7CC-65076847DD58",
            "1CBECC3D-430E-450E-B7CC65-076847DD58",
        ] {
            assert_eq!(Guid::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn crc32_of_known_text() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn reads_a_table_and_falls_back_to_the_backup() {
        let disk = Guid::parse("11111111-2222-3333-4444-555555555555").unwrap();
        let t = Guid::parse("1CBECC3D-430E-450E-B7CC-65076847DD58").unwrap();
        let fs = Guid::parse("0FC63DAF-8483-4772-8E79-3D69D8477DE4").unwrap();
        let a = Guid::parse("AAAAAAAA-0000-4000-8000-000000000001").unwrap();
        let b = Guid::parse("BBBBBBBB-0000-4000-8000-000000000002").unwrap();
        for sector in [512u64, 4096] {
            let sectors = (64 << 20) / sector;
            let mut img =
                image(sector, sectors, disk, &[(fs, a, 2048, 4095, "data"), (t, b, 4096, 8191, "cachedisk media")]);
            let g = read(sector, sectors * sector, &mut reader(&img)).unwrap();
            assert_eq!(g.disk, disk);
            assert_eq!(g.entries.len(), 2);
            assert_eq!((g.entries[1].type_guid, g.entries[1].id, g.entries[1].index), (t, b, 1));
            assert_eq!(g.entries[1].name, "cachedisk media");
            assert_eq!(g.entries[1].range(sector), (4096 * sector, 4096 * sector));
            // A damaged primary header: the backup answers.
            img[sector as usize + 100] ^= 1;
            img[sector as usize + 30] ^= 1;
            assert_eq!(read(sector, sectors * sector, &mut reader(&img)).unwrap().entries.len(), 2);
            // Both damaged: the primary's fault is told.
            let at = ((sectors - 1) * sector) as usize;
            img[at + 30] ^= 1;
            let e = read(sector, sectors * sector, &mut reader(&img)).unwrap_err();
            assert!(e.contains("checksum") || e.contains("where it says"), "{e}");
        }
        let blank = vec![0u8; 1 << 20];
        assert_eq!(read(512, 1 << 20, &mut reader(&blank)).unwrap_err(), "the disk has no GPT partition table");
    }
}
