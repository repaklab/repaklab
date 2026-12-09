//! The user's image adjustments (docs/design/gui.md §7.8): presentation and export only, never
//! applied to the scan files. Our own code; the model follows the original software's colour
//! settings as decoded (docs/re/ansel.md §14): colour and brightness are offsets in TLB's 12-bit
//! printing-density code values, one slider step ("click") = 25 Kodak units = 25.6 code values,
//! contrast is a slope about the aim point, sharpness an unsharp mask with a 3-tap kernel. Added
//! (not in Kodak's set): highlights, shadows, a neutral picker; saturation in density.
//!
//! Every adjustment works on values linear in density with print-positive sense (higher = lighter
//! print), so it behaves like a printer's density and colour keys on both renderings:
//! - Kodak's: TLB's 12-bit output after the balance, falloff and tone, before the ICC transform
//!   (where Kodak applies its own user settings), [`Domain::kodak`];
//! - plain: the display value x (linear in the same code values, film base 0, span 1) as code
//!   values `x * span`, [`Domain::plain`]; positive film (linear transmission) through its density
//!   `1000 * log10(x)`.
//!
//! Order per pixel (Kodak's for the steps it has): shadows/highlights (on the neutral, so colour
//! is kept), contrast, brightness + colour, saturation, then the unsharp mask on the neutral.

use crate::colour::{Path, Render};

/// Code values per slider step (Kodak: 25 units x 4096 / 4000).
pub const STEP_CV: f32 = 25.6;
/// Kodak's contrast pivot and the scene balance's aim point (ansel.md §2, §11).
pub const KODAK_PIVOT: f32 = 1550.0;

/// One control: key in `edits.txt`, label in the window, range, what it does.
#[derive(Debug, Clone, Copy)]
pub struct Control {
    pub key: &'static str,
    pub label: &'static str,
    pub min: i16,
    pub max: i16,
}

/// The controls in panel order ([`Adjust::get`] / [`Adjust::set`] index).
pub const CONTROLS: [Control; 9] = [
    Control { key: "brightness", label: "Brightness", min: -40, max: 40 },
    Control { key: "contrast", label: "Contrast", min: -40, max: 40 },
    Control { key: "highlights", label: "Highlights", min: -100, max: 100 },
    Control { key: "shadows", label: "Shadows", min: -100, max: 100 },
    Control { key: "red", label: "Cyan - Red", min: -40, max: 40 },
    Control { key: "green", label: "Magenta - Green", min: -40, max: 40 },
    Control { key: "blue", label: "Yellow - Blue", min: -40, max: 40 },
    Control { key: "saturation", label: "Saturation", min: -100, max: 100 },
    Control { key: "sharpness", label: "Sharpness", min: 0, max: 100 },
];

/// A frame's adjustments; all zero = no change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Adjust {
    /// Steps of 25.6 code values on all channels (Kodak's Brightness clicks).
    pub brightness: i16,
    /// Kodak's Contrast clicks: slope 1 + 0.0125 x clicks about the pivot (0.5..1.5).
    pub contrast: i16,
    /// Percent: lifts (+) or holds back (-) the light tones, up to 35 % of pivot..white.
    pub highlights: i16,
    /// Percent: lifts (+) or deepens (-) the dark tones, up to 35 % of black..pivot.
    pub shadows: i16,
    /// Kodak's Red / Green / Blue clicks: + = more red / green / blue, - = cyan / magenta / yellow.
    pub red: i16,
    pub green: i16,
    pub blue: i16,
    /// Percent change of the distance from the pixel's neutral density (-100 = grey).
    pub saturation: i16,
    /// 0..100: unsharp mask amount 0..2 (Kodak's kernel), 100 = Kodak's 200 units.
    pub sharpness: i16,
}

impl Adjust {
    pub const NONE: Adjust = Adjust {
        brightness: 0,
        contrast: 0,
        highlights: 0,
        shadows: 0,
        red: 0,
        green: 0,
        blue: 0,
        saturation: 0,
        sharpness: 0,
    };

    pub fn is_none(&self) -> bool {
        *self == Adjust::NONE
    }

    pub fn get(&self, k: usize) -> i16 {
        match k {
            0 => self.brightness,
            1 => self.contrast,
            2 => self.highlights,
            3 => self.shadows,
            4 => self.red,
            5 => self.green,
            6 => self.blue,
            7 => self.saturation,
            8 => self.sharpness,
            _ => 0,
        }
    }

