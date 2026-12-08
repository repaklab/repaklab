//! The settings file: `settings.txt` (`key = value`, one per line) in the per-user config dir
//! (docs/design/gui.md §4.5). Paths only; nothing Kodak is copied.

use std::fs;
use std::path::{Path, PathBuf};

use pakon_fx35::firmware;
use pakon_fx35::ihex::Image;

/// What the user sets. Empty string = not set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    /// The user's own copy of the original driver (where `Pakon7.hex` and the colour data live).
    pub kodak_install: String,
    /// A firmware file chosen explicitly; if empty it is looked up under `kodak_install`.
    pub firmware: String,
    /// Where scan folders go.
    pub output_root: String,
    /// The Scan screen's film choice (0 colour, 1 slide, 2 B&W) and the B&W-as-colour flag.
    pub film: i32,
    pub bw_c41: bool,
    /// The Scan screen's resolution (0 Base 16, 1 Base 8).
    pub res: i32,
    /// Experimental: record the raw DX sensor readings during a scan (dx-raw.csv). Off by default.
    pub dx_raw: bool,
}

const FILE: &str = "settings.txt";

impl Settings {
    pub fn parse(text: &str) -> Settings {
        let mut s = Settings::default();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim().to_string();
            // A value that is not one of the offered choices keeps the default.
            let choice = |max: i32| v.parse::<i32>().ok().filter(|n| (0..=max).contains(n));
            match k.trim() {
                "kodak_install" => s.kodak_install = v.clone(),
                "firmware" => s.firmware = v.clone(),
                "output_root" => s.output_root = v.clone(),
                "film" => s.film = choice(2).unwrap_or(0),
                "res" => s.res = choice(1).unwrap_or(0),
                "bw_c41" => s.bw_c41 = v == "1",
                "dx_raw" => s.dx_raw = v == "1",
                _ => {}
            }
        }
        s
    }

    pub fn to_text(&self) -> String {
        format!(
            "kodak_install = {}\nfirmware = {}\noutput_root = {}\nfilm = {}\nbw_c41 = {}\nres = {}\ndx_raw = {}\n",
            self.kodak_install,
            self.firmware,
            self.output_root,
            self.film,
            u8::from(self.bw_c41),
            self.res,
            u8::from(self.dx_raw)
        )
    }

    /// Read `dir/settings.txt`; a missing or unreadable file gives the defaults.
    pub fn load(dir: &Path) -> Settings {
        let mut s = fs::read_to_string(dir.join(FILE)).map(|t| Settings::parse(&t)).unwrap_or_default();
        if s.output_root.is_empty() {
            s.output_root = default_output_root().to_string_lossy().into_owned();
        }
        s
    }

    /// Write `dir/settings.txt` (as `.part`, then renamed).
    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        fs::create_dir_all(dir)?;
        let part = dir.join(format!("{FILE}.part"));
        fs::write(&part, self.to_text())?;
        fs::rename(&part, dir.join(FILE))
    }

    /// The firmware file to load: the explicit one, else `Pakon7.hex` found under the Kodak
    /// install (searched at most [`SEARCH_DEPTH`] levels deep).
    pub fn firmware_path(&self) -> Option<PathBuf> {
        if !self.firmware.trim().is_empty() {
            return Some(PathBuf::from(self.firmware.trim()));
        }
        let root = self.kodak_install.trim();
        if root.is_empty() {
            return None;
        }
        find_file(Path::new(root), "Pakon7.hex", SEARCH_DEPTH)
    }

    /// One line for the settings dialog: what was found at the Kodak install path.
    pub fn kodak_check(&self) -> String {
        let root = self.kodak_install.trim();
        if root.is_empty() {
            return "Not set. The scanner program (Pakon7.hex) is looked for in this folder.".into();
        }
        if !Path::new(root).is_dir() {
            return "Not a folder.".into();
        }
        match find_file(Path::new(root), "Pakon7.hex", SEARCH_DEPTH) {
            Some(p) => format!("Found {}", p.display()),
            None => "Pakon7.hex not found under this folder (searched 4 levels).".into(),
        }
    }

    /// One line for the settings dialog: whether the firmware file to be used is a known image.
    pub fn firmware_check(&self) -> String {
        let Some(p) = self.firmware_path() else {
            return "No scanner program found: choose the Kodak software folder above, or a file here.".into();
        };
        match fs::read_to_string(&p) {
            Err(e) => format!("{}: {e}", p.display()),
            Ok(text) => match Image::parse(&text) {
                Err(e) => format!("{}: not a scanner program file ({e})", p.display()),
                Ok(img) => match firmware::identify(&img) {
                    Ok(k) => format!("Found {} ({}), a known scanner program.", p.display(), k.name),
                    Err(e) => format!("{}: not accepted ({e:?})", p.display()),
                },
            },
        }
    }
}

