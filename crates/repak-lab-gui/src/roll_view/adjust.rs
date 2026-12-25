//! The adjustment panel: sliders, grading, tone curve, copy and paste, neutral picker
//! (docs/design/gui.md §7.8).

use repak_lab::redeye::{self, Eye};
use repak_lab::roll::denoise;

use super::*;

impl RollUi {
    pub(super) fn adj_this_only(&self) -> bool {
        self.win.upgrade().is_none_or(|w| w.global::<RollState>().get_adj_this_only())
    }

    /// The settings the sliders show: the selected frame's ("This frame"), else the roll's.
    pub(super) fn panel_adjust(&self) -> Adjust {
        let Some(l) = &self.loaded else { return Adjust::NONE };
        match (self.adj_this_only(), l.selected) {
            (true, Some(i)) => Self::adjust_of(l, i),
            _ => l.roll_adjust,
        }
    }

    /// Slider values, the note under them and the button states.
    pub(super) fn publish_adjust(&self) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        let a = self.panel_adjust();
        let v = |k: usize| a.get(k) as f32;
        g.set_adj_brightness(v(0));
        g.set_adj_contrast(v(1));
        g.set_adj_highlights(v(2));
        g.set_adj_shadows(v(3));
        g.set_adj_red(v(4));
        g.set_adj_green(v(5));
        g.set_adj_blue(v(6));
        g.set_adj_saturation(v(7));
        g.set_adj_sharpness(v(8));
        g.set_adj_noise(v(20));
        let l = self.loaded.as_ref();
        let negative = l.is_none_or(|l| denoise::applies(&l.ctx.render));
        g.set_noise_available(negative);
        g.set_noise_note(
            match l {
                Some(_) if !negative => "Noise reduction works on negative film. Slides are shown as scanned.".to_string(),
                Some(l) if a.noise > 0 => match export::film_speed(&l.ctx.roll, &l.film) {
                    Some(iso) => format!("Set for ISO {iso} film. Thumbnails do not show it."),
                    None => "The film's speed is not known: set for ISO 400 film. Thumbnails do not show it.".into(),
                },
                _ => String::new(),
            }
            .into(),
        );
        // Colour grading: the zone shown, its tint, and which zones are tinted (a dot).
        let z = l.map_or(0, |l| l.zone);
        g.set_grade_zone(z as i32);
        g.set_grade_hue(a.grade.hue[z] as f32);
        g.set_grade_sat(a.grade.sat[z] as f32);
        g.set_grade_color(hue_colour(a.grade.hue[z]));
        g.set_grade_balance(a.grade.balance as f32);
        g.set_grade_blend(a.grade.blend as f32);
        let zones: Vec<SharedString> = ["Shadows", "Mids", "Highs", "All"]
            .iter()
            .zip(a.grade.sat)
            .map(|(n, s)| if s != 0 { format!("{n} \u{2022}").into() } else { (*n).into() })
            .collect();
        set_if_changed(&self.grade_zones, zones);
        // B&W: toning as a preset, its strength and the control that holds it; the grey's source.
        let (preset, control) = a.tone_preset();
        g.set_tone_preset(preset.map_or(-1, |i| i as i32));
        g.set_tone_control(control as i32);
        g.set_tone_strength(a.get(control) as f32);
        g.set_adj_grey_from(a.grey_from as i32);
        g.set_adj_can_paste(l.is_some_and(|l| l.clip.is_some()));
        g.set_adj_before(l.is_some_and(|l| l.before));
        g.set_adj_picking(l.is_some_and(|l| l.picking));
        self.publish_redeye();
        let note = match l {
            None => String::new(),
            Some(l) => {
                let own = l.entries.iter().filter(|e| e.bx.adjust.is_some()).count();
                if self.adj_this_only() {
                    match l.selected {
                        None => "Select a frame to adjust it.".into(),
                        Some(i) if l.entries[i].bx.adjust.is_some() => "This frame has its own settings.".into(),
                        Some(_) => "This frame uses the roll's settings; a change gives it its own.".into(),
                    }
                } else if own > 0 {
                    format!("A change applies to every frame ({own} with own settings keep their other values).")
                } else {
                    "A change applies to every frame.".into()
                }
            }
        };
        g.set_adj_note(note.into());
        self.publish_curve();
        self.publish_levels();
    }

    /// The tone-curve graph: the shown channel's curve, points, output table and readout, and
    /// the histogram of the selected frame's view behind it (docs/design/gui.md §7.9).
    pub(super) fn publish_curve(&self) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        let a = self.panel_adjust();
        let l = self.loaded.as_ref();
        let ch = l.map_or(0, |l| l.curve_ch);
        let drag = l.and_then(|l| l.curve_drag.as_ref()).filter(|d| d.ch == ch);
        let c = a.curves[ch];
        let mut path = String::with_capacity(4000);
        for i in 0..=200 {
            let x = i as f32 / 200.0;
            path.push_str(&format!("{} {:.1} {:.1} ", if i == 0 { "M" } else { "L" }, x * 1000.0, 1000.0 - c.eval(x) * 1000.0));
        }
        g.set_curve_path(path.into());
        let hist = l.and_then(|l| {
            let uid = l.entries.get(l.selected?)?.uid;
            l.hist.as_ref().filter(|(u, _)| *u == uid).map(|(_, h)| h.clone())
        });
        g.set_curve_hist(hist.map_or_else(|| "M 0 1000 L 1000 1000 Z".into(), |h| hist_path(&h.bins[ch]).into()));
        let pts = c.points();
        let active = drag.filter(|d| !d.off).map(|d| d.idx);
        let model: Vec<CurvePoint> =
            pts.iter().enumerate().map(|(i, p)| CurvePoint { x: p.0 as f32 / 255.0, y: p.1 as f32 / 255.0, active: Some(i) == active }).collect();
        set_if_changed(&self.curve_points, model);
        let lut: Vec<i32> = (0..256).map(|i| (c.eval(i as f32 / 255.0) * 255.0).round() as i32).collect();
        set_if_changed(&self.curve_lut, lut);
        g.set_curve_drag_text(
            match drag {
                Some(d) if d.off => "Let go to remove the point".into(),
                Some(d) => pts.get(d.idx).map(|p| format!("In {}   Out {}", p.0, p.1)).unwrap_or_default(),
                None => String::new(),
            }
            .into(),
        );
        // Channel colours: the curve, and its histogram behind it.
        let (line, fill) = match ch {
            1 => ((224, 112, 112), (224, 112, 112, 0x50)),
            2 => ((112, 192, 112), (112, 192, 112, 0x50)),
            3 => ((112, 144, 224), (112, 144, 224, 0x58)),
            _ => ((227, 227, 227), (255, 255, 255, 0x28)),
        };
        g.set_curve_color(slint::Color::from_rgb_u8(line.0, line.1, line.2));
        g.set_curve_hist_color(slint::Color::from_argb_u8(fill.3, fill.0, fill.1, fill.2));
        g.set_curve_channel(ch as i32);
        let names: Vec<SharedString> = ["RGB", "R", "G", "B"]
            .iter()
            .zip(a.curves)
            .map(|(n, c)| if c.is_identity() { (*n).into() } else { format!("{n} \u{2022}").into() })
            .collect();
        set_if_changed(&self.curve_channels, names);
        g.set_curve_edited(!c.is_identity());
    }

    /// Whether a change from the panel has frames to go to (a frame selected, or the whole roll).
    pub(super) fn can_adjust(&self) -> bool {
        self.loaded.as_ref().is_some_and(|l| l.selected.is_some() || !self.adj_this_only())
    }

    /// The graph was pressed at (fx, fy) (fractions, y up): grab the point there, or add one on
    /// the curve at that input (the image does not change until it is moved).
    pub(super) fn curve_press(&mut self, fx: f32, fy: f32) {
        if !self.can_adjust() {
            return;
        }
        let a = self.panel_adjust();
        let Some(l) = self.loaded.as_mut() else { return };
        let ch = l.curve_ch;
        let c = a.curves[ch];
        let (base, idx) = match c.nearest(fx * 255.0, fy * 255.0, CURVE_GRAB) {
            Some(i) => (c, i),
            None => {
                let x = (fx * 255.0).round().clamp(0.0, 255.0) as u8;
                let y = (c.eval(x as f32 / 255.0) * 255.0).round() as u8;
                match c.inserted(x, y) {
                    Some(v) => v,
                    None => return,
                }
            }
        };
        l.curve_drag = Some(CurveDrag { ch, base, idx, off: false });
        if base != c {
            self.adjust_change(move |a| a.curves[ch] = base, false);
        }
        self.publish_curve();
    }

    /// The grabbed point follows the pointer; well off the graph it is taken out.
    pub(super) fn curve_drag(&mut self, fx: f32, fy: f32) {
        let a = self.panel_adjust();
        let Some(d) = self.loaded.as_mut().and_then(|l| l.curve_drag.as_mut()) else { return };
        let interior = d.idx > 0 && d.idx + 1 < d.base.points().len();
        d.off = interior && !(-0.1..=1.1).contains(&fx) || interior && !(-0.1..=1.1).contains(&fy);
        let q = |v: f32| (v * 255.0).round().clamp(0.0, 255.0) as u8;
        let new = if d.off { d.base.removed(d.idx) } else { d.base.moved(d.idx, q(fx), q(fy)) };
        let ch = d.ch;
        if new != a.curves[ch] {
            self.adjust_change(move |a| a.curves[ch] = new, false);
        }
        self.publish_curve();
    }

    /// The pointer let go: the curve as it is now is final (thumbnails, edits.toml).
    pub(super) fn curve_release(&mut self) {
        let Some(d) = self.loaded.as_mut().and_then(|l| l.curve_drag.take()) else { return };
        let cur = self.panel_adjust().curves[d.ch];
        let ch = d.ch;
        self.adjust_change(move |a| a.curves[ch] = cur, true);
        self.publish_curve();
    }

    /// Double-click: a point goes; an end point goes back to the diagonal.
    pub(super) fn curve_double(&mut self, fx: f32, fy: f32) {
        if !self.can_adjust() {
            return;
        }
        let Some(ch) = self.loaded.as_ref().map(|l| l.curve_ch) else { return };
        let c = self.panel_adjust().curves[ch];
        let Some(i) = c.nearest(fx * 255.0, fy * 255.0, CURVE_GRAB) else { return };
        let pts = c.points();
        let new = if i == 0 || i + 1 == pts.len() { c.moved(i, pts[i].0, pts[i].0) } else { c.removed(i) };
        self.adjust_change(move |a| a.curves[ch] = new, true);
    }

    pub(super) fn curve_reset(&mut self) {
        let Some(ch) = self.loaded.as_ref().map(|l| l.curve_ch) else { return };
        self.adjust_change(move |a| a.curves[ch] = Curve::IDENTITY, true);
    }

    pub(super) fn curve_select(&mut self, ch: usize) {
        if let Some(l) = self.loaded.as_mut() {
            l.curve_ch = ch.min(3);
            l.curve_drag = None;
        }
        self.publish_curve();
    }

    /// A toning preset picked (`adjust::TONES`); it takes the place of the one there.
    pub(super) fn tone_pick(&mut self, i: usize) {
        self.adjust_change(|a| a.set_tone_preset(i), true);
    }

    pub(super) fn grade_select(&mut self, z: usize) {
        if let Some(l) = self.loaded.as_mut() {
            l.zone = z.min(3);
        }
        self.publish_adjust();
    }

    /// Settings `f` changed for the frames they apply to: the view follows at once, thumbnails and
    /// the saved file when `done` (the slider was let go, or a button).
    pub(super) fn adjust_change(&mut self, f: impl Fn(&mut Adjust), done: bool) {
        let this_only = self.adj_this_only();
        let epoch = self.epoch;
        let Some(l) = self.loaded.as_mut() else { return };
        let idx: Vec<usize> = match (this_only, l.selected) {
            (true, Some(i)) => {
                let mut a = Self::adjust_of(l, i);
                f(&mut a);
                l.entries[i].bx.adjust = Some(a);
                vec![i]
            }
            (true, None) => return,
            (false, _) => {
                f(&mut l.roll_adjust);
                for e in &mut l.entries {
                    if let Some(a) = e.bx.adjust.as_mut() {
                        f(a);
                    }
                }
                (0..l.entries.len()).collect()
            }
        };
        // A frame whose own settings equal the roll's goes back to the roll's.
        let roll = l.roll_adjust;
        for e in &mut l.entries {
            if e.bx.adjust == Some(roll) {
                e.bx.adjust = None;
            }
        }
        for &i in &idx {
            l.entries[i].aepoch += 1;
            if done {
                Self::queue(l, epoch, i, Level::Thumb);
            }
        }
        self.queue_view();
        if done {
            self.mark_dirty();
            self.publish_adjust();
            self.refresh_all();
        }
    }

    /// One slider moved (`done`: let go).
    pub(super) fn set_adjust(&mut self, k: usize, v: f32, done: bool) {
        let v = v.round() as i16;
        if !done && self.panel_adjust().get(k) == v {
            return;
        }
        self.adjust_change(
            |a| {
                a.set(k, v);
                // One toning at a time, also on a frame of its own when the whole roll's moves.
                match k {
                    16 if v > 0 => (a.tone_warm, a.tone_sepia) = (0, 0),
                    21 if v > 0 => (a.tone_sepia, a.grade.sat[3]) = (0, 0),
                    22 if v > 0 => (a.tone_warm, a.grade.sat[3]) = (0, 0),
                    _ => {}
                }
            },
            done,
        );
        // A grading hue moved: the saturation slider's track follows at once.
        if !done
            && (9..=16).contains(&k)
            && let Some(w) = self.win.upgrade()
        {
            let z = self.loaded.as_ref().map_or(0, |l| l.zone);
            w.global::<RollState>().set_grade_color(hue_colour(self.panel_adjust().grade.hue[z]));
        }
    }

    pub(super) fn adjust_reset_all(&mut self) {
        self.adjust_change(|a| *a = Adjust::NONE, true);
    }

    pub(super) fn adjust_copy(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        if let Some(i) = l.selected {
            l.clip = Some(Self::adjust_of(l, i));
            self.status = "Adjustments copied.".into();
        }
        self.publish_adjust();
        self.publish_flags();
    }

    /// Paste: with several frames marked in the contact sheet, the copied settings become each
    /// one's own (whatever "Apply to" says); else as any other change.
    pub(super) fn adjust_paste(&mut self) {
        let Some(c) = self.loaded.as_ref().and_then(|l| l.clip) else { return };
        let epoch = self.epoch;
        if let Some(l) = self.loaded.as_mut()
            && l.marked.len() > 1
        {
            let idx = Self::marked_positions(l);
            for &i in &idx {
                l.entries[i].bx.adjust = if c == l.roll_adjust { None } else { Some(c) };
                l.entries[i].aepoch += 1;
                Self::queue(l, epoch, i, Level::Thumb);
            }
            self.status = format!("Adjustments pasted to {} frames.", idx.len());
            self.queue_view();
            self.mark_dirty();
            self.publish_adjust();
            self.refresh_all();
            return;
        }
        self.adjust_change(|a| *a = c, true);
    }

    pub fn set_before(&mut self, on: bool) {
        if let Some(l) = self.loaded.as_mut() {
            l.before = on;
            l.view = None;
        }
        self.queue_view();
        self.publish_adjust();
    }

    pub(super) fn set_picking(&mut self, on: bool) {
        if let Some(l) = self.loaded.as_mut() {
            l.picking = on && l.selected.is_some();
            if let Some(v) = l.levels.as_mut() {
                v.pick = None;
            }
            if l.picking {
                l.redeye = false;
                self.status = "Click something in the frame that should be grey or white.".into();
            }
        }
        self.publish_adjust();
        self.publish_flags();
    }

    /// The neutral picker: (fx, fy) is a point of the shown frame (fractions of its width and
    /// height); the colour keys are set so that it comes out grey.
    pub(super) fn pick_neutral(&mut self, fx: f32, fy: f32) {
        let base = self.panel_adjust();
        let Some(l) = self.loaded.as_mut() else { return };
        l.picking = false;
        let grey = Self::is_bw(l);
        let level_pick = l.levels.as_mut().and_then(|v| v.pick.take());
        let Some(i) = l.selected else { return };
        if !(0.0..=1.0).contains(&fx) || !(0.0..=1.0).contains(&fy) {
            self.publish_adjust();
            return;
        }
        let b = l.entries[i].bx;
        let (sx, sy) = Self::orient_of(l, i).source_frac(fx as f64, fy as f64);
        let line = b.first_line + ((sx * b.lines() as f64) as usize).min(b.lines() - 1);
        let px = b.first_px + ((sy * b.pixels() as f64) as usize).min(b.pixels() - 1);
        let ctx = l.ctx.clone();
        let kodak = if Self::want_kodak(l) { Self::balance_for(l, i) } else { None };
        // The keys must be found in the rendering shown: not while Kodak colour is on its way.
        if Self::want_kodak(l) && kodak.is_none() && b.include && l.bal_err.is_none() {
            self.status = "Kodak colour is still being prepared; pick again in a moment.".into();
            self.publish_adjust();
            self.publish_flags();
            return;
        }
        let (p, dom) = match (&kodak, &ctx.kd) {
            (Some((_, bal)), Some(kd)) => (kd.sample(&ctx.roll, &ctx.render, bal, &b, line, px), kd.adjust_domain()),
            _ => (export::sample_plain(&ctx.roll, &ctx.render, &b, line, px), Domain::plain(&ctx.render)),
        };
        match (p, level_pick) {
            (Ok(p), Some(kind)) => {
                let n = base.levels_pick(kind, p, &dom, grey);
                self.status = "Levels set from the picked point.".into();
                self.adjust_change(move |a| a.levels = n.levels, true);
            }
            (Ok(p), None) => {
                let n = base.neutral_at(p, &dom);
                eprintln!("[adjust] neutral picked at line {line} px {px}: values {p:?} -> keys {} {} {}", n.red, n.green, n.blue);
                self.status = "Colour set from the picked point.".into();
                self.adjust_change(|a| (a.red, a.green, a.blue) = (n.red, n.green, n.blue), true);
            }
            (Err(e), _) => {
                self.status = format!("Could not pick the colour: {e}");
                self.publish_adjust();
            }
        }
        self.publish_flags();
    }

    /// The red-eye tool's state, how many eyes the selected frame has, and their markers on the
    /// shown frame (centre and radius as fractions of its width and height).
    fn publish_redeye(&self) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        let l = self.loaded.as_ref();
        let sel = l.and_then(|l| Some((l, l.selected?)));
        g.set_redeye_armed(l.is_some_and(|l| l.redeye));
        g.set_redeye_count(sel.map_or(0, |(l, i)| l.entries[i].bx.red_eyes.len() as i32));
        let marks: Vec<EyeMark> = sel.map_or_else(Vec::new, |(l, i)| {
            let b = l.entries[i].bx;
            let o = Self::orient_of(l, i);
            let (lines, pixels) = (b.lines() as f64, b.pixels() as f64);
            // Shown width and height in strip pixels.
            let (sw, sh) = if o.quarter_turns % 2 == 1 { (pixels, lines) } else { (lines, pixels) };
            b.red_eyes
                .as_slice()
                .iter()
                .map(|e| {
                    let (x, y) = o.shown_frac((e.line as f64 - b.first_line as f64 + 0.5) / lines, (e.px as f64 - b.first_px as f64 + 0.5) / pixels);
                    EyeMark { x: x as f32, y: y as f32, rx: (e.r as f64 / sw) as f32, ry: (e.r as f64 / sh) as f32 }
                })
                .collect()
        });
        set_if_changed(&self.eye_marks, marks);
    }

    /// Arms or disarms the red-eye tool (a frame must be selected).
    pub(super) fn set_redeye(&mut self, on: bool) {
        if let Some(l) = self.loaded.as_mut() {
            l.redeye = on && l.selected.is_some();
            if l.redeye {
                l.picking = false;
                self.status = "Click the red pupil of an eye; click a marked eye to undo it. Esc when done.".into();
            }
        }
        self.publish_adjust();
        self.publish_flags();
    }

    /// A click on the shown frame with the red-eye tool, at (fx, fy) (fractions of its width and
    /// height): on a marked eye it takes that eye out; else the red pupil there is found in the
    /// view shown and kept in the frame's edits.
    pub(super) fn redeye_at(&mut self, fx: f32, fy: f32) {
        let Some(l) = self.loaded.as_mut() else { return };
        let Some(i) = l.selected.filter(|_| l.redeye) else { return };
        if !(0.0..=1.0).contains(&fx) || !(0.0..=1.0).contains(&fy) {
            return;
        }
        let b = l.entries[i].bx;
        let o = Self::orient_of(l, i);
        let (sx, sy) = o.source_frac(fx as f64, fy as f64);
        let (cl, cp) = (b.first_line as f64 + sx * b.lines() as f64, b.first_px as f64 + sy * b.pixels() as f64);
        // A click inside a marker takes that eye out (the nearest, if markers overlap).
        let d = |e: &Eye| ((e.line as f64 + 0.5 - cl).powi(2) + (e.px as f64 + 0.5 - cp).powi(2)).sqrt();
        let hit = b.red_eyes.as_slice().iter().enumerate().filter(|(_, e)| d(e) <= e.r.max(4) as f64).min_by(|a, b| d(a.1).total_cmp(&d(b.1)));
        if let Some((k, _)) = hit {
            l.entries[i].bx.red_eyes.remove(k);
            self.status = "Red-eye fix taken out.".into();
            self.eyes_changed(i);
            return;
        }
        if b.red_eyes.len() == repak_lab::redeye::MAX_EYES {
            self.status = format!("This frame already has {} eyes fixed.", repak_lab::redeye::MAX_EYES);
            self.publish_flags();
            return;
        }
        let shown = l.view.as_ref().filter(|v| v.0 == l.entries[i].uid).and_then(|v| v.2.to_rgb8());
        let Some(buf) = shown else {
            self.status = "The frame is still being drawn; click again in a moment.".into();
            self.publish_flags();
            return;
        };
        let (w, h) = (buf.width() as usize, buf.height() as usize);
        let (cx, cy) = (fx as f64 * w as f64 - 0.5, fy as f64 * h as f64 - 0.5);
        match redeye::find(buf.as_bytes(), w, h, cx, cy, redeye::search_radius(w, h)) {
            Some(s) => {
                let (ex, ey) = o.source_frac((s.x + 0.5) / w as f64, (s.y + 0.5) / h as f64);
                let uw = if o.quarter_turns % 2 == 1 { h } else { w };
                let eye = Eye {
                    line: (b.first_line + ((ex * b.lines() as f64) as usize).min(b.lines() - 1)) as u32,
                    px: (b.first_px + ((ey * b.pixels() as f64) as usize).min(b.pixels() - 1)) as u32,
                    r: (s.r * b.lines() as f64 / uw as f64).round().max(1.0) as u32,
                };
                eprintln!("[redeye] frame {}: eye at line {} px {} radius {}", i + 1, eye.line, eye.px, eye.r);
                l.entries[i].bx.red_eyes.push(eye);
                self.status = "Red eye fixed.".into();
                self.eyes_changed(i);
            }
            None => {
                self.status = "No red eye found here.".into();
                self.publish_flags();
            }
        }
    }

    /// "Clear red-eye": every eye of the selected frame taken out.
    pub(super) fn redeye_clear(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        let Some(i) = l.selected.filter(|&i| !l.entries[i].bx.red_eyes.is_empty()) else { return };
        l.entries[i].bx.red_eyes = RedEyes::default();
        self.status = "Red-eye fixes taken out of this frame.".into();
        self.eyes_changed(i);
    }

    /// Frame `i`'s eyes changed: its view and thumbnail are made again (the frame's prepared
    /// image is kept: the fix comes after the adjustments), and the roll needs saving.
    fn eyes_changed(&mut self, i: usize) {
        let epoch = self.epoch;
        if let Some(l) = self.loaded.as_mut() {
            l.entries[i].aepoch += 1;
            Self::queue(l, epoch, i, Level::Thumb);
        }
        self.queue_view();
        self.mark_dirty();
        self.publish_adjust();
        self.publish_flags();
        self.refresh_all();
    }
}

