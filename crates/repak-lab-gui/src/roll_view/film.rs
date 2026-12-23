//! The roll's film: what the Film section shows, and the "Choose film" dialog
//! (docs/design/gui.md §7.6). The dialog's lists are worked out here and made again only when
//! the search, the type or the brand changes.

use repak_lab::roll::FilmName;
use repak_lab::session::mode;

use super::*;
use crate::films::{self, FilmType, Model, Search};
use crate::{FilmBrand, FilmRow};

/// The dialog's type tabs, in order (`None`: all).
const TABS: [Option<FilmType>; 4] = [None, Some(FilmType::ColourNegative), Some(FilmType::BlackAndWhite), Some(FilmType::Slide)];

/// The tab for the type a roll was scanned as.
fn tab_of(f: mode::FilmType) -> usize {
    match f {
        mode::FilmType::Negative => 1,
        mode::FilmType::Bw | mode::FilmType::BwC41 => 2,
        mode::FilmType::Positive => 3,
    }
}

/// A film of the list: brand, type, model and ISO tell it from every other.
type Key = (&'static str, FilmType, &'static str, Option<u32>);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Row {
    Head(String),
    /// The film and its codes.
    Film(Key, Vec<(u8, u8)>),
}

/// The type tab and brand chosen; no brand: all of them (search), or the likeliest one.
#[derive(Debug, Clone, Copy)]
struct Shown {
    tab: usize,
    brand: Option<&'static str>,
}

/// The open dialog.
#[derive(Debug)]
pub(super) struct FilmDialog {
    detected: Option<(u8, u8)>,
    /// The roll's film as it stands, if it is in the list, and the brand to open on.
    start: Option<Key>,
    start_brand: Option<&'static str>,
    /// What is shown without a search, and with one (which starts over all types and brands).
    browse: Shown,
    found: Shown,
    text: String,
    /// The arrow keys move in the brand list.
    in_brands: bool,
    brands: Vec<(&'static str, usize)>,
    rows: Vec<Row>,
    sel: Option<Key>,
}

impl FilmDialog {
    fn new(film: &FilmChoice, detected: Option<(u8, u8)>, tab: usize) -> FilmDialog {
        let code = match *film {
            FilmChoice::FromScan => detected,
            FilmChoice::Code(p, g, _) => Some((p, g)),
            FilmChoice::Unknown | FilmChoice::Other(_) => None,
        };
        let name = match film.chosen() {
            Some(n) => Some((n.name.clone(), n.iso)),
            None => code.and_then(|(p, g)| films::named(p, g)).map(|(n, i)| (n.to_string(), i)),
        };
        // The films on the roll's code (for a film without a code: all such films): the one of
        // that name, else (a common name) the likeliest brand.
        let mine: Vec<&'static Model> = films::models().iter().filter(|m| name.is_some() && m.code == code).collect();
        let start = mine.iter().copied().find(|m| Some((m.full_name(), m.iso)) == name);
        let near = start.or_else(|| mine.iter().copied().min_by_key(|m| (TABS[tab] != Some(m.kind), !m.current)));
        let mut d = FilmDialog {
            detected,
            start: start.map(|m| (m.brand, m.kind, m.name, m.iso)),
            start_brand: near.map(|m| m.brand),
            browse: Shown { tab, brand: None },
            found: Shown { tab: 0, brand: None },
            text: String::new(),
            in_brands: false,
            brands: Vec::new(),
            rows: Vec::new(),
            sel: None,
        };
        d.update();
        d
    }

    fn searching(&self) -> bool {
        !self.text.trim().is_empty()
    }

    fn shown(&mut self) -> &mut Shown {
        if self.searching() { &mut self.found } else { &mut self.browse }
    }

