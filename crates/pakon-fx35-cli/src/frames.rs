//! `frames`: find the frames of a scanned strip and export each one (offline: reads only the
//! scan directory). Framing rules: `pakon_fx35::frames` (after the original's post-scan framing).
//! The scan's resolution and film colour come from its scan.txt (`resolution` / `film` lines;
//! a scan.txt without them is a v1 scan: Base 16, colour negative).

use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};
use pakon_fx35::colour::{NegMatrix, Path as ColourPath, Render, correct14};
use pakon_fx35::eeprom;
use pakon_fx35::frames::{self as fr, Statistic};
use pakon_fx35::session::mode::Mode;
use pakon_fx35::session::scan::{self as sc, Tables, correct};

/// The scan's mode from `dir/scan.txt` (v1 mode if the file or its mode lines are absent).
pub fn read_mode(dir: &Path) -> Result<(Mode, String)> {
    let p = dir.join("scan.txt");
    match std::fs::read_to_string(&p) {
        Ok(t) => {
            let m = Mode::from_text(&t).map_err(anyhow::Error::msg)?;
            Ok((m, format!("mode from {}", p.display())))
        }
        Err(_) => Ok((
            Mode::default(),
            format!("no {}: assuming Base 16, colour negative", p.display()),
        )),
    }
}

/// Lines per read in the streaming passes.
const CHUNK: usize = 1024;
/// Every this many strip lines go into the base-level and positive histograms.
const SAMPLE_EVERY: usize = 8;
/// PNG previews are this factor smaller than the frame.
const PREVIEW: usize = 4;

/// The scan's correction tables if it kept them (`dark_r.u16`, `bright_r.u32`, ...), else those
/// of `tables` (a `led-cal` output directory), else `None`. They must hold `pixels` entries.
pub fn load_tables(dir: &Path, tables: Option<&Path>, pixels: usize) -> Result<Option<(Tables, String)>> {
    for d in std::iter::once(dir).chain(tables) {
        let names = ["r", "g", "b"];
        if !names.iter().all(|c| d.join(format!("dark_{c}.u16")).exists()) {
            if Some(d) == tables {
                bail!("{}: no dark_r/g/b.u16 and bright_r/g/b.u32", d.display());
            }
            continue;
        }
        let read = |n: String| std::fs::read(d.join(&n)).with_context(|| format!("reading {n}"));
        let mut t = Tables {
            dark: Default::default(),
            bright: Default::default(),
        };
        for (c, n) in names.iter().enumerate() {
            t.dark[c] = read(format!("dark_{n}.u16"))?
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect();
            t.bright[c] = read(format!("bright_{n}.u32"))?
                .chunks_exact(4)
                .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect();
        }
        if !t.usable() || t.pixels() != pixels {
            bail!("{}: tables are not {pixels} entries each (the scan's pixels per line)", d.display());
        }
        return Ok(Some((t, format!("tables from {}", d.display()))));
    }
    Ok(None)
}

/// Reads strip lines `[first, first + count)` (raw samples) of `px` pixels per line.
struct Strip {
    f: BufReader<std::fs::File>,
    lines: usize,
    px: usize,
    stagger: usize,
}

impl Strip {
    fn open(dir: &Path, px: usize, stagger: usize) -> Result<Strip> {
        let p = dir.join("strip.raw");
        let f = std::fs::File::open(&p).with_context(|| format!("opening {}", p.display()))?;
        let lines = (f.metadata()?.len() / (px * 6) as u64) as usize;
        Ok(Strip {
            f: BufReader::with_capacity(1 << 22, f),
            lines,
            px,
            stagger,
        })
    }

    fn samples(&self) -> usize {
        self.px * 3
    }

    fn read(&mut self, first: usize, count: usize, out: &mut Vec<u16>) -> Result<()> {
        let lb = self.samples() * 2;
        self.f.seek(SeekFrom::Start((first * lb) as u64))?;
        let mut b = vec![0u8; count * lb];
        self.f.read_exact(&mut b).context("reading strip.raw")?;
        out.clear();
        out.extend(b.chunks_exact(2).map(|x| u16::from_le_bytes([x[0], x[1]]) & !1));
        Ok(())
    }

    /// Calls `f(j, line)` for each registered line `j` in `[first, last]` of raw samples
    /// (R from strip line j, G from j + stagger, B from j + 2 × stagger; marker bit cleared).
    fn registered(&mut self, first: usize, last: usize, mut f: impl FnMut(usize, &[u16])) -> Result<()> {
        let (s, ls) = (self.stagger, self.samples());
        let span = 2 * s;
        let mut raw = Vec::new();
        let mut line = vec![0u16; ls];
        let mut j = first;
        while j <= last {
            let n = CHUNK.min(last + 1 - j);
            self.read(j, n + span, &mut raw)?;
            for k in 0..n {
                for p in 0..self.px {
                    for c in 0..3 {
                        line[p * 3 + c] = raw[(k + c * s) * ls + p * 3 + c];
                    }
                }
                f(j + k, &line);
            }
            j += n;
        }
        Ok(())
    }
}

