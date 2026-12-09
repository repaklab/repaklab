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
