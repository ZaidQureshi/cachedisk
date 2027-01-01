//! PDU framing (RFC 7143, section 11): a 48-byte Basic Header Segment (BHS), Additional Header Segments
//! (AHS) and a data segment padded to 4 bytes. There are no digests.

use std::io::{self, IoSlice, Read, Write};

pub const BHS_LEN: usize = 48;
pub const RESERVED_TAG: u32 = 0xffff_ffff;

/// Opcodes; those from 0x20 on are the target's.
pub mod op {
    pub const NOP_OUT: u8 = 0x00;
    pub const SCSI_CMD: u8 = 0x01;
    pub const TMF_REQ: u8 = 0x02;
    pub const LOGIN_REQ: u8 = 0x03;
    pub const TEXT_REQ: u8 = 0x04;
    pub const DATA_OUT: u8 = 0x05;
    pub const LOGOUT_REQ: u8 = 0x06;
    pub const SNACK_REQ: u8 = 0x10;
    pub const NOP_IN: u8 = 0x20;
    pub const SCSI_RSP: u8 = 0x21;
    pub const TMF_RSP: u8 = 0x22;
    pub const LOGIN_RSP: u8 = 0x23;
    pub const TEXT_RSP: u8 = 0x24;
    pub const DATA_IN: u8 = 0x25;
    pub const LOGOUT_RSP: u8 = 0x26;
    pub const R2T: u8 = 0x31;
    pub const ASYNC_MSG: u8 = 0x32;
    pub const REJECT: u8 = 0x3f;
}

/// Reject reasons (RFC 7143, 11.17.1).
pub mod reject {
    pub const DATA_DIGEST_ERROR: u8 = 0x02;
    pub const SNACK_REJECT: u8 = 0x03;
    pub const PROTOCOL_ERROR: u8 = 0x04;
    pub const COMMAND_NOT_SUPPORTED: u8 = 0x05;
    pub const IMMEDIATE_COMMAND_REJECT: u8 = 0x06;
    pub const TASK_IN_PROGRESS: u8 = 0x07;
    pub const INVALID_DATA_ACK: u8 = 0x08;
    pub const INVALID_PDU_FIELD: u8 = 0x09;
    pub const OUT_OF_RESOURCES: u8 = 0x0a;
    pub const WAITING_FOR_LOGOUT: u8 = 0x0c;
}

/// Fields are big-endian.
#[derive(Clone, Copy)]
pub struct Bhs(pub [u8; BHS_LEN]);

impl Default for Bhs {
    fn default() -> Self {
        Bhs([0; BHS_LEN])
    }
}

impl std::fmt::Debug for Bhs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (op, flags, itt, dlen) = (self.opcode(), self.flags(), self.itt(), self.data_len());
        write!(f, "Bhs {{ op: {op:#04x}, flags: {flags:#04x}, itt: {itt:#x}, dlen: {dlen} }}")
    }
}

impl Bhs {
    pub fn new(opcode: u8) -> Self {
        let mut b = Bhs::default();
        b.0[0] = opcode & 0x3f;
        b
    }

    pub fn opcode(&self) -> u8 {
        self.0[0] & 0x3f
    }

    pub fn is_immediate(&self) -> bool {
        self.0[0] & 0x40 != 0
    }

    pub fn flags(&self) -> u8 {
        self.0[1]
    }

    pub fn set_flags(&mut self, flags: u8) {
        self.0[1] = flags;
    }

    /// In bytes.
    pub fn ahs_len(&self) -> usize {
        self.0[4] as usize * 4
    }

    pub fn data_len(&self) -> usize {
        self.u32_at(4) as usize & 0xff_ffff
    }

    pub fn set_data_len(&mut self, len: usize) {
        assert!(len < 1 << 24, "data segment too long");
        self.0[5..8].copy_from_slice(&(len as u32).to_be_bytes()[1..]);
    }

    pub fn u8_at(&self, off: usize) -> u8 {
        self.0[off]
    }

