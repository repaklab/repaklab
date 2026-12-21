//! Packed rolls: every roll is one `.fx35` file (docs/design/session.md §11.13).
//!
//! A `.fx35` file is a ZIP64 archive of stored entries ([`zip`]); the raw planes are
//! `strip.raw.zst` / `strip-ir.raw.zst` in the zstd seekable format ([`seekable`]). Readers use
//! *virtual paths*: a path inside an archive is the archive's path joined with the entry's path
//! (`D:/scans/2026-12-11_1815.fx35/strip_01/scan.toml`). [`split`] resolves one by its text alone
//! (the first ancestor named `*.fx35`); [`exists`], [`open_plane`] and [`write_file`] work only
//! inside an archive, [`read`] also reads a plain file on disk (a `frames.toml` beside a roll, a
//! DX sensor trace). A plane `X.raw` is stored as `X.raw.zst`; a plain stored `X.raw` (only tests
//! write one) is still read, for compatibility. [`open_plane`] and [`exists`] treat both as `X.raw`.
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

/// An output folder for roll `roll` (a `.fx35` file or a path inside one): a folder beside the
/// archive, `<parent>/<stem>_<name>` (`2026-12-11_1815.fx35` -> `2026-12-11_1815_export`; a strip
/// folder inside it -> `2026-12-11_1815_frames/strip_01`).
pub fn beside(roll: &Path, name: &str) -> PathBuf {
    let (a, inner) = split(roll).unwrap_or_else(|| (roll.to_path_buf(), String::new()));
    let stem = a.file_stem().unwrap_or_default().to_string_lossy();
    let mut p = a.with_file_name(format!("{stem}_{name}"));
    p.extend(inner.split('/').filter(|c| !c.is_empty()));
    p
}

/// Whether `p` names a packed roll (extension `.fx35`, any case).
pub fn is_pack_path(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case(EXT))
}

/// Splits a virtual path into (archive file, entry path with `/`) by its text: the first ancestor
/// (or itself) named `*.fx35`. `inner` is empty for the archive itself. No filesystem access.
pub fn split(path: &Path) -> Option<(PathBuf, String)> {
    let a = path.ancestors().find(|a| is_pack_path(a))?;
    let rest = path.strip_prefix(a).ok()?;
    let inner: Vec<String> = rest.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    Some((a.to_path_buf(), inner.join("/")))
}

/// The archive and entry path of a virtual path, or a NotFound error naming it when it is not
/// inside a packed roll.
fn split_or_err(path: &Path) -> io::Result<(PathBuf, String)> {
    split(path).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{}: not inside a packed roll (.{EXT})", path.display())))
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

/// Whether the virtual path exists inside an archive: an entry or folder (for `X.raw` also its
/// seekable `X.raw.zst`); the archive itself when it is a file. `false` outside a packed roll.
pub fn exists(path: &Path) -> bool {
    let Some((a, inner)) = split(path) else { return false };
    if inner.is_empty() {
        return a.is_file();
    }
    let Ok(a) = archive(&a) else { return false };
    a.entry(&inner).is_some() || (inner.ends_with(".raw") && a.entry(&format!("{inner}{ZST}")).is_some()) || a.has_folder(&inner)
}

/// The whole file at the virtual path (a plane `X.raw` stored as `X.raw.zst` decompressed); a
/// path outside a packed roll is read as a plain file.
pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    let Some((a, inner)) = split(path) else { return std::fs::read(path) };
    let a = archive(&a)?;
    if a.entry(&inner).is_some() {
        return a.read(&inner);
    }
    if inner.ends_with(".raw") && a.entry(&format!("{inner}{ZST}")).is_some() {
        return open_plane(path)?.read_all();
    }
    Err(not_found(path))
}

pub fn read_to_string(path: &Path) -> io::Result<String> {
    String::from_utf8(read(path)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// [`read`], with a missing file as `None`.
pub fn read_opt(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// [`read_to_string`], with a missing file as `None`.
pub fn read_to_string_opt(path: &Path) -> io::Result<Option<String>> {
    read_opt(path)?
        .map(|b| String::from_utf8(b).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)))
        .transpose()
}

/// A raw plane (`strip.raw`, `strip-ir.raw`) opened for positional reads, wherever it is stored.
pub enum Plane {
    /// Uncompressed bytes at `[base, base + len)` of the archive file (a plain stored entry).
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

/// Opens the plane at the virtual path `path` (`<roll>.fx35/.../strip.raw`): its seekable
/// `.zst` entry (or a plain stored entry).
pub fn open_plane(path: &Path) -> io::Result<Plane> {
    let (a, inner) = split_or_err(path)?;
    let a = archive(&a)?;
    if let Some(e) = a.entry(&inner) {
        return Ok(Plane::Raw { file: a.file().clone(), base: e.data, len: e.size });
    }
    if let Some(e) = a.entry(&format!("{inner}{ZST}")) {
        return Ok(Plane::Zst(seekable::SeekReader::open(a.file().clone(), e.data, e.size)?));
    }
    Err(not_found(path))
}

/// Writes (or replaces) the entry at the virtual path `path` by append-update (the new entry
/// where the old central directory was, then a new directory; an older copy stays as dead space).
pub fn write_file(path: &Path, data: &[u8]) -> io::Result<()> {
    let (a, inner) = split_or_err(path)?;
    if inner.is_empty() {
        return Err(io::Error::other(format!("{}: is an archive", path.display())));
    }
    let mut w = zip::Writer::append(&a)?;
    w.add(&inner, data)?;
    w.commit()
}

/// A scratch folder for one test (made empty), under the system temp folder.
#[cfg(test)]
pub(crate) fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("repak-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[cfg(test)]
mod tests;
