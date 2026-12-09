//! Infrared dust and scratch cleaning (ours, in the spirit of Digital ICE; not Kodak's code
//! and not derived from it). Offline: reads a Base 4 + IR scan directory, never changes
//! `strip.raw` or `strip-ir.raw`; cleaning produces new images only.
//!
//! Colour dyes are almost transparent to infrared, dust, hair and scratches are not, so the IR
//! plane of a scan is a map of the defects (docs/design/ir-clean.md has the measurements):
//! 1. [`IrTables`] / [`IrFile::corrected`]: the IR plane corrected with its own dark / bright
//!    tables exactly like the visible channels (`session::scan::correct`: open gate = 64000).
//! 2. Registration: IR strip line j belongs to the registered line j (R strip line j; measured
//!    on work/captures/b4ir-1, [`IR_LINE_OFFSET`]).
//! 3. [`ratio`]: each IR sample over its local film base, a box mean that leaves out defect
//!    pixels. The dyes' own crosstalk into IR is ≤ 0.015 density and smooth with the picture,
//!    so this ratio absorbs it; no explicit crosstalk removal.
//! 4. [`mask`]: seeds below [`Params::seed`], grown through 8-connected neighbours below
//!    [`Params::grow`], then dilated by [`Params::dilate`] (registration and blur halo).
//! 5. [`inpaint`]: each masked pixel from clean pixels along four directions (edge-aware
//!    weights: short, colour-consistent spans win), then an onion-peel fill for what is left.
//!    Deterministic: sources are only pixels outside the mask.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::roll::{RollError, StripFile, x14};
use crate::session::scan::{Tables, correct};

/// The IR plane of every stored line, 1000 u16 LE per line (as received).
pub const IR_FILE: &str = "strip-ir.raw";
pub const DARK_IR_FILE: &str = "dark_ir.u16";
pub const BRIGHT_IR_FILE: &str = "bright_ir.u32";
/// IR strip line of registered line j is `j + IR_LINE_OFFSET` [V work/captures/b4ir-1: the IR
/// defects line up with R strip line j (d = 0 best, d = −1 nearly equal), G j + 4, B j + 8].
pub const IR_LINE_OFFSET: usize = 0;

fn io(what: String, source: std::io::Error) -> RollError {
    RollError::Io { what, source }
}

/// Dark / bright tables of the IR plane (same formats as the visible ones).
#[derive(Debug, Clone)]
pub struct IrTables {
    pub dark: Vec<u16>,
    pub bright: Vec<u32>,
}

impl IrTables {
    /// `dark_ir.u16` and `bright_ir.u32` of a scan directory; `px` entries each.
    pub fn load(dir: &Path, px: usize) -> Result<IrTables, RollError> {
        let read = |n: &str| std::fs::read(dir.join(n)).map_err(|e| io(format!("reading {}", dir.join(n).display()), e));
        let dark: Vec<u16> = read(DARK_IR_FILE)?.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
        let bright: Vec<u32> = read(BRIGHT_IR_FILE)?
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        if dark.len() != px || bright.len() != px {
            return Err(RollError::Bad(format!("{}: IR tables are not {px} entries each", dir.display())));
        }
        Ok(IrTables { dark, bright })
    }
}

/// `strip-ir.raw` of a scan directory.
pub struct IrFile {
    f: File,
    pub lines: usize,
    pub px: usize,
}

impl IrFile {
    pub fn open(dir: &Path, px: usize) -> Result<IrFile, RollError> {
        let p = dir.join(IR_FILE);
        let f = File::open(&p).map_err(|e| io(format!("opening {} (a Base 4 + IR scan writes it)", p.display()), e))?;
        let len = f.metadata().map_err(|e| io(format!("reading {}", p.display()), e))?.len();
        Ok(IrFile {
            f,
            lines: (len / (px * 2) as u64) as usize,
            px,
        })
    }

