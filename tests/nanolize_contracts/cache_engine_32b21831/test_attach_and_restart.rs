//! Attaching a volume to a cache: how both are made, which options and
//! volumes an open refuses and what it says, and when the saved cache map is
//! used again.

use cachedisk_engine::format::{self, ImageState, Superblock, IMAGE_DATA_OFFSET, IMAGE_DIRTY};
use cachedisk_engine::{
    create_cache, create_cache_with_log, format_image, Engine, ImageParams, MemStorage, Names, NasDevice, OpenReport,
    Options, Storage, Uuid,
};
use std::io;
use std::sync::Arc;
use std::time::Duration;

const MIB: u64 = 1 << 20;
const UNIT: u64 = 64 << 10;

const VOLUME: [u8; 16] = [7; 16];
const CACHE: [u8; 16] = [9; 16];

fn volume(id: [u8; 16]) -> Arc<MemStorage> {
    let nas = Arc::new(MemStorage::new(IMAGE_DATA_OFFSET + 4 * MIB, 4096));
    let p = ImageParams { image_uuid: Uuid::from_random(id), virtual_size: None, label: "disk".into(), discard: false };
    format_image(&*nas, &p).unwrap();
    nas
}

fn cache(id: [u8; 16], log_mib: u64) -> Arc<MemStorage> {
    let ssd = Arc::new(MemStorage::new(8 * MIB, 4096));
    create_cache_with_log(&*ssd, Uuid::from_random(id), log_mib * MIB).unwrap();
    ssd
}

fn inline() -> Options {
    Options { nas_wait: Duration::ZERO, nas_writeback_wait: Duration::ZERO, ..Options::default() }
}

fn open(nas: &Arc<MemStorage>, ssd: &Arc<MemStorage>, opts: Options) -> (Engine, OpenReport) {
    Engine::open(nas.clone(), ssd.clone(), opts).unwrap()
}

/// The kind and the message of the error an open ends with.
fn refusal(nas: &Arc<MemStorage>, ssd: &Arc<MemStorage>, opts: Options) -> (io::ErrorKind, String) {
    let e = Engine::open(nas.clone(), ssd.clone(), opts).err().expect("the open must be refused");
    (e.kind(), e.to_string())
}

fn header(nas: &MemStorage) -> format::ImageHeader {
    match format::read_image(nas).unwrap() {
        ImageState::Formatted { header, .. } => header,
        ImageState::Blank => panic!("the volume is blank"),
    }
}

/// Reads the first unit, so that the cache holds something, and closes.
fn fill_and_close(e: &Engine) {
    e.read(0, &mut [0; 4096]).unwrap();
    e.close().unwrap();
}

fn formatting_makes_a_blank_disk_of_the_size_asked_for() {
    let nas = MemStorage::new(IMAGE_DATA_OFFSET + 5 * MIB + 4096, 512);
    nas.write_at(IMAGE_DATA_OFFSET, &[0xff; 4096]).unwrap();
    assert!(matches!(format::read_image(&nas).unwrap(), ImageState::Blank));
    let mut p = ImageParams {
        image_uuid: Uuid::from_random(VOLUME),
        virtual_size: None,
        label: "my disk".into(),
        discard: false,
    };
    let h = format_image(&nas, &p).unwrap();
    // The largest whole number of MiB that fits.
    assert_eq!((h.virtual_size, h.data_offset, h.generation, h.flags), (5 * MIB, IMAGE_DATA_OFFSET, 1, 0));
    assert_eq!((h.logical_block, h.physical_block, h.label.as_str()), (512, 4096, "my disk"));
    assert_eq!((h.image_uuid, h.cache_uuid), (Uuid::from_random(VOLUME), Uuid::NIL));
    assert_eq!(header(&nas), h);
    let mut b = [1u8; 4096];
    nas.read_at(IMAGE_DATA_OFFSET, &mut b).unwrap();
    assert!(b.iter().all(|&x| x == 0), "an old partition table is gone");

    p.virtual_size = Some(MIB);
    assert_eq!(format_image(&nas, &p).unwrap().virtual_size, MIB);
    for size in [0, MIB + 512, 6 * MIB] {
        p.virtual_size = Some(size);
        let err = format_image(&nas, &p).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            err.to_string(),
            "the virtual disk must be a multiple of 1 MiB, at most 5242880 bytes for this volume"
        );
    }
    assert_eq!(header(&nas).virtual_size, MIB, "a refused format changes nothing");
}

