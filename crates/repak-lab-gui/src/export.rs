//! Kodak-style rendering for the roll view and the export pipeline (docs/design/gui.md §3.3,
//! §4.7). Offline: reads only the roll file; never touches a device.
//!
//! [`Kd`] holds Kodak's bundled data, the film code from the scan's DX replies (scan.toml [dx]; same rule as the
//! CLI's `frames`: the voted code if enough valid codes agree) and a cache of per-frame
//! statistics keyed by the box geometry, so an edit recomputes only the frames it touched. The
//! roll balance ([`Bal`]) is made over the frames marked Use, in film order.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use repak_lab::adjust::{Adjust, Domain};
use repak_lab::colour::{Path as ColourPath, Render};
use repak_lab::render::{FrameStats, Image12, Kodak, RollBalance, ScpLut};
use repak_lab::ir::{Cleaner, Patch};
use repak_lab::print;
use repak_lab::roll::{FilmChoice, FrameBox, Orient, Rgb8, Roll, export as wr};
use repak_lab::session::dx::ProdTable;

use crate::films::{self, Film};

/// A box's geometry: first line, last line, first pixel, last pixel.
pub type Geom = [usize; 4];

pub fn geom(b: &FrameBox) -> Geom {
    [b.first_line, b.last_line, b.first_px, b.last_px]
}

/// The frame `b` as TLB's 12-bit output at 1/`scale` size (point-sampled along the film,
/// averaged over `scale` pixels across it), film travel along the width, pixel 0 at the top.
/// At scale 1 this is exactly what `frames --kodak` renders from. With `patch` the IR-cleaned
/// pixels replace the scanned ones.
pub fn frame12(roll: &Roll, render: &Render, b: &FrameBox, scale: usize, patch: Option<&Patch>) -> Result<Image12, String> {
    let scale = scale.max(1);
    let (fw, fh) = (b.lines(), b.pixels());
    let (w, h) = ((fw / scale).max(1), (fh / scale).max(1));
    let mut data = vec![0u16; w * h * 3];
    roll.box_x14(b, scale, patch, |x, line| {
        let x = x / scale;
        if x >= w {
            return;
        }
        for y in 0..h {
            let n = scale.min(fh - y * scale).max(1);
            let mut acc = [0u32; 3];
            for k in 0..n {
                let o = render.kodak.pixel(line[y * scale + k]);
                for c in 0..3 {
                    acc[c] += o[c] as u32;
                }
            }
            for c in 0..3 {
                data[(y * w + x) * 3 + c] = (acc[c] / n as u32) as u16;
            }
        }
    })
    .map_err(|e| e.to_string())?;
    Ok(Image12 { w, h, data })
}

/// The display values of the frame as 16 bits (what the `frames` TIFFs hold), full size; with
/// `patch` IR-cleaned, with the user's adjustments `adj`.
pub fn plain16(roll: &Roll, render: &Render, b: &FrameBox, patch: Option<&Patch>, adj: &Adjust) -> Result<(usize, usize, Vec<u16>), String> {
    let (w, h, x) = roll.frame_x(b, render, 1, patch, adj).map_err(|e| e.to_string())?;
    Ok((w, h, x.iter().map(|v| (v * 65535.0).round() as u16).collect()))
}

/// The plain rendering's display values (from `Roll::frame_x` without adjustments) with the
/// adjustments, to 8-bit display RGB, turned (as `Roll::frame_rgb8_adjusted`).
pub fn plain_finish(render: &Render, w: usize, h: usize, mut x: Vec<f32>, orient: Orient, adj: &Adjust, scale: usize) -> Rgb8 {
    adj.apply_display(&mut x, w, h, render, scale);
    let lut = repak_lab::session::scan::display_lut8();
    let data: Vec<u8> = x.iter().map(|v| lut[(v * 4095.0).round().clamp(0.0, 4095.0) as usize]).collect();
    let (w, h, rgb) = orient.apply(&data, w, h);
    Rgb8 { w, h, rgb }
}

/// A square of up to 9 x 9 pixels of box `b` around strip line `line`, pixel `px`.
fn sample_box(b: &FrameBox, line: usize, px: usize) -> FrameBox {
    let (l, p) = (line.clamp(b.first_line, b.last_line), px.clamp(b.first_px, b.last_px));
    FrameBox {
        first_line: l.saturating_sub(4).max(b.first_line),
        last_line: (l + 4).min(b.last_line),
        first_px: p.saturating_sub(4).max(b.first_px),
        last_px: (p + 4).min(b.last_px),
        ..*b
    }
}

fn mean3(v: impl Iterator<Item = f32>) -> [f32; 3] {
    let (mut s, mut n) = ([0f32; 3], 0usize);
    for (k, x) in v.enumerate() {
        s[k % 3] += x;
        n += 1;
    }
    s.map(|t| t / (n / 3).max(1) as f32)
}

/// The plain rendering's code values (before the adjustments) around strip line `line`, pixel
/// `px` of box `b` (the neutral picker on the plain rendering).
pub fn sample_plain(roll: &Roll, render: &Render, b: &FrameBox, line: usize, px: usize) -> Result<[f32; 3], String> {
    let (_, _, x) = roll.frame_x(&sample_box(b, line, px), render, 1, None, &Adjust::NONE).map_err(|e| e.to_string())?;
    Ok(Domain::plain(render).to_cv(mean3(x.into_iter())))
}

/// The IR patch of box `b` when cleaning is asked for and the roll has an IR plane.
pub fn ir_patch(roll: &Roll, ir: Option<&Cleaner>, b: &FrameBox) -> Result<Option<Arc<Patch>>, String> {
    match ir {
        Some(c) => c.patch(roll, b).map(Some).map_err(|e| format!("dust removal: {e}")),
        None => Ok(None),
    }
}

/// The roll balance and the geometries (film order) it was made over.
pub struct Bal {
    pub key: Vec<Geom>,
    pub rb: RollBalance,
}

impl Bal {
    pub fn index_of(&self, b: &FrameBox) -> Option<usize> {
        let g = geom(b);
        self.key.iter().position(|k| *k == g)
    }
}

/// Kodak's rendering for one opened roll.
pub struct Kd {
    kodak: Arc<Kodak>,
    base: [i64; 3],
    /// The film code the scan read (scan.toml [dx]) and what it said.
    scan_dx: Option<(i16, i16)>,
    scan_note: String,
    /// The bundled film table (for the picker) and its list.
    pub table: ProdTable,
    pub films: Vec<Film>,
    stats: Mutex<HashMap<Geom, Arc<FrameStats>>>,
}

impl Kd {
    /// `None` for anything but colour negative (the only implemented Kodak path); the error text
    /// when the bundle cannot be loaded.
    pub fn new(roll: &Roll, render: &Render) -> Option<Result<Kd, String>> {
        if !ColourPath::of(roll.mode.film).colour_negative() {
            return None;
        }
        let base = render.display.as_ref()?.base.map(|v| v as i64);
        Some(Kodak::shared().and_then(|kodak| {
            let (scan_dx, scan_note) = roll_film_code(roll);
            let table = ProdTable::bundled()?;
            let films = films::list();
            Ok(Kd { kodak, base, scan_dx, scan_note, table, films, stats: Mutex::new(HashMap::new()) })
        }))
    }

    /// Where the adjustments work in Kodak's rendering (from its ICC chain).
    pub fn adjust_domain(&self) -> Domain {
        self.kodak.adjust_domain
    }

    /// The film code the scan itself read, if any.
    pub fn scan_code(&self) -> Option<(i16, i16)> {
        self.scan_dx
    }

    /// The film's name and ISO for the exported files' metadata: the user's choice, or the code
    /// the scan read; `None` for unknown or other film (no code to name).
    pub fn film_meta(&self, c: FilmChoice) -> Option<(String, u32)> {
        let (p, g) = match c {
            FilmChoice::Code(p, g) => (p, g),
            FilmChoice::FromScan => self.scan_dx.and_then(|(p, g)| Some((u8::try_from(p).ok()?, u8::try_from(g).ok()?)))?,
            _ => return None,
        };
        films::name_iso(&self.table, p, g)
    }

    /// The code Kodak's roll correction gets for the user's choice, and a line saying why.
    pub fn resolve(&self, c: FilmChoice) -> (Option<(i16, i16)>, String) {
        match c {
            FilmChoice::FromScan => (self.scan_dx, self.scan_note.clone()),
            FilmChoice::Unknown => (None, "film chosen: unknown (no film code)".into()),
            // Kodak's correction checks only that a code is present (render::analyse_roll).
            FilmChoice::Other => (Some((0, 0)), "film chosen: other colour negative film".into()),
            FilmChoice::Code(p, g) => {
                let name = films::describe(&self.table, p, g).unwrap_or_else(|| format!("code {p}-{g}"));
                (Some((p as i16, g as i16)), format!("film chosen by the user: {name}"))
            }
        }
    }

