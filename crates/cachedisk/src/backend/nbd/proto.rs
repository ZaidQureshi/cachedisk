//! The NBD protocol as a client speaks it: the fixed newstyle handshake
//! (`NBD_OPT_LIST`, `NBD_OPT_GO`), then requests and simple replies. The
//! numbers are those of the protocol's description,
//! <https://github.com/NetworkBlockDevice/nbd/blob/master/doc/proto.md>.

use std::fmt;
use std::io::{self, IoSlice, Read, Write};
use std::net::{IpAddr, Ipv6Addr, Shutdown, TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// The port NBD servers listen on (IANA's).
pub(crate) const DEFAULT_PORT: u16 = 10809;

pub(super) const NBDMAGIC: u64 = 0x4e42_444d_4147_4943;
pub(super) const IHAVEOPT: u64 = 0x4948_4156_454f_5054;
/// The second half of the oldstyle greeting, which has no options.
pub(super) const CLISERV_MAGIC: u64 = 0x0000_4202_8186_1253;
pub(super) const OPTION_REPLY_MAGIC: u64 = 0x0003_e889_0455_65a9;

pub(super) const HS_FIXED_NEWSTYLE: u16 = 1 << 0;
pub(super) const HS_NO_ZEROES: u16 = 1 << 1;

pub(super) const OPT_ABORT: u32 = 2;
pub(super) const OPT_LIST: u32 = 3;
pub(super) const OPT_GO: u32 = 7;

pub(super) const REP_ACK: u32 = 1;
pub(super) const REP_SERVER: u32 = 2;
pub(super) const REP_INFO: u32 = 3;
pub(super) const REP_ERROR: u32 = 1 << 31;
pub(super) const ERR_UNSUP: u32 = REP_ERROR | 1;
pub(super) const ERR_POLICY: u32 = REP_ERROR | 2;
pub(super) const ERR_TLS_REQD: u32 = REP_ERROR | 5;
pub(super) const ERR_UNKNOWN: u32 = REP_ERROR | 6;
pub(super) const ERR_SHUTDOWN: u32 = REP_ERROR | 7;

pub(super) const INFO_EXPORT: u16 = 0;
pub(super) const INFO_BLOCK_SIZE: u16 = 3;

/// Transmission flags: the export's, as the server gives them.
pub(super) const FLAG_HAS_FLAGS: u16 = 1 << 0;
pub(super) const FLAG_READ_ONLY: u16 = 1 << 1;
pub(super) const FLAG_SEND_FLUSH: u16 = 1 << 2;
pub(super) const FLAG_ROTATIONAL: u16 = 1 << 4;
pub(super) const FLAG_SEND_TRIM: u16 = 1 << 5;

pub(super) const REQUEST_MAGIC: u32 = 0x2560_9513;
pub(super) const SIMPLE_REPLY_MAGIC: u32 = 0x6744_6698;
const STRUCTURED_REPLY_MAGIC: u32 = 0x668e_33ef;
pub(super) const REQUEST_LEN: usize = 28;
pub(super) const REPLY_LEN: usize = 16;

pub(super) const CMD_READ: u16 = 0;
pub(super) const CMD_WRITE: u16 = 1;
pub(super) const CMD_DISC: u16 = 2;
pub(super) const CMD_FLUSH: u16 = 3;
pub(super) const CMD_TRIM: u16 = 4;

/// The longest export name NBD allows.
pub(crate) const MAX_NAME: usize = 4096;
/// The most a read or write carries without the server saying otherwise,
/// and the most cachedisk sends in one.
const MAX_PAYLOAD: u32 = 32 << 20;
/// The longest option reply cachedisk reads (names and descriptions are at
/// most 4 KiB each).
const MAX_OPTION_REPLY: u32 = 1 << 20;
/// The most exports a list may name.
const MAX_LISTED: usize = 10_000;

/// Where an NBD server listens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Address {
    Tcp {
        host: String,
        port: u16,
    },
    /// A Unix socket (Linux and macOS).
    Unix(PathBuf),
}

