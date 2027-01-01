//! On-disk formats: the header at the start of the NAS volume, the cache
//! superblock, and the saved cache map (checkpoint).
//!
//! All integers are little-endian. Each header is one 4 KiB block ending in a
//! CRC-32C of the bytes before it, and is kept in two copies (A and B) that
//! are written alternately, so a torn write never leaves no valid copy.

use crate::crc32c::crc32c;
use crate::storage::Storage;
use std::fmt;
use std::io;

pub const HEADER_SIZE: usize = 4096;
const CRC_AT: usize = HEADER_SIZE - 4;

/// Of the two copies, on the NAS volume.
pub const IMAGE_HEADER_OFFSETS: [u64; 2] = [0, 64 << 10];
/// Where the virtual disk starts on the NAS volume.
pub const IMAGE_DATA_OFFSET: u64 = 1 << 20;
pub const SUPERBLOCK_OFFSETS: [u64; 2] = [0, 64 << 10];

pub const IMAGE_MAGIC: [u8; 16] = *b"nasdisk image\0\0\0";
pub const CACHE_MAGIC: [u8; 16] = *b"nasdisk cache\0\0\0";
pub const CHECKPOINT_MAGIC: [u8; 16] = *b"nasdisk map\0\0\0\0\0";
pub const FORMAT_VERSION: u32 = 1;

/// Image flag: a write log still holds writes for this volume, which must only attach to that cache.
pub const IMAGE_DIRTY: u32 = 1;

const MIB: u64 = 1 << 20;
/// The unit of cache allocation.
pub const LINE_SIZE: u64 = 256 << 10;
/// The unit of validity within a line.
pub const BLOCK_SIZE: u64 = 4096;
pub const ENTRY_SIZE: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Uuid(pub [u8; 16]);

impl Uuid {
    pub const NIL: Uuid = Uuid([0; 16]);

    pub fn is_nil(&self) -> bool {
        *self == Self::NIL
    }

    /// Takes 32 hex digits, with dashes anywhere.
    pub fn parse(s: &str) -> Option<Uuid> {
        let hex: Vec<u8> = s.bytes().filter(|&b| b != b'-').collect();
        let mut id = Self::NIL;
        for (byte, digits) in id.0.iter_mut().zip(hex.chunks(2)) {
            *byte = u8::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()?;
        }
        (hex.len() == 32).then_some(id)
    }

    pub fn from_random(mut bytes: [u8; 16]) -> Uuid {
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Uuid(bytes)
    }
}

impl fmt::Display for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let x = u128::from_be_bytes(self.0);
        let group = |shift: u32| (x >> shift) as u16;
        let (a, b, c, d) = (x >> 96, group(80), group(64), group(48));
        write!(f, "{a:08x}-{b:04x}-{c:04x}-{d:04x}-{:012x}", x & 0xffff_ffff_ffff)
    }
}

impl fmt::Debug for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

pub(crate) fn put<const N: usize>(b: &mut [u8], at: usize, v: [u8; N]) {
    b[at..at + N].copy_from_slice(&v);
}

pub(crate) fn get<const N: usize>(b: &[u8], at: usize) -> [u8; N] {
    b[at..at + N].try_into().unwrap()
}

pub(crate) fn get_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(get(b, at))
}

pub(crate) fn get_u64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(get(b, at))
}

pub(crate) fn seal(b: &mut [u8]) {
    let crc = crc32c(&b[..CRC_AT]);
    put(b, CRC_AT, crc.to_le_bytes());
}

pub(crate) fn sealed(b: &[u8]) -> bool {
    get_u32(b, CRC_AT) == crc32c(&b[..CRC_AT])
}

/// Goes over the fields of a header block, storing them in it or loading them from it.
struct Fields {
    block: Vec<u8>,
    load: bool,
}

impl Fields {
    fn store(magic: [u8; 16]) -> Fields {
        let mut block = vec![0; HEADER_SIZE];
        put(&mut block, 0, magic);
        Fields { block, load: false }
    }

