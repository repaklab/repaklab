//! Print-ready pages (docs/design/print.md): frames laid out on a paper size at 300 dpi and drawn
//! as one picture per page, so a print dialog, a lab or a printer's own app prints them 1:1. Repak
//! Lab does not drive printers.
//!
//! [`plan`] places the frames (pure geometry, no pixels); [`compose`] draws one planned page from
//! the frames' rendered pictures; [`crate::roll::export::jpeg8`] writes it with its density.
//! Rendering a frame is the caller's (the export's own rendering, docs/design/gui.md §4.7).

mod compose;

pub use compose::{compose, compose_shared, resample};

use std::sync::Arc;

use crate::roll::Rgb8;

const MM_PER_IN: f64 = 25.4;
/// Margin left free around a grid of prints (room for the cut marks), mm.
const GRID_MARGIN_MM: f64 = 5.0;
/// Margin around an index sheet, mm.
const INDEX_MARGIN_MM: f64 = 3.0;
/// Space between the frames of an index sheet, mm.
const INDEX_GAP_MM: f64 = 1.5;
/// Frames printed below this resolution get a note.
pub const LOW_DPI: f64 = 200.0;

/// A paper size, portrait (`w_mm <= h_mm`), with the bleed its preset adds on every side.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Paper {
    pub id: &'static str,
    pub name: &'static str,
    pub w_mm: f64,
    pub h_mm: f64,
    /// Default bleed for borderless printing, mm per side (docs/design/print.md §2).
    pub bleed_mm: f64,
}

/// The paper presets (docs/design/print.md §2.1). SELPHY sizes are Canon's printable sizes; their
/// 2 mm bleed is a first guess until it is measured on the CP1500.
pub const PAPERS: &[Paper] = &[
    Paper { id: "4x6", name: "4 x 6 in", w_mm: 101.6, h_mm: 152.4, bleed_mm: 0.0 },
    Paper { id: "5x7", name: "5 x 7 in", w_mm: 127.0, h_mm: 177.8, bleed_mm: 0.0 },
    Paper { id: "8x10", name: "8 x 10 in", w_mm: 203.2, h_mm: 254.0, bleed_mm: 0.0 },
    Paper { id: "3.5x5", name: "3.5 x 5 in", w_mm: 88.9, h_mm: 127.0, bleed_mm: 0.0 },
    Paper { id: "a6", name: "A6", w_mm: 105.0, h_mm: 148.0, bleed_mm: 0.0 },
    Paper { id: "a5", name: "A5", w_mm: 148.0, h_mm: 210.0, bleed_mm: 0.0 },
    Paper { id: "a4", name: "A4", w_mm: 210.0, h_mm: 297.0, bleed_mm: 0.0 },
    Paper { id: "letter", name: "Letter", w_mm: 215.9, h_mm: 279.4, bleed_mm: 0.0 },
    Paper { id: "selphy-postcard", name: "SELPHY Postcard", w_mm: 100.0, h_mm: 148.0, bleed_mm: 2.0 },
    Paper { id: "selphy-l", name: "SELPHY L", w_mm: 89.0, h_mm: 119.0, bleed_mm: 2.0 },
    Paper { id: "selphy-card", name: "SELPHY Card", w_mm: 54.0, h_mm: 86.0, bleed_mm: 2.0 },
    Paper { id: "selphy-square", name: "SELPHY Square", w_mm: 54.0, h_mm: 54.0, bleed_mm: 2.0 },
];

