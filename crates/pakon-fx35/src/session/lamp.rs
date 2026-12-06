//! Stage 3 of the command session: the non-motion set-up TLB.dll does after its thermal limits
//! (FX2 capture re-arm, PicL 0x8A, the rest of `bDrvInitCcd`), the lamp switched on with the
//! values TLB uses there, the background poll-and-acknowledge loop, and the lamp switched off.
//! The table with bytes, sources and evidence is docs/design/session.md §7.
//!
//! The lamp values are the ones `CiScanner::bDrvInitCcd` 1002d5c0 sends on every start: LED
//! enable on, the 0x82 timings with every on-time 0 and the period for integration 0xFFD. The
//! calibrated currents and duty cycles of a real scan are found per unit by a closed loop on
//! image data and are not used here (session.md §7.4).
//!
//! Safety: every packet is a fixed allow-listed entry, except the reg-6 acknowledge
//! ([`super::init::ack_request`]). A compile-time check refuses forbidden command bytes and
//! bootloader addresses in the tables. The poll loop is bounded by a tick count; the lamp-off
//! packet is sent after the loop whatever happened before it (error, thermal stop or the
//! caller's stop request), as long as the stage-2 init had completed.

use super::init::{self, ack_request, all_safe, write};
use super::{
    Channel, Decode, FX2, FX2_STATUS, Model, PIC_READS, Packet, ProbeError, Reply, Request, Step,
    find_picm, run_with, step,
};

/// TLB's idle poll interval: `uiDriverPollPPB` 1002eb70 waits 200 ms on its event between polls
/// (1 ms only while the poll thread is in its high-priority scanning mode).
pub const POLL_INTERVAL_MS: u64 = 200;
/// Upper bound of `lamp-test --seconds`.
pub const MAX_SECONDS: u64 = 120;
/// Default of `lamp-test --seconds`.
pub const DEFAULT_SECONDS: u64 = 20;

/// Integration time `bDrvInitCcd` uses (FPGA reg 6 and the `bDrvLampOn` period), the maximum.
pub const INTEGRATION: u16 = 0x0FFD;
/// CCD clock `g_pConfig+0x450` of the F-135 Plus: the `CiConfigMain` constructor 10012390 sets
/// 2083333.3 (double 0x413FCA054CCCCCCD).
pub const CLOCK_PLUS_BITS: u64 = 0x413F_CA05_4CCC_CCCD;
/// CCD clock of the F-135: `CiConfigMain::bSetF135` 10011510 overwrites it with 833333.3
/// (0x41296E6A9999999A); `bSetF135` runs only when the PicM answers at 0x24.
pub const CLOCK_F135_BITS: u64 = 0x4129_6E6A_9999_999A;

/// The model's CCD clock (Hz) as `bDrvLampOn` uses it.
pub fn clock(model: Model) -> f64 {
    f64::from_bits(match model {
        Model::Plus => CLOCK_PLUS_BITS,
        Model::F135 => CLOCK_F135_BITS,
    })
}

/// `bDrvLampOn`'s unrounded period for an integration time: integration × 1e6 / (2 × clock).
pub fn exact_period(model: Model, integration: u16) -> f64 {
    let c = clock(model);
    integration as f64 * 1_000_000.0 / (c + c)
}

/// 0x82 period word of `bDrvInitCcd` (integration [`INTEGRATION`]), per model index (Plus,
/// F-135): trunc(0xFFD × 1e6 / (2 × clock)). Plus **982** (captured, run 2-4), F-135 2455.
pub const INIT_PERIOD: [u16; 2] = [982, 2455];

/// PicL 0x82 data: six LE words `{B, IR, R, 0, G, period}`, every on-time 0.
pub const fn timings_82(period: u16) -> [u8; 12] {
    [
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        period as u8,
        (period >> 8) as u8,
    ]
}

const fn init_period_of(l: u8) -> u16 {
    if l == 0x40 {
        INIT_PERIOD[0]
    } else {
        INIT_PERIOD[1]
    }
}

/// Lamp status bits TLB turns into hardware faults (`bDrvGetHardwareStatusLamp` 1000b890):
/// bit0 -> 0x4000 (PicL firmware > 3), bit5 -> 0x40, bit6 -> 0x80.
pub const LAMP_STATUS_FAULTS: u8 = 0x61;
/// Lamp status bit1: the PicL's temperature loop reached its window (set with interrupt flag
/// 0x02, NL 0x5EC4). TLB's `bLampTemperatureStable` 1002cf10 waits for it.
pub const LAMP_STATUS_STABLE: u8 = 0x02;
/// PicL interrupt flag 0x01: lamp temperature fault; the PIC has stopped regulation and set
/// status bit6 (NL 0x5FA2).
pub const PICL_FLAG_FAULT: u8 = 0x01;
/// PicL interrupt flags for which TLB reads the 0x90 DX queue (`bDrvGetPpbInterruptStatus`
/// 1000bdd0, mask 0xA4).
pub const PICL_FLAGS_DX: u8 = 0xA4;

const fn word(m: u8, cmd: u8, reg: u8, v: u16) -> Packet {
    Packet::write(m, cmd, &[reg, v as u8, (v >> 8) as u8])
}

const SRC_CCD: &str = "CiScanner::bDrvInitCcd 1002d5c0";
const SRC_FPGA: &str = "CiScanner::bDrvPutCcdFpgaSettings 1002c340 (bDrvPutRegisterCcd 1000a5d0), from bDrvInitCcd 1002d5c0";

const fn fpga(m: u8, name: &'static str, reg: u8, v: u16, source: &'static str) -> Request {
    Request {
        name,
        packet: word(m, 0x82, reg, v),
        source,
        decode: Decode::Ack,
    }
}

