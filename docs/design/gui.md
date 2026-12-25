# Native GUI v1 and the session API behind it

Status: design (2026-12-06); milestones 1-3 (`usb`, `roll`, `job`) implemented, see §2.10 for how `job` differs. Toolkit: **Slint** (Rust), native desktop on Windows 11, Linux and
macOS. Scope v1: connect, firmware load, calibration status, live device status, scan (Base 16 / Base 8, film type)
with a live strip preview and a Stop that always takes the clean stop path, auto-framed boxes the user can edit,
rotate/mirror, Kodak-style per-frame preview, export of 16-bit TIFF plus JPEG/PNG per roll. Not in v1: look
adjustments, roll library, Windows driver-install wizard, Digital ICE, noise reduction.

Standing rules this design keeps: only packets observed from the original software are sent (allow-lists in
`session/*`); the stop path (EP6 cancelled, acquire off, LEDs off confirmed by 0x83 bit 4, ResetFifos, motor stop,
front LED) runs on every path once the init has completed (session.md §11.5); `strip.raw` is never altered; Kodak
code never runs, Kodak data is read from the user's install (session.md §12); files are never overwritten.

Decisions (user, 2026-12-06): Slint under the **Royalty-free 2.0** licence (our code stays MIT OR Apache-2.0; About
dialog with `AboutSlint`); **no** separate "Check calibration" action in v1 (every scan calibrates); **no** live idle
guide-sensor display in v1 (show the last guide-threshold step's result; the 0x90 idle read is a later, replay-checked
change).

Sections: 1 what exists today, 2 the library API, 3 large images, 4 app structure, 5 platforms and licence,
6 phased plan.

## 1. What exists today (the starting point)

| Piece | Where | Shape |
|---|---|---|
| protocol sessions | `session/{init,lamp,darkcal,ledcal,scan}.rs` | synchronous functions generic over `Channel` (EP1) and `DataChannel` (EP6), callbacks `report(&Step)`, `on_tick(&Tick)`, `progress(Progress)`, `stop() -> bool`, `sink(&[u16])` |
| USB transports | **CLI** `main.rs`: `NusbChannel`, `NusbData`, `NusbControl`, `open_command_channel` | nusb 0.2.9, every wait bounded |
| stop request | CLI `stop_flag()`: `Arc<AtomicBool>` set by Enter or Ctrl-C | read by the `stop` closure |
| framing, export | **CLI** `frames.rs`: `Strip` reader, base levels, tables/matrix loading, TIFF/PNG writers, Kodak roll | library has `frames::find`, `colour::Render`, `render::Kodak` |
| per-run lamp state | `lamp.rs` `thread_local! THERMAL` (fault latch, lamp-write gate, last off status) | correct only if one device's session calls all run on **one thread** |

Gaps the GUI needs closed: transports and file handling must move into the library; `lamp::tick` is `pub(super)`
(needed for idle status); `scan::Progress::Start` does not carry the correction tables (needed to correct lines for
the live preview); the fault latch has no reset for "scanner was power-cycled".

## 2. Library API

### 2.1 Layers

```
repak-lab (lib)
  session/*        protocol, unchanged in behaviour (allow-lists, replays)          [no new packets]
  usb              nusb transports + enumerate/open/load, moved from the CLI         feature "usb" (default)
  roll             offline: packed roll, strip reader, framing, frame images, edits, export (no USB)
  job              synchronous jobs over a Link: connect, load_firmware, scan_to_dir, calibrate,
                   lamp_off, poll; report through Event; cancel through StopToken     feature "usb"
  worker           one thread that owns the Link and runs jobs + idle polling        feature "usb"
  sim              simulated scanner replaying a strip.raw (GUI/worker dev, tests)    feature "sim" (off)
repak-lab-cli     thin client: calls job::* on the main thread, prints Events
repak-lab-gui     Slint app: talks to worker::Worker only, roll::* on its render pool
```

Rule: only `job` calls into `session`; only `usb` and `sim` implement `Channel`/`DataChannel`/`Bus`/`Control`, and
those impls stay `pub(crate)`. Neither the CLI nor the GUI can build or send a packet. (The CLI's `--dry-run`
printers keep reading the public `plan()` functions, which send nothing.)

### 2.2 `usb` (moved, not rewritten)

```rust
pub struct Found {
    pub id: DeviceKey,              // stable per plug-in: bus + port path from nusb
    pub state: ids::DeviceState,    // Unloaded / F135Ready / F335Ready / BlankFx2
    pub vid: u16, pub pid: u16, pub bcd_device: u16,
    pub driver: Option<String>,     // nusb DeviceInfo::driver(): "WinUSB" expected on Windows
}
pub fn enumerate() -> Result<Vec<Found>, UsbError>;          // OS device list only, no USB traffic

/// One claimed, loaded scanner (0F05:F135, interface 0). Exactly one at a time.
pub struct Link { /* nusb::Device, nusb::Interface */ }
impl Link {
    pub fn open(key: &DeviceKey) -> Result<Link, UsbError>;
}
// crate-private: Link::command() -> UsbChannel, Link::data() -> UsbData, Link::control() -> UsbControl<'_>

#[derive(Debug, thiserror::Error)]
pub enum UsbError {
    #[error("no scanner found")] NotFound,
    #[error("more than one scanner; connect only one")] Several,
    #[error("the scanner has no WinUSB driver bound ({0:?})")] NeedsDriver(Option<String>),
    #[error("permission denied (Linux: install the udev rule)")] Permission,
    #[error("{0}")] Io(#[from] std::io::Error),
}
```

`NusbChannel`/`NusbData`/`NusbControl` move verbatim (same timeouts, `CANCEL_WAIT`, stall message).

### 2.3 Events and cancellation

```rust
#[derive(Clone)]
pub struct StopToken(Arc<AtomicBool>);   // request(), is_requested(), clear() (worker only, between jobs)

pub enum Event {
    Devices(Vec<usb::Found>),
    FirmwareProgress { done: usize, total: usize },
    FirmwareArrived { after: Duration },
    Connected { model: Model, unit: scan::Unit, firmware: &'static str },
    Disconnected { why: String },
    JobStarted(JobKind),
    Phase(Phase),                       // where a job is: for the progress list
    Status(DeviceStatus),               // every poll tick, idle or in a job
    Calibration(CalSummary),            // after the corrections of a scan or a calibrate job
    ScanStarted(ScanStart),             // tables, matrix, P, stagger: the live preview needs them
    ScanProgress(scan::Status),         // per poll tick of the data flow
    Lines(LineBlock),                   // raw strip lines for the live preview (see 2.6)
    Warning(String),
    JobFinished(JobResult),
}

pub enum JobKind { LoadFirmware, Connect, Calibrate, Scan, LampOff }

pub enum Phase {
    Init, Guide(GuideSummary), LampReady { ticks: u64 }, DarkOffset { pass: usize },
    FixedPattern { n: usize }, Current { pass: usize }, Duty { round: usize, pass: usize }, Bright,
    WaitingForFilm, Scanning, Stopping, Framing,
}

pub struct DeviceStatus {
    pub fx2_status: u8,
    pub lamp: lamp::LampReading,         // status, setpoint, light board, mainboard (1/16 degC)
    pub leds_off_confirmed: bool,        // 0x83 bit 4 (all currents zero): the PIC's own word
    pub conditions: Vec<lamp::Condition>,// what TLB would act on (warnings and faults)
    pub guide: Option<u8>,               // last 0x90 byte 3 seen (bits 4/5 = a guide sensor sees film);
                                         // see the note below on how often it is read
    pub fault_latched: Option<String>,   // lamp::pic_fault_latched()
}

pub struct ScanStart { pub mode: Mode, pub pixels: usize, pub stagger: usize,
                       pub tables: Arc<scan::Tables>, pub matrix: NegMatrix }

pub struct JobResult {
    pub kind: JobKind,
    pub outcome: Result<JobDone, JobError>,
}
pub enum JobDone { Firmware, Connected, Calibrated(CalSummary), Scanned(ScanDone), LampOff }
pub struct ScanDone { pub dir: PathBuf, pub end: scan::End, pub lines: usize, pub framing: Option<usize> }

#[derive(Debug, thiserror::Error)]
pub enum JobError {
    /// Refused before anything was sent (mode not supported, wrong model, files exist).
    #[error("{0} (nothing sent)")] Refused(String),
    /// Failed; the stop path ran and succeeded.
    #[error("{0}")] Failed(String),
    /// The stop path itself failed: the UI must say "check LEDs dark and motor stopped, power-cycle".
    #[error("STOP PATH FAILED: {0}")] StopFailed(String),
    #[error(transparent)] Usb(#[from] usb::UsbError),
}
```

