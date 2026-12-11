//! Colour-negative positive after the original software's own colour path for the F-135 line
//! (TLB `CiPicture` → `CiConfigColorKodak`; the decode in our words is
//! `docs/re/scanner-control.md` §9.5), plus our display step. Pure computation: no USB, no
//! files.
//!
//! TLB's part, in order:
//! 1. [`correct14`]: the scan-line correction as TLB's line reader does it: (raw − dark) ×
//!    (bright >> 2) >> 16, clamped to 14 bits (0..=16383).
//! 2. [`density_lut`]: the default colour LUT, entry\[i\] = trunc(3500 × log10(16383 / i)),
//!    entry\[0\] = 16383, indexed by the 14-bit value.
//! 3. [`NegMatrix::apply`]: the unit's 3 × 10 matrix (calibration EEPROM section A +0x26), a
//!    second-order polynomial in the three densities, + 0.5, clamped to 0..=4095: a 12-bit
//!    output per channel.
//!
//! What TLB does after that (Kodak's Ansel scene balance and ICC profiles) is not decoded and
//! not reproduced. [`Display`] is ours: the 12-bit output still carries the film-base density
//! the matrix constants put back, so a viewable positive needs the film base removed; we
//! subtract the 12-bit value of the film base per channel and scale all three channels by the
//! same span (no per-channel stretch).
//!
//! Per film colour ([`Path`], [`Render`]): B&W and B&W C41 take the same path (TLB uses the
//! NegMatrix for them too) and then one grey value; positive film is shown as linear
//! transmission (ours): TLB's positive path (its LUT, the PosMatrix, then Kodak's `ColRev`
//! kernel) is not decoded.

/// Largest corrected value TLB's line reader passes on (14 bits; MMX clamp constant 0xC000).
pub const X_MAX: u16 = 0x3FFF;
/// Entries of the density LUT.
pub const LUT_LEN: usize = X_MAX as usize + 1;
/// `CiConfigColorKodak` +0x20, set to 0xDAC by the constructor: counts per density decade.
pub const LUT_K: f64 = 3500.0;
/// The LUT builder's multiplier (f64 at TLB 0x1005cab0), 1 / 16383.
const LUT_SCALE: f64 = 6.103888176768602e-05;
/// Upper clamp of the matrix output (f32 at TLB 0x1005ca98).
pub const OUT_MAX: u16 = 4095;

/// One corrected sample as TLB's line reader computes it (`CiList::sub_100246d0`): saturating
/// raw − dark, times the 16.16 bright gain shifted right by 2 (a 16-bit multiplier,
/// `pmulhuw`), high 16 bits, clamped to [`X_MAX`]. TLB's black-level leak term is not applied
/// (as in `session::scan::correct`). Equal to TLB's for gains within its 0x3FFFF clamp.
pub fn correct14(raw: u16, dark: u16, bright: u32) -> u16 {
    let g = (bright >> 2).min(0xFFFF);
    let v = (raw.saturating_sub(dark) as u32 * g) >> 16;
    v.min(X_MAX as u32) as u16
}

/// TLB's default colour-negative LUT (`CiConfigColorKodak::sub_1000dfc0`): entry 0 = 16383,
/// entry i = trunc(−3500 × log10(i × (1/16383))). Higher value = denser negative.
pub fn density_lut() -> Vec<u16> {
    let mut t = vec![0u16; LUT_LEN];
    t[0] = X_MAX;
    for (i, e) in t.iter_mut().enumerate().skip(1) {
        let d = -LUT_K * (i as f64 * LUT_SCALE).log10();
        *e = d as i32 as u16;
    }
    t
}

/// The unit's colour-negative matrix, row k = output channel k (R, G, B), columns
/// `{R, G, B, R², G², B², RG, RB, GB, constant}` applied to densities.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NegMatrix(pub [[f32; 10]; 3]);

impl NegMatrix {
    /// Field offset in calibration-EEPROM section A (header included).
    pub const OFFSET: usize = 0x26;
    pub const ZERO: NegMatrix = NegMatrix([[0.0; 10]; 3]);

