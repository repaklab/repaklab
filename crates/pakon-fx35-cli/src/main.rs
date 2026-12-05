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
