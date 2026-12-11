//! Our metadata files as TOML (user decision 2026-12-11): a scan folder's `scan.toml` (what the
//! scan was, how it was set up, what it read, and its log), and small helpers the other TOML
//! files share (`edits.toml`, `roll.toml`, `frames.toml`). Every reader still accepts the
//! older plain-text files (`scan.txt` with `dx.txt`, `edits.txt`, `roll.txt`, `frames.txt`), so
//! folders and packed rolls written before keep opening unchanged; a folder holding both reads
//! the TOML file. docs/design/session.md §11.12.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::session::mode::{FilmType, Mode, Resolution};

/// The scan file of a scan folder (since 2026-12-11).
pub const SCAN_FILE: &str = "scan.toml";
/// The scan file of older scans: the log lines only, read when there is no [`SCAN_FILE`].
pub const SCAN_TXT: &str = "scan.txt";
/// `format` of a scan.toml.
pub const SCAN_FORMAT: &str = "pakon-fx35 scan";
/// `version` of the scan.toml this code writes.
pub const SCAN_VERSION: u32 = 1;

const SCAN_HEAD: &str = "# pakon-fx35 scan: the scanner, mode and settings of this scan and what it read.\n\
# [log] lines is the scan's summary exactly as the program showed it. Values are as read from the\n\
# scanner (lines, pixels, raw codes); times in seconds.\n";

/// A TOML string literal (quoted and escaped) for hand-laid-out files.
pub fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// Bytes as `"09 9C 02 ..."` (upper-case hex, space separated).
pub fn hex_bytes(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect::<Vec<_>>().join(" ")
}

/// Inverse of [`hex_bytes`].
pub fn parse_hex_bytes(s: &str) -> Result<Vec<u8>, String> {
    s.split_whitespace().map(|x| u8::from_str_radix(x, 16).map_err(|e| format!("{x:?}: {e}"))).collect()
}

/// Rounds a time or rate to `d` decimals for the file (the log line keeps its own format).
pub fn round(x: f64, d: i32) -> f64 {
    let f = 10f64.powi(d);
    (x * f).round() / f
}

/// The scanner.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Scanner {
    /// Model and the two PICs' firmware ids, as the probe read them.
    pub model: String,
}

/// The scan's mode.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModeT {
    /// Base 16 / 8 / 4.
    pub resolution: u32,
    /// `neg`, `ecn2`, `pos`, `bw`, `bw-c41` (as `scan --film`).
    pub film: String,
    /// The IR lane was scanned (strip-ir.raw).
    pub ir: bool,
}

impl ModeT {
    pub fn of(m: Mode, ir: bool) -> ModeT {
        ModeT { resolution: m.res.arg().parse().unwrap_or(16), film: m.film.arg().into(), ir }
    }
    pub fn mode(&self) -> Result<Mode, String> {
        Ok(Mode {
            res: Resolution::parse(&self.resolution.to_string()).ok_or(format!("{SCAN_FILE}: resolution {}", self.resolution))?,
            film: FilmType::parse(&self.film).ok_or(format!("{SCAN_FILE}: film {:?}", self.film))?,
        })
    }
}

/// The unit's calibration-EEPROM values used for this resolution.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Eeprom {
    pub offset: u32,
    pub motor_speed: u32,
    pub motor_adjust: u32,
}

/// The sensor window and light configuration.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Window {
    /// The resolution entry (`Base 16 + IR`).
    pub entry: String,
    pub reg4: u32,
    pub reg5: u32,
    pub four_line: bool,
    pub pixels: u32,
    pub period: u32,
    pub integration: u32,
    /// Film colour and TLB's light config.
    pub film: String,
    pub light_config: String,
    /// Density D per channel R, G, B.
    pub density: Vec<f64>,
    /// DetectWhite_G / DetectFilm_G.
    pub detect_white: f64,
    pub detect_film: f64,
}

/// The corrections (calibration results) the scan ran with; R, G, B.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Corrections {
    pub offsets: Vec<i64>,
    pub gains: Vec<u32>,
    pub currents: Vec<u32>,
    pub open_gate_duties: Vec<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub film_duties: Option<Vec<f64>>,
    pub converged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
}

