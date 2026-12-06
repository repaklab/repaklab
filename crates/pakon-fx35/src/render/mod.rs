//! Kodak-style rendering of colour negatives: our own implementation of the original software's
//! Ansel "CN-Enhanced" path after TLB's 12-bit planes (`crate::colour`), from the decoded rules
//! in `docs/re/ansel.md` (overview in `docs/design/session.md` §12). Kodak's data files (SBA
//! model, SFS table, dpi parameter files, flesh tables, ICC profiles) and a few integer tables of
//! the user's `PakonIMAu.dll` are read at run time from the user's own install; nothing Kodak is
//! embedded or executed.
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
//! Not reproduced: pyramid noise reduction (PNR, not decoded), the splice-column crop of the
//! SBA statistics, and KCMS's exact interpolation (see [`icc`]).

pub mod data;
pub mod falloff;
pub mod features;
pub mod flesh;
pub mod fos;
pub mod icc;
pub mod pcode;
pub mod sba;
pub mod sfs;
pub mod tone;

use std::path::{Path, PathBuf};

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
    let (w, h) = (img.w, img.h);
    let long = w.max(h);
    if long == ANALYSIS_SIZE {
        return (img.data.iter().map(|&v| v as i32).collect(), w, h);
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
                tmp[(y * w2 + j) * 3 + c] =
                    img.data[(y * w + x0) * 3 + c] as f64 * (1.0 - f) + img.data[(y * w + x1) * 3 + c] as f64 * f;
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

/// Everything read from the user's install.
pub struct Kodak {
    pub com: PathBuf,
    pub sba: sba::Sba,
    pub flesh: flesh::Params,
    pub falloff: falloff::Falloff,
    pub icc: icc::Chain,
    pub tone: tone::Params,
}

/// What the roll analysis keeps of one frame.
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
    pub flesh: flesh::Result_,
    /// T + flesh delta: the shifts applied after the SCPLut.
    pub fin: [i64; 3],
}

