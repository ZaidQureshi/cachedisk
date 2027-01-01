//! A small user-mode iSCSI target (RFC 7143) that serves one block device as
//! LUN 0.
//!
//! cachedisk listens on 127.0.0.1 so that the Windows inbox iSCSI initiator can
//! mount a disk whose blocks come from user mode, with no third-party kernel
//! driver. The target supports what that initiator and Linux use:
//! ErrorRecoveryLevel 0, no digests, immediate and unsolicited data, and the
//! SCSI commands in [`scsi`]. Sessions have one connection unless
//! [`params::Prefs::max_connections`] allows more (several connections per
//! session, MC/S: see the `session` module).

pub mod logging;

pub mod aio;
pub mod chap;
pub mod conn;
pub mod device;
pub mod exec;
pub mod md5;
pub mod params;
pub mod pdu;
pub mod peer;
pub mod random;
pub mod scsi;
mod sendq;
mod session;
pub mod text;
pub mod wire;

pub use device::{BlockDevice, DeviceFailure, DirectRead, Piece, ReadEnd, Ticket};

use std::collections::HashMap;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Debug)]
pub struct TargetConfig {
    pub iqn: String,
    pub alias: Option<String>,
    /// For INQUIRY, which cuts them to 8, 16 and 4 characters.
    pub vendor: String,
    pub product: String,
    pub revision: String,
    pub serial: String,
    pub prefs: params::Prefs,
    pub cmd_window: u32,
    /// Threads for the reads, and as many again for the other media commands, so that a read never
    /// queues behind writes that wait for the device. 0: the thread that reads the connection runs them.
    pub workers: usize,
    /// When set, normal sessions must authenticate with one-way CHAP. Discovery sessions may still log in
    /// without it.
    pub chap: Option<chap::ChapCredentials>,
    /// Windows: accept only connections from these processes, and those of `allowed_peer_services`.
    pub allowed_peer_pids: Option<Vec<u32>>,
    /// Windows services by name. The Microsoft initiator's connections belong to MSiSCSI.
    pub allowed_peer_services: Vec<String>,
    pub send_buffer: Option<usize>,
    /// The most bytes of whole PDUs in one send call (a longer PDU goes alone). Windows' initiator slows
    /// down a lot when one call hands it megabytes.
    pub send_chunk: usize,
    /// How long a ready response waits, spinning, for those of the other running commands, to go out in
    /// one send call: Windows' initiator stalls when small responses arrive microseconds apart. A batch
    /// of 256 KiB goes at once.
    pub coalesce: Option<Duration>,
    /// The least time from the end of one send of responses to the start of the next. The writer waits for
    /// it, spinning, while more responses join the batch; a batch that already holds 256 KiB goes at once.
    /// `None`: no gap. On Windows' loopback, which does the initiator's receive work inside our send call,
    /// responses that land while the initiator is sending its next commands can hold its connection up for 8
    /// to 32 ms.
    pub send_gap: Option<Duration>,
    /// Serve what [`BlockDevice::direct`] offers with asynchronous I/O and no worker. Needs `workers`.
    pub direct_reads: bool,
    /// The most direct reads in flight on a connection (0: no limit); the read workers, which run in
    /// parallel, take the others.
    pub direct_max: usize,
}

impl TargetConfig {
    pub fn new(iqn: impl Into<String>, serial: impl Into<String>) -> Self {
        TargetConfig {
            iqn: iqn.into(),
            alias: None,
            vendor: "CACHEDSK".into(),
            product: "cachedisk".into(),
            revision: "0001".into(),
            serial: serial.into(),
            prefs: params::Prefs::default(),
            cmd_window: 128,
            workers: 8,
            chap: None,
            allowed_peer_pids: None,
            allowed_peer_services: Vec::new(),
            send_buffer: None,
            send_chunk: 256 << 10,
            coalesce: None,
            send_gap: None,
            direct_reads: false,
            direct_max: 0,
        }
    }
}

