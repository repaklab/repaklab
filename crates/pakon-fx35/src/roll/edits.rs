//! A roll's frame boxes and orientation choices, and the `edits.txt` file that keeps them
//! (docs/design/gui.md §4.6). The auto framing's `frames.txt` is only ever read; `strip.raw` is
//! never touched. Orientation is a display/output choice applied to the frame image when it is
//! made.

use std::path::Path;

use super::RollError;
use crate::adjust::Adjust;
use crate::frames::{Choice, Framing};

/// File name of the user's boxes and orientation in the roll folder (since 2026-12-11).
pub const EDITS_FILE: &str = "edits.toml";
/// The older plain-text edits file: read when there is no [`EDITS_FILE`], never written. Saving
/// writes edits.toml and leaves an old edits.txt as it is (the reader prefers edits.toml).
pub const EDITS_TXT: &str = "edits.txt";
const HEADER: &str = "pakon-fx35 edits 1";
const FORMAT: &str = "pakon-fx35 edits";

/// `{ quarter_turns = 2, mirror = true }`.
fn orient_toml(o: Orient) -> String {
    format!("{{ quarter_turns = {}, mirror = {} }}", o.quarter_turns, o.mirror)
}

/// An adjustment set as an inline table: the non-zero controls, then the non-default curves as
/// `[[x, y], ...]` points (0..255); `{}` = all neutral.
fn adjust_toml(a: &Adjust) -> String {
    use crate::adjust::{CONTROLS, CURVE_KEYS};
    let mut v: Vec<String> = (0..CONTROLS.len()).filter(|&k| a.get(k) != 0).map(|k| format!("{} = {}", CONTROLS[k].key, a.get(k))).collect();
    for (c, key) in a.curves.iter().zip(CURVE_KEYS) {
        if !c.is_identity() {
            let p: Vec<String> = c.points().iter().map(|p| format!("[{}, {}]", p.0, p.1)).collect();
            v.push(format!("{key} = [{}]", p.join(", ")));
        }
    }
    if v.is_empty() { "{}".into() } else { format!("{{ {} }}", v.join(", ")) }
}

fn adjust_from(t: &toml::Table) -> Result<Adjust, String> {
    use crate::adjust::{CONTROLS, CURVE_KEYS, Curve};
    let mut a = Adjust::NONE;
    for (k, v) in t {
        if let Some(c) = CURVE_KEYS.iter().position(|x| x == k) {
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
            continue;
        }
        let i = CONTROLS.iter().position(|c| c.key == k).ok_or_else(|| format!("unknown adjustment {k:?}"))?;
        let x = v.as_integer().and_then(|x| i16::try_from(x).ok()).ok_or_else(|| format!("bad value for {k}"))?;
        a.set(i, x);
    }
    Ok(a)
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
    /// From the auto framing (geometry as `frames.txt` or the library's framing gives it).
    Auto,
    /// Made or changed by the user.
    User,
}

/// One frame box: registered strip lines and pixels, inclusive, as in `frames.txt`.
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

/// Which film code Kodak's roll correction uses (this unit cannot read DX codes itself).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FilmChoice {
    /// The code the scan read (`dx.txt`), if any: the default.
    #[default]
    FromScan,
    /// No code: the roll correction runs without the film-based step.
    Unknown,
    /// A colour negative film that is not in the list: the roll correction runs with its film
    /// step, which needs a code to be present but does not depend on which (`render::analyse_roll`).
    Other,
    /// A product / generation code from the film list, chosen by the user.
    Code(u8, u8),
    /// An ECN-2 stock from the film list of an ECN-2 roll (`crate::ecn2`, ours). It has no DX
    /// code; Kodak's roll correction runs its film step as for [`FilmChoice::Other`].
    Ecn2(crate::ecn2::Stock),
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
}

