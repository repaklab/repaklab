//! Ansel's automatic tone stage for colour negatives: CNA (edge-based histogram specification of
//! the neutral tone scale), DRA (dynamic range squeeze into the paper range through the TTC
//! curves), ToneHelper (spatial CITRAS for any non-flat frame, global AST otherwise, ELMO caps it
//! at AST), ContrastAdjust slope limiting, then CITRAS (local, block-blurred neutral pedestal) or
//! AST (neutral LUT plus chroma scale). Our own code from the rules in `docs/re/ansel.md` §11;
//! parameters from Kodak's cna/dra/contrast data files (bundle or install), AST and CITRAS use
//! their built-in defaults. Arithmetic follows the Python reference (f32 where it keeps f32).

use super::data::{Dpi, Source};
use super::{Image12, Result};

/// One line for kodak.txt.
pub const DESCRIPTION: &str =
    "CNA -> DRA -> ToneHelper mode -> ContrastAdjust slope limits -> CITRAS (or AST), from the 376-px analysis image of the balance-shifted frame";

// ContrastAdjust built-in constants (segment granularity, samples, segment range).
const CS_GRAN: usize = 20;
const CS_SAMPLES: usize = 5;
const CS_LOWER: usize = 51;
const CS_UPPER: usize = 3999;

/// TTC curve: knots and per-segment slopes (f32).
#[derive(Debug, Clone)]
struct Ttc {
    xs: Vec<f32>,
    ys: Vec<f32>,
    sl: Vec<f32>,
}

impl Ttc {
    fn read(src: &Source, rel: &str) -> Result<Ttc> {
        let t = src.text(rel)?;
        let path = std::path::Path::new(rel);
        let (mut xs, mut ys) = (Vec::new(), Vec::new());
        for line in t.lines() {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') || l.starts_with('*') {
                continue;
            }
            let a: Vec<&str> = l.split_whitespace().collect();
            if a.len() >= 2 {
                let p = |s: &str| s.parse::<f64>().map_err(|e| format!("{}: {s}: {e}", path.display()));
                xs.push(p(a[0])? as f32);
                ys.push(p(a[1])? as f32);
            }
        }
        if xs.len() < 2 || xs.len() > 100 {
            return Err(format!("{}: {} points", path.display(), xs.len()));
        }
        let mut sl = vec![0f32; xs.len()];
        for k in 0..xs.len() - 1 {
            sl[k] = (ys[k + 1] - ys[k]) / (xs[k + 1] - xs[k]);
        }
        Ok(Ttc { xs, ys, sl })
    }

    fn eval(&self, f: f32) -> f64 {
        let n = self.xs.len();
        if f < self.xs[0] {
            return self.ys[0] as f64;
        }
        if f > self.xs[n - 1] {
            return self.ys[n - 1] as f64;
        }
        for k in 1..n {
            if self.xs[k - 1] <= f && f <= self.xs[k] {
                return self.ys[k - 1] as f64 + (f as f64 - self.xs[k - 1] as f64) * self.sl[k - 1] as f64;
            }
        }
        self.ys[n - 1] as f64
    }
}

#[derive(Debug, Clone)]
pub struct DraParams {
    max_value: usize,
    low_fixed: i64,
    high_fixed: i64,
    paper_min: i64,
    paper_max: i64,
    bin_factor: usize,
    lum_w: f32,
    edge_w: f32,
    start_min: f32,
    below_min: f32,
    start_max: f32,
    above_max: f32,
    average: bool,
    low: Ttc,
    high: Ttc,
}

/// CNA's settings from `ansel-cna-default-default.dpi`. The `[0]`/`[1]` pairs are the dark and
/// light halves of the tone scale.
#[derive(Debug, Clone)]
struct CnaParams {
    hist_size: usize,
    bucket: usize,
    pivot: usize,
    smoothing_factor: f64,
    lap_sigma: f64,
    threshold_mult: f64,
    min_lap_ratio: f64,
    min_pos_threshold: i64,
    threshold_reduction: f64,
    min_pivot_pct: f64,
    max_pivot_pct: f64,
    coarse_sigma: f64,
    blend: f64,
    mean_sigma: [f64; 2],
    max_contrast_gain: [f64; 2],
    min_gauss_sigma: f64,
    max_gauss_sigma: f64,
    min_slope: f64,
    max_slope: f64,
    tone_sigma: f64,
    elmo_critical_pct: f64,
    elmo_sat_threshold: i64,
    elmo_limits: [i64; 4],
}

