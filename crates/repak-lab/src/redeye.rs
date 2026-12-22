//! Red-eye removal (ours; docs/design/gui.md §7.8): a click near a flash-lit pupil finds the
//! round red patch around it ([`find`]); the frame keeps the patch as an [`Eye`] in strip
//! coordinates, and every rendering of the frame turns the red and magenta pixels of that patch to
//! a dark neutral grey ([`fix_rgb8`], [`fix_x`]), after the colour and the adjustments, before the
//! frame is turned. Near-white catchlights and skin around the pupil are left alone.

use crate::roll::FrameBox;

/// Red-eye is parked (user decision 2026-12-22: it did not work on the test photo; no tool in
/// the app, saved eyes are kept in edits.toml but not applied) until it can be tested properly.
pub const PARKED: bool = true;

/// The most eyes one frame keeps.
pub const MAX_EYES: usize = 16;

/// One fixed eye: the centre of its red patch in registered strip coordinates (roll line,
/// pixel) and the radius the fix reaches, in strip pixels. Strip coordinates stay on the eye
/// whatever the frame's orientation or box edits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Eye {
    pub line: u32,
    pub px: u32,
    pub r: u32,
}

/// A frame's fixed eyes (at most [`MAX_EYES`]), kept inline so a frame box stays `Copy`.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct RedEyes {
    n: u8,
    e: [Eye; MAX_EYES],
}

impl std::fmt::Debug for RedEyes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.as_slice()).finish()
    }
}

impl RedEyes {
    /// The first [`MAX_EYES`] of `v`.
    pub fn from_slice(v: &[Eye]) -> RedEyes {
        let mut r = RedEyes::default();
        for e in v {
            r.push(*e);
        }
        r
    }

    pub fn as_slice(&self) -> &[Eye] {
        &self.e[..self.n as usize]
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    pub fn len(&self) -> usize {
        self.n as usize
    }

    /// Adds `e`; false when the frame already has [`MAX_EYES`].
    pub fn push(&mut self, e: Eye) -> bool {
        if self.len() == MAX_EYES {
            return false;
        }
        self.e[self.len()] = e;
        self.n += 1;
        true
    }

    /// Takes out eye `i`, keeping the others in order.
    pub fn remove(&mut self, i: usize) {
        let n = self.len();
        if i < n {
            self.e.copy_within(i + 1..n, i);
            self.e[n - 1] = Eye::default();
            self.n -= 1;
        }
    }
}

/// A patch in image pixel coordinates: centre and radius.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spot {
    pub x: f64,
    pub y: f64,
    pub r: f64,
}

/// The eyes of box `b` as patches of its frame image of `w` x `h` pixels before turning (film
/// travel along the width, the box's first pixel at the top; any scale).
pub fn spots(b: &FrameBox, w: usize, h: usize) -> Vec<Spot> {
    let (sx, sy) = (w as f64 / b.lines() as f64, h as f64 / b.pixels() as f64);
    b.red_eyes
        .as_slice()
        .iter()
        .map(|e| Spot {
            x: (e.line as f64 - b.first_line as f64 + 0.5) * sx - 0.5,
            y: (e.px as f64 - b.first_px as f64 + 0.5) * sy - 0.5,
            r: e.r as f64 * (sx + sy) / 2.0,
        })
        .collect()
}

/// How far from a click [`find`] looks for the pupil, in pixels of an image `w` x `h` (a frame
/// at any scale): 4 % of its short side.
pub fn search_radius(w: usize, h: usize) -> f64 {
    (0.04 * w.min(h) as f64).max(6.0)
}

/// How much red stands above green and blue (0..1), on display values 0..1.
fn redness(p: [f32; 3]) -> f32 {
    let m = p[1].max(p[2]);
    if p[0] <= 0.0 { 0.0 } else { ((p[0] - m) / p[0]).max(0.0) }
}

fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The red pupil nearest to (`cx`, `cy`) in the 8-bit RGB image `rgb` (`w` x `h`, interleaved),
/// looked for within `search` pixels ([`search_radius`]). The spot near the click must be redder
/// and darker than its surroundings, judged against them rather than fixed levels, so a dull,
/// dark red pupil on warm skin counts as well as a bright one; its extent comes from its darkness
/// (rays from its centre), so grain and weak red do not break it up. `None`: no red eye there
/// (nothing redder and darker than its surroundings, or a long or large area such as lips or
/// clothing).
pub fn find(rgb: &[u8], w: usize, h: usize, cx: f64, cy: f64, search: f64) -> Option<Spot> {
    if w == 0 || h == 0 || rgb.len() < w * h * 3 {
        return None;
    }
    let (x0, x1) = ((cx - search).floor().max(0.0) as usize, ((cx + search).ceil().max(0.0) as usize).min(w - 1));
    let (y0, y1) = ((cy - search).floor().max(0.0) as usize, ((cy + search).ceil().max(0.0) as usize).min(h - 1));
    if x0 > x1 || y0 > y1 {
        return None;
    }
    let (ww, wh) = (x1 - x0 + 1, y1 - y0 + 1);
    let d2 = |x: usize, y: usize| (x as f64 - cx).powi(2) + (y as f64 - cy).powi(2);
    let inside = |x: usize, y: usize| d2(x, y) <= search * search;
    // Redness and lightness of the window, each smoothed by a box mean over (2k+1)^2 pixels.
    let px = |x: usize, y: usize| {
        let i = (y * w + x) * 3;
        [rgb[i] as f32 / 255.0, rgb[i + 1] as f32 / 255.0, rgb[i + 2] as f32 / 255.0]
    };
    let k = ((search / 40.0).round() as usize).max(1);
    let smooth = |f: &dyn Fn([f32; 3]) -> f32| {
        let raw: Vec<f32> = (0..wh).flat_map(|j| (0..ww).map(move |i| (x0 + i, y0 + j))).map(|(x, y)| f(px(x, y))).collect();
        let mut sm = vec![0f32; raw.len()];
        for j in 0..wh {
            for i in 0..ww {
                let (a, b) = (j.saturating_sub(k), (j + k).min(wh - 1));
                let (c, d) = (i.saturating_sub(k), (i + k).min(ww - 1));
                let s: f32 = (a..=b).flat_map(|jj| (c..=d).map(move |ii| jj * ww + ii)).map(|q| raw[q]).sum();
                sm[j * ww + i] = s / ((b - a + 1) * (d - c + 1)) as f32;
            }
        }
        sm
    };
    let red = smooth(&redness);
    let light = smooth(&|p| (p[0] + p[1] + p[2]) / 3.0);
    // The surroundings: the medians of the search circle. Near the click (a sixth of the search
    // radius): the reddest and the darkest spot. A red eye is redder and darker than its
    // surroundings; the pupil is told from them by its darkness, which stays even where the red
    // is weak or grainy.
    let near = (search / 6.0).max(2.0);
    let (mut reds, mut lights) = (Vec::new(), Vec::new());
    let (mut top, mut dark) = (f32::MIN, f32::MAX);
    let mut seed = (cx.round().max(0.0) as usize, cy.round().max(0.0) as usize);
    for j in 0..wh {
        for i in 0..ww {
            let (x, y) = (x0 + i, y0 + j);
            if !inside(x, y) {
                continue;
            }
            let q = j * ww + i;
            reds.push(red[q]);
            lights.push(light[q]);
            if d2(x, y) <= near * near {
                top = top.max(red[q]);
                if light[q] < dark {
                    (dark, seed) = (light[q], (x, y));
                }
            }
        }
    }
    if reds.is_empty() {
        return None;
    }
    reds.sort_by(f32::total_cmp);
    lights.sort_by(f32::total_cmp);
    let (base, lbase) = (reds[reds.len() / 2], lights[lights.len() / 2]);
    if top < 0.3 || top - base < 0.06 || lbase - dark < 0.1 {
        return None;
    }
    let thr = (lbase + dark) / 2.0;
    let (sx, sy) = seed;
    // A pupil sample: darker than halfway between the pupil and its surroundings, or a near-white
    // catchlight.
    let pupil = |x: usize, y: usize| {
        let p = px(x, y);
        light[(y - y0) * ww + x - x0] <= thr || p[0] + p[1] + p[2] > 3.0 * 0.85
    };
    // Rays from a centre in 16 directions, each ending before the first `gap` samples in a row
    // that are not pupil (shorter gaps are grain or a catchlight's rim); a ray that reaches the
    // search circle counts as its full length. The pupil's size is the typical ray, so a leak
    // into lashes along one or two rays does not count; rays of very different lengths mean a
    // long shape (lips), long rays a large area.
    const DIRS: usize = 16;
    let gap = ((search / 16.0).round() as usize).max(2);
    let dir = |d: usize| {
        let a = d as f64 * std::f64::consts::TAU / DIRS as f64;
        (a.cos(), a.sin())
    };
    let cast = |cx: f64, cy: f64| {
        let mut len = [search; DIRS];
        for (d, l) in len.iter_mut().enumerate() {
            let (dx, dy) = dir(d);
            let mut miss = 0;
            let mut t = 0.0;
            while t < search {
                t += 1.0;
                let (x, y) = ((cx + dx * t).round(), (cy + dy * t).round());
                if x < x0 as f64 || y < y0 as f64 || x > x1 as f64 || y > y1 as f64 || !inside(x as usize, y as usize) {
                    break;
                }
                if pupil(x as usize, y as usize) {
                    miss = 0;
                } else {
                    miss += 1;
                    if miss == gap {
                        *l = t - gap as f64;
                        break;
                    }
                }
            }
        }
        let mut sorted = len;
        sorted.sort_by(f64::total_cmp);
        (len, sorted[DIRS / 4], sorted[DIRS / 2], sorted[DIRS * 3 / 4])
    };
    // Start at the pupil sample nearest the click, then move to the centre the rays give (half
    // the difference of opposite rays, over the pairs that do not leak) a few times.
    let near = (search / 6.0).max(2.0);
    let mut start = (sx as f64, sy as f64);
    let mut best = f64::MAX;
    for y in y0..=y1 {
        for x in x0..=x1 {
            let d = d2(x, y);
            if d <= near * near && d < best && pupil(x, y) {
                (best, start) = (d, (x as f64, y as f64));
            }
        }
    }
    let (mut px, mut py) = start;
    let mut rays = cast(px, py);
    for _ in 0..4 {
        let (len, _, q50, _) = rays;
        let (mut ox, mut oy, mut m) = (0.0, 0.0, 0.0);
        for d in 0..DIRS / 2 {
            let (a, b) = (len[d], len[d + DIRS / 2]);
            if a <= 1.5 * q50 && b <= 1.5 * q50 {
                let (dx, dy) = dir(d);
                (ox, oy, m) = (ox + (a - b) / 2.0 * dx, oy + (a - b) / 2.0 * dy, m + 1.0);
            }
        }
        if m == 0.0 || (ox / m * 2.0).hypot(oy / m * 2.0) < 0.5 {
            break;
        }
        let (nx, ny) = (px + ox / m * 2.0, py + oy / m * 2.0);
        if (nx - cx).hypot(ny - cy) > search / 2.0 {
            break;
        }
        (px, py) = (nx, ny);
        rays = cast(px, py);
    }
    let (_, q25, q50, q75) = rays;
    if q50 < 1.0 || q50 >= 0.6 * search || q75 > 2.0 * q25.max(1.0) {
        return None;
    }
    // A margin for the pupil's soft edge.
    Some(Spot { x: px, y: py, r: (q50 + 0.5) * 1.2 + 0.5 })
}

