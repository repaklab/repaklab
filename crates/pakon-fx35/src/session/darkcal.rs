//! Stage 5 of the command session: TLB.dll's dark calibration with the LEDs off and no motion.
//! First the dark-offset search (`CiScanner::bCalibrateFindDarkOffset` 1001e1c0), then the
//! fixed-pattern dark table (`CiScanner::bCalibrateFixedPatternDark` 1001e4a0), both inside
//! `bCalibrateLEDs` 10020dc0 between `bCalibrateStartDataFlow` 1001fe10 and
//! `bCalibrateEndDataFlow` 1001d8e0. The table with bytes, sources and evidence is
//! docs/design/session.md §9.
//!
//! Safety: the fixed packets are the stage-4 ones plus FPGA reg 4 = 6 (TLB's calibration
//! window, `bCalibrateLEDs` → `bDrvPutCcdFpgaSettings` 1002c340) and reg 4 = 0x3E (the stage-3
//! window, restored at the end). The only packets built at run time are AFE offset writes
//! (PicM 0x84, regs 5-7), made only by [`offset_request`], which clamps the value to TLB's
//! range ±255 and checks the encoding with [`is_offset_packet`]. A compile-time check refuses
//! forbidden command bytes and bootloader addresses in the fixed table. The LEDs are never
//! switched on. Every loop is bounded: at most [`MAX_PASSES`] offset passes and three
//! fixed-length reads after them, each bounded as in stage 4. Once the stage-2 init has
//! completed, the clean-up (cancel the EP6 transfers, acquire off, window back to 0x3E, FIFO
//! reset) runs whatever happened before it.

use super::capture::{
    self, ACQUIRE_OFF, ACQUIRE_ON, BodyError, CAPTURE, CHANNELS, DarkError, DataChannel, GAINS,
    QUEUE_DEPTH, TRANSFER_BYTES, ack, dark_setup, idx, read_flushed, reset_fifos, word,
};
use super::init::{self, all_safe, safe, write};
use super::lamp::{Tick, tick};
use super::mode::Resolution;
use super::{Channel, Decode, Model, Packet, Request, Step, WRITE, run_with};

/// FPGA reg 4 (first CCD pixel) during the calibration: `bCalibrateLEDs` passes offset 6 to
/// `bDrvPutCcdFpgaSettings`, whose minimum is 6 ("uiCcdPixelOffset < uiCalibrationOffset",
/// 1002c3c0; 3 when binned).
pub const CAL_FIRST_PIXEL: u16 = 6;
/// FPGA reg 4 of the stage-3 window (`bDrvInitCcd`).
pub const SCAN_FIRST_PIXEL: u16 = 0x3E;

// The calibration configuration is the one the original software used in the run-4 capture
// (docs/re/capture-xp.md §8): the `DpiBase8_35` entry of `CiConfigScan` (sub_10011a60 with
// resolution index 1): CCD height H = 2000, output pixels P = 1500 (the FPGA's four-line mode
// keeps 3 of 4 pixels, PicL 0x89 = 1), integration 0xAFD, and the CCD start "Offset" O, which
// `bReadEEPromToRegistry` takes from calibration-EEPROM section A (+0x1A for this entry).

/// `CiConfigScan` H (+0x64) of the calibration entry.
pub const CAL_H: u16 = 2000;
/// `CiConfigScan` P (+0x68): output pixels after the four-line reduction.
pub const CAL_P: u16 = 1500;
/// CCD start offset O: **this scanner's** EEPROM section A Base-8 `Offset` (82, read from the
/// backup in work/eeprom-backup; it gives exactly the captured window). Other units hold
/// 54-66 (scanner-control.md §9.2). The constants below describe this unit's window (run 4,
/// dry runs, tests); `dark-cal` and `led-cal` read the Offset from the EEPROM at run time
/// ([`Entry::base8`]) and take the line layout from the entry.
pub const CAL_OFFSET: u16 = 82;
/// FPGA window height `H + O − 6` (`bCalibrateLEDs` local_48): 2076, a multiple of 4 as the
/// four-line mode requires.
pub const CAL_HEIGHT: u16 = CAL_H + CAL_OFFSET - CAL_FIRST_PIXEL;
/// FPGA reg 5 (last pixel) in the calibration: 6 + 2076 = 2082 = 0x822 (captured).
pub const CAL_LAST_PIXEL: u16 = CAL_FIRST_PIXEL + CAL_HEIGHT;
/// Integration (FPGA reg 6 and the `bDrvLampOn` period) of the calibration entry, per model
/// index: Plus 0xAFD (captured), F-135 0xD9D (`CiConfigDpi::bSetF135` 10010760, not captured).
pub const CAL_INTEGRATION: [u16; 2] = [0x0AFD, 0x0D9D];
/// Pixels skipped before the scan pixels inside the calibration line: (O − 6) × 1500 / 2000
/// (`bCalibrateLEDs` local_6c, four-line scaling) = 57.
pub const IMAGE_FIRST: usize = ((CAL_OFFSET - CAL_FIRST_PIXEL) as usize * 1500) / 2000;
/// Pixels per calibration line: P + `IMAGE_FIRST` = 1557 (`bCalibrateLEDs` local_60); the
/// capture's line markers are exactly 1557 × 3 samples apart.
pub const CAL_PIXELS: usize = CAL_P as usize + IMAGE_FIRST;

const _: () = assert!(
    CAL_HEIGHT % 4 == 0 && CAL_LAST_PIXEL <= 0x848 && CAL_PIXELS == 1557 && IMAGE_FIRST == 57
);
/// Bytes per calibration line (16-bit R, G, B per pixel).
pub const CAL_LINE_BYTES: usize = CAL_PIXELS * CHANNELS * 2;
/// Pixels whose mean the offset search measures: the first 6 of the calibration line, CCD
/// pixels 6-11 (`bCalibrateLEDs` local 6, 3 when binned).
pub const BLACK_PIXELS: usize = 6;
/// Entries per dark table (one per scan pixel).
pub const IMAGE_PIXELS: usize = CAL_PIXELS - IMAGE_FIRST;
/// Offset every channel starts with (1001e1e4).
pub const OFFSET_START: i32 = 10;
/// Target dark level and its window, `sub_1001ce50(mean, 300, 32, 32)`: 268..=332.
pub const TARGET: u32 = 300;
pub const TOLERANCE: u32 = 32;
/// Passes of the offset search at most (1001e26d).
pub const MAX_PASSES: usize = 8;
/// Lines summed per offset pass (1001e2e3).
pub const OFFSET_LINES: usize = 0x20;
/// Lines averaged per fixed-pattern pass (1001e56a, 1001e68e).
pub const FP_LINES: usize = 0x80;
/// TLB's step factor (double at 10065c80): step = trunc((mean − 300) × 2 × this).
pub const STEP_FACTOR: f64 = -0.013392857142857142;
/// Largest offset magnitude `bDrvPutCcdAtoDOffsets` 100299c0 sends (it clamps to ±255).
pub const OFFSET_LIMIT: i32 = 255;
/// AFE register of the R offset (G, B follow).
pub const OFFSET_REG: u8 = 5;

const SRC_WINDOW: &str = "CiScanner::bDrvPutCcdFpgaSettings 1002c340 (height 2076, offset 6, four-line), from bCalibrateLEDs 10020dc0";
const SRC_OFFSET: &str =
    "CiScanner::bDrvPutCcdAtoDOffsets 100299c0, from bCalibrateFindDarkOffset 1001e1c0";