fn formatting_with_discard_clears_the_whole_disk() {
    for discard in [false, true] {
        let nas = MemStorage::new(IMAGE_DATA_OFFSET + 4 * MIB, 4096);
        nas.write_at(IMAGE_DATA_OFFSET + 2 * MIB, &[0xff; 4096]).unwrap();
        let p = ImageParams { image_uuid: Uuid::from_random(VOLUME), virtual_size: None, label: String::new(), discard };
        format_image(&nas, &p).unwrap();
        let mut b = [1u8; 4096];
        nas.read_at(IMAGE_DATA_OFFSET + 2 * MIB, &mut b).unwrap();
        assert!(b.iter().all(|&x| x == if discard { 0 } else { 0xff }));
    }
}

fn a_cache_device_must_have_room_for_its_log() {
    let ssd = MemStorage::new(8 * MIB, 4096);
    let sb = create_cache_with_log(&ssd, Uuid::from_random(CACHE), 2 * MIB).unwrap();
    assert_eq!((sb.cache_uuid, sb.image_uuid, sb.layout.log_size), (Uuid::from_random(CACHE), Uuid::NIL, 2 * MIB));
    assert_eq!(format::read_superblock(&ssd).unwrap(), sb);
    for log in [MIB / 2, MIB + 4096, 5 * MIB] {
        let err = create_cache_with_log(&ssd, Uuid::NIL, log).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            err.to_string(),
            format!("a cache device of 8388608 bytes is too small for a write log of {log} bytes")
        );
    }
    assert_eq!(format::read_superblock(&ssd).unwrap(), sb, "a refused create changes nothing");
    assert_eq!(create_cache(&ssd, Uuid::from_random(CACHE)).unwrap().layout.log_size, 0);
    assert!(create_cache(&MemStorage::new(3 * MIB, 4096), Uuid::NIL).is_err());
}

fn options_have_documented_defaults_and_limits() {
    let o = Options::default();
    assert_eq!((o.fetch_unit, o.small_percent, o.promote_min_freq), (65536, 10, 1));
    assert_eq!((o.warm_start, o.allow_rebind, o.cache_writes), (true, false, true));
    assert_eq!((o.verify_interval, o.idle_verify), (Duration::from_secs(5), Duration::from_secs(1)));
    assert_eq!((o.verify_bytes, o.writeback_batch, o.writeback_parallel), (1 << 30, 32 << 20, 8));
    assert_eq!(o.writeback_flush_interval, Duration::from_millis(10));
    assert_eq!((o.nas_wait, o.nas_writeback_wait), (Duration::from_secs(15), Duration::from_secs(60)));
    assert_eq!((o.nas_fail_fast, o.nas_probe_interval), (Duration::from_secs(120), Duration::from_secs(1)));
    assert_eq!(o.nas_check_interval, Duration::from_secs(10));
    assert_eq!(o.names, Names { place: "NAS", noun: "NAS volume" });

    let (nas, ssd) = (volume(VOLUME), cache(CACHE, 0));
    let before = header(&nas);
    for fetch_unit in [0, 2048, 6144, 96 << 10, 512 << 10] {
        let want = "the fetch unit must be a multiple of 4 KiB that divides 256 KiB".to_string();
        assert_eq!(refusal(&nas, &ssd, Options { fetch_unit, ..inline() }), (io::ErrorKind::InvalidInput, want));
    }
    for small_percent in [0, 51] {
        let want = "the small queue share must be 1 to 50 percent".to_string();
        assert_eq!(refusal(&nas, &ssd, Options { small_percent, ..inline() }), (io::ErrorKind::InvalidInput, want));
    }
    assert_eq!(header(&nas), before, "a refused open does not claim the volume");
    for (fetch_unit, small_percent) in [(4096, 1), (256 << 10, 50)] {
        open(&nas, &ssd, Options { fetch_unit, small_percent, ..inline() }).0.close().unwrap();
    }
}

