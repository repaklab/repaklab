//! Packed rolls: one `.fx35` file per roll instead of a folder (docs/design/session.md §11.13).
//!
//! A `.fx35` file is a ZIP64 archive of stored entries ([`zip`]) holding the same layout as a
//! roll folder; the raw planes are `strip.raw.zst` / `strip-ir.raw.zst` in the zstd seekable
//! format ([`seekable`]). Readers use *virtual paths*: a path inside an archive is the archive's
//! path joined with the entry's path (`D:/scans/2026-12-11_1815.fx35/strip_01/scan.toml`), and the
//! functions here ([`read`], [`read_to_string`], [`exists`], [`open_plane`]) resolve a path
//! either on disk or inside an archive. A plane `X.raw` may be stored as `X.raw` or as the seekable
//! `X.raw.zst`, on disk or in an archive; [`open_plane`] and [`exists`] treat both as `X.raw`.
//!
//! Opened archives are cached by path (and re-read when the file's length or time changed, or
//! after a [`zip::Writer::commit`] on it).

pub mod scan;
pub mod seekable;
pub mod zip;

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

pub use zip::Archive;

/// File extension of a packed roll.
pub const EXT: &str = "fx35";
/// Suffix of a plane stored in the seekable zstd format.
pub const ZST: &str = ".zst";

/// An output folder for roll `roll`: `<roll>/<name>` for a roll folder (as always), and for a
/// packed roll (or a path inside one) a folder beside the archive, `<parent>/<stem>_<name>`
/// (`2026-12-11_1815.fx35` -> `2026-12-11_1815_export`; a strip folder inside it ->
/// `2026-12-11_1815_frames/strip_01`).
pub fn beside(roll: &Path, name: &str) -> PathBuf {
    match split(roll) {
        Some((a, inner)) => {
            let stem = a.file_stem().unwrap_or_default().to_string_lossy();
            let mut p = a.with_file_name(format!("{stem}_{name}"));
            p.extend(inner.split('/').filter(|c| !c.is_empty()));
            p
        }
        None if is_pack_path(roll) => roll.with_file_name(format!("{}_{name}", roll.file_stem().unwrap_or_default().to_string_lossy())),
        None => roll.join(name),
    }
}

/// Whether `p` names a packed roll (extension `.fx35`, any case).
pub fn is_pack_path(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case(EXT))
}

/// Splits a virtual path into (archive file, entry path with `/`), when one of its ancestors (or
/// itself) is an existing `.fx35` file. `inner` is empty for the archive itself.
pub fn split(path: &Path) -> Option<(PathBuf, String)> {
    for a in path.ancestors() {
        if is_pack_path(a) && a.is_file() {
            let rest = path.strip_prefix(a).ok()?;
            let inner: Vec<String> = rest.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
            return Some((a.to_path_buf(), inner.join("/")));
        }
    }
    None
}

type Cached = (PathBuf, u64, Option<SystemTime>, Arc<Archive>);
static CACHE: Mutex<Vec<Cached>> = Mutex::new(Vec::new());

/// The archive at `path`, opened once and shared.
pub fn archive(path: &Path) -> io::Result<Arc<Archive>> {
    let m = std::fs::metadata(path)?;
    let (len, time) = (m.len(), m.modified().ok());
    let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = c.iter().find(|e| e.0 == path && e.1 == len && e.2 == time) {
        return Ok(e.3.clone());
    }
    let a = Arc::new(Archive::open(path)?);
    c.retain(|e| e.0 != path);
    c.push((path.to_path_buf(), len, time, a.clone()));
    if c.len() > 8 {
        c.remove(0);
    }
    Ok(a)
}

/// Drops the cached archive at `path` (after it was written).
pub fn forget(path: &Path) {
    CACHE.lock().unwrap_or_else(|e| e.into_inner()).retain(|e| e.0 != path);
}

fn not_found(path: &Path) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("{}: not found", path.display()))
}

/// Joins an entry path inside an archive.
fn entry_join(inner: &str, name: &str) -> String {
    if inner.is_empty() { name.to_string() } else { format!("{inner}/{name}") }
}