const OFFSET_NAMES: [&str; CHANNELS] = [
    "PicM AFE reg 5 (offset R)",
    "PicM AFE reg 6 (offset G)",
    "PicM AFE reg 7 (offset B)",
];

/// A resolution entry of `CiConfigScan` (`sub_10011a60`) as the run-time corrections and the
/// scan use it: CCD height H, output pixels P, the unit's CCD start offset O (EEPROM section
/// A), the integration time, whether the FPGA's four-line mode (PicL 0x89 = 1, 3 of 4 pixels;
/// Base 8) or binned mode (FPGA reg 0 value 2; Base 4) is on. The calibration window is FPGA
/// reg 4 = [`Entry::cal_first`], reg 5 = H + O; a calibration line holds
/// [`Entry::image_first`] pixels before the P scan pixels. Table: docs/re/capture-scan.md §11.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub name: &'static str,
    pub res: Resolution,
    pub h: u16,
    pub p: u16,
    pub offset: u16,
    /// Per model index (Plus, F-135).
    pub integration: [u16; 2],
    pub four_line: bool,
    /// Binned CCD readout (Base 4 only; FPGA reg 0 value 2).
    pub binned: bool,
    /// The IR lane (Scratch Removal; FPGA reg 0 bit 0x100, the IR light config's integration,
    /// lines of P × 4 samples). Only the Base-4 entry, as run 6 captured it.
    pub ir: bool,
}

/// FPGA reg 0 (control) values of the Base-4 + IR entry, all captured in run 6 (50.996-63.62 s):
/// IR mode alone (first window write), IR + binned (idle), IR + binned + acquire, and binned +
/// acquire without IR (the dark-offset search).
pub const CONTROL_IR: u16 = 0x0160;
pub const CONTROL_IR_BINNED: u16 = 0x0162;
pub const CONTROL_IR_ACQUIRE: u16 = 0x0163;
pub const CONTROL_BINNED_ACQUIRE: u16 = 0x0063;
/// Base 8 / 16 with IR (not binned): IR + acquire, and acquire without IR (the stage-4 0x61).
/// Not captured: the same rule as run 6 without the binned bit 2 (control shadow 0x60 | IR
/// 0x100 | acquire 1; `bDrvCcdAcquireAndDxStart` 10029710, capture-scan.md §11.1) [C].
pub const CONTROL_IR_ACQUIRE_UNBINNED: u16 = 0x0161;
pub const CONTROL_ACQUIRE: u16 = 0x0061;
const CONTROLS_IR: [u16; 6] = [
    CONTROL_IR,
    CONTROL_IR_BINNED,
    CONTROL_IR_ACQUIRE,
    CONTROL_BINNED_ACQUIRE,
    CONTROL_IR_ACQUIRE_UNBINNED,
    CONTROL_ACQUIRE,
];
const SRC_CONTROL_IR: &str = "CiScanner::bDrvPutCcdFpgaSettings 1002c340 / bDrvPutCcdIrMode 10029860 / bDrvCcdAcquireAndDxStart 10029710 (run 6, Base 4 + IR)";

/// FPGA reg 0 write with one of the captured Base-4 + IR control values ([`CONTROLS_IR`]).
pub fn control_request(model: Model, v: u16) -> Request {
    assert!(CONTROLS_IR.contains(&v), "FPGA control {v:#06x} was never captured");
    let packet = word(model.pic_m(), 0x82, 0, v);
    assert!(safe(&packet), "control packet {packet}");
    ack("PicM FPGA reg 0 control (IR / binned / acquire)", packet, SRC_CONTROL_IR)
}

const _: () = assert!(safe(&word(0x44, 0x82, 0, CONTROL_IR_ACQUIRE)));

/// Smallest and largest CCD start offset accepted for a run-time entry that is not binned (the
/// window must start after the 6 black pixels and end at or below 0x848, the bound the Base-8
/// window respects). TLB's own clamp is 6..=0x28A (`CiConfigDpi` 10010430).
pub const OFFSET_RANGE: std::ops::RangeInclusive<u16> = 7..=120;
/// The binned (Base 4) entry's offset range (TLB's clamp 3..=0x145, H + O ≤ 0x424).
pub const OFFSET_RANGE_BINNED: std::ops::RangeInclusive<u16> = 4..=0x145;

impl Entry {
    /// `DpiBase8_35` with this unit's Offset 82: the entry of the run-4 capture, the dry runs
    /// and the tests. At run time `dark-cal` and `led-cal` use [`Entry::base8`] with the
    /// Offset read from the scanner's EEPROM.
    pub const BASE8: Entry = Entry {
        name: "Base 8",
        res: Resolution::Base8,
        h: CAL_H,
        p: CAL_P,
        offset: CAL_OFFSET,
        integration: CAL_INTEGRATION,
        four_line: true,
        binned: false,
        ir: false,
    };

    /// `DpiBase8_35` with the unit's Base-8 Offset (EEPROM section A +0x1A), as TLB takes it in
    /// `bReadEEPromToRegistry`. `None` if the offset is outside [`OFFSET_RANGE`] or the window
    /// height H + O − 6 is not a multiple of 4 (the four-line mode; TLB's `bCalibrateLEDs` does
    /// not round it, so we refuse rather than guess). Offset 82 gives [`Entry::BASE8`].
    pub fn base8(offset: u16) -> Option<Entry> {
        let ok = OFFSET_RANGE.contains(&offset) && (CAL_H + offset - CAL_FIRST_PIXEL) % 4 == 0;
        ok.then_some(Entry {
            offset,
            ..Entry::BASE8
        })
    }

    /// `DpiBase16_35` with the unit's Base-16 Offset (EEPROM section A +0x20): H = P = 2000, no
    /// four-line mode, integration 0xFFD (the set-up's value; the run-5 corrections send no reg
    /// 6). `None` if the offset is outside [`OFFSET_RANGE`].
    pub fn base16(offset: u16) -> Option<Entry> {
        OFFSET_RANGE.contains(&offset).then_some(Entry {
            name: "Base 16",
            res: Resolution::Base16,
            h: 2000,
            p: 2000,
            offset,
            integration: [super::lamp::INTEGRATION; 2],
            four_line: false,
            binned: false,
            ir: false,
        })
    }

    /// `DpiBase4_35` with the IR light config (`ColNegIr`) and the unit's Base-4 Offset
    /// (section A +0x14): H = P = 1000 binned, the IR config's integration Plus 0x4E2 (run 6;
    /// F-135 0x60D, not captured), IR lane on. The visible-only Base-4 entry (integration 0x753)
    /// is not built (`mode::BASE4_REFUSED`). `None` outside [`OFFSET_RANGE_BINNED`] or H + O >
    /// 0x424.
    pub fn base4(offset: u16) -> Option<Entry> {
        (OFFSET_RANGE_BINNED.contains(&offset) && 1000 + offset <= 0x424).then_some(Entry {
            name: "Base 4 + IR",
            res: Resolution::Base4,
            h: 1000,
            p: 1000,
            offset,
            integration: [0x04E2, 0x060D],
            four_line: false,
            binned: true,
            ir: true,
        })
    }

    /// Planes per scan line: 3 (R, G, B pixel-interleaved) or 4 with IR (then a planar IR
    /// block of P samples in the same line; run 6).
    pub fn planes(&self) -> usize {
        if self.ir { CHANNELS + 1 } else { CHANNELS }
    }

