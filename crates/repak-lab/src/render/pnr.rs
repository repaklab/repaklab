//! Kodak's pyramid noise reduction (PNR), RGB mode: our own implementation from the decoded
//! description in `docs/re/ansel.md` (§PNR). It filters the three 12-bit planes of a colour
//! negative frame, each channel on its own, before the balance. A "sigma filter" averages, per
//! pixel, the 17-point star of neighbours that lie within a noise threshold of the centre value;
//! the threshold comes from a per-channel noise table (standard deviation by 12-bit code value)
//! scaled by the parameter file's `NoiseScale`. ISO 800 film runs a five-level Laplacian
//! pyramid, every other speed one level.
//!
//! The parameter file and the noise table are chosen by the film's ISO ([`Pnr::select`]); Kodak
//! applies the filter to a frame only inside an exposure window of that file ([`Params::applies`]).
//! [`Noise`] is the option the render path takes: off (the default), Kodak's rule, or always
//! with a strength (1.0 = Kodak's threshold multiplier). Rows are split over a bounded number
//! of threads; the result does not depend on how many.
//!
//! Data: 11 parameter files and 4 noise tables of Kodak's install (the bundle `data/kodak`).

use super::data::{Dpi, Source};
use super::{Image12, Result};

/// Film speeds that have a parameter file of their own (35 mm negative); any other speed uses
/// the default file.
pub const ISOS: [u32; 10] = [25, 100, 125, 160, 200, 400, 800, 1000, 1600, 3200];
/// Speeds of the four noise tables.
const TABLE_ISOS: [u32; 4] = [100, 200, 400, 800];
const LEVELS: usize = 4096;

pub fn params_name(iso: Option<u32>) -> String {
    match iso {
        Some(i) => format!("dataPathItems/pnr/pnr-srcType-speed-negative35-{i:04}.dpi"),
        None => "dataPathItems/pnr/pnr-srcType-speed-negative35-default.dpi".to_string(),
    }
}

pub fn table_name(iso: u32) -> String {
    format!("dataPathItems/noiseTable/negative35-{iso:04}.tbl")
}

/// What the render path is asked to do about noise.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Mode {
    /// Nothing (the default everywhere).
    #[default]
    Off,
    /// Kodak's rule: by ISO and the frame's exposure level.
    Auto,
    /// Always, with this multiplier on Kodak's thresholds (1.0 = Kodak's).
    On(f32),
}

/// The noise option: the mode and the film's ISO (0 = unknown, as Kodak without a DX code).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Noise {
    pub mode: Mode,
    pub iso: u32,
}

impl Noise {
    pub const OFF: Noise = Noise { mode: Mode::Off, iso: 0 };
}

/// The speed the user's noise slider filters with for a film of `iso` (ours): the nearest speed
/// with a parameter file of its own (by ratio, the faster of two as near), because Kodak's own
/// rule sends every other speed to the ISO 100 table, which hardly touches an ISO 500 film. Film
/// of unknown speed: 400, the middle of the range and the commonest one.
pub fn nearest_speed(iso: Option<u32>) -> u32 {
    let Some(iso) = iso.filter(|&i| i > 0) else { return 400 };
    let far = |k: u32| (k as f64 / iso as f64).ln().abs();
    ISOS.into_iter().rev().min_by(|a, b| far(*a).total_cmp(&far(*b))).unwrap_or(400)
}

/// One parameter file.
#[derive(Debug, Clone, PartialEq)]
pub struct Params {
    pub noise_scale: f64,
    pub pyr_factor: f32,
    pub levels: usize,
    pub skip_levels: usize,
    pub window: usize,
    min_high: f64,
    max_high: f64,
    min_low: f64,
    max_low: f64,
}

impl Params {
    fn parse(d: &Dpi) -> Result<Params> {
        let p = Params {
            noise_scale: d.num("NoiseScale")?,
            pyr_factor: d.num("PyrNoiseFactor")? as f32,
            levels: d.int("NumPyrLevels")?.max(1) as usize,
            skip_levels: d.int("NumSkipLevels")?.max(0) as usize,
            window: d.int("WindowSize")? as usize,
            min_high: d.num("MinHighStopExposure")?,
            max_high: d.num("MaxHighStopExposure")?,
            min_low: d.num("MinLowStopExposure")?,
            max_low: d.num("MaxLowStopExposure")?,
        };
        if p.window != 5 {
            return Err(format!("PNR: window {} (only the 5 x 5 star is known)", p.window));
        }
        Ok(p)
    }

