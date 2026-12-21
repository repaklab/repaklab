//! Contact sheet, frame order and picture format (docs/design/gui.md §4.8).

use super::*;

impl RollUi {
    /// A click on frame `i` in the contact sheet: alone it selects that frame (as the film reel
    /// does); Ctrl adds it to the marked frames or takes it out; Shift marks the range from the
    /// anchor (Ctrl+Shift adds the range). The selected frame (the frame view's) is the clicked
    /// one while marked, else the last one marked.
    pub(super) fn sheet_click(&mut self, i: usize, ctrl: bool, shift: bool) {
        let Some(l) = self.loaded.as_ref() else { return };
        if i >= l.entries.len() {
            return;
        }
        if !ctrl && !shift {
            return self.select(Some(i));
        }
        let uid = l.entries[i].uid;
        let anchor = l.anchor;
        let pos = |l: &Loaded, u: u64| l.entries.iter().position(|e| e.uid == u);
        let new: Vec<u64> = if shift {
            let a = anchor.and_then(|a| pos(l, a)).unwrap_or(i);
            let mut v = if ctrl { l.marked.clone() } else { Vec::new() };
            for e in &l.entries[a.min(i)..=a.max(i)] {
                if !v.contains(&e.uid) {
                    v.push(e.uid);
                }
            }
            v
        } else {
            let mut v = l.marked.clone();
            match v.iter().position(|&u| u == uid) {
                Some(k) => {
                    v.remove(k);
                }
                None => v.push(uid),
            }
            v
        };
        let sel = if new.contains(&uid) { Some(i) } else { new.last().and_then(|&u| pos(l, u)) };
        let anchor = if shift { anchor.or(Some(uid)) } else { Some(uid) };
        self.select_marking(sel, Some((new, anchor)));
    }

    /// Ctrl+A in the contact sheet: every frame marked.
    pub(super) fn sheet_all(&mut self) {
        if let Some(l) = self.loaded.as_mut() {
            l.marked = l.entries.iter().map(|e| e.uid).collect();
        }
        self.refresh_all();
    }

    /// Double-click or Enter in the contact sheet: the frame in the frame view.
    pub(super) fn sheet_open(&mut self, i: usize) {
        self.select(Some(i));
        if let Some(w) = self.win.upgrade() {
            w.global::<RollState>().set_view_mode(0);
        }
        self.publish_flags();
    }

    /// The contact sheet shows frames `first..=last` (display positions), or is hidden (`first`
    /// negative): waiting thumbnails of the frames on screen are made first.
    pub(super) fn sheet_visible(&mut self, first: i32, last: i32) {
        let Some(l) = self.loaded.as_mut() else { return };
        let all: Vec<u64> = l.entries.iter().map(|e| e.uid).collect();
        if first < 0 || all.is_empty() {
            l.on_screen = None;
            l.pool.prioritise(&all);
            return;
        }
        let (a, b) = (first.max(0) as usize, (last.max(first) as usize).min(all.len() - 1));
        let v = if a <= b { all[a..=b].to_vec() } else { Vec::new() };
        l.pool.prioritise(&v);
        l.on_screen = Some(v);
    }

    /// Display positions of the marked frames, in display order.
    pub(super) fn marked_positions(l: &Loaded) -> Vec<usize> {
        (0..l.entries.len()).filter(|&i| l.marked.contains(&l.entries[i].uid)).collect()
    }

    /// Use on or off for every marked frame.
    pub(super) fn sheet_use(&mut self, on: bool) {
        let Some(l) = self.loaded.as_mut() else { return };
        let idx = Self::marked_positions(l);
        if idx.is_empty() {
            return;
        }
        for &i in &idx {
            l.entries[i].bx.include = on;
        }
        self.geometry_changed();
        self.queue_view();
        self.mark_dirty();
        self.refresh_all();
    }

    /// Drag-to-reorder in the contact sheet: the marked frames go, in their order, in front of
    /// the frame at display position `before` (the count: to the end). The order becomes the
    /// user's own (saved); every frame keeps its box and edits.
    pub(super) fn sheet_move(&mut self, before: usize) {
        let Some(l) = self.loaded.as_mut() else { return };
        let idx = Self::marked_positions(l);
        if idx.is_empty() {
            return;
        }
        let sel = l.selected.map(|i| l.entries[i].uid);
        let entries = std::mem::take(&mut l.entries);
        l.entries = move_items(entries, &idx, before);
        l.selected = sel.and_then(|u| l.entries.iter().position(|e| e.uid == u));
        l.order = Order::Manual;
        self.status = "Frames moved; the order is now your own.".into();
        self.mark_dirty();
        self.refresh_all();
    }

    /// "Reverse order": film order and reversed film order swap; an own order is turned around.
    pub(super) fn reverse_order(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        match l.order {
            Order::Film => l.order = Order::Reversed,
            Order::Reversed => l.order = Order::Film,
            Order::Manual | Order::Scanned => {
                // Scanned order turned around is a list of the user's own (no sort rule gives it).
                l.order = Order::Manual;
                let sel = l.selected.map(|i| l.entries[i].uid);
                l.entries.reverse();
                l.selected = sel.and_then(|u| l.entries.iter().position(|e| e.uid == u));
            }
        }
        Self::film_sort(l);
        self.mark_dirty();
        self.refresh_all();
    }

    /// The sheet's Order choice: 0 film, 1 reversed, 3 as scanned (`order_mode` codes); an own
    /// order is replaced.
    pub(super) fn set_order(&mut self, mode: i32) {
        let Some(l) = self.loaded.as_mut() else { return };
        let o = match mode {
            1 => Order::Reversed,
            3 => Order::Scanned,
            _ => Order::Film,
        };
        if l.order == o {
            return;
        }
        l.order = o;
        Self::film_sort(l);
        self.mark_dirty();
        self.refresh_all();
    }

    /// Back to film order.
    pub(super) fn reset_order(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        l.order = Order::Film;
        Self::film_sort(l);
        self.mark_dirty();
        self.refresh_all();
    }

    /// The picture format chosen (0 auto, 1 full, 2 half, 3 XPan): saved, then the roll is
    /// opened again and framed with it (open_roll `reframe`).
    pub(super) fn set_format(&mut self, k: usize) {
        let choice = match k {
            1 => Choice::Force(Kind::Full),
            2 => Choice::Force(Kind::Half),
            3 => Choice::Force(Kind::XPan),
            _ => Choice::Auto,
        };
        let Some(l) = self.loaded.as_mut() else { return };
        if l.format == choice {
            return;
        }
        l.format = choice;
        self.reopen(true);
    }

    /// Even light on or off (plain colour): saved, then the roll is opened again (the step is
    /// measured when a roll opens and feeds the strip overview too).
    pub(super) fn set_even_light(&mut self, on: bool) {
        let Some(l) = self.loaded.as_mut() else { return };
        if l.even_light == on {
            return;
        }
        l.even_light = on;
        self.reopen(false);
    }

    /// Saves the edits and opens the roll again on the same frame.
    /// The edits travel in memory (not saved): the roll stays unsaved after it opens again.
    pub(super) fn reopen(&mut self, reframe: bool) {
        let edits = self.current_edits();
        let Some(l) = self.loaded.as_ref() else { return };
        let edits = edits.map(|edits| Again { edits, auto_adjust: l.auto_adjust });
        let dir = l.dir.to_string_lossy().into_owned();
        self.pending_select = l.selected;
        self.pending_full = l.zoom_full;
        self.open_with(&dir, reframe, edits);
        self.dirty = true;
        self.publish_dirty();
    }
}
