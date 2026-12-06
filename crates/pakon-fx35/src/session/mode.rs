//! Scan modes: the resolution (`ScanPictures` iResolution, picks a DPI entry of `CiConfigScan`)
//! and the film colour (iFilmColor, picks the light config, the film densities, the film-detect
//! thresholds, the framing polarity and the colour path). Values and sources:
//! docs/re/capture-scan.md §11. Pure data, no USB.
//!
//! Supported for scanning (phase A): Base 8 and Base 16, all four film colours. Base 4 (the
//! FPGA's binned mode) and the IR lane are refused until an XP capture of the original shows
//! their packets (capture-scan.md §11.4).

use crate::frames::{self, Format};

/// Scan resolution (tlx `RESOLUTION_000`: Base 4 = 0, Base 8 = 1, Base 16 = 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Base4,
    Base8,
    Base16,
}

/// Why Base 4 is refused (no packet of the binned mode has been seen from the original).
pub const BASE4_REFUSED: &str = "Base 4 is not supported yet: it uses the FPGA's binned mode (reg 0 value 2, calibration first pixel 3, period 450, motor speed > any captured), which no capture of the original shows. An XP capture of TLXClientDemo scanning Base 4 colour negative is needed first (docs/re/capture-scan.md §11.4, capture 1)";
/// Why the IR lane is refused.
pub const IR_REFUSED: &str = "Scratch Removal (IR) is not supported yet: the IR enable (0x80 = 3 / 2), the IR mode bit (reg 0 0x100), IR currents/on-times and the IR motor speeds were never captured. An XP capture of TLXClientDemo scanning Base 16 with Scratch Removal ticked is needed first (docs/re/capture-scan.md §11.4, capture 3)";

impl Resolution {
    pub const ALL: [Resolution; 3] = [Resolution::Base4, Resolution::Base8, Resolution::Base16];

    /// TLB's resolution code (0, 1, 2), also the index into the EEPROM's per-resolution fields.
    pub fn code(self) -> usize {
        match self {
            Resolution::Base4 => 0,
            Resolution::Base8 => 1,
            Resolution::Base16 => 2,
        }
    }

    pub fn name(self) -> &'static str {
        self.format().name
    }

    /// The CLI spelling: `4`, `8`, `16`.
    pub fn arg(self) -> &'static str {
        match self {
            Resolution::Base4 => "4",
            Resolution::Base8 => "8",
            Resolution::Base16 => "16",
        }
    }

    /// `4`, `8`, `16` (also `base4` ...).
    pub fn parse(s: &str) -> Option<Resolution> {
        match s.trim().to_ascii_lowercase().trim_start_matches("base").trim() {
            "4" => Some(Resolution::Base4),
            "8" => Some(Resolution::Base8),
            "16" => Some(Resolution::Base16),
            _ => None,
        }
    }

    /// Phase A: Base 8 and Base 16; Base 4 refused with [`BASE4_REFUSED`].
    pub fn supported(self) -> Result<(), &'static str> {
        match self {
            Resolution::Base4 => Err(BASE4_REFUSED),
            _ => Ok(()),
        }
    }

    /// The framing constants (`CiConfigScan` +0x68 P, +0x6C L, +0x70 pitch, +0x88 stagger).
    pub fn format(self) -> Format {
        match self {
            Resolution::Base4 => frames::BASE4,
            Resolution::Base8 => frames::BASE8,
            Resolution::Base16 => frames::BASE16,
        }
    }

    /// Channel stagger (`CiConfigScan` +0x88, `CiBufferStrip::bInit`): G from line j + s, B
    /// from j + 2s. 4 / 6 / 8.
    pub fn stagger(self) -> usize {
        self.format().decimation
    }

    /// Scan pixels per line P (+0x68): 1000 / 1500 / 2000.
    pub fn pixels(self) -> usize {
        self.format().pixels
    }

    /// Our strip bound: 150 000 lines at Base 16 (≈ 1.76 m), the same film length at the other
    /// resolutions (scaled by the frame pitch in lines).
    pub fn max_lines(self) -> usize {
        150_000 * self.format().pitch / frames::BASE16.pitch
    }
}

/// Film colour (tlx `FILM_COLOR`: negative 1, positive 2, B&W 4, B&W C41 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilmType {
    Negative,
    Positive,
    Bw,
    BwC41,
}

impl FilmType {
    pub const ALL: [FilmType; 4] = [
        FilmType::Negative,
        FilmType::Positive,
        FilmType::Bw,
        FilmType::BwC41,
    ];

    /// TLB's `FILM_COLOR` value.
    pub fn code(self) -> u8 {
        match self {
            FilmType::Negative => 1,
            FilmType::Positive => 2,
            FilmType::Bw => 4,
            FilmType::BwC41 => 8,
        }
    }

