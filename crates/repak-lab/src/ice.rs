//! Kodak Digital ICE (dust and scratch removal from the IR plane), reimplemented from our own
//! description docs/re/ice.md (no Kodak code). One in-place pass in a log domain over a
//! planar 14-bit image: per-image statistics (red-to-IR crosstalk `k`, mean clean IR level `M`),
//! a defect test per pixel, and a cleanliness-weighted rebuild of each defect pixel from its
//! neighbourhood. Two variants by image width (< 2000 "narrow", >= 2000 "wide").
//!
//! Arithmetic follows the original's x87 code at 53-bit precision: `f64` where the original
//! keeps a value in an FPU register, `as f32` where it stores a single-precision variable,
//! truncation where it calls `_ftol` (docs/re/ice.md §6). Section references are to that file.

use std::sync::OnceLock;

/// Full scale of the 14-bit input.
pub const FS: f32 = 16383.0;
/// Images at least this wide use the wide cleaner (§5.1).
pub const WIDE: usize = 2000;

/// The tables built once (§3).
struct Tables {
    /// Log table, 65 536 entries like the original (only 0..16383 written, the rest 0.0).
    lut: Vec<f32>,
    hi: [i64; 256],
    lo: [i64; 256],
    /// Ramp scale / offset (§3.4).
    rs: f32,
    ro: f32,
}

fn tables() -> &'static Tables {
    static T: OnceLock<Tables> = OnceLock::new();
    T.get_or_init(|| {
        let n = 16384.0f64;
        let s = (FS as f64 / n.log10()) as f32;
        let mut lut = vec![0f32; 65536];
        for (i, v) in lut.iter_mut().enumerate().take(16384) {
            *v = (((i + 1) as f64).log10() * s as f64) as f32;
        }
        let mut hi = [0i64; 256];
        for (j, v) in hi.iter_mut().enumerate().take(64) {
            *v = (10f64.powf((256 * j) as f64 / s as f64) * 16.0 + 0.5) as i64;
        }
        let mut lo = [0i64; 256];
        for (j, v) in lo.iter_mut().enumerate() {
            *v = (10f64.powf(j as f64 / s as f64) * 65536.0 + 0.5) as i64;
        }
        let top = lut[16383] as f64;
        let b = lut[(FS as f64 * 0.606f32 as f64) as usize] as f64 - top;
        let c = lut[(FS as f64 * 0.99f32 as f64) as usize] as f64 - top;
        let (rs, ro) = if b - c == 0.0 {
            (-FS, 1.0)
        } else {
            let r = 1.0 / (b - c);
            (r as f32, (r * b) as f32)
        };
        Tables { lut, hi, lo, rs, ro }
    })
}

/// Log value of a code (§3.1).
fn lut(v: u16) -> f32 {
    tables().lut[v as usize]
}

/// Code of a log value (§3.2): round, clamp at full scale, two-table product.
fn antilog(x: f32) -> u16 {
    let t = tables();
    let mut y = x as f64 + 0.5;
    if y > FS as f64 {
        y = FS as f64;
    }
    let n = y.trunc() as i64 as i32;
    let p = t.hi[((n >> 8) & 0xff) as usize].wrapping_mul(t.lo[(n & 0xff) as usize]);
    ((p >> 20) - 1) as u16
}

/// What one run measured and did.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Report {
    /// Red-to-IR crosstalk (§4).
    pub k: f32,
    /// Mean clean IR log value (§4).
    pub m: f32,
    /// Defect threshold in log units (§4).
    pub threshold: f32,
    pub wide: bool,
    /// Pixels found defective (and rebuilt).
    pub defects: usize,
}

/// Per-run constants of the cleaner.
struct Run {
    k: f32,
    m: f32,
    inv: f32,
    thr: f32,
    cap: f32,
    high: bool,
}

impl Run {
    /// Corrected IR log value of a pixel, in double (§5.2).
    fn c(&self, r: u16, i: u16) -> f64 {
        (lut(i) as f64 - self.k as f64 * lut(r) as f64) * self.inv as f64
    }