/// Whether the virtual path exists: a file or folder on disk or inside an archive (for `X.raw`
/// also its seekable `X.raw.zst`).
pub fn exists(path: &Path) -> bool {
    match split(path) {
        Some((a, inner)) => {
            if inner.is_empty() {
                return true;
            }
            let Ok(a) = archive(&a) else { return false };
            a.entry(&inner).is_some() || (inner.ends_with(".raw") && a.entry(&format!("{inner}{ZST}")).is_some()) || a.has_folder(&inner)
        }
        None => path.exists() || (path.extension().is_some_and(|e| e == "raw") && zst_path(path).exists()),
    }
}

fn zst_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(ZST);
    PathBuf::from(s)
}

/// The whole file at the virtual path (a plane `X.raw` stored as `X.raw.zst` decompressed).
pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    match split(path) {
        Some((a, inner)) => {
            let a = archive(&a)?;
            if a.entry(&inner).is_some() {
                return a.read(&inner);
            }
            if inner.ends_with(".raw") && a.entry(&format!("{inner}{ZST}")).is_some() {
                return open_plane(path)?.read_all();
            }
            Err(not_found(path))
        }
        None => match std::fs::read(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && zst_path(path).exists() => open_plane(path)?.read_all(),
            r => r,
        },
    }
}

