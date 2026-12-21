//! Kodak-style rendering of positive film (slides), our own code from docs/re/ansel.md §16 (the
//! decode of TLB's positive path and Ansel's "CP-Balance" path). Never compared with a real slide
//! or with Kodak's output of one (none was available); what is verified is that this code does
//! what the decoded rules and the reference prototype do (`golden` test).
//!
//! Two separate parts:
//!
//! * **Kodak colour** ([`Slide::romm12`], [`Slide::luts`] without a balance, [`Slide::finish`]):
//!   corrected 14-bit values -> TLB's density table (3500 log10 steps, as for negatives) -> the
//!   PosMatrix, which on every known unit is 0.25 on the diagonal -> `ColRevLut1.pf`, an ICC
//!   device link "CMY density -> ROMM RGB" -> the brightness table `luts6_postROMM` -> the user's
//!   adjustments -> `romm.pf` (matrix, gamma 1.8) -> `srgb.pf`, 8 bits.
//! * **Scene balance** ([`Slide::analyse`], a [`Balance`]): per frame and from the picture alone
//!   (no roll statistic, no film base, no DX code): Ansel's DSBA measures a neutral level and a
//!   colour cast on the 376-px picture, SRA turns them into one table per channel. It sits between
//!   the device link's output and the brightness table's result, and is a separate switch.
//!
//! Not reproduced: KCMS's own interpolation inside the device link's grid (ours is trilinear),
//! Kodak's red-eye (the original never used it).

use super::data::{Dpi, Source};
use super::icc::{self, Chain, Lut16};
use super::{Image12, Result, analysis_image, strip_order};

/// The PosMatrix of every known unit: 0.25 on the diagonal (12 bits = density x 875 per decade).
pub const POS_MATRIX_DIAG: f64 = 0.25;

const LINK: &str = "Config/ColorCorrection/ColRevLut1.pf";
const ROMM: &str = "Config/ColorCorrection/romm.pf";
const S6: &str = "dataPathItems/common/luts6_postROMM_equalRGBshort.lut";
const FWD: &str = "dataPathItems/common/common-sraFwdLut-metric-rom12.lut";
const BCK: &str = "dataPathItems/common/common-sraBkLut-metric-rom12.lut";
const SRA_DATA: &str = "dataPathItems/common/common-sraData-metric-rom12.dpi";
const SRA_PARAMS: &str = "dataPathItems/sra/sra-params-metric-rom12.dpi";
const DSBA: &str = "dataPathItems/dsba/dsba-params-srcType-metric-colorPositive-rom12.dpi";

/// Parameters of DSBA (dsba-CP-ROMM12.dpi) and SRA.
#[derive(Debug, Clone)]
struct Params {
    pax_ratio: f64,
    pax_size: usize,
    neu: f64,
    gm: f64,
    ill: f64,
    neu_limit: f64,
    edge_thresh: f64,
    edge_coef: f64,
    edge_const: f64,
    wsrx: f64,
    beak_angle: f64,
    beak_width: f64,
    beak_mult: f64,
    sigma: f64,
    min_corr: f64,
    aspect: f64,
    gray: f64,
    alpha: f64,
    beta: f64,
    midtone: f64,
    slope: f64,
}

/// Everything the slide rendering reads (Kodak's data, see the bundle).
pub struct Slide {
    link: Lut16,
    link_in: [Vec<f64>; 3],
    density: Vec<u16>,
    s6: Vec<u16>,
    fwd: Vec<u16>,
    bck: Vec<u16>,
    /// Linear value of a ROMM code (gamma 1.8).
    romm_lin: Vec<f64>,
    /// ROMM linear RGB -> sRGB linear RGB (srgb.pf's inverse colorants x romm.pf's).
    to_srgb: [[f64; 3]; 3],
    out: Chain,
    p: Params,
    /// Black and white ends for the user's adjustments ([`crate::adjust`]).
    pub adjust_domain: crate::adjust::Domain,
}

/// A frame's scene balance: what DSBA measured and the three tables SRA built.
#[derive(Debug, Clone)]
pub struct Balance {
    /// The neutral level, in Ansel's print-density-like scale (grey = 1550, limited to +-880).
    pub neutral: f64,
    /// Colour cast, green-magenta and illuminant axes (integers, as Kodak truncates them).
    pub gm: i64,
    pub ill: i64,
    /// One table per channel from the 12-bit value after the brightness table to the balanced
    /// 12-bit value (SRA's output; [`Slide::luts`] puts the brightness table in front).
    pub luts: [Vec<u16>; 3],
}