    /// FPGA reg 0 for acquire on / off at this entry: 0x61 / 0x60 (Base 8 / 16, the stage-4
    /// packets), 0x163 / 0x162 with IR at Base 4 (run 6), 0x161 / 0x160 with IR at Base 8 /
    /// 16 (the same rule without the binned bit).
    pub fn acquire(&self, model: Model, on: bool) -> Request {
        match (self.ir, self.binned, on) {
            (false, _, true) => CAPTURE[idx(model)][ACQUIRE_ON],
            (false, _, false) => CAPTURE[idx(model)][ACQUIRE_OFF],
            (true, true, true) => control_request(model, CONTROL_IR_ACQUIRE),
            (true, true, false) => control_request(model, CONTROL_IR_BINNED),
            (true, false, true) => control_request(model, CONTROL_IR_ACQUIRE_UNBINNED),
            (true, false, false) => control_request(model, CONTROL_IR),
        }
    }

    /// IR entry: reg 0 during the dark-offset search (IR mode off, acquire on): 0x63 binned,
    /// else 0x61 (`bCalibrateLEDs`: the search runs before the IR mode is set again).
    pub fn acquire_ir_off(&self, model: Model) -> Request {
        if self.binned {
            control_request(model, CONTROL_BINNED_ACQUIRE)
        } else {
            control_request(model, CONTROL_ACQUIRE)
        }
    }

    /// This entry with the IR light config (Scratch Removal): the IR config's integration
    /// (`CiConfigScan` IR configs +0x28; Plus Base 8 0x850, Base 16 0x9C2, Base 4 0x4E2;
    /// F-135 0x913 / 0xC1A / 0x60D, `bSetF135` 10010760) and lines of P × 4 [C,
    /// capture-scan.md §11.1]. Base 4 is always the IR entry already.
    pub fn with_ir(self) -> Entry {
        if self.ir {
            return self;
        }
        let (name, integration) = match self.res {
            Resolution::Base4 => ("Base 4 + IR", [0x04E2, 0x060D]),
            Resolution::Base8 => ("Base 8 + IR", [0x0850, 0x0913]),
            Resolution::Base16 => ("Base 16 + IR", [0x09C2, 0x0C1A]),
        };
        Entry {
            name,
            integration,
            ir: true,
            ..self
        }
    }

    /// The entry of resolution `res` with the unit's Offset for it.
    pub fn for_res(res: Resolution, offset: u16) -> Option<Entry> {
        match res {
            Resolution::Base4 => Entry::base4(offset),
            Resolution::Base8 => Entry::base8(offset),
            Resolution::Base16 => Entry::base16(offset),
        }
    }

    /// FPGA reg 4 of the calibration window and the first CCD pixel of a calibration line: 3
    /// when binned, else 6 (`bCalibrateLEDs` 10020dc0; `bDrvPutCcdFpgaSettings`' minimum).
    pub fn cal_first(&self) -> u16 {
        if self.binned { 3 } else { CAL_FIRST_PIXEL }
    }
    /// Pixels whose mean the dark-offset search and the fixed-pattern black level use: the first
    /// 3 (binned) or 6 of the calibration line (`bCalibrateLEDs` local_54).
    pub fn black_pixels(&self) -> usize {
        self.cal_first() as usize
    }
    /// Channel stagger of the scan lines: 4 / 6 / 8.
    pub fn stagger(&self) -> usize {
        self.res.stagger()
    }
    /// FPGA reg 5 of the calibration window: first + (H + O − first) = H + O.
    pub fn cal_last_pixel(&self) -> u16 {
        self.h + self.offset
    }
    /// Pixels before the scan pixels in a calibration line (`bCalibrateLEDs` local_6c):
    /// (O − first) × 1500 / 2000 in four-line mode (the factor is hard-coded), else O − first.
    /// Base 8 (O 82): 57; Base 16 (O 81): 75; Base 4 (O 41): 38.
    pub fn image_first(&self) -> usize {
        let n = (self.offset - self.cal_first()) as usize;
        if self.four_line { n * 1500 / 2000 } else { n }
    }
    /// Pixels per calibration line.
    pub fn pixels(&self) -> usize {
        self.p as usize + self.image_first()
    }
    /// Bytes per calibration line with the IR plane if the entry has IR.
    pub fn line_bytes(&self) -> usize {
        self.pixels() * self.planes() * 2
    }
    pub fn integration(&self, model: Model) -> u16 {
        self.integration[idx(model)]
    }
    /// `bDrvLampOn`'s exact period at this integration.
    pub fn exact_period(&self, model: Model) -> f64 {
        super::lamp::exact_period(model, self.integration(model))
    }
    /// The 0x82 period word (truncated).
    pub fn period(&self, model: Model) -> u16 {
        self.exact_period(model) as u16
    }

    /// The calibration window as `bCalibrateLEDs` → `bDrvPutCcdFpgaSettings` sends it. Base 8
    /// (run 4): reg 6, reg 4 = 6, reg 5, PicL 0x89 = 1 ([`WINDOW`]). Base 16 (run 5, 313.92 s):
    /// reg 4 = 6 and reg 5 = H + O only.
    pub fn window(&self, model: Model) -> Vec<Request> {
        // Binned only with IR (run 6); the visible-only binned window was never captured.
        assert!(!self.binned || self.ir, "{}", super::mode::BASE4_REFUSED);
        if *self == Entry::BASE8 {
            return WINDOW[idx(model)].to_vec();
        }
        let m = model.pic_m();
        let mut v = Vec::new();
        if self.ir && !self.binned {
            // Base 8 / 16 with IR [C, the run-6 order without the binned bit]: IR mode (reg 0
            // 0x160), reg 6 = the IR integration (differs from the set-up's 0xFFD), reg 4 = 6,
            // reg 5 = H + O, PicL 0x89 = 1 in four-line mode (Base 8; the set-up left 0).
            v.push(control_request(model, CONTROL_IR));
            v.push(ack(
                "PicM FPGA reg 6 integration (IR config)",
                word(m, 0x82, 6, self.integration(model)),
                SRC_WINDOW,
            ));
        }
        if self.ir && self.binned {
            // Run 6, 50.996-51.051 s: IR mode, reg 6 (the IR config's integration), the binned
            // bit, reg 4 = 3, reg 5 = H + O (no PicL 0x89: it is 0 already).
            return vec![
                control_request(model, CONTROL_IR),
                ack(
                    "PicM FPGA reg 6 integration (IR config)",
                    word(m, 0x82, 6, self.integration(model)),
                    SRC_CONTROL_IR,
                ),
                control_request(model, CONTROL_IR_BINNED),
                ack(
                    "PicM FPGA reg 4 first pixel = 3 (binned calibration window)",
                    word(m, 0x82, 4, self.cal_first()),
                    SRC_CONTROL_IR,
                ),
                ack(
                    "PicM FPGA reg 5 last pixel = H + O (calibration window)",
                    word(m, 0x82, 5, self.cal_last_pixel()),
                    SRC_CONTROL_IR,
                ),
            ];
        }
        if !self.ir && self.integration(model) != super::lamp::INTEGRATION {
            v.push(ack(
                "PicM FPGA reg 6 integration (calibration entry)",
                word(m, 0x82, 6, self.integration(model)),
                SRC_WINDOW,
            ));
        }
        v.push(ack(
            "PicM FPGA reg 4 first pixel = 6 (calibration window)",
            word(m, 0x82, 4, CAL_FIRST_PIXEL),
            SRC_WINDOW_16,
        ));
        v.push(ack(
            "PicM FPGA reg 5 last pixel = H + O (calibration window)",
            word(m, 0x82, 5, self.cal_last_pixel()),
            SRC_WINDOW_16,
        ));
        if self.four_line {
            v.push(ack(
                "PicL four-line mode (0x89 = 1)",
                Packet::write(model.pic_l(), 0x89, &[0x01]),
                SRC_WINDOW,
            ));
        }
        assert!(v.iter().all(|r| safe(&r.packet)), "window packets");
        v
    }
}

