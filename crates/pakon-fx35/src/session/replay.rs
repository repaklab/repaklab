//! Replay test: our `led-cal` against a scanner simulated from the original software's USB
//! capture (run 4, docs/re/capture-xp.md §8). The simulated EP 0x86 serves, after the k-th
//! ResetFifos, lines equal to the 32/128-line average the original measured in its k-th read
//! (extract `work/agent_cal-from-capture/run4_passes.bin`, made by
//! `work/captures/tools/calcheck.py`); the captured command stream is
//! `work/agent_cal-from-capture/run4_seq.txt` (`calpass.py`). Both stay in `work/` (gitignored);
//! the test is skipped when they are absent.

use super::capture::{CHANNELS, DataChannel, TRANSFER_BYTES};
use super::{ledcal, scan};
use super::{Channel, FX2, Packet, hex};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The state shared by the command and data sides (Send: the scan's optional DX sampler reads
/// the command channel from its own thread).
pub(crate) type Sh = Arc<Mutex<Shared>>;

fn new_sh() -> Sh {
    Arc::new(Mutex::new(Shared::default()))
}

#[derive(Debug, thiserror::Error)]
#[error("replay")]
pub(crate) struct ReplayErr;

#[derive(Default)]
pub(crate) struct Shared {
    /// ResetFifos writes seen (FX2 0x84 = 2).
    pub(crate) resets: usize,
    pub(crate) currents_zero: bool,
}

/// Command side: every write acked, PIC STATUS clear, a warm lamp (status bit 1).
pub(crate) struct Scanner {
    pub(crate) sh: Sh,
    pub(crate) next: Vec<u8>,
    pub(crate) sent: Vec<Vec<u8>>,
}

impl Channel for Scanner {
    type Error = ReplayErr;
    fn send(&mut self, p: &Packet) -> Result<(), ReplayErr> {
        let b = p.bytes().to_vec();
        let a = b[2];
        self.sent.push(b.clone());
        if b == [2, 4, FX2, 1, 0x84, 2] {
            self.sh.lock().unwrap().resets += 1;
        }
        if b[0] == 2 && a == 0x40 && b[4] == 0x81 {
            self.sh.lock().unwrap().currents_zero = b[5..10].iter().all(|x| *x == 0);
        }
        self.next = match b[0] {
            2 | 4 => vec![7, 2, a, 0],
            3 => vec![3, 2, a, 0],
            1 => {
                let n = b[3] as usize;
                let mut d = vec![0u8; n];
                match (a, b[4]) {
                    (0x40, 0x07) if n == 12 => {
                        d.copy_from_slice(b"\x0F\x0A\x05\x00\x0012345\x00\x00")
                    }
                    // the guide-threshold step's EEPROM reads (readings stay 0: step skipped)
                    (0x40, 0x07) => d[0] = 0x0F,
                    (0x44, 0x07) => d.copy_from_slice(b"\x10\x06\x05\x00\x0012345\x00\x00"),
                    (FX2, 0x03) => d.copy_from_slice(&[0x0F, 0x03]),
                    (0x40, 0x83) => {
                        d[0] = 0x02
                            | if self.sh.lock().unwrap().currents_zero {
                                0x10
                            } else {
                                0
                            }
                    }
                    (0x40, 0x84) => d.copy_from_slice(&[0x80, 0x02]),
                    (0x40, 0x88) => d.copy_from_slice(&[0x82, 0x02, 0xEE, 0x01]),
                    _ => {}
                }
                let mut v = vec![1, n as u8 + 2, a, 0x08];
                v.extend(d);
                v
            }
            _ => unreachable!(),
        };
        Ok(())
    }
    fn receive(&mut self) -> Result<Vec<u8>, ReplayErr> {
        Ok(std::mem::take(&mut self.next))
    }
    fn delay(&mut self, _ms: u64) {}
}

/// EP 0x86: after the k-th ResetFifos, lines whose per-pixel sum over any `n` consecutive lines
/// is exactly the original's sum in its k-th read (`n` = 32 or 128 lines; line j of a cycle has
/// `sum / n + (j < sum % n)`). Two lines per transfer, the rest zero, so every transfer starts
/// with a line marker and the original's own sample values (odd ones included) are kept.
pub(crate) struct Data {
    pub(crate) sh: Sh,
    pub(crate) passes: Vec<(usize, Vec<u32>)>,
    pub(crate) line: usize,
    pub(crate) pass: usize,
}

impl DataChannel for Data {
    type Error = ReplayErr;
    fn start(&mut self, _len: usize, _depth: usize) -> Result<(), ReplayErr> {
        Ok(())
    }
    fn next(&mut self, _t: Duration) -> Result<Option<Vec<u8>>, ReplayErr> {
        let k = self.sh.lock().unwrap().resets.saturating_sub(1);
        if k != self.pass {
            self.pass = k;
            self.line = 0;
        }
        let (n, sums) = &self.passes[k.min(self.passes.len() - 1)];
        let n = (*n).max(1);
        let mut v = Vec::with_capacity(TRANSFER_BYTES);
        for _ in 0..2 {
            let j = (self.line % n) as u32;
            for (i, s) in sums.iter().enumerate() {
                let x = s / n as u32 + u32::from(j < s % n as u32);
                let x = if i == 0 { x | 1 } else { x };
                v.extend((x.min(0xFFFF) as u16).to_le_bytes());
            }
            self.line += 1;
        }
        // A short transfer of exactly two lines (the reader accepts and counts short ones).
        Ok(Some(v))
    }
    fn stop(&mut self) -> Result<(), ReplayErr> {
        Ok(())
    }
}

fn work() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../work/agent_cal-from-capture")
}

