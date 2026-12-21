//! DX edge codes decoded in our own software from the raw sensor trace a scan can record
//! (`scan --dx-raw`, `session::dxraw`, file `dx-raw.csv`: `ms,line,stored,ch0,ch1,ch2,ch3`), as
//! a second reading next to the PicL's own (scan.toml [dx], `session::dx`). Pure functions, no
//! hardware; our own code.
//!
//! Two modes:
//! * [`Mode::Faithful`]: the PicL (NL050A) DX reader as documented in docs/re/pic-firmware.md
//!   §10 and modelled in work/dxsim/dxsim.py (report work/reports/dx-reader-sim.txt), run on the
//!   trace with the slicer levels the scan sent (0x95). Addresses in the comments are NL050A
//!   program addresses (`[C 0x....]` = read from the code, as in the model; `[I]` = a modelling
//!   choice). It reproduces the model's decode on the 2026-12-08 captures, so its result says
//!   what the chip would have read from the same signal.
//! * [`Mode::Search`] (default, "ours"): the same reader, but the four slicer levels are not
//!   taken from the scan: for each sensor pair separately the reader is run over a grid of
//!   levels taken from the trace's own range, and the grid point with the most agreeing valid
//!   codes wins. The scanner's levels come from an empty-gate reading before the film arrives,
//!   and a level above the film base reads nothing at all (dx-reader-sim.txt, table A); the
//!   host can afford to try them all. At each grid point that finds codes the reader runs a
//!   second time with its in-code data slicers taken from the first pass's own bit readings
//!   (Otsu per clock state), kept when it scores higher: the chip's slicers misread the
//!   low-contrast B&W films (docs/re/pic-firmware.md §10.4).
//!
//! Positions: every code carries the scan line (column `line` of the trace: lines read so far)
//! at its long start bar, in `Code::pos` (the chip's codes carry TMR1 counts there instead).

use crate::session::dx::{self, Code, Vote};
use crate::session::dxdiag;
use std::path::Path;

/// One reading of the four sensors.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    /// Time, ms.
    pub ms: f64,
    /// Scan lines read when the reading came back (`None` in traces without the column).
    pub line: Option<u32>,
    /// ch0 top clock, ch1 top data, ch2 bottom clock, ch3 bottom data (0x93 order).
    pub ch: [u8; 4],
}

/// Parse a trace CSV: a header naming `ms` and `ch0`..`ch3` (and optionally `line`), as
/// written by `scan --dx-raw` (`dx-raw.csv`) and by `dx-diag --watch` (`ms,ch0,ch1,ch2,ch3`).
pub fn parse_csv(text: &str) -> Result<Vec<Sample>, String> {
    let mut lines = text.lines().enumerate();
    let (_, head) = lines.next().ok_or("empty file")?;
    let cols: Vec<&str> = head.trim().split(',').map(str::trim).collect();
    let col = |n: &str| cols.iter().position(|c| *c == n);
    let ms_i = col("ms").ok_or("no `ms` column")?;
    let line_i = col("line");
    let mut ch_i = [0usize; 4];
    for (c, slot) in ch_i.iter_mut().enumerate() {
        *slot = col(&format!("ch{c}")).ok_or(format!("no `ch{c}` column"))?;
    }
    let mut out = Vec::new();
    for (n, l) in lines {
        let l = l.trim();
        if l.is_empty() {
            continue;
        }
        let f: Vec<&str> = l.split(',').map(str::trim).collect();
        let bad = |what: &str| format!("line {}: bad {what}", n + 1);
        let get = |i: usize| f.get(i).copied().ok_or_else(|| bad("column count"));
        let ms: f64 = get(ms_i)?.parse().map_err(|_| bad("ms"))?;
        let line = match line_i {
            Some(i) => Some(get(i)?.parse().map_err(|_| bad("line"))?),
            None => None,
        };
        let mut ch = [0u8; 4];
        for c in 0..4 {
            ch[c] = get(ch_i[c])?.parse().map_err(|_| bad("channel value"))?;
        }
        out.push(Sample { ms, line, ch });
    }
    Ok(out)
}

/// The samples of a scan's capture, as `dx-raw.csv` holds them (ms rounded to 0.1 as written),
/// so a decode at the end of the scan and a later `dx-decode` of the file agree.
pub fn from_capture(samples: &[crate::session::dxraw::Sample]) -> Vec<Sample> {
    samples
        .iter()
        .map(|s| Sample {
            ms: format!("{:.1}", s.ms).parse().unwrap_or(s.ms),
            line: Some(s.line as u32),
            ch: s.ch,
        })
        .collect()
}

/// Reader parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Params {
    /// ms per Timer0 overflow: 2048 / Fosc = 0.0512 ms at 40 MHz (dx-reader-sim.txt, "round
    /// period": T0CON 0xC0 [C 0x27D2], CONFIG1H 0x26 HS + 4x PLL; 40 MHz inferred, strong).
    pub mspp: f64,
    /// The 0x91 word (0x3C at Base 16, the captured value): round period = 0x1829 / word
    /// overflows [C 0x34AC].
    pub word: u16,
    /// Slicer levels 0x166..0x169: clock top (ch0), data top (ch1), clock bottom (ch2), data
    /// bottom (ch3), as 0x95 sets them.
    pub levels: [u8; 4],
}

impl Default for Params {
    /// Base 16 with the levels of the 2026-12-08 scans (50, 97, 53, 53).
    fn default() -> Self {
        Params { mspp: 0.0512, word: 0x3C, levels: [50, 97, 53, 53] }
    }
}

/// How a [`Decoding`] was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The chip's reader with the scan's levels.
    Faithful,
    /// Our level search (the levels found are in [`Decoding::levels`]).
    Search,
}

/// One code found.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Found {
    /// As `dx::decode_type3`/`decode_type4` make it; `pos` = scan line at the long bar (if the
    /// trace has lines), `backward` = read film end first.
    pub code: Code,
    /// Time of the long start bar (forward: the sync; backward: the code end), ms.
    pub ms: f64,
}