    /// Checks the magic, then the CRC, whose errors are `alien` and `damaged`.
    fn load(b: &[u8], magic: [u8; 16], alien: &str, damaged: &str) -> io::Result<Fields> {
        if b.len() != HEADER_SIZE || b[..16] != magic {
            return Err(bad(alien));
        }
        if !sealed(b) {
            return Err(bad(damaged));
        }
        Ok(Fields { block: b.to_vec(), load: true })
    }

    fn bytes<const N: usize>(&mut self, at: usize, v: [u8; N]) -> [u8; N] {
        if !self.load {
            put(&mut self.block, at, v);
        }
        get(&self.block, at)
    }

    fn u32s<const N: usize>(&mut self, fields: [(usize, &mut u32); N]) {
        for (at, v) in fields {
            *v = u32::from_le_bytes(self.bytes(at, v.to_le_bytes()));
        }
    }

    fn u64s<const N: usize>(&mut self, fields: [(usize, &mut u64); N]) {
        for (at, v) in fields {
            *v = u64::from_le_bytes(self.bytes(at, v.to_le_bytes()));
        }
    }

    fn uuids<const N: usize>(&mut self, fields: [(usize, &mut Uuid); N]) {
        for (at, v) in fields {
            v.0 = self.bytes(at, v.0);
        }
    }

    fn sealed(mut self) -> Vec<u8> {
        seal(&mut self.block);
        self.block
    }
}

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

const LABEL_AT: usize = 128;
const LABEL_LEN: usize = 64;

/// The header at the start of the NAS volume. The virtual disk that Windows sees starts at `data_offset`.
///
/// Layout: magic 0..16, version 16, flags 20, generation 24, image uuid 32, cache uuid 48, virtual size 64,
/// data offset 72, logical block 80, physical block 84, created 88, attached 96, sequence 104, marker 112,
/// label 128..192, CRC 4092. Headers written before sequence and marker existed hold zeros there.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImageHeader {
    pub version: u32,
    pub flags: u32,
    /// Counts attaches, so a cache can tell whether the volume was used elsewhere since.
    pub generation: u64,
    pub image_uuid: Uuid,
    pub cache_uuid: Uuid,
    pub virtual_size: u64,
    pub data_offset: u64,
    pub logical_block: u32,
    pub physical_block: u32,
    /// Seconds since the Unix epoch, as is `attached`.
    pub created: u64,
    pub attached: u64,
    /// Counts header writes; zero in headers that predate it.
    pub sequence: u64,
    /// The cache's verified log position when this was written, just before the NAS flush that makes
    /// the data before it durable: it is behind the cache only if the volume went back in time.
    pub marker: u64,
    /// At most 64 bytes are stored.
    pub label: String,
}

impl ImageHeader {
    fn fields(&mut self, f: &mut Fields) {
        f.u32s([
            (16, &mut self.version),
            (20, &mut self.flags),
            (80, &mut self.logical_block),
            (84, &mut self.physical_block),
        ]);
        f.uuids([(32, &mut self.image_uuid), (48, &mut self.cache_uuid)]);
        f.u64s([
            (24, &mut self.generation),
            (64, &mut self.virtual_size),
            (72, &mut self.data_offset),
            (88, &mut self.created),
            (96, &mut self.attached),
            (104, &mut self.sequence),
            (112, &mut self.marker),
        ]);
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut f = Fields::store(IMAGE_MAGIC);
        self.clone().fields(&mut f);
        let mut n = self.label.len().min(LABEL_LEN);
        while !self.label.is_char_boundary(n) {
            n -= 1;
        }
        f.block[LABEL_AT..LABEL_AT + n].copy_from_slice(&self.label.as_bytes()[..n]);
        f.sealed()
    }

    pub fn decode(b: &[u8]) -> io::Result<ImageHeader> {
        let mut f = Fields::load(b, IMAGE_MAGIC, "not a cachedisk volume header", "volume header checksum mismatch")?;
        let label = b[LABEL_AT..LABEL_AT + LABEL_LEN].split(|&c| c == 0).next().unwrap_or_default();
        let mut h = ImageHeader { label: String::from_utf8_lossy(label).into_owned(), ..Default::default() };
        h.fields(&mut f);
        if h.version != FORMAT_VERSION {
            return Err(bad(format!("volume header version {} is not supported", h.version)));
        }
        Ok(h)
    }
}

