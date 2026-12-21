//! Stage 7 of the command session: a film scan of one strip, F-135 Plus only, at Base 16, 8 or 4
//! and for colour negative, positive, B&W or B&W C41 film ([`Mode`]; the IR lane with colour
//! negative only, and always at Base 4, [`Mode::supported_ir`]). The run-time corrections at the
//! scan's resolution entry and with the film's light config (stages 5 and 6), then the scan
//! exactly in the order the original software sent it in the run-5 capture
//! (docs/re/capture-scan.md §3), with the values derived by TLB's rules (§9, §11). The design,
//! the packets and their sources are docs/design/session.md §11.
//!
//! Per mode (capture-scan.md §11): the entry (window, integration, period, four-line mode,
//! line length, stagger), the motor speed `Speed × Adjust / 1000` of that resolution, the
//! film densities (duty caps, film duties), the film-detect thresholds, and for positive film
//! one more 0x82 with the open-gate duties after the one with the film duties (TLB 1002e40a).
//!
//! Safety: only packets seen in the original's scans or already sent by the earlier stages. The
//! motor speed (PicM 0xA5), run (0xA0), front-panel LED (FPGA reg 9), scan window (FPGA reg 4)
//! and lamp packets are built only here and in `ledcal`, each checked before sending. PicL 0x91
//! (DX session start) is sent twice with the word of the resolution and IR lane ([`dx_word_ir`]:
//! captured or from TLB's formula, one for every resolution) and 0x92 (DX stop, may write the
//! PicL EEPROM) is never built: the session is left running and re-armed by the next 0x91.
//! Every loop is bounded: lines ([`Limits::max_lines`]), wall-clock time
//! ([`Limits::max_seconds`]), the no-film timeout, completed transfers and data timeouts. Once
//! the stage-2 init has completed, the stop path runs on every path: EP6 transfers cancelled,
//! acquire off, LEDs off (currents 0, on-times 0, 0x80 = 0, confirmed by lamp status bit 4),
//! ResetFifos, motor stop, front LED; each step is attempted even if an earlier one failed.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::capture::{
    ACQUIRE_OFF, BodyError, CAPTURE, CHANNELS, DATA_TIMEOUT, DataChannel,
    MAX_TIMEOUTS, TRANSFER_BYTES, ack, fault, reset_fifos, word,
};
use super::darkcal::{BodyErr, Entry, OFFSET_RANGE, OFFSET_RANGE_BINNED};
use super::dxraw::{self, Gate, Shared};
use super::init::{self, safe, write};
use super::lamp::{DX_DRAIN_MAX, DX_READ, Tick, dx_has_record, switch_off, tick};
use super::ledcal::{self, on_time_at};
pub use super::mode::{FilmType, Mode, Resolution};
use super::{
    Channel, FX2_STATUS, Model, PIC_READS, Packet, ProbeError, Reply, Request, Step, run_with,
    step,
};
use crate::colour::NegMatrix;
#[cfg(test)]
use crate::colour::{self, Display, correct14};
use crate::eeprom::{self, CopyResult};

/// Scan pixels per line at Base 16 (FPGA reg 5 − reg 4 = H). Other resolutions: the entry's P
/// ([`Entry::p`], Base 8 1500).
pub const PIXELS: usize = Resolution::Base16.pixels();
/// Samples per scan line at Base 16 (R, G, B per pixel).
pub const LINE_SAMPLES: usize = PIXELS * CHANNELS;
/// Bytes per scan line at Base 16.
pub const LINE_BYTES: usize = LINE_SAMPLES * 2;
/// Channel stagger at Base 16 (DPI entry +0x88, `CiBufferStrip::bInit`): output line j takes R
/// from strip line j, G from j + 8, B from j + 16. Base 8: 6 ([`Entry::stagger`]).
pub const STAGGER: usize = Resolution::Base16.stagger();
/// Colour-negative light config `DetectWhite_G` / `DetectFilm_G` defaults (`CiConfigDpi` ctor);
/// per film: [`FilmType::thresholds`].
pub const DETECT_WHITE: f64 = FilmType::Negative.thresholds().0;
pub const DETECT_FILM: f64 = FilmType::Negative.thresholds().1;
/// Margin below the mean of the first three lines when the thresholds are re-based.
pub const REBASE_MARGIN: f64 = 100.0;
/// EP6 transfers kept queued during the scan (TLB: 1; the run-5 sync losses came from gaps
/// between transfers, capture-scan.md §5.3). 16 × 20 KB ≈ 60 ms of data at 5.5 MB/s.
pub const QUEUE_DEPTH: usize = 16;
/// A poll tick (FX2 status, interrupts, lamp reads, fault check) every this many transfers
/// (≈ 0.24 s at 270 transfers/s).
pub const POLL_EVERY: usize = 64;
/// Strip capacity in lines at Base 16 (TLB's value, the strip buffer's line count, is not
/// decoded): 150 000 lines ≈ 1.76 m of film at ≈ 85 lines/mm, longer than a 36-exposure roll
/// (≈ 1.6 m). Other resolutions: the same length ([`Resolution::max_lines`], Base 8 112 523).
/// Counted on stored film lines, not on lines read: the empty gate while waiting for the film
/// does not use it up.
pub const MAX_LINES: usize = Resolution::Base16.max_lines();
/// Default and upper bound of the scan's wall-clock limit (data flow only, including the wait
/// for the film). 360 s was too short: a hand-fed partial roll took 314 s (2026-12-07).
pub const DEFAULT_SECONDS: u64 = 900;
pub const MAX_SECONDS: u64 = 900;
/// `bDriveMotorAdvanceFilm`'s clamp of the speed word (F-135 Plus).
pub const SPEED_RANGE: std::ops::RangeInclusive<u32> = 1000..=32766;
/// TLB clamps every EEPROM motor adjust value to this on read.
pub const ADJUST_RANGE: std::ops::RangeInclusive<u16> = 900..=1100;

/// FPGA reg 9 (front panel) values of the run-5 scans (capture-scan.md §4).
pub const LED_READY: u16 = 0x0014;
pub const LED_SCAN: u16 = 0x0214;
pub const LED_SCANNING: u16 = 0x0215;
pub const LED_STOPPED: u16 = 0x0217;
pub const LED_ERROR: u16 = 0x011B;
const LEDS: [u16; 5] = [LED_READY, LED_SCAN, LED_SCANNING, LED_STOPPED, LED_ERROR];

/// PicL DX session start words per resolution without IR. Base 16 0x003C (run 5, all three
/// starts); Base 4 with IR 0x00C5 (run 6, PSI: before the corrections at 29.357 s and after
/// acquire on at 66.912 s; `bCalibrateBefore` / `bBeforeScan` take the IR word +0xB0 when the
/// IR flag is set). The visible Base-4 word 0x0107 (run 4) is not used: Base 4 scans with IR
/// only. Base 8 0x0075: not captured, from TLB's formula (capture-scan.md §9.4) [C+R]; the same
/// formula's IR words 0x4D / 0x31 read DX on hardware 2026-12-09, so DX is read at every
/// resolution by default (user decision 2026-12-09).
const DX_WORDS: [(Resolution, u16); 3] =
    [(Resolution::Base16, 0x003C), (Resolution::Base8, 0x0075), (Resolution::Base4, 0x00C5)];
/// The IR words at Base 8 / 16 (`DPI entry +0xB0`, 2026-12-09): not captured, but TLB's formula
/// (capture-scan.md §9.4: 118.5 with the IR integration) gives 0x4D / 0x31, exactly the
/// external reference's measured IR words, and the same formula gives run 6's captured 0xC5
/// [C+R]. Both read DX on hardware 2026-12-09 (session.md §11.9b).
const DX_WORDS_IR: [(Resolution, u16); 3] = [
    (Resolution::Base4, 0x00C5),
    (Resolution::Base8, 0x004D),
    (Resolution::Base16, 0x0031),
];

/// The captured DX start word of a resolution, if there is one.
pub fn dx_word(res: Resolution) -> Option<u16> {
    DX_WORDS.iter().find(|(r, _)| *r == res).map(|&(_, w)| w)
}

/// The DX start word of a scan at `res` with or without the IR lane (`bCalibrateBefore` /
/// `bBeforeScan` take the IR word when the IR flag is set).
pub fn dx_word_ir(res: Resolution, ir: bool) -> Option<u16> {
    if ir {
        DX_WORDS_IR.iter().find(|(r, _)| *r == res).map(|&(_, w)| w)
    } else {
        dx_word(res)
    }
}

/// PicL COMMAND/WRITE 0x91 `02 06 <PicL> 03 91 <word LE> 01`, the DX session start (captured
/// `02 06 40 03 91 3C 00 01`, acknowledged `07 02 40 00`). The word must be one of [`DX_WORDS`].
/// The matching stop, 0x92, may write the PicL EEPROM: it is never built (it is in
/// `FORBIDDEN_CMDS`, so [`safe`] refuses it).
pub fn dx_start_request(model: Model, word: u16) -> Request {
    assert!(
        DX_WORDS.iter().chain(&DX_WORDS_IR).any(|&(_, w)| w == word),
        "DX start word {word:#06x} is not a known word"
    );
    let w = word.to_le_bytes();
    checked(
        "PicL DX session start (0x91)",
        Packet::write(model.pic_l(), 0x91, &[w[0], w[1], 1]),
        "CiCmdComm::bDrvDxStart 1000a7b0; run 5 at 313.89 s, 348.25 s, 433.48 s",
    )
}

// 0x91 passes the allow-list, its stop 0x92 never does.
const _: () = assert!(
    safe(&Packet::write(0x40, 0x91, &[0x3C, 0, 1]))
        && !safe(&Packet::write(0x40, 0x92, &[1]))
        && !safe(&Packet::command(0x40, 0x92))
);

const SRC_MOTOR: &str =
    "CiScanner::bDriveMotorAdvanceFilm (speed = MotorSpeed x MotorAdjust / 1000), from bBeforeScan 1002e655";
const SRC_LED: &str = "front panel LED (FPGA reg 9), values of the run-5 scans";

// Compile-time guard: the scan's own command bytes pass the forbidden-byte / bootloader check.
const _: () = assert!(
    safe(&Packet::write(0x44, 0xA5, &[0, 0]))
        && safe(&Packet::command(0x44, 0xA0))
        && safe(&word(0x44, 0x82, 9, 0))
        && safe(&word(0x44, 0x82, 4, 0))
);

/// The per-unit values the driver takes from the calibration EEPROM (scanner-control.md §9.2):
/// section A +0x20 Base-16 `{Offset, MotorSpeed}`, section B +0x18 Base-16 `MotorAdjust`, the
/// three per-resolution triples (section A +0x14), the per-resolution `MotorAdjust` (section B
/// +0x08 / +0x10 / +0x18) and the colour-negative matrix (+0x26).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Unit {
    /// Base 16 (= `bases[2][0]`).
    pub offset: u16,
    /// Base 16 (= `bases[2][1]`).
    pub motor_speed: u16,
    /// Base 16, as stored (before TLB's 900..=1100 clamp; = `adjusts[2]`).
    pub motor_adjust: u16,
    /// Section A +0x14: Base 4, Base 8, Base 16, each `{Offset, Speed, Speed_Ir}`.
    pub bases: [[u16; 3]; 3],
    /// Section B +0x08 / +0x10 / +0x18: `MotorAdjust` of Base 4, Base 8, Base 16, as stored
    /// (the first word of each resolution's four; the IR and drag words are not used).
    pub adjusts: [u16; 3],
    /// Section B +0x0C / +0x14 / +0x1C: `MotorAdjust_Ir` of Base 4, Base 8, Base 16 (the third
    /// word of each resolution's four), as stored.
    pub adjusts_ir: [u16; 3],
    /// Section A +0x26 (`NegMatrix`), for the colour-negative positive.
    pub neg_matrix: NegMatrix,
}