    /// The brand and film lists for the search, type and brand as they are now.
    fn update(&mut self) {
        let searching = self.searching();
        let Shown { tab, brand } = *self.shown();
        let groups = films::group(&Search { text: self.text.clone(), kind: TABS[tab] }.run());
        self.brands = groups.iter().map(|g| (g.brand, g.types.iter().map(|t| t.1.len()).sum())).collect();
        let listed = |b: Option<&'static str>| b.filter(|b| self.brands.iter().any(|x| x.0 == *b));
        let brand = match listed(brand) {
            None if !searching => listed(self.start_brand).or(self.brands.first().map(|b| b.0)),
            b => b,
        };
        self.shown().brand = brand;
        self.rows.clear();
        for g in groups.into_iter().filter(|g| brand.is_none_or(|b| b == g.brand)) {
            for (kind, films) in g.types {
                let head = if searching { format!("{} \u{b7} {}", g.brand, kind.label()) } else { kind.label().to_string() };
                self.rows.push(Row::Head(head.to_uppercase()));
                self.rows.extend(films.into_iter().map(|e| Row::Film((g.brand, kind, e.name, e.iso), e.codes)));
            }
        }
        if self.row_of(self.sel).is_none() {
            // Back to the roll's film; a search takes its first find, so that Enter uses it.
            let first = || self.rows.iter().find_map(|r| if let Row::Film(k, _) = r { Some(*k) } else { None });
            self.sel = self.row_of(self.start).and(self.start).or_else(|| if searching { first() } else { None });
        }
    }

    fn row_of(&self, k: Option<Key>) -> Option<usize> {
        self.rows.iter().position(|r| matches!(r, Row::Film(x, _) if Some(*x) == k))
    }

    /// The brand list as shown: a search has "All brands" first; a divider goes between the
    /// well-known makers and the others.
    fn brand_rows(&self) -> Vec<FilmBrand> {
        let row = |name: &str, count: usize, divider: bool| FilmBrand { name: name.into(), count: count as i32, divider };
        let mut v = Vec::with_capacity(self.brands.len() + 1);
        if self.searching() && !self.brands.is_empty() {
            v.push(row("All brands", self.brands.iter().map(|b| b.1).sum(), false));
        }
        let others = self.brands.iter().position(|b| !films::is_maker(b.0));
        v.extend(self.brands.iter().enumerate().map(|(i, b)| row(b.0, b.1, i > 0 && Some(i) == others)));
        v
    }

    fn brand_row(&self) -> Option<usize> {
        let first = usize::from(self.searching());
        let b = if self.searching() { self.found.brand } else { self.browse.brand };
        match b {
            Some(b) => self.brands.iter().position(|x| x.0 == b).map(|i| i + first),
            None => (first == 1 && !self.brands.is_empty()).then_some(0),
        }
    }

    fn set_text(&mut self, t: &str) {
        self.text = t.to_string();
        if !self.searching() {
            // The next search covers everything again.
            self.found = Shown { tab: 0, brand: None };
        }
        self.in_brands = false;
        self.update();
    }

    fn set_tab(&mut self, tab: usize) {
        self.shown().tab = tab.min(TABS.len() - 1);
        self.update();
    }

    fn set_brand(&mut self, row: usize) {
        let brand = match self.searching() {
            true if row == 0 => None,
            s => match self.brands.get(row - usize::from(s)) {
                Some(b) => Some(b.0),
                None => return,
            },
        };
        self.shown().brand = brand;
        self.update();
    }

    fn select(&mut self, row: usize) {
        if let Some(Row::Film(k, _)) = self.rows.get(row) {
            self.sel = Some(*k);
            self.in_brands = false;
        }
    }

