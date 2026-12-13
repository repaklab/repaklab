//! FOS: the roll ("order") statistics of the SBA. From up to 40 frames: the roll's film base
//! (per-channel minimum of the frames' Dmin), the roll colour reference ("orderFpo") and the
//! illuminant line through the busy blocks near it (principal axis of their RGB scatter).
//! Rules in our words: `docs/re/ansel.md` §6.

use super::sfs::isqrt;
use super::{cdiv, rdiv, rot};
use super::pcode::Pcode;
use super::features::NB;

/// What FOS needs of one frame (from the mode-1 feature run).
#[derive(Debug, Clone)]
pub struct FrameIn<'a> {
    pub planes: &'a [[i64; NB]; 6],
    pub busy: &'a [u8],
    /// Whole-frame mean GM/ILL relative to the reference (inputs 4/5).
    pub colour: (i64, i64),
    /// Busy-block mean GM/ILL (inputs 480/481), used when `use_alt`.
    pub alt: (i64, i64),
    pub use_alt: bool,
    /// The frame's Dmin as the SBA saw it.
    pub dmin: [i64; 3],
}

/// The FOS record (18 shorts): [0..2] orderFpo N/GM/ILL, [3..5] fosOrderAvg RGB, [6..8] fosDmin,
/// [9] gmSlope ×1e4, [10] gmOffset, [11] illSlope ×1e4, [12] illOffset, [14] orderFpo method,
/// [15] blocks on the line.
pub type Record = [i64; 18];

/// The 19-value block of sba dpi values FOS reads (fpo, dmd, pcwf, ix_pcwf, nonFlashAdj, fog,
/// fxr, blk, bxr, mff, orderFpo low/high saturation limits, min/max weight, expanded flag).
pub type Block = [i64; 19];

fn ramp(d: i64, low: i64, high: i64, wmin: i64, wmax: i64) -> i64 {
    if d <= low {
        return wmax;
    }
    if d >= high {
        return wmin;
    }
    let num = ((wmax - wmin) * d + (wmin * low - high) * 100) * 1000;
    let den = (low - high) * 1000;
    let h = cdiv(den, 2);
    if (num >= 0) == (den >= 0) { cdiv(num + h, den) } else { cdiv(num - h, den) }
}

fn order_fpo(frames: &[FrameIn], blk: &Block, pc: &Pcode, dmin_rel: &[i64; 6]) -> ([i64; 3], i64) {
    let (r_lim, w_gm, w_il, n_min) = (pc.sc(0xfc), pc.sc(0xf8), pc.sc(0xfa), pc.sc(0x108));
    let (low, high, wmin, wmax, expanded) = (blk[14], blk[15], blk[16], blk[17], blk[18]);
    let (mut sg, mut si, mut cnt, mut wg, mut wi, mut wsum) = (0i64, 0i64, 0i64, 0i64, 0i64, 0i64);
    for f in frames {
        let (g, i) = if f.use_alt { f.alt } else { f.colour };
        let (dg, di) = (f.colour.0 - dmin_rel[4], f.colour.1 - dmin_rel[5]);
        let d2 = dg * dg + di * di;
        if d2 < r_lim * r_lim {
            sg += g;
            si += i;
            cnt += 1;
        }
        if expanded != 0 {
            let w = ramp(isqrt(d2), low, high, wmin, wmax);
            wg += g * w;
            wi += i * w;
            wsum += w;
        }
    }
    let n = dmin_rel[3] + 0x498;
    let (ag, ai, method) = if cnt > n_min {
        (cdiv(sg, cnt), cdiv(si, cnt), 0)
    } else if wsum <= n_min * 100 || expanded == 0 {
        return ([n, dmin_rel[4], dmin_rel[5]], 2);
    } else {
        (rdiv(wg * 1000, wsum * 1000), rdiv(wi * 1000, wsum * 1000), 1)
    };
    let gm = cdiv((1000 - w_gm) * dmin_rel[4] + w_gm * ag, 1000);
    let il = cdiv((1000 - w_il) * dmin_rel[5] + w_il * ai, 1000);
    ([n, gm, il], method)
}

