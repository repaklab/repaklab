//! The zstd seekable format (facebook/zstd `contrib/seekable_format`) for the raw planes of a
//! packed roll (`strip.raw.zst`, `strip-ir.raw.zst`): independent zstd frames of a fixed number of
//! whole lines, then a skippable frame (magic 0x184D2A5E) holding the seek table: per frame its
//! compressed and decompressed size (u32 LE each, no checksums), then the footer: frame count
//! (u32 LE), descriptor byte 0, seekable magic 0x8F92EAB1 (u32 LE). Plain `zstd -d` gives back
//! the raw plane byte for byte (it skips the skippable frame). docs/design/session.md §11.13.

use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::sync::{Arc, Mutex};

const SKIPPABLE_MAGIC: u32 = 0x184D_2A5E;
const SEEKABLE_MAGIC: u32 = 0x8F92_EAB1;
/// zstd level of the planes.
pub const LEVEL: i32 = 3;
/// Lines per zstd frame (Base 16: 256 x 12 kB = 3 MB of raw data per frame).
pub const FRAME_LINES: usize = 256;
/// Decoded frames kept per plane reader.
const CACHE_FRAMES: usize = 6;

fn bad(what: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.into())
}

/// Compresses a plane into seekable frames as its bytes arrive; each finished frame goes to
/// `out` (the archive entry being written, or memory).
pub struct PlaneWriter {
    frame_bytes: usize,
    buf: Vec<u8>,
    table: Vec<(u32, u32)>,
    comp: zstd::bulk::Compressor<'static>,
    /// Raw bytes taken.
    pub raw_len: u64,
    /// Compressed bytes given out (frames and seek table).
    pub out_len: u64,
}

impl PlaneWriter {
    /// Frames of [`FRAME_LINES`] lines of `line_bytes` each.
    pub fn new(line_bytes: usize) -> io::Result<PlaneWriter> {
        Self::with_frame_bytes(line_bytes.max(1) * FRAME_LINES)
    }

    pub fn with_frame_bytes(frame_bytes: usize) -> io::Result<PlaneWriter> {
        Ok(PlaneWriter {
            frame_bytes,
            buf: Vec::with_capacity(frame_bytes),
            table: Vec::new(),
            comp: zstd::bulk::Compressor::new(LEVEL)?,
            raw_len: 0,
            out_len: 0,
        })
    }

    fn frame(&mut self, out: &mut dyn FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let c = self.comp.compress(&self.buf)?;
        self.table.push((c.len() as u32, self.buf.len() as u32));
        self.out_len += c.len() as u64;
        out(&c)?;
        self.buf.clear();
        Ok(())
    }

    /// More plane bytes (any split; frames are cut at `frame_bytes`).
    pub fn push(&mut self, mut data: &[u8], out: &mut dyn FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
        self.raw_len += data.len() as u64;
        while !data.is_empty() {
            let n = (self.frame_bytes - self.buf.len()).min(data.len());
            self.buf.extend_from_slice(&data[..n]);
            data = &data[n..];
            if self.buf.len() == self.frame_bytes {
                self.frame(out)?;
            }
        }
        Ok(())
    }

    /// The last (partial) frame and the seek table.
    pub fn finish(mut self, out: &mut dyn FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
        self.frame(out)?;
        let n = self.table.len();
        let mut t = Vec::with_capacity(8 + n * 8 + 9);
        t.extend(SKIPPABLE_MAGIC.to_le_bytes());
        t.extend(((n * 8 + 9) as u32).to_le_bytes());
        for (c, d) in &self.table {
            t.extend(c.to_le_bytes());
            t.extend(d.to_le_bytes());
        }
        t.extend((n as u32).to_le_bytes());
        t.push(0);
        t.extend(SEEKABLE_MAGIC.to_le_bytes());
        self.out_len += t.len() as u64;
        out(&t)
    }
}

/// A whole plane compressed in memory (tests, `pack`).
pub fn compress(raw: &[u8], line_bytes: usize) -> io::Result<Vec<u8>> {
    let mut v = Vec::new();
    let mut w = PlaneWriter::new(line_bytes)?;
    let mut out = |b: &[u8]| {
        v.extend_from_slice(b);
        Ok(())
    };
    w.push(raw, &mut out)?;
    w.finish(&mut out)?;
    Ok(v)
}

#[derive(Debug, Clone, Copy)]
struct Frame {
    /// Offset of the compressed frame from the start of the plane data.
    at: u64,
    csize: u32,
    /// Decompressed offset and size.
    raw_at: u64,
    dsize: u32,
}

/// Random access to a seekable plane stored at `[base, base + len)` of `file`: a byte range maps
/// to frames through the seek table and only those are decompressed (a small cache of decoded
/// frames). `&self` and thread-safe: several threads read one plane at once.
pub struct SeekReader {
    file: Arc<File>,
    base: u64,
    frames: Vec<Frame>,
    raw_len: u64,
    cache: Mutex<VecDeque<(usize, Arc<Vec<u8>>)>>,
}

