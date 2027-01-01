//! Where a connection's time goes between the initiator and the disk:
//! pauses while the target has nothing to do, waits for the writer
//! thread, sends, and what the TCP stack reports (Windows). Also the TCP
//! test switches: quick acknowledgements and the send buffer size.
//!
//! The counters are cheap enough to stay on: a few clock reads and one
//! uncontended lock per command.

use std::io;
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

pub use sys::{send_buffer, set_send_buffer, tcp_info};

/// Of a [`Hist`]: below 8 µs, one per power of two up to 131 ms, and the rest.
pub const BUCKETS: usize = 16;

fn bucket(ns: u64) -> usize {
    match ns / 1000 {
        0..=7 => 0,
        us => (us.ilog2() as usize - 2).min(BUCKETS - 1),
    }
}

/// The lower edge of bucket `i`, in microseconds.
fn floor_us(i: usize) -> u64 {
    match i {
        0 => 0,
        _ => 1 << (i + 2),
    }
}

pub(crate) fn nanos(d: Duration) -> u64 {
    d.as_nanos().min(u64::MAX as u128) as u64
}

/// A histogram of durations that any thread can add to.
#[derive(Default)]
pub struct Hist {
    buckets: [AtomicU64; BUCKETS],
    sum_ns: AtomicU64,
    max_ns: AtomicU64,
}

impl Hist {
    pub fn record(&self, d: Duration) {
        let ns = nanos(d);
        self.buckets[bucket(ns)].fetch_add(1, Relaxed);
        self.sum_ns.fetch_add(ns, Relaxed);
        self.max_ns.fetch_max(ns, Relaxed);
    }

