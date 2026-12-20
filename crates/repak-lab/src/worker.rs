//! The worker: one thread that owns the scanner (or the simulator) for the device's whole session
//! (docs/design/gui.md §2.5). Feature `usb`.
//!
//! * **One thread owns USB.** The [`job::Connected`] is created, used and dropped on the worker
//!   thread only, so the lamp fault latch (`session::lamp`, thread-local) stays correct across
//!   jobs. Nothing else in the process may call into `session` for the same device.
//! * **Commands** ([`Command`]) go in through an mpsc channel; there is no job queue: a job command
//!   that arrives while a job runs is answered with a `Refused` [`Event::JobFinished`] once that job
//!   is over; `Disconnect` and `Shutdown` that arrive meanwhile are carried out after it.
//!   [`Worker::stop`] sets the job's [`StopToken`] and never blocks: the job then takes its
//!   session's own clean stop path (EP6 cancelled, acquire off, LEDs off confirmed by 0x83 bit 4,
//!   ResetFifos, motor stop, front LED).
//! * **Events** go out through a queue ([`EventRx`]) that never blocks the worker: control events
//!   are always kept, status-like ones coalesce (`Status`, `Tick`, `ScanProgress` replace an
//!   unread one of the same kind), and live-preview line blocks ([`job::Event::Lines`]) are
//!   dropped when more than [`WorkerOpts::lines_queue`] of them are unread. strip.raw is written
//!   by the job before the hand-off and does not depend on the queue. `Step` events are not
//!   forwarded. DX replies ([`job::Event::Dx`]) are control events: never coalesced or dropped
//!   (a few dozen per scan), so a display can re-run `dx::read` on exactly the replies scan.toml's [dx] keeps.
//! * **Idle**: while connected and idle one poll tick (`lamp::poll_tick`: the same reads and
//!   acknowledges as every session's poll tick) every [`WorkerOpts::poll_every`] gives a
//!   [`Event::Status`]; a poll error ends the connection with [`Event::Disconnected`] (no retry
//!   loop). While not connected the OS device list is read every
//!   [`WorkerOpts::enumerate_every`] ([`Event::Devices`]; enumeration sends no USB traffic).
//! * **Panics**: every job (and the poll) runs under `catch_unwind`. After an unwind the worker runs
//!   the scan's stop path ([`job::emergency_stop`]) on the same thread, reports
//!   [`Event::JobFinished`] with `panicked` set (and `StopFailed` if the stop path failed), drops
//!   the link and reports [`Event::Disconnected`].
//! * **Shutdown** is bounded: [`Worker::shutdown`] requests the stop, queues the end and waits at
//!   most `wait` for the thread to finish.
//! * **Fault latch reset** (`lamp::reset_run_state`) happens only when the scanner has gone away
//!   (a poll error, or the device list shows it waiting for firmware) and a firmware load then
//!   completed, i.e. after a power cycle.

use std::cell::Cell;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::ids::DeviceState;
use crate::job::{self, Connected, FirmwareLoaded, LampOff, ScanDone, ScanFiles, ScanOpts, StopToken};
use crate::session::lamp;
use crate::session::mode::Mode;
use crate::session::{Model, ledcal, scan};
use crate::usb;

pub use crate::job::{DeviceStatus, JobError, LineBlock};

/// Which kind of job a command, start or result is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    LoadFirmware,
    Connect,
    Calibrate,
    Scan,
    LampOff,
    Advance,
}