/// The SCPLut table the balance uses (docs/re/ansel.md §8, §13).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScpLut {
    /// The SCPLut's initial identity table, FOS still used by both SBA passes. Default because
    /// it is what Kodak's own output of the same film shows (no SCPLut slope in its pixels,
    /// best match of all variants); which code path keeps Kodak's table at identity is NOT
    /// decoded (a failed order analysis does not explain it: §13).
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
    /// Loads the install (`dir`: the `F-X35 COM SERVER` directory or a directory above it).
    pub fn load(dir: &Path) -> Result<Kodak> {
        let com = data::com_server_dir(dir)
            .ok_or_else(|| format!("{}: no Kodak install (F-X35 COM SERVER with anselinstalldir) found", dir.display()))?;
        let dll = data::Pe::read_file(&com.join("PakonIMAu.dll"))?;
        let digest = {
            use sha2::Digest;
            let d = sha2::Sha256::digest(dll.bytes());
            d.iter().map(|b| format!("{b:02x}")).collect::<String>()
        };
        if digest != sba::DLL_SHA256 {
            return Err(format!("PakonIMAu.dll sha256 {digest}: not the known build (its tables are read at fixed addresses)"));
        }
        Ok(Kodak {
            sba: sba::Sba::load(&com, &dll)?,
            flesh: flesh::Params::load(&com)?,
            falloff: falloff::Falloff::load(&com)?,
            icc: icc::Chain::load(&com)?,
            tone: tone::Params::load(&com)?,
            com,
        })
    }

    /// Per-frame statistics for the roll analysis (block planes, feature runs, analysis image).
    pub fn frame_stats(&self, img: &Image12) -> Result<FrameStats> {
        let planes = sba::blocks(&img.data, img.w, img.h)?;
        let a = self.sba.analyse_frame(planes)?;
        let (small, sw, sh) = analysis_image(img);
        Ok(FrameStats { sba: a, small, sw, sh })
    }

    /// The roll's balance from all frames' statistics (scene order) and the film base `base`
    /// (TLB's 12-bit output of the film base).
    pub fn analyse_roll(&self, frames: &[FrameStats], base: [i64; 3], scp_lut: ScpLut) -> RollBalance {
        let an: Vec<&sba::FrameAnalysis> = frames.iter().map(|f| &f.sba).collect();
        let pass_a = self.sba.pass_refs(&an, base);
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
        let pass_b = self.sba.pass_refs(&an, base2);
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
                    flesh::Result_::default()
                };
                FrameBalance { pass_a: a, pass_b: b, t, flesh: fl, fin: t.map(|x| x + fl.delta) }
            })
            .collect();
        RollBalance { base, pass_a, pass_b, scp, lut, frames: fb }
    }

    /// Renders one frame in place to 8-bit sRGB (interleaved RGB, same size): balance LUT,
    /// falloff, tone stage (only with `with_tone`), ICC chain.
    ///
    /// The tone stage is opt-in: compared with Kodak's own saved output of the same film
    /// (docs/re/ansel.md §11, "Ground truth"), our CNA/DRA/CITRAS curves diverge (light side
    /// expanded up to 1.8x, shadows lifted), while Kodak's low-pass transfer is close to linear;
    /// without the stage our output is closer to Kodak's.
    pub fn render(&self, img: &mut Image12, roll: &RollBalance, i: usize, with_tone: bool) -> Result<(Vec<u8>, tone::Op)> {
        let b = &roll.frames[i];
        let op = if with_tone {
            // Tone analysis image: the raw frame plus the balance shifts, clipped (no film LUT
            // or SCPLut), resampled to 376 px.
            let shifted = Image12 {
                w: img.w,
                h: img.h,
                data: img.data.iter().enumerate().map(|(j, &v)| (v as i64 + b.fin[j % 3]).clamp(0, 4095) as u16).collect(),
            };
            let (small, sw, sh) = analysis_image(&shifted);
            drop(shifted);
            tone::analyse(&self.tone, &small, sw, sh)?
        } else {
            tone::Op::None
        };
        // Balance LUT: film LUT (identity) -> SCPLut -> clamp(v + T + delta), cascaded.
        let luts: Vec<Vec<u16>> = (0..3)
            .map(|k| (0..4096).map(|v| (roll.lut[k][v] as i64 + b.fin[k]).clamp(0, 4095) as u16).collect())
            .collect();
        for px in img.data.chunks_exact_mut(3) {
            for k in 0..3 {
                px[k] = luts[k][(px[k] as usize).min(4095)];
            }
        }
        // Falloff only when the scene exposure level (the "sba" pass's) is within the dpi's
        // [exposure_min, exposure_max]; without an SBA result the context's initial 0 applies.
        let level = b.pass_a.map_or(0.0, |a| a.exposure);
        if (self.falloff.exposure_min..=self.falloff.exposure_max).contains(&level) {
            self.falloff.apply(&mut img.data, img.w, img.h);
        }
        tone::apply(&op, img);
        Ok((self.to_srgb(img), op))
    }

    /// The ICC chain over a whole image (threads over rows).
    pub fn to_srgb(&self, img: &Image12) -> Vec<u8> {
        let mut out = vec![0u8; img.data.len()];
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 16);
        let rows = img.h.div_ceil(threads).max(1);
        std::thread::scope(|s| {
            for (src, dst) in img.data.chunks(rows * img.w * 3).zip(out.chunks_mut(rows * img.w * 3)) {
                s.spawn(move || {
                    for (p, q) in src.chunks_exact(3).zip(dst.chunks_exact_mut(3)) {
                        q.copy_from_slice(&self.icc.pixel([p[0], p[1], p[2]]));
                    }
                });
            }
        });
        out
    }
}

/// The install under this repository's `original/` (tests skip when absent).
#[cfg(test)]
pub fn test_install() -> Option<PathBuf> {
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
        let Some(com) = test_install() else { return };
        let k = Kodak::load(&com).unwrap();
        assert_eq!(k.sba.sfs.weight(24, 41), 100);
        let g = k.icc.pixel([1550; 3]);
        assert!(g.iter().all(|&v| (100..=140).contains(&v)), "{g:?}");
        let small = vec![1550i32; 376 * 251 * 3];
        assert_eq!(flesh::detect(&small, 376, 251, [0; 3], &k.flesh, 0.0).delta, 0);
    }

    /// The default roll analysis keeps the SCPLut identity (v -> v on every band).
    #[test]
    fn scplut_identity_default() {
        let Some(com) = test_install() else { return };
        let k = Kodak::load(&com).unwrap();
        let r = k.analyse_roll(&[], [600, 800, 950], ScpLut::default());
        assert!(r.lut.iter().all(|b| (0..4096).all(|v| b[v] as usize == v)));
        assert!(r.scp.iter().all(|c| (c - 1.0).abs() < 1e-9), "{:?}", r.scp);
    }
}
