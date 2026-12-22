//! A packed roll opened for viewing: the mode, tables and matrix, one analysis pass (framing,
//! display fit, a decimated overview of the strips) and frame images at a chosen decimation.
//! Nothing here holds a strip in memory: its plane is read in chunks, positionally.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::edits::{Directions, FrameBox, Orient};
use super::{RollError, SAMPLE_LINE_STEP, StripFile, load_matrix, load_tables, mode_of, read_meta, x14};
use crate::adjust::Adjust;
use crate::colour::{NegMatrix, Path as ColourPath, Render};
use crate::frames::{self as fr, Format, Framing, Statistic};
use crate::ir::Patch;
use crate::render::Image12;
use crate::session::mode::Mode;
use crate::session::scan::{Tables, display_lut8};

/// Where to look when the roll itself keeps no tables / matrix (see
/// [`load_tables`] / [`load_matrix`]).
#[derive(Default, Clone)]
pub struct OpenOpts {
    pub tables: Option<PathBuf>,
    pub eeprom: Option<PathBuf>,
    /// Picture format(s) to frame with (default: auto, docs/design/frame-geometry.md §1).
    pub format: fr::Choice,
    /// Keep the scan's correction as it is: no even-light step across the line
    /// ([`crate::flat`], docs/design/frame-geometry.md §3).
    pub no_flatten: bool,
}

/// How [`Roll::tables_src`] starts when the roll kept no correction tables.
pub const NO_TABLES: &str = "no tables kept";

/// A packed roll opened for offline work.
pub struct Roll {
    pub dir: PathBuf,
    pub mode: Mode,
    /// Where the mode came from (a note for display).
    pub mode_src: String,
    pub fmt: Format,
    pub tables: Tables,
    pub tables_src: String,
    /// The even-light step across the line ([`crate::flat`]): `None` when off, not colour
    /// negative, or without enough clear film base. Applied to the plain rendering only
    /// ([`Roll::frame_x`], the overview), never to TLB's 12-bit output that the Kodak-style
    /// rendering starts from ([`Roll::box_x14`] stays the scan's own correction).
    pub flat: Option<crate::flat::Flat>,
    /// Picture format(s) the roll is framed with.
    pub format: fr::Choice,
    pub matrix: NegMatrix,
    pub matrix_src: String,
    /// Registered lines (the strip's lines less the colour stagger at its end). A cut-strips
    /// roll: all strips' registered lines, joined in film order ([`Roll::parts`]).
    pub reg_lines: usize,
    /// The strips in join order (one for an uncut roll): film order by their DX numbers
    /// ([`strip_order`]), else feed order. Line numbers of the roll (frame boxes, the overview)
    /// run through the parts one after another; a frame box lies inside one part.
    pub parts: Vec<Part>,
    /// Which way the roll and each strip were read (from the DX numbers).
    pub dirs: Directions,
}

/// One strip of a roll in the roll's line numbering.
pub struct Part {
    pub dir: PathBuf,
    pub strip: StripFile,
    /// The strip's scan.toml, parsed once when the roll is opened (`None`: unreadable; only
    /// possible for a strip other than the first fed, which then has no DX numbers).
    pub meta: Option<crate::meta::ScanMeta>,
    /// The roll line of this strip's registered line 0.
    pub offset: usize,
    /// Registered lines of the strip used by the roll (a cut strip: rounded down to whole
    /// framing lines, so the overview columns of the strips join without a gap).
    pub reg_lines: usize,
    /// Our decode of the strip's raw DX sensor trace, made once when first needed.
    ours: OnceLock<Result<Option<crate::dxsoft::Decoding>, String>>,
    /// [`Self::film_code`], worked out once.
    code: OnceLock<(Option<(i16, i16)>, String)>,
}

impl Part {
    /// Our decode of the raw sensor trace. Needed only when the scanner's own reader read no
    /// numbers or no film code; [`Roll::open`] asks for the numbers, so it runs there.
    fn ours(&self) -> &Result<Option<crate::dxsoft::Decoding>, String> {
        self.ours.get_or_init(|| crate::dxsoft::search_dir(&self.dir))
    }

