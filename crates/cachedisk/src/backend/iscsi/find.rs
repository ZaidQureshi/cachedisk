//! `nas-find`: what a NAS offers over iSCSI, for setting a drive up. It asks
//! the portal which targets it has (a discovery session), logs in to each
//! and says what its LUN 0 is: its size and serial number, and whether it
//! is blank, already a cachedisk volume (with its label), or holds other
//! data.
//!
//! It only reads, and needs no administrator rights: on every system it
//! uses cachedisk's own initiator, under the iSCSI name this computer logs in
//! with (on Windows the Windows initiator's name, which a NAS target may be
//! set to admit; on Linux and macOS cachedisk's own), with a random ISID, so
//! that it never ends a session of a running drive. The CHAP secret comes
//! on standard input, never on the command line.

use crate::admin::fmt_size;
use crate::backend::{contents_of, Contents};
use crate::json::obj;
use crate::value;
pub(crate) use iscsi_initiator::with_port as iscsi_initiator_portal;
use iscsi_initiator::{discover, Disk, DiskInfo, LoginError, LoginOptions, Session};
use std::io::{self, BufRead};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const MIB: u64 = 1 << 20;

/// A target and its LUN 0.
pub(crate) struct Found {
    pub target: String,
    pub addresses: Vec<String>,
    pub volume: Result<(DiskInfo, Contents), String>,
}

/// The iSCSI name to log in with: on Windows the Windows initiator's (or its usual form, if the initiator
/// cannot say), else the one a new drive logs in with.
pub(crate) fn initiator_name() -> String {
    #[cfg(windows)]
    {
        let known = cachedisk_engine::win::initiator_node_name().ok().filter(|n| !n.is_empty());
        known.unwrap_or_else(|| {
            let host = std::env::var("COMPUTERNAME").unwrap_or_default();
            format!("iqn.1991-05.com.microsoft:{}", host.to_ascii_lowercase())
        })
    }
    #[cfg(not(windows))]
    super::initiator::default_initiator_name(crate::names::Names::Cachedisk)
}

/// How to ask `portal` for its targets.
pub(crate) fn search(portal: &str, initiator: String, chap: Option<(String, Vec<u8>)>) -> LoginOptions {
    let mut o = LoginOptions::new(portal.trim(), "", initiator);
    o.login_timeout = Duration::from_secs(10);
    o.command_timeout = Duration::from_secs(30);
    o.chap = chap;
    o
}

fn login_problem(o: &LoginOptions, e: &LoginError) -> String {
    match e {
        LoginError::Refused { class: 2, detail: 1 } if o.chap.is_none() => {
            "the NAS asks for a CHAP user name and secret: enter the ones set on the NAS target".into()
        }
        LoginError::Refused { class: 2, detail: 1 } => {
            "the NAS refused the CHAP user name and secret (check them against the NAS target's CHAP settings)".into()
        }
        LoginError::Refused { class: 2, detail: 2 | 3 } => format!(
            "the NAS does not let this computer in: allow the initiator {} on the NAS target (on TrueNAS: the \
             target's initiator group)",
            o.initiator
        ),
        LoginError::Io(x) if matches!(x.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
            format!("no answer within {} s", o.login_timeout.as_secs())
        }
        _ => e.to_string(),
    }
}

/// Looks at LUN 0 of every target that `o.portal` offers.
pub(crate) fn find(o: &LoginOptions) -> Result<Vec<Found>, String> {
    let mut targets =
        discover(o).map_err(|e| format!("cannot ask {} for its volumes: {}", o.portal, login_problem(o, &e)))?;
    targets.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(thread::scope(|s| {
        let look = |t: &iscsi_initiator::DiscoveredTarget| {
            let to = LoginOptions { target: t.name.clone(), isid: iscsi_initiator::random_isid(), ..o.clone() };
            s.spawn(move || probe(&to))
        };
        let probes: Vec<_> = targets.iter().map(look).collect();
        let volumes = probes.into_iter().map(|p| p.join().expect("a probe panicked"));
        let found = targets.iter().cloned().zip(volumes);
        found.map(|(t, volume)| Found { target: t.name, addresses: t.addresses, volume }).collect()
    }))
}