    fn stats_of(&self, roll: &Roll, render: &Render, b: &FrameBox) -> Result<FrameStats, String> {
        // The roll balance is measured on the frames as scanned (IR cleaning changes a few
        // percent of the pixels and is a per-roll switch; the balance stays the same either way).
        let img = frame12(roll, render, b, 1, None)?;
        self.kodak.frame_stats(&img)
    }

    /// The balance over `boxes` (film order). Statistics come from the cache or are computed on
    /// up to four threads; the cache keeps only these boxes afterwards.
    pub fn balance(&self, roll: &Roll, render: &Render, boxes: &[FrameBox], dx: Option<(i16, i16)>) -> Result<Bal, String> {
        let keys: Vec<Geom> = boxes.iter().map(geom).collect();
        let missing: Vec<usize> = {
            let c = self.stats.lock().map_err(|_| "statistics cache poisoned".to_string())?;
            (0..keys.len()).filter(|&i| !c.contains_key(&keys[i])).collect()
        };
        let next = AtomicUsize::new(0);
        let err: Mutex<Option<String>> = Mutex::new(None);
        let n = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(1, 4).min(missing.len().max(1));
        std::thread::scope(|s| {
            for _ in 0..n {
                s.spawn(|| {
                    loop {
                        let k = next.fetch_add(1, Ordering::Relaxed);
                        if k >= missing.len() || err.lock().is_ok_and(|e| e.is_some()) {
                            break;
                        }
                        let i = missing[k];
                        match self.stats_of(roll, render, &boxes[i]) {
                            Ok(st) => {
                                if let Ok(mut c) = self.stats.lock() {
                                    c.insert(keys[i], Arc::new(st));
                                }
                            }
                            Err(e) => {
                                if let Ok(mut g) = err.lock() {
                                    *g = Some(format!("frame {}: {e}", i + 1));
                                }
                            }
                        }
                    }
                });
            }
        });
        if let Some(e) = err.into_inner().ok().flatten() {
            return Err(e);
        }
        let v: Vec<Arc<FrameStats>> = {
            let mut c = self.stats.lock().map_err(|_| "statistics cache poisoned".to_string())?;
            c.retain(|k, _| keys.contains(k));
            keys.iter().map(|k| c.get(k).cloned().ok_or_else(|| "missing frame statistics".to_string())).collect::<Result<_, _>>()?
        };
        let refs: Vec<&FrameStats> = v.iter().map(|a| &**a).collect();
        let rb = self.kodak.analyse_roll(&refs, self.base, ScpLut::Identity, dx);
        Ok(Bal { key: keys, rb })
    }

    /// The frame in Kodak's rendering at 1/`scale` size, 8-bit sRGB, turned by `orient`. The
    /// balance is the roll's (made at full size); a reduced frame only sets the pixel count.
    /// With `patch` the IR-cleaned pixels go in.
    /// `adj`: the user's adjustments, applied before Kodak's ICC step (repak_lab::adjust).
    #[allow(clippy::too_many_arguments)]
    pub fn render(&self, roll: &Roll, render: &Render, bal: &Bal, b: &FrameBox, scale: usize, orient: Orient, patch: Option<&Patch>, adj: &Adjust) -> Result<Rgb8, String> {
        let img = self.prepared(roll, render, bal, b, scale, patch)?;
        Ok(self.finish(img, orient, adj, scale))
    }

    /// The frame through Kodak's steps before the adjustments (balance, falloff), not turned.
    pub fn prepared(&self, roll: &Roll, render: &Render, bal: &Bal, b: &FrameBox, scale: usize, patch: Option<&Patch>) -> Result<Image12, String> {
        let i = bal.index_of(b).ok_or("the frame is not part of the roll balance")?;
        let mut img = frame12(roll, render, b, scale, patch)?;
        self.kodak.prepare(&mut img, &bal.rb, i, false)?;
        Ok(img)
    }

    /// A [`Self::prepared`] image with the adjustments, to 8-bit sRGB, turned.
    pub fn finish(&self, mut img: Image12, orient: Orient, adj: &Adjust, scale: usize) -> Rgb8 {
        let rgb = self.kodak.finish(&mut img, adj, scale);
        let (w, h, rgb) = orient.apply(&rgb, img.w, img.h);
        Rgb8 { w, h, rgb }
    }

    /// The balanced 12-bit values (before the adjustments) around strip line `line`, pixel `px`
    /// of box `b`: the mean over a small square (the neutral picker). Lens falloff is left out.
    pub fn sample(&self, roll: &Roll, render: &Render, bal: &Bal, b: &FrameBox, line: usize, px: usize) -> Result<[f32; 3], String> {
        let i = bal.index_of(b).ok_or("the frame is not part of the roll balance")?;
        let sb = sample_box(b, line, px);
        let mut img = frame12(roll, render, &sb, 1, None)?;
        Kodak::balance(&mut img, &bal.rb, i);
        Ok(mean3(img.data.iter().map(|&v| v as f32)))
    }
}

/// The roll's film code: each strip's ([`repak_lab::roll::Part::film_code`]) in turn (an
/// uncut roll has one, a cut-strips roll one per strip), the first strip that has one;
/// otherwise the first strip's note.
fn roll_film_code(roll: &Roll) -> (Option<(i16, i16)>, String) {
    let mut first = None;
    for p in &roll.parts {
        let (code, note) = p.film_code();
        if code.is_some() {
            let note = if roll.parts.len() > 1 { format!("{note}, strip {}", p.dir.file_name().unwrap_or_default().to_string_lossy()) } else { note };
            return (code, note);
        }
        first.get_or_insert(note);
    }
    (None, first.unwrap_or_else(|| "no film code read".into()))
}

// ---- export ------------------------------------------------------------------------------

/// What to write.
#[derive(Clone)]
pub struct ExportJob {
    pub dir: PathBuf,
    pub tiff: bool,
    pub jpeg: bool,
    pub png: bool,
    pub quality: u8,
    /// 8-bit files in Kodak's rendering (else plain).
    pub kodak8: bool,
    /// The film choice of the roll (its code goes to Kodak's roll correction).
    pub film: FilmChoice,
    /// Frames to write: roll position (0-based), box, orientation.
    pub frames: Vec<(usize, FrameBox, Orient)>,
    /// Every box marked Use, in scan order (the roll balance is made over these).
    pub included: Vec<FrameBox>,
    /// Remove dust and scratches with the roll's IR plane (when it has one).
    pub ir_clean: bool,
    /// The roll's adjustments, for frames without their own (`FrameBox::adjust`).
    pub roll_adjust: Adjust,
    /// Frame label per entry of `frames` (the DX label on the film edge, else the 2-digit place
    /// in the shown order; the `%frame%` value and the label inside the files); empty = derive
    /// them from the boxes of `frames` and the roll's DX codes ([`labels_of`]).
    pub labels: Vec<String>,
    /// The file-name pattern ([`DEFAULT_PATTERN`] when empty), see [`expand`].
    pub pattern: String,
    /// What to do with a target file that is already there.
    pub existing: Existing,
    /// Also write print-ready pages (docs/design/print.md).
    pub print: Option<PrintJob>,
}

/// Print-ready pages of an export (docs/design/print.md §3): JPEGs laid out on a paper size.
#[derive(Clone, Debug, PartialEq)]
pub struct PrintJob {
    pub sheet: print::Sheet,
    /// Prints of each frame (single and grid pages).
    pub copies: usize,
    /// Caption pattern under each print (`%var%` as in file names); empty for none.
    pub caption: String,
}

/// JPEG quality of print pages.
const PRINT_QUALITY: u8 = 95;

/// The frames of an export as the print planner sees them: full-size picture after orientation,
/// label, caption.
fn print_frames(pj: &PrintJob, frames: &[(usize, FrameBox, Orient)], labels: &[String], ctx: &NameCtx, kodak: &[bool]) -> Vec<print::Frame> {
    frames
        .iter()
        .enumerate()
        .map(|(n, (_, b, o))| {
            let (w, h) = if o.quarter_turns % 2 == 1 { (b.pixels(), b.lines()) } else { (b.lines(), b.pixels()) };
            let colour = if kodak.get(n).copied().unwrap_or(false) { "kodak" } else { "plain" };
            let caption = if pj.caption.trim().is_empty() { String::new() } else { expand(&pj.caption, ctx, &labels[n], n + 1, colour) };
            print::Frame { w, h, label: labels[n].clone(), caption, copies: pj.copies.max(1) }
        })
        .collect()
}

