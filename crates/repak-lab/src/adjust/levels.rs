//! Levels (docs/design/gui.md §7.9): per channel, input black and white points, a midtone gamma
//! and output black and white, as in a photo editor's Levels dialog. Our own code. Values are on
//! the tone curve's 0..255 grid (tone `t` = (value - lo) / (hi - lo), [`super::Domain`]), and
//! levels run just before the curves.
//!
//! A tone at or past a moved input point is clipped to it (that is what moving it is for); with
//! the points at 0 and 255 tones beyond the ends pass through unchanged, as through a curve, so
//! changing only the gamma or the output never clips the margin the rendering keeps.

/// One channel's levels. Identity: 0, 1.00, 255, output 0..255.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Level {
    /// Input black point, 0..=253.
    pub black: u8,
    /// Input white point, 2..=255, always at least 2 above `black`.
    pub white: u8,
    /// Midtone gamma x 100 (10..=999: 0.10..9.99); above 100 lightens the midtones.
    pub gamma: u16,
    /// Output black and white, 0..=255 (black above white inverts, as in other editors).
    pub out_black: u8,
    pub out_white: u8,
}

impl Default for Level {
    fn default() -> Self {
        Level::IDENTITY
    }
}

/// Gamma limits (x 100).
pub const GAMMA_MIN: u16 = 10;
pub const GAMMA_MAX: u16 = 999;

impl Level {
    pub const IDENTITY: Level = Level { black: 0, white: 255, gamma: 100, out_black: 0, out_white: 255 };

    pub fn is_identity(&self) -> bool {
        *self == Level::IDENTITY
    }

    /// The same values made valid: white at least 2 above black, gamma in range.
    pub fn clean(self) -> Level {
        let black = self.black.min(253);
        Level { black, white: self.white.max(black + 2), gamma: self.gamma.clamp(GAMMA_MIN, GAMMA_MAX), ..self }
    }

    /// Tone `t` (0..1 = black..white of the curve grid) through these levels.
    pub fn apply(&self, t: f32) -> f32 {
        self.map(t, |u| u.powf(100.0 / self.gamma as f32))
    }

    /// Ready for many pixels: the gamma as a table.
    pub fn prepared(&self) -> Prepared {
        let e = 100.0 / self.gamma as f32;
        Prepared { level: *self, pow: (self.gamma != 100).then(|| (0..=POW_N).map(|i| (i as f32 / POW_N as f32).powf(e)).collect()) }
    }

    fn map(&self, t: f32, pow: impl Fn(f32) -> f32) -> f32 {
        let (b, w) = (self.black as f32 / 255.0, self.white as f32 / 255.0);
        let mut u = (t - b) / (w - b).max(1.0 / 255.0);
        if (0.0..=1.0).contains(&u) {
            if self.gamma != 100 {
                u = pow(u);
            }
        } else if u < 0.0 && self.black > 0 {
            u = 0.0;
        } else if u > 1.0 && self.white < 255 {
            u = 1.0;
        }
        let (ob, ow) = (self.out_black as f32 / 255.0, self.out_white as f32 / 255.0);
        ob + u * (ow - ob)
    }

    /// `[black, gamma x 100, white, out_black, out_white]`, as edits.toml keeps it.
    pub fn to_array(&self) -> [i64; 5] {
        [self.black as i64, self.gamma as i64, self.white as i64, self.out_black as i64, self.out_white as i64]
    }

    pub fn from_array(v: &[i64]) -> Result<Level, String> {
        let [b, g, w, ob, ow] = v else { return Err("levels: five numbers: black, gamma x 100, white, output black, output white".into()) };
        let byte = |x: i64| u8::try_from(x).map_err(|_| format!("levels: {x} is not 0..255"));
        let gamma = u16::try_from(*g).ok().filter(|g| (GAMMA_MIN..=GAMMA_MAX).contains(g)).ok_or(format!("levels: gamma {g} is not 10..999"))?;
        Ok(Level { black: byte(*b)?, gamma, white: byte(*w)?, out_black: byte(*ob)?, out_white: byte(*ow)? }.clean())
    }

    /// For export.txt: "12/1.20/240/0/255".
    pub fn to_word(&self) -> String {
        format!("{}/{}.{:02}/{}/{}/{}", self.black, self.gamma / 100, self.gamma % 100, self.white, self.out_black, self.out_white)
    }

