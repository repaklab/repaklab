//! Jobs: the hardware-proven session sequences of the CLI as synchronous functions over one
//! claimed scanner, reporting through [`Event`]s and cancelled through a [`StopToken`]
//! (docs/design/gui.md §2.3-2.4). Feature `usb`.
//!
//! Each job runs on the caller's thread and calls the same `session` functions the CLI called
//! before, with the same arguments and in the same order: no new packets, no changed sequence.
//! The stop token only feeds the session's own `stop` callback, so a stop request always ends
//! in that session's clean stop path (scan: EP6 cancelled, acquire off, LEDs off confirmed by
//! 0x83 bit 4, ResetFifos, motor stop, front LED). All session calls for one device must run on
//! one thread: the lamp fault latch is per thread (`session::lamp`).

use std::cell::RefCell;
use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::colour::NegMatrix;
use crate::eeprom;
use crate::ids::DeviceState;
use crate::ihex::{Image, Record, parse_records};
use crate::loader::{self, Started};
use crate::pack::{self, scan::ScanPack};
use crate::roll;
use crate::session::capture::DataChannel;
use crate::session::lamp::{self, Condition, LampReading, Tick};
use crate::session::mode::{FilmType, Mode, Resolution};
use crate::session::{Channel, Model, Step, advance, darkcal, dxdiag, ledcal, scan};
use crate::usb;

pub mod activity;

type Source = Box<dyn std::error::Error + Send + Sync>;

/// A stop request shared between the thread running a job and whoever may ask it to stop (the
/// CLI's Enter/Ctrl-C handlers, the GUI's Stop button). Setting it never blocks; the job sees
/// it at its session's next stop check and takes that session's clean stop path.
#[derive(Debug, Clone, Default)]
pub struct StopToken(Arc<AtomicBool>);

