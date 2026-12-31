//! What it takes of generic netlink to command the kernel's "nbd" family (include/uapi/linux/nbd-netlink.h).
//! Every command needs CAP_SYS_ADMIN.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::{Command, Stdio};

const NLM_F_REQUEST: u16 = 0x01;
const NLM_F_ACK: u16 = 0x04;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
/// Of a message: nlmsghdr, then genlmsghdr.
const NL_HEAD: usize = 16;
const HEAD: usize = 20;

const GENL_ID_CTRL: u16 = 16;
const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;

const NLA_F_NESTED: u16 = 1 << 15;
const NLA_F_NET_BYTEORDER: u16 = 1 << 14;

const VERSION: u8 = 1;
const CMD_CONNECT: u8 = 1;
const CMD_DISCONNECT: u8 = 2;
const CMD_RECONFIGURE: u8 = 3;
const ATTR_INDEX: u16 = 1;
const ATTR_SIZE_BYTES: u16 = 2;
const ATTR_BLOCK_SIZE_BYTES: u16 = 3;
const ATTR_TIMEOUT: u16 = 4;
const ATTR_SERVER_FLAGS: u16 = 5;
const ATTR_CLIENT_FLAGS: u16 = 6;
const ATTR_SOCKETS: u16 = 7;
const ATTR_DEAD_CONN_TIMEOUT: u16 = 8;
const ATTR_BACKEND_IDENTIFIER: u16 = 10;
const SOCK_ITEM: u16 = 1;
const SOCK_FD: u16 = 1;

/// A request being built. Its length and sequence number are filled in when it is sent.
struct Msg {
    buf: Vec<u8>,
}

impl Msg {
    fn new(family: u16, cmd: u8, version: u8) -> Msg {
        let mut buf = vec![0; HEAD];
        buf[4..6].copy_from_slice(&family.to_ne_bytes());
        buf[6..8].copy_from_slice(&(NLM_F_REQUEST | NLM_F_ACK).to_ne_bytes());
        buf[16..18].copy_from_slice(&[cmd, version]);
        Msg { buf }
    }

    /// Adds an attribute whose data `fill` appends.
    fn attr(&mut self, ty: u16, fill: impl FnOnce(&mut Msg)) -> &mut Msg {
        let at = self.buf.len();
        self.buf.extend_from_slice(&[0; 2]);
        self.buf.extend_from_slice(&ty.to_ne_bytes());
        fill(self);
        let end = self.buf.len();
        self.buf[at..at + 2].copy_from_slice(&((end - at) as u16).to_ne_bytes());
        // The padding is not part of the attribute's length.
        self.buf.resize(end.next_multiple_of(4), 0);
        self
    }

    fn put(&mut self, ty: u16, data: &[u8]) -> &mut Msg {
        self.attr(ty, |m| m.buf.extend_from_slice(data))
    }

    fn put_u64(&mut self, ty: u16, v: u64) -> &mut Msg {
        self.put(ty, &v.to_ne_bytes())
    }

    fn put_str(&mut self, ty: u16, s: &str) -> &mut Msg {
        self.put(ty, &[s.as_bytes(), &[0]].concat())
    }
}

type Attrs = Vec<(u16, Vec<u8>)>;

fn parse_attrs(mut b: &[u8]) -> Attrs {
    let mut out = Vec::new();
    while let [l0, l1, t0, t1, ..] = *b {
        let len = usize::from(u16::from_ne_bytes([l0, l1]));
        let Some(data) = b.get(4..len) else { break };
        out.push((u16::from_ne_bytes([t0, t1]) & !(NLA_F_NESTED | NLA_F_NET_BYTEORDER), data.to_vec()));
        b = b.get(len.next_multiple_of(4)..).unwrap_or_default();
    }
    out
}

/// The start of the first attribute `ty` that is long enough.
fn find<const N: usize>(attrs: &Attrs, ty: u16) -> Option<[u8; N]> {
    attrs.iter().filter(|a| a.0 == ty).find_map(|a| a.1.first_chunk().copied())
}

/// The result of a system call that returns less than 0 for an error.
fn check(r: isize) -> io::Result<usize> {
    usize::try_from(r).map_err(|_| io::Error::last_os_error())
}

struct Socket {
    fd: OwnedFd,
    seq: u32,
}

