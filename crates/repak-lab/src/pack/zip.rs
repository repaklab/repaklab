//! A minimal ZIP64 reader and append-update writer for packed rolls (`.fx35`,
//! docs/design/session.md §11.13): stored entries only (method 0), CRC-32, UTF-8 names with `/`,
//! ZIP64 extra fields, ZIP64 end-of-central-directory record and locator always written.
//!
//! Layout written (what Info-ZIP's `zip` and Python's `zipfile` write for large members):
//! - local header: the 32-bit sizes are 0xFFFFFFFF and a ZIP64 extra field (id 0x0001) holds
//!   both sizes; CRC and sizes are patched in place once a streamed entry is complete (no data
//!   descriptors);
//! - central directory: real 32-bit values where they fit, else 0xFFFFFFFF with the value in the
//!   ZIP64 extra field (in the order uncompressed size, compressed size, local header offset);
//! - then the ZIP64 end record, its locator and the classic end record.
//!
//! Append-update ([`Writer::append`]): new entries are written where the old central directory
//! began, then a new central directory follows them. An entry written again under the same name
//! replaces the old one in the directory; its old bytes stay in the file as dead space.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const LOCAL_SIG: u32 = 0x0403_4b50;
const CENTRAL_SIG: u32 = 0x0201_4b50;
const EOCD_SIG: u32 = 0x0605_4b50;
const EOCD64_SIG: u32 = 0x0606_4b50;
const LOCATOR_SIG: u32 = 0x0706_4b50;
/// Version 4.5: ZIP64.
const VERSION: u16 = 45;
/// General purpose flag bit 11: names are UTF-8.
const UTF8: u16 = 0x0800;
const MAX32: u64 = 0xFFFF_FFFF;

/// One stored entry of the central directory.
#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub crc: u32,
    /// Bytes (stored: compressed = uncompressed).
    pub size: u64,
    /// Offset of the local header.
    pub header: u64,
    /// Offset of the data (after the local header, its name and extra field).
    pub data: u64,
    time: u16,
    date: u16,
}

fn bad(what: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.into())
}

/// Fills `buf` from `f` at `at` (positional, no shared cursor).
pub(crate) fn read_at(f: &File, buf: &mut [u8], at: u64) -> io::Result<()> {
    let mut done = 0usize;
    while done < buf.len() {
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(f, &mut buf[done..], at + done as u64)?;
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(f, &mut buf[done..], at + done as u64)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        done += n;
    }
    Ok(())
}

fn write_at(f: &File, buf: &[u8], at: u64) -> io::Result<()> {
    let mut done = 0usize;
    while done < buf.len() {
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::write_at(f, &buf[done..], at + done as u64)?;
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_write(f, &buf[done..], at + done as u64)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        done += n;
    }
    Ok(())
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}
fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}

/// An opened archive: its file (shared, read positionally) and central directory.
pub struct Archive {
    pub path: PathBuf,
    file: Arc<File>,
    entries: Vec<Entry>,
    index: HashMap<String, usize>,
}

impl Archive {
    pub fn open(path: &Path) -> io::Result<Archive> {
        let file = File::open(path)?;
        let (entries, _) = read_directory(&file)?;
        let index = entries.iter().enumerate().map(|(i, e)| (e.name.clone(), i)).collect();
        Ok(Archive {
            path: path.to_path_buf(),
            file: Arc::new(file),
            entries,
            index,
        })
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn entry(&self, name: &str) -> Option<&Entry> {
        self.index.get(name).map(|&i| &self.entries[i])
    }

    /// Whether `prefix/` holds any entry (a folder inside the archive).
    pub fn has_folder(&self, prefix: &str) -> bool {
        let p = format!("{}/", prefix.trim_end_matches('/'));
        self.entries.iter().any(|e| e.name.starts_with(&p))
    }

    pub fn file(&self) -> &Arc<File> {
        &self.file
    }

    /// The whole entry `name`, CRC checked.
    pub fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        let e = self.entry(name).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{}: no {name}", self.path.display())))?;
        read_entry(&self.file, e, &self.path)
    }
}