fn load_passes(raw: &[u8]) -> Vec<(usize, Vec<u32>)> {
    assert_eq!(&raw[..6], b"PKCAL2");
    let u32_at = |o: usize| u32::from_le_bytes(raw[o..o + 4].try_into().unwrap());
    let (pixels, n) = (u32_at(6) as usize, u32_at(10) as usize);
    let mut o = 14;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let lines = u32_at(o) as usize;
        o += 4;
        let len = pixels * CHANNELS;
        out.push((lines, (0..len).map(|i| u32_at(o + 4 * i)).collect()));
        o += 4 * len;
    }
    out
}

/// The writes that both sides send for the same reason: everything except STATUS polls, reads,
/// interrupt acknowledges, the front-panel LED (FPGA reg 9), the DX start/stop (PicL 0x91 /
/// 0x92, not sent by us), our guide-threshold step (EEPROM selects 0x0B, 0x95) and our own
/// zero-current safety writes.
fn comparable(h: &str) -> bool {
    !(h.starts_with("02 05 40 02 06")
        || h.starts_with("02 04 40 01 0B ")
        || h.starts_with("02 0B 40 08 95 ")
        || h.starts_with("02 06 44 03 82 09")
        || h.starts_with("02 06 40 03 91")
        || h == "04 03 40 00 92"
        // PicM pings: the original's two are in the init (checked by init's own test); ours
        // also come from the stage-1 probe that ends `init::run`.
        || h == "04 03 44 00 00"
        || h == "02 08 40 05 81 00 00 00 00 00")
}

#[test]
fn led_cal_replays_the_original() {
    let (Ok(raw), Ok(seq)) = (
        std::fs::read(work().join("run4_passes.bin")),
        std::fs::read_to_string(work().join("run4_seq.txt")),
    ) else {
        eprintln!("skipped: capture extract not in work/agent_cal-from-capture");
        return;
    };
    let captured: Vec<String> = seq
        .lines()
        .filter(|l| l.contains("  ack"))
        .filter_map(|l| l.trim_start().split("  ").nth(1).map(str::to_string))
        .filter(|h| comparable(h))
        .collect();
    let sh = new_sh();
    let mut s = Scanner {
        sh: sh.clone(),
        next: vec![],
        sent: vec![],
    };
    let mut d = Data {
        sh,
        passes: load_passes(&raw),
        line: 0,
        pass: 0,
    };
    // The Base-8 entry as `led-cal` builds it at run time: Offset from this unit's EEPROM
    // (the backup; 82), falling back to the same value if the backup is absent.
    let ee = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../work/eeprom-backup");
    let entry = match (
        std::fs::read(ee.join("sectionA-primary.bin")),
        std::fs::read(ee.join("sectionB-primary.bin")),
    ) {
        (Ok(a), Ok(b)) => scan::Unit::parse(&a, &b).unwrap().base8_entry().unwrap(),
        _ => super::darkcal::Entry::BASE8,
    };
    assert_eq!(entry.offset, 82);
    let out = ledcal::run_at(&mut s, &mut d, entry, |_| {}, |_| {}, |_| {}, || false).unwrap();
    let ours: Vec<String> = s
        .sent
        .iter()
        .filter(|p| matches!(p[0], 2 | 4))
        .map(|p| hex(p))
        .filter(|h| comparable(h))
        .collect();
    // Up to the end of the calibration: the original then sends acquire off, DX stop and
    // 80 00; we switch the LEDs off first (81 0, 82 0, 80 00), then acquire off.
    let end_c = captured
        .iter()
        .rposition(|h| h == "02 06 44 03 82 00 60 00")
        .unwrap();
    let end_o = ours
        .iter()
        .rposition(|h| h.starts_with("02 0F 40 0C 82 00 00 00 00 00 00 00 00 00 00"))
        .unwrap();
    let n = end_c.min(end_o);
    let first_diff = (0..n).find(|&i| captured[i] != ours[i]);
    if let Some(i) = first_diff {
        let lo = i.saturating_sub(3);
        panic!(
            "first difference at write {i}:\n captured {:?}\n ours     {:?}",
            &captured[lo..(i + 3).min(captured.len())],
            &ours[lo..(i + 3).min(ours.len())]
        );
    }
    // The deterministic part: init, set-up, window, data-flow start, gains and the whole
    // dark-offset search (8 passes; R never enters 268..=332, as in the capture). The replay
    // simulator cannot yet feed the 128-line fixed-pattern reads (two lines per short transfer
    // fall below the reader's byte budget), so the run stops there; follow-up: dense lines.
    assert!(n >= 76, "only {n} writes compared");
    assert!(out.dark.search.passes.len() == 8 && !out.dark.search.converged());
}

/// EP 0x86 serving a fixed byte stream in 0x5000-byte transfers; once it is used up, data
/// timeouts.
pub(crate) struct Stream {
    pub(crate) bytes: Vec<u8>,
    pub(crate) pos: usize,
}

impl DataChannel for Stream {
    type Error = ReplayErr;
    fn start(&mut self, _len: usize, _depth: usize) -> Result<(), ReplayErr> {
        Ok(())
    }
    fn next(&mut self, _t: Duration) -> Result<Option<Vec<u8>>, ReplayErr> {
        if self.pos >= self.bytes.len() {
            return Ok(None);
        }
        let end = (self.pos + TRANSFER_BYTES).min(self.bytes.len());
        let v = self.bytes[self.pos..end].to_vec();
        self.pos = end;
        Ok(Some(v))
    }
    fn stop(&mut self) -> Result<(), ReplayErr> {
        Ok(())
    }
}

pub(crate) fn scanner() -> Scanner {
    Scanner {
        sh: new_sh(),
        next: vec![],
        sent: vec![],
    }
}

