//! The B&W effects of Kodak's output step (docs/re/ansel.md §14a): one Lab -> Lab profile
//! between the saturation step and `srgb.pf`. The original's setting `PutPictureBnWEffect`
//! takes 0 (none), 1 (warm), 2 ("cold", which is in fact exactly neutral grey) and 4 (sepia);
//! we call value 2 neutral. The profiles are Kodak's data (`warm_bw_ld0_1_4-5.pf`,
//! `cold_bw.pf`, `sepia_ld0_9_22.pf`); this is our evaluation of them (the same standard
//! trilinear method as [`super::icc`]).
//!
//! The profile maps lightness to a grey or toned colour and ignores the picture's own colour
//! except that strongly coloured areas come out a little lighter. It therefore works on any
//! film; on colour it gives a toned monochrome picture. [`Effect::None`] leaves the output
//! exactly as it is.

use super::icc::{Lut16, lut16_a2b0};
use super::{Result, data::Source};

/// The user's choice of B&W effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Effect {
    /// No effect: the picture stays as the rendering leaves it (Kodak's B&W default, with
    /// whatever faint tint the balance leaves).
    #[default]
    None,
    /// Kodak's value 1.
    Warm,
    /// Kodak's value 2 (named "cold" there): exactly neutral grey.
    Neutral,
    /// Kodak's value 4.
    Sepia,
}

impl Effect {
    pub const ALL: [Effect; 4] = [Effect::None, Effect::Warm, Effect::Neutral, Effect::Sepia];

    /// The value the original's `PutPictureBnWEffect` takes (0, 1, 2, 4).
    pub fn kodak_value(self) -> u8 {
        match self {
            Effect::None => 0,
            Effect::Warm => 1,
            Effect::Neutral => 2,
            Effect::Sepia => 4,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Effect::None => "none",
            Effect::Warm => "warm",
            Effect::Neutral => "neutral",
            Effect::Sepia => "sepia",
        }
    }

    pub fn parse(s: &str) -> Option<Effect> {
        Effect::ALL.into_iter().find(|e| e.name().eq_ignore_ascii_case(s.trim()))
    }

    fn file(self) -> Option<&'static str> {
        match self {
            Effect::None => None,
            Effect::Warm => Some("warm_bw_ld0_1_4-5.pf"),
            Effect::Neutral => Some("cold_bw.pf"),
            Effect::Sepia => Some("sepia_ld0_9_22.pf"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::{Image12, Kodak};

    /// A grey ramp through the Kodak output step: no effect is byte-identical to the plain
    /// call, neutral stays grey, warm and sepia tone the middle and leave black and white
    /// alone, and the plain-rendering route (effect on 8-bit sRGB) agrees with the in-chain one.
    #[test]
    fn effects_on_a_grey_ramp() {
        let k = Kodak::bundled().unwrap();
        let img = Image12 { w: 64, h: 1, data: (0..64).flat_map(|i| [(i * 65).min(4095) as u16; 3]).collect() };
        let plain = k.to_srgb(&img);
        assert_eq!(k.to_srgb_effect(&img, Effect::None), plain);
        let at = |o: &[u8], i: usize| [o[i * 3] as i32, o[i * 3 + 1] as i32, o[i * 3 + 2] as i32];
        let spread = |p: [i32; 3]| p.iter().max().unwrap() - p.iter().min().unwrap();
        for e in [Effect::Warm, Effect::Neutral, Effect::Sepia] {
            let o = k.to_srgb_effect(&img, e);
            // Black and white points stay put (within a few levels of the plain rendering).
            for i in [0usize, 63] {
                let (a, b) = (at(&o, i), at(&plain, i));
                assert!((0..3).all(|c| (a[c] - b[c]).abs() <= 12), "{e:?} end {i}: {a:?} vs {b:?}");
            }
            // Lightness keeps its order.
            let y: Vec<i32> = (0..64).map(|i| at(&o, i).iter().sum()).collect();
            assert!(y.windows(2).all(|w| w[1] >= w[0] - 2), "{e:?} not monotonic: {y:?}");
            let mid = at(&o, 24); // code 1560, Kodak's mid grey
            match e {
                Effect::Neutral => assert!((8..56).all(|i| spread(at(&o, i)) <= 3), "neutral not grey"),
                Effect::Warm => assert!(mid[0] > mid[2] && spread(mid) < 30, "warm mid {mid:?}"),
                _ => assert!(mid[0] > mid[2] + 20, "sepia mid {mid:?}"),
            }
            // The plain route on the plain grey ramp gives nearly the same picture.
            let mut p2 = plain.clone();
            k.effect_rgb8(&mut p2, e);
            assert!(p2.iter().zip(&o).all(|(a, b)| (*a as i32 - *b as i32).abs() <= 10), "{e:?}: plain route differs");
        }
        let mut same = plain.clone();
        k.effect_rgb8(&mut same, Effect::None);
        assert_eq!(same, plain);
        assert_eq!(Effect::parse("Sepia"), Some(Effect::Sepia));
        assert_eq!(Effect::Neutral.kodak_value(), 2);
    }
}

/// The three effect profiles.
#[derive(Debug, Clone)]
pub struct Effects {
    warm: Lut16,
    neutral: Lut16,
    sepia: Lut16,
}

impl Effects {
    pub fn load(src: &Source) -> Result<Effects> {
        let get = |e: Effect| -> Result<Lut16> {
            let f = e.file().ok_or("no profile for no effect")?;
            lut16_a2b0(&src.read(&format!("Config/ColorCorrection/{f}"))?).map_err(|m| format!("{f}: {m}"))
        };
        Ok(Effects { warm: get(Effect::Warm)?, neutral: get(Effect::Neutral)?, sepia: get(Effect::Sepia)? })
    }

    /// The profile of an effect; `None` for [`Effect::None`].
    pub fn profile(&self, e: Effect) -> Option<&Lut16> {
        match e {
            Effect::None => None,
            Effect::Warm => Some(&self.warm),
            Effect::Neutral => Some(&self.neutral),
            Effect::Sepia => Some(&self.sepia),
        }
    }
}