    pub fn set_u8(&mut self, off: usize, v: u8) {
        self.0[off] = v;
    }

    pub fn u16_at(&self, off: usize) -> u16 {
        u16::from_be_bytes([self.0[off], self.0[off + 1]])
    }

    pub fn set_u16(&mut self, off: usize, v: u16) {
        self.0[off..off + 2].copy_from_slice(&v.to_be_bytes());
    }

    pub fn u32_at(&self, off: usize) -> u32 {
        u32::from_be_bytes(self.0[off..off + 4].try_into().unwrap())
    }

    pub fn set_u32(&mut self, off: usize, v: u32) {
        self.0[off..off + 4].copy_from_slice(&v.to_be_bytes());
    }

    /// The raw LUN field; see [`decode_lun`].
    pub fn lun(&self) -> u64 {
        u64::from_be_bytes(self.0[8..16].try_into().unwrap())
    }

    pub fn set_lun(&mut self, lun: u64) {
        self.0[8..16].copy_from_slice(&lun.to_be_bytes());
    }

    pub fn itt(&self) -> u32 {
        self.u32_at(16)
    }

    pub fn set_itt(&mut self, v: u32) {
        self.set_u32(16, v);
    }
}

/// The LUN of a SAM field in peripheral (one byte) or flat (14 bits) addressing; `None` for any other.
pub fn decode_lun(raw: u64) -> Option<u16> {
    let top = (raw >> 48) as u16;
    match top >> 14 {
        _ if raw << 16 != 0 => None,
        0 if top < 256 => Some(top),
        1 => Some(top & 0x3fff),
        _ => None,
    }
}

pub fn padding(len: usize) -> usize {
    len.wrapping_neg() % 4
}

pub fn read_bhs<R: Read>(r: &mut R) -> io::Result<Bhs> {
    let mut b = Bhs::default();
    r.read_exact(&mut b.0)?;
    Ok(b)
}

