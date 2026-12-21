//! The films the app knows by their DX product / generation code: names for a code read from the
//! film, and the list the "Choose film" dialog shows and searches (`roll_view/film.rs`).
//!
//! The table (`data/films/films.tsv`, one film per line, and `shared.tsv`, the names of codes
//! several films share) is made by `data/films/make_films.py` from The Big Film Database
//! (dxdatabase), © 2018 Dxdatabase, CC BY-SA 4.0, and is under the same licence: see
//! `data/films/NOTICE.md`.
//!
//! Kodak's roll correction only needs a code to be present (render `analyse_roll`): which film is
//! chosen does not change the result, so the list is for finding the film by name. Codes the
//! table does not have are named from Kodak's bundled product-code table. Some films have no code
//! (CineStill 800T); they can only be chosen.

use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

use repak_lab::session::dx::ProdTable;

/// Kodak's bundled film table, loaded once (or why it could not be).
pub fn table() -> Result<&'static ProdTable, String> {
    static T: OnceLock<Result<ProdTable, String>> = OnceLock::new();
    T.get_or_init(ProdTable::bundled).as_ref().map_err(Clone::clone)
}

/// What kind of film it is. Black and white includes the films for the colour process (Ilford
/// XP2, Kodak BW400CN) and black-and-white slide film.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FilmType {
    ColourNegative,
    BlackAndWhite,
    Slide,
    /// The database does not tell.
    Unknown,
}

impl FilmType {
    pub fn label(self) -> &'static str {
        match self {
            FilmType::ColourNegative => "Colour negative",
            FilmType::BlackAndWhite => "Black and white",
            FilmType::Slide => "Slide",
            FilmType::Unknown => "Other",
        }
    }
}

/// One film on one code. A film made over several generations is there once per code, and several
/// films may share a code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    /// DX product and generation; `None` for the films without a code (at the end of the table).
    pub code: Option<(u8, u8)>,
    pub brand: &'static str,
    pub kind: FilmType,
    /// Without the brand: "Portra 400".
    pub name: &'static str,
    pub iso: Option<u32>,
    /// Still sold.
    pub current: bool,
}

impl Model {
    pub fn full_name(&self) -> String {
        full_name(self.brand, self.name)
    }
}

/// A film's name with the brand: "Kodak Portra 400"; a name that carries it stands alone
/// ("Fomapan 100").
pub fn full_name(brand: &str, name: &str) -> String {
    let stem = if brand == "Fujifilm" { "fuji" } else { &brand.to_lowercase() };
    if name.to_lowercase().starts_with(stem) { name.to_string() } else { format!("{brand} {name}") }
}

struct Table {
    models: Vec<Model>,
    /// The name and ISO of each code; no ISO when it is unknown or its films' speeds differ.
    names: HashMap<(u8, u8), (String, Option<u32>)>,
}

const FILMS: &str = include_str!("../data/films/films.tsv");
const SHARED: &str = include_str!("../data/films/shared.tsv");

fn parse(films: &'static str, shared: &'static str) -> Option<Table> {
    fn rows<const N: usize>(text: &'static str) -> impl Iterator<Item = Option<[&'static str; N]>> {
        text.lines().filter(|l| !l.starts_with('#')).map(|l| l.split('\t').collect::<Vec<_>>().try_into().ok())
    }
    let iso = |s: &str| if s.is_empty() { Some(None) } else { s.parse().ok().map(Some) };
    let mut models = Vec::new();
    for r in rows::<7>(films) {
        let [p, g, brand, kind, name, speed, current] = r?;
        let kind = match kind {
            "n" => FilmType::ColourNegative,
            "b" => FilmType::BlackAndWhite,
            "s" => FilmType::Slide,
            "?" => FilmType::Unknown,
            _ => return None,
        };
        let code = if p.is_empty() && g.is_empty() { None } else { Some((p.parse().ok()?, g.parse().ok()?)) };
        models.push(Model { code, brand, kind, name, iso: iso(speed)?, current: current == "1" });
    }
    let mut names: HashMap<_, _> = models.iter().filter_map(|m| Some((m.code?, (m.full_name(), m.iso)))).collect();
    for r in rows::<4>(shared) {
        let [p, g, name, speed] = r?;
        names.insert((p.parse().ok()?, g.parse().ok()?), (name.to_string(), iso(speed)?));
    }
    Some(Table { models, names })
}

