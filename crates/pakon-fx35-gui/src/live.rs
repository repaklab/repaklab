//! The live strip view of a running scan (docs/design/gui.md §2.6, §3.1).
//!
//! The worker's `Lines` blocks reach the UI thread through the worker's own bounded queue; the
//! UI thread hands each one on to a [`LiveFeed`] (never blocks: when [`LIVE_QUEUE`] blocks are
//! unread the new one is dropped and counted). A preview thread ([`spawn`]) takes them, does the
//! quick-look arithmetic (TLB's 14-bit correction, G/B registration by the stagger, `bin x bin`
//! averaging with `bin` = the stagger, as the roll's overview columns) and, at most every
//! [`RENDER_EVERY`], renders the newest part of the strip into an RGB image the UI picks up.
//!
//! strip.raw is written by the scan job on the worker thread before a block is handed off; a
//! block is a copy, so dropping one only leaves a gap in this picture.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use pakon_fx35::colour::{self, Render, correct14};
use pakon_fx35::job::{LineBlock, ScanStart};
use pakon_fx35::session::scan::display_lut8;
use slint::{Rgb8Pixel, SharedPixelBuffer};

/// Unread line blocks kept for the preview thread (design: 32 blocks of 64 lines).
pub const LIVE_QUEUE: usize = 32;
/// The picture is made again at most this often (about 30 per second, for smooth motion).
pub const RENDER_EVERY: Duration = Duration::from_millis(33);
/// The view's right edge (the "play head") trails the newest line by this much film time, so it
/// can move at the measured film speed between the bursts in which lines arrive (blocks of 64
/// lines, ~0.13 s at Base 16) instead of jumping with each one.
const PLAY_LAG_S: f64 = 0.35;
/// How fast the play head closes a gap to its target lag (per second).
const PLAY_CATCH_UP: f64 = 1.5;
/// A new display fit is eased in over about this long instead of switching at once.
const FIT_EASE_S: f64 = 0.5;
// The display mapping is fitted on every picture until the fit has seen one frame pitch of
// film, then again every half pitch. A fit on less than a frame can be mostly clear film base
// (the strip's start, the gap before frame 1): its span is then tiny and every frame blows out
// to white until the next fit (hardware, 2026-12-08: white until frame 4 with a 10 000-line
// refit interval).
/// Fewest film samples for a fit (a few columns of film).
const MIN_FIT_SAMPLES: usize = 2_000;
/// Corrected 14-bit level at or above which (any channel) a sample is the empty gate, not film
/// (92 % of full scale; film base sits far below, e.g. 7700-8400 on colour negative).
const GATE_X14: u16 = 15_072;
/// Frame pitches of film shown in the live picture (newest at the right).
const VIEW_FRAMES: f64 = 2.5;
/// Empty part of the picture (Theme.canvas, #161616).
const CANVAS: Rgb8Pixel = Rgb8Pixel { r: 0x16, g: 0x16, b: 0x16 };

/// What the preview thread is given.
pub enum LiveMsg {
    Start(Box<ScanStart>),
    Lines(LineBlock),
}

/// The newest picture.
pub struct Snapshot {
    pub image: SharedPixelBuffer<Rgb8Pixel>,
    /// Film lines received by the preview so far (the highest line index seen + 1).
    #[cfg_attr(not(test), allow(dead_code))]
    pub lines: usize,
}

struct Inner {
    q: VecDeque<LiveMsg>,
    lines: usize,
    closed: bool,
}

