use iscsi_target::BlockDevice;
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;

const CHUNK: usize = 1 << 20;

/// `None` reads as zeros.
type Chunk = Option<Box<[u8]>>;

/// A disk in memory, which a chunk takes when it is first written. It can grow, as a volume on a NAS does,
/// up to the room it was made with.
pub struct RamDisk {
    block_size: u32,
    physical_exponent: u8,
    num_blocks: AtomicU64,
    chunks: Vec<RwLock<Chunk>>,
}

fn allocated(chunk: &mut Chunk) -> &mut [u8] {
    chunk.get_or_insert_with(|| vec![0; CHUNK].into())
}

impl RamDisk {
    #[cfg(test)]
    pub fn new(bytes: u64, block_size: u32, physical_exponent: u8) -> Self {
        RamDisk::with_room(bytes, bytes, block_size, physical_exponent)
    }

    /// A disk of `bytes` that can grow to `room` bytes.
    pub fn with_room(bytes: u64, room: u64, block_size: u32, physical_exponent: u8) -> Self {
        let block = u64::from(block_size);
        let chunks = (room.max(bytes) / block * block).div_ceil(CHUNK as u64);
        RamDisk {
            block_size,
            physical_exponent,
            num_blocks: AtomicU64::new(bytes / block),
            chunks: (0..chunks).map(|_| RwLock::default()).collect(),
        }
    }

    fn bytes(&self) -> u64 {
        self.num_blocks() * u64::from(self.block_size)
    }

    pub fn grow(&self, bytes: u64) -> Result<(), String> {
        let block = u64::from(self.block_size);
        let (blocks, now) = (bytes / block, self.bytes());
        if blocks * block < now {
            return Err(format!("the disk is {now} bytes; it does not shrink"));
        }
        let room = self.chunks.len() * CHUNK;
        if blocks * block > room as u64 {
            return Err(format!("it has room for {room} bytes at most"));
        }
        self.num_blocks.store(blocks, Ordering::Release);
        Ok(())
    }

    /// Takes the memory of the whole disk now, so that a benchmark's writes don't pay for page faults.
    pub fn prefault(&self) {
        for chunk in &self.chunks[..self.bytes().div_ceil(CHUNK as u64) as usize] {
            for page in allocated(&mut chunk.write().unwrap()).chunks_mut(4096) {
                page[0] = std::hint::black_box(0);
            }
        }
    }

    /// The chunks that hold a request's bytes, each with the place in the chunk and the range in the request.
    fn pieces(
        &self,
        lba: u64,
        bytes: usize,
    ) -> io::Result<impl Iterator<Item = (&RwLock<Chunk>, usize, Range<usize>)> + '_> {
        let block = self.block_size as usize;
        let end = lba.checked_add((bytes / block) as u64);
        if bytes % block != 0 || !end.is_some_and(|e| e <= self.num_blocks()) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "request outside the disk"));
        }
        let mut done = 0;
        Ok(std::iter::from_fn(move || {
            let off = lba * block as u64 + done as u64;
            let at = off as usize % CHUNK;
            let piece = done..bytes.min(done + CHUNK - at);
            done = piece.end;
            (!piece.is_empty()).then(|| (&self.chunks[(off / CHUNK as u64) as usize], at, piece))
        }))
    }
}

impl BlockDevice for RamDisk {
    fn block_size(&self) -> u32 {
        self.block_size
    }

    fn physical_exponent(&self) -> u8 {
        self.physical_exponent
    }

    fn num_blocks(&self) -> u64 {
        self.num_blocks.load(Ordering::Acquire)
    }

    fn read(&self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        for (chunk, at, piece) in self.pieces(lba, buf.len())? {
            let to = &mut buf[piece];
            match &*chunk.read().unwrap() {
                Some(c) => to.copy_from_slice(&c[at..at + to.len()]),
                None => to.fill(0),
            }
        }
        Ok(())
    }

    fn write(&self, lba: u64, buf: &[u8], _fua: bool) -> io::Result<()> {
        for (chunk, at, piece) in self.pieces(lba, buf.len())? {
            allocated(&mut chunk.write().unwrap())[at..at + piece.len()].copy_from_slice(&buf[piece]);
        }
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        Ok(())
    }

    fn unmap(&self, lba: u64, blocks: u64) -> io::Result<()> {
        for (chunk, at, piece) in self.pieces(lba, blocks as usize * self.block_size as usize)? {
            let mut chunk = chunk.write().unwrap();
            if piece.len() == CHUNK {
                *chunk = None;
            } else if let Some(c) = &mut *chunk {
                c[at..at + piece.len()].fill(0);
            }
        }
        Ok(())
    }

    fn unmap_reads_zero(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_roundtrip_across_chunks() {
        let d = RamDisk::new(4 << 20, 512, 3);
        let data: Vec<u8> = (0..3 * 512).map(|i| (i % 251) as u8).collect();
        let lba = (CHUNK as u64 / 512) - 1; // straddles the first chunk boundary
        d.write(lba, &data, false).unwrap();
        let mut back = vec![0u8; data.len()];
        d.read(lba, &mut back).unwrap();
        assert_eq!(back, data);
        d.unmap(lba, 3).unwrap();
        d.read(lba, &mut back).unwrap();
        assert!(back.iter().all(|&b| b == 0));
    }

    #[test]
    fn rejects_out_of_range() {
        let d = RamDisk::new(1 << 20, 512, 3);
        let mut buf = vec![0u8; 1024];
        assert!(d.read(2047, &mut buf).is_err());
    }

    #[test]
    fn grows_within_its_room() {
        let d = RamDisk::with_room(1 << 20, 4 << 20, 512, 3);
        let mut buf = vec![7u8; 512];
        assert!(d.write(2048, &buf, false).is_err());
        d.grow(3 << 20).unwrap();
        assert_eq!(d.num_blocks(), 6144);
        d.write(2048, &buf, false).unwrap();
        buf.fill(0);
        d.read(2048, &mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 7));
        assert!(d.grow(2 << 20).unwrap_err().contains("does not shrink"));
        assert!(d.grow(5 << 20).unwrap_err().contains("room"));
        assert_eq!(d.num_blocks(), 6144);
    }
}