/// N, GM and ILL per block, and the block grid's width and height.
type Blocks = (Vec<i32>, Vec<i32>, Vec<i32>, usize, usize);

fn ints(t: &str) -> Vec<Vec<i64>> {
    let mut v = Vec::new();
    for l in t.lines() {
        let l = l.trim();
        if l.is_empty() || l.starts_with('#') || l.starts_with('*') || l.contains("NUM_") || l.contains("LUT_NAME") {
            continue;
        }
        let rhs = l.rsplit('=').next().unwrap_or(l);
        let row: Vec<i64> = rhs.split_whitespace().filter_map(|w| w.parse().ok()).collect();
        if !row.is_empty() {
            v.push(row);
        }
    }
    v
}

fn table(src: &Source, rel: &str, len: usize, last: bool) -> Result<Vec<u16>> {
    let rows = ints(&src.text(rel)?);
    let v: Vec<u16> = rows.iter().map(|r| (if last { r[r.len() - 1] } else { r[0] }).clamp(0, 65535) as u16).collect();
    if v.len() != len || v.windows(2).any(|w| w[1] < w[0]) {
        return Err(format!("{rel}: expected {len} increasing values, got {}", v.len()));
    }
    Ok(v)
}

impl Slide {
    /// Kodak's data as bundled with this project.
    pub fn bundled() -> Result<Slide> {
        Slide::from_source(&Source::embedded())
    }

    /// [`Slide::bundled`], parsed once per process and shared.
    pub fn shared() -> Result<std::sync::Arc<Slide>> {
        static SHARED: std::sync::OnceLock<Result<std::sync::Arc<Slide>>> = std::sync::OnceLock::new();
        SHARED.get_or_init(|| Slide::bundled().map(std::sync::Arc::new)).clone()
    }

    pub fn from_source(src: &Source) -> Result<Slide> {
        let link = icc::lut16_a2b0(&src.read(LINK)?).map_err(|e| format!("{LINK}: {e}"))?;
        let link_in = link.prepare_inputs(4096);
        let (romm_m, gamma) = icc::matrix_gamma(&src.read(ROMM)?).map_err(|e| format!("{ROMM}: {e}"))?;
        let out = Chain::load(src)?;
        let inv = out.minv;
        let to_srgb: [[f64; 3]; 3] = std::array::from_fn(|r| std::array::from_fn(|c| (0..3).map(|k| inv[r][k] * romm_m[k][c]).sum()));
        let romm_lin = (0..4096).map(|v| (v as f64 / 4095.0).powf(gamma)).collect();
        let dsba = Dpi::read(src, DSBA)?;
        let sra = Dpi::read(src, SRA_PARAMS)?;
        let sra_data = Dpi::read(src, SRA_DATA)?;
        let p = Params {
            pax_ratio: dsba.num("DSBA_PAX_RATIO")?,
            pax_size: dsba.int("DSBA_PAX_SIZE")? as usize,
            neu: dsba.num("DSBA_NEU_BUTTON")?,
            gm: dsba.num("DSBA_GM_BUTTON")?,
            ill: dsba.num("DSBA_ILL_BUTTON")?,
            neu_limit: dsba.num("DSBA_NEU_OVER_CONSTRAINT")?,
            edge_thresh: dsba.num("DSBA_EDGE_THRESH")?,
            edge_coef: dsba.num("DSBA_EDGE_COEF")?,
            edge_const: dsba.num("DSBA_EDGE_CONST")?,
            wsrx: dsba.num("DSBA_WSRX_CONST")?,
            beak_angle: dsba.num("DSBA_SFS_BEAK_ANGLE")?,
            beak_width: dsba.num("DSBA_SFS_BEAK_WIDTH")?,
            beak_mult: dsba.num("DSBA_SFS_BEAK_MULT")?,
            sigma: dsba.num("DSBA_SFS_SIGMA")?,
            min_corr: dsba.num("DSBA_SFS_MIN_CORR")?,
            aspect: dsba.num("DSBA_SFS_ASPECT_RATIO")?,
            gray: sra_data.num("SRA_GRAY_POINT")?,
            alpha: sra.num("SRA_ALPHA")?,
            beta: sra.num("SRA_BETA")?,
            midtone: sra.num("SRA_MIDTONE_RANGE")?,
            slope: sra.num("SRA_HIGHLIGHT_SLOPE")?,
        };
        let mut s = Slide {
            link,
            link_in,
            density: crate::colour::density_lut(),
            s6: table(src, S6, 4096, true)?,
            fwd: table(src, FWD, 4096, false)?,
            bck: table(src, BCK, 2442, false)?,
            romm_lin,
            to_srgb,
            out,
            p,
            adjust_domain: crate::adjust::Domain::kodak(0.0, 4095.0),
        };
        // The adjustments' ends: where the grey output first reaches 5 % and 95 % (as for negatives).
        s.adjust_domain = super::adjust_domain_by(|v| s.out8([v; 3]));
        Ok(s)
    }

