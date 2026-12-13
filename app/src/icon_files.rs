//! The icon as files, for the Linux packages: an icon theme takes pictures,
//! not code. [`write_theme`] writes the PNG sizes and the SVG as a hicolor
//! theme lays them out.
//!
//! The PNG files are 8-bit RGBA and uncompressed (zlib's stored blocks),
//! which every PNG reader takes; the packages compress them.

use crate::icon;
use std::io;
use std::path::Path;

/// The sizes the packages install, besides the SVG.
pub const SIZES: [u32; 7] = [16, 24, 32, 48, 64, 128, 256];

/// Writes `DIR/NxN/apps/NAME.png` for each of [`SIZES`] and
/// `DIR/scalable/apps/NAME.svg`.
pub fn write_theme(dir: &Path, name: &str) -> io::Result<()> {
    for size in SIZES {
        let d = dir.join(format!("{size}x{size}/apps"));
        std::fs::create_dir_all(&d)?;
        let i = icon::app(size);
        std::fs::write(d.join(format!("{name}.png")), png(i.size, &i.rgba))?;
    }
    let d = dir.join("scalable/apps");
    std::fs::create_dir_all(&d)?;
    std::fs::write(d.join(format!("{name}.svg")), icon::svg())
}

/// A square PNG of `size` pixels from RGBA pixels, row by row from the top.
pub fn png(size: u32, rgba: &[u8]) -> Vec<u8> {
    assert_eq!(rgba.len(), size as usize * size as usize * 4, "not {size} by {size} RGBA pixels");
    // Each row starts with its filter: 0, none.
    let mut raw = Vec::with_capacity(rgba.len() + size as usize);
    for row in rgba.chunks(size as usize * 4) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    // zlib: deflate with a 32 KiB window, then stored blocks of 65535
    // bytes at most, then the Adler-32 of the data.
    let mut z = vec![0x78, 0x01];
    let mut blocks = raw.chunks(0xFFFF).peekable();
    while let Some(b) = blocks.next() {
        z.push(u8::from(blocks.peek().is_none()));
        let n = b.len() as u16;
        z.extend_from_slice(&n.to_le_bytes());
        z.extend_from_slice(&(!n).to_le_bytes());
        z.extend_from_slice(b);
    }
    z.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&size.to_be_bytes());
    header.extend_from_slice(&size.to_be_bytes());
    // 8 bits a channel, RGBA, deflate, adaptive filters, not interlaced.
    header.extend_from_slice(&[8, 6, 0, 0, 0]);
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
    }
    !c
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + u32::from(x)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums() {
        // The values zlib gives.
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
    }

    #[test]
    fn the_files_are_the_icon() {
        let dir = std::env::temp_dir().join(format!("cachedisk-app-icons-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_theme(&dir, "io.example.test").unwrap();
        for size in SIZES {
            let file = std::fs::read(dir.join(format!("{size}x{size}/apps/io.example.test.png"))).unwrap();
            let read = image::load_from_memory_with_format(&file, image::ImageFormat::Png).unwrap().to_rgba8();
            assert_eq!((read.width(), read.height()), (size, size));
            assert!(read.as_raw() == &icon::app(size).rgba, "the {size} px picture is not the icon");
        }
        let svg = std::fs::read_to_string(dir.join("scalable/apps/io.example.test.svg")).unwrap();
        assert_eq!(svg, icon::svg());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_picture_bigger_than_one_stored_block() {
        // 256 px rows make 262 400 bytes: five stored blocks.
        let rgba: Vec<u8> = (0..256 * 256 * 4).map(|i| (i % 251) as u8).collect();
        let read = image::load_from_memory_with_format(&png(256, &rgba), image::ImageFormat::Png).unwrap();
        assert!(read.to_rgba8().as_raw() == &rgba);
    }
}