fn films() -> &'static Table {
    static T: OnceLock<Table> = OnceLock::new();
    T.get_or_init(|| parse(FILMS, SHARED).expect("the embedded film table (checked by a test)"))
}

/// Every film of the table, by code.
pub fn models() -> &'static [Model] {
    &films().models
}

/// The table's name for a code and its ISO. Films that share a code get a common name ("Kentmere
/// 100 or 400"), without an ISO when their speeds differ. `None`: not in the table.
pub fn named(product: u8, generation: u8) -> Option<(&'static str, Option<u32>)> {
    films().names.get(&(product, generation)).map(|(n, i)| (n.as_str(), *i))
}

/// What the film dialog lists: the films that have every word of `text`, of one type.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Search {
    /// Words of the brand, the model, the ISO, or a code as printed on the film ("109-9").
    pub text: String,
    pub kind: Option<FilmType>,
}

impl Search {
    /// The matching films, by code; [`group`] sorts them for the list.
    pub fn run(&self) -> Vec<&'static Model> {
        let words: Vec<String> = self.text.split_whitespace().map(str::to_lowercase).collect();
        models()
            .iter()
            .filter(|m| self.kind.is_none_or(|k| k == m.kind) &&has_words(m, &words))
            .collect()
    }
}

/// The two numbers of a code as people write it ("109-9").
fn code(word: &str) -> Option<(u8, u8)> {
    let (p, g) = word.split_once('-')?;
    Some((p.parse().ok()?, g.parse().ok()?))
}

fn has_words(m: &Model, words: &[String]) -> bool {
    // Fuji's films are also looked for by the names on their boxes.
    let also = match (m.brand, m.kind) {
        ("Fujifilm", FilmType::ColourNegative) => "fujicolor",
        ("Fujifilm", FilmType::Slide) => "fujichrome",
        _ => "",
    };
    let iso = m.iso.map(|i| format!("iso{i}")).unwrap_or_default();
    let text = format!("{} {} {also} {iso}", m.brand, m.name).to_lowercase();
    // "tmax", "trix" and "hp5plus" find T-Max, Tri-X and HP5 Plus.
    let plain = |s: &str| s.replace(['-', ' '], "");
    let joined = plain(&m.full_name().to_lowercase());
    words.iter().all(|w| match code(w) {
        Some(c) => Some(c) == m.code,
        None => text.contains(w.as_str()) || (w.contains(char::is_alphabetic) && joined.contains(&plain(w))),
    })
}

/// A brand's films, by type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrandGroup {
    pub brand: &'static str,
    /// In [`FilmType`]'s order, only the types the brand has.
    pub types: Vec<(FilmType, Vec<Entry>)>,
}

/// A film in the dialog's list: one line for all its codes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: &'static str,
    pub iso: Option<u32>,
    /// The first is the one to take when the user picks the film (still sold, then one that
    /// [`named`] gives this film's name); empty for a film without a DX code.
    pub codes: Vec<(u8, u8)>,
}

/// The well-known makers, listed before the other brands.
const MAKERS: [&str; 12] =
    ["Kodak", "Fujifilm", "Ilford", "Agfa", "AgfaPhoto", "Konica", "Foma", "Kentmere", "Harman", "Lomography", "Rollei", "Ferrania"];

/// One of the well-known makers.
pub fn is_maker(brand: &str) -> bool {
    MAKERS.contains(&brand)
}

