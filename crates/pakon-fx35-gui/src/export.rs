//! Kodak-style rendering for the roll view and the export pipeline (docs/design/gui.md §3.3,
//! §4.7). Offline: reads only the scan folder; never touches a device.
//!
//! [`Kd`] holds Kodak's bundled data, the film code from the scan's DX replies (scan.toml [dx]; same rule as the
//! CLI's `frames`: the voted code if enough valid codes agree) and a cache of per-frame
//! statistics keyed by the box geometry, so an edit recomputes only the frames it touched. The
//! roll balance ([`Bal`]) is made over the frames marked Use, in film order.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pakon_fx35::adjust::{Adjust, Domain};
use pakon_fx35::colour::{Path as ColourPath, Render};
use pakon_fx35::render::{FrameStats, Image12, Kodak, RollBalance, ScpLut};
use pakon_fx35::ir::{Cleaner, Patch};
use pakon_fx35::roll::{FilmChoice, FrameBox, Orient, Rgb8, Roll, export as wr};
use pakon_fx35::dxsoft;
use pakon_fx35::session::dx::{self, ProdTable};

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
    let lut = pakon_fx35::session::scan::display_lut8();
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
    kodak: Kodak,
    base: [i64; 3],
    /// The film code the scan read (scan.toml [dx]) and what it said.
    scan_dx: Option<(i16, i16)>,
    scan_note: String,
    /// The bundled film table (for the picker) and its list.
    pub table: ProdTable,
    pub films: Vec<Film>,
    /// An ECN-2 roll (`FilmType::Ecn2`): the picker lists the ECN-2 stocks, and without a film
    /// code the film step runs as for other colour negative film (docs/design/ecn2.md §4).
    pub ecn2: bool,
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
        let ecn2 = ColourPath::of(roll.mode.film) == ColourPath::Ecn2;
        Some(Kodak::bundled().and_then(|kodak| {
            let (scan_dx, scan_note) = roll_film_code(roll);
            let table = ProdTable::bundled()?;
            let films = films::list();
            Ok(Kd { kodak, base, scan_dx, scan_note, table, films, ecn2, stats: Mutex::new(HashMap::new()) })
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
    /// the scan read; `None` for unknown, other or ECN-2 film (no code to name).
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
            // ECN-2 film carries no DX edge code: the film step runs as for other film.
            FilmChoice::FromScan if self.ecn2 && self.scan_dx.is_none() => {
                (Some((0, 0)), format!("{}; ECN-2 film: Kodak's film step runs as for other colour negative film", self.scan_note))
            }
            FilmChoice::FromScan => (self.scan_dx, self.scan_note.clone()),
            FilmChoice::Ecn2(s) => (Some((0, 0)), format!("film chosen by the user: {}", s.title())),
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
        let v: Vec<FrameStats> = {
            let mut c = self.stats.lock().map_err(|_| "statistics cache poisoned".to_string())?;
            c.retain(|k, _| keys.contains(k));
            keys.iter().map(|k| c.get(k).map(|a| (**a).clone()).ok_or_else(|| "missing frame statistics".to_string())).collect::<Result<_, _>>()?
        };
        let rb = self.kodak.analyse_roll(&v, self.base, ScpLut::Identity, dx);
        Ok(Bal { key: keys, rb })
    }

    /// The frame in Kodak's rendering at 1/`scale` size, 8-bit sRGB, turned by `orient`. The
    /// balance is the roll's (made at full size); a reduced frame only sets the pixel count.
    /// With `patch` the IR-cleaned pixels go in.
    /// `adj`: the user's adjustments, applied before Kodak's ICC step (pakon_fx35::adjust).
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

/// The roll's film code: [`film_code`] of each strip folder in turn (an uncut roll has one, a
/// cut-strips roll one per strip), the first strip that has one; otherwise the first strip's note.
fn roll_film_code(roll: &Roll) -> (Option<(i16, i16)>, String) {
    let mut first = None;
    for p in &roll.parts {
        let (code, note) = film_code(&p.dir);
        if code.is_some() {
            let note = if roll.parts.len() > 1 { format!("{note}, strip {}", p.dir.file_name().unwrap_or_default().to_string_lossy()) } else { note };
            return (code, note);
        }
        first.get_or_insert(note);
    }
    (None, first.unwrap_or_else(|| "no film code read".into()))
}

/// The film code the scan read (scan.toml [dx], the scanner's own reader), as the CLI's `frames`
/// takes it; when that has none with enough agreeing readings, our decoder's
/// (`pakon_fx35::dxsoft` on dx-raw.csv, if the scan recorded it). The note says which.
fn film_code(dir: &Path) -> (Option<(i16, i16)>, String) {
    let chip = match dx::read_dir(dir) {
        Ok(Some(r)) => match r.vote.filter(|v| v.votes >= dx::MIN_VOTES) {
            Some(v) => {
                return (
                    Some((v.product as i16, v.generation as i16)),
                    format!("film code {}-{} from {} (the scanner's reader)", v.product, v.generation, pakon_fx35::meta::SCAN_FILE),
                );
            }
            None => "no film code with enough agreeing readings".to_string(),
        },
        Ok(None) => "no film code read".to_string(),
        Err(e) => format!("film code unreadable: {e}"),
    };
    match dxsoft::film_code(dir) {
        Ok(Some(v)) => (
            Some((v.product as i16, v.generation as i16)),
            format!(
                "film code {}-{} from our decoder ({}, {} agreeing); the scanner's reader: {chip}",
                v.product,
                v.generation,
                pakon_fx35::session::dxraw::FILE,
                v.votes
            ),
        ),
        Ok(None) => (None, chip),
        Err(e) => (None, format!("{chip}; our decoder: {e}")),
    }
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
    /// File stem per entry of `frames` (`frame_17A`, `frame_03`, `frame_17A_2`); empty = derive
    /// them from the boxes of `frames` and the roll's DX codes ([`stems_of`]).
    pub names: Vec<String>,
}

/// File stems of `frames` (in the order shown) from the roll's DX codes: see [`stems_shown`].
pub fn stems_of(roll: &Roll, frames: &[(usize, FrameBox, Orient)]) -> Vec<String> {
    // The roll's DX list (a cut-strips roll: every strip's, joined in feed order).
    let dx = roll.dx_list();
    let boxes: Vec<FrameBox> = frames.iter().map(|f| f.1).collect();
    stems_shown(dx.as_deref(), &boxes)
}

/// File stems of `boxes` given in the order shown (docs/design/gui.md §4.8): the labels from
/// `dxframes::naming` over the boxes in scan order, `frame_<label>`; a frame without a label is
/// `frame_NN` with NN its place in the shown order (`dxframes::stems_shown`), a counter on repeats.
/// Returned in the order given.
pub fn stems_shown(dx: Option<&[pakon_fx35::dxframes::Entry]>, boxes: &[FrameBox]) -> Vec<String> {
    use pakon_fx35::dxframes;
    let mut scan: Vec<usize> = (0..boxes.len()).collect();
    scan.sort_by_key(|&i| (boxes[i].first_line, boxes[i].first_px));
    let spans: Vec<(usize, usize)> = scan.iter().map(|&i| (boxes[i].first_line, boxes[i].last_line)).collect();
    let n = dxframes::naming(dx, &spans);
    // rank[i]: scan-order index of shown entry i.
    let mut rank = vec![0; boxes.len()];
    for (k, &i) in scan.iter().enumerate() {
        rank[i] = k;
    }
    let st = dxframes::stems_shown(&n.labels, &rank);
    rank.iter().map(|&k| st[k].clone()).collect()
}

#[derive(Debug, Default, Clone)]
pub struct ExportResult {
    pub written: usize,
    pub skipped: usize,
    pub failed: Vec<String>,
    pub cancelled: bool,
    /// Frames that wanted Kodak's rendering but got the plain one, with the reason.
    pub notes: Vec<String>,
}

impl ExportResult {
    pub fn text(&self) -> String {
        let mut t = format!("Export finished: {} file{} written", self.written, if self.written == 1 { "" } else { "s" });
        if self.skipped > 0 {
            t.push_str(&format!(", {} already there and left alone", self.skipped));
        }
        if !self.failed.is_empty() {
            t.push_str(&format!(", {} failed ({})", self.failed.len(), self.failed[0]));
        }
        if self.cancelled {
            t = format!("Export cancelled: {} file{} written", self.written, if self.written == 1 { "" } else { "s" });
        }
        t
    }
}

/// Writes `path` through `.part` and renames it; an existing `path` is never replaced.
/// Returns `Ok(false)` if the file was already there.
fn publish(path: &Path, make: impl FnOnce(&Path) -> Result<(), String>) -> Result<bool, String> {
    if path.exists() {
        return Ok(false);
    }
    let part = PathBuf::from(format!("{}.part", path.display()));
    if let Err(e) = make(&part) {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    if path.exists() {
        let _ = std::fs::remove_file(&part);
        return Ok(false);
    }
    std::fs::rename(&part, path).map_err(|e| e.to_string())?;
    Ok(true)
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
    // The balance is made once, over every frame marked Use (as the CLI does over all frames).
    let bal: Option<Result<Bal, String>> = match kd {
        Some(kd) if job.kodak8 && eight && !job.included.is_empty() => {
            progress(0, job.frames.len(), "Balancing the roll...".into());
            Some(kd.balance(roll, render, &job.included, kd.resolve(job.film).0))
        }
        _ => None,
    };
    let mut log = String::new();
    log.push_str(&format!(
        "pakon-fx35 export\nroll {}\nTIFF 16-bit {}, JPEG {} (quality {}), PNG {}; 8-bit files: {}\n",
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
            pakon_fx35::ir::IR_FILE
        ));
    }
    let total = job.frames.len();
    // File names from the DX frame numbers (docs/re/dx-framing.md §6): frame_17A, else frame_NN.
    let names = if job.names.len() == job.frames.len() { job.names.clone() } else { stems_of(roll, &job.frames) };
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
        let name = names[n].clone();
        let meta = wr::ImageMeta {
            film: film.clone(),
            iso,
            frame: Some(name.strip_prefix("frame_").unwrap_or(&name).to_string()),
        };
        let adj = b.adjust.unwrap_or(job.roll_adjust);
        progress(n, total, format!("Frame {}", pos + 1));
        log.push_str(&format!("{name}: adjustments {}\n", adj.describe()));
        let step = |what: &str, r: Result<bool, String>, res: &mut ExportResult, log: &mut String| match r {
            Ok(true) => {
                res.written += 1;
                log.push_str(&format!("{what}: written (box lines {}..{} px {}..{}, {})\n", b.first_line, b.last_line, b.first_px, b.last_px, orient_name(*orient)));
            }
            Ok(false) => {
                res.skipped += 1;
                log.push_str(&format!("{what}: already there, left alone\n"));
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
            let file = format!("{name}.tif");
            let path = job.dir.join(&file);
            let r = if path.exists() {
                Ok(false)
            } else {
                patch().and_then(|p| plain16(roll, render, b, p.as_deref(), &adj)).and_then(|(w, h, d)| {
                    let (w, h, d) = orient.apply(&d, w, h);
                    publish(&path, |part| wr::tiff16(part, w, h, &d, roll.fmt.pixels, &meta).map_err(|e| e.to_string()))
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
            let stem = if kodak_here { format!("{name}_kodak") } else { name.clone() };
            let (png_path, jpg_path) = (job.dir.join(format!("{stem}.png")), job.dir.join(format!("{stem}.jpg")));
            if !(job.png && png_path.exists() || !job.png) || !(job.jpeg && jpg_path.exists() || !job.jpeg) {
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
                        if job.png {
                            let r = publish(&png_path, |part| {
                                let f = std::fs::File::create_new(part).map_err(|e| e.to_string())?;
                                wr::png8(f, img.w, img.h, &img.rgb, Some(&meta)).map_err(|e| e.to_string())
                            });
                            step(&format!("{stem}.png"), r, &mut res, &mut log);
                        }
                        if job.jpeg {
                            let r = publish(&jpg_path, |part| {
                                let f = std::fs::File::create_new(part).map_err(|e| e.to_string())?;
                                let mut enc = jpeg_encoder::Encoder::new(std::io::BufWriter::new(f), job.quality.clamp(1, 100));
                                for seg in wr::jpeg_app1(&meta) {
                                    enc.add_app_segment(1, seg).map_err(|e| e.to_string())?;
                                }
                                enc.encode(&img.rgb, img.w as u16, img.h as u16, jpeg_encoder::ColorType::Rgb).map_err(|e| e.to_string())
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
                    step(&format!("{stem}.png"), Ok(false), &mut res, &mut log);
                }
                if job.jpeg {
                    step(&format!("{stem}.jpg"), Ok(false), &mut res, &mut log);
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

fn orient_name(o: Orient) -> String {
    format!("turned {}x90 clockwise{}", o.quarter_turns % 4, if o.mirror { ", mirrored" } else { "" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pakon_fx35::roll::{Edits, OpenOpts};

    fn root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    #[test]
    fn existing_files_are_never_replaced() {
        let dir = root().join("target/test-gui-m8-publish");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.bin");
        assert!(publish(&f, |p| std::fs::write(p, b"one").map_err(|e| e.to_string())).unwrap());
        assert!(!publish(&f, |p| std::fs::write(p, b"two").map_err(|e| e.to_string())).unwrap());
        assert_eq!(std::fs::read(&f).unwrap(), b"one");
        assert!(!dir.join("a.bin.part").exists());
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
        let boxes = pakon_fx35::roll::read_frames(&scan).expect("frames.toml");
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
            names: Vec::new(),
            roll_adjust: Adjust::NONE,
        };
        let r = run_export(&job, &roll, &a.render, Some(&kd), None, &AtomicBool::new(false), |_, _, _| {});
        assert!(r.failed.is_empty() && r.skipped == 0, "{r:?}");
        // The GUI's names follow the DX rule (this scan has no DX: frame_NN, as the CLI output).
        let names = stems_of(&roll, &job.frames);
        for k in 1..=boxes.len() {
            let n = &names[k - 1];
            // The same pictures (the GUI's files also carry metadata the CLI's do not).
            assert_eq!(tiff_pixels(&out.join(format!("{n}.tif"))), tiff_pixels(&cli.join(format!("frame_{k:02}.tif"))), "tif {k}");
            assert_eq!(
                png_idat(&out.join(format!("{n}_kodak.png"))),
                png_idat(&cli.join(format!("frame_{k:02}_kodak.png"))),
                "kodak png {k}"
            );
            let jpg = std::fs::read(out.join(format!("{n}_kodak.jpg"))).unwrap();
            assert!(jpg.len() > 1000);
            // EXIF and XMP in the JPEG: the frame's label in the description.
            assert!(jpg.windows(6).any(|w| w == b"Exif\0\0"));
            assert!(jpg.windows(n.len() - 6).any(|w| w == &n.as_bytes()[6..]));
            assert!(jpg.windows(28).any(|w| w == b"http://ns.adobe.com/xap/1.0/"));
        }
        // A second run leaves every file alone.
        let r2 = run_export(&job, &roll, &a.render, Some(&kd), None, &AtomicBool::new(false), |_, _, _| {});
        assert_eq!(r2.written, 0);
        assert!(r2.skipped >= boxes.len() * 3, "{r2:?}");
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
        let boxes = pakon_fx35::roll::read_frames(&scan).expect("frames.toml");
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
                names: Vec::new(),
                roll_adjust: Adjust::NONE,
            };
            let r = run_export(&job, &roll, &a.render, Some(&kd), None, &AtomicBool::new(false), |_, _, _| {});
            assert!(r.failed.is_empty(), "{r:?}");
            let png = std::fs::read(out.join("frame_01_kodak.png")).unwrap();
            (png_idat(&out.join("frame_01_kodak.png")), std::fs::read_to_string(out.join("export.txt")).unwrap(), png)
        };
        let (chosen, log, file) = run(FilmChoice::Code(96, 1), "test-film-chosen");
        assert_eq!(chosen, png_idat(&cli.join("frame_01_kodak.png")));
        assert!(log.contains("KODAK GOLD 400 GEN 9"), "{log}");
        // The chosen film's ISO in the file's metadata (XMP keyword).
        assert!(file.windows(23).any(|w| w == b"<rdf:li>ISO 400</rdf:li"), "no ISO keyword");
        let (unknown, _, _) = run(FilmChoice::Unknown, "test-film-unknown");
        assert_ne!(chosen, unknown);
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
        let boxes = pakon_fx35::roll::read_frames(&scan).expect("frames.toml");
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
                names: vec!["f".into()],
                roll_adjust: Adjust::NONE,
            };
            let r = run_export(&job, &roll, &a.render, Some(&kd), None, &AtomicBool::new(false), |_, _, _| {});
            assert!(r.failed.is_empty(), "{r:?}");
            let png = if kodak8 { "f_kodak.png" } else { "f.png" };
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
                c.curves[0] = pakon_fx35::adjust::Curve::from_points(&[(128, 170)]);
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
        if !dir.join(pakon_fx35::roll::ROLL_FILE).exists() {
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
        if !scan.join(pakon_fx35::ir::IR_FILE).exists() {
            eprintln!("skipping: no IR scan");
            return;
        }
        let len = |n: &str| std::fs::metadata(scan.join(n)).unwrap().len();
        let lens = (len("strip.raw"), len(pakon_fx35::ir::IR_FILE));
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
                names: vec!["frame_01".into()],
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
        assert_eq!((len("strip.raw"), len(pakon_fx35::ir::IR_FILE)), lens);
    }
}