impl Address {
    /// `host[:port]`, `[IPv6 address]:port`, an IPv6 address alone, or on
    /// Linux and macOS `unix:/path`.
    pub fn parse(v: &str) -> Result<Address, String> {
        let v = v.trim();
        if let Some(path) = v.strip_prefix("unix:") {
            if !cfg!(unix) {
                return Err("an NBD server on a Unix socket (unix:) needs Linux or macOS".into());
            }
            if !path.starts_with('/') {
                return Err(format!("{v:?}: a Unix socket's path must be absolute, such as unix:/run/nbd.sock"));
            }
            return Ok(Address::Unix(PathBuf::from(path)));
        }
        let bad = || {
            format!(
                "{v:?} is not an NBD server's address: give host[:port], [IPv6 address]:port or unix:/path/to/socket"
            )
        };
        let (host, port) = if let Some(rest) = v.strip_prefix('[') {
            let (host, after) = rest.split_once(']').ok_or_else(bad)?;
            host.parse::<Ipv6Addr>().map_err(|_| bad())?;
            match after {
                "" => (host, None),
                p => (host, Some(p.strip_prefix(':').ok_or_else(bad)?)),
            }
        } else if v.parse::<Ipv6Addr>().is_ok() {
            (v, None)
        } else {
            let (host, port) = match v.rsplit_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (v, None),
            };
            if host.is_empty() || !host.chars().all(|c| c.is_ascii_alphanumeric() || "-._".contains(c)) {
                return Err(bad());
            }
            (host, port)
        };
        let port = match port {
            None => DEFAULT_PORT,
            Some(p) => p
                .parse::<u16>()
                .ok()
                .filter(|&p| p != 0)
                .ok_or_else(|| format!("{v:?}: the port must be a number from 1 to 65535"))?,
        };
        Ok(Address::Tcp { host: host.to_string(), port })
    }

    /// Whether the server is on this computer (a Unix socket, or a loopback
    /// address): then nothing goes over a network.
    pub fn is_local(&self) -> bool {
        match self {
            Address::Unix(_) => true,
            Address::Tcp { host, .. } => {
                host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
            }
        }
    }

    /// The export's NBD URI: `nbd://host:port/NAME`, or
    /// `nbd+unix:///NAME?socket=/path` (NBD's own way to name an export).
    pub fn uri(&self, export: &str) -> String {
        match self {
            Address::Tcp { .. } => format!("nbd://{self}/{}", escape(export)),
            Address::Unix(p) => format!("nbd+unix:///{}?socket={}", escape(export), escape(&p.to_string_lossy())),
        }
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Address::Tcp { host, port } if host.contains(':') => write!(f, "[{host}]:{port}"),
            Address::Tcp { host, port } => write!(f, "{host}:{port}"),
            Address::Unix(p) => write!(f, "unix:{}", p.display()),
        }
    }
}

/// Percent-encodes what a URI's path cannot hold as it is.
fn escape(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out += &format!("%{b:02X}");
        }
    }
    out
}

