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
    /// Print our stage-1 loader as Intel HEX (for the emulator and review).
    #[command(hide = true)]
    Stage1Hex,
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
        Command::DarkRead {
            lines,
            out,
            dry_run,
        } => dark_read(lines as usize, out.as_deref(), dry_run),
        Command::DarkCal { out, dry_run } => dark_cal(out.as_deref(), dry_run),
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

    // Enter on stdin stops the loop cleanly (Ctrl-C would end the process without the lamp off).
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut line = String::new();
            // EOF (no console, e.g. stdin from /dev/null) reads 0 bytes and must not stop the loop.
            if matches!(std::io::stdin().read_line(&mut line), Ok(n) if n > 0) {
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        });
    }
    println!(
        "lamp test, {seconds} s; press Enter to stop early (do not use Ctrl-C: it would skip the lamp off)"
    );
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
        bail!("stopped early: {why}");
    }
    Ok(())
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
        bail!("stopped early: {why}");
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
            "Image data: bulk IN on EP {:#04x} only, transfers of {} bytes, {} queued; calibration line = {} px (FPGA reg 4 = {}, reg 5 = 2062) x {} channels x 16 bit = {} bytes.",
            cap::EP_DATA,
            cap::TRANSFER_BYTES,
            cap::QUEUE_DEPTH,
            dc::CAL_PIXELS,
            dc::CAL_FIRST_PIXEL,
            cap::CHANNELS,
            dc::CAL_LINE_BYTES
        );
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
    let result = dc::run(&mut ch, &mut data, print_step, print_tick, progress);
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
        line(format!("stopped early: {why}"));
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
        bail!("stopped early: {why}");
    }
    if !o.search.converged() {
        bail!(
            "the offset search did not converge in {} passes",
            dc::MAX_PASSES
        );
    }
    Ok(())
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