impl SeekReader {
    pub fn open(file: Arc<File>, base: u64, len: u64) -> io::Result<SeekReader> {
        if len < 9 {
            return Err(bad("seekable plane too short"));
        }
        let mut foot = [0u8; 9];
        super::zip::read_at(&file, &mut foot, base + len - 9)?;
        if u32::from_le_bytes(foot[5..9].try_into().unwrap()) != SEEKABLE_MAGIC {
            return Err(bad("not a seekable zstd plane (no seek table footer)"));
        }
        let n = u32::from_le_bytes(foot[0..4].try_into().unwrap()) as u64;
        let desc = foot[4];
        let es: u64 = if desc & 0x80 != 0 { 12 } else { 8 };
        let tlen = n * es + 9 + 8;
        if tlen > len {
            return Err(bad("seek table out of range"));
        }
        let mut t = vec![0u8; tlen as usize];
        super::zip::read_at(&file, &mut t, base + len - tlen)?;
        if u32::from_le_bytes(t[0..4].try_into().unwrap()) != SKIPPABLE_MAGIC {
            return Err(bad("bad seek table frame"));
        }
        let (mut at, mut raw_at) = (0u64, 0u64);
        let mut frames = Vec::with_capacity(n as usize);
        for k in 0..n as usize {
            let i = 8 + k * es as usize;
            let csize = u32::from_le_bytes(t[i..i + 4].try_into().unwrap());
            let dsize = u32::from_le_bytes(t[i + 4..i + 8].try_into().unwrap());
            frames.push(Frame { at, csize, raw_at, dsize });
            at += csize as u64;
            raw_at += dsize as u64;
        }
        if at + tlen != len {
            return Err(bad("seek table does not match the plane's size"));
        }
        Ok(SeekReader { file, base, frames, raw_len: raw_at, cache: Mutex::new(VecDeque::new()) })
    }

    /// Decompressed length.
    pub fn len(&self) -> u64 {
        self.raw_len
    }

    pub fn is_empty(&self) -> bool {
        self.raw_len == 0
    }

    fn frame(&self, k: usize) -> io::Result<Arc<Vec<u8>>> {
        {
            let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(i) = c.iter().position(|(j, _)| *j == k) {
                let e = c.remove(i).expect("found");
                let d = e.1.clone();
                c.push_front(e);
                return Ok(d);
            }
        }
        let f = self.frames[k];
        let mut src = vec![0u8; f.csize as usize];
        super::zip::read_at(&self.file, &mut src, self.base + f.at)?;
        let d = zstd::bulk::decompress(&src, f.dsize as usize)?;
        if d.len() != f.dsize as usize {
            return Err(bad(format!("frame {k}: {} bytes, seek table says {}", d.len(), f.dsize)));
        }
        let d = Arc::new(d);
        let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        c.push_front((k, d.clone()));
        c.truncate(CACHE_FRAMES);
        Ok(d)
    }

    /// Fills `buf` from decompressed offset `at`.
    pub fn read_at(&self, buf: &mut [u8], at: u64) -> io::Result<()> {
        if at + buf.len() as u64 > self.raw_len {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let mut done = 0usize;
        // First frame holding `at` (frames are in raw order).
        let mut k = self.frames.partition_point(|f| f.raw_at + f.dsize as u64 <= at);
        while done < buf.len() {
            let f = self.frames[k];
            let d = self.frame(k)?;
            let from = (at + done as u64 - f.raw_at) as usize;
            let n = (d.len() - from).min(buf.len() - done);
            buf[done..done + n].copy_from_slice(&d[from..from + n]);
            done += n;
            k += 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plain zstd decoding (no seek table) gives the plane back, and random reads across frame
    /// boundaries match.
    #[test]
    fn seekable_round_trip() {
        let raw: Vec<u8> = (0..100_000u32).flat_map(|i| ((i * 7 % 1000) as u16).to_le_bytes()).collect();
        let z = {
            let mut v = Vec::new();
            let mut w = PlaneWriter::with_frame_bytes(30_000).unwrap();
            let mut out = |b: &[u8]| {
                v.extend_from_slice(b);
                Ok(())
            };
            w.push(&raw[..12_345], &mut out).unwrap();
            w.push(&raw[12_345..], &mut out).unwrap();
            w.finish(&mut out).unwrap();
            v
        };
        assert_eq!(zstd::stream::decode_all(&z[..]).unwrap(), raw);
        let p = std::env::temp_dir().join(format!("pakon-seek-{}.zst", std::process::id()));
        std::fs::write(&p, [&[9u8; 5][..], &z].concat()).unwrap();
        let r = SeekReader::open(Arc::new(File::open(&p).unwrap()), 5, z.len() as u64).unwrap();
        assert_eq!(r.len(), raw.len() as u64);
        for (at, n) in [(0usize, 10usize), (29_990, 20), (59_999, 70_001), (199_990, 10)] {
            let mut b = vec![0u8; n];
            r.read_at(&mut b, at as u64).unwrap();
            assert_eq!(b, raw[at..at + n]);
        }
        drop(r);
        std::fs::remove_file(&p).ok();
    }
}
