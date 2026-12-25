//! The start view's recent rolls: `recent.toml` beside settings.toml in the per-user config
//! folder. Each roll opened is put first with what the list shows (when it was scanned, the film,
//! frames and resolution), so the start view needs no roll opened to draw it.

use std::fs;
use std::path::{Path, PathBuf};

/// The file, beside settings.toml.
const FILE: &str = "recent.toml";
/// Rolls kept.
const MAX: usize = 6;

/// One roll of the list.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Recent {
    pub path: String,
    /// "11 DEC 2026 · 18:15" (from the roll file's name), else the file's name.
    pub date: String,
    /// The roll's name (empty: none), shown in place of the date.
    #[serde(default)]
    pub name: String,
    /// The film's name and ISO, empty when unknown.
    pub film: String,
    pub frames: usize,
    /// "Base 16".
    pub base: String,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Doc {
    #[serde(default, rename = "roll")]
    rolls: Vec<Recent>,
}

/// The list, newest first; rolls whose file is gone are left out.
pub fn load(dir: &Path) -> Vec<Recent> {
    let Ok(t) = fs::read_to_string(dir.join(FILE)) else { return Vec::new() };
    let d: Doc = toml::from_str(&t).unwrap_or_default();
    d.rolls.into_iter().filter(|r| Path::new(&r.path).is_file()).take(MAX).collect()
}

/// Puts `r` first (an older entry of the same file is dropped) and saves the list.
pub fn add(dir: &Path, r: Recent) -> Vec<Recent> {
    let mut v = load(dir);
    v.retain(|x| !same_file(&x.path, &r.path));
    v.insert(0, r);
    v.truncate(MAX);
    let text = toml::to_string(&Doc { rolls: v.clone() }).unwrap_or_default();
    let part = dir.join(format!("{FILE}.part"));
    if fs::create_dir_all(dir).is_ok() && fs::write(&part, format!("# Repak Lab: rolls opened lately (start view).\n{text}")).is_ok() {
        let _ = fs::rename(&part, dir.join(FILE));
    }
    v
}

/// The rows of the start view (mono capitals are applied there).
pub fn to_model(v: &[Recent]) -> slint::ModelRc<crate::RecentItem> {
    let items: Vec<crate::RecentItem> = v
        .iter()
        .map(|r| crate::RecentItem {
            date: if r.name.is_empty() { r.date.clone().into() } else { r.name.clone().into() },
            film: if r.film.is_empty() { "FILM NOT KNOWN".into() } else { r.film.to_uppercase().into() },
            frames: format!("{} FRAME{}", r.frames, if r.frames == 1 { "" } else { "S" }).into(),
            base: r.base.to_uppercase().into(),
        })
        .collect();
    slint::ModelRc::new(slint::VecModel::from(items))
}

fn same_file(a: &str, b: &str) -> bool {
    let canon = |p: &str| fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
    a.eq_ignore_ascii_case(b) || canon(a) == canon(b)
}

