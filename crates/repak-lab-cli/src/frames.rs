//! `frames`: find the frames of a scanned strip and export each one (offline: reads only the
//! packed roll). Framing rules: `repak_lab::frames` (after the original's post-scan framing).
//! The scan's resolution and film colour come from its scan.toml [mode]. The work (opening the
//! strip, framing, display fit, frame images, TIFF/PNG writers) is `repak_lab::roll`; this file
//! orders it and prints.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use repak_lab::adjust::Adjust;
use repak_lab::colour::Path as ColourPath;
use repak_lab::frames as fr;
use repak_lab::render;
use repak_lab::roll::analysis::NO_TABLES;
use repak_lab::roll::{Edits, OpenOpts, Roll, export};
use repak_lab::session::scan as sc;

/// Options of [`frames`] (the `frames` command's flags; their doc comments are its help).
#[derive(clap::Args, Default)]
pub struct Opts {
    /// A led-cal output directory whose tables to use when the scan kept none (without
    /// either, gains are derived from the strip's own film base).
    #[arg(long)]
    pub tables: Option<PathBuf>,
    /// An eeprom-backup directory to take the unit's NegMatrix from (for scans that did
    /// not save negmatrix.txt; overrides it if both exist).
    #[arg(long)]
    pub eeprom: Option<PathBuf>,
    /// Output directory (default <stem>_frames beside the roll).
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Write TLB's 12-bit colour output (x 16) to the TIFFs instead of the display values.
    #[arg(long)]
    pub kodak12: bool,
    /// Also render each colour-negative frame the way Kodak's software does (our
    /// implementation of its decoded rules, docs/design/session.md §12) to
    /// frame_NN_kodak.png (8-bit sRGB), with the roll's balance numbers in kodak.txt.
    /// Kodak's data files are bundled with the program.
    #[arg(long)]
    pub kodak: bool,
    /// As --kodak, but read Kodak's data files from this install (e.g.
    /// original/iso/fx35install) instead of the bundle (verification override).
    #[arg(long)]
    pub kodak_install: Option<PathBuf>,
    /// With --kodak: also run our decoded auto-tone stage (CNA, DRA, CITRAS/AST).
    /// Off by default: compared with Kodak's real output it diverges (washed-out look).
    #[arg(long)]
    pub kodak_tone: bool,
    /// With --kodak: balance only frames FIRST-LAST (1-based, inclusive) as one roll
    /// and render only those, as the original software does with the frames of one scan.
    #[arg(long, value_parser = crate::parse_range)]
    pub kodak_roll: Option<(usize, usize)>,
    /// With --kodak: build the SCPLut from the roll's FOS line as decoded. Off by
    /// default: Kodak's own output of the same film shows an identity SCPLut (the built
    /// table gives a yellow cast).
    #[arg(long)]
    pub kodak_scplut: bool,
    /// With --kodak: the film's DX code PRODUCT-GEN as the original software would
    /// have read it. Default: none (our scans read no DX); Kodak then has no FOS (no
    /// illuminant line, identity SCPLut), which is what its output of DX-less films shows.
    #[arg(long, value_parser = crate::parse_dx)]
    pub kodak_dx: Option<(i16, i16)>,
    /// IR scans: also write each frame cleaned of dust and scratches found in the
    /// IR plane (frame_NN_clean.tif/png) and the defect mask (frame_NN_mask.png); ours,
    /// docs/design/ir-clean.md. The uncleaned frames are written as always.
    #[arg(long)]
    pub ir_clean: bool,
    /// Picture format: auto (full frame, half frame or XPan panorama from the strip; full
    /// frames and panoramas may mix), or full (exactly the original's framing), half,
    /// xpan for the whole strip (ours, docs/design/frame-geometry.md).
    #[arg(long, default_value = "auto", value_parser = crate::parse_format)]
    pub format: fr::Choice,
    /// Leave out the even-light step across the line (colour negative: gains from the
    /// scan's own film base that undo the falloff towards the line ends; ours,
    /// docs/design/frame-geometry.md §3). strip.raw is never changed either way.
    #[arg(long)]
    pub no_flatten: bool,
    /// Noise reduction, Kodak's PNR (ours, from docs/re/ansel.md): off (default), auto
    /// (Kodak's rule: by film ISO and exposure; on B&W always), or a strength, 1.0 =
    /// Kodak's thresholds. Colour negative: the first step of the --kodak rendering (needs
    /// --kodak). B&W: also writes frame_NN_nr.tif/png (filtered, ours) and frame_NN_nr0.png
    /// (the same picture unfiltered, for comparison).
    #[arg(long, default_value = "off", value_parser = parse_noise)]
    pub noise: render::pnr::Mode,
    /// Film speed for --noise when the film's DX code gives none.
    #[arg(long)]
    pub iso: Option<u32>,
    /// B&W effect on the 8-bit pictures (Kodak's, docs/re/ansel.md §17): none (default), warm,
    /// neutral (Kodak's value 2, which it calls "cold"; exactly grey) or sepia. With --kodak it
    /// is Kodak's own step between rpd.pf and srgb.pf (any film but slides); on B&W film
    /// without --kodak it tones the PNG previews (the 16-bit TIFFs stay as they are).
    #[arg(long, default_value = "none", value_parser = parse_effect)]
    pub bw_effect: render::bw::Effect,
    /// Positive film with --kodak: also apply Kodak's scene balance (DSBA + SRA, per frame from
    /// the picture alone). Off by default: it darkens light slides and was never compared with
    /// Kodak's output (docs/re/ansel.md §16).
    #[arg(long)]
    pub slide_balance: bool,
}

