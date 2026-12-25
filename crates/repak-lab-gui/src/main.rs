//! repak-lab-gui: the desktop app, binary `repak-lab` (docs/design/gui.md).
//!
//! The GUI talks to the scanner only through the library's [`Worker`] (commands in, events out);
//! it never builds a packet. The UI thread never blocks on the worker: a timer drains the event
//! queue, at most [`EVENTS_PER_TICK`] events per tick.

// Release builds on Windows are a plain window app: no console window next to the GUI. Debug
// builds keep the console for the log lines.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autoexport;
mod boxes;
mod dxlive;
mod export;
mod film_defaults;
mod films;
mod help;
mod live;
#[cfg(target_os = "macos")]
mod macos_quit;
mod recent;
mod roll_view;
mod settings;
mod state;
#[cfg(windows)]
mod win_exit;

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use repak_lab::job;
use repak_lab::session::mode::{FilmType, Mode, Resolution};
use repak_lab::session::scan;
use repak_lab::worker::{Command, Event, EventRx, JobKind, Worker, WorkerOpts};
use slint::ComponentHandle;

use live::{LiveFeed, LiveMsg};
use settings::{PrintSettings, Settings};
use state::{AppState, CLOSE_WAIT_SECS, Close};

slint::include_modules!();

/// Events handled per timer tick (bounded work per tick).
const EVENTS_PER_TICK: usize = 200;
/// UI tick: also how often a new live picture is picked up (the preview renders ~30 a second).
const TICK: Duration = Duration::from_millis(30);

struct App {
    state: AppState,
    settings: Settings,
    cfg_dir: Option<PathBuf>,
    settings_note: String,
    /// When the user closed the window during a job.
    closing_since: Option<Instant>,
    /// The close wait ran out and was reported: the next close goes through.
    close_forced: bool,
    simulated: bool,
    /// The live picture's feed of the running (or last) scan.
    live: Option<Arc<LiveFeed>>,
    /// The number of DX replies the barcode drawing was last made for.
    dx_drawn: Option<usize>,
    /// Hidden, development: scans go here instead of the settings' folder.
    out_root: Option<PathBuf>,
    /// Automatic export threads report here (activity lines, results).
    export_tx: std::sync::mpsc::Sender<autoexport::Msg>,
    export_rx: std::sync::mpsc::Receiver<autoexport::Msg>,
    /// Automatic exports running.
    exports: usize,
    /// Save the window's place at close (off for hidden screenshot and sized runs).
    remember_window: bool,
    /// The roll on the Roll screen is a cut-strips roll (set where `state.roll_open` changes, so
    /// `refresh` reads no file).
    roll_is_cut: bool,
    /// The batch line's "next:" roll name, for (batch folder, can scan, scan target): looked up
    /// again only when one of them changes (`refresh` runs every tick).
    batch_next: RefCell<Option<BatchNext>>,
    /// The activity log's generation last copied into the window (`AppState::log_gen`).
    log_shown: Cell<u64>,
}

/// (batch folder, can scan, scan target, next roll's name).
type BatchNext = (PathBuf, bool, Option<PathBuf>, String);

/// The DX drawing (display only, never stored): the latest code as a barcode, made again only
/// when the replies changed.
fn draw_dx(win: &AppWindow, a: &mut App) {
    let key = a.state.dx.replies();
    if a.dx_drawn == Some(key) {
        return;
    }
    a.dx_drawn = Some(key);
    let dx = &a.state.dx;
    match dx.latest() {
        Some(c) => {
            win.set_dx_barcode(slint::Image::from_rgb8(dxlive::barcode(&c, 6)));
            let f = dxlive::frame_text(&c).map(|f| format!(" \u{b7} frame {f}")).unwrap_or_default();
            let check = if c.valid { "" } else { " \u{b7} failed the check" };
            win.set_dx_barcode_text(
                format!("Product {} \u{b7} generation {}{f}{check}", c.product, c.generation).into(),
            );
            win.set_has_dx_barcode(true);
        }
        None => win.set_has_dx_barcode(false),
    }
}

/// The scan mode and IR flag the window's settings stand for; `Err` = refused before anything
/// is sent. The IR check box shows ticked at Base 4 (always IR) and unticked for films other
/// than colour negative, so what is asked for is what it shows.
fn mode_from_window(win: &AppWindow) -> Result<(Mode, bool), &'static str> {
    let (res, film) = (win.get_res_index(), win.get_film_index());
    scan_choice(res, film, win.get_bw_c41(), res == 2 || (film == 0 && win.get_ir_clean()))
}

/// Refused with Base 4 and other films than colour negative (Base 4 always scans IR).
const BASE4_FILM: &str = "Base 4 always scans in infrared, which works with colour negative film only. Choose C-41, or Base 8 or Base 16.";
/// Refused: IR asked for with other films than colour negative.
const IR_FILM: &str = "Infrared dust and scratch removal works with colour negative film only.";

/// The scan mode and IR flag for the Scan screen's choices (resolution 0 Base 16, 1 Base 8,
/// 2 Base 4; film 0 colour C-41, 1 slide, 2 B&W), or why it is refused. IR is colour negative only
/// at every resolution (`mode::IR_FILM_REFUSED`), Base 4 always scans with it (session.md
/// §11.9a/b); the library checks the same again before sending anything.
fn scan_choice(res: i32, film: i32, bw_c41: bool, ir: bool) -> Result<(Mode, bool), &'static str> {
    let res = match res {
        0 => Resolution::Base16,
        1 => Resolution::Base8,
        _ => Resolution::Base4,
    };
    let film = match film {
        0 => FilmType::Negative,
        1 => FilmType::Positive,
        _ if bw_c41 => FilmType::BwC41,
        _ => FilmType::Bw,
    };
    let mode = Mode { res, film };
    let ir = res.with_ir(ir);
    if !film.colour_negative() && res == Resolution::Base4 {
        return Err(BASE4_FILM);
    }
    if !film.colour_negative() && ir {
        return Err(IR_FILM);
    }
    mode.supported_ir(ir)?;
    Ok((mode, ir))
}