impl CnaParams {
    fn read(d: &Dpi) -> Result<CnaParams> {
        if d.int("redShift")? != 0 || d.int("greenShift")? != 0 || d.int("blueShift")? != 0 {
            return Err("cna dpi: only zero channel shifts are implemented".into());
        }
        Ok(CnaParams {
            hist_size: d.int("histSize")? as usize,
            bucket: d.int("bucketSize")? as usize,
            pivot: d.int("pivot")? as usize,
            smoothing_factor: d.num("smoothingSizeFactor")?,
            lap_sigma: d.num("laplacianHistSmoothingSigma")?,
            threshold_mult: d.num("thresholdMultiplier")?,
            min_lap_ratio: d.num("minLapPixelRatio")?,
            min_pos_threshold: d.int("minPosThreshold")?,
            threshold_reduction: d.num("thresholdReductionFactor")?,
            min_pivot_pct: d.num("minPivotPercentile")?,
            max_pivot_pct: d.num("maxPivotPercentile")?,
            coarse_sigma: d.num("coarseHistSmoothingSigma")?,
            blend: d.num("blend")?,
            mean_sigma: [d.num("darkMeanSigma")?, d.num("lightMeanSigma")?],
            max_contrast_gain: [d.num("darkMaxContrastGain")?, d.num("lightMaxContrastGain")?],
            min_gauss_sigma: d.num("minGaussSigma")?,
            max_gauss_sigma: d.num("maxGaussSigma")?,
            min_slope: d.num("minSlope")?,
            max_slope: d.num("maxSlope")?,
            tone_sigma: d.num("toneScaleSmoothingSigma")?,
            elmo_critical_pct: d.num("elmoCriticalPercent")?,
            elmo_sat_threshold: d.int("elmoSatThreshold")?,
            elmo_limits: [
                d.int("elmoRedLimit")?,
                d.int("elmoGreenLimit")?,
                d.int("elmoBlueLimit")?,
                d.int("elmoNeutralLimit")?,
            ],
        })
    }
}

#[derive(Debug, Clone)]
pub struct Params {
    cna: CnaParams,
    pub dra: DraParams,
    cs_fixed: usize,
    cs_lut: usize,
    cs_max: i64,
    upper_min: Vec<f64>,
    upper_max: Vec<f64>,
    lower_min: Vec<f64>,
    lower_max: Vec<f64>,
}

impl Params {
    pub fn load(src: &Source) -> Result<Params> {
        let dp = "dataPathItems";
        let cna = CnaParams::read(&Dpi::read(src, &format!("{dp}/cna/ansel-cna-default-default.dpi"))?)?;
        let dd = format!("{dp}/dra");
        let d = Dpi::read(src, &format!("{dd}/ansel-dra-default-default.dpi"))?;
        let f = |k: &str| -> Result<f32> { Ok(d.num(k)? as f32) };
        let dra = DraParams {
            max_value: d.int("maxValue")? as usize,
            low_fixed: d.int("lowFixedPoint")?,
            high_fixed: d.int("highFixedPoint")?,
            paper_min: d.int("paperMin")?,
            paper_max: d.int("paperMax")?,
            bin_factor: d.int("binFactor")?.max(1) as usize,
            lum_w: f("lumWeighting")?,
            edge_w: f("edgeWeighting")?,
            start_min: f("startingMinCumPoint")?,
            below_min: f("cumPctBelowMin")?,
            start_max: f("startingMaxCumPoint")?,
            above_max: f("cumPctAboveMax")?,
            average: d.str("bDoAverage")?.to_ascii_lowercase().starts_with('t'),
            low: Ttc::read(src, &format!("{dd}/{}", d.str("lowNormalTTC")?))?,
            high: Ttc::read(src, &format!("{dd}/{}", d.str("highNormalTTC")?))?,
        };
        if (dra.max_value + 1) % dra.bin_factor != 0 || dra.max_value != 4095 {
            return Err("dra dpi: maxValue / binFactor not supported".into());
        }
        let c = Dpi::read(src, &format!("{dp}/contrast/contrast-CNEnhanced.dpi"))?;
        let v = |k: &str| -> Result<Vec<f64>> {
            let x = c.nums(k)?;
            if x.len() < 2 { Err(format!("contrast dpi {k}: too few values")) } else { Ok(x) }
        };
        Ok(Params {
            cna,
            dra,
            cs_fixed: c.int("csFixedIndex")? as usize,
            cs_lut: c.int("lutSize")? as usize,
            cs_max: c.int("maxValue")?,
            upper_min: v("aUpperMinSlope")?,
            upper_max: v("aUpperMaxSlope")?,
            lower_min: v("aLowerMinSlope")?,
            lower_max: v("aLowerMaxSlope")?,
        })
    }
}

fn ftol(x: f64) -> i64 {
    x.trunc() as i64
}

/// Gaussian smoothing with replicated ends; weights not renormalised (f32 weights, f32 result).
fn smooth(src: &[f64], sigma: f64, sf: f64) -> Vec<f32> {
    let r = ftol(sigma * sf + 0.5).max(0) as usize;
    let s32 = sigma as f32;
    let s2 = (s32 * s32) as f64;
    let c = (0.3989423241103187f64 as f32 / s32) as f64;
    let w: Vec<f64> = (0..2 * r + 1)
        .map(|k| {
            let j = k as f64 - r as f64;
            ((-0.5 * j * j / s2).exp() * c) as f32 as f64
        })
        .collect();
    let n = src.len();
    let at = |i: isize| src[i.clamp(0, n as isize - 1) as usize];
    (0..n)
        .map(|i| {
            let mut s = 0.0;
            for (k, wk) in w.iter().enumerate() {
                s += wk * at(i as isize + k as isize - r as isize);
            }
            s as f32
        })
        .collect()
}

fn argmax_ge(cum: &[i64], t: i64) -> usize {
    cum.iter().position(|&c| c >= t).unwrap_or(0)
}