fn parse_effect(s: &str) -> Result<render::bw::Effect, String> {
    render::bw::Effect::parse(s).ok_or_else(|| "none, warm, neutral or sepia".to_string())
}

fn parse_noise(s: &str) -> Result<render::pnr::Mode, String> {
    use render::pnr::Mode;
    match s {
        "off" => Ok(Mode::Off),
        "auto" => Ok(Mode::Auto),
        n => match n.parse::<f32>() {
            Ok(v) if v > 0.0 && v <= 8.0 => Ok(Mode::On(v)),
            _ => Err("off, auto or a strength above 0 and up to 8".into()),
        },
    }
}

/// B&W `--noise` for one frame (ours, beyond Kodak): the mean of the three 12-bit channels (what
/// the grey step averages) filtered once with the film's PNR parameters on the green noise
/// table, mapped like the display values: `<name>_nr.tif/png` filtered, `<name>_nr0.png` not.
fn bw_noise_frame(stem: &Path, img: &render::Image12, disp: &repak_lab::colour::Display, lut8: &[u8], strength: f32, iso: u32, px: usize) -> Result<()> {
    let mut grey: Vec<u16> = img.data.chunks_exact(3).map(|p| ((p[0] as u32 + p[1] as u32 + p[2] as u32 + 1) / 3) as u16).collect();
    let (out, name) = (stem.parent().unwrap_or(Path::new("")), stem.file_name().unwrap_or_default().to_string_lossy().into_owned());
    let base = disp.base.iter().map(|&b| b as f32).sum::<f32>() / 3.0;
    let map = |g: &[u16]| -> Vec<u16> { g.iter().map(|&v| (((v as f32 - base) / disp.span).clamp(0.0, 1.0) * 65535.0).round() as u16).collect() };
    let png = |g: &[u16], path: PathBuf| -> Result<()> {
        let g8: Vec<u8> = g.iter().map(|&v| lut8[((v as f32 / 65535.0 * 4095.0).round() as usize).min(4095)]).collect();
        export::png8_grey(std::fs::File::create(&path)?, img.w, img.h, &g8, None).with_context(|| format!("writing {}", path.display()))
    };
    png(&map(&grey), out.join(format!("{name}_nr0.png")))?;
    render::pnr::Pnr::shared().map_err(anyhow::Error::msg)?.filter_plane(&mut grey, img.w, img.h, iso, strength);
    let g16 = map(&grey);
    let tif = out.join(format!("{name}_nr.tif"));
    export::tiff16_grey(&tif, img.w, img.h, &g16, px, &Default::default()).with_context(|| format!("writing {}", tif.display()))?;
    png(&g16, out.join(format!("{name}_nr.png")))?;
    println!("{name}: noise reduction (B&W, ours): ISO {iso}, strength {strength}");
    Ok(())
}