/// Calibration results as the corrections leave them: LEDs on with the open-gate duties,
/// currents R 4 / G 7 / B 5 (run 5), film duties `film`, flat tables (dark 300, gain 1.0).
pub(crate) fn calibrated(film: [f64; CHANNELS]) -> ledcal::Outcome {
    let entry = super::darkcal::Entry::base16(81).unwrap();
    let mut cal = ledcal::Outcome::new(super::Model::Plus, entry);
    cal.converged = true;
    cal.currents = [4, 7, 5];
    cal.open_gate = std::array::from_fn(|c| film[c] / 10f64.powf(ledcal::DENSITY[c]));
    cal.film = Some(film);
    cal.dark.dark = std::array::from_fn(|_| vec![300; scan::PIXELS]);
    cal.bright = std::array::from_fn(|_| vec![0x10000; scan::PIXELS]);
    let p = entry.exact_period(super::Model::Plus);
    cal.lamp = ledcal::Lamp {
        enabled: true,
        currents: cal.currents,
        duties: cal.open_gate,
        on_times: cal.open_gate.map(|d| ledcal::on_time_at(p, d)),
        ir: Default::default(),
    };
    cal
}

pub(crate) fn writes(s: &Scanner) -> Vec<String> {
    s.sent
        .iter()
        .filter(|p| matches!(p[0], 2 | 4))
        .map(|p| hex(p))
        .collect()
}

/// The scan against a scripted fake scanner: film start and end from the image, every line's
/// marker checked, a marker loss stopping the scan, and the stop path (acquire off, LEDs off
/// and confirmed, ResetFifos, motor stop, front LED) after the data on every path.
#[test]
fn scan_fake_device_film_and_marker_loss() {
    let unit = scan::EXAMPLE_UNIT;
    // Lines 0-19 open gate (raw G 65000), 20-119 film (G 25000), then open gate again. A line
    // is 2000 px R, G, B; marker = bit 0 of its first sample. The stream starts one sample early.
    let line = |g: u16| -> Vec<u8> {
        let mut v = Vec::with_capacity(scan::LINE_BYTES);
        for p in 0..scan::PIXELS {
            for (c, x) in [30000u16, g, 30000].into_iter().enumerate() {
                let x = if p == 0 && c == 0 { x | 1 } else { x & !1 };
                v.extend(x.to_le_bytes());
            }
        }
        v
    };
    let stream = |lose_at: Option<usize>| -> Vec<u8> {
        let mut v = vec![0u8, 0];
        for j in 0..200 {
            let mut l = line(if (20..120).contains(&j) { 25000 } else { 65000 });
            if Some(j) == lose_at {
                l.drain(..14); // 7 samples lost before this line: its marker is off the grid
            }
            v.extend(l);
        }
        v
    };
    let film = [0.98, 0.96, 0.87];
    for lose_at in [None, Some(50)] {
        // The DX start at Base 16 (captured word) after acquire on; the fake PIC's 0x90 reads
        // hold no record, so the end-of-transport drain is one read.
        let mut cal = calibrated(film);
        cal.dx_word = scan::dx_word(scan::Resolution::Base16);
        let mut s = scanner();
        let mut d = Stream {
            bytes: stream(lose_at),
            pos: 0,
        };
        let mut kept = 0usize;
        let out = scan::scan_with(
            &mut s,
            &mut d,
            unit,
            scan::Limits::default(),
            cal,
            |_| {},
            |_| {},
            |_| {},
            || false,
            |l: &[u16]| {
                assert_eq!(l.len(), scan::LINE_SAMPLES);
                assert_eq!(l[0] & 1, 1);
                kept += 1;
                Ok(())
            },
        )
        .unwrap();
        match lose_at {
            None => {
                assert_eq!(out.end, scan::End::FilmEnd);
                assert_eq!(out.status.film, scan::Film::Ended { start: 20, end: 120 });
                assert_eq!((out.status.stored, kept), (100, 100));
            }
            Some(j) => {
                assert_eq!(out.end, scan::End::MarkerLost { line: j });
                assert_eq!((out.status.stored, kept), (j - 20, j - 20));
            }
        }
        let w = writes(&s);
        let pos = |h: &str| w.iter().rposition(|x| x == h).unwrap_or_else(|| panic!("{h} not sent"));
        // Motor speed 5780 × 1014 / 1000 = 5860, motor run, then the stop path in order.
        let run = pos("04 03 44 00 A0");
        assert!(pos("02 05 44 02 A5 E4 16") < run);
        let seq = [
            "02 06 44 03 82 00 60 00",
            "02 08 40 05 81 00 00 00 00 00",
            "02 0F 40 0C 82 00 00 00 00 00 00 00 00 00 00 D6 03",
            "02 04 40 01 80 00",
            "02 04 10 01 84 02",
            "04 03 44 00 A2",
            "02 06 44 03 82 09 17 02",
        ];
        let at: Vec<usize> = seq.iter().map(|h| pos(h)).collect();
        assert!(at.windows(2).all(|p| p[0] < p[1]) && run < at[0], "stop path order {at:?}");
        // After the motor stop and the LEDs off no LED or motor packet follows.
        assert!(w[at[5] + 1..].iter().all(|h| !h.contains(" A0") && !h.starts_with("02 04 40 01 80 01")));
        assert_eq!(w.contains(&"02 06 44 03 82 09 1B 01".to_string()), lose_at.is_some());
        // 0x91 exactly once, right after acquire on; 0x92 never.
        assert!(!w.iter().any(|h| h.ends_with(" 92")));
        let dx: Vec<usize> = (0..w.len()).filter(|&i| w[i] == "02 06 40 03 91 3C 00 01").collect();
        assert_eq!(dx.len(), 1);
        assert_eq!(w[dx[0] - 1], "02 06 44 03 82 00 61 00");
        assert!(out.dx_started && !out.dx_replies.is_empty());
        assert!(out.dx_replies.iter().all(|r| !super::lamp::dx_has_record(r)));
    }
}

