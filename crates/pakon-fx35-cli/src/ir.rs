//! `ir` and `frames --ir-clean`: the infrared plane of a Base 4 + IR scan (offline, no USB).
//! The cleaning itself is `pakon_fx35::ir` (Kodak's Digital ICE reimplemented from
//! docs/re/ice.md); strip.raw and strip-ir.raw are only read.

use std::path::Path;

use anyhow::{Context, Result, bail};
use pakon_fx35::colour::Render;
use pakon_fx35::frames as fr;
use pakon_fx35::ir::{self, IrFile, IrTables, Params};
use pakon_fx35::roll::{StripFile, export, read_mode};
use pakon_fx35::session::scan::Tables;

/// Lines per [`ir::defects`] call when going over a whole strip.
const CHUNK: usize = 2048;
/// `ir.png` maps IR / (strip median) from this ..
const SHOW_LO: f32 = 0.6;
/// .. to this onto 0..255.
const SHOW_HI: f32 = 1.05;

/// An 8-bit grey plane (`lines` × `px`, line-major) as an RGB PNG with film travel left to right.
fn grey_png(path: &Path, lines: usize, px: usize, v: impl Fn(usize) -> u8) -> Result<()> {
    let mut rgb = vec![0u8; lines * px * 3];
    for j in 0..lines {
        for q in 0..px {
            let g = v(j * px + q);
            let o = (q * lines + j) * 3;
            rgb[o..o + 3].fill(g);
        }
    }
    let f = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    export::png8(f, lines, px, &rgb, None).with_context(|| format!("writing {}", path.display()))
}

/// `ir <dir>`: writes `ir.png` (the corrected IR plane, IR / strip median stretched
/// [`SHOW_LO`]..[`SHOW_HI`]), `ir-mask.png` (the defect mask, white) and `ir.txt` to `out`
/// (default `dir/ir`), full resolution, film travel left to right.
pub fn ir(dir: &Path, out: Option<&Path>) -> Result<()> {
    let (mode, mode_src) = read_mode(dir)?;
    let fmt = mode.res.format();
    if !pakon_fx35::pack::exists(&dir.join(ir::IR_FILE)) {
        bail!("{}: no {} (only `scan --res 4 --ir` writes the IR plane)", dir.display(), ir::IR_FILE);
    }
    let px = fmt.pixels;
    let strip = StripFile::open(dir, px, fmt.decimation)?;
    let irf = IrFile::open(dir, px)?;
    let it = IrTables::load(dir, px)?;
    let Some((t, _)) = pakon_fx35::roll::load_tables(dir, None, px)? else {
        bail!("{}: no dark/bright tables (ICE needs the visible planes)", dir.display());
    };
    let p = Params;
    let lines = (strip.lines.saturating_sub(2 * fmt.decimation)).min(irf.lines.saturating_sub(ir::IR_LINE_OFFSET));
    if lines == 0 {
        bail!("{}: no registered lines", dir.display());
    }
    let (mut irv, mut mask) = (Vec::with_capacity(lines * px), Vec::with_capacity(lines * px));
    let mut first = 0;
    while first < lines {
        let last = (first + CHUNK - 1).min(lines - 1);
        let d = ir::defects(&strip, &irf, &t, &it, first, last, &p)?;
        irv.extend_from_slice(&d.ir);
        mask.extend_from_slice(&d.mask);
        first = last + 1;
    }
    let mut s = irv.clone();
    s.sort_unstable();
    let med = s[s.len() / 2].max(1) as f32;
    let masked = mask.iter().filter(|&&m| m).count();
    let out = out.map(Path::to_path_buf).unwrap_or_else(|| pakon_fx35::pack::beside(dir, "ir"));
    std::fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?;
    grey_png(&out.join("ir.png"), lines, px, |i| {
        let v = (irv[i] as f32 / med - SHOW_LO) / (SHOW_HI - SHOW_LO);
        (v.clamp(0.0, 1.0) * 255.0).round() as u8
    })?;
    grey_png(&out.join("ir-mask.png"), lines, px, |i| if mask[i] { 255 } else { 0 })?;
    let txt = format!(
        "{mode_src}: {}\nIR plane {} (registered line j = IR strip line j + {}), corrected with {} / {} (TLB's 14-bit correction)\n\
         {lines} registered lines x {px} px; corrected IR median {med}; ir.png = IR / median, {SHOW_LO}..{SHOW_HI} -> 0..255\n\
         mask: pixels Kodak's ICE rebuilds (docs/re/ice.md), run per {CHUNK}-line band over the full width; \
         {masked} pixels ({:.3} %)\n",
        fmt.name,
        ir::IR_FILE,
        ir::IR_LINE_OFFSET,
        ir::DARK_IR_FILE,
        ir::BRIGHT_IR_FILE,
        100.0 * masked as f64 / (lines * px) as f64
    );
    print!("{txt}");
    std::fs::write(out.join("ir.txt"), &txt).context("writing ir.txt")?;
    println!("wrote {}", out.display());
    Ok(())
}

