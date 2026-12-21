//! Offline work on a packed roll (a `.fx35` file, [`crate::pack`]; no USB): the strip reader,
//! the scan's mode, correction tables and colour matrix as `scan` saves them, and the per-pixel
//! film-base levels used when a scan kept no tables. The CLI's `frames` and the GUI both build
//! on this; [`export`] holds the image writers.
//!
//! The strip reader ([`StripFile`]) reads at explicit offsets, so several threads can read one
//! plane at once without a shared cursor, and nothing is memory-mapped. A roll is only ever
//! opened for reading here.

pub mod analysis;
pub mod edits;
pub mod export;

pub use analysis::{Analysis, OpenOpts, Overview, Rgb8, Roll};
pub use edits::{Directions, Edits, FilmChoice, FrameBox, Orient, Origin, read_edits, read_frames, write_edits};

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

/// A cut-strips roll's list of its strip folders inside the archive, in feed order
/// (`strips = [...]`).
pub const ROLL_FILE: &str = "roll.toml";
const ROLL_FORMAT: &str = "repak-lab roll";

/// Frame labels of `boxes` given in the order shown (docs/design/gui.md §4.8): the labels from
/// `dxframes::naming` over the boxes in scan order (the DX number on the film edge); a frame
/// without one gets NN, its 2-digit place in the shown order. Returned in the order given.
pub fn frame_labels(dx: Option<&[crate::dxframes::Entry]>, boxes: &[FrameBox]) -> Vec<String> {
    let mut scan: Vec<usize> = (0..boxes.len()).collect();
    scan.sort_by_key(|&i| (boxes[i].first_line, boxes[i].first_px));
    let spans: Vec<(usize, usize)> = scan.iter().map(|&i| (boxes[i].first_line, boxes[i].last_line)).collect();
    let n = crate::dxframes::naming(dx, &spans);
    // rank[i]: scan-order index of shown entry i.
    let mut rank = vec![0; boxes.len()];
    for (k, &i) in scan.iter().enumerate() {
        rank[i] = k;
    }
    rank.iter().enumerate().map(|(pos, &k)| n.labels[k].clone().unwrap_or_else(|| format!("{:02}", pos + 1))).collect()
}

/// The text of a roll.toml listing `names`.
pub fn roll_list_toml(names: &[String]) -> String {
    let list: Vec<String> = names.iter().map(|n| format!("  {},\n", crate::meta::toml_str(n))).collect();
    format!(
        "# repak-lab roll: the strip folders of this cut-strips roll in feed order.\nformat = \"{ROLL_FORMAT}\"\nversion = 1\nstrips = [\n{}]\n",
        list.concat()
    )
}

/// The packed roll `dir` is a cut-strips roll: it has a roll.toml.
pub fn is_cut_roll(dir: &Path) -> bool {
    pack::exists(&dir.join(ROLL_FILE))
}

/// The strip folder names of a cut-strips roll: its roll.toml.
/// `Ok(None)`: no roll.toml.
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
            if !crate::meta::format_is(&l.format, ROLL_FORMAT) {
                return Err(RollError::Bad(format!("{}: format {:?}", p.display(), l.format)));
            }
            Ok(Some(l.strips))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(RollError::io(format!("reading {}", p.display()), e)),
    }
}

/// Folder of cut strip `index` (from 1) inside a packed roll: `strip_01`, `strip_02`, ...
pub fn strip_dir_name(index: usize) -> String {
    format!("strip_{index:02}")
}

