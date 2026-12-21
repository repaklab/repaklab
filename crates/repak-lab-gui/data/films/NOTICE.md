# Film list

`films.tsv` and `shared.tsv` name the films behind the DX codes printed on 35 mm film. They are
derived from **The Big Film Database** and are embedded in the Repak Lab app.

- Source: https://github.com/dxdatabase/Open-source-film-database, `film_database.csv` at commit
  9aa38907 (2026-10-10), © 2018 Dxdatabase.
- Licence: Creative Commons Attribution-ShareAlike 4.0 International (CC BY-SA 4.0),
  https://creativecommons.org/licenses/by-sa/4.0/. The derived `films.tsv`, `shared.tsv` and
  `overrides.tsv` are under the same licence, not under Repak Lab's MIT/Apache licence. The
  database comes without warranty, and its authors do not endorse this project.

## What was changed

- Only rows whose code can stand on a film edge were taken ("DX extract" 16-2047, split into
  product = /16 and generation = %16), without the ones the database calls uncertain.
- Of each row only the film's name, its code and whether it is still sold are kept. Names were
  shortened, brand names made uniform, and brand, model, speed and type (colour negative, black
  and white, slide, unknown) worked out from the name and the notes. The database has no type.
- Rows for the same film in another box became one film.
- A few rows were corrected or left out by hand (`overrides.tsv`).
- Some well-known films without a usable code were added by name, picked by hand (the `nocode` lines of
  `overrides.tsv`, with brand, type and speed); in `films.tsv` they have no code.
- `shared.tsv` gives one name for each code that several films share.

`make_films.py <film_database.csv>` makes both files; the database itself is not included here.
