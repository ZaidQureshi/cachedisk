//! `cachedisk probe-flush`: times plain writes, writes followed by a cache
//! flush, write-through (FUA) writes, and writes followed by a SYNCHRONIZE
//! CACHE command sent straight to the disk, on a raw disk.
//!
//! Write-back frees space in the SSD write log only after the NAS has made the
//! data durable, so it has to know that a flush really reaches the NAS's
//! disks. A flush that returns as fast as a plain write did not.
//!
//! Windows decides by itself whether a flush or a write-through request
//! becomes a SCSI command: it sends none to a disk that reports no volatile
//! write cache, or that the user marked as power protected. So the probe
//! first prints what Windows believes about the disk's cache and what the
//! disk's caching mode page says, and the `scsi-sync` mode bypasses Windows'
//! decision by sending SYNCHRONIZE CACHE(10) itself.
//!
//! Windows only. It writes 4 KiB blocks, 64 KiB apart, starting at
//! `--offset`, and so destroys whatever is there.

use crate::{parse_size, value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Write,
    Flush,
    WriteThrough,
    ScsiSync,
}

pub struct Opts {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub disk: u32,
    /// Bytes, as is `offset`.
    pub expect_size: u64,
    pub mode: Mode,
    pub count: usize,
    pub offset: u64,
}

/// Bytes from the start of one write to the next.
const STRIDE: u64 = 64 * 1024;

pub fn probe_flush(args: &[String]) -> Result<(), String> {
    let (mut disk, mut expect_size, mut mode) = (None, None, None);
    let (mut count, mut offset) = (200usize, 1 << 30);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--disk" => disk = Some(value(&mut it, a)?.parse().map_err(|_| "--disk needs a number")?),
            "--expect-size" => expect_size = Some(parse_size(value(&mut it, a)?)?),
            "--mode" => {
                mode = Some(match value(&mut it, a)? {
                    "write" => Mode::Write,
                    "flush" => Mode::Flush,
                    "write-through" => Mode::WriteThrough,
                    "scsi-sync" => Mode::ScsiSync,
                    m => return Err(format!("unknown --mode {m:?}")),
                })
            }
            "--count" => count = value(&mut it, a)?.parse().map_err(|_| "--count needs a number")?,
            "--offset" => offset = parse_size(value(&mut it, a)?)?,
            _ => return Err(format!("unknown option {a:?}")),
        }
    }
    let opts = Opts {
        disk: disk.ok_or("--disk is required")?,
        expect_size: expect_size.ok_or("--expect-size is required")?,
        mode: mode.ok_or("--mode is required")?,
        count: count.max(1),
        offset,
    };
    if opts.offset % STRIDE != 0 {
        return Err("--offset must be a multiple of 64K".into());
    }
    if opts.offset + opts.count as u64 * STRIDE > opts.expect_size {
        return Err("the writes would run past the end of the disk".into());
    }
    let mut lat = imp::run(&opts)?;
    lat.sort_by(f64::total_cmp);
    let pct = |p: f64| lat[((lat.len() - 1) as f64 * p).round() as usize];
    println!(
        "probe-flush mode={:?} count={} avg_us={:.0} p50_us={:.0} p99_us={:.0} max_us={:.0}",
        opts.mode,
        lat.len(),
        lat.iter().sum::<f64>() / lat.len() as f64,
        pct(0.5),
        pct(0.99),
        pct(1.0)
    );
    Ok(())
}

#[cfg(not(windows))]
mod imp {
    pub fn run(_: &super::Opts) -> Result<Vec<f64>, String> {
        Err("probe-flush runs on Windows only".into())
    }
}