    /// Resets the maximum, so only one reader should take snapshots.
    pub fn snapshot(&self) -> HistSnap {
        HistSnap {
            buckets: std::array::from_fn(|i| self.buckets[i].load(Relaxed)),
            sum_ns: self.sum_ns.load(Relaxed),
            max_ns: self.max_ns.swap(0, Relaxed),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HistSnap {
    pub buckets: [u64; BUCKETS],
    pub sum_ns: u64,
    /// Since the snapshot before this one.
    pub max_ns: u64,
}

impl HistSnap {
    pub fn count(&self) -> u64 {
        self.buckets.iter().sum()
    }

    /// The growth since `earlier`, with the maximum of this snapshot.
    pub fn since(&self, earlier: &HistSnap) -> HistSnap {
        HistSnap {
            buckets: std::array::from_fn(|i| self.buckets[i].wrapping_sub(earlier.buckets[i])),
            sum_ns: self.sum_ns.wrapping_sub(earlier.sum_ns),
            max_ns: self.max_ns,
        }
    }

    /// Counts the buckets whose lower edge is at least `us`: 16_000 counts from 16.384 ms.
    pub fn at_least_us(&self, us: u64) -> u64 {
        (0..BUCKETS).filter(|&i| floor_us(i) >= us).map(|i| self.buckets[i]).sum()
    }

    /// Lists the buckets from 1 ms up.
    pub fn describe(&self) -> String {
        let n = self.count();
        if n == 0 {
            return "n 0".into();
        }
        let ms = |ns: u64| ns as f64 / 1e6;
        let mut slow = Vec::new();
        for i in (8..BUCKETS).filter(|&i| self.buckets[i] > 0) {
            let upper = if i == BUCKETS - 1 { "+".into() } else { format!("-{}", floor_us(i + 1) / 1000) };
            slow.push(format!("{}{upper} ms x{}", floor_us(i) / 1000, self.buckets[i]));
        }
        let slow = if slow.is_empty() { String::new() } else { format!(" ({})", slow.join(", ")) };
        format!("n {n}, avg {:.3} ms, max {:.3} ms{slow}", ms(self.sum_ns / n), ms(self.max_ns))
    }
}

/// What every connection of a target adds to.
#[derive(Default)]
pub struct WireCounters {
    /// Pauses with nothing to work on, from the last response sent to the next command.
    pub idle: Hist,
    /// From queueing a response to the writer taking it.
    pub writer_wait: Hist,
    /// Batches of responses, from taking the first to having handed the last to the socket.
    pub send: Hist,
    /// From having a command with all of its data to having handed its response to the socket.
    pub turnaround: Hist,
    /// Waits for `TargetConfig::send_gap`.
    pub gap: Hist,
    pub socket_reads: AtomicU64,
    pub scsi_pdus: AtomicU64,
}

impl WireCounters {
    pub fn snapshot(&self) -> WireStats {
        WireStats {
            idle: self.idle.snapshot(),
            writer_wait: self.writer_wait.snapshot(),
            send: self.send.snapshot(),
            turnaround: self.turnaround.snapshot(),
            gap: self.gap.snapshot(),
            socket_reads: self.socket_reads.load(Relaxed),
            scsi_pdus: self.scsi_pdus.load(Relaxed),
        }
    }
}

/// A copy of [`WireCounters`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WireStats {
    pub idle: HistSnap,
    pub writer_wait: HistSnap,
    pub send: HistSnap,
    pub turnaround: HistSnap,
    pub gap: HistSnap,
    pub socket_reads: u64,
    pub scsi_pdus: u64,
}

impl WireStats {
    pub fn since(&self, earlier: &WireStats) -> WireStats {
        WireStats {
            idle: self.idle.since(&earlier.idle),
            writer_wait: self.writer_wait.since(&earlier.writer_wait),
            send: self.send.since(&earlier.send),
            turnaround: self.turnaround.since(&earlier.turnaround),
            gap: self.gap.since(&earlier.gap),
            socket_reads: self.socket_reads.wrapping_sub(earlier.socket_reads),
            scsi_pdus: self.scsi_pdus.wrapping_sub(earlier.scsi_pdus),
        }
    }

    pub fn describe(&self) -> String {
        let mut s = format!(
            "{} commands in {} socket reads; pauses with nothing to do: {}; command to response sent: {}; \
             responses waiting for the writer: {}; send batches: {}",
            self.scsi_pdus,
            self.socket_reads,
            self.idle.describe(),
            self.turnaround.describe(),
            self.writer_wait.describe(),
            self.send.describe()
        );
        if self.gap.count() > 0 {
            s += &format!("; waits for the send gap: {}", self.gap.describe());
        }
        s
    }
}

/// What Windows' SIO_TCP_INFO reports about a connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TcpInfo {
    pub mss: u32,
    /// Smoothed.
    pub rtt_us: u32,
    pub min_rtt_us: u32,
    pub bytes_in_flight: u32,
    pub cwnd: u32,
    pub snd_wnd: u32,
    pub rcv_wnd: u32,
    pub rcv_buf: u32,
    pub bytes_out: u64,
    pub bytes_in: u64,
    pub bytes_retrans: u32,
    pub fast_retrans: u32,
    pub dup_acks_in: u32,
    pub timeout_episodes: u32,
    /// Only in version 1 of the structure.
    pub snd_lim: Option<SndLim>,
}

/// How often and for how long sending paused: for the receiver's window, the congestion window, or want of
/// something to send.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SndLim {
    pub trans_rwin: u32,
    pub time_rwin_ms: u32,
    pub trans_cwnd: u32,
    pub time_cwnd_ms: u32,
    pub trans_snd: u32,
    pub time_snd_ms: u32,
}