/// Start scan: a new roll file under "Save scans in", the live feed, the worker command.
fn start_scan(win: &AppWindow, a: &mut App, worker: &SharedWorker) {
    let (mode, ir) = match mode_from_window(win) {
        Ok(m) => m,
        Err(e) => {
            a.state.message = e.into();
            return;
        }
    };
    let root = scan_root(a);
    if root.as_os_str().is_empty() {
        a.state.message = "Choose where scans are saved under Settings first.".into();
        win.set_overlay(1);
        return;
    }
    let stamp = chrono::Local::now().format("%Y-%m-%d_%H%M").to_string();
    // Batch: roll after roll into one batch folder, roll_01.fx35, roll_02.fx35, ...; else one
    // packed roll per scan named by date and time (docs/design/session.md §11.13).
    let dir = if win.get_batch() {
        a.state.next_batch_roll(&root, &stamp)
    } else {
        a.state.new_batch();
        state::new_scan_file(&root, &stamp)
    };
    let Some(dir) = dir else {
        a.state.message = format!("No free file name for {stamp} in {}.", root.display());
        return;
    };
    let opts = scan_opts(win, mode, ir, win.get_cut_strips());
    a.state.log_line(&format!("roll: {}", dir.display()));
    launch_scan(win, a, worker, dir, opts);
}

/// The scan's options from the window's settings: raw DX, hot start, and the given mode, IR
/// lane and cut strips.
fn scan_opts(win: &AppWindow, mode: Mode, ir: bool, cut: bool) -> job::ScanOpts {
    job::ScanOpts {
        mode,
        limits: scan::Limits {
            dx_raw: win.get_dx_raw(),
            ir,
            strips: cut.then(scan::Strips::default),
            keep_warm: win.get_hot_start(),
            ..scan::Limits::for_res(mode.res)
        },
    }
}

/// Scan more: cut strips straight into the last cut-strips roll's file (the worker opens it with
/// `ScanFiles::more_into`), in that roll's mode (`state::AppState::more_into`).
fn start_scan_more(win: &AppWindow, a: &mut App, worker: &SharedWorker) {
    let Some(target) = a.state.more_target().map(std::path::Path::to_path_buf) else {
        a.state.message = "Scan more adds strips to the last cut-strips roll; there is none.".into();
        return;
    };
    let mode = match repak_lab::roll::read_mode(&target) {
        Ok((m, _)) => m,
        Err(e) => {
            a.state.message = format!("The roll's scan settings could not be read: {e}");
            return;
        }
    };
    let ir = repak_lab::roll::strip_dirs(&target)
        .ok()
        .and_then(|d| d.first().map(|s| repak_lab::pack::exists(&s.join(repak_lab::ir::IR_FILE))))
        .unwrap_or(false);
    let opts = scan_opts(win, mode, ir, true);
    a.state.log_line(&format!("scan more: strips for {}", target.display()));
    if launch_scan(win, a, worker, target.clone(), opts) {
        a.state.more_into = Some(target);
    }
}

/// Starts the scan job into `dir` with the live feed; false when the state refuses it.
fn launch_scan(win: &AppWindow, a: &mut App, worker: &SharedWorker, dir: PathBuf, opts: job::ScanOpts) -> bool {
    if let Some(c) = a.state.scan(dir, opts) {
        if let Some(old) = a.live.take() {
            old.close();
        }
        let feed = LiveFeed::new(live::LIVE_QUEUE);
        match live::spawn(feed.clone()) {
            Ok(_) => a.live = Some(feed),
            Err(e) => eprintln!("[live] no preview thread: {e}"),
        }
        win.set_has_live(false);
        a.dx_drawn = None;
        send(worker, c);
        return true;
    }
    false
}

/// Scan more, then the Scan screen: it shows the live picture while the scan runs (the roll opens
/// again after).
fn scan_more_now(win: &AppWindow, a: &mut App, worker: &SharedWorker) {
    start_scan_more(win, a, worker);
    win.set_screen(0);
}

/// Where new rolls go: the hidden `--out-root`, else the settings' folder.
fn scan_root(a: &App) -> PathBuf {
    a.out_root.clone().unwrap_or_else(|| PathBuf::from(a.settings.output_root.trim()))
}

type Shared = Rc<RefCell<App>>;
type SharedWorker = Rc<RefCell<Option<Worker>>>;

fn send(w: &SharedWorker, c: Command) {
    if let Some(w) = w.borrow().as_ref() {
        w.send(c);
    }
}

/// A device-bar button: the state's action, its command to the worker if any, then refresh.
fn on_cmd(app: &Shared, worker: &SharedWorker, weak: slint::Weak<AppWindow>, f: fn(&mut AppState) -> Option<Command>) -> impl Fn() + 'static {
    let (app, worker) = (app.clone(), worker.clone());
    move || {
        let Some(win) = weak.upgrade() else { return };
        let mut a = app.borrow_mut();
        if let Some(c) = f(&mut a.state) {
            send(&worker, c);
        }
        refresh(&win, &a);
    }
}

/// A button that only changes the state, then refresh.
fn on_state(app: &Shared, weak: slint::Weak<AppWindow>, f: fn(&mut AppState)) -> impl Fn() + 'static {
    let app = app.clone();
    move || {
        let Some(win) = weak.upgrade() else { return };
        let mut a = app.borrow_mut();
        f(&mut a.state);
        refresh(&win, &a);
    }
}

/// Stop or Done: the state's answer `f`, and if the running job should be told, `tell` on the
/// worker.
fn press(a: &mut App, worker: &SharedWorker, f: fn(&mut AppState) -> bool, tell: fn(&Worker)) {
    if f(&mut a.state)
        && let Some(w) = worker.borrow().as_ref()
    {
        tell(w);
    }
}

/// A Stop or Done button: [`press`], then refresh.
fn on_press(app: &Shared, worker: &SharedWorker, weak: slint::Weak<AppWindow>, f: fn(&mut AppState) -> bool, tell: fn(&Worker)) -> impl Fn() + 'static {
    let (app, worker) = (app.clone(), worker.clone());
    move || {
        let Some(win) = weak.upgrade() else { return };
        let mut a = app.borrow_mut();
        press(&mut a, &worker, f, tell);
        refresh(&win, &a);
    }
}