    /// From section A as read (header included); `None` if too short.
    pub fn from_section_a(raw: &[u8]) -> Option<NegMatrix> {
        let b = raw.get(Self::OFFSET..Self::OFFSET + 120)?;
        let mut m = [[0f32; 10]; 3];
        for (i, x) in b.chunks_exact(4).enumerate() {
            m[i / 10][i % 10] = f32::from_le_bytes([x[0], x[1], x[2], x[3]]);
        }
        Some(NegMatrix(m))
    }

    /// Text form saved with a scan (`negmatrix.txt`): `#` comment lines, then three rows of
    /// ten values that read back to the same f32.
    pub fn to_text(&self) -> String {
        let mut s = String::from(
            "# NegMatrix (calibration EEPROM section A +0x26), rows R G B; columns R G B R2 G2 B2 RG RB GB const\n",
        );
        for row in &self.0 {
            let v: Vec<String> = row.iter().map(|x| format!("{x:?}")).collect();
            s.push_str(&v.join(" "));
            s.push('\n');
        }
        s
    }

    pub fn from_text(t: &str) -> Result<NegMatrix, String> {
        let v: Vec<f32> = t
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .flat_map(str::split_whitespace)
            .map(|w| w.parse::<f32>().map_err(|e| format!("{w}: {e}")))
            .collect::<Result<_, _>>()?;
        if v.len() != 30 {
            return Err(format!("{} values, expected 30", v.len()));
        }
        Ok(NegMatrix(std::array::from_fn(|k| {
            std::array::from_fn(|j| v[k * 10 + j])
        })))
    }

    /// `CiConfigColorKodak::bReadMatrix_3x10_2` (1000d880) for one pixel of densities
    /// (a, b, c) = (R, G, B): out_k = m0 a + m1 b + m2 c + m3 a² + m4 b² + m5 c² + m6 ab +
    /// m7 ac + m8 bc + m9 + 0.5, rounded to f32, clamped to 0..=4095, truncated. As in TLB,
    /// c², ab, ac and bc are rounded to f32 first; the sum runs in that order.
    pub fn apply(&self, d: [u16; 3]) -> [u16; 3] {
        let (a, b, c) = (d[0] as f64, d[1] as f64, d[2] as f64);
        let (aa, bb) = (a * a, b * b);
        let f = |x: f64| x as f32 as f64;
        let (cc, ab, ac, bc) = (f(c * c), f(a * b), f(a * c), f(b * c));
        std::array::from_fn(|k| {
            let m = self.0[k].map(|x| x as f64);
            let s = a * m[0] + b * m[1] + c * m[2] + aa * m[3] + bb * m[4] + cc * m[5]
                + ab * m[6]
                + ac * m[7]
                + bc * m[8]
                + m[9]
                + 0.5;
            let v = s as f32;
            if v.is_nan() || v <= 0.0 {
                0
            } else if v > OUT_MAX as f32 {
                OUT_MAX
            } else {
                v as u16
            }
        })
    }
}

/// TLB's colour-negative path from 14-bit corrected values to its 12-bit output.
pub struct Kodak {
    lut: Vec<u16>,
    pub matrix: NegMatrix,
}

impl Kodak {
    pub fn new(matrix: NegMatrix) -> Kodak {
        Kodak {
            lut: density_lut(),
            matrix,
        }
    }

    /// Densities (LUT) of one pixel.
    pub fn density(&self, x14: [u16; 3]) -> [u16; 3] {
        x14.map(|x| self.lut[x.min(X_MAX) as usize])
    }

    /// 12-bit output of one pixel of 14-bit corrected values.
    pub fn pixel(&self, x14: [u16; 3]) -> [u16; 3] {
        self.matrix.apply(self.density(x14))
    }
}

/// Our display step on TLB's 12-bit output (not the original's): x_k = (out_k − base_k) /
/// span, clamped to 0..=1, where base = the 12-bit output of the film base and span is one
/// value for all three channels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Display {
    /// Film base, 14-bit corrected values per channel (the 99.5th percentile per channel:
    /// clear film between frames is the brightest part of a negative).
    pub base_x14: [u16; 3],
    /// TLB's 12-bit output for [`Self::base_x14`].
    pub base: [u16; 3],
    /// 99.5th percentile of out − base over all samples and channels together.
    pub span: f32,
    /// The same percentile per channel (measured for every film; used by [`Path::Ecn2`]).
    pub spans: [f32; 3],
    /// Per-channel factor on the display value: 1 except for [`Path::Ecn2`]'s roll balance
    /// ([`crate::ecn2::balance_gains`]). Ours.
    pub gain: [f32; 3],
}

