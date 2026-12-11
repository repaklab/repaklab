//! The application state machine (docs/design/gui.md §4.2): pure Rust, no UI, no USB. It is fed
//! the worker's events and the user's actions; actions that need the scanner return the
//! [`Command`] to send. The UI only reads what it exposes.
//!
//! The state is derived: `pending` (a job asked for or running), `connected`, what the OS device
//! list showed last (`seen`) and the fault latch from the last idle status. Commands that arrive
//! at the worker while it is busy are refused there; a refusal (a `JobFinished` with no
//! `JobStarted`) only settles the state again.

use std::path::{Path, PathBuf};

use pakon_fx35::job;
use pakon_fx35::session::mode::Mode;
use pakon_fx35::session::{Model, scan};
use pakon_fx35::worker::{Command, DeviceEntry, DeviceStatus, Event, JobDone, JobError, JobKind, JobResult};

use crate::dxlive::DxLive;

/// Shown whenever the stop path failed.
pub const STOP_FAILED_ADVICE: &str =
    "Check that the lamp is dark and the film has stopped moving, then switch the scanner off and on again.";

/// How long the window waits for a job's stop path when it is closed (design §4.2).
pub const CLOSE_WAIT_SECS: u64 = 30;

/// What the OS device list last showed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seen {
    Nothing,
    /// A scanner is there but the driver is not the one we can use (Windows: needs WinUSB).
    NeedsDriver(String),
    /// 0F05:F235, waiting for firmware.
    Unloaded,
    /// 0F05:F135, firmware running.
    Loaded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    NoDevice,
    NeedsDriver,
    Unloaded,
    Loading,
    Loaded,
    Connecting,
    Ready,
    Calibrating,
    Scanning,
    LampOff,
    /// The film transport runs forward (Advance film).
    Advancing,
    /// A stop was requested; waiting for the job's `JobFinished`.
    Stopping,
    /// The PIC fault is latched (this thread's latch): only Lamp off and Disconnect.
    Fault,
}

impl State {
    /// The scanner's state in plain words: the one place the window says what the scanner is
    /// doing (the top bar's chip). Short; details go to the status line.
    pub fn label(self) -> &'static str {
        match self {
            State::NoDevice => "Scanner off or not found",
            State::NeedsDriver => "Driver needed",
            State::Unloaded => "Not started",
            State::Loading => "Starting scanner...",
            State::Loaded => "Not connected",
            State::Connecting => "Connecting...",
            State::Ready => "Ready",
            State::Calibrating => "Calibrating...",
            State::Scanning => "Scanning",
            State::LampOff => "Turning lamp off...",
            State::Advancing => "Advancing film...",
            State::Stopping => "Stopping...",
            State::Fault => "Problem: restart scanner",
        }
    }
}

impl State {
    /// The chip's tone: 0 neutral, 1 busy, 2 ready, 3 needs attention, 4 problem.
    pub fn kind(self) -> i32 {
        match self {
            State::NoDevice | State::Loaded => 0,
            State::Ready => 2,
            State::NeedsDriver | State::Unloaded => 3,
            State::Fault => 4,
            _ => 1,
        }
    }
}

/// Where a scan job is, in the words the window uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanPhase {
    WarmingUp,
    Calibrating,
    WaitingForFilm,
    Scanning,
    Finishing,
}

impl ScanPhase {
    pub fn text(self) -> &'static str {
        match self {
            ScanPhase::WarmingUp => "Warming up the lamp...",
            ScanPhase::Calibrating => "Calibrating: measuring the lamp and the sensor...",
            ScanPhase::WaitingForFilm => "Feed the film into the scanner now.",
            ScanPhase::Scanning => "Scanning the film...",
            ScanPhase::Finishing => "Finishing: saving the scan...",
        }
    }
    /// 0..4, for the step list in the window.
    pub fn index(self) -> i32 {
        self as i32
    }
}

/// A new scan folder in `root` named `stamp` (`YYYY-MM-DD_HHMM`), or `stamp_2`, `stamp_3`, ...
/// if that exists: an existing folder is never reused.
pub fn new_scan_dir(root: &Path, stamp: &str) -> Option<PathBuf> {
    (1..1000).map(|i| if i == 1 { root.join(stamp) } else { root.join(format!("{stamp}_{i}")) }).find(|p| !p.exists())
}

/// A new packed roll in `root`: `stamp.fx35`, or `stamp_2.fx35`, ... when that name (as a packed
/// roll, a folder, or an export folder beside one) is taken. docs/design/session.md §11.13.
pub fn new_scan_file(root: &Path, stamp: &str) -> Option<PathBuf> {
    (1..1000)
        .map(|i| if i == 1 { stamp.to_string() } else { format!("{stamp}_{i}") })
        .find(|n| !root.join(n).exists() && !root.join(format!("{n}.{}", pakon_fx35::pack::EXT)).exists())
        .map(|n| root.join(format!("{n}.{}", pakon_fx35::pack::EXT)))
}

/// Why a scan ended, in plain words (`None` for the normal end).
fn end_words(e: &scan::End) -> Option<String> {
    use scan::End as E;
    Some(match e {
        E::FilmEnd | E::Done => return None,
        E::UserStop => "stopped by you".into(),
        E::MaxLines => "the film was longer than the scanner's limit".into(),
        E::TimeLimit => "the scan reached its time limit".into(),
        E::NoFilm => "no film arrived".into(),
        E::MarkerLost { .. } | E::DataTimeout | E::TransferBound => "the picture data from the scanner stopped".into(),
        E::Fault(w) => format!("the scanner reported a problem ({w})"),
        E::Output(w) => format!("the scan could not be saved ({w})"),
        E::Calibration(w) => format!("calibration did not succeed ({w})"),
    })
}

/// The scanner's name as the user knows it (the library's `Display` adds technical detail).
pub fn model_name(m: Model) -> &'static str {
    match m {
        Model::Plus => "Kodak Pakon F-135 Plus",
        Model::F135 => "Kodak Pakon F-135",
    }
}