const SRC_WINDOW_16: &str = "CiScanner::bDrvPutCcdFpgaSettings 1002c340 (offset 6, height H + O − 6), from bCalibrateLEDs 10020dc0 (run 5, Base 16)";

/// Number of window packets.
pub const WINDOW_LEN: usize = 4;

const fn window(l: u8, m: u8, integration: u16) -> [Request; WINDOW_LEN] {
    [
        ack(
            "PicM FPGA reg 6 integration (calibration entry)",
            word(m, 0x82, 6, integration),
            SRC_WINDOW,
        ),
        ack(
            "PicM FPGA reg 4 first pixel = 6 (calibration window)",
            word(m, 0x82, 4, CAL_FIRST_PIXEL),
            SRC_WINDOW,
        ),
        ack(
            "PicM FPGA reg 5 last pixel = 6 + H + O − 6",
            word(m, 0x82, 5, CAL_LAST_PIXEL),
            SRC_WINDOW,
        ),
        ack(
            "PicL four-line mode (0x89 = 1)",
            Packet::write(l, 0x89, &[0x01]),
            SRC_WINDOW,
        ),
    ]
}

const WINDOW_TABLE: [[Request; WINDOW_LEN]; 2] = [
    window(0x40, 0x44, CAL_INTEGRATION[0]),
    window(0x20, 0x24, CAL_INTEGRATION[1]),
];
/// Per model: the calibration window as `bCalibrateLEDs` → `bDrvPutCcdFpgaSettings` sends it
/// (captured: `82 06 FD 0A`, `82 04 06 00`, `82 05 22 08`, PicL `89 01`). TLB leaves it in place
/// after the calibration; so do we (every command's stage-3 set-up rewrites the stage-3 window).
pub static WINDOW: [[Request; WINDOW_LEN]; 2] = WINDOW_TABLE;

// Compile-time guard: no stage-5 fixed packet uses a forbidden command byte or a bootloader
// address.
const _: () = assert!(all_safe(&WINDOW_TABLE[0]) && all_safe(&WINDOW_TABLE[1]));

/// Every fixed packet the dark calibration can send (stages 1-4 and [`WINDOW`]). The others
/// are the reg-6 acknowledge ([`init::ack_request`]) and the offsets ([`offset_request`]).
pub fn allowed() -> impl Iterator<Item = &'static Request> {
    capture::allowed().chain(WINDOW.iter().flatten())
}

/// AFE offset register value for `v`: sign-magnitude, 9 bits, bit 8 = negative, as
/// `bDrvPutCcdAtoDOffsets` 100299c0 builds it. `None` outside ±[`OFFSET_LIMIT`].
pub fn encode_offset(v: i32) -> Option<u16> {
    if !(-OFFSET_LIMIT..=OFFSET_LIMIT).contains(&v) {
        return None;
    }
    let mag = v.unsigned_abs() as u16;
    Some(if v < 0 { mag | 0x100 } else { mag })
}

/// The value-range check of the allow-list for run-time packets: a PicM WRITE 0x84 to AFE reg
/// 5, 6 or 7 whose value is a sign-magnitude offset TLB can produce (0..=0xFF, 0x101..=0x1FF).
pub fn is_offset_packet(model: Model, p: &Packet) -> bool {
    let b = p.bytes();
    let v = b.get(6..8).map(|w| u16::from_le_bytes([w[0], w[1]]));
    b.len() == 8
        && b[0] == WRITE
        && b[1] == 6
        && b[2] == model.pic_m()
        && b[3] == 3
        && b[4] == 0x84
        && (OFFSET_REG..OFFSET_REG + CHANNELS as u8).contains(&b[5])
        && matches!(v, Some(v) if v <= 0x1FF && v != 0x100)
        && safe(p)
}

/// The AFE offset write for `channel` (0 = R, 1 = G, 2 = B) and search value `v`, clamped to
/// ±255 as `bDrvPutCcdAtoDOffsets` does. Panics (before anything is sent) if the result were
/// not an allow-listed offset packet.
pub fn offset_request(model: Model, channel: usize, v: i32) -> Request {
    let reg = OFFSET_REG + channel as u8;
    let value = encode_offset(v.clamp(-OFFSET_LIMIT, OFFSET_LIMIT)).expect("clamped");
    let packet = word(model.pic_m(), 0x84, reg, value);
    assert!(is_offset_packet(model, &packet), "offset packet {packet}");
    Request {
        name: OFFSET_NAMES[channel],
        packet,
        source: SRC_OFFSET,
        decode: Decode::Ack,
    }
}

/// `sub_1001ce50(mean, 300, 32, 32)`: inside 268..=332.
pub fn accepted(mean: u32) -> bool {
    (TARGET - TOLERANCE..=TARGET + TOLERANCE).contains(&mean)
}

/// TLB's offset step for a channel outside the window (1001e334-1001e359): the mean as an
/// unsigned double, minus 300, doubled, times [`STEP_FACTOR`], truncated (`_ftol2`). A mean
/// below target raises the offset; |mean − 300| < 37.3 gives 0.
pub fn step(mean: u32) -> i32 {
    let d = mean as f64 - TARGET as f64;
    ((d + d) * STEP_FACTOR) as i32
}

/// One pass of the offset search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pass {
    /// 1-based pass number.
    pub n: usize,
    /// Search values the pass measured (written values are these clamped to ±255).
    pub offsets: [i32; CHANNELS],
    /// Which channels were measured this pass (not yet accepted before it).
    pub measured: [bool; CHANNELS],
    /// Mean of the first [`BLACK_PIXELS`] pixels over [`OFFSET_LINES`] lines, truncated.
    pub means: [u32; CHANNELS],
    /// Accepted after this pass.
    pub accepted: [bool; CHANNELS],
}

/// The offset search as `bCalibrateFindDarkOffset` keeps it: three search values starting at
/// +10, a done flag per channel, at most [`MAX_PASSES`] passes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Search {
    pub offsets: [i32; CHANNELS],
    pub done: [bool; CHANNELS],
    pub passes: Vec<Pass>,
}

impl Default for Search {
    fn default() -> Self {
        Search {
            offsets: [OFFSET_START; CHANNELS],
            done: [false; CHANNELS],
            passes: Vec::new(),
        }
    }
}

impl Search {
    /// TLB's loop condition: stop when all three are accepted or after [`MAX_PASSES`].
    pub fn finished(&self) -> bool {
        self.converged() || self.passes.len() >= MAX_PASSES
    }
    pub fn converged(&self) -> bool {
        self.done.iter().all(|d| *d)
    }
    /// Record the means measured at the current offsets: a channel inside the window is done,
    /// any other gets its step (even on the last pass, as TLB does; that value is stored but
    /// never written or measured).
    pub fn record(&mut self, means: [u32; CHANNELS]) {
        let mut pass = Pass {
            n: self.passes.len() + 1,
            offsets: self.offsets,
            measured: self.done.map(|d| !d),
            means,
            accepted: self.done,
        };
        for c in 0..CHANNELS {
            if self.done[c] {
                continue;
            }
            if accepted(means[c]) {
                self.done[c] = true;
            } else {
                self.offsets[c] += step(means[c]);
            }
        }
        pass.accepted = self.done;
        self.passes.push(pass);
    }
}

