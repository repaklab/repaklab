//! The film code (DX) of a running scan, live (docs/design/gui.md §2.6): the scan's PicL 0x90
//! replies as they are read (`job::Event::Dx`, the same replies scan.toml's [dx] gets), decoded again with
//! `dx::read` after each one, and said in plain words; and the latest code drawn as the edge
//! barcode from its decoded bits. (The drawn film-edge bands around the live picture were
//! removed on 2026-12-08, user decision: no illustration of the edges until real sensor data
//! shows them.)
//!
//! Everything here is display only: built from copies of the replies, never written to
//! the roll, the frames or an export.
//!
//! Where the barcode drawing comes from (inferred unless marked; report
//! work/reports/gui-live-dx.txt):
//! * The code's cells follow the PicL reader's rules (docs/re/pic-firmware.md §10.2): a long
//!   start bar on the clock track (about five bit cells) with five data runs dark/bright/dark/
//!   bright/dark beside it, then one bit per clock run (clock bright, dark, bright, ...; data dark
//!   = 1), first the bit the reader shifts in first (bit 20 of a 21-bit code, `dx::decode_type3`),
//!   two more bit cells the reader drops, then a short end bar (about three cells) with three
//!   data runs. A code read film end first is the same pattern mirrored.

use repak_lab::dxsoft;
use repak_lab::session::dx::{self, Code, ProdTable, Reading, Record, Reply};
use repak_lab::session::dxdiag;
use repak_lab::session::mode::Mode;
use repak_lab::session::scan;
use slint::{Rgb8Pixel, SharedPixelBuffer};

use crate::films;

/// Start bar and end bar, in bit cells (inferred from the reader's sync windows).
const START_CELLS: usize = 5;
const END_CELLS: usize = 3;
/// Bit cells the reader takes but drops at the code end.
const DROPPED: usize = 2;

/// Colours: Theme tokens (theme.slint) so the drawing stays in the design system.
const BASE: Rgb8Pixel = Rgb8Pixel { r: 0x33, g: 0x33, b: 0x33 }; // Theme.raised: film base
const BAR: Rgb8Pixel = Rgb8Pixel { r: 0xa3, g: 0xa3, b: 0xa3 }; // Theme.text-secondary: exposed bar
const BAD_BAR: Rgb8Pixel = Rgb8Pixel { r: 0xc8, g: 0xa0, b: 0x50 }; // Theme.warning: failed parity

/// Kodak's film table (bundled), loaded once.
fn table() -> Option<&'static ProdTable> {
    crate::films::table().ok()
}

/// The DX state of the running (or last) scan.
#[derive(Debug, Clone, Default)]
pub struct DxLive {
    /// A scan was started (the section shows).
    pub active: bool,
    /// The scan job runs.
    pub running: bool,
    /// The scan's mode reads no DX (no 0x91 word, Base 8).
    pub not_read: bool,
    /// Colour negative: the film code also goes to Kodak's colours, not only to the film's name.
    colour: bool,
    /// Per side (top, bottom): the setup step found film over that side's sensor, so the DX
    /// levels there stayed at values that may not read the film (dxdiag `covered`).
    covered: [bool; 2],
    replies: Vec<Reply>,
    records: Vec<Record>,
    reading: Option<Reading>,
    /// After the scan: our own decode of the raw sensor trace (`dxsoft`), when one was recorded.
    soft: Option<dxsoft::Decoding>,
}

/// What the panel says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DxView {
    pub title: String,
    pub detail: String,
    /// Small: DX product-generation and the code's fields.
    pub code: String,
    /// 0 neutral, 1 busy, 2 success, 3 warning (Tone order in app.slint).
    pub tone: i32,
    /// After a scan with the raw sensor recording: what our own decoder read (empty otherwise).
    pub soft: String,
}

impl DxLive {
    /// A scan starts in `mode` (with the IR lane only where the resolution needs it).
    #[cfg(test)]
    pub fn start(mode: Mode) -> DxLive {
        DxLive::start_ir(mode, false)
    }

    /// A scan starts in `mode`, with the IR lane if `ir` (Base 4 always): the DX reader runs
    /// where the scan sends a DX start word (Base 8 has one only with IR).
    pub fn start_ir(mode: Mode, ir: bool) -> DxLive {
        DxLive {
            active: true,
            running: true,
            not_read: scan::dx_word_ir(mode.res, mode.res.with_ir(ir)).is_none(),
            colour: repak_lab::colour::Path::of(mode.film).colour_negative(),
            ..DxLive::default()
        }
    }