    /// An arrow key, up or down: the next film (over the headings), or the next brand when the
    /// arrows are in the brand list. True when the lists changed.
    fn step(&mut self, down: bool) -> bool {
        if self.in_brands {
            let n = self.brands.len() + usize::from(self.searching());
            let at = self.brand_row().unwrap_or(0);
            let to = if down { at + 1 } else { at.saturating_sub(1) };
            if to < n && to != at {
                self.set_brand(to);
                return true;
            }
            return false;
        }
        let films: Vec<usize> = (0..self.rows.len()).filter(|&i| matches!(self.rows[i], Row::Film(..))).collect();
        let at = self.row_of(self.sel).and_then(|r| films.iter().position(|&i| i == r));
        let to = match at {
            Some(i) if down => i + 1,
            Some(i) => i.saturating_sub(1),
            None => 0,
        };
        if let Some(&r) = films.get(to) {
            self.select(r);
        }
        false
    }

    /// What using the selected film means for the roll: the film as read when it is that one,
    /// else its code (the one read when the film is on it) with its name, or its name alone when
    /// it has no code.
    fn choice(&self) -> Option<FilmChoice> {
        let Row::Film((brand, _, name, iso), codes) = &self.rows[self.row_of(self.sel)?] else { return None };
        let read = self.detected.filter(|c| codes.contains(c));
        let name = films::full_name(brand, name);
        let Some((p, g)) = read.or(codes.first().copied()) else {
            return Some(FilmChoice::Other(Some(FilmName { name, iso: *iso })));
        };
        if read.is_some() && films::named(p, g) == Some((&name, *iso)) {
            return Some(FilmChoice::FromScan);
        }
        Some(FilmChoice::Code(p, g, Some(FilmName { name, iso: *iso })))
    }

    /// The words over an empty list.
    fn empty_text(&self) -> String {
        if !self.rows.is_empty() {
            return String::new();
        }
        let t = self.text.trim();
        match TABS[self.found.tab] {
            Some(k) => format!("No {} film matches \u{201c}{t}\u{201d}. All looks through every type.", k.label().to_lowercase()),
            None => format!("No film matches \u{201c}{t}\u{201d}. Try fewer words, the brand, the ISO, or the DX code on the cartridge or film edge, such as 95-13."),
        }
    }
}

/// What the Film section shows.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct FilmPanel {
    pub name: String,
    pub iso: String,
    /// "Detected", "Chosen" or nothing.
    pub tag: &'static str,
    /// The roll has a film to change; without one the button asks to choose.
    pub has_film: bool,
    /// "Use detected" goes back to the film read.
    pub use_detected: bool,
    /// What the film does to Kodak's colour (colour negative only).
    pub note: &'static str,
}

impl FilmPanel {
    fn new(film: &FilmChoice, meta: Option<(String, Option<u32>)>, detected: Option<(u8, u8)>, kodak: bool) -> FilmPanel {
        let (name, has_film) = match *film {
            FilmChoice::Unknown => ("No film".to_string(), false),
            FilmChoice::Other(ref n) => (n.as_ref().map_or_else(|| "Not listed".to_string(), |n| n.name.clone()), true),
            FilmChoice::FromScan if detected.is_none() => ("No film detected".to_string(), false),
            FilmChoice::FromScan | FilmChoice::Code(..) => {
                let code = if let FilmChoice::Code(p, g, _) = *film { (p, g) } else { detected.unwrap_or_default() };
                (meta.as_ref().map_or_else(|| format!("Film code {}-{}", code.0, code.1), |m| m.0.clone()), true)
            }
        };
        let read = *film == FilmChoice::FromScan;
        FilmPanel {
            name,
            iso: meta.and_then(|m| m.1).map(|i| format!("ISO {i}")).unwrap_or_default(),
            tag: match (read, has_film) {
                (true, false) => "",
                (true, true) => "Detected",
                (false, _) => "Chosen",
            },
            has_film,
            use_detected: !read && detected.is_some(),
            note: match (kodak, has_film, read) {
                (false, ..) => "",
                (true, false, _) => "Without a film Kodak's roll correction skips its film step, which leaves strong colour casts. Choose the film to restore it.",
                (true, true, true) => "Kodak's roll correction runs its film step for the film detected.",
                (true, true, false) => "Kodak's roll correction runs its film step for the film you chose.",
            },
        }
    }
}

