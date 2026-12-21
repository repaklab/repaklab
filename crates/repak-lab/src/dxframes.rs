//! Film frame numbers from the DX edge code, after Kodak's TLB (docs/re/dx-framing.md).
//!
//! TLB never places or counts frames from the DX code: the frames come from the image
//! (`frames.rs`), and the DX code only names them. After the scan TLB turns the codes read into
//! an index list (one entry per half frame: a half-frame value and a strip line), repairs it
//! (TMR1 wrap, duplicates, missing codes filled at half-pitch steps, values forced onto the
//! sequence that most codes agree with) and gives each frame the value of the entry nearest its
//! centre, in two passes (the second one moves the centre a quarter frame towards the side
//! where most codes fell). The label is Kodak's: `17`, `17A`, `0`, `00`, `X`, `XX`, or
//! `DX_ERROR` when nothing was read. Pure functions; nothing here talks to the scanner.

use std::path::Path;

use crate::frames::Format;
use crate::session::dx::{self, Code};

/// Kodak's name of a frame without a DX number.
pub const NO_DX: &str = "DX_ERROR";

/// Valid half-frame values (TLB keeps -6 = `XX` .. 90 = `45` on 135 film).
const MIN_VALUE: i32 = -6;
const MAX_VALUE: i32 = 90;
/// TLB's index list holds at most 100 entries.
const MAX_ENTRIES: usize = 100;

/// TLB's distances in its own units (CiDxAndApsHole): the top sensor pair's lead over the bottom
/// pair (0x695F), and the code-to-strip offsets of a forward (10617 + 2000 + 3425) and a
/// backward read (10617 + 2000 - 6000) [C]. One unit is `pixels / 47 400` strip lines [I: scale
/// fitted to our captures' guide-sensor stagger, docs/re/dx-framing.md §3].
const STAGGER: i64 = 0x695F;
const FORWARD: i64 = 10_617 + 2_000 + 3_425;
const BACKWARD: i64 = 10_617 + 2_000 - 6_000;
const UNITS_PER_PIXEL: i64 = 47_400;

/// Kodak's label of a half-frame value (TLB CiPicture 10026430): `v / 2` as a number, `0`,
/// `00`, `X`, `XX` for 0, -2, -4, -6, with `A` after odd values; `DX_ERROR` without a value.
pub fn label(value: Option<i32>) -> String {
    let Some(v) = value.filter(|v| *v >= MIN_VALUE) else {
        return NO_DX.into();
    };
    let base = match v.div_euclid(2) * 2 {
        0 => "0".to_string(),
        -2 => "00".to_string(),
        -4 => "X".to_string(),
        -6 => "XX".to_string(),
        _ => (v / 2).to_string(),
    };
    if v.rem_euclid(2) == 1 { format!("{base}A") } else { base }
}

/// Where the codes sit on the strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// Pixels per line of the resolution (sets the line length on film).
    pub pixels: usize,
    /// Nominal frame pitch, strip lines.
    pub pitch: usize,
    /// PIC TMR1 counts per stored line: 1, or 2 when every line was read twice (IR scans) [V].
    pub counts_per_line: u32,
    /// Read line at which the strip's line 0 was stored (scan.toml [scan] film_start_line).
    pub film_start: usize,
}

impl Geometry {
    pub fn new(fmt: &Format, ir: bool, film_start: usize) -> Geometry {
        Geometry {
            pixels: fmt.pixels,
            pitch: fmt.pitch,
            counts_per_line: if ir { 2 } else { 1 },
            film_start,
        }
    }

    fn lines(&self, units: i64) -> i64 {
        units * self.pixels as i64 / UNITS_PER_PIXEL
    }

    /// Half the frame pitch in TMR1 counts (one code per half frame).
    fn half_counts(&self) -> i64 {
        (self.pitch / 2) as i64 * self.counts_per_line as i64
    }

