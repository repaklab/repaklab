use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use repak_lab::eeprom;
use repak_lab::firmware::OwnStage;
use repak_lab::ihex::{Image, parse_records};
use repak_lab::job::{self, Event, Phase};
use repak_lab::loader;
use repak_lab::session;
use repak_lab::usb;

mod dx_decode;
mod frames;
mod ir;
mod kodak_data;
mod print_sheets;

#[derive(Parser)]
#[command(version, about = "Kodak Pakon F-X35 (F-135) film scanner tool")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List connected Pakon scanners and whether their firmware is loaded.
    List,
    /// Show which memory regions a firmware .hex file writes, and whether it is a known image.
    FwInfo { hex: PathBuf },
    /// Load firmware into a scanner waiting for it (0F05:F235), into RAM only, the way the
    /// original loader does (docs/design/loader.md). The scanner then re-enumerates as 0F05:F135.
    /// By default our own firmware, embedded in this program (docs/design/firmware.md).
    LoadFirmware {
        /// Load a firmware file instead of our own, e.g. Pakon7.hex from your own copy of the
        /// original driver (program files\Pakon\F-135\F135Driver). Only known images are
        /// accepted.
        #[arg(long, conflicts_with_all = ["own", "stage"])]
        firmware: Option<PathBuf>,
        /// Our own firmware (the default; kept for scripts).
        #[arg(long, hide = true)]
        own: bool,
        /// A hardware bring-up build of our firmware instead of the release image (design
        /// §16): hw1 = USB and the FX2's own node only, hw2 = + pins, IFCLK and GPIF; neither
        /// talks to the PICs. Bring-up only, not for scanning.
        #[arg(long, value_parser = ["hw1", "hw2", "full"])]
        stage: Option<String>,
        /// Print every control transfer of the load and exit; no USB access at all.
        #[arg(long)]
        dry_run: bool,
        /// Also read back everything written before the firmware is started (adds read-only
        /// requests the original never sends; see the design doc).
        #[arg(long)]
        verify: bool,
    },
    /// Read the calibration EEPROM (read-only, the requests TLB.dll sends) and save the four
    /// stored copies to a directory. The scanner must be loaded (0F05:F135) and WinUSB-bound.
    EepromBackup {
        /// Directory for the raw copies and summary.txt; existing files are never overwritten.
        #[arg(long)]
        out: PathBuf,
        /// Print the planned requests and exit; no USB access at all.
        #[arg(long)]
        dry_run: bool,
    },
    /// Read-only probe of a loaded scanner (0F05:F135) over its command channel: FX2 status and
    /// version, PicM presence, PIC status, interrupt, lamp and temperature reads
    /// (docs/design/session.md). Stops at the first error.
    Probe {
        /// Talk only to the FX2 node (0x10): status, version, status; nothing to the PICs.
        /// For our bring-up firmware without I2C (HW-1/HW-2, docs/design/firmware.md §16).
        #[arg(long)]
        fx2_only: bool,
        /// With --fx2-only: also read our firmware's diagnostic block (op 0xC2: I2C/GPIF/EP
        /// counters, PA2's boot level), before and after the watch. Our firmware only.
        #[arg(long, requires = "fx2_only")]
        diag: bool,
        /// With --fx2-only: then poll FX2 STATUS once a second for this many seconds, printing
        /// every change (HW-2's stability check).
        #[arg(long, value_name = "SECONDS", requires = "fx2_only")]
        watch: Option<u64>,
        /// Print the packets and exit; no USB access at all.
        #[arg(long)]
        dry_run: bool,
    },
    /// Stage-2 minimal init of a loaded scanner (0F05:F135): FX2 STATUS clear, PIC DevInfo,
    /// PicL thermal limits, lamp control word 0, motor stop, interrupt acknowledge, then the
    /// probe again (docs/design/session.md §6). Stops at the first error.
    Init {
        /// Print the planned sequence and exit; no USB access at all.
        #[arg(long)]
        dry_run: bool,
    },
    /// Stage-3 lamp test of a loaded scanner (0F05:F135): the stage-2 init, TLB's non-motion
    /// set-up (FIFO re-arm, PicL 0x8A, CCD/FPGA/AFE), lamp on with TLB's init values, the
    /// poll-and-acknowledge loop printing lamp status and temperatures every 200 ms, then lamp
    /// off (always) and the probe (docs/design/session.md §7). No film motion. Press Enter to
    /// stop early; the loop also stops on any thermal warning or fault.
    LampTest {
        /// How long to poll with the lamp on, in seconds (1 to 120).
        #[arg(long, default_value_t = session::lamp::DEFAULT_SECONDS,
              value_parser = clap::value_parser!(u64).range(1..=session::lamp::MAX_SECONDS))]
        seconds: u64,
        /// Print the planned sequence and exit; no USB access at all.
        #[arg(long)]
        dry_run: bool,
    },
    /// Emergency lamp off of a loaded scanner (0F05:F135): PicM ping for the model, then PicL
    /// 0x81 currents 0, 0x82 on-times 0, 0x80 = 0, and 0x83 reads until bit 4 (all currents
    /// zero) is set (at most 10, 100 ms apart). Fails with a power-cycle message if it never
    /// sets (docs/design/session.md §7.9).
    LampOff {
        /// Print the planned sequence and exit; no USB access at all.
        #[arg(long)]
        dry_run: bool,
    },
    /// Advance the film: run the transport forward at full speed (Kodak's Advance Film / eject:
    /// PicM A5 7FFE, A0, wait, A2), to move a strip out of the scanner; `--reverse` runs it
    /// backwards (A1 instead of A0) to back a strip out of the entry side. Enter or Ctrl-C stops
    /// it early; the motor stop always runs.
    Advance {
        /// How long to run, ms (1..=30000; PSI's eject is 500, TLX's button 30000).
        #[arg(long, default_value_t = 3000)]
        ms: u32,
        /// Run the transport in reverse (PicM 0xA1).
        #[arg(long)]
        reverse: bool,
        /// Print the packets and exit; no USB access at all.
        #[arg(long)]
        dry_run: bool,
    },
    /// Eject: run the film forward at full speed while reading the guide sensors (PicL 0x93,
    /// read-only) until they read clear and the tail is out (the GUI's Eject button; at most
    /// 180 s). Enter or Ctrl-C stops it early; the motor stop always runs.
    Eject {
        /// Print the packets and exit; no USB access at all.
        #[arg(long)]
        dry_run: bool,
    },
    /// Hardware check for the lamp-off (docs/design/session.md §7.9): stage-2 init, then
    /// exactly TLB's first current-search packets (0x80 = 1, 0x81 currents 1/1/1, 0x82
    /// on-times), one lamp status read, and EXIT WITHOUT SWITCHING OFF. THE LIGHT STAYS ON
    /// until you run `lamp-off` or power-cycle the scanner.
    LampCheckOn {
        /// LED currents R,G,B, each 0..=2, not all 0 (TLB starts at 1,1,1; 2,2,1 is what TLB's
        /// current search reached on hardware and gave visible light; 0 = that colour dark).
        #[arg(long, value_delimiter = ',', default_values_t = [1u32, 1, 1])]
        current: Vec<u32>,
        /// Print the planned sequence and exit; no USB access at all.
        #[arg(long)]
        dry_run: bool,
    },
    /// Stage-4 dark read of a loaded scanner (0F05:F135): the stage-2 init, the stage-3 set-up
    /// without the lamp (LEDs stay off), then TLB's dark data flow: FPGA acquire on, AFE dark
    /// gains/offsets, CCD lines read from EP 0x86, acquire off, FIFO reset, a poll tick and the
    /// probe (docs/design/session.md §8). No film motion, no lamp. Prints per-line R/G/B
    /// min/mean/max.
    DarkRead {
        /// Lines to read (1 to 1000).
        #[arg(long, default_value_t = session::capture::DEFAULT_LINES as u64,
              value_parser = clap::value_parser!(u64).range(1..=session::capture::MAX_LINES as u64))]
        lines: u64,
        /// File for the raw EP 0x86 stream (after the discarded transfers); never overwritten.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Print the planned sequence and exit; no USB access at all.
        #[arg(long)]
        dry_run: bool,
    },
    /// Stage-5 dark calibration of a loaded scanner (0F05:F135), LEDs off, no film motion: the
    /// stage-2 init, the stage-3 set-up without the lamp, TLB's dark-offset search (AFE offsets
    /// stepped until the first pixels read 300 ± 32, at most 8 passes of 32 lines) and its
    /// fixed-pattern dark pass (128 lines averaged per pixel), then the clean-up and the probe
    /// (docs/design/session.md §9). Prints each pass's offsets and means.
    DarkCal {
        /// Directory for offsets.txt, dark_r/g/b.u16 (2000 LE u16 each) and summary.txt;
        /// created if missing, existing files are never overwritten.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Print the planned sequence and exit; no USB access at all.
        #[arg(long)]
        dry_run: bool,
    },
    /// Stage-6 LED calibration of a loaded scanner (0F05:F135), no film motion, nothing in the
    /// film path: the stage-2 init, TLB's lamp-ready wait, the stage-5 dark calibration, then
    /// TLB's LED current search, duty-cycle search with its current/gain bumps and the bright
    /// fixed-pattern pass; LEDs off on every path, then the clean-up and the probe
    /// (docs/design/session.md §10). Prints every pass.
    LedCal {
        /// Directory for light.txt, bright_r/g/b.u32 (2000 LE u32 each, 16.16 gains),
        /// dark_r/g/b.u16 and summary.txt; created if missing, existing files are never
        /// overwritten.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Print the planned sequence and exit; no USB access at all.
        #[arg(long)]
        dry_run: bool,
    },
    /// Read-only film-guide (DX) sensor diagnosis of a loaded scanner (0F05:F135): PicL
    /// data-EEPROM bytes 2-13 (DX levels, guide thresholds, DX pots) via 0x0B/0x07, then ten
    /// live sensor readings (0x93), 200 ms apart. Writes nothing, unless `--set-thresholds`.
    DxDiag {
        /// Instead of the diagnosis, run the guide-threshold step of `led-cal` on its own (film
        /// path empty, LEDs off): read EEPROM 2-9 and 16 sensor samples, and if the empty gate
        /// reads clearly above the thresholds, lower them in the PicL's RAM with `WRITE 0x95`
        /// (not its EEPROM; they last until the PicL loses power), then acknowledge the
        /// resulting events and confirm (docs/design/session.md §10.11).
        #[arg(long)]
        set_thresholds: bool,
        /// Instead of the diagnosis, read the sensors (0x93 only) about every 8 ms for this
        /// many seconds (at most 120) while the film is moved by hand past them, and write the
        /// samples to `--out` (CSV) with a per-channel histogram on the console. Motor and LEDs
        /// are not touched.
        #[arg(long, value_name = "SECONDS")]
        watch: Option<u32>,
        /// CSV file for `--watch`.
        #[arg(long, requires = "watch")]
        out: Option<PathBuf>,
        /// EXPERIMENTAL, with `--watch` (at most 30 s): run the film transport forward at
        /// `--speed` while reading, so the strip passes the sensors as in a scan (Advance film's
        /// motor commands; the motor stop on every path; Enter or Ctrl-C stop early). Feed the
        /// strip at the entry once it starts. The CSV gets a first column `ms`.
        #[arg(long, requires = "watch")]
        run_film: bool,
        /// Motor speed for `--run-film` (Kodak's clamp 1000..=32766; default this unit's Base-16
        /// scan speed, 5860).
        #[arg(long, requires = "run_film", default_value_t = session::advance::WATCH_SPEED,
              value_parser = clap::value_parser!(u16).range(1000..=32766))]
        speed: u16,
        /// Print the packets and exit; no USB access at all.
        #[arg(long)]
        dry_run: bool,
    },
    /// Stage-7 film scan of a loaded scanner (0F05:F135, F-135 Plus), one strip, at Base 16 or
    /// Base 8, for colour negative, positive, B&W or B&W C41 film. Reads the unit's calibration
    /// EEPROM (read-only), runs the stage-2 init and the corrections at the scan's resolution
    /// with the film's light config (guide thresholds, dark, LEDs), then scans in the
    /// original's order with the motor running; stops at film end, marker loss, the time limit
    /// or Enter; LEDs off and motor stopped on every path (docs/design/session.md §11).
    Scan {
        /// The packed roll to write (a new `.fx35` file, never overwritten; its folder created if
        /// missing): strip.raw (u16 LE, lines × P px × R,G,B as received, from film start;
        /// P = 2000 at Base 16, 1500 at Base 8, 1000 at Base 4) and with IR strip-ir.raw (the
        /// IR plane of the same lines, P samples each, as received), both seekable zstd, the
        /// tables and scan.toml (mode, settings, results and DX replies).
        #[arg(long)]
        out: PathBuf,
        /// Resolution: 16 (2000 px), 8 (1500 px) or 4 (1000 px, binned; only with --ir and
        /// colour negative, as the original's run-6 capture shows it).
        #[arg(long, default_value = "16", value_parser = ["4", "8", "16"])]
        res: String,
        /// Film colour: neg (colour negative), pos (positive / slide), bw (B&W), bw-c41.
        #[arg(long, default_value = "neg", value_parser = ["neg", "pos", "bw", "bw-c41"])]
        film: String,
        /// Scratch Removal (IR lane, recorded raw to strip-ir.raw) is ON by default for colour
        /// negative at every resolution (other films scan without it); --no-ir turns it off
        /// (not at Base 4, which always scans with IR).
        #[arg(long, conflicts_with = "ir")]
        no_ir: bool,
        /// Ask for IR explicitly (the default for colour negative; refused for other films).
        #[arg(long, hide = true)]
        ir: bool,
        /// Wall-clock limit of the data flow, 1..=900 s.
        #[arg(long, default_value_t = session::scan::DEFAULT_SECONDS)]
        max_seconds: u64,
        /// The four DX/guide sensors are recorded raw during the scan by default (PicL 0x93 reads
        /// only, about every 5 ms on a second thread, between the scan's own commands) to
        /// dx-raw.csv (ms,line,stored,ch0,ch1,ch2,ch3), for our own DX decoder; --no-dx-raw
        /// turns it off.
        #[arg(long, conflicts_with = "dx_raw")]
        no_dx_raw: bool,
        /// Record the raw DX sensors (the default; kept for scripts).
        #[arg(long, hide = true)]
        dx_raw: bool,
        /// Cut strips: feed the strips one after another; each goes into its own folder
        /// strip_01, strip_02, ... inside the roll. Press Enter when the last strip is through
        /// ("done"); Ctrl-C stops at once. Without it: one uncut roll, ending at its film end.
        #[arg(long)]
        strips: bool,
        /// Cut strips: the longest wait for the next strip, 1..=600 s; then the roll ends cleanly.
        #[arg(long, default_value_t = 120, requires = "strips")]
        strip_wait: u64,
        /// The framing after the scan also writes the Kodak-style rendering (as `frames
        /// --kodak`), with Kodak's bundled data.
        #[arg(long)]
        kodak: bool,
        /// The same with Kodak's data read from this install instead of the bundle (as `frames
        /// --kodak-install`; verification override).
        #[arg(long)]
        kodak_install: Option<PathBuf>,
        /// Print the planned sequence and exit; no USB access at all.
        #[arg(long)]
        dry_run: bool,
        /// DEVELOPMENT ONLY (build feature `sim`): run this scan against the simulated scanner
        /// that replays the stored scan in this packed roll (its first strip: strip.raw,
        /// scan.toml, tables); no USB access at all. Never selects a real device.
        #[cfg(feature = "sim")]
        #[arg(long, hide = true, value_name = "ROLL_FX35")]
        simulate: Option<PathBuf>,
        /// DEVELOPMENT ONLY: the eeprom-backup directory the simulator serves.
        #[cfg(feature = "sim")]
        #[arg(long, hide = true, default_value = "work/eeprom-backup")]
        simulate_eeprom: PathBuf,
    },
    /// Find the frames of a packed roll (offline, no USB) and write <stem>_frames/ beside it:
    /// frame_NN.tif (16-bit RGB, full resolution), frame_NN.png (8-bit preview) and
    /// frames.toml (the rectangles). The resolution and film colour come from the scan's
    /// scan.toml. Framing follows the original's rules (docs/re/capture-scan.md §10); colour
    /// negative follows TLB's colour path with the unit's NegMatrix, then our display step
    /// (docs/design/session.md §11.8); B&W the same, then grey; positive film is linear
    /// transmission (TLB's positive path is not decoded).
    Frames {
        /// The packed roll (`.fx35`; the scan's dark_/bright_ tables and negmatrix.txt are used
        /// if it kept them).
        dir: PathBuf,
        /// A led-cal output directory whose tables to use when the scan kept none (without
        /// either, gains are derived from the strip's own film base).
        #[arg(long)]
        tables: Option<PathBuf>,
        /// An eeprom-backup directory to take the unit's NegMatrix from (for scans that did
        /// not save negmatrix.txt; overrides it if both exist).
        #[arg(long)]
        eeprom: Option<PathBuf>,
        /// Output directory (default <stem>_frames beside the roll).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Write TLB's 12-bit colour output (x 16) to the TIFFs instead of the display values.
        #[arg(long)]
        kodak12: bool,
        /// Also render each colour-negative frame the way Kodak's software does (our
        /// implementation of its decoded rules, docs/design/session.md §12) to
        /// frame_NN_kodak.png (8-bit sRGB), with the roll's balance numbers in kodak.txt.
        /// Kodak's data files are bundled with the program.
        #[arg(long)]
        kodak: bool,
        /// As --kodak, but read Kodak's data files from this install (e.g.
        /// original/iso/fx35install) instead of the bundle (verification override).
        #[arg(long)]
        kodak_install: Option<PathBuf>,
        /// With --kodak: also run our decoded auto-tone stage (CNA, DRA, CITRAS/AST).
        /// Off by default: compared with Kodak's real output it diverges (washed-out look).
        #[arg(long)]
        kodak_tone: bool,
        /// With --kodak: balance only frames FIRST-LAST (1-based, inclusive) as one roll
        /// and render only those, as the original software does with the frames of one scan.
        #[arg(long, value_parser = parse_range)]
        kodak_roll: Option<(usize, usize)>,
        /// With --kodak: build the SCPLut from the roll's FOS line as decoded. Off by
        /// default: Kodak's own output of the same film shows an identity SCPLut (the built
        /// table gives a yellow cast).
        #[arg(long)]
        kodak_scplut: bool,
        /// With --kodak: the film's DX code PRODUCT-GEN as the original software would
        /// have read it. Default: none (our scans read no DX); Kodak then has no FOS (no
        /// illuminant line, identity SCPLut), which is what its output of DX-less films shows.
        #[arg(long, value_parser = parse_dx)]
        kodak_dx: Option<(i16, i16)>,
        /// Base 4 + IR scans: also write each frame cleaned of dust and scratches found in the
        /// IR plane (frame_NN_clean.tif/png) and the defect mask (frame_NN_mask.png); ours,
        /// docs/design/ir-clean.md. The uncleaned frames are written as always.
        #[arg(long)]
        ir_clean: bool,
        /// Picture format: auto (full frame, half frame or XPan panorama from the strip; full
        /// frames and panoramas may mix), or full (exactly the original's framing), half,
        /// xpan for the whole strip (ours, docs/design/frame-geometry.md).
        #[arg(long, default_value = "auto", value_parser = parse_format)]
        format: repak_lab::frames::Choice,
        /// Leave out the even-light step across the line (colour negative: gains from the
        /// scan's own film base that undo the falloff towards the line ends; ours,
        /// docs/design/frame-geometry.md §3). strip.raw is never changed either way.
        #[arg(long)]
        no_flatten: bool,
    },
    /// The IR plane of an IR scan (offline, no USB): writes <stem>_ir/ir.png beside the roll (the
    /// IR plane corrected with its dark/bright tables), ir-mask.png (the dust and scratch mask)
    /// and ir.txt. Full resolution, film travel left to right.
    Ir {
        /// The packed roll (`.fx35`) with strip-ir.raw, dark_ir.u16 and bright_ir.u32.
        dir: PathBuf,
        /// Output directory (default <stem>_ir beside the roll).
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Decode the DX edge codes in our own software from a scan's raw sensor trace
    /// (dx-raw.csv, written by `scan --dx-raw`) or any trace CSV (ms,ch0..ch3), offline, no
    /// USB; compares with the chip's reading (scan.toml [dx]) when the roll has one.
    DxDecode {
        /// A packed roll (`.fx35`, or a strip inside one) with dx-raw.csv, or a trace CSV.
        path: PathBuf,
        /// Slicer levels c0,d1,c2,d3 for the chip's reader (default: the scan's, from scan.toml [guide]).
        #[arg(long)]
        levels: Option<String>,
        /// List every code our decoder found.
        #[arg(long)]
        codes: bool,
    },
    /// Print-ready JPEG pages of a packed roll at 300 dpi (docs/design/print.md), offline, no
    /// USB: one print per page, a grid of prints per sheet with cut marks, or an index sheet.
    /// Frames, order, orientation and adjustments from edits.toml; plain colour.
    PrintSheets {
        /// The packed roll (`.fx35`).
        roll: PathBuf,
        /// Paper: 4x6, 5x7, 8x10, 3.5x5, a6, a5, a4, letter, selphy-postcard, selphy-l,
        /// selphy-card, selphy-square.
        #[arg(long, default_value = "4x6")]
        paper: String,
        /// single, grid or index.
        #[arg(long, default_value = "single")]
        layout: String,
        /// Grid: the print size, a paper name (e.g. 4x6).
        #[arg(long, default_value = "4x6")]
        cell: String,
        /// Index: frames across.
        #[arg(long, default_value_t = 6)]
        cols: usize,
        /// fill (crop to the edge) or fit (whole frame); default fill, fit on selphy-l.
        #[arg(long)]
        fit: Option<String>,
        /// White border (single) or outer margin (grid, index), mm.
        #[arg(long, default_value_t = 0.0)]
        border: f64,
        /// Bleed past the paper edge, mm (default: the paper's, 2 on SELPHY sizes).
        #[arg(long)]
        bleed: Option<f64>,
        /// auto, portrait or landscape.
        #[arg(long, default_value = "auto")]
        orientation: String,
        /// Never turn a frame to fit its print.
        #[arg(long)]
        no_rotate: bool,
        /// No cut marks on grid sheets.
        #[arg(long)]
        no_cut_marks: bool,
        /// Caption under each print (needs a border or gap): %frame%, %no%, %roll%.
        #[arg(long, default_value = "")]
        caption: String,
        /// Prints of each frame (single, grid).
        #[arg(long, default_value_t = 1)]
        copies: usize,
        /// Every frame, not only those marked Use.
        #[arg(long)]
        all: bool,
        /// JPEG quality.
        #[arg(long, default_value_t = 95)]
        quality: u8,
        /// Output directory (default <stem>_print beside the roll).
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Write the Kodak data bundle (crates/repak-lab/data/kodak) from a Kodak install:
    /// the data files the renderer and the DX table read, plus the numbers taken from
    /// PakonIMAu.dll as a text file, index.rs and NOTICE.md. Development only; offline.
    #[command(hide = true)]
    KodakData {
        /// The install (e.g. original/iso/fx35install).
        #[arg(long)]
        install: PathBuf,
        /// Output directory (crates/repak-lab/data/kodak).
        #[arg(long)]
        out: PathBuf,
    },
    /// Print our stage-1 loader as Intel HEX (for the emulator and review).
    #[command(hide = true)]
    Stage1Hex,
}

/// `FIRST-LAST` (two 1-based frame numbers).
fn parse_range(s: &str) -> std::result::Result<(usize, usize), String> {
    let (a, b) = s.split_once('-').ok_or("expected FIRST-LAST, e.g. 19-26")?;
    let n = |x: &str| x.trim().parse::<usize>().map_err(|e| format!("{x}: {e}"));
    Ok((n(a)?, n(b)?))
}

fn parse_format(s: &str) -> std::result::Result<repak_lab::frames::Choice, String> {
    repak_lab::frames::Choice::parse(s).ok_or_else(|| format!("{s}: expected auto, full, half or xpan"))
}

fn parse_dx(s: &str) -> std::result::Result<(i16, i16), String> {
    let (a, b) = s.split_once('-').ok_or("expected PRODUCT-GEN, e.g. 43-1")?;
    let n = |x: &str| match x.trim().parse::<i16>() {
        Ok(v) if v >= 0 => Ok(v),
        Ok(v) => Err(format!("{v}: a DX code is not negative (-1 means not read: leave the option out)")),
        Err(e) => Err(format!("{x}: {e}")),
    };
    Ok((n(a)?, n(b)?))
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::List => list(),
        Command::FwInfo { hex } => fw_info(&hex),
        Command::LoadFirmware {
            firmware,
            own,
            stage,
            dry_run,
            verify,
        } => {
            let _ = own;
            let source = match firmware {
                Some(path) => FirmwareSource::File(path),
                None => FirmwareSource::Own(match stage.as_deref() {
                    Some("hw1") => OwnStage::Hw1,
                    Some("hw2") => OwnStage::Hw2,
                    _ => OwnStage::Full,
                }),
            };
            load_firmware(&source, dry_run, verify)
        }
        Command::EepromBackup { out, dry_run } => eeprom_backup(&out, dry_run),
        Command::Probe {
            fx2_only,
            diag,
            watch,
            dry_run,
        } => probe(fx2_only, diag, watch, dry_run),
        Command::Init { dry_run } => init(dry_run),
        Command::LampTest { seconds, dry_run } => lamp_test(seconds, dry_run),
        Command::LampOff { dry_run } => lamp_off_cmd(dry_run),
        Command::Advance { ms, reverse, dry_run } => advance_cmd(ms, reverse, dry_run),
        Command::Eject { dry_run } => eject_cmd(dry_run),
        Command::LampCheckOn { current, dry_run } => lamp_check_on_cmd(&current, dry_run),
        Command::DarkRead {
            lines,
            out,
            dry_run,
        } => dark_read(lines as usize, out.as_deref(), dry_run),
        Command::DarkCal { out, dry_run } => dark_cal(out.as_deref(), dry_run),
        Command::LedCal { out, dry_run } => led_cal(out.as_deref(), dry_run),
        Command::Scan {
            out,
            res,
            film,
            no_ir,
            ir,
            max_seconds,
            no_dx_raw,
            dx_raw,
            strips,
            strip_wait,
            kodak,
            kodak_install,
            dry_run,
            #[cfg(feature = "sim")]
            simulate,
            #[cfg(feature = "sim")]
            simulate_eeprom,
        } => {
            #[cfg(feature = "sim")]
            let simulated = simulate.map(|d| (d, simulate_eeprom));
            #[cfg(not(feature = "sim"))]
            let simulated: Option<(PathBuf, PathBuf)> = None;
            // IR and raw DX by default (user decision 2026-12-09): IR for colour negative
            // unless --no-ir (an explicit --ir with another film is refused by the mode check).
            let ir = !no_ir && (ir || film == "neg");
            let dx_raw = dx_raw || !no_dx_raw;
            let strips = strips.then(|| session::scan::Strips {
                wait: Duration::from_secs(strip_wait).clamp(Duration::from_secs(1), session::scan::STRIP_WAIT_MAX),
                max: session::scan::MAX_STRIPS,
            });
            scan(&out, &res, &film, ir, max_seconds, dx_raw, strips, kodak, kodak_install.as_deref(), dry_run, simulated)
        }
        Command::DxDiag {
            set_thresholds,
            watch,
            out,
            run_film,
            speed,
            dry_run,
        } => {
            if let (Some(secs), true) = (watch, run_film) {
                dx_watch_running(secs, speed, out.as_deref(), dry_run)
            } else if let Some(secs) = watch {
                dx_watch(secs, out.as_deref(), dry_run)
            } else if set_thresholds {
                dx_set_thresholds(dry_run)
            } else {
                dx_diag(dry_run)
            }
        }
        Command::Frames {
            dir,
            tables,
            eeprom,
            out,
            kodak12,
            kodak,
            kodak_install,
            kodak_tone,
            kodak_roll,
            kodak_scplut,
            kodak_dx,
            ir_clean,
            format,
            no_flatten,
        } => frames::frames(
            &dir,
            &frames::Opts {
                tables: tables.as_deref(),
                eeprom: eeprom.as_deref(),
                out: out.as_deref(),
                kodak12,
                kodak,
                kodak_install: kodak_install.as_deref(),
                kodak_tone,
                kodak_roll,
                kodak_scplut,
                kodak_dx,
                ir_clean,
                format,
                no_flatten,
            },
        ),
        Command::Ir { dir, out } => ir::ir(&dir, out.as_deref()),
        Command::DxDecode { path, levels, codes } => dx_decode::run(&path, levels.as_deref(), codes),
        Command::PrintSheets {
            roll,
            paper,
            layout,
            cell,
            cols,
            fit,
            border,
            bleed,
            orientation,
            no_rotate,
            no_cut_marks,
            caption,
            copies,
            all,
            quality,
            out,
        } => print_sheets::run(
            &roll,
            &print_sheets::Opts {
                paper,
                layout,
                cell,
                cols,
                fit,
                border,
                bleed,
                orientation,
                no_rotate,
                no_cut_marks,
                caption,
                copies,
                all,
                quality,
                out,
            },
        ),
        Command::KodakData { install, out } => kodak_data::kodak_data(&install, &out),
        Command::Stage1Hex => {
            print!("{}", repak_lab::stage1::to_hex());
            Ok(())
        }
    }
}