/// Result of one decode.
#[derive(Debug, Clone, PartialEq)]
pub struct Decoding {
    pub mode: Mode,
    /// The levels the reader started with.
    pub levels: [u8; 4],
    pub found: Vec<Found>,
    pub vote: Option<Vote>,
    /// Syncs per side (top, bottom): forward, backward.
    pub syncs: [[usize; 2]; 2],
    /// Search only: level pairs that gave the best result / pairs tried on that side.
    pub grid: Option<(usize, usize)>,
    /// Search only: the in-code data slicers (clock dark, clock bright) taken from the trace's
    /// own bit readings, when they read more than the chip's slicers did ([`search`]).
    pub slicers: Option<[u8; 2]>,
}

impl Decoding {
    pub fn codes(&self) -> Vec<Code> {
        self.found.iter().map(|f| f.code).collect()
    }

    pub fn valid(&self) -> usize {
        self.found.iter().filter(|f| f.code.valid).count()
    }

    /// "top pair forward", "bottom pair backward", ... (of the voted codes).
    pub fn sides(&self) -> String {
        let mut v = Vec::new();
        for (side, name) in [(1u8, "top"), (2, "bottom")] {
            for (bw, dir) in [(false, "forward"), (true, "backward")] {
                let n = self
                    .found
                    .iter()
                    .filter(|f| f.code.valid && f.code.side == side && f.code.backward == bw)
                    .count();
                if n > 0 {
                    v.push(format!("{name} pair {dir} {n}"));
                }
            }
        }
        if v.is_empty() { "none".into() } else { v.join(", ") }
    }

    /// One line: codes, valid, vote.
    pub fn summary(&self) -> String {
        let lv = self.levels;
        let how = match self.mode {
            Mode::Faithful => format!("chip's reader, levels {},{},{},{}", lv[0], lv[1], lv[2], lv[3]),
            Mode::Search => format!(
                "levels searched: {},{},{},{}{}{}",
                lv[0],
                lv[1],
                lv[2],
                lv[3],
                self.grid.map(|(w, n)| format!(", best at {w} of {n} level pairs")).unwrap_or_default(),
                self.slicers
                    .map(|[d, b]| format!(", bit slicers {d}/{b} from the bit readings"))
                    .unwrap_or_default()
            ),
        };
        match self.vote {
            Some(v) => format!(
                "{} codes ({} valid), film code product {} generation {} ({} agreeing), {} ({how})",
                self.found.len(),
                v.valid,
                v.product,
                v.generation,
                v.votes,
                self.sides()
            ),
            None => match (self.mode, self.grid) {
                (Mode::Search, Some((_, n))) => {
                    format!("{} codes, none valid (none at any of the {n} level pairs tried)", self.found.len())
                }
                _ => format!("{} codes, none valid ({how})", self.found.len()),
            },
        }
    }
}

// ---- the reader (faithful port of work/dxsim/dxsim.py) -----------------------------------

/// A byte read as signed.
fn s8(v: i32) -> i32 {
    (v & 0xFF) as u8 as i8 as i32
}

/// 0 - v as a byte, read back signed (the firmware's `movlw 0; bsf C; subfwb f`).
fn neg8(v: i32) -> i32 {
    s8(-v)
}

/// function_045 (0x4CDA): |v| of a signed byte; -128 stays -128.
fn abs8(v: i32) -> i32 {
    let v = s8(v);
    if v < 0 { s8(-v) } else { v }
}

/// The trace at a time: linear interpolation between readings, rounded half to even (the model
/// uses Python's `round`) [I]. Times before the first reading take the first.
struct Trace<'a> {
    rows: &'a [Sample],
    i: usize,
}

impl Trace<'_> {
    fn at(&mut self, t: f64) -> [i32; 4] {
        let rows = self.rows;
        while self.i + 1 < rows.len() && rows[self.i + 1].ms <= t {
            self.i += 1;
        }
        let a = rows[self.i];
        if self.i + 1 >= rows.len() || t <= a.ms {
            return a.ch.map(i32::from);
        }
        let b = rows[self.i + 1];
        let f = (t - a.ms) / (b.ms - a.ms);
        let mut out = [0; 4];
        for k in 0..4 {
            let (x, y) = (a.ch[k] as f64, b.ch[k] as f64);
            out[k] = (x + (y - x) * f).round_ties_even() as i32;
        }
        out
    }
}

/// The reader's RAM. Field comments give the PicL RAM addresses.
struct Reader {
    period: i32,  // 0x218:0x219, Timer0 overflows per round
    level: [i32; 4], // 0x166..0x169
    to_reload: i32, // 0x1AD
    to: i32,        // 0x1AE timeout
    r: [[i32; 4]; 6], // 0x18E + 4h + c: signed run lengths, R0 = current
    cmin: [i32; 4], // 0x172.. code min/max snapshots
    cmax: [i32; 4],
    dmc_snap: [i32; 4], // 0x183/0x185
    tmin: [i32; 4],     // 0x17A.. trackers
    tmax: [i32; 4],
    dmc: [i32; 4], // 0x186..0x189: data max while clock dark
    k: i32,        // 0x211
    s212: i32,     // data slicer when the clock is bright
    s213: i32,     // data slicer when the clock is dark
    buf: u32,      // 0x1A8..0x1AB
    edge: i32,     // 0x1A6
    state: i32,    // 0x1A7
    side: i32,     // 0x1B2
    fwd: bool,     // 0x10D.2
    nbits: i32,    // 0x1AC
    ncodes: i32,   // 0x210
    bit: [i32; 4], // 0x18A..0x18D
    // ours: bookkeeping for the result
    t: f64,
    sync_t: f64,
    found: Vec<(f64, Code)>,
    syncs: [[usize; 2]; 2],
    /// Search only [ours]: in-code data slicers (clock dark, clock bright) that replace
    /// 0x213 / 0x212 at every sync; `None` = the chip's (the faithful reader).
    fixed: Option<(i32, i32)>,
    /// [ours] every bit's data reading as the bit was taken: (clock dark, data ADC).
    bits_seen: Vec<(bool, u8)>,
}

