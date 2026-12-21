//! The settings file: `settings.toml` in the per-user config dir (docs/design/gui.md §4.5).
//! Paths only; nothing Kodak is copied.

use std::fs;
use std::path::{Path, PathBuf};

use repak_lab::firmware;
use repak_lab::ihex::Image;

/// What the user sets. Empty string = not set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// A firmware file to load instead of our own (optional override).
    pub firmware: String,
    /// Where new rolls (`.fx35` files) go.
    pub output_root: String,
    /// The Scan screen's film choice (0 colour C-41, 1 slide, 2 B&W) and the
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
    /// The export file-name pattern (`frame_%frame%`; empty = that default). See
    /// `export::name_pattern`.
    pub export_name: String,
    /// The export dialog's "Open folder when done" (off by default).
    pub export_open: bool,
    /// The export dialog's print-ready pages (docs/design/print.md §3), as `print_*` keys.
    pub print: PrintSettings,
}

/// The print panel's choices (the RollState `print-*` properties).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintSettings {
    /// A paper id of `repak_lab::print::PAPERS`.
    pub paper: String,
    /// 0 one per page, 1 grid, 2 index.
    pub layout: i32,
    /// 0 Fill, 1 Fit.
    pub fit: i32,
    pub border_mm: u32,
    pub bleed_mm: u32,
    /// Grid print size: index into `roll_view::PRINT_CELLS`.
    pub cell: i32,
    pub cols: u32,
    pub copies: u32,
    pub caption: String,
}

impl Default for PrintSettings {
    fn default() -> Self {
        PrintSettings { paper: "4x6".into(), layout: 0, fit: 0, border_mm: 0, bleed_mm: 0, cell: 1, cols: 6, copies: 1, caption: String::new() }
    }
}

/// Defaults: IR and raw DX on (user decision 2026-12-09: read IR and DX by default).
impl Default for Settings {
    fn default() -> Self {
        Settings {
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
            export_name: String::new(),
            export_open: false,
            print: PrintSettings::default(),
        }
    }
}

/// The contact sheet's default thumbnail width and the Size slider's range (roll.slint).
pub const SHEET_CELL: u32 = 204;
const SHEET_CELL_RANGE: std::ops::RangeInclusive<u32> = 100..=480;

/// The print panel's slider ranges (roll.slint); values outside them keep the default.
pub const PRINT_COLS: std::ops::RangeInclusive<u32> = 3..=10;
pub const PRINT_COPIES: std::ops::RangeInclusive<u32> = 1..=10;
pub const PRINT_BORDER_MM: u32 = 20;
pub const PRINT_BLEED_MM: u32 = 5;

/// A slider's value rounded and kept within `r`.
pub fn within(v: f32, r: &std::ops::RangeInclusive<u32>) -> u32 {
    v.round().clamp(*r.start() as f32, *r.end() as f32) as u32
}

/// The settings file.
const FILE: &str = "settings.toml";

