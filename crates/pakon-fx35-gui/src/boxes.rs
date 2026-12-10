//! Frame-box editing arithmetic (pure, no UI): which edge a pointer grabs, how a drag, a nudge or
//! an add changes a box. Coordinates are registered strip lines and pixels, inclusive, as in
//! `pakon_fx35::roll::FrameBox`.

use pakon_fx35::roll::{FrameBox, Origin};

/// Smallest box a drag can make.
pub const MIN_LINES: usize = 16;
pub const MIN_PX: usize = 16;

/// What the pointer holds: some edges, or (all false) the whole box.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Grab {
    pub left: bool,
    pub right: bool,
    pub top: bool,
    pub bottom: bool,
}

/// The strip's size, for clamping.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub lines: usize,
    pub px: usize,
}

/// The box under the pointer (last box wins) and what is grabbed there. `tol_l` / `tol_p` are the
/// edge tolerances in lines / pixels.
pub fn hit(boxes: &[FrameBox], line: f64, px: f64, tol_l: f64, tol_p: f64) -> Option<(usize, Grab)> {
    for (i, b) in boxes.iter().enumerate().rev() {
        let (l0, l1) = (b.first_line as f64, b.last_line as f64 + 1.0);
        let (p0, p1) = (b.first_px as f64, b.last_px as f64 + 1.0);
        if line < l0 - tol_l || line > l1 + tol_l || px < p0 - tol_p || px > p1 + tol_p {
            continue;
        }
        let (dl, dr) = ((line - l0).abs(), (line - l1).abs());
        let (dt, db) = ((px - p0).abs(), (px - p1).abs());
        let g = Grab {
            left: dl <= tol_l && dl <= dr,
            right: dr <= tol_l && dr < dl,
            top: dt <= tol_p && dt <= db,
            bottom: db <= tol_p && db < dt,
        };
        return Some((i, g));
    }
    None
}

/// The pointer shape over the strip band (the `cursor` of `RollState`): what a press there would
/// do. Film travel (lines) runs along x, pixels along y.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cursor {
    Default = 0,
    Move = 1,
    /// Left or right edge.
    ResizeEw = 2,
    /// Top or bottom edge.
    ResizeNs = 3,
    /// Top-left or bottom-right corner.
    ResizeNwse = 4,
    /// Top-right or bottom-left corner.
    ResizeNesw = 5,
    /// Add-box mode: a click places a box.
    Crosshair = 6,
}

/// The cursor for what [`hit`] found (`None`: no box there).
pub fn cursor_for(hit: Option<Grab>, add_mode: bool) -> Cursor {
    if add_mode {
        return Cursor::Crosshair;
    }
    let Some(g) = hit else { return Cursor::Default };
    let side = g.left || g.right;
    let end = g.top || g.bottom;
    match (side, end) {
        (false, false) => Cursor::Move,
        (true, false) => Cursor::ResizeEw,
        (false, true) => Cursor::ResizeNs,
        _ if (g.left && g.top) || (g.right && g.bottom) => Cursor::ResizeNwse,
        _ => Cursor::ResizeNesw,
    }
}

fn clamp_i(v: i64, lo: i64, hi: i64) -> i64 {
    v.max(lo).min(hi.max(lo))
}

/// `orig` after the pointer moved by `dl` lines and `dp` pixels while holding `g`.
pub fn drag(orig: &FrameBox, g: Grab, dl: i64, dp: i64, lim: Limits) -> FrameBox {
    let mut b = *orig;
    let (ml, mp) = (lim.lines as i64 - 1, lim.px as i64 - 1);
    let (mut f, mut l) = (orig.first_line as i64, orig.last_line as i64);
    let (mut t, mut d) = (orig.first_px as i64, orig.last_px as i64);
    if g == Grab::default() {
        let dl = clamp_i(dl, -f, ml - l);
        let dp = clamp_i(dp, -t, mp - d);
        (f, l, t, d) = (f + dl, l + dl, t + dp, d + dp);
    } else {
        if g.left {
            f = clamp_i(f + dl, 0, l - MIN_LINES as i64 + 1);
        }
        if g.right {
            l = clamp_i(l + dl, f + MIN_LINES as i64 - 1, ml);
        }
        if g.top {
            t = clamp_i(t + dp, 0, d - MIN_PX as i64 + 1);
        }
        if g.bottom {
            d = clamp_i(d + dp, t + MIN_PX as i64 - 1, mp);
        }
    }
    (b.first_line, b.last_line, b.first_px, b.last_px) = (f as usize, l as usize, t as usize, d as usize);
    if !b.same_geometry(orig) {
        b.origin = Origin::User;
    }
    b
}

