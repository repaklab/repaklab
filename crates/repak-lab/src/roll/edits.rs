//! A roll's frame boxes and orientation choices, and the `edits.toml` file that keeps them
//! (docs/design/gui.md §4.6). The auto framing's `frames.toml` is only ever read; `strip.raw` is
//! never touched. Orientation is a display/output choice applied to the frame image when it is
//! made.

use std::path::Path;

use super::RollError;
use crate::adjust::{Adjust, CONTROLS, LATER_CONTROLS};
use crate::frames::{Choice, Framing};
use crate::redeye::{Eye, RedEyes};

/// File name of the user's boxes and orientation in the packed roll (at its root).
pub const EDITS_FILE: &str = "edits.toml";
/// Where a scan more sets the roll's edits aside (the new strips can move its roll lines).
pub const EDITS_BEFORE_MORE_FILE: &str = "edits-before-more.toml";
const FORMAT: &str = "repak-lab edits";

/// `{ quarter_turns = 2, mirror = true }`.
fn orient_toml(o: Orient) -> String {
    format!("{{ quarter_turns = {}, mirror = {} }}", o.quarter_turns, o.mirror)
}

/// An adjustment set as an inline table: the non-zero controls, then the non-default curves as
/// `[[x, y], ...]` points (0..255), then (`with_levels`) the non-default levels; `{}` = all neutral.
fn adjust_toml(a: &Adjust, with_levels: bool) -> String {
    use crate::adjust::CURVE_KEYS;
    let mut v: Vec<String> = (0..CONTROLS.len()).filter(|&k| a.get(k) != 0).map(|k| format!("{} = {}", CONTROLS[k].key, a.get(k))).collect();
    for (c, key) in a.curves.iter().zip(CURVE_KEYS) {
        if !c.is_identity() {
            let p: Vec<String> = c.points().iter().map(|p| format!("[{}, {}]", p.0, p.1)).collect();
            v.push(format!("{key} = [{}]", p.join(", ")));
        }
    }
    if with_levels {
        v.extend(levels_pairs(a));
    }
    if v.is_empty() { "{}".into() } else { format!("{{ {} }}", v.join(", ")) }
}

/// `levels_rgb = [black, gamma x 100, white, out_black, out_white]` for each non-default channel.
fn levels_pairs(a: &Adjust) -> Vec<String> {
    use crate::adjust::LEVEL_KEYS;
    let list = |l: &crate::adjust::Level| l.to_array().map(|x| x.to_string()).join(", ");
    a.levels.iter().zip(LEVEL_KEYS).filter(|(l, _)| !l.is_identity()).map(|(l, key)| format!("{key} = [{}]", list(l))).collect()
}

fn adjust_from(t: &toml::Table) -> Result<Adjust, String> {
    let mut a = Adjust::NONE;
    for (k, v) in t {
        adjust_key(&mut a, k, v)?;
    }
    Ok(a)
}

/// Sets the control or curve `k` of `a` from its value in an adjust table.
fn adjust_key(a: &mut Adjust, k: &str, v: &toml::Value) -> Result<(), String> {
    use crate::adjust::{CURVE_KEYS, Curve, LEVEL_KEYS, Level};
    if let Some(c) = LEVEL_KEYS.iter().position(|x| *x == k) {
        let n: Option<Vec<i64>> = v.as_array().ok_or(format!("{k}: not a list"))?.iter().map(toml::Value::as_integer).collect();
        a.levels[c] = Level::from_array(&n.ok_or(format!("{k}: not numbers"))?).map_err(|e| format!("{k}: {e}"))?;
        return Ok(());
    }
    if let Some(c) = CURVE_KEYS.iter().position(|x| *x == k) {
        let pts: Option<Vec<(u8, u8)>> = v
            .as_array()
            .ok_or(format!("{k}: not a list of points"))?
            .iter()
            .map(|p| {
                let p = p.as_array()?;
                let n = |i: usize| p.get(i)?.as_integer().and_then(|x| u8::try_from(x).ok());
                Some((n(0)?, n(1)?))
            })
            .collect();
        a.curves[c] = Curve::from_points(&pts.ok_or(format!("{k}: bad point"))?);
        return Ok(());
    }
    let i = CONTROLS.iter().position(|c| c.key == k).ok_or_else(|| format!("unknown adjustment {k:?}"))?;
    let x = v.as_integer().and_then(|x| i16::try_from(x).ok()).ok_or_else(|| format!("bad value for {k}"))?;
    a.set(i, x);
    Ok(())
}

/// The settings as a TOML table (the app's per-film defaults, `films.toml`): the keys of an
/// adjust table in edits.toml, and `noise`.
pub fn adjust_to_table(a: &Adjust) -> toml::Table {
    let t: Option<toml::Table> = format!("a = {}", adjust_toml(a, true)).parse().ok();
    t.and_then(|mut t| t.remove("a")).and_then(|v| v.as_table().cloned()).unwrap_or_default()
}

/// [`adjust_to_table`] read back; keys and values it does not know are left out.
pub fn adjust_from_table(t: &toml::Table) -> Adjust {
    let mut a = Adjust::NONE;
    for (k, v) in t {
        let _ = adjust_key(&mut a, k, v);
    }
    a
}

/// The edits.toml keys of `a`: `{prefix}adjust` (the adjust table) and beside it, when they are
/// not 0, the controls that came later ([`LATER_CONTROLS`]) as `{prefix}noise`, ... and the
/// levels as `{prefix}levels_rgb`, ... Older versions of the app refuse a roll whose adjust
/// table has a control they do not know, but pass over other keys.
fn adjust_lines(prefix: &str, a: &Adjust) -> String {
    let mut table = *a;
    LATER_CONTROLS.for_each(|k| table.set(k, 0));
    let mut t = format!("{prefix}adjust = {}\n", adjust_toml(&table, false));
    for k in LATER_CONTROLS.filter(|&k| a.get(k) != 0) {
        t.push_str(&format!("{prefix}{} = {}\n", CONTROLS[k].key, a.get(k)));
    }
    for line in levels_pairs(a) {
        t.push_str(&format!("{prefix}{line}\n"));
    }
    t
}

/// Reads [`adjust_lines`]; `None` without the adjust table.
fn adjust_read(t: &toml::Table, prefix: &str) -> Result<Option<Adjust>, String> {
    let key = format!("{prefix}adjust");
    let Some(v) = t.get(&key) else { return Ok(None) };
    let mut a = adjust_from(v.as_table().ok_or_else(|| format!("{key}: not a table"))?).map_err(|x| format!("{key}: {x}"))?;
    for key in CONTROLS[LATER_CONTROLS].iter().map(|c| c.key).chain(crate::adjust::LEVEL_KEYS) {
        if let Some(n) = t.get(&format!("{prefix}{key}")) {
            adjust_key(&mut a, key, n)?;
        }
    }
    Ok(Some(a))
}

