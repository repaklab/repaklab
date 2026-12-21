//! Image writers: baseline 16-bit TIFF, stored-deflate 8-bit PNG (no image dependency) and the
//! box-averaged preview the `frames` PNGs use.

use std::io::{BufWriter, Write};
use std::path::Path;

use crate::frames as fr;

/// PNG previews are this factor smaller than the frame.
pub const PREVIEW: usize = 4;

/// What an exported picture says about itself (ours): the film's name and ISO (from the DX code
/// or the user's film choice) and the frame's label. Written as TIFF / EXIF tags
/// (ImageDescription, Software, ISOSpeedRatings) and XMP (dc:description, dc:subject keywords,
/// exif:ISOSpeedRatings), which photo libraries such as Lightroom read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageMeta {
    /// The film's name without the ISO, e.g. "Kodak Portra 400".
    pub film: Option<String>,
    pub iso: Option<u32>,
    /// The frame's label on the film edge, e.g. "17A".
    pub frame: Option<String>,
}

/// The software name written into exported pictures.
pub const SOFTWARE: &str = concat!("Repak Lab ", env!("CARGO_PKG_VERSION"));

impl ImageMeta {
    /// "Kodak Portra 400, ISO 400, frame 17A" (the parts that are known).
    pub fn description(&self) -> String {
        let mut p = Vec::new();
        if let Some(f) = &self.film {
            p.push(f.clone());
        }
        if let Some(i) = self.iso {
            p.push(format!("ISO {i}"));
        }
        if let Some(f) = &self.frame {
            p.push(format!("frame {f}"));
        }
        p.join(", ")
    }

    /// Keywords: the film's name and "ISO n".
    pub fn keywords(&self) -> Vec<String> {
        let mut k: Vec<String> = self.film.iter().cloned().collect();
        k.extend(self.iso.map(|i| format!("ISO {i}")));
        k
    }

    /// The XMP packet (UTF-8 XML).
    pub fn xmp(&self) -> String {
        let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
        let mut x = String::from(
            "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n  <rdf:Description rdf:about=\"\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:exif=\"http://ns.adobe.com/exif/1.0/\" xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\"",
        );
        x.push_str(&format!(" xmp:CreatorTool=\"{}\">\n", esc(SOFTWARE)));
        let d = self.description();
        if !d.is_empty() {
            x.push_str(&format!("   <dc:description><rdf:Alt><rdf:li xml:lang=\"x-default\">{}</rdf:li></rdf:Alt></dc:description>\n", esc(&d)));
        }
        let k = self.keywords();
        if !k.is_empty() {
            x.push_str("   <dc:subject><rdf:Bag>");
            for w in &k {
                x.push_str(&format!("<rdf:li>{}</rdf:li>", esc(w)));
            }
            x.push_str("</rdf:Bag></dc:subject>\n");
        }
        if let Some(i) = self.iso {
            x.push_str(&format!("   <exif:ISOSpeedRatings><rdf:Seq><rdf:li>{i}</rdf:li></rdf:Seq></exif:ISOSpeedRatings>\n"));
        }
        x.push_str("  </rdf:Description>\n </rdf:RDF>\n</x:xmpmeta>\n<?xpacket end=\"w\"?>");
        x
    }

    /// The IFD0 entries this metadata adds (ImageDescription, Software, XMP) and the EXIF IFD's
    /// (ISOSpeedRatings, ExifVersion).
    fn entries(&self, xmp_tag: bool) -> (Vec<Entry>, Vec<Entry>) {
        let mut ifd0 = Vec::new();
        let d = self.description();
        if !d.is_empty() {
            ifd0.push(Entry::ascii(270, &d));
        }
        ifd0.push(Entry::ascii(305, SOFTWARE));
        if xmp_tag {
            ifd0.push(Entry { tag: 700, ty: 1, n: 0, data: self.xmp().into_bytes() }.counted());
        }
        let mut exif = Vec::new();
        if let Some(i) = self.iso {
            exif.push(Entry::shorts(34855, &[i.min(65535) as u16]));
        }
        exif.push(Entry { tag: 36864, ty: 7, n: 4, data: b"0230".to_vec() });
        (ifd0, exif)
    }