fn list() -> Result<()> {
    let mut found = 0;
    for dev in usb::enumerate()? {
        let Some(state) = dev.state else {
            continue;
        };
        found += 1;
        println!(
            "{:04x}:{:04x} rev {:04x}  bus {} port {:?}  driver {}",
            dev.vid,
            dev.pid,
            dev.bcd_device,
            dev.bus_id,
            dev.port_chain,
            dev.driver.as_deref().unwrap_or("-"),
        );
        println!("    {state:?}");
    }
    if found == 0 {
        println!("no Pakon scanner found");
    }
    Ok(())
}

fn read_image(path: &Path) -> Result<(String, Image)> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let image = Image::parse(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok((text, image))
}

fn fw_info(path: &Path) -> Result<()> {
    let (_, image) = read_image(path)?;
    println!("{image}");
    println!("digest {}", image.digest());
    match repak_lab::firmware::identify(&image) {
        Ok(k) => println!(
            "known image: {} for bcdDevice {:04x} ({})",
            k.name, k.bcd_device, k.note
        ),
        Err(e) => println!("{e}"),
    }
    Ok(())
}

/// Where `load-firmware` takes the image from.
enum FirmwareSource {
    /// A `.hex` file (the user's copy of Kodak's firmware, or any image in the allow-list).
    File(PathBuf),
    /// Our own firmware, embedded in the library.
    Own(OwnStage),
}