fn orient_from(v: &toml::Value) -> Result<Orient, String> {
    let t = v.as_table().ok_or("orient: not a table")?;
    let q = t.get("quarter_turns").and_then(toml::Value::as_integer).filter(|q| (0..4).contains(q)).ok_or("orient: quarter_turns 0..3")?;
    let m = t.get("mirror").and_then(toml::Value::as_bool).ok_or("orient: mirror true/false")?;
    Ok(Orient { quarter_turns: q as u8, mirror: m })
}

/// How a frame image is turned for display and export: mirrored left-right first (if set), then
/// rotated clockwise by `quarter_turns` (0-3). Frame images are made with the film travelling
/// left to right and pixel 0 at the top (as the `frames` TIFFs).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Orient {
    pub quarter_turns: u8,
    pub mirror: bool,
}

impl Orient {
    /// The standard orientation of a new roll: the film fed as Kodak's instructions say (DX
    /// barcode at the top) gives frame images that are a top-to-bottom mirror of the scene; Kodak's
    /// saved files are our frames with the rows reversed, and text in them reads correctly
    /// (work/reports/kodak-compare.txt, kodak-match.txt item 5: "BEWARE SNAKES" lettering).
    /// Mirror left-right then 180 degrees = rows reversed. Presentation only: strip.raw and the
    /// CLI's frame files stay as scanned.
    pub const STANDARD: Orient = Orient {
        quarter_turns: 2,
        mirror: true,
    };

    /// The standard orientation of a roll read backward (DX numbers falling along the strip:
    /// barcode down, tail first, i.e. the strip turned 180 degrees in its plane): STANDARD turned
    /// 180 degrees = mirrored left-right only. Checked on a real barcode-down roll
    /// (work/reports/roll-orient.txt: a "NO ENTRY" sign reads correctly only with this).
    pub const STANDARD_BACKWARD: Orient = Orient {
        quarter_turns: 0,
        mirror: true,
    };

    /// The standard orientation for a roll read forward or backward.
    pub fn standard(backward: bool) -> Orient {
        if backward { Orient::STANDARD_BACKWARD } else { Orient::STANDARD }
    }

    /// This orientation turned 180 degrees (a strip fed the other way round; a half turn commutes
    /// with every turn and mirror, so it can be applied before or after the user's changes).
    pub fn half_turned(self) -> Orient {
        self.rotated(true).rotated(true)
    }

    /// The vertical part of this orientation, as the roll's strip overview can show it (the strip
    /// stays horizontal there): true when the turned frame has the strip's pixel 0 at the bottom.
    /// Exact for half turns (0 / 2 quarter turns); a quarter-turned roll takes the orientation
    /// one quarter turn counter-clockwise back.
    pub fn flips_rows(self) -> bool {
        matches!(self.quarter_turns % 4, 2 | 3)
    }

    /// The orientation after the user turns the displayed image a quarter turn.
    pub fn rotated(self, clockwise: bool) -> Orient {
        let d = if clockwise { 1 } else { 3 };
        Orient {
            quarter_turns: (self.quarter_turns + d) % 4,
            mirror: self.mirror,
        }
    }

    /// The orientation after the user mirrors the displayed image left-right.
    pub fn mirrored(self) -> Orient {
        Orient {
            quarter_turns: (4 - self.quarter_turns % 4) % 4,
            mirror: !self.mirror,
        }
    }

    /// Where a point of the turned image lies in the image before turning, both as fractions
    /// 0..1 of width and height (the inverse of [`Self::apply`]; the neutral picker).
    pub fn source_frac(self, fx: f64, fy: f64) -> (f64, f64) {
        let (mut x, mut y) = (fx, fy);
        for _ in 0..self.quarter_turns % 4 {
            // Undo one clockwise turn: the turned image's (x', y') came from (y', 1 - x').
            (x, y) = (y, 1.0 - x);
        }
        if self.mirror {
            x = 1.0 - x;
        }
        (x, y)
    }

    /// Where a point of the image before turning lies in the turned image (fractions; the
    /// inverse of [`Self::source_frac`]).
    pub fn shown_frac(self, fx: f64, fy: f64) -> (f64, f64) {
        let (mut x, mut y) = (if self.mirror { 1.0 - fx } else { fx }, fy);
        for _ in 0..self.quarter_turns % 4 {
            (x, y) = (1.0 - y, x);
        }
        (x, y)
    }

    /// Turns a `w` x `h` image of 3-channel pixels (row-major, interleaved). Returns the new
    /// width, height and data.
    pub fn apply<T: Copy>(self, data: &[T], w: usize, h: usize) -> (usize, usize, Vec<T>) {
        assert_eq!(data.len(), w * h * 3);
        let mut cur: Vec<T> = if self.mirror {
            let mut v = Vec::with_capacity(data.len());
            for row in data.chunks_exact(w * 3) {
                for px in row.chunks_exact(3).rev() {
                    v.extend_from_slice(px);
                }
            }
            v
        } else {
            data.to_vec()
        };
        let (mut cw, mut ch) = (w, h);
        for _ in 0..self.quarter_turns % 4 {
            // Clockwise: new (x', y') = old (y, ch - 1 - x'), new size ch x cw.
            let mut v = Vec::with_capacity(cur.len());
            for y2 in 0..cw {
                for x2 in 0..ch {
                    let i = ((ch - 1 - x2) * cw + y2) * 3;
                    v.extend_from_slice(&cur[i..i + 3]);
                }
            }
            cur = v;
            std::mem::swap(&mut cw, &mut ch);
        }
        (cw, ch, cur)
    }
}

/// Where a box came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// From the auto framing (geometry as `frames.toml` or the library's framing gives it).
    Auto,
    /// Made or changed by the user.
    User,
}

/// One frame box: registered strip lines and pixels, inclusive, as in `frames.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameBox {
    pub first_line: usize,
    pub last_line: usize,
    pub first_px: usize,
    pub last_px: usize,
    pub origin: Origin,
    /// This frame's own orientation; `None` = the roll's.
    pub orient: Option<Orient>,
    pub include: bool,
    /// This frame's own adjustments ([`crate::adjust`]); `None` = the roll's. They travel with the
    /// box (its geometry), not with a list position.
    pub adjust: Option<Adjust>,
    /// The frame's fixed red eyes ([`crate::redeye`]); never copied with the adjustments.
    pub red_eyes: RedEyes,
}