fn a_blank_volume_is_refused_in_the_backends_words() {
    let nas = Arc::new(MemStorage::new(8 * MIB, 4096));
    let ssd = cache(CACHE, 0);
    assert_eq!(
        refusal(&nas, &ssd, inline()),
        (io::ErrorKind::InvalidInput, "the NAS volume is blank; format it first".to_string())
    );
    let names = Names { place: "disk", noun: "disk partition" };
    assert_eq!(refusal(&nas, &ssd, Options { names, ..inline() }).1, "the disk partition is blank; format it first");
}

fn an_open_claims_the_volume_and_reports_it() {
    let nas = volume(VOLUME);
    let (first, second) = (cache(CACHE, 1), cache([3; 16], 0));
    let (e, rep) = open(&nas, &first, inline());
    assert_eq!((rep.warm, rep.lines, rep.write_back, rep.log_size), (false, 0, true, MIB));
    assert_eq!(rep.cold_reason, "the cache held no data of this volume");
    assert_eq!((rep.cache_uuid, rep.previous_cache), (Uuid::from_random(CACHE), None));
    assert_eq!((rep.image.generation, rep.image.flags & IMAGE_DIRTY), (2, IMAGE_DIRTY));
    assert_eq!(rep.image.cache_uuid, Uuid::from_random(CACHE));
    assert_eq!(e.image(), &rep.image);
    assert_eq!(header(&nas), rep.image, "what the report says is on the volume");
    // While it is attached, no other cache may have it.
    let want = format!(
        "cache {} still holds data for this volume that has not reached the NAS; attach that cache (if it is lost, \
         cachedisk image-release --force unties the volume from it)",
        Uuid::from_random(CACHE)
    );
    assert_eq!(refusal(&nas, &second, inline()), (io::ErrorKind::InvalidInput, want));
    e.close().unwrap();
    let h = header(&nas);
    assert_eq!((h.generation, h.flags & IMAGE_DIRTY), (3, 0), "a clean close gives a new generation");

    let (e, rep) = open(&nas, &second, inline());
    assert_eq!((rep.write_back, rep.log_size), (false, 0));
    assert_eq!(rep.previous_cache, Some(Uuid::from_random(CACHE)));
    assert_eq!((rep.image.generation, rep.image.flags & IMAGE_DIRTY), (4, 0));
    e.close().unwrap();
}

fn a_cache_is_used_for_another_volume_only_when_allowed() {
    let (a, b, ssd) = (volume(VOLUME), volume([1; 16]), cache(CACHE, 1));
    fill_and_close(&open(&a, &ssd, inline()).0);
    let want = format!(
        "this cache holds data of volume {}, not {}; create the cache again to reuse it",
        Uuid::from_random(VOLUME),
        Uuid::from_random([1; 16])
    );
    assert_eq!(refusal(&b, &ssd, inline()), (io::ErrorKind::InvalidInput, want));
    let rebind = Options { allow_rebind: true, ..inline() };
    let (e, rep) = open(&b, &ssd, rebind.clone());
    assert_eq!((rep.warm, rep.cold_reason.as_str()), (false, "the cache held no data of this volume"));
    assert_eq!(e.count_cached(&[(0, UNIT)]).unwrap().present, 0);
    // Data in the log ties the cache to its volume, allowed or not.
    e.write(0, &[1; 4096], false).unwrap();
    e.close().unwrap();
    let want = format!(
        "this cache's write log holds data of volume {} that has not reached it; attach that volume",
        Uuid::from_random([1; 16])
    );
    assert_eq!(refusal(&a, &ssd, rebind).1, want);
}

/// Opens the pair again and checks that it starts cold, for this reason,
/// with nothing cached.
fn starts_cold(nas: &Arc<MemStorage>, ssd: &Arc<MemStorage>, opts: Options, reason: &str) -> Engine {
    let (e, rep) = open(nas, ssd, opts);
    assert_eq!((rep.warm, rep.lines, rep.cold_reason.as_str()), (false, 0, reason));
    assert_eq!(e.count_cached(&[(0, UNIT)]).unwrap().present, 0);
    e
}