const fn lamp_on(l: u8) -> [Request; 2] {
    [
        Request {
            name: "PicL LED enable, visible (0x80 = 1)",
            packet: Packet::write(l, 0x80, &[0x01]),
            source: "CiScanner::bDrvLampOn 1002c5f0 (bDrvPutRegisterByte), from bDrvInitCcd 1002d5c0",
            decode: Decode::Ack,
        },
        Request {
            name: "PicL lamp timings (0x82: on-times 0, bDrvInitCcd period)",
            packet: Packet::write(l, 0x82, &timings_82(init_period_of(l))),
            source: "CiScanner::bDrvLampOn 1002c5f0 (bDrvPutRegister, 12 bytes), from bDrvInitCcd 1002d5c0",
            decode: Decode::Ack,
        },
    ]
}

const fn enable_off(l: u8) -> Request {
    Request {
        name: "PicL LED enable off (0x80 = 0)",
        packet: Packet::write(l, 0x80, &[0x00]),
        source: "CiCmdComm::bDrvLampOff 1000c4d0 (bDrvPutRegisterByte)",
        decode: Decode::Ack,
    }
}

/// The lamp-off writes in send order: currents 0 (the step that removes the light), on-times 0
/// with the period, enables off (docs/design/session.md §7.9; the lit-state writes of
/// `bDrvInitCcd`). `0x80 = 0` alone does not switch lit LEDs off.
const fn lamp_off(l: u8) -> [Request; 3] {
    [
        init::ZERO_CURRENTS_TABLE[if l == 0x40 { 0 } else { 1 }],
        Request {
            name: "PicL LED on-times = 0 (0x82, bDrvInitCcd period)",
            packet: Packet::write(l, 0x82, &timings_82(init_period_of(l))),
            source: "CiScanner::bDrvInitCcd 1002d5c0 (bDrvLampOn 1002c5f0, bDrvPutRegister 0x82, 12 bytes)",
            decode: Decode::Ack,
        },
        enable_off(l),
    ]
}

/// Number of stage-3 set-up requests per model.
pub const SETUP_LEN: usize = 16;

/// `bDrvInitCcd` as `bInit3` runs it, then `bInit3`'s motor stop: the order of the capture
/// (docs/re/capture-xp.md §2, §8.1). The ResetFifos TLB sends before (from `bInit2`) is in
/// stage 2.
const fn setup(l: u8, m: u8) -> [Request; SETUP_LEN] {
    let on = lamp_on(l);
    [
        on[0],
        on[1],
        enable_off(l),
        Request {
            name: "PicL control word bit (0x89 = 0)",
            packet: Packet::write(l, 0x89, &[0x00]),
            source: SRC_CCD,
            decode: Decode::Ack,
        },
        fpga(
            m,
            "PicM FPGA reg 6 integration = 0x0FFD",
            6,
            INTEGRATION,
            SRC_FPGA,
        ),
        fpga(
            m,
            "PicM FPGA reg 0 control = 0x0060",
            0,
            0x0060,
            "CiScanner::bDrvPutCcdFpgaControlReg 10029770 from bDrvPutCcdFpgaSettings 1002c340 (first configuration)",
        ),
        fpga(m, "PicM FPGA reg 0xB = 0", 0x0B, 0, SRC_FPGA),
        fpga(m, "PicM FPGA reg 4 first pixel = 0x3E", 4, 0x3E, SRC_FPGA),
        fpga(
            m,
            "PicM FPGA reg 5 last pixel = 2062",
            5,
            2000 + 0x3E,
            SRC_FPGA,
        ),
        fpga(m, "PicM FPGA reg 1 = 0", 1, 0, SRC_CCD),
        fpga(m, "PicM FPGA reg 2 = 0", 2, 0, SRC_CCD),
        fpga(m, "PicM FPGA reg 3 = 0", 3, 0, SRC_CCD),
        fpga(m, "PicM FPGA reg 0xA = 0x0400", 0x0A, 0x0400, SRC_CCD),
        Request {
            name: "PicM AFE reg 0 = 0x78",
            packet: word(m, 0x84, 0, 0x78),
            source: SRC_CCD,
            decode: Decode::Ack,
        },
        Request {
            name: "PicM AFE reg 1 = 0x80",
            packet: word(m, 0x84, 1, 0x80),
            source: SRC_CCD,
            decode: Decode::Ack,
        },
        init::motor_stop(m),
    ]
}

const fn reset_fifos(l: u8) -> [Request; 2] {
    [
        Request {
            name: "FX2 re-arm capture / reset FIFOs (0x84 = 2)",
            packet: Packet::write(FX2, 0x84, &[0x02]),
            source: "CiCmdComm::bDrvResetFifos 1000a730 (bDrvPutRegisterByteAlt), from bCalibrateFlush 1001d0d0 / bCalibrateStartDataFlow 1001fe10",
            decode: Decode::Ack,
        },
        Request {
            name: "PicL re-send pots + control word (0x8A)",
            packet: Packet::command(l, 0x8A),
            source: "CiCmdComm::bDrvResetFifos 1000a730 (bDrvPutCommandAlt)",
            decode: Decode::Ack,
        },
    ]
}

const RESET_FIFOS_TABLE: [[Request; 2]; 2] = [reset_fifos(0x40), reset_fifos(0x20)];
/// ResetFifos per model: FX2 0x84 = 2, PicL COMMAND 0x8A.
pub static RESET_FIFOS: [[Request; 2]; 2] = RESET_FIFOS_TABLE;

const SETUP_TABLE: [[Request; SETUP_LEN]; 2] = [setup(0x40, 0x44), setup(0x20, 0x24)];
const LAMP_ON_TABLE: [[Request; 2]; 2] = [lamp_on(0x40), lamp_on(0x20)];
const LAMP_OFF_TABLE: [[Request; 3]; 2] = [lamp_off(0x40), lamp_off(0x20)];
const DX_TABLE: [Request; 2] = [dx(0x40), dx(0x20)];

const fn dx(l: u8) -> Request {
    Request {
        name: "PicL DX event queue (0x90, 30 bytes)",
        packet: Packet::read(l, 0x1E, 0x90),
        source: "CiCmdComm::bDrvGetHardwareStatusDx 10009790 (bDrvGetByteArrayNL), from bDrvGetPpbInterruptStatus 1000bdd0",
        decode: Decode::DxEvents,
    }
}

