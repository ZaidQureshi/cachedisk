//! A Windows resource file (`.res`) with cachedisk's icon and a program's
//! version information, which the linker puts in `cachedisk-app.exe` and
//! `cachedisk.exe`: the Start menu, the taskbar, File Explorer and Installed
//! apps show that icon, and Task Manager, notifications and the permission
//! prompt that description. The build scripts (crates/cachedisk/build.rs and
//! app/build.rs) write it, so no resource compiler is needed.
//!
//! The format: <https://learn.microsoft.com/windows/win32/menurc/resourceheader>,
//! `RT_GROUP_ICON` (`GRPICONDIR`) and `VS_VERSIONINFO`.

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
/// English (United States), as the version information's string table says.
const LANGUAGE: u16 = 0x0409;
/// Code page 1200: UTF-16.
const CODE_PAGE: u16 = 0x04B0;

/// What the version information says.
pub struct Version<'a> {
    /// `0.1.0`.
    pub version: &'a str,
    /// What Task Manager and notifications call the program.
    pub description: &'a str,
    pub product: &'a str,
    pub file_name: &'a str,
}

/// The `.res` file: each image of the icon (its size and RGBA pixels, not
/// premultiplied), their group, and the version information.
pub fn res(images: &[(u32, Vec<u8>)], v: &Version) -> Vec<u8> {
    let mut out = Vec::new();
    // An empty resource first: what says this is a 32-bit .res file.
    resource(&mut out, 0, 0, 0, 0, &[]);
    let mut group = Vec::new();
    for x in [0u16, 1, images.len() as u16] {
        group.extend(x.to_le_bytes());
    }
    for (i, (size, rgba)) in images.iter().enumerate() {
        let image = dib(*size, rgba);
        let id = i as u16 + 1;
        resource(&mut out, RT_ICON, id, 0x1010, LANGUAGE, &image);
        // 0 stands for 256.
        let side = if *size >= 256 { 0 } else { *size as u8 };
        group.extend([side, side, 0, 0]);
        group.extend(1u16.to_le_bytes());
        group.extend(32u16.to_le_bytes());
        group.extend((image.len() as u32).to_le_bytes());
        group.extend(id.to_le_bytes());
    }
    resource(&mut out, RT_GROUP_ICON, 1, 0x1030, LANGUAGE, &group);
    resource(&mut out, RT_VERSION, 1, 0x0030, LANGUAGE, &version_info(v));
    out
}

/// One resource: its header (with a number for its type and one for its
/// name), then its data, padded to 4 bytes.
fn resource(out: &mut Vec<u8>, kind: u16, name: u16, flags: u16, language: u16, data: &[u8]) {
    out.extend((data.len() as u32).to_le_bytes());
    // The header's size: these 32 bytes.
    out.extend(32u32.to_le_bytes());
    for x in [0xFFFF, kind, 0xFFFF, name] {
        out.extend(x.to_le_bytes());
    }
    // Data version, flags, language, version, characteristics.
    out.extend(0u32.to_le_bytes());
    out.extend(flags.to_le_bytes());
    out.extend(language.to_le_bytes());
    out.extend(0u32.to_le_bytes());
    out.extend(0u32.to_le_bytes());
    out.extend(data);
    pad(out);
}

fn pad(out: &mut Vec<u8>) {
    out.resize(out.len().div_ceil(4) * 4, 0);
}