/// Pixel access for the fix, in display values 0..1 as the 8-bit files show them.
trait Pixels {
    fn get(&self, i: usize) -> [f32; 3];
    fn set(&mut self, i: usize, v: [f32; 3]);
}

struct Rgb8<'a>(&'a mut [u8]);

impl Pixels for Rgb8<'_> {
    fn get(&self, i: usize) -> [f32; 3] {
        [self.0[i * 3] as f32 / 255.0, self.0[i * 3 + 1] as f32 / 255.0, self.0[i * 3 + 2] as f32 / 255.0]
    }
    fn set(&mut self, i: usize, v: [f32; 3]) {
        for (c, v) in v.into_iter().enumerate() {
            self.0[i * 3 + c] = (v * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
}

/// The plain rendering's display values ([`crate::roll::Roll::frame_x`]): 8-bit output is
/// `x ^ (1 / GAMMA)`, so the fix works on those values and writes red back through the gamma.
struct Linear<'a>(&'a mut [f32]);

const GAMMA: f32 = crate::session::scan::GAMMA as f32;

impl Pixels for Linear<'_> {
    fn get(&self, i: usize) -> [f32; 3] {
        std::array::from_fn(|c| self.0[i * 3 + c].clamp(0.0, 1.0).powf(1.0 / GAMMA))
    }
    fn set(&mut self, i: usize, v: [f32; 3]) {
        for (c, v) in v.into_iter().enumerate() {
            self.0[i * 3 + c] = v.clamp(0.0, 1.0).powf(GAMMA);
        }
    }
}