/// The hand-off between the UI thread and the preview thread.
pub struct LiveFeed {
    inner: Mutex<Inner>,
    cv: Condvar,
    cap: usize,
    dropped: AtomicUsize,
    latest: Mutex<Option<Snapshot>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl LiveFeed {
    pub fn new(cap: usize) -> Arc<LiveFeed> {
        Arc::new(LiveFeed {
            inner: Mutex::new(Inner {
                q: VecDeque::new(),
                lines: 0,
                closed: false,
            }),
            cv: Condvar::new(),
            cap,
            dropped: AtomicUsize::new(0),
            latest: Mutex::new(None),
        })
    }

    /// Never blocks. A line block is dropped (and counted) when `cap` blocks are unread; the
    /// start is always kept.
    pub fn push(&self, m: LiveMsg) {
        {
            let mut g = lock(&self.inner);
            if g.closed {
                return;
            }
            if matches!(m, LiveMsg::Lines(_)) {
                if g.lines >= self.cap {
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                g.lines += 1;
            }
            g.q.push_back(m);
        }
        self.cv.notify_one();
    }

    /// The scan has ended: the preview thread renders what it has and ends.
    pub fn close(&self) {
        lock(&self.inner).closed = true;
        self.cv.notify_one();
    }

    /// Line blocks dropped because the preview fell behind.
    pub fn dropped(&self) -> usize {
        self.dropped.load(Ordering::Relaxed)
    }

    /// The newest picture since the last call.
    pub fn take_snapshot(&self) -> Option<Snapshot> {
        lock(&self.latest).take()
    }

    /// The next message, waiting at most `wait`; `Err(())` once closed and drained.
    fn next(&self, wait: Duration) -> Result<Option<LiveMsg>, ()> {
        let mut g = lock(&self.inner);
        if g.q.is_empty() && !g.closed {
            g = self.cv.wait_timeout(g, wait).unwrap_or_else(|e| e.into_inner()).0;
        }
        match g.q.pop_front() {
            Some(m) => {
                if matches!(m, LiveMsg::Lines(_)) {
                    g.lines -= 1;
                }
                Ok(Some(m))
            }
            None if g.closed => Err(()),
            None => Ok(None),
        }
    }
}

/// Start the preview thread for one scan. It ends after [`LiveFeed::close`] (bounded: it only
/// drains what is queued, at most `cap` blocks).
pub fn spawn(feed: Arc<LiveFeed>) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name("live-preview".into()).spawn(move || {
        let mut p: Option<Preview> = None;
        let mut last = Instant::now() - RENDER_EVERY;
        loop {
            // Wake for the next picture even without new lines: the play head keeps moving.
            let wait = RENDER_EVERY.saturating_sub(last.elapsed()).max(Duration::from_millis(2));
            match feed.next(wait) {
                Ok(Some(LiveMsg::Start(s))) => p = Some(Preview::new(&s)),
                Ok(Some(LiveMsg::Lines(b))) => {
                    if let Some(p) = p.as_mut() {
                        p.push(&b);
                    }
                }
                Ok(None) => {}
                Err(()) => {
                    // The scan has ended: the whole strip up to its last line.
                    if let Some(p) = p.as_mut() {
                        p.catch_up();
                        *lock(&feed.latest) = Some(p.snapshot());
                    }
                    return;
                }
            }
            if last.elapsed() >= RENDER_EVERY {
                if let Some(p) = p.as_mut().filter(|p| p.moving()) {
                    *lock(&feed.latest) = Some(p.snapshot());
                }
                last = Instant::now();
            }
        }
    })
}

/// The quick-look arithmetic of a running scan, incremental.
pub struct Preview {
    start: ScanStart,
    path: colour::Path,
    bin: usize,
    rows: usize,
    /// Corrected lines, the last `2 x stagger + 1`.
    ring: VecDeque<Vec<u16>>,
    /// Index of the next line expected (a larger `first` is a gap).
    next_line: usize,
    acc: Vec<u32>,
    acc_n: usize,
    /// Binned x14 columns, `rows x 3` each.
    cols: Vec<u16>,
    /// Per column: lost to a dropped block.
    gap: Vec<bool>,
    render: Option<Render>,
    fitted_at: usize,
    /// Film samples (estimated, before sub-sampling) the current fit used.
    fit_samples: usize,
    /// One frame pitch in lines (fit schedule).
    pitch: usize,
    view_cols: usize,
    lut: Vec<u8>,
    /// The display mapping a new fit eases towards ([`FIT_EASE_S`]).
    target: Option<colour::Display>,
    /// Right edge of the view in columns (fractional; `None` until the first picture).
    head: Option<f64>,
    /// Measured film speed in columns per second, and where it was last measured.
    rate: f64,
    rate_ref: Option<(Instant, usize)>,
    last_snap: Option<Instant>,
    /// Rendered columns (`rows` pixels each) and the display generation each was made with.
    col_rgb: Vec<Rgb8Pixel>,
    col_gen: Vec<u32>,
    fit_gen: u32,
}

impl Preview {
    pub fn new(s: &ScanStart) -> Preview {
        let bin = s.stagger.max(1);
        let rows = s.pixels / bin;
        let pitch = s.mode.res.format().pitch;
        Preview {
            start: s.clone(),
            path: colour::Path::of(s.mode.film),
            bin,
            rows,
            ring: VecDeque::new(),
            next_line: 0,
            acc: vec![0; rows * 3],
            acc_n: 0,
            cols: Vec::new(),
            gap: Vec::new(),
            render: None,
            fitted_at: 0,
            fit_samples: 0,
            pitch,
            view_cols: ((VIEW_FRAMES * pitch as f64) / bin as f64).round().max(rows as f64) as usize,
            lut: display_lut8(),
            target: None,
            head: None,
            rate: 0.0,
            rate_ref: None,
            last_snap: None,
            col_rgb: Vec::new(),
            col_gen: Vec::new(),
            fit_gen: 1,
        }
    }