fn cumsum(h: &[i64]) -> Vec<i64> {
    let mut a = 0;
    h.iter()
        .map(|&v| {
            a += v;
            a
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn target_hist(h: &[i64], p: usize, blend: f64, msb: f64, max_gain: f64, min_g: f64, max_g: f64, sf: f64) -> (f64, f64, Vec<i64>) {
    let n = h.len();
    let tot = h.iter().sum::<i64>() as f64;
    let m = h.iter().enumerate().map(|(i, &v)| v * i as i64).sum::<i64>() as f64 / tot;
    let s = (h.iter().enumerate().map(|(i, &v)| v * (i * i) as i64).sum::<i64>() as f64 / tot - m * m).sqrt();
    let c = (s * blend).max(min_g).min(max_g);
    let r = ftol(c * sf + 0.5).max(0) as usize;
    let l = n + 2 * r;
    let mut pad = vec![0f64; l];
    for i in 0..n {
        pad[r + i] = h[i] as f64 / tot;
    }
    let hs: Vec<f64> = smooth(&pad, c, sf).iter().map(|&v| v as f64 * tot).collect();
    let cp = h[..=p].iter().sum::<i64>() as f64;
    let mut rem = hs.iter().sum::<f64>() * (cp / tot);
    let mut q = l;
    for (k, v) in hs.iter().enumerate() {
        rem -= v;
        if rem <= 0.0 {
            q = k;
            break;
        }
    }
    let k_ = ((s * s + c * c) / (s * s)).sqrt();
    let out = if s < msb / max_gain { s * max_gain } else { msb };
    let t = s * k_ / out;
    let mut acc = q as f64 - (p + 1) as f64 * t;
    let tgt = (0..n)
        .map(|_| {
            acc += t;
            let idx = ftol(acc + 0.5).clamp(0, l as i64 - 1) as usize;
            ftol(t * hs[idx] + 0.5)
        })
        .collect();
    (s, out, tgt)
}

#[allow(clippy::too_many_arguments)]
fn specify(lut: &mut [f64], a: &[f32], b: &[f32], p: usize, q: usize, min_s: f64, max_s: f64, down: bool) {
    let n = lut.len() as i64;
    lut[p] = p as f64;
    let mut r = a[p] / b[q];
    let mut acc = q as f32;
    let off = q as i64 - p as i64;
    let idx: Vec<usize> = if down { (0..p).rev().collect() } else { (p + 1..lut.len()).collect() };
    for i in idx {
        r = r.max(min_s as f32).min(max_s as f32);
        acc = if down { acc - r } else { acc + r };
        let v = ((acc + 0.5) as f64).trunc() as i64;
        let v = v.clamp(0, n - 1);
        let w = (v - off).clamp(0, n - 1);
        lut[i] = w as f64;
        r = if b[v as usize] == 0.0 { 1.0 } else { a[i] / b[v as usize] };
    }
}

fn expand(lutf: &[f32], size: usize) -> Vec<i64> {
    let n = lutf.len();
    let f = size / n;
    let mut out = vec![0i64; size];
    let mut s = f / 2;
    for k in 0..n - 1 {
        let d = lutf[k + 1] - lutf[k];
        let mut acc = lutf[k] as f64 * f as f64;
        out[s] = ftol(acc + 0.5);
        s += 1;
        for _ in 0..f - 1 {
            acc += d as f64;
            out[s] = ftol(acc + 0.5);
            s += 1;
        }
    }
    let mut i = f as i64 / 2 - 1;
    let mut v = out[(i + 1) as usize] as f64;
    let d = out[(i + 2) as usize] as f64 - v;
    while i >= 0 {
        v -= d;
        if v < 0.0 {
            for o in &mut out[..=i as usize] {
                *o = 0;
            }
            break;
        }
        out[i as usize] = ftol(v + 0.5);
        i -= 1;
    }
    let mut i = size - f.div_ceil(2);
    let mut v = out[i - 1] as f64;
    let d = v - out[i - 2] as f64;
    while i < size {
        if v + d > 4095.0 {
            for o in &mut out[i..] {
                *o = 4095;
            }
            break;
        }
        v += d;
        out[i] = ftol(v + 0.5);
        i += 1;
    }
    out
}

/// CNA result plus what DRA and ToneHelper read.
#[derive(Debug, Clone)]
pub struct Cna {
    pub lut: Vec<i64>,
    pub identity: bool,
    pub threshold: i64,
    pub lum_hist: Vec<i64>,
    pub edge_hist: Vec<i64>,
    pub elmo: bool,
}

/// CNA on the analysis image (interleaved RGB, `w` × `h`).
pub fn cna(small: &[i32], w: usize, h: usize, p: &Params) -> Result<Cna> {
    let d = &p.cna;
    let (hist_size, bucket, mut pivot, sf) = (d.hist_size, d.bucket, d.pivot, d.smoothing_factor);
    let nn: Vec<i64> = small.chunks_exact(3).map(|c| (c[0] as i64 + c[1] as i64 + c[2] as i64 + 1) / 3).collect();
    let (iw, ih) = (w - 2, h - 2);
    let mut lap = Vec::with_capacity(iw * ih);
    let mut nin = Vec::with_capacity(iw * ih);
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let c = nn[y * w + x];
            lap.push(nn[(y - 1) * w + x] + nn[y * w + x - 1] + nn[y * w + x + 1] + nn[(y + 1) * w + x] - 4 * c);
            nin.push(c);
        }
    }
    let lum_hist = {
        let mut hh = vec![0i64; 4096];
        for &v in &nin {
            hh[v.clamp(0, 4095) as usize] += 1;
        }
        hh
    };
    let edge_of = |t: i64| -> Vec<i64> {
        let len = hist_size.max(4096);
        let mut eh = vec![0i64; len];
        for (l, &v) in lap.iter().zip(&nin) {
            if *l > t || *l < -t {
                eh[v.clamp(0, len as i64 - 1) as usize] += 1;
            }
        }
        eh
    };
    let half = (hist_size / 2) as i64;
    let mut lh = vec![0f64; hist_size];
    for &l in &lap {
        if l >= -half && l < hist_size as i64 - half {
            lh[(l + half) as usize] += 1.0;
        }
    }
    let lhs: Vec<f64> = smooth(&lh, d.lap_sigma, sf).iter().map(|&v| v as f64).collect();
    let (mut peak, mut best) = (half as usize + 1, f64::NEG_INFINITY);
    for i in half as usize + 1..hist_size - 2 {
        let d2 = lhs[i + 1] + lhs[i - 1] - 2.0 * lhs[i];
        if d2 > best {
            best = d2;
            peak = i;
        }
    }
    let mut t = ftol((peak as i64 - half) as f64 * d.threshold_mult + 0.5);
    let min_pix = ftol((iw * ih) as f64 * d.min_lap_ratio + 0.5);
    let min_pos = d.min_pos_threshold;
    let red = d.threshold_reduction;
    let identity = |t: i64| Cna {
        lut: (0..hist_size as i64).collect(),
        identity: true,
        threshold: t,
        lum_hist: lum_hist.clone(),
        edge_hist: edge_of(t)[..4096].to_vec(),
        elmo: false,
    };
    let mut eh;
    let mut cnt;
    let mut guard = 0;
    loop {
        eh = edge_of(t);
        eh.truncate(hist_size);
        cnt = eh.iter().sum::<i64>();
        if cnt >= min_pix {
            break;
        }
        let t2 = ftol(t as f64 * red + 0.5) as i16 as i64;
        t = if t2 >= t { t - 1 } else { t2 };
        guard += 1;
        if t < min_pos || guard > 100_000 {
            return Ok(identity(min_pos - 1));
        }
    }
    let mut frac = eh[..=pivot].iter().sum::<i64>() as f64 / cnt as f64;
    let (pmin, pmax) = (d.min_pivot_pct, d.max_pivot_pct);
    if frac < pmin || frac > pmax {
        frac = if frac < pmin { pmin } else { pmax };
        let tg = ftol(cnt as f64 * frac + 0.5);
        pivot = argmax_ge(&cumsum(&eh), tg);
    }
    let n = hist_size / bucket;
    let coarse_f: Vec<f64> = (0..n).map(|i| eh[i * bucket..(i + 1) * bucket].iter().sum::<i64>() as f32 as f64).collect();
    let coarse: Vec<i64> = smooth(&coarse_f, d.coarse_sigma, sf).iter().map(|&v| ftol(v as f64 + 0.5)).collect();
    let p = pivot / bucket;
    let norm = |h: &[i64]| -> Vec<f32> {
        let s = h.iter().sum::<i64>() as f32 as f64;
        h.iter().map(|&v| (v as f64 / s) as f32).collect()
    };
    let a = norm(&coarse);
    let mut lutf = vec![0f64; n];
    let mut light = (0.0, 0.0);
    for (half, down) in [(0, true), (1, false)] {
        let (s_in, s_out, tgt) = target_hist(
            &coarse,
            p,
            d.blend,
            d.mean_sigma[half] / bucket as f64,
            d.max_contrast_gain[half],
            d.min_gauss_sigma,
            d.max_gauss_sigma,
            sf,
        );
        let tg = ftol(tgt.iter().sum::<i64>() as f64 * frac + 0.5);
        let q = argmax_ge(&cumsum(&tgt), tg);
        let b = norm(&tgt);
        specify(&mut lutf, &a, &b, p, q, d.min_slope, d.max_slope, down);
        if !down {
            light = (s_in * bucket as f64, s_out * bucket as f64);
        }
    }
    let lutf = smooth(&lutf, d.tone_sigma, sf);
    let mut lut = expand(&lutf, hist_size);
    let off = pivot as i64 - lut[pivot];
    for v in &mut lut {
        *v = (*v + off).clamp(0, 4095);
    }
    // ELMO: share of saturated dark red/green/blue pixels, only when the light half was
    // compressed.
    let mut elmo = false;
    let crit = d.elmo_critical_pct;
    if light.1 < light.0 && crit < 100.0 {
        let lim = d.elmo_sat_threshold;
        let [rl, gl, bl, nl] = d.elmo_limits;
        let hits = small
            .chunks_exact(3)
            .filter(|c| {
                let (r, g, b) = (c[0] as i64, c[1] as i64, c[2] as i64);
                let n = (r + g + b + 1) / 3;
                let c1 = (2 * g + 2 - r - b) / 4;
                let c2 = (b - r + 1) / 2;
                (r > rl || g > gl || b > bl) && n < nl && c1 * c1 + c2 * c2 > lim * lim
            })
            .count();
        let pct = (hits as f32 * 100.0f32) / (w * h) as f32;
        elmo = pct > crit as f32;
    }
    Ok(Cna { lut, identity: false, threshold: t, lum_hist, edge_hist: edge_of(t)[..4096].to_vec(), elmo })
}

/// Python-style index (negative wraps from the end).
fn pyi(h: &[i64], i: i64) -> i64 {
    h[i.rem_euclid(h.len() as i64) as usize]
}

fn ends(h: &[i64], p: &DraParams) -> (i64, i64) {
    let cum = cumsum(h);
    let n = h.len() as i64;
    let tot = *cum.last().unwrap_or(&0) as f64;
    let pct = 0.01f32 as f64;
    let a = ftol(tot * p.start_min as f64 * pct + 0.5);
    let b = ftol(tot * p.below_min as f64 * pct + 0.5);
    let c = ftol(tot * p.start_max as f64 * pct + 0.5);
    let dd = ftol(tot * p.above_max as f64 * pct + 0.5);
    let mut k = 0i64;
    if cum[0] < a {
        while k < n - 1 && cum[k as usize] < a {
            k += 1;
        }
        while k > 2 && !(pyi(h, k) <= b && pyi(h, k - 1) <= b && pyi(h, k - 2) <= b) {
            k -= 1;
        }
    }
    let mut j = n - 1;
    while j > 0 && cum[j as usize] > c {
        j -= 1;
    }
    while j < n - 3 && !(pyi(h, j) <= dd && pyi(h, j - 1) <= dd && pyi(h, j - 2) <= dd) {
        j += 1;
    }
    (p.bin_factor as i64 * k, p.bin_factor as i64 * j)
}

fn combine(lumv: i64, edgev: i64, limit: i64, wl: f64, we: f64, keep_smaller: bool) -> i64 {
    let (l, e, li) = (lumv as f64, edgev as f64, limit as f64);
    if (lumv - limit) * (edgev - limit) >= 0 {
        return ftol(l * wl + e * we + 0.5);
    }
    let v = if keep_smaller {
        if lumv < edgev { l * wl + li * we } else { e * we + li * wl }
    } else if lumv < edgev {
        e * we + li * wl
    } else {
        l * wl + li * we
    };
    ftol(v + 0.5)
}

/// DRA (normal lighting): returns (composed LUT dra[cna[i]] over 4096 entries, raw DRA LUT,
/// lo, hi).
pub fn dra(cna: &[i64], lum_hist: &[i64], edge_hist: &[i64], p: &DraParams) -> (Vec<i64>, Vec<i64>, i64, i64) {
    let m = p.max_value as i64;
    let size = p.max_value + 1;
    let cna = &cna[..size.min(cna.len())];
    let mut e2 = Vec::new();
    for hist in [lum_hist, edge_hist] {
        let mut tmp = vec![0i64; size];
        for (i, &c) in cna.iter().enumerate() {
            tmp[c.clamp(0, m) as usize] += hist.get(i).copied().unwrap_or(0);
        }
        let hb: Vec<i64> = tmp.chunks(p.bin_factor).map(|c| c.iter().sum()).collect();
        e2.push(ends(&hb, p));
    }
    let ((lo_l, hi_l), (lo_e, hi_e)) = (e2[0], e2[1]);
    let (wl, we) = (p.lum_w as f64, p.edge_w as f64);
    let (lo, hi) = if p.average {
        (combine(lo_l, lo_e, p.paper_min, wl, we, true), combine(hi_l, hi_e, p.paper_max, wl, we, false))
    } else {
        (lo_l.min(lo_e).max(p.paper_min), hi_l.max(hi_e).min(p.paper_max))
    };
    let (lf, hf, pmin, pmax) = (p.low_fixed, p.high_fixed, p.paper_min, p.paper_max);
    let mut out = vec![0i64; size];
    let dh = (hi - hf) as f32;
    let (hp, top) = (hi, if hi <= pmax { hi } else { pmax });
    for i in hf + 1..=m {
        let v = if i < hp {
            let f = ((i - hf) as f64 / dh as f64) as f32;
            ftol((top - hf) as f64 * p.high.eval(f) + hf as f64 + 0.5)
        } else {
            i - hp + top
        };
        out[i as usize] = v.clamp(0, m);
    }
    for i in lf..=hf {
        out[i as usize] = i;
    }
    let base = if lo >= pmin { lo } else { pmin };
    let dl = (lf - lo) as f32;
    for i in (0..lf).rev() {
        let v = if i < lo {
            out[(i + 1) as usize] - 1
        } else {
            let f = ((i - lo) as f64 / dl as f64) as f32;
            ftol((lf - base) as f64 * p.low.eval(f) + base as f64 + 0.5)
        };
        out[i as usize] = v.clamp(0, m);
    }
    let comp = cna.iter().map(|&c| out[c.clamp(0, m) as usize]).collect();
    (comp, out, lo, hi)
}

/// ContrastAdjust slope limiting (index 1 for CITRAS, 0 otherwise).
pub fn constrain_slope(t: &[i64], mode: u8, p: &Params) -> Vec<i64> {
    let l = t.len().min(p.cs_lut);
    let t = &t[..l];
    let k = if mode == 2 { 1 } else { 0 };
    let (umin, umax, lmin, lmax) = (p.upper_min[k], p.upper_max[k], p.lower_min[k], p.lower_max[k]);
    let stride = CS_GRAN / CS_SAMPLES;
    let first = (CS_GRAN - (CS_SAMPLES - 1) * stride) / 2;
    let seg_slope = |s: usize| -> f64 {
        let xs: Vec<usize> = (0..CS_SAMPLES).map(|j| s + first + stride * j).filter(|&x| x < l).collect();
        let n = CS_SAMPLES as f64;
        let (mut sxy, mut sy, mut sx, mut sxx) = (0.0, 0.0, 0.0, 0.0);
        for &x in &xs {
            let (xf, y) = (x as f64, t[x] as f64);
            sxy += xf * y;
            sy += y;
            sx += xf;
            sxx += xf * xf;
        }
        (sxy - sy * sx / n) / (sxx - sx * sx / n)
    };
    let mut flag = vec![0i8; l];
    let mut set = |s: usize, v: i8| {
        for f in flag.iter_mut().take((s + CS_GRAN).min(l)).skip(s) {
            *f = v;
        }
    };
    let fixed = p.cs_fixed;
    let mut s = fixed;
    while s <= CS_UPPER {
        let sl = seg_slope(s);
        if sl < umin {
            set(s, -1);
        } else if sl > umax {
            set(s, 1);
        }
        s += CS_GRAN;
    }
    let mut s = fixed as i64 - CS_GRAN as i64;
    while s >= CS_LOWER as i64 {
        let sl = seg_slope(s as usize);
        if sl < lmin {
            set(s as usize, -1);
        } else if sl > lmax {
            set(s as usize, 1);
        }
        s -= CS_GRAN as i64;
    }
    let mv = p.cs_max;
    let mut out = vec![0i64; l];
    out[fixed] = t[fixed];
    let (mut acc, mut d) = (t[fixed] as f64, 0.0f64);
    for i in fixed + 1..l {
        if flag[i] < 0 {
            acc += umin;
            d = (acc - t[i] as f64) as f32 as f64;
        } else if flag[i] > 0 {
            acc += umax;
            d = (acc - t[i] as f64) as f32 as f64;
        } else {
            acc = t[i] as f64 + d;
        }
        out[i] = ftol(acc + 0.5).clamp(0, mv);
    }
    let (mut acc, mut d) = (t[fixed] as f64, 0.0f64);
    for i in (0..fixed).rev() {
        if flag[i] < 0 {
            acc -= lmin;
            d = (acc - t[i] as f64) as f32 as f64;
        } else if flag[i] > 0 {
            acc -= lmax;
            d = (acc - t[i] as f64) as f32 as f64;
        } else {
            acc = t[i] as f64 + d;
        }
        out[i] = ftol(acc + 0.5).clamp(0, mv);
    }
    out
}

/// AST chroma scale (Q14) from the tone LUT's local slope, AnsAstDPI built-in defaults.
pub fn ast_chroma(t: &[i64]) -> Vec<i64> {
    let (h, mn, mx, sf, nom, lr, hr) = (10usize, -8.0f64, 8.0f64, 500.0f64, 1.0f64, 0.5f64, 0.5f64);
    let l = t.len();
    let mut s1 = vec![0i64; l];
    for i in h..l - h {
        let sl = ((t[i + h] - t[i - h]) as f64 / (2.0 * h as f64)).clamp(mn, mx);
        s1[i] = ftol(sl.abs() * sf + 0.5);
    }
    for i in 0..h {
        s1[i] = s1[h];
    }
    for i in l - h..l {
        s1[i] = s1[l - h - 1];
    }
    let resp: Vec<f32> = (0..l)
        .map(|j| {
            let x = j as f64 / sf;
            (if x < nom { (x - nom) * lr + nom } else { nom * x / ((nom - x) * hr + x) }) as f32
        })
        .collect();
    s1.iter().map(|&v| ftol(resp[(v as usize).min(l - 1)] as f64 * 16384.0 + 0.5)).collect()
}

/// The per-frame tone operation.
#[derive(Debug, Clone)]
pub enum Op {
    /// No tone change (scene attribute "none"; not reached on TLB's path).
    None,
    /// Global: neutral LUT plus chroma scale.
    Ast { t: Vec<i64>, s: Vec<i64> },
    /// Spatial: CITRAS with the tone LUT.
    Citras { t: Vec<i64> },
}

impl Op {
    pub fn name(&self) -> &'static str {
        match self {
            Op::None => "none",
            Op::Ast { .. } => "AST",
            Op::Citras { .. } => "CITRAS",
        }
    }
}