impl Reader {
    /// 0x91 -> function_038 (0x34AC).
    fn new(word: u16, levels: [u8; 4]) -> Reader {
        let word = if word == 0 { 1 } else { word as i32 }; // [C 0x3B5A] word 0 -> 1
        let lv = levels.map(i32::from);
        // seeds of the code min/max snapshots 0x172..0x179 [C 0x355C-0x35AE]
        let cmin = [lv[0], if lv[1] > 11 { lv[1] - 12 } else { 0 }, lv[2], if lv[3] > 27 { lv[3] - 28 } else { 0 }];
        let cmax = [
            if lv[0] <= 0xF3 { lv[0] + 12 } else { 0xFF },
            lv[1],
            if lv[2] <= 0xE3 { lv[2] + 28 } else { 0xFF },
            lv[3],
        ];
        Reader {
            period: 0x1829 / word, // [C 0x34AC-0x34C6]
            level: lv,
            to_reload: 23, // [C 0x34D6]
            to: 0xFF,      // [C 0x34DA]
            r: [[0; 4]; 6],
            cmin,
            cmax,
            dmc_snap: [0, cmax[1], 0, cmax[3]], // [C 0x35B2-0x35B6]
            tmin: [0xFF; 4],
            tmax: [0; 4],
            dmc: [0; 4],
            k: 0,
            s212: 0,
            s213: 0,
            buf: 0,
            edge: 0,
            state: 0,
            side: 0,
            fwd: false,
            nbits: 0,
            ncodes: 0,
            bit: [0; 4],
            t: 0.0,
            sync_t: 0.0,
            found: Vec::new(),
            syncs: [[0; 2]; 2],
            fixed: None,
            bits_seen: Vec::new(),
        }
    }

    /// function_040 (0x4622): binarise channel c; 1 = dark (ADC < L) [C 0x471C-0x4724].
    fn slicer(&self, c: usize, adc: i32) -> i32 {
        let mut l = self.level[c];
        if self.state == 0 {
            if c == 1 || c == 3 {
                // data in state 0: min(level, tracker min + 16) [C 0x467E-0x46AC]
                let t = (l - 16) & 0xFF;
                if t > self.tmin[c] {
                    l = (self.tmin[c] + 16) & 0xFF;
                }
            }
        } else if self.state == 4 || self.state == 5 {
            // data in a code: 0x213 while this round's clock bit is dark, else 0x212
            // [C 0x46C6-0x46F0]
            if c == 1 {
                l = if self.bit[0] != 0 { self.s213 } else { self.s212 };
            } else if c == 3 {
                l = if self.bit[2] != 0 { self.s213 } else { self.s212 };
            }
        }
        (adc < l) as i32
    }

    /// function_042 (0x480E): run length (+dark / -bright, saturating at +126 / -127) and the
    /// history R5..R0 with the edge flag.
    fn runlen(&mut self, c: usize) {
        let mut r0 = s8(self.r[0][c]);
        let mut new = None;
        if self.bit[c] == 1 {
            if r0 < 0 {
                new = Some(1); // [C 0x486C]
            } else {
                r0 += 1;
                if r0 == 0x7F {
                    r0 -= 1; // [C 0x4856-0x4868]
                }
                self.r[0][c] = r0;
            }
        } else if r0 > 0 {
            new = Some(-1); // [C 0x48D4]
        } else {
            r0 -= 1;
            if r0 & 0xFF == 0x80 {
                r0 += 1; // [C 0x48BE-0x48D0]
            }
            self.r[0][c] = r0;
        }
        if let Some(n) = new {
            // [C 0x48DE-0x49EC]
            for h in (1..6).rev() {
                self.r[h][c] = self.r[h - 1][c];
            }
            self.r[0][c] = n;
            self.edge |= 1 << c;
        }
    }

    /// One round (0x4F86 ..). The four channels are taken at the same instant [I].
    fn round(&mut self, adc: [i32; 4], t: f64) {
        self.t = t;
        for c in 0..4 {
            // in order: the data slicer of a code reads this round's clock bit [C 0x4F92-0x4FCA]
            self.bit[c] = self.slicer(c, adc[c]);
        }
        // the guide-sensor part (0x4FDE-0x5078) has no effect on the DX state: not modelled
        for c in 0..4 {
            self.runlen(c); // [C 0x5082-0x50AC]
        }
        self.to = (self.to - 1) & 0xFF; // [C 0x49F6]
        if self.to == 0 && self.state != 0 {
            self.state = 0;
            if self.ncodes == 0 {
                self.side = 0;
            }
            self.nbits = 0;
        }
        if self.edge == 0 {
            return; // no edge since the last clear: no state code [C 0x50B4-0x50B8]
        }
        match self.state {
            0 => self.search(&adc),
            4 | 5 => self.in_code(&adc),
            6 => self.after_code(),
            _ => self.state = 0, // [C 0x5A72]
        }
    }

    /// State-0 trackers, top [C 0x50EA-0x51C6], bottom [C 0x53D4-0x54B0].
    fn trackers0(&mut self, s: &[i32; 4], ck: usize, dc: usize) {
        let r0 = s8(self.r[0][ck]);
        let mut upd = false;
        if r0 > 0 {
            upd = true; // clock dark
        } else {
            let x = neg8(r0);
            if (0..=10).contains(&x) && x > 0 && s8(self.r[1][ck]) > 29 {
                upd = true; // bright <= 10 rounds right after a dark run > 29 [C 0x50FC-0x5120]
            }
        }
        if upd {
            if s[ck] < self.tmin[ck] {
                self.tmin[ck] = s[ck];
            } else if s[ck] > self.tmax[ck] {
                self.tmax[ck] = s[ck];
            }
            if s[dc] < self.tmin[dc] {
                self.tmin[dc] = s[dc];
            } else {
                if s[dc] > self.tmax[dc] {
                    self.tmax[dc] = s[dc];
                }
                if (1..=28).contains(&r0) && s[dc] > self.dmc[dc] {
                    self.dmc[dc] = s[dc]; // [C 0x5158-0x5176]
                }
            }
            return;
        }
        // resets [C 0x5180-0x51C6]
        let x1 = neg8(self.r[0][dc]);
        let x0 = neg8(r0);
        if x1 > 11 && x0 > 11 {
            self.tmin[dc] = 0xFF; // only the data min [C 0x51A4]
        } else if x0 > 11 {
            self.tmin[ck] = 0xFF;
            self.tmax[ck] = 0;
            self.tmin[dc] = 0xFF;
            self.tmax[dc] = 0;
            self.dmc[dc] = 0; // [C 0x51BC-0x51C6]
        }
    }

