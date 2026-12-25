//! The Levels panel (docs/design/gui.md §7.9): a photo editor's Levels over the right-hand column,
//! the frame left in view. Changes go through `adjust_change` like the sliders' (the frames
//! "Apply to" names, live while a marker is dragged); Cancel puts back what was there when the
//! panel opened. The eyedroppers use the neutral picker's click on the frame.

use repak_lab::adjust::levels::{GAMMA_MAX, GAMMA_MIN};
use repak_lab::adjust::{Level as Lv, LevelPick};

use super::*;

/// The open Levels panel.
pub(super) struct LevelsUi {
    /// The channel shown: 0 RGB, 1-3 R/G/B (always 0 on B&W).
    ch: usize,
    /// The marker being dragged: row 0 input / 1 output; marker 0 black, 1 grey, 2 white.
    grab: Option<(usize, usize)>,
    /// The eyedropper waiting for a click on the frame.
    pub(super) pick: Option<LevelPick>,
    /// The roll's adjustments and every frame's own when the panel opened, and whether the roll
    /// had unsaved edits then, for Cancel.
    before: (Adjust, Vec<Option<Adjust>>),
    dirty: bool,
}

/// Where the grey marker sits for `l` (0..1 of the bar): the input that comes out at mid-grey.
fn grey_pos(l: &Lv) -> f32 {
    let (b, w) = (l.black as f32, l.white as f32);
    (b + (w - b) * 0.5f32.powf(l.gamma as f32 / 100.0)) / 255.0
}

fn byte(f: f32) -> u8 {
    (f * 255.0).round().clamp(0.0, 255.0) as u8
}

impl RollUi {
    /// The channel the panel works on (0 on a B&W roll).
    fn levels_ch(l: &Loaded) -> usize {
        if Self::is_bw(l) { 0 } else { l.levels.as_ref().map_or(0, |v| v.ch) }
    }

    pub(super) fn levels_open(&mut self) {
        let dirty = self.dirty;
        let Some(l) = self.loaded.as_mut() else { return };
        let before = (l.roll_adjust, l.entries.iter().map(|e| e.bx.adjust).collect());
        l.levels = Some(LevelsUi { ch: l.curve_ch, grab: None, pick: None, before, dirty });
        l.redeye = false;
        self.publish_adjust();
    }

    /// Done (`keep`) or Cancel: the panel closes; Cancel puts every frame's settings back.
    pub(super) fn levels_close(&mut self, keep: bool) {
        let epoch = self.epoch;
        let Some(l) = self.loaded.as_mut() else { return };
        let Some(v) = l.levels.take() else { return };
        l.picking = false;
        if !keep {
            let (roll, own) = v.before;
            let roll_changed = l.roll_adjust != roll;
            l.roll_adjust = roll;
            for (i, a) in own.into_iter().enumerate().take(l.entries.len()) {
                if roll_changed || l.entries[i].bx.adjust != a {
                    l.entries[i].bx.adjust = a;
                    l.entries[i].aepoch += 1;
                    Self::queue(l, epoch, i, Level::Thumb);
                }
            }
            self.status = "Levels cancelled.".into();
            self.dirty = v.dirty;
            self.publish_dirty();
            self.queue_view();
            self.refresh_all();
        }
        self.publish_adjust();
        self.publish_flags();
    }

    pub(super) fn levels_select(&mut self, ch: usize) {
        if let Some(v) = self.loaded.as_mut().and_then(|l| l.levels.as_mut()) {
            v.ch = ch.min(3);
            v.grab = None;
        }
        self.publish_levels();
    }

