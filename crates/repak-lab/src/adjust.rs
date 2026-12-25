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
//! Noise reduction is the exception: Kodak's filter ([`crate::render::pnr`]) runs on the frame's
//! 12-bit planes before everything else, where the frame is read (`roll::denoise`);
//! [`Adjust::apply`] leaves it alone.
//!
//! Order per pixel (Kodak's for the steps it has): shadows/highlights (on the neutral, so colour
//! is kept), contrast, brightness + colour, saturation, levels (master, then R/G/B), tone curves
//! (master, then R/G/B), colour grading (shadows/midtones/highlights/global tints), then the
//! unsharp mask on the neutral. Levels, curves and grading (docs/design/gui.md §7.9) work on the
//! tone `t` = (value - lo) / (hi - lo), 0..1 over the tones the rendering shows ([`Domain::lo`],
//! [`Domain::hi`]).

pub mod curve;
pub mod levels;

pub use curve::Curve;
pub use levels::Level;

use crate::colour::{Path, Render};
use crate::render::bw::Tint;
use crate::render::pnr::{Mode, Noise, nearest_speed};

/// Code values per slider step (Kodak: 25 units x 4096 / 4000).
pub const STEP_CV: f32 = 25.6;
/// Kodak's contrast pivot and the scene balance's aim point (ansel.md §2, §11).
pub const KODAK_PIVOT: f32 = 1550.0;

/// One control: key in `edits.toml`, label in the window, range, what it does.
#[derive(Debug, Clone, Copy)]
pub struct Control {
    pub key: &'static str,
    pub label: &'static str,
    pub min: i16,
    pub max: i16,
}

/// The controls in panel order ([`Adjust::get`] / [`Adjust::set`] index). 9..=16 are the colour
/// grading zones' hue and saturation (shadows, midtones, highlights, global), 17 and 18 its
/// balance and blending ([`Grade`]); 21 and 22 Kodak's B&W tones.
pub const CONTROLS: [Control; 23] = [
    Control { key: "brightness", label: "Brightness", min: -40, max: 40 },
    Control { key: "contrast", label: "Contrast", min: -40, max: 40 },
    Control { key: "highlights", label: "Highlights", min: -100, max: 100 },
    Control { key: "shadows", label: "Shadows", min: -100, max: 100 },
    Control { key: "red", label: "Cyan - Red", min: -40, max: 40 },
    Control { key: "green", label: "Magenta - Green", min: -40, max: 40 },
    Control { key: "blue", label: "Yellow - Blue", min: -40, max: 40 },
    Control { key: "saturation", label: "Saturation", min: -100, max: 100 },
    Control { key: "sharpness", label: "Sharpness", min: 0, max: 100 },
    Control { key: "shadow_hue", label: "Shadows hue", min: 0, max: 359 },
    Control { key: "shadow_sat", label: "Shadows saturation", min: 0, max: 100 },
    Control { key: "mid_hue", label: "Midtones hue", min: 0, max: 359 },
    Control { key: "mid_sat", label: "Midtones saturation", min: 0, max: 100 },
    Control { key: "high_hue", label: "Highlights hue", min: 0, max: 359 },
    Control { key: "high_sat", label: "Highlights saturation", min: 0, max: 100 },
    Control { key: "global_hue", label: "Global hue", min: 0, max: 359 },
    Control { key: "global_sat", label: "Global saturation", min: 0, max: 100 },
    Control { key: "grade_balance", label: "Balance", min: -100, max: 100 },
    Control { key: "grade_blend", label: "Blending", min: -50, max: 50 },
    Control { key: "grey_from", label: "Grey from", min: 0, max: 3 },
    Control { key: "noise", label: "Noise reduction", min: 0, max: 100 },
    Control { key: "tone_warm", label: "Warm tone", min: 0, max: 100 },
    Control { key: "tone_sepia", label: "Sepia tone", min: 0, max: 100 },
];

/// The controls edits.toml keeps beside the adjust tables, and only when they are not 0: older
/// versions refuse a table with a control they do not know, but pass over other keys.
pub const LATER_CONTROLS: std::ops::Range<usize> = 20..23;