impl StopToken {
    pub fn new() -> StopToken {
        StopToken::default()
    }
    /// Request the stop. Returns `true` if this call set it (it was not requested before).
    pub fn request(&self) -> bool {
        !self.0.swap(true, Ordering::SeqCst)
    }
    pub fn is_requested(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
    /// Clear a request (between jobs only).
    pub fn clear(&self) {
        self.0.store(false, Ordering::SeqCst)
    }
}

/// Where a calibration is (owned copies of the session's progress reports).
#[derive(Debug, Clone)]
pub enum Phase {
    /// The guide-threshold step finished (applied or skipped).
    Guide(dxdiag::Guide),
    /// Lamp temperature ready after this many ticks.
    LampReady { ticks: u64 },
    /// One dark-offset search pass.
    DarkOffset(darkcal::Pass),
    /// A fixed-pattern dark pass done.
    FixedPattern { n: usize, lines: usize },
    /// One LED current-search pass.
    Current(ledcal::CurrentPass),
    /// One duty-cycle pass.
    Duty(ledcal::DutyPass),
    /// A duty round ended short of light on `flags` (bit 0 = R): new currents and gains.
    Bump {
        flags: u8,
        currents: [u32; 3],
        gains: [u32; 3],
    },
    /// The bright fixed-pattern pass done.
    Bright,
}

impl Phase {
    fn of(p: ledcal::Progress) -> Phase {
        use ledcal::Progress as P;
        match p {
            P::Guide(g) => Phase::Guide(g.clone()),
            P::Ready(ticks) => Phase::LampReady { ticks },
            P::Dark(darkcal::Progress::Pass(p)) => Phase::DarkOffset(*p),
            P::Dark(darkcal::Progress::FixedPattern { n, lines }) => {
                Phase::FixedPattern { n, lines }
            }
            P::Current(p) => Phase::Current(p.clone()),
            P::Duty(p) => Phase::Duty(p.clone()),
            P::Bump {
                flags,
                currents,
                gains,
            } => Phase::Bump {
                flags,
                currents,
                gains,
            },
            P::Bright => Phase::Bright,
        }
    }
}

/// The corrections are done and the motor is about to start: everything a live preview needs
/// to correct, register and render the lines that follow.
#[derive(Debug, Clone)]
pub struct ScanStart {
    pub mode: Mode,
    /// Scan pixels per line (P).
    pub pixels: usize,
    /// G lines lag R by `stagger`, B by `2 × stagger`.
    pub stagger: usize,
    /// Scan on-times R/G/B (film duties), positive film's open-gate on-times, motor speed.
    pub on_times: [u16; 3],
    pub open_gate: Option<[u16; 3]>,
    pub speed: u16,
    pub tables: Arc<scan::Tables>,
    pub matrix: NegMatrix,
}

/// What a job reports while it runs. Delivered on the job's thread; a sink must not block.
#[derive(Debug, Clone)]
pub enum Event {
    /// One command transaction (request, raw reply, interpretation).
    Step(Step),
    /// One poll tick of the session (lamp status, temperatures, interrupts, conditions).
    Tick(Tick),
    /// Reading copy `copy` of `eeprom::COPIES` (read-only).
    Eeprom { copy: usize },
    /// The firmware load starts: the known image `name` into this device.
    FirmwareLoading {
        name: &'static str,
        vid: u16,
        pid: u16,
        bcd_device: u16,
    },
    FirmwareProgress { done: usize, total: usize },
    /// The last transfer (8051 release) was sent; `unconfirmed` holds its error if it was not
    /// acknowledged (the firmware may have started anyway).
    FirmwareStarted { unconfirmed: Option<String> },
    Phase(Phase),
    ScanStarted(ScanStart),
    /// Data flow status, every poll tick of the scan.
    ScanProgress(scan::Status),
    /// One line of a job's result summary (for a scan: the lines of scan.toml's [log]).
    Note(String),
    Warning(String),
    /// Raw strip lines for a live preview (only when [`scan_to_dir_live`] was asked for them).
    Lines(LineBlock),
    /// One PicL 0x90 reply (the DX event queue, data bytes) read during the scan, in order: the
    /// same replies, in the same order, that end up in scan.toml's [dx] (`session::dx::read` decodes
    /// them). A copy for display; reading them changes nothing in what is sent or stored.
    Dx(Vec<u8>),
    /// Cut strips: the transport runs and waits for strip `index` (from 1): "feed the next
    /// strip or press Done".
    StripWaiting { index: usize },
    /// Cut strips: strip `index` was scanned (`stored` lines, into `strip_NN/strip.raw`) and its
    /// own stop path ran (LEDs off, motor stopped).
    StripScanned {
        index: usize,
        stored: usize,
        end: scan::End,
    },
    /// Hot start: the warm state was kept, used or ended.
    Warm(WarmChange),
}

/// Lines per [`Event::Lines`] block (design §2.6).
pub const LINES_PER_BLOCK: usize = 64;

/// Up to [`LINES_PER_BLOCK`] stored strip lines, exactly as written to strip.raw (u16 samples,
/// `pixels × 3` per line). A copy: dropping it never affects strip.raw.
#[derive(Debug, Clone)]
pub struct LineBlock {
    /// Index of the first line in strip.raw.
    pub first: usize,
    pub data: Arc<[u16]>,
}

/// A job's failure, in the classes a UI must treat differently. The text is the session's own.
#[derive(Debug, thiserror::Error)]
pub enum JobError {
    /// Refused before anything was sent (mode not supported, wrong model, no device waiting).
    #[error(transparent)]
    Refused(Source),
    /// Failed; the session's clean-up / stop path ran and succeeded.
    #[error(transparent)]
    Failed(Source),
    /// The stop path itself failed (LEDs not confirmed off, motor stop failed): the UI must
    /// say "check that the LEDs are dark and the motor stopped, power-cycle the scanner".
    #[error(transparent)]
    StopFailed(Source),
    #[error(transparent)]
    Usb(#[from] usb::UsbError),
    /// A file could not be created, written or read (output files are created before any USB
    /// traffic, so a refusal there sends nothing).
    #[error("{what}")]
    File {
        what: String,
        #[source]
        source: Source,
    },
}

fn file_err(what: String) -> impl FnOnce(std::io::Error) -> JobError {
    move |e| JobError::File {
        what,
        source: Box::new(e),
    }
}

/// One claimed, loaded scanner (0F05:F135) with its EP1 command pipe, and what the jobs learned
/// about it so far.
pub struct Connected {
    backend: Backend,
    /// The calibration EEPROM's per-unit values, once [`read_unit`] ran.
    pub unit: Option<scan::Unit>,
    /// The model PicM answered as, once a job ran the init or the lamp-off.
    pub model: Option<Model>,
    /// Hot start: the warm state a roll left (LEDs lit, corrections kept), see [`Warm`].
    warm: Option<Warm>,
    /// Longest idle time of the warm state ([`WARM_IDLE`]; tests set it shorter).
    pub warm_idle: Duration,
}

/// The user's bound on the warm state (decision 2026-12-10): at most 5 minutes idle, then the
/// LEDs go off (confirmed by 0x83 bit 4) and the next scan recalibrates.
pub const WARM_IDLE: Duration = Duration::from_secs(5 * 60);

/// TLB's `DarkPointCorrectIntervalMinutes` default (CiConfigScan constructor 10011fd0, +0x38 =
/// 60; not read from the registry): corrections older than this are re-run before a scan. A hot
/// start is refused once the corrections are this old, however often rolls follow each other.
pub const CORRECTION_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// The warm state between rolls (docs/design/session.md §11.12): LEDs lit at the last roll's
/// scan on-times, motor stopped, acquire off, and that roll's corrections kept for the next roll
/// of the same mode. Held only by a [`Connected`]; ended by [`end_warm`] (LEDs off confirmed).
#[derive(Debug, Clone)]
pub struct Warm {
    pub mode: Mode,
    /// The IR lane was on ([`scan::Limits::ir`] as the roll ran it).
    pub ir: bool,
    cal: Box<ledcal::Outcome>,
    /// When the corrections were made (bounded by [`CORRECTION_INTERVAL`]).
    pub corrected: Instant,
    /// When the warm hold began (bounded by [`Connected::warm_idle`]).
    pub since: Instant,
}

/// What a status display shows of the warm state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WarmInfo {
    pub mode: Mode,
    pub ir: bool,
    /// Time left before the LEDs go off.
    pub left: Duration,
    /// Age of the corrections.
    pub age: Duration,
}

/// Warm-state changes, reported as [`Event::Warm`].
#[derive(Debug, Clone, PartialEq)]
pub enum WarmChange {
    /// The roll ended cleanly; the LEDs stay lit with the corrections kept for at most `idle`.
    Kept { idle: Duration },
    /// This scan starts hot: no init, no corrections (they are `age` old).
    HotStart { age: Duration },
    /// The warm state ended: `why`; LEDs off confirmed by 0x83 bit 4 (`confirmed`), or the
    /// lamp-off failed (the error is in `why`).
    Ended { why: String, confirmed: bool },
    /// The roll ended with the full stop path (LEDs off confirmed, motor stopped): no warm
    /// state (not asked for, or not a clean end).
    Cold,
}

impl Connected {
    /// The warm state, for a display (`None` when cold).
    pub fn warm_info(&self) -> Option<WarmInfo> {
        self.warm.as_ref().map(|w| WarmInfo {
            mode: w.mode,
            ir: w.ir,
            left: self.warm_idle.saturating_sub(w.since.elapsed()),
            age: w.corrected.elapsed(),
        })
    }
    /// True while the LEDs are held lit between rolls.
    pub fn is_warm(&self) -> bool {
        self.warm.is_some()
    }
}

impl Drop for Connected {
    /// The backstop of the warm state: a connection never goes away with the LEDs held lit
    /// (callers end it themselves first, to report it; this runs when they could not).
    fn drop(&mut self) {
        if self.warm.is_some() {
            let _ = end_warm(self, "connection closed", &mut |_| {});
        }
    }
}

/// What a [`Connected`] talks to: the claimed scanner, or (feature `sim`, constructed only by
/// [`open_sim`]) the simulator.
enum Backend {
    Usb {
        // Declared first: dropped before the link.
        ch: usb::UsbChannel,
        link: usb::Link,
    },
    #[cfg(feature = "sim")]
    Sim(crate::session::sim::Sim),
}

/// Open the one loaded scanner and its command pipe (no USB traffic beyond opening and claiming
/// interface 0).
pub fn open_loaded() -> Result<Connected, JobError> {
    let (link, ch) = usb::open_command_channel()?;
    Ok(Connected {
        backend: Backend::Usb { ch, link },
        unit: None,
        model: None,
        warm: None,
        warm_idle: WARM_IDLE,
    })
}

/// A [`Connected`] backed by the simulated scanner: every job runs its real session code
/// against it (feature `sim`; nothing here can select it for a real device).
#[cfg(feature = "sim")]
pub fn open_sim(sim: crate::session::sim::Sim) -> Connected {
    Connected {
        backend: Backend::Sim(sim),
        unit: None,
        model: None,
        warm: None,
        warm_idle: WARM_IDLE,
    }
}

/// Read the calibration EEPROM (read-only: vendor A4 select + A9 IN, as `eeprom-backup`) and
/// keep the unit's values (first CRC-good copy of each section).
pub fn read_unit(c: &mut Connected, ev: &mut dyn FnMut(Event)) -> Result<scan::Unit, JobError> {
    let copies = match &c.backend {
        Backend::Usb { link, .. } => eeprom::read_all(&mut link.control(), |i| ev(Event::Eeprom { copy: i }))
            .map_err(|e| JobError::Failed(Box::new(e)))?,
        #[cfg(feature = "sim")]
        Backend::Sim(s) => eeprom::read_all(&mut s.bus(), |i| ev(Event::Eeprom { copy: i }))
            .map_err(|e| JobError::Failed(Box::new(e)))?,
    };
    let unit = scan::Unit::from_copies(&copies).map_err(|e| JobError::Failed(e.into()))?;
    c.unit = Some(unit);
    Ok(unit)
}

fn unit_of(c: &mut Connected, ev: &mut dyn FnMut(Event)) -> Result<scan::Unit, JobError> {
    match c.unit {
        Some(u) => Ok(u),
        None => read_unit(c, ev),
    }
}

/// How long [`load_firmware`] waits for 0F05:F135 after the start. Pakon7 stays disconnected
/// about 3 s (emulator), then the host enumerates it.
pub const ARRIVAL_TIMEOUT: Duration = Duration::from_secs(15);

/// A completed firmware load.
#[derive(Debug, Clone)]
pub struct FirmwareLoaded {
    pub name: &'static str,
    /// 0F05:F135 appeared this long after the start.
    pub after: Duration,
    pub bcd_device: u16,
    /// Its bound driver (on Windows it needs its own WinUSB binding).
    pub driver: Option<String>,
}

/// [`load_firmware`] from a .hex file (only known images are accepted).
pub fn load_firmware_file(
    path: &Path,
    verify: bool,
    ev: &mut dyn FnMut(Event),
) -> Result<FirmwareLoaded, JobError> {
    let text = std::fs::read_to_string(path).map_err(file_err(format!("reading {}", path.display())))?;
    let parsing = |e| JobError::File {
        what: format!("parsing {}", path.display()),
        source: Box::new(e),
    };
    let image = Image::parse(&text).map_err(parsing)?;
    let records = parse_records(&text).map_err(parsing)?;
    load_firmware(&image, &records, verify, ev)
}

/// [`load_firmware`] of our own firmware, embedded in the library (`firmware::OWN`, the release
/// image; docs/design/firmware.md, bring-up HW-1..6 passed 2026-12-09). The default load.
pub fn load_firmware_own(verify: bool, ev: &mut dyn FnMut(Event)) -> Result<FirmwareLoaded, JobError> {
    let text = crate::firmware::OWN;
    let parsing = |e| JobError::File {
        what: "parsing the embedded firmware".into(),
        source: Box::new(e),
    };
    let image = Image::parse(text).map_err(parsing)?;
    let records = parse_records(text).map_err(parsing)?;
    load_firmware(&image, &records, verify, ev)
}

/// Load firmware into the one scanner waiting for it (0F05:F235), into RAM only, as the original
/// loader does (docs/design/loader.md): select the image for its board, the load plan, execute,
/// then watch for 0F05:F135 for at most [`ARRIVAL_TIMEOUT`].
pub fn load_firmware(
    image: &Image,
    records: &[Record],
    verify: bool,
    ev: &mut dyn FnMut(Event),
) -> Result<FirmwareLoaded, JobError> {
    let plan = loader::plan(records, verify);
    let waiting: Vec<_> = usb::enumerate()?
        .into_iter()
        .filter(|d| {
            matches!(
                d.state,
                Some(DeviceState::Unloaded { .. } | DeviceState::BlankFx2)
            ) || (d.vid, d.pid) == (0x0547, 0x1002)
        })
        .collect();
    let info = match waiting.as_slice() {
        [one] => one,
        [] => {
            return Err(JobError::Refused(
                "no scanner waiting for firmware (run `pakon-fx35 list`)".into(),
            ));
        }
        _ => {
            return Err(JobError::Refused(
                "more than one scanner waiting for firmware; connect only one".into(),
            ));
        }
    };
    let known = loader::select(info.vid, info.pid, info.bcd_device, image)
        .map_err(|e| JobError::Refused(Box::new(e)))?;
    ev(Event::FirmwareLoading {
        name: known.name,
        vid: info.vid,
        pid: info.pid,
        bcd_device: info.bcd_device,
    });
    let link = info.open()?;
    let total = plan.steps.len();
    let started = loader::execute(&plan, &mut link.control(), |i| {
        ev(Event::FirmwareProgress { done: i + 1, total })
    });
    drop(link);
    let unconfirmed = match started.map_err(|e| JobError::Failed(Box::new(e)))? {
        Started::Acknowledged => None,
        Started::Unconfirmed(e) => Some(e.to_string()),
    };
    ev(Event::FirmwareStarted { unconfirmed });
    let t0 = Instant::now();
    while t0.elapsed() < ARRIVAL_TIMEOUT {
        std::thread::sleep(Duration::from_millis(250));
        let arrived = usb::enumerate()?
            .into_iter()
            .find(|d| (d.vid, d.pid) == loader::ARRIVAL);
        if let Some(d) = arrived {
            return Ok(FirmwareLoaded {
                name: known.name,
                after: t0.elapsed(),
                bcd_device: d.bcd_device,
                driver: d.driver,
            });
        }
    }
    Err(JobError::Failed(
        format!(
            "0f05:f135 did not appear within {} s",
            ARRIVAL_TIMEOUT.as_secs()
        )
        .into(),
    ))
}

/// A completed lamp-off.
#[derive(Debug, Clone, Copy)]
pub struct LampOff {
    pub model: Model,
    /// The 0x83 read at which bit 4 (all LED currents zero) was set.
    pub reads: u32,
}

/// `lamp-off`: the PicM ping for the model, then the lamp-off writes confirmed by 0x83 bit 4
/// (`session::lamp::off_only`, nothing else is sent).
pub fn lamp_off(c: &mut Connected, ev: &mut dyn FnMut(Event)) -> Result<LampOff, JobError> {
    let r = match &mut c.backend {
        Backend::Usb { ch, .. } => lamp_off_core(ch, ev)?,
        #[cfg(feature = "sim")]
        Backend::Sim(s) => lamp_off_core(&mut s.channel(), ev)?,
    };
    c.model = Some(r.model);
    if c.warm.take().is_some() {
        ev(Event::Warm(WarmChange::Ended {
            why: "lamp off requested".into(),
            confirmed: true,
        }));
    }
    Ok(r)
}

fn lamp_off_core<C: Channel>(ch: &mut C, ev: &mut dyn FnMut(Event)) -> Result<LampOff, JobError>
where
    C::Error: Send + Sync,
{
    match lamp::off_only(ch, |s| ev(Event::Step(s.clone()))) {
        Ok((model, reads)) => Ok(LampOff { model, reads }),
        Err(e @ lamp::CmdError::Off(_)) => Err(JobError::StopFailed(Box::new(e))),
        Err(e) => Err(JobError::Failed(Box::new(e))),
    }
}

/// `advance`: run the film transport forward for `ms` (Kodak's Advance Film, eject after a scan;
/// `session::advance`), ending early on `stop`; the motor stop is sent on every path.
pub fn advance_film(
    c: &mut Connected,
    ms: u32,
    stop: &StopToken,
    ev: &mut dyn FnMut(Event),
) -> Result<advance::Advanced, JobError> {
    let mut report = |s: &Step| ev(Event::Step(s.clone()));
    let flag = || stop.is_requested();
    let r = match &mut c.backend {
        Backend::Usb { ch, .. } => advance_core(ch, ms, flag, &mut report),
        #[cfg(feature = "sim")]
        Backend::Sim(s) => advance_core(&mut s.channel(), ms, flag, &mut report),
    }?;
    c.model = Some(r.model);
    Ok(r)
}

fn advance_core<C: Channel>(
    ch: &mut C,
    ms: u32,
    stop: impl FnMut() -> bool,
    report: &mut impl FnMut(&Step),
) -> Result<advance::Advanced, JobError>
where
    C::Error: Send + Sync,
{
    match advance::advance(ch, ms, stop, report) {
        Ok(a) => Ok(a),
        Err(e @ advance::AdvanceError::Stop(..)) => Err(JobError::StopFailed(Box::new(e))),
        Err(e) => Err(JobError::Failed(Box::new(e))),
    }
}

/// The scan's stop path without its session (`session::scan::emergency_stop`: acquire off, LEDs
/// off confirmed by 0x83 bit 4, ResetFifos, motor stop, and with `scanning` the front LED), for
/// after a job unwound. Needs the model (known once `connect`/any job ran).
pub fn emergency_stop(
    c: &mut Connected,
    scanning: bool,
    ev: &mut dyn FnMut(Event),
) -> Result<(), JobError> {
    // The emergency stop switches the LEDs off: no warm state survives it.
    c.warm = None;
    let Some(model) = c.model else {
        return Err(JobError::Refused("the model is not known (nothing was initialised)".into()));
    };
    let mut report = |s: &Step| ev(Event::Step(s.clone()));
    let r = match &mut c.backend {
        Backend::Usb { ch, .. } => scan::emergency_stop(ch, model, scanning, &mut report),
        #[cfg(feature = "sim")]
        Backend::Sim(s) => scan::emergency_stop(&mut s.channel(), model, scanning, &mut report),
    };
    r.map_err(|e| JobError::StopFailed(e.into()))
}

/// The idle status of a connected scanner, from one poll tick.
#[derive(Debug, Clone)]
pub struct DeviceStatus {
    pub fx2_status: u8,
    pub lamp: LampReading,
    /// 0x83 bit 4 (all LED currents zero): the PIC's own word that the LEDs are off.
    pub leds_off_confirmed: bool,
    /// What TLB would act on this pass (warnings and faults).
    pub conditions: Vec<Condition>,
    /// `session::lamp::pic_fault_latched()` (this thread's latch).
    pub fault_latched: Option<String>,
    /// Hot start: the warm state (LEDs held lit between rolls), from [`poll_warm`].
    pub warm: Option<WarmInfo>,
}

/// One poll tick (`session::lamp::poll_tick`: the same reads and acknowledges as every
/// session's poll tick). Refused until a job has learned the model.
pub fn poll(c: &mut Connected, n: u64) -> Result<DeviceStatus, JobError> {
    let Some(model) = c.model else {
        return Err(JobError::Refused(
            "the model is not known yet (no init or lamp-off has run)".into(),
        ));
    };
    let t = match &mut c.backend {
        Backend::Usb { ch, .. } => lamp::poll_tick(ch, model, n, |_| {}).map_err(|e| JobError::Failed(Box::new(e)))?,
        #[cfg(feature = "sim")]
        Backend::Sim(s) => {
            lamp::poll_tick(&mut s.channel(), model, n, |_| {}).map_err(|e| JobError::Failed(Box::new(e)))?
        }
    };
    Ok(status_of(&t))
}

fn status_of(t: &Tick) -> DeviceStatus {
    DeviceStatus {
        fx2_status: t.fx2_status,
        lamp: t.reading,
        leds_off_confirmed: t.reading.status & lamp::LAMP_STATUS_CURRENTS_ZERO != 0,
        conditions: t.conditions.clone(),
        fault_latched: lamp::pic_fault_latched(),
        warm: None,
    }
}

/// End the warm state, if any: the lamp-off routine (0x81 currents 0, 0x82 on-times 0, 0x80 =
/// 0, then 0x83 until bit 4), reported as [`WarmChange::Ended`]. A no-op when cold. The motor
/// is already stopped (the roll's stop path). Err = the LEDs were not confirmed off.
pub fn end_warm(c: &mut Connected, why: &str, ev: &mut dyn FnMut(Event)) -> Result<(), JobError> {
    if c.warm.take().is_none() {
        return Ok(());
    }
    let Some(model) = c.model else {
        return Err(JobError::StopFailed("warm state without a known model".into()));
    };
    let mut report = |s: &Step| ev(Event::Step(s.clone()));
    let r = match &mut c.backend {
        Backend::Usb { ch, .. } => lamp::switch_off(ch, model, &mut report).map_err(|e| e.to_string()),
        #[cfg(feature = "sim")]
        Backend::Sim(s) => lamp::switch_off(&mut s.channel(), model, &mut report).map_err(|e| e.to_string()),
    };
    match r {
        Ok(_) => {
            ev(Event::Warm(WarmChange::Ended {
                why: why.into(),
                confirmed: true,
            }));
            Ok(())
        }
        Err(e) => {
            ev(Event::Warm(WarmChange::Ended {
                why: format!("{why}; LEDS NOT CONFIRMED OFF: {e}"),
                confirmed: false,
            }));
            Err(JobError::StopFailed(
                format!("ending the warm state: LEDS NOT CONFIRMED OFF: {e}; power-cycle the scanner").into(),
            ))
        }
    }
}

/// [`poll`] that also keeps the warm state bounded: with the LEDs held lit, a tick with a fault
/// (TLB's fault mask, PicL's lamp temperature flag: [`scan::tick_fault`]), the idle limit
/// ([`Connected::warm_idle`]) or the corrections' age ([`CORRECTION_INTERVAL`]) ends it
/// ([`end_warm`]); a failed tick ends it too, before the error is returned. The status carries
/// what is left of it.
pub fn poll_warm(c: &mut Connected, n: u64, ev: &mut dyn FnMut(Event)) -> Result<DeviceStatus, JobError> {
    let t = match &mut c.backend {
        Backend::Usb { ch, .. } => c.model.map(|m| {
            lamp::poll_tick(ch, m, n, |_| {})
                .map(|t| (m, t))
                .map_err(|e| e.to_string())
        }),
        #[cfg(feature = "sim")]
        Backend::Sim(s) => c.model.map(|m| {
            lamp::poll_tick(&mut s.channel(), m, n, |_| {})
                .map(|t| (m, t))
                .map_err(|e| e.to_string())
        }),
    };
    let (model, t) = match t {
        None => {
            return Err(JobError::Refused(
                "the model is not known yet (no init or lamp-off has run)".into(),
            ));
        }
        Some(Err(e)) => {
            let _ = end_warm(c, "poll tick failed", ev);
            return Err(JobError::Failed(e.into()));
        }
        Some(Ok(x)) => x,
    };
    if let Some(w) = &c.warm {
        let why = if let Some(f) = scan::tick_fault(model, &t) {
            Some(f)
        } else if w.since.elapsed() >= c.warm_idle {
            Some(format!("idle for {} s", c.warm_idle.as_secs()))
        } else if w.corrected.elapsed() >= CORRECTION_INTERVAL {
            Some("corrections older than 60 min (Kodak's interval)".into())
        } else {
            None
        };
        if let Some(why) = why {
            end_warm(c, &why, ev)?;
        }
    }
    let mut st = status_of(&t);
    st.warm = c.warm_info();
    Ok(st)
}

/// The LED calibration (`led-cal`) at the entry of `res` with the unit's EEPROM values
/// (`session::ledcal::run_at`: stage-2 init, guide step, lamp-ready wait, dark calibration,
/// current search, duty rounds, bright pass; LEDs off and the clean-up on every path). The
/// outcome carries `stopped` / `failed` / `converged` as the session reports them.
pub fn calibrate(
    c: &mut Connected,
    res: Resolution,
    stop: &StopToken,
    ev: &mut dyn FnMut(Event),
) -> Result<ledcal::Outcome, JobError> {
    end_warm(c, "LED calibration requested", ev)?;
    let unit = unit_of(c, ev)?;
    let entry = unit
        .entry_at(res)
        .map_err(|e| JobError::Refused(e.into()))?;
    let o = match &mut c.backend {
        Backend::Usb { ch, link } => {
            let mut data = link.data()?;
            calibrate_core(ch, &mut data, entry, stop, ev)?
        }
        #[cfg(feature = "sim")]
        Backend::Sim(s) => calibrate_core(&mut s.channel(), &mut s.data(), entry, stop, ev)?,
    };
    c.model = Some(o.model());
    Ok(o)
}

fn calibrate_core<C: Channel, D: DataChannel>(
    ch: &mut C,
    data: &mut D,
    entry: darkcal::Entry,
    stop: &StopToken,
    ev: &mut dyn FnMut(Event),
) -> Result<ledcal::Outcome, JobError>
where
    C::Error: Send + Sync,
    D::Error: Send + Sync,
{
    let ev = RefCell::new(ev);
    let emit = |e: Event| (ev.borrow_mut())(e);
    ledcal::run_at(
        ch,
        data,
        entry,
        |s| emit(Event::Step(s.clone())),
        |t| emit(Event::Tick(t.clone())),
        |p| emit(Event::Phase(Phase::of(p))),
        || stop.is_requested(),
    )
    .map_err(|e| match e {
        ledcal::LedError::LedOff { .. } | ledcal::LedError::Cleanup { .. } => {
            JobError::StopFailed(Box::new(e))
        }
        e => JobError::Failed(Box::new(e)),
    })
}

/// What a scan needs besides the device.
#[derive(Debug, Clone, Copy)]
pub struct ScanOpts {
    pub mode: Mode,
    pub limits: scan::Limits,
}

/// The IR plane of every stored line of an IR scan (Base 4), u16 LE, P samples per line, exactly
/// as received (strip.raw holds the same lines' R, G, B part).
pub const IR_FILE: &str = "strip-ir.raw";

/// The output files of a scan, created (`create_new`: never overwritten) before any USB access.
pub struct ScanFiles {
    dir: PathBuf,
    /// `None` for cut strips (each strip's files are created in its own folder) and packed rolls.
    raw: Option<File>,
    /// `None` for packed rolls.
    meta: Option<File>,
    png: Option<File>,
    /// A packed roll (`dir` ends with `.fx35`): the archive being written, shared so the job can
    /// finish it after the scan (activity log). docs/design/session.md §11.13.
    pack: Option<Arc<Mutex<ScanPack>>>,
    /// Cut strips (packed rolls; a folder knows it from `raw`).
    cut: bool,
}

fn create_new(dir: &Path, name: &str) -> Result<File, JobError> {
    let p = dir.join(name);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&p)
        .map_err(file_err(format!(
            "creating {} (existing files are never overwritten)",
            p.display()
        )))
}

