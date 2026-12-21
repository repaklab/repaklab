//! A frame's image with the user's noise reduction (docs/design/gui.md §7.8, docs/re/ansel.md
//! §15): Kodak's filter ([`crate::render::pnr`]) on the frame's full-size 12-bit planes, after the
//! infrared cleaning and before everything else, then the reduction to the size asked for. The
//! filter depends on neighbouring pixels, so a reduced view is made from the filtered full-size
//! planes and shows what an export shows at that size.
//!
//! Colour negative is filtered channel by channel, B&W as its one grey value; slides have no
//! printing-density planes (their display is linear transmission) and are left as they are.

use super::edits::FrameBox;
use super::{Roll, RollError};
use crate::adjust::Adjust;
use crate::colour::{Path, Render};
use crate::ir::Patch;
use crate::render::Image12;
use crate::render::pnr::{Mode, Noise, Pnr};

/// The noise filter can be used on this kind of film.
pub fn applies(render: &Render) -> bool {
    render.display.is_some()
}

/// `img` (full size) filtered in place as `noise` says.
fn filter(img: &mut Image12, noise: &Noise) -> Result<(), RollError> {
    Pnr::shared().map_err(|e| RollError::Bad(format!("noise reduction: {e}")))?.run(img, noise, 0.0);
    Ok(())
}

/// The planes `full` ([`Roll::planes12`] without the even-light step) filtered, at 1/`scale`
/// size: what [`Roll::frame12`] gives at that size, less the noise.
pub fn kodak12(full: &Image12, scale: usize, noise: &Noise) -> Result<Image12, RollError> {
    let mut img = Image12 { w: full.w, h: full.h, data: full.data.clone() };
    filter(&mut img, noise)?;
    let scale = scale.max(1);
    if scale == 1 {
        return Ok(img);
    }
    let (w, h) = ((full.w / scale).max(1), (full.h / scale).max(1));
    let mut data = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        let n = scale.min(full.h - y * scale).max(1);
        for x in 0..w {
            for c in 0..3 {
                let sum: u32 = (0..n).map(|k| img.data[((y * scale + k) * full.w + x * scale) * 3 + c] as u32).sum();
                data.push((sum / n as u32) as u16);
            }
        }
    }
    Ok(Image12 { w, h, data })
}

/// The planes `full` ([`Roll::planes12`] with the even-light step) filtered, as display values
/// at 1/`scale` size: what [`Roll::frame_x_raw`] gives, less the noise. B&W: the grey value `adj`
/// chooses, filtered, on all three channels.
pub fn plain_x(full: &Image12, render: &Render, scale: usize, noise: &Noise, adj: &Adjust) -> Result<(usize, usize, Vec<f32>), RollError> {
    let (fw, fh) = (full.w, full.h);
    let Some(disp) = &render.display else {
        return Err(RollError::Bad("noise reduction needs negative film".into()));
    };
    let px = |v: &[u16]| disp.x([v[0], v[1], v[2]]);
    let x: Vec<f32> = if render.path == Path::Grey {
        let grey: Vec<f32> = full.data.chunks_exact(3).map(|p| adj.grey_of(&[p[0] as f32, p[1] as f32, p[2] as f32])).collect();
        let before: Vec<u16> = grey.iter().map(|g| g.round() as u16).collect();
        let mut after = before.clone();
        if let Mode::On(strength) = noise.mode {
            Pnr::shared()
                .map_err(|e| RollError::Bad(format!("noise reduction: {e}")))?
                .filter_plane(&mut after, fw, fh, noise.iso, strength);
        }
        // What the filter changed goes onto the unrounded grey display value.
        full.data
            .chunks_exact(3)
            .zip(before.iter().zip(&after))
            .flat_map(|(p, (b, a))| [(adj.grey_of(&px(p)) + (*a as f32 - *b as f32) / disp.span).clamp(0.0, 1.0); 3])
            .collect()
    } else {
        let mut img = Image12 { w: fw, h: fh, data: full.data.clone() };
        filter(&mut img, noise)?;
        img.data.chunks_exact(3).flat_map(px).collect()
    };
    let scale = scale.max(1);
    if scale == 1 {
        return Ok((fw, fh, x));
    }
    let (w, h) = ((fw / scale).max(1), (fh / scale).max(1));
    let mut data = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        let n = scale.min(fh - y * scale).max(1);
        for i in 0..w {
            for c in 0..3 {
                let sum: f32 = (0..n).map(|k| x[((y * scale + k) * fw + i * scale) * 3 + c]).sum();
                data.push(sum / n as f32);
            }
        }
    }
    Ok((w, h, data))
}