    /// The strip's DX frame numbers in its own line numbering: from the scanner's reader
    /// ([`crate::dxframes::for_meta`]), else from our decoder ([`crate::dxframes::from_ours`]).
    pub fn dx_numbers(&self, fmt: &Format) -> Option<Vec<crate::dxframes::Entry>> {
        self.dx_numbers_src(fmt).map(|n| n.0)
    }

    /// [`Self::dx_numbers`] and whether they come from our decoder.
    pub fn dx_numbers_src(&self, fmt: &Format) -> Option<(Vec<crate::dxframes::Entry>, bool)> {
        let m = self.meta.as_ref()?;
        if let Some(l) = crate::dxframes::for_meta(m, fmt, self.reg_lines) {
            return Some((l, false));
        }
        let d = self.ours().as_ref().ok()?.as_ref()?;
        crate::dxframes::from_ours(m, &d.codes(), fmt, self.reg_lines).map(|l| (l, true))
    }

    /// The strip's film code and where it came from ([`crate::dxsoft::scan_film_code`]).
    pub fn film_code(&self) -> (Option<(i16, i16)>, String) {
        self.code.get_or_init(|| crate::dxsoft::scan_film_code(&self.dir, self.meta.as_ref(), || self.ours())).clone()
    }
}

/// The strip decimated for display: one column per framing line (`bin` strip lines), one row per
/// `bin` pixels, mean 14-bit corrected values, column-major (`(col * rows + row) * 3 + c`).
pub struct Overview {
    pub bin: usize,
    pub cols: usize,
    pub rows: usize,
    pub x14: Vec<u16>,
}

/// What one pass over the strip gives.
pub struct Analysis {
    pub framing: Framing,
    /// The roll's main picture format ([`fr::find_layout`]; a cut-strips roll: the first
    /// strip's) and the format of each frame of `framing`.
    pub kind: fr::Kind,
    pub kinds: Vec<fr::Kind>,
    /// Picture runs of nominal length per format tried ([`fr::Layout::nominal`]; a cut-strips
    /// roll: the first strip's).
    pub nominal: Vec<(fr::Kind, usize)>,
    pub render: Render,
    pub overview: Overview,
}

/// What one pass over one strip gives (before the display fit, which is made over all strips).
struct PartScan {
    layout: fr::Layout,
    overview: Overview,
    samples: Vec<[u16; 3]>,
}

/// A decoded 8-bit RGB image, rows top to bottom.
#[derive(Clone)]
pub struct Rgb8 {
    pub w: usize,
    pub h: usize,
    pub rgb: Vec<u8>,
}

impl Roll {
    /// Open a packed roll (`.fx35`, [`crate::pack`]; the parts' `dir` are virtual paths inside
    /// the archive): an uncut roll (strip.raw at the archive's root) or a cut-strips roll (its
    /// roll.toml, [`super::strip_dirs`]: the strips joined in film order by their DX frame
    /// numbers, [`strip_order`], else feed order; the mode, tables and matrix of the first strip
    /// fed, which all strips of one scan share).
    pub fn open(top: &Path, o: &OpenOpts) -> Result<Roll, RollError> {
        Self::open_dirs(top, super::strip_dirs(top)?, o)
    }

    /// One strip opened as a roll of its own: `dir` is an uncut packed roll (`X.fx35`) or a
    /// strip inside a cut-strips roll (`X.fx35/strip_NN`).
    pub fn open_strip(dir: &Path, o: &OpenOpts) -> Result<Roll, RollError> {
        Self::open_dirs(dir, vec![dir.to_path_buf()], o)
    }