/// Phase-A modes on the fake device: (a) Base 8 colour negative: scan window reg 4 = 0x52,
/// motor `A5 C3 2B`, 4500-sample lines read and handed on, film found; (b) Base 16 positive:
/// after the film on-times one more 0x82 with the open-gate on-times (TLB 1002e40a), at the
/// end of the corrections and before the motor, and a quick-look picture without inversion.
#[test]
fn scan_fake_device_modes() {
    let unit = scan::EXAMPLE_UNIT;
    let film = [0.98, 0.96, 0.87];
    // `px` pixels per line, lines 20-119 film (G 25000), else open gate (G 65000).
    let stream = |px: usize| -> Vec<u8> {
        let mut v = vec![0u8, 0];
        for j in 0..200 {
            let g: u16 = if (20..120).contains(&j) { 25000 } else { 65000 };
            for p in 0..px {
                for (c, x) in [30000u16, g, 30000].into_iter().enumerate() {
                    let x = if p == 0 && c == 0 { x | 1 } else { x & !1 };
                    v.extend(x.to_le_bytes());
                }
            }
        }
        v
    };
    let run = |cal: ledcal::Outcome, px: usize, dev: &mut scan::Developer| {
        let mut s = scanner();
        let mut d = Stream {
            bytes: stream(px),
            pos: 0,
        };
        let out = scan::scan_with(&mut s, &mut d, unit, scan::Limits::default(), cal, |_| {}, |_| {}, |_| {}, || false, |l: &[u16]| {
            assert_eq!(l.len(), px * CHANNELS);
            dev.push(l);
            Ok(())
        })
        .unwrap();
        assert_eq!(out.end, scan::End::FilmEnd);
        assert_eq!(out.status.film, scan::Film::Ended { start: 20, end: 120 });
        (out, writes(&s))
    };

    // (a) Base 8.
    let mut cal = calibrated(film);
    cal.dark.entry = super::darkcal::Entry::BASE8;
    cal.dark.dark = std::array::from_fn(|_| vec![300; 1500]);
    cal.bright = std::array::from_fn(|_| vec![0x10000; 1500]);
    let tables = scan::tables_of(&cal).unwrap().0;
    let mut dev = scan::Developer::new(tables, unit.neg_matrix, scan::FilmType::Negative, 6, 2);
    let (out, w) = run(cal, 1500, &mut dev);
    assert_eq!((out.mode.res, out.speed, out.open_gate_on_times), (scan::Resolution::Base8, 0x2BC3, None));
    let pos = |w: &[String], h: &str| w.iter().position(|x| x == h).unwrap_or_else(|| panic!("{h} not sent"));
    assert!(pos(&w, "02 06 44 03 82 04 52 00") < pos(&w, "02 05 44 02 A5 C3 2B"));
    assert_eq!(dev.finish().height, 750);

    // (b) Base 16 positive (colour negative's light config, so the same densities).
    let mut cal = calibrated(film);
    cal.film_type = scan::FilmType::Positive;
    let og_on = cal.lamp.on_times;
    let tables = scan::tables_of(&cal).unwrap().0;
    let mut dev = scan::Developer::new(tables, unit.neg_matrix, scan::FilmType::Positive, 8, 2);
    let (out, w) = run(cal, 2000, &mut dev);
    assert_eq!(out.open_gate_on_times, Some(og_on));
    let on = out.on_times.unwrap();
    let t82 = |o: [u16; 3]| {
        let b = [o[2], 0, o[0], 0, o[1], 982].map(|x| format!("{:02X} {:02X}", x & 0xFF, x >> 8));
        format!("02 0F 40 0C 82 {}", b.join(" "))
    };
    let (f, g) = (t82(on), t82(og_on));
    // End of the corrections: window, film 0x82, open-gate 0x82, LED ready.
    let win = pos(&w, "02 06 44 03 82 04 51 00");
    assert_eq!(&w[win + 1..win + 4], [f.clone(), g.clone(), "02 06 44 03 82 09 14 00".to_string()]);
    // The scan proper: film 0x82 then open-gate 0x82, then the motor speed.
    let a5 = pos(&w, "02 05 44 02 A5 E4 16");
    assert_eq!(&w[a5 - 2..a5], [f, g]);
    let img = dev.finish();
    assert!(img.display.is_none());
    // Linear transmission, no inversion: G raw 25000 − dark 300 at gain 1.0 is 6175 in 14 bits,
    // 6175 / 16000 of the open gate, then the display gamma.
    let want = ((6175.0f64 / 16000.0).powf(1.0 / scan::GAMMA) * 255.0).round() as u8;
    assert_eq!(img.rgb[(500 * img.width + 10) * 3 + 1], want);
}