/// The preset named `id` (case ignored).
pub fn paper(id: &str) -> Option<Paper> {
    PAPERS.iter().copied().find(|p| p.id.eq_ignore_ascii_case(id))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Orientation {
    /// Single: each page as its frame; grid: the way more prints fit; index: landscape on small
    /// papers (short side under 130 mm), else portrait.
    #[default]
    Auto,
    Portrait,
    Landscape,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Fit {
    /// Fill the cell, cropping about the centre.
    #[default]
    Fill,
    /// The whole frame inside the cell, white around it.
    Fit,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Layout {
    /// One print per page.
    Single,
    /// As many prints of `cell_w_mm` x `cell_h_mm` as fit on the page, either way round, with
    /// `gap_mm` between them.
    Grid { cell_w_mm: f64, cell_h_mm: f64, gap_mm: f64 },
    /// An index sheet: every frame once, `cols` across, labelled, with a header line.
    Index { cols: usize },
}

/// How the pages are laid out.
#[derive(Debug, Clone, PartialEq)]
pub struct Sheet {
    pub paper: Paper,
    pub orientation: Orientation,
    pub layout: Layout,
    pub fit: Fit,
    /// White border around a single print (and the outer margin of grids and index sheets, at
    /// least their own minimum), mm.
    pub border_mm: f64,
    /// The page runs this far past the paper edge on every side, mm (borderless overscan).
    pub bleed_mm: f64,
    /// Turn a frame a quarter turn when it then fits its cell the same way round.
    pub auto_rotate: bool,
    pub cut_marks: bool,
    /// Cap height of captions and index labels, mm.
    pub text_mm: f64,
    pub dpi: u32,
}

impl Sheet {
    /// `layout` on `paper` with the defaults: Fill (Fit for SELPHY L, which crops a 3:2 frame by
    /// about 11 %), no border, the paper's bleed, auto-rotate, cut marks, 300 dpi.
    pub fn new(paper: Paper, layout: Layout) -> Sheet {
        Sheet {
            paper,
            orientation: Orientation::Auto,
            layout,
            fit: if paper.id == "selphy-l" { Fit::Fit } else { Fit::Fill },
            border_mm: 0.0,
            bleed_mm: paper.bleed_mm,
            auto_rotate: true,
            cut_marks: true,
            text_mm: 2.0,
            dpi: 300,
        }
    }

    fn px(&self, mm: f64) -> f64 {
        mm / MM_PER_IN * self.dpi as f64
    }
}

/// One frame to print.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Its full-size picture as it will be rendered (after its orientation), px.
    pub w: usize,
    pub h: usize,
    /// Its label (index sheets, notes): the DX frame label, else `#N`.
    pub label: String,
    /// Caption under a single or grid print; empty for none.
    pub caption: String,
    /// Prints of it (single and grid; an index shows every frame once).
    pub copies: usize,
}

/// A rectangle in page pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i64,
    pub y: i64,
    pub w: i64,
    pub h: i64,
}

impl Rect {
    fn bottom(&self) -> i64 {
        self.y + self.h
    }

    fn inset(&self, d: i64) -> Rect {
        Rect { x: self.x + d, y: self.y + d, w: (self.w - 2 * d).max(0), h: (self.h - 2 * d).max(0) }
    }
}

/// One frame's place on a page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cell {
    /// Index into the frames given to [`plan`].
    pub frame: usize,
    /// The picture is drawn only inside this.
    pub clip: Rect,
    /// Where the whole picture lands (x, y, w, h; larger than `clip` with Fill).
    pub dest: [f64; 4],
    /// The rendered frame is turned a quarter turn clockwise first.
    pub quarter: bool,
}

impl Cell {
    /// The picture size the caller should render at least, before the quarter turn (w, h px).
    pub fn need(&self) -> (usize, usize) {
        let (w, h) = (self.dest[2].ceil() as usize, self.dest[3].ceil() as usize);
        if self.quarter { (h, w) } else { (w, h) }
    }

    /// The decimation to render a frame of `w` x `h` px (full size, after its orientation) at for
    /// this cell: the largest that still gives [`Self::need`], at least 1.
    pub fn scale_for(&self, w: usize, h: usize) -> usize {
        let (nw, nh) = self.need();
        (w / nw.max(1)).min(h / nh.max(1)).max(1)
    }
}

impl Frame {
    /// The full-size picture of a frame box of `lines` x `pixels` (film travel along the width),
    /// after its orientation (`quarter`: an odd number of quarter turns).
    pub fn size_for(lines: usize, pixels: usize, quarter: bool) -> (usize, usize) {
        if quarter { (pixels, lines) } else { (lines, pixels) }
    }
}

/// The frame rendered last, by (frame index, scale): the copies of a frame follow each other.
#[derive(Default)]
pub struct LastFrame(Option<((usize, usize), Arc<Rgb8>)>);

