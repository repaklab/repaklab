//! Red-eye removal (ours; docs/design/gui.md §7.8): a click near a flash-lit pupil finds the
//! round red patch around it ([`find`]); the frame keeps the patch as an [`Eye`] in strip
//! coordinates, and every rendering of the frame takes the red of that patch down to its green
//! and blue ([`fix_rgb8`], [`fix_x`]), after the colour and the adjustments, before the frame is
//! turned. Near-white catchlights and skin around the pupil are left alone.

use crate::roll::FrameBox;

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

/// A pupil pixel for [`find`]: red clearly above green and blue, and not dark.
fn is_red(p: [f32; 3]) -> bool {
    redness(p) >= 0.4 && p[0] >= 0.2
}

fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The red pupil nearest to (`cx`, `cy`) in the 8-bit RGB image `rgb` (`w` x `h`, interleaved),
/// looked for within `search` pixels ([`search_radius`]): the red pixel nearest the click and
/// the red pixels joined to it, if they make a compact, roughly round patch that ends inside the
/// search circle. `None`: no red eye there (nothing red, or a long or large red area such as lips
/// or clothing).
pub fn find(rgb: &[u8], w: usize, h: usize, cx: f64, cy: f64, search: f64) -> Option<Spot> {
    if w == 0 || h == 0 || rgb.len() < w * h * 3 {
        return None;
    }
    let px = |x: usize, y: usize| {
        let i = (y * w + x) * 3;
        [rgb[i] as f32 / 255.0, rgb[i + 1] as f32 / 255.0, rgb[i + 2] as f32 / 255.0]
    };
    let inside = |x: usize, y: usize| (x as f64 - cx).powi(2) + (y as f64 - cy).powi(2) <= search * search;
    let (x0, x1) = ((cx - search).floor().max(0.0) as usize, ((cx + search).ceil().max(0.0) as usize).min(w - 1));
    let (y0, y1) = ((cy - search).floor().max(0.0) as usize, ((cy + search).ceil().max(0.0) as usize).min(h - 1));
    if x0 > x1 || y0 > y1 {
        return None;
    }
    let mut seed = None;
    let mut best = f64::MAX;
    for y in y0..=y1 {
        for x in x0..=x1 {
            let d = (x as f64 - cx).powi(2) + (y as f64 - cy).powi(2);
            if d < best && inside(x, y) && is_red(px(x, y)) {
                (best, seed) = (d, Some((x, y)));
            }
        }
    }
    let (sx, sy) = seed?;
    // Region growing over the red pixels (4-neighbours); reaching the search circle's edge or
    // the image's means the red area is larger than a pupil.
    let ww = x1 - x0 + 1;
    let mut seen = vec![false; ww * (y1 - y0 + 1)];
    let mut stack = vec![(sx, sy)];
    seen[(sy - y0) * ww + sx - x0] = true;
    let (mut n, mut mx, mut my, mut mxx, mut myy, mut mxy) = (0f64, 0f64, 0f64, 0f64, 0f64, 0f64);
    let (mut bx0, mut bx1, mut by0, mut by1) = (sx, sx, sy, sy);
    while let Some((x, y)) = stack.pop() {
        let (fx, fy) = (x as f64, y as f64);
        n += 1.0;
        (mx, my) = (mx + fx, my + fy);
        (mxx, myy, mxy) = (mxx + fx * fx, myy + fy * fy, mxy + fx * fy);
        (bx0, bx1, by0, by1) = (bx0.min(x), bx1.max(x), by0.min(y), by1.max(y));
        if x == 0 || y == 0 || x + 1 == w || y + 1 == h {
            return None;
        }
        for (nx, ny) in [(x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)] {
            if !is_red(px(nx, ny)) {
                continue;
            }
            if !inside(nx, ny) || nx < x0 || nx > x1 || ny < y0 || ny > y1 {
                return None;
            }
            let k = (ny - y0) * ww + nx - x0;
            if !seen[k] {
                seen[k] = true;
                stack.push((nx, ny));
            }
        }
    }
    if n < 3.0 {
        return None;
    }
    // Round and compact: the axes of the patch's second moments within 2 : 1, and the patch
    // filling at least 45 % of its bounding box.
    let (ax, ay) = (mx / n, my / n);
    let (vxx, vyy, vxy) = (mxx / n - ax * ax + 1.0 / 12.0, myy / n - ay * ay + 1.0 / 12.0, mxy / n - ax * ay);
    let half = (vxx + vyy) / 2.0;
    let root = (((vxx - vyy) / 2.0).powi(2) + vxy * vxy).sqrt();
    let (l1, l2) = (half + root, (half - root).max(1e-9));
    let (bw, bh) = ((bx1 - bx0 + 1) as f64, (by1 - by0 + 1) as f64);
    if l1 / l2 > 4.0 || n / (bw * bh) < 0.45 {
        return None;
    }
    // The radius of the patch's box (a catchlight leaves a hole in the red), with a margin for
    // the pupil's soft edge.
    let r = (n / std::f64::consts::PI).sqrt().max((bw * bh / std::f64::consts::PI).sqrt());
    Some(Spot { x: ax, y: ay, r: r * 1.25 + 0.5 })
}