    /// IR strip lines `[first, first + count)` corrected with `t` (16 bits, open gate 64000).
    pub fn corrected(&self, t: &IrTables, first: usize, count: usize) -> Result<Vec<u16>, RollError> {
        let mut b = vec![0u8; count * self.px * 2];
        let mut f = &self.f;
        f.seek(SeekFrom::Start((first * self.px * 2) as u64))
            .and_then(|_| f.read_exact(&mut b))
            .map_err(|e| io(format!("reading {IR_FILE}"), e))?;
        Ok(b.chunks_exact(2)
            .enumerate()
            .map(|(i, x)| {
                let p = i % self.px;
                correct(u16::from_le_bytes([x[0], x[1]]), t.dark[p], t.bright[p])
            })
            .collect())
    }
}

/// Mask and fill settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Params {
    /// Half-size of the local-base window (lines and pixels).
    pub radius: usize,
    /// A pixel whose IR ratio is below this starts a defect (clean sd ≈ 0.0055 on b4ir-1,
    /// so ≈ 11 sd).
    pub seed: f32,
    /// A defect grows through connected pixels below this.
    pub grow: f32,
    /// Square dilation of the mask (pixels).
    pub dilate: usize,
    /// Farthest a directional fill looks for clean pixels.
    pub reach: usize,
}

impl Default for Params {
    fn default() -> Params {
        Params {
            radius: 16,
            seed: 0.94,
            grow: 0.975,
            dilate: 2,
            reach: 32,
        }
    }
}

/// Summed-area table of `h` × `w` values.
struct Integral {
    w: usize,
    h: usize,
    s: Vec<f64>,
}

impl Integral {
    fn new(h: usize, w: usize, v: impl Fn(usize) -> f64) -> Integral {
        let mut s = vec![0f64; (h + 1) * (w + 1)];
        for y in 0..h {
            let mut row = 0f64;
            for x in 0..w {
                row += v(y * w + x);
                s[(y + 1) * (w + 1) + x + 1] = s[y * (w + 1) + x + 1] + row;
            }
        }
        Integral { w, h, s }
    }

    /// Sum and cell count of the window of half-size `r` around (y, x), clipped to the image.
    fn window(&self, y: usize, x: usize, r: usize) -> (f64, f64) {
        let (y0, y1) = (y.saturating_sub(r), (y + r + 1).min(self.h));
        let (x0, x1) = (x.saturating_sub(r), (x + r + 1).min(self.w));
        let w1 = self.w + 1;
        let s = self.s[y1 * w1 + x1] - self.s[y0 * w1 + x1] - self.s[y1 * w1 + x0] + self.s[y0 * w1 + x0];
        (s, ((y1 - y0) * (x1 - x0)) as f64)
    }
}

/// Square dilation of a mask by `r`.
fn dilate(m: &[bool], h: usize, w: usize, r: usize) -> Vec<bool> {
    if r == 0 {
        return m.to_vec();
    }
    let im = Integral::new(h, w, |i| f64::from(u8::from(m[i])));
    (0..h * w).map(|i| im.window(i / w, i % w, r).0 > 0.0).collect()
}

/// Each sample of an `h` × `w` corrected IR plane over its local film base: the mean of the
/// window of half-size `radius`, first over all samples, then again without the samples below
/// 0.95 of that first mean (and their 2-pixel neighbourhood); where too few remain, the first.
pub fn ratio(ir: &[u16], h: usize, w: usize, radius: usize) -> Vec<f32> {
    let v = |i: usize| ir[i] as f64;
    let all = Integral::new(h, w, v);
    let b1: Vec<f64> = (0..h * w)
        .map(|i| {
            let (s, n) = all.window(i / w, i % w, radius);
            s / n
        })
        .collect();
    let low: Vec<bool> = (0..h * w).map(|i| v(i) < 0.95 * b1[i]).collect();
    let keep: Vec<bool> = dilate(&low, h, w, 2).into_iter().map(|d| !d).collect();
    let ks = Integral::new(h, w, |i| if keep[i] { v(i) } else { 0.0 });
    let kn = Integral::new(h, w, |i| f64::from(u8::from(keep[i])));
    (0..h * w)
        .map(|i| {
            let (y, x) = (i / w, i % w);
            let n = kn.window(y, x, radius).0;
            let b = if n >= 8.0 { ks.window(y, x, radius).0 / n } else { b1[i] };
            if b > 0.0 { (v(i) / b) as f32 } else { 1.0 }
        })
        .collect()
}

