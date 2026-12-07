//! The application state machine (docs/design/gui.md §4.2): pure Rust, no UI, no USB. It is fed
//! the worker's events and the user's actions; actions that need the scanner return the
//! [`Command`] to send. The UI only reads what it exposes.
//!
//! The state is derived: `pending` (a job asked for or running), `connected`, what the OS device
//! list showed last (`seen`) and the fault latch from the last idle status. Commands that arrive
//! at the worker while it is busy are refused there; a refusal (a `JobFinished` with no
//! `JobStarted`) only settles the state again.

use std::path::PathBuf;

use pakon_fx35::job;
use pakon_fx35::session::mode::Mode;
use pakon_fx35::session::{Model, scan};
use pakon_fx35::worker::{Command, DeviceEntry, DeviceStatus, Event, JobDone, JobError, JobKind, JobResult};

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
    /// Firmware state for the device bar.
    pub firmware: String,
    /// Load the firmware and connect by themselves when a scanner shows up. Off after the user
    /// disconnects or an automatic attempt fails, on again when the scanner disappears from the
    /// device list (unplugged or switched off).
    pub auto: bool,
    /// The firmware file an automatic load uses (from the settings).
    pub firmware_path: Option<PathBuf>,
}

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
            closing: false,
            fw_progress: None,
            activity: String::new(),
            message: String::new(),
            modal: None,
            firmware: "not loaded".into(),
            auto: true,
            firmware_path: None,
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
        if self.stop_requested && matches!(self.started, Some(JobKind::Scan | JobKind::Calibrate)) {
            return State::Stopping;
        }
        match self.pending {
            Some(JobKind::LoadFirmware) => return State::Loading,
            Some(JobKind::Connect) => return State::Connecting,
            Some(JobKind::Calibrate) => return State::Calibrating,
            Some(JobKind::Scan) => return if self.scanning { State::Scanning } else { State::Calibrating },
            Some(JobKind::LampOff) => return State::LampOff,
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
    /// Stop: while a scan or calibration runs (also while stopping).
    pub fn can_stop(&self) -> bool {
        matches!(self.started, Some(JobKind::Scan | JobKind::Calibrate))
    }
    pub fn can_scan(&self) -> bool {
        self.state() == State::Ready
    }

    // ---- user actions ----

    pub fn load_firmware(&mut self, path: PathBuf) -> Option<Command> {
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
            Seen::Unloaded => {
                let p = self.firmware_path.clone()?;
                self.load_firmware(p)
            }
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

    /// Scan screen is a placeholder in milestone 6; the machine is complete for milestone 9.
    #[allow(dead_code)]
    pub fn scan(&mut self, dir: PathBuf, opts: job::ScanOpts) -> Option<Command> {
        if !self.can_scan() {
            return None;
        }
        self.begin(JobKind::Scan, "Starting the scan...");
        Some(Command::Scan { dir, opts })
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
        let lamp = if s.leds_off_confirmed { "Lamp: off" } else { "Lamp: on or not confirmed off" };
        let mut t = format!(
            "{lamp}\nLamp temperature: {} (target {})\nScanner temperature: {}",
            c(s.lamp.lamp),
            c(s.lamp.setpoint),
            c(s.lamp.board),
        );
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
                self.activity.clear();
                self.message = format!("Disconnected: {why}");
                Some(Command::Refresh)
            }
            Event::JobStarted(kind) => {
                self.pending = Some(*kind);
                self.started = Some(*kind);
                None
            }
            Event::Job(j) => {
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
                self.activity = "Scanning: waiting for film...".into();
            }
            J::ScanProgress(s) => {
                self.activity = format!("Scanning: {:.0} s", s.elapsed.as_secs_f64());
            }
            J::Phase(_) => {
                if !self.scanning && !self.stop_requested {
                    self.activity = "Calibrating: warming up the lamp and measuring...".into();
                }
            }
            J::Warning(w) => self.message = format!("Warning: {w}"),
            J::Step(_) | J::Tick(_) | J::Note(_) | J::Lines(_) => {}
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
        self.pending = None;
        self.started = None;
        self.scanning = false;
        self.stop_requested = false;
        self.fw_progress = None;
        self.activity.clear();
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
            JobDone::Calibrated(_) => {
                self.message = if was_stopping { "Calibration stopped; lamp off." } else { "Calibration done." }.into();
            }
            JobDone::Scanned(_) => {
                self.message = if was_stopping {
                    "Scan stopped by the user; lamp off, film stopped.".into()
                } else {
                    "Scan finished.".into()
                };
            }
        }
    }

    fn on_error(&mut self, kind: JobKind, e: &JobError) {
        self.message = e.to_string();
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
        }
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
        let mut s = AppState { firmware_path: Some("Pakon7.hex".into()), ..AppState::default() };
        let c = s.on_event(&Event::Devices(vec![entry(0xF235, "WinUSB")]));
        assert!(matches!(c, Some(Command::LoadFirmware { .. })));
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
        assert!(s.load_firmware("Pakon7.hex".into()).is_none(), "nothing to load into");

        s.on_event(&Event::Devices(vec![entry(0xF235, "WinUSB")]));
        assert_eq!(s.state(), State::Unloaded);
        assert!(!s.can_connect());
        let Some(Command::LoadFirmware { verify: false, .. }) = s.load_firmware("Pakon7.hex".into()) else {
            panic!("load firmware command")
        };
        assert_eq!(s.state(), State::Loading);
        assert!(s.load_firmware("again".into()).is_none(), "no second load while loading");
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
            assert!(s.load_firmware("x".into()).is_none());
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
            })),
        ));
        assert!(s.ready_to_close());
        assert!(s.message.contains("stopped by the user"));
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

    #[test]
    fn a_close_that_times_out_says_so() {
        let mut s = connected_ready();
        s.close_timed_out();
        assert!(s.modal.unwrap().contains("not confirmed"));
    }
}
