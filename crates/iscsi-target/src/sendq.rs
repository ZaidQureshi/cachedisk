//! The writer's send queue: PDUs go out in vectored calls of whole PDUs. Headers, small data segments and
//! padding are copied into one buffer; large segments are sent from the buffers they were read into.

use crate::pdu::{self, Bhs, BHS_LEN};
use aligned_buf::AlignedBuf;
use std::io::{self, IoSlice, Write};

/// From this length on, a copy costs more than another slice in the send call.
pub(crate) const DIRECT_MIN: usize = 16 * 1024;

pub(crate) struct SendQueue<W> {
    out: W,
    /// The PDUs but for the kept data.
    bytes: Vec<u8>,
    pdus: Vec<Pdu>,
    bufs: Vec<AlignedBuf>,
    /// Bytes to send from `bufs`.
    kept_len: usize,
    max_send: usize,
}

struct Pdu {
    /// To send, with the kept data.
    len: usize,
    /// In `bytes`.
    end: usize,
    /// The index and range of a kept buffer to send after the header.
    kept: Option<(usize, usize, usize)>,
}

impl<W: Write> SendQueue<W> {
    /// A call carries up to `max_send` bytes; a longer PDU goes alone.
    pub(crate) fn new(out: W, max_send: usize) -> Self {
        let bytes = Vec::with_capacity(64 * 1024);
        SendQueue { out, bytes, pdus: Vec::new(), bufs: Vec::new(), kept_len: 0, max_send }
    }

    pub(crate) fn get_ref(&self) -> &W {
        &self.out
    }

    /// Queues a PDU with a copy of its data.
    pub(crate) fn pdu(&mut self, bhs: &Bhs, data: &[u8]) {
        self.push(bhs, data, data.len(), None);
    }

    /// Keeps a buffer until the next send; returns its index, for [`SendQueue::pdu_kept`].
    pub(crate) fn keep(&mut self, buf: AlignedBuf) -> usize {
        self.bufs.push(buf);
        self.bufs.len() - 1
    }

    /// Queues a PDU whose data is `start..end` of a kept buffer.
    pub(crate) fn pdu_kept(&mut self, bhs: &Bhs, buf: usize, start: usize, end: usize) {
        self.kept_len += end - start;
        self.push(bhs, &[], end - start, Some((buf, start, end)));
    }

    fn push(&mut self, bhs: &Bhs, copied: &[u8], data_len: usize, kept: Option<(usize, usize, usize)>) {
        debug_assert_eq!(bhs.data_len(), data_len);
        self.bytes.extend_from_slice(&bhs.0);
        self.bytes.extend_from_slice(copied);
        self.bytes.extend_from_slice(&[0; 3][..pdu::padding(data_len)]);
        self.pdus.push(Pdu { len: BHS_LEN + data_len + pdu::padding(data_len), end: self.bytes.len(), kept });
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.bytes.is_empty() && self.pdus.is_empty()
    }

    /// In bytes.
    pub(crate) fn len(&self) -> usize {
        self.bytes.len() + self.kept_len
    }

    /// Sends what is queued. Then hands the kept buffers to `done`, also after an error.
    pub(crate) fn send(&mut self, done: impl FnMut(AlignedBuf)) -> io::Result<()> {
        let r = self.write();
        self.bytes.clear();
        self.pdus.clear();
        self.kept_len = 0;
        self.bufs.drain(..).for_each(done);
        r
    }