/// Positive film with `--kodak`: every frame through Kodak's slide path (`render::slide`), to
/// `<name>_kodak.png`, and `kodak.txt` with what was done. Each frame stands alone: the scene
/// balance (`--slide-balance`) has no roll statistic.
fn slide_frames(roll: &Roll, boxes: &[repak_lab::roll::FrameBox], stems: &[String], out: &Path, o: &Opts) -> Result<()> {
    use render::slide::Slide;
    let slide = match &o.kodak_install {
        Some(p) => Slide::from_source(&render::data::Source::dir(p).map_err(anyhow::Error::msg)?),
        None => Slide::bundled(),
    }
    .map_err(anyhow::Error::msg)?;
    let mut kt = format!(
        "Kodak slide rendering (ours, from the decoded positive path; docs/re/ansel.md §16): corrected 14-bit -> density table -> PosMatrix x 0.25 -> ColRevLut1.pf device link (our trilinear) -> brightness table{} -> romm.pf -> srgb.pf, 8-bit sRGB\n\
         NOT compared with a real slide or with any Kodak output of one.\n",
        if o.slide_balance { " -> scene balance (DSBA + SRA, per frame)" } else { " (scene balance OFF; --slide-balance)" }
    );
    for (k, b) in boxes.iter().enumerate() {
        let name = &stems[k];
        let mut img = roll.frame12_by(b, 1, None, |x| slide.romm12(x))?;
        let bal = if o.slide_balance { Some(slide.analyse(&img).map_err(|e| anyhow::anyhow!("{name}: {e}"))?) } else { None };
        match &bal {
            Some(b) => kt.push_str(&format!("{name} balance: neutral {} (grey 1550), GM {}, ILL {}\n", b.neutral, b.gm, b.ill)),
            None => kt.push_str(&format!("{name} no balance\n")),
        }
        let rgb = slide.render(&mut img, bal.as_ref(), &Adjust::NONE, 1);
        let png = std::fs::File::create(out.join(format!("{name}_kodak.png")))?;
        export::png8(png, img.w, img.h, &rgb, None).context("writing the slide rendering")?;
        println!("{name}_kodak.png: slide path{}", if bal.is_some() { " with scene balance" } else { "" });
    }
    print!("{kt}");
    std::fs::write(out.join("kodak.txt"), &kt).context("writing kodak.txt")?;
    Ok(())
}

/// One line of kodak.txt per frame.
fn kodak_line(name: &str, b: &render::FrameBalance) -> String {
    let p = |r: Option<render::sba::PassResult>| match r {
        Some(r) => format!("{:?}", r.shift),
        None => "failed".into(),
    };
    let f = &b.flesh;
    format!(
        "{name} {} {} {:?} | {:4} {:5} {:.4} {:7.1} {:6.1} {:5} | {:?} | exposure {}\n",
        p(b.pass_a),
        p(b.pass_b),
        b.t,
        f.thr,
        f.count,
        f.frac,
        f.nf,
        f.d,
        f.delta,
        b.fin,
        b.pass_a.map_or("-".into(), |a| format!(
            "{:.1} (balance N {}, pass B {:?})",
            a.exposure,
            a.sba[0],
            b.pass_b.map(|p| p.sba[0])
        ))
    )
}

