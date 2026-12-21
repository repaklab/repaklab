//! The film list of the picker: a short, curated list of current colour negative films with
//! their DX product / generation codes.
//!
//! The codes come from The Big Film Database (dxdatabase), © 2018 Dxdatabase, licensed CC BY-SA
//! 4.0 (https://github.com/dxdatabase/Open-source-film-database, film_database.csv at commit
//! 9aa38907, 2026-10-10; https://creativecommons.org/licenses/by-sa/4.0/). Changes: only the
//! films below were taken, with the "DX extract" number split into product (/16) and generation
//! (%16) and the names shortened. This list is under the same licence.
//!
//! Kodak's roll correction only needs a code to be present (render `analyse_roll`): which film is
//! chosen does not change the result, so the list is for finding the film by name. Codes that
//! are not in it (a code read from the scan, or one saved by an earlier version) are named from
//! Kodak's bundled product-code table.

use std::sync::OnceLock;

use repak_lab::session::dx::ProdTable;

/// Kodak's bundled film table, loaded once (or why it could not be).
pub fn table() -> Result<&'static ProdTable, String> {
    static T: OnceLock<Result<ProdTable, String>> = OnceLock::new();
    T.get_or_init(ProdTable::bundled).as_ref().map_err(Clone::clone)
}

/// The curated films ([`list`]), made once.
pub fn curated() -> &'static [Film] {
    static L: OnceLock<Vec<Film>> = OnceLock::new();
    L.get_or_init(list)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Film {
    pub product: u8,
    pub generation: u8,
    pub title: String,
}

/// (name, ISO, product, generation). Product codes on the film edge are 7 bits, so films whose
/// database code is above 127 (CineStill's 336-15, from the cassette) are left out.
const CURATED: &[(&str, u32, u8, u8)] = &[
    ("Kodak Portra 160", 160, 95, 14),
    ("Kodak Portra 400", 400, 95, 13),
    ("Kodak Portra 800", 800, 79, 14),
    ("Kodak Ektar 100", 100, 95, 11),
    ("Kodak Gold 200", 200, 78, 2),
    ("Kodak UltraMax 400", 400, 95, 15),
    ("Kodak ColorPlus 200", 200, 79, 7),
    ("Kodak Pro Image 100", 100, 78, 9),
    ("Fujifilm 200 / C200", 200, 39, 1),
    ("Fujifilm 400", 400, 39, 4),
    ("Harman Phoenix 200", 200, 105, 1),
    ("Harman Phoenix II 200", 200, 105, 3),
    ("Lomography Color Negative 100", 100, 87, 11),
    ("Lomography Color Negative 400", 400, 97, 9),
    ("Lomography Color Negative 800", 800, 97, 10),
];

/// Black-and-white films by the same database, to name a code read from the film; not in the
/// picker, whose choice only matters for colour negative. Left out: codes the database gives to
/// films of different speeds (110-10 Kentmere, 110-11 AgfaPhoto APX).
const BLACK_AND_WHITE: &[(&str, u32, u8, u8)] = &[
    ("Ilford HP5 Plus", 400, 109, 9),
    ("Ilford FP4 Plus", 125, 109, 12),
    ("Ilford Pan F Plus", 50, 109, 13),
    ("Ilford Delta 100", 100, 109, 15),
    ("Ilford Delta 400", 400, 109, 8),
    ("Ilford Delta 3200", 3200, 108, 10),
    ("Ilford SFX 200", 200, 108, 7),
    ("Ilford Ortho Plus", 80, 109, 14),
    ("Ilford XP2 Super", 400, 110, 4),
    ("Kodak Tri-X 400", 400, 64, 5),
    ("Kodak T-Max 100", 100, 67, 1),
    ("Kodak T-Max 400", 400, 67, 2),
    ("Kodak T-Max P3200", 3200, 67, 9),
    ("Fomapan 100", 100, 87, 3),
    ("Fomapan 200", 200, 87, 6),
    ("Fomapan 400", 400, 87, 7),
    ("Rollei Retro 80S", 80, 108, 5),
    ("Bergger Pancro 400", 400, 100, 12),
];