    /// Cleanliness of a neighbour with corrected IR `c` (§5.3).
    fn alpha(&self, c: f64) -> f32 {
        let t = tables();
        let v = (self.m as f64 - c) * t.rs as f64 + t.ro as f64;
        if v > self.cap as f64 {
            self.cap
        } else if v < 0.02f32 as f64 {
            0.02
        } else {
            v as f32
        }
    }

    /// Gain term `D · gain[trunc D]` (§3.3); outside the filled table the original reads zeroed
    /// memory (§8.3).
    fn gain(&self, d: f64) -> f32 {
        let n = d.trunc() as i64 as i32;
        let g = if !(0..16383).contains(&n) {
            0.0
        } else if self.high {
            0.8f32
        } else if n < 36 {
            2.3
        } else {
            1.3
        };
        (d * g as f64) as f32
    }

    /// New IR code from the new red code (§5.4).
    fn ir(&self, new_r: u16) -> u16 {
        antilog((self.k as f64 * lut(new_r) as f64 + self.m as f64 / self.inv as f64) as f32)
    }
}

/// Statistics `k`, `M` (§4) over the whole image.
fn stats(img: &[u16], w: usize, h: usize) -> (f32, f32) {
    let (r_pl, ir_pl) = (&img[..w * h], &img[3 * w * h..4 * w * h]);
    let step = if w * h < 1_000_000 { 1 } else { 4 };
    let (nbx, nby) = ((w / 8) / step, (h / 8) / step);
    let (mut a, mut b, mut q, mut sw, mut sr) = (0f64, 0f64, 0f64, 0f64, 0f64);
    for by in 0..nby {
        // The weight's IR sum runs over the whole band (reset per band, not per block).
        let mut n: i64 = 0;
        for bx in 0..nbx {
            let mut valid = true;
            let (mut rl, mut il) = ([0f32; 64], [0f32; 64]);
            for r in 0..8 {
                for cc in 0..8 {
                    let p = (by * 8 + r) * step * w + (bx * 8 + cc) * step;
                    let i = ir_pl[p];
                    if i as f64 <= 0.007335f32 as f64 {
                        valid = false;
                        continue;
                    }
                    n += i as i64;
                    il[r * 8 + cc] = lut(i);
                    rl[r * 8 + cc] = lut(r_pl[p]);
                    let sq = (i as i32).wrapping_mul(i as i32) as f64;
                    a += rl[r * 8 + cc] as f64 * sq;
                    b += il[r * 8 + cc] as f64 * sq;
                    q += sq;
                }
            }
            if !valid {
                continue;
            }
            // Quadrant mean, 16 floats summed in reverse raster order, times 1/16.
            let quad = |v: &[f32; 64], r0: usize, c0: usize| -> f64 {
                let mut s = 0f64;
                let mut first = true;
                for r in (r0..r0 + 4).rev() {
                    for cc in (c0..c0 + 4).rev() {
                        if first {
                            s = v[r * 8 + cc] as f64;
                            first = false;
                        } else {
                            s += v[r * 8 + cc] as f64;
                        }
                    }
                }
                s * 0.0625
            };
            let r_tl = quad(&rl, 0, 0);
            let (r_tr, r_bl, r_br) = (quad(&rl, 0, 4) as f32, quad(&rl, 4, 0) as f32, quad(&rl, 4, 4) as f32);
            let (i_tl, i_tr, i_bl, i_br) = (
                quad(&il, 0, 0) as f32,
                quad(&il, 0, 4) as f32,
                quad(&il, 4, 0) as f32,
                quad(&il, 4, 4) as f32,
            );
            let rm = ((((r_br as f64 + r_bl as f64) + r_tr as f64) + r_tl) * 0.25) as f32;
            let im = ((((i_br as f64 + i_bl as f64) + i_tr as f64) + i_tl as f64) * 0.25) as f32;
            let dr = [
                (r_tl - rm as f64) as f32,
                (r_tr as f64 - rm as f64) as f32,
                (r_bl as f64 - rm as f64) as f32,
                (r_br as f64 - rm as f64) as f32,
            ];
            let di = [
                i_tl as f64 - im as f64,
                (i_tr as f64 - im as f64) as f32 as f64,
                (i_bl as f64 - im as f64) as f32 as f64,
                (i_br as f64 - im as f64) as f32 as f64,
            ];
            for (&dr, &di) in dr.iter().zip(&di) {
                if dr == 0.0 {
                    continue;
                }
                let ratio = di / dr as f64;
                let rf = ratio as f32;
                if ratio < -0.125 || rf as f64 > 0.425f32 as f64 {
                    continue;
                }
                let x = dr as f64 * 0.70710677f32 as f64;
                let nf = n as f64;
                let wgt = ((nf * nf) * x) * x;
                sw += wgt;
                sr += rf as f64 * wgt;
            }
        }
    }
    let k = if sw == 0.0 { 0.0 } else { (sr / sw) as f32 };
    let m = if q == 0.0 { 0.0 } else { ((b / q - (a / q) * k as f64) * (1.0 / (1.0 - k as f64))) as f32 };
    (k, m)
}