/// Runs the framing on `dir` (a packed roll or a strip inside one: strip.raw [+ tables], the mode
/// from scan.toml) and writes `<stem>_frames/` beside the roll (or `o.out`): frame_NN.tif (16-bit RGB, full resolution), frame_NN.png (8-bit
/// preview, 1/4 size, gamma 1/[`sc::GAMMA`]) and frames.toml. Framing constants and polarity
/// from the scan's resolution and film colour. Colour per film (`repak_lab::colour::Path`):
/// colour negative TLB's path to 12 bits, then our display step (film base removed per channel,
/// one common span); B&W the same, then grey; positive linear transmission (TLB's positive path
/// is not decoded). With `o.kodak12` the TIFFs hold TLB's 12-bit output × 16 (not for
/// positive film).
pub fn frames(dir: &Path, o: &Opts) -> Result<()> {
    let want_kodak = o.kodak || o.kodak_install.is_some();
    if !want_kodak && (o.kodak_tone || o.kodak_roll.is_some() || o.kodak_scplut || o.kodak_dx.is_some()) {
        bail!("--kodak-tone, --kodak-roll, --kodak-scplut and --kodak-dx need --kodak (or --kodak-install)");
    }
    let noisy = o.noise != render::pnr::Mode::Off;
    // The strip as a roll of its own: mode, matrix, tables, even light (`repak_lab::flat`: gains
    // from the scan's own film base, for the plain frame images only; the framing, the display
    // fit and TLB's 12-bit output (--kodak12, --kodak) keep the scan's correction).
    let roll = Roll::open_strip(
        dir,
        &OpenOpts {
            tables: o.tables.clone(),
            eeprom: o.eeprom.clone(),
            format: o.format,
            no_flatten: o.no_flatten,
        },
    )?;
    let (mode, mode_src, fmt) = (&roll.mode, &roll.mode_src, &roll.fmt);
    let path = ColourPath::of(mode.film);
    if o.kodak12 && path == ColourPath::Slide {
        bail!("--kodak12: TLB's positive-film path (PosMatrix, then Kodak's ColRev kernel) is not decoded; there is no 12-bit TLB output to write");
    }
    if noisy && path == ColourPath::Slide {
        bail!("--noise: only colour negative (--kodak) and black-and-white film are supported");
    }
    if noisy && path.colour_negative() && !want_kodak {
        bail!("--noise on colour negative is a step of the Kodak rendering: add --kodak");
    }
    let bw_noise = noisy && path == ColourPath::Grey;
    // The film's ISO for --noise: --iso, else the DX code's (Kodak's product table), else 0.
    let iso_of = |code: Option<(i16, i16)>| -> u32 {
        o.iso
            .or_else(|| {
                let (p, g) = code?;
                repak_lab::session::dx::ProdTable::bundled().ok()?.iso(u8::try_from(p).ok()?, u8::try_from(g).ok()?)
            })
            .unwrap_or(0)
    };
    // Positive film: --kodak is the slide path (render::slide), not Ansel's CN-Enhanced.
    let slide_path = want_kodak && path == ColourPath::Slide;
    if slide_path && (o.kodak_tone || o.kodak_roll.is_some() || o.kodak_scplut || o.kodak_dx.is_some()) {
        bail!("--kodak-tone, --kodak-roll, --kodak-scplut and --kodak-dx belong to the colour-negative rendering, not to slides");
    }
    if o.slide_balance && !slide_path {
        bail!("--slide-balance needs positive film with --kodak");
    }
    let effect = o.bw_effect;
    if effect != render::bw::Effect::None && path == ColourPath::Slide {
        bail!("--bw-effect: not for slides (Kodak's slide path has no such step)");
    }
    if effect != render::bw::Effect::None && !want_kodak && path != ColourPath::Grey {
        bail!("--bw-effect: needs B&W film, or --kodak (colour negative)");
    }
    let kodak = match &o.kodak_install {
        _ if slide_path => None,
        Some(p) => Some(render::Kodak::load(p).map_err(anyhow::Error::msg)?),
        None if o.kodak => Some(render::Kodak::bundled().map_err(anyhow::Error::msg)?),
        None => None,
    };
    // B&W film's plain preview with an effect: the output step's own tables (ours, sRGB route).
    let plain_fx = if effect != render::bw::Effect::None && kodak.is_none() { Some(render::Kodak::bundled().map_err(anyhow::Error::msg)?) } else { None };
    let part = &roll.parts[0];
    let (reg_lines, matrix_src, source, flat) = (roll.reg_lines, &roll.matrix_src, &roll.tables_src, &roll.flat);
    println!("{mode_src}: {}, {}", fmt.name, mode.film.name());
    if source.starts_with(NO_TABLES) {
        println!("no correction tables kept: deriving per-pixel film-base gains from the strip");
    }
    let flat_note = match flat {
        Some(f) => {
            let e = f.edges(fmt.pixels / 20);
            format!(
                "even light (ours): on for frame_NN.tif/png (not for --kodak12 / --kodak, Kodak's input stays TLB's), film base measured on {} sampled lines; outer 1/20 of the line before the step R {:.3}/{:.3} G {:.3}/{:.3} B {:.3}/{:.3} of the centre",
                f.lines, e[0][0], e[0][1], e[1][0], e[1][1], e[2][0], e[2][1]
            )
        }
        None if o.no_flatten => "even light: off (--no-flatten)".into(),
        None if mode.film.framing() != fr::Film::Negative => "even light: off (not a negative film)".into(),
        None => "even light: off (not enough clear film base, or an implausible profile)".into(),
    };
    println!("{flat_note}");
    println!("framing statistic over {reg_lines} registered lines");
    // The framing statistic from the 16-bit correction (unchanged by the colour path) and the
    // display fit, in one pass over the strip.
    let a = roll.analyse(None)?;
    let r = &a.framing;
    let render = &a.render;
    let boxes = Edits::from_framing(r).boxes;
    // Film frame numbers from the DX code (Kodak's labels; names only, the framing is the
    // image's), docs/re/dx-framing.md.
    let spans: Vec<(usize, usize)> = r.frames.iter().map(|f| (f.first_line, f.last_line)).collect();
    let (dx_numbers, dx_ours) = part.dx_numbers_src(fmt).map_or((None, false), |(l, ours)| (Some(l), ours));
    // File names (frame_<label>, else frame_NN in scan order) and the display order (film
    // order: reversed for a roll read backward), ours.
    let naming = repak_lab::dxframes::naming(dx_numbers.as_deref(), &spans);
    let film_label = |k: usize| naming.labels[k].clone().unwrap_or_else(|| repak_lab::dxframes::NO_DX.to_string());
    let lut8 = sc::display_lut8();

    // A packed roll (.fx35): beside it, `<stem>_frames`.
    let out = o.out.clone().unwrap_or_else(|| repak_lab::pack::beside(dir, "frames"));
    std::fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?;
    let mut txt = String::new();
    txt.push_str(&format!(
        "{mode_src}: {}, film {} ({})\n",
        fmt.name,
        mode.film.arg(),
        mode.film.name()
    ));
    txt.push_str(&format!(
        "framing ({}): nominal length {} lines, pitch {}, framing line = {} strip lines, statistic {:?}; {}; strip {} lines ({} registered)\n",
        fmt.name, fmt.length, fmt.pitch, fmt.decimation, mode.film.framing(), source, part.strip.lines, reg_lines
    ));
    txt.push_str(&format!("colour: {}; {matrix_src}\n", path.describe()));
    match &render.display {
        Some(disp) => txt.push_str(&format!(
            "display (ours): film base x14 R/G/B {:?} -> 12-bit {:?} subtracted, common span {} (99.5th percentile); TIFF {}; PNG gamma 1/{}\n",
            disp.base_x14,
            disp.base,
            disp.span,
            if o.kodak12 { "= TLB 12-bit output x 16 (no display step)" } else { "= display value, linear in density" },
            sc::GAMMA
        )),
        None => txt.push_str(&format!(
            "display (ours): corrected / {} (open gate), linear in transmission; PNG gamma 1/{}\n",
            repak_lab::colour::OPEN_GATE_X14,
            sc::GAMMA
        )),
    }
    txt.push_str(&format!(
        "threshold {:?}, edge skip {} framing lines, {} picture runs; {} frames\n",
        r.threshold,
        r.skip,
        r.runs.len(),
        r.frames.len()
    ));
    txt.push_str(&format!(
        "format (ours): {} ({}), main {}; nominal picture runs {}\n",
        o.format.name(),
        if o.format == fr::Choice::Auto { "full, half frame or XPan; full and XPan may mix" } else { "forced" },
        a.kind.name(),
        a.nominal.iter().map(|(k, n)| format!("{} {n}", k.name())).collect::<Vec<_>>().join(", ")
    ));
    txt.push_str(&format!("{flat_note}\n"));
    match &dx_numbers {
        Some(n) => txt.push_str(&format!(
            "film frame numbers: from {}, {} index entries ({} read), Kodak's labels (DX_ERROR = no number)\n",
            if dx_ours { "our decoder (dx-raw.csv; the scanner's reader gave none)" } else { "the scan's DX replies" },
            n.len(),
            n.iter().filter(|e| e.read).count()
        )),
        None => txt.push_str("film frame numbers: none (no DX codes read; Kodak names such frames DX_ERROR)\n"),
    }
    if naming.order.first().is_some_and(|&k| k != 0) {
        txt.push_str("film order: the roll was read backward (DX numbers fall along the strip); rows in film order, `scan` = scan-order index\n");
    }
    let notes: Vec<String> = txt.lines().map(str::to_string).collect();
    let mut rows = Vec::new();
    txt.push_str("frame first_line last_line first_px last_px found film file scan format\n");
    for (d, &k) in naming.order.iter().enumerate() {
        let f = &r.frames[k];
        rows.push(repak_lab::roll::edits::FramesRow {
            first_line: f.first_line,
            last_line: f.last_line,
            first_px: f.first_px,
            last_px: f.last_px,
            found: format!("{:?}", f.found),
            film: film_label(k).to_string(),
            file: naming.stems[k].to_string(),
            scan: k + 1,
            picture_format: a.kinds[k].name().to_string(),
        });
        txt.push_str(&format!(
            "{:02} {} {} {} {} {:?} {} {} {:02} {}\n",
            d + 1,
            f.first_line,
            f.last_line,
            f.first_px,
            f.last_px,
            f.found,
            film_label(k),
            naming.stems[k],
            k + 1,
            a.kinds[k].name()
        ));
    }
    print!("{txt}");
    let ft = repak_lab::roll::edits::FRAMES_FILE;
    std::fs::write(out.join(ft), repak_lab::roll::edits::frames_toml(&notes, &rows)).with_context(|| format!("writing {ft}"))?;
    let mut stats = Vec::new();
    let mut ir_clean = if o.ir_clean { Some(crate::ir::Clean::open(dir, fmt.pixels)?) } else { None };
    for (k, f) in r.frames.iter().enumerate() {
        // Film travel along the width, pixel index down the height.
        let (w, h, img16) = roll.frame16(&boxes[k], render, None, &Adjust::NONE, None)?;
        let k12 = if o.kodak12 || kodak.is_some() || bw_noise { Some(roll.frame12(&boxes[k], render, 1, None)?) } else { None };
        let name = naming.stems[k].clone();
        if let (Some(kd), Some(img)) = (&kodak, &k12) {
            stats.push(kd.frame_stats(img).map_err(|e| anyhow::anyhow!("{name}: {e}"))?);
        }
        let tif = out.join(format!("{name}.tif"));
        if let Some(k12) = k12.as_ref().filter(|_| o.kodak12) {
            let x16: Vec<u16> = k12.data.iter().map(|v| v << 4).collect();
            export::tiff16(&tif, w, h, &x16, fmt.pixels, &Default::default())
        } else {
            export::tiff16(&tif, w, h, &img16, fmt.pixels, &Default::default())
        }
        .with_context(|| format!("writing {}", tif.display()))?;
        // Preview: PREVIEW × PREVIEW box average of the display values, then the display gamma.
        let (pw, ph, mut rgb) = export::preview8(&img16, w, h, &lut8);
        if let Some(fx) = &plain_fx {
            fx.effect_rgb8(&mut rgb, effect);
        }
        let png = std::fs::File::create(out.join(format!("{name}.png")))?;
        export::png8(png, pw, ph, &rgb, None).context("writing preview")?;
        println!("{name}: lines {}..{} ({:?})", f.first_line, f.last_line, f.found);
        if let (true, Some(img), Some(disp)) = (bw_noise, &k12, &render.display) {
            let strength = if let render::pnr::Mode::On(s) = o.noise { s } else { 1.0 };
            bw_noise_frame(&out.join(&name), img, disp, &lut8, strength, iso_of(part.film_code().0), fmt.pixels)?;
        }
        if let Some(c) = ir_clean.as_mut() {
            c.frame(&part.strip, &roll.tables, render, f, &name, &out, &lut8)?;
        }
    }
    if let Some(c) = &ir_clean {
        std::fs::write(out.join("ir-clean.txt"), &c.log).context("writing ir-clean.txt")?;
    }
    if let (Some(kd), Some(disp)) = (&kodak, &render.display) {
        let base = disp.base.map(|v| v as i64);
        // The Ansel order (roll) the frames are balanced in: all frames, or the client's range.
        let (first, last) = o.kodak_roll.unwrap_or((1, stats.len()));
        if first < 1 || first > last || last > stats.len() {
            bail!("--kodak-roll {first}-{last}: the scan has frames 1-{}", stats.len());
        }
        let scp_lut = if o.kodak_scplut { render::ScpLut::Built } else { render::ScpLut::Identity };
        // --kodak-dx wins; else the film code the scan read (scan.toml [dx]), if enough codes
        // agree, else our decoder's.
        let dx_code = o.kodak_dx.or_else(|| {
            let (code, note) = part.film_code();
            println!("{note}");
            code
        });
        let balance = kd.analyse_roll(&stats[first - 1..last].iter().collect::<Vec<_>>(), base, scp_lut, dx_code);
        let fos = |p: &render::sba::Pass| match (&p.fos, &p.fos_error) {
            (Some(r), _) => format!("{r:?}"),
            (None, Some(e)) => format!("invalid ({e})"),
            (None, None) => "not run (too few frames)".into(),
        };
        let mut kt = format!(
            "Kodak-style rendering (ours, from the decoded Ansel CN-Enhanced rules; docs/re/ansel.md) with data from {}\n\
             steps: balance LUT (film LUT identity -> SCPLut -> clamp(v + T + flesh delta)) -> FUGC -> lens falloff (only when the scene exposure level is within [{}, {}]) -> tone ({}{}) -> ICC rpd.pf -> srgb.pf (our trilinear evaluation) -> 8-bit sRGB; PNR noise reduction not reproduced\n\
             film base (TLB 12-bit) {:?}\nFOS sba {}\nFOS afterSCPLutSba {}\nSCPLut {:?} (--kodak-scplut builds it), slopes {:?}\n\
             frame    shift(sba)  afterSCP  T (setShifts) | flesh: thr count frac N_f d delta | final | scene exposure level\n",
            kd.origin,
            kd.falloff.exposure_min,
            kd.falloff.exposure_max,
            if o.kodak_tone { "on: " } else { "OFF (--kodak-tone to enable): " },
            render::tone::DESCRIPTION,
            base,
            fos(&balance.pass_a),
            fos(&balance.pass_b),
            scp_lut,
            balance.scp
        );
        if noisy {
            kt.push_str("noise reduction (ours, Kodak's PNR, docs/re/ansel.md §15): first step before the balance, per frame below\n");
        }
        if effect != render::bw::Effect::None {
            kt.push_str(&format!("B&W effect {} (Kodak's value {}; docs/re/ansel.md §17): between rpd.pf and srgb.pf\n", effect.name(), effect.kodak_value()));
        }
        if path == ColourPath::Grey {
            kt.push_str("B&W film on the colour-negative path (same steps as colour negative; the effect is the user's choice, none leaves the faint tint the balance gives); never compared with a Kodak B&W output\n");
        }
        for (k, b) in boxes.iter().enumerate().take(last).skip(first - 1) {
            let name = naming.stems[k].clone();
            let i = k + 1 - first;
            kt.push_str(&kodak_line(&name, &balance.frames[i]));
            let mut img = roll.frame12(b, render, 1, None)?;
            let noise = render::pnr::Noise { mode: o.noise, iso: iso_of(dx_code) };
            let op = kd.prepare_with(&mut img, &balance, i, o.kodak_tone, &noise).map_err(|e| anyhow::anyhow!("{name}: {e}"))?;
            let rgb = kd.finish_effect(&mut img, &Adjust::NONE, 1, effect);
            if noisy {
                let level = balance.frames[i].pass_a.map_or(0.0, |a| a.exposure);
                kt.push_str(&format!("{name} noise {:?}, ISO {}: {}\n", o.noise, noise.iso, match kd.pnr.decide(&noise, level) {
                    Some(s) => format!("PNR applied, strength {s}"),
                    None => format!("PNR not applied (Kodak's rule for this ISO, exposure level {level:.1})"),
                }));
            }
            kt.push_str(&format!("{name} tone {}\n", op.name()));
            let png = std::fs::File::create(out.join(format!("{name}_kodak.png")))?;
            export::png8(png, img.w, img.h, &rgb, None).context("writing Kodak-style rendering")?;
            println!("{name}_kodak.png: final shifts {:?}, tone {}", balance.frames[i].fin, op.name());
        }
        print!("{kt}");
        std::fs::write(out.join("kodak.txt"), &kt).context("writing kodak.txt")?;
    }
    if slide_path {
        slide_frames(&roll, &boxes, &naming.stems, &out, o)?;
    }
    Ok(())
}