    /// A press on a bar (row 0 input, 1 output) at `f` (0..1): the nearest marker is taken and
    /// moved there.
    pub(super) fn levels_press(&mut self, row: usize, f: f32) {
        if !self.can_adjust() {
            return;
        }
        let a = self.panel_adjust();
        let Some(l) = self.loaded.as_mut() else { return };
        let ch = Self::levels_ch(l);
        let Some(v) = l.levels.as_mut() else { return };
        let lv = a.levels[ch];
        let marks: Vec<(usize, f32)> = if row == 0 {
            vec![(0, lv.black as f32 / 255.0), (1, grey_pos(&lv)), (2, lv.white as f32 / 255.0)]
        } else {
            vec![(0, lv.out_black as f32 / 255.0), (2, lv.out_white as f32 / 255.0)]
        };
        // Equal distances (markers on top of each other): the one that can move that way.
        let best = marks.iter().min_by(|p, q| {
            let (dp, dq) = ((p.1 - f).abs(), (q.1 - f).abs());
            dp.total_cmp(&dq).then(if f < p.1 { p.0.cmp(&q.0) } else { q.0.cmp(&p.0) })
        });
        v.grab = best.map(|m| (row.min(1), m.0));
        self.levels_drag(f);
    }

    /// The grabbed marker follows the pointer (live on the frame view).
    pub(super) fn levels_drag(&mut self, f: f32) {
        let a = self.panel_adjust();
        let Some(l) = self.loaded.as_ref() else { return };
        let ch = Self::levels_ch(l);
        let Some((row, m)) = l.levels.as_ref().and_then(|v| v.grab) else { return };
        let mut lv = a.levels[ch];
        match (row, m) {
            (0, 0) => lv.black = byte(f).min(lv.white.saturating_sub(2)),
            (0, 2) => lv.white = byte(f).max(lv.black.saturating_add(2)),
            (0, _) => {
                let u = ((f * 255.0 - lv.black as f32) / (lv.white - lv.black) as f32).clamp(0.01, 0.99);
                lv.gamma = ((u.ln() / 0.5f32.ln()) * 100.0).round().clamp(GAMMA_MIN as f32, GAMMA_MAX as f32) as u16;
            }
            (_, 0) => lv.out_black = byte(f),
            _ => lv.out_white = byte(f),
        }
        if lv != a.levels[ch] {
            self.adjust_change(move |a| a.levels[ch] = lv, false);
        }
        self.publish_levels();
    }

    /// The pointer let go: the levels as they are now are final (thumbnails, edits.toml).
    pub(super) fn levels_release(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        let ch = Self::levels_ch(l);
        if l.levels.as_mut().and_then(|v| v.grab.take()).is_none() {
            return;
        }
        let lv = self.panel_adjust().levels[ch];
        self.adjust_change(move |a| a.levels[ch] = lv, true);
    }

    /// A number typed into field `k` (0 black, 1 gamma, 2 white, 3 output black, 4 output white).
    pub(super) fn levels_type(&mut self, k: usize, text: &str) {
        if !self.can_adjust() {
            return;
        }
        let Some(l) = self.loaded.as_ref() else { return };
        let ch = Self::levels_ch(l);
        let mut lv = self.panel_adjust().levels[ch];
        let t = text.trim().replace(',', ".");
        if k == 1 {
            match t.parse::<f32>() {
                Ok(g) => lv.gamma = (g * 100.0).round().clamp(GAMMA_MIN as f32, GAMMA_MAX as f32) as u16,
                Err(_) => return self.publish_levels(),
            }
        } else {
            let Ok(n) = t.parse::<f32>() else { return self.publish_levels() };
            let n = n.round().clamp(0.0, 255.0) as u8;
            match k {
                0 => lv.black = n.min(lv.white.saturating_sub(2)),
                2 => lv.white = n.max(lv.black.saturating_add(2)),
                3 => lv.out_black = n,
                _ => lv.out_white = n,
            }
        }
        self.adjust_change(move |a| a.levels[ch] = lv, true);
        self.publish_levels();
    }

    /// Auto: black and white points from the shown frame's tones.
    pub(super) fn levels_auto(&mut self) {
        if !self.can_adjust() {
            return;
        }
        let a = self.panel_adjust();
        let Some(l) = self.loaded.as_ref() else { return };
        let bw = Self::is_bw(l);
        let hist = l.selected.and_then(|i| l.entries.get(i)).and_then(|e| l.hist.as_ref().filter(|(u, _)| *u == e.uid)).map(|(_, h)| h.clone());
        let Some(h) = hist else {
            self.status = "Auto needs the frame on screen: select a frame and try again.".into();
            return self.publish_flags();
        };
        let n = a.levels_auto(&h, bw);
        self.adjust_change(move |a| a.levels = n.levels, true);
        self.status = "Levels set from the frame's darkest and lightest tones.".into();
        self.publish_flags();
    }

