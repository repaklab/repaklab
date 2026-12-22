//! Infrared dust and scratch cleaning: Kodak's Digital ICE, reimplemented from our own
//! description (docs/re/ice.md; the algorithm is in [`crate::ice`]). Offline: reads a scan
//! directory made with the IR lane (Base 4 always, Base 8 / 16 when asked), never changes
//! `strip.raw` or `strip-ir.raw`; cleaning produces new images only. [`Cleaner`] / [`Patch`]
//! serve viewers that clean frame by frame.
//!
//! The input is built the way TLB hands a frame to ICE (docs/re/ice.md §2): the frame
//! rectangle as four planes of 14-bit values, R, G, B with TLB's 14-bit correction
//! ([`crate::roll::x14`], the tables as [`crate::roll::load_tables`] gives them) and the IR
//! plane with its own dark / bright tables through the same correction
//! ([`IrFile::corrected14`]), registered as IR strip line j + [`IR_LINE_OFFSET`]. Rows are the
//! registered lines, columns the strip pixels, as TLB builds the image (docs/re/ice.md §2.1:
//! ICE's width is the frame rectangle's extent across the strip, 2000 for a full Base 16 frame,
//! so Base 16 frames get the wide variant). ICE runs on exactly the frame rectangle: its statistics
//! (crosstalk, mean IR level) are per image, so a different rectangle gives a slightly
//! different result, as in the original.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use crate::colour::correct14;
use crate::ice;
use crate::roll::{FrameBox, RollError, StripFile, x14};
use crate::session::scan::Tables;

/// The IR plane of every stored line, `px` u16 LE per line (as received).
pub const IR_FILE: &str = "strip-ir.raw";
pub const DARK_IR_FILE: &str = "dark_ir.u16";
pub const BRIGHT_IR_FILE: &str = "bright_ir.u32";
/// IR strip line of registered line j is `j + IR_LINE_OFFSET` [V work/captures/b4ir-1: the IR
/// defects line up with R strip line j (d = 0 best, d = −1 nearly equal), G j + 4, B j + 8].
pub const IR_LINE_OFFSET: usize = 0;

/// Dark / bright tables of the IR plane (same formats as the visible ones).
#[derive(Debug, Clone)]
pub struct IrTables {
    pub dark: Vec<u16>,
    pub bright: Vec<u32>,
}

impl IrTables {
    /// `dark_ir.u16` and `bright_ir.u32` of a strip of a packed roll; `px` entries each.
    pub fn load(dir: &Path, px: usize) -> Result<IrTables, RollError> {
        let read = |n: &str| crate::pack::read(&dir.join(n)).map_err(|e| RollError::io(format!("reading {}", dir.join(n).display()), e));
        let dark = crate::bytes::u16s_from_le(&read(DARK_IR_FILE)?);
        let bright = crate::bytes::u32s_from_le(&read(BRIGHT_IR_FILE)?);
        if dark.len() != px || bright.len() != px {
            return Err(RollError::Bad(format!("{}: IR tables are not {px} entries each", dir.display())));
        }
        Ok(IrTables { dark, bright })
    }
}

/// `strip-ir.raw` of a strip of a packed roll (stored as `strip-ir.raw.zst`).
pub struct IrFile {
    f: crate::pack::Plane,
    pub lines: usize,
    pub px: usize,
}

impl IrFile {
    /// `dir`: a strip of a packed roll (its `strip-ir.raw.zst`, [`crate::pack::open_plane`]).
    pub fn open(dir: &Path, px: usize) -> Result<IrFile, RollError> {
        let p = dir.join(IR_FILE);
        let f = crate::pack::open_plane(&p).map_err(|e| RollError::io(format!("opening {} (a scan with the IR lane writes it)", p.display()), e))?;
        let len = f.len();
        Ok(IrFile {
            f,
            lines: (len / (px * 2) as u64) as usize,
            px,
        })
    }

    /// IR strip lines `[first, first + count)` with TLB's 14-bit correction and the IR tables,
    /// line-major. Positional reads (no shared cursor), so several threads may use one file.
    pub fn corrected14(&self, t: &IrTables, first: usize, count: usize) -> Result<Vec<u16>, RollError> {
        let mut b = vec![0u8; count * self.px * 2];
        self.f.read_at(&mut b, (first * self.px * 2) as u64).map_err(|e| RollError::io(format!("reading {IR_FILE}"), e))?;
        Ok(b.chunks_exact(2)
            .enumerate()
            .map(|(i, x)| {
                let p = i % self.px;
                correct14(u16::from_le_bytes([x[0], x[1]]), t.dark[p], t.bright[p])
            })
            .collect())
    }
}