/// Copy the state into the window's properties.
fn refresh(win: &AppWindow, app: &App) {
    let st = &app.state;
    let s = st.state();
    win.set_state_label(s.label().into());
    win.set_state_kind(s.kind());
    // Only what is known: the chip already says when there is no scanner.
    let model = match (st.model, app.simulated) {
        (Some(m), true) => format!("{} (simulated)", state::model_name(m)),
        (Some(m), false) => state::model_name(m).to_string(),
        (None, true) => "Simulated scanner".into(),
        (None, false) => String::new(),
    };
    win.set_model_text(model.into());
    win.set_connected(st.connected);
    win.set_can_load(st.can_load_firmware());
    win.set_can_connect(st.can_connect());
    win.set_can_disconnect(st.can_disconnect());
    win.set_can_lamp_off(st.can_lamp_off());
    win.set_can_stop(st.can_stop());
    win.set_can_done(st.can_done());
    win.set_can_eject(st.can_eject());
    let mode_err = mode_from_window(win).err();
    let mode_ok = mode_err.is_none();
    // The library scans the F-135 Plus only (it would refuse the F-135 before sending anything).
    let plus_ok = st.model != Some(repak_lab::session::Model::F135);
    win.set_can_scan(st.can_scan() && mode_ok && plus_ok);
    {
        let rs = win.global::<RollState>();
        let cut = app.roll_is_cut;
        rs.set_is_cut_roll(cut);
        rs.set_can_scan_more(cut && st.can_scan() && plus_ok);
    }
    win.set_scan_phase(st.scan_phase.map_or(-1, |p| p.index()));
    win.set_progress_text(st.progress_text().into());
    let dx = st.dx.view();
    win.set_dx_active(st.dx.active);
    win.set_dx_title(dx.title.into());
    win.set_dx_detail(dx.detail.into());
    win.set_dx_code(dx.code.into());
    win.set_dx_tone(dx.tone);
    win.set_dx_soft(dx.soft.into());
    let note = if st.can_scan() && !plus_ok {
        "Scanning needs the F-135 Plus; this scanner is an F-135.".to_string()
    } else if let (true, Some(e)) = (st.can_scan(), mode_err) {
        // Why Scan is not available with these settings.
        e.to_string()
    } else if st.can_scan() {
        format!("Each scan is saved as a new roll file (.fx35) in {}.", scan_root(app).display())
    } else {
        String::new()
    };
    win.set_scan_note(note.into());
    win.set_activity(st.activity.clone().into());
    // The whole log only when a line was added (refresh runs on every tick with events).
    if app.log_shown.get() != st.log_gen {
        win.set_activity_log(st.log_text().into());
        app.log_shown.set(st.log_gen);
    }
    win.set_warm_text(st.warm_text().into());
    win.set_batch_text(match &st.batch_dir {
        Some(b) => {
            let mut cache = app.batch_next.borrow_mut();
            let fresh = cache.as_ref().is_some_and(|(d, s, t, _)| d == b && *s == st.can_scan() && *t == st.scan_dir);
            if !fresh {
                let next = job::next_roll_dir(b).ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_default();
                *cache = Some((b.clone(), st.can_scan(), st.scan_dir.clone(), next));
            }
            let next = cache.as_ref().map_or("", |c| c.3.as_str());
            format!("Batch folder: {} \u{b7} next: {next}", b.display()).into()
        }
        None => "".into(),
    });
    win.set_exports_running(app.exports as i32);
    win.set_message(st.message.clone().into());
    win.set_status_text(st.status_text().into());
    win.set_fw_progress(match st.fw_progress {
        Some((d, t)) if t > 0 => d as f32 / t as f32,
        _ => -1.0,
    });
    win.set_modal_text(st.modal.clone().unwrap_or_default().into());
    win.set_notice_text(st.notice.clone().unwrap_or_default().into());
    win.set_settings_note(app.settings_note.clone().into());
}

fn refresh_settings_checks(win: &AppWindow, s: &Settings) {
    win.set_firmware_check(s.firmware_check().into());
}

/// The Scan screen's choices and the Settings dialog's switches into the window.
fn scan_keys_to_window(win: &AppWindow, s: &Settings) {
    win.set_film_index(s.film);
    win.set_bw_c41(s.bw_c41);
    win.set_res_index(s.res);
    win.set_dx_raw(s.dx_raw);
    win.set_ir_clean(s.ir_clean);
    win.set_cut_strips(s.cut_strips);
    win.set_hot_start(s.hot_start);
    win.set_batch(s.batch);
    win.set_auto_export(s.auto_export);
    win.set_debug_log(s.debug_log);
}

/// The Scan screen's choices and the Settings dialog's switches from the window.
fn scan_keys_from_window(win: &AppWindow, s: &mut Settings) {
    s.film = win.get_film_index();
    s.bw_c41 = win.get_bw_c41();
    s.res = win.get_res_index().min(2);
    s.dx_raw = win.get_dx_raw();
    s.ir_clean = win.get_ir_clean();
    s.cut_strips = win.get_cut_strips();
    s.hot_start = win.get_hot_start();
    s.batch = win.get_batch();
    s.auto_export = win.get_auto_export();
    s.debug_log = win.get_debug_log();
}

/// The print panel's choices into the window.
fn print_to_window(g: &RollState<'_>, p: &PrintSettings) {
    g.set_print_paper(p.paper.clone().into());
    g.set_print_layout(p.layout);
    g.set_print_fit(p.fit);
    g.set_print_border(p.border_mm as f32);
    g.set_print_bleed(p.bleed_mm as f32);
    g.set_print_cell(p.cell);
    g.set_print_cols(p.cols as f32);
    g.set_print_copies(p.copies as f32);
    g.set_print_caption(p.caption.clone().into());
}

/// The print panel's choices from the window, within the settings' ranges.
fn print_from_window(g: &RollState<'_>) -> PrintSettings {
    use settings::within;
    PrintSettings {
        paper: g.get_print_paper().to_string(),
        layout: g.get_print_layout().clamp(0, 2),
        fit: g.get_print_fit().clamp(0, 1),
        border_mm: within(g.get_print_border(), &(0..=settings::PRINT_BORDER_MM)),
        bleed_mm: within(g.get_print_bleed(), &(0..=settings::PRINT_BLEED_MM)),
        cell: g.get_print_cell().clamp(0, 3),
        cols: within(g.get_print_cols(), &settings::PRINT_COLS),
        copies: within(g.get_print_copies(), &settings::PRINT_COPIES),
        caption: g.get_print_caption().to_string(),
    }
}

/// Saves the settings file, reporting a failure on the console.
fn save_settings(a: &App, what: &str) {
    if let Some(d) = a.cfg_dir.as_deref()
        && let Err(e) = a.settings.save(d)
    {
        eprintln!("[settings] {what}: {e}");
    }
}

/// Remembers the window's place and size and the contact sheet's thumbnail size in the
/// settings file (at close), so the next start opens the same way. A maximized window keeps its
/// last normal size and place.
fn remember_window(win: &AppWindow, a: &mut App) {
    let g = win.global::<RollState>();
    a.settings.sheet_cell = g.get_sheet_cell().round().clamp(100.0, 480.0) as u32;
    a.settings.export_name = g.get_export_pattern().trim().to_string();
    a.settings.export_open = g.get_export_open();
    a.settings.print = print_from_window(&g);
    let w = win.window();
    a.settings.window_max = w.is_maximized();
    if !w.is_maximized() && !w.is_minimized() {
        let (p, s) = (w.position(), w.size());
        a.settings.window = Some((p.x, p.y, s.width, s.height));
    }
    save_settings(a, "window place not saved");
}

