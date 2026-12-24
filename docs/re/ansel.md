# Kodak Ansel: the colour-negative rendering path (CN-Enhanced)

What the original software does to TLB's 12-bit colour-negative planes (`scanner-control.md` §9.5)
before it saves an 8-bit picture, as decoded statically from `PakonIMAu.dll` and the Ansel data
files in the install (`F-X35 COM SERVER/anselinstalldir/dataPathItems/`). Our own description;
the implementation written from it is `crates/repak-lab/src/render/` (overview and what is ours:
`docs/design/session.md` §12). Labels: [C] from code, [D] from the install's data files, [V]
checked on our scan data, [I] inferred.

## 1. Order and defaults [C]

The path's export order fixes the steps; each capability is on or off by the path's declaration:

1. PNR pyramid noise reduction: on in the path, then applied per frame only inside an exposure window of
   the film-speed's parameter file; decoded, §15. It works on the 12-bit planes as TLB hands them over,
   before the balance LUT; the roll analysis (§2) is not fed the filtered image [I].
2. Balance LUT: film LUT (identity file) → SCPLut → shift LUT `clamp(v + T + flesh delta, 0, 4095)`.
   Consecutive same-size LUT operands are cascaded as plain table lookups in export order, with
   no clamping or rounding between stages.
2a. **FUGC** (on in Standard and Premium, every frame; §9a), straight after the balance.
3. Lens falloff (on; gated by the scene exposure level, §10).
4. Auto tone: CNA → DRA → ToneHelper → ContrastAdjust → CITRAS or AST (§11). **Premium only**:
   in Standard the stage does not run.
5. User LUT (contrast/brightness/colour sliders; identity at defaults), unsharp mask (only if the
   client sets a sharpness; off by default).
6. One combined colour transform `rpd.pf` → saturation → B&W effect → `srgb.pf`, 12-bit in, 8-bit
   out (§12).

**Switch list** [C] (the path's capability switches at 100043f0; the quality mode is Standard or
Premium; "1" = on). Corrects the earlier text, which read the Premium switches as always on:

| module | Standard | Premium | note |
|---|---|---|---|
| sba, fos, afterSCPLutSba/Fos | on | on | |
| scplut, filmlut | on | on | the entries are spelled differently from the modules ("scplut" against "scpLut"), and an unknown name is skipped silently, so these two entries have no effect [C]; the modules are declared on |
| flesh, falloff | on | on | |
| fugc | on | on | §9a (earlier text: "off": wrong) |
| noiseTable | on | on | only supplies the table to PNR |
| nra | on | on | never runs, PNR is taken first |
| pnr (not in the list) | on | on | gated by ISO and exposure |
| contrast (not in the list) | on | on | no visible effect in Standard [V] |
| cna, dra, ast, citras, toneHelper | off | on | auto tone is Premium only (§11) |
| area, pfd (pedestal), sharpenAdjust, pan | off | on | Premium only (earlier text: "off"); whether they act also depends on their own analysis, not traced |
| orderOrientation | off | on | Premium only; frame 21 of §13 was probably turned by hand [I] |
| arf, dtt | off | off | |

Off in both modes: arf, dtt (and defect removal).

**No motion-picture film** [D][C] (ecn2 task, 2026-12-11): the product-code table lists consumer still
films only, the install's film-dependent data are per source type (colour negative 35 mm / APS / 110 /
120, colour positive, archive, digital camera) and per consumer film (PNR profiles), and TLB / TLA / tlx /
PakonIMAu name only the film colours colour negative, positive, B&W and B&W C41. Nothing for ECN-2 /
Vision stocks; the only per-film hook on this path is the film LUT of step 2 (identity in the install).
(We had our own ECN-2 path for a while; removed 2026-12-11 by user decision.)

## 2. Scene balance (SBA) over a roll [C]

Inputs per frame: the 12-bit planes; per scene: source type 35 mm negative, metric PD12, the film
base (TLB's 12-bit output of clear film) as Dmin, DX product/gen code (selects the dpi through
`sba.map`; plain 35 mm uses `sba-CN-default.dpi`). TLB never sets the orientation, lighting or user
balance keys: orientation unknown, neutral/colour mode 0.

- **Input picture and blocks** [C] (sba-offset, 2026-12-21). The balance does not read our frame
  but the scene's 376-px analysis image [I for the image argument: the fetch of the 376-px
  StandardAnalysisImage in the order analysis is code, its use by the block step was not followed
  into the callee], and that picture is in **strip order**: TLB's registry value `AnselOrientation`
  (default 0x10E, any positive value becomes 0x10E) makes it pass the across-film extent as width,
  so Ansel's picture is portrait: scan lines down, sensor pixels across, both reversed against our
  frame (our frame turned 270° clockwise, no mirror; `render::strip_order`). The 24 rows × 36
  columns are laid over this portrait picture, and the block loop has its two block sizes swapped
  (outer count = block width, inner = block height, divisor unchanged), so each block averages
  `bw` rows of `bh` pixels from its origin: 6 rows × 15 columns on 251 × 376, overlapping (on a
  landscape 3:2 picture the swap is invisible). Both facts are needed together. Same picture for the
  skin step (§9). Consequence: the balance depends on which end of the film goes in first. [V on
  the 12 reference frames: neutral error rms 36.8 → 23.6 codes; the XP machine's registry was not
  seen, so "default in use there" is I.] Our blocks: `sba::blocks`, clamped to the picture so any
  aspect (half frame, XPan, which Kodak never had) stays inside it; the grid stays 24 × 36.
- **Blocks** (the former reading, kept for the sums). 24 × 36 blocks (H/24 × W/36 pixels each), integer means per
  channel, plus the rotation N = (R+G+B)/√3, GM = (2G−R−B)/√6, ILL = (B−R)/√2, each computed as
  `(x · 100000 ± d/2) / d` with d = 0x2A495, 0x3BCD5, 0x2286D (truncating division).
- **Scene Dmin.** Start from the film base (a channel at or below `minDmin` is reset to 4095), then
  the minimum with each frame's block minima, carried along the roll in scene order.
- **Pass A.** Per frame the feature engine runs in mode 1 (fixed DLL table; busy-block flags,
  frame mean colour, busy-block statistics). With a DX code (§6) and at least `mff` (4) frames FOS computes the roll
  statistics (§6) over the first `maxFramesToFos` (40). Then per frame mode 2 on the same record
  (feature table 0 of the pcode header, selector 1), the pcode model (§3) gives the neutral
  estimate (output 22), the SFS colour estimate along the FOS illuminant line (§5) gives GM/ILL,
  and the shift conversion (§7) gives per-channel shifts S1.
- **SCPLut** (§8) from pass A's FOS slopes; the scene Dmin is mapped through it (`modifyDmin`).
- **Pass B** ("afterSCPLutSba"): the same on the **raw** block means with the mapped Dmin → S2.
  (The SCPLut never touches the blocks: the analysis hands a null LUT to the block builder.)
- **setShifts** (ntd = LUT first pass, ctd = second pass): N from `SCPLut(1550 − S1)`, GM and ILL
  from `1550 − S2`, rotated back to RGB with the same integer rounding: T = 1550 − that.