impl LastFrame {
    /// Frame `frame` at `scale`: the kept one, else `render()` (then kept).
    pub fn get(&mut self, frame: usize, scale: usize, render: impl FnOnce() -> Result<Rgb8, String>) -> Result<Arc<Rgb8>, String> {
        if let Some((key, img)) = &self.0
            && *key == (frame, scale)
        {
            return Ok(img.clone());
        }
        let img = Arc::new(render()?);
        self.0 = Some(((frame, scale), img.clone()));
        Ok(img)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Centre,
    Right,
}

/// A line of text on a page.
#[derive(Debug, Clone, PartialEq)]
pub struct Text {
    /// Anchor x (left, centre or right edge by `align`) and baseline y, px.
    pub x: f64,
    pub y: f64,
    /// Font size (em), px.
    pub size: f64,
    /// Longer text is cut with an ellipsis to this width, px.
    pub max_w: f64,
    pub align: Align,
    pub text: String,
}

/// One planned page.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub w: usize,
    pub h: usize,
    pub cells: Vec<Cell>,
    /// Cut marks, filled black.
    pub marks: Vec<Rect>,
    pub texts: Vec<Text>,
}

/// The pages and what the user should know about them (no room for captions, low resolution).
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub pages: Vec<Page>,
    pub notes: Vec<String>,
}

/// Lays `frames` out on pages of `sheet` (docs/design/print.md §2). `header` heads each index
/// sheet (the page number is added). Copies follow each other in order.
pub fn plan(sheet: &Sheet, frames: &[Frame], header: &str) -> Result<Plan, String> {
    if sheet.dpi == 0 {
        return Err("dpi must be above 0".into());
    }
    let mut p = Planner::new(sheet);
    match sheet.layout {
        Layout::Single => p.single(frames),
        Layout::Grid { cell_w_mm, cell_h_mm, gap_mm } => p.grid(frames, cell_w_mm, cell_h_mm, gap_mm)?,
        Layout::Index { cols } => p.index(frames, cols, header)?,
    }
    Ok(Plan { pages: p.pages, notes: p.notes })
}

/// The order frames are printed in: frame 0 `copies` times, then frame 1, ...
fn copies(frames: &[Frame]) -> impl Iterator<Item = usize> + '_ {
    frames.iter().enumerate().flat_map(|(i, f)| std::iter::repeat_n(i, f.copies))
}

/// Where a `fw` x `fh` picture lands in `clip`.
fn place(clip: Rect, fw: f64, fh: f64, fit: Fit) -> [f64; 4] {
    let (cw, ch) = (clip.w as f64, clip.h as f64);
    let s = match fit {
        Fit::Fill => (cw / fw).max(ch / fh),
        Fit::Fit => (cw / fw).min(ch / fh),
    };
    let (w, h) = (fw * s, fh * s);
    [clip.x as f64 + (cw - w) / 2.0, clip.y as f64 + (ch - h) / 2.0, w, h]
}

struct Planner<'a> {
    sheet: &'a Sheet,
    pages: Vec<Page>,
    notes: Vec<String>,
    /// Frames already given a low-resolution note.
    low: Vec<usize>,
    caption_note: bool,
}

impl<'a> Planner<'a> {
    fn new(sheet: &'a Sheet) -> Self {
        Planner { sheet, pages: Vec::new(), notes: Vec::new(), low: Vec::new(), caption_note: false }
    }

    fn px(&self, mm: f64) -> f64 {
        self.sheet.px(mm)
    }

    /// An empty page and its paper area (the page without the bleed).
    fn page(&self, landscape: bool) -> (Page, Rect) {
        let (mut w, mut h) = (self.px(self.sheet.paper.w_mm).round() as i64, self.px(self.sheet.paper.h_mm).round() as i64);
        if landscape {
            std::mem::swap(&mut w, &mut h);
        }
        let b = self.px(self.sheet.bleed_mm.max(0.0)).round() as i64;
        let page = Page { w: (w + 2 * b) as usize, h: (h + 2 * b) as usize, cells: Vec::new(), marks: Vec::new(), texts: Vec::new() };
        (page, Rect { x: b, y: b, w, h })
    }