pub const SEARCH_DEPTH: usize = 4;
/// Directory entries looked at in one search (a bound for odd folders such as a drive root).
const SEARCH_ENTRIES: usize = 20_000;

/// Breadth-first search for a file name under `root`, bounded in depth and in entries.
pub fn find_file(root: &Path, name: &str, depth: usize) -> Option<PathBuf> {
    let mut level = vec![root.to_path_buf()];
    let mut seen = 0usize;
    for _ in 0..=depth {
        let mut next = Vec::new();
        for d in &level {
            let Ok(rd) = fs::read_dir(d) else { continue };
            for e in rd.flatten() {
                seen += 1;
                if seen > SEARCH_ENTRIES {
                    return None;
                }
                let p = e.path();
                if p.is_dir() {
                    next.push(p);
                } else if e.file_name().to_string_lossy().eq_ignore_ascii_case(name) {
                    return Some(p);
                }
            }
        }
        level = next;
    }
    None
}

/// The per-user config folder: `%APPDATA%\pakon-fx35`, `$XDG_CONFIG_HOME/pakon-fx35` (else
/// `~/.config/pakon-fx35`), `~/Library/Application Support/pakon-fx35`.
pub fn config_dir() -> Option<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let base = if cfg!(windows) {
        env("APPDATA")?
    } else if cfg!(target_os = "macos") {
        env("HOME")?.join("Library").join("Application Support")
    } else {
        env("XDG_CONFIG_HOME").or_else(|| env("HOME").map(|h| h.join(".config")))?
    };
    Some(base.join("pakon-fx35"))
}

fn default_output_root() -> PathBuf {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    home.unwrap_or_else(|| PathBuf::from(".")).join("Pakon scans")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_through_the_file() {
        let dir = std::env::temp_dir().join(format!("pakon-gui-settings-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let s = Settings {
            kodak_install: "C:\\Kodak copy".into(),
            firmware: String::new(),
            output_root: "D:\\scans".into(),
            film: 2,
            bw_c41: true,
            res: 1,
            dx_raw: true,
        };
        s.save(&dir).unwrap();
        assert_eq!(Settings::load(&dir), s);
        // Garbage scan choices fall back to the defaults (colour, Base 16, no raw DX).
        let g = Settings::parse("film = 9\nres = x\nbw_c41 = maybe\ndx_raw = yes");
        assert_eq!((g.film, g.res, g.bw_c41, g.dx_raw), (0, 0, false, false));
        assert!(!dir.join("settings.txt.part").exists());
        // Unknown keys and junk lines are ignored.
        assert_eq!(Settings::parse("x = 1\njunk\nfirmware=a.hex").firmware, "a.hex");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn firmware_is_found_under_the_install_path() {
        let dir = std::env::temp_dir().join(format!("pakon-gui-fw-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("a/b")).unwrap();
        fs::write(dir.join("a/b/Pakon7.hex"), ":00000001FF\n").unwrap();
        let s = Settings { kodak_install: dir.to_string_lossy().into_owned(), ..Default::default() };
        assert_eq!(s.firmware_path().unwrap(), dir.join("a/b/Pakon7.hex"));
        // An explicit file wins.
        let s = Settings { firmware: "x.hex".into(), ..s };
        assert_eq!(s.firmware_path().unwrap(), PathBuf::from("x.hex"));
        let _ = fs::remove_dir_all(&dir);
    }
}
