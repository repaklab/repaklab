//! Frame finding on a scanned strip, after the original's post-scan framing (TLB
//! `CiBufferStrip::iFramePictures` and its helpers; the rules in our words are in
//! `docs/re/capture-scan.md` §10). Pure computation: no USB, no files, no image encoding.
//!
//! The input is one statistic per *framing line* (a block of [`Format::decimation`] strip lines):
//! 255 − the 8-bit mean transmission for negatives (film base low, pictures high), the mean
//! itself for positives. Frames are runs of framing lines above a threshold that is picked from
//! the histogram and then tuned so that as many runs as possible have the nominal frame length;
//! frames without a usable gap are filled in between found frames and extrapolated towards both
//! ends of the strip. Every frame has the nominal length ([`Format::length`] strip lines) and the
//! full line width, as in the original.

/// Framing constants of one scan resolution (TLB `CiConfigScan` per-resolution entry).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub name: &'static str,
    /// Nominal picture length along the film, strip lines (DPI +0x6C).
    pub length: usize,
    /// Nominal frame pitch, strip lines (DPI +0x70).
    pub pitch: usize,
    /// Strip lines per framing line (DPI +0x88; also the G/B registration step).
    pub decimation: usize,
    /// Pixels per line (DPI +0x68).
    pub pixels: usize,
}

/// 35 mm full frame at Base 16 (2000 px).
pub const BASE16: Format = Format {
    name: "Base 16",
    length: 3000,
    pitch: 3206,
    decimation: 8,
    pixels: 2000,
};
/// 35 mm full frame at Base 8 (1500 px).
pub const BASE8: Format = Format {
    name: "Base 8",
    length: 2250,
    pitch: 2405,
    decimation: 6,
    pixels: 1500,
};
/// 35 mm full frame at Base 4 (1000 px).
pub const BASE4: Format = Format {
    name: "Base 4",
    length: 1500,
    pitch: 1603,
    decimation: 4,
    pixels: 1000,
};

/// Film height covered by the line, micrometres (TLB constant 23 700, DPI +0x60); with 25 400
/// µm per inch it turns the framing-image height into framing lines per inch.
pub const LINE_HEIGHT_UM: usize = 23_700;

impl Format {
    /// Framing lines skipped at both ends of a long strip (more than 10 pitches): one inch of
    /// film [I: the getter's meaning is inferred].
    pub fn edge_skip(&self) -> usize {
        (self.pixels / self.decimation) * 25_400 / LINE_HEIGHT_UM
    }

    /// This resolution's constants for picture format `k`: the full frame's length and pitch
    /// scaled by [`Kind::scale`] (ours; TLB knows the full frame only).
    pub fn of_kind(&self, k: Kind) -> Format {
        let ((ln, ld), (pn, pd)) = k.scale();
        Format {
            length: self.length * ln / ld,
            pitch: self.pitch * pn / pd,
            ..*self
        }
    }
}

/// Picture format on 135 film (ours, docs/design/frame-geometry.md; the original frames the
/// 24 x 36 mm frame only, its other sizes are APS print formats).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// 24 x 36 mm, pitch 38 mm (8 perforations): TLB's frame.
    Full,
    /// Half frame 18 x 24 mm (portrait), pitch 19 mm (4 perforations).
    Half,
    /// Panorama 24 x 65 mm (Hasselblad XPan / Fuji TX), pitch taken as 68 mm [I].
    XPan,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Full, Kind::Half, Kind::XPan];

    pub fn name(self) -> &'static str {
        match self {
            Kind::Full => "full",
            Kind::Half => "half",
            Kind::XPan => "xpan",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.name().eq_ignore_ascii_case(s.trim()))
    }

    /// Picture length and pitch along the film as fractions of the full frame's (36 and 38 mm).
    pub fn scale(self) -> ((usize, usize), (usize, usize)) {
        match self {
            Kind::Full => ((1, 1), (1, 1)),
            Kind::Half => ((1, 2), (1, 2)),
            Kind::XPan => ((65, 36), (68, 38)),
        }
    }
}

/// Which picture format(s) to frame a strip with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Choice {
    /// Pick the roll's format from its picture runs; full frames and panoramas may mix.
    #[default]
    Auto,
    /// One format for the whole strip (`Force(Kind::Full)` is exactly the original's framing).
    Force(Kind),
}

impl Choice {
    /// `auto`, `full`, `half` or `xpan`.
    pub fn parse(s: &str) -> Option<Choice> {
        if s.trim().eq_ignore_ascii_case("auto") {
            Some(Choice::Auto)
        } else {
            Kind::parse(s).map(Choice::Force)
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Choice::Auto => "auto",
            Choice::Force(k) => k.name(),
        }
    }
}

/// Film type for the statistic's polarity (TLB `FILM_COLOR`: positive = 2, the rest inverted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Film {
    Negative,
    Positive,
}

