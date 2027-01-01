//! The reply sender of one stream connection, shared by the NBD (Linux)
//! and NFS (macOS) servers.
//!
//! With batching, a thread with a reply sends it at once when nobody is
//! sending on the connection, so a light load gets no extra hand-off.
//! While somebody is sending, a thread with a small reply leaves it in a
//! queue and goes back to work: the sending thread takes every reply queued
//! meanwhile and sends them together, in one vectored call (or as few as
//! the socket takes), instead of each thread waiting its turn for a call of
//! its own. A thread with a large reply waits for its turn instead, and the
//! sending thread hands over to it at the end of its round, with the queue:
//! one thread copying every large reply into the socket made 1 MiB reads
//! 16% slower on the test machine, while handing small replies over made
//! 4 KiB reads at queue depth 32 28% faster. Without batching each thread
//! sends its own reply in turn.

use cachedisk_engine::align::AlignedBuf;
use iscsi_target::pdu::write_all_vectored;
use std::io::{self, IoSlice};
use std::mem::take;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

/// Bytes of replies in the queue, past which a thread with another one waits.
pub(crate) const MAX_QUEUED: usize = 8 << 20;

/// The most data of a small reply.
pub(crate) const MAX_HANDED_OVER: usize = 64 << 10;

const ZEROS: [u8; 4] = [0; 4];

enum Head {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Short([u8; 16]),
    Long(Vec<u8>),
}

pub(crate) struct Reply {
    head: Head,
    data: Option<AlignedBuf>,
    /// Zero bytes after the data.
    pad: usize,
    counted: bool,
}

impl Reply {
    fn new(head: Head) -> Reply {
        Reply { head, data: None, pad: 0, counted: true }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn short(head: [u8; 16]) -> Reply {
        Reply::new(Head::Short(head))
    }

    pub(crate) fn long(head: Vec<u8>) -> Reply {
        Reply::new(Head::Long(head))
    }

    /// `pad`: how many zero bytes follow the data, at most 3.
    pub(crate) fn with_data(self, data: AlignedBuf, pad: usize) -> Reply {
        assert!(pad < ZEROS.len(), "pad of {pad} bytes");
        Reply { data: Some(data), pad, ..self }
    }

    /// Leaves the reply out of [`Done::replied`].
    pub(crate) fn uncounted(self) -> Reply {
        Reply { counted: false, ..self }
    }

    fn parts(&self) -> [&[u8]; 3] {
        let head = match &self.head {
            Head::Short(h) => &h[..],
            Head::Long(h) => h,
        };
        [head, self.data.as_deref().unwrap_or_default(), &ZEROS[..self.pad]]
    }
}

/// Learns of replies that were sent, or dropped because the connection failed.
pub(crate) trait Done: Send + Sync {
    fn replied(&self, n: usize);
    /// Takes back the buffer of a reply's data.
    fn recycle(&self, buf: AlignedBuf);
}

#[derive(Default)]
struct State {
    queue: Vec<Reply>,
    queued_bytes: usize,
    sending: bool,
    /// Threads with a large reply that wait for their turn.
    waiting: usize,
    /// The turn is free for one of them. `sending` stays set, so that small replies still queue.
    handed: bool,
    /// Set for good by the first error.
    failed: Option<(io::ErrorKind, String)>,
}

impl State {
    fn take_queue(&mut self) -> Vec<Reply> {
        self.queued_bytes = 0;
        take(&mut self.queue)
    }