    /// Strip line of the half-frame position a code (TMR1 position, wrap-extended, read on
    /// `side`, 1 = top pair) names: where TLB's constants put the code, moved one code spacing
    /// (half a pitch) towards the film's tail end, i.e. along the strip forward and against it
    /// backward. That shift is our calibration against numbers read off the film edge
    /// (docs/re/dx-framing.md §3: without it both reading directions named every frame one half
    /// frame too high, e.g. 3A for the frame printed 3).
    pub fn line(&self, pos: i64, side: u8, backward: bool) -> i64 {
        let mut l = pos / self.counts_per_line as i64;
        if side == 1 {
            l += self.lines(STAGGER);
        }
        // Backward: a quarter of a code spacing against the strip (2026-12-11: half a pitch put
        // the frames of a Base 16 roll one half frame low; a quarter spacing leaves both checked
        // backward rolls about 0.2 spacing from the frame centre, docs/re/dx-framing.md §3).
        let named = if backward { -((self.pitch / 8) as i64) } else { (self.pitch / 2) as i64 };
        l - self.film_start as i64 - self.lines(if backward { BACKWARD } else { FORWARD }) + named
    }
}

/// One entry of the index list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// Half-frame value (2 x frame number + 1 for `A`).
    pub value: i32,
    /// Strip line.
    pub line: i64,
    /// A code was read here with this value (else inserted or corrected).
    pub read: bool,
}

/// TLB's index list from the codes read (`dx::Code` with positions, in read order); empty if no
/// value sequence is supported by enough codes. `lines` = stored lines of the strip.
pub fn index_list(codes: &[Code], g: &Geometry, lines: usize) -> Vec<Entry> {
    build_list(codes, g, lines, true)
}

/// The index list from our own decoder's codes ([`crate::dxsoft::search`]; positions are read
/// lines, so `g.counts_per_line` must be 1) [ours]. The same repair, with what our codes need:
/// * the positions are plain line counts without a 16-bit wrap, so a long stretch without a code
///   is filled and does not end the list;
/// * a code that is not of the voted film, or was read the other way round than most, keeps only
///   its place (a misread that passes parity);
/// * more than half of the numbers read, and at least [`dx::MIN_VOTES`], must lie on the one
///   sequence every entry is then forced onto; else there are no numbers.
pub fn index_list_ours(codes: &[Code], g: &Geometry, lines: usize) -> Vec<Entry> {
    let Some(v) = dx::vote(codes) else { return Vec::new() };
    let of_film = |c: &Code| c.valid && (c.product, c.generation) == (v.product, v.generation);
    let voted = codes.iter().filter(|c| of_film(c));
    let backward = 2 * voted.clone().filter(|c| c.backward).count() > voted.count();
    let codes: Vec<Code> =
        codes.iter().map(|c| Code { valid: of_film(c) && c.backward == backward, backward, ..*c }).collect();
    let list = build_list(&codes, g, lines, false);
    let numbers = codes.iter().filter(|c| c.valid && c.field.is_some()).count();
    let agree = list.iter().filter(|e| e.read).count();
    if agree >= dx::MIN_VOTES && 2 * agree > numbers { list } else { Vec::new() }
}

