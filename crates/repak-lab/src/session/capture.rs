//! Stage 4 of the command session: the first image data. CCD lines are read from the data
//! endpoint (bulk EP 0x86 IN) with the LEDs off, no film and no motion, the way TLB.dll starts
//! the dark part of its run-time corrections. The table with bytes, sources and evidence is
//! docs/design/session.md §8.
//!
//! TLB's dark read [C]: `bCalibrateFindCorrections` 10021590 → `bCalibrateStartDataFlow` 1001fe10
//! (ResetFifos, the ring `ReadFile`, FPGA reg 0 acquire bit on) → `bCalibrateLEDs` 10020dc0
//! (`bDrvLampOff`, then `bCalibrateFindDarkOffset` 1001e1c0: AFE gains 13, offsets 10, then
//! `bGetScanLines` 1001d170 → `bCalibrateFlush` 1001d0d0 = ResetFifos and a discard) →
//! `bCalibrateEndDataFlow` 1001d8e0 (cancel the read, acquire bit off). There is no motor command
//! on that path.
//!
//! Safety: every packet is a fixed allow-listed entry (plus the reg-6 acknowledge of the poll
//! tick, built only by [`super::init::ack_request`]); a compile-time check refuses forbidden
//! command bytes and bootloader addresses. The LEDs are never switched on: the only lamp packet is
//! the LED-enable-off write. Every loop is bounded: at most [`max_transfers`] completed data
//! transfers and [`MAX_TIMEOUTS`] data timeouts of [`DATA_TIMEOUT`] each. Once the stage-2 init
//! has completed, the clean-up (cancel the EP6 transfers, acquire off, FIFO reset) runs whatever
//! happened before it.

use std::time::Duration;

use super::init::{self, all_safe, write};
use super::lamp::{self, LAMP_ON, PICL_FLAG_FAULT, SETUP, Tick, tick};
use super::{Channel, Decode, Model, Packet, ProbeError, Request, Step, run_with};

/// Image data endpoint: EP6 IN, GPIF → AUTOIN 512-byte packets (fx2-firmware.md §6). It is
/// pipe 2 of interface 0, alternate setting 0 (drivers.md §4.3, 3-endpoint layout).
pub const EP_DATA: u8 = 0x86;
/// Bytes per bulk IN transfer: TLB's default ring slot size (`CiConfigTest` constructor
/// 10010b60: +0x60 = 0x5000; the registry may only raise it), which `F135usb2` StartIo submits as
/// one URB of at most 0x5000 bytes, flags IN | short-OK (drivers.md §4.5). 40 packets of 512.
pub const TRANSFER_BYTES: usize = 0x5000;
/// Transfers kept queued on EP 0x86. TLB's default is 1 (`DriverSimultaneousPackets`, constructor
/// value 1, registry range 1..0x80); 4 keeps the endpoint busy while we poll the command channel.
pub const QUEUE_DEPTH: usize = 4;
/// Transfers thrown away after the flush: the ones already queued when the FIFOs were reset
/// may hold data from before it, plus the two passes TLB's consumer drops after
/// `bCalibrateFlush` (`uiGetCorrections` 1001cea0 with the discard count +0x15c = 2).
pub const DISCARD: usize = QUEUE_DEPTH + 2;
/// Wait for one data transfer before it counts as a timeout (no cancel; the transfer stays
/// queued).
pub const DATA_TIMEOUT: Duration = Duration::from_millis(1000);
/// Data timeouts in total after which the read gives up (no lines arrive).
pub const MAX_TIMEOUTS: u32 = 5;
/// A poll tick (FX2 status, interrupts and their acknowledge, lamp reads) every this many
/// completed transfers and after every data timeout.
pub const POLL_EVERY: usize = 8;

/// Pixels per line: FPGA reg 5 − reg 4 = 2062 − 62 with `bDrvInitCcd`'s window (stage 3). TLB's
/// line length is the window height (`CiConfigScan` base-16 entry: height +0x64 = pixel count
/// +0x68 = 2000, offset 0x3E).
pub const PIXELS: usize = 2000;
/// Samples per pixel: R, G, B, pixel-interleaved (`bGetScanLines` 1001d170, no IR mode).
pub const CHANNELS: usize = 3;
/// Bytes per line: 16-bit little-endian samples.
pub const LINE_BYTES: usize = PIXELS * CHANNELS * 2;
/// Default of `dark-read --lines`: TLB averages 0x20 lines per dark-offset pass.
pub const DEFAULT_LINES: usize = 32;
/// Upper bound of `dark-read --lines`.
pub const MAX_LINES: usize = 1000;

