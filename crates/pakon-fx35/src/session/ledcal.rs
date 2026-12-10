//! Stage 6 of the command session: TLB.dll's LED (bright) calibration, the first step with
//! light, no film motion. It is the full-correction path of `CiScanner::bCalibrateLEDs`
//! 10020dc0 (the one TLB takes on a fresh install): after the stage-5 dark calibration, the LED
//! current search (`bCalibrateFindLedCurrent` 1001e7b0), the open-gate duty-cycle search
//! (`bCalibrateFindLedDutyCycle` 1001ec90) with TLB's current/gain bumps, and the bright
//! fixed-pattern pass (`bCalibrateFixedPatternBright` 1001f550). The bytes, sources, PIC-side
//! evidence and limits are docs/design/session.md §10.
//!
//! Safety: the lamp packets are built only here. The LED enable is the fixed stage-3 packet
//! (`0x80 = 1`, `0x80 = 0`); currents (PicL 0x81) and on-times (PicL 0x82) are built only by
//! [`currents_request`] and [`timings_request`], which clamp to TLB's limits and check the
//! result with [`is_lamp_packet`] (per-model maximum currents, IR and reserved bytes 0, on-times
//! at most `period − 2`, period 2455). AFE gain writes come only from [`gain_request`] (regs 2-4,
//! value ≤ 63). Every loop is bounded ([`READY_TICKS`], [`MAX_CURRENT_PASSES`],
//! [`DUTY_PASSES`], [`MAX_ROUNDS`]). The poll ticks during the reads stop the run on any
//! condition in TLB's fault mask or PicL flag 0x01. Once the stage-2 init has completed, the
//! LEDs are switched off (0x80 = 0) first thing after the calibration, on every path, then
//! stage 5's clean-up runs.
//!
//! Before anything is lit, right after the init, the run does the guide-threshold step
//! ([`dxdiag::set_thresholds`], docs/design/session.md §10.11): it lowers the film-guide sensors'
//! thresholds in the PicL's RAM if the empty gate reads clearly above them. Not applying it, or
//! not confirming it, never stops the calibration; a transport failure there does (LEDs off).

use super::capture::{
    ACQUIRE_OFF, BodyError, CAPTURE, CHANNELS, DataChannel, fault, idx, reset_fifos, word,
};
use super::darkcal::{
    self, BodyErr, CAL_INTEGRATION, FP_LINES, OFFSET_LINES, mean, sum_lines,
};
use super::mode::FilmType;
use super::dxdiag;
use super::init::{self, safe, write};
use super::lamp::{self, LAMP_OFF, LAMP_ON, LAMP_STATUS_STABLE, SETUP, Tick, switch_off, tick};
use super::{
    Channel, Decode, Model, PIC_READS, Packet, ProbeError, Request, Step, WRITE, run_with,
};

/// Film densities `sub_10020230` 10020230 applies for film type 1 (`CiScanner+0x374`, set to 1
/// by `bInit3`), R, G, B: open-gate duty caps are 10^−D, film duties are open-gate × 10^D.
pub const DENSITY: [f64; CHANNELS] = [0.144, 0.4, 0.715];

/// `bDrvLampOn`'s unrounded period during the calibration: the calibration integration × 1e6 /
/// (2 × the model's clock), Plus 0xAFD → 675.12.
pub fn exact_period(model: Model) -> f64 {
    lamp::exact_period(model, CAL_INTEGRATION[idx(model)])
}

/// The 0x82 period word during the calibration (truncated): Plus **675 = 0x2A3** (captured).
pub fn cal_period(model: Model) -> u16 {
    exact_period(model) as u16
}

/// Maximum on-time `bDrvLampOn` sends: `period − 2`.
pub fn max_on_time(model: Model) -> u16 {
    cal_period(model) - 2
}
/// `bCalibrateFindLedCurrent`: a channel stops when its brightest scan pixel (32-line average)
/// exceeds this (R, G: 0xFA00; B: 0xFFDC, 1001e8da/1001e92d/1001e97a).
pub const SATURATION: [u32; CHANNELS] = [0xFA00, 0xFA00, 0xFFDC];
/// Our bright-pass clip check: a raw 128-line pixel average at or above this (0.8 % below the
/// ADC's 65534 ceiling, above the target 63968 plus the dark level) means the ADC clipped.
pub const CLIP_LEVEL: u32 = 0xFE00;
/// `bCalibrateFindLedDutyCycle`: duty scale target (double at 10065d50).
pub const TARGET: f64 = 63968.0;
/// Accept window of the brightest scan pixel: 0xF9C0..=0xFA00 (1001ee68).
pub const ACCEPT: std::ops::RangeInclusive<u32> = 0xF9C0..=0xFA00;
/// Passes of one duty-cycle search at most (1001edd4).
pub const DUTY_PASSES: usize = 0x20;
/// All-done passes needed to end a duty search without flags (local 2), 200 ms apart.
pub const CONFIRM: u32 = 2;
pub const CONFIRM_WAIT_MS: u64 = 200;
/// AFE gain code TLB calibrates with: `sub_100201d0(1.2)` = 13.
pub const GAIN_START: u32 = 13;
/// A flagged channel at its current limit fails when its gain is already above this (error
/// 0xDA, "Red"/"Green"/"Blue"); otherwise its gain goes up by one.
pub const GAIN_FAIL_ABOVE: u32 = 0x3E;
/// Largest AFE gain code (`bDrvPutCcdAtoDGains` 100298b0 clamps to 0x3F).
pub const GAIN_LIMIT: u16 = 0x3F;
/// `CiScanner+0x390` is set when any gain reaches this (`bCalibrateLEDs`).
pub const HIGH_GAIN: u32 = 0x33;
/// `WaitForLamp_R/G/B` (`CiConfigTest` +0x90/+0x98/+0xA0, constructor default 5.0) in ms: the
/// value is in **seconds** (5 s), as the capture's timing shows (run 4: 0.93 s after the first
/// lamp-on = R 1/4 × 5 s × 0.718; 1.27 s after an R current step of 1/4; 0.27 s after a G/B step
/// of 1/20; docs/re/capture-xp.md §8.5). `bDrvLampOn` scales it by the rise in current and duty.
pub const WAIT_FOR_LAMP_MS: f64 = 5000.0;
/// `bLampTemperatureStable` 1002cf10: check every 250 ms, give up after 300 000 ms.
pub const READY_INTERVAL_MS: u64 = 250;
pub const READY_TICKS: u64 = 300_000 / READY_INTERVAL_MS;
/// Our bounds (TLB has none; each pass or round raises a current or a gain, so TLB's loops end
/// well before these): current-search passes, and rounds of duty search + bump.
pub const MAX_CURRENT_PASSES: usize = 32;
pub const MAX_ROUNDS: usize = 64;
/// Gain table entries of `bCalibrateFixedPatternBright`: 16.16 fixed point, ≤ 0x3FFFF.
pub const BRIGHT_LIMIT: u32 = 0x3FFFF;
/// Black-level leak ratio range kept by `bCalibrateFixedPatternBright` (else 0).
pub const LEAK_MAX: i64 = 699;

const AFE_GAIN_REG: u8 = 2;
const SRC_CURRENTS: &str = "CiScanner::bDrvLampOn 1002c5f0 (bDrvPutRegister 0x81, 5 bytes), from bCalibrateFindLedCurrent 1001e7b0 / bCalibrateFindLedDutyCycle 1001ec90";
const SRC_TIMINGS: &str = "CiScanner::bDrvLampOn 1002c5f0 (bDrvPutRegister 0x82, 12 bytes), from bCalibrateFindLedCurrent 1001e7b0 / bCalibrateFindLedDutyCycle 1001ec90";
const SRC_GAIN: &str =
    "CiScanner::bDrvPutCcdAtoDGains 100298b0, from bCalibrateLEDs 10020dc0 (gain bump)";
const GAIN_NAMES: [&str; CHANNELS] = [
    "PicM AFE reg 2 (gain R)",
    "PicM AFE reg 3 (gain G)",
    "PicM AFE reg 4 (gain B)",
];
const NAMES: [&str; CHANNELS] = ["R", "G", "B"];

// Compile-time guard: the run-time lamp and gain packets use command bytes and addresses that
// pass the forbidden-byte / bootloader check (the values are checked at run time).
const _: () = assert!(
    safe(&Packet::write(0x40, 0x81, &[0; 5]))
        && safe(&Packet::write(0x20, 0x81, &[0; 5]))
        && safe(&Packet::write(0x40, 0x82, &[0; 12]))
        && safe(&Packet::write(0x20, 0x82, &[0; 12]))
        && safe(&word(0x44, 0x84, AFE_GAIN_REG, 0))
        && safe(&word(0x24, 0x84, AFE_GAIN_REG, 0))
);

/// `sub_100203c0` 100203c0 without IR: maximum LED current per channel, R, G, B. The F-135
/// Plus (`CiScanner+0x2F8`, the PicM address, = 0x44) 4/20/20, the F-135 6/8/8; IR 0.
pub fn max_currents(model: Model) -> [u32; CHANNELS] {
    match model {
        Model::Plus => [4, 20, 20],
        Model::F135 => [6, 8, 8],
    }
}

/// `sub_100203c0` 100203c0 with IR: the ceilings of the IR light config, R, G, B and IR. Plus
/// 8/24/24 and IR 8 (confirmed by the run-6 settle waits, psi-capture §1.2); F-135 8/8/8, IR 8
/// (code only).
pub fn max_currents_ir(model: Model) -> ([u32; CHANNELS], u32) {
    match model {
        Model::Plus => ([8, 24, 24], 8),
        Model::F135 => ([8, 8, 8], 8),
    }
}

/// The ceilings `bDrvLampOn` clamps to: visible-only, or the IR mode's (IR ceiling 0 without).
pub fn ceilings(model: Model, ir: bool) -> ([u32; CHANNELS], u32) {
    if ir {
        max_currents_ir(model)
    } else {
        (max_currents(model), 0)
    }
}

