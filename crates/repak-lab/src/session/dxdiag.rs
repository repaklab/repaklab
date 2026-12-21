//! Read-only diagnosis of the film-guide (DX) sensors: the PicL data-EEPROM DX table and the
//! live ADC readings (docs/re/capture-xp.md §4).
//!
//! - DX table: for each data-EEPROM address 2..=0x0D, `WRITE PicL 0x0B = {address}` (NL050A's raw
//!   data-EEPROM *read*: it copies that byte into the reply buffer, pic-firmware.md §3.1), the
//!   STATUS polls TLB sends after any PIC write, then `READ PicL 0x07` (1 byte, the reply buffer).
//!   Addresses 2-5 are the DX levels, 6-9 the guide thresholds (6 = channel 0, 8 = channel 2),
//!   0x0A-0x0D the DX pot values. 0x0B is not sent by the original software; the user approved
//!   this read (2026-12-06).
//! - Live readings: `READ PicL 0x93`, 4 bytes = the latest readings of ADC channels 0-3, as TLB's
//!   track test reads them (also in the run-5 capture). The PIC answers with an error until it has
//!   taken enough samples, so an error reply is reported and the read repeated, not fatal.
//!
//! [`run`] writes nothing: 0x0B and 0x07 only read, and the compile-time check below refuses any
//! forbidden command byte or bootloader address.
//!
//! [`set_thresholds`] is the one write of this module: the guide-threshold step (docs/design/
//! session.md §10.11). It reads the EEPROM bytes 2..9 and 16 live samples with the film path
//! empty, computes new thresholds for the two guide channels, and sends PicL `WRITE 0x95` (8 bytes
//! to the PIC's RAM, never to its EEPROM; NL050A handler 0x3E0E). [`set_levels`] is the only
//! builder of that packet (it also sets the DX clock slicers, bytes 0 and 2, to 0.3125 x the
//! empty-gate reading: work/reports/dx-read.txt 5.1, and the DX data slicers, bytes 1 and 3, to
//! 0.4 x the empty data-channel reading: [`data_for`]); the compile-time check below pins its
//! command byte to 0x95 and shows
//! that the EEPROM-writing relatives (0x92, 0x94, 0x0A, 0x08) stay forbidden.

use super::init::{ack_request, safe, write};
use super::lamp::DX_READ;
use super::{
    Channel, Decode, FX2_STATUS, Model, PIC_READS, Packet, ProbeError, Reply, Request, Step,
    find_picm, interpret, step, transact,
};

/// The DX table in the PicL data EEPROM (capture-xp.md §4.2).
pub const TABLE: std::ops::RangeInclusive<u8> = 0x02..=0x0D;
/// Live-reading samples and the gap between them.
pub const SAMPLES: u32 = 10;
pub const SAMPLE_GAP_MS: u64 = 200;

const EE_READ: u8 = 0x0B;
const FETCH: u8 = 0x07;
const LIVE: u8 = 0x93;

/// `02 04 <PicL> 01 0B <address>`: put data-EEPROM byte `address` into the reply buffer.
pub const fn ee_select(l: u8, address: u8) -> Request {
    Request {
        name: "PicL data-EEPROM read select (WRITE 0x0B = addr)",
        packet: Packet::write(l, EE_READ, &[address]),
        source: "NL050A handler for 0x0B (raw data-EEPROM read, pic-firmware.md §3.1); not sent by TLB",
        decode: Decode::Ack,
    }
}

/// `01 03 <PicL> 01 07`: the reply buffer, 1 byte.
pub const fn ee_fetch(l: u8) -> Request {
    Request {
        name: "PicL reply buffer (READ 0x07, 1 byte)",
        packet: Packet::read(l, 1, FETCH),
        source: "NL050A 0x07 (return the reply buffer), as bDrvGetDevInfo fetches DevInfo",
        decode: Decode::Raw,
    }
}

/// `01 03 <PicL> 04 93`: ADC channels 0-3.
pub const fn live(l: u8) -> Request {
    Request {
        name: "PicL sensor readings (READ 0x93, 4 bytes)",
        packet: Packet::read(l, 4, LIVE),
        source: "TLB track test (bDrvGetRegisterArray 0x93); capture run 5",
        decode: Decode::Raw,
    }
}