/// The framing statistic of one framing line from its 8-bit mean R, G, B transmission.
pub fn statistic(film: Film, rgb: [u8; 3]) -> u8 {
    let m = ((rgb[0] as u32 + rgb[1] as u32 + rgb[2] as u32) / 3) as u8;
    match film {
        Film::Positive => m,
        Film::Negative => 255 - m,
    }
}

/// Builds the framing statistic from corrected, registered strip lines (R, G, B interleaved).
pub struct Statistic {
    film: Film,
    decimation: usize,
    acc: [u64; 3],
    samples: u64,
    lines: usize,
    out: Vec<u8>,
}

impl Statistic {
    pub fn new(film: Film, decimation: usize) -> Statistic {
        Statistic {
            film,
            decimation: decimation.max(1),
            acc: [0; 3],
            samples: 0,
            lines: 0,
            out: Vec::new(),
        }
    }

    /// One line of corrected 16-bit samples, R, G, B per pixel.
    pub fn push(&mut self, line: &[u16]) {
        for px in line.chunks_exact(3) {
            for c in 0..3 {
                self.acc[c] += px[c] as u64;
            }
        }
        self.samples += (line.len() / 3) as u64;
        self.lines += 1;
        if self.lines == self.decimation {
            let n = self.samples.max(1);
            let rgb = self.acc.map(|a| ((a / n) >> 8) as u8);
            self.out.push(statistic(self.film, rgb));
            self.acc = [0; 3];
            self.samples = 0;
            self.lines = 0;
        }
    }

    /// The statistic per complete framing line.
    pub fn finish(self) -> Vec<u8> {
        self.out
    }
}

/// How a frame was found (the original's log codes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    /// A run of picture lines of about the nominal length (or two frames without a gap).
    Picture = 1,
    /// Placed evenly between two found frames that are more than one pitch apart.
    Between = 2,
    /// Extrapolated towards the start of the strip.
    Beginning = 3,
    /// Extrapolated towards the end of the strip.
    End = 4,
    /// Ours: in the inch TLB skips at a strip end ([`extend_ends`]); may be leader, so its box
    /// starts unticked.
    Edge = 5,
    /// Placed blindly at the nominal pitch (nothing found).
    Blind = 9,
}

/// One frame, in strip lines (registered lines, 0 = first stored line) and pixels, inclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame {
    pub first_line: usize,
    pub last_line: usize,
    pub first_px: usize,
    pub last_px: usize,
    pub found: Found,
}

/// Result of [`find`].
#[derive(Debug, Clone)]
pub struct Framing {
    pub frames: Vec<Frame>,
    /// Threshold the picture runs were taken at (None: blind placement).
    pub threshold: Option<u8>,
    /// Framing lines ignored at each end for the threshold and the runs.
    pub skip: usize,
    /// Runs of picture lines at the threshold, framing lines (start, length).
    pub runs: Vec<(usize, usize)>,
}

/// A frame slot in framing lines: start, length, how.
type Slot = Option<(i64, i64, Found)>;

struct Ctx {
    /// Prefix sum of the picture lines: `pre[k]` counts those before line `k`.
    pre: Vec<usize>,
    p: i64,
    l: i64,
    slots: Vec<Slot>,
}

impl Ctx {
    /// Picture lines in `[a, b)`, clipped to the strip.
    fn count(&self, a: i64, b: i64) -> usize {
        let n = (self.pre.len() - 1) as i64;
        let (a, b) = (a.clamp(0, n) as usize, b.clamp(0, n) as usize);
        if b > a { self.pre[b] - self.pre[a] } else { 0 }
    }

    fn put(&mut self, start: i64, len: i64, how: Found) {
        let i = 2 * start / self.p;
        if i >= 0 && (i as usize) < self.slots.len() {
            self.slots[i as usize] = Some((start, len, how));
        }
    }

    /// Start of the frame of length `l` within `[pos, pos + gap)` that covers the most picture
    /// lines; ties go to the start closest to the window's middle (`iFramingEstimatePlacement`).
    fn estimate(&self, gap: i64, pos: i64) -> i64 {
        let half = gap / 2;
        let mut best = (0usize, i64::MAX, pos + half);
        for i in 0..gap.max(0) {
            let a = pos + i;
            let n = self.count(a, a + self.l);
            let m = (i - half).abs();
            if n > best.0 || (n == best.0 && n > 0 && m < best.1) {
                best = (n, m, a);
            }
        }
        if best.0 == 0 { pos + half } else { best.2 }
    }
}