    fn fail(&mut self, e: &io::Error) {
        self.failed = Some((e.kind(), e.to_string()));
    }
}

pub(crate) struct Outbox {
    sock: UnixStream,
    batching: bool,
    max_queued: usize,
    st: Mutex<State>,
    /// The queue was taken.
    room: Condvar,
    /// `handed` was set.
    turn: Condvar,
    done: Arc<dyn Done>,
    replies: AtomicU64,
    rounds: AtomicU64,
}

impl Outbox {
    pub(crate) fn new(sock: UnixStream, batching: bool, done: Arc<dyn Done>) -> Outbox {
        Outbox {
            sock,
            batching,
            max_queued: MAX_QUEUED,
            st: Mutex::default(),
            room: Condvar::new(),
            turn: Condvar::new(),
            done,
            replies: AtomicU64::new(0),
            rounds: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Replies so far, and the rounds they were sent in: one call each, unless the socket took less.
    pub(crate) fn counts(&self) -> (u64, u64) {
        (self.replies.load(Relaxed), self.rounds.load(Relaxed))
    }

    /// Sends or queues a reply. An error means that the connection has failed, maybe earlier, and the caller
    /// has to end it. A queued reply is dropped when the connection fails.
    pub(crate) fn send(&self, r: Reply) -> io::Result<()> {
        let mut st = self.lock();
        if self.batching && st.sending {
            let [head, data, pad] = r.parts().map(<[u8]>::len);
            if data > MAX_HANDED_OVER {
                st.waiting += 1;
                let not_yet = |st: &mut State| !st.handed && st.failed.is_none();
                st = self.turn.wait_while(st, not_yet).unwrap_or_else(|e| e.into_inner());
                st.waiting -= 1;
                if st.failed.is_none() {
                    st.handed = false;
                    let mut batch = st.take_queue();
                    drop(st);
                    self.room.notify_all();
                    batch.push(r);
                    return self.send_rounds(batch);
                }
            } else {
                let len = head + data + pad;
                // An empty queue takes a reply of any size.
                let full =
                    |st: &mut State| st.sending && !st.queue.is_empty() && st.queued_bytes + len > self.max_queued;
                st = self.room.wait_while(st, full).unwrap_or_else(|e| e.into_inner());
                if st.sending {
                    st.queued_bytes += len;
                    st.queue.push(r);
                    return Ok(());
                }
            }
        }
        self.send_now(st, vec![r])
    }

    /// [`Outbox::send`] for the replies that one thread has at once: together if nobody is sending. Every reply
    /// is dealt with, and the first error returned.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn send_all(&self, rs: Vec<Reply>) -> io::Result<()> {
        let st = self.lock();
        if !st.sending && !rs.is_empty() {
            return self.send_now(st, rs);
        }
        drop(st);
        let mut res = Ok(());
        for r in rs {
            let sent = self.send(r);
            res = res.and(sent);
        }
        res
    }

    /// While no other thread is sending.
    fn send_now(&self, mut st: MutexGuard<'_, State>, batch: Vec<Reply>) -> io::Result<()> {
        let failed = st.failed.as_ref().map(|(kind, e)| io::Error::new(*kind, e.clone()));
        if self.batching && failed.is_none() {
            st.sending = true;
            drop(st);
            return self.send_rounds(batch);
        }
        // Without batching the lock keeps the others out meanwhile.
        let res = failed.map_or_else(|| self.write(&batch).inspect_err(|e| st.fail(e)), Err);
        drop(st);
        self.finish(batch);
        res
    }

    /// As the sending thread: sends `batch`, then what was queued meanwhile, until nothing is or a thread with a
    /// large reply waits.
    fn send_rounds(&self, mut batch: Vec<Reply>) -> io::Result<()> {
        loop {
            let res = self.write(&batch);
            // Below, the next turn starts before this thread hands its buffers back.
            let mut st = self.lock();
            if let Err(e) = res {
                st.fail(&e);
                (st.sending, st.handed) = (false, false);
                batch.append(&mut st.take_queue());
                drop(st);
                self.room.notify_all();
                self.turn.notify_all();
                self.finish(batch);
                return Err(e);
            }
            if st.waiting > 0 {
                st.handed = true;
                drop(st);
                // Only one can take the turn: waking them all made large replies slow.
                self.turn.notify_one();
                self.finish(batch);
                return Ok(());
            }
            let next = st.take_queue();
            st.sending = !next.is_empty();
            drop(st);
            if next.is_empty() {
                self.finish(batch);
                return Ok(());
            }
            self.room.notify_all();
            self.finish(std::mem::replace(&mut batch, next));
        }
    }

    fn write(&self, batch: &[Reply]) -> io::Result<()> {
        let mut parts = Vec::with_capacity(batch.len() * 3);
        for r in batch {
            parts.extend(r.parts().into_iter().filter(|p| !p.is_empty()).map(IoSlice::new));
        }
        self.rounds.fetch_add(1, Relaxed);
        write_all_vectored(&mut &self.sock, &mut parts)
    }

    fn finish(&self, batch: Vec<Reply>) {
        self.replies.fetch_add(batch.len() as u64, Relaxed);
        let counted = batch.iter().filter(|r| r.counted).count();
        for data in batch.into_iter().filter_map(|r| r.data) {
            self.done.recycle(data);
        }
        if counted > 0 {
            self.done.replied(counted);
        }
    }
}

/// Goes above the system's limit if the process may (CAP_NET_ADMIN). Returns the size the kernel set, which is
/// twice what it was given, for its own bookkeeping.
#[cfg(target_os = "linux")]
pub(crate) fn set_send_buffer(sock: &UnixStream, bytes: usize) -> io::Result<usize> {
    use std::ffi::c_void;
    use std::os::fd::AsRawFd;
    extern "C" {
        fn setsockopt(fd: i32, level: i32, name: i32, value: *const c_void, len: u32) -> i32;
        fn getsockopt(fd: i32, level: i32, name: i32, value: *mut c_void, len: *mut u32) -> i32;
    }
    const SOL_SOCKET: i32 = 1;
    const SO_SNDBUF: i32 = 7;
    const SO_SNDBUFFORCE: i32 = 32;
    let fd = sock.as_raw_fd();
    let wanted = bytes.min(i32::MAX as usize / 2) as i32;
    let (mut size, mut len) = (0i32, 4);
    // SAFETY: an open socket, and pointers to an integer of the length given.
    let ok = unsafe {
        let set = |name| setsockopt(fd, SOL_SOCKET, name, std::ptr::from_ref(&wanted).cast(), 4) == 0;
        (set(SO_SNDBUFFORCE) || set(SO_SNDBUF))
            && getsockopt(fd, SOL_SOCKET, SO_SNDBUF, std::ptr::from_mut(&mut size).cast(), &mut len) == 0
    };
    if !ok {
        return Err(io::Error::last_os_error());
    }
    Ok(size.max(0) as usize)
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
    fn a_large_reply_waits_for_its_turn_and_takes_the_queue_along() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let count = Arc::new(Count::default());
        let out = Arc::new(Outbox::new(ours, true, count.clone()));
        let big = {
            let out = out.clone();
            thread::spawn(move || out.send(reply(1, 16 << 20)).unwrap())
        };
        thread::sleep(Duration::from_millis(100));
        for i in 2..=4u64 {
            out.send(reply(i, 4096)).unwrap();
        }
        // Too large to hand over: its thread waits for its turn.
        let large = {
            let out = out.clone();
            thread::spawn(move || out.send(reply(5, MAX_HANDED_OVER + 1)).unwrap())
        };
        thread::sleep(Duration::from_millis(100));
        assert_eq!(out.lock().waiting, 1);
        assert!(!large.is_finished(), "a large reply was queued");
        // Small ones still queue while it waits.
        out.send(reply(6, MAX_HANDED_OVER)).unwrap();
        out.send(reply(7, 0)).unwrap();
        let ids = read_replies(theirs, 7);
        big.join().unwrap();
        large.join().unwrap();
        // The big one; then, from the large reply's thread, what was
        // queued and its own reply, in one round: the first thread did not
        // go on with the queue.
        assert_eq!(ids, [1, 2, 3, 4, 6, 7, 5]);
        assert_eq!(out.counts(), (7, 2));
        assert_eq!(count.replied.load(Relaxed), 7);
        let st = out.lock();
        assert!(!st.sending && !st.handed && st.waiting == 0 && st.queue.is_empty());
    }

