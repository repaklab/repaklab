//! `print-sheets`: print-ready JPEG pages of a packed roll (docs/design/print.md §4), offline.
//! Frames, order, orientation and adjustments come from the roll's edits.toml (else the automatic
//! framing); colour is the plain rendering (the GUI's export adds the Kodak path and IR clean-up).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use repak_lab::print::{self, Fit, Layout, Orientation, Sheet};
use repak_lab::roll::{self, Edits, OpenOpts, Roll};

/// The `print-sheets` command's flags (their doc comments are its help).
#[derive(clap::Args)]
pub struct Opts {
    /// Paper: 4x6, 5x7, 8x10, 3.5x5, a6, a5, a4, letter, selphy-postcard, selphy-l,
    /// selphy-card, selphy-square.
    #[arg(long, default_value = "4x6")]
    pub paper: String,
    /// single, grid or index.
    #[arg(long, default_value = "single")]
    pub layout: String,
    /// Grid: the print size, a paper name (e.g. 4x6).
    #[arg(long, default_value = "4x6")]
    pub cell: String,
    /// Index: frames across.
    #[arg(long, default_value_t = 6)]
    pub cols: usize,
    /// fill (crop to the edge) or fit (whole frame); default fill, fit on selphy-l.
    #[arg(long)]
    pub fit: Option<String>,
    /// White border (single) or outer margin (grid, index), mm.
    #[arg(long, default_value_t = 0.0)]
    pub border: f64,
    /// Bleed past the paper edge, mm (default: the paper's, 2 on SELPHY sizes).
    #[arg(long)]
    pub bleed: Option<f64>,
    /// auto, portrait or landscape.
    #[arg(long, default_value = "auto")]
    pub orientation: String,
    /// Never turn a frame to fit its print.
    #[arg(long)]
    pub no_rotate: bool,
    /// No cut marks on grid sheets.
    #[arg(long)]
    pub no_cut_marks: bool,
    /// Caption under each print (needs a border or gap): %frame%, %no%, %roll%.
    #[arg(long, default_value = "")]
    pub caption: String,
    /// Prints of each frame (single, grid).
    #[arg(long, default_value_t = 1)]
    pub copies: usize,
    /// Every frame, not only those marked Use.
    #[arg(long)]
    pub all: bool,
    /// JPEG quality.
    #[arg(long, default_value_t = 95)]
    pub quality: u8,
    /// Output directory (default <stem>_print beside the roll).
    #[arg(long)]
    pub out: Option<PathBuf>,
}

fn paper(id: &str) -> Result<print::Paper> {
    print::paper(id).ok_or_else(|| {
        let ids: Vec<&str> = print::PAPERS.iter().map(|p| p.id).collect();
        anyhow!("unknown paper {id:?}; known: {}", ids.join(", "))
    })
}

fn sheet(o: &Opts) -> Result<Sheet> {
    let p = paper(&o.paper)?;
    let layout = match o.layout.to_ascii_lowercase().as_str() {
        "single" => Layout::Single,
        "grid" => {
            let c = paper(&o.cell)?;
            Layout::Grid { cell_w_mm: c.w_mm, cell_h_mm: c.h_mm, gap_mm: 0.0 }
        }
        "index" => Layout::Index { cols: o.cols },
        other => bail!("unknown layout {other:?}: single, grid or index"),
    };
    let mut s = Sheet::new(p, layout);
    if let Some(f) = &o.fit {
        s.fit = match f.to_ascii_lowercase().as_str() {
            "fill" => Fit::Fill,
            "fit" => Fit::Fit,
            other => bail!("unknown fit {other:?}: fill or fit"),
        };
    }
    s.orientation = match o.orientation.to_ascii_lowercase().as_str() {
        "auto" => Orientation::Auto,
        "portrait" => Orientation::Portrait,
        "landscape" => Orientation::Landscape,
        other => bail!("unknown orientation {other:?}: auto, portrait or landscape"),
    };
    s.border_mm = o.border;
    if let Some(b) = o.bleed {
        s.bleed_mm = b;
    }
    s.auto_rotate = !o.no_rotate;
    s.cut_marks = !o.no_cut_marks;
    Ok(s)
}

