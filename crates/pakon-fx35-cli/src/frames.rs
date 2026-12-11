//! `frames`: find the frames of a scanned strip and export each one (offline: reads only the
//! scan directory). Framing rules: `pakon_fx35::frames` (after the original's post-scan framing).
//! The scan's resolution and film colour come from its scan.txt (`resolution` / `film` lines;
//! a scan.txt without them is a v1 scan: Base 16, colour negative). The file work (strip reader,
//! tables, matrix, TIFF/PNG writers) is `pakon_fx35::roll`; this file orders it and prints.

use std::path::Path;

use anyhow::{Context, Result, bail};
use pakon_fx35::colour::{NegMatrix, Path as ColourPath, Render};
use pakon_fx35::frames::{self as fr, Statistic};
use pakon_fx35::render::{self, Image12};
use pakon_fx35::roll::{self, StripFile, export, load_matrix, load_tables, read_mode, x14};
use pakon_fx35::session::scan::{self as sc, Tables, correct};

/// Every this many strip lines go into the display-fit samples.
const SAMPLE_EVERY: usize = roll::SAMPLE_LINE_STEP;

/// Options of [`frames`].
#[derive(Default)]
pub struct Opts<'a> {
    /// A `led-cal` output directory with correction tables (if the scan kept none).
    pub tables: Option<&'a Path>,
    /// An `eeprom-backup` directory to take the NegMatrix from.
    pub eeprom: Option<&'a Path>,
    /// Output directory (default `dir/frames`).
    pub out: Option<&'a Path>,
    /// TIFFs hold TLB's 12-bit output × 16 instead of the display values.
    pub kodak12: bool,
    /// Also write the Kodak-style 8-bit sRGB rendering (`frame_NN_kodak.png`, `kodak.txt`;
    /// colour negative only) with Kodak's bundled data.
    pub kodak: bool,
    /// The same, with Kodak's data read from the user's install instead of the bundle
    /// (verification override; implies `kodak`).
    pub kodak_install: Option<&'a Path>,
    /// Also run our decoded auto-tone stage in the Kodak-style rendering (off by default: it
    /// diverges from Kodak's real output, docs/re/ansel.md §11).
    pub kodak_tone: bool,
    /// Balance only frames `first..=last` (1-based) as one Ansel order, as the original
    /// software does with the frames of one scan (default: all frames of the strip).
    pub kodak_roll: Option<(usize, usize)>,
    /// Build the SCPLut from the roll's FOS line as decoded instead of keeping it identity
    /// (identity is what Kodak's own output shows, docs/re/ansel.md §13).
    pub kodak_scplut: bool,
    /// The film's DX product and generation code as Kodak would have read them (default: not
    /// read, as on our scans; Kodak then runs the balance without FOS, docs/re/ansel.md §6).
    pub kodak_dx: Option<(i16, i16)>,
    /// Base 4 + IR scans: also write frame_NN_clean.tif/png cleaned under the IR defect mask
    /// and frame_NN_mask.png (`crate::ir`, ours).
    pub ir_clean: bool,
    /// Picture format(s) to frame with (`pakon_fx35::frames::find_layout`; default auto).
    pub format: fr::Choice,
    /// No even-light step across the line (`pakon_fx35::flat`): the scan's correction as is.
    pub no_flatten: bool,
}

/// The film's DX code as the scan read it (`dx.txt`): the voted product and generation, if at
/// least [`dx::MIN_VOTES`] valid codes agree; else our decoder's on the scan's raw sensor
/// trace (`dxsoft`, dx-raw.csv), under the same rule.
fn dx_from_scan(dir: &Path) -> Option<(i16, i16)> {
    let chip = dx_from_chip(dir);
    if chip.is_some() {
        return chip;
    }
    match pakon_fx35::dxsoft::film_code(dir) {
        Ok(Some(v)) => {
            println!(
                "DX code {}-{} from our decoder on {} ({} agreeing codes)",
                v.product,
                v.generation,
                pakon_fx35::session::dxraw::FILE,
                v.votes
            );
            Some((v.product as i16, v.generation as i16))
        }
        Ok(None) => None,
        Err(e) => {
            eprintln!("{e}; rendering without DX");
            None
        }
    }
}

