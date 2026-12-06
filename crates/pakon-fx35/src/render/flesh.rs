//! Ansel's flesh step (V1 detector, the CN default: one-dimensional probability tables, no
//! advanced region analysis): finds skin-coloured regions in the balanced 376-px analysis image
//! and moves their centre-weighted neutral part of the way to a fixed aim, as one neutral delta
//! added to all three balance shifts. Rules in our words: `docs/re/ansel.md` §9.

use std::path::Path;

use super::Result;
use super::data::Dpi;

/// 1/1.732 as Kodak stores it.
const K3: f64 = 0.5773672055427251;

#[derive(Debug, Clone)]
pub struct Params {
    pub axial: f64,
    pub clip: f64,
    pub off: [i64; 3],
    pub scale: [f32; 3],
    pub st_only: bool,
    pub front: f64,
    pub back: f64,
    pub pref: f64,
    pub aim: f64,
    pub count_thr: f64,
    pub pct: f64,
    pub exp_limit: f64,
    pub darken_only: bool,
    pub l: Vec<f64>,
    pub s: Vec<f64>,
    pub t: Vec<f64>,
}

fn read_tbl(path: &Path) -> Result<Vec<f64>> {
    let b = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let txt: String = b.iter().map(|&c| c as char).collect();
    let after = |key: &str, s: &str| -> Option<String> { s.split_once(key).map(|(_, r)| r.to_string()) };
    let size: usize = after("size", &txt)
        .and_then(|r| r.split_once('=').map(|(_, v)| v.to_string()))
        .and_then(|v| v.split_whitespace().next().and_then(|w| w.parse().ok()))
        .ok_or_else(|| format!("{}: no size", path.display()))?;
    let vals: Vec<f64> = after("vals", &txt)
        .and_then(|r| r.split_once('=').map(|(_, v)| v.to_string()))
        .ok_or_else(|| format!("{}: no vals", path.display()))?
        .split_whitespace()
        .map(|w| w.parse::<f64>().map_err(|e| format!("{}: {w}: {e}", path.display())))
        .collect::<Result<_>>()?;
    if vals.len() != size || size < 32 {
        return Err(format!("{}: {} values, size {size}", path.display(), vals.len()));
    }
    Ok(vals)
}

impl Params {
    pub fn load(com: &Path) -> Result<Params> {
        let base = com.join("anselinstalldir").join("dataPathItems").join("flesh");
        let d = Dpi::read(&base.join("FleshDPI").join("flesh-srcType-metric-default-default.dpi"))?;
        if d.int("oneDTable")? != 1 || d.int("useAdvanced")? != 0 || d.int("tSpace")? != 1 {
            return Err("flesh dpi: only oneDTable 1, useAdvanced 0, tSpace 1 is implemented".into());
        }
        let cp = base.join("CondProbTables");
        Ok(Params {
            axial: d.num("axialProb")?,
            clip: d.num("clipAmount")?,
            off: [d.int("loff")?, d.int("soff")?, d.int("toff")?],
            scale: [d.num("lscale")? as f32, d.num("sscale")? as f32, d.num("tscale")? as f32],
            st_only: d.int("stOnly")? != 0,
            front: d.num("frontLitBeta")?,
            back: d.num("backLitBeta")?,
            pref: d.num("fleshPrefAdj")?,
            aim: d.num("fleshNeutralAim")?,
            count_thr: d.num("fleshCountThresh")?,
            pct: d.num("percentFleshAdj")?,
            exp_limit: d.num("exposureLimit")?,
            darken_only: d.int("darkenOnly")? != 0,
            l: read_tbl(&cp.join(d.str("lCondProbKey")?))?,
            s: read_tbl(&cp.join(d.str("sCondProbKey")?))?,
            t: read_tbl(&cp.join(d.str("tCondProbKey")?))?,
        })
    }
}

fn index(x: i64, off: i64, scale: f32) -> usize {
    let i = x - off;
    if i < 0 { 0 } else { ((i as f64 / scale as f64).trunc() as i64).min(31) as usize }
}

/// 4-neighbour clean-up: border cleared; a set pixel stays with >= 2 set neighbours, a clear
/// pixel becomes set with fewer than 2 clear neighbours.
pub fn cleanup(m: &[bool], w: usize, h: usize) -> Vec<bool> {
    let mut out = vec![false; w * h];
    for y in 1..h.saturating_sub(1) {
        for x in 1..w - 1 {
            let nb = [m[y * w + x - 1], m[(y - 1) * w + x], m[y * w + x + 1], m[(y + 1) * w + x]]
                .iter()
                .filter(|&&b| b)
                .count();
            out[y * w + x] = if m[y * w + x] { nb >= 2 } else { 4 - nb < 2 };
        }
    }
    out
}

/// Detector diagnostics and the delta.
#[derive(Debug, Clone, Copy, Default)]
pub struct Result_ {
    pub delta: i64,
    pub thr: i64,
    pub count: usize,
    pub frac: f64,
    pub nf: f64,
    pub d: f64,
}