/// The first-run setup's answer: the folder shown becomes "Save scans in" and settings.toml is
/// written. Continue (`force` false) keeps the dialog open, with the reason, when the folder
/// cannot be created or the file cannot be saved; closing the dialog (`force`) takes the path
/// shown anyway. Returns whether the dialog closes.
fn setup_done(win: &AppWindow, a: &mut App, force: bool) -> bool {
    let shown = win.get_setup_root().to_string();
    let root = match settings::make_output_root(&shown) {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(e) if !force => {
            win.set_setup_note(e.into());
            return false;
        }
        // Closed with an empty field: the default folder stays.
        Err(_) if shown.trim().is_empty() => a.settings.output_root.clone(),
        Err(_) => shown.trim().to_string(),
    };
    a.settings.output_root = root.clone();
    win.set_output_root(root.into());
    let saved = match a.cfg_dir.as_deref() {
        Some(d) => a.settings.save(d).map_err(|e| format!("Settings not saved: {e}")),
        None => Err("Settings not saved: no config folder found for this user.".to_string()),
    };
    if let Err(e) = saved {
        eprintln!("[settings] {e}");
        if !force {
            win.set_setup_note(e.into());
            return false;
        }
    }
    win.set_setup_note("".into());
    win.set_overlay(0);
    true
}

/// The system folder picker (asynchronously, so the event pumps keep running), starting in the
/// nearest existing folder of `start`; `picked` gets the chosen folder.
fn pick_folder(title: &'static str, start: &str, picked: impl FnOnce(String) + 'static) {
    let start = PathBuf::from(start.trim());
    let start = start.ancestors().find(|a| !a.as_os_str().is_empty() && a.is_dir()).map(PathBuf::from);
    let pick = async move {
        let mut d = rfd::AsyncFileDialog::new().set_title(title);
        if let Some(s) = start {
            d = d.set_directory(s);
        }
        if let Some(f) = d.pick_folder().await {
            picked(f.path().to_string_lossy().into_owned());
        }
    };
    if let Err(e) = slint::spawn_local(pick) {
        eprintln!("[settings] folder picker: {e}");
    }
}

struct Args {
    simulate: Option<PathBuf>,
    eeprom_dir: PathBuf,
    show: i32,
    /// Hidden: open this packed roll on the Roll screen at start (screenshots, development).
    roll: Option<PathBuf>,
    roll_select: Option<usize>,
    roll_full: bool,
    roll_do: Option<String>,
    /// Screenshots: (PNG path, seconds after start); the program quits after the last one.
    shots: Vec<(PathBuf, f64)>,
    size: Option<(f32, f32)>,
    /// Hidden, development: scans go into this folder instead of the settings' one.
    out_root: Option<PathBuf>,
    /// Hidden, with --simulate: press Start scan once the simulated scanner is ready.
    sim_scan: bool,
    /// Hidden, with --simulate: real-looking timing (lamp settles, film fed after a pause).
    sim_pace: bool,
    /// Hidden, with --sim-pace: film lines a second.
    sim_rate: Option<f64>,
    /// Hidden, with --simulate: press Stop this many seconds after the start.
    stop_after: Option<f64>,
    /// Hidden, with --simulate: close the window (the close button's path) after these seconds.
    close_after: Option<f64>,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        simulate: None,
        eeprom_dir: PathBuf::from("work/eeprom-backup"),
        show: 0,
        roll: None,
        roll_select: None,
        roll_full: false,
        roll_do: None,
        shots: Vec::new(),
        size: None,
        out_root: None,
        sim_scan: false,
        sim_pace: false,
        sim_rate: None,
        stop_after: None,
        close_after: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--roll" => a.roll = Some(it.next().ok_or("--roll needs a packed roll (.fx35)")?.into()),
            "--roll-select" => {
                a.roll_select = Some(it.next().and_then(|s| s.parse().ok()).ok_or("--roll-select needs a 0-based frame number")?)
            }
            "--roll-full" => a.roll_full = true,
            // Hidden, for screenshots: the window's size in logical pixels, e.g. 900x560.
            "--size" => {
                let v = it.next().unwrap_or_default();
                a.size = Some(
                    v.split_once('x')
                        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
                        .ok_or("--size needs WIDTHxHEIGHT")?,
                );
            }
            "--roll-do" => a.roll_do = Some(it.next().ok_or("--roll-do needs an action list")?),
            "--shot" => {
                let p: PathBuf = it.next().ok_or("--shot needs a PNG path and seconds")?.into();
                let s = it.next().and_then(|s| s.parse().ok()).ok_or("--shot needs a PNG path and seconds")?;
                a.shots.push((p, s));
            }
            // Hidden: several screenshots, PREFIX_<seconds>.png at each of the given times.
            "--shots" => {
                let prefix = it.next().ok_or("--shots needs a path prefix and seconds,seconds,...")?;
                let times = it.next().ok_or("--shots needs a path prefix and seconds,seconds,...")?;
                for t in times.split(',') {
                    let s: f64 = t.trim().parse().map_err(|_| format!("--shots: {t:?} is not a number of seconds"))?;
                    a.shots.push((format!("{prefix}_{}.png", t.trim()).into(), s));
                }
            }
            "--out-root" => a.out_root = Some(it.next().ok_or("--out-root needs a directory")?.into()),
            "--sim-scan" => a.sim_scan = true,
            "--sim-pace" => a.sim_pace = true,
            // Hidden, with --sim-pace: film lines a second (default 2000; a real Base-16 scan is ~400).
            "--sim-rate" => {
                a.sim_rate = Some(it.next().and_then(|s| s.parse().ok()).ok_or("--sim-rate needs lines a second")?)
            }
            "--stop-after" => {
                a.stop_after = Some(it.next().and_then(|s| s.parse().ok()).ok_or("--stop-after needs seconds")?)
            }
            "--close-after" => {
                a.close_after = Some(it.next().and_then(|s| s.parse().ok()).ok_or("--close-after needs seconds")?)
            }
            "--simulate" => a.simulate = Some(it.next().ok_or("--simulate needs a packed roll (.fx35)")?.into()),
            "--sim-eeprom" => a.eeprom_dir = it.next().ok_or("--sim-eeprom needs a directory")?.into(),
            // Hidden, for screenshots: open a dialog at start.
            "--show" => {
                a.show = match it.next().as_deref() {
                    Some("settings") => 1,
                    Some("help") => 2,
                    Some("about") => 3,
                    // The stop-failed message with a sample text (its layout only).
                    Some("stop-failed") => 4,
                    // The export dialog (overlay 4).
                    Some("export") => 5,
                    // The first-run setup dialog (overlay 6).
                    Some("setup") => 6,
                    _ => return Err("--show settings|help|about|stop-failed|export|setup".into()),
                }
            }
            "-h" | "--help" => return Err("usage: repak-lab".into()),
            other => return Err(format!("unknown argument {other:?}; usage: repak-lab")),
        }
    }
    // Never press buttons by script on a real scanner.
    if (a.sim_scan || a.sim_pace || a.sim_rate.is_some() || a.stop_after.is_some() || a.close_after.is_some()) && a.simulate.is_none() {
        return Err("--sim-scan, --sim-pace, --sim-rate, --stop-after and --close-after need --simulate".into());
    }
    Ok(a)
}