/// Percentile rank used for the film base and the span.
pub const PERCENTILE: f64 = 0.995;

fn percentile(hist: &[u64], q: f64) -> usize {
    let total: u64 = hist.iter().sum();
    let want = (total as f64 * q) as u64;
    let mut acc = 0;
    for (i, n) in hist.iter().enumerate() {
        acc += n;
        if acc > want {
            return i;
        }
    }
    hist.len().saturating_sub(1)
}

impl Display {
    /// From sampled pixels of 14-bit corrected values (e.g. every 8th line, every 4th pixel).
    pub fn fit(k: &Kodak, samples: &[[u16; 3]]) -> Display {
        let mut h = vec![vec![0u64; LUT_LEN]; 3];
        for s in samples {
            for c in 0..3 {
                h[c][s[c].min(X_MAX) as usize] += 1;
            }
        }
        let base_x14: [u16; 3] = std::array::from_fn(|c| percentile(&h[c], PERCENTILE) as u16);
        let base = k.pixel(base_x14);
        let mut dh = vec![0u64; OUT_MAX as usize + 1];
        let mut ch = vec![vec![0u64; OUT_MAX as usize + 1]; 3];
        for s in samples {
            let o = k.pixel(*s);
            for c in 0..3 {
                let d = o[c].saturating_sub(base[c]) as usize;
                dh[d] += 1;
                ch[c][d] += 1;
            }
        }
        let span = (percentile(&dh, PERCENTILE) as f32).max(1.0);
        let spans = std::array::from_fn(|c| (percentile(&ch[c], PERCENTILE) as f32).max(1.0));
        Display {
            base_x14,
            base,
            span,
            spans,
            gain: [1.0; 3],
        }
    }

    /// Display value 0..=1 of a 12-bit output pixel (linear in density). With the gains at 1
    /// (every film but ECN-2) the result is exactly the common-span value.
    pub fn x(&self, out: [u16; 3]) -> [f32; 3] {
        std::array::from_fn(|c| ((out[c] as f32 - self.base[c] as f32) / self.span * self.gain[c]).clamp(0.0, 1.0))
    }
}

/// The 14-bit corrected value of the open gate: the bright table brings it to 64000 counts,
/// TLB's line reader keeps 14 bits (64000 / 4).
pub const OPEN_GATE_X14: f32 = 16000.0;

/// Which output a film colour gets (ours after TLB's steps 1-2; see the module text).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    /// Colour negative: LUT, NegMatrix, [`Display`].
    Negative,
    /// B&W and B&W C41: as colour negative (TLB uses the NegMatrix for them too, jump table at
    /// 1000dbd8), then one grey value, the mean of the three display values. TLB's B&W effect
    /// stage is not decoded.
    Grey,
    /// Positive (slide): linear transmission, corrected value / [`OPEN_GATE_X14`], no
    /// inversion. TLB's own positive path (its +0x44 LUT, the PosMatrix, then the PakonIma
    /// `ColRev` kernel, a proprietary Kodak DLL) is **not decoded and not reproduced**.
    Slide,
    /// ECN-2 colour negative (ours, docs/design/ecn2.md §3): as [`Path::Negative`], then each
    /// channel scaled to its own span ([`Display::gain`]), which balances the roll whatever light
    /// the stock was shot in. Kodak's rendering treats it as [`Path::Negative`].
    Ecn2,
}

impl Path {
    pub fn of(film: crate::session::mode::FilmType) -> Path {
        use crate::session::mode::FilmType as F;
        match film {
            F::Negative => Path::Negative,
            F::Positive => Path::Slide,
            F::Bw | F::BwC41 => Path::Grey,
            F::Ecn2 => Path::Ecn2,
        }
    }

    /// Colour negative of either process: Kodak's colour-negative rendering applies.
    pub fn colour_negative(self) -> bool {
        matches!(self, Path::Negative | Path::Ecn2)
    }

