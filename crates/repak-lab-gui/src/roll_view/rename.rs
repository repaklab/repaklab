//! Naming a roll and renaming its file (docs/design/gui.md §4.6). The name is free text, kept in
//! the roll's edits.toml (`roll_name`); the file name follows it as a slug until the user types
//! one of their own. Rename saves the roll (with its scan time, `scanned`, so a file no longer
//! named after it still knows), renames the `.fx35` and its output folders beside it, and opens
//! the roll again from its new place.

use super::*;

/// The output folders kept beside a roll file, named after it.
const SIBLINGS: [&str; 3] = ["_frames", "_export", "_ir"];

/// The Rename dialog while it is open.
pub(super) struct RenameUi {
    name: String,
    file: String,
    /// The file name follows the name (the user has not typed one of their own).
    follow: bool,
    note: String,
}

/// A file name from a free-text name: lower case, letters and digits kept (any script), every
/// run of anything else one `-`, none at the ends, at most 80 characters. Empty when nothing is
/// left.
pub(super) fn slug(name: &str) -> String {
    let mut s = String::new();
    let mut gap = false;
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            if gap && !s.is_empty() {
                s.push('-');
            }
            gap = false;
            s.push(c);
        } else {
            gap = true;
        }
    }
    s.chars().take(80).collect::<String>().trim_end_matches('-').to_string()
}

/// The file stem the user typed, made valid: a `.fx35` they added goes, then `export::clean_name`.
fn file_stem(typed: &str) -> String {
    let t = typed.trim();
    let t = if t.to_ascii_lowercase().ends_with(".fx35") { &t[..t.len() - 5] } else { t };
    export::clean_name(t)
}

impl RollUi {
    pub(super) fn rename_open(&mut self) {
        let Some(l) = self.loaded.as_mut() else { return };
        let stem = crate::recent::roll_stem(&l.dir);
        let follow = l.name.is_empty() || slug(&l.name) == stem;
        l.rename = Some(RenameUi { name: l.name.clone(), file: stem, follow, note: String::new() });
        self.publish_rename(true);
    }

    pub(super) fn rename_cancel(&mut self) {
        if let Some(l) = self.loaded.as_mut() {
            l.rename = None;
        }
        self.publish_rename(false);
    }

    /// The name field changed: the file name follows it while the user has not typed their own.
    pub(super) fn rename_name(&mut self, text: &str) {
        let Some(r) = self.loaded.as_mut().and_then(|l| l.rename.as_mut()) else { return };
        r.name = text.to_string();
        let s = slug(text);
        let follow = r.follow && !s.is_empty();
        if follow {
            r.file = s;
        }
        r.note.clear();
        self.publish_rename(follow);
    }

    /// The file-name field changed: from now on it no longer follows the name (unless it is the
    /// name's slug again).
    pub(super) fn rename_file(&mut self, text: &str) {
        let Some(r) = self.loaded.as_mut().and_then(|l| l.rename.as_mut()) else { return };
        r.file = text.to_string();
        r.follow = slug(&r.name) == text.trim();
        r.note.clear();
        self.publish_rename(false);
    }

    /// Rename: the name is saved with the roll, then the file and its output folders take the new
    /// file name, and the roll opens again from there.
    pub(super) fn rename_apply(&mut self) {
        let note = |ui: &mut RollUi, n: &str| {
            if let Some(r) = ui.loaded.as_mut().and_then(|l| l.rename.as_mut()) {
                r.note = n.to_string();
            }
            ui.publish_rename(false);
        };
        if self.exporting {
            return note(self, "Wait for the export to finish first.");
        }
        let Some(l) = self.loaded.as_ref() else { return };
        let Some(r) = l.rename.as_ref() else { return };
        let (name, stem) = (r.name.trim().to_string(), file_stem(&r.file));
        if stem.is_empty() {
            return note(self, "Give the roll file a name.");
        }
        let old = l.dir.clone();
        let old_stem = crate::recent::roll_stem(&old);
        let parent = old.parent().map(Path::to_path_buf).unwrap_or_default();
        let new = parent.join(format!("{stem}.fx35"));
        // A change of case only is the same file on Windows and macOS: allowed.
        let moving = stem != old_stem;
        if moving && !stem.eq_ignore_ascii_case(&old_stem) && new.exists() {
            return note(self, &format!("There is already a roll called {stem}.fx35 in that folder."));
        }
        if let Some(l) = self.loaded.as_mut() {
            l.name = name.clone();
            l.rename = None;
        }
        self.publish_rename(false);
        if let Err(e) = self.save() {
            self.status = format!("Not renamed: the roll could not be saved ({e}).");
            return self.publish_flags();
        }
        if !moving {
            self.status = if name.is_empty() { "Name removed.".into() } else { format!("Named \u{201c}{name}\u{201d}.") };
            self.publish_flags();
            return self.refresh_all();
        }
        if let Err(e) = std::fs::rename(&old, &new) {
            self.status = format!("Name saved, but the file could not be renamed: {e}");
            self.publish_flags();
            return self.refresh_all();
        }
        let mut kept = Vec::new();
        for suf in SIBLINGS {
            let (a, b) = (parent.join(format!("{old_stem}{suf}")), parent.join(format!("{stem}{suf}")));
            if a.is_dir() && (b.exists() && !a.as_os_str().eq_ignore_ascii_case(b.as_os_str()) || std::fs::rename(&a, &b).is_err()) {
                kept.push(format!("{old_stem}{suf}"));
            }
        }
        self.open(&new.to_string_lossy());
        self.status = match kept.len() {
            0 => format!("Renamed to {stem}.fx35."),
            _ => format!("Renamed to {stem}.fx35; kept its old name: {} (a folder of the new name is already there).", kept.join(", ")),
        };
        self.publish_flags();
    }

    /// The dialog: shown or not, the two fields (`file_too`: the file field takes the value, as
    /// when it follows the name; otherwise it keeps what is typed in it), and a note.
    pub(super) fn publish_rename(&self, file_too: bool) {
        let Some(win) = self.win.upgrade() else { return };
        let g = win.global::<RollState>();
        let r = self.loaded.as_ref().and_then(|l| l.rename.as_ref().map(|r| (r, l)));
        g.set_rename_dialog(r.is_some());
        let Some((r, l)) = r else { return };
        g.set_rename_name(r.name.clone().into());
        if file_too {
            g.set_rename_file(r.file.clone().into());
        }
        let folder = l.dir.parent().map(|p| p.display().to_string()).unwrap_or_default();
        g.set_rename_note(if r.note.is_empty() { format!("In {folder}. Renaming saves the roll.") } else { r.note.clone() }.into());
        g.set_rename_error(!r.note.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_and_file_stems() {
        assert_eq!(slug("Bali trip, Portra 400"), "bali-trip-portra-400");
        assert_eq!(slug("  --Ünïcode café!!  "), "ünïcode-café");
        assert_eq!(slug("***"), "");
        assert_eq!(file_stem(" My Roll.FX35 "), "My Roll");
        assert_eq!(file_stem("a/b:c"), "a_b_c");
        assert_eq!(file_stem("con"), "_con");
    }
}