pub struct AppState {
    pub seen: Seen,
    pub connected: bool,
    pub model: Option<Model>,
    pub unit: Option<scan::Unit>,
    pub status: Option<DeviceStatus>,
    /// A job was asked for (optimistically, on the click) or is running.
    pending: Option<JobKind>,
    /// The worker's `JobStarted` was seen: only from here does a Stop reach the job.
    started: Option<JobKind>,
    scanning: bool,
    stop_requested: bool,
    /// The running scan is a cut-strips roll ("Done — finish roll" offered).
    cut: bool,
    /// The user pressed Done.
    done_requested: bool,
    /// Cut strips scanned so far in the running scan.
    pub strips_scanned: usize,
    /// The user closed the window while a job ran.
    closing: bool,
    /// Firmware load progress (done, total).
    pub fw_progress: Option<(usize, usize)>,
    /// What the job is doing, one short line.
    pub activity: String,
    /// The last result, one line.
    pub message: String,
    /// A text that stays until dismissed (the stop path failed).
    pub modal: Option<String>,
    /// A message the user must see, kept until dismissed: a scan that ended for another reason
    /// than the film's end or the user's Stop (the status line alone was missed on hardware).
    pub notice: Option<String>,
    /// Firmware state for the device bar.
    pub firmware: String,
    /// Load the firmware and connect by themselves when a scanner shows up. Off after the user
    /// disconnects or an automatic attempt fails, on again when the scanner disappears from the
    /// device list (unplugged or switched off).
    pub auto: bool,
    /// A firmware file to load instead of our own embedded firmware (a settings override);
    /// `None` = our own, the default.
    pub firmware_path: Option<PathBuf>,
    /// Where the running scan job is (`None` when no scan runs).
    pub scan_phase: Option<ScanPhase>,
    /// The running (or last) scan's mode and folder.
    pub scan_mode: Option<Mode>,
    pub scan_dir: Option<PathBuf>,
    /// The scan's last data-flow status.
    pub scan_status: Option<scan::Status>,
    /// The running (or last) scan's film code reading (kept after the scan ends).
    pub dx: DxLive,
    /// A finished scan to open on the Roll screen (taken by the window).
    open_roll: Option<PathBuf>,
    /// The activity log: timestamped plain-words lines (the Scan screen's panel), at most
    /// [`LOG_MAX`] kept.
    pub log: Vec<String>,
    act: job::activity::Activity,
    /// Batch scanning: the batch folder the next roll goes into (as `roll_NN`), once started.
    pub batch_dir: Option<PathBuf>,
    /// A finished roll for the automatic export (taken by the window).
    finished_roll: Option<PathBuf>,
    /// "Scan more": the cut-strips roll the running scan's strips are added to when it ends.
    pub more_into: Option<PathBuf>,
    /// The roll open on the Roll screen (set by the window).
    pub roll_open: Option<PathBuf>,
}

/// Activity lines kept in the panel.
pub const LOG_MAX: usize = 2000;

impl Default for AppState {
    fn default() -> Self {
        AppState {
            seen: Seen::Nothing,
            connected: false,
            model: None,
            unit: None,
            status: None,
            pending: None,
            started: None,
            scanning: false,
            stop_requested: false,
            cut: false,
            done_requested: false,
            strips_scanned: 0,
            closing: false,
            fw_progress: None,
            activity: String::new(),
            message: String::new(),
            modal: None,
            notice: None,
            firmware: "not loaded".into(),
            auto: true,
            firmware_path: None,
            scan_phase: None,
            scan_mode: None,
            scan_dir: None,
            scan_status: None,
            dx: DxLive::default(),
            open_roll: None,
            log: Vec::new(),
            act: Default::default(),
            batch_dir: None,
            finished_roll: None,
            more_into: None,
            roll_open: None,
        }
    }
}

/// What to do when the user closes the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Close {
    /// Nothing is running: end the program (the worker is shut down on the way out).
    Now,
    /// A job runs: a Stop was requested (the caller calls `Worker::stop`), keep the window until
    /// [`AppState::ready_to_close`].
    AfterStop,
}

/// The scanner entry the device list is about, if any (a loaded one first).
fn classify(list: &[DeviceEntry]) -> Seen {
    use pakon_fx35::ids::DeviceState as D;
    let mut seen = Seen::Nothing;
    for d in list {
        let Some(st) = d.state else { continue };
        // nusb lists only devices with a bound driver; on Windows anything but WinUSB is no use.
        if let Some(drv) = &d.driver
            && cfg!(windows)
            && !drv.eq_ignore_ascii_case("winusb")
        {
            seen = Seen::NeedsDriver(drv.clone());
            continue;
        }
        match st {
            D::F135Ready { .. } => return Seen::Loaded,
            D::Unloaded { .. } if !matches!(seen, Seen::NeedsDriver(_)) => seen = Seen::Unloaded,
            _ => {}
        }
    }
    seen
}

impl AppState {
    pub fn state(&self) -> State {
        if self.stop_requested && matches!(self.started, Some(JobKind::Scan | JobKind::Calibrate | JobKind::Advance)) {
            return State::Stopping;
        }
        match self.pending {
            Some(JobKind::LoadFirmware) => return State::Loading,
            Some(JobKind::Connect) => return State::Connecting,
            Some(JobKind::Calibrate) => return State::Calibrating,
            Some(JobKind::Scan) => return if self.scanning { State::Scanning } else { State::Calibrating },
            Some(JobKind::LampOff) => return State::LampOff,
            Some(JobKind::Advance) => return State::Advancing,
            None => {}
        }
        if self.connected {
            return if self.fault().is_some() { State::Fault } else { State::Ready };
        }
        match self.seen {
            Seen::Nothing => State::NoDevice,
            Seen::NeedsDriver(_) => State::NeedsDriver,
            Seen::Unloaded => State::Unloaded,
            Seen::Loaded => State::Loaded,
        }
    }

    pub fn fault(&self) -> Option<&str> {
        self.status.as_ref().and_then(|s| s.fault_latched.as_deref())
    }

    // ---- what the buttons may do ----

    pub fn can_load_firmware(&self) -> bool {
        self.state() == State::Unloaded
    }
    pub fn can_connect(&self) -> bool {
        self.state() == State::Loaded
    }
    pub fn can_disconnect(&self) -> bool {
        matches!(self.state(), State::Ready | State::Fault)
    }
    /// Lamp off: Ready and Fault (during a job, Stop is the lamp-off path).
    pub fn can_lamp_off(&self) -> bool {
        matches!(self.state(), State::Ready | State::Fault)
    }
    /// Stop: while a scan, calibration or film advance runs (also while stopping).
    pub fn can_stop(&self) -> bool {
        matches!(self.started, Some(JobKind::Scan | JobKind::Calibrate | JobKind::Advance))
    }
    /// Done (finish the roll): while a cut-strips scan runs, until Stop or Done was pressed.
    pub fn can_done(&self) -> bool {
        self.started == Some(JobKind::Scan) && self.cut && !self.stop_requested && !self.done_requested
    }
    /// The user pressed Done: `true` if the running scan should be told.
    pub fn done(&mut self) -> bool {
        if !self.can_done() {
            return false;
        }
        self.done_requested = true;
        self.activity = "Finishing the roll...".into();
        true
    }
    /// Advance film: when ready (not during a job).
    pub fn can_advance(&self) -> bool {
        self.state() == State::Ready
    }
    pub fn can_scan(&self) -> bool {
        self.state() == State::Ready
    }

    // ---- user actions ----