/// The valid copy with the higher key (the first on a tie), and its number.
fn newest<T, K: PartialOrd>(copies: [io::Result<T>; 2], key: impl Fn(&T) -> K) -> io::Result<(T, usize)> {
    match copies {
        [a, Ok(b)] if a.as_ref().map_or(true, |a| key(&b) > key(a)) => Ok((b, 1)),
        [a, _] => Ok((a?, 0)),
    }
}

#[derive(Debug)]
pub enum ImageState {
    Blank,
    /// The newest valid header; `copy` is 0 or 1.
    Formatted {
        header: ImageHeader,
        copy: usize,
    },
}

pub fn read_image(nas: &dyn Storage) -> io::Result<ImageState> {
    let mut blocks = [[0; HEADER_SIZE]; 2];
    for (block, off) in blocks.iter_mut().zip(IMAGE_HEADER_OFFSETS) {
        nas.read_at(off, block)?;
    }
    parse_image([&blocks[0], &blocks[1]])
}

pub(crate) fn parse_image(blocks: [&[u8]; 2]) -> io::Result<ImageState> {
    if blocks.iter().all(|b| b.iter().all(|&x| x == 0)) {
        return Ok(ImageState::Blank);
    }
    pick_image(blocks.map(ImageHeader::decode))
}

/// The newest of two decoded copies. The generation counts first, which also orders headers of
/// versions that leave the sequence at zero.
pub fn pick_image(copies: [io::Result<ImageHeader>; 2]) -> io::Result<ImageState> {
    let (header, copy) = newest(copies, |h| (h.generation, h.sequence))?;
    Ok(ImageState::Formatted { header, copy })
}

/// Writes the header that follows `h`, the newest one, over the copy that does not hold it, so that
/// a torn write leaves `h`. Returns what it wrote and to which copy. The caller flushes.
pub fn write_next_image(
    nas: &dyn Storage,
    h: &ImageHeader,
    copy: usize,
    change: impl FnOnce(&mut ImageHeader),
) -> io::Result<(ImageHeader, usize)> {
    let next = next_image(h, change);
    let other = 1 - copy.min(1);
    nas.write_at(IMAGE_HEADER_OFFSETS[other], &next.encode())?;
    Ok((next, other))
}

pub fn next_image(h: &ImageHeader, change: impl FnOnce(&mut ImageHeader)) -> ImageHeader {
    let mut next = h.clone();
    change(&mut next);
    next.sequence = h.sequence + 1;
    next
}

/// Closed cleanly, with its map saved.
pub const STATE_CLEAN: u32 = 1;
/// In use, or was at a crash.
pub const STATE_OPEN: u32 = 2;
/// `checkpoint_copy` when no cache map is saved.
pub const NO_CHECKPOINT: u32 = u32::MAX;

/// The cache device's superblock.
///
/// Layout: magic 0..16, version 16, state 20, sequence 24, cache uuid 32, image uuid 48, image generation 64,
/// total size 72, line size 80, block size 84, slot count 88, data offset 96, checkpoint offsets 104 and 112,
/// checkpoint area size 120, checkpoint copy 128, checkpoint entries 136, checkpoint CRC 144, log offset 152,
/// log size 160, created 168, closed 176, log tail 184, log tail sequence 192, log epoch 200, log head 208,
/// boot 216, log tail boot 224, CRC 4092.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Superblock {
    pub version: u32,
    pub state: u32,
    /// Counts superblock writes; the higher copy wins.
    pub sequence: u64,
    pub cache_uuid: Uuid,
    /// The volume this cache holds data of; nil until first attached.
    pub image_uuid: Uuid,
    /// The volume's generation when this cache last attached it.
    pub image_generation: u64,
    pub layout: Layout,
    /// The checkpoint area that holds the saved map, or [`NO_CHECKPOINT`].
    pub checkpoint_copy: u32,
    pub checkpoint_entries: u64,
    pub checkpoint_crc: u32,
    pub created: u64,
    pub closed: u64,
    /// Every log record before it is durable on the NAS.
    pub log_tail: u64,
    /// Sequence number of the record expected at the tail.
    pub log_tail_seq: u64,
    /// For the next records, at the last update.
    pub log_epoch: u64,
    /// End of the last record at a clean close, 0 otherwise.
    pub log_head: u64,
    /// Counts opens; stamped on log records.
    pub boot: u64,
    /// A record at the tail from an earlier boot than this is stale.
    pub log_tail_boot: u64,
}