macro_rules! command_counters {
    ($($(#[$doc:meta])* $name:ident,)*) => {
        /// Counters of the media commands; times are sums in nanoseconds.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct TargetStats {
            $($(#[$doc])* pub $name: u64,)*
        }

        impl TargetStats {
            /// The growth since `earlier`.
            pub fn since(&self, earlier: &TargetStats) -> TargetStats {
                TargetStats { $($name: self.$name.wrapping_sub(earlier.$name),)* }
            }
        }

        #[derive(Default)]
        pub(crate) struct Counters {
            $(pub $name: AtomicU64,)*
            pub wire: wire::WireCounters,
        }

        impl Counters {
            fn load(&self) -> TargetStats {
                TargetStats { $($name: self.$name.load(Ordering::Relaxed),)* }
            }
        }
    };
}

command_counters! {
    commands,
    /// From handing a command to the pool to queueing its response.
    command_ns,
    /// The part of `command_ns` spent waiting for a worker.
    queued_ns,
    reads,
    read_queued_ns,
    /// Reads served straight from the device's file; not in `commands`.
    direct_reads,
    direct_ns,
    /// Plain reads that went to the workers because of [`TargetConfig::direct_max`].
    direct_full,
    /// Large reads that went to the workers because of other requests in flight (NBD; 0 here).
    direct_large,
}

pub struct Target {
    pub config: TargetConfig,
    pub lun: scsi::LogicalUnit,
    pub(crate) workers: Option<exec::Pool>,
    pub(crate) readers: Option<exec::Pool>,
    pub(crate) counters: Counters,
    next_tsih: AtomicU16,
    conns: Mutex<HashMap<u64, TcpStream>>,
    next_conn: AtomicU64,
    /// Each open connection's TCP statistics at the last report.
    tcp_last: Mutex<HashMap<u64, wire::TcpInfo>>,
    /// By TSIH, the sessions that may have several connections. Locked before a session's state.
    pub(crate) sessions: Mutex<HashMap<u16, Arc<session::Session>>>,
}

impl Target {
    pub fn new(config: TargetConfig, device: Arc<dyn BlockDevice>) -> Arc<Self> {
        let id = scsi::Identity {
            vendor: config.vendor.clone(),
            product: config.product.clone(),
            revision: config.revision.clone(),
            serial: config.serial.clone(),
        };
        let pool = |name| (config.workers > 0).then(|| exec::Pool::new(config.workers, name));
        Arc::new(Target {
            lun: scsi::LogicalUnit::new(device, &id),
            workers: pool("iscsi-exec"),
            readers: pool("iscsi-read"),
            config,
            counters: Counters::default(),
            next_tsih: AtomicU16::new(1),
            conns: Mutex::default(),
            next_conn: AtomicU64::new(1),
            tcp_last: Mutex::default(),
            sessions: Mutex::default(),
        })
    }

    /// Closes every connection. Their threads finish the commands in flight; [`Target::connections`]
    /// drops to zero when they have ended.
    pub fn disconnect_all(&self) {
        for s in lock(&self.conns).values() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    pub fn stats(&self) -> TargetStats {
        self.counters.load()
    }

    /// Where the connections' time went. The maxima start over with each call, so only one caller (the
    /// statistics line) should use this.
    pub fn wire_stats(&self) -> wire::WireStats {
        self.counters.wire.snapshot()
    }

    /// What the TCP stack reports of each open connection, with the growth since the previous call
    /// (Windows; empty elsewhere).
    pub fn tcp_report(&self) -> Vec<String> {
        let conns = lock(&self.conns);
        let mut last = lock(&self.tcp_last);
        last.retain(|id, _| conns.contains_key(id));
        let mut out = Vec::new();
        for (id, s) in conns.iter() {
            if let Ok(info) = wire::tcp_info(s) {
                out.push(format!("{} {}", peer_name(s), info.describe(last.get(id))));
                last.insert(*id, info);
            }
        }
        out
    }

    pub fn connections(&self) -> usize {
        lock(&self.conns).len()
    }

    /// The TSIH and connection count of each session that may have several connections.
    pub fn session_connections(&self) -> Vec<(u16, usize)> {
        let mut out: Vec<_> = lock(&self.sessions).values().map(|s| (s.tsih, s.connections())).collect();
        out.sort_unstable();
        out
    }

    /// A new session handle, which is never 0.
    pub fn alloc_tsih(&self) -> u16 {
        loop {
            let t = self.next_tsih.fetch_add(1, Ordering::Relaxed);
            if t != 0 {
                return t;
            }
        }
    }

    /// The largest Expected Data Transfer Length of a valid command.
    pub fn max_edtl(&self) -> usize {
        (self.lun.max_transfer_blocks as usize * self.lun.device().block_size() as usize).max(1 << 20)
    }
}

fn peer_name(s: &TcpStream) -> String {
    s.peer_addr().map(|a| a.to_string()).unwrap_or_default()
}

/// Accepts connections until the listener fails, with one thread for each.
pub fn serve(listener: TcpListener, target: Arc<Target>) -> std::io::Result<()> {
    serve_until(listener, target, Arc::default())
}

/// Returns once `stop` is set, which it looks at after each accepted connection: connect to the listener
/// to wake it.
pub fn serve_until(listener: TcpListener, target: Arc<Target>, stop: Arc<AtomicBool>) -> std::io::Result<()> {
    for stream in listener.incoming() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                warn!("accept failed: {}", e);
                continue;
            }
        };
        let peer = peer_name(&stream);
        // Known on Windows only.
        let owner = peer::remote_owner_pid(&stream);
        match &owner {
            Ok(pid) => info!("connection from {} (process {})", peer, pid),
            Err(_) => debug!("connection from {}", peer),
        }
        if let Some(pids) = &target.config.allowed_peer_pids {
            let verdict = match owner {
                Ok(pid) => peer::check_owner(pid, pids, &target.config.allowed_peer_services),
                Err(e) => Err(format!("cannot tell which process owns it: {}", e)),
            };
            match verdict {
                Ok(why) => debug!("accepting the connection from {}: {}", peer, why),
                Err(why) => {
                    warn!("refusing the connection from {}: {}", peer, why);
                    continue;
                }
            }
        }
        let id = target.next_conn.fetch_add(1, Ordering::Relaxed);
        if let Ok(c) = stream.try_clone() {
            lock(&target.conns).insert(id, c);
        }
        let registered = Registered { target: target.clone(), id };
        std::thread::Builder::new().name("iscsi-conn".into()).spawn(move || {
            if let Err(e) = conn::run(stream, registered.target.clone()) {
                info!("{}: connection ended: {}", peer, e);
            }
            drop(registered);
        })?;
    }
    Ok(())
}

/// Keeps a connection in [`Target::connections`] until its thread ends, even by a panic.
struct Registered {
    target: Arc<Target>,
    id: u64,
}

impl Drop for Registered {
    fn drop(&mut self) {
        lock(&self.target.conns).remove(&self.id);
    }
}