- **Flesh** (§9) adds one neutral delta to all three: final shifts = T + delta.

## 3. Pcode model files [C]

`sba/Pcode/pcode-dls_1.7`: 16-bit words, big-endian if the first word is 0xFB, else little-endian.
A tagged header (tags 0x0B..0x0F: five 22-word feature-engine tables at struct offsets 0x00, 0x2C,
0x58, 0x84, 0xB0; tags 0x10/0x21: a percentage v of the 864 blocks stored as round(v·864/100) and
the remainder; tags 0x11..0x3B: scalars at offsets 0xE4.., 0x104.., 0x11A..), an 0xFA marker, then
sections 0..7 (only section 7, the programs, is executed). Programs run once each in index order
on a 733-entry input vector, sharing one variable array; programs of type 1 are outputs. The
stack machine: push variable / 32-bit immediate / input; store; add, sub, mul (32-bit wrapping),
truncating division, negate, tanh(x·0.001)·1000, sum/mean/max/min of n values, the six select
comparisons, the (R,G,B) → (ILL, GM, N) rotation, −|x|, dup, swap, boolean comparisons and logic,
and/or, `if` (jump past the first or second case marker) and `switch` (past the n-th case marker
or to the end marker); markers are 9191 / 9292 bracketed by 0xFE.

Inputs 720..732 (set by the SBA before the run): pcwf·10, orientation and film-info bytes (−1 =
unknown), flash flag, ix_pcwf·10, nonFlashAdj·10, two header scalars, selector, two flash inputs.

## 4. Feature engine [C]

Driven by a 22-word table: per-region bit masks choose which of R, G, B, N, GM, ILL feed region
min/max/sum/sum-of-squares statistics (region 0 whole frame; 1..5 from a per-block region-mask
table; 6..9 horizontal and 10..13 vertical bands), 26 histograms (fixed bin counts, offsets and
widths), percentiles (bin walk to round(count·p/100)), "occupied-bin means" (mean index of bins
with more than one block; an empty one fails the frame, Kodak's 0x189D) and modes. Blocks with a
non-zero weight byte (DLL table for orientation unknown; zero on the grid edge) are **busy** when
the N range over their 3 × 3 neighbourhood exceeds a header threshold; in mode 0/2 non-busy
weighted blocks in a hue window (hue class 1..120 in six 20-class sectors) and chroma ring with N
above the mode-1 busy-mean N plus an offset are **candidates**. Busy and candidate blocks feed
weighted-N statistics. The packer writes 34 values per region (mean, min, max, sum, sum of
squares/32, extremes' colours) and the busy/candidate counts, percentiles, occupied-bin means,
modes and the weighted busy mean into the 720 inputs. Mode 1 skips the candidate and colour parts.

## 5. SFS colour estimate [C]

`sba/Sfs/sfsTable35`: six rows `hue_start radius hue_end min_weight`. A 120-entry hue table holds
(radius, minimum weight) over each row's hue range, gaps between rows interpolated with a sine
weighting; a 50 × 83 grid over (GM, ILL) bins of 16 units gets weight
max(100 − round(10·chroma/radius(hue)), min_weight) (integer square root as Kodak's Newton
variant). The estimate: each block's colour relative to the reference (minus the FOS line at its
N when FOS is valid; with |slope| > header limit the line is flat at the order colour) is weighted
by its grid cell; busy blocks within 900 units of neutral and dense blocks within 175 are summed
if at least 30 qualify, else all blocks; the rounded weighted mean plus the line value at the
neutral estimate. Thin frames (many blocks below a density threshold near the roll Dmin) blend
towards the frame mean colour and the Dmin colour with weight wf = round((thin − a)·1000/b).

## 6. FOS roll statistics [C]

fosDmin = per-channel minimum of the frames' Dmin. orderFpo = the roll's reference colour: the
mean of the frames' mean colours (busy-block mean when a frame has more than 10 busy blocks) that
lie within a radius of the Dmin colour, or a saturation-ramp weighted mean, blended with the Dmin
colour; N = Dmin N + 1176. The illuminant line: busy blocks of the inner 22 × 34 grid within a
radius of orderFpo, from frames with enough of them; the principal axis of their RGB scatter
(smallest eigenvalue of the 3 × 3 matrix via the trigonometric cubic solution), expressed as
GM and ILL slopes (×10⁴) and offsets against N. A cubic without three real roots invalidates FOS.

**FOS needs a DX code** [C] (kodak-bali, 2026-12-06). TLB fills the scene record's product and
generation code from the strip's DX getters (TLB `bKcdfsCorrections` 10034a60, the same two calls
that write "Product = …, Specifier = …" to `DxCode.txt`); the scene setup (PakonIMAu 10002290) puts
`productCode` / `genCode` into the scene context only when they are not −1 (−1 = DX not read). The
FOS analyze (1023ff80) looks up `sourceType`, `productCode` and `genCode` before anything else; a
missing key is logged internally and the analyze returns OK with the valid flag (+0x88) clear (the
line fit and the history are never reached). So on a film without a readable DX code the whole order
has no FOS: both SBA passes run without the illuminant line or the thin-frame blend, the SCPLut is
never built (identity), and nothing reaches `PakonErrorLogPI.txt`. [V] Kodak's clean-run output of a
4-frame strip without DX (§13) matches this and not the FOS model. Our renderer follows it: no FOS
unless a DX code is given (`frames --kodak-dx PRODUCT-GEN`).

## 7. Shift conversion [C][V]

From the balance point (N, GM, ILL) and the dpi's fpo (aim), fpa, neu/neo (neutral slopes below/
above the aim), cmm (colour gain ×1000), neutralButton and the neutral constraints: neutral
error, slope-scaled correction, colour departure scaled by cmm, clamp of the neutral move, double
inverse rotation, truncation. Verified against Kodak's own debug dump in the install (DC-Premium:
balance point (3109, −2, 2) → shifts (0, 0, −1)).

## 8. SCPLut [C]

Per-channel film slopes from the FOS GM/ILL slopes (inverse rotation of (1, gm, ill)·√3); the
spread is capped at `slopeDeltaThreshold` (0.30), 70 % of the deviation from 1 is corrected
(`proportionalCorrection`), visual weighting (0.414 R, 0.507 G, 0.079 B) keeps the luminance; zero
pivot: LUT_k[v] = clamp(trunc(c_k·v + 0.5), 0, 4095). Zero slopes give the identity.

## 9. Flesh [C]

