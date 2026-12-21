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
            date: r.date.clone().into(),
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
/// `_HHMM` (hour, minute) when present. Digits only; the values are not range-checked.
pub fn roll_stamp(path: &Path) -> Option<Stamp> {
    let stem = roll_stem(path);
    let b = stem.as_bytes();
    let digits = |r: std::ops::Range<usize>| b.get(r.clone()).filter(|s| s.iter().all(u8::is_ascii_digit)).and_then(|_| stem[r].parse::<u32>().ok());
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let (y, m, d) = (digits(0..4)?, digits(5..7)?, digits(8..10)?);
    let time = match (b.get(10), digits(11..13), digits(13..15)) {
        (Some(b'_'), Some(h), Some(mi)) => Some((h, mi)),
        _ => None,
    };
    Some((y, m, d, time))
}

/// The scan time from a roll file's name `YYYY-MM-DD_HHMM[...]`: "11 DEC 2026 · 18:15"; else
/// the file's name without `.fx35`.
pub fn date_label(path: &Path) -> String {
    const MON: [&str; 12] = ["JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC"];
    if let Some((y, m, d, Some((h, mi)))) = roll_stamp(path)
        && (1..=12).contains(&m)
    {
        return format!("{d} {} {y} \u{b7} {h:02}:{mi:02}", MON[m as usize - 1]);
    }
    roll_stem(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_keeps_newest_first_without_repeats() {
        let dir = std::env::temp_dir().join(format!("repak-recent-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let roll = |n: &str| {
            let p = dir.join(n);
            fs::write(&p, b"x").unwrap();
            Recent { path: p.to_string_lossy().into_owned(), date: date_label(&p), film: String::new(), frames: 3, base: "Base 8".into() }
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
