# Frame geometry: picture formats, skew, light across the line (ours)

Image-geometry findings and features beyond the original's framing (docs/re/capture-scan.md §10). Code:
`crates/repak-lab/src/frames.rs` (`Kind`, `Choice`, `find_layout`), `roll/analysis.rs`
(`OpenOpts::format`), CLI `frames --format ...`. The even-light correction of §3 was removed
(user decision 2026-12-25); its measurements stay here.
Measurements: work/reports/frame-geometry.txt (scripts under work/agent_frame-geometry/).
Tags: [V] measured on our scans, [I] inferred / our choice, [C] read in Kodak's code.

## 0. What Kodak does [C]

TLB and tlx frame one 35 mm picture size only: tlx's `FRAME_SIZES_000` has a `_35` entry per
resolution (3000 x 2000 at Base 16, 2250 x 1500 at Base 8, 1500 x 1000 at Base 4) and a `_24` entry
(APS). Its `FRAME_TYPE_000` (`PRINT_ASPECT_RATIO_H/P/C`) and PakonIMAu's "bIsPanoramic" / PAR flag
are APS print formats (H, panoramic P, classic C crops of the APS frame), not 35 mm panoramas.
`STRIP_MODE_000` is full roll or 4/5/6-frame strips. No half-frame or XPan support exists, so §1 is
our own design. The DX frame labels (docs/re/dx-framing.md §4) already come in half-frame steps.

Changes to Kodak's framing itself (2026-12-20, two B&W rolls; `frames.rs`):
- A picture run that touches the inch TLB skips at either end of a long strip is cut there and
  is not taken as a picture (`find_pictures`, `cut`). On a roll fed tail first, the visible part
  of the fogged black leader was one frame long and became the first "picture"; the 15 frames
  filled in between it and the first real one got a pitch of 3128 lines instead of the camera's
  3208 and drifted up to a third of a frame. (A first try, never counting near-opaque lines as
  picture, was wrong: a dense real frame on the next roll read fully opaque too.)
- TLB never frames into the skipped inch, so a first or last picture there was lost. While two
  thirds of a frame fits beyond the outermost frame and at least half of it reads as picture,
  one more frame goes there at the strip's median pitch (`extend_ends`, `Found::Edge`). The line
  means cannot tell a dense end frame from a fogged leader or taped tail, so these boxes start
  unticked (`Edits::from_framing`).
- A frame of another format (a panorama among full frames, or the other way round) replaces at
  most as many main-format frames as fit in its length plus one: a panorama-long run made of two
  pictures and their gap swallowed three full frames.

## 1. Picture formats: full, half frame, XPan

| format | picture along the film | pitch | Base 16 length / pitch (lines) |
|---|---|---|---|
| `full` (TLB) | 36 mm | 38 mm (8 perforations) | 3000 / 3206 |
| `half` | 18 mm (portrait 18 x 24) | 19 mm (4 perforations) | 1500 / 1603 |
| `xpan` | 65 mm (24 x 65) | 68 mm [I] | 5416 / 5737 |

The length and pitch are the full frame's scaled by these ratios (`Kind::scale`), at every
resolution. The XPan pitch is our assumption (frame plus a ~3 mm gap); it only matters for frames
placed without their own picture run (between found frames, towards the ends).

- **Per format** the original's framing runs unchanged (`frames::find` with that format's length and
  pitch: threshold tuning, nice pictures, in-between and end placement), and its *nominal picture
  runs* are counted (runs 95..115 % of the format's length at its own tuned threshold).
- **Main format** (`find_layout`, `--format auto`, the default): full, unless half frame or XPan
  has more than 1.5 times as many nominal runs as full, and at least three. Counts, not covered
  film: a lowered threshold can join two half frames into one full-length run (measured: a
  recombined half-frame strip gave 69 half and 32 full nominal runs).
- **Mixed rolls** (Auto only; full and XPan, as an XPan camera switches between them): a run of
  nominal length for the other format replaces the main framing's frames over it (overlap more
  than a quarter of the shorter frame) only when all of those were filled in *between* two found
  pictures. Never at the strip ends: on our roll 2026-12-08_2225 the fogged leader joined to the
  first picture forms an XPan-length run, and an earlier rule without this limit replaced the two
  leader frames there. Half frames do not mix.