    /// The EXIF block of a JPEG APP1 or PNG eXIf chunk: a little-endian TIFF structure with
    /// IFD0 and the EXIF IFD (no image).
    pub fn exif(&self) -> Vec<u8> {
        let (ifd0, exif) = self.entries(false);
        tiff_structure(ifd0, exif).0
    }
}

/// One TIFF IFD entry: tag, type (1 BYTE, 2 ASCII, 3 SHORT, 4 LONG, 5 RATIONAL, 7 UNDEFINED),
/// count and its value bytes (inline when 4 bytes or fewer, else stored after the IFD).
#[derive(Debug, Clone)]
struct Entry {
    tag: u16,
    ty: u16,
    n: u32,
    data: Vec<u8>,
}

impl Entry {
    fn ascii(tag: u16, s: &str) -> Entry {
        let mut data: Vec<u8> = s.bytes().map(|b| if b.is_ascii() { b } else { b'?' }).collect();
        data.push(0);
        Entry { tag, ty: 2, n: data.len() as u32, data }
    }
    fn shorts(tag: u16, v: &[u16]) -> Entry {
        Entry { tag, ty: 3, n: v.len() as u32, data: crate::bytes::u16s_to_le(v) }
    }
    fn long(tag: u16, v: u32) -> Entry {
        Entry { tag, ty: 4, n: 1, data: v.to_le_bytes().to_vec() }
    }
    fn rational(tag: u16, num: u32, den: u32) -> Entry {
        Entry { tag, ty: 5, n: 1, data: [num.to_le_bytes(), den.to_le_bytes()].concat() }
    }
    /// A BYTE entry's count from its data.
    fn counted(mut self) -> Entry {
        self.n = self.data.len() as u32;
        self
    }
}

/// A little-endian TIFF structure: header, IFD0 (`ifd0`, plus an ExifIFD pointer when `exif` is
/// not empty), the EXIF IFD, each IFD's values that do not fit inline after it. A StripOffsets
/// entry (273) in `ifd0` is set to the structure's length, where the image data follows.
/// Returns the bytes and that length.
fn tiff_structure(mut ifd0: Vec<Entry>, exif: Vec<Entry>) -> (Vec<u8>, u32) {
    if !exif.is_empty() {
        ifd0.push(Entry::long(34665, 0));
    }
    ifd0.sort_by_key(|e| e.tag);
    let size = |ifd: &[Entry]| 2 + 12 * ifd.len() as u32 + 4 + ifd.iter().filter(|e| e.data.len() > 4).map(|e| e.data.len().next_multiple_of(2) as u32).sum::<u32>();
    let off0 = 8u32;
    let off1 = off0 + size(&ifd0);
    let total = off1 + if exif.is_empty() { 0 } else { size(&exif) };
    for e in &mut ifd0 {
        match e.tag {
            34665 => e.data = off1.to_le_bytes().to_vec(),
            273 => e.data = total.to_le_bytes().to_vec(),
            _ => {}
        }
    }
    let mut out = Vec::with_capacity(total as usize);
    out.extend(b"II");
    out.extend(42u16.to_le_bytes());
    out.extend(off0.to_le_bytes());
    for (ifd, at) in [(&ifd0, off0), (&exif, off1)] {
        if ifd.is_empty() {
            continue;
        }
        let mut extra_at = at + 2 + 12 * ifd.len() as u32 + 4;
        let mut extra = Vec::new();
        out.extend((ifd.len() as u16).to_le_bytes());
        for e in ifd.iter() {
            out.extend(e.tag.to_le_bytes());
            out.extend(e.ty.to_le_bytes());
            out.extend(e.n.to_le_bytes());
            if e.data.len() <= 4 {
                let mut v = e.data.clone();
                v.resize(4, 0);
                out.extend(v);
            } else {
                out.extend(extra_at.to_le_bytes());
                extra.extend(&e.data);
                if e.data.len() % 2 == 1 {
                    extra.push(0);
                }
                extra_at += e.data.len().next_multiple_of(2) as u32;
            }
        }
        out.extend(0u32.to_le_bytes());
        out.extend(extra);
    }
    debug_assert_eq!(out.len() as u32, total);
    (out, total)
}