    /// Whether a new picture would differ: lines not yet shown, or a fit still easing in.
    pub fn moving(&self) -> bool {
        let cols = self.gap.len() as f64;
        self.head.is_none_or(|h| h < cols) && cols > 0.0
            || self.target.is_some_and(|t| self.render.as_ref().and_then(|r| r.display) != Some(t))
    }

    /// Show everything received (the scan has ended).
    pub fn catch_up(&mut self) {
        self.head = Some(self.gap.len() as f64);
        if let (Some(r), Some(t)) = (self.render.as_mut(), self.target) {
            r.display = Some(t);
            self.fit_gen += 1;
        }
    }

    /// The film speed, measured over at least half a second of arriving columns.
    fn measure_rate(&mut self) {
        let now = Instant::now();
        let cols = self.gap.len();
        match self.rate_ref {
            None => self.rate_ref = Some((now, cols)),
            Some((t, c)) => {
                let dt = now.duration_since(t).as_secs_f64();
                if dt >= 0.5 {
                    let inst = (cols - c) as f64 / dt;
                    self.rate = if self.rate == 0.0 { inst } else { 0.7 * self.rate + 0.3 * inst };
                    self.rate_ref = Some((now, cols));
                }
            }
        }
    }

    /// Move the play head: at the film speed, closing in on its target lag behind the newest
    /// column, never past it.
    fn advance_head(&mut self, now: Instant) {
        let cols = self.gap.len() as f64;
        let dt = self.last_snap.map_or(0.0, |t| now.duration_since(t).as_secs_f64()).min(0.5);
        let head = match self.head {
            // The first picture shows what is there.
            None => cols,
            Some(h) => {
                let target = cols - self.rate * PLAY_LAG_S;
                let h = h + dt * self.rate + (target - h) * (dt * PLAY_CATCH_UP).min(1.0);
                // The easing only nears the newest column: snap the last half column, or the
                // head never arrives (and pictures are made for nothing) while no speed is known.
                if cols - h < 0.5 { cols } else { h.clamp(0.0, cols) }
            }
        };
        self.head = Some(head);
    }

    /// Ease the shown display mapping towards the newest fit.
    fn ease_fit(&mut self, dt: f64) {
        let (Some(r), Some(t)) = (self.render.as_mut(), self.target) else { return };
        let Some(cur) = r.display else {
            r.display = Some(t);
            self.fit_gen += 1;
            return;
        };
        if cur == t {
            return;
        }
        let a = (dt / FIT_EASE_S).clamp(0.05, 1.0);
        let base: [u16; 3] = std::array::from_fn(|k| {
            let v = cur.base[k] as f64 + (t.base[k] as f64 - cur.base[k] as f64) * a;
            v.round() as u16
        });
        let span = cur.span + (t.span - cur.span) * a as f32;
        let close = (0..3).all(|k| base[k].abs_diff(t.base[k]) <= 1) && (span - t.span).abs() <= t.span * 0.005;
        r.display = Some(if close { t } else { colour::Display { base, span, ..t } });
        self.fit_gen += 1;
    }

    /// Columns made so far.
    #[cfg(test)]
    pub fn columns(&self) -> usize {
        self.gap.len()
    }

    /// Columns lost to dropped blocks.
    #[cfg(test)]
    pub fn gap_columns(&self) -> usize {
        self.gap.iter().filter(|g| **g).count()
    }

