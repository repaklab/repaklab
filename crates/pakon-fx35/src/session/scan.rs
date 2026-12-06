//! Stage 7 of the command session: a film scan (v1: colour negative, Base 16, one strip, F-135
//! Plus only). The run-time corrections at the scan's resolution (stages 5 and 6 at the Base-16
//! entry), then the scan exactly in the order the original software sent it in the run-5
//! capture (docs/re/capture-scan.md §3), with the values derived by TLB's rules (§9). The
//! design, the packets and their sources are docs/design/session.md §11.
//!
//! Safety: only packets seen in the original's scans or already sent by the earlier stages. The
//! motor speed (PicM 0xA5), run (0xA0), front-panel LED (FPGA reg 9), scan window (FPGA reg 4)
//! and lamp packets are built only here and in `ledcal`, each checked before sending. PicL 0x91
//! (DX start) and 0x92 (DX stop, may write the PicL EEPROM) are never sent. Every loop is
//! bounded: lines ([`Limits::max_lines`]), wall-clock time ([`Limits::max_seconds`]), the
//! no-film timeout, completed transfers and data timeouts. Once the stage-2 init has completed,
//! the stop path runs on every path: EP6 transfers cancelled, acquire off, LEDs off (currents 0,
//! on-times 0, 0x80 = 0, confirmed by lamp status bit 4), ResetFifos, motor stop, front LED;
//! each step is attempted even if an earlier one failed.

use std::time::{Duration, Instant};

use super::capture::{
    ACQUIRE_OFF, ACQUIRE_ON, BodyError, CAPTURE, CHANNELS, DATA_TIMEOUT, DataChannel,
    MAX_TIMEOUTS, TRANSFER_BYTES, ack, fault, idx, reset_fifos, word,
};
use super::darkcal::{BodyErr, Entry, OFFSET_RANGE};
use super::init::{self, safe, write};
use super::lamp::{DX_READ, Tick, switch_off, tick};
use super::ledcal::{self, DENSITY, on_time_at};
use super::{
    Channel, FX2_STATUS, Model, PIC_READS, Packet, ProbeError, Reply, Request, Step, run_with,
    step,
};
use crate::colour::{Display, Kodak, NegMatrix, correct14};
use crate::eeprom::{self, CopyResult};

/// Scan pixels per line at Base 16 (FPGA reg 5 − reg 4 = H).
pub const PIXELS: usize = 2000;
/// Samples per scan line (R, G, B per pixel).
pub const LINE_SAMPLES: usize = PIXELS * CHANNELS;
/// Bytes per scan line.
pub const LINE_BYTES: usize = LINE_SAMPLES * 2;
/// Channel stagger at Base 16 (DPI entry +0x88, `CiBufferStrip::bInit`): output line j takes R
/// from strip line j, G from j + 8, B from j + 16.
pub const STAGGER: usize = 8;
/// Colour-negative light config `DetectWhite_G` / `DetectFilm_G` defaults (`CiConfigDpi` ctor).
pub const DETECT_WHITE: f64 = 61000.0;
pub const DETECT_FILM: f64 = 54000.0;
/// Margin below the mean of the first three lines when the thresholds are re-based.
pub const REBASE_MARGIN: f64 = 100.0;
/// EP6 transfers kept queued during the scan (TLB: 1; the run-5 sync losses came from gaps
/// between transfers, capture-scan.md §5.3). 16 × 20 KB ≈ 60 ms of data at 5.5 MB/s.
pub const QUEUE_DEPTH: usize = 16;
/// A poll tick (FX2 status, interrupts, lamp reads, fault check) every this many transfers
/// (≈ 0.24 s at 270 transfers/s).
pub const POLL_EVERY: usize = 64;
/// Strip capacity in lines (TLB's value, the strip buffer's line count, is not decoded): 150 000
/// lines ≈ 1.76 m of film at ≈ 85 lines/mm, longer than a 36-exposure roll (≈ 1.6 m).
pub const MAX_LINES: usize = 150_000;
/// `NoFilmTimeOut` (TLB's registry default not found): 10 s from acquire on; the run-5 scan saw
/// film after ≈ 100 lines (0.2 s).
pub const NO_FILM_SECONDS: u64 = 10;
/// Default and upper bound of the scan's wall-clock limit (data flow only).
pub const DEFAULT_SECONDS: u64 = 360;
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
/// three per-resolution triples (section A +0x14) and the colour-negative matrix (+0x26).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Unit {
    pub offset: u16,
    pub motor_speed: u16,
    /// As stored (before TLB's 900..=1100 clamp).
    pub motor_adjust: u16,
    /// Section A +0x14: Base 4, Base 8, Base 16, each `{Offset, Speed, Speed_Ir}`.
    pub bases: [[u16; 3]; 3],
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

    /// `bBeforeScan`: trunc(MotorSpeed × MotorAdjust / 1000), adjust clamped to 900..=1100,
    /// then `bDriveMotorAdvanceFilm`'s clamp to 1000..=32766. This unit: 5780 × 1014 → 5860.
    pub fn speed(&self) -> u16 {
        let adj = self
            .motor_adjust
            .clamp(*ADJUST_RANGE.start(), *ADJUST_RANGE.end());
        let s = self.motor_speed as u32 * adj as u32 / 1000;
        s.clamp(*SPEED_RANGE.start(), *SPEED_RANGE.end()) as u16
    }
}

