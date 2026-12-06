//! The SBA per-frame feature engine and its packer: region statistics, histograms, percentiles,
//! busy/candidate block flags over the 24 × 36 block planes, packed into the 720 inputs the
//! pcode programs read. Driven by a 22-word table (from the pcode header, or the fixed mode-1
//! table in `PakonIMAu.dll`). Rules in our words: `docs/re/ansel.md` §4.

use super::cdiv;
use super::pcode::Pcode;

pub const ROWS: usize = 24;
pub const COLS: usize = 36;
pub const NB: usize = ROWS * COLS;

/// (bins, offset, width) of the 26 histograms.
fn hist_spec(i: usize) -> (usize, i64, i64) {
    match i {
        0..=5 => (500, 1000, 10),
        6 => (500, 1550, 10),
        7 => (500, 1320, 10),
        8..=14 => (400, 1300, 25),
        15 => (400, 200, 2),
        16..=21 => (500, 900, 4),
        _ => (400, 1300, 25),
    }
}
const RCNT0: [i64; 20] = [864, 162, 162, 162, 162, 216, 216, 216, 216, 216, 216, 216, 216, 216, 0, 0, 0, 0, 0, 0];

/// Orientation-dependent tables from the DLL: signed weight byte and region mask per block.
#[derive(Debug, Clone)]
pub struct Tabs {
    pub weight: Vec<i64>,
    pub mask: Vec<u32>,
}

#[derive(Clone)]
struct Reg {
    mn: [i64; 6],
    mx: [i64; 6],
    a: [i64; 6],
    b: [i64; 6],
    ex: [i64; 6],
}

impl Reg {
    fn new() -> Reg {
        Reg { mn: [10000; 6], mx: [-10000; 6], a: [0; 6], b: [0; 6], ex: [0; 6] }
    }
    fn add(&mut self, k: usize, v: i64) {
        if v < self.mn[k] {
            self.mn[k] = v;
        }
        if self.mx[k] < v {
            self.mx[k] = v;
        }
        self.a[k] += v;
    }
    fn add_bits(&mut self, bits: u16, v: &[i64; 6]) {
        for (k, x) in v.iter().enumerate() {
            if bits >> k & 1 != 0 {
                self.add(k, *x);
            }
        }
    }
}

struct Hist {
    n: usize,
    off: i64,
    w: i64,
    buf: Vec<i64>,
    count: i64,
}

impl Hist {
    fn new((n, off, w): (usize, i64, i64)) -> Hist {
        Hist { n, off, w, buf: vec![0; n], count: 0 }
    }
    fn add(&mut self, v: i64) {
        let i = cdiv(v + self.off, self.w).clamp(0, self.n as i64 - 1);
        self.buf[i as usize] += 1;
        self.count += 1;
    }
    /// Lower edge of the bin before the one where the cumulative count reaches p %.
    fn pct(&self, p: i64) -> i64 {
        let x = self.count * p;
        let t = cdiv(x + if x >= 0 { 50 } else { -50 }, 100) as i16 as i64;
        let (mut i, mut cum) = (0usize, 0i64);
        if t > 0 {
            while i < self.n {
                cum += self.buf[i];
                i += 1;
                if cum >= t {
                    break;
                }
            }
        }
        (i as i64 - 1) * self.w - self.off
    }
    /// Mean index of the bins holding more than one block; `None` = Kodak's error 0x189D.
    fn occ_mean(&self) -> Option<i64> {
        let (mut n, mut s) = (0i64, 0i64);
        for (i, &c) in self.buf.iter().enumerate() {
            if c > 1 {
                n += 1;
                s += i as i64;
            }
        }
        if n == 0 {
            return None;
        }
        s *= 1000;
        let m = cdiv(s + if s >= 0 { n / 2 } else { -(n / 2) }, n) * self.w;
        Some(cdiv(m + if m >= 0 { 500 } else { -500 }, 1000) - self.off)
    }
    fn mode(&self) -> i64 {
        let (mut best, mut bi) = (0, 0);
        for (i, &c) in self.buf.iter().enumerate() {
            if best < c {
                bi = i;
                best = c;
            }
        }
        bi as i64 * self.w - self.off
    }
}