/// Our scan's writes against the original's scan 1 (run 5, capture-scan.md §3): from the end
/// of the corrections (335.36 s) to the end of the stop sequence (409.27 s). Inputs: this
/// unit's EEPROM backup (offset 81, speed 5780, adjust 1014 → window 0x51, `A5 E4 16`), the
/// film duties reconstructed from the captured on-times (B 859, R 971, G 953: duty = (on −
/// 0.5) / p), and the first 1000 lines of the captured EP6 stream (`seg_01.bin`). Allowed
/// differences: PicL 0x91/0x92 (not sent by us), interrupt acknowledges, our lamp-off currents
/// and on-times 0 before 80 00, the original's error LED after its LostSync. Skipped when
/// the capture or the backup is absent.
#[test]
fn scan_replays_run5_scan1() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../work");
    let dec = root.join("captures/run5/dec");
    let ee = root.join("eeprom-backup");
    let (Ok(events), Ok(a), Ok(b)) = (
        std::fs::read_to_string(dec.join("events.txt")),
        std::fs::read(ee.join("sectionA-primary.bin")),
        std::fs::read(ee.join("sectionB-primary.bin")),
    ) else {
        eprintln!("skipped: run-5 capture or EEPROM backup not in work/");
        return;
    };
    let mut seg = vec![0u8; 900 * TRANSFER_BYTES];
    {
        use std::io::Read;
        let Ok(mut f) = std::fs::File::open(dec.join("seg_01.bin")) else {
            eprintln!("skipped: seg_01.bin absent");
            return;
        };
        f.read_exact(&mut seg).unwrap();
    }
    let unit = scan::Unit::parse(&a, &b).unwrap();
    assert_eq!((unit.offset, unit.motor_speed, unit.motor_adjust, unit.speed()), (81, 5780, 1014, 5860));
    let entry = unit.entry().unwrap();
    let p = entry.exact_period(super::Model::Plus);
    let film = [971.0, 953.0, 859.0].map(|on: f64| (on - 0.5) / p);
    let skip = |h: &str| {
        h.starts_with("02 05 40 02 06")
            || h.starts_with("02 05 44 02 06")
            || h == "04 03 40 00 92"
            || h == "02 08 40 05 81 00 00 00 00 00"
            || h.starts_with("02 0F 40 0C 82 00 00 00 00 00 00 00 00 00 00")
            || h == "02 06 44 03 82 09 1B 01"
            || h == "04 03 44 00 00"
    };
    let captured: Vec<String> = events
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let t: f64 = it.next()?.parse().ok()?;
            (it.next()? == "OUT" && (335.30..409.30).contains(&t)).then(|| it.collect::<Vec<_>>().join(" "))
        })
        .filter(|h| h.starts_with("02 ") || h.starts_with("04 "))
        .filter(|h| !skip(h))
        .collect();
    let mut s = scanner();
    let mut d = Stream { bytes: seg, pos: 0 };
    let limits = scan::Limits {
        max_lines: 1000,
        ..Default::default()
    };
    let mut kept = 0;
    let mut cal = calibrated(film);
    // The original's second DX start (348.25 s, right after acquire on) is part of the compare.
    cal.dx_word = scan::dx_word(scan::Resolution::Base16);
    let mut dev = scan::Developer::new(
        scan::tables_of(&cal).unwrap().0,
        unit.neg_matrix,
        scan::FilmType::Negative,
        scan::STAGGER,
        2,
    );
    let out = scan::scan_with(&mut s, &mut d, unit, limits, cal, |_| {}, |_| {}, |_| {}, || false, |l: &[u16]| {
        kept += 1;
        dev.push(l);
        Ok(())
    })
    .unwrap();
    // The quick-look positive: (kept − 16 registered lines) / 2 wide, 1000 high, not flat.
    let img = dev.finish();
    assert_eq!((img.width, img.height), ((kept - 2 * scan::STAGGER) / 2, 1000));
    assert!(img.rgb.iter().min() < img.rgb.iter().max());
    assert_eq!(out.on_times, Some([971, 953, 859]));
    assert_eq!(out.end, scan::End::MaxLines);
    assert!(out.status.markers_ok);
    // Scan 1 starts with ≈ 100 open-gate lines, then film base (capture-scan.md §9.5).
    let scan::Film::Film { start } = out.status.film else {
        panic!("no film found: {:?}", out.status.film)
    };
    assert!((50..200).contains(&start), "film start {start}");
    // The line bound counts film lines only (the gate before the film does not use it up).
    assert_eq!(kept, 1000);
    let mut ours: Vec<String> = writes(&s).into_iter().filter(|h| !skip(h)).collect();
    // Our one addition: after a clean end the front panel goes back to ready (0x0014, TLB's
    // idle value); the captured scan ended in LostSync, so TLB showed the error instead.
    assert_eq!(ours.pop().as_deref(), Some("02 06 44 03 82 09 14 00"));
    // 6 end-of-corrections writes, 9 scan writes (with the DX start), 6 stop writes.
    assert_eq!(captured.len(), 21, "{captured:?}");
    assert!(captured.contains(&"02 06 40 03 91 3C 00 01".to_string()));
    assert_eq!(captured, ours);
}

