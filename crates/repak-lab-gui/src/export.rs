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
use repak_lab::render::pnr::{Noise, nearest_speed};
use repak_lab::render::slide::{Balance, Slide};
use repak_lab::render::{FrameStats, Image12, Kodak, RollBalance, ScpLut};
use repak_lab::ir::{Cleaner, Patch};
use repak_lab::print;
use repak_lab::roll::denoise;
use repak_lab::roll::{FilmChoice, FrameBox, Orient, Rgb8, Roll, export as wr};
use repak_lab::session::dx::ProdTable;

use crate::films;

/// A box's geometry: first line, last line, first pixel, last pixel.
pub type Geom = [usize; 4];

pub fn geom(b: &FrameBox) -> Geom {
    [b.first_line, b.last_line, b.first_px, b.last_px]
}

/// `Roll::frame12` with the error as text (at scale 1 exactly what `frames --kodak` renders from).
fn frame12(roll: &Roll, render: &Render, b: &FrameBox, scale: usize, patch: Option<&Patch>) -> Result<Image12, String> {
    roll.frame12(b, render, scale, patch).map_err(|e| e.to_string())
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
    let (_, _, x) = roll.frame_x(&sample_box(b, line, px), render, 1, None, &Adjust::NONE, None).map_err(|e| e.to_string())?;
    Ok(Domain::plain(render).to_cv(mean3(x.into_iter())))
}

/// The IR patch of box `b` when cleaning is asked for and the roll has an IR plane.
pub fn ir_patch(roll: &Roll, ir: Option<&Cleaner>, b: &FrameBox) -> Result<Option<Arc<Patch>>, String> {
    match ir {
        Some(c) => c.patch(roll, b).map(Some).map_err(|e| format!("dust removal: {e}")),
        None => Ok(None),
    }
}

/// What Kodak's rendering needs to know beyond the frame itself.
pub enum Bal {
    /// Colour negative: the roll balance and the geometries (film order) it was made over;
    /// `tone`: Kodak's automatic tone (its Premium look) on every frame.
    Roll { key: Vec<Geom>, rb: Arc<RollBalance>, tone: bool },
    /// Slides: every frame stands alone, with Kodak's own balance of it (`auto`) or none.
    Slide { auto: bool },
}

impl Bal {
    /// Frame `b` can be rendered with it.
    pub fn covers(&self, b: &FrameBox) -> bool {
        match self {
            Bal::Roll { key, .. } => key.contains(&geom(b)),
            Bal::Slide { .. } => true,
        }
    }

    /// The same balance with Kodak's automatic tone on or off (colour negative; slides as they are).
    pub fn with_tone(&self, on: bool) -> Bal {
        match self {
            Bal::Roll { key, rb, .. } => Bal::Roll { key: key.clone(), rb: rb.clone(), tone: on },
            Bal::Slide { auto } => Bal::Slide { auto: *auto },
        }
    }
}

/// Which of Kodak's renderings a film gets.
enum Engine {
    Negative { kodak: Arc<Kodak>, base: [i64; 3], stats: Mutex<HashMap<Geom, Arc<FrameStats>>> },
    /// Positive film (`repak_lab::render::slide`), with the frames' balances made so far.
    Slide { slide: Arc<Slide>, balances: Mutex<HashMap<Geom, Arc<Balance>>> },
}

/// Slide balances kept (a frame box being dragged leaves one per place).
const SLIDE_BALANCES: usize = 100;

/// Kodak's rendering for one opened roll.
pub struct Kd {
    engine: Engine,
    /// The film code the scan read (scan.toml [dx]) and what it said.
    scan_dx: Option<(i16, i16)>,
    scan_note: String,
    /// Kodak's bundled film table (names in the notes).
    table: &'static ProdTable,
}

impl Kd {
    /// `None` for B&W, which has our own rendering only; the error text when the bundle cannot
    /// be loaded.
    pub fn new(roll: &Roll, render: &Render) -> Option<Result<Kd, String>> {
        let engine = match ColourPath::of(roll.mode.film) {
            ColourPath::Negative => {
                let base = render.display.as_ref()?.base.map(|v| v as i64);
                Kodak::shared().map(|kodak| Engine::Negative { kodak, base, stats: Mutex::default() })
            }
            ColourPath::Slide => Slide::shared().map(|slide| Engine::Slide { slide, balances: Mutex::default() }),
            ColourPath::Grey => return None,
        };
        Some(engine.and_then(|engine| {
            let (scan_dx, scan_note) = roll_film_code(roll);
            Ok(Kd { engine, scan_dx, scan_note, table: films::table()? })
        }))
    }

    /// Slides: no roll balance, [`Bal::Slide`] at once.
    pub fn is_slide(&self) -> bool {
        matches!(self.engine, Engine::Slide { .. })
    }

    /// Where the adjustments work in Kodak's rendering (from its output step).
    pub fn adjust_domain(&self) -> Domain {
        match &self.engine {
            Engine::Negative { kodak, .. } => kodak.adjust_domain,
            Engine::Slide { slide, .. } => slide.adjust_domain,
        }
    }

    /// The frame's 12-bit image at 1/`scale` size that Kodak's rendering starts from.
    pub fn frame12(&self, roll: &Roll, render: &Render, b: &FrameBox, scale: usize, patch: Option<&Patch>) -> Result<Image12, String> {
        match &self.engine {
            Engine::Negative { .. } => frame12(roll, render, b, scale, patch),
            Engine::Slide { slide, .. } => roll.frame12_by(b, scale, patch, |x| slide.romm12(x)).map_err(|e| e.to_string()),
        }
    }

