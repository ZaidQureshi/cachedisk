//! The storage the engine runs on: memory with faults and a simulated
//! write cache, regular files, and cache files on Unix.

use cachedisk_engine::storage::{FileStorage, IoMode, MemStorage, Storage};
use cachedisk_engine::unix;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::sync::atomic::Ordering::SeqCst;

const MIB: u64 = 1 << 20;

/// A fresh directory for one case, removed when the case ends.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("cache-format-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn bytes(s: &dyn Storage, off: u64, len: usize) -> Vec<u8> {
    let mut b = vec![0x55u8; len];
    s.read_at(off, &mut b).unwrap();
    b
}

/// The first byte of each of the first `n` sectors, each of which must hold one value.
fn sectors(s: &dyn Storage, n: usize) -> Vec<u8> {
    let size = s.sector_size() as usize;
    let all = bytes(s, 0, n * size);
    all.chunks(size)
        .map(|c| {
            assert!(c.iter().all(|&x| x == c[0]), "a torn sector");
            c[0]
        })
        .collect()
}

fn refused(r: io::Result<()>) -> String {
    let e = r.expect_err("must be refused");
    assert_eq!(e.kind(), ErrorKind::InvalidInput);
    e.to_string()
}

/// Ranges every storage of 8192 bytes in 4 KiB sectors refuses.
fn check_ranges(s: &dyn Storage) {
    assert_eq!((s.size(), s.sector_size()), (8192, 4096));
    let mut b = vec![1u8; 8192];
    assert_eq!(refused(s.read_at(512, &mut b[..4096])), "I/O at 512 of 4096 bytes is not aligned to 4096-byte sectors");
    assert_eq!(refused(s.write_at(0, &b[..100])), "I/O at 0 of 100 bytes is not aligned to 4096-byte sectors");
    assert_eq!(refused(s.trim(4096, 1)), "I/O at 4096 of 1 bytes is not aligned to 4096-byte sectors");
    assert_eq!(refused(s.write_at(4096, &b)), "I/O at 4096 of 8192 bytes is beyond the end (8192 bytes)");
    assert_eq!(refused(s.read_at(8192, &mut b[..4096])), "I/O at 8192 of 4096 bytes is beyond the end (8192 bytes)");
    assert_eq!(refused(s.trim(0, 12288)), "I/O at 0 of 12288 bytes is beyond the end (8192 bytes)");
    // An end past 2^64.
    let last = u64::MAX - 4095;
    assert_eq!(
        refused(s.write_at(last, &b[..4096])),
        format!("I/O at {last} of 4096 bytes is beyond the end (8192 bytes)")
    );
    assert_eq!(sectors(s, 2), [0, 0], "nothing was written");
    // Up to the end, and nothing at the end.
    s.write_at(4096, &b[..4096]).unwrap();
    s.write_at(8192, &[]).unwrap();
    s.read_at(8192, &mut []).unwrap();
    assert_eq!(sectors(s, 2), [0, 1]);
}

fn memory_refuses_bad_ranges() {
    check_ranges(&MemStorage::new(8192, 4096));
}

fn memory_refuses_bad_shapes() {
    for (size, sector) in [(8192, 0), (8192, 256), (8192, 8192), (9000, 3000), (4097, 4096), (512, 4096)] {
        assert!(std::panic::catch_unwind(|| MemStorage::new(size, sector)).is_err(), "{size} in {sector}");
    }
    for sector in [512, 1024, 2048, 4096] {
        let m = MemStorage::new(4096, sector);
        assert_eq!((m.size(), m.sector_size()), (4096, sector));
        assert!(m.reader().is_none(), "there is no file behind it");
    }
}

fn memory_is_sparse_and_trims_to_zeros() {
    // 64 GiB, of which only what is written takes room.
    let m = MemStorage::new(1 << 36, 512);
    let data: Vec<u8> = (0..3 * MIB).map(|i| (i % 251) as u8 + 1).collect();
    let at = (1 << 35) - MIB - 512; // from inside one MiB into a fourth
    m.write_at(at, &data).unwrap();
    assert!(bytes(&m, at, data.len()) == data);
    assert!(bytes(&m, at - 512, 512).iter().all(|&x| x == 0));
    // A TRIM that covers whole MiBs and parts of others.
    m.trim(at + 1024, 2 * MIB + 2048).unwrap();
    let mut want = data;
    want[1024..1024 + (2 << 20) + 2048].fill(0);
    assert!(bytes(&m, at, want.len()) == want);
}

