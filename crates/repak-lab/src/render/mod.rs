//! Kodak-style rendering of colour negatives: our own implementation of the original software's
//! Ansel "CN-Enhanced" path after TLB's 12-bit planes (`crate::colour`), from the decoded rules
//! in `docs/re/ansel.md` (overview in `docs/design/session.md` §12). Kodak's data files (SBA
//! model, SFS table, dpi parameter files, flesh tables, ICC profiles) and a few integer tables
//! taken from `PakonIMAu.dll` ship with the project as the bundle `data/kodak/` (embedded in the
//! binary, see its `NOTICE.md`; [`Kodak::bundled`]) or are read from a directory
//! ([`Kodak::load`], the user's install, for verification). Only Kodak's DATA is bundled: no
//! Kodak code is embedded or executed.
//!
//! Per roll: [`Kodak::frame_stats`] on every frame (24 × 36 block planes, feature runs, the
//! 376-px analysis image), then [`Kodak::analyse_roll`] (FOS, two SBA passes around the SCPLut,
//! setShifts, flesh). Per frame: [`Kodak::render`]: balance LUT (film LUT identity → SCPLut →
//! clamp(v + T + delta)), lens falloff, tone stage, ICC rpd.pf → srgb.pf to 8-bit sRGB.
//!
//! The lens falloff and the flesh correction are gated by the scene exposure level, half the
//! SBA output's exposure slot (docs/re/ansel.md §10).
//!
//! The SCPLut is identity by default ([`ScpLut`]): Kodak's own output of the same film carries
//! no SCPLut slope; the decoded build is available as [`ScpLut::Built`].
//!
//! Pyramid noise reduction ([`pnr`]) is the optional first step of a frame's rendering
//! ([`Kodak::prepare_with`]); off by default.
//!
//! Not reproduced: the splice-column crop of the SBA statistics, and KCMS's exact interpolation
//! (see [`icc`]).

pub mod bw;
pub mod data;
pub mod falloff;
pub mod features;
pub mod flesh;
pub mod fos;
pub mod fugc;
pub mod icc;
pub mod pcode;
pub mod pnr;
pub mod sba;
pub mod sfs;
pub mod slide;
pub mod tone;

use std::path::Path;

pub type Result<T> = std::result::Result<T, String>;

/// Rotation divisors ×1e5: √3, √6, √2 (N = (R+G+B)/√3, GM = (2G−R−B)/√6, ILL = (B−R)/√2).
pub const N_D: i64 = 0x2a495;
pub const GM_D: i64 = 0x3bcd5;
pub const ILL_D: i64 = 0x2286d;

/// C-style division, truncating toward zero (`/` on integers in Rust).
pub fn cdiv(a: i64, b: i64) -> i64 {
    a / b
}

/// Division rounding half away from zero (Kodak's `(x ± d/2) / d`).
pub fn rdiv(x: i64, d: i64) -> i64 {
    let h = d / 2;
    (x + if x >= 0 { h } else { -h }) / d
}

/// `rdiv(x × 100000, d)`: one axis of the integer rotation.
pub fn rot_div(x: i64, d: i64) -> i64 {
    rdiv(x * 100_000, d)
}

/// (R, G, B) → (N, GM, ILL) with Kodak's integer rounding.
pub fn rot(r: i64, g: i64, b: i64) -> (i64, i64, i64) {
    (rot_div(r + g + b, N_D), rot_div(2 * g - r - b, GM_D), rot_div(b - r, ILL_D))
}

/// Long side of Ansel's analysis image.
pub const ANALYSIS_SIZE: usize = 376;

/// A frame of 12-bit values, interleaved RGB, row-major.
#[derive(Debug, Clone)]
pub struct Image12 {
    pub w: usize,
    pub h: usize,
    pub data: Vec<u16>,
}

/// Ansel's analysis image: long side [`ANALYSIS_SIZE`], separable linear resample with
/// centre-aligned sample positions and replicated edges, rounded half away from zero.
pub fn analysis_image(img: &Image12) -> (Vec<i32>, usize, usize) {
    resample_376(img.w, img.h, |i| img.data[i] as f64)
}