/// The name and ISO our own lists give a code.
fn known(product: u8, generation: u8) -> Option<(&'static str, u32)> {
    CURATED.iter().chain(BLACK_AND_WHITE).find(|c| (c.2, c.3) == (product, generation)).map(|c| (c.0, c.1))
}

fn curated_title(name: &str, iso: u32) -> String {
    format!("{name} (ISO {iso})")
}

/// The curated films, in list order.
pub fn list() -> Vec<Film> {
    CURATED
        .iter()
        .map(|&(name, iso, product, generation)| Film { product, generation, title: curated_title(name, iso) })
        .collect()
}

/// Indices of the films whose title contains every word of `query` (case-insensitive).
pub fn filter(films: &[Film], query: &str) -> Vec<usize> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    (0..films.len())
        .filter(|&i| {
            let t = films[i].title.to_lowercase();
            words.iter().all(|w| t.contains(w))
        })
        .collect()
}

/// The film's name without the ISO and its ISO, for exported files' metadata: the curated list's
/// name ("Kodak Portra 400"), else Kodak's table's label in title case ("Kodak Gold"); `None`
/// when neither knows the code.
pub fn name_iso(t: &ProdTable, product: u8, generation: u8) -> Option<(String, u32)> {
    if let Some((name, iso)) = known(product, generation) {
        return Some((name.to_string(), iso));
    }
    let iso = t.iso(product, generation)?;
    let words: Vec<String> = t
        .label(product)
        .split_whitespace()
        .map(|w| {
            let mut c = w.chars();
            c.next().map_or(String::new(), |f| f.to_uppercase().collect::<String>() + &c.as_str().to_lowercase())
        })
        .collect();
    let name = if words.is_empty() { format!("Film {product}-{generation}") } else { words.join(" ") };
    Some((name, iso))
}

/// The name of a code: the curated list's, else Kodak's table's; `None` when neither has it.
pub fn describe(t: &ProdTable, product: u8, generation: u8) -> Option<String> {
    if let Some((name, iso)) = known(product, generation) {
        return Some(curated_title(name, iso));
    }
    let iso = t.iso(product, generation)?;
    let l = t.label(product).split_whitespace().collect::<Vec<_>>().join(" ");
    let l = if l.is_empty() { format!("Product {product}") } else { l };
    Some(format!("ISO {iso} - {l} ({product}-{generation})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_filter_and_names() {
        let t = ProdTable::bundled().unwrap();
        let l = list();
        // Codes fit the film edge's fields, and no code appears twice.
        assert!(l.iter().all(|f| f.product <= 127 && f.generation <= 15));
        for (i, f) in l.iter().enumerate() {
            assert!(l[..i].iter().all(|g| (g.product, g.generation) != (f.product, f.generation)));
        }
        let portra = filter(&l, "portra 160");
        assert_eq!(portra.len(), 1);
        assert_eq!((l[portra[0]].product, l[portra[0]].generation), (95, 14));
        assert_eq!(filter(&l, "").len(), l.len());
        assert!(filter(&l, "no such film").is_empty());
        // A curated code by its name; an older saved code by Kodak's table; an unknown one not at all.
        assert_eq!(describe(&t, 95, 14).unwrap(), "Kodak Portra 160 (ISO 160)");
        assert!(describe(&t, 96, 1).unwrap().contains("KODAK GOLD 400 GEN 9"));
        assert!(describe(&t, 0, 0).is_none());
        // Black and white: named, but not offered by the picker.
        assert_eq!(describe(&t, 109, 9).unwrap(), "Ilford HP5 Plus (ISO 400)");
        assert_eq!(name_iso(&t, 109, 9).unwrap(), ("Ilford HP5 Plus".to_string(), 400));
        assert!(filter(&l, "ilford").is_empty());
    }
}
