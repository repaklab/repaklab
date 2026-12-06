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

use std::path::Path;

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

/// The rendering chain rpd.pf → srgb.pf.
#[derive(Debug, Clone)]
pub struct Chain {
    pub rpd: Lut16,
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
    pub fn load(com: &Path) -> Result<Chain> {
        let cc = com.join("Config").join("ColorCorrection");
        let read = |n: &str| std::fs::read(cc.join(n)).map_err(|e| format!("{}: {e}", cc.join(n).display()));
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
        Ok(Chain { rpd, minv: inv3(m)?, trc })
    }

    /// One pixel: 12-bit balanced densities → 8-bit sRGB.
    pub fn pixel(&self, v: [u16; 3]) -> [u8; 3] {
        let lab = self.rpd.eval(v);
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
            let v = self.inverse_trc(lin);
            (v * 255.0).round().clamp(0.0, 255.0) as u8
        })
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
