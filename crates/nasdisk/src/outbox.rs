//! The reply sender of one stream connection, shared by the NBD (Linux)
//! and NFS (macOS) servers.
//!
//! With batching, a thread with a reply sends it at once when nobody is
//! sending on the connection, so a light load gets no extra hand-off.
//! While somebody is sending, it leaves its reply in a queue and goes back
//! to work: the sending thread takes every reply queued meanwhile and sends
//! them together, in one vectored call (or as few as the socket takes),
//! instead of each thread waiting its turn for a call of its own. Without
//! batching each thread sends its own reply in turn.

use iscsi_target::pdu::write_all_vectored;
use nasdisk_engine::align::AlignedBuf;
use std::io::{self, IoSlice};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

/// Replies, in bytes, that may wait for the sending thread; a thread with
/// another reply waits for room.
pub(crate) const MAX_QUEUED: usize = 8 << 20;

const ZEROS: [u8; 4] = [0; 4];

/// What a reply starts with.
enum Head {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Short([u8; 16]),
    Long(Vec<u8>),
}

/// One reply: a head, and optionally data followed by up to 3 zero bytes.
pub(crate) struct Reply {
    head: Head,
    data: Option<AlignedBuf>,
    pad: usize,
    /// Counted by [`Done::replied`] once sent (or dropped).
    counted: bool,
}

impl Reply {
    /// A reply whose head is 16 bytes (NBD's simple reply).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn short(head: [u8; 16]) -> Reply {
        Reply { head: Head::Short(head), data: None, pad: 0, counted: true }
    }

    pub(crate) fn long(head: Vec<u8>) -> Reply {
        Reply { head: Head::Long(head), data: None, pad: 0, counted: true }
    }

    /// The data after the head, and `pad` (0 to 3) zero bytes after it.
    pub(crate) fn with_data(mut self, data: AlignedBuf, pad: usize) -> Reply {
        assert!(pad < ZEROS.len(), "pad of {pad} bytes");
        self.data = Some(data);
        self.pad = pad;
        self
    }

    /// Not counted by [`Done::replied`].
    pub(crate) fn uncounted(mut self) -> Reply {
        self.counted = false;
        self
    }

    fn head(&self) -> &[u8] {
        match &self.head {
            Head::Short(h) => h,
            Head::Long(h) => h,
        }
    }

    fn len(&self) -> usize {
        self.head().len() + self.data.as_ref().map_or(0, |d| d.len()) + self.pad
    }
}

/// What the server learns of replies that are done with.
pub(crate) trait Done: Send + Sync {
    /// `n` counted replies were sent, or dropped because the connection
    /// failed.
    fn replied(&self, n: usize);
    /// A reply's data buffer, no longer needed.
    fn recycle(&self, buf: AlignedBuf);
}

struct State {
    queue: Vec<Reply>,
    queued_bytes: usize,
    sending: bool,
    /// The error that ended the connection, once one has.
    failed: Option<(io::ErrorKind, String)>,
}

/// The sending side of one connection.
pub(crate) struct Outbox {
    sock: UnixStream,
    batching: bool,
    max_queued: usize,
    st: Mutex<State>,
    /// Signalled when the sending thread takes the queue.
    room: Condvar,
    done: Arc<dyn Done>,
    /// Replies sent, and the send rounds they took (one vectored call each,
    /// unless the socket took a round in pieces).
    replies: AtomicU64,
    rounds: AtomicU64,
}