impl FrameBox {
    pub fn lines(&self) -> usize {
        self.last_line + 1 - self.first_line
    }
    pub fn pixels(&self) -> usize {
        self.last_px + 1 - self.first_px
    }
    /// Same geometry (lines and pixels).
    pub fn same_geometry(&self, o: &FrameBox) -> bool {
        (self.first_line, self.last_line, self.first_px, self.last_px)
            == (o.first_line, o.last_line, o.first_px, o.last_px)
    }
}

/// The film of a roll: its name, and the code Kodak's roll correction uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FilmChoice {
    /// The code the scan read (scan.toml [dx]), if any: the default.
    #[default]
    FromScan,
    /// No code: the roll correction runs without the film-based step. No longer offered; read
    /// from older rolls.
    Unknown,
    /// A film without a DX code: one of the list by its name (CineStill 800T), or `None` for a
    /// film that is not in the list. On colour negative the roll correction runs with its film
    /// step, which needs a code to be present but does not depend on which
    /// (`render::analyse_roll`).
    Other(Option<FilmName>),
    /// A film from the film list, chosen by the user: its product / generation code, and its name
    /// as chosen (several films share some codes). `None`: files that keep only the code.
    Code(u8, u8, Option<FilmName>),
}

/// The name of a chosen film and its speed, if known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilmName {
    pub name: String,
    pub iso: Option<u32>,
}

impl FilmChoice {
    /// The edits.toml word (`film = ...`); a code's numbers go in `film_code`, the chosen name in
    /// `film_name` and `film_iso`. A named film without a code is `other` too: versions of the
    /// app that do not know such films read it as a film that is not listed.
    pub fn name(&self) -> &'static str {
        match self {
            FilmChoice::FromScan => "scan",
            FilmChoice::Unknown => "unknown",
            FilmChoice::Other(_) => "other",
            FilmChoice::Code(..) => "code",
        }
    }

    /// The name of the film the user chose, if it was kept.
    pub fn chosen(&self) -> Option<&FilmName> {
        match self {
            FilmChoice::Code(_, _, n) | FilmChoice::Other(n) => n.as_ref(),
            FilmChoice::FromScan | FilmChoice::Unknown => None,
        }
    }
}

/// The order the frames of a roll are shown, exported and (where names are positional) named in
/// (ours, docs/design/gui.md §4.8). Presentation only: every box keeps its own edits whatever its
/// place.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Order {
    /// Film order: along the strip, reversed when the roll was read backward (DX numbers falling
    /// along the strip, `dxframes::descending`).
    #[default]
    Film,
    /// Film order reversed (the user's "Reverse order", e.g. a roll without DX fed tail first).
    Reversed,
    /// The boxes in the order of [`Edits::boxes`], as the user arranged them.
    Manual,
    /// The exact order the frames were scanned in: by first line and pixel of the roll, with
    /// nothing reversed (roll lines are in feed/time order, also for cut strips read against the
    /// roll).
    Scanned,
}

impl Order {
    const ALL: [Order; 4] = [Order::Film, Order::Reversed, Order::Manual, Order::Scanned];

    /// The edits.toml word (`order = ...`).
    pub fn name(self) -> &'static str {
        match self {
            Order::Film => "film",
            Order::Reversed => "reversed",
            Order::Manual => "manual",
            Order::Scanned => "scanned",
        }
    }

    pub fn parse(s: &str) -> Option<Order> {
        Order::ALL.into_iter().find(|o| o.name() == s)
    }

    /// Indices into `boxes` in the order they are shown (`dirs`: which way the roll and each of
    /// its strips were read).
    pub fn apply(self, boxes: &[FrameBox], dirs: &Directions) -> Vec<usize> {
        let mut v: Vec<usize> = (0..boxes.len()).collect();
        if self == Order::Manual {
            return v;
        }
        v.sort_by_key(|&i| (boxes[i].first_line, boxes[i].first_px));
        if self == Order::Scanned {
            return v;
        }
        // A strip read against the roll's direction: its frames run the other way.
        for &(a, z) in &dirs.against {
            let inside = |i: &usize| (a..z).contains(&boxes[*i].first_line);
            if let (Some(s), Some(e)) = (v.iter().position(inside), v.iter().rposition(inside)) {
                v[s..=e].reverse();
            }
        }
        if dirs.backward != (self == Order::Reversed) {
            v.reverse();
        }
        v
    }
}

/// Which way a roll was read (ours): `backward` for the roll as a whole (an uncut roll: its DX
/// numbers fall along the strip; cut strips: most strips with DX numbers were read so), and the
/// roll-line ranges `[start, end)` of cut strips read the other way. Those strips' frames are
/// shown in film order and turned 180 degrees from the roll's orientation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Directions {
    pub backward: bool,
    pub against: Vec<(usize, usize)>,
}

impl Directions {
    /// Box `b` lies on a strip read against the roll's direction.
    pub fn is_against(&self, b: &FrameBox) -> bool {
        self.against.iter().any(|&(a, z)| (a..z).contains(&b.first_line))
    }

    /// The orientation of box `b` when it has none of its own: the roll's, turned 180 degrees on
    /// a strip read against the roll's direction.
    pub fn default_orient(&self, b: &FrameBox, roll: Orient) -> Orient {
        if self.is_against(b) { roll.half_turned() } else { roll }
    }
}

/// `items` with those at positions `moved` taken out and put back, keeping their relative order,
/// in front of the item now at position `before` (`items.len()`: at the end; a moved position:
/// in front of the next item that is not moved). The drag-to-reorder of the contact sheet.
pub fn move_items<T>(items: Vec<T>, moved: &[usize], before: usize) -> Vec<T> {
    let mut taken = Vec::new();
    let mut rest = Vec::new();
    let mut at = 0;
    for (i, x) in items.into_iter().enumerate() {
        if moved.contains(&i) {
            taken.push(x);
        } else {
            if i < before {
                at += 1;
            }
            rest.push(x);
        }
    }
    rest.splice(at..at, taken);
    rest
}