/// This unit's values (work/eeprom-backup), for dry runs and tests; at run time they come from
/// the scanner's EEPROM. The matrix is not included (zero).
pub const EXAMPLE_UNIT: Unit = Unit {
    offset: 81,
    motor_speed: 5780,
    motor_adjust: 1014,
    bases: [[41, 25207, 19225], [82, 11203, 7405], [81, 5780, 4739]],
    adjusts: [1000, 1000, 1014],
    adjusts_ir: [1000, 1000, 1000],
    neg_matrix: NegMatrix::ZERO,
};

impl Unit {
    /// From the two sections as read (header included, CRC checked by `eeprom::check`).
    pub fn parse(a: &[u8], b: &[u8]) -> Result<Unit, String> {
        let a = eeprom::check(eeprom::COPIES[0], a.to_vec()).ok_or("section A: short")?;
        let b = eeprom::check(eeprom::COPIES[2], b.to_vec()).ok_or("section B: short")?;
        Unit::from_copies(&[a, b])
    }

    /// From copies read by `eeprom::read_all`: the first CRC-good copy of each section, as TLB
    /// (primary, then backup). A section without a good copy is an error (TLB would fall back
    /// to registry values we do not have).
    pub fn from_copies(copies: &[CopyResult]) -> Result<Unit, String> {
        let good = |off: [u16; 2]| {
            copies
                .iter()
                .find(|c| off.contains(&c.copy.offset) && c.status == eeprom::Status::Ok)
        };
        let a = good([0x0000, 0x0400]).ok_or("EEPROM section A: no CRC-good copy")?;
        let b = good([0x0800, 0x0A00]).ok_or("EEPROM section B: no CRC-good copy")?;
        let w = |r: &[u8], o: usize| {
            r.get(o..o + 2)
                .map(|x| u16::from_le_bytes([x[0], x[1]]))
                .ok_or(format!("EEPROM section too short for +{o:#x}"))
        };
        let mut bases = [[0u16; 3]; 3];
        for (k, t) in bases.iter_mut().enumerate() {
            for (j, v) in t.iter_mut().enumerate() {
                *v = w(&a.raw, 0x14 + 6 * k + 2 * j)?;
            }
        }
        let unit = Unit {
            offset: w(&a.raw, 0x20)?,
            motor_speed: w(&a.raw, 0x22)?,
            motor_adjust: w(&b.raw, 0x18)?,
            bases,
            adjusts: [w(&b.raw, 0x08)?, w(&b.raw, 0x10)?, w(&b.raw, 0x18)?],
            adjusts_ir: [w(&b.raw, 0x0C)?, w(&b.raw, 0x14)?, w(&b.raw, 0x1C)?],
            neg_matrix: NegMatrix::from_section_a(&a.raw)
                .ok_or("EEPROM section A too short for the NegMatrix")?,
        };
        unit.entry()?;
        Ok(unit)
    }

    /// The Base-8 entry (the `dark-cal` / `led-cal` resolution) with this unit's Base-8 Offset
    /// (section A +0x1A).
    pub fn base8_entry(&self) -> Result<Entry, String> {
        let o = self.bases[1][0];
        Entry::base8(o).ok_or(format!(
            "Base-8 offset {o} outside {OFFSET_RANGE:?} or H + O − 6 not a multiple of 4"
        ))
    }

    /// The Base-16 entry with this unit's offset.
    pub fn entry(&self) -> Result<Entry, String> {
        Entry::base16(self.offset).ok_or(format!(
            "Base-16 offset {} outside {:?}",
            self.offset, OFFSET_RANGE
        ))
    }

    /// The entry of resolution `res` with this unit's Offset for it; Base 4 is the IR entry
    /// ([`Entry::base4`], Offset section A +0x14).
    pub fn entry_at(&self, res: Resolution) -> Result<Entry, String> {
        match res {
            Resolution::Base8 => self.base8_entry(),
            Resolution::Base4 => {
                let o = self.bases[0][0];
                Entry::base4(o).ok_or(format!(
                    "Base-4 offset {o} outside {OFFSET_RANGE_BINNED:?} or H + O > 0x424"
                ))
            }
            Resolution::Base16 => self.entry(),
        }
    }

    /// [`Unit::entry_at`] with the IR request: at Base 8 / 16 the entry with the IR light
    /// config ([`Entry::with_ir`]) if `ir`; Base 4 is IR always.
    pub fn entry_at_ir(&self, res: Resolution, ir: bool) -> Result<Entry, String> {
        let e = self.entry_at(res)?;
        Ok(if ir { e.with_ir() } else { e })
    }

    /// `bBeforeScan` 1002e655: trunc(MotorSpeed × MotorAdjust / 1000) of the scan's
    /// resolution, adjust clamped to 900..=1100, then `bDriveMotorAdvanceFilm`'s clamp to
    /// 1000..=32766. This unit: Base 16 5780 × 1014 → 5860 (captured), Base 8 11203 × 1000 →
    /// 11203 = 0x2BC3 (not captured). With IR (Base 4, [`Resolution::ir`]): `MotorSpeed_Ir` ×
    /// `MotorAdjust_Ir`, this unit 19225 × 1000 → 0x4B19 (run 6).
    pub fn speed_at(&self, res: Resolution) -> u16 {
        self.speed_at_ir(res, res.ir())
    }

    /// [`Unit::speed_at`] with or without the IR lane: with IR `MotorSpeed_Ir` (section A
    /// +0x18 / +0x1E / +0x24) × `MotorAdjust_Ir` (section B +0x0C / +0x14 / +0x1C) [C 1002e655
    /// + E]; this unit Base 8 7405 × 1000 → 0x1CED, Base 16 4739 × 1000 → 0x1283.
    pub fn speed_at_ir(&self, res: Resolution, ir: bool) -> u16 {
        let k = res.code();
        let (speed, adj) = if res.with_ir(ir) {
            (self.bases[k][2], self.adjusts_ir[k])
        } else {
            (self.bases[k][1], self.adjusts[k])
        };
        let adj = adj.clamp(*ADJUST_RANGE.start(), *ADJUST_RANGE.end());
        let s = speed as u32 * adj as u32 / 1000;
        s.clamp(*SPEED_RANGE.start(), *SPEED_RANGE.end()) as u16
    }

    /// The Base-16 motor speed ([`Unit::speed_at`]).
    pub fn speed(&self) -> u16 {
        self.speed_at(Resolution::Base16)
    }
}

/// Scan on-times for the film duties `DutyCycle_R/G/B` (= min(1, open-gate × 10^D)) at the
/// entry's exact period: `min(ceil(p × duty), trunc(p) − 2)`.
pub fn scan_on_times(model: Model, entry: &Entry, film: [f64; CHANNELS]) -> [u16; CHANNELS] {
    let p = entry.exact_period(model);
    film.map(|d| on_time_at(p, d))
}

/// Film duties from open-gate duties for `film`'s light config: min(1, open × 10^D).
pub fn film_duties(open_gate: [f64; CHANNELS], film: FilmType) -> [f64; CHANNELS] {
    ledcal::film_duties(open_gate, film.density())
}

fn checked(name: &'static str, packet: Packet, source: &'static str) -> Request {
    assert!(safe(&packet), "scan packet {packet}");
    ack(name, packet, source)
}

/// PicM WRITE 0xA5 motor speed (captured `02 05 44 02 A5 E4 16`), speed within [`SPEED_RANGE`].
pub fn motor_speed_request(model: Model, speed: u16) -> Request {
    assert!(SPEED_RANGE.contains(&(speed as u32)), "motor speed {speed}");
    checked(
        "PicM motor speed (0xA5)",
        Packet::write(model.pic_m(), 0xA5, &speed.to_le_bytes()),
        SRC_MOTOR,
    )
}

/// PicM COMMAND 0xA0: motor run forward (captured `04 03 44 00 A0`).
pub fn motor_run_request(model: Model) -> Request {
    checked(
        "PicM motor run forward (command 0xA0)",
        Packet::command(model.pic_m(), 0xA0),
        SRC_MOTOR,
    )
}

/// PicM COMMAND 0xA1: motor run in reverse (Kodak's call for a negative speed, i.e. eject;
/// scanner-control.md §6). The PicM handler is the one of 0xA0 with the direction bit set
/// (pic-firmware.md: 0x107.4). Never captured; only `advance --reverse` sends it.
pub fn motor_reverse_request(model: Model) -> Request {
    checked(
        "PicM motor run reverse (command 0xA1)",
        Packet::command(model.pic_m(), 0xA1),
        SRC_MOTOR,
    )
}

/// FPGA reg 9 (front panel) with one of the captured values.
pub fn led_request(model: Model, v: u16) -> Request {
    assert!(LEDS.contains(&v), "front LED value {v:#x}");
    checked(
        "PicM FPGA reg 9 (front panel LED)",
        word(model.pic_m(), 0x82, 9, v),
        SRC_LED,
    )
}

/// FPGA reg 4 = O: the scan window (reg 5 = H + O stays from the calibration window).
pub fn window_request(model: Model, entry: &Entry) -> Request {
    assert!(OFFSET_RANGE.contains(&entry.offset));
    checked(
        "PicM FPGA reg 4 first pixel = O (scan window)",
        word(model.pic_m(), 0x82, 4, entry.offset),
        "CiScanner::bDrvPutCcdFpgaSettings 1002c340, end of the run-time corrections (run 5, 335.42 s)",
    )
}

/// Whether `p` is a DX session start (PicL 0x91) with one of the known words, with or without
/// IR ([`dx_start_request`]).
pub fn is_dx_start_packet(model: Model, p: &Packet) -> bool {
    DX_WORDS.iter().chain(&DX_WORDS_IR).any(|&(_, w)| dx_start_request(model, w).packet == *p)
}

/// Whether `p` is an FPGA control, window or integration write that the run-time entry builders
/// send for some entry a valid EEPROM Offset gives ([`Entry::base8`] / [`Entry::base16`] /
/// [`Entry::base4`], each also [`Entry::with_ir`]): [`Entry::window`], [`Entry::acquire`],
/// [`Entry::acquire_ir_off`] and [`window_request`]. Run-time acceptance for the simulator.
pub fn is_entry_packet(model: Model, p: &Packet) -> bool {
    static SETS: std::sync::OnceLock<[std::collections::HashSet<Vec<u8>>; 2]> = std::sync::OnceLock::new();
    let sets = SETS.get_or_init(|| {
        Model::ALL.map(|m| {
            let mut s = std::collections::HashSet::new();
            let mut add = |r: Request| {
                s.insert(r.packet.bytes().to_vec());
            };
            for o in 0..=*OFFSET_RANGE_BINNED.end() {
                let entries = [Entry::base8(o), Entry::base16(o), Entry::base4(o)];
                for e in entries.into_iter().flatten().flat_map(|e| [e, e.with_ir()]) {
                    e.window(m).into_iter().for_each(&mut add);
                    add(e.acquire(m, true));
                    add(e.acquire(m, false));
                    add(e.acquire_ir_off(m));
                    if OFFSET_RANGE.contains(&e.offset) {
                        add(window_request(m, &e));
                    }
                }
            }
            s
        })
    });
    sets[model.index()].contains(p.bytes())
}