/// Hue class 1..=120 of a relative (R, G, B) triple (the feature engine's own variant).
fn hue(r: i64, g: i64, b: i64) -> i64 {
    if r == g && g == b {
        return 1;
    }
    let h = if r >= g && g >= b {
        cdiv(((r - b) >> 1) + (r - g) * 20, r - b) + 1
    } else if r > b && b > g {
        cdiv(((r - g) >> 1) + (b - g) * 20, r - g) + 21
    } else if b >= r && r >= g {
        cdiv(((b - g) >> 1) + (b - r) * 20, b - g) + 41
    } else if r < g && g < b {
        cdiv(((b - r) >> 1) + (g - r) * 20, b - r) + 61
    } else if r <= b && b <= g {
        cdiv(((g - r) >> 1) + (g - b) * 20, g - r) + 81
    } else {
        cdiv(((g - b) >> 1) + (r - b) * 20, g - b) + 101
    };
    if h > 120 { 1 } else { h }
}

/// What a feature run leaves in the exposure record for a later run on the same frame.
#[derive(Debug, Clone, Default)]
pub struct Record {
    /// Busy blocks (flag 1).
    pub busy: i64,
    /// Candidate blocks (flag 2).
    pub cand: i64,
    /// Input 479 of this run (busy-block mean N), the candidate threshold base of the next run.
    pub in479: i64,
}

/// Output of one run: 720 inputs, the record and the 864 block flags.
pub struct Run {
    pub inp: Vec<i64>,
    pub rec: Record,
    pub flags: Vec<u8>,
}