impl Socket {
    fn open() -> io::Result<Socket> {
        extern "C" {
            fn socket(domain: i32, ty: i32, protocol: i32) -> i32;
            fn bind(fd: i32, addr: *const [u16; 6], len: u32) -> i32;
        }
        const AF_NETLINK: i32 = 16;
        const SOCK_RAW: i32 = 3;
        const SOCK_CLOEXEC: i32 = 0o2_000_000;
        const NETLINK_GENERIC: i32 = 16;
        // SAFETY: only integers.
        let fd = check(unsafe { socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_GENERIC) } as isize)?;
        // SAFETY: a new descriptor that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
        // A sockaddr_nl of 12 bytes: the family, then a port and groups of 0, for the kernel to choose.
        let addr = [AF_NETLINK as u16, 0, 0, 0, 0, 0];
        // SAFETY: the address is valid for the length given.
        check(unsafe { bind(fd.as_raw_fd(), &addr, 12) } as isize)?;
        Ok(Socket { fd, seq: 0 })
    }

    /// Sends `msg`, and returns the attributes of all replies up to the kernel's acknowledgement.
    fn request(&mut self, mut msg: Msg) -> io::Result<Attrs> {
        extern "C" {
            fn send(fd: i32, buf: *const u8, len: usize, flags: i32) -> isize;
            fn recv(fd: i32, buf: *mut u8, len: usize, flags: i32) -> isize;
        }
        self.seq = self.seq.wrapping_add(1);
        let len = msg.buf.len();
        msg.buf[..4].copy_from_slice(&(len as u32).to_ne_bytes());
        msg.buf[8..12].copy_from_slice(&self.seq.to_ne_bytes());
        let fd = self.fd.as_raw_fd();
        // SAFETY: the buffer is valid for its length.
        check(unsafe { send(fd, msg.buf.as_ptr(), len, 0) })?;
        let mut attrs = Vec::new();
        let mut buf = vec![0u8; 65536];
        loop {
            // SAFETY: as above.
            let n = match check(unsafe { recv(fd, buf.as_mut_ptr(), buf.len(), 0) }) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                r => r?,
            };
            let mut rest = &buf[..n];
            while rest.len() >= NL_HEAD {
                let word = |at: usize| u32::from_ne_bytes([rest[at], rest[at + 1], rest[at + 2], rest[at + 3]]);
                let len = word(0) as usize;
                if len < NL_HEAD || len > rest.len() {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "bad netlink message"));
                }
                if word(8) == self.seq {
                    match u16::from_ne_bytes([rest[4], rest[5]]) {
                        NLMSG_ERROR if len >= HEAD => {
                            let err = word(NL_HEAD) as i32;
                            return if err == 0 { Ok(attrs) } else { Err(io::Error::from_raw_os_error(-err)) };
                        }
                        NLMSG_DONE => return Ok(attrs),
                        _ => attrs.extend(parse_attrs(rest.get(HEAD..len).unwrap_or_default())),
                    }
                }
                rest = rest.get(len.next_multiple_of(4)..).unwrap_or_default();
            }
        }
    }

    fn family(&mut self, name: &str) -> io::Result<u16> {
        let mut m = Msg::new(GENL_ID_CTRL, CTRL_CMD_GETFAMILY, 1);
        m.put_str(CTRL_ATTR_FAMILY_NAME, name);
        find(&self.request(m)?, CTRL_ATTR_FAMILY_ID)
            .map(u16::from_ne_bytes)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no generic netlink family {name}")))
    }
}

pub(crate) struct Connect<'a> {
    pub size: u64,
    pub block: u64,
    /// Seconds before a request counts as lost. 0 keeps the block layer's timer, which never drops the connection
    /// for a slow request.
    pub timeout: u64,
    /// Seconds that requests wait for a new connection once the old one died.
    pub dead_timeout: u64,
    pub server_flags: u64,
    pub backend: &'a str,
    /// One socket per connection.
    pub fds: &'a [RawFd],
}

/// The nbd family; loads the kernel's module if need be.
fn open() -> io::Result<(Socket, u16)> {
    let mut s = Socket::open()?;
    match s.family("nbd") {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        r => return r.map(|f| (s, f)),
    }
    let mut modprobe = Command::new("modprobe");
    modprobe.arg("nbd").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if modprobe.status().is_ok_and(|st| st.success()) {
        iscsi_target::info!("loaded the kernel's nbd module");
        if let Ok(f) = s.family("nbd") {
            return Ok((s, f));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "the kernel has no nbd driver (modprobe nbd failed; some distributions ship it in a separate package, \
         such as linux-modules-extra)",
    ))
}