    /// An eyedropper armed (or disarmed when it already was): the next click on the frame sets
    /// that point.
    pub(super) fn levels_arm(&mut self, kind: LevelPick) {
        let Some(l) = self.loaded.as_mut() else { return };
        if l.selected.is_none() {
            return;
        }
        let Some(v) = l.levels.as_mut() else { return };
        v.pick = if v.pick == Some(kind) { None } else { Some(kind) };
        l.picking = v.pick.is_some();
        l.redeye = false;
        if l.picking {
            self.status = match kind {
                LevelPick::Black => "Click the darkest spot that should be black.",
                LevelPick::Grey => "Click something that should be grey.",
                LevelPick::White => "Click the lightest spot that should be white.",
            }
            .into();
        }
        self.publish_adjust();
        self.publish_flags();
    }

    /// The shown channel back to neutral.
    pub(super) fn levels_reset(&mut self) {
        let Some(ch) = self.loaded.as_ref().map(Self::levels_ch) else { return };
        self.adjust_change(move |a| a.levels[ch] = Lv::IDENTITY, true);
    }

    /// The panel: open or not, channel, histogram, marker positions, numbers, the armed eyedropper.
    pub(super) fn publish_levels(&self) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        let Some(l) = self.loaded.as_ref().filter(|l| l.levels.is_some()) else {
            g.set_levels_shown(false);
            return;
        };
        g.set_levels_shown(true);
        let ch = Self::levels_ch(l);
        let a = self.panel_adjust();
        let lv = a.levels[ch];
        g.set_levels_channel(ch as i32);
        let names: Vec<SharedString> = ["RGB", "R", "G", "B"]
            .iter()
            .zip(a.levels)
            .map(|(n, v)| if v.is_identity() { (*n).into() } else { format!("{n} \u{2022}").into() })
            .collect();
        set_if_changed(&self.levels_channels, names);
        let hist = l.selected.and_then(|i| l.entries.get(i)).and_then(|e| l.hist.as_ref().filter(|(u, _)| *u == e.uid)).map(|(_, h)| h.clone());
        g.set_levels_hist(hist.map_or_else(|| "M 0 1000 L 1000 1000 Z".into(), |h| super::adjust::hist_path(&h.bins[ch]).into()));
        let (hist_col, end) = match ch {
            1 => ((224, 112, 112, 0x90), (224, 112, 112)),
            2 => ((112, 192, 112, 0x90), (112, 192, 112)),
            3 => ((112, 144, 224, 0x98), (112, 144, 224)),
            _ => ((227, 227, 227, 0x70), (255, 255, 255)),
        };
        g.set_levels_hist_color(slint::Color::from_argb_u8(hist_col.3, hist_col.0, hist_col.1, hist_col.2));
        g.set_levels_out_color(slint::Color::from_rgb_u8(end.0, end.1, end.2));
        g.set_levels_black_pos(lv.black as f32 / 255.0);
        g.set_levels_grey_pos(grey_pos(&lv));
        g.set_levels_white_pos(lv.white as f32 / 255.0);
        g.set_levels_out_black_pos(lv.out_black as f32 / 255.0);
        g.set_levels_out_white_pos(lv.out_white as f32 / 255.0);
        g.set_levels_black_text(lv.black.to_string().into());
        g.set_levels_gamma_text(format!("{}.{:02}", lv.gamma / 100, lv.gamma % 100).into());
        g.set_levels_white_text(lv.white.to_string().into());
        g.set_levels_out_black_text(lv.out_black.to_string().into());
        g.set_levels_out_white_text(lv.out_white.to_string().into());
        g.set_levels_edited(!lv.is_identity());
        let pick = l.levels.as_ref().and_then(|v| v.pick);
        g.set_levels_pick(match pick {
            Some(LevelPick::Black) => 0,
            Some(LevelPick::Grey) => 1,
            Some(LevelPick::White) => 2,
            None => -1,
        });
    }
}