    /// Kodak's exposure window (comparisons strict): the level is inside the high-stop range or
    /// the low-stop range.
    pub fn applies(&self, level: f64) -> bool {
        (self.min_high < level && level < self.max_high) || (self.max_low < level && level < self.min_low)
    }
}

/// Noise standard deviation per 12-bit value, R, G, B (the `.tbl` files).
#[derive(Debug, Clone)]
pub struct Table {
    cols: [Vec<f32>; 3],
}

impl Table {
    pub fn parse(text: &str) -> Result<Table> {
        let mut cols = [vec![0f32; LEVELS], vec![0f32; LEVELS], vec![0f32; LEVELS]];
        let mut n = 0;
        for l in text.lines() {
            let w: Vec<&str> = l.split_whitespace().collect();
            if w.len() != 4 || !w[0].bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let i: usize = w[0].parse().map_err(|e| format!("noise table: {l}: {e}"))?;
            if i >= LEVELS {
                return Err(format!("noise table: row {i} out of range"));
            }
            for c in 0..3 {
                cols[c][i] = w[c + 1].parse::<f64>().map_err(|e| format!("noise table: {l}: {e}"))? as f32;
            }
            n += 1;
        }
        if n != LEVELS {
            return Err(format!("noise table: {n} rows, expected {LEVELS}"));
        }
        Ok(Table { cols })
    }
}

/// All PNR data: the parameter files and noise tables.
pub struct Pnr {
    files: Vec<(u32, Params)>,
    default: Params,
    tables: Vec<Table>,
}

impl Pnr {
    pub fn load(src: &Source) -> Result<Pnr> {
        let files = ISOS
            .iter()
            .map(|&i| Ok((i, Params::parse(&Dpi::read(src, &params_name(Some(i)))?)?)))
            .collect::<Result<Vec<_>>>()?;
        let default = Params::parse(&Dpi::read(src, &params_name(None))?)?;
        let tables = TABLE_ISOS.iter().map(|&i| Table::parse(&src.text(&table_name(i))?)).collect::<Result<Vec<_>>>()?;
        Ok(Pnr { files, default, tables })
    }