/// AFE PGA gain TLB sets for its dark reads: `sub_100201d0(1.2)` = ceil((1 − 1/1.2) × 75.6) = 13
/// (`bCalibrateFindDarkOffset` 1001e1c0, `bCalibrateLEDs` 10020dc0).
pub const DARK_GAIN: u16 = 13;
/// AFE offset TLB starts its dark-offset search with (sign-magnitude, +10), 1001e1c0.
pub const DARK_OFFSET: u16 = 10;
/// FPGA reg 0 after `bDrvInitCcd`: bits 0x20/0x40 (stage 3).
pub const CONTROL_IDLE: u16 = 0x0060;
/// FPGA reg 0 with the acquire bit (bit 0) set: `bDrvCcdAcquireControl(1)` 10029810.
pub const CONTROL_ACQUIRE: u16 = CONTROL_IDLE | 0x0001;

/// PicM WRITE `{reg, u16 LE}` (FPGA 0x82, AFE 0x84).
pub(super) const fn word(m: u8, cmd: u8, reg: u8, v: u16) -> Packet {
    Packet::write(m, cmd, &[reg, v as u8, (v >> 8) as u8])
}

pub(super) const fn ack(name: &'static str, packet: Packet, source: &'static str) -> Request {
    Request {
        name,
        packet,
        source,
        decode: Decode::Ack,
    }
}

const SRC_GAIN: &str =
    "CiScanner::bDrvPutCcdAtoDGains 100298b0, from bCalibrateFindDarkOffset 1001e1c0";
const SRC_OFFSET: &str = "CiScanner::bDrvPutCcdAtoDOffsets 100299c0, from bCalibrateFindDarkOffset 1001e1c0 (first pass)";

/// Number of stage-4 requests per model.
pub const CAPTURE_LEN: usize = 8;
/// Indices into [`CAPTURE`].
pub(super) const ACQUIRE_ON: usize = 0;
const AFE: std::ops::Range<usize> = 1..7;
/// The three gain writes (AFE regs 2-4 = 13) within [`CAPTURE`].
pub(super) const GAINS: std::ops::Range<usize> = 1..4;
pub(super) const ACQUIRE_OFF: usize = 7;

const fn capture(m: u8) -> [Request; CAPTURE_LEN] {
    [
        ack(
            "PicM FPGA reg 0 = 0x0061 (acquire on)",
            word(m, 0x82, 0, CONTROL_ACQUIRE),
            "CiScanner::bDrvCcdAcquireControl 10029810 (1) via bDrvPutCcdFpgaControlReg 10029770, from bCalibrateStartDataFlow 1001fe10",
        ),
        ack(
            "PicM AFE reg 2 (gain) = 13",
            word(m, 0x84, 2, DARK_GAIN),
            SRC_GAIN,
        ),
        ack(
            "PicM AFE reg 3 (gain) = 13",
            word(m, 0x84, 3, DARK_GAIN),
            SRC_GAIN,
        ),
        ack(
            "PicM AFE reg 4 (gain) = 13",
            word(m, 0x84, 4, DARK_GAIN),
            SRC_GAIN,
        ),
        ack(
            "PicM AFE reg 5 (offset) = +10",
            word(m, 0x84, 5, DARK_OFFSET),
            SRC_OFFSET,
        ),
        ack(
            "PicM AFE reg 6 (offset) = +10",
            word(m, 0x84, 6, DARK_OFFSET),
            SRC_OFFSET,
        ),
        ack(
            "PicM AFE reg 7 (offset) = +10",
            word(m, 0x84, 7, DARK_OFFSET),
            SRC_OFFSET,
        ),
        ack(
            "PicM FPGA reg 0 = 0x0060 (acquire off)",
            word(m, 0x82, 0, CONTROL_IDLE),
            "CiScanner::bDrvCcdAcquireControl 10029810 (0), from bCalibrateEndDataFlow 1001d8e0",
        ),
    ]
}

const CAPTURE_TABLE: [[Request; CAPTURE_LEN]; 2] = [capture(0x44), capture(0x24)];

/// Stage-4 requests per model ([`Model::Plus`], [`Model::F135`]): acquire on, AFE gains 2-4,
/// AFE offsets 5-7, acquire off.
pub static CAPTURE: [[Request; CAPTURE_LEN]; 2] = CAPTURE_TABLE;

