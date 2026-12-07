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

use pakon_fx35::colour::Render;
use pakon_fx35::roll::{self, Edits, FrameBox, OpenOpts, Orient, Origin, Roll};
use pakon_fx35::session::scan::display_lut8;
use slint::{ComponentHandle, Image, ModelRc, Rgb8Pixel, SharedPixelBuffer, VecModel};

use crate::boxes::{self, Grab, Limits};
use crate::{AppWindow, BoxItem, FrameItem, RollState, TileItem};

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
    Tile { epoch: u64, col0: usize, cols: usize, buf: SharedPixelBuffer<Rgb8Pixel> },
    Frame { epoch: u64, uid: u64, bepoch: u64, level: Level, buf: SharedPixelBuffer<Rgb8Pixel> },
    FrameFailed { epoch: u64, err: String },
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
        let msg = match job.ctx.roll.frame_rgb8(&job.bx, &job.ctx.render, job.level.scale(), job.orient) {
            Ok(img) => Msg::Frame {
                epoch: job.epoch,
                uid: job.uid,
                bepoch: job.bepoch,
                level: job.level,
                buf: SharedPixelBuffer::clone_from_slice(&img.rgb, img.w as u32, img.h as u32),
            },
            Err(e) => Msg::FrameFailed { epoch: job.epoch, err: e.to_string() },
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
    let (edits, note) = match roll::read_edits(dir).map_err(|e| e.to_string())? {
        Some(e) => (e, "Frame boxes: edited by you".to_string()),
        None => (
            Edits {
                roll_orient: Orient::default(),
                boxes: auto.clone(),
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
    let ctx = Arc::new(Ctx { roll, render: a.render });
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
    // Overview tiles from the binned columns with the roll's display fit.
    let lut = display_lut8();
    for col0 in (0..cols).step_by(TILE_COLS) {
        let n = TILE_COLS.min(cols - col0);
        let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(n as u32, rows as u32);
        let px = buf.make_mut_slice();
        for c in 0..n {
            for r in 0..rows {
                let i = ((col0 + c) * rows + r) * 3;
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
    bx: FrameBox,
    thumb: Option<Image>,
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
}

fn orient_text(o: Orient) -> String {
    let mut t = match o.quarter_turns % 4 {
        0 => "not rotated".to_string(),
        1 => "rotated right".into(),
        2 => "upside down".into(),
        _ => "rotated left".into(),
    };
    if o.mirror {
        t.push_str(", flipped");
    }
    t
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
    /// the overview, `nudge:dx:dy[:resize]`, `rotate:cw|ccw`, `mirror`, `thisonly`, `remove`,
    /// `add:LINE`, `include:N:0|1`, `reset`). They go through the same code as the pointer and the
    /// buttons.
    pub fn set_script(&mut self, s: &str) {
        self.script = s.split(';').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).rev().collect();
    }

    fn run_script(&mut self) {
        while let Some(cmd) = self.script.pop() {
            let p: Vec<&str> = cmd.split(':').collect();
            let num = |i: usize| p.get(i).and_then(|s| s.parse::<f32>().ok()).unwrap_or(0.0);
            let Some(bin) = self.loaded.as_ref().map(|l| l.bin as f32) else { return };
            let x = |line: f32| line / bin * OV_SCALE;
            match p[0] {
                "select" => self.select(Some(num(1) as usize)),
                "drag" => {
                    self.press(x(num(1)), 40.0);
                    self.drag_to(x(num(2)), 40.0);
                    self.release();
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
                    "{name}\n{}, {n} frame{}, {} marked Use\n{}\nRoll {}",
                    l.ctx.roll.mode.res.name(),
                    if n == 1 { "" } else { "s" },
                    l.entries.iter().filter(|e| e.bx.include).count(),
                    l.note,
                    orient_text(l.roll_orient),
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
        BoxItem {
            x: e.bx.first_line as f32 * s,
            y: e.bx.first_px as f32 * s,
            w: e.bx.lines() as f32 * s,
            h: e.bx.pixels() as f32 * s,
            selected: l.selected == Some(i),
            include: e.bx.include,
            label: format!("{}{}", i + 1, if e.bx.origin == Origin::User { "+" } else { "" }).into(),
        }
    }

    fn frame_item(l: &Loaded, i: usize) -> FrameItem {
        let e = &l.entries[i];
        FrameItem {
            thumb: e.thumb.clone().unwrap_or_default(),
            has_thumb: e.thumb.is_some(),
            label: format!("{}", i + 1).into(),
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

    fn queue(l: &mut Loaded, epoch: u64, i: usize, level: Level) {
        l.seq += 1;
        let e = &l.entries[i];
        l.pool.push(Job {
            prio: if level == Level::Thumb { 1 } else { 0 },
            seq: if level == Level::Thumb { i as u64 } else { l.seq },
            epoch,
            uid: e.uid,
            bepoch: e.epoch,
            level,
            bx: e.bx,
            orient: Self::orient_of(l, i),
            ctx: l.ctx.clone(),
        });
    }

    fn queue_view(&mut self) {
        let epoch = self.epoch;
        let Some(l) = self.loaded.as_mut() else { return };
        if let Some(i) = l.selected {
            let level = if l.zoom_full { Level::Full } else { Level::Screen };
            Self::queue(l, epoch, i, level);
        }
    }

    /// A box or its orientation changed: new epoch, new thumbnail, new view.
    fn touched(&mut self, idx: &[usize]) {
        let epoch = self.epoch;
        if let Some(l) = self.loaded.as_mut() {
            for &i in idx {
                l.entries[i].epoch += 1;
                l.entries[i].thumb = None;
                Self::queue(l, epoch, i, Level::Thumb);
            }
        }
        self.queue_view();
    }

    fn save(&mut self) {
        let Some(l) = &self.loaded else { return };
        let e = Edits {
            roll_orient: l.roll_orient,
            boxes: l.entries.iter().map(|e| e.bx).collect(),
        };
        self.status = match roll::write_edits(&l.dir, &e) {
            Ok(()) => "Changes saved.".into(),
            Err(err) => format!("Changes not saved: {err}"),
        };
    }

    /// Film order, keeping the selection on the same box.
    fn resort(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        let sel = l.selected.map(|i| l.entries[i].uid);
        l.entries.sort_by_key(|e| (e.bx.first_line, e.bx.first_px));
        l.selected = sel.and_then(|u| l.entries.iter().position(|e| e.uid == u));
    }

    fn select(&mut self, i: Option<usize>) {
        if let Some(l) = self.loaded.as_mut() {
            let i = i.filter(|&i| i < l.entries.len());
            if l.selected != i {
                l.selected = i;
                l.view = None;
            }
        }
        self.queue_view();
        self.refresh_all();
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

    fn to_strip(l: &Loaded, x: f32, y: f32) -> (f64, f64) {
        let k = l.bin as f64 / OV_SCALE as f64;
        (x as f64 * k, y as f64 * k)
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
            l.entries.push(Entry { uid, epoch: 0, bx: b, thumb: None });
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
        let grab = if resize { Grab { right: true, bottom: true, ..Grab::default() } } else { Grab::default() };
        let nb = boxes::drag(&l.entries[i].bx, grab, dx as i64, dy as i64, lim);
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
        self.save();
        self.refresh_all();
    }

    /// After a box was added: save, thumbnail the selected box.
    fn finish_edit(&mut self, _added: bool) {
        let sel = self.loaded.as_ref().and_then(|l| l.selected);
        self.finish_edit_idx(sel.into_iter().collect());
    }

    fn finish_edit_idx(&mut self, idx: Vec<usize>) {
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
        self.touched(&all);
        self.save();
        self.refresh_all();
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
                Entry { uid, epoch: 0, bx: *b, thumb: None }
            })
            .collect();
        l.roll_orient = Orient::default();
        l.selected = if l.entries.is_empty() { None } else { Some(0) };
        l.view = None;
        for i in 0..l.entries.len() {
            Self::queue(l, epoch, i, Level::Thumb);
        }
        self.queue_view();
        self.save();
        self.refresh_all();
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
                self.tiles.push(TileItem {
                    image: Image::from_rgb8(buf),
                    x: col0 as f32 * OV_SCALE,
                    w: cols as f32 * OV_SCALE,
                });
            }
            Msg::Frame { epoch, uid, bepoch, level, buf } if epoch == self.epoch => {
                let img = Image::from_rgb8(buf);
                let Some(l) = self.loaded.as_mut() else { return };
                let Some(i) = l.entries.iter().position(|e| e.uid == uid) else { return };
                if l.entries[i].epoch != bepoch {
                    return;
                }
                if level == Level::Thumb {
                    l.entries[i].thumb = Some(img);
                    self.refresh_rows();
                } else if l.selected == Some(i) && (level == Level::Full) == l.zoom_full {
                    // Full-size pixel dimensions as the frame is shown (after rotation).
                    let size = img.size();
                    let k = level.scale() as u32;
                    let note = format!(
                        "Frame {} of {}  \u{b7}  {} x {} pixels  \u{b7}  {}",
                        i + 1,
                        l.entries.len(),
                        size.width * k,
                        size.height * k,
                        orient_text(Self::orient_of(l, i))
                    );
                    l.view = Some((uid, level, img.clone()));
                    if let Some(win) = self.win.upgrade() {
                        let g = win.global::<RollState>();
                        g.set_view_image(img);
                        g.set_view_ready(true);
                        g.set_view_note(note.into());
                    }
                }
            }
            Msg::FrameFailed { epoch, err } if epoch == self.epoch => {
                self.status = format!("Could not show the frame: {err}");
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
                Entry { uid, epoch: 0, bx: *b, thumb: None }
            })
            .collect();
        let dir = o.ctx.roll.dir.clone();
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
        };
        for i in 0..l.entries.len() {
            Self::queue(&mut l, epoch, i, Level::Thumb);
        }
        self.loaded = Some(l);
        self.queue_view();
        self.refresh_all();
        self.run_script();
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
    hook!(on_nudge, |r, dx, dy, resize| r.nudge(dx, dy, resize));

    let timer = slint::Timer::default();
    let u = ui.clone();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(50), move || {
        let mut r = u.borrow_mut();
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