/// Per-pixel sums of up to `lines` lines cut from `stream` as `bGetScanLines` 1001d170 does
/// (skip to a sample with bit 0 set, take `pixels × 3` samples, continue after them; the
/// marker sample is summed as it is). Returns the lines found and the sums, laid out
/// `[channel × pixels + pixel]`.
pub fn accumulate(stream: &[u8], pixels: usize, lines: usize) -> (usize, Vec<u32>) {
    accumulate_planes(stream, pixels, CHANNELS, lines)
}

/// [`accumulate`] for lines of `planes` planes: 3, or 4 with IR, where each line holds the
/// `pixels × 3` interleaved R, G, B samples and then a planar IR block of `pixels` samples
/// (run 6). The sums stay `[plane × pixels + pixel]` (IR = plane 3).
pub fn accumulate_planes(stream: &[u8], pixels: usize, planes: usize, lines: usize) -> (usize, Vec<u32>) {
    let samples: Vec<u16> = stream
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect();
    let len = pixels * planes;
    let rgb = pixels * CHANNELS;
    let mut sums = vec![0u32; len];
    let mut found = 0;
    let mut pos = 0;
    while found < lines && pixels > 0 {
        let Some(off) = samples[pos.min(samples.len())..]
            .iter()
            .position(|s| s & 1 != 0)
        else {
            break;
        };
        let start = pos + off;
        if start + len > samples.len() {
            break;
        }
        for (i, s) in samples[start..start + len].iter().enumerate() {
            let k = if i < rgb {
                (i % CHANNELS) * pixels + i / CHANNELS
            } else {
                i
            };
            sums[k] += *s as u32;
        }
        found += 1;
        pos = start + len;
    }
    (found, sums)
}

/// `sub_1001d4c0`: sum of `sums[from..to]` / ((to − from) × divisor), truncated.
pub(super) fn mean(sums: &[u32], from: usize, to: usize, divisor: u64) -> u32 {
    let s: u64 = sums[from..to].iter().map(|v| *v as u64).sum();
    (s / ((to - from) as u64 * divisor)) as u32
}

/// Result of a dark calibration whose clean-up and final probe succeeded.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub model: Model,
    /// The resolution entry the corrections ran at (pixel layout of the tables below).
    pub entry: Entry,
    pub search: Search,
    /// Offsets last written to the AFE (clamped), R, G, B.
    pub written: [i32; CHANNELS],
    /// Per-pixel 128-line averages (truncated) of the scan pixels, R, G, B; empty if the run
    /// stopped before the first fixed-pattern pass completed.
    pub dark: [Vec<u16>; CHANNELS],
    /// Second fixed-pattern pass, as TLB computes it (sum of 128 lines, averaged over pixels,
    /// truncated): over the [`BLACK_PIXELS`] and over the scan pixels. `None` if not reached.
    pub black_sum_mean: Option<[u32; CHANNELS]>,
    pub image_sum_mean: Option<[u32; CHANNELS]>,
    /// The second pass's per-pixel 128-line sums, `[channel × CAL_PIXELS + pixel]` (TLB keeps
    /// them in buffer arrays 4-6 for `bCalibrateFixedPatternBright`); empty if not reached.
    pub dark_sums: Vec<u32>,
    /// The FPGA's IR mode bit as last written (IR entry: off for the dark-offset search, on
    /// otherwise): the reads expect lines of 4 planes while it is set.
    pub ir_mode: bool,
    /// IR entry only: the IR plane's dark table (as [`Outcome::dark`]) and its second-pass
    /// black / scan-pixel sum means; the IR plane is in `dark_sums` as plane 3.
    pub dark_ir: Vec<u16>,
    pub ir_black_sum_mean: Option<u32>,
    pub ir_image_sum_mean: Option<u32>,
    pub transfers: usize,
    pub short_transfers: usize,
    pub timeouts: u32,
    /// Why the run ended early (data timeouts, a fault tick, too few lines).
    pub stopped: Option<String>,
}

impl Outcome {
    pub(super) fn new(model: Model, entry: Entry) -> Outcome {
        Outcome {
            model,
            entry,
            search: Search::default(),
            written: [0; CHANNELS],
            dark: Default::default(),
            black_sum_mean: None,
            image_sum_mean: None,
            dark_sums: Vec::new(),
            ir_mode: false,
            dark_ir: Vec::new(),
            ir_black_sum_mean: None,
            ir_image_sum_mean: None,
            transfers: 0,
            short_transfers: 0,
            timeouts: 0,
            stopped: None,
        }
    }

    /// Totals over all reads.
    fn add(&mut self, r: &capture::Read) {
        self.transfers += r.transfers;
        self.short_transfers += r.short_transfers;
        self.timeouts += r.timeouts;
    }
}

/// What the run reports besides the packets: one offset pass, or a fixed-pattern pass done.
#[derive(Debug, Clone)]
pub enum Progress<'a> {
    Pass(&'a Pass),
    FixedPattern { n: usize, lines: usize },
}

pub(super) type BodyErr<C, D> = BodyError<<C as Channel>::Error, <D as DataChannel>::Error>;

/// Flush, then read `lines` lines of [`CAL_PIXELS`] and sum them. `None` (with
/// `out.stopped` set) if the read ended early or too few lines were found.
#[allow(clippy::too_many_arguments)]
pub(super) fn sum_lines<C: Channel, D: DataChannel>(
    ch: &mut C,
    data: &mut D,
    model: Model,
    lines: usize,
    n_tick: &mut u64,
    report: &mut impl FnMut(&Step),
    on_tick: &mut impl FnMut(&Tick),
    out: &mut Outcome,
) -> Result<Option<Vec<u32>>, BodyErr<C, D>> {
    // bGetScanLines → bCalibrateFlush 1001d0d0: ResetFifos and a discard, on every read.
    for r in reset_fifos(model) {
        write(ch, model, r, report).map_err(BodyError::Cmd)?;
    }
    let pixels = out.entry.pixels();
    let planes = if out.ir_mode { CHANNELS + 1 } else { CHANNELS };
    let needed = (lines + 1) * pixels * planes * 2;
    let r = read_flushed(ch, data, model, needed, n_tick, report, on_tick)?;
    out.add(&r);
    if let Some(why) = r.stopped {
        out.stopped = Some(why);
        return Ok(None);
    }
    let (found, sums) = accumulate_planes(&r.raw, pixels, planes, lines);
    if found < lines {
        out.stopped = Some(format!(
            "only {found} of {lines} lines of {pixels} px found (TLB: EC_ScanLineAcquisition)"
        ));
        return Ok(None);
    }
    Ok(Some(sums))
}