/// Scan on-times for the film duties `DutyCycle_R/G/B` (= min(1, open-gate × 10^D)) at the
/// entry's exact period: `min(ceil(p × duty), trunc(p) − 2)`.
pub fn scan_on_times(model: Model, entry: &Entry, film: [f64; CHANNELS]) -> [u16; CHANNELS] {
    let p = entry.exact_period(model);
    film.map(|d| on_time_at(p, d))
}

/// Film duties from open-gate duties, colour negative: min(1, open × 10^D).
pub fn film_duties(open_gate: [f64; CHANNELS]) -> [f64; CHANNELS] {
    std::array::from_fn(|c| (open_gate[c] * 10f64.powf(DENSITY[c])).min(1.0))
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

/// Bounds of one scan.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_lines: usize,
    pub max_seconds: Duration,
    pub no_film: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_lines: MAX_LINES,
            max_seconds: Duration::from_secs(DEFAULT_SECONDS),
            no_film: Duration::from_secs(NO_FILM_SECONDS),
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
    fn default() -> Self {
        Detector {
            white: DETECT_WHITE,
            film: DETECT_FILM,
            state: Film::Gate,
            first: Vec::new(),
            n: 0,
        }
    }
}

impl Detector {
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
    pub fn usable(&self) -> bool {
        self.dark.iter().all(|t| t.len() == PIXELS) && self.bright.iter().all(|t| t.len() == PIXELS)
    }
    /// Mean of the corrected G channel of one line of [`LINE_SAMPLES`] samples.
    pub fn mean_g(&self, line: &[u16]) -> f64 {
        let s: u64 = (0..PIXELS)
            .map(|p| correct(line[p * 3 + 1], self.dark[1][p], self.bright[1][p]) as u64)
            .sum();
        s as f64 / PIXELS as f64
    }
}

/// Why the scan's data flow ended.
#[derive(Debug, Clone, PartialEq)]
pub enum End {
    /// The gate was open again after the film (the normal end).
    FilmEnd,
    /// [`Limits::max_lines`] lines read (TLB: `SCANW_MAX_FILM_LENGTH_EXCEEDED`).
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
    /// Corrections done; the scan starts with these values.
    Start {
        on_times: [u16; CHANNELS],
        speed: u16,
    },
    Scan(&'a Status),
}

/// Result of a scan whose stop path and final probe succeeded.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub model: Model,
    pub unit: Unit,
    pub cal: ledcal::Outcome,
    pub on_times: Option<[u16; CHANNELS]>,
    pub speed: u16,
    pub end: End,
    pub status: Status,
    pub thresholds: (f64, f64),
    /// Correction tables of the calibration (empty if it did not get that far).
    pub tables: Tables,
}