/// A connection to an NBD server.
pub(super) enum Stream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl Stream {
    /// Connects, giving up at `deadline`.
    pub fn connect(addr: &Address, deadline: Instant) -> Result<Stream, String> {
        let fail = |e: &dyn fmt::Display| format!("cannot connect to the NBD server at {addr}: {e}");
        match addr {
            Address::Tcp { host, port } => {
                let found = (host.as_str(), *port).to_socket_addrs().map_err(|e| fail(&e))?;
                let mut last = None;
                for a in found {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    match TcpStream::connect_timeout(&a, left) {
                        Ok(s) => {
                            let _ = s.set_nodelay(true);
                            return Ok(Stream::Tcp(s));
                        }
                        Err(e) => last = Some(e),
                    }
                }
                Err(match last {
                    Some(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => {
                        fail(&"it did not answer")
                    }
                    Some(e) => fail(&e),
                    None => fail(&format!("{host} has no address")),
                })
            }
            #[cfg(unix)]
            Address::Unix(p) => UnixStream::connect(p).map(Stream::Unix).map_err(|e| fail(&e)),
            #[cfg(not(unix))]
            Address::Unix(_) => Err(fail(&"Unix sockets need Linux or macOS")),
        }
    }

    pub fn try_clone(&self) -> io::Result<Stream> {
        match self {
            Stream::Tcp(s) => s.try_clone().map(Stream::Tcp),
            #[cfg(unix)]
            Stream::Unix(s) => s.try_clone().map(Stream::Unix),
        }
    }

    /// Read and write timeouts: only for the handshake. (A read that times
    /// out can leave a Windows socket unusable.)
    fn timeouts(&self, t: Option<Duration>) -> io::Result<()> {
        match self {
            Stream::Tcp(s) => s.set_read_timeout(t).and_then(|_| s.set_write_timeout(t)),
            #[cfg(unix)]
            Stream::Unix(s) => s.set_read_timeout(t).and_then(|_| s.set_write_timeout(t)),
        }
    }

    /// Ends the connection both ways: calls blocked on it return.
    pub fn shutdown(&self) {
        let _ = match self {
            Stream::Tcp(s) => s.shutdown(Shutdown::Both),
            #[cfg(unix)]
            Stream::Unix(s) => s.shutdown(Shutdown::Both),
        };
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            Stream::Unix(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            Stream::Unix(s) => s.write(buf),
        }
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.write_vectored(bufs),
            #[cfg(unix)]
            Stream::Unix(s) => s.write_vectored(bufs),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Writes all of `parts` in as few calls as the system takes: a request's
/// header and its data go out together.
pub(super) fn write_parts(w: &mut impl Write, parts: &[&[u8]]) -> io::Result<()> {
    let mut slices = [IoSlice::new(&[]), IoSlice::new(&[])];
    let n = parts.len().min(slices.len());
    for (s, p) in slices.iter_mut().zip(parts) {
        *s = IoSlice::new(p);
    }
    let mut bufs = &mut slices[..n];
    IoSlice::advance_slices(&mut bufs, 0);
    while !bufs.is_empty() {
        match w.write_vectored(bufs) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => IoSlice::advance_slices(&mut bufs, written),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// The handshake with a server: every read and write gives up at the
/// deadline.
struct Talk<'a> {
    s: &'a mut Stream,
    addr: &'a Address,
    deadline: Instant,
    timeout: Duration,
}

impl Talk<'_> {
    fn late(&self) -> String {
        format!(
            "the NBD server at {} did not answer within {} s (a server that takes one client at a time keeps \
             others waiting)",
            self.addr,
            self.timeout.as_secs()
        )
    }

    fn arm(&self) -> Result<(), String> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(self.late());
        }
        self.s.timeouts(Some(left)).map_err(|e| format!("cannot talk to the NBD server at {}: {e}", self.addr))
    }

    fn failed(&self, e: io::Error) -> String {
        match e.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => self.late(),
            io::ErrorKind::UnexpectedEof => format!("the NBD server at {} closed the connection", self.addr),
            _ => format!("the connection to the NBD server at {} failed: {e}", self.addr),
        }
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<(), String> {
        self.arm()?;
        self.s.read_exact(buf).map_err(|e| self.failed(e))
    }

    fn write(&mut self, data: &[u8]) -> Result<(), String> {
        self.arm()?;
        self.s.write_all(data).map_err(|e| self.failed(e))
    }

    fn u64(&mut self) -> Result<u64, String> {
        let mut b = [0u8; 8];
        self.read(&mut b)?;
        Ok(u64::from_be_bytes(b))
    }

    fn u16(&mut self) -> Result<u16, String> {
        let mut b = [0u8; 2];
        self.read(&mut b)?;
        Ok(u16::from_be_bytes(b))
    }

    /// The greeting: fixed newstyle only.
    fn greet(&mut self) -> Result<(), String> {
        if self.u64()? != NBDMAGIC {
            return Err(format!("the server at {} is not an NBD server (its greeting is not NBD's)", self.addr));
        }
        match self.u64()? {
            IHAVEOPT => {}
            CLISERV_MAGIC => {
                return Err(format!(
                    "the NBD server at {} speaks only NBD's oldstyle handshake; cachedisk needs the newstyle one",
                    self.addr
                ))
            }
            _ => return Err(format!("the server at {} sent a greeting NBD does not have", self.addr)),
        }
        let flags = self.u16()?;
        if flags & HS_FIXED_NEWSTYLE == 0 {
            return Err(format!(
                "the NBD server at {} does not speak NBD's fixed newstyle handshake, which cachedisk needs",
                self.addr
            ));
        }
        let ours = u32::from(HS_FIXED_NEWSTYLE | (flags & HS_NO_ZEROES));
        self.write(&ours.to_be_bytes())
    }

    fn option(&mut self, opt: u32, data: &[u8]) -> Result<(), String> {
        let mut b = Vec::with_capacity(16 + data.len());
        b.extend_from_slice(&IHAVEOPT.to_be_bytes());
        b.extend_from_slice(&opt.to_be_bytes());
        b.extend_from_slice(&(data.len() as u32).to_be_bytes());
        b.extend_from_slice(data);
        self.write(&b)
    }

    /// One reply to option `opt`: its type and data.
    fn reply(&mut self, opt: u32) -> Result<(u32, Vec<u8>), String> {
        let mut h = [0u8; 20];
        self.read(&mut h)?;
        let (magic, o, typ, len) = (be64(&h[..8]), be32(&h[8..12]), be32(&h[12..16]), be32(&h[16..20]));
        if magic != OPTION_REPLY_MAGIC || o != opt || len > MAX_OPTION_REPLY {
            return Err(self.garbled());
        }
        let mut data = vec![0u8; len as usize];
        self.read(&mut data)?;
        Ok((typ, data))
    }

    fn garbled(&self) -> String {
        format!("the NBD server at {} sent a reply NBD does not have", self.addr)
    }

    /// `NBD_OPT_LIST`: the exports, or why the server would not list them.
    fn list(&mut self) -> Result<Result<Vec<Listed>, Refused>, String> {
        self.option(OPT_LIST, &[])?;
        let mut out = Vec::new();
        loop {
            match self.reply(OPT_LIST)? {
                (REP_ACK, _) => return Ok(Ok(out)),
                (REP_SERVER, d) => {
                    let n = d.get(..4).map(be32).ok_or_else(|| self.garbled())? as usize;
                    let name = d.get(4..4 + n).ok_or_else(|| self.garbled())?;
                    if out.len() == MAX_LISTED {
                        return Err(format!("the NBD server at {} lists more than {MAX_LISTED} exports", self.addr));
                    }
                    out.push(Listed { name: String::from_utf8_lossy(name).into_owned(), about: message(&d[4 + n..]) });
                }
                (typ, d) if typ & REP_ERROR != 0 => return Ok(Err(Refused { code: typ, text: message(&d) })),
                _ => return Err(self.garbled()),
            }
        }
    }

    /// `NBD_OPT_GO` for the export `name` ("" is the default export), asking
    /// for its block sizes: then the transmission phase begins.
    fn go(&mut self, name: &str) -> Result<Export, String> {
        let mut d = Vec::with_capacity(8 + name.len());
        d.extend_from_slice(&(name.len() as u32).to_be_bytes());
        d.extend_from_slice(name.as_bytes());
        d.extend_from_slice(&1u16.to_be_bytes());
        d.extend_from_slice(&INFO_BLOCK_SIZE.to_be_bytes());
        self.option(OPT_GO, &d)?;
        let (mut export, mut block) = (None, None);
        loop {
            match self.reply(OPT_GO)? {
                (REP_INFO, d) => match d.get(..2).map(be16) {
                    Some(INFO_EXPORT) if d.len() >= 12 => export = Some((be64(&d[2..10]), be16(&d[10..12]))),
                    Some(INFO_BLOCK_SIZE) if d.len() >= 14 => {
                        block = Some((be32(&d[2..6]), be32(&d[6..10]), be32(&d[10..14])))
                    }
                    Some(INFO_EXPORT | INFO_BLOCK_SIZE) | None => return Err(self.garbled()),
                    // Information cachedisk did not ask for.
                    Some(_) => {}
                },
                (REP_ACK, _) => break,
                (typ, d) if typ & REP_ERROR != 0 => {
                    return Err(refused_go(self.addr, name, &Refused { code: typ, text: message(&d) }))
                }
                _ => return Err(self.garbled()),
            }
        }
        let (size, flags) =
            export.ok_or_else(|| format!("the NBD server at {} did not say how big the export is", self.addr))?;
        let (min_block, max_payload) = match block {
            Some((min, pref, max)) => {
                if !min.is_power_of_two() || min > 64 << 10 || max < min {
                    return Err(format!(
                        "the NBD server at {} gave block sizes NBD does not allow (least {min}, preferred {pref}, \
                         most {max})",
                        self.addr
                    ));
                }
                (min, max.min(MAX_PAYLOAD))
            }
            // What a client should assume without them.
            None => (1, MAX_PAYLOAD),
        };
        let flags = if flags & FLAG_HAS_FLAGS != 0 { flags } else { 0 };
        Ok(Export { size, flags, min_block, max_payload })
    }
}

/// A server's message in an option reply, as text.
fn message(d: &[u8]) -> String {
    let s = String::from_utf8_lossy(d);
    let s = s.trim();
    match s.char_indices().nth(200) {
        Some((at, _)) => format!("{}...", &s[..at]),
        None => s.to_string(),
    }
}

fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn be64(b: &[u8]) -> u64 {
    u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

/// An export a server listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Listed {
    pub name: String,
    /// Its description, if the server gave one.
    pub about: String,
}

/// An option the server refused: its error, and its message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Refused {
    pub code: u32,
    pub text: String,
}