/// Where everything lives on the cache device: superblocks in the first MiB, two areas for saved
/// maps, the write log, then the line slots. In bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    pub total: u64,
    pub line_size: u32,
    pub block_size: u32,
    pub slots: u64,
    pub data_offset: u64,
    pub checkpoint_offsets: [u64; 2],
    pub checkpoint_size: u64,
    pub log_offset: u64,
    /// 0 for a write-through cache.
    pub log_size: u64,
}

/// What the format accepts; tools should suggest at least [`SUGGESTED_MIN_LOG_SIZE`].
pub const MIN_LOG_SIZE: u64 = 1 << 20;
/// Holds several records of the largest size.
pub const SUGGESTED_MIN_LOG_SIZE: u64 = 64 << 20;

fn valid_log_size(size: u64) -> bool {
    size == 0 || (size % MIB == 0 && size >= MIN_LOG_SIZE)
}

/// Bytes a saved map of `slots` lines takes.
fn map_size(slots: u64) -> u64 {
    HEADER_SIZE as u64 + slots * ENTRY_SIZE as u64
}

impl Layout {
    pub fn compute(size: u64) -> Option<Layout> {
        Self::compute_with_log(size, 0)
    }

    /// `log_size` is 0 or whole MiB of at least [`MIN_LOG_SIZE`]. `None` if that or the device is unfit.
    pub fn compute_with_log(size: u64, log_size: u64) -> Option<Layout> {
        let total = size / MIB * MIB;
        if !valid_log_size(log_size) || total < 4 * MIB + log_size {
            return None;
        }
        let most_slots = (total - MIB - log_size) / (LINE_SIZE + 2 * ENTRY_SIZE as u64);
        let checkpoint_size = map_size(most_slots).next_multiple_of(MIB);
        let log_offset = MIB + 2 * checkpoint_size;
        let data_offset = log_offset + log_size;
        let slots = (total.checked_sub(data_offset)? / LINE_SIZE)
            .min((checkpoint_size - HEADER_SIZE as u64) / ENTRY_SIZE as u64);
        (2..=u32::MAX as u64).contains(&slots).then_some(Layout {
            total,
            line_size: LINE_SIZE as u32,
            block_size: BLOCK_SIZE as u32,
            slots,
            data_offset,
            checkpoint_offsets: [MIB, MIB + checkpoint_size],
            checkpoint_size,
            log_offset,
            log_size,
        })
    }

    /// Whether this version can use a layout read from a device of `device_size` bytes.
    pub fn validate(&self, device_size: u64) -> io::Result<()> {
        if self.total > device_size {
            return Err(bad(format!(
                "the cache was made for {} bytes but the device has only {device_size}",
                self.total
            )));
        }
        let [a, b] = self.checkpoint_offsets;
        let ok = self.line_size as u64 == LINE_SIZE
            && self.block_size as u64 == BLOCK_SIZE
            && (2..=u32::MAX as u64).contains(&self.slots)
            && valid_log_size(self.log_size)
            && self.log_offset % MIB == 0
            && self.data_offset % MIB == 0
            && a >= MIB
            && b >= a.saturating_add(self.checkpoint_size)
            && self.log_offset >= b.saturating_add(self.checkpoint_size)
            && self.data_offset >= self.log_offset.saturating_add(self.log_size)
            && self.checkpoint_size >= map_size(self.slots)
            && self.total >= self.data_offset.saturating_add(self.slots * LINE_SIZE);
        if !ok {
            return Err(bad(format!("unsupported cache layout {self:?}")));
        }
        Ok(())
    }
}