/// Computes the FOS record; `Err` when the line fit fails (Kodak's 0x189D: FOS invalid).
pub fn calc(frames: &[FrameIn], blk: &Block, pc: &Pcode) -> Result<Record, String> {
    let rf = [blk[0], blk[1], blk[2]];
    let (rn, rg, ri) = rot(rf[0], rf[1], rf[2]);
    let mut out = [0i64; 18];
    for k in 0..3 {
        out[6 + k] = frames.iter().map(|f| f.dmin[k]).min().unwrap_or(0);
    }
    let d = [out[6] - rf[0], out[7] - rf[1], out[8] - rf[2]];
    let (dn, dg, di) = rot(d[0], d[1], d[2]);
    let dmin_rel = [d[0], d[1], d[2], dn, dg, di];
    let (fpo_rel, method) = order_fpo(frames, blk, pc, &dmin_rel);
    out[14] = method;
    out[0] = rn + fpo_rel[0];
    out[1] = rg + fpo_rel[1];
    out[2] = ri + fpo_rel[2];
    let lim2 = pc.sc(0xf4) * pc.sc(0xf4);
    // n, r, g, b, rr, gg, bb, rg, rb, gb
    let mut s = [0i64; 10];
    for f in frames {
        let mut a = [0i64; 10];
        for row in 1..23 {
            for col in 1..35 {
                let k = row * 36 + col;
                if f.busy[k] != 1 {
                    continue;
                }
                let (gm, il) = (f.planes[4][k] - rg, f.planes[5][k] - ri);
                if (gm - fpo_rel[1]).pow(2) + (il - fpo_rel[2]).pow(2) >= lim2 {
                    continue;
                }
                let (r, g, b) = (f.planes[0][k] - rf[0], f.planes[1][k] - rf[1], f.planes[2][k] - rf[2]);
                for (x, v) in a.iter_mut().zip([1, r, g, b, (r * r) >> 5, (g * g) >> 5, (b * b) >> 5, (g * r) >> 5, (b * r) >> 5, (b * g) >> 5]) {
                    *x += v;
                }
            }
        }
        if a[0] >= pc.sc(0x10a) {
            for (x, v) in s.iter_mut().zip(a) {
                *x += v;
            }
        }
    }
    if s[0] == 0 {
        out[9] = 0;
        out[10] = fpo_rel[1];
        out[11] = 0;
        out[12] = fpo_rel[2];
        out[15] = 0;
        return Ok(out);
    }
    let f = |x: i64| x as f64;
    let n = f(s[0]);
    let (mr, mg, mb) = (f(s[1]) / n, f(s[2]) / n, f(s[3]) / n);
    let crr = f(s[4]) * 32.0 - f(s[1]) * f(s[1]) / n;
    let cgg = f(s[5]) * 32.0 - f(s[2]) * f(s[2]) / n;
    let cbb = f(s[6]) * 32.0 - f(s[3]) * f(s[3]) / n;
    let m_rg = -(f(s[7]) * 32.0 - f(s[1]) * f(s[2]) / n);
    let m_rb = -(f(s[8]) * 32.0 - f(s[3]) * f(s[1]) / n);
    let m_gb = -(f(s[9]) * 32.0 - f(s[3]) * f(s[2]) / n);
    let (m_rr, m_gg, m_bb) = (cbb + cgg, cbb + crr, cgg + crr);
    let a = -(m_gg + m_bb + m_rr);
    let b = (m_gg * m_rr + m_bb * m_rr + m_gg * m_bb) - m_rg * m_rg - m_rb * m_rb - m_gb * m_gb;
    let c = m_bb * m_rg * m_rg + m_gg * m_rb * m_rb + m_rr * m_gb * m_gb - m_gg * m_bb * m_rr - 2.0 * m_gb * m_rb * m_rg;
    let q = (a * a - 3.0 * b) / 9.0;
    let r = (2.0 * a.powi(3) - 9.0 * a * b + 27.0 * c) / 54.0;
    if r * r > q.powi(3) {
        return Err("FOS line fit: no three real roots".into());
    }
    let th = (r / q.powi(3).sqrt()).acos() / 3.0;
    let sq = -2.0 * q.sqrt();
    let lam = (th.cos() * sq - a / 3.0)
        .min((-0.5 * th.cos() - 0.8660254 * th.sin()) * sq - a / 3.0)
        .min((-0.5 * th.cos() + 0.8660254 * th.sin()) * sq - a / 3.0);
    let inv = 1.0 / ((m_rr - lam) * (m_gg - lam) - m_rg * m_rg);
    let u = (m_gb * m_rg - (m_gg - lam) * m_rb) * inv;
    let v = (m_rb * m_rg - (m_rr - lam) * m_gb) * inv;
    let w = 1.0 / (u * u + v * v + 1.0).sqrt();
    let (mut dr, mut dg_, mut db) = (u * w, v * w, w);
    if dr < 0.0 {
        dr = -dr;
        dg_ = -dg_;
        db = -db;
    }
    let dn = (dr + dg_ + db) * 0.5773502717125849;
    let dgm = ((dg_ + dg_) - dr - db) * 0.40824829759439285;
    let dil = (db - dr) * 0.7071067623730956;
    let mn = (mb + mg + mr) * 0.5773502717125849;
    let mgm = ((mg + mg) - mr - mb) * 0.40824829759439285;
    let mil = (mb - mr) * 0.7071067623730956;
    out[3] = (f(rf[0]) + mr) as i64;
    out[4] = (f(rf[1]) + mg) as i64;
    out[5] = (f(rf[2]) + mb) as i64;
    out[9] = (dgm * 10000.0) as i64;
    out[10] = (mgm - dgm / dn * mn) as i64;
    out[11] = (dil * 10000.0) as i64;
    out[12] = (mil - dil / dn * mn) as i64;
    out[15] = s[0];
    Ok(out)
}