/// Analysis on the balance-shifted analysis image: CNA, DRA, mode, slope limits.
pub fn analyse(p: &Params, small: &[i32], w: usize, h: usize) -> Result<Op> {
    let c = cna(small, w, h, p)?;
    let (comp, ..) = dra(&c.lut, &c.lum_hist, &c.edge_hist, &p.dra);
    let n = small.len() / 3;
    let ns: Vec<f64> = small.chunks_exact(3).map(|x| ((x[0] + x[1] + x[2] + 1) / 3) as f64).collect();
    let mean = ns.iter().sum::<f64>() / n as f64;
    let std = (ns.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / n as f64).sqrt();
    let mut mode = if c.identity { 1 } else if std > 1.0 { 2 } else { 1 };
    if c.elmo && mode > 1 {
        mode = 1;
    }
    let t = constrain_slope(&comp, mode, p);
    Ok(if mode == 2 { Op::Citras { t } } else { Op::Ast { s: ast_chroma(&t), t } })
}

/// Applies the operation in place; result clipped to 0..=4095.
pub fn apply(op: &Op, img: &mut Image12) {
    apply_scaled(op, img, 1);
}

/// [`apply`] on a frame reduced `scale` times from the scan: CITRAS's blur keeps its reach on
/// the picture (its sigma, in blocks, divided by `scale`; Kodak's edge threshold follows sigma,
/// so it keeps its sensitivity too). `scale` 1 is [`apply`].
pub fn apply_scaled(op: &Op, img: &mut Image12, scale: usize) {
    match op {
        Op::None => {}
        Op::Ast { t, s } => {
            for px in img.data.chunks_exact_mut(3) {
                let n = ((px[0] as i64 + px[1] as i64 + px[2] as i64) * 0x5555 + 0x8000) >> 16;
                let (tn, sn) = (t[n as usize], s[n as usize]);
                for v in px.iter_mut() {
                    let o = (tn + ((sn * (*v as i64 - n) + 0x2000) >> 14)) as i16 as i64;
                    *v = o.clamp(0, 4095) as u16;
                }
            }
        }
        Op::Citras { t } => citras(img, t, CITRAS_SIGMA / scale.max(1) as f64),
    }
}