fn memory_faults_and_counters() {
    let m = MemStorage::new(MIB, 4096);
    let count = |m: &MemStorage| {
        let io = &m.io;
        [&io.reads, &io.read_bytes, &io.writes, &io.write_bytes, &io.flushes, &io.trims].map(|c| c.load(SeqCst))
    };
    m.write_at(0, &[7u8; 8192]).unwrap();
    m.write_at(8192, &[8u8; 4096]).unwrap();
    m.read_at(0, &mut [0u8; 4096]).unwrap();
    m.flush().unwrap();
    m.trim(8192, 4096).unwrap();
    assert_eq!(count(&m), [1, 4096, 2, 12288, 1, 1]);

    let f = &m.faults;
    for s in [&f.fail_reads, &f.fail_writes, &f.fail_flushes, &f.fail_trims] {
        s.store(true, SeqCst);
    }
    assert_eq!(m.read_at(0, &mut [0u8; 4096]).unwrap_err().to_string(), "injected read failure");
    assert_eq!(m.write_at(0, &[9u8; 4096]).unwrap_err().to_string(), "injected write failure");
    assert_eq!(m.flush().unwrap_err().to_string(), "injected flush failure");
    assert_eq!(m.trim(0, 4096).unwrap_err().to_string(), "injected trim failure");
    // A bad range is refused as such, fault or not.
    assert_eq!(refused(m.trim(0, 1)), "I/O at 0 of 1 bytes is not aligned to 4096-byte sectors");
    for s in [&f.fail_reads, &f.fail_writes, &f.fail_flushes, &f.fail_trims] {
        s.store(false, SeqCst);
    }
    assert_eq!(count(&m), [1, 4096, 2, 12288, 1, 1], "what failed is not counted");
    assert_eq!(sectors(&m, 3), [7, 7, 0], "nor done");

    // One bad place: reads that touch it fail, reads up to it or from its end on and writes do not.
    *f.bad_range.lock().unwrap() = Some((4096, 8192));
    m.read_at(0, &mut [0u8; 4096]).unwrap();
    m.read_at(8192, &mut [0u8; 4096]).unwrap();
    assert_eq!(m.read_at(0, &mut [0u8; 8192]).unwrap_err().to_string(), "injected read failure");
    m.write_at(4096, &[3u8; 4096]).unwrap();
    *f.bad_range.lock().unwrap() = None;
    assert_eq!(sectors(&m, 3), [7, 3, 0]);
}

fn power_loss_undoes_what_was_not_flushed() {
    let m = MemStorage::new(4096, 512).with_volatile_cache();
    m.write_at(0, &[1u8; 2048]).unwrap();
    assert_eq!(m.unflushed_writes(), 1);
    m.flush().unwrap();
    assert_eq!(m.unflushed_writes(), 0);

    m.write_at(512, &[2u8; 1024]).unwrap();
    m.trim(1024, 1024).unwrap();
    m.write_at(2048, &[3u8; 512]).unwrap();
    assert_eq!(m.unflushed_writes(), 3);
    assert_eq!(sectors(&m, 5), [1, 2, 0, 0, 3], "readable at once");
    // A flush that fails makes nothing durable.
    m.faults.fail_flushes.store(true, SeqCst);
    assert!(m.flush().is_err());
    m.faults.fail_flushes.store(false, SeqCst);
    assert_eq!(m.unflushed_writes(), 3);
    let mut asked = Vec::new();
    m.power_loss(|i, off, len| {
        asked.push((i, off, len));
        i != 1
    });
    assert_eq!(asked, [(0, 512, 1024), (1, 1024, 1024), (2, 2048, 512)]);
    assert_eq!(sectors(&m, 5), [1, 2, 2, 1, 3]);
    assert_eq!(m.unflushed_writes(), 0);
    // What survived is durable: a second power loss takes nothing.
    m.power_loss(|_, _, _| false);
    assert_eq!(sectors(&m, 5), [1, 2, 2, 1, 3]);
}