fn load_firmware(source: &FirmwareSource, dry_run: bool, verify: bool) -> Result<()> {
    let (label, text, image) = match source {
        FirmwareSource::File(path) => {
            let (text, image) = read_image(path)?;
            (path.display().to_string(), text, image)
        }
        FirmwareSource::Own(stage) => {
            let text = stage.hex().to_string();
            let image = Image::parse(&text).context("parsing the embedded firmware")?;
            (format!("(embedded) {}", stage.file_name()), text, image)
        }
    };
    let records = parse_records(&text).with_context(|| format!("parsing {label}"))?;
    let plan = loader::plan(&records, verify);

    if dry_run {
        let known = repak_lab::firmware::identify(&image)?;
        println!(
            "firmware {} = {} for bcdDevice {:04x} ({})",
            label, known.name, known.bcd_device, known.note
        );
        if known.bring_up {
            println!("bring-up build (docs/design/firmware.md §16): not for scanning");
        }
        println!("dry run: no USB access; the board check (bcdDevice) happens on a real load");
        println!(
            "{} control transfers, bmRequestType bRequest wValue wIndex wLength data:",
            plan.steps.len()
        );
        for (i, s) in plan.steps.iter().enumerate() {
            println!("{i:4}  {s}");
        }
        return Ok(());
    }

    // The job prints nothing itself; `transfers` is set while the progress line is open.
    let mut transfers = false;
    let result = job::load_firmware(&image, &records, verify, &mut |e| match e {
        Event::FirmwareLoading {
            name,
            vid,
            pid,
            bcd_device,
        } => println!("loading {name} into {vid:04x}:{pid:04x} rev {bcd_device:04x}"),
        Event::FirmwareProgress { done, total } => {
            transfers = true;
            if (done - 1) % 100 == 0 || done == total {
                eprint!("\r{done}/{total} transfers");
            }
        }
        Event::FirmwareStarted { unconfirmed } => {
            eprintln!();
            transfers = false;
            match unconfirmed {
                None => println!("firmware started"),
                Some(e) => {
                    println!("firmware release not acknowledged ({e}); waiting for it anyway")
                }
            }
        }
        _ => {}
    });
    if transfers {
        eprintln!();
    }
    let d = result?;
    println!(
        "0f05:f135 rev {:04x} arrived after {:.1} s (driver {}); on Windows it needs its own WinUSB binding",
        d.bcd_device,
        d.after.as_secs_f32(),
        d.driver.as_deref().unwrap_or("-")
    );
    if let FirmwareSource::Own(stage) = source
        && d.bcd_device != stage.arrives_as()
    {
        println!(
            "note: {} should arrive as rev {:04x}; rev {:04x} is another firmware",
            stage.file_name(),
            stage.arrives_as(),
            d.bcd_device
        );
    }
    Ok(())
}

fn eeprom_backup(out: &Path, dry_run: bool) -> Result<()> {
    if dry_run {
        println!(
            "dry run: no USB access. Requests (bmRequestType bRequest wValue wIndex wLength):"
        );
        for l in eeprom::dry_run_lines() {
            println!("  {l}");
        }
        return Ok(());
    }
    let existing: Vec<_> = eeprom::COPIES
        .iter()
        .map(|c| c.file)
        .chain(["summary.txt"])
        .filter(|f| out.join(f).exists())
        .collect();
    if !existing.is_empty() {
        bail!(
            "{} already contains {}; refusing to overwrite",
            out.display(),
            existing.join(", ")
        );
    }

    let link = usb::Link::open_loaded()?;
    let mut bus = link.control();
    let results = eeprom::read_all(&mut bus, |i| {
        eprintln!("reading {}", eeprom::COPIES[i].file)
    })?;
    drop(link);

    std::fs::create_dir_all(out).with_context(|| format!("creating {}", out.display()))?;
    let mut summary = String::new();
    for r in &results {
        use std::io::Write;
        let path = out.join(r.copy.file);
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .and_then(|mut f| f.write_all(&r.raw))
            .with_context(|| format!("writing {}", path.display()))?;
        summary.push_str(&r.summary_line());
        summary.push('\n');
    }
    let path = out.join("summary.txt");
    {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .and_then(|mut f| f.write_all(summary.as_bytes()))
            .with_context(|| format!("writing {}", path.display()))?;
    }
    print!("{summary}");
    Ok(())
}

fn probe(fx2_only: bool, diag: bool, watch: Option<u64>, dry_run: bool) -> Result<()> {
    if dry_run {
        println!(
            "dry run: no USB access. Each request is one bulk OUT on EP {:#04x}, then one bulk IN on EP {:#04x}, {} ms timeout each.",
            session::EP_OUT,
            session::EP_IN,
            session::TIMEOUT.as_millis()
        );
        if fx2_only {
            println!("\nFX2 node only (0x10), nothing to the PICs:");
            for (i, r) in session::FX2_ONLY_PLAN.iter().enumerate() {
                println!("  {i:2}  {:<16} {}", r.packet.to_string(), r.name);
            }
            if diag {
                println!("  then {:<16} {}", session::FX2_DIAG.packet.to_string(), session::FX2_DIAG.name);
            }
            if let Some(s) = watch {
                println!(
                    "  then {:<16} {} once a second for {s} s{}",
                    session::FX2_STATUS.packet.to_string(),
                    session::FX2_STATUS.name,
                    if diag { ", then the diagnostics again" } else { "" }
                );
            }
            return Ok(());
        }
        for model in session::Model::ALL {
            println!("\nIf PicM answers as {model}:");
            for (i, r) in session::plan(model).iter().enumerate() {
                println!("  {i:2}  {:<16} {}", r.packet.to_string(), r.name);
                println!("      {:<16} from {}", "", r.source);
            }
        }
        println!(
            "\nThe 0x44 ping is sent at most twice; 0x24 only if 0x44 gave NoAck both times. Bootloader addresses 0x46/0x26 are never probed."
        );
        return Ok(());
    }

    let (link, mut ch) = usb::open_command_channel()?;
    let show = |s: &session::Step| {
        println!(
            "{:<34} -> {:<16} <- {}",
            s.request.name,
            s.request.packet.to_string(),
            session::hex(&s.raw)
        );
        println!("{:<34}    {}", "", s.answer);
    };
    if fx2_only {
        let result = session::run_fx2_only(&mut ch, show).map_err(anyhow::Error::from).and_then(|()| {
            if diag {
                fx2_diag(&mut ch)?;
            }
            if let Some(secs) = watch {
                fx2_watch(&mut ch, secs)?;
                if diag {
                    fx2_diag(&mut ch)?;
                }
            }
            Ok(())
        });
        drop(ch);
        drop(link);
        result?;
        println!("FX2 node probe complete");
        return Ok(());
    }
    let result = session::run(&mut ch, show);
    drop(ch);
    drop(link);
    let model = result?;
    println!("probe complete: {model}");
    Ok(())
}

/// Our firmware's 0xC2 block, labelled (docs/design/firmware.md I1).
fn fx2_diag<C: session::Channel>(ch: &mut C) -> Result<()>
where
    C::Error: std::error::Error + Send + Sync + 'static,
{
    let d = session::fx2_diag(ch, |_| {})?;
    let b = |i: usize| d.get(i).copied().unwrap_or(0);
    println!(
        "diagnostics (0xC2) [{}]: I2C NAK {}, I2C timeout {}, I2C checksum {}, GPIF re-triggers {}, EP6 full {}, EP1 framing {}, PA2 boot level {}",
        session::hex(&d),
        b(0),
        b(1),
        b(2),
        b(3),
        b(4),
        b(5),
        b(6)
    );
    Ok(())
}

/// FX2 STATUS once a second for `secs` seconds: every change printed, a summary at the end.
fn fx2_watch<C: session::Channel>(ch: &mut C, secs: u64) -> Result<()>
where
    C::Error: std::error::Error + Send + Sync + 'static,
{
    let t0 = std::time::Instant::now();
    let mut last: Option<u8> = None;
    let (mut polls, mut changes) = (0u64, 0u64);
    println!("watching FX2 STATUS for {secs} s (Ctrl-C ends it; nothing but STATUS reads is sent)");
    for i in 0..=secs {
        let deadline = t0 + Duration::from_secs(i);
        if let Some(d) = deadline.checked_duration_since(std::time::Instant::now()) {
            std::thread::sleep(d);
        }
        let s = session::fx2_status(ch, |_| {})
            .with_context(|| format!("STATUS poll {polls} at {:.1} s", t0.elapsed().as_secs_f64()))?;
        polls += 1;
        if last != Some(s) {
            if last.is_some() {
                changes += 1;
            }
            println!("{:7.1} s  STATUS {s:#04x}", t0.elapsed().as_secs_f64());
            last = Some(s);
        }
    }
    println!(
        "{polls} STATUS polls over {:.0} s, all answered; {changes} change(s); last {:#04x}",
        t0.elapsed().as_secs_f64(),
        last.unwrap_or(0)
    );
    Ok(())
}

fn print_request(prefix: &str, r: &session::Request) {
    println!("  {prefix:>2}  {:<26} {}", r.packet.to_string(), r.name);
    println!("      {:<26} from {}", "", r.source);
}

/// [`print_request`] of a write, with the STATUS polls that follow it on a PIC.
fn print_write(prefix: &str, r: &session::Request) {
    print_request(prefix, r);
    if r.packet.addr() != session::FX2 {
        println!(
            "      {:<26} then STATUS polls until bit0 clears",
            format!("03 01 {:02X} (repeated)", r.packet.addr())
        );
    }
}

fn init(dry_run: bool) -> Result<()> {
    use session::init::{self as init, Planned};
    if dry_run {
        println!(
            "dry run: no USB access. Each request is one bulk OUT on EP {:#04x}, then one bulk IN on EP {:#04x}, {} ms timeout each.",
            session::EP_OUT,
            session::EP_IN,
            session::TIMEOUT.as_millis()
        );
        println!(
            "Every WRITE/COMMAND must be answered 07 02 addr 00; the init stops at the first error, busy timeout or unexpected reply."
        );
        for model in session::Model::ALL {
            println!("\nIf PicM answers as {model}:");
            for (i, p) in init::plan(model).iter().enumerate() {
                match p {
                    Planned::Send(r) => print_request(&i.to_string(), r),
                    Planned::Polls(a) => println!(
                        "  {i:2}  {:<26} STATUS polls until bit0 clears: at most {}, the n-th followed by n ms while busy; stop if bits 0x36 were seen",
                        format!("03 01 {a:02X} (repeated)"),
                        init::READY_POLLS
                    ),
                    Planned::AckIfPending(a) => println!(
                        "  {i:2}  {:<26} only if the reg-2 reply above has header bit7 and flags != 0: mm = those flags (then STATUS polls)",
                        format!("02 05 {a:02X} 02 06 00 mm")
                    ),
                    Planned::Probe(m) => {
                        println!("  {i:2}  then the stage-1 probe:");
                        for (j, r) in session::plan(*m).into_iter().enumerate() {
                            print_request(&format!("{}", (b'a' + j as u8) as char), r);
                        }
                    }
                }
            }
        }
        println!(
            "\nThe 0x44 ping is sent at most twice; 0x24 only if 0x44 gave NoAck both times. Bootloader addresses are never addressed; no WRITE/COMMAND uses {}.",
            init::FORBIDDEN_CMDS
                .iter()
                .map(|c| format!("{c:#04x}"))
                .collect::<Vec<_>>()
                .join("/")
        );
        return Ok(());
    }

    let (link, mut ch) = usb::open_command_channel()?;
    let result = init::run(&mut ch, |s| {
        if s.raw.is_empty() {
            println!("{:<44}    (nothing sent) {}", s.request.name, s.answer);
            return;
        }
        println!(
            "{:<44} -> {:<26} <- {}",
            s.request.name,
            s.request.packet.to_string(),
            session::hex(&s.raw)
        );
        println!("{:<44}    {}", "", s.answer);
        println!("{:<44}    from {}", "", s.request.source);
    });
    drop(ch);
    drop(link);
    let model = result?;
    println!("init complete: {model}");
    Ok(())
}

fn print_off_check(prefix: &str, r: &session::Request) {
    print_request(prefix, r);
    println!(
        "      {:<26} read until byte 0 bit 4 (all LED currents zero) is set: at most {} reads, {} ms apart; if it never sets: error, power-cycle the scanner",
        "",
        session::lamp::OFF_READS,
        session::lamp::OFF_READ_GAP_MS
    );
}