/// [`index_list`]; `wraps`: the positions are TMR1 counts, which can slip by a 16-bit wrap.
fn build_list(codes: &[Code], g: &Geometry, lines: usize, wraps: bool) -> Vec<Entry> {
    let h = g.half_counts();
    if h <= 0 {
        return Vec::new();
    }
    let backward = codes.iter().any(|c| c.backward);
    // (value if valid, position in counts, side); invalid codes keep their place.
    let mut raw: Vec<(Option<i32>, i64, u8)> = Vec::new();
    for c in codes.iter().filter(|c| c.kind == 3) {
        let Some(p) = c.pos else { continue };
        let v = c.field.map(i32::from).filter(|_| c.valid);
        raw.push((v, p as i64, c.side));
    }
    // TMR1 wrap repair and out-of-order drop (TLB sub_10014a10, first pass).
    let mut seq: Vec<(Option<i32>, i64, u8)> = Vec::new();
    for (v, mut p, s) in raw {
        if let Some(&(_, q, _)) = seq.last() {
            let gap = p - q;
            if wraps && gap >= 7 * h && (gap - 0x10000 - h).abs() <= h / 8 {
                p -= 0x10000;
            } else if gap <= 0 || (wraps && gap >= 7 * h) {
                continue;
            }
        }
        seq.push((v, p, s));
    }
    // Duplicates (closer than 7/8 h) dropped, missing codes inserted at h steps.
    let mut list: Vec<(Option<i32>, i64, u8, bool)> = Vec::new();
    for (v, p, s) in seq {
        if let Some(&(_, q, qs, _)) = list.last() {
            let gap = p - q;
            if gap < h - h / 8 {
                continue;
            }
            if gap > h + h / 8 {
                let missing = (gap + h / 2) / h - 1;
                for i in 1..=missing {
                    list.push((None, q + i * h, qs, false));
                }
            }
        }
        list.push((v, p, s, true));
    }
    let step = if backward { -1 } else { 1 };
    let Some(anchor) = anchor(&list.iter().map(|e| e.0).collect::<Vec<_>>(), step) else {
        return Vec::new();
    };
    let a_val = list[anchor].0.unwrap_or(0);
    let mut out: Vec<Entry> = list
        .iter()
        .enumerate()
        .map(|(i, &(v, p, s, _))| {
            let value = a_val + step * (i as i32 - anchor as i32);
            Entry {
                value,
                line: g.line(p, s, backward),
                read: v == Some(value),
            }
        })
        .collect();
    // Extended to the strip's ends at half-pitch steps (TLB fills its 100-entry list).
    let hl = (g.pitch / 2) as i64;
    while let Some(f) = out.first().copied() {
        if f.line - hl < 0 || out.len() >= MAX_ENTRIES {
            break;
        }
        out.insert(0, Entry { value: f.value - step, line: f.line - hl, read: false });
    }
    while let Some(l) = out.last().copied() {
        if l.line > lines as i64 + hl || out.len() >= MAX_ENTRIES {
            break;
        }
        out.push(Entry { value: l.value + step, line: l.line + hl, read: false });
    }
    out.retain(|e| (MIN_VALUE..=MAX_VALUE).contains(&e.value) && e.line > 0);
    out
}

/// TLB sub_100144b0: the entry whose value most other entries agree with (value + step per
/// entry), ties to the entry nearest the middle (searched downwards from the middle first);
/// `None` if the best count is below 1 (2 from 24 entries on).
fn anchor(values: &[Option<i32>], step: i32) -> Option<usize> {
    let valid: Vec<usize> = (0..values.len()).filter(|&i| values[i].is_some()).collect();
    let (&first, &last) = (valid.first()?, valid.last()?);
    let count = |i: usize| -> usize {
        let vi = values[i].unwrap();
        valid
            .iter()
            .filter(|&&j| j != i && values[j] == Some(vi + step * (j as i32 - i as i32)))
            .count()
    };
    if first == last {
        return Some(first);
    }
    let mid = (last - first) / 2 + first;
    let mut best = (0usize, None);
    for i in (first..=mid).rev().filter(|i| values[*i].is_some()) {
        let n = count(i);
        if n > best.0 {
            best = (n, Some(i));
        }
    }
    for i in (mid + 1..last).filter(|i| values[*i].is_some()) {
        let n = count(i);
        if n > best.0 {
            best = (n, Some(i));
        }
    }
    let need = if values.len() / 8 < 3 { 1 } else { 2 };
    if best.0 < need { None } else { best.1 }
}