/// The Film section's default adjustments.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct DefaultPanel {
    /// The roll's adjustments are the film's default.
    pub in_use: bool,
    pub can_save: bool,
    pub can_remove: bool,
    /// The film has a default and the roll's adjustments are not it.
    pub can_use: bool,
    /// Frames with adjustments of their own, which "Use film default" leaves as they are.
    pub own_frames: usize,
    /// Saving takes the shown frame's own adjustments, not the roll's.
    pub frame: bool,
}

/// The roll's adjustments (and `Loaded::auto_adjust`) after a change to a film whose default is
/// `start`: still as the app gave them (`auto`) and no frame with its own, they become `start`;
/// anything the user made stays.
fn adjust_for_film(now: Adjust, auto: Option<Adjust>, own: bool, start: Adjust) -> (Adjust, Option<Adjust>) {
    if !own && auto == Some(now) { (start, Some(start)) } else { (now, auto) }
}

impl RollUi {
    pub(super) fn film_panel(l: &Loaded) -> FilmPanel {
        let roll = &l.ctx.roll;
        FilmPanel::new(&l.film, export::film_meta(roll, &l.film), export::detected_code(roll), l.ctx.kd.is_some() && !Self::is_slide(l))
    }

    /// The film choice changes: saved with the roll's edits; the roll balance is made again. On
    /// a roll whose adjustments are as the app gave them, the new film's default takes over.
    pub(super) fn set_film(&mut self, choice: FilmChoice) {
        let epoch = self.epoch;
        let Some(l) = self.loaded.as_mut() else { return };
        if l.film != choice {
            l.film = choice;
            let start = self.defaults.start(film_defaults::Key::of(&l.ctx.roll, &l.film).as_ref());
            let own = l.entries.iter().any(|e| e.bx.adjust.is_some());
            let before = l.roll_adjust;
            (l.roll_adjust, l.auto_adjust) = adjust_for_film(before, l.auto_adjust, own, start);
            // The noise reduction also depends on the film's speed.
            let noisy = l.entries.iter().any(|e| e.bx.adjust.unwrap_or(l.roll_adjust).noise > 0);
            if l.roll_adjust != before || noisy {
                l.cache.clear();
                for i in 0..l.entries.len() {
                    l.entries[i].aepoch += 1;
                    Self::queue(l, epoch, i, Level::Thumb);
                }
                self.queue_view();
            }
            self.mark_dirty();
            self.geometry_changed();
            if let Some(l) = self.loaded.as_mut() {
                l.bal_due = Some(Instant::now());
            }
            self.export_refresh();
            self.publish_adjust();
        }
        self.publish_flags();
    }

    /// What the Film section offers for the film's default adjustments.
    pub(super) fn default_panel(&self) -> DefaultPanel {
        let Some(l) = &self.loaded else { return DefaultPanel::default() };
        let Some(key) = film_defaults::Key::of(&l.ctx.roll, &l.film) else { return DefaultPanel::default() };
        let (now, frame) = Self::default_values(l);
        let default = self.defaults.get(&key);
        DefaultPanel {
            in_use: default == Some(l.roll_adjust),
            // Neutral adjustments are no default ("Remove default" takes one away).
            can_save: !now.is_none() && default != Some(now),
            can_remove: default.is_some(),
            can_use: default.is_some_and(|d| d != l.roll_adjust),
            own_frames: l.entries.iter().filter(|e| e.bx.adjust.is_some()).count(),
            frame,
        }
    }

    /// The adjustments "Save as default" takes: the shown frame's own (true), else the roll's.
    fn default_values(l: &Loaded) -> (Adjust, bool) {
        match l.selected.and_then(|i| l.entries[i].bx.adjust) {
            Some(a) => (a, true),
            None => (l.roll_adjust, false),
        }
    }