    /// Sets control `k`, clamped to its range.
    pub fn set(&mut self, k: usize, v: i16) {
        let Some(c) = CONTROLS.get(k) else { return };
        let v = v.clamp(c.min, c.max);
        match k {
            0 => self.brightness = v,
            1 => self.contrast = v,
            2 => self.highlights = v,
            3 => self.shadows = v,
            4 => self.red = v,
            5 => self.green = v,
            6 => self.blue = v,
            7 => self.saturation = v,
            _ => self.sharpness = v,
        }
    }

    /// `key value` pairs of the non-zero controls (empty when none), as `edits.txt` stores them.
    pub fn to_words(&self) -> String {
        let v: Vec<String> = (0..CONTROLS.len()).filter(|&k| self.get(k) != 0).map(|k| format!("{} {}", CONTROLS[k].key, self.get(k))).collect();
        v.join(" ")
    }

    /// Reads `key value` pairs (any order; missing keys are 0).
    pub fn from_words(w: &[&str]) -> Result<Adjust, String> {
        if w.len() % 2 != 0 {
            return Err("adjustments must be key value pairs".into());
        }
        let mut a = Adjust::NONE;
        for p in w.chunks_exact(2) {
            let k = CONTROLS.iter().position(|c| c.key == p[0]).ok_or_else(|| format!("unknown adjustment {:?}", p[0]))?;
            let v: i16 = p[1].parse().map_err(|_| format!("bad value {:?} for {}", p[1], p[0]))?;
            a.set(k, v);
        }
        Ok(a)
    }

    /// For export.txt: "none" or "brightness +3, red -2".
    pub fn describe(&self) -> String {
        if self.is_none() {
            return "none".into();
        }
        (0..CONTROLS.len())
            .filter(|&k| self.get(k) != 0)
            .map(|k| format!("{} {:+}", CONTROLS[k].key, self.get(k)))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn slope(&self) -> f32 {
        1.0 + 0.0125 * self.contrast as f32
    }

    /// The per-pixel steps before the colour offsets (shadows/highlights, contrast).
    fn tone(&self, p: [f32; 3], d: &Domain) -> [f32; 3] {
        let mut p = p;
        if self.highlights != 0 || self.shadows != 0 {
            let n = (p[0] + p[1] + p[2]) / 3.0;
            let hi = smoothstep((n - d.pivot) / (d.white - d.pivot).max(1.0));
            let lo = smoothstep((d.pivot - n) / (d.pivot - d.black).max(1.0));
            let off = 0.35 * (self.highlights as f32 / 100.0 * hi * (d.white - d.pivot) + self.shadows as f32 / 100.0 * lo * (d.pivot - d.black));
            p = p.map(|v| v + off);
        }
        if self.contrast != 0 {
            let s = self.slope();
            p = p.map(|v| d.pivot + s * (v - d.pivot));
        }
        p
    }

    /// One pixel without the sharpening.
    pub fn pixel(&self, p: [f32; 3], d: &Domain) -> [f32; 3] {
        let mut p = self.tone(p, d);
        let off = [self.red, self.green, self.blue].map(|c| (c + self.brightness) as f32 * STEP_CV);
        for c in 0..3 {
            p[c] += off[c];
        }
        if self.saturation != 0 {
            let n = (p[0] + p[1] + p[2]) / 3.0;
            let k = 1.0 + self.saturation as f32 / 100.0;
            p = p.map(|v| n + k * (v - n));
        }
        p
    }

    /// The colour keys that make `p` (values as given to [`Self::apply`], before any adjustment)
    /// neutral, keeping the other controls: the neutral picker.
    pub fn neutral_at(&self, p: [f32; 3], d: &Domain) -> Adjust {
        let q = self.tone(p, d);
        let m = (q[0] + q[1] + q[2]) / 3.0;
        let mut a = *self;
        for (c, v) in q.iter().enumerate() {
            a.set(4 + c, ((m - v) / STEP_CV).round() as i16);
        }
        a
    }

    /// Applies the adjustments to interleaved RGB code values (`w` x `h`). `scale` is how much the
    /// image is reduced from the scan (1 = full size): the unsharp mask is Kodak's at full size,
    /// half as strong at 1/2 and left out below (thumbnails).
    pub fn apply(&self, data: &mut [f32], w: usize, h: usize, d: &Domain, scale: usize) {
        if self.is_none() {
            return;
        }
        for px in data.chunks_exact_mut(3) {
            let o = self.pixel([px[0], px[1], px[2]], d);
            px.copy_from_slice(&o);
        }
        let amount = self.sharpness as f32 / 50.0 / scale.max(1) as f32;
        if self.sharpness > 0 && scale <= 2 && w >= 3 && h >= 3 {
            unsharp(data, w, h, amount);
        }
    }

    /// [`Self::apply`] on TLB's 12-bit values (Kodak's rendering), rounded and clamped to 0..=4095.
    pub fn apply12(&self, data: &mut [u16], w: usize, h: usize, d: &Domain, scale: usize) {
        if self.is_none() {
            return;
        }
        let mut f: Vec<f32> = data.iter().map(|&v| v as f32).collect();
        self.apply(&mut f, w, h, d, scale);
        for (o, v) in data.iter_mut().zip(f) {
            *o = v.round().clamp(0.0, 4095.0) as u16;
        }
    }

    /// [`Self::apply`] on the plain rendering's display values 0..=1 (`colour::Render::x`), in
    /// place, clamped to 0..=1.
    pub fn apply_display(&self, x: &mut [f32], w: usize, h: usize, render: &Render, scale: usize) {
        if self.is_none() {
            return;
        }
        let d = Domain::plain(render);
        match d.space {
            Space::Linear(span) => {
                x.iter_mut().for_each(|v| *v *= span);
                self.apply(x, w, h, &d, scale);
                x.iter_mut().for_each(|v| *v = (*v / span).clamp(0.0, 1.0));
            }
            Space::Transmission => {
                x.iter_mut().for_each(|v| *v = 1000.0 * v.max(1e-4).log10());
                self.apply(x, w, h, &d, scale);
                x.iter_mut().for_each(|v| *v = 10f32.powf(*v / 1000.0).clamp(0.0, 1.0));
            }
        }
    }
}

fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Unsharp mask on the neutral (mean of R, G, B): kernel (1/4, 1/2, 1/4) both ways (Kodak's), the
/// difference added to all three channels (no colour fringes).
fn unsharp(data: &mut [f32], w: usize, h: usize, amount: f32) {
    let n: Vec<f32> = data.chunks_exact(3).map(|p| (p[0] + p[1] + p[2]) / 3.0).collect();
    let mut t = vec![0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            let (a, b) = (x.saturating_sub(1), (x + 1).min(w - 1));
            t[y * w + x] = 0.25 * n[y * w + a] + 0.5 * n[y * w + x] + 0.25 * n[y * w + b];
        }
    }
    for y in 0..h {
        let (a, b) = (y.saturating_sub(1), (y + 1).min(h - 1));
        for x in 0..w {
            let blur = 0.25 * t[a * w + x] + 0.5 * t[y * w + x] + 0.25 * t[b * w + x];
            let d = amount * (n[y * w + x] - blur);
            let i = (y * w + x) * 3;
            for c in 0..3 {
                data[i + c] += d;
            }
        }
    }
}

/// How display values relate to code values.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Space {
    /// Code values = value x span (the plain negative and B&W display, Kodak's 12 bits with span 1).
    Linear(f32),
    /// Linear transmission (plain positive film): code values = 1000 x log10(x).
    Transmission,
}

