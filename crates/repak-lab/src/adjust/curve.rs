//! Tone curves (docs/design/gui.md §7.9): control points on a 0..=255 grid, interpolated with a
//! monotone cubic (Fritsch-Carlson), so the curve never overshoots its points: between two points
//! it stays within their outputs, and it is monotonic wherever the points are. Our own code.
//!
//! A curve maps the tone `t` (0 = the darkest print tone the rendering shows, 1 = the lightest;
//! [`super::Domain::lo`] / [`super::Domain::hi`]) to a new tone. Outside 0..1 it continues with
//! slope 1 from its ends, so nothing folds back.

/// At most this many points, endpoints included.
pub const MAX_POINTS: usize = 16;
/// Samples of the tabulated curve over 0..=1 (plus one).
const LUT_N: usize = 1024;
/// Points closer than this in x (grid units) are not added.
pub const MIN_GAP: u8 = 3;

/// A tone curve: `n` points sorted by strictly rising x, first x 0, last x 255; `n` 0 is the
/// identity ((0,0) to (255,255)). Unused points are zero, so equality is equality of curves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Curve {
    n: u8,
    p: [[u8; 2]; MAX_POINTS],
}

impl Default for Curve {
    fn default() -> Curve {
        Curve::IDENTITY
    }
}

impl Curve {
    pub const IDENTITY: Curve = Curve { n: 0, p: [[0; 2]; MAX_POINTS] };

    /// The default curve (stored as nothing).
    pub fn is_identity(&self) -> bool {
        self.n == 0
    }

    /// No effect on any value: every point on the diagonal (anchors the user placed but did not
    /// move). Such a curve is kept (the anchors are the user's) but skipped when applying.
    pub fn is_neutral(&self) -> bool {
        self.points().iter().all(|&(x, y)| x == y)
    }

    /// The control points, endpoints included.
    pub fn points(&self) -> Vec<(u8, u8)> {
        if self.n == 0 {
            return vec![(0, 0), (255, 255)];
        }
        self.p[..self.n as usize].iter().map(|q| (q[0], q[1])).collect()
    }

    /// A curve from points in any order: sorted, the first of equal x kept, endpoints (0,0) and
    /// (255,255) added when x 0 or 255 is missing, interior points beyond [`MAX_POINTS`] dropped.
    pub fn from_points(pts: &[(u8, u8)]) -> Curve {
        let mut v: Vec<(u8, u8)> = pts.to_vec();
        v.sort_by_key(|p| p.0);
        v.dedup_by_key(|p| p.0);
        if v.first().is_none_or(|p| p.0 != 0) {
            v.insert(0, (0, 0));
        }
        if v.last().is_none_or(|p| p.0 != 255) {
            v.push((255, 255));
        }
        if v.len() > MAX_POINTS {
            let last = v[v.len() - 1];
            v.truncate(MAX_POINTS - 1);
            v.push(last);
        }
        if v == [(0, 0), (255, 255)] {
            return Curve::IDENTITY;
        }
        let mut c = Curve { n: v.len() as u8, p: [[0; 2]; MAX_POINTS] };
        for (i, q) in v.iter().enumerate() {
            c.p[i] = [q.0, q.1];
        }
        c
    }

    /// Adds a point; `None` when the curve is full or another point is within [`MIN_GAP`] in x.
    /// Returns the new curve and the point's index.
    pub fn inserted(&self, x: u8, y: u8) -> Option<(Curve, usize)> {
        let mut v = self.points();
        if v.len() >= MAX_POINTS || v.iter().any(|p| p.0.abs_diff(x) < MIN_GAP) {
            return None;
        }
        let i = v.iter().position(|p| p.0 > x).unwrap_or(v.len());
        v.insert(i, (x, y));
        Some((Curve::from_points(&v), i))
    }