/// Base 4 + IR against the original's run-6 scan 1 (PSI, work/reports/psi-capture.txt §1.2-1.3):
/// from the end of the corrections (acquire off 0x162 at 63.62 s) to the end of the stop
/// (91.40 s). Inputs: this unit's EEPROM backup (Base-4 Offset 41, MotorSpeed_Ir 19225 ×
/// MotorAdjust_Ir 1000 → `A5 19 4B`), the corrections' end state as captured (currents R 4 /
/// G 15 / B 9 / IR 4; LEDs as the IR-lag pass left them: visible off, IR on), the film duties
/// reconstructed from the captured on-times (B 243, IR 240, R 224, G 289: duty = (on − 0.5) /
/// p), and the first 600 transfers of the captured EP6 stream (`seg_01.bin`: 4000-sample lines,
/// open gate, so the data ends in data timeouts before the film). Deliberate differences: (a)
/// our scan start sends ResetFifos and the 0x82 again (TLB's order of run 5 and run-6 scan 2;
/// PSI's scan 1 skipped them right after its corrections); (b) PSI's second `91 C5 00 01` near
/// the film end of scan 1 (89.12 s, not traced); (c) PicL 0x92 (never sent by us); (d) our
/// lamp-off currents / on-times 0 before 80 00; (e) the front-panel LED values (reg 9).
#[test]
fn scan_base4_ir_replays_run6_scan1() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../work");
    let dec = root.join("agent_psi/dec");
    let ee = root.join("eeprom-backup");
    let (Ok(events), Ok(a), Ok(b)) = (
        std::fs::read_to_string(dec.join("events.txt")),
        std::fs::read(ee.join("sectionA-primary.bin")),
        std::fs::read(ee.join("sectionB-primary.bin")),
    ) else {
        eprintln!("skipped: run-6 capture (work/agent_psi/dec) or EEPROM backup not in work/");
        return;
    };
    let mut seg = vec![0u8; 600 * TRANSFER_BYTES];
    {
        use std::io::Read;
        let Ok(mut f) = std::fs::File::open(dec.join("seg_01.bin")) else {
            eprintln!("skipped: seg_01.bin absent");
            return;
        };
        f.read_exact(&mut seg).unwrap();
    }
    let unit = scan::Unit::parse(&a, &b).unwrap();
    let res = scan::Resolution::Base4;
    assert_eq!((unit.bases[0], unit.adjusts_ir[0], unit.speed_at(res)), ([41, 25207, 19225], 1000, 0x4B19));
    let entry = unit.entry_at(res).unwrap();
    let model = super::Model::Plus;
    let p = entry.exact_period(model);
    let duty = |on: f64| (on - 0.5) / p;
    let film = [224.0, 289.0, 243.0].map(duty);
    let mut cal = ledcal::Outcome::new(model, entry);
    cal.converged = true;
    cal.currents = [4, 15, 9];
    cal.film = Some(film);
    cal.open_gate = std::array::from_fn(|c| film[c] / 10f64.powf(ledcal::DENSITY[c]));
    cal.dark.dark = std::array::from_fn(|_| vec![300; 1000]);
    cal.bright = std::array::from_fn(|_| vec![0x10000; 1000]);
    let ir = cal.ir.as_mut().expect("Base 4 is the IR entry");
    ir.current = 4;
    ir.open_gate = duty(240.0);
    ir.film = Some(duty(240.0));
    cal.lamp = ledcal::Lamp {
        enabled: false,
        currents: cal.currents,
        duties: film,
        on_times: film.map(|d| ledcal::on_time_at(p, d)),
        ir: ledcal::IrLamp {
            enabled: true,
            current: 4,
            duty: duty(240.0),
            on_time: 240,
        },
    };
    cal.dx_word = scan::dx_word(res);
    // bDrvLampOn's settle for 80 02 -> 80 03 (visible rising, IR-mode ceilings): G 15/24 x 5 s x
    // duty (here the duty rebuilt from the on-time, 288.5 / 300) = 3.005 s (run 6: 3.03 s
    // between the lamp write and the motor).
    let (max, _) = ledcal::max_currents_ir(model);
    assert_eq!(ledcal::settle_ms(&cal.lamp, true, cal.currents, film, max), 3005);
    let skip = |h: &str| {
        h.starts_with("02 05 40 02 06")
            || h.starts_with("02 05 44 02 06")
            || h.starts_with("02 06 44 03 82 09")
            || h == "04 03 40 00 92"
            || h == "02 08 40 05 81 00 00 00 00 00"
            || h.starts_with("02 0F 40 0C 82 00 00 00 00 00 00 00 00 00 00")
            || h == "04 03 44 00 00"
    };
    let mut captured: Vec<String> = events
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let t: f64 = it.next()?.parse().ok()?;
            (it.next()? == "OUT" && (63.60..91.41).contains(&t)).then(|| it.collect::<Vec<_>>().join(" "))
        })
        .filter(|h| h.starts_with("02 ") || h.starts_with("04 "))
        .filter(|h| !skip(h))
        .collect();
    let dx = "02 06 40 03 91 C5 00 01";
    // (b): PSI's second DX start of scan 1.
    assert_eq!(captured.iter().filter(|h| *h == dx).count(), 2);
    let second = captured.iter().rposition(|h| h == dx).unwrap();
    captured.remove(second);
    let mut s = scanner();
    let mut d = Stream { bytes: seg, pos: 0 };
    let limits = scan::Limits {
        max_lines: 1000,
        ..Default::default()
    };
    let mut kept = 0;
    let out = scan::scan_with(&mut s, &mut d, unit, limits, cal, |_| {}, |_| {}, |_| {}, || false, |l: &[u16]| {
        assert_eq!(l.len(), 4000);
        kept += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(out.on_times, Some([224, 289, 243]));
    assert_eq!(out.speed, 0x4B19);
    assert!(out.status.markers_ok);
    // 600 transfers of 4000-sample lines (the stream starts one sample before the first
    // marker, so the last line is incomplete), all open gate (scan 1's leader is longer).
    assert_eq!(out.status.lines, 600 * TRANSFER_BYTES / 8000 - 1);
    assert_eq!((out.status.film, out.end), (scan::Film::Gate, scan::End::DataTimeout));
    assert_eq!(kept, 0);
    let mut ours: Vec<String> = writes(&s).into_iter().filter(|h| !skip(h)).collect();
    // (a): our scan start repeats ResetFifos and the 0x82 (after the end of the corrections'
    // 6 writes: acquire off, ResetFifos x 2, reg 4, 80 03, 82).
    let lamp = "02 0F 40 0C 82 F3 00 F0 00 E0 00 00 00 21 01 2C 01";
    assert_eq!(ours[6..9], ["02 04 10 01 84 02", "04 03 40 00 8A", lamp]);
    ours.drain(6..9);
    assert_eq!(captured.len(), 15, "{captured:?}");
    assert!(captured.contains(&lamp.to_string()));
    assert_eq!(captured, ours);
}

/// The same at the scan's resolution: our `led-cal` at the Base-16 entry (Offset 81, this
/// unit's EEPROM value) against the run-5 corrections before the first scan (313.8-335.4 s,
/// docs/re/capture-scan.md §2). Extract made from the decoded capture by
/// `work/agent_scan-impl/run5cal.py` (`run5_passes.bin`, `run5_seq.txt`, 2075-px lines; same
/// pass rule as `calcheck.py`); skipped when absent. Compared: every write from the calibration
/// window (FPGA reg 4 = 6) to the original's acquire-off.
#[test]
fn led_cal_base16_replays_run5() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../work/agent_scan-impl");
    let (Ok(raw), Ok(seq)) = (
        std::fs::read(dir.join("run5_passes.bin")),
        std::fs::read_to_string(dir.join("run5_seq.txt")),
    ) else {
        eprintln!("skipped: run-5 extract not in work/agent_scan-impl");
        return;
    };
    let window = "02 06 44 03 82 04 06 00";
    let captured: Vec<String> = seq
        .lines()
        .filter_map(|l| l.trim_start().split("  ").nth(1).map(str::to_string))
        .filter(|h| comparable(h))
        .skip_while(|h| h != window)
        .collect();
    let sh = new_sh();
    let mut s = Scanner {
        sh: sh.clone(),
        next: vec![],
        sent: vec![],
    };
    let passes = load_passes(&raw);
    assert_eq!(passes[0].1.len(), 2075 * CHANNELS);
    let mut d = Data {
        sh,
        passes,
        line: 0,
        pass: 0,
    };
    let entry = super::darkcal::Entry::base16(81).unwrap();
    let out = ledcal::run_at(&mut s, &mut d, entry, |_| {}, |_| {}, |_| {}, || false).unwrap();
    let ours: Vec<String> = s
        .sent
        .iter()
        .filter(|p| matches!(p[0], 2 | 4))
        .map(|p| hex(p))
        .filter(|h| comparable(h))
        .skip_while(|h| h != window)
        .collect();
    let end_c = captured
        .iter()
        .rposition(|h| h == "02 06 44 03 82 00 60 00")
        .unwrap();
    let end_o = ours
        .iter()
        .rposition(|h| h.starts_with("02 0F 40 0C 82 00 00 00 00 00 00 00 00 00 00"))
        .unwrap();
    let n = end_c.min(end_o);
    let same = (0..n).find(|&i| captured[i] != ours[i]).unwrap_or(n);
    // Equal through the window, the whole dark-offset search (final 0x2F/0x2C/0x2E), both
    // fixed-pattern passes, the LED current search (final R 4, G 7, B 5) and the first duty
    // passes. The second duty pass's G on-time then differs by one count (0x175 vs 0x174):
    // the extract's 32-line window is not TLB's exact one (TLB drops two ring chunks after the
    // flush; capture-scan.md §9.1 found the same 0.1-0.4 % for R), and from there on the
    // simulated lines no longer follow our on-times.
    let lo = same.saturating_sub(3);
    assert!(
        same >= 77,
        "first difference at write {same} of {n}:\n captured {:?}\n ours     {:?}",
        &captured[lo..(same + 3).min(captured.len())],
        &ours[lo..(same + 3).min(ours.len())],
    );
    assert_eq!(out.dark.search.offsets, [47, 44, 46]);
    let cur = &captured[..same];
    assert!(cur.contains(&"02 08 40 05 81 05 00 04 00 07".to_string()));
    assert!(ours[..same].contains(&"02 08 40 05 81 05 00 04 00 07".to_string()));
}

