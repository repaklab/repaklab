# Native GUI v1 and the session API behind it

Status: design (2026-12-06), nothing implemented. Toolkit: **Slint** (Rust), native desktop on Windows 11, Linux and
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
pakon-fx35 (lib)
  session/*        protocol, unchanged in behaviour (allow-lists, replays)          [no new packets]
  usb              nusb transports + enumerate/open/load, moved from the CLI         feature "usb" (default)
  roll             offline: scan dir, strip reader, framing, frame images, edits, export   (no USB)
  job              synchronous jobs over a Link: connect, load_firmware, scan_to_dir, calibrate,
                   lamp_off, poll; report through Event; cancel through StopToken     feature "usb"
  worker           one thread that owns the Link and runs jobs + idle polling        feature "usb"
  sim              simulated scanner replaying a strip.raw (GUI/worker dev, tests)    feature "sim" (off)
pakon-fx35-cli     thin client: calls job::* on the main thread, prints Events
pakon-fx35-gui     Slint app: talks to worker::Worker only, roll::* on its render pool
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
- `scan_to_dir` = today's CLI `scan` body: create files first (`create_new`), `scan::run`, strip.raw through a
  1 MiB `BufWriter` on the USB thread (as now), scan.txt, tables, negmatrix.txt, strip.png, then (optional) the
  framing. The only new thing in the sink is the `Lines` hand-off (2.6).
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
    pub fn open(dir: &Path, o: &OpenOpts) -> Result<Roll, RollError>;   // scan.txt, tables, negmatrix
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
frames output files must stay byte-identical (2.9).

### 2.9 What must not change

- Every allow-list, the compile-time forbidden-byte checks, `FORBIDDEN_CMDS`, `BOOTLOADER_ADDRS`, the lamp-write gate.
- Replay and fake-device tests: `led_cal_replays_the_original`, `led_cal_base16_replays_run5`,
  `scan_replays_run5_scan1`, `scan_fake_device_film_and_marker_loss`, `scan_fake_device_modes`, all unit tests.
- Packet sequences and their order, the stop path, timeouts and bounds.
- File formats: strip.raw (u16 LE as received), scan.txt (incl. the `resolution`/`film` lines), tables,
  negmatrix.txt, frames.txt; `create_new` for scan outputs.
- CLI behaviour: every `--dry-run` output identical before and after the moves (diff), `frames` outputs byte-identical
  on a stored scan directory.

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
crates/pakon-fx35-gui/            license MIT OR Apache-2.0, rust-version 1.95 (Slint 1.19's MSRV)
  Cargo.toml                       pakon-fx35 (features usb, sim optional), slint, slint-build
  build.rs                         slint_build::compile("ui/app.slint")
  ui/app.slint                     AppWindow, DevicePanel, ScanPanel, StatusPanel, StripView,
                                   FrameList, FrameView, ExportDialog, SettingsDialog, AboutDialog,
                                   DriverHelp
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

1. **Device bar** (always on top): state chip, model, firmware, Load firmware, Connect/Disconnect, Lamp off, Settings.
2. **Scan** screen: mode (Base 16 / Base 8; Base 4 shown disabled with "not captured yet"), film (neg, pos, B&W,
   B&W C41; positive notes "linear preview, Kodak positive path not decoded"), roll name, Scan, Stop. Progress list
   of `Phase`s (guide, lamp ready, dark offsets, fixed pattern, currents, duty rounds, bright, waiting for film,
   scanning) with pass counts. Live strip view. Status panel: light board / setpoint / mainboard in °C with the
   warning/fault bands from `init` limits, LEDs on/off (0x83 bit 4), guide sensors, lines, film state, markers ok,
   elapsed, transfers/timeouts, last `Condition`s.
3. **Roll** screen (opens after a scan, or File > Open roll for any scan directory, no device needed): strip
   overview with boxes (drag to move, handles to resize, Add box at a click, Delete), frame list with thumbnails and
   include checkboxes, frame view with plain / Kodak-style toggle, rotate left/right, mirror, "apply to all".
   Calibration summary of the roll (from scan.txt).
4. **Export** dialog: formats (TIFF 16-bit, JPEG quality, PNG), which rendering for 8-bit files, frames (all
   included / selected), target folder (default `<roll>/export`).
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

`settings.txt` (`key = value`, one per line) in the per-user config dir: `%APPDATA%\pakon-fx35\` (Windows),
`$XDG_CONFIG_HOME/pakon-fx35/` (Linux), `~/Library/Application Support/pakon-fx35/` (macOS). Keys: `firmware`,
`kodak_install`, `output_root`, `mode`, `film`, `export_tiff`, `export_jpeg`, `jpeg_quality`, `export_png`,
`export_rendering` (`kodak` | `plain`). Nothing Kodak is copied; paths only.

### 4.6 Roll folder

```
<output_root>/<roll name>/          default name YYYY-MM-DD_HHMM, never reused (create_new semantics)
  strip.raw scan.txt dark_*.u16 bright_*.u32 negmatrix.txt strip.png    as `pakon-fx35 scan` (unchanged)
  frames/frames.txt (+ the CLI's frame files if made by the CLI)        auto framing, never edited by the GUI
  edits.txt                                                              user boxes + orientation (below)
  export/  frame_NN.tif frame_NN.jpg|png export.txt                      export-2/, -3/ if export/ exists
  cache/                                                                 thumbnails, frame stats; deletable
```

`edits.txt` (written as `.part` then renamed):

```
pakon-fx35 edits 1
roll_orient 0 0                       quarter turns (0-3), mirror (0/1)
box 01 auto 1 3021 0 1999 include 1 orient default
box 02 user 3315 6314 0 1999 include 1 orient 2 0
```

If `edits.txt` is absent, boxes come from the auto framing. "Reset to auto" rewrites it from frames.txt.

### 4.7 Export pipeline

Per included box, on the render pool, in frame order: `Roll::frame` (x14) → plain path (`colour::Render::x`, 16-bit)
and, if chosen, the Kodak path (needs the roll balance over all included boxes) → orientation → writers:
TIFF 16-bit RGB = plain display values (as `frames`; Kodak-style output exists only in 8 bits, its ICC step ends
there); JPEG/PNG 8-bit = Kodak-style (colour negative with an install path) else plain with gamma 1/1.6. Each file
is written as `.part` and renamed; `export.txt` lists the settings, the rendering per file and the boxes.
Dependencies: `png` (compressed PNG) and `jpeg-encoder` (pure Rust), in the library under feature `export`.
Progress and Cancel in the dialog (cancel between frames).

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

### 5.2 Linux

udev rule shipped as `packaging/linux/70-pakon-fx35.rules`, installed by the user (`sudo cp`, `udevadm control
--reload`, replug):

```
SUBSYSTEM=="usb", ATTR{idVendor}=="0f05", ATTR{idProduct}=="f235", MODE="0660", TAG+="uaccess"
SUBSYSTEM=="usb", ATTR{idVendor}=="0f05", ATTR{idProduct}=="f135", MODE="0660", TAG+="uaccess"
```

`UsbError::Permission` shows this text. Package: AppImage or tarball; needs an OpenGL driver or the software
renderer.

### 5.3 macOS

No driver needed (IOKit). Unsigned `.app` in v1 (Gatekeeper: right-click > Open); signing and notarisation later.
Not tested on hardware yet: first macOS run is a hardware milestone.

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
`cargo test` and `cargo clippy --all-targets` clean and §2.9 intact.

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
| 12 | Packaging: Windows zip, Linux udev + AppImage, macOS .app, THIRD-PARTY.md | worker | builds on CI per OS |
| 13 | **HW** on Linux and macOS (if the user has the machines) | main + user | connect, load, one scan |

Open points carried into the milestones: whether TLB's idle poll at 200 ms with our every-tick lamp reads is fine
over long idle periods (milestone 10); Kodak render time per frame on typical machines (measure in 8, adjust the
debounce and priorities); the Windows PnP query's exact API (milestone 6, read-only).