fn probe(o: &LoginOptions) -> Result<(DiskInfo, Contents), String> {
    let s = Arc::new(Session::login(o).map_err(|e| format!("cannot log in: {}", login_problem(o, &e)))?);
    s.logout_on_drop(Duration::from_secs(2));
    let info = DiskInfo::probe(&s).map_err(|e| format!("cannot read what LUN 0 is: {e}"))?;
    let (block, size) = (info.block_size, info.size());
    if !super::usable_blocks(block) {
        return Ok((info, Contents::Other(format!("{block}-byte blocks, which cachedisk cannot use"))));
    }
    if size < 2 * MIB {
        return Ok((info, Contents::Other(format!("too small ({})", fmt_size(size)))));
    }
    let disk = Disk::with_info(s, info.clone());
    let read = |off: u64| {
        let mut b = vec![0; MIB as usize];
        disk.read(off, &mut b).map_err(|e| format!("cannot read the volume at {off}: {e}"))?;
        Ok::<_, String>(b)
    };
    let contents = contents_of(&read(0)?, &read(size - MIB)?, block as usize);
    Ok((info, contents))
}

pub fn nas_find(args: &[String]) -> Result<(), String> {
    let (mut portal, mut chap_user, mut initiator, mut as_json) = (None, None, None, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--portal" => portal = Some(value(&mut it, a)?),
            "--chap-user" => chap_user = Some(value(&mut it, a)?.to_string()),
            "--initiator" => initiator = Some(value(&mut it, a)?.to_string()),
            "--json" => as_json = true,
            _ => return Err(format!("unknown option {a:?}")),
        }
    }
    let portal = portal.ok_or("--portal ADDRESS[:PORT] is required")?;
    let initiator = initiator.unwrap_or_else(initiator_name);
    let chap = chap_user.map(|user| Ok::<_, String>((user, read_secret()?))).transpose()?;
    let o = search(portal, initiator, chap);
    let found = find(&o)?;
    if as_json {
        let volume = |f: Found| {
            let v = obj().add("target", f.target).add("addresses", f.addresses);
            match f.volume {
                Ok((info, c)) => v
                    .add("size_bytes", info.size())
                    .add("block_size", info.block_size)
                    .add("serial", info.serial)
                    .add("vendor", info.vendor)
                    .add("product", info.product)
                    .add("thin", info.unmap)
                    .add("contents", c.json()),
                Err(e) => v.add("error", e),
            }
        };
        let volumes: Vec<_> = found.into_iter().map(volume).collect();
        let out = obj().add("portal", iscsi_initiator_portal(&o.portal)).add("initiator", o.initiator);
        print!("{}", out.add("volumes", volumes).pretty());
        return Ok(());
    }
    println!("{} offers {} target(s); this computer logs in as {}.", o.portal, found.len(), o.initiator);
    for f in &found {
        match &f.volume {
            Ok((info, c)) => println!(
                "  {}: {}, serial {}, {}{}",
                f.target,
                fmt_size(info.size()),
                info.serial.as_deref().unwrap_or("?"),
                c.describe(),
                if info.unmap { "" } else { " (not thin: deleted files will not free space on the NAS)" }
            ),
            Err(e) => println!("  {}: {e}", f.target),
        }
    }
    Ok(())
}