    /// Kodak's balance of slide frame `b`, made from the frame at full size.
    fn slide_balance(&self, roll: &Roll, render: &Render, b: &FrameBox) -> Result<Option<Arc<Balance>>, String> {
        let Engine::Slide { slide, balances } = &self.engine else { return Ok(None) };
        let key = geom(b);
        if let Some(x) = balances.lock().ok().and_then(|c| c.get(&key).cloned()) {
            return Ok(Some(x));
        }
        let x = Arc::new(slide.analyse(&self.frame12(roll, render, b, 1, None)?)?);
        if let Ok(mut c) = balances.lock() {
            if c.len() >= SLIDE_BALANCES {
                c.clear();
            }
            c.insert(key, x.clone());
        }
        Ok(Some(x))
    }

    /// The code Kodak's roll correction gets for the user's choice, and a line saying why.
    pub fn resolve(&self, c: &FilmChoice) -> (Option<(i16, i16)>, String) {
        match *c {
            FilmChoice::FromScan => (self.scan_dx, self.scan_note.clone()),
            FilmChoice::Unknown => (None, "film chosen: unknown (no film code)".into()),
            // Kodak's correction checks only that a code is present (render::analyse_roll).
            FilmChoice::Other(None) => (Some((0, 0)), "film chosen: other colour negative film".into()),
            FilmChoice::Other(Some(ref n)) => (Some((0, 0)), format!("film chosen by the user: {} (no DX code)", films::title(&n.name, n.iso))),
            FilmChoice::Code(p, g, ref named) => {
                let name = match named {
                    Some(n) => films::title(&n.name, n.iso),
                    None => films::describe(self.table, p, g).unwrap_or_else(|| format!("code {p}-{g}")),
                };
                (Some((p as i16, g as i16)), format!("film chosen by the user: {name}"))
            }
        }
    }