/// The pages of `pj` for `frames` (`dpi`: a different resolution, for a preview).
pub fn print_plan(
    pj: &PrintJob,
    frames: &[(usize, FrameBox, Orient)],
    labels: &[String],
    ctx: &NameCtx,
    kodak: &[bool],
    dpi: Option<u32>,
) -> Result<print::Plan, String> {
    let mut sheet = pj.sheet.clone();
    if let Some(d) = dpi {
        sheet.dpi = d;
    }
    let pf = print_frames(pj, frames, labels, ctx, kodak);
    let mut header = ctx.roll.clone();
    if !ctx.film.is_empty() {
        header.push_str(&format!("  \u{b7}  {}", ctx.film));
    }
    header.push_str(&format!("  \u{b7}  {} frame{}", pf.len(), if pf.len() == 1 { "" } else { "s" }));
    print::plan(&sheet, &pf, &header)
}

/// The file names of the planned pages: one print per page `<8-bit stem>_print.jpg` (`_2`, ...
/// for copies), grid sheets `<roll>_sheet_NN.jpg`, index sheets `<roll>_index_NN.jpg`.
fn print_names(pj: &PrintJob, plan: &print::Plan, names: &[(String, String)], ctx: &NameCtx) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let roll = clean_name(&ctx.roll);
    plan.pages
        .iter()
        .enumerate()
        .map(|(k, page)| {
            let base = match pj.sheet.layout {
                print::Layout::Single => format!("{}_print", names[page.cells[0].frame].1),
                print::Layout::Grid { .. } => format!("{roll}_sheet_{:02}", k + 1),
                print::Layout::Index { .. } => format!("{roll}_index_{:02}", k + 1),
            };
            let mut name = format!("{base}.jpg");
            let mut c = 2;
            while !seen.insert(name.to_lowercase()) {
                name = format!("{base}_{c}.jpg");
                c += 1;
            }
            name
        })
        .collect()
}

/// A print page as a JPEG with its density and the export's metadata.
fn write_print_jpeg(path: &Path, img: &Rgb8, dpi: u32, meta: &wr::ImageMeta) -> Result<(), String> {
    let f = std::fs::File::create_new(path).map_err(|e| e.to_string())?;
    let mut enc = jpeg_encoder::Encoder::new(std::io::BufWriter::new(f), PRINT_QUALITY);
    enc.set_density(jpeg_encoder::PixelDensity::dpi(dpi.min(u16::MAX as u32) as u16));
    for seg in wr::jpeg_app1(meta) {
        enc.add_app_segment(1, seg).map_err(|e| e.to_string())?;
    }
    let (w, h) = (u16::try_from(img.w).map_err(|_| "page too wide for JPEG")?, u16::try_from(img.h).map_err(|_| "page too tall for JPEG")?);
    enc.encode(&img.rgb, w, h, jpeg_encoder::ColorType::Rgb).map_err(|e| e.to_string())
}

/// What an export does with a file that already exists (the UI asks first, see
/// [`existing_targets`]; "Cancel" is the UI not starting the job).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Existing {
    /// Write the new file through `.part`, then put it in place of the old one.
    #[default]
    Replace,
    /// Leave existing files alone (counted as skipped).
    Skip,
}

/// The default file-name pattern: `frame_<DX label>`, else `frame_NN`.
pub const DEFAULT_PATTERN: &str = "frame_%frame%";

/// The roll-wide values a pattern can use.
#[derive(Debug, Clone, Default)]
pub struct NameCtx {
    pub roll: String,
    pub film: String,
    pub iso: String,
    pub date: String,
}

impl NameCtx {
    /// The roll file's stem, the film name and ISO (from `kd`, for the user's film choice) and the
    /// scan date. The scan time is not stored in scan.toml: the date is the one the roll file's
    /// name starts with (new rolls are named `YYYY-MM-DD_HHMM.fx35`), else the roll file's
    /// modification date, else empty.
    pub fn of(roll: &Roll, kd: Option<&Kd>, film: FilmChoice) -> NameCtx {
        let (name, iso) = kd.and_then(|k| k.film_meta(film)).map_or((String::new(), String::new()), |(n, i)| (n, i.to_string()));
        NameCtx { roll: roll_stem(&roll.dir), film: name, iso, date: roll_date(&roll.dir) }
    }
}

fn roll_stem(dir: &Path) -> String {
    dir.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

fn roll_date(dir: &Path) -> String {
    let stem = roll_stem(dir);
    let b = stem.as_bytes();
    let dated = b.len() >= 10 && b[..10].iter().enumerate().all(|(i, c)| if i == 4 || i == 7 { *c == b'-' } else { c.is_ascii_digit() });
    if dated {
        return stem[..10].to_string();
    }
    std::fs::metadata(dir).and_then(|m| m.modified()).map(|t| chrono::DateTime::<chrono::Local>::from(t).format("%Y-%m-%d").to_string()).unwrap_or_default()
}

/// The pattern with its variables replaced (case-insensitive; an unknown `%word%` stays as
/// typed). `frame`: the frame's label, `no`: its 1-based place in the export order, `colour`:
/// `kodak` or `plain`. Not yet cleaned for file systems ([`clean_name`]).
pub fn expand(pattern: &str, ctx: &NameCtx, frame: &str, no: usize, colour: &str) -> String {
    let mut out = String::new();
    let mut rest = pattern;
    while let Some(i) = rest.find('%') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let known = after.find('%').and_then(|j| {
            let v = match after[..j].to_ascii_lowercase().as_str() {
                "frame" => frame.to_string(),
                "no" => format!("{no:02}"),
                "roll" => ctx.roll.clone(),
                "film" => ctx.film.clone(),
                "iso" => ctx.iso.clone(),
                "date" => ctx.date.clone(),
                "colour" => colour.to_string(),
                _ => return None,
            };
            Some((v, j))
        });
        match known {
            Some((v, j)) => {
                out.push_str(&v);
                rest = &after[j + 1..];
            }
            None => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// A file-name stem that is valid on Windows, macOS and Linux: `<>:"/\|?*` and control characters
/// become `_`, trailing dots and spaces go, a Windows reserved device name (CON, PRN, AUX, NUL,
/// COM1-9, LPT1-9, also followed by `.something`) gets a leading `_`, the length is capped.
/// May return an empty string.
pub fn clean_name(s: &str) -> String {
    let mut t: String = s.chars().map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c }).collect();
    t = t.chars().take(150).collect();
    let t = t.trim_end_matches(['.', ' ']).trim_start();
    let head = t.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let reserved = matches!(head.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (head.len() == 4 && (head.starts_with("COM") || head.starts_with("LPT")) && head.as_bytes()[3].is_ascii_digit() && head.as_bytes()[3] != b'0');
    if reserved { format!("_{t}") } else { t.to_string() }
}

/// The cleaned stem of one file; an empty pattern or an empty result gives the default pattern's.
fn stem_of(pattern: &str, ctx: &NameCtx, frame: &str, no: usize, colour: &str) -> String {
    let p = if pattern.trim().is_empty() { DEFAULT_PATTERN } else { pattern };
    let s = clean_name(&expand(p, ctx, frame, no, colour));
    if s.is_empty() { clean_name(&expand(DEFAULT_PATTERN, ctx, frame, no, colour)) } else { s }
}

/// Gives each frame its file stems: one for the 16-bit TIFF (always `plain`) and one for the 8-bit
/// files (`kodak8[i]`: Kodak's rendering). Two frames with the same name: `_2`, `_3`, ...
fn plan_names(pattern: &str, ctx: &NameCtx, labels: &[String], kodak8: &[bool]) -> Vec<(String, String)> {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    labels
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let (a, b) = (stem_of(pattern, ctx, l, i + 1, "plain"), stem_of(pattern, ctx, l, i + 1, if kodak8[i] { "kodak" } else { "plain" }));
            let mut c = 1;
            loop {
                let sfx = if c == 1 { String::new() } else { format!("_{c}") };
                let (x, y) = (format!("{a}{sfx}"), format!("{b}{sfx}"));
                if !seen.contains(&x.to_lowercase()) && !seen.contains(&y.to_lowercase()) {
                    seen.insert(x.to_lowercase());
                    seen.insert(y.to_lowercase());
                    return (x, y);
                }
                c += 1;
            }
        })
        .collect()
}

/// The first `n` file names (with `ext`, e.g. `jpg`) the pattern gives for `labels` (the frames'
/// labels in export order), for the live preview of the pattern field. `colour`: `kodak` or
/// `plain`.
pub fn preview_names(pattern: &str, ctx: &NameCtx, labels: &[String], colour: &str, ext: &str, n: usize) -> Vec<String> {
    let kodak = vec![colour == "kodak"; labels.len()];
    plan_names(pattern, ctx, labels, &kodak).into_iter().take(n).map(|(_, s)| format!("{s}.{ext}")).collect()
}

