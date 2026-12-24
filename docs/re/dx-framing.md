# DX edge code and frame numbers (TLB)

How Kodak's TLB.dll uses the DX codes read during a 135 scan, and how we reproduce it
(`crates/repak-lab/src/dxframes.rs`). Labels: **[C]** read from the decompiled code (static analysis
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

    line = pos / k + (top pair ? 26975 u : 0) − film_start − (forward ? 16042 u : 6617 u) + (forward ? +h : −h)
    u = pixels / 47 400 lines; k = 2 on IR scans, else 1; film_start = scan.toml `[scan] film_start_line`
    (read line of stored line 0; scan.txt `start:` before 2026-12-11); h = pitch / 2 (one code spacing), added 2026-12-10, below

**Calibration against the film edge (2026-12-10) [V film, one roll].** Without the `±h` term every frame was
named one half frame too high in film order. Ground truth: on the barcode-down Portra 160 roll scanned
2026-12-10 at Base 8 + IR (76 backward codes, bottom pair), the user read the printed numbers on the film:
"3" above the first of the two "NO ENTRY" frames, "4" above the second; we had named them 3A and 4A (the
whole roll 00A, 0A, 1A .. 36A). With the term they are 3 and 4, and the roll reads 00, 0, 1 .. 36 in film
order (test `dxframes::barcode_down_roll_matches_the_film_edge`, on a copy under work/, skipped where absent).
The term moves every entry one code spacing towards the film's tail end (along the strip on a forward
read, against it on a backward read), i.e. each code names the half-frame position one code behind it in
film order. On the uniform index list this is exactly the same as naming every entry value − 1, in both
reading directions and both naming passes (the distances `assign` sums are unchanged); only the list's
ends (extension to the strip ends, the −6..90 window) differ by one entry.
Why the shift is direction dependent [I]: a common error in the reference line (film_start versus the
type-7 film-found record) or in the unit scale would move both directions the same way in strip lines, and
the measured offsets rule that out as the cause: the bottom pair's film-found record lies a fixed distance
after `film_start` in every capture (869, 873, 852 Base-16-equivalent lines on hw6-b16, b16ir-1, b4ir-1;
888 on the backward roll), and the stagger (scale) is measured (above). A common shift that makes the
backward roll right would name the forward test strip 18..21, the direction-dependent one names it 17..20.
**Forward direction checked on the film (2026-12-11):** the Fuji test strip's first frame has `17` printed
on the edge at its leading side and `17A` (smaller) at its trailing side, so the frame lies between 17 and
17A and its label is 17, as this calibration gives. Both directions now agree with the printed edge.