const _: () = {
    let mut a = *TABLE.start();
    while a <= *TABLE.end() {
        assert!(safe(&ee_select(0x40, a).packet) && safe(&ee_select(0x20, a).packet));
        a += 1;
    }
    assert!(safe(&ee_fetch(0x40).packet) && safe(&live(0x40).packet));
    assert!(safe(&ee_fetch(0x20).packet) && safe(&live(0x20).packet));
    // The one write: set_levels builds exactly `WRITE PicL 0x95` with 8 data bytes, and the
    // allow-list lets it through; the EEPROM-writing commands next to it stay refused.
    let mut i = 0;
    while i < 2 {
        let l = [0x40, 0x20][i];
        let p = set_levels(l, &[0; 8]).packet;
        assert!(p.bytes[0] == super::WRITE && p.bytes[1] == 11 && p.bytes[3] == 8);
        assert!(p.bytes[2] == l && p.bytes[4] == SET_LEVELS && SET_LEVELS == 0x95);
        assert!(safe(&p));
        let mut j = 0;
        while j < 4 {
            let cmd = [0x92, 0x94, 0x0A, 0x08][j];
            assert!(!safe(&Packet::write(l, cmd, &[0; 8])));
            assert!(!safe(&Packet::write(l, cmd, &[0])));
            j += 1;
        }
        i += 1;
    }
};

/// RAM-only write of the DX levels and guide thresholds (`WRITE PicL 0x95`, 8 bytes in the
/// layout of EEPROM 2..9). The only place this packet is built.
pub const fn set_levels(l: u8, levels: &[u8; 8]) -> Request {
    Request {
        name: "PicL DX levels + guide thresholds to RAM (WRITE 0x95, 8 bytes)",
        packet: Packet::write(l, SET_LEVELS, levels),
        source: "NL050A handler 0x3E0E (eight bytes to RAM 0x166..0x16D, no EEPROM); not sent by TLB",
        decode: Decode::Ack,
    }
}

const SET_LEVELS: u8 = 0x95;

/// Guide-threshold step parameters (work/reports/dx-threshold-cal.txt item 4).
pub const THRESH_SAMPLES: usize = 16;
/// Attempts at those samples (an error reply "not enough samples yet" is not a sample).
pub const THRESH_ATTEMPTS: usize = 32;
pub const THRESH_GAP_MS: u64 = 20;
/// Fewest usable samples for the step to run.
pub const MIN_SAMPLES: usize = 8;
/// A guide channel that spreads more than this over the samples: something moves in the gate.
pub const SPREAD_MAX: u8 = 6;
/// A guide channel whose minimum is lower: covered or a weak sensor.
pub const EMPTY_MIN: u8 = 124;
/// Lowest threshold ever set (the brightest film reading seen is 76; Kodak needs empty > film + 32).
pub const THRESH_FLOOR: u8 = 108;
/// Wait after the 0x95 write before reading reg 2, then the reg-2 read budget (one per 20 ms).
pub const FOLLOW_MS: u64 = 50;
pub const FLAG_POLLS: usize = 10;
/// Most 0x90 reads to drain the DX event queue.
pub const DRAIN_MAX: usize = 8;
/// PicL interrupt flag "DX event queued" (reg 2 bit 5).
pub const DX_FLAG: u8 = 0x20;
/// Indexes of the guide thresholds (channel 0, channel 2) in the 8 levels bytes (EEPROM 6, 8).
const THR_IDX: [usize; 2] = [4, 6];
/// Guide channels in the live readings.
const GUIDE_CH: [usize; 2] = [0, 2];

/// `T = Emin - (Emin >> 3)`, at least [`THRESH_FLOOR`], at most `Emin - 8`.
pub fn threshold_for(emin: u8) -> u8 {
    let mut t = emin - (emin >> 3);
    if t < THRESH_FLOOR {
        t = THRESH_FLOOR;
    }
    let ceiling = emin.saturating_sub(8);
    if t > ceiling {
        t = ceiling;
    }
    t
}

/// What the step decided to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Leave the firmware's thresholds alone; the reason.
    Skip(String),
    /// Send these 8 bytes (EEPROM 2..9 with the new clock levels in [0] and [2], the new data
    /// levels in [1] and [3] and the new thresholds in [4] and [6]). `dx_off[n]` is set when the clock level of side `n` (0 top,
    /// 1 bottom) was not valid and the EEPROM value is kept: DX cannot be read there.
    /// `covered[n]` is set when guide channel `n` (0 = channel 0, 1 = channel 2) read covered
    /// (film waiting at the entry lies over channel 2): its threshold and clock level keep the
    /// EEPROM values; the other channel is still set.
    Apply {
        levels: [u8; 8],
        dx_off: [bool; 2],
        covered: [bool; 2],
    },
}