impl Superblock {
    fn fields(&mut self, f: &mut Fields) {
        let l = &mut self.layout;
        let [checkpoint_a, checkpoint_b] = &mut l.checkpoint_offsets;
        f.u32s([
            (16, &mut self.version),
            (20, &mut self.state),
            (80, &mut l.line_size),
            (84, &mut l.block_size),
            (128, &mut self.checkpoint_copy),
            (144, &mut self.checkpoint_crc),
        ]);
        f.uuids([(32, &mut self.cache_uuid), (48, &mut self.image_uuid)]);
        f.u64s([
            (24, &mut self.sequence),
            (64, &mut self.image_generation),
            (72, &mut l.total),
            (88, &mut l.slots),
            (96, &mut l.data_offset),
            (104, checkpoint_a),
            (112, checkpoint_b),
            (120, &mut l.checkpoint_size),
            (136, &mut self.checkpoint_entries),
            (152, &mut l.log_offset),
            (160, &mut l.log_size),
            (168, &mut self.created),
            (176, &mut self.closed),
            (184, &mut self.log_tail),
            (192, &mut self.log_tail_seq),
            (200, &mut self.log_epoch),
            (208, &mut self.log_head),
            (216, &mut self.boot),
            (224, &mut self.log_tail_boot),
        ]);
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut f = Fields::store(CACHE_MAGIC);
        self.clone().fields(&mut f);
        f.sealed()
    }

    pub fn decode(b: &[u8]) -> io::Result<Superblock> {
        let mut f = Fields::load(b, CACHE_MAGIC, "not a cachedisk cache", "cache superblock checksum mismatch")?;
        let mut s = Superblock::default();
        s.fields(&mut f);
        if s.version != FORMAT_VERSION {
            return Err(bad(format!("cache version {} is not supported; create the cache again", s.version)));
        }
        Ok(s)
    }
}

pub fn read_superblock(ssd: &dyn Storage) -> io::Result<Superblock> {
    let copies = SUPERBLOCK_OFFSETS.map(|off| {
        let mut b = [0; HEADER_SIZE];
        ssd.read_at(off, &mut b)?;
        Superblock::decode(&b)
    });
    Ok(newest(copies, |s| s.sequence)?.0)
}

/// Its sequence number chooses the copy, so the other keeps the previous state. The caller flushes.
pub fn write_superblock(ssd: &dyn Storage, s: &Superblock) -> io::Result<()> {
    ssd.write_at(SUPERBLOCK_OFFSETS[(s.sequence % 2) as usize], &s.encode())
}

/// The replacement queue a saved line was in.
pub const QUEUE_SMALL: u8 = 1;
pub const QUEUE_MAIN: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MapEntry {
    /// Offset on the virtual disk / [`LINE_SIZE`].
    pub line: u64,
    /// One bit per block that holds valid data.
    pub valid: u64,
    /// The valid blocks that have been read since they were cached.
    pub referenced: u64,
    pub slot: u32,
    pub freq: u8,
    pub queue: u8,
}

impl MapEntry {
    pub fn encode(&self, b: &mut [u8]) {
        put(b, 0, self.line.to_le_bytes());
        put(b, 8, self.valid.to_le_bytes());
        put(b, 16, self.referenced.to_le_bytes());
        put(b, 24, self.slot.to_le_bytes());
        put(b, 28, [self.freq, self.queue, 0, 0]);
    }

    pub fn decode(b: &[u8]) -> MapEntry {
        MapEntry {
            line: get_u64(b, 0),
            valid: get_u64(b, 8),
            referenced: get_u64(b, 16),
            slot: get_u32(b, 24),
            freq: b[28],
            queue: b[29],
        }
    }
}

