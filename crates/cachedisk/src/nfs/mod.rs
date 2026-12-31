//! The macOS frontend. The served disk is a file on a small NFSv3 server inside serve, on a Unix socket that
//! only root can open; macOS mounts that with its own NFS client and attaches the file as a raw disk image.
//! That takes no kernel extension and no network port.

#[cfg(target_os = "macos")]
mod iokit;
#[cfg(target_os = "macos")]
mod mac;
mod parse;
pub(crate) mod plist;
pub(crate) mod server;
mod xdr;

#[cfg(target_os = "macos")]
pub(crate) use mac::{mounts, Nfs};
