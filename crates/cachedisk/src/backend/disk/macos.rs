//! The disk backend on macOS: the disk registry (`diskutil info`) finds the
//! partition by its unique GUID, the partition is opened through its raw
//! node with an exclusive lock that keeps out even readers, and checked in
//! its disk's own partition table. A drive on macOS is set up by hand.

use super::gpt::{self, Guid};
use super::{Held, Opened, PARTITION_TYPE};
use crate::admin::fmt_size;
use cachedisk_engine::align::AlignedBuf;
use cachedisk_engine::{unix, IoMode, Storage};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::process::Command;
use std::sync::Arc;

/// What `diskutil info -plist` says about a partition.
#[derive(Debug, Default, PartialEq, Eq)]
struct Info {
    /// `disk4s2`.
    id: String,
    /// `disk4`.
    whole: String,
    /// The partition type, as diskutil shows it.
    content: String,
    media: String,
    bus: String,
    solid_state: Option<bool>,
}

/// The value of `key` in a plist that diskutil wrote: a string, an integer
/// or true and false.
fn plist(text: &str, key: &str) -> Option<String> {
    let tag = format!("<key>{key}</key>");
    let rest = text[text.find(&tag)? + tag.len()..].trim_start();
    if rest.starts_with("<true/>") {
        return Some("true".into());
    }
    if rest.starts_with("<false/>") {
        return Some("false".into());
    }
    let open = rest.strip_prefix('<')?;
    let name = &open[..open.find('>')?];
    let body = &open[name.len() + 1..];
    let value = &body[..body.find(&format!("</{name}>"))?];
    Some(
        value
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&"),
    )
}

fn parse_info(text: &str) -> Info {
    let get = |k: &str| plist(text, k).unwrap_or_default();
    Info {
        id: get("DeviceIdentifier"),
        whole: get("ParentWholeDisk"),
        content: get("Content"),
        media: get("MediaName"),
        bus: get("BusProtocol"),
        solid_state: plist(text, "SolidState").map(|v| v == "true"),
    }
}

fn info(id: Guid) -> Result<Info, String> {
    let out = Command::new("/usr/sbin/diskutil")
        .args(["info", "-plist", &id.to_string()])
        .output()
        .map_err(|e| format!("cannot run diskutil: {e}"))?;
    if !out.status.success() {
        return Err(format!("no partition has the GUID {id} (is its disk attached?)"));
    }
    let i = parse_info(&String::from_utf8_lossy(&out.stdout));
    let well_formed = |s: &str| s.starts_with("disk") && s[4..].chars().all(|c| c.is_ascii_alphanumeric());
    if !well_formed(&i.id) || !well_formed(&i.whole) || i.id == i.whole {
        return Err(format!("diskutil does not show the partition {id} as a partition of a disk"));
    }
    Ok(i)
}

pub(super) fn open(id: Guid, io: IoMode) -> Result<Opened, String> {
    open_with(id, io, None)
}

/// As [`open`], with the handle this process may hold on the partition
/// still: a new handle on its open file, if it is still the partition's.
pub(super) fn open_with(id: Guid, _io: IoMode, held: Option<&Held>) -> Result<Opened, String> {
    let i = info(id)?;
    let node = format!("/dev/r{}", i.id);
    // Exclusive from here on: nothing else reads or writes it while the
    // checks run.
    let trim = i.solid_state != Some(false);
    // Where the partition starts, as its driver says: compared below with
    // the whole disk's table.
    let (storage, base, same) = match held.and_then(|h| Some((h.again(node.as_ref())?, h.base?))) {
        Some((s, base)) => (s, base, true),
        None => {
            let part = unix::open_partition(node.as_ref(), trim).map_err(|e| format!("cannot open {node}: {e}"))?;
            let base = part.base.ok_or_else(|| format!("{node}: its driver does not say where it starts"))?;
            (part.storage, base, false)
        }
    };
    let whole = format!("/dev/r{}", i.whole);
    let f = File::open(&whole).map_err(|e| format!("cannot read {whole}: {e}"))?;
    let (size, sector) = unix::block_device_size(&f).map_err(|e| format!("{whole}: {e}"))?;
    let table = gpt::read(sector as u64, size, &mut |off, buf| {
        // A raw node takes whole sectors into aligned memory.
        let mut b = AlignedBuf::zeroed(buf.len());
        f.read_exact_at(&mut b, off)?;
        buf.copy_from_slice(&b);
        Ok(())
    })
    .map_err(|e| format!("{whole}: {e}"))?;
    let e = table.entries.iter().find(|e| e.id == id).ok_or_else(|| {
        format!("the partition table of {whole} does not list the partition {id} that diskutil shows: refusing it")
    })?;
    if e.type_guid != PARTITION_TYPE {
        return Err(format!(
            "the partition {id} ({node}) is not of cachedisk's type: its type is {}. A drive's partition always is, \
             so it holds something else: refusing it",
            e.type_guid
        ));
    }
    if e.range(sector as u64) != (base, storage.size()) {
        return Err(format!(
            "the partition table of {whole} places the partition {id} elsewhere than {node} is: refusing it"
        ));
    }
    let kind = match i.solid_state {
        Some(true) => "SSD",
        Some(false) => "hard disk",
        None => "disk",
    };
    let desc = format!(
        "{node}, on {} ({}{kind}), {}, {}-byte sectors{}",
        i.whole,
        [i.media.as_str(), i.bus.as_str()]
            .iter()
            .filter(|s| !s.is_empty())
            .map(|s| format!("{s} "))
            .collect::<String>(),
        fmt_size(storage.size()),
        storage.sector_size(),
        if same { ", on the open file this process held" } else { "" }
    );
    let file = Arc::new(storage);
    let held = Held::new(&file, node.as_ref(), true, Some(base));
    Ok(Opened { storage: file, desc, rotational: i.solid_state.map(|s| !s), held })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_diskutil_says() {
        let text = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
	<key>BusProtocol</key>
	<string>Disk Image</string>
	<key>Content</key>
	<string>1CBECC3D-430E-450E-B7CC-65076847DD58</string>
	<key>DeviceIdentifier</key>
	<string>disk5s2</string>
	<key>MediaName</key>
	<string>Tom &amp; Jerry's</string>
	<key>ParentWholeDisk</key>
	<string>disk5</string>
	<key>SolidState</key>
	<false/>
	<key>Size</key>
	<integer>256000000</integer>
</dict>
</plist>"#;
        let i = parse_info(text);
        assert_eq!(
            i,
            Info {
                id: "disk5s2".into(),
                whole: "disk5".into(),
                content: PARTITION_TYPE.to_string(),
                media: "Tom & Jerry's".into(),
                bus: "Disk Image".into(),
                solid_state: Some(false),
            }
        );
        assert_eq!(plist(text, "Size").as_deref(), Some("256000000"));
        assert_eq!(plist(text, "Missing"), None);
    }
}