/// The CHAP secret never comes on the command line, where others could see it.
fn read_secret() -> Result<Vec<u8>, String> {
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line).map_err(|e| format!("cannot read the CHAP secret: {e}"))?;
    match line.trim_end_matches(['\r', '\n']) {
        "" => Err("with --chap-user, the CHAP secret comes on standard input (one line)".into()),
        secret => Ok(secret.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::what_is;
    use crate::ramdisk::RamDisk;
    use cachedisk_engine::{ImageParams, MemStorage, Storage, Uuid};
    use iscsi_target::chap::ChapCredentials;
    use iscsi_target::{BlockDevice, Target, TargetConfig};
    use std::net::TcpListener;

    const SIZE: u64 = 64 << 20;

    /// One of this repository's targets serving `dev`, with CHAP.
    fn serve(dev: Arc<RamDisk>, iqn: &str, serial: &str) -> u16 {
        iscsi_target::logging::set_level(iscsi_target::logging::ERROR);
        let mut cfg = TargetConfig::new(iqn, serial);
        cfg.chap = Some(ChapCredentials { user: "tester".into(), secret: b"test-secret-0001".to_vec() });
        let target = Target::new(cfg, dev);
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || iscsi_target::serve(l, target));
        port
    }

    fn options(port: u16) -> LoginOptions {
        let mut o = LoginOptions::new(format!("127.0.0.1:{port}"), "", "iqn.2026-12.local.cachedisk.client:test");
        o.chap = Some(("tester".into(), b"test-secret-0001".to_vec()));
        o.login_timeout = Duration::from_secs(5);
        o
    }

    fn found(dev: Arc<RamDisk>) -> Found {
        let port = serve(dev, "iqn.2026-12.local.cachedisk:find", "FINDSERIAL01");
        let mut f = find(&options(port)).unwrap();
        assert_eq!(f.len(), 1);
        let f = f.remove(0);
        assert_eq!(f.target, "iqn.2026-12.local.cachedisk:find");
        assert_eq!(f.addresses.len(), 1);
        f
    }

    #[test]
    fn a_blank_volume() {
        let (info, c) = found(Arc::new(RamDisk::new(SIZE, 512, 3))).volume.unwrap();
        assert_eq!(info.size(), SIZE);
        assert_eq!(info.serial.as_deref(), Some("FINDSERIAL01"));
        assert_eq!(c, Contents::Blank);
    }

    #[test]
    fn a_cachedisk_volume() {
        // Format a volume in memory, then copy its first MiB over.
        let mem = MemStorage::new(SIZE, 512);
        let p = ImageParams {
            image_uuid: Uuid::from_random([7; 16]),
            virtual_size: None,
            label: "Games".into(),
            discard: false,
        };
        cachedisk_engine::format_image(&mem, &p).unwrap();
        let mut first = vec![0u8; 1 << 20];
        mem.read_at(0, &mut first).unwrap();
        let dev = Arc::new(RamDisk::new(SIZE, 512, 3));
        dev.write(0, &first, false).unwrap();
        match found(dev).volume.unwrap().1 {
            Contents::Cachedisk(h) => {
                assert_eq!(h.label, "Games");
                assert_eq!(h.image_uuid, p.image_uuid);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_volume_with_other_data() {
        let dev = Arc::new(RamDisk::new(SIZE, 512, 3));
        let mut boot = vec![0u8; 512];
        boot[3..11].copy_from_slice(b"NTFS    ");
        boot[510] = 0x55;
        boot[511] = 0xaa;
        dev.write(0, &boot, false).unwrap();
        assert_eq!(found(dev).volume.unwrap().1, Contents::Other("an NTFS file system".into()));
        // Data only at the end (where a GPT keeps its copy) is data too.
        let dev = Arc::new(RamDisk::new(SIZE, 512, 3));
        dev.write(SIZE / 512 - 1, &[1u8; 512], false).unwrap();
        assert_eq!(found(dev).volume.unwrap().1, Contents::Other("data".into()));
    }

    #[test]
    fn a_wrong_secret_is_explained() {
        let port = serve(Arc::new(RamDisk::new(8 << 20, 512, 3)), "iqn.2026-12.local.cachedisk:find", "X");
        let mut o = options(port);
        o.chap = Some(("tester".into(), b"wrong-secret-0001".to_vec()));
        let e = find(&o).err().unwrap();
        assert!(e.contains("refused the CHAP user name and secret"), "{e}");
    }

    #[test]
    fn a_missing_secret_is_explained() {
        let port = serve(Arc::new(RamDisk::new(8 << 20, 512, 3)), "iqn.2026-12.local.cachedisk:find", "X");
        let mut o = options(port);
        o.chap = None;
        let why = match find(&o) {
            Err(e) => e,
            Ok(f) => format!("{:?}", f[0].volume),
        };
        assert!(why.contains("the NAS asks for a CHAP user name and secret"), "{why}");
    }

    #[test]
    fn guesses() {
        let mut b = vec![0u8; 1 << 20];
        assert_eq!(what_is(&b, 512), "data");
        b[512..520].copy_from_slice(b"EFI PART");
        assert_eq!(what_is(&b, 512), "a GPT partition table");
        let mut b = vec![0u8; 1 << 20];
        b[1024 + 56] = 0x53;
        b[1024 + 57] = 0xef;
        assert_eq!(what_is(&b, 4096), "an ext2, ext3 or ext4 file system");
        assert_eq!(iscsi_initiator_portal("nas.lan"), "nas.lan:3260");
        assert_eq!(iscsi_initiator_portal("fd00::6"), "[fd00::6]:3260");
    }
}