/// Stage-3 set-up per model ([`Model::Plus`], [`Model::F135`]), in send order.
pub static SETUP: [[Request; SETUP_LEN]; 2] = SETUP_TABLE;
/// Lamp on per model: 0x80 = 1, then the 0x82 timings.
pub static LAMP_ON: [[Request; 2]; 2] = LAMP_ON_TABLE;
/// Lamp off per model: 0x81 currents 0, 0x82 on-times 0 (period 2455), 0x80 = 0. Use
/// [`switch_off`], which also confirms with the 0x83 read.
pub static LAMP_OFF: [[Request; 3]; 2] = LAMP_OFF_TABLE;
/// PicL 0x90 read per model.
pub static DX_READ: [Request; 2] = DX_TABLE;

// Compile-time guard: no stage-3 packet uses a forbidden command byte or a bootloader address.
const _: () = assert!(
    all_safe(&SETUP_TABLE[0])
        && all_safe(&SETUP_TABLE[1])
        && all_safe(&LAMP_ON_TABLE[0])
        && all_safe(&LAMP_ON_TABLE[1])
        && all_safe(&LAMP_OFF_TABLE[0])
        && all_safe(&LAMP_OFF_TABLE[1])
        && all_safe(&DX_TABLE)
        && all_safe(&RESET_FIFOS_TABLE[0])
        && all_safe(&RESET_FIFOS_TABLE[1])
);

fn idx(model: Model) -> usize {
    match model {
        Model::Plus => 0,
        Model::F135 => 1,
    }
}

/// Every fixed packet the lamp test can send (stage 1, 2 and 3). The only other packet is the
/// reg-6 acknowledge from [`init::ack_request`].
pub fn allowed() -> impl Iterator<Item = &'static Request> {
    init::allowed()
        .chain(SETUP.iter().flatten())
        .chain(RESET_FIFOS.iter().flatten())
        .chain(LAMP_ON.iter().flatten())
        .chain(LAMP_OFF.iter().flatten())
        .chain(DX_READ.iter())
}

/// Lamp status (0x83) bit 4: every LED current is zero (pic-firmware.md §8.1).
pub const LAMP_STATUS_CURRENTS_ZERO: u8 = 0x10;
/// Most 0x83 reads [`switch_off`] makes while waiting for [`LAMP_STATUS_CURRENTS_ZERO`].
pub const OFF_READS: u32 = 10;
/// Wait between those reads.
pub const OFF_READ_GAP_MS: u64 = 100;

/// Failure of [`switch_off`].
#[derive(Debug, thiserror::Error)]
pub enum OffError<E: std::error::Error + 'static> {
    /// A lamp-off write or the confirming read failed.
    #[error("{0}")]
    Write(ProbeError<E>),
    /// The writes were acknowledged but the PicL never reported all currents zero.
    #[error(
        "lamp status bit 4 (all LED currents zero) not set after {reads} reads (last status {last:#04x}); the LEDs may still be lit: power-cycle the scanner"
    )]
    NotZero { reads: u32, last: u8 },
}

/// The one lamp-off routine: PicL 0x81 currents 0, 0x82 on-times 0 with period 2455, 0x80 = 0
/// (each followed by its STATUS polls), then 0x83 reads, [`OFF_READ_GAP_MS`] apart and at most
/// [`OFF_READS`], until bit 4 (all currents zero) is set. All three writes are attempted even
/// if one fails. Returns the number of 0x83 reads made.
pub fn switch_off<C: Channel>(
    ch: &mut C,
    model: Model,
    report: &mut impl FnMut(&Step),
) -> Result<u32, OffError<C::Error>> {
    let mut first = None;
    for r in &LAMP_OFF[idx(model)] {
        if let Err(e) = write(ch, model, r, report) {
            first.get_or_insert(e);
        }
    }
    if let Some(e) = first {
        return Err(OffError::Write(e));
    }
    let status = &PIC_READS[idx(model)][4];
    let mut last = 0;
    for n in 1..=OFF_READS {
        let (_, d) = data(step(ch, status, report).map_err(OffError::Write)?);
        last = d[0];
        if last & LAMP_STATUS_CURRENTS_ZERO != 0 {
            return Ok(n);
        }
        if n < OFF_READS {
            ch.delay(OFF_READ_GAP_MS);
        }
    }
    Err(OffError::NotZero {
        reads: OFF_READS,
        last,
    })
}

/// Failure of [`off_only`] and [`check_on`].
#[derive(Debug, thiserror::Error)]
pub enum CmdError<E: std::error::Error + 'static> {
    #[error("{0}")]
    Probe(ProbeError<E>),
    #[error("{0}")]
    Off(OffError<E>),
    /// The check-on writes failed; the lamp-off sequence ran afterwards.
    #[error("{what}: {err} (the lamp-off sequence was run afterwards: {off})")]
    OnFailed {
        what: String,
        err: ProbeError<E>,
        off: String,
    },
}

/// `lamp-off`: find PicM (the model), then [`switch_off`]. Nothing else is sent.
pub fn off_only<C: Channel>(
    ch: &mut C,
    mut report: impl FnMut(&Step),
) -> Result<(Model, u32), CmdError<C::Error>> {
    let report = &mut report;
    let model = find_picm(ch, report).map_err(CmdError::Probe)?;
    let reads = switch_off(ch, model, report).map_err(CmdError::Off)?;
    Ok((model, reads))
}

/// Highest current `lamp-check-on` accepts per channel: the check only needs a visible light,
/// and 2/2/1 (R/G/B) is the setting TLB's current search reached on hardware (session.md §10).
pub const CHECK_MAX_CURRENT: u32 = 2;