    #[test]
    fn large_replies_from_many_threads_take_turns() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let count = Arc::new(Count::default());
        let out = Arc::new(Outbox::new(ours, true, count.clone()));
        let reader = thread::spawn(move || read_replies(theirs, 8 * 100));
        let senders: Vec<_> = (0..8u64)
            .map(|t| {
                let out = out.clone();
                thread::spawn(move || {
                    for i in 0..100u64 {
                        // Mostly large, now and then a small one.
                        let len = if i % 4 == 0 { 512 } else { 256 << 10 };
                        out.send(reply(t * 1000 + i, len)).unwrap();
                    }
                })
            })
            .collect();
        for s in senders {
            s.join().unwrap();
        }
        assert_eq!(reader.join().unwrap().len(), 800);
        assert_eq!(count.replied.load(Relaxed), 800);
        let st = out.lock();
        assert!(!st.sending && !st.handed && st.waiting == 0 && st.queue.is_empty());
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
        let large = {
            let out = out.clone();
            thread::spawn(move || out.send(reply(8, 1 << 20)))
        };
        thread::sleep(Duration::from_millis(50));
        drop(theirs);
        assert!(big.join().unwrap().is_err());
        assert!(large.join().unwrap().is_err(), "the large reply waiting for its turn");
        assert!(out.send(reply(9, 0)).is_err());
        // The big one, the 5 queued (not counted), the large one and the
        // one after.
        assert_eq!(count.replied.load(Relaxed), 3);
        assert_eq!(count.recycled.load(Relaxed), 7);
    }