/// How dark the fix makes the pupil: the eye's own dark level (or the pixel's green and blue, if
/// darker) times this.
const DARKEN: f32 = 0.9;

fn lightness(v: [f32; 3]) -> f32 {
    (v[0] + v[1] + v[2]) / 3.0
}

/// How far red (or, for the magenta glow a flash leaves around a catchlight, red or blue) stands
/// above green (0..1). Skin stays below about 0.3; a red pupil, its glow and a red-brown iris lie
/// above.
fn glow(v: [f32; 3]) -> f32 {
    let m = v[0].max(v[2]);
    if m <= 0.0 || v[0] < v[2] * 0.8 { 0.0 } else { ((m - v[1]) / m).max(0.0) }
}

/// The fix on `p` (`w` x `h`): inside each spot, red and magenta pixels ([`glow`]: the red pupil,
/// the glow round its catchlight, a red-brown iris) become a dark neutral grey at the eye's own
/// dark level (its darkest tenth), so a glow lighter than the iris goes as dark as the rest of the
/// pupil. Fully in the inner three quarters of the radius and fading out to its edge. The test
/// runs on each pixel's neighbourhood too, so grain at the edge of the red leaves no speckles.
/// Skin and catchlights, which are not red, keep their values exactly.
fn fix(p: &mut impl Pixels, w: usize, h: usize, spots: &[Spot]) {
    for s in spots {
        if s.r <= 0.0 {
            continue;
        }
        let span = |c: f64, n: usize| ((c - s.r).floor().max(0.0) as usize, ((c + s.r).ceil() + 1.0).clamp(0.0, n as f64) as usize);
        let dist = |x: usize, y: usize| ((x as f64 - s.x).powi(2) + (y as f64 - s.y).powi(2)).sqrt() / s.r;
        let ((x0, x1), (y0, y1)) = (span(s.x, w), span(s.y, h));
        let mut inner: Vec<f32> =
            (y0..y1).flat_map(|y| (x0..x1).map(move |x| (x, y))).filter(|&(x, y)| dist(x, y) < 1.0).map(|(x, y)| lightness(p.get(y * w + x))).collect();
        if inner.is_empty() {
            continue;
        }
        inner.sort_by(f32::total_cmp);
        let dark = inner[inner.len() / 10];
        // The glow test on the mean colour of each pixel's neighbourhood, so grain at the edge of
        // the red does not leave speckles; taken before any pixel changes.
        let n = ((s.r / 8.0).round() as usize).max(1);
        let (sw, sh) = (x1 - x0, y1 - y0);
        let px: Vec<[f32; 3]> = (y0..y1).flat_map(|y| (x0..x1).map(move |x| (x, y))).map(|(x, y)| p.get(y * w + x)).collect();
        let red: Vec<f32> = (0..sh)
            .flat_map(|j| (0..sw).map(move |i| (i, j)))
            .map(|(i, j)| {
                let (a, b, c, d) = (j.saturating_sub(n), (j + n).min(sh - 1), i.saturating_sub(n), (i + n).min(sw - 1));
                let mut m = [0f32; 3];
                for jj in a..=b {
                    for ii in c..=d {
                        let q = px[jj * sw + ii];
                        m = [m[0] + q[0], m[1] + q[1], m[2] + q[2]];
                    }
                }
                glow(m)
            })
            .collect();
        for y in y0..y1 {
            for x in x0..x1 {
                let d = dist(x, y);
                if d >= 1.0 {
                    continue;
                }
                let i = y * w + x;
                let v = px[(y - y0) * sw + x - x0];
                let feather = ((1.0 - d as f32) / 0.25).min(1.0);
                let k = feather
                    * smoothstep(0.28, 0.4, red[(y - y0) * sw + x - x0])
                    * smoothstep(0.24, 0.3, glow(v))
                    * (1.0 - smoothstep(0.8, 0.9, lightness(v)));
                if k > 0.0 {
                    let target = DARKEN * v[1].min(v[2]).min(dark);
                    p.set(i, v.map(|c| c + k * (target - c)));
                }
            }
        }
    }
}