/// Like [`read_bhs`], but `None` if the stream ends before the header rather than inside it.
pub fn next_bhs<R: Read>(r: &mut R) -> io::Result<Option<Bhs>> {
    let mut b = Bhs::default();
    let mut got = 0;
    while got < BHS_LEN {
        match r.read(&mut b.0[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "stream ended inside a header")),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(Some(b))
}

pub fn skip<R: Read>(r: &mut R, mut len: usize) -> io::Result<()> {
    let mut scratch = [0; 4096];
    while len > 0 {
        let n = len.min(scratch.len());
        r.read_exact(&mut scratch[..n])?;
        len -= n;
    }
    Ok(())
}

/// Reads of at least this size bypass the buffer of a [`PduReader`].
const DIRECT_READ_MIN: usize = 16 * 1024;

/// A buffered reader: many small PDUs cost one system call, while large data segments go straight to
/// their destination and are copied only once.
pub struct PduReader<R> {
    inner: R,
    buf: Box<[u8]>,
    pos: usize,
    filled: usize,
}

impl<R: Read> PduReader<R> {
    pub fn new(inner: R, capacity: usize) -> Self {
        PduReader { inner, buf: vec![0; capacity.max(DIRECT_READ_MIN)].into(), pos: 0, filled: 0 }
    }
}

impl<R: Read> Read for PduReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos == self.filled {
            if out.len() >= DIRECT_READ_MIN {
                return self.inner.read(out);
            }
            self.filled = self.inner.read(&mut self.buf)?;
            self.pos = 0;
        }
        let n = (self.filled - self.pos).min(out.len());
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Fills `dst` with a data segment and discards its padding.
pub fn read_data<R: Read>(r: &mut R, dst: &mut [u8]) -> io::Result<()> {
    r.read_exact(dst)?;
    r.read_exact(&mut [0; 3][..padding(dst.len())])
}

pub fn skip_data<R: Read>(r: &mut R, len: usize) -> io::Result<()> {
    skip(r, len + padding(len))
}

/// Writes header, data and padding. The header must already hold the length of `data`.
pub fn write_pdu<W: Write>(w: &mut W, bhs: &Bhs, data: &[u8]) -> io::Result<()> {
    debug_assert_eq!(bhs.data_len(), data.len());
    let pad = &[0; 3][..padding(data.len())];
    write_all_vectored(w, &mut [IoSlice::new(&bhs.0), IoSlice::new(data), IoSlice::new(pad)])
}

/// `Write::write_all_vectored` is not stable yet.
pub fn write_all_vectored<W: Write>(w: &mut W, mut bufs: &mut [IoSlice<'_>]) -> io::Result<()> {
    // Drops empty slices at the front, which would make a write return 0.
    IoSlice::advance_slices(&mut bufs, 0);
    while !bufs.is_empty() {
        match w.write_vectored(bufs) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "failed to write whole buffer")),
            Ok(n) => IoSlice::advance_slices(&mut bufs, n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_len_roundtrip() {
        let mut b = Bhs::new(op::SCSI_RSP);
        b.set_data_len(0x12_3456);
        assert_eq!(b.data_len(), 0x12_3456);
        assert_eq!(b.opcode(), op::SCSI_RSP);
    }

    #[test]
    fn padding_values() {
        assert_eq!(padding(0), 0);
        assert_eq!(padding(1), 3);
        assert_eq!(padding(2), 2);
        assert_eq!(padding(3), 1);
        assert_eq!(padding(4), 0);
    }

    #[test]
    fn lun_decoding() {
        assert_eq!(decode_lun(0), Some(0));
        assert_eq!(decode_lun(0x0001_0000_0000_0000), Some(1));
        assert_eq!(decode_lun(0x4001_0000_0000_0000), Some(1));
        assert_eq!(decode_lun(0x0000_0000_0000_0001), None);
    }

    #[test]
    fn next_bhs_tells_a_clean_end_from_a_cut_header() {
        let mut empty = std::io::Cursor::new(Vec::new());
        assert!(next_bhs(&mut empty).unwrap().is_none());
        let mut cut = std::io::Cursor::new(vec![0u8; 20]);
        assert_eq!(next_bhs(&mut cut).unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
        let mut whole = std::io::Cursor::new(Bhs::new(op::NOP_IN).0.to_vec());
        assert_eq!(next_bhs(&mut whole).unwrap().unwrap().opcode(), op::NOP_IN);
    }

    #[test]
    fn write_then_read() {
        let mut b = Bhs::new(op::NOP_IN);
        b.set_data_len(5);
        let mut out = Vec::new();
        write_pdu(&mut out, &b, b"hello").unwrap();
        assert_eq!(out.len(), 48 + 8);
        let mut cur = std::io::Cursor::new(out);
        let h = read_bhs(&mut cur).unwrap();
        let mut d = vec![0u8; h.data_len()];
        read_data(&mut cur, &mut d).unwrap();
        assert_eq!(&d, b"hello");
    }

    /// Returns at most `step` bytes per read, like a socket under load.
    struct Trickle<'a> {
        data: &'a [u8],
        step: usize,
    }

    impl Read for Trickle<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let n = self.step.min(out.len()).min(self.data.len());
            out[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            Ok(n)
        }
    }

    #[test]
    fn pdu_reader_mixes_buffered_and_direct_reads() {
        let stream: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        for step in [1usize, 7, 4096, 100_000, usize::MAX] {
            let mut r = PduReader::new(Trickle { data: &stream, step }, 32 * 1024);
            let mut got = Vec::new();
            // Small header-sized reads, then a large data segment, repeated.
            for size in [48usize, 70_000, 48, 5, 120_000, 48, 1_000] {
                let mut b = vec![0u8; size];
                r.read_exact(&mut b).unwrap();
                got.extend_from_slice(&b);
            }
            assert_eq!(got[..], stream[..got.len()], "step {}", step);
        }
    }
}
