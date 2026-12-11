//! A scan directory opened for viewing: the mode, tables and matrix, one analysis pass (framing,
//! display fit, a decimated overview of the strip) and frame images at a chosen decimation.
//! Nothing here holds the strip in memory: `strip.raw` is read in chunks, positionally.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use super::edits::{FrameBox, Orient};
use super::{RollError, SAMPLE_LINE_STEP, StripFile, load_matrix, load_tables, read_mode, x14};
use crate::adjust::Adjust;
use crate::colour::{NegMatrix, Path as ColourPath, Render};
use crate::frames::{self as fr, Format, Framing, Statistic};
use crate::ir::Patch;
use crate::session::mode::Mode;
use crate::session::scan::{Tables, correct, display_lut8};

/// Where to look when the scan directory itself keeps no tables / matrix (see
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

/// A scan directory opened for offline work.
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
    pub strip: StripFile,
    /// Registered lines (the strip's lines less the colour stagger at its end). A cut-strips
    /// roll: all strips' registered lines, joined in feed order ([`Roll::parts`]).
    pub reg_lines: usize,
    /// The strips in feed order (one for an uncut roll, whose part is `strip` itself). Line
    /// numbers of the roll (frame boxes, the overview) run through the parts one after another;
    /// a frame box lies inside one part.
    pub parts: Vec<Part>,
}

/// One strip of a roll in the roll's line numbering.
pub struct Part {
    pub dir: PathBuf,
    pub strip: StripFile,
    /// The roll line of this strip's registered line 0.
    pub offset: usize,
    /// Registered lines of the strip used by the roll (a cut strip: rounded down to whole
    /// framing lines, so the overview columns of the strips join without a gap).
    pub reg_lines: usize,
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
    pub render: Render,
    pub overview: Overview,
}

/// A decoded 8-bit RGB image, rows top to bottom.
pub struct Rgb8 {
    pub w: usize,
    pub h: usize,
    pub rgb: Vec<u8>,
}