impl ScanFiles {
    /// Create `dir` if missing and strip.raw, scan.toml and strip.png in it.
    pub fn create(dir: &Path) -> Result<ScanFiles, JobError> {
        Self::create_for(dir, false)
    }
    /// [`Self::create`] for an uncut roll; with `cut` (cut strips) only scan.toml: the strips'
    /// own folders and files are created as each strip arrives.
    ///
    /// A `dir` ending with `.fx35` makes a packed roll instead ([`crate::pack`]): the archive is
    /// created (never overwritten; its parent folder created if missing) and written as the scan
    /// goes, no working folder; no strip.png.
    pub fn create_for(dir: &Path, cut: bool) -> Result<ScanFiles, JobError> {
        if pack::is_pack_path(dir) {
            if let Some(p) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(p).map_err(file_err(format!("creating {}", p.display())))?;
            }
            let p = ScanPack::create(dir).map_err(file_err(format!("creating {} (existing files are never overwritten)", dir.display())))?;
            return Ok(Self::packed(dir, p, cut));
        }
        std::fs::create_dir_all(dir).map_err(file_err(format!("creating {}", dir.display())))?;
        if cut {
            return Ok(ScanFiles {
                dir: dir.to_path_buf(),
                raw: None,
                meta: Some(create_new(dir, crate::meta::SCAN_FILE)?),
                png: None,
                pack: None,
                cut,
            });
        }
        Ok(ScanFiles {
            dir: dir.to_path_buf(),
            raw: Some(create_new(dir, "strip.raw")?),
            meta: Some(create_new(dir, crate::meta::SCAN_FILE)?),
            png: Some(create_new(dir, "strip.png")?),
            pack: None,
            cut,
        })
    }

    /// Scan more into the packed cut-strips roll `path`: the new strips go straight into it
    /// (`strip_NN` numbered on), see [`ScanPack::finish`].
    pub fn more_into(path: &Path) -> Result<ScanFiles, JobError> {
        let p = ScanPack::more(path).map_err(file_err(format!("opening {}", path.display())))?;
        Ok(Self::packed(path, p, true))
    }

    fn packed(dir: &Path, p: ScanPack, cut: bool) -> ScanFiles {
        ScanFiles {
            dir: dir.to_path_buf(),
            raw: None,
            meta: None,
            png: None,
            pack: Some(Arc::new(Mutex::new(p))),
            cut,
        }
    }
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