#[cfg(feature = "sim")]
fn sim_command(dir: &std::path::Path, eeprom: &std::path::Path, pace: bool, rate: Option<f64>) -> Result<Command, String> {
    use repak_lab::session::sim::{Sim, SimPace, SimSource};
    let sim = Sim::open(&SimSource {
        scan_dir: dir.to_path_buf(),
        eeprom_dir: eeprom.to_path_buf(),
        first_line: 0,
        lines: None,
    })
    .map_err(|e| e.to_string())?;
    if pace {
        // The sessions' own settle delays at their length, about 3 s of open gate before the
        // film, then about 2000 lines a second.
        sim.set_pace(SimPace { delay_scale: 1.0, lead_in: Some(6000), lines_per_sec: Some(rate.unwrap_or(2000.0)), strips: None });
    }
    // The stored scan's DX replies at their lines, for the live DX display (read only).
    let n = sim.replay_dx().map_err(|e| e.to_string())?;
    eprintln!("[sim] DX replay: {n} stored 0x90 replies");
    Ok(Command::ConnectSim(sim))
}

#[cfg(not(feature = "sim"))]
fn sim_command(_: &std::path::Path, _: &std::path::Path, _: bool, _: Option<f64>) -> Result<Command, String> {
    Err("this build has no simulator (build with --features sim)".into())
}

/// Hidden: a PNG of the window (screenshots without a screen grab).
fn write_shot(w: &AppWindow, path: &std::path::Path) {
    match w.window().take_snapshot() {
        Ok(buf) => {
            let rgb: Vec<u8> = buf.as_slice().iter().flat_map(|p| [p.r, p.g, p.b]).collect();
            let f = std::fs::File::create(path).map(std::io::BufWriter::new);
            match f.map(|f| repak_lab::roll::export::png8(f, buf.width() as usize, buf.height() as usize, &rgb, None)) {
                Ok(Ok(())) => eprintln!("[shot] wrote {}", path.display()),
                other => eprintln!("[shot] cannot write {}: {other:?}", path.display()),
            }
        }
        Err(e) => eprintln!("[shot] snapshot failed: {e}"),
    }
}