/// The scan itself.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScanT {
    /// LED on-times R, G, B.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_times: Option<Vec<u32>>,
    /// Positive film: the open-gate on-times that followed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_gate_on_times: Option<Vec<u32>>,
    pub motor_speed: u32,
    /// Line stagger of G and B behind R.
    pub stagger_g_lines: u32,
    pub stagger_b_lines: u32,
    /// Why the data flow ended (`FilmEnd`, `UserStop`, ...).
    pub end: String,
    pub lines_read: u64,
    pub lines_stored: u64,
    pub strip_raw_bytes: u64,
    /// Read line where the film started (strip.raw line 0) and ended, when seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub film_start_line: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub film_end_line: Option<u64>,
    pub threshold_white: f64,
    pub threshold_film: f64,
    pub data_seconds: f64,
    pub transfers: u64,
    pub timeouts: u32,
    pub markers_ok: bool,
    pub total_seconds: f64,
}

/// The files the scan wrote beside strip.raw.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Files {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub neg_matrix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strip_png: Option<String>,
}

/// The IR lane.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IrT {
    pub file: String,
    pub current: u32,
    pub density: f64,
    pub open_gate_duty: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub film_duty: Option<f64>,
    pub scan_on_time: u32,
    pub max: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<String>,
}

/// The guide-threshold step before the scan.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GuideT {
    /// PicL data EEPROM bytes 2..9 as read.
    pub eeprom: Vec<u8>,
    /// New levels and thresholds were sent (RAM only).
    pub applied: bool,
    /// The DX reader's slicer levels the scan ran with: clock top, data top, clock bottom,
    /// data bottom (c0, d1, c2, d3).
    pub dx_levels: Vec<u8>,
}

/// The PicL's DX reading (0x90 replies).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DxT {
    /// The DX session was started (0x91).
    pub started: bool,
    /// The raw 0x90 reply data bytes in read order (TMR1 hi lo, count, records of 5).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replies: Vec<String>,
    #[serde(default)]
    pub codes: u32,
    #[serde(default)]
    pub valid: u32,
    /// The voted film code, if any valid code was read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub votes: Option<u32>,
}

/// The raw DX sensor trace and our decode of it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DxRawT {
    pub file: String,
    pub samples: u64,
    pub busy: u64,
    /// Our decode (`dx-soft`): the voted film code, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soft_product: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soft_generation: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soft_votes: Option<u32>,
}

/// A cut-strips roll (the roll folder's own scan.toml).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RollT {
    /// Strips in this file's [[strip]] tables; the folders are listed in roll.toml.
    pub strips: u32,
    /// Why the last scan of the roll ended.
    pub end: String,
}

/// One strip of a cut-strips roll.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StripT {
    pub name: String,
    pub end: String,
    pub lines_stored: u64,
    pub data_seconds: f64,
}

/// The log: the scan's summary lines as shown (the job's `Event::Note` lines).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Log {
    pub lines: Vec<String>,
}

/// A scan.toml.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScanDoc {
    pub format: String,
    pub version: u32,
    /// Set when the file was converted from an older scan.txt (+ dx.txt): only [mode], [dx] and
    /// [log] are filled then; the readers take everything else from the log lines.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub converted_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scanner: Option<Scanner>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<ModeT>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eeprom: Option<Eeprom>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<Window>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corrections: Option<Corrections>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scan: Option<ScanT>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Files>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ir: Option<IrT>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guide: Option<GuideT>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dx: Option<DxT>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dx_raw: Option<DxRawT>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roll: Option<RollT>,
    #[serde(rename = "strip", skip_serializing_if = "Vec::is_empty")]
    pub strips: Vec<StripT>,
    pub log: Log,
}

impl ScanDoc {
    /// An empty document of the current format and version.
    pub fn new() -> ScanDoc {
        ScanDoc { format: SCAN_FORMAT.into(), version: SCAN_VERSION, ..ScanDoc::default() }
    }

    /// The file's text: a short comment, then the tables.
    pub fn to_toml(&self) -> String {
        // Pretty: long arrays (DX replies, log lines) one item per line.
        let body = toml::to_string_pretty(self).unwrap_or_else(|e| format!("# not serialised: {e}\n"));
        format!("{SCAN_HEAD}\n{}", join_number_arrays(&body))
    }

    pub fn from_toml(t: &str) -> Result<ScanDoc, String> {
        let d: ScanDoc = toml::from_str(t).map_err(|e| format!("{SCAN_FILE}: {e}"))?;
        if d.format != SCAN_FORMAT {
            return Err(format!("{SCAN_FILE}: format {:?}, not {SCAN_FORMAT:?}", d.format));
        }
        Ok(d)
    }