    fn open_dirs(top: &Path, dirs: Vec<PathBuf>, o: &OpenOpts) -> Result<Roll, RollError> {
        let dir = dirs[0].as_path();
        // Each strip's scan.toml is parsed once, here: the first strip fed must have one (the
        // roll's mode); another strip without a readable one only has no DX numbers.
        let first_meta = read_meta(dir)?;
        let (mode, mode_src) = mode_of(dir, &first_meta)?;
        let fmt = mode.res.format();
        let path = ColourPath::of(mode.film);
        let (matrix, matrix_src) = match load_matrix(dir, o.eeprom.as_deref()) {
            Ok(m) => m,
            Err(_) if path == ColourPath::Slide => (NegMatrix::ZERO, "no matrix (positive film)".into()),
            Err(e) => return Err(e),
        };
        let stagger = fmt.decimation;
        let mut parts = Vec::new();
        let mut reg_lines = 0;
        let mut first_meta = Some(first_meta);
        for d in &dirs {
            let meta = first_meta.take().or_else(|| crate::meta::ScanMeta::read_dir(d).ok());
            let s = StripFile::open(d, fmt.pixels, stagger)?;
            if s.lines <= 2 * stagger + fmt.decimation {
                if dirs.len() > 1 {
                    // A cut strip too short to frame adds nothing to the roll.
                    continue;
                }
                return Err(RollError::Bad(format!("{}: strip too short ({} lines)", d.display(), s.lines)));
            }
            let r = s.lines - 2 * stagger;
            // An uncut roll keeps every registered line, as before cut strips.
            let r = if dirs.len() > 1 { r / fmt.decimation * fmt.decimation } else { r };
            parts.push(Part {
                dir: d.clone(),
                strip: s,
                meta,
                offset: reg_lines,
                reg_lines: r,
                ours: OnceLock::new(),
                code: OnceLock::new(),
            });
            reg_lines += r;
        }
        if parts.is_empty() {
            return Err(RollError::Bad(format!("{}: every strip is too short", top.display())));
        }
        // Each strip's DX numbers: (median value, read backward). Cut strips are joined in film
        // order, whatever order and way round they were fed.
        let keys: Vec<Option<(i32, bool)>> = parts
            .iter()
            .map(|p| {
                let l = p.dx_numbers(&fmt)?;
                let mut v: Vec<i32> = l.iter().map(|e| e.value).collect();
                v.sort_unstable();
                (!v.is_empty()).then(|| (v[v.len() / 2], crate::dxframes::descending(&l)))
            })
            .collect();
        let (order, backward) = strip_order(&keys);
        let against: Vec<bool> = keys.iter().map(|k| k.is_some_and(|k| k.1 != backward)).collect();
        let mut old: Vec<Option<Part>> = parts.into_iter().map(Some).collect();
        let mut dirs = Directions { backward, against: Vec::new() };
        let mut parts = Vec::new();
        let mut at = 0;
        for i in order {
            let Some(mut p) = old[i].take() else { continue };
            p.offset = at;
            at += p.reg_lines;
            if against[i] {
                dirs.against.push((p.offset, at));
            }
            parts.push(p);
        }
        let (tables, tables_src) = match load_tables(dir, o.tables.as_deref(), fmt.pixels)? {
            Some(t) => t,
            // The first strip fed: its film-base levels stand in for missing tables.
            None => {
                let levels = match parts.iter().find(|p| p.dir == dir) {
                    Some(p) => p.strip.base_levels()?,
                    None => StripFile::open(dir, fmt.pixels, stagger)?.base_levels()?,
                };
                (
                    fr::base_tables(&levels),
                    format!(
                        "{NO_TABLES}: gains from each pixel's film base (99.5th percentile) to {}, no dark subtraction",
                        fr::BASE_TARGET
                    ),
                )
            }
        };
        // Even light across the line, measured on the first strip's film base.
        let flat = if o.no_flatten || mode.film.framing() != fr::Film::Negative {
            None
        } else {
            crate::flat::estimate(&parts[0].strip, &tables, parts[0].reg_lines)?
        };
        Ok(Roll {
            dir: top.to_path_buf(),
            mode,
            mode_src,
            fmt,
            tables,
            tables_src,
            flat,
            format: o.format,
            matrix,
            matrix_src,
            reg_lines,
            parts,
            dirs,
        })
    }