    /// Text em size for a cap height of `mm` (Plex Mono's capitals are 0.7 em).
    fn em(&self, mm: f64) -> f64 {
        self.px(mm) / 0.7
    }

    /// The cell for frame `i` in `clip`, turned when that fits better.
    fn cell(&mut self, frames: &[Frame], i: usize, clip: Rect, fit: Fit, rotate: bool) -> Cell {
        let f = &frames[i];
        let (fw, fh) = (f.w.max(1) as f64, f.h.max(1) as f64);
        let quarter = rotate && fw != fh && clip.w != clip.h && (fw > fh) != (clip.w > clip.h);
        let (fw, fh) = if quarter { (fh, fw) } else { (fw, fh) };
        let dest = place(clip, fw, fh, fit);
        // Resolution along the long side: source pixels over the printed inches.
        let dpi = self.sheet.dpi as f64 * fw.max(fh) / dest[2].max(dest[3]);
        if dpi < LOW_DPI && !self.low.contains(&i) {
            self.low.push(i);
            self.notes.push(format!("frame {} prints at {:.0} dpi (below {:.0})", f.label, dpi, LOW_DPI));
        }
        Cell { frame: i, clip, dest, quarter }
    }

    /// The caption under `cell`, centred in the `room` px below its picture; a note if it does not
    /// fit.
    fn caption(&mut self, page: &mut Page, cell: &Cell, text: &str, room: f64) {
        if text.is_empty() {
            return;
        }
        let em = self.em(self.sheet.text_mm);
        if room < em * 1.2 {
            if !self.caption_note {
                self.caption_note = true;
                self.notes.push("captions need a border or gap below the picture: not printed".into());
            }
            return;
        }
        let bottom = (cell.dest[1] + cell.dest[3]).min(cell.clip.bottom() as f64);
        // Just below the picture, in a band of at most 1.6 em.
        let band = room.min(em * 1.6);
        page.texts.push(Text {
            x: cell.clip.x as f64 + cell.clip.w as f64 / 2.0,
            y: bottom + band / 2.0 + self.px(self.sheet.text_mm) / 2.0,
            size: em,
            max_w: cell.clip.w as f64,
            align: Align::Centre,
            text: text.to_string(),
        });
    }

    fn single(&mut self, frames: &[Frame]) {
        let s = self.sheet;
        for i in copies(frames).collect::<Vec<_>>() {
            let f = &frames[i];
            let landscape = match s.orientation {
                Orientation::Auto => f.w > f.h,
                Orientation::Portrait => false,
                Orientation::Landscape => true,
            };
            let (mut page, trim) = self.page(landscape);
            let border = self.px(s.border_mm.max(0.0)).round() as i64;
            // Fill without a border runs into the bleed; a border is measured from the paper edge.
            let clip = if border == 0 && s.fit == Fit::Fill {
                Rect { x: 0, y: 0, w: page.w as i64, h: page.h as i64 }
            } else {
                trim.inset(border)
            };
            let cell = self.cell(frames, i, clip, s.fit, s.auto_rotate);
            let bottom = (cell.dest[1] + cell.dest[3]).min(clip.bottom() as f64);
            let room = trim.bottom() as f64 - bottom;
            self.caption(&mut page, &cell, &f.caption, room);
            page.cells.push(cell);
            self.pages.push(page);
        }
    }

