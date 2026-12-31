//! Leveled log lines, to stderr or to the sink a program sets.

use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use std::sync::OnceLock;
use std::time::Instant;

/// Takes the level and the line, without a newline.
pub type Sink = Box<dyn Fn(u8, &str) + Send + Sync>;

pub const ERROR: u8 = 0;
pub const WARN: u8 = 1;
pub const INFO: u8 = 2;
pub const DEBUG: u8 = 3;
pub const TRACE: u8 = 4;

static SINK: OnceLock<Sink> = OnceLock::new();
static LEVEL: AtomicU8 = AtomicU8::new(INFO);
/// Lines show the seconds since then: the first `set_level` or line.
static START: OnceLock<Instant> = OnceLock::new();

/// Only the first call has an effect.
pub fn set_sink(sink: Sink) {
    let _ = SINK.set(sink);
}

/// Sets the most verbose level that is printed.
pub fn set_level(level: u8) {
    START.get_or_init(Instant::now);
    LEVEL.store(level.min(TRACE), Relaxed);
}

#[inline]
pub fn enabled(level: u8) -> bool {
    level <= LEVEL.load(Relaxed)
}

#[doc(hidden)]
pub fn emit(level: u8, args: std::fmt::Arguments<'_>) {
    let tag = ["ERROR", "WARN ", "INFO ", "DEBUG", "TRACE"][level.min(TRACE) as usize];
    let line = format!("{:>9.3} {tag} {args}", START.get_or_init(Instant::now).elapsed().as_secs_f64());
    match SINK.get() {
        Some(sink) => sink(level, &line),
        None => eprintln!("{line}"),
    }
}

#[macro_export]
macro_rules! log_at {
    ($level:expr, $($arg:tt)*) => {
        if $crate::logging::enabled($level) {
            $crate::logging::emit($level, format_args!($($arg)*));
        }
    };
}

#[macro_export]
macro_rules! error { ($($arg:tt)*) => { $crate::log_at!($crate::logging::ERROR, $($arg)*) }; }
#[macro_export]
macro_rules! warn { ($($arg:tt)*) => { $crate::log_at!($crate::logging::WARN, $($arg)*) }; }
#[macro_export]
macro_rules! info { ($($arg:tt)*) => { $crate::log_at!($crate::logging::INFO, $($arg)*) }; }
#[macro_export]
macro_rules! debug { ($($arg:tt)*) => { $crate::log_at!($crate::logging::DEBUG, $($arg)*) }; }
#[macro_export]
macro_rules! trace { ($($arg:tt)*) => { $crate::log_at!($crate::logging::TRACE, $($arg)*) }; }