    /// The roll's DX index list (`crate::dxframes`): each strip's own list
    /// ([`Part::dx_numbers`]), moved to the roll's line numbers and joined in join order; `None` when no strip has one.
    /// The numbers are the film's own, so they carry across the strips.
    pub fn dx_list(&self) -> Option<Vec<crate::dxframes::Entry>> {
        let mut all = Vec::new();
        for p in &self.parts {
            if let Some(n) = p.dx_numbers(&self.fmt) {
                all.extend(n.into_iter().map(|mut e| {
                    e.line += p.offset as i64;
                    e
                }));
            }
        }
        (!all.is_empty()).then_some(all)
    }

    /// The part holding roll lines `first..=last`, or `None` if they are not inside one strip.
    pub fn part_of(&self, first: usize, last: usize) -> Option<&Part> {
        self.parts
            .iter()
            .find(|p| first >= p.offset && last < p.offset + p.reg_lines)
    }

    /// One pass over the registered strip: the framing (as `frames`), the display fit (as
    /// `frames`: every 8th line, every 4th pixel) and the overview. Runs on several threads;
    /// `progress` (if given) counts finished lines. A cut-strips roll: each strip framed on its
    /// own (as TLB frames each strip buffer), the frames and runs moved to the roll's line
    /// numbers, one display fit over all strips, the overviews joined.
    pub fn analyse(&self, progress: Option<&AtomicUsize>) -> Result<Analysis, RollError> {
        let bin = self.fmt.decimation;
        let mut joined: Option<PartScan> = None;
        for p in &self.parts {
            let mut a = self.scan_part(&p.strip, p.reg_lines, progress)?;
            for f in &mut a.layout.framing.frames {
                f.first_line += p.offset;
                f.last_line += p.offset;
            }
            for r in &mut a.layout.framing.runs {
                r.0 += p.offset / bin;
            }
            match joined.as_mut() {
                None => joined = Some(a),
                Some(j) => {
                    j.layout.framing.frames.extend(a.layout.framing.frames);
                    j.layout.kinds.extend(a.layout.kinds);
                    j.layout.framing.runs.extend(a.layout.framing.runs);
                    j.overview.cols += a.overview.cols;
                    j.overview.x14.extend(a.overview.x14);
                    j.samples.extend(a.samples);
                }
            }
        }
        let j = joined.ok_or_else(|| RollError::Bad("no strips".into()))?;
        Ok(Analysis {
            render: Render::fit(ColourPath::of(self.mode.film), self.matrix, &j.samples),
            framing: j.layout.framing,
            kind: j.layout.kind,
            kinds: j.layout.kinds,
            nominal: j.layout.nominal,
            overview: j.overview,
        })
    }