#[cfg(windows)]
mod imp {
    use super::{Mode, Opts, STRIDE};
    use cachedisk_engine::align::AlignedBuf;
    use std::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::mem::{offset_of, size_of};
    use std::os::windows::fs::{FileExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use std::ptr::{null, null_mut};
    use std::time::Instant;

    const BLOCK: usize = 4096;

    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_SHARE_WRITE: u32 = 0x2;
    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
    const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405c;
    const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002d_1400;
    const IOCTL_SCSI_PASS_THROUGH_DIRECT: u32 = 0x0004_d014;
    const STORAGE_DEVICE_WRITE_CACHE_PROPERTY: u32 = 4;
    const PROPERTY_STANDARD_QUERY: u32 = 0;
    const SCSI_IOCTL_DATA_IN: u8 = 1;
    const SCSI_IOCTL_DATA_UNSPECIFIED: u8 = 2;

    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(
            device: *mut c_void,
            code: u32,
            in_buf: *const c_void,
            in_len: u32,
            out_buf: *mut c_void,
            out_len: u32,
            returned: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
    }

    /// Returns the bytes written to `out`.
    ///
    /// # Safety
    /// `inp` must point to `in_len` valid bytes, or be null with a length of 0. `out` must point to what the
    /// control code writes, valid for any bytes.
    unsafe fn ioctl<T>(f: &File, code: u32, inp: *const c_void, in_len: usize, out: *mut T) -> io::Result<usize> {
        let (handle, out_len, mut returned) = (f.as_raw_handle(), size_of::<T>() as u32, 0);
        if DeviceIoControl(handle, code, inp, in_len as u32, out.cast(), out_len, &mut returned, null_mut()) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(returned as usize)
    }

    fn disk_length(f: &File) -> io::Result<u64> {
        let mut len = 0i64;
        // SAFETY: GET_LENGTH_INFORMATION is one LARGE_INTEGER; no input.
        unsafe { ioctl(f, IOCTL_DISK_GET_LENGTH_INFO, null(), 0, &mut len)? };
        Ok(len as u64)
    }

    #[repr(C)]
    struct StoragePropertyQuery {
        property_id: u32,
        query_type: u32,
        additional: [u8; 4],
    }

    /// STORAGE_WRITE_CACHE_PROPERTY.
    #[repr(C)]
    #[derive(Default)]
    struct WriteCacheProperty {
        version: u32,
        size: u32,
        cache_type: u32,
        enabled: u32,
        changeable: u32,
        write_through_supported: u32,
        flush_supported: u8,
        user_power_protection: u8,
        nv_cache_enabled: u8,
    }

    /// What Windows believes about the disk's cache.
    fn windows_cache_view(f: &File) -> Result<String, String> {
        let q = StoragePropertyQuery {
            property_id: STORAGE_DEVICE_WRITE_CACHE_PROPERTY,
            query_type: PROPERTY_STANDARD_QUERY,
            additional: [0; 4],
        };
        let inp: *const StoragePropertyQuery = &q;
        let mut p = WriteCacheProperty::default();
        // SAFETY: both are the structures the control code expects.
        let n =
            unsafe { ioctl(f, IOCTL_STORAGE_QUERY_PROPERTY, inp.cast(), size_of::<StoragePropertyQuery>(), &mut p) }
                .map_err(|e| e.to_string())?;
        if n < size_of::<WriteCacheProperty>() - 1 {
            return Err(format!("short answer ({n} bytes)"));
        }
        let tri = |v: u32| match v {
            1 => "no",
            2 => "yes",
            _ => "unknown",
        };
        let kind = match p.cache_type {
            1 => "none",
            2 => "write-back",
            3 => "write-through",
            _ => "unknown",
        };
        let _ = (p.version, p.size);
        Ok(format!(
            "type {kind}, enabled {}, changeable {}, FUA supported {}, flush supported {}, user says power \
             protected {}, NV cache {}",
            tri(p.enabled),
            tri(p.changeable),
            tri(p.write_through_supported),
            p.flush_supported != 0,
            p.user_power_protection != 0,
            p.nv_cache_enabled != 0
        ))
    }

    /// SCSI_PASS_THROUGH_DIRECT.
    #[repr(C)]
    struct PassThrough {
        length: u16,
        scsi_status: u8,
        path_id: u8,
        target_id: u8,
        lun: u8,
        cdb_length: u8,
        sense_info_length: u8,
        data_in: u8,
        data_transfer_length: u32,
        timeout_value: u32,
        data_buffer: *mut c_void,
        sense_info_offset: u32,
        cdb: [u8; 16],
    }

    #[repr(C)]
    struct PassThroughWithSense {
        spt: PassThrough,
        sense: [u8; 32],
    }

    // The layouts Windows expects on 64-bit systems.
    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<PassThrough>() == 56);
        assert!(offset_of!(PassThrough, data_transfer_length) == 12);
        assert!(offset_of!(PassThrough, data_buffer) == 24);
        assert!(offset_of!(PassThrough, cdb) == 36);
        assert!(size_of::<StoragePropertyQuery>() == 12);
        assert!(size_of::<WriteCacheProperty>() == 28);
        assert!(offset_of!(WriteCacheProperty, flush_supported) == 24);
    };

    /// Sends `command` to the disk past the disk driver's own handling. `data`, which may be empty, must be
    /// sector aligned. Returns the bytes transferred.
    fn scsi(f: &File, command: &[u8], data: &mut [u8], direction: u8) -> Result<usize, String> {
        let mut cdb = [0; 16];
        cdb[..command.len()].copy_from_slice(command);
        let mut s = PassThroughWithSense {
            spt: PassThrough {
                length: size_of::<PassThrough>() as u16,
                scsi_status: 0,
                path_id: 0,
                target_id: 0,
                lun: 0,
                cdb_length: command.len() as u8,
                sense_info_length: 32,
                data_in: direction,
                data_transfer_length: data.len() as u32,
                // Seconds.
                timeout_value: 60,
                data_buffer: if data.is_empty() { null_mut() } else { data.as_mut_ptr().cast() },
                sense_info_offset: offset_of!(PassThroughWithSense, sense) as u32,
                cdb,
            },
            sense: [0; 32],
        };
        let p: *mut PassThroughWithSense = &mut s;
        let opcode = command[0];
        // SAFETY: `s` is a SCSI_PASS_THROUGH_DIRECT with its sense buffer, used as both input and output;
        // `data` stays valid and unaliased for the call.
        unsafe { ioctl(f, IOCTL_SCSI_PASS_THROUGH_DIRECT, p.cast(), size_of::<PassThroughWithSense>(), p) }
            .map_err(|e| format!("SCSI pass-through of opcode {opcode:#04x} failed: {e}"))?;
        let (status, k) = (s.spt.scsi_status, &s.sense);
        if status != 0 {
            // Descriptor format sense data, or fixed format.
            let (key, asc, ascq) = if k[0] & 0x7f >= 0x72 { (k[1], k[2], k[3]) } else { (k[2], k[12], k[13]) };
            return Err(format!(
                "opcode {opcode:#04x}: SCSI status {status:#04x}, sense key {:#x}, ASC/ASCQ {asc:#04x}/{ascq:#04x}",
                key & 0x0f
            ));
        }
        Ok(s.spt.data_transfer_length as usize)
    }

    /// The disk's own answer: the caching mode page and the DPOFUA bit.
    fn device_cache_view(f: &File) -> Result<String, String> {
        const LEN: u8 = 252;
        let mut buf = AlignedBuf::zeroed(4096);
        // MODE SENSE(10), DBD, current values of page 0x08 (caching).
        let command = [0x5a, 0x08, 0x08, 0, 0, 0, 0, 0, LEN, 0];
        let n = scsi(f, &command, &mut buf[..LEN.into()], SCSI_IOCTL_DATA_IN)?;
        let d = &buf[..n];
        if n < 8 {
            return Err(format!("short MODE SENSE answer ({n} bytes)"));
        }
        let page = 8 + u16::from_be_bytes([d[6], d[7]]) as usize;
        if n < page + 3 || d[page] & 0x3f != 0x08 {
            return Err(format!("no caching page in the MODE SENSE answer ({n} bytes)"));
        }
        let bit = |byte: u8, mask: u8| u8::from(byte & mask != 0);
        Ok(format!("WCE {}, RCD {}, DPOFUA {}", bit(d[page + 2], 0x04), bit(d[page + 2], 0x01), bit(d[3], 0x10)))
    }

    /// Each write's time in microseconds, with its flush if the mode has one.
    pub fn run(o: &Opts) -> Result<Vec<f64>, String> {
        let path = format!(r"\\.\PhysicalDrive{}", o.disk);
        let through = if o.mode == Mode::WriteThrough { FILE_FLAG_WRITE_THROUGH } else { 0 };
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_NO_BUFFERING | through)
            .open(&path)
            .map_err(|e| format!("cannot open {path}: {e}"))?;
        let len = disk_length(&f).map_err(|e| format!("cannot read the size of {path}: {e}"))?;
        if len != o.expect_size {
            return Err(format!("refusing: {path} has {len} bytes, expected {}", o.expect_size));
        }
        for (name, view) in [("windows-cache", windows_cache_view(&f)), ("device-cache", device_cache_view(&f))] {
            match view {
                Ok(v) => println!("{name} {v}"),
                Err(e) => println!("{name} unavailable: {e}"),
            }
        }
        let mut buf = AlignedBuf::zeroed(BLOCK);
        let mut seed = 0x9e37_79b9_7f4a_7c15 ^ u64::from(o.disk);
        let mut lat = Vec::with_capacity(o.count);
        for i in 0..o.count as u64 {
            // Fresh, incompressible content for every write.
            for word in buf.chunks_exact_mut(8) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                word.copy_from_slice(&seed.to_le_bytes());
            }
            let off = o.offset + i * STRIDE;
            let t = Instant::now();
            let n = f.seek_write(&buf, off).map_err(|e| format!("write at {off} failed: {e}"))?;
            if n != BLOCK {
                return Err(format!("short write at {off}: {n} bytes"));
            }
            match o.mode {
                Mode::Flush => f.sync_all().map_err(|e| format!("flush failed: {e}"))?,
                Mode::ScsiSync => {
                    // SYNCHRONIZE CACHE(10) for the whole disk, not immediate.
                    scsi(&f, &[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], &mut [], SCSI_IOCTL_DATA_UNSPECIFIED)?;
                }
                Mode::Write | Mode::WriteThrough => {}
            }
            lat.push(t.elapsed().as_secs_f64() * 1e6);
        }
        Ok(lat)
    }
}