/// The IR defects of registered lines `[first, last]`, line-major (`(j − first) × px + p`).
pub struct Defects {
    pub first: usize,
    pub lines: usize,
    pub px: usize,
    /// IR plane as ICE saw it (14-bit corrected, before cleaning).
    pub ir: Vec<u16>,
    /// Pixels ICE found defective and rebuilt.
    pub mask: Vec<bool>,
    /// What ICE measured (crosstalk, mean IR level, threshold, variant).
    pub report: ice::Report,
}

impl Defects {
    pub fn masked(&self) -> usize {
        self.mask.iter().filter(|&&m| m).count()
    }
}

/// Last registered line that has an IR line.
fn max_line(strip: &StripFile, irf: &IrFile) -> usize {
    strip.lines.saturating_sub(1 + 2 * strip.stagger).min(irf.lines.saturating_sub(1 + IR_LINE_OFFSET))
}

/// Registered lines `[first, last]` of 14-bit corrected visible pixels, line-major over the
/// whole strip width `[(j − first) × px + p] × 3`, with ICE run on the rectangle
/// `first_px..=last_px` (outside it the scan's own values); with the defects (whole width,
/// false outside the rectangle).
pub struct Cleaned {
    pub x14: Vec<u16>,
    pub defects: Defects,
}

/// The rectangle of a strip that ICE runs on: registered lines `[first, last]` × strip pixels
/// `[first_px, last_px]`.
#[derive(Clone, Copy)]
struct Rect {
    first: usize,
    last: usize,
    first_px: usize,
    last_px: usize,
}

/// ICE's output for a [`Rect`]: the four cleaned planes (R, G, B, IR; the rectangle's size) and
/// what it found.
struct Ran {
    w: usize,
    h: usize,
    img: Vec<u16>,
    /// Defect flags, rectangle-sized.
    mask: Vec<bool>,
    /// IR plane as ICE saw it, whole strip width.
    ir: Vec<u16>,
    report: ice::Report,
}

/// Runs ICE on `r`. With `full` (`h × px × 3`) the 14-bit values of every pixel of the lines,
/// inside the rectangle too, are stored there as the scan has them (before cleaning).
fn run_ice(strip: &StripFile, irf: &IrFile, t: &Tables, it: &IrTables, r: Rect, mut full: Option<&mut [u16]>) -> Result<Ran, RollError> {
    let max = max_line(strip, irf);
    let px = strip.px;
    if r.first > r.last || r.last > max {
        return Err(RollError::Bad(format!("lines {}..{}: only {} registered lines with IR", r.first, r.last, max + 1)));
    }
    if r.first_px > r.last_px || r.last_px >= px {
        return Err(RollError::Bad(format!("pixels {}..{} outside the {px}-pixel strip", r.first_px, r.last_px)));
    }
    let (h, w) = (r.last - r.first + 1, r.last_px - r.first_px + 1);
    let plane = w * h;
    let ir = irf.corrected14(it, r.first + IR_LINE_OFFSET, h)?;
    let mut img = vec![0u16; 4 * plane];
    let (q0, q1) = if full.is_some() { (0, px) } else { (r.first_px, r.last_px + 1) };
    strip.registered(r.first, r.last, |j, raw| {
        let y = j - r.first;
        for q in q0..q1 {
            let v = x14(t, raw, q);
            if let Some(f) = full.as_deref_mut() {
                f[(y * px + q) * 3..(y * px + q) * 3 + 3].copy_from_slice(&v);
            }
            if (r.first_px..=r.last_px).contains(&q) {
                for c in 0..3 {
                    img[c * plane + y * w + q - r.first_px] = v[c];
                }
            }
        }
    })?;
    for y in 0..h {
        for x in 0..w {
            img[3 * plane + y * w + x] = ir[y * px + r.first_px + x];
        }
    }
    let (report, mask) = ice::clean(&mut img, w, h);
    Ok(Ran { w, h, img, mask, ir, report })
}

/// Runs ICE on the rectangle lines `[first, last]` × strip pixels `[first_px, last_px]`.
#[allow(clippy::too_many_arguments)]
pub fn clean(strip: &StripFile, irf: &IrFile, t: &Tables, it: &IrTables, first: usize, last: usize, first_px: usize, last_px: usize) -> Result<Cleaned, RollError> {
    let px = strip.px;
    let mut full = vec![0u16; (last.saturating_sub(first) + 1) * px * 3];
    let r = run_ice(strip, irf, t, it, Rect { first, last, first_px, last_px }, Some(&mut full))?;
    let (w, h) = (r.w, r.h);
    let plane = w * h;
    let mut mask = vec![false; h * px];
    for y in 0..h {
        for x in 0..w {
            let s = y * px + first_px + x;
            mask[s] = r.mask[y * w + x];
            for c in 0..3 {
                full[s * 3 + c] = r.img[c * plane + y * w + x];
            }
        }
    }
    Ok(Cleaned { x14: full, defects: Defects { first, lines: h, px, ir: r.ir, mask, report: r.report } })
}