/// [`analysis_image`] of a `w` x `h` frame whose sample `i` (interleaved RGB index) is `get(i)`.
fn resample_376(w: usize, h: usize, get: impl Fn(usize) -> f64) -> (Vec<i32>, usize, usize) {
    let long = w.max(h);
    if long == ANALYSIS_SIZE {
        return ((0..w * h * 3).map(|i| get(i) as i32).collect(), w, h);
    }
    let s = 1.0 / (long as f64 / ANALYSIS_SIZE as f64);
    let (w2, h2) = ((w as f64 * s + 0.5) as usize, (h as f64 * s + 0.5) as usize);
    let axis = |n: usize, m: usize| -> Vec<(usize, usize, f64)> {
        (0..m)
            .map(|j| {
                let x = (j * 2 + 1) as f64 * n as f64 / (2.0 * m as f64) - 0.5;
                let x0 = x.floor();
                let f = x - x0;
                let c = |v: f64| v.clamp(0.0, (n - 1) as f64) as usize;
                (c(x0), c(x0 + 1.0), f)
            })
            .collect()
    };
    let (ax, ay) = (axis(w, w2), axis(h, h2));
    let mut tmp = vec![0f64; h * w2 * 3];
    for y in 0..h {
        for (j, &(x0, x1, f)) in ax.iter().enumerate() {
            for c in 0..3 {
                tmp[(y * w2 + j) * 3 + c] = get((y * w + x0) * 3 + c) * (1.0 - f) + get((y * w + x1) * 3 + c) * f;
            }
        }
    }
    let mut out = vec![0i32; h2 * w2 * 3];
    for (i, &(y0, y1, f)) in ay.iter().enumerate() {
        for j in 0..w2 {
            for c in 0..3 {
                let v = tmp[(y0 * w2 + j) * 3 + c] * (1.0 - f) + tmp[(y1 * w2 + j) * 3 + c] * f;
                out[(i * w2 + j) * 3 + c] = if v < 0.0 { (v - 0.5).ceil() } else { (v + 0.5).floor() } as i32;
            }
        }
    }
    (out, w2, h2)
}

/// Our frame (film travel along the width, pixel 0 at the top) as TLB hands it to Ansel
/// (`AnselOrientation` 0x10E, the default): scan lines down, sensor pixels across, both reversed.
/// Returns the samples, width `h` and height `w`: `out[row][col] = a[h-1-col][w-1-row]`.
pub fn strip_order(a: &[i32], w: usize, h: usize) -> (Vec<i32>, usize, usize) {
    let mut out = Vec::with_capacity(a.len());
    for x in (0..w).rev() {
        for y in (0..h).rev() {
            out.extend_from_slice(&a[(y * w + x) * 3..][..3]);
        }
    }
    (out, h, w)
}

/// Everything read from Kodak's data (the bundle, or an install).
pub struct Kodak {
    /// Where the data came from (for messages).
    pub origin: String,
    pub sba: sba::Sba,
    pub flesh: flesh::Params,
    pub falloff: falloff::Falloff,
    /// FUGC's table (after the balance, before the falloff).
    pub fugc: fugc::Fugc,
    pub icc: icc::Chain,
    /// The B&W effect profiles (applied only when asked for, [`bw::Effect`]).
    pub effects: bw::Effects,
    pub tone: tone::Params,
    /// Noise reduction data (off unless the render is given a [`pnr::Noise`]).
    pub pnr: pnr::Pnr,
    /// Where the user's adjustments work in this rendering ([`crate::adjust`]), from the ICC chain.
    pub adjust_domain: crate::adjust::Domain,
}

/// Black and white ends for the adjustments: the 12-bit grey levels where the ICC chain's grey
/// output (mean of the 8-bit channels) first reaches 5 % and 95 %.
fn adjust_domain(icc: &icc::Chain) -> crate::adjust::Domain {
    adjust_domain_by(|v| icc.pixel([v; 3]))
}

