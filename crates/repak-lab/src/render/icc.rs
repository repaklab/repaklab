//! The output colour step: 12-bit balanced densities → `rpd.pf` (Kodak's reference print
//! density input profile, an ICC lut16 A2B0 to Lab) → `srgb.pf` (matrix/TRC) → 8-bit sRGB.
//!
//! Kodak evaluates this as one combined KCMS transform whose interpolation and rounding are not
//! decoded. **Our evaluation** (a documented standard method, not Kodak's): input curves by
//! 12-bit index, trilinear interpolation in the 31³ grid, output curves by linear interpolation,
//! ICC v2 16-bit Lab → XYZ (D50), the inverse of srgb.pf's colorant matrix, clip to 0..1, the
//! inverse of its tone curve by linear interpolation, round to 8 bits. `unity.pf` (saturation
//! and B&W-effect placeholders at default settings) is skipped. Kodak's own result may differ by
//! a few levels in saturated colours.


use super::Result;

/// A lut16 (mft2) tag with three inputs and three outputs.
#[derive(Debug, Clone)]
pub struct Lut16 {
    pub grid: usize,
    pub in_t: [Vec<f64>; 3],
    pub clut: Vec<[f64; 3]>,
    pub out_t: [Vec<f64>; 3],
}

fn tags(d: &[u8]) -> Result<Vec<([u8; 4], usize, usize)>> {
    let be32 = |o: usize| -> Result<usize> {
        d.get(o..o + 4).map(|x| u32::from_be_bytes([x[0], x[1], x[2], x[3]]) as usize).ok_or_else(|| "ICC profile truncated".to_string())
    };
    let n = be32(128)?;
    (0..n.min(256))
        .map(|i| {
            let o = 132 + 12 * i;
            let sig = d.get(o..o + 4).ok_or("ICC tag table truncated")?;
            Ok(([sig[0], sig[1], sig[2], sig[3]], be32(o + 4)?, be32(o + 8)?))
        })
        .collect()
}

fn tag<'a>(d: &'a [u8], sig: &[u8; 4]) -> Result<&'a [u8]> {
    let (_, off, size) = tags(d)?
        .into_iter()
        .find(|(s, _, _)| s == sig)
        .ok_or_else(|| format!("ICC tag {} missing", String::from_utf8_lossy(sig)))?;
    d.get(off..off + size).ok_or_else(|| "ICC tag out of range".to_string())
}

fn u16s(b: &[u8], at: usize, n: usize) -> Result<Vec<f64>> {
    let s = b.get(at..at + 2 * n).ok_or("ICC data truncated")?;
    Ok(s.chunks_exact(2).map(|x| u16::from_be_bytes([x[0], x[1]]) as f64).collect())
}

impl Lut16 {
    pub fn parse(t: &[u8]) -> Result<Lut16> {
        if t.get(0..4) != Some(b"mft2") || t.len() < 52 {
            return Err("A2B0 is not a lut16 tag".into());
        }
        let (nin, nout, grid) = (t[8] as usize, t[9] as usize, t[10] as usize);
        if nin != 3 || nout != 3 || grid < 2 {
            return Err(format!("lut16 {nin} -> {nout}, grid {grid}: expected 3 -> 3"));
        }
        let nie = u16::from_be_bytes([t[48], t[49]]) as usize;
        let noe = u16::from_be_bytes([t[50], t[51]]) as usize;
        let mut p = 52;
        let mut in_t: [Vec<f64>; 3] = Default::default();
        for c in in_t.iter_mut() {
            *c = u16s(t, p, nie)?;
            p += 2 * nie;
        }
        let ng = grid * grid * grid;
        let flat = u16s(t, p, ng * 3)?;
        p += 2 * ng * 3;
        let clut = flat.chunks_exact(3).map(|x| [x[0], x[1], x[2]]).collect();
        let mut out_t: [Vec<f64>; 3] = Default::default();
        for c in out_t.iter_mut() {
            *c = u16s(t, p, noe)?;
            p += 2 * noe;
        }
        Ok(Lut16 { grid, in_t, clut, out_t })
    }

    /// 12-bit RGB → Lab16 (v2 encoding, 0..65535 per component).
    pub fn eval(&self, v: [u16; 3]) -> [f64; 3] {
        let g = self.grid;
        let x: [f64; 3] = std::array::from_fn(|c| {
            let t = &self.in_t[c];
            t[(v[c] as usize).min(t.len() - 1)] / 65535.0 * (g - 1) as f64
        });
        self.finish(x)
    }