/// Baseline TIFF, little-endian, uncompressed 16-bit RGB, one strip; `px` pixels across the
/// 23.7 mm line set the resolution tag; `meta` adds the description, software, XMP and the
/// EXIF IFD with the ISO.
pub fn tiff16(path: &Path, w: usize, h: usize, rgb: &[u16], px: usize, meta: &ImageMeta) -> std::io::Result<()> {
    tiff16_n(path, w, h, rgb, 3, px, meta)
}

/// [`tiff16`] with one grey sample per pixel (BlackIsZero).
pub fn tiff16_grey(path: &Path, w: usize, h: usize, grey: &[u16], px: usize, meta: &ImageMeta) -> std::io::Result<()> {
    tiff16_n(path, w, h, grey, 1, px, meta)
}

fn tiff16_n(path: &Path, w: usize, h: usize, data: &[u16], n: usize, px: usize, meta: &ImageMeta) -> std::io::Result<()> {
    let f = std::fs::File::create(path)?;
    let mut o = BufWriter::with_capacity(1 << 20, f);
    let data_len = (w * h * 2 * n) as u32;
    // Pixels per inch: 2143 at Base 16 (2000 px over 23.7 mm), 1607 at Base 8.
    let ppi = (px * 25_400 / fr::LINE_HEIGHT_UM) as u32;
    let (mut ifd0, exif) = meta.entries(true);
    ifd0.extend([
        Entry::long(256, w as u32),
        Entry::long(257, h as u32),
        Entry::shorts(258, &[16, 16, 16][..n]),
        Entry::shorts(259, &[1]),
        Entry::shorts(262, &[if n == 1 { 1 } else { 2 }]),
        Entry::long(273, 0),
        Entry::shorts(277, &[n as u16]),
        Entry::long(278, h as u32),
        Entry::long(279, data_len),
        Entry::rational(282, ppi, 1),
        Entry::rational(283, ppi, 1),
        Entry::shorts(296, &[2]),
    ]);
    let (hdr, _) = tiff_structure(ifd0, exif);
    o.write_all(&hdr)?;
    for c in data.chunks(1 << 16) {
        o.write_all(&crate::bytes::u16s_to_le(c))?;
    }
    o.flush()?;
    Ok(())
}

/// An 8-bit RGB PNG with stored (uncompressed) deflate blocks; `meta` (if any) as an eXIf chunk,
/// an XMP iTXt chunk and Description / Software text chunks.
pub fn png8(f: impl Write, w: usize, h: usize, rgb: &[u8], meta: Option<&ImageMeta>) -> std::io::Result<()> {
    png8_n(f, w, h, rgb, 3, meta)
}

/// [`png8`] with one grey sample per pixel (colour type 0).
pub fn png8_grey(f: impl Write, w: usize, h: usize, grey: &[u8], meta: Option<&ImageMeta>) -> std::io::Result<()> {
    png8_n(f, w, h, grey, 1, meta)
}

/// One sample per pixel when every pixel of interleaved RGB `rgb` is neutral (R = G = B), else
/// `None`: a B&W frame without toning is written as greyscale.
pub fn neutral<T: Copy + PartialEq>(rgb: &[T]) -> Option<Vec<T>> {
    rgb.chunks_exact(3).all(|p| p[0] == p[1] && p[1] == p[2]).then(|| rgb.iter().step_by(3).copied().collect())
}