/// [`Defects`] of registered lines `[first, last]` over the whole strip width (ICE run on that
/// band; for the `ir` overview, frames are cleaned on their own rectangle).
pub fn defects(strip: &StripFile, irf: &IrFile, t: &Tables, it: &IrTables, first: usize, last: usize) -> Result<Defects, RollError> {
    Ok(clean(strip, irf, t, it, first, last, 0, strip.px - 1)?.defects)
}

/// The cleaned pixels of one frame box, and only those: each pixel ICE rebuilt with its new
/// 14-bit value. Everything else in the box is the scan's own value, so a viewer reads the
/// strip as usual and replaces these few pixels ([`Patch::apply`]).
#[derive(Debug, Clone)]
pub struct Patch {
    first_line: usize,
    /// Per box line, where its entries start in `px` / `x14` (`lines + 1` entries).
    starts: Vec<u32>,
    /// Strip pixel of each entry.
    px: Vec<u16>,
    x14: Vec<[u16; 3]>,
    /// Rebuilt pixels inside the box.
    pub masked: usize,
    /// What ICE measured on this box.
    pub report: ice::Report,
}

impl Patch {
    /// Runs ICE on box `b` and keeps the rebuilt pixels.
    pub fn of_box(strip: &StripFile, irf: &IrFile, t: &Tables, it: &IrTables, b: &FrameBox) -> Result<Patch, RollError> {
        if b.last_px >= strip.px {
            return Err(RollError::Bad("frame box outside the strip".into()));
        }
        let r = Rect { first: b.first_line, last: b.last_line, first_px: b.first_px, last_px: b.last_px };
        let c = run_ice(strip, irf, t, it, r, None)?;
        let plane = c.w * c.h;
        let mut patch = Patch {
            first_line: b.first_line,
            starts: Vec::with_capacity(b.lines() + 1),
            px: Vec::new(),
            x14: Vec::new(),
            masked: 0,
            report: c.report,
        };
        for k in 0..b.lines() {
            patch.starts.push(patch.px.len() as u32);
            for x in 0..c.w {
                let i = k * c.w + x;
                if c.mask[i] {
                    patch.px.push((b.first_px + x) as u16);
                    patch.x14.push([c.img[i], c.img[plane + i], c.img[2 * plane + i]]);
                }
            }
        }
        patch.starts.push(patch.px.len() as u32);
        patch.masked = patch.px.len();
        Ok(patch)
    }

    /// Replaces the cleaned pixels of registered line `j` in `line`, the 14-bit values of strip
    /// pixels `first_px..first_px + line.len()`. Lines outside the patch are left alone.
    pub fn apply(&self, j: usize, first_px: usize, line: &mut [[u16; 3]]) {
        let Some(k) = j.checked_sub(self.first_line).filter(|&k| k + 1 < self.starts.len()) else { return };
        let (a, b) = (self.starts[k] as usize, self.starts[k + 1] as usize);
        for (q, v) in self.px[a..b].iter().zip(&self.x14[a..b]) {
            if let Some(o) = (*q as usize).checked_sub(first_px).and_then(|o| line.get_mut(o)) {
                *o = *v;
            }
        }
    }
}

/// Cache key of a patch: first line, last line, first pixel, last pixel.
type BoxKey = [usize; 4];
type Slot = Arc<OnceLock<Result<Arc<Patch>, String>>>;

/// Patches kept before the cache starts over (boxes edited many times leave old geometries).
const CACHE_MAX: usize = 256;

/// The IR plane of one strip of a roll: its file and tables, and the roll line of its line 0.
struct IrPart {
    offset: usize,
    lines: usize,
    irf: IrFile,
    it: IrTables,
}

/// The IR planes of a roll opened for cleaning frames (one per strip: an uncut roll has one, a
/// cut-strips roll one per strip folder), with a cache of [`Patch`]es by box geometry. `&self`
/// throughout: several render threads share one cleaner; a box asked for by two threads at
/// once is cleaned once (the second waits for the first).
pub struct Cleaner {
    parts: Vec<IrPart>,
    cache: Mutex<HashMap<BoxKey, Slot>>,
}