impl Grab {
    /// The same grab with left and right swapped (what it looks like on a mirrored overview).
    pub fn swapped(self) -> Grab {
        Grab { left: self.right, right: self.left, ..self }
    }

    /// The same grab with top and bottom swapped (an overview drawn upside down).
    pub fn swapped_v(self) -> Grab {
        Grab { top: self.bottom, bottom: self.top, ..self }
    }
}

/// The overview's geometry: where strip lines and pixels are drawn. Positions are in strip
/// units (lines along x, pixels along y) from the overview's top-left corner; `len` / `px_len`
/// are the overview's size in lines (columns x bin) and pixels (rows x bin).
/// A roll read backward is drawn mirrored (`mirror`), so the film runs in film order left to
/// right; `yflip` turns the strip upside down so its frames stand as the roll orientation shows
/// them (`Orient::flips_rows`). Boxes, edits and storage stay in strip lines and pixels
/// (docs/design/gui.md §4.7).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Axis {
    pub len: usize,
    pub mirror: bool,
    pub px_len: usize,
    pub yflip: bool,
}

impl Axis {
    /// Strip line (a boundary, continuous) under the display position `u`, and back: the
    /// mapping is its own inverse.
    pub fn flip(self, u: f64) -> f64 {
        if self.mirror { self.len as f64 - u } else { u }
    }

    /// Strip pixel (a boundary, continuous) under the display position `v`, and back.
    pub fn flip_px(self, v: f64) -> f64 {
        if self.yflip { self.px_len as f64 - v } else { v }
    }

    /// Where box `b` is drawn: start and length along the overview, in lines.
    pub fn span(self, b: &FrameBox) -> (f64, f64) {
        let (a, e) = (b.first_line as f64, b.last_line as f64 + 1.0);
        let start = if self.mirror { self.flip(e) } else { a };
        (start, e - a)
    }

    /// Where box `b` is drawn across the overview: start and height, in pixels.
    pub fn span_px(self, b: &FrameBox) -> (f64, f64) {
        let (a, e) = (b.first_px as f64, b.last_px as f64 + 1.0);
        let start = if self.yflip { self.flip_px(e) } else { a };
        (start, e - a)
    }

    /// A grab in strip terms as the user sees it on screen (for the pointer shape).
    pub fn shown(self, g: Grab) -> Grab {
        let g = if self.mirror { g.swapped() } else { g };
        if self.yflip { g.swapped_v() } else { g }
    }

    /// An arrow-key nudge: `dx` / `dy` in screen directions (right / down positive); `resize`
    /// moves the right and bottom edges as seen on screen.
    pub fn nudge(self, orig: &FrameBox, dx: i64, dy: i64, resize: bool, lim: Limits) -> FrameBox {
        let grab = if resize { Grab { right: true, bottom: true, ..Grab::default() } } else { Grab::default() };
        let (grab, dl) = if self.mirror { (grab.swapped(), -dx) } else { (grab, dx) };
        let (grab, dp) = if self.yflip { (grab.swapped_v(), -dy) } else { (grab, dy) };
        drag(orig, grab, dl, dp, lim)
    }
}

