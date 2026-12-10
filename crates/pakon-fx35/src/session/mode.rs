//! Scan modes: the resolution (`ScanPictures` iResolution, picks a DPI entry of `CiConfigScan`)
//! and the film colour (iFilmColor, picks the light config, the film densities, the film-detect
//! thresholds, the framing polarity and the colour path). Values and sources:
//! docs/re/capture-scan.md §11. Pure data, no USB.
//!
//! Supported for scanning: Base 8 and Base 16, all four film colours, without IR (phase A);
//! Base 4 colour negative WITH the IR lane (phase B/C, from the run-6 PSI capture,
//! docs/design/session.md §11.10). Base 4 is built only as the run-6 mode, so in this crate
//! `Resolution::Base4` implies the IR lane ([`Resolution::ir`]). Refused because no capture
//! shows their packets: Base 4 without IR, IR at Base 8 / 16, and Base 4 with any film other
//! than colour negative.

use crate::frames::{self, Format};

/// Scan resolution (tlx `RESOLUTION_000`: Base 4 = 0, Base 8 = 1, Base 16 = 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Base4,
    Base8,
    Base16,
}

/// Why Base 4 without IR is refused (run 6 shows Base 4 only with the IR lane).
pub const BASE4_REFUSED: &str = "Base 4 without Scratch Removal (IR) is not supported: the only Base-4 capture of the original (run 6, PSI) scans with the IR lane; the visible-only binned mode (reg 6 0x753, reg 0 0x62/0x63, period 450, motor 0x6277, 3000-sample lines) was never captured. Use `--res 4 --ir`";
/// Kept for callers of the Base-4-only era; IR is accepted at every resolution since
/// 2026-12-09 (user decision), so nothing returns it any more.
pub const IR_REFUSED: &str = "Scratch Removal (IR) is not available for this mode";
/// Why IR is refused for films other than colour negative (at any resolution).
pub const IR_FILM_REFUSED: &str = "Scratch Removal (IR) is supported for colour negative only: positive film's second 0x82 (which IR duty TLB passes there is not traced) and the B&W / B&W C41 IR light configs (IR density .08) have no capture and are not checked on hardware";
/// Why Base 4 is refused for films other than colour negative.
pub const BASE4_FILM_REFUSED: &str = "Base 4 + IR is supported for colour negative only (run 6): positive film's second 0x82 at the scan and the B&W / B&W C41 IR light configs (IR density .08) were never captured at Base 4";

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

    /// Every resolution can be scanned: Base 8 and Base 16 without IR, Base 4 with IR (and
    /// colour negative only, [`Mode::supported`]).
    pub fn supported(self) -> Result<(), &'static str> {
        Ok(())
    }

    /// The IR lane is required: Base 4 (run 6 scans Base 4 only with IR; Base 4 without IR is
    /// not built, [`BASE4_REFUSED`]). At Base 8 / 16 IR is optional ([`Resolution::with_ir`]).
    pub fn ir(self) -> bool {
        self == Resolution::Base4
    }

    /// Whether a scan at this resolution uses the IR lane, given the caller's `--ir` request:
    /// always at Base 4, else as requested (user decision 2026-12-09: IR at every resolution).
    pub fn with_ir(self, requested: bool) -> bool {
        self.ir() || requested
    }

    /// The `--ir` request of the CLI against this resolution: IR must be on at Base 4; at
    /// Base 8 / 16 either way.
    pub fn check_ir(self, ir: bool) -> Result<(), &'static str> {
        if self.ir() && !ir {
            Err(BASE4_REFUSED)
        } else {
            Ok(())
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

/// Film colour (tlx `FILM_COLOR`: negative 1, positive 2, B&W 4, B&W C41 8), plus our
/// [`FilmType::Ecn2`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilmType {
    Negative,
    Positive,
    Bw,
    BwC41,
    /// Motion-picture colour negative (ECN-2 process, e.g. Kodak Vision3), ours: the original
    /// software has no such film (docs/design/ecn2.md §1). It scans exactly as colour negative
    /// (same light config, duties, thresholds, IR; §2) and differs only in the plain rendering's
    /// roll balance (`colour::Path::Ecn2`) and in the roll's film list.
    Ecn2,
}