/// The fix on patches `spots` of an 8-bit RGB image (`w` x `h`, interleaved).
pub fn fix_spots_rgb8(rgb: &mut [u8], w: usize, h: usize, spots: &[Spot]) {
    fix(&mut Rgb8(rgb), w, h, spots);
}

/// The eyes of box `b` fixed in its 8-bit frame image `rgb` (`w` x `h`, not turned): Kodak's
/// rendering and the plain 8-bit output. Nothing changes for a frame without eyes.
pub fn fix_rgb8(b: &FrameBox, w: usize, h: usize, rgb: &mut [u8]) {
    if !b.red_eyes.is_empty() {
        fix(&mut Rgb8(rgb), w, h, &spots(b, w, h));
    }
}

/// The eyes of box `b` fixed in its plain display values `x` (`w` x `h`, not turned, after the
/// adjustments): the 16-bit files, the same pixels as [`fix_rgb8`] gives the 8-bit ones.
pub fn fix_x(b: &FrameBox, w: usize, h: usize, x: &mut [f32]) {
    if !b.red_eyes.is_empty() {
        fix(&mut Linear(x), w, h, &spots(b, w, h));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SKIN: [u8; 3] = [220, 170, 140];
    const PUPIL: [u8; 3] = [190, 35, 40];
    const CATCH: [u8; 3] = [250, 248, 245];

    fn image(w: usize, h: usize, paint: impl Fn(usize, usize) -> Option<[u8; 3]>) -> Vec<u8> {
        (0..h).flat_map(|y| (0..w).map(move |x| (x, y))).flat_map(|(x, y)| paint(x, y).unwrap_or(SKIN)).collect()
    }

    /// A red disc with a catchlight on skin: found from a click beside its centre; the fix makes
    /// the disc dark and neutral and leaves the catchlight and the skin exactly as they were.
    #[test]
    fn red_pupil_is_found_and_neutralised() {
        let (w, h) = (120, 100);
        let disc = |x: usize, y: usize| (x as f64 - 60.0).powi(2) + (y as f64 - 50.0).powi(2) <= 64.0;
        let catchlight = |x: usize, y: usize| (57..59).contains(&x) && (47..49).contains(&y);
        let img = image(w, h, |x, y| if catchlight(x, y) { Some(CATCH) } else if disc(x, y) { Some(PUPIL) } else { None });
        let s = find(&img, w, h, 63.0, 52.0, search_radius(w, h) * 6.0).expect("pupil found");
        assert!((s.x - 60.0).abs() < 1.0 && (s.y - 50.0).abs() < 1.0 && (9.0..14.0).contains(&s.r), "{s:?}");
        let mut out = img.clone();
        fix_spots_rgb8(&mut out, w, h, &[s]);
        for y in 0..h {
            for x in 0..w {
                let (a, b) = (&img[(y * w + x) * 3..][..3], &out[(y * w + x) * 3..][..3]);
                if disc(x, y) && !catchlight(x, y) {
                    let (lo, hi) = (*b.iter().min().unwrap(), *b.iter().max().unwrap());
                    assert!(hi <= 40 && hi - lo <= 2 && a[0] > b[0], "pupil at {x},{y}: {b:?}");
                } else {
                    assert_eq!(a, b, "untouched at {x},{y}");
                }
            }
        }
        // A click on skin with no red within reach: none.
        assert_eq!(find(&img, w, h, 10.0, 10.0, 12.0), None);
    }

    /// A dull, dark red pupil with grain on warm skin (as a flash photo on colour negative gives
    /// it): found whole, not just the reddest few pixels, and made dark and neutral.
    #[test]
    fn dull_grainy_pupil_is_found_whole() {
        let (w, h) = (200, 140);
        let disc = |x: usize, y: usize| (x as f64 - 100.0).powi(2) + (y as f64 - 70.0).powi(2) <= 100.0;
        let grain = |x: usize, y: usize, c: usize| ((x * 7919 + y * 104_729 + c * 31) % 23) as i32 - 11;
        let img: Vec<u8> = (0..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .flat_map(|(x, y)| {
                let base = if disc(x, y) { [105, 55, 55] } else { [185, 125, 120] };
                std::array::from_fn::<u8, 3, _>(|c| (base[c] + grain(x, y, c)).clamp(0, 255) as u8)
            })
            .collect();
        let s = find(&img, w, h, 102.0, 68.0, 60.0).expect("pupil found");
        assert!((s.x - 100.0).abs() < 1.5 && (s.y - 70.0).abs() < 1.5 && (9.0..16.0).contains(&s.r), "{s:?}");
        let mut out = img.clone();
        fix_spots_rgb8(&mut out, w, h, &[s]);
        let (mut fixed, mut total) = (0, 0);
        for y in 0..h {
            for x in 0..w {
                if (x as f64 - 100.0).powi(2) + (y as f64 - 70.0).powi(2) <= 49.0 {
                    let p = &out[(y * w + x) * 3..][..3];
                    total += 1;
                    fixed += usize::from(p[0] as i32 - (p[1] as i32 + p[2] as i32) / 2 <= 15);
                }
            }
        }
        assert!(fixed * 10 >= total * 9, "{fixed} of {total} pupil pixels neutral");
    }

    /// Long thin red (lips) and a large red area (clothing) are not taken for an eye.
    #[test]
    fn lips_and_large_red_areas_are_left_alone() {
        let (w, h) = (160, 100);
        let lips = image(w, h, |x, y| ((50..110).contains(&x) && (48..54).contains(&y)).then_some(PUPIL));
        assert_eq!(find(&lips, w, h, 80.0, 50.0, 40.0), None);
        assert_eq!(find(&lips, w, h, 80.0, 50.0, 100.0), None);
        let shirt = image(w, h, |x, y| (y >= 60 && x >= 20).then_some(PUPIL));
        assert_eq!(find(&shirt, w, h, 80.0, 70.0, 20.0), None);
    }

    /// Eyes in strip coordinates land on the same place of the frame image at any scale, and the
    /// 8-bit and the display-value fix change the same pixels.
    #[test]
    fn eyes_follow_the_box_at_every_scale() {
        let mut b = crate::roll::edits::auto_box(1000, 1119, 200, 299);
        b.red_eyes.push(Eye { line: 1060, px: 250, r: 10 });
        for k in [1usize, 2] {
            let (w, h) = (120 / k, 100 / k);
            let s = spots(&b, w, h)[0];
            assert!((s.x - (60.5 / k as f64 - 0.5)).abs() < 1e-9 && (s.r - 10.0 / k as f64).abs() < 1e-9, "{s:?}");
        }
        let img = image(120, 100, |x, y| ((x as f64 - 60.0).powi(2) + (y as f64 - 50.0).powi(2) <= 49.0).then_some(PUPIL));
        let mut a = img.clone();
        fix_rgb8(&b, 120, 100, &mut a);
        let lut = crate::session::scan::display_lut8();
        let to8 = |x: &[f32]| x.iter().map(|&v| lut[(v * 4095.0).round() as usize]).collect::<Vec<u8>>();
        let mut x: Vec<f32> = img.iter().map(|&v| (v as f32 / 255.0).powf(GAMMA)).collect();
        let x0 = to8(&x);
        fix_x(&b, 120, 100, &mut x);
        let x8 = to8(&x);
        let changed = |o: &[u8], from: &[u8]| (0..o.len()).filter(|&i| o[i] != from[i]).collect::<Vec<_>>();
        assert!(!changed(&a, &img).is_empty() && changed(&a, &img) == changed(&x8, &x0));
        assert!(a.iter().zip(&x8).all(|(p, q)| p.abs_diff(*q) <= 1));
        let mut none = crate::roll::edits::auto_box(1000, 1119, 200, 299);
        let mut c = img.clone();
        fix_rgb8(&none, 120, 100, &mut c);
        assert_eq!(c, img);
        none.red_eyes = RedEyes::from_slice(&[Eye { line: 1060, px: 250, r: 10 }, Eye { line: 1, px: 2, r: 3 }]);
        none.red_eyes.remove(1);
        assert_eq!(none.red_eyes, b.red_eyes);
    }
}