    /// "Save as default for this film": for new rolls; this roll stays as it is.
    pub(super) fn film_save_default(&mut self) {
        let Some(a) = self.loaded.as_ref().map(|l| Self::default_values(l).0) else { return };
        self.film_set_default(&a, "Saved: new rolls of this film start with these adjustments.");
    }

    /// "Use film default": the roll's adjustments become the film's default, on a roll that
    /// already has others; frames with their own keep them.
    pub(super) fn film_use_default(&mut self) {
        let epoch = self.epoch;
        let Some(l) = self.loaded.as_mut() else { return };
        let Some(d) = film_defaults::Key::of(&l.ctx.roll, &l.film).and_then(|k| self.defaults.get(&k)) else { return };
        if l.roll_adjust == d {
            return;
        }
        l.roll_adjust = d;
        l.auto_adjust = Some(d);
        for i in 0..l.entries.len() {
            let e = &mut l.entries[i];
            if e.bx.adjust == Some(d) {
                e.bx.adjust = None;
            }
            if e.bx.adjust.is_none() {
                e.aepoch += 1;
                Self::queue(l, epoch, i, Level::Thumb);
            }
        }
        self.status = "The roll now has this film's default adjustments.".into();
        self.queue_view();
        self.mark_dirty();
        self.publish_adjust();
        self.refresh_all();
        self.publish_flags();
    }

    pub(super) fn film_remove_default(&mut self) {
        self.film_set_default(&Adjust::NONE, "Default removed: new rolls of this film start neutral.");
    }

    fn film_set_default(&mut self, a: &Adjust, done: &str) {
        let Some(l) = self.loaded.as_ref() else { return };
        let Some(key) = film_defaults::Key::of(&l.ctx.roll, &l.film) else { return };
        let r = match &self.films_dir {
            Some(d) => FilmDefaults::save(d, &key, a),
            None => Err("there is no settings folder".into()),
        };
        self.status = match r {
            Ok(d) => {
                self.defaults = d;
                done.into()
            }
            Err(e) => format!("The film default was not saved: {e}"),
        };
        self.publish_flags();
    }

    pub(super) fn film_open(&mut self) {
        let Some(l) = self.loaded.as_ref() else { return };
        let roll = &l.ctx.roll;
        self.film_dialog = Some(FilmDialog::new(&l.film, export::detected_code(roll), tab_of(roll.mode.film)));
        self.publish_film_lists();
        if let Some(w) = self.win.upgrade() {
            w.global::<RollState>().set_film_dialog(true);
        }
    }

    pub(super) fn film_close(&mut self) {
        self.film_dialog = None;
        if let Some(w) = self.win.upgrade() {
            w.global::<RollState>().set_film_dialog(false);
        }
    }

    /// Something in the open dialog changed what it lists.
    fn film_change(&mut self, f: impl FnOnce(&mut FilmDialog)) {
        if let Some(d) = self.film_dialog.as_mut() {
            f(d);
            self.publish_film_lists();
        }
    }

    pub(super) fn film_search(&mut self, t: &str) {
        self.film_change(|d| d.set_text(t));
    }

    pub(super) fn film_tab(&mut self, i: usize) {
        self.film_change(|d| d.set_tab(i));
    }

    pub(super) fn film_brand(&mut self, i: usize) {
        self.film_change(|d| d.set_brand(i));
    }

    pub(super) fn film_select(&mut self, i: usize) {
        if let Some(d) = self.film_dialog.as_mut() {
            d.select(i);
            self.publish_film_marks();
        }
    }

    pub(super) fn film_step(&mut self, down: bool) {
        let Some(d) = self.film_dialog.as_mut() else { return };
        if d.step(down) { self.publish_film_lists() } else { self.publish_film_marks() }
    }

    /// Left / right arrow: into the brand list and back.
    pub(super) fn film_side(&mut self, brands: bool) {
        if let Some(d) = self.film_dialog.as_mut() {
            d.in_brands = brands;
            self.publish_film_marks();
        }
    }

