//! Keeps the CPUs from sleeping deeply while the drive is busy.
//!
//! Each request passes through several threads, and each hand-off wakes a
//! thread whose CPU may have dropped into an idle state that takes tens to
//! hundreds of microseconds to leave. While requests come in, serve holds a
//! request on Linux's PM QoS interface (/dev/cpu_dma_latency) that the
//! CPUs wake within the configured time, which keeps them out of the deeper
//! states; a second after the last request it lets go, and the CPUs sleep as
//! usual. The interface is the whole system's: every CPU stays shallower
//! while it is held.

use iscsi_target::{info, warn};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

const DEVICE: &str = "/dev/cpu_dma_latency";

/// How often the holder looks whether requests still come in.
const TICK: Duration = Duration::from_millis(200);

/// Held this long after the last request.
const LINGER_TICKS: u32 = 5;

struct Inner {
    us: u32,
    /// A request came in since the holder last looked.
    busy: AtomicBool,
    held: AtomicBool,
    stop: AtomicBool,
}

pub(crate) struct CpuLatency {
    inner: Arc<Inner>,
    thread: Option<JoinHandle<()>>,
}

fn hold(us: u32) -> io::Result<File> {
    let mut f = OpenOptions::new().write(true).open(DEVICE)?;
    // The kernel takes the value as 4 bytes in the machine's order.
    f.write_all(&(us.min(i32::MAX as u32) as i32).to_ne_bytes())?;
    Ok(f)
}

impl CpuLatency {
    /// Starts holding `us` microseconds while requests come in; fails when
    /// the interface cannot be used (it needs root).
    pub(crate) fn start(us: u32) -> io::Result<CpuLatency> {
        drop(hold(us).map_err(|e| io::Error::new(e.kind(), format!("{DEVICE}: {e}")))?);
        let inner = Arc::new(Inner {
            us,
            busy: AtomicBool::new(false),
            held: AtomicBool::new(false),
            stop: AtomicBool::new(false),
        });
        let i = inner.clone();
        let thread = thread::Builder::new().name("cpu-latency".into()).spawn(move || run(&i))?;
        info!("while the drive is busy, the CPUs are asked to wake within {us} us ({DEVICE})");
        Ok(CpuLatency { inner, thread: Some(thread) })
    }

    /// A request came in.
    pub(crate) fn touch(&self) {
        self.inner.busy.store(true, Relaxed);
        if !self.inner.held.load(Relaxed) {
            if let Some(t) = &self.thread {
                t.thread().unpark();
            }
        }
    }
}

impl Drop for CpuLatency {
    fn drop(&mut self) {
        self.inner.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

fn run(inner: &Inner) {
    let mut held: Option<File> = None;
    let mut quiet = 0;
    while !inner.stop.load(Relaxed) {
        if held.is_none() {
            if !inner.busy.swap(false, Relaxed) {
                thread::park();
                continue;
            }
            match hold(inner.us) {
                Ok(f) => {
                    held = Some(f);
                    inner.held.store(true, Relaxed);
                    quiet = 0;
                }
                Err(e) => {
                    warn!("cannot keep the CPUs awake through {DEVICE} ({e}); they sleep as usual");
                    return;
                }
            }
        } else {
            thread::park_timeout(TICK);
            if inner.busy.swap(false, Relaxed) {
                quiet = 0;
            } else {
                quiet += 1;
                if quiet >= LINGER_TICKS {
                    // Closing the file withdraws the request.
                    held = None;
                    inner.held.store(false, Relaxed);
                }
            }
        }
    }
}