// Compile-time guard: no stage-4 packet uses a forbidden command byte or a bootloader address.
const _: () = assert!(all_safe(&CAPTURE_TABLE[0]) && all_safe(&CAPTURE_TABLE[1]));

/// Every fixed packet the dark read can send (stages 1-3 and [`CAPTURE`]). The only other
/// packet is the reg-6 acknowledge from [`init::ack_request`].
pub fn allowed() -> impl Iterator<Item = &'static Request> {
    lamp::allowed().chain(CAPTURE.iter().flatten())
}

/// The stage-3 set-up without the LED enable and the 0x82 timings: PicL 0x80 = 0 (LED enable
/// off), 0x89, the FPGA window, AFE regs 0/1, motor stop. The lamp is never switched on.
pub fn dark_setup(model: Model) -> impl Iterator<Item = &'static Request> {
    let on = &LAMP_ON[model.index()];
    SETUP[model.index()]
        .iter()
        .filter(move |r| r.packet != on[0].packet && r.packet != on[1].packet)
}

/// `CiCmdComm::bDrvResetFifos` 1000a730: FX2 0x84 = 2 (GPIF abort, FIFO reset, EP6 re-armed)
/// and PicL 0x8A (re-send the pots and the control word, which is 0: LEDs stay off).
pub fn reset_fifos(model: Model) -> &'static [Request] {
    &lamp::RESET_FIFOS[model.index()]
}

/// The EP 0x86 side. Only bulk IN on [`EP_DATA`]; nothing is ever sent on it.
pub trait DataChannel {
    type Error: std::error::Error + Send + Sync + 'static;
    /// Queue `depth` bulk IN transfers of `len` bytes (a multiple of 512).
    fn start(&mut self, len: usize, depth: usize) -> Result<(), Self::Error>;
    /// Wait at most `timeout` for the oldest queued transfer. On completion, queue one more of
    /// the same length and return the bytes received; `None` on timeout (the transfer stays
    /// queued).
    fn next(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, Self::Error>;
    /// Cancel every queued transfer and wait (bounded) until all have returned.
    fn stop(&mut self) -> Result<(), Self::Error>;
}

/// Per-channel statistics of one line, raw 16-bit sample values.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChannelStats {
    pub min: u16,
    pub mean: f64,
    pub max: u16,
}

/// One parsed line.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    /// Sample index of its first sample (the one with the LSB set) in the kept stream.
    pub start: usize,
    /// Samples skipped before it while looking for the start-of-line bit.
    pub skipped: usize,
    /// R, G, B.
    pub stats: [ChannelStats; CHANNELS],
    /// Samples after the first whose LSB is set too.
    pub inner_lsb: usize,
}

/// The stream cut into lines as `bGetScanLines` 1001d170 does: from the current position, skip
/// samples until one has its LSB set (start of line), take `pixels × 3` samples, continue right
/// after them. Stops after `max_lines`, or when no further start bit or not enough data is left.
pub fn parse_lines(stream: &[u8], pixels: usize, max_lines: usize) -> Vec<Line> {
    let samples = crate::bytes::u16s_from_le(stream);
    let len = pixels * CHANNELS;
    let mut lines = Vec::new();
    let mut pos = 0;
    while lines.len() < max_lines {
        let Some(off) = samples[pos.min(samples.len())..]
            .iter()
            .position(|s| s & 1 != 0)
        else {
            break;
        };
        let start = pos + off;
        if start + len > samples.len() || pixels == 0 {
            break;
        }
        let line = &samples[start..start + len];
        let stats = std::array::from_fn(|c| {
            let ch = line.iter().skip(c).step_by(CHANNELS);
            let (mut min, mut max, mut sum) = (u16::MAX, 0u16, 0u64);
            for &s in ch {
                min = min.min(s);
                max = max.max(s);
                sum += s as u64;
            }
            ChannelStats {
                min,
                mean: sum as f64 / pixels as f64,
                max,
            }
        });
        lines.push(Line {
            start,
            skipped: off,
            stats,
            inner_lsb: line[1..].iter().filter(|s| *s & 1 != 0).count(),
        });
        pos = start + len;
    }
    lines
}

/// Completed transfers the read waits for at most: [`DISCARD`] plus enough for `lines + 1`
/// lines (one spare line for the start-of-line search).
pub fn max_transfers(lines: usize) -> usize {
    DISCARD + ((lines + 1) * LINE_BYTES).div_ceil(TRANSFER_BYTES)
}