    /// `path`: a firmware file, or `None` for our own embedded firmware.
    pub fn load_firmware(&mut self, path: Option<PathBuf>) -> Option<Command> {
        if !self.can_load_firmware() {
            return None;
        }
        self.begin(JobKind::LoadFirmware, "Starting the scanner...");
        Some(Command::LoadFirmware { path, verify: false })
    }

    pub fn connect(&mut self) -> Option<Command> {
        if !self.can_connect() {
            return None;
        }
        self.begin(JobKind::Connect, "Connecting...");
        Some(Command::Connect)
    }

    pub fn disconnect(&mut self) -> Option<Command> {
        let c = self.can_disconnect().then_some(Command::Disconnect)?;
        // The user's choice: no automatic reconnect until the scanner goes away and comes back.
        self.auto = false;
        Some(c)
    }

    /// The automatic next step, if any: load the firmware into a waiting scanner, or connect to a
    /// loaded one. Only while idle and not connected.
    pub fn auto_step(&mut self) -> Option<Command> {
        if !self.auto || self.pending.is_some() || self.connected {
            return None;
        }
        match self.seen {
            Seen::Loaded => self.connect(),
            Seen::Unloaded => self.load_firmware(self.firmware_path.clone()),
            _ => None,
        }
    }

    pub fn lamp_off(&mut self) -> Option<Command> {
        if !self.can_lamp_off() {
            return None;
        }
        self.begin(JobKind::LampOff, "Turning the lamp off...");
        Some(Command::LampOff)
    }

    /// Advance film: run the transport forward for up to `ms` (Kodak's Advance Film); Stop ends
    /// it early.
    pub fn advance(&mut self, ms: u32) -> Option<Command> {
        if !self.can_advance() {
            return None;
        }
        self.begin(JobKind::Advance, "Advancing the film: press Stop when it is out.");
        self.notice = None;
        Some(Command::Advance { ms })
    }

    pub fn dismiss_notice(&mut self) {
        self.notice = None;
    }

    /// The cut-strips roll "Scan more" would add to: the roll open on the Roll screen, else the
    /// last scan's folder, when it is a cut-strips roll.
    pub fn more_target(&self) -> Option<&Path> {
        let cut = |d: &&Path| pakon_fx35::pack::exists(&d.join(pakon_fx35::roll::ROLL_FILE));
        if self.scanning {
            return None;
        }
        self.roll_open.as_deref().filter(cut).or_else(|| self.scan_dir.as_deref().filter(cut))
    }

    /// Start scan: into `dir` (a new folder, see [`new_scan_dir`]).
    pub fn scan(&mut self, dir: PathBuf, opts: job::ScanOpts) -> Option<Command> {
        if !self.can_scan() {
            return None;
        }
        self.more_into = None;
        self.begin(JobKind::Scan, "Starting the scan...");
        self.scan_phase = Some(ScanPhase::WarmingUp);
        self.scan_mode = Some(opts.mode);
        self.scan_dir = Some(dir.clone());
        self.scan_status = None;
        self.cut = opts.limits.strips.is_some();
        self.done_requested = false;
        self.strips_scanned = 0;
        self.dx = DxLive::start_ir(opts.mode, opts.limits.ir);
        self.message.clear();
        Some(Command::Scan { dir, opts })
    }

    /// The scan's progress in plain words (empty when there is nothing to say).
    pub fn progress_text(&self) -> String {
        let (Some(ph), Some(s)) = (self.scan_phase, &self.scan_status) else {
            return String::new();
        };
        let t = s.elapsed.as_secs();
        let clock = format!("{}:{:02}", t / 60, t % 60);
        match ph {
            ScanPhase::WaitingForFilm => format!("Waiting for film: {clock}"),
            ScanPhase::Scanning | ScanPhase::Finishing => {
                let pitch = self.scan_mode.map(|m| m.res.format().pitch).unwrap_or(1).max(1);
                let frames = s.stored as f64 / pitch as f64;
                format!("About {frames:.1} frames of film scanned, {clock}")
            }
            _ => String::new(),
        }
    }

    /// A finished scan the window should open on the Roll screen (once).
    pub fn take_open_roll(&mut self) -> Option<PathBuf> {
        self.open_roll.take()
    }

    /// A finished roll with frames, for the automatic export (once).
    pub fn take_finished_roll(&mut self) -> Option<PathBuf> {
        self.finished_roll.take()
    }

    /// One activity line, stamped with the local time (also used for export progress).
    pub fn log_line(&mut self, text: &str) {
        self.log.push(format!("{}  {text}", job::activity::now_text()));
        if self.log.len() > LOG_MAX {
            let cut = self.log.len() - LOG_MAX;
            self.log.drain(..cut);
        }
    }

    /// The activity panel's text (newest last).
    pub fn log_text(&self) -> String {
        self.log.join("\n")
    }

    /// The warm state (hot start) in plain words, or empty when the scanner is cold.
    pub fn warm_text(&self) -> String {
        match self.status.as_ref().and_then(|s| s.warm) {
            Some(w) => {
                let t = w.left.as_secs();
                format!(
                    "Warm: ready for the next {} roll without calibrating ({}:{:02} left)",
                    w.mode.res.name(),
                    t / 60,
                    t % 60
                )
            }
            None => String::new(),
        }
    }

    /// Batch: the folder of the next roll (`roll_NN` in the batch folder), starting a new batch
    /// folder `<root>/<stamp>_batch` if none is open. `None`: no folder could be made.
    pub fn next_batch_roll(&mut self, root: &Path, stamp: &str) -> Option<PathBuf> {
        if self.batch_dir.is_none() {
            self.batch_dir = new_scan_dir(root, &format!("{stamp}_batch"));
        }
        // Packed: `roll_NN.fx35`.
        job::next_roll_dir(self.batch_dir.as_ref()?).ok().map(|p| p.with_extension(pakon_fx35::pack::EXT))
    }

    /// End the open batch: the next roll in batch mode starts a new batch folder.
    pub fn new_batch(&mut self) {
        if let Some(b) = self.batch_dir.take() {
            self.log_line(&format!("batch closed: {}", b.display()));
        }
    }

    /// Calibrate at a mode's resolution (milestone 9 UI).
    #[allow(dead_code)]
    pub fn calibrate(&mut self, mode: Mode) -> Option<Command> {
        if !self.can_scan() {
            return None;
        }
        self.begin(JobKind::Calibrate, "Calibrating...");
        Some(Command::Calibrate(mode))
    }

    /// The Stop button. `true`: the caller must call `Worker::stop()` (token only, never blocks).
    pub fn stop(&mut self) -> bool {
        if !self.can_stop() {
            return false;
        }
        self.stop_requested = true;
        self.activity = "Stopping: turning the lamp off and stopping the film...".into();
        true
    }

    /// Development: the connection to the simulated scanner was asked for (`Command::ConnectSim`).
    #[cfg(feature = "sim")]
    pub fn begin_connect_sim(&mut self) {
        self.begin(JobKind::Connect, "Connecting to the simulated scanner...");
    }