/// TLB's 14-bit corrected values of pixel `p` of a registered raw line.
fn x14(t: &Tables, raw: &[u16], p: usize) -> [u16; 3] {
    std::array::from_fn(|c| correct14(raw[p * 3 + c], t.dark[c][p], t.bright[c][p]))
}

/// The unit's colour-negative matrix: from section A in `eeprom` (an `eeprom-backup` directory,
/// first CRC-good copy, primary then backup) if given, else `dir/negmatrix.txt` (saved by `scan`).
pub fn load_matrix(dir: &Path, eeprom_dir: Option<&Path>) -> Result<(NegMatrix, String)> {
    if let Some(e) = eeprom_dir {
        for copy in &eeprom::COPIES[..2] {
            let p = e.join(copy.file);
            let Ok(raw) = std::fs::read(&p) else { continue };
            let Some(c) = eeprom::check(*copy, raw) else { continue };
            if c.status != eeprom::Status::Ok {
                continue;
            }
            let m = NegMatrix::from_section_a(&c.raw).context("section A too short")?;
            return Ok((m, format!("NegMatrix from {} (CRC good)", p.display())));
        }
        bail!("{}: no CRC-good section A copy", e.display());
    }
    let p = dir.join(NEG_MATRIX_FILE);
    if p.exists() {
        let t = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
        let m = NegMatrix::from_text(&t).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))?;
        return Ok((m, format!("NegMatrix from {}", p.display())));
    }
    bail!(
        "{}: no {NEG_MATRIX_FILE} (scans before it was saved); give the unit's EEPROM backup with --eeprom <dir> (the `eeprom-backup` output)",
        dir.display()
    )
}

/// The colour-negative matrix as `scan` saves it next to strip.raw.
pub const NEG_MATRIX_FILE: &str = "negmatrix.txt";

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
}

/// The 99.5th percentile of every pixel's raw values (every `SAMPLE_EVERY`th line): the film
/// base level per pixel, for [`fr::base_tables`].
fn base_levels(strip: &mut Strip) -> Result<[Vec<u16>; 3]> {
    const SHIFT: u32 = 6;
    let bins = 65536 >> SHIFT;
    let ls = strip.samples();
    let mut h = vec![0u32; ls * bins];
    let mut raw = Vec::new();
    let mut n = 0u64;
    let mut j = 0;
    while j < strip.lines {
        strip.read(j, 1, &mut raw)?;
        for (i, v) in raw.iter().enumerate() {
            h[i * bins + (*v >> SHIFT) as usize] += 1;
        }
        n += 1;
        j += SAMPLE_EVERY;
    }
    let want = (n as f64 * 0.995) as u64;
    let mut out: [Vec<u16>; 3] = Default::default();
    for i in 0..ls {
        let mut acc = 0u64;
        let mut lvl = bins - 1;
        for b in 0..bins {
            acc += h[i * bins + b] as u64;
            if acc > want {
                lvl = b;
                break;
            }
        }
        out[i % 3].push(((lvl << SHIFT) + (1 << (SHIFT - 1))) as u16);
    }
    Ok(out)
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
    let (matrix, matrix_src) = match load_matrix(dir, o.eeprom) {
        Ok(m) => m,
        Err(_) if path == ColourPath::Slide => (NegMatrix::ZERO, "no matrix (positive film)".into()),
        Err(e) => return Err(e),
    };
    let stagger = fmt.decimation;
    let mut strip = Strip::open(dir, fmt.pixels, stagger)?;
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
                fr::base_tables(&base_levels(&mut strip)?),
                format!(
                    "no tables kept: gains from each pixel's film base (99.5th percentile) to {}, no dark subtraction",
                    fr::BASE_TARGET
                ),
            )
        }
    };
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
    let r = fr::find(&stat, reg_lines, fmt);
    let render = Render::fit(path, matrix, &samples);
    drop(samples);
    let lut8 = sc::display_lut8();

    let out = o.out.map(Path::to_path_buf).unwrap_or_else(|| dir.join("frames"));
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
    txt.push_str(&format!(
        "threshold {:?}, edge skip {} framing lines, {} picture runs; {} frames\n",
        r.threshold,
        r.skip,
        r.runs.len(),
        r.frames.len()
    ));
    txt.push_str("frame first_line last_line first_px last_px found\n");
    for (k, f) in r.frames.iter().enumerate() {
        txt.push_str(&format!(
            "{:02} {} {} {} {} {:?}\n",
            k + 1,
            f.first_line,
            f.last_line,
            f.first_px,
            f.last_px,
            f.found
        ));
    }
    print!("{txt}");
    std::fs::write(out.join("frames.txt"), &txt).context("writing frames.txt")?;
    for (k, f) in r.frames.iter().enumerate() {
        let w = f.last_line - f.first_line + 1;
        let h = f.last_px - f.first_px + 1;
        // Film travel along the width, pixel index down the height (as strip.png).
        let mut img16 = vec![0u16; w * h * 3];
        let mut k12 = if o.kodak12 { vec![0u16; w * h * 3] } else { Vec::new() };
        strip.registered(f.first_line, f.last_line, |j, raw| {
            let x = j - f.first_line;
            for y in 0..h {
                let p14 = x14(&t, raw, f.first_px + y);
                let v = render.x(p14);
                let i = (y * w + x) * 3;
                for c in 0..3 {
                    img16[i + c] = (v[c] * 65535.0).round() as u16;
                }
                if o.kodak12 {
                    let out12 = render.kodak.pixel(p14);
                    for c in 0..3 {
                        k12[i + c] = out12[c] << 4;
                    }
                }
            }
        })?;
        let name = format!("frame_{:02}", k + 1);
        let tiff = if o.kodak12 { &k12 } else { &img16 };
        write_tiff(&out.join(format!("{name}.tif")), w, h, tiff, fmt.pixels)?;
        // Preview: PREVIEW × PREVIEW box average of the display values, then the display gamma.
        let (pw, ph) = (w / PREVIEW, h / PREVIEW);
        let mut rgb = vec![0u8; pw * ph * 3];
        for y in 0..ph {
            for x in 0..pw {
                for c in 0..3 {
                    let mut s = 0u32;
                    for dy in 0..PREVIEW {
                        for dx in 0..PREVIEW {
                            s += img16[((y * PREVIEW + dy) * w + x * PREVIEW + dx) * 3 + c] as u32;
                        }
                    }
                    let v = (s / (PREVIEW * PREVIEW) as u32) as usize;
                    rgb[(y * pw + x) * 3 + c] = lut8[v >> 4];
                }
            }
        }
        let png = std::fs::File::create(out.join(format!("{name}.png")))?;
        crate::write_png(png, pw, ph, &rgb).context("writing preview")?;
        println!("{name}: lines {}..{} ({:?})", f.first_line, f.last_line, f.found);
    }
    Ok(())
}

