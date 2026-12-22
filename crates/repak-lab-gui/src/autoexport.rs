//! Automatic export of a finished roll (Scan screen option "Export each roll"): on a background
//! thread, so the next roll can start at once. It calls the Roll screen's export
//! ([`export::run_export`]) unchanged, with the roll opened as the Roll screen opens it (saved
//! edits if any, else the boxes found automatically, all marked Use, with the film's default
//! adjustments) and these per-frame
//! defaults: Kodak colour when the roll has its data, IR dust removal on when the roll has an IR
//! plane, JPEG quality [`QUALITY`] into `<roll>/export`. Existing files are never replaced.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Sender;

use repak_lab::frames::Choice;
use repak_lab::ir::Cleaner;
use repak_lab::roll::{self, Edits, FrameBox, OpenOpts, Orient, Roll};

use crate::export::{self, ExportJob, ExportResult, Kd};
use crate::film_defaults::{FilmDefaults, new_edits};

/// JPEG quality of the automatic export.
pub const QUALITY: u8 = 95;

/// What the export thread reports to the window (one activity line each).
pub enum Msg {
    Line(String),
    Done(PathBuf, Result<ExportResult, String>),
}

/// Export `dir` on a new thread; progress and the result go to `tx`. `cfg_dir`: the per-user
/// config folder (the film defaults).
pub fn spawn(dir: PathBuf, pattern: String, cfg_dir: Option<PathBuf>, tx: Sender<Msg>) -> std::io::Result<()> {
    std::thread::Builder::new().name("auto-export".into()).spawn(move || {
        let cancel = AtomicBool::new(false);
        let r = run(&dir, &pattern, &FilmDefaults::load(cfg_dir.as_deref()), &cancel, |t| {
            let _ = tx.send(Msg::Line(t));
        });
        let _ = tx.send(Msg::Done(dir, r));
    })?;
    Ok(())
}

/// The export of one packed roll (see the module text).
pub fn run(dir: &Path, pattern: &str, defaults: &FilmDefaults, cancel: &AtomicBool, mut line: impl FnMut(String)) -> Result<ExportResult, String> {
    let saved = roll::read_edits(dir).map_err(|e| e.to_string())?;
    let (format, even_light) = saved.as_ref().map_or((Choice::Auto, true), |e| (e.format, e.even_light));
    let opts = OpenOpts { format, no_flatten: !even_light, ..OpenOpts::default() };
    let roll = Roll::open(dir, &opts).map_err(|e| e.to_string())?;
    let a = roll.analyse(None).map_err(|e| e.to_string())?;
    let edits = saved.unwrap_or_else(|| new_edits(&roll, Edits::from_framing(&a.framing).boxes, defaults));
    let frames: Vec<(usize, FrameBox, Orient)> = edits
        .boxes
        .iter()
        .enumerate()
        .filter(|(_, b)| b.include)
        .map(|(i, b)| (i, *b, edits.orient_of(i, &roll.dirs)))
        .collect();
    if frames.is_empty() {
        return Err("no frame found".into());
    }
    let mut included: Vec<FrameBox> = frames.iter().map(|f| f.1).collect();
    included.sort_by_key(|b| (b.first_line, b.first_px));
    let kd = Kd::new(&roll, &a.render).and_then(Result::ok);
    let ir: Option<Cleaner> = Cleaner::open(&roll).ok().flatten();
    let job = ExportJob {
        labels: Vec::new(),
        pattern: pattern.to_string(),
        // Scan more re-exports the whole roll: the files of the last export are replaced.
        existing: export::Existing::Replace,
        // Print-ready pages are made from the Export dialog only.
        print: None,
        // <stem>_export beside the roll file.
        dir: repak_lab::pack::beside(dir, "export"),
        tiff: false,
        jpeg: true,
        png: false,
        quality: QUALITY,
        // Slides: as the roll is shown (a new one starts with Kodak's colour).
        kodak8: kd.as_ref().is_some_and(|k| !k.is_slide() || edits.slide_kodak),
        slide_auto: edits.slide_auto_brightness,
        kodak_tone: edits.kodak_auto_tone,
        film: edits.film,
        frames,
        included,
        ir_clean: ir.is_some(),
        roll_adjust: edits.roll_adjust,
    };
    line(format!(
        "auto-export of {}: {} frames, {}{}",
        dir.display(),
        job.frames.len(),
        if job.kodak8 { "Kodak colour" } else { "plain colour" },
        if job.ir_clean { ", IR dust removal" } else { "" }
    ));
    let mut last = 0;
    let r = export::run_export(&job, &roll, &a.render, kd.as_ref(), ir.as_ref(), cancel, |done, total, _| {
        if done == total || done >= last + 10 {
            last = done;
            line(format!("auto-export: {done} of {total} frames"));
        }
    });
    Ok(r)
}