    /// "Use this film" (Enter, a double click).
    pub(super) fn film_use(&mut self) {
        if let Some(c) = self.film_dialog.as_ref().and_then(FilmDialog::choice) {
            self.film_close();
            self.set_film(c);
        }
    }

    /// "My film isn't listed": no film name; colour negative keeps Kodak's film step.
    pub(super) fn film_not_listed(&mut self) {
        self.film_close();
        self.set_film(FilmChoice::Other(None));
    }

    fn publish_film_lists(&self) {
        let (Some(d), Some(win)) = (&self.film_dialog, self.win.upgrade()) else { return };
        let g = win.global::<RollState>();
        let row = |r: &Row| match r {
            Row::Head(t) => FilmRow { head: true, text: t.into(), ..Default::default() },
            Row::Film((brand, _, name, iso), codes) => FilmRow {
                head: false,
                // A model that is only a number reads better with its brand ("Kentmere 400").
                text: if name.starts_with(|c: char| c.is_ascii_digit()) { films::full_name(brand, name).into() } else { (*name).into() },
                iso: iso.map(|i| format!("ISO {i}")).unwrap_or_default().into(),
                detected: d.detected.is_some_and(|c| codes.contains(&c)),
            },
        };
        set_if_changed(&self.film_rows, d.rows.iter().map(row).collect());
        set_if_changed(&self.film_brands, d.brand_rows());
        if g.get_film_search() != d.text.as_str() {
            g.set_film_search(d.text.as_str().into());
        }
        g.set_film_tab(if d.searching() { d.found.tab } else { d.browse.tab } as i32);
        g.set_film_empty(d.empty_text().into());
        g.set_film_lists(g.get_film_lists() + 1);
        self.publish_film_marks();
    }

