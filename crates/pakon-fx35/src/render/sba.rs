//! Ansel's colour-negative scene balance (SBA) for a roll, as TLB's default path runs it: pass A
//! (feature engine mode 1, FOS, mode 2 with the pcode model, SFS colour, shift conversion),
//! the SCPLut built from the FOS illuminant line, pass B ("afterSCPLutSba": the same on the raw
//! blocks with the scene Dmin mapped through the SCPLut), then setShifts (neutral of pass A
//! through the SCPLut, colour of pass B). Our own code from `docs/re/ansel.md` §2-§8; data
//! read from the user's install at run time.

use std::path::Path;

use super::data::{Dpi, Pe};
use super::features::{self, NB, Tabs};
use super::fos;
use super::pcode::Pcode;
use super::sfs::Sfs;
use super::{GM_D, ILL_D, N_D, Result, cdiv, rdiv, rot, rot_div};

/// Known `PakonIMAu.dll` build (sha256): the table addresses below belong to it.
pub const DLL_SHA256: &str = "0ede8d9813af4ee95dddd85e5adc495a27f014a8fd4817cfbc3b3b1e107f511f";
/// Mode-1 feature table (22 words) in that build.
const MODE1_TABLE_VA: u64 = 0x1069_d0f0;
/// Weight bytes and region masks for orientation "unknown" (TLB's path never sets one).
const TABS_UNKNOWN_VA: (u64, u64) = (0x105a_9b90, 0x1069_f320);
/// Film-info orientation byte on TLB's path (no "orientation" key: unknown).
const ORIENT: i64 = -2;

/// 1/√2, 1/√6, 1/√3, 2/√6 as Kodak stores them (doubles).
pub const C28: f64 = 0.7071067623730956;
pub const C30: f64 = 0.40824829759439285;
pub const C38: f64 = 0.5773502717125849;
pub const C40: f64 = 0.8164965951887857;
const SQ3F: f64 = 1.7320508;
const MILLI: f64 = 0.001f32 as f64;

/// Shift conversion parameters (the sba dpi's fpa, neu, neo, fpo, pcls, cmm and the neutral
/// constraint, `docs/re/ansel.md` §7).
#[derive(Debug, Clone)]
pub struct ShiftParams {
    pub fpo: [i64; 3],
    pub fpa: [i64; 3],
    pub neu: [i64; 3],
    pub neo: [i64; 3],
    pub pcls: i64,
    pub cmm: i64,
    pub lo: i64,
    pub hi: i64,
    pub p35: i64,
}

impl ShiftParams {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        fpo: [i64; 3],
        fpa: [i64; 3],
        neu: [i64; 3],
        neo: [i64; 3],
        pcls: i64,
        cmm: i64,
        button: i64,
        nbp: i64,
        under: f64,
        over: f64,
    ) -> ShiftParams {
        let v = nbp * N_D;
        ShiftParams {
            fpo,
            fpa,
            neu,
            neo,
            pcls,
            cmm,
            lo: (button as f64 * under) as i64,
            hi: (button as f64 * over) as i64,
            p35: cdiv(v + if v >= 0 { 50000 } else { -50000 }, 100000),
        }
    }
}

fn rotf(t: [i64; 3]) -> (f64, f64, f64) {
    let (a, b, c) = (t[0] as f64, t[1] as f64, t[2] as f64);
    ((c + b + a) * C38, ((b + b) - a - c) * C30, (c - a) * C28)
}

fn slopes(s: [i64; 3]) -> (f64, f64, f64) {
    let sn = (s[1] + s[0] + s[2]) as f64 * MILLI * (1.0 / 3.0);
    (sn, (s[1] as f64 * MILLI - sn) * C28, (s[2] as f64 * MILLI - s[0] as f64 * MILLI) * C30)
}