/// A hint on a pattern for the field's note, `None` when nothing is worth saying: unknown
/// `%words%` (they stay as typed) and a pattern that gives every frame the same name.
pub fn pattern_note(pattern: &str) -> Option<String> {
    let mut unknown = Vec::new();
    let mut known = false;
    let mut rest = pattern;
    while let Some(i) = rest.find('%') {
        let after = &rest[i + 1..];
        match after.find('%') {
            Some(j) => {
                let w = after[..j].to_ascii_lowercase();
                if matches!(w.as_str(), "frame" | "no") {
                    known = true;
                }
                if matches!(w.as_str(), "frame" | "no" | "roll" | "film" | "iso" | "date" | "colour") {
                    rest = &after[j + 1..];
                } else {
                    unknown.push(format!("%{}%", &after[..j]));
                    rest = after;
                }
            }
            None => break,
        }
    }
    if !unknown.is_empty() {
        return Some(format!("Not a variable, kept as typed: {}", unknown.join(" ")));
    }
    (!pattern.trim().is_empty() && !known).then(|| "No %frame% or %no%: frames get _2, _3, ... after the first.".to_string())
}

/// The frame labels of `frames` (in the order shown) from the roll's DX codes: see
/// [`frame_labels`].
pub fn labels_of(roll: &Roll, frames: &[(usize, FrameBox, Orient)]) -> Vec<String> {
    // The roll's DX list (a cut-strips roll: every strip's, joined in feed order).
    let dx = roll.dx_list();
    let boxes: Vec<FrameBox> = frames.iter().map(|f| f.1).collect();
    frame_labels(dx.as_deref(), &boxes)
}

/// Frame labels of `boxes` given in the order shown: [`repak_lab::roll::frame_labels`].
pub fn frame_labels(dx: Option<&[repak_lab::dxframes::Entry]>, boxes: &[FrameBox]) -> Vec<String> {
    repak_lab::roll::frame_labels(dx, boxes)
}

/// Whether frame `b` will get Kodak's rendering in its 8-bit files, as far as it can be told
/// before the roll balance is made (the balance can still fail: then the file is plain).
fn predicts_kodak(job: &ExportJob, kd: Option<&Kd>, b: &FrameBox) -> bool {
    job.kodak8 && (job.jpeg || job.png || job.print.is_some()) && kd.is_some() && job.included.iter().any(|x| geom(x) == geom(b))
}

/// The files the job would write: `(path, exists now)`, every format. The names are those of
/// [`run_export`] (with `%colour%` as predicted before the balance is made).
pub fn target_files(job: &ExportJob, roll: &Roll, kd: Option<&Kd>) -> Vec<(PathBuf, bool)> {
    let kodak: Vec<bool> = job.frames.iter().map(|f| predicts_kodak(job, kd, &f.1)).collect();
    let names = job_names(job, roll, kd, &kodak);
    let mut v = Vec::new();
    if let Some(pj) = &job.print {
        let labels = if job.labels.len() == job.frames.len() { job.labels.clone() } else { labels_of(roll, &job.frames) };
        let ctx = NameCtx::of(roll, kd, job.film);
        if let Ok(plan) = print_plan(pj, &job.frames, &labels, &ctx, &kodak, None) {
            for n in print_names(pj, &plan, &names, &ctx) {
                let p = job.dir.join(n);
                let ex = p.exists();
                v.push((p, ex));
            }
        }
    }
    for (t, e) in &names {
        for (on, stem, ext) in [(job.tiff, t, "tif"), (job.png, e, "png"), (job.jpeg, e, "jpg")] {
            if on {
                let p = job.dir.join(format!("{stem}.{ext}"));
                let ex = p.exists();
                v.push((p, ex));
            }
        }
    }
    v
}

/// "N of M files already exist": the files of the job that are there now, and how many it
/// writes in all. Ask the user (Replace / Skip existing / Cancel) before starting a job when the
/// first is not empty.
pub fn existing_targets(job: &ExportJob, roll: &Roll, kd: Option<&Kd>) -> (Vec<PathBuf>, usize) {
    let all = target_files(job, roll, kd);
    let total = all.len();
    (all.into_iter().filter(|f| f.1).map(|f| f.0).collect(), total)
}

fn job_names(job: &ExportJob, roll: &Roll, kd: Option<&Kd>, kodak: &[bool]) -> Vec<(String, String)> {
    let labels = if job.labels.len() == job.frames.len() { job.labels.clone() } else { labels_of(roll, &job.frames) };
    plan_names(&job.pattern, &NameCtx::of(roll, kd, job.film), &labels, kodak)
}

#[derive(Debug, Default, Clone)]
pub struct ExportResult {
    /// Files written, new and replaced ones.
    pub written: usize,
    /// Of `written`: files that replaced an older one.
    pub replaced: usize,
    /// Files left alone ([`Existing::Skip`]).
    pub skipped: usize,
    pub failed: Vec<String>,
    pub cancelled: bool,
    /// Frames that wanted Kodak's rendering but got the plain one, with the reason.
    pub notes: Vec<String>,
}

impl ExportResult {
    pub fn text(&self) -> String {
        let s = |n: usize| if n == 1 { "" } else { "s" };
        let mut t = format!("Export finished: {} file{} written", self.written, s(self.written));
        if self.replaced > 0 {
            t.push_str(&format!(" ({} replaced)", self.replaced));
        }
        if self.skipped > 0 {
            t.push_str(&format!(", {} already there, skipped", self.skipped));
        }
        if !self.failed.is_empty() {
            t.push_str(&format!(", {} failed ({})", self.failed.len(), self.failed[0]));
        }
        if self.cancelled {
            t = format!("Export cancelled: {} file{} written", self.written, s(self.written));
        }
        t
    }
}

/// What [`publish`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wrote {
    New,
    Replaced,
    Skipped,
}

