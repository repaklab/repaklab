//! Pointer and key edits of the frame boxes on the strip overview, orientation and reset.

use super::*;

impl RollUi {
    pub(super) fn limits(l: &Loaded) -> Limits {
        Limits {
            lines: l.ctx.roll.reg_lines,
            px: l.ctx.roll.fmt.pixels,
        }
    }

    /// The overview's geometry: mirrored when the roll was read backward, so the strip runs in
    /// film order like the frame list; upside down when the roll orientation flips the rows, so
    /// its frames stand as in the frame view (docs/design/gui.md §4.7).
    pub(super) fn axis(l: &Loaded) -> boxes::Axis {
        boxes::Axis {
            len: l.cols * l.bin,
            mirror: l.ctx.backward(),
            px_len: l.rows * l.bin,
            yflip: l.roll_orient.flips_rows(),
        }
    }

    /// Overview screen position -> strip line and pixel.
    pub(super) fn to_strip(l: &Loaded, x: f32, y: f32) -> (f64, f64) {
        let k = l.bin as f64 / OV_SCALE as f64;
        let ax = Self::axis(l);
        (ax.flip(x as f64 * k), ax.flip_px(y as f64 * k))
    }

    pub(super) fn press(&mut self, x: f32, y: f32) {
        let Some(l) = self.loaded.as_mut() else { return };
        let (line, px) = Self::to_strip(l, x, y);
        let tol = GRAB_PX * l.bin as f64 / OV_SCALE as f64;
        let bxs = l.boxes();
        match boxes::hit(&bxs, line, px, tol, tol) {
            Some((i, grab)) => {
                l.drag = Some(Drag {
                    idx: i,
                    grab,
                    start_line: line,
                    start_px: px,
                    orig: bxs[i],
                    changed: false,
                });
                self.select(Some(i));
            }
            None => self.select(None),
        }
    }

    /// Pointer over the strip with no button held: the cursor shows what a press would do (the
    /// same hit-test as `press`). During a drag the grabbed edge's cursor stays.
    pub(super) fn hover(&mut self, x: f32, y: f32) {
        let Some(l) = self.loaded.as_ref() else { return };
        // Grabs are in strip terms; the cursor shows them as drawn (left/right swap when mirrored).
        let ax = Self::axis(l);
        let c = match &l.drag {
            Some(d) => boxes::cursor_for(Some(ax.shown(d.grab))),
            None => {
                let (line, px) = Self::to_strip(l, x, y);
                let tol = GRAB_PX * l.bin as f64 / OV_SCALE as f64;
                boxes::cursor_for(boxes::hit(&l.boxes(), line, px, tol, tol).map(|h| ax.shown(h.1)))
            }
        };
        if let Some(w) = self.win.upgrade() {
            w.global::<RollState>().set_cursor(c as i32);
        }
    }

    pub(super) fn drag_to(&mut self, x: f32, y: f32) {
        let Some(l) = self.loaded.as_mut() else { return };
        let (line, px) = Self::to_strip(l, x, y);
        let lim = Self::limits(l);
        let Some(d) = l.drag.as_mut() else { return };
        let nb = boxes::drag(&d.orig, d.grab, (line - d.start_line).round() as i64, (px - d.start_px).round() as i64, lim);
        if !nb.same_geometry(&l.entries[d.idx].bx) {
            l.entries[d.idx].bx = nb;
            d.changed = true;
            self.refresh_rows();
        }
    }

    pub(super) fn release(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        let Some(d) = l.drag.take() else { return };
        if d.changed {
            let uid = l.entries[d.idx].uid;
            self.resort();
            let i = self.loaded.as_ref().and_then(|l| l.entries.iter().position(|e| e.uid == uid));
            self.finish_edit_idx(i.into_iter().collect());
        }
    }