    fn grid(&mut self, frames: &[Frame], cw_mm: f64, ch_mm: f64, gap_mm: f64) -> Result<(), String> {
        let s = self.sheet;
        let margin = self.px(s.border_mm.max(GRID_MARGIN_MM));
        // Captions need a gap below every row.
        let band = if frames.iter().any(|f| !f.caption.is_empty()) { self.em(s.text_mm) * 1.6 } else { 0.0 };
        let gap = self.px(gap_mm.max(0.0)).max(band).round() as i64;
        let (cw, ch) = (self.px(cw_mm).round() as i64, self.px(ch_mm).round() as i64);
        let pages: &[bool] = match s.orientation {
            Orientation::Auto => &[false, true],
            Orientation::Portrait => &[false],
            Orientation::Landscape => &[true],
        };
        // The best of every page and cell orientation: most prints, landscape cells first.
        let mut best: Option<(bool, i64, i64, i64, i64)> = None;
        for &landscape in pages {
            let (_, trim) = self.page(landscape);
            let (aw, ah) = (trim.w as f64 - 2.0 * margin, trim.h as f64 - 2.0 * margin);
            for (w, h) in [(cw.max(ch), cw.min(ch)), (cw.min(ch), cw.max(ch))] {
                let cols = ((aw + gap as f64) / (w + gap) as f64).floor().max(0.0) as i64;
                let rows = ((ah + gap as f64) / (h + gap) as f64).floor().max(0.0) as i64;
                if cols * rows > best.map_or(0, |b| b.1 * b.2) {
                    best = Some((landscape, cols, rows, w, h));
                }
            }
        }
        let Some((landscape, cols, rows, w, h)) = best else {
            return Err(format!("a {cw_mm} x {ch_mm} mm print does not fit on {}", s.paper.name));
        };
        let order: Vec<usize> = copies(frames).collect();
        for chunk in order.chunks((cols * rows) as usize) {
            let (mut page, trim) = self.page(landscape);
            let (gw, gh) = (cols * w + (cols - 1) * gap, rows * h + (rows - 1) * gap);
            let (x0, y0) = (trim.x + (trim.w - gw) / 2, trim.y + (trim.h - gh) / 2);
            for (k, &i) in chunk.iter().enumerate() {
                let (c, r) = (k as i64 % cols, k as i64 / cols);
                let clip = Rect { x: x0 + c * (w + gap), y: y0 + r * (h + gap), w, h };
                let cell = self.cell(frames, i, clip, s.fit, s.auto_rotate);
                let room = if r + 1 < rows { gap as f64 } else { (trim.bottom() - (y0 + gh)) as f64 };
                let below = clip.bottom() as f64 - (cell.dest[1] + cell.dest[3]).min(clip.bottom() as f64);
                self.caption(&mut page, &cell, &frames[i].caption, room + below);
                page.cells.push(cell);
            }
            if s.cut_marks {
                page.marks = self.cut_marks(trim, (x0, y0), (cols, rows), (w, h), gap);
            }
            self.pages.push(page);
        }
        Ok(())
    }

    /// Marks in the margins along every cell edge, from 1 mm off the paper edge to 1 mm off the
    /// grid, at most 6 mm long.
    fn cut_marks(&self, trim: Rect, (x0, y0): (i64, i64), (cols, rows): (i64, i64), (w, h): (i64, i64), gap: i64) -> Vec<Rect> {
        let t = self.px(0.2).round().max(1.0) as i64;
        let (off, max) = (self.px(1.0).round() as i64, self.px(6.0).round() as i64);
        let (gw, gh) = (cols * w + (cols - 1) * gap, rows * h + (rows - 1) * gap);
        let mut xs: Vec<i64> = (0..cols).flat_map(|c| [x0 + c * (w + gap), x0 + c * (w + gap) + w]).collect();
        let mut ys: Vec<i64> = (0..rows).flat_map(|r| [y0 + r * (h + gap), y0 + r * (h + gap) + h]).collect();
        xs.dedup();
        ys.dedup();
        let mut out = Vec::new();
        // (start, end) of a mark from the paper edge `a` to the grid edge `b`, nearest the grid.
        let span = |a: i64, b: i64| -> Option<(i64, i64)> {
            let (lo, hi) = (a + off, b - off);
            (hi - lo >= off).then(|| (lo.max(hi - max), hi))
        };
        for &x in &xs {
            let x = x - t / 2;
            if let Some((a, b)) = span(trim.y, y0) {
                out.push(Rect { x, y: a, w: t, h: b - a });
            }
            if let Some((a, b)) = span(-(trim.bottom()), -(y0 + gh)) {
                out.push(Rect { x, y: -b, w: t, h: b - a });
            }
        }
        for &y in &ys {
            let y = y - t / 2;
            if let Some((a, b)) = span(trim.x, x0) {
                out.push(Rect { x: a, y, w: b - a, h: t });
            }
            if let Some((a, b)) = span(-(trim.x + trim.w), -(x0 + gw)) {
                out.push(Rect { x: -b, y, w: b - a, h: t });
            }
        }
        out
    }