    // ---- Kodak colour ------------------------------------------------------------------------

    /// TLB's 12-bit value of one density code: PosMatrix diagonal 0.25, truncated after + 0.5.
    fn pos12(&self, x14: u16) -> usize {
        ((self.density[(x14 as usize).min(self.density.len() - 1)] as f64 * POS_MATRIX_DIAG + 0.5) as usize).min(4095)
    }

    /// One pixel of 14-bit corrected values to the device link's 12-bit ROMM RGB output.
    pub fn romm12(&self, x14: [u16; 3]) -> [u16; 3] {
        let p = x14.map(|x| self.pos12(x));
        self.link_romm(p)
    }

    /// The device link on TLB's 12-bit densities (input v / 4095), output x 4095, rounded.
    pub fn link_romm(&self, p: [usize; 3]) -> [u16; 3] {
        let o = self.link.eval_grid(std::array::from_fn(|c| self.link_in[c][p[c].min(4095)]));
        o.map(|v| (v / 65535.0 * 4095.0 + 0.5).floor().clamp(0.0, 4095.0) as u16)
    }

    /// The brightness table's output of ROMM code `v`.
    pub fn bright(&self, v: u16) -> u16 {
        self.s6[(v as usize).min(4095)]
    }

    /// The tables applied to the device link's output: the brightness table alone, or with the
    /// scene balance's.
    pub fn luts(&self, balance: Option<&Balance>) -> [Vec<u16>; 3] {
        match balance {
            Some(b) => std::array::from_fn(|c| self.s6.iter().map(|&q| b.luts[c][q as usize]).collect()),
            None => std::array::from_fn(|_| self.s6.clone()),
        }
    }

    /// The tables on `img` (device link output, 12 bits) in place.
    pub fn prepare(&self, img: &mut Image12, balance: Option<&Balance>) {
        let l = self.luts(balance);
        for px in img.data.chunks_exact_mut(3) {
            for c in 0..3 {
                px[c] = l[c][(px[c] as usize).min(4095)];
            }
        }
    }

    /// One 12-bit ROMM value triple to 8-bit sRGB: `romm.pf` (matrix, gamma 1.8) -> `srgb.pf`.
    pub fn out8(&self, v: [u16; 3]) -> [u8; 3] {
        let lin: [f64; 3] = v.map(|x| self.romm_lin[(x as usize).min(4095)]);
        let m = &self.to_srgb;
        let rgb = self.out.display_from_linear(std::array::from_fn(|r| m[r][0] * lin[0] + m[r][1] * lin[1] + m[r][2] * lin[2]));
        rgb.map(|x| (x * 255.0 + 0.5).floor().clamp(0.0, 255.0) as u8)
    }