/// The chip's reading (`dx.txt`).
fn dx_from_chip(dir: &Path) -> Option<(i16, i16)> {
    use pakon_fx35::session::dx;
    match dx::read_dir(dir) {
        Ok(Some(r)) => match r.vote.filter(|v| v.votes >= dx::MIN_VOTES) {
            Some(v) => {
                println!(
                    "DX code {}-{} from {} ({} agreeing codes)",
                    v.product,
                    v.generation,
                    dx::FILE,
                    v.votes
                );
                Some((v.product as i16, v.generation as i16))
            }
            None => {
                println!("{}: no film code with {} agreeing valid codes", dx::FILE, dx::MIN_VOTES);
                None
            }
        },
        Ok(None) => None,
        Err(e) => {
            eprintln!("{e}; rendering without DX");
            None
        }
    }
}

/// TLB's 12-bit output of frame `f` (film travel along the width, as the TIFFs).
fn frame12(strip: &StripFile, t: &Tables, render: &Render, f: &fr::Frame) -> Result<Image12> {
    let w = f.last_line - f.first_line + 1;
    let h = f.last_px - f.first_px + 1;
    let mut data = vec![0u16; w * h * 3];
    strip.registered(f.first_line, f.last_line, |j, raw| {
        let x = j - f.first_line;
        for y in 0..h {
            let o = render.kodak.pixel(x14(t, raw, f.first_px + y));
            data[(y * w + x) * 3..(y * w + x) * 3 + 3].copy_from_slice(&o);
        }
    })?;
    Ok(Image12 { w, h, data })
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

/// Runs the framing on `dir` (strip.raw [+ tables], the mode from scan.txt) and writes
/// `dir/frames/` (or `o.out`): frame_NN.tif (16-bit RGB, full resolution), frame_NN.png (8-bit
/// preview, 1/4 size, gamma 1/[`sc::GAMMA`]) and frames.txt. Framing constants and polarity
/// from the scan's resolution and film colour. Colour per film (`pakon_fx35::colour::Path`):
/// colour negative TLB's path to 12 bits, then our display step (film base removed per channel,
/// one common span); B&W the same, then grey; positive linear transmission (TLB's positive path
/// is not decoded). With `o.kodak12` the TIFFs hold TLB's 12-bit output × 16 (not for
/// positive film).
pub fn frames(dir: &Path, o: &Opts) -> Result<()> {
    let (mode, mode_src) = read_mode(dir)?;
    let fmt = &mode.res.format();
    let path = ColourPath::of(mode.film);
    if o.kodak12 && path == ColourPath::Slide {
        bail!("--kodak12: TLB's positive-film path (PosMatrix, then Kodak's ColRev kernel) is not decoded; there is no 12-bit TLB output to write");
    }
    let want_kodak = o.kodak || o.kodak_install.is_some();
    if !want_kodak && (o.kodak_tone || o.kodak_roll.is_some() || o.kodak_scplut || o.kodak_dx.is_some()) {
        bail!("--kodak-tone, --kodak-roll, --kodak-scplut and --kodak-dx need --kodak (or --kodak-install)");
    }
    let kodak = match o.kodak_install {
        _ if want_kodak && !path.colour_negative() => {
            bail!("--kodak: only the colour-negative rendering (Ansel CN-Enhanced) is implemented")
        }
        Some(p) => Some(render::Kodak::load(p).map_err(anyhow::Error::msg)?),
        None if o.kodak => Some(render::Kodak::bundled().map_err(anyhow::Error::msg)?),
        None => None,
    };
    let (matrix, matrix_src) = match load_matrix(dir, o.eeprom) {
        Ok(m) => m,
        Err(_) if path == ColourPath::Slide => (NegMatrix::ZERO, "no matrix (positive film)".into()),
        Err(e) => return Err(e.into()),
    };
    let stagger = fmt.decimation;
    let strip = StripFile::open(dir, fmt.pixels, stagger)?;
    println!("{mode_src}: {}, {}", fmt.name, mode.film.name());
    if strip.lines <= 2 * stagger + fmt.decimation {
        bail!("{}: strip too short ({} lines)", dir.display(), strip.lines);
    }
    let reg_lines = strip.lines - 2 * stagger;
    let px = fmt.pixels;
    let (t, source) = match load_tables(dir, o.tables, px)? {
        Some(t) => t,
        None => {
            println!("no correction tables kept: deriving per-pixel film-base gains from the strip");
            (
                fr::base_tables(&strip.base_levels()?),
                format!(
                    "no tables kept: gains from each pixel's film base (99.5th percentile) to {}, no dark subtraction",
                    fr::BASE_TARGET
                ),
            )
        }
    };
    // Even light across the line (ours): gains from the scan's own film base, for the plain
    // frame images only; the framing, the display fit and TLB's 12-bit output (--kodak12,
    // --kodak) keep the scan's correction.
    let flat = if o.no_flatten || mode.film.framing() != fr::Film::Negative {
        None
    } else {
        pakon_fx35::flat::estimate(&strip, &t, reg_lines)?
    };
    let flat_note = match &flat {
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
    let mut stat = Statistic::new(mode.film.framing(), fmt.decimation);
    let mut samples: Vec<[u16; 3]> = Vec::new();
    let mut line16 = vec![0u16; px * 3];
    strip.registered(0, reg_lines - 1, |j, raw| {
        // The framing statistic from the 16-bit correction (unchanged by the colour path).
        for p in 0..px {
            for c in 0..3 {
                line16[p * 3 + c] = correct(raw[p * 3 + c], t.dark[c][p], t.bright[c][p]);
            }
        }
        stat.push(&line16);
        if j % SAMPLE_EVERY == 0 {
            samples.extend((0..px).step_by(4).map(|p| x14(&t, raw, p)));
        }
    })?;
    let stat = stat.finish();
    let layout = fr::find_layout(&stat, reg_lines, fmt, o.format);
    let r = &layout.framing;
    // Film frame numbers from the DX code (Kodak's labels; names only, the framing is the
    // image's), docs/re/dx-framing.md.
    let spans: Vec<(usize, usize)> = r.frames.iter().map(|f| (f.first_line, f.last_line)).collect();
    let dx_numbers = pakon_fx35::dxframes::for_dir(dir, fmt, reg_lines, &[]);
    // File names (frame_<label>, else frame_NN in scan order) and the display order (film
    // order: reversed for a roll read backward), ours.
    let naming = pakon_fx35::dxframes::naming(dx_numbers.as_ref().map(|n| n.list.as_slice()), &spans);
    let film_label = |k: usize| naming.labels[k].clone().unwrap_or_else(|| pakon_fx35::dxframes::NO_DX.to_string());
    let render = Render::fit(path, matrix, &samples);
    drop(samples);
    let lut8 = sc::display_lut8();

    // A packed roll (.fx35): beside it, `<stem>_frames`.
    let out = o.out.map(Path::to_path_buf).unwrap_or_else(|| pakon_fx35::pack::beside(dir, "frames"));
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
        fmt.name, fmt.length, fmt.pitch, fmt.decimation, mode.film.framing(), source, strip.lines, reg_lines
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
            pakon_fx35::colour::OPEN_GATE_X14,
            sc::GAMMA
        )),
    }
    if let (Some(disp), ColourPath::Ecn2) = (&render.display, path) {
        txt.push_str(&format!("ECN-2 roll balance (ours): channel spans {:?}, gains {:?}\n", disp.spans, disp.gain));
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
        layout.kind.name(),
        layout.nominal.iter().map(|(k, n)| format!("{} {n}", k.name())).collect::<Vec<_>>().join(", ")
    ));
    txt.push_str(&format!("{flat_note}\n"));
    match &dx_numbers {
        Some(n) => txt.push_str(&format!(
            "film frame numbers: from the scan's DX replies, {} index entries ({} read), Kodak's labels (DX_ERROR = no number)\n",
            n.list.len(),
            n.list.iter().filter(|e| e.read).count()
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
        rows.push(pakon_fx35::roll::edits::FramesRow {
            first_line: f.first_line,
            last_line: f.last_line,
            first_px: f.first_px,
            last_px: f.last_px,
            found: format!("{:?}", f.found),
            film: film_label(k).to_string(),
            file: naming.stems[k].to_string(),
            scan: k + 1,
            picture_format: layout.kinds[k].name().to_string(),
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
            layout.kinds[k].name()
        ));
    }
    print!("{txt}");
    let ft = pakon_fx35::roll::edits::FRAMES_FILE;
    std::fs::write(out.join(ft), pakon_fx35::roll::edits::frames_toml(&notes, &rows)).with_context(|| format!("writing {ft}"))?;
    let mut stats = Vec::new();
    let mut ir_clean = if o.ir_clean { Some(crate::ir::Clean::open(dir, px)?) } else { None };
    for (k, f) in r.frames.iter().enumerate() {
        let w = f.last_line - f.first_line + 1;
        let h = f.last_px - f.first_px + 1;
        // Film travel along the width, pixel index down the height (as strip.png).
        let mut img16 = vec![0u16; w * h * 3];
        let want12 = o.kodak12 || kodak.is_some();
        let mut k12 = if want12 { vec![0u16; w * h * 3] } else { Vec::new() };
        strip.registered(f.first_line, f.last_line, |j, raw| {
            let x = j - f.first_line;
            for y in 0..h {
                let p14 = x14(&t, raw, f.first_px + y);
                let v = render.x(flat.as_ref().map_or(p14, |fl| fl.x14(f.first_px + y, p14)));
                let i = (y * w + x) * 3;
                for c in 0..3 {
                    img16[i + c] = (v[c] * 65535.0).round() as u16;
                }
                if want12 {
                    let out12 = render.kodak.pixel(p14);
                    k12[i..i + 3].copy_from_slice(&out12);
                }
            }
        })?;
        let name = naming.stems[k].clone();
        if let Some(kd) = &kodak {
            let img = Image12 { w, h, data: k12 };
            stats.push(kd.frame_stats(&img).map_err(|e| anyhow::anyhow!("{name}: {e}"))?);
            k12 = img.data;
        }
        let tif = out.join(format!("{name}.tif"));
        if o.kodak12 {
            let x16: Vec<u16> = k12.iter().map(|v| v << 4).collect();
            export::tiff16(&tif, w, h, &x16, fmt.pixels, &Default::default())
        } else {
            export::tiff16(&tif, w, h, &img16, fmt.pixels, &Default::default())
        }
        .with_context(|| format!("writing {}", tif.display()))?;
        drop(k12);
        // Preview: PREVIEW × PREVIEW box average of the display values, then the display gamma.
        let (pw, ph, rgb) = export::preview8(&img16, w, h, &lut8);
        let png = std::fs::File::create(out.join(format!("{name}.png")))?;
        export::png8(png, pw, ph, &rgb, None).context("writing preview")?;
        println!("{name}: lines {}..{} ({:?})", f.first_line, f.last_line, f.found);
        if let Some(c) = ir_clean.as_mut() {
            c.frame(&strip, &t, &render, f, &name, &out, &lut8)?;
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
        // --kodak-dx wins; else the film code the scan read (dx.txt), if enough codes agree; an
        // ECN-2 roll without one runs the film step as other colour negative film (ecn2.md §4).
        let dx_code = o
            .kodak_dx
            .or_else(|| dx_from_scan(dir))
            .or((path == ColourPath::Ecn2).then_some((0, 0)));
        let roll = kd.analyse_roll(&stats[first - 1..last], base, scp_lut, dx_code);
        let fos = |p: &render::sba::Pass| match (&p.fos, &p.fos_error) {
            (Some(r), _) => format!("{r:?}"),
            (None, Some(e)) => format!("invalid ({e})"),
            (None, None) => "not run (too few frames)".into(),
        };
        let mut kt = format!(
            "Kodak-style rendering (ours, from the decoded Ansel CN-Enhanced rules; docs/re/ansel.md) with data from {}\n\
             steps: balance LUT (film LUT identity -> SCPLut -> clamp(v + T + flesh delta)) -> lens falloff (only when the scene exposure level is within [{}, {}]) -> tone ({}{}) -> ICC rpd.pf -> srgb.pf (our trilinear evaluation) -> 8-bit sRGB; PNR noise reduction not reproduced\n\
             film base (TLB 12-bit) {:?}\nFOS sba {}\nFOS afterSCPLutSba {}\nSCPLut {:?} (--kodak-scplut builds it), slopes {:?}\n\
             frame    shift(sba)  afterSCP  T (setShifts) | flesh: thr count frac N_f d delta | final | scene exposure level\n",
            kd.origin,
            kd.falloff.exposure_min,
            kd.falloff.exposure_max,
            if o.kodak_tone { "on: " } else { "OFF (--kodak-tone to enable): " },
            render::tone::DESCRIPTION,
            base,
            fos(&roll.pass_a),
            fos(&roll.pass_b),
            scp_lut,
            roll.scp
        );
        for (k, f) in r.frames.iter().enumerate().take(last).skip(first - 1) {
            let name = naming.stems[k].clone();
            let i = k + 1 - first;
            kt.push_str(&kodak_line(&name, &roll.frames[i]));
            let mut img = frame12(&strip, &t, &render, f)?;
            let (rgb, op) = kd.render(&mut img, &roll, i, o.kodak_tone).map_err(|e| anyhow::anyhow!("{name}: {e}"))?;
            kt.push_str(&format!("{name} tone {}\n", op.name()));
            let png = std::fs::File::create(out.join(format!("{name}_kodak.png")))?;
            export::png8(png, img.w, img.h, &rgb, None).context("writing Kodak-style rendering")?;
            println!("{name}_kodak.png: final shifts {:?}, tone {}", roll.frames[i].fin, op.name());
        }
        print!("{kt}");
        std::fs::write(out.join("kodak.txt"), &kt).context("writing kodak.txt")?;
    }
    Ok(())
}