/// Indexes of the clock levels (channel 0, channel 2) in the 8 levels bytes (EEPROM 2, 4).
const CLOCK_IDX: [usize; 2] = [0, 2];
/// Indexes of the data levels (channel 1, channel 3) in the 8 levels bytes (EEPROM 3, 5).
const DATA_IDX: [usize; 2] = [1, 3];
/// Valid range of a computed data level.
pub const DATA_RANGE: std::ops::RangeInclusive<u8> = 16..=200;

/// Data slicer from the data channel's empty-gate minimum: 0.4 x the reading, `(E * 2) / 5`.
///
/// Between codes the firmware compares the data channel with this plain RAM level whenever its
/// minimum tracker has been reset (clock bright > 11 rounds; NL050A 0x5180-0x51C6 top,
/// 0x546A-0x54B0 bottom; function_040 0x467E-0x46AC takes min(level, tracker + 16), the level
/// alone for a reset tracker). The EEPROM levels (147 top, 63 bottom on this unit) lie above a
/// Kodak Portra 160 film base (ch1 140-144, ch3 37-38): every gap then reads as a dark bar and
/// no sync is found (work/reports/dx-reader-sim.txt; model decodes 95-14 with 97 / 27).
pub fn data_for(emin: u8) -> u8 {
    ((emin as u16 * 2) / 5) as u8
}

/// [`data_for`] if it lies in [`DATA_RANGE`], else `None` (keep the EEPROM level).
pub fn data_checked(emin: u8) -> Option<u8> {
    Some(data_for(emin)).filter(|d| DATA_RANGE.contains(d))
}
/// Valid range of a computed clock level (docs: work/reports/dx-read.txt 5.1).
pub const CLOCK_RANGE: std::ops::RangeInclusive<u8> = 24..=96;

/// Clock slicer from the empty-gate minimum: 0.3125 x the reading, `(Emin * 5) >> 4`.
pub fn clock_for(emin: u8) -> u8 {
    ((emin as u16 * 5) >> 4) as u8
}

/// [`clock_for`] if it lies in [`CLOCK_RANGE`], else `None` (keep the EEPROM level).
pub fn clock_checked(emin: u8) -> Option<u8> {
    Some(clock_for(emin)).filter(|lc| CLOCK_RANGE.contains(lc))
}

/// Decide from the EEPROM bytes 2..9 and the live samples (all four channels each).
pub fn decide(ee: &[u8; 8], samples: &[[u8; 4]]) -> Decision {
    if samples.len() < MIN_SAMPLES {
        return Decision::Skip(format!(
            "only {} usable 0x93 samples (need {MIN_SAMPLES})",
            samples.len()
        ));
    }
    if ee[0] == 0x00 || ee[0] == 0xFF {
        return Decision::Skip(format!(
            "EEPROM[2] = {:#04x}: the PIC would have loaded its defaults; something is odd",
            ee[0]
        ));
    }
    let mut levels = *ee;
    let mut changed = false;
    let mut dx_off = [false; 2];
    let mut covered = [false; 2];
    for (n, c) in GUIDE_CH.into_iter().enumerate() {
        let min = samples.iter().map(|s| s[c]).min().unwrap_or(0);
        let max = samples.iter().map(|s| s[c]).max().unwrap_or(0);
        if max - min > SPREAD_MAX {
            return Decision::Skip(format!(
                "guide channel {c} spreads {min}..{max} (more than {SPREAD_MAX}): something moves in the gate"
            ));
        }
        if min < EMPTY_MIN {
            // Covered (film waiting over it) or a weak sensor: keep this channel's EEPROM
            // values, set the other one.
            covered[n] = true;
            dx_off[n] = true;
            continue;
        }
        let t = threshold_for(min);
        if t < ee[THR_IDX[n]] {
            levels[THR_IDX[n]] = t;
            changed = true;
        }
        // The clock slicer (RAM 0x166 / 0x168): the one level we deliberately change besides the
        // thresholds. Out of range: keep the EEPROM value, DX is not read on that side.
        match clock_checked(min) {
            Some(lc) => {
                if lc != ee[CLOCK_IDX[n]] {
                    levels[CLOCK_IDX[n]] = lc;
                    changed = true;
                }
                // The data slicer of the same side, from its data channel (c + 1); only from a
                // steady reading (as the guide channel's spread check), else the EEPROM level.
                let dmin = samples.iter().map(|s| s[c + 1]).min().unwrap_or(0);
                let dmax = samples.iter().map(|s| s[c + 1]).max().unwrap_or(0);
                if dmax - dmin <= SPREAD_MAX
                    && let Some(ld) = data_checked(dmin)
                    && ld != ee[DATA_IDX[n]]
                {
                    levels[DATA_IDX[n]] = ld;
                    changed = true;
                }
            }
            None => dx_off[n] = true,
        }
    }
    if covered == [true, true] {
        Decision::Skip(format!(
            "both guide channels read below {EMPTY_MIN}: covered, or weak sensors"
        ))
    } else if changed {
        Decision::Apply {
            levels,
            dx_off,
            covered,
        }
    } else {
        Decision::Skip("the computed thresholds are not below the current ones".into())
    }
}

