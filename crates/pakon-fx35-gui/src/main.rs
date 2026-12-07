//! pakon-fx35-gui: the desktop GUI (docs/design/gui.md milestone 6: skeleton).
//!
//! The GUI talks to the scanner only through the library's [`Worker`] (commands in, events out);
//! it never builds a packet. The UI thread never blocks on the worker: a timer drains the event
//! queue, at most [`EVENTS_PER_TICK`] events per tick.

// Release builds on Windows are a plain window app: no console window next to the GUI. Debug
// builds keep the console for the log lines.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod boxes;
mod help;
mod roll_view;
mod settings;
mod state;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use pakon_fx35::worker::{Command, EventRx, Worker, WorkerOpts};
use slint::ComponentHandle;

use settings::Settings;
use state::{AppState, CLOSE_WAIT_SECS, Close};

slint::include_modules!();

/// Events handled per timer tick (bounded work per tick).
const EVENTS_PER_TICK: usize = 200;
const TICK: Duration = Duration::from_millis(50);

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
}

type Shared = Rc<RefCell<App>>;
type SharedWorker = Rc<RefCell<Option<Worker>>>;

fn send(w: &SharedWorker, c: Command) {
    if let Some(w) = w.borrow().as_ref() {
        w.send(c);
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
    win.set_firmware_text(st.firmware.clone().into());
    win.set_connected(st.connected);
    win.set_can_load(st.can_load_firmware());
    win.set_can_connect(st.can_connect());
    win.set_can_disconnect(st.can_disconnect());
    win.set_can_lamp_off(st.can_lamp_off());
    win.set_can_stop(st.can_stop());
    win.set_activity(st.activity.clone().into());
    let message = if st.message.is_empty() && s == state::State::Unloaded && st.firmware_path.is_none() {
        "The scanner is on but cannot be started yet: choose the Kodak software folder under Settings > Advanced."
            .to_string()
    } else {
        st.message.clone()
    };
    win.set_message(message.into());
    win.set_status_text(st.status_text().into());
    win.set_fw_progress(match st.fw_progress {
        Some((d, t)) if t > 0 => d as f32 / t as f32,
        _ => -1.0,
    });
    win.set_modal_text(st.modal.clone().unwrap_or_default().into());
    win.set_settings_note(app.settings_note.clone().into());
}

fn refresh_settings_checks(win: &AppWindow, s: &Settings) {
    win.set_kodak_check(s.kodak_check().into());
    win.set_firmware_check(s.firmware_check().into());
}

fn settings_from_window(win: &AppWindow) -> Settings {
    Settings {
        kodak_install: win.get_kodak_install().to_string(),
        firmware: win.get_firmware_file().to_string(),
        output_root: win.get_output_root().to_string(),
    }
}

struct Args {
    simulate: Option<PathBuf>,
    eeprom_dir: PathBuf,
    show: i32,
    /// Hidden: open this scan folder on the Roll screen at start (screenshots, development).
    roll: Option<PathBuf>,
    roll_select: Option<usize>,
    roll_full: bool,
    roll_do: Option<String>,
    shot: Option<(PathBuf, u64)>,
    size: Option<(f32, f32)>,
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
        shot: None,
        size: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--roll" => a.roll = Some(it.next().ok_or("--roll needs a scan directory")?.into()),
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
                a.shot = Some((p, s));
            }
            "--simulate" => a.simulate = Some(it.next().ok_or("--simulate needs a scan directory")?.into()),
            "--sim-eeprom" => a.eeprom_dir = it.next().ok_or("--sim-eeprom needs a directory")?.into(),
            // Hidden, for screenshots: open a dialog at start.
            "--show" => {
                a.show = match it.next().as_deref() {
                    Some("settings") => 1,
                    Some("help") => 2,
                    Some("about") => 3,
                    // The stop-failed message with a sample text (its layout only).
                    Some("stop-failed") => 4,
                    _ => return Err("--show settings|help|about|stop-failed".into()),
                }
            }
            "-h" | "--help" => return Err("usage: pakon-fx35-gui".into()),
            other => return Err(format!("unknown argument {other:?}; usage: pakon-fx35-gui")),
        }
    }
    Ok(a)
}

#[cfg(feature = "sim")]
fn sim_command(dir: &std::path::Path, eeprom: &std::path::Path) -> Result<Command, String> {
    use pakon_fx35::session::sim::{Sim, SimSource};
    let sim = Sim::open(&SimSource {
        scan_dir: dir.to_path_buf(),
        eeprom_dir: eeprom.to_path_buf(),
        first_line: 0,
        lines: None,
    })
    .map_err(|e| e.to_string())?;
    Ok(Command::ConnectSim(sim))
}