    /// One line for the scan's and the `frames` command's logs.
    pub fn describe(self) -> &'static str {
        match self {
            Path::Ecn2 => "TLB colour-negative path (14-bit correction, density LUT, NegMatrix, 12 bits), then our display step with each channel fitted to its own span (ECN-2 roll balance, ours)",
            Path::Negative => "TLB colour-negative path (14-bit correction, density LUT, NegMatrix, 12 bits), then our display step",
            Path::Grey => "TLB path as colour negative (TLB uses the NegMatrix for B&W too), then our display step and one grey value (mean of R, G, B); TLB's B&W effect stage is not decoded",
            Path::Slide => "positive film: ours, linear transmission (14-bit corrected / 16000, no inversion); TLB's positive path (PosMatrix, then Kodak's ColRev kernel) is not decoded and not reproduced",
        }
    }
}

/// A film colour's display transform from 14-bit corrected pixels to display values 0..=1.
pub struct Render {
    pub path: Path,
    pub kodak: Kodak,
    /// Fitted for [`Path::Negative`] and [`Path::Grey`]; `None` for [`Path::Slide`].
    pub display: Option<Display>,
}

impl Render {
    /// Fits the display step (if the path has one) on sampled 14-bit pixels.
    pub fn fit(path: Path, matrix: NegMatrix, samples: &[[u16; 3]]) -> Render {
        let kodak = Kodak::new(matrix);
        let display = (path != Path::Slide).then(|| {
            let mut d = Display::fit(&kodak, samples);
            if path == Path::Ecn2 {
                d.gain = crate::ecn2::balance_gains(d.span, d.spans);
            }
            d
        });
        Render {
            path,
            kodak,
            display,
        }
    }