/// The defect mask of an `h` × `w` ratio plane (see [`Params`]).
pub fn mask(ratio: &[f32], h: usize, w: usize, p: &Params) -> Vec<bool> {
    let mut m = vec![false; h * w];
    let mut stack: Vec<usize> = (0..h * w).filter(|&i| ratio[i] < p.seed).collect();
    for &i in &stack {
        m[i] = true;
    }
    while let Some(i) = stack.pop() {
        let (y, x) = ((i / w) as isize, (i % w) as isize);
        for dy in -1..=1isize {
            for dx in -1..=1isize {
                let (ny, nx) = (y + dy, x + dx);
                if ny < 0 || nx < 0 || ny >= h as isize || nx >= w as isize {
                    continue;
                }
                let j = ny as usize * w + nx as usize;
                if !m[j] && ratio[j] < p.grow {
                    m[j] = true;
                    stack.push(j);
                }
            }
        }
    }
    dilate(&m, h, w, p.dilate)
}

/// Colour difference (sum over channels, in the image's counts) at which a direction's weight
/// halves (squared weights: quarters); 256 of 14-bit corrected counts.
pub const DIFF_SCALE: f64 = 256.0;

/// Fills the masked pixels of an `h` × `w` × 3 interleaved image in place. Returns the number of
/// masked pixels left unfilled (only when no pixel at all is clean).
///
/// Pass 1, per masked pixel and each of four directions (along, across, both diagonals): the
/// nearest clean pixel on both sides within `reach`; the span's linear interpolation, weighted
/// 1 / ((d1 + d2) (1 + diff / [`DIFF_SCALE`]))², so a short span whose two ends agree (along
/// an edge, across a thin scratch) dominates. Pass 2, for pixels no direction reached: repeated
/// rounds giving each one with filled or clean 8-neighbours their mean.
pub fn inpaint(img: &mut [u16], h: usize, w: usize, m: &[bool], reach: usize) -> usize {
    const DIRS: [(isize, isize); 4] = [(0, 1), (1, 0), (1, 1), (1, -1)];
    let src = img.to_vec();
    let at = |y: isize, x: isize| -> Option<usize> {
        (y >= 0 && x >= 0 && y < h as isize && x < w as isize).then(|| y as usize * w + x as usize)
    };
    let find = |y: usize, x: usize, dy: isize, dx: isize| -> Option<(usize, f64)> {
        (1..=reach as isize).find_map(|k| {
            let j = at(y as isize + k * dy, x as isize + k * dx)?;
            (!m[j]).then_some((j, k as f64))
        })
    };
    let mut todo = Vec::new();
    let mut done: Vec<bool> = m.iter().map(|&x| !x).collect();
    for i in (0..h * w).filter(|&i| m[i]) {
        let (y, x) = (i / w, i % w);
        let (mut acc, mut ws) = ([0f64; 3], 0f64);
        for (dy, dx) in DIRS {
            let (Some((a, d1)), Some((b, d2))) = (find(y, x, dy, dx), find(y, x, -dy, -dx)) else {
                continue;
            };
            let diff: f64 = (0..3).map(|c| (src[a * 3 + c] as f64 - src[b * 3 + c] as f64).abs()).sum();
            let wt = 1.0 / ((d1 + d2) * (1.0 + diff / DIFF_SCALE)).powi(2);
            for (c, s) in acc.iter_mut().enumerate() {
                *s += wt * (src[a * 3 + c] as f64 * d2 + src[b * 3 + c] as f64 * d1) / (d1 + d2);
            }
            ws += wt;
        }
        if ws > 0.0 {
            for c in 0..3 {
                img[i * 3 + c] = (acc[c] / ws).round() as u16;
            }
            done[i] = true;
        } else {
            todo.push(i);
        }
    }
    for _ in 0..h + w {
        if todo.is_empty() {
            break;
        }
        let mut fills = Vec::new();
        for &i in &todo {
            let (y, x) = ((i / w) as isize, (i % w) as isize);
            let (mut s, mut n) = ([0u64; 3], 0u64);
            for dy in -1..=1 {
                for dx in -1..=1 {
                    if let Some(j) = at(y + dy, x + dx).filter(|&j| done[j]) {
                        for c in 0..3 {
                            s[c] += img[j * 3 + c] as u64;
                        }
                        n += 1;
                    }
                }
            }
            if n > 0 {
                fills.push((i, s.map(|v| ((v + n / 2) / n) as u16)));
            }
        }
        if fills.is_empty() {
            break;
        }
        for (i, v) in &fills {
            img[i * 3..i * 3 + 3].copy_from_slice(v);
            done[*i] = true;
        }
        todo.retain(|&i| !done[i]);
    }
    todo.len()
}