/// The roll file's name without `.fx35`.
pub fn roll_stem(path: &Path) -> String {
    path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Year, month, day and (hour, minute) if present.
pub type Stamp = (u32, u32, u32, Option<(u32, u32)>);

/// The scan date and time a roll file's name starts with: `YYYY-MM-DD` (year, month, day), then
/// `_HHMM` (hour, minute) when present; else the `scanned` time its saved edits keep (a renamed
/// roll). Digits only; the values are not range-checked.
pub fn roll_stamp(path: &Path) -> Option<Stamp> {
    stamp_of(&roll_stem(path), b'_', false).or_else(|| {
        let e = repak_lab::roll::read_edits(path).ok().flatten()?;
        stamp_of(e.scanned.as_deref()?, b' ', true)
    })
}

/// [`roll_stamp`] with the edits' `scanned` already at hand (the roll shown).
pub fn stamp_with(path: &Path, scanned: Option<&str>) -> Option<Stamp> {
    stamp_of(&roll_stem(path), b'_', false).or_else(|| stamp_of(scanned?, b' ', true))
}

/// `YYYY-MM-DD`, then `sep` and `HHMM` (or `HH:MM` with `colon`) when present.
fn stamp_of(s: &str, sep: u8, colon: bool) -> Option<Stamp> {
    let b = s.as_bytes();
    let digits = |r: std::ops::Range<usize>| b.get(r.clone()).filter(|s| s.iter().all(u8::is_ascii_digit)).and_then(|_| s[r].parse::<u32>().ok());
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let (y, m, d) = (digits(0..4)?, digits(5..7)?, digits(8..10)?);
    let (h, mi) = if colon { (11..13, 14..16) } else { (11..13, 13..15) };
    let time = match (b.get(10), digits(h), digits(mi)) {
        (Some(&c), Some(h), Some(mi)) if c == sep && (!colon || b.get(13) == Some(&b':')) => Some((h, mi)),
        _ => None,
    };
    Some((y, m, d, time))
}

/// The scan time to keep in the roll's edits (`scanned`, "YYYY-MM-DD HH:MM"), so it survives a
/// rename of the roll file.
pub fn scanned_text(path: &Path, scanned: Option<&str>) -> Option<String> {
    let (y, m, d, t) = stamp_with(path, scanned)?;
    Some(match t {
        Some((h, mi)) => format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}"),
        None => format!("{y:04}-{m:02}-{d:02}"),
    })
}

/// The scan time from a roll file's name `YYYY-MM-DD_HHMM[...]`: "11 DEC 2026 · 18:15"; else
/// the file's name without `.fx35`.
/// `scanned`: the time the roll's edits keep, for a roll file not named after it.
pub fn date_label_with(path: &Path, scanned: Option<&str>) -> String {
    label_of(path, stamp_with(path, scanned))
}

fn label_of(path: &Path, stamp: Option<Stamp>) -> String {
    const MON: [&str; 12] = ["JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC"];
    if let Some((y, m, d, Some((h, mi)))) = stamp
        && (1..=12).contains(&m)
    {
        return format!("{d} {} {y} \u{b7} {h:02}:{mi:02}", MON[m as usize - 1]);
    }
    roll_stem(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A roll renamed away from its scan time keeps the time its edits saved; the time is
    /// written from the file's name while it still has it.
    #[test]
    fn renamed_roll_keeps_its_scan_time() {
        let (dated, named) = (Path::new("2026-12-11_1815.fx35"), Path::new("bali-day-2.fx35"));
        assert_eq!(scanned_text(dated, None).as_deref(), Some("2026-12-11 18:15"));
        assert_eq!(date_label_with(named, Some("2026-12-11 18:15")), "11 DEC 2026 \u{b7} 18:15");
        assert_eq!(date_label_with(named, None), "bali-day-2");
        assert_eq!(date_label_with(dated, Some("2020-01-01 00:00")), "11 DEC 2026 \u{b7} 18:15", "the file's name first");
    }

    #[test]
    fn list_keeps_newest_first_without_repeats() {
        let dir = std::env::temp_dir().join(format!("repak-recent-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let roll = |n: &str| {
            let p = dir.join(n);
            fs::write(&p, b"x").unwrap();
            Recent { path: p.to_string_lossy().into_owned(), date: date_label_with(&p, None), name: String::new(), film: String::new(), frames: 3, base: "Base 8".into() }
        };
        let (a, b) = (roll("2026-12-11_1815.fx35"), roll("other.fx35"));
        add(&dir, a.clone());
        add(&dir, b.clone());
        let v = add(&dir, a.clone());
        assert_eq!(v, vec![a.clone(), b.clone()]);
        assert_eq!(a.date, "11 DEC 2026 \u{b7} 18:15");
        assert_eq!(b.date, "other");
        fs::remove_file(&b.path).unwrap();
        assert_eq!(load(&dir), vec![a]);
        let _ = fs::remove_dir_all(&dir);
    }
}