/// Raster offsets (row, column) of the 21-pixel disc; index 10 is the pixel itself (§5.3).
const DISC: [(isize, isize); 21] = [
    (-2, -1), (-2, 0), (-2, 1),
    (-1, -2), (-1, -1), (-1, 0), (-1, 1), (-1, 2),
    (0, -2), (0, -1), (0, 0), (0, 1), (0, 2),
    (1, -2), (1, -1), (1, 0), (1, 1), (1, 2),
    (2, -1), (2, 0), (2, 1),
];
/// Summation orders of the 21-disc section (raster indices of `DISC`; §6.1). The original has
/// four copies of this code (narrow/wide × top/bottom thread) that differ only in these orders.
struct DiscOrder {
    /// Inner 3 × 3 and outer ring for the corrected IR values c.
    c9: [usize; 9],
    c12: [usize; 12],
    /// The same for red.
    r9: [usize; 9],
    r12: [usize; 12],
    /// Inner 3 × 3 for green and blue (the pixel itself, 10, always last).
    gb9: [usize; 9],
    g12: [usize; 12],
    b12: [usize; 12],
}

const TOP_C9: [usize; 9] = [6, 5, 4, 16, 15, 14, 11, 10, 9];
const TOP_C12: [usize; 12] = [8, 7, 3, 2, 1, 0, 20, 19, 18, 17, 13, 12];
const BOT_C12: [usize; 12] = [13, 12, 20, 19, 18, 17, 8, 7, 3, 2, 1, 0];
const NARROW_TOP: DiscOrder = DiscOrder {
    c9: TOP_C9,
    c12: TOP_C12,
    r9: TOP_C9,
    r12: TOP_C12,
    gb9: [14, 4, 16, 15, 11, 9, 6, 5, 10],
    g12: [13, 17, 7, 19, 3, 20, 0, 18, 2, 12, 8, 1],
    b12: [13, 17, 7, 19, 3, 20, 0, 18, 12, 8, 2, 1],
};
const WIDE_TOP: DiscOrder = DiscOrder {
    g12: [13, 17, 7, 19, 20, 3, 0, 18, 2, 12, 8, 1],
    b12: [13, 17, 7, 19, 20, 3, 0, 18, 12, 8, 2, 1],
    ..NARROW_TOP
};
const NARROW_BOTTOM: DiscOrder = DiscOrder {
    c9: [11, 10, 9, 16, 15, 14, 6, 5, 4],
    c12: BOT_C12,
    r9: [14, 11, 10, 9, 16, 15, 6, 5, 4],
    r12: BOT_C12,
    gb9: [4, 14, 16, 15, 6, 11, 9, 5, 10],
    g12: [20, 3, 0, 18, 13, 7, 17, 19, 2, 8, 12, 1],
    b12: [20, 3, 0, 18, 13, 7, 17, 19, 2, 8, 12, 1],
};
const WIDE_BOTTOM: DiscOrder = DiscOrder {
    gb9: [4, 16, 14, 15, 6, 11, 9, 5, 10],
    g12: [3, 0, 18, 13, 7, 17, 19, 20, 2, 8, 12, 1],
    b12: [3, 0, 18, 13, 7, 17, 19, 20, 2, 8, 12, 1],
    ..NARROW_BOTTOM
};