/// Everything between the stage-2 init and the clean-up: set-up, data flow start (sets
/// `started` once EP6 transfers are queued), window, gains, offset search, both fixed-pattern
/// passes. Leaves the data flow running (stage 6 continues from here).
#[allow(clippy::too_many_arguments)]
pub(super) fn body<C: Channel, D: DataChannel>(
    ch: &mut C,
    data: &mut D,
    model: Model,
    started: &mut bool,
    report: &mut impl FnMut(&Step),
    on_tick: &mut impl FnMut(&Tick),
    progress: &mut impl FnMut(Progress),
    out: &mut Outcome,
) -> Result<(), BodyErr<C, D>> {
    let cap = &CAPTURE[idx(model)];
    // The caller has sent the stage-2 init and the stage-3 set-up (TLB's bInit2/bInit3). As
    // captured (run 4): the calibration window, then bCalibrateStartDataFlow (ResetFifos, the
    // ring ReadFile, acquire on), then bCalibrateFindDarkOffset's gains 13.
    let window = out.entry.window(model);
    let before: Vec<&Request> = window.iter().chain(reset_fifos(model)).collect();
    for r in before {
        write(ch, model, r, report).map_err(BodyError::Cmd)?;
    }
    data.start(TRANSFER_BYTES, QUEUE_DEPTH)
        .map_err(BodyError::Data)?;
    *started = true;
    // IR entry (run 6, 51.106-51.128 s): acquire on with the IR bit (0x163), then the IR bit
    // off (0x63) for the dark-offset search, whose lines have 3 planes.
    let mut setup = vec![out.entry.acquire(model, true)];
    if out.entry.ir {
        setup.push(out.entry.acquire_ir_off(model));
    }
    setup.extend(cap[GAINS].iter().cloned());
    for r in &setup {
        write(ch, model, r, report).map_err(BodyError::Cmd)?;
    }
    out.ir_mode = false;
    let mut n_tick = 0u64;
    let mut last: [Option<i32>; CHANNELS] = [None; CHANNELS];
    while !out.search.finished() {
        // bDrvPutCcdAtoDOffsets writes a channel only when it differs from its shadow.
        for c in 0..CHANNELS {
            let v = out.search.offsets[c].clamp(-OFFSET_LIMIT, OFFSET_LIMIT);
            if last[c] != Some(v) {
                let r = offset_request(model, c, v);
                write(ch, model, &r, report).map_err(BodyError::Cmd)?;
                last[c] = Some(v);
                out.written[c] = v;
            }
        }
        let (n, black) = (out.entry.pixels(), out.entry.black_pixels());
        let Some(sums) = sum_lines(
            ch,
            data,
            model,
            OFFSET_LINES,
            &mut n_tick,
            report,
            on_tick,
            out,
        )?
        else {
            return Ok(());
        };
        let means = std::array::from_fn(|c| {
            mean(
                &sums[c * n..(c + 1) * n],
                0,
                black,
                OFFSET_LINES as u64,
            )
        });
        out.search.record(means);
        progress(Progress::Pass(out.search.passes.last().expect("recorded")));
    }
    // IR entry: bCalibrateLEDs sets the IR mode again before the fixed pattern (run 6, 52.366 s:
    // reg 0 = 0x163); from here the lines have 4 planes.
    if out.entry.ir {
        write(ch, model, &out.entry.acquire(model, true), report)
            .map_err(BodyError::Cmd)?;
        out.ir_mode = true;
    }
    // bCalibrateFixedPatternDark, first pass: 128 lines averaged per pixel; the scan pixels
    // become the dark tables (low 16 bits of each average); with IR also the IR plane's.
    let (np, first) = (out.entry.pixels(), out.entry.image_first());
    let Some(sums) = sum_lines(ch, data, model, FP_LINES, &mut n_tick, report, on_tick, out)?
    else {
        return Ok(());
    };
    let table = |c: usize| -> Vec<u16> {
        sums[c * np + first..(c + 1) * np]
            .iter()
            .map(|s| (s / FP_LINES as u32) as u16)
            .collect()
    };
    out.dark = std::array::from_fn(table);
    if out.ir_mode {
        out.dark_ir = table(CHANNELS);
    }
    progress(Progress::FixedPattern {
        n: 1,
        lines: FP_LINES,
    });
    // Second pass: 128 lines summed; means over the black pixels and over the scan pixels
    // with divisor 1 (1001e6c9-1001e769).
    let Some(sums) = sum_lines(ch, data, model, FP_LINES, &mut n_tick, report, on_tick, out)?
    else {
        return Ok(());
    };
    let ch_sums = |c: usize| &sums[c * np..(c + 1) * np];
    out.black_sum_mean = Some(std::array::from_fn(|c| {
        mean(ch_sums(c), 0, out.entry.black_pixels(), 1)
    }));
    out.image_sum_mean = Some(std::array::from_fn(|c| {
        mean(ch_sums(c), first, np, 1)
    }));
    if out.ir_mode {
        out.ir_black_sum_mean = Some(mean(ch_sums(CHANNELS), 0, out.entry.black_pixels(), 1));
        out.ir_image_sum_mean = Some(mean(ch_sums(CHANNELS), first, np, 1));
    }
    out.dark_sums = sums;
    progress(Progress::FixedPattern {
        n: 2,
        lines: FP_LINES,
    });
    Ok(())
}

/// The dark calibration: stage-2 init (with its probe), the stage-3 set-up without the lamp,
/// TLB's data flow start (ResetFifos, EP6 transfers queued, acquire on), the calibration window
/// (FPGA reg 4 = 6), AFE gains 13, the offset search (at most [`MAX_PASSES`] passes of
/// [`OFFSET_LINES`] lines), then two fixed-pattern passes of [`FP_LINES`] lines. Then, always:
/// EP6 transfers cancelled, acquire off, FPGA reg 4 = 0x3E, ResetFifos; then one poll tick and
/// the stage-1 probe.
pub fn run<C: Channel, D: DataChannel>(
    ch: &mut C,
    data: &mut D,
    entry: Entry,
    mut report: impl FnMut(&Step),
    mut on_tick: impl FnMut(&Tick),
    mut progress: impl FnMut(Progress),
) -> Result<Outcome, DarkError<C::Error, D::Error>> {
    let report = &mut report;
    let model = init::run(ch, &mut *report).map_err(DarkError::Init)?;
    let mut out = Outcome::new(model, entry);
    let mut started = false;
    // Stage-3 set-up without the LED enable pulse (this command never enables the LEDs).
    let mut main = Ok(());
    for r in dark_setup(model) {
        if let Err(e) = write(ch, model, r, report) {
            main = Err(BodyError::Cmd(e));
            break;
        }
    }
    if main.is_ok() {
        main = body(
            ch,
            data,
            model,
            &mut started,
            report,
            &mut on_tick,
            &mut progress,
            &mut out,
        );
    }
    // Always: bCalibrateEndDataFlow (cancel the read, acquire off), then ResetFifos so no
    // partial packet stays in the EP6 FIFO. The window stays (TLB leaves it too).
    let mut clean = Vec::new();
    if started {
        if let Err(e) = data.stop() {
            clean.push(format!("EP 0x86 cancel: {e}"));
        }
    }
    let tail = std::iter::once(&CAPTURE[idx(model)][ACQUIRE_OFF]).chain(reset_fifos(model));
    for r in tail {
        if let Err(e) = write(ch, model, r, report) {
            clean.push(e.to_string());
            break;
        }
    }
    if !clean.is_empty() {
        let main = match &main {
            Ok(()) => String::new(),
            Err(BodyError::Cmd(e)) => format!(" (after: {e})"),
            Err(BodyError::Data(e)) => format!(" (after: EP 0x86: {e})"),
        };
        return Err(DarkError::Cleanup {
            main,
            err: clean.join("; "),
        });
    }
    match main {
        Err(BodyError::Cmd(e)) => return Err(DarkError::Command(e)),
        Err(BodyError::Data(e)) => return Err(DarkError::Data(e)),
        Ok(()) => {}
    }
    let t = tick(ch, model, 0, report).map_err(DarkError::Probe)?;
    on_tick(&t);
    run_with(ch, report).map_err(DarkError::Probe)?;
    Ok(out)
}