/// The balance point (N, GM, ILL) to per-channel shifts (neutral and colour mode 0, as on TLB's
/// path). Returns (balance RGB, shifts).
pub fn preference(sba: [i64; 3], p: &ShiftParams) -> ([i64; 3], [i64; 3]) {
    let (an, agm, aill) = rotf(p.fpo);
    let ns = sba[0] as f64;
    let (cg, ci) = (sba[1] as f64, sba[2] as f64);
    let (dgm, dill) = (cg - agm, ci - aill);
    let d = p.pcls as f64 + ns - an;
    let (sn, sg, si) = slopes(if d <= 0.0 { p.neu } else { p.neo });
    let (bn, bgm, bill) = rotf(p.fpa);
    let k = p.cmm as f64 * MILLI;
    let idd = d as i64 as f64;
    let x = sn * idd + bn + an;
    let ygm = (dgm as i64 as f64) * k + idd * sg + bgm + agm;
    let yill = (dill as i64 as f64) * k + idd * si + bill + aill;
    let mut e = p.p35 as f64 - (x - p.pcls as f64);
    if e < p.lo as f64 || e.is_nan() {
        e = p.lo as f64;
    } else if e > p.hi as f64 {
        e = p.hi as f64;
    }
    let inv = |n: f64, g: f64, i: f64| {
        let n = n * C38;
        [(n - g * C30 - i * C28) as i64, (g * C40 + n) as i64, (n - g * C30 + i * C28) as i64]
    };
    (inv(p.p35 as f64 - e, ygm, yill), inv(e, -ygm, -yill))
}

/// SCPLut parameters (`SCPLut/SCPLut-scanner-prod-gen-default-default-default.dpi`).
#[derive(Debug, Clone)]
pub struct ScpParams {
    pub use_scp: bool,
    pub proportional: f64,
    pub threshold: f64,
    pub visual: bool,
    pub modify_dmin: bool,
}

/// The SCPLut (zero pivot) from the FOS gm/ill slopes: 3 × 4096 table and the slopes c_k.
pub fn scplut(gm_slope: i64, ill_slope: i64, p: &ScpParams) -> (Vec<[u16; 4096]>, [f64; 3]) {
    let (g, i) = (gm_slope as f64 * 0.0001, ill_slope as f64 * 0.0001);
    let nn = C38;
    let s = [
        (nn - g * C30 - i * C28) * SQ3F,
        (g * C40 + nn) * SQ3F,
        (nn - g * C30 + i * C28) * SQ3F,
    ];
    let dev = (s[0] * s[0] + s[1] * s[1] + s[2] * s[2] - s[1] * s[0] - s[2] * s[0] - s[2] * s[1]).sqrt();
    let k = if p.threshold <= dev { p.threshold / dev } else { 1.0 };
    let s2 = s.map(|x| (((x - 1.0) * k + 1.0) - 1.0) * p.proportional + 1.0);
    let w = if p.visual { 1.0 / (s2[1] * 0.507 + s2[2] * 0.079 + s2[0] * 0.414) } else { 1.0 };
    let c = s2.map(|x| 1.0 / (x * w));
    let lut = c
        .iter()
        .map(|ck| std::array::from_fn(|v| ((ck * v as f64 + 0.5).trunc()).clamp(0.0, 4095.0) as u16))
        .collect();
    (lut, c)
}

/// setShifts with ntd = LUT_FIRST_PASS, ctd = SECOND_PASS: N of pass A's balance point through
/// the SCPLut, GM/ILL of pass B's.
pub fn set_shifts(s1: [i64; 3], s2: [i64; 3], lut: &[[u16; 4096]]) -> [i64; 3] {
    let b1: [i64; 3] = std::array::from_fn(|k| lut[k][(1550 - s1[k]).clamp(0, 4095) as usize] as i64);
    let b2: [i64; 3] = std::array::from_fn(|k| 1550 - s2[k]);
    let n1 = rot_div(b1[0] + b1[1] + b1[2], N_D);
    let gm = rot_div(2 * b2[1] - b2[2] - b2[0], GM_D);
    let il = rot_div(b2[2] - b2[0], ILL_D);
    let rn = rot_div(n1, N_D);
    let r = rn - rot_div(il, ILL_D) - rot_div(gm, GM_D);
    let g = rot_div(gm * 2, GM_D) + rn;
    let b = rot_div(il, ILL_D) - rot_div(gm, GM_D) + rn;
    [1550 - r, 1550 - g, 1550 - b]
}