    fn write(&mut self) -> io::Result<()> {
        let mut pdus = self.pdus.iter().peekable();
        let mut at = 0; // in `bytes`
        while pdus.peek().is_some() {
            let mut call = Vec::new();
            let (mut size, mut run) = (0, at); // of this call; where its copied bytes not in a slice yet begin
            while let Some(p) = pdus.next_if(|p| size == 0 || size + p.len <= self.max_send) {
                size += p.len;
                if let Some((buf, start, end)) = p.kept {
                    let header_end = at + BHS_LEN;
                    call.push(IoSlice::new(&self.bytes[run..header_end]));
                    call.push(IoSlice::new(&self.bufs[buf][start..end]));
                    run = header_end;
                }
                at = p.end;
            }
            if run < at {
                call.push(IoSlice::new(&self.bytes[run..at]));
            }
            pdu::write_all_vectored(&mut self.out, &mut call)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records each write call's slices.
    #[derive(Default)]
    struct Calls {
        calls: Vec<Vec<Vec<u8>>>,
        /// Accept at most this many bytes per call (0: all).
        max: usize,
    }

    impl Write for Calls {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.write_vectored(&[IoSlice::new(buf)])
        }
        fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
            let mut left = if self.max == 0 { usize::MAX } else { self.max };
            let mut call = Vec::new();
            for b in bufs {
                let n = b.len().min(left);
                if n > 0 {
                    call.push(b[..n].to_vec());
                }
                left -= n;
            }
            let n = call.iter().map(Vec::len).sum();
            self.calls.push(call);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn header(len: usize, tag: u8) -> Bhs {
        let mut h = Bhs([tag; pdu::BHS_LEN]);
        h.set_data_len(len);
        h
    }

    fn sent(q: &SendQueue<Calls>) -> Vec<u8> {
        q.out.calls.iter().flatten().flatten().copied().collect()
    }

    #[test]
    fn small_pdus_go_out_in_one_piece() {
        let mut q = SendQueue::new(Calls::default(), usize::MAX);
        q.pdu(&header(5, 1), &[9; 5]);
        q.pdu(&header(0, 2), &[]);
        assert!(!q.is_empty());
        q.send(|_| panic!("no buffers were kept")).unwrap();
        assert!(q.is_empty());
        assert_eq!(q.out.calls.len(), 1);
        assert_eq!(q.out.calls[0].len(), 1, "one slice");
        let mut want = header(5, 1).0.to_vec();
        want.extend_from_slice(&[9; 5]);
        want.extend_from_slice(&[0; 3]); // padding
        want.extend_from_slice(&header(0, 2).0);
        assert_eq!(sent(&q), want);
    }

    #[test]
    fn kept_buffers_are_sent_without_copies_and_handed_back() {
        let mut q = SendQueue::new(Calls::default(), usize::MAX);
        let mut buf = AlignedBuf::zeroed(3 * DIRECT_MIN);
        for (i, b) in buf.iter_mut().enumerate() {
            *b = i as u8;
        }
        let copy = buf.to_vec();
        let ptr = buf.as_ptr();
        q.pdu(&header(2, 7), &[1, 2]);
        let k = q.keep(buf);
        q.pdu_kept(&header(2 * DIRECT_MIN, 3), k, 0, 2 * DIRECT_MIN);
        q.pdu_kept(&header(DIRECT_MIN - 1, 4), k, 2 * DIRECT_MIN, 3 * DIRECT_MIN - 1);
        q.pdu(&header(0, 5), &[]);
        // Four headers, two data bytes and two of padding, one more byte
        // of padding, and the kept pieces.
        assert_eq!(q.len(), 4 * 48 + 2 + 2 + 1 + (3 * DIRECT_MIN - 1));
        let mut back = Vec::new();
        q.send(|b| back.push(b)).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].as_ptr(), ptr, "the same buffer comes back");
        // One call: [h7 + data + pad + h3], data, [h4], data, [pad + h5].
        assert_eq!(q.out.calls.len(), 1);
        let lens: Vec<usize> = q.out.calls[0].iter().map(Vec::len).collect();
        assert_eq!(lens, [48 + 2 + 2 + 48, 2 * DIRECT_MIN, 48, DIRECT_MIN - 1, 1 + 48]);
        let mut want = header(2, 7).0.to_vec();
        want.extend_from_slice(&[1, 2, 0, 0]);
        want.extend_from_slice(&header(2 * DIRECT_MIN, 3).0);
        want.extend_from_slice(&copy[..2 * DIRECT_MIN]);
        want.extend_from_slice(&header(DIRECT_MIN - 1, 4).0);
        want.extend_from_slice(&copy[2 * DIRECT_MIN..3 * DIRECT_MIN - 1]);
        want.push(0);
        want.extend_from_slice(&header(0, 5).0);
        assert_eq!(sent(&q), want);
        // The queue is empty and usable again.
        assert_eq!(q.len(), 0);
        q.pdu(&header(0, 6), &[]);
        q.send(|_| panic!("nothing kept")).unwrap();
        assert_eq!(q.out.calls.len(), 2);
    }