/// One line of the planned sequence (for the dry run).
#[derive(Debug, Clone, Copy)]
pub enum Planned {
    /// The stage-2 init ([`init::plan`]) for this model.
    Init(Model),
    /// A fixed write, followed for a PIC by STATUS polls.
    Write(&'static Request),
    /// Queue [`QUEUE_DEPTH`] bulk IN transfers of [`TRANSFER_BYTES`].
    StartData,
    /// The offset search loop (at most [`MAX_PASSES`] passes).
    Search,
    /// Fixed-pattern pass 1 or 2: ResetFifos, discard, [`FP_LINES`] lines.
    FixedPattern(usize),
    /// Cancel the queued EP6 transfers and wait for them.
    StopData,
    /// One poll tick.
    Tick,
    /// The stage-1 probe.
    Probe(Model),
}

/// The sequence for one model, as the dry run prints it.
pub fn plan(model: Model) -> Vec<Planned> {
    let cap = &CAPTURE[idx(model)];
    let mut v = vec![Planned::Init(model)];
    v.extend(dark_setup(model).map(Planned::Write));
    v.extend(body_plan(model));
    v.push(Planned::StopData);
    v.push(Planned::Write(&cap[ACQUIRE_OFF]));
    v.extend(reset_fifos(model).iter().map(Planned::Write));
    v.push(Planned::Tick);
    v.push(Planned::Probe(model));
    v
}

/// [`body`]'s part of the plan: window, data flow start, gains, offset search, fixed pattern.
pub fn body_plan(model: Model) -> Vec<Planned> {
    let cap = &CAPTURE[idx(model)];
    let mut v: Vec<Planned> = WINDOW[idx(model)].iter().map(Planned::Write).collect();
    v.extend(reset_fifos(model).iter().map(Planned::Write));
    v.push(Planned::StartData);
    v.push(Planned::Write(&cap[ACQUIRE_ON]));
    v.extend(cap[GAINS].iter().map(Planned::Write));
    v.push(Planned::Search);
    v.push(Planned::FixedPattern(1));
    v.push(Planned::FixedPattern(2));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::init::{BOOTLOADER_ADDRS, FORBIDDEN_CMDS, ack_request};
    use crate::session::lamp::SETUP;
    use crate::session::{FX2, hex};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::Duration;

    #[derive(Debug, thiserror::Error)]
    #[error("model")]
    struct ModelErr;

    /// AFE offsets as last written (sign-magnitude decoded), shared with the data side.
    type Afe = Rc<RefCell<[i32; CHANNELS]>>;

    /// An F-135 Plus command side: every write OK, a warm idle lamp; records AFE offset writes.
    struct Scanner {
        afe: Afe,
        next: Vec<u8>,
        sent: Vec<Vec<u8>>,
    }

    impl Channel for Scanner {
        type Error = ModelErr;
        fn send(&mut self, p: &Packet) -> Result<(), ModelErr> {
            let b = p.bytes().to_vec();
            let a = b[2];
            if b[0] == 2 && a == 0x44 && b[4] == 0x84 && (5..=7).contains(&b[5]) {
                let v = u16::from_le_bytes([b[6], b[7]]);
                let m = (v & 0xFF) as i32;
                self.afe.borrow_mut()[(b[5] - 5) as usize] = if v & 0x100 != 0 { -m } else { m };
            }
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
            self.sent.push(b);
            Ok(())
        }
        fn receive(&mut self) -> Result<Vec<u8>, ModelErr> {
            Ok(std::mem::take(&mut self.next))
        }
        fn delay(&mut self, _ms: u64) {}
    }

    /// Simulated AFE output: level = base + 40 × offset, clipped at 0 (as on hardware with
    /// +10), plus a per-pixel pattern of 0/2/4/6 on the scan pixels; LSB clear except the
    /// line marker on R0. Lines are generated endlessly from the offsets current at the time.
    struct Data {
        afe: Afe,
        base: [i32; CHANNELS],
        sample: usize,
    }

    impl Data {
        fn level(&self, c: usize, p: usize) -> u16 {
            let o = self.afe.borrow()[c];
            let pattern = if p >= IMAGE_FIRST {
                2 * (p % 4) as i32
            } else {
                0
            };
            ((self.base[c] + 40 * o).max(0) + pattern).min(0xFFFE) as u16 & !1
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
            for _ in 0..TRANSFER_BYTES / 2 {
                let i = self.sample % per_line;
                let s = self.level(i % CHANNELS, i / CHANNELS) | (i == 0) as u16;
                v.extend(s.to_le_bytes());
                self.sample += 1;
            }
            Ok(Some(v))
        }
        fn stop(&mut self) -> Result<(), ModelErr> {
            Ok(())
        }
    }

    /// A WRITE packet with the given bytes (`02 len addr n cmd data…`).
    fn packet(b: &[u8]) -> Packet {
        Packet::write(b[2], b[4], &b[5..])
    }

    fn allow_listed(p: &[u8]) -> bool {
        let ack = |a, m| ack_request(Model::Plus, a, m, m).map(|r| r.packet);
        allowed().any(|r| r.packet.bytes() == p)
            || [ack(0x40, 0x22)].iter().flatten().any(|k| k.bytes() == p)
            || p == [3, 1, 0x40]
            || p == [3, 1, 0x44]
    }

    /// The search against a simulated AFE that reads 0 at TLB's start value (as the hardware
    /// did): R climbs by +8 per pass from the floor, B starts too high and steps down; all
    /// three converge, the dark tables carry the per-pixel pattern, every packet is
    /// allow-listed, the LEDs stay off and the clean-up restores the window.
    #[test]
    fn search_converges() {
        let afe: Afe = Rc::default();
        let mut s = Scanner {
            afe: afe.clone(),
            next: vec![],
            sent: vec![],
        };
        let mut d = Data {
            afe: afe.clone(),
            base: [-700, -100, 600],
            sample: 0,
        };
        let mut passes = 0;
        let out = run(
            &mut s,
            &mut d,
            Entry::BASE8,
            |_| {},
            |_| {},
            |p| passes += matches!(p, Progress::Pass(_)) as usize,
        )
        .unwrap();
        assert_eq!(out.stopped, None);
        assert!(out.search.converged());
        assert_eq!(passes, out.search.passes.len());
        // R: +10 reads 0 (floor) → step +8; 18 reads 20 → step +7; 25 reads 300.
        let r: Vec<_> = out.search.passes.iter().map(|p| p.offsets[0]).collect();
        assert_eq!(r, [10, 18, 25]);
        assert_eq!(out.search.passes[0].means[0], 0);
        assert_eq!(out.search.passes[1].means[0], 20);
        // G is accepted at once and not measured again; B: 1000 → step −18 → −8 reads 280.
        assert_eq!(out.search.passes[1].measured, [true, false, true]);
        assert_eq!(out.written, [25, 10, -8]);
        assert!(
            out.search
                .offsets
                .iter()
                .zip(&out.written)
                .all(|(a, b)| a == b)
        );
        for (c, &o) in out.written.iter().enumerate() {
            assert!(accepted((d.base[c] + 40 * o).max(0) as u32), "channel {c}");
        }
        for c in 0..CHANNELS {
            let t = &out.dark[c];
            assert_eq!(t.len(), IMAGE_PIXELS);
            let base = (d.base[c] + 40 * out.written[c]) as u16 & !1;
            assert_eq!(t[0], base + 2 * (IMAGE_FIRST % 4) as u16);
            assert_eq!(t[1] - t[0], 2);
        }
        assert!(out.black_sum_mean.unwrap()[1] / FP_LINES as u32 >= 268);
        for p in &s.sent {
            let offset = p[0] == WRITE && is_offset_packet(Model::Plus, &packet(p));
            assert!(allow_listed(p) || offset, "not allow-listed: {p:02X?}");
            assert_ne!(p.as_slice(), [2, 4, 0x40, 1, 0x80, 1], "LED enable set");
        }
        let hexes: Vec<String> = s.sent.iter().map(|p| hex(p)).collect();
        let win = hexes
            .iter()
            .position(|h| h == "02 06 44 03 82 04 06 00")
            .unwrap();
        let scan = hexes
            .iter()
            .position(|h| h == "02 06 44 03 82 04 3E 00")
            .unwrap();
        let off = hexes
            .iter()
            .rposition(|h| h == "02 06 44 03 82 00 60 00")
            .unwrap();
        // Stage-3 window first, the calibration window after it; TLB leaves it in place.
        assert!(scan < win && win < off);
        assert_eq!(
            hexes
                .iter()
                .filter(|h| *h == "02 06 44 03 82 04 3E 00")
                .count(),
            1
        );
    }

    /// The allow-list: offsets only inside ±255 with TLB's encoding, the fixed tables free of
    /// forbidden command bytes and bootloader addresses; TLB's step and window arithmetic.
    #[test]
    fn allow_list_and_encoding() {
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
        }
        // The calibration window as captured (run 4).
        let w: Vec<String> = WINDOW[0].iter().map(|r| hex(r.packet.bytes())).collect();
        assert_eq!(
            w,
            [
                "02 06 44 03 82 06 FD 0A",
                "02 06 44 03 82 04 06 00",
                "02 06 44 03 82 05 22 08",
                "02 04 40 01 89 01"
            ]
        );
        // The Base-8 entry from another unit's EEPROM Offset (58): same packets, reg 5 = H + O.
        assert_eq!(Entry::base8(CAL_OFFSET), Some(Entry::BASE8));
        assert_eq!(Entry::base8(81), None);
        let e = Entry::base8(58).unwrap();
        let w: Vec<String> = e.window(Model::Plus).iter().map(|r| hex(r.packet.bytes())).collect();
        assert_eq!(
            w,
            [
                "02 06 44 03 82 06 FD 0A",
                "02 06 44 03 82 04 06 00",
                "02 06 44 03 82 05 0A 08",
                "02 04 40 01 89 01"
            ]
        );
        assert_eq!((e.image_first(), e.pixels()), (39, 1539));
        for m in Model::ALL {
            assert!(!SETUP[idx(m)].is_empty());
            for c in 0..CHANNELS {
                for v in [-1000, -255, -1, 0, 1, 10, 255, 1000] {
                    assert!(is_offset_packet(m, &offset_request(m, c, v).packet));
                }
            }
        }
        assert_eq!(encode_offset(-10), Some(0x10A));
        assert_eq!(encode_offset(256), None);
        assert_eq!(
            offset_request(Model::Plus, 2, -300).packet.bytes(),
            [2, 6, 0x44, 3, 0x84, 7, 0xFF, 1]
        );
        let bad = |b: &[u8]| !is_offset_packet(Model::Plus, &packet(b));
        assert!(bad(&[2, 6, 0x44, 3, 0x84, 7, 0x00, 1]), "-0");
        assert!(bad(&[2, 6, 0x44, 3, 0x84, 7, 0x00, 2]), "bit 9");
        assert!(bad(&[2, 6, 0x44, 3, 0x84, 4, 0x0A, 0]), "gain reg");
        assert!(bad(&[2, 6, 0x44, 3, 0x82, 5, 0x0A, 0]), "FPGA");
        assert!(bad(&[2, 6, 0x40, 3, 0x84, 5, 0x0A, 0]), "PicL");
        assert!(bad(&[2, 6, 0x44, 3, 0x92, 5, 0x0A, 0]), "forbidden");
        assert_eq!(
            (step(0), step(262), step(263), step(337), step(338)),
            (8, 1, 0, 0, -1)
        );
        assert!(accepted(268) && accepted(332) && !accepted(267) && !accepted(333));
        assert_eq!(
            (CAL_LINE_BYTES, IMAGE_FIRST, IMAGE_PIXELS),
            (1557 * 6, 57, 1500)
        );
    }