/// Everything the step saw and did.
#[derive(Debug, Clone)]
pub struct Guide {
    /// EEPROM bytes 2..9.
    pub ee: [u8; 8],
    pub readings: Vec<[u8; 4]>,
    pub decision: Decision,
    /// Reg 2 showed flag 0x20 after the write.
    pub flag_seen: bool,
    /// `(type byte, mask)` of each queued event drained from 0x90.
    pub events: Vec<[u8; 2]>,
    /// The reg-6 acknowledge was sent.
    pub acked: bool,
    /// 0x90 byte 3 after the acknowledge (bits 4/5 set = a guide sensor reads "film").
    pub state: Option<u8>,
    /// One 0x93 sample after the acknowledge.
    pub check: Option<[u8; 4]>,
    /// `None` unless the thresholds were applied.
    pub confirmed: Option<bool>,
}

impl Guide {
    /// Old and new thresholds of channels 0 and 2, if applied.
    pub fn thresholds(&self) -> Option<([u8; 2], [u8; 2])> {
        let Decision::Apply { levels, .. } = &self.decision else {
            return None;
        };
        Some((
            THR_IDX.map(|i| self.ee[i]),
            THR_IDX.map(|i| levels[i]),
        ))
    }

    /// Human-readable lines for the console and summary.txt.
    pub fn lines(&self) -> Vec<String> {
        let range = |c: usize| {
            let v = self.readings.iter().map(|s| s[c]);
            format!("{}..{}", v.clone().min().unwrap_or(0), v.max().unwrap_or(0))
        };
        let mut v = vec![format!(
            "guide thresholds: EEPROM 2..9 = {}; {} samples, channel 0 {}, channel 1 {}, channel 2 {}, channel 3 {}",
            super::hex(&self.ee),
            self.readings.len(),
            range(0),
            range(1),
            range(2),
            range(3)
        )];
        match (&self.decision, self.thresholds()) {
            (Decision::Skip(why), _) => v.push(format!(
                "guide thresholds: not changed ({why}); LED calibration continues"
            )),
            (
                Decision::Apply {
                    levels,
                    dx_off,
                    covered,
                },
                Some((old, new)),
            ) => {
                v.push(format!(
                    "DX clock levels: top {} -> {}, bottom {} -> {}; data levels: top {} -> {}, bottom {} -> {} (RAM only)",
                    self.ee[0], levels[0], self.ee[2], levels[2], self.ee[1], levels[1], self.ee[3], levels[3]
                ));
                for (n, c) in GUIDE_CH.into_iter().enumerate() {
                    if covered[n] {
                        v.push(format!(
                            "guide channel {c} read covered (below {EMPTY_MIN}): its EEPROM threshold and clock level are kept"
                        ));
                    }
                }
                for (n, side) in ["top", "bottom"].into_iter().enumerate() {
                    if dx_off[n] {
                        v.push(format!("DX reading disabled on {side}"));
                    }
                }
                v.push(format!(
                    "guide thresholds: channel 0 {} -> {}, channel 2 {} -> {} (RAM only): {}",
                    old[0],
                    new[0],
                    old[1],
                    new[1],
                    set_levels(0x40, levels).packet
                ));
                let ev: Vec<String> = self
                    .events
                    .iter()
                    .map(|e| format!("{:02X}/{:02X}", e[0], e[1]))
                    .collect();
                v.push(format!(
                    "guide thresholds: reg 2 flag 0x20 {}, events [{}], acknowledge {}, 0x90 state {}, check reading {}",
                    if self.flag_seen { "seen" } else { "NOT seen" },
                    ev.join(" "),
                    if self.acked { "sent" } else { "not sent" },
                    self.state.map_or("-".into(), |s| format!("{s:#04x}")),
                    self.check.map_or("-".into(), |c| format!("{}/{}", c[0], c[2]))
                ));
                v.push(if self.confirmed == Some(true) {
                    "guide thresholds: CONFIRMED (no guide sensor reads film, readings above both thresholds)".into()
                } else {
                    "guide thresholds: NOT CONFIRMED (a guide sensor still reads covered, or the follow-up was incomplete); not retried, LED calibration continues".into()
                });
            }
            _ => {}
        }
        v
    }
}

