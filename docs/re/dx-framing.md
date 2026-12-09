# DX edge code and frame numbers (TLB)

How Kodak's TLB.dll uses the DX codes read during a 135 scan, and how we reproduce it
(`crates/pakon-fx35/src/dxframes.rs`). Labels: **[C]** read from the decompiled code (static analysis
only), **[V]** verified on our captures, **[I]** inferred. The record format and the PIC's reader are in
`pic-firmware.md` §10 and `docs/design/session.md` §11.10; the decode of the 21-bit code in
`work/reports/dx-read.txt`.

## 1. What the DX code is used for [C]

- **Naming only.** TLB places frames from the image alone (capture-scan.md §10, `iFramePictures`); the DX
  positions never move, add or remove a frame box, and the frame count is the image framing's. The DX
  object (`CiDxAndApsHole`) is consulted by the framing only for APS frame holes, never on 135 film.
- **The film code** (product/generation, voted over the codes) goes to the colour setup (`DxCode.txt`,
  ansel.md §6).
- **A transport check**: when at least 34 consecutive half-frame codes were read, the average code spacing
  is compared with the nominal half pitch and handed to the scanner object (logged in `PakonDxLog.txt` as
  "Count, Avg, Expected, Correction = Avg x 1000 / Expected"); what the scanner does with it was not
  followed [C call, I purpose: motor speed statistics].

## 2. The index list (after the scan, `bCreateIndexList` 10015520) [C]

During the scan every type-3 record (21-bit code) is decoded (parity and the must-be-zero bit 13; a failed
code keeps its place with no value) and paired with its type-5 position record: forward reads have the
position first, backward reads (PIC flag bit 7, film entered last frame first, barcode on the bottom
edge) after. Positions of the **top pair** (side mask bit 0) get a constant added (0x695F TLB units) so
that both pairs refer to the same point of the film path. Up to 100 entries `{value, position, inserted,
corrected}` are kept. After the scan:

1. **Repair** (`sub_10014a10`), with h = half the nominal pitch (the code spacing; one code per half
   frame): a gap of 7 h or more is a TMR1 wrap if `gap − 0x10000` is within h/8 of h (fixed), else the
   entry is dropped; starting from the most regular pair, entries closer than 7/8 h to their neighbour are
   dropped and gaps above 9/8 h get `round(gap / h) − 1` inserted entries at h steps (no value, marked
   inserted). Entries are then inserted from the first good code back to the film start and on to 100.
2. **Anchor** (`sub_100144b0`): for each entry with a value, count the other entries whose value equals
   `value + step × (index difference)` (step +1 forward, −1 backward). The entry with the most agreement
   wins; ties go to the entry nearest the middle of the list (searched from the middle down first). At
   least 1 agreeing entry is needed (2 from 24 entries on), else there are no numbers.
3. **Fill** (`sub_100147a0`, `sub_10014820`): every entry's value is forced to the anchor's sequence
   (marked corrected where it changes); missing positions are the neighbour's ± h.
4. **Lines**: `line = (position − FilmFoundOffset) / counts per line`; entries before the film start get
   line 0 and are skipped. Values outside −6 (`XX`) .. 90 end the list. The list is logged to
   `DxCode.txt` ("ID OK In Frame PAR Line").

`FilmFoundOffset` is built from the film-found position (type-7 record of the bottom pair) and the line at
which the scan thread found the film, plus a constant: forward 10617 + 2000 + 3425 = 16042 units, backward
10617 + 2000 − 6000 = 6617 units, with a ±2000-unit window (`uiOffsetCcdTest`, logged as
"FilmFoundDx, FilmFoundOffset, uiOffsetCcdTest(Low/High)") [C constants; the units' scale and the exact
reference line are not decoded, see §3].

## 3. Our mapping, calibrated [V / I]

We use TLB's constants with a scale fitted to our captures: one TLB unit = `pixels / 47 400` strip lines
(Base 16: 0.0422, so the top-pair lead 0x695F = 1138 lines ≈ 13.5 mm; measured from the film's leading
edge reaching the top and bottom pair on three Base-16 scans: 1097, 1125 and 1100 lines [V]). TMR1 counts
one per line read, two per stored line on IR scans (each line is read twice) [V: code spacing 1603 counts
at Base 16, 3206 at Base 16 + IR, 1603 at Base 4 + IR]. So, in stored strip lines:

    line = pos / k + (top pair ? 26975 u : 0) − film_start − (forward ? 16042 u : 6617 u)
    u = pixels / 47 400 lines; k = 2 on IR scans, else 1; film_start = scan.txt `start:` (read line of
    stored line 0)