    /// The log as the old scan.txt held it: one line each, `\n` after each.
    pub fn text(&self) -> String {
        self.log.lines.iter().map(|l| format!("{l}\n")).collect()
    }
}

/// Pretty TOML with each multi-line array of numbers put back on one line (`gains = [13, 13, 13]`);
/// arrays of strings stay one item per line.
fn join_number_arrays(t: &str) -> String {
    let mut out = String::with_capacity(t.len());
    let lines: Vec<&str> = t.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i];
        if l.ends_with("= [") {
            let end = (i + 1..lines.len()).find(|&j| lines[j].trim() == "]");
            if let Some(end) = end {
                let items: Vec<&str> = lines[i + 1..end].iter().map(|x| x.trim().trim_end_matches(',')).collect();
                if items.iter().all(|x| x.parse::<f64>().is_ok() || *x == "true" || *x == "false") {
                    out.push_str(&format!("{}{}]\n", l, items.join(", ")));
                    i = end + 1;
                    continue;
                }
            }
        }
        out.push_str(l);
        out.push('\n');
        i += 1;
    }
    out
}

/// A scan folder's metadata: its scan.toml, or the log lines of an older scan.txt (with the
/// folder's dx.txt replies left to [`crate::session::dx::read_dir`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ScanMeta {
    pub doc: ScanDoc,
    /// Read from a scan.toml (false: a scan.txt, structured tables all empty).
    pub toml: bool,
}

impl ScanMeta {
    /// `dir/scan.toml`, else `dir/scan.txt` (folders and packed rolls); `NotFound` when neither.
    pub fn read_dir(dir: &Path) -> std::io::Result<ScanMeta> {
        match crate::pack::read_to_string(&dir.join(SCAN_FILE)) {
            Ok(t) => ScanDoc::from_toml(&t)
                .map(|doc| ScanMeta { doc, toml: true })
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{}: {e}", dir.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let t = crate::pack::read_to_string(&dir.join(SCAN_TXT))?;
                Ok(ScanMeta::from_txt(&t))
            }
            Err(e) => Err(e),
        }
    }

    /// An older scan.txt: its lines become the log.
    pub fn from_txt(t: &str) -> ScanMeta {
        let doc = ScanDoc { log: Log { lines: t.lines().map(str::to_string).collect() }, ..ScanDoc::default() };
        ScanMeta { doc, toml: false }
    }

    /// The log lines as text (scan.txt's content for an older scan).
    pub fn text(&self) -> String {
        self.doc.text()
    }

    /// The scan's mode: [mode], else the `resolution` / `film` lines (a file without either is
    /// the v1 mode, Base 16 colour negative).
    pub fn mode(&self) -> Result<Mode, String> {
        match &self.doc.mode {
            Some(m) => m.mode(),
            None => Mode::from_text(&self.text()),
        }
    }

    /// The IR lane was scanned: [mode] ir, else an `ir:` line.
    pub fn ir(&self) -> bool {
        match &self.doc.mode {
            Some(m) => m.ir,
            None => self.doc.log.lines.iter().any(|l| l.starts_with("ir:")),
        }
    }

    /// The read line of the film start: [scan] film_start_line, else the `end:` line's `start: N`.
    pub fn film_start(&self) -> Option<usize> {
        if let Some(s) = &self.doc.scan {
            return s.film_start_line.map(|v| v as usize);
        }
        let l = self.doc.log.lines.iter().find(|l| l.starts_with("end:"))?;
        let i = l.find("start: ")? + 7;
        l[i..].split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
    }

    /// The DX reader's levels (c0, d1, c2, d3) the scan ran with: [guide] dx_levels, else the
    /// `DX clock levels` / `guide thresholds: EEPROM` lines.
    pub fn dx_levels(&self) -> Option<[u8; 4]> {
        if let Some(g) = &self.doc.guide {
            return <[u8; 4]>::try_from(g.dx_levels.as_slice()).ok();
        }
        crate::dxsoft::levels_from_scan_txt(&self.text())
    }

    /// The raw PicL 0x90 replies of a scan.toml's [dx] (`None`: no [dx] table or DX not started;
    /// an older scan keeps them in dx.txt).
    pub fn dx_replies(&self) -> Option<Result<Vec<Vec<u8>>, String>> {
        let d = self.doc.dx.as_ref().filter(|d| d.started)?;
        Some(
            d.replies
                .iter()
                .enumerate()
                .map(|(n, r)| parse_hex_bytes(r).map_err(|e| format!("{SCAN_FILE} [dx] replies[{n}]: {e}")))
                .collect(),
        )
    }

    /// Gains, LED currents and open-gate duties (R, G, B) of the corrections: [corrections],
    /// else the `corrections:` line.
    pub fn corrections(&self) -> Option<([f64; 3], [f64; 3], [f64; 3])> {
        let three = |v: Vec<f64>| <[f64; 3]>::try_from(v).ok();
        if let Some(c) = &self.doc.corrections {
            return Some((
                three(c.gains.iter().map(|&x| x as f64).collect())?,
                three(c.currents.iter().map(|&x| x as f64).collect())?,
                three(c.open_gate_duties.clone())?,
            ));
        }
        let l = self.doc.log.lines.iter().find(|l| l.starts_with("corrections:"))?;
        let list = |k: &str| -> Option<[f64; 3]> {
            let i = l.find(&format!("{k} ["))? + k.len() + 2;
            let j = l[i..].find(']')? + i;
            three(l[i..j].split(',').map(|x| x.trim().parse().ok()).collect::<Option<Vec<f64>>>()?)
        };
        Some((list("gains")?, list("currents")?, list("open-gate duties")?))
    }
}