    #[test]
    fn partial_writes_resume_where_they_stopped() {
        let mut q = SendQueue::new(Calls { max: 1000, ..Calls::default() }, usize::MAX);
        let buf = AlignedBuf::zeroed(DIRECT_MIN);
        let copy = buf.to_vec();
        let k = q.keep(buf);
        q.pdu_kept(&header(DIRECT_MIN, 1), k, 0, DIRECT_MIN);
        q.pdu(&header(1, 2), &[8]);
        let mut n = 0;
        q.send(|_| n += 1).unwrap();
        assert_eq!(n, 1);
        assert!(q.out.calls.len() > DIRECT_MIN / 1000);
        let mut want = header(DIRECT_MIN, 1).0.to_vec();
        want.extend_from_slice(&copy);
        want.extend_from_slice(&header(1, 2).0);
        want.extend_from_slice(&[8, 0, 0, 0]);
        assert_eq!(sent(&q), want);
    }

    #[test]
    fn each_call_carries_whole_pdus_up_to_the_limit() {
        // PDUs of 48 + 52 = 100 bytes, a kept one of 48 + 3 * DIRECT_MIN,
        // and two more small ones; at most 250 bytes per call.
        let mut q = SendQueue::new(Calls::default(), 250);
        for tag in 1..=3 {
            q.pdu(&header(52, tag), &[tag; 52]);
        }
        let buf = AlignedBuf::zeroed(3 * DIRECT_MIN);
        let copy = buf.to_vec();
        let k = q.keep(buf);
        q.pdu_kept(&header(3 * DIRECT_MIN, 4), k, 0, 3 * DIRECT_MIN);
        q.pdu(&header(52, 5), &[5; 52]);
        q.pdu(&header(52, 6), &[6; 52]);
        let mut back = 0;
        q.send(|_| back += 1).unwrap();
        assert_eq!(back, 1);
        let calls: Vec<usize> = q.out.calls.iter().map(|c| c.iter().map(Vec::len).sum()).collect();
        // Two PDUs, one, the long one alone, then the last two.
        assert_eq!(calls, [200, 100, 48 + 3 * DIRECT_MIN, 200]);
        let mut want = Vec::new();
        for tag in 1..=3u8 {
            want.extend_from_slice(&header(52, tag).0);
            want.extend_from_slice(&[tag; 52]);
        }
        want.extend_from_slice(&header(3 * DIRECT_MIN, 4).0);
        want.extend_from_slice(&copy);
        for tag in 5..=6u8 {
            want.extend_from_slice(&header(52, tag).0);
            want.extend_from_slice(&[tag; 52]);
        }
        assert_eq!(sent(&q), want);
        // The data still comes straight from the kept buffer.
        assert!(q.out.calls[2].iter().any(|s| s.len() == 3 * DIRECT_MIN));
    }

    #[test]
    fn a_failed_send_still_hands_back_the_buffers() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::ConnectionReset.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut q = SendQueue::new(Broken, usize::MAX);
        let k = q.keep(AlignedBuf::zeroed(DIRECT_MIN));
        q.pdu_kept(&header(DIRECT_MIN, 1), k, 0, DIRECT_MIN);
        let mut n = 0;
        assert!(q.send(|_| n += 1).is_err());
        assert_eq!(n, 1);
        assert!(q.is_empty());
    }
}