/// Bounds of one scan.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_lines: usize,
    pub max_seconds: Duration,
    /// Stop when no film arrived within this time (TLB's `NoFilmTimeOut`, default not decoded).
    /// `None` (the default, user's choice 2026-12-06): wait for the film until `max_seconds` or a
    /// user stop (Enter or Ctrl-C, both take the clean stop path).
    pub no_film: Option<Duration>,
    /// Experimental, off by default: sample the DX/guide sensors (PicL 0x93, read-only) on a
    /// second thread during the read loop ([`super::dxraw`]); the result is
    /// [`Outcome::dx_raw`]. Off: not one packet differs.
    pub dx_raw: bool,
    /// Scratch Removal: scan with the IR lane at Base 8 / 16 too (user decision 2026-12-09;
    /// Base 4 always has it, [`Resolution::with_ir`]). Carried here because [`Mode`] is built
    /// literally by the GUI. Off by default.
    pub ir: bool,
    /// Cut strips (ours, docs/design/session.md §11.11): `Some` = after a strip's film end the
    /// roll goes on with the next strip fed by hand, until Done, the wait bound or the strip
    /// bound. `None` (the default) = one uncut roll, today's scan unchanged packet for packet.
    pub strips: Option<Strips>,
    /// Hot start (ours, docs/design/session.md §11.12): after a clean end of the roll
    /// ([`End::keeps_warm`]) the stop path leaves the LEDs lit at the scan on-times (acquire off,
    /// ResetFifos, motor stop and front LED as always), i.e. the state TLB holds between its
    /// corrections and the motor start; [`Outcome::warm`] says so and `Outcome::cal` keeps the
    /// corrections for the next roll ([`scan_with_strips`]). The caller must bound that state
    /// (poll ticks with [`tick_fault`], idle limit, then [`super::lamp::switch_off`]). Off (the
    /// default): today's stop path, LEDs off confirmed, packet for packet.
    pub keep_warm: bool,
}

/// Cut-strips bounds. Each strip is bracketed as TLB brackets one `ScanPictures` call (the
/// strip's own stop path after its film end, then the scan start again for the next strip:
/// forced poll pass, ResetFifos, LampOn, motor, acquire, DX start); the corrections are kept.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Strips {
    /// The next strip must arrive within this time after the previous strip's end; then the roll
    /// ends cleanly ([`End::NoFilm`] on the empty wait). [`Limits::no_film`] bounds the first.
    pub wait: Duration,
    /// At most this many strips per roll.
    pub max: usize,
}

/// Default wait for the next cut strip (ours).
pub const STRIP_WAIT: Duration = Duration::from_secs(120);
/// Longest allowed wait for the next cut strip.
pub const STRIP_WAIT_MAX: Duration = Duration::from_secs(600);
/// Strips per roll: TLB refuses a new `ScanPictures` once 25 rolls/strips are held in its scan
/// group (`EC_TooManyRolls`, `ScanPictures1` 1003c1d0); we use the same number per roll.
pub const MAX_STRIPS: usize = 25;

impl Default for Strips {
    fn default() -> Self {
        Strips {
            wait: STRIP_WAIT,
            max: MAX_STRIPS,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_lines: MAX_LINES,
            max_seconds: Duration::from_secs(DEFAULT_SECONDS),
            no_film: None,
            dx_raw: false,
            ir: false,
            strips: None,
            keep_warm: false,
        }
    }
}

impl Limits {
    /// The defaults with the line bound of `res` ([`Resolution::max_lines`]).
    pub fn for_res(res: Resolution) -> Limits {
        Limits {
            max_lines: res.max_lines(),
            ..Default::default()
        }
    }
}

/// Where the film is, per `uiGetScanLines_5`'s image rule (capture-scan.md §9.5).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Film {
    /// Open gate, no film yet.
    Gate,
    /// Film since this line.
    Film { start: usize },
    /// Film from `start` to `end` (exclusive): the gate was open again at `end`.
    Ended { start: usize, end: usize },
}

/// Film start/end from the per-line G mean: thresholds `DetectWhite_G` / `DetectFilm_G`,
/// re-based at the third line if it is above the film threshold (white = mean of lines 0-2 −
/// 100, film = white − (61000 − 54000)); start = first line below film; end = after the start,
/// first line at or above white.
#[derive(Debug, Clone)]
pub struct Detector {
    pub white: f64,
    pub film: f64,
    pub state: Film,
    first: Vec<f64>,
    n: usize,
}

impl Default for Detector {
    /// Colour negative's thresholds.
    fn default() -> Self {
        Detector::new(DETECT_WHITE, DETECT_FILM)
    }
}

impl Detector {
    /// With the light config's `DetectWhite_G` / `DetectFilm_G`.
    pub fn new(white: f64, film: f64) -> Detector {
        Detector {
            white,
            film,
            state: Film::Gate,
            first: Vec::new(),
            n: 0,
        }
    }

    /// With `film`'s thresholds ([`FilmType::thresholds`]; the same rule for every film, only
    /// the thresholds differ: `uiGetScanLines_5` reads no film-colour field).
    pub fn for_film(film: FilmType) -> Detector {
        let (w, f) = film.thresholds();
        Detector::new(w, f)
    }

    pub fn push(&mut self, mean_g: f64) -> Film {
        let j = self.n;
        self.n += 1;
        if j < 3 {
            self.first.push(mean_g);
        }
        match self.state {
            Film::Gate => {
                if j == 2 && mean_g > self.film {
                    let w = self.first.iter().sum::<f64>() / 3.0 - REBASE_MARGIN;
                    self.film = w - (self.white - self.film);
                    self.white = w;
                }
                if mean_g < self.film {
                    self.state = Film::Film { start: j };
                }
            }
            Film::Film { start } => {
                if mean_g >= self.white {
                    self.state = Film::Ended { start, end: j };
                }
            }
            Film::Ended { .. } => {}
        }
        self.state
    }
}

/// Dark/bright-corrected value of one sample: (raw − dark) × bright / 65536, clamped to
/// 0..=65535 (TLB's fixed-pattern correction without the black-level leak term).
pub fn correct(raw: u16, dark: u16, bright: u32) -> u16 {
    let v = ((raw as i64 - dark as i64).max(0) * bright as i64) >> 16;
    v.min(65535) as u16
}

/// The correction tables of one channel set, R, G, B, per scan pixel.
#[derive(Debug, Clone)]
pub struct Tables {
    pub dark: [Vec<u16>; CHANNELS],
    pub bright: [Vec<u32>; CHANNELS],
}

impl Tables {
    /// Entries per table (the scan pixels P).
    pub fn pixels(&self) -> usize {
        self.dark[0].len()
    }
    /// One registered raw line (R, G, B per pixel) corrected to 16 bits ([`correct`]) into `out`.
    pub fn correct_line(&self, raw: &[u16], out: &mut [u16]) {
        for (p, (r, o)) in raw.chunks_exact(CHANNELS).zip(out.chunks_exact_mut(CHANNELS)).enumerate() {
            for c in 0..CHANNELS {
                o[c] = correct(r[c], self.dark[c][p], self.bright[c][p]);
            }
        }
    }
    /// All six tables hold one entry per scan pixel of a supported resolution (Base 8 1500,
    /// Base 16 2000).
    pub fn usable(&self) -> bool {
        let n = self.pixels();
        Resolution::ALL
            .iter()
            .any(|r| r.pixels() == n)
            && self.dark.iter().all(|t| t.len() == n)
            && self.bright.iter().all(|t| t.len() == n)
    }
    /// Mean of the corrected G channel of one line of [`Tables::pixels`] × 3 samples.
    pub fn mean_g(&self, line: &[u16]) -> f64 {
        let n = self.pixels();
        let s: u64 = (0..n)
            .map(|p| correct(line[p * 3 + 1], self.dark[1][p], self.bright[1][p]) as u64)
            .sum();
        s as f64 / n as f64
    }
}

/// Why the scan's data flow ended.
#[derive(Debug, Clone, PartialEq)]
pub enum End {
    /// The gate was open again after the film (the normal end).
    FilmEnd,
    /// [`Limits::max_lines`] film lines stored (TLB: `SCANW_MAX_FILM_LENGTH_EXCEEDED`).
    MaxLines,
    /// No film within [`Limits::no_film`] (TLB: `EC_NoFilmTimeOut` 0xC6).
    NoFilm,
    /// [`Limits::max_seconds`] reached.
    TimeLimit,
    UserStop,
    /// Line `line` (0-based, counted from the first line of the stream) did not start with a
    /// marker (TLB: `EC_DRV_LostSync` 0x3EB). `stored` lines had been kept.
    MarkerLost { line: usize },
    /// [`MAX_TIMEOUTS`] data timeouts.
    DataTimeout,
    /// A poll tick reported a fault.
    Fault(String),
    /// The output sink failed.
    Output(String),
    /// The corrections did not produce what the scan needs; the scan was not started.
    Calibration(String),
    /// Our transfer bound.
    TransferBound,
    /// Cut strips: the user pressed Done while the gate was empty (no strip in the transport).
    Done,
}

impl End {
    /// A clean end after which [`Limits::keep_warm`] may leave the LEDs lit: the film end, Done,
    /// or the no-film bound (gate empty, nothing wrong). A user stop, a fault, a marker loss or
    /// any other bound ends warm-less (LEDs off confirmed).
    pub fn keeps_warm(&self) -> bool {
        matches!(self, End::FilmEnd | End::Done | End::NoFilm)
    }
}

/// A poll tick that must end a warm hold (or a read): TLB's fault mask or PicL's lamp
/// temperature fault flag, as the scan's read loop checks every tick.
pub fn tick_fault(model: Model, t: &Tick) -> Option<String> {
    fault(model, t)
}

/// Running state, reported at every poll tick.
#[derive(Debug, Clone)]
pub struct Status {
    pub lines: usize,
    pub stored: usize,
    pub film: Film,
    pub transfers: usize,
    pub timeouts: u32,
    pub elapsed: Duration,
    /// Every line so far began with its marker.
    pub markers_ok: bool,
}

#[derive(Debug)]
pub enum Progress<'a> {
    Cal(ledcal::Progress<'a>),
    /// Corrections done; the scan starts with these values (`open_gate`: positive film's
    /// second 0x82) and these correction tables (for correcting lines as they arrive).
    Start {
        on_times: [u16; CHANNELS],
        open_gate: Option<[u16; CHANNELS]>,
        speed: u16,
        tables: &'a Tables,
    },
    Scan(&'a Status),
    /// One PicL 0x90 reply (data bytes) the scan just read, as it goes into
    /// [`Outcome::dx_replies`]: each reply is reported once, in order, right after it was read
    /// (poll ticks of the scan loop and the drain before the stop path). Nothing is sent for it.
    Dx(&'a [u8]),
    /// Cut strips: the transport runs and waits for strip `index` (from 1); the lines stored
    /// from now on until [`Progress::StripEnd`] belong to it.
    StripStart { index: usize },
    /// Cut strips: strip `index` was scanned and its own stop path has run (LEDs off, motor
    /// stopped); `end` is why its data flow ended.
    StripEnd {
        index: usize,
        end: &'a End,
        status: &'a Status,
    },
}

/// One scanned cut strip ([`Limits::strips`]).
#[derive(Debug, Clone)]
pub struct StripOutcome {
    pub end: End,
    pub status: Status,
    pub dx_started: bool,
    pub dx_replies: Vec<Vec<u8>>,
    pub dx_raw: Option<dxraw::Capture>,
    pub thresholds: (f64, f64),
}

/// Result of a scan whose stop path and final probe succeeded.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub model: Model,
    pub unit: Unit,
    /// Resolution and film colour of the scan.
    pub mode: Mode,
    pub cal: ledcal::Outcome,
    /// On-times of the film duties (the first scan 0x82).
    pub on_times: Option<[u16; CHANNELS]>,
    /// Positive film only: on-times of the open-gate duties (the second scan 0x82, the LEDs'
    /// state while the film moves).
    pub open_gate_on_times: Option<[u16; CHANNELS]>,
    pub speed: u16,
    pub end: End,
    pub status: Status,
    /// The DX session was started (PicL 0x91 sent; only at a resolution with a captured word).
    pub dx_started: bool,
    /// Raw data bytes of every PicL 0x90 reply read during the scan, in order
    /// ([`super::dx::read`] decodes them).
    pub dx_replies: Vec<Vec<u8>>,
    /// The raw sensor capture, when [`Limits::dx_raw`] was set and the read loop ran.
    pub dx_raw: Option<dxraw::Capture>,
    pub thresholds: (f64, f64),
    /// Correction tables of the calibration (empty if it did not get that far).
    pub tables: Tables,
    /// Cut strips: every strip that stored film, in feed order (empty for an uncut roll). The
    /// fields above then describe the roll: `end` why the roll ended, `status` the last read
    /// (the wait that ended it), `dx_replies` / `dx_raw` empty.
    pub strips: Vec<StripOutcome>,
    /// [`Limits::keep_warm`] applied: the LEDs were left lit (`cal.lamp` as they are) with the
    /// motor stopped; `cal` holds the corrections for a hot start.
    pub warm: bool,
}

/// The per-strip part of a scan's result, borrowed: an uncut scan's own fields
/// ([`Outcome::whole`]) or one cut strip's ([`StripOutcome::view`]).
#[derive(Debug, Clone, Copy)]
pub struct StripView<'a> {
    pub end: &'a End,
    pub status: &'a Status,
    pub dx_started: bool,
    pub dx_replies: &'a [Vec<u8>],
    pub dx_raw: Option<&'a dxraw::Capture>,
    pub thresholds: (f64, f64),
}