impl TcpInfo {
    /// The current windows and round-trip time, and what the counters grew by since `before`.
    pub fn describe(&self, before: Option<&TcpInfo>) -> String {
        let b = before.copied().unwrap_or_default();
        let mut s = format!(
            "TCP: RTT {:.3} ms (lowest {:.3}), MSS {}, send window {}, receive window {} (buffer {}), \
             congestion window {}, {} in flight; sent {}, received {}, retransmitted {} ({} fast), duplicate ACKs \
             {}, timeouts {}",
            self.rtt_us as f64 / 1000.0,
            self.min_rtt_us as f64 / 1000.0,
            self.mss,
            size(self.snd_wnd.into()),
            size(self.rcv_wnd.into()),
            size(self.rcv_buf.into()),
            size(self.cwnd.into()),
            size(self.bytes_in_flight.into()),
            size(self.bytes_out.wrapping_sub(b.bytes_out)),
            size(self.bytes_in.wrapping_sub(b.bytes_in)),
            size(self.bytes_retrans.wrapping_sub(b.bytes_retrans).into()),
            self.fast_retrans.wrapping_sub(b.fast_retrans),
            self.dup_acks_in.wrapping_sub(b.dup_acks_in),
            self.timeout_episodes.wrapping_sub(b.timeout_episodes)
        );
        if let Some(l) = &self.snd_lim {
            let p = b.snd_lim.unwrap_or_default();
            s += &format!(
                "; sending held by the receiver's window {} ms ({} times), the congestion window {} ms ({} times), \
                 nothing to send {} ms",
                l.time_rwin_ms.wrapping_sub(p.time_rwin_ms),
                l.trans_rwin.wrapping_sub(p.trans_rwin),
                l.time_cwnd_ms.wrapping_sub(p.time_cwnd_ms),
                l.trans_cwnd.wrapping_sub(p.trans_cwnd),
                l.time_snd_ms.wrapping_sub(p.time_snd_ms)
            );
        }
        s
    }
}

fn size(bytes: u64) -> String {
    let b = bytes as f64;
    match bytes {
        0..=0x3ff => format!("{bytes} B"),
        0x400..=0xf_ffff => format!("{:.1} KiB", b / 1024.0),
        0x10_0000..=0x3fff_ffff => format!("{:.2} MiB", b / 1024f64.powi(2)),
        _ => format!("{:.2} GiB", b / 1024f64.powi(3)),
    }
}

#[cfg(not(windows))]
mod sys {
    use super::*;

    fn unsupported<T>() -> io::Result<T> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "only on Windows"))
    }

    pub fn tcp_info(_: &TcpStream) -> io::Result<TcpInfo> {
        unsupported()
    }

    pub fn set_send_buffer(_: &TcpStream, _: usize) -> io::Result<()> {
        unsupported()
    }

    pub fn send_buffer(_: &TcpStream) -> io::Result<usize> {
        unsupported()
    }
}

#[cfg(windows)]
mod sys {
    use super::*;
    use std::ffi::c_void;
    use std::mem::offset_of;
    use std::os::windows::io::AsRawSocket;
    use std::ptr::{null, null_mut};

    /// _WSAIORW(IOC_VENDOR, 39).
    const SIO_TCP_INFO: u32 = 0xD800_0027;
    const SOL_SOCKET: i32 = 0xffff;
    const SO_SNDBUF: i32 = 0x1001;

    /// TCP_INFO_v1 (mstcpip.h).
    #[repr(C)]
    #[derive(Default)]
    struct TcpInfoV1 {
        state: i32,
        mss: u32,
        connection_time_ms: u64,
        timestamps_enabled: u8,
        rtt_us: u32,
        min_rtt_us: u32,
        bytes_in_flight: u32,
        cwnd: u32,
        snd_wnd: u32,
        rcv_wnd: u32,
        rcv_buf: u32,
        bytes_out: u64,
        bytes_in: u64,
        bytes_reordered: u32,
        bytes_retrans: u32,
        fast_retrans: u32,
        dup_acks_in: u32,
        timeout_episodes: u32,
        syn_retrans: u8,
        snd_lim_trans_rwin: u32,
        snd_lim_time_rwin: u32,
        snd_lim_bytes_rwin: u64,
        snd_lim_trans_cwnd: u32,
        snd_lim_time_cwnd: u32,
        snd_lim_bytes_cwnd: u64,
        snd_lim_trans_snd: u32,
        snd_lim_time_snd: u32,
        snd_lim_bytes_snd: u64,
    }