/// After a scan that ended without storing film: remove its folder, but only if it holds nothing
/// except files this scan creates (strip.raw, scan.toml, strip.png, negmatrix.txt, dx-raw.csv, the
/// dark_/bright_ tables) and strip.raw has no data. Anything else (a strip.raw with bytes, a file
/// or sub-folder we did not create) leaves the folder untouched. `Ok(true)` = removed.
///
/// A packed roll (`.fx35` file) is removed only when it holds no plane (`strip.raw.zst`), so a
/// scan more that stored nothing never removes the roll it was adding to.
pub fn discard_if_no_film(dir: &Path) -> std::io::Result<bool> {
    if pack::is_pack_path(dir) && dir.is_file() {
        // Not a valid archive (yet): created by the scan, nothing committed.
        let planes = pack::zip::Archive::open(dir).is_ok_and(|a| a.entries().iter().any(|e| e.name.ends_with("strip.raw.zst") || e.name.ends_with("strip.raw")));
        if planes {
            return Ok(false);
        }
        pack::forget(dir);
        std::fs::remove_file(dir)?;
        return Ok(true);
    }
    let ours = |n: &str| {
        matches!(
            n,
            "strip.raw"
                | IR_FILE
                | crate::meta::SCAN_FILE
                | "strip.png"
                | roll::NEG_MATRIX_FILE
                | crate::session::dxraw::FILE
                | roll::ROLL_FILE
                | activity::FILE
        )
            || ((n.starts_with("dark_") || n.starts_with("bright_") || n.starts_with("irlag_"))
                && (n.ends_with(".u16") || n.ends_with(".u32")))
    };
    let mut names = Vec::new();
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let n = e.file_name().to_string_lossy().into_owned();
        if !e.file_type()?.is_file() || !ours(&n) {
            return Ok(false);
        }
        if n == "strip.raw" && e.metadata()?.len() > 0 {
            return Ok(false);
        }
        names.push(e.path());
    }
    for p in names {
        std::fs::remove_file(p)?;
    }
    std::fs::remove_dir(dir)?;
    Ok(true)
}

/// A scan that ran and whose stop path and final probe succeeded.
#[derive(Debug, Clone)]
pub struct ScanDone {
    pub dir: PathBuf,
    pub model: Model,
    /// Why the data flow ended (the caller decides which ends are errors).
    pub end: scan::End,
    pub status: scan::Status,
    /// Enough lines and usable tables for the framing (`frames`) on `dir`.
    pub frameable: bool,
    /// Our own DX decode of the raw sensor trace (`crate::dxsoft`, searched levels), when the
    /// scan recorded one (`Limits::dx_raw`).
    pub dx_soft: Option<crate::dxsoft::Decoding>,
    /// Cut strips: strips scanned (folders `strip_01` ...); 0 for an uncut roll.
    pub strips: usize,
}

/// The note the scan writes for positive film.
pub const POSITIVE_NOTE: &str = "positive film: the quick-look picture and `frames` show linear transmission (ours); TLB's own positive colour path (PosMatrix, then Kodak's proprietary ColRev kernel) is not decoded and not reproduced";

/// The film scan (`scan`): `session::scan::run` with the unit's EEPROM values (stage-2 init,
/// corrections at the mode's entry, the scan, the stop path on every path, tick and probe),
/// strip.raw written through a 1 MiB buffer on this thread, then scan.toml (each log line also as
/// [`Event::Note`]), strip.png, the correction tables and negmatrix.txt. The framing is left to
/// the caller ([`ScanDone::frameable`]).
pub fn scan_to_dir(
    c: &mut Connected,
    files: ScanFiles,
    opts: &ScanOpts,
    stop: &StopToken,
    ev: &mut dyn FnMut(Event),
) -> Result<ScanDone, JobError> {
    let done = StopToken::new();
    scan_to_dir_ctl(c, files, opts, ScanCtl { live: false, stop, done: &done }, ev)
}