    /// Any-length input curves: `x` are the three inputs as positions 0..=1 along each curve
    /// (the curve is read by linear interpolation), then the grid and the output curves as
    /// [`Self::eval`]. Used for profiles whose input curves are not 4096 long (the slide device
    /// link: 511 entries, 12-bit input v / 4095) and for Lab -> Lab profiles (input = Lab16 / 65535).
    pub fn eval_pos(&self, x: [f64; 3]) -> [f64; 3] {
        let g = (self.grid - 1) as f64;
        self.finish(std::array::from_fn(|c| {
            let t = &self.in_t[c];
            interp_index(t, x[c].clamp(0.0, 1.0) * (t.len() - 1) as f64) / 65535.0 * g
        }))
    }

    /// The input curves read at the positions `i / (n - 1)`, scaled to 0..=grid-1, as
    /// [`Self::eval_grid`] takes them: tables for inputs that come in `n` steps (12-bit: 4096).
    pub fn prepare_inputs(&self, n: usize) -> [Vec<f64>; 3] {
        let g = (self.grid - 1) as f64;
        std::array::from_fn(|c| {
            let t = &self.in_t[c];
            (0..n).map(|i| interp_index(t, i as f64 / (n - 1) as f64 * (t.len() - 1) as f64) / 65535.0 * g).collect()
        })
    }

    /// The trilinear grid and the output curves, from input curve outputs already scaled to
    /// 0..=grid-1 ([`Self::prepare_inputs`]).
    pub fn eval_grid(&self, x: [f64; 3]) -> [f64; 3] {
        self.finish(x)
    }

    /// Grid (trilinear) and output curves, from the input curves' outputs scaled to 0..=grid-1.
    fn finish(&self, x: [f64; 3]) -> [f64; 3] {
        let g = self.grid;
        let i0: [usize; 3] = std::array::from_fn(|c| (x[c].floor() as usize).min(g - 2));
        let f: [f64; 3] = std::array::from_fn(|c| x[c] - i0[c] as f64);
        let mut out = [0f64; 3];
        for dr in 0..2 {
            let wr = if dr == 1 { f[0] } else { 1.0 - f[0] };
            for dg in 0..2 {
                let wg = if dg == 1 { f[1] } else { 1.0 - f[1] };
                for db in 0..2 {
                    let wb = if db == 1 { f[2] } else { 1.0 - f[2] };
                    let n = &self.clut[((i0[0] + dr) * g + i0[1] + dg) * g + i0[2] + db];
                    let wt = wr * wg * wb;
                    for c in 0..3 {
                        out[c] += wt * n[c];
                    }
                }
            }
        }
        std::array::from_fn(|c| interp_index(&self.out_t[c], out[c] / 65535.0 * (self.out_t[c].len() - 1) as f64))
    }
}

/// Linear interpolation in a table at fractional index `pos` (clamped to the ends).
fn interp_index(t: &[f64], pos: f64) -> f64 {
    let last = t.len() - 1;
    if pos <= 0.0 {
        return t[0];
    }
    if pos >= last as f64 {
        return t[last];
    }
    let i = pos.floor() as usize;
    let fr = pos - i as f64;
    t[i] * (1.0 - fr) + t[i + 1] * fr
}

/// A Lab16 value (v2 encoding, L 0..65280) through a Lab -> Lab profile, to Lab16.
fn effect_lab(e: &Lut16, lab: [f64; 3]) -> [f64; 3] {
    e.eval_pos(lab.map(|v| v / 65535.0))
}

/// The ICC tags of a profile that [`Lut16::parse`] and the matrix/curve readers need, for the
/// other modules of this directory.
pub fn lut16_a2b0(profile: &[u8]) -> Result<Lut16> {
    Lut16::parse(tag(profile, b"A2B0")?)
}

/// A matrix/TRC profile's colorants and gamma (`curv` with one entry: u8.8 fixed point).
pub fn matrix_gamma(profile: &[u8]) -> Result<([[f64; 3]; 3], f64)> {
    let xyz = |sig: &[u8; 4]| -> Result<[f64; 3]> {
        let t = tag(profile, sig)?;
        let v = |k: usize| -> Result<f64> {
            let b = t.get(8 + 4 * k..12 + 4 * k).ok_or("XYZ tag truncated")?;
            Ok(i32::from_be_bytes([b[0], b[1], b[2], b[3]]) as f64 / 65536.0)
        };
        Ok([v(0)?, v(1)?, v(2)?])
    };
    let (r, g, b) = (xyz(b"rXYZ")?, xyz(b"gXYZ")?, xyz(b"bXYZ")?);
    let t = tag(profile, b"rTRC")?;
    let n = t.get(8..12).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])).ok_or("TRC truncated")?;
    if t.get(0..4) != Some(b"curv") || n != 1 {
        return Err("expected a gamma-only curve".into());
    }
    let gm = u16::from_be_bytes([t[12], t[13]]) as f64 / 256.0;
    Ok(([[r[0], g[0], b[0]], [r[1], g[1], b[1]], [r[2], g[2], b[2]]], gm))
}