/// Pixel access for the fix, in display values 0..1 as the 8-bit files show them.
trait Pixels {
    fn get(&self, i: usize) -> [f32; 3];
    fn set_red(&mut self, i: usize, v: f32);
}

struct Rgb8<'a>(&'a mut [u8]);

impl Pixels for Rgb8<'_> {
    fn get(&self, i: usize) -> [f32; 3] {
        [self.0[i * 3] as f32 / 255.0, self.0[i * 3 + 1] as f32 / 255.0, self.0[i * 3 + 2] as f32 / 255.0]
    }
    fn set_red(&mut self, i: usize, v: f32) {
        self.0[i * 3] = (v * 255.0).round().clamp(0.0, 255.0) as u8;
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
    fn set_red(&mut self, i: usize, v: f32) {
        self.0[i * 3] = v.clamp(0.0, 1.0).powf(GAMMA);
    }
}

/// The fix on `p` (`w` x `h`): inside each spot, red pixels get their red pulled down to the mean
/// of green and blue, fully in the inner three quarters of the radius and fading out to its edge,
/// and the more so the redder they are. Pixels that are not red (skin, catchlights) keep their
/// values exactly.
fn fix(p: &mut impl Pixels, w: usize, h: usize, spots: &[Spot]) {
    for s in spots {
        if s.r <= 0.0 {
            continue;
        }
        let span = |c: f64, n: usize| ((c - s.r).floor().max(0.0) as usize, ((c + s.r).ceil() + 1.0).clamp(0.0, n as f64) as usize);
        let ((x0, x1), (y0, y1)) = (span(s.x, w), span(s.y, h));
        for y in y0..y1 {
            for x in x0..x1 {
                let d = ((x as f64 - s.x).powi(2) + (y as f64 - s.y).powi(2)).sqrt() / s.r;
                if d >= 1.0 {
                    continue;
                }
                let i = y * w + x;
                let v = p.get(i);
                let feather = ((1.0 - d as f32) / 0.25).min(1.0);
                let k = feather * smoothstep(0.25, 0.4, redness(v)) * smoothstep(0.08, 0.16, v[0]);
                let target = (v[1] + v[2]) / 2.0;
                if k > 0.0 && target < v[0] {
                    p.set_red(i, v[0] + k * (target - v[0]));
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
                    assert!(b[0] <= 40 && b[1..] == a[1..], "pupil at {x},{y}: {b:?}");
                } else {
                    assert_eq!(a, b, "untouched at {x},{y}");
                }
            }
        }
        // A click on skin with no red within reach: none.
        assert_eq!(find(&img, w, h, 10.0, 10.0, 12.0), None);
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