fn power_loss_can_tear_writes() {
    let m = MemStorage::new(4096, 512).with_volatile_cache();
    m.write_at(0, &[1u8; 1536]).unwrap();
    m.write_at(1024, &[2u8; 1024]).unwrap();
    let mut asked = Vec::new();
    m.power_loss_torn(|i, off| {
        asked.push((i, off));
        off != 512 && (i, off) != (1, 1024)
    });
    assert_eq!(asked, [(0, 0), (0, 512), (0, 1024), (1, 1024), (1, 1536)]);
    assert_eq!(sectors(&m, 5), [1, 0, 1, 2, 0]);
    assert_eq!(m.unflushed_writes(), 0);
    // Without a simulated write cache every write is durable at once.
    let m = MemStorage::new(4096, 512);
    m.write_at(0, &[1u8; 512]).unwrap();
    assert_eq!(m.unflushed_writes(), 0);
}

fn a_file_is_created_once_and_keeps_its_data() {
    let d = Dir::new("file");
    let p = d.file("f.img");
    let missing = FileStorage::open(&p, 4096).err().expect("no such file yet");
    assert_eq!(missing.kind(), ErrorKind::NotFound);

    let f = FileStorage::create(&p, 8192, 4096).unwrap();
    check_ranges(&f);
    f.flush().unwrap();
    // TRIMs of a regular file are dropped.
    f.trim(4096, 4096).unwrap();
    assert_eq!(sectors(&f, 2), [0, 1]);
    let again = FileStorage::create(&p, 8192, 4096).err().expect("an existing file is never replaced");
    assert_eq!(again.kind(), ErrorKind::AlreadyExists);

    // A clone and a reader see what is written, also once the first handle is gone.
    let c = f.try_clone().unwrap();
    let r = f.reader().expect("a file is behind it").unwrap();
    drop(f);
    c.write_at(0, &[9u8; 4096]).unwrap();
    assert_eq!(sectors(&c, 2), [9, 1]);
    let mut b = [0u8; 4096];
    std::os::unix::fs::FileExt::read_exact_at(&r, &mut b, 0).unwrap();
    assert!(b.iter().all(|&x| x == 9));
    drop((c, r));
    let f = FileStorage::open(&p, 512).unwrap();
    assert_eq!((f.size(), f.sector_size()), (8192, 512));
    assert_eq!(sectors(&f, 16), [[9u8; 8], [1u8; 8]].concat());
}

fn files_of_part_sectors_are_refused() {
    let d = Dir::new("sizes");
    let p = d.file("f.img");
    fs::write(&p, vec![0u8; 5120]).unwrap();
    for sector in [4096, 256, 0, 5120, 8192] {
        let e = FileStorage::open(&p, sector).err().expect("must be refused");
        assert_eq!(e.kind(), ErrorKind::InvalidInput);
        let want = format!("{}: size 5120 is not a whole number of {sector}-byte sectors", p.display());
        assert_eq!(e.to_string(), want);
    }
    assert_eq!(FileStorage::open(&p, 1024).unwrap().size(), 5120);
}

fn io_modes_are_parsed_and_shown() {
    for (text, mode) in [
        ("overlapped", Some(IoMode::Overlapped)),
        (" overlapped\n", Some(IoMode::Overlapped)),
        ("handles", Some(IoMode::Handles(5))),
        ("handles:1", Some(IoMode::Handles(1))),
        ("handles:64", Some(IoMode::Handles(64))),
        ("handles:0", None),
        ("handles:65", None),
        ("handles:", None),
        ("handles:x", None),
        ("Overlapped", None),
        ("", None),
    ] {
        assert_eq!(IoMode::parse(text, 5), mode, "{text:?}");
    }
    assert_eq!(IoMode::Handles(16).to_string(), "16 synchronous handles");
    assert_eq!(IoMode::Overlapped.to_string(), "overlapped I/O");
}

