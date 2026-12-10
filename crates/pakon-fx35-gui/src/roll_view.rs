//! The Roll screen's logic (docs/design/gui.md §3, §4.3, §4.6): opens a scan folder without a
//! device, shows the strip overview with the frame boxes, edits boxes and orientation, keeps the
//! edits in the roll folder (`edits.txt`; `frames.txt` is only read; `strip.raw` is only read),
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

use pakon_fx35::adjust::{Adjust, CONTROLS, Domain};
use pakon_fx35::colour::Render;
use pakon_fx35::ir::Cleaner;
use pakon_fx35::roll::{self, Edits, FilmChoice, FrameBox, OpenOpts, Orient, Origin, Roll};
use pakon_fx35::session::scan::display_lut8;
use slint::{ComponentHandle, Image, ModelRc, Rgb8Pixel, SharedPixelBuffer, SharedString, VecModel};

use crate::boxes::{self, Grab, Limits};
use crate::export::{self, Bal, ExportJob, ExportResult, Kd};
use crate::{AppWindow, BoxItem, FrameItem, RollState, TileItem};

/// Quiet time after the last box edit before the roll balance is made again.
const BALANCE_DEBOUNCE: Duration = Duration::from_millis(500);

/// Overview columns per tile image (tiles stay far below the 4096 px texture limit).
const TILE_COLS: usize = 1024;
/// Overview screen pixels per overview column.
const OV_SCALE: f32 = 0.5;
/// Pointer tolerance for grabbing a box edge, screen pixels.
const GRAB_PX: f64 = 6.0;
/// Messages handled per timer tick, and the result queue's size.
const MSGS_PER_TICK: usize = 64;
const QUEUE: usize = 256;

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
    dx: Option<Vec<pakon_fx35::dxframes::Entry>>,
    /// The roll was read backward: shown and exported in film order (reversed).
    backward: bool,
    /// The last view's image before the adjustments, keyed by (entry, box epoch, balance
    /// generation, scale, IR): one entry, so slider moves re-run only the adjustments.
    prepared: Mutex<Option<(PrepKey, Arc<Prep>)>>,
}

type PrepKey = (u64, u64, u64, usize, bool);

/// A frame image before the adjustments: Kodak's 12 bits after balance and falloff, or the plain
/// display values; not turned.
enum Prep {
    Kodak(pakon_fx35::render::Image12),
    Plain(usize, usize, Vec<f32>),
}

/// Kodak's film frame label of every box (`DX_ERROR` without DX), from the boxes as they are
/// now: TLB names frames after they are placed, so a moved or added box is named the same way.
fn film_labels(ctx: &Ctx, boxes: &[FrameBox]) -> Vec<String> {
    use pakon_fx35::dxframes;
    let spans: Vec<(usize, usize)> = boxes.iter().map(|b| (b.first_line, b.last_line)).collect();
    match &ctx.dx {
        Some(list) => dxframes::assign(&spans, list).into_iter().map(dxframes::label).collect(),
        None => vec![dxframes::NO_DX.to_string(); boxes.len()],
    }
}

struct Opened {
    epoch: u64,
    ctx: Arc<Ctx>,
    edits: Edits,
    auto: Vec<FrameBox>,
    cols: usize,
    rows: usize,
    bin: usize,
    note: String,
}

enum Msg {
    Opened(Box<Opened>),
    OpenFailed { epoch: u64, err: String },
    /// Overview tile: `col0` is its first column as drawn (mirrored rolls count from the strip's
    /// end), the image already in display order.
    Tile { epoch: u64, col0: usize, cols: usize, buf: SharedPixelBuffer<Rgb8Pixel> },
    /// `gen` 0: plain rendering; else Kodak's rendering with the roll balance of that generation.
    /// `aepoch`: the frame's adjustment generation the image was made with; `adj` the settings.
    Frame { epoch: u64, uid: u64, bepoch: u64, aepoch: u64, adj: Adjust, level: Level, bgen: u64, buf: SharedPixelBuffer<Rgb8Pixel> },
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
                        .frame_x(&job.bx, &ctx.render, scale, patch.as_deref(), &Adjust::NONE)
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
        let res = prep.map(|p| match (&*p, &ctx.kd) {
            (Prep::Kodak(img), Some(kd)) => kd.finish(img.clone(), job.orient, &job.adjust, scale),
            (Prep::Plain(w, h, x), _) => export::plain_finish(&ctx.render, *w, *h, x.clone(), job.orient, &job.adjust, scale),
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
            Ok(img) => Msg::Frame {
                epoch: job.epoch,
                uid: job.uid,
                bepoch: job.bepoch,
                aepoch: job.aepoch,
                adj: job.adjust,
                level: job.level,
                bgen,
                buf: SharedPixelBuffer::clone_from_slice(&img.rgb, img.w as u32, img.h as u32),
            },
            Err(e) => Msg::FrameFailed { epoch: job.epoch, err: e },
        };
        if tx.send(msg).is_err() {
            return;
        }
    }
}