    /// The balance over `boxes` (film order). Statistics come from the cache or are computed on
    /// up to four threads; the cache keeps only these boxes afterwards. Slides have none: their
    /// frames come out without Kodak's own balance ([`Bal::Slide`]). `tone`: Kodak's automatic
    /// tone ([`Bal::Roll`]).
    pub fn balance(&self, roll: &Roll, render: &Render, boxes: &[FrameBox], dx: Option<(i16, i16)>, tone: bool) -> Result<Bal, String> {
        let Engine::Negative { kodak, base, stats } = &self.engine else { return Ok(Bal::Slide { auto: false }) };
        // The roll balance is measured on the frames as scanned (IR cleaning changes a few
        // percent of the pixels and is a per-roll switch; the balance stays the same either way).
        let stats_of = |b: &FrameBox| kodak.frame_stats(&frame12(roll, render, b, 1, None)?);
        let keys: Vec<Geom> = boxes.iter().map(geom).collect();
        let missing: Vec<usize> = {
            let c = stats.lock().map_err(|_| "statistics cache poisoned".to_string())?;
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
                        match stats_of(&boxes[i]) {
                            Ok(st) => {
                                if let Ok(mut c) = stats.lock() {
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
            let mut c = stats.lock().map_err(|_| "statistics cache poisoned".to_string())?;
            c.retain(|k, _| keys.contains(k));
            keys.iter().map(|k| c.get(k).cloned().ok_or_else(|| "missing frame statistics".to_string())).collect::<Result<_, _>>()?
        };
        let refs: Vec<&FrameStats> = v.iter().map(|a| &**a).collect();
        let rb = kodak.analyse_roll(&refs, *base, ScpLut::Identity, dx);
        Ok(Bal::Roll { key: keys, rb: Arc::new(rb), tone })
    }

    /// The frame in Kodak's rendering at 1/`scale` size, 8-bit sRGB, turned by `orient`. The
    /// balance is the roll's (made at full size); a reduced frame only sets the pixel count.
    /// With `patch` the IR-cleaned pixels go in.
    /// `adj`: the user's adjustments, applied before Kodak's ICC step (repak_lab::adjust), their
    /// noise reduction (film of `iso`) before the balance.
    #[allow(clippy::too_many_arguments)]
    pub fn render(&self, roll: &Roll, render: &Render, bal: &Bal, b: &FrameBox, scale: usize, orient: Orient, patch: Option<&Patch>, adj: &Adjust, iso: Option<u32>) -> Result<Rgb8, String> {
        let noise = adj.noise_step(iso);
        let img = if noise == Noise::OFF || !denoise::applies(render) {
            self.frame12(roll, render, b, scale, patch)?
        } else {
            let full = roll.planes12(b, render, patch).map_err(|e| e.to_string())?;
            denoise::kodak12(&full, scale, &noise).map_err(|e| e.to_string())?
        };
        Ok(self.finish(b, self.balanced(roll, render, bal, b, img, scale)?, orient, adj, scale))
    }

    /// The frame's 12-bit image `img` ([`Self::frame12`], 1/`scale` size) through Kodak's steps
    /// before the adjustments (balance, falloff, automatic tone if on; slides: brightness table,
    /// balance), not turned.
    pub fn balanced(&self, roll: &Roll, render: &Render, bal: &Bal, b: &FrameBox, mut img: Image12, scale: usize) -> Result<Image12, String> {
        match (&self.engine, bal) {
            (Engine::Negative { kodak, .. }, Bal::Roll { key, rb, tone }) => {
                kodak.prepare_scaled(&mut img, rb, frame_index(key, b)?, *tone, &Noise::OFF, scale)?;
            }
            (Engine::Slide { slide, .. }, Bal::Slide { auto }) => {
                let x = if *auto { self.slide_balance(roll, render, b)? } else { None };
                slide.prepare(&mut img, x.as_deref());
            }
            _ => return Err("the balance is another film's".into()),
        }
        Ok(img)
    }

    /// A [`Self::balanced`] image of box `b` with the adjustments, to 8-bit sRGB, with `b`'s
    /// red eyes fixed, turned.
    pub fn finish(&self, b: &FrameBox, mut img: Image12, orient: Orient, adj: &Adjust, scale: usize) -> Rgb8 {
        let mut rgb = match &self.engine {
            Engine::Negative { kodak, .. } => kodak.finish(&mut img, adj, scale),
            Engine::Slide { slide, .. } => slide.finish(&mut img, adj, scale),
        };
        if !repak_lab::redeye::PARKED {
            repak_lab::redeye::fix_rgb8(b, img.w, img.h, &mut rgb);
        }
        let (w, h, rgb) = orient.apply(&rgb, img.w, img.h);
        Rgb8 { w, h, rgb }
    }

    /// The balanced 12-bit values (before the adjustments) around strip line `line`, pixel `px`
    /// of box `b`: the mean over a small square (the neutral picker). Lens falloff is left out.
    pub fn sample(&self, roll: &Roll, render: &Render, bal: &Bal, b: &FrameBox, line: usize, px: usize) -> Result<[f32; 3], String> {
        let mut img = self.frame12(roll, render, &sample_box(b, line, px), 1, None)?;
        match (&self.engine, bal) {
            (Engine::Negative { kodak, .. }, Bal::Roll { key, rb, .. }) => kodak.balance_fugc(&mut img, rb, frame_index(key, b)?),
            // The balance is the whole frame's.
            _ => img = self.balanced(roll, render, bal, b, img, 1)?,
        }
        Ok(mean3(img.data.iter().map(|&v| v as f32)))
    }
}

/// The place of frame `b` in a roll balance made over `key`.
fn frame_index(key: &[Geom], b: &FrameBox) -> Result<usize, String> {
    let g = geom(b);
    key.iter().position(|k| *k == g).ok_or_else(|| "the frame is not part of the roll balance".into())
}

/// The film's name and ISO (roll head, recent rolls, file names, the exported files' metadata),
/// for every kind of film: the user's choice (by its chosen name, else its code's), or the code
/// the scan read; `None` for unknown or other film (no code to name) and codes no list knows. No
/// ISO when it is not known or the films on the code differ in speed.
pub fn film_meta(roll: &Roll, c: &FilmChoice) -> Option<(String, Option<u32>)> {
    if let Some(n) = c.chosen() {
        return Some((n.name.clone(), n.iso));
    }
    let (p, g) = film_code(roll, c)?;
    films::name_iso(films::table().ok()?, p, g)
}

/// The film's code: the user's choice, else the one the scan read; `None` for a film without one.
pub fn film_code(roll: &Roll, c: &FilmChoice) -> Option<(u8, u8)> {
    match *c {
        FilmChoice::Code(p, g, _) => Some((p, g)),
        FilmChoice::FromScan => detected_code(roll),
        FilmChoice::Unknown | FilmChoice::Other(_) => None,
    }
}

/// The film's speed for the noise reduction: as our film list has it ([`film_meta`]), else
/// Kodak's table's for its code (a code whose films differ in speed); `None` when neither knows
/// (the filter then takes ISO 400's settings, `pnr::nearest_speed`).
pub fn film_speed(roll: &Roll, c: &FilmChoice) -> Option<u32> {
    film_meta(roll, c).and_then(|m| m.1).or_else(|| {
        let (p, g) = film_code(roll, c)?;
        films::table().ok()?.iso(p, g)
    })
}

/// The product / generation code read from the film ([`roll_film_code`]), as the film table has it.
pub fn detected_code(roll: &Roll) -> Option<(u8, u8)> {
    let (p, g) = roll_film_code(roll).0?;
    Some((u8::try_from(p).ok()?, u8::try_from(g).ok()?))
}

/// The roll's film code: each strip's ([`repak_lab::roll::Part::film_code`]) in turn (an
/// uncut roll has one, a cut-strips roll one per strip), the first strip that has one;
/// otherwise the first strip's note. Worked out once per strip.
pub fn roll_film_code(roll: &Roll) -> (Option<(i16, i16)>, String) {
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
    /// Slides in Kodak's colour: with Kodak's automatic brightness.
    pub slide_auto: bool,
    /// Colour negative in Kodak's colour: with Kodak's automatic tone (its Premium look).
    pub kodak_tone: bool,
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
            let (w, h) = print::Frame::size_for(b.lines(), b.pixels(), o.quarter_turns % 2 == 1);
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
    let f = std::io::BufWriter::new(std::fs::File::create_new(path).map_err(|e| e.to_string())?);
    let dpi = dpi.min(u16::MAX as u32) as u16;
    wr::jpeg8(f, img.w, img.h, &img.rgb, false, PRINT_QUALITY, Some(dpi), Some(meta)).map_err(|e| e.to_string())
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
    /// The roll's saved name (`%name%`), else the file's name.
    pub name: String,
    pub film: String,
    pub iso: String,
    pub date: String,
}

impl NameCtx {
    /// The roll file's stem, the film name and ISO ([`film_meta`], for the user's film choice) and the
    /// scan date. The scan time is not stored in scan.toml: the date is the one the roll file's
    /// name starts with (new rolls are named `YYYY-MM-DD_HHMM.fx35`), else the roll file's
    /// modification date, else empty.
    pub fn of(roll: &Roll, film: &FilmChoice) -> NameCtx {
        let (name, iso) = film_meta(roll, film).unwrap_or_default();
        let iso = iso.map(|i| i.to_string()).unwrap_or_default();
        let stem = crate::recent::roll_stem(&roll.dir);
        let named = repak_lab::roll::read_edits(&roll.dir).ok().flatten().map(|e| e.name).filter(|n| !n.trim().is_empty());
        NameCtx { name: named.unwrap_or_else(|| stem.clone()), roll: stem, film: name, iso, date: roll_date(&roll.dir) }
    }
}

fn roll_date(dir: &Path) -> String {
    if let Some((y, m, d, _)) = crate::recent::roll_stamp(dir) {
        return format!("{y:04}-{m:02}-{d:02}");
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
                "name" => ctx.name.clone(),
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
                if matches!(w.as_str(), "frame" | "no" | "roll" | "name" | "film" | "iso" | "date" | "colour") {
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
/// [`repak_lab::roll::frame_labels`].
pub fn labels_of(roll: &Roll, frames: &[(usize, FrameBox, Orient)]) -> Vec<String> {
    // The roll's DX list (a cut-strips roll: every strip's, joined in feed order).
    let dx = roll.dx_list();
    let boxes: Vec<FrameBox> = frames.iter().map(|f| f.1).collect();
    repak_lab::roll::frame_labels(dx.as_deref(), &boxes)
}

/// The job's frame labels: the ones it carries when there is one per frame, else
/// [`labels_of`].
fn job_labels<'a>(job: &'a ExportJob, roll: &Roll) -> std::borrow::Cow<'a, [String]> {
    if job.labels.len() == job.frames.len() { std::borrow::Cow::Borrowed(&job.labels) } else { std::borrow::Cow::Owned(labels_of(roll, &job.frames)) }
}

/// Whether frame `b` will get Kodak's rendering in its 8-bit files, as far as it can be told
/// before the roll balance is made (the balance can still fail: then the file is plain).
fn predicts_kodak(job: &ExportJob, kd: Option<&Kd>, b: &FrameBox) -> bool {
    job.kodak8 && (job.jpeg || job.png || job.print.is_some()) && kd.is_some_and(|k| k.is_slide() || job.included.iter().any(|x| geom(x) == geom(b)))
}

/// The files the job would write: `(path, exists now)`, every format. The names are those of
/// [`run_export`] (with `%colour%` as predicted before the balance is made).
pub fn target_files(job: &ExportJob, roll: &Roll, kd: Option<&Kd>) -> Vec<(PathBuf, bool)> {
    let kodak: Vec<bool> = job.frames.iter().map(|f| predicts_kodak(job, kd, &f.1)).collect();
    let names = job_names(job, roll, &kodak);
    let mut v = Vec::new();
    if let Some(pj) = &job.print {
        let labels = job_labels(job, roll);
        let ctx = NameCtx::of(roll, &job.film);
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

fn job_names(job: &ExportJob, roll: &Roll, kodak: &[bool]) -> Vec<(String, String)> {
    let labels = job_labels(job, roll);
    plan_names(&job.pattern, &NameCtx::of(roll, &job.film), &labels, kodak)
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
        Some(kd) if job.kodak8 && want8 && kd.is_slide() => Some(Ok(Bal::Slide { auto: job.slide_auto })),
        Some(kd) if job.kodak8 && want8 && !job.included.is_empty() => {
            progress(0, job.frames.len(), "Balancing the roll...".into());
            Some(kd.balance(roll, render, &job.included, kd.resolve(&job.film).0, job.kodak_tone))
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
    if let Some(Ok(Bal::Slide { auto })) = &bal {
        log.push_str(&format!("slide colour: Kodak's, automatic brightness {}\n", if *auto { "on" } else { "off" }));
    } else if let Some(kd) = kd.filter(|k| !k.is_slide()) {
        log.push_str(&format!("{}\n", kd.resolve(&job.film).1));
        if let Some(Ok(Bal::Roll { tone: true, .. })) = &bal {
            log.push_str("Kodak's automatic tone: on\n");
        }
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
    let labels = job_labels(job, roll);
    let kodak_frame: Vec<bool> = job
        .frames
        .iter()
        .map(|f| job.kodak8 && want8 && matches!((&bal, kd), (Some(Ok(bl)), Some(_)) if bl.covers(&f.1)))
        .collect();
    let ctx = NameCtx::of(roll, &job.film);
    let names = plan_names(&job.pattern, &ctx, &labels, &kodak_frame);
    // The print pages, planned before any file is written (their count joins the progress).
    let print_plan = job.print.as_ref().map(|pj| print_plan(pj, &job.frames, &labels, &ctx, &kodak_frame, None));
    let pages = match &print_plan {
        Some(Ok(p)) => p.pages.len(),
        _ => 0,
    };
    let total = total + pages;
    // The film's name and ISO for every file's metadata (the DX code or the user's choice).
    let (film, iso) = film_meta(roll, &job.film).map_or((None, None), |(n, i)| (Some(n), i));
    if let Some(f) = &film {
        log.push_str(&format!("metadata: film {f}{}\n", iso.map(|i| format!(", ISO {i}")).unwrap_or_default()));
    }
    let speed = film_speed(roll, &job.film);
    if job.frames.iter().any(|f| f.1.adjust.unwrap_or(job.roll_adjust).noise > 0) {
        log.push_str(&match denoise::applies(render) {
            true => format!("noise reduction: Kodak's filter for ISO {} film\n", nearest_speed(speed)),
            false => "noise reduction: not used, it needs negative film\n".to_string(),
        });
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
        let detail = format!("box lines {}..{} px {}..{}, {}", b.first_line, b.last_line, b.first_px, b.last_px, orient_name(*orient));
        let step = |what: &str, r: Result<Wrote, String>, res: &mut ExportResult, log: &mut String| record(res, log, what, r, &detail);
        // The frame's IR patch, made once when a file of this frame is written.
        let pc: std::cell::OnceCell<Result<Option<Arc<Patch>>, String>> = std::cell::OnceCell::new();
        let patch = || pc.get_or_init(|| ir_patch(roll, ir, b)).clone();
        if job.tiff {
            let file = format!("{tif_stem}.tif");
            let path = job.dir.join(&file);
            let r = if job.existing == Existing::Skip && path.exists() {
                Ok(Wrote::Skipped)
            } else {
                patch().and_then(|p| roll.frame16(b, render, p.as_deref(), &adj, speed).map_err(|e| e.to_string())).and_then(|(w, h, d)| {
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
                    (Some(Ok(bl)), Some(_)) if bl.covers(b) => kodak_here = true,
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
                            (Some(Ok(bl)), Some(kd)) => kd.render(roll, render, bl, b, 1, *orient, p.as_deref(), &adj, speed),
                            _ => Err("no balance".into()),
                        }
                    } else {
                        roll.frame_rgb8(b, render, 1, *orient, p.as_deref(), &adj, speed).map_err(|e| e.to_string())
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
                                let f = std::io::BufWriter::new(std::fs::File::create_new(part).map_err(|e| e.to_string())?);
                                let (data, is_grey) = grey.as_ref().map_or((&img.rgb, false), |g| (g, true));
                                wr::jpeg8(f, img.w, img.h, data, is_grey, job.quality, None, Some(&meta)).map_err(|e| e.to_string())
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
        let ctx = PrintCtx { job, roll, render, kd, ir, bal: bal.as_ref().and_then(|b| b.as_ref().ok()), kodak: &kodak_frame, film: film.clone(), iso, speed };
        match plan {
            Ok(plan) if !res.cancelled => {
                let names = print_names(pj, &plan, &names, &NameCtx::of(roll, &job.film));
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
    /// The film's speed for the noise reduction ([`film_speed`]).
    speed: Option<u32>,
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
    let mut last = print::LastFrame::default();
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
            let img = print::compose_shared(page, |cell| {
                let n = cell.frame;
                let (_, b, orient) = &job.frames[n];
                let (fw, fh) = print::Frame::size_for(b.lines(), b.pixels(), orient.quarter_turns % 2 == 1);
                let scale = cell.scale_for(fw, fh);
                last.get(n, scale, || {
                    if patch.as_ref().is_none_or(|p| p.0 != n) {
                        patch = Some((n, ir_patch(c.roll, c.ir, b)));
                    }
                    let p = patch.as_ref().map_or(Ok(None), |p| p.1.clone())?;
                    let adj = b.adjust.unwrap_or(job.roll_adjust);
                    match (c.kodak[n], c.kd, c.bal) {
                        (true, Some(kd), Some(bl)) => kd.render(c.roll, c.render, bl, b, scale, *orient, p.as_deref(), &adj, c.speed),
                        _ => c.roll.frame_rgb8(b, c.render, scale, *orient, p.as_deref(), &adj, c.speed).map_err(|e| e.to_string()),
                    }
                })
            })?;
            write_print_jpeg(part, &img, s.dpi, &meta)
        });
        let on: Vec<&str> = page.cells.iter().map(|c| labels[c.frame].as_str()).collect();
        record(res, log, &names[k], r, &format!("{} x {} px; frames {}", page.w, page.h, on.join(" ")));
    }
}

/// Counts one file's outcome in `res` and logs it: "what: written (detail)" or "replaced
/// (detail)", "already there, skipped", or "FAILED error".
fn record(res: &mut ExportResult, log: &mut String, what: &str, r: Result<Wrote, String>, detail: &str) {
    match r {
        Ok(w @ (Wrote::New | Wrote::Replaced)) => {
            res.written += 1;
            if w == Wrote::Replaced {
                res.replaced += 1;
            }
            log.push_str(&format!("{what}: {} ({detail})\n", if w == Wrote::Replaced { "replaced" } else { "written" }));
        }
        Ok(Wrote::Skipped) => {
            res.skipped += 1;
            log.push_str(&format!("{what}: already there, skipped\n"));
        }
        Err(e) => {
            res.failed.push(format!("{what}: {e}"));
            log.push_str(&format!("{what}: FAILED {e}\n"));
        }
    }
}

fn orient_name(o: Orient) -> String {
    format!("turned {}x90 clockwise{}", o.quarter_turns % 4, if o.mirror { ", mirrored" } else { "" })
}

/// Opens `dir` in the system file manager (explorer, open, xdg-open), detached. Its exit status
/// is not looked at (explorer returns 1 even when it opened the folder); `Err` only when the
/// folder is missing or the program cannot be started.
pub fn open_folder(dir: &Path) -> std::io::Result<()> {
    if !dir.is_dir() {
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, format!("{} is not a folder", dir.display())));
    }
    // explorer opens the Documents folder for a path with forward slashes.
    #[cfg(windows)]
    return system_open(dir.as_os_str().to_string_lossy().replace('/', "\\").as_ref());
    #[cfg(not(windows))]
    system_open(dir.as_os_str())
}

/// Opens a web address in the default browser, detached (the About dialog's credit line).
pub fn open_link(url: &str) -> std::io::Result<()> {
    system_open(url.as_ref())
}

/// Hands `what` (a folder or a URL) to the system's opener: explorer, open or xdg-open.
fn system_open(what: &std::ffi::OsStr) -> std::io::Result<()> {
    #[cfg(windows)]
    let mut cmd = std::process::Command::new("explorer");
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut cmd = std::process::Command::new("xdg-open");
    cmd.arg(what);
    let mut child = cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn()?;
    // Reaped on its own thread, so it never lingers as a zombie and the UI never waits for it.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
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
        let ctx = NameCtx { roll: "2026-12-11_1815".into(), name: "Bali day 2".into(), film: "KODAK GOLD 400".into(), iso: "400".into(), date: "2026-12-11".into() };
        assert_eq!(expand("%name% %roll%", &ctx, "x", 1, "kodak"), "Bali day 2 2026-12-11_1815");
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

    /// A test roll from work/captures/rolls, looked up from the repository root upward (a git
    /// worktree sits inside the main checkout); `None` (the test skips) when it is absent.
    fn test_roll(name: &str) -> Option<PathBuf> {
        let p = root().ancestors().map(|d| d.join("work/captures/rolls").join(name)).find(|p| p.exists());
        if p.is_none() {
            eprintln!("skipping: no test roll {name}");
        }
        p
    }

    /// The small colour-negative test roll (Base 8 with an IR plane), analysed, with its found
    /// boxes.
    fn small_roll() -> Option<(Roll, Render, Vec<FrameBox>)> {
        let roll = Roll::open(&test_roll("2026-12-09_2252.fx35")?, &OpenOpts::default()).unwrap();
        let a = roll.analyse(None).unwrap();
        let boxes = Edits::from_framing(&a.framing).boxes;
        assert!(boxes.len() >= 2, "the test roll has frames");
        Some((roll, a.render, boxes))
    }

    /// An export job of `frames` (first boxes, standard orientation) into `out`: no file type
    /// chosen, Kodak 8-bit, the roll balance over the first two boxes.
    fn job_of(out: &Path, boxes: &[FrameBox], frames: usize) -> ExportJob {
        ExportJob {
            dir: out.to_path_buf(),
            tiff: false,
            jpeg: false,
            png: false,
            quality: 90,
            kodak8: true,
            film: FilmChoice::FromScan,
            frames: boxes.iter().take(frames).enumerate().map(|(i, b)| (i, *b, Orient::default())).collect(),
            included: boxes[..2].to_vec(),
            ir_clean: false,
            labels: Vec::new(),
            pattern: String::new(),
            existing: Existing::Replace,
            print: None,
            roll_adjust: Adjust::NONE,
            slide_auto: false,
            kodak_tone: false,
        }
    }

    /// A roll taken as slide film (the stored colour negative roll, skipped when absent): a new
    /// one starts with Kodak's slide colour, which the export writes; automatic brightness
    /// changes the picture and is off by default; frames not marked Use get Kodak's colour too.
    #[test]
    fn slide_roll_gets_the_slide_colour() {
        let Some((mut roll, _, boxes)) = small_roll() else { return };
        roll.mode.film = repak_lab::session::mode::FilmType::Positive;
        let render = Render::fit(ColourPath::Slide, repak_lab::colour::NegMatrix::ZERO, &[]);
        let e = crate::film_defaults::new_edits(&roll, boxes.clone(), &Default::default());
        assert!(e.slide_kodak && !e.slide_auto_brightness);
        let kd = Kd::new(&roll, &render).expect("slide colour").unwrap();
        assert!(kd.is_slide());
        let run = |kodak8: bool, slide_auto: bool| {
            let out = out_dir(&format!("slide-{kodak8}-{slide_auto}"));
            let job = ExportJob { png: true, kodak8, slide_auto, included: Vec::new(), labels: vec!["f".into()], pattern: "%frame%-%colour%".into(), ..job_of(&out, &boxes, 1) };
            let r = run_export(&job, &roll, &render, Some(&kd), None, &AtomicBool::new(false), |_, _, _| {});
            assert!(r.failed.is_empty() && r.notes.is_empty(), "{r:?}");
            let got = png_idat(&out.join(if kodak8 { "f-kodak.png" } else { "f-plain.png" }));
            let _ = std::fs::remove_dir_all(&out);
            got
        };
        let (plain, kodak, auto) = (run(false, false), run(true, false), run(true, true));
        assert!(plain != kodak && kodak != auto);
        // The picker reads the picture the adjustments work on: its keys make the point grey.
        let (b, bal) = (&boxes[0], Bal::Slide { auto: false });
        let (line, px) = (b.first_line + b.lines() / 2, b.first_px + b.pixels() / 2);
        let p = kd.sample(&roll, &render, &bal, b, line, px).unwrap();
        let d = kd.adjust_domain();
        let q = Adjust::NONE.neutral_at(p, &d).pixel(p, &d);
        assert!(q.iter().all(|v| (v - q[0]).abs() <= 26.0), "{p:?} -> {q:?}");
    }

    /// A fresh output folder per test and process (parallel runs never share one).
    fn out_dir(name: &str) -> PathBuf {
        let out = root().join(format!("target/test-gui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        out
    }

    /// A PNG's width and height (IHDR).
    fn png_size(p: &Path) -> (usize, usize) {
        let d = png_idat(p);
        (u32::from_be_bytes(d[0..4].try_into().unwrap()) as usize, u32::from_be_bytes(d[4..8].try_into().unwrap()) as usize)
    }

    /// The whole export on a stored roll: a 16-bit TIFF, a Kodak PNG and a JPEG per frame at the
    /// frame's full size, with the frame label and metadata; Skip leaves every file alone, Replace
    /// replaces them all.
    #[test]
    fn export_writes_every_format() {
        let Some((roll, render, boxes)) = small_roll() else { return };
        let kd = Kd::new(&roll, &render).expect("colour negative").unwrap();
        let out = out_dir("export");
        let job = ExportJob { tiff: true, jpeg: true, png: true, ..job_of(&out, &boxes, 2) };
        let r = run_export(&job, &roll, &render, Some(&kd), None, &AtomicBool::new(false), |_, _, _| {});
        assert!(r.failed.is_empty() && r.written == 6 && r.skipped == 0 && r.replaced == 0, "{r:?}");
        // Both frames got Kodak's rendering (a plain fallback leaves a note).
        assert!(r.notes.is_empty(), "{:?}", r.notes);
        assert_eq!(existing_targets(&job, &roll, Some(&kd)).0.len(), 6);
        let names: Vec<String> = labels_of(&roll, &job.frames).iter().map(|l| format!("frame_{l}")).collect();
        for (n, (_, b, _)) in names.iter().zip(&job.frames) {
            let px = b.lines() * b.pixels();
            // 16-bit RGB: 6 bytes a pixel.
            assert_eq!(tiff_pixels(&out.join(format!("{n}.tif"))).len(), px * 6, "{n}.tif");
            let (w, h) = png_size(&out.join(format!("{n}.png")));
            assert_eq!(w * h, px, "{n}.png");
            let (jw, jh, _) = jpeg_info(&out.join(format!("{n}.jpg")));
            assert_eq!((jw as usize, jh as usize), (w, h), "{n}.jpg");
            // EXIF and XMP in the JPEG, with the frame's label.
            let jpg = std::fs::read(out.join(format!("{n}.jpg"))).unwrap();
            assert!(jpg.windows(6).any(|w| w == b"Exif\0\0"));
            assert!(jpg.windows(n.len() - 6).any(|w| w == &n.as_bytes()[6..]));
            assert!(jpg.windows(28).any(|w| w == b"http://ns.adobe.com/xap/1.0/"));
        }
        assert!(std::fs::read_to_string(out.join("export.txt")).unwrap().contains("8-bit files: Kodak-style where possible"));
        // A second run with Skip leaves every file alone; with Replace it replaces them all.
        let skip = ExportJob { existing: Existing::Skip, ..job.clone() };
        let r2 = run_export(&skip, &roll, &render, Some(&kd), None, &AtomicBool::new(false), |_, _, _| {});
        assert!(r2.written == 0 && r2.skipped == 6, "{r2:?}");
        let r3 = run_export(&job, &roll, &render, Some(&kd), None, &AtomicBool::new(false), |_, _, _| {});
        assert!(r3.failed.is_empty() && r3.replaced == 6 && r3.written == 6, "{r3:?}");
        assert!(r3.text().contains("replaced"));
        let _ = std::fs::remove_dir_all(&out);
    }

    /// Kodak's automatic tone changes the exported picture and export.txt says it was on.
    #[test]
    fn automatic_tone_reaches_the_export() {
        let Some((roll, render, boxes)) = small_roll() else { return };
        let kd = Kd::new(&roll, &render).expect("colour negative").unwrap();
        let run = |kodak_tone: bool| {
            let out = out_dir(&format!("tone-{kodak_tone}"));
            let job = ExportJob { png: true, kodak_tone, included: boxes.clone(), ..job_of(&out, &boxes, 1) };
            let r = run_export(&job, &roll, &render, Some(&kd), None, &AtomicBool::new(false), |_, _, _| {});
            assert!(r.failed.is_empty() && r.written == 1, "{r:?}");
            let png = out.join(format!("frame_{}.png", labels_of(&roll, &job.frames)[0]));
            let got = (png_idat(&png), std::fs::read_to_string(out.join("export.txt")).unwrap());
            let _ = std::fs::remove_dir_all(&out);
            got
        };
        let ((off, log_off), (on, log_on)) = (run(false), run(true));
        assert!(off != on);
        assert!(log_on.contains("Kodak's automatic tone: on\n") && !log_off.contains("automatic tone"), "{log_on}");
    }

    /// The film chosen in the picker reaches the roll correction and the metadata: product 96
    /// generation 1 is named in export.txt and gives a different picture than no film code.
    #[test]
    fn chosen_film_reaches_the_roll_correction() {
        let Some((roll, render, boxes)) = small_roll() else { return };
        let kd = Kd::new(&roll, &render).expect("colour negative").unwrap();
        let run = |film: FilmChoice, name: &str| {
            let out = out_dir(name);
            // The whole roll in the balance (as the GUI does with every frame marked Use).
            let job = ExportJob { png: true, film, included: boxes.clone(), ..job_of(&out, &boxes, 1) };
            let r = run_export(&job, &roll, &render, Some(&kd), None, &AtomicBool::new(false), |_, _, _| {});
            assert!(r.failed.is_empty() && r.written == 1, "{r:?}");
            let png = out.join(format!("frame_{}.png", labels_of(&roll, &job.frames)[0]));
            let got = (png_idat(&png), std::fs::read_to_string(out.join("export.txt")).unwrap(), std::fs::read(&png).unwrap());
            let _ = std::fs::remove_dir_all(&out);
            got
        };
        let (chosen, log, file) = run(FilmChoice::Code(96, 1, None), "film-chosen");
        assert!(log.contains("film chosen by the user: Kodak UltraMax 400"), "{log}");
        // The chosen film's ISO in the file's metadata (XMP keyword).
        assert!(file.windows(23).any(|w| w == b"<rdf:li>ISO 400</rdf:li"), "no ISO keyword");
        // The same code by its chosen name: the picture is the same, the name and ISO are the chosen.
        let named = repak_lab::roll::FilmName { name: "Some Film 320".into(), iso: Some(320) };
        let (same, log_n, file_n) = run(FilmChoice::Code(96, 1, Some(named)), "film-named");
        assert_eq!(same, chosen);
        assert!(log_n.contains("film chosen by the user: Some Film 320 (ISO 320)") && log_n.contains("metadata: film Some Film 320, ISO 320\n"), "{log_n}");
        assert!(file_n.windows(23).any(|w| w == b"<rdf:li>ISO 320</rdf:li"));
        let (unknown, log_u, _) = run(FilmChoice::Unknown, "film-unknown");
        assert!(log_u.contains("film chosen: unknown"), "{log_u}");
        assert_ne!(chosen, unknown);
    }

    /// The roll balance is measured on the frames in scan order, before any turn or mirror the
    /// user chose: turning every frame leaves the shifts as they were (Kodak's picture is the
    /// strip-order one, docs/re/ansel.md §2).
    #[test]
    fn balance_does_not_change_when_frames_are_turned() {
        let Some((roll, render, boxes)) = small_roll() else { return };
        let shifts = |boxes: &[FrameBox]| {
            let kd = Kd::new(&roll, &render).expect("colour negative").unwrap();
            let bal = kd.balance(&roll, &render, boxes, Some((96, 1)), false).unwrap();
            let Bal::Roll { rb, .. } = bal else { panic!("a roll balance") };
            rb.frames.iter().map(|f| f.fin).collect::<Vec<_>>()
        };
        let turned: Vec<FrameBox> = boxes
            .iter()
            .enumerate()
            .map(|(i, b)| FrameBox { orient: Some(Orient { quarter_turns: (i % 4) as u8, mirror: i % 2 == 1 }), ..*b })
            .collect();
        assert_eq!(shifts(&boxes), shifts(&turned));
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
        let Some(path) = test_roll("2026-12-10_2245.fx35") else { return };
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
                slide_auto: false,
                kodak_tone: false,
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
    /// Kodak PNG differ from the neutral export, lighter for a brightness step up, and export.txt
    /// lists them.
    #[test]
    fn adjustments_reach_the_export() {
        let Some((roll, render, boxes)) = small_roll() else { return };
        let kd = Kd::new(&roll, &render).expect("colour negative").unwrap();
        let run = |adj: Option<Adjust>, kodak8: bool| {
            let out = out_dir(&format!("adjust-{}-{kodak8}", adj.is_some()));
            let mut b = boxes[0];
            b.adjust = adj;
            let job = ExportJob {
                tiff: !kodak8,
                png: true,
                kodak8,
                frames: vec![(0, b, Orient::default())],
                labels: vec!["f".into()],
                pattern: "%frame%".into(),
                ..job_of(&out, &boxes, 1)
            };
            let r = run_export(&job, &roll, &render, Some(&kd), None, &AtomicBool::new(false), |_, _, _| {});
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
            // Noise reduction, with the filter for the film's speed.
            let ((p, t), log) = run(Some(Adjust { noise: 80, ..Adjust::NONE }), kodak8);
            assert!(p != p0 && (kodak8 || t != t0));
            assert!(log.contains("adjustments noise +80") && log.contains("Kodak's filter for ISO 200 film") && !log0.contains("noise"), "{log}");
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

    /// A roll without saved edits starts from the default of the film read from it, a film
    /// without one starts neutral, and "Not listed" has no default.
    #[test]
    fn new_roll_starts_from_its_film_default() {
        use crate::film_defaults::{FilmDefaults, Key, new_edits};
        let Some((roll, _, boxes)) = small_roll() else { return };
        let dir = out_dir("film-default");
        let key = Key::of(&roll, &FilmChoice::FromScan).expect("the roll's film was read");
        let a = Adjust { contrast: 4, noise: 30, ..Adjust::NONE };
        let d = FilmDefaults::save(&dir, &key, &a).unwrap();
        let e = new_edits(&roll, boxes.clone(), &d);
        assert_eq!((e.roll_adjust, &e.boxes), (a, &boxes));
        assert_eq!(new_edits(&roll, boxes, &FilmDefaults::default()).roll_adjust, Adjust::NONE);
        assert_eq!(d.start(Key::of(&roll, &FilmChoice::Code(109, 9, None)).as_ref()), Adjust::NONE);
        assert_eq!(Key::of(&roll, &FilmChoice::Other(None)), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A cut-strips roll (skipped when absent) takes its film code from its strips' DX replies.
    #[test]
    fn cut_strip_roll_has_its_film_code() {
        let Some(path) = test_roll("2026-12-11_1815.fx35") else { return };
        assert!(repak_lab::roll::is_cut_roll(&path), "the test roll is a cut-strips roll");
        let roll = Roll::open(&path, &OpenOpts::default()).unwrap();
        assert_eq!(roll_film_code(&roll).0, Some((35, 3)));
    }

    /// The film is named on every kind of roll (skipped when absent): the same roll taken as black
    /// and white has no Kodak colour but keeps its film's name and ISO.
    #[test]
    fn black_and_white_roll_has_its_film_name() {
        let Some((mut roll, render, _)) = small_roll() else { return };
        let colour = NameCtx::of(&roll, &FilmChoice::FromScan);
        assert_eq!(colour.iso, "200");
        roll.mode.film = repak_lab::session::mode::FilmType::Bw;
        assert!(Kd::new(&roll, &render).is_none());
        let bw = NameCtx::of(&roll, &FilmChoice::FromScan);
        assert_eq!((&bw.film, &bw.iso), (&colour.film, &colour.iso));
        assert!(!bw.film.is_empty());
    }

    /// The roll's IR plane reaches the export: with dust removal on the files differ from the
    /// ones with it off and export.txt says so; the roll file is not changed.
    #[test]
    fn ir_cleaning_reaches_the_export() {
        let Some((roll, render, boxes)) = small_roll() else { return };
        let len = || std::fs::metadata(&roll.dir).unwrap().len();
        let before = len();
        let ir = Cleaner::open(&roll).unwrap().expect("IR plane");
        let run = |on: bool| {
            let out = out_dir(&format!("ir-{on}"));
            let job = ExportJob { tiff: true, png: true, kodak8: false, ir_clean: on, labels: vec!["01".into()], ..job_of(&out, &boxes, 1) };
            let r = run_export(&job, &roll, &render, None, Some(&ir), &AtomicBool::new(false), |_, _, _| {});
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
        assert_eq!(len(), before);
    }
}