CN default dpi (one-dimensional tables, no advanced region analysis). The 376-px analysis image
(raw, not through the SCPLut; in strip order, portrait, as in §2 [C]) plus the setShifts shifts, clipped.
Splice crop [C][V]: a column counts when at least 90 % of its red pixels are above fpo red + fog + 100;
the crop needs 1..55 % such columns, and none fired on the 12 reference frames. Per pixel l = R+G+B, s = R−B,
t = 2G−R−B are binned (offsets 1626/−85/−600, widths 189/17/30, 32 bins) into the three
`condProbTbl-*.tbl` tables; belief = 255·T·S·L (0 below 0.001). Edge mask: Sobel |gx|+|gy| ≥ 400,
4-neighbour clean-up. Threshold: first valley after a peak of the 15-bin-smoothed histogram of
belief/4 over edge pixels (none: 256). Skin = cleaned belief > threshold. Within the central 70 %
(clipAmount 0.30) skin pixels' R+G+B are averaged with a Gaussian centre weight (axialProb 0.25 at
the crop edge): N_f = mean/1.732; delta = trunc(trunc(−(N_f − 2740)·0.69·0.85/1.732) − 0), the same
on all three channels; 0 when the skin fraction is below 0.00625 or the exposure is below −4.

## 9a. FUGC [C][D][V] (fugc-decode, 2026-12-21; ours: `render/fugc.rs`)

Capability analyse 101fc370, export 101f9330, rule 101f82c0. On in Standard and Premium, for every
frame, straight after the balance LUT and before the falloff and everything later.

- **Table** [D]: the capability's dpi says mode RGB, so the map is `fugc-rgb-lutMap.map`. Its only
  active film line is the default, contrast 2.25: `NoShift_fugc-generic0225.lut`. The per-film and
  per-ISO lines are commented out, so DX code, ISO, film type and exposure play no part. The other
  tables belong to the neutral mode or other contrasts and are not reached. The file lists rows
  0..3200 (not 4096) with three equal columns, a header `aTableDmin = 500 500 500`; after
  3200 our port goes on along the diagonal, where the curve already runs (what Kodak's reader puts
  there is not known [I]; zeros would turn balanced values above about 3700 near black).