impl Order {
    /// Indices into `boxes` in the order they are shown (`dirs`: which way the roll and each of
    /// its strips were read).
    pub fn apply(self, boxes: &[FrameBox], dirs: &Directions) -> Vec<usize> {
        let mut v: Vec<usize> = (0..boxes.len()).collect();
        if self == Order::Manual {
            return v;
        }
        v.sort_by_key(|&i| (boxes[i].first_line, boxes[i].first_px));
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
    /// The film choice; the `film` line of `edits.txt` is written only when it is not `FromScan`.
    pub film: FilmChoice,
    /// Dust and scratch removal with the scan's IR plane (`crate::ir`), for rolls that have one:
    /// on by default; `edits.txt` says `ir_clean 0` only when the user turned it off.
    pub ir_clean: bool,
    /// The roll's adjustments (frames without their own); `roll_adjust` line only when set.
    pub roll_adjust: Adjust,
    /// The frame order; `order reversed|manual` line only when not film order.
    pub order: Order,
    /// The picture format(s) the roll is framed with (docs/design/frame-geometry.md §1);
    /// `format full|half|xpan` line only when not auto.
    pub format: Choice,
    /// The even-light step of the plain rendering (`crate::flat`, frame-geometry.md §3): on by
    /// default; `even_light 0` only when the user turned it off.
    pub even_light: bool,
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
            even_light: true,
        }
    }
}