/// What the worker can be asked to do.
pub enum Command {
    /// Read the OS device list now ([`Event::Devices`]).
    Refresh,
    /// Load firmware (RAM only) into the one scanner waiting for it: our own embedded firmware
    /// (`path: None`, the default), or a known image from a file.
    LoadFirmware { path: Option<PathBuf>, verify: bool },
    /// Open the one loaded scanner, read its calibration EEPROM (read-only) and confirm the LEDs
    /// off (`lamp-off`, which also learns the model). Not selectable by key: exactly one loaded
    /// scanner is accepted, as the CLI does.
    Connect,
    /// Connect to a simulated scanner instead (feature `sim`).
    #[cfg(feature = "sim")]
    ConnectSim(crate::session::sim::Sim),
    /// Release the scanner (after a running job has finished).
    Disconnect,
    /// Scan to `dir` (created, files never overwritten), live line blocks on.
    Scan { dir: PathBuf, opts: ScanOpts },
    /// The LED calibration at the entry of the mode's resolution.
    Calibrate(Mode),
    /// Lamp off, confirmed by 0x83 bit 4.
    LampOff,
    /// Advance the film forward for `ms` (Kodak's Advance Film); [`Worker::stop`] ends it early,
    /// the motor stop is sent on every path.
    Advance { ms: u32 },
    /// Eject: run the film forward until the guide sensors read clear and the tail is out
    /// (`job::eject_film`); a job of kind [`JobKind::Advance`], ended early by [`Worker::stop`].
    Eject,
    /// End the thread (queued after a running job, like `Disconnect`).
    Shutdown,
}

impl Command {
    fn job_kind(&self) -> Option<JobKind> {
        match self {
            Command::LoadFirmware { .. } => Some(JobKind::LoadFirmware),
            Command::Connect => Some(JobKind::Connect),
            #[cfg(feature = "sim")]
            Command::ConnectSim(_) => Some(JobKind::Connect),
            Command::Scan { .. } => Some(JobKind::Scan),
            Command::Calibrate(_) => Some(JobKind::Calibrate),
            Command::LampOff => Some(JobKind::LampOff),
            Command::Advance { .. } | Command::Eject => Some(JobKind::Advance),
            Command::Refresh | Command::Disconnect | Command::Shutdown => None,
        }
    }
}

/// One USB device of the OS list (a copy of what `usb::enumerate` reported).
#[derive(Debug, Clone)]
pub struct DeviceEntry {
    pub vid: u16,
    pub pid: u16,
    pub bcd_device: u16,
    pub bus_id: String,
    pub port_chain: Vec<u8>,
    pub driver: Option<String>,
    pub state: Option<DeviceState>,
}

/// What a finished job produced.
#[derive(Debug)]
pub enum JobDone {
    Firmware(FirmwareLoaded),
    Connected { model: Model, unit: scan::Unit },
    Calibrated(Box<ledcal::Outcome>),
    Scanned(ScanDone),
    LampOff(LampOff),
    Advanced(crate::session::advance::Advanced),
}

/// The end of a job.
#[derive(Debug)]
pub struct JobResult {
    pub kind: JobKind,
    pub outcome: Result<JobDone, JobError>,
    /// The job panicked: the emergency stop ran (its failure, if any, is `outcome`'s
    /// `StopFailed`), the link was dropped and a [`Event::Disconnected`] follows.
    pub panicked: bool,
}

/// What the worker reports.
#[derive(Debug)]
pub enum Event {
    Devices(Vec<DeviceEntry>),
    Connected { model: Model, unit: scan::Unit },
    Disconnected { why: String },
    /// A job starts; from here until its `JobFinished` a [`Worker::stop`] reaches it.
    JobStarted(JobKind),
    /// A job's own report (`Phase`, `ScanStarted`, `ScanProgress`, `Tick`, `Note`, `Warning`,
    /// firmware progress, `Lines`).
    Job(job::Event),
    /// One idle poll tick.
    Status(DeviceStatus),
    JobFinished(JobResult),
}

#[derive(PartialEq, Eq)]
enum Class {
    Status,
    Tick,
    Progress,
}

fn coalesce_class(e: &Event) -> Option<Class> {
    match e {
        Event::Status(_) => Some(Class::Status),
        Event::Job(job::Event::Tick(_)) => Some(Class::Tick),
        Event::Job(job::Event::ScanProgress(_)) => Some(Class::Progress),
        _ => None,
    }
}

struct QueueInner {
    q: VecDeque<Event>,
    /// Unread `Lines` blocks in `q`.
    lines: usize,
}