/// The user's boxes and the roll's orientation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edits {
    pub roll_orient: Orient,
    /// The boxes in the order shown (in [`Order::Manual`] that order is the user's; otherwise the
    /// reader sorts them again, as before orders existed).
    pub boxes: Vec<FrameBox>,
    /// The film choice (`film`, `scan` = the code the scan read).
    pub film: FilmChoice,
    /// Dust and scratch removal with the scan's IR plane (`crate::ir`), for rolls that have one:
    /// on by default.
    pub ir_clean: bool,
    /// The roll's adjustments (frames without their own).
    pub roll_adjust: Adjust,
    /// The frame order (`order` key).
    pub order: Order,
    /// The picture format(s) the roll is framed with (docs/design/frame-geometry.md §1;
    /// `format` key, default auto).
    pub format: Choice,
    /// Slides: shown and exported in Kodak's slide colour ([`crate::render::slide`]), else
    /// plain. Off without the key: rolls saved before it existed keep their plain look; the app
    /// turns it on for a new slide roll.
    pub slide_kodak: bool,
    /// Slides in Kodak's colour: Kodak's balance per frame, made from its picture.
    pub slide_auto_brightness: bool,
    /// Colour negative in Kodak's colour: Kodak's automatic tone ([`crate::render::tone`], its
    /// Premium look) on every frame.
    pub kodak_auto_tone: bool,
    /// The roll's name, free text (`roll_name`; empty: none, the file's name is shown).
    pub name: String,
    /// When it was scanned, "YYYY-MM-DD HH:MM" (`scanned`), kept so a renamed roll file still
    /// knows (new rolls are named after their scan time; scan.toml has no time).
    pub scanned: Option<String>,
}

impl Default for Edits {
    fn default() -> Edits {
        Edits {
            roll_orient: Orient::default(),
            boxes: Vec::new(),
            film: FilmChoice::default(),
            ir_clean: true,
            roll_adjust: Adjust::NONE,
            order: Order::Film,
            format: Choice::Auto,
            slide_kodak: false,
            slide_auto_brightness: false,
            kodak_auto_tone: false,
            name: String::new(),
            scanned: None,
        }
    }
}

impl Edits {
    /// Boxes from the auto framing, the roll in the standard orientation ([`Orient::STANDARD`]);
    /// all included except frames in a strip end's skipped inch (`Found::Edge`: may be leader).
    pub fn from_framing(f: &Framing) -> Edits {
        Edits {
            roll_orient: Orient::STANDARD,
            boxes: f
                .frames
                .iter()
                .map(|fr| FrameBox {
                    include: fr.found != crate::frames::Found::Edge,
                    ..auto_box(fr.first_line, fr.last_line, fr.first_px, fr.last_px)
                })
                .collect(),
            ..Edits::default()
        }
    }

    /// The orientation box `i` is shown and exported with (`dirs`: the roll's directions).
    pub fn orient_of(&self, i: usize, dirs: &Directions) -> Orient {
        let b = &self.boxes[i];
        b.orient.unwrap_or_else(|| dirs.default_orient(b, self.roll_orient))
    }

    /// The adjustments box `i` is shown and exported with.
    pub fn adjust_of(&self, i: usize) -> Adjust {
        self.boxes[i].adjust.unwrap_or(self.roll_adjust)
    }

    /// Keeps the boxes in film order.
    pub fn sort(&mut self) {
        self.boxes.sort_by_key(|b| (b.first_line, b.first_px));
    }

    /// The edits.toml text: every choice written out (defaults too), then one `[[box]]` per frame
    /// box in the order shown.
    pub fn to_toml(&self) -> String {
        let mut t = format!(
            "# repak-lab edits: the frame boxes and roll choices saved in the GUI (strip.raw is never changed).\n\
             # Lines and pixels are registered strip coordinates, inclusive. A box without `orient` /\n\
             # `adjust` takes the roll's; `adjust = {{}}` is its own, all neutral.\n\
             format = \"{FORMAT}\"\nversion = 1\n\nroll_orient = {}\norder = \"{}\"\npicture_format = \"{}\"\nir_clean = {}\n",
            orient_toml(self.roll_orient),
            self.order.name(),
            self.format.name(),
            self.ir_clean
        );
        t.push_str(&format!("film = \"{}\"\n", self.film.name()));
        if let FilmChoice::Code(p, g, _) = &self.film {
            t.push_str(&format!("film_code = [{p}, {g}]  # DX product, generation\n"));
        }
        if let Some(n) = self.film.chosen() {
            t.push_str(&format!("film_name = {}\n", crate::meta::toml_str(&n.name)));
            if let Some(iso) = n.iso {
                t.push_str(&format!("film_iso = {iso}\n"));
            }
        }
        t.push_str(&adjust_lines("roll_", &self.roll_adjust));
        if self.slide_kodak {
            t.push_str("slide_kodak = true\n");
        }
        if self.slide_auto_brightness {
            t.push_str("slide_auto_brightness = true\n");
        }
        if self.kodak_auto_tone {
            t.push_str("kodak_auto_tone = true\n");
        }
        if !self.name.is_empty() {
            t.push_str(&format!("roll_name = {}\n", toml::Value::String(self.name.clone())));
        }
        if let Some(s) = &self.scanned {
            t.push_str(&format!("scanned = {}\n", toml::Value::String(s.clone())));
        }
        for b in &self.boxes {
            t.push_str(&format!(
                "\n[[box]]\nlines = [{}, {}]\npixels = [{}, {}]\norigin = \"{}\"\ninclude = {}\n",
                b.first_line,
                b.last_line,
                b.first_px,
                b.last_px,
                if b.origin == Origin::Auto { "auto" } else { "user" },
                b.include
            ));
            if let Some(o) = b.orient {
                t.push_str(&format!("orient = {}\n", orient_toml(o)));
            }
            if let Some(a) = &b.adjust {
                t.push_str(&adjust_lines("", a));
            }
            if !b.red_eyes.is_empty() {
                let v: Vec<String> = b.red_eyes.as_slice().iter().map(|e| format!("[{}, {}, {}]", e.line, e.px, e.r)).collect();
                t.push_str(&format!("red_eyes = [{}]  # strip line, pixel, radius\n", v.join(", ")));
            }
        }
        t
    }