impl Edits {
    /// Boxes from the auto framing, all included, the roll in the standard orientation
    /// ([`Orient::STANDARD`]).
    pub fn from_framing(f: &Framing) -> Edits {
        Edits {
            roll_orient: Orient::STANDARD,
            boxes: f.frames.iter().map(|fr| auto_box(fr.first_line, fr.last_line, fr.first_px, fr.last_px)).collect(),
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
            "# pakon-fx35 edits: the frame boxes and roll choices saved in the GUI (strip.raw is never changed).\n\
             # Lines and pixels are registered strip coordinates, inclusive. A box without `orient` /\n\
             # `adjust` takes the roll's; `adjust = {{}}` is its own, all neutral.\n\
             format = \"{FORMAT}\"\nversion = 1\n\nroll_orient = {}\norder = \"{}\"\npicture_format = \"{}\"\neven_light = {}\nir_clean = {}\n",
            orient_toml(self.roll_orient),
            match self.order {
                Order::Film => "film",
                Order::Reversed => "reversed",
                Order::Manual => "manual",
            },
            self.format.name(),
            self.even_light,
            self.ir_clean
        );
        match self.film {
            FilmChoice::FromScan => t.push_str("film = \"scan\"\n"),
            FilmChoice::Unknown => t.push_str("film = \"unknown\"\n"),
            FilmChoice::Other => t.push_str("film = \"other\"\n"),
            FilmChoice::Code(p, g) => t.push_str(&format!("film = \"code\"\nfilm_code = [{p}, {g}]  # DX product, generation\n")),
            FilmChoice::Ecn2(s) => t.push_str(&format!("film = \"ecn2\"\nfilm_stock = {}\n", crate::meta::toml_str(s.arg()))),
        }
        t.push_str(&format!("roll_adjust = {}\n", adjust_toml(&self.roll_adjust)));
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
                t.push_str(&format!("adjust = {}\n", adjust_toml(a)));
            }
        }
        t
    }

    /// Reads an edits.toml; missing keys keep their defaults.
    pub fn from_toml(text: &str) -> Result<Edits, String> {
        let t: toml::Table = text.parse().map_err(|e: toml::de::Error| e.to_string())?;
        if t.get("format").and_then(toml::Value::as_str) != Some(FORMAT) {
            return Err(format!("not an edits file (format must be {FORMAT:?})"));
        }
        let s = |k: &str| t.get(k).and_then(toml::Value::as_str);
        let b = |k: &str, d: bool| t.get(k).and_then(toml::Value::as_bool).unwrap_or(d);
        let mut e = Edits::default();
        if let Some(v) = t.get("roll_orient") {
            e.roll_orient = orient_from(v)?;
        }
        e.order = match s("order") {
            None | Some("film") => Order::Film,
            Some("reversed") => Order::Reversed,
            Some("manual") => Order::Manual,
            Some(x) => return Err(format!("order {x:?}")),
        };
        if let Some(f) = s("picture_format") {
            e.format = Choice::parse(f).ok_or(format!("picture_format {f:?}"))?;
        }
        e.even_light = b("even_light", true);
        e.ir_clean = b("ir_clean", true);
        e.film = match s("film") {
            None | Some("scan") => FilmChoice::FromScan,
            Some("unknown") => FilmChoice::Unknown,
            Some("other") => FilmChoice::Other,
            Some("code") => {
                let c = t.get("film_code").and_then(toml::Value::as_array).ok_or("film_code missing")?;
                let n = |i: usize, max: i64| c.get(i).and_then(toml::Value::as_integer).filter(|x| (0..=max).contains(x)).ok_or("film_code: [product 0..127, generation 0..15]");
                FilmChoice::Code(n(0, 127)? as u8, n(1, 15)? as u8)
            }
            Some("ecn2") => FilmChoice::Ecn2(s("film_stock").and_then(crate::ecn2::Stock::parse).ok_or("film_stock: not a known ECN-2 stock")?),
            Some(x) => return Err(format!("film {x:?}")),
        };
        if let Some(a) = t.get("roll_adjust") {
            e.roll_adjust = adjust_from(a.as_table().ok_or("roll_adjust: not a table")?).map_err(|x| format!("roll_adjust: {x}"))?;
        }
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
                adjust: bt
                    .get("adjust")
                    .map(|a| a.as_table().ok_or_else(|| "adjust: not a table".to_string()).and_then(adjust_from))
                    .transpose()
                    .map_err(|x| bad(&x))?,
            };
            if fb.last_line < fb.first_line || fb.last_px < fb.first_px {
                return Err(bad("empty box"));
            }
            e.boxes.push(fb);
        }
        Ok(e)
    }

    /// The older edits.txt text (no longer written; kept for tests of the old reader).
    pub fn to_text(&self) -> String {
        let mut t = format!("{HEADER}\nroll_orient {} {}\n", self.roll_orient.quarter_turns, self.roll_orient.mirror as u8);
        match self.order {
            Order::Film => {}
            Order::Reversed => t.push_str("order reversed\n"),
            Order::Manual => t.push_str("order manual\n"),
        }
        if self.format != Choice::Auto {
            t.push_str(&format!("format {}\n", self.format.name()));
        }
        if !self.even_light {
            t.push_str("even_light 0\n");
        }
        match self.film {
            FilmChoice::FromScan => {}
            FilmChoice::Unknown => t.push_str("film unknown\n"),
            FilmChoice::Other => t.push_str("film other\n"),
            FilmChoice::Code(p, g) => t.push_str(&format!("film {p} {g}\n")),
            FilmChoice::Ecn2(s) => t.push_str(&format!("film ecn2 {}\n", s.arg())),
        }
        if !self.ir_clean {
            t.push_str("ir_clean 0\n");
        }
        if !self.roll_adjust.is_none() {
            t.push_str(&format!("roll_adjust {}\n", self.roll_adjust.to_words()));
        }
        for (k, b) in self.boxes.iter().enumerate() {
            let o = match b.orient {
                None => "default".to_string(),
                Some(o) => format!("{} {}", o.quarter_turns, o.mirror as u8),
            };
            // A frame's own adjustments follow its box; `adjust none` = its own, all neutral.
            let a = match b.adjust {
                None => String::new(),
                Some(a) if a.is_none() => " adjust none".into(),
                Some(a) => format!(" adjust {}", a.to_words()),
            };
            t.push_str(&format!(
                "box {:02} {} {} {} {} {} include {} orient {o}{a}\n",
                k + 1,
                if b.origin == Origin::Auto { "auto" } else { "user" },
                b.first_line,
                b.last_line,
                b.first_px,
                b.last_px,
                b.include as u8
            ));
        }
        t
    }

    pub fn from_text(t: &str) -> Result<Edits, String> {
        let mut lines = t.lines();
        if lines.next().map(str::trim) != Some(HEADER) {
            return Err(format!("not an edits file (first line must be {HEADER:?})"));
        }
        let mut e = Edits::default();
        for (n, l) in lines.enumerate() {
            let f: Vec<&str> = l.split_whitespace().collect();
            let bad = || format!("line {}: cannot read {l:?}", n + 2);
            let num = |s: &str| s.parse::<usize>().map_err(|_| bad());
            let orient = |q: &str, m: &str| -> Result<Orient, String> {
                let q = num(q)?;
                if q > 3 {
                    return Err(bad());
                }
                Ok(Orient { quarter_turns: q as u8, mirror: num(m)? != 0 })
            };
            match f.as_slice() {
                [] => {}
                ["roll_orient", q, m] => e.roll_orient = orient(q, m)?,
                ["film", "scan"] => e.film = FilmChoice::FromScan,
                ["film", "unknown"] => e.film = FilmChoice::Unknown,
                ["film", "other"] => e.film = FilmChoice::Other,
                ["film", "ecn2", s] => e.film = FilmChoice::Ecn2(crate::ecn2::Stock::parse(s).ok_or_else(bad)?),
                ["ir_clean", v] => e.ir_clean = num(v)? != 0,
                ["order", "film"] => e.order = Order::Film,
                ["order", "reversed"] => e.order = Order::Reversed,
                ["order", "manual"] => e.order = Order::Manual,
                ["format", f] => e.format = Choice::parse(f).ok_or_else(bad)?,
                ["even_light", v] => e.even_light = num(v)? != 0,
                ["roll_adjust", rest @ ..] => e.roll_adjust = Adjust::from_words(rest).map_err(|x| format!("{}: {x}", bad()))?,
                ["film", p, g] => {
                    let (p, g) = (num(p)?, num(g)?);
                    if p > 127 || g > 15 {
                        return Err(bad());
                    }
                    e.film = FilmChoice::Code(p as u8, g as u8);
                }
                ["box", _id, org, a, b, c, d, "include", inc, "orient", rest @ ..] => {
                    let origin = match *org {
                        "auto" => Origin::Auto,
                        "user" => Origin::User,
                        _ => return Err(bad()),
                    };
                    let (rest, adj) = match rest.iter().position(|w| *w == "adjust") {
                        Some(k) => (&rest[..k], Some(&rest[k + 1..])),
                        None => (rest, None),
                    };
                    let orient = match rest {
                        ["default"] => None,
                        [q, m] => Some(orient(q, m)?),
                        _ => return Err(bad()),
                    };
                    let adjust = match adj {
                        None => None,
                        Some(["none"]) => Some(Adjust::NONE),
                        Some(w) => Some(Adjust::from_words(w).map_err(|x| format!("{}: {x}", bad()))?),
                    };
                    let bx = FrameBox {
                        first_line: num(a)?,
                        last_line: num(b)?,
                        first_px: num(c)?,
                        last_px: num(d)?,
                        origin,
                        orient,
                        include: num(inc)? != 0,
                        adjust,
                    };
                    if bx.last_line < bx.first_line || bx.last_px < bx.first_px {
                        return Err(bad());
                    }
                    e.boxes.push(bx);
                }
                _ => return Err(bad()),
            }
        }
        Ok(e)
    }
}