/// TLB's first current-search packets (session.md §7.9 step 2): `80 01`, `81` with `currents`
/// (R/G/B; TLB starts at 1/1/1), the 0x82 on-times at the open-gate caps with the calibration
/// period: Plus `82 83 00 00 00 E5 01 00 00 0D 01 A3 02` (B 131, R 485, G 269, period 675:
/// byte for byte the original's first calibration lamp-on, capture run 4). Panics if a current
/// is outside 1..=[`CHECK_MAX_CURRENT`]; callers check first.
pub fn check_on_requests(model: Model, currents: [u32; 3]) -> [Request; 3] {
    assert!(
        currents.iter().all(|c| (1..=CHECK_MAX_CURRENT).contains(c)),
        "check currents {currents:?}"
    );
    let l = model.pic_l();
    let on = super::ledcal::caps().map(|d| super::ledcal::on_time(model, d));
    [
        lamp_on(l)[0],
        super::ledcal::currents_request(model, currents),
        super::ledcal::timings_request(model, on),
    ]
}

/// `lamp-check-on`: stage-2 init, then exactly [`check_on_requests`], one 0x83 read, and NO
/// lamp off: the LEDs stay lit until `lamp-off` or a power cycle. If a write fails, the
/// lamp-off sequence is run before returning. Returns the model and the 0x83 status byte.
pub fn check_on<C: Channel>(
    ch: &mut C,
    currents: [u32; 3],
    mut report: impl FnMut(&Step),
) -> Result<(Model, u8), CmdError<C::Error>> {
    let report = &mut report;
    let model = init::run(ch, &mut *report).map_err(CmdError::Probe)?;
    for r in &check_on_requests(model, currents) {
        if let Err(err) = write(ch, model, r, report) {
            let off = match switch_off(ch, model, report) {
                Ok(_) => "confirmed".to_string(),
                Err(e) => e.to_string(),
            };
            return Err(CmdError::OnFailed {
                what: r.name.to_string(),
                err,
                off,
            });
        }
    }
    let (_, d) = data(step(ch, &PIC_READS[idx(model)][4], report).map_err(CmdError::Probe)?);
    Ok((model, d[0]))
}

/// One lamp reading (PicL 0x83, 0x84, 0x88), temperatures in 1/16 degC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LampReading {
    pub status: u8,
    pub setpoint: u16,
    pub lamp: u16,
    pub board: u16,
}

/// A condition TLB reports (its status-word bit) and whether TLB's fault mask 0x05F5FBFF
/// contains it (`uiDriverPollPPB` 1002eb70); the others are warnings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Condition {
    pub tlb_bit: u32,
    pub fault: bool,
    pub what: &'static str,
}

/// TLB's lamp checks (`bDrvGetHardwareStatusLamp` 1000b890) with the limits stage 2 sent.
pub fn assess(r: &LampReading) -> Vec<Condition> {
    let mut v = Vec::new();
    let mut add = |tlb_bit, fault, what| {
        v.push(Condition {
            tlb_bit,
            fault,
            what,
        })
    };
    for (bit, tlb, what) in [
        (0x01, 0x4000, "lamp status bit0"),
        (0x20, 0x40, "lamp status bit5"),
        (0x40, 0x80, "lamp status bit6 (PIC stopped regulation)"),
    ] {
        if r.status & bit != 0 {
            add(tlb, true, what);
        }
    }
    let (sp, lamp, board) = (r.setpoint as i32, r.lamp as i32, r.board as i32);
    if lamp < sp - init::LAMP_FAULT_LOW as i32 {
        add(0x10000, true, "light board below setpoint - FaultLow");
    } else if lamp < sp - init::LAMP_WARNING_LOW as i32 {
        add(0x20000, false, "light board below setpoint - WarningLow");
    }
    if lamp > sp + init::LAMP_FAULT_HIGH as i32 {
        add(0x800, true, "light board above setpoint + FaultHigh");
    } else if lamp > sp + init::LAMP_WARNING_HIGH as i32 {
        add(0x400, false, "light board above setpoint + WarningHigh");
    }
    if board < init::MB_FAULT_LOW as i32 {
        add(0x40000, true, "mainboard below FaultLow");
    } else if board < init::MB_WARNING_LOW as i32 {
        add(0x80000, false, "mainboard below WarningLow");
    }
    if board > init::MB_FAULT_HIGH as i32 {
        add(0x4000000, true, "mainboard above FaultHigh");
    } else if board > init::MB_WARNING_HIGH as i32 {
        add(0x2000000, false, "mainboard above WarningHigh");
    }
    v
}

/// Summary of one poll tick, for the caller to print.
#[derive(Debug, Clone)]
pub struct Tick {
    pub n: u64,
    pub fx2_status: u8,
    /// Interrupt flags read (and acknowledged) this tick: (PIC address, flags).
    pub interrupts: Vec<(u8, u8)>,
    pub reading: LampReading,
    pub conditions: Vec<Condition>,
}

/// Result of a lamp test that ran to its end or was stopped cleanly.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub model: Model,
    pub ticks: u64,
    /// Why the loop stopped early (thermal warning/fault, PIC fault flag, caller's request).
    pub stopped: Option<String>,
    /// Lamp status bit1 was seen: TLB's `bLampTemperatureStable` would have passed.
    pub stable_seen: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum LampError<E: std::error::Error + 'static> {
    /// The stage-2 init failed; the lamp was never touched.
    #[error("stage-2 init: {0}")]
    Init(ProbeError<E>),
    /// Stage 3 failed; the lamp-off sequence was run and confirmed (status bit 4) afterwards.
    #[error(
        "{0} (the lamp was switched off afterwards: currents 0, on-times 0, 0x80 = 0, confirmed)"
    )]
    Stage3(ProbeError<E>),
    /// The lamp-off sequence failed or was not confirmed.
    #[error("LAMP OFF FAILED: {off}{main}; power-cycle the scanner")]
    LampOff { main: String, off: OffError<E> },
    /// Everything ran and the lamp is off, but the final probe failed.
    #[error("final probe after lamp off: {0}")]
    Probe(ProbeError<E>),
}