    /// Display value 0..=1 per channel of one pixel of 14-bit corrected values.
    pub fn x(&self, x14: [u16; 3]) -> [f32; 3] {
        match (&self.display, self.path) {
            (Some(d), Path::Grey) => {
                let v = d.x(self.kodak.pixel(x14));
                [(v[0] + v[1] + v[2]) / 3.0; 3]
            }
            (Some(d), _) => d.x(self.kodak.pixel(x14)),
            (None, _) => x14.map(|v| (v as f32 / OPEN_GATE_X14).clamp(0.0, 1.0)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This unit's NegMatrix (work/eeprom-backup, section A +0x26), printed as f64.
    #[allow(clippy::excessive_precision)]
    fn ours() -> NegMatrix {
        NegMatrix([
            [
                0.2966002821922302, -0.011869487352669239, 0.006128006149083376,
                -2.7798000701295678e-06, -5.374000124902523e-07, -3.109400040557375e-06,
                1.1319999657644075e-06, -2.8716999622702133e-06, 5.579299795499537e-06,
                176.0628204345703,
            ],
            [
                0.009585444815456867, 0.2988695204257965, -0.018031280487775803,
                -3.750000132640707e-08, -1.3356000181374839e-06, -2.4639000457682414e-06,
                -1.828600034059491e-06, -1.5322000308515271e-06, 7.687700417591259e-06,
                456.56488037109375,
            ],
            [
                0.0074186064302921295, -0.03174024447798729, 0.32216358184814453,
                -1.1432999826865853e-06, 2.027529990300536e-05, 2.462210068188142e-05,
                -6.348000169964507e-07, 4.098000090380083e-07, -4.646070010494441e-05,
                649.7752075195312,
            ],
        ])
    }

    /// The LUT, the matrix and the display step on known values: the LUT follows
    /// 3500 log10(16383 / i); the matrix's constants come out for zero density and the
    /// polynomial for a grey patch; the text form reads back exactly; equal densities above
    /// the film base display equal in all three channels only through the common span.
    #[test]
    fn tlb_colour_path() {
        let lut = density_lut();
        assert_eq!((lut[0], lut[16383], lut[1]), (16383, 0, 14750));
        assert_eq!(lut[1638], 3500); // one decade: 3500 × log10(10.0018)
        assert_eq!(correct14(1000 + 32000, 1000, 2 << 16), 16000);
        assert_eq!(correct14(60000, 0, 0x3FFFF), X_MAX);

        let m = ours();
        assert_eq!(NegMatrix::from_text(&m.to_text()).unwrap(), m);
        // Zero density: constants + 0.5, truncated.
        assert_eq!(m.apply([0, 0, 0]), [176, 457, 650]);
        // A grey density of 1000 counts in every channel.
        let d = 1000.0f64;
        let want: [u16; 3] = std::array::from_fn(|k| {
            let r = m.0[k].map(|x| x as f64);
            let s = d * (r[0] + r[1] + r[2]) + d * d * (r[3] + r[4] + r[5] + r[6] + r[7] + r[8]) + r[9];
            (s + 0.5) as u16
        });
        let got = m.apply([1000; 3]);
        assert!((0..3).all(|k| got[k].abs_diff(want[k]) <= 1), "{got:?} {want:?}");
        assert_eq!(m.apply([16383; 3]), [OUT_MAX; 3]); // clamped

        // Display: a film base and a darker-than-base patch; the span is common.
        let k = Kodak::new(m);
        let mut s = vec![[14500u16, 14500, 14500]; 400];
        s.extend(vec![[1450u16, 1450, 1450]; 9600]);
        let disp = Display::fit(&k, &s);
        assert_eq!(disp.base_x14, [14500; 3]);
        let x = disp.x(k.pixel([1450; 3]));
        assert!(x.iter().all(|&v| v > 0.9), "{x:?}");
        assert_eq!(disp.x(k.pixel([14500; 3])), [0.0; 3]);
    }

    /// ECN-2 on a synthetic strip: film base and the gains' neutral case, then a roll with a
    /// blue cast (a tungsten stock in daylight: the blue channel denser) that the C-41 path
    /// shows and the ECN-2 path balances; the C-41 display is untouched by the gains.
    #[test]
    fn ecn2_roll_balance() {
        let m = ours();
        let base = [14500u16, 14500, 14500];
        let mut grey = vec![base; 400];
        grey.extend(vec![[1450u16, 1450, 1450]; 9600]);
        // Neutral roll: base displays black; the patch displays alike in all channels.
        let r = Render::fit(Path::Ecn2, m, &grey);
        assert_eq!(r.x(base), [0.0; 3]);
        let n = Render::fit(Path::Negative, m, &grey);
        let xe = r.x([1450; 3]);
        assert!((0..3).all(|c| (xe[c] - xe[0]).abs() < 0.02), "{xe:?}");
        assert_eq!(n.display.unwrap().gain, [1.0; 3]);
        // Blue cast in the pictures (the base unchanged): blue densities above the base 1.4 times
        // red's and green's, a mid-grey patch (0.5 D) and a dense one (1.0 D).
        let t = |d: f64| (14500.0 / 10f64.powf(d)) as u16;
        let mid = [t(0.5), t(0.5), t(0.7)];
        let mut cast = vec![base; 400];
        cast.extend(vec![mid; 9000]);
        cast.extend(vec![[t(1.0), t(1.0), t(1.4)]; 600]);
        let (e, c) = (Render::fit(Path::Ecn2, m, &cast), Render::fit(Path::Negative, m, &cast));
        let (pe, pc) = (e.x(mid), c.x(mid));
        let spread = |p: [f32; 3]| p.iter().cloned().fold(f32::MIN, f32::max) - p.iter().cloned().fold(f32::MAX, f32::min);
        assert!(spread(pe) < 0.03 && spread(pc) > 0.1, "ecn2 {pe:?} c41 {pc:?}");
    }

    /// Section A as stored: the matrix at +0x26 parses from the bytes.
    #[test]
    fn neg_matrix_from_section_a() {
        let m = ours();
        let mut a = vec![0u8; 0x18E];
        for (i, v) in m.0.iter().flatten().enumerate() {
            a[NegMatrix::OFFSET + 4 * i..NegMatrix::OFFSET + 4 * i + 4].copy_from_slice(&v.to_le_bytes());
        }
        assert_eq!(NegMatrix::from_section_a(&a), Some(m));
        assert_eq!(NegMatrix::from_section_a(&a[..0x40]), None);
    }
}