/// The value of each frame (`(first_line, last_line)`, strip lines): TLB CiPicture 10027650,
/// pass 0 = the entry nearest the frame centre, pass 1 = again with the centre moved a quarter
/// frame towards the side where most nearest entries lay, if on average they lay between 1/8
/// and 3/8 of a frame from the centre on both sides.
pub fn assign(frames: &[(usize, usize)], list: &[Entry]) -> Vec<Option<i32>> {
    let nearest = |c: i64| -> Option<&Entry> {
        let mut best: Option<&Entry> = None;
        for e in list {
            if best.is_none_or(|b| (e.line - c).abs() < (b.line - c).abs()) {
                best = Some(e);
            }
        }
        best
    };
    let mut out = Vec::new();
    let (mut sb, mut nb, mut sa, mut na) = (0i64, 0i64, 0i64, 0i64);
    for &(f, l) in frames {
        let c = (f + l) as i64 / 2;
        let e = nearest(c);
        if let Some(e) = e {
            if e.line <= c {
                sb += c - e.line;
                nb += 1;
            } else {
                sa += e.line - c;
                na += 1;
            }
        }
        out.push(e.map(|e| e.value));
    }
    if sb == 0 || sa == 0 {
        return out;
    }
    let (ab, aa) = (sb / nb, sa / na);
    for (k, &(f, l)) in frames.iter().enumerate() {
        let len = (l - f + 1) as i64;
        let q = len / 8;
        let mut c = (f + l) as i64 / 2;
        if q < ab && ab < 3 * q && q < aa && aa < 3 * q {
            c += if na < nb { -(len / 4) } else { len / 4 };
        }
        out[k] = nearest(c).map(|e| e.value);
    }
    out
}

/// Frame numbers of a strip of a packed roll: reads `scan.toml` (film start, IR, DX replies). `None`
/// when the scan has no DX reading or no film start.
pub fn for_dir(dir: &Path, fmt: &Format, lines: usize) -> Option<Vec<Entry>> {
    for_meta(&crate::meta::ScanMeta::read_dir(dir).ok()?, fmt, lines)
}

/// [`for_dir`] of an already parsed scan.toml.
pub fn for_meta(scan: &crate::meta::ScanMeta, fmt: &Format, lines: usize) -> Option<Vec<Entry>> {
    let start = scan.film_start()?;
    let ir = scan.ir();
    let reading = dx::read_meta(scan).ok()??;
    let g = Geometry::new(fmt, ir, start);
    let list = index_list(&reading.codes, &g, lines);
    (!list.is_empty()).then_some(list)
}

/// Frame numbers from our own decode of the strip's raw sensor trace, for a strip whose chip
/// replies give none ([`for_meta`]). A trace position and the film start are both the scan's
/// count of lines read, on IR scans too, so no TMR1 factor applies.
pub fn from_ours(scan: &crate::meta::ScanMeta, codes: &[Code], fmt: &Format, lines: usize) -> Option<Vec<Entry>> {
    let g = Geometry::new(fmt, false, scan.film_start()?);
    let list = index_list_ours(codes, &g, lines);
    (!list.is_empty()).then_some(list)
}

/// The roll was fed tail first (barcode down, or a strip entered from its last frame): the DX
/// values fall along the strip (TLB's backward sequence, step -1).
pub fn descending(list: &[Entry]) -> bool {
    list.len() >= 2 && list[1].value < list[0].value
}

/// How the frames of a roll are named and shown (ours, docs/re/dx-framing.md §6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Naming {
    /// Kodak's label per frame in scan order (`None` = no DX number, Kodak's `DX_ERROR`).
    pub labels: Vec<Option<String>>,
    /// File stem per frame in scan order: `frame_<label>`, or `frame_NN` (scan order, from 1)
    /// without a label; a stem met again in display order gets `_2`, `_3`, ...
    pub stems: Vec<String>,
    /// Scan-order indices in display order: ascending film frame numbers, so reversed when the
    /// roll was read backward; scan order without DX.
    pub order: Vec<usize>,
}