fn put_sockets(m: &mut Msg, fds: &[RawFd]) {
    m.attr(ATTR_SOCKETS | NLA_F_NESTED, |m| {
        for fd in fds {
            m.attr(SOCK_ITEM | NLA_F_NESTED, |m| {
                m.put(SOCK_FD, &fd.to_ne_bytes());
            });
        }
    });
}

/// Runs the command `cmd` with the attributes that `fill` adds. `what` starts an error's message.
fn command(cmd: u8, what: &str, fill: impl FnOnce(&mut Msg)) -> io::Result<Attrs> {
    let (mut s, family) = open()?;
    let mut m = Msg::new(family, cmd, VERSION);
    fill(&mut m);
    s.request(m).map_err(|e| match e.raw_os_error() {
        Some(1) => io::Error::new(io::ErrorKind::PermissionDenied, format!("{what} needs root (CAP_SYS_ADMIN)")),
        _ => io::Error::new(e.kind(), format!("{what} failed: {e}")),
    })
}

/// Attaches a free device, which the kernel picks or makes, and returns its index.
pub(crate) fn connect(c: &Connect) -> io::Result<u32> {
    let attrs = command(CMD_CONNECT, "attaching an NBD device", |m| {
        m.put_u64(ATTR_SIZE_BYTES, c.size)
            .put_u64(ATTR_BLOCK_SIZE_BYTES, c.block)
            .put_u64(ATTR_TIMEOUT, c.timeout)
            .put_u64(ATTR_DEAD_CONN_TIMEOUT, c.dead_timeout)
            .put_u64(ATTR_SERVER_FLAGS, c.server_flags)
            .put_u64(ATTR_CLIENT_FLAGS, 0)
            .put_str(ATTR_BACKEND_IDENTIFIER, c.backend);
        put_sockets(m, c.fds);
    })?;
    find(&attrs, ATTR_INDEX)
        .map(u32::from_ne_bytes)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "the kernel did not say which NBD device it bound"))
}

/// Replaces a device's dead connections. The kernel reports success also when it found none, as another process
/// still serves the device: it then closes the sockets, which only their other ends show.
pub(crate) fn reconfigure(index: u32, backend: &str, fds: &[RawFd]) -> io::Result<()> {
    command(CMD_RECONFIGURE, &format!("re-attaching /dev/nbd{index}"), |m| {
        m.put(ATTR_INDEX, &index.to_ne_bytes()).put_str(ATTR_BACKEND_IDENTIFIER, backend);
        put_sockets(m, fds);
    })
    .map(drop)
}

/// The kernel fails the requests still in flight, and closes the connections.
pub(crate) fn disconnect(index: u32) -> io::Result<()> {
    command(CMD_DISCONNECT, &format!("detaching /dev/nbd{index}"), |m| {
        m.put(ATTR_INDEX, &index.to_ne_bytes());
    })
    .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attributes_nest_and_parse() {
        let mut m = Msg::new(30, CMD_CONNECT, VERSION);
        m.put_u64(ATTR_SIZE_BYTES, 1 << 30).put_str(ATTR_BACKEND_IDENTIFIER, "nasdisk:x");
        put_sockets(&mut m, &[7, 9, 11]);
        let attrs = parse_attrs(&m.buf[20..]);
        assert_eq!(attrs.len(), 3);
        assert_eq!(attrs[0], (ATTR_SIZE_BYTES, (1u64 << 30).to_ne_bytes().to_vec()));
        assert_eq!(attrs[1], (ATTR_BACKEND_IDENTIFIER, b"nasdisk:x\0".to_vec()));
        let (ty, nested) = &attrs[2];
        assert_eq!(*ty, ATTR_SOCKETS);
        // One item per connection, in order.
        let items = parse_attrs(nested);
        assert_eq!(items.len(), 3);
        for (item, fd) in items.iter().zip([7u32, 9, 11]) {
            assert_eq!(item.0, SOCK_ITEM);
            assert_eq!(parse_attrs(&item.1), vec![(SOCK_FD, fd.to_ne_bytes().to_vec())]);
        }
    }
}