    /// The bundled data, parsed once per process.
    pub fn shared() -> Result<&'static Pnr> {
        static SHARED: std::sync::OnceLock<Result<Pnr>> = std::sync::OnceLock::new();
        SHARED.get_or_init(|| Pnr::load(&Source::embedded())).as_ref().map_err(Clone::clone)
    }

    /// The parameter file and noise table for a film speed (0 = unknown): an exact match of
    /// the ten speeds, else the default file; the table by ISO range (25-125, 160-200, 400,
    /// 800-3200, anything else the 100 table).
    pub fn select(&self, iso: u32) -> (&Params, &Table) {
        let params = self.files.iter().find(|(i, _)| *i == iso).map_or(&self.default, |(_, p)| p);
        let t = match iso {
            25..=125 => 0,
            160..=200 => 1,
            400 => 2,
            800..=3200 => 3,
            _ => 0,
        };
        (params, &self.tables[t])
    }

    /// The strength to filter with, or `None` for no filtering: `Off` never, `Auto` when
    /// Kodak's window for the film's ISO contains `level` (the scene exposure level), `On` always.
    pub fn decide(&self, n: &Noise, level: f64) -> Option<f32> {
        match n.mode {
            Mode::Off => None,
            Mode::Auto => self.select(n.iso).0.applies(level).then_some(1.0),
            Mode::On(s) => Some(s),
        }
    }

    /// The first step of the Kodak path: filters the three planes of `img` in place if
    /// [`Self::decide`] says so. Returns whether it did.
    pub fn run(&self, img: &mut Image12, n: &Noise, level: f64) -> bool {
        self.run_threads(img, n, level, threads())
    }

    /// [`Self::run`] with a given number of threads (the result is the same for any).
    pub fn run_threads(&self, img: &mut Image12, n: &Noise, level: f64, threads: usize) -> bool {
        let Some(strength) = self.decide(n, level) else { return false };
        let (params, table) = self.select(n.iso);
        let (w, h) = (img.w, img.h);
        let mut plane = vec![0i16; w * h];
        for c in 0..3 {
            for (d, s) in plane.iter_mut().zip(img.data.chunks_exact(3)) {
                *d = s[c] as i16;
            }
            let out = channel(plane.clone(), w, h, params, &table.cols[c], strength, threads);
            for (d, s) in img.data.chunks_exact_mut(3).zip(out) {
                d[c] = s as u16;
            }
        }
        true
    }

    /// Filters one neutral plane (12-bit values, e.g. a B&W frame's channel mean) with the
    /// parameters of `iso`, on the green noise table (ours, beyond Kodak: Kodak runs the three
    /// planes of a B&W film with the colour tables). `strength`: 1.0 = Kodak's thresholds.
    pub fn filter_plane(&self, plane: &mut [u16], w: usize, h: usize, iso: u32, strength: f32) {
        self.filter_plane_threads(plane, w, h, iso, strength, threads())
    }

    pub fn filter_plane_threads(&self, plane: &mut [u16], w: usize, h: usize, iso: u32, strength: f32, threads: usize) {
        let (params, table) = self.select(iso);
        let out = channel(plane.iter().map(|&v| v as i16).collect(), w, h, params, &table.cols[1], strength, threads);
        for (d, s) in plane.iter_mut().zip(out) {
            *d = s as u16;
        }
    }
}

/// Threads for the row passes (bounded).
pub fn threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 16)
}

/// Thresholds per code value: the float table scaled in place, the 16-bit threshold is the
/// exact product cut towards zero (Kodak's order, so the float32 rounding accumulates alike).
struct Lut {
    f: Vec<f32>,
    s: Vec<i16>,
}

impl Lut {
    fn new(col: &[f32]) -> Lut {
        Lut { f: col.to_vec(), s: vec![0; col.len()] }
    }

    fn scale(&mut self, k: f32) {
        let k = k as f64;
        for (f, s) in self.f.iter_mut().zip(self.s.iter_mut()) {
            let p = *f as f64 * k;
            *f = p as f32;
            *s = p.trunc() as i16;
        }
    }
}

/// One channel through the pyramid (one level = the plain filter).
fn channel(g0: Vec<i16>, w: usize, h: usize, p: &Params, col: &[f32], strength: f32, threads: usize) -> Vec<i16> {
    let mut lut = Lut::new(col);
    lut.scale((p.noise_scale * strength as f64) as f32);
    let mut g: Vec<(Vec<i16>, usize, usize)> = vec![(g0, w, h)];
    for _ in 1..p.levels {
        let (a, aw, ah) = g.last().unwrap();
        let (low, lw, lh) = down(a, *aw, *ah, threads);
        let u = up(&low, lw, lh, *aw, *ah, threads);
        let (a, ..) = g.last_mut().unwrap();
        for (x, y) in a.iter_mut().zip(u) {
            *x = (*x as i32 - y as i32) as i16;
        }
        g.push((low, lw, lh));
        lut.scale(1.0f32 / p.pyr_factor);
    }
    for l in (1..p.levels).rev() {
        let (lw, lh) = (g[l].1, g[l].2);
        let low = sigma(&g[l].0, lw, lh, &lut.s, threads);
        let (a, aw, ah) = &mut g[l - 1];
        let u = up(&low, lw, lh, *aw, *ah, threads);
        for (x, y) in a.iter_mut().zip(u) {
            *x = (*x as i32 + y as i32).clamp(0, 4095) as i16;
        }
        lut.scale(p.pyr_factor);
    }
    let (a, aw, ah) = g.swap_remove(0);
    if p.skip_levels < 1 { sigma(&a, aw, ah, &lut.s, threads) } else { a }
}