/// The strips of a packed roll (`dir`: a `.fx35` file) in feed order, as virtual paths into the
/// archive: the archive's root when it holds `strip.raw` (an uncut roll: a roll of one strip),
/// else the folders listed in its [`ROLL_FILE`] (a cut-strips roll). Each one is a complete
/// single-strip scan. Anything but a `.fx35` file is refused here, the one place every reader
/// of a roll starts from.
pub fn strip_dirs(dir: &Path) -> Result<Vec<std::path::PathBuf>, RollError> {
    if !pack::is_pack_path(dir) || !dir.is_file() {
        return Err(RollError::Bad(format!("{}: not a packed roll (a .{} file)", dir.display(), pack::EXT)));
    }
    if pack::exists(&dir.join("strip.raw")) {
        return Ok(vec![dir.to_path_buf()]);
    }
    let p = dir.join(ROLL_FILE);
    let names = read_roll_list(dir)?.ok_or_else(|| {
        RollError::io(
            format!("{}: no strip.raw and no {ROLL_FILE}", dir.display()),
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

/// Lines per read in [`StripFile::registered`].
const CHUNK: usize = 1024;
/// Every this many strip lines go into the base-level histograms.
const SAMPLE_EVERY: usize = 8;

/// A failure reading a packed roll.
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
    pub(crate) fn io(what: impl Into<String>, source: std::io::Error) -> RollError {
        RollError::Io { what: what.into(), source }
    }
}

/// The strip's `scan.toml`, parsed. `dir` must be a packed roll or a strip inside one; a strip
/// without scan.toml is an error.
pub fn read_meta(dir: &Path) -> Result<crate::meta::ScanMeta, RollError> {
    if pack::split(dir).is_none() {
        return Err(RollError::Bad(format!("{}: not a packed roll (a .{} file) or a strip inside one", dir.display(), pack::EXT)));
    }
    crate::meta::ScanMeta::read_dir(dir).map_err(|e| match e.kind() {
        std::io::ErrorKind::InvalidData => RollError::Bad(e.to_string()),
        _ => RollError::io(format!("reading {}", dir.join(crate::meta::SCAN_FILE).display()), e),
    })
}

/// The scan's mode from a strip's parsed scan.toml [mode] ([`read_meta`]), with a note saying
/// where it came from. A scan.toml without [mode] is an error.
pub fn mode_of(dir: &Path, s: &crate::meta::ScanMeta) -> Result<(Mode, String), RollError> {
    let m = s.mode().map_err(|e| RollError::Bad(format!("{}: {e}", dir.display())))?;
    Ok((m, format!("mode from {}", dir.join(crate::meta::SCAN_FILE).display())))
}

/// The scan's mode from `dir/scan.toml` [mode] ([`read_meta`] then [`mode_of`]).
pub fn read_mode(dir: &Path) -> Result<(Mode, String), RollError> {
    mode_of(dir, &read_meta(dir)?)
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
            t.dark[c] = crate::bytes::u16s_from_le(&read(format!("dark_{n}.u16"))?);
            t.bright[c] = crate::bytes::u32s_from_le(&read(format!("bright_{n}.u32"))?);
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
        let lag = crate::bytes::u16s_from_le(&pack::read(&d.join(&f)).map_err(|e| RollError::io(format!("reading {f}"), e))?);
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
        v.push((format!("dark_{n}.u16"), crate::bytes::u16s_to_le(&t.dark[c])));
        v.push((format!("bright_{n}.u32"), crate::bytes::u32s_to_le(&t.bright[c])));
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

/// `strip.raw` of a strip of a packed roll (stored as `strip.raw.zst`), read by line number (positional reads: `&self`, usable from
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
    /// `dir`: a strip of a packed roll ([`strip_dirs`]; its `strip.raw.zst`, [`pack::open_plane`]).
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

    #[test]
    fn strip_file_registers_channels_with_stagger() {
        let dir = pack::scratch("roll-strip");
        // px 2, stagger 1, 5 lines; sample value = line * 100 + p * 3 + c, bit 0 set as a marker.
        let mut raw = Vec::new();
        for l in 0..5u16 {
            for i in 0..6u16 {
                raw.extend((l * 100 + i * 2 + 1).to_le_bytes());
            }
        }
        let roll = dir.join("r.fx35");
        let mut w = pack::zip::Writer::create(&roll).unwrap();
        w.add("strip.raw", &raw).unwrap();
        w.commit().unwrap();
        assert_eq!(strip_dirs(&roll).unwrap(), vec![roll.clone()]);
        assert!(strip_dirs(&dir).is_err(), "a folder is not a roll");
        let s = StripFile::open(&roll, 2, 1).unwrap();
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