fn png8_n(f: impl Write, w: usize, h: usize, data: &[u8], n: usize, meta: Option<&ImageMeta>) -> std::io::Result<()> {
    // The filtered rows (filter byte 0, then the row), as stored deflate blocks of up to 65535
    // bytes in a zlib stream: built block by block, no copy of the whole image.
    let row = w * n + 1;
    let raw_len = h * row;
    let raw_byte = |i: usize| if i % row == 0 { 0 } else { data[(i / row) * w * n + i % row - 1] };
    let mut z = Vec::with_capacity(raw_len + raw_len / 65535 * 5 + 11);
    z.extend([0x78, 0x01]);
    let (mut a, mut b) = (1u32, 0u32);
    let blocks = raw_len.div_ceil(65535);
    for k in 0..blocks {
        let (s, e) = (k * 65535, ((k + 1) * 65535).min(raw_len));
        z.push(u8::from(k + 1 == blocks));
        let len = (e - s) as u16;
        z.extend(len.to_le_bytes());
        z.extend((!len).to_le_bytes());
        for i in s..e {
            let x = raw_byte(i);
            z.push(x);
            a = (a + x as u32) % 65521;
            b = (b + a) % 65521;
        }
    }
    z.extend(((b << 16) | a).to_be_bytes());
    let mut out = BufWriter::new(f);
    out.write_all(b"\x89PNG\r\n\x1a\n")?;
    let mut chunk = |kind: &[u8], data: &[u8]| -> std::io::Result<()> {
        out.write_all(&(data.len() as u32).to_be_bytes())?;
        let mut crc = crc32fast::Hasher::new();
        crc.update(kind);
        crc.update(data);
        out.write_all(kind)?;
        out.write_all(data)?;
        out.write_all(&crc.finalize().to_be_bytes())
    };
    let mut ihdr = Vec::new();
    ihdr.extend((w as u32).to_be_bytes());
    ihdr.extend((h as u32).to_be_bytes());
    ihdr.extend([8, if n == 1 { 0 } else { 2 }, 0, 0, 0]);
    chunk(b"IHDR", &ihdr)?;
    if let Some(m) = meta {
        chunk(b"eXIf", &m.exif())?;
        let mut t = b"XML:com.adobe.xmp\0\0\0\0\0".to_vec();
        t.extend(m.xmp().as_bytes());
        chunk(b"iTXt", &t)?;
        let d = m.description();
        if !d.is_empty() {
            chunk(b"tEXt", &[b"Description\0".as_slice(), latin1(&d).as_slice()].concat())?;
        }
        chunk(b"tEXt", &[b"Software\0".as_slice(), SOFTWARE.as_bytes()].concat())?;
    }
    chunk(b"IDAT", &z)?;
    chunk(b"IEND", &[])?;
    out.flush()
}

/// PNG tEXt is Latin-1: other characters become '?'.
fn latin1(s: &str) -> Vec<u8> {
    s.chars().map(|c| u8::try_from(c as u32).unwrap_or(b'?')).collect()
}

/// The JPEG APP1 segments for `meta`: EXIF, then XMP (each without its marker and length, as
/// `jpeg_encoder::Encoder::add_app_segment` takes them).
pub fn jpeg_app1(meta: &ImageMeta) -> [Vec<u8>; 2] {
    [
        [b"Exif\0\0".as_slice(), &meta.exif()].concat(),
        [b"http://ns.adobe.com/xap/1.0/\0".as_slice(), meta.xmp().as_bytes()].concat(),
    ]
}

