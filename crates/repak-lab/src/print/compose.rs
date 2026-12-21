//! Drawing a planned page: frames resampled into their cells (Lanczos-3), cut marks, text in IBM
//! Plex Mono (the app's own font, SIL Open Font Licence: crates/repak-lab-gui/ui/fonts/OFL.txt).

use ab_glyph::{Font, FontRef, PxScale, ScaleFont, point};

use std::sync::Arc;

use super::{Align, Cell, Page, Text};
use crate::roll::{Orient, Rgb8};

static FONT: &[u8] = include_bytes!("../../../repak-lab-gui/ui/fonts/IBMPlexMono-Regular.ttf");
/// Text and cut marks.
const INK: [u8; 3] = [0x1a, 0x1a, 0x1a];

/// Draws `page` on white. `frame` renders a cell's frame at least `cell.need()` px (before the
/// quarter turn, which is done here); it is asked once per cell.
pub fn compose(page: &Page, mut frame: impl FnMut(&Cell) -> Result<Rgb8, String>) -> Result<Rgb8, String> {
    compose_shared(page, |cell| frame(cell).map(Arc::new))
}

/// [`compose`] with shared pictures (a frame kept for its next copies, [`super::LastFrame`]).
pub fn compose_shared(page: &Page, mut frame: impl FnMut(&Cell) -> Result<Arc<Rgb8>, String>) -> Result<Rgb8, String> {
    let (w, h) = (page.w, page.h);
    let mut out = Rgb8 { w, h, rgb: vec![255; w * h * 3] };
    for cell in &page.cells {
        let img = frame(cell)?;
        if cell.quarter {
            draw_cell(&mut out, cell, &rotate_cw(&img));
        } else {
            draw_cell(&mut out, cell, &img);
        }
    }
    for m in &page.marks {
        let (x0, y0) = (m.x.max(0) as usize, m.y.max(0) as usize);
        let (x1, y1) = (((m.x + m.w).max(0) as usize).min(w), ((m.y + m.h).max(0) as usize).min(h));
        for y in y0..y1 {
            for x in x0..x1 {
                out.rgb[(y * w + x) * 3..][..3].copy_from_slice(&INK);
            }
        }
    }
    let font = FontRef::try_from_slice(FONT).map_err(|e| format!("caption font: {e}"))?;
    for t in &page.texts {
        draw_text(&mut out, &font, t);
    }
    Ok(out)
}

/// `img` turned a quarter turn clockwise.
fn rotate_cw(img: &Rgb8) -> Rgb8 {
    let (w, h, rgb) = Orient { quarter_turns: 1, mirror: false }.apply(&img.rgb, img.w, img.h);
    Rgb8 { w, h, rgb }
}

/// The part of `img` (stretched over `cell.dest`) inside `cell.clip` and the page.
fn draw_cell(out: &mut Rgb8, cell: &Cell, img: &Rgb8) {
    let [dx, dy, dw, dh] = cell.dest;
    let x0 = (cell.clip.x as f64).max(dx).max(0.0).round() as usize;
    let y0 = (cell.clip.y as f64).max(dy).max(0.0).round() as usize;
    let x1 = ((cell.clip.x + cell.clip.w) as f64).min(dx + dw).min(out.w as f64).round() as usize;
    let y1 = ((cell.clip.y + cell.clip.h) as f64).min(dy + dh).min(out.h as f64).round() as usize;
    if x1 <= x0 || y1 <= y0 || img.w == 0 || img.h == 0 {
        return;
    }
    let (sx, sy) = (img.w as f64 / dw, img.h as f64 / dh);
    let src = [(x0 as f64 - dx) * sx, (y0 as f64 - dy) * sy, (x1 - x0) as f64 * sx, (y1 - y0) as f64 * sy];
    let part = resample(&img.rgb, img.w, img.h, src, x1 - x0, y1 - y0);
    let pw = x1 - x0;
    for y in y0..y1 {
        let d = (y * out.w + x0) * 3;
        out.rgb[d..d + pw * 3].copy_from_slice(&part[(y - y0) * pw * 3..][..pw * 3]);
    }
}

fn lanczos3(x: f64) -> f64 {
    if x.abs() < 1e-9 {
        return 1.0;
    }
    if x.abs() >= 3.0 {
        return 0.0;
    }
    let px = std::f64::consts::PI * x;
    3.0 * px.sin() * (px / 3.0).sin() / (px * px)
}

/// Per output sample: the first source index and the normalised weights from there.
fn weights(n_out: usize, n_src: usize, start: f64, len: f64) -> Vec<(usize, Vec<f32>)> {
    let scale = len / n_out as f64;
    let fs = scale.max(1.0);
    let support = 3.0 * fs;
    (0..n_out)
        .map(|o| {
            let centre = start + (o as f64 + 0.5) * scale;
            let lo = ((centre - support).floor().max(0.0) as usize).min(n_src - 1);
            let hi = ((centre + support).ceil().max(0.0) as usize).clamp(lo + 1, n_src);
            let mut w: Vec<f64> = (lo..hi).map(|j| lanczos3((j as f64 + 0.5 - centre) / fs)).collect();
            let sum: f64 = w.iter().sum();
            if sum.abs() > 1e-12 {
                w.iter_mut().for_each(|v| *v /= sum);
            } else {
                // Far outside the source: the nearest edge sample.
                w = vec![0.0; hi - lo];
                let near = (centre.floor().max(0.0) as usize).clamp(lo, hi - 1);
                w[near - lo] = 1.0;
            }
            (lo, w.into_iter().map(|v| v as f32).collect())
        })
        .collect()
}

