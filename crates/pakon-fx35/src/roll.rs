//! Offline work on a scan directory (no USB): the strip reader, the scan's mode, correction
//! tables and colour matrix as `scan` saves them, and the per-pixel film-base levels used when a
//! scan kept no tables. The CLI's `frames` and the GUI both build on this; [`export`] holds the
//! image writers.
//!
//! The strip reader ([`StripFile`]) reads at explicit offsets, so several threads can read one
//! file at once without a shared cursor, and nothing is memory-mapped. `strip.raw` is only ever
//! opened for reading.

pub mod analysis;
pub mod edits;
pub mod export;

pub use analysis::{Analysis, OpenOpts, Overview, Rgb8, Roll};
pub use edits::{Directions, Edits, FilmChoice, FrameBox, Orient, Origin, read_edits, read_frames_txt, write_edits};

use std::fs::File;
use std::path::Path;

use thiserror::Error;

use crate::colour::{NegMatrix, correct14};
use crate::eeprom;
use crate::pack;
use crate::session::mode::Mode;
use crate::session::scan::Tables;

/// The colour-negative matrix as `scan` saves it next to strip.raw.
pub const NEG_MATRIX_FILE: &str = "negmatrix.txt";

/// A cut-strips roll folder's list of its strip folders in feed order (`strips = [...]`).
pub const ROLL_FILE: &str = "roll.toml";
/// The list in older rolls: one name per line; read when there is no [`ROLL_FILE`].
pub const ROLL_TXT: &str = "roll.txt";
const ROLL_FORMAT: &str = "pakon-fx35 roll";

/// The text of a roll.toml listing `names`.
pub fn roll_list_toml(names: &[String]) -> String {
    let list: Vec<String> = names.iter().map(|n| format!("  {},\n", crate::meta::toml_str(n))).collect();
    format!(
        "# pakon-fx35 roll: the strip folders of this cut-strips roll in feed order.\nformat = \"{ROLL_FORMAT}\"\nversion = 1\nstrips = [\n{}]\n",
        list.concat()
    )
}

/// `dir` (a folder or packed roll) is a cut-strips roll: it has a roll.toml or an older roll.txt.
pub fn is_cut_roll(dir: &Path) -> bool {
    pack::exists(&dir.join(ROLL_FILE)) || pack::exists(&dir.join(ROLL_TXT))
}