/// `lamp-off` and `lamp-check-on` dry run: the packets, no USB access.
fn lamp_cmd_dry_run(check_on: Option<[u32; 3]>) {
    use session::{init, lamp};
    println!(
        "dry run: no USB access. Each request is one bulk OUT on EP {:#04x}, then one bulk IN on EP {:#04x}, {} ms timeout each.",
        session::EP_OUT,
        session::EP_IN,
        session::TIMEOUT.as_millis()
    );
    for model in session::Model::ALL {
        println!("\nIf PicM answers as {model}:");
        let m = usize::from(model != session::Model::Plus);
        let mut i = 0;
        let mut item = |r: &session::Request| {
            print_write(&i.to_string(), r);
            i += 1;
        };
        if let Some(currents) = check_on {
            println!(
                "  the stage-2 init for {model} first (see `repak-lab-cli init --dry-run`); it now includes the zero-currents write. Then exactly:"
            );
            for r in &lamp::check_on_requests(model, currents) {
                item(r);
            }
            println!(
                "  {i:2}  {:<26} one lamp status read, printed; NO lamp off follows",
                session::PIC_READS[m][4].packet.to_string()
            );
            println!(
                "\nTHE LIGHT STAYS ON after this command exits, until you run `repak-lab-cli lamp-off` or power-cycle the scanner."
            );
        } else {
            println!("  the PicM ping only (as init: 0x44, 0x24 only if 0x44 gave NoAck), then:");
            for r in &lamp::LAMP_OFF[m] {
                item(r);
            }
            print_off_check(&i.to_string(), &session::PIC_READS[m][4]);
        }
    }
    println!(
        "\nNo WRITE/COMMAND uses {}; no bootloader address is ever addressed. Init's zero-currents write: {}",
        init::FORBIDDEN_CMDS
            .iter()
            .map(|c| format!("{c:#04x}"))
            .collect::<Vec<_>>()
            .join("/"),
        init::ZERO_CURRENTS[0].packet
    );
}

fn advance_cmd(ms: u32, reverse: bool, dry_run: bool) -> Result<()> {
    use session::advance;
    let ms = ms.clamp(1, advance::MAX_MS);
    let way = if reverse { "reversing" } else { "advancing" };
    if dry_run {
        let m = session::Model::Plus;
        println!("dry run: no USB access. The PicM ping for the model (as init), then:");
        print_request("", &session::scan::motor_speed_request(m, advance::SPEED));
        if reverse {
            print_request("", &session::scan::motor_reverse_request(m));
        } else {
            print_request("", &session::scan::motor_run_request(m));
        }
        println!("      wait {ms} ms (20 ms steps; Enter or Ctrl-C ends it early)");
        println!("      04 03 44 00 A2             PicM motor stop (command 0xA2), on every path");
        return Ok(());
    }
    let stop = stop_flag()?;
    println!("{way} the film for up to {ms} ms; press Enter or Ctrl-C to stop (the motor stop still runs)");
    let mut c = job::open_loaded()?;
    let result = job::advance_film(&mut c, ms, reverse, &stop, &mut |e| {
        if let Event::Step(s) = e {
            print_step(&s)
        }
    });
    drop(c);
    let a = result?;
    println!(
        "film {}: {}, motor ran {} ms{}, motor stopped",
        if reverse { "reversed" } else { "advanced" },
        a.model,
        a.ran_ms,
        if a.stopped { " (stopped early)" } else { "" }
    );
    Ok(())
}

fn eject_cmd(dry_run: bool) -> Result<()> {
    use session::advance;
    if dry_run {
        let m = session::Model::Plus;
        println!("dry run: no USB access. The PicM ping for the model (as init), then:");
        print_request("", &session::scan::motor_speed_request(m, advance::SPEED));
        print_request("", &session::scan::motor_run_request(m));
        println!("      while running, every 20 ms:");
        print_request("", &session::dxdiag::live(m.pic_l()));
        println!(
            "      until guide channels 0 and 2 read >= {} for {} ms, then {} ms more (at most {} ms)",
            session::dxdiag::EMPTY_MIN,
            advance::CLEAR_MS,
            advance::OUT_MS,
            advance::EJECT_MAX_MS
        );
        println!("      04 03 44 00 A2             PicM motor stop (command 0xA2), on every path");
        return Ok(());
    }
    let stop = stop_flag()?;
    println!("ejecting the film; press Enter or Ctrl-C to stop (the motor stop still runs)");
    let mut c = job::open_loaded()?;
    let result = job::eject_film(&mut c, &stop, &mut |e| {
        if let Event::Step(s) = e {
            print_step(&s)
        }
    });
    drop(c);
    let a = result?;
    let how = match (a.stopped, a.out) {
        (true, _) => "stopped early",
        (false, Some(true)) => "guide sensors clear, film out",
        _ => "TIME LIMIT: the guide sensors still read film",
    };
    println!("eject: {}, motor ran {} ms, {how}, motor stopped", a.model, a.ran_ms);
    Ok(())
}

fn lamp_off_cmd(dry_run: bool) -> Result<()> {
    if dry_run {
        lamp_cmd_dry_run(None);
        return Ok(());
    }
    let mut c = job::open_loaded()?;
    let result = job::lamp_off(&mut c, &mut |e| {
        if let Event::Step(s) = e {
            print_step(&s)
        }
    });
    drop(c);
    let job::LampOff { model, reads } = result?;
    println!("lamp off: {model}, all LED currents zero (status bit 4 set at read {reads})");
    Ok(())
}

fn lamp_check_on_cmd(current: &[u32], dry_run: bool) -> Result<()> {
    let max = session::lamp::CHECK_MAX_CURRENT;
    let currents: [u32; 3] = match current {
        [r, g, b] if [r, g, b].iter().all(|c| **c <= max) && [r, g, b].iter().any(|c| **c > 0) => {
            [*r, *g, *b]
        }
        _ => bail!("--current takes three values R,G,B, each 0..={max}, not all 0"),
    };
    if dry_run {
        lamp_cmd_dry_run(Some(currents));
        return Ok(());
    }
    println!(
        "lamp-check-on: the LEDs will be switched on dimly and LEFT ON when this command exits. Run `repak-lab-cli lamp-off` afterwards (or power-cycle the scanner)."
    );
    let (link, mut ch) = usb::open_command_channel()?;
    let result = session::lamp::check_on(&mut ch, currents, print_step);
    drop(ch);
    drop(link);
    let (model, status) = result?;
    println!(
        "lamp status (0x83) byte 0 = {status:#04x} ({model}); bit 4 (all currents zero) is {}",
        if status & session::lamp::LAMP_STATUS_CURRENTS_ZERO != 0 {
            "SET: unexpected after switching the LEDs on"
        } else {
            "clear: the currents are on"
        }
    );
    println!(
        "THE LIGHT IS STILL ON and stays on until you run `repak-lab-cli lamp-off` or power-cycle the scanner."
    );
    Ok(())
}

/// The packets of the guide-threshold step, for the dry runs (PicL address `l`).
fn print_guide_plan(prefix: &str, l: u8) {
    use session::dxdiag;
    println!(
        "{prefix}guide-threshold step (film path empty, LEDs off; docs/design/session.md §10.11):"
    );
    println!("{prefix}  EEPROM 2..9, each: WRITE select then STATUS polls, then READ 1 byte:");
    print_request("", &dxdiag::ee_select(l, 2));
    print_request("", &dxdiag::ee_fetch(l));
    println!(
        "{prefix}  then up to {} reads of 0x93 ({} usable samples wanted, {} ms apart; an error reply is retried):",
        dxdiag::THRESH_ATTEMPTS,
        dxdiag::THRESH_SAMPLES,
        dxdiag::THRESH_GAP_MS
    );
    print_request("", &dxdiag::live(l));
    println!(
        "{prefix}  skipped (nothing more sent) if a guide channel (0, 2) spreads by more than {} or reads below {}, or if the new thresholds are not below the current ones; else per channel T = Emin - (Emin >> 3), within [{}, Emin - 8]:",
        dxdiag::SPREAD_MAX,
        dxdiag::EMPTY_MIN,
        dxdiag::THRESH_FLOOR
    );
    print_request(
        "",
        &dxdiag::set_levels(l, &[0x33, 0x93, 0x36, 0x3F, 0x90, 0xF3, 0x99, 0xC7]),
    );
    println!(
        "{prefix}      (example: EEPROM 83 93 58 3F E6 F3 D3 C7 and empty readings 164/174; bytes 0 and 2 become 0.3125 x the empty reading (clock slicers), bytes 4 and 6 the guide thresholds; STATUS polls follow)"
    );
    println!(
        "{prefix}  then {} ms, PicL reg 2 (up to {} reads, 20 ms apart, for flag 0x20), 0x90 reads until the queue is empty (at most {}), reg-6 acknowledge of 0x20 only if reg 2 showed it, one more 0x90 and one 0x93 to confirm:",
        dxdiag::FOLLOW_MS,
        dxdiag::FLAG_POLLS,
        dxdiag::DRAIN_MAX
    );
    print_request("", &session::PIC_READS[0][3]);
    print_request("", &session::lamp::DX_READ[0]);
    println!(
        "{prefix}      acknowledge: {}",
        session::init::ack_request(session::Model::Plus, 0x40, 0x20, 0x20)
            .map(|r| r.packet.to_string())
            .unwrap_or_default()
    );
}

fn dx_set_thresholds(dry_run: bool) -> Result<()> {
    use session::dxdiag;
    if dry_run {
        println!("dry run: no USB access. The PicM ping for the model (as init), then, for PicL 0x40 (0x20 on an F-135):");
        print_guide_plan("", 0x40);
        return Ok(());
    }
    let (link, mut ch) = usb::open_command_channel()?;
    let result = dxdiag::run_set_thresholds(&mut ch, print_step);
    drop(ch);
    drop(link);
    let (model, g) = result?;
    println!("\n{model}:");
    for l in g.lines() {
        println!("{l}");
    }
    if g.confirmed == Some(false) {
        bail!("thresholds written but not confirmed");
    }
    Ok(())
}

fn dx_diag(dry_run: bool) -> Result<()> {
    use session::dxdiag;
    if dry_run {
        println!("dry run: no USB access. The PicM ping for the model (as init), then for PicL 0x40 (0x20 on an F-135):");
        for a in dxdiag::TABLE {
            print_request("", &dxdiag::ee_select(0x40, a));
            println!("      {:<26} then STATUS polls until bit0 clears", "03 01 40 (repeated)");
            print_request("", &dxdiag::ee_fetch(0x40));
        }
        print_request(&format!("{}x", dxdiag::SAMPLES), &dxdiag::live(0x40));
        return Ok(());
    }
    let (link, mut ch) = usb::open_command_channel()?;
    let result = dxdiag::run(&mut ch, print_step);
    drop(ch);
    drop(link);
    let d = result?;
    println!("\n{}: PicL data EEPROM, DX table:", d.model);
    for (a, v) in &d.table {
        let what = match a {
            2..=5 => "DX level",
            6 => "guide threshold, channel 0",
            8 => "guide threshold, channel 2",
            7 | 9 => "threshold",
            _ => "DX pot",
        };
        println!("  [{a:#04x}] = {v:#04x} ({v:3})  {what}");
    }
    println!("live readings, channels 0-3 (0 and 2 = guide sensors; 'film' while reading <= threshold):");
    for s in &d.live {
        println!("  {:3} {:3} {:3} {:3}", s[0], s[1], s[2], s[3]);
    }
    Ok(())
}

fn dx_watch(secs: u32, out: Option<&Path>, dry_run: bool) -> Result<()> {
    use session::dxdiag;
    if dry_run {
        println!("dry run: no USB access. The PicM ping for the model (as init), then for PicL 0x40 (0x20 on an F-135), every {} ms for {} s:", dxdiag::WATCH_GAP_MS, secs.min(dxdiag::WATCH_MAX_SECS));
        print_request("", &dxdiag::live(0x40));
        return Ok(());
    }
    let (link, mut ch) = usb::open_command_channel()?;
    println!(
        "reading the sensors for {} s: move the strip by hand past them now",
        secs.min(dxdiag::WATCH_MAX_SECS)
    );
    let result = dxdiag::watch(&mut ch, secs, print_step);
    drop(ch);
    drop(link);
    let (model, s) = result?;
    println!("{model}: {} samples", s.len());
    if let Some(p) = out {
        let mut t = String::from("ch0,ch1,ch2,ch3\n");
        for v in &s {
            t.push_str(&format!("{},{},{},{}\n", v[0], v[1], v[2], v[3]));
        }
        std::fs::write(p, t).with_context(|| format!("writing {}", p.display()))?;
        println!("samples written to {}", p.display());
    }
    print_channel_stats(&s);
    Ok(())
}

/// Per-channel range and a histogram in steps of 16, for the watch commands.
fn print_channel_stats(s: &[[u8; 4]]) {
    for c in 0..4 {
        let mut h = [0usize; 16];
        for v in s {
            h[(v[c] >> 4) as usize] += 1;
        }
        let min = s.iter().map(|v| v[c]).min().unwrap_or(0);
        let max = s.iter().map(|v| v[c]).max().unwrap_or(0);
        let bins: Vec<String> = h.iter().map(|n| format!("{n:5}")).collect();
        println!("  ch{c} {min:3}..{max:3}  per 16: {}", bins.join(""));
    }
}

/// `dx-diag --watch N --run-film`: the film runs forward while the sensors are read.
fn dx_watch_running(secs: u32, speed: u16, out: Option<&Path>, dry_run: bool) -> Result<()> {
    use session::{advance, dxdiag, scan};
    let ms = (secs * 1000).clamp(1, advance::MAX_MS);
    let m = session::Model::Plus;
    if dry_run {
        println!("dry run: no USB access. EXPERIMENTAL. The PicM ping for the model, then (F-135 Plus addresses):");
        print_request("1", &scan::motor_speed_request(m, speed));
        print_request("2", &scan::motor_run_request(m));
        println!("  then for {} ms, as fast as the bus allows (2 ms pause):", ms);
        print_request("3", &dxdiag::live(m.pic_l()));
        print_request("4", &advance::stop_request(m));
        println!("The motor stop (4) is sent on every path once (1) may have gone out; Enter or Ctrl-C stop early.");
        return Ok(());
    }
    let stop = stop_flag()?;
    let (link, mut ch) = usb::open_command_channel()?;
    println!(
        "EXPERIMENTAL: the film transport runs forward at speed {speed} for {} s while the DX sensors are read. Feed the strip at the entry now; Enter or Ctrl-C stops.",
        ms / 1000
    );
    // The thousands of 0x93 reads go to the CSV, not the console.
    let result = advance::advance_watching(&mut ch, ms, speed, || stop.is_requested(), |s: &session::Step| {
        if s.request.packet.bytes() != dxdiag::live(0x40).packet.bytes() {
            print_step(s)
        }
    });
    drop(ch);
    drop(link);
    let (done, s) = result?;
    println!(
        "{}: motor ran {} ms{}, then stopped; {} samples",
        done.model,
        done.ran_ms,
        if done.stopped { " (stopped by you)" } else { "" },
        s.len()
    );
    if let Some(p) = out {
        let mut t = String::from("ms,ch0,ch1,ch2,ch3\n");
        for (ms, v) in &s {
            t.push_str(&format!("{ms},{},{},{},{}\n", v[0], v[1], v[2], v[3]));
        }
        std::fs::write(p, t).with_context(|| format!("writing {}", p.display()))?;
        println!("samples written to {}", p.display());
    }
    let v: Vec<[u8; 4]> = s.iter().map(|x| x.1).collect();
    print_channel_stats(&v);
    Ok(())
}