    pub fn push(&mut self, reply: &[u8]) {
        self.replies.push(reply.to_vec());
        self.records = dx::parse_replies(&self.replies);
        self.reading = Some(dx::read(&self.replies));
    }

    pub fn finish(&mut self) {
        self.running = false;
    }

    /// The scan's files are written: our decoder's result (`None`: no raw recording).
    pub fn soft(&mut self, d: Option<&dxsoft::Decoding>) {
        self.soft = d.cloned();
    }

    /// The chip read a film code with enough agreeing readings.
    fn chip_confirmed(&self) -> bool {
        self.reading.as_ref().and_then(|r| r.vote).is_some_and(|v| v.votes >= dx::MIN_VOTES)
    }

    /// Our decoder's film code, when it is the one used: enough agreeing codes, and none from the
    /// chip.
    fn ours_used(&self) -> Option<dx::Vote> {
        self.soft.as_ref()?.vote.filter(|v| v.votes >= dx::MIN_VOTES && !self.chip_confirmed())
    }

    /// Our decoder's line, in plain words.
    fn soft_text(&self) -> String {
        let Some(d) = &self.soft else { return String::new() };
        let n = d.found.len();
        let codes = if n == 1 { "1 code".to_string() } else { format!("{n} codes") };
        match d.vote {
            Some(v) => {
                let name = table()
                    .and_then(|t| films::describe(t, v.product, v.generation))
                    .unwrap_or_else(|| format!("film code {}-{}", v.product, v.generation));
                let used = match (self.ours_used().is_some(), self.colour) {
                    (true, true) => " The colours use this code, because the scanner read none.",
                    (true, false) => " The film's name comes from this code, because the scanner read none.",
                    (false, _) => "",
                };
                format!("Our decoder (from the raw sensor readings): {name}, {} of {codes} agree.{used}", v.votes)
            }
            None if n > 0 => format!("Our decoder (from the raw sensor readings): {codes} seen, none passed the check."),
            None => "Our decoder (from the raw sensor readings): no film edge code found.".into(),
        }
    }

    /// The calibration's guide/DX-level step finished.
    pub fn guide(&mut self, g: &dxdiag::Guide) {
        if let dxdiag::Decision::Apply { covered, .. } = g.decision {
            self.covered = covered;
        } else if g.readings.iter().all(|s| s[0] < dxdiag::EMPTY_MIN && s[2] < dxdiag::EMPTY_MIN) && !g.readings.is_empty() {
            self.covered = [true, true];
        }
    }

    /// A warning when film lay over a DX sensor at the start: that side may not read the code.
    fn covered_note(&self) -> Option<String> {
        let side = match self.covered {
            [true, true] => "both sides",
            [true, false] => "the top sensors",
            [false, true] => "the bottom sensors",
            [false, false] => return None,
        };
        Some(format!(
            "Film was already over {side} when the scan started, so the code may not be read there. For the film code, start with the film path empty and feed the film after pressing Start scan."
        ))
    }

    pub fn replies(&self) -> usize {
        self.replies.len()
    }

    fn codes(&self) -> &[Code] {
        self.reading.as_ref().map_or(&[], |r| r.codes.as_slice())
    }

    /// The latest valid code (else the latest code), for the barcode drawing.
    pub fn latest(&self) -> Option<Code> {
        let c = self.codes();
        c.iter().rev().find(|c| c.valid).or(c.last()).copied()
    }

    /// TMR1 of the film's leading edge at the DX sensors: the first guide-covered record.
    fn edge(&self) -> Option<u32> {
        self.records.iter().filter(|r| r.kind == 7).map(|r| r.pos).min()
    }

    /// The panel's words: the chip's reading, and after the scan our decoder's line. When only
    /// our decoder read the film code, its film is the title, as it is for the chip's.
    pub fn view(&self) -> DxView {
        let mut v = DxView { soft: self.soft_text(), ..self.view_chip() };
        if let Some(o) = self.ours_used() {
            let name = table()
                .and_then(|t| films::describe(t, o.product, o.generation))
                .unwrap_or_else(|| format!("Film code {}-{} (not in the film list)", o.product, o.generation));
            v.title = format!("Read: {name}");
            v.detail = "The scanner's own reader found no film code.".into();
            v.code = format!("DX {}-{}", o.product, o.generation);
            v.tone = 2;
        }
        v
    }