/// How a scan job is steered while it runs.
#[derive(Clone, Copy)]
pub struct ScanCtl<'a> {
    /// Also an [`Event::Lines`] block per 64 stored lines (the last one partial) for a live
    /// preview. The hand-off is a copy into `ev`, which must not block; strip.raw is written
    /// first and independently of what `ev` does with the blocks.
    pub live: bool,
    /// Stops at once (the clean stop path).
    pub stop: &'a StopToken,
    /// The cut-strips "Done" (used only with `opts.limits.strips`): ends the roll while the gate
    /// is empty, or after the strip in the gate (the clean stop path).
    pub done: &'a StopToken,
}

/// [`scan_to_dir`] with the live preview and the cut-strips "Done" token ([`ScanCtl`]). With
/// `opts.limits.strips` (`files` from [`ScanFiles::create_for`] with `cut` set) each strip that
/// stored film gets its own folder `strip_NN/` (NN from 01, feed order) holding a complete
/// single-strip scan (strip.raw, strip-ir.raw, scan.toml, strip.png, tables, negmatrix.txt,
/// dx-raw.csv); the roll folder gets scan.toml (mode and one [[strip]] per strip) and
/// roll.toml (the strip folders in feed order).
pub fn scan_to_dir_ctl(
    c: &mut Connected,
    files: ScanFiles,
    opts: &ScanOpts,
    ctl: ScanCtl,
    ev: &mut dyn FnMut(Event),
) -> Result<ScanDone, JobError> {
    // The roll's activity log (activity.txt): every event in plain words, as the GUI shows it.
    // A packed roll's log is kept in memory and stored in the archive when the job ends.
    let pack = files.pack.clone();
    let log = RefCell::new(match &pack {
        Some(_) => Some(activity::Log::memory(files.dir())),
        None => activity::Log::create(files.dir()).ok(),
    });
    let mut ev = |e: Event| {
        if let Some(l) = log.borrow_mut().as_mut() {
            l.event(&e);
        }
        ev(e)
    };
    let ev: &mut dyn FnMut(Event) = &mut ev;
    let r = scan_to_dir_hot(c, files, opts, ctl, ev);
    if let Err(e) = &r {
        ev(Event::Warning(format!("scan failed: {e}")));
    }
    if let Some(l) = log.borrow_mut().as_mut() {
        l.flush();
    }
    let Some(pack) = pack else { return r };
    // The packed roll: its roll files (kept by scan_core_live), the activity log, the commit.
    let text = log.borrow_mut().take().map(|l| l.into_text()).unwrap_or_default();
    let fin = Arc::try_unwrap(pack)
        .map_err(|_| "the packed roll is still in use".to_string())
        .and_then(|m| {
            let p = m.into_inner().unwrap_or_else(|e| e.into_inner());
            let path = p.path().to_path_buf();
            p.finish(&text).map_err(|e| format!("writing {}: {e}", path.display()))
        });
    match (r, fin) {
        (Ok(d), Ok(())) => Ok(d),
        (Ok(_), Err(e)) => Err(JobError::File { what: "finishing the packed roll".into(), source: e.into() }),
        (Err(e), _) => Err(e),
    }
}

/// [`scan_to_dir_ctl`] without the log: hot start from the warm state when it matches the
/// mode (same resolution, film colour and IR lane, corrections younger than
/// [`CORRECTION_INTERVAL`]), else the warm state (if any) is ended first and the full run
/// follows; afterwards the warm state the roll left ([`scan::Limits::keep_warm`]) is kept.
fn scan_to_dir_hot(
    c: &mut Connected,
    files: ScanFiles,
    opts: &ScanOpts,
    ctl: ScanCtl,
    ev: &mut dyn FnMut(Event),
) -> Result<ScanDone, JobError> {
    let unit = unit_of(c, ev)?;
    let ir = opts.mode.res.with_ir(opts.limits.ir);
    let fits = |w: &mut Warm| w.mode == opts.mode && w.ir == ir && w.corrected.elapsed() < CORRECTION_INTERVAL;
    let (from, corrected) = if let Some(w) = c.warm.take_if(fits) {
        ev(Event::Warm(WarmChange::HotStart {
            age: w.corrected.elapsed(),
        }));
        (ScanFrom::Warm { unit, cal: w.cal }, w.corrected)
    } else {
        if c.warm.is_some() {
            end_warm(c, "the next scan needs new corrections (other mode, or 60 min old)", ev)?;
        }
        (
            ScanFrom::Run {
                unit,
                mode: opts.mode,
            },
            Instant::now(),
        )
    };
    let mut kept = None;
    let r = match &mut c.backend {
        Backend::Usb { ch, link } => match link.data() {
            Ok(mut data) => scan_core_live(ch, &mut data, from, opts.limits, files, ctl, &mut kept, ev),
            Err(e) => Err(e.into()),
        },
        #[cfg(feature = "sim")]
        Backend::Sim(s) => scan_core_live(&mut s.channel(), &mut s.data(), from, opts.limits, files, ctl, &mut kept, ev),
    };
    if let Some(cal) = kept {
        // The roll left the LEDs lit: from here the warm state is bounded by `poll_warm`.
        c.model = Some(cal.model());
        c.warm = Some(Warm {
            mode: opts.mode,
            ir,
            cal,
            corrected,
            since: Instant::now(),
        });
        ev(Event::Warm(WarmChange::Kept { idle: c.warm_idle }));
        if let Err(e) = &r {
            // Files failed after a clean roll: do not hold the lamp for a failed job.
            let _ = end_warm(c, &format!("the scan's files failed: {e}"), ev);
        }
    }
    let done = r?;
    if c.warm.is_none() {
        ev(Event::Warm(WarmChange::Cold));
    }
    c.model = Some(done.model);
    Ok(done)
}

/// Batch scanning: the next roll folder in `batch` (created if missing): `roll_NN` with NN one
/// above the highest `roll_NN` there (from 01, two digits up to 99, then three), so rolls keep
/// their feed order and a roll that stored no film (its folder removed) leaves no gap.
pub fn next_roll_dir(batch: &Path) -> Result<PathBuf, JobError> {
    std::fs::create_dir_all(batch).map_err(file_err(format!("creating {}", batch.display())))?;
    let mut max = 0usize;
    for e in std::fs::read_dir(batch).map_err(file_err(format!("reading {}", batch.display())))? {
        let Ok(e) = e else { continue };
        let n = e.file_name().to_string_lossy().into_owned();
        // Folders `roll_NN` and packed rolls `roll_NN.fx35` (the caller adds the extension).
        let n = n.strip_suffix(&format!(".{}", pack::EXT)).unwrap_or(&n);
        if let Some(k) = n.strip_prefix(BATCH_ROLL_PREFIX).and_then(|d| d.parse::<usize>().ok()) {
            max = max.max(k);
        }
    }
    Ok(batch.join(format!("{BATCH_ROLL_PREFIX}{:02}", max + 1)))
}

/// Prefix of the roll folders of a batch ([`next_roll_dir`]).
pub const BATCH_ROLL_PREFIX: &str = "roll_";

/// Where the scan starts: the full run, or (tests) calibration results already in place.
enum ScanFrom {
    Run {
        unit: scan::Unit,
        mode: Mode,
    },
    /// Hot start: the warm state's corrections, LEDs lit (no init, no corrections); the tests'
    /// given calibration results.
    Warm {
        unit: scan::Unit,
        cal: Box<ledcal::Outcome>,
    },
}

impl ScanFrom {
    /// The unit, the scan's mode and its resolution entry (`None`: the unit has no valid entry
    /// for the mode; the scan then refuses it before sending anything).
    fn mode(&self, limits: &scan::Limits) -> (scan::Unit, Mode, Option<darkcal::Entry>) {
        match self {
            ScanFrom::Run { unit, mode } => (*unit, *mode, unit.entry_at_ir(mode.res, mode.res.with_ir(limits.ir)).ok()),
            ScanFrom::Warm { unit, cal } => (*unit, Mode { res: cal.dark.entry.res, film: cal.film_type }, Some(cal.dark.entry)),
        }
    }
}

fn scan_err<E, D>(e: scan::ScanError<E, D>) -> JobError
where
    E: std::error::Error + Send + Sync + 'static,
    D: std::error::Error + Send + Sync + 'static,
{
    use scan::ScanError as S;
    match e {
        S::Mode(_) | S::Model(_) => JobError::Refused(Box::new(e)),
        S::Stop { .. } => JobError::StopFailed(Box::new(e)),
        e => JobError::Failed(Box::new(e)),
    }
}

#[cfg(test)]
fn scan_core<C: Channel + Send, D: DataChannel>(
    ch: &mut C,
    data: &mut D,
    from: ScanFrom,
    limits: scan::Limits,
    files: ScanFiles,
    stop: &StopToken,
    ev: &mut dyn FnMut(Event),
) -> Result<ScanDone, JobError>
where
    C::Error: Send + Sync,
    D::Error: Send + Sync,
{
    let done = StopToken::new();
    scan_core_live(ch, data, from, limits, files, ScanCtl { live: false, stop, done: &done }, &mut None, ev)
}

/// Live preview hand-off: a copy of every stored line into a block of [`LINES_PER_BLOCK`],
/// sent as [`Event::Lines`].
#[derive(Default)]
struct LiveBlocks {
    /// Index of the next block's first line.
    first: usize,
    /// Samples so far.
    data: Vec<u16>,
    /// Samples per line.
    per_line: usize,
}

