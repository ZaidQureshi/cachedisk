//! A user-mode iSCSI initiator (RFC 7143) for one LUN of one target, for systems whose own cannot be used:
//! one session with one connection, ErrorRecoveryLevel 0, no digests, one-way CHAP.
//!
//! Any error ends the connection, fails every waiting command, and leaves it to the owner to log in again.
//! A login with the same initiator name and ISID makes the target end the old session and its tasks first
//! (RFC 7143, 6.3.5), so that a write that was given up on never lands after a newer one: keep one ISID for
//! the life of a volume ([`isid_from_seed`]).

pub mod scsi;
mod session;

pub use scsi::{Disk, DiskInfo, ScsiError, Sense};
pub use session::{
    discover, isid_from_seed, login_status, random_isid, with_port, AsyncEvent, CommandError, Completion, Dir,
    DiscoveredTarget, LoginError, LoginOptions, Negotiated, Session, Stats,
};