    /// Sync search, top [C 0x51CA-0x53B6], bottom [C 0x54B4-0x56A0] (docs/re/pic-firmware.md
    /// §10.2): the long bar with five data runs = forward, the short bar with three = backward.
    fn sync0(&mut self, ck: usize, dc: usize, side: usize) -> bool {
        let r = self.r;
        let bar = s8(r[1][ck]);
        if neg8(r[0][ck]) <= 5 {
            return false; // the clock must be bright > 5 rounds
        }
        if neg8(r[2][ck]) <= 5
            || neg8(r[0][dc]) <= 0
            || !(29 < bar && bar <= 83)
            || neg8(r[0][dc]) > 17
            || s8(r[1][dc]) > 25
            || neg8(r[2][dc]) > 25
            || s8(r[3][dc]) > 25
            || !(s8(r[1][dc]) > 0 && neg8(r[2][dc]) > 0 && s8(r[3][dc]) > 0)
        {
            return false;
        }
        let s3 = (r[1][dc] - r[2][dc] + r[3][dc]) & 0xFF; // [C 0x528C-0x5294]
        let d = abs8(s3 - bar);
        // three-run form: |d| <= 17, bar <= 50, data R4 bright > 5 [C 0x52AE-0x52E0]
        if d <= 17 && bar <= 50 && neg8(r[4][dc]) > 5 {
            self.state = 5; // backward [C 0x52E6-0x52F4]
            self.fwd = false;
            self.syncs[side - 1][1] += 1;
            return true;
        }
        let s5 = (s3 - r[4][dc] + r[5][dc]) & 0xFF; // [C 0x52FA-0x5308]
        let d = abs8(s5 - bar);
        let (x4, r5) = (neg8(r[4][dc]), s8(r[5][dc]));
        // five-run form needs bar >= 50 [C 0x5336-0x533C]
        if d > 17 || bar <= 49 || !(x4 > 0 && r5 > 0) || x4 > 25 || r5 > 25 {
            return false;
        }
        self.state = 4; // forward [C 0x539A-0x53A6]; type-5 record [C 0x53AA-0x53B2]
        self.fwd = true;
        self.sync_t = self.t;
        self.syncs[side - 1][0] += 1;
        true
    }

    fn search(&mut self, s: &[i32; 4]) {
        if self.side != 2 {
            // [C 0x50E2-0x50E8]
            self.trackers0(s, 0, 1);
            if self.sync0(0, 1, 1) {
                self.side = 1; // [C 0x53BE-0x53C6]
                self.f044(1);
            }
        }
        if self.side != 1 {
            // [C 0x53CE]
            self.trackers0(s, 2, 3);
            if self.sync0(2, 3, 2) {
                self.side = 2; // [C 0x56A8-0x56B0]
                self.f044(2);
            }
        }
    }

    /// function_043 (0x4A16): the round-period PLL on the last data dark + bright run, target
    /// 24 rounds, +10 % / -5 % clamps.
    fn pll(&mut self, dc: usize) {
        let x = (self.r[1][dc] - self.r[2][dc]) & 0xFF; // [C 0x4A16-0x4A3E]
        let old = self.period;
        let new = ((old * x) & 0xFFFF) / 24; // [C 0x4A52-0x4A78]
        self.period = if new > old {
            if new / 11 <= old / 10 { new } else { ((old * 11) & 0xFFFF) / 10 } // [C 0x4A8C-0x4B08]
        } else if new / 20 >= old / 21 {
            new // [C 0x4B1E-0x4B64]
        } else {
            ((old * 19) & 0xFFFF) / 20 // [C 0x4B66-0x4B9C]
        };
    }

    /// function_044 (0x4BB0): after a sync: PLL, code slicers 0x212/0x213, clears.
    fn f044(&mut self, side: i32) {
        let (ck, dc) = if side == 1 { (0, 1) } else { (2, 3) };
        self.pll(dc);
        if self.ncodes == 0 {
            // [C 0x4BC2-0x4BD2]
            self.cmin[ck] = self.tmin[ck];
            self.cmax[ck] = self.tmax[ck];
            self.cmin[dc] = self.tmin[dc];
            self.cmax[dc] = self.tmax[dc];
        }
        self.dmc_snap[dc] = self.dmc[dc]; // [C 0x4BD6]
        let h = ((self.dmc_snap[dc] - self.cmin[dc]) & 0xFF) >> 1; // [C 0x4BDA-0x4BE8]
        self.k = if self.ncodes == 0 { h } else { ((h + self.k) & 0xFF) >> 1 }; // [C 0x4BEA-0x4BFE]
        self.s212 = (self.cmax[dc] - self.k) & 0xFF; // [C 0x4C00-0x4C08]
        self.s213 = (self.k + self.cmin[dc]) & 0xFF; // [C 0x4C0A-0x4C12]
        if let Some((dark, bright)) = self.fixed {
            // [ours] the search's second pass: slicers from the trace's own bit readings
            self.s213 = dark;
            self.s212 = bright;
        }
        self.nbits = 0;
        self.edge = 0;
        self.buf = 0;
        self.to = self.to_reload; // [C 0x4C76-0x4C8E]
        self.tmin = [0xFF; 4];
        self.tmax = [0; 4];
        self.dmc = [0; 4]; // [C 0x4C9A-0x4CD4]
    }

    /// States 4/5 (0x56BC): trackers, a bit per clock run, abort, code end.
    fn in_code(&mut self, s: &[i32; 4]) {
        let side = self.side;
        let (ck, dc) = if side == 1 { (0, 1) } else { (2, 3) };
        for c in [ck, dc] {
            // [C 0x56BC-0x5734]
            if s[c] < self.tmin[c] {
                self.tmin[c] = s[c];
            } else if s[c] > self.tmax[c] {
                self.tmax[c] = s[c];
            }
        }
        let on_side = side == 1 || side == 2;
        if on_side && self.edge & (1 << ck) != 0 && abs8(self.r[0][ck]) > 5 {
            self.bits_seen.push((self.bit[ck] != 0, s[dc].clamp(0, 255) as u8)); // [ours]
            self.take_bit(ck, dc); // [C 0x5738-0x576C]
        } else if on_side && abs8(self.r[1][ck]) <= 5 {
            // abort [C 0x5776-0x57B8]
            self.state = 0;
            if self.ncodes == 0 {
                self.side = 0;
            }
            self.nbits = 0;
        }
        let side = self.side;
        if side == 1 || side == 2 {
            let ck = if side == 1 { 0 } else { 2 };
            if s8(self.r[0][ck]) > 25 {
                self.code_end(); // [C 0x57BC-0x57DE]
            }
        }
    }

