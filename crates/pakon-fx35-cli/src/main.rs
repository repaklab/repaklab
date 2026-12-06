use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use nusb::MaybeFuture;
use nusb::transfer::{Buffer, Bulk, In, Out};
use pakon_fx35::eeprom;
use pakon_fx35::ids::DeviceState;
use pakon_fx35::ihex::{Image, parse_records};
use pakon_fx35::loader::{self, Control, Started};
use pakon_fx35::session;

mod frames;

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
    LoadFirmware {
        /// The firmware from your own copy of the original driver, e.g. Pakon7.hex from
        /// program files\Pakon\F-135\F135Driver. Only known images are accepted.
        #[arg(long)]
        firmware: PathBuf,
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
    /// Hardware check for the lamp-off (docs/design/session.md §7.9): stage-2 init, then
    /// exactly TLB's first current-search packets (0x80 = 1, 0x81 currents 1/1/1, 0x82
    /// on-times), one lamp status read, and EXIT WITHOUT SWITCHING OFF. THE LIGHT STAYS ON
    /// until you run `lamp-off` or power-cycle the scanner.
    LampCheckOn {
        /// LED currents R,G,B, each 1 or 2 (TLB starts at 1,1,1; 2,2,1 is what TLB's current
        /// search reached on hardware and gave visible light).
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
        /// Directory for strip.raw (u16 LE, lines × P px × R,G,B as received, from film start;
        /// P = 2000 at Base 16, 1500 at Base 8), scan.txt (mode, settings and results) and
        /// strip.png (quick-look picture); created if missing, existing files are never
        /// overwritten.
        #[arg(long)]
        out: PathBuf,
        /// Resolution: 16 (2000 px) or 8 (1500 px). 4 is refused until an XP capture of the
        /// original's Base-4 scan exists.
        #[arg(long, default_value = "16", value_parser = ["4", "8", "16"])]
        res: String,
        /// Film colour: neg (colour negative), pos (positive / slide), bw (B&W), bw-c41.
        #[arg(long, default_value = "neg", value_parser = ["neg", "pos", "bw", "bw-c41"])]
        film: String,
        /// Scratch Removal (IR lane): refused until an XP capture with it exists.
        #[arg(long)]
        ir: bool,
        /// Wall-clock limit of the data flow, 1..=900 s.
        #[arg(long, default_value_t = session::scan::DEFAULT_SECONDS)]
        max_seconds: u64,
        /// The user's Kodak install: the framing after the scan also writes the Kodak-style
        /// rendering (as `frames --kodak-install`).
        #[arg(long)]
        kodak_install: Option<PathBuf>,
        /// Print the planned sequence and exit; no USB access at all.
        #[arg(long)]
        dry_run: bool,
    },
    /// Find the frames of a scan directory's strip (offline, no USB) and write frames/:
    /// frame_NN.tif (16-bit RGB, full resolution), frame_NN.png (8-bit preview) and
    /// frames.txt (the rectangles). The resolution and film colour come from the scan's
    /// scan.txt. Framing follows the original's rules (docs/re/capture-scan.md §10); colour
    /// negative follows TLB's colour path with the unit's NegMatrix, then our display step
    /// (docs/design/session.md §11.8); B&W the same, then grey; positive film is linear
    /// transmission (TLB's positive path is not decoded).
    Frames {
        /// Scan directory with strip.raw (and the scan's dark_/bright_ tables and
        /// negmatrix.txt if it kept them).
        dir: PathBuf,
        /// A led-cal output directory whose tables to use when the scan kept none (without
        /// either, gains are derived from the strip's own film base).
        #[arg(long)]
        tables: Option<PathBuf>,
        /// An eeprom-backup directory to take the unit's NegMatrix from (for scans that did
        /// not save negmatrix.txt; overrides it if both exist).
        #[arg(long)]
        eeprom: Option<PathBuf>,
        /// Output directory (default <dir>/frames).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Write TLB's 12-bit colour output (x 16) to the TIFFs instead of the display values.
        #[arg(long)]
        kodak12: bool,
        /// The user's Kodak install (e.g. original/iso/fx35install): also render each colour-
        /// negative frame the way Kodak's software does (our implementation of its decoded
        /// rules, docs/design/session.md §12) to frame_NN_kodak.png (8-bit sRGB), with the
        /// roll's balance numbers in kodak.txt. Kodak's data files are read from there.
        #[arg(long)]
        kodak_install: Option<PathBuf>,
        /// With --kodak-install: also run our decoded auto-tone stage (CNA, DRA, CITRAS/AST).
        /// Off by default: compared with Kodak's real output it diverges (washed-out look).
        #[arg(long, requires = "kodak_install")]
        kodak_tone: bool,
        /// With --kodak-install: balance only frames FIRST-LAST (1-based, inclusive) as one roll
        /// and render only those, as the original software does with the frames of one scan.
        #[arg(long, requires = "kodak_install", value_parser = parse_range)]
        kodak_roll: Option<(usize, usize)>,
        /// With --kodak-install: build the SCPLut from the roll's FOS line as decoded. Off by
        /// default: Kodak's own output of the same film shows an identity SCPLut (the built
        /// table gives a yellow cast).
        #[arg(long, requires = "kodak_install")]
        kodak_scplut: bool,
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

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::List => list(),
        Command::FwInfo { hex } => fw_info(&hex),
        Command::LoadFirmware {
            firmware,
            dry_run,
            verify,
        } => load_firmware(&firmware, dry_run, verify),
        Command::EepromBackup { out, dry_run } => eeprom_backup(&out, dry_run),
        Command::Probe { dry_run } => probe(dry_run),
        Command::Init { dry_run } => init(dry_run),
        Command::LampTest { seconds, dry_run } => lamp_test(seconds, dry_run),
        Command::LampOff { dry_run } => lamp_off_cmd(dry_run),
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
            ir,
            max_seconds,
            kodak_install,
            dry_run,
        } => scan(&out, &res, &film, ir, max_seconds, kodak_install.as_deref(), dry_run),
        Command::DxDiag {
            set_thresholds,
            dry_run,
        } => {
            if set_thresholds {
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
            kodak_install,
            kodak_tone,
            kodak_roll,
            kodak_scplut,
        } => frames::frames(
            &dir,
            &frames::Opts {
                tables: tables.as_deref(),
                eeprom: eeprom.as_deref(),
                out: out.as_deref(),
                kodak12,
                kodak_install: kodak_install.as_deref(),
                kodak_tone,
                kodak_roll,
                kodak_scplut,
            },
        ),
        Command::Stage1Hex => {
            print!("{}", pakon_fx35::stage1::to_hex());
            Ok(())
        }
    }
}