/// What `frames --ir-clean` needs once per strip.
pub struct Clean {
    irf: IrFile,
    it: IrTables,
    p: Params,
    pub log: String,
}

impl Clean {
    pub fn open(dir: &Path, px: usize) -> Result<Clean> {
        if !pakon_fx35::pack::exists(&dir.join(ir::IR_FILE)) {
            bail!("--ir-clean: {} has no {} (only `scan --res 4 --ir` writes the IR plane)", dir.display(), ir::IR_FILE);
        }
        Ok(Clean {
            irf: IrFile::open(dir, px)?,
            it: IrTables::load(dir, px)?,
            log: "IR cleaning: Kodak's Digital ICE reimplemented (docs/re/ice.md), run on each frame rectangle; \
                  frame_NN_clean.tif/png = frame_NN cleaned, frame_NN_mask.png = the pixels ICE rebuilt (white)\n"
                .to_string(),
            p: Params,
        })
    }

    /// Writes `name_clean.tif`, `name_clean.png` (preview) and `name_mask.png` for frame `f`,
    /// in the same orientation and display as `name.tif`.
    #[allow(clippy::too_many_arguments)]
    pub fn frame(&mut self, strip: &StripFile, t: &Tables, render: &Render, f: &fr::Frame, name: &str, out: &Path, lut8: &[u8]) -> Result<()> {
        let c = ir::clean(strip, &self.irf, t, &self.it, f.first_line, f.last_line, f.first_px, f.last_px, &self.p)?;
        let (w, h, px) = (f.last_line - f.first_line + 1, f.last_px - f.first_px + 1, strip.px);
        let mut img16 = vec![0u16; w * h * 3];
        let mut mask8 = vec![0u8; w * h * 3];
        let mut n = 0usize;
        for x in 0..w {
            for y in 0..h {
                let i = x * px + f.first_px + y;
                let p14 = [c.x14[i * 3], c.x14[i * 3 + 1], c.x14[i * 3 + 2]];
                let v = render.x(p14);
                let o = (y * w + x) * 3;
                for k in 0..3 {
                    img16[o + k] = (v[k] * 65535.0).round() as u16;
                }
                if c.defects.mask[i] {
                    mask8[o..o + 3].fill(255);
                    n += 1;
                }
            }
        }
        let tif = out.join(format!("{name}_clean.tif"));
        export::tiff16(&tif, w, h, &img16, px, &Default::default()).with_context(|| format!("writing {}", tif.display()))?;
        let (pw, ph, rgb) = export::preview8(&img16, w, h, lut8);
        export::png8(std::fs::File::create(out.join(format!("{name}_clean.png")))?, pw, ph, &rgb, None).context("writing preview")?;
        export::png8(std::fs::File::create(out.join(format!("{name}_mask.png")))?, w, h, &mask8, None).context("writing mask")?;
        let line = format!(
            "{name}: ICE rebuilt {n} of {} pixels ({:.3} %); {:?}\n",
            w * h,
            100.0 * n as f64 / (w * h) as f64,
            c.defects.report
        );
        print!("{line}");
        self.log.push_str(&line);
        Ok(())
    }
}