    /// The chip's reading in words.
    fn view_chip(&self) -> DxView {
        let v = |title: &str, detail: String, tone| DxView { title: title.into(), detail, code: String::new(), tone, soft: String::new() };
        if !self.active {
            return v("", String::new(), 0);
        }
        if self.not_read {
            return v("Not read at this resolution", "The film edge code is not read at this resolution.".into(), 0);
        }
        let codes = self.codes();
        let Some(vote) = self.reading.as_ref().and_then(|r| r.vote) else {
            if let Some(note) = self.covered_note() {
                let title = if self.running { "Film code may not be read" } else { "No film edge code was read" };
                return v(title, note, 3);
            }
            if !codes.is_empty() {
                let n = codes.len();
                return v(
                    "Codes seen but none could be read",
                    format!("{n} {} read, none passed the check.", if n == 1 { "code" } else { "codes" }),
                    3,
                );
            }
            let last = self.records.last();
            return match (self.running, last) {
                (true, Some(r)) if r.kind == 5 => v(
                    &format!("Code seen on the {}, reading...", side_name(r.side)),
                    "The film edge code passes the sensors.".into(),
                    1,
                ),
                (true, _) if self.edge().is_some() => {
                    v("Waiting for the film edge code...", "The film has reached the code sensors.".into(), 1)
                }
                (true, _) => v("Waiting for the film edge code...", "It is read while the film moves through.".into(), 1),
                (false, _) if self.records.iter().any(|r| r.kind == 5) => {
                    v("Codes seen but none could be read", "Code starts were seen, no code was complete.".into(), 3)
                }
                (false, _) => v("No film edge code was read", "The film may have no DX code, or it was not seen.".into(), 0),
            };
        };
        let name = table()
            .and_then(|t| films::describe(t, vote.product, vote.generation))
            .unwrap_or_else(|| format!("Film code {}-{} (not in the film list)", vote.product, vote.generation));
        let latest = codes
            .iter()
            .rev()
            .find(|c| c.valid && (c.product, c.generation) == (vote.product, vote.generation));
        let mut detail = Vec::new();
        if let Some(f) = latest.and_then(frame_text) {
            detail.push(format!("Frame {f}"));
        }
        let agree = if vote.votes == 1 { "1 reading".to_string() } else { format!("{} readings agree", vote.votes) };
        detail.push(if vote.total > vote.votes { format!("{agree} ({} read)", vote.total) } else { agree });
        if let Some(c) = latest {
            detail.push(side_name(c.side).into());
        }
        let confirmed = vote.votes >= dx::MIN_VOTES;
        let (title, tone) = match (confirmed, self.running) {
            (true, _) => (format!("Read: {name}"), 2),
            (false, true) => (format!("Reading: {name}"), 1),
            (false, false) => (format!("Read once: {name}"), 3),
        };
        let mut d = detail.join(" \u{b7} ");
        if !confirmed {
            d.push_str(&format!(". {} readings must agree before it is used.", dx::MIN_VOTES));
        }
        DxView {
            title,
            detail: d,
            code: format!("DX {}-{}", vote.product, vote.generation),
            tone,
            soft: String::new(),
        }
    }
}

fn side_name(side: u8) -> &'static str {
    match side {
        1 => "top sensors",
        2 => "bottom sensors",
        _ => "sensors",
    }
}

/// "12", "12A"; the leader marks (fields above 121) as "leader".
pub fn frame_text(c: &Code) -> Option<String> {
    let (n, half) = c.frame()?;
    Some(if n < 0 { "leader".into() } else { format!("{n}{}", if half { "A" } else { "" }) })
}

/// The code's cells in film order (the order the reader met them; a backward code mirrored):
/// (clock dark, data dark) per bit cell.
pub fn cells(c: &Code) -> Vec<(bool, bool)> {
    let n = if c.kind == 3 { 21 } else { 12 };
    let mut v = Vec::with_capacity(START_CELLS + n + DROPPED + END_CELLS);
    for i in 0..START_CELLS {
        v.push((true, i % 2 == 0));
    }
    for i in 0..n + DROPPED {
        let bit = i < n && c.bits >> (n - 1 - i) & 1 == 1;
        v.push((i % 2 == 1, bit));
    }
    for i in 0..END_CELLS {
        v.push((true, i % 2 == 0));
    }
    if c.backward {
        v.reverse();
    }
    v
}

