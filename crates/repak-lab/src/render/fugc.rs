//! FUGC, Kodak's first tone step (docs/re/ansel.md, section "FUGC"): after the balance, a fixed
//! curve (the "generic 2.25" table) is laid on each channel's film base plus balance shift, so
//! tones just above the film base are pushed deeper and dense frames stay as they are. One
//! 4096-entry table per channel from Kodak's data; the roll's film base and the frame's final
//! shift only slide it along the diagonal.

use super::Result;
use super::data::Source;

/// The table file (the only active line of the colour-negative map: contrast 2.25).
const TABLE_FILE: &str = "dataPathItems/fugc/NoShift_fugc-generic0225.lut";
/// Aim film base per channel (the data's `aFilmAimDmin`), used when the roll's base is unusable.
const AIM: [i64; 3] = [500, 1000, 1000];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fugc {
    /// Table per channel, 4096 entries.
    pub table: [Vec<i32>; 3],
    /// The table's own film base (`aTableDmin`).
    pub dmin: [i64; 3],
}

impl Fugc {
    pub fn load(src: &Source) -> Result<Fugc> {
        Fugc::parse(&src.text(TABLE_FILE)?)
    }

    pub fn parse(text: &str) -> Result<Fugc> {
        let mut t: [Vec<i32>; 3] = std::array::from_fn(|_| vec![0; 4096]);
        let mut dmin = None;
        let mut rows = 0;
        for l in text.lines() {
            let l = l.replace('=', " ");
            let p: Vec<&str> = l.split_whitespace().collect();
            if p.len() == 4 && p[0] == "aTableDmin" {
                let v: Vec<i64> = p[1..].iter().filter_map(|s| s.parse().ok()).collect();
                dmin = <[i64; 3]>::try_from(v).ok();
            } else if p.len() == 4 && p[0].bytes().all(|b| b.is_ascii_digit()) {
                let i: usize = p[0].parse().map_err(|_| format!("fugc table: bad row {l}"))?;
                if i >= 4096 {
                    return Err(format!("fugc table: row {i} out of range"));
                }
                for c in 0..3 {
                    t[c][i] = p[1 + c].parse::<f64>().map_err(|e| format!("fugc table: {l}: {e}"))? as i32;
                }
                rows += 1;
            }
        }
        if rows < 3000 {
            return Err(format!("fugc table: {rows} rows, expected about 3201"));
        }
        // The file lists rows 0..=3200, where the curve runs along the diagonal: it goes on so
        // (ours). Left at 0, the brightest highlights would come out near black.
        for c in &mut t {
            let last = c.iter().rposition(|&v| v != 0).unwrap_or(0);
            let below = last as i32 - c[last];
            for (i, v) in c.iter_mut().enumerate().skip(last + 1) {
                *v = i as i32 - below;
            }
        }
        Ok(Fugc { table: t, dmin: dmin.ok_or("fugc table: aTableDmin missing")? })
    }

    /// The film base used: the roll's, unless any channel is outside 0.2 .. 2 x its aim.
    pub fn film_base(base: [i64; 3]) -> [i64; 3] {
        let ok = (0..3).all(|c| base[c] * 5 >= AIM[c] && base[c] <= AIM[c] * 2);
        if ok { base } else { AIM }
    }

    /// The curve of every channel for the roll's film base `base` and the frame's final balance
    /// shift `shift` (flesh delta included).
    pub fn luts(&self, base: [i64; 3], shift: [i64; 3]) -> [Vec<u16>; 3] {
        let d = Self::film_base(base);
        std::array::from_fn(|c| {
            let s = d[c] + shift[c] - self.dmin[c];
            (0..4096i64)
                .map(|v| {
                    let n = v - s;
                    if s >= 4096 || n > 4095 {
                        v
                    } else if n < 0 {
                        s
                    } else {
                        (self.table[c][n as usize] as i64 + s).clamp(0, 4095)
                    }
                    .clamp(0, 4095) as u16
                })
                .collect()
        })
    }

    /// In place over interleaved 12-bit RGB (the tone analysis image).
    pub fn apply(&self, data: &mut [i32], base: [i64; 3], shift: [i64; 3]) {
        let l = self.luts(base, shift);
        for px in data.chunks_exact_mut(3) {
            for c in 0..3 {
                px[c] = l[c][px[c].clamp(0, 4095) as usize] as i32;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fugc() -> Fugc {
        Fugc::load(&Source::embedded()).unwrap()
    }

    /// Values of the prototype (work/decomp/fugc/fugc.py `tables`) for a thin frame (base
    /// 500/1000/1000, shift -20/+30/0): below the knee, at it, just above, mid, the top.
    #[test]
    fn matches_prototype() {
        let f = fugc();
        let l = f.luts([500, 1000, 1000], [-20, 30, 0]);
        PROTO.iter().for_each(|&(c, v, want)| assert_eq!(l[c][v] as i64, want, "ch {c} v {v}"));
    }

    /// A thin frame (pixels just above the film base) is changed by about 100 codes; a dense
    /// one (pixels 1500 or more above it) by one code at most.
    #[test]
    fn thin_changes_dense_does_not() {
        let f = fugc();
        let l = f.luts([500, 1000, 1000], [0; 3]);
        for c in 0..3 {
            let base = [500usize, 1000, 1000][c];
            assert!(base + 5 - l[c][base + 5] as usize >= 90, "thin ch {c}");
            for (v, &o) in l[c].iter().enumerate().take(base + 2500).skip(base + 1500) {
                assert!(v.abs_diff(o as usize) <= 1, "dense ch {c} v {v}");
            }
        }
    }

    /// A base outside 0.2..2 x the aim falls back to the aims.
    #[test]
    fn base_falls_back_to_aim() {
        assert_eq!(Fugc::film_base([600, 1100, 900]), [600, 1100, 900]);
        assert_eq!(Fugc::film_base([600, 100, 900]), AIM);
        assert_eq!(Fugc::film_base([1100, 1000, 1000]), AIM);
    }

    /// (channel, input, output) from fugc.py for the thin-frame case above.
    const PROTO: &[(usize, usize, i64)] = &[
    (0, 0, 0), (0, 100, 0), (0, 479, 374), (0, 480, 375), (0, 481, 377), (0, 500, 405), (0, 580, 525),
    (0, 600, 555), (0, 780, 774), (0, 2000, 1999), (0, 4095, 4095),
    (1, 0, 530), (1, 529, 530), (1, 531, 530), (1, 700, 530), (1, 1000, 880), (1, 1530, 1529), (1, 2000, 1999),
    (2, 0, 500), (2, 900, 745), (2, 1000, 895), (2, 1100, 1045), (2, 1500, 1499), (2, 3000, 2999),
    ];

    /// The curve never falls, up to the very top: no highlight past the table's last row (3200)
    /// comes out darker than the one below it.
    #[test]
    fn highlights_past_the_table_stay_bright() {
        for shift in [[0; 3], [-20, 30, 0], [-300, -200, 400]] {
            let l = fugc().luts([500, 1000, 1000], shift);
            for (c, l) in l.iter().enumerate() {
                assert!(l.windows(2).all(|w| w[0] <= w[1]), "ch {c} {shift:?}");
                assert!(l[4095] >= 4094, "ch {c} {shift:?}: {}", l[4095]);
            }
        }
    }
}