impl Roll {
    /// The frame's 12-bit planes at full size, `patch`'s infrared-cleaned pixels in, for
    /// [`kodak12`] (`plain` false) or [`plain_x`] (`plain` true: with the even-light step).
    pub fn planes12(&self, b: &FrameBox, render: &Render, patch: Option<&Patch>, plain: bool) -> Result<Image12, RollError> {
        let (w, h) = (b.lines(), b.pixels());
        let flat = self.flat.as_ref().filter(|_| plain);
        let mut data = vec![0u16; w * h * 3];
        self.box_x14(b, 1, patch, |x, line| {
            for (y, &v) in line.iter().enumerate() {
                let o = render.tlb.pixel(flat.map_or(v, |f| f.x14(b.first_px + y, v)));
                data[(y * w + x) * 3..][..3].copy_from_slice(&o);
            }
        })?;
        Ok(Image12 { w, h, data })
    }

    /// [`Self::frame_x_raw`] with the noise reduction `adj` asks for on film of `iso` (`None`:
    /// speed not known).
    pub fn frame_x_denoised(&self, b: &FrameBox, render: &Render, scale: usize, patch: Option<&Patch>, adj: &Adjust, iso: Option<u32>) -> Result<(usize, usize, Vec<f32>), RollError> {
        let noise = adj.noise_step(iso);
        if noise == Noise::OFF || !applies(render) {
            return self.frame_x_raw(b, render, scale, patch);
        }
        plain_x(&self.planes12(b, render, patch, true)?, render, scale, &noise, adj)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roll::{Edits, OpenOpts, Orient};

    /// On a stored roll: a filter too weak to change anything gives the same picture as none, at
    /// full size and reduced, in both renderings and as grey; at full strength the picture is
    /// smoother and its mean stays.
    #[test]
    fn matches_the_unfiltered_frame_and_smooths() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let Some(p) = root.ancestors().map(|d| d.join("work/captures/rolls/2026-12-09_2252.fx35")).find(|p| p.exists()) else {
            eprintln!("skipping: no test roll");
            return;
        };
        let roll = Roll::open(&p, &OpenOpts::default()).unwrap();
        let mut a = roll.analyse(None).unwrap();
        let b = Edits::from_framing(&a.framing).boxes[0];
        let r = &mut a.render;
        let weak = Noise { mode: Mode::On(1e-4), iso: 400 };
        let full = roll.planes12(&b, r, None, false).unwrap();
        for scale in [1, 2, 8] {
            let (a, z) = (roll.frame12(&b, r, scale, None).unwrap(), kodak12(&full, scale, &weak).unwrap());
            assert!((a.w, a.h) == (z.w, z.h) && a.data == z.data, "scale {scale}");
        }
        let rough = |d: &[u16], w: usize| d.windows(4 * w).step_by(97).map(|v| v[0].abs_diff(v[3]) as u64).sum::<u64>();
        let mean = |d: &[u16]| d.iter().map(|&v| v as f64).sum::<f64>() / d.len() as f64;
        let strong = kodak12(&full, 1, &Adjust { noise: 100, ..Adjust::NONE }.noise_step(None)).unwrap();
        assert!(rough(&strong.data, 1) * 10 < rough(&full.data, 1) * 9);
        assert!((mean(&strong.data) - mean(&full.data)).abs() < 2.0);

        let plain = roll.planes12(&b, r, None, true).unwrap();
        for grey in [false, true] {
            if grey {
                r.path = Path::Grey;
            }
            for (scale, adj) in [(1, Adjust::NONE), (2, Adjust { grey_from: 2, ..Adjust::NONE })] {
                let (w, h, x) = roll.frame_x(&b, r, scale, None, &adj, None).unwrap();
                let (zw, zh, mut z) = plain_x(&plain, r, scale, &weak, &adj).unwrap();
                adj.apply_display(&mut z, zw, zh, r, scale);
                assert_eq!((w, h), (zw, zh));
                assert!(x.iter().zip(&z).all(|(a, b)| (a - b).abs() < 1e-5), "grey {grey}, scale {scale}");
            }
            // The slider reaches the pictures; at 0 nothing changes whatever the speed.
            let rgb = |noise, iso| roll.frame_rgb8(&b, r, 2, Orient::default(), None, &Adjust { noise, ..Adjust::NONE }, iso).unwrap().rgb;
            assert_eq!(rgb(0, Some(800)), rgb(0, None));
            assert_ne!(rgb(60, None), rgb(0, None));
        }
        // Slides are left alone.
        r.path = Path::Slide;
        r.display = None;
        let slide = |noise| roll.frame_x(&b, r, 4, None, &Adjust { noise, ..Adjust::NONE }, None).unwrap().2;
        assert_eq!(slide(0), slide(100));
    }
}