// ---- opening -----------------------------------------------------------------------------

fn open_roll(dir: &Path, epoch: u64, tx: &SyncSender<Msg>, done: &AtomicUsize, total: &AtomicUsize) -> Result<(), String> {
    let t0 = Instant::now();
    let roll = Roll::open(dir, &OpenOpts::default()).map_err(|e| e.to_string())?;
    total.store(roll.reg_lines, Ordering::Relaxed);
    let a = roll.analyse(Some(done)).map_err(|e| e.to_string())?;
    let found = Edits::from_framing(&a.framing);
    let txt = read_frames_txt_or_none(dir);
    // The UI says only where the boxes come from; the framing comparison goes to the log.
    let auto = match &txt {
        Some(t) => {
            let same = t.len() == found.boxes.len() && t.iter().zip(&found.boxes).all(|(a, b)| a.same_geometry(b));
            eprintln!(
                "[roll] boxes from frames.txt ({} frames; the library's framing gives {})",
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
    let backward = dx.as_deref().is_some_and(pakon_fx35::dxframes::descending);
    let (edits, note) = match roll::read_edits(dir).map_err(|e| e.to_string())? {
        Some(e) => (e, "Frame boxes: edited by you".to_string()),
        None => (
            Edits {
                roll_orient: Orient::standard(backward),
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
    let (ir, ir_err) = match Cleaner::open(dir, roll.fmt.pixels) {
        Ok(c) => (c, None),
        Err(e) => {
            eprintln!("[roll] IR plane: {e}");
            (None, Some(e.to_string()))
        }
    };
    let ctx = Arc::new(Ctx { roll, render: a.render, kd, kd_err, ir, ir_err, dx, backward, prepared: Mutex::new(None) });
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
    })))?;
    // Overview tiles from the binned columns with the roll's display fit, in display order: a
    // roll read backward is drawn mirrored (film order left to right, boxes::Axis), each tile
    // made from the columns counted from the strip's end.
    let lut = display_lut8();
    let mirror = ctx.backward;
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
                let q = |x: f32| lut[(x * 4095.0).round().clamp(0.0, 4095.0) as usize];
                *o = Rgb8Pixel { r: q(v[0]), g: q(v[1]), b: q(v[2]) };
            }
        }
        send(Msg::Tile { epoch, col0, cols: n, buf })?;
    }
    Ok(())
}