    /// Point `i` moved to (x, y): x stays strictly between its neighbours' x; the endpoints keep
    /// their x (only their output moves).
    pub fn moved(&self, i: usize, x: u8, y: u8) -> Curve {
        let mut v = self.points();
        if i >= v.len() {
            return *self;
        }
        let x = if i == 0 || i == v.len() - 1 { v[i].0 } else { x.clamp(v[i - 1].0 + 1, v[i + 1].0 - 1) };
        v[i] = (x, y);
        Curve::from_points(&v)
    }

    /// Point `i` taken out (the endpoints stay).
    pub fn removed(&self, i: usize) -> Curve {
        let mut v = self.points();
        if i == 0 || i + 1 >= v.len() {
            return *self;
        }
        v.remove(i);
        Curve::from_points(&v)
    }

    /// The point nearest to (x, y) (grid units) within distance `r`.
    pub fn nearest(&self, x: f32, y: f32, r: f32) -> Option<usize> {
        self.points()
            .iter()
            .enumerate()
            .map(|(i, p)| (i, (p.0 as f32 - x).hypot(p.1 as f32 - y)))
            .filter(|&(_, d)| d <= r)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i)
    }

    /// The curve at `x` (0..=1 in, 0..=1 out), straight from the spline.
    pub fn eval(&self, x: f32) -> f32 {
        Spline::new(&self.points()).eval(x as f64) as f32
    }

    /// The curve tabulated for fast use on images.
    pub fn lut(&self) -> Lut {
        let s = Spline::new(&self.points());
        Lut((0..=LUT_N).map(|i| s.eval(i as f64 / LUT_N as f64) as f32).collect())
    }

    /// `x/y,x/y,...` (export.txt's log and the GUI's curve messages).
    pub fn to_word(&self) -> String {
        self.points().iter().map(|p| format!("{}/{}", p.0, p.1)).collect::<Vec<_>>().join(",")
    }

    pub fn from_word(w: &str) -> Result<Curve, String> {
        let mut v = Vec::new();
        for q in w.split(',') {
            let (x, y) = q.split_once('/').ok_or_else(|| format!("bad curve point {q:?}"))?;
            let p = |s: &str| s.parse::<u8>().map_err(|_| format!("bad curve point {q:?}"));
            v.push((p(x)?, p(y)?));
        }
        Ok(Curve::from_points(&v))
    }
}

/// A tabulated curve over 0..=1, continued with slope 1 outside.
#[derive(Debug, Clone)]
pub struct Lut(Vec<f32>);

impl Lut {
    pub fn apply(&self, t: f32) -> f32 {
        let n = LUT_N as f32;
        if t <= 0.0 {
            return self.0[0] + t;
        }
        if t >= 1.0 {
            return self.0[LUT_N] + (t - 1.0);
        }
        let f = t * n;
        let i = (f as usize).min(LUT_N - 1);
        let a = f - i as f32;
        self.0[i] + a * (self.0[i + 1] - self.0[i])
    }
}

/// Monotone cubic Hermite interpolation (Fritsch and Carlson 1980).
struct Spline {
    x: Vec<f64>,
    y: Vec<f64>,
    m: Vec<f64>,
}

impl Spline {
    fn new(pts: &[(u8, u8)]) -> Spline {
        let x: Vec<f64> = pts.iter().map(|p| p.0 as f64 / 255.0).collect();
        let y: Vec<f64> = pts.iter().map(|p| p.1 as f64 / 255.0).collect();
        let n = x.len();
        let d: Vec<f64> = (0..n - 1).map(|k| (y[k + 1] - y[k]) / (x[k + 1] - x[k])).collect();
        let mut m = vec![0.0; n];
        m[0] = d[0];
        m[n - 1] = d[n - 2];
        for k in 1..n - 1 {
            m[k] = if d[k - 1] * d[k] <= 0.0 { 0.0 } else { 0.5 * (d[k - 1] + d[k]) };
        }
        for k in 0..n - 1 {
            if d[k] == 0.0 {
                m[k] = 0.0;
                m[k + 1] = 0.0;
                continue;
            }
            let (a, b) = (m[k] / d[k], m[k + 1] / d[k]);
            let s = a * a + b * b;
            if s > 9.0 {
                let tau = 3.0 / s.sqrt();
                m[k] = tau * a * d[k];
                m[k + 1] = tau * b * d[k];
            }
        }
        Spline { x, y, m }
    }