fn data(reply: Reply) -> (u8, Vec<u8>) {
    match reply {
        Reply::Data { status, data } => (status, data),
        Reply::Host(_) => unreachable!("interpret rejects host replies to READ/STATUS"),
    }
}

/// `bDrvGetPpbInterruptStatus` for one PIC: reg 2, the acknowledge when its header shows an
/// interrupt pending, and for PicL the 0x90 queue when a DX flag is set. Returns the flags if
/// an interrupt was pending.
fn service<C: Channel>(
    ch: &mut C,
    model: Model,
    addr: u8,
    report: &mut impl FnMut(&Step),
) -> Result<Option<u8>, ProbeError<C::Error>> {
    let reads = &PIC_READS[idx(model)];
    let reg2 = if addr == model.pic_l() {
        &reads[3]
    } else {
        &reads[2]
    };
    let (header, d) = data(step(ch, reg2, report)?);
    if header & 0x80 == 0 {
        return Ok(None);
    }
    let flags = d[0];
    match ack_request(model, addr, flags, flags) {
        Some(ack) => write(ch, model, &ack, report)?,
        None => report(&Step {
            request: *reg2,
            raw: Vec::new(),
            answer: format!(
                "interrupt pending (header {header:#04x}) but no flag bits: TLB would acknowledge mask 0xFF; not sent"
            ),
        }),
    }
    if addr == model.pic_l() && flags & PICL_FLAGS_DX != 0 {
        step(ch, &DX_READ[idx(model)], report)?;
    }
    Ok(Some(flags))
}

/// One poll tick: FX2 STATUS; if a PIC interrupt is pending, PicL then (FX2 STATUS again if
/// PicL had one) PicM; then the three lamp reads, every tick (TLB reads them only on a lamp
/// interrupt; they are pure reads). Also used by the stage-4 dark read ([`super::capture`]).
pub(super) fn tick<C: Channel>(
    ch: &mut C,
    model: Model,
    n: u64,
    report: &mut impl FnMut(&Step),
) -> Result<Tick, ProbeError<C::Error>> {
    let (fx2_status, _) = data(step(ch, &FX2_STATUS, report)?);
    let mut interrupts = Vec::new();
    if fx2_status & 0x80 != 0 {
        let mut check_m = true;
        if let Some(f) = service(ch, model, model.pic_l(), report)? {
            interrupts.push((model.pic_l(), f));
            let (again, _) = data(step(ch, &FX2_STATUS, report)?);
            check_m = again & 0x80 != 0;
        }
        if check_m {
            if let Some(f) = service(ch, model, model.pic_m(), report)? {
                interrupts.push((model.pic_m(), f));
            }
        }
    }
    let reads = &PIC_READS[idx(model)];
    let (_, s) = data(step(ch, &reads[4], report)?);
    let (_, sp) = data(step(ch, &reads[5], report)?);
    let (_, t) = data(step(ch, &reads[6], report)?);
    let reading = LampReading {
        status: s[0],
        setpoint: u16::from_le_bytes([sp[0], sp[1]]),
        lamp: u16::from_le_bytes([t[0], t[1]]),
        board: u16::from_le_bytes([t[2], t[3]]),
    };
    Ok(Tick {
        n,
        fx2_status,
        interrupts,
        conditions: assess(&reading),
        reading,
    })
}

/// Set-up, lamp on, bounded poll loop. Returns why it stopped early, if it did.
fn body<C: Channel>(
    ch: &mut C,
    model: Model,
    ticks: u64,
    stop: &mut impl FnMut() -> bool,
    report: &mut impl FnMut(&Step),
    on_tick: &mut impl FnMut(&Tick),
    out: &mut Outcome,
) -> Result<(), ProbeError<C::Error>> {
    for r in &SETUP[idx(model)] {
        write(ch, model, r, report)?;
    }
    for r in &LAMP_ON[idx(model)] {
        write(ch, model, r, report)?;
    }
    for n in 1..=ticks {
        let t = tick(ch, model, n, report)?;
        on_tick(&t);
        out.ticks = n;
        out.stable_seen |= t.reading.status & LAMP_STATUS_STABLE != 0;
        let pic_fault = t
            .interrupts
            .iter()
            .any(|&(a, f)| a == model.pic_l() && f & PICL_FLAG_FAULT != 0);
        if pic_fault {
            out.stopped = Some("PicL interrupt flag 0x01 (lamp temperature fault)".into());
            return Ok(());
        }
        if let Some(c) = t.conditions.first() {
            out.stopped = Some(format!(
                "{} {} (TLB status bit {:#x})",
                if c.fault { "fault:" } else { "warning:" },
                c.what,
                c.tlb_bit
            ));
            return Ok(());
        }
        if stop() {
            out.stopped = Some("stop requested".into());
            return Ok(());
        }
        if n < ticks {
            ch.delay(POLL_INTERVAL_MS);
        }
    }
    Ok(())
}

/// Ticks for `seconds` (clamped to 1..=[`MAX_SECONDS`]) at [`POLL_INTERVAL_MS`].
pub fn ticks_for(seconds: u64) -> u64 {
    seconds.clamp(1, MAX_SECONDS) * 1000 / POLL_INTERVAL_MS
}