#[derive(Debug, thiserror::Error)]
pub enum ScanError<E: std::error::Error + 'static, D: std::error::Error + 'static> {
    #[error("stage-2 init: {0}")]
    Init(ProbeError<E>),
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
        let reads = &PIC_READS[idx(self.model)];
        self.service(ch, &reads[3])?;
        step(ch, &DX_READ[idx(self.model)], self.report)?;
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
        let cap = &CAPTURE[idx(model)];
        self.w(ch, &cap[ACQUIRE_OFF]).map_err(BodyError::Cmd)?;
        for r in reset_fifos(model) {
            self.w(ch, r).map_err(BodyError::Cmd)?;
        }
        self.w(ch, &window_request(model, &self.entry))
            .map_err(BodyError::Cmd)?;
        self.lamp(ch, cal, film).map_err(BodyError::Cmd)?;
        self.w(ch, &led_request(model, LED_READY))
            .map_err(BodyError::Cmd)
    }

    /// `bDrvLampOn` with the film duties at the Base-16 period (80 01 only if the LEDs are
    /// off; the settle wait follows TLB's rule).
    fn lamp<C: Channel>(
        &mut self,
        ch: &mut C,
        cal: &mut ledcal::Outcome,
        film: [f64; CHANNELS],
    ) -> Result<(), ProbeError<C::Error>> {
        let exact = self.entry.exact_period(self.model);
        let cur = cal.currents;
        ledcal::lamp_on(ch, self.model, exact, &mut cal.lamp, cur, film, self.report)
    }

    /// The scan proper (capture-scan.md §3): forced poll pass, ResetFifos, LampOn with the scan
    /// on-times (+ settle), motor speed, motor run, LED scan, transfers queued, acquire on, data.
    #[allow(clippy::too_many_arguments)]
    fn scan<C: Channel, D: DataChannel>(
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
        self.w(ch, &CAPTURE[idx(model)][ACQUIRE_ON])
            .map_err(BodyError::Cmd)?;
        self.read(ch, data, tables, det, st)
    }

    /// The scan-line reader: every line must start with its marker; film start/end from the
    /// corrected G mean; lines from film start to film end go to the sink.
    fn read<C: Channel, D: DataChannel>(
        &mut self,
        ch: &mut C,
        data: &mut D,
        tables: &Tables,
        det: &mut Detector,
        st: &mut Status,
    ) -> Result<End, BodyErr<C, D>> {
        let t0 = Instant::now();
        let max_transfers =
            ((self.limits.max_lines + 2) * LINE_BYTES).div_ceil(TRANSFER_BYTES) + QUEUE_DEPTH + 16;
        let mut buf: Vec<u8> = Vec::with_capacity(TRANSFER_BYTES + LINE_BYTES);
        let mut synced = false;
        let mut line = vec![0u16; LINE_SAMPLES];
        let mut n_tick = 0u64;
        let mut led_scanning = false;
        while st.transfers < max_transfers {
            st.elapsed = t0.elapsed();
            if (self.stop)() {
                return Ok(End::UserStop);
            }
            if st.elapsed >= self.limits.max_seconds {
                return Ok(End::TimeLimit);
            }
            if det.state == Film::Gate && st.elapsed >= self.limits.no_film {
                return Ok(End::NoFilm);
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
                let n = (buf.len() / 2).min(LINE_SAMPLES);
                match (0..n).find(|&i| buf[2 * i] & 1 != 0) {
                    Some(i) => {
                        buf.drain(..2 * i);
                        synced = true;
                    }
                    None if n == LINE_SAMPLES => {
                        st.markers_ok = false;
                        return Ok(End::MarkerLost { line: 0 });
                    }
                    None => continue,
                }
            }
            let mut pos = 0;
            while buf.len() - pos >= LINE_BYTES {
                let b = &buf[pos..pos + LINE_BYTES];
                if b[0] & 1 == 0 {
                    st.markers_ok = false;
                    return Ok(End::MarkerLost { line: st.lines });
                }
                for (s, x) in line.iter_mut().zip(b.chunks_exact(2)) {
                    *s = u16::from_le_bytes([x[0], x[1]]);
                }
                pos += LINE_BYTES;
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
                if st.lines >= self.limits.max_lines {
                    return Ok(End::MaxLines);
                }
            }
            buf.drain(..pos);
            if poll {
                n_tick += 1;
                let t = tick(ch, self.model, n_tick, self.report).map_err(BodyError::Cmd)?;
                (self.on_tick)(&t);
                if let Some(why) = fault(self.model, &t) {
                    return Ok(End::Fault(why));
                }
                if !led_scanning {
                    self.w(ch, &led_request(self.model, LED_SCANNING))
                        .map_err(BodyError::Cmd)?;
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
    fn stop_path<C: Channel, D: DataChannel>(
        &mut self,
        ch: &mut C,
        data: &mut D,
        marker_lost: bool,
    ) -> Vec<String> {
        let model = self.model;
        let mut errs = Vec::new();
        if self.started {
            if let Err(e) = data.stop() {
                errs.push(format!("EP 0x86 cancel: {e}"));
            }
            self.started = false;
        }
        if let Err(e) = self.w(ch, &CAPTURE[idx(model)][ACQUIRE_OFF]) {
            errs.push(format!("acquire off: {e}"));
        }
        if let Err(e) = switch_off(ch, model, self.report) {
            errs.push(format!("LEDS NOT CONFIRMED OFF: {e}"));
        }
        for r in reset_fifos(model) {
            if let Err(e) = self.w(ch, r) {
                errs.push(format!("ResetFifos: {e}"));
                break;
            }
        }
        if let Err(e) = self.w(ch, &init::motor_stop(model.pic_m())) {
            errs.push(format!("MOTOR STOP FAILED: {e}"));
        }
        if self.scanning {
            // Stopped, then error after a marker loss (as TLB after LostSync) or back to ready
            // (the idle value TLB sets after init and the corrections) otherwise; without the
            // last write the panel stays on "scan stopped" (hardware 2026-12-06).
            let leds = vec![
                LED_STOPPED,
                if marker_lost { LED_ERROR } else { LED_READY },
            ];
            for v in leds {
                if let Err(e) = self.w(ch, &led_request(model, v)) {
                    errs.push(format!("front LED: {e}"));
                    break;
                }
            }
        }
        errs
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
    if !tables.usable() {
        return Err("correction tables missing or not 2000 px".into());
    }
    Ok((tables, film))
}

/// The scan: stage-2 init, the corrections at the Base-16 entry of `unit` (`ledcal::calibrate`,
/// guide-threshold step included), the end of the corrections, the scan, the stop path, one
/// poll tick and the stage-1 probe. Lines from film start to film end are handed to `sink`
/// (6000 raw samples each, marker bit included). `stop` is checked per pass and per transfer.
#[allow(clippy::too_many_arguments)]
pub fn run<C: Channel, D: DataChannel>(
    ch: &mut C,
    data: &mut D,
    unit: Unit,
    limits: Limits,
    mut report: impl FnMut(&Step),
    mut on_tick: impl FnMut(&Tick),
    mut progress: impl FnMut(Progress),
    mut stop: impl FnMut() -> bool,
    mut sink: impl FnMut(&[u16]) -> Result<(), String>,
) -> Result<Outcome, ScanError<C::Error, D::Error>> {
    let entry = unit.entry().expect("Unit::from_copies checked the offset");
    let model = init::run(ch, &mut report).map_err(ScanError::Init)?;
    if model != Model::Plus {
        return Err(ScanError::Model(model));
    }
    let mut cal = ledcal::Outcome::new(model, entry);
    let mut started = false;
    let main = ledcal::calibrate(
        ch,
        data,
        &mut report,
        &mut on_tick,
        &mut |p| progress(Progress::Cal(p)),
        &mut stop,
        &mut started,
        &mut cal,
    );
    finish(
        ch, data, unit, limits, cal, main, started, &mut report, &mut on_tick, &mut progress,
        &mut stop, &mut sink,
    )
}

/// The scan from calibration results already in the scanner (the corrections' AFE offsets,
/// gains and LED currents in place, `cal.lamp` as the LEDs are): end of the corrections, the
/// scan, the stop path, tick and probe. Used by [`run`]; the replay and fake-device tests call
/// it directly with given calibration results.
#[allow(clippy::too_many_arguments)]
pub fn scan_with<C: Channel, D: DataChannel>(
    ch: &mut C,
    data: &mut D,
    unit: Unit,
    limits: Limits,
    cal: ledcal::Outcome,
    mut report: impl FnMut(&Step),
    mut on_tick: impl FnMut(&Tick),
    mut progress: impl FnMut(Progress),
    mut stop: impl FnMut() -> bool,
    mut sink: impl FnMut(&[u16]) -> Result<(), String>,
) -> Result<Outcome, ScanError<C::Error, D::Error>> {
    finish(
        ch, data, unit, limits, cal, Ok(()), false, &mut report, &mut on_tick, &mut progress,
        &mut stop, &mut sink,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish<C: Channel, D: DataChannel>(
    ch: &mut C,
    data: &mut D,
    unit: Unit,
    limits: Limits,
    mut cal: ledcal::Outcome,
    main: Result<(), BodyErr<C, D>>,
    started: bool,
    report: &mut impl FnMut(&Step),
    on_tick: &mut impl FnMut(&Tick),
    progress: &mut impl FnMut(Progress),
    stop: &mut impl FnMut() -> bool,
    sink: &mut impl FnMut(&[u16]) -> Result<(), String>,
) -> Result<Outcome, ScanError<C::Error, D::Error>> {
    let model = cal.model();
    let entry = cal.dark.entry;
    let speed = unit.speed();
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
    };
    let mut st = Status {
        lines: 0,
        stored: 0,
        film: Film::Gate,
        transfers: 0,
        timeouts: 0,
        elapsed: Duration::ZERO,
        markers_ok: true,
    };
    let mut det = Detector::default();
    let mut on_times = None;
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
                (run.progress)(Progress::Start { on_times: on, speed });
                main = run.end_corrections(ch, data, &mut cal, film);
                if main.is_ok() {
                    match run.scan(ch, data, &mut cal, film, speed, &tables, &mut det, &mut st) {
                        Ok(e) => end = e,
                        Err(e) => main = Err(e),
                    }
                }
            }
        }
    }
    let marker_lost = matches!(end, End::MarkerLost { .. });
    let errs = run.stop_path(ch, data, marker_lost);
    cal.lamp.enabled = false;
    let main_text = match &main {
        Ok(()) => String::new(),
        Err(e) => format!(" (after: {e})"),
    };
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
    let t = tick(ch, model, 0, run.report).map_err(ScanError::Probe)?;
    (run.on_tick)(&t);
    run_with(ch, run.report).map_err(ScanError::Probe)?;
    Ok(Outcome {
        model,
        unit,
        cal,
        on_times,
        speed,
        end,
        status: st,
        thresholds: (det.white, det.film),
        tables,
    })
}

/// Quick-look positive of a colour-negative strip: per sample TLB's 14-bit correction
/// ([`correct14`]), channel registration (G from line j + [`STAGGER`], B from j + 2 ×
/// [`STAGGER`]), `bin × bin` averaging of the corrected values, then TLB's colour path
/// ([`Kodak`]: density LUT and the unit's NegMatrix, 12-bit) and our display step
/// ([`Display`]: film base removed per channel, one common span), gamma 1 / [`GAMMA`], 8 bits.
/// Film travel runs along the image width.
pub struct Developer {
    tables: Tables,
    kodak: Kodak,
    bin: usize,
    /// The last 2 × STAGGER + 1 corrected lines.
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
pub struct Image {
    pub width: usize,
    pub height: usize,
    pub rgb: Vec<u8>,
    /// The display step's film base and span.
    pub display: Display,
}

impl Developer {
    pub fn new(tables: Tables, matrix: NegMatrix, bin: usize) -> Developer {
        let bin = bin.clamp(1, 16);
        Developer {
            tables,
            kodak: Kodak::new(matrix),
            bin,
            ring: Vec::new(),
            pushed: 0,
            acc: vec![0; PIXELS / bin * CHANNELS],
            acc_n: 0,
            cols: Vec::new(),
        }
    }

    pub fn height(&self) -> usize {
        PIXELS / self.bin
    }

    /// One strip line of [`LINE_SAMPLES`] raw samples.
    pub fn push(&mut self, raw: &[u16]) {
        let t = &self.tables;
        let line: Vec<u16> = (0..LINE_SAMPLES)
            .map(|i| correct14(raw[i] & !1, t.dark[i % 3][i / 3], t.bright[i % 3][i / 3]))
            .collect();
        let span = 2 * STAGGER + 1;
        if self.ring.len() == span {
            self.ring.remove(0);
        }
        self.ring.push(line);
        self.pushed += 1;
        if self.ring.len() < span {
            return;
        }
        // Registered line j = pushed − span: R from ring[0], G from ring[8], B from ring[16].
        let h = self.height();
        for y in 0..h {
            for c in 0..CHANNELS {
                let src = &self.ring[c * STAGGER];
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
        let disp = Display::fit(&self.kodak, &px);
        let lut8 = display_lut8();
        let mut rgb = vec![0u8; width * h * 3];
        for x in 0..width {
            for y in 0..h {
                let v = disp.x(self.kodak.pixel(px[x * h + y]));
                for c in 0..CHANNELS {
                    rgb[(y * width + x) * 3 + c] = lut8[(v[c] * 4095.0).round() as usize];
                }
            }
        }
        Image {
            width,
            height: h,
            rgb,
            display: disp,
        }
    }
}

/// 8-bit display value of a display value 0..=1 in 4096 steps: gamma 1 / [`GAMMA`].
pub fn display_lut8() -> Vec<u8> {
    (0..4096)
        .map(|i| ((i as f64 / 4095.0).powf(1.0 / GAMMA) * 255.0).round() as u8)
        .collect()
}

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

/// The sequence for the F-135 Plus with `unit`'s values (the lamp packets of the scan show the
/// on-times for the given film duties).
pub fn plan(unit: &Unit, film: [f64; CHANNELS]) -> Vec<Planned> {
    let model = Model::Plus;
    let entry = unit.entry().expect("checked");
    let cap = &CAPTURE[idx(model)];
    let rf = || reset_fifos(model).iter().map(|r| Planned::Write(*r));
    let mut v = vec![Planned::Init(model), Planned::Guide];
    v.extend(super::lamp::SETUP[idx(model)].iter().map(|r| Planned::Write(*r)));
    v.push(Planned::Ready);
    v.extend(entry.window(model).into_iter().map(Planned::Write));
    v.extend(rf());
    v.push(Planned::StartData(super::capture::QUEUE_DEPTH));
    v.push(Planned::Write(cap[ACQUIRE_ON]));
    v.extend(cap[super::capture::GAINS].iter().map(|r| Planned::Write(*r)));
    v.push(Planned::Note(format!(
        "corrections as `led-cal`, at {}: dark-offset search, 2 fixed-pattern dark passes, LED current search, duty rounds, bright pass; lines of {} px ({} bytes), scan pixels {}..{}, 0x82 period {} (exact {:.4})",
        entry.name,
        entry.pixels(),
        entry.line_bytes(),
        entry.image_first(),
        entry.pixels(),
        entry.period(model),
        entry.exact_period(model)
    )));
    v.push(Planned::StopData);
    v.push(Planned::Write(cap[ACQUIRE_OFF]));
    v.extend(rf());
    v.push(Planned::Write(window_request(model, &entry)));
    let on = scan_on_times(model, &entry, film);
    v.push(Planned::Write(ledcal::timings_request_at(model, entry.period(model), on)));
    v.push(Planned::Write(led_request(model, LED_READY)));
    v.push(Planned::ForcedPass(model));
    v.extend(rf());
    v.push(Planned::Note(
        "if the LEDs are off: PicL 0x80 = 1 (and 0x81 currents); then 0x82 as above; settle per bDrvLampOn (≈ 5 s after switching on)".into(),
    ));
    v.push(Planned::Write(ledcal::timings_request_at(model, entry.period(model), on)));
    v.push(Planned::Write(motor_speed_request(model, unit.speed())));
    v.push(Planned::Write(motor_run_request(model)));
    v.push(Planned::Write(led_request(model, LED_SCAN)));
    v.push(Planned::StartData(QUEUE_DEPTH));
    v.push(Planned::Write(cap[ACQUIRE_ON]));
    v.push(Planned::Note(format!(
        "read loop: {LINE_SAMPLES} samples per line, marker (bit 0) checked on every line (miss: stop, report the line); a poll tick every {POLL_EVERY} transfers (first one followed by FPGA reg 9 = {LED_SCANNING:#06x}); film start/end from the corrected G mean"
    )));
    v.push(Planned::Write(led_request(model, LED_SCANNING)));
    v.push(Planned::StopData);
    v.push(Planned::Write(cap[ACQUIRE_OFF]));
    v.extend(
        super::lamp::LAMP_OFF[idx(model)]
            .iter()
            .map(|r| Planned::Write(*r)),
    );
    v.push(Planned::OffCheck(&PIC_READS[idx(model)][4]));
    v.extend(rf());
    v.push(Planned::Write(init::motor_stop(model.pic_m())));
    v.push(Planned::Write(led_request(model, LED_STOPPED)));
    v.push(Planned::Note(format!(
        "after a marker loss only: FPGA reg 9 = {LED_ERROR:#06x} (front LED error, as TLB after LostSync)"
    )));
    v.push(Planned::Tick);
    v.push(Planned::Probe(model));
    v
}