/// Runs the detector on the raw analysis image `small` (interleaved RGB, `w` × `h`) with the
/// balance shifts `shift`; `exposure` is the scene exposure value (0 on TLB's path).
pub fn detect(small: &[i32], w: usize, h: usize, shift: [i64; 3], p: &Params, exposure: f64) -> Result_ {
    let n = w * h;
    let img: Vec<i64> = (0..n * 3).map(|i| (small[i] as i64 + shift[i % 3]).clamp(0, 4095)).collect();
    // Skin belief x255.
    let b: Vec<i64> = (0..n)
        .map(|i| {
            let (r, g, bb) = (img[3 * i], img[3 * i + 1], img[3 * i + 2]);
            let li = index(r + g + bb, p.off[0], p.scale[0]);
            let si = index(r - bb, p.off[1], p.scale[1]);
            let ti = index(2 * g - r - bb, p.off[2], p.scale[2]);
            let mut q = p.t[ti] * p.s[si];
            if !p.st_only {
                q *= p.l[li];
            }
            let q = q as f32;
            let q = if q < 0.001f32 { 0.0 } else { q };
            (q as f64 * 255.0 + 0.5).floor() as i64
        })
        .collect();
    // Sobel |gx| + |gy| >= 400 (edges replicated), cleaned.
    let at = |x: isize, y: isize| b[(y.clamp(0, h as isize - 1) as usize) * w + x.clamp(0, w as isize - 1) as usize];
    let edge: Vec<bool> = (0..n)
        .map(|i| {
            let (x, y) = ((i % w) as isize, (i / w) as isize);
            let gx = (at(x - 1, y - 1) + 2 * at(x - 1, y) + at(x - 1, y + 1)) - (at(x + 1, y - 1) + 2 * at(x + 1, y) + at(x + 1, y + 1));
            let gy = (at(x - 1, y - 1) + 2 * at(x, y - 1) + at(x + 1, y - 1)) - (at(x - 1, y + 1) + 2 * at(x, y + 1) + at(x + 1, y + 1));
            gx.abs() + gy.abs() >= 400
        })
        .collect();
    let edge = cleanup(&edge, w, h);
    // Histogram of belief/4 over edge pixels, 15-bin mean, first valley after a peak.
    let mut hist = [0f64; 64];
    for i in 0..n {
        if edge[i] {
            hist[(b[i] / 4).clamp(0, 63) as usize] += 1.0;
        }
    }
    let mut sm = [0f32; 64];
    for (j, s) in sm.iter_mut().enumerate() {
        let (lo, hi) = (j.saturating_sub(7), (j + 7).min(63));
        *s = (hist[lo..=hi].iter().sum::<f64>() / (hi - lo + 1) as f64) as f32;
    }
    sm[0] = 0.0;
    sm[1] = 0.0;
    let (mut peak, mut tb) = (false, 64i64);
    for i in 2..62 {
        let nb = [sm[i - 2], sm[i - 1], sm[i + 1], sm[i + 2]];
        let gt = nb.iter().filter(|&&v| sm[i] < v).count();
        let eq = nb.iter().filter(|&&v| v == sm[i]).count();
        let lt = nb.iter().filter(|&&v| v < sm[i]).count();
        if eq + lt == 4 && lt > 0 {
            peak = true;
        }
        if peak && eq + gt == 4 && gt > 0 {
            tb = i as i64;
            break;
        }
    }
    let thr = tb * 4;
    let skin = cleanup(&b.iter().map(|&v| v > thr).collect::<Vec<_>>(), w, h);
    // Central crop and Gaussian centre weight.
    let (mut mx, mut my) = (((w as f64 * p.clip) as usize) / 2, ((h as f64 * p.clip) as usize) / 2);
    mx = mx.saturating_sub(1);
    my = my.saturating_sub(1);
    let k = (p.axial.ln() * -8.0).sqrt();
    let (sx, sy) = ((1.0 - p.clip) * w as f64 / k, (1.0 - p.clip) * h as f64 / k);
    let weight = |x: usize, y: usize| -> f64 {
        if y < my || y >= h - my || x < mx || x >= w - mx {
            return 0.0;
        }
        let dx = (x as f64 - (w / 2) as f64) / sx;
        let dy = (y as f64 - (h / 2) as f64) / sy;
        (1000.0 * (-0.5 * (dx * dx + dy * dy)).exp()).trunc()
    };
    let (mut count, mut sw, mut s) = (0usize, 0f64, 0f64);
    // Rows my+1 ..= h-my (the last one repeats row h-1 when it falls outside).
    for y in my + 1..=h - my {
        let yy = y.min(h - 1);
        for x in mx..w - mx {
            if !skin[yy * w + x] {
                continue;
            }
            count += 1;
            let wt = weight(x, y);
            let s3 = (img[3 * (yy * w + x)] + img[3 * (yy * w + x) + 1] + img[3 * (yy * w + x) + 2]) as f64;
            sw += wt;
            s += wt * s3;
        }
    }
    let area = ((w - 2 * mx) * (h - 2 * my)) as f64;
    let nf = if count > 0 && sw > 0.0 { s * K3 / sw } else { p.aim };
    let err = nf - p.aim;
    let d = -(err * if err < 0.0 { p.back } else { p.front });
    let frac = count as f64 / area;
    let mut delta = 0;
    if !(frac < p.count_thr || exposure < p.exp_limit) {
        delta = ((d * p.pct * K3).trunc() - p.pref).trunc() as i64;
    }
    if p.darken_only && d > 0.0 {
        delta = 0;
    }
    Result_ { delta, thr, count, frac, nf, d }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Clean-up removes an isolated pixel and keeps the inside of a blob.
    #[test]
    fn cleanup_blob() {
        let (w, h) = (8, 8);
        let mut m = vec![false; w * h];
        m[w + 6] = true; // isolated
        for y in 3..7 {
            for x in 1..5 {
                m[y * w + x] = true;
            }
        }
        let c = cleanup(&m, w, h);
        assert!(!c[w + 6]);
        assert!(c[4 * w + 2] && c[5 * w + 3]);
    }
}