    /// The live readings in plain words, one per line (idle poll), for the scanner status panel.
    pub fn status_text(&self) -> String {
        let Some(s) = &self.status else {
            return String::new();
        };
        let c = |v: u16| format!("{:.1} \u{b0}C", f64::from(v) / 16.0);
        let lamp = if s.leds_off_confirmed {
            "Lamp: off"
        } else if s.warm.is_some() {
            "Lamp: on (kept warm for the next roll)"
        } else {
            "Lamp: on or not confirmed off"
        };
        let mut t = format!(
            "{lamp}\nLamp temperature: {} (target {})\nScanner temperature: {}",
            c(s.lamp.lamp),
            c(s.lamp.setpoint),
            c(s.lamp.board),
        );
        let warm = self.warm_text();
        if !warm.is_empty() {
            t.push_str(&format!("\n{warm}"));
        }
        for cond in &s.conditions {
            t.push_str(&format!("\n{}{}", if cond.fault { "Problem: " } else { "Warning: " }, cond.what));
        }
        if let Some(f) = &s.fault_latched {
            t.push_str(&format!("\nProblem: {f}. Switch the scanner off and on again."));
        }
        t
    }

    pub fn dismiss_modal(&mut self) {
        self.modal = None;
    }

    /// The window's close button.
    pub fn close_requested(&mut self) -> Close {
        if self.pending.is_none() {
            return Close::Now;
        }
        self.closing = true;
        if self.can_stop() {
            self.stop_requested = true;
        }
        self.activity = "Closing: waiting for the scanner to turn the lamp off and stop the film...".into();
        Close::AfterStop
    }

    /// After [`Close::AfterStop`]: the job has ended, the window may go.
    pub fn ready_to_close(&self) -> bool {
        self.closing && self.pending.is_none()
    }

    /// The close wait ran out: the stop path was not confirmed.
    pub fn close_timed_out(&mut self) {
        self.modal = Some(format!(
            "The scanner has not confirmed within {CLOSE_WAIT_SECS} s that it stopped. {STOP_FAILED_ADVICE}"
        ));
    }

    fn begin(&mut self, kind: JobKind, what: &str) {
        self.pending = Some(kind);
        self.started = None;
        self.scanning = false;
        self.stop_requested = false;
        self.fw_progress = None;
        self.activity = what.into();
    }

    // ---- worker events ----

    /// Apply one worker event. Returns a command to send in answer, if any.
    pub fn on_event(&mut self, ev: &Event) -> Option<Command> {
        match ev {
            Event::Devices(list) => {
                self.seen = classify(list);
                if self.seen == Seen::Nothing && !self.connected {
                    self.auto = true;
                }
                self.auto_step()
            }
            Event::Connected { model, unit } => {
                self.connected = true;
                self.model = Some(*model);
                self.unit = Some(*unit);
                None
            }
            Event::Disconnected { why } => {
                self.connected = false;
                self.model = None;
                self.unit = None;
                self.status = None;
                self.pending = None;
                self.started = None;
                self.stop_requested = false;
                self.scanning = false;
                self.scan_phase = None;
                self.dx.finish();
                self.activity.clear();
                self.message = format!("Disconnected: {why}");
                self.log_line(&format!("disconnected: {why}"));
                Some(Command::Refresh)
            }
            Event::JobStarted(kind) => {
                self.pending = Some(*kind);
                self.started = Some(*kind);
                if *kind == JobKind::Scan {
                    self.set_phase(ScanPhase::WarmingUp);
                }
                None
            }
            Event::Job(j) => {
                if let Some(t) = self.act.text(j) {
                    self.log_line(&t);
                }
                self.on_job_event(j);
                None
            }
            Event::Status(s) => {
                self.status = Some(s.clone());
                None
            }
            Event::JobFinished(r) => {
                self.on_finished(r);
                self.auto_step()
            }
        }
    }

    fn on_job_event(&mut self, j: &job::Event) {
        use job::Event as J;
        match j {
            J::FirmwareLoading { .. } => self.activity = "Starting the scanner...".into(),
            J::FirmwareProgress { done, total } => self.fw_progress = Some((*done, *total)),
            J::FirmwareStarted { .. } => self.activity = "Starting the scanner: waiting for it to restart...".into(),
            J::Eeprom { .. } => self.activity = "Connecting: reading the scanner's calibration...".into(),
            J::ScanStarted(_) => {
                self.scanning = true;
                self.set_phase(ScanPhase::WaitingForFilm);
            }
            J::ScanProgress(s) => {
                self.scan_status = Some(s.clone());
                if !matches!(s.film, scan::Film::Gate) && self.scan_phase == Some(ScanPhase::WaitingForFilm) {
                    self.set_phase(ScanPhase::Scanning);
                }
            }
            J::Phase(p) => {
                if self.scan_phase.is_some() {
                    match p {
                        job::Phase::Guide(g) => self.dx.guide(g),
                        _ => {
                            if self.scan_phase == Some(ScanPhase::WarmingUp) {
                                self.set_phase(ScanPhase::Calibrating);
                            }
                        }
                    }
                } else if !self.scanning && !self.stop_requested {
                    self.activity = "Calibrating: warming up the lamp and measuring...".into();
                }
            }
            // A scan's summary lines come after its stop path: the files are being written.
            J::Note(_) if self.scanning => self.set_phase(ScanPhase::Finishing),
            J::Warning(w) => self.message = format!("Warning: {w}"),
            // A job's own poll ticks keep the status panel current while it runs (the idle poll
            // pauses then). The fault latch is the worker thread's: keep the last one reported.
            J::Tick(t) => {
                let fault_latched = self.status.as_ref().and_then(|s| s.fault_latched.clone());
                self.status = Some(DeviceStatus {
                    fx2_status: t.fx2_status,
                    lamp: t.reading,
                    leds_off_confirmed: t.reading.status & pakon_fx35::session::lamp::LAMP_STATUS_CURRENTS_ZERO != 0,
                    conditions: t.conditions.clone(),
                    fault_latched,
                    warm: None,
                });
            }
            // Hot start: the idle status says what is left; the activity log has the words.
            J::Warm(job::WarmChange::Ended { .. }) => {
                if let Some(s) = self.status.as_mut() {
                    s.warm = None;
                }
            }
            J::Warm(_) => {}
            J::Dx(d) => self.dx.push(d),
            // Cut strips: between strips the transport waits for the next one.
            J::StripWaiting { index } => {
                if *index > 1 {
                    self.scan_phase = Some(ScanPhase::WaitingForFilm);
                    if !self.stop_requested {
                        self.activity = format!("Strip {} scanned \u{2014} feed the next strip or press Done", index - 1);
                    }
                }
            }
            J::StripScanned { index, .. } => {
                self.strips_scanned = *index;
                if !self.stop_requested {
                    self.activity = format!("Strip {index} scanned \u{2014} feed the next strip or press Done");
                }
            }
            J::Step(_) | J::Note(_) | J::Lines(_) => {}
        }
    }