fn cache_files_are_private_and_never_replaced() {
    use std::os::unix::fs::PermissionsExt;
    let d = Dir::new("create");
    let p = d.file("cache.bin");
    let e = unix::create_cache_file(&p, 8191).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidInput);
    assert_eq!(e.to_string(), "the cache file size must be a multiple of 4 KiB");
    assert!(!p.exists(), "a refused size leaves no file");

    unix::create_cache_file(&p, 12288).unwrap();
    let meta = fs::metadata(&p).unwrap();
    assert_eq!(meta.len(), 12288);
    assert_eq!(meta.permissions().mode() & 0o077, 0, "only its owner may use it");
    assert!(fs::read(&p).unwrap().iter().all(|&x| x == 0));

    fs::write(&p, b"in use").unwrap();
    let e = unix::create_cache_file(&p, 4096).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&p).unwrap(), b"in use");
}

fn cache_files_take_buffers_of_any_alignment() {
    let d = Dir::new("open");
    let p = d.file("cache.bin");
    assert_eq!(unix::open_cache_file(&p).err().expect("no such file").kind(), ErrorKind::NotFound);
    // Only whole 4 KiB blocks of the file are used.
    fs::write(&p, vec![4u8; 8192 + 4095]).unwrap();
    let (f, _) = unix::open_cache_file(&p).unwrap();
    assert_eq!((f.size(), f.sector_size()), (8192, 4096));
    assert_eq!(sectors(&f, 2), [4, 4]);

    let data: Vec<u8> = (0..8193u32).map(|i| (i % 249) as u8).collect();
    for shift in [0, 1] {
        f.write_at(0, &data[shift..shift + 8192]).unwrap();
        for at in [0, 1, 512] {
            let mut b = vec![0u8; 8192 + 512];
            f.read_at(0, &mut b[at..at + 8192]).unwrap();
            assert!(b[at..at + 8192] == data[shift..shift + 8192], "written from {shift}, read to {at}");
        }
    }
    assert_eq!(refused(f.write_at(8192, &data[..4096])), "I/O at 8192 of 4096 bytes is beyond the end (8192 bytes)");
    f.flush().unwrap();
    drop(f);
    let file = fs::read(&p).unwrap();
    assert!(file[..8192] == data[1..] && file[8192..] == [4u8; 4095]);
}

fn files_and_directories_are_no_block_devices() {
    let d = Dir::new("device");
    let p = d.file("f.img");
    fs::write(&p, vec![0u8; 8192]).unwrap();
    for path in [p.as_path(), d.0.as_path(), &d.file("missing")] {
        assert!(!unix::is_block_device(path), "{}", path.display());
        assert!(!unix::is_disk_device(path), "{}", path.display());
    }
    assert!(unix::block_device_size(&fs::File::open(&p).unwrap()).is_err());
    assert!(unix::open_partition(&p, true).is_err(), "a regular file is no partition");
    let e = unix::open_partition(&d.file("missing"), false).err().expect("no such file");
    assert_eq!(e.kind(), ErrorKind::NotFound);
}

pub fn tests() -> Vec<(&'static str, fn())> {
    vec![
        ("memory_refuses_bad_ranges", memory_refuses_bad_ranges),
        ("memory_refuses_bad_shapes", memory_refuses_bad_shapes),
        ("memory_is_sparse_and_trims_to_zeros", memory_is_sparse_and_trims_to_zeros),
        ("memory_faults_and_counters", memory_faults_and_counters),
        ("power_loss_undoes_what_was_not_flushed", power_loss_undoes_what_was_not_flushed),
        ("power_loss_can_tear_writes", power_loss_can_tear_writes),
        ("a_file_is_created_once_and_keeps_its_data", a_file_is_created_once_and_keeps_its_data),
        ("files_of_part_sectors_are_refused", files_of_part_sectors_are_refused),
        ("io_modes_are_parsed_and_shown", io_modes_are_parsed_and_shown),
        ("cache_files_are_private_and_never_replaced", cache_files_are_private_and_never_replaced),
        ("cache_files_take_buffers_of_any_alignment", cache_files_take_buffers_of_any_alignment),
        ("files_and_directories_are_no_block_devices", files_and_directories_are_no_block_devices),
    ]
}