fn auto_box(first_line: usize, last_line: usize, first_px: usize, last_px: usize) -> FrameBox {
    FrameBox {
        first_line,
        last_line,
        first_px,
        last_px,
        origin: Origin::Auto,
        orient: None,
        include: true,
        adjust: None,
    }
}

/// `dir/edits.toml`, else `dir/edits.txt` (older rolls), if there is one.
pub fn read_edits(dir: &Path) -> Result<Option<Edits>, RollError> {
    for (name, toml) in [(EDITS_FILE, true), (EDITS_TXT, false)] {
        let p = dir.join(name);
        if !crate::pack::exists(&p) {
            continue;
        }
        let t = crate::pack::read_to_string(&p).map_err(|e| RollError::io(format!("reading {}", p.display()), e))?;
        let e = if toml { Edits::from_toml(&t) } else { Edits::from_text(&t) };
        return e.map(Some).map_err(|e| RollError::Bad(format!("{}: {e}", p.display())));
    }
    Ok(None)
}

/// Writes `dir/edits.toml`: in a folder as `.part`, then renamed over the old file; in a packed
/// roll by append-update ([`crate::pack::write_file`]). An older edits.txt is left as it is.
pub fn write_edits(dir: &Path, e: &Edits) -> Result<(), RollError> {
    let p = dir.join(EDITS_FILE);
    crate::pack::write_file(&p, e.to_toml().as_bytes()).map_err(|x| RollError::io(format!("writing {}", p.display()), x))
}

/// The rows of a `frames.txt` as the `frames` command writes it (after the header line
/// `frame first_line last_line first_px last_px found`).
pub fn parse_frames_txt(t: &str) -> Vec<FrameBox> {
    t.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 5 || f[0].parse::<usize>().is_err() {
                return None;
            }
            let n: Vec<usize> = f[1..5].iter().map(|s| s.parse().ok()).collect::<Option<_>>()?;
            Some(auto_box(n[0], n[1], n[2], n[3]))
        })
        .collect()
}