    /// The selected rows and where the arrow keys are.
    fn publish_film_marks(&self) {
        let (Some(d), Some(win)) = (&self.film_dialog, self.win.upgrade()) else { return };
        let g = win.global::<RollState>();
        let at = |r: Option<usize>| r.map_or(-1, |r| r as i32);
        g.set_film_brand_row(at(d.brand_row()));
        g.set_film_row(at(d.row_of(d.sel)));
        g.set_film_in_brands(d.in_brands);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chosen(p: u8, g: u8, name: &str, iso: u32) -> FilmChoice {
        FilmChoice::Code(p, g, Some(FilmName { name: name.into(), iso: Some(iso) }))
    }

    /// Opening, browsing, searching and using a film.
    #[test]
    fn choosing_a_film() {
        // A B&W roll read as HP5 Plus opens on it.
        let mut d = FilmDialog::new(&FilmChoice::FromScan, Some((109, 9)), 2);
        assert_eq!((d.browse.brand, d.sel.map(|k| k.2)), (Some("Ilford"), Some("HP5 Plus")));
        assert_eq!(d.choice(), Some(FilmChoice::FromScan));
        assert_eq!(d.brand_rows().iter().filter(|b| b.divider).count(), 1);
        // A search covers every type and brand, the first find selected; the tab narrows it.
        d.set_text("portra");
        assert!(d.found.tab == 0 && d.brands[0].0 == "Kodak" && d.brand_rows()[0].name == "All brands");
        let first = d.row_of(d.sel).unwrap();
        assert_eq!(first, 1);
        d.step(true);
        assert_eq!(d.row_of(d.sel), Some(2));
        d.set_text("portra 160 95-14");
        assert_eq!(d.choice(), Some(chosen(95, 14, "Kodak Portra 160", 160)));
        d.set_tab(3);
        assert!(d.rows.is_empty() && d.choice().is_none() && d.empty_text().contains("slide"));
        // Without it the dialog is back where it was.
        d.set_text("");
        assert_eq!((d.browse.tab, d.browse.brand, d.sel), (2, Some("Ilford"), d.start));
        d.in_brands = true;
        assert!(d.step(true) && d.browse.brand != Some("Ilford") && d.sel.is_none());
        // No film: the first maker.
        let none = FilmDialog::new(&FilmChoice::FromScan, None, 1);
        assert_eq!((none.browse.brand, none.sel), (Some("Kodak"), None));
    }

    /// Two films on one code keep their own names.
    #[test]
    fn films_on_a_shared_code() {
        let mut d = FilmDialog::new(&FilmChoice::FromScan, Some((110, 10)), 2);
        assert_eq!((d.browse.brand, d.sel), (Some("Kentmere"), None));
        assert!(d.choice().is_none());
        d.set_text("kentmere 400 110-10");
        let c = d.choice().unwrap();
        assert_eq!(c, chosen(110, 10, "Kentmere 400", 400));
        assert_eq!(FilmDialog::new(&c, Some((110, 10)), 2).choice(), Some(c));
    }

    /// Another film brings its default only while the adjustments are as the app gave them.
    #[test]
    fn film_change_and_defaults() {
        let a = Adjust { brightness: 2, ..Adjust::NONE };
        let b = Adjust { noise: 30, ..Adjust::NONE };
        let none = Adjust::NONE;
        assert_eq!(adjust_for_film(none, Some(none), false, a), (a, Some(a)));
        assert_eq!(adjust_for_film(a, Some(a), false, b), (b, Some(b)));
        assert_eq!(adjust_for_film(a, Some(a), false, none), (none, Some(none)));
        // Changed by the user, reset by the user, a frame with its own, saved with the roll.
        assert_eq!(adjust_for_film(b, Some(a), false, none).0, b);
        assert_eq!(adjust_for_film(none, Some(a), false, b).0, none);
        assert_eq!(adjust_for_film(a, Some(a), true, b).0, a);
        assert_eq!(adjust_for_film(a, None, false, b).0, a);
    }

    /// A film without a DX code is found by its name, kept by it, and the dialog opens on it.
    #[test]
    fn film_without_a_code() {
        let mut d = FilmDialog::new(&FilmChoice::FromScan, Some((109, 9)), 1);
        d.set_text("cinestill 800");
        let c = d.choice().unwrap();
        assert_eq!(c, FilmChoice::Other(Some(FilmName { name: "CineStill 800T".into(), iso: Some(800) })));
        let again = FilmDialog::new(&c, None, 1);
        assert_eq!((again.browse.brand, again.choice()), (Some("CineStill"), Some(c.clone())));
        let p = FilmPanel::new(&c, Some(("CineStill 800T".into(), Some(800))), None, true);
        assert_eq!((p.name.as_str(), p.iso.as_str(), p.tag, p.has_film), ("CineStill 800T", "ISO 800", "Chosen", true));
    }

    /// The Film section for a film read, one chosen, none, and the choices of older rolls.
    #[test]
    fn film_section() {
        let hp5 = || Some(("Ilford HP5 Plus".to_string(), Some(400)));
        let p = |f: &FilmChoice, m, d| FilmPanel::new(f, m, d, true);
        let read = p(&FilmChoice::FromScan, hp5(), Some((109, 9)));
        assert_eq!((read.name.as_str(), read.iso.as_str(), read.tag, read.use_detected), ("Ilford HP5 Plus", "ISO 400", "Detected", false));
        let own = p(&FilmChoice::Code(109, 9, None), hp5(), Some((1, 3)));
        assert_eq!((own.tag, own.use_detected, own.has_film), ("Chosen", true, true));
        let none = p(&FilmChoice::FromScan, None, None);
        assert_eq!((none.name.as_str(), none.tag, none.has_film), ("No film detected", "", false));
        assert!(none.note.starts_with("Without a film"));
        assert_eq!(p(&FilmChoice::Unknown, None, None).name, "No film");
        assert_eq!(p(&FilmChoice::Other(None), None, None).name, "Not listed");
        assert_eq!(FilmPanel::new(&FilmChoice::FromScan, None, None, false).note, "");
    }
}