impl Outcome {
    /// The scan's one strip (an uncut roll).
    pub fn whole(&self) -> StripView<'_> {
        StripView {
            end: &self.end,
            status: &self.status,
            dx_started: self.dx_started,
            dx_replies: &self.dx_replies,
            dx_raw: self.dx_raw.as_ref(),
            thresholds: self.thresholds,
        }
    }
}

impl StripOutcome {
    pub fn view(&self) -> StripView<'_> {
        StripView {
            end: &self.end,
            status: &self.status,
            dx_started: self.dx_started,
            dx_replies: &self.dx_replies,
            dx_raw: self.dx_raw.as_ref(),
            thresholds: self.thresholds,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ScanError<E: std::error::Error + 'static, D: std::error::Error + 'static> {
    #[error("stage-2 init: {0}")]
    Init(ProbeError<E>),
    /// The mode is not supported or the unit's entry for it is not valid; nothing was sent.
    #[error("{0} (nothing sent)")]
    Mode(String),
    #[error("the scan is implemented for the F-135 Plus only; {0} answered (nothing sent after the init)")]
    Model(Model),
    #[error(
        "{0} (afterwards: EP6 cancelled, acquire off, LEDs off and confirmed, FIFOs reset, motor stopped)"
    )]
    Command(ProbeError<E>),
    #[error(
        "EP 0x86: {0} (afterwards: EP6 cancelled, acquire off, LEDs off and confirmed, FIFOs reset, motor stopped)"
    )]
    Data(D),
    #[error("STOP PATH FAILED: {err}{main}; check that the LEDs are dark and the motor stopped, power-cycle the scanner")]
    Stop { main: String, err: String },
    #[error("final poll/probe: {0}")]
    Probe(ProbeError<E>),
}

struct Run<'a, R, T, P, S, K> {
    model: Model,
    entry: Entry,
    report: &'a mut R,
    on_tick: &'a mut T,
    progress: &'a mut P,
    stop: &'a mut S,
    sink: &'a mut K,
    limits: Limits,
    /// EP6 transfers queued (calibration or scan).
    started: bool,
    /// The motor was started / the scan LED sequence began.
    scanning: bool,
    /// The DX session (PicL 0x91) is running.
    dx_on: bool,
    /// Raw data bytes of every 0x90 reply read during the scan.
    dx: Vec<Vec<u8>>,
    /// The raw DX sensor capture ([`Limits::dx_raw`]).
    dx_raw: Option<dxraw::Capture>,
    /// Cut strips: the user's "Done" (checked only while the gate is empty).
    done: &'a mut dyn FnMut() -> bool,
    /// No-film bound of the current read ([`Limits::no_film`], or [`Strips::wait`] after the
    /// first cut strip).
    no_film: Option<Duration>,
}

fn data_of(r: Reply) -> (u8, Vec<u8>) {
    match r {
        Reply::Data { status, data } => (status, data),
        Reply::Host(_) => (0, Vec::new()),
    }
}

