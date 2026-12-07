//! Image writers: baseline 16-bit TIFF, stored-deflate 8-bit PNG (no image dependency) and the
//! box-averaged preview the `frames` PNGs use.

use std::io::{BufWriter, Write};
use std::path::Path;

use crate::eeprom;
use crate::frames as fr;

/// PNG previews are this factor smaller than the frame.
pub const PREVIEW: usize = 4;

/// Baseline TIFF, little-endian, uncompressed 16-bit RGB, one strip; `px` pixels across the
/// 23.7 mm line set the resolution tag.
pub fn tiff16(path: &Path, w: usize, h: usize, rgb: &[u16], px: usize) -> std::io::Result<()> {
    let f = std::fs::File::create(path)?;
    let mut o = BufWriter::with_capacity(1 << 20, f);
    let data_len = (w * h * 6) as u32;
    let entries: u16 = 12;
    let ifd = 8u32;
    let extra = ifd + 2 + entries as u32 * 12 + 4;
    let bps_at = extra;
    let xres_at = extra + 6;
    let yres_at = xres_at + 8;
    let data_at = yres_at + 8;
    let mut hdr = Vec::new();
    hdr.extend(b"II");
    hdr.extend(42u16.to_le_bytes());
    hdr.extend(ifd.to_le_bytes());
    hdr.extend(entries.to_le_bytes());
    let mut tag = |t: u16, ty: u16, n: u32, v: u32| {
        hdr.extend(t.to_le_bytes());
        hdr.extend(ty.to_le_bytes());
        hdr.extend(n.to_le_bytes());
        if ty == 3 && n == 1 {
            hdr.extend((v as u16).to_le_bytes());
            hdr.extend(0u16.to_le_bytes());
        } else {
            hdr.extend(v.to_le_bytes());
        }
    };
    tag(256, 4, 1, w as u32);
    tag(257, 4, 1, h as u32);
    tag(258, 3, 3, bps_at);
    tag(259, 3, 1, 1);
    tag(262, 3, 1, 2);
    tag(273, 4, 1, data_at);
    tag(277, 3, 1, 3);
    tag(278, 4, 1, h as u32);
    tag(279, 4, 1, data_len);
    tag(282, 5, 1, xres_at);
    tag(283, 5, 1, yres_at);
    tag(296, 3, 1, 2);
    hdr.extend(0u32.to_le_bytes());
    for _ in 0..3 {
        hdr.extend(16u16.to_le_bytes());
    }
    // Pixels per inch: 2143 at Base 16 (2000 px over 23.7 mm), 1607 at Base 8.
    let ppi = (px * 25_400 / fr::LINE_HEIGHT_UM) as u32;
    for _ in 0..2 {
        hdr.extend(ppi.to_le_bytes());
        hdr.extend(1u32.to_le_bytes());
    }
    debug_assert_eq!(hdr.len() as u32, data_at);
    o.write_all(&hdr)?;
    let mut b = Vec::with_capacity(rgb.len() * 2);
    for v in rgb {
        b.extend(v.to_le_bytes());
    }
    o.write_all(&b)?;
    o.flush()?;
    Ok(())
}

/// An 8-bit RGB PNG with stored (uncompressed) deflate blocks.
pub fn png8(f: impl Write, w: usize, h: usize, rgb: &[u8]) -> std::io::Result<()> {
    let mut z = vec![0x78, 0x01];
    let mut raw = Vec::with_capacity(h * (w * 3 + 1));
    for y in 0..h {
        raw.push(0);
        raw.extend_from_slice(&rgb[y * w * 3..(y + 1) * w * 3]);
    }
    let blocks: Vec<&[u8]> = raw.chunks(65535).collect();
    for (i, b) in blocks.iter().enumerate() {
        z.push(u8::from(i + 1 == blocks.len()));
        let n = b.len() as u16;
        z.extend(n.to_le_bytes());
        z.extend((!n).to_le_bytes());
        z.extend_from_slice(b);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for x in &raw {
        a = (a + *x as u32) % 65521;
        b = (b + a) % 65521;
    }
    z.extend(((b << 16) | a).to_be_bytes());
    let mut out = BufWriter::new(f);
    out.write_all(b"\x89PNG\r\n\x1a\n")?;
    let mut chunk = |kind: &[u8], data: &[u8]| -> std::io::Result<()> {
        out.write_all(&(data.len() as u32).to_be_bytes())?;
        let mut c = kind.to_vec();
        c.extend_from_slice(data);
        out.write_all(&c)?;
        out.write_all(&eeprom::crc32(&c).to_be_bytes())
    };
    let mut ihdr = Vec::new();
    ihdr.extend((w as u32).to_be_bytes());
    ihdr.extend((h as u32).to_be_bytes());
    ihdr.extend([8, 2, 0, 0, 0]);
    chunk(b"IHDR", &ihdr)?;
    chunk(b"IDAT", &z)?;
    chunk(b"IEND", &[])?;
    out.flush()
}

/// The preview of a 16-bit RGB frame: [`PREVIEW`] × [`PREVIEW`] box average of the display
/// values, then `lut8` (indexed by value >> 4). Returns `(width, height, rgb8)`.
pub fn preview8(img16: &[u16], w: usize, h: usize, lut8: &[u8]) -> (usize, usize, Vec<u8>) {
    let (pw, ph) = (w / PREVIEW, h / PREVIEW);
    let mut rgb = vec![0u8; pw * ph * 3];
    for y in 0..ph {
        for x in 0..pw {
            for c in 0..3 {
                let mut s = 0u32;
                for dy in 0..PREVIEW {
                    for dx in 0..PREVIEW {
                        s += img16[((y * PREVIEW + dy) * w + x * PREVIEW + dx) * 3 + c] as u32;
                    }
                }
                let v = (s / (PREVIEW * PREVIEW) as u32) as usize;
                rgb[(y * pw + x) * 3 + c] = lut8[v >> 4];
            }
        }
    }
    (pw, ph, rgb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiff_and_png_have_expected_layout() {
        let dir = std::env::temp_dir().join(format!("pakon-export-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rgb16: Vec<u16> = (0..2 * 2 * 3).map(|i| i as u16 * 1000).collect();
        let t = dir.join("a.tif");
        tiff16(&t, 2, 2, &rgb16, 2000).unwrap();
        let b = std::fs::read(&t).unwrap();
        assert_eq!(&b[..4], b"II\x2a\x00");
        // Pixel data last, little-endian.
        assert_eq!(&b[b.len() - 2..], &11000u16.to_le_bytes());
        let mut png = Vec::new();
        png8(&mut png, 2, 2, &[7u8; 12]).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
        let (pw, ph, p) = preview8(&vec![2048u16; 8 * 8 * 3], 8, 8, &(0..=255u8).collect::<Vec<_>>());
        assert_eq!((pw, ph, p.len()), (2, 2, 12));
        assert!(p.iter().all(|v| *v == 128));
        std::fs::remove_dir_all(&dir).ok();
    }
}
