//! The hidden `--script` actions (development and screenshots), run through the same code as the
//! pointer and the buttons.

use super::*;

impl RollUi {
    /// The `key:` script action: press and release one key (with modifiers) through the window.
    pub(super) fn script_key(w: &AppWindow, spec: &str) {
        use slint::platform::{Key, WindowEvent};
        let mut mods = Vec::new();
        let mut name = spec;
        loop {
            if let Some(r) = name.strip_prefix("shift+") {
                mods.push(Key::Shift);
                name = r;
            } else if let Some(r) = name.strip_prefix("ctrl+") {
                mods.push(Key::Control);
                name = r;
            } else {
                break;
            }
        }
        let text: slint::SharedString = match name {
            "left" => Key::LeftArrow.into(),
            "right" => Key::RightArrow.into(),
            "up" => Key::UpArrow.into(),
            "down" => Key::DownArrow.into(),
            "enter" => Key::Return.into(),
            "home" => Key::Home.into(),
            "end" => Key::End.into(),
            "f1" => Key::F1.into(),
            "escape" => Key::Escape.into(),
            "backslash" => "\\".into(),
            s => s.into(),
        };
        let win = w.window();
        for m in &mods {
            win.dispatch_event(WindowEvent::KeyPressed { text: (*m).into() });
        }
        win.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        win.dispatch_event(WindowEvent::KeyReleased { text });
        for m in mods.iter().rev() {
            win.dispatch_event(WindowEvent::KeyReleased { text: (*m).into() });
        }
    }

