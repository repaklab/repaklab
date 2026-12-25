//! The Roll screen's logic (docs/design/gui.md §3, §4.3, §4.6): opens a packed roll without a
//! device, shows the strip overview with the frame boxes, edits boxes and orientation, keeps the
//! edits in the roll file (`edits.toml`; `frames.toml` is only read; `strip.raw` is only read),
//! and renders thumbnails and the frame view on worker threads.
//!
//! The UI thread never reads the strip or renders: opening (one analysis pass) runs on its own
//! thread, frame images on a small pool with a priority queue (the frame on screen first, then
//! thumbnails in order). Results come back through a bounded channel that a timer drains; a
//! result is dropped when the box changed since the job was queued (epoch numbers).
//!
//! The `RollUi` methods are split by concern: `view` (what is published and queued for
//! rendering), `pointer` (box edits on the overview), `sheet` (contact sheet, order, format),
//! `adjust` (adjustment panel), `film` (the roll's film and its dialog), `export_ui` (export dialog), `results` (messages from the
//! threads), `script` (hidden script actions); `pool` and `open` are the worker side.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use repak_lab::adjust::{Adjust, CONTROLS, Curve, Domain, HIST_BINS, Histogram};
use repak_lab::colour::{Path as ColourPath, Render};
use repak_lab::frames::{Choice, Kind};
use repak_lab::ir::Cleaner;
use repak_lab::redeye::RedEyes;
use repak_lab::roll::edits::{Order, move_items};
use repak_lab::roll::{self, Edits, FilmChoice, FrameBox, OpenOpts, Orient, Origin, Roll};
use repak_lab::roll::to8;
use slint::{ComponentHandle, Image, ModelRc, Rgb8Pixel, SharedPixelBuffer, SharedString, VecModel};

use crate::boxes::{self, Grab, Limits};
use crate::export::{self, Bal, ExportJob, ExportResult, Kd};
use crate::film_defaults::{self, FilmDefaults, new_edits};
use crate::{AppWindow, BoxItem, CurvePoint, EyeMark, FilmBrand, FilmRow, FrameItem, RollState, TileItem};

mod adjust;
mod export_ui;
mod film;
mod levels;
mod open;
mod pointer;
mod pool;
mod rename;
mod results;
mod script;
mod sheet;
mod view;

use open::open_roll;
use pool::{Job, Pool};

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
    /// Kodak's rendering (colour negative, slides); `None` when not available.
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
    /// generation, scale, IR, noise reduction): one entry, so slider moves re-run only the
    /// adjustments.
    prepared: Mutex<Option<(PrepKey, Arc<Prep>)>>,
    /// The full-size planes the last noise reduction started from, keyed by (entry, box epoch,
    /// IR).
    planes: Mutex<Option<(PlanesKey, Arc<repak_lab::render::Image12>)>>,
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

type PrepKey = (u64, u64, u64, usize, bool, NoiseKey);
type PlanesKey = (u64, u64, bool);

/// The noise reduction an image was made with (all 0: none): the slider, the film speed whose
/// filter it is, and on B&W the channel the grey came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct NoiseKey {
    percent: i16,
    iso: u32,
    grey_from: i16,
}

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

/// The roll opened again with its edits in memory (another picture format).
struct Again {
    edits: Edits,
    /// `Loaded::auto_adjust`.
    auto_adjust: Option<Adjust>,
}

struct Opened {
    epoch: u64,
    ctx: Arc<Ctx>,
    edits: Edits,
    auto_adjust: Option<Adjust>,
    auto: Vec<FrameBox>,
    cols: usize,
    rows: usize,
    bin: usize,
    note: String,
    /// The detected picture format(s), in words (roll info).
    formats: String,
}