/// `(header status, data)` of an answered read.
type Answer = Option<(u8, Vec<u8>)>;
/// `(byte 3, queued records, queue empty)` of one 0x90 read.
type Events = Option<(u8, Vec<[u8; 2]>, bool)>;

/// A read that tolerates the PIC's error reply: reported, `None`, not fatal.
fn soft<C: Channel>(
    ch: &mut C,
    req: &Request,
    report: &mut impl FnMut(&Step),
) -> Result<Answer, ProbeError<C::Error>> {
    let (raw, reply) = transact(ch, req)?;
    let answer = interpret(req, &reply);
    let ok = answer.is_ok();
    report(&Step {
        request: *req,
        raw,
        answer: answer.unwrap_or_else(|e| format!("not answered: {e}")),
    });
    Ok(match reply {
        Reply::Data { status, data } if ok => Some((status, data)),
        _ => None,
    })
}

/// Up to `attempts` reads of 0x93, `gap` ms apart, until `want` usable samples.
fn sample_live<C: Channel>(
    ch: &mut C,
    l: u8,
    want: usize,
    attempts: usize,
    gap: u64,
    report: &mut impl FnMut(&Step),
) -> Result<Vec<[u8; 4]>, ProbeError<C::Error>> {
    let req = live(l);
    let mut v = Vec::new();
    for _ in 0..attempts {
        if v.len() >= want {
            break;
        }
        if let Some((_, d)) = soft(ch, &req, report)? {
            v.push(four(&d));
        }
        ch.delay(gap);
    }
    Ok(v)
}

/// One live reading (0x93, read-only) of channels 0-3; `None` when the PIC answered busy.
pub fn read_live<C: Channel>(
    ch: &mut C,
    l: u8,
    report: &mut impl FnMut(&Step),
) -> Result<Option<[u8; 4]>, ProbeError<C::Error>> {
    Ok(soft(ch, &live(l), report)?.map(|(_, d)| four(&d)))
}

/// Channels 0-3 of a 0x93 reply.
fn four(d: &[u8]) -> [u8; 4] {
    [d[0], d[1], d[2], d[3]]
}

/// One PicL data-EEPROM byte: select `addr` (0x0B), then fetch it (0x07).
fn read_ee_byte<C: Channel>(
    ch: &mut C,
    model: Model,
    addr: u8,
    report: &mut impl FnMut(&Step),
) -> Result<u8, ProbeError<C::Error>> {
    let l = model.pic_l();
    write(ch, model, &ee_select(l, addr), report)?;
    Ok(step(ch, &ee_fetch(l), report)?.into_data().1[0])
}

/// One 0x90 read: `(byte 3, records)`; empty queue = `d2 <= 1` and bytes 4..8 zero.
fn read_events<C: Channel>(
    ch: &mut C,
    model: Model,
    report: &mut impl FnMut(&Step),
) -> Result<Events, ProbeError<C::Error>> {
    let Some((_, d)) = soft(ch, &DX_READ[model.index()], report)? else {
        return Ok(None);
    };
    let empty = d[2] <= 1 && d[4..8].iter().all(|b| *b == 0);
    let mut recs = Vec::new();
    if !empty {
        for i in 0..(d[2] as usize).min(5) {
            recs.push([d[3 + 5 * i], d[4 + 5 * i]]);
        }
    }
    Ok(Some((d[3], recs, empty)))
}