/// An icon image as Windows keeps it: a bitmap header (twice the height:
/// the image, then its mask), the BGRA rows from the bottom up, then the
/// 1-bit mask, where 1 is transparent.
fn dib(size: u32, rgba: &[u8]) -> Vec<u8> {
    let s = size as usize;
    let mask_row = s.div_ceil(32) * 4;
    let mut out = Vec::with_capacity(40 + s * s * 4 + mask_row * s);
    out.extend(40u32.to_le_bytes());
    out.extend((size as i32).to_le_bytes());
    out.extend((size as i32 * 2).to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(32u16.to_le_bytes());
    // Not compressed, its size, then nothing on resolution or colours.
    out.extend(0u32.to_le_bytes());
    out.extend(((s * s * 4 + mask_row * s) as u32).to_le_bytes());
    out.extend([0u8; 16]);
    for y in (0..s).rev() {
        for p in rgba[y * s * 4..(y + 1) * s * 4].chunks_exact(4) {
            out.extend([p[2], p[1], p[0], p[3]]);
        }
    }
    for y in (0..s).rev() {
        let mut row = vec![0u8; mask_row];
        for x in 0..s {
            if rgba[(y * s + x) * 4 + 3] == 0 {
                row[x / 8] |= 0x80 >> (x % 8);
            }
        }
        out.extend(row);
    }
    out
}

/// A block's value.
enum Value<'a> {
    None,
    Text(&'a str),
    Binary(&'a [u8]),
}

/// A block of version information: its length, its value's length (in
/// characters, for text), whether the value is text, its key, then its value
/// and its children, each starting on a 4-byte boundary.
fn block(key: &str, value: Value, children: &[Vec<u8>]) -> Vec<u8> {
    let (bytes, value_len, text): (Vec<u8>, u16, u16) = match value {
        Value::None => (Vec::new(), 0, 1),
        Value::Text(t) => {
            let units: Vec<u16> = t.encode_utf16().chain(Some(0)).collect();
            (units.iter().flat_map(|u| u.to_le_bytes()).collect(), units.len() as u16, 1)
        }
        Value::Binary(b) => (b.to_vec(), b.len() as u16, 0),
    };
    let mut out = vec![0, 0];
    out.extend(value_len.to_le_bytes());
    out.extend(text.to_le_bytes());
    out.extend(key.encode_utf16().chain(Some(0)).flat_map(|u| u.to_le_bytes()));
    pad(&mut out);
    out.extend(bytes);
    for c in children {
        pad(&mut out);
        out.extend(c);
    }
    let len = out.len() as u16;
    out[..2].copy_from_slice(&len.to_le_bytes());
    out
}

/// `VS_VERSIONINFO`: the fixed part (versions as numbers, an application
/// for Windows), the strings in English, and the language they are in.
fn version_info(v: &Version) -> Vec<u8> {
    let mut n = v.version.split(|c: char| !c.is_ascii_digit()).filter_map(|p| p.parse::<u16>().ok());
    let mut part = || n.next().unwrap_or(0) as u32;
    let (a, b, c, d) = (part(), part(), part(), part());
    let (ms, ls) = (a << 16 | b, c << 16 | d);
    let mut fixed = Vec::new();
    // Signature, structure version, file and product versions, which flags
    // are valid, the flags, VOS_NT_WINDOWS32, VFT_APP, no subtype, no date.
    for x in [0xFEEF_04BDu32, 0x0001_0000, ms, ls, ms, ls, 0x3F, 0, 0x0004_0004, 1, 0, 0, 0] {
        fixed.extend(x.to_le_bytes());
    }
    let strings: Vec<Vec<u8>> = [
        ("FileDescription", v.description),
        ("FileVersion", v.version),
        ("InternalName", v.file_name.trim_end_matches(".exe")),
        ("OriginalFilename", v.file_name),
        ("ProductName", v.product),
        ("ProductVersion", v.version),
    ]
    .iter()
    .map(|(k, s)| block(k, Value::Text(s), &[]))
    .collect();
    let table = block(&format!("{LANGUAGE:04X}{CODE_PAGE:04X}"), Value::None, &strings);
    let string_info = block("StringFileInfo", Value::None, &[table]);
    let translation = [LANGUAGE.to_le_bytes(), CODE_PAGE.to_le_bytes()].concat();
    let var_info = block("VarFileInfo", Value::None, &[block("Translation", Value::Binary(&translation), &[])]);
    block("VS_VERSION_INFO", Value::Binary(&fixed), &[string_info, var_info])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u16_at(b: &[u8], at: usize) -> u16 {
        u16::from_le_bytes([b[at], b[at + 1]])
    }

    fn u32_at(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    /// The resources of a .res file: (type, name, data).
    fn read(res: &[u8]) -> Vec<(u16, u16, &[u8])> {
        let mut out = Vec::new();
        let mut at = 0;
        while at < res.len() {
            let (size, header) = (u32_at(res, at) as usize, u32_at(res, at + 4) as usize);
            assert_eq!(header, 32);
            assert_eq!((u16_at(res, at + 8), u16_at(res, at + 12)), (0xFFFF, 0xFFFF));
            out.push((u16_at(res, at + 10), u16_at(res, at + 14), &res[at + 32..at + 32 + size]));
            at += (32 + size).div_ceil(4) * 4;
        }
        assert_eq!(at, res.len());
        out
    }

    const V: Version =
        Version { version: "0.1.0", description: "cachedisk", product: "cachedisk", file_name: "cachedisk-app.exe" };

    #[test]
    fn the_res_file_holds_the_icon_group_and_version() {
        // A 2 x 2 icon: one clear pixel, three of colours; and a 256 one.
        let small = vec![1, 2, 3, 255, 4, 5, 6, 255, 0, 0, 0, 0, 7, 8, 9, 128];
        let big = vec![9; 256 * 256 * 4];
        let r = res(&[(2, small), (256, big)], &V);
        let list = read(&r);
        let kinds: Vec<(u16, u16)> = list.iter().map(|(k, n, _)| (*k, *n)).collect();
        assert_eq!(kinds, [(0, 0), (RT_ICON, 1), (RT_ICON, 2), (RT_GROUP_ICON, 1), (RT_VERSION, 1)]);

        let image = list[1].2;
        assert_eq!((u32_at(image, 0), u32_at(image, 4), u32_at(image, 8)), (40, 2, 4));
        // The bottom row first, in BGRA: (0 0 0 0) then (7 8 9 128).
        assert_eq!(&image[40..48], &[0, 0, 0, 0, 9, 8, 7, 128]);
        assert_eq!(&image[48..56], &[3, 2, 1, 255, 6, 5, 4, 255]);
        // The mask, bottom row first: the clear pixel is the first.
        assert_eq!(&image[56..64], &[0x80, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(image.len(), 64);

        let group = list[3].2;
        assert_eq!((u16_at(group, 0), u16_at(group, 2), u16_at(group, 4)), (0, 1, 2));
        assert_eq!(group.len(), 6 + 2 * 14);
        // The first entry: 2 x 2, 32 bits, its size, its number.
        assert_eq!(&group[6..10], &[2, 2, 0, 0]);
        assert_eq!((u16_at(group, 10), u16_at(group, 12)), (1, 32));
        assert_eq!((u32_at(group, 14), u16_at(group, 18)), (64, 1));
        // The second: 256 is written 0.
        assert_eq!(&group[20..22], &[0, 0]);
        assert_eq!(u32_at(group, 28) as usize, list[2].2.len());
        assert_eq!(u16_at(group, 32), 2);
    }

    /// A block of version information read back.
    struct Node {
        key: String,
        value: Vec<u8>,
        text: bool,
        children: Vec<Node>,
    }

    fn parse(b: &[u8]) -> Node {
        let (len, value_len, text) = (u16_at(b, 0) as usize, u16_at(b, 2) as usize, u16_at(b, 4) == 1);
        let mut at = 6;
        let mut key = Vec::new();
        loop {
            let u = u16_at(b, at);
            at += 2;
            if u == 0 {
                break;
            }
            key.push(u);
        }
        at = at.div_ceil(4) * 4;
        let bytes = if text { value_len * 2 } else { value_len };
        let value = b[at..at + bytes].to_vec();
        at += bytes;
        let mut children = Vec::new();
        loop {
            at = at.div_ceil(4) * 4;
            if at >= len {
                break;
            }
            let child = u16_at(b, at) as usize;
            assert!(at + child <= len, "a child within its parent");
            children.push(parse(&b[at..at + child]));
            at += child;
        }
        Node { key: String::from_utf16(&key).unwrap(), value, text, children }
    }

    fn utf16(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
    }

    #[test]
    fn the_version_information_reads_back() {
        let v = version_info(&Version { version: "1.2.3", ..V });
        assert_eq!(u16_at(&v, 0) as usize, v.len());
        let root = parse(&v);
        assert_eq!(root.key, "VS_VERSION_INFO");
        assert!(!root.text);
        assert_eq!(root.value.len(), 52);
        assert_eq!(u32_at(&root.value, 0), 0xFEEF_04BD);
        assert_eq!((u32_at(&root.value, 8), u32_at(&root.value, 12)), (1 << 16 | 2, 3 << 16));
        let keys: Vec<&str> = root.children.iter().map(|c| c.key.as_str()).collect();
        assert_eq!(keys, ["StringFileInfo", "VarFileInfo"]);
        let table = &root.children[0].children[0];
        assert_eq!(table.key, "040904B0");
        let strings: Vec<(&str, Vec<u8>)> = table.children.iter().map(|c| (c.key.as_str(), c.value.clone())).collect();
        assert_eq!(strings[0], ("FileDescription", utf16("cachedisk\0")));
        assert_eq!(strings[1], ("FileVersion", utf16("1.2.3\0")));
        assert_eq!(strings[3], ("OriginalFilename", utf16("cachedisk-app.exe\0")));
        assert_eq!(strings.len(), 6);
        assert!(table.children.iter().all(|c| c.text));
        let translation = &root.children[1].children[0];
        assert_eq!(translation.key, "Translation");
        assert_eq!(translation.value, [0x09, 0x04, 0xB0, 0x04]);
        assert!(!translation.text);
    }
}