/// Naming of frames given in scan order (`(first_line, last_line)`, ascending lines) with the
/// roll's DX index list, if any.
pub fn naming(list: Option<&[Entry]>, spans: &[(usize, usize)]) -> Naming {
    let n = spans.len();
    let (labels, back): (Vec<Option<String>>, bool) = match list.filter(|l| !l.is_empty()) {
        Some(l) => (
            assign(spans, l)
                .into_iter()
                .map(|v| v.filter(|v| *v >= MIN_VALUE).map(|v| label(Some(v))))
                .collect(),
            descending(l),
        ),
        None => (vec![None; n], false),
    };
    let order: Vec<usize> = if back { (0..n).rev().collect() } else { (0..n).collect() };
    let stems = unique_stems(&labels, &order, |_, k| k + 1);
    Naming { labels, stems, order }
}

/// The stems of `labels` (scan order) met along `order`: `frame_<label>`, or `frame_NN` with
/// NN = `number(position in order, scan index)` from 1; a stem met again gets `_2`, `_3`, ...
fn unique_stems(labels: &[Option<String>], order: &[usize], number: impl Fn(usize, usize) -> usize) -> Vec<String> {
    let mut stems = vec![String::new(); labels.len()];
    let mut seen = std::collections::HashSet::new();
    for (pos, &k) in order.iter().enumerate() {
        let base = match &labels[k] {
            Some(l) => format!("frame_{l}"),
            None => format!("frame_{:02}", number(pos, k)),
        };
        let mut stem = base.clone();
        let mut c = 1;
        while seen.contains(&stem) {
            c += 1;
            stem = format!("{base}_{c}");
        }
        seen.insert(stem.clone());
        stems[k] = stem;
    }
    stems
}