/// Cut strips, scan more: the roll's own scan file with `new`'s strips and log appended after a
/// `head` line (`scan more: strip_03, strip_04 ...`). `old` is the roll's file (an older
/// scan.txt: its lines become the log); `None` gives `new` with the head line.
pub fn merge_more(old: Option<ScanMeta>, head: &str, new: ScanDoc) -> ScanDoc {
    let Some(old) = old else {
        let mut d = new;
        d.log.lines.insert(0, head.to_string());
        return d;
    };
    let mut d = if old.toml { old.doc } else { ScanDoc { log: old.doc.log, ..new.clone() } };
    if !old.toml {
        d.strips.clear();
    }
    d.format = SCAN_FORMAT.into();
    d.version = SCAN_VERSION;
    if d.mode.is_none() {
        d.mode = new.mode.clone();
    }
    if d.scanner.is_none() {
        d.scanner = new.scanner.clone();
    }
    d.strips.extend(new.strips.iter().cloned());
    d.roll = new.roll.map(|r| RollT { strips: d.strips.len() as u32, ..r });
    d.log.lines.push(head.to_string());
    d.log.lines.extend(new.log.lines);
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The structured keys win over the log; an older scan.txt reads through its lines.
    #[test]
    fn scan_toml_and_old_scan_txt_read_alike() {
        let txt = "model F-135 Plus\nresolution 8\nfilm bw\nend: FilmEnd; lines read 10, stored 5 (strip.raw: 0 bytes), film Ended { start: 42, end: 50 }, thresholds white 1 / film 2\nir: x\n";
        let old = ScanMeta::from_txt(txt);
        let mode = Mode { res: Resolution::Base8, film: FilmType::Bw };
        assert_eq!((old.mode(), old.film_start(), old.ir()), (Ok(mode), Some(42), true));
        let mut d = ScanDoc::new();
        d.mode = Some(ModeT::of(mode, false));
        d.scan = Some(ScanT { film_start_line: Some(42), end: "FilmEnd".into(), ..ScanT::default() });
        d.dx = Some(DxT { started: true, replies: vec![hex_bytes(&[9, 0x9C, 2])], ..DxT::default() });
        d.log.lines = txt.lines().map(str::to_string).collect();
        d.corrections = Some(Corrections { gains: vec![13, 13, 13], open_gate_duties: vec![0.5, 0.4, 0.15], ..Corrections::default() });
        let back = ScanDoc::from_toml(&d.to_toml()).unwrap();
        assert_eq!(back, d);
        let m = ScanMeta { doc: back, toml: true };
        assert_eq!((m.mode(), m.film_start(), m.ir(), m.text()), (Ok(mode), Some(42), false, txt.to_string()));
        assert_eq!(m.dx_replies(), Some(Ok(vec![vec![9, 0x9C, 2]])));
    }
}