    /// 0x4E4E: one data bit (1 = data dark) at the 6th round of each clock run; clock level
    /// +-1 towards equal dark and bright runs (0x4D7E).
    fn take_bit(&mut self, ck: usize, dc: usize) {
        let bit = (s8(self.r[0][dc]) > 0) as u32; // [C 0x4E9E-0x4EB8]
        if self.state == 4 {
            self.buf = self.buf << 1 | bit; // shift in at bit 0 [C 0x4CF4-0x4D00]
        } else if bit == 1 && self.nbits < 32 {
            self.buf |= 1 << self.nbits; // set bit n [C 0x4D08-0x4D4A]
        }
        self.nbits = (self.nbits + 1) & 0xFF;
        self.to = self.to_reload;
        self.edge = 0;
        let (r1, r2) = (s8(self.r[1][ck]), s8(self.r[2][ck]));
        let (dark, bright) = if r1 > 0 { (r1 & 0xFF, (-r2) & 0xFF) } else { (r2 & 0xFF, (-r1) & 0xFF) };
        if dark > bright {
            self.level[ck] = (self.level[ck] - 1) & 0xFF; // [C 0x4E38-0x4E46]
        } else if dark < bright {
            self.level[ck] = (self.level[ck] + 1) & 0xFF; // [C 0x4E26-0x4E34]
        }
    }

    /// 0x4EEE .. 0x57E6: drop the two runs after the code, check the bit count, record.
    fn code_end(&mut self) {
        if self.state == 4 {
            self.buf >>= 2; // [C 0x4EF6-0x4F0C]
            self.nbits = (self.nbits - 2) & 0xFF;
        } else {
            for _ in 0..2 {
                // clears bit n, then n-1 [C 0x4F10-0x4F62]
                if self.nbits < 32 {
                    self.buf &= !(1 << self.nbits);
                }
                self.nbits = (self.nbits - 1) & 0xFF;
            }
        }
        self.state = 6;
        self.to = (self.to_reload * 8) & 0xFF; // [C 0x57EC-0x57F0]
        self.edge = 0;
        let side = self.side;
        let (ck, dc) = if side == 1 { (0, 1) } else { (2, 3) };
        let n = self.nbits;
        let b = [self.buf as u8, (self.buf >> 8) as u8, (self.buf >> 16) as u8];
        if n == 21 || n == 12 {
            // [C 0x57FA-0x5804 / 0x58DC-0x58E6]; type 4 for 12 bits [I] (dx-read 1.7)
            self.ncodes += 1;
            let mut code = if n == 21 { dx::decode_type3(side as u8, b) } else { dx::decode_type4(side as u8, b) };
            code.backward = !self.fwd;
            // the long bar: the sync (forward), this code end (backward) [ours]
            let at = if self.fwd { self.sync_t } else { self.t };
            self.found.push((at, code));
            // data level = (min + max) / 2 of the snapshot [C 0x5862-0x5882 / 0x5944-0x5964]
            self.level[dc] = (self.cmin[dc] + self.cmax[dc]) >> 1;
            if self.ncodes == 1 {
                // [C 0x5886-0x5896]
                self.cmin[ck] = self.tmin[ck];
                self.cmax[ck] = self.tmax[ck];
                self.cmin[dc] = self.tmin[dc];
                self.cmax[dc] = self.tmax[dc];
            } else {
                // merge [C 0x589C-0x58C2]
                for q in [ck, dc] {
                    self.cmin[q] = self.cmin[q].min(self.tmin[q]);
                    self.cmax[q] = self.cmax[q].max(self.tmax[q]);
                }
            }
        } else if self.ncodes == 0 {
            self.side = 0; // [C 0x58CC-0x58D4]
        }
    }

    /// State 6 (0x59C0): on the side's clock edge back to state 0 with histories cleared.
    fn after_code(&mut self) {
        let side = self.side;
        if (side == 1 && self.edge & 1 != 0) || (side == 2 && self.edge & 4 != 0) {
            self.to = 0xFF;
            self.state = 0;
            self.edge = 0;
            for row in &mut self.r[1..] {
                *row = [0; 4]; // R1..R5 of all channels
            }
            self.tmin = [0xFF; 4];
            self.tmax = [0; 4];
            self.dmc = [0; 4];
        }
    }
}

/// Upper bound on rounds per run (as the model).
const MAX_ROUNDS: usize = 2_000_000;

/// The scan line at a time: the last reading at or before it.
fn line_at(rows: &[Sample], ms: f64) -> Option<u32> {
    let i = rows.partition_point(|s| s.ms <= ms);
    rows[i.saturating_sub(1)].line
}

/// The chip's reader over the trace with `p` (rounds every `period * mspp` ms from the first
/// reading to the last [C 0x45C4-0x45F8]).
pub fn decode(rows: &[Sample], p: &Params) -> Decoding {
    run(rows, p, Mode::Faithful)
}

fn run(rows: &[Sample], p: &Params, mode: Mode) -> Decoding {
    run_with(rows, p, mode, None).0
}

/// The reader over the trace; `slicers` (search only) replaces the in-code data slicers. Also
/// returns every bit's (clock dark, data reading).
fn run_with(rows: &[Sample], p: &Params, mode: Mode, slicers: Option<[u8; 2]>) -> (Decoding, Vec<(bool, u8)>) {
    let mut found = Vec::new();
    let mut syncs = [[0; 2]; 2];
    let mut seen = Vec::new();
    if !rows.is_empty() {
        let mut tr = Trace { rows, i: 0 };
        let mut rd = Reader::new(p.word, p.levels);
        rd.fixed = slicers.map(|[d, b]| (d as i32, b as i32));
        let (mut t, end) = (rows[0].ms, rows[rows.len() - 1].ms);
        let mut n = 0;
        while t <= end && n < MAX_ROUNDS {
            rd.round(tr.at(t), t);
            t += rd.period as f64 * p.mspp;
            n += 1;
        }
        found = rd
            .found
            .into_iter()
            .map(|(ms, mut code)| {
                code.pos = line_at(rows, ms);
                Found { code, ms }
            })
            .collect();
        syncs = rd.syncs;
        seen = rd.bits_seen;
    }
    let vote = dx::vote(&found.iter().map(|f| f.code).collect::<Vec<_>>());
    (Decoding { mode, levels: p.levels, found, vote, syncs, grid: None, slicers }, seen)
}