    /// TCP_INFO_v0 is what comes before version 1's `snd_lim` fields.
    const V0_SIZE: usize = 88;
    const _: () = assert!(
        offset_of!(TcpInfoV1, syn_retrans) == 84
            && offset_of!(TcpInfoV1, snd_lim_trans_rwin) == V0_SIZE
            && size_of::<TcpInfoV1>() == 136
    );

    #[link(name = "ws2_32")]
    extern "system" {
        fn WSAIoctl(
            s: usize,
            code: u32,
            in_buf: *const c_void,
            in_len: u32,
            out_buf: *mut c_void,
            out_len: u32,
            returned: *mut u32,
            overlapped: *mut c_void,
            routine: *const c_void,
        ) -> i32;
        fn setsockopt(s: usize, level: i32, name: i32, value: *const u8, len: i32) -> i32;
        fn getsockopt(s: usize, level: i32, name: i32, value: *mut u8, len: *mut i32) -> i32;
        fn WSAGetLastError() -> i32;
    }

    fn socket(stream: &TcpStream) -> usize {
        stream.as_raw_socket() as usize
    }

    fn check(result: i32) -> io::Result<()> {
        match result {
            0 => Ok(()),
            // SAFETY: reads the calling thread's last error.
            _ => Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() })),
        }
    }

    /// Needs Windows 10 1703.
    pub fn tcp_info(stream: &TcpStream) -> io::Result<TcpInfo> {
        let mut v = TcpInfoV1::default();
        let mut query = |version: u32, len: usize| {
            let (input, out) = ((&version as *const u32).cast(), (&mut v as *mut TcpInfoV1).cast());
            // SAFETY: `input` is valid for 4 bytes and `out` for `len`; without an OVERLAPPED the call
            // completes at once.
            check(unsafe {
                WSAIoctl(socket(stream), SIO_TCP_INFO, input, 4, out, len as u32, &mut 0, null_mut(), null())
            })
        };
        // Version 1 needs Windows 10 build 20348.
        let v1 = query(1, size_of::<TcpInfoV1>()).is_ok();
        if !v1 {
            query(0, V0_SIZE)?;
        }
        Ok(TcpInfo {
            mss: v.mss,
            rtt_us: v.rtt_us,
            min_rtt_us: v.min_rtt_us,
            bytes_in_flight: v.bytes_in_flight,
            cwnd: v.cwnd,
            snd_wnd: v.snd_wnd,
            rcv_wnd: v.rcv_wnd,
            rcv_buf: v.rcv_buf,
            bytes_out: v.bytes_out,
            bytes_in: v.bytes_in,
            bytes_retrans: v.bytes_retrans,
            fast_retrans: v.fast_retrans,
            dup_acks_in: v.dup_acks_in,
            timeout_episodes: v.timeout_episodes,
            snd_lim: v1.then_some(SndLim {
                trans_rwin: v.snd_lim_trans_rwin,
                time_rwin_ms: v.snd_lim_time_rwin,
                trans_cwnd: v.snd_lim_trans_cwnd,
                time_cwnd_ms: v.snd_lim_time_cwnd,
                trans_snd: v.snd_lim_trans_snd,
                time_snd_ms: v.snd_lim_time_snd,
            }),
        })
    }

    /// Also turns off Windows' automatic sizing of the buffer.
    pub fn set_send_buffer(stream: &TcpStream, bytes: usize) -> io::Result<()> {
        let v = i32::try_from(bytes).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too large"))?;
        // SAFETY: the value is valid for the 4 bytes given.
        check(unsafe { setsockopt(socket(stream), SOL_SOCKET, SO_SNDBUF, (&v as *const i32).cast(), 4) })
    }

    pub fn send_buffer(stream: &TcpStream) -> io::Result<usize> {
        let mut v = 0i32;
        // SAFETY: the value is valid for the 4 bytes given.
        check(unsafe { getsockopt(socket(stream), SOL_SOCKET, SO_SNDBUF, (&mut v as *mut i32).cast(), &mut 4) })?;
        Ok(v.max(0) as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_are_powers_of_two() {
        assert_eq!(bucket(0), 0);
        assert_eq!(bucket(7_999), 0);
        assert_eq!(bucket(8_000), 1);
        assert_eq!(bucket(15_999), 1);
        assert_eq!(bucket(16_000), 2);
        assert_eq!(bucket(1_024_000), 8);
        assert_eq!(bucket(15_625_000), 11, "one Windows timer tick");
        assert_eq!(bucket(131_072_000), 15);
        assert_eq!(bucket(u64::MAX), 15);
        for i in 1..BUCKETS {
            assert_eq!(bucket(floor_us(i) * 1000), i);
            assert_eq!(bucket(floor_us(i) * 1000 - 1), i - 1);
        }
    }

    #[test]
    fn histograms_count_and_describe() {
        let h = Hist::default();
        let first = h.snapshot();
        for _ in 0..9 {
            h.record(Duration::from_millis(1));
        }
        h.record(Duration::from_millis(11));
        let s = h.snapshot().since(&first);
        assert_eq!(s.count(), 10);
        assert_eq!(s.at_least_us(8_192), 1);
        assert_eq!(s.at_least_us(64), 10);
        assert_eq!(s.max_ns, 11_000_000);
        assert_eq!(s.describe(), "n 10, avg 2.000 ms, max 11.000 ms (8-16 ms x1)");
        h.record(Duration::from_micros(1_500));
        assert!(h.snapshot().since(&first).describe().ends_with("(1-2 ms x1, 8-16 ms x1)"));
        // The maximum is per snapshot.
        h.record(Duration::from_micros(10));
        let later = h.snapshot();
        assert_eq!(later.since(&h.snapshot()).count(), 0);
        assert_eq!(later.max_ns, 10_000);
        assert_eq!(HistSnap::default().describe(), "n 0");
        let mut long = HistSnap::default();
        long.buckets[15] = 2;
        long.sum_ns = 400_000_000;
        long.max_ns = 250_000_000;
        assert_eq!(long.describe(), "n 2, avg 200.000 ms, max 250.000 ms (131+ ms x2)");
    }

    #[test]
    fn tcp_info_describes_growth() {
        let a = TcpInfo { bytes_out: 1000, timeout_episodes: 1, ..Default::default() };
        let b = TcpInfo {
            rtt_us: 50,
            bytes_out: 1000 + (3 << 20),
            timeout_episodes: 3,
            snd_lim: Some(SndLim { time_cwnd_ms: 12, trans_cwnd: 4, ..Default::default() }),
            ..Default::default()
        };
        let s = b.describe(Some(&a));
        assert!(s.starts_with("TCP: RTT 0.050 ms"), "{s}");
        assert!(s.contains("sent 3.00 MiB") && s.contains("timeouts 2"), "{s}");
        assert!(s.contains("the congestion window 12 ms (4 times)"), "{s}");
        assert!(!a.describe(None).contains("sending held"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_reports_a_loopback_connection() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        set_send_buffer(&server, 4 << 20).unwrap();
        assert_eq!(send_buffer(&server).unwrap(), 4 << 20);
        server.write_all(&[7u8; 100_000]).unwrap();
        let mut got = vec![0u8; 100_000];
        client.read_exact(&mut got).unwrap();
        let info = tcp_info(&server).unwrap();
        assert!(info.bytes_out >= 100_000, "{info:?}");
        assert!(info.mss > 0, "{info:?}");
        assert!(info.snd_lim.is_some(), "Windows 11 has version 1: {info:?}");
    }
}