/// The rendering chain rpd.pf → srgb.pf.
#[derive(Debug, Clone)]
pub struct Chain {
    pub rpd: Lut16,
    /// Colorant matrix of srgb.pf (linear RGB → XYZ D50).
    pub m: [[f64; 3]; 3],
    /// Inverse colorant matrix of srgb.pf (XYZ → linear RGB).
    pub minv: [[f64; 3]; 3],
    /// srgb.pf tone curve (0..1), increasing.
    pub trc: Vec<f64>,
}

fn inv3(m: [[f64; 3]; 3]) -> Result<[[f64; 3]; 3]> {
    let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1]) - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    if det.abs() < 1e-12 {
        return Err("srgb.pf: singular colorant matrix".into());
    }
    let c = |a: usize, b: usize, cc: usize, d: usize| m[a][b] * m[cc][d] - m[a][d] * m[cc][b];
    Ok([
        [c(1, 1, 2, 2) / det, -c(0, 1, 2, 2) / det, c(0, 1, 1, 2) / det],
        [-c(1, 0, 2, 2) / det, c(0, 0, 2, 2) / det, -c(0, 0, 1, 2) / det],
        [c(1, 0, 2, 1) / det, -c(0, 0, 2, 1) / det, c(0, 0, 1, 1) / det],
    ])
}

impl Chain {
    /// From `Config/ColorCorrection/rpd.pf` and `srgb.pf` under the COM server directory.
    pub fn load(src: &super::data::Source) -> Result<Chain> {
        let read = |n: &str| src.read(&format!("Config/ColorCorrection/{n}"));
        let rpd = read("rpd.pf")?;
        let rpd = Lut16::parse(tag(&rpd, b"A2B0")?)?;
        let s = read("srgb.pf")?;
        let xyz = |sig: &[u8; 4]| -> Result<[f64; 3]> {
            let t = tag(&s, sig)?;
            let v = |k: usize| -> Result<f64> {
                let b = t.get(8 + 4 * k..12 + 4 * k).ok_or("XYZ tag truncated")?;
                Ok(i32::from_be_bytes([b[0], b[1], b[2], b[3]]) as f64 / 65536.0)
            };
            Ok([v(0)?, v(1)?, v(2)?])
        };
        let (r, g, b) = (xyz(b"rXYZ")?, xyz(b"gXYZ")?, xyz(b"bXYZ")?);
        let m = [[r[0], g[0], b[0]], [r[1], g[1], b[1]], [r[2], g[2], b[2]]];
        let t = tag(&s, b"rTRC")?;
        if t.get(0..4) != Some(b"curv") {
            return Err("srgb.pf: rTRC is not a curve".into());
        }
        let n = u32::from_be_bytes([t[8], t[9], t[10], t[11]]) as usize;
        if n < 2 {
            return Err("srgb.pf: gamma-only TRC not supported".into());
        }
        let trc: Vec<f64> = u16s(t, 12, n)?.into_iter().map(|v| v / 65535.0).collect();
        if trc.windows(2).any(|w| w[1] <= w[0]) {
            return Err("srgb.pf: TRC not increasing".into());
        }
        Ok(Chain { rpd, m, minv: inv3(m)?, trc })
    }

    /// One pixel: 12-bit balanced densities → 8-bit sRGB.
    pub fn pixel(&self, v: [u16; 3]) -> [u8; 3] {
        Self::round8(self.lab_to_srgb(self.rpd.eval(v)))
    }

    /// [`Self::pixel`] with a B&W effect profile ([`super::bw`]) between `rpd.pf` and `srgb.pf`,
    /// where Kodak's output step puts it.
    pub fn pixel_effect(&self, v: [u16; 3], effect: &Lut16) -> [u8; 3] {
        Self::round8(self.lab_to_srgb(effect_lab(effect, self.rpd.eval(v))))
    }