- **Film base** [C]: d = the roll's film Dmin per channel (12-bit). If any channel is outside 0.2 to
  2 times its aim (500, 1000, 1000: the dpi's `aFilmAimDmin`), all three are replaced by the aims.
  A black-and-white base will often fail this and use the aims [I].
- **Rule per channel** (integers): s = d + shift − 500, shift = the frame's final balance shift
  (flesh delta included). s ≥ 4096: identity. v < s: out = s. Otherwise out = clamp(table[v − s] +
  s, 0, 4095); v − s > 4095 passes v through.
- **Effect**: tones just above the film base go deeper: about −105 codes at the base itself, −80 at
  50 above, −55 at 100, −19 at 200, −6 at 300, −1 from 500 up (the −1 is in the table). Thin frames
  change, dense frames do not.
- **Second step** (101186c0 → 101fa5b0): applies the same table to the 376-px analysis image so that
  the later steps (area, auto tone) see it. It does not change the table and does nothing in
  Standard. Skin detection runs before it, on the image without FUGC.
- **Unused**: the three range metrics are computed (101fa210, 101f8e80) but their multipliers are 0
  in the dpi. Saturation adjustment is off and belongs to the neutral mode only.
- **Check** [V]: with each frame's shifts solved from Kodak's own pixels, the median residual in
  green and blue (12-bit) falls from 21.5/19.0 to 4.6/3.0 on frame 22, 31.2/31.8 to 6.2/2.9 on 24,
  16.1/11.9 to 3.9/2.5 on 23, and is unchanged on frames it should not touch. With our Rust output
  (balance as ours) against Kodak's pictures the mean 8-bit difference of frame 22 goes 13.6 → 5.5,
  frame 24 8.5 → 11.2 and 26 6.9 → 9.7 (they get worse: the FUGC darkening had been hiding a shift
  error, §13), the bali frames stay put (4.6/4.6, 23.7/24.1, 12.3/12.1, 6.2/6.3).

## 10. Lens falloff [C]

NEGATIVE_35, not single-use: scale 1250, max 4095, stops 0.70 (0.8 single-use). For a W × H frame
f = trunc(√(W²+H²) / (2 tan(acos(0.5^(stops/4))))), corr[r] = trunc(1250 log10((f² + r²)/f²)),
r = trunc(distance to (W/2, H/2)); out = in > max − corr ? max : in + corr, all channels. Applied
only when the scene exposure level is within [exposure_min, exposure_max] = [−0.5, 7.0], both
bounds inclusive (x87 compares at 102034b9..102034d1).

**The scene exposure level** [C] (corrects the earlier "not decoded"): a float at CnContext +0x4bc.
analyzeSceneSpecific (10069490) passes ctx +0x4ac to analyzePostBalance (100fdc40), which asks the
"sba" capability (pass A) for it (101241a0): level = (float)(short at SBA impl +0x38fc) × 0.5
(constant 0.5 at 105889b8). That short is slot 0x2d of the SBA output record (impl +0x38a2), filled
in 102ae9d0 as round_half_away((balance N − reference N) × 1190 / 170000), reference N = the dpi
fpo's N (1028b8d0; the FOS reference only with the DLL flag 106bc7d8, 0 in the image). Since
balance N = out22 + reference N, level = 0.5 · round(out22 · 1190 / 170000). The same value goes
to the flesh analysis (100fe37b, its `exposureLimit` −4) and to ToneHelper's EXPOSURE metric
(100fc343 → 101dcc50 reads it into impl +0x128). The falloff analyze (100feade) runs later in
the same 10069490, so it sees the current scene's value. AnsCalcExposureCapability belongs to the
CP (slide) path only (declareCpCommon 100de810); the CN default exposure dpi would give −6 anyway.

Check on Kodak's output of scan8-15v (§13) [V]: levels on our scan are f19 −1.0, f20 0.0, f21 1.0,
f22 −1.5, f23 −1.5, f24 −1.0, f25 −0.5, f26 −1.0, so the rule gives falloff on 20, 21 (as Kodak) and
off on 19, 22, 23, 24, 26 (as Kodak); frame 25 sits exactly on the inclusive −0.5 bound (balance N
1918, out22 −111) and gets it, Kodak's does not. A balance N ≥ 104 units lower on Kodak's own scan
of that frame would flip it; the output is nearly invariant to such a scan-level offset because
the shifts absorb it [I].

## 11. Auto tone (Premium only) [C]

**Premium only** (switch list, §1): in Standard the stage does not run. Every earlier comparison of
this section's code with Kodak's output (§13) used Standard pictures, so none of them says anything
about whether the code is right; we hold no Premium reference picture. Two points were read from
code only and stay unverified: the light-side gain limits and which contrast table is used. In
Premium the analysis image has FUGC (§9a, second step) applied first; ours has it too since the
FUGC port (after the 376-px resample, with the frame's roll film base and final shift).

On the analysis image of the frame plus the final balance shifts, clipped (no film LUT, SCPLut or
falloff; then FUGC), 376 px long side, separable linear resample with centre-aligned samples:

- **CNA** (`cna/ansel-cna-default-default.dpi`): neutral N = (R+G+B+1)/3, 4-neighbour Laplacian;
  the edge threshold from the peak of the smoothed Laplacian histogram's second difference
  (×1.5), reduced by 0.949 until at least 10 % of the pixels are edges (below 4: identity tone).
  The edge pixels' N histogram (5000 bins, buckets of 10, smoothed) is specified, separately
  below and above the pivot 1550 (pivot moved to the 10th/90th percentile if outside), onto a
  Gaussian target whose width grows the contrast by at most 1.33 (dark) / 2 (light) towards mean
  sigmas 190/270, with slopes in [0.3, 2]; the coarse LUT is smoothed, expanded to 5000 entries
  and shifted so the pivot maps to itself. **ELMO**: if the light half was compressed and more
  than 5 % of the pixels are saturated dark reds/greens/blues, the tone mode is capped at AST.
- **DRA** (`dra/ansel-dra-default-default.dpi`, TTC curves): low/high ends of the interior-neutral
  and edge histograms through the CNA LUT (cumulative-percent points, quiet-bin search), averaged
  with the lum/edge weights against the paper range; outside [lowFixed, highFixed] the LUT
  compresses the scene ends into the paper range along the TTC curves, slope-1 tails beyond;
  composed after CNA.
- **ToneHelper**: CNA's edge search failing → AST; otherwise the AllOnTree1 decision tree's root
  test (neutral standard deviation > 1) → CITRAS for any non-flat frame.
- **ContrastAdjust** (`contrast/contrast-CNEnhanced.dpi`): segments of 20 code values above and
  below the fixed index 1550; a segment whose 5-sample least-squares slope is outside the limits
  (index 1 for CITRAS: upper 0.45..6.0, lower 0.15..6.0; index 0 otherwise: 0.8..1.5) is replaced
  by the limit slope, the rest of the curve follows with the accumulated offset.
- **CITRAS** (defaults: 8-pixel blocks, Gaussian sigma 8.25 blocks, minimum avoidance 70):
  block means of N (mirror padding), Gaussian blur, rounded; per block an avoidance 70..100 from
  the local gradient (cosine ramp); both upsampled with Kodak's integer linear upsampler; pedestal
  = N − A·(N − Q)/100; every channel gets T[pedestal] − pedestal added, clipped to 0..4095.
- **AST** (built-in defaults): n = ((R+G+B)·0x5555 + 0x8000) >> 16; out = T[n] +
  ((S[n]·(c − n) + 0x2000) >> 14), S a Q14 chroma scale from the tone LUT's local slope (±10
  samples, response 0.5 below and above slope 1).

## 12. Colour transform [C]

Profile 0 is `Config/ColorCorrection/rpd.pf` for negatives (romm.pf for slides and digital): an
ICC lut16 A2B0 (4096-entry input curves, 31³ grid, 256-entry output curves) to Lab. Then
saturation and B&W-effect profiles (unity.pf at defaults) and `srgb.pf` (matrix/TRC). KCMS
(`kodakcms.dll`) combines the four into one transform and evaluates it on the 12-bit data with
8-bit output; its composition grid and interpolation are not decoded.

## 13. Ground truth: Kodak's own output of the same film [V]

Eight frames saved by the original software (TLXClientDemo on XP, 15 V supply, colour negative,
3000 × 2000 8-bit TIFF; one partial frame) compared with our rendering of our own scan of the same
reel (scan8-15v; Kodak's files = our frames 19..26). Method: content match (gradient correlation),
then Kodak's 8-bit values mapped back to 12-bit printing density through the inverse of our ICC
evaluation (per-pixel Newton), compared with our 12-bit image before the tone stage, low-pass
(Gaussian σ 64 px) and per channel.

- **Orientation**: Kodak's saved image is our frame with the rows reversed (vertical mirror); crop
  offset 0..12 px.
- **ICC chain**: our rpd.pf → srgb.pf evaluation inverts Kodak's pixels consistently; no sign of
  a different profile or intent.
- **Falloff**: per-frame gate, see §10.
- **Tone stage** (CORRECTED 2026-12-21): this bullet and the "Remaining lightness gap" notes below
  compared our auto-tone code with Kodak's output of a **Standard** run, where the auto tone does
  not run (§1, §11): the comparison was made with the wrong mode, so it neither shows that our
  decode is wrong nor that it is right. What was measured was Kodak's low-pass transfer from our
  pre-tone image: close to linear (slope 1.02..1.27 about 1550 after the falloff gate, no knee);
  what Kodak applied there is FUGC (§9a), a fixed curve on the film base, not an auto tone. Our
  renderer keeps the auto tone behind `frames --kodak-tone` (Premium; no Premium reference).
- **Colour**: Kodak's blue is +42..+98 (12-bit) relative to red/green against ours on every frame.
  Our pixels without the SCPLut slopes (same shifts T) match Kodak's B − R within about 4 levels
  of 8-bit on all eight frames; pass B on SCPLut'd blocks (§2, the older reading) gets half of the
  difference. Which code path keeps the SCPLut slopes off Kodak's pixels is not decoded [I].
- **Flesh**: the deltas on frames 20, 21, 22 (−76, −86, −49) are confirmed (removing them moves
  those frames 10..12 levels away from Kodak); frame 24's +59 is not in Kodak's output.
- **Roll context** [V]: Kodak's order held these eight frames, not the whole strip. Balanced as
  one order of frames 19..26 (`frames --kodak-roll 19-26`), frame 24's flesh delta is 0 and frame
  19's is +22, matching Kodak's per-frame offsets (f24 none, f19 +19 against the full-roll render).
- **Orientation**: the shed lettering of frames 30/31 ("BEWARE SNAKES ...") reads mirrored in our
  frames, so Kodak's rows-reversed files are the correct reading orientation [V, visual].
- Numbers (mean |8-bit difference| over the overlap, eight frames): ours with tone 23.4, without
  tone 18.5, without tone + Kodak's falloff pattern 13.1, + no SCPLut on pixels 11.4. With the
  decoded exposure gate (no tone): 14.1 on the full-strip roll, 12.7 on the eight-frame roll
  (diagnostic, SCPLut slopes off the pixels as well: 11.6).
- **SCPLut** [C]: the SCPLut capability's analyze (101226c0) clears its export flag (+0xd) only
  when the dpi's useSCPLut (dpi object +0x34) is false; CN sets it true, so the LUT (exported by
  Ans3BandLutCapabilityImpl::export 101b3300 via vtable slot 6 → 100eccf0) is in Kodak's cascade.
  No code path found that keeps it off the pixels; the blue match without it stays unexplained.
- **SCPLut on this roll** [V] (scplut-fix, 2026-12-06): fitting Kodak's channel differences against our
  raw planes (K_i − K_G = α(raw_i − raw_G) + β·raw_G + c; tone and falloff add equally to all
  channels and cancel) gives c_R − c_G = −0.020 ± 0.013 and c_B − c_G = −0.005 ± 0.012 over the
  eight frames; the same fit on our own render recovers our LUT (−0.018 / −0.076 against −0.016 /
  −0.073). So Kodak's pixels carry no blue SCPLut slope (our −0.073 is about 5.6 σ away). The FOS
  itself is valid in Kodak's run: without FOS (no illuminant line in the SFS) the match gets much
  worse (15.5 against 12.7). Best match: SCPLut identity (zero slopes, so T from the identity LUT and
  no Dmin remap) 9.9; SCPLut kept in setShifts but left off the pixels 11.6. The SCPLut build
  (10287eb0, 102127d0/102128f0), its dpi fields, the caller's arguments (100fd190: FOS record [9..12],
  [6..8], valid flag FOS impl +0x88, FOS taken from the order object), the inverse rotation
  1028c4e0 and the FOS line fit (1028f570..10290400) were all re-read and agree with our
  implementation [C]; what makes Kodak's LUT identity is not found. Film-base handling was also
  checked: the Kodak path gets TLB's 12-bit planes and film base unchanged (no film-base subtraction
  of ours), and once the SCPLut is identity the frame means match Kodak's to within a few levels
  (no cast across the roll left over), so the evidence does not point to a Dmin error.