- **Forced** (`--format full|half|xpan`): one format for the whole strip; `full` is exactly the
  original's framing.
- Frames keep the full line width (the 2000-px line covers 23.7 mm across, inside the 24 mm picture
  height of every format). A half frame is exported 1500 x 2000 at Base 16 (portrait as scanned);
  an XPan 5416 x 2000.
- **DX labels**: unchanged Kodak rule, the half-frame code nearest the frame centre. The DX code
  marks every 19 mm (`17`, `17A`, `18`, ...), so half frames get one label each (`17`, `17A`); an XPan
  frame gets the label at its centre. [I: follows from the rule; no real half-frame roll checked.]
- frames.toml (CLI `frames`): a `format (ours)` line in its `notes` (choice, main format, nominal runs
  per format) and `picture_format` per `[[frame]]`. GUI (2026-12-10, gui.md §4.8): the Roll section's
  `Frame format` Auto / Full / Half / XPan, saved per roll in edits.toml (`picture_format`, absent =
  auto), opens the roll again with
  `OpenOpts::format` and frames it again; the roll info shows `Analysis::kind` and the counts of
  other formats in `Analysis::kinds`.

Verified [V] on the three full rolls 2026-12-08_2225, _2234 (Base 16) and 2026-12-10_2245 (Base 8),
scan5 and hw6-b16: Auto gives exactly the original's frames (frames 35-36 nominal full runs against
1-2 half and 1 XPan). Recombined from those rolls' own framing statistic (test
`real_rolls_and_recombined_strips`, `--ignored`): every nice picture cut into two halves with a
10-framing-line gap is recognised as half frame (70-76 pictures, 69-72 nominal); one and most of
the next picture joined without their gap is recognised as XPan with one frame each (17-19). A
synthetic mixed roll (21 full, 3 XPan) is cut correctly. **Not yet verified on real half-frame or
XPan film.**

## 2. Skew and line drift: measured, not corrected

On clean frame edges (edge position fitted per band of 1/20 of the line, fit rms under 1.5 lines)
[V]:

| roll | edges | shift of the edge across the whole line (lines) | IQR | sd |
|---|---|---|---|---|
| 2026-12-08_2225, Base 16 (2000 px) | 33 | median -0.15 | -1.79..1.18 | 2.40 |
| 2026-12-08_2234, Base 16 | 34 | median 0.03 | -1.72..1.24 | 2.31 |
| 2026-12-10_2245, Base 8 (1500 px) | 39 | median 0.00 | -1.94..0.80 | 2.25 |

The end edge and the start edge of the same frame differ by as much as edges differ in general (sd
2.2-2.6 lines), so the scatter is measurement noise from picture content at the edges, not a rotated
frame; thirds of each roll agree within 1.2 lines. A 1-line shift over 2000 px is 0.03 degrees.
Colour line phase after the integer registration: G-R and B-G within +-0.43 lines (sd ~0.9).
Pitch along the rolls 3208-3212 lines (Base 16), no trend beyond ~0.2 %. **No deskew**: on this
unit there is nothing to correct; a correction would only add resampling blur. Revisit if a unit
or a damaged film shows edge shifts of several lines.

## 3. Light across the line (the even-light correction, removed)

**Removed 2026-12-25 (user decision):** the even-light correction below (`flat.rs`, the Roll screen's
"Even light (plain colour)" switch, `--no-flatten`, `even_light` in edits.toml) is gone; Kodak's
software has no such step, and the Kodak path never used it. Plain colour now shows the scan's own
correction. edits.toml files with `even_light` still read (the key is passed over). The findings
and the design as it was are kept for reference.

After the scan's own dark/bright correction (measured on the open gate) the clear film base in the
gaps between frames is not flat [V]: a smooth bowl, 1.000 in the middle, outer twentieth of the line
G 0.965-0.980 and R/B 0.94-0.97 of the centre, falling over about the outer quarter on each side;
the outermost ~5 px come back up to ~0.99. Same shape on all three rolls and both resolutions,
deepest in the middle third of each roll (by ~1 %). No narrow dip (no gate-lip shadow): a broad
falloff that the open-gate calibration does not see. Cause not known [I: light path with film in the
gate differs from the open gate].