Guide sensors: today 0x90 is read only by the guide-threshold step and the scan's forced pass; `lamp::tick` does not
read it, so an idle "guide sensor" display has nothing fresh to show. TLB reads 0x90 in its poll pass when the PicL
interrupt carries a DX flag (session.md §7.3 step 3); adding that to `tick` would change the tick's packets inside
the replayed sequences, so it is a separate, replay-checked decision (milestone 3), not part of the moves. Until
then the panel shows the guide step's result and the last forced-pass value with their age. Periodic 0x93 reads
(seen in TLB's track test and run 5, not as an idle poll) are not used.

The session error enums stay generic; `job` flattens them: `ScanError::Stop`, `LedError` stop variants and
`lamp::OffError::NotZero` map to `StopFailed`, `ScanError::Mode`/`Model` to `Refused`, the rest to `Failed`.

Sink: `&mut dyn FnMut(Event)`, called on the job's thread; implementations must not block (the CLI prints, the
worker forwards to the GUI's queue). `scan::Status` and `Tick` arrive about every 0.24 s / 0.2 s; the GUI coalesces.

### 2.4 Jobs (synchronous, on the caller's thread)

```rust
pub fn load_firmware(fw: &Path, verify: bool, ev: &mut dyn FnMut(Event)) -> Result<(), JobError>;
pub fn connect(key: &DeviceKey, ev: &mut dyn FnMut(Event)) -> Result<Connected, JobError>;
pub struct Connected { pub link: usb::Link, pub model: Model, pub unit: scan::Unit }

pub fn scan_to_dir(c: &mut Connected, opts: &ScanOpts, stop: &StopToken,
                   ev: &mut dyn FnMut(Event)) -> Result<ScanDone, JobError>;
pub struct ScanOpts { pub dir: PathBuf, pub mode: Mode, pub limits: scan::Limits,
                      pub kodak_install: Option<PathBuf>, pub frame_after: bool }

pub fn calibrate(c: &mut Connected, mode: Mode, stop: &StopToken,
                 ev: &mut dyn FnMut(Event)) -> Result<CalSummary, JobError>;   // ledcal::run_at at mode's entry
pub fn lamp_off(c: &mut Connected, ev: &mut dyn FnMut(Event)) -> Result<(), JobError>;  // lamp::off_only
pub fn poll(c: &mut Connected, n: u64) -> Result<DeviceStatus, JobError>;               // one lamp::tick
```

- `load_firmware` = today's CLI `load_firmware` (select, plan, execute, 15 s arrival watch), moved.
- `connect` = open, EEPROM read (`eeprom::read_all`, read-only A4/A9), `Unit::from_copies`, stage-1 probe and
  stage-2 init. Every later job still runs its own init exactly as today (`scan::run`, `ledcal::run_at`): v1 does
  not restructure any sequence; each job is the CLI's hardware-proven sequence.
- `scan_to_dir` = today's CLI `scan` body: create the roll first (never overwritten), `scan::run`, strip.raw
  streamed on the USB thread, then scan.toml, tables, negmatrix.txt and (optional) the framing. [Updated
  2026-12-11: everything goes into one packed roll `.fx35`, session.md §11.13; no strip.png any more.] The only
  new thing in the sink is the `Lines` hand-off (2.6).
- `calibrate` is optional in the UI (a "Check calibration" action); the scan always runs its own corrections first,
  as the original does (session.md §11.2). "Calibration status" in the UI is the last `CalSummary` (offsets, gains,
  currents, duties, converged, guide thresholds, lamp-ready ticks) with its time.
- `poll` is `lamp::tick` made public as `session::lamp::poll_tick` (same reads and interrupt acknowledges; TLB's
  poll thread runs this every 200 ms all the time, session.md §7.3).

### 2.5 Worker (one thread owns USB)

```rust
pub struct Worker { tx: mpsc::Sender<Command>, stop: StopToken, join: Option<JoinHandle<()>> }
impl Worker {
    pub fn spawn(events: Box<dyn FnMut(Event) + Send>) -> Worker;
    pub fn send(&self, c: Command);
    pub fn stop(&self);                         // sets the token; never blocks; works mid-job
    pub fn shutdown(self, wait: Duration) -> bool;  // Stop + Disconnect + join, bounded
}
pub enum Command { Refresh, LoadFirmware(PathBuf), Connect(DeviceKey), Disconnect,
                   Scan(ScanOpts), Calibrate(Mode), LampOff }
```

- The worker thread is the only thread that ever touches `Link`, so `lamp.rs`'s thread-local fault latch and
  lamp-write gate stay correct across jobs. Invariant (doc + debug assert): all `session` calls for a device happen
  on the worker thread.
- Loop: `rx.recv_timeout(200 ms)`; on timeout and when connected and idle, one `poll` tick (`Event::Status`); every
  1 s while not connected, `enumerate()` (`Event::Devices`; enumeration only, no USB traffic). A poll error ends the
  connection (`Disconnected`), it does not retry in a loop.
- Commands are refused (`JobFinished` with `Refused`) while a job runs, except Stop (token) and Disconnect (queued
  after the job). There is no job queue.
- Fault latch reset: `lamp::reset_run_state()` (new) is called only when the device has gone away and a firmware
  load has completed again, i.e. after a power cycle. Until then lamp-on writes stay refused, as in the CLI.
- Panic safety: each job runs inside `catch_unwind`; after an unwind the worker runs `scan::emergency_stop`
  (2.7 item 5), reports `StopFailed` if it fails, and drops the Link. A killed process cannot clean up: on the next
  Connect the stage-2 init zeroes the LED currents as today, and the status panel shows 0x83 bit 4 from the first
  poll tick.
- Bounded everywhere: session timeouts are unchanged; `shutdown` waits at most `wait` (the GUI uses 30 s) and then
  reports that the stop path did not confirm.

### 2.6 Live lines without slowing the USB thread

The sink runs on the USB thread between EP6 completions (16 × 20 KB queued ≈ 60 ms of data). It must not wait on
the GUI. The sink appends each line to the strip.raw writer (as now) and to a `Vec<u16>` block; every 64 lines the
block is sent as `Event::Lines(LineBlock { first: usize, data: Arc<[u16]> })` through the worker's event function,
which `try_send`s it into a bounded queue (capacity 32 blocks ≈ 4 s, ≤ 25 MB). If the queue is full the block is
dropped and the preview shows a gap; strip.raw is unaffected. `Lines` is not emitted by the CLI's sink.

### 2.7 Library changes this needs (small, behaviour-neutral)

1. Move the nusb transports and enumeration from the CLI into `usb` (feature `usb`, nusb becomes a library
   dependency under it).
2. `session::lamp::poll_tick` = `tick` made public; `lamp::reset_run_state()`.
3. `scan::Progress::Start` gains `tables: &Tables` (already computed when Start is emitted).
4. Move the CLI's `frames.rs` file work into `roll` (2.8); the CLI keeps argument parsing and printing.
5. `scan::emergency_stop(ch, model, report)`: the existing stop-path steps (acquire off, `switch_off`, ResetFifos,
   motor stop, front LED) as one public function, for the worker's after-panic clean-up. Same packets, same order.
6. `job`, `worker`, `sim` (new code, no new packets).

### 2.8 `roll` (offline)

```rust
pub struct Roll { pub dir: PathBuf, pub mode: Mode, pub tables: Tables, pub tables_src: String,
                  pub matrix: NegMatrix, pub lines: usize, strip: StripFile }
impl Roll {
    pub fn open(dir: &Path, o: &OpenOpts) -> Result<Roll, RollError>;   // scan.toml, tables, negmatrix
    pub fn analyse(&self, every: usize) -> Result<Analysis, RollError>;  // one pass: statistic + samples
    pub fn frame(&self, b: &FrameBox) -> Result<FrameData, RollError>;   // registered, corrected x14
}
pub struct Analysis { pub framing: frames::Framing, pub render: colour::Render,
                      pub overview: Overview /* binned x14 columns, 1 per framing line */ }
pub struct FrameData { pub w: usize, pub h: usize, pub x14: Vec<u16> }   // film travel along w
pub struct FrameBox { pub first_line: usize, pub last_line: usize, pub first_px: usize, pub last_px: usize,
                      pub origin: Origin, pub orient: Orient, pub include: bool }
pub enum Origin { Auto(frames::Found), User }
#[derive(Clone, Copy, Default)] pub struct Orient { pub quarter_turns: u8, pub mirror: bool }
pub fn read_edits(dir: &Path) -> Result<Option<Edits>, RollError>;
pub fn write_edits(dir: &Path, e: &Edits) -> Result<(), RollError>;      // write .part, rename
pub mod export { pub fn tiff16(..); pub fn png8(..); pub fn jpeg8(..); }
```

`StripFile` uses positional reads (`FileExt::read_at` / `seek_read`), so render threads read concurrently without
a shared cursor and without memory-mapping a 1.5 GB file. `roll` is what CLI `frames` and the GUI both use; the
frames output files must stay byte-identical (2.9). [As built 2026-12-11: `dir` is a packed roll `.fx35` and its
plane is read through the zstd seek table (`pack::open_plane`); `Roll` holds `parts` (one per strip, an uncut roll
has one) and no single `strip`.]

Picture formats (2026-12-10, docs/design/frame-geometry.md): `OpenOpts::default()` frames with
`Choice::Auto` (full, half frame or XPan; `Analysis::kind` / `kinds`). (An even-light step on the plain
rendering, 2026-12-10, was removed 2026-12-25: frame-geometry.md §3.)

### 2.9 What must not change

- Every allow-list, the compile-time forbidden-byte checks, `FORBIDDEN_CMDS`, `BOOTLOADER_ADDRS`, the lamp-write gate.
- Replay and fake-device tests: `led_cal_replays_the_original`, `led_cal_base16_replays_run5`,
  `scan_replays_run5_scan1`, `scan_fake_device_film_and_marker_loss`, `scan_fake_device_modes`, all unit tests.
- Packet sequences and their order, the stop path, timeouts and bounds.
- File formats: strip.raw (u16 LE as received), scan.toml (incl. `[mode]`), tables, negmatrix.txt, frames.toml;
  a roll is never overwritten. [Updated 2026-12-11: the .txt metadata became TOML, session.md §11.14.]
- CLI behaviour: every `--dry-run` output identical before and after the moves (diff), `frames` outputs byte-identical
  on a stored roll.

### 2.10 As built: milestone 3 (`job`, 2026-12-06)

Where the code differs from 2.3/2.4, and why (everything else as designed):

- `Event` also carries what the CLI prints, so its output stays the same: `Step` (every transaction), `Tick` (every
  session poll tick), `Eeprom { copy }`, `FirmwareLoading`, `FirmwareStarted { unconfirmed }`, `Note` (one line of a
  job's summary; for a scan, the lines kept in scan.toml's `[log]`). `Phase` variants carry owned copies of the session's pass reports
  (`DarkOffset(Pass)`, `Current(CurrentPass)`, `Duty(DutyPass)`, `Guide(Guide)`, `Bump`, `LampReady`,
  `FixedPattern`, `Bright`). Not yet: `Devices`, `Connected`/`Disconnected`, `JobStarted`/`JobFinished`, `Status`,
  `Calibration`, `Lines`, and the phases `Init`/`WaitingForFilm`/`Scanning`/`Stopping` (worker and live-scan
  milestones).
- `JobError` keeps the session's own error as its source (`Refused`/`Failed`/`StopFailed` are transparent), so the
  text is unchanged; `File { what, source }` covers output files. Mapping: `ScanError::Mode`/`Model` → `Refused`,
  `ScanError::Stop` → `StopFailed`; `LedError::LedOff`/`Cleanup` → `StopFailed`; `lamp::CmdError::Off` (write failed
  or bit 4 never set) → `StopFailed`; everything else → `Failed`. A user stop is not an error: the scan returns
  `End::UserStop` (or `End::Calibration("corrections stopped: stop requested")` during the corrections), the
  calibration its `Outcome` with `dark.stopped` set.
- No `connect` yet: `open_loaded()` (open + claim, no traffic) and `read_unit()` (EEPROM, read-only); each job then
  runs its own init exactly as the CLI did. `connect` with probe + init is the worker milestone's, with a hardware
  check.
- Scan files: `ScanFiles::create(dir)` is separate from `scan_to_dir(c, files, &ScanOpts { mode, limits }, stop,
  ev)`, so the files exist before the USB device is opened (as the CLI always did). The framing stays with the
  caller (`ScanDone::frameable`), because the framing writer is still CLI code.
- `calibrate` returns `ledcal::Outcome` (the CLI writes light.txt etc. from it); `CalSummary` comes with the GUI.
- `load_firmware(image, records, verify, ev)` takes the parsed file (the CLI parses it for its dry run anyway);
  `load_firmware_file(path, ..)` wraps it. The arrival is in the result (`FirmwareLoaded`), not an event.
- `scan::emergency_stop(ch, model, scanning, report)`: `scanning` = the motor had been started (front LED stopped,
  then ready, as the scan's own stop path). The scan's `stop_path` and `emergency_stop` call one shared routine,
  and a test checks that both send the same writes in the same order.
- `DeviceStatus` has no `guide` field yet (`poll_tick` does not expose the 0x90 byte).

## 3. Large images in Slint

Sizes: Base 16 strip line = 2000 px; a 36-exposure roll ≈ 120 000 lines (strip.raw ≈ 1.5 GB); a frame is
3000 × 2000 (Base 8: 2250 × 1500). Slint shows `Image`s made from `SharedPixelBuffer<Rgb8Pixel>`; the GPU renderers
upload each image as one texture, so no image may exceed 4096 px on a side (safe on every GL driver).

### 3.1 Strip preview (live and after the scan)

- One preview column per framing line: `bin` = the resolution's decimation (8 at Base 16, 6 at Base 8), so a
  column index × bin = registered strip line, and frame boxes map 1:1 onto the preview.
- Data kept: binned x14 columns `u16`, height P / bin (250 at Base 16), ≈ 22 MB for a full roll. RGB8 tiles of
  1024 columns × 250 rows (750 KB each, ≈ 15 tiles per roll) are made from them with the current display mapping.
- Live: a preview thread (not the USB thread, not the UI thread) takes `Lines` blocks, corrects (`correct14`),
  registers with the stagger and bins (the `scan::Developer` arithmetic, made incremental: `LivePreview::push(block)
  -> Vec<Column>`). The display mapping (`colour::Render::fit`) needs strip samples: first fit after 2000 film lines,
  refit every 10 000 lines; on a refit all tiles are re-mapped from the stored columns (cheap). Changed tiles go to
  the UI at most 5 times a second.
- After the scan: the overview comes from `Roll::analyse` (the same pass that frames), with the final mapping.
- View: a `Flickable` holding a row of tile `Image`s from a `VecModel<Tile>`; Rust fills `image` only for tiles in
  the viewport ± one screen and clears the rest. Live view auto-scrolls to the newest column unless the user scrolled.

### 3.2 Frame view

- Mip levels per frame: thumbnail 1/8 (375 × 250, ≈ 280 KB, kept for every frame), screen 1/2 (1500 × 1000, 4.5 MB,
  LRU of 6) and full (3000 × 2000, 18 MB, LRU of 2). Fit-to-window shows the 1/2 level; zoom ≥ 50 % switches to
  full inside a `Flickable`. Each level < 4096 px, so no tiling within a frame.
- Rotation and mirror are applied in Rust when the RGB8 buffer is made (cheap at these sizes), so the view shows
  exactly what export writes; Slint's own image transforms are not used.
- Two renderings per frame: "plain" (TLB colour path + our display step, as `frames`) and "Kodak-style" (`render::
  Kodak`, colour negative only, needs the install path); the toggle picks which.

### 3.3 Where rendering runs, caching, budget

- Render pool: `available_parallelism − 1` threads (at least 1) with a priority queue: visible frame first, then
  thumbnails in order, then the rest. Jobs carry a generation number; stale results (box changed since) are dropped.
- Kodak-style balance is per roll: `frame_stats` of every included frame, then `analyse_roll`, then `render` per
  frame. A box edit recomputes that frame's stats only, after 500 ms without further edits, then the roll balance,
  then re-renders the visible frame first; every other Kodak preview is marked stale and redone in the background.
- Disk cache `<roll>/cache/` (thumbnails, frame stats; deletable, rebuilt on demand), keyed by box + orientation +
  tables source.
- Budget for a 40-frame roll: overview 22 MB + tiles 11 MB + thumbnails 11 MB + 6 screen + 2 full ≈ 100 MB, plus
  the live queue ≤ 25 MB during a scan. strip.raw is never held in memory.

## 4. App structure

### 4.1 Crate

```
crates/repak-lab-gui/            license MIT OR Apache-2.0, rust-version 1.95 (Slint 1.19's MSRV)
  Cargo.toml                       repak-lab (features usb, sim optional), slint, slint-build
  build.rs                         slint_build::compile("ui/app.slint")
  ui/theme.slint                   design tokens (global Theme), §7
  ui/components.slint              the fixed component set, §7
  ui/app.slint                     AppWindow: top bar, side panels per context, dialogs
  ui/roll.slint                    RollState, main frame view + strip band, film reel, roll/frame sections
  src/main.rs                      window, wiring, close handling
  src/state.rs                     AppState machine (pure Rust, unit-tested)
  src/bridge.rs                    Worker events -> UI (invoke_from_event_loop, coalescing)
  src/strip.rs                     LivePreview thread, tile model
  src/roll_view.rs                 Roll, boxes, edits, render pool, caches
  src/export.rs                    export pipeline
  src/settings.rs                  settings file
```

`slint = { version = "1.19", default-features = false, features = ["std", "backend-winit", "renderer-femtovg",
"renderer-software", "accessibility", "compat-1-2"] }`: winit with OpenGL, software renderer as the fallback
(`SLINT_BACKEND=winit-software`), no Qt.

### 4.2 States

```
NoDevice ──F235 seen──> Unloaded ──Load──> Loading ──F135 arrived──> Loaded ──Connect──> Connecting
   ^  (any: device gone -> NoDevice; Windows: no WinUSB -> NeedsDriver)                    │
   │                                                                                       v
 Fault (latched; power-cycle) <──fault── Ready (idle poll 200 ms) ──Scan──> Calibrating ──> Scanning
                                          ^   ^──────────── Stopping <── Stop / end / error ──┘
                                          └── LampOff / Calibrate (busy states)
```

- Scan: enabled only in Ready. **Stop**: large, red, always enabled in Calibrating/Scanning; sets the token; the
  UI shows "Stopping: LEDs off, motor stop" until `JobFinished`, then "LEDs off confirmed" (from the last
  `DeviceStatus.leds_off_confirmed`) or the `StopFailed` text in a modal that stays until dismissed.
- Lamp off: enabled in Ready and Fault (runs `lamp_off`); during a job, Stop is the lamp-off path.
- Window close during a job: `on_close_requested` returns `KeepWindowShown`, requests Stop, closes after
  `JobFinished` or after 30 s with the "stop path not confirmed: power-cycle" message.
- Fault: shows `fault_latched` text; Scan and Calibrate disabled until the device has been power-cycled (gone and
  firmware reloaded).

### 4.3 Screens

**As built (2026-12-07), replacing the separate screens below:** one window, Lightroom-like (§7.3): slim top bar,
optional left panel | main frame | right panel, film reel along the bottom, status line. What the side panels hold
is chosen by a context (scan or roll), not by separate screens; Export is a right-panel section of the roll
context. The list below is the original scope; its content is kept, its placement is §7.3.

1. **Device bar** (always on top): state chip, model, firmware, Load firmware, Connect/Disconnect, Lamp off, Settings.
2. **Scan** screen: mode (Base 16 / Base 8; Base 4 shown disabled with "not captured yet"), film (neg, pos, B&W,
   B&W C41; positive notes "linear preview, Kodak positive path not decoded"), roll name, Scan, Stop. Progress list
   of `Phase`s (guide, lamp ready, dark offsets, fixed pattern, currents, duty rounds, bright, waiting for film,
   scanning) with pass counts. Live strip view. Status panel: light board / setpoint / mainboard in °C with the
   warning/fault bands from `init` limits, LEDs on/off (0x83 bit 4), guide sensors, lines, film state, markers ok,
   elapsed, transfers/timeouts, last `Condition`s.
3. **Roll** screen (opens after a scan, or Open roll for any packed roll `.fx35`, no device needed): strip
   overview with boxes (drag to move, handles to resize, Delete), frame list with thumbnails and
   include checkboxes, frame view with plain / Kodak-style toggle, rotate left/right, mirror, "apply to all".
   Calibration summary of the roll (from scan.toml).
4. **Export** dialog: formats (TIFF 16-bit, JPEG quality, PNG), which rendering for 8-bit files, frames (all
   included / selected), target folder (default `<roll>_export` beside the roll file).
5. **Settings**: Kodak install path (checked with `render::Kodak::load`, shows what was found or why not), firmware
   file (checked with `firmware::identify`), output root, defaults (mode, formats).
6. **About** with `AboutSlint` (licence condition, §5.4). **Driver help** (Windows, §5.1).

### 4.4 Data flow

```
UI thread (Slint)  <─invoke_from_event_loop─ bridge <─ events ─ Worker thread ── Link (USB)
      │ commands ───────────────────────────────────────────────> Worker
      │                                   Lines blocks ─> LivePreview thread ─> tiles ─> UI
      └─ roll ops ─> render pool (roll::*, render::Kodak) ─> buffers ─> UI
```

The bridge holds one "wake pending" flag so at most one `invoke_from_event_loop` is queued; the UI drains the event
queue in it and coalesces `Status`/`ScanProgress` to the latest.

### 4.5 Settings

`settings.toml` (TOML, booleans `true`/`false`, `window = [x, y, w, h]`; the older `settings.txt` is no longer
read) in the per-user config dir: `%APPDATA%\repak-lab\` (Windows),
`$XDG_CONFIG_HOME/repak-lab/` (Linux), `~/Library/Application Support/repak-lab/` (macOS). Keys as built
(`settings.rs`): `firmware`, `output_root`, `film`, `bw_c41`, `res`, `dx_raw`, `ir_clean`, `cut_strips`,
`hot_start`, `batch`, `auto_export`, `debug_log`, `sheet_cell`, `export_name`, `export_open`, the `print_*` keys
(print.md §3), `window`, `window_max`. Nothing Kodak is copied; paths only. The default scan folder is
`~/Repak Lab scans` (`%USERPROFILE%\Repak Lab scans`; "Pakon scans" before 2026-12-21); `output_root` is always
written out, so a saved file keeps the folder it names.

**First-run setup (2026-12-21, user request).** When the app starts and there is no settings.toml, a modal "Welcome to
Repak Lab" dialog (overlay 6) comes first: one line of welcome, "Where should scans be saved?" with the default
folder filled in, Choose… (the system folder picker, as the Settings dialog's "Save scans in" Choose…) and
Continue. Continue creates the folder and writes settings.toml with that `output_root`; if the folder cannot be
created (or the file cannot be saved) the reason shows in the dialog and it stays open. Closing the dialog any
other way (×, Escape, closing the window) accepts the path shown. Only the scan folder; nothing else is asked.
`--show setup` opens it for screenshots.

**Export: open the folder (2026-12-21, user request).** The export dialog's "Open folder when done" check box
(under the folder; `export_open`, off by default, saved at close like `export_name`) opens the export folder in
the system file manager when an export started from the dialog ends, also when some files failed, but not after
Cancel export: `explorer` (Windows, path with backslashes), `open` (macOS), `xdg-open` (Linux), started detached,
its exit status ignored (explorer returns 1 even on success). A failure to open is added to the dialog's status
line, never a separate dialog. The automatic "Export each roll" runs never open it.

**Screenshot runs** (`--shot`/`--shots`) save neither the window place nor the recent-rolls list: a `--roll`
opened for a screenshot does not go into `recent.toml`. Their window opens off the screen, without the focus and
(Windows) without a taskbar button, at the saved size (`main.rs` `background_window`, 2026-12-23).

### 4.6 Roll file

A roll is one packed file (session.md §11.13; roll folders are gone since 2026-12-11):

```
<output_root>/<roll name>.fx35       default name YYYY-MM-DD_HHMM, _2, _3 ... when taken; never overwritten
  strip.raw.zst scan.toml dark_*.u16 bright_*.u32 negmatrix.txt dx-raw.csv   as `repak-lab-cli scan` (an uncut roll)
  (cut strips: roll.toml, scan.toml, activity.txt at the root, one strip_NN/ per strip as above)
  edits.toml                                                    user boxes + orientation (below), GUI Save
<output_root>/<roll name>_export/    frame_17A.tif frame_17A.jpg|png export.txt (export-2.txt, ... on a re-export)
<output_root>/<roll name>_frames/    frames.toml + frame files, only when the CLI's `frames` made them
```

`edits.toml` (since 2026-12-11; stored into the roll by an append-update of the archive; layout in session.md §11.14):

```
format = "repak-lab edits"
version = 1
roll_orient = { quarter_turns = 2, mirror = true }
order = "film"                        film | reversed | manual | scanned (§4.8)
picture_format = "auto"               auto | full | half | xpan (frame-geometry.md §1)
ir_clean = true                       (§7.7)
film = "scan"                         scan | unknown | other (+ film_name, film_iso) | code (+ film_code = [P, G], film_name, film_iso; §7.6)
roll_adjust = { brightness = 2, red = -1 }                (§7.8; {} = none)
roll_noise = 40                       noise reduction, only when on (§7.8); in a box: `noise`, beside its `adjust`
roll_tone_sepia = 100                 B&W: Kodak's sepia or warm tone (`roll_tone_warm`), only when on (§7.8); in a box: `tone_sepia`, `tone_warm`
slide_kodak = true                    slides: Kodak's slide colour, only when chosen; absent: plain (§7.10)
slide_auto_brightness = true          slides: Kodak's balance per frame, only when on (§7.10)

[[box]]
lines = [3315, 6314]
pixels = [0, 1999]
origin = "user"
include = true
orient = { quarter_turns = 2, mirror = false }            absent: the roll's
adjust = { contrast = 5, curve_rgb = [[0, 0], [64, 40], [255, 255]] }   absent: the roll's; {} = own, neutral
```

The older `edits.txt` format is no longer read (user decision 2026-12-11; session.md §11.14). Missing keys read
as their defaults (film order, auto format, IR cleaning on, film from the scan); `even_light` (removed) is passed over.

If there is no edits.toml, boxes come from the auto framing. "Reset to auto" goes back to the auto framing.

**Roll name and file name** (2026-12-25, user request; `roll_view/rename.rs`). A pencil beside the Roll panel's
title opens a dialog with the roll's **name** (free text, kept in edits.toml as `roll_name`) and its **file name**,
which follows the name as a slug (lower case, letters and digits of any script, other runs one `-`, at most 80
characters) until the user types one of their own (it follows again when it is the name's slug). The typed file
name is made valid with `export::clean_name`; a `.fx35` typed with it goes. Rename saves the roll (all its
edits), renames the `.fx35` and its output folders beside it (`<stem>_frames`, `_export`, `_ir`; one whose new
name is taken keeps its old name, and the status line says so), and opens the roll again from its new path
(another roll of that name in the folder: refused in the dialog; a change of case only is allowed). The name is
the panel's title, with the scan time on the line under it; the start view's recent rolls show it in place of the
date; `%name%` in export file-name patterns (else the file's stem). Every Save also writes `scanned =
"YYYY-MM-DD HH:MM"` while the file's name still starts with the scan time (new rolls are named after it and
scan.toml has no time), so a renamed roll keeps its date (`recent::stamp_with`, `date_label_with`). Script
actions: `rename:open|name:TEXT|file:TEXT|apply|cancel`.

### 4.7 Export pipeline

Per included box, on the render pool, in frame order: `Roll::frame` (x14) → plain path (`colour::Render::x`, 16-bit)
and, if chosen, the Kodak path (needs the roll balance over all included boxes) → orientation → writers:
TIFF 16-bit RGB = plain display values (as `frames`; Kodak-style output exists only in 8 bits, its ICC step ends
there); JPEG/PNG 8-bit = Kodak-style (colour negative with an install path) else plain with gamma 1/1.6. Each file
is written as `.part` and renamed; `export.txt` (an export report, not metadata that is read back) lists the settings, the rendering per file and the boxes.
Dependencies: `png` (compressed PNG) and `jpeg-encoder` (pure Rust), in the library under feature `export`.
Progress and Cancel in the dialog (cancel between frames).

**File names and frame order (2026-12-09, docs/re/dx-framing.md §5-6).** Each frame is named after its DX
frame number as Kodak labels it: `frame_17A.tif`, `frame_17A.png`, …; a frame without a number keeps
`frame_NN` (its place in the shown order); a repeated name gets `_2`, `_3`, …. The frame labels come from
`dxframes::naming` over all boxes (`RollView::stems`, `roll::frame_labels`), recomputed from the current
boxes.

**User name pattern (2026-12-13).** The file name is built from a pattern (setting `export_name`, empty = the
default `frame_%frame%`, which gives exactly the names above). Variables, case-insensitive: `%frame%` (DX label,
else the 2-digit place in the shown order), `%no%` (2-digit place in the export order), `%roll%` (the roll
file's name without `.fx35`), `%film%` and `%iso%` (from the DX code or the user's film choice; empty when
unknown), `%date%` (scan date; scan.toml holds no time, so it is the date the roll file's name starts with,
`YYYY-MM-DD_HHMM.fx35`, else the file's modification date), `%colour%` (`kodak` or `plain`: the rendering that
file got; the 16-bit TIFF is always `plain`). An unknown `%word%` stays as typed. The result is made safe for
every OS (`export::clean_name`: `<>:"/\|?*` and control characters become `_`, trailing dots and spaces go,
Windows device names such as CON or LPT1 get a leading `_`); an empty pattern or result falls back to the
default; equal names get `_2`, `_3`. Kodak and plain 8-bit files no longer differ by a `_kodak` suffix. The
label stored inside the files (EXIF/XMP frame) stays the `%frame%` value, whatever the file name. The
form's live preview uses `export::preview_names` and `export::pattern_note`.

**Existing files (2026-12-13).** Before a job starts, `export::existing_targets` lists the target files that are
already there (every format) so the dialog can say "N of M files already exist" and offer Replace, Skip existing
or Cancel (not starting). `ExportJob::existing` is `Existing::Replace` (write `.part`, then move it over the old
file; if the system refuses, the old file is moved aside and put back on failure) or `Existing::Skip` (existing
files are left alone and counted as skipped). The result reads "38 files written (31 replaced)" and "7 already
there, skipped"; export.txt names the policy and says written / replaced / skipped per file. The automatic
export after a scan always replaces (Scan more re-exports the whole roll). Default formats of the form: JPEG on,
TIFF and PNG off. Thumbnails read "N · film 17A" and the frame view "Frame N of M (film 17A)". When the roll was
read backward (DX numbers falling along the strip) the frame list, the frame view's order and the export run
in film order (reverse strip order), and so does the strip overview above the frame view: it is drawn
mirrored left-right (strip end at the left; `boxes::Axis`, 2026-12-09). Every pointer and key action on
the overview goes through the same mapping, so a click selects the box drawn there, a drag
moves the box the way the pointer goes on screen, the edge drawn on the right is the box's first
line; the geometry stays in strip lines. (The "Add box" button is gone, 2026-12-11.) The overview scrolls to keep the selected box in view (both directions). The order is presentation only:
entries are sorted by `film_sort`, each entry keeps its own box with its edits, edits.toml stores boxes in the
displayed order and the loader sorts them back, and the roll balance gets the boxes in
strip order.

**Roll orientation and the overview (user decisions 2026-12-10).** A new roll (no `roll_orient` in
edits.toml) opens in `Orient::standard(backward)`: forward rolls in `Orient::STANDARD` (rows reversed, Kodak's
reading of film fed barcode up), rolls read backward (`dxframes::descending`) in `Orient::STANDARD_BACKWARD`
= STANDARD turned 180 degrees = mirrored left-right only. A saved `roll_orient` is always used as saved;
"Reset to auto" goes back to the roll's standard. The orientation words ("standard orientation", "turned
180°", …) are relative to the roll's own standard. Evidence [V, work/reports/roll-orient.txt]: on the real
barcode-down roll of 2026-12-10 the raw frames are left-right mirrors of the scene (a "NO ENTRY" sign reads
correctly only after mirroring), as the strip turned 180 degrees in its plane predicts.
The strip overview follows the roll orientation (corrected 2026-12-10; it used to be the strip as stored,
which showed forward rolls upside down against the frame view): its tiles are drawn upside down when the roll
orientation reverses the rows (`Orient::flips_rows`: half a turn, or three quarter turns; a roll turned a
quarter turn takes the orientation one quarter turn back, since the strip stays horizontal) and are redrawn
when the user turns the roll. Left-right the overview keeps film order (mirrored on backward rolls, above), so
with the standard orientations (forward: rows reversed = upside down; backward: mirrored, not upside down)
overview, thumbnails and frame view all show the frames upright; after a user mirror the overview stays in
film order and so differs from the frame view by a left-right mirror. Boxes are drawn and hit-tested through
`boxes::Axis` (`mirror` along the strip, `yflip` across it, `px_len` = rows x bin): a box's drawn top is its
last pixel when flipped, drags act in screen directions (down on screen = towards pixel 0
when flipped; the script's `nudge` the same), the cursor shape swaps top/bottom as drawn,
and edits.toml stays in strip lines and pixels.

### 4.8 Contact sheet, frame order, picture format (2026-12-10)

**Contact sheet.** The centre view switches between frame and sheet with two icon buttons in its header (`RollState.view-mode`). The
sheet (`ContactSheet` in ui/roll.slint) shows every frame of the roll as a grid of thumbnails in the order
shown (the film reel's order, so a backward roll runs in film order), each labelled with its film frame
number (the DX label, e.g. `17A`) or, without one (`DX_ERROR`, or no DX), `#N` with N its place in the shown
order (= the NN of its `frame_NN` file name), its Use check and "edited" when it has its own orientation or
adjustments. The thumbnails are the film reel's (the 1/8 renders of the render pool: Kodak or plain colour,
IR dust removal, the frame's adjustments and orientation; nothing new is rendered for the sheet), so they
fill in as the pool makes them. While the sheet is shown it reports the frames on screen
(`sheet-visible(first, last)`, whole rows) and the pool's waiting thumbnails are re-prioritised: those on
screen first in sheet order, the rest after (`Pool::prioritise`); nothing is dropped, because the film reel
needs every thumbnail too, and when the sheet is hidden the plain order returns. Cell size: a slider, 100 to
480 px (`settings::SHEET_CELL_RANGE`, saved as `sheet_cell`; the 1/8 thumbnails are 375 px wide at Base 16, 281 at Base 8).
Pointer: click selects a frame (the frame view's selection: one selection for reel, strip, sheet and view);
Ctrl+click adds or removes a frame from the *marked* frames, Shift+click marks the range from the last plain
click (Ctrl+Shift adds the range); double-click opens the frame in the frame view. Keys (the sheet has focus
after a click): arrows move (Shift extends), Home / End, Enter opens, Space toggles Use, Ctrl+A marks all,
Ctrl+C / Ctrl+V copy and paste adjustments. With several frames marked: the header's Use / Don't use set
Use for all of them, and Paste (button or Ctrl+V) makes the copied settings each marked frame's own,
whatever "Apply to" says (one frame marked: Paste works as before).

**Keyboard shortcuts (2026-12-20).** The window has its own focus scope around the main layout
(app.slint `keys`); keys a focused part rejects bubble up to it, text fields keep their typing, and
no shortcut fires while a dialog is open (the focus returns when the last one closes). Roll screen:
←/→ previous / next frame in the shown order, Home / End, R / Shift+R rotate clockwise /
anticlockwise and F flip (following Apply to), X toggles Use, G / E sheet / edit view, \ held shows
before adjustments, Ctrl+C / Ctrl+V copy / paste adjustments, Ctrl+S save, Ctrl+E the export
dialog; everywhere: Ctrl+O open a roll, F1 or ? the shortcuts dialog (overlay 5, also from Help).
The sheet keeps its own keys above (Up/Down by rows, Shift extends); the strip overview keeps
Delete. Arrow keys no longer nudge frame boxes (user decision: arrows change frames, no nudge
key); boxes are moved with the pointer. The strip overview is hidden by default (Show strip; it is
only for reframing). Script action `key:NAME` (`shift+` / `ctrl+`) sends keys through the window.

**Frame order** (`roll::edits::Order`, saved in edits.toml). *Film order* (default): along the strip,
reversed when the roll was read backward (DX numbers falling). *Reverse order* (sheet header) swaps film
order and reversed film order (`order = "reversed"`; a roll without DX fed tail first); on an own order it turns
that order around. *Drag-to-reorder*: dragging marked frames in the sheet (pointer moved 8 px) shows an
insertion bar and moves them, in their order, in front of the frame at the bar (`edits::move_items`); the
order becomes the user's own (`order = "manual"`: edits.toml lists the boxes in that order and the loader keeps
it; in film / reversed order the loader sorts as before). *Film order* (header) goes back. A box added in an
own order goes next to its neighbour along the strip; "Reset frames to automatic" and a format change go
back to film order. Order is presentation only: each frame's Use, orientation and adjustments live in its
box (`FrameBox`), never in a list position, and the roll balance always gets the boxes in strip order.
*Scanned order* (`order = "scanned"`, 2026-12-13): the exact order the frames were scanned in, boxes sorted by
first line and pixel with nothing reversed, neither for a backward roll nor for cut strips read against the
roll (roll lines are in feed order); "Reverse order" on it makes an own order. **Export** writes the frames in
the shown order. **File names**: DX-labelled frames stay
`frame_<label>`; a frame without a label is `frame_NN` with **NN = its place in the shown order, from 1**
(the number the frame list and the sheet show), a stem met again further down the order gets `_2`, `_3`
(`roll::frame_labels` and the pattern above). In film order of a forward roll, and of every roll without
DX, this is exactly the old rule (NN = scan order) and the CLI's `dxframes::naming`; it differs on a backward
roll's unlabelled frames (now numbered in film order) and in reversed / own orders. Changed 2026-12-10;
before, NN was always the scan order.

**Picture format** (Roll section, left panel; docs/design/frame-geometry.md). `Frame format`
Auto / Full / Half / XPan (`picture_format`) is saved with the edits, then the roll is opened again with
`OpenOpts { format }` (decided when a roll is read: the framing statistic is not kept). The
`Even light (plain colour)` switch that sat under it was removed 2026-12-25. A format change frames the roll again (`open_roll` with `reframe`): the new boxes
replace the old ones, each taking the Use mark, orientation and adjustments of the old box its centre lies
in, the order goes back to film order, and the edits are kept in memory until Save (since 2026-12-11; they
were written at once before). A frames.toml beside the roll (`<stem>_frames/`, the CLI's full-frame framing)
is used for the automatic boxes only with Auto. The roll info shows the detected format: the main
one, other formats mixed in with their counts (Auto: full frames with XPan), and "found automatically" or
"your choice" (`Analysis::kind`, `Analysis::kinds`).

## 5. Platforms, packaging, licence

### 5.1 Windows 11

- Two WinUSB bindings are needed: 0F05:F235 (firmware load) and 0F05:F135 (after the load re-enumerates)
  (loader.md §8). nusb lists only devices with a driver bound, so the app also queries the PnP tree (read-only,
  `windows-sys` CfgMgr / SetupAPI: device instances `USB\VID_0F05&PID_F235*`, `...F135*` and their `Service`) to
  tell "no scanner" from "scanner without WinUSB".
- v1 shows the Driver help panel with Zadig steps (Options > List all devices, select the F235 / F135 device,
  WinUSB, Install), one binding per identity, and re-checks every 2 s. The wizard is later work.
- Hint shown when a load fails or F135 does not arrive: connect the scanner directly to a computer port, not
  through a hub (loader.md §11: an ASMedia hub fails the descriptor phase).
- Package: zip with the exe (no installer in v1); MSVC static CRT.
- End of the program (2026-12-21, `win_exit.rs`): once the worker thread has ended (`Worker::shutdown` returned
  true: every job's stop path has run), `main` ends the process with `TerminateProcess`, after raising its
  low-priority threads to normal. An ordinary exit waits for the graphics driver: AMD's `atio6axx.dll` waits for its
  own threads in `wglDeleteContext`, and it loads Direct3D 12, whose worker threads have base priority 1; while
  other programs use every processor they get no time to end. Measured with 26 copies at once and all processors
  busy (78 runs each, end of `main` to end of process): 0.6 to 27 s before, 0.3 to 1.2 s now. If the worker has not
  ended within its 30 s, the ordinary exit is taken.

### 5.2 Linux

udev rule shipped as `packaging/linux/70-repak-lab.rules`, installed by the user (`sudo cp`, `udevadm control
--reload`, replug):

```
SUBSYSTEM=="usb", ATTR{idVendor}=="0f05", ATTR{idProduct}=="f235", MODE="0660", TAG+="uaccess"
SUBSYSTEM=="usb", ATTR{idVendor}=="0f05", ATTR{idProduct}=="f135", MODE="0660", TAG+="uaccess"
```

`UsbError::Permission` shows this text. Package: AppImage or tarball; needs an OpenGL driver or the software
renderer.

### 5.3 macOS

No driver needed (IOKit). Unsigned `.app` in v1 (Gatekeeper: right-click > Open); signing and notarisation later.
Tested on a Mac by the user (reported 2026-12-24): works.

**Quit goes through the close path (2026-12-21, `src/macos_quit.rs`).** Cmd+Q ended the app without the
unsaved-edits prompt (and would have skipped a running scan's clean stop path). Cause, from the sources
(Slint 1.19.1, winit 0.30.13, muda 0.21.2): Slint's backend-selector enables the winit backend's `muda`
feature, which turns winit's own menu off (`i-slint-backend-winit` lib.rs `BackendBuilder::build`,
`with_default_menu(false)`) and installs muda's default app menu when the window has no `MenuBar`
(winitwindowadapter.rs, `MudaAdapter::setup_default_menu_bar`); its Quit item is
`PredefinedMenuItem::quit` (muda.rs `create_app_menu`), selector `terminate:` (muda
platform_impl/macos/mod.rs). winit's application delegate (`WinitApplicationDelegate`,
platform_impl/macos/app_state.rs) answers only `applicationDidFinishLaunching:` and
`applicationWillTerminate:`, so `-[NSApplication terminate:]` proceeds straight to exit; no
`CloseRequested` reaches Slint. The Dock's Quit and logout end in `terminate:` too. Fix: after the
window is created, `route_quit` adds `applicationShouldTerminate:` to the delegate's class at run time
(objc2 `class_addMethod`, encoding `Q@:@`): it answers `NSTerminateCancel` and, on the next event-loop
turn, dispatches `CloseRequested` to the window, the close button's exact path (prompt, clean stop,
window hides, event loop ends, `main` returns). The menu stays as it was ("Quit Repak Lab", Cmd+Q).
Side effect: a logout or shutdown is cancelled by the app (macOS reports it) and the close path runs;
the user logs out again once the app has closed. Not chosen: a Slint `MenuBar` with a `role: quit`
item (also replaces muda's Quit, but covers neither the Dock nor logout, and would show a menu bar on
Windows/Linux).

### 5.4 Slint licence

Slint is offered under GPL-3.0-only OR Slint Royalty-free Desktop, Mobile and Web Applications License 2.0 OR the
commercial Slint Software License 3.0 (crate metadata, slint 1.19.1). Recommended: **Royalty-free 2.0** (text read
from the crate's `LICENSES/`), so our code stays MIT OR Apache-2.0 and the GUI binary is not forced to GPL-3.0.
What we must do:

1. Show the `AboutSlint` widget in an About dialog reachable from the top-level menu (condition 2(a)); alternatively
   the "Made with Slint" badge on the download page (2(b)). We do 2(a).
2. Desktop use only (no embedded systems); do not distribute Slint on its own; the app must not expose Slint's API
   (we don't: it is a binary).
3. Keep Slint's licence notices; add `THIRD-PARTY.md` naming Slint, its licence choice and a link, shipped with the
   binaries.

The licence choice is the user's decision; GPL-3.0 would also work but makes the GUI binaries GPL-3.0.

## 6. Phased plan

One agent per milestone; "HW" milestones run in the main session with the user present. Every milestone keeps
`cargo test` and `cargo clippy --all-targets` clean and §2.9 intact. (The table is the plan as written in
2026-12; its file names are those of the time: scan folders and `.txt` files became packed rolls and TOML on
2026-12-11, session.md §11.13-11.14.)

| # | Milestone | Who | Proof |
|---|---|---|---|
| 1 | Move nusb transports + enumerate/open/load into `usb` (feature `usb`); CLI uses them | worker | all `--dry-run` outputs identical (diff before/after); tests unchanged |
| 2 | Move CLI `frames.rs` file work into `roll` (+ positional `StripFile`, writers into `export`) | worker | `frames` on a stored scan dir: every output file byte-identical (whole-file compare) |
| 3 | `job` layer: Event, StopToken, JobError; `poll_tick`, `reset_run_state`, `Progress::Start` tables; CLI `scan`/`led-cal`/`lamp-off`/`load-firmware` call jobs | escalation | replays unchanged; new fake-device test: stop token set mid-corrections and mid-scan → stop-path packets present, `JobError` mapping |
| 4 | `sim` feature: simulated scanner (allow-listed replies, warm lamp, EP6 lines from a given strip.raw) | worker | sim scan of a stored strip writes a strip.raw equal to the source range |
| 5 | `worker`: thread, commands, idle poll, catch_unwind safety, bounded shutdown | worker | sim tests: Stop during calibration / scan / shutdown; poll errors end the connection |
| 6 | GUI skeleton: window, settings, device bar, state machine, About/AboutSlint, driver help text; runs with `--simulate <scan dir>` only for agents | worker | state machine unit tests; screenshots under sim |
| 7 | Roll screen offline: open dir, overview tiles, auto boxes, edit, edits.txt, thumbnails, frame view, orientation | worker | on a stored scan: boxes equal frames.txt; edits round-trip |
| 8 | Kodak-style preview + export pipeline (TIFF16, JPEG, PNG), render pool, caches | worker | plain export TIFFs byte-identical to `frames` output for unedited boxes; Kodak PNG pixels equal `frames --kodak-install` |
| 9 | Live scan screen: LivePreview thread, Lines queue, phases, status panel, Stop UX, close-during-scan | escalation | sim scan end to end; queue-full drops do not touch strip.raw |
| 10 | **HW**: device detection, firmware load, connect, idle poll for 10 min (temps, LEDs off confirmed, guide byte), Lamp off | main + user | log of ticks; no unexpected conditions |
| 11 | **HW**: GUI scans Base 16 neg and Base 8 neg; Stop during corrections; Stop during film; window close during film | main + user | LEDs dark and motor stopped each time (status + eyes); scan.txt end reasons; strip.raw opens in `frames` |
| 12 | Packaging (replaced 2026-12-20 by docs/design/release.md: Windows installer x64+ARM64 with the WinUSB driver step, macOS universal .dmg, Linux portable tar.gz x86_64+aarch64, THIRD-PARTY.md) | main | builds on CI per OS |
| 13 | **HW** on Linux and macOS (if the user has the machines) | main + user | connect, load, one scan |

Open points carried into the milestones: whether TLB's idle poll at 200 ms with our every-tick lamp reads is fine
over long idle periods (milestone 10); Kodak render time per frame on typical machines (measure in 8, adjust the
debounce and priorities); the Windows PnP query's exact API (milestone 6, read-only).

## 7. Visual design system

**Repak Lab "Darkroom" (user decision 2026-12-13; supersedes the neutral-grey palette below where they differ).**
The app is named Repak Lab. Chrome is warm near-black (`#17130f` window, `#1b1612` panels) with one amber accent
(`#f0a640`, text on it `#1a1208`); group labels are IBM Plex Mono capitals in amber-brown (`#b98a4a`); text is IBM
Plex Sans. Both fonts are bundled (`ui/fonts/`, SIL OFL 1.1). Everything behind an image stays neutral
(`#121110`, reel and sheet `#0b0908`), so colour judgement is not biased. The film reel and the contact sheet's
rows are drawn as negative strips (sprocket holes along both edges, the edge print, number and Use, above each
frame). The header holds the mark and name (a click goes to the start view), SCAN | ROLL tabs, the scanner state
in mono capitals ("No scanner detected" when none), and "?" (help, with About) and settings buttons. The start
view asks "What are we doing today?" with Start scan and Open roll cards and the recent rolls (`recent.toml`
beside settings.toml, `src/recent.rs`). Eject sits under Stop (2026-12-20, user request; replaced Advance
film): enabled only while the guide sensors read film (the idle poll adds one read-only PicL 0x93 reading,
`DeviceStatus::film_in_guides`), it runs the film forward at full speed until guide channel 0 or 2 has read
clear for 300 ms (either, not both: the half-width leader tongue stays in the feed guide over one sensor once
the drive lets go of it, hardware 2026-12-20), then 1.5 s more to carry the tail out of the exit, at most 3 min (30 s was too short for a 38-frame roll) (`session::advance::eject`,
CLI `eject`). The approved mock-ups are the design
canvas "Repak Lab: screen designs". Token values: `ui/theme.slint` (the table in §7.1 is the older palette).

One design system for the whole GUI (2026-12-07). Decisions from the user: a **neutral dark theme** (a photo tool:
neutral greys so the interface does not bias colour judgement, chrome recedes behind the images) and **compact
density** (as much room as possible for the frame, the strip and the reel).

### 7.1 Tokens (`ui/theme.slint`, global `Theme`)

| Group | Tokens | Values |
|---|---|---|
| Surfaces (dark to light) | `canvas` (behind images), `background` (window, gaps), `panel` (side panels, bars), `header` (section headers), `raised` / `raised-hover` / `raised-pressed` (controls), `overlay` (dialogs), `scrim` | #161616, #1e1e1e, #262626, #2c2c2c, #333333 / #3c3c3c / #2c2c2c, #2a2a2a, #000000b0. Pure greys (R = G = B), no tint |
| Lines | `border`, `divider`, `border-width` | #3a3a3a, #303030, 1 px |
| Text | `text`, `text-secondary`, `text-disabled`, `text-on-fill` | #e3e3e3, #a3a3a3, #646464, white |
| Accent (one) | `accent` (+ `-hover`, `-pressed`, `-subtle`) | #4c8bd0: selection, primary action, progress, focus |
| Semantic (muted) | `success`, `warning`, `danger`, `danger-fill` (+ hover/pressed) | #6aa874, #c8a050, #d0645c, #a5433c |
| Type | one font (the system UI font); `font-small` 11, `font-body` 12, `font-strong` 13, `font-title` 15 px; weights 400 / 600 | |
| Spacing | `space-1..6`: 4, 8, 12, 16, 24 px (4 px grid) | |
| Sizes | `control-height` 26, `control-large` 36, `bar-height` 40, `status-height` 24, `section-header` 28, `left-panel-width` 232, `right-panel-width` 264, `panel-handle` 12, `reel-height` 112, `tile-width` 116 px | |
| Radii | `radius-small` 3, `radius` 4, `radius-large` 6 px | |
| Focus | `focus` #7fb0e6, `focus-width` 2 px | |

`Palette.color-scheme` is set to dark at start so the std widgets we still use (`LineEdit` inside `TextField`,
`ScrollView`, `AboutSlint`) match.

### 7.2 Components (`ui/components.slint`)

The fixed set; screens use nothing else (plus layouts, and `Image` elements inside a `Canvas`):

- `Label` (text on a panel: `secondary`, `small`, `strong`, `dim`), `MessageLine` (text with a tone dot).
- `Button` with `kind`: `primary` (accent fill, one per area at most), `secondary` (raised), `quiet` (no fill
  until hovered: top-bar links, low-weight actions), `danger` (red fill: Stop, Lamp off, the stop-failed
  confirmation); compact height, `large` for a panel's main action; disabled state; keyboard focus ring (Tab),
  Space/Enter activate; accessible role button. `IconButton` (square, one glyph: dialog close).
- `Segmented` (one of a few choices: Scan / Roll, This frame / Whole roll, film, resolution).
- `Toolbar` (slim horizontal bar), `StatusChip` (scanner state: tone dot + plain label; the problem tone fills red).
- `Section` (side-panel section: header with chevron, title and an optional badge such as "Coming later";
  collapsible, `collapsible: false` for the Scan section with Stop), `SidePanel` (fixed-width scrollable column of
  sections), `PanelHandle` (12 px edge strip that hides or shows a side panel).
- `Canvas` (dark image well), `EmptyState` (centred title + note on a canvas).
- `FormField` (label, input, help or validation text with a tone), `TextField`, `Check`.
- `Slider` (compact, a click jumps to the position, double-click resets to the default, `changed` while
  dragging and `released` when let go) and `SliderRow` (label, value readout, slider; `signed` shows a "+";
  the label brightens when the value is off its default): the Adjustments section (§7.8).
- `ProgressBar` (thin, accent), `Tile` (film-reel thumbnail: image, number, "Use" check, accent ring when
  selected; excluded frames dimmed).
- `Dialog` (scrim, card sized to its content up to the window, header with title and close button, Escape closes
  unless `closable: false`; `card-height` for a fixed height that the body fills, as the film dialog) and `ListRow`
  (a selectable list row: text, a small tag, a mono value at the right) and `DialogFooter` (note left, actions right; primary action rightmost).

### 7.3 Layout and context

```
top bar:   [state chip] [scanner name] .. [Scan | Roll] .. [device action] [Lamp off] Settings Help About
middle:    [left panel] < | main frame | > [right panel]
bottom:    film reel (thumbnails of the open roll; click selects, "Use" includes in export)
           status line (last activity or message, firmware progress, roll status)
```

- **Context**, chosen from the app state, not a docking system: `context = scan` while a scan or calibration runs
  (Stop reachable), else the user's choice in the top bar (`screen` 0 = scan, 1 or 2 = roll).
- **Scan context**: left = Scanner (name, manual Start scanner / Connect / Disconnect, shown only when possible),
  Scan settings (film: C-41 / Slide / B&W with a "C-41" tick under B&W; resolution: Base 16 / Base 8 / Base 4, and
  "Infrared dust and scratch removal", §7.7); main = live view (the newest 2.5 frame pitches of the strip, empty state with the phase text
  before the film); right = Scan (Start scan, large red Stop, not collapsible, the five steps Warming up /
  Calibrating / Waiting for film / Scanning / Finishing, a progress line), Scanner status (lamp state and
  temperatures in plain words; during a job from the job's own poll ticks). See §7.5 for milestone 9 as built.
- **Roll context** (rearranged 2026-12-11 after the user's review): left = Roll (roll file, Open, summary,
  "Scan more strips into this roll" on a cut-strips roll, which switches to the scan view while it runs, frame
  format, Reset frames to automatic), Colour (Kodak / Plain, film, IR dust removal), Frame
  (rotate left / right, flip, apply to this frame or the whole roll; the add / remove box buttons are gone:
  framing is automatic, boxes still drag and resize on the strip); main = header (Frame | Sheet as two icon
  buttons, one picture and a grid, the shown one filled with the accent, keys E and G, option A of the user's
  mock-up review 2026-12-11; the frame's
  name and size, or the sheet's Order Film / Reversed (/ Custom after a drag), "N selected: Use all / Skip all"
  only with several marked, a Size slider for the thumbnails; Show strip, and for the frame a Fit button, a zoom
  slider from fit to 200 % on a log scale with the percentage of the full-resolution frame; the mouse wheel zooms
  about the pointer, dragging pans; past fit the full-resolution render is asked for, the half-size one shown
  scaled until it arrives: `FrameZoom` in roll.slint), the strip band, the
  selected frame or the contact sheet; right = Export (a button opening the export dialog, with the running
  export's progress below it), Adjustments. The selected frame has a 3 px accent ring and an accent label tag
  in the reel, the sheet and the strip. The Scan context's Activity log shows only with Settings > Advanced
  "Debug logging"; "Record raw DX sensor data" moved there too (on by default).
- A side panel is absent when its context has nothing for it, and the user can hide either with its edge handle
  (left remembered per context), giving the frame the space. Panel widths are fixed (resizable later).
- The device bar holds one device action that follows the state: Stop (danger) while a job runs, else Start
  scanner / Connect (secondary) or Disconnect (quiet), hidden when none applies; firmware load and connect are
  automatic (`state.rs` `auto_step`), so these rarely show. Lamp off (danger) shows while connected and idle.

### 7.5 As built: milestone 9 (live scan, 2026-12-07)

- Start scan: mode from the scan settings, roll file = "Save scans in" + `YYYY-MM-DD_HHMM.fx35` (local time),
  `_2`, `_3` ... when it exists (an existing roll is never reused or overwritten; updated 2026-12-11, was a folder);
  `Limits::for_res`. The F-135 (not Plus) cannot start a scan (the library refuses it).
- Phases come from the job's events: `JobStarted` = warming up, the first `Phase` other than `Guide` = calibrating,
  `ScanStarted` = waiting for film ("Feed the film into the scanner now."), a `ScanProgress` with film =
  scanning, the scan's `Note` lines (written after the stop path) = finishing. The progress line counts frame
  pitches of stored film and the elapsed time.
- Live view (`src/live.rs`): the UI thread drains the worker queue (≤ 32 unread line blocks, drops counted there)
  and hands `ScanStarted` and each `Lines` block to a `LiveFeed` (its own bound, 32 blocks, never blocks, drops
  counted), read by one preview thread per scan: `correct14`, registration by the stagger, `bin` = stagger
  columns (as the roll overview), display fit `colour::Render::fit` on every picture until 2000 film lines, then
  every 10 000; a picture at most every 200 ms. Dropped blocks become empty columns; strip.raw is written by the
  job before the hand-off (test `live::full_live_feed_drops_previews_not_strip_raw`, feature `sim`).
- Frames are not found during the scan (the library's framing is a whole-strip pass); when the scan ends with
  `frameable`, the window switches to the Roll context and opens the folder (framing and Kodak colour as m7/m8).
  The GUI does not write `frames/` (the CLI's frame files); export does that on request.
- Job failures (`Failed`, `File`) of a scan or calibration show a plain sentence; the session's text goes to the
  log. `StopFailed` stays the modal.
- Strip band (roll context): the pointer shape shows what a press does (same hit-test as the drag): edges
  ew/ns-resize, corners nwse/nesw-resize, inside move, add mode crosshair; kept during a drag.
- Development flags (simulator only, refused without `--simulate`): `--sim-pace` (SimPace: settles at 1/10,
  6000 gate lines before the film, 2000 lines/s), `--sim-scan`, `--stop-after S`, `--close-after S`; also
  `--out-root DIR` and `--shots PREFIX T1,T2,...` (several screenshots, then quit through the bounded shutdown).

### 7.5.1 Live film code (DX) (2026-12-08)

- Library: every PicL 0x90 reply the scan reads (poll ticks and the drain before the stop path) is reported once,
  right after it is read, as `scan::Progress::Dx` -> `job::Event::Dx(Vec<u8>)`: exactly scan.toml's `[dx]` replies in
  their order (test `sim::tests::dx_events_are_the_replies_of_scan_toml`). Nothing sent, no timing and no file
  changes. The worker forwards them as control events (never coalesced or dropped).
- GUI (`src/dxlive.rs`): the replies of the current scan are kept and `dx::read` runs again after each; the Scan
  context's right panel has a "Film code (DX)" section (shown from Start scan on, kept after the scan): waiting /
  code seen on a side / read (name from `films::describe`, frame, agreeing readings against `dx::MIN_VOTES`,
  side) / codes seen but none read / not read at Base 8; the badge holds `DX product-generation`. Below it the
  latest code is drawn from its decoded bits (clock track above, data track below, start bar left), labelled
  as drawn, not photographed.
- Removed (user decision, 2026-12-08): the drawn film-edge illustration (rebate bands with sprocket holes and the
  codes at their lines above and below the live picture, its "Show film edge" toggle and caption). It looked
  like a scan of the edge but was drawn; there is no edge illustration until real sensor data shows the edges
  (see the optional raw DX capture, session.md §11.10, and "Record raw DX sensor data" below). The live
  picture is back to its earlier layout (full width, at most 420 px high). The DX section and its barcode stay.
- Facts kept from that work: TMR1 counts one per scan line from the scan's 0x91 (last reply 16417 vs 16415 lines
  read, run 2026-12-07_2323); the DX sensors sat 261 lines upstream of the CCD in that run (guide-covered record
  at 3199, film start 3460).
- Settings > Advanced: check box "Record raw DX sensor data" (on by default, saved as `dx_raw` in
  settings.toml) sets `scan::Limits::dx_raw`.
- Simulator: `Sim::replay_dx` (opt-in, the GUI's `--simulate` calls it) serves the stored scan.toml `[dx]` replies, bytes
  unchanged, once the served lines reach them, raising FX2 STATUS bit 7 and PicL flag 0x20 so the session drains
  them as on hardware.

### 7.6 Film section and the "Choose film" dialog (2026-12-21, user request)

Replaces the "Film" drop-down of the Colour section (`src/roll_view/film.rs`, `FilmSection` and `FilmChooser` in
`ui/roll.slint`).

- **Film section** (left panel, under Roll; every kind of film). The film's name and ISO, and under it one word:
  "Detected" (the code read from the film: scan.toml `[dx]`'s voted code, else our decoder's) or "Chosen". Nothing
  read or chosen: "No film detected". Films that share a code get their common name ("Kentmere 100 or 400").
  Button "Change…" ("Choose film…" without one), and "Use detected" when a film is chosen on a roll whose film was
  read. On colour negative a note says what the film does to Kodak's roll correction: the correction only tests
  that a code is present, without one it skips its film step (strong casts); which code it is does not change the
  result (`render/sba.rs` `pass_refs`).
- **Dialog.** A search field (focused), the types All / Colour negative / B&W / Slide (opens on the type the roll
  was scanned as; films whose type the table does not know are under All only), the brands on the left and the
  selected brand's films on the right, by type, with the ISO. Every film of the table is always listed (user
  decision 2026-12-21: no "discontinued" switch or marks). Brands: the well-known makers first
  (`films::MAKERS`), a divider, the others by the alphabet. Films: by line, a line's speeds in order before its
  variants (Gold 100, 200, ... then Gold II 100), models that are only a number last and shown with their brand.
  It opens on the brand of the film detected or chosen, with that film selected; every film on the code read is
  marked "Detected".
- **Search** covers all types and brands, whatever was shown before; matches are listed by brand. A type tab or a
  brand then narrows it; clearing the text goes back to browsing. The first match is selected.
- **Keys and pointer.** Up / down move in the films; left goes to the brand list, right back (with an empty search
  field, else the arrows are the text's); Enter or a double click uses the film, Escape closes. "My film isn't
  listed" is `other`: no film name, and on colour negative the film step still runs.
- **Saved** per roll in `edits.toml`: `film` = `scan` / `other` / `code` with `film_code`, and the chosen film's
  `film_name` and `film_iso`, since several films share some codes. The two name keys are optional: a file without
  them reads and is written as before, and older versions of the app ignore them (they name the film by its code).
  `unknown` (no code, shown as "No film") is no longer offered but still read. Using the film that was read keeps
  `scan`.
- **Films without a DX code** (2026-12-21): CineStill, Neopan Acros, Kodak Vision3 and other well-known 35 mm films
  whose edge has no code are in the list by name (rows with an empty code in `films.tsv`, from the `nocode` lines
  of `overrides.tsv`). Choosing one saves `film = "other"` with `film_name` / `film_iso`: Kodak's roll correction
  treats it as "My film isn't listed", and older versions of the app show just that.
- **Default adjustments per film** (2026-12-21, user request; `src/film_defaults.rs`). "Save as default for this
  film" keeps the shown frame's own adjustments, or the whole roll's when it has none (a line under the button says
  which): all of §7.8 and §7.9, not crop, orientation or frame choice. It is off when they are neutral or already
  the default. "Remove default" takes the default away. Neither changes the roll shown. A roll without
  `edits.toml` opens with the default of the film read from it, and "Export each roll" uses it too; a roll with
  saved edits opens as saved. Another film chosen on a roll brings its own default (or neutral) only while the
  adjustments are the ones the app gave (`Loaded::auto_adjust`: the default it opened with, or none) and no frame
  has its own. "Film default" beside "Detected" / "Chosen" says that the roll's adjustments are the film's default.
  "Use film default" (2026-12-23) gives a roll that already has other adjustments the film's default: the roll's
  adjustments become it (and count as the app's again for a later change of film); frames with their own keep
  them, and the note under the button counts them. Kodak's only per-film setting, `defaults.ini` (docs/re/ansel.md
  §14), is the same idea, added to the user's values and shipped empty.
  Every film starts without a default.
  Kept in `films.toml` in the config folder (§4.5), one table per film, found by name and code together:
  `[[film]]` with `name`, `code = [95, 13]` (absent without a code) and `[film.adjust]` with the keys of an
  `edits.toml` adjust table and `noise`. Unknown keys are kept; a file that cannot be read is never overwritten.
- The name chosen is used wherever the film is named (`export::film_meta`): roll head, recent rolls (updated by
  Save too), `%film%` / `%iso%`, the files' metadata, index sheets, export.txt. Colour depends on the code only;
  a change makes the roll balance again in the background.
- The lists are made once per change of search, type or brand (`FilmDialog::update`) and shown in virtualised
  `ListView`s with rows of one height.
- Script actions (`--roll-do`): `film:scan|unknown|other|P-G`, `film:dialog`, `film:search:TEXT`, `film:tab:0-3`,
  `film:brand:ROW`, `film:select:ROW`, `film:use`, `film:save` / `film:remove` / `film:usedefault` (the film's default).

### 7.7 Infrared dust and scratch removal (2026-12-09)

- Scan settings: resolution "Base 16 / Base 8 / Base 4", then a check box "Infrared dust and scratch removal"
  (saved as `ir_clean` in settings.toml, on by default). Base 4 always scans the IR lane: the box shows ticked and
  fixed there. At Base 8 / 16 it sets `scan::Limits::ir`; for Slide / B&W it shows unticked and disabled (the
  saved choice is kept for colour). `main.rs` `scan_choice` refuses Base 4 or IR with other films than colour
  negative before anything is sent (the reason shows under Start scan; the library checks `Mode::supported_ir`
  again). The DX panel knows that Base 8 reads the film code only with IR (`DxLive::start_ir`, `dx_word_ir`).
- Roll screen, Colour section: when the roll has `strip-ir.raw` (and its `dark_ir`/`bright_ir` tables), a check
  box "Remove dust and scratches (IR)", per roll, on by default, saved in `edits.toml` as `ir_clean = false` when
  turned off. Hidden for rolls without IR; a note says so when the IR files are there but unreadable.
- Cleaning is the library's (`ir::Cleaner`, `ir::Patch`, docs/design/ir-clean.md): per frame box the IR mask and
  fill run once, on the render pool thread that first needs the frame, and only the filled pixels are kept (a few
  percent of the frame) in the cleaner's cache by box geometry; a second thread asking for the same box waits for
  the first. Every frame image is made through `Roll::box_x14`, which applies the patch, so thumbnails, the view,
  Kodak's rendering and export (TIFF, PNG, JPEG) all get the same cleaned pixels; export.txt says it was on and
  how many pixels each frame had filled. The Kodak roll balance is measured on the frames as scanned (unchanged
  by the switch). strip.raw and strip-ir.raw are only read. Release build: about 0.65 s per Base 16 frame
  (2000 x 3000 px, CLI `frames --ir-clean` on b16ir-1), so a roll's thumbnails fill in over a few seconds.
- Script action `ir:0|1` (development, `--roll-do`).

### 7.8 Image adjustments (2026-12-09)

User request: a modern set of the adjustments film-lab software commonly has, at least as good as
the original Kodak software's. Presentation and export only: strip.raw, strip-ir.raw and the tables
are only read.

**Kodak's set (docs/re/ansel.md §14).** Per picture: Red, Green, Blue, Brightness, Contrast,
Sharpness (each -1000..1000, one click 25), Saturation (-5..+5, ICC effect profiles), B&W effect
(neutral / warm / cold / sepia profiles), red-eye. Colour and brightness are offsets on TLB's 12-bit
printing-density values, contrast a slope about 1550, sharpness an unsharp mask with a 3-tap kernel,
all after the scene balance and before the ICC transform.

**Our set** (library `repak_lab::adjust`, `Adjust`, `CONTROLS`; integer steps):

| Control | Range | What it does | Kodak |
|---|---|---|---|
| Brightness | -40..40 | + (step x 25.6) code values on all channels | Brightness, same unit (one click) |
| Contrast | -40..40 | slope 1 + 0.0125 x step about the pivot (0.5..1.5) | Contrast, same formula |
| Highlights | -100..100 % | shifts the light tones (smooth ramp pivot..white, on the neutral so colour is kept), up to 35 % of pivot..white | ours |
| Shadows | -100..100 % | the same for the dark tones (black..pivot) | ours |
| Cyan - Red, Magenta - Green, Yellow - Blue | -40..40 | + (step x 25.6) on one channel: printer-style colour keys | Red / Green / Blue, same unit |
| Pick neutral | button | click a grey or white spot of the frame: the three colour keys are set so it comes out grey (other controls kept) | ours |
| Saturation | -100..100 % | distance from the pixel's neutral density x (1 + s/100) | Saturation (Kodak: 11 ICC profiles, about +-15 %) |
| Sharpness | 0..100 | unsharp mask on the neutral (no colour fringes), Kodak's (1/4, 1/2, 1/4) kernel, amount 0..2 (100 = Kodak's 200 units) | Sharpness (Kodak per channel) |
| Noise reduction | 0..100, 0 = off (the default) | Kodak's noise filter (ansel.md §15), its thresholds x n/100; 100 = Kodak's full strength; negative film only | Kodak's PNR, always on there by film speed and exposure |

Order per pixel: shadows/highlights, contrast, brightness + colour, saturation, then sharpening
(since 2026-12-11 the tone curves and colour grading come before sharpening, §7.9).

**Noise reduction** (2026-12-21, user decision: off by default; `repak_lab::roll::denoise`). Unlike the others it
runs first, on the frame's full-size 12-bit planes after the infrared cleaning:
- Kodak colour: before the balance, as Kodak does; the roll balance is measured on unfiltered frames.
- Plain colour negative: the same planes. B&W: the grey value chosen under "Grey from",
  filtered once with the green noise table. Slides have no printing-density planes: the slider is disabled and a
  line says so.
- Film speed: the chosen or detected film's ISO in our film list, else Kodak's table for its code, else 400 (the
  middle of the range and the commonest speed; the line under the slider says which speed is used). Our list comes
  first because Kodak's table has no speed for many codes (Portra 160's 95-14). A speed Kodak has no settings for
  takes the nearest one that has (`pnr::nearest_speed`: 500 -> 400, 250 -> 200); Kodak's own rule would use the
  ISO 100 table for all of them. ISO 800 differs in kind: Kodak filters it on five scales, the others on one.
- The filter always starts from the full-size frame and the view is reduced afterwards, so the fit view shows what
  an export shows at that size; index sheets and other reduced prints are made the same way. Thumbnails leave it
  out (stated under the slider). The render threads keep the frame's full-size planes (`Ctx::planes`), so a slider
  move re-runs filter, balance and output: about 65-80 ms on the Base 8 fit view, 0.2 s for the first one.
- Files: TIFF, PNG, JPEG and print pages; export.txt has the slider value per frame and the film speed.

**Where they apply.** All other controls work on values linear in density with print-positive sense, so
they act like a printer's density and colour keys whichever rendering is chosen:
- Kodak colour: `render::Kodak::render_adjusted`, on the 12-bit values after the balance LUT,
  falloff and tone stage, right before the ICC chain (where Kodak applies its own settings). Pivot
  1550; black and white ends where the ICC chain's grey output reaches 5 % / 95 % (12-bit 1000 and
  2040 with the bundled profiles).
- Plain: `Roll::frame_x` / `frame_rgb8`, on the display value x converted to code values
  (x x span: film base 0, span = white), pivot at x = 0.3 (mid grey after the display gamma);
  positive film (linear transmission) through its density 1000 x log10(x), pivot 18 %.
- Sharpening is exact at full size (100 % view, export); the fit view (1/2) gets half the amount,
  thumbnails none.

**UI** (right panel, section "Adjustments", component `AdjustSection` in roll.slint, built from
`SliderRow`/`Segmented`/`Button`/`Check`): "Apply to: This frame / Whole roll" (own state, default
This frame), groups Light / Colour / Detail, a value readout per slider (the label turns bright when
moved), double-click resets one control, a click jumps to the position, Pick neutral (crosshair on the
frame, Fit or 100 %), Copy / Paste / Reset all, "Show before adjustments" (the view only; the note line
says "before adjustments" / "adjusted"), and a note saying whose settings are shown.
- This frame: the frame gets its own settings (`FrameBox::adjust`). Whole roll: the roll's settings
  change, and the moved control is set on every frame with its own settings too (their other
  controls stay). A frame whose own settings equal the roll's goes back to the roll's.
- Live preview: a slider move re-renders only the shown frame (the pool's latest-wins view job is the
  debounce: one render runs, the newest waits); a view made with older settings still replaces an
  even older one (`Entry::aepoch`), so the view keeps up while dragging. The render threads keep the
  last view's image before the adjustments (`Ctx::prepared`: Kodak's 12 bits after balance and
  falloff, or the plain display values; keyed by box, balance generation, scale and IR), so a slider
  move re-runs only the adjustments and the output step: release build, Base 16 fit view 35-48 ms
  against 130-155 ms for a full render. Thumbnails and the saved file follow when the slider is let
  go. The screen-size view cache is keyed by the settings too.
- The neutral picker reads a 9 x 9 pixel square at the clicked point (orientation undone,
  `Orient::source_frac`) in the rendering shown: Kodak's balanced 12-bit values (falloff left out) or
  the plain code values; it waits while Kodak colour is still being prepared.
- Script actions (development, `--roll-do`): `adj:KEY:V`, `adjmode:frame|roll`, `before:0|1`,
  `pick:FX:FY`, `copy`, `paste`, `adjreset`, `kodak:0|1`, and `waitbal` / `waitview` (the rest of
  the script runs once the roll balance / the selected frame's current view is in).

**Storage** (edits.toml: `roll_adjust = { brightness = 2, red = -1 }` and a box's `adjust = { ... }` /
`adjust = {}` (own settings, all neutral); only the non-zero controls are written, by their
`adjust::CONTROLS` keys; files without these keys read as none). Noise reduction stands beside the tables, as
`roll_noise` / a box's `noise`, only when it is on: older versions refuse a roll with an unknown control in an
adjust table, but pass over other keys. The settings live on
the box, so they stay with the physical frame when the display order is reversed (§4.7) or boxes
are re-sorted. "Reset frames to automatic" makes new boxes (their own settings go; the roll's stay).

**Export.** TIFF (plain 16-bit), PNG/JPEG (Kodak or plain) all apply the frame's settings;
export.txt has a line per frame `NAME: adjustments none | brightness +6, red +2`.

**B&W rolls (2026-12-20, user decision).** A roll scanned as B&W or B&W C41 (`colour::Path::Grey`)
gets its own panel: Light, the master curve only, **Toning** (presets None / Warm / Sepia /
Selenium / Cool from `adjust::TONES`, plus a Strength slider; below), **Split toning** (shown on demand: hue and strength of the shadows / highlights
zones, balance), **Grey from** (R+G+B, Red, Green, Blue; control 19 `grey_from`; the dye image of
B&W C41 differs per channel, on silver film one channel can be cleaner), Detail. The colour
controls (C-M-Y, saturation, R/G/B curves, neutral picker) are hidden and ignored on B&W
(`Adjust::for_grey`), so settings saved earlier never tint a B&W roll. The grey value is made in
the adjustment step (`Adjust::grey_step`; `Roll::frame_x_raw` / `Render::x_rgb` keep the three
channels until then, so Grey from works on the cached view). Export: a B&W frame whose pixels are
all neutral (no toning) is written greyscale (JPEG Luma, PNG colour type 0, TIFF BlackIsZero,
`roll::export::neutral`); toned frames stay RGB. Script action `tone:N`.

*Warm and Sepia are Kodak's* (2026-12-21; ansel.md §17, `render::bw::Tint`): the last step on our own grey
picture. Each grey gets the colour (Lab a and b) Kodak's profile gives a grey of its lightness and keeps its own
lightness, so brightness and contrast do not change; black and white stay clean, unlike with a tint. 100 =
Kodak's strength, where the preset starts. Controls 21 `tone_warm` and 22 `tone_sepia`, kept beside the adjust
tables like the noise reduction (§4.6), ignored on colour film. Kodak's Neutral is left out: its profile gives a
neutral grey of the same lightness, which our picture already is. Selenium and Cool are our tints (global
grading zone). Rolls saved with the older Warm and Sepia tints (hue 35 and 28 in the adjust table) keep their
look and show as Warm / Sepia; picking the preset again gives Kodak's.

*Red-eye* (2026-12-22, ours: Kodak's software stored a red-eye box but never applied it).
**Parked** (user decision 2026-12-22): it still did not work on the frame-22 test photo, so the
buttons are out of the panel and `redeye::PARKED` stops renderings applying saved eyes (they stay
in edits.toml) until it can be tested on suitable photos. What follows is the parked design. The
adjust panel's **Red-eye** button arms a click on the frame view (crosshair; the button again or
Esc ends it). A click looks for the pupil in the view shown (`redeye::find`), within a search circle of 4 % of
the frame's short side. Redness ((R - max(G, B)) / R) and lightness are smoothed against grain; near
the click the spot must be redder (at least 0.3, and 0.06 above the circle's median) and darker (0.1
below the median lightness) than its surroundings. Flash photos on colour negative often give a dull,
dark red pupil with redness hardly above warm skin (frame 22 of 2026-12-11_1815: pupil about
105/55/55 on skin about 185/125/120), so the pupil's extent comes from its darkness: 16 rays from a
centre run until they leave the samples darker than halfway to the surroundings (near-white
catchlights count as pupil, short gaps are skipped), and the centre moves to where opposite rays
balance. The typical (median) ray is the radius, so a leak into lashes along a few rays does not
count; uneven rays (75th over 25th percentile above 2, e.g. lips) or long ones (over 0.6 of the
search circle, e.g. clothing) are refused with "No red eye found here." in the status line. A found
pupil is kept as `[line, pixel, radius]` in strip coordinates (the median ray plus 20 %), so it stays
on the eye through rotate, mirror and box edits. The fix (`redeye::fix_rgb8`, `fix_x`) runs on every
rendering of the frame after the colour and the adjustments, before turning: in the circle, red and
magenta pixels go to a dark neutral grey at the eye's own dark level (0.9 of the circle's darkest
tenth, or of the pixel's green and blue if darker), fully in the inner three quarters and fading to
the edge. Red here is `(max(R, B) - G) / max(R, B)` with blue not above red by more than a quarter
(0.28..0.4 on the mean colour of a small neighbourhood, so grain leaves no speckles, and at least
0.24..0.3 on the pixel itself); near-white catchlights (lightness 0.8..0.9) are kept. On frame 22 of
2026-12-11_1815 the red is a magenta glow round the catchlight (about 185/99/128), lighter than the
red-brown iris (about 115/63/61) and about as light as the skin (about 200/150/130, which stays below
0.3). Two earlier rules failed there: red pulled to green and blue (missed the glow's blue, left the
pupil mid-grey) and "darker than the surroundings" (darkened the iris, missed the lighter glow).
Plain colour works on the display values through the output gamma (`Roll::frame_x` for the 16-bit
TIFF, `x_to_rgb8` for 8-bit and the view), Kodak's on its 8-bit output (`Kd::finish`: view, JPEG,
PNG, print pages); the same pixels change in both. While armed, each eye shows a ring; a click inside
one takes it out; **Clear red-eye** takes out the frame's all. Per frame only (at most 16): never
copied by Copy / Paste, Apply to the roll, or the film defaults. edits.toml: `red_eyes = [[l, p, r],
...]` in the `[[box]]`, written only when there are some (older versions pass over it). Script
actions `redeye:FX:FY`, `redeyeoff`, `redeyeclear`.

**Not done (follow-up):** noise and grain reduction (Kodak's PNR is not
decoded), crop/straighten beyond the frame box, an undo stack, vibrance. (The tone curve
and colour grading came on 2026-12-11, §7.9.)

### 7.9 Tone curve and colour grading (2026-12-11)

User request: per-zone colour grading and "a tonal graph like in Lightroom". Neither is in Kodak's
set (ansel.md §14); both are ours, in the same place and the same values as §7.8.

**Where they act.** After saturation, before sharpening, so the per-pixel order is now:
shadows/highlights, contrast, brightness + colour keys, saturation, **tone curves** (master, then
the channel's), **colour grading**, sharpening. Like the other controls they work on code values
linear in density with print-positive sense (Kodak's 12 bits after balance/falloff/tone, before
the ICC chain; or the plain rendering's code values), but on a normalised tone
`t = (v - lo) / (hi - lo)`:
- Kodak colour: `lo`/`hi` are the 12-bit grey levels where the ICC chain's grey output reaches 1 %
  and 99 % (704 and 2200 with the bundled profiles; `render::adjust_domain`). So the curve's x
  axis spans exactly the tones the print shows apart, dark left, light right, and its y axis the
  same. Density is roughly perceptual (the ICC chain's grey is close to linear in L* across the
  middle), so the graph behaves like Lightroom's (which works on a perceptual, gamma-encoded
  scale), not like a curve on linear light, where the shadows would be squeezed into the first few
  percent.
- Plain: `lo`/`hi` = film base .. white (display value 0..1 before the display gamma); positive
  film: density -2.0..0.
- Outside 0..1 a curve continues with slope 1 from its ends (values the print clips anyway); a
  curve never folds back.
- Why not output-referred (after the ICC chain, on sRGB)? The ICC step is Kodak's own and the
  export's 16-bit TIFF has no ICC step; one place before it keeps Kodak and Plain, view and every
  export identical, and keeps the user's Kodak-unit controls and the new ones in one domain.
  Since `t` is a density, the tone curve is a "characteristic curve" edit, the way a printer's
  contrast and paper grade work.

**Tone curve** (`adjust::curve::Curve`; `Adjust::curves[4]`: master, red, green, blue). Control
points on a 0..255 grid (Lightroom's readout scale), at most 16, endpoints fixed in x (their
output moves: lifted blacks / lowered whites). Interpolation: monotone cubic Hermite with
Fritsch-Carlson tangents: through every point, no overshoot (between two points the curve stays
within their outputs), monotonic wherever the points are. The master curve is applied to each
channel (like Lightroom's point curve; a steeper curve also raises saturation, as a harder paper
does), then the channel's own curve. Tabulated at 1025 samples per apply.

**Colour grading** (`adjust::Grade`; controls 9..18 of `CONTROLS`, so the slider plumbing,
Whole roll, copy/paste work as for the others). A tint per zone: hue (0..359 degrees, 0 red,
120 green, 240 blue) and saturation (0..100) become density offsets on R, G, B along the hue's
direction (120 degrees apart, summing to 0, so the neutral density is kept), up to 12 % of the
tone range (`GRADE_AMP`) at 100. Zones by the pixel's neutral tone: shadows fade out around
`c - 0.2`, highlights fade in around `c + 0.2`, midtones take the rest, `c = 0.5 - 0.25 x
balance/100`; Blending (-50..50) sets the fades' half-width 0.036..0.324 (0: 0.18). Global tints
everything. The tint is added after the curves, so grading does not change with a curve edit.

**UI** (Adjustments section, roll.slint; components in components.slint):
- "Tone curve" group after Light: channel `Segmented` RGB / R / G / B (an edited channel gets a
  dot), Reset (this channel), and `CurveEditor`: a square graph with a quarter grid, the diagonal,
  the histogram behind (the neutral for RGB, the channel's own in its colour for R/G/B), the curve
  and its points. Press: grabs the point within 10 grid units, else adds one on the curve at that
  input (the image does not change until it moves); drag moves it (x stays between its
  neighbours); dragging an inner point well off the graph takes it out (readout "Let go to remove
  the point"); double-click removes a point (an endpoint goes back to the diagonal). Readout
  top-left: "In x   Out y" under the pointer, or the dragged point's.
- The histogram is of the tones the curve sees (after the steps before it; the channel curves
  see it after the master curve, not shown), computed by the render thread with each view
  (`Adjust::histogram12` / `histogram_display`, 128 bins, about 200 000 pixels sampled), kept with
  the cached view; it is empty until the selected frame's view arrives.
- "Colour grading" group after Colour: zone `Segmented` Shadows / Mids / Highs / Global (a tinted
  zone gets a dot), Hue (track shows the hues), Saturation (track grey to the zone's hue), Balance,
  Blending. Two sliders per zone rather than wheels: exact with the mouse, compact, and the same
  component as every other control (double-click resets, value readout).
- Live preview as §7.8 (curve drags and slider moves re-render only the shown frame; thumbnails
  and the edits in memory when let go, saved with Save); Before/after, Copy/Paste, This frame / Whole roll, Reset all and
  multi-select paste carry curves and grading because they are part of `Adjust`. A curve change
  in Whole roll mode sets that channel's curve on every frame with its own settings.
- Before/after fix (2026-12-11): a view rendered for the other side of "Show before adjustments"
  (still in flight when it was switched; both have the same adjustment generation) is dropped,
  so it can no longer replace the view asked for (before, the adjusted view could win the race and
  show under the "before adjustments" note).
- The neutral picker sets the colour keys from the values before the curves and grading (a
  channel curve or a tint moves the picked spot away from grey again).
- Script actions: `curvech:N`, `curve:N:x/y,x/y,..`, `cpress:FX:FY`, `cdrag:FX:FY`, `crelease`,
  `cdouble:FX:FY`, `creset`, `zone:N`; grading through `adj:shadow_hue:220` etc.

**Storage** (edits.toml, in the adjust table): `curve_rgb = [[0, 0], [64, 40], [192, 210], [255, 255]]`
(and `curve_red` / `curve_green` / `curve_blue`) only for a curve other than the default; grading
keys `shadow_hue shadow_sat mid_hue mid_sat high_hue high_sat global_hue global_sat
grade_balance grade_blend` only when not 0. A curve whose points all lie
on the diagonal (anchors not moved) is stored (the anchors are the user's) but has no effect.
export.txt's adjustments line lists them the same way.

**Levels** (2026-12-25, user request; `adjust/levels.rs`, `roll_view/levels.rs`). A photo editor's
Levels per channel (RGB, R, G, B; the master only on B&W): input black and white points, a midtone
gamma (0.10..9.99) and output black and white, on the curve's 0..255 tone grid and applied just
before the curves (master levels, then the channel's). A tone at or past a moved input point is
clipped to it; with the points at 0 and 255, tones beyond the ends pass through, so gamma or output
alone never clips the margin the rendering keeps.
- "Levels…" under the tone curve opens the Levels panel in place of the right-hand column, the
  frame left in view: channel, Auto, the frame's histogram (as the levels see it, before them)
  with the three input markers (the grey one where the gamma puts mid-grey) and number boxes, the
  output gradient with two markers and boxes, the Black / Grey / White eyedroppers (the next click
  on the frame, through the neutral picker's path), Reset (the channel), Cancel and Done.
- Changes go to the frames "Apply to" names, live while a marker is dragged. Cancel puts back every
  frame's settings and the unsaved state as they were when the panel opened.
- Auto: input points clipping 0.1 % at each end, per channel on colour (which also takes out a
  cast; the master goes back to neutral), the master on B&W. Eyedroppers: black / white set each
  channel's point to the clicked pixel's tone there; grey sets each channel's gamma so it comes out
  neutral.
- Storage: `levels_rgb = [black, gamma x 100, white, out_black, out_white]` (and `levels_red` ...),
  only when not the default; in edits.toml beside the adjust table (`roll_levels_rgb`, a box's
  `levels_rgb`), as noise reduction, so older versions pass over it; in films.toml inside the film's
  adjust table. Copy / paste and film defaults carry it as every other setting; export.txt lists
  `levels_rgb 12/1.20/240/0/255`.
- Script actions: `levels:open|done|cancel|auto|reset`, `levels:ch:N`, `levels:set:K:TEXT` (K 0
  black, 1 gamma, 2 white, 3-4 output), `levels:press:ROW:F`, `levels:drag:F`, `levels:release`,
  `levels:pick:K` then `pick:FX:FY`.

### 7.10 Slide colour (2026-12-21)

Slide rolls have the Colour section's Kodak / Plain choice too. Kodak = `render::slide` (ansel.md §16), through the
same `export::Kd` as colour negative (`Engine::Slide`); Plain = the linear view as before.
- Saved with the roll (`slide_kodak`, §4.6), unlike on colour negative, because rolls saved before this keep
  Plain. A slide roll without saved edits starts with Kodak (`film_defaults::new_edits`, also "Export each roll").
- **Automatic brightness** (`slide_auto_brightness`, off by default): Kodak's balance of each frame, made from the
  frame at full size and kept per frame box. No roll balance: frames not marked Use get Kodak's colour as well.
- Adjustments and the neutral picker work on the 12-bit values after the brightness table and balance
  (`Slide::adjust_domain`). Noise reduction stays off on slides.
- The export dialog opens with the roll's own choice; the user's choice for other rolls comes back after it. The
  16-bit TIFF is plain, as for colour negative. export.txt says which colour and whether automatic brightness was on.
- The section says that the colour has not been checked on real slides. None was available: tests and screenshots
  used a colour negative roll marked as slide film.
- Script actions `kodak:0|1`, `slideauto:0|1`.

### 7.11 Automatic tone (2026-12-23)

Colour negative rolls in Kodak's colour have an **Automatic tone** switch in the Colour section, off by default:
Kodak's tone stage (`render::tone`: CNA, DRA, then CITRAS or AST per frame; ansel.md), which Kodak's software ran
only for its Premium output. It lifts shadows and evens out contrast; bright skies can lose some detail.
- Saved with the roll (`kodak_auto_tone`, §4.6); carried by `Bal::Roll { tone }`, so switching it keeps the roll
  balance and only makes the frames again. Export and "Export each roll" follow the roll's setting; export.txt
  says when it was on.
- CITRAS is spatial (8-pixel blocks, blur sigma 8.25 blocks at full size). On a reduced frame (view, thumbnails)
  its sigma is divided by the reduction (`tone::apply_scaled`; Kodak's edge threshold follows sigma), so the
  screen looks like the full-size file. Full size is unchanged (the CLI's `--kodak-tone` output is the same).
- Not compared with Kodak's own Premium output: no Premium reference exists. Before/after on the
  2026-12-10_2245 roll: brighter shadows on every frame, 6 to 14 levels brighter on average on high-contrast ones.
- Script action `kodaktone:0|1`.

### 7.4 Rules

- Screens (`app.slint`, `roll.slint`) use only `components.slint` and layouts; every colour, size and spacing
  value comes from `Theme`. A new need gets a new component or token, not an ad-hoc rectangle.
- Greys stay neutral; colour appears only as the accent (selection, primary, focus, progress) and the muted
  semantic tones. Images sit on `canvas`, never on a coloured or light surface.
- One primary button per area; danger is only for actions that turn the lamp off or stop the film, and for
  confirming the stop-failed check.
- **Wording**: plain words for ordinary users. No register addresses, hex, USB IDs, protocol or file-format
  terms (FX2, EEPROM, LED currents, 0x83, F135, edits.toml, lines) anywhere in the window; those go to the log
  (stderr). "Scanner program" not "firmware" in settings; "lamp" not "LEDs".
- **One source of truth for the scanner state**: the top-bar chip (`State::label`, `state.rs`). Nothing else
  restates it (the old "Firmware: ..." line is gone). Labels: No scanner detected, Driver needed, Not
  started, Starting scanner..., Not connected, Connecting..., Ready, Calibrating..., Scanning, Turning lamp
  off..., Stopping..., Problem: restart scanner. Tones: neutral (off / not connected), busy (accent: anything
  in progress), ready (green), needs attention (amber: driver, not started), problem (red fill).
  `state_words_are_plain` (state.rs test) checks the labels and readings for technical terms.
- Activity and results go to the status line; the stop-failed text is the only modal that stays until
  dismissed.
- Screenshots for review: `repak-lab --roll <roll.fx35> [--roll-select N] [--size WxH] --shot <png> <s>`,
  `--show settings|help|about|stop-failed|export|setup`; check 1100 x 860 (default) and 900 x 560 (minimum).
  Screenshot runs never write recent.toml or the window place; to keep the user's settings out of it entirely,
  point the config dir elsewhere (Windows: `APPDATA=<scratch>`; an empty one shows the first-run setup).