/// Why the server would not open the export, in words.
fn refused_go(addr: &Address, name: &str, r: &Refused) -> String {
    let export = if name.is_empty() { "its default export".to_string() } else { format!("the export {name:?}") };
    let said = if r.text.is_empty() { String::new() } else { format!(" ({})", r.text) };
    match r.code {
        ERR_UNSUP => format!(
            "the NBD server at {addr} is too old: it does not take NBD_OPT_GO, which cachedisk needs to open an \
             export"
        ),
        ERR_TLS_REQD => format!(
            "the NBD server at {addr} asks for TLS, which cachedisk does not speak: serve {export} without TLS, on \
             a network you trust or on a Unix socket"
        ),
        ERR_UNKNOWN if name.is_empty() => {
            format!("the NBD server at {addr} has no default export{said}: name the export (nbd_export)")
        }
        ERR_UNKNOWN => format!("the NBD server at {addr} has no export named {name:?}{said}"),
        ERR_POLICY => format!("the NBD server at {addr} does not let this computer open {export}{said}"),
        ERR_SHUTDOWN => format!("the NBD server at {addr} is shutting down"),
        code => format!("the NBD server at {addr} refused to open {export} (error {}{said})", code & !REP_ERROR),
    }
}

/// An export, as the server described it when it was opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Export {
    /// Bytes.
    pub size: u64,
    /// Transmission flags (none unless the server set `NBD_FLAG_HAS_FLAGS`).
    pub flags: u16,
    /// What every offset and length must be a multiple of (1 if the server
    /// did not say).
    pub min_block: u32,
    /// The most one read or write may carry.
    pub max_payload: u32,
}