impl<R, T, P, S, K> Run<'_, R, T, P, S, K>
where
    R: FnMut(&Step),
    T: FnMut(&Tick),
    P: FnMut(Progress),
    S: FnMut() -> bool,
    K: FnMut(&[u16]) -> Result<(), String>,
{
    /// One PIC's interrupt register; acknowledge exactly the flags read if one is pending.
    fn service<C: Channel>(&mut self, ch: &mut C, reg2: &Request) -> Result<(), ProbeError<C::Error>> {
        let (header, d) = data_of(step(ch, reg2, self.report)?);
        if header & 0x80 != 0 {
            if let Some(a) = d.first().and_then(|&f| {
                init::ack_request(self.model, reg2.packet.addr(), f, f)
            }) {
                write(ch, self.model, &a, self.report)?;
            }
        }
        Ok(())
    }

    /// `bBeforeScan` → `bResetAllPicErrors`' forced poll pass, in the captured order: PicL reg
    /// 2, 0x90, 0x83, 0x84, 0x88, FX2 STATUS, PicM reg 2 (pending interrupts acknowledged).
    fn forced_pass<C: Channel>(&mut self, ch: &mut C) -> Result<(), ProbeError<C::Error>> {
        let reads = &PIC_READS[self.model.index()];
        self.service(ch, &reads[3])?;
        step(ch, &DX_READ[self.model.index()], self.report)?;
        for r in &reads[4..7] {
            step(ch, r, self.report)?;
        }
        step(ch, &FX2_STATUS, self.report)?;
        self.service(ch, &reads[2])
    }

    fn w<C: Channel>(&mut self, ch: &mut C, r: &Request) -> Result<(), ProbeError<C::Error>> {
        write(ch, self.model, r, self.report)
    }

    /// End of the corrections as captured (335.36 s): calibration transfers cancelled, acquire
    /// off, ResetFifos, scan window reg 4 = O, the scan on-times, front LED ready.
    fn end_corrections<C: Channel, D: DataChannel>(
        &mut self,
        ch: &mut C,
        data: &mut D,
        cal: &mut ledcal::Outcome,
        film: [f64; CHANNELS],
    ) -> Result<(), BodyErr<C, D>> {
        if self.started {
            data.stop().map_err(BodyError::Data)?;
            self.started = false;
        }
        let model = self.model;
        self.w(ch, &self.entry.acquire(model, false))
            .map_err(BodyError::Cmd)?;
        for r in reset_fifos(model) {
            self.w(ch, r).map_err(BodyError::Cmd)?;
        }
        self.w(ch, &window_request(model, &self.entry))
            .map_err(BodyError::Cmd)?;
        self.lamp(ch, cal, film).map_err(BodyError::Cmd)?;
        self.w(ch, &led_request(model, LED_READY))
            .map_err(BodyError::Cmd)
    }

    /// `bDrvLampOn` with the film duties at the entry's period (80 01 only if the LEDs are
    /// off; the settle wait follows TLB's rule); for positive film then `bDrvLampOn` again
    /// with the open-gate duties (1002e40a: same currents, so one more 0x82 only).
    fn lamp<C: Channel>(
        &mut self,
        ch: &mut C,
        cal: &mut ledcal::Outcome,
        film: [f64; CHANNELS],
    ) -> Result<(), ProbeError<C::Error>> {
        let exact = self.entry.exact_period(self.model);
        let cur = cal.currents;
        // With IR (run 6, 63.686 s): both lanes on (80 03 after the IR-lag pass), the IR lane
        // at its film duty `DutyCycle_Ir`.
        let ir = cal.ir_lane(|i| i.film.unwrap_or(i.open_gate));
        ledcal::lamp_on_lanes(ch, self.model, exact, &mut cal.lamp, true, cur, film, ir, self.report)?;
        if cal.film_type.open_gate_at_scan() {
            let og = cal.open_gate;
            ledcal::lamp_on(ch, self.model, exact, &mut cal.lamp, cur, og, self.report)?;
        }
        Ok(())
    }

    /// The scan proper (capture-scan.md §3): forced poll pass, ResetFifos, LampOn with the scan
    /// on-times (+ settle), motor speed, motor run, LED scan, transfers queued, acquire on, data.
    #[allow(clippy::too_many_arguments)]
    fn scan<C: Channel + Send, D: DataChannel>(
        &mut self,
        ch: &mut C,
        data: &mut D,
        cal: &mut ledcal::Outcome,
        film: [f64; CHANNELS],
        speed: u16,
        tables: &Tables,
        det: &mut Detector,
        st: &mut Status,
    ) -> Result<End, BodyErr<C, D>> {
        let model = self.model;
        self.forced_pass(ch).map_err(BodyError::Cmd)?;
        for r in reset_fifos(model) {
            self.w(ch, r).map_err(BodyError::Cmd)?;
        }
        self.lamp(ch, cal, film).map_err(BodyError::Cmd)?;
        self.scanning = true;
        self.w(ch, &motor_speed_request(model, speed))
            .map_err(BodyError::Cmd)?;
        self.w(ch, &motor_run_request(model)).map_err(BodyError::Cmd)?;
        self.w(ch, &led_request(model, LED_SCAN))
            .map_err(BodyError::Cmd)?;
        data.start(TRANSFER_BYTES, QUEUE_DEPTH)
            .map_err(BodyError::Data)?;
        self.started = true;
        self.w(ch, &self.entry.acquire(model, true))
            .map_err(BodyError::Cmd)?;
        // Run 5, 348.25 s: the second DX start comes right after acquire on.
        if let Some(w) = cal.dx_word {
            self.w(ch, &dx_start_request(model, w))
                .map_err(BodyError::Cmd)?;
            self.dx_on = true;
        }
        self.read(ch, data, tables, det, st)
    }

    /// Cut strips ([`Limits::strips`]): strip after strip, each bracketed as TLB brackets one
    /// `ScanPictures` call: [`Run::scan`] (forced pass, ResetFifos, LampOn, motor, acquire, DX
    /// start, read), and after a film end the DX drain and the strip's own stop path (acquire
    /// off, LEDs off confirmed, ResetFifos, motor stop, front LED ready). The corrections are
    /// kept. A read that stores nothing (Done, the wait bound, a stop while the gate is empty)
    /// ends the roll. Returns the roll's end and whether the last read stored lines that are not
    /// yet in `out` (an abnormal end: the caller's drain and stop path follow, then it adds it).
    #[allow(clippy::too_many_arguments)]
    fn strips<C: Channel + Send, D: DataChannel>(
        &mut self,
        ch: &mut C,
        data: &mut D,
        cal: &mut ledcal::Outcome,
        film: [f64; CHANNELS],
        speed: u16,
        tables: &Tables,
        cut: Strips,
        det: &mut Detector,
        st: &mut Status,
        out: &mut Vec<StripOutcome>,
        errs: &mut Vec<String>,
        main: &mut Result<(), BodyErr<C, D>>,
    ) -> (End, bool) {
        let max = cut.max.max(1);
        for index in 1..=max {
            (self.progress)(Progress::StripStart { index });
            *det = Detector::for_film(cal.film_type);
            *st = new_status();
            self.no_film = if index == 1 { self.limits.no_film } else { Some(cut.wait) };
            let e = match self.scan(ch, data, cal, film, speed, tables, det, st) {
                Ok(e) => e,
                Err(e) => {
                    *main = Err(e);
                    return (End::Fault("command or data channel error".into()), st.stored > 0);
                }
            };
            if st.stored == 0 {
                return (e, false);
            }
            if e != End::FilmEnd {
                return (e, true);
            }
            self.drain_dx(ch);
            let stop_errs = self.stop_path(ch, data, false, true);
            // The stop path zeroed the currents: the next strip's LampOn must send them again.
            cal.lamp.zeroed();
            out.push(self.strip_outcome(e.clone(), st, det));
            (self.progress)(Progress::StripEnd {
                index,
                end: &e,
                status: st,
            });
            if !stop_errs.is_empty() {
                errs.extend(stop_errs);
                return (e, false);
            }
            if (self.done)() {
                return (End::Done, false);
            }
        }
        (End::FilmEnd, false)
    }

    /// The strip just read, its DX replies and sensor capture taken out of the run.
    fn strip_outcome(&mut self, end: End, st: &Status, det: &Detector) -> StripOutcome {
        StripOutcome {
            end,
            status: st.clone(),
            dx_started: self.dx_on,
            dx_replies: std::mem::take(&mut self.dx),
            dx_raw: self.dx_raw.take(),
            thresholds: (det.white, det.film),
        }
    }

    /// The forced pass's 0x90 read at the end of the transport, drained (at most
    /// [`DX_DRAIN_MAX`] reads, until a reply holds no record). Failures are not fatal here: the
    /// stop path follows and reports a dead channel itself.
    fn drain_dx<C: Channel>(&mut self, ch: &mut C) {
        if !self.dx_on {
            return;
        }
        for _ in 0..DX_DRAIN_MAX {
            match step(ch, &DX_READ[self.model.index()], self.report) {
                Ok(r) => {
                    let (_, d) = data_of(r);
                    let more = dx_has_record(&d);
                    (self.progress)(Progress::Dx(&d));
                    self.dx.push(d);
                    if !more {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    }

    /// The scan-line reader ([`Run::read_loop`]); with [`Limits::dx_raw`] the DX sensor sampler
    /// runs beside it on a scoped thread, sharing EP1 per transaction ([`dxraw`]). The sampler
    /// has ended (joined) when this returns, on every path, so the DX drain and the stop path
    /// that follow have the channel to themselves.
    fn read<C: Channel + Send, D: DataChannel>(
        &mut self,
        ch: &mut C,
        data: &mut D,
        tables: &Tables,
        det: &mut Detector,
        st: &mut Status,
    ) -> Result<End, BodyErr<C, D>> {
        let t0 = Instant::now();
        if !self.limits.dx_raw {
            return self.read_loop(ch, data, tables, det, st, t0, None);
        }
        let gate = Gate::default();
        let m = Mutex::new(ch);
        let (l, limit) = (self.model.pic_l(), self.limits.max_seconds);
        let (r, cap) = std::thread::scope(|s| {
            let h = s.spawn(|| dxraw::sample(&m, &gate, l, t0, limit));
            // Sets `done` (and clears `busy`) when dropped, also if the read loop panics: the
            // scope then joins the sampler at once instead of after its own bound.
            let finish = dxraw::Finish(&gate);
            let r = self.read_loop(&mut Shared::new(&m), data, tables, det, st, t0, Some(&gate));
            drop(finish);
            // Joined here (bounded: the sampler checks `done` before every read, and a read
            // in flight ends within the channel's transfer timeout); a panic ends sampling only.
            let cap = h.join().unwrap_or_else(|_| dxraw::Capture {
                ended: Some("sampler thread panicked".into()),
                ..Default::default()
            });
            (r, cap)
        });
        self.dx_raw = Some(cap);
        r
    }

    /// The scan-line reader: every line must start with its marker; film start/end from the
    /// corrected G mean; lines from film start to film end go to the sink. With `gate` (the
    /// DX sampler is running) the line counts are published per transfer and each poll tick
    /// raises `gate.busy` while it uses the channel.
    #[allow(clippy::too_many_arguments)]
    fn read_loop<C: Channel, D: DataChannel>(
        &mut self,
        ch: &mut C,
        data: &mut D,
        tables: &Tables,
        det: &mut Detector,
        st: &mut Status,
        t0: Instant,
        gate: Option<&Gate>,
    ) -> Result<End, BodyErr<C, D>> {
        // P × 3 samples per line: 6000 at Base 16, 4500 at Base 8.
        // With IR (Base 4, run 6): P × 4, the IR plane after the interleaved R, G, B samples.
        let line_samples = self.entry.p as usize * self.entry.planes();
        let line_bytes = 2 * line_samples;
        // The film-length bound counts stored (film) lines; the empty gate while waiting for the
        // film is allowed as much again (seen on hardware: ~52 000 gate lines before a hand-fed
        // roll), so the transfer bound covers both.
        let max_transfers =
            ((2 * self.limits.max_lines + 2) * line_bytes).div_ceil(TRANSFER_BYTES) + QUEUE_DEPTH + 16;
        let mut buf: Vec<u8> = Vec::with_capacity(TRANSFER_BYTES + line_bytes);
        let mut synced = false;
        let mut line = vec![0u16; line_samples];
        let mut n_tick = 0u64;
        let mut led_scanning = false;
        while st.transfers < max_transfers {
            st.elapsed = t0.elapsed();
            if (self.stop)() {
                return Ok(End::UserStop);
            }
            if gate.is_some_and(Gate::failed) {
                return Ok(End::Fault(
                    "a DX sensor read (0x93, --dx-raw) failed on the command channel".into(),
                ));
            }
            if st.elapsed >= self.limits.max_seconds {
                return Ok(End::TimeLimit);
            }
            if det.state == Film::Gate && self.no_film.is_some_and(|t| st.elapsed >= t) {
                return Ok(End::NoFilm);
            }
            // Cut strips: Done ends the roll only while no strip is in the gate; during a strip
            // it takes effect after that strip's film end.
            if det.state == Film::Gate && self.limits.strips.is_some() && (self.done)() {
                return Ok(End::Done);
            }
            let got = data.next(DATA_TIMEOUT).map_err(BodyError::Data)?;
            let poll = match got {
                Some(b) => {
                    st.transfers += 1;
                    buf.extend_from_slice(&b);
                    st.transfers % POLL_EVERY == 0
                }
                None => {
                    st.timeouts += 1;
                    if st.timeouts >= MAX_TIMEOUTS {
                        return Ok(End::DataTimeout);
                    }
                    true
                }
            };
            if !synced {
                // The stream starts one sample before the first marker (run 5).
                let n = (buf.len() / 2).min(line_samples);
                match (0..n).find(|&i| buf[2 * i] & 1 != 0) {
                    Some(i) => {
                        buf.drain(..2 * i);
                        synced = true;
                    }
                    None if n == line_samples => {
                        st.markers_ok = false;
                        return Ok(End::MarkerLost { line: 0 });
                    }
                    None => continue,
                }
            }
            let mut pos = 0;
            while buf.len() - pos >= line_bytes {
                let b = &buf[pos..pos + line_bytes];
                if b[0] & 1 == 0 {
                    st.markers_ok = false;
                    return Ok(End::MarkerLost { line: st.lines });
                }
                for (s, x) in line.iter_mut().zip(b.chunks_exact(2)) {
                    *s = u16::from_le_bytes([x[0], x[1]]);
                }
                pos += line_bytes;
                st.film = det.push(tables.mean_g(&line));
                st.lines += 1;
                match st.film {
                    Film::Ended { .. } => return Ok(End::FilmEnd),
                    Film::Film { .. } => {
                        if let Err(e) = (self.sink)(&line) {
                            return Ok(End::Output(e));
                        }
                        st.stored += 1;
                    }
                    Film::Gate => {}
                }
                if st.stored >= self.limits.max_lines {
                    return Ok(End::MaxLines);
                }
            }
            buf.drain(..pos);
            if let Some(g) = gate {
                g.count(st.lines, st.stored);
            }
            if poll {
                n_tick += 1;
                // The sampler (if any) stays off the channel for the whole tick: it waits at
                // most for the one 0x93 read already in flight.
                let busy = |on: bool| {
                    if let Some(g) = gate {
                        g.set_busy(on)
                    }
                };
                busy(true);
                let t = tick(ch, self.model, n_tick, self.report);
                busy(false);
                let t = t.map_err(BodyError::Cmd)?;
                for d in &t.dx {
                    (self.progress)(Progress::Dx(d));
                }
                self.dx.extend(t.dx.iter().cloned());
                (self.on_tick)(&t);
                if let Some(why) = fault(self.model, &t) {
                    return Ok(End::Fault(why));
                }
                if !led_scanning {
                    busy(true);
                    let r = self.w(ch, &led_request(self.model, LED_SCANNING));
                    busy(false);
                    r.map_err(BodyError::Cmd)?;
                    led_scanning = true;
                }
                st.elapsed = t0.elapsed();
                (self.progress)(Progress::Scan(st));
            }
        }
        Ok(End::TransferBound)
    }

    /// The stop path, every step attempted: EP6 cancel, acquire off, LEDs off (confirmed),
    /// ResetFifos, motor stop, front LED (stopped, then error after a marker loss, else ready).
    /// With `lamp_off` false (hot start, [`Limits::keep_warm`]) the LED-off step is left out
    /// and every other step is sent as always.
    fn stop_path<C: Channel, D: DataChannel>(
        &mut self,
        ch: &mut C,
        data: &mut D,
        marker_lost: bool,
        lamp_off: bool,
    ) -> Vec<String> {
        let mut errs = Vec::new();
        if self.started {
            if let Err(e) = data.stop() {
                errs.push(format!("EP 0x86 cancel: {e}"));
            }
            self.started = false;
        }
        let front = self.scanning.then_some(marker_lost);
        // The entry's acquire off: 0x60, or 0x162 with IR (run 6, 91.090 s).
        let off = self.entry.acquire(self.model, false);
        errs.extend(stop_commands(ch, self.model, &off, front, lamp_off, self.report));
        errs
    }
}

/// The command side of the stop path, every step attempted: acquire off (`acquire_off`, the
/// entry's), LEDs off (confirmed by lamp status bit 4), ResetFifos, motor stop, and with
/// `front = Some(marker_lost)` the front LED (stopped, then error after a marker loss, else
/// ready). `lamp_off` false leaves out only the LED-off step (hot start). Returns the failures.
fn stop_commands<C: Channel>(
    ch: &mut C,
    model: Model,
    acquire_off: &Request,
    front: Option<bool>,
    lamp_off: bool,
    report: &mut impl FnMut(&Step),
) -> Vec<String> {
    let mut errs = Vec::new();
    if let Err(e) = write(ch, model, acquire_off, report) {
        errs.push(format!("acquire off: {e}"));
    }
    if lamp_off && let Err(e) = switch_off(ch, model, report) {
        errs.push(format!("LEDS NOT CONFIRMED OFF: {e}"));
    }
    for r in reset_fifos(model) {
        if let Err(e) = write(ch, model, r, report) {
            errs.push(format!("ResetFifos: {e}"));
            break;
        }
    }
    if let Err(e) = write(ch, model, &init::motor_stop(model.pic_m()), report) {
        errs.push(format!("MOTOR STOP FAILED: {e}"));
    }
    if let Some(marker_lost) = front {
        // Stopped, then error after a marker loss (as TLB after LostSync) or back to ready
        // (the idle value TLB sets after init and the corrections) otherwise; without the
        // last write the panel stays on "scan stopped" (hardware 2026-12-06).
        let leds = [
            LED_STOPPED,
            if marker_lost { LED_ERROR } else { LED_READY },
        ];
        for v in leds {
            if let Err(e) = write(ch, model, &led_request(model, v), report) {
                errs.push(format!("front LED: {e}"));
                break;
            }
        }
    }
    errs
}

/// The scan's stop path without the data side, for a clean-up after the session code could not
/// finish (the worker after a panic, with the EP6 pipe already dropped): acquire off, LEDs off
/// confirmed by lamp status bit 4, ResetFifos, motor stop, and if `scanning` (the motor had
/// been started) the front LED stopped then ready. The same packets in the same order as the
/// scan's own stop path (one shared routine); every step attempted even if one fails.
pub fn emergency_stop<C: Channel>(
    ch: &mut C,
    model: Model,
    scanning: bool,
    mut report: impl FnMut(&Step),
) -> Result<(), String> {
    // Acquire off as the idle control 0x60 (the entry is not known here; at Base 4 this also
    // clears the binned and IR bits, a captured value either way).
    let off = CAPTURE[model.index()][ACQUIRE_OFF];
    let errs = stop_commands(ch, model, &off, scanning.then_some(false), true, &mut report);
    if errs.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "STOP PATH FAILED: {}; check that the LEDs are dark and the motor stopped, power-cycle the scanner",
            errs.join("; ")
        ))
    }
}

/// What the corrections must have produced for the scan: converged, film duties set, bright
/// and dark tables of [`PIXELS`] entries, no stop.
pub fn tables_of(cal: &ledcal::Outcome) -> Result<(Tables, [f64; CHANNELS]), String> {
    if let Some(why) = &cal.dark.stopped {
        return Err(format!("corrections stopped: {why}"));
    }
    if let Some(why) = &cal.failed {
        return Err(format!("corrections failed: {why}"));
    }
    let Some(film) = cal.film.filter(|_| cal.converged) else {
        return Err("corrections did not converge (no film duties)".into());
    };
    let tables = Tables {
        dark: cal.dark.dark.clone(),
        bright: cal.bright.clone(),
    };
    let p = cal.dark.entry.p as usize;
    if !tables.usable() || tables.pixels() != p {
        return Err(format!("correction tables missing or not {p} px"));
    }
    Ok((tables, film))
}

/// The scan: stage-2 init, the corrections at `mode`'s resolution entry of `unit` with the
/// film's light config (`ledcal::calibrate`, guide-threshold step included), the end of the
/// corrections, the scan, the stop path, one poll tick and the stage-1 probe. Lines from film
/// start to film end are handed to `sink` (P × 3 raw samples each, marker bit included: 6000
/// at Base 16, 4500 at Base 8). `stop` is checked per pass and per transfer. An unsupported
/// mode (Base 4) is refused before anything is sent.
pub fn run<C, D, R, T, P, S, N, K>(
    ch: &mut C,
    data: &mut D,
    unit: Unit,
    mode: Mode,
    limits: Limits,
    mut h: Hooks<R, T, P, S, N, K>,
) -> Result<Outcome, ScanError<C::Error, D::Error>>
where
    C: Channel + Send,
    D: DataChannel,
    R: FnMut(&Step),
    T: FnMut(&Tick),
    P: FnMut(Progress),
    S: FnMut() -> bool,
    N: FnMut() -> bool,
    K: FnMut(&[u16]) -> Result<(), String>,
{
    let ir = mode.res.with_ir(limits.ir);
    mode.supported_ir(ir).map_err(|e| ScanError::Mode(e.into()))?;
    let entry = unit.entry_at_ir(mode.res, ir).map_err(ScanError::Mode)?;
    let model = init::run(ch, &mut h.report).map_err(ScanError::Init)?;
    if model != Model::Plus {
        return Err(ScanError::Model(model));
    }
    let mut cal = ledcal::Outcome::new(model, entry).with_film(mode.film);
    cal.dx_word = dx_word_ir(mode.res, ir);
    let mut started = false;
    let main = {
        let Hooks { report, on_tick, progress, stop, .. } = &mut h;
        ledcal::calibrate(ch, data, report, on_tick, &mut |p| progress(Progress::Cal(p)), stop, &mut started, &mut cal)
    };
    finish(ch, data, unit, limits, cal, (main, started), &mut h)
}

/// The scan from calibration results already in the scanner (the corrections' AFE offsets,
/// gains and LED currents in place, `cal.lamp` as the LEDs are): end of the corrections, the
/// scan, the stop path, tick and probe. The mode is `cal`'s (its entry's resolution and its
/// film colour). Used for a hot start; the replay and fake-device tests call it directly with
/// given calibration results.
pub fn scan_with<C, D, R, T, P, S, N, K>(
    ch: &mut C,
    data: &mut D,
    unit: Unit,
    limits: Limits,
    cal: ledcal::Outcome,
    mut h: Hooks<R, T, P, S, N, K>,
) -> Result<Outcome, ScanError<C::Error, D::Error>>
where
    C: Channel + Send,
    D: DataChannel,
    R: FnMut(&Step),
    T: FnMut(&Tick),
    P: FnMut(Progress),
    S: FnMut() -> bool,
    N: FnMut() -> bool,
    K: FnMut(&[u16]) -> Result<(), String>,
{
    finish(ch, data, unit, limits, cal, (Ok(()), false), &mut h)
}

/// What a scan reports to and asks of its caller: `report` every packet step, `on_tick` every
/// poll tick, `progress` the calibration phases and scan events, `stop` (checked per pass and per
/// transfer) the user's Stop, `done` the cut-strips "Done" (used only with [`Limits::strips`]:
/// checked while the gate is empty it ends the roll, during a strip it ends the roll after that
/// strip), `sink` every stored line.
pub struct Hooks<R, T, P, S, N, K> {
    pub report: R,
    pub on_tick: T,
    pub progress: P,
    pub stop: S,
    pub done: N,
    pub sink: K,
}

impl<R, T, P, S, N, K> Hooks<R, T, P, S, N, K>
where
    R: FnMut(&Step),
    T: FnMut(&Tick),
    P: FnMut(Progress),
    S: FnMut() -> bool,
    N: FnMut() -> bool,
    K: FnMut(&[u16]) -> Result<(), String>,
{
    /// The hooks in the order of the fields (the bounds give the closures their argument types).
    pub fn new(report: R, on_tick: T, progress: P, stop: S, done: N, sink: K) -> Self {
        Hooks { report, on_tick, progress, stop, done, sink }
    }
}

/// [`Hooks`] that only take the lines.
#[cfg(test)]
pub type LinesOnly<K> = Hooks<fn(&Step), fn(&Tick), fn(Progress), fn() -> bool, fn() -> bool, K>;

/// Hooks that only take the lines (no reports, never stop, no "Done"): the replay and
/// fake-device tests.
#[cfg(test)]
pub fn lines_only<K: FnMut(&[u16]) -> Result<(), String>>(sink: K) -> LinesOnly<K> {
    Hooks { report: |_| {}, on_tick: |_| {}, progress: |_| {}, stop: || false, done: || false, sink }
}

fn new_status() -> Status {
    Status {
        lines: 0,
        stored: 0,
        film: Film::Gate,
        transfers: 0,
        timeouts: 0,
        elapsed: Duration::ZERO,
        markers_ok: true,
    }
}

/// The common tail of [`run`] and [`scan_with`]: `(main, started)` is the corrections' result
/// and whether EP6 transfers were queued.
fn finish<C, D, R, T, P, S, N, K>(
    ch: &mut C,
    data: &mut D,
    unit: Unit,
    limits: Limits,
    mut cal: ledcal::Outcome,
    (main, started): (Result<(), BodyErr<C, D>>, bool),
    h: &mut Hooks<R, T, P, S, N, K>,
) -> Result<Outcome, ScanError<C::Error, D::Error>>
where
    C: Channel + Send,
    D: DataChannel,
    R: FnMut(&Step),
    T: FnMut(&Tick),
    P: FnMut(Progress),
    S: FnMut() -> bool,
    N: FnMut() -> bool,
    K: FnMut(&[u16]) -> Result<(), String>,
{
    let Hooks { report, on_tick, progress, stop, done, sink } = h;
    let model = cal.model();
    let entry = cal.dark.entry;
    let mode = Mode {
        res: entry.res,
        film: cal.film_type,
    };
    let speed = unit.speed_at_ir(entry.res, entry.ir);
    let mut run = Run {
        model,
        entry,
        report,
        on_tick,
        progress,
        stop,
        sink,
        limits,
        started,
        scanning: false,
        dx_on: cal.dx_started,
        dx: Vec::new(),
        dx_raw: None,
        done,
        no_film: limits.no_film,
    };
    let mut st = new_status();
    let mut det = Detector::for_film(mode.film);
    let mut strips: Vec<StripOutcome> = Vec::new();
    // Failures of a cut strip's own stop path (the roll then ends at once).
    let mut strip_errs: Vec<String> = Vec::new();
    // The last cut strip ended abnormally with lines stored: it is added after the stop path.
    let mut pending = false;
    let mut on_times = None;
    let mut og_on = None;
    let mut tables = Tables {
        dark: Default::default(),
        bright: Default::default(),
    };
    let mut main = main;
    let mut end = End::Calibration("not reached".into());
    if main.is_ok() {
        match tables_of(&cal) {
            Err(why) => end = End::Calibration(why),
            Ok((t, film)) => {
                tables = t;
                let on = scan_on_times(model, &entry, film);
                on_times = Some(on);
                og_on = mode
                    .film
                    .open_gate_at_scan()
                    .then(|| scan_on_times(model, &entry, cal.open_gate));
                (run.progress)(Progress::Start {
                    on_times: on,
                    open_gate: og_on,
                    speed,
                    tables: &tables,
                });
                main = run.end_corrections(ch, data, &mut cal, film);
                if main.is_ok() {
                    match limits.strips {
                        None => match run.scan(ch, data, &mut cal, film, speed, &tables, &mut det, &mut st) {
                            Ok(e) => end = e,
                            Err(e) => main = Err(e),
                        },
                        Some(cut) => {
                            (end, pending) = run.strips(
                                ch, data, &mut cal, film, speed, &tables, cut, &mut det, &mut st, &mut strips,
                                &mut strip_errs, &mut main,
                            );
                        }
                    }
                }
            }
        }
    }
    if !strip_errs.is_empty() {
        // A strip's stop path failed: the final stop path below is attempted again and both
        // are reported.
        let errs = run.stop_path(ch, data, false, true);
        cal.lamp.off();
        strip_errs.extend(errs);
        return Err(ScanError::Stop {
            main: String::new(),
            err: strip_errs.join("; "),
        });
    }
    let marker_lost = matches!(end, End::MarkerLost { .. });
    // The DX drain only after a clean data flow: after a fault or a channel error the LEDs go
    // off first.
    if main.is_ok() && !matches!(end, End::Fault(_)) {
        run.drain_dx(ch);
    }
    // Hot start: after a clean end the LEDs stay lit (TLB's state between its corrections and
    // the motor start); everything else of the stop path runs as always.
    let keep = limits.keep_warm && main.is_ok() && on_times.is_some() && end.keeps_warm();
    let mut errs = run.stop_path(ch, data, marker_lost, !keep);
    let mut warm = keep && errs.is_empty();
    if keep && !errs.is_empty() {
        // A step failed: no warm hold, the LEDs go off as on every other path.
        if let Err(e) = switch_off(ch, model, run.report) {
            errs.push(format!("LEDS NOT CONFIRMED OFF: {e}"));
        }
    }
    if !warm {
        cal.lamp.off();
    }
    if pending {
        let s = run.strip_outcome(end.clone(), &st, &det);
        (run.progress)(Progress::StripEnd {
            index: strips.len() + 1,
            end: &s.end,
            status: &s.status,
        });
        strips.push(s);
    }
    let main_text = super::capture::after(&main);
    if !errs.is_empty() {
        return Err(ScanError::Stop {
            main: main_text,
            err: errs.join("; "),
        });
    }
    match main {
        Err(BodyError::Cmd(e)) => return Err(ScanError::Command(e)),
        Err(BodyError::Data(e)) => return Err(ScanError::Data(e)),
        Ok(()) => {}
    }
    let t = match tick(ch, model, 0, run.report) {
        Ok(t) => t,
        Err(e) => {
            if warm {
                let _ = switch_off(ch, model, run.report);
            }
            return Err(ScanError::Probe(e));
        }
    };
    (run.on_tick)(&t);
    if warm && let Some(why) = fault(model, &t) {
        // No warm hold on a fault: LEDs off, confirmed.
        warm = false;
        cal.lamp.off();
        if let Err(e) = switch_off(ch, model, run.report) {
            return Err(ScanError::Stop {
                main: format!(" (after: {why})"),
                err: format!("LEDS NOT CONFIRMED OFF: {e}"),
            });
        }
    }
    if let Err(e) = run_with(ch, run.report) {
        if warm {
            let _ = switch_off(ch, model, run.report);
        }
        return Err(ScanError::Probe(e));
    }
    Ok(Outcome {
        model,
        unit,
        mode,
        cal,
        on_times,
        open_gate_on_times: og_on,
        speed,
        end,
        status: st,
        dx_started: run.dx_on,
        dx_replies: std::mem::take(&mut run.dx),
        dx_raw: run.dx_raw.take(),
        thresholds: (det.white, det.film),
        tables,
        strips,
        warm,
    })
}

/// Quick-look picture of a strip: per sample TLB's 14-bit correction ([`correct14`]), channel
/// registration (G from line j + stagger, B from j + 2 × stagger), `bin × bin` averaging of
/// the corrected values, then the film colour's [`colour::Render`]: for colour negative TLB's
/// colour path ([`colour::Kodak`]: density LUT and the unit's NegMatrix, 12-bit) and our display step
/// ([`Display`]: film base removed per channel, one common span); B&W the same then grey;
/// positive linear transmission (TLB's positive path is not decoded). Gamma 1 / [`GAMMA`], 8
/// bits. Film travel runs along the image width. Test-only: the replay tests develop the
/// captured scans with it.
#[cfg(test)]
pub struct Developer {
    tables: Tables,
    matrix: NegMatrix,
    path: colour::Path,
    stagger: usize,
    pixels: usize,
    bin: usize,
    /// The last 2 × stagger + 1 corrected lines.
    ring: Vec<Vec<u16>>,
    pushed: usize,
    /// Registered lines waiting for their bin.
    acc: Vec<u32>,
    acc_n: usize,
    /// Binned columns: per output column (film position), `height × 3` values.
    cols: Vec<u16>,
}

/// Display gamma of [`Developer`].
pub const GAMMA: f64 = 1.6;

/// An 8-bit RGB image, rows top to bottom.
#[cfg(test)]
pub struct Image {
    pub width: usize,
    pub height: usize,
    pub rgb: Vec<u8>,
    /// The display step's film base and span (none for positive film).
    pub display: Option<Display>,
}

#[cfg(test)]
impl Developer {
    /// For `film` with the corrections' `tables` (P = their length) and the stagger of the
    /// scan's resolution.
    pub fn new(tables: Tables, matrix: NegMatrix, film: FilmType, stagger: usize, bin: usize) -> Developer {
        let bin = bin.clamp(1, 16);
        let pixels = tables.pixels();
        Developer {
            tables,
            matrix,
            path: colour::Path::of(film),
            stagger,
            pixels,
            bin,
            ring: Vec::new(),
            pushed: 0,
            acc: vec![0; pixels / bin * CHANNELS],
            acc_n: 0,
            cols: Vec::new(),
        }
    }

    pub fn height(&self) -> usize {
        self.pixels / self.bin
    }

    /// One strip line of P × 3 raw samples.
    pub fn push(&mut self, raw: &[u16]) {
        let t = &self.tables;
        let line: Vec<u16> = (0..self.pixels * CHANNELS)
            .map(|i| correct14(raw[i] & !1, t.dark[i % 3][i / 3], t.bright[i % 3][i / 3]))
            .collect();
        let span = 2 * self.stagger + 1;
        if self.ring.len() == span {
            self.ring.remove(0);
        }
        self.ring.push(line);
        self.pushed += 1;
        if self.ring.len() < span {
            return;
        }
        // Registered line j = pushed − span: R from ring[0], G from ring[s], B from ring[2s].
        let h = self.height();
        for y in 0..h {
            for c in 0..CHANNELS {
                let src = &self.ring[c * self.stagger];
                let s: u32 = (0..self.bin)
                    .map(|k| src[(y * self.bin + k) * 3 + c] as u32)
                    .sum();
                self.acc[y * 3 + c] += s;
            }
        }
        self.acc_n += 1;
        if self.acc_n == self.bin {
            let d = (self.bin * self.bin) as u32;
            self.cols.extend(self.acc.iter().map(|v| (v / d) as u16));
            self.acc.iter_mut().for_each(|v| *v = 0);
            self.acc_n = 0;
        }
    }

    pub fn finish(self) -> Image {
        let h = self.height();
        let width = self.cols.len() / (h * 3).max(1);
        let px: Vec<[u16; 3]> = self
            .cols
            .chunks_exact(3)
            .map(|p| [p[0], p[1], p[2]])
            .collect();
        let render = colour::Render::fit(self.path, self.matrix, &px);
        let lut8 = display_lut8();
        let mut rgb = vec![0u8; width * h * 3];
        for x in 0..width {
            for y in 0..h {
                let v = render.x(px[x * h + y]);
                for c in 0..CHANNELS {
                    rgb[(y * width + x) * 3 + c] = lut8[(v[c] * 4095.0).round() as usize];
                }
            }
        }
        Image {
            width,
            height: h,
            rgb,
            display: render.display,
        }
    }
}

/// 8-bit display value of a display value 0..=1 in 4096 steps: gamma 1 / [`GAMMA`].
pub fn display_lut8() -> Vec<u8> {
    (0..4096)
        .map(|i| ((i as f64 / 4095.0).powf(1.0 / GAMMA) * 255.0).round() as u8)
        .collect()
}

/// The IR film duty the dry run shows (run 6's final open-gate IR on-time 241 of period 300;
/// at run time the corrections set it).
pub const EXAMPLE_IR_DUTY: f64 = 241.0 / 300.0;

/// One line of the planned sequence (for the dry run).
#[derive(Debug, Clone)]
pub enum Planned {
    Init(Model),
    Guide,
    Write(Request),
    Ready,
    StartData(usize),
    /// A described loop or read (not a single packet).
    Note(String),
    ForcedPass(Model),
    StopData,
    OffCheck(&'static Request),
    Tick,
    Probe(Model),
}

/// The sequence for the F-135 Plus with `unit`'s values in `mode` (the lamp packets of the
/// scan show the on-times for the film duties of the given open-gate duties; positive film adds
/// the open-gate 0x82). `Err` for an unsupported mode (nothing would be sent).
pub fn plan(unit: &Unit, mode: Mode, open_gate: [f64; CHANNELS]) -> Result<Vec<Planned>, String> {
    plan_ir(unit, mode, mode.res.ir(), open_gate)
}

/// [`plan`] with the IR request (`--ir`; Base 4 always IR).
pub fn plan_ir(
    unit: &Unit,
    mode: Mode,
    ir: bool,
    open_gate: [f64; CHANNELS],
) -> Result<Vec<Planned>, String> {
    let model = Model::Plus;
    let ir = mode.res.with_ir(ir);
    mode.supported_ir(ir)?;
    let entry = unit.entry_at_ir(mode.res, ir)?;
    let film = film_duties(open_gate, mode.film);
    let cap = &CAPTURE[model.index()];
    // With IR: the IR on-time of the example IR film duty (run 6's final open-gate IR on-time
    // 241 / 300; the real one comes from the corrections).
    let ir_on = entry
        .ir
        .then(|| ledcal::on_time_at(entry.exact_period(model), EXAMPLE_IR_DUTY));
    let lamp = |v: &mut Vec<Planned>| {
        let p = entry.period(model);
        v.push(Planned::Write(ledcal::timings_request_ir(
            model,
            p,
            scan_on_times(model, &entry, film),
            ir_on.unwrap_or(0),
        )));
        if mode.film.open_gate_at_scan() {
            v.push(Planned::Write(ledcal::timings_request_at(
                model,
                p,
                scan_on_times(model, &entry, open_gate),
            )));
        }
    };
    let rf = || reset_fifos(model).iter().map(|r| Planned::Write(*r));
    let mut v = vec![Planned::Init(model), Planned::Guide];
    v.extend(super::lamp::SETUP[model.index()].iter().map(|r| Planned::Write(*r)));
    let dx = dx_word_ir(mode.res, ir);
    match dx {
        Some(w) => v.push(Planned::Write(dx_start_request(model, w))),
        None => v.push(Planned::Note(format!(
            "no DX start: no captured 0x91 word at {}; DX codes are not read",
            entry.name
        ))),
    }
    v.push(Planned::Ready);
    v.extend(entry.window(model).into_iter().map(Planned::Write));
    v.extend(rf());
    v.push(Planned::StartData(super::capture::QUEUE_DEPTH));
    v.push(Planned::Write(entry.acquire(model, true)));
    if entry.ir {
        v.push(Planned::Write(entry.acquire_ir_off(model)));
    }
    v.extend(cap[super::capture::GAINS].iter().map(|r| Planned::Write(*r)));
    if entry.ir {
        let (max, max_ir) = ledcal::max_currents_ir(model);
        v.push(Planned::Note(format!(
            "IR lane (run 6): dark-offset search with the IR mode off (lines of {} px x 3), then FPGA reg 0 = {:#06x} (IR on) before the fixed-pattern dark (lines x 4: R, G, B interleaved, then the IR plane); LEDs 0x80 = 3, 0x81/0x82 with the IR field, ceilings R {} G {} B {} IR {}; IR target {} (accept {:#x}..={:#x}); after the bright pass the IR-lag pass: 0x80 = 2 (visible off), 0x82 with the scan on-times, 128 lines",
            entry.pixels(),
            entry.acquire(model, true).packet.bytes()[6] as u16
                | (entry.acquire(model, true).packet.bytes()[7] as u16) << 8,
            max[0],
            max[1],
            max[2],
            max_ir,
            ledcal::IR_TARGET,
            ledcal::IR_ACCEPT.start(),
            ledcal::IR_ACCEPT.end()
        )));
    }
    let d = mode.film.density();
    v.push(Planned::Note(format!(
        "corrections as `led-cal`, at {} with the {} light config (D {:?}, duty caps {:.4?}): dark-offset search over the first {} pixels, 2 fixed-pattern dark passes, LED current search, duty rounds, bright pass; lines of {} px ({} bytes), scan pixels {}..{}, 0x82 period {} (exact {:.4})",
        entry.name,
        mode.film.light_config(),
        d,
        ledcal::caps_for(d),
        entry.black_pixels(),
        entry.pixels(),
        entry.line_bytes(),
        entry.image_first(),
        entry.pixels(),
        entry.period(model),
        entry.exact_period(model)
    )));
    v.push(Planned::StopData);
    v.push(Planned::Write(entry.acquire(model, false)));
    v.extend(rf());
    v.push(Planned::Write(window_request(model, &entry)));
    if entry.ir {
        v.push(Planned::Write(ledcal::enable_request(model, 3)));
    }
    lamp(&mut v);
    v.push(Planned::Write(led_request(model, LED_READY)));
    v.push(Planned::ForcedPass(model));
    v.extend(rf());
    v.push(Planned::Note(format!(
        "if the LEDs are off: PicL 0x80 = 1 (and 0x81 currents); then 0x82 as above{}; settle per bDrvLampOn (≈ 5 s after switching on)",
        if mode.film.open_gate_at_scan() {
            " (film duties, then open-gate duties: positive film, TLB bBeforeScan 1002e40a)"
        } else {
            ""
        }
    )));
    lamp(&mut v);
    v.push(Planned::Write(motor_speed_request(model, unit.speed_at_ir(mode.res, ir))));
    v.push(Planned::Write(motor_run_request(model)));
    v.push(Planned::Write(led_request(model, LED_SCAN)));
    v.push(Planned::StartData(QUEUE_DEPTH));
    v.push(Planned::Write(entry.acquire(model, true)));
    if let Some(w) = dx {
        v.push(Planned::Write(dx_start_request(model, w)));
        v.push(Planned::Note(format!(
            "DX: a PicL 0x90 read on every poll tick that shows flags 0xA4, drained up to {DX_DRAIN_MAX} reads until no record is left, once more at the end of the transport; raw replies to scan.toml [dx]; 0x92 is never sent"
        )));
    }
    let (white, film_t) = mode.film.thresholds();
    v.push(Planned::Note(format!(
        "read loop: {} samples per line ({} px x R, G, B{}), marker (bit 0) checked on every line (miss: stop, report the line); a poll tick every {POLL_EVERY} transfers (first one followed by FPGA reg 9 = {LED_SCANNING:#06x}); film start/end from the corrected G mean, DetectWhite_G {white} / DetectFilm_G {film_t} ({} light config); stagger G +{} / B +{} lines; at most {} lines",
        entry.p as usize * entry.planes(),
        entry.p,
        if entry.ir { ", then the IR plane" } else { "" },
        mode.film.light_config(),
        entry.stagger(),
        2 * entry.stagger(),
        mode.res.max_lines()
    )));
    v.push(Planned::Write(led_request(model, LED_SCANNING)));
    v.push(Planned::StopData);
    v.push(Planned::Write(entry.acquire(model, false)));
    v.extend(
        super::lamp::LAMP_OFF[model.index()]
            .iter()
            .map(|r| Planned::Write(*r)),
    );
    v.push(Planned::OffCheck(&PIC_READS[model.index()][4]));
    v.extend(rf());
    v.push(Planned::Write(init::motor_stop(model.pic_m())));
    v.push(Planned::Write(led_request(model, LED_STOPPED)));
    v.push(Planned::Note(format!(
        "after a marker loss only: FPGA reg 9 = {LED_ERROR:#06x} (front LED error, as TLB after LostSync)"
    )));
    v.push(Planned::Tick);
    v.push(Planned::Probe(model));
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::hex;

    fn writes(v: &[Planned]) -> Vec<String> {
        v.iter()
            .filter_map(|p| match p {
                Planned::Write(r) => Some(hex(r.packet.bytes())),
                _ => None,
            })
            .collect()
    }

    /// Base 8, colour negative, this unit (Offset 82, Speed 11203, Adjust 1000): TLB's values
    /// (capture-scan.md §11.1): calibration window reg 6 0xAFD, reg 4 6, reg 5 0x822, four-line
    /// mode on (run 4); scan window reg 4 = 0x52; on-times at period 675; motor `A5 C3 2B`;
    /// 4500-sample lines. Base 4 is refused.
    /// 0x91 per resolution: only captured words; Base 8 has none, so no DX start is planned
    /// there; at Base 16 it is planned twice; 0x92 is refused by the allow-list.
    #[test]
    fn dx_start_words() {
        assert_eq!(
            hex(dx_start_request(Model::Plus, 0x003C).packet.bytes()),
            "02 06 40 03 91 3C 00 01"
        );
        assert_eq!(
            hex(dx_start_request(Model::Plus, 0x00C5).packet.bytes()),
            "02 06 40 03 91 C5 00 01"
        );
        // DX at every resolution (2026-12-09): Base 8's word from TLB's formula.
        assert_eq!(dx_word(Resolution::Base8), Some(0x0075));
        assert_eq!(dx_word(Resolution::Base16), Some(0x003C));
        assert!(std::panic::catch_unwind(|| dx_start_request(Model::Plus, 0x0076)).is_err());
        assert!(!safe(&Packet::command(0x40, 0x92)));
        let og = ledcal::caps().map(|c| c * 0.9);
        let count = |res| {
            let mode = Mode { res, film: FilmType::Negative };
            writes(&plan(&EXAMPLE_UNIT, mode, og).unwrap())
                .iter()
                .filter(|h| h.starts_with("02 06 40 03 91"))
                .count()
        };
        assert_eq!((count(Resolution::Base16), count(Resolution::Base8)), (2, 2));
    }

    #[test]
    fn base8_plan_values() {
        let unit = EXAMPLE_UNIT;
        let mode = Mode {
            res: Resolution::Base8,
            film: FilmType::Negative,
        };
        let og = ledcal::caps().map(|c| c * 0.9);
        let v = plan(&unit, mode, og).unwrap();
        let w = writes(&v);
        let at = |h: &str| w.iter().position(|x| x == h).unwrap_or_else(|| panic!("{h} not planned"));
        let cal = [
            "02 06 44 03 82 06 FD 0A",
            "02 06 44 03 82 04 06 00",
            "02 06 44 03 82 05 22 08",
            "02 04 40 01 89 01",
        ];
        let c: Vec<usize> = cal.iter().map(|h| at(h)).collect();
        assert!(c.windows(2).all(|p| p[1] == p[0] + 1), "{c:?}");
        // Scan window, then the film on-times at period 675 (0x2A3); motor speed 0x2BC3.
        let win = at("02 06 44 03 82 04 52 00");
        assert!(w[win + 1].starts_with("02 0F 40 0C 82") && w[win + 1].ends_with("A3 02"));
        assert!(at("02 05 44 02 A5 C3 2B") < at("04 03 44 00 A0"));
        assert_eq!(unit.speed_at(Resolution::Base8), 0x2BC3);
        assert!(v.iter().any(|p| matches!(p, Planned::Note(s) if s.starts_with("read loop: 4500 samples"))));
        // No 0x82 with another period, no reg 0 other than the acquire words.
        assert!(w.iter().filter(|h| h.starts_with("02 0F 40 0C 82")).all(|h| h.ends_with("A3 02") || h.ends_with("00 00 00 00 00 00 00 00 00 00 D6 03")));
        assert!(w.iter().filter(|h| h.starts_with("02 06 44 03 82 00")).all(|h| h.ends_with("60 00") || h.ends_with("61 00")));
        // Base 4 (+ IR) is planned for colour negative only (run 6).
        let b4 = Mode {
            res: Resolution::Base4,
            film: FilmType::Positive,
        };
        assert!(plan(&unit, b4, og).unwrap_err().contains("colour negative"));
        let b4 = Mode {
            res: Resolution::Base4,
            film: FilmType::Negative,
        };
        let w: Vec<String> = plan(&unit, b4, og)
            .unwrap()
            .iter()
            .filter_map(|p| match p {
                Planned::Write(r) => Some(hex(r.packet.bytes())),
                _ => None,
            })
            .collect();
        for h in ["02 06 44 03 82 06 E2 04", "02 05 44 02 A5 19 4B", "02 06 40 03 91 C5 00 01", "02 04 40 01 80 03"] {
            assert!(w.iter().any(|x| x == h), "{h}");
        }
    }

    /// Base 16 + IR (2026-12-09) on a fake device: the end of the corrections and the scan with
    /// the IR entry's values (reg 0 0x160 / 0x161, period 599 with an IR on-time, `A5 83 12`
    /// = MotorSpeed_Ir 4739, DX word 0x31), 8000-sample lines handed on whole, film found on
    /// the R, G, B part, the stop path with acquire off 0x160.
    #[test]
    fn base16_ir_scan_on_a_fake_device() {
        use crate::session::replay::{Stream, scanner, writes};
        let unit = EXAMPLE_UNIT;
        let entry = unit.entry_at_ir(Resolution::Base16, true).unwrap();
        assert_eq!((entry.integration(Model::Plus), entry.period(Model::Plus), entry.planes()), (0x9C2, 599, 4));
        let p = entry.exact_period(Model::Plus);
        let mut cal = ledcal::Outcome::new(Model::Plus, entry);
        cal.converged = true;
        cal.currents = [4, 15, 9];
        let film = [0.8, 0.9, 0.85];
        cal.film = Some(film);
        cal.open_gate = film;
        cal.dark.dark = std::array::from_fn(|_| vec![300; 2000]);
        cal.bright = std::array::from_fn(|_| vec![0x10000; 2000]);
        let ir = cal.ir.as_mut().expect("IR entry");
        ir.current = 4;
        ir.film = Some(0.8);
        // As the IR-lag pass leaves the LEDs: visible off, IR on.
        cal.lamp = ledcal::Lamp {
            enabled: false,
            currents: cal.currents,
            duties: film,
            on_times: film.map(|d| ledcal::on_time_at(p, d)),
            ir: ledcal::IrLamp { enabled: true, current: 4, duty: 0.8, on_time: ledcal::on_time_at(p, 0.8) },
        };
        cal.dx_word = dx_word_ir(Resolution::Base16, true);
        // 20 gate lines, 50 film lines, 20 gate lines of 8000 samples, marker on sample 0.
        let line = |g: u16| -> Vec<u8> {
            let mut l = vec![g; 8000];
            l[0] |= 1;
            l[6000..].fill(30000);
            crate::bytes::u16s_to_le(&l)
        };
        let mut bytes = Vec::new();
        for (n, g) in [(20, 65000u16), (50, 30000), (20, 65000)] {
            for _ in 0..n {
                bytes.extend(line(g));
            }
        }
        let mut s = scanner();
        let mut d = Stream { bytes, pos: 0 };
        let mut kept = 0;
        let out = scan_with(&mut s, &mut d, unit, Limits::default(), cal, lines_only(|l: &[u16]| {
            assert_eq!((l.len(), l[7999]), (8000, 30000));
            kept += 1;
            Ok(())
        }))
        .unwrap();
        assert_eq!((out.end.clone(), kept, out.speed), (End::FilmEnd, 50, 0x1283));
        let w = writes(&s);
        let on = |h: &str| w.iter().position(|x| x == h).unwrap_or_else(|| panic!("{h} not sent: {w:?}"));
        // End of the corrections, then the scan, then the stop, in this order.
        let order = [
            on("02 06 44 03 82 00 60 01"),
            on("02 06 44 03 82 04 51 00"),
            on("02 04 40 01 80 03"),
            on("02 05 44 02 A5 83 12"),
            on("02 06 44 03 82 00 61 01"),
            on("02 06 40 03 91 31 00 01"),
        ];
        assert!(order.windows(2).all(|x| x[0] < x[1]), "{order:?}");
        assert_eq!(w.iter().filter(|h| *h == "02 06 44 03 82 00 60 01").count(), 2);
        // The scan's 0x82: period 599 (0x257) and a non-zero IR on-time.
        let lamp: Vec<&String> = w.iter().filter(|h| h.starts_with("02 0F 40 0C 82") && h.ends_with("57 02")).collect();
        // "02 0F 40 0C 82 BB BB II II ...": the IR word is characters 21..26.
        assert!(!lamp.is_empty() && lamp.iter().all(|h| &h[21..26] != "00 00"), "{lamp:?}");
    }
}