    fn eval(&self, t: f64) -> f64 {
        let n = self.x.len();
        let t = t.clamp(0.0, 1.0);
        let k = (0..n - 1).find(|&k| t <= self.x[k + 1]).unwrap_or(n - 2);
        let h = self.x[k + 1] - self.x[k];
        let s = (t - self.x[k]) / h;
        let (s2, s3) = (s * s, s * s * s);
        let v = (2.0 * s3 - 3.0 * s2 + 1.0) * self.y[k]
            + (s3 - 2.0 * s2 + s) * h * self.m[k]
            + (-2.0 * s3 + 3.0 * s2) * self.y[k + 1]
            + (s3 - s2) * h * self.m[k + 1];
        v.clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The curve passes through its points, never leaves the range of the two points around it
    /// (no overshoot), and rises wherever its points rise.
    #[test]
    fn monotone_without_overshoot() {
        let c = Curve::from_points(&[(0, 10), (40, 20), (60, 200), (128, 210), (200, 250), (255, 250)]);
        let pts = c.points();
        for p in &pts {
            assert!((c.eval(p.0 as f32 / 255.0) * 255.0 - p.1 as f32).abs() < 1e-3);
        }
        let mut last = -1.0;
        for i in 0..=2550 {
            let x = i as f32 / 2550.0;
            let y = c.eval(x) * 255.0;
            assert!(y >= last - 1e-4, "falls at {x}");
            last = y;
            let k = pts.iter().rposition(|p| p.0 as f32 <= x * 255.0).unwrap().min(pts.len() - 2);
            let (a, b) = (pts[k].1.min(pts[k + 1].1) as f32, pts[k].1.max(pts[k + 1].1) as f32);
            assert!(y >= a - 1e-3 && y <= b + 1e-3, "overshoot at {x}: {y} not in {a}..{b}");
        }
        // A non-monotone set (a dip) still stays between its points.
        let d = Curve::from_points(&[(0, 0), (100, 180), (160, 120), (255, 255)]);
        for i in 100..=160 {
            let y = d.eval(i as f32 / 255.0) * 255.0;
            assert!((120.0 - 1e-3..=180.0 + 1e-3).contains(&y), "{i}: {y}");
        }
    }

    #[test]
    fn editing_and_words() {
        let (c, i) = Curve::IDENTITY.inserted(64, 64).unwrap();
        assert_eq!(i, 1);
        assert!(!c.is_identity() && c.is_neutral());
        assert!(c.inserted(65, 10).is_none(), "too close to a point");
        let c = c.moved(1, 70, 40);
        assert_eq!(c.points(), [(0, 0), (70, 40), (255, 255)]);
        // Endpoints keep their x; points cannot pass their neighbours.
        assert_eq!(c.moved(0, 50, 20).points()[0], (0, 20));
        assert_eq!(c.moved(1, 255, 40).points()[1], (254, 40));
        assert_eq!(c.removed(0), c);
        assert_eq!(c.removed(1), Curve::IDENTITY);
        assert_eq!(Curve::from_word(&c.to_word()).unwrap(), c);
        assert_eq!(c.to_word(), "0/0,70/40,255/255");
        assert!(Curve::from_word("0/0,x").is_err());
        // Outside 0..1 the tabulated curve continues with slope 1.
        let l = c.lut();
        assert!((l.apply(-0.1) - (-0.1)).abs() < 1e-6 && (l.apply(1.2) - 1.2).abs() < 1e-6);
    }
}
