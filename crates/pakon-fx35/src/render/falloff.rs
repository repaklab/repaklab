//! Lens falloff correction (Ansel CN-Enhanced, on by default): adds density away from the frame
//! centre following a cos⁴ lens model whose corner loses `stops`; additive in the 12-bit
//! density metric, clipped at `max`. Rules in our words: `docs/re/ansel.md` §10.

use std::path::Path;

use super::Result;
use super::data::Dpi;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Falloff {
    pub scale: f64,
    pub max: i64,
    pub stops: f64,
    pub exposure_min: f64,
    pub exposure_max: f64,
}

impl Falloff {
    /// `anselinstalldir/dataPathItems/falloff/falloff-srcType-SUC-NEGATIVE_35-NO.dpi`.
    pub fn load(com: &Path) -> Result<Falloff> {
        let d = Dpi::read(
            &com.join("anselinstalldir").join("dataPathItems").join("falloff").join("falloff-srcType-SUC-NEGATIVE_35-NO.dpi"),
        )?;
        Ok(Falloff {
            scale: d.num("scale")?,
            max: d.int("max")?,
            stops: d.num("stops")?,
            exposure_min: d.num("exposure_min")?,
            exposure_max: d.num("exposure_max")?,
        })
    }

    /// Correction per integer radius 0 ..= trunc(sqrt(hw² + hh²) + 1) for a `w` × `h` frame.
    pub fn table(&self, w: usize, h: usize) -> Vec<i64> {
        let (hw, hh) = ((w / 2) as f64, (h / 2) as f64);
        let diag = ((w * w + h * h) as f64).sqrt();
        let f = (diag / (2.0 * (0.5f64.powf(self.stops * 0.25)).acos().tan())).trunc();
        let f2 = f * f;
        let n = ((hw * hw + hh * hh).sqrt() + 1.0) as usize;
        (0..n).map(|i| (self.scale * ((f2 + (i * i) as f64) / f2).log10()) as i64).collect()
    }

    /// Applies the correction in place to interleaved 12-bit RGB.
    pub fn apply(&self, img: &mut [u16], w: usize, h: usize) {
        if self.scale == 0.0 || self.stops == 0.0 {
            return;
        }
        let corr = self.table(w, h);
        let (hw, hh) = ((w / 2) as i64, (h / 2) as i64);
        for y in 0..h {
            let dy = y as i64 - hh;
            for x in 0..w {
                let dx = x as i64 - hw;
                let r = ((dx * dx + dy * dy) as f64).sqrt() as usize;
                let c = corr[r.min(corr.len() - 1)];
                for v in &mut img[(y * w + x) * 3..(y * w + x) * 3 + 3] {
                    let x = *v as i64;
                    *v = if x > self.max - c { self.max } else { x + c } as u16;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Centre unchanged, corners get the table's last entry, values near `max` clip to it; the
    /// documented 3000 × 2000 example (corr 0/11/44/94/131 at r 0/500/1000/1500/1802).
    #[test]
    fn falloff_synthetic() {
        let f = Falloff { scale: 1250.0, max: 4095, stops: 0.7, exposure_min: -0.5, exposure_max: 7.0 };
        let t = f.table(3000, 2000);
        assert_eq!([t[0], t[500], t[1000], t[1500], t[1802]], [0, 11, 44, 94, 131]);
        let (w, h) = (300, 200);
        let mut img = vec![1000u16; w * h * 3];
        img[0] = 4090;
        f.apply(&mut img, w, h);
        let t = f.table(w, h);
        assert_eq!(img[(100 * w + 150) * 3], 1000);
        let r = ((150.0f64 * 150.0 + 100.0 * 100.0).sqrt()) as usize;
        assert_eq!(img[1] as i64, 1000 + t[r]);
        assert_eq!(img[0], 4095);
    }
}