// ---- our level search ----------------------------------------------------------------------

/// Fractions of a channel's range (1st..99th percentile) tried as its slicer level [ours]. The
/// windows that decode on the 2026-12-08 captures are much wider than one step (report
/// work/reports/dx-soft-decoder.txt).
const FRACTIONS: [f64; 8] = [0.15, 0.25, 0.35, 0.45, 0.55, 0.65, 0.75, 0.85];

/// A channel's 1st and 99th percentile.
fn range(rows: &[Sample], c: usize) -> (f64, f64) {
    let mut v: Vec<u8> = rows.iter().map(|s| s.ch[c]).collect();
    v.sort_unstable();
    let q = |f: f64| v[((v.len() - 1) as f64 * f) as usize] as f64;
    (q(0.01), q(0.99))
}

/// Score of a run: agreeing valid codes, then valid codes, then fewer invalid ones.
fn score(d: &Decoding) -> (usize, usize, isize) {
    let v = d.valid();
    (d.vote.map_or(0, |v| v.votes), v, -((d.found.len() - v) as isize))
}

/// Our decode [ours]: per sensor pair (the other pair's levels at 0, so it never sees a dark
/// run and cannot lock the reader), the chip's reader over an 8 x 8 grid of clock/data levels
/// from the trace's own range, each grid point in two passes ([`two_pass`]); the best-scoring
/// run of either pair wins, and among equal scores the grid point nearest the middle of the
/// winning ones (the most margin to both edges).
pub fn search(rows: &[Sample], base: &Params) -> Decoding {
    let mut best: Option<Decoding> = None;
    if rows.is_empty() {
        return run(rows, base, Mode::Search);
    }
    for (ck, dc) in [(0usize, 1usize), (2, 3)] {
        let (rc, rd) = (range(rows, ck), range(rows, dc));
        // One thread per clock level; the runs are collected in (i, j) order.
        let runs: Vec<((usize, usize), Decoding)> = std::thread::scope(|s| {
            let handles: Vec<_> = FRACTIONS
                .iter()
                .enumerate()
                .map(|(i, fc)| {
                    s.spawn(move || {
                        FRACTIONS
                            .iter()
                            .enumerate()
                            .map(|(j, fd)| {
                                let mut levels = [0u8; 4];
                                levels[ck] = (rc.0 + (rc.1 - rc.0) * fc).round() as u8;
                                levels[dc] = (rd.0 + (rd.1 - rd.0) * fd).round() as u8;
                                ((i, j), two_pass(rows, &Params { levels, ..*base }))
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles.into_iter().flat_map(|h| h.join().expect("dx search thread")).collect()
        });
        let top = runs.iter().map(|(_, d)| score(d)).max().unwrap_or((0, 0, 0));
        if top.0 == 0 {
            continue;
        }
        let win: Vec<&((usize, usize), Decoding)> = runs.iter().filter(|(_, d)| score(d) == top).collect();
        let (ci, cj) = (
            win.iter().map(|((i, _), _)| *i as f64).sum::<f64>() / win.len() as f64,
            win.iter().map(|((_, j), _)| *j as f64).sum::<f64>() / win.len() as f64,
        );
        let dist = |&(i, j): &(usize, usize)| (i as f64 - ci).powi(2) + (j as f64 - cj).powi(2);
        let mut pick = win
            .iter()
            .min_by(|a, b| dist(&a.0).total_cmp(&dist(&b.0)))
            .map(|(_, d)| d.clone())
            .unwrap();
        pick.grid = Some((win.len(), runs.len()));
        if best.as_ref().is_none_or(|b| score(&pick) > score(b)) {
            best = Some(pick);
        }
    }
    best.unwrap_or_else(|| Decoding {
        mode: Mode::Search,
        levels: [0; 4],
        found: Vec::new(),
        vote: None,
        syncs: [[0; 2]; 2],
        grid: Some((0, 2 * FRACTIONS.len() * FRACTIONS.len())),
        slicers: None,
    })
}

/// Fewest bit readings per clock state, and per class within it, for [`bit_slicers`] [ours].
const MIN_BIT_READINGS: usize = 8;

/// One grid point of [`search`] [ours]: the chip's reader with `p`; then, if it found codes, once
/// more with the in-code data slicers taken from the bit readings of that first pass
/// ([`bit_slicers`]); the second pass is kept only when it scores higher.
fn two_pass(rows: &[Sample], p: &Params) -> Decoding {
    let (first, seen) = run_with(rows, p, Mode::Search, None);
    if first.found.is_empty() {
        return first;
    }
    match bit_slicers(&seen) {
        Some(sl) => {
            let (second, _) = run_with(rows, p, Mode::Search, Some(sl));
            if score(&second) > score(&first) { second } else { first }
        }
        None => first,
    }
}

/// In-code data slicers (clock dark, clock bright) from the data readings at which the reader
/// took its bits [ours]: per clock state, the split of the readings into a dark and a bright
/// class with the largest between-class variance (Otsu), placed mid-gap. The chip derives its
/// slicers 0x213 / 0x212 from the data minimum, the maximum and the maximum while the clock is
/// dark (function_044); on a low-contrast film whose bars the sensor blurs (Ilford HP5 Plus,
/// 2026-12-21) a lone bright data cell under a bright clock cell peaks well below that maximum
/// (49-71 against a film base of 75, slicer 60) and reads dark (docs/re/pic-firmware.md §10.4).
/// `None` without enough readings in each class.
fn bit_slicers(seen: &[(bool, u8)]) -> Option<[u8; 2]> {
    let mut out = [0u8; 2];
    for (slot, dark_clock) in out.iter_mut().zip([true, false]) {
        let mut hist = [0usize; 256];
        for &(d, v) in seen {
            if d == dark_clock {
                hist[v as usize] += 1;
            }
        }
        *slot = otsu(&hist)?;
    }
    Some(out)
}

/// Otsu's threshold of a histogram: `t` with `v < t` = dark; the middle of the best plateau
/// (a gap between the classes keeps the same split). `None` with fewer than
/// [`MIN_BIT_READINGS`] in either class.
fn otsu(hist: &[usize; 256]) -> Option<u8> {
    let n: usize = hist.iter().sum();
    let total: f64 = hist.iter().enumerate().map(|(v, &c)| v as f64 * c as f64).sum();
    let (mut n0, mut s0) = (0usize, 0.0f64);
    let mut best: Option<(f64, usize, usize)> = None; // variance, first t, last t
    for t in 1..256 {
        n0 += hist[t - 1];
        s0 += (t - 1) as f64 * hist[t - 1] as f64;
        let n1 = n - n0;
        if n0 < MIN_BIT_READINGS || n1 < MIN_BIT_READINGS {
            continue;
        }
        let (m0, m1) = (s0 / n0 as f64, (total - s0) / n1 as f64);
        let var = n0 as f64 * n1 as f64 * (m1 - m0).powi(2);
        match best {
            Some((b, first, last)) if var == b && last + 1 == t => best = Some((b, first, t)),
            Some((b, ..)) if var <= b => {}
            _ => best = Some((var, t, t)),
        }
    }
    best.map(|(_, first, last)| (first + last).div_ceil(2) as u8)
}

// ---- stored strips -------------------------------------------------------------------------

/// The levels the PicL ran with after the guide step (applied levels, else the EEPROM's).
pub fn levels_from_guide(g: &dxdiag::Guide) -> [u8; 4] {
    match &g.decision {
        dxdiag::Decision::Apply { levels, .. } => [levels[0], levels[1], levels[2], levels[3]],
        dxdiag::Decision::Skip(_) => [g.ee[0], g.ee[1], g.ee[2], g.ee[3]],
    }
}

/// Faithful and searched decodes of one trace.
#[derive(Debug, Clone)]
pub struct Both {
    /// `None` when the scan's levels are unknown.
    pub faithful: Option<Decoding>,
    pub ours: Decoding,
}

impl Both {
    pub fn run(rows: &[Sample], levels: Option<[u8; 4]>) -> Both {
        let base = Params::default();
        Both {
            faithful: levels.map(|levels| decode(rows, &Params { levels, ..base })),
            ours: search(rows, &base),
        }
    }

    /// The scan log's `dx-soft:` line.
    pub fn line(&self) -> String {
        format!(
            "dx-soft: {}; chip's reader on the same trace: {}; decoded from {}",
            self.ours.summary(),
            self.faithful.as_ref().map_or("scan levels unknown".into(), Decoding::summary),
            crate::session::dxraw::FILE
        )
    }
}

/// Decode `dir/dx-raw.csv` with the levels of `dir/scan.toml` ([guide] dx_levels); `None`
/// without a trace.
pub fn read_dir(dir: &Path) -> Result<Option<Both>, String> {
    read_with(dir, crate::meta::ScanMeta::read_dir(dir).ok().and_then(|m| m.dx_levels()))
}

/// The samples of `dir/dx-raw.csv`; `None` without a trace.
fn read_trace(dir: &Path) -> Result<Option<Vec<Sample>>, String> {
    let p = dir.join(crate::session::dxraw::FILE);
    let text = match crate::pack::read_to_string(&p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", p.display())),
    };
    parse_csv(&text).map(Some).map_err(|e| format!("{}: {e}", p.display()))
}

/// Our decode ([`search`]) of `dir/dx-raw.csv`; `None` without a trace.
pub fn search_dir(dir: &Path) -> Result<Option<Decoding>, String> {
    Ok(read_trace(dir)?.map(|rows| search(&rows, &Params::default())))
}

/// Decode `dir/dx-raw.csv` with `levels`; `None` without a trace.
fn read_with(dir: &Path, levels: Option<[u8; 4]>) -> Result<Option<Both>, String> {
    Ok(read_trace(dir)?.map(|rows| Both::run(&rows, levels)))
}

/// The film code of one strip (product, generation) and a line saying where it came from: the
/// scanner's own reader (scan.toml [dx]) when at least [`dx::MIN_VOTES`] valid codes agree;
/// otherwise our decoder's on the raw sensor trace (dx-raw.csv, if the scan recorded it, with
/// at least [`dx::MIN_VOTES`] agreeing valid codes). The one rule the CLI's `frames` and the
/// GUI's export share.
///
/// `meta`: the strip's scan.toml if already parsed (else it is read from `dir`); `ours`: gives
/// our decode ([`search_dir`]'s result), called only when the scanner's reading is not enough.
pub fn scan_film_code<'a>(
    dir: &Path,
    meta: Option<&crate::meta::ScanMeta>,
    ours: impl FnOnce() -> &'a Result<Option<Decoding>, String>,
) -> (Option<(i16, i16)>, String) {
    let chip = match meta {
        Some(m) => dx::read_meta(m),
        None => match crate::meta::ScanMeta::read_dir(dir) {
            Ok(m) => dx::read_meta(&m),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        },
    };
    let chip = match chip {
        Ok(Some(r)) => match r.vote.filter(|v| v.votes >= dx::MIN_VOTES) {
            Some(v) => {
                return (
                    Some((v.product as i16, v.generation as i16)),
                    format!("film code {}-{} from {} (the scanner's reader)", v.product, v.generation, crate::meta::SCAN_FILE),
                );
            }
            None => "no film code with enough agreeing readings".to_string(),
        },
        Ok(None) => "no film code read".to_string(),
        Err(e) => format!("film code unreadable: {e}"),
    };
    match ours().as_ref().map(|d| d.as_ref().and_then(|d| d.vote).filter(|v| v.votes >= dx::MIN_VOTES)) {
        Ok(Some(v)) => (
            Some((v.product as i16, v.generation as i16)),
            format!(
                "film code {}-{} from our decoder ({}, {} agreeing); the scanner's reader: {chip}",
                v.product,
                v.generation,
                crate::session::dxraw::FILE,
                v.votes
            ),
        ),
        Ok(None) => (None, chip),
        Err(e) => (None, format!("{chip}; our decoder: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 21-bit code with even parity.
    fn code_bits(product: u32, gen_: u32, field: u32) -> u32 {
        let raw = product << 14 | gen_ << 9 | field << 2;
        if raw.count_ones() % 2 == 1 { raw | 1 } else { raw }
    }

    /// A synthetic trace of `codes` on one side, with cells of 60 ms (~11 rounds), read in film
    /// order (`backward` reverses time). Film order of a code, from the reader's rules: the long
    /// bar (5 cells clock dark, data dark/bright/dark/bright/dark), a gap cell (clock and data
    /// bright), 21 bit cells (clock dark, bright, ...; data dark = 1, bit 20 first), one cell
    /// clock bright with data bright, the short bar (3 cells clock dark, data dark/bright/dark),
    /// then the film base.
    fn trace(codes: &[u32], side: usize, backward: bool) -> Vec<Sample> {
        const CELL: f64 = 60.0;
        let mut cells: Vec<(bool, bool)> = vec![(false, false); 20];
        for &raw in codes {
            cells.extend([(true, true), (true, false), (true, true), (true, false), (true, true)]);
            cells.push((false, false));
            for i in 0..21 {
                cells.push((i % 2 == 0, raw >> (20 - i) & 1 == 1));
            }
            cells.push((false, false));
            cells.extend([(true, true), (true, false), (true, true)]);
            cells.extend(vec![(false, false); 12]);
        }
        if backward {
            cells.reverse();
        }
        let (dark, base) = (30u8, 140u8);
        let total = cells.len() as f64 * CELL;
        let mut rows = Vec::new();
        let mut t = 0.0;
        while t < total {
            let (clock, data) = cells[(t / CELL) as usize];
            let mut ch = [base; 4];
            let (ck, dc) = if side == 1 { (0, 1) } else { (2, 3) };
            ch[ck] = if clock { dark } else { base };
            ch[dc] = if data { dark } else { base };
            rows.push(Sample { ms: t, line: Some((t / 2.0) as u32), ch });
            t += 4.8;
        }
        rows
    }

    /// Known bits in, the same bits out: forward on the top pair, backward on the bottom, in
    /// both modes; positions are the lines at the long bars, in time order.
    #[test]
    fn synthetic_codes_decode_exactly() {
        let codes: Vec<u32> = (0..4).map(|f| code_bits(95, 14, 10 + f)).collect();
        let p = Params { levels: [80, 80, 80, 80], ..Params::default() };
        for (side, backward) in [(1u8, false), (2, true)] {
            let rows = trace(&codes, side as usize, backward);
            for d in [decode(&rows, &p), search(&rows, &p)] {
                let got: Vec<u32> = d.found.iter().map(|f| f.code.bits).collect();
                let mut want = codes.clone();
                if backward {
                    want.reverse();
                }
                assert_eq!(got, want, "side {side} backward {backward} {:?}", d.mode);
                assert!(d.found.iter().all(|f| f.code.valid && f.code.side == side && f.code.backward == backward));
                let v = d.vote.unwrap();
                assert_eq!((v.product, v.generation, v.votes), (95, 14, 4));
                assert!(d.found.windows(2).all(|w| w[0].code.pos < w[1].code.pos));
            }
        }
    }

    /// Film base with slow drift and sensor noise, no barcode: nothing.
    #[test]
    fn no_barcode_no_codes() {
        let rows: Vec<Sample> = (0..20_000)
            .map(|i| {
                let n = ((i * 7919) % 13) as u8;
                let drift = ((i / 500) % 20) as u8;
                Sample { ms: i as f64 * 4.8, line: None, ch: [120 + n + drift, 140 + n, 70 + n + drift, 40 + n] }
            })
            .collect();
        assert!(decode(&rows, &Params::default()).found.is_empty());
        assert!(search(&rows, &Params::default()).found.is_empty());
    }

    /// Two codes of an Ilford HP5 Plus roll (scan 2026-12-21_2104, Base 16, top pair; frames 6
    /// and 7 of DX 109-9). The sensor blurs the bars of this low-contrast film: a lone bright
    /// data cell under a bright clock cell peaks at 49-71 while the chip's slicer 0x212 sits at
    /// the film base minus half the dark-clock swing. With the chip's in-code slicers frame 7
    /// misreads (product 111, bad parity); with the slicers from the bit readings both read.
    #[test]
    fn hp5_bits_read_with_slicers_from_the_bit_readings() {
        let rows = parse_csv(include_str!("testdata/dx-hp5-excerpt.csv")).unwrap();
        let chip = run(&rows, &Params { levels: [13, 34, 0, 0], ..Params::default() }, Mode::Search);
        let got: Vec<(u8, bool)> = chip.found.iter().map(|f| (f.code.product, f.code.valid)).collect();
        assert_eq!(got, [(109, true), (111, false)]);
        let d = search(&rows, &Params::default());
        assert!(d.slicers.is_some());
        let got: Vec<(u8, u8, Option<i16>, bool)> =
            d.found.iter().map(|f| (f.code.product, f.code.generation, f.code.field, f.code.valid)).collect();
        assert_eq!(got, [(109, 9, Some(6), true), (109, 9, Some(7), true)]);
    }

    /// The two hardware captures of 2026-12-08 (Kodak Portra 160, DX 95-14; gitignored, skipped
    /// when absent): both modes read 95-14 with at least as many valid codes as the chip did.
    #[test]
    fn captures_decode_to_95_14() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../work/captures/dx-raw");
        for (name, chip, side, backward) in [("2026-12-08_2225", 71, 1u8, false), ("2026-12-08_2234", 76, 2, true)] {
            let dir = root.join(name);
            if !dir.join(crate::session::dxraw::FILE).exists() {
                eprintln!("skipped: {} not present", dir.display());
                continue;
            }
            let both = read_dir(&dir).unwrap().unwrap();
            eprintln!("{name}: {}", both.line());
            for d in [both.faithful.as_ref().unwrap(), &both.ours] {
                let v = d.vote.unwrap();
                assert_eq!((v.product, v.generation), (95, 14), "{name} {:?}", d.mode);
                assert!(v.votes >= chip, "{name} {:?}: {} < chip {chip}", d.mode, v.votes);
                assert!(d.found.iter().all(|f| f.code.side == side && f.code.backward == backward));
                assert!(d.found.iter().all(|f| f.code.pos.is_some()));
            }
            // the chip's own reading of the same scan
            let r = dx::read_dir(&dir).unwrap().unwrap();
            assert_eq!(r.vote.unwrap().votes, chip);
        }
    }
}