/// `bCalibrateFindLedCurrent`: the IR lane stops when its brightest scan pixel exceeds this
/// (1001e9c9: `max < 0x9C41`), or at its ceiling.
pub const IR_SATURATION: u32 = 0x9C40;
/// `bCalibrateFindLedDutyCycle`'s IR branch: target (double 39968.0) and accept window
/// 0x9C00..=0x9C40 of the IR plane's brightest scan pixel.
pub const IR_TARGET: f64 = 39968.0;
pub const IR_ACCEPT: std::ops::RangeInclusive<u32> = 0x9C00..=0x9C40;
/// The IR lane is flagged (short of light, current + 1) only when its maximum is below this
/// (1001f0c5).
pub const IR_FLAG_BELOW: u32 = 10000;
/// The IR config's integration (FPGA reg 6) at Base 4, per model index (Plus 0x4E2 captured in
/// run 6; F-135 0x60D, code only), and the 0x82 period it gives (Plus 300).
pub const IR_INTEGRATION: [u16; 2] = [0x04E2, 0x060D];
pub fn ir_period(model: Model) -> u16 {
    lamp::exact_period(model, IR_INTEGRATION[idx(model)]) as u16
}
/// The IR configs' integrations at Base 4 / 8 / 16 per model index (Plus 0x4E2 / 0x850 /
/// 0x9C2, F-135 0x60D / 0x913 / 0xC1A; capture-scan.md §11.1 [C]) and their 0x82 periods
/// (Plus 300 / 510 / 599): the periods an IR on-time may come with.
pub const IR_INTEGRATIONS: [[u16; 3]; 2] = [[0x04E2, 0x0850, 0x09C2], [0x060D, 0x0913, 0x0C1A]];
pub fn ir_periods(model: Model) -> [u16; 3] {
    IR_INTEGRATIONS[idx(model)].map(|i| lamp::exact_period(model, i) as u16)
}

/// PicL 0x80 LED enable `visible | IR << 1` as `bDrvLampOn` writes it: 1 = the stage-3 packet,
/// 2 (IR only, the IR-lag pass) and 3 (visible + IR) captured in run 6.
pub fn enable_request(model: Model, v: u8) -> Request {
    if v == 1 {
        return LAMP_ON[idx(model)][0];
    }
    assert!(v == 2 || v == 3, "LED enable {v}");
    let packet = Packet::write(model.pic_l(), 0x80, &[v]);
    assert!(safe(&packet), "enable packet {packet}");
    Request {
        name: "PicL LED enable (0x80 = visible | IR << 1)",
        packet,
        source: "CiScanner::bDrvLampOn 1002c5f0 (bDrvPutRegisterByte 0x80), run 6: 80 03 at 52.94 s, 80 02 at 63.28 s",
        decode: Decode::Ack,
    }
}

const _: () = assert!(safe(&Packet::write(0x40, 0x80, &[3])) && safe(&Packet::write(0x40, 0x80, &[2])));

/// Open-gate duty caps 10^−D (`sub_10020230(.., 1, ..)`: pow(10, D), then the reciprocal),
/// colour negative.
pub fn caps() -> [f64; CHANNELS] {
    caps_for(DENSITY)
}

/// Open-gate duty caps 10^−D for the film densities `d` ([`FilmType::density`]).
pub fn caps_for(d: [f64; CHANNELS]) -> [f64; CHANNELS] {
    d.map(|d| 1.0 / 10f64.powf(d))
}

/// Film duties `DutyCycle_R/G/B` = min(1, open-gate × 10^D) (`bCalibrateFindLedDutyCycle`).
pub fn film_duties(open_gate: [f64; CHANNELS], d: [f64; CHANNELS]) -> [f64; CHANNELS] {
    std::array::from_fn(|c| (open_gate[c] * 10f64.powf(d[c])).min(1.0))
}

/// On-time for a duty at the Base-8 calibration period: `min(ceil(period × duty), period − 2)`,
/// duty clamped to 0..=1.
pub fn on_time(model: Model, duty: f64) -> u16 {
    on_time_at(exact_period(model), duty)
}

/// `bDrvLampOn`'s on-time for a duty at the exact period `p`: `min(ceil(p × duty),
/// trunc(p) − 2)`, duty clamped to 0..=1.
pub fn on_time_at(p: f64, duty: f64) -> u16 {
    let d = if duty >= 1.0 {
        1.0
    } else if duty > 0.0 {
        duty
    } else {
        0.0
    };
    ((p * d).ceil() as u32).min(p as u32 - 2) as u16
}

/// The 0x82 periods a run-time lamp packet may carry: the Base-8 calibration period and the
/// `bDrvInitCcd` / Base-16 period (integration 0xFFD).
pub fn lamp_periods(model: Model) -> [u16; 2] {
    [cal_period(model), lamp::INIT_PERIOD[idx(model)]]
}

/// Duty after a current change (`sub_1001e020` 1001e020 and the end of
/// `bCalibrateFindLedCurrent`): cap × (c − 1)/c, or cap / 2 below current 3.
pub fn back_off(current: u32, cap: f64) -> f64 {
    if current < 3 {
        cap * 0.5
    } else {
        (current - 1) as f64 * cap / current as f64
    }
}

/// The value-range check of the allow-list for run-time lamp packets: a WRITE to PicL of
/// 0x81 `{B, IR, R, 0, G}` with every current within [`max_currents`] and IR / byte 3 zero, or
/// of 0x82 `{B, IR, R, 0, G, period}` (LE words) with on-times ≤ [`MAX_ON_TIME`], IR / word 3
/// zero and period [`LAMP_PERIOD`]; and the forbidden-byte / bootloader check.
pub fn is_lamp_packet(model: Model, p: &Packet) -> bool {
    let b = p.bytes();
    if b.len() < 5 || b[0] != WRITE || b[2] != model.pic_l() || b[1] as usize != b.len() - 2 {
        return false;
    }
    let d = &b[5..];
    let ok = match (b[4], d.len()) {
        (0x81, 5) => {
            // An IR current (second field) only with the IR mode's ceilings (run 6).
            let (max, max_ir) = ceilings(model, d[1] != 0);
            b[3] == 5
                && d[0] as u32 <= max[2]
                && d[1] as u32 <= max_ir
                && d[2] as u32 <= max[0]
                && d[3] == 0
                && d[4] as u32 <= max[1]
        }
        (0x82, 12) => {
            let w = |i: usize| u16::from_le_bytes([d[2 * i], d[2 * i + 1]]);
            let max_on = w(5).saturating_sub(2);
            let ir_period = ir_periods(model).contains(&w(5));
            b[3] == 12
                && (lamp_periods(model).contains(&w(5)) || ir_period)
                && w(0) <= max_on
                && (w(1) == 0 || ir_period)
                && w(1) <= max_on
                && w(2) <= max_on
                && w(3) == 0
                && w(4) <= max_on
        }
        _ => false,
    };
    ok && safe(p)
}

/// PicL 0x81 with currents R, G, B (TLB's byte order `{B, IR, R, 0, G}`), clamped to
/// [`max_currents`] as `bDrvLampOn` does. Panics (before anything is sent) if the packet were
/// not allow-listed.
pub fn currents_request(model: Model, currents: [u32; CHANNELS]) -> Request {
    currents_request_ir(model, currents, None)
}

/// [`currents_request`] with the IR lane: `ir` = the IR current (IR mode: all four clamped to
/// [`max_currents_ir`]; run 6 `81 01 01 01 00 01` .. `81 09 04 04 00 0F`).
pub fn currents_request_ir(model: Model, currents: [u32; CHANNELS], ir: Option<u32>) -> Request {
    let (max, max_ir) = ceilings(model, ir.is_some());
    let c: [u8; CHANNELS] = std::array::from_fn(|i| currents[i].min(max[i]) as u8);
    let i = ir.unwrap_or(0).min(max_ir) as u8;
    let packet = Packet::write(model.pic_l(), 0x81, &[c[2], i, c[0], 0, c[1]]);
    assert!(is_lamp_packet(model, &packet), "lamp packet {packet}");
    Request {
        name: "PicL LED currents (0x81 {B, IR, R, 0, G})",
        packet,
        source: SRC_CURRENTS,
        decode: Decode::Ack,
    }
}

/// PicL 0x82 with on-times R, G, B (`{B, IR, R, 0, G, period}`), each clamped to
/// [`MAX_ON_TIME`]. Panics (before anything is sent) if the packet were not allow-listed.
pub fn timings_request(model: Model, on: [u16; CHANNELS]) -> Request {
    timings_request_at(model, cal_period(model), on)
}

/// PicL 0x82 with on-times R, G, B and the 0x82 `period` (one of [`lamp_periods`]), each
/// on-time clamped to `period − 2`. Panics (before anything is sent) if the packet were not
/// allow-listed.
pub fn timings_request_at(model: Model, period: u16, on: [u16; CHANNELS]) -> Request {
    timings_request_ir(model, period, on, 0)
}

/// [`timings_request_at`] with the IR on-time (second field; non-zero only at the IR period,
/// run 6 `82 3A 00 2A 01 D8 00 00 00 78 00 2C 01`).
pub fn timings_request_ir(model: Model, period: u16, on: [u16; CHANNELS], ir_on: u16) -> Request {
    let o = on.map(|t| t.min(period.saturating_sub(2)));
    let ir_on = ir_on.min(period.saturating_sub(2));
    let mut d = [0u8; 12];
    for (i, w) in [o[2], ir_on, o[0], 0, o[1], period]
        .iter()
        .enumerate()
    {
        d[2 * i..2 * i + 2].copy_from_slice(&w.to_le_bytes());
    }
    let packet = Packet::write(model.pic_l(), 0x82, &d);
    assert!(is_lamp_packet(model, &packet), "lamp packet {packet}");
    Request {
        name: "PicL LED on-times (0x82 {B, IR, R, 0, G, period})",
        packet,
        source: SRC_TIMINGS,
        decode: Decode::Ack,
    }
}

/// Run-time AFE gain check: PicM WRITE 0x84, reg 2-4, value ≤ [`GAIN_LIMIT`].
pub fn is_gain_packet(model: Model, p: &Packet) -> bool {
    let b = p.bytes();
    b.len() == 8
        && b[0] == WRITE
        && b[1] == 6
        && b[2] == model.pic_m()
        && b[3] == 3
        && b[4] == 0x84
        && (AFE_GAIN_REG..AFE_GAIN_REG + CHANNELS as u8).contains(&b[5])
        && u16::from_le_bytes([b[6], b[7]]) <= GAIN_LIMIT
        && safe(p)
}

/// AFE gain write for `channel` (0 = R), clamped to [`GAIN_LIMIT`] as `bDrvPutCcdAtoDGains`.
pub fn gain_request(model: Model, channel: usize, code: u32) -> Request {
    let v = code.min(GAIN_LIMIT as u32) as u16;
    let packet = word(model.pic_m(), 0x84, AFE_GAIN_REG + channel as u8, v);
    assert!(is_gain_packet(model, &packet), "gain packet {packet}");
    Request {
        name: GAIN_NAMES[channel],
        packet,
        source: SRC_GAIN,
        decode: Decode::Ack,
    }
}

/// What `bDrvLampOn` keeps in its caches (`CiScanner` +0x29C enable, +0x2A0.. currents,
/// +0x2B8.. duties, +0x2D8.. on-times). Starts as stage 3 left it: off, currents 0, duties 0.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Lamp {
    /// The visible lane's enable (0x80 bit 0).
    pub enabled: bool,
    pub currents: [u32; CHANNELS],
    pub duties: [f64; CHANNELS],
    pub on_times: [u16; CHANNELS],
    /// The IR lane (0x80 bit 1, +0x2AC current, +0x2D0 duty, +0x2E4 on-time); all zero
    /// without IR.
    pub ir: IrLamp,
}

