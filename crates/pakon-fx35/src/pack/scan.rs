//! The scan's packed output (docs/design/session.md §11.13): a new `.fx35` or more strips into an
//! existing one. Nothing goes to a working folder: the visible plane of the strip being read is
//! compressed frame by frame straight into its archive entry (local header patched when the strip
//! ends), the IR plane is compressed into memory and written when the strip ends, and the central
//! directory is written after every strip, so the file is a valid archive after each strip. The
//! remaining small files (scan.txt, tables, dx.txt, ...) are added when the roll ends, then
//! [`ScanPack::finish`] adds roll.txt / scan.txt / activity.txt and commits.

use std::io;
use std::path::Path;

use super::seekable::PlaneWriter;
use super::zip::Writer;
use super::ZST;
use crate::meta::{SCAN_FILE, SCAN_TXT, ScanDoc, ScanMeta};
use crate::roll::{ROLL_FILE, ROLL_TXT, strip_dir_name};

/// The job's activity log (`job::activity::FILE`).
const ACTIVITY: &str = "activity.txt";

/// An archive being written by a scan.
pub struct ScanPack {
    w: Writer,
    /// Strip numbers already in the archive (scan more): strip `k` of this scan is `strip_{base + k}`.
    base: usize,
    more: bool,
    /// Entry prefix of the strip being written (`""` for an uncut roll, `strip_NN/`).
    prefix: String,
    /// The visible plane, streamed into the open entry.
    vis: Option<PlaneWriter>,
    /// The IR plane, compressed into memory.
    ir: Option<(PlaneWriter, Vec<u8>)>,
    /// Raw plane bytes taken and their packed bytes.
    pub raw_bytes: u64,
    pub packed_bytes: u64,
    /// Cut strips: this scan's strip folders in feed order and its roll-level scan.txt
    /// ([`Self::set_roll`]).
    roll_names: Vec<String>,
    roll_scan: Option<ScanDoc>,
}

fn strip_number(name: &str) -> Option<usize> {
    name.strip_prefix("strip_")?.split('/').next()?.parse().ok()
}

impl ScanPack {
    /// A new packed roll at `path` (never overwrites).
    pub fn create(path: &Path) -> io::Result<ScanPack> {
        Ok(Self::with(Writer::create(path)?, 0, false))
    }

    /// More strips into the existing cut-strips roll at `path` (numbered on from its highest).
    pub fn more(path: &Path) -> io::Result<ScanPack> {
        let w = Writer::append(path)?;
        if !w.has(ROLL_FILE) && !w.has(ROLL_TXT) {
            return Err(io::Error::other(format!("{}: not a cut-strips roll (no {ROLL_FILE})", path.display())));
        }
        let base = w.entries().iter().filter_map(|e| strip_number(&e.name)).max().unwrap_or(0);
        Ok(Self::with(w, base, true))
    }

    fn with(w: Writer, base: usize, more: bool) -> ScanPack {
        ScanPack { w, base, more, prefix: String::new(), vis: None, ir: None, raw_bytes: 0, packed_bytes: 0, roll_names: Vec::new(), roll_scan: None }
    }

    /// Cut strips: this scan's strip folders in feed order and its roll-level scan.txt, written
    /// by [`Self::finish`].
    pub fn set_roll(&mut self, names: Vec<String>, scan: ScanDoc) {
        self.roll_names = names;
        self.roll_scan = Some(scan);
    }

    pub fn path(&self) -> &Path {
        self.w.path()
    }

    /// Scan more: whether this appends to an existing roll.
    pub fn is_more(&self) -> bool {
        self.more
    }

    /// Folder name of this scan's strip `k` (from 1).
    pub fn strip_name(&self, k: usize) -> String {
        strip_dir_name(self.base + k)
    }

    /// The planes of the previous strip are completed; strip `k` (from 1) is written next.
    pub fn next_strip(&mut self, k: usize) -> io::Result<()> {
        self.end_planes()?;
        self.prefix = format!("{}/", self.strip_name(k));
        Ok(())
    }