    pub fn push(&mut self, b: &LineBlock) {
        let p = self.start.pixels;
        let n = p * 3;
        if n == 0 || !b.data.len().is_multiple_of(n) {
            return;
        }
        if b.first > self.next_line {
            // A dropped block: restart the registration, keep the strip's length.
            self.ring.clear();
            self.acc.iter_mut().for_each(|v| *v = 0);
            self.acc_n = 0;
            while self.gap.len() * self.bin < b.first {
                self.cols.extend(std::iter::repeat_n(0, self.rows * 3));
                self.gap.push(true);
            }
        }
        let t = self.start.tables.clone();
        for (k, raw) in b.data.chunks_exact(n).enumerate() {
            if b.first + k < self.next_line {
                continue;
            }
            let line: Vec<u16> =
                (0..n).map(|i| correct14(raw[i] & !1, t.dark[i % 3][i / 3], t.bright[i % 3][i / 3])).collect();
            self.push_line(line);
        }
        self.next_line = self.next_line.max(b.first + b.data.len() / n);
        self.measure_rate();
    }

    fn push_line(&mut self, line: Vec<u16>) {
        let s = self.start.stagger;
        let span = 2 * s + 1;
        if self.ring.len() == span {
            self.ring.pop_front();
        }
        self.ring.push_back(line);
        if self.ring.len() < span {
            return;
        }
        for y in 0..self.rows {
            for c in 0..3 {
                let src = &self.ring[c * s];
                let v: u32 = (0..self.bin).map(|k| src[(y * self.bin + k) * 3 + c] as u32).sum();
                self.acc[y * 3 + c] += v;
            }
        }
        self.acc_n += 1;
        if self.acc_n == self.bin {
            let d = (self.bin * self.bin) as u32;
            self.cols.extend(self.acc.iter().map(|v| (v / d) as u16));
            self.gap.push(false);
            self.acc.iter_mut().for_each(|v| *v = 0);
            self.acc_n = 0;
        }
    }

    fn fit(&mut self) {
        let lines = self.next_line;
        // Film lines the current fit saw (samples are per column of `bin` lines and `rows` pixels).
        let film_lines = self.fit_samples / self.rows.max(1) * self.bin;
        let due = match self.render {
            Some(_) if film_lines >= self.pitch => lines >= self.fitted_at + self.pitch / 2,
            _ => lines != self.fitted_at,
        };
        if !due {
            return;
        }
        // At most about 400 000 samples.
        let px = self.rows * 3;
        let total = self.gap.iter().filter(|g| !**g).count() * self.rows;
        let step = (total / 400_000).max(1);
        let mut samples = Vec::with_capacity(total / step + 1);
        let mut i = 0usize;
        for (c, g) in self.gap.iter().enumerate() {
            if *g {
                continue;
            }
            for r in 0..self.rows {
                if i.is_multiple_of(step) {
                    let o = c * px + r * 3;
                    let s = [self.cols[o], self.cols[o + 1], self.cols[o + 2]];
                    // The empty gate before (and after) the film is not film: left out of the
                    // fit, else it becomes the "film base" and the film shows black until the
                    // film outweighs it. Any channel at gate level counts: at the film's edge
                    // the stagger mixes gate red/green with film blue.
                    if s.iter().all(|&v| v < GATE_X14) {
                        samples.push(s);
                    }
                }
                i += 1;
            }
        }
        self.fitted_at = lines;
        if samples.len() < MIN_FIT_SAMPLES {
            // No film yet: nothing to fit (the canvas stays empty instead of black).
            self.render = None;
            self.target = None;
            return;
        }
        self.fit_samples = samples.len() * step;
        let new = Render::fit(self.path, self.start.matrix, &samples);
        match self.render.as_mut() {
            // A refit: keep showing the current mapping and ease towards the new one.
            Some(r) if r.display.is_some() && new.display.is_some() => self.target = new.display,
            _ => {
                self.target = new.display;
                self.render = Some(new);
                self.fit_gen += 1;
            }
        }
    }