/// Everything the SBA reads from the install and the DLL.
pub struct Sba {
    pub dpi: Dpi,
    pub pc: Pcode,
    pub sfs: Sfs,
    pub mode1: [u16; 22],
    pub tabs: Tabs,
    pub ref6: [i64; 6],
    pub ref9: [i64; 9],
    pub blk: fos::Block,
    pub shift: ShiftParams,
    pub scp: ScpParams,
    pub min_dmin: [i64; 3],
    pub max_fos: usize,
    pub mff: usize,
    pub fos_on: bool,
}

impl Sba {
    pub fn load(com: &Path, dll: &Pe) -> Result<Sba> {
        let dp = com.join("anselinstalldir").join("dataPathItems");
        let dpi = Dpi::read(&dp.join("sba").join("SbaDPI").join("sba-CN-default.dpi"))?;
        let pc = Pcode::read(&dp.join("sba").join("Pcode").join(dpi.str("pcode")?))?;
        let sfs = Sfs::read(&dp.join("sba").join("Sfs").join(dpi.str("sfsTable")?))?;
        let t = dll.read(MODE1_TABLE_VA, 44)?;
        let mode1 = std::array::from_fn(|i| u16::from_le_bytes([t[2 * i], t[2 * i + 1]]));
        let wb = dll.read(TABS_UNKNOWN_VA.0, NB)?;
        let mb = dll.read(TABS_UNKNOWN_VA.1, NB * 4)?;
        let tabs = Tabs {
            weight: wb.iter().map(|&b| b as i8 as i64).collect(),
            mask: mb.chunks_exact(4).map(|x| u32::from_le_bytes([x[0], x[1], x[2], x[3]])).collect(),
        };
        let fpo = dpi.triple("fpo")?;
        let (n, g, i) = rot(fpo[0], fpo[1], fpo[2]);
        let ref6 = [fpo[0], fpo[1], fpo[2], n, g, i];
        let dmd = dpi.triple("dmd")?;
        let (pcwf, ix, nfa) = (dpi.int("pcwf")?, dpi.int("ix_pcwf")?, dpi.int("nonFlashAdj")?);
        let ref9 = [fpo[0], fpo[1], fpo[2], dmd[0], dmd[1], dmd[2], pcwf, ix, nfa];
        let mut blk = [0i64; 19];
        blk[..9].copy_from_slice(&ref9);
        for (j, k) in [
            "fog",
            "fxr",
            "blk",
            "bxr",
            "mff",
            "orderFpoLowSatLimit",
            "orderFpoHighSatLimit",
            "orderFpoMinWeight",
            "orderFpoMaxWeight",
            "orderFpoUseExpandedSatLimit",
        ]
        .iter()
        .enumerate()
        {
            blk[9 + j] = dpi.int(k)?;
        }
        let shift = ShiftParams::new(
            fpo,
            dpi.triple("fpa")?,
            dpi.triple("neu")?,
            dpi.triple("neo")?,
            dpi.int("pcls")?,
            dpi.int("cmm")?,
            dpi.int("neutralButton")?,
            dpi.int("neutralBalancePoint")?,
            dpi.num("neutralUnderConstraint")?,
            dpi.num("neutralOverConstraint")?,
        );
        let sd = Dpi::read(&dp.join("SCPLut").join("SCPLut-scanner-prod-gen-default-default-default.dpi"))?;
        for (k, want) in [("offsetOption", "ANS_SCPLUT_ZERO_PIVOT"), ("ntdChoice", "ANS_LUT_FIRST_PASS"), ("ctdChoice", "ANS_SECOND_PASS")] {
            if !sd.str(k)?.eq_ignore_ascii_case(want) {
                return Err(format!("SCPLut dpi {k} = {}: only {want} is implemented", sd.str(k)?));
            }
        }
        let scp = ScpParams {
            use_scp: sd.flag("useSCPLut")?,
            proportional: sd.num("proportionalCorrection")?,
            threshold: sd.num("slopeDeltaThreshold")?,
            visual: sd.flag("visualWeighting")?,
            modify_dmin: sd.flag("modifyDmin")?,
        };
        Ok(Sba {
            min_dmin: dpi.triple("minDmin")?,
            max_fos: dpi.int("maxFramesToFos")? as usize,
            mff: dpi.int("mff")? as usize,
            fos_on: dpi.int("fosOn")? != 0,
            dpi,
            pc,
            sfs,
            mode1,
            tabs,
            ref6,
            ref9,
            blk,
            shift,
            scp,
        })
    }
}