impl FilmType {
    pub const ALL: [FilmType; 5] = [
        FilmType::Negative,
        FilmType::Positive,
        FilmType::Bw,
        FilmType::BwC41,
        FilmType::Ecn2,
    ];

    /// TLB's `FILM_COLOR` value (ECN-2: colour negative's, as it scans).
    pub fn code(self) -> u8 {
        match self {
            FilmType::Negative | FilmType::Ecn2 => 1,
            FilmType::Positive => 2,
            FilmType::Bw => 4,
            FilmType::BwC41 => 8,
        }
    }

    /// Colour negative film of either process (C-41 or ECN-2): the same scan in every respect.
    pub fn colour_negative(self) -> bool {
        matches!(self, FilmType::Negative | FilmType::Ecn2)
    }

    /// The CLI spelling: `neg`, `pos`, `bw`, `bw-c41`, `ecn2`.
    pub fn arg(self) -> &'static str {
        match self {
            FilmType::Negative => "neg",
            FilmType::Positive => "pos",
            FilmType::Bw => "bw",
            FilmType::BwC41 => "bw-c41",
            FilmType::Ecn2 => "ecn2",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            FilmType::Negative => "colour negative",
            FilmType::Positive => "positive (slide)",
            FilmType::Bw => "B&W",
            FilmType::BwC41 => "B&W C41",
            FilmType::Ecn2 => "colour negative ECN-2",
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
            FilmType::Negative | FilmType::Positive | FilmType::Ecn2 => "ColNeg",
            FilmType::Bw => "BnW",
            FilmType::BwC41 => "BnW_C41",
        }
    }

    /// Film densities R, G, B of the light config (`sub_10020230`): open-gate duty caps are
    /// 10^−D, film duties open-gate × 10^D. (D_Ir, 0 / .08 / .08, belongs to the IR lane.)
    /// ECN-2 takes colour negative's: its base is within the margins measured on C-41 bases
    /// (docs/design/ecn2.md §2).
    pub fn density(self) -> [f64; 3] {
        match self {
            FilmType::Negative | FilmType::Positive | FilmType::Ecn2 => [0.144, 0.4, 0.715],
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
    /// The combinations a capture shows: Base 8 / 16 with every film, Base 4 (+ IR) with
    /// colour negative only ([`BASE4_FILM_REFUSED`]).
    pub fn supported(self) -> Result<(), &'static str> {
        self.res.supported()?;
        if self.res == Resolution::Base4 && !self.film.colour_negative() {
            return Err(BASE4_FILM_REFUSED);
        }
        Ok(())
    }

    /// [`Mode::supported`] with the IR request: IR (any resolution) only with colour negative,
    /// C-41 or ECN-2 ([`IR_FILM_REFUSED`]); Base 4 needs IR ([`BASE4_REFUSED`]).
    pub fn supported_ir(self, ir: bool) -> Result<(), &'static str> {
        self.supported()?;
        self.res.check_ir(ir)?;
        if ir && !self.film.colour_negative() {
            return Err(IR_FILM_REFUSED);
        }
        Ok(())
    }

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
        assert!(Resolution::Base4.ir() && !Resolution::Base16.ir());
        assert!(Resolution::Base4.check_ir(false).is_err() && Resolution::Base8.check_ir(true).is_ok());
        let b16 = |film| Mode { res: Resolution::Base16, film };
        assert!(b16(FilmType::Negative).supported_ir(true).is_ok());
        assert!(b16(FilmType::Bw).supported_ir(true).is_err() && b16(FilmType::Bw).supported_ir(false).is_ok());
        let b4 = |film| Mode { res: Resolution::Base4, film }.supported();
        assert!(b4(FilmType::Negative).is_ok() && b4(FilmType::Positive).is_err());
        // ECN-2 scans as colour negative in every respect.
        let (n, e) = (FilmType::Negative, FilmType::Ecn2);
        assert_eq!((e.density(), e.thresholds(), e.light_config(), e.code()), (n.density(), n.thresholds(), n.light_config(), n.code()));
        assert_eq!((e.framing(), e.open_gate_at_scan()), (n.framing(), n.open_gate_at_scan()));
        assert!(b4(e).is_ok() && b16(e).supported_ir(true).is_ok());
        let m = Mode { res: Resolution::Base16, film: e };
        assert_eq!(Mode::from_text(&m.to_text()), Ok(m));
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
