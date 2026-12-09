# IR dust and scratch cleaning

**Superseded 2026-12-09 (ice-port):** the cleaning is now Kodak's Digital ICE, reimplemented
from our description in `docs/re/ice.md` (`crates/pakon-fx35/src/ice.rs`, driven by
`crates/pakon-fx35/src/ir.rs` on each frame rectangle; same entry points: `ir`,
`frames --ir-clean`, the GUI's Roll view and export). The mask + directional fill described
below has been removed from the code; this text is kept as the record of our IR measurements
(film-base levels, registration). Input as TLB builds it: R, G, B through TLB's 14-bit
correction, IR through the same correction with its own tables, IR line j = R line j.

Original status 2026-12-09: library `crates/pakon-fx35/src/ir.rs`, CLI `ir <scan dir>` and `frames <scan dir> --ir-clean`
(`crates/pakon-fx35-cli/src/ir.rs`). Offline only; no GUI yet. Our own algorithm in the spirit of Digital ICE, not
Kodak's (nothing of TLB's or the PakonIma DLLs' cleaning was consulted). Scans: Base 4 + IR only (the only IR mode
built, docs/design/session.md §11.9a).

Faithful-raw rule: `strip.raw` and `strip-ir.raw` are only read. `frames --ir-clean` writes the usual
`frame_NN.tif/png` unchanged and, in addition, `frame_NN_clean.tif/png` and `frame_NN_mask.png`, plus `ir-clean.txt`.

## Measured on work/captures/b4ir-1 (F-135 Plus, Fuji 200, 6442 lines)

[V] = measured on this capture; [I] = inference.

| What | Finding |
|---|---|
| IR tables [V] | `dark_ir.u16` 289..304 (like `dark_r`); `bright_ir.u32` the same 16.16 format as `bright_r` (125 << 32 / 128-line sum of bright − dark): `session::scan::correct` brings the open gate to 64000. IR open gate ≈ 36100 raw counts above dark (visible ≈ 58-60k) |
| Corrected IR [V] | ≈ 57900 through the film base (≈ 0.905 of open gate) everywhere; the raw falloff across the line (column medians 25k..36k) is gone after correction (57710..58315); line-to-line sd of the ratio's median 0.0013 |
| Marker [V] | IR samples carry no start-of-line marker bit (sample 0 low bit never set; visible sample 0 always) |
| Registration [V] | IR strip line j lines up with R strip line j (strong IR defects: lowest visible ratio at offset 0, offset −1 nearly equal, i.e. ≈ −0.4 line), G strip line j + 4, B j + 8. So for the registered line j (R j, G j + 4, B j + 8) the IR is strip line j. This **corrects** §11.9a's "IR 2 lines before R" (from run 6) for our stored planes |
| Dye crosstalk into IR [V] | Over picture areas the IR density spans only 0.037..0.052 while R/G/B densities span ≈ 1.6; least squares IR_D = 0.0028 D_R − 0.0013 D_G + 0.0030 D_B + 0.040 (R² 0.63). At most ≈ 0.015 D (≈ 3.5 %), smooth with the picture: below the defect threshold and absorbed by the local-base ratio. **No crosstalk removal** is applied |
| irlag_r/g/b [V/I] | Not dye crosstalk into IR. They are the visible planes with only the IR LED lit (minimum shifted to 300): irlag − 300 ≈ 1.6e-3 of the IR open-gate signal, its shape follows the IR open-gate shape (corr 0.69 per channel) [V]. I.e. IR light reaching the visible channels, the reverse direction; irrelevant for the mask. [I] For the colour path in IR scans this is an additive ≈ 60-130 raw counts on the visible channels, attenuated by the film's IR transmission (≈ 0.9) rather than its visible one: up to ≈ 6-12 % of the signal in the densest areas (raw ≈ 1000). That TLB uses irlag as the visible dark table in IR mode is a guess (min shifted to 300 ≈ the dark level); not decoded, not applied |
| IR noise [V] | ratio of IR to its defect-free local base: clean sd 0.0055; < 0.94: 0.4 % of pixels, < 0.97: 1.1 % |

Measurement scripts: work/ir-clean/analyse.py, analyse2.py, proto_mask.py.

## Algorithm (`pakon_fx35::ir`)

1. Correction: `IrFile::corrected` = `scan::correct(raw, dark_ir, bright_ir)` per sample (16 bits, open gate 64000).
2. Registration: registered line j uses IR strip line j + `IR_LINE_OFFSET` (0).
3. `ratio`: IR / local base, the base = mean of a (2·16+1)² window, first over all samples, then again leaving out
   samples below 0.95 of the first mean and their 2-pixel neighbourhood (fallback: the first mean where fewer than 8
   remain). The local base absorbs the dye crosstalk, line flicker and any residual shading.
4. `mask`: seeds below 0.94 (≈ 11 sd), flood-grown through 8-connected pixels below 0.975, dilated by 2 pixels
   (sub-line registration and the visible blur halo). `Params` holds the five numbers.
5. `inpaint` on the 14-bit corrected visible values (`colour::correct14`, before the colour path): per masked pixel and
   each of four directions (along the film, across, two diagonals) the nearest unmasked pixel on both sides within 32;
   linear interpolation along each span, combined with weights 1 / ((d1 + d2)(1 + Σ|a − b| / 256))², so short spans
   whose ends agree win (across a thin scratch, along an edge). What no direction reaches gets an onion-peel fill
   (mean of filled 8-neighbours, round by round). Sources are only unmasked pixels: deterministic, order-independent.
6. The cleaned 14-bit pixels then take the frame's normal colour path (`colour::Render`, the same fitted display step).

`ir::clean` works on registered lines `[first, last]` with 32 lines of context either side; `ir::defects` gives the
IR planes alone (the `ir` command runs it over the strip in 2048-line chunks).

## Result on b4ir-1

Masked share: whole strip 3.98 %; frames 4.31 / 4.08 / 3.47 / 3.30 % (the dilation multiplies the ≈ 0.4 % seeds);
every masked pixel filled. Before | mask | after crops: work/ir-clean/crop_01..04.png; hairs, dust and long scratches
are gone, picture edges crossing them stay sharp.

Known limits: the fill is smooth (no film grain inside filled areas: visible on large blobs at 100 %); defects not dark
in IR (e.g. emulsion-side marks that do not scatter IR) stay; thresholds are tuned on one Fuji 200 strip; partially
transparent dust is replaced, not gain-corrected (dividing by the IR ratio would keep more detail).

Tests: `ir::tests::synthetic_mask_and_fill` (made-up 48 × 48 frame with an edge, a scratch and a dust blob),
`ir::tests::capture_b4ir_1` (lines 2000-2299 of the capture; skipped when absent).