/// Writes `path` through `.part`, then puts it in place. An existing `path` is replaced
/// ([`Existing::Replace`]) or left alone ([`Existing::Skip`]).
fn publish(path: &Path, existing: Existing, make: impl FnOnce(&Path) -> Result<(), String>) -> Result<Wrote, String> {
    let there = path.exists();
    if there && existing == Existing::Skip {
        return Ok(Wrote::Skipped);
    }
    let part = PathBuf::from(format!("{}.part", path.display()));
    if let Err(e) = make(&part) {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    if there {
        if let Err(e) = replace_file(&part, path) {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
        return Ok(Wrote::Replaced);
    }
    if path.exists() && existing == Existing::Skip {
        // Appeared while we wrote.
        let _ = std::fs::remove_file(&part);
        return Ok(Wrote::Skipped);
    }
    std::fs::rename(&part, path).map_err(|e| e.to_string())?;
    Ok(Wrote::New)
}

/// Moves `part` over the existing `path`. A plain rename replaces on every OS we ship for; if
/// the system refuses, the old file is moved aside first and put back if the new one cannot be
/// placed, so a failure never loses the old file.
fn replace_file(part: &Path, path: &Path) -> Result<(), String> {
    if std::fs::rename(part, path).is_ok() {
        return Ok(());
    }
    let old = PathBuf::from(format!("{}.old", path.display()));
    let _ = std::fs::remove_file(&old);
    std::fs::rename(path, &old).map_err(|e| format!("cannot replace the old file: {e}"))?;
    match std::fs::rename(part, path) {
        Ok(()) => {
            let _ = std::fs::remove_file(&old);
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::rename(&old, path);
            Err(format!("cannot replace the old file: {e}"))
        }
    }
}

/// A name for `export.txt` that does not exist yet.
fn log_path(dir: &Path) -> PathBuf {
    let first = dir.join("export.txt");
    if !first.exists() {
        return first;
    }
    (2..1000).map(|n| dir.join(format!("export-{n}.txt"))).find(|p| !p.exists()).unwrap_or(first)
}

/// Runs the export on the calling thread. `progress(done, total, text)` is called per frame;
/// `cancel` is checked between frames. `ir` is the roll's IR plane, if it has one; it is used
/// when `job.ir_clean` is set.
#[allow(clippy::too_many_arguments)]
pub fn run_export(
    job: &ExportJob,
    roll: &Roll,
    render: &Render,
    kd: Option<&Kd>,
    ir: Option<&Cleaner>,
    cancel: &AtomicBool,
    mut progress: impl FnMut(usize, usize, String),
) -> ExportResult {
    let ir = ir.filter(|_| job.ir_clean);
    let mut res = ExportResult::default();
    if let Err(e) = std::fs::create_dir_all(&job.dir) {
        res.failed.push(format!("cannot create the folder: {e}"));
        return res;
    }
    let eight = job.jpeg || job.png;
    // 8-bit pictures of any kind: files or print pages.
    let want8 = eight || job.print.is_some();
    // The balance is made once, over every frame marked Use (as the CLI does over all frames).
    let bal: Option<Result<Bal, String>> = match kd {
        Some(kd) if job.kodak8 && want8 && !job.included.is_empty() => {
            progress(0, job.frames.len(), "Balancing the roll...".into());
            Some(kd.balance(roll, render, &job.included, kd.resolve(job.film).0))
        }
        _ => None,
    };
    let mut log = String::new();
    log.push_str(&format!(
        "repak-lab export\nroll {}\nTIFF 16-bit {}, JPEG {} (quality {}), PNG {}; 8-bit files: {}\n",
        roll.dir.display(),
        job.tiff,
        job.jpeg,
        job.quality,
        job.png,
        if job.kodak8 { "Kodak-style where possible" } else { "plain" }
    ));
    if let Some(kd) = kd {
        log.push_str(&format!("{}\n", kd.resolve(job.film).1));
    }
    if ir.is_some() {
        log.push_str(&format!(
            "dust and scratch removal (IR): on, Kodak Digital ICE reimplemented (docs/re/ice.md); strip.raw and {} unchanged\n",
            repak_lab::ir::IR_FILE
        ));
    }
    let total = job.frames.len();
    log.push_str(&format!(
        "file names: pattern {}; files that are already there: {}\n",
        if job.pattern.trim().is_empty() { DEFAULT_PATTERN } else { job.pattern.trim() },
        if job.existing == Existing::Replace { "replaced" } else { "left alone (skipped)" }
    ));
    // Frame labels from the DX frame numbers (docs/re/dx-framing.md §6), else the place NN; the
    // file names come from the pattern (docs/design/gui.md §4.8).
    let labels = if job.labels.len() == job.frames.len() { job.labels.clone() } else { labels_of(roll, &job.frames) };
    let kodak_frame: Vec<bool> = job
        .frames
        .iter()
        .map(|f| job.kodak8 && want8 && matches!((&bal, kd), (Some(Ok(bl)), Some(_)) if bl.index_of(&f.1).is_some()))
        .collect();
    let ctx = NameCtx::of(roll, kd, job.film);
    let names = plan_names(&job.pattern, &ctx, &labels, &kodak_frame);
    // The print pages, planned before any file is written (their count joins the progress).
    let print_plan = job.print.as_ref().map(|pj| print_plan(pj, &job.frames, &labels, &ctx, &kodak_frame, None));
    let pages = match &print_plan {
        Some(Ok(p)) => p.pages.len(),
        _ => 0,
    };
    let total = total + pages;
    // The film's name and ISO for every file's metadata (the DX code or the user's choice).
    let (film, iso) = kd.and_then(|k| k.film_meta(job.film)).map_or((None, None), |(n, i)| (Some(n), Some(i)));
    if let Some(f) = &film {
        log.push_str(&format!("metadata: film {f}, ISO {}\n", iso.unwrap_or_default()));
    }
    for (n, (pos, b, orient)) in job.frames.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            res.cancelled = true;
            break;
        }
        let (tif_stem, stem) = names[n].clone();
        let name = stem.clone();
        let meta = wr::ImageMeta { film: film.clone(), iso, frame: Some(labels[n].clone()) };
        let adj = b.adjust.unwrap_or(job.roll_adjust);
        progress(n, total, format!("Frame {}", pos + 1));
        log.push_str(&format!("{name}: adjustments {}\n", adj.describe()));
        let step = |what: &str, r: Result<Wrote, String>, res: &mut ExportResult, log: &mut String| match r {
            Ok(w @ (Wrote::New | Wrote::Replaced)) => {
                res.written += 1;
                if w == Wrote::Replaced {
                    res.replaced += 1;
                }
                log.push_str(&format!(
                    "{what}: {} (box lines {}..{} px {}..{}, {})\n",
                    if w == Wrote::Replaced { "replaced" } else { "written" },
                    b.first_line,
                    b.last_line,
                    b.first_px,
                    b.last_px,
                    orient_name(*orient)
                ));
            }
            Ok(Wrote::Skipped) => {
                res.skipped += 1;
                log.push_str(&format!("{what}: already there, skipped\n"));
            }
            Err(e) => {
                res.failed.push(format!("{what}: {e}"));
                log.push_str(&format!("{what}: FAILED {e}\n"));
            }
        };
        // The frame's IR patch, made once when a file of this frame is written.
        let pc: std::cell::OnceCell<Result<Option<Arc<Patch>>, String>> = std::cell::OnceCell::new();
        let patch = || pc.get_or_init(|| ir_patch(roll, ir, b)).clone();
        if job.tiff {
            let file = format!("{tif_stem}.tif");
            let path = job.dir.join(&file);
            let r = if job.existing == Existing::Skip && path.exists() {
                Ok(Wrote::Skipped)
            } else {
                patch().and_then(|p| plain16(roll, render, b, p.as_deref(), &adj)).and_then(|(w, h, d)| {
                    let (w, h, d) = orient.apply(&d, w, h);
                    // B&W without toning: greyscale.
                    let grey = if render.path == ColourPath::Grey { wr::neutral(&d) } else { None };
                    publish(&path, job.existing, |part| {
                        match &grey {
                            Some(g) => wr::tiff16_grey(part, w, h, g, roll.fmt.pixels, &meta),
                            None => wr::tiff16(part, w, h, &d, roll.fmt.pixels, &meta),
                        }
                        .map_err(|e| e.to_string())
                    })
                })
            };
            step(&file, r, &mut res, &mut log);
        }
        if eight {
            // Which rendering this frame gets.
            let mut kodak_here = false;
            if job.kodak8 {
                match (&bal, kd) {
                    (Some(Ok(bl)), Some(_)) if bl.index_of(b).is_some() => kodak_here = true,
                    (Some(Err(e)), _) => res.notes.push(format!("frame {}: plain (Kodak balance failed: {e})", pos + 1)),
                    (Some(Ok(_)), _) => res.notes.push(format!("frame {}: plain (not marked Use, so not in the roll balance)", pos + 1)),
                    _ => res.notes.push(format!("frame {}: plain (Kodak-style rendering not available for this film)", pos + 1)),
                }
            }
            debug_assert_eq!(kodak_here, kodak_frame[n]);
            let (png_path, jpg_path) = (job.dir.join(format!("{stem}.png")), job.dir.join(format!("{stem}.jpg")));
            let kept = |on: bool, p: &Path| !on || (job.existing == Existing::Skip && p.exists());
            if !(kept(job.png, &png_path) && kept(job.jpeg, &jpg_path)) {
                let img = patch().and_then(|p| {
                    if kodak_here {
                        match (&bal, kd) {
                            (Some(Ok(bl)), Some(kd)) => kd.render(roll, render, bl, b, 1, *orient, p.as_deref(), &adj),
                            _ => Err("no balance".into()),
                        }
                    } else {
                        roll.frame_rgb8_adjusted(b, render, 1, *orient, p.as_deref(), &adj).map_err(|e| e.to_string())
                    }
                });
                match img {
                    Ok(img) => {
                        // B&W without toning: greyscale files.
                        let grey = if !kodak_here && render.path == ColourPath::Grey { wr::neutral(&img.rgb) } else { None };
                        if job.png {
                            let r = publish(&png_path, job.existing, |part| {
                                let f = std::fs::File::create_new(part).map_err(|e| e.to_string())?;
                                match &grey {
                                    Some(g) => wr::png8_grey(f, img.w, img.h, g, Some(&meta)),
                                    None => wr::png8(f, img.w, img.h, &img.rgb, Some(&meta)),
                                }
                                .map_err(|e| e.to_string())
                            });
                            step(&format!("{stem}.png"), r, &mut res, &mut log);
                        }
                        if job.jpeg {
                            let r = publish(&jpg_path, job.existing, |part| {
                                let f = std::fs::File::create_new(part).map_err(|e| e.to_string())?;
                                let mut enc = jpeg_encoder::Encoder::new(std::io::BufWriter::new(f), job.quality.clamp(1, 100));
                                for seg in wr::jpeg_app1(&meta) {
                                    enc.add_app_segment(1, seg).map_err(|e| e.to_string())?;
                                }
                                match &grey {
                                    Some(g) => enc.encode(g, img.w as u16, img.h as u16, jpeg_encoder::ColorType::Luma),
                                    None => enc.encode(&img.rgb, img.w as u16, img.h as u16, jpeg_encoder::ColorType::Rgb),
                                }
                                .map_err(|e| e.to_string())
                            });
                            step(&format!("{stem}.jpg"), r, &mut res, &mut log);
                        }
                    }
                    Err(e) => {
                        res.failed.push(format!("{stem}: {e}"));
                        log.push_str(&format!("{stem}: FAILED {e}\n"));
                    }
                }
            } else {
                if job.png {
                    step(&format!("{stem}.png"), Ok(Wrote::Skipped), &mut res, &mut log);
                }
                if job.jpeg {
                    step(&format!("{stem}.jpg"), Ok(Wrote::Skipped), &mut res, &mut log);
                }
            }
        }
        if let Some(Ok(Some(p))) = pc.get() {
            log.push_str(&format!(
                "{name}: ICE rebuilt {} pixels (crosstalk k {:.4}, mean IR {:.1}, threshold {:.1}, {})\n",
                p.masked,
                p.report.k,
                p.report.m,
                p.report.threshold,
                if p.report.wide { "wide" } else { "narrow" }
            ));
        }
        progress(n + 1, total, format!("Frame {}", pos + 1));
    }
    if let (Some(pj), Some(plan)) = (&job.print, print_plan) {
        let ctx = PrintCtx { job, roll, render, kd, ir, bal: bal.as_ref().and_then(|b| b.as_ref().ok()), kodak: &kodak_frame, film: film.clone(), iso };
        match plan {
            Ok(plan) if !res.cancelled => {
                let names = print_names(pj, &plan, &names, &NameCtx::of(roll, kd, job.film));
                print_pages(&ctx, pj, &plan, &names, &labels, cancel, &mut res, &mut log, &mut |k| {
                    progress(job.frames.len() + k, total, format!("Print page {} of {}", k + 1, pages));
                });
            }
            Ok(_) => {}
            Err(e) => {
                res.failed.push(format!("print pages: {e}"));
                log.push_str(&format!("print pages: FAILED {e}\n"));
            }
        }
    }
    for n in &res.notes {
        log.push_str(&format!("{n}\n"));
    }
    if res.cancelled {
        log.push_str("cancelled by the user\n");
    }
    let lp = log_path(&job.dir);
    if let Err(e) = std::fs::File::create_new(&lp).and_then(|mut f| std::io::Write::write_all(&mut f, log.as_bytes())) {
        res.failed.push(format!("export.txt: {e}"));
    }
    res
}