#[cfg(not(feature = "sim"))]
fn sim_command(_: &std::path::Path, _: &std::path::Path) -> Result<Command, String> {
    Err("this build has no simulator (build with --features sim)".into())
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
        Some(dir) => match sim_command(dir, &args.eeprom_dir) {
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
    let loaded = cfg_dir.as_deref().map(Settings::load).unwrap_or_default();
    let win = match AppWindow::new() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("cannot create the window: {e}");
            std::process::exit(1);
        }
    };
    win.set_kodak_install(loaded.kodak_install.clone().into());
    win.set_firmware_file(loaded.firmware.clone().into());
    win.set_output_root(loaded.output_root.clone().into());
    win.set_driver_help(help::driver_help().into());
    win.set_licence_text(help::LICENCE.into());
    refresh_settings_checks(&win, &loaded);
    win.set_overlay(if args.show == 4 { 0 } else { args.show });
    if let Some((w, h)) = args.size {
        win.window().set_size(slint::LogicalSize::new(w, h));
    }
    // The Roll screen works offline on any scan folder; no device is involved.
    let (roll_ui, _roll_timer) = roll_view::install(&win);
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
    let _shot_timer = args.shot.as_ref().map(|(path, secs)| {
        let (path, weak) = (path.clone(), win.as_weak());
        let t = slint::Timer::default();
        t.start(slint::TimerMode::SingleShot, Duration::from_secs(*secs), move || {
            if let Some(w) = weak.upgrade() {
                match w.window().take_snapshot() {
                    Ok(buf) => {
                        let rgb: Vec<u8> = buf.as_slice().iter().flat_map(|p| [p.r, p.g, p.b]).collect();
                        let f = std::fs::File::create(&path).map(std::io::BufWriter::new);
                        match f.map(|f| pakon_fx35::roll::export::png8(f, buf.width() as usize, buf.height() as usize, &rgb)) {
                            Ok(Ok(())) => eprintln!("[shot] wrote {}", path.display()),
                            other => eprintln!("[shot] cannot write {}: {other:?}", path.display()),
                        }
                    }
                    Err(e) => eprintln!("[shot] snapshot failed: {e}"),
                }
            }
            let _ = slint::quit_event_loop();
        });
        t
    });

    let app: Shared = Rc::new(RefCell::new(App {
        state: {
            let mut s = AppState::default();
            // Automatic load and connect for a real scanner; the simulator connects itself.
            // (and not for a screenshot run, which must never touch the scanner).
            s.auto = !simulated && args.shot.is_none();
            s.firmware_path = loaded.firmware_path();
            if args.show == 4 {
                s.close_timed_out();
            }
            s
        },
        settings: loaded,
        cfg_dir,
        settings_note: String::new(),
        closing_since: None,
        close_forced: false,
        simulated,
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
    {
        let (app, worker, weak) = (app.clone(), worker.clone(), win.as_weak());
        win.on_load_firmware(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            match a.settings.firmware_path() {
                Some(p) => {
                    if let Some(c) = a.state.load_firmware(p) {
                        send(&worker, c);
                    }
                }
                None => {
                    a.state.message =
                        "The scanner cannot be started yet: choose the Kodak software folder under Settings > Advanced.".into();
                    win.set_overlay(1);
                }
            }
            refresh(&win, &a);
        });
    }
    {
        let (app, worker, weak) = (app.clone(), worker.clone(), win.as_weak());
        win.on_connect(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            if let Some(c) = a.state.connect() {
                send(&worker, c);
            }
            refresh(&win, &a);
        });
    }
    {
        let (app, worker, weak) = (app.clone(), worker.clone(), win.as_weak());
        win.on_disconnect(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            if let Some(c) = a.state.disconnect() {
                send(&worker, c);
            }
            refresh(&win, &a);
        });
    }
    {
        let (app, worker, weak) = (app.clone(), worker.clone(), win.as_weak());
        win.on_lamp_off(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            if let Some(c) = a.state.lamp_off() {
                send(&worker, c);
            }
            refresh(&win, &a);
        });
    }
    {
        let (app, worker, weak) = (app.clone(), worker.clone(), win.as_weak());
        win.on_stop(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            if a.state.stop()
                && let Some(w) = worker.borrow().as_ref()
            {
                w.stop();
            }
            refresh(&win, &a);
        });
    }
    {
        let (app, weak) = (app.clone(), win.as_weak());
        win.on_dismiss_modal(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            a.state.dismiss_modal();
            refresh(&win, &a);
        });
    }

    // ---- settings ----
    {
        let weak = win.as_weak();
        win.on_settings_edited(move || {
            let Some(win) = weak.upgrade() else { return };
            refresh_settings_checks(&win, &settings_from_window(&win));
        });
    }
    {
        let (app, weak) = (app.clone(), win.as_weak());
        win.on_settings_save(move || {
            let Some(win) = weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            a.settings = settings_from_window(&win);
            a.state.firmware_path = a.settings.firmware_path();
            a.settings_note = match a.cfg_dir.as_deref().map(|d| a.settings.save(d)) {
                Some(Ok(())) => "Saved.".into(),
                Some(Err(e)) => format!("Not saved: {e}"),
                None => "Not saved: no config folder found for this user.".into(),
            };
            refresh(&win, &a);
        });
    }

    // ---- closing: a running job gets its clean stop path first ----
    {
        let (app, worker) = (app.clone(), worker.clone());
        win.window().on_close_requested(move || {
            let mut a = app.borrow_mut();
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

    // ---- event pump: the UI thread only polls, bounded per tick ----
    let timer = slint::Timer::default();
    {
        let (app, worker, weak) = (app.clone(), worker.clone(), win.as_weak());
        timer.start(slint::TimerMode::Repeated, TICK, move || {
            let Some(win) = weak.upgrade() else { return };
            let mut a = app.borrow_mut();
            let mut changed = false;
            for _ in 0..EVENTS_PER_TICK {
                let Some(ev) = rx.try_recv() else { break };
                changed = true;
                if let Some(cmd) = a.state.on_event(&ev) {
                    send(&worker, cmd);
                }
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
    if let Some(w) = worker.borrow_mut().take()
        && !w.shutdown(Duration::from_secs(CLOSE_WAIT_SECS))
    {
        eprintln!("The worker did not finish within {CLOSE_WAIT_SECS} s: the stop path is not confirmed. Check the LEDs and power-cycle the scanner.");
    }
}