impl Settings {
    /// A settings.toml: each value goes through [`Self::apply`]'s checks as text (booleans
    /// 1/0, the window as `x,y,w,h`); an unreadable file gives the defaults.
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
                "firmware" => s.firmware = v.clone(),
                "output_root" => s.output_root = v.clone(),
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
                "export_name" => s.export_name = v.clone(),
                "export_open" => s.export_open = v == "1",
                // Print panel: values outside the controls' ranges keep the default.
                "print_paper" if repak_lab::print::paper(&v).is_some() => s.print.paper = v.to_lowercase(),
                "print_layout" => s.print.layout = choice(2).unwrap_or(0),
                "print_fit" => s.print.fit = choice(1).unwrap_or(0),
                "print_cell" => s.print.cell = choice(3).unwrap_or(1),
                "print_border" => s.print.border_mm = v.parse().ok().filter(|n| *n <= PRINT_BORDER_MM).unwrap_or(0),
                "print_bleed" => s.print.bleed_mm = v.parse().ok().filter(|n| *n <= PRINT_BLEED_MM).unwrap_or(0),
                "print_cols" => s.print.cols = v.parse().ok().filter(|n| PRINT_COLS.contains(n)).unwrap_or(6),
                "print_copies" => s.print.copies = v.parse().ok().filter(|n| PRINT_COPIES.contains(n)).unwrap_or(1),
                "print_caption" => s.print.caption = v.clone(),
                "sheet_cell" => {
                    if let Some(c) = v.parse::<u32>().ok().filter(|c| SHEET_CELL_RANGE.contains(c)) {
                        s.sheet_cell = c;
                    }
                }
                _ => {}
            }
        }
    }

    /// The settings.toml text.
    pub fn to_toml(&self) -> String {
        let q = |s: &str| toml::Value::String(s.to_string()).to_string();
        format!(
            "# repak-lab GUI settings (Settings dialog, Scan screen choices, window place).\n\
             firmware = {}\noutput_root = {}\nfilm = {}  # 0 colour C-41, 1 slide, 2 B&W\nbw_c41 = {}\nres = {}  # 0 Base 16, 1 Base 8, 2 Base 4\ndx_raw = {}\nir_clean = {}\ncut_strips = {}\nhot_start = {}\nbatch = {}\nauto_export = {}\ndebug_log = {}\nsheet_cell = {}\nexport_name = {}\nexport_open = {}\n",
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
            self.sheet_cell,
            q(&self.export_name),
            self.export_open
        ) + &format!(
            "print_paper = {}\nprint_layout = {}  # 0 one per page, 1 grid, 2 index\nprint_fit = {}  # 0 fill, 1 fit\nprint_border = {}\nprint_bleed = {}\nprint_cell = {}  # grid print size: 0 3.5x5, 1 4x6, 2 5x7, 3 SELPHY card\nprint_cols = {}\nprint_copies = {}\nprint_caption = {}\n",
            q(&self.print.paper),
            self.print.layout,
            self.print.fit,
            self.print.border_mm,
            self.print.bleed_mm,
            self.print.cell,
            self.print.cols,
            self.print.copies,
            q(&self.print.caption)
        ) + &match self.window {
            Some((x, y, w, h)) => format!("window = [{x}, {y}, {w}, {h}]  # x, y, width, height (px)\nwindow_max = {}\n", self.window_max),
            None => String::new(),
        }
    }

    /// Read `dir/settings.toml`; a missing or unreadable file gives the defaults.
    pub fn load(dir: &Path) -> Settings {
        let mut s = fs::read_to_string(dir.join(FILE)).map(|t| Settings::parse_toml(&t)).unwrap_or_default();
        if s.output_root.is_empty() {
            s.output_root = default_output_root().to_string_lossy().into_owned();
        }
        s
    }

    /// No settings file yet in `dir`: the first start, which shows the setup dialog. Asked after
    /// [`config_dir`], so a settings file copied from the old pakon-fx35 folder counts.
    pub fn first_run(dir: &Path) -> bool {
        !dir.join(FILE).exists()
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

/// The per-user config folder: `%APPDATA%\repak-lab`, `$XDG_CONFIG_HOME/repak-lab` (else
/// `~/.config/repak-lab`), `~/Library/Application Support/repak-lab`.
pub fn config_dir() -> Option<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let base = if cfg!(windows) {
        env("APPDATA")?
    } else if cfg!(target_os = "macos") {
        env("HOME")?.join("Library").join("Application Support")
    } else {
        env("XDG_CONFIG_HOME").or_else(|| env("HOME").map(|h| h.join(".config")))?
    };
    let dir = base.join("repak-lab");
    // Once, after the rename from pakon-fx35 (2026-12-13): copy the old settings file across. The
    // old folder is left as it is.
    let old = base.join("pakon-fx35").join(FILE);
    if !dir.join(FILE).exists() && old.is_file() && fs::create_dir_all(&dir).is_ok() {
        let _ = fs::copy(&old, dir.join(FILE));
    }
    Some(dir)
}