/// A stop request from Enter on stdin or from Ctrl-C. Both only set the flag; the command's own
/// loop sees it and takes its clean stop path (LEDs off, motor stop), so Ctrl-C never kills the
/// process with the LEDs lit or the motor running. EOF on stdin (no console) does not stop.
fn stop_flag() -> Result<job::StopToken> {
    let stop = job::StopToken::new();
    {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut line = String::new();
            if matches!(std::io::stdin().read_line(&mut line), Ok(n) if n > 0) {
                stop.request();
            }
        });
    }
    {
        let stop = stop.clone();
        ctrlc::set_handler(move || {
            if stop.request() {
                eprintln!("\nCtrl-C: stopping cleanly (LEDs off, motor stop)...");
            }
        })
        .context("installing the Ctrl-C handler")?;
    }
    Ok(stop)
}

fn print_step(s: &session::Step) {
    if s.raw.is_empty() {
        println!("{:<44}    (nothing sent) {}", s.request.name, s.answer);
        return;
    }
    println!(
        "{:<44} -> {:<26} <- {}",
        s.request.name,
        s.request.packet.to_string(),
        session::hex(&s.raw)
    );
    println!("{:<44}    {}", "", s.answer);
}

fn lamp_test(seconds: u64, dry_run: bool) -> Result<()> {
    use session::lamp::{self, Planned};
    if dry_run {
        println!(
            "dry run: no USB access. Each request is one bulk OUT on EP {:#04x}, then one bulk IN on EP {:#04x}, {} ms timeout each.",
            session::EP_OUT,
            session::EP_IN,
            session::TIMEOUT.as_millis()
        );
        println!(
            "Writes as in `init`: 07 02 addr 00 required, then STATUS polls for a PIC (at most {}). Any error stops the test; the lamp-off write is sent after the loop in every case once stage 2 has completed.",
            session::init::READY_POLLS
        );
        for model in session::Model::ALL {
            println!("\nIf PicM answers as {model}:");
            for (i, p) in lamp::plan(model, seconds).iter().enumerate() {
                match p {
                    Planned::Init(m) => println!(
                        "  {i:2}  the stage-2 init for {m} (see `repak-lab-cli init --dry-run`), including its probe"
                    ),
                    Planned::Write(r) => print_write(&i.to_string(), r),
                    Planned::OffCheck(r) => print_off_check(&i.to_string(), r),
                    Planned::Loop(n) => {
                        println!(
                            "  {i:2}  poll loop: {n} ticks, {} ms apart; each tick:",
                            lamp::POLL_INTERVAL_MS
                        );
                        for (when, r, text) in lamp::tick_plan(model) {
                            match r {
                                Some(r) => println!(
                                    "        {when:<20} {:<26} {} {text}",
                                    r.packet.to_string(),
                                    r.name
                                ),
                                None => println!("        {when:<20} {text}"),
                            }
                        }
                        println!(
                            "        stop (then lamp off) on: PicL flag 0x01, lamp status bit0/5/6, or a reading beyond TLB's warning/fault limits (lamp: setpoint -1.5/+1.5 warning, -2/+2 fault; mainboard 15/50 warning, 10/55 degC fault)"
                        );
                    }
                    Planned::Probe(m) => {
                        println!("  {i:2}  then the stage-1 probe:");
                        for (j, r) in session::plan(*m).into_iter().enumerate() {
                            print_request(&format!("{}", (b'a' + j as u8) as char), r);
                        }
                    }
                }
            }
        }
        println!(
            "\nNo WRITE/COMMAND uses {}; no bootloader address is ever addressed.",
            session::init::FORBIDDEN_CMDS
                .iter()
                .map(|c| format!("{c:#04x}"))
                .collect::<Vec<_>>()
                .join("/")
        );
        return Ok(());
    }

    let stop = stop_flag()?;
    println!("lamp test, {seconds} s; press Enter or Ctrl-C to stop early (the lamp off still runs)");
    let (link, mut ch) = usb::open_command_channel()?;
    let started = Instant::now();
    let deg = |v: u16| v as f64 / 16.0;
    let result = lamp::run(
        &mut ch,
        seconds,
        || stop.is_requested(),
        print_step,
        |t| {
            let r = &t.reading;
            println!(
                "== tick {:3} {:6.1} s  FX2 {:#04x}  irq {:02X?}  lamp status {:#04x}  setpoint {:.2}  light board {:.2}  mainboard {:.2} degC{}",
                t.n,
                started.elapsed().as_secs_f64(),
                t.fx2_status,
                t.interrupts,
                r.status,
                deg(r.setpoint),
                deg(r.lamp),
                deg(r.board),
                t.conditions
                    .iter()
                    .map(|c| format!(
                        "  {} {} ({:#x})",
                        if c.fault { "FAULT" } else { "WARNING" },
                        c.what,
                        c.tlb_bit
                    ))
                    .collect::<String>()
            );
        },
    );
    drop(ch);
    drop(link);
    let out = result?;
    println!(
        "lamp test complete: {}, {} ticks, lamp off; temperature-stable bit (status bit1) {}",
        out.model,
        out.ticks,
        if out.stable_seen { "seen" } else { "not seen" }
    );
    if let Some(why) = out.stopped {
        bail!("stopped early: {}", stop_text(&why));
    }
    Ok(())
}

/// A stop reason with the post-stop lamp status (thermal stops only).
fn stop_text(why: &str) -> String {
    match session::lamp::post_stop_note() {
        Some(n) => format!("{why}; {n}"),
        None => why.to_string(),
    }
}

fn print_tick(t: &session::lamp::Tick) {
    let r = &t.reading;
    let deg = |v: u16| v as f64 / 16.0;
    println!(
        "== tick {:3}  FX2 {:#04x}  irq {:02X?}  lamp status {:#04x}  setpoint {:.2}  light board {:.2}  mainboard {:.2} degC{}",
        t.n,
        t.fx2_status,
        t.interrupts,
        r.status,
        deg(r.setpoint),
        deg(r.lamp),
        deg(r.board),
        t.conditions
            .iter()
            .map(|c| format!(
                "  {} {} ({:#x})",
                if c.fault { "FAULT" } else { "WARNING" },
                c.what,
                c.tlb_bit
            ))
            .collect::<String>()
    );
    for c in &t.ungated {
        println!(
            "   (outside band while the PIC is settling/regulated, not a TLB condition: {} ({:#x}))",
            c.what, c.tlb_bit
        );
    }
}

fn dark_read(lines: usize, out: Option<&Path>, dry_run: bool) -> Result<()> {
    use session::capture::{self as cap, Planned};
    if dry_run {
        println!(
            "dry run: no USB access. Each request is one bulk OUT on EP {:#04x}, then one bulk IN on EP {:#04x}, {} ms timeout each.",
            session::EP_OUT,
            session::EP_IN,
            session::TIMEOUT.as_millis()
        );
        println!(
            "Writes as in `init`: 07 02 addr 00 required, then STATUS polls for a PIC (at most {}). The LEDs are never switched on. Once stage 2 has completed, the clean-up (EP6 cancel, acquire off, FIFO reset) runs in every case.",
            session::init::READY_POLLS
        );
        println!(
            "Image data: bulk IN on EP {:#04x} only, transfers of {} bytes, {} queued; line = {} px x {} channels x 16 bit = {} bytes.",
            cap::EP_DATA,
            cap::TRANSFER_BYTES,
            cap::QUEUE_DEPTH,
            cap::PIXELS,
            cap::CHANNELS,
            cap::LINE_BYTES
        );
        for model in session::Model::ALL {
            println!("\nIf PicM answers as {model}:");
            for (i, p) in cap::plan(model, lines).iter().enumerate() {
                match p {
                    Planned::Init(m) => println!(
                        "  {i:2}  the stage-2 init for {m} (see `repak-lab-cli init --dry-run`), including its probe"
                    ),
                    Planned::Write(r) => print_write(&i.to_string(), r),
                    Planned::StartData => println!(
                        "  {i:2}  {:<26} queue {} bulk IN transfers of {:#x} bytes (TLB: the ring ReadFile, bCalibrateStartDataFlow 1001fe10)",
                        format!("EP {:#04x} IN", cap::EP_DATA),
                        cap::QUEUE_DEPTH,
                        cap::TRANSFER_BYTES
                    ),
                    Planned::Read(n) => {
                        println!(
                            "  {i:2}  read loop: drop the first {} transfers ({} bytes), then keep data until {} lines + 1 spare ({} bytes) have arrived; at most {} transfers, each re-queued on completion; wait {} ms per transfer, give up after {} timeouts",
                            cap::DISCARD,
                            cap::DISCARD * cap::TRANSFER_BYTES,
                            n,
                            (n + 1) * cap::LINE_BYTES,
                            cap::max_transfers(*n),
                            cap::DATA_TIMEOUT.as_millis(),
                            cap::MAX_TIMEOUTS
                        );
                        println!(
                            "        a poll tick every {} transfers and after every timeout; stop on PicL flag 0x01 or a TLB fault condition (warnings are only shown). Each tick:",
                            cap::POLL_EVERY
                        );
                        for (when, r, text) in session::lamp::tick_plan(model) {
                            match r {
                                Some(r) => println!(
                                    "        {when:<20} {:<26} {} {text}",
                                    r.packet.to_string(),
                                    r.name
                                ),
                                None => println!("        {when:<20} {text}"),
                            }
                        }
                    }
                    Planned::StopData => println!(
                        "  {i:2}  {:<26} cancel every queued transfer and wait for them (TLB: CancelIo, bCalibrateEndDataFlow 1001d8e0)",
                        format!("EP {:#04x} IN", cap::EP_DATA)
                    ),
                    Planned::Tick => println!("  {i:2}  one poll tick, as in the read loop"),
                    Planned::Probe(m) => {
                        println!("  {i:2}  then the stage-1 probe:");
                        for (j, r) in session::plan(*m).into_iter().enumerate() {
                            print_request(&format!("{}", (b'a' + j as u8) as char), r);
                        }
                    }
                }
            }
        }
        println!(
            "\nLines are cut as TLB's bGetScanLines does: skip to the first sample with LSB 1, take {} samples (R,G,B per pixel), repeat. No WRITE/COMMAND uses {}; no bootloader address is ever addressed.",
            cap::PIXELS * cap::CHANNELS,
            session::init::FORBIDDEN_CMDS
                .iter()
                .map(|c| format!("{c:#04x}"))
                .collect::<Vec<_>>()
                .join("/")
        );
        return Ok(());
    }

    // The output file is created before any USB access and never overwritten.
    let mut file = match out {
        Some(p) => Some(
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(p)
                .with_context(|| {
                    format!(
                        "creating {} (existing files are never overwritten)",
                        p.display()
                    )
                })?,
        ),
        None => None,
    };
    println!("dark read, {lines} lines, LEDs off, no motion");
    let (link, mut ch) = usb::open_command_channel()?;
    let mut data = link.data()?;
    let result = cap::run(&mut ch, &mut data, lines, print_step, print_tick);
    drop(data);
    drop(ch);
    drop(link);
    let o = result?;
    println!(
        "transfers {} ({} short), timeouts {}, discarded {} bytes, kept {} bytes, lines cut {}",
        o.transfers,
        o.short_transfers,
        o.timeouts,
        o.discarded_bytes,
        o.raw.len(),
        o.lines.len()
    );
    for (i, l) in o.lines.iter().enumerate() {
        let s = &l.stats;
        println!(
            "line {i:4} @{:8} skip {:5}  R {:5}/{:8.1}/{:5}  G {:5}/{:8.1}/{:5}  B {:5}/{:8.1}/{:5}  inner LSB {}",
            l.start,
            l.skipped,
            s[0].min,
            s[0].mean,
            s[0].max,
            s[1].min,
            s[1].mean,
            s[1].max,
            s[2].min,
            s[2].mean,
            s[2].max,
            l.inner_lsb
        );
    }
    if let Some(f) = file.as_mut() {
        use std::io::Write;
        f.write_all(&o.raw).context("writing the raw stream")?;
        println!("raw stream: {} bytes written", o.raw.len());
    }
    if let Some(why) = o.stopped {
        bail!("stopped early: {}", stop_text(&why));
    }
    if o.lines.len() < lines {
        bail!(
            "only {} of {lines} lines found (no start-of-line bit, TLB: EC_DRV_CannotFindStartOfScanLine)",
            o.lines.len()
        );
    }
    Ok(())
}