struct Queue {
    inner: Mutex<QueueInner>,
    cv: Condvar,
    max_lines: usize,
    dropped: AtomicUsize,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, QueueInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Never blocks (the lock is held for a push only).
    fn push(&self, e: Event) {
        {
            let mut g = self.lock();
            if matches!(e, Event::Job(job::Event::Lines(_))) {
                if g.lines >= self.max_lines {
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                g.lines += 1;
                g.q.push_back(e);
            } else if let Some(c) = coalesce_class(&e)
                && g.q.back().and_then(coalesce_class) == Some(c)
            {
                *g.q.back_mut().expect("checked") = e;
            } else {
                g.q.push_back(e);
            }
        }
        self.cv.notify_one();
        if let Some(w) = &self.wake {
            w();
        }
    }
}

/// The reading end of the worker's event queue.
pub struct EventRx(Arc<Queue>);

impl EventRx {
    fn take(g: &mut QueueInner) -> Option<Event> {
        let e = g.q.pop_front()?;
        if matches!(e, Event::Job(job::Event::Lines(_))) {
            g.lines -= 1;
        }
        Some(e)
    }
    /// The next event, if one is queued.
    pub fn try_recv(&self) -> Option<Event> {
        Self::take(&mut self.0.lock())
    }
    /// The next event, waiting at most `wait`.
    pub fn recv_timeout(&self, wait: Duration) -> Option<Event> {
        let deadline = Instant::now() + wait;
        let mut g = self.0.lock();
        loop {
            if let Some(e) = Self::take(&mut g) {
                return Some(e);
            }
            let left = deadline.checked_duration_since(Instant::now())?;
            g = self.0.cv.wait_timeout(g, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
    /// How many live line blocks were dropped because the queue was full.
    #[cfg(test)]
    pub fn dropped_line_blocks(&self) -> usize {
        self.0.dropped.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
pub(crate) type EventHook = Box<dyn FnMut(&job::Event) -> bool + Send>;

/// Worker settings.
pub struct WorkerOpts {
    /// Idle poll cadence while connected (TLB's poll thread runs every 200 ms).
    pub poll_every: Duration,
    /// Device-list cadence while not connected; `None` = only on [`Command::Refresh`].
    pub enumerate_every: Option<Duration>,
    /// Unread live line blocks kept (design: 32 blocks of 64 lines, about 4 s).
    pub lines_queue: usize,
    /// Hot start: longest idle time of the warm state ([`job::WARM_IDLE`], 5 min; tests set it
    /// shorter). The idle poll ends it then (LEDs off confirmed).
    pub warm_idle: Duration,
    /// Called after every event is queued, on the worker thread; must not block (the GUI bridge
    /// sets its "wake pending" flag and calls `invoke_from_event_loop` here).
    pub wake: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Test hook, called on the worker thread for every job event before it is queued: it may
    /// block (to hold a job at a known point) and a `true` return panics inside the job's sink.
    #[cfg(test)]
    pub(crate) event_hook: Option<EventHook>,
}

impl Default for WorkerOpts {
    fn default() -> Self {
        WorkerOpts {
            poll_every: Duration::from_millis(200),
            enumerate_every: Some(Duration::from_secs(1)),
            lines_queue: 32,
            warm_idle: job::WARM_IDLE,
            wake: None,
            #[cfg(test)]
            event_hook: None,
        }
    }
}

/// Handle to the worker thread.
pub struct Worker {
    tx: Sender<Command>,
    stop: StopToken,
    /// Cut strips: the user's "Done" for the running scan ([`Worker::done`]).
    done: StopToken,
    quit: Arc<AtomicBool>,
    /// Closed (its sender dropped) when the thread ends.
    ended: Receiver<()>,
    join: Option<JoinHandle<()>>,
}

impl Worker {
    /// Start the worker thread. Nothing touches USB until a command asks for it (and the idle
    /// device-list read, which sends no traffic, if `enumerate_every` is set).
    pub fn spawn(opts: WorkerOpts) -> (Worker, EventRx) {
        let (tx, rx) = mpsc::channel();
        let (end_tx, ended) = mpsc::channel::<()>();
        let queue = Arc::new(Queue {
            inner: Mutex::new(QueueInner {
                q: VecDeque::new(),
                lines: 0,
            }),
            cv: Condvar::new(),
            max_lines: opts.lines_queue,
            dropped: AtomicUsize::new(0),
            wake: opts.wake.clone(),
        });
        let stop = StopToken::new();
        let done = StopToken::new();
        let quit = Arc::new(AtomicBool::new(false));
        let mut runner = Runner {
            conn: None,
            q: queue.clone(),
            stop: stop.clone(),
            done: done.clone(),
            quit: quit.clone(),
            opts,
            gone: false,
            tick_n: 0,
            finished: false,
        };
        let join = std::thread::Builder::new()
            .name("pakon-worker".into())
            .spawn(move || {
                runner.run(&rx);
                drop(runner);
                drop(end_tx);
            })
            .expect("spawning the worker thread");
        (
            Worker {
                tx,
                stop,
                done,
                quit,
                ended,
                join: Some(join),
            },
            EventRx(queue),
        )
    }

    /// Queue a command (ignored if the thread has ended).
    pub fn send(&self, c: Command) {
        let _ = self.tx.send(c);
    }

    /// Ask the running job to stop (it takes its clean stop path). Never blocks; harmless when
    /// idle. Only a stop sent after [`Event::JobStarted`] is guaranteed to reach that job.
    pub fn stop(&self) {
        self.stop.request();
    }

    /// Cut strips: finish the roll ("Done"). The running scan ends at once if no strip is in the
    /// gate, else after that strip; either way through its clean stop path. Never blocks;
    /// harmless otherwise (cleared when the next scan starts).
    pub fn done(&self) {
        self.done.request();
    }

    fn request_end(&self) {
        self.quit.store(true, Ordering::SeqCst);
        self.stop.request();
        let _ = self.tx.send(Command::Shutdown);
    }

    /// Stop the running job, disconnect and end the thread, waiting at most `wait` for it.
    /// Returns `true` if the thread ended (every job's stop path has then run); `false` if it
    /// did not within `wait` (the thread is left to finish on its own; the caller must tell the
    /// user that the stop path was not confirmed).
    pub fn shutdown(mut self, wait: Duration) -> bool {
        self.request_end();
        match self.ended.recv_timeout(wait) {
            Err(RecvTimeoutError::Timeout) => {
                self.join = None;
                false
            }
            _ => {
                if let Some(j) = self.join.take() {
                    let _ = j.join();
                }
                true
            }
        }
    }
}

impl Drop for Worker {
    /// Never blocks: asks the thread to stop and end, and lets it finish on its own.
    fn drop(&mut self) {
        if self.join.is_some() {
            self.request_end();
        }
    }
}

struct Runner {
    conn: Option<Connected>,
    q: Arc<Queue>,
    stop: StopToken,
    done: StopToken,
    quit: Arc<AtomicBool>,
    opts: WorkerOpts,
    /// The scanner went away (or shows as waiting for firmware): a firmware load that completes
    /// now means a power cycle, so the lamp fault latch may be reset.
    gone: bool,
    tick_n: u64,
    finished: bool,
}

fn panic_text(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "(no message)".into())
}

impl Runner {
    fn push(&self, e: Event) {
        self.q.push(e);
    }

    fn run(&mut self, rx: &Receiver<Command>) {
        let mut next_poll = Instant::now();
        let mut next_enum = Instant::now();
        while !self.finished && !self.quit.load(Ordering::SeqCst) {
            let now = Instant::now();
            let due = if self.conn.is_some() {
                Some(next_poll)
            } else {
                self.opts.enumerate_every.map(|_| next_enum)
            };
            // Bounded: at most one poll interval (or 200 ms) per wait, then the flags are re-read.
            let wait = due
                .map(|d| d.saturating_duration_since(now))
                .unwrap_or(Duration::from_millis(200))
                .min(Duration::from_millis(200));
            match rx.recv_timeout(wait) {
                Ok(c) => self.command(c, rx),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }
            let now = Instant::now();
            if self.conn.is_some() {
                if now >= next_poll {
                    self.idle_poll();
                    next_poll = Instant::now() + self.opts.poll_every;
                }
            } else if let Some(every) = self.opts.enumerate_every
                && now >= next_enum
            {
                self.enumerate();
                next_enum = Instant::now() + every;
            }
        }
        self.disconnect("worker ended");
    }

    /// End the warm state, if any (LEDs off confirmed), reporting it; a failure is a warning
    /// (the connection's own drop tries once more).
    fn cool(&mut self, why: &str) {
        let q = self.q.clone();
        if let Some(c) = self.conn.as_mut()
            && c.is_warm()
        {
            let mut fwd = |e: job::Event| {
                if !matches!(e, job::Event::Step(_)) {
                    q.push(Event::Job(e));
                }
            };
            let r = catch_unwind(AssertUnwindSafe(|| job::end_warm(c, why, &mut fwd)));
            match r {
                Ok(Ok(())) => {}
                Ok(Err(e)) => q.push(Event::Job(job::Event::Warning(e.to_string()))),
                Err(p) => q.push(Event::Job(job::Event::Warning(format!(
                    "ending the warm state panicked: {}",
                    panic_text(p.as_ref())
                )))),
            }
        }
    }

    fn enumerate(&mut self) {
        match usb::enumerate() {
            Ok(list) => {
                let entries: Vec<DeviceEntry> = list
                    .into_iter()
                    .filter(|d| d.state.is_some())
                    .map(|d| DeviceEntry {
                        vid: d.vid,
                        pid: d.pid,
                        bcd_device: d.bcd_device,
                        bus_id: d.bus_id.clone(),
                        port_chain: d.port_chain.clone(),
                        driver: d.driver.clone(),
                        state: d.state,
                    })
                    .collect();
                if entries
                    .iter()
                    .any(|d| matches!(d.state, Some(DeviceState::Unloaded { .. } | DeviceState::BlankFx2)))
                {
                    self.gone = true;
                }
                self.push(Event::Devices(entries));
            }
            Err(e) => self.push(Event::Job(job::Event::Warning(format!("device list: {e}")))),
        }
    }

    fn refuse(&self, kind: JobKind, why: &str) {
        self.push(Event::JobFinished(JobResult {
            kind,
            outcome: Err(JobError::Refused(why.to_string().into())),
            panicked: false,
        }));
    }

    fn command(&mut self, c: Command, rx: &Receiver<Command>) {
        let mut pending = Vec::new();
        match c {
            Command::Refresh => self.enumerate(),
            Command::Disconnect => self.disconnect("disconnected by request"),
            Command::Shutdown => self.finished = true,
            Command::LoadFirmware { path, verify } => {
                if self.conn.is_some() {
                    self.refuse(JobKind::LoadFirmware, "a scanner is connected; disconnect first");
                } else {
                    let (ok, p) = self.exec(JobKind::LoadFirmware, rx, |_, _, ev| {
                        match &path {
                            Some(p) => job::load_firmware_file(p, verify, ev),
                            None => job::load_firmware_own(verify, ev),
                        }
                        .map(JobDone::Firmware)
                    });
                    pending = p;
                    if ok && self.gone {
                        // Gone, then loaded again: the scanner was power-cycled.
                        lamp::reset_run_state();
                        self.gone = false;
                    }
                }
            }
            Command::Connect => {
                pending = self.connect(rx, |slot| {
                    *slot = Some(job::open_loaded()?);
                    Ok(())
                })
            }
            #[cfg(feature = "sim")]
            Command::ConnectSim(sim) => {
                pending = self.connect(rx, move |slot| {
                    *slot = Some(job::open_sim(sim));
                    Ok(())
                })
            }
            Command::Scan { dir, opts } => {
                let done = self.done.clone();
                done.clear();
                pending = self.on_conn(JobKind::Scan, rx, move |c, stop, ev| {
                    // An existing packed cut-strips roll as the target: scan more straight into
                    // it (`ScanFiles::more_into`); anything else is created new, never reused.
                    let more = opts.limits.strips.is_some() && dir.is_file();
                    let files = if more { ScanFiles::more_into(&dir)? } else { ScanFiles::create_for(&dir, opts.limits.strips.is_some())? };
                    let r = job::scan_to_dir_ctl(c, files, &opts, job::ScanCtl { live: true, stop, done: &done }, ev);
                    // Ended cleanly (e.g. stopped) before any film line was stored: no empty roll
                    // left. A roll holding a plane is never removed (scan more stays safe).
                    if r.as_ref().is_ok_and(|d| d.status.stored == 0) {
                        let _ = job::discard_if_no_film(&dir);
                    }
                    r.map(JobDone::Scanned)
                })
            }
            Command::Calibrate(mode) => {
                pending = self.on_conn(JobKind::Calibrate, rx, move |c, stop, ev| {
                    job::calibrate(c, mode.res, stop, ev).map(|o| JobDone::Calibrated(Box::new(o)))
                })
            }
            Command::LampOff => {
                pending = self.on_conn(JobKind::LampOff, rx, |c, _, ev| {
                    job::lamp_off(c, ev).map(JobDone::LampOff)
                })
            }
            Command::Advance { ms } => {
                pending = self.on_conn(JobKind::Advance, rx, move |c, stop, ev| {
                    job::advance_film(c, ms, false, stop, ev).map(JobDone::Advanced)
                })
            }
            Command::Eject => {
                pending = self.on_conn(JobKind::Advance, rx, move |c, stop, ev| {
                    job::eject_film(c, stop, ev).map(JobDone::Advanced)
                })
            }
        }
        // What arrived while the job ran: jobs are refused (no queue), the rest is honoured.
        for p in pending {
            match p.job_kind() {
                Some(k) => self.refuse(k, "busy: another job was running"),
                None => self.command(p, rx),
            }
        }
    }

    fn disconnect(&mut self, why: &str) {
        self.cool(why);
        if self.conn.take().is_some() {
            self.push(Event::Disconnected { why: why.into() });
        }
    }

    /// A job that needs the connection.
    fn on_conn<F>(&mut self, kind: JobKind, rx: &Receiver<Command>, f: F) -> Vec<Command>
    where
        F: FnOnce(&mut Connected, &StopToken, &mut dyn FnMut(job::Event)) -> Result<JobDone, JobError>,
    {
        if self.conn.is_none() {
            self.refuse(kind, "not connected");
            return Vec::new();
        }
        self.exec(kind, rx, |slot, stop, ev| match slot.as_mut() {
            Some(c) => f(c, stop, ev),
            None => Err(JobError::Refused("not connected".into())),
        })
        .1
    }

    /// Open (`open` fills the slot), read the unit's EEPROM (read-only) and confirm the LEDs off,
    /// which also gives the model the idle poll needs.
    fn connect<F>(&mut self, rx: &Receiver<Command>, open: F) -> Vec<Command>
    where
        F: FnOnce(&mut Option<Connected>) -> Result<(), JobError>,
    {
        if self.conn.is_some() {
            self.refuse(JobKind::Connect, "already connected");
            return Vec::new();
        }
        let warm_idle = self.opts.warm_idle;
        let (ok, pending) = self.exec(JobKind::Connect, rx, |slot, _, ev| {
            open(slot)?;
            let c = slot.as_mut().expect("opened");
            c.warm_idle = warm_idle;
            let unit = job::read_unit(c, ev)?;
            let r = job::lamp_off(c, ev)?;
            Ok(JobDone::Connected { model: r.model, unit })
        });
        if ok {
            self.tick_n = 0;
        }
        pending
    }

    /// Run one job on this thread: clear the stop token, report `JobStarted`, run it under
    /// `catch_unwind`, and on a panic run the emergency stop before reporting. Returns whether it
    /// succeeded and the commands that arrived meanwhile (they are handled after `JobFinished`).
    fn exec<F>(&mut self, kind: JobKind, rx: &Receiver<Command>, f: F) -> (bool, Vec<Command>)
    where
        F: FnOnce(&mut Option<Connected>, &StopToken, &mut dyn FnMut(job::Event)) -> Result<JobDone, JobError>,
    {
        // Order matters (see `Worker::request_end`): clear first, then look at `quit`.
        self.stop.clear();
        if self.quit.load(Ordering::SeqCst) {
            self.refuse(kind, "shutting down");
            return (false, Vec::new());
        }
        self.push(Event::JobStarted(kind));
        let mut slot = self.conn.take();
        let scanning = Cell::new(false);
        let stop = self.stop.clone();
        let q = self.q.clone();
        #[cfg(test)]
        let mut hook = self.opts.event_hook.take();
        let caught = {
            let mut fwd = |e: job::Event| {
                if matches!(e, job::Event::ScanStarted(_)) {
                    scanning.set(true);
                }
                #[cfg(test)]
                {
                    if let Some(h) = hook.as_mut()
                        && h(&e)
                    {
                        panic!("injected panic in a job");
                    }
                }
                if !matches!(e, job::Event::Step(_)) {
                    q.push(Event::Job(e));
                }
            };
            catch_unwind(AssertUnwindSafe(|| f(&mut slot, &stop, &mut fwd)))
        };
        #[cfg(test)]
        {
            self.opts.event_hook = hook;
        }
        match caught {
            Ok(outcome) => {
                let ok = outcome.is_ok();
                if kind == JobKind::Connect {
                    match &outcome {
                        Ok(JobDone::Connected { model, unit }) => self.push(Event::Connected {
                            model: *model,
                            unit: *unit,
                        }),
                        _ => slot = None,
                    }
                }
                self.conn = slot;
                let pending = rx.try_iter().collect();
                self.push(Event::JobFinished(JobResult {
                    kind,
                    outcome,
                    panicked: false,
                }));
                (ok, pending)
            }
            Err(p) => {
                let msg = panic_text(p.as_ref());
                let stopped = self.emergency(&mut slot, scanning.get());
                let had_link = slot.take().is_some();
                let err = match stopped {
                    Some(Err(e)) => JobError::StopFailed(format!("job panicked ({msg}); {e}").into()),
                    _ => JobError::Failed(format!("job panicked: {msg}").into()),
                };
                let pending = rx.try_iter().collect();
                self.push(Event::JobFinished(JobResult {
                    kind,
                    outcome: Err(err),
                    panicked: true,
                }));
                if had_link {
                    self.push(Event::Disconnected {
                        why: format!("job panicked: {msg}"),
                    });
                }
                (false, pending)
            }
        }
    }

    /// The scan's stop path after an unwind, on this thread. `None` = no link to stop.
    fn emergency(&self, slot: &mut Option<Connected>, scanning: bool) -> Option<Result<(), String>> {
        let c = slot.as_mut()?;
        Some(
            match catch_unwind(AssertUnwindSafe(|| job::emergency_stop(c, scanning, &mut |_| {}))) {
                Ok(r) => r.map_err(|e| e.to_string()),
                Err(p) => Err(format!("the emergency stop panicked: {}", panic_text(p.as_ref()))),
            },
        )
    }

    /// One idle poll tick; an error or a panic ends the connection (no retry loop).
    fn idle_poll(&mut self) {
        let Some(c) = self.conn.as_mut() else {
            return;
        };
        self.tick_n += 1;
        let n = self.tick_n;
        let q = self.q.clone();
        let mut fwd = |e: job::Event| {
            if !matches!(e, job::Event::Step(_)) {
                q.push(Event::Job(e));
            }
        };
        // `poll_warm`: the same tick as `poll`, and the warm state's bounds (idle limit,
        // faults, corrections' age) end it with the LEDs off confirmed.
        match catch_unwind(AssertUnwindSafe(|| job::poll_warm(c, n, &mut fwd))) {
            Ok(Ok(st)) => self.push(Event::Status(st)),
            Ok(Err(e)) => {
                self.conn = None;
                self.gone = true;
                self.push(Event::Disconnected {
                    why: format!("poll failed: {e}"),
                });
            }
            Err(p) => {
                let msg = panic_text(p.as_ref());
                let mut slot = self.conn.take();
                let stopped = self.emergency(&mut slot, false);
                let why = match stopped {
                    Some(Err(e)) => format!("poll panicked: {msg}; {e}"),
                    _ => format!("poll panicked: {msg}"),
                };
                self.push(Event::Disconnected { why });
            }
        }
    }
}

#[cfg(test)]
mod tests;