/// File stems of frames shown in a chosen order (the GUI's frame order, docs/design/gui.md §4.8):
/// `labels` per frame in scan order (as [`Naming::labels`]), `shown` the scan-order indices in
/// display order. A frame with a label is `frame_<label>`; one without is `frame_NN`, NN its place
/// in `shown` from 1 (the number the frame list shows); a stem met again further down `shown` gets
/// `_2`, `_3`, ... Returns the stems in scan order. In film order of a roll read forward (and of
/// any roll without DX) this is exactly [`naming`]'s stems.
pub fn stems_shown(labels: &[Option<String>], shown: &[usize]) -> Vec<String> {
    unique_stems(labels, shown, |pos, _| pos + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frames::BASE16;

    fn code(field: i16, pos: u32) -> Code {
        Code {
            side: 1,
            kind: 3,
            product: 35,
            generation: 3,
            field: Some(field),
            valid: true,
            pos: Some(pos),
            bits: 0,
            backward: false,
        }
    }

    #[test]
    fn kodak_labels() {
        let l: Vec<String> = [Some(35), Some(36), Some(0), Some(1), Some(-1), Some(-4), Some(-6), Some(-7), None]
            .iter()
            .map(|v| label(*v))
            .collect();
        assert_eq!(l, ["17A", "18", "0", "0A", "00A", "X", "XX", "DX_ERROR", "DX_ERROR"]);
    }

    /// A strip like hw6-b16 with field 37 unread and 38 misread as 12: the list still runs
    /// 35..40 in order and the frames get 17..20 (each code names the half frame one code
    /// spacing behind it, `Geometry::line`).
    #[test]
    fn missing_and_wrong_codes_are_filled() {
        let g = Geometry::new(&BASE16, false, 2459);
        let mut codes = vec![code(35, 3814), code(36, 5350), code(12, 8553), code(39, 10208), code(40, 11764)];
        codes[2].valid = true;
        let list = index_list(&codes, &g, 12972);
        let v: Vec<i32> = list.iter().map(|e| e.value).collect();
        assert!(v.windows(2).all(|w| w[1] == w[0] + 1), "{v:?}");
        let e37 = list.iter().find(|e| e.value == 37).unwrap();
        assert!(!e37.read);
        let frames = [(120, 3119), (3320, 6319), (6552, 9551), (9728, 12727)];
        let labels: Vec<String> = assign(&frames, &list).iter().map(|v| label(*v)).collect();
        assert_eq!(labels, ["17", "18", "19", "20"]);
    }

    /// Our decoder's codes: a stretch of nine positions without a code, a number misread with good
    /// parity (45 for 47) and one of another film: the numbers still run on from the first code,
    /// one per half frame. Codes whose numbers do not form a sequence give none.
    #[test]
    fn our_codes_bridge_gaps_and_misreads() {
        let g = Geometry::new(&BASE16, false, 2000);
        let at = |f: i16| code(f, 5000 + 1610 * (f - 30) as u32);
        let mut codes: Vec<Code> = [30, 31, 32, 41, 42, 47, 48, 49].map(at).to_vec();
        codes[5].field = Some(45);
        codes.push(Code { product: 51, field: Some(99), ..at(50) });
        let list = index_list_ours(&codes, &g, 45_000);
        assert!(list.windows(2).all(|w| w[1].value == w[0].value + 1 && w[1].line > w[0].line), "{list:?}");
        for f in 30..=50 {
            let e = list.iter().find(|e| e.value == f as i32).unwrap();
            let want = g.line(at(f).pos.unwrap() as i64, 1, false);
            assert!((e.line - want).abs() < 100, "{f}: {} for {want}", e.line);
        }
        let junk: Vec<Code> = [30, 77, 12, 55, 3].iter().enumerate().map(|(i, &f)| code(f, 5000 + 1610 * i as u32)).collect();
        assert!(index_list_ours(&junk, &g, 20_000).is_empty());
    }

    /// On rolls the scanner's reader numbered (skipped where absent; one forward at Base 16, one
    /// backward with IR, one short strip with IR), our codes alone give the same numbers at the
    /// same places.
    #[test]
    fn our_numbers_agree_with_the_scanners() {
        let w = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../work/captures/rolls");
        for (name, lines) in [("2026-12-08_2225", 126_000), ("2026-12-10_2245", 96_966), ("2026-12-09_2252", 9_500)] {
            let dir = w.join(format!("{name}.fx35"));
            let Ok(scan) = crate::meta::ScanMeta::read_dir(&dir) else {
                eprintln!("skipped: {name} not present");
                continue;
            };
            let fmt = scan.mode().unwrap().res.format();
            let chip = for_meta(&scan, &fmt, lines).expect(name);
            let codes = crate::dxsoft::search_dir(&dir).unwrap().unwrap().codes();
            let ours = from_ours(&scan, &codes, &fmt, lines).expect(name);
            assert_eq!(descending(&ours), descending(&chip), "{name}");
            for e in &ours {
                if let Some(c) = chip.iter().find(|c| c.value == e.value) {
                    assert!((c.line - e.line).abs() < (fmt.pitch / 16) as i64, "{name} {}: {} for {}", e.value, e.line, c.line);
                }
            }
        }
    }

    /// File stems: DX labels, `frame_NN` (scan order) without, a counter for a repeated label.
    #[test]
    fn file_names_with_and_without_dx() {
        let list: Vec<Entry> = (0..6).map(|i| Entry { value: 35 + i, line: 1800 + 1600 * i as i64, read: true }).collect();
        // Frames 2 and 3 both nearest the entry at 5000 (value 37); frame 4 far beyond the list's end still
        // takes its last entry.
        let spans = [(300, 3299), (3500, 6499), (3600, 6599), (9700, 12699)];
        let n = naming(Some(&list), &spans);
        assert_eq!(n.stems, ["frame_17A", "frame_18A", "frame_18A_2", "frame_20"]);
        assert_eq!(n.order, [0, 1, 2, 3]);
        let none = naming(None, &spans);
        assert_eq!(none.stems, ["frame_01", "frame_02", "frame_03", "frame_04"]);
        assert!(none.labels.iter().all(Option::is_none));
        // In film order of a forward roll the GUI's stems are naming's.
        assert_eq!(stems_shown(&n.labels, &n.order), n.stems);
        assert_eq!(stems_shown(&none.labels, &none.order), none.stems);
    }

    /// The order shown is the export order: names by label stay, positional names follow the
    /// place in the shown order (a manual order, or a roll without DX reversed).
    #[test]
    fn positional_names_follow_the_shown_order() {
        use crate::roll::edits::{Order, auto_box, move_items};
        let boxes: Vec<_> = [0, 3200, 6400, 9600].into_iter().map(|l| auto_box(l, l + 2999, 0, 1999)).collect();
        let labels = vec![None; 4];
        // Reversed: the strip's last frame is shown first and exported as frame_01.
        let shown = Order::Reversed.apply(&boxes, &Default::default());
        assert_eq!(shown, [3, 2, 1, 0]);
        assert_eq!(stems_shown(&labels, &shown), ["frame_04", "frame_03", "frame_02", "frame_01"]);
        // Manual: the boxes list is the shown order; the export names follow it.
        let manual = move_items(boxes.clone(), &[2], 0);
        let shown = Order::Manual.apply(&manual, &Default::default());
        let mut scan: Vec<usize> = (0..4).collect();
        scan.sort_by_key(|&i| manual[i].first_line);
        // Labels by scan index; the box at 6400 is shown first.
        let in_scan: Vec<usize> = shown.iter().map(|&i| scan.iter().position(|&s| s == i).unwrap()).collect();
        let stems = stems_shown(&labels, &in_scan);
        let by_shown: Vec<(usize, &str)> = shown.iter().zip(&in_scan).map(|(&i, &k)| (manual[i].first_line, stems[k].as_str())).collect();
        assert_eq!(by_shown, [(6400, "frame_01"), (0, "frame_02"), (3200, "frame_03"), (9600, "frame_04")]);
        // Labelled frames keep their label wherever they are shown.
        let some = vec![Some("17".to_string()), None, Some("19".to_string()), None];
        assert_eq!(stems_shown(&some, &[2, 1, 0, 3]), ["frame_17", "frame_02", "frame_19", "frame_04"]);
    }

    /// A backward roll (values falling along the strip) is shown and exported in film order.
    #[test]
    fn backward_roll_is_shown_in_film_order() {
        let list: Vec<Entry> = (0..8).map(|i| Entry { value: 40 - i, line: 1800 + 1600 * i as i64, read: true }).collect();
        let spans = [(300, 3299), (3500, 6499), (6700, 9699), (9900, 12899)];
        let n = naming(Some(&list), &spans);
        assert_eq!(n.order, [3, 2, 1, 0]);
        let shown: Vec<&str> = n.order.iter().map(|&k| n.labels[k].as_deref().unwrap()).collect();
        assert_eq!(shown, ["17", "18", "19", "20"]);
    }

    /// Per-frame edits live in the box, so reordering the boxes for display and saving them in
    /// that order keeps every edit on its physical frame.
    #[test]
    fn edits_stay_with_their_frame_after_reordering() {
        use crate::roll::edits::{Edits, Orient, auto_box};
        let mut boxes = [auto_box(300, 3299, 0, 1999), auto_box(3500, 6499, 0, 1999)];
        boxes[0].orient = Some(Orient { quarter_turns: 1, mirror: false });
        boxes[1].include = false;
        let mut e = Edits { boxes: boxes.iter().rev().copied().collect(), ..Edits::default() };
        e = Edits::from_toml(&e.to_toml()).unwrap();
        let at = |l: usize| e.boxes.iter().find(|b| b.first_line == l).unwrap();
        assert_eq!(at(300).orient, Some(Orient { quarter_turns: 1, mirror: false }));
        assert!(at(300).include && !at(3500).include);
    }

    #[test]
    fn no_codes_no_numbers() {
        let g = Geometry::new(&BASE16, false, 2000);
        assert!(index_list(&[], &g, 10_000).is_empty());
        assert_eq!(label(assign(&[(0, 2999)], &[])[0]), NO_DX);
    }

    /// Ground truth read off the film (user, 2026-12-10): on the barcode-down Portra roll
    /// (work/captures/rolls/2026-12-10_2245.fx35, its reference framing in
    /// 2026-12-10_2245_ref-frames/frames.toml; skipped where absent) the two "NO ENTRY" frames
    /// carry the printed numbers 3 and 4. The whole roll then runs 00, 0, 1 .. 36 in film order.
    #[test]
    fn barcode_down_roll_matches_the_film_edge() {
        let w = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../work/captures/rolls");
        let dir = w.join("2026-12-10_2245.fx35");
        let Some(frames) = crate::roll::edits::read_frames_in(&w.join("2026-12-10_2245_ref-frames")) else { return };
        if !dir.exists() {
            return;
        }
        let f: Vec<(usize, usize)> = frames.iter().map(|b| (b.first_line, b.last_line)).collect();
        let list = for_dir(&dir, &crate::frames::BASE8, 96_966).expect("dx numbers");
        let values = assign(&f, &list);
        let n = |k: usize| label(values[k]);
        let at = |first: usize| n(f.iter().position(|s| s.0 == first).unwrap());
        assert_eq!((at(82_902).as_str(), at(80_466).as_str()), ("3", "4"));
        let film: Vec<String> = (0..f.len()).rev().map(n).collect();
        let want: Vec<String> = ["00", "0"].iter().map(|s| s.to_string()).chain((1..=36).map(|i| i.to_string())).collect();
        assert_eq!(film, want);
    }

    /// On the real captures (skipped where absent) the frames get the codes nearest their
    /// centres, with every chosen code within an eighth of a pitch of the frame centre.
    #[test]
    fn captures_map_codes_onto_frames() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../work/captures");
        for (name, fmt, want) in [
            ("hw6-b16", BASE16, ["17", "18", "19", "20"]),
            ("b16ir-1", BASE16, ["17", "18", "19", "20"]),
            ("b4ir-1", crate::frames::BASE4, ["17", "18", "19", "20"]),
        ] {
            let dir = root.join(format!("{name}.fx35"));
            let Some(frames) = crate::roll::edits::read_frames(&dir) else { continue };
            let f: Vec<(usize, usize)> = frames.iter().map(|b| (b.first_line, b.last_line)).collect();
            let list = for_dir(&dir, &fmt, 13_000).expect(name);
            let values = assign(&f, &list);
            let labels: Vec<String> = values.iter().map(|&v| label(v)).collect();
            assert_eq!(labels, want, "{name}");
            for (k, &(a, b)) in f.iter().enumerate() {
                let c = (a + b) as i64 / 2;
                let e = list.iter().find(|e| Some(e.value) == values[k]).unwrap();
                assert!((e.line - c).abs() < (fmt.pitch / 8) as i64, "{name} frame {k}: {} vs {c}", e.line);
            }
        }
        // A whole roll read backward (barcode down) with a TMR1 wrap slip and a misread code:
        // one value per half pitch, descending without a gap.
        let dir = root.join("dx-raw/2026-12-08_2234");
        if let Ok(Some(r)) = dx::read_dir(&dir) {
            let g = Geometry::new(&BASE16, false, 382);
            let list = index_list(&r.codes, &g, 127_643);
            assert!(list.windows(2).all(|w| w[1].value == w[0].value - 1 && w[1].line > w[0].line));
            assert!(list.iter().filter(|e| e.read).count() >= 70);
        }
    }
}