/// [`adjust_domain`] for any output step from a 12-bit grey code to 8-bit RGB.
fn adjust_domain_by(pixel: impl Fn(u16) -> [u8; 3]) -> crate::adjust::Domain {
    let grey = |v: u16| {
        let o = pixel(v);
        (o[0] as f32 + o[1] as f32 + o[2] as f32) / 3.0
    };
    let find = |level: f32| (0..4096u16).step_by(8).find(|&v| grey(v) >= level).unwrap_or(4095) as f32;
    // The tone curves' ends: where the grey output reaches 1 % and 99 % (docs/design/gui.md §7.9).
    crate::adjust::Domain::kodak(find(0.05 * 255.0), find(0.95 * 255.0)).with_ends(find(0.01 * 255.0), find(0.99 * 255.0))
}

/// What the roll analysis keeps of one frame.
#[derive(Clone)]
pub struct FrameStats {
    pub sba: sba::FrameAnalysis,
    /// Raw (unbalanced) analysis image.
    pub small: Vec<i32>,
    pub sw: usize,
    pub sh: usize,
}

/// The balance of one frame.
#[derive(Debug, Clone, Copy)]
pub struct FrameBalance {
    pub pass_a: Option<sba::PassResult>,
    pub pass_b: Option<sba::PassResult>,
    /// setShifts result T (pass A's shifts if pass B failed; zero if the SBA failed).
    pub t: [i64; 3],
    pub flesh: flesh::Detection,
    /// T + flesh delta: the shifts applied after the SCPLut.
    pub fin: [i64; 3],
}

/// The SCPLut table the balance uses (docs/re/ansel.md §8, §13).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScpLut {
    /// The SCPLut's initial identity table. Default: it is what Kodak's own output shows. Without
    /// a DX code (our scans) FOS is invalid and Kodak never builds the table (§6, §13); with a
    /// DX code given, FOS is used by both SBA passes and the table still stays identity.
    #[default]
    Identity,
    /// The table built from the roll's FOS line as decoded (§8), then the "afterSCPLut" pass
    /// from the remapped film base.
    Built,
}

/// The roll's balance.
pub struct RollBalance {
    pub base: [i64; 3],
    pub pass_a: sba::Pass,
    pub pass_b: sba::Pass,
    /// SCPLut slopes and table.
    pub scp: [f64; 3],
    pub lut: Vec<[u16; 4096]>,
    pub frames: Vec<FrameBalance>,
}

impl Kodak {
    /// Loads Kodak's data from a user's install (`dir`: the `F-X35 COM SERVER` directory or a
    /// directory above it), the override used to verify the bundle.
    pub fn load(dir: &Path) -> Result<Kodak> {
        Kodak::from_source(&data::Source::dir(dir)?)
    }

    /// Kodak's data as bundled with this project (no install needed).
    pub fn bundled() -> Result<Kodak> {
        Kodak::from_source(&data::Source::embedded())
    }

    /// [`Kodak::bundled`], parsed once per process and shared (the data is immutable): what the
    /// GUI uses at every roll open and export.
    pub fn shared() -> Result<std::sync::Arc<Kodak>> {
        static SHARED: std::sync::OnceLock<Result<std::sync::Arc<Kodak>>> = std::sync::OnceLock::new();
        SHARED.get_or_init(|| Kodak::bundled().map(std::sync::Arc::new)).clone()
    }

    /// Loads from any data source.
    pub fn from_source(src: &data::Source) -> Result<Kodak> {
        let icc = icc::Chain::load(src)?;
        Ok(Kodak {
            sba: sba::Sba::load(src)?,
            flesh: flesh::Params::load(src)?,
            falloff: falloff::Falloff::load(src)?,
            fugc: fugc::Fugc::load(src)?,
            adjust_domain: adjust_domain(&icc),
            icc,
            effects: bw::Effects::load(src)?,
            tone: tone::Params::load(src)?,
            pnr: pnr::Pnr::load(src)?,
            origin: src.describe(),
        })
    }