impl Export {
    /// The sector size cachedisk uses: the server's least block, and at
    /// least 512.
    pub fn sector(&self) -> u32 {
        self.min_block.max(512)
    }

    /// The bytes cachedisk uses: whole sectors.
    pub fn usable_size(&self) -> u64 {
        let s = u64::from(self.sector());
        self.size / s * s
    }

    /// The most one request carries: whole sectors.
    pub fn max_io(&self) -> usize {
        let s = self.sector() as usize;
        (self.max_payload as usize / s * s).max(s)
    }

    pub fn trims(&self) -> bool {
        self.flags & FLAG_SEND_TRIM != 0
    }

    pub fn rotational(&self) -> bool {
        self.flags & FLAG_ROTATIONAL != 0
    }

    /// Why cachedisk cannot use it, if it cannot.
    pub fn unusable(&self) -> Option<String> {
        if self.flags & FLAG_READ_ONLY != 0 {
            Some("the server offers it read-only".into())
        } else if self.flags & FLAG_SEND_FLUSH == 0 {
            Some(
                "the server takes no flushes (NBD_FLAG_SEND_FLUSH), so no write could ever be known to be safe on \
                 it"
                .into(),
            )
        } else if self.min_block > 4096 {
            Some(format!(
                "the server needs requests of {} bytes at least; cachedisk's sectors are 4096 at most",
                self.min_block
            ))
        } else {
            None
        }
    }
}