/// The strip folder names of a cut-strips roll: its roll.toml, else its roll.txt (folders and
/// packed rolls). `Ok(None)`: neither file.
pub fn read_roll_list(dir: &Path) -> Result<Option<Vec<String>>, RollError> {
    let p = dir.join(ROLL_FILE);
    match pack::read_to_string(&p) {
        Ok(t) => {
            #[derive(serde::Deserialize)]
            struct L {
                format: String,
                strips: Vec<String>,
            }
            let l: L = toml::from_str(&t).map_err(|e| RollError::Bad(format!("{}: {e}", p.display())))?;
            if l.format != ROLL_FORMAT {
                return Err(RollError::Bad(format!("{}: format {:?}", p.display(), l.format)));
            }
            Ok(Some(l.strips))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => match pack::read_to_string(&dir.join(ROLL_TXT)) {
            Ok(t) => Ok(Some(t.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(RollError::io(format!("reading {}", dir.join(ROLL_TXT).display()), e)),
        },
        Err(e) => Err(RollError::io(format!("reading {}", p.display()), e)),
    }
}

/// Folder of cut strip `index` (from 1) in a roll folder: `strip_01`, `strip_02`, ...
pub fn strip_dir_name(index: usize) -> String {
    format!("strip_{index:02}")
}

/// The strip folders of a scan folder in feed order: the folder itself when it holds
/// `strip.raw` (an uncut roll, every scan before cut strips), else the folders listed in its
/// [`ROLL_FILE`] (a cut-strips roll). Each one is a complete single-strip scan folder.
pub fn strip_dirs(dir: &Path) -> Result<Vec<std::path::PathBuf>, RollError> {
    if pack::exists(&dir.join("strip.raw")) {
        return Ok(vec![dir.to_path_buf()]);
    }
    let p = dir.join(ROLL_FILE);
    let names = read_roll_list(dir)?.ok_or_else(|| {
        RollError::io(
            format!("{}: no strip.raw and no {ROLL_FILE} / {ROLL_TXT}", dir.display()),
            std::io::ErrorKind::NotFound.into(),
        )
    })?;
    let mut v = Vec::new();
    for name in names.iter().map(String::as_str) {
        if name.contains(['/', '\\']) || name == ".." {
            return Err(RollError::Bad(format!("{}: bad strip folder name {name:?}", p.display())));
        }
        v.push(dir.join(name));
    }
    if v.is_empty() {
        return Err(RollError::Bad(format!("{}: lists no strips", p.display())));
    }
    Ok(v)
}

/// "Scan more" (ours): moves the strips of the cut-strips scan `more` into the cut-strips roll
/// `roll` as its next strips (`strip_NN` numbered on from the roll's highest), adds them to the
/// roll's [`ROLL_FILE`], appends `more`'s scan.txt and activity.txt to the roll's, and removes
/// the then empty `more` folder. The roll's frame edits (edits.txt, in roll lines that the new
/// strips move) are kept aside as `edits-before-more.txt`. Both folders must be on one volume
/// (`more` is made beside `roll`). Returns the new strips' folder names.
pub fn append_strips(roll: &Path, more: &Path) -> Result<Vec<String>, RollError> {
    let io = |what: String| move |e: std::io::Error| RollError::io(what, e);
    let list = roll.join(ROLL_FILE);
    let mut names = read_roll_list(roll)?
        .ok_or_else(|| RollError::Bad(format!("{}: not a cut-strips roll (no {ROLL_FILE})", roll.display())))?;
    let src = strip_dirs(more)?;
    if more.join("strip.raw").exists() {
        return Err(RollError::Bad(format!("{}: not a cut-strips scan", more.display())));
    }
    let mut next = (1..).find(|&k| !roll.join(strip_dir_name(k)).exists() && !names.contains(&strip_dir_name(k))).unwrap_or(1);
    let mut added = Vec::new();
    for s in &src {
        while roll.join(strip_dir_name(next)).exists() {
            next += 1;
        }
        let name = strip_dir_name(next);
        std::fs::rename(s, roll.join(&name)).map_err(io(format!("moving {} into {}", s.display(), roll.display())))?;
        names.push(name.clone());
        // Written after each move, so the roll lists every strip it holds even if a later move
        // fails; an older roll's roll.txt is replaced by roll.toml.
        std::fs::write(&list, roll_list_toml(&names)).map_err(io(format!("writing {}", list.display())))?;
        let _ = std::fs::remove_file(roll.join(ROLL_TXT));
        added.push(name);
        next += 1;
    }
    // The roll's scan file continued (an older scan.txt carried into scan.toml's log).
    if let Ok(new) = crate::meta::ScanMeta::read_dir(more) {
        let head = format!("scan more: {} from {}", added.join(", "), more.display());
        let doc = crate::meta::merge_more(crate::meta::ScanMeta::read_dir(roll).ok(), &head, new.doc);
        let p = roll.join(crate::meta::SCAN_FILE);
        std::fs::write(&p, doc.to_toml()).map_err(io(format!("writing {}", p.display())))?;
        let _ = std::fs::remove_file(roll.join(crate::meta::SCAN_TXT));
    }
    if let Ok(t) = std::fs::read_to_string(more.join("activity.txt")) {
        let file = "activity.txt";
        let mut old = std::fs::read_to_string(roll.join(file)).unwrap_or_default();
        if !old.is_empty() && !old.ends_with('\n') {
            old.push('\n');
        }
        old.push_str(&t);
        std::fs::write(roll.join(file), old).map_err(io(format!("writing {}", roll.join(file).display())))?;
    }
    for (from, to) in [(edits::EDITS_FILE, "edits-before-more.toml"), (edits::EDITS_TXT, "edits-before-more.txt")] {
        let edits = roll.join(from);
        if edits.exists() {
            std::fs::rename(&edits, roll.join(to)).map_err(io(format!("moving {}", edits.display())))?;
        }
    }
    std::fs::remove_dir_all(more).map_err(io(format!("removing {}", more.display())))?;
    Ok(added)
}

/// Lines per read in [`StripFile::registered`].
const CHUNK: usize = 1024;
/// Every this many strip lines go into the base-level histograms.
const SAMPLE_EVERY: usize = 8;

/// A failure reading a scan directory.
#[derive(Debug, Error)]
pub enum RollError {
    #[error("{what}: {source}")]
    Io {
        what: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{0}")]
    Bad(String),
}

impl RollError {
    fn io(what: impl Into<String>, source: std::io::Error) -> RollError {
        RollError::Io { what: what.into(), source }
    }
}

/// The scan's mode from `dir/scan.txt` (v1 mode if the file is absent), with a note saying where
/// it came from.
pub fn read_mode(dir: &Path) -> Result<(Mode, String), RollError> {
    let p = dir.join(crate::meta::SCAN_FILE);
    match crate::meta::ScanMeta::read_dir(dir) {
        Ok(s) => {
            let m = s.mode().map_err(RollError::Bad)?;
            let p = if s.toml { p } else { dir.join(crate::meta::SCAN_TXT) };
            Ok((m, format!("mode from {}", p.display())))
        }
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => Err(RollError::Bad(e.to_string())),
        Err(_) => Ok((
            Mode::default(),
            format!("no {}: assuming Base 16, colour negative", p.display()),
        )),
    }
}

/// The scan's correction tables if it kept them (`dark_r.u16`, `bright_r.u32`, ...), else those
/// of `tables` (a `led-cal` output directory), else `None`. They must hold `pixels` entries.
pub fn load_tables(dir: &Path, tables: Option<&Path>, pixels: usize) -> Result<Option<(Tables, String)>, RollError> {
    for d in std::iter::once(dir).chain(tables) {
        let names = ["r", "g", "b"];
        if !names.iter().all(|c| pack::exists(&d.join(format!("dark_{c}.u16")))) {
            if Some(d) == tables {
                return Err(RollError::Bad(format!(
                    "{}: no dark_r/g/b.u16 and bright_r/g/b.u32",
                    d.display()
                )));
            }
            continue;
        }
        let read = |n: String| pack::read(&d.join(&n)).map_err(|e| RollError::io(format!("reading {n}"), e));
        let mut t = Tables {
            dark: Default::default(),
            bright: Default::default(),
        };
        for (c, n) in names.iter().enumerate() {
            t.dark[c] = read(format!("dark_{n}.u16"))?
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect();
            t.bright[c] = read(format!("bright_{n}.u32"))?
                .chunks_exact(4)
                .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect();
        }
        if !t.usable() || t.pixels() != pixels {
            return Err(RollError::Bad(format!(
                "{}: tables are not {pixels} entries each (the scan's pixels per line)",
                d.display()
            )));
        }
        let mut note = format!("tables from {}", d.display());
        if ir_lag_as_dark(d, &mut t)? {
            note.push_str("; IR scan: the IR-lag tables are the dark level (IR light leaking into R, G, B removed)");
        }
        return Ok(Some((t, note)));
    }
    Ok(None)
}

/// In an IR scan the IR LED is lit while the visible channels integrate, and some of its light
/// reaches R, G and B: an additive offset per pixel. The calibration's IR-lag pass measures it
/// (visible LEDs off, IR on, the scan's on-times; `irlag_{r,g,b}.u16` = that reading shifted so
/// its minimum is 300). TLB uses these tables *as* the visible dark tables of an IR scan: its
/// IR-lag pass (`bCalibrateFixedPatternIrLag` 1001fb80) writes them over the fixed-pattern
/// object's dark R/G/B tables, and in IR mode its dark pass writes only the IR dark table
/// (`bCalibrateFixedPatternDark` 1001e4a0); docs/design/session.md §11.9b. We do the same
/// (until 2026-12-09 we used max(dark, irlag); on work/captures/b16ir-1 the two differ only in
/// G, by at most 15 counts on 10 % of the pixels, and in 13 B pixels by at most 4).
/// Returns whether the IR-lag tables were found and applied.
fn ir_lag_as_dark(d: &Path, t: &mut Tables) -> Result<bool, RollError> {
    let names = ["r", "g", "b"];
    if !names.iter().all(|c| pack::exists(&d.join(format!("irlag_{c}.u16")))) {
        return Ok(false);
    }
    for (c, n) in names.iter().enumerate() {
        let f = format!("irlag_{n}.u16");
        let lag: Vec<u16> = pack::read(&d.join(&f))
            .map_err(|e| RollError::io(format!("reading {f}"), e))?
            .chunks_exact(2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        if lag.len() != t.dark[c].len() {
            return Err(RollError::Bad(format!("{}: {f} has {} entries, dark {}", d.display(), lag.len(), t.dark[c].len())));
        }
        t.dark[c] = lag;
    }
    Ok(true)
}

/// The files `scan` keeps for the tables: `(name, bytes)` for `dark_{r,g,b}.u16` (LE u16) and
/// `bright_{r,g,b}.u32` (LE u32), in the order they are written.
pub fn table_files(t: &Tables) -> Vec<(String, Vec<u8>)> {
    let mut v = Vec::new();
    for (c, n) in ["r", "g", "b"].iter().enumerate() {
        v.push((
            format!("dark_{n}.u16"),
            t.dark[c].iter().flat_map(|x| x.to_le_bytes()).collect(),
        ));
        v.push((
            format!("bright_{n}.u32"),
            t.bright[c].iter().flat_map(|x| x.to_le_bytes()).collect(),
        ));
    }
    v
}

/// The unit's colour-negative matrix: from section A in `eeprom_dir` (an `eeprom-backup`
/// directory, first CRC-good copy, primary then backup) if given, else `dir/negmatrix.txt`
/// (saved by `scan`).
pub fn load_matrix(dir: &Path, eeprom_dir: Option<&Path>) -> Result<(NegMatrix, String), RollError> {
    if let Some(e) = eeprom_dir {
        for copy in &eeprom::COPIES[..2] {
            let p = e.join(copy.file);
            let Ok(raw) = std::fs::read(&p) else { continue };
            let Some(c) = eeprom::check(*copy, raw) else { continue };
            if c.status != eeprom::Status::Ok {
                continue;
            }
            let m = NegMatrix::from_section_a(&c.raw)
                .ok_or_else(|| RollError::Bad("section A too short".into()))?;
            return Ok((m, format!("NegMatrix from {} (CRC good)", p.display())));
        }
        return Err(RollError::Bad(format!("{}: no CRC-good section A copy", e.display())));
    }
    let p = dir.join(NEG_MATRIX_FILE);
    if pack::exists(&p) {
        let t = pack::read_to_string(&p).map_err(|e| RollError::io(format!("reading {}", p.display()), e))?;
        let m = NegMatrix::from_text(&t).map_err(|e| RollError::Bad(format!("{}: {e}", p.display())))?;
        return Ok((m, format!("NegMatrix from {}", p.display())));
    }
    Err(RollError::Bad(format!(
        "{}: no {NEG_MATRIX_FILE} (scans before it was saved); give the unit's EEPROM backup with --eeprom <dir> (the `eeprom-backup` output)",
        dir.display()
    )))
}

/// TLB's 14-bit corrected values of pixel `p` of a registered raw line.
pub fn x14(t: &Tables, raw: &[u16], p: usize) -> [u16; 3] {
    std::array::from_fn(|c| correct14(raw[p * 3 + c], t.dark[c][p], t.bright[c][p]))
}

/// Fills `buf` from `f` at byte offset `at`, without touching a shared cursor.
pub(crate) fn read_exact_at(f: &File, buf: &mut [u8], at: u64) -> std::io::Result<()> {
    let mut done = 0usize;
    while done < buf.len() {
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(f, &mut buf[done..], at + done as u64)?;
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(f, &mut buf[done..], at + done as u64)?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        done += n;
    }
    Ok(())
}

/// `strip.raw` of a scan directory, read by line number (positional reads: `&self`, usable from
/// several threads). A line is `px` pixels × R,G,B as u16 LE, as received; bit 0 is the
/// start-of-line marker and is cleared by the readers here.
pub struct StripFile {
    f: pack::Plane,
    /// Complete lines in the file.
    pub lines: usize,
    /// Pixels per line.
    pub px: usize,
    /// R-to-G and G-to-B line offset (the scan's framing-line decimation).
    pub stagger: usize,
}

impl StripFile {
    /// `dir` may be a folder or a strip inside a packed roll (`strip.raw` or its seekable `.zst`,
    /// [`pack::open_plane`]).
    pub fn open(dir: &Path, px: usize, stagger: usize) -> Result<StripFile, RollError> {
        let p = dir.join("strip.raw");
        let f = pack::open_plane(&p).map_err(|e| RollError::io(format!("opening {}", p.display()), e))?;
        let len = f.len();
        Ok(StripFile {
            f,
            lines: (len / (px * 6) as u64) as usize,
            px,
            stagger,
        })
    }

    /// Samples per line (`px × 3`).
    pub fn samples(&self) -> usize {
        self.px * 3
    }

    /// Strip lines `[first, first + count)` into `out`, marker bit cleared.
    pub fn read(&self, first: usize, count: usize, out: &mut Vec<u16>) -> Result<(), RollError> {
        let lb = self.samples() * 2;
        let mut b = vec![0u8; count * lb];
        self.f.read_at(&mut b, (first * lb) as u64).map_err(|e| RollError::io("reading strip.raw", e))?;
        out.clear();
        out.extend(b.chunks_exact(2).map(|x| u16::from_le_bytes([x[0], x[1]]) & !1));
        Ok(())
    }

    /// Calls `f(j, line)` for each registered line `j` in `[first, last]` of raw samples
    /// (R from strip line j, G from j + stagger, B from j + 2 × stagger; marker bit cleared).
    pub fn registered(&self, first: usize, last: usize, mut f: impl FnMut(usize, &[u16])) -> Result<(), RollError> {
        let (s, ls) = (self.stagger, self.samples());
        let span = 2 * s;
        let mut raw = Vec::new();
        let mut line = vec![0u16; ls];
        let mut j = first;
        while j <= last {
            let n = CHUNK.min(last + 1 - j);
            self.read(j, n + span, &mut raw)?;
            for k in 0..n {
                for p in 0..self.px {
                    for c in 0..3 {
                        line[p * 3 + c] = raw[(k + c * s) * ls + p * 3 + c];
                    }
                }
                f(j + k, &line);
            }
            j += n;
        }
        Ok(())
    }

    /// As [`Self::registered`] for registered lines `first, first + step, ..` up to `last`. With
    /// `step > 1` only those lines (three reads each) are read, so a decimated view of a long
    /// range costs a fraction of the file's bytes.
    pub fn registered_step(&self, first: usize, last: usize, step: usize, mut f: impl FnMut(usize, &[u16])) -> Result<(), RollError> {
        if step <= 1 {
            return self.registered(first, last, f);
        }
        let (s, ls) = (self.stagger, self.samples());
        let mut raw = Vec::new();
        let mut line = vec![0u16; ls];
        for j in (first..=last).step_by(step) {
            for c in 0..3 {
                self.read(j + c * s, 1, &mut raw)?;
                for p in 0..self.px {
                    line[p * 3 + c] = raw[p * 3 + c];
                }
            }
            f(j, &line);
        }
        Ok(())
    }

    /// The 99.5th percentile of every pixel's raw values (every 8th line): the film base level
    /// per pixel, for [`crate::frames::base_tables`].
    pub fn base_levels(&self) -> Result<[Vec<u16>; 3], RollError> {
        const SHIFT: u32 = 6;
        let bins = 65536 >> SHIFT;
        let ls = self.samples();
        let mut h = vec![0u32; ls * bins];
        let mut raw = Vec::new();
        let mut n = 0u64;
        let mut j = 0;
        while j < self.lines {
            self.read(j, 1, &mut raw)?;
            for (i, v) in raw.iter().enumerate() {
                h[i * bins + (*v >> SHIFT) as usize] += 1;
            }
            n += 1;
            j += SAMPLE_EVERY;
        }
        let want = (n as f64 * 0.995) as u64;
        let mut out: [Vec<u16>; 3] = Default::default();
        for i in 0..ls {
            let mut acc = 0u64;
            let mut lvl = bins - 1;
            for b in 0..bins {
                acc += h[i * bins + b] as u64;
                if acc > want {
                    lvl = b;
                    break;
                }
            }
            out[i % 3].push(((lvl << SHIFT) + (1 << (SHIFT - 1))) as u16);
        }
        Ok(out)
    }
}

/// Every this many registered strip lines feed the display-fit samples (matches `frames`).
pub const SAMPLE_LINE_STEP: usize = SAMPLE_EVERY;

#[cfg(test)]
mod tests {
    use super::*;

    /// Scan more: the new strips go in as the roll's next strip folders, listed in roll.txt,
    /// with scan.txt continued, edits set aside and the temporary folder gone.
    #[test]
    fn scan_more_appends_strips() {
        let base = std::env::temp_dir().join(format!("pakon-more-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (roll, more) = (base.join("roll"), base.join("roll_more"));
        // The roll is an older one (roll.txt, scan.txt, edits.txt), the new scan writes TOML.
        for (d, n) in [(&roll, 2), (&more, 2)] {
            let mut list = Vec::new();
            for k in 1..=n {
                std::fs::create_dir_all(d.join(strip_dir_name(k))).unwrap();
                std::fs::write(d.join(strip_dir_name(k)).join("strip.raw"), [k as u8]).unwrap();
                list.push(strip_dir_name(k));
            }
            if d == &roll {
                std::fs::write(d.join(ROLL_TXT), list.join("\n")).unwrap();
                std::fs::write(d.join(crate::meta::SCAN_TXT), "model x\nresolution 16\nfilm neg\n").unwrap();
            } else {
                std::fs::write(d.join(ROLL_FILE), roll_list_toml(&list)).unwrap();
                let mut doc = crate::meta::ScanDoc::new();
                doc.log.lines = vec!["new scan".into()];
                std::fs::write(d.join(crate::meta::SCAN_FILE), doc.to_toml()).unwrap();
            }
        }
        std::fs::write(roll.join("edits.txt"), "x").unwrap();
        assert_eq!(append_strips(&roll, &more).unwrap(), ["strip_03", "strip_04"]);
        let dirs: Vec<_> = strip_dirs(&roll).unwrap().iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(dirs, ["strip_01", "strip_02", "strip_03", "strip_04"]);
        assert_eq!(std::fs::read(roll.join("strip_04").join("strip.raw")).unwrap(), [2]);
        assert!(!roll.join(ROLL_TXT).exists() && !roll.join(crate::meta::SCAN_TXT).exists());
        let m = crate::meta::ScanMeta::read_dir(&roll).unwrap();
        assert!(m.toml && m.text().starts_with("model x\nresolution 16\nfilm neg\nscan more: strip_03, strip_04"), "{}", m.text());
        assert!(m.text().ends_with("new scan\n"));
        assert!(!roll.join("edits.txt").exists() && roll.join("edits-before-more.txt").exists());
        assert!(!more.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn strip_file_registers_channels_with_stagger() {
        let dir = std::env::temp_dir().join(format!("pakon-roll-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // px 2, stagger 1, 5 lines; sample value = line * 100 + p * 3 + c, bit 0 set as a marker.
        let mut raw = Vec::new();
        for l in 0..5u16 {
            for i in 0..6u16 {
                raw.extend((l * 100 + i * 2 + 1).to_le_bytes());
            }
        }
        std::fs::write(dir.join("strip.raw"), &raw).unwrap();
        let s = StripFile::open(&dir, 2, 1).unwrap();
        assert_eq!(s.lines, 5);
        let mut got = Vec::new();
        s.registered(0, 2, |j, l| got.push((j, l.to_vec()))).unwrap();
        assert_eq!(got.len(), 3);
        // Line 1: R from strip line 1, G from line 2, B from line 3 (marker cleared).
        let l = &got[1].1;
        assert_eq!((l[0], l[1], l[2]), (100, 202, 304));
        std::fs::remove_dir_all(&dir).ok();
    }
}