/// Green and blue summation orders of the clipped 3 × 3 sections (§6.2), as 3 × 3 indices
/// `(dy + 1) · 3 + (dx + 1)` (4 = the pixel). Red, c and the alphas always sum in descending
/// index order. The order depends on the thread (top / bottom half), the position class and,
/// for three bottom-half sections, the variant.
fn edge_gb(top: bool, wide: bool, x: usize, y: usize, w: usize, h: usize) -> (&'static [u8], &'static [u8]) {
    const Y0: &[u8] = &[8, 7, 2, 5, 4, 1];
    const T9G: &[u8] = &[6, 8, 7, 0, 2, 5, 3, 4, 1];
    const T9B: &[u8] = &[6, 8, 7, 0, 2, 5, 3, 1, 4];
    const B9N: &[u8] = &[0, 6, 8, 7, 2, 5, 3, 4, 1];
    const B9W: &[u8] = &[0, 8, 6, 7, 2, 5, 3, 4, 1];
    let b9 = if wide { B9W } else { B9N };
    let (first, last) = (x == 0, x + 1 == w);
    let same = |o: &'static [u8]| (o, o);
    if top {
        match y {
            0 if first => same(&[8, 7, 5, 4]),
            0 if last => same(&[6, 3, 4, 7]),
            0 => same(&[6, 8, 7, 5, 3, 4]),
            1 if last => same(&[0, 1, 6, 3, 4, 7]),
            _ if first => same(Y0),
            _ if last => same(&[6, 7, 0, 1, 3, 4]),
            _ => (T9G, T9B),
        }
    } else if y + 1 == h {
        if first {
            same(&[2, 5, 4, 1])
        } else if last {
            same(&[0, 1, 3, 4])
        } else {
            same(&[0, 2, 5, 3, 4, 1])
        }
    } else if first {
        same(Y0)
    } else if last && y + 2 == h {
        (&[0, 1, 6, 3, 4, 7], &[0, 1, 6, 3, 7, 4])
    } else if last {
        same(&[0, 1, 6, 7, 3, 4])
    } else {
        same(b9)
    }
}

/// Sum of `alpha_i · v_i` over `idx` in that order, starting a chain in double.
fn chain(idx: &[usize], al: &[f32], v: impl Fn(usize) -> f64) -> f64 {
    let mut s = al[idx[0]] as f64 * v(idx[0]);
    for &i in &idx[1..] {
        s += al[i] as f64 * v(i);
    }
    s
}

/// Cleans `img` in place: four planes of `w × h` u16 (R, G, B, IR; 14-bit values), each row
/// `w` samples. Images smaller than 8 × 8 are left alone (the original would not finish).
/// Also returns the defect mask (`w × h`, row-major): the pixels ICE rebuilt.
pub fn clean(img: &mut [u16], w: usize, h: usize) -> (Report, Vec<bool>) {
    assert_eq!(img.len(), 4 * w * h, "ICE wants four planes of w × h");
    let mut rep = Report { k: 0.0, m: 0.0, threshold: 0.0, wide: w >= WIDE, defects: 0 };
    let mut mask = vec![false; w * h];
    if w < 8 || h < 8 {
        return (rep, mask);
    }
    let (k, m) = stats(img, w, h);
    let thr = {
        let t = if k <= 0.035f32 { 0.02f32 } else { 0.1646f32 };
        ((1.0 + t as f64).log10() / 16384f64.log10() * FS as f64) as f32
    };
    let kk = if k == 1.0 { f32::from_bits(0x3f7f_ff58) } else { k };
    let run = Run {
        k: kk,
        m,
        inv: (1.0 / (1.0 - kk as f64)) as f32,
        thr,
        cap: if w >= WIDE { 0.99 } else { 1.0 },
        high: k >= 0.035,
    };
    rep.k = k;
    rep.m = m;
    rep.threshold = thr;
    // [I] The original cleans the top ceil(h/2) rows and the rest on two threads at once; the
    // bottom thread passes the split long before the top one reaches it, so the result equals
    // the bottom half first, then the top half (docs/re/ice.md §5.1).
    let top = h.div_ceil(2);
    for y in (top..h).chain(0..top) {
        for x in 0..w {
            if pixel(img, w, h, x, y, y < top, &run) {
                rep.defects += 1;
                mask[y * w + x] = true;
            }
        }
    }
    (rep, mask)
}