    pub(super) fn run_script(&mut self) {
        let mut keys = 0u64;
        while let Some(cmd) = self.script.pop() {
            let p: Vec<&str> = cmd.split(':').collect();
            let num = |i: usize| p.get(i).and_then(|s| s.parse::<f32>().ok()).unwrap_or(0.0);
            let Some((bin, ax)) = self.loaded.as_ref().map(|l| (l.bin as f32, Self::axis(l))) else { return };
            // Strip line -> overview screen x (where that line is drawn; mirrored rolls too).
            let x = |line: f32| ax.flip(line as f64) as f32 / bin * OV_SCALE;
            match p[0] {
                // waitbal: the rest of the script runs once Kodak's roll balance is in hand.
                "waitbal" => {
                    if self.loaded.as_ref().is_some_and(|l| l.ctx.kd.is_some() && l.bal.is_none()) {
                        self.script.push(cmd);
                        return;
                    }
                }
                // waitview: the rest runs once the selected frame's view with its current
                // settings is on screen (timing a slider drag).
                "waitview" => {
                    let ready = self.loaded.as_ref().is_some_and(|l| {
                        l.selected.is_some_and(|i| {
                            let e = &l.entries[i];
                            l.view.as_ref().is_some_and(|v| v.0 == e.uid && v.1 != Level::Thumb) && e.shown_aepoch == e.aepoch
                        })
                    });
                    if !ready {
                        self.script.push(cmd);
                        return;
                    }
                }
                "select" => self.select(Some(num(1) as usize)),
                // The Save button.
                "save" => {
                    let _ = self.save();
                }
                "drag" => {
                    self.press(x(num(1)), 40.0);
                    self.drag_to(x(num(2)), 40.0);
                    self.release();
                }
                // sdrag:U0:U1: as drag, at overview positions as drawn (strip-line units from
                // the overview's left edge; differs from drag on mirrored rolls).
                "sdrag" => {
                    self.press(num(1) / bin * OV_SCALE, 40.0);
                    self.drag_to(num(2) / bin * OV_SCALE, 40.0);
                    self.release();
                }
                "nudge" => self.nudge(num(1) as i32, num(2) as i32, p.get(3) == Some(&"resize")),
                // key:NAME: a key press and release through the window, as typed (the window's
                // shortcuts): left, right, up, down, enter, home, end, f1, escape, backslash, or one character;
                // `shift+` / `ctrl+` prefixes hold that modifier.
                // Sent from the event loop (the handlers borrow this view again), 100 ms apart.
                "key" => {
                    keys += 1;
                    let (w, spec) = (self.win.clone(), p.get(1).copied().unwrap_or("").to_string());
                    slint::Timer::single_shot(Duration::from_millis(100 * keys), move || {
                        if let Some(w) = w.upgrade() {
                            Self::script_key(&w, &spec);
                        }
                    });
                }
                // wheel:X:Y:DY: a mouse wheel at window point (X, Y), DY logical px (down < 0).
                "wheel" => {
                    keys += 1;
                    let n = |i: usize| p.get(i).and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0);
                    let (w, x, y, dy) = (self.win.clone(), n(1), n(2), n(3));
                    slint::Timer::single_shot(Duration::from_millis(100 * keys), move || {
                        if let Some(w) = w.upgrade() {
                            w.window().dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                                position: slint::LogicalPosition::new(x, y),
                                delta_x: 0.0,
                                delta_y: dy,
                            });
                        }
                    });
                }
                "rotate" => self.orient_change(|o| o.rotated(p.get(1) == Some(&"cw"))),
                "mirror" => self.orient_change(|o| o.mirrored()),
                "thisonly" => {
                    if let Some(w) = self.win.upgrade() {
                        w.global::<RollState>().set_this_only(true);
                    }
                }
                "remove" => self.remove(),
                "include" => self.set_include(num(1) as usize, num(2) != 0.0),
                "reset" => self.reset_auto(),
                "ir" => self.set_ir(num(1) != 0.0),
                // Adjustments: adj:KEY:VALUE (released), adjmode:frame|roll, before:0|1,
                // pick:FX:FY (fractions of the shown frame), copy, paste, adjreset.
                "adj" => match CONTROLS.iter().position(|c| Some(&c.key) == p.get(1)) {
                    Some(k) => self.set_adjust(k, num(2), true),
                    None => eprintln!("[roll] unknown adjustment {:?}", p.get(1)),
                },
                // tone:N: B&W toning preset N (adjust::TONES).
                "tone" => self.tone_pick(num(1) as usize),
                "adjmode" => {
                    if let Some(w) = self.win.upgrade() {
                        w.global::<RollState>().set_adj_this_only(p.get(1) != Some(&"roll"));
                    }
                    self.publish_adjust();
                }
                "before" => self.set_before(num(1) != 0.0),
                "kodak" => self.set_kodak(num(1) != 0.0),
                // slideauto:0|1: slides, Kodak's automatic brightness.
                "slideauto" => self.set_slide_auto(num(1) != 0.0),
                // kodaktone:0|1: colour negative, Kodak's automatic tone.
                "kodaktone" => self.set_kodak_tone(num(1) != 0.0),
                "pick" => self.pick_neutral(num(1), num(2)),
                // redeye:FX:FY: the red-eye tool armed and clicked there (it stays armed, so
                // its markers show); redeyeoff, redeyeclear.
                "redeye" => {
                    self.set_redeye(true);
                    self.redeye_at(num(1), num(2));
                }
                "redeyeoff" => self.set_redeye(false),
                "redeyeclear" => self.redeye_clear(),
                "copy" => self.adjust_copy(),
                "paste" => self.adjust_paste(),
                "adjreset" => self.adjust_reset_all(),
                // Tone curve and grading (§7.9): curvech:N (0 RGB, 1-3 R/G/B), curve:N:x/y,x/y,..
                // (set, released), cpress:FX:FY / cdrag:FX:FY / crelease / cdouble:FX:FY (the
                // graph's pointer, fractions with y up), creset, zone:N.
                "curvech" => self.curve_select(num(1) as usize),
                "curve" => match Curve::from_word(p.get(2).copied().unwrap_or("")) {
                    Ok(c) => {
                        let ch = (num(1) as usize).min(3);
                        self.adjust_change(move |a| a.curves[ch] = c, true);
                    }
                    Err(e) => eprintln!("[roll] curve: {e}"),
                },
                "cpress" => self.curve_press(num(1), num(2)),
                "cdrag" => self.curve_drag(num(1), num(2)),
                "crelease" => self.curve_release(),
                "cdouble" => self.curve_double(num(1), num(2)),
                "creset" => self.curve_reset(),
                "zone" => self.grade_select(num(1) as usize),
                // Rename dialog: rename:open | name:TEXT | file:TEXT | apply | cancel.
                "rename" => match p.get(1).copied().unwrap_or("") {
                    "open" => self.rename_open(),
                    "name" => self.rename_name(&p[2..].join(":")),
                    "file" => self.rename_file(&p[2..].join(":")),
                    "apply" => self.rename_apply(),
                    "cancel" => self.rename_cancel(),
                    s => eprintln!("[roll] bad rename action {s:?}"),
                },
                // Levels panel: levels:open | done | cancel | ch:N | auto | reset | set:K:TEXT (K 0
                // black, 1 gamma, 2 white, 3-4 output) | press:ROW:F / drag:F / release | pick:K
                // (0 black, 1 grey, 2 white; the next frame click, `pick:FX:FY` style via "pick").
                "levels" => match p.get(1).copied().unwrap_or("") {
                    "open" => self.levels_open(),
                    "done" => self.levels_close(true),
                    "cancel" => self.levels_close(false),
                    "ch" => self.levels_select(num(2) as usize),
                    "auto" => self.levels_auto(),
                    "reset" => self.levels_reset(),
                    "set" => self.levels_type(num(2) as usize, p.get(3).copied().unwrap_or("")),
                    "press" => self.levels_press(num(2) as usize, num(3)),
                    "drag" => self.levels_drag(num(2)),
                    "release" => self.levels_release(),
                    "pick" => self.levels_arm(match num(2) as i32 {
                        0 => repak_lab::adjust::LevelPick::Black,
                        1 => repak_lab::adjust::LevelPick::Grey,
                        _ => repak_lab::adjust::LevelPick::White,
                    }),
                    s => eprintln!("[roll] bad levels action {s:?}"),
                },
                // film:scan | film:unknown | film:other | film:P-G (the code alone); the dialog:
                // film:dialog (opens it), film:search:TEXT, film:tab:0-3, film:brand:ROW,
                // film:select:ROW (headings count), film:use.
                "film" => match p.get(1).copied().unwrap_or("") {
                    "scan" => self.set_film(FilmChoice::FromScan),
                    "unknown" => self.set_film(FilmChoice::Unknown),
                    "other" => self.set_film(FilmChoice::Other(None)),
                    "dialog" => self.film_open(),
                    "search" => self.film_search(p.get(2).copied().unwrap_or("")),
                    "tab" => self.film_tab(num(2) as usize),
                    "brand" => self.film_brand(num(2) as usize),
                    "select" => self.film_select(num(2) as usize),
                    "use" => self.film_use(),
                    // film:save / film:remove: the film's default adjustments.
                    "save" => self.film_save_default(),
                    "remove" => self.film_remove_default(),
                    "usedefault" => self.film_use_default(),
                    s => match s.split_once('-').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?))) {
                        Some((a, b)) => self.set_film(FilmChoice::Code(a, b, None)),
                        None => eprintln!("[roll] bad film action {s:?}"),
                    },
                },
                // print:LAYOUT:PAPER[:CAPTION]: the export dialog's PRINT on, layout 0-2, a
                // paper id (screenshots of the print panel).
                "print" => {
                    if let Some(w) = self.win.upgrade() {
                        let g = w.global::<RollState>();
                        g.set_export_print(true);
                        g.set_print_layout(num(1) as i32);
                        if let Some(p) = p.get(2).and_then(|id| repak_lab::print::paper(id)) {
                            g.set_print_paper(p.id.into());
                            g.set_print_bleed(p.bleed_mm as f32);
                        }
                        if let Some(c) = p.get(3) {
                            g.set_print_caption((*c).into());
                            g.set_print_border(6.0);
                        }
                    }
                    self.export_preview();
                }
                // exportsel:0|1: the export dialog's Frames choice, Used or Selected.
                "exportsel" => {
                    if let Some(w) = self.win.upgrade() {
                        w.global::<RollState>().set_export_selected(num(1) as i32 == 1);
                    }
                    self.export_preview();
                }
                "export" => {
                    // export:DEST:tiff,jpeg,png,plain,selected (DEST without a colon)
                    if let Some(w) = self.win.upgrade() {
                        let g = w.global::<RollState>();
                        let has = |k: &str| p.get(2).is_some_and(|s| s.split(',').any(|x| x == k));
                        g.set_export_dest(p.get(1).copied().unwrap_or("").into());
                        g.set_export_tiff(has("tiff"));
                        g.set_export_jpeg(has("jpeg"));
                        g.set_export_png(has("png"));
                        g.set_export_plain8(has("plain"));
                        g.set_export_selected(has("selected"));
                    }
                    self.start_export();
                }
                // Contact sheet: view:sheet|frame, size:0-2, click:I[:ctrl][:shift], all,
                // open:I, use:0|1 (marked frames), move:BEFORE (marked frames), reverse,
                // resetorder, format:auto|full|half|xpan.
                "view" => {
                    if let Some(w) = self.win.upgrade() {
                        w.global::<RollState>().set_view_mode(i32::from(p.get(1) == Some(&"sheet")));
                    }
                }
                // zoom:<0..1>, the frame view's zoom slider (0 fit, 1 = 200 %).
                "zoom" => {
                    if let Some(w) = self.win.upgrade() {
                        w.global::<RollState>().set_zoom_pos(num(1));
                    }
                }
                "size" => {
                    if let Some(w) = self.win.upgrade() {
                        // size:0..2 (small, medium, large) or a cell width in px.
                        let n = num(1);
                        let px = match n as i32 {
                            0 => 136.0,
                            1 => 204.0,
                            2 => 300.0,
                            _ => n,
                        };
                        w.global::<RollState>().set_sheet_cell(px);
                    }
                }
                "click" => self.sheet_click(num(1) as usize, p.contains(&"ctrl"), p.contains(&"shift")),
                "all" => self.sheet_all(),
                "open" => self.sheet_open(num(1) as usize),
                "use" => self.sheet_use(num(1) != 0.0),
                "move" => self.sheet_move(num(1) as usize),
                "reverse" => self.reverse_order(),
                "resetorder" => self.reset_order(),
                "format" => {
                    let k = ["auto", "full", "half", "xpan"].iter().position(|w| Some(w) == p.get(1)).unwrap_or(0);
                    self.set_format(k);
                    // The roll opens again; the rest of the script runs once it has.
                    if self.loaded.is_none() {
                        return;
                    }
                }
                other => eprintln!("[roll] unknown script action {other:?}"),
            }
        }
    }
}