enum Msg {
    Opened(Box<Opened>),
    OpenFailed { epoch: u64, err: String },
    /// Overview tile: `col0` is its first column as drawn (mirrored rolls count from the strip's
    /// end), the image already in display order.
    Tile { epoch: u64, col0: usize, cols: usize, buf: SharedPixelBuffer<Rgb8Pixel> },
    /// `gen` 0: plain rendering; else Kodak's rendering with the roll balance of that generation.
    /// `aepoch`: the frame's adjustment generation the image was made with; `adj` the settings.
    /// `hist`: the tones the tone curve sees (views only). `adj` also holds the red eyes fixed in
    /// it.
    Frame { epoch: u64, uid: u64, bepoch: u64, aepoch: u64, adj: Box<(Adjust, RedEyes)>, level: Level, bgen: u64, buf: SharedPixelBuffer<Rgb8Pixel>, hist: Option<Arc<Histogram>> },
    FrameFailed { epoch: u64, err: String },
    /// Dust removal failed for a frame (it is shown as scanned).
    IrFailed { epoch: u64, err: String },
    Balance { epoch: u64, bgen: u64, result: Result<Arc<Bal>, String> },
    ExportProgress { epoch: u64, done: usize, total: usize, text: String },
    ExportDone { epoch: u64, result: Box<ExportResult> },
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

/// A finished screen-size view kept for re-showing (box, orientation, rendering, adjustments,
/// red eyes).
struct Cached {
    uid: u64,
    bepoch: u64,
    bgen: u64,
    adj: Adjust,
    eyes: RedEyes,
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
    /// The user's choice of rendering (Kodak when available); on slides saved in edits.toml.
    kodak_on: bool,
    /// Slides in Kodak's colour: with Kodak's automatic brightness (saved in edits.toml).
    slide_auto: bool,
    /// Colour negative in Kodak's colour: with Kodak's automatic tone (saved in edits.toml).
    kodak_tone: bool,
    /// Generation the roll balance should have (bumped by every edit of the set or geometry of
    /// the frames marked Use), the balance in hand, and the bookkeeping to make a new one.
    bal_gen: u64,
    bal: Option<(u64, Arc<Bal>)>,
    bal_due: Option<Instant>,
    bal_busy: bool,
    bal_tried: u64,
    bal_err: Option<String>,
    cache: Vec<Cached>,
    /// The film choice of this roll (saved in edits.toml).
    film: FilmChoice,
    /// Dust and scratch removal (IR) chosen for this roll (saved in edits.toml; used only when
    /// the roll has an IR plane).
    ir_on: bool,
    /// The roll's adjustments (frames without their own), the view shown without adjustments
    /// (before/after), the copied settings, and the neutral picker waiting for a click.
    roll_adjust: Adjust,
    /// The roll adjustments the app gave it (the film's default, else neutral): while they are
    /// still these, and no frame has its own, another film brings its default. `None`: saved
    /// with the roll by the user.
    auto_adjust: Option<Adjust>,
    before: bool,
    clip: Option<Adjust>,
    picking: bool,
    /// The red-eye tool waiting for clicks on the frame (a click marks or removes an eye).
    redeye: bool,
    /// The tones of the frame shown (uid, histogram as the tone curve sees them), the curve
    /// point being dragged, and the curve channel and grading zone the panel shows.
    hist: Option<(u64, Arc<Histogram>)>,
    curve_drag: Option<CurveDrag>,
    curve_ch: usize,
    zone: usize,
    /// The Levels panel while it is open.
    levels: Option<levels::LevelsUi>,
    /// Overview tiles as made (strip rows top to bottom, display columns), and whether the
    /// tiles on screen are drawn upside down (they follow `roll_orient`, `Orient::flips_rows`).
    tile_src: Vec<(usize, usize, SharedPixelBuffer<Rgb8Pixel>)>,
    tiles_flipped: bool,
    /// The frame order (saved in edits.toml; docs/design/gui.md §4.8), the picture format chosen
    /// (saved; a change opens the roll again), and the detected format in words.
    order: Order,
    format: Choice,
    formats: String,
    /// The roll's name (free text; empty: none), its saved scan time (edits.toml `scanned`) and
    /// the Rename dialog while it is open.
    name: String,
    scanned: Option<String>,
    rename: Option<rename::RenameUi>,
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
    /// The running export's folder (opened when it ends, with "Open folder when done").
    export_dir: Option<PathBuf>,
    /// An export waiting for the answer to "files already exist".
    pending_export: Option<ExportJob>,
    /// Edits not saved yet (Save button, the prompt before leaving the roll).
    dirty: bool,
    /// The action waiting for the unsaved-edits prompt.
    leave: Option<Leave>,
    /// The per-user config folder (recent.toml) and the start view's recent rolls as shown.
    cfg_dir: Option<PathBuf>,
    recent: Rc<RefCell<Vec<crate::recent::Recent>>>,
    /// The per-user config folder (films.toml; also in screenshot runs) and the default
    /// adjustments per film, read again when a roll opens.
    films_dir: Option<PathBuf>,
    defaults: FilmDefaults,
    /// The export dialog's Plain choice of before a slide roll set its own.
    plain8_kept: Option<bool>,
    /// When the print page preview is drawn again (debounced export-dialog changes).
    preview_due: Option<Instant>,
    /// The "Choose film" dialog while it is open.
    film_dialog: Option<film::FilmDialog>,
    /// List models, set once and updated in place when their content changes (a new model would
    /// rebuild the repeaters showing it).
    film_rows: Rc<VecModel<FilmRow>>,
    film_brands: Rc<VecModel<FilmBrand>>,
    grade_zones: Rc<VecModel<SharedString>>,
    curve_points: Rc<VecModel<CurvePoint>>,
    curve_lut: Rc<VecModel<i32>>,
    curve_channels: Rc<VecModel<SharedString>>,
    levels_channels: Rc<VecModel<SharedString>>,
    eye_marks: Rc<VecModel<EyeMark>>,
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
    fn new(win: &AppWindow, cfg_dir: Option<PathBuf>, films_dir: Option<PathBuf>, recent: Rc<RefCell<Vec<crate::recent::Recent>>>) -> RollUi {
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
            export_dir: None,
            pending_export: None,
            dirty: false,
            leave: None,
            cfg_dir,
            recent,
            films_dir,
            defaults: FilmDefaults::default(),
            plain8_kept: None,
            preview_due: None,
            film_dialog: None,
            film_rows: Rc::new(VecModel::default()),
            film_brands: Rc::new(VecModel::default()),
            grade_zones: Rc::new(VecModel::default()),
            curve_points: Rc::new(VecModel::default()),
            curve_lut: Rc::new(VecModel::default()),
            curve_channels: Rc::new(VecModel::default()),
            levels_channels: Rc::new(VecModel::default()),
            eye_marks: Rc::new(VecModel::default()),
        };
        let g = win.global::<RollState>();
        g.set_tiles(ModelRc::from(ui.tiles.clone()));
        g.set_boxes(ModelRc::from(ui.boxes.clone()));
        g.set_frames(ModelRc::from(ui.frames.clone()));
        g.set_film_rows(ModelRc::from(ui.film_rows.clone()));
        g.set_film_brands(ModelRc::from(ui.film_brands.clone()));
        g.set_grade_zones(ModelRc::from(ui.grade_zones.clone()));
        g.set_curve_points(ModelRc::from(ui.curve_points.clone()));
        g.set_curve_lut(ModelRc::from(ui.curve_lut.clone()));
        g.set_curve_channels(ModelRc::from(ui.curve_channels.clone()));
        g.set_levels_channels(ModelRc::from(ui.levels_channels.clone()));
        g.set_redeye_marks(ModelRc::from(ui.eye_marks.clone()));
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
    fn open_with(&mut self, dir: &str, reframe: bool, edits: Option<Again>) {
        self.defaults = FilmDefaults::load(self.films_dir.as_deref());
        let dir = PathBuf::from(dir.trim());
        self.epoch += 1;
        self.export_cancel.store(true, Ordering::Relaxed);
        self.exporting = false;
        self.export_dir = None;
        if let Some(w) = self.win.upgrade() {
            let g = w.global::<RollState>();
            g.set_export_busy(false);
            g.set_export_progress(-1.0);
            g.set_export_text("".into());
        }
        self.loaded = None;
        self.film_close();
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
        let defaults = self.defaults.clone();
        std::thread::spawn(move || {
            if let Err(err) = open_roll(&dir, epoch, &tx, (&done, &total), reframe, edits, &defaults) {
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

    /// The roll's edits as they stand (what Save writes to edits.toml).
    fn current_edits(&self) -> Option<Edits> {
        let l = self.loaded.as_ref()?;
        Some(Edits {
            roll_orient: l.roll_orient,
            boxes: l.boxes(),
            film: l.film.clone(),
            ir_clean: l.ir_on,
            roll_adjust: l.roll_adjust,
            order: l.order,
            format: l.format,
            slide_kodak: Self::is_slide(l) && l.kodak_on,
            slide_auto_brightness: l.slide_auto,
            kodak_auto_tone: !Self::is_slide(l) && l.kodak_tone,
            name: l.name.clone(),
            scanned: crate::recent::scanned_text(&l.dir, l.scanned.as_deref()),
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
            self.remember_recent();
        }
        r
    }

    /// Puts the roll shown first in the start view's recent rolls, with its film and frames as
    /// they stand.
    fn remember_recent(&self) {
        let (Some(l), Some(d), Some(win)) = (&self.loaded, &self.cfg_dir, self.win.upgrade()) else { return };
        let recent = crate::recent::Recent {
            path: l.dir.to_string_lossy().into_owned(),
            date: crate::recent::date_label_with(&l.dir, l.scanned.as_deref()),
            name: l.name.clone(),
            film: export::film_meta(&l.ctx.roll, &l.film).map_or_else(String::new, |(n, iso)| crate::films::dotted(&n, iso)),
            frames: l.entries.len(),
            base: l.ctx.roll.mode.res.name().to_string(),
        };
        let list = crate::recent::add(d, recent);
        win.set_recent(crate::recent::to_model(&list));
        *self.recent.borrow_mut() = list;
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
                l.redeye = false;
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
}

/// Opens `path` (a picked roll file), after the unsaved-edits prompt if needed.
fn open_asking(u: &Rc<RefCell<RollUi>>, path: String) {
    let mut r = u.borrow_mut();
    if r.ask_leave(Leave::Open(path.clone())) {
        r.open(&path);
    }
}

/// Wires the Roll screen into the window. `cfg_dir`: the per-user config folder (recent.toml;
/// `None`: the list is not written, as in screenshot runs); `films_dir`: the same folder for the
/// film defaults (films.toml);
/// `recent`: the start view's list as shown, updated when a roll opens. Returns the shared state
/// and the timer that drains the result queue (keep both alive).
pub fn install(win: &AppWindow, cfg_dir: Option<PathBuf>, films_dir: Option<PathBuf>, recent: Rc<RefCell<Vec<crate::recent::Recent>>>) -> (Rc<RefCell<RollUi>>, slint::Timer) {
    let ui = Rc::new(RefCell::new(RollUi::new(win, cfg_dir, films_dir, recent)));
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
    hook!(on_set_slide_auto, |r, on| r.set_slide_auto(on));
    hook!(on_set_kodak_tone, |r, on| r.set_kodak_tone(on));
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
    hook!(on_set_redeye, |r, on| r.set_redeye(on));
    hook!(on_redeye_at, |r, fx, fy| r.redeye_at(fx, fy));
    hook!(on_redeye_clear, |r| r.redeye_clear());
    hook!(on_curve_select, |r, ch| r.curve_select(ch.max(0) as usize));
    hook!(on_curve_press, |r, x, y| r.curve_press(x, y));
    hook!(on_curve_drag, |r, x, y| r.curve_drag(x, y));
    hook!(on_curve_release, |r| r.curve_release());
    hook!(on_curve_double, |r, x, y| r.curve_double(x, y));
    hook!(on_curve_reset, |r| r.curve_reset());
    hook!(on_levels_open, |r| r.levels_open());
    hook!(on_levels_close, |r, keep| r.levels_close(keep));
    hook!(on_levels_select, |r, ch| r.levels_select(ch.max(0) as usize));
    hook!(on_levels_press, |r, row, f| r.levels_press(row.max(0) as usize, f));
    hook!(on_levels_drag, |r, f| r.levels_drag(f));
    hook!(on_levels_release, |r| r.levels_release());
    hook!(on_levels_type, |r, k, t| r.levels_type(k.max(0) as usize, &t));
    hook!(on_levels_auto, |r| r.levels_auto());
    hook!(on_levels_arm, |r, k| r.levels_arm(match k {
        0 => repak_lab::adjust::LevelPick::Black,
        1 => repak_lab::adjust::LevelPick::Grey,
        _ => repak_lab::adjust::LevelPick::White,
    }));
    hook!(on_levels_reset, |r| r.levels_reset());
    hook!(on_rename_open, |r| r.rename_open());
    hook!(on_rename_name_edited, |r, t| r.rename_name(&t));
    hook!(on_rename_file_edited, |r, t| r.rename_file(&t));
    hook!(on_rename_apply, |r| r.rename_apply());
    hook!(on_rename_cancel, |r| r.rename_cancel());
    hook!(on_grade_select, |r, z| r.grade_select(z.max(0) as usize));
    hook!(on_tone_pick, |r, i| r.tone_pick(i.max(0) as usize));
    hook!(on_film_open, |r| r.film_open());
    hook!(on_film_close, |r| r.film_close());
    hook!(on_film_use_detected, |r| r.set_film(FilmChoice::FromScan));
    hook!(on_film_search_edited, |r, t| r.film_search(&t));
    hook!(on_film_set_tab, |r, i| r.film_tab(i.max(0) as usize));
    hook!(on_film_set_brand, |r, i| r.film_brand(i.max(0) as usize));
    hook!(on_film_select, |r, i| r.film_select(i.max(0) as usize));
    hook!(on_film_step, |r, down| r.film_step(down));
    hook!(on_film_side, |r, brands| r.film_side(brands));
    hook!(on_film_use, |r| r.film_use());
    hook!(on_film_not_listed, |r| r.film_not_listed());
    hook!(on_film_save_default, |r| r.film_save_default());
    hook!(on_film_remove_default, |r| r.film_remove_default());
    hook!(on_film_use_default, |r| r.film_use_default());
    hook!(on_sheet_click, |r, i, ctrl, shift| r.sheet_click(i.max(0) as usize, ctrl, shift));
    hook!(on_sheet_all, |r| r.sheet_all());
    hook!(on_sheet_open, |r, i| r.sheet_open(i.max(0) as usize));
    hook!(on_sheet_visible, |r, a, b| r.sheet_visible(a, b));
    hook!(on_sheet_use, |r, on| r.sheet_use(on));
    hook!(on_sheet_move, |r, before| r.sheet_move(before.max(0) as usize));
    hook!(on_set_order, |r, m| r.set_order(m));
    hook!(on_set_format, |r, k| r.set_format(k.max(0) as usize));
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