/// The guide-threshold step; see the module docs. Run with the film path empty and the LEDs
/// off. A transport or write failure is an error; an unconfirmed result is not.
pub fn set_thresholds<C: Channel>(
    ch: &mut C,
    model: Model,
    report: &mut impl FnMut(&Step),
) -> Result<Guide, ProbeError<C::Error>> {
    let l = model.pic_l();
    let mut ee = [0u8; 8];
    for (i, a) in (2..=9u8).enumerate() {
        ee[i] = read_ee_byte(ch, model, a, report)?;
    }
    let readings = sample_live(ch, l, THRESH_SAMPLES, THRESH_ATTEMPTS, THRESH_GAP_MS, report)?;
    let decision = decide(&ee, &readings);
    let mut g = Guide {
        ee,
        readings,
        decision,
        flag_seen: false,
        events: Vec::new(),
        acked: false,
        state: None,
        check: None,
        confirmed: None,
    };
    let Decision::Apply {
        levels, covered, ..
    } = g.decision.clone()
    else {
        return Ok(g);
    };
    write(ch, model, &set_levels(l, &levels), report)?;
    ch.delay(FOLLOW_MS);
    let reg2 = &PIC_READS[model.index()][3];
    let mut flags = 0;
    for n in 0..FLAG_POLLS {
        if n > 0 {
            ch.delay(20);
        }
        step(ch, &FX2_STATUS, report)?;
        if let Some((_, d)) = soft(ch, reg2, report)? {
            flags = d[0];
        }
        if flags & DX_FLAG != 0 {
            break;
        }
    }
    g.flag_seen = flags & DX_FLAG != 0;
    for _ in 0..DRAIN_MAX {
        match read_events(ch, model, report)? {
            Some((_, recs, empty)) => {
                g.events.extend(recs);
                if empty {
                    break;
                }
            }
            None => break,
        }
    }
    if g.flag_seen
        && let Some(ack) = ack_request(model, l, flags, DX_FLAG)
    {
        write(ch, model, &ack, report)?;
        g.acked = true;
    }
    g.state = read_events(ch, model, report)?.map(|(s, _, _)| s);
    g.check = sample_live(ch, l, 1, 3, THRESH_GAP_MS, report)?.first().copied();
    let new = THR_IDX.map(|i| levels[i]);
    // A covered channel still reads "film" afterwards: check only the channels that were set
    // (the state bits are tested only when neither is covered, their per-channel mapping is not
    // decoded).
    let clear = |n: usize, v: u8| covered[n] || v > new[n];
    g.confirmed = Some(
        g.state
            .is_some_and(|s| covered != [false, false] || s & 0x30 == 0)
            && g.check.is_some_and(|c| clear(0, c[0]) && clear(1, c[2])),
    );
    Ok(g)
}

/// Standalone: find the model (PicM ping), then the step.
pub fn run_set_thresholds<C: Channel>(
    ch: &mut C,
    mut report: impl FnMut(&Step),
) -> Result<(Model, Guide), ProbeError<C::Error>> {
    let report = &mut report;
    let model = find_picm(ch, report)?;
    let g = set_thresholds(ch, model, report)?;
    Ok((model, g))
}

/// What the diagnosis read.
#[derive(Debug, Clone)]
pub struct Diag {
    pub model: Model,
    /// `(address, value)` for each address of [`TABLE`].
    pub table: Vec<(u8, u8)>,
    /// ADC channels 0-3 per successful sample.
    pub live: Vec<[u8; 4]>,
}

/// Gap between `watch` samples, ms (the original's Film Track Test polled 0x93 about every 7 ms).
pub const WATCH_GAP_MS: u64 = 8;
/// Longest `watch`, seconds.
pub const WATCH_MAX_SECS: u32 = 120;

/// The model and the samples (channels 0-3 each) of [`watch`].
pub type Watch = (Model, Vec<[u8; 4]>);

/// The PicM ping (for the model), then live readings (0x93 only, read-only) every
/// [`WATCH_GAP_MS`] for `secs` seconds (at most [`WATCH_MAX_SECS`]), for moving the film by
/// hand past the sensors. `report` sees only the ping; the samples are not reported one by one.
pub fn watch<C: Channel>(
    ch: &mut C,
    secs: u32,
    mut report: impl FnMut(&Step),
) -> Result<Watch, ProbeError<C::Error>> {
    let model = find_picm(ch, &mut report)?;
    let n = (secs.min(WATCH_MAX_SECS) as u64 * 1000 / WATCH_GAP_MS) as usize;
    let samples = sample_live(ch, model.pic_l(), n, n, WATCH_GAP_MS, &mut |_| {})?;
    Ok((model, samples))
}