Residuals (forward reads, top pair; the entry chosen for each frame minus the frame centre, strip lines;
the fourth frame's entry, value 41, is inserted at one half pitch after code 40):

| scan | resolution | codes read | chosen (labels) | chosen − centre |
|---|---|---|---|---|
| hw6-b16 | Base 16 | 35..40 | 35, 37, 39, 41 (17A..20A) | +198, +190, +160, +143 |
| b16ir-1 | Base 16 + IR | 35..40 | 35, 37, 39, 41 | +186, +174, +161, +126 |
| b4ir-1 | Base 4 + IR | 35..40 | 35, 37, 39, 41 | +133, +125, +81, +71 (Base-4 lines) |
| hw6-stop2 | Base 16, stopped | 35..37 | 35, 37 | +186, +540 (second frame cut short by the stop) |

Codes fall every half pitch (±801 lines at Base 16), so any phase error below a quarter pitch picks the same
code; the residuals use under a quarter of that margin. Which code is "right" depends on TLB's reference
line (§2, not fully decoded): the labels above (17A, 18A, 19A, 20A on this test strip) are ours until a
Kodak run with DX codes on the same strip confirms them [I]. Backward reads (barcode down) use the 6617-unit
offset and are not verified against frames (the full barcode-down roll was kept without its strip); the
index list of that roll (76 codes, one TMR1 wrap slip, one misread `0`) comes out as one descending
sequence with 75 codes read [V list only].

Base 8 scans read no DX (session.md §11.10): no numbers.

## 4. Naming a frame (`CiPicture` 10027650, 10026430) [C]

- Every picture starts as value 0x80000000 = **`DX_ERROR`**. Kodak's own saved files on a roll without DX
  were `DX_ERROR`, `DX_ERROR1`, … `DX_ERROR7` (work/reports/kodak-compare.txt): the picture's file name
  defaults to its frame label and the client makes duplicates unique with a counter [C default name;
  I counter, client code not decompiled].
- **Pass 0** (as each picture is created): the entry nearest the frame centre (lines (first + last) / 2)
  names it; the signed distances are summed separately for entries before and after the centre.
- **Pass 1** (all pictures again): if on average the nearest entries lay between L/8 and 3L/8 (L = frame
  length) from the centre on both sides, the centre moves a quarter frame towards the side with more
  entries (back if fewer lay after) and the nearest entry is taken again. If either sum is zero, pass 1
  changes nothing.
- **Label** of value v: `v / 2` as a number, except 0 → `0`, −2 → `00`, −4 → `X`, −6 → `XX`; odd values
  get `A` (35 → `17A`, 36 → `18`, −1 → `00A`). Values below −6 are `DX_ERROR`. (APS strips append P/C/H.)
- The COM interface hands out both the frame name and the number (`pbstrFrameName`, `piFrameNumber`).

## 5. What we built

- Library `dxframes.rs`: `label`, `Geometry` (§3), `index_list` (§2, simplified: one forward repair pass
  from the first code instead of from the most regular pair), `assign` (§4 both passes), `for_dir`.
- CLI `frames`: frames.txt gains `film` (Kodak's label or `DX_ERROR`), `file` (the file stem) and `scan`
  (scan-order index) columns and a line saying where the numbers came from; rows are in film order (§6).
- GUI roll screen: thumbnails and the frame view show "film 17A"; labels are recomputed from the current
  boxes, so a moved or added box is named the TLB way.

## 6. File names and film order (user decisions 2026-12-09)

- **File names** follow Kodak's rule that a picture's default file name is its frame label [C], with our
  prefix: `frame_17A.tif` / `.png` / `.jpg` (and `frame_17A_kodak.png`, `frame_17A_clean.tif`, … wherever
  variants exist). A frame without a label (`DX_ERROR`, or no DX at all) keeps `frame_NN`, NN its place in
  scan order (Kodak would write `DX_ERROR`, `DX_ERROR1`, …: ours differs here). A stem met again in
  display order gets `_2`, `_3`, … (Kodak's client counts on from the bare name, `DX_ERROR1`, [I]); existing
  files in the export folder are never overwritten (the GUI leaves them alone and says so).
  Implemented once in `dxframes::naming`; used by the CLI `frames`, the GUI export and its tests.
- **Film order** is ours: no reordering was found in TLB or tlx (TLB only flips the index list's step for
  a backward read, §2; pictures stay in strip order [C, quick search]). When the index list's values fall
  along the strip (`dxframes::descending`: a roll read backward, barcode down or fed tail first) the GUI
  shows the frames (thumbnails, frame view, next/previous) and exports them in reverse strip order, i.e.
  ascending film numbers; frames.txt lists rows in that order with the scan index kept. Without DX:
  strip order. Presentation only: strip.raw is untouched, the roll balance still sees the frames in strip
  order, and every per-frame edit lives in its box (keyed by geometry), so edits.txt may list the boxes in
  either order and `read_frames_txt` sorts boxes back to strip order. The GUI's strip overview is drawn
  mirrored on such a roll (film order left to right; corrected 2026-12-09, it was in strip order), with
  its box edits mapped back to strip lines (docs/design/gui.md §4.7).
