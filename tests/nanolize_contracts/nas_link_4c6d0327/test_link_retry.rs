//! How requests fail, are tried again and are refused when the NAS goes away
//! or comes back changed. NAS requests run on the caller's thread here
//! (`nas_wait` zero), so nothing depends on timing.

use cachedisk_engine::format::{read_image, ImageHeader, ImageState, IMAGE_DATA_OFFSET, IMAGE_HEADER_OFFSETS};
use cachedisk_engine::{
    create_cache_with_log, fault_error, fault_of, format_image, set_warning_sink, Engine, Fault, FixedNas, ImageParams,
    LinkState, MemStorage, Names, NasDevice, Options, Step, Storage, Uuid,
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
        ("fault_errors_carry_their_fault", fault_errors_carry_their_fault),
        ("a_fixed_nas_always_opens_the_same_storage", a_fixed_nas_always_opens_the_same_storage),
        ("a_bad_block_fails_only_its_own_request", a_bad_block_fails_only_its_own_request),
        ("a_dead_handle_is_replaced_and_the_request_retried", a_dead_handle_is_replaced_and_the_request_retried),
        ("a_request_is_tried_again_only_once", a_request_is_tried_again_only_once),
        ("a_failed_request_is_retried_on_a_new_connection", a_failed_request_is_retried_on_a_new_connection),
        ("a_connection_never_known_does_not_count_as_changed", a_connection_never_known_does_not_count_as_changed),
        ("the_nas_is_probed_at_most_once_per_interval", the_nas_is_probed_at_most_once_per_interval),
        ("an_unreachable_nas_is_used_again_after_a_probe", an_unreachable_nas_is_used_again_after_a_probe),
        ("requests_fail_at_once_after_a_long_outage", requests_fail_at_once_after_a_long_outage),
        ("trims_and_prefetch_leave_the_link_as_it_is", trims_and_prefetch_leave_the_link_as_it_is),
        ("another_volume_or_another_cache_fences_the_link", another_volume_or_another_cache_fences_the_link),
        ("a_volume_rolled_back_or_changed_fences_the_link", a_volume_rolled_back_or_changed_fences_the_link),
        ("a_disk_of_another_shape_fences_the_link", a_disk_of_another_shape_fences_the_link),
        ("outages_are_reported_as_they_happen", outages_are_reported_as_they_happen),
        ("writeback_sends_again_what_an_outage_lost", writeback_sends_again_what_an_outage_lost),
        ("writeback_goes_on_after_a_failed_header_write", writeback_goes_on_after_a_failed_header_write),
        ("a_fenced_volume_keeps_new_writes_in_the_log", a_fenced_volume_keeps_new_writes_in_the_log),
    ]
}

/// Requests run on the caller's thread (no deadlines), and a request that
/// finds the link down always probes.
fn inline() -> Options {
    Options { nas_wait: Duration::ZERO, nas_probe_interval: Duration::ZERO, ..Options::default() }
}

const HOUR: Duration = Duration::from_secs(3600);

/// Checks that a request failed with `fault` and says `msg`.
fn failed<T>(r: io::Result<T>, fault: Fault, msg: &str) {
    let e = r.err().expect("the request must fail");
    assert_eq!((fault_of(&e), e.to_string().as_str()), (Some(fault), msg));
}

/// Checks that a request failed with an error of the disk's own.
fn own_error<T>(r: io::Result<T>, kind: io::ErrorKind, msg: &str) {
    let e = r.err().expect("the request must fail");
    assert_eq!((fault_of(&e), e.kind(), e.to_string().as_str()), (None, kind, msg));
}