Residuals with the calibration (the entry chosen for each frame minus the frame centre, strip lines; on the
forward strips the fourth frame's entry is inserted at one half pitch after the last code read):

| scan | resolution | codes read | chosen (labels) | chosen − centre |
|---|---|---|---|---|
| hw6-b16 | Base 16 | 35..40 | 34, 36, 38, 40 (17..20) | +198, +190, +160, +143 |
| b16ir-1 | Base 16 + IR | 35..40 | 34, 36, 38, 40 | +186, +174, +161, +126 |
| b4ir-1 | Base 4 + IR | 35..40 | 34, 36, 38, 40 | +133, +125, +81, +71 (Base-4 lines) |
| 2026-12-10_2245 (backward) | Base 8 + IR | 76 codes | −2, 0, 2 .. 72 (00, 0, 1 .. 36) | −470 .. −670, drifting along the roll (pass 0 picks them; h = 1202) |

Before the calibration the same tables gave 35, 37, 39, 41 (17A..20A) with the same residuals forward, and on
the backward roll 7 / 8 (3A / 4A) on the NO ENTRY frames. Codes fall every half pitch (±801 lines at Base 16),
so any phase error below a quarter pitch picks the same code. On the backward roll the chosen entries lie
0.4 h from the frame centres (the next entry 0.6 h on the other side), so the backward phase has less margin
than the forward one; the drift (about 200 lines over 90 000) is the transport, not the mapping [I].

**Backward shift reduced to a quarter spacing (2026-12-11) [V film, two rolls].** The first cut-strips roll
(2026-12-11_1815, Base 16 + IR, ten strips each read backward, another camera) came out one half frame low
with the −h term: every frame an `A` (00A, XA, XXA on the first strip). A flatbed scan of that strip and the
user's reading settle the convention: the bold whole number at a frame's leading edge is its number, the `A`
lies past the frame's middle; the strip's frames are X (cut off by the leader), 00, 0. Measured from the frame
centre, the entry of the frame's own number lay at −0.94 h on this roll and −0.55 h on 2026-12-10_2245: where
a camera puts its frames against the edge print differs by roll (this camera loads the film half a frame
"late", the user's observation), so no fit to one roll holds. The backward term is now −h/4 (`Geometry::line`,
−pitch/8): both rolls' own numbers lie about 0.2 h from the frame centre (−0.19 h, +0.20 h), well inside the
±0.5 h that picks the same code, and both read as printed (00, 0, 1 .. 36 with 3 / 4 on NO ENTRY; XX, X, 00,
0, 1 .. 35; test `roll::analysis::tests::real_cut_strip_roll_opens_in_film_order`). The forward term stays +h.

Base 8 scans read DX since 2026-12-09 (DX started at every resolution); the 2026-12-10 roll above is one.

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
  from the first code instead of from the most regular pair), `assign` (§4 both passes), `for_dir` / `for_meta` (a strip's scan.toml).
- CLI `frames`: frames.toml has per frame `film` (Kodak's label or `DX_ERROR`), `file` (the file stem) and `scan`
  (scan-order index) and a notes line saying where the numbers came from; frames are in film order (§6).
- GUI roll screen: thumbnails and the frame view show "film 17A"; labels are recomputed from the current
  boxes, so a moved or added box is named the TLB way.

### 5.1 Numbers from our own decoder (2026-12-21) [ours]

When the chip's replies give no index list (black-and-white film, pic-firmware.md §10.4), `Part::dx_numbers` builds it
from our decode of the raw sensor trace (`dxframes::from_ours`). A list from the chip is always used as it is.

- **Units**: a trace position and `film_start_line` are the same count of lines read, on IR scans too, so k = 1 in §3's
  formula. [V] On seven uncut rolls both readers numbered (Base 16, Base 8 + IR, both directions) the same number lies
  within a median of 1-3 lines, and the frame labels are the same.
- **Long gaps are filled**: §2's rule that a gap of 7 h or more is a TMR1 wrap does not apply to a line count.
- **Wrong numbers**: every entry is forced onto the sequence most codes agree with (§2 step 3), so a misread number that
  passes parity cannot name a frame; its position still counts. Codes of another film than the voted one, or read the other
  way round, give no number. More than half of the numbers must agree, else there are none.

**On many backward cut strips the chip's positions are paired one code off; the labels still come out right [V records,
not changed].** Checked by the user (reported 2026-12-24): cut strips fed backward are numbered correctly, so the
pairing and the -h/4 term of §3 stay as they are. The detail, for whoever touches either of them: the PicL
often sends a type-5 position before the first code of a backward strip (2026-12-11_1907 strip_07: type 5 at 8404, code
46, type 5 at 11405). `dx::pair_positions` takes that first position for the first code, so every code of the strip gets
the place of the code before it, one half pitch (about 1600 lines) too early. Our decoder's places show it: 1559-1621
lines apart on four strips of 1907 and on 2026-12-11_1815 strip_08, 2-3 lines on three
others of 1907 (its strip_01 has a TMR1 wrap instead). The full backward rolls are not affected.
This also touches §3: the change of the backward term from -h to -h/4 was made to fit 1815, whose ten
strips all start with such a record (the four full backward rolls checked start with a code); with the pairing right, -h may be correct after all [I]. It would then rename backward
rolls such as 2026-12-20_2156 (all `A` today; that uncut roll's labels have not been checked against its printed
numbers). Change the two only together, and only against printed numbers.

## 6. File names and film order (user decisions 2026-12-09)

- **File names** follow Kodak's rule that a picture's default file name is its frame label [C], with our
  prefix: `frame_17A.tif` / `.png` / `.jpg` (and `frame_17A_kodak.png`, `frame_17A_clean.tif`, … wherever
  variants exist). A frame without a label (`DX_ERROR`, or no DX at all) keeps `frame_NN`, NN its place in
  scan order (Kodak would write `DX_ERROR`, `DX_ERROR1`, …: ours differs here). A stem met again in
  display order gets `_2`, `_3`, … (Kodak's client counts on from the bare name, `DX_ERROR1`, [I]); existing
  files in the export folder are never overwritten (the GUI leaves them alone and says so).
  Implemented once in `dxframes::naming`; used by the CLI `frames`, the GUI export and its tests.
  **GUI, since 2026-12-10** (docs/design/gui.md §4.8): the GUI has a frame order of its own (film order,
  reversed, or the user's), and its unlabelled frames are `frame_NN` with NN their place in the *shown*
  order (`dxframes::stems_shown`), the number its frame list shows; labelled frames are unchanged. Same
  as `naming` in film order of a forward roll or a roll without DX; the CLI keeps `naming`.
- **Film order** is ours: no reordering was found in TLB or tlx (TLB only flips the index list's step for
  a backward read, §2; pictures stay in strip order [C, quick search]). When the index list's values fall
  along the strip (`dxframes::descending`: a roll read backward, barcode down or fed tail first) the GUI
  shows the frames (thumbnails, frame view, next/previous) and exports them in reverse strip order, i.e.
  ascending film numbers; frames.toml lists the frames in that order with the scan index kept. Without DX:
  strip order. Presentation only: strip.raw is untouched, the roll balance still sees the frames in strip
  order, and every per-frame edit lives in its box (keyed by geometry), so edits.toml may list the boxes in
  either order and the loader (`roll::read_frames`, `read_edits`) sorts boxes back to strip order. The GUI's strip overview is drawn
  mirrored on such a roll (film order left to right; corrected 2026-12-09, it was in strip order), with
  its box edits mapped back to strip lines (docs/design/gui.md §4.7).
- **Orientation of a backward roll (user decision 2026-12-10)** [V on the barcode-down roll of 2026-12-10]:
  such a roll is the strip turned 180 degrees in its plane, so its raw frames are left-right mirrors of the
  scene (a "NO ENTRY" sign reads correctly only after mirroring; forward rolls are top-bottom mirrors). A new
  backward roll therefore opens in `Orient::STANDARD_BACKWARD` = STANDARD turned 180 degrees = mirrored only,
  and its frames stand upright and read correctly at once; a saved roll orientation is kept. The overview
  follows the roll orientation (upside down only when the orientation reverses the rows), so on both kinds of
  roll overview, thumbnails and frame view agree (gui.md §4.7). The mirrored overview of backward rolls,
  derived on 2026-12-09 without a real strip [I], is now confirmed by this roll.
