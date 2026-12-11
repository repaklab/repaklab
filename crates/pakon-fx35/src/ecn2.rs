//! ECN-2 motion-picture colour negative (Kodak Vision3 and the films respooled from it). Ours:
//! the original software knows no such film (docs/design/ecn2.md §1). Pure data and arithmetic;
//! no USB, no files.
//!
//! - Scanning: as colour negative (`session::mode::FilmType::Ecn2`, same light config).
//! - Plain rendering: colour negative's, with each channel's span fitted on its own, which
//!   balances the roll ([`crate::colour::Path::Ecn2`], [`crate::colour::Display`]'s `gain`).
//! - Kodak rendering: Kodak's colour-negative path unchanged; with no DX code on the film (the
//!   usual case for ECN-2) the roll correction runs its film step as for "other colour negative"
//!   film.
//! - The film list: the four current Vision3 stocks ([`Stock`]) with their light balance.

/// The light a stock is balanced for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Light {
    /// 5500 K.
    Daylight,
    /// 3200 K.
    Tungsten,
}

/// A current Kodak Vision3 camera negative stock (35 mm: 5203 / 5207 / 5213 / 5219).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stock {
    V50D,
    V250D,
    V200T,
    V500T,
}

impl Stock {
    pub const ALL: [Stock; 4] = [Stock::V50D, Stock::V250D, Stock::V200T, Stock::V500T];

    /// The word in `edits.toml` (`film_stock = "500t"`).
    pub fn arg(self) -> &'static str {
        match self {
            Stock::V50D => "50d",
            Stock::V250D => "250d",
            Stock::V200T => "200t",
            Stock::V500T => "500t",
        }
    }

    pub fn parse(s: &str) -> Option<Stock> {
        let s = s.trim().to_ascii_lowercase();
        Stock::ALL.into_iter().find(|k| k.arg() == s)
    }

    /// Rated speed (ISO) in the light the stock is balanced for.
    pub fn iso(self) -> u32 {
        match self {
            Stock::V50D => 50,
            Stock::V250D => 250,
            Stock::V200T => 200,
            Stock::V500T => 500,
        }
    }

    pub fn light(self) -> Light {
        match self {
            Stock::V50D | Stock::V250D => Light::Daylight,
            Stock::V200T | Stock::V500T => Light::Tungsten,
        }
    }

    /// Kodak's 35 mm product number.
    pub fn number(self) -> u32 {
        match self {
            Stock::V50D => 5203,
            Stock::V250D => 5207,
            Stock::V200T => 5213,
            Stock::V500T => 5219,
        }
    }

    /// The name shown in the film list (short enough for the picker), e.g.
    /// "Vision3 500T (tungsten, ISO 500)".
    pub fn title(self) -> String {
        let light = match self.light() {
            Light::Daylight => "daylight",
            Light::Tungsten => "tungsten",
        };
        let n = self.arg().to_ascii_uppercase();
        format!("Vision3 {n} ({light}, ISO {})", self.iso())
    }
}

/// Limits of the per-channel gains of the ECN-2 roll balance (relative to the common span): a
/// roll of one strong colour is balanced at most this far.
pub const GAIN_MAX: f32 = 1.5;

/// The gains of the ECN-2 roll balance from the common span and the channels' own spans (all
/// three measured as in [`crate::colour::Display`]): gain_c = span / span_c, limited to
/// 1/[`GAIN_MAX`]..=[`GAIN_MAX`], so each channel's densest part (the positive's highlights) maps
/// to the same display value.
pub fn balance_gains(span: f32, spans: [f32; 3]) -> [f32; 3] {
    spans.map(|s| (span / s.max(1.0)).clamp(1.0 / GAIN_MAX, GAIN_MAX))
}

/// Brightest film base (14-bit corrected, any channel) below which the strip is taken as nearly
/// opaque: about 0.65 D denser than the C-41 bases measured on this unit (G ≈ 6800, R ≈ 9500;
/// docs/design/ecn2.md §2), far more than any processed base, as ECN-2 film looks when its remjet
/// backing was not removed.
pub const REMJET_BASE_X14: u16 = 1500;

/// The film base (14-bit corrected per channel) says the film is nearly opaque.
pub fn remjet_suspect(base_x14: [u16; 3]) -> bool {
    base_x14.iter().all(|&b| b < REMJET_BASE_X14)
}

/// The note shown when [`remjet_suspect`] holds.
pub const REMJET_NOTE: &str = "This film lets almost no light through. If it is motion-picture (ECN-2) film, its black remjet backing was probably not removed in processing; the pictures cannot be recovered by scanning until it is.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stocks_and_balance() {
        assert_eq!(Stock::parse("500T"), Some(Stock::V500T));
        assert!(Stock::ALL.iter().all(|&s| Stock::parse(s.arg()) == Some(s)));
        assert_eq!(Stock::V500T.title(), "Vision3 500T (tungsten, ISO 500)");
        assert_eq!(Stock::V50D.light(), Light::Daylight);
        // Equal spans: no change; a stretched blue channel is pulled in, within the limit.
        assert_eq!(balance_gains(1000.0, [1000.0; 3]), [1.0; 3]);
        assert_eq!(balance_gains(1000.0, [1000.0, 1000.0, 1250.0]), [1.0, 1.0, 0.8]);
        assert_eq!(balance_gains(1000.0, [100.0, 1000.0, 1000.0])[0], GAIN_MAX);
        // The C-41 bases measured on this unit are far from the remjet level.
        assert!(!remjet_suspect([9493, 6792, 8391]) && remjet_suspect([400, 300, 350]));
    }
}