/// CITRAS's blur in 8-pixel blocks at full size.
const CITRAS_SIGMA: f64 = 8.25;

fn reflect(i: i64, n: usize) -> usize {
    let n = n as i64;
    if n == 1 {
        return 0;
    }
    let p = 2 * (n - 1);
    let m = i.rem_euclid(p);
    (if m < n { m } else { p - m }) as usize
}

/// One line of the even-factor integer upsampler.
fn up1d(x: &[i64], f: usize) -> Vec<i64> {
    let n = x.len();
    let (h, f2) = ((f / 2) as i64, 2 * f as i64);
    let mut out = vec![0i64; n * f];
    let mut pos = n * f;
    let mut prev = x[n - 2];
    let mut d2 = (prev - x[n - 1]) * 2;
    let mut acc = x[n - 1] * f2 - d2 * h - d2 / 2 + f as i64;
    let mut put = |acc: i64, pos: &mut usize| {
        *pos -= 1;
        out[*pos] = acc / f2;
    };
    for _ in 0..h + f as i64 {
        acc += d2;
        put(acc, &mut pos);
    }
    for j in (0..n.saturating_sub(2)).rev() {
        let d = x[j] - prev;
        acc += (d2 - 2 * d) / 2;
        d2 = 2 * d;
        for _ in 0..f {
            acc += d2;
            put(acc, &mut pos);
        }
        prev = x[j];
    }
    for _ in 0..h {
        acc += d2;
        put(acc, &mut pos);
    }
    out
}

