//! Results coming back from the worker threads, drained by the roll timer.

use super::*;

impl RollUi {
    pub(super) fn on_msg(&mut self, m: Msg) {
        match m {
            Msg::OpenFailed { epoch, err } if epoch == self.epoch => {
                self.opening = None;
                self.status = format!("Cannot open the roll: {err}");
                self.publish_flags();
            }
            Msg::Opened(o) if o.epoch == self.epoch => self.on_opened(*o),
            Msg::Tile { epoch, col0, cols, buf } if epoch == self.epoch => {
                // col0 counts display columns (open_roll mirrors backward rolls); rows follow
                // the roll orientation (upside down when it flips the rows).
                let Some(l) = self.loaded.as_mut() else { return };
                let shown = if l.tiles_flipped { flip_rows(&buf) } else { buf.clone() };
                l.tile_src.push((col0, cols, buf));
                self.tiles.push(TileItem {
                    image: Image::from_rgb8(shown),
                    x: col0 as f32 * OV_SCALE,
                    w: cols as f32 * OV_SCALE,
                });
            }
            Msg::Frame { epoch, uid, bepoch, aepoch, adj, level, bgen, buf, hist } if epoch == self.epoch => {
                let (img, (adj, eyes)) = (Image::from_rgb8(buf), *adj);
                let Some(l) = self.loaded.as_mut() else { return };
                let Some(i) = l.entries.iter().position(|e| e.uid == uid) else { return };
                if l.entries[i].epoch != bepoch {
                    return;
                }
                // Thumbnails only with the current settings (they are queued again when a slider
                // is let go); a view made with older settings still replaces an even older one.
                if level == Level::Thumb && aepoch != l.entries[i].aepoch {
                    return;
                }
                if level != Level::Thumb {
                    // A view from the other side of "Show before adjustments" (still on its way
                    // when it was switched) never replaces the one asked for.
                    if aepoch < l.entries[i].shown_aepoch || adj.is_none() != Self::shown_adjust(l, i, level).is_none() {
                        return;
                    }
                    l.entries[i].shown_aepoch = aepoch;
                }
                // What this frame should be showing now: Kodak's with the current balance, or plain.
                let cur = if Self::want_kodak(l) { Self::balance_for(l, i).map_or(0, |b| b.0) } else { 0 };
                if level == Level::Thumb {
                    // Until the screen-size view of the selected frame arrives, its thumbnail
                    // (1/8, enlarged) stands in for it, so the main frame is not empty.
                    let stand_in = l.selected == Some(i)
                        && !l.zoom_full
                        && l.view.as_ref().is_none_or(|v| v.0 != l.entries[i].uid || v.1 == Level::Thumb);
                    if bgen == 0 {
                        l.entries[i].thumb_p = Some(img.clone());
                    } else if Some(bgen) == l.bal.as_ref().map(|b| b.0) {
                        l.entries[i].thumb_k = Some((bgen, img.clone()));
                    }
                    if stand_in {
                        self.show_view(i, Level::Thumb, bgen, adj, eyes, img, None);
                    }
                    self.refresh_row(i);
                } else if l.selected == Some(i) && (level == Level::Full) == l.zoom_full && bgen == cur {
                    self.show_view(i, level, bgen, adj, eyes, img, hist);
                    if !self.script.is_empty() {
                        self.run_script();
                    }
                }
            }
            Msg::Balance { epoch, bgen, result } if epoch == self.epoch => {
                let Some(l) = self.loaded.as_mut() else { return };
                l.bal_busy = false;
                match result {
                    Ok(b) => {
                        // Automatic tone switched while it ran.
                        let b = match &*b {
                            Bal::Roll { tone, .. } if *tone != l.kodak_tone => Arc::new(b.with_tone(l.kodak_tone)),
                            _ => b,
                        };
                        l.bal = Some((bgen, b));
                        l.bal_err = None;
                        // Edits made while it ran: the next balance follows.
                        if l.bal_gen > bgen {
                            l.bal_due = Some(Instant::now());
                        }
                        self.requeue_all();
                        self.run_script();
                    }
                    Err(e) => {
                        eprintln!("[roll] Kodak balance failed: {e}");
                        l.bal_err = Some(e);
                        if l.bal_gen > bgen {
                            l.bal_due = Some(Instant::now());
                        }
                        self.refresh_all();
                    }
                }
            }
            Msg::ExportProgress { epoch, done, total, text } if epoch == self.epoch => {
                if let Some(win) = self.win.upgrade() {
                    let g = win.global::<RollState>();
                    g.set_export_progress(done as f32 / total.max(1) as f32);
                    g.set_export_text(format!("Exporting: {text} ({done} of {total} done)").into());
                }
            }
            Msg::ExportDone { epoch, result } if epoch == self.epoch => {
                self.exporting = false;
                let dir = self.export_dir.take();
                if let Some(win) = self.win.upgrade() {
                    let g = win.global::<RollState>();
                    g.set_export_busy(false);
                    g.set_export_progress(-1.0);
                    let mut t = result.text();
                    if let Some(n) = result.notes.first() {
                        t.push_str(&format!(". {n}"));
                    }
                    // "Open folder when done": also after failed files, not after Cancel export.
                    if g.get_export_open()
                        && !result.cancelled
                        && let Some(d) = dir
                        && let Err(e) = crate::export::open_folder(&d)
                    {
                        eprintln!("[export] folder not opened: {e}");
                        t.push_str(&format!(". The folder could not be opened: {e}"));
                    }
                    g.set_export_failed(!result.failed.is_empty());
                    g.set_export_text(t.into());
                }
            }
            Msg::FrameFailed { epoch, err } if epoch == self.epoch => {
                self.status = format!("Could not show the frame: {err}");
                self.publish_flags();
            }
            Msg::IrFailed { epoch, err } if epoch == self.epoch => {
                self.status = format!("A frame is shown as scanned ({err}).");
                self.publish_flags();
            }
            _ => {}
        }
    }