/// Result of a dark read whose clean-up and final probe succeeded.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub model: Model,
    /// Transfers completed, including the discarded ones.
    pub transfers: usize,
    /// Of those, shorter than [`TRANSFER_BYTES`] (the FX2 sends whole 512-byte packets only, so
    /// any short transfer is unexpected).
    pub short_transfers: usize,
    pub timeouts: u32,
    /// Bytes thrown away after the flush.
    pub discarded_bytes: usize,
    /// The stream after the discard, exactly as received.
    pub raw: Vec<u8>,
    pub lines: Vec<Line>,
    /// Why the read ended before enough data had arrived (data timeouts, a fault).
    pub stopped: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum DarkError<E: std::error::Error + 'static, D: std::error::Error + 'static> {
    /// The stage-2 init failed; nothing of stage 4 was sent.
    #[error("stage-2 init: {0}")]
    Init(ProbeError<E>),
    /// A command failed during the set-up or the read; the clean-up ran afterwards.
    #[error("{0} (clean-up done: EP6 transfers cancelled, acquire off, FIFOs reset)")]
    Command(ProbeError<E>),
    /// EP 0x86 failed; the clean-up ran afterwards.
    #[error("EP 0x86: {0} (clean-up done: EP6 transfers cancelled, acquire off, FIFOs reset)")]
    Data(D),
    /// The clean-up itself failed.
    #[error("CLEAN-UP FAILED: {err}{main}; power-cycle the scanner")]
    Cleanup { main: String, err: String },
    /// Everything ran and was cleaned up, but the final poll tick or probe failed.
    #[error("final poll/probe: {0}")]
    Probe(ProbeError<E>),
}

pub(super) enum BodyError<E: std::error::Error + 'static, D> {
    Cmd(ProbeError<E>),
    Data(D),
}

impl<E: std::error::Error + 'static, D: std::fmt::Display> std::fmt::Display for BodyError<E, D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BodyError::Cmd(e) => write!(f, "{e}"),
            BodyError::Data(e) => write!(f, "EP 0x86: {e}"),
        }
    }
}