/// The latest code drawn large for the panel: the two tracks (clock above, data below), cells
/// of `cell` px, read in its printed direction (start bar left) whichever way the film ran.
pub fn barcode(c: &Code, cell: usize) -> SharedPixelBuffer<Rgb8Pixel> {
    let mut fwd = *c;
    fwd.backward = false;
    let cs = cells(&fwd);
    let (m, track, gap) = (cell, 4 * cell, cell);
    let (w, h) = (cs.len() * cell + 2 * m, 2 * track + gap + 2 * m);
    let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(w as u32, h as u32);
    let out = buf.make_mut_slice();
    out.fill(BASE);
    let bar = if c.valid { BAR } else { BAD_BAR };
    for (k, &(clock, data)) in cs.iter().enumerate() {
        for x in m + k * cell..m + (k + 1) * cell {
            for (on, y0) in [(clock, m), (data, m + track + gap)] {
                if on {
                    for y in y0..y0 + track {
                        out[y * w + x] = bar;
                    }
                }
            }
        }
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use repak_lab::session::mode::{FilmType, Resolution};

    /// The 2026-12-07_2323 scan's DX replies (scan.toml [dx]; three codes 35-3 on the top
    /// sensors).
    const RUN: [&str; 7] = [
        "0C CF 01 27 01 0C 7F CC 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00",
        "0C D2 01 20 01 0C 7F CC 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00",
        "11 14 01 37 02 10 DF CC 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00",
        "11 17 01 30 02 10 DF CC 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00",
        "38 54 05 35 01 25 4F CC 03 01 98 C6 08 05 01 2B B8 CC 03 01 9D C6 08 05 01 31 D0 CC 00 00",
        "38 57 02 33 01 A1 C6 08 05 01 38 3D CC 05 01 2B B8 CC 03 01 9D C6 08 05 01 31 D0 CC 00 00",
        "38 5A 01 30 01 A1 C6 08 05 01 38 3D CC 05 01 2B B8 CC 03 01 9D C6 08 05 01 31 D0 CC 00 00",
    ];

    fn run() -> Vec<Vec<u8>> {
        RUN.iter().map(|r| repak_lab::meta::parse_hex_bytes(r).unwrap()).collect()
    }

    fn base16() -> Mode {
        Mode { res: Resolution::Base16, film: FilmType::Negative }
    }

    /// Replies in, words out: waiting, a guide record, the codes read and agreeing; the state
    /// stays after the scan ends; Base 8 reads none.
    #[test]
    fn replies_to_status_and_code() {
        let replies = run();
        let mut d = DxLive::start(base16());
        assert_eq!(d.view().title, "Waiting for the film edge code...");
        d.push(&replies[0]);
        assert!(d.view().detail.contains("reached the code sensors"));
        for r in &replies[1..] {
            d.push(r);
        }
        d.finish();
        let v = d.view();
        assert_eq!(v.tone, 2, "{v:?}");
        assert!(v.title.starts_with("Read: "), "{v:?}");
        assert!(v.title.contains("SUPERIA") || v.title.contains("Fuji") || v.title.contains("35-3"), "{v:?}");
        assert_eq!(v.code, "DX 35-3");
        assert!(v.detail.contains("Frame 20") && v.detail.contains("3 readings agree") && v.detail.contains("top"), "{v:?}");
        let c = d.latest().unwrap();
        assert_eq!((c.product, c.generation, frame_text(&c).as_deref()), (35, 3, Some("20")));
        // a position record alone: reading; then one code only: not confirmed yet
        let mut one = DxLive::start(base16());
        one.push(&replies[0]);
        let mut r = replies[4].clone();
        r[2] = 1;
        one.push(&r);
        assert_eq!(one.view().title, "Code seen on the top sensors, reading...");
        r[2] = 2;
        one.push(&r);
        let v = one.view();
        assert!(v.title.starts_with("Reading: ") && v.tone == 1, "{v:?}");
        one.finish();
        assert!(one.view().title.starts_with("Read once: "));
        // DX at every resolution (2026-12-09): Base 8 with (0x4D) and without IR (0x75).
        assert!(!DxLive::start(Mode { res: Resolution::Base8, ..base16() }).not_read);
        assert!(!DxLive::start_ir(Mode { res: Resolution::Base8, ..base16() }, true).not_read);
    }

    /// Seen on hardware (2026-12-08_2218): film lay over the bottom sensor at the start, the
    /// bottom kept its old levels and read nothing. The panel says why, and a code read on the
    /// other side still wins.
    #[test]
    fn film_over_a_sensor_at_the_start_is_explained() {
        let guide = |covered| dxdiag::Guide {
            ee: [0x83, 0x93, 0x58, 0x3F, 0xE6, 0xF3, 0xD3, 0xC7],
            readings: vec![[162, 243, 69, 52]; 16],
            decision: dxdiag::Decision::Apply { levels: [0; 8], dx_off: covered, covered },
            flag_seen: false,
            events: vec![],
            acked: false,
            state: None,
            check: None,
            confirmed: Some(true),
        };
        let mut d = DxLive::start(base16());
        d.guide(&guide([false, true]));
        let v = d.view();
        assert_eq!((v.title.as_str(), v.tone), ("Film code may not be read", 3));
        assert!(v.detail.contains("bottom sensors") && v.detail.contains("film path empty"), "{v:?}");
        d.finish();
        assert_eq!(d.view().title, "No film edge code was read");
        let mut read = DxLive::start(base16());
        read.guide(&guide([false, true]));
        for r in &run() {
            read.push(r);
        }
        assert!(read.view().title.starts_with("Read: "));
        let mut fine = DxLive::start(base16());
        fine.guide(&guide([false, false]));
        assert_eq!(fine.view().title, "Waiting for the film edge code...");
    }

    /// After the scan our decoder's result shows next to the chip's; it says it is used for
    /// the colours only when the chip read none.
    #[test]
    fn our_decoder_after_the_scan() {
        let c = dx::decode_type3(1, [0x98, 0xC6, 0x08]);
        let found = vec![dxsoft::Found { code: c, ms: 0.0 }; 3];
        let soft = dxsoft::Decoding {
            mode: dxsoft::Mode::Search,
            levels: [40, 90, 0, 0],
            vote: dx::vote(&[c; 3]),
            found,
            syncs: [[3, 0], [0, 0]],
            grid: Some((20, 64)),
            slicers: None,
        };
        let mut none = DxLive::start(base16());
        none.finish();
        assert_eq!(none.view().soft, "");
        none.soft(Some(&soft));
        let v = none.view();
        assert!(v.title.starts_with("Read: ") && v.tone == 2, "{v:?}");
        assert!(v.soft.starts_with("Our decoder") && v.soft.contains("3 of 3 codes agree") && v.soft.contains("The colours use this code"), "{v:?}");
        // Black and white: the film is named, and nothing is said about colours.
        let mut bw = DxLive::start(Mode { film: FilmType::Bw, ..base16() });
        bw.finish();
        bw.soft(Some(&dxsoft::Decoding { vote: Some(dx::Vote { product: 109, generation: 9, votes: 39, valid: 39, total: 42 }), ..soft.clone() }));
        let v = bw.view();
        assert_eq!(v.title, "Read: Ilford HP5 Plus (ISO 400)");
        assert!(!v.soft.contains("colours"), "{v:?}");
        let mut chip = DxLive::start(base16());
        for r in &run() {
            chip.push(r);
        }
        chip.finish();
        chip.soft(Some(&soft));
        let v = chip.view();
        assert!(v.title.starts_with("Read: ") && v.soft.contains("3 of 3") && !v.soft.contains("colours"), "{v:?}");
    }

    /// The bars come from the bits: a code's cells hold its bits after the start bar.
    #[test]
    fn barcode_from_bits() {
        let c = dx::decode_type3(1, [0x98, 0xC6, 0x08]);
        let cs = cells(&c);
        assert_eq!(cs.len(), START_CELLS + 21 + DROPPED + END_CELLS);
        let bits: u32 = cs[START_CELLS..START_CELLS + 21].iter().fold(0, |a, &(_, d)| a << 1 | d as u32);
        assert_eq!(bits, c.bits);
        let mut b = c;
        b.backward = true;
        let mut rc = cells(&b);
        rc.reverse();
        assert_eq!(rc, cs);
        let img = barcode(&c, 3);
        assert_eq!(img.width() as usize, cs.len() * 3 + 6);
        assert!(img.as_slice().contains(&BAR));
    }
}