/// 24 × 36 block planes of a 12-bit frame (R, G, B, N, GM, ILL, absolute): centred blocks of
/// H/24 × W/36 pixels, integer means. `img` is interleaved RGB, `w` × `h`.
pub fn blocks(img: &[u16], w: usize, h: usize) -> Result<Box<[[i64; NB]; 6]>> {
    let (bh, bw) = (h / features::ROWS, w / features::COLS);
    if bh == 0 || bw == 0 {
        return Err("frame too small for the SBA".into());
    }
    let (top, left) = ((h - bh * features::ROWS) / 2, (w - bw * features::COLS) / 2);
    let mut out = Box::new([[0i64; NB]; 6]);
    for r in 0..features::ROWS {
        for c in 0..features::COLS {
            let mut s = [0i64; 3];
            for y in top + r * bh..top + (r + 1) * bh {
                for x in left + c * bw..left + (c + 1) * bw {
                    let i = (y * w + x) * 3;
                    for k in 0..3 {
                        s[k] += img[i + k] as i64;
                    }
                }
            }
            let v = s.map(|x| (x / (bh * bw) as i64).clamp(0, 4095));
            let (n, g, i) = rot(v[0], v[1], v[2]);
            let k = r * features::COLS + c;
            for (p, x) in [v[0], v[1], v[2], n, g, i].into_iter().enumerate() {
                out[p][k] = x;
            }
        }
    }
    Ok(out)
}

/// The roll-independent part of one frame: feature runs and the model output.
pub struct FrameAnalysis {
    pub planes: Box<[[i64; NB]; 6]>,
    pub mins: [i64; 3],
    pub busy: Vec<u8>,
    pub colour: (i64, i64),
    pub alt: (i64, i64),
    pub use_alt: bool,
    /// Mode-2 run: flags, input 3 (frame mean N), inputs 4/5, model output 22. `None` if the
    /// feature engine or the model failed (the frame gets no SBA shift).
    pub m2: Option<Mode2>,
    pub busy_count: i64,
    pub cand: i64,
}

pub struct Mode2 {
    pub flags: Vec<u8>,
    pub in3: i64,
    pub mean: (i64, i64),
    pub out22: i64,
}

impl Sba {
    /// Mode-1 and mode-2 feature runs and the pcode model on one frame's block planes.
    pub fn analyse_frame(&self, planes: Box<[[i64; NB]; 6]>) -> Result<FrameAnalysis> {
        let mins = std::array::from_fn(|k| planes[k].iter().copied().min().unwrap_or(0));
        let r1 = features::run(&planes, &self.pc, &self.mode1, 1, ORIENT, 1, &self.ref6, &self.tabs, None)
            .ok_or("SBA feature engine (mode 1) failed")?;
        let use_alt = r1.inp[612] > self.pc.sc(0xea);
        let table = self.pc.table(0).ok_or("pcode: no table 0")?;
        let m2 = features::run(&planes, &self.pc, table, 1, ORIENT, 0, &self.ref6, &self.tabs, Some(&r1.rec)).and_then(|r2| {
            let x = self.sba_inputs(&r2.inp);
            let outs = self.pc.run(&x).ok()?;
            Some((r2, *outs.get(22)?))
        });
        let (m2, cand) = match m2 {
            Some((r2, out22)) => {
                let cand = r2.rec.cand;
                (Some(Mode2 { flags: r2.flags, in3: r2.inp[3], mean: (r2.inp[4], r2.inp[5]), out22 }), cand)
            }
            None => (None, 0),
        };
        Ok(FrameAnalysis {
            mins,
            busy: r1.flags,
            colour: (r1.inp[4], r1.inp[5]),
            alt: (r1.inp[480], r1.inp[481]),
            use_alt,
            busy_count: r1.rec.busy,
            cand,
            m2,
            planes,
        })
    }

    fn sba_inputs(&self, inp: &[i64]) -> Vec<i64> {
        let mut x = inp.to_vec();
        x.resize(733, 0);
        x[720] = self.ref9[6] * 10;
        x[721] = -1; // orientation unknown
        x[722] = -1;
        x[723] = -1;
        x[724] = -1;
        x[725] = 0;
        x[726] = self.ref9[7] * 10;
        x[727] = self.ref9[8] * 10;
        x[728] = self.pc.sc(0x10e);
        x[729] = self.pc.sc(0x110);
        x[730] = 1;
        x
    }