/// One pixel: test, and rebuild when defective. Returns whether it was a defect.
fn pixel(img: &mut [u16], w: usize, h: usize, x: usize, y: usize, top: bool, run: &Run) -> bool {
    let plane = w * h;
    let me = y * w + x;
    let c_self = run.c(img[me], img[3 * plane + me]);
    if run.m as f64 - c_self <= run.thr as f64 {
        return false;
    }
    let interior = y >= 2 && y + 2 < h && x >= 2 && x + 2 < w;
    let args = if interior { disc(img, w, x, y, top, run, plane) } else { clipped(img, w, h, x, y, top, run, plane) };
    let new = args.map(antilog);
    for (p, v) in new.iter().enumerate() {
        img[p * plane + me] = *v;
    }
    img[3 * plane + me] = run.ir(new[0]);
    true
}

/// Edge pixel: clipped 3 × 3, single weighted mean (§5.4, §6.2). Returns the three AntiLog
/// arguments. The alphas, c and red sum in descending 3 × 3 index; the first five present
/// neighbours (raster order) keep c in double, later ones are stored single; green and blue
/// sum in the per-section orders of `edge_gb`.
#[allow(clippy::too_many_arguments)]
fn clipped(img: &[u16], w: usize, h: usize, x: usize, y: usize, top: bool, run: &Run, plane: usize) -> [f32; 3] {
    // 3 × 3 index k = (dy + 1) · 3 + (dx + 1); `None` outside the image.
    let mut pos = [None; 9];
    let mut c = [0f64; 9];
    let mut al = [0f32; 9];
    let mut n = 0;
    for k in 0..9 {
        let (yy, xx) = ((y + k / 3) as isize - 1, (x + k % 3) as isize - 1);
        if yy < 0 || xx < 0 || yy >= h as isize || xx >= w as isize {
            continue;
        }
        let p = yy as usize * w + xx as usize;
        pos[k] = Some(p);
        let v = run.c(img[p], img[3 * plane + p]);
        c[k] = if n < 5 { v } else { v as f32 as f64 };
        al[k] = run.alpha(c[k]);
        n += 1;
    }
    let desc: Vec<usize> = (0..9).rev().filter(|&k| pos[k].is_some()).collect();
    let wsum = chain(&desc, &al, |_| 1.0) as f32 as f64;
    let d = run.m as f64 - chain(&desc, &al, |k| c[k]) / wsum;
    let g = run.gain(d) as f64;
    let (go, bo) = edge_gb(top, w >= WIDE, x, y, w, h);
    let mut out = [0f32; 3];
    for (p, o) in out.iter_mut().enumerate() {
        let order: Vec<usize> = match p {
            0 => desc.clone(),
            1 => go.iter().map(|&k| k as usize).collect(),
            _ => bo.iter().map(|&k| k as usize).collect(),
        };
        debug_assert!(order.iter().all(|&k| pos[k].is_some()) && order.len() == desc.len());
        let s = chain(&order, &al, |k| lut(img[p * plane + pos[k].unwrap()]) as f64);
        *o = (s / wsum + g) as f32;
    }
    out
}