    /// [`Self::analyse`] of one strip, with its display-fit samples.
    fn scan_part(&self, strip: &StripFile, reg_lines: usize, progress: Option<&AtomicUsize>) -> Result<PartScan, RollError> {
        let bin = self.fmt.decimation;
        let total_cols = reg_lines / bin;
        let threads = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(1, 8).min(total_cols.max(1));
        // Column ranges per thread; the last one also reads the tail lines (they feed the samples).
        let per = total_cols.div_ceil(threads);
        let parts: Vec<Result<Chunk, RollError>> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..threads)
                .map(|t| {
                    let (c0, c1) = ((t * per).min(total_cols), ((t + 1) * per).min(total_cols));
                    let end = if c1 == total_cols && c0 < c1 { reg_lines } else { c1 * bin };
                    s.spawn(move || self.part(strip, c0, c1, end, progress))
                })
                .collect();
            hs.into_iter()
                .map(|h| h.join().unwrap_or_else(|_| Err(RollError::Bad("analysis thread panicked".into()))))
                .collect()
        });
        let rows = self.fmt.pixels / bin;
        let mut stat = Vec::new();
        let mut samples = Vec::new();
        let mut x = Vec::with_capacity(total_cols * rows * 3);
        for p in parts {
            let p = p?;
            stat.extend(p.stat);
            samples.extend(p.samples);
            x.extend(p.cells);
        }
        Ok(PartScan {
            layout: fr::find_layout(&stat, reg_lines, &self.fmt, self.format),
            overview: Overview {
                bin,
                cols: total_cols,
                rows,
                x14: x,
            },
            samples,
        })
    }

    /// Framing columns `c0..c1` of `strip` (and, up to line `end`, the sample lines).
    fn part(&self, strip: &StripFile, c0: usize, c1: usize, end: usize, progress: Option<&AtomicUsize>) -> Result<Chunk, RollError> {
        let (px, bin) = (self.fmt.pixels, self.fmt.decimation);
        let rows = px / bin;
        let t = &self.tables;
        let mut stat = Statistic::new(self.mode.film.framing(), bin);
        let mut samples: Vec<[u16; 3]> = Vec::new();
        let mut cells = vec![0u16; (c1 - c0) * rows * 3];
        let mut acc = vec![0u32; rows * 3];
        let (mut nacc, mut col) = (0u32, c0);
        let mut line16 = vec![0u16; px * 3];
        let (first, last) = (c0 * bin, end);
        if first >= last {
            return Ok(Chunk { stat: vec![], samples, cells });
        }
        let mut done = 0usize;
        strip.registered(first, last - 1, |j, raw| {
            t.correct_line(raw, &mut line16);
            if j < c1 * bin {
                stat.push(&line16);
                // Two lines per framing line feed the overview (offsets 0 and 4).
                if (j % bin) % 4 == 0 {
                    for p in 0..px {
                        // The overview is the plain rendering: with the even-light step.
                        let v = self.flat.as_ref().map_or_else(|| x14(t, raw, p), |f| f.x14(p, x14(t, raw, p)));
                        let a = &mut acc[(p / bin) * 3..(p / bin) * 3 + 3];
                        for c in 0..3 {
                            a[c] += v[c] as u32;
                        }
                    }
                    nacc += 1;
                }
                if j % bin == bin - 1 {
                    let o = (col - c0) * rows * 3;
                    for (i, a) in acc.iter_mut().enumerate() {
                        cells[o + i] = (*a / (nacc.max(1) * bin as u32)) as u16;
                        *a = 0;
                    }
                    nacc = 0;
                    col += 1;
                }
            }
            if j % SAMPLE_LINE_STEP == 0 {
                samples.extend((0..px).step_by(4).map(|p| x14(t, raw, p)));
            }
            done += 1;
            if done % 512 == 0
                && let Some(g) = progress
            {
                g.fetch_add(512, Ordering::Relaxed);
            }
        })?;
        Ok(Chunk {
            stat: stat.finish(),
            samples,
            cells,
        })
    }

    /// The frame inside `b` as 8-bit display RGB, at 1/`scale` size (point-sampled along the
    /// film, averaged over `scale` pixels across it), turned by `orient`. Film travel runs along
    /// the width before turning.
    /// With `patch` (IR cleaning, [`crate::ir::Patch`]) its pixels replace the scanned ones;
    /// the user's adjustments `adj` ([`crate::adjust`]) go on the display values, their noise
    /// reduction for film of `iso` (`None`: not known) before them ([`super::denoise`]).
    #[allow(clippy::too_many_arguments)]
    pub fn frame_rgb8(&self, b: &FrameBox, render: &Render, scale: usize, orient: Orient, patch: Option<&Patch>, adj: &Adjust, iso: Option<u32>) -> Result<Rgb8, RollError> {
        let scale = scale.max(1);
        let (w, h, x) = self.frame_x_denoised(b, render, scale, patch, adj, iso)?;
        Ok(x_to_rgb8(render, b, w, h, x, orient, adj, scale))
    }

    /// The display values of the frame as 16 bits (what the `frames` TIFFs hold), full size, not
    /// turned; with `patch` IR-cleaned, with the adjustments `adj` (`iso`: the film's speed).
    pub fn frame16(&self, b: &FrameBox, render: &Render, patch: Option<&Patch>, adj: &Adjust, iso: Option<u32>) -> Result<(usize, usize, Vec<u16>), RollError> {
        let (w, h, x) = self.frame_x(b, render, 1, patch, adj, iso)?;
        Ok((w, h, x.iter().map(|v| (v * 65535.0).round() as u16).collect()))
    }

    /// The frame `b` as TLB's 12-bit output at 1/`scale` size (point-sampled along the film,
    /// averaged over `scale` pixels across it), film travel along the width, pixel 0 at the top:
    /// what the Kodak-style rendering starts from. With `patch` the IR-cleaned pixels replace
    /// the scanned ones.
    pub fn frame12(&self, b: &FrameBox, render: &Render, scale: usize, patch: Option<&Patch>) -> Result<Image12, RollError> {
        self.frame12_by(b, scale, patch, |x| render.tlb.pixel(x))
    }

    /// [`Self::frame12`] with another 14-bit to 12-bit step `f` (the slide path's
    /// [`crate::render::slide::Slide::romm12`]) instead of the colour-negative TLB path.
    pub fn frame12_by(&self, b: &FrameBox, scale: usize, patch: Option<&Patch>, f: impl Fn([u16; 3]) -> [u16; 3]) -> Result<Image12, RollError> {
        let scale = scale.max(1);
        let (fw, fh) = (b.lines(), b.pixels());
        let (w, h) = ((fw / scale).max(1), (fh / scale).max(1));
        let mut data = vec![0u16; w * h * 3];
        self.box_x14(b, scale, patch, |x, line| {
            let x = x / scale;
            if x >= w {
                return;
            }
            for y in 0..h {
                let n = scale.min(fh - y * scale).max(1);
                let mut acc = [0u32; 3];
                for k in 0..n {
                    let o = f(line[y * scale + k]);
                    for c in 0..3 {
                        acc[c] += o[c] as u32;
                    }
                }
                for c in 0..3 {
                    data[(y * w + x) * 3 + c] = (acc[c] / n as u32) as u16;
                }
            }
        })?;
        Ok(Image12 { w, h, data })
    }

    /// The frame's display values 0..=1 (`colour::Render::x`) at 1/`scale` size, interleaved RGB,
    /// film travel along the width (not turned), with the even-light step ([`Roll::flat`]), the
    /// adjustments (`iso`: the film's speed, for the noise reduction) and the red-eye fix
    /// ([`crate::redeye`]) applied.
    pub fn frame_x(&self, b: &FrameBox, render: &Render, scale: usize, patch: Option<&Patch>, adj: &Adjust, iso: Option<u32>) -> Result<(usize, usize, Vec<f32>), RollError> {
        let (w, h, mut data) = self.frame_x_denoised(b, render, scale, patch, adj, iso)?;
        adj.apply_display(&mut data, w, h, render, scale);
        if !crate::redeye::PARKED {
            crate::redeye::fix_x(b, w, h, &mut data);
        }
        Ok((w, h, data))
    }

    /// [`Self::frame_x`] before the adjustments, and on a B&W rendering before its grey step
    /// (`colour::Render::x_rgb`): what the adjustments are applied to (the GUI keeps it for a
    /// frame while its sliders move).
    pub fn frame_x_raw(&self, b: &FrameBox, render: &Render, scale: usize, patch: Option<&Patch>) -> Result<(usize, usize, Vec<f32>), RollError> {
        let scale = scale.max(1);
        let (fw, fh) = (b.lines(), b.pixels());
        let (w, h) = ((fw / scale).max(1), (fh / scale).max(1));
        let mut data = vec![0f32; w * h * 3];
        self.box_x14(b, scale, patch, |x, line| {
            let x = x / scale;
            if x >= w {
                return;
            }
            for y in 0..h {
                let mut acc = [0f32; 3];
                let n = scale.min(fh - y * scale).max(1);
                for k in 0..n {
                    let i = y * scale + k;
                    let v = render.x_rgb(self.flat.as_ref().map_or(line[i], |f| f.x14(b.first_px + i, line[i])));
                    for c in 0..3 {
                        acc[c] += v[c];
                    }
                }
                for c in 0..3 {
                    data[(y * w + x) * 3 + c] = acc[c] / n as f32;
                }
            }
        })?;
        Ok((w, h, data))
    }

    /// Calls `f(x, line)` for registered lines `first_line + x` of box `b`, every `step`-th
    /// line, with `line` the 14-bit corrected values ([`x14`]) of the box's pixels (`first_px`
    /// first); `patch`'s cleaned pixels replace the scanned ones. Every frame image (plain,
    /// 16-bit, Kodak's input) is made from this.
    pub fn box_x14(&self, b: &FrameBox, step: usize, patch: Option<&Patch>, mut f: impl FnMut(usize, &[[u16; 3]])) -> Result<(), RollError> {
        if b.last_line >= self.reg_lines || b.last_px >= self.fmt.pixels || b.last_line < b.first_line || b.last_px < b.first_px {
            return Err(RollError::Bad("frame box outside the strip".into()));
        }
        let t = &self.tables;
        let mut line = vec![[0u16; 3]; b.pixels()];
        // The box's lines read from its strip; a patch is in roll lines (`ir::Cleaner` cleans
        // each box on its own strip's IR plane).
        let p = self
            .part_of(b.first_line, b.last_line)
            .ok_or_else(|| RollError::Bad("frame box spans two cut strips".into()))?;
        let off = p.offset;
        p.strip.registered_step(b.first_line - off, b.last_line - off, step.max(1), |j, raw| {
            for (k, v) in line.iter_mut().enumerate() {
                *v = x14(t, raw, b.first_px + k);
            }
            if let Some(p) = patch {
                p.apply(j + off, b.first_px, &mut line);
            }
            f(j + off - b.first_line, &line);
        })
    }
}

