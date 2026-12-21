//! The Roll screen's logic (docs/design/gui.md §3, §4.3, §4.6): opens a packed roll without a
//! device, shows the strip overview with the frame boxes, edits boxes and orientation, keeps the
//! edits in the roll file (`edits.toml`; `frames.toml` is only read; `strip.raw` is only read),
//! and renders thumbnails and the frame view on worker threads.
//!
//! The UI thread never reads the strip or renders: opening (one analysis pass) runs on its own
//! thread, frame images on a small pool with a priority queue (the frame on screen first, then
//! thumbnails in order). Results come back through a bounded channel that a timer drains; a
//! result is dropped when the box changed since the job was queued (epoch numbers).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use repak_lab::adjust::{Adjust, CONTROLS, Curve, Domain, HIST_BINS, Histogram, TONES};
use repak_lab::colour::{Path as ColourPath, Render};
use repak_lab::frames::{Choice, Kind};
use repak_lab::ir::Cleaner;
use repak_lab::roll::edits::{Order, move_items};
use repak_lab::roll::{self, Edits, FilmChoice, FrameBox, OpenOpts, Orient, Origin, Roll};
use repak_lab::roll::to8;
use slint::{ComponentHandle, Image, ModelRc, Rgb8Pixel, SharedPixelBuffer, SharedString, VecModel};

use crate::boxes::{self, Grab, Limits};
use crate::export::{self, Bal, ExportJob, ExportResult, Kd};
use crate::{AppWindow, BoxItem, CurvePoint, FrameItem, RollState, TileItem};

/// Quiet time after the last box edit before the roll balance is made again.
const BALANCE_DEBOUNCE: Duration = Duration::from_millis(500);
/// Quiet time after the last export-dialog change before the print page preview is drawn again.
const PRINT_PREVIEW_DEBOUNCE: Duration = Duration::from_millis(120);

/// Overview columns per tile image (tiles stay far below the 4096 px texture limit).
const TILE_COLS: usize = 1024;
/// Overview screen pixels per overview column.
const OV_SCALE: f32 = 0.5;
/// Pointer tolerance for grabbing a box edge, screen pixels.
const GRAB_PX: f64 = 6.0;
/// Messages handled per timer tick, and the result queue's size.
const MSGS_PER_TICK: usize = 64;
const QUEUE: usize = 256;
/// The grid print sizes of the export dialog's print panel (`RollState.print-cells`, same order),
/// as paper ids of `repak_lab::print::PAPERS`.
pub const PRINT_CELLS: [&str; 4] = ["3.5x5", "4x6", "5x7", "selphy-card"];

/// How much of a frame is rendered: 1/8 (thumbnail), 1/2 (fit to the window), 1/1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Thumb,
    Screen,
    Full,
}

impl Level {
    fn scale(self) -> usize {
        match self {
            Level::Thumb => 8,
            Level::Screen => 2,
            Level::Full => 1,
        }
    }
}

/// What the render threads share: the opened roll and its display fit.
struct Ctx {
    roll: Roll,
    render: Render,
    /// Kodak's rendering (colour negative only); `None` when not available.
    kd: Option<Arc<Kd>>,
    /// Why Kodak's data could not be loaded, if that was the reason.
    kd_err: Option<String>,
    /// The roll's IR plane for dust and scratch removal (scans made with the IR lane), with its
    /// per-frame cache of cleaned pixels; why it could not be opened, if it is there but broken.
    ir: Option<Cleaner>,
    ir_err: Option<String>,
    /// The DX index list (docs/re/dx-framing.md); `None` when the scan read no DX codes.
    dx: Option<Vec<repak_lab::dxframes::Entry>>,
    /// The last view's image before the adjustments, keyed by (entry, box epoch, balance
    /// generation, scale, IR): one entry, so slider moves re-run only the adjustments.
    prepared: Mutex<Option<(PrepKey, Arc<Prep>)>>,
}

impl Ctx {
    /// The roll was read backward: shown and exported in film order (reversed).
    fn backward(&self) -> bool {
        self.roll.dirs.backward
    }

    /// The roll's standard orientation (turned 180 degrees for a roll read backward).
    fn standard(&self) -> Orient {
        Orient::standard(self.backward())
    }
}

type PrepKey = (u64, u64, u64, usize, bool);

/// A frame image before the adjustments: Kodak's 12 bits after balance and falloff, or the plain
/// display values; not turned.
enum Prep {
    Kodak(repak_lab::render::Image12),
    Plain(usize, usize, Vec<f32>),
}

/// Kodak's film frame label of every box (`DX_ERROR` without DX), from the boxes' line spans as
/// they are now: TLB names frames after they are placed, so a moved or added box is named the
/// same way.
fn film_labels(ctx: &Ctx, spans: &[(usize, usize)]) -> Vec<String> {
    use repak_lab::dxframes;
    match &ctx.dx {
        Some(list) => dxframes::assign(spans, list).into_iter().map(dxframes::label).collect(),
        None => vec![dxframes::NO_DX.to_string(); spans.len()],
    }
}

/// [`film_labels`] for the line spans they were made for (made again only when a span changes).
type LabelCache = (Vec<(usize, usize)>, Rc<Vec<String>>);

struct Opened {
    epoch: u64,
    ctx: Arc<Ctx>,
    edits: Edits,
    auto: Vec<FrameBox>,
    cols: usize,
    rows: usize,
    bin: usize,
    note: String,
    /// The detected picture format(s), in words (roll info).
    formats: String,
}

/// The framing's formats in words: the main one, other formats mixed in with their counts, and
/// whether the user chose it (docs/design/frame-geometry.md §1).
fn format_words(choice: Choice, kind: Kind, kinds: &[Kind]) -> String {
    let name = |k: Kind| match k {
        Kind::Full => "full frame",
        Kind::Half => "half frame",
        Kind::XPan => "XPan",
    };
    let mut t = name(kind).to_string();
    for k in Kind::ALL.into_iter().filter(|&k| k != kind) {
        let n = kinds.iter().filter(|&&x| x == k).count();
        if n > 0 {
            t.push_str(&format!(", {n} {}", name(k)));
        }
    }
    t + if choice == Choice::Auto { " (found automatically)" } else { " (your choice)" }
}

/// New boxes after framing again (another picture format): each takes the Use mark, orientation
/// and adjustments of the old box its centre lies in, if any.
fn carry_over(new: &[FrameBox], old: &[FrameBox]) -> Vec<FrameBox> {
    new.iter()
        .map(|b| {
            let mid = (b.first_line + b.last_line) / 2;
            let mut nb = *b;
            if let Some(o) = old.iter().find(|o| (o.first_line..=o.last_line).contains(&mid)) {
                nb.include = o.include;
                nb.orient = o.orient;
                nb.adjust = o.adjust;
            }
            nb
        })
        .collect()
}

enum Msg {
    Opened(Box<Opened>),
    OpenFailed { epoch: u64, err: String },
    /// Overview tile: `col0` is its first column as drawn (mirrored rolls count from the strip's
    /// end), the image already in display order.
    Tile { epoch: u64, col0: usize, cols: usize, buf: SharedPixelBuffer<Rgb8Pixel> },
    /// `gen` 0: plain rendering; else Kodak's rendering with the roll balance of that generation.
    /// `aepoch`: the frame's adjustment generation the image was made with; `adj` the settings.
    /// `hist`: the tones the tone curve sees (views only).
    Frame { epoch: u64, uid: u64, bepoch: u64, aepoch: u64, adj: Adjust, level: Level, bgen: u64, buf: SharedPixelBuffer<Rgb8Pixel>, hist: Option<Arc<Histogram>> },
    FrameFailed { epoch: u64, err: String },
    /// Dust removal failed for a frame (it is shown as scanned).
    IrFailed { epoch: u64, err: String },
    Balance { epoch: u64, bgen: u64, result: Result<Arc<Bal>, String> },
    ExportProgress { epoch: u64, done: usize, total: usize, text: String },
    ExportDone { epoch: u64, result: Box<ExportResult> },
}

// ---- render pool -------------------------------------------------------------------------

struct Job {
    prio: u8,
    seq: u64,
    epoch: u64,
    uid: u64,
    bepoch: u64,
    level: Level,
    bx: FrameBox,
    orient: Orient,
    ctx: Arc<Ctx>,
    /// Kodak's rendering with this roll balance (generation, balance), else plain.
    kodak: Option<(u64, Arc<Bal>)>,
    /// Remove dust and scratches with the IR plane (`ctx.ir`).
    ir: bool,
    /// The adjustments to apply and the entry's adjustment generation when queued.
    adjust: Adjust,
    aepoch: u64,
}

struct Queue {
    jobs: Mutex<Vec<Job>>,
    cv: Condvar,
    stop: AtomicBool,
}

/// Worker threads with a priority queue; dropping it stops them (they check every 200 ms).
struct Pool {
    q: Arc<Queue>,
}

