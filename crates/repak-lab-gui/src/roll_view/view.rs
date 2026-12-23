//! What the Roll screen shows: flags and rows published to the window, the render queue, the
//! frame view and the roll balance.

use super::*;

impl RollUi {
    /// A B&W roll (B&W or B&W C41): grey rendering, the B&W adjustment panel.
    pub(super) fn is_bw(l: &Loaded) -> bool {
        l.ctx.render.path == ColourPath::Grey
    }

    /// The status line and the opening progress only (the roll timer while a roll opens).
    pub(super) fn publish_progress(&self) {
        if let Some(win) = self.win.upgrade() {
            Self::progress_to(&win.global::<RollState>(), self);
        }
    }

    pub(super) fn progress_to(g: &RollState<'_>, ui: &RollUi) {
        g.set_status(ui.status.clone().into());
        let progress = match ui.opening {
            Some(_) => {
                let t = ui.total.load(Ordering::Relaxed).max(1);
                (ui.done.load(Ordering::Relaxed) as f32 / t as f32).min(1.0)
            }
            None => -1.0,
        };
        g.set_progress(progress);
    }

    pub(super) fn publish_flags(&self) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        let l = self.loaded.as_ref();
        g.set_has_roll(l.is_some());
        g.set_has_selection(l.is_some_and(|l| l.selected.is_some()));
        g.set_kodak_available(l.is_some_and(|l| l.ctx.kd.is_some()));
        g.set_is_bw(l.is_some_and(Self::is_bw));
        g.set_kodak_on(l.is_some_and(Self::want_kodak));
        g.set_kodak_note(l.map_or_else(String::new, Self::kodak_note).into());
        g.set_is_slide(l.is_some_and(Self::is_slide));
        g.set_slide_auto(l.is_some_and(|l| l.slide_auto));
        g.set_kodak_tone(l.is_some_and(|l| l.kodak_tone));
        g.set_ir_available(l.is_some_and(|l| l.ctx.ir.is_some()));
        g.set_ir_on(l.is_some_and(|l| l.ir_on));
        g.set_ir_note(
            match l {
                Some(l) if l.ctx.ir.is_some() => {
                    if l.ir_on {
                        "Dust and scratches seen in the infrared scan are filled in, on screen and in exported files. The scan files are not changed."
                    } else {
                        "Off: frames are shown and exported as scanned."
                    }
                }
                Some(l) if l.ctx.ir_err.is_some() => "This roll has an infrared scan, but it cannot be read, so dust removal is not available.",
                _ => "",
            }
            .into(),
        );
        let film = l.map_or_else(Default::default, Self::film_panel);
        g.set_film_name(film.name.into());
        g.set_film_iso(film.iso.into());
        let default = self.default_panel();
        g.set_film_tag(if default.in_use { format!("{} \u{b7} Film default", film.tag) } else { film.tag.to_string() }.into());
        g.set_film_can_save_default(default.can_save);
        g.set_film_has_default(default.can_remove);
        g.set_film_can_use_default(default.can_use);
        g.set_film_use_default_note(
            match default.own_frames {
                0 => String::new(),
                1 => "1 frame with its own adjustments keeps them.".into(),
                n => format!("{n} frames with their own adjustments keep them."),
            }
            .into(),
        );
        g.set_film_default_frame(default.frame);
        g.set_has_film(film.has_film);
        g.set_film_can_use_detected(film.use_detected);
        g.set_film_note(film.note.into());
        Self::progress_to(&g, self);
        if let Some(l) = l {
            let (w, h) = (l.cols as f32 * OV_SCALE, l.rows as f32 * OV_SCALE);
            g.set_ov_width(w);
            g.set_ov_height(h);
            let n = l.entries.len();
            // The panel's head: when the roll was scanned, then its facts in mono capitals.
            g.set_roll_title(crate::recent::date_label(&l.dir).into());
            let film = export::film_meta(&l.ctx.roll, &l.film).map(|(f, iso)| crate::films::dotted(&f, iso) + "\n");
            g.set_roll_facts(
                format!(
                    "{}{} \u{b7} {n} FRAME{} \u{b7} {} USED",
                    film.unwrap_or_default(),
                    l.ctx.roll.mode.res.name(),
                    if n == 1 { "" } else { "S" },
                    l.entries.iter().filter(|e| e.bx.include).count(),
                )
                .to_uppercase()
                .into(),
            );
            g.set_info(
                format!("Format: {}\n{}\nRoll: {}", l.formats, l.note, orient_text(l.roll_orient, l.ctx.standard()))
                    .trim()
                    .replace("\n\n", "\n")
                    .into(),
            );
            g.set_format_current(match l.format {
                Choice::Auto => 0,
                Choice::Force(Kind::Full) => 1,
                Choice::Force(Kind::Half) => 2,
                Choice::Force(Kind::XPan) => 3,
            });
            g.set_even_light(l.even_light);
            g.set_even_light_note(
                match (&l.ctx.roll.flat, l.even_light) {
                    (_, false) => "Off: plain colour shows the scan's own light correction.",
                    (Some(_), true) => "Plain colour: the light falloff towards the film edges is evened out.",
                    (None, true) => "Nothing to even out on this roll (not colour negative, or too little clear film between frames).",
                }
                .into(),
            );
            g.set_order_mode(match l.order {
                Order::Film => 0,
                Order::Reversed => 1,
                Order::Manual => 2,
                Order::Scanned => 3,
            });
            g.set_marked_count(l.marked.len() as i32);
            g.set_used_count(l.entries.iter().filter(|e| e.bx.include).count() as i32);
            g.set_selected_index(l.selected.map_or(-1, |i| i as i32));
        } else {
            g.set_info("".into());
            g.set_marked_count(0);
            g.set_used_count(0);
        }
    }

    pub(super) fn box_item(l: &Loaded, i: usize) -> BoxItem {
        let e = &l.entries[i];
        let s = OV_SCALE / l.bin as f32;
        let ax = Self::axis(l);
        let (x, w) = ax.span(&e.bx);
        let (y, h) = ax.span_px(&e.bx);
        BoxItem {
            x: x as f32 * s,
            y: y as f32 * s,
            w: w as f32 * s,
            h: h as f32 * s,
            selected: l.selected == Some(i),
            include: e.bx.include,
            label: format!("{}{}", i + 1, if e.bx.origin == Origin::User { "+" } else { "" }).into(),
        }
    }

    /// Kodak's film frame label of box `i`, if the scan read DX codes.
    pub(super) fn film_of(l: &Loaded, i: usize) -> Option<String> {
        l.ctx.dx.as_ref()?;
        l.film_labels().get(i).cloned()
    }

    /// The film labels for the frame rows, when the scan read DX codes.
    pub(super) fn row_films(l: &Loaded) -> Option<Rc<Vec<String>>> {
        l.ctx.dx.as_ref().map(|_| l.film_labels())
    }

    pub(super) fn frame_item(l: &Loaded, i: usize, film: Option<&String>) -> FrameItem {
        let e = &l.entries[i];
        let thumb = match (Self::want_kodak(l), &e.thumb_k) {
            (true, Some((_, k))) => Some(k.clone()),
            _ => e.thumb_p.clone(),
        };
        // DX_ERROR (a frame the DX list gives no number) counts as no film number in the sheet.
        let film = film.filter(|f| f.as_str() != repak_lab::dxframes::NO_DX);
        // The contact sheet's label: the film frame number, else the place in the shown order
        // (the NN of its file name frame_NN).
        let sheet = match film {
            Some(f) => f.clone(),
            None => format!("#{}", i + 1),
        };
        FrameItem {
            has_thumb: thumb.is_some(),
            thumb: thumb.unwrap_or_default(),
            selected: l.selected == Some(i),
            include: e.bx.include,
            marked: l.marked.contains(&e.uid),
            film: sheet.into(),
            own: e.bx.adjust.is_some() || e.bx.orient.is_some(),
        }
    }

    /// Box and frame-list rows (in place when the count is unchanged, so no element a click is
    /// running in gets replaced).
    pub(super) fn refresh_rows(&self) {
        let Some(l) = &self.loaded else { return };
        let n = l.entries.len();
        let bi: Vec<BoxItem> = (0..n).map(|i| Self::box_item(l, i)).collect();
        let films = Self::row_films(l);
        let fi: Vec<FrameItem> = (0..n).map(|i| Self::frame_item(l, i, films.as_ref().and_then(|f| f.get(i)))).collect();
        use slint::Model;
        if self.boxes.row_count() == n {
            for (i, b) in bi.into_iter().enumerate() {
                self.boxes.set_row_data(i, b);
            }
        } else {
            self.boxes.set_vec(bi);
        }
        if self.frames.row_count() == n {
            for (i, f) in fi.into_iter().enumerate() {
                self.frames.set_row_data(i, f);
            }
        } else {
            self.frames.set_vec(fi);
        }
    }

    /// Frame-list row `i` only (a new thumbnail), else all rows when the count changed.
    pub(super) fn refresh_row(&self, i: usize) {
        let Some(l) = &self.loaded else { return };
        use slint::Model;
        if self.frames.row_count() != l.entries.len() || i >= l.entries.len() {
            return self.refresh_rows();
        }
        let films = Self::row_films(l);
        self.frames.set_row_data(i, Self::frame_item(l, i, films.as_ref().and_then(|f| f.get(i))));
    }

    pub(super) fn refresh_all(&self) {
        self.refresh_rows();
        self.publish_flags();
    }

    /// The orientation entry `i` is shown and exported with: its own, else the roll's (turned
    /// 180 degrees on a cut strip read against the roll's direction).
    pub(super) fn orient_of(l: &Loaded, i: usize) -> Orient {
        let b = &l.entries[i].bx;
        b.orient.unwrap_or_else(|| l.ctx.roll.dirs.default_orient(b, l.roll_orient))
    }

    /// Kodak's rendering is chosen and possible for this roll.
    pub(super) fn want_kodak(l: &Loaded) -> bool {
        l.kodak_on && l.ctx.kd.is_some()
    }

    /// The roll balance, if frame `i` is part of it (frames not marked Use are not).
    pub(super) fn balance_for(l: &Loaded, i: usize) -> Option<(u64, Arc<Bal>)> {
        let (g, b) = l.bal.as_ref()?;
        b.covers(&l.entries[i].bx).then(|| (*g, b.clone()))
    }

    /// A slide roll that can be shown in Kodak's slide colour.
    pub(super) fn is_slide(l: &Loaded) -> bool {
        l.ctx.kd.as_ref().is_some_and(|k| k.is_slide())
    }

    /// One line for the Rendering section.
    pub(super) fn kodak_note(l: &Loaded) -> String {
        if Self::is_slide(l) {
            return if l.kodak_on {
                "Kodak's slide colour. It has not been checked on real slides yet, so judge it by eye.".into()
            } else {
                "Plain shows the light that came through the slide, without Kodak's slide colour.".into()
            };
        }
        if l.ctx.kd.is_none() {
            return match &l.ctx.kd_err {
                Some(e) => format!("Kodak colour is not available: {e}"),
                None => "Kodak colour is for colour film; this roll is shown plain.".into(),
            };
        }
        if let Some(e) = &l.bal_err {
            return format!("Kodak colour failed, showing plain: {e}");
        }
        match &l.bal {
            None if l.entries.iter().any(|e| e.bx.include) => "Preparing Kodak colour for the roll...".into(),
            None => "Mark at least one frame Use for Kodak colour.".into(),
            Some((g, _)) if *g < l.bal_gen => "Updating Kodak colour for the roll...".into(),
            Some(_) => "Kodak colour is balanced over the frames marked Use.".into(),
        }
    }

    /// The adjustments frame `i` is shown and exported with.
    pub(super) fn adjust_of(l: &Loaded, i: usize) -> Adjust {
        l.entries[i].bx.adjust.unwrap_or(l.roll_adjust)
    }

    /// What a render of frame `i` at `level` applies: the frame's adjustments, none for the view
    /// while "before" is on (thumbnails always show the adjusted frame).
    pub(super) fn shown_adjust(l: &Loaded, i: usize, level: Level) -> Adjust {
        if l.before && level != Level::Thumb { Adjust::NONE } else { Self::adjust_of(l, i) }
    }

    pub(super) fn queue(l: &mut Loaded, epoch: u64, i: usize, level: Level) {
        l.seq += 1;
        let kodak = if Self::want_kodak(l) { Self::balance_for(l, i) } else { None };
        let adjust = Self::shown_adjust(l, i, level);
        let e = &l.entries[i];
        // Thumbnails: those on screen in the contact sheet first (in sheet order), then the rest.
        let (prio, seq) = match (level, &l.on_screen) {
            (Level::Thumb, Some(v)) => v.iter().position(|&u| u == e.uid).map_or((2, i as u64), |k| (1, k as u64)),
            (Level::Thumb, None) => (1, i as u64),
            _ => (0, l.seq),
        };
        l.pool.push(Job {
            iso: if adjust.noise > 0 { export::film_speed(&l.ctx.roll, &l.film) } else { None },
            adjust,
            aepoch: e.aepoch,
            kodak,
            prio,
            seq,
            epoch,
            uid: e.uid,
            bepoch: e.epoch,
            level,
            bx: e.bx,
            orient: Self::orient_of(l, i),
            ctx: l.ctx.clone(),
            ir: Self::want_ir(l),
        });
    }

    /// Dust removal is chosen and possible for this roll.
    pub(super) fn want_ir(l: &Loaded) -> bool {
        l.ir_on && l.ctx.ir.is_some()
    }

    /// Dust removal turned on or off: saved with the roll, every frame made again (the cleaned
    /// pixels stay cached per frame, so turning it back on is quick).
    pub fn set_ir(&mut self, on: bool) {
        let Some(l) = self.loaded.as_mut() else { return };
        if l.ir_on == on {
            return;
        }
        l.ir_on = on;
        l.view = None;
        let all: Vec<usize> = (0..l.entries.len()).collect();
        self.mark_dirty();
        self.touched(&all);
        self.refresh_all();
    }

    pub(super) fn queue_view(&mut self) {
        let epoch = self.epoch;
        let Some(l) = self.loaded.as_mut() else { return };
        if let Some(i) = l.selected {
            let level = if l.zoom_full { Level::Full } else { Level::Screen };
            // A screen-size view already made for this box, orientation and balance is shown at once.
            if level == Level::Screen {
                let bgen = if Self::want_kodak(l) { Self::balance_for(l, i).map_or(0, |b| b.0) } else { 0 };
                let adj = Self::shown_adjust(l, i, level);
                let e = &l.entries[i];
                let eyes = e.bx.red_eyes;
                if let Some(c) = l.cache.iter().find(|c| c.uid == e.uid && c.bepoch == e.epoch && c.bgen == bgen && c.adj == adj && c.eyes == eyes) {
                    let (img, hist) = (c.img.clone(), c.hist.clone());
                    l.entries[i].shown_aepoch = l.entries[i].aepoch;
                    self.show_view(i, level, bgen, adj, eyes, img, hist);
                    return;
                }
            }
            Self::queue(l, epoch, i, level);
        }
    }

    /// Shows a finished view of frame `i` in the main frame.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn show_view(&mut self, i: usize, level: Level, bgen: u64, adj: Adjust, eyes: RedEyes, img: Image, hist: Option<Arc<Histogram>>) {
        let Some(l) = self.loaded.as_mut() else { return };
        let e = &l.entries[i];
        let (uid, bepoch) = (e.uid, e.epoch);
        if let Some(h) = &hist {
            l.hist = Some((uid, h.clone()));
        }
        if level == Level::Screen {
            l.cache.retain(|c| !(c.uid == uid && c.bepoch == bepoch && c.bgen == bgen && c.adj == adj && c.eyes == eyes));
            l.cache.push(Cached { uid, bepoch, bgen, adj, eyes, img: img.clone(), hist: hist.clone() });
            if l.cache.len() > 6 {
                l.cache.remove(0);
            }
        }
        // Full-size pixel dimensions as the frame is shown (after rotation).
        let size = img.size();
        let k = level.scale() as u32;
        let how = if bgen != 0 {
            "Kodak colour"
        } else if Self::want_kodak(l) && l.entries[i].bx.include && l.bal_err.is_none() {
            "plain for now, Kodak colour in progress"
        } else {
            "plain colour"
        };
        let note = format!(
            "Frame {} of {}{}  \u{b7}  {} x {} pixels  \u{b7}  {}  \u{b7}  {how}{}",
            i + 1,
            l.entries.len(),
            Self::film_of(l, i).map(|f| format!(" (film {f})")).unwrap_or_default(),
            size.width * k,
            size.height * k,
            orient_text(Self::orient_of(l, i), l.ctx.roll.dirs.default_orient(&l.entries[i].bx, l.ctx.standard())),
            if Self::want_ir(l) { ", dust removed (IR)" } else { "" }
        ) + if l.before && level != Level::Thumb && !Self::adjust_of(l, i).is_none() {
            "  \u{b7}  before adjustments"
        } else if !adj.is_none() {
            "  \u{b7}  adjusted"
        } else {
            ""
        };
        l.view = Some((uid, level, img.clone()));
        if let Some(win) = self.win.upgrade() {
            let g = win.global::<RollState>();
            g.set_view_image(img);
            // Full-resolution pixels per image pixel, so the zoom shows true percentages.
            g.set_view_scale(k as f32);
            g.set_view_ready(true);
            g.set_view_note(note.into());
        }
        if hist.is_some() {
            self.publish_curve();
        }
    }

    /// A box or its orientation changed: new epoch, new thumbnail, new view.
    pub(super) fn touched(&mut self, idx: &[usize]) {
        let epoch = self.epoch;
        if let Some(l) = self.loaded.as_mut() {
            for &i in idx {
                l.entries[i].epoch += 1;
                l.entries[i].thumb_p = None;
                l.entries[i].thumb_k = None;
                Self::queue(l, epoch, i, Level::Thumb);
            }
        }
        self.queue_view();
    }

    /// The frames marked Use, or their geometry, changed: the roll balance is made again after a
    /// quiet moment (only the changed frames' statistics are recomputed).
    pub(super) fn geometry_changed(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        // Slides have no roll balance: every frame stands alone.
        if l.ctx.kd.is_none() || Self::is_slide(l) {
            return;
        }
        l.bal_gen += 1;
        l.bal_err = None;
        l.bal_due = Some(Instant::now() + BALANCE_DEBOUNCE);
    }

    /// Timer tick: starts the balance thread when due.
    pub(super) fn poll_balance(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        let Some(kd) = l.ctx.kd.clone() else { return };
        if kd.is_slide() || l.bal_busy || l.bal_due.is_none_or(|t| Instant::now() < t) {
            return;
        }
        l.bal_due = None;
        if l.bal_gen <= l.bal_tried {
            return;
        }
        let boxes: Vec<FrameBox> = l.entries.iter().filter(|e| e.bx.include).map(|e| e.bx).collect();
        l.bal_tried = l.bal_gen;
        if boxes.is_empty() {
            l.bal = None;
            // The Rendering note changes ("Mark at least one frame Use").
            self.publish_flags();
            return;
        }
        l.bal_busy = true;
        let dx = kd.resolve(&l.film).0;
        let (ctx, tx, epoch, bgen, tone) = (l.ctx.clone(), self.tx.clone(), self.epoch, l.bal_gen, l.kodak_tone);
        std::thread::spawn(move || {
            let t0 = Instant::now();
            let result = kd.balance(&ctx.roll, &ctx.render, &boxes, dx, tone).map(Arc::new);
            eprintln!("[roll] Kodak roll balance over {} frames in {:.1} s", boxes.len(), t0.elapsed().as_secs_f32());
            let _ = tx.send(Msg::Balance { epoch, bgen, result });
        });
    }

    /// Everything on screen is made again in the current rendering (thumbnails missing in it, and
    /// the view first).
    pub(super) fn requeue_all(&mut self) {
        let epoch = self.epoch;
        if let Some(l) = self.loaded.as_mut() {
            for i in 0..l.entries.len() {
                let have = if Self::want_kodak(l) && Self::balance_for(l, i).is_some() {
                    l.entries[i].thumb_k.as_ref().is_some_and(|k| Some(k.0) == l.bal.as_ref().map(|b| b.0))
                } else {
                    l.entries[i].thumb_p.is_some()
                };
                if !have {
                    Self::queue(l, epoch, i, Level::Thumb);
                }
            }
        }
        self.queue_view();
        self.refresh_all();
    }

    /// Kodak or plain colour on screen. On slides the choice is the roll's: saved with its edits,
    /// and what the export dialog starts from.
    pub fn set_kodak(&mut self, on: bool) {
        let mut saved = false;
        if let Some(l) = self.loaded.as_mut() {
            saved = Self::is_slide(l) && l.kodak_on != on;
            l.kodak_on = on;
            l.view = None;
        }
        if saved {
            self.mark_dirty();
            if let Some(w) = self.win.upgrade() {
                w.global::<RollState>().set_export_plain8(!on);
            }
            self.export_refresh();
        }
        self.requeue_all();
    }

    /// Slides in Kodak's colour: Kodak's automatic brightness on or off, for every frame.
    pub fn set_slide_auto(&mut self, on: bool) {
        let Some(l) = self.loaded.as_mut() else { return };
        if !Self::is_slide(l) || l.slide_auto == on {
            return;
        }
        l.slide_auto = on;
        l.bal_gen += 1;
        l.bal = Some((l.bal_gen, Arc::new(Bal::Slide { auto: on })));
        l.view = None;
        self.mark_dirty();
        self.requeue_all();
    }

    /// Colour negative in Kodak's colour: Kodak's automatic tone (its Premium look) on or off,
    /// for every frame. The roll balance stays; only the frames are made again.
    pub fn set_kodak_tone(&mut self, on: bool) {
        let Some(l) = self.loaded.as_mut() else { return };
        if Self::is_slide(l) || l.kodak_tone == on {
            return;
        }
        l.kodak_tone = on;
        // A new generation for the frames made with it; a balance already due stays due.
        if let Some((_, b)) = l.bal.take() {
            let caught_up = l.bal_tried == l.bal_gen;
            l.bal_gen += 1;
            if caught_up {
                l.bal_tried = l.bal_gen;
            }
            l.bal = Some((l.bal_gen, Arc::new(b.with_tone(on))));
        }
        l.view = None;
        self.mark_dirty();
        self.requeue_all();
    }

    /// The export dialog's Kodak / Plain for the roll just opened: a slide roll's own choice;
    /// the user's for other rolls comes back after it.
    pub(super) fn export_colour_for_roll(&mut self) {
        let (Some(l), Some(w)) = (&self.loaded, self.win.upgrade()) else { return };
        let g = w.global::<RollState>();
        if Self::is_slide(l) {
            self.plain8_kept.get_or_insert(g.get_export_plain8());
            g.set_export_plain8(!l.kodak_on);
        } else if let Some(v) = self.plain8_kept.take() {
            g.set_export_plain8(v);
        }
    }
}
