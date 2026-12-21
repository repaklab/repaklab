//! The user's default adjustments per film: `films.toml` beside settings.toml in the per-user
//! config folder (docs/design/gui.md §7.6). A new roll of a film with a default starts from it
//! (the Roll screen and "Export each roll"); a roll with saved edits is never changed. Every film
//! starts without one: the app ships no values.
//!
//! One `[[film]]` table per default: `name` as the film list gives it, `code = [product,
//! generation]` (left out for a film without a DX code) and an `adjust` table with the keys of an
//! edits.toml adjust table and `noise`. Keys the app does not know are kept as they are.

use std::fs;
use std::path::Path;

use repak_lab::adjust::Adjust;
use repak_lab::colour;
use repak_lab::roll::edits::{adjust_from_table, adjust_to_table};
use repak_lab::roll::{Edits, FilmChoice, FrameBox, Orient, Roll};
use toml::{Table, Value};

use crate::export;

/// The file, beside settings.toml.
const FILE: &str = "films.toml";
const HEAD: &str = "# Repak Lab: your default adjustments per film (Film section, \"Save as default for this film\").\n";

/// What a default is kept under: the film's name and its code, if it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    name: String,
    code: Option<(u8, u8)>,
}

impl Key {
    /// The key of a roll's film; `None` when it has none ("No film", "Not listed").
    pub fn of(roll: &Roll, film: &FilmChoice) -> Option<Key> {
        let code = export::film_code(roll, film);
        let name = match (export::film_meta(roll, film), code) {
            (Some((name, _)), _) => name,
            (None, Some((p, g))) => format!("Film code {p}-{g}"),
            (None, None) => return None,
        };
        Some(Key { name, code })
    }

    fn is(&self, t: &Value) -> bool {
        let code = t.get("code").and_then(Value::as_array).map(|c| c.iter().filter_map(Value::as_integer).collect::<Vec<_>>());
        t.get("name").and_then(Value::as_str) == Some(&self.name) && code == self.code.map(|(p, g)| vec![p.into(), g.into()])
    }
}

/// The edits of a roll that has none saved: `boxes` (as found automatically), the standard
/// orientation, the default adjustments of the film read from it, and for slides Kodak's colour.
pub fn new_edits(roll: &Roll, boxes: Vec<FrameBox>, defaults: &FilmDefaults) -> Edits {
    Edits {
        roll_orient: Orient::standard(roll.dirs.backward),
        boxes,
        roll_adjust: defaults.start(Key::of(roll, &FilmChoice::FromScan).as_ref()),
        slide_kodak: colour::Path::of(roll.mode.film) == colour::Path::Slide,
        ..Edits::default()
    }
}

/// The defaults as read from the file.
#[derive(Debug, Clone, Default)]
pub struct FilmDefaults {
    doc: Table,
}