    #[test]
    fn replies_sent_together_go_out_in_one_round() {
        for batching in [false, true] {
            let (ours, theirs) = UnixStream::pair().unwrap();
            let count = Arc::new(Count::default());
            let out = Outbox::new(ours, batching, count.clone());
            let reader = thread::spawn(move || read_replies(theirs, 12));
            let lens = [0, 3, 4096, 65_537, 300_001, 4096];
            out.send_all((0..6u64).map(|i| reply(i, lens[i as usize])).collect()).unwrap();
            out.send_all(vec![reply(6, 4096)]).unwrap();
            out.send_all(Vec::new()).unwrap();
            out.send_all((7..12u64).map(|i| reply(i, 4096)).collect()).unwrap();
            assert_eq!(reader.join().unwrap(), (0..12).collect::<Vec<_>>(), "batching {batching}");
            // One round for each call with replies in it.
            assert_eq!(out.counts(), (12, 3), "batching {batching}");
            assert_eq!(count.replied.load(Relaxed), 12);
            assert_eq!(count.recycled.load(Relaxed), 11, "the reply with no data has no buffer");
        }
    }

    #[test]
    fn replies_sent_together_while_another_thread_sends_queue_or_wait_like_the_others() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let count = Arc::new(Count::default());
        let out = Arc::new(Outbox::new(ours, true, count.clone()));
        // Nobody reads yet: the big reply's thread keeps sending.
        let big = {
            let out = out.clone();
            thread::spawn(move || out.send(reply(0, 16 << 20)).unwrap())
        };
        thread::sleep(Duration::from_millis(100));
        // The small ones queue; the large one waits for its turn, so the
        // call returns only once the reader has taken the big reply.
        let together = {
            let out = out.clone();
            thread::spawn(move || out.send_all(vec![reply(1, 4096), reply(2, 1 << 20), reply(3, 4096)]).unwrap())
        };
        thread::sleep(Duration::from_millis(100));
        assert!(!together.is_finished(), "the large reply waits for its turn");
        assert_eq!(out.lock().queue.len(), 1, "the first small reply queued");
        let mut ids = read_replies(theirs, 4);
        big.join().unwrap();
        together.join().unwrap();
        ids.sort_unstable();
        assert_eq!(ids, vec![0, 1, 2, 3]);
        assert_eq!(count.replied.load(Relaxed), 4);
        assert_eq!(count.recycled.load(Relaxed), 4);
    }

    #[test]
    fn replies_sent_together_on_a_failed_connection_are_all_dropped() {
        for batching in [false, true] {
            let (ours, theirs) = UnixStream::pair().unwrap();
            let count = Arc::new(Count::default());
            let out = Outbox::new(ours, batching, count.clone());
            drop(theirs);
            assert!(out.send_all(vec![reply(1, 4096), reply(2, 0), reply(3, 1 << 20)]).is_err());
            assert!(out.send_all(vec![reply(4, 4096), reply(5, 4096).uncounted()]).is_err());
            assert_eq!(count.replied.load(Relaxed), 4, "batching {batching}");
            assert_eq!(count.recycled.load(Relaxed), 4, "batching {batching}");
        }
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
