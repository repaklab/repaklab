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
    pub matrix: NegMatrix,
    pub matrix_src: String,
    pub strip: StripFile,
    /// Registered lines (the strip's lines less the colour stagger at its end).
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
    pub fn open(dir: &Path, o: &OpenOpts) -> Result<Roll, RollError> {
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
        if strip.lines <= 2 * stagger + fmt.decimation {
            return Err(RollError::Bad(format!("{}: strip too short ({} lines)", dir.display(), strip.lines)));
        }
        let reg_lines = strip.lines - 2 * stagger;
        let (tables, tables_src) = match load_tables(dir, o.tables.as_deref(), fmt.pixels)? {
            Some(t) => t,
            None => (
                fr::base_tables(&strip.base_levels()?),
                "no tables kept: gains from each pixel's film base".into(),
            ),
        };
        Ok(Roll {
            dir: dir.to_path_buf(),
            mode,
            mode_src,
            fmt,
            tables,
            tables_src,
            matrix,
            matrix_src,
            strip,
            reg_lines,
        })
    }

    /// One pass over the registered strip: the framing (as `frames`), the display fit (as
    /// `frames`: every 8th line, every 4th pixel) and the overview. Runs on several threads;
    /// `progress` (if given) counts finished lines.
    pub fn analyse(&self, progress: Option<&AtomicUsize>) -> Result<Analysis, RollError> {
        let bin = self.fmt.decimation;
        let total_cols = self.reg_lines / bin;
        let threads = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(1, 8).min(total_cols.max(1));
        // Column ranges per thread; the last one also reads the tail lines (they feed the samples).
        let per = total_cols.div_ceil(threads);
        let parts: Vec<Result<Part, RollError>> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..threads)
                .map(|t| {
                    let (c0, c1) = ((t * per).min(total_cols), ((t + 1) * per).min(total_cols));
                    let end = if c1 == total_cols && c0 < c1 { self.reg_lines } else { c1 * bin };
                    s.spawn(move || self.part(c0, c1, end, progress))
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
        let framing = fr::find(&stat, self.reg_lines, &self.fmt);
        let render = Render::fit(ColourPath::of(self.mode.film), self.matrix, &samples);
        Ok(Analysis {
            framing,
            render,
            overview: Overview {
                bin,
                cols: total_cols,
                rows,
                x14: x,
            },
        })
    }

    /// Framing columns `c0..c1` (and, up to line `end`, the sample lines).
    fn part(&self, c0: usize, c1: usize, end: usize, progress: Option<&AtomicUsize>) -> Result<Part, RollError> {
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
            return Ok(Part { stat: vec![], samples, cells });
        }
        let mut done = 0usize;
        self.strip.registered(first, last - 1, |j, raw| {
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
                        let v = x14(t, raw, p);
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
        Ok(Part {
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
    /// film travel along the width (not turned), with the adjustments applied.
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
                    let v = render.x(line[y * scale + k]);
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

struct Part {
    stat: Vec<u8>,
    samples: Vec<[u16; 3]>,
    cells: Vec<u16>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roll::edits::read_frames_txt;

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