/// How near (curve grid units, 0..255) a press must be to grab a curve point.
const CURVE_GRAB: f32 = 10.0;

/// A grading hue as a display colour (the saturation slider's track end).
fn hue_colour(hue: i16) -> slint::Color {
    let h = (hue.rem_euclid(360) as f32) / 60.0;
    let (s, v) = (0.55f32, 0.8f32);
    let c = v * s;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = v - c;
    let u = |f: f32| ((f + m) * 255.0).round() as u8;
    slint::Color::from_rgb_u8(u(r), u(g), u(b))
}

/// A histogram as a filled path in the graph's 1000 x 1000 box (y down), scaled to its highest
/// bin apart from the two end bins (clipped tones pile up there and would flatten the rest).
pub(super) fn hist_path(bins: &[u32; HIST_BINS]) -> String {
    let top = bins[1..HIST_BINS - 1].iter().copied().max().unwrap_or(0).max(1) as f32;
    let mut s = String::with_capacity(HIST_BINS * 24);
    s.push_str("M 0 1000 ");
    for (i, &b) in bins.iter().enumerate() {
        let h = (b as f32 / top).min(1.0) * 950.0;
        let (x0, x1) = (i as f32 * 1000.0 / HIST_BINS as f32, (i + 1) as f32 * 1000.0 / HIST_BINS as f32);
        s.push_str(&format!("L {x0:.1} {:.1} L {x1:.1} {:.1} ", 1000.0 - h, 1000.0 - h));
    }
    s.push_str("L 1000 1000 Z");
    s
}