    /// The CLI spelling: `neg`, `pos`, `bw`, `bw-c41`.
    pub fn arg(self) -> &'static str {
        match self {
            FilmType::Negative => "neg",
            FilmType::Positive => "pos",
            FilmType::Bw => "bw",
            FilmType::BwC41 => "bw-c41",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            FilmType::Negative => "colour negative",
            FilmType::Positive => "positive (slide)",
            FilmType::Bw => "B&W",
            FilmType::BwC41 => "B&W C41",
        }
    }

    pub fn parse(s: &str) -> Option<FilmType> {
        let s = s.trim().to_ascii_lowercase();
        FilmType::ALL.into_iter().find(|f| f.arg() == s)
    }

    /// The light config TLB uses (`CiConfigDpi::sub_100109f0`; `bBeforeScan` maps positive to
    /// colour negative, 1002dd5b): its corrections, thresholds and densities.
    pub fn light_config(self) -> &'static str {
        match self {
            FilmType::Negative | FilmType::Positive => "ColNeg",
            FilmType::Bw => "BnW",
            FilmType::BwC41 => "BnW_C41",
        }
    }

    /// Film densities R, G, B of the light config (`sub_10020230`): open-gate duty caps are
    /// 10^−D, film duties open-gate × 10^D. (D_Ir, 0 / .08 / .08, belongs to the IR lane.)
    pub fn density(self) -> [f64; 3] {
        match self {
            FilmType::Negative | FilmType::Positive => [0.144, 0.4, 0.715],
            FilmType::Bw => [0.0, 0.03, 0.0],
            FilmType::BwC41 => [0.1, 0.25, 0.25],
        }
    }

    /// `DetectWhite_G` / `DetectFilm_G` of the light config (`CiConfigDpi` ctor 10010280).
    pub fn thresholds(self) -> (f64, f64) {
        match self {
            FilmType::Bw => (63500.0, 61500.0),
            _ => (61000.0, 54000.0),
        }
    }

    /// Positive film: `bBeforeScan` calls `bDrvLampOn` a second time with the open-gate duties
    /// (1002e40a), after the one with the film duties: one more 0x82.
    pub fn open_gate_at_scan(self) -> bool {
        self == FilmType::Positive
    }

    /// Polarity of the framing statistic (`sub_10006870`: the mean for positive, 255 − mean
    /// otherwise).
    pub fn framing(self) -> frames::Film {
        match self {
            FilmType::Positive => frames::Film::Positive,
            _ => frames::Film::Negative,
        }
    }
}

/// Resolution and film colour of one scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mode {
    pub res: Resolution,
    pub film: FilmType,
}

impl Default for Mode {
    /// The v1 scan: Base 16, colour negative.
    fn default() -> Self {
        Mode {
            res: Resolution::Base16,
            film: FilmType::Negative,
        }
    }
}

impl Mode {
    /// `resolution Base 8` / `film pos` lines as `scan` writes them into scan.txt.
    pub fn to_text(self) -> String {
        format!("resolution {}\nfilm {}\n", self.res.arg(), self.film.arg())
    }

    /// Reads the `resolution` and `film` lines of a scan.txt; a scan.txt without them (scans
    /// before modes existed) is the v1 mode, Base 16 colour negative.
    pub fn from_text(t: &str) -> Result<Mode, String> {
        let mut m = Mode::default();
        for l in t.lines() {
            let mut it = l.splitn(2, ' ');
            match (it.next(), it.next()) {
                (Some("resolution"), Some(v)) => {
                    // Older scan.txt files have a longer "resolution Base 16: ..." line.
                    let v = v.split(':').next().unwrap_or(v);
                    m.res = Resolution::parse(v).ok_or(format!("scan.txt: resolution {v:?}"))?;
                }
                (Some("film"), Some(v)) => {
                    m.film = FilmType::parse(v).ok_or(format!("scan.txt: film {v:?}"))?;
                }
                _ => {}
            }
        }
        Ok(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The per-film values of TLB's light configs, and the mode line of scan.txt read back.
    #[test]
    fn film_values_and_scan_txt() {
        let d = |f: FilmType| f.density().map(|d| (1.0 / 10f64.powf(d) * 1000.0).round());
        assert_eq!(d(FilmType::Negative), [718.0, 398.0, 193.0]);
        assert_eq!(d(FilmType::Positive), d(FilmType::Negative));
        assert_eq!(d(FilmType::Bw), [1000.0, 933.0, 1000.0]);
        assert_eq!(d(FilmType::BwC41), [794.0, 562.0, 562.0]);
        assert_eq!(FilmType::Bw.thresholds(), (63500.0, 61500.0));
        assert_eq!(FilmType::BwC41.thresholds(), (61000.0, 54000.0));
        assert_eq!(Resolution::Base8.max_lines(), 112_523);
        assert!(Resolution::Base4.supported().is_err());
        let m = Mode {
            res: Resolution::Base8,
            film: FilmType::BwC41,
        };
        assert_eq!(Mode::from_text(&format!("model F-135 Plus\n{}", m.to_text())), Ok(m));
        // A v1 scan.txt (no mode lines; its resolution line carries more text).
        assert_eq!(
            Mode::from_text("resolution Base 16: window reg4 81 / reg5 2081\n"),
            Ok(Mode::default())
        );
        assert_eq!(Mode::from_text("model x\n"), Ok(Mode::default()));
    }
}