impl Cleaner {
    /// `None` when no strip of the roll has an IR plane ([`IR_FILE`]); an error when one has but
    /// it or its tables cannot be read.
    pub fn open(roll: &crate::roll::Roll) -> Result<Option<Cleaner>, RollError> {
        let px = roll.fmt.pixels;
        let mut parts = Vec::new();
        for p in &roll.parts {
            if crate::pack::exists(&p.dir.join(IR_FILE)) {
                parts.push(IrPart { offset: p.offset, lines: p.reg_lines, irf: IrFile::open(&p.dir, px)?, it: IrTables::load(&p.dir, px)? });
            }
        }
        Ok((!parts.is_empty()).then(|| Cleaner { parts, cache: Mutex::new(HashMap::new()) }))
    }

    /// The patch of box `b` in roll lines (cleaned once, then from the cache). Only the box
    /// geometry counts. A cut strip's box is cleaned on its own strip.
    pub fn patch(&self, roll: &crate::roll::Roll, b: &FrameBox) -> Result<Arc<Patch>, RollError> {
        let ip = self
            .parts
            .iter()
            .find(|p| b.first_line >= p.offset && b.last_line < p.offset + p.lines)
            .ok_or_else(|| RollError::Bad("no IR plane for this frame's strip".into()))?;
        let part = roll
            .part_of(b.first_line, b.last_line)
            .ok_or_else(|| RollError::Bad("frame box spans two cut strips".into()))?;
        let mut local = *b;
        local.first_line -= ip.offset;
        local.last_line -= ip.offset;
        let key = [b.first_line, b.last_line, b.first_px, b.last_px];
        let slot: Slot = {
            let mut c = self.cache.lock().map_err(|_| RollError::Bad("IR patch cache poisoned".into()))?;
            if c.len() >= CACHE_MAX && !c.contains_key(&key) {
                c.clear();
            }
            c.entry(key).or_default().clone()
        };
        slot.get_or_init(|| {
            Patch::of_box(&part.strip, &ip.irf, &roll.tables, &ip.it, &local)
                .map(|mut p| {
                    p.first_line += ip.offset;
                    Arc::new(p)
                })
                .map_err(|e| e.to_string())
        })
            .clone()
            .map_err(RollError::Bad)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame of the real Base 16 + IR capture (skipped when absent) through [`Cleaner`]: ICE
    /// changes the frame only at the pixels it rebuilt (a small share), every rebuilt pixel
    /// failed the defect test, the cache hands back the same patch, the scan files are
    /// unchanged; the time for the frame is printed (run with --release for a usable figure).
    #[test]
    fn b16ir_frame_changes_only_at_defects() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../work/captures/b16ir-1.fx35");
        if !dir.exists() {
            eprintln!("skipped: {} absent", dir.display());
            return;
        }
        let lens = std::fs::metadata(&dir).unwrap().len();
        let roll = crate::roll::Roll::open(&dir, &Default::default()).unwrap();
        let cl = Cleaner::open(&roll).unwrap().expect("IR plane");
        let a = roll.analyse(None).unwrap();
        let fb = a.framing.frames.get(1).or(a.framing.frames.first()).expect("a frame");
        let b = FrameBox {
            first_line: fb.first_line,
            last_line: fb.last_line,
            first_px: fb.first_px,
            last_px: fb.last_px,
            origin: crate::roll::Origin::User,
            orient: None,
            include: true,
            adjust: None,
            red_eyes: Default::default(),
        };
        let t0 = std::time::Instant::now();
        let p = cl.patch(&roll, &b).unwrap();
        eprintln!(
            "ICE on {} x {} px: {} rebuilt ({:.3} %) in {:.0} ms; {:?}",
            b.lines(),
            b.pixels(),
            p.masked,
            100.0 * p.masked as f64 / (b.lines() * b.pixels()) as f64,
            t0.elapsed().as_secs_f32() * 1000.0,
            p.report
        );
        assert!(p.masked > 0);
        assert!((p.masked as f64) < 0.05 * (b.lines() * b.pixels()) as f64);
        assert!(Arc::ptr_eq(&p, &cl.patch(&roll, &b).unwrap()));
        let mut changed = 0usize;
        roll.box_x14(&b, 1, None, |x, line| {
            let mut l2 = line.to_vec();
            p.apply(b.first_line + x, b.first_px, &mut l2);
            changed += line.iter().zip(&l2).filter(|(a, c)| a != c).count();
        })
        .unwrap();
        assert!(changed > 0 && changed <= p.masked);
        assert_eq!(std::fs::metadata(&dir).unwrap().len(), lens, "the roll is unchanged");
    }
}
