use crate::scsi::Sense;
use std::any::Any;
use std::fmt;
use std::fs::File;
use std::io;

/// What a failed [`BlockDevice`] request tells the initiator instead of a medium error. A device
/// returns it inside the `io::Error` that [`DeviceFailure::error`] makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceFailure {
    /// The device expects to serve requests again soon. Windows retries after 10 s, a few times.
    NotReadyRetry,
    /// It does not know when it will. Windows fails the command at once.
    NotReady,
    /// The device itself failed: HARDWARE ERROR, INTERNAL TARGET FAILURE (04/44/00). Windows does not retry
    /// it.
    Hardware,
}

#[derive(Debug)]
struct Failure {
    failure: DeviceFailure,
    msg: String,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for Failure {}

impl DeviceFailure {
    pub fn error(self, msg: impl Into<String>) -> io::Error {
        let kind = match self {
            Self::NotReadyRetry => io::ErrorKind::TimedOut,
            Self::NotReady => io::ErrorKind::NotConnected,
            Self::Hardware => io::ErrorKind::Other,
        };
        io::Error::new(kind, Failure { failure: self, msg: msg.into() })
    }

    pub fn of(e: &io::Error) -> Option<DeviceFailure> {
        Some(e.get_ref()?.downcast_ref::<Failure>()?.failure)
    }

    pub fn sense(self) -> Sense {
        match self {
            Self::NotReadyRetry => Sense::NOT_READY_IN_PROGRESS,
            Self::NotReady => Sense::NOT_READY,
            Self::Hardware => Sense::INTERNAL_TARGET_FAILURE,
        }
    }
}

/// The device served as LUN 0. Addresses and lengths are in logical blocks; buffers are whole blocks.
pub trait BlockDevice: Send + Sync {
    /// In bytes.
    fn block_size(&self) -> u32;

    /// log2(physical block size / logical block size): 3 for a 512e disk.
    fn physical_exponent(&self) -> u8 {
        0
    }

    fn num_blocks(&self) -> u64;

    fn read(&self, lba: u64, buf: &mut [u8]) -> io::Result<()>;

    /// With `fua` the data must be durable on return.
    fn write(&self, lba: u64, buf: &[u8], fua: bool) -> io::Result<()>;

    /// Makes every completed write durable.
    fn flush(&self) -> io::Result<()>;

    fn unmap(&self, lba: u64, blocks: u64) -> io::Result<()>;

    fn supports_unmap(&self) -> bool {
        true
    }

    /// Whether unmapped blocks are guaranteed to read as zeros.
    fn unmap_reads_zero(&self) -> bool {
        false
    }

    /// UNMAPs of whole granules of this many blocks, aligned to LBA 0, free the most space.
    fn optimal_unmap_blocks(&self) -> u32 {
        1 << self.physical_exponent()
    }

    fn read_only(&self) -> bool {
        false
    }

    /// Set if the target may read some data itself, straight from a file.
    fn direct(&self) -> Option<&dyn DirectRead> {
        None
    }
}

/// `len` bytes at `file_off` of the file are the bytes at `at` of the read's data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Piece {
    pub file_off: u64,
    pub at: usize,
    pub len: usize,
}

/// Keeps the data of a planned read where it is, until [`DirectRead::finish`].
pub struct Ticket(pub Box<dyn Any + Send>);

#[derive(Debug)]
pub enum ReadEnd {
    /// Every piece was read, and the data went to the initiator.
    Read,
    /// A piece could not be read; the target then uses [`BlockDevice::read`].
    Failed(io::Error),
    /// The connection went away.
    Dropped,
}

/// Reads the target serves with asynchronous I/O on the device's file, with no worker in between.
pub trait DirectRead: Send + Sync {
    /// A new handle for one connection's reads. On Windows it must be open for overlapped reads and not
    /// bound to a completion port. Reads are unbuffered: buffers, offsets and lengths are multiples of 4 KiB.
    fn open(&self) -> io::Result<File>;

    /// Clears `pieces` and puts there where the data is. `None`: read it with [`BlockDevice::read`].
    fn plan(&self, lba: u64, blocks: u32, pieces: &mut Vec<Piece>) -> Option<Ticket>;

    /// Called exactly once for each ticket.
    fn finish(&self, ticket: Ticket, end: ReadEnd);
}