/// The IR defect planes of registered lines `[first, last]`: ratio and mask, line-major
/// (`(j − first) × px + p`), computed with `radius` lines of context either side.
pub struct Defects {
    pub first: usize,
    pub lines: usize,
    pub px: usize,
    /// Corrected IR (16 bits, open gate 64000).
    pub ir: Vec<u16>,
    pub ratio: Vec<f32>,
    pub mask: Vec<bool>,
}

impl Defects {
    pub fn masked(&self) -> usize {
        self.mask.iter().filter(|&&m| m).count()
    }
}

/// [`Defects`] of registered lines `[first, last]` (IR strip lines + [`IR_LINE_OFFSET`]).
pub fn defects(irf: &IrFile, t: &IrTables, first: usize, last: usize, p: &Params) -> Result<Defects, RollError> {
    let max = irf.lines.saturating_sub(1 + IR_LINE_OFFSET);
    if first > last || last > max {
        return Err(RollError::Bad(format!("IR lines {first}..{last}: the IR plane has {} lines", irf.lines)));
    }
    let margin = p.radius + p.dilate + 2;
    let (e0, e1) = (first.saturating_sub(margin), (last + margin).min(max));
    let h = e1 - e0 + 1;
    let px = irf.px;
    let ir = irf.corrected(t, e0 + IR_LINE_OFFSET, h)?;
    let r = ratio(&ir, h, px, p.radius);
    let m = mask(&r, h, px, p);
    let (a, b) = ((first - e0) * px, (last - e0 + 1) * px);
    Ok(Defects {
        first,
        lines: last - first + 1,
        px,
        ir: ir[a..b].to_vec(),
        ratio: r[a..b].to_vec(),
        mask: m[a..b].to_vec(),
    })
}

/// Registered lines `[first, last]` of 14-bit corrected visible pixels (`colour::correct14`),
/// line-major `[(j − first) × px + p] × 3`, cleaned under the IR mask; with the defects.
pub struct Cleaned {
    pub x14: Vec<u16>,
    pub defects: Defects,
    /// Masked pixels no fill reached (0 unless the whole region is masked).
    pub unfilled: usize,
}