impl LiveBlocks {
    /// Adds a line; returns a full block.
    fn push(&mut self, line: &[u16]) -> Option<LineBlock> {
        self.per_line = line.len();
        self.data.extend_from_slice(line);
        (self.data.len() >= LINES_PER_BLOCK * line.len()).then(|| self.take()).flatten()
    }

    /// The block so far, if any (the last one is partial).
    fn take(&mut self) -> Option<LineBlock> {
        if self.data.is_empty() {
            return None;
        }
        let first = self.first;
        let data: Arc<[u16]> = std::mem::take(&mut self.data).into();
        self.first = first + data.len() / self.per_line;
        Some(LineBlock { first, data })
    }
}

/// The output files must match the roll kind: cut strips (`Limits::strips`) or one strip.
fn check_roll_kind(files: &ScanFiles, limits: &scan::Limits) -> Result<(), JobError> {
    let cut_files = if files.pack.is_some() { files.cut } else { files.raw.is_none() };
    if cut_files != limits.strips.is_some() {
        return Err(JobError::Refused(
            "the output files do not match the roll kind (ScanFiles::create_for with `cut` = Limits::strips.is_some())"
                .into(),
        ));
    }
    Ok(())
}

/// The raw files being written: the uncut roll's strip.raw, or the current cut strip's.
struct Writers {
    raw: Option<BufWriter<File>>,
    ir: Option<BufWriter<File>>,
    /// Folder of the files open now (the roll folder, or `strip_NN`).
    dir: PathBuf,
    /// Cut strips: the strip being read (0: uncut roll).
    strip: usize,
    /// Cut strips: the strip whose files are open (0: none / uncut).
    open: usize,
    /// A packed roll: the planes go into the archive instead of `raw` / `ir`.
    pack: Option<Arc<Mutex<ScanPack>>>,
    /// The current line's bytes (reused from line to line).
    buf: Vec<u8>,
    ir_buf: Vec<u8>,
}

fn pack_err(p: &Path) -> impl FnOnce(std::io::Error) -> JobError + '_ {
    move |e| JobError::File { what: format!("writing {}", p.display()), source: Box::new(e) }
}

fn lock(p: &Mutex<ScanPack>) -> std::sync::MutexGuard<'_, ScanPack> {
    p.lock().unwrap_or_else(|e| e.into_inner())
}

impl Writers {
    fn flush(&mut self) -> Result<(), JobError> {
        if let Some(p) = &self.pack {
            return lock(p).end_planes().map_err(pack_err(&self.dir));
        }
        if let Some(mut w) = self.raw.take() {
            w.flush().map_err(file_err(format!("writing {}", self.dir.join("strip.raw").display())))?;
        }
        if let Some(mut w) = self.ir.take() {
            w.flush().map_err(file_err(format!("writing {}", self.dir.join(IR_FILE).display())))?;
        }
        Ok(())
    }

    /// Close the previous cut strip's files; create `strip_NN/` (it must not exist) and its
    /// strip.raw for the current strip.
    fn next_strip(&mut self) -> Result<(), JobError> {
        if let Some(p) = &self.pack {
            // The previous strip's planes are completed and committed (a valid archive).
            lock(p).next_strip(self.strip).map_err(pack_err(&self.dir))?;
            self.open = self.strip;
            return Ok(());
        }
        self.flush()?;
        let roll = if self.open == 0 {
            self.dir.clone()
        } else {
            self.dir.parent().map(Path::to_path_buf).unwrap_or_default()
        };
        let d = roll.join(roll::strip_dir_name(self.strip));
        std::fs::create_dir(&d).map_err(file_err(format!("creating {} (existing folders are never reused)", d.display())))?;
        self.raw = Some(BufWriter::with_capacity(RAW_BUF, create_new(&d, "strip.raw")?));
        self.dir = d;
        self.open = self.strip;
        Ok(())
    }

    fn close(mut self) -> Result<(), JobError> {
        self.flush()
    }