    /// The user's adjustments (on the 12-bit ROMM codes, where Kodak applies its own colour
    /// settings), then the output step to 8-bit sRGB. `img` is [`Self::prepare`]d.
    pub fn finish(&self, img: &mut Image12, adj: &crate::adjust::Adjust, scale: usize) -> Vec<u8> {
        adj.apply12(&mut img.data, img.w, img.h, &self.adjust_domain, scale);
        let mut out = vec![0u8; img.data.len()];
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 16);
        let rows = img.h.div_ceil(threads).max(1);
        std::thread::scope(|s| {
            for (src, dst) in img.data.chunks(rows * img.w * 3).zip(out.chunks_mut(rows * img.w * 3)) {
                s.spawn(move || {
                    for (p, q) in src.chunks_exact(3).zip(dst.chunks_exact_mut(3)) {
                        q.copy_from_slice(&self.out8([p[0], p[1], p[2]]));
                    }
                });
            }
        });
        out
    }

    /// [`Self::prepare`] and [`Self::finish`] on a frame of device link output.
    pub fn render(&self, img: &mut Image12, balance: Option<&Balance>, adj: &crate::adjust::Adjust, scale: usize) -> Vec<u8> {
        self.prepare(img, balance);
        self.finish(img, adj, scale)
    }

    // ---- scene balance -----------------------------------------------------------------------

    /// The balance of one frame from its device link output (12-bit ROMM, scan orientation, any
    /// size): Ansel's 376-px analysis image with the brightness table on it, in strip order.
    pub fn analyse(&self, romm: &Image12) -> Result<Balance> {
        let (small, w, h) = analysis_image(romm);
        let small: Vec<i32> = small.iter().map(|&v| self.s6[(v.clamp(0, 4095)) as usize] as i32).collect();
        let (strip, sw, sh) = strip_order(&small, w, h);
        self.analyse_strip(&strip, sw, sh)
    }

    /// [`Self::analyse`] on an analysis image already in strip order with the brightness table applied.
    pub fn analyse_strip(&self, img: &[i32], w: usize, h: usize) -> Result<Balance> {
        let (n, gm, ill, pw, ph) = self.pax(img, w, h)?;
        let (neutral, gm, ill) = self.dsba(&n, &gm, &ill, pw, ph);
        Ok(Balance { neutral, gm: gm as i64, ill: ill as i64, luts: self.sra(neutral, gm, ill) })
    }

    /// Block statistics: N, GM, ILL per block (row-major, `ph` rows of `pw`).
    fn pax(&self, img: &[i32], w: usize, h: usize) -> Result<Blocks> {
        let p = &self.p;
        if w == 0 || h == 0 || img.len() != w * h * 3 {
            return Err("slide balance: empty or inconsistent analysis image".into());
        }
        let (pw, ph) = if h < w { ((p.pax_size * w / h).min(w), p.pax_size) } else { (p.pax_size, (p.pax_size * h / w).min(h)) };
        let bw = ((w as f64 * p.pax_ratio / pw as f64) as usize).max(1);
        let bh = ((h as f64 * p.pax_ratio / ph as f64) as usize).max(1);
        if bw * pw > w || bh * ph > h {
            return Err("slide balance: analysis image too small".into());
        }
        let x0 = ((w - bw * pw) as f64 * 0.5) as usize;
        let y0 = ((h - bh * ph) as f64 * 0.5) as usize;
        let cnt = (bw * bh) as i64;
        let (mut n, mut gm, mut ill) = (Vec::new(), Vec::new(), Vec::new());
        for by in 0..ph {
            for bx in 0..pw {
                let mut a = [0i64; 3];
                for y in y0 + by * bh..y0 + (by + 1) * bh {
                    for x in x0 + bx * bw..x0 + (bx + 1) * bw {
                        for c in 0..3 {
                            a[c] += img[(y * w + x) * 3 + c] as i64;
                        }
                    }
                }
                let [r, g, b] = a.map(|s| self.fwd[((cnt + 2 * s) / (2 * cnt)).clamp(0, 4095) as usize] as i32);
                n.push((r + g + b) / 3);
                gm.push((2 * g - r - b) >> 2);
                ill.push((b - r) >> 1);
            }
        }
        Ok((n, gm, ill, pw, ph))
    }

    /// DSBA: neutral level and the two cast axes from the block statistics.
    fn dsba(&self, n: &[i32], gm: &[i32], ill: &[i32], w: usize, h: usize) -> (f64, f64, f64) {
        let p = &self.p;
        let mut mask = vec![false; w * h];
        let thresh = (p.edge_thresh * p.neu) as i32;
        for y in 1..h.saturating_sub(1) {
            for x in 1..w.saturating_sub(1) {
                let (mut lo, mut hi) = (i32::MAX, i32::MIN);
                for yy in y - 1..=y + 1 {
                    for xx in x - 1..=x + 1 {
                        lo = lo.min(n[yy * w + xx]);
                        hi = hi.max(n[yy * w + xx]);
                    }
                }
                mask[y * w + x] = hi - lo > thresh;
            }
        }
        if (mask.iter().filter(|&&m| m).count() as f64) < (w * h) as f64 * 0.02 {
            mask.iter_mut().for_each(|m| *m = true);
        }
        let (wf, hf) = (w as f64, h as f64);
        let (mut sn, mut sg) = (0.0, 0.0);
        for y in 0..h {
            for x in 0..w {
                if mask[y * w + x] {
                    let g = (-0.5 * (((x as f64 - (wf * 0.5 - 0.5)) / (wf * 0.25)).powi(2) + ((y as f64 - hf * 0.6) / (hf * 0.25)).powi(2))).exp() * 3.0 + 1.0;
                    sn += n[y * w + x] as f64 * g;
                    sg += g;
                }
            }
        }
        // Weighted maxima of four bands of rows (H / 4 rows each; the remainder is unused).
        let q = h / 4;
        let (mut num, mut den) = (0.0, 0.0);
        for (k, wt) in [1.0, 4.0, 4.0, 3.0].into_iter().enumerate() {
            let m = (k * q..(k + 1) * q).flat_map(|y| (0..w).map(move |x| (y, x))).filter(|&(y, x)| mask[y * w + x]).map(|(y, x)| n[y * w + x]).max().unwrap_or(0).max(0);
            if m > 0 {
                num += wt * m as f64;
                den += wt;
            }
        }
        let top = (if den > 0.0 { num / den } else { 0.0 }) - p.wsrx * p.neu;
        let mean = sn / sg - p.edge_const * p.neu;
        let neu = p.edge_coef * mean + (1.0 - p.edge_coef) * top;
        let rad = |d: f64| d.to_radians();
        let s2 = 1.0 / (2.0 * p.sigma * p.sigma);
        let s8 = 1.0 / (2.0 * (p.sigma * p.aspect).powi(2));
        let (mut ca, mut cb, mut cnt) = (0.0, 0.0, 0usize);
        for i in 0..w * h {
            if !(mask[i] || n[i] as f64 >= neu) {
                continue;
            }
            let (a, b) = (gm[i] as f64 / p.gm, ill[i] as f64 / p.ill);
            let mut wgt = (-b * b * s8 - a * a * s2).exp() * (1.0 - p.min_corr) + p.min_corr;
            let an = (-a / b).atan() - rad(p.beak_angle);
            if b < 0.0 && an.abs() < 4.0 * rad(p.beak_width) {
                let e = (-an * an / (2.0 * rad(p.beak_width).powi(2))).exp();
                let w2 = (-(b / p.beak_mult).powi(2) * s8 - (a / p.beak_mult).powi(2) * s2).exp() * (1.0 - p.min_corr) + p.min_corr;
                wgt = (1.0 - e) * wgt + w2 * e;
            }
            ca += wgt * a;
            cb += wgt * b;
            cnt += 1;
        }
        let c = cnt.max(1) as f64;
        let (g, l) = (ca / c * p.gm, cb / c * p.ill);
        let lim = p.neu_limit * p.neu;
        let neutral = (p.gray + (neu - p.gray).trunc()).clamp(p.gray - lim, p.gray + lim);
        (neutral, g.trunc(), l.trunc())
    }

    /// SRA: one table per channel from the neutral level and the cast.
    fn sra(&self, neu: f64, gm: f64, ill: f64) -> [Vec<u16>; 3] {
        let p = &self.p;
        let nn = self.bck.len();
        let (al, be) = (p.alpha, p.beta);
        let (x0, x1, y0, y1) = (0.0, nn as f64 - 1.0, 0.0, nn as f64 - 1.0);
        let (xg, yg) = (neu, p.gray);
        let xl = (xg - p.midtone).max((x0 + xg) / 2.0);
        let xh = (xg + p.midtone).min((xg + x1) / 2.0);
        let mut yl = (yg - p.midtone).max(y0);
        if yl - y0 < (yg - y0) * 0.25 {
            yl = (yg - y0) * 0.25;
        }
        let yh = yg + p.midtone.min((y1 - yg) * 0.75);
        let xs = [x0, (x0 + xl) / 2.0, xl, (xl + xg) / 2.0, xg, (xg + xh) / 2.0, xh, (xh + x1) / 2.0, x1];
        let mut ys = [0.0f64; 9];
        ys[0] = y0;
        ys[4] = yg;
        ys[8] = y1;
        ys[5] = ((y1 - yg) / (x1 - xg) * (1.0 - al) + (yh - yg) / (xh - xg) * al) * (xs[5] - xg) + yg;
        ys[3] = yg - ((yg - yl) / (xg - xl) * al + (yg - y0) / (xg - x0) * (1.0 - al)) * (xg - xs[3]);
        ys[6] = yh * be + ((xh - xs[5]) * (y1 - ys[5]) / (x1 - xs[5]) + ys[5]) * (1.0 - be);
        ys[2] = yl * be + (ys[3] - (xs[3] - xl) * (ys[3] - y0) / (xs[3] - x0)) * (1.0 - be);
        ys[7] = (xs[7] - xh) * (y1 - yh) / (x1 - xh) + yh;
        ys[1] = yl - (xl - xs[1]) * (yl - y0) / (xl - x0);
        if yg < xg {
            for i in 0..8 {
                ys[i + 1] = ys[i + 1].min(ys[i] + p.slope * (xs[i + 1] - xs[i]));
            }
        }
        let interp = |x: f64| -> f64 {
            if x <= xs[0] {
                return ys[0];
            }
            for i in 0..8 {
                if x <= xs[i + 1] {
                    let d = xs[i + 1] - xs[i];
                    return if d > 0.0 { ys[i] + (ys[i + 1] - ys[i]) * (x - xs[i]) / d } else { ys[i + 1] };
                }
            }
            ys[8]
        };
        let ren: Vec<i64> = (0..nn).map(|i| ((interp(i as f64) + 0.5).trunc() as i64).clamp(0, nn as i64 - 1)).collect();
        let off = [(-2.0 / 3.0 * gm - ill).trunc() as i64, (4.0 / 3.0 * gm).trunc() as i64, (-2.0 / 3.0 * gm + ill).trunc() as i64];
        std::array::from_fn(|c| {
            let back: Vec<u16> = (0..nn).map(|i| self.bck[(ren[i] - off[c]).clamp(0, nn as i64 - 1) as usize].min(4095)).collect();
            (0..4096).map(|v| back[(self.fwd[v] as usize).min(nn - 1)]).collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The picture of the prototype's golden numbers (work/decomp/slide/golden.json): 14-bit,
    /// 376 x 251, by integer formula.
    fn golden_x14(x: usize, y: usize) -> [u16; 3] {
        [(200 + (x * 37 + y * 11) % 3000 + 25 * y) as u16, (300 + (x * 13 + y * 29) % 2500 + 30 * x) as u16, (150 + (x * y) % 4000 + 10 * x) as u16]
    }

    const POINTS: [(usize, usize); 6] = [(0, 0), (10, 20), (100, 200), (125, 188), (250, 375), (60, 300)];

    /// Exact against the prototype's golden numbers: the density step, the brightness table fed
    /// with the prototype's device-link output, the block statistics, DSBA's result, SRA's tables
    /// and the output step, all exact (no tolerance was needed). The device link is ours
    /// (trilinear like the prototype, so this proves port = prototype, not port = Kodak).
    #[test]
    fn golden() {
        let s = Slide::bundled().unwrap();
        let x14: [[u16; 3]; 6] = [[200, 300, 150], [1300, 1450, 550], [5200, 6800, 2150], [5656, 7009, 5530], [8075, 13675, 5650], [4460, 9940, 5150]];
        let tlb12: [[usize; 3]; 6] = [[1674, 1520, 1784], [963, 921, 1290], [436, 334, 772], [404, 323, 413], [269, 69, 405], [494, 190, 440]];
        let romm: [[u16; 3]; 6] = [[511, 552, 468], [1188, 1203, 910], [2391, 2499, 1784], [2534, 2624, 2478], [3149, 3447, 2715], [2525, 2883, 2500]];
        let after_s6: [[u16; 3]; 6] = [[496, 538, 448], [1254, 1272, 935], [2709, 2844, 1962], [2887, 3000, 2817], [3667, 3989, 3115], [2876, 3328, 2845]];
        for (k, &(y, x)) in POINTS.iter().enumerate() {
            assert_eq!(golden_x14(x, y), x14[k]);
            assert_eq!(x14[k].map(|v| s.pos12(v)), tlb12[k], "tlb12 {k}");
            // The device link: trilinear, within one code of the prototype's rounding.
            let r = s.link_romm(tlb12[k]);
            assert_eq!(r, romm[k], "link {k}");
            assert_eq!(romm[k].map(|v| s.bright(v)), after_s6[k], "S6 {k}");
        }
        // The whole picture through the brightness table, then the balance (strip order).
        let (w, h) = (376usize, 251usize);
        let mut q = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                q.extend(s.romm12(golden_x14(x, y)).map(|v| s.bright(v) as i32));
            }
        }
        let (st, sw, sh) = strip_order(&q, w, h);
        let (n, gm, ill, pw, ph) = s.pax(&st, sw, sh).unwrap();
        assert_eq!((ph, pw), (35, 24));
        let near = |a: &[i32], b: [i32; 6]| a[..6] == b;
        assert!(near(&n, [1979, 1991, 2019, 2005, 1981, 1988]), "{:?}", &n[..6]);
        assert!(near(&gm, [60, 93, 109, 102, 100, 88]), "{:?}", &gm[..6]);
        assert!(near(&ill, [-49, -69, -57, -51, -55, -32]), "{:?}", &ill[..6]);
        let b = s.analyse_strip(&st, sw, sh).unwrap();
        assert_eq!((b.neutral, b.gm, b.ill), (1784.0, 16, -16));
        let sample = |t: &[u16]| (0..4096).step_by(315).map(|v| t[v]).collect::<Vec<_>>();
        assert_eq!(sample(&b.luts[0]), [0, 192, 310, 413, 526, 677, 879, 1122, 1400, 1685, 2021, 2506, 3294, 4092]);
        assert_eq!(sample(&b.luts[1]), [0, 184, 295, 391, 497, 636, 820, 1061, 1339, 1620, 1944, 2430, 3233, 4081]);
        assert_eq!(sample(&b.luts[2]), [4, 211, 344, 462, 583, 758, 991, 1268, 1543, 1826, 2171, 2671, 3400, 4095]);
        // SRA's tables for a cast-free picture at two neutral levels (the prototype's checks).
        assert_eq!(sample(&s.sra(1300.0, 0.0, 0.0)[0]), [0, 740, 1557, 2026, 2378, 2716, 2971, 3177, 3350, 3491, 3627, 3768, 3934, 4095]);
        assert_eq!(sample(&s.sra(1800.0, 0.0, 0.0)[0]), [0, 190, 303, 401, 507, 652, 838, 1083, 1358, 1640, 1968, 2449, 3240, 4095]);
        // Final 12-bit values (balance applied to the prototype's ROMM values) and the 8-bit output.
        let final12: [[u16; 3]; 6] = [[265, 267, 268], [524, 502, 459], [1571, 1628, 1054], [1733, 1786, 1813], [2955, 3785, 2128], [1719, 2195, 1835]];
        let srgb8: [[u8; 3]; 6] = [[20, 21, 21], [46, 41, 37], [123, 122, 75], [123, 131, 132], [170, 248, 129], [96, 160, 130]];
        for k in 0..6 {
            let f: [u16; 3] = std::array::from_fn(|c| b.luts[c][after_s6[k][c] as usize]);
            assert_eq!(f, final12[k], "final12 {k}");
            assert_eq!(s.out8(f), srgb8[k], "srgb8 {k}");
        }
    }

    /// A neutral stays neutral through the whole path (density table, link, brightness table,
    /// balance, output), and the output is monotonic in density.
    #[test]
    fn neutral_stays_neutral() {
        let s = Slide::bundled().unwrap();
        let mut last = 256;
        for d in [0.0f64, 0.3, 0.6, 1.0, 1.5, 2.0, 2.5] {
            let x = (16000.0 * 10f64.powf(-d)).round() as u16;
            let r = s.romm12([x; 3]);
            assert!(r.iter().max().unwrap() - r.iter().min().unwrap() <= 8, "link {d}: {r:?}");
            let q = r.map(|v| s.bright(v));
            let o = s.out8(q);
            assert!(o.iter().max().unwrap() - o.iter().min().unwrap() <= 3, "out {d}: {o:?}");
            assert!((o[1] as i32) <= last, "not monotonic at {d}");
            last = o[1] as i32;
        }
        assert!(last < 100, "dense end should be dark: {last}");
        // A flat grey frame balances to a neutral with no cast.
        let img = Image12 { w: 120, h: 80, data: (0..120 * 80).flat_map(|_| s.romm12([1600; 3])).collect() };
        let b = s.analyse(&img).unwrap();
        assert!(b.gm.abs() <= 2 && b.ill.abs() <= 2, "{b:?}");
    }
}
