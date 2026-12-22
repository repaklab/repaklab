//! The export dialog's wiring: starting an export, the existing-files prompt, name and print
//! previews.

use super::*;

impl RollUi {
    /// Starts writing the files chosen in the Export section (on its own thread; one at a time).
    pub(super) fn start_export(&mut self) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        let say = |t: &str, failed: bool| {
            g.set_export_text(t.into());
            g.set_export_failed(failed);
        };
        let Some(l) = self.loaded.as_ref() else { return say("Open a roll first.", true) };
        if self.exporting {
            return;
        }
        let (tiff, jpeg, png) = (g.get_export_tiff(), g.get_export_jpeg(), g.get_export_png());
        let print = if g.get_export_print() { Some(Self::print_job(&g)) } else { None };
        if !(tiff || jpeg || png || print.is_some()) {
            return say("Choose at least one file type.", true);
        }
        let dest = g.get_export_dest().to_string();
        if dest.trim().is_empty() {
            return say("Choose a folder for the files.", true);
        }
        let selected_only = g.get_export_selected();
        let frames = Self::export_frames(l, selected_only);
        if frames.is_empty() {
            return say(if selected_only { "Select a frame first." } else { "No frame is marked Use." }, true);
        }
        let stems = Self::stems(l);
        let names: Vec<String> = frames.iter().map(|(i, _, _)| stems[*i].clone()).collect();
        let mut included: Vec<FrameBox> = l.entries.iter().filter(|e| e.bx.include).map(|e| e.bx).collect();
        // The roll balance sees the frames in scan order whatever the display order.
        included.sort_by_key(|b| (b.first_line, b.first_px));
        let job = ExportJob {
            labels: names,
            pattern: g.get_export_pattern().to_string(),
            existing: export::Existing::Replace,
            print,
            dir: PathBuf::from(dest.trim()),
            tiff,
            jpeg,
            png,
            quality: g.get_export_quality().round().clamp(1.0, 100.0) as u8,
            kodak8: !g.get_export_plain8() && l.ctx.kd.is_some(),
            film: l.film.clone(),
            frames,
            included,
            ir_clean: Self::want_ir(l),
            roll_adjust: l.roll_adjust,
            slide_auto: l.slide_auto,
            kodak_tone: l.kodak_tone,
        };
        // Files that are already there: ask first (Replace / Skip existing / Cancel export), so
        // a cancel leaves the folder untouched.
        let (existing, total) = export::existing_targets(&job, &l.ctx.roll, l.ctx.kd.as_deref());
        if !existing.is_empty() {
            let mut names: Vec<String> =
                existing.iter().take(4).filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).collect();
            if existing.len() > 4 {
                names.push(format!("and {} more", existing.len() - 4));
            }
            g.set_export_clash_text(
                format!("{} of the {} files {} already in this folder", existing.len(), total, if existing.len() == 1 { "is" } else { "are" }).into(),
            );
            g.set_export_clash_folder(dest.trim().into());
            g.set_export_clash_names(names.join("\n").into());
            g.set_export_clash_count(existing.len() as i32);
            self.pending_export = Some(job);
            return;
        }
        self.launch_export(job);
    }

    /// The answer to "files already exist": 0 cancel the export, 1 skip existing, 2 replace.
    pub(super) fn export_clash(&mut self, answer: i32) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        g.set_export_clash_text("".into());
        let Some(mut job) = self.pending_export.take() else { return };
        match answer {
            1 => job.existing = export::Existing::Skip,
            2 => job.existing = export::Existing::Replace,
            _ => {
                g.set_export_failed(false);
                g.set_export_text("Export cancelled; nothing was written.".into());
                return;
            }
        }
        self.launch_export(job);
    }

    /// The export dialog's previews now: the file names and the print page.
    pub(super) fn export_preview(&mut self) {
        self.preview_due = None;
        self.name_preview();
        if let (Some(win), Some(l)) = (self.win.upgrade(), self.loaded.as_ref()) {
            Self::print_preview(&win.global::<RollState>(), l);
        }
    }

    /// A change in the export dialog: the file names at once, the print page (slower: it
    /// composes a page) once the changes pause for [`PRINT_PREVIEW_DEBOUNCE`].
    pub(super) fn export_refresh(&mut self) {
        self.name_preview();
        self.preview_due = Some(Instant::now() + PRINT_PREVIEW_DEBOUNCE);
    }

    /// The print preview, when its debounce time is up (roll timer).
    pub(super) fn poll_print_preview(&mut self) {
        if self.preview_due.is_some_and(|t| Instant::now() >= t) {
            self.preview_due = None;
            if let (Some(win), Some(l)) = (self.win.upgrade(), self.loaded.as_ref()) {
                Self::print_preview(&win.global::<RollState>(), l);
            }
        }
    }

    /// The export dialog's file-name preview: the first names the pattern gives, and a note on
    /// unknown variables.
    pub(super) fn name_preview(&self) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        let Some(l) = self.loaded.as_ref() else {
            g.set_export_preview("".into());
            return;
        };
        let pattern = g.get_export_pattern().to_string();
        let ctx = export::NameCtx::of(&l.ctx.roll, &l.film);
        let stems = Self::stems(l);
        let labels: Vec<String> = Self::export_frames(l, g.get_export_selected()).iter().map(|f| stems[f.0].clone()).collect();
        let kodak = !g.get_export_plain8() && l.ctx.kd.is_some() && (g.get_export_jpeg() || g.get_export_png());
        let ext = if g.get_export_jpeg() { "jpg" } else if g.get_export_png() { "png" } else { "tif" };
        let names = export::preview_names(&pattern, &ctx, &labels, if kodak { "kodak" } else { "plain" }, ext, 3);
        g.set_export_preview(names.join("   ").into());
        g.set_export_pattern_note(export::pattern_note(&pattern).unwrap_or_default().into());
    }

    /// The frames an export writes, in the shown order (roll position, box, orientation): every
    /// frame marked Use, or with `selected_only` the frames marked in the contact sheet when two
    /// or more are (as its "N selected"), else the selected frame.
    pub(super) fn export_frames(l: &Loaded, selected_only: bool) -> Vec<(usize, FrameBox, Orient)> {
        let marked = l.marked.len() > 1;
        l.entries
            .iter()
            .enumerate()
            .filter(|(i, e)| match (selected_only, marked) {
                (false, _) => e.bx.include,
                (true, true) => l.marked.contains(&e.uid),
                (true, false) => l.selected == Some(*i),
            })
            .map(|(i, e)| (i, e.bx, Self::orient_of(l, i)))
            .collect()
    }

    /// The print-ready pages chosen in the export dialog (docs/design/print.md §3).
    pub(super) fn print_job(g: &RollState<'_>) -> export::PrintJob {
        use repak_lab::print::{self, Fit, Layout};
        let paper = print::paper(&g.get_print_paper()).unwrap_or(print::PAPERS[0]);
        let index = g.get_print_layout() == 2;
        let layout = match g.get_print_layout() {
            1 => {
                let id = PRINT_CELLS[g.get_print_cell().clamp(0, PRINT_CELLS.len() as i32 - 1) as usize];
                let c = print::paper(id).unwrap_or(print::PAPERS[0]);
                Layout::Grid { cell_w_mm: c.w_mm, cell_h_mm: c.h_mm, gap_mm: 0.0 }
            }
            2 => Layout::Index { cols: crate::settings::within(g.get_print_cols(), &crate::settings::PRINT_COLS) as usize },
            _ => Layout::Single,
        };
        let mut sheet = print::Sheet::new(paper, layout);
        sheet.fit = if g.get_print_fit() == 1 { Fit::Fit } else { Fit::Fill };
        sheet.border_mm = g.get_print_border().round().max(0.0) as f64;
        sheet.bleed_mm = g.get_print_bleed().round().max(0.0) as f64;
        export::PrintJob {
            sheet,
            copies: if index { 1 } else { crate::settings::within(g.get_print_copies(), &crate::settings::PRINT_COPIES) as usize },
            caption: if index { String::new() } else { g.get_print_caption().to_string() },
        }
    }

    /// The paper presets whose name or id holds `q` (case ignored).
    pub(super) fn papers_matching(q: &str) -> Vec<repak_lab::print::Paper> {
        let q = q.trim().to_lowercase();
        repak_lab::print::PAPERS.iter().copied().filter(|p| q.is_empty() || p.name.to_lowercase().contains(&q) || p.id.contains(&q)).collect()
    }

    pub(super) fn print_paper_filter(&mut self, q: &str) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        Self::print_paper_list(&g, q);
    }

    /// The paper picker's rows for filter `q`, with the chosen paper marked.
    pub(super) fn print_paper_list(g: &RollState<'_>, q: &str) {
        let list = Self::papers_matching(q);
        let id = g.get_print_paper();
        let names: Vec<SharedString> = list.iter().map(|p| p.name.into()).collect();
        g.set_print_paper_current(list.iter().position(|p| p.id == id.as_str()).map_or(-1, |i| i as i32));
        g.set_print_paper_items(ModelRc::new(VecModel::from(names)));
    }

    /// A paper picked: its bleed and its usual fit come with it (SELPHY L: Fit).
    pub(super) fn print_paper_pick(&mut self, i: usize) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        let Some(p) = Self::papers_matching(&g.get_print_paper_query()).get(i).copied() else { return };
        g.set_print_paper(p.id.into());
        g.set_print_bleed(p.bleed_mm as f32);
        let fit = repak_lab::print::Sheet::new(p, repak_lab::print::Layout::Single).fit;
        g.set_print_fit(if fit == repak_lab::print::Fit::Fit { 1 } else { 0 });
        g.set_print_paper_query("".into());
        self.export_preview();
    }

    /// The film reel's thumbnail of entry `i` as RGB (Kodak's when the view shows Kodak colour).
    pub(super) fn thumb_rgb(l: &Loaded, i: usize) -> Option<roll::Rgb8> {
        let e = &l.entries[i];
        let img = match (Self::want_kodak(l), &e.thumb_k) {
            (true, Some((_, k))) => k.clone(),
            _ => e.thumb_p.clone()?,
        };
        let b = img.to_rgb8()?;
        Some(roll::Rgb8 { w: b.width() as usize, h: b.height() as usize, rgb: b.as_bytes().to_vec() })
    }

    /// The print panel's preview: page 1 drawn from the film reel's thumbnails (grey until one
    /// arrives), the number of pages and the plan's notes.
    pub(super) fn print_preview(g: &RollState<'_>, l: &Loaded) {
        if !g.get_export_print() {
            return;
        }
        let pj = Self::print_job(g);
        g.set_print_paper_text(pj.sheet.paper.name.into());
        Self::print_paper_list(g, &g.get_print_paper_query());
        let say = |t: String, warn: bool| {
            g.set_print_preview_text(t.into());
            g.set_print_preview_warn(warn);
        };
        let frames = Self::export_frames(l, g.get_export_selected());
        if frames.is_empty() {
            g.set_print_preview(Image::default());
            return say("No frames to print: mark frames Use, or select one.".into(), true);
        }
        let stems = Self::stems(l);
        let labels: Vec<String> = frames.iter().map(|f| stems[f.0].clone()).collect();
        let ctx = export::NameCtx::of(&l.ctx.roll, &l.film);
        let kodak = vec![!g.get_export_plain8() && l.ctx.kd.is_some(); frames.len()];
        let plan = match export::print_plan(&pj, &frames, &labels, &ctx, &kodak, None) {
            Ok(p) => p,
            Err(e) => {
                g.set_print_preview(Image::default());
                return say(format!("{e}."), true);
            }
        };
        let p0 = &plan.pages[0];
        // About 480 px along the page's long side.
        let dpi = ((480.0 * pj.sheet.dpi as f64 / p0.w.max(p0.h) as f64).round() as u32).max(1);
        if let Ok(small) = export::print_plan(&pj, &frames, &labels, &ctx, &kodak, Some(dpi))
            && let Some(page) = small.pages.first()
            && let Ok(img) = repak_lab::print::compose(page, |cell| {
                Ok(Self::thumb_rgb(l, frames[cell.frame].0).unwrap_or(roll::Rgb8 { w: 1, h: 1, rgb: vec![90, 84, 78] }))
            })
        {
            let buf = SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(&img.rgb, img.w as u32, img.h as u32);
            g.set_print_preview(Image::from_rgb8(buf));
            g.set_print_preview_aspect(img.w as f32 / img.h.max(1) as f32);
        }
        let n = plan.pages.len();
        let mut t = format!(
            "{n} page{} \u{b7} {} \u{b7} {} \u{d7} {} px at {} dpi",
            if n == 1 { "" } else { "s" },
            pj.sheet.paper.name,
            p0.w,
            p0.h,
            pj.sheet.dpi
        );
        for note in &plan.notes {
            t.push_str(&format!(". {}{}", note[..1].to_uppercase(), &note[1..]));
        }
        say(t, !plan.notes.is_empty());
    }

    pub(super) fn launch_export(&mut self, job: ExportJob) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        let Some(l) = self.loaded.as_ref() else { return };
        let (ctx, tx, epoch) = (l.ctx.clone(), self.tx.clone(), self.epoch);
        let cancel = Arc::new(AtomicBool::new(false));
        self.export_cancel = cancel.clone();
        self.exporting = true;
        self.export_dir = Some(job.dir.clone());
        g.set_export_busy(true);
        g.set_export_failed(false);
        g.set_export_progress(0.0);
        g.set_export_text("Exporting...".into());
        std::thread::spawn(move || {
            let t0 = Instant::now();
            let result = export::run_export(&job, &ctx.roll, &ctx.render, ctx.kd.as_deref(), ctx.ir.as_ref(), &cancel, |done, total, text| {
                let _ = tx.send(Msg::ExportProgress { epoch, done, total, text });
            });
            eprintln!("[export] {} in {:.1} s", result.text(), t0.elapsed().as_secs_f32());
            let _ = tx.send(Msg::ExportDone { epoch, result: Box::new(result) });
        });
    }

    pub(super) fn cancel_export(&mut self) {
        self.export_cancel.store(true, Ordering::Relaxed);
    }
}