fn read_frames_txt_or_none(dir: &Path) -> Option<Vec<FrameBox>> {
    roll::read_frames_txt(dir)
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
    add_mode: bool,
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
    /// The film choice of this roll (saved in edits.txt) and the picker's filter text.
    film: FilmChoice,
    film_query: String,
    /// Dust and scratch removal (IR) chosen for this roll (saved in edits.txt; used only when
    /// the roll has an IR plane).
    ir_on: bool,
    /// The roll's adjustments (frames without their own), the view shown without adjustments
    /// (before/after), the copied settings, and the neutral picker waiting for a click.
    roll_adjust: Adjust,
    before: bool,
    clip: Option<Adjust>,
    picking: bool,
    /// Overview tiles as made (strip rows top to bottom, display columns), and whether the
    /// tiles on screen are drawn upside down (they follow `roll_orient`, `Orient::flips_rows`).
    tile_src: Vec<(usize, usize, SharedPixelBuffer<Rgb8Pixel>)>,
    tiles_flipped: bool,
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
    fn new(win: &AppWindow) -> RollUi {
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
        };
        let g = win.global::<RollState>();
        g.set_tiles(ModelRc::from(ui.tiles.clone()));
        g.set_boxes(ModelRc::from(ui.boxes.clone()));
        g.set_frames(ModelRc::from(ui.frames.clone()));
        ui.publish_flags();
        ui
    }

    /// Starts opening `dir` (replaces the roll on show; the previous roll's threads stop).
    pub fn open(&mut self, dir: &str) {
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
            if let Err(err) = open_roll(&dir, epoch, &tx, &done, &total) {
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

    fn run_script(&mut self) {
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
                "drag" => {
                    self.press(x(num(1)), 40.0);
                    self.drag_to(x(num(2)), 40.0);
                    self.release();
                }
                // sdrag:U0:U1 / sadd:U: as drag / add, at overview positions as drawn (strip-line
                // units from the overview's left edge; differs from drag/add on mirrored rolls).
                "sdrag" => {
                    self.press(num(1) / bin * OV_SCALE, 40.0);
                    self.drag_to(num(2) / bin * OV_SCALE, 40.0);
                    self.release();
                }
                "sadd" => {
                    self.toggle_add();
                    self.press(num(1) / bin * OV_SCALE, 40.0);
                }
                "nudge" => self.nudge(num(1) as i32, num(2) as i32, p.get(3) == Some(&"resize")),
                "rotate" => self.orient_change(|o| o.rotated(p.get(1) == Some(&"cw"))),
                "mirror" => self.orient_change(|o| o.mirrored()),
                "thisonly" => {
                    if let Some(w) = self.win.upgrade() {
                        w.global::<RollState>().set_this_only(true);
                    }
                }
                "remove" => self.remove(),
                "add" => {
                    self.toggle_add();
                    self.press(x(num(1)), 40.0);
                }
                "include" => self.set_include(num(1) as usize, num(2) != 0.0),
                "reset" => self.reset_auto(),
                "ir" => self.set_ir(num(1) != 0.0),
                // Adjustments: adj:KEY:VALUE (released), adjmode:frame|roll, before:0|1,
                // pick:FX:FY (fractions of the shown frame), copy, paste, adjreset.
                "adj" => match CONTROLS.iter().position(|c| Some(&c.key) == p.get(1)) {
                    Some(k) => self.set_adjust(k, num(2), true),
                    None => eprintln!("[roll] unknown adjustment {:?}", p.get(1)),
                },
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
                other => eprintln!("[roll] unknown script action {other:?}"),
            }
        }
    }

    fn publish_flags(&self) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        let l = self.loaded.as_ref();
        g.set_has_roll(l.is_some());
        g.set_has_selection(l.is_some_and(|l| l.selected.is_some()));
        g.set_add_mode(l.is_some_and(|l| l.add_mode));
        g.set_zoom_full(l.is_some_and(|l| l.zoom_full));
        g.set_kodak_available(l.is_some_and(|l| l.ctx.kd.is_some()));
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
        g.set_film_items(ModelRc::new(VecModel::from(items.into_iter().map(SharedString::from).collect::<Vec<_>>())));
        g.set_film_current(cur);
        g.set_film_note(note.into());
        g.set_status(self.status.clone().into());
        let progress = match self.opening {
            Some(_) => {
                let t = self.total.load(Ordering::Relaxed).max(1);
                (self.done.load(Ordering::Relaxed) as f32 / t as f32).min(1.0)
            }
            None => -1.0,
        };
        g.set_progress(progress);
        if let Some(l) = l {
            let (w, h) = (l.cols as f32 * OV_SCALE, l.rows as f32 * OV_SCALE);
            g.set_ov_width(w);
            g.set_ov_height(h);
            let name = l.dir.file_name().map_or_else(|| l.dir.display().to_string(), |n| n.to_string_lossy().into_owned());
            let n = l.entries.len();
            g.set_info(
                format!(
                    "{name}\n{}, {n} frame{}, {} marked Use\n{}\nRoll: {}",
                    l.ctx.roll.mode.res.name(),
                    if n == 1 { "" } else { "s" },
                    l.entries.iter().filter(|e| e.bx.include).count(),
                    l.note,
                    orient_text(l.roll_orient, Orient::standard(l.ctx.backward)),
                )
                .into(),
            );
        } else {
            g.set_info("".into());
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
        let boxes: Vec<FrameBox> = l.entries.iter().map(|e| e.bx).collect();
        film_labels(&l.ctx, &boxes).into_iter().nth(i)
    }

    fn frame_item(l: &Loaded, i: usize) -> FrameItem {
        let e = &l.entries[i];
        let thumb = match (Self::want_kodak(l), &e.thumb_k) {
            (true, Some((_, k))) => Some(k.clone()),
            _ => e.thumb_p.clone(),
        };
        let label = match Self::film_of(l, i) {
            Some(f) => format!("{}  \u{b7}  film {f}", i + 1),
            None => format!("{}", i + 1),
        };
        FrameItem {
            has_thumb: thumb.is_some(),
            thumb: thumb.unwrap_or_default(),
            label: label.into(),
            info: "".into(),
            selected: l.selected == Some(i),
            include: e.bx.include,
        }
    }

    /// Box and frame-list rows (in place when the count is unchanged, so no element a click is
    /// running in gets replaced).
    fn refresh_rows(&self) {
        let Some(l) = &self.loaded else { return };
        let n = l.entries.len();
        let bi: Vec<BoxItem> = (0..n).map(|i| Self::box_item(l, i)).collect();
        let fi: Vec<FrameItem> = (0..n).map(|i| Self::frame_item(l, i)).collect();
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

    fn refresh_all(&self) {
        self.refresh_rows();
        self.publish_flags();
    }

    fn orient_of(l: &Loaded, i: usize) -> Orient {
        l.entries[i].bx.orient.unwrap_or(l.roll_orient)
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
        l.pool.push(Job {
            adjust,
            aepoch: e.aepoch,
            kodak,
            prio: if level == Level::Thumb { 1 } else { 0 },
            seq: if level == Level::Thumb { i as u64 } else { l.seq },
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
        self.save();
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
                    let img = c.img.clone();
                    l.entries[i].shown_aepoch = l.entries[i].aepoch;
                    self.show_view(i, level, bgen, adj, img);
                    return;
                }
            }
            Self::queue(l, epoch, i, level);
        }
    }

    /// Shows a finished view of frame `i` in the main frame.
    fn show_view(&mut self, i: usize, level: Level, bgen: u64, adj: Adjust, img: Image) {
        let Some(l) = self.loaded.as_mut() else { return };
        let e = &l.entries[i];
        let (uid, bepoch) = (e.uid, e.epoch);
        if level == Level::Screen {
            l.cache.retain(|c| !(c.uid == uid && c.bepoch == bepoch && c.bgen == bgen && c.adj == adj));
            l.cache.push(Cached { uid, bepoch, bgen, adj, img: img.clone() });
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
            orient_text(Self::orient_of(l, i), Orient::standard(l.ctx.backward)),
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
            g.set_view_ready(true);
            g.set_view_note(note.into());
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
        let name = |p: u8, g: u8| crate::films::describe(&kd.table, p, g).unwrap_or_else(|| format!("code {p}-{g}"));
        let scan = match kd.scan_code() {
            Some((p, g)) => format!("Read from scan: {}", name(p as u8, g as u8)),
            None => "Read from scan (none found)".to_string(),
        };
        let unknown = "Unknown (no film code)".to_string();
        let other = "Other colour negative film".to_string();
        let shown = crate::films::filter(&kd.films, &l.film_query);
        let mut items = vec![scan.clone(), unknown.clone(), other.clone()];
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
                let shown = crate::films::filter(&kd.films, &l.film_query);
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
            self.save();
            self.geometry_changed();
            if let Some(l) = self.loaded.as_mut() {
                l.bal_due = Some(Instant::now());
            }
        }
        self.publish_flags();
    }

    fn save(&mut self) {
        let Some(l) = &self.loaded else { return };
        let e = Edits {
            roll_orient: l.roll_orient,
            boxes: l.entries.iter().map(|e| e.bx).collect(),
            film: l.film,
            ir_clean: l.ir_on,
            roll_adjust: l.roll_adjust,
        };
        self.status = match roll::write_edits(&l.dir, &e) {
            Ok(()) => "Changes saved.".into(),
            Err(err) => format!("Changes not saved: {err}"),
        };
    }

    /// Film order, keeping the selection on the same box.
    fn resort(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        Self::film_sort(l);
    }

    /// Entries in film order: along the strip, reversed when the roll was read backward (DX
    /// numbers falling along the strip). Presentation only: each entry keeps its own box and
    /// edits; the selection stays on the same box.
    fn film_sort(l: &mut Loaded) {
        let sel = l.selected.map(|i| l.entries[i].uid);
        l.entries.sort_by_key(|e| (e.bx.first_line, e.bx.first_px));
        if l.ctx.backward {
            l.entries.reverse();
        }
        l.selected = sel.and_then(|u| l.entries.iter().position(|e| e.uid == u));
    }

    /// File stem of every entry (display order): `frame_<DX label>`, else `frame_NN` by scan
    /// order, a counter on repeats (pakon_fx35::dxframes::naming).
    fn stems(l: &Loaded) -> Vec<String> {
        let mut scan: Vec<usize> = (0..l.entries.len()).collect();
        scan.sort_by_key(|&i| (l.entries[i].bx.first_line, l.entries[i].bx.first_px));
        let spans: Vec<(usize, usize)> = scan.iter().map(|&i| (l.entries[i].bx.first_line, l.entries[i].bx.last_line)).collect();
        let n = pakon_fx35::dxframes::naming(l.ctx.dx.as_deref(), &spans);
        let mut out = vec![String::new(); l.entries.len()];
        for (k, &i) in scan.iter().enumerate() {
            out[i] = n.stems[k].clone();
        }
        out
    }

    fn select(&mut self, i: Option<usize>) {
        if let Some(l) = self.loaded.as_mut() {
            let i = i.filter(|&i| i < l.entries.len());
            if l.selected != i {
                l.selected = i;
                l.view = None;
                l.picking = false;
            }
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
            mirror: l.ctx.backward,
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
        if l.add_mode {
            l.add_mode = false;
            let lim = Self::limits(l);
            let b = boxes::new_box(line.max(0.0) as usize, l.ctx.roll.fmt.length, lim);
            let uid = self.next_uid;
            self.next_uid += 1;
            l.entries.push(Entry::new(uid, b));
            l.selected = Some(l.entries.len() - 1);
            self.resort();
            self.finish_edit(true);
            return;
        }
        let bxs: Vec<FrameBox> = l.entries.iter().map(|e| e.bx).collect();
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
            Some(d) => boxes::cursor_for(Some(ax.shown(d.grab)), false),
            None => {
                let (line, px) = Self::to_strip(l, x, y);
                let tol = GRAB_PX * l.bin as f64 / OV_SCALE as f64;
                let bxs: Vec<FrameBox> = l.entries.iter().map(|e| e.bx).collect();
                boxes::cursor_for(boxes::hit(&bxs, line, px, tol, tol).map(|h| ax.shown(h.1)), l.add_mode)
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
        l.view = None;
        if let Some(win) = self.win.upgrade() {
            win.global::<RollState>().set_view_ready(false);
        }
        self.geometry_changed();
        self.save();
        self.refresh_all();
    }

    /// After a box was added: save, thumbnail the selected box.
    fn finish_edit(&mut self, _added: bool) {
        let sel = self.loaded.as_ref().and_then(|l| l.selected);
        self.finish_edit_idx(sel.into_iter().collect());
    }

    fn finish_edit_idx(&mut self, idx: Vec<usize>) {
        self.geometry_changed();
        self.touched(&idx);
        self.save();
        self.refresh_all();
    }

    fn toggle_add(&mut self) {
        if let Some(l) = self.loaded.as_mut() {
            l.add_mode = !l.add_mode;
        }
        self.publish_flags();
    }

    fn set_include(&mut self, i: usize, on: bool) {
        let Some(l) = self.loaded.as_mut() else { return };
        if let Some(e) = l.entries.get_mut(i) {
            e.bx.include = on;
        }
        self.geometry_changed();
        self.queue_view();
        self.save();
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
        self.save();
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
        l.roll_orient = Orient::standard(l.ctx.backward);
        l.selected = if l.entries.is_empty() { None } else { Some(0) };
        l.view = None;
        for i in 0..l.entries.len() {
            Self::queue(l, epoch, i, Level::Thumb);
        }
        self.geometry_changed();
        self.sync_tiles();
        self.queue_view();
        self.save();
        self.refresh_all();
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
        if !(tiff || jpeg || png) {
            return say("Choose at least one file type.", true);
        }
        let dest = g.get_export_dest().to_string();
        if dest.trim().is_empty() {
            return say("Choose a folder for the files.", true);
        }
        let selected_only = g.get_export_selected();
        let frames: Vec<(usize, FrameBox, Orient)> = l
            .entries
            .iter()
            .enumerate()
            .filter(|(i, e)| if selected_only { l.selected == Some(*i) } else { e.bx.include })
            .map(|(i, e)| (i, e.bx, Self::orient_of(l, i)))
            .collect();
        if frames.is_empty() {
            return say(if selected_only { "Select a frame first." } else { "No frame is marked Use." }, true);
        }
        let stems = Self::stems(l);
        let names: Vec<String> = frames.iter().map(|(i, _, _)| stems[*i].clone()).collect();
        let mut included: Vec<FrameBox> = l.entries.iter().filter(|e| e.bx.include).map(|e| e.bx).collect();
        // The roll balance sees the frames in scan order whatever the display order.
        included.sort_by_key(|b| (b.first_line, b.first_px));
        let job = ExportJob {
            names,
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
            Msg::Frame { epoch, uid, bepoch, aepoch, adj, level, bgen, buf } if epoch == self.epoch => {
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
                    if aepoch < l.entries[i].shown_aepoch {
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
                        self.show_view(i, Level::Thumb, bgen, adj, img);
                    }
                    self.refresh_rows();
                } else if l.selected == Some(i) && (level == Level::Full) == l.zoom_full && bgen == cur {
                    self.show_view(i, level, bgen, adj, img);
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
            add_mode: false,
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
            tile_src: Vec::new(),
            tiles_flipped: o.edits.roll_orient.flips_rows(),
        };
        if let Some(e) = &l.ctx.ir_err {
            l.note.push_str(&format!("\nDust removal not available: {e}"));
        }
        if let Some(e) = &l.ctx.kd_err {
            eprintln!("[roll] Kodak data: {e}");
        }
        Self::film_sort(&mut l);
        l.selected = sel;
        for i in 0..l.entries.len() {
            Self::queue(&mut l, epoch, i, Level::Thumb);
        }
        self.loaded = Some(l);
        if let Some(win) = self.win.upgrade() {
            let g = win.global::<RollState>();
            g.set_export_dest(self.loaded.as_ref().map_or_else(String::new, |l| l.dir.join("export").to_string_lossy().into_owned()).into());
            g.set_export_text("".into());
        }
        self.queue_view();
        self.refresh_all();
        self.publish_adjust();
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
            self.save();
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

    fn adjust_paste(&mut self) {
        let Some(c) = self.loaded.as_ref().and_then(|l| l.clip) else { return };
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

/// Wires the Roll screen into the window. Returns the shared state and the timer that drains the
/// result queue (keep both alive).
pub fn install(win: &AppWindow) -> (Rc<RefCell<RollUi>>, slint::Timer) {
    let ui = Rc::new(RefCell::new(RollUi::new(win)));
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
    hook!(on_open, |r, p| r.open(&p));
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
            let picked = async move {
                let mut d = rfd::AsyncFileDialog::new().set_title("Open a scanned roll");
                if let Some(s) = start.filter(|s| s.is_dir()) {
                    d = d.set_directory(s);
                }
                if let Some(f) = d.pick_folder().await {
                    u.borrow_mut().open(&f.path().to_string_lossy());
                }
            };
            if let Err(e) = slint::spawn_local(picked) {
                eprintln!("[roll] folder picker: {e}");
            }
        });
    }
    hook!(on_toggle_add, |r| r.toggle_add());
    hook!(on_remove, |r| r.remove());
    hook!(on_rotate, |r, cw| r.orient_change(|o| o.rotated(cw)));
    hook!(on_mirror, |r| r.orient_change(|o| o.mirrored()));
    hook!(on_reset_auto, |r| r.reset_auto());
    hook!(on_toggle_zoom, |r| {
        let full = !r.loaded.as_ref().is_some_and(|l| l.zoom_full);
        r.set_zoom(full)
    });
    hook!(on_select_frame, |r, i| r.select(usize::try_from(i).ok()));
    hook!(on_set_include, |r, i, on| r.set_include(i as usize, on));
    hook!(on_press, |r, x, y| r.press(x, y));
    hook!(on_drag_to, |r, x, y| r.drag_to(x, y));
    hook!(on_release, |r| r.release());
    hook!(on_hover, |r, x, y| r.hover(x, y));
    hook!(on_nudge, |r, dx, dy, resize| r.nudge(dx, dy, resize));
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
    hook!(on_film_filter, |r, q| r.film_filter(&q));
    hook!(on_film_pick, |r, i| r.film_pick(i.max(0) as usize));
    hook!(on_export_start, |r| r.start_export());
    hook!(on_export_cancel, |r| r.cancel_export());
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
        if any || r.opening.is_some() {
            r.publish_flags();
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
