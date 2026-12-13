//! Even light across the line (ours, docs/design/frame-geometry.md §3): after the scan's own
//! dark/bright correction (measured on the open gate) the clear film base between frames still
//! falls off towards both ends of the line, by 3-6 % over the outer quarter on each side on our
//! unit. This module measures that profile on the scan's own film base and turns it into
//! per-pixel gains for the plain rendering only: `strip.raw`, the framing statistic and TLB's
//! 12-bit output (the Kodak-style rendering's input, which must stay Kodak's) are untouched.
//! It is not Kodak's lens falloff (render/falloff.rs): that one is radial and adds density for a
//! camera lens; this bowl is across the line only and is already in TLB's output
//! (docs/design/frame-geometry.md §3). Colour negative film only (its film base is the clearest
//! part of the strip; a slide's unexposed film is black).

use crate::roll::{RollError, StripFile};
use crate::session::scan::{Tables, correct};

/// Registered lines sampled at most (evenly over the strip).
pub const SAMPLE_LINES: usize = 2000;
/// Bands across the line for the film-base test.
const BANDS: usize = 20;
/// A sampled line is film base when every band is at least this fraction of the band's 99th
/// percentile over the sampled lines.
const BASE_FRACTION: f64 = 0.9;
/// The film base (99th percentile of a band) must be at least this many times the band's
/// median line (our rolls: about 1.5).
const BASE_CONTRAST: f64 = 1.2;
/// Fewer film-base lines than this: no correction.
pub const MIN_BASE_LINES: usize = 40;
/// Gains outside 1 / `MAX_GAIN` .. `MAX_GAIN` mean the profile is not a falloff: no correction.
pub const MAX_GAIN: f32 = 1.15;

/// The measured falloff and the gains that undo it.
#[derive(Debug, Clone)]
pub struct Flat {
    /// Gain per channel (R, G, B) and pixel, 1.0 in the middle of the line.
    pub gain: [Vec<f32>; 3],
    /// Film-base lines it was measured on (of the sampled lines).
    pub lines: usize,
}

impl Flat {
    /// The 14-bit corrected values `v` of scan pixel `p` with the gains applied (clamped to
    /// [`crate::colour::X_MAX`]). For the plain rendering only: TLB's 12-bit output, which the
    /// Kodak-style rendering starts from, stays as the scan's correction makes it.
    pub fn x14(&self, p: usize, v: [u16; 3]) -> [u16; 3] {
        std::array::from_fn(|c| {
            let g = self.gain[c].get(p).copied().unwrap_or(1.0);
            (v[c] as f32 * g).round().min(crate::colour::X_MAX as f32) as u16
        })
    }

    /// Relative film-base level (1 / gain) averaged over the first and last `n` pixels, per
    /// channel: the falloff the correction removes.
    pub fn edges(&self, n: usize) -> [[f32; 2]; 3] {
        std::array::from_fn(|c| {
            let g = &self.gain[c];
            let n = n.clamp(1, g.len());
            let m = |s: &[f32]| s.iter().map(|v| 1.0 / v).sum::<f32>() / s.len() as f32;
            [m(&g[..n]), m(&g[g.len() - n..])]
        })
    }
}