/// A frame's IR clean-up patch as [`ir_patch`] gives it.
type PatchResult = Result<Option<Arc<Patch>>, String>;

/// What the print pages of an export render with.
struct PrintCtx<'a> {
    job: &'a ExportJob,
    roll: &'a Roll,
    render: &'a Render,
    kd: Option<&'a Kd>,
    ir: Option<&'a Cleaner>,
    bal: Option<&'a Bal>,
    /// Per export frame: Kodak's rendering (as its 8-bit files).
    kodak: &'a [bool],
    film: Option<String>,
    iso: Option<u32>,
}

/// Writes the planned print pages (`names` per page), each frame rendered at the export scale
/// nearest above its cell, Kodak or plain as its 8-bit files. `progress(k)` before page `k`.
#[allow(clippy::too_many_arguments)]
fn print_pages(
    c: &PrintCtx,
    pj: &PrintJob,
    plan: &print::Plan,
    names: &[String],
    labels: &[String],
    cancel: &AtomicBool,
    res: &mut ExportResult,
    log: &mut String,
    progress: &mut dyn FnMut(usize),
) {
    let job = c.job;
    let s = &pj.sheet;
    log.push_str(&format!(
        "print pages: {} on {} at {} dpi, {:?}, {:?}, border {} mm, bleed {} mm, copies {}, caption {:?}\n",
        plan.pages.len(),
        s.paper.name,
        s.dpi,
        s.layout,
        s.fit,
        s.border_mm,
        s.bleed_mm,
        pj.copies,
        pj.caption
    ));
    for n in &plan.notes {
        log.push_str(&format!("print: {n}\n"));
        res.notes.push(format!("print: {n}"));
    }
    // The frame rendered last (copies follow each other) and its IR patch.
    let mut last: Option<((usize, usize), Rgb8)> = None;
    let mut patch: Option<(usize, PatchResult)> = None;
    for (k, page) in plan.pages.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            res.cancelled = true;
            break;
        }
        progress(k);
        let single = s.layout == print::Layout::Single;
        let meta = wr::ImageMeta { film: c.film.clone(), iso: c.iso, frame: single.then(|| labels[page.cells[0].frame].clone()) };
        let r = publish(&job.dir.join(&names[k]), job.existing, |part| {
            let img = print::compose(page, |cell| {
                let n = cell.frame;
                let (_, b, orient) = &job.frames[n];
                let (fw, fh) = if orient.quarter_turns % 2 == 1 { (b.pixels(), b.lines()) } else { (b.lines(), b.pixels()) };
                let (nw, nh) = cell.need();
                let scale = (fw / nw.max(1)).min(fh / nh.max(1)).max(1);
                if let Some((key, img)) = &last
                    && *key == (n, scale)
                {
                    return Ok(img.clone());
                }
                if patch.as_ref().is_none_or(|p| p.0 != n) {
                    patch = Some((n, ir_patch(c.roll, c.ir, b)));
                }
                let p = patch.as_ref().map_or(Ok(None), |p| p.1.clone())?;
                let adj = b.adjust.unwrap_or(job.roll_adjust);
                let img = match (c.kodak[n], c.kd, c.bal) {
                    (true, Some(kd), Some(bl)) => kd.render(c.roll, c.render, bl, b, scale, *orient, p.as_deref(), &adj)?,
                    _ => c.roll.frame_rgb8_adjusted(b, c.render, scale, *orient, p.as_deref(), &adj).map_err(|e| e.to_string())?,
                };
                last = Some(((n, scale), img.clone()));
                Ok(img)
            })?;
            write_print_jpeg(part, &img, s.dpi, &meta)
        });
        let on: Vec<&str> = page.cells.iter().map(|c| labels[c.frame].as_str()).collect();
        match r {
            Ok(w @ (Wrote::New | Wrote::Replaced)) => {
                res.written += 1;
                if w == Wrote::Replaced {
                    res.replaced += 1;
                }
                log.push_str(&format!(
                    "{}: {} ({} x {} px; frames {})\n",
                    names[k],
                    if w == Wrote::Replaced { "replaced" } else { "written" },
                    page.w,
                    page.h,
                    on.join(" ")
                ));
            }
            Ok(Wrote::Skipped) => {
                res.skipped += 1;
                log.push_str(&format!("{}: already there, skipped\n", names[k]));
            }
            Err(e) => {
                res.failed.push(format!("{}: {e}", names[k]));
                log.push_str(&format!("{}: FAILED {e}\n", names[k]));
            }
        }
    }
}