fn dark_cal(out: Option<&Path>, dry_run: bool) -> Result<()> {
    use session::capture as cap;
    use session::darkcal::{self as dc, Planned, Progress};
    let read_text = |lines: usize| {
        format!(
            "ResetFifos (FX2 0x84, PicL 0x8A, as above; TLB: bGetScanLines → bCalibrateFlush 1001d0d0), drop {} transfers, keep {} lines + 1 spare = {} bytes (at most {} transfers, {} timeouts of {} ms; a poll tick every {} transfers and after each timeout, stop on a fault)",
            cap::DISCARD,
            lines,
            (lines + 1) * dc::CAL_LINE_BYTES,
            cap::DISCARD + ((lines + 1) * dc::CAL_LINE_BYTES).div_ceil(cap::TRANSFER_BYTES),
            cap::MAX_TIMEOUTS,
            cap::DATA_TIMEOUT.as_millis(),
            cap::POLL_EVERY
        )
    };
    if dry_run {
        println!(
            "dry run: no USB access. Each request is one bulk OUT on EP {:#04x}, then one bulk IN on EP {:#04x}, {} ms timeout each.",
            session::EP_OUT,
            session::EP_IN,
            session::TIMEOUT.as_millis()
        );
        println!(
            "Writes as in `init`: 07 02 addr 00 required, then STATUS polls for a PIC (at most {}). The LEDs are never switched on. Once stage 2 has completed, the clean-up (EP6 cancel, acquire off, FPGA reg 4 = 0x3E, FIFO reset) runs in every case.",
            session::init::READY_POLLS
        );
        println!(
            "Image data: bulk IN on EP {:#04x} only, transfers of {} bytes, {} queued; calibration line = {} px (FPGA reg 4 = {}, reg 5 = {}) x {} channels x 16 bit = {} bytes.",
            cap::EP_DATA,
            cap::TRANSFER_BYTES,
            cap::QUEUE_DEPTH,
            dc::CAL_PIXELS,
            dc::CAL_FIRST_PIXEL,
            dc::CAL_LAST_PIXEL,
            cap::CHANNELS,
            dc::CAL_LINE_BYTES
        );
        println!("{BASE8_NOTE}");
        for model in session::Model::ALL {
            println!("\nIf PicM answers as {model}:");
            for (i, p) in dc::plan(model).iter().enumerate() {
                match p {
                    Planned::Init(m) => println!(
                        "  {i:2}  the stage-2 init for {m} (see `repak-lab-cli init --dry-run`), including its probe"
                    ),
                    Planned::Write(r) => print_write(&i.to_string(), r),
                    Planned::StartData => println!(
                        "  {i:2}  {:<26} queue {} bulk IN transfers of {:#x} bytes (TLB: the ring ReadFile, bCalibrateStartDataFlow 1001fe10)",
                        format!("EP {:#04x} IN", cap::EP_DATA),
                        cap::QUEUE_DEPTH,
                        cap::TRANSFER_BYTES
                    ),
                    Planned::Search => {
                        println!(
                            "  {i:2}  offset search (bCalibrateFindDarkOffset 1001e1c0), at most {} passes, offsets R/G/B start at {:+}; each pass:",
                            dc::MAX_PASSES,
                            dc::OFFSET_START
                        );
                        println!(
                            "      a) AFE offset writes, only channels whose (clamped) value changed; first pass all three:"
                        );
                        for c in 0..cap::CHANNELS {
                            print_write("", &dc::offset_request(model, c, dc::OFFSET_START));
                        }
                        println!(
                            "         later values: any v in -{0}..=+{0}, sign-magnitude (bit 8 = negative), e.g. -8 = {1}",
                            dc::OFFSET_LIMIT,
                            dc::offset_request(model, 0, -8).packet
                        );
                        println!("      b) {}", read_text(dc::OFFSET_LINES));
                        println!(
                            "      c) mean per channel of pixels 0..{} over the {} lines (truncated); accept {}..={}; otherwise offset += trunc((mean - 300) x 2 x {})",
                            dc::BLACK_PIXELS,
                            dc::OFFSET_LINES,
                            dc::TARGET - dc::TOLERANCE,
                            dc::TARGET + dc::TOLERANCE,
                            dc::STEP_FACTOR
                        );
                        println!(
                            "      ends when all three are accepted or after {} passes. Each poll tick:",
                            dc::MAX_PASSES
                        );
                        for (when, r, text) in session::lamp::tick_plan(model) {
                            match r {
                                Some(r) => println!(
                                    "        {when:<20} {:<26} {} {text}",
                                    r.packet.to_string(),
                                    r.name
                                ),
                                None => println!("        {when:<20} {text}"),
                            }
                        }
                    }
                    Planned::FixedPattern(n) => println!(
                        "  {i:2}  fixed-pattern pass {n} (bCalibrateFixedPatternDark 1001e4a0): {}; {}",
                        read_text(dc::FP_LINES),
                        if *n == 1 {
                            format!(
                                "per-pixel average (truncated) of pixels {}..{} = the dark tables",
                                dc::IMAGE_FIRST,
                                dc::CAL_PIXELS
                            )
                        } else {
                            "128-line sums averaged over the black pixels and over the scan pixels"
                                .into()
                        }
                    ),
                    Planned::StopData => println!(
                        "  {i:2}  {:<26} cancel every queued transfer and wait for them (TLB: CancelIo, bCalibrateEndDataFlow 1001d8e0)",
                        format!("EP {:#04x} IN", cap::EP_DATA)
                    ),
                    Planned::Tick => println!("  {i:2}  one poll tick, as in the reads"),
                    Planned::Probe(m) => {
                        println!("  {i:2}  then the stage-1 probe:");
                        for (j, r) in session::plan(*m).into_iter().enumerate() {
                            print_request(&format!("{}", (b'a' + j as u8) as char), r);
                        }
                    }
                }
            }
        }
        println!(
            "\nThe only packets built at run time are the AFE offset writes above (PicM 0x84, regs 5-7, values within +-{}). No WRITE/COMMAND uses {}; no bootloader address is ever addressed.",
            dc::OFFSET_LIMIT,
            session::init::FORBIDDEN_CMDS
                .iter()
                .map(|c| format!("{c:#04x}"))
                .collect::<Vec<_>>()
                .join("/")
        );
        return Ok(());
    }

    // Output files are created before any USB access and never overwritten.
    const NAMES: [&str; 5] = [
        "offsets.txt",
        "dark_r.u16",
        "dark_g.u16",
        "dark_b.u16",
        "summary.txt",
    ];
    let mut files = match out {
        Some(dir) => {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
            let mut v = Vec::new();
            for n in NAMES {
                let p = dir.join(n);
                v.push(
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&p)
                        .with_context(|| {
                            format!(
                                "creating {} (existing files are never overwritten)",
                                p.display()
                            )
                        })?,
                );
            }
            Some(v)
        }
        None => None,
    };
    println!("dark calibration, LEDs off, no motion");
    let (link, mut ch) = usb::open_command_channel()?;
    let entry = base8_entry(&link)?;
    let mut data = link.data()?;
    let progress = |p: Progress| match p {
        Progress::Pass(p) => println!("{}", pass_line(p)),
        Progress::FixedPattern { n, lines } => {
            println!("fixed-pattern pass {n}: {lines} lines read")
        }
    };
    let result = dc::run(&mut ch, &mut data, entry, print_step, print_tick, progress);
    drop(data);
    drop(ch);
    drop(link);
    let o = result?;

    let mut summary = String::new();
    let mut line = |s: String| {
        println!("{s}");
        summary.push_str(&s);
        summary.push('\n');
    };
    line(format!("model {}", o.model));
    line(format!(
        "transfers {} ({} short), timeouts {}",
        o.transfers, o.short_transfers, o.timeouts
    ));
    for p in &o.search.passes {
        line(pass_line(p));
    }
    line(format!(
        "offset search: {} after {} passes; TLB's stored offsets R/G/B = {:?}; last written to the AFE = {:?}",
        if o.search.converged() {
            "converged"
        } else {
            "NOT converged"
        },
        o.search.passes.len(),
        o.search.offsets,
        o.written
    ));
    for (c, t) in o.dark.iter().enumerate() {
        if t.is_empty() {
            line(format!("dark table {}: not measured", ["R", "G", "B"][c]));
            continue;
        }
        let sum: u64 = t.iter().map(|v| *v as u64).sum();
        line(format!(
            "dark table {}: {} px, min {}, mean {:.1}, max {}",
            ["R", "G", "B"][c],
            t.len(),
            t.iter().min().unwrap(),
            sum as f64 / t.len() as f64,
            t.iter().max().unwrap()
        ));
    }
    if let (Some(b), Some(i)) = (o.black_sum_mean, o.image_sum_mean) {
        line(format!(
            "second pass (128-line sums per pixel, averaged, as TLB): black px R/G/B {b:?} (/128: {:?}), scan px {i:?} (/128: {:?})",
            b.map(|v| v / dc::FP_LINES as u32),
            i.map(|v| v / dc::FP_LINES as u32)
        ));
    }
    if let Some(why) = &o.stopped {
        line(format!("stopped early: {}", stop_text(why)));
    }
    if let Some(f) = files.as_mut() {
        use std::io::Write;
        let offsets = format!(
            "{} {} {}\n",
            o.search.offsets[0], o.search.offsets[1], o.search.offsets[2]
        );
        f[0].write_all(offsets.as_bytes())
            .context("writing offsets.txt")?;
        for c in 0..cap::CHANNELS {
            let b = repak_lab::bytes::u16s_to_le(&o.dark[c]);
            f[1 + c]
                .write_all(&b)
                .with_context(|| format!("writing {}", NAMES[1 + c]))?;
        }
        f[4].write_all(summary.as_bytes())
            .context("writing summary.txt")?;
        println!("written: {}", NAMES.join(", "));
    }
    if let Some(why) = o.stopped {
        bail!("stopped early: {}", stop_text(&why));
    }
    if !o.search.converged() {
        bail!(
            "the offset search did not converge in {} passes",
            dc::MAX_PASSES
        );
    }
    Ok(())
}