    /// The three resolution entries of this unit (EEPROM Offsets 41 / 82 / 81) against TLB's
    /// rules (capture-scan.md §11.1): calibration window (first pixel, H + O), calibration line
    /// pixels (run 4: 1557, run 5: 2075; Base 4 1038 with the binned first pixel 3 and no 3/4
    /// scaling), black pixels, stagger. Base 4's window is refused.
    #[test]
    fn resolution_entries() {
        let e = |r, o| Entry::for_res(r, o).unwrap();
        let (b4, b8, b16) = (
            e(Resolution::Base4, 41),
            e(Resolution::Base8, 82),
            e(Resolution::Base16, 81),
        );
        let geo = |x: &Entry| {
            (x.cal_first(), x.cal_last_pixel(), x.image_first(), x.pixels(), x.black_pixels(), x.stagger())
        };
        assert_eq!(geo(&b4), (3, 0x411, 38, 1038, 3, 4));
        assert_eq!(geo(&b8), (6, 0x822, 57, 1557, 6, 6));
        assert_eq!(geo(&b16), (6, 0x821, 75, 2075, 6, 8));
        assert_eq!(b8, Entry::BASE8);
        // Base 4 is the IR entry of run 6: IR integration 0x4E2, period 300, 4152-sample lines.
        assert_eq!(b4.integration(Model::Plus), 0x4E2);
        assert_eq!((b4.period(Model::Plus), b8.period(Model::Plus), b16.period(Model::Plus)), (300, 675, 982));
        assert_eq!((b4.planes(), b4.line_bytes()), (4, 4152 * 2));
        let w: Vec<String> = b4.window(Model::Plus).iter().map(|r| hex(r.packet.bytes())).collect();
        assert_eq!(
            w,
            [
                "02 06 44 03 82 00 60 01",
                "02 06 44 03 82 06 E2 04",
                "02 06 44 03 82 00 62 01",
                "02 06 44 03 82 04 03 00",
                "02 06 44 03 82 05 11 04"
            ]
        );
        // An IR line: R, G, B interleaved, then the IR plane; sums per plane.
        let line: Vec<u8> = [1u16, 2, 3, 11, 12, 13, 7, 8]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        assert_eq!(accumulate_planes(&line, 2, 4, 1), (1, vec![1, 11, 2, 12, 3, 13, 7, 8]));
        // Base 16's window is reg 4 and reg 5 only (run 5).
        let w: Vec<String> = b16.window(Model::Plus).iter().map(|r| hex(r.packet.bytes())).collect();
        assert_eq!(w, ["02 06 44 03 82 04 06 00", "02 06 44 03 82 05 21 08"]);
    }
}