/// A tick that must end the read: PicL fault flag 0x01, or any condition in TLB's fault mask.
/// Warnings are only reported (the LEDs are off).
pub(super) fn fault(model: Model, t: &Tick) -> Option<String> {
    if t.interrupts
        .iter()
        .any(|&(a, f)| a == model.pic_l() && f & PICL_FLAG_FAULT != 0)
    {
        return Some(super::lamp::thermal_stop_text(
            "PicL interrupt flag 0x01 (lamp temperature fault)".into(),
            t,
        ));
    }
    t.conditions.iter().find(|c| c.fault).map(|c| {
        super::lamp::thermal_stop_text(
            format!("fault: {} (TLB status bit {:#x})", c.what, c.tlb_bit),
            t,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn body<C: Channel, D: DataChannel>(
    ch: &mut C,
    data: &mut D,
    model: Model,
    lines: usize,
    started: &mut bool,
    report: &mut impl FnMut(&Step),
    on_tick: &mut impl FnMut(&Tick),
    out: &mut Outcome,
) -> Result<(), BodyError<C::Error, D::Error>> {
    let cap = &CAPTURE[model.index()];
    let before: Vec<&Request> = dark_setup(model).chain(reset_fifos(model)).collect();
    // The stage-3 set-up without the lamp, then bCalibrateStartDataFlow: ResetFifos, the ring
    // ReadFile, acquire on.
    for r in before {
        write(ch, model, r, report).map_err(BodyError::Cmd)?;
    }
    data.start(TRANSFER_BYTES, QUEUE_DEPTH)
        .map_err(BodyError::Data)?;
    *started = true;
    // bCalibrateFindDarkOffset, first pass: gains, offsets; then bCalibrateFlush (ResetFifos).
    let after = std::iter::once(&cap[ACQUIRE_ON])
        .chain(&cap[AFE])
        .chain(reset_fifos(model));
    for r in after {
        write(ch, model, r, report).map_err(BodyError::Cmd)?;
    }
    let mut n_tick = 0u64;
    let r = read_flushed(
        ch,
        data,
        model,
        (lines + 1) * LINE_BYTES,
        &mut n_tick,
        report,
        on_tick,
    )?;
    out.transfers = r.transfers;
    out.short_transfers = r.short_transfers;
    out.timeouts = r.timeouts;
    out.discarded_bytes = r.discarded_bytes;
    out.raw = r.raw;
    out.stopped = r.stopped;
    Ok(())
}

/// One read after a FIFO flush: its counters and the kept stream.
#[derive(Debug, Default)]
pub(super) struct Read {
    pub transfers: usize,
    pub short_transfers: usize,
    pub timeouts: u32,
    pub discarded_bytes: usize,
    pub raw: Vec<u8>,
    /// Why the read ended before `needed` bytes (data timeouts, a fault tick).
    pub stopped: Option<String>,
}

/// The read loop after a flush (transfers already queued): drop the first [`DISCARD`]
/// transfers, then keep data until `needed` bytes have arrived, at most [`DISCARD`] +
/// ⌈needed / [`TRANSFER_BYTES`]⌉ transfers and [`MAX_TIMEOUTS`] timeouts. A poll tick every
/// [`POLL_EVERY`] transfers and after each timeout (numbered on from `n_tick`); a fault tick
/// ends the read.
pub(super) fn read_flushed<C: Channel, D: DataChannel>(
    ch: &mut C,
    data: &mut D,
    model: Model,
    needed: usize,
    n_tick: &mut u64,
    report: &mut impl FnMut(&Step),
    on_tick: &mut impl FnMut(&Tick),
) -> Result<Read, BodyError<C::Error, D::Error>> {
    let max = DISCARD + needed.div_ceil(TRANSFER_BYTES);
    let mut out = Read::default();
    while out.transfers < max && out.raw.len() < needed {
        let poll = match data.next(DATA_TIMEOUT).map_err(BodyError::Data)? {
            Some(buf) => {
                out.transfers += 1;
                if buf.len() < TRANSFER_BYTES {
                    out.short_transfers += 1;
                }
                if out.transfers <= DISCARD {
                    out.discarded_bytes += buf.len();
                } else {
                    out.raw.extend_from_slice(&buf);
                }
                out.transfers % POLL_EVERY == 0
            }
            None => {
                out.timeouts += 1;
                if out.timeouts >= MAX_TIMEOUTS {
                    out.stopped = Some(format!(
                        "{} data timeouts of {} ms: EP 0x86 delivered {} bytes in total",
                        out.timeouts,
                        DATA_TIMEOUT.as_millis(),
                        out.discarded_bytes + out.raw.len()
                    ));
                    return Ok(out);
                }
                true
            }
        };
        if poll {
            *n_tick += 1;
            let t = tick(ch, model, *n_tick, report).map_err(BodyError::Cmd)?;
            on_tick(&t);
            if let Some(why) = fault(model, &t) {
                out.stopped = Some(why);
                return Ok(out);
            }
        }
    }
    Ok(out)
}

/// The dark read: stage-2 init (with its probe), the stage-3 set-up without the lamp, then
/// TLB's dark data flow: ResetFifos, EP6 transfers queued, acquire on, AFE gains/offsets,
/// ResetFifos, [`DISCARD`] transfers dropped, then data until `lines` lines (at most
/// [`MAX_LINES`]) can be cut, with a poll tick every [`POLL_EVERY`] transfers. Then, always:
/// EP6 transfers cancelled, acquire off, ResetFifos; then one poll tick (acknowledges what the
/// PICs raised) and the stage-1 probe.
pub fn run<C: Channel, D: DataChannel>(
    ch: &mut C,
    data: &mut D,
    lines: usize,
    mut report: impl FnMut(&Step),
    mut on_tick: impl FnMut(&Tick),
) -> Result<Outcome, DarkError<C::Error, D::Error>> {
    let lines = lines.clamp(1, MAX_LINES);
    let report = &mut report;
    let model = init::run(ch, &mut *report).map_err(DarkError::Init)?;
    let mut out = Outcome {
        model,
        transfers: 0,
        short_transfers: 0,
        timeouts: 0,
        discarded_bytes: 0,
        raw: Vec::new(),
        lines: Vec::new(),
        stopped: None,
    };
    let mut started = false;
    let main = body(
        ch,
        data,
        model,
        lines,
        &mut started,
        report,
        &mut on_tick,
        &mut out,
    );
    let clean = end_data_flow(ch, data, model, started, report);
    if !clean.is_empty() {
        return Err(DarkError::Cleanup {
            main: after(&main),
            err: clean.join("; "),
        });
    }
    match main {
        Err(BodyError::Cmd(e)) => return Err(DarkError::Command(e)),
        Err(BodyError::Data(e)) => return Err(DarkError::Data(e)),
        Ok(()) => {}
    }
    final_probe(ch, model, report, &mut on_tick).map_err(DarkError::Probe)?;
    out.lines = parse_lines(&out.raw, PIXELS, lines);
    Ok(out)
}

/// The data flow's clean-up, run on every path once the stage-2 init has completed:
/// `bCalibrateEndDataFlow` (cancel the EP6 transfers if they were `started`, acquire off), then
/// ResetFifos so no partial packet stays in the EP6 FIFO (no INPKTEND in Pakon7,
/// fx2-firmware.md §6). The writes stop at the first failure. Returns the failures (empty: all
/// went through).
pub(super) fn end_data_flow<C: Channel, D: DataChannel>(
    ch: &mut C,
    data: &mut D,
    model: Model,
    started: bool,
    report: &mut impl FnMut(&Step),
) -> Vec<String> {
    let mut clean = Vec::new();
    if started {
        if let Err(e) = data.stop() {
            clean.push(format!("EP 0x86 cancel: {e}"));
        }
    }
    let tail = std::iter::once(&CAPTURE[model.index()][ACQUIRE_OFF]).chain(reset_fifos(model));
    for r in tail {
        if let Err(e) = write(ch, model, r, report) {
            clean.push(e.to_string());
            break;
        }
    }
    clean
}

/// What a stop-path error adds about the failure before it: `" (after: {e})"`, or nothing when
/// the main part succeeded.
pub(super) fn after<T, E: std::fmt::Display>(main: &Result<T, E>) -> String {
    match main {
        Ok(_) => String::new(),
        Err(e) => format!(" (after: {e})"),
    }
}

/// The end of a clean run: one poll tick (passed to `on_tick`) and the stage-1 probe.
pub(super) fn final_probe<C: Channel>(
    ch: &mut C,
    model: Model,
    report: &mut impl FnMut(&Step),
    on_tick: &mut impl FnMut(&Tick),
) -> Result<(), ProbeError<C::Error>> {
    let t = tick(ch, model, 0, report)?;
    on_tick(&t);
    run_with(ch, report)?;
    Ok(())
}

/// One line of the planned sequence (for the dry run).
#[derive(Debug, Clone, Copy)]
pub enum Planned {
    /// The stage-2 init ([`init::plan`]) for this model.
    Init(Model),
    /// A fixed write, followed for a PIC by STATUS polls (as in stage 2).
    Write(&'static Request),
    /// Queue [`QUEUE_DEPTH`] bulk IN transfers of [`TRANSFER_BYTES`] on [`EP_DATA`].
    StartData,
    /// The read loop for this many lines.
    Read(usize),
    /// Cancel the queued EP6 transfers and wait for them.
    StopData,
    /// One poll tick ([`lamp::tick_plan`]).
    Tick,
    /// The stage-1 probe.
    Probe(Model),
}

/// The sequence for one model, as the dry run prints it.
pub fn plan(model: Model, lines: usize) -> Vec<Planned> {
    let cap = &CAPTURE[model.index()];
    let mut v = vec![Planned::Init(model)];
    v.extend(dark_setup(model).map(Planned::Write));
    v.extend(reset_fifos(model).iter().map(Planned::Write));
    v.push(Planned::StartData);
    v.push(Planned::Write(&cap[ACQUIRE_ON]));
    v.extend(cap[AFE].iter().map(Planned::Write));
    v.extend(reset_fifos(model).iter().map(Planned::Write));
    v.push(Planned::Read(lines.clamp(1, MAX_LINES)));
    v.push(Planned::StopData);
    v.push(Planned::Write(&cap[ACQUIRE_OFF]));
    v.extend(reset_fifos(model).iter().map(Planned::Write));
    v.push(Planned::Tick);
    v.push(Planned::Probe(model));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::init::{BOOTLOADER_ADDRS, FORBIDDEN_CMDS, ack_request, safe};
    use crate::session::{FX2, hex};
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Debug, thiserror::Error)]
    #[error("model")]
    struct ModelErr;

    type Log = Rc<RefCell<Vec<String>>>;

    /// An F-135 Plus command side that answers every write OK, reads with a warm, idle lamp,
    /// and logs what it is sent.
    struct Scanner {
        log: Log,
        next: Vec<u8>,
        sent: Vec<Vec<u8>>,
    }

    impl Channel for Scanner {
        type Error = ModelErr;
        fn send(&mut self, p: &Packet) -> Result<(), ModelErr> {
            let b = p.bytes().to_vec();
            let a = b[2];
            self.next = match b[0] {
                2 | 4 => vec![7, 2, a, 0],
                3 => vec![3, 2, a, 0],
                1 => {
                    let n = b[3] as usize;
                    let mut d = vec![0u8; n];
                    match (a, b[4]) {
                        (0x40, 0x07) => d.copy_from_slice(b"\x0F\x0A\x05\x00\x0012345\x00\x00"),
                        (0x44, 0x07) => d.copy_from_slice(b"\x10\x06\x05\x00\x0012345\x00\x00"),
                        (FX2, 0x03) => d.copy_from_slice(&[0x0F, 0x03]),
                        (0x40, 0x83) => d[0] = 0x12,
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
            self.log.borrow_mut().push(format!("cmd {}", hex(&b)));
            self.sent.push(b);
            Ok(())
        }
        fn receive(&mut self) -> Result<Vec<u8>, ModelErr> {
            Ok(std::mem::take(&mut self.next))
        }
        fn delay(&mut self, _ms: u64) {}
    }

    /// EP 0x86: serves `stream` in transfers of the requested length once started, then times
    /// out.
    struct Data {
        log: Log,
        stream: Vec<u8>,
        pos: usize,
        len: usize,
        queued: usize,
    }

    impl DataChannel for Data {
        type Error = ModelErr;
        fn start(&mut self, len: usize, depth: usize) -> Result<(), ModelErr> {
            self.log.borrow_mut().push("data start".into());
            (self.len, self.queued) = (len, depth);
            Ok(())
        }
        fn next(&mut self, _t: Duration) -> Result<Option<Vec<u8>>, ModelErr> {
            assert!(self.queued > 0);
            if self.pos >= self.stream.len() {
                return Ok(None);
            }
            let end = (self.pos + self.len).min(self.stream.len());
            let v = self.stream[self.pos..end].to_vec();
            self.pos = end;
            Ok(Some(v))
        }
        fn stop(&mut self) -> Result<(), ModelErr> {
            self.log.borrow_mut().push("data stop".into());
            self.queued = 0;
            Ok(())
        }
    }

    /// `n` dark lines: R0 carries the start bit; every other sample has its LSB clear.
    fn lines_stream(junk: usize, n: usize) -> Vec<u8> {
        let mut s: Vec<u16> = vec![0x0100; junk];
        for i in 0..n {
            for p in 0..PIXELS {
                for c in 0..CHANNELS {
                    let v = (300 + 2 * c as u16 + 2 * (p % 3) as u16 + i as u16 * 2) & !1;
                    s.push(if p == 0 && c == 0 { v | 1 } else { v });
                }
            }
        }
        crate::bytes::u16s_to_le(&s)
    }

    fn allow_listed(p: &[u8]) -> bool {
        let ack = |a, m| ack_request(Model::Plus, a, m, m).map(|r| r.packet);
        allowed().any(|r| r.packet.bytes() == p)
            || [ack(0x40, 0x22)].iter().flatten().any(|k| k.bytes() == p)
            || p == [3, 1, 0x40]
            || p == [3, 1, 0x44]
    }

    /// The dark read against a simulated scanner: TLB's order (FIFO reset, transfers queued,
    /// acquire on, AFE, flush, data, then cancel, acquire off, FIFO reset, tick, probe), the LED
    /// enable never set, every packet allow-listed, lines cut from the kept stream.
    #[test]
    fn dark_read_sequence() {
        let log: Log = Rc::default();
        let mut s = Scanner {
            log: log.clone(),
            next: vec![],
            sent: vec![],
        };
        let mut stream = vec![0u8; DISCARD * TRANSFER_BYTES];
        stream.extend(lines_stream(5, 6));
        let mut d = Data {
            log: log.clone(),
            stream,
            pos: 0,
            len: 0,
            queued: 0,
        };
        let out = run(&mut s, &mut d, 4, |_| {}, |_| {}).unwrap();
        assert_eq!(out.model, Model::Plus);
        assert_eq!(out.stopped, None);
        assert_eq!(out.discarded_bytes, DISCARD * TRANSFER_BYTES);
        assert_eq!(out.lines.len(), 4);
        assert_eq!((out.lines[0].skipped, out.lines[1].skipped), (5, 0));
        assert_eq!(out.lines[0].stats[0].min, 300);
        assert_eq!(out.lines[0].stats[2].max, 308);
        assert!(out.lines.iter().all(|l| l.inner_lsb == 0));

        let log = log.borrow();
        let at = |what: &str| log.iter().position(|e| e == what).unwrap();
        let rat = |what: &str| log.iter().rposition(|e| e == what).unwrap();
        let on = at("cmd 02 06 44 03 82 00 61 00");
        // the last reg-0 = 0x0060 (the first is the stage-3 set-up's)
        let off = rat("cmd 02 06 44 03 82 00 60 00");
        let start = at("data start");
        let stop = at("data stop");
        let gain = at("cmd 02 06 44 03 84 02 0D 00");
        let flush = rat("cmd 02 04 10 01 84 02");
        assert!(start < on && on < gain && gain < stop && stop < off && off < flush);
        // ResetFifos right before the transfers are queued and right after the AFE writes.
        assert_eq!(log[start - 3], "cmd 02 04 10 01 84 02");
        let offs7 = at("cmd 02 06 44 03 84 07 0A 00");
        assert_eq!(log[offs7 + 2], "cmd 02 04 10 01 84 02");
        for p in &s.sent {
            assert!(allow_listed(p), "not allow-listed: {p:02X?}");
            assert_ne!(p.as_slice(), [2, 4, 0x40, 1, 0x80, 1], "LED enable set");
            assert!(
                !(p[0] == 2 && p[2] == 0x40 && p[4] == 0x82),
                "lamp timings sent"
            );
        }
        // ends with the stage-1 probe
        let probe: Vec<&[u8]> = crate::session::plan(Model::Plus)
            .iter()
            .map(|r| r.packet.bytes())
            .collect();
        let n = s.sent.len();
        assert_eq!(
            s.sent[n - probe.len()..]
                .iter()
                .map(|v| v.as_slice())
                .collect::<Vec<_>>(),
            probe
        );
    }

    /// No data at all: the read ends after MAX_TIMEOUTS and still cleans up (acquire off).
    #[test]
    fn no_data_cleans_up() {
        let log: Log = Rc::default();
        let mut s = Scanner {
            log: log.clone(),
            next: vec![],
            sent: vec![],
        };
        let mut d = Data {
            log: log.clone(),
            stream: vec![],
            pos: 0,
            len: 0,
            queued: 0,
        };
        let out = run(&mut s, &mut d, 32, |_| {}, |_| {}).unwrap();
        assert_eq!(out.timeouts, MAX_TIMEOUTS);
        assert!(out.stopped.unwrap().contains("0 bytes"));
        assert!(out.lines.is_empty());
        let log = log.borrow();
        let stop = log.iter().position(|e| e == "data stop").unwrap();
        assert_eq!(log[stop + 1], "cmd 02 06 44 03 82 00 60 00", "acquire off");
    }

    /// Line cutting of a constructed buffer: junk before the first start bit, a stray LSB
    /// inside a line, a truncated last line.
    #[test]
    fn parse_constructed_lines() {
        let mut b = lines_stream(3, 3);
        // a set LSB inside line 1 (sample 10 of it)
        let i = (3 + PIXELS * CHANNELS + 10) * 2;
        b[i] |= 1;
        b.truncate(b.len() - 2);
        let l = parse_lines(&b, PIXELS, 10);
        assert_eq!(l.len(), 2, "the truncated third line is not cut");
        assert_eq!((l[0].start, l[0].skipped), (3, 3));
        assert_eq!(l[1].start, 3 + PIXELS * CHANNELS);
        assert_eq!(l[1].inner_lsb, 1);
        let g = l[0].stats[1];
        assert_eq!((g.min, g.max), (302, 306));
        assert!((g.mean - 304.0).abs() < 0.01, "{}", g.mean);
        assert!(parse_lines(&[0u8; 64], PIXELS, 1).is_empty());
    }

    /// Every stage-4 WRITE avoids the forbidden command bytes and bootloader addresses; no
    /// LED-enable-on or lamp-timing packet is in the dark set-up.
    #[test]
    fn forbidden_bytes() {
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
        for m in Model::ALL {
            let setup: Vec<_> = dark_setup(m).collect();
            assert_eq!(setup.len(), lamp::SETUP_LEN - 2);
            assert!(
                setup
                    .iter()
                    .all(|r| r.packet.cmd() != 0x82 || r.packet.addr() != m.pic_l())
            );
            assert!(
                setup
                    .iter()
                    .any(|r| r.packet.bytes() == [2, 4, m.pic_l(), 1, 0x80, 0])
            );
        }
        assert_eq!(LINE_BYTES, 12000);
        assert_eq!(max_transfers(32), DISCARD + 20);
    }
}