impl Roll {
    /// Open a scan folder: an uncut roll (strip.raw in `dir`) or a cut-strips roll (`dir`'s
    /// roll.txt, [`super::strip_dirs`]: the strips joined in feed order, or by their DX frame
    /// numbers when every strip has some ([`strip_order`]); the mode, tables and matrix of the
    /// first strip fed, which all strips of one scan share).
    pub fn open(top: &Path, o: &OpenOpts) -> Result<Roll, RollError> {
        let dirs = super::strip_dirs(top)?;
        let dir = dirs[0].as_path();
        let (mode, mode_src) = read_mode(dir)?;
        let fmt = mode.res.format();
        let path = ColourPath::of(mode.film);
        let (matrix, matrix_src) = match load_matrix(dir, o.eeprom.as_deref()) {
            Ok(m) => m,
            Err(_) if path == ColourPath::Slide => (NegMatrix::ZERO, "no matrix (positive film)".into()),
            Err(e) => return Err(e),
        };
        let stagger = fmt.decimation;
        let strip = StripFile::open(dir, fmt.pixels, stagger)?;
        let mut parts = Vec::new();
        let mut reg_lines = 0;
        for d in &dirs {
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
                offset: reg_lines,
                reg_lines: r,
            });
            reg_lines += r;
        }
        if parts.is_empty() {
            return Err(RollError::Bad(format!("{}: every strip is too short", top.display())));
        }
        // Cut strips fed out of film order: joined so the roll reads as one uncut roll would.
        if parts.len() > 1 {
            let keys: Vec<Option<(i32, bool)>> = parts
                .iter()
                .map(|p| {
                    let l = crate::dxframes::for_dir(&p.dir, &fmt, p.reg_lines, &[])?.list;
                    let mut v: Vec<i32> = l.iter().map(|e| e.value).collect();
                    v.sort_unstable();
                    (!v.is_empty()).then(|| (v[v.len() / 2], crate::dxframes::descending(&l)))
                })
                .collect();
            if let Some(order) = strip_order(&keys) {
                let mut old: Vec<Option<Part>> = parts.into_iter().map(Some).collect();
                parts = order.into_iter().filter_map(|i| old[i].take()).collect();
                let mut at = 0;
                for p in &mut parts {
                    p.offset = at;
                    at += p.reg_lines;
                }
            }
        }
        let (tables, tables_src) = match load_tables(dir, o.tables.as_deref(), fmt.pixels)? {
            Some(t) => t,
            None => (
                fr::base_tables(&strip.base_levels()?),
                "no tables kept: gains from each pixel's film base".into(),
            ),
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
            strip,
            reg_lines,
            parts,
        })
    }

    /// The roll's DX index list (`crate::dxframes`): each strip's own list from its folder
    /// (dx.txt, scan.txt), moved to the roll's line numbers and joined in feed order; `None` when
    /// no strip has one. The numbers are the film's own, so they carry across the strips.
    pub fn dx_list(&self) -> Option<Vec<crate::dxframes::Entry>> {
        if self.parts.len() == 1 {
            return crate::dxframes::for_dir(&self.parts[0].dir, &self.fmt, self.reg_lines, &[]).map(|n| n.list);
        }
        let mut all = Vec::new();
        for p in &self.parts {
            if let Some(n) = crate::dxframes::for_dir(&p.dir, &self.fmt, p.reg_lines, &[]) {
                all.extend(n.list.into_iter().map(|mut e| {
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
        if self.parts.len() == 1 {
            return self.analyse_part(&self.strip, self.reg_lines, progress);
        }
        let bin = self.fmt.decimation;
        let mut joined: Option<Analysis> = None;
        let mut samples_all: Vec<[u16; 3]> = Vec::new();
        for p in &self.parts {
            let (a, samples) = self.scan_part(&p.strip, p.reg_lines, progress)?;
            samples_all.extend(samples);
            let mut a = a;
            for f in &mut a.framing.frames {
                f.first_line += p.offset;
                f.last_line += p.offset;
            }
            for r in &mut a.framing.runs {
                r.0 += p.offset / bin;
            }
            match joined.as_mut() {
                None => joined = Some(a),
                Some(j) => {
                    j.framing.frames.extend(a.framing.frames);
                    j.kinds.extend(a.kinds);
                    j.framing.runs.extend(a.framing.runs);
                    j.overview.cols += a.overview.cols;
                    j.overview.x14.extend(a.overview.x14);
                }
            }
        }
        let mut j = joined.ok_or_else(|| RollError::Bad("no strips".into()))?;
        j.render = Render::fit(ColourPath::of(self.mode.film), self.matrix, &samples_all);
        Ok(j)
    }

    fn analyse_part(&self, strip: &StripFile, reg_lines: usize, progress: Option<&AtomicUsize>) -> Result<Analysis, RollError> {
        self.scan_part(strip, reg_lines, progress).map(|(a, _)| a)
    }

    /// [`Self::analyse`] of one strip, with its display-fit samples.
    fn scan_part(&self, strip: &StripFile, reg_lines: usize, progress: Option<&AtomicUsize>) -> Result<(Analysis, Vec<[u16; 3]>), RollError> {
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
        let layout = fr::find_layout(&stat, reg_lines, &self.fmt, self.format);
        let render = Render::fit(ColourPath::of(self.mode.film), self.matrix, &samples);
        Ok((
            Analysis {
                framing: layout.framing,
                kind: layout.kind,
                kinds: layout.kinds,
                render,
                overview: Overview {
                    bin,
                    cols: total_cols,
                    rows,
                    x14: x,
                },
            },
            samples,
        ))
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
            for p in 0..px {
                for c in 0..3 {
                    line16[p * 3 + c] = correct(raw[p * 3 + c], t.dark[c][p], t.bright[c][p]);
                }
            }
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
    /// With `patch` (IR cleaning, [`crate::ir::Patch`]) its pixels replace the scanned ones.
    pub fn frame_rgb8(&self, b: &FrameBox, render: &Render, scale: usize, orient: Orient, patch: Option<&Patch>) -> Result<Rgb8, RollError> {
        self.frame_rgb8_adjusted(b, render, scale, orient, patch, &Adjust::NONE)
    }

    /// [`Self::frame_rgb8`] with the user's adjustments ([`crate::adjust`]) on the display values.
    pub fn frame_rgb8_adjusted(&self, b: &FrameBox, render: &Render, scale: usize, orient: Orient, patch: Option<&Patch>, adj: &Adjust) -> Result<Rgb8, RollError> {
        let scale = scale.max(1);
        let (w, h, x) = self.frame_x(b, render, scale, patch, adj)?;
        let lut = display_lut8();
        let data: Vec<u8> = x.iter().map(|v| lut[(v * 4095.0).round().clamp(0.0, 4095.0) as usize]).collect();
        let (w, h, rgb) = orient.apply(&data, w, h);
        Ok(Rgb8 { w, h, rgb })
    }

    /// The frame's display values 0..=1 (`colour::Render::x`) at 1/`scale` size, interleaved RGB,
    /// film travel along the width (not turned), with the even-light step ([`Roll::flat`]) and
    /// the adjustments applied.
    pub fn frame_x(&self, b: &FrameBox, render: &Render, scale: usize, patch: Option<&Patch>, adj: &Adjust) -> Result<(usize, usize, Vec<f32>), RollError> {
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
                    let v = render.x(self.flat.as_ref().map_or(line[i], |f| f.x14(b.first_px + i, line[i])));
                    for c in 0..3 {
                        acc[c] += v[c];
                    }
                }
                for c in 0..3 {
                    data[(y * w + x) * 3 + c] = acc[c] / n as f32;
                }
            }
        })?;
        adj.apply_display(&mut data, w, h, render, scale);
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
        if self.parts.len() > 1 {
            // A cut strip: the box's lines read from its strip; a patch is in roll lines
            // (`ir::Cleaner` cleans each box on its own strip's IR plane).
            let p = self
                .part_of(b.first_line, b.last_line)
                .ok_or_else(|| RollError::Bad("frame box spans two cut strips".into()))?;
            let off = p.offset;
            return p.strip.registered_step(b.first_line - off, b.last_line - off, step.max(1), |j, raw| {
                for (k, v) in line.iter_mut().enumerate() {
                    *v = x14(t, raw, b.first_px + k);
                }
                if let Some(p) = patch {
                    p.apply(j + off, b.first_px, &mut line);
                }
                f(j + off - b.first_line, &line);
            });
        }
        self.strip.registered_step(b.first_line, b.last_line, step.max(1), |j, raw| {
            for (k, v) in line.iter_mut().enumerate() {
                *v = x14(t, raw, b.first_px + k);
            }
            if let Some(p) = patch {
                p.apply(j, b.first_px, &mut line);
            }
            f(j - b.first_line, &line);
        })
    }
}

struct Chunk {
    stat: Vec<u8>,
    samples: Vec<[u16; 3]>,
    cells: Vec<u16>,
}

/// The order to join cut strips in (ours), from each strip's DX frame numbers in feed order:
/// `(median half-frame value, read backward)`, `None` for a strip without DX. When every strip
/// has numbers, the strips are sorted by them, ascending, or descending when most strips were read
/// backward, so the joined roll reads as one uncut roll fed the same way (and the roll's film
/// order, orientation and overview follow from it as for an uncut roll). `None` keeps the feed
/// order (a strip without numbers cannot be placed, or the order is already right).
pub fn strip_order(keys: &[Option<(i32, bool)>]) -> Option<Vec<usize>> {
    let k: Vec<(i32, bool)> = keys.iter().copied().collect::<Option<_>>()?;
    let backward = 2 * k.iter().filter(|x| x.1).count() > k.len();
    let mut order: Vec<usize> = (0..k.len()).collect();
    order.sort_by_key(|&i| k[i].0);
    if backward {
        order.reverse();
    }
    (order.iter().enumerate().any(|(n, &i)| n != i)).then_some(order)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roll::edits::read_frames_txt;

    /// Cut strips: joined by their DX numbers whatever the feed order, as one roll fed the way most
    /// strips went; feed order kept when a strip has no numbers.
    #[test]
    fn cut_strips_join_in_film_order() {
        // Backward strips fed in film order (2026-12-11_1815): the last strip goes first.
        let back = [Some((2, true)), Some((10, true)), Some((18, true))];
        assert_eq!(strip_order(&back), Some(vec![2, 1, 0]));
        // Forward strips fed in reverse: sorted ascending.
        let fwd = [Some((18, false)), Some((2, false)), Some((10, false))];
        assert_eq!(strip_order(&fwd), Some(vec![1, 2, 0]));
        // Already in order, or a strip without DX: kept as fed.
        assert_eq!(strip_order(&[Some((2, false)), Some((10, false))]), None);
        assert_eq!(strip_order(&[Some((18, false)), None]), None);
    }

    /// The first real cut-strips roll (10 strips, each read backward, fed in film order; skipped
    /// when absent): shown in film order from the leader, and dust removal works on a cut strip.
    #[test]
    fn real_cut_strip_roll_opens_in_film_order() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../work/captures/rolls/2026-12-11_1815");
        if !dir.join("roll.txt").exists() {
            eprintln!("skipped: no stored roll");
            return;
        }
        let roll = Roll::open(&dir, &OpenOpts::default()).unwrap();
        assert!(roll.parts[0].dir.ends_with("strip_10"));
        let a = roll.analyse(None).unwrap();
        let spans: Vec<(usize, usize)> = a.framing.frames.iter().map(|f| (f.first_line, f.last_line)).collect();
        let n = crate::dxframes::naming(roll.dx_list().as_deref(), &spans);
        let shown: Vec<String> = n.order.iter().map(|&i| n.labels[i].clone().unwrap_or_default()).collect();
        assert_eq!(shown[..6], ["XX", "XXA", "XA", "00A", "0A", "1A"]);
        assert_eq!(shown.last().map(String::as_str), Some("34A"));
        let cl = crate::ir::Cleaner::open(&roll).unwrap().expect("IR planes");
        let b = crate::roll::edits::Edits::from_framing(&a.framing).boxes[n.order[5]];
        assert!(cl.patch(&roll, &b).unwrap().masked > 0);
    }

    /// On a stored scan the framing equals the `frames` command's frames.txt (skipped where the
    /// capture is not present); a frame comes out at the scaled size.
    #[test]
    fn framing_equals_frames_txt_on_a_stored_scan() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../work/captures/scan5");
        let Some(want) = read_frames_txt(&dir) else {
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
        let img = roll.frame_rgb8(&b, &a.render, 8, Orient { quarter_turns: 1, mirror: false }, None).unwrap();
        assert_eq!((img.w, img.h), (250, 375));
        assert_eq!(img.rgb.len(), 250 * 375 * 3);
    }
}