/// Runs the engine. `planes`: 6 × 864 absolute block planes (R, G, B, N, GM, ILL); `table`: the
/// 22 table words; `sel`: selector 1/2/4/8; `orient`: −2 = unknown; `mode`: 1 (FOS preparation)
/// or 0/2 (balance; flags recomputed identically); `prev`: the mode-1 record of this frame.
/// `None` when a required histogram is empty (Kodak's 0x189D: the frame's SBA fails).
#[allow(clippy::too_many_arguments)]
pub fn run(
    planes: &[[i64; NB]; 6],
    pc: &Pcode,
    table: &[u16; 22],
    sel: i64,
    orient: i64,
    mode: i64,
    ref6: &[i64; 6],
    tabs: &Tabs,
    prev: Option<&Record>,
) -> Option<Run> {
    let w = table;
    let wb = |r: usize| (w[r / 2] >> (8 * (r % 2))) & 0xff;
    let sc = |o: usize| pc.sc(0xdc + o);
    let x7b8 = prev.map_or(0, |p| p.in479);
    let busy_thr = sc(0xc);
    let (hlo, hhi, clo, chi) = match sel {
        2 => (sc(0x4a), sc(0x4c), sc(0x46), sc(0x48)),
        1 => (sc(0x52), sc(0x54), sc(0x4e), sc(0x50)),
        4 => (sc(0x42), sc(0x44), sc(0x3e), sc(0x40)),
        _ => (sc(0x3a), sc(0x3c), sc(0x36), sc(0x38)),
    };
    let (cand_add, cand_noff) = (sc(0x58), sc(0x56));
    let mut reg = vec![Reg::new(); 20];
    let mut hist: Vec<Hist> = (0..26).map(|i| Hist::new(hist_spec(i))).collect();
    let mut rcnt = RCNT0;
    let (mut f75, mut hfeat, mut modes) = ([0i64; 75], [0i64; 19], [0i64; 9]);
    let mut flags = vec![0u8; NB];
    let (mut wsum, mut csum, mut cand) = (0i64, 0i64, 0i64);
    let (c18, c19) = if orient == 2 || orient == 6 { ((0x21, 0x24), (0, 3)) } else { ((0, 3), (0x21, 0x24)) };
    let rel = |k: usize| -> [i64; 6] { std::array::from_fn(|p| planes[p][k] - ref6[p]) };

    for k in 0..NB {
        let (row, col) = (k / COLS, k % COLS);
        let v6 = rel(k);
        let [r, g, b, n, gm, il] = v6;
        let m = tabs.mask[k];
        if w[0] & 0xff != 0 {
            reg[0].add_bits(w[0] & 0xff, &v6);
        }
        if w[21] & 2 != 0 && reg[0].mn[3] == n {
            reg[0].ex[3] = n;
            reg[0].ex[4] = gm;
            reg[0].ex[5] = il;
        }
        if w[21] & 1 != 0 && reg[0].mx[3] == n {
            reg[0].ex[0] = n;
            reg[0].ex[1] = gm;
            reg[0].ex[2] = il;
        }
        for j in 0..5 {
            if m >> j & 1 != 0 {
                let rr = j + 1;
                let byte = wb(rr);
                if byte != 0 {
                    reg[rr].add_bits(byte, &v6);
                }
                if w[8] >> j & 1 != 0 {
                    hist[1 + j].add(r);
                }
                if w[8] >> (8 + j) & 1 != 0 {
                    hist[9 + j].add(n);
                }
                if w[9] >> j & 1 != 0 {
                    hist[17 + j].add(il);
                }
                if rr == 5 && w[10] & 8 != 0 {
                    reg[5].b[3] += (n * n) >> 5;
                }
                break;
            }
        }
        if (w[7] >> 8) & 0xff != 0 {
            for (bit, h, v) in [(0x100, 0, r), (0x200, 6, g), (0x400, 7, b), (0x800, 8, n), (0x1000, 15, gm), (0x2000, 16, il)] {
                if w[7] & bit != 0 {
                    hist[h].add(v);
                }
            }
        }
        if w[10] & 8 != 0 {
            reg[0].b[3] += (n * n) >> 5;
        }
        if (w[7] & 0xff) != 0 || (w[7] & 0x4000) != 0 || (w[10] & 0x40) != 0 {
            let wt = tabs.weight[k];
            if mode != 2 {
                if wt == 0 {
                    flags[k] = 0;
                } else {
                    if !(row > 0 && row < ROWS - 1 && col > 0 && col < COLS - 1) {
                        return None; // weight on the grid edge: not in Kodak's tables
                    }
                    let (mut lo, mut hi) = (i64::MAX, i64::MIN);
                    for dr in 0..3 {
                        for dc in 0..3 {
                            let v = planes[3][(row + dr - 1) * COLS + col + dc - 1];
                            lo = lo.min(v);
                            hi = hi.max(v);
                        }
                    }
                    flags[k] = u8::from(hi - lo > busy_thr);
                }
            }
            if mode != 1 && wt != 0 && flags[k] != 1 {
                let h = hue(r, g, b);
                let c2 = il * il + gm * gm;
                if x7b8 + cand_noff <= n && hlo < h && h < hhi && clo * clo < c2 && c2 < chi * chi {
                    flags[k] |= 2;
                }
            }
            match flags[k] {
                1 => {
                    rcnt[14] += 1;
                    let nw = n * wt;
                    wsum += wt;
                    if w[7] & 0x4000 != 0 {
                        hist[14].add(n);
                    }
                    reg[14].add_bits(w[7] & 0x37, &v6);
                    if w[7] & 8 != 0 {
                        reg[14].add(3, n);
                        reg[15].add(3, nw);
                    }
                    if w[10] & 0x40 != 0 {
                        reg[14].b[3] += (n * n) >> 5;
                        reg[15].b[3] += (nw * nw) >> 5;
                    }
                    if m & 0x10 != 0 {
                        rcnt[16] += 1;
                        csum += wt;
                        reg[17].a[3] += nw;
                        if w[10] & 0x80 != 0 {
                            reg[16].b[3] += (n * n) >> 5;
                            reg[17].b[3] += (nw * nw) >> 5;
                        }
                    }
                }
                2 => {
                    let v = (cand_add + n) * wt;
                    wsum += wt;
                    cand += 1;
                    reg[15].add(3, v);
                    if w[10] & 0x40 != 0 {
                        reg[15].b[3] += (v * v) >> 5;
                    }
                }
                _ => {}
            }
        }
        if mode != 1 {
            if c18.0 <= col && col < c18.1 {
                reg[18].add(0, r);
                reg[18].add(2, b);
            } else if c19.0 <= col && col < c19.1 {
                reg[19].add(0, r);
                reg[19].add(2, b);
            }
        }
    }

    // Horizontal bands (mask bits 5..8 -> regions 6..9) and their N histograms 22..25.
    if w[3] != 0 || w[4] != 0 || w[9] != 0 {
        for (k, &mk) in tabs.mask.iter().enumerate().take(NB) {
            let v6 = rel(k);
            for j in 0..4 {
                if mk >> (5 + j) & 1 != 0 {
                    let r = 6 + j;
                    let byte = wb(r);
                    let hb = w[9] >> (8 + j) & 1 != 0;
                    if byte != 0 || hb {
                        reg[r].add_bits(byte, &v6);
                        if hb {
                            hist[22 + j].add(v6[3]);
                        }
                    }
                    break;
                }
            }
        }
    }
    // Vertical bands (mask bits 9..12 -> regions 10..13).
    if w[5] != 0 || w[6] != 0 {
        for (k, &mk) in tabs.mask.iter().enumerate().take(NB) {
            let v6 = rel(k);
            for j in 0..4 {
                if mk >> (9 + j) & 1 != 0 {
                    let r = 10 + j;
                    let byte = wb(r);
                    if byte != 0 {
                        reg[r].add_bits(byte, &v6);
                    }
                    break;
                }
            }
        }
    }
    let busy = rcnt[14];
    let busy_c = rcnt[16];

    const STD: [i64; 21] = [1, 5, 10, 15, 20, 25, 30, 35, 40, 45, 50, 55, 60, 65, 70, 75, 80, 85, 90, 95, 99];
    if w[12] & 1 != 0 {
        let slots = [28, 42, 29, 35, 36, 37, 38, 39, 40, 41, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 58];
        for (s, p) in slots.iter().zip(STD) {
            f75[*s] = hist[0].pct(p);
        }
    }
    for j in 0..5 {
        if w[12] >> (1 + j) & 1 != 0 {
            f75[30 + j] = hist[1 + j].pct(10);
            f75[53 + j] = hist[1 + j].pct(95);
        }
    }
    if w[15] & 1 != 0 {
        let slots = [0, 9, 1, 2, 3, 4, 5, 6, 7, 8, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20];
        for (s, p) in slots.iter().zip(STD) {
            f75[*s] = hist[8].pct(p);
        }
    }
    if w[15] & 0x20 != 0 {
        f75[26] = hist[13].pct(10);
        f75[27] = hist[13].pct(95);
    }
    for j in 0..4 {
        if w[15] >> (8 + j) & 1 != 0 {
            for (i, p) in [80, 90, 95, 99].into_iter().enumerate() {
                f75[59 + 4 * j + i] = hist[22 + j].pct(p);
            }
        }
    }
    if w[18] & 1 != 0 {
        for (i, p) in [10, 50, 90, 95, 99].into_iter().enumerate() {
            f75[21 + i] = hist[14].pct(p);
        }
    }
    const OCC: [(usize, u16, usize, usize); 19] = [
        (19, 0x1, 13, 0),
        (19, 0x100, 14, 1),
        (19, 0x200, 15, 2),
        (19, 0x400, 16, 3),
        (19, 0x800, 17, 4),
        (19, 0x1000, 18, 5),
        (19, 0x2, 1, 6),
        (19, 0x4, 0, 7),
        (19, 0x8, 7, 8),
        (20, 0x1, 8, 9),
        (20, 0x2, 9, 10),
        (20, 0x4, 10, 11),
        (20, 0x8, 11, 12),
        (20, 0x10, 12, 13),
        (19, 0x10, 2, 15),
        (19, 0x20, 6, 16),
        (20, 0x20, 3, 19),
        (20, 0x40, 4, 20),
        (20, 0x80, 5, 21),
    ];
    for (wd, bit, slot, h) in OCC {
        if w[wd] & bit != 0 {
            hfeat[slot] = hist[h].occ_mean()?;
        }
    }
    for (i, (bit, h)) in
        [(8, 8), (0x10, 0), (0x20, 6), (0x40, 7), (0x80, 9), (0x100, 10), (0x200, 11), (0x400, 12), (0x800, 13)]
            .into_iter()
            .enumerate()
    {
        if w[21] & bit != 0 {
            modes[i] = hist[h].mode();
        }
    }
    rcnt[15] = rcnt[14];
    rcnt[17] = rcnt[16];

    // Packer.
    let mut inp = vec![0i64; 720];
    let put = |inp: &mut Vec<i64>, base: usize, r: &Reg, cnt: i64| {
        for c in 0..6 {
            inp[base + c] = if cnt == 0 { 0 } else { cdiv(r.a[c], cnt) };
            inp[base + 6 + c] = r.mn[c];
            inp[base + 12 + c] = r.mx[c];
            inp[base + 18 + c] = r.a[c];
            inp[base + 24 + c] = r.b[c];
        }
        inp[base + 30] = r.ex[1];
        inp[base + 31] = r.ex[2];
        inp[base + 32] = r.ex[4];
        inp[base + 33] = r.ex[5];
    };
    let busy_lim = sc(0xe);
    let mut in719 = 0;
    if mode != 1 {
        if busy_lim < rcnt[14] {
            in719 = if wsum == 0 { 0 } else { cdiv(reg[15].a[3], wsum) };
        } else {
            in719 = cdiv(reg[0].a[3], rcnt[0]);
            reg[14].mn = reg[0].mn;
            reg[14].mx = reg[0].mx;
            reg[14].a = reg[0].a;
            rcnt[14] = 864;
            rcnt[15] = 864;
            rcnt[16] = rcnt[5];
            rcnt[17] = rcnt[5];
        }
    }
    for r in 0..14 {
        if wb(r) != 0 {
            put(&mut inp, 34 * r, &reg[r], rcnt[r]);
        }
    }
    if w[7] != 0 {
        if busy_lim < busy {
            put(&mut inp, 476, &reg[14], rcnt[14]);
            put(&mut inp, 510, &reg[15], rcnt[15]);
            if rcnt[16] == 0 {
                put(&mut inp, 544, &reg[5], rcnt[5]);
                put(&mut inp, 578, &reg[5], rcnt[5]);
            } else {
                put(&mut inp, 544, &reg[16], rcnt[16]);
                put(&mut inp, 578, &reg[17], rcnt[17]);
            }
        } else {
            put(&mut inp, 476, &reg[0], rcnt[0]);
            put(&mut inp, 544, &reg[5], rcnt[5]);
            put(&mut inp, 510, &reg[0], rcnt[0]);
            put(&mut inp, 578, &reg[5], rcnt[5]);
        }
    }
    inp[612] = busy;
    inp[613] = busy_c;
    inp[614] = wsum;
    inp[615] = csum;
    if mode != 1 {
        inp[616..691].copy_from_slice(&f75);
        inp[691..710].copy_from_slice(&hfeat);
        inp[710..719].copy_from_slice(&modes);
        inp[719] = in719;
    }
    let rec = Record { busy, cand, in479: inp[479] };
    Some(Run { inp, rec, flags })
}