    pub(super) fn on_opened(&mut self, o: Opened) {
        let took = self.opening.take().map_or(0.0, |t| t.elapsed().as_secs_f32());
        let entries: Vec<Entry> = o
            .edits
            .boxes
            .iter()
            .map(|b| {
                let uid = self.next_uid;
                self.next_uid += 1;
                Entry::new(uid, *b)
            })
            .collect();
        let dir = o.ctx.roll.dir.clone();
        // Index in display (film) order, applied after film_sort below: a backward roll opens
        // on its first film frame, not on the strip's first box.
        let sel = self.pending_select.take().filter(|&i| i < entries.len()).or(if entries.is_empty() { None } else { Some(0) });
        self.status = "Roll opened.".into();
        eprintln!("[roll] opened {} in {took:.1} s: {} lines, {} boxes", dir.display(), o.ctx.roll.reg_lines, entries.len());
        let pool = Pool::start(&self.tx);
        let epoch = self.epoch;
        // Slides need no roll balance: Kodak's colour is ready at once.
        let slide = o.ctx.kd.as_ref().is_some_and(|k| k.is_slide());
        let slide_auto = o.edits.slide_auto_brightness;
        let mut l = Loaded {
            dir,
            ctx: o.ctx,
            pool,
            entries,
            roll_orient: o.edits.roll_orient,
            auto: o.auto,
            cols: o.cols,
            rows: o.rows,
            bin: o.bin,
            note: o.note,
            selected: sel,
            view: None,
            zoom_full: std::mem::take(&mut self.pending_full),
            drag: None,
            seq: 0,
            kodak_on: !slide || o.edits.slide_kodak,
            slide_auto,
            kodak_tone: o.edits.kodak_auto_tone,
            bal_gen: 1,
            bal: slide.then(|| (1, Arc::new(Bal::Slide { auto: slide_auto }))),
            bal_due: Some(Instant::now()),
            bal_busy: false,
            bal_tried: 0,
            bal_err: None,
            cache: Vec::new(),
            film: o.edits.film,
            ir_on: o.edits.ir_clean,
            roll_adjust: o.edits.roll_adjust,
            auto_adjust: o.auto_adjust,
            before: false,
            clip: None,
            picking: false,
            redeye: false,
            hist: None,
            curve_drag: None,
            curve_ch: 0,
            levels: None,
            zone: 0,
            tile_src: Vec::new(),
            tiles_flipped: o.edits.roll_orient.flips_rows(),
            order: o.edits.order,
            format: o.edits.format,
            formats: o.formats,
            name: o.edits.name.clone(),
            scanned: o.edits.scanned.clone(),
            rename: None,
            marked: Vec::new(),
            anchor: None,
            on_screen: None,
            labels: RefCell::default(),
        };
        if let Some(e) = &l.ctx.ir_err {
            l.note.push_str(&format!("\nDust removal not available: {e}"));
        }
        if let Some(e) = &l.ctx.kd_err {
            eprintln!("[roll] Kodak data: {e}");
        }
        Self::film_sort(&mut l);
        l.selected = sel;
        l.marked = sel.map(|i| l.entries[i].uid).into_iter().collect();
        l.anchor = l.marked.first().copied();
        for i in 0..l.entries.len() {
            Self::queue(&mut l, epoch, i, Level::Thumb);
        }
        self.loaded = Some(l);
        self.remember_recent();
        self.export_colour_for_roll();
        if let Some(win) = self.win.upgrade() {
            let g = win.global::<RollState>();
            g.set_export_dest(self.loaded.as_ref().map_or_else(String::new, |l| repak_lab::pack::beside(&l.dir, "export").to_string_lossy().into_owned()).into());
            g.set_export_text("".into());
        }
        self.queue_view();
        self.refresh_all();
        self.publish_adjust();
        self.export_preview();
        self.run_script();
    }
}