    /// SFS colour estimate (GM, ILL relative to the reference), with the FOS line and the
    /// thin-frame blend when `fos` is given; and the method code (0 line, 100 flat, 200 no FOS).
    fn sfs_colour(&self, f: &FrameAnalysis, m2: &Mode2, wf: i64, fos: Option<&fos::Record>) -> (i64, i64, i64) {
        let pc = &self.pc;
        let (rn, rg, ri) = (self.ref6[3], self.ref6[4], self.ref6[5]);
        let lim_all = pc.sc(0xf0).pow(2);
        let lim_dense = pc.sc(0xf2).pow(2);
        let (mut a, mut b, mut c, mut d) = (0, 0, 0, 0);
        let (mut line_g, mut line_i, mut method) = (0, 0, 200);
        if let Some(fr) = fos {
            let lim = pc.sc(0x10c);
            if fr[9].abs() > lim || fr[11].abs() > lim {
                b = fr[1] - rg;
                d = fr[2] - ri;
                method = 100;
            } else {
                (a, b, c, d) = (fr[9], fr[10], fr[11], fr[12]);
                method = 0;
            }
            let nx = pc.sc(0xf6) + m2.out22;
            line_g = cdiv(a * nx, 10000) + b;
            line_i = cdiv(c * nx, 10000) + d;
        }
        let (mut sa, mut ss, mut cnt) = ([0i64; 2], [0i64; 2], 0i64);
        for k in 0..NB {
            let n = f.planes[3][k] - rn;
            let mut g = f.planes[4][k] - rg;
            let mut i = f.planes[5][k] - ri;
            if fos.is_some() {
                g = g - cdiv(a * n, 10000) - b;
                i = i - cdiv(c * n, 10000) - d;
            }
            let row = (cdiv(g, 16) + 24).clamp(0, 49) as usize;
            let col = (cdiv(i, 16) + 41).clamp(0, 82) as usize;
            let w = self.sfs.weight(row, col);
            sa[0] += w * g;
            sa[1] += w * i;
            let dist = g * g + i * i;
            if (m2.flags[k] == 1 && dist < lim_all) || (m2.in3 < n && dist < lim_dense) {
                cnt += 1;
                ss[0] += w * g;
                ss[1] += w * i;
            }
        }
        let (den, s) = if cnt < pc.sc(0xee) { (NB as i64 * 100, sa) } else { (cnt * 100, ss) };
        let est_g = rdiv(s[0], den) + line_g;
        let est_i = rdiv(s[1], den) + line_i;
        let Some(fr) = fos else { return (est_g, est_i, method) };
        let c50 = pc.sc(0xfe);
        let dm = [fr[6], fr[7], fr[8]];
        let dgm = rot_div(2 * dm[1] - dm[0] - dm[2], GM_D) - rg;
        let dil = rot_div(dm[2] - dm[0], ILL_D) - ri;
        let blend = |est: i64, mean: i64, dcol: i64| {
            rdiv((1000 - wf) * est, 1000) + rdiv(mean * c50 * wf, 100000) + rdiv((100 - c50) * wf * dcol, 100000)
        };
        (blend(est_g, m2.mean.0, dgm), blend(est_i, m2.mean.1, dil), method)
    }
}

/// Per-frame result of one balance pass.
#[derive(Debug, Clone, Copy)]
pub struct PassResult {
    pub out22: i64,
    pub thin: i64,
    pub wf: i64,
    pub method: i64,
    /// SBA output: balance point N, GM, ILL (absolute).
    pub sba: [i64; 3],
    pub shift: [i64; 3],
    /// Scene exposure level (stops): half the SBA output's exposure slot,
    /// `round((N − reference N) × 1190 / 170000)` (docs/re/ansel.md §10). It gates the lens
    /// falloff and the flesh correction.
    pub exposure: f64,
}

/// The SBA output's exposure slot for balance-point neutral `n` against the reference neutral
/// `ref_n`, and the scene exposure level derived from it (half the slot).
pub fn exposure_level(n: i64, ref_n: i64) -> f64 {
    0.5 * rdiv((n - ref_n) * 1190, 170_000) as f64
}