    /// Reads an edits.toml; missing keys keep their defaults.
    pub fn from_toml(text: &str) -> Result<Edits, String> {
        let t: toml::Table = text.parse().map_err(|e: toml::de::Error| e.to_string())?;
        if !t.get("format").and_then(toml::Value::as_str).is_some_and(|f| crate::meta::format_is(f, FORMAT)) {
            return Err(format!("not an edits file (format must be {FORMAT:?})"));
        }
        let s = |k: &str| t.get(k).and_then(toml::Value::as_str);
        let b = |k: &str, d: bool| t.get(k).and_then(toml::Value::as_bool).unwrap_or(d);
        let mut e = Edits::default();
        if let Some(v) = t.get("roll_orient") {
            e.roll_orient = orient_from(v)?;
        }
        if let Some(x) = s("order") {
            e.order = Order::parse(x).ok_or(format!("order {x:?}"))?;
        }
        if let Some(f) = s("picture_format") {
            e.format = Choice::parse(f).ok_or(format!("picture_format {f:?}"))?;
        }
        // `even_light` (an even-light step removed 2026-12-25) is passed over.
        e.ir_clean = b("ir_clean", true);
        let named = || {
            let iso = t.get("film_iso").and_then(toml::Value::as_integer).and_then(|x| u32::try_from(x).ok());
            s("film_name").filter(|x| !x.is_empty()).map(|x| FilmName { name: x.into(), iso })
        };
        e.film = match s("film") {
            None | Some("scan") => FilmChoice::FromScan,
            Some("unknown") => FilmChoice::Unknown,
            Some("other") => FilmChoice::Other(named()),
            Some("code") => {
                let c = t.get("film_code").and_then(toml::Value::as_array).ok_or("film_code missing")?;
                let n = |i: usize, max: i64| c.get(i).and_then(toml::Value::as_integer).filter(|x| (0..=max).contains(x)).ok_or("film_code: [product 0..127, generation 0..15]");
                FilmChoice::Code(n(0, 127)? as u8, n(1, 15)? as u8, named())
            }
            Some(x) => return Err(format!("film {x:?}")),
        };
        e.roll_adjust = adjust_read(&t, "roll_")?.unwrap_or(Adjust::NONE);
        e.slide_kodak = b("slide_kodak", false);
        e.slide_auto_brightness = b("slide_auto_brightness", false);
        e.kodak_auto_tone = b("kodak_auto_tone", false);
        e.name = s("roll_name").unwrap_or_default().to_string();
        e.scanned = s("scanned").map(str::to_string);
        for (n, bx) in t.get("box").and_then(toml::Value::as_array).map(Vec::as_slice).unwrap_or_default().iter().enumerate() {
            let bad = |w: &str| format!("box {}: {w}", n + 1);
            let bt = bx.as_table().ok_or_else(|| bad("not a table"))?;
            let pair = |k: &str| -> Result<(usize, usize), String> {
                let a = bt.get(k).and_then(toml::Value::as_array).ok_or_else(|| bad(k))?;
                let x = |i: usize| a.get(i).and_then(toml::Value::as_integer).and_then(|v| usize::try_from(v).ok()).ok_or_else(|| bad(k));
                Ok((x(0)?, x(1)?))
            };
            let (l, p) = (pair("lines")?, pair("pixels")?);
            let fb = FrameBox {
                first_line: l.0,
                last_line: l.1,
                first_px: p.0,
                last_px: p.1,
                origin: match bt.get("origin").and_then(toml::Value::as_str) {
                    Some("user") => Origin::User,
                    None | Some("auto") => Origin::Auto,
                    Some(_) => return Err(bad("origin")),
                },
                orient: bt.get("orient").map(orient_from).transpose().map_err(|x| bad(&x))?,
                include: bt.get("include").and_then(toml::Value::as_bool).unwrap_or(true),
                adjust: adjust_read(bt, "").map_err(|x| bad(&x))?,
                red_eyes: match bt.get("red_eyes") {
                    None => RedEyes::default(),
                    Some(v) => {
                        let eye = |e: &toml::Value| {
                            let a = e.as_array().filter(|a| a.len() == 3)?;
                            let n = |i: usize| a[i].as_integer().and_then(|x| u32::try_from(x).ok());
                            Some(Eye { line: n(0)?, px: n(1)?, r: n(2)? })
                        };
                        let v: Option<Vec<Eye>> = v.as_array().ok_or_else(|| bad("red_eyes"))?.iter().map(eye).collect();
                        RedEyes::from_slice(&v.ok_or_else(|| bad("red_eyes: [line, pixel, radius]"))?)
                    }
                },
            };
            if fb.last_line < fb.first_line || fb.last_px < fb.first_px {
                return Err(bad("empty box"));
            }
            e.boxes.push(fb);
        }
        Ok(e)
    }

}

pub(crate) fn auto_box(first_line: usize, last_line: usize, first_px: usize, last_px: usize) -> FrameBox {
    FrameBox {
        first_line,
        last_line,
        first_px,
        last_px,
        origin: Origin::Auto,
        orient: None,
        include: true,
        adjust: None,
        red_eyes: RedEyes::default(),
    }
}

/// The packed roll's edits.toml, if there is one.
pub fn read_edits(dir: &Path) -> Result<Option<Edits>, RollError> {
    let p = dir.join(EDITS_FILE);
    let Some(t) = crate::pack::read_to_string_opt(&p).map_err(|e| RollError::io(format!("reading {}", p.display()), e))? else {
        return Ok(None);
    };
    Edits::from_toml(&t).map(Some).map_err(|e| RollError::Bad(format!("{}: {e}", p.display())))
}

/// Writes the packed roll's edits.toml by append-update ([`crate::pack::write_file`]).
pub fn write_edits(dir: &Path, e: &Edits) -> Result<(), RollError> {
    let p = dir.join(EDITS_FILE);
    crate::pack::write_file(&p, e.to_toml().as_bytes()).map_err(|x| RollError::io(format!("writing {}", p.display()), x))
}

/// The `frames` command's output list.
pub const FRAMES_FILE: &str = "frames.toml";
const FRAMES_FORMAT: &str = "repak-lab frames";

/// One row of frames.toml (film order).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FramesRow {
    pub first_line: usize,
    pub last_line: usize,
    pub first_px: usize,
    pub last_px: usize,
    /// How the frame was found (`Picture`, ...).
    pub found: String,
    /// Kodak's film frame label.
    pub film: String,
    /// The frame's file stem.
    pub file: String,
    /// Scan-order index (from 1).
    pub scan: usize,
    /// Picture format (`full`, `half`, `xpan`).
    pub picture_format: String,
}

/// The frames.toml text: `notes` (the summary lines the command printed), then one `[[frame]]`
/// per row in film order.
pub fn frames_toml(notes: &[String], rows: &[FramesRow]) -> String {
    let s = crate::meta::toml_str;
    let mut t = format!(
        "# repak-lab frames: the frames the `frames` command found on this scan (registered strip\n# lines and pixels, inclusive), in film order.\nformat = \"{FRAMES_FORMAT}\"\nversion = 1\nnotes = [\n{}]\n",
        notes.iter().map(|n| format!("  {},\n", s(n))).collect::<String>()
    );
    for (k, r) in rows.iter().enumerate() {
        t.push_str(&format!(
            "\n[[frame]]\nnumber = {}\nlines = [{}, {}]\npixels = [{}, {}]\nfound = {}\nfilm = {}\nfile = {}\nscan = {}\npicture_format = {}\n",
            k + 1,
            r.first_line,
            r.last_line,
            r.first_px,
            r.last_px,
            s(&r.found),
            s(&r.film),
            s(&r.file),
            r.scan,
            s(&r.picture_format)
        ));
    }
    t
}