fn list() -> Result<()> {
    let mut found = 0;
    for dev in nusb::list_devices()
        .wait()
        .context("enumerating USB devices")?
    {
        let Some(state) =
            DeviceState::classify(dev.vendor_id(), dev.product_id(), dev.device_version())
        else {
            continue;
        };
        found += 1;
        println!(
            "{:04x}:{:04x} rev {:04x}  bus {} port {:?}  driver {}",
            dev.vendor_id(),
            dev.product_id(),
            dev.device_version(),
            dev.bus_id(),
            dev.port_chain(),
            dev.driver().unwrap_or("-"),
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
    match pakon_fx35::firmware::identify(&image) {
        Ok(k) => println!(
            "known image: {} for bcdDevice {:04x} ({})",
            k.name, k.bcd_device, k.note
        ),
        Err(e) => println!("{e}"),
    }
    Ok(())
}

/// Per-transfer timeout. The original waits forever; every transfer here is a short control
/// transfer the boot ROM or the stage-1 answers within milliseconds.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(1);
/// How long to wait for 0F05:F135 after the start. Pakon7 stays disconnected about 3 s
/// (emulator), then the host enumerates it.
const ARRIVAL_TIMEOUT: Duration = Duration::from_secs(15);

fn load_firmware(path: &Path, dry_run: bool, verify: bool) -> Result<()> {
    let (text, image) = read_image(path)?;
    let records = parse_records(&text).with_context(|| format!("parsing {}", path.display()))?;
    let plan = loader::plan(&records, verify);

    if dry_run {
        let known = pakon_fx35::firmware::identify(&image)?;
        println!(
            "firmware {} = {} for bcdDevice {:04x} ({})",
            path.display(),
            known.name,
            known.bcd_device,
            known.note
        );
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

    let waiting: Vec<_> = nusb::list_devices()
        .wait()
        .context("enumerating USB devices")?
        .filter(|d| {
            matches!(
                DeviceState::classify(d.vendor_id(), d.product_id(), d.device_version()),
                Some(DeviceState::Unloaded { .. } | DeviceState::BlankFx2)
            ) || (d.vendor_id(), d.product_id()) == (0x0547, 0x1002)
        })
        .collect();
    let info = match waiting.as_slice() {
        [one] => one,
        [] => bail!("no scanner waiting for firmware (run `pakon-fx35 list`)"),
        _ => bail!("more than one scanner waiting for firmware; connect only one"),
    };
    let known = loader::select(
        info.vendor_id(),
        info.product_id(),
        info.device_version(),
        &image,
    )?;
    println!(
        "loading {} into {:04x}:{:04x} rev {:04x}",
        known.name,
        info.vendor_id(),
        info.product_id(),
        info.device_version()
    );

    let device = info
        .open()
        .wait()
        .context("opening the scanner (on Windows it must be bound to WinUSB, e.g. with Zadig)")?;
    let interface = device
        .claim_interface(0)
        .wait()
        .context("claiming interface 0")?;
    let mut ctl = NusbControl {
        interface: &interface,
    };
    let total = plan.steps.len();
    let started = loader::execute(&plan, &mut ctl, |i| {
        if i % 100 == 0 || i + 1 == total {
            eprint!("\r{}/{total} transfers", i + 1);
        }
    });
    eprintln!();
    drop(interface);
    drop(device);
    match started? {
        Started::Acknowledged => println!("firmware started"),
        Started::Unconfirmed(e) => {
            println!("firmware release not acknowledged ({e}); waiting for it anyway")
        }
    }

    let t0 = Instant::now();
    while t0.elapsed() < ARRIVAL_TIMEOUT {
        std::thread::sleep(Duration::from_millis(250));
        let arrived = nusb::list_devices()
            .wait()
            .context("enumerating USB devices")?
            .find(|d| (d.vendor_id(), d.product_id()) == loader::ARRIVAL);
        if let Some(d) = arrived {
            println!(
                "0f05:f135 rev {:04x} arrived after {:.1} s (driver {}); on Windows it needs its own WinUSB binding",
                d.device_version(),
                t0.elapsed().as_secs_f32(),
                d.driver().unwrap_or("-")
            );
            return Ok(());
        }
    }
    bail!(
        "0f05:f135 did not appear within {} s",
        ARRIVAL_TIMEOUT.as_secs()
    )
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

    let found: Vec<_> = nusb::list_devices()
        .wait()
        .context("enumerating USB devices")?
        .filter(|d| (d.vendor_id(), d.product_id()) == loader::ARRIVAL)
        .collect();
    let info = match found.as_slice() {
        [one] => one,
        [] => bail!("no loaded scanner (0f05:f135) found; load the firmware first"),
        _ => bail!("more than one 0f05:f135 scanner; connect only one"),
    };
    let device = info
        .open()
        .wait()
        .context("opening the scanner (on Windows it must be bound to WinUSB, e.g. with Zadig)")?;
    let interface = device
        .claim_interface(0)
        .wait()
        .context("claiming interface 0")?;
    let mut bus = NusbControl {
        interface: &interface,
    };
    let results = eeprom::read_all(&mut bus, |i| {
        eprintln!("reading {}", eeprom::COPIES[i].file)
    })?;
    drop(interface);
    drop(device);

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

fn probe(dry_run: bool) -> Result<()> {
    if dry_run {
        println!(
            "dry run: no USB access. Each request is one bulk OUT on EP {:#04x}, then one bulk IN on EP {:#04x}, {} ms timeout each.",
            session::EP_OUT,
            session::EP_IN,
            session::TIMEOUT.as_millis()
        );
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

    let (device, interface, mut ch) = open_command_channel()?;
    let result = session::run(&mut ch, |s| {
        println!(
            "{:<34} -> {:<16} <- {}",
            s.request.name,
            s.request.packet.to_string(),
            session::hex(&s.raw)
        );
        println!("{:<34}    {}", "", s.answer);
    });
    drop(ch);
    drop(interface);
    drop(device);
    let model = result?;
    println!("probe complete: {model}");
    Ok(())
}

/// Open the one loaded scanner (0F05:F135) and its EP1 command pipe pair.
fn open_command_channel() -> Result<(nusb::Device, nusb::Interface, NusbChannel)> {
    let found: Vec<_> = nusb::list_devices()
        .wait()
        .context("enumerating USB devices")?
        .filter(|d| (d.vendor_id(), d.product_id()) == loader::ARRIVAL)
        .collect();
    let info = match found.as_slice() {
        [one] => one,
        [] => bail!("no loaded scanner (0f05:f135) found; load the firmware first"),
        _ => bail!("more than one 0f05:f135 scanner; connect only one"),
    };
    let device = info
        .open()
        .wait()
        .context("opening the scanner (on Windows it must be bound to WinUSB, e.g. with Zadig)")?;
    let interface = device
        .claim_interface(0)
        .wait()
        .context("claiming interface 0")?;
    let ch = NusbChannel {
        out: interface
            .endpoint::<Bulk, Out>(session::EP_OUT)
            .context("opening EP 0x01 OUT")?,
        inp: interface
            .endpoint::<Bulk, In>(session::EP_IN)
            .context("opening EP 0x81 IN")?,
    };
    Ok((device, interface, ch))
}

fn print_request(prefix: &str, r: &session::Request) {
    println!("  {prefix:>2}  {:<26} {}", r.packet.to_string(), r.name);
    println!("      {:<26} from {}", "", r.source);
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

    let (device, interface, mut ch) = open_command_channel()?;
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
    drop(interface);
    drop(device);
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
            print_request(&i.to_string(), r);
            if r.packet.addr() != session::FX2 {
                println!(
                    "      {:<26} then STATUS polls until bit0 clears",
                    format!("03 01 {:02X} (repeated)", r.packet.addr())
                );
            }
            i += 1;
        };
        if let Some(currents) = check_on {
            println!(
                "  the stage-2 init for {model} first (see `pakon-fx35 init --dry-run`); it now includes the zero-currents write. Then exactly:"
            );
            for r in &lamp::check_on_requests(model, currents) {
                item(r);
            }
            println!(
                "  {i:2}  {:<26} one lamp status read, printed; NO lamp off follows",
                session::PIC_READS[m][4].packet.to_string()
            );
            println!(
                "\nTHE LIGHT STAYS ON after this command exits, until you run `pakon-fx35 lamp-off` or power-cycle the scanner."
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

fn lamp_off_cmd(dry_run: bool) -> Result<()> {
    if dry_run {
        lamp_cmd_dry_run(None);
        return Ok(());
    }
    let (device, interface, mut ch) = open_command_channel()?;
    let result = session::lamp::off_only(&mut ch, print_step);
    drop(ch);
    drop(interface);
    drop(device);
    let (model, reads) = result?;
    println!("lamp off: {model}, all LED currents zero (status bit 4 set at read {reads})");
    Ok(())
}

fn lamp_check_on_cmd(current: &[u32], dry_run: bool) -> Result<()> {
    let max = session::lamp::CHECK_MAX_CURRENT;
    let currents: [u32; 3] = match current {
        [r, g, b] if [r, g, b].iter().all(|c| (1..=max).contains(*c)) => [*r, *g, *b],
        _ => bail!("--current takes three values R,G,B, each 1..={max}"),
    };
    if dry_run {
        lamp_cmd_dry_run(Some(currents));
        return Ok(());
    }
    println!(
        "lamp-check-on: the LEDs will be switched on dimly and LEFT ON when this command exits. Run `pakon-fx35 lamp-off` afterwards (or power-cycle the scanner)."
    );
    let (device, interface, mut ch) = open_command_channel()?;
    let result = session::lamp::check_on(&mut ch, currents, print_step);
    drop(ch);
    drop(interface);
    drop(device);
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
        "THE LIGHT IS STILL ON and stays on until you run `pakon-fx35 lamp-off` or power-cycle the scanner."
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
        &dxdiag::set_levels(l, &[0x83, 0x93, 0x58, 0x3F, 0x90, 0xF3, 0x99, 0xC7]),
    );
    println!(
        "{prefix}      (example: EEPROM 83 93 58 3F E6 F3 D3 C7 and empty readings 164/174; only bytes 4 and 6 change; STATUS polls follow)"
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
    let (device, interface, mut ch) = open_command_channel()?;
    let result = dxdiag::run_set_thresholds(&mut ch, print_step);
    drop(ch);
    drop(interface);
    drop(device);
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
    let (device, interface, mut ch) = open_command_channel()?;
    let result = dxdiag::run(&mut ch, print_step);
    drop(ch);
    drop(interface);
    drop(device);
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

/// A stop request from Enter on stdin or from Ctrl-C. Both only set the flag; the command's own
/// loop sees it and takes its clean stop path (LEDs off, motor stop), so Ctrl-C never kills the
/// process with the LEDs lit or the motor running. EOF on stdin (no console) does not stop.
fn stop_flag() -> Result<std::sync::Arc<std::sync::atomic::AtomicBool>> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut line = String::new();
            if matches!(std::io::stdin().read_line(&mut line), Ok(n) if n > 0) {
                stop.store(true, Ordering::Relaxed);
            }
        });
    }
    {
        let stop = stop.clone();
        ctrlc::set_handler(move || {
            if !stop.swap(true, Ordering::Relaxed) {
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
                        "  {i:2}  the stage-2 init for {m} (see `pakon-fx35 init --dry-run`), including its probe"
                    ),
                    Planned::Write(r) => {
                        print_request(&i.to_string(), r);
                        if r.packet.addr() != session::FX2 {
                            println!(
                                "      {:<26} then STATUS polls until bit0 clears",
                                format!("03 01 {:02X} (repeated)", r.packet.addr())
                            );
                        }
                    }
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
    let (device, interface, mut ch) = open_command_channel()?;
    let started = Instant::now();
    let deg = |v: u16| v as f64 / 16.0;
    let result = lamp::run(
        &mut ch,
        seconds,
        || stop.load(std::sync::atomic::Ordering::Relaxed),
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
    drop(interface);
    drop(device);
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
                        "  {i:2}  the stage-2 init for {m} (see `pakon-fx35 init --dry-run`), including its probe"
                    ),
                    Planned::Write(r) => {
                        print_request(&i.to_string(), r);
                        if r.packet.addr() != session::FX2 {
                            println!(
                                "      {:<26} then STATUS polls until bit0 clears",
                                format!("03 01 {:02X} (repeated)", r.packet.addr())
                            );
                        }
                    }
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
    let (device, interface, mut ch) = open_command_channel()?;
    let mut data = NusbData {
        ep: interface
            .endpoint::<Bulk, In>(cap::EP_DATA)
            .context("opening EP 0x86 IN")?,
        len: 0,
    };
    let result = cap::run(&mut ch, &mut data, lines, print_step, print_tick);
    drop(data);
    drop(ch);
    drop(interface);
    drop(device);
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
    let print_write = |i: &str, r: &session::Request| {
        print_request(i, r);
        if r.packet.addr() != session::FX2 {
            println!(
                "      {:<26} then STATUS polls until bit0 clears",
                format!("03 01 {:02X} (repeated)", r.packet.addr())
            );
        }
    };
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
                        "  {i:2}  the stage-2 init for {m} (see `pakon-fx35 init --dry-run`), including its probe"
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
    let (device, interface, mut ch) = open_command_channel()?;
    let entry = base8_entry(&interface)?;
    let mut data = NusbData {
        ep: interface
            .endpoint::<Bulk, In>(cap::EP_DATA)
            .context("opening EP 0x86 IN")?,
        len: 0,
    };
    let progress = |p: Progress| match p {
        Progress::Pass(p) => println!("{}", pass_line(p)),
        Progress::FixedPattern { n, lines } => {
            println!("fixed-pattern pass {n}: {lines} lines read")
        }
    };
    let result = dc::run(&mut ch, &mut data, entry, print_step, print_tick, progress);
    drop(data);
    drop(ch);
    drop(interface);
    drop(device);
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
            let b: Vec<u8> = o.dark[c].iter().flat_map(|v| v.to_le_bytes()).collect();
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
    use session::ledcal::{self as lc, Planned, Progress};
    const RGB: [&str; 3] = ["R", "G", "B"];
    let print_write = |i: &str, r: &session::Request| {
        print_request(i, r);
        if r.packet.addr() != session::FX2 {
            println!(
                "      {:<26} then STATUS polls until bit0 clears",
                format!("03 01 {:02X} (repeated)", r.packet.addr())
            );
        }
    };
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
                        "  {i:2}  the stage-2 init for {m} (see `pakon-fx35 init --dry-run`), including its probe"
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
    let (device, interface, mut ch) = open_command_channel()?;
    let entry = base8_entry(&interface)?;
    let mut data = NusbData {
        ep: interface
            .endpoint::<Bulk, In>(cap::EP_DATA)
            .context("opening EP 0x86 IN")?,
        len: 0,
    };
    let per = |v: [u32; 3]| format!("{}/{}/{}", v[0], v[1], v[2]);
    let progress = |p: Progress| match p {
        Progress::Guide(g) => {
            for l in g.lines() {
                println!("{l}");
            }
        }
        Progress::Ready(n) => println!("lamp temperature ready after {n} ticks"),
        Progress::Dark(dc::Progress::Pass(p)) => println!("{}", pass_line(p)),
        Progress::Dark(dc::Progress::FixedPattern { n, lines }) => {
            println!("fixed-pattern dark pass {n}: {lines} lines read")
        }
        Progress::Current(p) => println!(
            "current pass {:2}: currents R/G/B {}  on-times {:?}  brightest {}  states {:?}",
            p.n,
            per(p.currents),
            p.on_times,
            per(p.maxima),
            p.states
        ),
        Progress::Duty(p) => println!(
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
        Progress::Bump {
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
        Progress::Bright => println!("bright fixed-pattern pass: 128 lines read"),
    };
    let result = lc::run_at(&mut ch, &mut data, entry, print_step, print_tick, progress, || {
        stop.load(std::sync::atomic::Ordering::Relaxed)
    });
    drop(data);
    drop(ch);
    drop(interface);
    drop(device);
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
            let b: Vec<u8> = o.bright[c].iter().flat_map(|v| v.to_le_bytes()).collect();
            f[1 + c]
                .write_all(&b)
                .with_context(|| format!("writing {}", NAMES[1 + c]))?;
            let d: Vec<u8> = o.dark.dark[c]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect();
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

fn scan(
    out: &Path,
    res: &str,
    film: &str,
    ir: bool,
    max_seconds: u64,
    kodak_install: Option<&Path>,
    dry_run: bool,
) -> Result<()> {
    use session::mode::{FilmType, Mode, Resolution};
    use session::scan::{self as sc, Planned, Progress};
    // Unsupported modes are refused before anything else (no file, no USB).
    if ir {
        bail!("{}", session::mode::IR_REFUSED);
    }
    let mode = Mode {
        res: Resolution::parse(res).context("--res")?,
        film: FilmType::parse(film).context("--film")?,
    };
    mode.res.supported().map_err(anyhow::Error::msg)?;
    let positive_note = "positive film: the quick-look picture and `frames` show linear transmission (ours); TLB's own positive colour path (PosMatrix, then Kodak's proprietary ColRev kernel) is not decoded and not reproduced";
    let print_write = |i: &str, r: &session::Request| {
        print_request(i, r);
        if r.packet.addr() != session::FX2 {
            println!(
                "      {:<26} then STATUS polls until bit0 clears",
                format!("03 01 {:02X} (repeated)", r.packet.addr())
            );
        }
    };
    let max_seconds = max_seconds.clamp(1, sc::MAX_SECONDS);
    if dry_run {
        // Example values: this unit's EEPROM backup (Offsets 41 / 82 / 81, MotorSpeed 25207 /
        // 11203 / 5780, MotorAdjust 1000 / 1000 / 1014) and open-gate duties reconstructed from
        // run 5's film on-times (colour negative, Base 16). At run time all come from the
        // scanner and the corrections.
        let unit = sc::EXAMPLE_UNIT;
        let entry = unit.entry_at(mode.res).map_err(anyhow::Error::msg)?;
        let model = session::Model::Plus;
        let p16 = unit.entry().map_err(anyhow::Error::msg)?.exact_period(model);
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
        println!(
            "  scan window reg 4 = O = {} ({:#04x}); 0x82 period {} (exact {:.4}); motor speed {} x {} / 1000 = {} ({:#06x}); scan line {} samples; stagger G +{} / B +{}; frame length {} / pitch {} lines; at most {} lines",
            entry.offset,
            entry.offset,
            entry.period(model),
            p,
            unit.bases[k][1],
            unit.adjusts[k],
            unit.speed_at(mode.res),
            unit.speed_at(mode.res),
            entry.p as usize * 3,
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
        let plan = sc::plan(&unit, mode, open_gate).map_err(anyhow::Error::msg)?;
        for (i, p) in plan.iter().enumerate() {
            match p {
                Planned::Init(m) => println!(
                    "  {i:2}  the stage-2 init for {m} (see `pakon-fx35 init --dry-run`), including its probe"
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
            "\nThe stop path (acquire off, LEDs off confirmed, ResetFifos, motor stop, front LED) runs on every path once the init has completed, each step attempted even if one fails. Never sent: PicL 0x91, 0x92, 0x94, 0x0A, 0x08 or any of {}.",
            session::init::FORBIDDEN_CMDS
                .iter()
                .map(|c| format!("{c:#04x}"))
                .collect::<Vec<_>>()
                .join("/")
        );
        return Ok(());
    }

    // Output files are created before any USB access and never overwritten.
    std::fs::create_dir_all(out).with_context(|| format!("creating {}", out.display()))?;
    let create = |n: &str| {
        let p = out.join(n);
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&p)
            .with_context(|| format!("creating {} (existing files are never overwritten)", p.display()))
    };
    let raw_file = create("strip.raw")?;
    let mut meta_file = create("scan.txt")?;
    let png_file = create("strip.png")?;
    let stop = stop_flag()?;
    println!(
        "Film scan: the corrections run first and need an open gate (no film in the light path); have the strip at the film entry as for the original's Scan, the motor starts only after the corrections and waits for the film (up to --max-seconds). Press Enter or Ctrl-C to stop: the LED off and the motor stop still run."
    );
    let (device, interface, mut ch) = open_command_channel()?;
    let unit = {
        let mut bus = NusbControl {
            interface: &interface,
        };
        let copies = eeprom::read_all(&mut bus, |i| {
            eprintln!("reading EEPROM {}", eeprom::COPIES[i].file)
        })?;
        sc::Unit::from_copies(&copies).map_err(anyhow::Error::msg)?
    };
    let k = mode.res.code();
    println!(
        "EEPROM: {} offset {}, MotorSpeed {}, MotorAdjust {} -> motor speed {}",
        mode.res.name(),
        unit.bases[k][0],
        unit.bases[k][1],
        unit.adjusts[k],
        unit.speed_at(mode.res)
    );
    let mut data = NusbData {
        ep: interface
            .endpoint::<Bulk, In>(session::capture::EP_DATA)
            .context("opening EP 0x86 IN")?,
        len: 0,
    };
    let limits = sc::Limits {
        max_seconds: Duration::from_secs(max_seconds),
        ..sc::Limits::for_res(mode.res)
    };
    let mut raw = std::io::BufWriter::with_capacity(1 << 20, raw_file);
    let mut last = Instant::now();
    let t0 = Instant::now();
    let progress = |p: Progress| match p {
        Progress::Cal(session::ledcal::Progress::Dark(session::darkcal::Progress::Pass(p))) => {
            println!("{}", pass_line(p))
        }
        Progress::Cal(session::ledcal::Progress::Duty(p)) => println!(
            "duty round {} pass {:2}: on-times {:?} brightest {:?} done {:?}",
            p.round, p.n, p.on_times, p.maxima, p.done
        ),
        Progress::Cal(session::ledcal::Progress::Current(p)) => println!(
            "current pass {:2}: currents {:?} brightest {:?} states {:?}",
            p.n, p.currents, p.maxima, p.states
        ),
        Progress::Cal(session::ledcal::Progress::Guide(g)) => {
            for l in g.lines() {
                println!("{l}");
            }
        }
        Progress::Cal(_) => {}
        Progress::Start {
            on_times,
            open_gate,
            speed,
        } => println!(
            "corrections done; scan on-times R/G/B {on_times:?}{}, motor speed {speed}; motor starts",
            open_gate
                .map(|o| format!(", then open-gate on-times {o:?} (positive film)"))
                .unwrap_or_default()
        ),
        Progress::Scan(s) => {
            if last.elapsed() >= Duration::from_secs(2) {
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
        }
    };
    let result = sc::run(
        &mut ch,
        &mut data,
        unit,
        mode,
        limits,
        |_| {},
        |_| {},
        progress,
        || stop.load(std::sync::atomic::Ordering::Relaxed),
        |line: &[u16]| {
            use std::io::Write;
            let b: Vec<u8> = line.iter().flat_map(|s| s.to_le_bytes()).collect();
            raw.write_all(&b).map_err(|e| e.to_string())
        },
    );
    drop(data);
    drop(ch);
    drop(interface);
    drop(device);
    {
        use std::io::Write;
        raw.flush().context("writing strip.raw")?;
    }
    drop(raw);
    let o = result?;

    let s = &o.status;
    let mut meta = String::new();
    let mut line = |t: String| {
        println!("{t}");
        meta.push_str(&t);
        meta.push('\n');
    };
    let e = o.cal.dark.entry;
    let k = o.mode.res.code();
    line(format!("model {}", o.model));
    // The mode lines `frames` reads back (Mode::from_text).
    for l in o.mode.to_text().lines() {
        line(l.to_string());
    }
    line(format!(
        "EEPROM {}: offset {}, MotorSpeed {}, MotorAdjust {}",
        o.mode.res.name(),
        o.unit.bases[k][0],
        o.unit.bases[k][1],
        o.unit.adjusts[k]
    ));
    line(format!(
        "window {}: reg4 {} / reg5 {}{}, {} px, period {} (integration {:#06x}); film {} ({} light config), D {:?}, thresholds DetectWhite_G / DetectFilm_G {:?}",
        e.name,
        e.offset,
        e.cal_last_pixel(),
        if e.four_line { ", four-line mode" } else { "" },
        e.p,
        e.period(o.model),
        e.integration(o.model),
        o.mode.film.name(),
        o.mode.film.light_config(),
        o.cal.density,
        o.mode.film.thresholds()
    ));
    line(format!(
        "corrections: offsets R/G/B {:?}, gains {:?}, currents {:?}, open-gate duties {:.5?}, film duties {:?}, converged {}{}",
        o.cal.dark.search.offsets,
        o.cal.gains,
        o.cal.currents,
        o.cal.open_gate,
        o.cal.film,
        o.cal.converged,
        o.cal.failed.as_ref().map(|f| format!(", failed: {f}")).unwrap_or_default()
    ));
    let stagger = e.stagger();
    let line_bytes = e.p as usize * 6;
    line(format!(
        "scan on-times R/G/B {:?}{}, motor speed {} ({:#06x}), stagger G +{} / B +{} lines",
        o.on_times,
        o.open_gate_on_times
            .map(|g| format!(", then open-gate on-times {g:?} (positive film)"))
            .unwrap_or_default(),
        o.speed,
        o.speed,
        stagger,
        2 * stagger
    ));
    line(format!(
        "end: {:?}; lines read {}, stored {} (strip.raw: {} bytes), film {:?}, thresholds white {:.0} / film {:.0}",
        o.end,
        s.lines,
        s.stored,
        s.stored * line_bytes,
        s.film,
        o.thresholds.0,
        o.thresholds.1
    ));
    line(format!(
        "data: {:.2} s, {} transfers, {} timeouts, markers {}; total run {:.1} s",
        s.elapsed.as_secs_f64(),
        s.transfers,
        s.timeouts,
        if s.markers_ok { "all ok" } else { "LOST" },
        t0.elapsed().as_secs_f64()
    ));
    if o.mode.film == FilmType::Positive {
        line(format!("note: {positive_note}"));
    }
    let lines_stored = s.stored;
    if lines_stored > 2 * stagger && o.tables.usable() {
        let bin = if lines_stored <= 40_000 {
            2
        } else if lines_stored <= 100_000 {
            4
        } else {
            8
        };
        let mut dev = sc::Developer::new(o.tables.clone(), o.unit.neg_matrix, o.mode.film, stagger, bin);
        let mut f = std::io::BufReader::new(
            std::fs::File::open(out.join("strip.raw")).context("reading strip.raw back")?,
        );
        let mut buf = vec![0u8; line_bytes];
        for _ in 0..lines_stored {
            use std::io::Read;
            f.read_exact(&mut buf).context("reading strip.raw back")?;
            let l: Vec<u16> = buf
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect();
            dev.push(&l);
        }
        let img = dev.finish();
        write_png(png_file, img.width, img.height, &img.rgb).context("writing strip.png")?;
        line(format!(
            "strip.png: {} x {} (film travel left to right, 1/{bin} resolution), {}{}, gamma 1/{}",
            img.width,
            img.height,
            pakon_fx35::colour::Path::of(o.mode.film).describe(),
            img.display
                .map(|d| format!(" (film base 12-bit {:?} subtracted, common span {})", d.base, d.span))
                .unwrap_or_default(),
            sc::GAMMA
        ));
    } else {
        line("strip.png: not written (too few lines or no correction tables)".into());
    }
    // The scan's own correction tables, for `frames` on this directory later.
    if o.tables.usable() {
        use std::io::Write;
        for (c, n) in ["r", "g", "b"].iter().enumerate() {
            let d: Vec<u8> = o.tables.dark[c].iter().flat_map(|v| v.to_le_bytes()).collect();
            create(&format!("dark_{n}.u16"))?.write_all(&d)?;
            let b: Vec<u8> = o.tables.bright[c].iter().flat_map(|v| v.to_le_bytes()).collect();
            create(&format!("bright_{n}.u32"))?.write_all(&b)?;
        }
        line(format!(
            "tables: dark_r/g/b.u16 and bright_r/g/b.u32 (the scan's corrections, {} px each)",
            o.tables.pixels()
        ));
    }
    // The unit's colour-negative matrix, for `frames` on this directory later.
    {
        use std::io::Write;
        create(frames::NEG_MATRIX_FILE)?.write_all(o.unit.neg_matrix.to_text().as_bytes())?;
        line(format!("{}: the unit's NegMatrix (EEPROM section A +0x26)", frames::NEG_MATRIX_FILE));
    }
    {
        use std::io::Write;
        meta_file
            .write_all(meta.as_bytes())
            .context("writing scan.txt")?;
    }
    if lines_stored > 2 * stagger + 8 && o.tables.usable() {
        // Framing is offline work on the files just written (mode from scan.txt); a failure
        // here does not fail the scan.
        let fo = frames::Opts {
            kodak_install,
            ..Default::default()
        };
        if let Err(e) = frames::frames(out, &fo) {
            eprintln!("framing failed: {e:#} (run `pakon-fx35 frames {}` to retry)", out.display());
        }
    }
    match o.end {
        sc::End::FilmEnd | sc::End::MaxLines | sc::End::TimeLimit | sc::End::UserStop => Ok(()),
        e => bail!("scan ended: {e:?}"),
    }
}

const BASE8_NOTE: &str = "Window and line sizes above are for this unit's Base-8 Offset 82 (example). At run time the calibration EEPROM is read first (vendor A4 select + A9 IN, read-only, as `eeprom-backup`) and the Offset from section A +0x1A sets reg 5 = 2000 + O and the line layout ((O - 6) x 1500 / 2000 pixels before the scan pixels).";

/// The calibration EEPROM's per-unit values (read-only: vendor A4 select + A9 IN, as
/// `eeprom-backup`), first CRC-good copy of each section.
fn read_unit(interface: &nusb::Interface) -> Result<session::scan::Unit> {
    let mut bus = NusbControl { interface };
    let copies = eeprom::read_all(&mut bus, |i| {
        eprintln!("reading EEPROM {}", eeprom::COPIES[i].file)
    })?;
    session::scan::Unit::from_copies(&copies).map_err(anyhow::Error::msg)
}

/// The Base-8 calibration entry with this unit's EEPROM Offset (`dark-cal`, `led-cal`).
fn base8_entry(interface: &nusb::Interface) -> Result<session::darkcal::Entry> {
    let e = read_unit(interface)?
        .base8_entry()
        .map_err(anyhow::Error::msg)?;
    println!(
        "EEPROM: Base-8 offset {} -> calibration window reg 5 = {}, {} px per line ({} before the scan pixels)",
        e.offset,
        e.cal_last_pixel(),
        e.pixels(),
        e.image_first()
    );
    Ok(e)
}

/// An 8-bit RGB PNG with stored (uncompressed) deflate blocks: no image dependency.
fn write_png(f: std::fs::File, w: usize, h: usize, rgb: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut z = vec![0x78, 0x01];
    let mut raw = Vec::with_capacity(h * (w * 3 + 1));
    for y in 0..h {
        raw.push(0);
        raw.extend_from_slice(&rgb[y * w * 3..(y + 1) * w * 3]);
    }
    let blocks: Vec<&[u8]> = raw.chunks(65535).collect();
    for (i, b) in blocks.iter().enumerate() {
        z.push(u8::from(i + 1 == blocks.len()));
        let n = b.len() as u16;
        z.extend(n.to_le_bytes());
        z.extend((!n).to_le_bytes());
        z.extend_from_slice(b);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for x in &raw {
        a = (a + *x as u32) % 65521;
        b = (b + a) % 65521;
    }
    z.extend(((b << 16) | a).to_be_bytes());
    let mut out = std::io::BufWriter::new(f);
    out.write_all(b"\x89PNG\r\n\x1a\n")?;
    let mut chunk = |kind: &[u8], data: &[u8]| -> std::io::Result<()> {
        out.write_all(&(data.len() as u32).to_be_bytes())?;
        let mut c = kind.to_vec();
        c.extend_from_slice(data);
        out.write_all(&c)?;
        out.write_all(&eeprom::crc32(&c).to_be_bytes())
    };
    let mut ihdr = Vec::new();
    ihdr.extend((w as u32).to_be_bytes());
    ihdr.extend((h as u32).to_be_bytes());
    ihdr.extend([8, 2, 0, 0, 0]);
    chunk(b"IHDR", &ihdr)?;
    chunk(b"IDAT", &z)?;
    chunk(b"IEND", &[])?;
    out.flush()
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

/// EP 0x86 bulk IN. Every wait is bounded; `stop` cancels and waits at most [`CANCEL_WAIT`] per
/// transfer.
struct NusbData {
    ep: nusb::Endpoint<Bulk, In>,
    len: usize,
}

impl session::capture::DataChannel for NusbData {
    type Error = std::io::Error;

    fn start(&mut self, len: usize, depth: usize) -> std::io::Result<()> {
        self.len = len;
        for _ in 0..depth {
            self.ep.submit(Buffer::new(len));
        }
        Ok(())
    }

    fn next(&mut self, timeout: Duration) -> std::io::Result<Option<Vec<u8>>> {
        let Some(c) = self.ep.wait_next_complete(timeout) else {
            return Ok(None);
        };
        c.status.map_err(std::io::Error::other)?;
        let n = c.actual_len;
        let mut v = c.buffer.into_vec();
        v.truncate(n);
        self.ep.submit(Buffer::new(self.len));
        Ok(Some(v))
    }

    fn stop(&mut self) -> std::io::Result<()> {
        self.ep.cancel_all();
        for _ in 0..self.ep.pending() {
            if self.ep.wait_next_complete(CANCEL_WAIT).is_none() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "EP 0x86 transfer did not return after cancel",
                ));
            }
        }
        Ok(())
    }
}

/// EP1 bulk pair. Every transfer has a timeout; a timed-out transfer is cancelled and waited
/// for at most [`CANCEL_WAIT`] more.
struct NusbChannel {
    out: nusb::Endpoint<Bulk, Out>,
    inp: nusb::Endpoint<Bulk, In>,
}

const CANCEL_WAIT: Duration = Duration::from_secs(3);

fn bounded<D: nusb::transfer::EndpointDirection>(
    ep: &mut nusb::Endpoint<Bulk, D>,
    buf: Buffer,
) -> std::io::Result<nusb::transfer::Completion> {
    ep.submit(buf);
    if let Some(c) = ep.wait_next_complete(session::TIMEOUT) {
        return Ok(c);
    }
    ep.cancel_all();
    match ep.wait_next_complete(CANCEL_WAIT) {
        Some(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "no completion within {} ms (transfer cancelled)",
                session::TIMEOUT.as_millis()
            ),
        )),
        None => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "transfer timed out and did not return after cancel",
        )),
    }
}

impl session::Channel for NusbChannel {
    type Error = std::io::Error;

    fn send(&mut self, packet: &session::Packet) -> std::io::Result<()> {
        let c = bounded(&mut self.out, Buffer::from(packet.bytes()))?;
        c.status.map_err(std::io::Error::other)?;
        if c.actual_len != packet.bytes().len() {
            return Err(std::io::Error::other(format!(
                "short OUT: {} of {} bytes",
                c.actual_len,
                packet.bytes().len()
            )));
        }
        Ok(())
    }

    fn receive(&mut self) -> std::io::Result<Vec<u8>> {
        // nusb wants IN lengths in whole packets; the FX2 answers with one short packet.
        let len = self.inp.max_packet_size();
        let c = bounded(&mut self.inp, Buffer::new(len))?;
        c.status.map_err(|e| {
            if e == nusb::transfer::TransferError::Stall {
                std::io::Error::other(
                    "EP 0x81 stalled: the FX2 message engine is stuck (fx2-firmware.md §5.1); power-cycle the scanner and reload the firmware",
                )
            } else {
                std::io::Error::other(e)
            }
        })?;
        let n = c.actual_len;
        let mut v = c.buffer.into_vec();
        v.truncate(n);
        Ok(v)
    }
}

impl eeprom::Bus for NusbControl<'_> {
    type Error = nusb::transfer::TransferError;

    fn select(&mut self, request: u8, value: u16, index: u16) -> Result<(), Self::Error> {
        use nusb::transfer::{ControlOut, ControlType, Recipient};
        self.interface
            .control_out(
                ControlOut {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Device,
                    request,
                    value,
                    index,
                    data: &[],
                },
                TRANSFER_TIMEOUT,
            )
            .wait()
    }

    fn read(
        &mut self,
        request: u8,
        value: u16,
        index: u16,
        len: u16,
    ) -> Result<Vec<u8>, Self::Error> {
        use nusb::transfer::{ControlIn, ControlType, Recipient};
        self.interface
            .control_in(
                ControlIn {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Device,
                    request,
                    value,
                    index,
                    length: len,
                },
                TRANSFER_TIMEOUT,
            )
            .wait()
    }
}

/// [`Control`] over an nusb interface. Windows only allows control transfers through a
/// claimed interface (WinUSB), so this goes through `Interface` on every OS.
struct NusbControl<'a> {
    interface: &'a nusb::Interface,
}

impl Control for NusbControl<'_> {
    type Error = nusb::transfer::TransferError;

    fn vendor_out(&mut self, request: u8, value: u16, data: &[u8]) -> Result<(), Self::Error> {
        use nusb::transfer::{ControlOut, ControlType, Recipient};
        self.interface
            .control_out(
                ControlOut {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Device,
                    request,
                    value,
                    index: 0,
                    data,
                },
                TRANSFER_TIMEOUT,
            )
            .wait()
    }

    fn vendor_in(&mut self, request: u8, value: u16, len: u16) -> Result<Vec<u8>, Self::Error> {
        use nusb::transfer::{ControlIn, ControlType, Recipient};
        self.interface
            .control_in(
                ControlIn {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Device,
                    request,
                    value,
                    index: 0,
                    length: len,
                },
                TRANSFER_TIMEOUT,
            )
            .wait()
    }
}