/// Histogram threshold (TLB `sub_10005d20` with argument 0): the first dominant peak from the
/// low end (the film base), then its upper flank.
fn auto_threshold(hist: &[u32; 256], total: usize) -> i64 {
    let min_peak = (total / 150) as u32;
    let (mut max, mut peak) = (0u32, 0usize);
    for (i, &h) in hist.iter().enumerate().take(250) {
        if max > min_peak && h < max * 3 / 5 {
            break;
        }
        if h > max {
            max = h;
            peak = i;
        }
    }
    let mut lo = peak;
    while lo != 0 && hist[lo] >= max / 20 {
        lo -= 1;
    }
    let lim = (peak + 50).min(255);
    let mut hi = peak;
    while hi < lim && hist[hi] >= max / 10 {
        hi += 1;
    }
    let (peak, lo, hi) = (peak as i64, lo as i64, hi as i64);
    if (peak - lo) * 4 < hi - peak {
        let mut t = peak;
        while t < 255 && hist[t as usize] >= max / 2 {
            t += 1;
        }
        t
    } else {
        hi + (hi - peak) / 2
    }
}

/// The bin where the cumulative histogram passes 2 % (TLB `sub_10005d20` with a negative
/// argument: the fallback when the peak threshold gives fewer than two runs).
fn percentile_threshold(hist: &[u32; 256]) -> i64 {
    let limit = hist.iter().map(|&h| h as f64).sum::<f64>() * 0.02;
    let mut acc = 0.0;
    for (i, &h) in hist.iter().enumerate().take(250) {
        acc += h as f64;
        if acc > limit {
            return i as i64;
        }
    }
    250
}