    /// Per-frame statistics for the roll analysis (block planes, feature runs, analysis image).
    pub fn frame_stats(&self, img: &Image12) -> Result<FrameStats> {
        // Ansel gets the 376-px picture in strip order (portrait); the balance's blocks and the
        // skin step both read it (docs/re/ansel.md §2). `img` must be in scan order (what
        // `Roll::frame12` returns), before any turn or mirror the user chose.
        let (land, lw, lh) = analysis_image(img);
        let (small, sw, sh) = strip_order(&land, lw, lh);
        let planes = sba::blocks(&small, sw, sh)?;
        let a = self.sba.analyse_frame(planes)?;
        Ok(FrameStats { sba: a, small, sw, sh })
    }

    /// The roll's balance from all frames' statistics (scene order) and the film base `base`
    /// (TLB's 12-bit output of the film base).
    ///
    /// `dx`: the film's DX product and generation code, `None` when they were not read. TLB only
    /// puts known codes into Ansel's scene context, and Kodak's FOS needs them: without a DX code
    /// the roll has no valid FOS (no illuminant line, no thin-frame blend, identity SCPLut).
    pub fn analyse_roll(&self, frames: &[&FrameStats], base: [i64; 3], scp_lut: ScpLut, dx: Option<(i16, i16)>) -> RollBalance {
        let an: Vec<&sba::FrameAnalysis> = frames.iter().map(|f| &f.sba).collect();
        let dx_known = dx.is_some();
        let pass_a = self.sba.pass_refs(&an, base, dx_known);
        let (gs, is) = pass_a.fos.map_or((0, 0), |r| (r[9], r[11]));
        let build = scp_lut == ScpLut::Built && self.sba.scp.use_scp;
        let (lut, scp) = if build {
            sba::scplut(gs, is, &self.sba.scp)
        } else {
            // The SCPLut's initial table: identity (zero slopes give exactly v -> v).
            sba::scplut(0, 0, &sba::ScpParams { proportional: 0.0, ..self.sba.scp.clone() })
        };
        let base2 = if build && self.sba.scp.modify_dmin {
            std::array::from_fn(|k| lut[k][base[k].clamp(0, 4095) as usize] as i64)
        } else {
            base
        };
        let pass_b = self.sba.pass_refs(&an, base2, dx_known);
        let fb = frames
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let (a, b) = (pass_a.res[i], pass_b.res[i]);
                let t = match (a, b) {
                    (Some(a), Some(b)) => sba::set_shifts(a.shift, b.shift, &lut),
                    (Some(a), None) => a.shift,
                    _ => [0; 3],
                };
                let fl = if let Some(a) = a {
                    flesh::detect(&f.small, f.sw, f.sh, t, &self.flesh, a.exposure)
                } else {
                    flesh::Detection::default()
                };
                FrameBalance { pass_a: a, pass_b: b, t, flesh: fl, fin: t.map(|x| x + fl.delta) }
            })
            .collect();
        RollBalance { base, pass_a, pass_b, scp, lut, frames: fb }
    }

    /// Renders one frame in place to 8-bit sRGB (interleaved RGB, same size): balance LUT,
    /// falloff, tone stage (only with `with_tone`), ICC chain.
    ///
    /// FUGC (docs/re/ansel.md §9a) always follows the balance (folded into the same table). The
    /// tone stage is Premium-only in Kodak's software and opt-in here: the reference pictures
    /// we hold are Standard output, where it does not run, so there is nothing to check it against.
    pub fn render(&self, img: &mut Image12, roll: &RollBalance, i: usize, with_tone: bool) -> Result<(Vec<u8>, tone::Op)> {
        self.render_adjusted(img, roll, i, with_tone, &crate::adjust::Adjust::NONE, 1)
    }

    /// [`Self::render`] with the user's adjustments applied where Kodak applies its own colour
    /// settings: on the 12-bit values after the tone stage, before the ICC chain. `scale`: how
    /// much `img` is reduced from the scan (for the unsharp mask).
    pub fn render_adjusted(&self, img: &mut Image12, roll: &RollBalance, i: usize, with_tone: bool, adj: &crate::adjust::Adjust, scale: usize) -> Result<(Vec<u8>, tone::Op)> {
        let op = self.prepare(img, roll, i, with_tone)?;
        Ok((self.finish(img, adj, scale), op))
    }

    /// The user's adjustments, then the ICC chain to 8-bit sRGB: the last step of
    /// [`Self::render_adjusted`] (a view that keeps the prepared image re-runs only this).
    pub fn finish(&self, img: &mut Image12, adj: &crate::adjust::Adjust, scale: usize) -> Vec<u8> {
        self.finish_effect(img, adj, scale, bw::Effect::None)
    }

    /// [`Self::finish`] with a B&W effect: inside the ICC step, between `rpd.pf` and `srgb.pf`,
    /// after the user's adjustments (where Kodak's output step has it). [`bw::Effect::None`]
    /// gives exactly [`Self::finish`]'s bytes.
    pub fn finish_effect(&self, img: &mut Image12, adj: &crate::adjust::Adjust, scale: usize, effect: bw::Effect) -> Vec<u8> {
        adj.apply12(&mut img.data, img.w, img.h, &self.adjust_domain, scale);
        self.to_srgb_effect(img, effect)
    }

    /// A B&W effect on a picture that is already 8-bit sRGB display RGB (interleaved), in place:
    /// for the plain rendering, which has no `rpd.pf` step ([`icc::Chain::srgb_effect`]).
    /// [`bw::Effect::None`] leaves the bytes alone.
    pub fn effect_rgb8(&self, rgb: &mut [u8], effect: bw::Effect) {
        let Some(p) = self.effects.profile(effect) else { return };
        for px in rgb.chunks_exact_mut(3) {
            let o = self.icc.srgb_effect(std::array::from_fn(|c| px[c] as f64 / 255.0), p);
            for c in 0..3 {
                px[c] = (o[c] * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    /// The steps of [`Self::render`] before the user's adjustments, in place: balance LUT,
    /// falloff, tone stage (only with `with_tone`).
    pub fn prepare(&self, img: &mut Image12, roll: &RollBalance, i: usize, with_tone: bool) -> Result<tone::Op> {
        self.prepare_with(img, roll, i, with_tone, &pnr::Noise::OFF)
    }

    /// [`Self::render`] with Kodak's noise reduction (PNR) as the first step (no user
    /// adjustments; with them: [`Self::prepare_with`] then [`Self::finish`]).
    pub fn render_noise(&self, img: &mut Image12, roll: &RollBalance, i: usize, with_tone: bool, noise: &pnr::Noise) -> Result<(Vec<u8>, tone::Op)> {
        let op = self.prepare_with(img, roll, i, with_tone, noise)?;
        Ok((self.finish(img, &crate::adjust::Adjust::NONE, 1), op))
    }

    /// [`Self::prepare`] with the noise option. PNR is the first step of Kodak's export, on the
    /// unbalanced planes; the roll analysis (`frame_stats`, the balance, the tone analysis
    /// image) works on the unfiltered frame, and the exposure level that gates Auto is the
    /// balance's. With [`pnr::Noise::OFF`] nothing changes.
    pub fn prepare_with(&self, img: &mut Image12, roll: &RollBalance, i: usize, with_tone: bool, noise: &pnr::Noise) -> Result<tone::Op> {
        self.prepare_scaled(img, roll, i, with_tone, noise, 1)
    }

    /// [`Self::prepare_with`] on a frame reduced `scale` times from the scan (views and
    /// thumbnails): the tone stage's local contrast keeps its reach on the picture.
    pub fn prepare_scaled(&self, img: &mut Image12, roll: &RollBalance, i: usize, with_tone: bool, noise: &pnr::Noise, scale: usize) -> Result<tone::Op> {
        let b = &roll.frames[i];
        let op = if with_tone {
            // Tone analysis image: the raw frame plus the balance shifts, clipped (no film LUT
            // or SCPLut), resampled to 376 px.
            let (mut small, sw, sh) = resample_376(img.w, img.h, |j| (img.data[j] as i64 + b.fin[j % 3]).clamp(0, 4095) as f64);
            // FUGC's second step: the later steps see the analysis image with FUGC applied.
            self.fugc.apply(&mut small, roll.base, b.fin);
            tone::analyse(&self.tone, &small, sw, sh)?
        } else {
            tone::Op::None
        };
        // Falloff only when the scene exposure level (the "sba" pass's) is within the dpi's
        // [exposure_min, exposure_max]; without an SBA result the context's initial 0 applies.
        let level = b.pass_a.map_or(0.0, |a| a.exposure);
        self.pnr.run(img, noise, level);
        self.balance_fugc(img, roll, i);
        if (self.falloff.exposure_min..=self.falloff.exposure_max).contains(&level) {
            self.falloff.apply(&mut img.data, img.w, img.h);
        }
        tone::apply_scaled(&op, img, scale);
        Ok(op)
    }

    /// The balance LUT of frame `i` in place: film LUT (identity) -> SCPLut -> clamp(v + T +
    /// delta), cascaded (the first step of [`Self::render`]; also the neutral picker's values).
    pub fn balance(img: &mut Image12, roll: &RollBalance, i: usize) {
        Self::apply_luts(img, Self::balance_luts(roll, i));
    }

    /// [`Self::balance`] followed by FUGC, as one table per channel (the same integers as two
    /// passes, one lookup per sample).
    pub fn balance_fugc(&self, img: &mut Image12, roll: &RollBalance, i: usize) {
        let mut luts = Self::balance_luts(roll, i);
        let f = self.fugc.luts(roll.base, roll.frames[i].fin);
        for k in 0..3 {
            for v in luts[k].iter_mut() {
                *v = f[k][*v as usize];
            }
        }
        Self::apply_luts(img, luts);
    }

    fn balance_luts(roll: &RollBalance, i: usize) -> Vec<Vec<u16>> {
        let b = &roll.frames[i];
        (0..3)
            .map(|k| (0..4096).map(|v| (roll.lut[k][v] as i64 + b.fin[k]).clamp(0, 4095) as u16).collect())
            .collect()
    }

    fn apply_luts(img: &mut Image12, luts: Vec<Vec<u16>>) {
        for px in img.data.chunks_exact_mut(3) {
            for k in 0..3 {
                px[k] = luts[k][(px[k] as usize).min(4095)];
            }
        }
    }

    /// The ICC chain over a whole image (threads over rows).
    pub fn to_srgb(&self, img: &Image12) -> Vec<u8> {
        self.to_srgb_effect(img, bw::Effect::None)
    }

    /// [`Self::to_srgb`] with a B&W effect between the two profiles.
    pub fn to_srgb_effect(&self, img: &Image12, effect: bw::Effect) -> Vec<u8> {
        let profile = self.effects.profile(effect);
        let mut out = vec![0u8; img.data.len()];
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 16);
        let rows = img.h.div_ceil(threads).max(1);
        std::thread::scope(|s| {
            for (src, dst) in img.data.chunks(rows * img.w * 3).zip(out.chunks_mut(rows * img.w * 3)) {
                s.spawn(move || {
                    for (p, q) in src.chunks_exact(3).zip(dst.chunks_exact_mut(3)) {
                        let v = [p[0], p[1], p[2]];
                        q.copy_from_slice(&match profile {
                            Some(e) => self.icc.pixel_effect(v, e),
                            None => self.icc.pixel(v),
                        });
                    }
                });
            }
        });
        out
    }
}

/// The install under this repository's `original/` (tests skip when absent).
#[cfg(test)]
pub fn test_install() -> Option<std::path::PathBuf> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../original/iso/fx35install");
    let c = data::com_server_dir(&p);
    if c.is_none() {
        eprintln!("skipping: no Kodak install under {}", p.display());
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With the user's install: the SFS grid has full weight at neutral, rpd.pf renders the
    /// 1550 grey aim to a mid sRGB grey, a flat grey frame finds no skin.
    #[test]
    fn install_data() {
        let k = Kodak::bundled().unwrap();
        assert_eq!(k.sba.sfs.weight(24, 41), 100);
        let g = k.icc.pixel([1550; 3]);
        assert!(g.iter().all(|&v| (100..=140).contains(&v)), "{g:?}");
        let small = vec![1550i32; 376 * 251 * 3];
        assert_eq!(flesh::detect(&small, 376, 251, [0; 3], &k.flesh, 0.0).delta, 0);
    }

    /// The default roll analysis keeps the SCPLut identity (v -> v on every band).
    #[test]
    fn scplut_identity_default() {
        let k = Kodak::bundled().unwrap();
        let r = k.analyse_roll(&[], [600, 800, 950], ScpLut::default(), None);
        assert!(r.lut.iter().all(|b| (0..4096).all(|v| b[v] as usize == v)));
        assert!(r.scp.iter().all(|c| (c - 1.0).abs() < 1e-9), "{:?}", r.scp);
    }

    /// Without a DX code the roll has no FOS even with enough frames (Kodak's FOS analyze needs
    /// productCode/genCode in the scene context); with one, FOS runs.
    #[test]
    fn fos_needs_dx_code() {
        let k = Kodak::bundled().unwrap();
        let (w, h) = (360usize, 240usize);
        let frames: Vec<FrameStats> = (0..4u64)
            .map(|f| {
                let data = (0..w * h * 3)
                    .map(|i| {
                        let (x, y, c) = ((i / 3) % w, (i / 3) / w, i % 3);
                        (900 + 300 * c + (x * 7 + y * 13 + f as usize * 31) % 700) as u16
                    })
                    .collect();
                k.frame_stats(&Image12 { w, h, data }).unwrap()
            })
            .collect();
        let base = [600, 800, 950];
        let frames: Vec<&FrameStats> = frames.iter().collect();
        let no_dx = k.analyse_roll(&frames, base, ScpLut::default(), None);
        assert!(no_dx.pass_a.fos.is_none() && no_dx.pass_b.fos.is_none());
        assert!(no_dx.pass_a.fos_error.as_deref().is_some_and(|e| e.contains("DX")));
        let dx = k.analyse_roll(&frames, base, ScpLut::default(), Some((0, 0)));
        assert!(dx.pass_a.fos_error.as_deref().is_none_or(|e| !e.contains("DX")));
    }

    /// The bundle and the user's install (the override) give identical bytes for every file the
    /// renderer reads, and identical rendering of a synthetic roll (all stages, tone on).
    #[test]
    fn bundle_matches_install() {
        let Some(com) = test_install() else { return };
        let inst = data::Source::dir(&com).unwrap();
        let ki = Kodak::from_source(&inst).unwrap();
        let emb = data::Source::embedded();
        let kb = Kodak::from_source(&emb).unwrap();
        let names = inst.seen();
        assert!(names.len() > 10 && names.contains(&data::TABLES_FILE.to_string()), "{names:?}");
        for n in &names {
            assert!(inst.read(n).unwrap() == emb.read(n).unwrap(), "{n} differs");
        }
        let (w, h) = (360usize, 240usize);
        let mk = |k: &Kodak| {
            let mut fr = Vec::new();
            let mut imgs = Vec::new();
            for f in 0..3u64 {
                let data: Vec<u16> = (0..w * h * 3)
                    .map(|i| {
                        let (x, y, c) = ((i / 3) % w, (i / 3) / w, i % 3);
                        (900 + 300 * c + (x * 7 + y * 13 + f as usize * 31) % 700) as u16
                    })
                    .collect();
                let im = Image12 { w, h, data };
                fr.push(k.frame_stats(&im).unwrap());
                imgs.push(im);
            }
            let refs: Vec<&FrameStats> = fr.iter().collect();
            let roll = k.analyse_roll(&refs, [600, 800, 950], ScpLut::Built, Some((0, 0)));
            imgs.iter_mut().enumerate().map(|(i, im)| k.render(im, &roll, i, true).unwrap().0).collect::<Vec<_>>()
        };
        assert!(mk(&ki) == mk(&kb), "bundle and install render differently");
    }

    /// Ansel's picture is the frame in strip order (portrait, both axes reversed), and its block
    /// loop has the block sizes swapped (docs/re/ansel.md §2).
    #[test]
    fn strip_order_and_swapped_blocks() {
        // 3 x 2 landscape, sample = pixel number: out[row][col] = a[h-1-col][w-1-row].
        let a: Vec<i32> = (0..6).flat_map(|p| [p; 3]).collect();
        let (o, w, h) = strip_order(&a, 3, 2);
        assert_eq!((w, h), (2, 3));
        assert_eq!(o.iter().step_by(3).copied().collect::<Vec<_>>(), [5, 2, 4, 1, 3, 0]);

        // 40 x 48 picture: bh = 2, bw = 1, so each block is 1 row of 2 columns from its origin
        // (left = 2, top = 0). R = 10 x + y gives a block mean of 10 x0 + 5 + y0 (hand-computed).
        let (w, h) = (40usize, 48usize);
        let img: Vec<i32> = (0..w * h * 3).map(|i| if i % 3 == 0 { (10 * ((i / 3) % w) + (i / 3) / w) as i32 } else { 0 }).collect();
        let p = sba::blocks(&img, w, h).unwrap();
        assert_eq!(p[0][0], 25);
        assert_eq!(p[0][35], 10 * 37 + 5);
        assert_eq!(p[0][23 * 36 + 35], 10 * 37 + 5 + 46);

        // A frame's stats see the strip-order picture: its first sample is our bottom-right corner.
        let k = Kodak::bundled().unwrap();
        let (w, h) = (360usize, 240usize);
        let data = (0..w * h * 3).map(|i| if i % 3 == 0 { (3 * ((i / 3) % w) + (i / 3) / w) as u16 } else { 1000 }).collect();
        let s = k.frame_stats(&Image12 { w, h, data }).unwrap();
        assert!(s.sw < s.sh && s.sh == ANALYSIS_SIZE, "{} x {}", s.sw, s.sh);
        assert!(s.small[0] > 1200 && s.small[s.small.len() - 3] < 100);
    }

    /// Our balance against Kodak's own on the same scan (run 6: PSI's saved pictures and the raw
    /// stream they were made from; docs/re/ansel.md §13). `KODAK`: the shifts solved from PSI's
    /// files. The frames' 376-px analysis images come from `work/nb` (not in the repo).
    #[test]
    fn balance_matches_kodak_run6() {
        const KODAK: [[i64; 3]; 4] = [[186, -198, -343], [162, -222, -367], [510, 119, -28], [416, 29, -114]];
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../work/nb/run6_analysis.bin");
        let Ok(raw) = std::fs::read(&p) else {
            eprintln!("skipped: no {}", p.display());
            return;
        };
        let k = Kodak::bundled().unwrap();
        let (w, h) = (ANALYSIS_SIZE, 251);
        assert_eq!(raw.len(), w * h * 6 * KODAK.len());
        let frames: Vec<FrameStats> = raw
            .chunks_exact(w * h * 6)
            .map(|b| k.frame_stats(&Image12 { w, h, data: crate::bytes::u16s_from_le(b) }).unwrap())
            .collect();
        let refs: Vec<&FrameStats> = frames.iter().collect();
        let r = k.analyse_roll(&refs, [420, 871, 950], ScpLut::default(), None);
        for (f, want) in r.frames.iter().zip(KODAK) {
            let d: [i64; 3] = std::array::from_fn(|c| f.fin[c] - want[c]);
            // Moving the crop by a few lines alone changes the level by this much; the colour
            // (the difference between the channels) hardly moves.
            assert!(d.iter().all(|v| v.abs() <= 12), "{:?} against {want:?}", f.fin);
            assert!(d.iter().max().unwrap() - d.iter().min().unwrap() <= 5, "{:?} against {want:?}", f.fin);
        }
    }

    /// The table file round-trips through its text form.
    #[test]
    fn tables_round_trip() {
        let t = data::Tables {
            mode1: std::array::from_fn(|i| (i * 3001) as u16),
            weight: (0..features::NB).map(|i| (i as i64 % 256 - 128) as i8).collect(),
            mask: (0..features::NB).map(|i| (i as u32).wrapping_mul(2654435761)).collect(),
        };
        assert_eq!(data::Tables::parse(&t.to_text()).unwrap(), t);
        assert!(data::Tables::parse("repak-lab kodak tables v1\n[mode1 u16 22]\n1 2\n").is_err());
        if let Some(com) = test_install() {
            assert_eq!(data::Source::dir(&com).unwrap().tables().unwrap(), data::Source::embedded().tables().unwrap());
        }
    }
}
