# Print-ready export

Status, 2026-12-19: R1 (library `print`, CLI `print-sheets`) and R2 (Export dialog) are built. R3 is open.

User decision, 2026-12-19: Repak Lab does not drive printers. It has no system print queues, no IPP and no
direct SELPHY mode. Instead, Export gains a **print-ready** option. It writes JPEG files already laid out
for a chosen paper size at 300 dpi, so the system's print dialog, a lab or the printer's own app only
needs to print them 1:1. The part only this app can do is the rendering and the roll's own information,
such as DX frame numbers for index prints. Printing a JPEG is already well handled on every OS.

The first version has four parts:

- one print per file, in a paper size;
- several prints per sheet, with cut marks;
- an index print (a lab-style contact sheet);
- optional captions.

A direct printer mode can be reconsidered later, only if print-ready JPEGs prove to be cropped or scaled
badly on the SELPHY (the user's printer is a CP1500).

## 1. What it builds on

- Rendering is the export's own (gui.md §4.7): `export::Kd::render` (Kodak path) or `Roll::frame_rgb8`
  (plain path), with the frame's adjustments, IR clean-up and orientation, giving 8-bit sRGB `Rgb8`. A
  print-ready file never differs in colour from a plain JPEG export.
- Frame choice, order and file names are the export's (gui.md §4.7-4.8): the Use or marked frames, in the
  shown order, with names from the `%var%` pattern.
- Source size: Base 16 frames are about 3000 x 2000 px, which is 300 dpi up to about 10 x 6.7 in. Base 8 is
  half that, which is enough for 4x6 and 5x7. The form warns when a print would fall below 200 dpi.

## 2. Library (`repak-lab/src/print/`, pure, no I/O)

```text
Paper     { name, w_mm, h_mm }
Layout    Single | Grid { cols, rows, gap_mm, cut_marks } | Index { cols }
Fit       Fill (crop to the cell) | Fit (whole frame, white border)
Sheet     { paper, layout, fit, border_mm, bleed_mm, auto_rotate, caption: Option<String>, dpi = 300 }
Page      { cells: Vec<Cell { frame, rect_px, rotate, crop }>, marks, captions, header }
```

- `print::plan(sheet, n_frames, copies) -> Vec<Page>`: places the frames on pages, with no pixels involved.
  It is deterministic and is what the unit tests check. Copies come one after another in order.
  `auto_rotate` turns a frame a quarter turn when that fits the cell better. Fill crops about the centre.
- `print::compose(page, frames) -> Rgb8`: draws the page at `paper x dpi` pixels. Each frame is rendered at
  the export scale nearest above its cell, then resampled (Lanczos-3) to the cell. Then come the captions
  (IBM Plex Mono, already shipped with the app), cut marks and the index header.
- **Bleed** (optional, for borderless printers): the page is made larger than the paper by `bleed_mm` on
  every side, and the picture runs into it. This covers a printer's borderless overscan, so nothing that
  matters sits at the edge. The default is 0 mm; the preset for SELPHY Postcard is 2 mm per side, until it
  is measured on the CP1500 (§5).

### 2.1 Paper presets

| Name | mm | Notes |
|---|---|---|
| 4x6 | 101.6 x 152.4 | 1.50: a 3:2 frame fits exactly |
| 5x7, 8x10, 3.5x5 | standard | |
| A6, A5, A4, Letter | ISO / US | For grids and index sheets |
| SELPHY Postcard | 100 x 148 | 1181 x 1748 px at 300 dpi; a 3:2 frame loses 1.3 % with Fill |
| SELPHY L | 89 x 119 | 1.34; defaults to Fit, because Fill crops about 11 % of a 3:2 frame |
| SELPHY Card | 54 x 86 | |
| SELPHY Square | 54 x 54 | |

The SELPHY sizes are Canon's published printable sizes, and the printer prints at 300 x 300 dpi.

### 2.2 Layouts

- **Single.** One print per file, Fill or Fit, with an optional white border.
- **Grid.** Presets per sheet: 2 x 4x6 on A4/Letter, 4 x 3.5x5 on A4/Letter, and 2 x Card on Postcard. Cut
  marks go in the gaps.
- **Index.** All chosen frames on one or more sheets, each labelled with its DX label, else `#N` (as the
  contact sheet does). A header line gives the roll name, film, date and frame count. On a 4x6 or Postcard
  sheet this is a classic lab index print of 20 to 24 frames.
- **Captions.** Optional, in the border or under the frame, built from the export's `%var%` fields
  (`export::expand`). With Fill and no border there is nowhere to put one, and the form says so.

## 3. Export dialog

A new file type, **Print-ready JPEG**, sits beside JPEG, TIFF and PNG, and shows its own section when it is
chosen:

- Paper (§2.1).
- Layout: Single, a Grid preset or Index.
- Fill or Fit, and Border in mm.
- Bleed in mm (preset by paper).
- Caption pattern (empty means none).
- Copies.
- A small preview of page 1 of N.

The files go into the export folder:

- Single: names from the usual pattern, plus `_print` (`_print_2`, … for copies).
- Grid: `<roll>_sheet_NN.jpg`.
- Index: `<roll>_index_NN.jpg`.

Each file is a JPEG at quality 95 with 300 dpi in the JFIF header. It is written as `.part` and renamed,
under the same Replace/Skip rule as other exports. `export.txt` lists the sheet settings. Settings are saved
in `settings.toml` as flat `print_*` keys.

After an export that wrote print-ready files, the result line offers **Open folder**. Opening the files in
the OS's own print dialog (Windows `print` verb, macOS `open`, Linux `xdg-open`) is a small optional extra,
not part of the first step.

### 3.1 As built (R2)

- **Panel.** The PRINT tile (pages, 300 dpi) sits beside JPEG, TIFF and PNG. Turning it on widens the
  dialog to 1000 px and shows the print panel on the right (`PrintPanel` in ui/roll.slint). The panel has:
  - the paper, picked from a list that can be filtered by typing, e.g. "selphy";
  - the layout: One per page, Grid or Index;
  - the grid print size: 3.5x5, 4x6, 5x7 or SELPHY Card;
  - Fill or Fit;
  - the white border (Margin for grid and index sheets), 0 to 20 mm;
  - the bleed, 0 to 5 mm;
  - the copies of each frame, 1 to 10;
  - the caption pattern;
  - frames across for an index sheet, 3 to 10;
  - a preview of page 1 with the page count, size and the plan's notes (amber when there are any).
- **Frames.** The dialog's Frames choice applies to every export, files and pages alike. Selected means
  the frames marked in the contact sheet when two or more are marked, else the selected frame (changed
  2026-12-19; before, it was always the one selected frame). The previews follow the choice.
- **Paper defaults.** Picking a paper sets the bleed to the paper's preset. SELPHY L also switches to Fit.
- **Preview.** Drawn by `print::compose` at about 480 px from the film reel's thumbnails. A frame whose
  thumbnail is not made yet shows grey.
- **Export job.** `ExportJob::print` (`export::PrintJob`) holds the job. The pages are written after the
  frame files, in the same run and on the same progress bar ("Print page k of N").
- **Rendering.** Each frame uses the rendering its 8-bit files get: Kodak where the roll balance holds it,
  else plain. It also gets the IR clean-up, the frame's adjustments and its orientation. Each cell is
  rendered at the export scale nearest above the cell's size. Copies reuse the frame just rendered.
- **Metadata.** Every page carries the film's name and ISO. A single print also carries its frame label.
- **Existing files.** `existing_targets` lists the print pages too, so the Replace / Skip existing question
  covers them.
- **Settings.** Saved at close: `print_paper`, `print_layout`, `print_fit`, `print_border`,
  `print_bleed`, `print_cell`, `print_cols`, `print_copies`, `print_caption`. The PRINT tile itself is not
  remembered, like the other file types.
- **Not covered.** The automatic export after a scan writes no print pages, and Open folder is not built.
- **Development.** The script action `print:LAYOUT:PAPER[:CAPTION]` turns the panel on, for screenshots
  with `--simulate`.

## 4. CLI

`print-sheets` is an offline command like `frames`. It is used to test and to look at pages at 100 %
without the GUI:

```text
print-sheets <roll.fx35> [--paper 4x6] [--layout single|grid|index] [--cell 4x6] [--cols 6]
             [--fit fill|fit] [--border MM] [--bleed MM] [--orientation auto|portrait|landscape]
             [--no-rotate] [--no-cut-marks] [--caption "%frame%"] [--copies N] [--all] [--quality 95]
             [--out <dir>]
```

- The frames, their order, orientation, Use marks and adjustments come from edits.toml, else from the
  automatic framing.
- Colour is the plain rendering only, without IR clean-up. The Kodak path comes with the GUI export (R2).
- Files go to `<stem>_print/` beside the roll.

### 4.1 As built (R1)

`print::plan` works on pixels at the sheet's dpi. Each page is the paper plus the bleed on every side.

- **Single.** Fill with no border runs into the bleed; a border is measured from the paper edge.
- **Grid.** Tries both page and cell orientations and keeps the one with the most prints. The grid
  keeps a margin of at least 5 mm. When there are captions, the gap between rows widens to fit them.
- **Index.** Margin 3 mm, gap 1.5 mm. Cells are 3:2, the way round most frames are.
- **Captions.** Set just below the picture. Where there is no room, a note says so.
- **Notes.** A frame printed below 200 dpi gets a note.

`print::compose` asks for each cell's frame at the export scale nearest above `Cell::need`. It then
resamples with Lanczos-3, so each picture lands at device pixels 1:1.

`roll::export::jpeg8` writes a baseline JPEG with the dpi in its JFIF header (and, from the GUI,
the export's EXIF/XMP metadata).

`roll::frame_labels`, moved from the GUI, gives the DX labels.

On the 38-frame test roll `2026-12-10_2245`, a 4x6 index came to 2 sheets of 24 frames, in about 4 s
for the whole command (release build).

## 5. Milestones

| | What | Evidence of done |
|---|---|---|
| R1 (done 2026-12-19) | Library `print`: presets, `plan`, `compose`, captions, cut marks, index header, bleed; CLI `print-sheets` | Unit tests on `plan` (counts, rotation, crop maths, grid and index paging); pages viewed at 100 % |
| R2 (done 2026-12-19) | Export dialog: Print-ready JPEG with preview, settings saved | Screenshots with `--simulate` |
| R3 | SELPHY check by the user: a Postcard single print and an index print through the OS print dialog / AirPrint at "actual size"; measure the overscan and set the SELPHY bleed preset from it | Two prints; preset updated in this doc |