impl Pool {
    fn start(tx: &SyncSender<Msg>) -> Pool {
        let q = Arc::new(Queue {
            jobs: Mutex::new(Vec::new()),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let n = std::thread::available_parallelism().map_or(2, |n| n.get()).saturating_sub(1).clamp(1, 4);
        for _ in 0..n {
            let (q, tx) = (q.clone(), tx.clone());
            std::thread::spawn(move || worker(&q, &tx));
        }
        Pool { q }
    }

    /// Queues a job; an older job for the same frame and level is replaced, and a new view job
    /// (priority 0) replaces any other view job.
    fn push(&self, j: Job) {
        let Ok(mut v) = self.q.jobs.lock() else { return };
        v.retain(|o| !(o.uid == j.uid && o.level == j.level) && !(j.prio == 0 && o.prio == 0));
        v.push(j);
        self.q.cv.notify_one();
    }

    /// Thumbnails waiting in the queue: those of `first` (frames on screen in the contact sheet)
    /// before the rest, in their order there (the sheet scrolled; nothing is dropped, the film
    /// reel needs every thumbnail too).
    fn prioritise(&self, first: &[u64]) {
        let Ok(mut v) = self.q.jobs.lock() else { return };
        for j in v.iter_mut().filter(|j| j.level == Level::Thumb) {
            match first.iter().position(|&u| u == j.uid) {
                Some(k) => (j.prio, j.seq) = (1, k as u64),
                None => j.prio = 2,
            }
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.q.stop.store(true, Ordering::Relaxed);
        self.q.cv.notify_all();
    }
}

fn worker(q: &Queue, tx: &SyncSender<Msg>) {
    while !q.stop.load(Ordering::Relaxed) {
        let job = {
            let Ok(mut v) = q.jobs.lock() else { return };
            match (0..v.len()).min_by_key(|&i| (v[i].prio, v[i].seq)) {
                Some(i) => v.swap_remove(i),
                None => {
                    let _ = q.cv.wait_timeout(v, Duration::from_millis(200));
                    continue;
                }
            }
        };
        let ctx = &job.ctx;
        let t0 = Instant::now();
        let scale = job.level.scale();
        let bgen = match (&job.kodak, &ctx.kd) {
            (Some((g, _)), Some(_)) => *g,
            _ => 0,
        };
        // The view keeps its image before the adjustments: a slider move re-runs only the
        // adjustments and the output step (docs/design/gui.md §7.8).
        let key = (job.uid, job.bepoch, bgen, scale, job.ir);
        let cached = if job.level == Level::Thumb {
            None
        } else {
            ctx.prepared.lock().ok().and_then(|c| c.as_ref().filter(|(k, _)| *k == key).map(|(_, p)| p.clone()))
        };
        let hit = cached.is_some();
        let prep = match cached {
            Some(p) => Ok(p),
            None => {
                // The frame's cleaned pixels (made once per box geometry, then from the cleaner's cache).
                let patch = match export::ir_patch(&ctx.roll, ctx.ir.as_ref().filter(|_| job.ir), &job.bx) {
                    Ok(p) => p,
                    Err(err) => {
                        eprintln!("[render] {err}");
                        if tx.send(Msg::IrFailed { epoch: job.epoch, err }).is_err() {
                            return;
                        }
                        None
                    }
                };
                let p = match (&job.kodak, &ctx.kd) {
                    (Some((_, bal)), Some(kd)) => kd.prepared(&ctx.roll, &ctx.render, bal, &job.bx, scale, patch.as_deref()).map(Prep::Kodak),
                    _ => ctx
                        .roll
                        .frame_x_raw(&job.bx, &ctx.render, scale, patch.as_deref())
                        .map(|(w, h, x)| Prep::Plain(w, h, x))
                        .map_err(|e| e.to_string()),
                };
                p.map(|p| {
                    let p = Arc::new(p);
                    if job.level != Level::Thumb
                        && let Ok(mut c) = ctx.prepared.lock()
                    {
                        *c = Some((key, p.clone()));
                    }
                    p
                })
            }
        };
        let view = job.level != Level::Thumb;
        let res = prep.map(|p| match (&*p, &ctx.kd) {
            (Prep::Kodak(img), Some(kd)) => {
                let hist = view.then(|| Arc::new(job.adjust.histogram12(&img.data, &kd.adjust_domain())));
                (kd.finish(img.clone(), job.orient, &job.adjust, scale), hist)
            }
            (Prep::Plain(w, h, x), _) => {
                let hist = view.then(|| Arc::new(job.adjust.histogram_display(x, &ctx.render)));
                (roll::x_to_rgb8(&ctx.render, *w, *h, x.clone(), job.orient, &job.adjust, scale), hist)
            }
            (Prep::Kodak(_), None) => unreachable!("Kodak image without Kodak data"),
        });
        if job.level != Level::Thumb {
            eprintln!(
                "[render] {:?} view, {}{}: {:.0} ms",
                job.level,
                if bgen != 0 { "Kodak" } else { "plain" },
                if hit { ", adjustments only" } else { "" },
                t0.elapsed().as_secs_f32() * 1000.0
            );
        }
        let msg = match res {
            Ok((img, hist)) => Msg::Frame {
                epoch: job.epoch,
                uid: job.uid,
                bepoch: job.bepoch,
                aepoch: job.aepoch,
                adj: job.adjust,
                level: job.level,
                bgen,
                buf: SharedPixelBuffer::clone_from_slice(&img.rgb, img.w as u32, img.h as u32),
                hist,
            },
            Err(e) => Msg::FrameFailed { epoch: job.epoch, err: e },
        };
        if tx.send(msg).is_err() {
            return;
        }
    }
}

// ---- opening -----------------------------------------------------------------------------

/// Opens the roll; `reframe`: the user chose another picture format, so the boxes are found
/// again with it (each new box keeps the settings of the old box at its centre, the order goes
/// back to film order) and saved.
fn open_roll(dir: &Path, epoch: u64, tx: &SyncSender<Msg>, done: &AtomicUsize, total: &AtomicUsize, reframe: bool, edits: Option<Edits>) -> Result<(), String> {
    let t0 = Instant::now();
    // The saved choices that change the opening: picture format and even light (the unsaved
    // edits when the roll is opened again with them).
    let saved = match edits {
        Some(e) => Some(e),
        None => roll::read_edits(dir).map_err(|e| e.to_string())?,
    };
    let (format, even_light) = saved.as_ref().map_or((Choice::Auto, true), |e| (e.format, e.even_light));
    let opts = OpenOpts { format, no_flatten: !even_light, ..OpenOpts::default() };
    let roll = Roll::open(dir, &opts).map_err(|e| e.to_string())?;
    total.store(roll.reg_lines, Ordering::Relaxed);
    let a = roll.analyse(Some(done)).map_err(|e| e.to_string())?;
    let formats = format_words(format, a.kind, &a.kinds);
    let found = Edits::from_framing(&a.framing);
    // frames.toml is the original's (full-frame) framing: used only with the automatic format.
    let framed = if format == Choice::Auto { roll::read_frames(dir) } else { None };
    // The UI says only where the boxes come from; the framing comparison goes to the log.
    let auto = match &framed {
        Some(t) => {
            let same = t.len() == found.boxes.len() && t.iter().zip(&found.boxes).all(|(a, b)| a.same_geometry(b));
            eprintln!(
                "[roll] boxes from frames.toml ({} frames; the library's framing gives {})",
                t.len(),
                if same { "the same boxes" } else { "DIFFERENT boxes" }
            );
            t.clone()
        }
        None => found.boxes.clone(),
    };
    // The DX index list (film frame numbers, Kodak's labels); none without DX codes. A roll read
    // backward opens turned 180 degrees from the forward standard (Orient::standard); a saved
    // roll orientation is kept as it is.
    let dx = roll.dx_list();
    let (edits, note) = match saved {
        Some(mut e) if reframe => {
            e.boxes = carry_over(&auto, &e.boxes);
            e.order = Order::Film;
            // Not written: the edits are saved with Save.
            (e, "Frame boxes: found again for the chosen format".to_string())
        }
        Some(e) => (e, "Frame boxes: edited by you".to_string()),
        None => (
            Edits {
                roll_orient: Orient::standard(roll.dirs.backward),
                boxes: auto.clone(),
                ..Edits::default()
            },
            "Frame boxes: found automatically".to_string(),
        ),
    };
    for b in &edits.boxes {
        if b.last_line >= roll.reg_lines || b.last_px >= roll.fmt.pixels {
            eprintln!("[roll] box {}..{} outside the strip ({} lines)", b.first_line, b.last_line, roll.reg_lines);
            return Err("the saved frame edits do not fit this scan (they may belong to another scan)".into());
        }
    }
    let ov = a.overview;
    let (kd, kd_err) = match Kd::new(&roll, &a.render) {
        Some(Ok(k)) => (Some(Arc::new(k)), None),
        Some(Err(e)) => (None, Some(e)),
        None => (None, None),
    };
    // The IR plane (strip-ir.raw and its tables), only read; cleaning makes new images only.
    let (ir, ir_err) = match Cleaner::open(&roll) {
        Ok(c) => (c, None),
        Err(e) => {
            eprintln!("[roll] IR plane: {e}");
            (None, Some(e.to_string()))
        }
    };
    let ctx = Arc::new(Ctx { roll, render: a.render, kd, kd_err, ir, ir_err, dx, prepared: Mutex::new(None) });
    let (cols, rows, bin) = (ov.cols, ov.rows, ov.bin);
    eprintln!("[roll] strip read in {:.1} s", t0.elapsed().as_secs_f32());
    let send = |m: Msg| tx.send(m).map_err(|_| "window closed".to_string());
    send(Msg::Opened(Box::new(Opened {
        epoch,
        ctx: ctx.clone(),
        edits,
        auto,
        cols,
        rows,
        bin,
        note,
        formats,
    })))?;
    // Overview tiles from the binned columns with the roll's display fit, in display order: a
    // roll read backward is drawn mirrored (film order left to right, boxes::Axis), each tile
    // made from the columns counted from the strip's end.
    let mirror = ctx.backward();
    for col0 in (0..cols).step_by(TILE_COLS) {
        let n = TILE_COLS.min(cols - col0);
        let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(n as u32, rows as u32);
        let px = buf.make_mut_slice();
        for c in 0..n {
            let src = if mirror { cols - 1 - (col0 + c) } else { col0 + c };
            for r in 0..rows {
                let i = (src * rows + r) * 3;
                let v = ctx.render.x([ov.x14[i], ov.x14[i + 1], ov.x14[i + 2]]);
                let o = &mut px[r * n + c];
                *o = Rgb8Pixel { r: to8(v[0]), g: to8(v[1]), b: to8(v[2]) };
            }
        }
        send(Msg::Tile { epoch, col0, cols: n, buf })?;
    }
    Ok(())
}

// ---- UI state ----------------------------------------------------------------------------

struct Entry {
    uid: u64,
    epoch: u64,
    /// Bumped by every change of the frame's adjustments (a slider move); unlike `epoch` it does
    /// not throw away a view made with older settings, so the view keeps up while dragging.
    aepoch: u64,
    /// The adjustment generation of the view now shown (a view is replaced only by a newer one).
    shown_aepoch: u64,
    bx: FrameBox,
    /// Plain thumbnail, and Kodak's (with the balance generation it was made with; an older one
    /// is shown until the new one arrives).
    thumb_p: Option<Image>,
    thumb_k: Option<(u64, Image)>,
}

impl Entry {
    fn new(uid: u64, bx: FrameBox) -> Entry {
        Entry { uid, epoch: 0, aepoch: 0, shown_aepoch: 0, bx, thumb_p: None, thumb_k: None }
    }
}

/// A finished screen-size view kept for re-showing (box, orientation, rendering, adjustments).
struct Cached {
    uid: u64,
    bepoch: u64,
    bgen: u64,
    adj: Adjust,
    img: Image,
    hist: Option<Arc<Histogram>>,
}

/// A tone-curve point being dragged: the channel, the curve when the press happened (with the
/// point added if the press added one) and the point's index in it.
struct CurveDrag {
    ch: usize,
    base: Curve,
    idx: usize,
    /// The pointer is off the graph: the point is out (removed when let go there).
    off: bool,
}

struct Drag {
    idx: usize,
    grab: Grab,
    start_line: f64,
    start_px: f64,
    orig: FrameBox,
    changed: bool,
}

struct Loaded {
    dir: PathBuf,
    ctx: Arc<Ctx>,
    pool: Pool,
    entries: Vec<Entry>,
    roll_orient: Orient,
    auto: Vec<FrameBox>,
    cols: usize,
    rows: usize,
    bin: usize,
    note: String,
    selected: Option<usize>,
    view: Option<(u64, Level, Image)>,
    zoom_full: bool,
    drag: Option<Drag>,
    seq: u64,
    /// The user's choice of rendering (Kodak when available).
    kodak_on: bool,
    /// Generation the roll balance should have (bumped by every edit of the set or geometry of
    /// the frames marked Use), the balance in hand, and the bookkeeping to make a new one.
    bal_gen: u64,
    bal: Option<(u64, Arc<Bal>)>,
    bal_due: Option<Instant>,
    bal_busy: bool,
    bal_tried: u64,
    bal_err: Option<String>,
    cache: Vec<Cached>,
    /// The film choice of this roll (saved in edits.toml) and the picker's filter text.
    film: FilmChoice,
    film_query: String,
    /// Dust and scratch removal (IR) chosen for this roll (saved in edits.toml; used only when
    /// the roll has an IR plane).
    ir_on: bool,
    /// The roll's adjustments (frames without their own), the view shown without adjustments
    /// (before/after), the copied settings, and the neutral picker waiting for a click.
    roll_adjust: Adjust,
    before: bool,
    clip: Option<Adjust>,
    picking: bool,
    /// The tones of the frame shown (uid, histogram as the tone curve sees them), the curve
    /// point being dragged, and the curve channel and grading zone the panel shows.
    hist: Option<(u64, Arc<Histogram>)>,
    curve_drag: Option<CurveDrag>,
    curve_ch: usize,
    zone: usize,
    /// Overview tiles as made (strip rows top to bottom, display columns), and whether the
    /// tiles on screen are drawn upside down (they follow `roll_orient`, `Orient::flips_rows`).
    tile_src: Vec<(usize, usize, SharedPixelBuffer<Rgb8Pixel>)>,
    tiles_flipped: bool,
    /// The frame order (saved in edits.toml; docs/design/gui.md §4.8), the picture format chosen
    /// and the even-light step (both saved; a change opens the roll again), and the detected
    /// format in words.
    order: Order,
    format: Choice,
    even_light: bool,
    formats: String,
    /// Contact sheet: the frames marked (uids; the selected one among them, more with Ctrl or
    /// Shift), the Shift range's anchor, and the frames on screen (uids, in sheet order) while
    /// the sheet is shown.
    marked: Vec<u64>,
    anchor: Option<u64>,
    on_screen: Option<Vec<u64>>,
    /// The film frame labels of the boxes as last made.
    labels: RefCell<LabelCache>,
}

impl Loaded {
    /// The frame boxes in the shown order.
    fn boxes(&self) -> Vec<FrameBox> {
        self.entries.iter().map(|e| e.bx).collect()
    }

    /// Kodak's film frame label of every box as it is now ([`film_labels`]).
    fn film_labels(&self) -> Rc<Vec<String>> {
        let spans: Vec<(usize, usize)> = self.entries.iter().map(|e| (e.bx.first_line, e.bx.last_line)).collect();
        let mut c = self.labels.borrow_mut();
        if c.0 != spans || c.1.len() != spans.len() {
            c.1 = Rc::new(film_labels(&self.ctx, &spans));
            c.0 = spans;
        }
        c.1.clone()
    }
}

/// The tile with its rows in reverse order (the overview drawn upside down).
fn flip_rows(buf: &SharedPixelBuffer<Rgb8Pixel>) -> SharedPixelBuffer<Rgb8Pixel> {
    let (w, h) = (buf.width() as usize, buf.height() as usize);
    let mut out = SharedPixelBuffer::<Rgb8Pixel>::new(w as u32, h as u32);
    let src = buf.as_slice();
    for (r, row) in out.make_mut_slice().chunks_exact_mut(w.max(1)).enumerate() {
        let s = (h - 1 - r) * w;
        row.copy_from_slice(&src[s..s + w]);
    }
    out
}

pub struct RollUi {
    win: slint::Weak<AppWindow>,
    tx: SyncSender<Msg>,
    rx: Receiver<Msg>,
    epoch: u64,
    next_uid: u64,
    done: Arc<AtomicUsize>,
    total: Arc<AtomicUsize>,
    opening: Option<Instant>,
    loaded: Option<Loaded>,
    status: String,
    tiles: Rc<VecModel<TileItem>>,
    boxes: Rc<VecModel<BoxItem>>,
    frames: Rc<VecModel<FrameItem>>,
    pending_select: Option<usize>,
    pending_full: bool,
    script: Vec<String>,
    export_cancel: Arc<AtomicBool>,
    exporting: bool,
    /// An export waiting for the answer to "files already exist".
    pending_export: Option<ExportJob>,
    /// Edits not saved yet (Save button, the prompt before leaving the roll).
    dirty: bool,
    /// The action waiting for the unsaved-edits prompt.
    leave: Option<Leave>,
    /// The per-user config folder (recent.toml) and the start view's recent rolls as shown.
    cfg_dir: Option<PathBuf>,
    recent: Rc<RefCell<Vec<crate::recent::Recent>>>,
    /// When the print page preview is drawn again (debounced export-dialog changes).
    preview_due: Option<Instant>,
    /// The panel's list models, set once and updated in place when their content changes (a new
    /// model would rebuild the repeaters showing it and reset an open film list).
    film_items: Rc<VecModel<SharedString>>,
    grade_zones: Rc<VecModel<SharedString>>,
    curve_points: Rc<VecModel<CurvePoint>>,
    curve_lut: Rc<VecModel<i32>>,
    curve_channels: Rc<VecModel<SharedString>>,
}

/// Puts `items` into `m` only when they differ from what it holds.
fn set_if_changed<T: Clone + PartialEq + 'static>(m: &VecModel<T>, items: Vec<T>) {
    use slint::Model;
    if m.row_count() != items.len() || m.iter().zip(&items).any(|(a, b)| a != *b) {
        m.set_vec(items);
    }
}

/// What waits for the unsaved-edits prompt ([`RollUi::ask_leave`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Leave {
    Open(String),
    StartScan,
    ScanMore,
    Close,
}

/// The prompt's buttons.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Answer {
    Save,
    Discard,
    Cancel,
}

/// The orientation in words, relative to the roll's standard one `base` (`Orient::standard`:
/// forward or backward reading): it describes what the user changed, never judges how the film
/// was fed.
fn orient_text(o: Orient, base: Orient) -> String {
    // The user's change u with o = u applied after the standard: try the eight orientations.
    let mut all = Vec::new();
    for m in [false, true] {
        for q in 0..4 {
            all.push(Orient { quarter_turns: q, mirror: m });
        }
    }
    let after = |u: Orient| {
        let mut r = base;
        if u.mirror {
            r = r.mirrored();
        }
        for _ in 0..u.quarter_turns {
            r = r.rotated(true);
        }
        r
    };
    let Some(u) = all.into_iter().find(|&u| after(u) == o) else {
        return "turned".into();
    };
    let mut t = match u.quarter_turns % 4 {
        0 => String::new(),
        1 => "turned right".into(),
        2 => "turned 180\u{b0}".into(),
        _ => "turned left".into(),
    };
    if u.mirror {
        t = if t.is_empty() { "flipped".into() } else { format!("flipped, {t}") };
    }
    if t.is_empty() { "standard orientation".into() } else { t }
}

impl RollUi {
    fn new(win: &AppWindow, cfg_dir: Option<PathBuf>, recent: Rc<RefCell<Vec<crate::recent::Recent>>>) -> RollUi {
        let (tx, rx) = sync_channel(QUEUE);
        let ui = RollUi {
            win: win.as_weak(),
            tx,
            rx,
            epoch: 0,
            next_uid: 1,
            done: Arc::new(AtomicUsize::new(0)),
            total: Arc::new(AtomicUsize::new(0)),
            opening: None,
            loaded: None,
            status: String::new(),
            tiles: Rc::new(VecModel::default()),
            boxes: Rc::new(VecModel::default()),
            frames: Rc::new(VecModel::default()),
            pending_select: None,
            pending_full: false,
            script: Vec::new(),
            export_cancel: Arc::new(AtomicBool::new(false)),
            exporting: false,
            pending_export: None,
            dirty: false,
            leave: None,
            cfg_dir,
            recent,
            preview_due: None,
            film_items: Rc::new(VecModel::default()),
            grade_zones: Rc::new(VecModel::default()),
            curve_points: Rc::new(VecModel::default()),
            curve_lut: Rc::new(VecModel::default()),
            curve_channels: Rc::new(VecModel::default()),
        };
        let g = win.global::<RollState>();
        g.set_tiles(ModelRc::from(ui.tiles.clone()));
        g.set_boxes(ModelRc::from(ui.boxes.clone()));
        g.set_frames(ModelRc::from(ui.frames.clone()));
        g.set_film_items(ModelRc::from(ui.film_items.clone()));
        g.set_grade_zones(ModelRc::from(ui.grade_zones.clone()));
        g.set_curve_points(ModelRc::from(ui.curve_points.clone()));
        g.set_curve_lut(ModelRc::from(ui.curve_lut.clone()));
        g.set_curve_channels(ModelRc::from(ui.curve_channels.clone()));
        ui.publish_flags();
        ui
    }

    /// Starts opening `dir` (replaces the roll on show; the previous roll's threads stop).
    /// `dir`: a packed roll (`.fx35`). Unsaved edits of the roll shown are
    /// dropped: ask first ([`Self::ask_leave`]).
    pub fn open(&mut self, dir: &str) {
        self.dirty = false;
        self.leave = None;
        self.publish_dirty();
        self.open_with(dir, false, None);
    }

    /// The file of the roll shown, if one is open.
    pub fn loaded_dir(&self) -> Option<PathBuf> {
        self.loaded.as_ref().map(|l| l.dir.clone())
    }

    /// Opens `dir`; `reframe`: find the boxes again with the saved picture format (open_roll);
    /// `edits`: the roll's edits in memory instead of its edits.toml (reopen with unsaved edits).
    fn open_with(&mut self, dir: &str, reframe: bool, edits: Option<Edits>) {
        let dir = PathBuf::from(dir.trim());
        self.epoch += 1;
        self.export_cancel.store(true, Ordering::Relaxed);
        self.exporting = false;
        if let Some(w) = self.win.upgrade() {
            let g = w.global::<RollState>();
            g.set_export_busy(false);
            g.set_export_progress(-1.0);
            g.set_export_text("".into());
        }
        self.loaded = None;
        self.tiles.set_vec(vec![]);
        self.boxes.set_vec(vec![]);
        self.frames.set_vec(vec![]);
        self.done.store(0, Ordering::Relaxed);
        self.total.store(0, Ordering::Relaxed);
        self.opening = Some(Instant::now());
        self.status = "Opening the roll...".into();
        if let Some(w) = self.win.upgrade() {
            w.global::<RollState>().set_path(dir.to_string_lossy().as_ref().into());
        }
        let (epoch, tx, done, total) = (self.epoch, self.tx.clone(), self.done.clone(), self.total.clone());
        std::thread::spawn(move || {
            if let Err(err) = open_roll(&dir, epoch, &tx, &done, &total, reframe, edits) {
                let _ = tx.send(Msg::OpenFailed { epoch, err });
            }
        });
        self.publish_flags();
    }

    pub fn select_at_open(&mut self, idx: Option<usize>, full: bool) {
        self.pending_select = idx;
        self.pending_full = full;
    }