/// Runs of picture lines (`stat` above `t`) in `[s, e]` and their counts (nominal, too long,
/// too short), as `iFramingCreateOnesArray`: nominal = more than 95 % and less than 115 % of `l`.
fn runs_of(stat: &[u8], t: i64, s: usize, e: usize, l: i64) -> (Vec<(usize, usize)>, [usize; 3]) {
    let mut runs = Vec::new();
    let mut start = None;
    for (i, &v) in stat.iter().enumerate().take(e + 1).skip(s) {
        match (v as i64 > t, start) {
            (true, None) => start = Some(i),
            (false, Some(a)) => {
                runs.push((a, i - a));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(a) = start {
        runs.push((a, e + 1 - a));
    }
    let (lo, hi) = nominal_window(l);
    let mut counts = [0; 3];
    for &(_, n) in &runs {
        let n = n as i64;
        if lo < n && n < hi {
            counts[0] += 1;
        } else if n >= hi {
            counts[1] += 1;
        } else {
            counts[2] += 1;
        }
    }
    (runs, counts)
}

/// Is there picture content in the direction of travel from `a` towards `b`
/// (`sub_10006630`)? Extrapolation stops where the film runs out of pictures.
fn content(runs: &[(usize, usize)], a: i64, b: i64, gap: i64) -> bool {
    let mut r = runs.iter().map(|&(s, n)| (s as i64, n as i64));
    if a < b {
        match r.clone().find(|&(s, n)| a <= s + n) {
            None => r.next_back().is_some_and(|(s, n)| b <= s + n),
            Some((s, n)) => s - a <= gap * 20 || s + n < b - 10,
        }
    } else if b < a {
        match r.rfind(|&(s, _)| s + gap * 2 <= a) {
            None => false,
            Some((s, n)) => a - n - s <= gap * 20 || 10 < s,
        }
    } else {
        false
    }
}

/// Finds the frames of a strip of `lines` strip lines from its framing statistic `stat` (one
/// value per framing line, see [`Statistic`]).
pub fn find(stat: &[u8], lines: usize, fmt: &Format) -> Framing {
    let d = fmt.decimation.max(1);
    let n = stat.len();
    let p = (fmt.pitch / d) as i64;
    let l = (fmt.length / d) as i64;
    let nslots = if p > 0 { 2 * n / p as usize } else { 0 };
    let mut out = Framing {
        frames: Vec::new(),
        threshold: None,
        skip: 0,
        runs: Vec::new(),
    };
    if nslots < 1 {
        return out;
    }
    let skip = if (p as usize) * 10 < n { fmt.edge_skip() } else { 0 };
    out.skip = skip;
    let mut slots = None;
    if n > 2 * skip + 1 {
        let (s, e) = (skip, n - skip - 1);
        let mut hist = [0u32; 256];
        for &v in &stat[s..=e] {
            hist[v as usize] += 1;
        }
        let at = |t: i64| runs_of(stat, t, s, e, l);
        let (t0, (runs0, c0)) = {
            let t = auto_threshold(&hist, e - s + 1);
            let r = at(t);
            if r.0.len() < 2 {
                let t = percentile_threshold(&hist);
                (t, at(t))
            } else {
                (t, r)
            }
        };
        if !runs0.is_empty() {
            // Raise the threshold while runs are too long, then lower it while runs are too
            // short, keeping the threshold with the most nominal-length runs.
            let (mut best, mut best_t) = (c0[0], t0);
            let (mut t, mut c) = (t0, c0);
            while t > 0 && t < 250 && c[1] > 0 {
                t += 2;
                c = at(t).1;
                if c[0] > best {
                    (best, best_t) = (c[0], t);
                } else if c[0] < best {
                    break;
                }
            }
            let (mut t, mut runs, mut c) = (t0, runs0.len(), c0);
            let mut last = c0[0];
            while (26..=255).contains(&t) && !(c[2] < 1 && runs > 1) {
                t -= 2;
                let r = at(t);
                (runs, c) = (r.0.len(), r.1);
                if c[0] > best {
                    (best, best_t, last) = (c[0], t, c[0]);
                } else if c[0] < last {
                    break;
                }
            }
            let (runs, _) = at(best_t);
            out.threshold = Some(best_t.clamp(0, 255) as u8);
            let mut pre = Vec::with_capacity(n + 1);
            pre.push(0usize);
            for (i, &v) in stat.iter().enumerate() {
                pre.push(pre[i] + usize::from(s <= i && i <= e && v as i64 > best_t));
            }
            let mut ctx = Ctx {
                pre,
                p,
                l,
                slots: vec![None; nslots],
            };
            find_pictures(&mut ctx, &runs, s as i64, e as i64, skip > 0);
            out.runs = runs;
            if ctx.slots.iter().any(Option::is_some) {
                slots = Some(ctx.slots);
            }
        }
    }
    let slots = slots.unwrap_or_else(|| blind(n as i64, p, l, nslots));
    let len = fmt.length as i64 - 1;
    for (start, _, how) in slots.into_iter().flatten() {
        if start == 0 {
            continue;
        }
        let first = (start * d as i64).max(0);
        let last = (start * d as i64 + len).min(lines as i64 - 1);
        if last <= first {
            continue;
        }
        out.frames.push(Frame {
            first_line: first as usize,
            last_line: last as usize,
            first_px: 0,
            last_px: fmt.pixels - 1,
            found: how,
        });
    }
    if skip > 0
        && let Some(t) = out.threshold
    {
        extend_ends(&mut out.frames, lines, fmt, |a, b| {
            let (a, b) = (a / d, (b / d).min(n.saturating_sub(1)));
            let ones = stat[a..=b].iter().filter(|&&v| v > t).count();
            ones * 2 > b - a
        });
    }
    out
}

/// Ours, not TLB's: TLB never frames into the inch it skips at each end of a long strip, so a
/// picture there is lost (2026-12-20, a roll's first and last frames). While at least two
/// thirds of a frame fits between the outermost frame and the strip end, one more frame goes
/// there at the strip's own pitch (median distance between its frames), cut at the strip end,
/// if `content(first, last)` says at least half of it reads as picture at the strip's
/// threshold. A fogged leader or taped tail reads so too (the line means cannot tell it from a
/// dense end frame), so these frames are [`Found::Edge`] and their boxes start unticked: the
/// picture is not lost, and a blank one is not exported.
fn extend_ends(frames: &mut Vec<Frame>, lines: usize, fmt: &Format, content: impl Fn(usize, usize) -> bool) {
    if frames.len() < 2 {
        return;
    }
    let mut steps: Vec<usize> = frames.windows(2).map(|w| w[1].first_line - w[0].first_line).collect();
    steps.sort_unstable();
    let pitch = steps[steps.len() / 2] as i64;
    let len = fmt.length as i64;
    let (lines, need) = (lines as i64, len * 2 / 3);
    let frame = |a: i64, how| Frame {
        first_line: a.max(0) as usize,
        last_line: (a + len - 1).min(lines - 1) as usize,
        first_px: 0,
        last_px: fmt.pixels - 1,
        found: how,
    };
    for _ in 0..3 {
        let a = frames[0].first_line as i64 - pitch;
        let f = frame(a, Found::Edge);
        if (a + len).min(lines) - a.max(0) < need || !content(f.first_line, f.last_line) {
            break;
        }
        frames.insert(0, f);
    }
    for _ in 0..3 {
        let a = frames[frames.len() - 1].first_line as i64 + pitch;
        let f = frame(a, Found::Edge);
        if a.max(0) + need > lines || !content(f.first_line, f.last_line) {
            break;
        }
        frames.push(f);
    }
}

/// Result of [`find_layout`]: the frames of every format, in strip order.
#[derive(Debug, Clone)]
pub struct Layout {
    /// The frames (all formats), sorted by first line; `threshold`/`runs` are those of the main
    /// format's framing.
    pub framing: Framing,
    /// The roll's main format.
    pub kind: Kind,
    /// Format of each frame of `framing.frames`.
    pub kinds: Vec<Kind>,
    /// Picture runs of nominal length per format tried, with that format's tuned threshold
    /// (Auto: all three; forced: the one).
    pub nominal: Vec<(Kind, usize)>,
}

/// A run of `len` framing lines is of nominal length for a picture of `l` framing lines (the
/// original's 95..115 % window).
fn nominal(len: usize, l: usize) -> bool {
    let (lo, hi) = nominal_window(l as i64);
    lo < len as i64 && (len as i64) < hi
}

/// The original's nominal-length window for a picture of `l` framing lines: more than the first
/// and less than the second.
fn nominal_window(l: i64) -> (i64, i64) {
    (l * 95 / 100, l * 115 / 100)
}

/// Overlap of two inclusive line spans, in lines.
fn overlap(a: (usize, usize), b: (usize, usize)) -> usize {
    (a.1.min(b.1) + 1).saturating_sub(a.0.max(b.0))
}

/// Frames a strip in one or several picture formats (ours, docs/design/frame-geometry.md §1).
///
/// Each candidate format runs the original's framing ([`find`]) with its own length and pitch
/// and counts its nominal-length picture runs at its own tuned threshold. The full frame stays
/// the main format unless half frame or panorama has more than 1.5 times as many, and at least
/// three. In Auto, full frames and panoramas then mix: a run of
/// nominal length for the other of the two replaces the main framing's frames over it when all
/// of those were filled in between two found pictures (never at the strip ends, never over a
/// frame found on its own picture run). `Choice::Force(Kind::Full)` gives exactly [`find`].
pub fn find_layout(stat: &[u8], lines: usize, fmt: &Format, choice: Choice) -> Layout {
    let kinds: Vec<Kind> = match choice {
        Choice::Auto => Kind::ALL.to_vec(),
        Choice::Force(k) => vec![k],
    };
    let d = fmt.decimation.max(1);
    let tried: Vec<(Kind, Format, Framing, usize)> = kinds
        .iter()
        .map(|&k| {
            let f = fmt.of_kind(k);
            let r = find(stat, lines, &f);
            let n = r.runs.iter().filter(|&&(_, len)| nominal(len, f.length / d)).count();
            (k, f, r, n)
        })
        .collect();
    // Counts, not film covered: a lowered threshold can join two half frames into one
    // full-length run, but rarely splits a picture into nominal halves.
    let mut main = 0;
    for i in 1..tried.len() {
        if tried[i].3 >= 3 && tried[i].3 * 2 > tried[0].3 * 3 && tried[i].3 > tried[main].3 {
            main = i;
        }
    }
    let nominal_counts = tried.iter().map(|t| (t.0, t.3)).collect();
    let (kind, main_fmt, framing, _) = tried[main].clone();
    let mut frames: Vec<(Frame, Kind)> = framing.frames.iter().map(|&f| (f, kind)).collect();
    // Mixed rolls: full frames among panoramas and the other way round.
    let other = match kind {
        Kind::Full => Some(Kind::XPan),
        Kind::XPan => Some(Kind::Full),
        Kind::Half => None,
    };
    if let Some(o) = other.filter(|_| choice == Choice::Auto)
        && let Some((_, of, or, _)) = tried.iter().find(|t| t.0 == o)
    {
        let l = of.length / d;
        for &(start, len) in &or.runs {
            if !nominal(len, l) {
                continue;
            }
            // Placed as the original places a nice picture: a third of the excess before it.
            let a = (start + (len - l.min(len)) / 3) * d;
            if a == 0 || a >= lines {
                continue;
            }
            let span = (a, (a + of.length - 1).min(lines - 1));
            let hits: Vec<usize> = (0..frames.len())
                .filter(|&i| {
                    let f = &frames[i].0;
                    let s = (f.first_line, f.last_line);
                    let small = (s.1 - s.0 + 1).min(span.1 - span.0 + 1);
                    overlap(s, span) * 4 > small
                })
                .collect();
            // Only inside the roll, where the main framing filled in between two nice pictures:
            // at the ends a fogged leader merged with the first picture looks like a panorama.
            if hits.is_empty() || hits.iter().any(|&i| frames[i].0.found != Found::Between) {
                continue;
            }
            // It cannot stand in for more frames than fit in its length plus one: a panorama
            // (68 mm) replaces at most two full frames, a full frame one panorama. On a
            // 2026-12-20 B&W roll two pictures and the gap between them made a panorama-long
            // run that swallowed three frames.
            if hits.len() * main_fmt.length > of.length + main_fmt.length {
                continue;
            }
            for &i in hits.iter().rev() {
                frames.remove(i);
            }
            frames.push((
                Frame {
                    first_line: span.0,
                    last_line: span.1,
                    first_px: 0,
                    last_px: fmt.pixels - 1,
                    found: Found::Picture,
                },
                o,
            ));
        }
        frames.sort_by_key(|f| f.0.first_line);
    }
    Layout {
        kinds: frames.iter().map(|f| f.1).collect(),
        framing: Framing {
            frames: frames.into_iter().map(|f| f.0).collect(),
            ..framing
        },
        kind,
        nominal: nominal_counts,
    }
}

/// `iFramingFindPictures`: nominal runs, then gaps between them, then both ends.
///
/// `cut` (ours, not TLB's): the strip's ends were skipped ([`Format::edge_skip`]), so a run that
/// touches `s` or `e` is cut there and its length says nothing; it is not taken as a picture.
/// On a 2026-12-20 roll fed tail first, the black leader ran into the skipped inch and its
/// visible part was one picture long: as the first "picture" it squeezed the 15 frames filled in
/// between it and the first real one to a short pitch.
fn find_pictures(ctx: &mut Ctx, runs: &[(usize, usize)], s: i64, e: i64, cut: bool) {
    let (p, l) = (ctx.p, ctx.l);
    let (lo, hi) = nominal_window(l);
    let clamp = |a: i64| if a <= s { s + 1 } else { a };
    let fit = |a: i64| if a + l < e { l } else { e - a - 1 };
    for &(start, len) in runs {
        let (start, len) = (start as i64, len as i64);
        if cut && (start <= s || start + len > e) {
            continue;
        }
        if lo < len && len < hi {
            let a = clamp((len - l) / 3 + start);
            ctx.put(a, fit(a), Found::Picture);
        } else if lo + p < len && len < hi + p {
            // Two pictures without a visible gap between them.
            let a = clamp((len - p - l) / 3 + start);
            ctx.put(a, fit(a), Found::Picture);
            let b = clamp(start + p);
            ctx.put(b, fit(b), Found::Picture);
        }
    }
    let found: Vec<usize> = (0..ctx.slots.len()).filter(|&i| ctx.slots[i].is_some()).collect();
    let (Some(&first), Some(&last)) = (found.first(), found.last()) else {
        return;
    };
    if found.len() > 1 {
        // FramingLookInBetweenEnds: centre distance / pitch, rounded down unless the remainder
        // reaches a quarter pitch; that many frames, evenly spaced.
        let mut prev = first;
        for i in first + 1..=last {
            let (Some((sa, la, _)), Some((sb, lb, _))) = (ctx.slots[prev], ctx.slots[i])
            else {
                continue;
            };
            let dist = (lb / 2 - la / 2) - sa + sb;
            let mut k = dist / p;
            if dist - k * p < p / 4 {
                k -= 1;
            }
            if k > 0 {
                let step = dist / (k + 1);
                let mut a = sa + step;
                for _ in 0..k {
                    ctx.put(a, l, Found::Between);
                    a += step;
                }
            }
            prev = i;
        }
    }
    let gap = p - l;
    let half = gap / 2;
    // bFramingLookAtEnd.
    let (ls, ll, _) = ctx.slots[last].expect("found");
    let limit = e - l / 2;
    let mut pos = ls + ll + half;
    let mut steps = 0;
    while pos < limit && steps < ctx.slots.len() {
        steps += 1;
        if !content(runs, pos, (pos + p).min(e), gap) {
            break;
        }
        if e - pos < half + p {
            if e - pos >= p / 2 + half {
                let a = pos + gap;
                ctx.put(a, if a + l < e { l } else { e - a }, Found::End);
            }
            break;
        }
        let a = ctx.estimate(gap, pos);
        let n = if e <= a + l { e - a } else { l };
        ctx.put(a, n, Found::End);
        pos = a + n + half;
    }
    // bFramingLookAtBeginning.
    let (fs, _, _) = ctx.slots[first].expect("found");
    let mut pos = fs - half;
    let mut steps = 0;
    while s < pos && steps < ctx.slots.len() {
        steps += 1;
        if !content(runs, pos, (pos - p).max(s), gap) {
            break;
        }
        if pos - s < half + p {
            if pos - s >= p / 2 + half {
                let a = pos - half - l;
                if s < a {
                    ctx.put(a, l, Found::Beginning);
                } else {
                    let a = s + 1;
                    ctx.put(a, if a + l < pos - half { l } else { pos - a - half }, Found::Beginning);
                }
            }
            break;
        }
        let a = ctx.estimate(gap, pos - p);
        ctx.put(a, l, Found::Beginning);
        pos = a - half;
    }
}

/// `FramingBlindlyPlacePictures`: frames at the nominal pitch from the strip start.
fn blind(n: i64, p: i64, l: i64, nslots: usize) -> Vec<Slot> {
    let mut v = vec![None; nslots.max(1)];
    let half = (p - l) / 2;
    let m = n - 1;
    let (mut rem, mut pos, mut k) = (m, 0i64, 0usize);
    while p + 4 < rem && k < v.len() {
        v[k] = Some((pos + half, l, Found::Blind));
        rem -= p;
        pos += p;
        k += 1;
    }
    if l / 2 < rem && k < v.len() {
        v[k] = Some((pos + half, m - (pos + half) - 4, Found::Blind));
    }
    v
}

/// Correction tables when the scan's own were not kept: no dark subtraction, and a per-pixel
/// gain that brings each pixel's film-base level `base` (e.g. a high percentile of the strip:
/// the gaps between frames are clear base in every column) to [`BASE_TARGET`]. Our fallback,
/// not the original's.
pub fn base_tables(base: &[Vec<u16>; 3]) -> crate::session::scan::Tables {
    let bright = base
        .each_ref()
        .map(|b| b.iter().map(|&v| ((BASE_TARGET << 16) / (v.max(1) as u64)) as u32).collect());
    let dark = base.each_ref().map(|b| vec![0u16; b.len()]);
    crate::session::scan::Tables { dark, bright }
}

/// Corrected level of the film base for [`base_tables`] (about where the scan's film duties put
/// it).
pub const BASE_TARGET: u64 = 58_000;

#[cfg(test)]
mod tests {
    use super::*;

    /// A synthetic roll at Base 16: film base (statistic 40) with frames of 3080 lines every
    /// 3240 lines (this unit's pitch); frame 7 much denser, frame 12 without a gap to frame 13,
    /// frame 20 blank (no picture at all).
    #[test]
    fn finds_frames_with_and_without_gaps() {
        let fmt = BASE16;
        let pitch = 3240usize;
        let frames = 30usize;
        let lead = 4000usize;
        let lines = lead + frames * pitch + 3000;
        let mut stat_lines = vec![40u8; lines];
        for k in 0..frames {
            let a = lead + k * pitch;
            let v = match k {
                7 => 200,
                20 => 40,
                _ => 90 + (k as u8 % 5) * 10,
            };
            let end = if k == 12 { a + pitch + 10 } else { a + 3080 };
            for (i, s) in stat_lines.iter_mut().enumerate().take(end).skip(a) {
                // A little texture inside the picture.
                *s = if v > 40 { v - ((i / 97) % 3) as u8 * 5 } else { v };
            }
        }
        let stat: Vec<u8> = stat_lines.chunks_exact(fmt.decimation).map(|c| c[0]).collect();
        let r = find(&stat, lines, &fmt);
        assert_eq!(r.frames.len(), frames, "{:?}", r.frames);
        for (k, f) in r.frames.iter().enumerate() {
            let a = lead + k * pitch;
            assert!(
                f.first_line.abs_diff(a) <= 60,
                "frame {k} starts at {} (picture at {a}), {:?}",
                f.first_line,
                f.found
            );
            assert_eq!(f.last_line - f.first_line + 1, fmt.length);
            assert_eq!((f.first_px, f.last_px), (0, 1999));
        }
        assert_eq!(r.frames[13].found, Found::Picture);
        assert_eq!(r.frames[20].found, Found::Between);
    }

    /// A synthetic Base 16 statistic: film base 40, then pictures of the given lengths (strip
    /// lines), each followed by `gap` lines of base, with a little texture; returns the framing
    /// statistic, the strip length and the picture starts.
    fn synth(pictures: &[usize], gap: usize) -> (Vec<u8>, usize, Vec<usize>) {
        let lead = 4000;
        let lines = lead + pictures.iter().map(|p| p + gap).sum::<usize>() + 3000;
        let mut s = vec![40u8; lines];
        let mut a = lead;
        let mut starts = Vec::new();
        for (k, &len) in pictures.iter().enumerate() {
            starts.push(a);
            for (i, v) in s.iter_mut().enumerate().skip(a).take(len) {
                *v = 100 + (k as u8 % 5) * 10 - ((i / 97) % 3) as u8 * 5;
            }
            a += len + gap;
        }
        (s.chunks_exact(BASE16.decimation).map(|c| c[0]).collect(), lines, starts)
    }

    /// Half-frame and panorama rolls are recognised and cut at their own length; a full-frame
    /// roll stays exactly the original's framing; a panorama among full frames is cut as one.
    #[test]
    fn half_frame_panorama_and_mixed_rolls() {
        // Half frames: 1540-line pictures every 1620 lines (this unit's pitch / 2).
        let (stat, lines, starts) = synth(&[1540; 60], 80);
        let r = find_layout(&stat, lines, &BASE16, Choice::Auto);
        assert_eq!(r.kind, Kind::Half);
        assert_eq!(r.framing.frames.len(), 60);
        for (f, a) in r.framing.frames.iter().zip(&starts) {
            assert!(f.first_line.abs_diff(*a) <= 40 && f.last_line - f.first_line + 1 == 1500, "{f:?} {a}");
        }
        // Panoramas: 5530-line pictures with 330-line gaps.
        let (stat, lines, starts) = synth(&[5530; 18], 330);
        let r = find_layout(&stat, lines, &BASE16, Choice::Auto);
        assert_eq!(r.kind, Kind::XPan);
        assert_eq!(r.framing.frames.len(), 18);
        assert!(r.framing.frames.iter().zip(&starts).all(|(f, a)| f.first_line.abs_diff(*a) <= 60));
        // Full frames: Auto equals the original's framing.
        let (stat, lines, _) = synth(&[3080; 30], 160);
        let r = find_layout(&stat, lines, &BASE16, Choice::Auto);
        assert_eq!(r.kind, Kind::Full);
        assert_eq!(r.framing.frames, find(&stat, lines, &BASE16).frames);
        // Mixed: full frames with panoramas 5, 6 and 12.
        let pics: Vec<usize> = (0..24).map(|k| if [5, 6, 12].contains(&k) { 5530 } else { 3080 }).collect();
        let (stat, lines, starts) = synth(&pics, 160);
        let r = find_layout(&stat, lines, &BASE16, Choice::Auto);
        assert_eq!(r.kind, Kind::Full);
        assert_eq!(r.framing.frames.len(), 24, "{:?}", r.framing.frames);
        for (k, (f, a)) in r.framing.frames.iter().zip(&starts).enumerate() {
            let want = if pics[k] > 4000 { Kind::XPan } else { Kind::Full };
            assert_eq!(r.kinds[k], want, "frame {k}");
            assert!(f.first_line.abs_diff(*a) <= 80, "frame {k}: {f:?} vs {a}");
        }
        // Forcing a format.
        let r = find_layout(&stat, lines, &BASE16, Choice::Force(Kind::Full));
        assert!(r.kinds.iter().all(|&k| k == Kind::Full));
    }

    /// Real full-frame rolls (work/captures/rolls, skipped where absent; slow, run by hand with
    /// `--ignored --nocapture` in release): Auto keeps the original's framing; half-frame,
    /// panorama and mixed strips recombined from the roll's own statistic are recognised.
    #[test]
    #[ignore]
    fn real_rolls_and_recombined_strips() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../work/captures");
        for name in ["rolls/2026-12-08_2225", "rolls/2026-12-08_2234", "rolls/2026-12-10_2245", "scan5", "hw6-b16"] {
            let dir = root.join(format!("{name}.fx35"));
            let Ok(roll) = crate::roll::Roll::open(&dir, &Default::default()) else {
                eprintln!("{name}: skipped");
                continue;
            };
            let fmt = roll.fmt;
            let d = fmt.decimation;
            let mut st = Statistic::new(roll.mode.film.framing(), d);
            let t = &roll.tables;
            let mut l16 = vec![0u16; fmt.pixels * 3];
            roll.parts[0]
                .strip
                .registered(0, roll.reg_lines - 1, |_, raw| {
                    t.correct_line(raw, &mut l16);
                    st.push(&l16);
                })
                .unwrap();
            let stat = st.finish();
            let full = find(&stat, roll.reg_lines, &fmt);
            let auto = find_layout(&stat, roll.reg_lines, &fmt, Choice::Auto);
            eprintln!("{name}: {} frames, auto {:?} {:?}, flat {:?}", full.frames.len(), auto.kind, auto.nominal, roll.flat.as_ref().map(|f| f.edges(fmt.pixels / 20)));
            assert_eq!(auto.framing.frames, full.frames, "{name}");
            // Recombine the roll's nice pictures (framing lines).
            let l = fmt.length / d;
            let pics: Vec<usize> = full.frames.iter().filter(|f| f.found == Found::Picture).map(|f| f.first_line / d).collect();
            let mut sorted = stat.clone();
            sorted.sort_unstable();
            let base = sorted[sorted.len() / 20];
            let gap = |v: &mut Vec<u8>, n: usize| v.extend((0..n).map(|i| base + (i % 3) as u8));
            let build = |parts: &[(usize, usize)], g: usize| {
                let mut v = Vec::new();
                gap(&mut v, 600);
                for &(a, n) in parts {
                    v.extend_from_slice(&stat[a..(a + n).min(stat.len())]);
                    gap(&mut v, g);
                }
                gap(&mut v, 300);
                v
            };
            let h = l / 2 + l / 50;
            let half: Vec<(usize, usize)> = pics.iter().flat_map(|&a| [(a, h), (a + h, h)]).collect();
            let s = build(&half, 10);
            let r = find_layout(&s, s.len() * d, &fmt, Choice::Auto);
            eprintln!("  half: {} pictures -> {:?} {} frames {:?}", half.len(), r.kind, r.framing.frames.len(), r.nominal);
            assert_eq!(r.kind, Kind::Half, "{name} half");
            let x = l * 65 / 36 + l / 40;
            // A panorama: most of one picture and most of the next, without the gap between.
            let n1 = l - l / 20;
            let pano: Vec<(usize, usize)> = pics.chunks_exact(2).map(|c| (c[0], c[1])).filter(|&(_, b)| b + x - n1 <= stat.len()).collect();
            let mut v = Vec::new();
            gap(&mut v, 600);
            for &(a, b) in &pano {
                v.extend_from_slice(&stat[a..a + n1]);
                v.extend_from_slice(&stat[b..b + x - n1]);
                gap(&mut v, 40);
            }
            gap(&mut v, 300);
            let r = find_layout(&v, v.len() * d, &fmt, Choice::Auto);
            eprintln!("  xpan: {} pictures -> {:?} {} frames {:?}", pano.len(), r.kind, r.framing.frames.len(), r.nominal);
            // A format other than full needs at least three nominal runs.
            if pano.len() >= 3 {
                assert_eq!(r.kind, Kind::XPan, "{name} xpan");
                assert_eq!(r.framing.frames.len(), pano.len(), "{name} xpan");
            }
        }
    }
}