impl FilmDefaults {
    /// The defaults kept in `dir`; none without a file. An error when the file cannot be read or
    /// is not TOML.
    pub fn read(dir: &Path) -> Result<FilmDefaults, String> {
        let p = dir.join(FILE);
        match fs::read_to_string(&p) {
            Ok(t) => t.parse().map(|doc| FilmDefaults { doc }).map_err(|e| format!("{}: {e}", p.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(FilmDefaults::default()),
            Err(e) => Err(format!("{}: {e}", p.display())),
        }
    }

    /// [`Self::read`] for using them: a file that cannot be read counts as no defaults.
    pub fn load(dir: Option<&Path>) -> FilmDefaults {
        dir.map(FilmDefaults::read).transpose().unwrap_or_else(|e| {
            eprintln!("[films] {e}");
            None
        })
        .unwrap_or_default()
    }

    /// The film's default; `None` without one (and for one that changes nothing).
    pub fn get(&self, key: &Key) -> Option<Adjust> {
        let films = self.doc.get("film")?.as_array()?;
        let a = adjust_from_table(films.iter().find(|t| key.is(t))?.get("adjust")?.as_table()?);
        (!a.is_none()).then_some(a)
    }

    /// What a new roll of the film starts with: its default, else neutral.
    pub fn start(&self, key: Option<&Key>) -> Adjust {
        key.and_then(|k| self.get(k)).unwrap_or(Adjust::NONE)
    }

    /// Sets the film's default to `a`, or takes it away (neutral settings are no default).
    fn set(&mut self, key: &Key, a: &Adjust) {
        let list = self.doc.entry("film").or_insert_with(|| Value::Array(Vec::new()));
        if !list.is_array() {
            *list = Value::Array(Vec::new());
        }
        let Some(films) = list.as_array_mut() else { return };
        if a.is_none() {
            films.retain(|t| !key.is(t));
            return;
        }
        let i = films.iter().position(|t| key.is(t)).unwrap_or_else(|| {
            let mut t = Table::new();
            t.insert("name".into(), key.name.clone().into());
            if let Some((p, g)) = key.code {
                t.insert("code".into(), vec![i64::from(p), i64::from(g)].into());
            }
            films.push(Value::Table(t));
            films.len() - 1
        });
        if let Some(t) = films[i].as_table_mut() {
            t.insert("adjust".into(), Value::Table(adjust_to_table(a)));
        }
    }

    /// Sets the film's default ([`Self::set`]) in `dir`'s file, read again first (another window
    /// may have changed it), and returns the defaults as they are now. A file that cannot be
    /// read is left alone.
    pub fn save(dir: &Path, key: &Key, a: &Adjust) -> Result<FilmDefaults, String> {
        let mut d = FilmDefaults::read(dir)?;
        d.set(key, a);
        let text = toml::to_string(&d.doc).map_err(|e| e.to_string())?;
        let part = dir.join(format!("{FILE}.part"));
        fs::create_dir_all(dir)
            .and_then(|()| fs::write(&part, format!("{HEAD}\n{text}")))
            .and_then(|()| fs::rename(&part, dir.join(FILE)))
            .map_err(|e| format!("{}: {e}", dir.join(FILE).display()))?;
        Ok(d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Saving, reading, replacing and removing defaults; the code tells films of one name apart,
    /// unknown keys stay, a broken file is not overwritten.
    #[test]
    fn save_read_remove() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../target/test-films-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let key = |name: &str, code| Key { name: name.into(), code };
        let (portra, older, cine) = (key("Kodak Portra 400", Some((95, 13))), key("Kodak Portra 400", Some((1, 2))), key("CineStill 800T", None));
        assert_eq!(FilmDefaults::load(Some(&dir)).start(Some(&portra)), Adjust::NONE);

        let mut a = Adjust { brightness: 2, noise: 40, ..Adjust::NONE };
        a.curves[0] = repak_lab::adjust::Curve::from_points(&[(64, 40)]);
        let b = Adjust { red: -3, ..Adjust::NONE };
        FilmDefaults::save(&dir, &portra, &a).unwrap();
        FilmDefaults::save(&dir, &cine, &b).unwrap();
        let text = fs::read_to_string(dir.join(FILE)).unwrap();
        assert!(text.contains("name = \"Kodak Portra 400\"") && text.contains("code = [95, 13]") && text.contains("noise = 40"), "{text}");
        let d = FilmDefaults::load(Some(&dir));
        assert_eq!((d.get(&portra), d.get(&cine), d.get(&older)), (Some(a), Some(b), None));

        // A later version's keys.
        let more = text.replace("noise = 40", "noise = 40\nglow = 7").replace("name = \"CineStill 800T\"", "name = \"CineStill 800T\"\nnote = \"night\"");
        fs::write(dir.join(FILE), format!("theme = 1\n{more}")).unwrap();
        assert_eq!(FilmDefaults::load(Some(&dir)).get(&portra), Some(a));
        let d = FilmDefaults::save(&dir, &cine, &a).unwrap();
        assert_eq!((d.get(&portra), d.get(&cine)), (Some(a), Some(a)));
        let text = fs::read_to_string(dir.join(FILE)).unwrap();
        assert!(text.contains("theme = 1") && text.contains("glow = 7") && text.contains("note = \"night\""), "{text}");

        // Neutral settings are no default.
        let d = FilmDefaults::save(&dir, &portra, &Adjust::NONE).unwrap();
        assert_eq!((d.get(&portra), d.get(&cine)), (None, Some(a)));

        fs::write(dir.join(FILE), "not toml [").unwrap();
        assert!(FilmDefaults::save(&dir, &portra, &a).is_err());
        assert_eq!(fs::read_to_string(dir.join(FILE)).unwrap(), "not toml [");
        assert_eq!(FilmDefaults::load(Some(&dir)).get(&cine), None);
        fs::remove_dir_all(&dir).ok();
    }
}