fn led_cal(out: Option<&Path>, dry_run: bool) -> Result<()> {
    use session::capture as cap;
    use session::darkcal as dc;
    use session::ledcal::{self as lc, Planned};
    const RGB: [&str; 3] = ["R", "G", "B"];
    let read_text = |lines: usize| {
        format!(
            "ResetFifos (FX2 0x84, PicL 0x8A), drop {} transfers, keep {} lines + 1 = {} bytes (at most {} transfers; a poll tick every {} transfers, stop on a fault)",
            cap::DISCARD,
            lines,
            (lines + 1) * dc::CAL_LINE_BYTES,
            cap::DISCARD + ((lines + 1) * dc::CAL_LINE_BYTES).div_ceil(cap::TRANSFER_BYTES),
            cap::POLL_EVERY
        )
    };
    if dry_run {
        println!(
            "dry run: no USB access. Each request is one bulk OUT on EP {:#04x}, then one bulk IN on EP {:#04x}, {} ms timeout each.",
            session::EP_OUT,
            session::EP_IN,
            session::TIMEOUT.as_millis()
        );
        println!(
            "Writes as in `init`: 07 02 addr 00 required, then STATUS polls for a PIC (at most {}). Once stage 2 has completed, the LEDs are switched off (0x80 = 0) first thing after the calibration on every path (error, fault tick, stop request), then the stage-5 clean-up runs.",
            session::init::READY_POLLS
        );
        println!(
            "Calibration lines: {} px x 3 channels x 16 bit = {} bytes; measured: scan pixels {}..{} (brightest 32-line average per channel).",
            dc::CAL_PIXELS,
            dc::CAL_LINE_BYTES,
            dc::IMAGE_FIRST,
            dc::CAL_PIXELS
        );
        println!("{BASE8_NOTE}");
        let caps = lc::caps();
        for model in session::Model::ALL {
            let m = match model {
                session::Model::Plus => 0,
                session::Model::F135 => 1,
            };
            let max = lc::max_currents(model);
            println!("\nIf PicM answers as {model}:");
            for (i, p) in lc::plan(model).iter().enumerate() {
                match p {
                    Planned::Init(m) => println!(
                        "  {i:2}  the stage-2 init for {m} (see `repak-lab-cli init --dry-run`), including its probe"
                    ),
                    Planned::Guide => {
                        println!("  {i:2}  after the init, before the set-up and any LED:");
                        print_guide_plan("      ", session::PIC_READS[m][3].packet.addr());
                    }
                    Planned::Ready => println!(
                        "  {i:2}  lamp-ready wait (bLampTemperatureStable 1002cf10): a poll tick every {} ms until lamp status bit1 or PicL flag 0x02 has been seen and one more tick followed; at most {} ticks (300 s, then EC_LampWarmUpFailure); a fault stops",
                        lc::READY_INTERVAL_MS,
                        lc::READY_TICKS
                    ),
                    Planned::Dark(d) => match d {
                        dc::Planned::Write(r) => print_write(&i.to_string(), r),
                        dc::Planned::StartData => println!(
                            "  {i:2}  {:<26} queue {} bulk IN transfers of {:#x} bytes (bCalibrateStartDataFlow 1001fe10)",
                            format!("EP {:#04x} IN", cap::EP_DATA),
                            cap::QUEUE_DEPTH,
                            cap::TRANSFER_BYTES
                        ),
                        dc::Planned::Search => println!(
                            "  {i:2}  dark-offset search exactly as `dark-cal --dry-run` (AFE offsets PicM 0x84 regs 5-7 from {:+}, at most {} passes of {} lines, accept 268..=332)",
                            dc::OFFSET_START,
                            dc::MAX_PASSES,
                            dc::OFFSET_LINES
                        ),
                        dc::Planned::FixedPattern(n) => println!(
                            "  {i:2}  fixed-pattern dark pass {n} as `dark-cal --dry-run`: {}",
                            read_text(dc::FP_LINES)
                        ),
                        _ => println!("  {i:2}  (stage-5 step)"),
                    },
                    Planned::CurrentSearch => {
                        println!(
                            "  {i:2}  LED current search (bCalibrateFindLedCurrent 1001e7b0): currents R/G/B 1, open-gate duties = caps 10^-D (D = {:?}) = {:.4?}; lamp on:",
                            lc::DENSITY,
                            caps
                        );
                        print_write("", &session::lamp::LAMP_ON[m][0]);
                        print_write("", &lc::currents_request(model, [1, 1, 1]));
                        print_write(
                            "",
                            &lc::timings_request(model, caps.map(|d| lc::on_time(model, d))),
                        );
                        println!(
                            "      then up to {} passes (TLB: no bound; at most max current + 1 needed): {}; per channel the brightest scan pixel; > {:#x} (R, G) / {:#x} (B) = saturated, stop; else current + 1 up to {:?} (R/G/B), at the limit stop; then 0x81 (only if a current changed) and 0x82 again",
                            lc::MAX_CURRENT_PASSES,
                            read_text(dc::OFFSET_LINES),
                            lc::SATURATION[0],
                            lc::SATURATION[2],
                            max
                        );
                        println!(
                            "      when all three stopped: duty = cap x (c - 1)/c (cap/2 below current 3), 0x82 sent. Highest currents possible: {}; on-times always <= {} (period {})",
                            lc::currents_request(model, max).packet,
                            lc::max_on_time(model),
                            lc::cal_period(model)
                        );
                        println!(
                            "      each lamp change waits for the LEDs: WaitForLamp 5 s scaled by the rise in current/max and duty (first lamp-on R: ~0.9 s)"
                        );
                    }
                    Planned::DutyRounds => {
                        println!(
                            "  {i:2}  duty-cycle rounds (bCalibrateFindLedDutyCycle 1001ec90 + bCalibrateLEDs bumps), at most {} rounds of at most {} passes: measure as above; a channel is done when its brightest pixel is in {:#x}..={:#x}, its duty > 1, or its on-time repeats one of the last two; else duty x {} / brightest (x 2 if 0); duty above its cap = done and short of light",
                            lc::MAX_ROUNDS,
                            lc::DUTY_PASSES,
                            lc::ACCEPT.start(),
                            lc::ACCEPT.end(),
                            lc::TARGET
                        );
                        println!(
                            "      all done and none short: once more after {} ms, then the round ends converged; else per short channel: current + 1 (gain back to {}) or, at the current limit, gain + 1 (error 0xDA above {:#x}); gains written, e.g.:",
                            lc::CONFIRM_WAIT_MS,
                            lc::GAIN_START,
                            lc::GAIN_FAIL_ABOVE
                        );
                        print_write("", &lc::gain_request(model, 0, lc::GAIN_START + 1));
                        println!(
                            "      LED packets in every pass: 0x82 (on-times = min(ceil({:.4} x duty), {})), 0x81 when a current changed; nothing else",
                            lc::exact_period(model),
                            lc::max_on_time(model)
                        );
                    }
                    Planned::Bright => println!(
                        "  {i:2}  bright fixed-pattern pass (bCalibrateFixedPatternBright 1001f550): {}; per scan pixel gain = (125 << 32) / (bright sum - dark sum - bright black + dark black), <= {:#x}",
                        read_text(dc::FP_LINES),
                        lc::BRIGHT_LIMIT
                    ),
                    Planned::Write(r) => print_write(&i.to_string(), r),
                    Planned::OffCheck(r) => print_off_check(&i.to_string(), r),
                    Planned::StopData => println!(
                        "  {i:2}  {:<26} cancel every queued transfer and wait for them (bCalibrateEndDataFlow 1001d8e0)",
                        format!("EP {:#04x} IN", cap::EP_DATA)
                    ),
                    Planned::Tick => println!("  {i:2}  one poll tick"),
                    Planned::Probe(m) => {
                        println!("  {i:2}  then the stage-1 probe:");
                        for (j, r) in session::plan(*m).into_iter().enumerate() {
                            print_request(&format!("{}", (b'a' + j as u8) as char), r);
                        }
                    }
                }
            }
        }
        println!(
            "\nRun-time packets: AFE offsets (as dark-cal), AFE gains (regs 2-4, <= 63), PicL 0x81 currents (R/G/B <= the model's limits, IR and byte 3 zero) and 0x82 on-times (<= {}, IR and word 3 zero, period {}), each checked before sending. No WRITE/COMMAND uses {}; no bootloader address is ever addressed.",
            lc::max_on_time(session::Model::Plus),
            lc::cal_period(session::Model::Plus),
            session::init::FORBIDDEN_CMDS
                .iter()
                .map(|c| format!("{c:#04x}"))
                .collect::<Vec<_>>()
                .join("/")
        );
        return Ok(());
    }

    // Output files are created before any USB access and never overwritten.
    const NAMES: [&str; 8] = [
        "light.txt",
        "bright_r.u32",
        "bright_g.u32",
        "bright_b.u32",
        "dark_r.u16",
        "dark_g.u16",
        "dark_b.u16",
        "summary.txt",
    ];
    let mut files = match out {
        Some(dir) => {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
            let mut v = Vec::new();
            for n in NAMES {
                let p = dir.join(n);
                v.push(
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&p)
                        .with_context(|| {
                            format!(
                                "creating {} (existing files are never overwritten)",
                                p.display()
                            )
                        })?,
                );
            }
            Some(v)
        }
        None => None,
    };
    let stop = stop_flag()?;
    println!(
        "LED calibration, no motion, nothing in the film path; press Enter or Ctrl-C to stop early (the LED off still runs)"
    );
    let mut c = job::open_loaded()?;
    let unit = job::read_unit(&mut c, &mut print_eeprom_event)?;
    print_base8_entry(&unit)?;
    let per = |v: [u32; 3]| format!("{}/{}/{}", v[0], v[1], v[2]);
    let progress = |p: Phase| match p {
        Phase::Guide(g) => {
            for l in g.lines() {
                println!("{l}");
            }
        }
        Phase::LampReady { ticks: n } => println!("lamp temperature ready after {n} ticks"),
        Phase::DarkOffset(p) => println!("{}", pass_line(&p)),
        Phase::FixedPattern { n, lines } => {
            println!("fixed-pattern dark pass {n}: {lines} lines read")
        }
        Phase::Current(p) => println!(
            "current pass {:2}: currents R/G/B {}  on-times {:?}  brightest {}  states {:?}",
            p.n,
            per(p.currents),
            p.on_times,
            per(p.maxima),
            p.states
        ),
        Phase::Duty(p) => println!(
            "duty round {} pass {:2}: currents {}  gains {}  duties {:.4?}  on-times {:?}  brightest {}  done {:?}  next {:.4?}",
            p.round,
            p.n,
            per(p.currents),
            per(p.gains),
            p.duties,
            p.on_times,
            per(p.maxima),
            p.done,
            p.next
        ),
        Phase::Bump {
            flags,
            currents,
            gains,
        } => println!(
            "round ended short of light on {}: currents now {}, gains {}",
            (0..3)
                .filter(|c| flags & (1 << c) != 0)
                .map(|c| RGB[c])
                .collect::<Vec<_>>()
                .join(","),
            per(currents),
            per(gains)
        ),
        Phase::Bright => println!("bright fixed-pattern pass: 128 lines read"),
    };
    let result = job::calibrate(
        &mut c,
        session::mode::Resolution::Base8,
        &stop,
        &mut |e| match e {
            Event::Step(s) => print_step(&s),
            Event::Tick(t) => print_tick(&t),
            Event::Phase(p) => progress(p),
            _ => {}
        },
    );
    drop(c);
    let o = result?;

    let mut summary = String::new();
    let mut line = |s: String| {
        println!("{s}");
        summary.push_str(&s);
        summary.push('\n');
    };
    line(format!("model {}", o.model()));
    if let Some(g) = &o.guide {
        for l in g.lines() {
            line(l);
        }
    }
    line(format!(
        "transfers {} ({} short), timeouts {}; lamp ready after {} ticks",
        o.dark.transfers, o.dark.short_transfers, o.dark.timeouts, o.ready_ticks
    ));
    for p in &o.dark.search.passes {
        line(pass_line(p));
    }
    line(format!(
        "dark offsets R/G/B {:?} ({})",
        o.dark.search.offsets,
        if o.dark.search.converged() {
            "converged"
        } else {
            "NOT converged"
        }
    ));
    for p in &o.current_passes {
        line(format!(
            "current pass {:2}: currents {} on-times {:?} brightest {} states {:?}",
            p.n,
            per(p.currents),
            p.on_times,
            per(p.maxima),
            p.states
        ));
    }
    for p in &o.duty_passes {
        line(format!(
            "duty round {} pass {:2}: currents {} gains {} duties {:.4?} on-times {:?} brightest {} done {:?}",
            p.round,
            p.n,
            per(p.currents),
            per(p.gains),
            p.duties,
            p.on_times,
            per(p.maxima),
            p.done
        ));
    }
    line(format!(
        "LED calibration: {}; Current_R/G/B {}, Gain_R/G/B {}, DutyCycleOpenGate_R/G/B {:.5?}, DutyCycle_R/G/B {}{}",
        if o.converged {
            "converged"
        } else {
            "NOT converged"
        },
        per(o.currents),
        per(o.gains),
        o.open_gate,
        o.film
            .map(|f| format!("{f:.5?}"))
            .unwrap_or_else(|| "not set".into()),
        if o.high_gain { " (a gain >= 0x33)" } else { "" }
    ));
    for (c, t) in o.bright.iter().enumerate() {
        if t.is_empty() {
            line(format!("bright table {}: not measured", RGB[c]));
            continue;
        }
        let sum: u64 = t.iter().map(|v| *v as u64).sum();
        line(format!(
            "bright table {}: {} px, 16.16 gain min {:.4}, mean {:.4}, max {:.4}; black leak {}",
            RGB[c],
            t.len(),
            *t.iter().min().unwrap() as f64 / 65536.0,
            sum as f64 / t.len() as f64 / 65536.0,
            *t.iter().max().unwrap() as f64 / 65536.0,
            o.leak[c]
        ));
    }
    if let Some(why) = &o.failed {
        line(format!("failed: {why}"));
    }
    if let Some(why) = &o.dark.stopped {
        line(format!("stopped early: {}", stop_text(why)));
    }
    if let Some(f) = files.as_mut() {
        use std::io::Write;
        let light = format!(
            "Offset_R/G/B {:?}\nGain_R/G/B {}\nCurrent_R/G/B {}\nDutyCycleOpenGate_R/G/B {:?}\nDutyCycle_R/G/B {:?}\n",
            o.dark.search.offsets,
            per(o.gains),
            per(o.currents),
            o.open_gate,
            o.film
        );
        f[0].write_all(light.as_bytes())
            .context("writing light.txt")?;
        for c in 0..3 {
            let b = repak_lab::bytes::u32s_to_le(&o.bright[c]);
            f[1 + c]
                .write_all(&b)
                .with_context(|| format!("writing {}", NAMES[1 + c]))?;
            let d = repak_lab::bytes::u16s_to_le(&o.dark.dark[c]);
            f[4 + c]
                .write_all(&d)
                .with_context(|| format!("writing {}", NAMES[4 + c]))?;
        }
        f[7].write_all(summary.as_bytes())
            .context("writing summary.txt")?;
        println!("written: {}", NAMES.join(", "));
    }
    if let Some(why) = o.dark.stopped {
        bail!("stopped early: {}", stop_text(&why));
    }
    if let Some(why) = o.failed {
        bail!("LED calibration failed: {why}");
    }
    if !o.converged {
        bail!("the LED calibration did not converge");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn scan(
    out: &Path,
    res: &str,
    film: &str,
    ir: bool,
    max_seconds: u64,
    dx_raw: bool,
    strips: Option<session::scan::Strips>,
    kodak: bool,
    kodak_install: Option<&Path>,
    dry_run: bool,
    simulated: Option<(PathBuf, PathBuf)>,
) -> Result<()> {
    use session::mode::{FilmType, Mode, Resolution};
    use session::scan::{self as sc, Planned};
    // Unsupported modes are refused before anything else (no file, no USB): IR only at Base 4
    // and Base 4 only with IR and colour negative (run 6, the only capture of either).
    let mode = Mode {
        res: Resolution::parse(res).context("--res")?,
        film: FilmType::parse(film).context("--film")?,
    };
    // IR at every resolution (2026-12-09), colour negative only; Base 4 only with IR.
    mode.supported_ir(ir).map_err(anyhow::Error::msg)?;
    // The EEPROM words the motor speed uses: MotorSpeed / MotorAdjust, or with IR
    // MotorSpeed_Ir / MotorAdjust_Ir.
    let speed_words = |unit: &sc::Unit| {
        let k = mode.res.code();
        if mode.res.with_ir(ir) {
            (unit.bases[k][2], unit.adjusts_ir[k], "MotorSpeed_Ir", "MotorAdjust_Ir")
        } else {
            (unit.bases[k][1], unit.adjusts[k], "MotorSpeed", "MotorAdjust")
        }
    };
    let positive_note = job::POSITIVE_NOTE;
    let max_seconds = max_seconds.clamp(1, sc::MAX_SECONDS);
    if dry_run {
        // Example values: this unit's EEPROM backup (Offsets 41 / 82 / 81, MotorSpeed 25207 /
        // 11203 / 5780, MotorAdjust 1000 / 1000 / 1014) and open-gate duties reconstructed from
        // run 5's film on-times (colour negative, Base 16). At run time all come from the
        // scanner and the corrections.
        let unit = sc::EXAMPLE_UNIT;
        let entry = unit.entry_at_ir(mode.res, ir).map_err(anyhow::Error::msg)?;
        let model = session::Model::Plus;
        let p16 =unit.entry().map_err(anyhow::Error::msg)?.exact_period(model);
        let neg = FilmType::Negative.density();
        let open_gate: [f64; 3] =
            std::array::from_fn(|c| ([971.0, 953.0, 859.0][c] - 0.5) / p16 / 10f64.powf(neg[c]));
        let film_d = sc::film_duties(open_gate, mode.film);
        let p = entry.exact_period(model);
        println!(
            "dry run: no USB access. Each request is one bulk OUT on EP {:#04x}, then one bulk IN on EP {:#04x}, {} ms timeout each; writes as in `init`.",
            session::EP_OUT,
            session::EP_IN,
            session::TIMEOUT.as_millis()
        );
        let k = mode.res.code();
        println!(
            "Mode: {} ({} px per line), film {} ({} light config).",
            mode.res.name(),
            entry.p,
            mode.film.name(),
            mode.film.light_config()
        );
        println!(
            "Before the init: the calibration EEPROM is read exactly as `eeprom-backup` does (vendor A4 select + A9 IN, read-only); section A +{:#04x} {} Offset / MotorSpeed, section B +{:#04x} MotorAdjust.",
            0x14 + 6 * k,
            mode.res.name(),
            0x08 + 8 * k
        );
        println!("Entry ({}, example unit):", mode.res.name());
        println!(
            "  calibration window: reg 6 integration {:#06x}{}, reg 4 = {}, reg 5 = H + O = {} ({:#06x}){}; calibration line {} px ({} before the scan pixels, black pixels {})",
            entry.integration(model),
            if entry.integration(model) == session::lamp::INTEGRATION { " (the set-up's, not re-sent)" } else { "" },
            entry.cal_first(),
            entry.cal_last_pixel(),
            entry.cal_last_pixel(),
            if entry.four_line { ", PicL 0x89 = 1 (four-line mode)" } else { "" },
            entry.pixels(),
            entry.image_first(),
            entry.black_pixels()
        );
        let (sw, aw, sn, an) = speed_words(&unit);
        println!(
            "  scan window reg 4 = O = {} ({:#04x}); 0x82 period {} (exact {:.4}); motor speed {sn} {} x {an} {} / 1000 = {} ({:#06x}); scan line {} samples{}; stagger G +{} / B +{}; frame length {} / pitch {} lines; at most {} lines",
            entry.offset,
            entry.offset,
            entry.period(model),
            p,
            sw,
            aw,
            unit.speed_at_ir(mode.res, ir),
            unit.speed_at_ir(mode.res, ir),
            entry.p as usize * entry.planes(),
            if entry.ir {
                format!(
                    " (R, G, B interleaved, then the IR plane: strip.raw gets the first {} samples, {} the last {}, each as received)",
                    entry.p as usize * 3,
                    job::IR_FILE,
                    entry.p
                )
            } else {
                String::new()
            },
            entry.stagger(),
            2 * entry.stagger(),
            mode.res.format().length,
            mode.res.format().pitch,
            mode.res.max_lines()
        );
        let (white, filmt) = mode.film.thresholds();
        println!(
            "Film ({}): D R/G/B {:?}, duty caps {:.4?}; example open-gate duties {:.4?} -> film duties {:.4?} -> scan on-times {:?}{}; DetectWhite_G {white} / DetectFilm_G {filmt}; framing statistic {:?}.",
            mode.film.arg(),
            mode.film.density(),
            session::ledcal::caps_for(mode.film.density()),
            open_gate,
            film_d,
            sc::scan_on_times(model, &entry, film_d),
            if mode.film.open_gate_at_scan() {
                format!(
                    ", then a second 0x82 with the open-gate on-times {:?}",
                    sc::scan_on_times(model, &entry, open_gate)
                )
            } else {
                String::new()
            },
            mode.film.framing()
        );
        if mode.film == FilmType::Positive {
            println!("Note: {positive_note}.");
        }
        println!(
            "Limits: --max-seconds {max_seconds} (data flow, also bounds the wait for film), at most {} lines, Enter or Ctrl-C -> clean stop; {} EP6 transfers of {:#x} bytes queued during the scan.",
            mode.res.max_lines(),
            sc::QUEUE_DEPTH,
            session::capture::TRANSFER_BYTES
        );
        println!("\nF-135 Plus only (another model: nothing sent after the init):");
        let plan = sc::plan_ir(&unit, mode, ir, open_gate).map_err(anyhow::Error::msg)?;
        for (i, p) in plan.iter().enumerate() {
            match p {
                Planned::Init(m) => println!(
                    "  {i:2}  the stage-2 init for {m} (see `repak-lab-cli init --dry-run`), including its probe"
                ),
                Planned::Guide => {
                    println!("  {i:2}  the guide-threshold step (as `led-cal`):");
                    print_guide_plan("      ", session::PIC_READS[0][3].packet.addr());
                }
                Planned::Ready => println!(
                    "  {i:2}  lamp-ready wait as `led-cal` (poll ticks every {} ms, at most {} ticks)",
                    session::ledcal::READY_INTERVAL_MS,
                    session::ledcal::READY_TICKS
                ),
                Planned::Write(r) => print_write(&i.to_string(), r),
                Planned::StartData(n) => println!(
                    "  {i:2}  {:<26} queue {n} bulk IN transfers of {:#x} bytes",
                    format!("EP {:#04x} IN", session::capture::EP_DATA),
                    session::capture::TRANSFER_BYTES
                ),
                Planned::Note(s) => println!("  {i:2}  {s}"),
                Planned::ForcedPass(m) => {
                    let mi = if *m == session::Model::Plus { 0 } else { 1 };
                    let r = &session::PIC_READS[mi];
                    println!(
                        "  {i:2}  forced poll pass (bBeforeScan -> bResetAllPicErrors), reads in the captured order; a pending interrupt is acknowledged with exactly the flags read:"
                    );
                    for (k, q) in [
                        &r[3],
                        &session::lamp::DX_READ[mi],
                        &r[4],
                        &r[5],
                        &r[6],
                        &session::FX2_STATUS,
                        &r[2],
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        print_request(&format!("{}", (b'a' + k as u8) as char), q);
                    }
                }
                Planned::StopData => println!(
                    "  {i:2}  {:<26} cancel every queued transfer and wait for them",
                    format!("EP {:#04x} IN", session::capture::EP_DATA)
                ),
                Planned::OffCheck(r) => print_off_check(&i.to_string(), r),
                Planned::Tick => println!("  {i:2}  one poll tick"),
                Planned::Probe(m) => {
                    println!("  {i:2}  then the stage-1 probe:");
                    for (j, r) in session::plan(*m).into_iter().enumerate() {
                        print_request(&format!("{}", (b'a' + j as u8) as char), r);
                    }
                }
            }
        }
        println!(
            "\nThe stop path (acquire off, LEDs off confirmed, ResetFifos, motor stop, front LED) runs on every path once the init has completed, each step attempted even if one fails. PicL 0x91 (DX start) only at Base 16 (0x3C, run 5) and Base 4 + IR (0xC5, run 6), with the captured word. Never sent: PicL 0x92, 0x94, 0x0A, 0x08 or any of {}.",
            session::init::FORBIDDEN_CMDS
                .iter()
                .map(|c| format!("{c:#04x}"))
                .collect::<Vec<_>>()
                .join("/")
        );
        if dx_raw {
            println!(
                "\n--dx-raw (EXPERIMENTAL): during the data flow only (from the first EP6 read to the end of the read loop, before the DX drain and the stop path), a second thread sends, about every {} ms + one round trip, only:",
                session::dxraw::GAP_MS
            );
            print_request("", &session::dxdiag::live(model.pic_l()));
            println!(
                "      each read is one whole transaction (the scan's own transactions never interleave with it; a poll tick waits for at most one such read); results to {} ({}).",
                session::dxraw::FILE,
                session::dxraw::HEADER
            );
        }
        if let Some(s) = strips {
            println!(
                "\n--strips (cut strips, ours; TLB brackets each strip the same way): after each strip's film end the DX drain and the full stop path above run (LEDs off confirmed, motor stopped, front LED ready), then the scan start again for the next strip WITHOUT new corrections: the forced poll pass, ResetFifos, LampOn (80 01, 81, 82 + settle), motor speed + run, front LED scan, EP6 queued, acquire on, DX start 0x91 if the resolution has a word; the next strip must arrive within {} s (else the roll ends, clean stop path). At most {} strips. Enter = done (ends now if no strip is in the gate, else after it); Ctrl-C = stop at once. Strips go into the packed roll {} as strip_01/, strip_02/, ... (each a complete single-strip scan), roll.toml lists them.",
                s.wait.as_secs(),
                s.max,
                out.display()
            );
        }
        return Ok(());
    }

    // Output files are created before any USB access and never overwritten.
    let files = job::ScanFiles::create_for(out, strips.is_some())?;
    let (stop, done) = if strips.is_some() { stop_done_flags()? } else { (stop_flag()?, job::StopToken::new()) };
    if strips.is_some() {
        println!(
            "Film scan, CUT STRIPS: the corrections run first and need an open gate (no film in the light path); then the motor starts and waits for the first strip (up to --max-seconds). Feed the strips one after another; after each one the LEDs go off and the motor stops, then both start again for the next strip. Press Enter when the last strip is through (done); Ctrl-C stops at once. Either way the LED off and the motor stop run."
        );
    } else {
        println!(
            "Film scan: the corrections run first and need an open gate (no film in the light path); have the strip at the film entry as for the original's Scan, the motor starts only after the corrections and waits for the film (up to --max-seconds). Press Enter or Ctrl-C to stop: the LED off and the motor stop still run."
        );
    }
    let mut c = match simulated {
        #[cfg(feature = "sim")]
        Some((scan_dir, eeprom_dir)) => {
            println!("SIMULATED scanner: replaying {} (no USB access)", scan_dir.display());
            job::open_sim(session::sim::Sim::open(&session::sim::SimSource {
                scan_dir,
                eeprom_dir,
                first_line: 0,
                lines: None,
            })?)
        }
        _ => job::open_loaded()?,
    };
    let unit = job::read_unit(&mut c, &mut print_eeprom_event)?;
    let k = mode.res.code();
    let (sw, aw, sn, an) = speed_words(&unit);
    println!(
        "EEPROM: {} offset {}, {sn} {sw}, {an} {aw} -> motor speed {}",
        mode.res.name(),
        unit.bases[k][0],
        unit.speed_at_ir(mode.res, ir)
    );
    let limits = sc::Limits {
        max_seconds: Duration::from_secs(max_seconds),
        dx_raw,
        ir,
        strips,
        ..sc::Limits::for_res(mode.res)
    };
    let mut last = Instant::now();
    let mut print = |e: Event| match e {
        Event::Phase(Phase::DarkOffset(p)) => println!("{}", pass_line(&p)),
        Event::Phase(Phase::Duty(p)) => println!(
            "duty round {} pass {:2}: on-times {:?} brightest {:?} done {:?}",
            p.round, p.n, p.on_times, p.maxima, p.done
        ),
        Event::Phase(Phase::Current(p)) => println!(
            "current pass {:2}: currents {:?} brightest {:?} states {:?}",
            p.n, p.currents, p.maxima, p.states
        ),
        Event::Phase(Phase::Guide(g)) => {
            for l in g.lines() {
                println!("{l}");
            }
        }
        Event::ScanStarted(s) => println!(
            "corrections done; scan on-times R/G/B {:?}{}, motor speed {}; motor starts",
            s.on_times,
            s.open_gate
                .map(|o| format!(", then open-gate on-times {o:?} (positive film)"))
                .unwrap_or_default(),
            s.speed
        ),
        Event::Note(t) => println!("{t}"),
        Event::StripWaiting { index } => println!(
            "--> strip {index}: feed it now{}",
            if index > 1 { " (or press Enter if the roll is done)" } else { "" }
        ),
        Event::StripScanned { index, stored, end } => println!(
            "--> strip {index} scanned ({stored} lines, end {end:?}); LEDs off, motor stopped. Feed the next strip or press Enter (done)."
        ),
        Event::ScanProgress(s) if last.elapsed() >= Duration::from_secs(2) => {
            last = Instant::now();
            println!(
                "{:6.1} s  lines {:6}  stored {:6}  film {:?}  markers {}  transfers {}  timeouts {}",
                s.elapsed.as_secs_f64(),
                s.lines,
                s.stored,
                s.film,
                if s.markers_ok { "ok" } else { "LOST" },
                s.transfers,
                s.timeouts
            );
        }
        _ => {}
    };
    let result =
        job::scan_to_dir_ctl(&mut c, files, &job::ScanOpts { mode, limits }, job::ScanCtl { live: false, stop: &stop, done: &done }, &mut print);
    drop(c);
    let done = result?;
    // Each strip is a complete single-strip scan (an uncut roll: one strip, the archive's root):
    // DX report and framing per strip.
    let dirs = repak_lab::roll::strip_dirs(out).unwrap_or_else(|_| vec![out.to_path_buf()]);
    for d in &dirs {
        if strips.is_some() {
            println!("== {}", d.display());
        }
        print_dx(d, kodak_install);
        if done.frameable {
            // Framing is offline work on the files just written (mode from scan.toml); a
            // failure here does not fail the scan.
            let fo = frames::Opts {
                kodak,
                kodak_install,
                ..Default::default()
            };
            if let Err(e) = frames::frames(d, &fo) {
                eprintln!("framing failed: {e:#} (run `repak-lab-cli frames {}` to retry)", d.display());
            }
        }
    }
    if strips.is_some() {
        println!("cut strips: {} strip(s) in {} (roll.toml); the GUI's Roll screen shows them as one roll", done.strips, out.display());
    }
    match done.end {
        sc::End::FilmEnd | sc::End::MaxLines | sc::End::TimeLimit | sc::End::UserStop | sc::End::Done => Ok(()),
        // Cut strips: the wait for the next strip ran out after at least one strip.
        sc::End::NoFilm if done.strips > 0 => Ok(()),
        e => bail!("scan ended: {e:?}"),
    }
}

/// Cut strips: Enter on stdin = done (finish the roll after the strip in the gate), Ctrl-C =
/// stop at once. Both only set flags; the scan takes its clean stop path.
fn stop_done_flags() -> Result<(job::StopToken, job::StopToken)> {
    let (stop, done) = (job::StopToken::new(), job::StopToken::new());
    {
        let done = done.clone();
        std::thread::spawn(move || {
            let mut line = String::new();
            if matches!(std::io::stdin().read_line(&mut line), Ok(n) if n > 0) && done.request() {
                println!("Enter: finishing the roll (after the strip in the gate, if any)...");
            }
        });
    }
    {
        let stop = stop.clone();
        ctrlc::set_handler(move || {
            if stop.request() {
                eprintln!("\nCtrl-C: stopping cleanly (LEDs off, motor stop)...");
            }
        })
        .context("installing the Ctrl-C handler")?;
    }
    Ok((stop, done))
}

/// After a scan: the film's DX code (product, generation, ISO, label) and the frame codes read,
/// from the roll's DX replies (scan.toml [dx]). ISO and label come from Kodak's common-ProdCodeTable.dpi
/// (bundled; `--kodak-install` reads the user's copy instead).
fn print_dx(dir: &Path, install: Option<&Path>) {
    use session::dx;
    let r = match dx::read_dir(dir) {
        Ok(Some(r)) => r,
        Ok(None) => {
            println!("DX: not read (see scan.toml)");
            return;
        }
        Err(e) => {
            eprintln!("DX: {e}");
            return;
        }
    };
    let Some(v) = r.vote else {
        println!(
            "DX: no valid code among {} read; raw 0x90 replies are in {} [dx]",
            r.codes.len(),
            repak_lab::meta::SCAN_FILE
        );
        return;
    };
    print!(
        "DX: product {} generation {} ({} of {} valid codes agree, {} read)",
        v.product, v.generation, v.votes, v.valid, v.total
    );
    match install.map_or_else(dx::ProdTable::bundled, dx::ProdTable::load) {
        Ok(t) => println!(
            "; ISO {}; label {:?}",
            t.iso(v.product, v.generation)
                .map_or("unknown".to_string(), |i| i.to_string()),
            t.label(v.product)
        ),
        Err(e) => println!("; film table: {e}"),
    }
    for c in r.codes.iter().filter(|c| c.valid && c.kind == 3) {
        let (frame, half) = c.frame().unwrap_or((0, false));
        println!(
            "  {} sensor: frame field {:?} (frame {frame}{}), position {}",
            if c.side == 1 { "top" } else { "bottom" },
            c.field.unwrap_or(0),
            if half { " A" } else { "" },
            c.pos.map_or("-".to_string(), |p| format!("{p} TMR1 counts"))
        );
    }
}

const BASE8_NOTE: &str = "Window and line sizes above are for this unit's Base-8 Offset 82 (example). At run time the calibration EEPROM is read first (vendor A4 select + A9 IN, read-only, as `eeprom-backup`) and the Offset from section A +0x1A sets reg 5 = 2000 + O and the line layout ((O - 6) x 1500 / 2000 pixels before the scan pixels).";

/// The calibration EEPROM's per-unit values (read-only: vendor A4 select + A9 IN, as
/// `eeprom-backup`), first CRC-good copy of each section.
fn read_unit(link: &usb::Link) -> Result<session::scan::Unit> {
    let mut bus = link.control();
    let copies = eeprom::read_all(&mut bus, |i| {
        eprintln!("reading EEPROM {}", eeprom::COPIES[i].file)
    })?;
    session::scan::Unit::from_copies(&copies).map_err(anyhow::Error::msg)
}

/// A job's EEPROM progress, as `read_unit` prints it.
fn print_eeprom_event(e: Event) {
    if let Event::Eeprom { copy } = e {
        eprintln!("reading EEPROM {}", eeprom::COPIES[copy].file)
    }
}

/// The Base-8 calibration entry with this unit's EEPROM Offset (`dark-cal`).
fn base8_entry(link: &usb::Link) -> Result<session::darkcal::Entry> {
    print_base8_entry(&read_unit(link)?)
}

/// The unit's Base-8 calibration entry (`dark-cal`, `led-cal`), printed.
fn print_base8_entry(unit: &session::scan::Unit) -> Result<session::darkcal::Entry> {
    let e = unit.base8_entry().map_err(anyhow::Error::msg)?;
    println!(
        "EEPROM: Base-8 offset {} -> calibration window reg 5 = {}, {} px per line ({} before the scan pixels)",
        e.offset,
        e.cal_last_pixel(),
        e.pixels(),
        e.image_first()
    );
    Ok(e)
}

fn pass_line(p: &session::darkcal::Pass) -> String {
    let ch = |c: usize| {
        format!(
            "{} off {:+4} mean {:5}{}",
            ["R", "G", "B"][c],
            p.offsets[c],
            p.means[c],
            if !p.measured[c] {
                " (done)"
            } else if p.accepted[c] {
                " ok"
            } else {
                "   "
            }
        )
    };
    format!("pass {}: {}  {}  {}", p.n, ch(0), ch(1), ch(2))
}

