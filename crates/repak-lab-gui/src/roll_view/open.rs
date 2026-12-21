//! Opening a roll on its own thread: analysis, boxes, Kodak data, IR plane and overview tiles.

use super::*;

/// The framing's formats in words: the main one, other formats mixed in with their counts, and
/// whether the user chose it (docs/design/frame-geometry.md §1).
fn format_words(choice: Choice, kind: Kind, kinds: &[Kind]) -> String {
    let name = |k: Kind| match k {
        Kind::Full => "full frame",
        Kind::Half => "half frame",
        Kind::XPan => "XPan",
    };
    let mut t = name(kind).to_string();
    for k in Kind::ALL.into_iter().filter(|&k| k != kind) {
        let n = kinds.iter().filter(|&&x| x == k).count();
        if n > 0 {
            t.push_str(&format!(", {n} {}", name(k)));
        }
    }
    t + if choice == Choice::Auto { " (found automatically)" } else { " (your choice)" }
}

/// New boxes after framing again (another picture format): each takes the Use mark, orientation
/// and adjustments of the old box its centre lies in, if any.
fn carry_over(new: &[FrameBox], old: &[FrameBox]) -> Vec<FrameBox> {
    new.iter()
        .map(|b| {
            let mid = (b.first_line + b.last_line) / 2;
            let mut nb = *b;
            if let Some(o) = old.iter().find(|o| (o.first_line..=o.last_line).contains(&mid)) {
                nb.include = o.include;
                nb.orient = o.orient;
                nb.adjust = o.adjust;
            }
            nb
        })
        .collect()
}

/// Opens the roll; `reframe`: the user chose another picture format, so the boxes are found
/// again with it (each new box keeps the settings of the old box at its centre, the order goes
/// back to film order) and saved. `defaults`: the adjustments a roll without saved edits starts
/// from.
pub(super) fn open_roll(dir: &Path, epoch: u64, tx: &SyncSender<Msg>, (done, total): (&AtomicUsize, &AtomicUsize), reframe: bool, edits: Option<Again>, defaults: &FilmDefaults) -> Result<(), String> {
    let t0 = Instant::now();
    // The saved choices that change the opening: picture format and even light (the unsaved
    // edits when the roll is opened again with them).
    let (saved, again) = match edits {
        Some(a) => (Some(a.edits), Some(a.auto_adjust)),
        None => (roll::read_edits(dir).map_err(|e| e.to_string())?, None),
    };
    let from_file = saved.is_some();
    let (format, even_light) = saved.as_ref().map_or((Choice::Auto, true), |e| (e.format, e.even_light));
    let opts = OpenOpts { format, no_flatten: !even_light, ..OpenOpts::default() };
    let roll = Roll::open(dir, &opts).map_err(|e| e.to_string())?;
    total.store(roll.reg_lines, Ordering::Relaxed);
    let a = roll.analyse(Some(done)).map_err(|e| e.to_string())?;
    let formats = format_words(format, a.kind, &a.kinds);
    let found = Edits::from_framing(&a.framing);
    // frames.toml is the original's (full-frame) framing: used only with the automatic format.
    let framed = if format == Choice::Auto { roll::read_frames(dir) } else { None };
    // The UI says only where the boxes come from; the framing comparison goes to the log.
    let auto = match &framed {
        Some(t) => {
            let same = t.len() == found.boxes.len() && t.iter().zip(&found.boxes).all(|(a, b)| a.same_geometry(b));
            eprintln!(
                "[roll] boxes from frames.toml ({} frames; the library's framing gives {})",
                t.len(),
                if same { "the same boxes" } else { "DIFFERENT boxes" }
            );
            t.clone()
        }
        None => found.boxes.clone(),
    };
    // The DX index list (film frame numbers, Kodak's labels); none without DX codes. A roll read
    // backward opens turned 180 degrees from the forward standard (Orient::standard); a saved
    // roll orientation is kept as it is.
    let dx = roll.dx_list();
    // The film code too, here off the UI thread (kept by the roll; the head and the names ask).
    export::roll_film_code(&roll);
    let (edits, note) = match saved {
        Some(mut e) if reframe => {
            e.boxes = carry_over(&auto, &e.boxes);
            e.order = Order::Film;
            // Not written: the edits are saved with Save.
            (e, "Frame boxes: found again for the chosen format".to_string())
        }
        Some(e) => (e, "Frame boxes: edited by you".to_string()),
        None => (
            new_edits(&roll, auto.clone(), defaults),
            "Frame boxes: found automatically".to_string(),
        ),
    };
    // Adjustments the user did not make: the film's default, or none in saved edits.
    let auto_adjust = again.unwrap_or_else(|| (!from_file || edits.roll_adjust.is_none()).then_some(edits.roll_adjust));
    for b in &edits.boxes {
        if b.last_line >= roll.reg_lines || b.last_px >= roll.fmt.pixels {
            eprintln!("[roll] box {}..{} outside the strip ({} lines)", b.first_line, b.last_line, roll.reg_lines);
            return Err("the saved frame edits do not fit this scan (they may belong to another scan)".into());
        }
    }
    let ov = a.overview;
    let (kd, kd_err) = match Kd::new(&roll, &a.render) {
        Some(Ok(k)) => (Some(Arc::new(k)), None),
        Some(Err(e)) => (None, Some(e)),
        None => (None, None),
    };
    // The IR plane (strip-ir.raw and its tables), only read; cleaning makes new images only.
    let (ir, ir_err) = match Cleaner::open(&roll) {
        Ok(c) => (c, None),
        Err(e) => {
            eprintln!("[roll] IR plane: {e}");
            (None, Some(e.to_string()))
        }
    };
    let ctx = Arc::new(Ctx { roll, render: a.render, kd, kd_err, ir, ir_err, dx, prepared: Mutex::new(None), planes: Mutex::new(None) });
    let (cols, rows, bin) = (ov.cols, ov.rows, ov.bin);
    eprintln!("[roll] strip read in {:.1} s", t0.elapsed().as_secs_f32());
    let send = |m: Msg| tx.send(m).map_err(|_| "window closed".to_string());
    send(Msg::Opened(Box::new(Opened {
        epoch,
        ctx: ctx.clone(),
        edits,
        auto_adjust,
        auto,
        cols,
        rows,
        bin,
        note,
        formats,
    })))?;
    // Overview tiles from the binned columns with the roll's display fit, in display order: a
    // roll read backward is drawn mirrored (film order left to right, boxes::Axis), each tile
    // made from the columns counted from the strip's end.
    let mirror = ctx.backward();
    for col0 in (0..cols).step_by(TILE_COLS) {
        let n = TILE_COLS.min(cols - col0);
        let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(n as u32, rows as u32);
        let px = buf.make_mut_slice();
        for c in 0..n {
            let src = if mirror { cols - 1 - (col0 + c) } else { col0 + c };
            for r in 0..rows {
                let i = (src * rows + r) * 3;
                let v = ctx.render.x([ov.x14[i], ov.x14[i + 1], ov.x14[i + 2]]);
                let o = &mut px[r * n + c];
                *o = Rgb8Pixel { r: to8(v[0]), g: to8(v[1]), b: to8(v[2]) };
            }
        }
        send(Msg::Tile { epoch, col0, cols: n, buf })?;
    }
    Ok(())
}