Correction (`flat.rs`, colour negative only, on by default, `--no-flatten` / `OpenOpts::no_flatten`
off; GUI: the Roll section's `Even light (plain colour)` check, saved per roll as `even_light = false` in
edits.toml when off, gui.md §4.8):
- Sample up to 2000 registered lines evenly, corrected with the scan's tables. A line is film base
  when each of 20 bands is at least 0.9 x that band's 99th percentile over the sample, and the 99th
  percentile is at least 1.2 x the band's median line (the base must stand out; our rolls ~1.5).
  At least 40 such lines.
- Per pixel and channel the median over those lines (dust drops out), a box average over 1/40 of
  the line, normalised to the median of the middle half; gain = 1 / profile, refused (no
  correction) if any gain is outside 1/1.15..1.15.
- **Plain rendering only** (`Flat::x14` on the 14-bit corrected values): `frame_NN.tif/png`,
  `Roll::frame_x` (GUI frame view and plain export) and the GUI strip overview. Never on TLB's 12-bit
  output, which the Kodak-style rendering starts from (`--kodak12`, `--kodak`, the GUI's
  `export::frame12` via `Roll::box_x14`): that path stays Kodak-exact, also outside Kodak's falloff
  exposure band (see the comparison below). The framing statistic and the display fit use the scan's
  own correction too, so the framing is the original's; strip.raw is never changed.
- frames.toml's `notes` (and the CLI's output) say whether it ran and the edge levels it removed.

A multiplicative correction assumes the falloff scales the picture as it scales the base [I]. Slides
(unexposed film is black) and strips without visible base get none. Not applied yet: the CLI's
`--ir-clean` images (`frame_NN_clean`) are made without it.

### 3.1 Not Kodak's lens falloff (comparison, 2026-12-10)

Kodak's Ansel lens-falloff step (docs/re/ansel.md §10, `render/falloff.rs`: cos⁴ model, stops 0.70,
scale 1250, gated by the scene exposure level −0.5..7.0) works on TLB's 12-bit output. Our bowl in
the same units (film base of the gaps through TLB's density LUT and the unit's NegMatrix,
work/agent_frame-geometry/compare_falloff.py; + = denser) along the line at the frame's middle
(dx = 0) [V for ours, C for Kodak's formula]:

| position across the line | ours, Base 16 (2225) R/G/B | ours, Base 8 (2245) R/G/B | Kodak at dx = 0 | Kodak at the frame's end (corner column) |
|---|---|---|---|---|
| centre | ~0 | ~0 | 0 | 94 |
| 1/4 of the line from the centre (dy 500 / 375) | 6 / 7 / 10 | 1 / 1 / 3 | 11 | 104 |
| 0.3 of the line from the centre (dy 600) | 5 / 6 / 7 | 13 / 14 / 23 | 16 / 28 | 108 / 118 |
| line end (dy 1000 / 750) | 20-29 / 12-24 / 25-36 | 6-20 / 3-13 / 7-27 | 44 | 131 |

- **Same sign, so not a correction of each other**: both make the line ends *denser* in TLB's
  12-bit values. Kodak adds density away from the centre to undo a camera lens's thin corners; our
  scanner bowl already adds density at the line ends. On the Kodak path Kodak's falloff therefore
  does not remove the bowl, it adds to it; flattening would not be "corrected twice".
- **Different shape**: the bowl depends only on the position across the line and is the same in
  every column of the frame, steep near the line ends; Kodak's correction is radial from the frame
  centre, three times stronger at the corners (131) than at the middle of the long edges (44), and
  zero along the centre row.
- **Rule**: the Kodak path is never flattened. Kodak's own scanner may well show the same bowl in
  the output Kodak's rendering was tuned on, and the Kodak path's job is to match Kodak's output, so
  its input stays TLB's 12-bit as scanned. The even-light step is ours and belongs to the plain path,
  where nothing else corrects it.