/// Films as brand -> type -> model: the well-known makers first, then the other brands by the
/// alphabet; the models so that a film line stays together ([`line_key`]).
pub fn group(found: &[&'static Model]) -> Vec<BrandGroup> {
    type Codes = Vec<(bool, bool, (u8, u8))>;
    type Films = HashMap<(&'static str, Option<u32>), Codes>;
    let mut brands: BTreeMap<(usize, String, &'static str), BTreeMap<FilmType, Films>> = BTreeMap::new();
    for m in found {
        let rank = MAKERS.iter().position(|b| *b == m.brand).unwrap_or(MAKERS.len());
        let types = brands.entry((rank, m.brand.to_lowercase(), m.brand)).or_default();
        let codes = types.entry(m.kind).or_default().entry((m.name, m.iso)).or_default();
        if let Some(c) = m.code {
            let own_name = named(c.0, c.1).is_some_and(|(n, _)| n == m.full_name());
            codes.push((!m.current, !own_name, c));
        }
    }
    let entry = |((name, iso), mut codes): ((&'static str, Option<u32>), Codes)| {
        codes.sort_unstable();
        Entry { name, iso, codes: codes.into_iter().map(|c| c.2).collect() }
    };
    brands
        .into_iter()
        .map(|((_, _, brand), types)| {
            let types = types.into_iter().map(|(kind, films)| {
                let mut films: Vec<Entry> = films.into_iter().map(entry).collect();
                films.sort_by_cached_key(|e| (line_key(e.name), e.iso));
                (kind, films)
            });
            BrandGroup { brand, types: types.collect() }
        })
        .collect()
}

/// Sort key of a model: text without case, numbers by value and before letters, so that a line's
/// speeds come in order ahead of its variants (Gold 100, Gold 200, Gold 1600, Gold II 100). Names
/// that are only a number ("200") come after the named lines.
fn line_key(s: &str) -> (bool, Vec<(bool, u32)>) {
    let mut key = Vec::new();
    let mut number = None;
    for c in s.to_lowercase().chars() {
        if let Some(d) = c.to_digit(10) {
            number = Some(number.unwrap_or(0u32).saturating_mul(10).saturating_add(d));
            continue;
        }
        key.extend(number.take().map(|n| (false, n)));
        key.push((true, c as u32));
    }
    key.extend(number.map(|n| (false, n)));
    (s.starts_with(|c: char| c.is_ascii_digit()), key)
}

/// "Kodak Portra 400 (ISO 400)".
pub fn title(name: &str, iso: Option<u32>) -> String {
    iso.map_or_else(|| name.to_string(), |i| format!("{name} (ISO {i})"))
}

/// "Kodak Portra 400 · ISO 400" (roll head, recent rolls).
pub fn dotted(name: &str, iso: Option<u32>) -> String {
    iso.map_or_else(|| name.to_string(), |i| format!("{name} \u{b7} ISO {i}"))
}

/// The film's name without the ISO and its ISO, wherever the film is named: the film table's
/// ("Kodak Portra 400"; the common name of films that share the code, without an ISO when their
/// speeds differ), else Kodak's table's label in title case ("Kodak Gold"); `None` when neither
/// has the code.
pub fn name_iso(t: &ProdTable, product: u8, generation: u8) -> Option<(String, Option<u32>)> {
    if let Some((name, iso)) = named(product, generation) {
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
    Some((name, Some(iso)))
}

/// The name of a code: the film table's, else Kodak's table's; `None` when neither has it.
pub fn describe(t: &ProdTable, product: u8, generation: u8) -> Option<String> {
    if let Some((name, iso)) = named(product, generation) {
        return Some(title(name, iso));
    }
    let iso = t.iso(product, generation)?;
    let l = t.label(product).split_whitespace().collect::<Vec<_>>().join(" ");
    let l = if l.is_empty() { format!("Product {product}") } else { l };
    Some(format!("ISO {iso} - {l} ({product}-{generation})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names the app gave before the whole table came in: they stay.
    const KEPT: &[(&str, u32, u8, u8)] = &[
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

    fn find(text: &str) -> Vec<&'static Model> {
        Search { text: text.into(), ..Default::default() }.run()
    }

    #[test]
    fn table_and_kept_names() {
        let t = parse(FILMS, SHARED).expect("the film table parses");
        assert!(t.models.len() > 1000);
        assert!(t.models.iter().all(|m| m.code.is_none_or(|(p, g)| (1..=127).contains(&p) && g <= 15) && !m.name.is_empty()));
        // The films without a code are there, with a certain type, and not also with a code.
        let bare: Vec<&Model> = t.models.iter().filter(|m| m.code.is_none()).collect();
        for name in ["CineStill 800T", "CineStill 50D", "Fujifilm Neopan Acros II 100"] {
            assert!(bare.iter().any(|m| m.full_name() == name), "{name}");
        }
        assert!(bare.iter().all(|m| m.kind != FilmType::Unknown));
        assert!(bare.iter().all(|m| t.models.iter().filter(|x| (x.brand, x.name) == (m.brand, m.name)).count() == 1));
        for &(name, iso, p, g) in KEPT {
            assert_eq!(named(p, g), Some((name, Some(iso))));
        }
    }

    #[test]
    fn names_of_codes() {
        let t = ProdTable::bundled().unwrap();
        assert_eq!(describe(&t, 109, 9).unwrap(), "Ilford HP5 Plus (ISO 400)");
        assert_eq!(name_iso(&t, 109, 9).unwrap(), ("Ilford HP5 Plus".to_string(), Some(400)));
        // Films of different speeds on one code: a common name and no ISO.
        assert_eq!(describe(&t, 110, 10).unwrap(), "Kentmere 100 or 400");
        assert_eq!(name_iso(&t, 110, 10).unwrap(), ("Kentmere 100 or 400".to_string(), None));
        // Only in Kodak's table; in neither.
        assert!(named(33, 0).is_none());
        assert!(describe(&t, 33, 0).unwrap().starts_with("ISO 800 - FUJI"));
        assert!(describe(&t, 0, 0).is_none());
    }

    #[test]
    fn search_and_group() {
        let hp5 = find("109-9");
        assert_eq!(hp5.iter().map(|m| m.full_name()).collect::<Vec<_>>(), ["Ilford HP5 Plus"]);
        assert!(find("ilford 400 hp5").contains(&hp5[0]));
        assert!(!find("tmax 3200").is_empty());
        assert!(find("no such film").is_empty());
        // Only black-and-white films, grouped.
        let bw = Search { text: "ilford".into(), kind: Some(FilmType::BlackAndWhite) };
        let g = group(&bw.run());
        assert_eq!(g.len(), 1);
        assert_eq!((g[0].brand, g[0].types.len(), g[0].types[0].0), ("Ilford", 1, FilmType::BlackAndWhite));
        let names: Vec<&str> = g[0].types[0].1.iter().map(|e| e.name).collect();
        let at = names.iter().position(|n| *n == "Delta 100").unwrap();
        assert_eq!(names[at..at + 3], ["Delta 100", "Delta 400", "Delta 3200"]);
        // One line for a film with several codes, the one still sold first.
        let kodak = group(&find("kodak gold"));
        let gold = kodak[0].types[0].1.iter().find(|e| e.name == "Gold 200").unwrap();
        assert!(gold.codes.len() > 1);
        assert_eq!(gold.codes[0], (78, 2));
        let golds: Vec<&str> = kodak[0].types[0].1.iter().map(|e| e.name).filter(|n| n.starts_with("Gold")).collect();
        assert_eq!(golds[..6], ["Gold 100", "Gold 200", "Gold 400", "Gold 800", "Gold 1600", "Gold II 100"]);
        // Every brand, the well-known makers first, the others by the alphabet.
        let all: Vec<&str> = group(&find("")).iter().map(|g| g.brand).collect();
        assert!(all.len() > 150);
        assert_eq!(all[..3], ["Kodak", "Fujifilm", "Ilford"]);
        let rest = &all[all.iter().position(|b| !is_maker(b)).unwrap()..];
        assert!(rest.iter().all(|b| !is_maker(b)) && rest.is_sorted_by_key(|b| b.to_lowercase()));
    }
}