/// EP 0x86 for the run-6 replay: like [`Data`], but the passes are counted from the first
/// ResetFifos after `start` (PSI sent no init before its corrections, ours does), each pass
/// has its own line length (3 or 4 planes), and every transfer holds whole lines up to at
/// least [`TRANSFER_BYTES`], so the reader's byte budget is met at any line length.
struct PassData {
    sh: Sh,
    passes: Vec<(usize, Vec<u32>)>,
    base: usize,
    line: usize,
    pass: usize,
}

impl DataChannel for PassData {
    type Error = ReplayErr;
    fn start(&mut self, _len: usize, _depth: usize) -> Result<(), ReplayErr> {
        // `start` follows the data-flow ResetFifos, the extract's pass 0.
        self.base = self.sh.lock().unwrap().resets.saturating_sub(1);
        Ok(())
    }
    fn next(&mut self, _t: Duration) -> Result<Option<Vec<u8>>, ReplayErr> {
        let k = self.sh.lock().unwrap().resets.saturating_sub(1) - self.base;
        if k != self.pass {
            self.pass = k;
            self.line = 0;
        }
        let (n, sums) = &self.passes[k.min(self.passes.len() - 1)];
        let n = (*n).max(1);
        let mut v = Vec::with_capacity(2 * TRANSFER_BYTES);
        while v.len() < TRANSFER_BYTES {
            let j = (self.line % n) as u32;
            for (i, s) in sums.iter().enumerate() {
                let x = s / n as u32 + u32::from(j < s % n as u32);
                let x = if i == 0 { x | 1 } else { x };
                v.extend((x.min(0xFFFF) as u16).to_le_bytes());
            }
            self.line += 1;
        }
        Ok(Some(v))
    }
    fn stop(&mut self) -> Result<(), ReplayErr> {
        Ok(())
    }
}

/// `PKCAL4` (work/agent_base4-cal-replay/run6cal.py): per pass its line count and per-sample
/// sums, each pass with its own line length.
fn load_passes4(raw: &[u8]) -> Vec<(usize, Vec<u32>)> {
    assert_eq!(&raw[..6], b"PKCAL4");
    let u32_at = |o: usize| u32::from_le_bytes(raw[o..o + 4].try_into().unwrap()) as usize;
    let mut o = 10;
    (0..u32_at(6))
        .map(|_| {
            let (lines, len) = (u32_at(o), u32_at(o + 4));
            o += 8;
            let sums = (0..len).map(|i| u32_at(o + 4 * i) as u32).collect();
            o += 4 * len;
            (lines, sums)
        })
        .collect()
}