/// The boxes of a frames.toml.
pub fn parse_frames_toml(text: &str) -> Vec<FrameBox> {
    let Ok(t) = text.parse::<toml::Table>() else { return Vec::new() };
    if !t.get("format").and_then(toml::Value::as_str).is_some_and(|f| crate::meta::format_is(f, FRAMES_FORMAT)) {
        return Vec::new();
    }
    let rows = t.get("frame").and_then(toml::Value::as_array).cloned().unwrap_or_default();
    rows.iter()
        .filter_map(|r| {
            let r = r.as_table()?;
            let pair = |k: &str| -> Option<(usize, usize)> {
                let a = r.get(k)?.as_array()?;
                let x = |i: usize| a.get(i)?.as_integer().and_then(|v| usize::try_from(v).ok());
                Some((x(0)?, x(1)?))
            };
            let (l, p) = (pair("lines")?, pair("pixels")?);
            Some(auto_box(l.0, l.1, p.0, p.1))
        })
        .collect()
}

/// The auto framing the `frames` command saved for the packed roll `roll`: frames.toml in its
/// output folder beside it (`<stem>_frames`, [`crate::pack::beside`]).
pub fn read_frames(roll: &Path) -> Option<Vec<FrameBox>> {
    read_frames_in(&crate::pack::beside(roll, "frames"))
}

