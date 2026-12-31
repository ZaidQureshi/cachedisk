//! How long requests wait for a NAS that does not answer, what they leave
//! behind, and how the engine's own thread watches the connection.

use cachedisk_engine::format::{read_image, ImageHeader, ImageState, IMAGE_DATA_OFFSET, IMAGE_HEADER_OFFSETS};
use cachedisk_engine::{
    create_cache_with_log, fault_of, format_image, set_warning_sink, Engine, Fault, ImageParams, LinkState, MemStorage,
    Names, NasDevice, Options, Storage, Uuid,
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

    fn hold(&self, which: Which) {
        *self.hold.lock().unwrap() = Some(which);
    }

    fn release(&self) {
        *self.hold.lock().unwrap() = None;
        self.released.notify_all();
    }

    fn arrived(&self) -> Vec<(char, u64)> {
        self.arrived.lock().unwrap().clone()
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

    fn hold_open(&self, on: bool) {
        *self.hold_open.lock().unwrap() = on;
        self.released.notify_all();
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

pub fn tests() -> Vec<(&'static str, fn())> {
    vec![
        ("a_slow_answer_within_the_deadline_is_no_outage", a_slow_answer_within_the_deadline_is_no_outage),
        ("a_request_without_an_answer_fails_at_its_deadline", a_request_without_an_answer_fails_at_its_deadline),
        ("requests_that_fail_together_are_one_outage", requests_that_fail_together_are_one_outage),
        ("nothing_is_sent_past_an_abandoned_write", nothing_is_sent_past_an_abandoned_write),
        ("a_request_waits_until_the_nas_is_back", a_request_waits_until_the_nas_is_back),
        ("a_request_gives_up_when_the_nas_stays_away", a_request_gives_up_when_the_nas_stays_away),
        ("a_probe_without_an_answer_keeps_the_handle", a_probe_without_an_answer_keeps_the_handle),
        ("an_open_that_hangs_ends_at_the_deadline", an_open_that_hangs_ends_at_the_deadline),
        ("attaching_to_a_nas_that_does_not_answer_fails", attaching_to_a_nas_that_does_not_answer_fails),
        ("a_flush_may_take_a_third_longer_than_other_requests", a_flush_may_take_a_third_longer_than_other_requests),
        ("writeback_has_a_deadline_of_its_own", writeback_has_a_deadline_of_its_own),
        ("a_started_engine_finds_the_nas_again_by_itself", a_started_engine_finds_the_nas_again_by_itself),
        ("a_started_engine_notices_a_volume_changed_under_it", a_started_engine_notices_a_volume_changed_under_it),
        ("a_started_engine_warns_of_a_new_connection", a_started_engine_warns_of_a_new_connection),
    ]
}

/// A deadline short enough to run out in a test.
const SHORT: Duration = Duration::from_millis(500);
/// One that no request here should reach.
const LONG: Duration = Duration::from_secs(20);

fn timed(wait: Duration) -> Options {
    Options {
        nas_wait: wait,
        nas_writeback_wait: wait,
        nas_probe_interval: Duration::from_millis(5),
        nas_check_interval: Duration::from_millis(20),
        ..Options::default()
    }
}

fn failed<T>(r: io::Result<T>, fault: Fault, msg: &str) {
    let e = r.err().expect("the request must fail");
    assert_eq!((fault_of(&e), e.to_string().as_str()), (Some(fault), msg));
}

/// Waits a bounded time for something another thread does.
fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..4000 {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out waiting for {what}");
}

fn wait_for_abandoned(e: &Engine) {
    wait_for("the abandoned requests", || e.link_status().abandoned == 0);
}

/// Runs `f`, and lets the held requests go if it takes far longer than
/// `SHORT`: a request that waited past its deadline then succeeds.
fn before_release<T>(disk: &Disk, f: impl FnOnce() -> T) -> T {
    let (done, wait) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|s| {
        s.spawn(move || {
            if wait.recv_timeout(Duration::from_secs(6)).is_err() {
                disk.release();
            }
        });
        let r = f();
        done.send(()).unwrap();
        r
    })
}

static WARNINGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn note_warning(s: &str) {
    WARNINGS.lock().unwrap().push(s.to_string());
}

fn a_slow_answer_within_the_deadline_is_no_outage() {
    let (e, _, disk) = attach(0, timed(LONG));
    disk.mem.write_at(DATA, &[4; 4096]).unwrap();
    disk.mem.set_delay(Duration::from_millis(50));
    assert_eq!(read(&e, 0).unwrap(), vec![4; 4096]);
    e.write(UNIT, &[5; 4096], true).unwrap();
    assert_eq!(stored(&disk, UNIT), vec![5; 4096]);
    let s = e.link_status();
    assert_eq!((s.state, s.outages, s.abandoned, s.timeouts), (LinkState::Up, 0, 0, 0));
}

fn a_request_without_an_answer_fails_at_its_deadline() {
    let (e, nas, disk) = attach(0, Options { nas_writeback_wait: LONG, ..timed(SHORT) });
    disk.hold(("r", DATA, END));
    failed(before_release(&disk, || read(&e, 0)), Fault::NasWaiting, "the NAS did not answer within 0.5 s");
    let s = e.link_status();
    assert_eq!((s.state, s.outages, s.abandoned, s.timeouts), (LinkState::Down, 1, 1, 1));
    assert_eq!(s.reason, "the NAS did not answer within 0.5 s");
    // An abandoned read does no harm: others go on while it is stuck.
    e.write(UNIT, &[2; 4096], false).unwrap();
    let s = e.link_status();
    assert_eq!((s.state, s.outages, s.abandoned, s.timeouts), (LinkState::Up, 1, 1, 1));
    disk.release();
    wait_for_abandoned(&e);
    assert_eq!(read(&e, 0).unwrap(), vec![0; 4096]);
    let s = e.link_status();
    assert_eq!((s.state, s.outages, s.timeouts, nas.opens()), (LinkState::Up, 1, 1, 1));
}

fn requests_that_fail_together_are_one_outage() {
    let (e, _, disk) = attach(0, timed(Duration::from_secs(1)));
    disk.hold(("r", DATA, END));
    std::thread::scope(|s| {
        for i in 0..3 {
            let e = &e;
            s.spawn(move || {
                failed(read(e, i * UNIT), Fault::NasWaiting, "the NAS did not answer within 1.0 s");
            });
        }
    });
    let s = e.link_status();
    assert_eq!((s.state, s.outages, s.abandoned, s.timeouts), (LinkState::Down, 1, 3, 3));
    disk.release();
    wait_for_abandoned(&e);
    assert_eq!(read(&e, 0).unwrap(), vec![0; 4096]);
    assert_eq!((e.link_status().state, e.link_status().outages), (LinkState::Up, 1));
}

fn nothing_is_sent_past_an_abandoned_write() {
    let (e, _, disk) = attach(0, timed(SHORT));
    disk.hold(("w", DATA, END));
    failed(e.write(0, &[1; 4096], false), Fault::NasWaiting, "the NAS did not answer within 0.5 s");
    let before = disk.arrived();
    assert_eq!(before.last(), Some(&('w', DATA)));
    let msg = "the NAS is not reachable: the NAS did not answer within 0.5 s";
    failed(e.write(0, &[2; 4096], false), Fault::NasWaiting, msg);
    failed(read(&e, UNIT), Fault::NasWaiting, msg);
    assert_eq!(disk.arrived(), before, "no request, and no probe, passes the stuck write");
    assert_eq!((e.link_status().state, e.link_status().abandoned), (LinkState::Down, 1));
    disk.release();
    wait_for_abandoned(&e);
    assert_eq!(stored(&disk, 0), vec![1; 4096], "the abandoned write landed late");
    e.write(0, &[3; 4096], false).unwrap();
    assert_eq!(stored(&disk, 0), vec![3; 4096]);
    let writes = disk.arrived().iter().filter(|&&a| a == ('w', DATA)).count();
    assert_eq!((writes, e.link_status().state), (2, LinkState::Up));
}

fn a_request_waits_until_the_nas_is_back() {
    let (e, nas, old) = attach(0, timed(LONG));
    old.mem.write_at(DATA, &[6; 4096]).unwrap();
    old.fail(("rwft", 0, END), "the disk was removed");
    for _ in 0..3 {
        nas.then(Err("no such disk"));
    }
    nas.then(Ok(Disk::new(old.mem.clone())));
    // One read outlasts three probes that find no disk.
    assert_eq!(read(&e, 0).unwrap(), vec![6; 4096]);
    let s = e.link_status();
    assert_eq!((s.state, s.outages, s.timeouts, nas.opens()), (LinkState::Up, 1, 0, 5));
}

fn a_request_gives_up_when_the_nas_stays_away() {
    let (e, nas, disk) = attach(0, timed(SHORT));
    disk.fail(("rwft", 0, END), "the disk was removed");
    let msg = "the NAS is not reachable: cannot read the volume header: the disk was removed";
    failed(read(&e, 0), Fault::NasWaiting, msg);
    assert!(nas.opens() > 2, "it kept looking for the disk until its deadline");
    failed(e.flush(), Fault::NasWaiting, msg);
    assert_eq!((e.link_status().state, e.link_status().outages), (LinkState::Down, 1));
    disk.work();
    e.flush().unwrap();
    assert_eq!((e.link_status().state, e.link_status().outages), (LinkState::Up, 1));
}

fn a_probe_without_an_answer_keeps_the_handle() {
    let (e, nas, disk) = attach(0, timed(SHORT));
    disk.hold(("r", 0, END));
    failed(read(&e, 0), Fault::NasWaiting, "the NAS did not answer within 0.5 s");
    let why = "the NAS did not answer a read of the volume header";
    failed(e.write(0, &[1; 512], false), Fault::NasWaiting, &format!("the NAS is not reachable: {why}"));
    let s = e.link_status();
    assert_eq!((s.state, s.reason.as_str(), s.timeouts), (LinkState::Down, why, 2));
    disk.release();
    wait_for_abandoned(&e);
    e.write(0, &[1; 512], false).unwrap();
    assert_eq!((e.link_status().state, nas.opens()), (LinkState::Up, 1));
}

fn an_open_that_hangs_ends_at_the_deadline() {
    let (e, nas, disk) = attach(0, timed(SHORT));
    disk.fail(("rwft", 0, END), "the disk was removed");
    nas.hold_open(true);
    let why = "opening the NAS volume again did not finish in time";
    failed(read(&e, 0), Fault::NasWaiting, &format!("the NAS is not reachable: {why}"));
    assert_eq!((e.link_status().state, e.link_status().reason.as_str()), (LinkState::Down, why));
    disk.work();
    nas.hold_open(false);
    assert_eq!(read(&e, 0).unwrap(), vec![0; 4096]);
    assert_eq!(e.link_status().state, LinkState::Up);
}

fn attaching_to_a_nas_that_does_not_answer_fails() {
    let cases = [
        ("r", "the disk did not answer when its volume header was read"),
        ("w", "the disk did not answer within 0.5 s"),
        ("f", "the disk did not answer within 0.5 s"),
    ];
    for (kind, msg) in cases {
        let disk = Disk::new(volume(plain()));
        disk.hold((kind, 0, END));
        let names = Names { place: "disk", noun: "disk partition" };
        failed(try_open(&Nas::new(&disk), 0, Options { names, ..timed(SHORT) }), Fault::NasWaiting, msg);
        disk.release();
        try_open(&Nas::new(&disk), 0, timed(LONG)).unwrap();
    }
}

fn a_flush_may_take_a_third_longer_than_other_requests() {
    let wait = Duration::from_millis(4500);
    let (e, _, disk) = attach(0, timed(wait));
    disk.hold(("rf", 0, END));
    std::thread::scope(|s| {
        let flush = s.spawn(|| e.flush());
        let late = s.spawn(|| read(&e, 0));
        // Past the deadline of the read (4.5 s), before the flush's (6 s).
        std::thread::sleep(Duration::from_millis(5250));
        disk.release();
        failed(late.join().unwrap(), Fault::NasWaiting, "the NAS did not answer within 4.5 s");
        flush.join().unwrap().unwrap();
    });
    assert_eq!(e.link_status().timeouts, 1);
}

fn writeback_has_a_deadline_of_its_own() {
    let (e, _, disk) = attach(2, Options { nas_writeback_wait: SHORT, ..timed(LONG) });
    e.write(0, &[9; 4096], false).unwrap();
    disk.hold(("w", DATA, END));
    failed(before_release(&disk, || e.drain()), Fault::NasWaiting, "the NAS did not answer within 0.5 s");
    assert_eq!((e.link_status().state, e.link_status().abandoned), (LinkState::Down, 1));
    // Writes and reads of logged data do not need the NAS.
    e.write(UNIT, &[8; 4096], true).unwrap();
    assert_eq!(read(&e, 0).unwrap(), vec![9; 4096]);
    assert_eq!(read(&e, UNIT).unwrap(), vec![8; 4096]);
    disk.release();
    wait_for_abandoned(&e);
    e.drain().unwrap();
    assert_eq!((stored(&disk, 0), stored(&disk, UNIT)), (vec![9; 4096], vec![8; 4096]));
    assert_eq!((e.link_status().state, e.link_status().outages), (LinkState::Up, 1));
}

fn a_started_engine_finds_the_nas_again_by_itself() {
    // Requests fail at once and never probe: only the engine's own thread
    // can bring the link up.
    let (e, nas, old) = attach(0, Options { nas_fail_fast: Duration::ZERO, ..timed(LONG) });
    old.fail(("rwft", 0, END), "the disk was removed");
    nas.then(Err("no such disk"));
    nas.then(Ok(Disk::new(old.mem.clone())));
    assert_eq!(fault_of(&read(&e, 0).unwrap_err()), Some(Fault::NasDown));
    assert_eq!((e.link_status().state, nas.opens()), (LinkState::Down, 1));
    e.start().unwrap();
    wait_for("the link", || e.link_status().state == LinkState::Up);
    assert_eq!((nas.opens(), e.link_status().outages), (3, 1));
    e.write(0, &[1; 4096], false).unwrap();
    e.close().unwrap();
    assert_eq!(stored(&old, 0), vec![1; 4096]);
}

fn a_started_engine_notices_a_volume_changed_under_it() {
    let (e, _, disk) = attach(0, timed(LONG));
    let mut h = header(&disk.mem);
    h.generation = 1;
    put_header(&disk.mem, &h);
    e.start().unwrap();
    wait_for("the header check", || e.link_status().state != LinkState::Up);
    let s = e.link_status();
    let why = "the volume went back in time: its generation is 1, but this cache attached generation 2 (was the zvol \
               rolled back to a snapshot, or restored?)";
    assert_eq!((s.state, s.reason.as_str(), s.outages), (LinkState::Fenced, why, 0));
    failed(e.write(0, &[1; 4096], false), Fault::NasDown, &format!("the NAS volume is not used: {why}"));
    assert_eq!(stored(&disk, 0), vec![0; 4096]);
}

fn a_started_engine_warns_of_a_new_connection() {
    set_warning_sink(note_warning);
    for log_mib in [2, 0] {
        let disk = Disk::new(volume(plain()));
        let nas = Nas::new(&disk);
        nas.connect(Some("a"));
        let e = try_open(&nas, log_mib, timed(LONG)).unwrap();
        nas.connect(Some("b"));
        let checks = e.link_status().connection_checks;
        e.start().unwrap();
        wait_for("connection checks", || e.link_status().connection_checks >= checks + 3);
        assert_eq!((e.link_status().state, e.link_status().outages), (LinkState::Up, 0));
        e.close().unwrap();
        let warned = std::mem::take(&mut *WARNINGS.lock().unwrap());
        let made_again = "the NAS connection was made again (a -> b): writes the NAS had not yet flushed may be lost \
                          if the NAS restarted";
        // Write-back notices it when it verifies what it sent. Said once.
        let expected = if log_mib == 0 { vec![made_again.to_string()] } else { Vec::new() };
        assert_eq!(warned, expected);
    }
}