/// A baseline JPEG of 8-bit `data` (`grey`: one sample per pixel, else RGB), `quality` 1..=100,
/// `dpi` (if any) in the JFIF header, `meta` (if any) as EXIF and XMP APP1 segments. Width and
/// height above 65535 are an error.
#[allow(clippy::too_many_arguments)]
pub fn jpeg8(out: impl Write, w: usize, h: usize, data: &[u8], grey: bool, quality: u8, dpi: Option<u16>, meta: Option<&ImageMeta>) -> std::io::Result<()> {
    let (Ok(w16), Ok(h16)) = (u16::try_from(w), u16::try_from(h)) else {
        return Err(std::io::Error::other(format!("{w} x {h} px is too large for JPEG")));
    };
    let mut enc = jpeg_encoder::Encoder::new(out, quality.clamp(1, 100));
    if let Some(d) = dpi {
        enc.set_density(jpeg_encoder::PixelDensity::dpi(d));
    }
    for seg in meta.map(jpeg_app1).into_iter().flatten() {
        enc.add_app_segment(1, seg).map_err(std::io::Error::other)?;
    }
    let ty = if grey { jpeg_encoder::ColorType::Luma } else { jpeg_encoder::ColorType::Rgb };
    enc.encode(data, w16, h16, ty).map_err(std::io::Error::other)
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

    /// The value (or offset) of IFD0's entry `tag` in a little-endian TIFF.
    fn tag_value(b: &[u8], tag: u16) -> u32 {
        let ifd = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
        let n = u16::from_le_bytes([b[ifd], b[ifd + 1]]) as usize;
        let e = (0..n).map(|k| ifd + 2 + 12 * k).find(|&e| u16::from_le_bytes([b[e], b[e + 1]]) == tag).expect("tag");
        u32::from_le_bytes(b[e + 8..e + 12].try_into().unwrap())
    }

    /// A neutral image is written with one sample per pixel (TIFF BlackIsZero, PNG greyscale);
    /// one tinted pixel keeps it RGB.
    #[test]
    fn neutral_images_written_grey() {
        let dir = std::env::temp_dir().join(format!("pakon-grey-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rgb: Vec<u16> = [100u16, 100, 100, 7000, 7000, 7000].to_vec();
        let g = neutral(&rgb).expect("neutral");
        assert_eq!(g, [100, 7000]);
        assert!(neutral(&[1u8, 1, 2]).is_none());
        let t = dir.join("g.tif");
        let meta = ImageMeta { film: None, iso: None, frame: None };
        tiff16_grey(&t, 2, 1, &g, 2000, &meta).unwrap();
        let b = std::fs::read(&t).unwrap();
        assert_eq!((tag_value(&b, 262) & 0xFFFF, tag_value(&b, 277) & 0xFFFF, tag_value(&b, 279)), (1, 1, 4));
        assert_eq!(&b[b.len() - 2..], &7000u16.to_le_bytes());
        let mut p = Vec::new();
        png8_grey(&mut p, 2, 1, &[10, 200], None).unwrap();
        // IHDR: bit depth 8, colour type 0.
        assert_eq!(&p[24..26], &[8, 0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tiff_and_png_have_expected_layout() {
        let dir = std::env::temp_dir().join(format!("pakon-export-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rgb16: Vec<u16> = (0..2 * 2 * 3).map(|i| i as u16 * 1000).collect();
        let t = dir.join("a.tif");
        let meta = ImageMeta { film: Some("Kodak Portra 400".into()), iso: Some(400), frame: Some("17A".into()) };
        tiff16(&t, 2, 2, &rgb16, 2000, &meta).unwrap();
        let b = std::fs::read(&t).unwrap();
        assert_eq!(&b[..4], b"II\x2a\x00");
        // Pixel data last, little-endian, where StripOffsets points.
        assert_eq!(&b[b.len() - 2..], &11000u16.to_le_bytes());
        assert_eq!(b.len() - 24, tag_value(&b, 273) as usize);
        // The description, and the EXIF IFD with ISO 400.
        let d = tag_value(&b, 270) as usize;
        assert!(b[d..].starts_with(b"Kodak Portra 400, ISO 400, frame 17A\0"));
        let exif = tag_value(&b, 34665) as usize;
        let n = u16::from_le_bytes([b[exif], b[exif + 1]]) as usize;
        let iso = (0..n).map(|k| exif + 2 + 12 * k).find(|&e| u16::from_le_bytes([b[e], b[e + 1]]) == 34855).unwrap();
        assert_eq!(u16::from_le_bytes([b[iso + 8], b[iso + 9]]), 400);
        let mut png = Vec::new();
        png8(&mut png, 2, 2, &[7u8; 12], Some(&meta)).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
        assert!(png.windows(4).any(|w| w == b"eXIf"));
        assert!(meta.xmp().contains("<rdf:li>ISO 400</rdf:li>"));
        let (pw, ph, p) = preview8(&vec![2048u16; 8 * 8 * 3], 8, 8, &(0..=255u8).collect::<Vec<_>>());
        assert_eq!((pw, ph, p.len()), (2, 2, 12));
        assert!(p.iter().all(|v| *v == 128));
        std::fs::remove_dir_all(&dir).ok();
    }
}