    /// Hidden, for development and screenshots: actions run once the roll has opened, separated by
    /// `;` (`select:N` 0-based, `drag:LINE:LINE` press and release at strip lines in the middle of
    /// the overview, `sdrag:U:U` / `sadd:U` the same at positions as drawn, `nudge:dx:dy[:resize]`, `rotate:cw|ccw`, `mirror`, `thisonly`, `remove`,
    /// `add:LINE`, `include:N:0|1`, `reset`, `ir:0|1`, `export:DEST:tiff,jpeg,png,plain,selected`). They go through the same code as the pointer and the
    /// buttons.
    pub fn set_script(&mut self, s: &str) {
        self.script = s.split(';').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).rev().collect();
    }

    /// The `key:` script action: press and release one key (with modifiers) through the window.
    fn script_key(w: &AppWindow, spec: &str) {
        use slint::platform::{Key, WindowEvent};
        let mut mods = Vec::new();
        let mut name = spec;
        loop {
            if let Some(r) = name.strip_prefix("shift+") {
                mods.push(Key::Shift);
                name = r;
            } else if let Some(r) = name.strip_prefix("ctrl+") {
                mods.push(Key::Control);
                name = r;
            } else {
                break;
            }
        }
        let text: slint::SharedString = match name {
            "left" => Key::LeftArrow.into(),
            "right" => Key::RightArrow.into(),
            "home" => Key::Home.into(),
            "end" => Key::End.into(),
            "f1" => Key::F1.into(),
            "escape" => Key::Escape.into(),
            "backslash" => "\\".into(),
            s => s.into(),
        };
        let win = w.window();
        for m in &mods {
            win.dispatch_event(WindowEvent::KeyPressed { text: (*m).into() });
        }
        win.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        win.dispatch_event(WindowEvent::KeyReleased { text });
        for m in mods.iter().rev() {
            win.dispatch_event(WindowEvent::KeyReleased { text: (*m).into() });
        }
    }

    fn run_script(&mut self) {
        let mut keys = 0u64;
        while let Some(cmd) = self.script.pop() {
            let p: Vec<&str> = cmd.split(':').collect();
            let num = |i: usize| p.get(i).and_then(|s| s.parse::<f32>().ok()).unwrap_or(0.0);
            let Some((bin, ax)) = self.loaded.as_ref().map(|l| (l.bin as f32, Self::axis(l))) else { return };
            // Strip line -> overview screen x (where that line is drawn; mirrored rolls too).
            let x = |line: f32| ax.flip(line as f64) as f32 / bin * OV_SCALE;
            match p[0] {
                // waitbal: the rest of the script runs once Kodak's roll balance is in hand.
                "waitbal" => {
                    if self.loaded.as_ref().is_some_and(|l| l.ctx.kd.is_some() && l.bal.is_none()) {
                        self.script.push(cmd);
                        return;
                    }
                }
                // waitview: the rest runs once the selected frame's view with its current
                // settings is on screen (timing a slider drag).
                "waitview" => {
                    let ready = self.loaded.as_ref().is_some_and(|l| {
                        l.selected.is_some_and(|i| {
                            let e = &l.entries[i];
                            l.view.as_ref().is_some_and(|v| v.0 == e.uid && v.1 != Level::Thumb) && e.shown_aepoch == e.aepoch
                        })
                    });
                    if !ready {
                        self.script.push(cmd);
                        return;
                    }
                }
                "select" => self.select(Some(num(1) as usize)),
                // The Save button.
                "save" => {
                    let _ = self.save();
                }
                "drag" => {
                    self.press(x(num(1)), 40.0);
                    self.drag_to(x(num(2)), 40.0);
                    self.release();
                }
                // sdrag:U0:U1: as drag, at overview positions as drawn (strip-line units from
                // the overview's left edge; differs from drag on mirrored rolls).
                "sdrag" => {
                    self.press(num(1) / bin * OV_SCALE, 40.0);
                    self.drag_to(num(2) / bin * OV_SCALE, 40.0);
                    self.release();
                }
                "nudge" => self.nudge(num(1) as i32, num(2) as i32, p.get(3) == Some(&"resize")),
                // key:NAME: a key press and release through the window, as typed (the window's
                // shortcuts): left, right, home, end, f1, escape, backslash, or one character;
                // `shift+` / `ctrl+` prefixes hold that modifier.
                // Sent from the event loop (the handlers borrow this view again), 100 ms apart.
                "key" => {
                    keys += 1;
                    let (w, spec) = (self.win.clone(), p.get(1).copied().unwrap_or("").to_string());
                    slint::Timer::single_shot(Duration::from_millis(100 * keys), move || {
                        if let Some(w) = w.upgrade() {
                            Self::script_key(&w, &spec);
                        }
                    });
                }
                // wheel:X:Y:DY: a mouse wheel at window point (X, Y), DY logical px (down < 0).
                "wheel" => {
                    keys += 1;
                    let n = |i: usize| p.get(i).and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0);
                    let (w, x, y, dy) = (self.win.clone(), n(1), n(2), n(3));
                    slint::Timer::single_shot(Duration::from_millis(100 * keys), move || {
                        if let Some(w) = w.upgrade() {
                            w.window().dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                                position: slint::LogicalPosition::new(x, y),
                                delta_x: 0.0,
                                delta_y: dy,
                            });
                        }
                    });
                }
                "rotate" => self.orient_change(|o| o.rotated(p.get(1) == Some(&"cw"))),
                "mirror" => self.orient_change(|o| o.mirrored()),
                "thisonly" => {
                    if let Some(w) = self.win.upgrade() {
                        w.global::<RollState>().set_this_only(true);
                    }
                }
                "remove" => self.remove(),
                "include" => self.set_include(num(1) as usize, num(2) != 0.0),
                "reset" => self.reset_auto(),
                "ir" => self.set_ir(num(1) != 0.0),
                // Adjustments: adj:KEY:VALUE (released), adjmode:frame|roll, before:0|1,
                // pick:FX:FY (fractions of the shown frame), copy, paste, adjreset.
                "adj" => match CONTROLS.iter().position(|c| Some(&c.key) == p.get(1)) {
                    Some(k) => self.set_adjust(k, num(2), true),
                    None => eprintln!("[roll] unknown adjustment {:?}", p.get(1)),
                },
                // tone:N: B&W toning preset N (adjust::TONES).
                "tone" => self.tone_pick(num(1) as usize),
                "adjmode" => {
                    if let Some(w) = self.win.upgrade() {
                        w.global::<RollState>().set_adj_this_only(p.get(1) != Some(&"roll"));
                    }
                    self.publish_adjust();
                }
                "before" => self.set_before(num(1) != 0.0),
                "kodak" => self.set_kodak(num(1) != 0.0),
                "pick" => self.pick_neutral(num(1), num(2)),
                "copy" => self.adjust_copy(),
                "paste" => self.adjust_paste(),
                "adjreset" => self.adjust_reset_all(),
                // Tone curve and grading (§7.9): curvech:N (0 RGB, 1-3 R/G/B), curve:N:x/y,x/y,..
                // (set, released), cpress:FX:FY / cdrag:FX:FY / crelease / cdouble:FX:FY (the
                // graph's pointer, fractions with y up), creset, zone:N.
                "curvech" => self.curve_select(num(1) as usize),
                "curve" => match Curve::from_word(p.get(2).copied().unwrap_or("")) {
                    Ok(c) => {
                        let ch = (num(1) as usize).min(3);
                        self.adjust_change(move |a| a.curves[ch] = c, true);
                    }
                    Err(e) => eprintln!("[roll] curve: {e}"),
                },
                "cpress" => self.curve_press(num(1), num(2)),
                "cdrag" => self.curve_drag(num(1), num(2)),
                "crelease" => self.curve_release(),
                "cdouble" => self.curve_double(num(1), num(2)),
                "creset" => self.curve_reset(),
                "zone" => self.grade_select(num(1) as usize),
                // film:scan | film:unknown | film:P-G | film:filter=TEXT (types in the picker's filter)
                "film" => match p.get(1).copied().unwrap_or("") {
                    "scan" => self.set_film(FilmChoice::FromScan),
                    "unknown" => self.set_film(FilmChoice::Unknown),
                    "other" => self.set_film(FilmChoice::Other),
                    "open" => {
                        if let Some(w) = self.win.upgrade() {
                            w.global::<RollState>().set_film_popup(true);
                        }
                    }
                    s => match s.strip_prefix("filter=") {
                        Some(q) => self.film_filter(q),
                        None => match s.split_once('-').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?))) {
                            Some((a, b)) => self.set_film(FilmChoice::Code(a, b)),
                            None => eprintln!("[roll] bad film action {s:?}"),
                        },
                    },
                },
                // print:LAYOUT:PAPER[:CAPTION]: the export dialog's PRINT on, layout 0-2, a
                // paper id (screenshots of the print panel).
                "print" => {
                    if let Some(w) = self.win.upgrade() {
                        let g = w.global::<RollState>();
                        g.set_export_print(true);
                        g.set_print_layout(num(1) as i32);
                        if let Some(p) = p.get(2).and_then(|id| repak_lab::print::paper(id)) {
                            g.set_print_paper(p.id.into());
                            g.set_print_bleed(p.bleed_mm as f32);
                        }
                        if let Some(c) = p.get(3) {
                            g.set_print_caption((*c).into());
                            g.set_print_border(6.0);
                        }
                    }
                    self.export_preview();
                }
                // exportsel:0|1: the export dialog's Frames choice, Used or Selected.
                "exportsel" => {
                    if let Some(w) = self.win.upgrade() {
                        w.global::<RollState>().set_export_selected(num(1) as i32 == 1);
                    }
                    self.export_preview();
                }
                "export" => {
                    // export:DEST:tiff,jpeg,png,plain,selected (DEST without a colon)
                    if let Some(w) = self.win.upgrade() {
                        let g = w.global::<RollState>();
                        let has = |k: &str| p.get(2).is_some_and(|s| s.split(',').any(|x| x == k));
                        g.set_export_dest(p.get(1).copied().unwrap_or("").into());
                        g.set_export_tiff(has("tiff"));
                        g.set_export_jpeg(has("jpeg"));
                        g.set_export_png(has("png"));
                        g.set_export_plain8(has("plain"));
                        g.set_export_selected(has("selected"));
                    }
                    self.start_export();
                }
                // Contact sheet: view:sheet|frame, size:0-2, click:I[:ctrl][:shift], all,
                // open:I, use:0|1 (marked frames), move:BEFORE (marked frames), reverse,
                // resetorder, format:auto|full|half|xpan, evenlight:0|1.
                "view" => {
                    if let Some(w) = self.win.upgrade() {
                        w.global::<RollState>().set_view_mode(i32::from(p.get(1) == Some(&"sheet")));
                    }
                }
                // zoom:<0..1>, the frame view's zoom slider (0 fit, 1 = 200 %).
                "zoom" => {
                    if let Some(w) = self.win.upgrade() {
                        w.global::<RollState>().set_zoom_pos(num(1));
                    }
                }
                "size" => {
                    if let Some(w) = self.win.upgrade() {
                        // size:0..2 (small, medium, large) or a cell width in px.
                        let n = num(1);
                        let px = match n as i32 {
                            0 => 136.0,
                            1 => 204.0,
                            2 => 300.0,
                            _ => n,
                        };
                        w.global::<RollState>().set_sheet_cell(px);
                    }
                }
                "click" => self.sheet_click(num(1) as usize, p.contains(&"ctrl"), p.contains(&"shift")),
                "all" => self.sheet_all(),
                "open" => self.sheet_open(num(1) as usize),
                "use" => self.sheet_use(num(1) != 0.0),
                "move" => self.sheet_move(num(1) as usize),
                "reverse" => self.reverse_order(),
                "resetorder" => self.reset_order(),
                "format" => {
                    let k = ["auto", "full", "half", "xpan"].iter().position(|w| Some(w) == p.get(1)).unwrap_or(0);
                    self.set_format(k);
                    // The roll opens again; the rest of the script runs once it has.
                    if self.loaded.is_none() {
                        return;
                    }
                }
                "evenlight" => {
                    self.set_even_light(num(1) != 0.0);
                    if self.loaded.is_none() {
                        return;
                    }
                }
                other => eprintln!("[roll] unknown script action {other:?}"),
            }
        }
    }

    /// A B&W roll (B&W or B&W C41): grey rendering, the B&W adjustment panel.
    fn is_bw(l: &Loaded) -> bool {
        l.ctx.render.path == ColourPath::Grey
    }

    /// The status line and the opening progress only (the roll timer while a roll opens).
    fn publish_progress(&self) {
        if let Some(win) = self.win.upgrade() {
            Self::progress_to(&win.global::<RollState>(), self);
        }
    }

    fn progress_to(g: &RollState<'_>, ui: &RollUi) {
        g.set_status(ui.status.clone().into());
        let progress = match ui.opening {
            Some(_) => {
                let t = ui.total.load(Ordering::Relaxed).max(1);
                (ui.done.load(Ordering::Relaxed) as f32 / t as f32).min(1.0)
            }
            None => -1.0,
        };
        g.set_progress(progress);
    }

    fn publish_flags(&self) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        let l = self.loaded.as_ref();
        g.set_has_roll(l.is_some());
        g.set_has_selection(l.is_some_and(|l| l.selected.is_some()));
        g.set_kodak_available(l.is_some_and(|l| l.ctx.kd.is_some()));
        g.set_is_bw(l.is_some_and(Self::is_bw));
        g.set_kodak_on(l.is_some_and(Self::want_kodak));
        g.set_kodak_note(l.map_or_else(String::new, Self::kodak_note).into());
        g.set_ir_available(l.is_some_and(|l| l.ctx.ir.is_some()));
        g.set_ir_on(l.is_some_and(|l| l.ir_on));
        g.set_ir_note(
            match l {
                Some(l) if l.ctx.ir.is_some() => {
                    if l.ir_on {
                        "Dust and scratches seen in the infrared scan are filled in, on screen and in exported files. The scan files are not changed."
                    } else {
                        "Off: frames are shown and exported as scanned."
                    }
                }
                Some(l) if l.ctx.ir_err.is_some() => "This roll has an infrared scan, but it cannot be read, so dust removal is not available.",
                _ => "",
            }
            .into(),
        );
        let (text, items, cur, note) = l.map_or_else(Default::default, Self::film_view);
        g.set_film_text(text.into());
        set_if_changed(&self.film_items, items.into_iter().map(SharedString::from).collect());
        g.set_film_current(cur);
        g.set_film_note(note.into());
        Self::progress_to(&g, self);
        if let Some(l) = l {
            let (w, h) = (l.cols as f32 * OV_SCALE, l.rows as f32 * OV_SCALE);
            g.set_ov_width(w);
            g.set_ov_height(h);
            let n = l.entries.len();
            // The panel's head: when the roll was scanned, then its facts in mono capitals.
            g.set_roll_title(crate::recent::date_label(&l.dir).into());
            let film = l.ctx.kd.as_ref().and_then(|k| k.film_meta(l.film)).map(|(f, iso)| format!("{f} \u{b7} ISO {iso}\n"));
            g.set_roll_facts(
                format!(
                    "{}{} \u{b7} {n} FRAME{} \u{b7} {} USED",
                    film.unwrap_or_default(),
                    l.ctx.roll.mode.res.name(),
                    if n == 1 { "" } else { "S" },
                    l.entries.iter().filter(|e| e.bx.include).count(),
                )
                .to_uppercase()
                .into(),
            );
            g.set_info(
                format!("Format: {}\n{}\nRoll: {}", l.formats, l.note, orient_text(l.roll_orient, l.ctx.standard()))
                    .trim()
                    .replace("\n\n", "\n")
                    .into(),
            );
            g.set_format_current(match l.format {
                Choice::Auto => 0,
                Choice::Force(Kind::Full) => 1,
                Choice::Force(Kind::Half) => 2,
                Choice::Force(Kind::XPan) => 3,
            });
            g.set_even_light(l.even_light);
            g.set_even_light_note(
                match (&l.ctx.roll.flat, l.even_light) {
                    (_, false) => "Off: plain colour shows the scan's own light correction.",
                    (Some(_), true) => "Plain colour: the light falloff towards the film edges is evened out.",
                    (None, true) => "Nothing to even out on this roll (not colour negative, or too little clear film between frames).",
                }
                .into(),
            );
            g.set_order_mode(match l.order {
                Order::Film => 0,
                Order::Reversed => 1,
                Order::Manual => 2,
                Order::Scanned => 3,
            });
            g.set_marked_count(l.marked.len() as i32);
            g.set_used_count(l.entries.iter().filter(|e| e.bx.include).count() as i32);
            g.set_selected_index(l.selected.map_or(-1, |i| i as i32));
        } else {
            g.set_info("".into());
            g.set_marked_count(0);
            g.set_used_count(0);
        }
    }

    fn box_item(l: &Loaded, i: usize) -> BoxItem {
        let e = &l.entries[i];
        let s = OV_SCALE / l.bin as f32;
        let ax = Self::axis(l);
        let (x, w) = ax.span(&e.bx);
        let (y, h) = ax.span_px(&e.bx);
        BoxItem {
            x: x as f32 * s,
            y: y as f32 * s,
            w: w as f32 * s,
            h: h as f32 * s,
            selected: l.selected == Some(i),
            include: e.bx.include,
            label: format!("{}{}", i + 1, if e.bx.origin == Origin::User { "+" } else { "" }).into(),
        }
    }

    /// Kodak's film frame label of box `i`, if the scan read DX codes.
    fn film_of(l: &Loaded, i: usize) -> Option<String> {
        l.ctx.dx.as_ref()?;
        l.film_labels().get(i).cloned()
    }

    /// The film labels for the frame rows, when the scan read DX codes.
    fn row_films(l: &Loaded) -> Option<Rc<Vec<String>>> {
        l.ctx.dx.as_ref().map(|_| l.film_labels())
    }

    fn frame_item(l: &Loaded, i: usize, film: Option<&String>) -> FrameItem {
        let e = &l.entries[i];
        let thumb = match (Self::want_kodak(l), &e.thumb_k) {
            (true, Some((_, k))) => Some(k.clone()),
            _ => e.thumb_p.clone(),
        };
        // DX_ERROR (a frame the DX list gives no number) counts as no film number in the sheet.
        let film = film.filter(|f| f.as_str() != repak_lab::dxframes::NO_DX);
        // The contact sheet's label: the film frame number, else the place in the shown order
        // (the NN of its file name frame_NN).
        let sheet = match film {
            Some(f) => f.clone(),
            None => format!("#{}", i + 1),
        };
        FrameItem {
            has_thumb: thumb.is_some(),
            thumb: thumb.unwrap_or_default(),
            selected: l.selected == Some(i),
            include: e.bx.include,
            marked: l.marked.contains(&e.uid),
            film: sheet.into(),
            own: e.bx.adjust.is_some() || e.bx.orient.is_some(),
        }
    }

    /// Box and frame-list rows (in place when the count is unchanged, so no element a click is
    /// running in gets replaced).
    fn refresh_rows(&self) {
        let Some(l) = &self.loaded else { return };
        let n = l.entries.len();
        let bi: Vec<BoxItem> = (0..n).map(|i| Self::box_item(l, i)).collect();
        let films = Self::row_films(l);
        let fi: Vec<FrameItem> = (0..n).map(|i| Self::frame_item(l, i, films.as_ref().and_then(|f| f.get(i)))).collect();
        use slint::Model;
        if self.boxes.row_count() == n {
            for (i, b) in bi.into_iter().enumerate() {
                self.boxes.set_row_data(i, b);
            }
        } else {
            self.boxes.set_vec(bi);
        }
        if self.frames.row_count() == n {
            for (i, f) in fi.into_iter().enumerate() {
                self.frames.set_row_data(i, f);
            }
        } else {
            self.frames.set_vec(fi);
        }
    }

    /// Frame-list row `i` only (a new thumbnail), else all rows when the count changed.
    fn refresh_row(&self, i: usize) {
        let Some(l) = &self.loaded else { return };
        use slint::Model;
        if self.frames.row_count() != l.entries.len() || i >= l.entries.len() {
            return self.refresh_rows();
        }
        let films = Self::row_films(l);
        self.frames.set_row_data(i, Self::frame_item(l, i, films.as_ref().and_then(|f| f.get(i))));
    }

    fn refresh_all(&self) {
        self.refresh_rows();
        self.publish_flags();
    }

    /// The orientation entry `i` is shown and exported with: its own, else the roll's (turned
    /// 180 degrees on a cut strip read against the roll's direction).
    fn orient_of(l: &Loaded, i: usize) -> Orient {
        let b = &l.entries[i].bx;
        b.orient.unwrap_or_else(|| l.ctx.roll.dirs.default_orient(b, l.roll_orient))
    }

    /// Kodak's rendering is chosen and possible for this roll.
    fn want_kodak(l: &Loaded) -> bool {
        l.kodak_on && l.ctx.kd.is_some()
    }

    /// The roll balance, if frame `i` is part of it (frames not marked Use are not).
    fn balance_for(l: &Loaded, i: usize) -> Option<(u64, Arc<Bal>)> {
        let (g, b) = l.bal.as_ref()?;
        b.index_of(&l.entries[i].bx).map(|_| (*g, b.clone()))
    }

    /// One line for the Rendering section.
    fn kodak_note(l: &Loaded) -> String {
        if l.ctx.kd.is_none() {
            return match &l.ctx.kd_err {
                Some(e) => format!("Kodak colour is not available: {e}"),
                None => "Kodak colour is made for colour negative film only; this roll is shown plain.".into(),
            };
        }
        if let Some(e) = &l.bal_err {
            return format!("Kodak colour failed, showing plain: {e}");
        }
        match &l.bal {
            None if l.entries.iter().any(|e| e.bx.include) => "Preparing Kodak colour for the roll...".into(),
            None => "Mark at least one frame Use for Kodak colour.".into(),
            Some((g, _)) if *g < l.bal_gen => "Updating Kodak colour for the roll...".into(),
            Some(_) => "Kodak colour is balanced over the frames marked Use.".into(),
        }
    }

    /// The adjustments frame `i` is shown and exported with.
    fn adjust_of(l: &Loaded, i: usize) -> Adjust {
        l.entries[i].bx.adjust.unwrap_or(l.roll_adjust)
    }

    /// What a render of frame `i` at `level` applies: the frame's adjustments, none for the view
    /// while "before" is on (thumbnails always show the adjusted frame).
    fn shown_adjust(l: &Loaded, i: usize, level: Level) -> Adjust {
        if l.before && level != Level::Thumb { Adjust::NONE } else { Self::adjust_of(l, i) }
    }

    fn queue(l: &mut Loaded, epoch: u64, i: usize, level: Level) {
        l.seq += 1;
        let kodak = if Self::want_kodak(l) { Self::balance_for(l, i) } else { None };
        let adjust = Self::shown_adjust(l, i, level);
        let e = &l.entries[i];
        // Thumbnails: those on screen in the contact sheet first (in sheet order), then the rest.
        let (prio, seq) = match (level, &l.on_screen) {
            (Level::Thumb, Some(v)) => v.iter().position(|&u| u == e.uid).map_or((2, i as u64), |k| (1, k as u64)),
            (Level::Thumb, None) => (1, i as u64),
            _ => (0, l.seq),
        };
        l.pool.push(Job {
            adjust,
            aepoch: e.aepoch,
            kodak,
            prio,
            seq,
            epoch,
            uid: e.uid,
            bepoch: e.epoch,
            level,
            bx: e.bx,
            orient: Self::orient_of(l, i),
            ctx: l.ctx.clone(),
            ir: Self::want_ir(l),
        });
    }

    /// Dust removal is chosen and possible for this roll.
    fn want_ir(l: &Loaded) -> bool {
        l.ir_on && l.ctx.ir.is_some()
    }

    /// Dust removal turned on or off: saved with the roll, every frame made again (the cleaned
    /// pixels stay cached per frame, so turning it back on is quick).
    pub fn set_ir(&mut self, on: bool) {
        let Some(l) = self.loaded.as_mut() else { return };
        if l.ir_on == on {
            return;
        }
        l.ir_on = on;
        l.view = None;
        let all: Vec<usize> = (0..l.entries.len()).collect();
        self.mark_dirty();
        self.touched(&all);
        self.refresh_all();
    }

    fn queue_view(&mut self) {
        let epoch = self.epoch;
        let Some(l) = self.loaded.as_mut() else { return };
        if let Some(i) = l.selected {
            let level = if l.zoom_full { Level::Full } else { Level::Screen };
            // A screen-size view already made for this box, orientation and balance is shown at once.
            if level == Level::Screen {
                let bgen = if Self::want_kodak(l) { Self::balance_for(l, i).map_or(0, |b| b.0) } else { 0 };
                let adj = Self::shown_adjust(l, i, level);
                let e = &l.entries[i];
                if let Some(c) = l.cache.iter().find(|c| c.uid == e.uid && c.bepoch == e.epoch && c.bgen == bgen && c.adj == adj) {
                    let (img, hist) = (c.img.clone(), c.hist.clone());
                    l.entries[i].shown_aepoch = l.entries[i].aepoch;
                    self.show_view(i, level, bgen, adj, img, hist);
                    return;
                }
            }
            Self::queue(l, epoch, i, level);
        }
    }

    /// Shows a finished view of frame `i` in the main frame.
    fn show_view(&mut self, i: usize, level: Level, bgen: u64, adj: Adjust, img: Image, hist: Option<Arc<Histogram>>) {
        let Some(l) = self.loaded.as_mut() else { return };
        let e = &l.entries[i];
        let (uid, bepoch) = (e.uid, e.epoch);
        if let Some(h) = &hist {
            l.hist = Some((uid, h.clone()));
        }
        if level == Level::Screen {
            l.cache.retain(|c| !(c.uid == uid && c.bepoch == bepoch && c.bgen == bgen && c.adj == adj));
            l.cache.push(Cached { uid, bepoch, bgen, adj, img: img.clone(), hist: hist.clone() });
            if l.cache.len() > 6 {
                l.cache.remove(0);
            }
        }
        // Full-size pixel dimensions as the frame is shown (after rotation).
        let size = img.size();
        let k = level.scale() as u32;
        let how = if bgen != 0 {
            "Kodak colour"
        } else if Self::want_kodak(l) && l.entries[i].bx.include && l.bal_err.is_none() {
            "plain for now, Kodak colour in progress"
        } else {
            "plain colour"
        };
        let note = format!(
            "Frame {} of {}{}  \u{b7}  {} x {} pixels  \u{b7}  {}  \u{b7}  {how}{}",
            i + 1,
            l.entries.len(),
            Self::film_of(l, i).map(|f| format!(" (film {f})")).unwrap_or_default(),
            size.width * k,
            size.height * k,
            orient_text(Self::orient_of(l, i), l.ctx.roll.dirs.default_orient(&l.entries[i].bx, l.ctx.standard())),
            if Self::want_ir(l) { ", dust removed (IR)" } else { "" }
        ) + if l.before && level != Level::Thumb && !Self::adjust_of(l, i).is_none() {
            "  \u{b7}  before adjustments"
        } else if !adj.is_none() {
            "  \u{b7}  adjusted"
        } else {
            ""
        };
        l.view = Some((uid, level, img.clone()));
        if let Some(win) = self.win.upgrade() {
            let g = win.global::<RollState>();
            g.set_view_image(img);
            // Full-resolution pixels per image pixel, so the zoom shows true percentages.
            g.set_view_scale(k as f32);
            g.set_view_ready(true);
            g.set_view_note(note.into());
        }
        if hist.is_some() {
            self.publish_curve();
        }
    }

    /// A box or its orientation changed: new epoch, new thumbnail, new view.
    fn touched(&mut self, idx: &[usize]) {
        let epoch = self.epoch;
        if let Some(l) = self.loaded.as_mut() {
            for &i in idx {
                l.entries[i].epoch += 1;
                l.entries[i].thumb_p = None;
                l.entries[i].thumb_k = None;
                Self::queue(l, epoch, i, Level::Thumb);
            }
        }
        self.queue_view();
    }

    /// The frames marked Use, or their geometry, changed: the roll balance is made again after a
    /// quiet moment (only the changed frames' statistics are recomputed).
    fn geometry_changed(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        if l.ctx.kd.is_none() {
            return;
        }
        l.bal_gen += 1;
        l.bal_err = None;
        l.bal_due = Some(Instant::now() + BALANCE_DEBOUNCE);
    }

    /// Timer tick: starts the balance thread when due.
    fn poll_balance(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        let Some(kd) = l.ctx.kd.clone() else { return };
        if l.bal_busy || l.bal_due.is_none_or(|t| Instant::now() < t) {
            return;
        }
        l.bal_due = None;
        if l.bal_gen <= l.bal_tried {
            return;
        }
        let boxes: Vec<FrameBox> = l.entries.iter().filter(|e| e.bx.include).map(|e| e.bx).collect();
        l.bal_tried = l.bal_gen;
        if boxes.is_empty() {
            l.bal = None;
            // The Rendering note changes ("Mark at least one frame Use").
            self.publish_flags();
            return;
        }
        l.bal_busy = true;
        let dx = kd.resolve(l.film).0;
        let (ctx, tx, epoch, bgen) = (l.ctx.clone(), self.tx.clone(), self.epoch, l.bal_gen);
        std::thread::spawn(move || {
            let t0 = Instant::now();
            let result = kd.balance(&ctx.roll, &ctx.render, &boxes, dx).map(Arc::new);
            eprintln!("[roll] Kodak roll balance over {} frames in {:.1} s", boxes.len(), t0.elapsed().as_secs_f32());
            let _ = tx.send(Msg::Balance { epoch, bgen, result });
        });
    }

    /// Everything on screen is made again in the current rendering (thumbnails missing in it, and
    /// the view first).
    fn requeue_all(&mut self) {
        let epoch = self.epoch;
        if let Some(l) = self.loaded.as_mut() {
            for i in 0..l.entries.len() {
                let have = if Self::want_kodak(l) && Self::balance_for(l, i).is_some() {
                    l.entries[i].thumb_k.as_ref().is_some_and(|k| Some(k.0) == l.bal.as_ref().map(|b| b.0))
                } else {
                    l.entries[i].thumb_p.is_some()
                };
                if !have {
                    Self::queue(l, epoch, i, Level::Thumb);
                }
            }
        }
        self.queue_view();
        self.refresh_all();
    }

    pub fn set_kodak(&mut self, on: bool) {
        if let Some(l) = self.loaded.as_mut() {
            l.kodak_on = on;
            l.view = None;
        }
        self.requeue_all();
    }

    /// What the picker shows: button text, listed rows (Read from scan, Unknown, Other, then the
    /// films matching the filter), the chosen row (-1 none) and the note under it.
    fn film_view(l: &Loaded) -> (String, Vec<String>, i32, String) {
        let Some(kd) = &l.ctx.kd else { return Default::default() };
        let name = |p: u8, g: u8| crate::films::describe(kd.table, p, g).unwrap_or_else(|| format!("code {p}-{g}"));
        let scan = match kd.scan_code() {
            Some((p, g)) => format!("Read from scan: {}", name(p as u8, g as u8)),
            None => "Read from scan (none found)".to_string(),
        };
        let unknown = "Unknown (no film code)".to_string();
        let other = "Other colour negative film".to_string();
        let mut items = vec![scan.clone(), unknown.clone(), other.clone()];
        // Rows 0-2 are fixed; the films matching the filter follow.
        let shown = crate::films::filter(kd.films, &l.film_query);
        items.extend(shown.iter().map(|&i| kd.films[i].title.clone()));
        let (text, cur) = match l.film {
            FilmChoice::FromScan => (scan, 0),
            FilmChoice::Unknown => (unknown, 1),
            FilmChoice::Other => (other, 2),
            FilmChoice::Code(p, g) => {
                let row = shown.iter().position(|&i| (kd.films[i].product, kd.films[i].generation) == (p, g));
                (name(p, g), row.map_or(-1, |r| r as i32 + 3))
            }
        };
        let has_code = match l.film {
            FilmChoice::FromScan => kd.scan_code().is_some(),
            FilmChoice::Unknown => false,
            FilmChoice::Other | FilmChoice::Code(..) => true,
        };
        let note = if has_code {
            match l.film {
                FilmChoice::Code(..) | FilmChoice::Other => "Kodak's roll correction runs its film step for the film you chose.",
                _ => "Kodak's roll correction uses the film code the scan read.",
            }
        } else {
            "Without a film code Kodak's roll correction skips its film step, which leaves strong colour casts. Choose the film to restore it."
        };
        (text, items, cur, note.to_string())
    }

    /// The picker's filter text changed: list the matching films.
    fn film_filter(&mut self, q: &str) {
        if let Some(l) = self.loaded.as_mut() {
            l.film_query = q.to_string();
        }
        if let Some(win) = self.win.upgrade() {
            win.global::<RollState>().set_film_query(q.into());
        }
        self.publish_flags();
    }

    /// Row `i` of the picker's list was chosen.
    fn film_pick(&mut self, i: usize) {
        let Some(l) = self.loaded.as_ref() else { return };
        let Some(kd) = &l.ctx.kd else { return };
        let choice = match i {
            0 => FilmChoice::FromScan,
            1 => FilmChoice::Unknown,
            2 => FilmChoice::Other,
            n => {
                let shown = crate::films::filter(kd.films, &l.film_query);
                match shown.get(n - 3) {
                    Some(&k) => FilmChoice::Code(kd.films[k].product, kd.films[k].generation),
                    None => return,
                }
            }
        };
        self.set_film(choice);
    }

    /// The film choice changes: saved with the roll's edits, the roll balance is made again.
    fn set_film(&mut self, choice: FilmChoice) {
        let Some(l) = self.loaded.as_mut() else { return };
        l.film_query.clear();
        if let Some(win) = self.win.upgrade() {
            win.global::<RollState>().set_film_query("".into());
        }
        if l.film != choice {
            l.film = choice;
            self.mark_dirty();
            self.geometry_changed();
            if let Some(l) = self.loaded.as_mut() {
                l.bal_due = Some(Instant::now());
            }
        }
        self.publish_flags();
    }

    /// The roll's edits as they stand (what Save writes to edits.toml).
    fn current_edits(&self) -> Option<Edits> {
        let l = self.loaded.as_ref()?;
        Some(Edits {
            roll_orient: l.roll_orient,
            boxes: l.boxes(),
            film: l.film,
            ir_clean: l.ir_on,
            roll_adjust: l.roll_adjust,
            order: l.order,
            format: l.format,
            even_light: l.even_light,
        })
    }

    /// An edit was made: kept in memory until Save (docs/design/session.md §11.13). Every edit
    /// goes through here, so an undo history can hook in at this one place later.
    fn mark_dirty(&mut self) {
        if self.loaded.is_none() {
            return;
        }
        self.dirty = true;
        self.publish_dirty();
    }

    fn publish_dirty(&self) {
        if let Some(w) = self.win.upgrade() {
            w.global::<RollState>().set_dirty(self.dirty);
        }
    }

    /// Unsaved edits on the roll shown.
    pub fn is_dirty(&self) -> bool {
        self.dirty && self.loaded.is_some()
    }

    /// Save: writes edits.toml into the packed roll (an append-update of the archive).
    pub fn save(&mut self) -> Result<(), String> {
        let Some(e) = self.current_edits() else { return Ok(()) };
        let dir = self.loaded.as_ref().map(|l| l.dir.clone()).unwrap_or_default();
        let r = roll::write_edits(&dir, &e).map_err(|err| err.to_string());
        self.status = match &r {
            Ok(()) => "Changes saved.".into(),
            Err(err) => format!("Changes not saved: {err}"),
        };
        if r.is_ok() {
            self.dirty = false;
            self.publish_dirty();
        }
        r
    }

    /// The unsaved edits are dropped (the caller leaves the roll).
    pub fn discard(&mut self) {
        self.dirty = false;
        self.publish_dirty();
    }

    /// Before leaving the roll: `true` = go ahead now; `false` = there are unsaved edits, the
    /// Save / Discard / Cancel prompt is shown and `leave` waits for the answer
    /// ([`Self::take_leave`]).
    pub fn ask_leave(&mut self, leave: Leave) -> bool {
        if !self.is_dirty() {
            return true;
        }
        let what = match &leave {
            Leave::Open(_) => "Open another roll",
            Leave::StartScan => "Start a new scan (it opens when it ends)",
            Leave::ScanMore => "Scan more strips into this roll",
            Leave::Close => "Close the window",
        };
        self.leave = Some(leave);
        if let Some(w) = self.win.upgrade() {
            w.global::<RollState>()
                .set_leave_prompt(format!("This roll has changes that are not saved (frames, adjustments, order, orientation or film).\n\n{what}: save the changes first?").into());
        }
        false
    }

    /// The answer to the prompt: the action to carry out (`None` after Cancel or a failed Save).
    pub fn take_leave(&mut self, answer: Answer) -> Option<Leave> {
        if let Some(w) = self.win.upgrade() {
            w.global::<RollState>().set_leave_prompt("".into());
        }
        let leave = self.leave.take()?;
        match answer {
            Answer::Save => self.save().ok().map(|()| leave),
            Answer::Discard => {
                self.discard();
                Some(leave)
            }
            Answer::Cancel => None,
        }
    }

    /// Film order, keeping the selection on the same box.
    fn resort(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        Self::film_sort(l);
    }

    /// Entries in the roll's order (`Order::apply`): film order is along the strip, reversed when
    /// the roll was read backward (DX numbers falling along the strip), and on a cut strip read
    /// against the roll the other way round (`Roll::dirs`); Reversed the opposite;
    /// Manual keeps the entries as the user arranged them. Presentation only: each entry keeps its
    /// own box and edits; the selection stays on the same box.
    fn film_sort(l: &mut Loaded) {
        let sel = l.selected.map(|i| l.entries[i].uid);
        let idx = l.order.apply(&l.boxes(), &l.ctx.roll.dirs);
        let mut old: Vec<Option<Entry>> = std::mem::take(&mut l.entries).into_iter().map(Some).collect();
        l.entries = idx.into_iter().filter_map(|i| old[i].take()).collect();
        l.selected = sel.and_then(|u| l.entries.iter().position(|e| e.uid == u));
    }

    /// Frame label of every entry (display order): the DX label, else NN with NN the place in the
    /// shown order (`roll::frame_labels`, gui.md §4.8).
    fn stems(l: &Loaded) -> Vec<String> {
        roll::frame_labels(l.ctx.dx.as_deref(), &l.boxes())
    }

    fn select(&mut self, i: Option<usize>) {
        self.select_marking(i, None);
    }

    /// Selects `i` and marks `marking` (the contact sheet's Ctrl/Shift: the frames marked and
    /// the Shift anchor); `None`: a plain selection marks only this frame.
    fn select_marking(&mut self, i: Option<usize>, marking: Option<(Vec<u64>, Option<u64>)>) {
        if let Some(l) = self.loaded.as_mut() {
            let i = i.filter(|&i| i < l.entries.len());
            if l.selected != i {
                l.selected = i;
                l.view = None;
                l.picking = false;
            }
            (l.marked, l.anchor) = marking.unwrap_or_else(|| {
                let m: Vec<u64> = i.map(|i| l.entries[i].uid).into_iter().collect();
                let a = m.first().copied();
                (m, a)
            });
        }
        self.queue_view();
        self.refresh_all();
        self.publish_adjust();
        if self.loaded.as_ref().is_some_and(|l| l.selected.is_none())
            && let Some(win) = self.win.upgrade()
        {
            win.global::<RollState>().set_view_ready(false);
        }
    }

    pub fn set_zoom(&mut self, full: bool) {
        if let Some(l) = self.loaded.as_mut() {
            l.zoom_full = full;
            l.view = None;
        }
        self.queue_view();
        self.publish_flags();
    }

    // ---- pointer and keys ----

    fn limits(l: &Loaded) -> Limits {
        Limits {
            lines: l.ctx.roll.reg_lines,
            px: l.ctx.roll.fmt.pixels,
        }
    }

    /// The overview's geometry: mirrored when the roll was read backward, so the strip runs in
    /// film order like the frame list; upside down when the roll orientation flips the rows, so
    /// its frames stand as in the frame view (docs/design/gui.md §4.7).
    fn axis(l: &Loaded) -> boxes::Axis {
        boxes::Axis {
            len: l.cols * l.bin,
            mirror: l.ctx.backward(),
            px_len: l.rows * l.bin,
            yflip: l.roll_orient.flips_rows(),
        }
    }

    /// Overview screen position -> strip line and pixel.
    fn to_strip(l: &Loaded, x: f32, y: f32) -> (f64, f64) {
        let k = l.bin as f64 / OV_SCALE as f64;
        let ax = Self::axis(l);
        (ax.flip(x as f64 * k), ax.flip_px(y as f64 * k))
    }

    fn press(&mut self, x: f32, y: f32) {
        let Some(l) = self.loaded.as_mut() else { return };
        let (line, px) = Self::to_strip(l, x, y);
        let tol = GRAB_PX * l.bin as f64 / OV_SCALE as f64;
        let bxs = l.boxes();
        match boxes::hit(&bxs, line, px, tol, tol) {
            Some((i, grab)) => {
                l.drag = Some(Drag {
                    idx: i,
                    grab,
                    start_line: line,
                    start_px: px,
                    orig: bxs[i],
                    changed: false,
                });
                self.select(Some(i));
            }
            None => self.select(None),
        }
    }

    /// Pointer over the strip with no button held: the cursor shows what a press would do (the
    /// same hit-test as `press`). During a drag the grabbed edge's cursor stays.
    fn hover(&mut self, x: f32, y: f32) {
        let Some(l) = self.loaded.as_ref() else { return };
        // Grabs are in strip terms; the cursor shows them as drawn (left/right swap when mirrored).
        let ax = Self::axis(l);
        let c = match &l.drag {
            Some(d) => boxes::cursor_for(Some(ax.shown(d.grab))),
            None => {
                let (line, px) = Self::to_strip(l, x, y);
                let tol = GRAB_PX * l.bin as f64 / OV_SCALE as f64;
                boxes::cursor_for(boxes::hit(&l.boxes(), line, px, tol, tol).map(|h| ax.shown(h.1)))
            }
        };
        if let Some(w) = self.win.upgrade() {
            w.global::<RollState>().set_cursor(c as i32);
        }
    }

    fn drag_to(&mut self, x: f32, y: f32) {
        let Some(l) = self.loaded.as_mut() else { return };
        let (line, px) = Self::to_strip(l, x, y);
        let lim = Self::limits(l);
        let Some(d) = l.drag.as_mut() else { return };
        let nb = boxes::drag(&d.orig, d.grab, (line - d.start_line).round() as i64, (px - d.start_px).round() as i64, lim);
        if !nb.same_geometry(&l.entries[d.idx].bx) {
            l.entries[d.idx].bx = nb;
            d.changed = true;
            self.refresh_rows();
        }
    }

    fn release(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        let Some(d) = l.drag.take() else { return };
        if d.changed {
            let uid = l.entries[d.idx].uid;
            self.resort();
            let i = self.loaded.as_ref().and_then(|l| l.entries.iter().position(|e| e.uid == uid));
            self.finish_edit_idx(i.into_iter().collect());
        }
    }

    fn nudge(&mut self, dx: i32, dy: i32, resize: bool) {
        let Some(l) = self.loaded.as_mut() else { return };
        let Some(i) = l.selected else { return };
        let lim = Self::limits(l);
        // Arrow keys act in screen directions (mirrored overview: right is toward the strip's start).
        let nb = Self::axis(l).nudge(&l.entries[i].bx, dx as i64, dy as i64, resize, lim);
        if !nb.same_geometry(&l.entries[i].bx) {
            l.entries[i].bx = nb;
            self.finish_edit_idx(vec![i]);
        }
    }

    fn remove(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        let Some(i) = l.selected else { return };
        l.entries.remove(i);
        l.selected = None;
        l.marked.clear();
        l.view = None;
        if let Some(win) = self.win.upgrade() {
            win.global::<RollState>().set_view_ready(false);
        }
        self.geometry_changed();
        self.mark_dirty();
        self.refresh_all();
    }

    fn finish_edit_idx(&mut self, idx: Vec<usize>) {
        self.geometry_changed();
        self.touched(&idx);
        self.mark_dirty();
        self.refresh_all();
    }

    fn set_include(&mut self, i: usize, on: bool) {
        let Some(l) = self.loaded.as_mut() else { return };
        if let Some(e) = l.entries.get_mut(i) {
            e.bx.include = on;
        }
        self.geometry_changed();
        self.queue_view();
        self.mark_dirty();
        self.refresh_all();
    }

    /// Rotate or mirror: this frame only (needs a selection) or the whole roll.
    fn orient_change(&mut self, f: impl Fn(Orient) -> Orient) {
        let this_only = self.win.upgrade().is_some_and(|w| w.global::<RollState>().get_this_only());
        let Some(l) = self.loaded.as_mut() else { return };
        let all: Vec<usize> = match (this_only, l.selected) {
            (true, Some(i)) => {
                let cur = Self::orient_of(l, i);
                l.entries[i].bx.orient = Some(f(cur));
                vec![i]
            }
            _ => {
                l.roll_orient = f(l.roll_orient);
                for e in &mut l.entries {
                    e.bx.orient = None;
                }
                (0..l.entries.len()).collect()
            }
        };
        self.sync_tiles();
        self.touched(&all);
        self.mark_dirty();
        self.refresh_all();
    }

    /// Redraws the overview tiles when the roll orientation changed whether they stand upside
    /// down (boxes follow through `axis`).
    fn sync_tiles(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        let want = l.roll_orient.flips_rows();
        if want == l.tiles_flipped {
            return;
        }
        l.tiles_flipped = want;
        let items: Vec<TileItem> = l
            .tile_src
            .iter()
            .map(|(col0, cols, buf)| TileItem {
                image: Image::from_rgb8(if want { flip_rows(buf) } else { buf.clone() }),
                x: *col0 as f32 * OV_SCALE,
                w: *cols as f32 * OV_SCALE,
            })
            .collect();
        self.tiles.set_vec(items);
    }

    fn reset_auto(&mut self) {
        let epoch = self.epoch;
        let Some(l) = self.loaded.as_mut() else { return };
        l.entries = l
            .auto
            .iter()
            .map(|b| {
                let uid = self.next_uid;
                self.next_uid += 1;
                Entry::new(uid, *b)
            })
            .collect();
        l.roll_orient = l.ctx.standard();
        // The automatic boxes in film order (the auto list is in strip order).
        l.order = Order::Film;
        Self::film_sort(l);
        l.selected = if l.entries.is_empty() { None } else { Some(0) };
        l.marked = l.selected.map(|i| l.entries[i].uid).into_iter().collect();
        l.view = None;
        for i in 0..l.entries.len() {
            Self::queue(l, epoch, i, Level::Thumb);
        }
        self.geometry_changed();
        self.sync_tiles();
        self.queue_view();
        self.mark_dirty();
        self.refresh_all();
    }

    // ---- contact sheet, frame order, picture format (docs/design/gui.md §4.8) ----

    /// A click on frame `i` in the contact sheet: alone it selects that frame (as the film reel
    /// does); Ctrl adds it to the marked frames or takes it out; Shift marks the range from the
    /// anchor (Ctrl+Shift adds the range). The selected frame (the frame view's) is the clicked
    /// one while marked, else the last one marked.
    fn sheet_click(&mut self, i: usize, ctrl: bool, shift: bool) {
        let Some(l) = self.loaded.as_ref() else { return };
        if i >= l.entries.len() {
            return;
        }
        if !ctrl && !shift {
            return self.select(Some(i));
        }
        let uid = l.entries[i].uid;
        let anchor = l.anchor;
        let pos = |l: &Loaded, u: u64| l.entries.iter().position(|e| e.uid == u);
        let new: Vec<u64> = if shift {
            let a = anchor.and_then(|a| pos(l, a)).unwrap_or(i);
            let mut v = if ctrl { l.marked.clone() } else { Vec::new() };
            for e in &l.entries[a.min(i)..=a.max(i)] {
                if !v.contains(&e.uid) {
                    v.push(e.uid);
                }
            }
            v
        } else {
            let mut v = l.marked.clone();
            match v.iter().position(|&u| u == uid) {
                Some(k) => {
                    v.remove(k);
                }
                None => v.push(uid),
            }
            v
        };
        let sel = if new.contains(&uid) { Some(i) } else { new.last().and_then(|&u| pos(l, u)) };
        let anchor = if shift { anchor.or(Some(uid)) } else { Some(uid) };
        self.select_marking(sel, Some((new, anchor)));
    }

    /// Ctrl+A in the contact sheet: every frame marked.
    fn sheet_all(&mut self) {
        if let Some(l) = self.loaded.as_mut() {
            l.marked = l.entries.iter().map(|e| e.uid).collect();
        }
        self.refresh_all();
    }

    /// Double-click or Enter in the contact sheet: the frame in the frame view.
    fn sheet_open(&mut self, i: usize) {
        self.select(Some(i));
        if let Some(w) = self.win.upgrade() {
            w.global::<RollState>().set_view_mode(0);
        }
        self.publish_flags();
    }

    /// The contact sheet shows frames `first..=last` (display positions), or is hidden (`first`
    /// negative): waiting thumbnails of the frames on screen are made first.
    fn sheet_visible(&mut self, first: i32, last: i32) {
        let Some(l) = self.loaded.as_mut() else { return };
        let all: Vec<u64> = l.entries.iter().map(|e| e.uid).collect();
        if first < 0 || all.is_empty() {
            l.on_screen = None;
            l.pool.prioritise(&all);
            return;
        }
        let (a, b) = (first.max(0) as usize, (last.max(first) as usize).min(all.len() - 1));
        let v = if a <= b { all[a..=b].to_vec() } else { Vec::new() };
        l.pool.prioritise(&v);
        l.on_screen = Some(v);
    }

    /// Display positions of the marked frames, in display order.
    fn marked_positions(l: &Loaded) -> Vec<usize> {
        (0..l.entries.len()).filter(|&i| l.marked.contains(&l.entries[i].uid)).collect()
    }

    /// Use on or off for every marked frame.
    fn sheet_use(&mut self, on: bool) {
        let Some(l) = self.loaded.as_mut() else { return };
        let idx = Self::marked_positions(l);
        if idx.is_empty() {
            return;
        }
        for &i in &idx {
            l.entries[i].bx.include = on;
        }
        self.geometry_changed();
        self.queue_view();
        self.mark_dirty();
        self.refresh_all();
    }

    /// Drag-to-reorder in the contact sheet: the marked frames go, in their order, in front of
    /// the frame at display position `before` (the count: to the end). The order becomes the
    /// user's own (saved); every frame keeps its box and edits.
    fn sheet_move(&mut self, before: usize) {
        let Some(l) = self.loaded.as_mut() else { return };
        let idx = Self::marked_positions(l);
        if idx.is_empty() {
            return;
        }
        let sel = l.selected.map(|i| l.entries[i].uid);
        let entries = std::mem::take(&mut l.entries);
        l.entries = move_items(entries, &idx, before);
        l.selected = sel.and_then(|u| l.entries.iter().position(|e| e.uid == u));
        l.order = Order::Manual;
        self.status = "Frames moved; the order is now your own.".into();
        self.mark_dirty();
        self.refresh_all();
    }

    /// "Reverse order": film order and reversed film order swap; an own order is turned around.
    fn reverse_order(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        match l.order {
            Order::Film => l.order = Order::Reversed,
            Order::Reversed => l.order = Order::Film,
            Order::Manual | Order::Scanned => {
                // Scanned order turned around is a list of the user's own (no sort rule gives it).
                l.order = Order::Manual;
                let sel = l.selected.map(|i| l.entries[i].uid);
                l.entries.reverse();
                l.selected = sel.and_then(|u| l.entries.iter().position(|e| e.uid == u));
            }
        }
        Self::film_sort(l);
        self.mark_dirty();
        self.refresh_all();
    }

    /// The sheet's Order choice: 0 film, 1 reversed, 3 as scanned (`order_mode` codes); an own
    /// order is replaced.
    fn set_order(&mut self, mode: i32) {
        let Some(l) = self.loaded.as_mut() else { return };
        let o = match mode {
            1 => Order::Reversed,
            3 => Order::Scanned,
            _ => Order::Film,
        };
        if l.order == o {
            return;
        }
        l.order = o;
        Self::film_sort(l);
        self.mark_dirty();
        self.refresh_all();
    }

    /// Back to film order.
    fn reset_order(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        l.order = Order::Film;
        Self::film_sort(l);
        self.mark_dirty();
        self.refresh_all();
    }

    /// The picture format chosen (0 auto, 1 full, 2 half, 3 XPan): saved, then the roll is
    /// opened again and framed with it (open_roll `reframe`).
    fn set_format(&mut self, k: usize) {
        let choice = match k {
            1 => Choice::Force(Kind::Full),
            2 => Choice::Force(Kind::Half),
            3 => Choice::Force(Kind::XPan),
            _ => Choice::Auto,
        };
        let Some(l) = self.loaded.as_mut() else { return };
        if l.format == choice {
            return;
        }
        l.format = choice;
        self.reopen(true);
    }

    /// Even light on or off (plain colour): saved, then the roll is opened again (the step is
    /// measured when a roll opens and feeds the strip overview too).
    fn set_even_light(&mut self, on: bool) {
        let Some(l) = self.loaded.as_mut() else { return };
        if l.even_light == on {
            return;
        }
        l.even_light = on;
        self.reopen(false);
    }

    /// Saves the edits and opens the roll again on the same frame.
    /// The edits travel in memory (not saved): the roll stays unsaved after it opens again.
    fn reopen(&mut self, reframe: bool) {
        let edits = self.current_edits();
        let Some(l) = self.loaded.as_ref() else { return };
        let dir = l.dir.to_string_lossy().into_owned();
        self.pending_select = l.selected;
        self.pending_full = l.zoom_full;
        self.open_with(&dir, reframe, edits);
        self.dirty = true;
        self.publish_dirty();
    }

    // ---- export ----

    /// Starts writing the files chosen in the Export section (on its own thread; one at a time).
    fn start_export(&mut self) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        let say = |t: &str, failed: bool| {
            g.set_export_text(t.into());
            g.set_export_failed(failed);
        };
        let Some(l) = self.loaded.as_ref() else { return say("Open a roll first.", true) };
        if self.exporting {
            return;
        }
        let (tiff, jpeg, png) = (g.get_export_tiff(), g.get_export_jpeg(), g.get_export_png());
        let print = if g.get_export_print() { Some(Self::print_job(&g)) } else { None };
        if !(tiff || jpeg || png || print.is_some()) {
            return say("Choose at least one file type.", true);
        }
        let dest = g.get_export_dest().to_string();
        if dest.trim().is_empty() {
            return say("Choose a folder for the files.", true);
        }
        let selected_only = g.get_export_selected();
        let frames = Self::export_frames(l, selected_only);
        if frames.is_empty() {
            return say(if selected_only { "Select a frame first." } else { "No frame is marked Use." }, true);
        }
        let stems = Self::stems(l);
        let names: Vec<String> = frames.iter().map(|(i, _, _)| stems[*i].clone()).collect();
        let mut included: Vec<FrameBox> = l.entries.iter().filter(|e| e.bx.include).map(|e| e.bx).collect();
        // The roll balance sees the frames in scan order whatever the display order.
        included.sort_by_key(|b| (b.first_line, b.first_px));
        let job = ExportJob {
            labels: names,
            pattern: g.get_export_pattern().to_string(),
            existing: export::Existing::Replace,
            print,
            dir: PathBuf::from(dest.trim()),
            tiff,
            jpeg,
            png,
            quality: g.get_export_quality().round().clamp(1.0, 100.0) as u8,
            kodak8: !g.get_export_plain8() && l.ctx.kd.is_some(),
            film: l.film,
            frames,
            included,
            ir_clean: Self::want_ir(l),
            roll_adjust: l.roll_adjust,
        };
        // Files that are already there: ask first (Replace / Skip existing / Cancel export), so
        // a cancel leaves the folder untouched.
        let (existing, total) = export::existing_targets(&job, &l.ctx.roll, l.ctx.kd.as_deref());
        if !existing.is_empty() {
            let mut names: Vec<String> =
                existing.iter().take(4).filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).collect();
            if existing.len() > 4 {
                names.push(format!("and {} more", existing.len() - 4));
            }
            g.set_export_clash_text(
                format!("{} of the {} files {} already in this folder", existing.len(), total, if existing.len() == 1 { "is" } else { "are" }).into(),
            );
            g.set_export_clash_folder(dest.trim().into());
            g.set_export_clash_names(names.join("\n").into());
            g.set_export_clash_count(existing.len() as i32);
            self.pending_export = Some(job);
            return;
        }
        self.launch_export(job);
    }

    /// The answer to "files already exist": 0 cancel the export, 1 skip existing, 2 replace.
    fn export_clash(&mut self, answer: i32) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        g.set_export_clash_text("".into());
        let Some(mut job) = self.pending_export.take() else { return };
        match answer {
            1 => job.existing = export::Existing::Skip,
            2 => job.existing = export::Existing::Replace,
            _ => {
                g.set_export_failed(false);
                g.set_export_text("Export cancelled; nothing was written.".into());
                return;
            }
        }
        self.launch_export(job);
    }

    /// The export dialog's previews now: the file names and the print page.
    fn export_preview(&mut self) {
        self.preview_due = None;
        self.name_preview();
        if let (Some(win), Some(l)) = (self.win.upgrade(), self.loaded.as_ref()) {
            Self::print_preview(&win.global::<RollState>(), l);
        }
    }

    /// A change in the export dialog: the file names at once, the print page (slower: it
    /// composes a page) once the changes pause for [`PRINT_PREVIEW_DEBOUNCE`].
    fn export_refresh(&mut self) {
        self.name_preview();
        self.preview_due = Some(Instant::now() + PRINT_PREVIEW_DEBOUNCE);
    }

    /// The print preview, when its debounce time is up (roll timer).
    fn poll_print_preview(&mut self) {
        if self.preview_due.is_some_and(|t| Instant::now() >= t) {
            self.preview_due = None;
            if let (Some(win), Some(l)) = (self.win.upgrade(), self.loaded.as_ref()) {
                Self::print_preview(&win.global::<RollState>(), l);
            }
        }
    }

    /// The export dialog's file-name preview: the first names the pattern gives, and a note on
    /// unknown variables.
    fn name_preview(&self) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        let Some(l) = self.loaded.as_ref() else {
            g.set_export_preview("".into());
            return;
        };
        let pattern = g.get_export_pattern().to_string();
        let ctx = export::NameCtx::of(&l.ctx.roll, l.ctx.kd.as_deref(), l.film);
        let stems = Self::stems(l);
        let labels: Vec<String> = Self::export_frames(l, g.get_export_selected()).iter().map(|f| stems[f.0].clone()).collect();
        let kodak = !g.get_export_plain8() && l.ctx.kd.is_some() && (g.get_export_jpeg() || g.get_export_png());
        let ext = if g.get_export_jpeg() { "jpg" } else if g.get_export_png() { "png" } else { "tif" };
        let names = export::preview_names(&pattern, &ctx, &labels, if kodak { "kodak" } else { "plain" }, ext, 3);
        g.set_export_preview(names.join("   ").into());
        g.set_export_pattern_note(export::pattern_note(&pattern).unwrap_or_default().into());
    }

    /// The frames an export writes, in the shown order (roll position, box, orientation): every
    /// frame marked Use, or with `selected_only` the frames marked in the contact sheet when two
    /// or more are (as its "N selected"), else the selected frame.
    fn export_frames(l: &Loaded, selected_only: bool) -> Vec<(usize, FrameBox, Orient)> {
        let marked = l.marked.len() > 1;
        l.entries
            .iter()
            .enumerate()
            .filter(|(i, e)| match (selected_only, marked) {
                (false, _) => e.bx.include,
                (true, true) => l.marked.contains(&e.uid),
                (true, false) => l.selected == Some(*i),
            })
            .map(|(i, e)| (i, e.bx, Self::orient_of(l, i)))
            .collect()
    }

    /// The print-ready pages chosen in the export dialog (docs/design/print.md §3).
    fn print_job(g: &RollState<'_>) -> export::PrintJob {
        use repak_lab::print::{self, Fit, Layout};
        let paper = print::paper(&g.get_print_paper()).unwrap_or(print::PAPERS[0]);
        let index = g.get_print_layout() == 2;
        let layout = match g.get_print_layout() {
            1 => {
                let id = PRINT_CELLS[g.get_print_cell().clamp(0, PRINT_CELLS.len() as i32 - 1) as usize];
                let c = print::paper(id).unwrap_or(print::PAPERS[0]);
                Layout::Grid { cell_w_mm: c.w_mm, cell_h_mm: c.h_mm, gap_mm: 0.0 }
            }
            2 => Layout::Index { cols: crate::settings::within(g.get_print_cols(), &crate::settings::PRINT_COLS) as usize },
            _ => Layout::Single,
        };
        let mut sheet = print::Sheet::new(paper, layout);
        sheet.fit = if g.get_print_fit() == 1 { Fit::Fit } else { Fit::Fill };
        sheet.border_mm = g.get_print_border().round().max(0.0) as f64;
        sheet.bleed_mm = g.get_print_bleed().round().max(0.0) as f64;
        export::PrintJob {
            sheet,
            copies: if index { 1 } else { crate::settings::within(g.get_print_copies(), &crate::settings::PRINT_COPIES) as usize },
            caption: if index { String::new() } else { g.get_print_caption().to_string() },
        }
    }

    /// The paper presets whose name or id holds `q` (case ignored).
    fn papers_matching(q: &str) -> Vec<repak_lab::print::Paper> {
        let q = q.trim().to_lowercase();
        repak_lab::print::PAPERS.iter().copied().filter(|p| q.is_empty() || p.name.to_lowercase().contains(&q) || p.id.contains(&q)).collect()
    }

    fn print_paper_filter(&mut self, q: &str) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        Self::print_paper_list(&g, q);
    }

    /// The paper picker's rows for filter `q`, with the chosen paper marked.
    fn print_paper_list(g: &RollState<'_>, q: &str) {
        let list = Self::papers_matching(q);
        let id = g.get_print_paper();
        let names: Vec<SharedString> = list.iter().map(|p| p.name.into()).collect();
        g.set_print_paper_current(list.iter().position(|p| p.id == id.as_str()).map_or(-1, |i| i as i32));
        g.set_print_paper_items(ModelRc::new(VecModel::from(names)));
    }

    /// A paper picked: its bleed and its usual fit come with it (SELPHY L: Fit).
    fn print_paper_pick(&mut self, i: usize) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        let Some(p) = Self::papers_matching(&g.get_print_paper_query()).get(i).copied() else { return };
        g.set_print_paper(p.id.into());
        g.set_print_bleed(p.bleed_mm as f32);
        let fit = repak_lab::print::Sheet::new(p, repak_lab::print::Layout::Single).fit;
        g.set_print_fit(if fit == repak_lab::print::Fit::Fit { 1 } else { 0 });
        g.set_print_paper_query("".into());
        self.export_preview();
    }

    /// The film reel's thumbnail of entry `i` as RGB (Kodak's when the view shows Kodak colour).
    fn thumb_rgb(l: &Loaded, i: usize) -> Option<roll::Rgb8> {
        let e = &l.entries[i];
        let img = match (Self::want_kodak(l), &e.thumb_k) {
            (true, Some((_, k))) => k.clone(),
            _ => e.thumb_p.clone()?,
        };
        let b = img.to_rgb8()?;
        Some(roll::Rgb8 { w: b.width() as usize, h: b.height() as usize, rgb: b.as_bytes().to_vec() })
    }

    /// The print panel's preview: page 1 drawn from the film reel's thumbnails (grey until one
    /// arrives), the number of pages and the plan's notes.
    fn print_preview(g: &RollState<'_>, l: &Loaded) {
        if !g.get_export_print() {
            return;
        }
        let pj = Self::print_job(g);
        g.set_print_paper_text(pj.sheet.paper.name.into());
        Self::print_paper_list(g, &g.get_print_paper_query());
        let say = |t: String, warn: bool| {
            g.set_print_preview_text(t.into());
            g.set_print_preview_warn(warn);
        };
        let frames = Self::export_frames(l, g.get_export_selected());
        if frames.is_empty() {
            g.set_print_preview(Image::default());
            return say("No frames to print: mark frames Use, or select one.".into(), true);
        }
        let stems = Self::stems(l);
        let labels: Vec<String> = frames.iter().map(|f| stems[f.0].clone()).collect();
        let ctx = export::NameCtx::of(&l.ctx.roll, l.ctx.kd.as_deref(), l.film);
        let kodak = vec![!g.get_export_plain8() && l.ctx.kd.is_some(); frames.len()];
        let plan = match export::print_plan(&pj, &frames, &labels, &ctx, &kodak, None) {
            Ok(p) => p,
            Err(e) => {
                g.set_print_preview(Image::default());
                return say(format!("{e}."), true);
            }
        };
        let p0 = &plan.pages[0];
        // About 480 px along the page's long side.
        let dpi = ((480.0 * pj.sheet.dpi as f64 / p0.w.max(p0.h) as f64).round() as u32).max(1);
        if let Ok(small) = export::print_plan(&pj, &frames, &labels, &ctx, &kodak, Some(dpi))
            && let Some(page) = small.pages.first()
            && let Ok(img) = repak_lab::print::compose(page, |cell| {
                Ok(Self::thumb_rgb(l, frames[cell.frame].0).unwrap_or(roll::Rgb8 { w: 1, h: 1, rgb: vec![90, 84, 78] }))
            })
        {
            let buf = SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(&img.rgb, img.w as u32, img.h as u32);
            g.set_print_preview(Image::from_rgb8(buf));
            g.set_print_preview_aspect(img.w as f32 / img.h.max(1) as f32);
        }
        let n = plan.pages.len();
        let mut t = format!(
            "{n} page{} \u{b7} {} \u{b7} {} \u{d7} {} px at {} dpi",
            if n == 1 { "" } else { "s" },
            pj.sheet.paper.name,
            p0.w,
            p0.h,
            pj.sheet.dpi
        );
        for note in &plan.notes {
            t.push_str(&format!(". {}{}", note[..1].to_uppercase(), &note[1..]));
        }
        say(t, !plan.notes.is_empty());
    }

    fn launch_export(&mut self, job: ExportJob) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        let Some(l) = self.loaded.as_ref() else { return };
        let (ctx, tx, epoch) = (l.ctx.clone(), self.tx.clone(), self.epoch);
        let cancel = Arc::new(AtomicBool::new(false));
        self.export_cancel = cancel.clone();
        self.exporting = true;
        g.set_export_busy(true);
        g.set_export_failed(false);
        g.set_export_progress(0.0);
        g.set_export_text("Exporting...".into());
        std::thread::spawn(move || {
            let t0 = Instant::now();
            let result = export::run_export(&job, &ctx.roll, &ctx.render, ctx.kd.as_deref(), ctx.ir.as_ref(), &cancel, |done, total, text| {
                let _ = tx.send(Msg::ExportProgress { epoch, done, total, text });
            });
            eprintln!("[export] {} in {:.1} s", result.text(), t0.elapsed().as_secs_f32());
            let _ = tx.send(Msg::ExportDone { epoch, result: Box::new(result) });
        });
    }

    fn cancel_export(&mut self) {
        self.export_cancel.store(true, Ordering::Relaxed);
    }

    // ---- results ----

    fn on_msg(&mut self, m: Msg) {
        match m {
            Msg::OpenFailed { epoch, err } if epoch == self.epoch => {
                self.opening = None;
                self.status = format!("Cannot open the roll: {err}");
                self.publish_flags();
            }
            Msg::Opened(o) if o.epoch == self.epoch => self.on_opened(*o),
            Msg::Tile { epoch, col0, cols, buf } if epoch == self.epoch => {
                // col0 counts display columns (open_roll mirrors backward rolls); rows follow
                // the roll orientation (upside down when it flips the rows).
                let Some(l) = self.loaded.as_mut() else { return };
                let shown = if l.tiles_flipped { flip_rows(&buf) } else { buf.clone() };
                l.tile_src.push((col0, cols, buf));
                self.tiles.push(TileItem {
                    image: Image::from_rgb8(shown),
                    x: col0 as f32 * OV_SCALE,
                    w: cols as f32 * OV_SCALE,
                });
            }
            Msg::Frame { epoch, uid, bepoch, aepoch, adj, level, bgen, buf, hist } if epoch == self.epoch => {
                let img = Image::from_rgb8(buf);
                let Some(l) = self.loaded.as_mut() else { return };
                let Some(i) = l.entries.iter().position(|e| e.uid == uid) else { return };
                if l.entries[i].epoch != bepoch {
                    return;
                }
                // Thumbnails only with the current settings (they are queued again when a slider
                // is let go); a view made with older settings still replaces an even older one.
                if level == Level::Thumb && aepoch != l.entries[i].aepoch {
                    return;
                }
                if level != Level::Thumb {
                    // A view from the other side of "Show before adjustments" (still on its way
                    // when it was switched) never replaces the one asked for.
                    if aepoch < l.entries[i].shown_aepoch || adj.is_none() != Self::shown_adjust(l, i, level).is_none() {
                        return;
                    }
                    l.entries[i].shown_aepoch = aepoch;
                }
                // What this frame should be showing now: Kodak's with the current balance, or plain.
                let cur = if Self::want_kodak(l) { Self::balance_for(l, i).map_or(0, |b| b.0) } else { 0 };
                if level == Level::Thumb {
                    // Until the screen-size view of the selected frame arrives, its thumbnail
                    // (1/8, enlarged) stands in for it, so the main frame is not empty.
                    let stand_in = l.selected == Some(i)
                        && !l.zoom_full
                        && l.view.as_ref().is_none_or(|v| v.0 != l.entries[i].uid || v.1 == Level::Thumb);
                    if bgen == 0 {
                        l.entries[i].thumb_p = Some(img.clone());
                    } else if Some(bgen) == l.bal.as_ref().map(|b| b.0) {
                        l.entries[i].thumb_k = Some((bgen, img.clone()));
                    }
                    if stand_in {
                        self.show_view(i, Level::Thumb, bgen, adj, img, None);
                    }
                    self.refresh_row(i);
                } else if l.selected == Some(i) && (level == Level::Full) == l.zoom_full && bgen == cur {
                    self.show_view(i, level, bgen, adj, img, hist);
                    if !self.script.is_empty() {
                        self.run_script();
                    }
                }
            }
            Msg::Balance { epoch, bgen, result } if epoch == self.epoch => {
                let Some(l) = self.loaded.as_mut() else { return };
                l.bal_busy = false;
                match result {
                    Ok(b) => {
                        l.bal = Some((bgen, b));
                        l.bal_err = None;
                        // Edits made while it ran: the next balance follows.
                        if l.bal_gen > bgen {
                            l.bal_due = Some(Instant::now());
                        }
                        self.requeue_all();
                        self.run_script();
                    }
                    Err(e) => {
                        eprintln!("[roll] Kodak balance failed: {e}");
                        l.bal_err = Some(e);
                        if l.bal_gen > bgen {
                            l.bal_due = Some(Instant::now());
                        }
                        self.refresh_all();
                    }
                }
            }
            Msg::ExportProgress { epoch, done, total, text } if epoch == self.epoch => {
                if let Some(win) = self.win.upgrade() {
                    let g = win.global::<RollState>();
                    g.set_export_progress(done as f32 / total.max(1) as f32);
                    g.set_export_text(format!("Exporting: {text} ({done} of {total} done)").into());
                }
            }
            Msg::ExportDone { epoch, result } if epoch == self.epoch => {
                self.exporting = false;
                if let Some(win) = self.win.upgrade() {
                    let g = win.global::<RollState>();
                    g.set_export_busy(false);
                    g.set_export_progress(-1.0);
                    let mut t = result.text();
                    if let Some(n) = result.notes.first() {
                        t.push_str(&format!(". {n}"));
                    }
                    g.set_export_failed(!result.failed.is_empty());
                    g.set_export_text(t.into());
                }
            }
            Msg::FrameFailed { epoch, err } if epoch == self.epoch => {
                self.status = format!("Could not show the frame: {err}");
                self.publish_flags();
            }
            Msg::IrFailed { epoch, err } if epoch == self.epoch => {
                self.status = format!("A frame is shown as scanned ({err}).");
                self.publish_flags();
            }
            _ => {}
        }
    }

    fn on_opened(&mut self, o: Opened) {
        let took = self.opening.take().map_or(0.0, |t| t.elapsed().as_secs_f32());
        let entries: Vec<Entry> = o
            .edits
            .boxes
            .iter()
            .map(|b| {
                let uid = self.next_uid;
                self.next_uid += 1;
                Entry::new(uid, *b)
            })
            .collect();
        let dir = o.ctx.roll.dir.clone();
        // Index in display (film) order, applied after film_sort below: a backward roll opens
        // on its first film frame, not on the strip's first box.
        let sel = self.pending_select.take().filter(|&i| i < entries.len()).or(if entries.is_empty() { None } else { Some(0) });
        self.status = "Roll opened.".into();
        eprintln!("[roll] opened {} in {took:.1} s: {} lines, {} boxes", dir.display(), o.ctx.roll.reg_lines, entries.len());
        let pool = Pool::start(&self.tx);
        let epoch = self.epoch;
        let mut l = Loaded {
            dir,
            ctx: o.ctx,
            pool,
            entries,
            roll_orient: o.edits.roll_orient,
            auto: o.auto,
            cols: o.cols,
            rows: o.rows,
            bin: o.bin,
            note: o.note,
            selected: sel,
            view: None,
            zoom_full: std::mem::take(&mut self.pending_full),
            drag: None,
            seq: 0,
            kodak_on: true,
            bal_gen: 1,
            bal: None,
            bal_due: Some(Instant::now()),
            bal_busy: false,
            bal_tried: 0,
            bal_err: None,
            cache: Vec::new(),
            film: o.edits.film,
            film_query: String::new(),
            ir_on: o.edits.ir_clean,
            roll_adjust: o.edits.roll_adjust,
            before: false,
            clip: None,
            picking: false,
            hist: None,
            curve_drag: None,
            curve_ch: 0,
            zone: 0,
            tile_src: Vec::new(),
            tiles_flipped: o.edits.roll_orient.flips_rows(),
            order: o.edits.order,
            format: o.edits.format,
            even_light: o.edits.even_light,
            formats: o.formats,
            marked: Vec::new(),
            anchor: None,
            on_screen: None,
            labels: RefCell::default(),
        };
        if let Some(e) = &l.ctx.ir_err {
            l.note.push_str(&format!("\nDust removal not available: {e}"));
        }
        if let Some(e) = &l.ctx.kd_err {
            eprintln!("[roll] Kodak data: {e}");
        }
        Self::film_sort(&mut l);
        l.selected = sel;
        l.marked = sel.map(|i| l.entries[i].uid).into_iter().collect();
        l.anchor = l.marked.first().copied();
        for i in 0..l.entries.len() {
            Self::queue(&mut l, epoch, i, Level::Thumb);
        }
        // The start view's recent rolls: this one first.
        let recent = crate::recent::Recent {
            path: l.dir.to_string_lossy().into_owned(),
            date: crate::recent::date_label(&l.dir),
            film: l.ctx.kd.as_ref().and_then(|k| k.film_meta(l.film)).map_or_else(String::new, |(n, iso)| format!("{n} \u{b7} ISO {iso}")),
            frames: l.entries.len(),
            base: l.ctx.roll.mode.res.name().to_string(),
        };
        self.loaded = Some(l);
        if let Some(win) = self.win.upgrade() {
            if let Some(d) = &self.cfg_dir {
                let list = crate::recent::add(d, recent);
                win.set_recent(crate::recent::to_model(&list));
                *self.recent.borrow_mut() = list;
            }
            let g = win.global::<RollState>();
            g.set_export_dest(self.loaded.as_ref().map_or_else(String::new, |l| repak_lab::pack::beside(&l.dir, "export").to_string_lossy().into_owned()).into());
            g.set_export_text("".into());
        }
        self.queue_view();
        self.refresh_all();
        self.publish_adjust();
        self.export_preview();
        self.run_script();
    }

    // ---- adjustments (docs/design/gui.md §7.8) ----

    fn adj_this_only(&self) -> bool {
        self.win.upgrade().is_none_or(|w| w.global::<RollState>().get_adj_this_only())
    }

    /// The settings the sliders show: the selected frame's ("This frame"), else the roll's.
    fn panel_adjust(&self) -> Adjust {
        let Some(l) = &self.loaded else { return Adjust::NONE };
        match (self.adj_this_only(), l.selected) {
            (true, Some(i)) => Self::adjust_of(l, i),
            _ => l.roll_adjust,
        }
    }

    /// Slider values, the note under them and the button states.
    fn publish_adjust(&self) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        let a = self.panel_adjust();
        let v = |k: usize| a.get(k) as f32;
        g.set_adj_brightness(v(0));
        g.set_adj_contrast(v(1));
        g.set_adj_highlights(v(2));
        g.set_adj_shadows(v(3));
        g.set_adj_red(v(4));
        g.set_adj_green(v(5));
        g.set_adj_blue(v(6));
        g.set_adj_saturation(v(7));
        g.set_adj_sharpness(v(8));
        let l = self.loaded.as_ref();
        // Colour grading: the zone shown, its tint, and which zones are tinted (a dot).
        let z = l.map_or(0, |l| l.zone);
        g.set_grade_zone(z as i32);
        g.set_grade_hue(a.grade.hue[z] as f32);
        g.set_grade_sat(a.grade.sat[z] as f32);
        g.set_grade_color(hue_colour(a.grade.hue[z]));
        g.set_grade_balance(a.grade.balance as f32);
        g.set_grade_blend(a.grade.blend as f32);
        let zones: Vec<SharedString> = ["Shadows", "Mids", "Highs", "All"]
            .iter()
            .zip(a.grade.sat)
            .map(|(n, s)| if s != 0 { format!("{n} \u{2022}").into() } else { (*n).into() })
            .collect();
        set_if_changed(&self.grade_zones, zones);
        // B&W: toning (the global zone) as a preset and its strength, the grey's source.
        g.set_tone_preset(Self::tone_preset_of(&a));
        g.set_tone_strength(a.grade.sat[3] as f32);
        g.set_adj_grey_from(a.grey_from as i32);
        g.set_adj_can_paste(l.is_some_and(|l| l.clip.is_some()));
        g.set_adj_before(l.is_some_and(|l| l.before));
        g.set_adj_picking(l.is_some_and(|l| l.picking));
        let note = match l {
            None => String::new(),
            Some(l) => {
                let own = l.entries.iter().filter(|e| e.bx.adjust.is_some()).count();
                if self.adj_this_only() {
                    match l.selected {
                        None => "Select a frame to adjust it.".into(),
                        Some(i) if l.entries[i].bx.adjust.is_some() => "This frame has its own settings.".into(),
                        Some(_) => "This frame uses the roll's settings; a change gives it its own.".into(),
                    }
                } else if own > 0 {
                    format!("A change applies to every frame ({own} with own settings keep their other values).")
                } else {
                    "A change applies to every frame.".into()
                }
            }
        };
        g.set_adj_note(note.into());
        self.publish_curve();
    }

    /// The tone-curve graph: the shown channel's curve, points, output table and readout, and
    /// the histogram of the selected frame's view behind it (docs/design/gui.md §7.9).
    fn publish_curve(&self) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        let a = self.panel_adjust();
        let l = self.loaded.as_ref();
        let ch = l.map_or(0, |l| l.curve_ch);
        let drag = l.and_then(|l| l.curve_drag.as_ref()).filter(|d| d.ch == ch);
        let c = a.curves[ch];
        let mut path = String::with_capacity(4000);
        for i in 0..=200 {
            let x = i as f32 / 200.0;
            path.push_str(&format!("{} {:.1} {:.1} ", if i == 0 { "M" } else { "L" }, x * 1000.0, 1000.0 - c.eval(x) * 1000.0));
        }
        g.set_curve_path(path.into());
        let hist = l.and_then(|l| {
            let uid = l.entries.get(l.selected?)?.uid;
            l.hist.as_ref().filter(|(u, _)| *u == uid).map(|(_, h)| h.clone())
        });
        g.set_curve_hist(hist.map_or_else(|| "M 0 1000 L 1000 1000 Z".into(), |h| hist_path(&h.bins[ch]).into()));
        let pts = c.points();
        let active = drag.filter(|d| !d.off).map(|d| d.idx);
        let model: Vec<CurvePoint> =
            pts.iter().enumerate().map(|(i, p)| CurvePoint { x: p.0 as f32 / 255.0, y: p.1 as f32 / 255.0, active: Some(i) == active }).collect();
        set_if_changed(&self.curve_points, model);
        let lut: Vec<i32> = (0..256).map(|i| (c.eval(i as f32 / 255.0) * 255.0).round() as i32).collect();
        set_if_changed(&self.curve_lut, lut);
        g.set_curve_drag_text(
            match drag {
                Some(d) if d.off => "Let go to remove the point".into(),
                Some(d) => pts.get(d.idx).map(|p| format!("In {}   Out {}", p.0, p.1)).unwrap_or_default(),
                None => String::new(),
            }
            .into(),
        );
        // Channel colours: the curve, and its histogram behind it.
        let (line, fill) = match ch {
            1 => ((224, 112, 112), (224, 112, 112, 0x50)),
            2 => ((112, 192, 112), (112, 192, 112, 0x50)),
            3 => ((112, 144, 224), (112, 144, 224, 0x58)),
            _ => ((227, 227, 227), (255, 255, 255, 0x28)),
        };
        g.set_curve_color(slint::Color::from_rgb_u8(line.0, line.1, line.2));
        g.set_curve_hist_color(slint::Color::from_argb_u8(fill.3, fill.0, fill.1, fill.2));
        g.set_curve_channel(ch as i32);
        let names: Vec<SharedString> = ["RGB", "R", "G", "B"]
            .iter()
            .zip(a.curves)
            .map(|(n, c)| if c.is_identity() { (*n).into() } else { format!("{n} \u{2022}").into() })
            .collect();
        set_if_changed(&self.curve_channels, names);
        g.set_curve_edited(!c.is_identity());
    }

    /// Whether a change from the panel has frames to go to (a frame selected, or the whole roll).
    fn can_adjust(&self) -> bool {
        self.loaded.as_ref().is_some_and(|l| l.selected.is_some() || !self.adj_this_only())
    }

    /// The graph was pressed at (fx, fy) (fractions, y up): grab the point there, or add one on
    /// the curve at that input (the image does not change until it is moved).
    fn curve_press(&mut self, fx: f32, fy: f32) {
        if !self.can_adjust() {
            return;
        }
        let a = self.panel_adjust();
        let Some(l) = self.loaded.as_mut() else { return };
        let ch = l.curve_ch;
        let c = a.curves[ch];
        let (base, idx) = match c.nearest(fx * 255.0, fy * 255.0, CURVE_GRAB) {
            Some(i) => (c, i),
            None => {
                let x = (fx * 255.0).round().clamp(0.0, 255.0) as u8;
                let y = (c.eval(x as f32 / 255.0) * 255.0).round() as u8;
                match c.inserted(x, y) {
                    Some(v) => v,
                    None => return,
                }
            }
        };
        l.curve_drag = Some(CurveDrag { ch, base, idx, off: false });
        if base != c {
            self.adjust_change(move |a| a.curves[ch] = base, false);
        }
        self.publish_curve();
    }

    /// The grabbed point follows the pointer; well off the graph it is taken out.
    fn curve_drag(&mut self, fx: f32, fy: f32) {
        let a = self.panel_adjust();
        let Some(d) = self.loaded.as_mut().and_then(|l| l.curve_drag.as_mut()) else { return };
        let interior = d.idx > 0 && d.idx + 1 < d.base.points().len();
        d.off = interior && !(-0.1..=1.1).contains(&fx) || interior && !(-0.1..=1.1).contains(&fy);
        let q = |v: f32| (v * 255.0).round().clamp(0.0, 255.0) as u8;
        let new = if d.off { d.base.removed(d.idx) } else { d.base.moved(d.idx, q(fx), q(fy)) };
        let ch = d.ch;
        if new != a.curves[ch] {
            self.adjust_change(move |a| a.curves[ch] = new, false);
        }
        self.publish_curve();
    }

    /// The pointer let go: the curve as it is now is final (thumbnails, edits.toml).
    fn curve_release(&mut self) {
        let Some(d) = self.loaded.as_mut().and_then(|l| l.curve_drag.take()) else { return };
        let cur = self.panel_adjust().curves[d.ch];
        let ch = d.ch;
        self.adjust_change(move |a| a.curves[ch] = cur, true);
        self.publish_curve();
    }

    /// Double-click: a point goes; an end point goes back to the diagonal.
    fn curve_double(&mut self, fx: f32, fy: f32) {
        if !self.can_adjust() {
            return;
        }
        let Some(ch) = self.loaded.as_ref().map(|l| l.curve_ch) else { return };
        let c = self.panel_adjust().curves[ch];
        let Some(i) = c.nearest(fx * 255.0, fy * 255.0, CURVE_GRAB) else { return };
        let pts = c.points();
        let new = if i == 0 || i + 1 == pts.len() { c.moved(i, pts[i].0, pts[i].0) } else { c.removed(i) };
        self.adjust_change(move |a| a.curves[ch] = new, true);
    }

    fn curve_reset(&mut self) {
        let Some(ch) = self.loaded.as_ref().map(|l| l.curve_ch) else { return };
        self.adjust_change(move |a| a.curves[ch] = Curve::IDENTITY, true);
    }

    fn curve_select(&mut self, ch: usize) {
        if let Some(l) = self.loaded.as_mut() {
            l.curve_ch = ch.min(3);
            l.curve_drag = None;
        }
        self.publish_curve();
    }

    /// The toning preset (`adjust::TONES`) the global zone's tint is, by hue (Neutral without
    /// tint); -1 for a hue of no preset.
    fn tone_preset_of(a: &Adjust) -> i32 {
        if a.grade.sat[3] == 0 {
            return 0;
        }
        TONES.iter().skip(1).position(|t| t.1 == a.grade.hue[3]).map_or(-1, |i| i as i32 + 1)
    }

    /// A toning preset picked: its hue, with the preset's strength unless a tint is already set
    /// (then the strength stays). Neutral takes the tint away.
    fn tone_pick(&mut self, i: usize) {
        let Some(&(_, hue, sat)) = TONES.get(i) else { return };
        let keep = self.panel_adjust().grade.sat[3];
        self.adjust_change(
            |a| {
                a.grade.hue[3] = hue;
                a.grade.sat[3] = if sat == 0 { 0 } else if keep > 0 { keep } else { sat };
            },
            true,
        );
    }

    fn grade_select(&mut self, z: usize) {
        if let Some(l) = self.loaded.as_mut() {
            l.zone = z.min(3);
        }
        self.publish_adjust();
    }

    /// Settings `f` changed for the frames they apply to: the view follows at once, thumbnails and
    /// the saved file when `done` (the slider was let go, or a button).
    fn adjust_change(&mut self, f: impl Fn(&mut Adjust), done: bool) {
        let this_only = self.adj_this_only();
        let epoch = self.epoch;
        let Some(l) = self.loaded.as_mut() else { return };
        let idx: Vec<usize> = match (this_only, l.selected) {
            (true, Some(i)) => {
                let mut a = Self::adjust_of(l, i);
                f(&mut a);
                l.entries[i].bx.adjust = Some(a);
                vec![i]
            }
            (true, None) => return,
            (false, _) => {
                f(&mut l.roll_adjust);
                for e in &mut l.entries {
                    if let Some(a) = e.bx.adjust.as_mut() {
                        f(a);
                    }
                }
                (0..l.entries.len()).collect()
            }
        };
        // A frame whose own settings equal the roll's goes back to the roll's.
        let roll = l.roll_adjust;
        for e in &mut l.entries {
            if e.bx.adjust == Some(roll) {
                e.bx.adjust = None;
            }
        }
        for &i in &idx {
            l.entries[i].aepoch += 1;
            if done {
                Self::queue(l, epoch, i, Level::Thumb);
            }
        }
        self.queue_view();
        if done {
            self.mark_dirty();
            self.publish_adjust();
            self.refresh_all();
        }
    }

    /// One slider moved (`done`: let go).
    fn set_adjust(&mut self, k: usize, v: f32, done: bool) {
        let v = v.round() as i16;
        if !done && self.panel_adjust().get(k) == v {
            return;
        }
        self.adjust_change(|a| a.set(k, v), done);
        // A grading hue moved: the saturation slider's track follows at once.
        if !done
            && (9..=16).contains(&k)
            && let Some(w) = self.win.upgrade()
        {
            let z = self.loaded.as_ref().map_or(0, |l| l.zone);
            w.global::<RollState>().set_grade_color(hue_colour(self.panel_adjust().grade.hue[z]));
        }
    }

    fn adjust_reset_all(&mut self) {
        self.adjust_change(|a| *a = Adjust::NONE, true);
    }

    fn adjust_copy(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        if let Some(i) = l.selected {
            l.clip = Some(Self::adjust_of(l, i));
            self.status = "Adjustments copied.".into();
        }
        self.publish_adjust();
        self.publish_flags();
    }

    /// Paste: with several frames marked in the contact sheet, the copied settings become each
    /// one's own (whatever "Apply to" says); else as any other change.
    fn adjust_paste(&mut self) {
        let Some(c) = self.loaded.as_ref().and_then(|l| l.clip) else { return };
        let epoch = self.epoch;
        if let Some(l) = self.loaded.as_mut()
            && l.marked.len() > 1
        {
            let idx = Self::marked_positions(l);
            for &i in &idx {
                l.entries[i].bx.adjust = if c == l.roll_adjust { None } else { Some(c) };
                l.entries[i].aepoch += 1;
                Self::queue(l, epoch, i, Level::Thumb);
            }
            self.status = format!("Adjustments pasted to {} frames.", idx.len());
            self.queue_view();
            self.mark_dirty();
            self.publish_adjust();
            self.refresh_all();
            return;
        }
        self.adjust_change(|a| *a = c, true);
    }

    pub fn set_before(&mut self, on: bool) {
        if let Some(l) = self.loaded.as_mut() {
            l.before = on;
            l.view = None;
        }
        self.queue_view();
        self.publish_adjust();
    }

    fn set_picking(&mut self, on: bool) {
        if let Some(l) = self.loaded.as_mut() {
            l.picking = on && l.selected.is_some();
            if l.picking {
                self.status = "Click something in the frame that should be grey or white.".into();
            }
        }
        self.publish_adjust();
        self.publish_flags();
    }

    /// The neutral picker: (fx, fy) is a point of the shown frame (fractions of its width and
    /// height); the colour keys are set so that it comes out grey.
    fn pick_neutral(&mut self, fx: f32, fy: f32) {
        let base = self.panel_adjust();
        let Some(l) = self.loaded.as_mut() else { return };
        l.picking = false;
        let Some(i) = l.selected else { return };
        if !(0.0..=1.0).contains(&fx) || !(0.0..=1.0).contains(&fy) {
            self.publish_adjust();
            return;
        }
        let b = l.entries[i].bx;
        let (sx, sy) = Self::orient_of(l, i).source_frac(fx as f64, fy as f64);
        let line = b.first_line + ((sx * b.lines() as f64) as usize).min(b.lines() - 1);
        let px = b.first_px + ((sy * b.pixels() as f64) as usize).min(b.pixels() - 1);
        let ctx = l.ctx.clone();
        let kodak = if Self::want_kodak(l) { Self::balance_for(l, i) } else { None };
        // The keys must be found in the rendering shown: not while Kodak colour is on its way.
        if Self::want_kodak(l) && kodak.is_none() && b.include && l.bal_err.is_none() {
            self.status = "Kodak colour is still being prepared; pick again in a moment.".into();
            self.publish_adjust();
            self.publish_flags();
            return;
        }
        let (p, dom) = match (&kodak, &ctx.kd) {
            (Some((_, bal)), Some(kd)) => (kd.sample(&ctx.roll, &ctx.render, bal, &b, line, px), kd.adjust_domain()),
            _ => (export::sample_plain(&ctx.roll, &ctx.render, &b, line, px), Domain::plain(&ctx.render)),
        };
        match p {
            Ok(p) => {
                let n = base.neutral_at(p, &dom);
                eprintln!("[adjust] neutral picked at line {line} px {px}: values {p:?} -> keys {} {} {}", n.red, n.green, n.blue);
                self.status = "Colour set from the picked point.".into();
                self.adjust_change(|a| (a.red, a.green, a.blue) = (n.red, n.green, n.blue), true);
            }
            Err(e) => {
                self.status = format!("Could not pick the colour: {e}");
                self.publish_adjust();
            }
        }
        self.publish_flags();
    }
}