pub fn run(path: &Path, o: &Opts) -> Result<()> {
    let sheet = sheet(o)?;
    let edits = roll::read_edits(path).with_context(|| format!("edits of {}", path.display()))?;
    let (format, even) = edits.as_ref().map_or((Default::default(), true), |e| (e.format, e.even_light));
    let roll = Roll::open(path, &OpenOpts { format, no_flatten: !even, ..OpenOpts::default() })
        .with_context(|| format!("open {}", path.display()))?;
    let a = roll.analyse(None)?;
    let e = edits.unwrap_or_else(|| Edits::from_framing(&a.framing));
    // The film's speed for the saved noise reduction: the chosen film's, else its code's.
    let code = match e.film {
        roll::FilmChoice::Code(p, g, _) => Some((p, g)),
        roll::FilmChoice::FromScan => roll.parts.iter().find_map(|p| p.film_code().0).and_then(|(p, g)| Some((u8::try_from(p).ok()?, u8::try_from(g).ok()?))),
        _ => None,
    };
    let iso = e.film.chosen().and_then(|n| n.iso).or_else(|| {
        let (p, g) = code?;
        repak_lab::session::dx::ProdTable::bundled().ok()?.iso(p, g)
    });
    // Labels over the whole shown order (as the contact sheet numbers them), then the used frames.
    let order = e.order.apply(&e.boxes, &roll.dirs);
    let boxes: Vec<_> = order.iter().map(|&i| e.boxes[i]).collect();
    let labels = roll::frame_labels(roll.dx_list().as_deref(), &boxes);
    let shown: Vec<(usize, String)> =
        order.iter().zip(labels).filter(|(i, _)| o.all || e.boxes[**i].include).map(|(&i, l)| (i, l)).collect();
    if shown.is_empty() {
        bail!("no frames to print (none marked Use; --all prints every frame)");
    }
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let frames: Vec<print::Frame> = shown
        .iter()
        .enumerate()
        .map(|(n, (i, label))| {
            let b = &e.boxes[*i];
            let (w, h) = print::Frame::size_for(b.lines(), b.pixels(), e.orient_of(*i, &roll.dirs).quarter_turns % 2 == 1);
            let caption = o.caption.replace("%frame%", label).replace("%roll%", &stem).replace("%no%", &format!("{:02}", n + 1));
            print::Frame { w, h, label: label.clone(), caption, copies: o.copies.max(1) }
        })
        .collect();
    let header = format!("{stem}  \u{b7}  {} frames", frames.len());
    let plan = print::plan(&sheet, &frames, &header).map_err(|e| anyhow!(e))?;
    for n in &plan.notes {
        println!("note: {n}");
    }

    let out = o.out.clone().unwrap_or_else(|| repak_lab::pack::beside(path, "print"));
    std::fs::create_dir_all(&out).with_context(|| format!("create {}", out.display()))?;
    let mut used = HashSet::new();
    let mut last = print::LastFrame::default();
    for (k, page) in plan.pages.iter().enumerate() {
        let img = print::compose_shared(page, |cell| {
            let (i, f) = (shown[cell.frame].0, &frames[cell.frame]);
            let scale = cell.scale_for(f.w, f.h);
            last.get(cell.frame, scale, || {
                roll.frame_rgb8(&e.boxes[i], &a.render, scale, e.orient_of(i, &roll.dirs), None, &e.adjust_of(i), iso)
                    .map_err(|e| e.to_string())
            })
        })
        .map_err(|e| anyhow!(e))?;
        let base = match sheet.layout {
            Layout::Single => format!("{}_print", frames[page.cells[0].frame].label),
            Layout::Grid { .. } => format!("sheet_{:02}_print", k + 1),
            Layout::Index { .. } => format!("index_{:02}", k + 1),
        };
        let mut name = format!("{base}.jpg");
        let mut n = 2;
        while !used.insert(name.clone()) {
            name = format!("{base}_{n}.jpg");
            n += 1;
        }
        let file = out.join(&name);
        let part = out.join(format!("{name}.part"));
        let f = std::fs::File::create(&part).with_context(|| format!("create {}", part.display()))?;
        roll::export::jpeg8(std::io::BufWriter::new(f), img.w, img.h, &img.rgb, false, o.quality, Some(sheet.dpi as u16), None)
            .with_context(|| format!("write {}", part.display()))?;
        std::fs::rename(&part, &file).with_context(|| format!("rename to {}", file.display()))?;
        println!("{} ({} x {} px)", file.display(), img.w, img.h);
    }
    println!(
        "{} page(s) on {} at {} dpi, {} frame(s), plain colour",
        plan.pages.len(),
        sheet.paper.name,
        sheet.dpi,
        frames.len()
    );
    Ok(())
}