/// The whole entry `e` of the archive file `f` (at `path`, for messages), CRC checked.
fn read_entry(f: &File, e: &Entry, path: &Path) -> io::Result<Vec<u8>> {
    let mut b = vec![0u8; usize::try_from(e.size).map_err(|_| bad("entry too large"))?];
    read_at(f, &mut b, e.data)?;
    if crc32fast::hash(&b) != e.crc {
        return Err(bad(format!("{}: {}: CRC mismatch", path.display(), e.name)));
    }
    Ok(b)
}

/// Reads the central directory: (entries, offset of the directory).
fn read_directory(f: &File) -> io::Result<(Vec<Entry>, u64)> {
    let len = f.metadata()?.len();
    if len < 22 {
        return Err(bad("not a zip file (too short)"));
    }
    // The classic end record is in the last 22 + 65535 bytes (comment).
    let tail_len = len.min(22 + 65535 + 20);
    let mut tail = vec![0u8; tail_len as usize];
    read_at(f, &mut tail, len - tail_len)?;
    let e = (0..=tail.len() - 22)
        .rev()
        .find(|&i| u32_at(&tail, i) == EOCD_SIG)
        .ok_or_else(|| bad("not a zip file (no end of central directory)"))?;
    let mut count = u16_at(&tail, e + 10) as u64;
    let mut cd_size = u32_at(&tail, e + 12) as u64;
    let mut cd_off = u32_at(&tail, e + 16) as u64;
    // ZIP64 locator right before the end record.
    if e >= 20 && u32_at(&tail, e - 20) == LOCATOR_SIG {
        let at = u64_at(&tail, e - 20 + 8);
        let mut r = [0u8; 56];
        read_at(f, &mut r, at)?;
        if u32_at(&r, 0) != EOCD64_SIG {
            return Err(bad("bad ZIP64 end of central directory record"));
        }
        count = u64_at(&r, 32);
        cd_size = u64_at(&r, 40);
        cd_off = u64_at(&r, 48);
    }
    if cd_off.checked_add(cd_size).is_none_or(|end| end > len) {
        return Err(bad("central directory out of range"));
    }
    let mut cd = vec![0u8; cd_size as usize];
    read_at(f, &mut cd, cd_off)?;
    let mut v = Vec::with_capacity(count as usize);
    let mut i = 0usize;
    for _ in 0..count {
        if i + 46 > cd.len() || u32_at(&cd, i) != CENTRAL_SIG {
            return Err(bad("bad central directory entry"));
        }
        let method = u16_at(&cd, i + 10);
        let (time, date) = (u16_at(&cd, i + 12), u16_at(&cd, i + 14));
        let crc = u32_at(&cd, i + 16);
        let mut csize = u32_at(&cd, i + 20) as u64;
        let mut usize_ = u32_at(&cd, i + 24) as u64;
        let (nl, xl, cl) = (u16_at(&cd, i + 28) as usize, u16_at(&cd, i + 30) as usize, u16_at(&cd, i + 32) as usize);
        let mut header = u32_at(&cd, i + 42) as u64;
        if i + 46 + nl + xl + cl > cd.len() {
            return Err(bad("central directory entry out of range"));
        }
        let name = String::from_utf8_lossy(&cd[i + 46..i + 46 + nl]).into_owned();
        let x = &cd[i + 46 + nl..i + 46 + nl + xl];
        let mut k = 0usize;
        while k + 4 <= x.len() {
            let (id, sz) = (u16_at(x, k), u16_at(x, k + 2) as usize);
            if id == 0x0001 {
                let mut p = k + 4;
                for v in [&mut usize_, &mut csize, &mut header] {
                    if *v == MAX32 && p + 8 <= k + 4 + sz {
                        *v = u64_at(x, p);
                        p += 8;
                    }
                }
            }
            k += 4 + sz;
        }
        if method != 0 || csize != usize_ {
            return Err(bad(format!("{name}: not a stored entry (method {method})")));
        }
        let mut lh = [0u8; 30];
        read_at(f, &mut lh, header)?;
        if u32_at(&lh, 0) != LOCAL_SIG {
            return Err(bad(format!("{name}: bad local header")));
        }
        let data = header + 30 + u16_at(&lh, 26) as u64 + u16_at(&lh, 28) as u64;
        v.push(Entry { name, crc, size: usize_, header, data, time, date });
        i += 46 + nl + xl + cl;
    }
    Ok((v, cd_off))
}

