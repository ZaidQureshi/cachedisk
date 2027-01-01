//! XDR (RFC 4506): big-endian, and every item padded with zeros to a multiple of four bytes.

pub(crate) struct Enc {
    pub buf: Vec<u8>,
}

impl Enc {
    pub fn new() -> Enc {
        Enc { buf: Vec::with_capacity(256) }
    }

    pub fn u32(&mut self, v: u32) -> &mut Enc {
        self.fixed(&v.to_be_bytes())
    }

    pub fn u64(&mut self, v: u64) -> &mut Enc {
        self.fixed(&v.to_be_bytes())
    }

    pub fn bool(&mut self, v: bool) -> &mut Enc {
        self.u32(v.into())
    }

    /// Opaque data whose length the reader knows.
    pub fn fixed(&mut self, b: &[u8]) -> &mut Enc {
        self.buf.extend_from_slice(b);
        self.buf.extend_from_slice(pad(b.len()));
        self
    }

    /// Opaque data or a string, after its length.
    pub fn opaque(&mut self, b: &[u8]) -> &mut Enc {
        self.u32(b.len() as u32).fixed(b)
    }
}

/// The zeros after an item of `len` bytes.
pub(crate) fn pad(len: usize) -> &'static [u8] {
    &[0; 3][..len.wrapping_neg() % 4]
}

/// The data ends early, or a length is out of bounds.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Short;

pub(crate) struct Dec<'a> {
    rest: &'a [u8],
    len: usize,
}

impl<'a> Dec<'a> {
    pub fn new(b: &'a [u8]) -> Dec<'a> {
        Dec { rest: b, len: b.len() }
    }

    /// How many bytes were read.
    pub fn pos(&self) -> usize {
        self.len - self.rest.len()
    }

    pub fn u32(&mut self) -> Result<u32, Short> {
        let (v, rest) = self.rest.split_first_chunk().ok_or(Short)?;
        self.rest = rest;
        Ok(u32::from_be_bytes(*v))
    }

    pub fn u64(&mut self) -> Result<u64, Short> {
        let (v, rest) = self.rest.split_first_chunk().ok_or(Short)?;
        self.rest = rest;
        Ok(u64::from_be_bytes(*v))
    }

    pub fn bool(&mut self) -> Result<bool, Short> {
        Ok(self.u32()? != 0)
    }

    pub fn fixed(&mut self, len: usize) -> Result<&'a [u8], Short> {
        let v = self.rest.get(..len).ok_or(Short)?;
        self.rest = self.rest.get(len + pad(len).len()..).ok_or(Short)?;
        Ok(v)
    }

    pub fn opaque(&mut self, max: usize) -> Result<&'a [u8], Short> {
        match self.u32()? as usize {
            len if len <= max => self.fixed(len),
            _ => Err(Short),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_with_padding() {
        let mut e = Enc::new();
        e.u32(7).u64(1 << 40).opaque(b"abcde").bool(true).fixed(&[1, 2, 3]);
        assert_eq!(e.buf.len(), 4 + 8 + 4 + 8 + 4 + 4);
        let mut d = Dec::new(&e.buf);
        assert_eq!(d.u32().unwrap(), 7);
        assert_eq!(d.u64().unwrap(), 1 << 40);
        assert_eq!(d.pos(), 12);
        assert_eq!(d.opaque(64).unwrap(), b"abcde");
        assert!(d.bool().unwrap());
        assert_eq!(d.fixed(3).unwrap(), &[1, 2, 3]);
        assert_eq!(d.pos(), e.buf.len());
        assert!(d.u32().is_err());
    }

    #[test]
    fn rejects_oversized_or_short_opaque() {
        let mut e = Enc::new();
        e.opaque(&[0u8; 100]);
        assert!(Dec::new(&e.buf).opaque(64).is_err());
        assert!(Dec::new(&e.buf[..50]).opaque(200).is_err());
        assert_eq!(pad(0), &[] as &[u8]);
        assert_eq!(pad(5).len(), 3);
    }
}
