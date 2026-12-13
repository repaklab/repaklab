//! Our metadata files as TOML (user decision 2026-12-11): a strip's `scan.toml` (what the
//! scan was, how it was set up, what it read, and its log), and small helpers the other TOML
//! files share (`edits.toml`, `roll.toml`, `frames.toml`). docs/design/session.md §11.12.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::session::mode::{FilmType, Mode, Resolution};

/// The scan file of a strip (and of a cut-strips roll's root) inside a packed roll.
pub const SCAN_FILE: &str = "scan.toml";
/// `format` of a scan.toml.
pub const SCAN_FORMAT: &str = "repak-lab scan";
/// `version` of the scan.toml this code writes.
pub const SCAN_VERSION: u32 = 1;

/// Whether a file's `format` is ours (`repak-lab <kind>`), accepting the name files were written
/// with before the rename to Repak Lab (`pakon-fx35 <kind>`, before 2026-12-13).
pub fn format_is(found: &str, ours: &str) -> bool {
    found == ours || found.strip_prefix("pakon-fx35 ") == ours.strip_prefix("repak-lab ")
}

const SCAN_HEAD: &str = "# repak-lab scan: the scanner, mode and settings of this scan and what it read.\n\
# [log] lines is the scan's summary exactly as the program showed it. Values are as read from the\n\
# scanner (lines, pixels, raw codes); times in seconds.\n";

/// A TOML string literal (quoted and escaped) for hand-laid-out files.
pub fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// Inverse of [`crate::session::hex`] (`"09 9C 02 ..."`, hex bytes separated by spaces).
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
    /// `neg`, `pos`, `bw`, `bw-c41` (as `scan --film`).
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

/// The files the scan wrote beside strip.raw. (An older `strip_png` key is ignored: no
/// quick-look picture is written since 2026-12-11.)
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Files {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub neg_matrix: Option<String>,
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

/// A cut-strips roll (the roll's own scan.toml at the archive's root).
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
        if !format_is(&d.format, SCAN_FORMAT) {
            return Err(format!("{SCAN_FILE}: format {:?}, not {SCAN_FORMAT:?}", d.format));
        }
        Ok(d)
    }

    /// The log lines as text: one line each, `\n` after each.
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

/// A strip's metadata: its scan.toml.
#[derive(Debug, Clone, PartialEq)]
pub struct ScanMeta {
    pub doc: ScanDoc,
}

impl ScanMeta {
    /// `dir/scan.toml` (folders and packed rolls); `NotFound` when there is none.
    pub fn read_dir(dir: &Path) -> std::io::Result<ScanMeta> {
        let t = crate::pack::read_to_string(&dir.join(SCAN_FILE))?;
        ScanDoc::from_toml(&t)
            .map(|doc| ScanMeta { doc })
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{}: {e}", dir.display())))
    }

    /// The log lines as text.
    pub fn text(&self) -> String {
        self.doc.text()
    }

    /// The scan's mode: [mode]; a file without it is an error.
    pub fn mode(&self) -> Result<Mode, String> {
        match &self.doc.mode {
            Some(m) => m.mode(),
            None => Err(format!("{SCAN_FILE}: no [mode]")),
        }
    }

    /// The IR lane was scanned: [mode] ir (false without [mode]).
    pub fn ir(&self) -> bool {
        self.doc.mode.as_ref().is_some_and(|m| m.ir)
    }

    /// The read line of the film start: [scan] film_start_line, if known.
    pub fn film_start(&self) -> Option<usize> {
        self.doc.scan.as_ref()?.film_start_line.map(|v| v as usize)
    }

    /// The DX reader's levels (c0, d1, c2, d3) the scan ran with: [guide] dx_levels, if known.
    pub fn dx_levels(&self) -> Option<[u8; 4]> {
        <[u8; 4]>::try_from(self.doc.guide.as_ref()?.dx_levels.as_slice()).ok()
    }

    /// The raw PicL 0x90 replies of a scan.toml's [dx] (`None`: no [dx] table or DX not started).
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

    /// Gains, LED currents and open-gate duties (R, G, B) of the corrections: [corrections], if
    /// known.
    pub fn corrections(&self) -> Option<([f64; 3], [f64; 3], [f64; 3])> {
        let three = |v: Vec<f64>| <[f64; 3]>::try_from(v).ok();
        let c = self.doc.corrections.as_ref()?;
        Some((
            three(c.gains.iter().map(|&x| x as f64).collect())?,
            three(c.currents.iter().map(|&x| x as f64).collect())?,
            three(c.open_gate_duties.clone())?,
        ))
    }
}

/// Cut strips, scan more: the roll's own scan file with `new`'s strips and log appended after a
/// `head` line (`scan more: strip_03, strip_04 ...`). `old` is the roll's file; `None` gives
/// `new` with the head line.
pub fn merge_more(old: Option<ScanMeta>, head: &str, new: ScanDoc) -> ScanDoc {
    let Some(old) = old else {
        let mut d = new;
        d.log.lines.insert(0, head.to_string());
        return d;
    };
    let mut d = old.doc;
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

    /// A scan.toml reads back through its tables; the log is only kept, never parsed.
    #[test]
    fn scan_toml_reads_back() {
        let txt = "model F-135 Plus\nresolution 8\nfilm bw\nend: FilmEnd; lines read 10, stored 5 (strip.raw: 0 bytes), film Ended { start: 42, end: 50 }, thresholds white 1 / film 2\nir: x\n";
        let mode = Mode { res: Resolution::Base8, film: FilmType::Bw };
        // Without [mode] the mode is an error, not a default; the log lines are not read.
        let bare = ScanMeta { doc: ScanDoc { log: Log { lines: txt.lines().map(str::to_string).collect() }, ..ScanDoc::new() } };
        assert!(bare.mode().is_err());
        assert_eq!((bare.film_start(), bare.ir(), bare.dx_levels()), (None, false, None));
        let mut d = ScanDoc::new();
        d.mode = Some(ModeT::of(mode, false));
        d.scan = Some(ScanT { film_start_line: Some(42), end: "FilmEnd".into(), ..ScanT::default() });
        d.dx = Some(DxT { started: true, replies: vec![crate::session::hex(&[9, 0x9C, 2])], ..DxT::default() });
        d.log.lines = txt.lines().map(str::to_string).collect();
        d.corrections = Some(Corrections { gains: vec![13, 13, 13], open_gate_duties: vec![0.5, 0.4, 0.15], ..Corrections::default() });
        let back = ScanDoc::from_toml(&d.to_toml()).unwrap();
        assert_eq!(back, d);
        let m = ScanMeta { doc: back };
        assert_eq!((m.mode(), m.film_start(), m.ir(), m.text()), (Ok(mode), Some(42), false, txt.to_string()));
        assert_eq!(m.dx_replies(), Some(Ok(vec![vec![9, 0x9C, 2]])));
    }
}