/// The `frames` command's output list (since 2026-12-11; older outputs have frames.txt).
pub const FRAMES_FILE: &str = "frames.toml";
const FRAMES_FORMAT: &str = "pakon-fx35 frames";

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
        "# pakon-fx35 frames: the frames the `frames` command found on this scan (registered strip\n# lines and pixels, inclusive), in film order.\nformat = \"{FRAMES_FORMAT}\"\nversion = 1\nnotes = [\n{}]\n",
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
    if t.get("format").and_then(toml::Value::as_str) != Some(FRAMES_FORMAT) {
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

/// The auto framing the `frames` command saved: `dir/frames/frames.toml` (or `.txt`), else
/// `dir/frames.toml` (or `.txt`), else beside a packed roll.
pub fn read_frames_txt(dir: &Path) -> Option<Vec<FrameBox>> {
    // A packed roll: the `frames` output folder is beside it (`<stem>_frames`).
    let beside = crate::pack::beside(dir, "frames");
    for d in [dir.join("frames"), dir.to_path_buf(), beside] {
        for (name, toml) in [(FRAMES_FILE, true), ("frames.txt", false)] {
            let Ok(t) = crate::pack::read_to_string(&d.join(name)) else { continue };
            let mut v = if toml { parse_frames_toml(&t) } else { parse_frames_txt(&t) };
            // Rows may be in film order (a roll read backward); boxes are kept in scan order.
            v.sort_by_key(|b| (b.first_line, b.first_px));
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_round_trip_and_orientation() {
        let dir = std::env::temp_dir().join(format!("pakon-edits-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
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
        e.film = FilmChoice::Code(96, 1);
        let mut b = e.boxes[0];
        b.first_line = 3300;
        b.last_line = 6299;
        b.origin = Origin::User;
        b.orient = Some(Orient { quarter_turns: 2, mirror: false });
        b.include = false;
        e.boxes.push(b);
        write_edits(&dir, &e).unwrap();
        assert!(dir.join(EDITS_FILE).exists() && !dir.join("edits.toml.part").exists());
        assert_eq!(read_edits(&dir).unwrap().unwrap(), e);
        assert_eq!(read_edits(&dir.join("none")).unwrap(), None);
        // Unknown and Other round-trip; the default writes no film line (old files stay as they were).
        e.film = FilmChoice::Unknown;
        assert_eq!(Edits::from_text(&e.to_text()).unwrap(), e);
        e.film = FilmChoice::Other;
        assert_eq!(Edits::from_text(&e.to_text()).unwrap(), e);
        // An ECN-2 stock round-trips by its word.
        e.film = FilmChoice::Ecn2(crate::ecn2::Stock::V500T);
        assert!(e.to_text().contains("film ecn2 500t\n"));
        assert_eq!(Edits::from_text(&e.to_text()).unwrap(), e);
        assert!(Edits::from_text(&format!("{HEADER}\nfilm ecn2 400x\n")).is_err());
        e.film = FilmChoice::FromScan;
        assert!(!e.to_text().contains("film"));
        // IR cleaning: on unless the file says `ir_clean 0` (old files have no such line).
        assert!(e.ir_clean && !e.to_text().contains("ir_clean"));
        e.ir_clean = false;
        assert!(e.to_text().contains("ir_clean 0"));
        assert_eq!(Edits::from_text(&e.to_text()).unwrap(), e);
        assert!(Edits::from_text(&format!("{HEADER}\nir_clean 1\n")).unwrap().ir_clean);
        // Adjustments: the roll's line only when set; a box's own after its orientation, `adjust
        // none` for its own neutral settings; old files (no such words) read as none.
        assert!(!e.to_text().contains("adjust"));
        e.roll_adjust = Adjust { brightness: 2, red: -1, ..Adjust::NONE };
        let mut own = Adjust { contrast: 5, sharpness: 30, ..Adjust::NONE };
        // Tone curves and colour grading travel with the box too (docs/design/gui.md §7.9).
        own.curves[0] = crate::adjust::Curve::from_points(&[(70, 40), (190, 215)]);
        own.grade.hue[2] = 45;
        own.grade.sat[2] = 20;
        e.boxes[0].adjust = Some(own);
        e.boxes[1].adjust = Some(Adjust::NONE);
        let t = e.to_text();
        assert!(t.contains("roll_adjust brightness 2 red -1\n") && t.contains("adjust none\n"), "{t}");
        assert!(t.contains("curve_rgb 0/0,70/40,190/215,255/255"), "{t}");
        let back = Edits::from_text(&t).unwrap();
        assert_eq!(back, e);
        assert_eq!(back.adjust_of(0).contrast, 5);
        assert_eq!(back.adjust_of(0).curves[0], own.curves[0]);
        e.boxes[1].adjust = None;
        assert_eq!(Edits::from_text(&e.to_text()).unwrap().adjust_of(1), e.roll_adjust);

        // edits.toml: every field round-trips (per-box adjust with curve and grading, a box's own
        // neutral adjust, orientation, film code / ECN-2 stock, order, format, even light, IR).
        e.boxes[1].adjust = Some(Adjust::NONE);
        e.order = Order::Manual;
        e.format = Choice::parse("half").unwrap();
        e.even_light = false;
        for film in [FilmChoice::Code(35, 3), FilmChoice::Ecn2(crate::ecn2::Stock::V500T), FilmChoice::Unknown, FilmChoice::FromScan] {
            e.film = film;
            let t = e.to_toml();
            assert_eq!(Edits::from_toml(&t).unwrap(), e, "{t}");
        }
        // An old edits.txt still reads; once saved, edits.toml wins and the old file is left alone.
        std::fs::remove_file(dir.join(EDITS_FILE)).unwrap();
        let old = Edits { boxes: vec![e.boxes[0]], ..Edits::default() };
        std::fs::write(dir.join(EDITS_TXT), old.to_text()).unwrap();
        assert_eq!(read_edits(&dir).unwrap().unwrap(), old);
        write_edits(&dir, &e).unwrap();
        assert_eq!(read_edits(&dir).unwrap().unwrap(), e);
        assert!(dir.join(EDITS_TXT).exists());
        std::fs::remove_dir_all(&dir).ok();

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

    /// Order, format and even light round-trip; an old file (none of those lines) reads as film
    /// order, auto format, even light on; a manual reorder keeps every box's own edits with it.
    #[test]
    fn order_format_and_even_light_round_trip() {
        let bx = |l: usize| auto_box(l, l + 2999, 0, 1999);
        let old = format!("{HEADER}\nroll_orient 2 1\nbox 01 auto 3200 6199 0 1999 include 1 orient default\nbox 02 auto 0 2999 0 1999 include 0 orient 1 0\n");
        let e = Edits::from_text(&old).unwrap();
        assert_eq!((e.order, e.format, e.even_light), (Order::Film, Choice::Auto, true));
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
        assert_eq!(d.default_orient(&mixed[2], Orient::STANDARD_BACKWARD), Orient::STANDARD);
        assert_eq!(d.default_orient(&mixed[0], Orient::STANDARD_BACKWARD), Orient::STANDARD_BACKWARD);
        // Defaults write no new lines, so a file stays as older versions wrote it.
        let t = e.to_text();
        assert!(!t.contains("order") && !t.contains("format") && !t.contains("even_light"), "{t}");

        // Five boxes with their own edits; frames 2 and 4 (positions 1 and 3) dragged to the front.
        let mut e = Edits { boxes: (0..5).map(|k| bx(k * 3200)).collect(), ..Edits::default() };
        e.boxes[1].adjust = Some(Adjust { contrast: 7, ..Adjust::NONE });
        e.boxes[3].include = false;
        e.boxes[3].orient = Some(Orient { quarter_turns: 1, mirror: false });
        let before = e.boxes.clone();
        e.boxes = move_items(e.boxes, &[1, 3], 0);
        e.order = Order::Manual;
        e.format = Choice::Force(crate::frames::Kind::Half);
        e.even_light = false;
        let t = e.to_text();
        assert!(t.contains("order manual\n") && t.contains("format half\n") && t.contains("even_light 0\n"), "{t}");
        let back = Edits::from_text(&t).unwrap();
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
            assert_eq!(Edits::from_text(&format!("{HEADER}\norder {w}\n")).unwrap().order, o);
        }
        assert!(Edits::from_text(&format!("{HEADER}\nformat wide\n")).is_err());
    }

    #[test]
    fn frames_txt_rows_parse() {
        let t = "mode ...\nthreshold Some(140), 4 frames\nframe first_line last_line first_px last_px found\n01 8 3007 0 1999 Beginning\n02 3192 6191 0 1999 Picture\n";
        let v = parse_frames_txt(t);
        assert_eq!(v.len(), 2);
        assert_eq!((v[1].first_line, v[1].last_line, v[1].last_px), (3192, 6191, 1999));
    }
}