/// A new box of the nominal length centred on `centre_line`, over the full pixel width.
pub fn new_box(centre_line: usize, nominal: usize, lim: Limits) -> FrameBox {
    let len = nominal.min(lim.lines).max(MIN_LINES);
    let first = centre_line.saturating_sub(len / 2).min(lim.lines - len);
    FrameBox {
        first_line: first,
        last_line: first + len - 1,
        first_px: 0,
        last_px: lim.px - 1,
        origin: Origin::User,
        orient: None,
        include: true,
        adjust: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(f: usize, l: usize) -> FrameBox {
        FrameBox {
            first_line: f,
            last_line: l,
            first_px: 0,
            last_px: 1999,
            origin: Origin::Auto,
            orient: None,
            include: true,
            adjust: None,
        }
    }

    #[test]
    fn grab_drag_nudge_add() {
        let lim = Limits { lines: 12_000, px: 2000 };
        let boxes = [bx(100, 3099), bx(3300, 6299)];
        // Near the right edge of box 0, in the middle of box 1, in the gap.
        assert_eq!(hit(&boxes, 3098.0, 1000.0, 20.0, 20.0), Some((0, Grab { right: true, ..Grab::default() })));
        assert_eq!(hit(&boxes, 4500.0, 1000.0, 20.0, 20.0), Some((1, Grab::default())));
        assert_eq!(hit(&boxes, 3200.0, 1000.0, 20.0, 20.0), None);
        // Moving keeps the length and stops at the strip's end; any change makes the box the user's.
        let m = drag(&boxes[1], Grab::default(), 100_000, 0, lim);
        assert_eq!((m.first_line, m.last_line, m.origin), (9000, 11_999, Origin::User));
        let same = drag(&boxes[1], Grab::default(), 0, 0, lim);
        assert_eq!(same.origin, Origin::Auto);
        // An edge cannot cross the other.
        let r = drag(&boxes[0], Grab { left: true, ..Grab::default() }, 5000, 0, lim);
        assert_eq!((r.first_line, r.last_line), (3099 - MIN_LINES + 1, 3099));
        // Added box: nominal length, inside the strip.
        let n = new_box(11_990, 3000, lim);
        assert_eq!((n.first_line, n.last_line, n.origin), (9000, 11_999, Origin::User));
    }

    /// A backward roll's overview is drawn mirrored: display positions map back to the same
    /// strip lines, and a press, drag, nudge or add made on screen changes the right box in the
    /// screen's direction while the geometry stays in strip lines. Forward rolls are unchanged.
    #[test]
    fn mirrored_overview_maps_back_to_the_strip() {
        let lim = Limits { lines: 12_703, px: 2000 };
        let fwd = Axis { len: 12_696, mirror: false, px_len: 2000, yflip: false };
        let rev = Axis { mirror: true, ..fwd };
        for u in [0.0, 1.0, 3031.5, 12_696.0] {
            assert_eq!(rev.flip(rev.flip(u)), u);
            assert_eq!(fwd.flip(u), u);
        }
        // Boxes in strip order; film order on a backward roll is 1, 0.
        let boxes = [bx(32, 3031), bx(3232, 6231)];
        assert_eq!(fwd.span(&boxes[0]), (32.0, 3000.0));
        // Mirrored: box 1 is drawn first (left), box 0 at the right end.
        assert_eq!(rev.span(&boxes[1]), (12_696.0 - 6232.0, 3000.0));
        assert_eq!(rev.span(&boxes[0]), (12_696.0 - 3032.0, 3000.0));
        assert!(rev.span(&boxes[1]).0 < rev.span(&boxes[0]).0);
        // A click inside the drawn box 0 hits box 0; at its drawn left edge it grabs the box's
        // last line (shown as a left edge on screen).
        let (s0, w0) = rev.span(&boxes[0]);
        assert_eq!(hit(&boxes, rev.flip(s0 + w0 / 2.0), 1000.0, 20.0, 20.0), Some((0, Grab::default())));
        let g = hit(&boxes, rev.flip(s0 + 2.0), 1000.0, 20.0, 20.0).unwrap();
        assert_eq!(g, (0, Grab { right: true, ..Grab::default() }));
        assert_eq!(rev.shown(g.1), Grab { left: true, ..Grab::default() });
        // Dragging that edge 100 lines to the right on screen shortens the box at its end.
        let (from, to) = (rev.flip(s0 + 2.0), rev.flip(s0 + 102.0));
        let d = drag(&boxes[0], g.1, (to - from).round() as i64, 0, lim);
        assert_eq!((d.first_line, d.last_line), (32, 2931));
        let (ds, dw) = rev.span(&d);
        assert_eq!((ds, ds + dw), (s0 + 100.0, s0 + w0));
        // Moving the whole box right on screen moves it toward the strip's start.
        let m = drag(&boxes[1], Grab::default(), (rev.flip(500.0) - rev.flip(400.0)).round() as i64, 0, lim);
        assert_eq!((m.first_line, m.last_line), (3132, 6131));
        // Arrow keys: right moves right on screen; Ctrl+right widens the screen-right edge, which
        // is the box's first line.
        let n = rev.nudge(&boxes[1], 1, 0, false, lim);
        assert_eq!((n.first_line, n.last_line), (3231, 6230));
        let r = rev.nudge(&boxes[1], 1, 1, true, lim);
        assert_eq!((r.first_line, r.last_line, r.last_px), (3231, 6231, 1999));
        let rf = fwd.nudge(&boxes[1], 1, 0, true, lim);
        assert_eq!((rf.first_line, rf.last_line), (3232, 6232));
        // Add box at a display position: centred on the strip line drawn there.
        let a = new_box(rev.flip(1500.0) as usize, 3000, lim);
        assert_eq!((a.first_line, a.last_line), (12_696 - 1500 - 1500, 12_696 - 1500 + 1499));
    }

    /// The overview follows the roll orientation: upside down (yflip) for a forward roll in the
    /// standard orientation, mirrored only for a backward one. Drawn positions map back to the
    /// same strip lines and pixels, and drags / nudges act in the screen's directions.
    #[test]
    fn oriented_overview_maps_back_to_the_strip() {
        use pakon_fx35::roll::Orient;
        let lim = Limits { lines: 12_703, px: 2000 };
        let ax = |backward: bool| Axis { len: 12_696, mirror: backward, px_len: 2000, yflip: Orient::standard(backward).flips_rows() };
        let (fwd, rev) = (ax(false), ax(true));
        assert!(fwd.yflip && !fwd.mirror && rev.mirror && !rev.yflip);
        // A box over the strip's top part (pixels 100..1499) is drawn at the bottom when flipped.
        let mut b = bx(32, 3031);
        (b.first_px, b.last_px) = (100, 1499);
        assert_eq!(fwd.span_px(&b), (500.0, 1400.0));
        assert_eq!(rev.span_px(&b), (100.0, 1400.0));
        for v in [0.0, 499.5, 2000.0] {
            assert_eq!(fwd.flip_px(fwd.flip_px(v)), v);
        }
        // A press at the drawn top edge grabs the strip's last pixel (shown as the top edge).
        let (s, h) = fwd.span_px(&b);
        let g = hit(&[b], 1500.0, fwd.flip_px(s + 2.0), 20.0, 20.0).unwrap();
        assert_eq!(g, (0, Grab { bottom: true, ..Grab::default() }));
        assert_eq!(fwd.shown(g.1), Grab { top: true, ..Grab::default() });
        // Dragging it 100 down on screen lowers last_px by 100; the drawn top moves down 100.
        let d = drag(&b, g.1, 0, (fwd.flip_px(s + 102.0) - fwd.flip_px(s + 2.0)).round() as i64, lim);
        assert_eq!((d.first_px, d.last_px), (100, 1399));
        assert_eq!(fwd.span_px(&d), (s + 100.0, h - 100.0));
        // Arrow down moves the box down on screen (toward pixel 0); Ctrl+down grows the screen
        // bottom edge, which is first_px.
        let n = fwd.nudge(&b, 0, 1, false, lim);
        assert_eq!((n.first_px, n.last_px), (99, 1498));
        let r = fwd.nudge(&b, 0, 1, true, lim);
        assert_eq!((r.first_line, r.last_line, r.first_px, r.last_px), (32, 3031, 99, 1499));
        // Unflipped (backward roll): screen down is pixel up, as before.
        let nr = rev.nudge(&b, 0, 1, false, lim);
        assert_eq!((nr.first_px, nr.last_px), (101, 1500));
    }

    /// The cursor follows the same hit-test a press uses: edges resize, corners resize both
    /// ways, inside moves, outside nothing, add mode a crosshair.
    #[test]
    fn cursor_matches_the_hit_test() {
        let boxes = [bx(100, 3099)];
        let at = |l: f64, p: f64| cursor_for(hit(&boxes, l, p, 20.0, 20.0).map(|h| h.1), false);
        assert_eq!(at(100.0, 1000.0), Cursor::ResizeEw);
        assert_eq!(at(3100.0, 1000.0), Cursor::ResizeEw);
        assert_eq!(at(1500.0, 0.0), Cursor::ResizeNs);
        assert_eq!(at(1500.0, 2000.0), Cursor::ResizeNs);
        assert_eq!(at(100.0, 0.0), Cursor::ResizeNwse);
        assert_eq!(at(3100.0, 2000.0), Cursor::ResizeNwse);
        assert_eq!(at(3100.0, 0.0), Cursor::ResizeNesw);
        assert_eq!(at(100.0, 2000.0), Cursor::ResizeNesw);
        assert_eq!(at(1500.0, 1000.0), Cursor::Move);
        assert_eq!(at(5000.0, 1000.0), Cursor::Default);
        assert_eq!(cursor_for(None, true), Cursor::Crosshair);
        // A corner drag really moves both edges it shows.
        let g = hit(&boxes, 3100.0, 0.0, 20.0, 20.0).unwrap().1;
        let d = drag(&boxes[0], g, 50, 30, Limits { lines: 12_000, px: 2000 });
        assert_eq!((d.last_line, d.first_px), (3149, 30));
    }
}