/// How near (curve grid units, 0..255) a press must be to grab a curve point.
const CURVE_GRAB: f32 = 10.0;

/// A grading hue as a display colour (the saturation slider's track end).
fn hue_colour(hue: i16) -> slint::Color {
    let h = (hue.rem_euclid(360) as f32) / 60.0;
    let (s, v) = (0.55f32, 0.8f32);
    let c = v * s;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = v - c;
    let u = |f: f32| ((f + m) * 255.0).round() as u8;
    slint::Color::from_rgb_u8(u(r), u(g), u(b))
}

/// A histogram as a filled path in the graph's 1000 x 1000 box (y down), scaled to its highest
/// bin apart from the two end bins (clipped tones pile up there and would flatten the rest).
fn hist_path(bins: &[u32; HIST_BINS]) -> String {
    let top = bins[1..HIST_BINS - 1].iter().copied().max().unwrap_or(0).max(1) as f32;
    let mut s = String::with_capacity(HIST_BINS * 24);
    s.push_str("M 0 1000 ");
    for (i, &b) in bins.iter().enumerate() {
        let h = (b as f32 / top).min(1.0) * 950.0;
        let (x0, x1) = (i as f32 * 1000.0 / HIST_BINS as f32, (i + 1) as f32 * 1000.0 / HIST_BINS as f32);
        s.push_str(&format!("L {x0:.1} {:.1} L {x1:.1} {:.1} ", 1000.0 - h, 1000.0 - h));
    }
    s.push_str("L 1000 1000 Z");
    s
}