/// Interior pixel: 21-pixel disc, narrow or wide combination (§5.5, §5.6, §6.1). Returns the
/// three AntiLog arguments.
fn disc(img: &[u16], w: usize, x: usize, y: usize, top: bool, run: &Run, plane: usize) -> [f32; 3] {
    let o = match (w >= WIDE, top) {
        (false, true) => &NARROW_TOP,
        (true, true) => &WIDE_TOP,
        (false, false) => &NARROW_BOTTOM,
        (true, false) => &WIDE_BOTTOM,
    };
    let mut pos = [0usize; 21];
    for (i, (dy, dx)) in DISC.iter().enumerate() {
        pos[i] = (y as isize + dy) as usize * w + (x as isize + dx) as usize;
    }
    let mut c = [0f32; 21];
    let mut al = [0f32; 21];
    for i in 0..21 {
        c[i] = run.c(img[pos[i]], img[3 * plane + pos[i]]) as f32;
        al[i] = run.alpha(c[i] as f64);
    }
    // The alpha sums run in the same order in all four copies.
    let w9 = chain(&[16, 15, 14, 11, 10, 9, 6, 5, 4], &al, |_| 1.0) as f32;
    let w21 = {
        let mut s = chain(&[20, 19, 18, 17, 13, 12, 8, 7], &al, |_| 1.0);
        s += w9 as f64;
        for i in [3, 2, 1, 0] {
            s += al[i] as f64;
        }
        s as f32
    };
    let (w9d, w21d) = (w9 as f64, w21 as f64);
    let lv = |p: usize, i: usize| lut(img[p * plane + pos[i]]) as f64;
    let sc9 = chain(&o.c9, &al, |i| c[i] as f64) as f32;
    let sr9 = chain(&o.r9, &al, |i| lv(0, i)) as f32;
    let c21 = (chain(&o.c12, &al, |i| c[i] as f64) + sc9 as f64) / w21d;
    let r21 = (chain(&o.r12, &al, |i| lv(0, i)) + sr9 as f64) / w21d;
    let c9 = sc9 as f64 / w9d;
    let r9 = sr9 as f64 / w9d;
    let (c1, r1, a1) = (c[10] as f64, lv(0, 10), al[10] as f64);
    // Green and blue: the inner chain ends with the pixel's own term a1 · P in double; the
    // narrow variant's own value P1 is that product stored single, divided by a1 (§6.1).
    let gb = |p: usize, outer: &[usize; 12]| -> (f64, f64, f64) {
        let s9 = chain(&o.gb9, &al, |i| lv(p, i)) as f32;
        let s21 = (chain(outer, &al, |i| lv(p, i)) + s9 as f64) / w21d;
        let own = (a1 * lv(p, 10)) as f32;
        (s21, s9 as f64 / w9d, own as f64 / a1)
    };
    let mut out = [0f32; 3];
    if w21 <= 0.0 || w9 <= 0.0 {
        // Not reachable (alphas are at least 0.02); the original falls back to M here.
        return [lut(img[pos[10]]), lut(img[plane + pos[10]]), lut(img[2 * plane + pos[10]])];
    }
    if w < WIDE {
        let r21f = r21 as f32 as f64;
        let r9f = r9 as f32 as f64;
        let b9 = (w9d * 0.111111f32 as f64) as f32 as f64;
        let dc1 = (c1 - c9) as f32 as f64;
        let dc9 = (c9 - c21) as f32 as f64;
        let g = run.gain(run.m as f64 - c21) as f64;
        let mix = |p9: f64, p21: f64, p1: f64| {
            let t1 = ((p9 - p21) - dc9) * b9;
            let t2 = ((p1 - p9) - dc1) * a1;
            (((t1 + t2) + p21) + g) as f32
        };
        out[0] = mix(r9f, r21f, r1);
        let (g21, g9, g1) = gb(1, &o.g12);
        out[1] = mix(g9, g21, g1);
        let (b21, b9v, b1) = gb(2, &o.b12);
        out[2] = mix(b9v, b21, b1);
    } else {
        let c21f = c21 as f32 as f64;
        let dc1 = c1 - c9;
        let (l1, u1) = if dc1 > 0.0 {
            ((dc1 * 0.8f32 as f64) as f32 as f64, (dc1 + dc1) as f32 as f64)
        } else {
            ((dc1 + dc1) as f32 as f64, (dc1 * 0.8f32 as f64) as f32 as f64)
        };
        let dc9 = c9 - c21f;
        let (l9, u9) = if dc9 > 0.0 {
            ((dc9 * 0.5) as f32 as f64, (dc9 * 1.6f32 as f64) as f32 as f64)
        } else {
            ((dc9 * 1.6f32 as f64) as f32 as f64, (dc9 * 0.5) as f32 as f64)
        };
        let core = |v: f64, l: f64, u: f64| if v > u { v - u } else if v < l { v - l } else { 0.0 };
        let d = (run.m as f64 - c21f).max(0.0);
        let g = run.gain(d) as f64;
        let mix = |p9f: f64, p21: f64, p1: f64| {
            let e9 = core(p9f - p21, l9, u9);
            let e1 = core(p1 - p9f, l1, u1);
            (((e1 + e9) + p21) + g) as f32
        };
        out[0] = mix(r9 as f32 as f64, r21, r1);
        // The wide variant's own value is the plain log value (no alpha division).
        let (g21, g9, _) = gb(1, &o.g12);
        out[1] = mix(g9 as f32 as f64, g21, lv(1, 10));
        let (b21, b9v, _) = gb(2, &o.b12);
        out[2] = mix(b9v as f32 as f64, b21, lv(2, 10));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tables against values computed by hand from §3: S = 3887.36767578125, LUT ends,
    /// the tie at 999, the ramp, the thresholds, AntiLog inverting LUT on whole log values.
    #[test]
    fn tables_match_the_spec() {
        assert_eq!(1000f64.log10(), 3.0);
        assert_eq!(lut(0), 0.0);
        assert_eq!(lut(16383), 16383.0);
        assert_eq!(lut(999), (3.0 * 3887.36767578125f64) as f32);
        assert_eq!(lut(9928), 15537.441);
        assert_eq!(lut(16219), 16366.016);
        let t = tables();
        assert_eq!((t.hi[0], t.lo[0]), (16, 65536));
        assert_eq!(antilog(0.0), 0);
        // Full scale: HI[63] = 225394, LO[255] = 76221 (Python decimal), product >> 20 = 16383,
        // minus 1: the original maps log full scale to 16382.
        assert_eq!((t.hi[63], t.lo[255]), (225_394, 76_221));
        assert_eq!(antilog(FS), 16382);
        // AntiLog(n) is about floor(10^(n/S)) - 1, so a round trip may lose one code
        // (code 1: LUT 1170.2 → n 1170 → 10^(1170/S) = 1.99986 → 0).
        assert_eq!(antilog(lut(1).round()), 0);
        for v in [7u16, 100, 1000, 5000, 16000] {
            assert!((antilog(lut(v).round()) as i32 - v as i32).abs() <= 1, "code {v}");
        }
        // alpha 1 at 16.98 below M, 0 at 845.56 (§3.4)
        assert!((t.ro as f64 + 16.984375 * t.rs as f64 - 1.0).abs() < 1e-6);
        assert!((t.ro as f64 + 845.55859375 * t.rs as f64).abs() < 1e-6);
    }

    fn flat(w: usize, h: usize, rgb: [u16; 3], ir: u16) -> Vec<u16> {
        let mut v = Vec::with_capacity(4 * w * h);
        for p in [rgb[0], rgb[1], rgb[2], ir] {
            v.extend(std::iter::repeat_n(p, w * h));
        }
        v
    }

    /// A clean image (flat, with a little texture) comes back unchanged.
    #[test]
    fn clean_image_is_unchanged() {
        let (w, h) = (64, 48);
        let mut img = flat(w, h, [3000, 6000, 9000], 12000);
        for (i, v) in img.iter_mut().enumerate() {
            *v += ((i * 37) % 13) as u16;
        }
        let before = img.clone();
        let (r, mask) = clean(&mut img, w, h);
        assert_eq!(r.defects, 0);
        assert!(mask.iter().all(|&m| !m));
        assert_eq!(img, before);
    }

    /// One dust pixel in a flat field (IR and visible darkened by the same factor): only that
    /// pixel changes; it is rebuilt by hand per §5.5 (narrow, all neighbours clean, alpha 1).
    #[test]
    fn one_dust_pixel() {
        let (w, h) = (40, 40);
        let mut img = flat(w, h, [3000, 6000, 9000], 12000);
        let (x, y) = (20, 21);
        let me = y * w + x;
        for p in 0..4 {
            img[p * w * h + me] /= 4;
        }
        let before = img.clone();
        let (r, mask) = clean(&mut img, w, h);
        assert_eq!(r.defects, 1);
        assert!(mask[me]);
        for i in 0..4 * w * h {
            if i % (w * h) != me {
                assert_eq!(img[i], before[i]);
            }
        }
        // Hand computation: the only contrast is the dust pixel, whose quadrant ratio (1) is
        // outside [-0.125, 0.425] → k = 0; M is LUT[12000] pulled down slightly by the dust
        // sample. The pixel's own alpha is the floor 0.02, its 20 neighbours 1.
        assert_eq!(r.k, 0.0);
        assert!((r.m - lut(12000)).abs() < 2.0, "M {}", r.m);
        let m = r.m as f64;
        let c_self = lut(3000) as f64; // IR 12000 / 4
        let a1 = 0.02f32 as f64;
        let w9 = (8.0 + a1) as f32 as f64;
        let w21 = (20.0 + a1) as f32 as f64;
        let c21 = (20.0 * m + a1 * c_self) / w21;
        let c9 = ((8.0 * m + a1 * c_self) as f32 as f64) / w9;
        for (p, v) in [3000u16, 6000, 9000].iter().enumerate() {
            let pv = lut(*v) as f64;
            let p_self = lut(*v / 4) as f64;
            let p21 = (20.0 * pv + a1 * p_self) / w21;
            let p9 = ((8.0 * pv + a1 * p_self) as f32 as f64) / w9;
            let d = m - c21;
            let g = (d * if (d.trunc() as i32) < 36 { 2.3f32 } else { 1.3f32 } as f64) as f32 as f64;
            let b9 = (w9 * 0.111111f32 as f64) as f32 as f64;
            let t1 = ((p9 - p21) - (c9 - c21)) * b9;
            let t2 = ((p_self - p9) - (c_self - c9)) * a1;
            let want = antilog((t1 + t2 + p21 + g) as f32);
            assert!((img[p * w * h + me] as i32 - want as i32).abs() <= 1, "plane {p}: {} vs {want}", img[p * w * h + me]);
            assert!((img[p * w * h + me] as i32 - *v as i32).abs() < *v as i32 / 50, "plane {p} restored");
        }
        assert_eq!(img[3 * w * h + me], antilog(m as f32));
    }

    /// A dust pixel on the left edge (clipped 3 × 3, six neighbours, §5.4), by hand: the
    /// five clean neighbours have alpha 1, the pixel 0.02, so every plane becomes
    /// AntiLog(f32((5·P + 0.02·P_dust) / f32(5.02) + G)) with G = f32(D · 2.3).
    #[test]
    fn dust_pixel_on_the_edge() {
        let (w, h) = (40, 40);
        let mut img = flat(w, h, [3000, 6000, 9000], 12000);
        let (x, y) = (0, 30);
        let me = y * w + x;
        for p in 0..4 {
            img[p * w * h + me] /= 4;
        }
        let (r, mask) = clean(&mut img, w, h);
        assert_eq!((r.defects, mask[me], r.k), (1, true, 0.0));
        let a1 = 0.02f32 as f64;
        let wsum = (5.0 + a1) as f32 as f64;
        let c = |v: u16| lut(v) as f64;
        let d = r.m as f64 - (5.0 * c(12000) + a1 * c(3000)) / wsum;
        let g = (d * 2.3f32 as f64) as f32 as f64;
        assert!(d > 0.0 && d < 36.0, "D {d}");
        for (p, v) in [3000u16, 6000, 9000].iter().enumerate() {
            let want = antilog(((5.0 * c(*v) + a1 * c(*v / 4)) / wsum + g) as f32);
            assert_eq!(img[p * w * h + me], want, "plane {p}");
        }
    }
}