/// DOS time and date of now (local).
fn dos_now() -> (u16, u16) {
    use chrono::{Datelike, Timelike};
    let n = chrono::Local::now();
    let time = ((n.hour() << 11) | (n.minute() << 5) | (n.second() / 2)) as u16;
    let date = (((n.year().clamp(1980, 2107) - 1980) as u32) << 9 | (n.month() << 5) | n.day()) as u16;
    (time, date)
}

struct Stream {
    entry: Entry,
    crc: crc32fast::Hasher,
}

/// Writes a new archive or appends to an existing one (see the module notes). Nothing is a valid
/// archive until [`Writer::commit`] wrote the central directory; commit as often as wanted.
pub struct Writer {
    file: File,
    path: PathBuf,
    entries: Vec<Entry>,
    /// Next write position (end of the last entry's data; the directory goes here).
    pos: u64,
    stream: Option<Stream>,
}

impl Writer {
    /// A new archive at `path` (never overwrites).
    pub fn create(path: &Path) -> io::Result<Writer> {
        let file = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(path)?;
        Ok(Writer { file, path: path.to_path_buf(), entries: Vec::new(), pos: 0, stream: None })
    }

    /// Append-update of the existing archive at `path`.
    pub fn append(path: &Path) -> io::Result<Writer> {
        let file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
        let (entries, pos) = read_directory(&file)?;
        Ok(Writer { file, path: path.to_path_buf(), entries, pos, stream: None })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn has(&self, name: &str) -> bool {
        self.entries.iter().any(|e| e.name == name)
    }

    /// The bytes of entry `name` as the archive holds them now, CRC checked.
    pub fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        let e = self.entries.iter().find(|e| e.name == name).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, name.to_string()))?;
        read_entry(&self.file, e, &self.path)
    }

    /// Drops `name` from the directory (its bytes become dead space). Returns whether it was there.
    pub fn remove(&mut self, name: &str) -> bool {
        let n = self.entries.len();
        self.entries.retain(|e| e.name != name);
        n != self.entries.len()
    }

    fn local_header(e: &Entry) -> Vec<u8> {
        let mut h = Vec::with_capacity(30 + e.name.len() + 20);
        h.extend(LOCAL_SIG.to_le_bytes());
        h.extend(VERSION.to_le_bytes());
        h.extend(UTF8.to_le_bytes());
        h.extend(0u16.to_le_bytes());
        h.extend(e.time.to_le_bytes());
        h.extend(e.date.to_le_bytes());
        h.extend(e.crc.to_le_bytes());
        h.extend(u32::MAX.to_le_bytes());
        h.extend(u32::MAX.to_le_bytes());
        h.extend((e.name.len() as u16).to_le_bytes());
        h.extend(20u16.to_le_bytes());
        h.extend(e.name.as_bytes());
        h.extend(1u16.to_le_bytes());
        h.extend(16u16.to_le_bytes());
        h.extend(e.size.to_le_bytes());
        h.extend(e.size.to_le_bytes());
        h
    }

    fn check_name(name: &str) -> io::Result<()> {
        if name.is_empty() || name.starts_with('/') || name.contains('\\') || name.split('/').any(|c| c == ".." || c.is_empty()) || name.len() > 0xFFFF {
            return Err(bad(format!("bad entry name {name:?}")));
        }
        Ok(())
    }

    /// Starts entry `name` whose data follows through [`Self::write`]; [`Self::end`] completes it.
    pub fn begin(&mut self, name: &str) -> io::Result<()> {
        Self::check_name(name)?;
        if self.stream.is_some() {
            return Err(bad("an entry is still open"));
        }
        let (time, date) = dos_now();
        let mut e = Entry { name: name.to_string(), crc: 0, size: 0, header: self.pos, data: 0, time, date };
        let h = Self::local_header(&e);
        write_at(&self.file, &h, self.pos)?;
        self.pos += h.len() as u64;
        e.data = self.pos;
        self.stream = Some(Stream { entry: e, crc: crc32fast::Hasher::new() });
        Ok(())
    }

    /// More data of the open entry.
    pub fn write(&mut self, data: &[u8]) -> io::Result<()> {
        let s = self.stream.as_mut().ok_or_else(|| bad("no entry open"))?;
        write_at(&self.file, data, self.pos)?;
        self.pos += data.len() as u64;
        s.entry.size += data.len() as u64;
        s.crc.update(data);
        Ok(())
    }

    /// Completes the open entry: CRC and size patched into its local header.
    pub fn end(&mut self) -> io::Result<()> {
        let s = self.stream.take().ok_or_else(|| bad("no entry open"))?;
        let mut e = s.entry;
        e.crc = s.crc.finalize();
        write_at(&self.file, &Self::local_header(&e), e.header)?;
        self.remove(&e.name);
        self.entries.push(e);
        Ok(())
    }

    /// Entry `name` with `data` (replacing an entry of that name).
    pub fn add(&mut self, name: &str, data: &[u8]) -> io::Result<()> {
        self.begin(name)?;
        self.write(data)?;
        self.end()
    }

    /// Writes the central directory and end records at the write position and cuts the file
    /// there: a complete archive. Further entries overwrite this directory (append-update).
    pub fn commit(&mut self) -> io::Result<()> {
        if self.stream.is_some() {
            return Err(bad("an entry is still open"));
        }
        let mut cd = Vec::new();
        for e in &self.entries {
            let mut x = Vec::new();
            let fit = |v: u64, x: &mut Vec<u8>| {
                if v >= MAX32 {
                    x.extend(v.to_le_bytes());
                    u32::MAX
                } else {
                    v as u32
                }
            };
            let us = fit(e.size, &mut x);
            let cs = fit(e.size, &mut x);
            let off = fit(e.header, &mut x);
            cd.extend(CENTRAL_SIG.to_le_bytes());
            cd.extend(VERSION.to_le_bytes());
            cd.extend(VERSION.to_le_bytes());
            cd.extend(UTF8.to_le_bytes());
            cd.extend(0u16.to_le_bytes());
            cd.extend(e.time.to_le_bytes());
            cd.extend(e.date.to_le_bytes());
            cd.extend(e.crc.to_le_bytes());
            cd.extend(cs.to_le_bytes());
            cd.extend(us.to_le_bytes());
            cd.extend((e.name.len() as u16).to_le_bytes());
            let xl = if x.is_empty() { 0 } else { 4 + x.len() };
            cd.extend((xl as u16).to_le_bytes());
            cd.extend([0u8; 6]); // comment length, disk, internal attributes
            cd.extend(0u32.to_le_bytes()); // external attributes
            cd.extend(off.to_le_bytes());
            cd.extend(e.name.as_bytes());
            if !x.is_empty() {
                cd.extend(1u16.to_le_bytes());
                cd.extend((x.len() as u16).to_le_bytes());
                cd.extend(&x);
            }
        }
        let (n, size, off) = (self.entries.len() as u64, cd.len() as u64, self.pos);
        let rec = off + size;
        cd.extend(EOCD64_SIG.to_le_bytes());
        cd.extend(44u64.to_le_bytes());
        cd.extend(VERSION.to_le_bytes());
        cd.extend(VERSION.to_le_bytes());
        cd.extend([0u8; 8]); // this disk, disk of the directory
        cd.extend(n.to_le_bytes());
        cd.extend(n.to_le_bytes());
        cd.extend(size.to_le_bytes());
        cd.extend(off.to_le_bytes());
        cd.extend(LOCATOR_SIG.to_le_bytes());
        cd.extend(0u32.to_le_bytes());
        cd.extend(rec.to_le_bytes());
        cd.extend(1u32.to_le_bytes());
        cd.extend(EOCD_SIG.to_le_bytes());
        cd.extend([0u8; 4]);
        let n16 = n.min(0xFFFF) as u16;
        cd.extend(n16.to_le_bytes());
        cd.extend(n16.to_le_bytes());
        cd.extend((size.min(MAX32) as u32).to_le_bytes());
        cd.extend((off.min(MAX32) as u32).to_le_bytes());
        cd.extend(0u16.to_le_bytes());
        write_at(&self.file, &cd, off)?;
        self.file.set_len(off + cd.len() as u64)?;
        self.file.sync_all()?;
        super::forget(&self.path);
        Ok(())
    }
}