/// Base 4 + IR: our `led-cal` at the IR entry (Offset 41, this unit's Base-4 value) against
/// the run-6 PSI corrections (50.99-63.62 s, work/reports/psi-capture.txt). Extract
/// `work/agent_base4-cal-replay/run6cal.py` (`run6_passes.bin`: 1038-px lines, 3 planes in the
/// dark-offset search, 4 planes from the fixed pattern on; `run6_seq.txt`); skipped when
/// absent. Compared: every write from the calibration window (reg 0 = 0x160) to the end of the
/// IR-lag pass (the original's acquire off 0x162 / our LED-off).
#[test]
fn led_cal_base4_ir_replays_run6() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../work/agent_base4-cal-replay");
    let (Ok(raw), Ok(seq)) = (
        std::fs::read(dir.join("run6_passes.bin")),
        std::fs::read_to_string(dir.join("run6_seq.txt")),
    ) else {
        eprintln!("skipped: run-6 extract not in work/agent_base4-cal-replay");
        return;
    };
    let window = "02 06 44 03 82 00 60 01";
    let captured: Vec<String> = seq
        .lines()
        .filter_map(|l| l.trim_start().split("  ").nth(1).map(str::to_string))
        .filter(|h| comparable(h))
        .skip_while(|h| h != window)
        .collect();
    let sh = new_sh();
    let mut s = Scanner {
        sh: sh.clone(),
        next: vec![],
        sent: vec![],
    };
    let mut passes = load_passes4(&raw);
    assert_eq!(passes.len(), 40);
    assert_eq!((passes[1].1.len(), passes[8].1.len()), (1038 * 3, 1038 * 4));
    // The original's own bright pass (extract pass 38, 62.98 s) has B at the ADC ceiling (128-line
    // average up to 65534; 381 of the 1038 pixels at or above 0xFE00, 361 at 65280 or more,
    // from pixel 521 on): PSI kept a clipped B table. Our clip check
    // (`ledcal::CLIP_LEVEL`, ours, not TLB's) refuses that and ends before the IR-lag pass; to
    // replay the IR-lag pass too, B is held just below the clip level in that pass only (it
    // changes the B bright table, no write).
    let (n_b, bright) = &mut passes[38];
    assert_eq!((*n_b, bright.len()), (128, 1038 * 4));
    let cap = (ledcal::CLIP_LEVEL - 1) * 128;
    let clipped = bright[..1038 * 3].iter().skip(2).step_by(3).filter(|s| **s / 128 >= ledcal::CLIP_LEVEL).count();
    assert_eq!(clipped, 381);
    bright[..1038 * 3].iter_mut().skip(2).step_by(3).for_each(|s| *s = (*s).min(cap));
    let mut d = PassData {
        sh,
        passes,
        base: 0,
        line: 0,
        pass: 0,
    };
    let entry = super::darkcal::Entry::base4(41).unwrap();
    let out = ledcal::run_at(&mut s, &mut d, entry, |_| {}, |_| {}, |_| {}, || false).unwrap();
    let ours: Vec<String> = s
        .sent
        .iter()
        .filter(|p| matches!(p[0], 2 | 4))
        .map(|p| hex(p))
        .filter(|h| comparable(h))
        .skip_while(|h| h != window)
        .collect();
    let end_c = captured
        .iter()
        .rposition(|h| h == "02 06 44 03 82 00 62 01")
        .unwrap();
    let end_o = ours
        .iter()
        .rposition(|h| h.starts_with("02 0F 40 0C 82 00 00 00 00 00 00 00 00 00 00"))
        .unwrap_or(ours.len());
    // Ours ends with the LED-off, the original with acquire off (it goes on into the scan).
    assert_eq!((end_c, end_o), (156, 156), "{:?}", out.failed);
    // Equal, or both 0x82 lamp packets whose on-time words differ by at most one count: the
    // simulated lines are the extract's 32-line averages, not TLB's exact window, so an on-time
    // at a rounding edge can come out one count apart (run 6 round 1, G at 60.59 s: 109 of the
    // 2016 32-line window pairs in the capture give TLB's 119, the others 120). The data does
    // not follow our on-times, so the next pass is again equal.
    let near = |a: &str, b: &str| {
        let w = |h: &str| -> Vec<i32> { h.split(' ').map(|x| i32::from_str_radix(x, 16).unwrap()).collect() };
        let (a, b) = (w(a), w(b));
        a.len() == 17
            && b.len() == 17
            && a[..5] == b[..5]
            && (5..17).step_by(2).all(|i| ((a[i] | a[i + 1] << 8) - (b[i] | b[i + 1] << 8)).abs() <= 1)
    };
    let off: Vec<usize> = (0..end_c).filter(|&i| captured[i] != ours[i]).collect();
    for &i in &off {
        assert!(near(&captured[i], &ours[i]), "write {i}: captured {} ours {}", captured[i], ours[i]);
    }
    // Exactly equal through the window, the dark-offset search, both fixed-pattern passes, the
    // whole current search (IR lane included) and the first duty passes; then three one-count
    // on-time differences (G twice, IR once) in round 1; round 2 (G current 14 -> 15), the
    // bright pass and the IR-lag pass (80 02, the scan on-times) equal again.
    assert_eq!(off, [114, 117, 123], "{:?}", off.iter().map(|&i| (&captured[i], &ours[i])).collect::<Vec<_>>());
    assert_eq!(captured[152..156], ours[152..156]);
    assert_eq!(captured[152], "02 04 40 01 80 02");
    assert!(out.failed.is_none() && out.converged, "{:?}", out.failed);
    assert_eq!(out.dark.search.offsets, [48, 45, 47]);
    assert_eq!(out.currents, [4, 15, 9]);
    let ir = out.ir.as_ref().unwrap();
    assert_eq!((ir.current, ir.lag[0].len()), (4, 1000));
}