/// One B&W toning preset ([`TONES`]).
#[derive(Debug, Clone, Copy)]
pub struct TonePreset {
    /// The control that is its strength (an index into [`CONTROLS`]); 0 on it = no toning.
    pub strength: usize,
    /// The global grading zone's hue, for the presets made with it (`strength` 16).
    pub hue: i16,
    /// The strength it starts with.
    pub start: i16,
}

/// B&W toning presets in panel order: none, warm, sepia, selenium, cool. Warm and sepia are
/// Kodak's own effects ([`crate::render::bw`]; 100 = Kodak's), the others tints of ours.
pub const TONES: [TonePreset; 5] = [
    TonePreset { strength: 16, hue: 0, start: 0 },
    TonePreset { strength: 21, hue: 0, start: 100 },
    TonePreset { strength: 22, hue: 0, start: 100 },
    TonePreset { strength: 16, hue: 330, start: 15 },
    TonePreset { strength: 16, hue: 215, start: 15 },
];
/// The global hues Warm and Sepia had before they were Kodak's: rolls saved with them keep
/// their look, and their strength slider.
const OLD_TONES: [(i16, usize); 2] = [(35, 1), (28, 2)];

/// Curve channels: master (all three), red, green, blue; their keys in `edits.toml`.
pub const CURVE_KEYS: [&str; 4] = ["curve_rgb", "curve_red", "curve_green", "curve_blue"];
/// Levels channels as the curves'; their keys in `edits.toml` (beside the adjust table) and
/// `films.toml`.
pub const LEVEL_KEYS: [&str; 4] = ["levels_rgb", "levels_red", "levels_green", "levels_blue"];

/// The Levels eyedroppers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LevelPick {
    Black,
    Grey,
    White,
}

/// Colour grading: a tint per tonal zone (hue in degrees, 0 red, 120 green, 240 blue; saturation
/// 0..100), weighted by the pixel's tone; zones 0 shadows, 1 midtones, 2 highlights, 3 global.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Grade {
    pub hue: [i16; 4],
    pub sat: [i16; 4],
    /// -100..100: + moves the shadows/highlights split down (more of the range is highlights).
    pub balance: i16,
    /// -50..50: how far the zones overlap (0 = medium).
    pub blend: i16,
}