    fn set_phase(&mut self, p: ScanPhase) {
        self.scan_phase = Some(p);
        if !self.stop_requested {
            self.activity = p.text().into();
        }
    }

    fn on_finished(&mut self, r: &JobResult) {
        let real = self.started == Some(r.kind);
        if !real && self.pending.is_some_and(|p| p != r.kind) {
            // A refusal of a command that was queued behind the running job.
            if let Err(e) = &r.outcome {
                self.message = e.to_string();
            }
            return;
        }
        let was_stopping = self.stop_requested;
        if r.kind == JobKind::Scan {
            self.dx.finish();
        }
        self.pending = None;
        self.started = None;
        self.scanning = false;
        self.stop_requested = false;
        self.fw_progress = None;
        self.activity.clear();
        self.scan_phase = None;
        match &r.outcome {
            Ok(done) => self.on_done(done, was_stopping),
            Err(e) => self.on_error(r.kind, e),
        }
        if r.panicked {
            self.message = format!("{} (the job panicked; the emergency stop ran)", self.message);
        }
    }

    fn on_done(&mut self, done: &JobDone, was_stopping: bool) {
        match done {
            JobDone::Firmware(f) => {
                self.firmware = format!("{} loaded", f.name);
                self.seen = Seen::Loaded;
                self.message = "Scanner started.".into();
            }
            JobDone::Connected { model, unit } => {
                self.connected = true;
                self.model = Some(*model);
                self.unit = Some(*unit);
                self.message = format!("Connected to the {}.", model_name(*model));
            }
            JobDone::LampOff(_) => {
                self.message = "Lamp off (confirmed by the scanner).".into();
            }
            JobDone::Advanced(a) => {
                self.message = format!(
                    "Film advanced for {:.1} s{}; the motor is stopped.",
                    a.ran_ms as f64 / 1000.0,
                    if a.stopped { " (stopped by you)" } else { "" }
                );
            }
            JobDone::Calibrated(_) => {
                self.message = if was_stopping { "Calibration stopped; lamp off." } else { "Calibration done." }.into();
            }
            JobDone::Scanned(d) => {
                self.dx.soft(d.dx_soft.as_ref());
                let mut dir = d.dir.clone();
                // Scan more: the new strips join the roll they were scanned for.
                if let Some(target) = self.more_into.take() {
                    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    // A packed roll: the scan wrote its strips straight into it.
                    if target == d.dir {
                        self.scan_dir = Some(target.clone());
                        if d.strips == 0 {
                            self.message = format!("No more film was scanned; the roll {name} is unchanged.");
                            return;
                        }
                        self.log_line(&format!("added {} strip(s) to {}", d.strips, target.display()));
                    } else if d.strips == 0 {
                        let _ = std::fs::remove_dir_all(&d.dir);
                        self.scan_dir = Some(target);
                        self.message = format!("No more film was scanned; the roll {name} is unchanged.");
                        return;
                    } else {
                        match pakon_fx35::roll::append_strips(&target, &d.dir) {
                            Ok(added) => {
                                self.log_line(&format!("added {} to {}", added.join(", "), target.display()));
                                dir = target.clone();
                                self.scan_dir = Some(target);
                            }
                            Err(e) => {
                                self.message = format!("The new strips could not be added to the roll {name}: {e}. They are saved in {}.", d.dir.display());
                                self.notice = Some(self.message.clone());
                                return;
                            }
                        }
                    }
                }
                let folder = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let head = match (was_stopping, end_words(&d.end)) {
                    (true, _) => "Scan stopped by the user; lamp off, film stopped".to_string(),
                    (false, None) => "Scan finished".to_string(),
                    (false, Some(w)) => format!("Scan ended: {w}"),
                };
                self.log_line(&format!("saved in {}", dir.display()));
                self.message = if d.frameable {
                    self.open_roll = Some(dir.clone());
                    self.finished_roll = Some(dir.clone());
                    format!("{head}. Saved in the folder {folder}.")
                } else if d.status.stored == 0 {
                    format!("{head}. No film was scanned (folder {folder}).")
                } else {
                    format!("{head}. Too little film was scanned to find frames (folder {folder}).")
                };
                // An unexpected end must be seen: a notice that stays until dismissed.
                if !was_stopping && let Some(w) = end_words(&d.end) {
                    // The film had started and did not run out: part of it may still be inside.
                    let film_left = d.status.stored > 0;
                    self.notice = Some(format!(
                        "The scan ended early: {w}.\n\nWhat was scanned is saved in the folder {folder}.{}",
                        if film_left {
                            "\n\nThe rest of the film may still be in the scanner: use Advance film to move it out."
                        } else {
                            ""
                        }
                    ));
                }
            }
        }
    }