fn orient_name(o: Orient) -> String {
    format!("turned {}x90 clockwise{}", o.quarter_turns % 4, if o.mirror { ", mirrored" } else { "" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use repak_lab::roll::{Edits, OpenOpts};

    fn root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    #[test]
    fn existing_files_are_replaced_or_skipped() {
        let dir = root().join("target/test-gui-m8-publish");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.bin");
        let w = |s: &'static [u8]| move |p: &Path| std::fs::write(p, s).map_err(|e| e.to_string());
        assert_eq!(publish(&f, Existing::Replace, w(b"one")).unwrap(), Wrote::New);
        assert_eq!(publish(&f, Existing::Skip, w(b"two")).unwrap(), Wrote::Skipped);
        assert_eq!(std::fs::read(&f).unwrap(), b"one");
        assert_eq!(publish(&f, Existing::Replace, w(b"three")).unwrap(), Wrote::Replaced);
        assert_eq!(std::fs::read(&f).unwrap(), b"three");
        // A failed write keeps the old file and leaves no .part behind.
        assert!(publish(&f, Existing::Replace, |_| Err("no".into())).is_err());
        assert_eq!(std::fs::read(&f).unwrap(), b"three");
        assert!(!dir.join("a.bin.part").exists() && !dir.join("a.bin.old").exists());
    }

    /// The default pattern gives today's names; variables, cleaning and repeats.
    #[test]
    fn name_patterns() {
        let ctx = NameCtx { roll: "2026-12-11_1815".into(), film: "KODAK GOLD 400".into(), iso: "400".into(), date: "2026-12-11".into() };
        let labels: Vec<String> = ["17A", "02", "17A"].iter().map(|s| s.to_string()).collect();
        let k = [false; 3];
        let names = |p: &str| plan_names(p, &ctx, &labels, &k).into_iter().map(|x| x.1).collect::<Vec<_>>();
        assert_eq!(names(""), ["frame_17A", "frame_02", "frame_17A_2"]);
        assert_eq!(names("frame_%FRAME%"), names(DEFAULT_PATTERN));
        assert_eq!(names("%roll%_%no%_%iso%_%colour%_%nope%")[1], "2026-12-11_1815_02_400_plain_%nope%");
        assert_eq!(expand("%film% %date%", &ctx, "x", 1, "kodak"), "KODAK GOLD 400 2026-12-11");
        // Cleaning: forbidden characters, trailing dots, reserved device names, empty result.
        assert_eq!(clean_name("a<b>:\"/\\|?*c\u{1}"), "a_b________c_");
        assert_eq!(clean_name("name. . "), "name");
        assert_eq!(clean_name("con"), "_con");
        assert_eq!(clean_name("Lpt3.final"), "_Lpt3.final");
        assert_eq!(clean_name("com0"), "com0");
        assert_eq!(names("%film%x")[0], "KODAK GOLD 400x");
        let none = NameCtx::default();
        assert_eq!(plan_names("%film%", &none, &labels[..1], &[false])[0].0, "frame_17A", "empty result: default pattern");
        // Kodak and plain files share a name; the frame label is unchanged by the pattern.
        assert_eq!(preview_names("%no%_%colour%", &ctx, &labels, "kodak", "jpg", 2), ["01_kodak.jpg", "02_kodak.jpg"]);
        assert!(pattern_note("%foo%").is_some() && pattern_note(DEFAULT_PATTERN).is_none());
    }

    /// The real path on a stored scan: plain TIFFs are byte-identical to the CLI's `frames`
    /// output and Kodak PNGs equal `frames --kodak`'s (the CLI output was made into
    /// work/agent_gui-m8/cli beforehand; skipped when the scan or that output is absent).
    #[test]
    fn export_equals_cli_output() {
        let scan = root().join("work/captures/scan9-bali");
        let cli = root().join("work/agent_gui-m8/cli");
        if !scan.join("strip.raw").exists() || !cli.join("frame_01_kodak.png").exists() {
            eprintln!("skipping: no scan or CLI output");
            return;
        }
        let roll = Roll::open(&scan, &OpenOpts::default()).unwrap();
        let a = roll.analyse(None).unwrap();
        let boxes = repak_lab::roll::read_frames(&scan).expect("frames.toml");
        let kd = Kd::new(&roll, &a.render).expect("colour negative").unwrap();
        // Per process: two test runs at once must not share (and delete) each other's folder.
        let out = root().join(format!("target/test-gui-m8-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        let job = ExportJob {
            dir: out.clone(),
            tiff: true,
            jpeg: true,
            png: true,
            quality: 90,
            kodak8: true,
            film: FilmChoice::FromScan,
            frames: boxes.iter().enumerate().map(|(i, b)| (i, *b, Orient::default())).collect(),
            included: boxes.clone(),
            ir_clean: true,
            labels: Vec::new(),
            pattern: String::new(),
            existing: Existing::Replace,
                print: None,
            roll_adjust: Adjust::NONE,
        };
        let r = run_export(&job, &roll, &a.render, Some(&kd), None, &AtomicBool::new(false), |_, _, _| {});
        assert!(r.failed.is_empty() && r.skipped == 0 && r.replaced == 0, "{r:?}");
        // The GUI's names follow the DX rule (this scan has no DX: frame_NN, as the CLI output).
        let names: Vec<String> = labels_of(&roll, &job.frames).iter().map(|l| format!("frame_{l}")).collect();
        assert_eq!(existing_targets(&job, &roll, Some(&kd)).0.len(), boxes.len() * 3);
        for k in 1..=boxes.len() {
            let n = &names[k - 1];
            // The same pictures (the GUI's files also carry metadata the CLI's do not).
            assert_eq!(tiff_pixels(&out.join(format!("{n}.tif"))), tiff_pixels(&cli.join(format!("frame_{k:02}.tif"))), "tif {k}");
            assert_eq!(
                png_idat(&out.join(format!("{n}.png"))),
                png_idat(&cli.join(format!("frame_{k:02}_kodak.png"))),
                "kodak png {k}"
            );
            let jpg = std::fs::read(out.join(format!("{n}.jpg"))).unwrap();
            assert!(jpg.len() > 1000);
            // EXIF and XMP in the JPEG: the frame's label in the description.
            assert!(jpg.windows(6).any(|w| w == b"Exif\0\0"));
            assert!(jpg.windows(n.len() - 6).any(|w| w == &n.as_bytes()[6..]));
            assert!(jpg.windows(28).any(|w| w == b"http://ns.adobe.com/xap/1.0/"));
        }
        // A second run with Skip leaves every file alone; with Replace it replaces them all.
        let skip = ExportJob { existing: Existing::Skip, ..job.clone() };
        let r2 = run_export(&skip, &roll, &a.render, Some(&kd), None, &AtomicBool::new(false), |_, _, _| {});
        assert_eq!(r2.written, 0);
        assert!(r2.skipped >= boxes.len() * 3, "{r2:?}");
        let r3 = run_export(&job, &roll, &a.render, Some(&kd), None, &AtomicBool::new(false), |_, _, _| {});
        assert!(r3.failed.is_empty() && r3.replaced == r3.written && r3.written >= boxes.len() * 3, "{r3:?}");
        assert!(r3.text().contains("replaced"));
    }

    /// The film chosen in the picker reaches the roll correction: the export with product 96
    /// generation 1 equals `frames --kodak --kodak-dx 96-1` (made into work/agent_gui-film-picker/
    /// cli_96-1 beforehand; skipped when absent) and differs from the export with no film code.
    #[test]
    fn chosen_film_reaches_the_roll_correction() {
        let scan = root().join("work/captures/scan9-bali");
        let cli = root().join("work/agent_gui-film-picker/cli_96-1");
        if !scan.join("strip.raw").exists() || !cli.join("frame_01_kodak.png").exists() {
            eprintln!("skipping: no scan or CLI output");
            return;
        }
        let roll = Roll::open(&scan, &OpenOpts::default()).unwrap();
        let a = roll.analyse(None).unwrap();
        let boxes = repak_lab::roll::read_frames(&scan).expect("frames.toml");
        let kd = Kd::new(&roll, &a.render).expect("colour negative").unwrap();
        let run = |film: FilmChoice, name: &str| {
            let out = root().join("target").join(name);
            let _ = std::fs::remove_dir_all(&out);
            let job = ExportJob {
                dir: out.clone(),
                tiff: false,
                jpeg: false,
                png: true,
                quality: 90,
                kodak8: true,
                film,
                frames: vec![(0, boxes[0], Orient::default())],
                included: boxes.clone(),
                ir_clean: false,
                labels: Vec::new(),
                pattern: String::new(),
                existing: Existing::Replace,
                print: None,
                roll_adjust: Adjust::NONE,
            };
            let r = run_export(&job, &roll, &a.render, Some(&kd), None, &AtomicBool::new(false), |_, _, _| {});
            assert!(r.failed.is_empty(), "{r:?}");
            let png = std::fs::read(out.join("frame_01.png")).unwrap();
            (png_idat(&out.join("frame_01.png")), std::fs::read_to_string(out.join("export.txt")).unwrap(), png)
        };
        let (chosen, log, file) = run(FilmChoice::Code(96, 1), "test-film-chosen");
        assert_eq!(chosen, png_idat(&cli.join("frame_01_kodak.png")));
        assert!(log.contains("KODAK GOLD 400 GEN 9"), "{log}");
        // The chosen film's ISO in the file's metadata (XMP keyword).
        assert!(file.windows(23).any(|w| w == b"<rdf:li>ISO 400</rdf:li"), "no ISO keyword");
        let (unknown, _, _) = run(FilmChoice::Unknown, "test-film-unknown");
        assert_ne!(chosen, unknown);
    }

    /// A JPEG's size from its SOF0 marker and its JFIF density (dpi).
    fn jpeg_info(p: &Path) -> (u16, u16, u16) {
        let b = std::fs::read(p).unwrap();
        let at = b.windows(2).position(|w| w == [0xFF, 0xC0]).expect("SOF0");
        let be = |i: usize| u16::from_be_bytes([b[i], b[i + 1]]);
        // JFIF APP0: "JFIF\0", version, units, Xdensity.
        let j = b.windows(5).position(|w| w == b"JFIF\0").expect("JFIF");
        (be(at + 7), be(at + 5), be(j + 8))
    }

    /// Print-ready pages from the export: one print per page with copies (Kodak colour, the
    /// names `<stem>_print.jpg`, `_2`), then an index sheet; 300 dpi in the files, existing
    /// pages found before a second run, export.txt names the pages.
    #[test]
    fn print_pages_from_the_export() {
        let path = root().join("work/captures/rolls/2026-12-10_2245.fx35");
        if !path.exists() {
            eprintln!("skipping: no test roll");
            return;
        }
        let roll = Roll::open(&path, &OpenOpts::default()).unwrap();
        let a = roll.analyse(None).unwrap();
        let boxes = Edits::from_framing(&a.framing).boxes;
        let kd = Kd::new(&roll, &a.render).and_then(|k| k.ok());
        let frames: Vec<(usize, FrameBox, Orient)> = boxes.iter().take(3).enumerate().map(|(i, b)| (i, *b, Orient::default())).collect();
        let run = |layout: print::Layout, copies: usize, name: &str| {
            let out = root().join("target").join(name);
            let _ = std::fs::remove_dir_all(&out);
            let mut sheet = print::Sheet::new(print::paper("4x6").unwrap(), layout);
            sheet.border_mm = 5.0;
            let job = ExportJob {
                dir: out.clone(),
                tiff: false,
                jpeg: false,
                png: false,
                quality: 90,
                kodak8: true,
                film: FilmChoice::FromScan,
                frames: frames.clone(),
                included: boxes.clone(),
                ir_clean: false,
                labels: vec!["1".into(), "2".into(), "3".into()],
                pattern: String::new(),
                existing: Existing::Replace,
                print: Some(PrintJob { sheet, copies, caption: "%frame%".into() }),
                roll_adjust: Adjust::NONE,
            };
            let r = run_export(&job, &roll, &a.render, kd.as_ref(), None, &AtomicBool::new(false), |_, _, _| {});
            assert!(r.failed.is_empty(), "{r:?}");
            (out, r, job)
        };
        let (out, r, job) = run(print::Layout::Single, 2, "test-print-single");
        assert_eq!(r.written, 6, "3 frames x 2 copies");
        let first = out.join("frame_1_print.jpg");
        assert!(first.exists() && out.join("frame_1_print_2.jpg").exists());
        let (w, h, dpi) = jpeg_info(&first);
        assert_eq!((w.max(h), w.min(h), dpi), (1800, 1200, 300));
        assert!(std::fs::read_to_string(out.join("export.txt")).unwrap().contains("print pages: 6 on 4 x 6 in"));
        // A second run finds every page already there.
        assert_eq!(existing_targets(&job, &roll, kd.as_ref()).0.len(), 6);

        let (out, r, _) = run(print::Layout::Index { cols: 6 }, 1, "test-print-index");
        assert_eq!(r.written, 1);
        let (w, h, _) = jpeg_info(&out.join("2026-12-10_2245_index_01.jpg"));
        assert_eq!((w, h), (1800, 1200));
    }

    /// A TIFF's pixel data: from StripOffsets (one strip) to the end of the file.
    fn tiff_pixels(p: &Path) -> Vec<u8> {
        let b = std::fs::read(p).unwrap();
        let ifd = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
        let n = u16::from_le_bytes([b[ifd], b[ifd + 1]]) as usize;
        let e = (0..n).map(|k| ifd + 2 + 12 * k).find(|&e| u16::from_le_bytes([b[e], b[e + 1]]) == 273).expect("StripOffsets");
        let at = u32::from_le_bytes(b[e + 8..e + 12].try_into().unwrap()) as usize;
        b[at..].to_vec()
    }

    /// A PNG's IHDR and IDAT chunk data (the picture, without text or metadata chunks).
    fn png_idat(p: &Path) -> Vec<u8> {
        let b = std::fs::read(p).unwrap();
        let mut out = Vec::new();
        let mut i = 8;
        while i + 8 <= b.len() {
            let len = u32::from_be_bytes(b[i..i + 4].try_into().unwrap()) as usize;
            let kind = &b[i + 4..i + 8];
            if kind == b"IHDR" || kind == b"IDAT" {
                out.extend_from_slice(&b[i + 8..i + 8 + len]);
            }
            i += 12 + len;
        }
        out
    }

    /// Adjustments reach every file: with a frame's own settings the TIFF, the plain PNG and the
    /// Kodak PNG differ from the neutral export (which `export_equals_cli_output` holds equal to
    /// the CLI), lighter for a brightness step up, and export.txt lists them.
    #[test]
    fn adjustments_reach_the_export() {
        let scan = root().join("work/captures/scan9-bali");
        if !scan.join("strip.raw").exists() {
            eprintln!("skipping: no scan");
            return;
        }
        let roll = Roll::open(&scan, &OpenOpts::default()).unwrap();
        let a = roll.analyse(None).unwrap();
        let boxes = repak_lab::roll::read_frames(&scan).expect("frames.toml");
        let kd = Kd::new(&roll, &a.render).expect("colour negative").unwrap();
        let run = |adj: Option<Adjust>, kodak8: bool| {
            let out = root().join(format!("target/test-gui-adjust-{}-{kodak8}-{}", adj.is_some(), std::process::id()));
            let _ = std::fs::remove_dir_all(&out);
            let mut b = boxes[0];
            b.adjust = adj;
            let job = ExportJob {
                dir: out.clone(),
                tiff: !kodak8,
                jpeg: false,
                png: true,
                quality: 90,
                kodak8,
                film: FilmChoice::FromScan,
                frames: vec![(0, b, Orient::default())],
                included: boxes.clone(),
                ir_clean: false,
                labels: vec!["f".into()],
                pattern: "%frame%".into(),
                existing: Existing::Replace,
                print: None,
                roll_adjust: Adjust::NONE,
            };
            let r = run_export(&job, &roll, &a.render, Some(&kd), None, &AtomicBool::new(false), |_, _, _| {});
            assert!(r.failed.is_empty(), "{r:?}");
            let png = "f.png";
            let got = (std::fs::read(out.join(png)).unwrap(), std::fs::read(out.join("f.tif")).unwrap_or_default());
            let log = std::fs::read_to_string(out.join("export.txt")).unwrap();
            let _ = std::fs::remove_dir_all(&out);
            (got, log)
        };
        let up = Adjust { brightness: 6, red: 2, ..Adjust::NONE };
        for kodak8 in [false, true] {
            let ((p0, t0), log0) = run(None, kodak8);
            let ((p1, t1), log1) = run(Some(up), kodak8);
            assert_ne!(p0, p1, "png, kodak {kodak8}");
            assert!(log0.contains("adjustments none") && log1.contains("adjustments brightness +6, red +2"), "{log1}");
            if !kodak8 {
                assert_ne!(t0, t1);
                // The 16-bit samples (the header is a tiny part of the file) are lighter on average.
                let mean = |t: &[u8]| t.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c) as f64).sum::<f64>() / (t.len() / 2) as f64;
                assert!(mean(&t1) > mean(&t0));
                // A tone curve lifting the middle (docs/design/gui.md §7.9) lightens the export too.
                let mut c = Adjust::NONE;
                c.curves[0] = repak_lab::adjust::Curve::from_points(&[(128, 170)]);
                let ((p2, t2), log2) = run(Some(c), kodak8);
                assert_ne!(p0, p2);
                assert!(mean(&t2) > mean(&t0));
                assert!(log2.contains("adjustments curve_rgb 0/0,128/170,255/255"), "{log2}");
            }
        }
    }

    /// A cut-strips roll (skipped when absent) takes its film code from the strip folders.
    #[test]
    fn cut_strip_roll_has_its_film_code() {
        let dir = root().join("work/captures/rolls/2026-12-11_1815");
        if !dir.join(repak_lab::roll::ROLL_FILE).exists() {
            eprintln!("skipping: no cut-strips roll");
            return;
        }
        let roll = Roll::open(&dir, &OpenOpts::default()).unwrap();
        assert_eq!(roll_film_code(&roll).0, Some((35, 3)));
    }

    /// A roll with an IR plane (the Base 4 + IR capture; skipped when absent): the export with
    /// dust removal on differs from the one with it off, says so in export.txt, and the scan's
    /// files keep their sizes.
    #[test]
    fn ir_cleaning_reaches_the_export() {
        let scan = root().join("work/captures/b4ir-1");
        if !scan.join(repak_lab::ir::IR_FILE).exists() {
            eprintln!("skipping: no IR scan");
            return;
        }
        let len = |n: &str| std::fs::metadata(scan.join(n)).unwrap().len();
        let lens = (len("strip.raw"), len(repak_lab::ir::IR_FILE));
        let roll = Roll::open(&scan, &OpenOpts::default()).unwrap();
        let a = roll.analyse(None).unwrap();
        let b = Edits::from_framing(&a.framing).boxes[0];
        let ir = Cleaner::open(&roll).unwrap().expect("IR plane");
        let run = |on: bool| {
            let out = root().join(format!("target/test-gui-ir-{on}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&out);
            let job = ExportJob {
                dir: out.clone(),
                tiff: true,
                jpeg: false,
                png: true,
                quality: 90,
                kodak8: false,
                film: FilmChoice::FromScan,
                frames: vec![(0, b, Orient::default())],
                included: vec![b],
                ir_clean: on,
                labels: vec!["01".into()],
                pattern: String::new(),
                existing: Existing::Replace,
                print: None,
                roll_adjust: Adjust::NONE,
            };
            let r = run_export(&job, &roll, &a.render, None, Some(&ir), &AtomicBool::new(false), |_, _, _| {});
            assert!(r.failed.is_empty() && r.written == 2, "{r:?}");
            let got = (std::fs::read(out.join("frame_01.tif")).unwrap(), std::fs::read(out.join("frame_01.png")).unwrap());
            let log = std::fs::read_to_string(out.join("export.txt")).unwrap();
            let _ = std::fs::remove_dir_all(&out);
            (got, log)
        };
        let ((tif_on, png_on), log_on) = run(true);
        let ((tif_off, png_off), log_off) = run(false);
        assert_ne!(tif_on, tif_off);
        assert_ne!(png_on, png_off);
        assert!(log_on.contains("ICE rebuilt") && !log_off.contains("dust"), "{log_on}");
        assert_eq!((len("strip.raw"), len(repak_lab::ir::IR_FILE)), lens);
    }
}