/// A display value 0..=1 as 8-bit display RGB (`session::scan::display_lut8`, built once).
pub fn to8(v: f32) -> u8 {
    static LUT: OnceLock<Vec<u8>> = OnceLock::new();
    LUT.get_or_init(display_lut8)[(v * 4095.0).round().clamp(0.0, 4095.0) as usize]
}

/// Display values `x` (`w` x `h`, interleaved RGB, film travel along the width; from
/// [`Roll::frame_x_raw`] of box `b`) with the adjustments `adj` and `b`'s red-eye fix, to 8-bit
/// display RGB, turned by `orient`.
#[allow(clippy::too_many_arguments)]
pub fn x_to_rgb8(render: &Render, b: &FrameBox, w: usize, h: usize, mut x: Vec<f32>, orient: Orient, adj: &Adjust, scale: usize) -> Rgb8 {
    adj.apply_display(&mut x, w, h, render, scale);
    if !crate::redeye::PARKED {
        crate::redeye::fix_x(b, w, h, &mut x);
    }
    let data: Vec<u8> = x.iter().map(|&v| to8(v)).collect();
    let (w, h, rgb) = orient.apply(&data, w, h);
    Rgb8 { w, h, rgb }
}

struct Chunk {
    stat: Vec<u8>,
    samples: Vec<[u16; 3]>,
    cells: Vec<u16>,
}