/// The IR lane's part of [`Lamp`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct IrLamp {
    pub enabled: bool,
    pub current: u32,
    pub duty: f64,
    pub on_time: u16,
}

impl Lamp {
    /// After the LED-off sequence: both lanes off.
    pub fn off(&mut self) {
        self.enabled = false;
        self.ir.enabled = false;
    }

    /// The LEDs as our stop path leaves them (`lamp::switch_off`: currents zeroed, enable off;
    /// TLB's LampOff only clears the enable). A later `bDrvLampOn` then sends 0x81 again (it
    /// sends 0x81 only for a changed current) and settles from dark. Found by the cut-strips
    /// simulator test: without it the second strip ran with the currents still zero.
    pub fn zeroed(&mut self) {
        self.off();
        self.currents = [0; CHANNELS];
        self.duties = [0.0; CHANNELS];
        self.on_times = [0; CHANNELS];
        self.ir = IrLamp::default();
    }
}

/// `bDrvLampOn`'s settle wait in ms (truncated): with the enable rising, the largest
/// current/max × 5 ms × duty; otherwise per channel the rise in current (× the rise in duty, if
/// any) or the rise in duty alone, × 5 ms. 0 if nothing rose.
pub fn settle_ms(
    old: &Lamp,
    rising: bool,
    cur: [u32; CHANNELS],
    duty: [f64; CHANNELS],
    max: [u32; CHANNELS],
) -> u64 {
    let t = settle(old, rising, cur, duty, max);
    if t > 0.0 { t as u64 } else { 0 }
}

/// [`settle_ms`] before the truncation (−1 if nothing rose).
fn settle(
    old: &Lamp,
    rising: bool,
    cur: [u32; CHANNELS],
    duty: [f64; CHANNELS],
    max: [u32; CHANNELS],
) -> f64 {
    let w = WAIT_FOR_LAMP_MS;
    let mut t = -1.0f64;
    for c in 0..CHANNELS {
        let (c0, d0) = (old.currents[c], old.duties[c]);
        let v = if rising {
            cur[c] as f64 * w / max[c] as f64 * duty[c]
        } else if c0 < cur[c] {
            let x = (cur[c] - c0) as f64 * w / max[c] as f64;
            if d0 < duty[c] { (duty[c] - d0) * x } else { x }
        } else if d0 < duty[c] {
            (duty[c] - d0) * w
        } else {
            -1.0
        };
        t = t.max(v);
    }
    t
}

/// `bDrvLampOn(vis 1, IR 0, currents, integration 0xFFD, duties)`: 0x80 = 1 if the enable
/// cache was off, 0x81 if a current changed, 0x82 always (its "changed" test reads a field that
/// is never stored), then the settle wait.
pub(super) fn lamp_on<C: Channel>(
    ch: &mut C,
    model: Model,
    exact: f64,
    st: &mut Lamp,
    currents: [u32; CHANNELS],
    duties: [f64; CHANNELS],
    report: &mut impl FnMut(&Step),
) -> Result<(), ProbeError<C::Error>> {
    lamp_on_lanes(ch, model, exact, st, true, currents, duties, None, report)
}

fn clamp01(d: f64) -> f64 {
    if d >= 1.0 {
        1.0
    } else if d > 0.0 {
        d
    } else {
        0.0
    }
}

/// `bDrvLampOn(vis, IR, currents, integration, duties)` with both lanes: 0x80 = `vis | IR << 1`
/// when it differs from the cache; the ceilings of the mode (IR: [`max_currents_ir`]); 0x81
/// when a current (IR included) changed; 0x82 always, with the visible on-times even when the
/// visible lane is off (run 6's IR-lag pass); then the settle wait: per lane that is on, the
/// rule of [`settle_ms`] (a lane switched on counts as rising), the larger of the two.
/// `ir = None`: IR off, exactly the visible-only call.
#[allow(clippy::too_many_arguments)]
pub(super) fn lamp_on_lanes<C: Channel>(
    ch: &mut C,
    model: Model,
    exact: f64,
    st: &mut Lamp,
    vis: bool,
    currents: [u32; CHANNELS],
    duties: [f64; CHANNELS],
    ir: Option<(u32, f64)>,
    report: &mut impl FnMut(&Step),
) -> Result<(), ProbeError<C::Error>> {
    let (max, max_ir) = ceilings(model, ir.is_some());
    let cur: [u32; CHANNELS] = std::array::from_fn(|c| currents[c].min(max[c]));
    let duty = duties.map(clamp01);
    let (ir_cur, ir_duty) = ir.map_or((0, 0.0), |(c, d)| (c.min(max_ir), clamp01(d)));
    let enable = vis as u8 | (ir.is_some() as u8) << 1;
    let old = st.enabled as u8 | (st.ir.enabled as u8) << 1;
    let (rise_vis, rise_ir) = (vis && !st.enabled, ir.is_some() && !st.ir.enabled);
    if enable != old {
        write(ch, model, &enable_request(model, enable), report)?;
    }
    st.enabled = vis;
    st.ir.enabled = ir.is_some();
    let mut wait = if vis {
        settle(st, rise_vis, cur, duty, max)
    } else {
        -1.0
    };
    if ir.is_some() {
        let old = Lamp {
            currents: [st.ir.current, 0, 0],
            duties: [st.ir.duty, 0.0, 0.0],
            ..Lamp::default()
        };
        let one = settle(&old, rise_ir, [ir_cur, 0, 0], [ir_duty, 0.0, 0.0], [max_ir, 1, 1]);
        wait = wait.max(one);
    }
    if cur != st.currents || ir_cur != st.ir.current {
        st.currents = cur;
        st.ir.current = ir_cur;
        let r = currents_request_ir(model, cur, ir.map(|_| ir_cur));
        write(ch, model, &r, report)?;
    }
    let on = duty.map(|d| on_time_at(exact, d));
    let ir_on = if ir.is_some() { on_time_at(exact, ir_duty) } else { 0 };
    write(ch, model, &timings_request_ir(model, exact as u16, on, ir_on), report)?;
    st.duties = duty;
    st.on_times = on;
    st.ir.duty = ir_duty;
    st.ir.on_time = ir_on;
    if wait > 0.0 {
        ch.delay(wait as u64);
    }
    Ok(())
}

/// One pass of the current search.
#[derive(Debug, Clone, PartialEq)]
pub struct CurrentPass {
    pub n: usize,
    /// Currents and on-times the pass measured with.
    pub currents: [u32; CHANNELS],
    pub on_times: [u16; CHANNELS],
    /// Brightest scan pixel (32-line average) per channel.
    pub maxima: [u32; CHANNELS],
    /// After the pass: 0 searching, 1 at the current limit, 2 saturated.
    pub states: [u8; CHANNELS],
    /// The IR lane of an IR entry (its state: 0 searching, 2 saturated or at its ceiling).
    pub ir: Option<IrPass>,
}

/// The IR lane in one pass: what it measured with, its brightest scan pixel, and after the
/// pass its state (current search) or done flag and next duty (duty search).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IrPass {
    pub current: u32,
    pub duty: f64,
    pub on_time: u16,
    pub max: u32,
    pub state: u8,
    pub done: bool,
    pub next: f64,
}

/// One pass of a duty-cycle search.
#[derive(Debug, Clone, PartialEq)]
pub struct DutyPass {
    /// Round (duty search + bump) and pass within it.
    pub round: usize,
    pub n: usize,
    pub currents: [u32; CHANNELS],
    pub gains: [u32; CHANNELS],
    /// Duties and on-times the pass measured with.
    pub duties: [f64; CHANNELS],
    pub on_times: [u16; CHANNELS],
    pub maxima: [u32; CHANNELS],
    pub done: [bool; CHANNELS],
    /// Duties after the pass (cap + 0.001 = needs more light).
    pub next: [f64; CHANNELS],
    pub ir: Option<IrPass>,
}

/// The IR light config's lane as the corrections leave it (IR entry only), and the IR tables.
#[derive(Debug, Clone, PartialEq)]
pub struct Ir {
    /// `D_Ir` of the light config (colour negative 0).
    pub density: f64,
    /// `Current_Ir`.
    pub current: u32,
    /// `DutyCycleOpenGate_Ir` and (only if the last duty search raised no flag) `DutyCycle_Ir`.
    pub open_gate: f64,
    pub film: Option<f64>,
    /// Light config +0x68: the IR plane's brightest scan pixel in the last duty pass.
    pub max: u32,
    /// The IR plane's bright table (16.16 per scan pixel, as the visible ones).
    pub bright: Vec<u32>,
    /// `bCalibrateFixedPatternIrLag` 1001fb80: per scan pixel, R, G, B's response to the IR LED
    /// alone (visible LEDs off, scan on-times), 128-line average shifted so its minimum is 300.
    pub lag: [Vec<u16>; CHANNELS],
}

impl Ir {
    fn new(density: f64) -> Ir {
        Ir {
            density,
            current: 1,
            open_gate: 1.0 / 10f64.powf(density),
            film: None,
            max: 0,
            bright: Vec::new(),
            lag: Default::default(),
        }
    }
    /// The open-gate duty cap 10^−D_Ir.
    pub fn cap(&self) -> f64 {
        1.0 / 10f64.powf(self.density)
    }
}

/// `D_Ir` of the IR light config of a film colour (`sub_10020230`): colour negative (and
/// positive) 0, B&W and B&W C41 .08 (only colour negative is scanned with IR, run 6).
pub fn ir_density(film: FilmType) -> f64 {
    match film {
        FilmType::Negative | FilmType::Positive | FilmType::Ecn2 => 0.0,
        FilmType::Bw | FilmType::BwC41 => 0.08,
    }
}