impl Outbox {
    pub(crate) fn new(sock: UnixStream, batching: bool, done: Arc<dyn Done>) -> Outbox {
        Outbox {
            sock,
            batching,
            max_queued: MAX_QUEUED,
            st: Mutex::new(State { queue: Vec::new(), queued_bytes: 0, sending: false, failed: None }),
            room: Condvar::new(),
            done,
            replies: AtomicU64::new(0),
            rounds: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Replies sent so far, and the send rounds they took.
    pub(crate) fn counts(&self) -> (u64, u64) {
        (self.replies.load(Relaxed), self.rounds.load(Relaxed))
    }

    /// Sends a reply, or queues it for the thread sending now. An error
    /// means the connection failed (now, or for an earlier reply): the
    /// caller ends it. A queued reply that fails later is dropped.
    pub(crate) fn send(&self, r: Reply) -> io::Result<()> {
        let mut st = self.lock();
        if let Some(e) = &st.failed {
            let e = io::Error::new(e.0, e.1.clone());
            drop(st);
            self.finish(vec![r]);
            return Err(e);
        }
        if !self.batching {
            // Each in turn, holding the lock while sending.
            let batch = vec![r];
            let res = self.write(&batch);
            if let Err(e) = &res {
                st.failed = Some((e.kind(), e.to_string()));
            }
            drop(st);
            self.finish(batch);
            return res;
        }
        if st.sending {
            let len = r.len();
            // Room for it, unless the queue is empty: a reply larger than
            // the limit still goes.
            while st.sending && st.failed.is_none() && !st.queue.is_empty() && st.queued_bytes + len > self.max_queued {
                st = self.room.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if let Some(e) = &st.failed {
                let e = io::Error::new(e.0, e.1.clone());
                drop(st);
                self.finish(vec![r]);
                return Err(e);
            }
            if st.sending {
                st.queued_bytes += len;
                st.queue.push(r);
                return Ok(());
            }
        }
        // This thread sends: its own reply, then whatever was queued
        // meanwhile, until the queue is empty.
        st.sending = true;
        drop(st);
        let mut batch = vec![r];
        loop {
            let res = self.write(&batch);
            self.finish(std::mem::take(&mut batch));
            let mut st = self.lock();
            if let Err(e) = res {
                st.failed = Some((e.kind(), e.to_string()));
                st.sending = false;
                st.queued_bytes = 0;
                let dropped = std::mem::take(&mut st.queue);
                drop(st);
                self.room.notify_all();
                self.finish(dropped);
                return Err(e);
            }
            if st.queue.is_empty() {
                st.sending = false;
                return Ok(());
            }
            batch = std::mem::take(&mut st.queue);
            st.queued_bytes = 0;
            drop(st);
            self.room.notify_all();
        }
    }

    fn write(&self, batch: &[Reply]) -> io::Result<()> {
        let mut parts = Vec::with_capacity(batch.len() * 3);
        for r in batch {
            parts.push(IoSlice::new(r.head()));
            if let Some(d) = r.data.as_ref().filter(|d| !d.is_empty()) {
                parts.push(IoSlice::new(d));
            }
            if r.pad > 0 {
                parts.push(IoSlice::new(&ZEROS[..r.pad]));
            }
        }
        self.rounds.fetch_add(1, Relaxed);
        let mut w = &self.sock;
        write_all_vectored(&mut w, &mut parts)
    }

    /// Hands the replies' buffers back and counts them.
    fn finish(&self, batch: Vec<Reply>) {
        let mut counted = 0;
        self.replies.fetch_add(batch.len() as u64, Relaxed);
        for r in batch {
            counted += r.counted as usize;
            if let Some(d) = r.data {
                self.done.recycle(d);
            }
        }
        if counted > 0 {
            self.done.replied(counted);
        }
    }
}

/// Sets a socket's send buffer to `bytes`, above the system's limit when
/// the process may (SO_SNDBUFFORCE, CAP_NET_ADMIN), else as far as the
/// limit allows; returns the size the kernel set (it doubles what it is
/// given, for its own bookkeeping).
#[cfg(target_os = "linux")]
pub(crate) fn set_send_buffer(sock: &UnixStream, bytes: usize) -> io::Result<usize> {
    use std::os::fd::AsRawFd;
    extern "C" {
        fn setsockopt(fd: i32, level: i32, name: i32, value: *const std::ffi::c_void, len: u32) -> i32;
        fn getsockopt(fd: i32, level: i32, name: i32, value: *mut std::ffi::c_void, len: *mut u32) -> i32;
    }
    const SOL_SOCKET: i32 = 1;
    const SO_SNDBUF: i32 = 7;
    const SO_SNDBUFFORCE: i32 = 32;
    let fd = sock.as_raw_fd();
    let v = bytes.min(i32::MAX as usize / 2) as i32;
    // SAFETY: an open descriptor and a pointer to an int of the length
    // given.
    let set = |name| unsafe { setsockopt(fd, SOL_SOCKET, name, (&v as *const i32).cast(), 4) };
    if set(SO_SNDBUFFORCE) != 0 && set(SO_SNDBUF) != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut got = 0i32;
    let mut len = 4u32;
    // SAFETY: as above, with room for the int and its length.
    if unsafe { getsockopt(fd, SOL_SOCKET, SO_SNDBUF, (&mut got as *mut i32).cast(), &mut len) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(got.max(0) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::sync::atomic::AtomicUsize;
    use std::thread;
    use std::time::Duration;

    #[derive(Default)]
    struct Count {
        replied: AtomicUsize,
        recycled: AtomicUsize,
    }

    impl Done for Count {
        fn replied(&self, n: usize) {
            self.replied.fetch_add(n, Relaxed);
        }
        fn recycle(&self, _: AlignedBuf) {
            self.recycled.fetch_add(1, Relaxed);
        }
    }

    fn reply(id: u64, data_len: usize) -> Reply {
        let mut h = [0u8; 16];
        h[..8].copy_from_slice(&id.to_be_bytes());
        h[8..16].copy_from_slice(&(data_len as u64).to_be_bytes());
        let r = Reply::short(h);
        if data_len == 0 {
            return r;
        }
        let mut d = AlignedBuf::zeroed(data_len);
        // A pattern at both ends, enough to see a reply cut or mixed up.
        let n = data_len.min(64);
        for i in (0..n).chain(data_len - n..data_len) {
            d[i] = (id as usize + i) as u8;
        }
        r.with_data(d, (4 - data_len % 4) % 4)
    }

    /// Reads replies made by `reply` until `n` arrived; checks each one.
    fn read_replies(mut s: UnixStream, n: usize) -> Vec<u64> {
        let mut ids = Vec::new();
        for _ in 0..n {
            let mut h = [0u8; 16];
            s.read_exact(&mut h).unwrap();
            let id = u64::from_be_bytes(h[..8].try_into().unwrap());
            let len = u64::from_be_bytes(h[8..].try_into().unwrap()) as usize;
            let mut d = vec![0u8; len + (4 - len % 4) % 4];
            s.read_exact(&mut d).unwrap();
            let n = len.min(64);
            for i in (0..n).chain(len - n..len) {
                assert_eq!(d[i], (id as usize + i) as u8, "reply {id} byte {i}");
            }
            assert!(d[len..].iter().all(|b| *b == 0), "padding of reply {id}");
            ids.push(id);
        }
        ids
    }

    #[test]
    fn every_reply_arrives_whole_from_many_threads() {
        for batching in [false, true] {
            let (ours, theirs) = UnixStream::pair().unwrap();
            let count = Arc::new(Count::default());
            let out = Arc::new(Outbox::new(ours, batching, count.clone()));
            let reader = thread::spawn(move || read_replies(theirs, 16 * 250));
            let senders: Vec<_> = (0..16u64)
                .map(|t| {
                    let out = out.clone();
                    thread::spawn(move || {
                        for i in 0..250u64 {
                            let len = [0, 3, 4096, 65_537, 300_001][(i % 5) as usize];
                            out.send(reply(t * 1000 + i, len)).unwrap();
                        }
                    })
                })
                .collect();
            for s in senders {
                s.join().unwrap();
            }
            let mut ids = reader.join().unwrap();
            ids.sort_unstable();
            let want: Vec<u64> = (0..16u64).flat_map(|t| (0..250u64).map(move |i| t * 1000 + i)).collect();
            assert_eq!(ids, want);
            assert_eq!(count.replied.load(Relaxed), 4000);
            assert_eq!(count.recycled.load(Relaxed), 16 * 200);
            let (replies, rounds) = out.counts();
            assert_eq!(replies, 4000);
            if !batching {
                assert_eq!(rounds, 4000);
            }
        }
    }

    #[test]
    fn replies_queued_while_one_thread_sends_go_out_together() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let count = Arc::new(Count::default());
        let out = Arc::new(Outbox::new(ours, true, count.clone()));
        // Nobody reads yet, so the first large reply blocks its sender once
        // the socket buffer is full, and the small ones queue behind it.
        let big = {
            let out = out.clone();
            thread::spawn(move || out.send(reply(1, 16 << 20)).unwrap())
        };
        thread::sleep(Duration::from_millis(100));
        for i in 2..=101u64 {
            out.send(reply(i, 4096)).unwrap();
        }
        assert_eq!(out.lock().queue.len(), 100);
        let mut ids = Vec::new();
        let mut h = [0u8; 16];
        for _ in 0..101 {
            theirs.read_exact(&mut h).unwrap();
            let len = u64::from_be_bytes(h[8..].try_into().unwrap()) as usize;
            let mut d = vec![0u8; len];
            theirs.read_exact(&mut d).unwrap();
            ids.push(u64::from_be_bytes(h[..8].try_into().unwrap()));
        }
        big.join().unwrap();
        assert_eq!(ids, (1..=101).collect::<Vec<_>>(), "in the order they were sent");
        // The big one, then the 100 others in one round.
        assert_eq!(out.counts(), (101, 2));
        assert_eq!(count.replied.load(Relaxed), 101);
    }

    #[test]
    fn a_full_queue_makes_senders_wait_for_room() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let count = Arc::new(Count::default());
        let mut ob = Outbox::new(ours, true, count.clone());
        ob.max_queued = 64 << 10;
        let out = Arc::new(ob);
        let big = {
            let out = out.clone();
            thread::spawn(move || out.send(reply(0, 16 << 20)).unwrap())
        };
        thread::sleep(Duration::from_millis(100));
        // 64 KiB of room: a few small replies queue, the next one waits.
        let filler = {
            let out = out.clone();
            thread::spawn(move || {
                for i in 1..=40u64 {
                    out.send(reply(i, 4096)).unwrap();
                }
            })
        };
        thread::sleep(Duration::from_millis(200));
        let st = out.lock();
        assert!(st.queued_bytes <= 64 << 10, "{} bytes queued", st.queued_bytes);
        assert!(st.queue.len() < 40, "nothing waited for room");
        drop(st);
        let reader = thread::spawn(move || read_replies(theirs, 41));
        filler.join().unwrap();
        big.join().unwrap();
        assert_eq!(reader.join().unwrap().len(), 41);
        assert_eq!(count.replied.load(Relaxed), 41);
    }

    #[test]
    fn a_failed_connection_fails_every_later_send_and_drops_the_queue() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let count = Arc::new(Count::default());
        let out = Arc::new(Outbox::new(ours, true, count.clone()));
        let big = {
            let out = out.clone();
            thread::spawn(move || out.send(reply(0, 16 << 20)))
        };
        thread::sleep(Duration::from_millis(100));
        for i in 1..=5u64 {
            out.send(reply(i, 4096).uncounted()).unwrap();
        }
        drop(theirs);
        assert!(big.join().unwrap().is_err());
        assert!(out.send(reply(9, 0)).is_err());
        // The big one, the 5 queued (not counted) and the one after.
        assert_eq!(count.replied.load(Relaxed), 2);
        assert_eq!(count.recycled.load(Relaxed), 6);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn send_buffer_grows() {
        let (a, _b) = UnixStream::pair().unwrap();
        let got = set_send_buffer(&a, 4 << 20).unwrap();
        // Root may go past the system's limit; others up to it.
        assert!(got >= 200 << 10, "{got}");
    }
}
