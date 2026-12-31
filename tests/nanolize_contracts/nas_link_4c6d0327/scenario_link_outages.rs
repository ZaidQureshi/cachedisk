//! What an engine says and does, request by request, while the NAS goes
//! away, comes back or comes back changed.

use cachedisk_engine::format::{read_image, ImageHeader, ImageState, IMAGE_DATA_OFFSET, IMAGE_HEADER_OFFSETS};
use cachedisk_engine::{
    create_cache_with_log, fault_of, format_image, set_warning_sink, Engine, ImageParams, MemStorage, Names,
    NasDevice, Options, Storage, Uuid,
};
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const MIB: u64 = 1 << 20;
/// What one miss fetches; reads this far apart never share cached data.
const UNIT: u64 = 64 << 10;

/// Which requests something applies to: their kinds (r, w, f, t) and the
/// range of offsets.
type Which = (&'static str, u64, u64);
const DATA: u64 = IMAGE_DATA_OFFSET;
const END: u64 = u64::MAX;

/// One handle on the NAS volume. Its requests can fail or be held, and it
/// notes those that arrive.
struct Disk {
    mem: Arc<MemStorage>,
    fail: Mutex<Option<(Which, &'static str)>>,
    /// Fails one request of any kind, then no more.
    fail_once: Mutex<Option<&'static str>>,
    /// Failing writes reach the volume all the same.
    land: Mutex<bool>,
    hold: Mutex<Option<Which>>,
    released: Condvar,
    arrived: Mutex<Vec<(char, u64)>>,
}

impl Disk {
    fn new(mem: Arc<MemStorage>) -> Arc<Disk> {
        Arc::new(Disk {
            mem,
            fail: Mutex::new(None),
            fail_once: Mutex::new(None),
            land: Mutex::new(false),
            hold: Mutex::new(None),
            released: Condvar::new(),
            arrived: Mutex::new(Vec::new()),
        })
    }

    fn fail(&self, which: Which, why: &'static str) {
        *self.fail.lock().unwrap() = Some((which, why));
    }

    fn work(&self) {
        *self.fail.lock().unwrap() = None;
    }

    fn fail_once(&self, why: &'static str) {
        *self.fail_once.lock().unwrap() = Some(why);
    }

    fn hold(&self, which: Which) {
        *self.hold.lock().unwrap() = Some(which);
    }

    fn arrive(&self, kind: char, off: u64) -> io::Result<()> {
        let hit = |w: &Which| w.0.contains(kind) && (w.1..w.2).contains(&off);
        self.arrived.lock().unwrap().push((kind, off));
        let mut held = self.hold.lock().unwrap();
        while held.as_ref().is_some_and(hit) {
            held = self.released.wait(held).unwrap();
        }
        drop(held);
        if let Some(why) = self.fail_once.lock().unwrap().take() {
            return Err(io::Error::new(io::ErrorKind::ConnectionReset, why));
        }
        match *self.fail.lock().unwrap() {
            Some((w, why)) if hit(&w) => Err(io::Error::new(io::ErrorKind::InvalidData, why)),
            _ => Ok(()),
        }
    }
}

impl Storage for Disk {
    fn size(&self) -> u64 {
        self.mem.size()
    }
    fn sector_size(&self) -> u32 {
        self.mem.sector_size()
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        self.arrive('r', off)?;
        self.mem.read_at(off, buf)
    }
    fn write_at(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        let r = self.arrive('w', off);
        if r.is_ok() || *self.land.lock().unwrap() {
            self.mem.write_at(off, buf)?;
        }
        r
    }
    fn flush(&self) -> io::Result<()> {
        self.arrive('f', 0)?;
        self.mem.flush()
    }
    fn trim(&self, off: u64, len: u64) -> io::Result<()> {
        self.arrive('t', off)?;
        self.mem.trim(off, len)
    }
}

/// The NAS: each open gives what `next` says, and the disk opened last once
/// that runs out.
struct Nas {
    disk: Mutex<Arc<Disk>>,
    next: Mutex<VecDeque<Result<Arc<Disk>, &'static str>>>,
    opens: Mutex<u64>,
    conn: Mutex<Option<&'static str>>,
    hold_open: Mutex<bool>,
    released: Condvar,
}

impl Nas {
    fn new(disk: &Arc<Disk>) -> Arc<Nas> {
        Arc::new(Nas {
            disk: Mutex::new(disk.clone()),
            next: Mutex::new(VecDeque::new()),
            opens: Mutex::new(0),
            conn: Mutex::new(None),
            hold_open: Mutex::new(false),
            released: Condvar::new(),
        })
    }

    fn then(&self, next: Result<Arc<Disk>, &'static str>) {
        self.next.lock().unwrap().push_back(next);
    }

    fn opens(&self) -> u64 {
        *self.opens.lock().unwrap()
    }

    fn connect(&self, name: Option<&'static str>) {
        *self.conn.lock().unwrap() = name;
    }
}

impl NasDevice for Nas {
    fn open(&self) -> io::Result<Arc<dyn Storage>> {
        *self.opens.lock().unwrap() += 1;
        let mut held = self.hold_open.lock().unwrap();
        while *held {
            held = self.released.wait(held).unwrap();
        }
        drop(held);
        let mut disk = self.disk.lock().unwrap();
        match self.next.lock().unwrap().pop_front() {
            Some(Err(why)) => return Err(io::Error::new(io::ErrorKind::NotFound, why)),
            Some(Ok(d)) => *disk = d,
            None => {}
        }
        Ok(disk.clone())
    }

    fn connection(&self) -> Option<String> {
        self.conn.lock().unwrap().map(str::to_string)
    }
}

/// A formatted volume with a 4 MiB virtual disk on 512-byte sectors.
fn volume(mem: MemStorage) -> Arc<MemStorage> {
    let p =
        ImageParams { image_uuid: Uuid::from_random([7; 16]), virtual_size: None, label: "v".into(), discard: false };
    format_image(&mem, &p).unwrap();
    Arc::new(mem)
}

fn plain() -> MemStorage {
    MemStorage::new(DATA + 4 * MIB, 512)
}

/// An engine over `nas` with a new cache; `log_mib` 0 is write-through.
fn try_open(nas: &Arc<Nas>, log_mib: u64, opts: Options) -> io::Result<Arc<Engine>> {
    let ssd = Arc::new(MemStorage::new(8 * MIB, 4096));
    create_cache_with_log(&*ssd, Uuid::from_random([9; 16]), log_mib * MIB).unwrap();
    Engine::open_device(nas.clone(), ssd, opts).map(|(e, _)| Arc::new(e))
}

fn attach(log_mib: u64, opts: Options) -> (Arc<Engine>, Arc<Nas>, Arc<Disk>) {
    let disk = Disk::new(volume(plain()));
    let nas = Nas::new(&disk);
    let e = try_open(&nas, log_mib, opts).unwrap();
    (e, nas, disk)
}

fn read(e: &Engine, off: u64) -> io::Result<Vec<u8>> {
    let mut b = vec![0xEE; 4096];
    e.read(off, &mut b).map(|()| b)
}

/// What the volume itself holds at an offset of the virtual disk.
fn stored(disk: &Disk, off: u64) -> Vec<u8> {
    let mut b = vec![0xEE; 4096];
    disk.mem.read_at(DATA + off, &mut b).unwrap();
    b
}

fn header(mem: &MemStorage) -> ImageHeader {
    match read_image(mem).unwrap() {
        ImageState::Formatted { header, .. } => header,
        ImageState::Blank => panic!("the volume is blank"),
    }
}

/// Puts `h` in both copies of the volume header.
fn put_header(mem: &MemStorage, h: &ImageHeader) {
    for off in IMAGE_HEADER_OFFSETS {
        mem.write_at(off, &h.encode()).unwrap();
    }
}

pub fn scenarios() -> Vec<(&'static str, fn() -> String)> {
    vec![
        ("error_with_an_empty_message", error_with_an_empty_message),
        ("empty_requests_while_the_nas_is_away", empty_requests_while_the_nas_is_away),
        ("cached_data_is_read_while_the_nas_is_away", cached_data_is_read_while_the_nas_is_away),
        ("partial_sector_write_while_the_nas_is_away", partial_sector_write_while_the_nas_is_away),
        ("both_header_copies_damaged", both_header_copies_damaged),
        ("older_header_copy_damaged", older_header_copy_damaged),
        ("newer_header_copy_damaged", newer_header_copy_damaged),
        ("header_of_an_unknown_version", header_of_an_unknown_version),
        ("close_while_the_nas_is_away_write_through", close_while_the_nas_is_away_write_through),
        ("close_while_the_nas_is_away_write_back", close_while_the_nas_is_away_write_back),
        ("steps_of_writeback_through_an_outage", steps_of_writeback_through_an_outage),
        ("connection_changed_under_writeback", connection_changed_under_writeback),
        ("fenced_write_back_volume", fenced_write_back_volume),
        ("disk_gone_while_attaching", disk_gone_while_attaching),
        ("deadline_of_one_second", deadline_of_one_second),
        ("deadline_of_1250_ms", deadline_of_1250_ms),
        ("deadline_of_1960_ms", deadline_of_1960_ms),
    ]
}

/// Requests run on the caller's thread (no deadlines), and a request that
/// finds the link down always probes.
fn inline() -> Options {
    Options { nas_wait: Duration::ZERO, nas_probe_interval: Duration::ZERO, ..Options::default() }
}

/// `s` with every measured time in it ("after 0.0 s", "for 0.0 s") written
/// as "T s".
fn no_times(s: &str) -> String {
    let w: Vec<&str> = s.split(' ').collect();
    let is_time = |i: usize| {
        i > 0 && ["after", "for"].contains(&w[i - 1]) && w[i].contains('.') && w[i].parse::<f64>().is_ok()
    };
    (0..w.len()).map(|i| if is_time(i) { "T" } else { w[i] }).collect::<Vec<_>>().join(" ")
}

static WARNINGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn note_warning(s: &str) {
    WARNINGS.lock().unwrap().push(no_times(s));
}

/// What a case shows: a line for each request, the warnings it gave, and
/// the link's state after it.
struct Shown(String);

impl Shown {
    fn new() -> Shown {
        set_warning_sink(note_warning);
        Shown(String::new())
    }

    fn line(&mut self, s: &str) {
        self.0.push_str(s);
        self.0.push('\n');
    }

    fn step<T: std::fmt::Debug>(&mut self, what: &str, e: &Engine, r: io::Result<T>) {
        match r {
            Ok(v) => self.line(&format!("{what}: {v:?}")),
            Err(err) => {
                let text = no_times(&err.to_string());
                self.line(&format!("{what}: {:?} {:?}: {text}", err.kind(), fault_of(&err)));
            }
        }
        for w in std::mem::take(&mut *WARNINGS.lock().unwrap()) {
            self.line(&format!("  warning: {w}"));
        }
        let s = e.link_status();
        self.line(&format!(
            "  {:?}, outages {}, abandoned {}, timeouts {}, reason {:?}",
            s.state,
            s.outages,
            s.abandoned,
            s.timeouts,
            no_times(&s.reason)
        ));
    }
}

/// The first byte of a block read through the engine.
fn first(e: &Engine, off: u64) -> io::Result<u8> {
    read(e, off).map(|b| b[0])
}

fn away(disk: &Disk) {
    disk.fail(("rwft", 0, END), "the disk was removed");
}

fn error_with_an_empty_message() -> String {
    let (e, _, disk) = attach(0, inline());
    let mut out = Shown::new();
    disk.fail_once("");
    out.step("read", &e, first(&e, 0));
    out.step("read again", &e, first(&e, 0));
    out.0
}

fn empty_requests_while_the_nas_is_away() -> String {
    let (e, _, disk) = attach(0, inline());
    let mut out = Shown::new();
    away(&disk);
    out.step("read", &e, first(&e, 0));
    out.step("empty read", &e, e.read(0, &mut []));
    out.step("empty write", &e, e.write(0, &[], false));
    out.step("empty write, made durable", &e, e.write(0, &[], true));
    out.step("empty unmap", &e, e.unmap(0, 0));
    out.step("empty prefetch", &e, e.prefetch(0, 0));
    out.0
}

fn cached_data_is_read_while_the_nas_is_away() -> String {
    let (e, _, disk) = attach(0, inline());
    let mut out = Shown::new();
    e.write(0, &[7; 4096], false).unwrap();
    out.step("read", &e, first(&e, 0));
    away(&disk);
    out.step("read what is cached", &e, first(&e, 0));
    out.step("read what is not", &e, first(&e, UNIT));
    out.step("read what is cached", &e, first(&e, 0));
    disk.work();
    out.step("read what was not", &e, first(&e, UNIT));
    out.0
}

fn partial_sector_write_while_the_nas_is_away() -> String {
    let disk = Disk::new(volume(MemStorage::new(DATA + 4 * MIB, 4096)));
    let e = try_open(&Nas::new(&disk), 0, inline()).unwrap();
    let mut out = Shown::new();
    away(&disk);
    out.step("write 512 bytes", &e, e.write(512, &[1; 512], false));
    disk.work();
    out.step("write 512 bytes", &e, e.write(512, &[2; 512], false));
    let b = stored(&disk, 0);
    out.line(&format!("stored: {} {} {}", b[511], b[512], b[1024]));
    out.0
}

/// Damages the copies of the volume header given, then makes a write fail
/// so that a probe reads them.
fn damaged_header(copies: &[usize], version: Option<u32>) -> String {
    let (e, _, disk) = attach(0, inline());
    let mut out = Shown::new();
    let ours = header(&disk.mem);
    for &c in copies {
        let mut h = ours.clone();
        h.version = version.unwrap_or(h.version);
        let mut b = h.encode();
        if version.is_none() {
            b[200] ^= 1;
        }
        disk.mem.write_at(IMAGE_HEADER_OFFSETS[c], &b).unwrap();
    }
    disk.fail_once("connection reset");
    out.step("write", &e, e.write(0, &[1; 4096], false));
    out.step("write again", &e, e.write(0, &[2; 4096], false));
    put_header(&disk.mem, &ours);
    out.step("write with the header repaired", &e, e.write(0, &[3; 4096], false));
    out.line(&format!("stored: {}", stored(&disk, 0)[0]));
    out.0
}

fn both_header_copies_damaged() -> String {
    damaged_header(&[0, 1], None)
}

fn older_header_copy_damaged() -> String {
    damaged_header(&[0], None)
}

fn newer_header_copy_damaged() -> String {
    damaged_header(&[1], None)
}

fn header_of_an_unknown_version() -> String {
    damaged_header(&[0, 1], Some(99))
}

fn close_while_the_nas_is_away_write_through() -> String {
    let (e, _, disk) = attach(0, inline());
    let mut out = Shown::new();
    away(&disk);
    out.step("close", &e, e.close());
    out.step("close again", &e, e.close());
    out.step("read after close", &e, first(&e, 0));
    out.0
}

fn close_while_the_nas_is_away_write_back() -> String {
    let (e, _, disk) = attach(2, inline());
    let mut out = Shown::new();
    out.step("write", &e, e.write(0, &[1; 4096], true));
    out.step("one step of writeback", &e, e.writeback_step());
    away(&disk);
    out.step("close", &e, e.close());
    out.step("close again", &e, e.close());
    out.line(&format!("stored: {}", stored(&disk, 0)[0]));
    out.0
}

fn steps_of_writeback_through_an_outage() -> String {
    let (e, nas, disk) = attach(2, inline());
    let mut out = Shown::new();
    out.step("write", &e, e.write(0, &[1; 4096], true));
    away(&disk);
    nas.then(Err("no such disk"));
    // The pause before a retry is a time, so only `drain`, which does not
    // pause, is used from here on.
    out.step("drain", &e, e.drain());
    out.step("drain again", &e, e.drain());
    out.step("read what is logged", &e, first(&e, 0));
    disk.work();
    out.step("drain with the NAS back", &e, e.drain());
    out.step("drain with nothing left", &e, e.drain());
    out.line(&format!("stored: {}, opens {}", stored(&disk, 0)[0], nas.opens()));
    out.0
}

fn connection_changed_under_writeback() -> String {
    let disk = Disk::new(volume(plain()));
    let nas = Nas::new(&disk);
    nas.connect(Some("session 1"));
    let e = try_open(&nas, 2, inline()).unwrap();
    let mut out = Shown::new();
    for conn in [Some("session 2"), None, Some("session 2")] {
        nas.connect(conn);
        out.step("write", &e, e.write(0, &[1; 4096], true));
        out.step("drain", &e, e.drain().map_err(|err| io::Error::new(err.kind(), err.to_string())));
        out.step("drain again", &e, e.drain());
    }
    out.0
}

fn fenced_write_back_volume() -> String {
    let names = Names { place: "disk", noun: "disk partition" };
    let (e, _, disk) = attach(2, Options { names, ..inline() });
    let mut out = Shown::new();
    let mut h = header(&disk.mem);
    h.image_uuid = Uuid::from_random([5; 16]);
    put_header(&disk.mem, &h);
    out.step("write", &e, e.write(0, &[1; 4096], true));
    out.step("drain", &e, e.drain());
    out.step("drain again", &e, e.drain());
    out.step("read what is logged", &e, first(&e, 0));
    out.step("read what is not", &e, first(&e, UNIT));
    out.step("prefetch", &e, e.prefetch(UNIT, 4096));
    out.step("unmap", &e, e.unmap(0, 4096));
    out.step("read what was unmapped", &e, first(&e, 0));
    out.step("close", &e, e.close());
    out.0
}

fn disk_gone_while_attaching() -> String {
    let mut out = String::new();
    for kind in ["r", "w", "f"] {
        let disk = Disk::new(volume(plain()));
        let nas = Nas::new(&disk);
        disk.fail((kind, 0, END), "the disk was removed");
        match try_open(&nas, 0, inline()) {
            Ok(_) => out.push_str("attached"),
            Err(e) => out.push_str(&format!("{kind}: {:?} {:?}: {e}", e.kind(), fault_of(&e))),
        }
        out.push_str(&format!(", opens {}\n", nas.opens()));
    }
    out
}

/// A read that gets no answer under a deadline of `ms`.
fn unanswered(ms: u64) -> String {
    let names = Names { place: "NBD server", noun: "NBD export" };
    let nas_wait = Duration::from_millis(ms);
    let (e, _, disk) = attach(0, Options { nas_wait, names, ..inline() });
    let mut out = Shown::new();
    disk.hold(("r", DATA, END));
    out.step("read", &e, first(&e, 0));
    out.0
}

fn deadline_of_one_second() -> String {
    unanswered(1000)
}

fn deadline_of_1250_ms() -> String {
    unanswered(1250)
}

fn deadline_of_1960_ms() -> String {
    unanswered(1960)
}