/// Connects and opens the export `name` within `timeout`: the connection,
/// ready for requests (without timeouts), and the export.
pub(super) fn open(addr: &Address, name: &str, timeout: Duration) -> Result<(Stream, Export), String> {
    let deadline = Instant::now() + timeout;
    let mut s = Stream::connect(addr, deadline)?;
    let mut t = Talk { s: &mut s, addr, deadline, timeout };
    t.greet()?;
    let e = t.go(name)?;
    s.timeouts(None).map_err(|e| format!("cannot set up the connection to the NBD server at {addr}: {e}"))?;
    Ok((s, e))
}

/// The server's exports (`NBD_OPT_LIST`), or why it would not list them.
pub(super) fn list(addr: &Address, timeout: Duration) -> Result<Result<Vec<Listed>, Refused>, String> {
    let deadline = Instant::now() + timeout;
    let mut s = Stream::connect(addr, deadline)?;
    let mut t = Talk { s: &mut s, addr, deadline, timeout };
    t.greet()?;
    let found = t.list()?;
    // Done with this connection; the server may answer or just close it.
    let _ = t.option(OPT_ABORT, &[]);
    Ok(found)
}

/// A request's header.
pub(super) fn request(cmd: u16, cookie: u64, off: u64, len: u32) -> [u8; REQUEST_LEN] {
    let mut b = [0u8; REQUEST_LEN];
    b[0..4].copy_from_slice(&REQUEST_MAGIC.to_be_bytes());
    b[6..8].copy_from_slice(&cmd.to_be_bytes());
    b[8..16].copy_from_slice(&cookie.to_be_bytes());
    b[16..24].copy_from_slice(&off.to_be_bytes());
    b[24..28].copy_from_slice(&len.to_be_bytes());
    b
}

/// A simple reply's error and cookie.
pub(super) fn reply(b: &[u8; REPLY_LEN]) -> Result<(u32, u64), String> {
    match be32(&b[0..4]) {
        SIMPLE_REPLY_MAGIC => Ok((be32(&b[4..8]), be64(&b[8..16]))),
        STRUCTURED_REPLY_MAGIC => Err("the server sent a structured reply, which cachedisk did not ask for".into()),
        _ => Err("the server sent a reply NBD does not have".into()),
    }
}

