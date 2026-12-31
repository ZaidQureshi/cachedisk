//! An SSD cache in front of a network block device; standard library only.

pub use aligned_buf as align;
pub mod crc32c;
mod dirty;
pub mod engine;
pub mod format;
mod index;
pub mod link;
pub mod log;
pub mod prefetcher;
#[cfg(test)]
mod sim;
pub mod storage;
#[cfg(unix)]
pub mod unix;
#[cfg(windows)]
pub mod win;

pub use engine::{
    create_cache, create_cache_with_log, discard_cache, format_image, pending_log, release_image, set_warning_sink,
    CacheCount, DiscardReport, Engine, HitEnd, HitPiece, HitPlan, ImageParams, LogStats, Names, OpenReport, Options,
    PendingLog, Prefetched, Stats, Step, MAX_PREFETCH,
};
pub use format::Uuid;
pub use index::IndexStats;
pub use link::{fault_error, fault_of, Fault, FixedNas, LinkState, LinkStatus, NasDevice};
pub use storage::{FileStorage, IoMode, MemStorage, Storage};