/// Opens `path` (a picked roll file), after the unsaved-edits prompt if needed.
fn open_asking(u: &Rc<RefCell<RollUi>>, path: String) {
    let mut r = u.borrow_mut();
    if r.ask_leave(Leave::Open(path.clone())) {
        r.open(&path);
    }
}

/// Wires the Roll screen into the window. `cfg_dir`: the per-user config folder (recent.toml);
/// `recent`: the start view's list as shown, updated when a roll opens. Returns the shared state
/// and the timer that drains the result queue (keep both alive).
pub fn install(win: &AppWindow, cfg_dir: Option<PathBuf>, recent: Rc<RefCell<Vec<crate::recent::Recent>>>) -> (Rc<RefCell<RollUi>>, slint::Timer) {
    let ui = Rc::new(RefCell::new(RollUi::new(win, cfg_dir, recent)));
    let g = win.global::<RollState>();
    macro_rules! hook {
        ($on:ident, |$ui:ident $(, $a:ident)*| $body:expr) => {{
            let u = ui.clone();
            g.$on(move |$($a),*| {
                let mut $ui = u.borrow_mut();
                $body
            });
        }};
    }
    {
        let u = ui.clone();
        g.on_open(move |p| open_asking(&u, p.into()));
    }
    hook!(on_save, |r| {
        let _ = r.save();
    });
    {
        // Open roll...: the system folder picker, asynchronously so the event pumps keep running
        // (a scan's events must never back up behind a modal dialog).
        let u = ui.clone();
        let g2 = win.as_weak();
        g.on_browse(move || {
            let u = u.clone();
            let start = g2
                .upgrade()
                .map(|w| w.global::<RollState>().get_path().to_string())
                .filter(|p| !p.trim().is_empty())
                .and_then(|p| Path::new(p.trim()).parent().map(Path::to_path_buf));
            // A packed roll (.fx35): the file picker with its filter.
            let picked = async move {
                let mut d = rfd::AsyncFileDialog::new().set_title("Open a scanned roll").add_filter("Scanned roll (.fx35)", &[repak_lab::pack::EXT]);
                if let Some(s) = start.filter(|s| s.is_dir()) {
                    d = d.set_directory(s);
                }
                if let Some(f) = d.pick_file().await {
                    open_asking(&u, f.path().to_string_lossy().into_owned());
                }
            };
            if let Err(e) = slint::spawn_local(picked) {
                eprintln!("[roll] file picker: {e}");
            }
        });
    }
    hook!(on_remove, |r| r.remove());
    hook!(on_rotate, |r, cw| r.orient_change(|o| o.rotated(cw)));
    hook!(on_mirror, |r| r.orient_change(|o| o.mirrored()));
    hook!(on_reset_auto, |r| r.reset_auto());
    // The frame view zoomed in past its fit: render at full resolution (and back at fit).
    hook!(on_request_full, |r, on| {
        if r.loaded.as_ref().is_some_and(|l| l.zoom_full != on) {
            r.set_zoom(on)
        }
    });
    hook!(on_select_frame, |r, i| r.select(usize::try_from(i).ok()));
    hook!(on_set_include, |r, i, on| r.set_include(i as usize, on));
    hook!(on_press, |r, x, y| r.press(x, y));
    hook!(on_drag_to, |r, x, y| r.drag_to(x, y));
    hook!(on_release, |r| r.release());
    hook!(on_hover, |r, x, y| r.hover(x, y));
    hook!(on_set_kodak, |r, on| r.set_kodak(on));
    hook!(on_set_ir, |r, on| r.set_ir(on));
    hook!(on_adjust, |r, k, v| r.set_adjust(k.max(0) as usize, v, false));
    hook!(on_adjust_done, |r, k, v| r.set_adjust(k.max(0) as usize, v, true));
    hook!(on_adjust_reset_all, |r| r.adjust_reset_all());
    hook!(on_adjust_copy, |r| r.adjust_copy());
    hook!(on_adjust_paste, |r| r.adjust_paste());
    hook!(on_adjust_mode, |r| r.set_picking(false));
    hook!(on_set_before, |r, on| r.set_before(on));
    hook!(on_set_picking, |r, on| r.set_picking(on));
    hook!(on_pick_neutral_at, |r, fx, fy| r.pick_neutral(fx, fy));
    hook!(on_curve_select, |r, ch| r.curve_select(ch.max(0) as usize));
    hook!(on_curve_press, |r, x, y| r.curve_press(x, y));
    hook!(on_curve_drag, |r, x, y| r.curve_drag(x, y));
    hook!(on_curve_release, |r| r.curve_release());
    hook!(on_curve_double, |r, x, y| r.curve_double(x, y));
    hook!(on_curve_reset, |r| r.curve_reset());
    hook!(on_grade_select, |r, z| r.grade_select(z.max(0) as usize));
    hook!(on_tone_pick, |r, i| r.tone_pick(i.max(0) as usize));
    hook!(on_film_filter, |r, q| r.film_filter(&q));
    hook!(on_film_pick, |r, i| r.film_pick(i.max(0) as usize));
    hook!(on_sheet_click, |r, i, ctrl, shift| r.sheet_click(i.max(0) as usize, ctrl, shift));
    hook!(on_sheet_all, |r| r.sheet_all());
    hook!(on_sheet_open, |r, i| r.sheet_open(i.max(0) as usize));
    hook!(on_sheet_visible, |r, a, b| r.sheet_visible(a, b));
    hook!(on_sheet_use, |r, on| r.sheet_use(on));
    hook!(on_sheet_move, |r, before| r.sheet_move(before.max(0) as usize));
    hook!(on_set_order, |r, m| r.set_order(m));
    hook!(on_set_format, |r, k| r.set_format(k.max(0) as usize));
    hook!(on_set_even_light, |r, on| r.set_even_light(on));
    hook!(on_export_start, |r| r.start_export());
    hook!(on_export_cancel, |r| r.cancel_export());
    hook!(on_export_clash, |r, a| r.export_clash(a));
    hook!(on_export_refresh, |r| r.export_refresh());
    hook!(on_print_paper_filter, |r, q| r.print_paper_filter(&q));
    hook!(on_print_paper_pick, |r, i| r.print_paper_pick(i.max(0) as usize));
    {
        // Export folder: the system folder picker, as Open roll...
        let g2 = win.as_weak();
        g.on_export_browse(move || {
            let g3 = g2.clone();
            let start = g2.upgrade().map(|w| w.global::<RollState>().get_export_dest().to_string()).and_then(|p| {
                let p = PathBuf::from(p.trim());
                p.ancestors().find(|a| a.is_dir()).map(Path::to_path_buf)
            });
            let picked = async move {
                let mut d = rfd::AsyncFileDialog::new().set_title("Folder for the exported files");
                if let Some(s) = start {
                    d = d.set_directory(s);
                }
                if let Some(f) = d.pick_folder().await
                    && let Some(w) = g3.upgrade()
                {
                    w.global::<RollState>().set_export_dest(f.path().to_string_lossy().as_ref().into());
                }
            };
            if let Err(e) = slint::spawn_local(picked) {
                eprintln!("[export] folder picker: {e}");
            }
        });
    }

    let timer = slint::Timer::default();
    let u = ui.clone();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(50), move || {
        let mut r = u.borrow_mut();
        r.poll_balance();
        r.poll_print_preview();
        let mut any = false;
        for _ in 0..MSGS_PER_TICK {
            match r.rx.try_recv() {
                Ok(m) => {
                    any = true;
                    r.on_msg(m);
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        if any {
            r.publish_flags();
        } else if r.opening.is_some() {
            r.publish_progress();
        }
    });
    (ui, timer)
}

#[cfg(test)]
mod orient_tests {
    use super::*;

    /// A new roll reads "standard orientation" (seen on hardware: the old text called a roll fed
    /// as Kodak says "upside down"); the words describe the user's change from it.
    #[test]
    fn orientation_words_are_relative_to_the_standard() {
        let fwd = Orient::STANDARD;
        assert_eq!(orient_text(Orient::STANDARD, fwd), "standard orientation");
        assert_eq!(orient_text(Orient::STANDARD.rotated(true).rotated(true), fwd), "turned 180\u{b0}");
        assert_eq!(orient_text(Orient::STANDARD.rotated(true), fwd), "turned right");
        assert_eq!(orient_text(Orient::STANDARD.mirrored(), fwd), "flipped");
        // A roll read backward opens in its own standard (STANDARD turned 180 degrees).
        let back = Orient::standard(true);
        assert_eq!(orient_text(back, back), "standard orientation");
        assert_eq!(orient_text(Orient::STANDARD, back), "turned 180\u{b0}");
    }
}