fn default_output_root() -> PathBuf {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    home.unwrap_or_else(|| PathBuf::from(".")).join("Repak Lab scans")
}

/// The setup dialog's scan folder: trimmed and created if it is not there yet; `Err` says why
/// it cannot be used.
pub fn make_output_root(path: &str) -> Result<PathBuf, String> {
    let p = PathBuf::from(path.trim());
    if p.as_os_str().is_empty() {
        return Err("Choose a folder for the scans.".into());
    }
    fs::create_dir_all(&p).map_err(|e| format!("{} cannot be created: {e}", p.display()))?;
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_through_the_file() {
        let dir = std::env::temp_dir().join(format!("pakon-gui-settings-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let s = Settings {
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
            export_name: "%roll%_%no%_%frame%".into(),
            export_open: true,
            print: PrintSettings {
                paper: "selphy-postcard".into(),
                layout: 2,
                fit: 1,
                border_mm: 4,
                bleed_mm: 2,
                cell: 3,
                cols: 8,
                copies: 3,
                caption: "%roll% %frame%".into(),
            },
        };
        // Missing file: the defaults; a saved file reads back as saved.
        assert_eq!(Settings::load(&dir).res, 0);
        s.save(&dir).unwrap();
        assert_eq!(Settings::load(&dir), s);
        let mut s2 = s.clone();
        s2.res = 2;
        s2.save(&dir).unwrap();
        assert_eq!(Settings::load(&dir), s2);
        s.save(&dir).unwrap();
        assert!(fs::read_to_string(dir.join(FILE)).unwrap().contains("window = [-1200, 40, 1400, 900]"));
        assert!(!dir.join("settings.toml.part").exists());
        // Garbage scan choices fall back to the defaults (colour, Base 16, raw DX and IR on);
        // missing keys too; only an explicit false turns raw DX / IR off.
        let g = Settings::parse_toml("film = 9\nres = \"x\"\nbw_c41 = \"maybe\"\ndx_raw = \"yes\"\nir_clean = \"on\"");
        assert_eq!((g.film, g.res, g.bw_c41, g.dx_raw, g.ir_clean), (0, 0, false, true, true));
        assert_eq!(Settings::parse_toml("film = 3").film, 0);
        let o = Settings::parse_toml("dx_raw = false\nir_clean = false");
        assert!(!o.dx_raw && !o.ir_clean && Settings::parse_toml("").ir_clean);
        // Unknown keys are ignored; a file that is not TOML gives the defaults.
        assert_eq!(Settings::parse_toml("x = 1\nfirmware = \"a.hex\"").firmware, "a.hex");
        assert_eq!(Settings::parse_toml("junk\nfirmware=a.hex"), Settings::default());
        let _ = fs::remove_dir_all(&dir);
    }

    /// The first start (no settings file) until the setup dialog saves one; its folder is
    /// created, and a path that cannot be a folder is refused.
    #[test]
    fn first_run_until_the_setup_saves() {
        let dir = std::env::temp_dir().join(format!("pakon-gui-setup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert!(Settings::first_run(&dir));
        let s = Settings::load(&dir);
        assert!(s.output_root.ends_with("Repak Lab scans") && !s.export_open);
        let root = make_output_root(&format!(" {} ", dir.join("scans").display())).unwrap();
        assert!(root.is_dir());
        Settings { output_root: root.to_string_lossy().into_owned(), ..s }.save(&dir).unwrap();
        assert!(!Settings::first_run(&dir));
        assert!(make_output_root("  ").is_err());
        assert!(make_output_root(&dir.join("settings.toml").join("x").to_string_lossy()).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Our own firmware unless a file is set.
    #[test]
    fn own_firmware_unless_a_file_is_set() {
        let s = Settings::default();
        assert_eq!(s.firmware_path(), None);
        assert!(s.firmware_check().contains("own firmware"));
        let s = Settings { firmware: " x.hex ".into(), ..s };
        assert_eq!(s.firmware_path().unwrap(), PathBuf::from("x.hex"));
    }
}