/// Where the adjustments' tones sit, in code values: contrast pivot, and the black and white ends
/// the shadows/highlights controls work towards.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Domain {
    pub pivot: f32,
    pub black: f32,
    pub white: f32,
    pub space: Space,
}

impl Domain {
    /// Kodak's rendering: pivot 1550 (Kodak's own), black and white where the ICC transform's
    /// grey output reaches 5 % and 95 % (found by [`crate::render::Kodak`] from the profiles).
    pub fn kodak(black: f32, white: f32) -> Domain {
        Domain { pivot: KODAK_PIVOT, black, white, space: Space::Linear(1.0) }
    }

    /// The plain rendering of `render`: film base 0, the display's span as white, the pivot at
    /// display value 0.3 (mid grey after the display gamma 1/1.6); positive film in density.
    pub fn plain(render: &Render) -> Domain {
        match (render.path, &render.display) {
            (Path::Slide, _) | (_, None) => Domain {
                pivot: 1000.0 * 0.18f32.log10(),
                black: -2000.0,
                white: 0.0,
                space: Space::Transmission,
            },
            (_, Some(d)) => Domain { pivot: 0.3 * d.span, black: 0.0, white: d.span, space: Space::Linear(d.span) },
        }
    }

    /// The code values of a display value triple (for the neutral picker on the plain rendering).
    pub fn to_cv(&self, x: [f32; 3]) -> [f32; 3] {
        match self.space {
            Space::Linear(s) => x.map(|v| v * s),
            Space::Transmission => x.map(|v| 1000.0 * v.max(1e-4).log10()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp(w: usize, h: usize) -> Vec<f32> {
        (0..w * h * 3).map(|i| 600.0 + ((i * 37) % 2400) as f32).collect()
    }

    #[test]
    fn neutral_settings_change_nothing() {
        let d = Domain::kodak(300.0, 2800.0);
        let img = ramp(8, 6);
        let mut a = img.clone();
        Adjust::NONE.apply(&mut a, 8, 6, &d, 1);
        assert_eq!(a, img);
        // Each control at 0 with the others moved and back gives the same pixels as none.
        for (k, c) in CONTROLS.iter().enumerate() {
            let mut adj = Adjust::NONE;
            adj.set(k, c.max);
            assert!(!adj.is_none() || c.max == 0, "{}", c.key);
            adj.set(k, 0);
            let mut b = img.clone();
            adj.apply(&mut b, 8, 6, &d, 1);
            assert_eq!(b, img, "{}", c.key);
        }
        let mut c = vec![1000u16, 2000, 3000];
        Adjust::NONE.apply12(&mut c, 1, 1, &d, 1);
        assert_eq!(c, [1000, 2000, 3000]);
    }

    #[test]
    fn brightness_and_contrast_behave_like_kodak() {
        let d = Domain::kodak(300.0, 2800.0);
        let p = [1200.0, 1550.0, 1900.0];
        // One click = 25.6 code values on every channel, more clicks are monotonic.
        let mut last = Adjust::NONE.pixel(p, &d);
        for b in 1..=40 {
            let q = Adjust { brightness: b, ..Adjust::NONE }.pixel(p, &d);
            assert!((q[0] - p[0] - b as f32 * STEP_CV).abs() < 1e-3);
            assert!(q.iter().zip(&last).all(|(a, b)| a > b));
            last = q;
        }
        // Contrast keeps the pivot and spreads the rest (Kodak: slope 1 + clicks / 80).
        let q = Adjust { contrast: 40, ..Adjust::NONE }.pixel(p, &d);
        assert_eq!(q[1], 1550.0);
        assert!((q[0] - (1550.0 - 350.0 * 1.5)).abs() < 1e-3 && q[2] > p[2]);
        // Red + makes red higher than the others; saturation -100 makes the pixel grey.
        let r = Adjust { red: 4, ..Adjust::NONE }.pixel([1500.0; 3], &d);
        assert!(r[0] > r[1] && r[1] == r[2]);
        let g = Adjust { saturation: -100, ..Adjust::NONE }.pixel(p, &d);
        assert!(g.iter().all(|v| (v - 1550.0).abs() < 1e-3));
    }

    #[test]
    fn neutral_picker_greys_the_picked_colour() {
        let d = Domain::kodak(300.0, 2800.0);
        let base = Adjust { contrast: 8, brightness: 3, ..Adjust::NONE };
        let p = [1500.0, 1620.0, 1400.0];
        let a = base.neutral_at(p, &d);
        assert_eq!((a.contrast, a.brightness), (8, 3));
        let q = a.pixel(p, &d);
        assert!((q[0] - q[1]).abs() <= STEP_CV && (q[2] - q[1]).abs() <= STEP_CV);
    }

    /// In Kodak's rendering higher code values print lighter (the adjustments' sense), and the
    /// ends found from the ICC chain lie around the pivot.
    #[test]
    fn kodak_domain_is_print_positive() {
        let k = crate::render::Kodak::bundled().unwrap();
        let d = k.adjust_domain;
        eprintln!("Kodak adjust domain: black {} pivot {} white {}", d.black, d.pivot, d.white);
        assert!(d.black < d.pivot && d.pivot < d.white, "{d:?}");
        let lum = |v: u16| k.icc.pixel([v; 3]).iter().map(|&c| c as u32).sum::<u32>();
        assert!(lum(1550 + 256) > lum(1550));
    }

    #[test]
    fn words_round_trip() {
        let a = Adjust { brightness: -3, red: 2, sharpness: 40, ..Adjust::NONE };
        let t = a.to_words();
        assert_eq!(t, "brightness -3 red 2 sharpness 40");
        let w: Vec<&str> = t.split_whitespace().collect();
        assert_eq!(Adjust::from_words(&w).unwrap(), a);
        assert_eq!(Adjust::from_words(&[]).unwrap(), Adjust::NONE);
        assert!(Adjust::from_words(&["glow", "3"]).is_err());
        // Out of range values are clamped to the control's range.
        assert_eq!(Adjust::from_words(&["contrast", "999"]).unwrap().contrast, 40);
    }
}