    fn index(&mut self, frames: &[Frame], cols: usize, header: &str) -> Result<(), String> {
        let s = self.sheet;
        if cols == 0 {
            return Err("an index needs at least 1 column".into());
        }
        let landscape = match s.orientation {
            Orientation::Auto => s.paper.w_mm.min(s.paper.h_mm) < 130.0,
            Orientation::Portrait => false,
            Orientation::Landscape => true,
        };
        let (_, trim) = self.page(landscape);
        let margin = self.px(s.border_mm.max(INDEX_MARGIN_MM));
        let gap = self.px(INDEX_GAP_MM);
        let em = self.em(s.text_mm);
        let (header_h, label_h) = (em * 1.6, em * 1.3);
        let aw = trim.w as f64 - 2.0 * margin;
        let ah = trim.h as f64 - 2.0 * margin - header_h;
        let cw = (aw - (cols - 1) as f64 * gap) / cols as f64;
        // Cells 3:2 the way most frames are.
        let portrait = frames.iter().filter(|f| f.h > f.w).count() * 2 > frames.len();
        let ch = if portrait { cw * 1.5 } else { cw / 1.5 };
        let rows = ((ah + gap) / (ch + label_h + gap)).floor() as usize;
        if cw < 1.0 || rows == 0 {
            return Err(format!("{cols} columns do not fit on {}", s.paper.name));
        }
        let per = cols * rows;
        let n = frames.len().div_ceil(per).max(1);
        for p in 0..n {
            let (mut page, trim) = self.page(landscape);
            let (x0, y0) = (trim.x as f64 + margin, trim.y as f64 + margin);
            page.texts.push(Text {
                x: x0,
                y: y0 + em * 0.9,
                size: em,
                max_w: aw * 0.8,
                align: Align::Left,
                text: header.to_string(),
            });
            page.texts.push(Text { x: x0 + aw, y: y0 + em * 0.9, size: em, max_w: aw * 0.2, align: Align::Right, text: format!("{}/{}", p + 1, n) });
            for (k, i) in (p * per..((p + 1) * per).min(frames.len())).enumerate() {
                let (c, r) = ((k % cols) as f64, (k / cols) as f64);
                let x = x0 + c * (cw + gap);
                let y = y0 + header_h + r * (ch + label_h + gap);
                let clip = Rect { x: x.round() as i64, y: y.round() as i64, w: cw.round() as i64, h: ch.round() as i64 };
                let f = &frames[i];
                let (fw, fh) = (f.w.max(1) as f64, f.h.max(1) as f64);
                page.cells.push(Cell { frame: i, clip, dest: place(clip, fw, fh, Fit::Fit), quarter: false });
                page.texts.push(Text {
                    x: x + cw / 2.0,
                    y: y + ch + label_h * 0.5 + self.px(s.text_mm) / 2.0,
                    size: em,
                    max_w: cw,
                    align: Align::Centre,
                    text: f.label.clone(),
                });
            }
            self.pages.push(page);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(w: usize, h: usize, label: &str, copies: usize) -> Frame {
        Frame { w, h, label: label.into(), caption: String::new(), copies }
    }

    /// A 3:2 frame on a 4x6 at 300 dpi: one landscape page, filled edge to edge, no turn.
    #[test]
    fn single_4x6() {
        let sheet = Sheet::new(paper("4x6").unwrap(), Layout::Single);
        let p = plan(&sheet, &[frame(3000, 2000, "1", 2), frame(2000, 3000, "2", 1)], "").unwrap();
        assert_eq!(p.pages.len(), 3, "copies follow each other");
        let a = &p.pages[0];
        assert_eq!((a.w, a.h), (1800, 1200));
        assert!(!a.cells[0].quarter);
        assert_eq!(a.cells[0].dest, [0.0, 0.0, 1800.0, 1200.0]);
        // The portrait frame gets a portrait page.
        assert_eq!((p.pages[2].w, p.pages[2].h), (1200, 1800));
        assert!(p.notes.is_empty());
    }

    /// Fixed landscape orientation turns a portrait frame; Fit with a border leaves the caption
    /// room below the picture; Fill on SELPHY Postcard runs into the bleed and crops the long side.
    #[test]
    fn rotation_fit_caption_bleed() {
        let mut sheet = Sheet::new(paper("4x6").unwrap(), Layout::Single);
        sheet.orientation = Orientation::Landscape;
        sheet.fit = Fit::Fit;
        sheet.border_mm = 6.0;
        let mut f = frame(2000, 3000, "17A", 1);
        f.caption = "17A".into();
        let p = plan(&sheet, &[f], "").unwrap();
        let c = p.pages[0].cells[0];
        assert!(c.quarter);
        assert_eq!(c.need(), (c.dest[3].ceil() as usize, c.dest[2].ceil() as usize));
        assert_eq!(p.pages[0].texts.len(), 1);

        let sheet = Sheet::new(paper("selphy-postcard").unwrap(), Layout::Single);
        let p = plan(&sheet, &[frame(3000, 2000, "1", 1)], "").unwrap();
        let pg = &p.pages[0];
        let b = (2.0 / 25.4 * 300.0f64).round() as usize;
        assert_eq!((pg.w, pg.h), (1748 + 2 * b, 1181 + 2 * b));
        let d = pg.cells[0].dest;
        assert!(d[2] > pg.w as f64 && (d[3] - pg.h as f64).abs() < 1e-9, "fills the height, crops the width");
    }

    /// Two 4x6 prints on A4 with cut marks; a third copy starts a second sheet.
    #[test]
    fn grid_a4() {
        let sheet = Sheet::new(paper("a4").unwrap(), Layout::Grid { cell_w_mm: 101.6, cell_h_mm: 152.4, gap_mm: 0.0 });
        let p = plan(&sheet, &[frame(3000, 2000, "1", 3)], "").unwrap();
        assert_eq!(p.pages.len(), 2);
        assert_eq!(p.pages[0].cells.len(), 2);
        assert_eq!(p.pages[1].cells.len(), 1);
        let c = p.pages[0].cells[0].clip;
        assert_eq!((c.w, c.h), (1800, 1200));
        assert!(!p.pages[0].marks.is_empty());
        for m in &p.pages[0].marks {
            assert!(m.x >= 0 && m.y >= 0 && m.x + m.w <= p.pages[0].w as i64 && m.y + m.h <= p.pages[0].h as i64);
        }
        // Captions open a gap, so every print gets its caption.
        let mut f = frame(3000, 2000, "1", 2);
        f.caption = "1".into();
        let p = plan(&sheet, &[f], "").unwrap();
        assert_eq!((p.pages[0].cells.len(), p.pages[0].texts.len()), (2, 2));
        assert!(p.notes.is_empty(), "{:?}", p.notes);
        assert!(plan(&Sheet { layout: Layout::Grid { cell_w_mm: 300.0, cell_h_mm: 400.0, gap_mm: 0.0 }, ..sheet }, &[frame(3, 2, "1", 1)], "").is_err());
    }

    /// 30 frames, 6 across on a 4x6 index: two sheets, labels and headers on both, every frame once.
    #[test]
    fn index_pages() {
        let sheet = Sheet::new(paper("4x6").unwrap(), Layout::Index { cols: 6 });
        let frames: Vec<Frame> = (0..30).map(|i| frame(3000, 2000, &format!("{i}"), 2)).collect();
        let p = plan(&sheet, &frames, "roll").unwrap();
        let per = p.pages[0].cells.len();
        assert!((18..30).contains(&per), "{per} frames per sheet");
        assert_eq!(p.pages.iter().map(|pg| pg.cells.len()).sum::<usize>(), 30);
        assert_eq!(p.pages[1].texts[1].text, format!("2/{}", p.pages.len()));
        assert!(p.notes.is_empty());
    }

    #[test]
    fn low_resolution_note() {
        let sheet = Sheet::new(paper("8x10").unwrap(), Layout::Single);
        let p = plan(&sheet, &[frame(1500, 1000, "5", 2)], "").unwrap();
        assert_eq!(p.notes.len(), 1, "{:?}", p.notes);
    }
}