/// The order to join a roll's strips in (ours), from each strip's DX frame numbers in feed
/// order: `(median half-frame value, read backward)`, `None` for a strip without DX. Returns
/// the feed indices in join order and whether the roll counts as read backward (most strips with
/// numbers were). Strips are sorted by their numbers, ascending, or descending for a backward
/// roll, so the joined roll reads as one uncut roll fed that way; a strip without numbers stays
/// behind the strip fed before it (the first strip fed: in front of the first with numbers).
/// Without any numbers the feed order stays.
pub fn strip_order(keys: &[Option<(i32, bool)>]) -> (Vec<usize>, bool) {
    let with: Vec<(i32, bool)> = keys.iter().flatten().copied().collect();
    let backward = 2 * with.iter().filter(|x| x.1).count() > with.len();
    let first = with.first().map_or(0, |k| k.0);
    let mut last = None;
    let sk: Vec<i32> = keys
        .iter()
        .map(|k| {
            if let Some(k) = k {
                last = Some(k.0);
            }
            last.unwrap_or(first)
        })
        .collect();
    let mut order: Vec<usize> = (0..keys.len()).collect();
    order.sort_by_key(|&i| (if backward { -sk[i] } else { sk[i] }, i));
    (order, backward)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roll::edits::read_frames;

    /// Cut strips: joined by their DX numbers whatever the feed order and direction, as one roll
    /// fed the way most strips went; a strip without numbers stays behind the one fed before it.
    #[test]
    fn cut_strips_join_in_film_order() {
        // Backward strips fed in film order (2026-12-11_1815): the last strip goes first.
        let back = [Some((2, true)), Some((10, true)), Some((18, true))];
        assert_eq!(strip_order(&back), (vec![2, 1, 0], true));
        // Mixed directions, fed out of order: sorted, the roll forward (2 of 3).
        let mixed = [Some((18, false)), Some((2, true)), Some((10, false))];
        assert_eq!(strip_order(&mixed), (vec![1, 2, 0], false));
        // Strips without DX: behind the strip fed before them; the first fed in front.
        let gaps = [None, Some((18, false)), None, Some((2, false))];
        assert_eq!(strip_order(&gaps), (vec![3, 0, 1, 2], false));
        // No DX at all: feed order.
        assert_eq!(strip_order(&[None, None]), (vec![0, 1], false));
    }

    /// The first real cut-strips roll (10 strips, each read backward, fed in film order; skipped
    /// when absent): shown in film order from the leader, and dust removal works on a cut strip.
    #[test]
    fn real_cut_strip_roll_opens_in_film_order() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../work/captures/rolls/2026-12-11_1815.fx35");
        if !dir.exists() {
            eprintln!("skipped: no stored roll");
            return;
        }
        let roll = Roll::open(&dir, &OpenOpts::default()).unwrap();
        assert!(roll.parts[0].dir.ends_with("strip_10"));
        let a = roll.analyse(None).unwrap();
        let spans: Vec<(usize, usize)> = a.framing.frames.iter().map(|f| (f.first_line, f.last_line)).collect();
        let n = crate::dxframes::naming(roll.dx_list().as_deref(), &spans);
        let boxes = crate::roll::edits::Edits::from_framing(&a.framing).boxes;
        let order = crate::roll::edits::Order::Film.apply(&boxes, &roll.dirs);
        let shown: Vec<String> = order.iter().map(|&i| n.labels[i].clone().unwrap_or_default()).collect();
        // As printed on the film edge (flatbed check of the first strip: X, 00, 0 after the leader).
        assert_eq!(shown[..6], ["XX", "X", "00", "0", "1", "2"]);
        assert_eq!(shown.last().map(String::as_str), Some("35"));
        assert_eq!(roll.dirs, Directions { backward: true, against: vec![] });
        let cl = crate::ir::Cleaner::open(&roll).unwrap().expect("IR planes");
        let b = boxes[order[5]];
        assert!(cl.patch(&roll, &b).unwrap().masked > 0);
    }

    /// On a stored scan the framing equals the `frames` command's frames.toml (skipped where the
    /// capture is not present); a frame comes out at the scaled size.
    #[test]
    fn framing_equals_frames_toml_on_a_stored_scan() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../work/captures/scan5.fx35");
        let Some(want) = read_frames(&dir) else {
            eprintln!("skipped: no stored scan");
            return;
        };
        let roll = Roll::open(&dir, &OpenOpts::default()).unwrap();
        let a = roll.analyse(None).unwrap();
        let got: Vec<_> = a.framing.frames.iter().map(|f| (f.first_line, f.last_line, f.first_px, f.last_px)).collect();
        let want: Vec<_> = want.iter().map(|f| (f.first_line, f.last_line, f.first_px, f.last_px)).collect();
        assert_eq!(got, want);
        assert_eq!(a.overview.cols, roll.reg_lines / 8);
        let b = crate::roll::edits::Edits::from_framing(&a.framing).boxes[2];
        let img = roll.frame_rgb8(&b, &a.render, 8, Orient { quarter_turns: 1, mirror: false }, None, &Adjust::NONE, None).unwrap();
        assert_eq!((img.w, img.h), (250, 375));
        assert_eq!(img.rgb.len(), 250 * 375 * 3);
    }
}