    fn on_error(&mut self, kind: JobKind, e: &JobError) {
        self.message = e.to_string();
        // A failed "Scan more" leaves its strips in their own folder; the roll stays as it was.
        if kind == JobKind::Scan {
            self.more_into = None;
        }
        // The session's text names packets and registers: it goes to the log; the window says
        // what happened in plain words (the stop path's own failure is the modal below).
        if matches!(kind, JobKind::Scan | JobKind::Calibrate) && matches!(e, JobError::Failed(_) | JobError::File { .. }) {
            eprintln!("[job] {kind:?} failed: {e}");
            self.message = format!(
                "The {} stopped because of a problem; the lamp was turned off and the film stopped. The details are in the log.",
                if kind == JobKind::Scan { "scan" } else { "calibration" }
            );
            self.notice = Some(self.message.clone());
        }
        if kind == JobKind::Advance && !matches!(e, JobError::StopFailed(_)) {
            self.notice = Some(format!("The film could not be advanced: {e}"));
        }
        // A failed load or connect is not retried by itself (no retry loop): the buttons stay.
        if matches!(kind, JobKind::LoadFirmware | JobKind::Connect) {
            self.auto = false;
        }
        if matches!(e, JobError::StopFailed(_)) {
            self.modal = Some(format!("{e}\n\n{STOP_FAILED_ADVICE}"));
        }
        // After a failed load the device list decides again (still waiting, or gone).
        if kind == JobKind::LoadFirmware {
            self.firmware = "load failed".into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pakon_fx35::ids::DeviceState;
    use pakon_fx35::job::FirmwareLoaded;
    use pakon_fx35::session::lamp::LampReading;
    use pakon_fx35::session::scan::EXAMPLE_UNIT;
    use std::time::Duration;

    fn entry(pid: u16, driver: &str) -> DeviceEntry {
        DeviceEntry {
            vid: 0x0F05,
            pid,
            bcd_device: 0xAA07,
            bus_id: "1".into(),
            port_chain: vec![1],
            driver: Some(driver.into()),
            state: DeviceState::classify(0x0F05, pid, 0xAA07),
        }
    }

    fn status(fault: Option<&str>) -> DeviceStatus {
        DeviceStatus {
            fx2_status: 0,
            lamp: LampReading { status: 0, setpoint: 0, lamp: 0, board: 0 },
            leds_off_confirmed: true,
            conditions: Vec::new(),
            fault_latched: fault.map(String::from),
            warm: None,
        }
    }

    /// Hot start and batch in the window's state: the warm status line with the time left, the
    /// activity log from the job events, batch folders `<stamp>_batch/roll_01`, `roll_02`.
    #[test]
    fn warm_status_activity_log_and_batch_folders() {
        let mut s = connected_ready();
        let mut st = status(None);
        st.leds_off_confirmed = false;
        st.warm = Some(job::WarmInfo {
            mode: Mode::default(),
            ir: false,
            left: Duration::from_secs(272),
            age: Duration::from_secs(30),
        });
        s.on_event(&Event::Status(st));
        assert!(s.status_text().contains("kept warm") && s.warm_text().contains("4:32 left"), "{}", s.status_text());
        s.on_event(&Event::Job(job::Event::Warm(job::WarmChange::HotStart { age: Duration::from_secs(30) })));
        s.on_event(&Event::Job(job::Event::Warm(job::WarmChange::Ended { why: "idle for 300 s".into(), confirmed: true })));
        assert!(s.warm_text().is_empty());
        let log = s.log_text();
        assert!(log.contains("hot start") && log.contains("LEDs off, confirmed"), "{log}");
        let root = std::env::temp_dir().join(format!("pakon-gui-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let r1 = s.next_batch_roll(&root, "2026-12-10_2300").unwrap();
        // Packed rolls: roll_NN.fx35.
        std::fs::write(&r1, b"").unwrap();
        let r2 = s.next_batch_roll(&root, "2026-12-10_2310").unwrap();
        assert_eq!(r1, root.join("2026-12-10_2300_batch").join("roll_01.fx35"));
        assert_eq!(r2, root.join("2026-12-10_2300_batch").join("roll_02.fx35"));
        s.new_batch();
        assert_eq!(s.next_batch_roll(&root, "2026-12-10_2320").unwrap(), root.join("2026-12-10_2320_batch").join("roll_01.fx35"));
        let _ = std::fs::remove_dir_all(&root);
    }

    fn finished(kind: JobKind, outcome: Result<JobDone, JobError>) -> Event {
        Event::JobFinished(JobResult { kind, outcome, panicked: false })
    }

    /// The buttons-only machine (the automatic steps are tested on their own).
    fn manual() -> AppState {
        AppState { auto: false, ..AppState::default() }
    }

    /// A scanner that shows up unloaded gets the firmware, then the connection, by itself; after
    /// a Disconnect nothing reconnects until the scanner has gone from the list; a failed
    /// automatic step is not retried.
    #[test]
    fn loads_and_connects_by_itself() {
        // No settings at all: our own embedded firmware is loaded.
        let mut s = AppState::default();
        let c = s.on_event(&Event::Devices(vec![entry(0xF235, "WinUSB")]));
        assert!(matches!(c, Some(Command::LoadFirmware { path: None, .. })));
        s.on_event(&Event::JobStarted(JobKind::LoadFirmware));
        assert!(s.on_event(&Event::Devices(vec![entry(0xF135, "WinUSB")])).is_none(), "busy");
        let c = s.on_event(&finished(
            JobKind::LoadFirmware,
            Ok(JobDone::Firmware(FirmwareLoaded {
                name: "Pakon7.hex",
                after: Duration::from_secs(2),
                bcd_device: 0xAA07,
                driver: Some("WinUSB".into()),
            })),
        ));
        assert!(matches!(c, Some(Command::Connect)));
        s.on_event(&Event::JobStarted(JobKind::Connect));
        s.on_event(&finished(
            JobKind::Connect,
            Ok(JobDone::Connected { model: Model::Plus, unit: EXAMPLE_UNIT }),
        ));
        assert_eq!(s.state(), State::Ready);

        s.disconnect().unwrap();
        s.on_event(&Event::Disconnected { why: "requested".into() });
        assert!(s.on_event(&Event::Devices(vec![entry(0xF135, "WinUSB")])).is_none());
        assert!(s.on_event(&Event::Devices(vec![])).is_none());
        assert!(matches!(s.on_event(&Event::Devices(vec![entry(0xF135, "WinUSB")])), Some(Command::Connect)));
        s.on_event(&Event::JobStarted(JobKind::Connect));
        let again = s.on_event(&finished(
            JobKind::Connect,
            Err(JobError::Usb(pakon_fx35::usb::UsbError::NotFound)),
        ));
        assert!(again.is_none() && s.on_event(&Event::Devices(vec![entry(0xF135, "WinUSB")])).is_none());
    }

    fn connected_ready() -> AppState {
        let mut s = manual();
        s.on_event(&Event::Devices(vec![entry(0xF135, "WinUSB")]));
        assert!(s.connect().is_some());
        s.on_event(&Event::JobStarted(JobKind::Connect));
        s.on_event(&Event::Connected { model: Model::Plus, unit: EXAMPLE_UNIT });
        s.on_event(&finished(
            JobKind::Connect,
            Ok(JobDone::Connected { model: Model::Plus, unit: EXAMPLE_UNIT }),
        ));
        s
    }

    /// The whole way up: no device, firmware needed, load, connect; then disconnect.
    #[test]
    fn firmware_load_connect_and_disconnect() {
        let mut s = manual();
        assert_eq!(s.state(), State::NoDevice);
        assert!(s.load_firmware(None).is_none(), "nothing to load into");

        s.on_event(&Event::Devices(vec![entry(0xF235, "WinUSB")]));
        assert_eq!(s.state(), State::Unloaded);
        assert!(!s.can_connect());
        let Some(Command::LoadFirmware { verify: false, .. }) = s.load_firmware(Some("Pakon7.hex".into())) else {
            panic!("load firmware command")
        };
        assert_eq!(s.state(), State::Loading);
        assert!(s.load_firmware(None).is_none(), "no second load while loading");
        s.on_event(&Event::JobStarted(JobKind::LoadFirmware));
        s.on_event(&Event::Job(job::Event::FirmwareProgress { done: 3, total: 10 }));
        assert_eq!(s.fw_progress, Some((3, 10)));
        s.on_event(&finished(
            JobKind::LoadFirmware,
            Ok(JobDone::Firmware(FirmwareLoaded {
                name: "Pakon7.hex",
                after: Duration::from_secs(2),
                bcd_device: 0xAA07,
                driver: Some("WinUSB".into()),
            })),
        ));
        assert_eq!(s.state(), State::Loaded);
        assert_eq!(s.firmware, "Pakon7.hex loaded");

        assert!(matches!(s.connect(), Some(Command::Connect)));
        assert_eq!(s.state(), State::Connecting);
        s.on_event(&Event::JobStarted(JobKind::Connect));
        s.on_event(&Event::Connected { model: Model::Plus, unit: EXAMPLE_UNIT });
        s.on_event(&finished(
            JobKind::Connect,
            Ok(JobDone::Connected { model: Model::Plus, unit: EXAMPLE_UNIT }),
        ));
        assert_eq!(s.state(), State::Ready);
        assert!(s.can_lamp_off() && s.can_disconnect() && !s.can_stop());
        // The device list does not move a connected state.
        s.on_event(&Event::Devices(vec![]));
        assert_eq!(s.state(), State::Ready);

        assert!(matches!(s.disconnect(), Some(Command::Disconnect)));
        let again = s.on_event(&Event::Disconnected { why: "requested".into() });
        assert!(matches!(again, Some(Command::Refresh)));
        assert_eq!(s.state(), State::NoDevice);
    }

    #[test]
    fn failed_connect_and_driver_problems_fall_back_to_the_device_list() {
        let mut s = manual();
        s.on_event(&Event::Devices(vec![entry(0xF135, "WinUSB")]));
        s.connect();
        s.on_event(&Event::JobStarted(JobKind::Connect));
        s.on_event(&finished(
            JobKind::Connect,
            Err(JobError::Usb(pakon_fx35::usb::UsbError::NotFound)),
        ));
        assert_eq!(s.state(), State::Loaded);
        assert!(!s.message.is_empty() && s.modal.is_none());

        if cfg!(windows) {
            s.on_event(&Event::Devices(vec![entry(0xF235, "usbccgp")]));
            assert_eq!(s.state(), State::NeedsDriver);
            assert!(s.load_firmware(None).is_none());
        }
    }

    /// Stop is only allowed once the job started, ends in Ready, and a failed stop path is a
    /// modal that stays until dismissed.
    #[test]
    fn stop_during_a_scan_and_a_failed_stop_path() {
        let mut s = connected_ready();
        let opts = job::ScanOpts { mode: Mode::default(), limits: scan::Limits::default() };
        assert!(matches!(s.scan("out".into(), opts), Some(Command::Scan { .. })));
        assert_eq!(s.state(), State::Calibrating);
        assert!(!s.stop(), "the worker has not started the job: a stop could be lost");
        s.on_event(&Event::JobStarted(JobKind::Scan));
        assert!(s.can_stop());
        assert!(s.stop());
        assert_eq!(s.state(), State::Stopping);
        assert!(s.can_stop(), "Stop stays enabled while stopping");

        s.on_event(&finished(
            JobKind::Scan,
            Err(JobError::StopFailed("LEDs not confirmed off".into())),
        ));
        assert_eq!(s.state(), State::Ready, "the connection stays open, the poll shows the LEDs");
        let m = s.modal.clone().expect("modal");
        assert!(m.contains("STOP PATH FAILED") || m.contains("LEDs not confirmed"));
        assert!(m.contains("power") || m.contains("switch"));
        s.dismiss_modal();
        assert!(s.modal.is_none());
    }

    #[test]
    fn scanning_phase_and_commands_refused_behind_a_job() {
        let mut s = connected_ready();
        let opts = job::ScanOpts { mode: Mode::default(), limits: scan::Limits::default() };
        s.scan("out".into(), opts).unwrap();
        s.on_event(&Event::JobStarted(JobKind::Scan));
        assert_eq!(s.state(), State::Calibrating);
        assert!(s.lamp_off().is_none() && s.disconnect().is_none(), "Stop is the lamp-off path");
        // A refusal for a queued-behind command does not end the running job.
        s.on_event(&finished(JobKind::LampOff, Err(JobError::Refused("busy".into()))));
        assert_eq!(s.state(), State::Calibrating);
    }

    #[test]
    fn fault_blocks_scan_but_allows_lamp_off() {
        let mut s = connected_ready();
        s.on_event(&Event::Status(status(None)));
        assert_eq!(s.state(), State::Ready);
        s.on_event(&Event::Status(status(Some("PIC fault latched"))));
        assert_eq!(s.state(), State::Fault);
        assert!(!s.can_scan() && s.can_lamp_off() && s.can_disconnect());
        assert!(matches!(s.lamp_off(), Some(Command::LampOff)));
        assert_eq!(s.state(), State::LampOff);
        s.on_event(&Event::JobStarted(JobKind::LampOff));
        s.on_event(&finished(JobKind::LampOff, Ok(JobDone::LampOff(job::LampOff { model: Model::Plus, reads: 2 }))));
        assert_eq!(s.state(), State::Fault, "the latch stays until a power cycle");
        // Power cycle: the connection ends, a new connection has a fresh latch.
        s.on_event(&Event::Disconnected { why: "poll failed".into() });
        assert!(s.fault().is_none());
    }

    #[test]
    fn closing_during_a_job_waits_for_its_end() {
        let mut s = connected_ready();
        assert_eq!(s.close_requested(), Close::Now);

        let opts = job::ScanOpts { mode: Mode::default(), limits: scan::Limits::default() };
        s.scan("out".into(), opts).unwrap();
        s.on_event(&Event::JobStarted(JobKind::Scan));
        assert_eq!(s.close_requested(), Close::AfterStop);
        assert!(s.stop_requested && !s.ready_to_close());
        s.on_event(&finished(
            JobKind::Scan,
            Ok(JobDone::Scanned(job::ScanDone {
                dir: "out".into(),
                model: Model::Plus,
                end: scan::End::UserStop,
                status: scan::Status {
                    lines: 10,
                    stored: 10,
                    film: scan::Film::Gate,
                    transfers: 1,
                    timeouts: 0,
                    elapsed: Duration::from_secs(1),
                    markers_ok: true,
                },
                frameable: false,
                dx_soft: None,
                strips: 0,
            })),
        ));
        assert!(s.ready_to_close());
        assert!(s.message.contains("stopped by the user"));
    }

    /// Seen on hardware: a scan that ended on its line limit only said so in the status line, and
    /// the film stayed half inside. An early end is now a notice that stays until dismissed and
    /// points at Advance film; Advance film runs as a job that Stop ends.
    #[test]
    fn early_end_notice_and_advance_film() {
        let mut s = connected_ready();
        let opts = job::ScanOpts { mode: Mode::default(), limits: scan::Limits::default() };
        s.scan("out".into(), opts).unwrap();
        s.on_event(&Event::JobStarted(JobKind::Scan));
        s.on_event(&finished(
            JobKind::Scan,
            Ok(JobDone::Scanned(job::ScanDone {
                dir: "out".into(),
                model: Model::Plus,
                end: scan::End::MaxLines,
                status: scan::Status {
                    lines: 150_000,
                    stored: 97_701,
                    film: scan::Film::Film { start: 52_299 },
                    transfers: 1,
                    timeouts: 0,
                    elapsed: Duration::from_secs(295),
                    markers_ok: true,
                },
                frameable: true,
                dx_soft: None,
                strips: 0,
            })),
        ));
        let n = s.notice.clone().expect("an early end is a notice");
        assert!(n.contains("longer than") && n.contains("Advance film"), "{n}");

        let Some(Command::Advance { ms: 30_000 }) = s.advance(30_000) else { panic!("advance command") };
        assert!(s.notice.is_none() && s.state() == State::Advancing);
        assert!(!s.stop(), "not yet started at the worker");
        s.on_event(&Event::JobStarted(JobKind::Advance));
        assert!(s.stop());
        assert_eq!(s.state(), State::Stopping);
        s.on_event(&finished(
            JobKind::Advance,
            Ok(JobDone::Advanced(pakon_fx35::session::advance::Advanced { model: Model::Plus, ran_ms: 4200, stopped: true })),
        ));
        assert_eq!(s.state(), State::Ready);
        assert!(s.message.contains("4.2 s") && s.message.contains("stopped by you"), "{}", s.message);

        // The user's own Stop is not an early end.
        let opts = job::ScanOpts { mode: Mode::default(), limits: scan::Limits::default() };
        s.scan("out2".into(), opts).unwrap();
        s.on_event(&Event::JobStarted(JobKind::Scan));
        s.stop();
        s.on_event(&finished(
            JobKind::Scan,
            Ok(JobDone::Scanned(job::ScanDone {
                dir: "out2".into(),
                model: Model::Plus,
                end: scan::End::UserStop,
                status: scan::Status {
                    lines: 10,
                    stored: 0,
                    film: scan::Film::Gate,
                    transfers: 1,
                    timeouts: 0,
                    elapsed: Duration::from_secs(1),
                    markers_ok: true,
                },
                frameable: false,
                dx_soft: None,
                strips: 0,
            })),
        ));
        assert!(s.notice.is_none());
    }

    /// The window speaks plain words: the state chip and the readings carry no USB IDs, register
    /// bits or hex (docs/design/gui.md, "Visual design system", wording rules).
    #[test]
    fn state_words_are_plain() {
        let all = [
            State::NoDevice,
            State::NeedsDriver,
            State::Unloaded,
            State::Loading,
            State::Loaded,
            State::Connecting,
            State::Ready,
            State::Calibrating,
            State::Scanning,
            State::LampOff,
            State::Stopping,
            State::Fault,
        ];
        let mut s = connected_ready();
        s.on_event(&Event::Status(status(Some("lamp too hot"))));
        let mut texts: Vec<String> = all.iter().map(|st| st.label().to_string()).collect();
        texts.push(s.status_text());
        texts.push(s.message.clone());
        for t in texts {
            for bad in ["0x", "0F05", "F135", "F235", "FX2", "EEPROM", "LED", "firmware", "Firmware"] {
                assert!(!t.contains(bad), "{t:?} contains {bad:?}");
            }
        }
    }

    /// A scan walks through its phases in plain words, and a frameable result is opened once.
    #[test]
    fn scan_phases_and_the_roll_opened_after() {
        let mut s = connected_ready();
        let opts = job::ScanOpts { mode: Mode::default(), limits: scan::Limits::default() };
        s.scan("out/2026-12-07_1200".into(), opts).unwrap();
        s.on_event(&Event::JobStarted(JobKind::Scan));
        assert_eq!(s.scan_phase, Some(ScanPhase::WarmingUp));
        s.on_event(&Event::Job(job::Event::Phase(job::Phase::LampReady { ticks: 3 })));
        assert_eq!(s.scan_phase, Some(ScanPhase::Calibrating));
        let mut st = scan::Status {
            lines: 10,
            stored: 0,
            film: scan::Film::Gate,
            transfers: 1,
            timeouts: 0,
            elapsed: Duration::from_secs(65),
            markers_ok: true,
        };
        s.on_event(&Event::Job(job::Event::ScanStarted(scan_start_example())));
        s.on_event(&Event::Job(job::Event::ScanProgress(st.clone())));
        assert_eq!(s.scan_phase, Some(ScanPhase::WaitingForFilm));
        assert!(s.activity.contains("Feed the film"));
        assert_eq!(s.progress_text(), "Waiting for film: 1:05");
        st.film = scan::Film::Film { start: 3 };
        st.stored = 6000;
        s.on_event(&Event::Job(job::Event::ScanProgress(st.clone())));
        assert_eq!(s.scan_phase, Some(ScanPhase::Scanning));
        assert!(s.progress_text().starts_with("About 1."), "{}", s.progress_text());
        s.on_event(&Event::Job(job::Event::Note("lines 6000".into())));
        assert_eq!(s.scan_phase, Some(ScanPhase::Finishing));
        s.on_event(&finished(
            JobKind::Scan,
            Ok(JobDone::Scanned(job::ScanDone {
                dir: "out/2026-12-07_1200".into(),
                model: Model::Plus,
                end: scan::End::FilmEnd,
                status: st,
                frameable: true,
                dx_soft: None,
                strips: 0,
            })),
        ));
        assert_eq!(s.state(), State::Ready);
        assert!(s.scan_phase.is_none());
        assert!(s.message.starts_with("Scan finished") && s.message.contains("2026-12-07_1200"), "{}", s.message);
        assert_eq!(s.take_open_roll(), Some(PathBuf::from("out/2026-12-07_1200")));
        assert!(s.take_open_roll().is_none());
    }

    fn scan_start_example() -> job::ScanStart {
        job::ScanStart {
            mode: Mode::default(),
            pixels: 2000,
            stagger: 8,
            on_times: [1, 1, 1],
            open_gate: None,
            speed: 1000,
            tables: std::sync::Arc::new(scan::Tables { dark: Default::default(), bright: Default::default() }),
            matrix: EXAMPLE_UNIT.neg_matrix,
        }
    }

    #[test]
    fn scan_folders_are_never_reused() {
        let root = std::env::temp_dir().join(format!("pakon-gui-dirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let a = new_scan_dir(&root, "2026-12-07_1200").unwrap();
        assert!(a.ends_with("2026-12-07_1200"));
        std::fs::create_dir_all(&a).unwrap();
        let b = new_scan_dir(&root, "2026-12-07_1200").unwrap();
        assert!(b.ends_with("2026-12-07_1200_2"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_close_that_times_out_says_so() {
        let mut s = connected_ready();
        s.close_timed_out();
        assert!(s.modal.unwrap().contains("not confirmed"));
    }
}