- **How an identity SCPLut can coexist with a valid FOS** [C] (scplut-flat, 2026-12-06; which
  trigger fired in Kodak's run is not verified):
  - The SCPLut's table is created as an identity ("Default_Lut", 3 × 4096, v → v; 1026be20) and is
    only replaced when the order-wide analysis reaches the per-scene SCPLut step (100fd190).
  - FOS analyze (1023ff80) needs at least `mff` frames (sba dpi, 4 for CN; FOS impl +0x90; at most
    `maxFramesToFos`, +0x8c); with fewer and `useHistory = 0` it returns OK without setting the valid
    flag (+0x88). After a successful line fit it writes the roll into the install's
    `fos/fos-history-srcType-<n>.dpi` (1023fd20 entry, 102429c0 add/write, 60/40 running average per
    prod/gen); the valid flag is set even when that write fails, but the analyze then returns the
    write's error status.
  - `analyzeBalanceOrder` (10101220) returns as soon as the FOS analyze (or any scene's pass 2)
    returns an error (10101a2c); `analyzeOrder` (10068bd0) then skips the per-scene SCPLut step and
    the "afterSCPLut" pass (100691a0). The SCPLut stays identity, the order's "fos" stays valid.
  - The per-frame render (TLB → PIAnselColorSceneBalancePlanar → path analyzeScene 1006bca0) runs
    `analyzeSceneNoOrderWide` (1006a160) unless the scene context holds
    `_AnselAnalyzeSceneNoOrderWide_ = 0`; no client or Ansel code writes that key (only the two
    readers reference the string), so it is the default. That path does not rebuild the SCPLut: it
    applies the scene's current table, reruns the SBA with the order's FOS objects and calls setShifts.
  - The two analyzeBalanceOrder calls use different capabilities: "sba"/"fos" first,
    "afterSCPLutSba"/"afterSCPLutFos" second; the SCPLut reads the valid flag of "fos".
- **The error path does not explain Kodak's identity SCPLut** (scplut-trigger, 2026-12-06;
  corrects the bullet above where it implies a failing history *file* write):
  - [C] The FOS history "write" (102411e0) only puts the updated history into Ansel's in-memory
    cache (AnsCache put by name, 1008aa40 → 10089590); the cache writes items to disk only when
    swapping them out, to `<cache dir><name>-<pid>` (100883d0). The install's
    `fos-history-srcType-<n>.dpi` is therefore never rewritten, whether the analysis succeeds or
    not: an unchanged file on the XP machine says nothing about the error path. Reading the history
    cannot fail either (the history object's status is set to OK after the read, whatever the read
    returned; 10241820), and adding an entry always succeeds (10242200).
  - [C] An error from analyzeOrder is not silent: PIAnselAnalyzeRoll (10002840) appends
    "CiColorCorrectionAnsel::AnalyzeRoll Error" with the error's component, code, file, line and
    message to `<COM server dir>\Logs\PakonErrorLogPI.txt` and returns 0; TLB's
    bKcdfsCorrections then reports EC_PI_UNKNOWN and fails, and FuncScanPictures marks the scan
    failed.
  - [C] Per frame, analyzeSceneNoOrderWide (1006a160) runs SBA pass 2 twice: "sba" with "fos"
    (1006af99) and "afterSCPLutSba" with "afterSCPLutFos" (1006b10c); pass 2 runs the SBA without
    the illuminant line when its FOS is not valid (test of the valid flag at 10215ea0), and an error
    from the second run aborts the scene analysis. setShifts takes the neutral from the first run
    and the colour from the second (§2).
  - [V] So after a failed order analysis the colour would come from an SBA without the FOS line.
    Rendered that way (identity SCPLut, second pass without FOS), frames 19..26 move away from
    Kodak's output (mean |8-bit difference| per frame f19 10.0, f20 13.4, f22 18.2, f23 32.0, f24
    19.8, f25 15.3, f26 9.9) instead of towards it (identity SCPLut with FOS in both passes: 9.1,
    6.6, 14.4, 9.7, 11.0, 14.9, 8.5). The cause of Kodak's identity SCPLut stays undecoded.
  - Our renderer keeps the SCPLut identity by default (`render::ScpLut::Identity`, FOS used by both
    passes) because that is what Kodak's output shows; `frames --kodak-scplut` builds it as §8.
  - [V] Orientation per frame: Kodak's saved frames are our frames with the rows reversed (dx 2..12,
    dy 0), except frame 21, which is our frame mirrored left-right (dx = dy = 0), i.e. turned by 180°
    relative to the others (presumably the CN-Enhanced OrderOrientation capability [I]; not modelled).
    Correction (2026-12-21): the per-frame mirror is only how the two files lie; Ansel's own analysis
    picture is the strip-order one of §2, and the earlier "rows reversed" reading of Kodak's
    orientation applies to the saved export, not to what the balance sees. The 20 codes (G+B)
    that our balance stayed below Kodak's on average after the §2 fix are not an error in the
    balance: see "The balance on Kodak's own scan" below.
    Side find [C, assembly 102ab19b..102ab26b]: pcode op 0x2a computes ILL = B - R (first popped
    minus third), like every other rotation; `pcode.rs` had R - B and is fixed. No shipped pcode
    program uses the op (0 of 264), so no output changed.
    f21 [V]: without our skin step its neutral shift is 1 code from Kodak's; the whole error is our
    skin delta of -45 (share 0.0156 against the 0.00625 limit, firm at every base shift -40..+40).
    Either Kodak found no skin there or its base differs by about 57 and its skin step cancels it.