    /// The `view_cols` columns up to the play head, right-aligned, film travel left to right.
    pub fn snapshot(&mut self) -> Snapshot {
        let now = Instant::now();
        let dt = self.last_snap.map_or(0.0, |t| now.duration_since(t).as_secs_f64());
        self.fit();
        self.ease_fit(dt);
        self.advance_head(now);
        self.last_snap = Some(now);
        let (w, h) = (self.view_cols, self.rows);
        let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(w as u32, h as u32);
        let out = buf.make_mut_slice();
        out.fill(CANVAS);
        let end = (self.head.unwrap_or(0.0).floor() as usize).min(self.gap.len());
        let shown = end.min(w);
        if let Some(r) = &self.render {
            // Each column is coloured once per display mapping and cached.
            self.col_rgb.resize(self.gap.len() * h, CANVAS);
            self.col_gen.resize(self.gap.len(), 0);
            for k in 0..shown {
                let c = end - shown + k;
                if self.gap[c] {
                    continue;
                }
                if self.col_gen[c] != self.fit_gen {
                    for y in 0..h {
                        let o = (c * h + y) * 3;
                        let v = r.x([self.cols[o], self.cols[o + 1], self.cols[o + 2]]);
                        let q = |f: f32| self.lut[(f * 4095.0).round().clamp(0.0, 4095.0) as usize];
                        self.col_rgb[c * h + y] = Rgb8Pixel { r: q(v[0]), g: q(v[1]), b: q(v[2]) };
                    }
                    self.col_gen[c] = self.fit_gen;
                }
                let x = w - shown + k;
                // Drawn in the Roll screen's standard orientation (Orient::STANDARD: the
                // frame's rows reversed, Kodak's reading of film fed barcode up).
                for y in 0..h {
                    out[(h - 1 - y) * w + x] = self.col_rgb[c * h + y];
                }
            }
        }
        Snapshot { image: buf, lines: self.next_line }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pakon_fx35::session::mode::{FilmType, Mode, Resolution};
    use pakon_fx35::session::scan::{EXAMPLE_UNIT, Tables};

    fn start() -> ScanStart {
        let p = 2000;
        ScanStart {
            mode: Mode { res: Resolution::Base16, film: FilmType::Negative },
            pixels: p,
            stagger: 8,
            on_times: [100, 100, 100],
            open_gate: None,
            speed: 1000,
            tables: Arc::new(Tables {
                dark: [vec![288; p], vec![288; p], vec![288; p]],
                bright: [vec![69905; p], vec![69905; p], vec![69905; p]],
            }),
            matrix: EXAMPLE_UNIT.neg_matrix,
        }
    }

    fn block(first: usize, n: usize) -> LineBlock {
        let data: Vec<u16> = (0..n * 6000).map(|i| (20000 + (i % 7) * 2) as u16).collect();
        LineBlock { first, data: data.into() }
    }

    /// Blocks become binned columns; a dropped block leaves gap columns but the picture keeps
    /// the strip's length and the newest columns at the right edge.
    #[test]
    fn columns_gaps_and_picture() {
        let mut p = Preview::new(&start());
        p.push(&block(0, 64));
        // 64 lines, registration needs 17 before the first registered line: 48 registered = 6 columns.
        assert_eq!(p.columns(), 6);
        p.push(&block(128, 64)); // 64..128 dropped
        assert!(p.gap_columns() >= 8, "{}", p.gap_columns());
        assert_eq!(p.columns(), 16 + 6);
        let s = p.snapshot();
        assert_eq!((s.image.height(), s.lines), (250, 192));
        let w = s.image.width() as usize;
        let px = s.image.as_slice();
        assert_ne!(px[w - 1], CANVAS, "newest column drawn at the right edge");
        assert_eq!(px[0], CANVAS, "the empty part on the left");
    }

    /// Seen on hardware: the empty gate before the film made the live strip black until enough
    /// film had passed. The gate is left out of the fit: nothing is drawn while only the gate has
    /// been seen, and the first film is fitted on film alone.
    #[test]
    fn empty_gate_is_not_the_film_base() {
        let mut p = Preview::new(&start());
        let gate = |first: usize, n: usize| LineBlock { first, data: vec![62000u16; n * 6000].into() };
        p.push(&gate(0, 400));
        let s = p.snapshot();
        let w = s.image.width() as usize;
        assert_eq!(s.image.as_slice()[w - 1], CANVAS, "gate only: nothing fitted, nothing drawn");
        p.push(&block(400, 200));
        let s = p.snapshot();
        let base = p.render.as_ref().and_then(|r| r.display).expect("fitted on film").base_x14;
        assert!(base.iter().all(|&v| v < GATE_X14), "film base from film, not the gate: {base:?}");
        assert_ne!(s.image.as_slice()[w - 1], CANVAS, "film drawn at once");
    }

    /// The play head moves at the film speed between the bursts lines arrive in, trails the
    /// newest column by about PLAY_LAG_S of film, catches up when far behind and never passes
    /// the data.
    #[test]
    fn play_head_moves_steadily_and_never_passes_the_data() {
        let mut p = Preview::new(&start());
        let mut at = 0;
        while at < 2048 {
            p.push(&block(at, 64));
            at += 64;
        }
        let cols = p.gap.len() as f64;
        p.rate = 60.0;
        let t0 = Instant::now();
        // Steady: at the target lag, 0.1 s later the head has moved about rate x 0.1.
        p.head = Some(cols - 60.0 * PLAY_LAG_S);
        p.last_snap = Some(t0);
        p.advance_head(t0 + Duration::from_millis(100));
        let moved = p.head.unwrap() - (cols - 60.0 * PLAY_LAG_S);
        assert!((moved - 6.0).abs() < 1.0, "moved {moved} columns in 0.1 s at 60/s");
        // No new data for a long time: it stops at the newest column.
        p.last_snap = Some(t0);
        for k in 1..40 {
            p.advance_head(t0 + Duration::from_millis(100 * k));
            p.last_snap = Some(t0 + Duration::from_millis(100 * k));
        }
        assert_eq!(p.head, Some(cols), "never past the data");
        // Far behind: it closes the gap faster than the film speed alone.
        p.head = Some(cols - 200.0);
        p.last_snap = Some(t0);
        p.advance_head(t0 + Duration::from_millis(100));
        assert!(p.head.unwrap() - (cols - 200.0) > 6.0 + 10.0, "catches up");
        // The first picture shows the newest column.
        let mut q = Preview::new(&start());
        q.push(&block(0, 640));
        q.snapshot();
        assert_eq!(q.head, Some(q.gap.len() as f64));
    }

    /// Seen on hardware: a strip starting with clear film base was fitted on the base alone, so
    /// the frames after it showed white until the next refit three frames later. Until one frame
    /// pitch of film has been seen the fit follows every picture.
    #[test]
    fn film_base_at_the_start_does_not_fix_the_fit() {
        let mut p = Preview::new(&start());
        // Raw levels that correct to about 8400 (colour-negative film base) and 3100 (picture).
        let (base_raw, dense_raw) = (32_000u16, 12_000u16);
        let flat = |first: usize, n: usize| LineBlock { first, data: vec![base_raw; n * 6000].into() };
        let busy = |first: usize, n: usize| {
            // Across the width: one half film base, the other half a denser picture.
            let data: Vec<u16> = (0..n * 6000).map(|i| if i % 6000 < 3000 { base_raw } else { dense_raw }).collect();
            LineBlock { first, data: data.into() }
        };
        let mut at = 0;
        while at < 2400 {
            p.push(&flat(at, 64));
            at += 64;
        }
        p.snapshot();
        assert!(p.render.is_some(), "the base is fitted at once");
        assert!(at < p.pitch, "the test stays within the first frame pitch ({})", p.pitch);
        for _ in 0..8 {
            p.push(&busy(at, 64));
            at += 64;
        }
        p.snapshot();
        // The old schedule stopped following after 60 000 samples (2400 lines here) and kept
        // the base-only fit for 10 000 more lines.
        assert_eq!(p.fitted_at, p.next_line, "the picture is in the fit");
    }

    /// A simulated scan through the worker, forwarded as the window does into a live feed that
    /// holds one block and is never read: blocks are dropped there, the scan ends normally and
    /// strip.raw is the served range byte for byte.
    #[cfg(feature = "sim")]
    #[test]
    fn full_live_feed_drops_previews_not_strip_raw() {
        use pakon_fx35::session::scan::{LINE_BYTES, Limits};
        use pakon_fx35::session::sim::{Sim, SimSource};
        use pakon_fx35::worker::{Command, Event, JobDone, JobKind, Worker, WorkerOpts};
        let ee = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../work/eeprom-backup");
        if !ee.join("sectionA-primary.bin").exists() {
            eprintln!("skipped: EEPROM backup not in work/eeprom-backup");
            return;
        }
        let tmp = std::env::temp_dir().join(format!("pakon-gui-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let (src, out) = (tmp.join("src"), tmp.join("out"));
        // A stored Base-16 scan: flat tables, 40 + 1200 lines with a little structure.
        std::fs::create_dir_all(&src).unwrap();
        let px = 2000;
        for c in ["r", "g", "b"] {
            std::fs::write(src.join(format!("dark_{c}.u16")), 288u16.to_le_bytes().repeat(px)).unwrap();
            let bright = (64000.0f64 * 65536.0 / 60000.0) as u32;
            std::fs::write(src.join(format!("bright_{c}.u32")), bright.to_le_bytes().repeat(px)).unwrap();
        }
        let n = 1240;
        let mut raw = Vec::with_capacity(n * LINE_BYTES);
        for j in 0..n {
            for s in 0..px * 3 {
                let x = (20000 + 2 * (j % 100) as u16 + 2 * (s % 3) as u16) & !1;
                raw.extend((if s == 0 { x | 1 } else { x }).to_le_bytes());
            }
        }
        std::fs::write(src.join("strip.raw"), &raw).unwrap();
        let mode = Mode { res: Resolution::Base16, film: FilmType::Negative };
        std::fs::write(
            src.join("scan.txt"),
            format!("{}corrections: offsets R/G/B [47, 44, 46], gains [21, 13, 13], currents [4, 7, 5], open-gate duties [0.70945, 0.38105, 0.16150], film duties None, converged true\n", mode.to_text()),
        )
        .unwrap();
        let sim = Sim::open(&SimSource { scan_dir: src.clone(), eeprom_dir: ee, first_line: 40, lines: Some(1200) }).unwrap();

        let (w, rx) = Worker::spawn(WorkerOpts { enumerate_every: None, ..Default::default() });
        let feed = LiveFeed::new(1);
        w.send(Command::ConnectSim(sim));
        let end = Instant::now() + Duration::from_secs(120);
        let mut scan_sent = false;
        let mut done = None;
        while done.is_none() && Instant::now() < end {
            let Some(ev) = rx.recv_timeout(Duration::from_millis(200)) else { continue };
            match &ev {
                Event::Job(pakon_fx35::job::Event::ScanStarted(s)) => feed.push(LiveMsg::Start(Box::new(s.clone()))),
                Event::Job(pakon_fx35::job::Event::Lines(b)) => feed.push(LiveMsg::Lines(b.clone())),
                Event::JobFinished(r) if r.kind == JobKind::Connect => {
                    assert!(r.outcome.is_ok(), "{r:?}");
                    if !scan_sent {
                        scan_sent = true;
                        w.send(Command::Scan { dir: out.clone(), opts: pakon_fx35::job::ScanOpts { mode, limits: Limits::default() } });
                    }
                }
                Event::JobFinished(r) if r.kind == JobKind::Scan => done = Some(ev),
                _ => {}
            }
        }
        let Some(Event::JobFinished(r)) = done else { panic!("the scan did not finish within 120 s") };
        assert!(matches!(r.outcome, Ok(JobDone::Scanned(_))), "{r:?}");
        assert!(feed.dropped() > 0, "1200 lines are 19 blocks, the feed holds 1");
        let got = std::fs::read(out.join("strip.raw")).unwrap();
        assert!(got == raw[40 * LINE_BYTES..(40 + 1200) * LINE_BYTES], "strip.raw differs from the served range");
        assert!(w.shutdown(Duration::from_secs(10)));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// The feed never blocks: past `cap` unread blocks new ones are dropped and counted, the
    /// start is kept, and a closed feed ends the preview thread.
    #[test]
    fn feed_drops_previews_when_full_and_thread_ends() {
        let f = LiveFeed::new(2);
        f.push(LiveMsg::Start(Box::new(start())));
        for i in 0..5 {
            f.push(LiveMsg::Lines(block(i * 64, 64)));
        }
        assert_eq!(f.dropped(), 3);
        let t = spawn(f.clone()).unwrap();
        f.close();
        let end = Instant::now() + Duration::from_secs(10);
        while !t.is_finished() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(t.is_finished(), "the preview thread ends after close");
        let s = f.take_snapshot().expect("a final picture");
        assert_eq!(s.lines, 128);
    }
}
