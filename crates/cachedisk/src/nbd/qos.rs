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
//!
//! By default the time is that of the shallowest idle state that is not a
//! busy loop (WFI on Arm, C1 on x86): asking for less would keep x86 CPUs
//! spinning in their POLL state.

use iscsi_target::{info, warn};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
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

/// The wake-up time, in microseconds, of CPU 0's shallowest idle state that
/// is enabled and not a busy loop; `None` when the system lists none (no
/// idle states to keep the CPUs out of).
pub(crate) fn shallowest_idle_us() -> Option<u32> {
    shallowest_in(Path::new("/sys/devices/system/cpu/cpu0/cpuidle"))
}

fn shallowest_in(dir: &Path) -> Option<u32> {
    let mut best: Option<u32> = None;
    for e in fs::read_dir(dir).ok()?.flatten() {
        if !e.file_name().to_string_lossy().starts_with("state") {
            continue;
        }
        let read = |f: &str| fs::read_to_string(e.path().join(f)).map(|s| s.trim().to_string()).unwrap_or_default();
        if read("name") == "POLL" || read("disable") == "1" {
            continue;
        }
        if let Ok(us) = read("latency").parse::<u32>() {
            best = Some(best.map_or(us, |b| b.min(us)));
        }
    }
    best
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

#[cfg(test)]
mod tests {
    use super::*;

    fn state(dir: &Path, i: u32, name: &str, latency: u32, disable: bool) {
        let d = dir.join(format!("state{i}"));
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("name"), format!("{name}\n")).unwrap();
        fs::write(d.join("latency"), format!("{latency}\n")).unwrap();
        fs::write(d.join("disable"), if disable { "1\n" } else { "0\n" }).unwrap();
    }

    #[test]
    fn the_shallowest_idle_state_that_does_not_spin() {
        let root = std::env::temp_dir().join(format!("cachedisk-cpuidle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // x86: POLL is skipped, C1 is the one.
        let x86 = root.join("x86");
        for (i, (name, lat)) in [("POLL", 0), ("C1", 1), ("C1E", 2), ("C6", 170)].into_iter().enumerate() {
            state(&x86, i as u32, name, lat, false);
        }
        assert_eq!(shallowest_in(&x86), Some(1));
        // Arm with ACPI LPI states: WFI is state 0.
        let arm = root.join("arm");
        for (i, lat) in [1, 42, 231, 433].into_iter().enumerate() {
            state(&arm, i as u32, &format!("LPI-{i}"), lat, false);
        }
        assert_eq!(shallowest_in(&arm), Some(1));
        // A disabled state does not count.
        let off = root.join("off");
        state(&off, 0, "POLL", 0, false);
        state(&off, 1, "C1", 1, true);
        state(&off, 2, "C1E", 2, false);
        assert_eq!(shallowest_in(&off), Some(2));
        // No idle states at all.
        assert_eq!(shallowest_in(&root.join("none")), None);
        state(&root.join("poll"), 0, "POLL", 0, false);
        assert_eq!(shallowest_in(&root.join("poll")), None);
        fs::remove_dir_all(&root).unwrap();
    }
}