    /// A B&W effect on a picture that is already sRGB (display values 0..=1, gamma-encoded by
    /// `srgb.pf`'s curve): to Lab, the effect, back. For the plain rendering, which has no
    /// `rpd.pf` step. The same profile as [`Self::pixel_effect`] uses, so the colours agree up
    /// to the gamut clip.
    pub fn srgb_effect(&self, rgb: [f64; 3], effect: &Lut16) -> [f64; 3] {
        self.lab_to_srgb(effect_lab(effect, self.srgb_to_lab(rgb)))
    }

    /// The display grey `g` (0..=1) with the colour the effect profiles give a grey of its
    /// lightness, each at its strength (1 = the profile's own), keeping `g`'s lightness.
    pub fn grey_tinted(&self, g: f64, effects: &[(&Lut16, f64)]) -> [f64; 3] {
        let mut lab = self.srgb_to_lab([g; 3]);
        // Neutral in Lab16 (a and b 0); the display's own white is off it by a rounding.
        const ZERO: f64 = 128.0 * 256.0;
        let grey = [lab[0], ZERO, ZERO];
        for (e, k) in effects {
            let t = effect_lab(e, grey);
            for c in 1..3 {
                lab[c] += k * (t[c] - ZERO);
            }
        }
        self.lab_to_srgb(lab)
    }

    /// Display values 0..=1 to Lab16 (v2 encoding).
    pub(super) fn srgb_to_lab(&self, rgb: [f64; 3]) -> [f64; 3] {
        let t = &self.trc;
        let lin: [f64; 3] = std::array::from_fn(|c| interp_index(t, rgb[c].clamp(0.0, 1.0) * (t.len() - 1) as f64));
        let xyz: [f64; 3] = std::array::from_fn(|r| self.m[r][0] * lin[0] + self.m[r][1] * lin[1] + self.m[r][2] * lin[2]);
        let f = |t: f64| if t > 216.0 / 24389.0 { t.cbrt() } else { (24389.0 / 27.0 * t + 16.0) / 116.0 };
        let (fx, fy, fz) = (f(xyz[0] / 0.9642), f(xyz[1]), f(xyz[2] / 0.8249));
        let lab = [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)];
        [lab[0] / 100.0 * 65280.0, (lab[1] + 128.0) * 256.0, (lab[2] + 128.0) * 256.0]
    }

    fn round8(v: [f64; 3]) -> [u8; 3] {
        v.map(|x| (x * 255.0).round().clamp(0.0, 255.0) as u8)
    }

    /// Lab16 (v2 encoding) to display values 0..=1.
    fn lab_to_srgb(&self, lab: [f64; 3]) -> [f64; 3] {
        let l = lab[0] / 65280.0 * 100.0;
        let a = lab[1] / 256.0 - 128.0;
        let b = lab[2] / 256.0 - 128.0;
        let fy = (l + 16.0) / 116.0;
        let (fx, fz) = (fy + a / 500.0, fy - b / 200.0);
        let finv = |t: f64| if t > 6.0 / 29.0 { t * t * t } else { 3.0 * (6.0f64 / 29.0).powi(2) * (t - 4.0 / 29.0) };
        let xyz = [finv(fx) * 0.9642, finv(fy), finv(fz) * 0.8249];
        std::array::from_fn(|c| {
            let m = self.minv[c];
            let lin = (xyz[0] * m[0] + xyz[1] * m[1] + xyz[2] * m[2]).clamp(0.0, 1.0);
            self.inverse_trc(lin)
        })
    }

    /// The inverse of `srgb.pf`'s colorant matrix applied to linear values, as a tone curve
    /// input: shared with the slide output ([`super::slide`]).
    pub fn display_from_linear(&self, lin: [f64; 3]) -> [f64; 3] {
        lin.map(|y| self.inverse_trc(y.clamp(0.0, 1.0)))
    }

    /// The forward colorant matrix of `srgb.pf` (linear RGB -> XYZ D50).
    pub fn colorant(&self) -> [[f64; 3]; 3] {
        self.m
    }

    /// The inverse colorant matrix (XYZ D50 -> linear sRGB).
    pub fn colorant_inv(&self) -> [[f64; 3]; 3] {
        self.minv
    }

    fn inverse_trc(&self, y: f64) -> f64 {
        let t = &self.trc;
        let last = t.len() - 1;
        if y <= t[0] {
            return 0.0;
        }
        if y >= t[last] {
            return 1.0;
        }
        let j = t.partition_point(|&v| v <= y) - 1;
        (j as f64 + (y - t[j]) / (t[j + 1] - t[j])) / last as f64
    }
}