/// The `rect` (x, y, w, h in source px) of the interleaved RGB `src` (`sw` x `sh`) resampled to
/// `ow` x `oh` with a Lanczos-3 filter (widened when shrinking).
pub fn resample(src: &[u8], sw: usize, sh: usize, rect: [f64; 4], ow: usize, oh: usize) -> Vec<u8> {
    if ow == 0 || oh == 0 || sw == 0 || sh == 0 {
        return Vec::new();
    }
    let wx = weights(ow, sw, rect[0], rect[2]);
    let wy = weights(oh, sh, rect[1], rect[3]);
    let y_lo = wy.iter().map(|w| w.0).min().unwrap_or(0);
    let y_hi = wy.iter().map(|w| w.0 + w.1.len()).max().unwrap_or(0);
    // Horizontal pass over the rows the vertical pass needs.
    let mut tmp = vec![0f32; (y_hi - y_lo) * ow * 3];
    for y in y_lo..y_hi {
        let row = &src[y * sw * 3..(y + 1) * sw * 3];
        let t = &mut tmp[(y - y_lo) * ow * 3..(y - y_lo + 1) * ow * 3];
        for (o, (lo, w)) in wx.iter().enumerate() {
            let mut acc = [0f32; 3];
            for (k, &wk) in w.iter().enumerate() {
                let s = (lo + k) * 3;
                acc[0] += wk * row[s] as f32;
                acc[1] += wk * row[s + 1] as f32;
                acc[2] += wk * row[s + 2] as f32;
            }
            t[o * 3..o * 3 + 3].copy_from_slice(&acc);
        }
    }
    let mut out = vec![0u8; ow * oh * 3];
    for (o, (lo, w)) in wy.iter().enumerate() {
        let d = &mut out[o * ow * 3..(o + 1) * ow * 3];
        for x in 0..ow * 3 {
            let mut acc = 0f32;
            for (k, &wk) in w.iter().enumerate() {
                acc += wk * tmp[(lo + k - y_lo) * ow * 3 + x];
            }
            d[x] = acc.round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

fn draw_text(out: &mut Rgb8, font: &FontRef, t: &Text) {
    let scale = PxScale::from(t.size as f32);
    let sf = font.as_scaled(scale);
    let width = |s: &[char]| -> f32 {
        let mut w = 0.0;
        let mut prev = None;
        for &c in s {
            let id = sf.glyph_id(c);
            if let Some(p) = prev {
                w += sf.kern(p, id);
            }
            w += sf.h_advance(id);
            prev = Some(id);
        }
        w
    };
    let mut chars: Vec<char> = t.text.chars().collect();
    if width(&chars) > t.max_w as f32 {
        while !chars.is_empty() && width(&chars) + width(&['\u{2026}']) > t.max_w as f32 {
            chars.pop();
        }
        chars.push('\u{2026}');
    }
    let tw = width(&chars) as f64;
    let mut x = match t.align {
        Align::Left => t.x,
        Align::Centre => t.x - tw / 2.0,
        Align::Right => t.x - tw,
    } as f32;
    let mut prev = None;
    for c in chars {
        let id = sf.glyph_id(c);
        if let Some(p) = prev {
            x += sf.kern(p, id);
        }
        let g = id.with_scale_and_position(scale, point(x, t.y as f32));
        x += sf.h_advance(id);
        prev = Some(id);
        let Some(o) = font.outline_glyph(g) else { continue };
        let b = o.px_bounds();
        o.draw(|gx, gy, cov| {
            let (px, py) = (b.min.x as i64 + gx as i64, b.min.y as i64 + gy as i64);
            if px < 0 || py < 0 || px as usize >= out.w || py as usize >= out.h {
                return;
            }
            let i = (py as usize * out.w + px as usize) * 3;
            let a = cov.clamp(0.0, 1.0);
            for k in 0..3 {
                let v = out.rgb[i + k] as f32 * (1.0 - a) + INK[k] as f32 * a;
                out.rgb[i + k] = v.round() as u8;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::print::{Fit, Layout, Sheet, paper, plan};

    #[test]
    fn rotate_and_resample() {
        // 2 x 1: red, blue -> turned: red on top, blue below... clockwise: left goes to top.
        let img = Rgb8 { w: 2, h: 1, rgb: vec![255, 0, 0, 0, 0, 255] };
        let r = rotate_cw(&img);
        assert_eq!((r.w, r.h), (1, 2));
        assert_eq!(r.rgb, vec![255, 0, 0, 0, 0, 255]);
        // A flat picture stays flat at any size.
        let flat = vec![100u8; 30 * 20 * 3];
        let out = resample(&flat, 30, 20, [0.0, 0.0, 30.0, 20.0], 7, 50);
        assert!(out.iter().all(|&v| v == 100));
    }

    /// A Fit print with a caption: grey picture inside the border, white border, ink in the caption.
    #[test]
    fn compose_page() {
        let mut sheet = Sheet::new(paper("4x6").unwrap(), Layout::Single);
        sheet.fit = Fit::Fit;
        sheet.border_mm = 8.0;
        sheet.dpi = 100;
        let f = crate::print::Frame { w: 300, h: 200, label: "1".into(), caption: "Frame 17A".into(), copies: 1 };
        let p = plan(&sheet, &[f], "").unwrap();
        let page = &p.pages[0];
        let img = compose(page, |c| {
            let (w, h) = c.need();
            Ok(Rgb8 { w, h, rgb: vec![128; w * h * 3] })
        })
        .unwrap();
        assert_eq!((img.w, img.h), (600, 400));
        let at = |x: usize, y: usize| img.rgb[(y * img.w + x) * 3];
        assert_eq!(at(300, 200), 128);
        assert_eq!(at(5, 5), 255);
        let t = &page.texts[0];
        let row = t.y.round() as usize - 3;
        assert!((0..img.w).any(|x| at(x, row) < 128), "caption ink near its baseline");
    }
}
