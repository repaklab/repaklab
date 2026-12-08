//! Kodak-style rendering for the roll view and the export pipeline (docs/design/gui.md §3.3,
//! §4.7). Offline: reads only the scan folder; never touches a device.
//!
//! [`Kd`] holds Kodak's bundled data, the film code from the scan's `dx.txt` (same rule as the
//! CLI's `frames`: the voted code if enough valid codes agree) and a cache of per-frame
//! statistics keyed by the box geometry, so an edit recomputes only the frames it touched. The
//! roll balance ([`Bal`]) is made over the frames marked Use, in film order.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pakon_fx35::colour::{Path as ColourPath, Render};
use pakon_fx35::render::{FrameStats, Image12, Kodak, RollBalance, ScpLut};
use pakon_fx35::roll::{FilmChoice, FrameBox, Orient, Rgb8, Roll, export as wr, x14};
use pakon_fx35::dxsoft;
use pakon_fx35::session::dx::{self, ProdTable};

use crate::films::{self, Film};

/// A box's geometry: first line, last line, first pixel, last pixel.
pub type Geom = [usize; 4];

pub fn geom(b: &FrameBox) -> Geom {
    [b.first_line, b.last_line, b.first_px, b.last_px]
}

/// The frame `b` as TLB's 12-bit output at 1/`scale` size (point-sampled along the film,
/// averaged over `scale` pixels across it), film travel along the width, pixel 0 at the top.
/// At scale 1 this is exactly what `frames --kodak` renders from.
pub fn frame12(roll: &Roll, render: &Render, b: &FrameBox, scale: usize) -> Result<Image12, String> {
    let scale = scale.max(1);
    let (fw, fh) = (b.lines(), b.pixels());
    if b.last_line >= roll.reg_lines || b.last_px >= roll.fmt.pixels {
        return Err("frame box outside the strip".into());
    }
    let (w, h) = ((fw / scale).max(1), (fh / scale).max(1));
    let mut data = vec![0u16; w * h * 3];
    let t = &roll.tables;
    roll.strip
        .registered_step(b.first_line, b.last_line, scale, |j, raw| {
            let x = (j - b.first_line) / scale;
            if x >= w {
                return;
            }
            for y in 0..h {
                let n = scale.min(fh - y * scale).max(1);
                let mut acc = [0u32; 3];
                for k in 0..n {
                    let o = render.kodak.pixel(x14(t, raw, b.first_px + y * scale + k));
                    for c in 0..3 {
                        acc[c] += o[c] as u32;
                    }
                }
                for c in 0..3 {
                    data[(y * w + x) * 3 + c] = (acc[c] / n as u32) as u16;
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(Image12 { w, h, data })
}

/// The display values of the frame as 16 bits (what the `frames` TIFFs hold), full size.
pub fn plain16(roll: &Roll, render: &Render, b: &FrameBox) -> Result<(usize, usize, Vec<u16>), String> {
    let (w, h) = (b.lines(), b.pixels());
    if b.last_line >= roll.reg_lines || b.last_px >= roll.fmt.pixels {
        return Err("frame box outside the strip".into());
    }
    let mut data = vec![0u16; w * h * 3];
    let t = &roll.tables;
    roll.strip
        .registered(b.first_line, b.last_line, |j, raw| {
            let x = j - b.first_line;
            for y in 0..h {
                let v = render.x(x14(t, raw, b.first_px + y));
                let i = (y * w + x) * 3;
                for c in 0..3 {
                    data[i + c] = (v[c] * 65535.0).round() as u16;
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok((w, h, data))
}

/// The roll balance and the geometries (film order) it was made over.
pub struct Bal {
    pub key: Vec<Geom>,
    pub rb: RollBalance,
}

impl Bal {
    pub fn index_of(&self, b: &FrameBox) -> Option<usize> {
        let g = geom(b);
        self.key.iter().position(|k| *k == g)
    }
}

/// Kodak's rendering for one opened roll.
pub struct Kd {
    kodak: Kodak,
    base: [i64; 3],
    /// The film code the scan read (`dx.txt`) and what it said.
    scan_dx: Option<(i16, i16)>,
    scan_note: String,
    /// The bundled film table (for the picker) and its list.
    pub table: ProdTable,
    pub films: Vec<Film>,
    stats: Mutex<HashMap<Geom, Arc<FrameStats>>>,
}

impl Kd {
    /// `None` for anything but colour negative (the only implemented Kodak path); the error text
    /// when the bundle cannot be loaded.
    pub fn new(roll: &Roll, render: &Render) -> Option<Result<Kd, String>> {
        if ColourPath::of(roll.mode.film) != ColourPath::Negative {
            return None;
        }
        let base = render.display.as_ref()?.base.map(|v| v as i64);
        Some(Kodak::bundled().and_then(|kodak| {
            let (scan_dx, scan_note) = film_code(&roll.dir);
            let table = ProdTable::bundled()?;
            let films = films::list();
            Ok(Kd { kodak, base, scan_dx, scan_note, table, films, stats: Mutex::new(HashMap::new()) })
        }))
    }

    /// The film code the scan itself read, if any.
    pub fn scan_code(&self) -> Option<(i16, i16)> {
        self.scan_dx
    }

    /// The code Kodak's roll correction gets for the user's choice, and a line saying why.
    pub fn resolve(&self, c: FilmChoice) -> (Option<(i16, i16)>, String) {
        match c {
            FilmChoice::FromScan => (self.scan_dx, self.scan_note.clone()),
            FilmChoice::Unknown => (None, "film chosen: unknown (no film code)".into()),
            // Kodak's correction checks only that a code is present (render::analyse_roll).
            FilmChoice::Other => (Some((0, 0)), "film chosen: other colour negative film".into()),
            FilmChoice::Code(p, g) => {
                let name = films::describe(&self.table, p, g).unwrap_or_else(|| format!("code {p}-{g}"));
                (Some((p as i16, g as i16)), format!("film chosen by the user: {name}"))
            }
        }
    }

    fn stats_of(&self, roll: &Roll, render: &Render, b: &FrameBox) -> Result<FrameStats, String> {
        let img = frame12(roll, render, b, 1)?;
        self.kodak.frame_stats(&img)
    }

    /// The balance over `boxes` (film order). Statistics come from the cache or are computed on
    /// up to four threads; the cache keeps only these boxes afterwards.
    pub fn balance(&self, roll: &Roll, render: &Render, boxes: &[FrameBox], dx: Option<(i16, i16)>) -> Result<Bal, String> {
        let keys: Vec<Geom> = boxes.iter().map(geom).collect();
        let missing: Vec<usize> = {
            let c = self.stats.lock().map_err(|_| "statistics cache poisoned".to_string())?;
            (0..keys.len()).filter(|&i| !c.contains_key(&keys[i])).collect()
        };
        let next = AtomicUsize::new(0);
        let err: Mutex<Option<String>> = Mutex::new(None);
        let n = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(1, 4).min(missing.len().max(1));
        std::thread::scope(|s| {
            for _ in 0..n {
                s.spawn(|| {
                    loop {
                        let k = next.fetch_add(1, Ordering::Relaxed);
                        if k >= missing.len() || err.lock().is_ok_and(|e| e.is_some()) {
                            break;
                        }
                        let i = missing[k];
                        match self.stats_of(roll, render, &boxes[i]) {
                            Ok(st) => {
                                if let Ok(mut c) = self.stats.lock() {
                                    c.insert(keys[i], Arc::new(st));
                                }
                            }
                            Err(e) => {
                                if let Ok(mut g) = err.lock() {
                                    *g = Some(format!("frame {}: {e}", i + 1));
                                }
                            }
                        }
                    }
                });
            }
        });
        if let Some(e) = err.into_inner().ok().flatten() {
            return Err(e);
        }
        let v: Vec<FrameStats> = {
            let mut c = self.stats.lock().map_err(|_| "statistics cache poisoned".to_string())?;
            c.retain(|k, _| keys.contains(k));
            keys.iter().map(|k| c.get(k).map(|a| (**a).clone()).ok_or_else(|| "missing frame statistics".to_string())).collect::<Result<_, _>>()?
        };
        let rb = self.kodak.analyse_roll(&v, self.base, ScpLut::Identity, dx);
        Ok(Bal { key: keys, rb })
    }

    /// The frame in Kodak's rendering at 1/`scale` size, 8-bit sRGB, turned by `orient`. The
    /// balance is the roll's (made at full size); a reduced frame only sets the pixel count.
    pub fn render(&self, roll: &Roll, render: &Render, bal: &Bal, b: &FrameBox, scale: usize, orient: Orient) -> Result<Rgb8, String> {
        let i = bal.index_of(b).ok_or("the frame is not part of the roll balance")?;
        let mut img = frame12(roll, render, b, scale)?;
        let (rgb, _op) = self.kodak.render(&mut img, &bal.rb, i, false)?;
        let (w, h, rgb) = orient.apply(&rgb, img.w, img.h);
        Ok(Rgb8 { w, h, rgb })
    }
}

/// The film code the scan read (`dx.txt`, the scanner's own reader), as the CLI's `frames`
/// takes it; when that has none with enough agreeing readings, our decoder's
/// (`pakon_fx35::dxsoft` on dx-raw.csv, if the scan recorded it). The note says which.
fn film_code(dir: &Path) -> (Option<(i16, i16)>, String) {
    let chip = match dx::read_dir(dir) {
        Ok(Some(r)) => match r.vote.filter(|v| v.votes >= dx::MIN_VOTES) {
            Some(v) => {
                return (
                    Some((v.product as i16, v.generation as i16)),
                    format!("film code {}-{} from {} (the scanner's reader)", v.product, v.generation, dx::FILE),
                );
            }
            None => "no film code with enough agreeing readings".to_string(),
        },
        Ok(None) => "no film code read".to_string(),
        Err(e) => format!("film code unreadable: {e}"),
    };
    match dxsoft::film_code(dir) {
        Ok(Some(v)) => (
            Some((v.product as i16, v.generation as i16)),
            format!(
                "film code {}-{} from our decoder ({}, {} agreeing); the scanner's reader: {chip}",
                v.product,
                v.generation,
                pakon_fx35::session::dxraw::FILE,
                v.votes
            ),
        ),
        Ok(None) => (None, chip),
        Err(e) => (None, format!("{chip}; our decoder: {e}")),
    }
}

// ---- export ------------------------------------------------------------------------------

/// What to write.
#[derive(Clone)]
pub struct ExportJob {
    pub dir: PathBuf,
    pub tiff: bool,
    pub jpeg: bool,
    pub png: bool,
    pub quality: u8,
    /// 8-bit files in Kodak's rendering (else plain).
    pub kodak8: bool,
    /// The film choice of the roll (its code goes to Kodak's roll correction).
    pub film: FilmChoice,
    /// Frames to write: roll position (0-based), box, orientation.
    pub frames: Vec<(usize, FrameBox, Orient)>,
    /// Every box marked Use, in film order (the roll balance is made over these).
    pub included: Vec<FrameBox>,
}

#[derive(Debug, Default, Clone)]
pub struct ExportResult {
    pub written: usize,
    pub skipped: usize,
    pub failed: Vec<String>,
    pub cancelled: bool,
    /// Frames that wanted Kodak's rendering but got the plain one, with the reason.
    pub notes: Vec<String>,
}

impl ExportResult {
    pub fn text(&self) -> String {
        let mut t = format!("Export finished: {} file{} written", self.written, if self.written == 1 { "" } else { "s" });
        if self.skipped > 0 {
            t.push_str(&format!(", {} already there and left alone", self.skipped));
        }
        if !self.failed.is_empty() {
            t.push_str(&format!(", {} failed ({})", self.failed.len(), self.failed[0]));
        }
        if self.cancelled {
            t = format!("Export cancelled: {} file{} written", self.written, if self.written == 1 { "" } else { "s" });
        }
        t
    }
}

/// Writes `path` through `.part` and renames it; an existing `path` is never replaced.
/// Returns `Ok(false)` if the file was already there.
fn publish(path: &Path, make: impl FnOnce(&Path) -> Result<(), String>) -> Result<bool, String> {
    if path.exists() {
        return Ok(false);
    }
    let part = PathBuf::from(format!("{}.part", path.display()));
    if let Err(e) = make(&part) {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    if path.exists() {
        let _ = std::fs::remove_file(&part);
        return Ok(false);
    }
    std::fs::rename(&part, path).map_err(|e| e.to_string())?;
    Ok(true)
}

/// A name for `export.txt` that does not exist yet.
fn log_path(dir: &Path) -> PathBuf {
    let first = dir.join("export.txt");
    if !first.exists() {
        return first;
    }
    (2..1000).map(|n| dir.join(format!("export-{n}.txt"))).find(|p| !p.exists()).unwrap_or(first)
}

/// Runs the export on the calling thread. `progress(done, total, text)` is called per frame;
/// `cancel` is checked between frames.
pub fn run_export(
    job: &ExportJob,
    roll: &Roll,
    render: &Render,
    kd: Option<&Kd>,
    cancel: &AtomicBool,
    mut progress: impl FnMut(usize, usize, String),
) -> ExportResult {
    let mut res = ExportResult::default();
    if let Err(e) = std::fs::create_dir_all(&job.dir) {
        res.failed.push(format!("cannot create the folder: {e}"));
        return res;
    }
    let eight = job.jpeg || job.png;
    // The balance is made once, over every frame marked Use (as the CLI does over all frames).
    let bal: Option<Result<Bal, String>> = match kd {
        Some(kd) if job.kodak8 && eight && !job.included.is_empty() => {
            progress(0, job.frames.len(), "Balancing the roll...".into());
            Some(kd.balance(roll, render, &job.included, kd.resolve(job.film).0))
        }
        _ => None,
    };
    let mut log = String::new();
    log.push_str(&format!(
        "pakon-fx35 export\nroll {}\nTIFF 16-bit {}, JPEG {} (quality {}), PNG {}; 8-bit files: {}\n",
        roll.dir.display(),
        job.tiff,
        job.jpeg,
        job.quality,
        job.png,
        if job.kodak8 { "Kodak-style where possible" } else { "plain" }
    ));
    if let Some(kd) = kd {
        log.push_str(&format!("{}\n", kd.resolve(job.film).1));
    }
    let total = job.frames.len();
    for (n, (pos, b, orient)) in job.frames.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            res.cancelled = true;
            break;
        }
        let name = format!("frame_{:02}", pos + 1);
        progress(n, total, format!("Frame {}", pos + 1));
        let step = |what: &str, r: Result<bool, String>, res: &mut ExportResult, log: &mut String| match r {
            Ok(true) => {
                res.written += 1;
                log.push_str(&format!("{what}: written (box lines {}..{} px {}..{}, {})\n", b.first_line, b.last_line, b.first_px, b.last_px, orient_name(*orient)));
            }
            Ok(false) => {
                res.skipped += 1;
                log.push_str(&format!("{what}: already there, left alone\n"));
            }
            Err(e) => {
                res.failed.push(format!("{what}: {e}"));
                log.push_str(&format!("{what}: FAILED {e}\n"));
            }
        };
        if job.tiff {
            let file = format!("{name}.tif");
            let path = job.dir.join(&file);
            let r = if path.exists() {
                Ok(false)
            } else {
                plain16(roll, render, b).and_then(|(w, h, d)| {
                    let (w, h, d) = orient.apply(&d, w, h);
                    publish(&path, |part| wr::tiff16(part, w, h, &d, roll.fmt.pixels).map_err(|e| e.to_string()))
                })
            };
            step(&file, r, &mut res, &mut log);
        }
        if eight {
            // Which rendering this frame gets.
            let mut kodak_here = false;
            if job.kodak8 {
                match (&bal, kd) {
                    (Some(Ok(bl)), Some(_)) if bl.index_of(b).is_some() => kodak_here = true,
                    (Some(Err(e)), _) => res.notes.push(format!("frame {}: plain (Kodak balance failed: {e})", pos + 1)),
                    (Some(Ok(_)), _) => res.notes.push(format!("frame {}: plain (not marked Use, so not in the roll balance)", pos + 1)),
                    _ => res.notes.push(format!("frame {}: plain (Kodak-style rendering not available for this film)", pos + 1)),
                }
            }
            let stem = if kodak_here { format!("{name}_kodak") } else { name.clone() };
            let (png_path, jpg_path) = (job.dir.join(format!("{stem}.png")), job.dir.join(format!("{stem}.jpg")));
            if !(job.png && png_path.exists() || !job.png) || !(job.jpeg && jpg_path.exists() || !job.jpeg) {
                let img = if kodak_here {
                    match (&bal, kd) {
                        (Some(Ok(bl)), Some(kd)) => kd.render(roll, render, bl, b, 1, *orient),
                        _ => Err("no balance".into()),
                    }
                } else {
                    roll.frame_rgb8(b, render, 1, *orient).map_err(|e| e.to_string())
                };
                match img {
                    Ok(img) => {
                        if job.png {
                            let r = publish(&png_path, |part| {
                                let f = std::fs::File::create_new(part).map_err(|e| e.to_string())?;
                                wr::png8(f, img.w, img.h, &img.rgb).map_err(|e| e.to_string())
                            });
                            step(&format!("{stem}.png"), r, &mut res, &mut log);
                        }
                        if job.jpeg {
                            let r = publish(&jpg_path, |part| {
                                let f = std::fs::File::create_new(part).map_err(|e| e.to_string())?;
                                let enc = jpeg_encoder::Encoder::new(std::io::BufWriter::new(f), job.quality.clamp(1, 100));
                                enc.encode(&img.rgb, img.w as u16, img.h as u16, jpeg_encoder::ColorType::Rgb).map_err(|e| e.to_string())
                            });
                            step(&format!("{stem}.jpg"), r, &mut res, &mut log);
                        }
                    }
                    Err(e) => {
                        res.failed.push(format!("{stem}: {e}"));
                        log.push_str(&format!("{stem}: FAILED {e}\n"));
                    }
                }
            } else {
                if job.png {
                    step(&format!("{stem}.png"), Ok(false), &mut res, &mut log);
                }
                if job.jpeg {
                    step(&format!("{stem}.jpg"), Ok(false), &mut res, &mut log);
                }
            }
        }
        progress(n + 1, total, format!("Frame {}", pos + 1));
    }
    for n in &res.notes {
        log.push_str(&format!("{n}\n"));
    }
    if res.cancelled {
        log.push_str("cancelled by the user\n");
    }
    let lp = log_path(&job.dir);
    if let Err(e) = std::fs::File::create_new(&lp).and_then(|mut f| std::io::Write::write_all(&mut f, log.as_bytes())) {
        res.failed.push(format!("export.txt: {e}"));
    }
    res
}

fn orient_name(o: Orient) -> String {
    format!("turned {}x90 clockwise{}", o.quarter_turns % 4, if o.mirror { ", mirrored" } else { "" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pakon_fx35::roll::OpenOpts;

    fn root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    #[test]
    fn existing_files_are_never_replaced() {
        let dir = root().join("target/test-gui-m8-publish");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.bin");
        assert!(publish(&f, |p| std::fs::write(p, b"one").map_err(|e| e.to_string())).unwrap());
        assert!(!publish(&f, |p| std::fs::write(p, b"two").map_err(|e| e.to_string())).unwrap());
        assert_eq!(std::fs::read(&f).unwrap(), b"one");
        assert!(!dir.join("a.bin.part").exists());
    }

    /// The real path on a stored scan: plain TIFFs are byte-identical to the CLI's `frames`
    /// output and Kodak PNGs equal `frames --kodak`'s (the CLI output was made into
    /// work/agent_gui-m8/cli beforehand; skipped when the scan or that output is absent).
    #[test]
    fn export_equals_cli_output() {
        let scan = root().join("work/captures/scan9-bali");
        let cli = root().join("work/agent_gui-m8/cli");
        if !scan.join("strip.raw").exists() || !cli.join("frame_01_kodak.png").exists() {
            eprintln!("skipping: no scan or CLI output");
            return;
        }
        let roll = Roll::open(&scan, &OpenOpts::default()).unwrap();
        let a = roll.analyse(None).unwrap();
        let boxes = pakon_fx35::roll::read_frames_txt(&scan).expect("frames.txt");
        let kd = Kd::new(&roll, &a.render).expect("colour negative").unwrap();
        // Per process: two test runs at once must not share (and delete) each other's folder.
        let out = root().join(format!("target/test-gui-m8-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        let job = ExportJob {
            dir: out.clone(),
            tiff: true,
            jpeg: true,
            png: true,
            quality: 90,
            kodak8: true,
            film: FilmChoice::FromScan,
            frames: boxes.iter().enumerate().map(|(i, b)| (i, *b, Orient::default())).collect(),
            included: boxes.clone(),
        };
        let r = run_export(&job, &roll, &a.render, Some(&kd), &AtomicBool::new(false), |_, _, _| {});
        assert!(r.failed.is_empty() && r.skipped == 0, "{r:?}");
        for k in 1..=boxes.len() {
            assert_eq!(std::fs::read(out.join(format!("frame_{k:02}.tif"))).unwrap(), std::fs::read(cli.join(format!("frame_{k:02}.tif"))).unwrap(), "tif {k}");
            assert_eq!(
                std::fs::read(out.join(format!("frame_{k:02}_kodak.png"))).unwrap(),
                std::fs::read(cli.join(format!("frame_{k:02}_kodak.png"))).unwrap(),
                "kodak png {k}"
            );
            assert!(out.join(format!("frame_{k:02}_kodak.jpg")).metadata().unwrap().len() > 1000);
        }
        // A second run leaves every file alone.
        let r2 = run_export(&job, &roll, &a.render, Some(&kd), &AtomicBool::new(false), |_, _, _| {});
        assert_eq!(r2.written, 0);
        assert!(r2.skipped >= boxes.len() * 3, "{r2:?}");
    }

    /// The film chosen in the picker reaches the roll correction: the export with product 96
    /// generation 1 equals `frames --kodak --kodak-dx 96-1` (made into work/agent_gui-film-picker/
    /// cli_96-1 beforehand; skipped when absent) and differs from the export with no film code.
    #[test]
    fn chosen_film_reaches_the_roll_correction() {
        let scan = root().join("work/captures/scan9-bali");
        let cli = root().join("work/agent_gui-film-picker/cli_96-1");
        if !scan.join("strip.raw").exists() || !cli.join("frame_01_kodak.png").exists() {
            eprintln!("skipping: no scan or CLI output");
            return;
        }
        let roll = Roll::open(&scan, &OpenOpts::default()).unwrap();
        let a = roll.analyse(None).unwrap();
        let boxes = pakon_fx35::roll::read_frames_txt(&scan).expect("frames.txt");
        let kd = Kd::new(&roll, &a.render).expect("colour negative").unwrap();
        let run = |film: FilmChoice, name: &str| {
            let out = root().join("target").join(name);
            let _ = std::fs::remove_dir_all(&out);
            let job = ExportJob {
                dir: out.clone(),
                tiff: false,
                jpeg: false,
                png: true,
                quality: 90,
                kodak8: true,
                film,
                frames: vec![(0, boxes[0], Orient::default())],
                included: boxes.clone(),
            };
            let r = run_export(&job, &roll, &a.render, Some(&kd), &AtomicBool::new(false), |_, _, _| {});
            assert!(r.failed.is_empty(), "{r:?}");
            (std::fs::read(out.join("frame_01_kodak.png")).unwrap(), std::fs::read_to_string(out.join("export.txt")).unwrap())
        };
        let (chosen, log) = run(FilmChoice::Code(96, 1), "test-film-chosen");
        assert_eq!(chosen, std::fs::read(cli.join("frame_01_kodak.png")).unwrap());
        assert!(log.contains("KODAK GOLD 400 GEN 9"), "{log}");
        let (unknown, _) = run(FilmChoice::Unknown, "test-film-unknown");
        assert_ne!(chosen, unknown);
    }
}