/// Tint at saturation 100, as a fraction of the tone range (hi - lo) on the strongest channel.
pub const GRADE_AMP: f32 = 0.12;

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
    /// Tone curves: master, red, green, blue ([`CURVE_KEYS`]).
    pub curves: [Curve; 4],
    /// Levels: master, red, green, blue ([`LEVEL_KEYS`]), before the curves.
    pub levels: [Level; 4],
    /// Colour grading (on B&W: the toning).
    pub grade: Grade,
    /// B&W only ([`Path::Grey`]): the grey value from 0 the mean of R, G, B, 1 red, 2 green,
    /// 3 blue (ours; the dye image of B&W C41 differs per channel).
    pub grey_from: i16,
    /// 0..100: noise reduction, percent of Kodak's thresholds (0 = off, the default; 100 =
    /// Kodak's full strength). Negative film only ([`Self::noise_step`]).
    pub noise: i16,
    /// B&W only: Kodak's warm and sepia tones, percent of Kodak's own strength (0 = off). They
    /// colour the finished grey picture and keep its lightness ([`crate::render::bw::Tint`]).
    pub tone_warm: i16,
    pub tone_sepia: i16,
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
        curves: [Curve::IDENTITY; 4],
        levels: [Level::IDENTITY; 4],
        grade: Grade { hue: [0; 4], sat: [0; 4], balance: 0, blend: 0 },
        grey_from: 0,
        noise: 0,
        tone_warm: 0,
        tone_sepia: 0,
    };

    pub fn is_none(&self) -> bool {
        *self == Adjust::NONE
    }

    /// Nothing for [`Self::apply`] to do (the noise reduction and Kodak's B&W tones are not done
    /// there).
    fn rests(&self) -> bool {
        Adjust { noise: 0, tone_warm: 0, tone_sepia: 0, ..*self }.is_none()
    }

    /// The B&W toning as the panel shows it: the preset (an index into [`TONES`]; `None` for a
    /// global tint of no preset) and the control its strength is on.
    pub fn tone_preset(&self) -> (Option<usize>, usize) {
        if let Some(i) = [2, 1].into_iter().find(|&i| self.get(TONES[i].strength) != 0) {
            return (Some(i), TONES[i].strength);
        }
        let hue = self.grade.hue[3];
        let i = match self.grade.sat[3] {
            0 => Some(0),
            _ => (3..TONES.len()).find(|&i| TONES[i].hue == hue).or_else(|| OLD_TONES.iter().find(|t| t.0 == hue).map(|t| t.1)),
        };
        (i, 16)
    }

    /// Takes toning preset `i` ([`TONES`]) in place of the one there, at its own strength; the
    /// strength stays when it is the same preset or shares its strength control.
    pub fn set_tone_preset(&mut self, i: usize) {
        let Some(t) = TONES.get(i) else { return };
        let (from, control) = self.tone_preset();
        let keep = if from != Some(0) && control == t.strength { self.get(control) } else { t.start };
        (self.tone_warm, self.tone_sepia) = (0, 0);
        (self.grade.hue[3], self.grade.sat[3]) = (t.hue, 0);
        self.set(t.strength, if t.start == 0 { 0 } else { keep });
    }

    /// The noise filter this asks for on film of `iso` (`None`: speed not known), as
    /// `roll::denoise` takes it.
    pub fn noise_step(&self, iso: Option<u32>) -> Noise {
        match self.noise {
            ..=0 => Noise::OFF,
            n => Noise { mode: Mode::On(n as f32 / 100.0), iso: nearest_speed(iso) },
        }
    }

    /// What applies on a B&W frame: the colour controls (C-M-Y, saturation, the R/G/B levels and
    /// curves) are ignored, so settings made before a roll counted as B&W do not tint it;
    /// brightness, contrast, highlights, shadows, the master levels and curve, sharpness and the
    /// grading (toning) stay. `grey_from` is used up by [`Self::grey_step`].
    pub fn for_grey(&self) -> Adjust {
        Adjust {
            red: 0,
            green: 0,
            blue: 0,
            saturation: 0,
            curves: [self.curves[0], Curve::IDENTITY, Curve::IDENTITY, Curve::IDENTITY],
            levels: [self.levels[0], Level::IDENTITY, Level::IDENTITY, Level::IDENTITY],
            grey_from: 0,
            ..*self
        }
    }

    /// The grey value of a B&W rendering ([`Path::Grey`]; other paths unchanged): every pixel's
    /// three display values become the mean, or the one channel `grey_from` names.
    pub fn grey_step(&self, x: &mut [f32], render: &Render) {
        if render.path != Path::Grey {
            return;
        }
        for p in x.chunks_exact_mut(3) {
            p.fill(self.grey_of(p));
        }
    }

    /// The grey of one pixel: the mean of its three values, or the channel `grey_from` names.
    pub(crate) fn grey_of(&self, p: &[f32]) -> f32 {
        match self.grey_from.clamp(0, 3) as usize {
            0 => (p[0] + p[1] + p[2]) / 3.0,
            k => p[k - 1],
        }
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
            9..=16 if k % 2 == 1 => self.grade.hue[(k - 9) / 2],
            9..=16 => self.grade.sat[(k - 9) / 2],
            17 => self.grade.balance,
            18 => self.grade.blend,
            19 => self.grey_from,
            20 => self.noise,
            21 => self.tone_warm,
            22 => self.tone_sepia,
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
            8 => self.sharpness = v,
            9..=16 if k % 2 == 1 => self.grade.hue[(k - 9) / 2] = v,
            9..=16 => self.grade.sat[(k - 9) / 2] = v,
            17 => self.grade.balance = v,
            18 => self.grade.blend = v,
            19 => self.grey_from = v,
            20 => self.noise = v,
            21 => self.tone_warm = v,
            _ => self.tone_sepia = v,
        }
    }

    /// For export.txt: "none" or "brightness +3, red -2, curve_rgb 0/0,64/40,255/255".
    pub fn describe(&self) -> String {
        if self.is_none() {
            return "none".into();
        }
        let mut v: Vec<String> = (0..CONTROLS.len()).filter(|&k| self.get(k) != 0).map(|k| format!("{} {:+}", CONTROLS[k].key, self.get(k))).collect();
        for (l, key) in self.levels.iter().zip(LEVEL_KEYS) {
            if !l.is_identity() {
                v.push(format!("{key} {}", l.to_word()));
            }
        }
        for (c, key) in self.curves.iter().zip(CURVE_KEYS) {
            if !c.is_identity() {
                v.push(format!("{key} {}", c.to_word()));
            }
        }
        v.join(", ")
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

    /// One pixel without the sharpening (builds the curve tables each call: tests and single
    /// samples only; images go through [`Self::apply`]).
    pub fn pixel(&self, p: [f32; 3], d: &Domain) -> [f32; 3] {
        Stage::new(self).pixel(self.basic(p, d), d)
    }

    /// The steps before the curves: shadows/highlights, contrast, brightness + colour, saturation.
    fn basic(&self, p: [f32; 3], d: &Domain) -> [f32; 3] {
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

    /// A Levels eyedropper on `p` (values as given to [`Self::apply`], before any adjustment):
    /// black and white set each channel's input point to the pixel's tone there (after the master
    /// levels), so it becomes black or white; grey sets each channel's gamma so the pixel comes
    /// out neutral. `grey_only`: a B&W frame, where the master levels take the black and white
    /// points and grey does nothing.
    pub fn levels_pick(&self, kind: LevelPick, p: [f32; 3], d: &Domain, grey_only: bool) -> Adjust {
        let span = (d.hi - d.lo).max(1.0);
        let q = self.basic(p, d);
        let mut a = *self;
        if grey_only {
            let t = ((q[0] + q[1] + q[2]) / 3.0 - d.lo) / span;
            let v = (t * 255.0).round().clamp(0.0, 255.0) as u8;
            let l = &mut a.levels[0];
            match kind {
                LevelPick::Black => l.black = v.min(l.white.saturating_sub(2)),
                LevelPick::White => l.white = v.max(l.black.saturating_add(2)),
                LevelPick::Grey => {}
            }
            return a;
        }
        let t = q.map(|v| self.levels[0].apply((v - d.lo) / span));
        match kind {
            LevelPick::Black | LevelPick::White => {
                for c in 0..3 {
                    let v = (t[c] * 255.0).round().clamp(0.0, 255.0) as u8;
                    let l = &mut a.levels[c + 1];
                    if kind == LevelPick::Black {
                        l.black = v.min(l.white.saturating_sub(2));
                    } else {
                        l.white = v.max(l.black.saturating_add(2));
                    }
                }
            }
            LevelPick::Grey => {
                let out: Vec<f32> = (0..3).map(|c| self.levels[c + 1].apply(t[c])).collect();
                let target = (out[0] + out[1] + out[2]) / 3.0;
                for c in 0..3 {
                    if let Some(g) = self.levels[c + 1].gamma_for(t[c], target) {
                        a.levels[c + 1].gamma = g;
                    }
                }
            }
        }
        a
    }

    /// The Levels Auto button: input black and white points that clip 0.1 % of the pixels at each
    /// end of `h` (this frame's [`Histogram`]); per channel on colour (which also takes out a
    /// colour cast), on the master channel for `grey_only`. The master levels go back to neutral
    /// on colour, since the histogram is what they would see.
    pub fn levels_auto(&self, h: &Histogram, grey_only: bool) -> Adjust {
        let mut a = *self;
        let set = |l: &mut Level, bins: &[u32]| {
            if let Some((b, w)) = levels::auto_points(bins, 0.001) {
                (l.black, l.white) = (b, w);
            }
        };
        if grey_only {
            set(&mut a.levels[0], &h.bins[0]);
        } else {
            a.levels[0] = Level::IDENTITY;
            for c in 0..3 {
                set(&mut a.levels[c + 1], &h.bins[c + 1]);
            }
        }
        a
    }

    /// Applies the adjustments to interleaved RGB code values (`w` x `h`). `scale` is how much the
    /// image is reduced from the scan (1 = full size): the unsharp mask is Kodak's at full size,
    /// half as strong at 1/2 and left out below (thumbnails).
    pub fn apply(&self, data: &mut [f32], w: usize, h: usize, d: &Domain, scale: usize) {
        if self.rests() {
            return;
        }
        let st = Stage::new(self);
        for px in data.chunks_exact_mut(3) {
            let o = st.pixel(self.basic([px[0], px[1], px[2]], d), d);
            px.copy_from_slice(&o);
        }
        let amount = self.sharpness as f32 / 50.0 / scale.max(1) as f32;
        if self.sharpness > 0 && scale <= 2 && w >= 3 && h >= 3 {
            unsharp(data, w, h, amount);
        }
    }

    /// [`Self::apply`] on TLB's 12-bit values (Kodak's rendering), rounded and clamped to 0..=4095.
    pub fn apply12(&self, data: &mut [u16], w: usize, h: usize, d: &Domain, scale: usize) {
        if self.rests() {
            return;
        }
        let mut f: Vec<f32> = data.iter().map(|&v| v as f32).collect();
        self.apply(&mut f, w, h, d, scale);
        for (o, v) in data.iter_mut().zip(f) {
            *o = v.round().clamp(0.0, 4095.0) as u16;
        }
    }

    /// [`Self::apply`] on the plain rendering's display values 0..=1 (`colour::Render::x_rgb`), in
    /// place, clamped to 0..=1. A B&W rendering gets its grey value first ([`Self::grey_step`]),
    /// only the controls of [`Self::for_grey`], and Kodak's warm or sepia tone last (Kodak's
    /// place for it: on the finished picture).
    pub fn apply_display(&self, x: &mut [f32], w: usize, h: usize, render: &Render, scale: usize) {
        self.steps_display(x, w, h, render, scale);
        if render.path == Path::Grey && (self.tone_warm, self.tone_sepia) != (0, 0) {
            match Tint::new(self.tone_warm, self.tone_sepia) {
                Ok(t) => t.apply(x),
                Err(e) => eprintln!("[adjust] B&W tone: {e}"),
            }
        }
    }

    /// [`Self::apply_display`] without Kodak's B&W tones.
    fn steps_display(&self, x: &mut [f32], w: usize, h: usize, render: &Render, scale: usize) {
        let grey = render.path == Path::Grey;
        self.grey_step(x, render);
        let a = if grey { self.for_grey() } else { *self };
        if a.rests() {
            return;
        }
        let d = Domain::plain(render);
        match d.space {
            Space::Linear(span) => {
                x.iter_mut().for_each(|v| *v *= span);
                a.apply(x, w, h, &d, scale);
                x.iter_mut().for_each(|v| *v = (*v / span).clamp(0.0, 1.0));
            }
            Space::Transmission => {
                x.iter_mut().for_each(|v| *v = 1000.0 * v.max(1e-4).log10());
                a.apply(x, w, h, &d, scale);
                x.iter_mut().for_each(|v| *v = 10f32.powf(*v / 1000.0).clamp(0.0, 1.0));
            }
        }
    }
}

fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The curves and grading of one [`Adjust`], ready for many pixels; steps with no effect are
/// left out (so neutral settings change no value at all).
struct Stage {
    /// Levels, master then per channel; `None` = identity.
    levels: [Option<levels::Prepared>; 4],
    master: Option<curve::Lut>,
    ch: [Option<curve::Lut>; 3],
    /// Tints (fractions of the tone range per channel) of shadows, midtones, highlights; global.
    zones: Option<[[f32; 3]; 3]>,
    global: [f32; 3],
    balance: i16,
    blend: i16,
}

impl Stage {
    fn new(a: &Adjust) -> Stage {
        let lut = |c: &Curve| (!c.is_neutral()).then(|| c.lut());
        let g = &a.grade;
        let tints: Vec<[f32; 3]> = (0..4).map(|z| tint(g.hue[z], g.sat[z])).collect();
        Stage {
            levels: a.levels.map(|l| (!l.is_identity()).then(|| l.prepared())),
            master: lut(&a.curves[0]),
            ch: [lut(&a.curves[1]), lut(&a.curves[2]), lut(&a.curves[3])],
            zones: g.sat[..3].iter().any(|&s| s != 0).then(|| [tints[0], tints[1], tints[2]]),
            global: tints[3],
            balance: g.balance,
            blend: g.blend,
        }
    }

    fn pixel(&self, mut p: [f32; 3], d: &Domain) -> [f32; 3] {
        let span = (d.hi - d.lo).max(1.0);
        if self.master.is_some() || self.ch.iter().any(Option::is_some) || self.levels.iter().any(Option::is_some) {
            for (c, v) in p.iter_mut().enumerate() {
                let mut t = (*v - d.lo) / span;
                for l in [&self.levels[0], &self.levels[c + 1]].into_iter().flatten() {
                    t = l.apply(t);
                }
                if let Some(m) = &self.master {
                    t = m.apply(t);
                }
                if let Some(l) = &self.ch[c] {
                    t = l.apply(t);
                }
                *v = d.lo + t * span;
            }
        }
        if let Some(z) = &self.zones {
            let t = ((p[0] + p[1] + p[2]) / 3.0 - d.lo) / span;
            let w = zone_weights(t, self.balance, self.blend);
            for c in 0..3 {
                p[c] += span * (w[0] * z[0][c] + w[1] * z[1][c] + w[2] * z[2][c]);
            }
        }
        if self.global != [0.0; 3] {
            for c in 0..3 {
                p[c] += span * self.global[c];
            }
        }
        p
    }
}

/// A tint as offsets per channel (fractions of the tone range): the hue's direction among R, G,
/// B (120 degrees apart; the offsets sum to 0, so the neutral density is kept), scaled by the
/// saturation. Zero at saturation 0.
pub fn tint(hue: i16, sat: i16) -> [f32; 3] {
    if sat == 0 {
        return [0.0; 3];
    }
    let a = GRADE_AMP * sat as f32 / 100.0;
    let h = (hue as f32).to_radians();
    let third = std::f32::consts::TAU / 3.0;
    [a * h.cos(), a * (h - third).cos(), a * (h - 2.0 * third).cos()]
}

/// How much the shadows, midtones and highlights tints apply at tone `t` (0..1): shadows fade
/// out around `c - 0.2`, highlights fade in around `c + 0.2`, midtones take the rest; `c` = 0.5
/// moved by the balance (+ = down), the fade half-width set by the blending.
pub fn zone_weights(t: f32, balance: i16, blend: i16) -> [f32; 3] {
    let c = 0.5 - 0.25 * balance as f32 / 100.0;
    let w = 0.18 * (1.0 + 0.8 * blend as f32 / 50.0);
    let sh = 1.0 - smoothstep((t - (c - 0.2) + w) / (2.0 * w));
    let hi = smoothstep((t - (c + 0.2) + w) / (2.0 * w));
    [sh, (1.0 - sh - hi).max(0.0), hi]
}

/// Bins of a [`Histogram`] over the tone range 0..1.
pub const HIST_BINS: usize = 128;

/// The tones the levels and tone curve see (after the steps before them), over 0..1 of their x axis:
/// `bins[0]` the neutral (mean of R, G, B), `bins[1..4]` red, green, blue. Values outside the
/// range count in the end bins.
#[derive(Debug, Clone, PartialEq)]
pub struct Histogram {
    pub bins: [[u32; HIST_BINS]; 4],
}

impl Adjust {
    /// The histogram of code-value pixels `px` (before any adjustment) as the levels see them.
    fn histogram_of(&self, px: impl Iterator<Item = [f32; 3]>, d: &Domain) -> Histogram {
        let mut h = Histogram { bins: [[0; HIST_BINS]; 4] };
        let span = (d.hi - d.lo).max(1.0);
        let bin = |v: f32| (((v - d.lo) / span * HIST_BINS as f32) as isize).clamp(0, HIST_BINS as isize - 1) as usize;
        for p in px {
            let q = self.basic(p, d);
            h.bins[0][bin((q[0] + q[1] + q[2]) / 3.0)] += 1;
            for c in 0..3 {
                h.bins[c + 1][bin(q[c])] += 1;
            }
        }
        h
    }

    /// [`Histogram`] of Kodak's 12-bit values (as given to [`Self::apply12`]); about 200 000
    /// pixels sampled at most.
    pub fn histogram12(&self, data: &[u16], d: &Domain) -> Histogram {
        let step = (data.len() / 3 / 200_000).max(1);
        self.histogram_of(data.chunks_exact(3).step_by(step).map(|p| [p[0] as f32, p[1] as f32, p[2] as f32]), d)
    }

    /// [`Histogram`] of the plain rendering's display values (as given to [`Self::apply_display`]).
    pub fn histogram_display(&self, x: &[f32], render: &Render) -> Histogram {
        let d = Domain::plain(render);
        let step = (x.len() / 3 / 200_000).max(1);
        let grey = |p: &[f32]| if render.path == Path::Grey { [self.grey_of(p); 3] } else { [p[0], p[1], p[2]] };
        let a = if render.path == Path::Grey { self.for_grey() } else { *self };
        a.histogram_of(x.chunks_exact(3).step_by(step).map(|p| d.to_cv(grey(p))), &d)
    }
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
    /// The tone curves' and grading's ends (tone 0 and 1): the darkest and lightest tones the
    /// rendering shows apart.
    pub lo: f32,
    pub hi: f32,
}

impl Domain {
    /// Kodak's rendering: pivot 1550 (Kodak's own), black and white where the ICC transform's
    /// grey output reaches 5 % and 95 % (found by [`crate::render::Kodak`] from the profiles);
    /// curve ends 5 % of black..white beyond them until [`Self::with_ends`] sets the real ones.
    pub fn kodak(black: f32, white: f32) -> Domain {
        let m = (white - black) / 18.0;
        Domain { pivot: KODAK_PIVOT, black, white, space: Space::Linear(1.0), lo: black - m, hi: white + m }
    }

    /// The same with the curve ends `lo`, `hi`.
    pub fn with_ends(self, lo: f32, hi: f32) -> Domain {
        Domain { lo, hi, ..self }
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
                lo: -2000.0,
                hi: 0.0,
            },
            (_, Some(d)) => Domain { pivot: 0.3 * d.span, black: 0.0, white: d.span, space: Space::Linear(d.span), lo: 0.0, hi: d.span },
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

    /// On B&W only the tonal controls, the master curve, sharpness and the toning apply.
    #[test]
    fn grey_ignores_colour_controls() {
        let mut a = Adjust { brightness: 3, red: 5, saturation: -40, grey_from: 2, ..Adjust::NONE };
        a.curves[2] = Curve::from_points(&[(0, 0), (128, 200), (255, 255)]);
        a.grade.sat[3] = 20;
        let g = a.for_grey();
        assert_eq!((g.brightness, g.red, g.saturation, g.grey_from, g.grade.sat[3]), (3, 0, 0, 0, 20));
        assert!(g.curves[2].is_identity());
        assert_eq!(CONTROLS[19].key, "grey_from");
        let mut b = Adjust::NONE;
        b.set(19, 9);
        assert_eq!(b.get(19), 3);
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
        // Curve anchors left on the diagonal and grading hues without saturation change nothing.
        let mut adj = Adjust::NONE;
        adj.curves[0] = Curve::from_points(&[(64, 64), (192, 192)]);
        adj.grade.hue = [30, 90, 200, 300];
        let mut b = img.clone();
        adj.apply(&mut b, 8, 6, &d, 1);
        assert_eq!(b, img);
    }

    /// The Levels eyedroppers: the black one makes the clicked pixel black on every channel, the
    /// white one white, the grey one neutral; Auto spreads a narrow histogram to the ends.
    #[test]
    fn levels_eyedroppers_and_auto() {
        let d = Domain::kodak(1000.0, 2040.0);
        let tone = |a: &Adjust, p: [f32; 3]| a.pixel(p, &d).map(|v| (v - d.lo) / (d.hi - d.lo));
        let dark = [1200.0, 1150.0, 1250.0];
        let b = Adjust::NONE.levels_pick(LevelPick::Black, dark, &d, false);
        assert!(tone(&b, dark).iter().all(|t| t.abs() < 0.01), "{:?}", tone(&b, dark));
        let light = [1900.0, 1950.0, 1850.0];
        let w = b.levels_pick(LevelPick::White, light, &d, false);
        assert!(tone(&w, light).iter().all(|t| (t - 1.0).abs() < 0.01));
        let mid = [1500.0, 1600.0, 1450.0];
        let g = w.levels_pick(LevelPick::Grey, mid, &d, false);
        let t = tone(&g, mid);
        assert!(t.iter().all(|v| (v - t[0]).abs() < 0.01), "grey pick leaves {t:?}");
        let mut h = Histogram { bins: [[0; HIST_BINS]; 4] };
        h.bins.iter_mut().for_each(|b| b[40..80].iter_mut().for_each(|x| *x = 10));
        let a = Adjust::NONE.levels_auto(&h, false);
        assert!(a.levels[1..].iter().all(|l| (78..=82).contains(&l.black) && (158..=162).contains(&l.white)), "{:?}", a.levels);
    }

    /// Raising a curve point lightens the tones around it more and more, keeps the curve's order
    /// of tones (a ramp stays a ramp) and leaves the other channels alone for a channel curve.
    #[test]
    fn curve_point_moves_output_monotonically() {
        let d = Domain::kodak(1000.0, 2040.0);
        let mid = d.lo + 0.5 * (d.hi - d.lo);
        let mut last = f32::MIN;
        for y in [100u8, 128, 150, 180, 220] {
            let mut a = Adjust::NONE;
            a.curves[0] = Curve::from_points(&[(128, y)]);
            let q = a.pixel([mid; 3], &d);
            assert!(q[0] > last, "y {y}");
            last = q[0];
            let ramp: Vec<f32> = (0..=40).map(|i| a.pixel([d.lo + i as f32 * (d.hi - d.lo) / 40.0; 3], &d)[1]).collect();
            assert!(ramp.windows(2).all(|w| w[1] >= w[0]), "y {y}");
        }
        let mut a = Adjust::NONE;
        a.curves[1] = Curve::from_points(&[(128, 180)]);
        let q = a.pixel([mid; 3], &d);
        assert!(q[0] > mid + 50.0 && q[1] == mid && q[2] == mid, "{q:?}");
    }

    /// A shadows tint colours the dark tones and hardly the light ones, keeping the neutral.
    #[test]
    fn grading_tints_its_zone() {
        let d = Domain::kodak(1000.0, 2040.0);
        let mut a = Adjust::NONE;
        a.grade.hue[0] = 240; // blue shadows
        a.grade.sat[0] = 80;
        let dark = a.pixel([d.lo + 0.1 * (d.hi - d.lo); 3], &d);
        let light = a.pixel([d.lo + 0.9 * (d.hi - d.lo); 3], &d);
        assert!(dark[2] - dark[0] > 50.0, "{dark:?}");
        assert!((light[2] - light[0]).abs() < 2.0, "{light:?}");
        let n = d.lo + 0.1 * (d.hi - d.lo);
        assert!(((dark[0] + dark[1] + dark[2]) / 3.0 - n).abs() < 1e-2);
        let w = zone_weights(0.5, 0, 0);
        assert!((w.iter().sum::<f32>() - 1.0).abs() < 1e-6 && w[1] > 0.9);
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
        eprintln!("Kodak adjust domain: lo {} black {} pivot {} white {} hi {}", d.lo, d.black, d.pivot, d.white, d.hi);
        assert!(d.lo < d.black && d.black < d.pivot && d.pivot < d.white && d.white < d.hi, "{d:?}");
        let lum = |v: u16| k.icc.pixel([v; 3]).iter().map(|&c| c as u32).sum::<u32>();
        assert!(lum(1550 + 256) > lum(1550));
    }
}