/// The lamp test: stage-2 init (with its probe), stage-3 set-up, lamp on, the poll loop for
/// `seconds` (at most [`MAX_SECONDS`]), then lamp off, always, and the stage-1 probe. The loop
/// stops early on any TLB warning/fault condition, PicL fault flag, error, or when `stop`
/// returns true (checked once per tick).
pub fn run<C: Channel>(
    ch: &mut C,
    seconds: u64,
    mut stop: impl FnMut() -> bool,
    mut report: impl FnMut(&Step),
    mut on_tick: impl FnMut(&Tick),
) -> Result<Outcome, LampError<C::Error>> {
    let report = &mut report;
    let model = init::run(ch, &mut *report).map_err(LampError::Init)?;
    let mut out = Outcome {
        model,
        ticks: 0,
        stopped: None,
        stable_seen: false,
    };
    let main = body(
        ch,
        model,
        ticks_for(seconds),
        &mut stop,
        report,
        &mut on_tick,
        &mut out,
    );
    // Always: the lamp off (currents, on-times, enables, confirmed), whatever happened above.
    if let Err(off) = switch_off(ch, model, report) {
        let main = match &main {
            Ok(()) => String::new(),
            Err(e) => format!(" (after: {e})"),
        };
        return Err(LampError::LampOff { main, off });
    }
    main.map_err(LampError::Stage3)?;
    run_with(ch, report).map_err(LampError::Probe)?;
    Ok(out)
}