/// Baseline TIFF, little-endian, uncompressed 16-bit RGB, one strip; `px` pixels across the
/// 23.7 mm line set the resolution tag.
fn write_tiff(path: &Path, w: usize, h: usize, rgb: &[u16], px: usize) -> Result<()> {
    let f = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut o = BufWriter::with_capacity(1 << 20, f);
    let data_len = (w * h * 6) as u32;
    let entries: u16 = 12;
    let ifd = 8u32;
    let extra = ifd + 2 + entries as u32 * 12 + 4;
    let bps_at = extra;
    let xres_at = extra + 6;
    let yres_at = xres_at + 8;
    let data_at = yres_at + 8;
    let mut hdr = Vec::new();
    hdr.extend(b"II");
    hdr.extend(42u16.to_le_bytes());
    hdr.extend(ifd.to_le_bytes());
    hdr.extend(entries.to_le_bytes());
    let mut tag = |t: u16, ty: u16, n: u32, v: u32| {
        hdr.extend(t.to_le_bytes());
        hdr.extend(ty.to_le_bytes());
        hdr.extend(n.to_le_bytes());
        if ty == 3 && n == 1 {
            hdr.extend((v as u16).to_le_bytes());
            hdr.extend(0u16.to_le_bytes());
        } else {
            hdr.extend(v.to_le_bytes());
        }
    };
    tag(256, 4, 1, w as u32);
    tag(257, 4, 1, h as u32);
    tag(258, 3, 3, bps_at);
    tag(259, 3, 1, 1);
    tag(262, 3, 1, 2);
    tag(273, 4, 1, data_at);
    tag(277, 3, 1, 3);
    tag(278, 4, 1, h as u32);
    tag(279, 4, 1, data_len);
    tag(282, 5, 1, xres_at);
    tag(283, 5, 1, yres_at);
    tag(296, 3, 1, 2);
    hdr.extend(0u32.to_le_bytes());
    for _ in 0..3 {
        hdr.extend(16u16.to_le_bytes());
    }
    // Pixels per inch: 2143 at Base 16 (2000 px over 23.7 mm), 1607 at Base 8.
    let ppi = (px * 25_400 / fr::LINE_HEIGHT_UM) as u32;
    for _ in 0..2 {
        hdr.extend(ppi.to_le_bytes());
        hdr.extend(1u32.to_le_bytes());
    }
    debug_assert_eq!(hdr.len() as u32, data_at);
    o.write_all(&hdr)?;
    let mut b = Vec::with_capacity(rgb.len() * 2);
    for v in rgb {
        b.extend(v.to_le_bytes());
    }
    o.write_all(&b)?;
    o.flush()?;
    Ok(())
}