/// What the run reports besides the packets.
#[derive(Debug, Clone)]
pub enum Progress<'a> {
    /// The guide-threshold step finished (applied or skipped).
    Guide(&'a dxdiag::Guide),
    /// Lamp temperature ready after this many ticks.
    Ready(u64),
    Dark(darkcal::Progress<'a>),
    Current(&'a CurrentPass),
    Duty(&'a DutyPass),
    /// A round ended with these channels short of light (bit 0 = R); new currents and gains.
    Bump {
        flags: u8,
        currents: [u32; CHANNELS],
        gains: [u32; CHANNELS],
    },
    Bright,
}

/// Result of an LED calibration whose clean-up (LEDs off) and final probe succeeded.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// The guide-threshold step (always present once the init succeeded and the step ran).
    pub guide: Option<dxdiag::Guide>,
    /// The stage-5 part (offsets, dark tables, counters, `stopped`).
    pub dark: darkcal::Outcome,
    pub ready_ticks: u64,
    pub current_passes: Vec<CurrentPass>,
    pub duty_passes: Vec<DutyPass>,
    /// The light config as TLB would store it: `Current_R/G/B`, `Gain_R/G/B`,
    /// `DutyCycleOpenGate_R/G/B`, and (only if the last duty search raised no flag)
    /// `DutyCycle_R/G/B`.
    pub currents: [u32; CHANNELS],
    pub gains: [u32; CHANNELS],
    pub open_gate: [f64; CHANNELS],
    pub film: Option<[f64; CHANNELS]>,
    /// The duty search ended without flags.
    pub converged: bool,
    /// TLB's failure (gain limit) or our bound.
    pub failed: Option<String>,
    /// `CiScanner+0x390`: a gain ≥ 0x33.
    pub high_gain: bool,
    /// Per scan pixel, 16.16 gain (0x10000 = 1.0) to 64000 counts per line, R, G, B; empty if
    /// not reached.
    pub bright: [Vec<u32>; CHANNELS],
    /// Black-level leak ratio × 65536 (fixed-pattern config +0x40/+0x44/+0x48).
    pub leak: [u32; CHANNELS],
    /// Lamp state at the end (before the LED-off packet).
    pub lamp: Lamp,
    /// The film colour whose light config the corrections use (positive: colour negative's).
    pub film_type: FilmType,
    /// Its densities R, G, B ([`FilmType::density`]): the duty caps and the film duties.
    pub density: [f64; CHANNELS],
    /// The scan sets this to the entry's captured DX start word ([`scan::dx_word`]); the
    /// corrections then begin with the PicL 0x91 the original sends there (run 5). `led-cal`
    /// leaves it `None`.
    pub dx_word: Option<u16>,
    /// The 0x91 was sent.
    pub dx_started: bool,
    /// The IR lane, for an IR entry (`dark.entry.ir`): its current, duties and tables.
    pub ir: Option<Ir>,
}

impl Outcome {
    /// Corrections for `film`'s light config: its densities and duty caps.
    pub fn with_film(mut self, film: FilmType) -> Outcome {
        self.film_type = film;
        self.density = film.density();
        self.open_gate = caps_for(self.density);
        if self.ir.is_some() {
            self.ir = Some(Ir::new(ir_density(film)));
        }
        self
    }

    /// The IR lane's current and the given IR duty, for [`lamp_on_lanes`] (`None` without IR).
    pub fn ir_lane(&self, duty: impl Fn(&Ir) -> f64) -> Option<(u32, f64)> {
        self.ir.as_ref().map(|i| (i.current, duty(i)))
    }

    pub(super) fn new(model: Model, entry: darkcal::Entry) -> Outcome {
        Outcome {
            film_type: FilmType::Negative,
            density: DENSITY,
            guide: None,
            dark: darkcal::Outcome::new(model, entry),
            ready_ticks: 0,
            current_passes: Vec::new(),
            duty_passes: Vec::new(),
            currents: [1; CHANNELS],
            gains: [GAIN_START; CHANNELS],
            open_gate: caps(),
            film: None,
            converged: false,
            failed: None,
            high_gain: false,
            bright: Default::default(),
            leak: [0; CHANNELS],
            lamp: Lamp::default(),
            dx_word: None,
            dx_started: false,
            ir: entry.ir.then(|| Ir::new(ir_density(FilmType::Negative))),
        }
    }
    pub fn model(&self) -> Model {
        self.dark.model
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LedError<E: std::error::Error + 'static, D: std::error::Error + 'static> {
    /// The stage-2 init failed; nothing else was sent, the LEDs were never enabled.
    #[error("stage-2 init: {0}")]
    Init(ProbeError<E>),
    /// A command failed; the LEDs were switched off and the clean-up ran afterwards.
    #[error(
        "{0} (afterwards: LEDs off, 0x80 = 0 acknowledged; EP6 transfers cancelled, acquire off, FIFOs reset)"
    )]
    Command(ProbeError<E>),
    /// EP 0x86 failed; the LEDs were switched off and the clean-up ran afterwards.
    #[error(
        "EP 0x86: {0} (afterwards: LEDs off, 0x80 = 0 acknowledged; EP6 transfers cancelled, acquire off, FIFOs reset)"
    )]
    Data(D),
    /// The LED-off packet failed.
    #[error("LED OFF FAILED: {err}{main}; power-cycle the scanner now")]
    LedOff { main: String, err: String },
    /// The LEDs are off but the rest of the clean-up failed.
    #[error("CLEAN-UP FAILED (LEDs are off): {err}{main}; power-cycle the scanner")]
    Cleanup { main: String, err: String },
    /// Everything ran and was cleaned up, but the final poll tick or probe failed.
    #[error("final poll/probe: {0}")]
    Probe(ProbeError<E>),
}

/// Brightest scan pixel per visible plane and of the IR plane (0 without IR).
type Maxima = ([u32; CHANNELS], u32);

/// Shared state of one run's body.
struct Ctx<'a, R, T, P, S> {
    model: Model,
    report: &'a mut R,
    on_tick: &'a mut T,
    progress: &'a mut P,
    stop: &'a mut S,
    n_tick: u64,
}