/// One line of the planned sequence (for the dry run).
#[derive(Debug, Clone, Copy)]
pub enum Planned {
    /// The stage-2 init ([`init::plan`]) for this model.
    Init(Model),
    /// A fixed write, followed for a PIC by STATUS polls (as in stage 2).
    Write(&'static Request),
    /// The 0x83 reads that confirm the lamp-off: at most [`OFF_READS`], [`OFF_READ_GAP_MS`]
    /// apart, until bit 4 is set.
    OffCheck(&'static Request),
    /// The poll loop: this many ticks, [`POLL_INTERVAL_MS`] apart.
    Loop(u64),
    /// The stage-1 probe.
    Probe(Model),
}

/// The sequence for one model, as the dry run prints it.
pub fn plan(model: Model, seconds: u64) -> Vec<Planned> {
    let mut v = vec![Planned::Init(model)];
    v.extend(SETUP[idx(model)].iter().map(Planned::Write));
    v.extend(LAMP_ON[idx(model)].iter().map(Planned::Write));
    v.push(Planned::Loop(ticks_for(seconds)));
    v.extend(LAMP_OFF[idx(model)].iter().map(Planned::Write));
    v.push(Planned::OffCheck(&PIC_READS[idx(model)][4]));
    v.push(Planned::Probe(model));
    v
}

/// The requests of one poll tick, with when each is sent (for the dry run).
pub fn tick_plan(model: Model) -> Vec<(&'static str, Option<&'static Request>, String)> {
    let reads = &PIC_READS[idx(model)];
    let (l, m) = (model.pic_l(), model.pic_m());
    vec![
        ("always", Some(&FX2_STATUS), String::new()),
        ("if FX2 bit7", Some(&reads[3]), String::new()),
        (
            "if header bit7",
            None,
            format!(
                "02 05 {l:02X} 02 06 00 mm  PicL acknowledge, mm = the flags read (then STATUS polls)"
            ),
        ),
        ("if flags & 0xA4", Some(&DX_READ[idx(model)]), String::new()),
        (
            "if PicL was pending",
            Some(&FX2_STATUS),
            "again; PicM is skipped if bit7 is now clear".into(),
        ),
        ("if FX2 bit7", Some(&reads[2]), String::new()),
        (
            "if header bit7",
            None,
            format!("02 05 {m:02X} 02 06 00 mm  PicM acknowledge (then STATUS polls)"),
        ),
        ("always", Some(&reads[4]), String::new()),
        ("always", Some(&reads[5]), String::new()),
        ("always", Some(&reads[6]), String::new()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::init::{BOOTLOADER_ADDRS, FORBIDDEN_CMDS, safe};

    #[derive(Debug, thiserror::Error)]
    #[error("model")]
    struct ModelErr;

    /// An F-135 Plus with a warm light board: PicL raises interrupt flags `raise` at the
    /// `raise_at`-th FX2 STATUS after the lamp is switched on; the lamp status read becomes
    /// `fault_status` from the `fault_at`-th lamp-status read on; `nak_cmd` (PicL) is answered
    /// NoAck. Tracks the LED enable byte.
    struct Scanner {
        sent: Vec<Vec<u8>>,
        next: Vec<u8>,
        flags_l: u8,
        lamp: Option<u8>,
        fx2_after_on: u32,
        raise_at: u32,
        raise: u8,
        status_reads: u32,
        fault_at: u32,
        fault_status: u8,
        nak_cmd: u8,
        delays: u64,
        /// Status bit 4: every LED current is zero (cleared by a non-zero 0x81).
        currents_zero: bool,
        /// A broken light board: 0x81 is acknowledged but the currents do not change.
        ignore_81: bool,
    }

    impl Scanner {
        fn new() -> Scanner {
            Scanner {
                sent: vec![],
                next: vec![],
                flags_l: 0x22,
                lamp: None,
                fx2_after_on: 0,
                raise_at: u32::MAX,
                raise: 0,
                status_reads: 0,
                fault_at: u32::MAX,
                fault_status: 0,
                nak_cmd: 0,
                delays: 0,
                currents_zero: true,
                ignore_81: false,
            }
        }
    }

    impl Channel for Scanner {
        type Error = ModelErr;
        fn send(&mut self, p: &Packet) -> Result<(), ModelErr> {
            let b = p.bytes().to_vec();
            let a = b[2];
            let irq = |s: &Scanner| u8::from(a == 0x40 && s.flags_l != 0) << 7;
            self.next = match b[0] {
                2 | 4 => {
                    if a == 0x40 && b[0] == 2 && b[4] == 0x06 {
                        self.flags_l &= !b[6];
                    }
                    if a == 0x40 && b[0] == 2 && b[4] == 0x80 {
                        self.lamp = Some(b[5]);
                    }
                    if a == 0x40 && b[0] == 2 && b[4] == 0x81 && !self.ignore_81 {
                        self.currents_zero = b[5..].iter().all(|&c| c == 0);
                    }
                    let code = u8::from(a == 0x40 && b[4] == self.nak_cmd);
                    vec![7, 2, a, code]
                }
                3 if a == FX2 => {
                    if self.lamp == Some(1) {
                        self.fx2_after_on += 1;
                        if self.fx2_after_on == self.raise_at {
                            self.flags_l |= self.raise;
                        }
                    }
                    vec![3, 2, a, if self.flags_l != 0 { 0x80 } else { 0 }]
                }
                3 => vec![3, 2, a, irq(self)],
                1 => {
                    let n = b[3] as usize;
                    let mut d = vec![0u8; n];
                    match (a, b[4]) {
                        (0x40, 0x07) => d.copy_from_slice(b"\x0F\x0A\x05\x00\x0012345\x00\x00"),
                        (0x44, 0x07) => d.copy_from_slice(b"\x10\x06\x05\x00\x0012345\x00\x00"),
                        (0x40, 0x02) => d[0] = self.flags_l,
                        (FX2, 0x03) => d.copy_from_slice(&[0x0F, 0x03]),
                        (0x40, 0x83) => {
                            self.status_reads += 1;
                            d[0] = if self.status_reads >= self.fault_at {
                                self.fault_status
                            } else {
                                0x02 | if self.currents_zero { 0x10 } else { 0 }
                            };
                        }
                        (0x40, 0x84) => d.copy_from_slice(&[0x80, 0x02]),
                        (0x40, 0x88) => d.copy_from_slice(&[0x82, 0x02, 0x09, 0x02]),
                        _ => {}
                    }
                    let mut v = vec![1, n as u8 + 2, a, 0x08 | irq(self)];
                    v.extend(d);
                    v
                }
                _ => unreachable!(),
            };
            self.sent.push(b);
            Ok(())
        }
        fn receive(&mut self) -> Result<Vec<u8>, ModelErr> {
            Ok(std::mem::take(&mut self.next))
        }
        fn delay(&mut self, ms: u64) {
            self.delays += ms;
        }
    }

    fn allow_listed(p: &[u8]) -> bool {
        let ack = |a, m| ack_request(Model::Plus, a, m, m).map(|r| r.packet);
        allowed().any(|r| r.packet.bytes() == p)
            || [ack(0x40, 0x22), ack(0x40, 0x02)]
                .iter()
                .flatten()
                .any(|k| k.bytes() == p)
            || p == [3, 1, 0x40]
            || p == [3, 1, 0x44]
    }

    /// The full lamp test against the simulated scanner: TLB's set-up bytes, lamp on, five
    /// ticks 200 ms apart with one PicL interrupt (acknowledged, DX queue read), lamp off, probe.
    #[test]
    fn lamp_test_sequence() {
        let mut s = Scanner::new();
        s.raise_at = 3;
        s.raise = 0x22;
        let mut ticks = vec![];
        let out = run(&mut s, 1, || false, |_| {}, |t| ticks.push(t.clone())).unwrap();
        assert_eq!(out.model, Model::Plus);
        assert_eq!((out.ticks, out.stopped.clone()), (5, None));
        assert!(out.stable_seen);
        assert_eq!(s.lamp, Some(0), "lamp off at the end");
        // 4 waits between 5 ticks, plus stage 2's none (no busy polls in this model)
        assert_eq!(s.delays, 4 * POLL_INTERVAL_MS);
        let start = s
            .sent
            .iter()
            .position(|p| p == &[2, 4, 0x40, 1, 0x80, 1])
            .unwrap();
        let setup: Vec<Vec<u8>> = s.sent[start..]
            .iter()
            .filter(|p| p[0] != 3)
            .take(SETUP_LEN + 2)
            .cloned()
            .collect();
        let mut t82 = vec![2, 15, 0x40, 12, 0x82];
        t82.extend([0; 10]);
        t82.extend([0xD6, 0x03]); // period 982, as captured
        let expect: Vec<Vec<u8>> = vec![
            vec![2, 4, 0x40, 1, 0x80, 1],
            t82.clone(),
            vec![2, 4, 0x40, 1, 0x80, 0],
            vec![2, 4, 0x40, 1, 0x89, 0],
            vec![2, 6, 0x44, 3, 0x82, 6, 0xFD, 0x0F],
            vec![2, 6, 0x44, 3, 0x82, 0, 0x60, 0],
            vec![2, 6, 0x44, 3, 0x82, 0x0B, 0, 0],
            vec![2, 6, 0x44, 3, 0x82, 4, 0x3E, 0],
            vec![2, 6, 0x44, 3, 0x82, 5, 0x0E, 0x08],
            vec![2, 6, 0x44, 3, 0x82, 1, 0, 0],
            vec![2, 6, 0x44, 3, 0x82, 2, 0, 0],
            vec![2, 6, 0x44, 3, 0x82, 3, 0, 0],
            vec![2, 6, 0x44, 3, 0x82, 0x0A, 0, 0x04],
            vec![2, 6, 0x44, 3, 0x84, 0, 0x78, 0],
            vec![2, 6, 0x44, 3, 0x84, 1, 0x80, 0],
            vec![4, 3, 0x44, 0, 0xA2],
            vec![2, 4, 0x40, 1, 0x80, 1],
            t82,
        ];
        assert_eq!(setup, expect);
        // tick 3: interrupt 0x22 acknowledged, then the DX queue read
        assert_eq!(ticks[2].interrupts, vec![(0x40, 0x22)]);
        assert!(ticks.iter().all(|t| t.conditions.is_empty()));
        let ack = s
            .sent
            .iter()
            .rposition(|p| p == &[2, 5, 0x40, 2, 6, 0, 0x22])
            .unwrap();
        assert!(ack > start);
        assert_eq!(s.sent[ack + 2], vec![1, 3, 0x40, 0x1E, 0x90]);
        // lamp off right after the last tick's reads, then exactly the stage-1 probe
        let probe: Vec<&[u8]> = crate::session::plan(Model::Plus)
            .iter()
            .map(|r| r.packet.bytes())
            .collect();
        let n = s.sent.len();
        let tail: Vec<&[u8]> = s.sent[n - probe.len()..]
            .iter()
            .map(|v| v.as_slice())
            .collect();
        assert_eq!(tail, probe);
        let k = n - probe.len();
        // lamp off: 0x81 zeros, 0x82 zeros, 0x80 = 0 (each followed by its STATUS poll), 0x83
        let mut zero82 = vec![2, 15, 0x40, 12, 0x82];
        zero82.extend([0; 10]);
        zero82.extend([0xD6, 0x03]);
        assert_eq!(s.sent[k - 7], vec![2, 8, 0x40, 5, 0x81, 0, 0, 0, 0, 0]);
        assert_eq!(s.sent[k - 5], zero82);
        assert_eq!(s.sent[k - 3], vec![2, 4, 0x40, 1, 0x80, 0]);
        assert_eq!(s.sent[k - 2], vec![3, 1, 0x40]);
        assert_eq!(s.sent[k - 1], vec![1, 3, 0x40, 1, 0x83]);
        for p in &s.sent {
            assert!(allow_listed(p), "not allow-listed: {p:02X?}");
        }
    }

    /// Error and thermal paths: a NoAck in the set-up while the lamp is on, and a lamp fault
    /// status in the loop, both end with the lamp switched off.
    #[test]
    fn lamp_off_on_error_and_fault() {
        let mut s = Scanner::new();
        s.nak_cmd = 0x89;
        let err = run(&mut s, 5, || false, |_| {}, |_| {}).unwrap_err();
        assert!(matches!(err, LampError::Stage3(_)), "{err}");
        assert_eq!(s.lamp, Some(0));
        assert_eq!(
            s.sent.last().unwrap(),
            &vec![1, 3, 0x40, 1, 0x83],
            "the lamp-off confirmation read is last"
        );
        assert!(s.currents_zero);

        let mut s = Scanner::new();
        // read 1 is the stage-2 probe's, so the fault shows on tick 2
        s.fault_at = 3;
        s.fault_status = 0x52;
        let out = run(&mut s, 120, || false, |_| {}, |_| {}).unwrap();
        assert_eq!(out.ticks, 2);
        assert!(out.stopped.unwrap().contains("bit6"));
        assert_eq!(s.lamp, Some(0));
    }

    /// A light board that ignores the currents write never reports bit 4: `switch_off` makes at
    /// most 10 reads 100 ms apart and fails with the power-cycle message; a working board is
    /// confirmed at the first read.
    #[test]
    fn switch_off_confirms_or_fails() {
        let mut s = Scanner::new();
        s.currents_zero = false;
        let mut n = 0;
        assert_eq!(
            switch_off(&mut s, Model::Plus, &mut |_: &Step| n += 1).unwrap(),
            1
        );
        assert!(s.currents_zero);

        let mut s = Scanner::new();
        s.currents_zero = false;
        s.ignore_81 = true;
        let err = switch_off(&mut s, Model::Plus, &mut |_: &Step| {}).unwrap_err();
        assert!(matches!(err, OffError::NotZero { reads: 10, .. }), "{err}");
        assert!(err.to_string().contains("power-cycle"));
        assert_eq!(s.delays, 9 * OFF_READ_GAP_MS);
        let reads = s
            .sent
            .iter()
            .filter(|p| p[..] == [1, 3, 0x40, 1, 0x83])
            .count();
        assert_eq!(reads, 10);
    }

    /// `lamp-check-on` sends the report's three packets and then no lamp-off.
    #[test]
    fn check_on_leaves_the_lamp_on() {
        let mut s = Scanner::new();
        let (model, status) = check_on(&mut s, [1, 1, 1], |_| {}).unwrap();
        assert_eq!(model, Model::Plus);
        assert_eq!(status & LAMP_STATUS_CURRENTS_ZERO, 0, "currents are on");
        let h: Vec<String> = s.sent.iter().map(|p| crate::session::hex(p)).collect();
        let on = h.iter().position(|x| x == "02 04 40 01 80 01").unwrap();
        assert_eq!(h[on + 2], "02 08 40 05 81 01 00 01 00 01");
        assert_eq!(
            h[on + 4],
            "02 0F 40 0C 82 83 00 00 00 E5 01 00 00 0D 01 A3 02"
        );
        assert_eq!(h.last().unwrap(), "01 03 40 01 83");
        assert_eq!(s.lamp, Some(1));
        assert!(!s.currents_zero);
    }

    /// No stage-3 WRITE/COMMAND uses a forbidden command byte or a bootloader address, and the
    /// thermal assessment follows TLB's limits.
    #[test]
    fn forbidden_bytes_and_limits() {
        for r in allowed() {
            let p = r.packet.bytes();
            assert!(!BOOTLOADER_ADDRS.contains(&p[2]), "{p:02X?}");
            if matches!(p[0], 2 | 4) {
                assert!(
                    !FORBIDDEN_CMDS.contains(&p[4])
                        || (p[4] == 0x97 && init::PICM_ADDRS.contains(&p[2])),
                    "{p:02X?}"
                );
            }
            assert!(safe(&r.packet));
        }
        // bDrvInitCcd's period: Plus 982 (captured `82 … D6 03`), F-135 2455.
        assert_eq!(
            [Model::Plus, Model::F135].map(|m| exact_period(m, INTEGRATION) as u16),
            INIT_PERIOD
        );
        assert_eq!(
            crate::session::hex(LAMP_ON[0][1].packet.bytes()),
            "02 0F 40 0C 82 00 00 00 00 00 00 00 00 00 00 D6 03"
        );
        let warm = LampReading {
            status: 0x12,
            setpoint: 0x280,
            lamp: 0x282,
            board: 0x209,
        };
        assert!(assess(&warm).is_empty());
        let cool = LampReading {
            lamp: 0x280 - 0x19,
            ..warm
        };
        assert_eq!(assess(&cool)[0].tlb_bit, 0x20000);
        assert!(!assess(&cool)[0].fault);
        let hot = LampReading {
            board: 0x371,
            ..warm
        };
        assert_eq!(assess(&hot)[0].tlb_bit, 0x4000000);
    }
}