    /// One stored line, each plane byte for byte as received: `rgb` to strip.raw (cut strips:
    /// the strip's folder and strip.raw at its first line), `ir` to strip-ir.raw ([`IR_FILE`],
    /// created at the first line); packed, both compressed into the archive.
    fn write_line(&mut self, rgb: &[u16], ir: Option<&[u16]>) -> Result<(), String> {
        if self.strip != self.open {
            self.next_strip().map_err(|e| e.to_string())?;
        }
        self.buf.clear();
        crate::bytes::extend_le(&mut self.buf, rgb);
        self.ir_buf.clear();
        if let Some(ir) = ir {
            crate::bytes::extend_le(&mut self.ir_buf, ir);
        }
        let irb = ir.map(|_| self.ir_buf.as_slice());
        if let Some(p) = &self.pack {
            return lock(p).line(&self.buf, irb).map_err(|e| e.to_string());
        }
        self.raw.as_mut().ok_or("no strip.raw open")?.write_all(&self.buf).map_err(|e| e.to_string())?;
        if let Some(b) = irb {
            if self.ir.is_none() {
                let f = create_new(&self.dir, IR_FILE).map_err(|e| e.to_string())?;
                self.ir = Some(BufWriter::with_capacity(IR_BUF, f));
            }
            if let Some(w) = self.ir.as_mut() {
                w.write_all(b).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }
}

/// Write buffers of strip.raw and strip-ir.raw.
const RAW_BUF: usize = 1 << 20;
const IR_BUF: usize = 1 << 18;

/// The scan from `from` with the files written as the lines come (see [`scan_to_dir_ctl`]);
/// `kept` receives the corrections when the roll left the LEDs lit.
#[allow(clippy::too_many_arguments)]
fn scan_core_live<C: Channel + Send, D: DataChannel>(
    ch: &mut C,
    data: &mut D,
    from: ScanFrom,
    limits: scan::Limits,
    files: ScanFiles,
    ctl: ScanCtl,
    kept: &mut Option<Box<ledcal::Outcome>>,
    ev: &mut dyn FnMut(Event),
) -> Result<ScanDone, JobError>
where
    C::Error: Send + Sync,
    D::Error: Send + Sync,
{
    check_roll_kind(&files, &limits)?;
    let ScanFiles {
        dir,
        raw: raw_file,
        meta: meta_file,
        png: png_file,
        pack,
        ..
    } = files;
    let (unit, mode, entry) = from.mode(&limits);
    let ev = RefCell::new(ev);
    let emit = |e: Event| (ev.borrow_mut())(e);
    // strip.raw of the uncut roll, or of the current cut strip (opened at its first line).
    let writers = RefCell::new(Writers {
        raw: raw_file.map(|f| BufWriter::with_capacity(RAW_BUF, f)),
        ir: None,
        dir: dir.clone(),
        strip: 0,
        open: 0,
        pack: pack.clone(),
        buf: Vec::new(),
        ir_buf: Vec::new(),
    });
    let t0 = Instant::now();
    let report = |s: &Step| emit(Event::Step(s.clone()));
    let on_tick = |t: &Tick| emit(Event::Tick(t.clone()));
    let progress = |p: scan::Progress| match p {
        scan::Progress::Cal(p) => emit(Event::Phase(Phase::of(p))),
        scan::Progress::Start {
            on_times,
            open_gate,
            speed,
            tables,
        } => {
            // `Start` is only sent once the mode's entry was valid.
            let e = entry.unwrap_or(darkcal::Entry::BASE8);
            emit(Event::ScanStarted(ScanStart {
                mode,
                pixels: e.p as usize,
                stagger: e.stagger(),
                on_times,
                open_gate,
                speed,
                tables: Arc::new(tables.clone()),
                matrix: unit.neg_matrix,
            }))
        }
        scan::Progress::Scan(s) => emit(Event::ScanProgress(s.clone())),
        scan::Progress::Dx(d) => emit(Event::Dx(d.to_vec())),
        scan::Progress::StripStart { index } => {
            writers.borrow_mut().strip = index;
            emit(Event::StripWaiting { index })
        }
        scan::Progress::StripEnd { index, end, status } => emit(Event::StripScanned {
            index,
            stored: status.stored,
            end: end.clone(),
        }),
    };
    // Live preview: a copy of every stored line, sent through `emit` (which never blocks);
    // strip.raw is written first and does not depend on it.
    let live = RefCell::new(LiveBlocks::default());
    // With IR a line is P × 3 interleaved R, G, B samples, then the IR plane of P samples:
    // strip.raw takes the first part and strip-ir.raw the IR plane; line j of both together is
    // the EP6 line j.
    let rgb_len = entry.filter(|e| e.ir).map(|e| e.p as usize * 3);
    let sink = |line: &[u16]| {
        let (rgb, ir) = match rgb_len {
            Some(n) if line.len() > n => (&line[..n], Some(&line[n..])),
            _ => (line, None),
        };
        writers.borrow_mut().write_line(rgb, ir)?;
        if ctl.live
            && let Some(b) = live.borrow_mut().push(rgb)
        {
            emit(Event::Lines(b));
        }
        Ok(())
    };
    let hooks = scan::Hooks::new(report, on_tick, progress, || ctl.stop.is_requested(), || ctl.done.is_requested(), sink);
    let result = match from {
        ScanFrom::Run { unit, mode } => scan::run(ch, data, unit, mode, limits, hooks),
        ScanFrom::Warm { unit, cal } => scan::scan_with(ch, data, unit, limits, *cal, hooks),
    };
    if let Some(b) = live.borrow_mut().take() {
        emit(Event::Lines(b));
    }
    // The LEDs were left lit: hand the corrections back before anything else can fail, so the
    // caller always bounds (or ends) the warm state.
    if let Ok(o) = &result
        && o.warm
    {
        *kept = Some(Box::new(o.cal.clone()));
    }
    writers.into_inner().close()?;
    let o = result.map_err(scan_err)?;
    let emit_ref: &dyn Fn(Event) = &emit;
    let (frameable, dx_soft) = match limits.strips {
        None => write_uncut_outputs(&dir, pack.as_ref(), meta_file, png_file, &o, t0, emit_ref)?,
        Some(_) => write_strip_outputs(&dir, pack.as_ref(), meta_file, &o, t0, emit_ref)?,
    };
    Ok(ScanDone {
        dir,
        model: o.model,
        end: o.end.clone(),
        status: o.status.clone(),
        frameable,
        dx_soft,
        strips: if limits.strips.is_some() { o.strips.len() } else { 0 },
    })
}

/// The uncut roll's files after the scan ([`write_outputs`] for the one strip). Returns
/// (frameable, our DX decode).
fn write_uncut_outputs(
    dir: &Path,
    pack: Option<&Arc<Mutex<ScanPack>>>,
    meta_file: Option<File>,
    png_file: Option<File>,
    o: &scan::Outcome,
    t0: Instant,
    emit: &dyn Fn(Event),
) -> Result<(bool, Option<crate::dxsoft::Decoding>), JobError> {
    match pack {
        Some(p) => write_outputs(&Out::Pack(p, String::new()), None, None, o, t0, emit),
        None if meta_file.is_none() || png_file.is_none() => Err(JobError::File {
            what: "uncut roll without scan.toml / strip.png".into(),
            source: "ScanFiles::create_for(dir, false) creates them".into(),
        }),
        None => write_outputs(&Out::Dir(dir.to_path_buf()), meta_file, png_file, o, t0, emit),
    }
}

/// The cut-strips roll's files after the scan: each strip's own files ([`write_outputs`] in
/// `strip_NN`), then the roll's scan.toml and roll.toml. Returns (frameable: any strip is,
/// the first strip's DX decode).
fn write_strip_outputs(
    dir: &Path,
    pack: Option<&Arc<Mutex<ScanPack>>>,
    meta_file: Option<File>,
    o: &scan::Outcome,
    t0: Instant,
    emit: &dyn Fn(Event),
) -> Result<(bool, Option<crate::dxsoft::Decoding>), JobError> {
    let (mut frameable, mut dx_soft) = (false, None);
    let names: Vec<String> = (1..=o.strips.len())
        .map(|k| match pack {
            Some(p) => lock(p).strip_name(k),
            None => roll::strip_dir_name(k),
        })
        .collect();
    for (k, name) in names.iter().enumerate() {
        let Some(so) = o.strip(k) else { break };
        let (f, d) = match pack {
            Some(p) => write_outputs(&Out::Pack(p, name.clone()), None, None, &so, t0, emit)?,
            None => {
                let sdir = dir.join(name);
                let (meta, png) = (create_new(&sdir, crate::meta::SCAN_FILE)?, create_new(&sdir, "strip.png")?);
                write_outputs(&Out::Dir(sdir), Some(meta), Some(png), &so, t0, emit)?
            }
        };
        frameable |= f;
        if dx_soft.is_none() {
            dx_soft = d;
        }
    }
    let meta = write_roll_files(o, &names, emit);
    match (pack, meta_file) {
        (Some(p), _) => lock(p).set_roll(names, meta),
        (None, Some(mut f)) => {
            create_new(dir, roll::ROLL_FILE)?
                .write_all(roll::roll_list_toml(&names).as_bytes())
                .map_err(file_err(format!("writing {}", roll::ROLL_FILE)))?;
            f.write_all(meta.to_toml().as_bytes()).map_err(file_err(format!("writing {}", crate::meta::SCAN_FILE)))?;
        }
        (None, None) => return Err(JobError::File { what: "cut-strips roll without scan.toml".into(), source: "ScanFiles::create_for creates it".into() }),
    }
    Ok((frameable, dx_soft))
}

/// The files of one scanned strip in `dir` beside its strip.raw (and strip-ir.raw): scan.toml
/// (each log line also as [`Event::Note`]), strip.png, the correction tables, the IR tables,
/// negmatrix.txt, dx-raw.csv. Returns (frameable, our DX decode). A packed roll gets the
/// same files in the strip's folder inside the archive, but no strip.png (derived; nothing reads it).
fn write_outputs(
    out: &Out,
    meta_file: Option<File>,
    png_file: Option<File>,
    o: &scan::Outcome,
    t0: Instant,
    emit: &dyn Fn(Event),
) -> Result<(bool, Option<crate::dxsoft::Decoding>), JobError> {
    use crate::meta as m;
    let s = &o.status;
    let mut meta = String::new();
    let mut line = |t: String| {
        emit(Event::Note(t.clone()));
        meta.push_str(&t);
        meta.push('\n');
    };
    let e = o.cal.dark.entry;
    let k = o.mode.res.code();
    let u32s = |v: &[u16]| v.iter().map(|&x| x as u32).collect::<Vec<u32>>();
    let (film_start, film_end) = match s.film {
        scan::Film::Gate => (None, None),
        scan::Film::Film { start } => (Some(start as u64), None),
        scan::Film::Ended { start, end } => (Some(start as u64), Some(end as u64)),
    };
    // scan.toml: the structured values; its [log] gets the lines below.
    let mut doc = m::ScanDoc {
        scanner: Some(m::Scanner { model: o.model.to_string() }),
        mode: Some(m::ModeT::of(o.mode, o.cal.ir.is_some())),
        eeprom: Some(m::Eeprom {
            offset: o.unit.bases[k][0] as u32,
            motor_speed: o.unit.bases[k][1] as u32,
            motor_adjust: o.unit.adjusts[k] as u32,
        }),
        window: Some(m::Window {
            entry: e.name.into(),
            reg4: e.offset as u32,
            reg5: e.cal_last_pixel() as u32,
            four_line: e.four_line,
            pixels: e.p as u32,
            period: e.period(o.model) as u32,
            integration: e.integration(o.model) as u32,
            film: o.mode.film.name().into(),
            light_config: o.mode.film.light_config().into(),
            density: o.cal.density.to_vec(),
            detect_white: o.mode.film.thresholds().0,
            detect_film: o.mode.film.thresholds().1,
        }),
        corrections: Some(m::Corrections {
            offsets: o.cal.dark.search.offsets.iter().map(|&x| x as i64).collect(),
            gains: o.cal.gains.to_vec(),
            currents: o.cal.currents.to_vec(),
            open_gate_duties: o.cal.open_gate.to_vec(),
            film_duties: o.cal.film.map(|f| f.to_vec()),
            converged: o.cal.converged,
            failed: o.cal.failed.clone(),
        }),
        scan: Some(m::ScanT {
            on_times: o.on_times.map(|t| u32s(&t)),
            open_gate_on_times: o.open_gate_on_times.map(|t| u32s(&t)),
            motor_speed: o.speed as u32,
            stagger_g_lines: e.stagger() as u32,
            stagger_b_lines: 2 * e.stagger() as u32,
            end: format!("{:?}", o.end),
            lines_read: s.lines as u64,
            lines_stored: s.stored as u64,
            strip_raw_bytes: (s.stored * e.p as usize * 6) as u64,
            film_start_line: film_start,
            film_end_line: film_end,
            threshold_white: m::round(o.thresholds.0, 1),
            threshold_film: m::round(o.thresholds.1, 1),
            data_seconds: m::round(s.elapsed.as_secs_f64(), 2),
            transfers: s.transfers as u64,
            timeouts: s.timeouts,
            markers_ok: s.markers_ok,
            total_seconds: m::round(t0.elapsed().as_secs_f64(), 1),
        }),
        ..m::ScanDoc::new()
    };
    let mut files = m::Files::default();
    line(format!("model {}", o.model));
    // The mode lines of the log (the mode itself reads back from [mode]).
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
        line(format!("note: {POSITIVE_NOTE}"));
    }
    let lines_stored = s.stored;
    if let (Out::Dir(dir), Some(png_file)) = (out, png_file)
        && lines_stored > 2 * stagger
        && o.tables.usable()
    {
        let bin = if lines_stored <= 40_000 {
            2
        } else if lines_stored <= 100_000 {
            4
        } else {
            8
        };
        let mut dev = scan::Developer::new(
            o.tables.clone(),
            o.unit.neg_matrix,
            o.mode.film,
            stagger,
            bin,
        );
        let back = || file_err("reading strip.raw back".into());
        let mut f = std::io::BufReader::new(File::open(dir.join("strip.raw")).map_err(back())?);
        let mut buf = vec![0u8; line_bytes];
        for _ in 0..lines_stored {
            f.read_exact(&mut buf).map_err(back())?;
            let l: Vec<u16> = buf
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect();
            dev.push(&l);
        }
        let img = dev.finish();
        roll::export::png8(png_file, img.width, img.height, &img.rgb, None)
            .map_err(file_err("writing strip.png".into()))?;
        files.strip_png = Some("strip.png".into());
        line(format!(
            "strip.png: {} x {} (film travel left to right, 1/{bin} resolution), {}{}, gamma 1/{}",
            img.width,
            img.height,
            crate::colour::Path::of(o.mode.film).describe(),
            img.display
                .map(|d| format!(
                    " (film base 12-bit {:?} subtracted, common span {})",
                    d.base, d.span
                ))
                .unwrap_or_default(),
            scan::GAMMA
        ));
    } else if let Out::Pack(..) = out {
        line("strip.png: not stored (packed roll: derived from strip.raw, nothing reads it)".into());
    } else {
        line("strip.png: not written (too few lines or no correction tables)".into());
    }
    // The scan's own correction tables, for `frames` on this directory later.
    if o.tables.usable() {
        for (name, bytes) in roll::table_files(&o.tables) {
            out.put(&name, &bytes)?;
            files.tables.push(name);
        }
        line(format!(
            "tables: dark_r/g/b.u16 and bright_r/g/b.u32 (the scan's corrections, {} px each)",
            o.tables.pixels()
        ));
    }
    // The IR lane (Base 4): its settings, the raw IR plane file and the IR tables, kept raw for
    // later IR work (dust / scratch masks); nothing in the colour path uses them.
    if let Some(ir) = &o.cal.ir {
        let ir_on = ledcal::on_time_at(
            e.exact_period(o.model),
            ir.film.unwrap_or(ir.open_gate),
        );
        line(format!(
            "ir: {IR_FILE} = the IR plane of every stored line ({} samples u16 LE per line, as received: EP6 line = strip.raw line + {IR_FILE} line); IR current {}, D_Ir {}, open-gate duty {:.5}, film duty {:?}, scan on-time {}, IR max {}",
            e.p, ir.current, ir.density, ir.open_gate, ir.film, ir_on, ir.max
        ));
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        let u16s = |v: &[u16]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
        if !o.cal.dark.dark_ir.is_empty() {
            files.push(("dark_ir.u16".into(), u16s(&o.cal.dark.dark_ir)));
        }
        if !ir.bright.is_empty() {
            let b: Vec<u8> = ir.bright.iter().flat_map(|x| x.to_le_bytes()).collect();
            files.push(("bright_ir.u32".into(), b));
        }
        for (c, t) in ["r", "g", "b"].iter().zip(&ir.lag) {
            if !t.is_empty() {
                files.push((format!("irlag_{c}.u16"), u16s(t)));
            }
        }
        for (name, bytes) in &files {
            out.put(name, bytes)?;
        }
        line(format!(
            "ir tables: {} (dark / bright of the IR plane, IR-lag tables of R, G, B: TLB bCalibrateFixedPatternIrLag)",
            files.iter().map(|f| f.0.as_str()).collect::<Vec<_>>().join(", ")
        ));
        doc.ir = Some(m::IrT {
            file: IR_FILE.into(),
            current: ir.current,
            density: ir.density,
            open_gate_duty: ir.open_gate,
            film_duty: ir.film,
            scan_on_time: ir_on as u32,
            max: ir.max,
            tables: files.iter().map(|f| f.0.clone()).collect(),
        });
    }
    // The unit's colour-negative matrix, for `frames` on this directory later.
    out.put(roll::NEG_MATRIX_FILE, o.unit.neg_matrix.to_text().as_bytes())?;
    files.neg_matrix = Some(roll::NEG_MATRIX_FILE.into());
    doc.files = Some(files);
    if let Some(g) = &o.cal.guide {
        doc.guide = Some(m::GuideT {
            eeprom: g.ee.to_vec(),
            applied: matches!(g.decision, crate::session::dxdiag::Decision::Apply { .. }),
            dx_levels: crate::dxsoft::levels_from_guide(g).to_vec(),
        });
    }
    line(format!(
        "{}: the unit's NegMatrix (EEPROM section A +0x26)",
        roll::NEG_MATRIX_FILE
    ));
    // The guide-threshold step of the calibration (sensor readings, DX clock levels): what the
    // DX reading below ran with.
    match &o.cal.guide {
        Some(g) => g.lines().into_iter().for_each(&mut line),
        None => line("guide thresholds: step not run".into()),
    }
    // DX edge codes: the raw 0x90 replies for `frames` and the CLI's report.
    if o.dx_started {
        // The raw replies go into scan.toml's [dx].
        let r = crate::session::dx::read(&o.dx_replies);
        doc.dx = Some(m::DxT {
            started: true,
            replies: o.dx_replies.iter().map(|d| m::hex_bytes(d)).collect(),
            codes: r.codes.len() as u32,
            valid: r.codes.iter().filter(|c| c.valid).count() as u32,
            product: r.vote.map(|v| v.product),
            generation: r.vote.map(|v| v.generation),
            votes: r.vote.map(|v| v.votes as u32),
        });
        let at = format!("{} [dx]", m::SCAN_FILE);
        line(match r.vote {
            Some(v) => format!(
                "dx: {} 0x90 replies, {} codes ({} valid); film code product {} generation {} ({} agreeing); raw replies in {at}",
                o.dx_replies.len(), v.total, v.valid, v.product, v.generation, v.votes
            ),
            None => format!(
                "dx: {} 0x90 replies, {} codes, none valid: DX not read; raw replies in {at}",
                o.dx_replies.len(), r.codes.len()
            ),
        });
    } else {
        doc.dx = Some(m::DxT::default());
        line(format!(
            "dx: not read (no captured PicL 0x91 word at {}, DX session not started)",
            o.mode.res.name()
        ));
    }
    // The optional raw DX sensor capture (`Limits::dx_raw`): as read, busy replies counted.
    let mut dx_soft = None;
    if let Some(cap) = &o.dx_raw {
        out.put(crate::session::dxraw::FILE, cap.to_csv().as_bytes())?;
        line(cap.summary());
        // Our own decode of the trace (crate::dxsoft): one line, no file. The chip's reader
        // runs with the levels the guide step left the PicL with (what the log says above).
        let rows = crate::dxsoft::from_capture(&cap.samples);
        let levels = o.cal.guide.as_ref().map(crate::dxsoft::levels_from_guide);
        let both = crate::dxsoft::Both::run(&rows, levels);
        line(both.line());
        let v = both.ours.vote;
        doc.dx_raw = Some(m::DxRawT {
            file: crate::session::dxraw::FILE.into(),
            samples: cap.samples.len() as u64,
            busy: cap.busy as u64,
            soft_product: v.map(|v| v.product),
            soft_generation: v.map(|v| v.generation),
            soft_votes: v.map(|v| v.votes as u32),
        });
        dx_soft = Some(both.ours);
    }
    doc.log.lines = meta.lines().map(str::to_string).collect();
    let toml = doc.to_toml();
    match meta_file {
        Some(mut f) => f.write_all(toml.as_bytes()).map_err(file_err(format!("writing {}", m::SCAN_FILE)))?,
        None => out.put(m::SCAN_FILE, toml.as_bytes())?,
    }
    Ok((lines_stored > 2 * stagger + 8 && o.tables.usable(), dx_soft))
}

/// Where a strip's small files go: its folder (files created new), or its folder inside the
/// packed roll being written.
enum Out<'a> {
    Dir(PathBuf),
    Pack(&'a Mutex<ScanPack>, String),
}

impl Out<'_> {
    fn put(&self, name: &str, b: &[u8]) -> Result<(), JobError> {
        match self {
            Out::Dir(dir) => create_new(dir, name)?.write_all(b).map_err(file_err(format!("writing {name}"))),
            Out::Pack(p, prefix) => lock(p).add(prefix, name, b).map_err(file_err(format!("writing {prefix}/{name} into the packed roll"))),
        }
    }
}