impl<R, T, P, S> Ctx<'_, R, T, P, S>
where
    R: FnMut(&Step),
    T: FnMut(&Tick),
    P: FnMut(Progress),
    S: FnMut() -> bool,
{
    /// Flush and read [`OFFSET_LINES`] lines; brightest 32-line average of the scan pixels.
    fn maxima<C: Channel, D: DataChannel>(
        &mut self,
        ch: &mut C,
        data: &mut D,
        out: &mut Outcome,
    ) -> Result<Option<Maxima>, BodyErr<C, D>> {
        let Some(sums) = sum_lines(
            ch,
            data,
            self.model,
            OFFSET_LINES,
            &mut self.n_tick,
            self.report,
            self.on_tick,
            &mut out.dark,
        )?
        else {
            return Ok(None);
        };
        let (np, first) = (out.dark.entry.pixels(), out.dark.entry.image_first());
        let plane_max = |c: usize| {
            sums.get(c * np + first..(c + 1) * np)
                .map(|s| s.iter().map(|s| s / OFFSET_LINES as u32).max().unwrap_or(0))
                .unwrap_or(0)
        };
        // The IR plane (plane 3) exists only while the IR mode is on.
        Ok(Some((std::array::from_fn(plane_max), plane_max(CHANNELS))))
    }

    fn stopped(&mut self, out: &mut Outcome) -> bool {
        if (self.stop)() {
            out.dark.stopped = Some("stop requested".into());
            true
        } else {
            false
        }
    }

    fn lamp_on<C: Channel>(
        &mut self,
        ch: &mut C,
        out: &mut Outcome,
        duties: [f64; CHANNELS],
    ) -> Result<(), ProbeError<C::Error>> {
        let ir = out.ir_lane(|i| i.open_gate);
        self.lamp_on_ir(ch, out, duties, ir)
    }

    /// `bDrvLampOn(1, IR flag, ...)` with the visible lane on and the IR lane as given.
    fn lamp_on_ir<C: Channel>(
        &mut self,
        ch: &mut C,
        out: &mut Outcome,
        duties: [f64; CHANNELS],
        ir: Option<(u32, f64)>,
    ) -> Result<(), ProbeError<C::Error>> {
        let cur = out.currents;
        let exact = out.dark.entry.exact_period(self.model);
        lamp_on_lanes(ch, self.model, exact, &mut out.lamp, true, cur, duties, ir, self.report)
    }

    /// `bLampTemperatureStable` 1002cf10: wait until lamp status bit1 / PicL flag 0x02 has been
    /// seen and one more lamp read followed. `false` (with `stopped` set) on a fault, a stop
    /// request or after [`READY_TICKS`].
    fn wait_ready<C: Channel>(
        &mut self,
        ch: &mut C,
        out: &mut Outcome,
    ) -> Result<bool, ProbeError<C::Error>> {
        let mut seen = false;
        for n in 1..=READY_TICKS {
            let t = tick(ch, self.model, n, self.report)?;
            (self.on_tick)(&t);
            if let Some(why) = fault(self.model, &t) {
                out.dark.stopped = Some(why);
                return Ok(false);
            }
            if seen {
                out.ready_ticks = n;
                (self.progress)(Progress::Ready(n));
                return Ok(true);
            }
            seen = t.reading.status & LAMP_STATUS_STABLE != 0
                || t.interrupts
                    .iter()
                    .any(|&(a, f)| a == self.model.pic_l() && f & 0x02 != 0);
            if self.stopped(out) {
                return Ok(false);
            }
            ch.delay(READY_INTERVAL_MS);
        }
        out.dark.stopped =
            Some("lamp temperature not ready after 300 s (TLB: EC_LampWarmUpFailure)".into());
        Ok(false)
    }

    /// `bCalibrateFindLedCurrent` 1001e7b0. `false` if the run stopped.
    fn find_current<C: Channel, D: DataChannel>(
        &mut self,
        ch: &mut C,
        data: &mut D,
        out: &mut Outcome,
    ) -> Result<bool, BodyErr<C, D>> {
        let (max, max_ir) = ceilings(self.model, out.ir.is_some());
        let caps = caps_for(out.density);
        self.lamp_on(ch, out, out.open_gate)
            .map_err(BodyError::Cmd)?;
        let mut state = [0u8; CHANNELS];
        // The IR lane (1001e9b0-1001e9e0): done (2) from the start without IR; with IR it stops
        // when its brightest scan pixel exceeds 0x9C40 or at its ceiling.
        let mut ir_state = if out.ir.is_some() { 0u8 } else { 2 };
        for n in 1..=MAX_CURRENT_PASSES {
            if self.stopped(out) {
                return Ok(false);
            }
            let Some((m, m_ir)) = self.maxima(ch, data, out)? else {
                return Ok(false);
            };
            let mut pass = CurrentPass {
                n,
                currents: out.lamp.currents,
                on_times: out.lamp.on_times,
                maxima: m,
                states: state,
                ir: out.ir.as_ref().map(|_| IrPass {
                    current: out.lamp.ir.current,
                    duty: out.lamp.ir.duty,
                    on_time: out.lamp.ir.on_time,
                    max: m_ir,
                    state: ir_state,
                    done: false,
                    next: out.lamp.ir.duty,
                }),
            };
            if let Some(ir) = out.ir.as_mut().filter(|_| ir_state == 0) {
                if m_ir <= IR_SATURATION && ir.current < max_ir {
                    ir.current += 1;
                } else {
                    ir_state = 2;
                }
            }
            if let Some(p) = pass.ir.as_mut() {
                p.state = ir_state;
            }
            for c in 0..CHANNELS {
                if state[c] != 0 {
                    continue;
                }
                if m[c] > SATURATION[c] {
                    state[c] = 2;
                } else if out.currents[c] < max[c] {
                    out.currents[c] += 1;
                } else {
                    state[c] = 1;
                }
            }
            pass.states = state;
            out.current_passes.push(pass);
            (self.progress)(Progress::Current(
                out.current_passes.last().expect("pushed"),
            ));
            if state.iter().all(|s| *s != 0) && ir_state != 0 {
                out.open_gate = std::array::from_fn(|c| back_off(out.currents[c], caps[c]));
                if let Some(ir) = out.ir.as_mut() {
                    ir.open_gate = back_off(ir.current, ir.cap());
                }
                self.lamp_on(ch, out, out.open_gate)
                    .map_err(BodyError::Cmd)?;
                return Ok(true);
            }
            self.lamp_on(ch, out, out.open_gate)
                .map_err(BodyError::Cmd)?;
        }
        out.failed = Some(format!(
            "LED current search not finished after {MAX_CURRENT_PASSES} passes (our bound)"
        ));
        Ok(false)
    }

    /// `bCalibrateFindLedDutyCycle` 1001ec90: the flags of channels short of light, `None` if
    /// the run stopped.
    fn find_duty<C: Channel, D: DataChannel>(
        &mut self,
        ch: &mut C,
        data: &mut D,
        out: &mut Outcome,
        round: usize,
    ) -> Result<Option<u8>, BodyErr<C, D>> {
        let caps = caps_for(out.density);
        let mut duty = out.open_gate;
        let mut done = [false; CHANNELS];
        // On-times of the last two not-yet-done passes: a repeat ends the channel.
        let mut hist = [[0u16; 2]; CHANNELS];
        let mut confirm = CONFIRM;
        let mut flags = 0u8;
        // The IR lane (1001f02c-1001f0d0): done from the start without IR.
        let ir_cap = out.ir.as_ref().map_or(1.0, Ir::cap);
        let mut ir_duty = out.ir.as_ref().map_or(0.0, |i| i.open_gate);
        let mut ir_done = out.ir.is_none();
        let mut ir_hist = [0u16; 2];
        let mut ir_max = 0u32;
        for n in 1..=DUTY_PASSES {
            let Some((m, m_ir)) = self.maxima(ch, data, out)? else {
                return Ok(None);
            };
            let mut pass = DutyPass {
                round,
                n,
                currents: out.lamp.currents,
                gains: out.gains,
                duties: out.lamp.duties,
                on_times: out.lamp.on_times,
                maxima: m,
                done,
                next: duty,
                ir: None,
            };
            if out.ir.is_some() {
                ir_max = m_ir;
                let on = out.lamp.ir.on_time;
                if !ir_done {
                    if IR_ACCEPT.contains(&m_ir)
                        || ir_duty > 1.0
                        || on == ir_hist[0]
                        || on == ir_hist[1]
                    {
                        ir_done = true;
                    } else if m_ir == 0 {
                        ir_duty += ir_duty;
                    } else {
                        ir_duty = ir_duty / m_ir as f64 * IR_TARGET;
                    }
                    ir_hist = [on, ir_hist[0]];
                } else {
                    ir_duty = ir_duty / m_ir as f64 * IR_TARGET;
                }
                if ir_cap < ir_duty {
                    ir_done = true;
                    ir_duty = ir_cap + 0.001;
                }
                pass.ir = Some(IrPass {
                    current: out.lamp.ir.current,
                    duty: out.lamp.ir.duty,
                    on_time: on,
                    max: m_ir,
                    state: 0,
                    done: ir_done,
                    next: ir_duty,
                });
            }
            for c in 0..CHANNELS {
                let on = out.lamp.on_times[c];
                if !done[c] {
                    if ACCEPT.contains(&m[c])
                        || duty[c] > 1.0
                        || on == hist[c][0]
                        || on == hist[c][1]
                    {
                        done[c] = true;
                    } else if m[c] == 0 {
                        duty[c] += duty[c];
                    } else {
                        duty[c] = duty[c] / m[c] as f64 * TARGET;
                    }
                    hist[c] = [on, hist[c][0]];
                } else {
                    duty[c] = duty[c] / m[c] as f64 * TARGET;
                }
                if caps[c] < duty[c] {
                    done[c] = true;
                    duty[c] = caps[c] + 0.001;
                }
            }
            pass.done = done;
            pass.next = duty;
            out.duty_passes.push(pass);
            (self.progress)(Progress::Duty(out.duty_passes.last().expect("pushed")));
            if self.stopped(out) {
                return Ok(None);
            }
            if done.iter().all(|d| *d) && ir_done {
                for c in 0..CHANNELS {
                    if caps[c] < duty[c] {
                        flags |= 1 << c;
                    }
                }
                // IR is flagged only when its maximum is also below 10 000 (1001f0c5).
                if out.ir.is_some() && ir_cap < ir_duty && ir_max < IR_FLAG_BELOW {
                    flags |= 8;
                }
                if flags != 0 {
                    break;
                }
                confirm -= 1;
                if confirm < 1 {
                    break;
                }
                ch.delay(CONFIRM_WAIT_MS);
            }
            let ir = out.ir_lane(|_| ir_duty);
            self.lamp_on_ir(ch, out, duty, ir).map_err(BodyError::Cmd)?;
        }
        if let Some(ir) = out.ir.as_mut() {
            ir.open_gate = ir_duty.min(ir_cap);
            ir.max = ir_max;
            if flags == 0 {
                ir.film = Some((ir.open_gate * 10f64.powf(ir.density)).min(1.0));
            }
        }
        // Our pass bound ran out before every channel finished: that is not convergence
        // (hardware 2026-12-05: all channels still saturated after 32 passes).
        if !done.iter().all(|d| *d) || !ir_done {
            out.failed = Some(format!(
                "duty round {round}: NOT converged, channels still searching after {DUTY_PASSES} passes (our bound); maxima {:?}",
                out.duty_passes.last().map(|p| p.maxima)
            ));
            return Ok(None);
        }
        for c in 0..CHANNELS {
            if caps[c] < duty[c] {
                duty[c] = caps[c];
            }
        }
        out.open_gate = duty;
        if flags == 0 {
            out.film = Some(film_duties(duty, out.density));
        }
        Ok(Some(flags))
    }

    /// `bCalibrateFixedPatternBright` 1001f550 (UseFixedPatternCorrection on): 128 lines summed;
    /// per scan pixel `(125 << 32) / (bright − dark − bright_black + dark_black)`, clamped to
    /// [`BRIGHT_LIMIT`] (0 for a zero denominator); the black-level leak ratios.
    fn bright<C: Channel, D: DataChannel>(
        &mut self,
        ch: &mut C,
        data: &mut D,
        out: &mut Outcome,
    ) -> Result<(), BodyErr<C, D>> {
        let (Some(db), Some(ds)) = (out.dark.black_sum_mean, out.dark.image_sum_mean) else {
            return Ok(());
        };
        let (np, first) = (out.dark.entry.pixels(), out.dark.entry.image_first());
        let planes = if out.dark.ir_mode { CHANNELS + 1 } else { CHANNELS };
        if out.dark.dark_sums.len() != planes * np {
            return Ok(());
        }
        let Some(sums) = sum_lines(
            ch,
            data,
            self.model,
            FP_LINES,
            &mut self.n_tick,
            self.report,
            self.on_tick,
            &mut out.dark,
        )?
        else {
            return Ok(());
        };
        for c in 0..CHANNELS {
            let b = &sums[c * np..(c + 1) * np];
            let d = &out.dark.dark_sums[c * np..(c + 1) * np];
            let bb = mean(b, 0, out.dark.entry.black_pixels(), 1);
            let bs = mean(b, first, np, 1);
            out.leak[c] = if ds[c] < bs {
                let r = (bb as i64 - db[c] as i64) * 0x10000 / (bs - ds[c]) as i64;
                if (1..=LEAK_MAX).contains(&r) {
                    r as u32
                } else {
                    0
                }
            } else {
                0
            };
            out.bright[c] = (first..np)
                .map(|p| {
                    let v = b[p].wrapping_sub(d[p]).wrapping_sub(bb).wrapping_add(db[c]);
                    if v == 0 {
                        0
                    } else {
                        ((125u64 << 32) / v as u64).min(BRIGHT_LIMIT as u64) as u32
                    }
                })
                .collect();
        }
        debug_assert!(out.bright.iter().all(|t| t.len() == np - first));
        // With IR, TLB builds the IR plane's table the same way (1001f6xx, `+0x378` branches)
        // from the IR plane's sums and its dark means.
        if let (Some(ir), Some(db)) = (out.ir.as_mut(), out.dark.ir_black_sum_mean) {
            let c = CHANNELS;
            let b = &sums[c * np..(c + 1) * np];
            let d = &out.dark.dark_sums[c * np..(c + 1) * np];
            let bb = mean(b, 0, out.dark.entry.black_pixels(), 1);
            ir.bright = (first..np)
                .map(|p| {
                    let v = b[p].wrapping_sub(d[p]).wrapping_sub(bb).wrapping_add(db);
                    if v == 0 {
                        0
                    } else {
                        ((125u64 << 32) / v as u64).min(BRIGHT_LIMIT as u64) as u32
                    }
                })
                .collect();
        }
        // Our check, not TLB's (TLB does not re-check channels already done): a channel whose
        // brightest raw 128-line average (dark level included) is near the ADC's full scale was
        // clipped, so its table is wrong (hardware 2026-12-06: R at 65534, flat table, leak 153).
        let saturated: Vec<&str> = (0..CHANNELS)
            .filter(|&c| {
                let b = &sums[c * np..(c + 1) * np];
                b[first..np]
                    .iter()
                    .any(|&s| s / FP_LINES as u32 >= CLIP_LEVEL)
            })
            .map(|c| ["R", "G", "B"][c])
            .collect();
        if !saturated.is_empty() {
            out.converged = false;
            out.bright = Default::default();
            out.failed = Some(format!(
                "bright pass: {} saturated (128-line average above the saturation level); tables not usable",
                saturated.join("/")
            ));
            return Ok(());
        }
        (self.progress)(Progress::Bright);
        Ok(())
    }

    /// `bCalibrateFixedPatternIrLag` 1001fb80: `bDrvLampOn` with the visible lane off and the IR
    /// lane on, the light config's currents and film duties (run 6, 63.28 s: `80 02`, then the
    /// scan's `82` in all fields, no `81`), 128 lines averaged, then per visible plane the scan
    /// pixels' averages (low 16 bits) shifted so the minimum is 300. Leaves the LEDs so.
    fn ir_lag<C: Channel, D: DataChannel>(
        &mut self,
        ch: &mut C,
        data: &mut D,
        out: &mut Outcome,
    ) -> Result<(), BodyErr<C, D>> {
        let (Some(film), Some(ir_film)) = (out.film, out.ir.as_ref().and_then(|i| i.film)) else {
            return Ok(());
        };
        let ir = out.ir_lane(|_| ir_film);
        let (cur, exact) = (out.currents, out.dark.entry.exact_period(self.model));
        lamp_on_lanes(ch, self.model, exact, &mut out.lamp, false, cur, film, ir, self.report)
            .map_err(BodyError::Cmd)?;
        let Some(sums) = sum_lines(
            ch,
            data,
            self.model,
            FP_LINES,
            &mut self.n_tick,
            self.report,
            self.on_tick,
            &mut out.dark,
        )?
        else {
            return Ok(());
        };
        let (np, first) = (out.dark.entry.pixels(), out.dark.entry.image_first());
        let lag: [Vec<u16>; CHANNELS] = std::array::from_fn(|c| {
            let avg: Vec<u32> = sums[c * np + first..(c + 1) * np]
                .iter()
                .map(|s| s / FP_LINES as u32)
                .collect();
            let min = avg.iter().copied().min().unwrap_or(0xFFFF).min(0xFFFF) as u16;
            avg.iter()
                .map(|&a| (a as u16).wrapping_add(300).wrapping_sub(min))
                .collect()
        });
        if let Some(i) = out.ir.as_mut() {
            i.lag = lag;
        }
        Ok(())
    }

    /// From the lamp-ready wait to the bright pass. Leaves the LEDs as they are.
    fn body<C: Channel, D: DataChannel>(
        &mut self,
        ch: &mut C,
        data: &mut D,
        started: &mut bool,
        out: &mut Outcome,
    ) -> Result<(), BodyErr<C, D>> {
        if !self.wait_ready(ch, out).map_err(BodyError::Cmd)? {
            return Ok(());
        }
        let progress = &mut *self.progress;
        darkcal::body(
            ch,
            data,
            self.model,
            started,
            self.report,
            self.on_tick,
            &mut |p| progress(Progress::Dark(p)),
            &mut out.dark,
        )?;
        if out.dark.stopped.is_some() || out.dark.dark_sums.is_empty() || self.stopped(out) {
            return Ok(());
        }
        // Full-correction path: currents 1, open-gate duties = the caps, then the search.
        if !self.find_current(ch, data, out)? {
            return Ok(());
        }
        // Light config gains = 13 (the AFE already has 13 from the dark search; no packet).
        let (max, max_ir) = ceilings(self.model, out.ir.is_some());
        let caps = caps_for(out.density);
        let mut afe = [GAIN_START; CHANNELS];
        for round in 1..=MAX_ROUNDS {
            let Some(flags) = self.find_duty(ch, data, out, round)? else {
                return Ok(());
            };
            if flags == 0 {
                out.converged = true;
                out.high_gain = out.gains.iter().any(|g| *g >= HIGH_GAIN);
                self.bright(ch, data, out)?;
                // bCalibrateLEDs 100213xx: with IR, the IR-lag pass follows the bright pass.
                if out.ir.is_some() && out.converged && out.dark.stopped.is_none() {
                    self.ir_lag(ch, data, out)?;
                }
                return Ok(());
            }
            // IR short of light (flag 8): current + 1, or TLB's error 0xDA "Ir" at its ceiling;
            // the IR open-gate duty then backs off (sub_1001e020 with its IR argument).
            if flags & 8 != 0 {
                if let Some(ir) = out.ir.as_mut() {
                    if ir.current >= max_ir {
                        out.failed = Some(format!(
                            "Ir: not enough light at current {} (TLB: bCalibrateLEDs error 0xDA)",
                            ir.current
                        ));
                        return Ok(());
                    }
                    ir.current += 1;
                    ir.open_gate = back_off(ir.current, ir.cap());
                }
            }
            let mut raised = false;
            for c in 0..CHANNELS {
                if flags & (1 << c) == 0 {
                    continue;
                }
                if out.currents[c] < max[c] {
                    out.gains[c] = GAIN_START;
                    out.currents[c] += 1;
                    raised = true;
                } else if out.gains[c] > GAIN_FAIL_ABOVE {
                    out.failed = Some(format!(
                        "{}: not enough light at current {} and gain {} (TLB: bCalibrateLEDs error 0xDA)",
                        NAMES[c], out.currents[c], out.gains[c]
                    ));
                    return Ok(());
                } else {
                    out.gains[c] += 1;
                }
            }
            (self.progress)(Progress::Bump {
                flags,
                currents: out.currents,
                gains: out.gains,
            });
            for c in 0..CHANNELS {
                if afe[c] != out.gains[c] {
                    let r = gain_request(self.model, c, out.gains[c]);
                    write(ch, self.model, &r, self.report).map_err(BodyError::Cmd)?;
                    afe[c] = out.gains[c];
                }
            }
            if raised {
                out.open_gate = std::array::from_fn(|c| back_off(out.currents[c], caps[c]));
            }
        }
        out.failed = Some(format!(
            "duty search not converged after {MAX_ROUNDS} rounds (our bound)"
        ));
        Ok(())
    }
}