/// Splits `out` (rows of `row_len`) into row bands over at most `threads` threads;
/// `f(first_row, band)`.
fn par_rows<T: Send>(out: &mut [T], row_len: usize, threads: usize, f: impl Fn(usize, &mut [T]) + Sync) {
    let rows = out.len() / row_len.max(1);
    let per = rows.div_ceil(threads.max(1)).max(1);
    if threads <= 1 || rows <= per {
        f(0, out);
        return;
    }
    std::thread::scope(|s| {
        for (k, band) in out.chunks_mut(per * row_len).enumerate() {
            let f = &f;
            s.spawn(move || f(k * per, band));
        }
    });
}

/// Index with mirrored borders that do not repeat the edge sample (-1 reads 1).
fn reflect(i: isize, n: usize) -> usize {
    if n <= 1 {
        return 0;
    }
    let period = 2 * (n as isize - 1);
    let m = i.rem_euclid(period);
    (if m >= n as isize { period - m } else { m }) as usize
}

/// The 16 neighbours of the 5 x 5 star besides the centre: (row, column) offsets.
const STAR: [(usize, usize); 16] = [
    (0, 0), (0, 2), (0, 4), (1, 1), (1, 2), (1, 3), (2, 0), (2, 1), (2, 3), (2, 4), (3, 1), (3, 2), (3, 3), (4, 0), (4, 2), (4, 4),
];

/// The sigma filter: mean of the star samples within `thr[centre]` of the centre (the centre
/// always counts), integer rounding, from unfiltered pixels.
fn sigma(a: &[i16], w: usize, h: usize, thr: &[i16], threads: usize) -> Vec<i16> {
    let mut out = vec![0i16; w * h];
    par_rows(&mut out, w, threads, |y0, band| {
        let mut pad = vec![0i32; 5 * (w + 4)];
        let stride = w + 4;
        for (r, orow) in band.chunks_exact_mut(w).enumerate() {
            let y = (y0 + r) as isize;
            for k in 0..5 {
                let src = &a[reflect(y + k as isize - 2, h) * w..][..w];
                let dst = &mut pad[k * stride..(k + 1) * stride];
                for (x, d) in dst.iter_mut().enumerate() {
                    *d = src[reflect(x as isize - 2, w)] as i32;
                }
            }
            for (x, o) in orow.iter_mut().enumerate() {
                let c = pad[2 * stride + x + 2];
                let t = thr[(c as usize).min(LEVELS - 1)] as i32;
                let (mut tot, mut n) = (c, 1);
                for &(dy, dx) in &STAR {
                    let v = pad[dy * stride + x + dx];
                    if (v - c).abs() <= t {
                        tot += v;
                        n += 1;
                    }
                }
                *o = ((tot + (n >> 1)) / n) as i16;
            }
        }
    });
    out
}

/// Halves a plane: the 3 x 3 kernel (1814, 7276, 29176) / 65536 at the even samples, truncated;
/// left and top mirror, right and bottom repeat the last sample (the first column repeats
/// instead of mirroring when the result is under 16 wide).
fn down(a: &[i16], w: usize, h: usize, threads: usize) -> (Vec<i16>, usize, usize) {
    let (ow, oh) = (w.div_ceil(2), h.div_ceil(2));
    let repeat_left = ow < 16;
    let ry = |y: isize| -> usize {
        if y < 0 { 1.min(h - 1) } else { (y as usize).min(h - 1) }
    };
    let cx = |x: isize| -> usize {
        if x < 0 { if repeat_left { 0 } else { 1.min(w - 1) } } else { (x as usize).min(w - 1) }
    };
    let mut out = vec![0i16; ow * oh];
    par_rows(&mut out, ow, threads, |y0, band| {
        for (r, orow) in band.chunks_exact_mut(ow).enumerate() {
            let y = 2 * (y0 + r) as isize;
            let rows = [&a[ry(y - 1) * w..][..w], &a[ry(y) * w..][..w], &a[ry(y + 1) * w..][..w]];
            for (j, o) in orow.iter_mut().enumerate() {
                let x = 2 * j as isize;
                let xs = [cx(x - 1), cx(x), cx(x + 1)];
                let v = |r: usize, c: usize| rows[r][xs[c]] as i32;
                let corner = v(0, 0) + v(0, 2) + v(2, 0) + v(2, 2);
                let edge = v(0, 1) + v(2, 1) + v(1, 0) + v(1, 2);
                *o = ((corner * 1814 + edge * 7276 + v(1, 1) * 29176) >> 16) as i16;
            }
        }
    });
    (out, ow, oh)
}

