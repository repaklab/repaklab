//! The settings file: `settings.toml` in the per-user config dir (docs/design/gui.md §4.5); an
//! older `settings.txt` (`key = value`, one per line) is read when there is no settings.toml.
//! Paths only; nothing Kodak is copied.

use std::fs;
use std::path::{Path, PathBuf};

use pakon_fx35::firmware;
use pakon_fx35::ihex::Image;

/// What the user sets. Empty string = not set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// The user's own copy of the original driver. No longer used (our own firmware and the
    /// bundled colour data replace it); kept so an existing settings file round-trips.
    pub kodak_install: String,
    /// A firmware file to load instead of our own (optional override).
    pub firmware: String,
    /// Where scan folders go.
    pub output_root: String,
    /// The Scan screen's film choice (0 colour C-41, 1 slide, 2 B&W, 3 colour ECN-2) and the
    /// B&W-as-colour flag.
    pub film: i32,
    pub bw_c41: bool,
    /// The Scan screen's resolution (0 Base 16, 1 Base 8, 2 Base 4; Base 4 always scans IR).
    pub res: i32,
    /// Record the raw DX sensor readings during a scan (dx-raw.csv, for our own decoder). On by
    /// default.
    pub dx_raw: bool,
    /// Infrared dust and scratch removal at Base 8 / 16 (colour negative only). On by default.
    pub ir_clean: bool,
    /// The Scan screen's "Cut strips" choice (off = uncut roll).
    pub cut_strips: bool,
    /// Keep the scanner warm after a roll (LEDs lit, corrections kept, at most 5 min idle) so
    /// the next roll of the same mode starts without calibrating. On by default.
    pub hot_start: bool,
    /// Batch: successive rolls go into one batch folder as roll_01, roll_02, ...
    pub batch: bool,
    /// Export each finished roll by itself with the current export settings.
    pub auto_export: bool,
    /// Show the activity log on the Scan screen (Settings > Advanced; activity.txt is written
    /// either way).
    pub debug_log: bool,
    /// The window's last position and size in physical pixels (x, y, width, height), kept from
    /// its last unmaximized state, and whether it was maximized.
    pub window: Option<(i32, i32, u32, u32)>,
    pub window_max: bool,
    /// The contact sheet's thumbnail size (cell width, px; its Size slider).
    pub sheet_cell: u32,
}

/// Defaults: IR and raw DX on (user decision 2026-12-09: read IR and DX by default).
impl Default for Settings {
    fn default() -> Self {
        Settings {
            kodak_install: String::new(),
            firmware: String::new(),
            output_root: String::new(),
            film: 0,
            bw_c41: false,
            res: 0,
            dx_raw: true,
            ir_clean: true,
            cut_strips: false,
            hot_start: true,
            batch: false,
            auto_export: false,
            debug_log: false,
            window: None,
            window_max: false,
            sheet_cell: SHEET_CELL,
        }
    }
}

/// The contact sheet's default thumbnail width and the Size slider's range (roll.slint).
pub const SHEET_CELL: u32 = 204;
const SHEET_CELL_RANGE: std::ops::RangeInclusive<u32> = 100..=480;

/// The settings file (since 2026-12-11).
const FILE: &str = "settings.toml";
/// The older `key = value` file: read when there is no [`FILE`]; the next save writes the TOML
/// file and leaves this one as it is.
const OLD_FILE: &str = "settings.txt";