/// An error a server answered a request with, in words. (NBD's numbers are
/// Linux's, whatever system the server runs on.)
pub(super) fn errno(e: u32) -> String {
    let what = match e {
        1 => "EPERM: not allowed",
        5 => "EIO: an input/output error",
        12 => "ENOMEM: out of memory",
        22 => "EINVAL: an invalid request",
        28 => "ENOSPC: no space left",
        75 => "EOVERFLOW: beyond the export's end",
        95 => "ENOTSUP: not supported",
        108 => "ESHUTDOWN: the server is shutting down",
        _ => return format!("error {e}"),
    };
    what.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        let tcp = |h: &str, port| Address::Tcp { host: h.into(), port };
        assert_eq!(Address::parse("nbd.lan").unwrap(), tcp("nbd.lan", 10809));
        assert_eq!(Address::parse(" nbd.lan:10900 ").unwrap(), tcp("nbd.lan", 10900));
        assert_eq!(Address::parse("192.0.2.7:1").unwrap(), tcp("192.0.2.7", 1));
        assert_eq!(Address::parse("[2001:db8::7]:10810").unwrap(), tcp("2001:db8::7", 10810));
        assert_eq!(Address::parse("[2001:db8::7]").unwrap(), tcp("2001:db8::7", 10809));
        assert_eq!(Address::parse("2001:db8::7").unwrap(), tcp("2001:db8::7", 10809));
        for bad in ["", "nbd.lan:", "nbd.lan:0", "nbd.lan:65536", "nbd.lan:x", "[2001:db8::7", "[nbd.lan]:1", "a b"] {
            assert!(Address::parse(bad).is_err(), "{bad:?}");
        }
        assert!(Address::parse("nbd.lan:x").unwrap_err().contains("the port must be a number"));
        assert_eq!(tcp("2001:db8::7", 10810).to_string(), "[2001:db8::7]:10810");
        assert_eq!(tcp("nbd.lan", 10809).to_string(), "nbd.lan:10809");
        assert_eq!(tcp("nbd.lan", 10809).uri("media"), "nbd://nbd.lan:10809/media");
        assert_eq!(tcp("nbd.lan", 10809).uri(""), "nbd://nbd.lan:10809/");
        assert_eq!(tcp("nbd.lan", 1).uri("a b/c%"), "nbd://nbd.lan:1/a%20b/c%25");
        assert!(tcp("127.0.0.1", 1).is_local() && tcp("::1", 1).is_local() && tcp("LocalHost", 1).is_local());
        assert!(!tcp("192.0.2.7", 1).is_local() && !tcp("nbd.lan", 1).is_local());
        if cfg!(unix) {
            let u = Address::parse("unix:/run/nbd.sock").unwrap();
            assert_eq!(u, Address::Unix("/run/nbd.sock".into()));
            assert_eq!(u.to_string(), "unix:/run/nbd.sock");
            assert_eq!(u.uri("media"), "nbd+unix:///media?socket=/run/nbd.sock");
            assert!(u.is_local());
            assert!(Address::parse("unix:nbd.sock").unwrap_err().contains("must be absolute"));
        } else {
            assert!(Address::parse("unix:/run/nbd.sock").unwrap_err().contains("needs Linux or macOS"));
        }
    }

    #[test]
    fn requests_and_replies() {
        let r = request(CMD_WRITE, 0x0102030405060708, 4096, 512);
        assert_eq!(&r[..8], &[0x25, 0x60, 0x95, 0x13, 0, 0, 0, 1]);
        assert_eq!(&r[8..16], &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(&r[16..28], &[0, 0, 0, 0, 0, 0, 0x10, 0, 0, 0, 2, 0]);
        let mut b = [0u8; REPLY_LEN];
        b[..4].copy_from_slice(&SIMPLE_REPLY_MAGIC.to_be_bytes());
        b[4..8].copy_from_slice(&28u32.to_be_bytes());
        b[8..].copy_from_slice(&9u64.to_be_bytes());
        assert_eq!(reply(&b), Ok((28, 9)));
        b[..4].copy_from_slice(&STRUCTURED_REPLY_MAGIC.to_be_bytes());
        assert!(reply(&b).unwrap_err().contains("structured reply"));
        b[0] = 0;
        assert!(reply(&b).is_err());
        assert_eq!(errno(28), "ENOSPC: no space left");
        assert_eq!(errno(1000), "error 1000");
    }

    #[test]
    fn what_an_export_allows() {
        let e = Export { size: (1 << 30) + 100, flags: 0b10_0101, min_block: 1, max_payload: 32 << 20 };
        assert_eq!((e.sector(), e.usable_size(), e.max_io()), (512, 1 << 30, 32 << 20));
        assert!(e.trims() && !e.rotational() && e.unusable().is_none());
        let e = Export { min_block: 4096, max_payload: 6000, ..e };
        assert_eq!((e.sector(), e.max_io()), (4096, 4096));
        assert!(Export { flags: 0b111, ..e }.unusable().unwrap().contains("read-only"));
        assert!(Export { flags: 0b1, ..e }.unusable().unwrap().contains("no flushes"));
        assert!(Export { min_block: 8192, ..e }.unusable().unwrap().contains("8192"));
    }

    #[test]
    fn refusals_in_words() {
        let a = Address::parse("nbd.lan").unwrap();
        let r = |code, text: &str| Refused { code, text: text.into() };
        assert!(refused_go(&a, "", &r(ERR_UNSUP, "")).contains("too old"));
        assert!(refused_go(&a, "m", &r(ERR_TLS_REQD, "")).contains("serve the export \"m\" without TLS"));
        assert_eq!(
            refused_go(&a, "", &r(ERR_UNKNOWN, "")),
            "the NBD server at nbd.lan:10809 has no default export: name the export (nbd_export)"
        );
        assert_eq!(
            refused_go(&a, "m", &r(ERR_UNKNOWN, "no such export")),
            "the NBD server at nbd.lan:10809 has no export named \"m\" (no such export)"
        );
        assert!(refused_go(&a, "m", &r(ERR_POLICY, "")).contains("does not let this computer open"));
        assert!(refused_go(&a, "m", &r(REP_ERROR | 99, "x")).ends_with("(error 99 (x))"));
        assert_eq!(message(&[b'a'; 300]).len(), 203);
    }
}