    pub(super) fn nudge(&mut self, dx: i32, dy: i32, resize: bool) {
        let Some(l) = self.loaded.as_mut() else { return };
        let Some(i) = l.selected else { return };
        let lim = Self::limits(l);
        // Arrow keys act in screen directions (mirrored overview: right is toward the strip's start).
        let nb = Self::axis(l).nudge(&l.entries[i].bx, dx as i64, dy as i64, resize, lim);
        if !nb.same_geometry(&l.entries[i].bx) {
            l.entries[i].bx = nb;
            self.finish_edit_idx(vec![i]);
        }
    }

    pub(super) fn remove(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        let Some(i) = l.selected else { return };
        l.entries.remove(i);
        l.selected = None;
        l.marked.clear();
        l.view = None;
        if let Some(win) = self.win.upgrade() {
            win.global::<RollState>().set_view_ready(false);
        }
        self.geometry_changed();
        self.mark_dirty();
        self.refresh_all();
    }

    pub(super) fn finish_edit_idx(&mut self, idx: Vec<usize>) {
        self.geometry_changed();
        self.touched(&idx);
        self.mark_dirty();
        self.refresh_all();
    }

    pub(super) fn set_include(&mut self, i: usize, on: bool) {
        let Some(l) = self.loaded.as_mut() else { return };
        if let Some(e) = l.entries.get_mut(i) {
            e.bx.include = on;
        }
        self.geometry_changed();
        self.queue_view();
        self.mark_dirty();
        self.refresh_all();
    }

    /// Rotate or mirror: this frame only (needs a selection) or the whole roll.
    pub(super) fn orient_change(&mut self, f: impl Fn(Orient) -> Orient) {
        let this_only = self.win.upgrade().is_some_and(|w| w.global::<RollState>().get_this_only());
        let Some(l) = self.loaded.as_mut() else { return };
        let all: Vec<usize> = match (this_only, l.selected) {
            (true, Some(i)) => {
                let cur = Self::orient_of(l, i);
                l.entries[i].bx.orient = Some(f(cur));
                vec![i]
            }
            _ => {
                l.roll_orient = f(l.roll_orient);
                for e in &mut l.entries {
                    e.bx.orient = None;
                }
                (0..l.entries.len()).collect()
            }
        };
        self.sync_tiles();
        self.touched(&all);
        self.mark_dirty();
        self.refresh_all();
    }

    /// Redraws the overview tiles when the roll orientation changed whether they stand upside
    /// down (boxes follow through `axis`).
    pub(super) fn sync_tiles(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        let want = l.roll_orient.flips_rows();
        if want == l.tiles_flipped {
            return;
        }
        l.tiles_flipped = want;
        let items: Vec<TileItem> = l
            .tile_src
            .iter()
            .map(|(col0, cols, buf)| TileItem {
                image: Image::from_rgb8(if want { flip_rows(buf) } else { buf.clone() }),
                x: *col0 as f32 * OV_SCALE,
                w: *cols as f32 * OV_SCALE,
            })
            .collect();
        self.tiles.set_vec(items);
    }

    pub(super) fn reset_auto(&mut self) {
        let epoch = self.epoch;
        let Some(l) = self.loaded.as_mut() else { return };
        l.entries = l
            .auto
            .iter()
            .map(|b| {
                let uid = self.next_uid;
                self.next_uid += 1;
                Entry::new(uid, *b)
            })
            .collect();
        l.roll_orient = l.ctx.standard();
        // The automatic boxes in film order (the auto list is in strip order).
        l.order = Order::Film;
        Self::film_sort(l);
        l.selected = if l.entries.is_empty() { None } else { Some(0) };
        l.marked = l.selected.map(|i| l.entries[i].uid).into_iter().collect();
        l.view = None;
        for i in 0..l.entries.len() {
            Self::queue(l, epoch, i, Level::Thumb);
        }
        self.geometry_changed();
        self.sync_tiles();
        self.queue_view();
        self.mark_dirty();
        self.refresh_all();
    }
}