/// Horizontal then vertical upsampling of a `w` × `h` grid by `f`.
fn upsample(a: &[i64], w: usize, h: usize, f: usize) -> Vec<i64> {
    let wf = w * f;
    let mut t = vec![0i64; h * wf];
    for y in 0..h {
        t[y * wf..(y + 1) * wf].copy_from_slice(&up1d(&a[y * w..(y + 1) * w], f));
    }
    let mut out = vec![0i64; h * f * wf];
    let mut col = vec![0i64; h];
    for x in 0..wf {
        for y in 0..h {
            col[y] = t[y * wf + x];
        }
        for (y, v) in up1d(&col, f).into_iter().enumerate() {
            out[y * wf + x] = v;
        }
    }
    out
}

/// CITRAS with its defaults (8-pixel blocks, minimum avoidance 70) and a blur of `sigma` blocks
/// (Kodak's: [`CITRAS_SIGMA`]).
fn citras(img: &mut Image12, t: &[i64], sigma: f64) {
    const BS: usize = 8;
    const MIN_AV: i64 = 70;
    const MAX_GRAD: i64 = 4095;
    let (w, h) = (img.w, img.h);
    let (wp, hp) = (w.div_ceil(BS) * BS, h.div_ceil(BS) * BS);
    let n: Vec<i64> = img.data.chunks_exact(3).map(|c| (c[0] as i64 + c[1] as i64 + c[2] as i64 + 1) / 3).collect();
    let (wb, hb) = (wp / BS, hp / BS);
    // Block means of the mirror-padded neutral plane.
    let mut qb = vec![0i64; wb * hb];
    for by in 0..hb {
        for bx in 0..wb {
            let mut s = 0i64;
            for y in by * BS..(by + 1) * BS {
                for x in bx * BS..(bx + 1) * BS {
                    s += n[reflect(y as i64, h) * w + reflect(x as i64, w)];
                }
            }
            qb[by * wb + bx] = super::rdiv(s, (BS * BS) as i64);
        }
    }
    // Gaussian blur (normalised kernel, mirror padding), rounded, clipped.
    let kn = (1 - 2 * ftol(-3.0 * sigma)) as usize;
    let r = (kn / 2) as i64;
    let mut k: Vec<f64> = (0..kn).map(|i| {
        let x = i as f64 - r as f64;
        (-(x * x) / (2.0 * sigma * sigma)).exp()
    }).collect();
    let ks: f64 = k.iter().sum();
    for v in &mut k {
        *v /= ks;
    }
    let mut tmp = vec![0f64; wb * hb];
    for y in 0..hb {
        for x in 0..wb {
            let mut s = 0.0;
            for (j, kj) in k.iter().enumerate() {
                s += kj * qb[y * wb + reflect(x as i64 + j as i64 - r, wb)] as f64;
            }
            tmp[y * wb + x] = s;
        }
    }
    let mut qs = vec![0i64; wb * hb];
    for y in 0..hb {
        for x in 0..wb {
            let mut s = 0.0;
            for (j, kj) in k.iter().enumerate() {
                s += kj * tmp[reflect(y as i64 + j as i64 - r, hb) * wb + x];
            }
            qs[y * wb + x] = ((s + 0.5).floor() as i64).clamp(0, 4095);
        }
    }
    // Avoidance per block from the local gradient.
    let high = ftol(8057.2168125 / (sigma * sigma)).clamp(1, MAX_GRAD);
    let low = ftol(high as f64 * 0.1273 - 18.0).max(0);
    let mut tab = vec![MIN_AV; MAX_GRAD as usize + 1];
    for v in tab.iter_mut().take(low as usize + 1) {
        *v = 100;
    }
    // Kodak's own (truncated) value of pi.
    #[allow(clippy::approx_constant)]
    const KODAK_PI: f64 = 3.14159265;
    if low != high {
        for g in low + 1..high {
            tab[g as usize] = ftol(
                (((g - low) as f64 * (KODAK_PI / (high - low) as f64)).cos() + 1.0) * (100 - MIN_AV) as f64 * 0.5
                    + MIN_AV as f64
                    + 0.5,
            );
        }
    }
    let mut ab = vec![MIN_AV; wb * hb];
    for y in 0..hb - 1 {
        for x in 0..wb - 1 {
            let dx = qs[y * wb + x] - qs[y * wb + x + 1];
            let dy = qs[y * wb + x] - qs[(y + 1) * wb + x];
            ab[y * wb + x] = tab[(dx * dx + dy * dy).min(MAX_GRAD) as usize];
        }
    }
    let q = upsample(&qs, wb, hb, BS);
    let a = upsample(&ab, wb, hb, BS);
    let wq = wb * BS;
    for y in 0..h {
        for x in 0..w {
            let nn = n[y * w + x];
            let av = a[y * wq + x].clamp(0, 255);
            let ped = nn - (av * (nn - q[y * wq + x]) + 50) / 100;
            let ped = ped.clamp(0, 4095) as usize;
            let delta = t[ped] - ped as i64;
            for v in &mut img.data[(y * w + x) * 3..(y * w + x) * 3 + 3] {
                *v = (*v as i64 + delta).clamp(0, 4095) as u16;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// tone-decode-3 §7: a scene inside the paper range gives the DRA identity; a scene from 600
    /// to 2600 is squeezed to [1200, 2000] about 1550 with slope-1 tails; the AST chroma scale
    /// is 1.0 (Q14 16384) for an identity tone LUT and 0.75 (12288) for slope 0.5.
    #[test]
    fn dra_and_ast() {
        let ident: Vec<i64> = (0..4096).collect();
        let half: Vec<i64> = (0..4096).map(|v| v / 2).collect();
        assert!(ast_chroma(&ident).iter().all(|&v| v == 16384));
        assert_eq!(ast_chroma(&half)[2000], 12288);
        let p = Params::load(&Source::embedded()).unwrap();
        let mut h = vec![0i64; 4096];
        h[1300..1900].fill(100);
        let (_, raw, ..) = dra(&ident, &h, &h, &p.dra);
        assert_eq!(raw, ident);
        let mut h = vec![0i64; 4096];
        h[600..2600].fill(100);
        let (_, raw, lo, hi) = dra(&ident, &h, &h, &p.dra);
        let lo = lo as usize;
        let hi = hi as usize;
        assert_eq!((raw[lo], raw[1550], raw[hi]), (1200, 1550, 2000));
        assert_eq!((raw[lo - 10], raw[hi + 10]), (1190, 2010));
        assert!(raw.windows(2).all(|w| w[1] >= w[0]));
    }

    /// CITRAS on a half-size frame with the blur scaled comes out as the full-size result
    /// reduced, closer than with Kodak's full-size blur (the view must look like the export).
    #[test]
    fn citras_keeps_its_reach_when_reduced() {
        let (w, h) = (960, 640);
        let px = |x: usize, y: usize| -> u16 {
            let (dx, dy) = (x as f64 - 300.0, y as f64 - 320.0);
            if dx * dx + dy * dy < 150.0 * 150.0 { 700 } else if x < 480 { 1500 } else { 3200 }
        };
        let full = Image12 { w, h, data: (0..w * h).flat_map(|i| [px(i % w, i / w); 3]).collect() };
        let half = |img: &Image12| Image12 {
            w: img.w / 2,
            h: img.h / 2,
            data: (0..img.w / 2 * img.h / 2)
                .flat_map(|i| {
                    let (x, y) = (i % (img.w / 2) * 2, i / (img.w / 2) * 2);
                    std::array::from_fn::<u16, 3, _>(|c| {
                        let s: u32 = [(0, 0), (1, 0), (0, 1), (1, 1)].iter().map(|(a, b)| img.data[((y + b) * img.w + x + a) * 3 + c] as u32).sum();
                        ((s + 2) / 4) as u16
                    })
                })
                .collect(),
        };
        let op = Op::Citras { t: (0..4096).map(|v| v / 2 + 1000).collect() };
        let mut big = Image12 { w, h, data: full.data.clone() };
        apply(&op, &mut big);
        let want = half(&big);
        let diff = |scale: usize| {
            let mut img = half(&full);
            apply_scaled(&op, &mut img, scale);
            img.data.iter().zip(&want.data).map(|(a, b)| (*a as f64 - *b as f64).abs()).sum::<f64>() / img.data.len() as f64
        };
        let (scaled, unscaled) = (diff(2), diff(1));
        assert!(scaled < unscaled * 0.5, "scaled {scaled:.1}, unscaled {unscaled:.1}");
    }
}