/// One balance pass over the roll starting from film base `base`.
pub struct Pass {
    pub fos: Option<fos::Record>,
    pub fos_error: Option<String>,
    pub dmin: Vec<[i64; 3]>,
    pub res: Vec<Option<PassResult>>,
}

impl Sba {
    pub fn pass_refs(&self, frames: &[&FrameAnalysis], base: [i64; 3]) -> Pass {
        // Scene Dmin: the film base (reset to 4095 when at or below minDmin), lowered by each
        // frame's block minima in scene order.
        let mut run = base;
        let mut dmin = Vec::new();
        for f in frames {
            for k in 0..3 {
                if run[k] <= self.min_dmin[k] {
                    run[k] = 0xfff;
                }
                run[k] = run[k].min(f.mins[k]);
            }
            dmin.push(run);
        }
        let nfos = frames.len().min(self.max_fos);
        let (mut fosrec, mut fos_error) = (None, None);
        if self.fos_on && nfos >= self.mff {
            let fin: Vec<fos::FrameIn> = frames[..nfos]
                .iter()
                .zip(&dmin)
                .map(|(f, d)| fos::FrameIn {
                    planes: &f.planes,
                    busy: &f.busy,
                    colour: f.colour,
                    alt: f.alt,
                    use_alt: f.use_alt,
                    dmin: *d,
                })
                .collect();
            match fos::calc(&fin, &self.blk, &self.pc) {
                Ok(r) => fosrec = Some(r),
                Err(e) => fos_error = Some(e),
            }
        }
        let res = frames
            .iter()
            .map(|f| {
                let m2 = f.m2.as_ref()?;
                let (mut thin, mut wf) = (0, 0);
                if let Some(fr) = &fosrec {
                    let nd = rot_div(fr[6] + fr[7] + fr[8], N_D);
                    let thr = self.pc.sc(0x102) + nd;
                    thin = f.planes[3].iter().filter(|&&n| n < thr).count() as i64;
                    let (lim, div) = (self.pc.sc(0xe0), self.pc.sc(0xe2));
                    wf = if lim == 0 {
                        1000
                    } else if thin <= lim {
                        0
                    } else {
                        rdiv((thin - lim) * 1000, div)
                    };
                }
                let (g, i, method) = self.sfs_colour(f, m2, wf, fosrec.as_ref());
                let sba = [m2.out22 + self.ref6[3], g + self.ref6[4], i + self.ref6[5]];
                let (_, shift) = preference(sba, &self.shift);
                let exposure = exposure_level(sba[0], self.ref6[3]);
                Some(PassResult { out22: m2.out22, thin, wf, method, sba, shift, exposure })
            })
            .collect();
        Pass { fos: fosrec, fos_error, dmin, res }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kodak's own dump (install `anselinstalldir/digital file.xlx`, DC-Premium order): balance
    /// point (3109, −2, 2) with neutral/colour mode 0 gives shifts (0, 0, −1).
    #[test]
    fn shift_conversion_kodak_dump() {
        let p = ShiftParams::new([1679; 3], [-40; 3], [500; 3], [350; 3], 0, 500, 142, 1679, -2.0, 5.0);
        assert_eq!(preference([3109, -2, 2], &p).1, [0, 0, -1]);
    }

    /// SCPLut: zero slopes give the identity; a positive illuminant slope gives c_B < 1 < c_R.
    /// setShifts with the identity SCPLut and equal passes returns the shifts (within 1).
    #[test]
    fn scplut_and_set_shifts() {
        let p = ScpParams { use_scp: true, proportional: 0.7, threshold: 0.3, visual: true, modify_dmin: true };
        let (l, c) = scplut(0, 0, &p);
        assert!(c.iter().all(|x| (x - 1.0).abs() < 1e-6), "{c:?}");
        assert!((0..4096).all(|v| l[0][v] as usize == v && l[2][v] as usize == v));
        let (_, c) = scplut(0, 462, &p);
        assert!(c[2] < 1.0 && c[0] > 1.0, "{c:?}");
        let s = [714, 422, 176];
        let t = set_shifts(s, s, &l);
        assert!((0..3).all(|k| (t[k] - s[k]).abs() <= 1), "{t:?}");
    }
}