/// Measures the film-base profile from `lines`: registered, corrected 16-bit lines (R, G, B per
/// pixel). `None` without enough clear film base or with an implausible profile.
pub fn from_lines(lines: &[Vec<u16>], px: usize) -> Option<Flat> {
    if px < BANDS * 2 || lines.is_empty() {
        return None;
    }
    let bw = px / BANDS;
    let band = |l: &[u16], b: usize| -> f64 {
        l[b * bw * 3..(b + 1) * bw * 3].iter().map(|&v| v as f64).sum::<f64>() / (bw * 3) as f64
    };
    let means: Vec<[f64; BANDS]> = lines.iter().map(|l| std::array::from_fn(|b| band(l, b))).collect();
    let refs: [f64; BANDS] = std::array::from_fn(|b| {
        let mut v: Vec<f64> = means.iter().map(|m| m[b]).collect();
        v.sort_by(f64::total_cmp);
        v[(v.len() - 1) * 99 / 100]
    });
    // The clearest lines must stand out from the strip's typical line (film base between
    // pictures); a strip without visible base gives no correction.
    let typical: [f64; BANDS] = std::array::from_fn(|b| {
        let mut v: Vec<f64> = means.iter().map(|m| m[b]).collect();
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    });
    if (0..BANDS).any(|b| refs[b] < BASE_CONTRAST * typical[b]) {
        return None;
    }
    let base: Vec<&Vec<u16>> = lines
        .iter()
        .zip(&means)
        .filter(|(_, m)| (0..BANDS).all(|b| m[b] >= BASE_FRACTION * refs[b] && refs[b] > 0.0))
        .map(|(l, _)| l)
        .collect();
    if base.len() < MIN_BASE_LINES {
        return None;
    }
    // Per pixel and channel: the median over the film-base lines (dust and scratches drop out),
    // then a box average over 1/40 of the line (the falloff is smooth), normalised to the
    // median of the middle half.
    let win = (px / 40).max(1);
    let mut gain: [Vec<f32>; 3] = Default::default();
    let mut col = Vec::with_capacity(base.len());
    for (c, g) in gain.iter_mut().enumerate() {
        let med: Vec<f64> = (0..px)
            .map(|p| {
                col.clear();
                col.extend(base.iter().map(|l| l[p * 3 + c]));
                col.sort_unstable();
                col[col.len() / 2] as f64
            })
            .collect();
        let mut pre = vec![0f64; px + 1];
        for p in 0..px {
            pre[p + 1] = pre[p] + med[p];
        }
        let smooth: Vec<f64> = (0..px)
            .map(|p| {
                let (a, b) = (p.saturating_sub(win / 2), (p + win / 2 + 1).min(px));
                (pre[b] - pre[a]) / (b - a) as f64
            })
            .collect();
        let mut mid: Vec<f64> = smooth[px / 4..3 * px / 4].to_vec();
        mid.sort_by(f64::total_cmp);
        let centre = mid[mid.len() / 2];
        if centre <= 0.0 {
            return None;
        }
        *g = smooth.iter().map(|&v| (centre / v.max(1.0)) as f32).collect();
        if g.iter().any(|&v| !(1.0 / MAX_GAIN..=MAX_GAIN).contains(&v)) {
            return None;
        }
    }
    Some(Flat { gain, lines: base.len() })
}

/// Samples up to [`SAMPLE_LINES`] registered lines of `strip` (evenly), corrects them with `t`
/// and measures the film-base profile ([`from_lines`]).
pub fn estimate(strip: &StripFile, t: &Tables, reg_lines: usize) -> Result<Option<Flat>, RollError> {
    let px = strip.px;
    if reg_lines == 0 || t.pixels() != px {
        return Ok(None);
    }
    let step = reg_lines.div_ceil(SAMPLE_LINES).max(1);
    let mut lines = Vec::with_capacity(reg_lines / step + 1);
    strip.registered_step(0, reg_lines - 1, step, |_, raw| {
        let mut l = vec![0u16; px * 3];
        for p in 0..px {
            for c in 0..3 {
                l[p * 3 + c] = correct(raw[p * 3 + c], t.dark[c][p], t.bright[c][p]);
            }
        }
        lines.push(l);
    })?;
    Ok(from_lines(&lines, px))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Film-base lines with a falloff of 6 % at the ends, picture lines in between, a dust spot:
    /// the gains undo the falloff and ignore the picture lines and the dust.
    #[test]
    fn measures_and_undoes_a_falloff() {
        let px = 400;
        let level = |p: usize| {
            let x = (p as f64 + 0.5) / px as f64 * 2.0 - 1.0;
            30_000.0 * (1.0 - 0.06 * x.powi(4))
        };
        let mut lines = Vec::new();
        for k in 0..300 {
            let l: Vec<u16> = (0..px * 3)
                .map(|i| {
                    let p = i / 3;
                    if k % 3 != 0 {
                        (12_000 + (p * 37 + k * 11) % 5000) as u16 // picture
                    } else if k == 30 && p == 100 {
                        1_000 // dust on one base line
                    } else {
                        level(p) as u16
                    }
                })
                .collect();
            lines.push(l);
        }
        let f = from_lines(&lines, px).expect("profile");
        assert_eq!(f.lines, 100);
        for p in [5, 50, 200, 350, 395] {
            for g in &f.gain {
                let out = level(p) * g[p] as f64;
                assert!((out / 30_000.0 - 1.0).abs() < 0.01, "pixel {p}: {out}");
            }
        }
        let v = f.x14(0, [8_000; 3]);
        assert!(v[1] > 8_250 && f.x14(200, [8_000; 3])[1].abs_diff(8_000) < 40, "{v:?}");
        // No film base at all: no correction.
        assert!(from_lines(&lines.iter().skip(1).step_by(3).cloned().collect::<Vec<_>>(), px).is_none());
    }
}