/// The LED calibration: stage-2 init (with its probe), TLB's lamp-ready wait, the stage-5 dark
/// calibration (set-up, data flow, offset search, fixed-pattern dark), then the LED current
/// search, the duty-cycle rounds and the bright pass. Then, always: LEDs off (0x80 = 0), EP6
/// transfers cancelled, acquire off, FPGA reg 4 = 0x3E, ResetFifos; one poll tick and the
/// stage-1 probe. `stop` is checked once per pass (and per ready tick).
///
/// `entry` is the resolution entry with the unit's EEPROM Offset: `led-cal` runs at Base 8
/// ([`darkcal::Entry::base8`]), the scan at Base 16 ([`darkcal::Entry::base16`]).
pub fn run_at<C: Channel, D: DataChannel>(
    ch: &mut C,
    data: &mut D,
    entry: darkcal::Entry,
    mut report: impl FnMut(&Step),
    mut on_tick: impl FnMut(&Tick),
    mut progress: impl FnMut(Progress),
    mut stop: impl FnMut() -> bool,
) -> Result<Outcome, LedError<C::Error, D::Error>> {
    let model = init::run(ch, &mut report).map_err(LedError::Init)?;
    let mut out = Outcome::new(model, entry);
    let mut started = false;
    let main = calibrate(
        ch,
        data,
        &mut report,
        &mut on_tick,
        &mut progress,
        &mut stop,
        &mut started,
        &mut out,
    );
    let report = &mut report;
    let main_text = match &main {
        Ok(()) => String::new(),
        Err(e) => format!(" (after: {e})"),
    };
    // LEDs off first, on every path: currents 0, on-times 0, 0x80 = 0, confirmed by lamp
    // status bit 4 (sent even if a cache would say off).
    if let Err(e) = switch_off(ch, model, report) {
        return Err(LedError::LedOff {
            main: main_text,
            err: e.to_string(),
        });
    }
    out.lamp.off();
    let mut clean = Vec::new();
    if started {
        if let Err(e) = data.stop() {
            clean.push(format!("EP 0x86 cancel: {e}"));
        }
    }
    // TLB leaves the calibration window in place; so do we.
    let tail = std::iter::once(&CAPTURE[idx(model)][ACQUIRE_OFF]).chain(reset_fifos(model));
    for r in tail {
        if let Err(e) = write(ch, model, r, report) {
            clean.push(e.to_string());
            break;
        }
    }
    if !clean.is_empty() {
        return Err(LedError::Cleanup {
            main: main_text,
            err: clean.join("; "),
        });
    }
    match main {
        Err(BodyError::Cmd(e)) => return Err(LedError::Command(e)),
        Err(BodyError::Data(e)) => return Err(LedError::Data(e)),
        Ok(()) => {}
    }
    let t = tick(ch, model, 0, report).map_err(LedError::Probe)?;
    on_tick(&t);
    run_with(ch, report).map_err(LedError::Probe)?;
    Ok(out)
}

/// Everything of the LED calibration after the stage-2 init and before its clean-up, at the
/// resolution entry of `out` (`out.dark.entry`): the guide-threshold step, TLB's `bInit3` /
/// `bDrvInitCcd` set-up exactly as captured (lamp enable pulse with the currents at 0, window,
/// AFE, motor stop), the lamp-ready wait, the dark calibration, the current search, the duty
/// rounds and the bright pass. Leaves the LEDs as they are and the data flow running
/// (`started` is set once EP6 transfers are queued): the caller switches the LEDs off and
/// cleans up on every path.
#[allow(clippy::too_many_arguments)]
pub(super) fn calibrate<C: Channel, D: DataChannel>(
    ch: &mut C,
    data: &mut D,
    report: &mut impl FnMut(&Step),
    on_tick: &mut impl FnMut(&Tick),
    progress: &mut impl FnMut(Progress),
    stop: &mut impl FnMut() -> bool,
    started: &mut bool,
    out: &mut Outcome,
) -> Result<(), BodyErr<C, D>> {
    let model = out.model();
    // Guide thresholds first: LEDs off, gate empty.
    let g = dxdiag::set_thresholds(ch, model, report).map_err(BodyError::Cmd)?;
    progress(Progress::Guide(&g));
    out.guide = Some(g);
    for r in &SETUP[idx(model)] {
        write(ch, model, r, report).map_err(BodyError::Cmd)?;
    }
    // Run 5: the DX session start comes right before the corrections' window writes. Only a
    // scan asks for it, and only with a captured word.
    if let Some(w) = out.dx_word {
        write(ch, model, &super::scan::dx_start_request(model, w), report)
            .map_err(BodyError::Cmd)?;
        out.dx_started = true;
    }
    let mut ctx = Ctx {
        model,
        report,
        on_tick,
        progress,
        stop,
        n_tick: 0,
    };
    ctx.body(ch, data, started, out)
}