/// The boxes of `dir/frames.toml` (a folder on disk) in scan order, if it has any.
pub fn read_frames_in(dir: &Path) -> Option<Vec<FrameBox>> {
    let t = std::fs::read_to_string(dir.join(FRAMES_FILE)).ok()?;
    let mut v = parse_frames_toml(&t);
    // Rows may be in film order (a roll read backward); boxes are kept in scan order.
    v.sort_by_key(|b| (b.first_line, b.first_px));
    (!v.is_empty()).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_round_trip_and_orientation() {
        let base = crate::pack::scratch("edits");
        let dir = base.join("r.fx35");
        let mut w = crate::pack::zip::Writer::create(&dir).unwrap();
        w.add("strip.raw", b"").unwrap();
        w.commit().unwrap();
        let mut e = Edits::from_framing(&Framing {
            frames: vec![crate::frames::Frame {
                first_line: 8,
                last_line: 3007,
                first_px: 0,
                last_px: 1999,
                found: crate::frames::Found::Picture,
            }],
            threshold: None,
            skip: 0,
            runs: vec![],
        });
        e.roll_orient = Orient::default().rotated(true).mirrored();
        e.film = FilmChoice::Code(96, 1, None);
        let mut b = e.boxes[0];
        b.first_line = 3300;
        b.last_line = 6299;
        b.origin = Origin::User;
        b.orient = Some(Orient { quarter_turns: 2, mirror: false });
        b.include = false;
        e.boxes.push(b);
        assert_eq!(read_edits(&dir).unwrap(), None);
        write_edits(&dir, &e).unwrap();
        assert_eq!(read_edits(&dir).unwrap().unwrap(), e);
        // Adjustments: the roll's and a box's own; tone curves and colour grading travel with the
        // box too (docs/design/gui.md §7.9); a box without its own takes the roll's.
        e.roll_adjust = Adjust { brightness: 2, red: -1, ..Adjust::NONE };
        let mut own = Adjust { contrast: 5, sharpness: 30, ..Adjust::NONE };
        own.curves[0] = crate::adjust::Curve::from_points(&[(70, 40), (190, 215)]);
        own.grade.hue[2] = 45;
        own.grade.sat[2] = 20;
        own.levels[2] = crate::adjust::Level { black: 10, gamma: 125, white: 240, out_black: 5, out_white: 250 };
        e.roll_adjust.levels[0].gamma = 90;
        e.boxes[0].adjust = Some(own);
        let back = Edits::from_toml(&e.to_toml()).unwrap();
        assert_eq!(back, e);
        // Levels sit beside the adjust tables (older versions skip them) and in films.toml's.
        assert!(e.to_toml().contains("roll_levels_rgb = [0, 90, 255, 0, 255]") && !e.to_toml().contains("adjust = { levels"));
        assert_eq!(super::adjust_from_table(&super::adjust_to_table(&own)), own);
        assert_eq!((back.adjust_of(0).contrast, back.adjust_of(0).curves[0]), (5, own.curves[0]));
        assert_eq!(back.adjust_of(1), e.roll_adjust);

        // edits.toml: every field round-trips (per-box adjust with curve and grading, a box's own
        // neutral adjust, orientation, film code, order, format, IR).
        e.boxes[1].adjust = Some(Adjust::NONE);
        e.order = Order::Manual;
        e.format = Choice::parse("half").unwrap();
        e.ir_clean = false;
        for film in [FilmChoice::Code(35, 3, None), FilmChoice::Unknown, FilmChoice::Other(None), FilmChoice::FromScan] {
            e.film = film;
            let t = e.to_toml();
            assert_eq!(Edits::from_toml(&t).unwrap(), e, "{t}");
        }
        assert!(Edits::from_toml(&format!("format = \"{FORMAT}\"\nfilm = \"ecn2\"\n")).is_err());
        std::fs::remove_dir_all(&base).ok();

        // 2 x 1 image, pixels a b: quarter turn clockwise puts a above b; mirror swaps them.
        let img = [1u8, 1, 1, 2, 2, 2];
        assert_eq!(Orient::default().rotated(true).apply(&img, 2, 1), (1, 2, vec![1, 1, 1, 2, 2, 2]));
        assert_eq!(Orient::default().mirrored().apply(&img, 2, 1).2, vec![2, 2, 2, 1, 1, 1]);
        let o = Orient { quarter_turns: 1, mirror: true };
        // mirrored() is "flip the displayed result".
        let (w, h, shown) = o.apply(&img, 2, 1);
        let (w2, h2, flipped) = Orient::default().mirrored().apply(&shown, w, h);
        assert_eq!((w2, h2, flipped), o.mirrored().apply(&img, 2, 1));
        // source_frac inverts apply: each pixel of a 3 x 2 image found back from its turned place.
        let src: Vec<u8> = (0..6u8).flat_map(|v| [v; 3]).collect();
        for m in [false, true] {
            for q in 0..4 {
                let o = Orient { quarter_turns: q, mirror: m };
                let (w, h, d) = o.apply(&src, 3, 2);
                for y in 0..h {
                    for x in 0..w {
                        let (sx, sy) = o.source_frac((x as f64 + 0.5) / w as f64, (y as f64 + 0.5) / h as f64);
                        let (i, j) = ((sx * 3.0) as usize, (sy * 2.0) as usize);
                        assert_eq!(d[(y * w + x) * 3], src[(j * 3 + i) * 3], "{o:?}");
                        let (bx, by) = o.shown_frac(sx, sy);
                        assert!((bx - (x as f64 + 0.5) / w as f64).abs() < 1e-9 && (by - (y as f64 + 0.5) / h as f64).abs() < 1e-9);
                    }
                }
            }
        }
        let four = Orient::default().rotated(true).rotated(true).rotated(true).rotated(true);
        assert_eq!(four, Orient::default());
        // The standard orientation is Kodak's: the rows reversed, columns kept (2 x 2: a b / c d
        // becomes c d / a b).
        let sq = [1u8, 1, 1, 2, 2, 2, 3, 3, 3, 4, 4, 4];
        assert_eq!(Orient::STANDARD.apply(&sq, 2, 2), (2, 2, vec![3, 3, 3, 4, 4, 4, 1, 1, 1, 2, 2, 2]));
        // A roll read backward (strip turned 180 degrees in its plane): STANDARD turned 180
        // degrees, i.e. the columns reversed, rows kept (a b / c d becomes b a / d c).
        assert_eq!(Orient::standard(false), Orient::STANDARD);
        assert_eq!(Orient::standard(true), Orient::STANDARD.rotated(true).rotated(true));
        assert_eq!(Orient::standard(true).apply(&sq, 2, 2), (2, 2, vec![2, 2, 2, 1, 1, 1, 4, 4, 4, 3, 3, 3]));
        // The overview's vertical flip: forward standard flips the rows, backward standard not.
        assert!(Orient::standard(false).flips_rows());
        assert!(!Orient::standard(true).flips_rows());
    }

    /// The chosen film's name and ISO go beside its code (two films share 110-10); a choice
    /// without a name is written and read as before names were kept.
    #[test]
    fn chosen_film_name_round_trip() {
        let film = |t: &str| Edits::from_toml(t).unwrap().film;
        let named = |name: &str, iso| FilmChoice::Code(110, 10, Some(FilmName { name: name.into(), iso }));
        for f in [named("Kentmere 400", Some(400)), named("A \"new\" film", None)] {
            assert_eq!(film(&Edits { film: f.clone(), ..Edits::default() }.to_toml()), f);
        }
        let t = Edits { film: named("Kentmere 400", Some(400)), ..Edits::default() }.to_toml();
        let names = "film_name = \"Kentmere 400\"\nfilm_iso = 400\n";
        let old = t.replace(names, "");
        assert!(t.contains(names) && old.contains("film = \"code\"\nfilm_code = [110, 10]  # DX product, generation\nroll_adjust = {}\n"), "{t}");
        let e = Edits::from_toml(&old).unwrap();
        assert_eq!(e.film, FilmChoice::Code(110, 10, None));
        assert_eq!(e.to_toml(), old);
        // A film without a code: `other` with its name (older versions: a film not listed).
        let bare = FilmChoice::Other(Some(FilmName { name: "CineStill 800T".into(), iso: Some(800) }));
        let t = Edits { film: bare.clone(), ..Edits::default() }.to_toml();
        assert!(t.contains("film = \"other\"\nfilm_name = \"CineStill 800T\"\nfilm_iso = 800\n"), "{t}");
        assert_eq!(film(&t), bare);
        assert!(Edits { film: FilmChoice::Other(None), ..Edits::default() }.to_toml().contains("film = \"other\"\nroll_adjust"));
    }

    /// Noise reduction is written beside the adjust tables, where older versions of the app pass
    /// over it, and only when it is on; the film defaults' table holds every setting and is read
    /// past keys it does not know.
    #[test]
    fn noise_reduction_round_trip() {
        let mut e = Edits { boxes: vec![auto_box(0, 99, 0, 99); 3], ..Edits::default() };
        e.roll_adjust.brightness = 2;
        e.boxes[1].adjust = Some(Adjust::NONE);
        let off = e.to_toml();
        assert!(!off.contains("noise"));
        e.roll_adjust.noise = 40;
        e.boxes[2].adjust = Some(Adjust { noise: 100, contrast: 3, ..Adjust::NONE });
        let t = e.to_toml();
        assert!(t.contains("roll_adjust = { brightness = 2 }\nroll_noise = 40\n") && t.contains("adjust = { contrast = 3 }\nnoise = 100\n"), "{t}");
        let back = Edits::from_toml(&t).unwrap();
        assert_eq!(back, e);
        assert_eq!([0, 1, 2].map(|i| back.adjust_of(i).noise), [40, 0, 100]);

        let mut a = Adjust { noise: 25, blue: -3, ..Adjust::NONE };
        a.curves[0] = crate::adjust::Curve::from_points(&[(70, 40)]);
        let mut t = adjust_to_table(&a);
        assert_eq!(adjust_from_table(&t), a);
        t.insert("later".into(), toml::Value::Boolean(true));
        assert_eq!(adjust_from_table(&t), a);
    }

    /// Kodak's B&W tones go beside the adjust tables like the noise reduction, the slide colour
    /// keys at the top; none of them is written when off. The old Warm preset (a tint in the
    /// table) stays as it was saved.
    /// The roll's free-text name (quotes, backslashes and all) and its scan time round-trip;
    /// without them the file has neither key.
    #[test]
    fn name_and_scan_time_round_trip() {
        let mut e = Edits { boxes: vec![auto_box(0, 99, 0, 99)], ..Edits::default() };
        assert!(!e.to_toml().contains("roll_name") && !e.to_toml().contains("scanned"));
        e.name = "Bali \u{2014} \"temple\" day 2 \\ Portra 400".into();
        e.scanned = Some("2026-12-10 09:49".into());
        assert_eq!(Edits::from_toml(&e.to_toml()).unwrap(), e);
    }

    #[test]
    fn toning_and_slide_colour_round_trip() {
        let mut e = Edits { boxes: vec![auto_box(0, 99, 0, 99); 2], ..Edits::default() };
        let off = e.to_toml();
        assert!(!off.contains("tone") && !off.contains("slide"), "{off}");
        assert_eq!(Edits::from_toml(&off).unwrap(), e);
        e.roll_adjust.set_tone_preset(2);
        let mut own = Adjust { contrast: 3, ..Adjust::NONE };
        own.grade.hue[3] = 35;
        own.grade.sat[3] = 15;
        assert_eq!(own.tone_preset(), (Some(1), 16));
        e.boxes[1].adjust = Some(own);
        (e.slide_kodak, e.slide_auto_brightness, e.kodak_auto_tone) = (true, true, true);
        let t = e.to_toml();
        assert!(t.contains("roll_adjust = {}\nroll_tone_sepia = 100\nslide_kodak = true\nslide_auto_brightness = true\nkodak_auto_tone = true\n"), "{t}");
        assert!(t.contains("adjust = { contrast = 3, global_hue = 35, global_sat = 15 }\n"), "{t}");
        assert_eq!(Edits::from_toml(&t).unwrap(), e);
        // Another preset takes the place of the one there; none leaves nothing behind.
        own.set_tone_preset(1);
        assert_eq!((own.tone_warm, own.grade.sat[3], own.tone_preset()), (100, 0, (Some(1), 21)));
        own.set_tone_preset(0);
        assert_eq!(own, Adjust { contrast: 3, ..Adjust::NONE });
    }

    /// Red eyes are kept per box in strip coordinates, written only for boxes that have some:
    /// a roll without them is written exactly as before they existed.
    #[test]
    fn red_eyes_round_trip() {
        let mut e = Edits { boxes: vec![auto_box(0, 2999, 0, 1999), auto_box(3200, 6199, 0, 1999)], ..Edits::default() };
        e.boxes[0].adjust = Some(Adjust { contrast: 3, ..Adjust::NONE });
        let plain = e.to_toml();
        assert!(!plain.contains("red_eyes"));
        assert_eq!(Edits::from_toml(&plain).unwrap(), e);
        e.boxes[1].red_eyes = RedEyes::from_slice(&[Eye { line: 4100, px: 900, r: 14 }, Eye { line: 4180, px: 905, r: 12 }]);
        let t = e.to_toml();
        assert!(t.contains("red_eyes = [[4100, 900, 14], [4180, 905, 12]]  # strip line, pixel, radius\n"), "{t}");
        let back = Edits::from_toml(&t).unwrap();
        assert_eq!(back, e);
        assert_eq!(back.boxes[1].red_eyes.len(), 2);
        assert!(back.boxes[0].red_eyes.is_empty());
        e.boxes[1].red_eyes = RedEyes::default();
        assert_eq!(e.to_toml(), plain);
        assert!(Edits::from_toml(&t.replace("[4180, 905, 12]", "[4180, 905]")).is_err());
    }

    /// Order and format round-trip; a file without those keys reads as film order,
    /// auto format; a manual reorder keeps every box's own edits with it.
    #[test]
    fn order_and_format_round_trip() {
        let bx = |l: usize| auto_box(l, l + 2999, 0, 1999);
        // A file of the time with `even_light` still reads (the key is passed over).
        let minimal = format!(
            "format = \"{FORMAT}\"\neven_light = false\n[[box]]\nlines = [3200, 6199]\npixels = [0, 1999]\n[[box]]\nlines = [0, 2999]\npixels = [0, 1999]\ninclude = false\norient = {{ quarter_turns = 1, mirror = false }}\n"
        );
        let e = Edits::from_toml(&minimal).unwrap();
        assert_eq!((e.order, e.format, e.ir_clean), (Order::Film, Choice::Auto, true));
        // Film order sorts along the strip (the file's order does not count), reversed when backward.
        let (fwd, back) = (Directions::default(), Directions { backward: true, against: vec![] });
        assert_eq!(e.order.apply(&e.boxes, &fwd), [1, 0]);
        assert_eq!(e.order.apply(&e.boxes, &back), [0, 1]);
        assert_eq!(Order::Reversed.apply(&e.boxes, &fwd), [0, 1]);
        assert_eq!(Order::Manual.apply(&e.boxes, &fwd), [0, 1]);
        // Cut strips: a strip read against the roll (lines 6000..12000) runs the other way and
        // its frames are turned 180 degrees.
        let mixed: Vec<FrameBox> = [0, 3000, 6000, 9000, 12000].into_iter().map(bx).collect();
        let d = Directions { backward: false, against: vec![(6000, 12000)] };
        assert_eq!(Order::Film.apply(&mixed, &d), [0, 1, 3, 2, 4]);
        let d = Directions { backward: true, against: vec![(6000, 12000)] };
        assert_eq!(Order::Film.apply(&mixed, &d), [4, 2, 3, 1, 0]);
        // Scanned: the feed order, nothing turned around whatever the directions.
        assert_eq!(Order::Scanned.apply(&mixed, &d), [0, 1, 2, 3, 4]);
        let sc = Edits { order: Order::Scanned, ..Edits::default() };
        assert!(sc.to_toml().contains("order = \"scanned\"\n") && Edits::from_toml(&sc.to_toml()).unwrap().order == Order::Scanned);
        assert_eq!(d.default_orient(&mixed[2], Orient::STANDARD_BACKWARD), Orient::STANDARD);
        assert_eq!(d.default_orient(&mixed[0], Orient::STANDARD_BACKWARD), Orient::STANDARD_BACKWARD);

        // Five boxes with their own edits; frames 2 and 4 (positions 1 and 3) dragged to the front.
        let mut e = Edits { boxes: (0..5).map(|k| bx(k * 3200)).collect(), ..Edits::default() };
        e.boxes[1].adjust = Some(Adjust { contrast: 7, ..Adjust::NONE });
        e.boxes[3].include = false;
        e.boxes[3].orient = Some(Orient { quarter_turns: 1, mirror: false });
        let before = e.boxes.clone();
        e.boxes = move_items(e.boxes, &[1, 3], 0);
        e.order = Order::Manual;
        e.format = Choice::Force(crate::frames::Kind::Half);
        let t = e.to_toml();
        assert!(t.contains("order = \"manual\"\n") && t.contains("picture_format = \"half\"\n") && !t.contains("even_light"), "{t}");
        let back = Edits::from_toml(&t).unwrap();
        assert_eq!(back, e);
        let firsts: Vec<usize> = back.boxes.iter().map(|b| b.first_line).collect();
        assert_eq!(firsts, [3200, 9600, 0, 6400, 12800]);
        for b in &before {
            assert_eq!(back.boxes.iter().find(|x| x.same_geometry(b)), Some(b), "box keeps its edits");
        }
        assert_eq!(Order::Manual.apply(&back.boxes, &Directions { backward: true, against: vec![] }), [0, 1, 2, 3, 4]);
        // Moving to the end, and in front of a moved item (lands before the next unmoved one).
        assert_eq!(move_items(vec!['a', 'b', 'c', 'd'], &[0], 4), ['b', 'c', 'd', 'a']);
        assert_eq!(move_items(vec!['a', 'b', 'c', 'd'], &[1, 2], 2), ['a', 'b', 'c', 'd']);
        assert_eq!(move_items(vec!['a', 'b', 'c', 'd'], &[3], 1), ['a', 'd', 'b', 'c']);
        for (w, o) in [("reversed", Order::Reversed), ("film", Order::Film)] {
            assert_eq!(Edits::from_toml(&format!("format = \"{FORMAT}\"\norder = \"{w}\"\n")).unwrap().order, o);
        }
        assert!(Edits::from_toml(&format!("format = \"{FORMAT}\"\npicture_format = \"wide\"\n")).is_err());
    }
}