/// The first block of a saved cache map; `crc` is that of its entries.
pub fn checkpoint_header(mut sequence: u64, mut entries: u64, mut crc: u32) -> Vec<u8> {
    let mut f = Fields::store(CHECKPOINT_MAGIC);
    f.u64s([(16, &mut sequence), (24, &mut entries)]);
    f.u32s([(32, &mut crc)]);
    f.sealed()
}

pub fn parse_checkpoint_header(b: &[u8]) -> io::Result<(u64, u64, u32)> {
    let damaged = "saved cache map header is damaged";
    Fields::load(b, CHECKPOINT_MAGIC, damaged, damaged)?;
    Ok((get_u64(b, 16), get_u64(b, 24), get_u32(b, 32)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{MemStorage, Storage};

    fn image() -> ImageHeader {
        ImageHeader {
            version: FORMAT_VERSION,
            flags: 0,
            generation: 7,
            image_uuid: Uuid::from_random([1; 16]),
            cache_uuid: Uuid::NIL,
            virtual_size: 100 << 30,
            data_offset: IMAGE_DATA_OFFSET,
            logical_block: 512,
            physical_block: 4096,
            created: 1_765_000_000,
            attached: 0,
            sequence: 3,
            marker: 1 << 30,
            label: "steam".into(),
        }
    }

    #[test]
    fn uuid_text() {
        let u = Uuid::from_random([0xab; 16]);
        let s = u.to_string();
        assert_eq!(s, "abababab-abab-4bab-abab-abababababab");
        assert_eq!(Uuid::parse(&s), Some(u));
        assert_eq!(Uuid::parse("abababababab4bababababababababab"), Some(u));
        assert_eq!(Uuid::parse("xyz"), None);
    }

    #[test]
    fn image_header_roundtrip_and_no_partition_signature() {
        let h = image();
        let b = h.encode();
        assert_eq!(ImageHeader::decode(&b).unwrap(), h);
        // Windows must never mistake the volume for an MBR or GPT disk.
        assert_eq!(&b[510..512], &[0, 0]);
        assert_ne!(&b[512..520], b"EFI PART");
        let mut bad = b.clone();
        bad[70] ^= 1;
        assert!(ImageHeader::decode(&bad).is_err());
    }

    #[test]
    fn newest_valid_image_copy_wins() {
        let nas = MemStorage::new(4 << 20, 4096);
        assert!(matches!(read_image(&nas).unwrap(), ImageState::Blank));
        let h = image();
        nas.write_at(IMAGE_HEADER_OFFSETS[0], &h.encode()).unwrap();
        let (h2, copy) = write_next_image(&nas, &h, 0, |h| h.marker += 1).unwrap();
        assert_eq!((h2.sequence, h2.marker, copy), (4, (1 << 30) + 1, 1));
        let (h3, copy) = write_next_image(&nas, &h2, 1, |h| h.generation += 1).unwrap();
        assert_eq!((h3.sequence, h3.generation, copy), (5, 8, 0));
        match read_image(&nas).unwrap() {
            ImageState::Formatted { header, copy } => assert_eq!((header, copy), (h3.clone(), 0)),
            s => panic!("{s:?}"),
        }
        // Damage copy A: copy B takes over.
        nas.write_at(0, &[0xffu8; 4096]).unwrap();
        match read_image(&nas).unwrap() {
            ImageState::Formatted { header, copy } => assert_eq!((header, copy), (h2, 1)),
            s => panic!("{s:?}"),
        }
        nas.write_at(64 << 10, &[0xffu8; 4096]).unwrap();
        assert!(read_image(&nas).is_err());
    }

    #[test]
    fn a_higher_generation_wins_over_a_higher_sequence() {
        // A version that predates the sequence writes zeros there: its
        // header is newer when its generation is.
        let mut old = image();
        old.generation = 9;
        old.sequence = 0;
        let new = image();
        match pick_image([Ok(new.clone()), Ok(old.clone())]).unwrap() {
            ImageState::Formatted { header, copy } => assert_eq!((header.generation, copy), (9, 1)),
            s => panic!("{s:?}"),
        }
        let mut same_gen = new.clone();
        same_gen.sequence += 1;
        match pick_image([Ok(same_gen), Ok(new)]).unwrap() {
            ImageState::Formatted { header, copy } => assert_eq!((header.sequence, copy), (4, 0)),
            s => panic!("{s:?}"),
        }
    }

    #[test]
    fn layouts() {
        assert!(Layout::compute(3 << 20).is_none());
        let small = Layout::compute(8 << 20).unwrap();
        assert!(small.slots >= 2);
        small.validate(8 << 20).unwrap();
        for size in [48u64 << 30, (1 << 40) + 12345, 4 << 40] {
            let l = Layout::compute(size).unwrap();
            l.validate(size).unwrap();
            assert!(l.data_offset + l.slots * LINE_SIZE <= l.total);
            // Nearly all of the device holds data.
            assert!(l.slots * LINE_SIZE * 1000 / size >= 998, "{l:?}");
        }
        assert!(Layout::compute(48 << 30).unwrap().validate(1 << 30).is_err());
    }

    #[test]
    fn layouts_with_a_log() {
        assert!(Layout::compute_with_log(1 << 30, 1 << 19).is_none(), "too small a log");
        assert!(Layout::compute_with_log(1 << 30, MIN_LOG_SIZE + 4096).is_none(), "not whole MiB");
        assert!(Layout::compute_with_log(MIN_LOG_SIZE + 2 * MIB, MIN_LOG_SIZE).is_none(), "no room for slots");
        for (size, log) in
            [(16u64 << 20, MIN_LOG_SIZE), (256 << 20, 64 << 20), (48 << 30, 8 << 30), ((1 << 40) + 12345, 32 << 30)]
        {
            let l = Layout::compute_with_log(size, log).unwrap();
            l.validate(size).unwrap();
            assert_eq!(l.log_size, log);
            assert_eq!(l.log_offset, l.checkpoint_offsets[1] + l.checkpoint_size);
            assert_eq!(l.data_offset, l.log_offset + log);
            assert!(l.data_offset + l.slots * LINE_SIZE <= l.total);
        }
        // Without a log the layout is what earlier versions made.
        let a = Layout::compute(48 << 30).unwrap();
        assert_eq!(a.log_offset, a.data_offset);
        assert_eq!(a, Layout::compute_with_log(48 << 30, 0).unwrap());
    }

    #[test]
    fn superblock_roundtrip_and_alternation() {
        let ssd = MemStorage::new(64 << 20, 4096);
        let mut s = Superblock {
            version: FORMAT_VERSION,
            state: STATE_CLEAN,
            sequence: 1,
            cache_uuid: Uuid::from_random([2; 16]),
            image_uuid: Uuid::NIL,
            image_generation: 0,
            layout: Layout::compute(64 << 20).unwrap(),
            checkpoint_copy: NO_CHECKPOINT,
            checkpoint_entries: 0,
            checkpoint_crc: 0,
            created: 1,
            closed: 0,
            log_tail: 5 << 20,
            log_tail_seq: 9,
            log_epoch: 3,
            log_head: 0,
            boot: 2,
            log_tail_boot: 2,
        };
        assert_eq!(Superblock::decode(&s.encode()).unwrap(), s);
        write_superblock(&ssd, &s).unwrap();
        s.sequence = 2;
        s.state = STATE_OPEN;
        write_superblock(&ssd, &s).unwrap();
        assert_eq!(read_superblock(&ssd).unwrap(), s);
        ssd.write_at(0, &[0u8; 4096]).unwrap(); // lose the newer copy (A)
        assert_eq!(read_superblock(&ssd).unwrap().sequence, 1);
    }

    #[test]
    fn map_entry_roundtrip() {
        let e = MapEntry { line: 123_456, valid: u64::MAX - 5, referenced: 3, slot: 77, freq: 2, queue: QUEUE_MAIN };
        let mut b = [0u8; ENTRY_SIZE];
        e.encode(&mut b);
        assert_eq!(MapEntry::decode(&b), e);
        let h = checkpoint_header(9, 10, 11);
        assert_eq!(parse_checkpoint_header(&h).unwrap(), (9, 10, 11));
    }
}