impl Settings {
    /// The older settings.txt.
    pub fn parse(text: &str) -> Settings {
        let mut s = Settings::default();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            s.apply(k.trim(), v.trim());
        }
        s
    }

    /// A settings.toml: each key as the old file spelled it (booleans 1/0, the window as
    /// `x,y,w,h`), so both files go through the same checks; an unreadable file gives the defaults.
    pub fn parse_toml(text: &str) -> Settings {
        let mut s = Settings::default();
        let Ok(t) = text.parse::<toml::Table>() else { return s };
        for (k, v) in &t {
            let v = match v {
                toml::Value::String(x) => x.clone(),
                toml::Value::Integer(n) => n.to_string(),
                toml::Value::Boolean(b) => if *b { "1" } else { "0" }.to_string(),
                toml::Value::Array(a) => a.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(","),
                _ => continue,
            };
            s.apply(k, &v);
        }
        s
    }

    fn apply(&mut self, k: &str, v: &str) {
        let s = self;
        {
            let v = v.to_string();
            // A value that is not one of the offered choices keeps the default.
            let choice = |max: i32| v.parse::<i32>().ok().filter(|n| (0..=max).contains(n));
            match k {
                "kodak_install" => s.kodak_install = v.clone(),
                "firmware" => s.firmware = v.clone(),
                "output_root" => s.output_root = v.clone(),
                // ECN-2 (3) is parked: a stored 3 opens as C-41.
                "film" => s.film = choice(2).unwrap_or(0),
                "res" => s.res = choice(2).unwrap_or(0),
                "bw_c41" => s.bw_c41 = v == "1",
                // "1" / "0"; anything else keeps the default (on).
                "dx_raw" => s.dx_raw = v != "0",
                "ir_clean" => s.ir_clean = v != "0",
                "cut_strips" => s.cut_strips = v == "1",
                "hot_start" => s.hot_start = v != "0",
                "batch" => s.batch = v == "1",
                "auto_export" => s.auto_export = v == "1",
                "debug_log" => s.debug_log = v == "1",
                "window" => {
                    let n: Vec<i64> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
                    // Only a plausible window: four numbers, at least 400 x 300.
                    if let [x, y, w, h] = n[..]
                        && (400..=20_000).contains(&w)
                        && (300..=20_000).contains(&h)
                        && x.abs() <= 50_000
                        && y.abs() <= 50_000
                    {
                        s.window = Some((x as i32, y as i32, w as u32, h as u32));
                    }
                }
                "window_max" => s.window_max = v == "1",
                "sheet_cell" => {
                    if let Some(c) = v.parse::<u32>().ok().filter(|c| SHEET_CELL_RANGE.contains(c)) {
                        s.sheet_cell = c;
                    }
                }
                _ => {}
            }
        }
    }

    /// The settings.toml text (same keys as the old settings.txt).
    pub fn to_toml(&self) -> String {
        let q = |s: &str| toml::Value::String(s.to_string()).to_string();
        format!(
            "# pakon-fx35 GUI settings (Settings dialog, Scan screen choices, window place).\n\
             kodak_install = {}\nfirmware = {}\noutput_root = {}\nfilm = {}  # 0 colour C-41, 1 slide, 2 B&W\nbw_c41 = {}\nres = {}  # 0 Base 16, 1 Base 8, 2 Base 4\ndx_raw = {}\nir_clean = {}\ncut_strips = {}\nhot_start = {}\nbatch = {}\nauto_export = {}\ndebug_log = {}\nsheet_cell = {}\n",
            q(&self.kodak_install),
            q(&self.firmware),
            q(&self.output_root),
            self.film,
            self.bw_c41,
            self.res,
            self.dx_raw,
            self.ir_clean,
            self.cut_strips,
            self.hot_start,
            self.batch,
            self.auto_export,
            self.debug_log,
            self.sheet_cell
        ) + &match self.window {
            Some((x, y, w, h)) => format!("window = [{x}, {y}, {w}, {h}]  # x, y, width, height (px)\nwindow_max = {}\n", self.window_max),
            None => String::new(),
        }
    }

    /// Read `dir/settings.toml`, else the older `dir/settings.txt`; a missing or unreadable file
    /// gives the defaults.
    pub fn load(dir: &Path) -> Settings {
        let mut s = match fs::read_to_string(dir.join(FILE)) {
            Ok(t) => Settings::parse_toml(&t),
            Err(_) => fs::read_to_string(dir.join(OLD_FILE)).map(|t| Settings::parse(&t)).unwrap_or_default(),
        };
        if s.output_root.is_empty() {
            s.output_root = default_output_root().to_string_lossy().into_owned();
        }
        s
    }

    /// Write `dir/settings.toml` (as `.part`, then renamed).
    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        fs::create_dir_all(dir)?;
        let part = dir.join(format!("{FILE}.part"));
        fs::write(&part, self.to_toml())?;
        fs::rename(&part, dir.join(FILE))
    }

    /// A firmware file to load instead of our own embedded firmware, if one is set.
    pub fn firmware_path(&self) -> Option<PathBuf> {
        let f = self.firmware.trim();
        (!f.is_empty()).then(|| PathBuf::from(f))
    }

    /// One line for the settings dialog: which firmware will be loaded.
    pub fn firmware_check(&self) -> String {
        let Some(p) = self.firmware_path() else {
            return "The app's own firmware is used.".into();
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
            ir_clean: true,
            cut_strips: true,
            hot_start: false,
            batch: true,
            auto_export: true,
            debug_log: true,
            window: Some((-1200, 40, 1400, 900)),
            window_max: true,
            sheet_cell: 320,
        };
        // Migration: an old settings.txt is read when there is no settings.toml; the next save
        // writes settings.toml, which wins from then on.
        fs::create_dir_all(&dir).unwrap();
        let old = "kodak_install = C:\\Kodak copy\nfirmware = \noutput_root = D:\\scans\nfilm = 2\nbw_c41 = 1\nres = 1\ndx_raw = 1\nir_clean = 1\ncut_strips = 1\nhot_start = 0\nbatch = 1\nauto_export = 1\ndebug_log = 1\nsheet_cell = 320\nwindow = -1200,40,1400,900\nwindow_max = 1\n";
        fs::write(dir.join(OLD_FILE), old).unwrap();
        assert_eq!(Settings::load(&dir), s);
        let mut s2 = s.clone();
        s2.res = 2;
        s2.save(&dir).unwrap();
        assert!(dir.join(FILE).exists() && dir.join(OLD_FILE).exists());
        assert_eq!(Settings::load(&dir), s2);
        s.save(&dir).unwrap();
        assert_eq!(Settings::load(&dir), s);
        assert!(fs::read_to_string(dir.join(FILE)).unwrap().contains("window = [-1200, 40, 1400, 900]"));
        // Garbage scan choices fall back to the defaults (colour, Base 16, raw DX and IR on);
        // missing keys too; only an explicit 0 turns raw DX / IR off.
        let g = Settings::parse("film = 9\nres = x\nbw_c41 = maybe\ndx_raw = yes\nir_clean = on");
        assert_eq!((g.film, g.res, g.bw_c41, g.dx_raw, g.ir_clean), (0, 0, false, true, true));
        assert_eq!(Settings::parse("film = 3").film, 0); // ECN-2 is parked
        let o = Settings::parse("dx_raw = 0\nir_clean = 0");
        assert!(!o.dx_raw && !o.ir_clean && Settings::parse("").ir_clean);
        assert!(!dir.join("settings.toml.part").exists());
        // Unknown keys and junk lines are ignored.
        assert_eq!(Settings::parse("x = 1\njunk\nfirmware=a.hex").firmware, "a.hex");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Our own firmware unless a file is set; a Kodak install alone no longer selects Pakon7.
    #[test]
    fn own_firmware_unless_a_file_is_set() {
        let s = Settings { kodak_install: "C:\\Kodak copy".into(), ..Default::default() };
        assert_eq!(s.firmware_path(), None);
        assert!(s.firmware_check().contains("own firmware"));
        let s = Settings { firmware: " x.hex ".into(), ..s };
        assert_eq!(s.firmware_path().unwrap(), PathBuf::from("x.hex"));
    }
}