/// Cleans registered lines `[first, last]` of a scan: [`defects`], then [`inpaint`] on the
/// 14-bit corrected visible pixels with `reach` lines of clean context either side.
pub fn clean(strip: &StripFile, irf: &IrFile, t: &Tables, it: &IrTables, first: usize, last: usize, p: &Params) -> Result<Cleaned, RollError> {
    let reg_max = strip.lines.saturating_sub(1 + 2 * strip.stagger);
    let max = reg_max.min(irf.lines.saturating_sub(1 + IR_LINE_OFFSET));
    if first > last || last > max {
        return Err(RollError::Bad(format!("lines {first}..{last}: only {} registered lines with IR", max + 1)));
    }
    let (e0, e1) = (first.saturating_sub(p.reach), (last + p.reach).min(max));
    let d = defects(irf, it, e0, e1, p)?;
    let px = strip.px;
    let h = e1 - e0 + 1;
    let mut img = vec![0u16; h * px * 3];
    strip.registered(e0, e1, |j, raw| {
        let o = (j - e0) * px * 3;
        for q in 0..px {
            img[o + q * 3..o + q * 3 + 3].copy_from_slice(&x14(t, raw, q));
        }
    })?;
    let unfilled = inpaint(&mut img, h, px, &d.mask, p.reach);
    let (a, b) = ((first - e0) * px, (last - e0 + 1) * px);
    Ok(Cleaned {
        x14: img[a * 3..b * 3].to_vec(),
        unfilled,
        defects: Defects {
            first,
            lines: last - first + 1,
            px,
            ir: d.ir[a..b].to_vec(),
            ratio: d.ratio[a..b].to_vec(),
            mask: d.mask[a..b].to_vec(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A made-up 48 × 48 frame: left half one colour, right half another (a vertical edge),
    /// a thin scratch across the edge and a dust blob, both dark in IR and in the visible. The
    /// mask finds both and nothing far from them; the fill restores the colours on each side of
    /// the edge.
    #[test]
    fn synthetic_mask_and_fill() {
        let (h, w) = (48, 48);
        let truth = |_y: usize, x: usize| -> [u16; 3] { if x < 24 { [3000, 6000, 9000] } else { [12000, 8000, 2000] } };
        let defect = |y: usize, x: usize| -> f32 {
            if y == 20 && (8..40).contains(&x) {
                0.6 // scratch along the lines
            } else if (30..33).contains(&y) && (10..13).contains(&x) {
                0.3 // dust
            } else {
                1.0
            }
        };
        // IR: flat base with a little deterministic texture.
        let ir: Vec<u16> = (0..h * w)
            .map(|i| ((58000.0 + ((i * 37) % 11) as f32 * 20.0) * defect(i / w, i % w)) as u16)
            .collect();
        let mut img = vec![0u16; h * w * 3];
        for i in 0..h * w {
            let t = truth(i / w, i % w);
            for c in 0..3 {
                img[i * 3 + c] = (t[c] as f32 * defect(i / w, i % w)) as u16;
            }
        }
        let p = Params { radius: 8, ..Params::default() };
        let r = ratio(&ir, h, w, p.radius);
        let m = mask(&r, h, w, &p);
        for (i, &mi) in m.iter().enumerate() {
            if defect(i / w, i % w) < 1.0 {
                assert!(mi, "defect at {} {} not masked", i / w, i % w);
            }
        }
        // Nothing masked farther than the dilation from a defect.
        let near = |y: usize, x: usize| {
            (y.saturating_sub(3)..(y + 4).min(h)).any(|yy| (x.saturating_sub(3)..(x + 4).min(w)).any(|xx| defect(yy, xx) < 1.0))
        };
        assert!((0..h * w).all(|i| !m[i] || near(i / w, i % w)));
        assert_eq!(inpaint(&mut img, h, w, &m, p.reach), 0);
        for i in (0..h * w).filter(|&i| m[i]) {
            let t = truth(i / w, i % w);
            for c in 0..3 {
                let e = (img[i * 3 + c] as i32 - t[c] as i32).abs();
                assert!(e <= 40, "pixel {} {} channel {c}: {} vs {}", i / w, i % w, img[i * 3 + c], t[c]);
            }
        }
    }

    /// The real Base 4 + IR capture (skipped when absent): the corrected IR sits near the film
    /// base level, the mask takes a small share of the frame, and the masked pixels' visible
    /// values move up towards their surroundings (dust darkens the light reaching the sensor).
    #[test]
    fn capture_b4ir_1() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../work/captures/b4ir-1");
        if !dir.join(IR_FILE).exists() {
            eprintln!("skipped: {} absent", dir.display());
            return;
        }
        let px = 1000;
        let strip = StripFile::open(&dir, px, 4).unwrap();
        let irf = IrFile::open(&dir, px).unwrap();
        let it = IrTables::load(&dir, px).unwrap();
        let (t, _) = crate::roll::load_tables(&dir, None, px).unwrap().unwrap();
        let p = Params::default();
        let c = clean(&strip, &irf, &t, &it, 2000, 2299, &p).unwrap();
        let d = &c.defects;
        let mut s: Vec<u16> = d.ir.clone();
        s.sort_unstable();
        let med = s[s.len() / 2];
        assert!((55000..61000).contains(&med), "corrected IR median {med}");
        let share = d.masked() as f64 / d.mask.len() as f64;
        assert!((0.001..0.05).contains(&share), "masked share {share}");
        assert_eq!(c.unfilled, 0);
        let mut before = 0u64;
        let mut after = 0u64;
        strip
            .registered(2000, 2299, |j, raw| {
                for q in 0..px {
                    let i = (j - 2000) * px + q;
                    if d.mask[i] {
                        before += x14(&t, raw, q)[1] as u64;
                        after += c.x14[i * 3 + 1] as u64;
                    }
                }
            })
            .unwrap();
        assert!(after > before, "masked G sum before {before} after {after}");
    }
}