    /// The gamma that takes tone `t` (on this level's input range, 0..1) to output tone `target`;
    /// `None` when `t` sits at or past either input point or `target` outside the output range.
    pub fn gamma_for(&self, t: f32, target: f32) -> Option<u16> {
        let (b, w) = (self.black as f32 / 255.0, self.white as f32 / 255.0);
        let u = (t - b) / (w - b);
        let (ob, ow) = (self.out_black as f32 / 255.0, self.out_white as f32 / 255.0);
        let v = (target - ob) / (ow - ob);
        if !(0.005..=0.995).contains(&u) || !(0.005..=0.995).contains(&v) {
            return None;
        }
        // v = u^(1/g)  =>  g = ln u / ln v.
        let g = (u.ln() / v.ln() * 100.0).round();
        Some((g as u16).clamp(GAMMA_MIN, GAMMA_MAX))
    }
}

/// Steps of [`Prepared`]'s gamma table.
const POW_N: usize = 1024;

/// A [`Level`] with its gamma tabulated (linear between steps), for whole images.
#[derive(Debug, Clone)]
pub struct Prepared {
    level: Level,
    pow: Option<Vec<f32>>,
}

impl Prepared {
    pub fn apply(&self, t: f32) -> f32 {
        let Some(tab) = &self.pow else { return self.level.map(t, |u| u) };
        self.level.map(t, |u| {
            let f = u * POW_N as f32;
            let i = (f as usize).min(POW_N - 1);
            tab[i] + (f - i as f32) * (tab[i + 1] - tab[i])
        })
    }
}

/// Input black and white points that clip `clip` of the pixels at each end of `bins` (a histogram
/// over the 0..255 grid in any number of bins): the Auto button.
pub fn auto_points(bins: &[u32], clip: f64) -> Option<(u8, u8)> {
    let total: u64 = bins.iter().map(|&b| b as u64).sum();
    if total == 0 {
        return None;
    }
    let n = bins.len();
    let limit = (total as f64 * clip) as u64;
    let mut acc = 0u64;
    let lo = bins.iter().position(|&b| {
        acc += b as u64;
        acc > limit
    })?;
    acc = 0;
    let hi = n - 1 - bins.iter().rev().position(|&b| {
        acc += b as u64;
        acc > limit
    })?;
    let at = |i: usize| (i as f64 * 255.0 / (n - 1) as f64).round() as u8;
    let (b, w) = (at(lo), at(hi));
    (w > b.saturating_add(2)).then_some((b, w))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_changes_nothing_even_past_the_ends() {
        for t in [-0.2, 0.0, 0.3, 1.0, 1.25] {
            assert!((Level::IDENTITY.apply(t) - t).abs() < 1e-6);
        }
    }

    /// Black and white points stretch the range between them and clip beyond; the gamma moves
    /// the middle; output points compress.
    #[test]
    fn points_gamma_and_output() {
        let l = Level { black: 51, white: 204, ..Level::IDENTITY };
        assert!(l.apply(0.1).abs() < 1e-6 && (l.apply(0.95) - 1.0).abs() < 1e-6);
        assert!((l.apply(0.5) - 0.5).abs() < 1e-3);
        let g = Level { gamma: 200, ..Level::IDENTITY };
        assert!(g.apply(0.25) > 0.45 && g.apply(0.25) < 0.55, "gamma 2 lifts 0.25 to 0.5");
        let o = Level { out_black: 51, out_white: 204, ..Level::IDENTITY };
        assert!((o.apply(0.0) - 0.2).abs() < 1e-3 && (o.apply(1.0) - 0.8).abs() < 1e-3);
        assert_eq!(Level::from_array(&l.to_array()), Ok(l));
        assert_eq!(Level { gamma: 120, black: 12, white: 240, ..Level::IDENTITY }.to_word(), "12/1.20/240/0/255");
    }

    #[test]
    fn gamma_for_hits_its_target_and_auto_clips_the_ends() {
        let l = Level::IDENTITY;
        let g = l.gamma_for(0.25, 0.5).unwrap();
        assert!((Level { gamma: g, ..l }.apply(0.25) - 0.5).abs() < 0.01);
        let mut bins = [0u32; 128];
        bins[10..100].iter_mut().for_each(|b| *b = 100);
        bins[0] = 1;
        let (b, w) = auto_points(&bins, 0.001).unwrap();
        assert!((18..=22).contains(&b) && (196..=200).contains(&w), "{b} {w}");
    }
}