fn state(e: &Engine) -> (LinkState, u64) {
    let s = e.link_status();
    (s.state, s.outages)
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

/// The engine's warnings since the last call.
fn warnings() -> Vec<String> {
    std::mem::take(&mut *WARNINGS.lock().unwrap())
}

fn fault_errors_carry_their_fault() {
    let all = [
        (Fault::NasWaiting, io::ErrorKind::TimedOut),
        (Fault::NasDown, io::ErrorKind::NotConnected),
        (Fault::CacheDevice, io::ErrorKind::Other),
    ];
    for (fault, kind) in all {
        for msg in ["", "no answer: \u{e9}"] {
            let e = fault_error(fault, msg);
            assert_eq!((fault_of(&e), e.kind(), e.to_string()), (Some(fault), kind, msg.to_string()));
        }
        // An error of the same kind that a device returned carries none.
        assert_eq!(fault_of(&io::Error::from(kind)), None);
        assert_eq!(fault_of(&io::Error::new(kind, "no answer")), None);
    }
}

fn a_fixed_nas_always_opens_the_same_storage() {
    let mem = Arc::new(MemStorage::new(MIB, 512));
    let nas = FixedNas(mem.clone());
    let (a, b) = (nas.open().unwrap(), nas.open().unwrap());
    a.write_at(512, &[3; 512]).unwrap();
    let mut got = [0u8; 512];
    b.read_at(512, &mut got).unwrap();
    assert_eq!(got, [3; 512]);
    mem.read_at(512, &mut got).unwrap();
    assert_eq!(got, [3; 512]);
    assert_eq!((b.size(), b.sector_size()), (MIB, 512));
    assert_eq!(nas.connection(), None);
}

fn a_bad_block_fails_only_its_own_request() {
    let (e, nas, disk) = attach(0, inline());
    assert_eq!(state(&e), (LinkState::Up, 0));
    assert_eq!(e.link_status().reason, "");
    disk.fail(("rw", DATA, DATA + UNIT), "bad block");
    own_error(read(&e, 0), io::ErrorKind::InvalidData, "bad block");
    // A probe found the volume as it was: the link is up, on the same disk.
    assert_eq!(state(&e), (LinkState::Up, 1));
    assert_eq!(e.link_status().reason, "a NAS request failed: bad block");
    own_error(e.write(0, &[1; 4096], false), io::ErrorKind::InvalidData, "bad block");
    assert_eq!(state(&e), (LinkState::Up, 2));
    e.write(UNIT, &[2; 4096], false).unwrap();
    assert_eq!(read(&e, UNIT).unwrap(), vec![2; 4096]);
    assert_eq!((state(&e), nas.opens()), ((LinkState::Up, 2), 1));
    let s = e.link_status();
    assert_eq!((s.abandoned, s.timeouts), (0, 0));
}

fn a_dead_handle_is_replaced_and_the_request_retried() {
    let (e, nas, old) = attach(0, inline());
    old.mem.write_at(DATA, &[5; 4096]).unwrap();
    let new = Disk::new(old.mem.clone());
    nas.then(Ok(new.clone()));
    old.fail(("rwft", 0, END), "the disk was removed");
    assert_eq!(read(&e, 0).unwrap(), vec![5; 4096]);
    assert_eq!((state(&e), nas.opens()), ((LinkState::Up, 1), 2));
    // Later requests go to the new handle alone.
    let before = old.arrived();
    e.write(UNIT, &[6; 4096], true).unwrap();
    assert_eq!(old.arrived(), before);
    assert_eq!(stored(&new, UNIT), vec![6; 4096]);
    // A write and a flush are tried again too.
    for fua in [false, true] {
        let next = Disk::new(old.mem.clone());
        nas.disk.lock().unwrap().fail(("rwft", 0, END), "removed again");
        nas.then(Ok(next.clone()));
        if fua {
            e.flush().unwrap();
            assert!(next.arrived().contains(&('f', 0)));
        } else {
            e.write(2 * UNIT, &[7; 4096], false).unwrap();
            assert_eq!(stored(&next, 2 * UNIT), vec![7; 4096]);
        }
    }
    assert_eq!((state(&e), nas.opens()), ((LinkState::Up, 3), 4));
}

fn a_request_is_tried_again_only_once() {
    let (e, nas, old) = attach(0, inline());
    let new = Disk::new(old.mem.clone());
    nas.then(Ok(new.clone()));
    old.fail(("rwft", 0, END), "the disk was removed");
    new.fail(("r", DATA, DATA + UNIT), "bad block");
    own_error(read(&e, 0), io::ErrorKind::InvalidData, "bad block");
    assert_eq!(new.arrived().iter().filter(|&&(k, off)| k == 'r' && off == DATA).count(), 1);
    assert_eq!(state(&e), (LinkState::Down, 2));
    assert_eq!(e.link_status().reason, "a NAS request failed: bad block");
    // The next request finds the new handle good.
    assert_eq!(read(&e, UNIT).unwrap(), vec![0; 4096]);
    assert_eq!((state(&e), nas.opens()), ((LinkState::Up, 2), 2));
}

fn a_failed_request_is_retried_on_a_new_connection() {
    let disk = Disk::new(volume(plain()));
    let nas = Nas::new(&disk);
    nas.connect(Some("session 1"));
    let e = try_open(&nas, 0, inline()).unwrap();
    // (the connection now, whether the request is tried again). One that
    // cannot be told counts as changed; the one seen last stays known.
    let steps = [
        (Some("session 1"), false),
        (Some("session 2"), true),
        (Some("session 2"), false),
        (None, true),
        (Some("session 2"), false),
        (Some("session 1"), true),
    ];
    for (i, (conn, again)) in steps.into_iter().enumerate() {
        nas.connect(conn);
        disk.fail_once("connection reset");
        let r = e.write(0, &[i as u8 + 1; 4096], false);
        if again {
            r.unwrap();
            assert_eq!(stored(&disk, 0), vec![i as u8 + 1; 4096], "step {i}");
        } else {
            own_error(r, io::ErrorKind::ConnectionReset, "connection reset");
            assert_ne!(stored(&disk, 0)[0], i as u8 + 1, "step {i}");
        }
        assert_eq!(state(&e), (LinkState::Up, i as u64 + 1));
    }
    assert_eq!(nas.opens(), 1);
}

fn a_connection_never_known_does_not_count_as_changed() {
    let (e, nas, disk) = attach(0, inline());
    // (now, tried again)
    for (conn, again) in [(None, false), (Some("session 1"), false), (Some("session 2"), true)] {
        nas.connect(conn);
        disk.fail_once("connection reset");
        assert_eq!(e.write(0, &[1; 512], false).is_ok(), again, "{conn:?}");
    }
    assert_eq!(state(&e), (LinkState::Up, 3));
}

fn the_nas_is_probed_at_most_once_per_interval() {
    let (e, nas, disk) = attach(0, Options { nas_probe_interval: HOUR, ..inline() });
    disk.fail(("rwft", 0, END), "the disk was removed");
    nas.then(Err("no such disk"));
    let msg = "the NAS is not reachable: cannot open the NAS volume again: no such disk";
    failed(read(&e, 0), Fault::NasWaiting, msg);
    assert_eq!((state(&e), nas.opens()), ((LinkState::Down, 1), 2));
    assert_eq!(e.link_status().reason, "cannot open the NAS volume again: no such disk");
    // The disk is back, but nothing looks for it before the next probe.
    disk.work();
    let before = disk.arrived();
    failed(read(&e, 0), Fault::NasWaiting, msg);
    failed(e.write(0, &[1; 4096], false), Fault::NasWaiting, msg);
    failed(e.flush(), Fault::NasWaiting, msg);
    assert_eq!((disk.arrived(), nas.opens()), (before, 2));
    assert_eq!(state(&e), (LinkState::Down, 1));
}

fn an_unreachable_nas_is_used_again_after_a_probe() {
    let (e, nas, disk) = attach(0, inline());
    disk.fail(("rwft", 0, END), "the disk was removed");
    nas.then(Err("no such disk"));
    failed(
        read(&e, 0),
        Fault::NasWaiting,
        "the NAS is not reachable: cannot open the NAS volume again: no such disk",
    );
    // Opened, but it does not answer yet.
    failed(
        read(&e, 0),
        Fault::NasWaiting,
        "the NAS is not reachable: cannot read the volume header: the disk was removed",
    );
    // A disk without a header is not the volume, and not a reason to fence.
    nas.then(Ok(Disk::new(Arc::new(plain()))));
    failed(
        read(&e, 0),
        Fault::NasWaiting,
        "the NAS is not reachable: cannot read the volume header: the volume header is blank",
    );
    assert_eq!((state(&e), nas.opens()), ((LinkState::Down, 1), 4));
    nas.then(Ok(Disk::new(disk.mem.clone())));
    assert_eq!(read(&e, 0).unwrap(), vec![0; 4096]);
    assert_eq!((state(&e), nas.opens()), ((LinkState::Up, 1), 5));
}

fn requests_fail_at_once_after_a_long_outage() {
    let (e, nas, disk) = attach(0, Options { nas_fail_fast: Duration::ZERO, ..inline() });
    disk.fail_once("connection reset");
    let away = |r: io::Result<()>| {
        let err = r.unwrap_err();
        assert_eq!(fault_of(&err), Some(Fault::NasDown));
        let msg = "the NAS has not answered for T s: a NAS request failed: connection reset";
        assert_eq!(no_times(&err.to_string()), msg);
    };
    away(read(&e, 0).map(|_| ()));
    // The NAS would answer by now, but these requests do not ask it.
    let before = disk.arrived();
    away(e.write(0, &[1; 512], false));
    away(e.flush());
    assert_eq!((disk.arrived(), nas.opens()), (before, 1));
    assert_eq!(state(&e), (LinkState::Down, 1));
}

fn trims_and_prefetch_leave_the_link_as_it_is() {
    let (e, nas, disk) = attach(0, inline());
    disk.fail(("rt", DATA, END), "bad block");
    e.unmap(0, 4096).unwrap();
    own_error(e.prefetch(0, 4096), io::ErrorKind::InvalidData, "bad block");
    assert_eq!((state(&e), e.stats().trim_errors), ((LinkState::Up, 0), 1));
    // With the link down they fail at once and leave the NAS alone.
    disk.fail(("rwft", 0, END), "the disk was removed");
    let msg = "the NAS is not reachable: cannot read the volume header: the disk was removed";
    failed(read(&e, 0), Fault::NasWaiting, msg);
    disk.work();
    let (before, opens) = (disk.arrived(), nas.opens());
    e.unmap(0, 4096).unwrap();
    failed(e.prefetch(0, 4096), Fault::NasWaiting, msg);
    assert_eq!((disk.arrived(), nas.opens()), (before, opens));
    assert_eq!((state(&e), e.stats().trim_errors), ((LinkState::Down, 1), 2));
    // A read brings the link up, and they work again.
    read(&e, UNIT).unwrap();
    e.unmap(0, 4096).unwrap();
    assert_eq!(e.prefetch(0, 4096).unwrap().fetched, UNIT);
    assert_eq!((state(&e), e.stats().trim_errors), ((LinkState::Up, 1), 2));
}

/// Fences an engine by changing the header under it, and checks what each
/// request says from then on.
fn check_fenced(opts: Options, change: impl Fn(&mut ImageHeader), noun: &str, why: &str) {
    let (e, _, disk) = attach(0, opts);
    let ours = header(&disk.mem);
    assert_eq!((ours.generation, ours.sequence), (2, 1));
    let mut h = ours.clone();
    change(&mut h);
    put_header(&disk.mem, &h);
    disk.fail_once("connection reset");
    let msg = format!("the {noun} is not used: {why}");
    failed(e.write(0, &[1; 4096], false), Fault::NasDown, &msg);
    assert_eq!((state(&e), e.link_status().reason), ((LinkState::Fenced, 1), why.to_string()));
    // It stays fenced, also when the volume is back as it was.
    put_header(&disk.mem, &ours);
    let before = disk.arrived();
    failed(read(&e, 0), Fault::NasDown, &msg);
    failed(e.write(0, &[1; 4096], false), Fault::NasDown, &msg);
    failed(e.flush(), Fault::NasDown, &msg);
    failed(e.prefetch(0, 4096), Fault::NasDown, &msg);
    failed(e.close(), Fault::NasDown, &msg);
    assert_eq!(disk.arrived(), before, "a fenced volume is left alone");
    assert_eq!(e.link_status().state, LinkState::Fenced);
    assert_eq!(stored(&disk, 0), vec![0; 4096]);
}

fn another_volume_or_another_cache_fences_the_link() {
    let other = Uuid::from_random([5; 16]);
    check_fenced(
        inline(),
        |h| h.image_uuid = other,
        "NAS volume",
        &format!("the NAS volume now holds another cachedisk volume ({other})"),
    );
    let names = Names { place: "disk", noun: "disk partition" };
    check_fenced(
        Options { names, ..inline() },
        |h| h.image_uuid = other,
        "disk partition",
        &format!("the disk partition now holds another cachedisk volume ({other})"),
    );
    check_fenced(
        inline(),
        |h| {
            h.generation = 3;
            h.cache_uuid = other;
        },
        "NAS volume",
        &format!("the volume was attached by cache {other} since (generation 3, this cache attached 2)"),
    );
    check_fenced(
        inline(),
        |h| h.cache_uuid = other,
        "NAS volume",
        &format!("the volume was attached by cache {other} since (generation 2, this cache attached 2)"),
    );
}

fn a_volume_rolled_back_or_changed_fences_the_link() {
    let back = "(was the zvol rolled back to a snapshot, or restored?)";
    check_fenced(
        inline(),
        |h| h.generation = 1,
        "NAS volume",
        &format!(
            "the volume went back in time: its generation is 1, but this cache attached generation 2 {back}"
        ),
    );
    check_fenced(
        inline(),
        |h| h.sequence = 0,
        "NAS volume",
        &format!("the volume went back in time: its header is write 0 of this attach, but write 1 was flushed {back}"),
    );
    check_fenced(
        inline(),
        |h| h.sequence = 2,
        "NAS volume",
        "the volume header was written by something else (write 2, this process wrote up to 1)",
    );
    check_fenced(
        inline(),
        |h| h.label = "w".into(),
        "NAS volume",
        "the volume header (write 1) was changed by something else",
    );
}

fn a_disk_of_another_shape_fences_the_link() {
    // The volume needs 5 MiB: its first MiB and the virtual disk.
    let disks =
        [(5 * MIB, 512, true), (6 * MIB, 512, true), (5 * MIB - 4096, 512, false), (5 * MIB, 4096, false)];
    for (size, sector, fits) in disks {
        let (e, nas, old) = attach(0, inline());
        let new = MemStorage::new(size, sector);
        put_header(&new, &header(&old.mem));
        let new = Disk::new(Arc::new(new));
        nas.then(Ok(new.clone()));
        old.fail(("rwft", 0, END), "the disk was removed");
        let r = e.write(0, &[1; 4096], false);
        if fits {
            r.unwrap();
            assert_eq!((state(&e), stored(&new, 0)), ((LinkState::Up, 1), vec![1; 4096]));
            continue;
        }
        let why = format!(
            "the NAS disk came back with {size} bytes of {sector}-byte sectors; the volume needs 5242880 bytes of \
             512-byte sectors"
        );
        failed(r, Fault::NasDown, &format!("the NAS volume is not used: {why}"));
        assert_eq!((state(&e), e.link_status().reason), ((LinkState::Fenced, 1), why));
        assert_eq!(stored(&new, 0), vec![0; 4096]);
    }
}

fn outages_are_reported_as_they_happen() {
    set_warning_sink(note_warning);
    let disk = Disk::new(volume(plain()));
    let nas = Nas::new(&disk);
    nas.connect(Some("a"));
    let names = Names { place: "NBD server", noun: "NBD export" };
    let e = try_open(&nas, 0, Options { names, ..inline() }).unwrap();
    assert_eq!(warnings(), Vec::<String>::new());
    // The request's own error.
    disk.fail_once("bad block");
    read(&e, 0).unwrap_err();
    assert_eq!(
        warnings(),
        ["NBD server link down: a NBD server request failed: bad block", "NBD server link up again after T s"]
    );
    // A new handle and a new connection.
    nas.connect(Some("b"));
    disk.fail(("rwft", 0, END), "gone");
    nas.then(Ok(Disk::new(disk.mem.clone())));
    read(&e, 0).unwrap();
    assert_eq!(
        warnings(),
        [
            "NBD server link down: a NBD server request failed: gone",
            "the NAS connection was made again (a -> b): writes the NAS had not yet flushed may be lost if the NAS \
             restarted",
            "NBD server link up again after T s (the NBD export was opened again)",
        ]
    );
    // Down is reported once, however many requests fail; so is a fence.
    let disk = nas.disk.lock().unwrap().clone();
    disk.fail(("rwft", 0, END), "gone");
    read(&e, UNIT).unwrap_err();
    read(&e, UNIT).unwrap_err();
    assert_eq!(warnings(), ["NBD server link down: a NBD server request failed: gone"]);
    let mut h = header(&disk.mem);
    h.generation = 9;
    put_header(&disk.mem, &h);
    disk.work();
    read(&e, UNIT).unwrap_err();
    read(&e, UNIT).unwrap_err();
    let by = Uuid::from_random([9; 16]);
    assert_eq!(
        warnings(),
        [format!(
            "the NAS volume is no longer used (fenced): the volume was attached by cache {by} since (generation 9, \
             this cache attached 2). Writes stay in the cache's write log until cachedisk is restarted"
        )]
    );
}

fn writeback_sends_again_what_an_outage_lost() {
    // The outage is seen by writeback itself (its flush fails), or only by
    // a read between two steps of writeback.
    for seen_by_writeback in [true, false] {
        let disk = Disk::new(volume(plain().with_volatile_cache()));
        let e = try_open(&Nas::new(&disk), 2, inline()).unwrap();
        e.write(0, &[8; 4096], false).unwrap();
        if seen_by_writeback {
            disk.fail(("f", 0, END), "connection reset");
            own_error(e.drain(), io::ErrorKind::InvalidData, "connection reset");
            assert_eq!(state(&e), (LinkState::Down, 1));
        } else {
            for _ in 0..10 {
                if e.writeback_step().unwrap() == Step::Sent {
                    break;
                }
            }
            disk.fail_once("connection reset");
            read(&e, UNIT).unwrap_err();
            assert_eq!(state(&e), (LinkState::Up, 1));
        }
        assert_eq!(stored(&disk, 0), vec![8; 4096], "sent, but not flushed");
        disk.mem.power_loss(|_, _, _| false);
        assert_eq!(stored(&disk, 0), vec![0; 4096]);
        disk.work();
        assert_eq!(read(&e, 0).unwrap(), vec![8; 4096], "still served from the log");
        e.drain().unwrap();
        disk.mem.power_loss(|_, _, _| false);
        assert_eq!(stored(&disk, 0), vec![8; 4096]);
        assert_eq!(state(&e), (LinkState::Up, 1));
    }
}

fn writeback_goes_on_after_a_failed_header_write() {
    // Whether the failed write reached the volume cannot be known.
    for landed in [false, true] {
        let (e, _, disk) = attach(2, inline());
        e.write(0, &[1; 4096], false).unwrap();
        e.drain().unwrap();
        let before = header(&disk.mem);
        e.write(0, &[2; 4096], false).unwrap();
        *disk.land.lock().unwrap() = landed;
        disk.fail(("w", 0, DATA), "write error");
        own_error(e.drain(), io::ErrorKind::InvalidData, "write error");
        assert_eq!(header(&disk.mem) != before, landed);
        disk.work();
        e.drain().unwrap();
        assert_eq!(state(&e), (LinkState::Up, 1));
        let after = header(&disk.mem);
        assert!(after.marker > before.marker && after.sequence > before.sequence, "{before:?} {after:?}");
        assert_eq!((after.generation, stored(&disk, 0)), (before.generation, vec![2; 4096]));
    }
}

fn a_fenced_volume_keeps_new_writes_in_the_log() {
    let (e, _, disk) = attach(2, inline());
    e.write(0, &[1; 4096], false).unwrap();
    e.drain().unwrap();
    let mut h = header(&disk.mem);
    h.label = "w".into();
    put_header(&disk.mem, &h);
    e.write(UNIT, &[2; 4096], false).unwrap();
    let why = format!("the volume header (write {}) was changed by something else", h.sequence);
    // Writeback reads the header back before it relies on a flush.
    failed(e.drain(), Fault::NasDown, &why);
    assert_eq!((state(&e), e.link_status().reason), ((LinkState::Fenced, 0), why));
    let before = disk.arrived();
    e.write(2 * UNIT, &[3; 4096], true).unwrap();
    e.flush().unwrap();
    assert_eq!(read(&e, 2 * UNIT).unwrap(), vec![3; 4096]);
    let err = e.drain().unwrap_err();
    assert_eq!(fault_of(&err), Some(Fault::NasWaiting));
    assert_eq!(disk.arrived(), before, "nothing more reaches the volume");
    assert_eq!(header(&disk.mem), h);
}