    /// One stored line: its visible part and, in an IR scan, its IR plane (bytes as received).
    pub fn line(&mut self, vis: &[u8], ir: Option<&[u8]>) -> io::Result<()> {
        if self.vis.is_none() {
            self.w.begin(&format!("{}strip.raw{ZST}", self.prefix))?;
            self.vis = Some(PlaneWriter::new(vis.len())?);
        }
        let (w, pw) = (&mut self.w, self.vis.as_mut().expect("opened above"));
        pw.push(vis, &mut |b| w.write(b))?;
        if let Some(ir) = ir {
            let (pw, buf) = match &mut self.ir {
                Some(x) => x,
                None => self.ir.insert((PlaneWriter::new(ir.len())?, Vec::new())),
            };
            pw.push(ir, &mut |b| {
                buf.extend_from_slice(b);
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Completes the open planes (visible entry, then the IR entry from memory) and commits:
    /// the archive is valid with every strip read so far.
    pub fn end_planes(&mut self) -> io::Result<()> {
        if self.vis.is_none() && self.ir.is_none() {
            return Ok(());
        }
        if let Some(pw) = self.vis.take() {
            self.raw_bytes += pw.raw_len;
            let w = &mut self.w;
            pw.finish(&mut |b| w.write(b))?;
            w.end()?;
            self.packed_bytes += w.entries().last().map_or(0, |e| e.size);
        }
        if let Some((pw, mut buf)) = self.ir.take() {
            self.raw_bytes += pw.raw_len;
            pw.finish(&mut |b| {
                buf.extend_from_slice(b);
                Ok(())
            })?;
            self.packed_bytes += buf.len() as u64;
            self.w.add(&format!("{}{}{ZST}", self.prefix, crate::ir::IR_FILE), &buf)?;
        }
        self.w.commit()
    }

    /// A small file of the current strip (`prefix` = its folder, `""` for the roll's root).
    pub fn add(&mut self, prefix: &str, name: &str, data: &[u8]) -> io::Result<()> {
        let n = if prefix.is_empty() { name.to_string() } else { format!("{prefix}/{name}") };
        self.w.add(&n, data)
    }

    /// Whether this scan wrote any plane (stored film).
    pub fn wrote_film(&self) -> bool {
        self.raw_bytes > 0 || self.vis.is_some()
    }

    /// The roll's own files ([`Self::set_roll`]: roll.txt, scan.txt; `activity` the job's
    /// activity log) and the commit. Scan more appends roll.txt, scan.txt and
    /// activity.txt to the roll's and sets its frame edits aside as `edits-before-more.txt`
    /// (the new strips can move roll lines: strips are joined in DX order), as
    /// [`crate::roll::append_strips`] does for folders. A scan more that stored no strip changes
    /// nothing in the roll but its activity log.
    pub fn finish(mut self, activity: &str) -> io::Result<()> {
        self.end_planes()?;
        let roll_names = std::mem::take(&mut self.roll_names);
        let scan = self.roll_scan.take();
        let old = |w: &Writer, n: &str| w.read(n).ok().map(|b| String::from_utf8_lossy(&b).into_owned());
        let join = |mut a: String, b: &str| {
            if !a.is_empty() && !a.ends_with('\n') {
                a.push('\n');
            }
            a.push_str(b);
            a
        };
        // Scan more into an older roll: its roll.txt / scan.txt are carried into roll.toml /
        // scan.toml and dropped from the directory.
        if !roll_names.is_empty() {
            let mut list = Vec::new();
            if self.more {
                if let Some(t) = old(&self.w, ROLL_FILE) {
                    list = toml::from_str::<toml::Table>(&t)
                        .ok()
                        .and_then(|t| t.get("strips").and_then(|s| s.as_array()).cloned())
                        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                        .unwrap_or_default();
                } else if let Some(t) = old(&self.w, ROLL_TXT) {
                    list = t.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect();
                }
            }
            list.extend(roll_names.iter().cloned());
            self.w.add(ROLL_FILE, crate::roll::roll_list_toml(&list).as_bytes())?;
            self.w.remove(ROLL_TXT);
        }
        if let Some(doc) = scan.filter(|_| !roll_names.is_empty() || !self.more) {
            let doc = if self.more {
                let prev = match old(&self.w, SCAN_FILE) {
                    Some(t) => ScanDoc::from_toml(&t).ok().map(|doc| ScanMeta { doc, toml: true }),
                    None => old(&self.w, SCAN_TXT).map(|t| ScanMeta::from_txt(&t)),
                };
                crate::meta::merge_more(prev, &format!("scan more: {}", roll_names.join(", ")), doc)
            } else {
                doc
            };
            self.w.add(SCAN_FILE, doc.to_toml().as_bytes())?;
            self.w.remove(SCAN_TXT);
        }
        if !activity.is_empty() {
            let a = join(old(&self.w, ACTIVITY).unwrap_or_default(), activity);
            self.w.add(ACTIVITY, a.as_bytes())?;
        }
        if self.more && !roll_names.is_empty() {
            for (from, to) in [(crate::roll::edits::EDITS_FILE, "edits-before-more.toml"), (crate::roll::edits::EDITS_TXT, "edits-before-more.txt")] {
                if self.w.has(from) {
                    let e = self.w.read(from)?;
                    self.w.add(to, &e)?;
                    self.w.remove(from);
                }
            }
        }
        self.w.commit()
    }
}
