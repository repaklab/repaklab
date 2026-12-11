//! `dx-decode`: our own DX decoder (`pakon_fx35::dxsoft`) on a packed roll's dx-raw.csv or
//! any trace CSV, offline (no USB), compared with the chip's reading in scan.toml [dx] when present.

use std::path::Path;

use anyhow::{Context, Result, bail};
use pakon_fx35::dxsoft::{self, Decoding};
use pakon_fx35::session::dx::{self, ProdTable};
use pakon_fx35::session::dxraw;

/// `levels`: c0,d1,c2,d3 overriding the scan's (for the chip's reader); `list`: print every
/// code of our decode.
pub fn run(path: &Path, levels: Option<&str>, list: bool) -> Result<()> {
    // A packed roll (.fx35) or a strip inside one, a DX trace folder (work/captures/dx-raw), or
    // a CSV file.
    let scan_dir = path.is_dir() || pakon_fx35::pack::split(path).is_some_and(|(_, inner)| !inner.ends_with(".csv"));
    let (csv, dir) = if scan_dir {
        (path.join(dxraw::FILE), Some(path))
    } else {
        (path.to_path_buf(), path.parent())
    };
    let text = pakon_fx35::pack::read_to_string(&csv).with_context(|| format!("reading {}", csv.display()))?;
    let rows = dxsoft::parse_csv(&text).map_err(|e| anyhow::anyhow!("{}: {e}", csv.display()))?;
    if rows.is_empty() {
        bail!("{}: no samples", csv.display());
    }
    let levels = match levels {
        Some(s) => {
            let v: Vec<u8> = s.split(',').map(|x| x.trim().parse()).collect::<Result<_, _>>().context("--levels")?;
            let a: [u8; 4] = v.try_into().map_err(|_| anyhow::anyhow!("--levels needs four values c0,d1,c2,d3"))?;
            Some(a)
        }
        None => dir
            .and_then(|d| pakon_fx35::meta::ScanMeta::read_dir(d).ok())
            .and_then(|m| m.dx_levels()),
    };
    let both = dxsoft::Both::run(&rows, levels);
    let table = ProdTable::bundled().ok();
    let name = |d: &Decoding| {
        d.vote.map(|v| {
            let iso = table.as_ref().and_then(|t| t.iso(v.product, v.generation));
            let label = table.as_ref().map_or("", |t| t.label(v.product));
            // Kodak's table labels a product line (row), not the generation's film.
            format!(
                "DX {}-{}{}{}",
                v.product,
                v.generation,
                iso.map(|i| format!(", ISO {i}")).unwrap_or_default(),
                if label.is_empty() { String::new() } else { format!(" (Kodak's table, product line: {label})") }
            )
        })
    };
    let ms = (rows[rows.len() - 1].ms - rows[0].ms) / 1000.0;
    println!("{}: {} samples over {ms:.1} s", csv.display(), rows.len());
    let lists = [("our decode", Some(&both.ours)), ("chip's reader", both.faithful.as_ref())];
    for (what, d) in lists.into_iter().filter(|_| list) {
        let Some(d) = d else { continue };
        println!("{what}, codes (line at the long bar, time, side, direction, product-gen, frame field, valid):");
        for f in &d.found {
            let c = f.code;
            println!(
                "  line {:>7} {:>9.1} ms  {}  {}  {}-{}  field {:>4}  {}",
                c.pos.map_or("-".into(), |p| p.to_string()),
                f.ms,
                if c.side == 1 { "top   " } else { "bottom" },
                if c.backward { "backward" } else { "forward " },
                c.product,
                c.generation,
                c.field.map_or("-".into(), |x| x.to_string()),
                if c.valid { "valid" } else { "INVALID" }
            );
        }
    }
    println!("ours:            {}", both.ours.summary());
    if let Some(n) = name(&both.ours) {
        println!("                 film {n}");
    }
    match &both.faithful {
        Some(f) => println!("chip's reader:   {}", f.summary()),
        None => println!("chip's reader:   not run (the scan's levels are unknown; give --levels c0,d1,c2,d3)"),
    }
    match dir.map(dx::read_dir).transpose().map_err(|e| anyhow::anyhow!(e))?.flatten() {
        Some(r) => {
            let valid = r.codes.iter().filter(|c| c.valid).count();
            match r.vote {
                Some(v) => println!(
                    "chip (scan DX):  {} codes ({valid} valid), film code product {} generation {} ({} agreeing)",
                    r.codes.len(),
                    v.product,
                    v.generation,
                    v.votes
                ),
                None => println!("chip (scan DX):  {} codes, none valid", r.codes.len()),
            }
            let ours = both.ours.vote.map(|v| (v.product, v.generation));
            let chip = r.vote.map(|v| (v.product, v.generation));
            println!(
                "compare:         {}",
                match (ours, chip) {
                    (Some(a), Some(b)) if a == b => "same film code".to_string(),
                    (Some(a), Some(b)) => format!("DIFFERENT film codes: ours {}-{}, chip {}-{}", a.0, a.1, b.0, b.1),
                    (Some(_), None) => "only our decoder read a film code".into(),
                    (None, Some(_)) => "only the chip read a film code".into(),
                    (None, None) => "neither read a film code".into(),
                }
            );
        }
        None => println!("chip (scan DX):  none in this scan"),
    }
    Ok(())
}