/// One line of the planned sequence (for the dry run).
#[derive(Debug, Clone, Copy)]
pub enum Planned {
    /// Stage-2 init.
    Init(Model),
    /// The guide-threshold step (`dxdiag::set_thresholds`), before the set-up.
    Guide,
    /// `bLampTemperatureStable`: poll ticks every 250 ms until ready.
    Ready,
    /// A stage-5 step (`darkcal::plan` from its set-up to the second fixed-pattern pass).
    Dark(darkcal::Planned),
    /// The current search, the duty rounds, the bright pass.
    CurrentSearch,
    DutyRounds,
    Bright,
    /// LEDs off.
    Write(&'static Request),
    /// The 0x83 reads that confirm the LEDs are off (at most 10, 100 ms apart, bit 4 set).
    OffCheck(&'static Request),
    StopData,
    Tick,
    Probe(Model),
}

/// The sequence for one model, as the dry run prints it.
pub fn plan(model: Model) -> Vec<Planned> {
    let mut v = vec![Planned::Init(model), Planned::Guide];
    v.extend(SETUP[idx(model)].iter().map(Planned::Write));
    v.push(Planned::Ready);
    v.extend(darkcal::body_plan(model).into_iter().map(Planned::Dark));
    v.push(Planned::CurrentSearch);
    v.push(Planned::DutyRounds);
    v.push(Planned::Bright);
    v.extend(LAMP_OFF[idx(model)].iter().map(Planned::Write));
    v.push(Planned::OffCheck(&PIC_READS[idx(model)][4]));
    v.push(Planned::StopData);
    v.push(Planned::Write(&CAPTURE[idx(model)][ACQUIRE_OFF]));
    v.extend(reset_fifos(model).iter().map(Planned::Write));
    v.push(Planned::Tick);
    v.push(Planned::Probe(model));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::capture::TRANSFER_BYTES;
    use crate::session::darkcal::{CAL_PIXELS, IMAGE_FIRST, IMAGE_PIXELS};
    use crate::session::init::{BOOTLOADER_ADDRS, FORBIDDEN_CMDS, ack_request};
    use crate::session::{FX2, hex};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::Duration;

    /// `led-cal` at this unit's Base-8 entry (EEPROM Offset 82).
    fn run<C: Channel, D: DataChannel>(
        ch: &mut C,
        data: &mut D,
        report: impl FnMut(&Step),
        on_tick: impl FnMut(&Tick),
        progress: impl FnMut(Progress),
        stop: impl FnMut() -> bool,
    ) -> Result<Outcome, LedError<C::Error, D::Error>> {
        run_at(ch, data, darkcal::Entry::BASE8, report, on_tick, progress, stop)
    }

    #[derive(Debug, thiserror::Error)]
    #[error("model")]
    struct ModelErr;

    /// What the simulated scanner has been told: AFE offsets/gains, LED enable, currents and
    /// on-times (R, G, B).
    #[derive(Default)]
    struct Hw {
        offset: [i32; CHANNELS],
        gain: [u16; CHANNELS],
        enabled: bool,
        current: [u32; CHANNELS],
        on: [u16; CHANNELS],
    }
    type Shared = Rc<RefCell<Hw>>;

    /// F-135 Plus command side: every write acked, a warm idle lamp (status 0x12: stable).
    /// `fail_82`: the n-th 0x82 write fails (1-based).
    struct Scanner {
        hw: Shared,
        next: Vec<u8>,
        sent: Vec<Vec<u8>>,
        n82: usize,
        fail_82: Option<usize>,
    }

    impl Channel for Scanner {
        type Error = ModelErr;
        fn send(&mut self, p: &Packet) -> Result<(), ModelErr> {
            let b = p.bytes().to_vec();
            let a = b[2];
            self.sent.push(b.clone());
            if b[0] == 2 && a == 0x40 && b[4] == 0x82 {
                self.n82 += 1;
                if Some(self.n82) == self.fail_82 {
                    return Err(ModelErr);
                }
            }
            {
                let mut hw = self.hw.borrow_mut();
                let w = |i: usize| u16::from_le_bytes([b[5 + 2 * i], b[6 + 2 * i]]);
                match (b[0], a, b.get(4).copied().unwrap_or(0)) {
                    (2, 0x44, 0x84) if (5..=7).contains(&b[5]) => {
                        let v = u16::from_le_bytes([b[6], b[7]]);
                        let m = (v & 0xFF) as i32;
                        hw.offset[(b[5] - 5) as usize] = if v & 0x100 != 0 { -m } else { m };
                    }
                    (2, 0x44, 0x84) if (2..=4).contains(&b[5]) => {
                        hw.gain[(b[5] - 2) as usize] = u16::from_le_bytes([b[6], b[7]])
                    }
                    (2, 0x40, 0x80) => hw.enabled = b[5] & 1 != 0,
                    (2, 0x40, 0x81) => hw.current = [b[7], b[9], b[5]].map(u32::from),
                    (2, 0x40, 0x82) => hw.on = [w(2), w(4), w(0)],
                    _ => {}
                }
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
                        // guide step: every EEPROM byte 0xE6; empty-gate readings 164/174
                        (0x40, 0x07) => d[0] = 0xE6,
                        (0x40, 0x93) => d.copy_from_slice(&[164, 140, 174, 141]),
                        (0x44, 0x07) => d.copy_from_slice(b"\x10\x06\x05\x00\x0012345\x00\x00"),
                        (FX2, 0x03) => d.copy_from_slice(&[0x0F, 0x03]),
                        (0x40, 0x83) => {
                            // bit 4: all LED currents zero
                            d[0] = 0x02
                                | if self.hw.borrow().current == [0; 3] {
                                    0x10
                                } else {
                                    0
                                };
                        }
                        (0x40, 0x84) => d.copy_from_slice(&[0x80, 0x02]),
                        (0x40, 0x88) => d.copy_from_slice(&[0x82, 0x02, 0x09, 0x02]),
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
        fn receive(&mut self) -> Result<Vec<u8>, ModelErr> {
            Ok(std::mem::take(&mut self.next))
        }
        fn delay(&mut self, _ms: u64) {}
    }

    /// AD9826 PGA gain for a code (data sheet law; `sub_100201d0` is its inverse).
    fn pga(code: u16) -> f64 {
        6.0 / (1.0 + 5.0 * (63.0 - code as f64) / 63.0)
    }

    /// Simulated sensor: dark = 300 + 40 × (offset − 10) clipped at 0; light (scan pixels only)
    /// = k × current × on-time × gain/gain(13) × (1 + 0.2 % × (p mod 4)); clipped to 65534;
    /// LSB clear except the marker on R0.
    struct Data {
        hw: Shared,
        k: [f64; CHANNELS],
        sample: usize,
        /// From this sample on, R gives 50 % more light (the R wobble seen on hardware).
        boost_from: usize,
    }

    impl Data {
        fn level(&self, c: usize, p: usize) -> u16 {
            let boost = if c == 0 && self.sample >= self.boost_from {
                1.5
            } else {
                1.0
            };
            let hw = self.hw.borrow();
            let dark = (300 + 40 * (hw.offset[c] - 10)).max(0) as f64;
            let light = if hw.enabled && p >= IMAGE_FIRST {
                self.k[c]
                    * hw.current[c] as f64
                    * hw.on[c] as f64
                    * (pga(hw.gain[c]) / pga(13))
                    * (1.0 + 0.002 * (p % 4) as f64)
                    * boost
            } else {
                0.0
            };
            ((dark + light).min(65534.0) as u16) & !1
        }
    }

    impl DataChannel for Data {
        type Error = ModelErr;
        fn start(&mut self, _len: usize, _depth: usize) -> Result<(), ModelErr> {
            Ok(())
        }
        fn next(&mut self, _t: Duration) -> Result<Option<Vec<u8>>, ModelErr> {
            let per_line = CAL_PIXELS * CHANNELS;
            let mut v = Vec::with_capacity(TRANSFER_BYTES);
            let mut cache: Vec<u16> = Vec::new();
            for _ in 0..TRANSFER_BYTES / 2 {
                let i = self.sample % per_line;
                if i == 0 || cache.is_empty() {
                    cache = (0..per_line)
                        .map(|j| self.level(j % CHANNELS, j / CHANNELS))
                        .collect();
                }
                let s = cache[i] | (i == 0) as u16;
                v.extend(s.to_le_bytes());
                self.sample += 1;
            }
            Ok(Some(v))
        }
        fn stop(&mut self) -> Result<(), ModelErr> {
            Ok(())
        }
    }

    fn rig(k: [f64; CHANNELS], fail_82: Option<usize>) -> (Scanner, Data) {
        let hw: Shared = Rc::default();
        (
            Scanner {
                hw: hw.clone(),
                next: vec![],
                sent: vec![],
                n82: 0,
                fail_82,
            },
            Data {
                hw,
                k,
                sample: 0,
                boost_from: usize::MAX,
            },
        )
    }

    fn packet(b: &[u8]) -> Packet {
        Packet::write(b[2], b[4], &b[5..])
    }

    /// Fixed allow-list (stages 1-5), the acknowledge, STATUS polls, or a range-checked
    /// run-time packet (offset, gain, currents, on-times).
    fn allowed(p: &[u8]) -> bool {
        let ack = ack_request(Model::Plus, 0x40, 0x22, 0x22).map(|r| r.packet);
        darkcal::allowed().any(|r| r.packet.bytes() == p)
            || ack.iter().any(|k| k.bytes() == p)
            || p == [3, 1, 0x40]
            || p == [3, 1, 0x44]
            || p == [3, 1, FX2]
            // the guide-threshold step: EEPROM reads, 0x93 / 0x90 / reg 2 reads, the one 0x95
            || (p[0] == WRITE && p[2] == 0x40 && p[4] == 0x0B && (2..=9).contains(&p[5]))
            || (p[0] == WRITE && p[2] == 0x40 && p[4] == 0x95 && p.len() == 13)
            || (p[0] == 1 && p[2] == 0x40 && [0x07, 0x93, 0x90, 0x02].contains(&p[4]))
            || (p[0] == WRITE
                && (darkcal::is_offset_packet(Model::Plus, &packet(p))
                    || is_gain_packet(Model::Plus, &packet(p))
                    || is_lamp_packet(Model::Plus, &packet(p))))
    }

    /// The whole calibration against a simulated LED/sensor: R runs out of current (limit 4)
    /// and gets gain bumps, G saturates at current 5, B at current 14; the duty search brings
    /// every channel's brightest pixel to TLB's target; the bright tables invert the light;
    /// every packet is allow-listed and the LEDs end off.
    #[test]
    fn calibration_converges() {
        // Light per unit on-time scaled for the 675 period (old on-times 1763/978/474 → now
        // 485/269/131 at the caps), so the first pass sees the same light as before.
        let (mut s, mut d) = rig([30.927, 50.9, 36.183], None);
        let out = run(&mut s, &mut d, |_| {}, |_| {}, |_| {}, || false).unwrap();
        assert_eq!(out.dark.stopped, None);
        assert_eq!(out.failed, None);
        assert!(out.converged && out.dark.search.converged());
        // The guide step ran first: EEPROM 0xE6 everywhere, empty readings 164/174 -> 144/153.
        let g = out.guide.as_ref().unwrap();
        assert_eq!(g.thresholds(), Some(([230, 230], [144, 153])));
        assert_eq!(g.confirmed, Some(true));
        let i95 = s.sent.iter().position(|p| p.len() > 4 && p[4] == 0x95).unwrap();
        let first_80 = s
            .sent
            .iter()
            .position(|p| p[0] == 2 && p[4] == 0x80)
            .unwrap();
        assert!(i95 < first_80, "thresholds are set before any lamp packet");
        // Current search: G saturated at 5, B at 14, R at its limit 4.
        let last = out.current_passes.last().unwrap();
        assert_eq!(last.states, [1, 2, 2]);
        assert_eq!(out.current_passes.len(), 14);
        assert_eq!(&out.currents[1..], &[5, 14]);
        assert_eq!(out.currents[0], 4);
        assert!(out.gains[0] > GAIN_START, "R needed gain bumps");
        assert_eq!(&out.gains[1..], &[GAIN_START, GAIN_START]);
        // The last duty pass measured every channel near the target.
        let p = out.duty_passes.last().unwrap();
        for c in 0..CHANNELS {
            let m = p.maxima[c] as f64;
            assert!((m - TARGET).abs() / TARGET < 0.02, "channel {c}: {m}");
            assert!(out.open_gate[c] <= caps()[c]);
        }
        let film = out.film.unwrap();
        assert!(film.iter().all(|f| *f > 0.0 && *f <= 1.0));
        // Bright tables: about 64000 / light per pixel in 16.16.
        for (c, t) in out.bright.iter().enumerate() {
            assert_eq!(t.len(), IMAGE_PIXELS);
            let g = t[0] as f64 / 65536.0;
            assert!((0.9..1.1).contains(&g), "channel {c}: gain {g}");
        }
        // Packets: allow-listed; LEDs on only between the dark part and the end; LED off is the
        // first clean-up write, before acquire off.
        for p in &s.sent {
            assert!(allowed(p), "not allow-listed: {p:02X?}");
        }
        let hexes: Vec<String> = s.sent.iter().map(|p| hex(p)).collect();
        // Light comes only with a non-zero current: the bDrvInitCcd enable pulse (80 01 with
        // the currents at 0) is in the set-up; the LEDs light after the dark part's last offset
        // write, with the 80 01 that precedes the first non-zero 0x81.
        let first_current = hexes
            .iter()
            .position(|h| h.starts_with("02 08 40 05 81") && h != "02 08 40 05 81 00 00 00 00 00")
            .unwrap();
        let on = hexes[..first_current]
            .iter()
            .rposition(|h| h == "02 04 40 01 80 01")
            .unwrap();
        let dark = hexes
            .iter()
            .rposition(|h| h.starts_with("02 06 44 03 84 07"))
            .unwrap();
        let off = hexes
            .iter()
            .rposition(|h| h == "02 04 40 01 80 00")
            .unwrap();
        let acq_off = hexes
            .iter()
            .rposition(|h| h == "02 06 44 03 82 00 60 00")
            .unwrap();
        assert!(dark < on && on < off && off < acq_off);
        assert!(!s.hw.borrow().enabled);
    }

    /// R brightens during the bright pass and clips (as on hardware 2026-12-06): the run is not
    /// converged, says R saturated, and leaves no bright tables; the LEDs still end off.
    #[test]
    fn saturated_bright_pass_fails() {
        let k = [30.927, 50.9, 36.183];
        let (mut s, mut d) = rig(k, None);
        run(&mut s, &mut d, |_| {}, |_| {}, |_| {}, || false).unwrap();
        // Same run again, with R boosted over the last 100 lines of the bright pass.
        let end = d.sample;
        let (mut s, mut d) = rig(k, None);
        d.boost_from = end - 100 * CAL_PIXELS * CHANNELS;
        let out = run(&mut s, &mut d, |_| {}, |_| {}, |_| {}, || false).unwrap();
        assert!(!out.converged);
        assert!(out.failed.as_deref().unwrap().contains("R saturated"), "{:?}", out.failed);
        assert!(out.bright.iter().all(|t| t.is_empty()));
        assert!(!s.hw.borrow().enabled);
    }

    /// A failing 0x82 write after the LEDs came on: the run returns the command error, and the
    /// full lamp-off sequence follows: currents 0, on-times 0, 0x80 = 0, then the 0x83 read.
    #[test]
    fn leds_off_after_error() {
        let (mut s, mut d) = rig([8.508, 14.0, 10.0], Some(3));
        let e = run(&mut s, &mut d, |_| {}, |_| {}, |_| {}, || false).unwrap_err();
        assert!(matches!(e, LedError::Command(_)), "{e}");
        let h: Vec<String> = s.sent.iter().map(|p| hex(p)).collect();
        let j = h.iter().rposition(|x| x == "02 04 40 01 80 00").unwrap();
        // each PIC write is followed by its STATUS poll
        assert_eq!(h[j - 4], "02 08 40 05 81 00 00 00 00 00");
        assert!(h[j - 2].starts_with("02 0F 40 0C 82 00 00 00 00 00 00 00 00 00 00 D6 03"));
        assert_eq!(h[j + 2], "01 03 40 01 83");
        assert!(!s.hw.borrow().enabled);
        assert_eq!(s.hw.borrow().current, [0; 3]);
    }

    /// The range checks: TLB's limits accepted, anything beyond refused; forbidden bytes refused.
    #[test]
    fn lamp_ranges_and_forbidden_bytes() {
        for m in Model::ALL {
            let max = max_currents(m);
            assert!(is_lamp_packet(m, &currents_request(m, max).packet));
            assert!(
                is_lamp_packet(m, &currents_request(m, [99; 3]).packet),
                "clamped"
            );
            assert!(is_lamp_packet(m, &timings_request(m, [u16::MAX; 3]).packet));
            assert!(is_gain_packet(m, &gain_request(m, 2, 99).packet));
        }
        assert_eq!(
            currents_request(Model::Plus, [4, 20, 1]).packet.bytes(),
            [2, 8, 0x40, 5, 0x81, 1, 0, 4, 0, 20]
        );
        // The original's first calibration lamp-on, byte for byte (capture run 4, 10.613 s).
        assert_eq!(
            hex(timings_request(Model::Plus, [485, 269, 131]).packet.bytes()),
            "02 0F 40 0C 82 83 00 00 00 E5 01 00 00 0D 01 A3 02"
        );
        let bad = |b: &[u8]| !is_lamp_packet(Model::Plus, &packet(b));
        assert!(bad(&[2, 8, 0x40, 5, 0x81, 1, 0, 5, 0, 20]), "R 5 > 4");
        assert!(bad(&[2, 8, 0x40, 5, 0x81, 21, 0, 4, 0, 20]), "B 21");
        // An IR current switches to the IR-mode ceilings (R 8, G 24, B 24, IR 8; run 6).
        assert!(bad(&[2, 8, 0x40, 5, 0x81, 1, 9, 4, 0, 20]), "IR 9 > 8");
        assert!(bad(&[2, 8, 0x40, 5, 0x81, 1, 1, 9, 0, 20]), "R 9 > 8 in IR mode");
        assert!(!bad(&[2, 8, 0x40, 5, 0x81, 9, 4, 4, 0, 15]), "run 6: 81 09 04 04 00 0F");
        assert!(bad(&[2, 8, 0x40, 5, 0x81, 1, 0, 4, 1, 20]), "byte 3");
        assert!(bad(&[2, 8, 0x44, 5, 0x81, 1, 0, 4, 0, 20]), "PicM");
        assert!(
            bad(&[2, 8, 0x20, 5, 0x81, 1, 0, 4, 0, 20]),
            "F-135 address on a Plus"
        );
        let t = |w: [u16; 6]| {
            let mut v = vec![2, 15, 0x40, 12, 0x82];
            v.extend(w.iter().flat_map(|x| x.to_le_bytes()));
            v
        };
        assert!(!bad(&t([673, 0, 673, 0, 673, 675])));
        assert!(bad(&t([674, 0, 0, 0, 0, 675])), "on-time > period - 2");
        assert!(bad(&t([0, 1, 0, 0, 0, 675])), "IR on-time");
        assert!(bad(&t([0, 0, 0, 1, 0, 675])), "word 3");
        assert!(bad(&t([0, 0, 0, 0, 0, 2455])), "period");
        let gbad = |b: &[u8]| !is_gain_packet(Model::Plus, &packet(b));
        assert!(gbad(&[2, 6, 0x44, 3, 0x84, 2, 0x40, 0]), "gain 64");
        assert!(gbad(&[2, 6, 0x44, 3, 0x84, 5, 0x0D, 0]), "offset reg");
        for (cmd, len) in [(0x92u8, 5usize), (0x97, 12), (0x0A, 5)] {
            let mut v = vec![2, len as u8 + 3, 0x40, len as u8, cmd];
            v.extend(std::iter::repeat_n(0, len));
            assert!(FORBIDDEN_CMDS.contains(&cmd));
            assert!(bad(&v), "forbidden {cmd:#04x}");
        }
        for a in BOOTLOADER_ADDRS {
            assert!(!is_lamp_packet(
                Model::Plus,
                &packet(&[2, 8, a, 5, 0x81, 0, 0, 0, 0, 0])
            ));
        }
        // TLB's arithmetic: period, on-time rounding and cap, caps, back-off, settle.
        // Captured: calibration period 675 (0x2A3), on-times at the caps R/G/B 485/269/131.
        assert_eq!(cal_period(Model::Plus), 675);
        let p = Model::Plus;
        assert_eq!(
            (on_time(p, 0.0), on_time(p, 1.0), on_time(p, 2.0)),
            (0, 673, 673)
        );
        let c = caps();
        assert_eq!(c.map(|d| on_time(p, d)), [485, 269, 131]);
        assert_eq!(
            (back_off(1, 0.4), back_off(4, 0.4)),
            (0.2, 0.30000000000000004)
        );
        // Settle wait (seconds × 1000): the capture waited 0.93 s after the first lamp-on.
        let off = Lamp::default();
        assert_eq!(
            settle_ms(&off, true, [1, 1, 1], c, [4, 20, 20]),
            (1.0 / 4.0 * 5000.0 * c[0]) as u64
        );
        assert_eq!(settle_ms(&off, false, [0; 3], [0.0; 3], [4, 20, 20]), 0);
    }

    /// Per-film light configs: duty caps and film duties (`sub_10020230` rule) for B&W and B&W
    /// C41 from a fixed open-gate set, at the Base-8 calibration period; positive uses colour
    /// negative's.
    #[test]
    fn film_caps_and_duties() {
        let p = Model::Plus;
        let og = [0.5, 0.3, 0.15];
        let out = |f| Outcome::new(p, darkcal::Entry::BASE8).with_film(f);
        // B&W: D 0 / .03 / 0: caps 1 / 0.933 / 1, film duties = open gate except G × 1.072.
        let bw = out(FilmType::Bw);
        assert_eq!(bw.open_gate.map(|d| on_time(p, d)), [673, 631, 673]);
        let f = film_duties(og, bw.density);
        assert_eq!(f.map(|d| on_time(p, d)), [338, 218, 102]);
        // B&W C41: D .1 / .25 / .25: caps .794 / .562 / .562.
        let c41 = out(FilmType::BwC41);
        assert_eq!(c41.open_gate.map(|d| on_time(p, d)), [537, 380, 380]);
        let f = film_duties(og, c41.density);
        assert_eq!(f.map(|d| on_time(p, d)), [425, 361, 181]);
        let pos = out(FilmType::Positive);
        assert_eq!((pos.density, pos.open_gate), (DENSITY, caps()));
    }
}