/// The PicM ping (for the model), the DX table, then [`SAMPLES`] live readings.
pub fn run<C: Channel>(
    ch: &mut C,
    mut report: impl FnMut(&Step),
) -> Result<Diag, ProbeError<C::Error>> {
    let report = &mut report;
    let model = find_picm(ch, report)?;
    let l = model.pic_l();
    let mut table = Vec::new();
    for a in TABLE {
        table.push((a, read_ee_byte(ch, model, a, report)?));
    }
    let samples = sample_live(ch, l, SAMPLES as usize, SAMPLES as usize, SAMPLE_GAP_MS, report)?;
    Ok(Diag {
        model,
        table,
        live: samples,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The packets on the wire: the select is the documented read form, never 0x0A (the write).
    #[test]
    fn packets() {
        assert_eq!(ee_select(0x40, 6).packet.bytes(), [0x02, 0x04, 0x40, 0x01, 0x0B, 0x06]);
        assert_eq!(ee_fetch(0x40).packet.bytes(), [0x01, 0x03, 0x40, 0x01, 0x07]);
        assert_eq!(live(0x40).packet.bytes(), [0x01, 0x03, 0x40, 0x04, 0x93]);
    }

    const TODAY: [u8; 8] = [0x83, 0x93, 0x58, 0x3F, 0xE6, 0xF3, 0xD3, 0xC7];

    fn readings(ch0: u8, ch2: u8) -> Vec<[u8; 4]> {
        (0..16u8).map(|i|[ch0 + (i % 2), 140, ch2 + (i % 3), 141]).collect()
    }

    /// Today's EEPROM and empty readings 164 / 174 give the packet from the analysis.
    #[test]
    fn packet_for_todays_values() {
        let Decision::Apply { levels, dx_off, .. } = decide(&TODAY, &readings(164, 174)) else {
            panic!("should apply")
        };
        assert_eq!(dx_off, [false, false]);
        // Clock 51 / 54, data 0.4 x 140 / 141 = 56 / 56, thresholds 144 / 153.
        assert_eq!(
            super::super::hex(set_levels(0x40, &levels).packet.bytes()),
            "02 0B 40 08 95 33 38 36 38 90 F3 99 C7"
        );
        assert_eq!((clock_for(164), clock_for(174)), (51, 54));
        // 2026-12-08 empty gate ch1 242, ch3 67: data levels 96 / 26 (the model decodes the
        // Portra 160 traces with these; the EEPROM's 147 / 63 decode nothing).
        assert_eq!((data_for(242), data_for(67)), (96, 26));
        assert_eq!((data_checked(39), data_checked(40), data_checked(255)), (None, Some(16), Some(102)));
        // Validity: a computed clock level outside 24..=96 keeps the EEPROM value and disables DX.
        assert_eq!(
            (clock_checked(76), clock_checked(77), clock_checked(255), clock_checked(60)),
            (None, Some(24), Some(79), None)
        );
        assert_eq!(threshold_for(164), 144);
        assert_eq!(threshold_for(124), 109);
        assert_eq!(threshold_for(120), 108, "floor");
    }

    #[test]
    fn skip_rules() {
        let skip = |d: Decision| matches!(d, Decision::Skip(_));
        assert!(skip(decide(&TODAY, &readings(164, 174)[..4])), "too few samples");
        let mut moving = readings(164, 174);
        moving[5][2] = 190;
        assert!(skip(decide(&TODAY, &moving)), "spread over 6");
        // Film waiting at the entry covers channel 2 (seen on hardware: 78): channel 0 is still
        // set, channel 2 keeps its EEPROM threshold and clock level.
        let Decision::Apply {
            levels,
            dx_off,
            covered,
        } = decide(&TODAY, &readings(163, 78))
        else {
            panic!("channel 0 still applies")
        };
        assert_eq!((covered, dx_off), ([false, true], [false, true]));
        assert_eq!(
            super::super::hex(set_levels(0x40, &levels).packet.bytes()),
            "02 0B 40 08 95 32 38 58 3F 8F F3 D3 C7"
        );
        assert!(skip(decide(&TODAY, &readings(100, 78))), "both covered");
        let mut low = TODAY;
        low[4] = 140;
        low[6] = 150;
        let Decision::Apply { levels, .. } = decide(&low, &readings(164, 174)) else {
            panic!("the clock levels still change")
        };
        assert_eq!((levels[4], levels[6]), (140, 150), "thresholds not lowered stay");
        let mut same = low;
        same[0] = 51;
        same[2] = 54;
        same[1] = 56;
        same[3] = 56;
        assert!(skip(decide(&same, &readings(164, 174))), "nothing to change");
        let mut half = TODAY;
        half[4] = 100;
        let Decision::Apply { levels, .. } = decide(&half, &readings(164, 174)) else {
            panic!("channel 2 still lowers")
        };
        assert_eq!((levels[4], levels[6]), (100, 153), "a threshold is never raised");
        let mut blank = TODAY;
        blank[0] = 0xFF;
        assert!(skip(decide(&blank, &readings(164, 174))));
    }

    #[derive(Debug, thiserror::Error)]
    #[error("scripted")]
    struct ScriptErr;

    /// A scripted PicL: EEPROM, empty-gate readings, a type-8 event pair after the 0x95 write,
    /// flag 0x20 until acknowledged.
    #[derive(Default)]
    struct Pic {
        sent: Vec<Vec<u8>>,
        next: Vec<u8>,
        select: usize,
        wrote: bool,
        flag: bool,
        drained: bool,
        acked: bool,
    }

    impl Channel for Pic {
        type Error = ScriptErr;
        fn send(&mut self, p: &Packet) -> Result<(), ScriptErr> {
            let b = p.bytes().to_vec();
            let a = b[2];
            self.sent.push(b.clone());
            self.next = match b[0] {
                2 => {
                    match b[4] {
                        0x0B => self.select = b[5] as usize - 2,
                        0x95 => {
                            self.wrote = true;
                            self.flag = true;
                        }
                        0x06 => {
                            self.flag = false;
                            self.acked = true;
                        }
                        _ => {}
                    }
                    vec![7, 2, a, 0]
                }
                3 => vec![3, 2, a, 0],
                _ => {
                    let n = b[3] as usize;
                    let mut d = vec![0u8; n];
                    match b[4] {
                        0x07 => d[0] = TODAY[self.select],
                        0x93 => d.copy_from_slice(&[164, 140, 174, 141]),
                        0x02 => d[0] = if self.flag { 0x20 } else { 0 },
                        0x90 if self.wrote && !self.drained => {
                            self.drained = true;
                            d[2] = 2;
                            d[3..5].copy_from_slice(&[8, 1]);
                            d[8..10].copy_from_slice(&[8, 2]);
                        }
                        0x90 => d[2] = 1,
                        _ => {}
                    }
                    let mut v = vec![1, n as u8 + 2, a, 0x08];
                    v.extend(d);
                    v
                }
            };
            Ok(())
        }
        fn receive(&mut self) -> Result<Vec<u8>, ScriptErr> {
            Ok(std::mem::take(&mut self.next))
        }
        fn delay(&mut self, _ms: u64) {}
    }

    /// The whole step on a scripted PIC: only allowed packets, one 0x95 with the right bytes,
    /// the events drained, the acknowledge the last write, the result confirmed.
    #[test]
    fn step_sequence() {
        let mut pic = Pic::default();
        let g = set_thresholds(&mut pic, Model::Plus, &mut |_| {}).unwrap();
        assert_eq!(g.confirmed, Some(true), "{:?}", g.lines());
        assert_eq!(g.thresholds(), Some(([230, 211], [144, 153])));
        assert!(g.flag_seen && g.acked && pic.acked);
        assert_eq!(g.events, [[8, 1], [8, 2]]);
        let writes: Vec<String> = pic
            .sent
            .iter()
            .filter(|p| p[0] == 2)
            .map(|p| super::super::hex(p))
            .collect();
        assert_eq!(writes.iter().filter(|w| w.contains(" 95 ")).count(), 1);
        assert_eq!(writes.last().unwrap(), "02 05 40 02 06 00 20");
        assert!(writes.contains(&"02 0B 40 08 95 33 38 36 38 90 F3 99 C7".to_string()));
        for p in &pic.sent {
            let ok = match p[0] {
                3 => true,
                1 => [0x07, 0x93, 0x02, 0x90].contains(&p[4]),
                2 => [0x0B, 0x95, 0x06].contains(&p[4]),
                _ => false,
            };
            assert!(ok, "unexpected packet {p:02X?}");
            assert!(p[0] == 3 || ![0x92, 0x94, 0x0A, 0x08].contains(&p[4]));
        }
    }
}