pub fn read_to_string(path: &Path) -> io::Result<String> {
    String::from_utf8(read(path)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// A raw plane (`strip.raw`, `strip-ir.raw`) opened for positional reads, wherever it is stored.
pub enum Plane {
    /// Uncompressed bytes at `[base, base + len)` of a file (a folder's file, or a stored entry).
    Raw { file: Arc<File>, base: u64, len: u64 },
    /// Seekable zstd.
    Zst(seekable::SeekReader),
}

impl Plane {
    /// Bytes of the plane (decompressed).
    pub fn len(&self) -> u64 {
        match self {
            Plane::Raw { len, .. } => *len,
            Plane::Zst(z) => z.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Fills `buf` from plane offset `at`.
    pub fn read_at(&self, buf: &mut [u8], at: u64) -> io::Result<()> {
        match self {
            Plane::Raw { file, base, len } => {
                if at + buf.len() as u64 > *len {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                zip::read_at(file, buf, base + at)
            }
            Plane::Zst(z) => z.read_at(buf, at),
        }
    }

    /// The whole plane.
    pub fn read_all(&self) -> io::Result<Vec<u8>> {
        let mut b = vec![0u8; usize::try_from(self.len()).map_err(|_| io::Error::other("plane too large"))?];
        self.read_at(&mut b, 0)?;
        Ok(b)
    }
}

/// Opens the plane at the virtual path `path` (`.../strip.raw`): the file itself, or its
/// seekable `.zst`, on disk or in an archive.
pub fn open_plane(path: &Path) -> io::Result<Plane> {
    match split(path) {
        Some((a, inner)) => {
            let a = archive(&a)?;
            if let Some(e) = a.entry(&inner) {
                return Ok(Plane::Raw { file: a.file().clone(), base: e.data, len: e.size });
            }
            if let Some(e) = a.entry(&format!("{inner}{ZST}")) {
                return Ok(Plane::Zst(seekable::SeekReader::open(a.file().clone(), e.data, e.size)?));
            }
            Err(not_found(path))
        }
        None => match File::open(path) {
            Ok(f) => {
                let len = f.metadata()?.len();
                Ok(Plane::Raw { file: Arc::new(f), base: 0, len })
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let z = zst_path(path);
                let f = File::open(&z).map_err(|_| e)?;
                let len = f.metadata()?.len();
                Ok(Plane::Zst(seekable::SeekReader::open(Arc::new(f), 0, len)?))
            }
            Err(e) => Err(e),
        },
    }
}

/// Writes (or replaces) the file at the virtual path `path`: on disk as `<name>.part` renamed
/// over the old file, in an archive by append-update (the new entry where the old central
/// directory was, then a new directory; an older copy stays as dead space).
pub fn write_file(path: &Path, data: &[u8]) -> io::Result<()> {
    match split(path) {
        Some((a, inner)) if !inner.is_empty() => {
            let mut w = zip::Writer::append(&a)?;
            w.add(&inner, data)?;
            w.commit()
        }
        Some(_) => Err(io::Error::other(format!("{}: is an archive", path.display()))),
        None => {
            let mut part = path.as_os_str().to_os_string();
            part.push(".part");
            let part = PathBuf::from(part);
            std::fs::write(&part, data)?;
            std::fs::rename(&part, path)
        }
    }
}

/// Packs the roll folder `dir` (uncut or cut strips) into the new archive `out`: every file at the
/// same relative path, `strip.raw` / `strip-ir.raw` as seekable `.zst` (frames of
/// [`seekable::FRAME_LINES`] lines; the line length from the folder's scan.toml), `strip.png`
/// left out (derived), sub-folders other than the roll's strip folders left out. Returns
/// (raw plane bytes, their packed bytes).
pub fn pack_folder(dir: &Path, out: &Path) -> Result<(u64, u64), String> {
    if !is_pack_path(out) {
        return Err(format!("{}: a packed roll ends with .{EXT}", out.display()));
    }
    let strips = crate::roll::strip_dirs(dir).map_err(|e| e.to_string())?;
    let mut w = zip::Writer::create(out).map_err(|e| format!("creating {}: {e}", out.display()))?;
    let r = (|| -> Result<(u64, u64), String> {
        let mut folders: Vec<(String, PathBuf)> = vec![(String::new(), dir.to_path_buf())];
        if strips.len() != 1 || strips[0] != dir {
            folders.extend(strips.iter().map(|s| (s.file_name().unwrap_or_default().to_string_lossy().into_owned(), s.clone())));
        }
        let (mut raw, mut packed) = (0u64, 0u64);
        for (prefix, d) in folders {
            let mut names: Vec<String> = std::fs::read_dir(&d)
                .map_err(|e| format!("{}: {e}", d.display()))?
                .filter_map(Result::ok)
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            let px = crate::roll::read_mode(&d).ok().map(|(m, _)| m.res.format().pixels);
            for n in names {
                if n == "strip.png" {
                    continue;
                }
                let p = d.join(&n);
                let name = entry_join(&prefix, &n);
                if n == "strip.raw" || n == crate::ir::IR_FILE {
                    let line = px.map_or(1, |px| if n == "strip.raw" { px * 6 } else { px * 2 });
                    let plane = open_plane(&p).map_err(|e| format!("{}: {e}", p.display()))?;
                    let mut pw = seekable::PlaneWriter::new(line).map_err(|e| e.to_string())?;
                    w.begin(&format!("{name}{ZST}")).map_err(|e| e.to_string())?;
                    {
                        let mut out = |b: &[u8]| w.write(b);
                        let chunk = (line * seekable::FRAME_LINES) as u64;
                        let mut buf = Vec::new();
                        let mut at = 0u64;
                        while at < plane.len() {
                            let n = chunk.min(plane.len() - at) as usize;
                            buf.resize(n, 0);
                            plane.read_at(&mut buf, at).map_err(|e| format!("{}: {e}", p.display()))?;
                            pw.push(&buf, &mut out).map_err(|e| e.to_string())?;
                            at += n as u64;
                        }
                        raw += pw.raw_len;
                        pw.finish(&mut out).map_err(|e| e.to_string())?;
                    }
                    w.end().map_err(|e| e.to_string())?;
                    packed += w.entries().last().map_or(0, |e| e.size);
                } else {
                    let b = std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
                    w.add(&name, &b).map_err(|e| e.to_string())?;
                }
            }
        }
        w.commit().map_err(|e| e.to_string())?;
        Ok((raw, packed))
    })();
    if r.is_err() {
        drop(w);
        let _ = std::fs::remove_file(out);
    }
    r
}

#[cfg(test)]
mod tests;