/// Doubles a `aw` x `ah` plane and crops to `tw` x `th`: even samples copied, odd ones the sum
/// of the neighbours shifted; the last column and row repeat. Quirk kept from Kodak's code: in
/// odd rows the columns from `t` on round up (`t` = the first multiple of 4 at or past
/// n - 7, with n = 2 aw; every column when n is under 16).
fn up(a: &[i16], aw: usize, ah: usize, tw: usize, th: usize, threads: usize) -> Vec<i16> {
    let n = 2 * aw;
    let t = if n >= 16 {
        let mut t = 4;
        while t + 7 < n {
            t += 4;
        }
        t
    } else {
        0
    };
    let mut out = vec![0i16; tw * th];
    par_rows(&mut out, tw, threads, |y0, band| {
        for (r, orow) in band.chunks_exact_mut(tw).enumerate() {
            let y = y0 + r;
            let i = y / 2;
            let row = |i: usize, x: usize| -> i32 {
                let a = &a[i * aw..][..aw];
                if x == n - 1 {
                    a[aw - 1] as i32
                } else if x % 2 == 0 {
                    a[x / 2] as i32
                } else {
                    (a[x / 2] as i32 + a[x / 2 + 1] as i32) >> 1
                }
            };
            for (x, o) in orow.iter_mut().enumerate() {
                *o = if y % 2 == 0 {
                    row(i, x)
                } else if y == 2 * ah - 1 {
                    row(ah - 1, x)
                } else {
                    (row(i, x) + row(i + 1, x) + (x >= t) as i32) >> 1
                } as i16;
            }
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: usize = 67;
    const H: usize = 45;
    static INPUT: &[u8] = include_bytes!("testdata/pnr_in.bin");
    static ISO400: &[u8] = include_bytes!("testdata/pnr_iso400.bin");
    static ISO800: &[u8] = include_bytes!("testdata/pnr_iso800.bin");

    fn fixture(b: &[u8]) -> Vec<u16> {
        crate::bytes::u16s_from_le(b)
    }

    fn pnr() -> &'static Pnr {
        Pnr::shared().unwrap()
    }

    /// The fixture (made by the reference prototype, work/decomp/pnr/pnr.py): the one-level
    /// ISO 400 filter and the five-level ISO 800 pyramid on a 67 x 45 noisy frame with edges
    /// agree exactly, for any thread count.
    #[test]
    fn matches_the_prototype() {
        let input = Image12 { w: W, h: H, data: fixture(INPUT) };
        for (iso, want) in [(400, fixture(ISO400)), (800, fixture(ISO800))] {
            assert_eq!(want.len(), W * H * 3);
            assert_ne!(want, input.data);
            for threads in [1, 3, 16] {
                let mut img = input.clone();
                assert!(pnr().run_threads(&mut img, &Noise { mode: Mode::On(1.0), iso }, 0.0, threads));
                assert!(img.data == want, "iso {iso}, {threads} threads differs from the prototype");
            }
        }
    }

    /// File and table choice, and the exposure window (strict comparisons).
    #[test]
    fn selection_and_gate() {
        let p = pnr();
        let (a, t) = p.select(400);
        assert_eq!((a.levels, a.noise_scale), (1, 1.5));
        assert!(std::ptr::eq(t, p.select(400).1) && !std::ptr::eq(t, p.select(800).1));
        let (a, t800) = p.select(800);
        assert_eq!((a.levels, a.noise_scale), (5, 1.6));
        assert!(std::ptr::eq(t800, p.select(3200).1) && std::ptr::eq(t800, p.select(1000).1));
        assert!(std::ptr::eq(p.select(125).1, p.select(25).1) && std::ptr::eq(p.select(160).1, p.select(200).1));
        assert!(std::ptr::eq(p.select(0).1, p.select(64).1) && p.select(64).0 == p.select(0).0);
        // ISO 400 and faster: every frame; slower or unknown: only -2.0 stops and thinner.
        for iso in [400, 800, 1600] {
            assert!([-3.0, -1.5, 0.0, 2.5].iter().all(|&l| p.select(iso).0.applies(l)));
        }
        for iso in [0, 100, 200, 64] {
            let a = p.select(iso).0;
            assert!(a.applies(-2.0) && !a.applies(-1.75) && !a.applies(-1.5) && !a.applies(0.0) && !a.applies(1.0));
        }
        let auto = |iso| Noise { mode: Mode::Auto, iso };
        assert_eq!(p.decide(&auto(200), 0.0), None);
        assert_eq!(p.decide(&auto(400), 0.0), Some(1.0));
        assert_eq!(p.decide(&Noise { mode: Mode::On(0.5), iso: 200 }, 0.0), Some(0.5));
        assert_eq!(p.decide(&Noise::OFF, -3.0), None);
    }

    /// Off leaves the frame alone; a flat plane survives five levels at odd sizes; a lone
    /// outlier on a flat plane is kept (no neighbour within its threshold), a small bump goes.
    #[test]
    fn off_flat_and_outlier() {
        let mut img = Image12 { w: W, h: H, data: fixture(INPUT) };
        let before = img.data.clone();
        assert!(!pnr().run(&mut img, &Noise::OFF, 0.0));
        assert!(!pnr().run(&mut img, &Noise { mode: Mode::Auto, iso: 200 }, 0.0));
        assert!(img.data == before);
        let flat = Image12 { w: 53, h: 31, data: vec![1500; 53 * 31 * 3] };
        let mut f = flat.clone();
        pnr().run(&mut f, &Noise { mode: Mode::On(1.0), iso: 800 }, 0.0);
        assert!(f.data == flat.data);
        let mut p = vec![1500u16; 20 * 20];
        let mut small = p.clone();
        p[10 * 20 + 10] = 3500;
        let kept = p.clone();
        pnr().filter_plane(&mut p, 20, 20, 400, 1.0);
        assert!(p == kept);
        small[10 * 20 + 10] = 1520;
        pnr().filter_plane(&mut small, 20, 20, 400, 1.0);
        assert!(small[10 * 20 + 10] < 1510 && small[10 * 20 + 11] <= 1502);
    }

    /// Timing of a 6-megapixel frame, one level and the pyramid (`cargo test --release -p
    /// repak-lab pnr_timing -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn pnr_timing() {
        let (w, h) = (3000, 2000);
        let mut s = 12345u32;
        let data: Vec<u16> = (0..w * h * 3)
            .map(|i| {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                (1200 + (i / 3 % w) / 4 + ((s >> 24) % 60) as usize) as u16
            })
            .collect();
        for (iso, threads) in [(400, 1), (400, threads()), (800, 1), (800, threads())] {
            let mut img = Image12 { w, h, data: data.clone() };
            let t = std::time::Instant::now();
            pnr().run_threads(&mut img, &Noise { mode: Mode::On(1.0), iso }, 0.0, threads);
            eprintln!("ISO {iso}, {threads} threads: {:.2} s", t.elapsed().as_secs_f64());
        }
    }

    /// The neutral-plane entry equals the colour path's green channel for a grey frame.
    #[test]
    fn neutral_plane_is_the_green_channel() {
        let plane: Vec<u16> = fixture(INPUT).chunks_exact(3).map(|p| p[1]).collect();
        let mut rgb = Image12 { w: W, h: H, data: plane.iter().flat_map(|&v| [v, v, v]).collect() };
        let n = Noise { mode: Mode::On(0.5), iso: 800 };
        pnr().run(&mut rgb, &n, 0.0);
        let mut g = plane;
        pnr().filter_plane(&mut g, W, H, 800, 0.5);
        assert!(rgb.data.chunks_exact(3).map(|p| p[1]).eq(g.iter().copied()));
    }
}
