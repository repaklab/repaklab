//! SFS ("subject failure suppression") weight table: a 50 × 83 grid over (GM, ILL) colour bins
//! of 16 PD12 units that down-weights strongly coloured blocks in the SBA colour estimate. Built
//! from the install's definition file (`sba/Sfs/sfsTable35`: six rows `hue_start radius hue_end
//! min_weight`). Rules in our words: `docs/re/ansel.md` §5.

use super::{Result, cdiv};

/// round(1000 sin(3k°)), k = 0..=30.
const SIN3: [i64; 31] = [
    0, 52, 105, 156, 208, 259, 309, 358, 407, 454, 500, 545, 588, 629, 669, 707, 743, 777, 809, 839, 866, 891, 914,
    934, 951, 966, 978, 988, 995, 999, 1000,
];

pub const ROWS: usize = 50;
pub const COLS: usize = 83;

/// The weight grid: `w[gm_bin][ill_bin]`, GM = (row − 24) × 16, ILL = (col − 41) × 16.
#[derive(Debug, Clone)]
pub struct Sfs(pub Vec<[i8; COLS]>);

impl Sfs {
    pub fn read(path: &std::path::Path) -> Result<Sfs> {
        let t = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let v: Vec<i64> = t
            .split_whitespace()
            .map(|w| w.parse::<i64>().map_err(|e| format!("sfs table {w}: {e}")))
            .collect::<Result<_>>()?;
        Sfs::build(&v)
    }

    pub fn build(v: &[i64]) -> Result<Sfs> {
        if v.len() < 24 {
            return Err("sfs table: need 6 rows of 4 ints".into());
        }
        let rows: Vec<[i64; 4]> = (0..6).map(|i| [v[4 * i], v[4 * i + 1], v[4 * i + 2], v[4 * i + 3]]).collect();
        validate(&rows)?;
        Ok(Sfs(grid(&hue_table(&rows))))
    }

    pub fn weight(&self, gm_bin: usize, ill_bin: usize) -> i64 {
        self.0[gm_bin][ill_bin] as i64
    }
}

fn validate(rows: &[[i64; 4]]) -> Result<()> {
    if rows[0][0] == 0 {
        return Err("sfs table: empty".into());
    }
    let mut ended = false;
    for &[hs, rad, he, mw] in rows {
        if ended || hs == 0 {
            if hs != 0 || rad != 0 || he != 0 || mw != 0 {
                return Err("sfs table: data after the end row".into());
            }
            ended = true;
            continue;
        }
        if !((1..=120).contains(&hs) && (1..=120).contains(&he) && (1..=2000).contains(&rad) && (0..=100).contains(&mw)) {
            return Err("sfs table: value out of range".into());
        }
    }
    Ok(())
}

fn sfold(mut x: i64) -> i64 {
    if x < 0 {
        x += 120;
    }
    if x > 30 {
        x = 60 - x;
    }
    if (0..=30).contains(&x) { SIN3[x as usize] } else { 0 }
}

/// Per hue class 1..=120 (entry hue − 1): (radius, min weight); the rows' ranges filled, the
/// gaps between rows interpolated with a sine weighting.
fn hue_table(rows: &[[i64; 4]]) -> Vec<[i64; 2]> {
    let mut tab = vec![[0i64; 2]; 120];
    let (mut i, mut nxt, mut done) = (0usize, 1usize, false);
    for _count in 0..6 {
        let [hs, ra, he, ma] = rows[i];
        let [mut n_hs, mut rb, _, mut mb] = rows[nxt];
        let span = he - hs + if he < hs { 120 } else { 0 };
        for j in 0..=span {
            let k = (j - 1 + hs).rem_euclid(120) as usize;
            tab[k] = [ra, ma];
        }
        if n_hs == 0 {
            n_hs = rows[0][0];
            rb = rows[0][1];
            mb = rows[0][3];
            done = true;
            nxt = 0;
        }
        let d = n_hs - he + if n_hs < he { 120 } else { 0 };
        if d > 1 {
            let dm = mb - ma;
            for j in 1..d {
                let k = (he + j - 1).rem_euclid(120) as usize;
                let num = sfold(d - j) * rb + sfold(j) * ra;
                tab[k][0] = cdiv(cdiv(num, 2) + sfold(d) * rb * ra, num);
                let jd = j * dm;
                tab[k][1] = cdiv(jd + if jd < 0 { -(d / 2) } else { d / 2 }, d) + ma;
            }
        }
        if done {
            break;
        }
        i += 1;
        nxt = (nxt + 1) % 6;
    }
    tab
}

/// Hue class 1..=120 of an (R, G, B) direction (six 20-class sectors; 1 for neutral).
pub fn hue_index(r: i64, g: i64, b: i64) -> i64 {
    if r == g && g == b {
        return 1;
    }
    let h = if g <= r && b <= g {
        cdiv(cdiv(r - b, 2) + (r - g) * 20, r - b) + 1
    } else if b < r && g < b {
        cdiv(cdiv(r - g, 2) + (b - g) * 20, r - g) + 0x15
    } else if b >= r && g <= r {
        cdiv(cdiv(b - g, 2) + (b - r) * 20, b - g) + 0x29
    } else if g < b && r < g {
        cdiv(cdiv(b - r, 2) + (g - r) * 20, b - r) + 0x3d
    } else if g >= b && r <= b {
        cdiv(cdiv(g - r, 2) + (g - b) * 20, g - r) + 0x51
    } else {
        if g <= r || r <= b {
            return 1;
        }
        cdiv(cdiv(g - b, 2) + (r - b) * 20, g - b) + 0x65
    };
    if h > 120 { 1 } else { h }
}

/// Integer square root as Kodak's (Newton with a +1 step); −1 for negative input.
pub fn isqrt(n: i64) -> i64 {
    if n < 0 {
        return -1;
    }
    if n < 2 {
        return n;
    }
    let (mut m, mut u) = (0x6000_0000i64, 0x8000i64);
    if n & m == 0 {
        while n & m == 0 && m != 0 {
            m >>= 2;
            u >>= 1;
        }
        if u == 0 {
            return 0;
        }
    }
    for _ in 0..100 {
        let v = (n / u + 1 + u) >> 1;
        if v == u {
            return v;
        }
        u = v;
    }
    u
}

fn grid(htab: &[[i64; 2]]) -> Vec<[i8; COLS]> {
    let mut g = vec![[0i8; COLS]; ROWS];
    for (r, row) in g.iter_mut().enumerate() {
        let gm = (r as i64 - 24) * 16;
        for (c, cell) in row.iter_mut().enumerate() {
            let il = (c as i64 - 41) * 16;
            let (rr, gg, bb) = (-gm * 4082 - il * 7071, gm * 8165, il * 7071 - gm * 4082);
            let h = hue_index(rr, gg, bb);
            let [rad, mw] = htab[(h - 1) as usize];
            let ch = isqrt((il * il + gm * gm) * 100);
            let half = cdiv(rad, 2);
            let q = if ch < 0 {
                cdiv(ch + if rad < 0 { half } else { -half }, rad)
            } else {
                cdiv(ch + if rad >= 0 { half } else { -half }, rad)
            };
            *cell = (100 - q).max(mw) as i8;
        }
    }
    g
}