fn a_clean_restart_is_warm_and_the_reasons_for_a_cold_one() {
    let (nas, ssd) = (volume(VOLUME), cache(CACHE, 0));
    let e = starts_cold(&nas, &ssd, inline(), "the cache held no data of this volume");
    fill_and_close(&e);

    let (e, rep) = open(&nas, &ssd, inline());
    assert_eq!((rep.warm, rep.lines, rep.cold_reason.as_str()), (true, 1, ""));
    assert_eq!(rep.previous_cache, None);
    let c = e.count_cached(&[(0, 2 * UNIT)]).unwrap();
    assert_eq!((c.present, c.new_lines), (UNIT, 0));
    let before = e.stats();
    e.read(0, &mut [0; 4096]).unwrap();
    assert_eq!(e.stats().since(&before).hit_bytes, 4096);
    e.close().unwrap();

    let e = starts_cold(&nas, &ssd, Options { warm_start: false, ..inline() }, "warm start is turned off");
    e.read(0, &mut [0; 4096]).unwrap();
    drop(e); // a crash
    fill_and_close(&starts_cold(&nas, &ssd, inline(), "the cache was not closed cleanly"));

    fill_and_close(&open(&nas, &cache([3; 16], 0), inline()).0);
    let e = starts_cold(&nas, &ssd, inline(), "the volume was attached elsewhere since the cache was closed");
    fill_and_close(&e);
    assert!(open(&nas, &ssd, inline()).1.warm);
}

fn a_damaged_cache_map_means_a_cold_start() {
    // Where the superblock says the map's copy is: its header, then entries.
    let map = |sb: &Superblock| sb.layout.checkpoint_offsets[sb.checkpoint_copy as usize];
    let (nas, ssd) = (volume(VOLUME), cache(CACHE, 0));
    fill_and_close(&open(&nas, &ssd, inline()).0);
    let sb = format::read_superblock(&*ssd).unwrap();
    assert_eq!(sb.checkpoint_entries, 1);
    let mut b = [0u8; 4096];
    let at = map(&sb) + 4096;
    ssd.read_at(at, &mut b).unwrap();
    b[3] ^= 1;
    ssd.write_at(at, &b).unwrap();
    let e = starts_cold(
        &nas,
        &ssd,
        inline(),
        "cannot read the saved cache map: the saved cache map's checksum does not match",
    );
    // The next close saves a good one.
    fill_and_close(&e);
    assert!(open(&nas, &ssd, inline()).1.warm);
}

/// A volume that is not there.
struct Absent;

impl NasDevice for Absent {
    fn open(&self) -> io::Result<Arc<dyn Storage>> {
        Err(io::Error::new(io::ErrorKind::NotFound, "no such disk"))
    }
}

fn a_volume_that_cannot_be_opened_leaves_the_cache_as_it_was() {
    let ssd = cache(CACHE, 0);
    let before = format::read_superblock(&*ssd).unwrap();
    let e = Engine::open_device(Arc::new(Absent), ssd.clone(), inline()).err().unwrap();
    assert_eq!((e.kind(), e.to_string().as_str()), (io::ErrorKind::NotFound, "no such disk"));
    assert_eq!(format::read_superblock(&*ssd).unwrap(), before);
}

pub fn tests() -> Vec<(&'static str, fn())> {
    vec![
        ("formatting_makes_a_blank_disk_of_the_size_asked_for", formatting_makes_a_blank_disk_of_the_size_asked_for),
        ("formatting_with_discard_clears_the_whole_disk", formatting_with_discard_clears_the_whole_disk),
        ("a_cache_device_must_have_room_for_its_log", a_cache_device_must_have_room_for_its_log),
        ("options_have_documented_defaults_and_limits", options_have_documented_defaults_and_limits),
        ("a_blank_volume_is_refused_in_the_backends_words", a_blank_volume_is_refused_in_the_backends_words),
        ("an_open_claims_the_volume_and_reports_it", an_open_claims_the_volume_and_reports_it),
        ("a_cache_is_used_for_another_volume_only_when_allowed", a_cache_is_used_for_another_volume_only_when_allowed),
        ("a_clean_restart_is_warm_and_the_reasons_for_a_cold_one", a_clean_restart_is_warm_and_the_reasons_for_a_cold_one),
        ("a_damaged_cache_map_means_a_cold_start", a_damaged_cache_map_means_a_cold_start),
        ("a_volume_that_cannot_be_opened_leaves_the_cache_as_it_was", a_volume_that_cannot_be_opened_leaves_the_cache_as_it_was),
    ]
}