/// Cut strips: the roll folder's own scan.toml ([mode], so the roll's mode reads back from it,
/// and one [[strip]] per strip), returned; the caller writes it and roll.toml (`names`, the
/// strip folders in feed order).
fn write_roll_files(o: &scan::Outcome, names: &[String], emit: &dyn Fn(Event)) -> crate::meta::ScanDoc {
    use crate::meta as m;
    let mut doc = m::ScanDoc {
        scanner: Some(m::Scanner { model: o.model.to_string() }),
        mode: Some(m::ModeT::of(o.mode, o.cal.ir.is_some())),
        roll: Some(m::RollT { strips: o.strips.len() as u32, end: format!("{:?}", o.end) }),
        strips: names
            .iter()
            .zip(&o.strips)
            .map(|(name, s)| m::StripT {
                name: name.clone(),
                end: format!("{:?}", s.end),
                lines_stored: s.status.stored as u64,
                data_seconds: m::round(s.status.elapsed.as_secs_f64(), 2),
            })
            .collect(),
        ..m::ScanDoc::new()
    };
    let mut meta = String::new();
    let mut line = |t: String| {
        emit(Event::Note(t.clone()));
        meta.push_str(&t);
        meta.push('\n');
    };
    line(format!("model {}", o.model));
    for l in o.mode.to_text().lines() {
        line(l.to_string());
    }
    line(format!(
        "cut strips: {} strip(s) in feed order ({}), roll end: {:?}",
        o.strips.len(),
        roll::ROLL_FILE,
        o.end
    ));
    for (name, s) in names.iter().zip(&o.strips) {
        line(format!(
            "{name}: end {:?}, lines stored {}, data {:.2} s",
            s.end,
            s.status.stored,
            s.status.elapsed.as_secs_f64()
        ));
    }
    doc.log.lines = meta.lines().map(str::to_string).collect();
    doc
}

#[cfg(test)]
mod tests;