- **The balance on Kodak's own scan** (2026-12-24, work/reports/neutral-balance-run6.txt). The
  comparisons above pair Kodak's pictures with our own later scans of the same film. Run 6 (PSI,
  Base 4 + IR, four bali frames, no DX code) has both sides of one scan: the raw stream and PSI's
  saved files made from it.
  - [V] Our correction chain on that stream (IR-lag tables as the dark level, bright tables with
    PSI's clipped B, G +4 / B +8 lines) gives PSI's `Temp/raw` exactly: 14-bit value / 64 on every
    channel and pixel, only 8-bit rounding left (rms 0.29).
  - [V] Kodak's shifts solved from PSI's exported pictures through our FUGC, falloff and ICC steps
    (picture error left: rms 1.4..2.0 of 255; the solver returns a known shift exactly on our own
    pictures, so the method has no bias), against ours:

    | Frame | Kodak R / G / B | ours | difference |
    |---|---|---|---|
    | AA001 | 186 / −198 / −343 | 190 / −195 / −340 | +4 / +3 / +3 |
    | AA002 | 162 / −222 / −367 | 156 / −229 / −374 | −6 / −7 / −7 |
    | AA003 | 510 / 119 / −28 | 508 / 116 / −30 | −2 / −3 / −2 |
    | AA004 | 416 / 29 / −114 | 409 / 21 / −125 | −7 / −8 / −11 |

    Colour (the difference between the channels) agrees within 4 codes. The rest is level, and
    moving the crop by 4 lines changes that by as much (up to 12), because the 376-px reduction only
    samples the picture (§11). Not reproduced to the code.
  - [V] Independent check of the strip order (§2): rms 6 as coded; mirrored 20 and 43, turned by
    180° 51, landscape 40.
  - [V] Kodak's own two scans of this strip (the Base-16 files and run 6), both balanced by Kodak,
    differ by +3..+21 in R, +24..+55 in G and +7..+34 in B: the pattern and size of our old
    "error" (R about 0, G −18, B −24). A colour offset in the raw planes stays in the balanced
    picture almost completely; only a common level is taken out.
  - [I] So the old difference is one between scans. The raw stream of the Base-16 references was
    not captured, so their offset itself cannot be shown, nor its cause.
  - Test: `balance_matches_kodak_run6`. Covered: dense frames (exposure level 1.5..3.5)
    without skin and without FOS. Not covered by run 6: normal and thin frames (most of the
    bushwalk references, level 0 and below), the skin step (f21) and rolls with a DX code.
- **Remaining lightness gap** (kodak-lightness, 2026-12-06; default render: SCPLut identity, no tone,
  exposure-gated falloff). "Kodak's tone" below (the bullet with the two-slope curves and the
  decode variants) **is FUGC** (§9a, 2026-12-21), not an auto tone: the decode variants were tried
  against the wrong mode. The per-frame offsets that remain after FUGC are one neutral number per
  frame from the balance (fugc-decode: 3.1 levels of 8-bit left when the shifts are taken from
  Kodak's pixels), likely skin found by Kodak on frame 24 and bali 2 and a small error in the
  neutral estimate elsewhere [I]. Method: Kodak's frames through the inverse of our ICC evaluation to
  12-bit, paired pixel by pixel with our pre-tone image, the difference binned by our own CITRAS
  pedestal of that image (so a tone LUT applied by CITRAS shows up as T(p) − p).
  - [V] Frame 25: Kodak minus ours goes from +20 (12-bit) at the centre to −130 at the corners, the
    size of the falloff correction at the corner (§10, 131 codes). Kodak applied no falloff on this
    frame; ours does because its level is exactly on the inclusive −0.5 bound. Without it frame 25
    matches Kodak (8-bit means 91/88/79 against 90/90/80; mean |difference| 15.4 → 8.1). The gate
    rule itself is re-checked [C]: level = 0.5 (fmul by the float 0.5 at 105889b8, 1012428e) ×
    round_half_away((out[0] − ref[3]) × 1190 / 170000) (102aebd0..102aec07: ±85000 then the
    magic divide by 170000); the dpi bound is exactly −0.5. So Kodak's own balance of frame 25 was
    at least 104 N units lower relative to the aim than ours (a scan-level difference); a level
    offset of −0.5 on every frame would agree with Kodak's gate on all eight frames, no offset
    disagrees on frame 25 only. Not modelled (no code basis for an offset).
  - [V] Frame 22: a near-neutral offset (12-bit −42/−41/−36, 8-bit means 104/96/95 against our
    118/109/107) plus darker shadows. The neutral constraint cannot cause it (CN dpi:
    neutralButton 130 × ±16 = ±2080, i.e. unconstrained; neu/neo 0.975/1.010 change a 366-unit
    under-exposure by 9). Its size equals our flesh delta (−39) by coincidence or not; cause open.
  - [V] Kodak's tone. Per frame Kodak's T(p) − p is a smooth two-slope curve (fit rms 0.5..4.3
    codes): slope 1.31..1.49 below about 1550..1600 (1.16 and 1.09 on the two widest scenes, f20 and
    f21), 1.00..1.23 above. Our decoded CNA → DRA → ContrastAdjust LUTs on the same frames are bumpy
    (local slopes at the 0.3/2.0 limits) and lift the shadows on several frames; scored in the
    pedestal domain (median |(K − O) − D(p)| over 25-code bins, eight frames) identity is 16.1,
    our decoded tone 27.8, and none of the decode variants tried (index-0 slope limits, no DRA,
    stronger coarse smoothing, 128/192/752-px analysis images) beats identity. Re-checked against
    the code without finding a difference: the dark-side specification 1022c520 (asm), the target
    moments and sigma clamp 1022ca80, the CNA dpi field offsets (reader: gains dpi +0x74/+0x78,
    mean sigmas +0x7c/+0x80, upperSigma +0x84, sigmaSpread +0x88, min/max Gauss sigma
    +0x8c/+0x90; CNA impl = dpi − 0x20), and the mode resolution 101049d0. The dark-side slope
    matches darkMaxContrastGain (4/3) and its meanSigma cap; the light side does not show
    lightMaxContrastGain 2. Cause open; the tone stays off by default.
  - [V] The shadow difference is not a fixed function of the level: at the same pre-tone level
    (1400) Kodak minus ours is −19 (f20), −53 (f19), −71 (f22). [C, profile data] rpd.pf has only
    an A2B0 tag and srgb.pf is matrix/TRC with a zero black point, so all rendering intents use the
    same tables; rpd.pf's black evaluates to Y = 0 (codes up to about 400), so black-point
    compensation would be the identity. Neither intent nor BPC can explain the shadows.
- **Second reference: a clean 4-frame run without DX** (kodak-bali, 2026-12-06). Kodak's saved frames
  of a 4-frame strip (no LostSync in Kodak's logs, `DxCode.txt` Product −1, Specifier −1; saved with
  Colour Correction, Scene Balance and centred colour sliders) against our scan of it (`scan9-bali`;
  Kodak's frames are ours mirrored left-right, crop offset 18..44 px). Kodak's frames have a strong
  green-cyan cast (8-bit means e.g. 84/120/75) that a FOS-balanced render does not (92/86/86).
  - [V] Rendered without FOS (§6, the DX rule): the cast is reproduced on all four frames; mean
    |8-bit difference| 21.1 → 12.9 (per frame 18.0 → 7.6, 23.6 → 12.6, 23.4 → 23.7, 19.5 → 7.5).
    "FOS valid, line flat at orderFpo" (our illuminant slope −1443 is near the ±1500 limit) gives 18.0.
    The frame count is not the cause: the analyze's test is `frames < mff`, so 4 frames with mff 4 run
    the fit.
  - [V] The bushwalk frames above, by contrast, fit a valid FOS (no-FOS render 17.7 against 9.9). Their
    session is not a clean run (EC_DRV_LostSync and FuncScanPictures EC_PreviousError one second before
    its only `DxCode.txt` entry), and TLB has a single `bKcdfsCorrections` call site in
    FuncScanPictures; how those frames reached Ansel, with a valid FOS but no SCPLut build, is not
    traced [I]. The clean run is taken as Kodak's normal behaviour.
  - Remaining on the clean run: per-frame neutral offsets (frame with people: Kodak about 20 levels
    lighter; our flesh step finds no skin under the no-FOS colours, with FOS it adds +128; another frame
    about 15 levels darker in Kodak), not explained.

## 14. The user's colour settings (step 5, and the effect profiles of step 6) [C]

What the client's per-picture settings do (TLB and `PakonIMAu.dll`, static reading, 2026-12-09); our
adjustments built on it are `crates/repak-lab/src/adjust.rs`, docs/design/gui.md §7.8.

- COM (TLA typelib): `PutPictureColorSettings(index, Red, Green, Blue, Brightness, Contrast,
  Sharpness)` and `...Differential` (adds to the current values); `ISavePictures2.PutPictureSaturation
  (index, -5..+5)`, `PutPictureBnWEffect(index, 0 | 1 | 2 | 4)`; red-eye and lighting-direction calls.
  Index -1 / -2 / -3 address all / selected pictures (loop in `CiTLAMain` 1003b920, 1003cd20).
- TLB `CiColorCorrection` 1000c600 clamps each of the six values to -1000..1000 (user set);
  1000c6d0 holds a second set read per film product from `Config/ColorCorrection/defaults.ini`
  (sections by product number; the shipped file has only empty sections and a commented example).
  `CiImage::bApplyColorAdjustments` passes the SUM of both sets to `PIColorAdjustPlanar` (PakonIMAu
  ordinal 189, 10013bc0) [C]. The ini's comment gives the client's step: one click = 25 units for
  R/G/B/Brightness/Contrast (4 clicks = 100, 20 clicks = 500) [D].
- `PIColorAdjustPlanar` on the 12-bit planes [C]:
  - contrast LUT `v -> (v - 1550) * (1000 + C/2) / 1000 + 1550` (integer, C = contrast units: slope
    0.5..1.5 about 1550, the SBA aim point);
  - per channel `v += (colour + Brightness) * 4096 / 4000`, clamped to 0..4095 (one click = 25.6
    code values; + = more of that colour / lighter, checked on the ICC chain: higher values print
    lighter [V]);
  - Sharpness != 0: an unsharp mask (`ImaConvolutionUnsharpMaskOp`) with the separable kernel
    (0.25, 0.5, 0.25) and amount Sharpness / 100.
- Saturation and B&W effect are ICC "effect" profiles in the combined transform (§12):
  `Config/ColorCorrection/satminus03..15.pf`, `satplus03..15.pf` (steps of 3), and `cold_bw.pf`,
  `warm_bw_*.pf`, `sepia_*.pf`; `unity.pf` at defaults. Saturation: which profile each value
  selects is not traced [I: -5..+5 to minus15..plus15]. B&W effect: traced, §17 (corrects the
  earlier "not traced").

## 15. PNR, pyramid noise reduction [C][D]

Source: `work/reports/pnr-decode.txt` (static reading, 2026-12-21); our code `render/pnr.rs`, checked
for exact equality against a numpy port of the same description (`work/decomp/pnr/pnr.py`) on a
67 x 45 frame, one level and five levels. **No Kodak output with PNR exists to compare with** [see
the end]; everything below is from code and data files.

- **Place** [C]: first step of the export, on the three 12-bit planes (printing density x 1000), each
  channel alone, no rotation to luma/chroma, before film LUT, balance, falloff. Resolution plays no
  part. Both colour-negative modes (Standard, Premium) have it on; B&W and B&W C41 use the same
  path (source type 1). Slides use another path (traced, §16): no PNR on it.
- **Per-frame rule** [C][D]: applied only if `MinHighStopExposure < level < MaxHighStopExposure` or
  `MaxLowStopExposure < level < MinLowStopExposure` (strict), `level` = the scene exposure level of
  §10. In the install's files: ISO 400, 800, 1000, 1600, 3200 every frame (-1.0 and up, or below 0.0);
  ISO 25..200 and an unknown ISO only level < -1.75.
- **Parameter file** [D]: by the film's ISO, from the scene key `filmIso` (TLB sets none), else the
  product table (`common-ProdCodeTable.dpi`) by the DX product and generation; no DX code or a table
  entry of 0 gives ISO 0. Exact ISO 25, 100, 125, 160, 200, 400, 800, 1000, 1600, 3200 each have a
  file `pnr-srcType-speed-negative35-<iso>.dpi`; any other ISO takes the `-default` file. Window 5,
  skip levels 0, PyrNoiseFactor 1.75 everywhere; NoiseScale 1.5 (ISO 800: 1.6); NumPyrLevels 1, except
  ISO 800 with 5.
- **Noise table** [D]: `noiseTable/negative35-0100|0200|0400|0800.tbl`, 4096 rows of the standard
  deviation per 12-bit value for R, G, B. ISO 25..125 -> 0100, 160..200 -> 0200, 400 -> 0400,
  800..3200 -> 0800, anything else 0100. Threshold = NoiseScale x table, cut towards zero to 16 bits;
  the float32 table is rescaled in place at each level step (x 1/1.75 going down, x 1.75 coming up),
  so the float32 rounding accumulates in that order (the port keeps it).
- **Filter F** [C]: per pixel a 17-point star (the centre and the 8 neighbours at distance 1 and 2 in
  the row, column and both diagonals); a neighbour counts if its difference from the centre is within
  the threshold of the CENTRE value; output is the rounded integer mean of the counting samples, from
  unfiltered pixels, mirrored borders that do not repeat the edge pixel.
- **Pyramid** [C]: down = 3 x 3 kernel (1814, 7276, 29176) / 65536 on the even samples, truncated,
  size (n+1)/2, left/top mirror, right/bottom repeat (the first column repeats when the result is
  under 16 wide); up = even samples copied, odd ones `(a+b) >> 1`, last column and row repeated, with
  a rounding quirk: in the odd rows the last columns use `(a+b+1) >> 1`, from the first multiple of 4
  at or past n - 7 (all columns when n < 16). Going down each level keeps its Laplacian residual;
  coming up each Gaussian level is filtered, upsampled and added to the residual (clamped 0..4095),
  and the finest level is filtered last.
- **Ours, beyond Kodak** (render/pnr.rs): a strength factor on NoiseScale, a switch that overrides the
  gate, and one neutral plane for B&W (mean of the channels, the green noise table; the sigma table has
  not been measured on a B&W film). Default stays off.
- **Open**: borders and the rounding of down/up are from the assembly with no Kodak output to confirm;
  modes 1 and 2 of PNR (CN-Fps path) are not decoded; the balance statistics use the unfiltered
  image [I].

## 16. Slides (path "CP-Balance") [C][D][V]

Source: `work/reports/slide-decode.txt` (static reading, 2026-12-21); our code `render/slide.rs`,
checked for exact equality (no tolerance needed) against the numpy prototype
`work/decomp/slide/slide.py` through its golden numbers. **No slide has ever been scanned with this
software and there is no Kodak output of a slide: nothing here was compared with a real slide or
with Kodak's picture of one.** The port proves port = prototype, not port = Kodak.

- **TLB's part** [C][D]: corrected 14-bit values -> the same density table as for negatives
  (entry i = trunc(3500 log10(16383 / i))) -> the PosMatrix (calibration EEPROM section A +0x9E, 30
  floats; 0.25 on the diagonal and 0 elsewhere on all five known units; our scan does not store it,
  the port uses the constant) -> 12 bits, trunc(0.25 x density + 0.5), i.e. density x 875 per
  decade. A clear gate is about 16000 of 16383 after correction (the second lamp-on with the
  open-gate on-times, which our scan already does for positive film), equal in R, G, B.
- **ColRev** [C][D] (corrects "proprietary kernel, not decoded"): only the ICC device link
  `Config/ColorCorrection/ColRevLut1.pf` ("Pakon CMY to ROMM12 Profile": identity matrix, 511-entry
  input curves, 31^3 grid) run over the planes; input v / 4095, output x 4095 = ROMM RGB (gamma
  1.8) in 12 bits [V: grey density stays grey within 8 codes; +0.3 density in one channel moves the
  others by 10..50 %, the dye clean-up the plain transmission view lacks]. Interpolation inside the
  grid is KCMS's and not decoded [I]; ours is trilinear, output rounding to nearest [I].
  `ColRevLutS6.lut` is passed along and never read.
- **Switches** [C]: "colour correction" (density table, matrix, link) and "scene balance" (Ansel)
  are separate options. Our app: Kodak colour = density table .. brightness table .. romm.pf ..
  srgb.pf; scene balance = DSBA + SRA on top, **off by default** (it is the biggest risk, below).
- **Ansel path** [C]: sourceType colorPositive, metric 3 (ROMM12). Film base, DX code and
  generation play no part; every frame is analysed alone (no roll statistic). Modules that change
  pixels: 3BandLut and SRA (DSBA's result goes into it); no PNR, FUGC, falloff, SCPLut, flesh or
  auto tone.
- **3BandLut** [C][D]: `luts6_postROMM_equalRGBshort.lut`, 4096 entries, same for R, G, B (file
  comment: brightness 1.34, gamma 1.1); on the picture, and on the 376-px analysis image before
  DSBA. A neutral density 1.0 lands on 1548 after it (Kodak's grey point is 1550) [V]. In the
  prototype and our code it is also applied without the balance; the report's text 1.7 reads as if
  "without scene balance" skipped it [I, unresolved, see the report's list of doubts].
- **DSBA** [C], parameters `dsba-params-srcType-metric-colorPositive-rom12.dpi`: the analysis image
  in strip order (§2) in 24 x 35 blocks (short side 24, long side trunc(24 x long / short), block
  size trunc(0.75 x side / blocks), centred, mean (n + 2 sum) / 2n); each mean through
  `common-sraFwdLut-metric-rom12.lut` (ROMM -> a print-density-like scale 0..2441, grey 1550);
  N = (R+G+B)/3, GM = (2G-R-B) >> 2, ILL = (B-R) >> 1. Mask: the 3 x 3 range of N above 2 x 176
  (inner blocks only; under 2 % of blocks -> all). Mean = Gaussian-weighted (weight 1..4, centre 60 %
  down, sigma a quarter of the sides) mean of N over the mask + 1.454 x 176; top = weighted
  (1, 4, 4, 3) maxima of N in four bands of rows - 3.65 x 176; neutral = 0.65 mean + 0.35 top,
  limited to 1550 +- 880. GM and ILL: mean over blocks that are masked or at least `neutral`, each
  weighted down for strong colour (Gaussian, sigma 3 buttons of 12.5 / 14.4, aspect 3, floor 0.1)
  with a narrower exemption in the tungsten direction (9 degrees, width 5, x10); truncated to ints.
- **SRA** [C], `sra-params-metric-rom12.dpi`: per channel out = back[clamp(curve[fwd[v]] - cast)],
  `back` = `common-sraBkLut-metric-rom12.lut`; the curve is piecewise linear through nine points
  that moves `neutral` to 1550 (slope 1 over +-300, eased to the fixed ends 0 and 2441, alpha 0.95,
  beta 0.70, slope limit 10 when darkening); cast R = trunc(-2/3 GM - ILL), G = trunc(4/3 GM),
  B = trunc(-2/3 GM + ILL).
- **Output** [C]: user adjustments on the ROMM codes (pivot 1550), `romm.pf` (matrix, gamma 1.8)
  -> `srgb.pf`, 8 bits. Our adjustments (adjust.rs) run there, on the 12-bit values after the
  tables, as for negatives; their black/white ends are found from this output step's grey ramp.
- **Risk** [V on synthetic slides from our own pictures]: the balance pulls grey to a fixed print
  grey, and LIGHT slides come out clearly dark (29..53 levels on four test pictures): its constants
  expect white and scene mean about 5 buttons apart, a contrasty, dense original. Whether Kodak's
  users saw that is unknown. Hence off by default.
- **Red-eye** [C]: the setting is stored by TLB and never read; nothing is done in the original.
- **Not known**: whether the link suits our LEDs (Kodak built it for one device and film it does not
  name), the KCMS interpolation, how real slide film scans (clear film near 16000? clipping?).

## 17. B&W effects [C][D][V]

Source: slide-decode.txt §3; ours: `render/bw.rs`, `Kodak::finish_effect` / `effect_rgb8`.

- B&W and B&W C41 take the colour-negative path in every step (§1; film base and DX code as
  there). Kodak does **not** make the picture grey by itself: with effect 0 it stays RGB with
  whatever faint tint the balance leaves. Grey or toned output is the user's choice,
  `PutPictureBnWEffect` (0, 1, 2, 4).
- One Lab -> Lab ICC profile sits between the saturation step and `srgb.pf`: 1 ->
  `warm_bw_ld0_1_4-5.pf` (a/b up to +1.5 / +5.0 at mid grey, fading to about 0 at black and white),
  2 -> `cold_bw.pf` (exactly neutral grey, despite the name; L unchanged within 0.4; we call it
  **neutral**), 4 -> `sepia_ld0_9_22.pf` (a/b up to +9.5 / +22.6), anything else -> `unity.pf`.
  It ignores the picture's colour except that strongly coloured areas come out a little lighter
  (L 50 -> 54..62). It works on any film; on colour it gives a toned monochrome picture.
- Our code: effect inside the ICC step after the user's adjustments (`rpd.pf` -> effect -> `srgb.pf`,
  the same trilinear evaluation); for the plain B&W rendering, which has no `rpd.pf` step, the
  same profile is applied on the sRGB picture (sRGB -> Lab -> effect -> sRGB; agrees with the
  in-chain route within a few levels on a grey ramp). Default none leaves the bytes unchanged.
- Correction to fugc-decode: a B&W film base will normally pass FUGC's range test (the matrix
  constants 176 / 457 / 650 lie inside both ranges) [I].
- Oddity without known effect: for the scene transform TLB labels B&W as type 4, not 1.