/// Hidden, screenshot runs: the window opens off the screen without taking the focus (or a
/// taskbar button on Windows), so it never comes up over the user's work.
fn background_window() {
    use slint::winit_030::winit::dpi::PhysicalPosition;
    let r = slint::BackendSelector::new()
        .with_winit_window_attributes_hook(|a| {
            let a = a.with_active(false).with_position(PhysicalPosition::new(-20000, -20000));
            #[cfg(windows)]
            let a = {
                use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;
                a.with_skip_taskbar(true)
            };
            a
        })
        .select();
    if let Err(e) = r {
        eprintln!("[shot] the window will show: {e}");
    }
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    let sim_cmd = match &args.simulate {
        Some(dir) => match sim_command(dir, &args.eeprom_dir, args.sim_pace, args.sim_rate) {
            Ok(c) => Some(c),
            Err(e) => {
                eprintln!("--simulate: {e}");
                std::process::exit(2);
            }
        },
        None => None,
    };
    let simulated = sim_cmd.is_some();

    let cfg_dir = settings::config_dir();
    let first_run = cfg_dir.as_deref().is_some_and(Settings::first_run);
    let loaded = cfg_dir.as_deref().map(Settings::load).unwrap_or_default();
    if !args.shots.is_empty() {
        background_window();
    }
    let win = match AppWindow::new() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("cannot create the window: {e}");
            std::process::exit(1);
        }
    };
    win.set_firmware_file(loaded.firmware.clone().into());
    win.set_output_root(loaded.output_root.clone().into());
    win.set_setup_root(loaded.output_root.clone().into());
    scan_keys_to_window(&win, &loaded);
    {
        let g = win.global::<RollState>();
        g.set_sheet_cell(loaded.sheet_cell as f32);
        g.set_export_pattern(loaded.export_name.clone().into());
        g.set_export_open(loaded.export_open);
        print_to_window(&g, &loaded.print);
    }
    // The start view's recent rolls; a click opens the row shown (after the unsaved-edits
    // prompt). The Roll screen updates the list when it opens a roll.
    let recent_shown = Rc::new(RefCell::new(cfg_dir.as_deref().map(recent::load).unwrap_or_default()));
    if cfg_dir.is_some() {
        win.set_recent(recent::to_model(&recent_shown.borrow()));
    }
    {
        let (weak, shown) = (win.as_weak(), recent_shown.clone());
        win.on_open_recent(move |i| {
            let Some(win) = weak.upgrade() else { return };
            let path = usize::try_from(i).ok().and_then(|i| shown.borrow().get(i).map(|r| r.path.clone()));
            if let Some(p) = path {
                win.global::<RollState>().invoke_open(p.into());
            }
        });
    }
    win.set_driver_help(help::driver_help().into());
    win.set_licence_text(help::LICENCE.into());
    win.on_open_credit(|| {
        if let Err(e) = export::open_link("https://silvestron.com/") {
            eprintln!("cannot open the browser: {e}");
        }
    });
    refresh_settings_checks(&win, &loaded);
    win.set_overlay(match args.show {
        // The first start asks where scans go before anything else.
        0 if first_run => 6,
        4 => 0,
        5 => 4,
        n => n,
    });
    if let Some((w, h)) = args.size {
        win.window().set_size(slint::LogicalSize::new(w, h));
    } else if let Some((x, y, w, h)) = loaded.window {
        // Where the window was when it last closed (screenshot runs: only its size, off the screen).
        let shot = !args.shots.is_empty();
        if !shot {
            win.window().set_position(slint::PhysicalPosition::new(x, y));
        }
        win.window().set_size(slint::PhysicalSize::new(w, h));
        if loaded.window_max && !shot {
            win.window().set_maximized(true);
        }
    }
    // The Roll screen works offline on any packed roll; no device is involved. Screenshot runs
    // leave the recent-rolls list (recent.toml) alone.
    let recent_dir = cfg_dir.clone().filter(|_| args.shots.is_empty());
    let (roll_ui, _roll_timer) = roll_view::install(&win, recent_dir, cfg_dir.clone(), recent_shown.clone());
    if let Some(dir) = &args.roll {
        win.set_screen(1);
        let mut r = roll_ui.borrow_mut();
        r.select_at_open(args.roll_select, args.roll_full);
        if let Some(s) = &args.roll_do {
            r.set_script(s);
        }
        r.open(&dir.to_string_lossy());
    }
    // Hidden: write a PNG of the window after N seconds, then quit (screenshots without a screen
    // grab).
    let _shot_timer = (!args.shots.is_empty()).then(|| {
        let mut shots = args.shots.clone();
        shots.sort_by(|a, b| a.1.total_cmp(&b.1));
        let mut shots: std::collections::VecDeque<_> = shots.into();
        let (weak, t0) = (win.as_weak(), Instant::now());
        let t = slint::Timer::default();
        t.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || {
            let Some(w) = weak.upgrade() else { return };
            while shots.front().is_some_and(|s| t0.elapsed().as_secs_f64() >= s.1) {
                let (path, _) = shots.pop_front().expect("checked");
                write_shot(&w, &path);
            }
            if shots.is_empty() {
                // A running job still gets its stop path: Worker::shutdown after the loop.
                let _ = slint::quit_event_loop();
            }
        });
        t
    });

    let (export_tx, export_rx) = std::sync::mpsc::channel();
    let app: Shared = Rc::new(RefCell::new(App {
        state: {
            let mut s = AppState::default();
            // Automatic load and connect for a real scanner; the simulator connects itself.
            // (and not for a screenshot run, which must never touch the scanner).
            s.auto = !simulated && args.shots.is_empty();
            s.firmware_path = loaded.firmware_path();
            if args.show == 4 {
                s.close_timed_out();
            }
            s
        },
        remember_window: args.size.is_none() && args.shots.is_empty(),
        roll_is_cut: false,
        batch_next: RefCell::new(None),
        log_shown: Cell::new(u64::MAX),
        settings: loaded,
        cfg_dir,
        settings_note: String::new(),
        closing_since: None,
        close_forced: false,
        simulated,
        live: None,
        dx_drawn: None,
        out_root: args.out_root.clone(),
        export_tx,
        export_rx,
        exports: 0,
    }));

    // The worker. While simulating, the OS device list is not read at all (no USB enumeration).
    let (worker, rx): (Worker, EventRx) = Worker::spawn(WorkerOpts {
        enumerate_every: if simulated { None } else { Some(Duration::from_secs(1)) },
        ..WorkerOpts::default()
    });
    let worker: SharedWorker = Rc::new(RefCell::new(Some(worker)));
    if let Some(cmd) = sim_cmd {
        #[cfg(feature = "sim")]
        app.borrow_mut().state.begin_connect_sim();
        send(&worker, cmd);
    } else {
        send(&worker, Command::Refresh);
    }
    refresh(&win, &app.borrow());

    // ---- device bar ----
    // The firmware file comes from `state.firmware_path` (set at start and by Settings > Save).
    win.on_load_firmware(on_cmd(&app, &worker, win.as_weak(), AppState::load_firmware));
    win.on_connect(on_cmd(&app, &worker, win.as_weak(), AppState::connect));
    win.on_disconnect(on_cmd(&app, &worker, win.as_weak(), AppState::disconnect));
    win.on_lamp_off(on_cmd(&app, &worker, win.as_weak(), AppState::lamp_off));
    // Eject: until the guide sensors read clear and the tail is out (at most 3 min); Stop ends it.
    win.on_eject(on_cmd(&app, &worker, win.as_weak(), AppState::eject));
    win.on_stop(on_press(&app, &worker, win.as_weak(), AppState::stop, Worker::stop));
    // Cut strips: "Done — finish roll" (the clean stop path; the strip in the gate first).
    win.on_done_roll(on_press(&app, &worker, win.as_weak(), AppState::done, Worker::done));
    win.on_new_batch(on_state(&app, win.as_weak(), AppState::new_batch));
    win.on_dismiss_notice(on_state(&app, win.as_weak(), AppState::dismiss_notice));
    win.on_dismiss_modal(on_state(&app, win.as_weak(), AppState::dismiss_modal));
    {
        let (app, worker, weak, ru) = (app.clone(), worker.clone(), win.as_weak(), roll_ui.clone());
        win.on_start_scan(move || {
            let Some(win) = weak.upgrade() else { return };
            // The new roll opens when the scan ends: unsaved edits of the roll shown first.
            if !ru.borrow_mut().ask_leave(roll_view::Leave::StartScan) {
                return;
            }
            let mut a = app.borrow_mut();
            start_scan(&win, &mut a, &worker);
            refresh(&win, &a);
        });
    }
    {
        let (app, worker, weak, ru) = (app.clone(), worker.clone(), win.as_weak(), roll_ui.clone());
        let w2 = win.as_weak();
        win.global::<RollState>().on_go_scan(move || {
            if let Some(w) = w2.upgrade() {
                w.set_screen(0);
            }
        });
        win.global::<RollState>().on_scan_more(move || {
            let Some(win) = weak.upgrade() else { return };
            if !ru.borrow_mut().ask_leave(roll_view::Leave::ScanMore) {
                return;
            }
            let mut a = app.borrow_mut();
            scan_more_now(&win, &mut a, &worker);
            refresh(&win, &a);
        });
    }
    {
        // The unsaved-edits prompt's answer: Save or Discard, then what was asked for.
        let (app, worker, weak, ru) = (app.clone(), worker.clone(), win.as_weak(), roll_ui.clone());
        let answer = move |ans: roll_view::Answer| {
            let Some(win) = weak.upgrade() else { return };
            let Some(leave) = ru.borrow_mut().take_leave(ans) else { return };
            match leave {
                roll_view::Leave::Open(p) => ru.borrow_mut().open(&p),
                roll_view::Leave::StartScan | roll_view::Leave::ScanMore => {
                    let mut a = app.borrow_mut();
                    if leave == roll_view::Leave::StartScan {
                        start_scan(&win, &mut a, &worker);
                    } else {
                        scan_more_now(&win, &mut a, &worker);
                    }
                    refresh(&win, &a);
                }
                roll_view::Leave::Close => {
                    // The close request again, now without unsaved edits (a running job still
                    // gets its clean stop path there).
                    let _ = win.window().dispatch_event_with_result(slint::platform::WindowEvent::CloseRequested);
                }
            }
        };
        let g = win.global::<RollState>();
        let a1 = Rc::new(answer);
        let (s, d) = (a1.clone(), a1.clone());
        g.on_leave_save(move || s(roll_view::Answer::Save));
        g.on_leave_discard(move || d(roll_view::Answer::Discard));
        g.on_leave_cancel(move || a1(roll_view::Answer::Cancel));
    }
    {
        let (app, weak) = (app.clone(), win.as_weak());
        win.on_scan_settings_changed(move || {
            let Some(win) = weak.upgrade() else { return };
            // Remember the choice for the next run (only the scan keys change; the dialog's
            // unsaved edits are not saved by this).
            {
                let mut a = app.borrow_mut();
                let mut s = a.settings.clone();
                scan_keys_from_window(&win, &mut s);
                if s != a.settings {
                    if !s.batch {
                        a.state.new_batch();
                    }
                    a.settings = s;
                    save_settings(&a, "not saved");
                }
            }
            refresh(&win, &app.borrow());
        });
    }
    {
        let (app, weak) = (app.clone(), win.as_weak());
        win.on_copy_log(move || {
            let Some(win) = weak.upgrade() else { return };
            let a = app.borrow();
            // The panel's text is selectable; this puts all of it on the clipboard.
            win.invoke_copy_text(a.state.log_text().into());
        });
    }

    // ---- settings ----
    {
        let weak = win.as_weak();
        win.on_settings_edited(move || {
            let Some(win) = weak.upgrade() else { return };
            refresh_settings_checks(&win, &Settings { firmware: win.get_firmware_file().to_string(), ..Settings::default() });
        });
    }
    {
        let (app, weak) = (app.clone(), win.as_weak());
        win.on_settings_save(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            // The dialog's fields and the window's switches; the window place, sheet size,
            // export name and print panel stay as they are.
            let mut s = a.settings.clone();
            s.firmware = win.get_firmware_file().to_string();
            s.output_root = win.get_output_root().to_string();
            scan_keys_from_window(&win, &mut s);
            a.settings = s;
            a.state.firmware_path = a.settings.firmware_path();
            a.settings_note = match a.cfg_dir.as_deref().map(|d| a.settings.save(d)) {
                Some(Ok(())) => "Saved.".into(),
                Some(Err(e)) => format!("Not saved: {e}"),
                None => "Not saved: no config folder found for this user.".into(),
            };
            refresh(&win, &a);
        });
    }

    {
        let weak = win.as_weak();
        win.on_output_root_browse(move || {
            let Some(win) = weak.upgrade() else { return };
            let w2 = win.as_weak();
            pick_folder("Folder for the scans", &win.get_output_root(), move |p| {
                if let Some(w) = w2.upgrade() {
                    w.set_output_root(p.into());
                }
            });
        });
    }

    // ---- first-run setup: where scans go ----
    {
        let weak = win.as_weak();
        win.on_setup_browse(move || {
            let Some(win) = weak.upgrade() else { return };
            let w2 = win.as_weak();
            pick_folder("Folder for the scans", &win.get_setup_root(), move |p| {
                if let Some(w) = w2.upgrade() {
                    w.set_setup_root(p.into());
                    w.set_setup_note("".into());
                }
            });
        });
    }
    {
        let (app, weak) = (app.clone(), win.as_weak());
        win.on_setup_done(move |force| {
            let Some(win) = weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            if setup_done(&win, &mut a, force) {
                refresh(&win, &a);
            }
        });
    }

    // ---- closing: a running job gets its clean stop path first ----
    {
        let (app, worker, weak, ru) = (app.clone(), worker.clone(), win.as_weak(), roll_ui.clone());
        win.window().on_close_requested(move || {
            // Unsaved roll edits: Save / Discard / Cancel first (the answer closes again).
            if !app.borrow().close_forced && !ru.borrow_mut().ask_leave(roll_view::Leave::Close) {
                return slint::CloseRequestResponse::KeepWindowShown;
            }
            let mut a = app.borrow_mut();
            // Hidden screenshot runs (--size) leave the remembered place alone.
            if a.remember_window
                && let Some(w) = weak.upgrade()
            {
                // Closing the window during the first-run setup accepts the folder shown.
                if w.get_overlay() == 6 {
                    setup_done(&w, &mut a, true);
                }
                remember_window(&w, &mut a);
            }
            if a.close_forced {
                return slint::CloseRequestResponse::HideWindow;
            }
            match a.state.close_requested() {
                Close::Now => slint::CloseRequestResponse::HideWindow,
                Close::AfterStop => {
                    a.closing_since.get_or_insert_with(Instant::now);
                    if let Some(w) = worker.borrow().as_ref() {
                        w.stop();
                    }
                    slint::CloseRequestResponse::KeepWindowShown
                }
            }
        });
    }
    // macOS: Quit (Cmd+Q, app menu, Dock, logout) takes the close button's path above instead of
    // ending the process (docs/design/gui.md §5.3).
    #[cfg(target_os = "macos")]
    {
        let weak = win.as_weak();
        let routed = macos_quit::route_quit(move || {
            if let Some(w) = weak.upgrade() {
                let _ = w.window().dispatch_event_with_result(slint::platform::WindowEvent::CloseRequested);
            }
        });
        if let Err(e) = routed {
            eprintln!("Quit is not routed through the close path: {e}");
        }
    }

    // ---- event pump: the UI thread only polls, bounded per tick ----
    let timer = slint::Timer::default();
    {
        let (app, worker, weak, roll_ui) = (app.clone(), worker.clone(), win.as_weak(), roll_ui.clone());
        let (t0, mut sim_scan, mut stop_after) = (Instant::now(), args.sim_scan, args.stop_after);
        let mut close_after = args.close_after;
        timer.start(slint::TimerMode::Repeated, TICK, move || {
            let Some(win) = weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            let mut changed = false;
            for _ in 0..EVENTS_PER_TICK {
                let Some(ev) = rx.try_recv() else { break };
                changed = true;
                // The live picture's hand-off: a copy, never blocking; strip.raw is already
                // written by the job.
                if let Some(feed) = &a.live {
                    match &ev {
                        Event::Job(job::Event::ScanStarted(s)) => feed.push(LiveMsg::Start(Box::new(s.clone()))),
                        Event::Job(job::Event::Lines(b)) => feed.push(LiveMsg::Lines(b.clone())),
                        Event::JobFinished(r) if r.kind == JobKind::Scan => feed.close(),
                        _ => {}
                    }
                }
                if let Some(cmd) = a.state.on_event(&ev) {
                    send(&worker, cmd);
                }
            }
            // Automatic export of a finished roll, in the background (the next roll may start).
            if let Some(dir) = a.state.take_finished_roll()
                && win.get_auto_export()
            {
                // The export dialog's file-name pattern as it stands now.
                let pattern = win.global::<RollState>().get_export_pattern().trim().to_string();
                match autoexport::spawn(dir.clone(), pattern, settings::config_dir(), a.export_tx.clone()) {
                    Ok(()) => {
                        a.exports += 1;
                        a.state.log_line(&format!("auto-export started: {}", dir.display()));
                    }
                    Err(e) => a.state.log_line(&format!("auto-export not started: {e}")),
                }
                changed = true;
            }
            while let Ok(m) = a.export_rx.try_recv() {
                changed = true;
                match m {
                    autoexport::Msg::Line(t) => a.state.log_line(&t),
                    autoexport::Msg::Done(dir, r) => {
                        a.exports = a.exports.saturating_sub(1);
                        let t = match r {
                            Ok(r) => format!("{} ({})", r.text(), repak_lab::pack::beside(&dir, "export").display()),
                            Err(e) => format!("auto-export of {} failed: {e}", dir.display()),
                        };
                        a.state.log_line(&t);
                    }
                }
            }
            if let Some(s) = a.live.as_ref().and_then(|f| f.take_snapshot()) {
                win.set_live_image(slint::Image::from_rgb8(s.image));
                win.set_has_live(true);
            }
            if a.state.dx.active {
                draw_dx(&win, &mut a);
            }
            // In a batch the Scan screen stays up for the next roll (the roll opens from its folder).
            if let Some(dir) = a.state.take_open_roll()
                && a.closing_since.is_none()
                && !win.get_batch()
            {
                let dropped = a.live.as_ref().map_or(0, |f| f.dropped());
                eprintln!("[live] scan ended; preview blocks dropped by the live view: {dropped}");
                win.set_screen(1);
                // Unsaved edits on the roll shown (made while the scan ran): asked first.
                let p = dir.to_string_lossy().into_owned();
                let mut r = roll_ui.borrow_mut();
                if r.ask_leave(roll_view::Leave::Open(p.clone())) {
                    r.open(&p);
                }
                changed = true;
            }
            // The roll on the Roll screen ("Scan more" can add to it).
            let open = roll_ui.borrow().loaded_dir();
            if open != a.state.roll_open {
                a.roll_is_cut = open.as_deref().is_some_and(repak_lab::roll::is_cut_roll);
                a.state.roll_open = open;
                changed = true;
            }
            // Hidden development aids, simulator only (parse_args refuses them otherwise).
            if sim_scan && a.state.can_scan() {
                sim_scan = false;
                start_scan(&win, &mut a, &worker);
                changed = true;
            }
            if stop_after.is_some_and(|s| t0.elapsed().as_secs_f64() >= s) && a.state.can_stop() {
                stop_after = None;
                eprintln!("[sim] Stop pressed (--stop-after)");
                press(&mut a, &worker, AppState::stop, Worker::stop);
                changed = true;
            }
            if close_after.is_some_and(|s| t0.elapsed().as_secs_f64() >= s) {
                close_after = None;
                eprintln!("[sim] window closed (--close-after)");
                // The close button's path, after this tick has released the state.
                let weak = win.as_weak();
                slint::Timer::single_shot(Duration::ZERO, move || {
                    if let Some(w) = weak.upgrade() {
                        w.window().dispatch_event(slint::platform::WindowEvent::CloseRequested);
                    }
                });
            }
            if let Some(t0) = a.closing_since {
                if a.state.ready_to_close() {
                    a.close_forced = true;
                    let _ = win.hide();
                    return;
                }
                if t0.elapsed() > Duration::from_secs(CLOSE_WAIT_SECS) && !a.close_forced {
                    a.close_forced = true;
                    a.state.close_timed_out();
                    changed = true;
                }
            }
            if changed {
                refresh(&win, &a);
            }
        });
    }

    let _ = win.run();
    drop(timer);
    // Bounded: stops a running job (clean stop path), disconnects, ends the thread.
    let ended = worker.borrow_mut().take().is_none_or(|w| w.shutdown(Duration::from_secs(CLOSE_WAIT_SECS)));
    if !ended {
        eprintln!("The worker did not finish within {CLOSE_WAIT_SECS} s: the stop path is not confirmed. Check the LEDs and power-cycle the scanner.");
    }
    // Only now, with nothing left that owns the scanner; else the ordinary end of `main`.
    #[cfg(windows)]
    if ended {
        win_exit::end_process();
    }
}

#[cfg(test)]
mod scan_choice_tests {
    use super::*;

    /// IR at every resolution with colour negative; Base 4 always IR; IR or Base 4 with other
    /// films refused before anything is sent.
    #[test]
    fn ir_choice_and_refusals() {
        let neg = |res: Resolution, ir: bool| Ok((Mode { res, film: FilmType::Negative }, ir));
        assert_eq!(scan_choice(0, 0, false, false), neg(Resolution::Base16, false));
        assert_eq!(scan_choice(0, 0, false, true), neg(Resolution::Base16, true));
        assert_eq!(scan_choice(1, 0, false, true), neg(Resolution::Base8, true));
        // Base 4 scans with IR even if the request says no.
        assert_eq!(scan_choice(2, 0, false, false), neg(Resolution::Base4, true));
        assert_eq!(scan_choice(2, 1, false, true), Err(BASE4_FILM));
        assert_eq!(scan_choice(0, 1, false, true), Err(IR_FILM));
        assert_eq!(scan_choice(1, 2, true, true), Err(IR_FILM));
        // Without IR other films scan as before.
        assert_eq!(scan_choice(1, 2, true, false), Ok((Mode { res: Resolution::Base8, film: FilmType::BwC41 }, false)));
    }
}
