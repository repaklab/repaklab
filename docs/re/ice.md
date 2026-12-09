# Digital ICE (`DMLDICELib.dll`): interface and algorithm

Static analysis of `DMLDICELib.dll` (241 664 bytes, link date 2000-06-01, Visual C++ 6:
C/C++ 12.00.8168, linker 6.00.8447, x87 floating point only, no SSE) and of its only caller,
TLB (`CiDLLDigitalIce`, `CiPicture::bLoadImageFromBuffer`). Everything here is our own
description of behaviour: no Kodak code. Addresses are `module @ VA` (DLL image base
`0x10000000`). Labels: **[C]** read from code, **[I]** inferred, **[open]** not yet settled.

Purpose of this document: enough detail to reimplement ICE so that it gives the same 16-bit
output as Kodak's for the same input. Section 9 lists what still has to be transcribed for
full bit-exactness.

Summary: ICE here is a **single-pass, in-place, per-pixel cleaner in a log domain**. A pixel is
a defect when its red-crosstalk-corrected IR value lies a fixed step below the image's mean IR
level. Each defect pixel is rebuilt from a neighbourhood (21-pixel disc, or a clipped 3 × 3 near
the edges) weighted by how clean each neighbour's IR is, plus an "IR-division" brightening term.
The IR value of a fixed pixel is reset to the clean level. There is no iteration, no grain
synthesis, no texture copy, no embedded data tables: all tables are computed at start-up from
a few constants. Two code variants exist, chosen by image width (< 2000 or >= 2000 pixels).

## 1. Exports and call sequence

| Export (C++ mangled name in TLB's `GetProcAddress`) | DLL @ | Behaviour |
|---|---|---|
| `DICEVersion()` | 1002b630 | returns 34 (0x22) **[C]** |
| `DMLDICEBegin(unsigned long version, DICEInfoStatic)` | 1002b640 | `version` must be 0x65, else NULL. Allocates the 0xC38C8-byte object, validates the static info, builds the tables (section 3). Returns the handle or NULL **[C]** |
| `DMLDICEProcess(void *handle, DICEInfoDynamic)` | 1002b6f0 | validates the dynamic info, then cleans the image in place. Returns 0, -4 for a NULL handle, -5 for invalid info **[C]** |
| `DMLDICEDefectCount(handle, DICEInfoDynamic, unsigned long *defects, unsigned long *total)` | 1002b780 | counts defect pixels with the same test as the cleaner. Not called by TLB **[C]** |
| `DMLDICEEnd(void *handle)` | 1002b6d0 | deletes the object; -4 for NULL **[C]** |

TLB (`CiDLLDigitalIce::bInit @ TLB 10012ca0`) loads `DMLDICELib.dll` from the COM server
directory if present, resolves all five exports (missing export: `EC_MissingDllFunction`), and
calls `DMLDICEBegin(0x65, static)` once. Return codes -1 .. -9 map to `EC_DICE_MemErr` (4000)
.. `EC_DICE_CouldNotLoad` (4008), anything else to `EC_DICE_Unknown` (4009)
(`TLB @ 10012e10`) **[C]**. `DMLDICEEnd` is called from the TLB object's destructor.

### 1.1 Static info (8 × 32-bit, passed by value)

| Index | TLB passes | DLL check (`CDice::ValidStatic @ 10001f70`) |
|---|---|---|
| 0 | 0x20 (size) | > 0 |
| 1 | 2 | must be 2 |
| 2 | 1 | must be 1 |
| 3 | 14 (bits per sample) | 12 or 14; sets full scale FS = 4095.0 or 16383.0 |
| 4 | 2 | must be 2 |
| 5..7 | 0 | must be 0 |

### 1.2 Dynamic info (12 × 32-bit, passed by value)

| Index | Meaning | TLB passes | Used? |
|---|---|---|---|
| 0 | size | 0x30 | checked > 0 |
| 1 | image pointer (u16 samples, planar, section 2) | `CiImage` buffer | yes |
| 2 | width w | image width | yes, also selects the variant |
| 3 | height h | image height | yes |
| 4 | (resolution?) | 300 | **never read** [C, no access in the DLL] |
| 5 | flag 0/1 | 1 unless TLB's film-type value is 2 | validated, **never read** [C] |
| 6 | region-of-interest enable | 0 | 0: ROI = whole image |
| 7..10 | ROI x0, y0, x1, y1 | 0, 0, w-1, h-1 | only if index 6 != 0 |
| 11 | reserved | 0 | must be 0 |

With ROI enabled the DLL runs separate copies of the code (`1000c4b0`, `10020ed0`) that TLB
never reaches; they are not documented here.

## 2. Where ICE runs in TLB's pipeline, and the buffer format

`CiPicture::bLoadImageFromBuffer @ TLB 10026c90` **[C]**:

1. The frame rectangle is cut from the strip buffer into a `CiImage`. The image has 4
   channels when the save flags have bit 0x80 (`SAV_UseScratchRemovalIfAvailable`) and the
   buffer holds IR (scan flag `SCAN_UseScratchRemoval` = 8); otherwise 3.
2. If it has 4 channels and the ICE object exists, `DMLDICEProcess` cleans it **in place**.
3. Then (flag 0x10) an optional per-sample table for the three visible planes (`TLB 10022a60`)
   and the unit's 3 × 10 NegMatrix (`CiConfigColorKodak::bReadMatrix_3x10_2`), then scaling and
   rotation.

So ICE sees the 14-bit, linear, corrected frame, before the NegMatrix and before any colour
rendering **[C]**. IR-lag (settled 2026-12-09, ice-exact) **[C]**: there is no separate IR-lag
step. In an IR calibration TLB's IR-lag pass writes its tables (visible LEDs off, IR on, minimum
shifted to 300) over the visible **dark** tables of the fixed-pattern object, and the dark pass
then only writes the IR plane's dark table (`docs/design/session.md` §11.9b). So the R, G, B
planes ICE gets are corrected with the IR-lag tables as their dark level; the IR plane with its
own dark and bright tables; all through the same 14-bit correction.

### 2.1 How TLB builds the image (`bLoadImageFromBuffer`, strip buffer method vt+0x84 → `TLB @ 100013b0`) [C]

- The frame rectangle holds (line0, pixel0, line1, pixel1) in strip coordinates
  (`capture-scan.md` §10.1: lines 0..L-1, pixels 0..pixels-1). The pixel pair is mirrored
  against the buffer's pixels per line (p' = pixels - 1 - p) before use.
- `CiImage::bInit(width = pixel extent, height = line extent)`; the dynamic info passes
  exactly these as w and h. **ICE's width is the frame's extent across the strip**: 2000 for a
  full Base 16 frame (wide variant, since the switch is w >= 2000), 1500 / 1000 at Base 8 / 4.
- Each image row is one strip line, columns in the buffer's pixel order. Rows run in strip line
  order, or bottom-up when the save call's orientation argument has bit 2 set (TLB passes
  `(arg ^ 2) & 4` to the copy) [C mechanics; which value PSI passes: not traced].
- Planes: image plane 0..2 from the buffer's visible planes in order, plane 3 from the buffer's
  last plane (IR). Our port feeds R, G, B, IR in this order (`ir.rs`).

Buffer: **four planes of w × h unsigned 16-bit samples, one after the other**: plane 0, 1, 2,
then the IR plane at offset 3·w·h samples. Rows are w samples, no padding **[C]** (the DLL
addresses plane p at `data + p·w·h` and pixel (x, y) at `y·w + x`). The DLL treats plane 0 as
the colour that leaks into the IR channel; we read the planes as R, G, B, IR **[I, strong:
cyan dye, which controls red, is the dye with IR absorption; TLB's planar layout puts R first]**.
Values are 0..16383.

## 3. Tables and constants built at `DMLDICEBegin`

All float values are IEEE single precision; "f32(...)" means rounded to single.

### 3.1 Log table (`CDice::BuildTables @ 10001380`) [C]

- S = f32(FS / log10(N)), N = 16384 for 14 bits (4096 for 12). For 14 bits S = 3887.36767578125.
- LUT[i] = f32(log10(i + 1) · S) for i = 0 .. N-1. LUT[0] = 0, LUT[16383] = 16383.0.
  The table has room for 65 536 entries; entries from N up are never written (zero in
  practice, see 8.3).
- This "log value" is the working domain: larger = more light, full scale = 16383.

### 3.2 Inverse (antilog) tables [C]

- HI[j] = trunc(10^(256·j / S) · 16 + 0.5) for j < N/256 (64 for 14 bits), 0 for j up to 255.
- LO[j] = trunc(10^(j / S) · 65536 + 0.5) for j = 0..255.
- Both are 64-bit integers. `10^x` is the C runtime `pow(10, x)` with x = (256·j)/S computed
  in double.

`AntiLog(x)` (`CDice::AntiLog @ 100014c0`): x is a single-precision log value.
y = x + 0.5 (double); if y > FS then y = FS; n = trunc(y) (toward zero, the C runtime
`_ftol`); result = ((HI[(n >> 8) & 255] · LO[n & 255]) >> 20) - 1 with a signed 64-bit
product and arithmetic shift; the low 16 bits are stored. So the output depends only on the
integer n. AntiLog(n) is about floor(10^(n/S)) - 1, so it inverts LUT only to within one
code: AntiLog(0) = 0, but code 1 (LUT 1170.2, n = 1170, 10^(n/S) = 1.99986) comes back as 0,
and log full scale gives 16382, not 16383 (HI[63] = 225394, LO[255] = 76221) **[C, values
checked with Python decimal arithmetic; correction 2026-12-09, ice-port]**.

### 3.3 Gain tables (`CDice::FillGain @ 10002130`) [C]

Two tables indexed by trunc(D) (D = a log-value density difference, section 5.4):
- "low crosstalk" table: 2.3 for indices 0..35, 1.3 for 36..FS-1
  (36 = trunc(FS · 0.00221)).
- "high crosstalk" table: 0.8 for 0..FS-1.

### 3.4 Defect ramp (`CDice::BuildRamp @ 10001220`, recomputed per Process) [C]

b = LUT[trunc(FS · 0.606)] - LUT[FS] and c = LUT[trunc(FS · 0.99)] - LUT[FS]
(for 14 bits: indices 9928 and 16219, b = 15537.44140625 - 16383 = -845.55859375,
c = 16366.015625 - 16383 = -16.984375). Stored: RS = f32(1 / (b - c)) and
RO = f32(b / (b - c)) (RO computed from the unrounded 1/(b - c)). If b = c: RS = -FS, RO = 1.

### 3.5 Constants (all in `.rdata`, no other data tables exist) [C]

0.606, 0.99 (ramp); 0.035 (crosstalk switch); 0.02 and 0.1646 (threshold steps); 0.02 and
1.0 / 0.99 (alpha clamp); 0.007335 (statistics IR floor); 0.125, 0.425, 0.70710677, 0.0625,
0.25 (statistics); 0.111111 (1/9), 0.8, 2, 0.5, 1.6 (blending); 2.3, 1.3, 0.8, 0.00221
(gain); 0.99999 (k = 1 guard). There are **no embedded lookup tables** in the DLL (.rdata is
4 KB of constants and imports, .data is CRT state), so nothing has to be shipped as Kodak data.

## 4. Per-image statistics (`CDice::Stats @ 10001550`, `StatsBand @ 10001720`) [C]

Two numbers are measured from the image itself: the red-to-IR crosstalk k and the mean clean
IR level M.

Sampling: step s = 1 if w·h < 1 000 000, else 4. The image is cut into blocks of 8 × 8
samples taken every s pixels in both directions (a block covers 8s × 8s pixels). Bands of
blocks: nbx = trunc(trunc(w / 8) / s) blocks per band, nby = trunc(trunc(h / 8) / s) bands
(ROI size instead of w, h when an ROI is set). Blocks are visited band by band, left to right.

Per sample (IR value I, red value R, both raw codes) of a block:
- if I <= 0.007335 (i.e. I = 0) the block is marked invalid; the sample adds nothing.
- otherwise: N += I (an integer running sum, **reset only at the start of each band**, not per
  block: a quirk that must be kept); store LUT[I] and LUT[R] in the block's 8 × 8 arrays;
  and accumulate, in double: A += LUT[R]·I², B += LUT[I]·I², Q += I² (I² as a 32-bit integer
  product converted to double).

Per valid block (all 64 samples had I > 0):
- the four 4 × 4 quadrants' means of red log values and of IR log values (sum of 16 floats
  in reverse raster order within the quadrant, times 0.0625, rounded to single; the first
  quadrant's red mean stays in double, see 9);
- block means r̄ = f32(0.25·(sum of the 4 red quadrant means)), ī likewise for IR;
- per quadrant q (order top-left, top-right, bottom-left, bottom-right): dR = f32(red_q - r̄),
  dI = IR_q - ī (kept double for the top-left quadrant, f32 for the other three);
  if dR != 0: ratio = dI / dR; if
  ratio >= -0.125 (unrounded) and f32(ratio) <= 0.425: with a = dR · 0.70710677,
  weight W = (N·N·a)·a; accumulate Sw += W and Sr += f32(ratio)·W (doubles).

After all bands:
- **k** = f32(Sr / Sw) (0 if Sw = 0): the slope of IR log value against red log value between
  quadrants, weighted by the square of the band's IR sum and of the red contrast.
- **M** = f32((B/Q - k·(A/Q)) · (1 / (1 - k))): the IR²-weighted mean IR log value with the
  red crosstalk removed. (Uses the single-precision k; 1/(1 - k) in double.)

Then per Process:
- if k = 1.0 exactly it is replaced by 0.99999 for the cleaner (not for the switches below);
  inv = f32(1 / (1 - k)).
- "high crosstalk" = (k >= 0.035). Gain table: high → 0.8 table, low → 2.3/1.3 table.
- threshold T = f32(log10(1 + t) / log10(N) · FS) with t = 0.02 if k <= 0.035 else 0.1646
  (14 bits: T = 33.432 or 257.254 log units). (At k = 0.035 exactly: gain 0.8 and t = 0.02.)

## 5. The cleaner

### 5.1 Variant, threads and pixel order [C]

`CDice::Process @ 100012d0`: w < 2000 → narrow cleaner (`100021e0`), w >= 2000 → wide
cleaner (`10016890`). Base 4 and Base 8 frames are below 2000 pixels on both sides, so they
get the narrow cleaner whichever side TLB passes as width; a Base 16 frame gets the wide one:
TLB passes the extent across the strip as w, 2000 for the full frame rectangle (2.1) [C].

Each cleaner splits the image: the calling thread does rows 0 .. ceil(h/2)-1, a second
thread (`10007620` / `1001beb0`, same computation) does rows ceil(h/2) .. h-1. Both run left
to right, top to bottom, **in place**: a pixel's neighbours above and to the left have
already been cleaned when it is processed. The two halves only touch each other through the
2 rows on each side of the split. In practice the bottom thread finishes its first rows long
before the top thread reaches the split, so the result equals running **the bottom half
first, then the top half**, each in raster order [I, strong; strictly a race, see 8.4].
**The two threads' code copies are not identical in floating-point order** (correction
2026-12-09, ice-exact): same formulas and the same single/double storage, but different
summation orders (6.1, 6.2). A port must use the bottom copy's orders for rows ceil(h/2) .. h-1.

### 5.2 Defect test [C]

For a pixel with red code R and IR code I: c = (LUT[I] - k·LUT[R]) · inv (the IR log value
with red crosstalk removed). The pixel is a **defect** when M - c > T. Non-defect pixels are
not touched (all four planes keep their values).

### 5.3 Neighbourhood and alphas [C]

Neighbourhood, by position of the pixel:
- at least 2 pixels from every image edge: the 21-pixel disc (5 × 5 without its corners),
  raster index 0..20: (-2,-1) (-2,0) (-2,1) / (-1,-2) .. (-1,2) / (0,-2) .. (0,2) / (1,-2) ..
  (1,2) / (2,-1) (2,0) (2,1) (row offset, column offset); index 10 is the pixel itself. The
  "inner 9" are indices 4, 5, 6, 9, 10, 11, 14, 15, 16 (the 3 × 3).
- otherwise (rows 0, 1, h-2, h-1 or columns 0, 1, w-2, w-1): the 3 × 3 around the pixel,
  clipped to the image (4, 6 or 9 pixels).
"Image edge" is the real image edge, not the thread split.

For each neighbour n (including the pixel itself): c_n as in 5.2, and
alpha_n = clamp((M - c_n) · RS + RO, 0.02, A) with A = 1.0 (narrow) or 0.99 (wide). With the
14-bit constants: alpha = 1 when the neighbour's corrected IR is at most 16.98 log units
(about 1 %) below M, falling linearly to 0 at 845.56 (60.6 % transmission), floored at 0.02.
Clamp rule: if the value > A → A; else if < 0.02 → 0.02; else the value (rounded to single).

### 5.4 Edge pixels (clipped 3 × 3, both variants) [C]

With W = sum of the alphas, and for each visible plane P its log values LUT[P_n]:
- Cm = sum(alpha_n·c_n) / W; D = M - Cm; G = f32(D · gain[trunc(D)]).
- new P = AntiLog(f32(sum(alpha_n·LUT[P_n]) / W + G)) for P = R, G, B.
- new IR = AntiLog(f32(k · LUT[newR] + M / inv)) (uses the red value just written).

So the defect pixel becomes the cleanliness-weighted mean of its 3 × 3 (itself included,
weight >= 0.02), brightened by the IR density deficit of that mean times the gain.

### 5.5 Interior pixels, narrow variant (w < 2000) [C]

W21 = sum of the 21 alphas, W9 = sum of the inner 9, b9 = f32(f32(W9) · 0.111111) (mean inner
alpha), a1 = alpha of the pixel itself. Means (all cleanliness-weighted):
C21, C9 (corrected IR), and for each visible plane P: P21, P9; c1 and P1 are the pixel's own
values. Then:
- dC9 = f32(C9 - C21), dc1 = f32(c1 - C9), D = M - C21, G = f32(D · gain[trunc(D)]).
- new P = AntiLog(f32( ((P9 - P21) - dC9)·b9 + ((P1 - P9) - dc1)·a1 + P21 + G )).
- new IR as in 5.4.

Reading: start from the 21-disc mean, add back the 3 × 3 band detail with the IR's detail in
that band removed, weighted by how clean the 3 × 3 is, and add back the pixel's own detail
with its IR detail removed, weighted by its own cleanliness; then the IR-deficit gain term.
With all alphas 1 and gain 1 this is exactly "visible log minus corrected IR log plus M",
i.e. division of the visible by the IR transmission.

D is not clamped here: D < 0 indexes the gain table below its start (8.3).

### 5.6 Interior pixels, wide variant (w >= 2000) [C]

Same means, different combination ("coring" of the visible detail by the IR detail):
- dc1 = c1 - C9; band for the pixel's own detail: [L1, U1] = [f32(0.8·dc1), f32(2·dc1)] if
  dc1 > 0, else [f32(2·dc1), f32(0.8·dc1)].
- dC9 = C9 - C21; band for the 3 × 3 detail: [L9, U9] = [f32(0.5·dC9), f32(1.6·dC9)] if
  dC9 > 0, else [f32(1.6·dC9), f32(0.5·dC9)].
- core(x, L, U) = x - U if x > U; x - L if x < L; else 0.
- e9 = core(P9 - P21, L9, U9), e1 = core(P1 - P9, L1, U1).
- D = max(0, M - C21); G = f32(D · gain[trunc(D)]).
- new P = AntiLog(f32(((e1 + e9) + P21) + G)); new IR as in 5.4.

So visible detail survives only where it is larger than (or opposite to) what the IR detail
predicts for a defect. The wide variant also caps alphas at 0.99 everywhere (edges too).

## 6. Floating-point rules that matter for bit-exactness

- x87 with the process's default precision control: 53-bit (MSVC CRT default) [I, strong:
  the DLL never changes the control word except inside `_ftol`]. Every arithmetic result held
  in a register is a double; a value stored to a `float` variable is rounded to single.
  Products of two singles are exact in double.
- A Rust port therefore uses f64 for register values and `as f32` exactly where the original
  stores to a float. **Which intermediates are stored and which stay in registers differs
  per code section** (x87 register pressure): e.g. in the 21-pixel section all 21 c_n are
  stored as single, in the 3 × 3 sections the first five c_n stay double; in the narrow
  interior section C21 stays double and P21 is stored, in the wide one the reverse.
  Sections 5.4 to 5.6 mark the single roundings known so far with f32(); section 9 lists the
  transcription still to do.
- `_ftol` truncates toward zero (it sets the rounding control to chop) [C, `1002bb0c`].
- Transcendentals (log10 via FYL2X, pow) are computed by the FPU in extended precision and
  only rounded by the following multiply/store. Our check (work/agent_ice/lutcheck.py, plain
  Python decimal arithmetic) shows that f64 arithmetic reproduces every LUT entry: the closest
  non-exact entry is 8e-12 (relative) from a single-precision rounding boundary; one entry,
  i = 999 (log10(1000) = 3), lands exactly on a tie and rounds to even (Rust's `log10(1000.0)`
  must return exactly 3.0; check it in a test). HI/LO entries are at least 8e-4 from a
  truncation boundary.
- Because AntiLog rounds its argument to single and then to a whole log value, operand order
  in the long sums changes the output only when a result falls within about 1e-3 log units
  of a .5 boundary; single-vs-double storage of an intermediate matters more (about 2e-4
  relative noise before that rounding).

### 6.1 Transcribed operand detail [C]

Indices are the raster indices of 5.3 (21-disc) or 0..8 for a full 3 × 3. "Sum a, b, c" means
((a + b) + c) in double; each term alpha·value is exact.

Narrow interior (top half `100021e0` @ 10005270, bottom half the same):
- c_n for all 21: f32. Alphas: f32.
- W9 = f32(sum 16, 15, 14, 11, 10, 9, 6, 5, 4); W21 = f32(sum 20, 19, 18, 17, 13, 12, 8, 7, W9,
  3, 2, 1, 0); b9 = f32(W9 · 0.111111f).
- Inner c and red sums: f32(sum over 6, 5, 4, 16, 15, 14, 11, 10, 9). Outer c and red sums:
  (sum over 8, 7, 3, 2, 1, 0, 20, 19, 18, 17, 13, 12) + inner sum.
- C21 = outer-plus-inner / W21 kept double; R21 = f32(same for red); C9 = inner / W9 double;
  R9 = f32(inner red / W9); R1 = LUT value, c1 = f32 c_10.
- Green and blue inner sums: 14, 4, 16, 15, 11, 9, 6, 5, then the pixel's own term a1·LUT[P_10]
  **in double** (the code stores f32(a1·LUT[P_10]) for P1 but adds the unrounded register value;
  correction 2026-12-09, ice-exact: earlier text said the rounded term was added); the sum is
  stored f32. Outer: green 13, 17, 7, 19, 3, 20, 0, 18, 2, 12, 8, 1; blue 13, 17, 7, 19, 3, 20,
  0, 18, 12, 8, 2, 1; then + inner f32, / W21, kept double (P21).
  P9 = inner f32 / W9 double; P1 = f32(a1·LUT[P_10]) / a1 double.
- Final sum for each colour: t1 = ((P9 - P21) - dC9)·b9, t2 = ((P1 - P9) - dc1)·a1;
  ((t1 + t2) + P21) + G, rounded to single for AntiLog.

Wide interior (`10016890` @ 10019920): W9, W21, inner and outer c/red sum orders as narrow.
C21 = f32, R21 kept double, C9 double, R9 = f32, R1 and c1 as narrow; P1 for green and blue is
the plain LUT value (no alpha division); P9 = f32, P21 double; final ((e1 + e9) + P21) + G.
Green/blue inner order as narrow (own term last, double); **outer orders differ** (F2,
verified 2026-12-09): green 13, 17, 7, 19, 20, 3, 0, 18, 2, 12, 8, 1; blue 13, 17, 7, 19, 20, 3,
0, 18, 12, 8, 2, 1 (3 and 20 swapped against narrow). Coring and the D >= 0 clamp re-read from
10019920..1001a972: as 5.6 (U1 = f32(dc1 + dc1); W21, W9, a1 > 0 guards fall back to M, unreachable).

Bottom-half copies (`10007620` narrow @ 100083c0, `1001beb0` wide @ 1001cc49): every formula and
every f32 store as in the top copy (checked mechanically: the two expression trees are equal
once each sum's terms are sorted); W9 and W21 orders as top; the other orders differ:

| sum | narrow bottom | wide bottom |
|---|---|---|
| c inner | 11, 10, 9, 16, 15, 14, 6, 5, 4 | same |
| c outer (then + inner) | 13, 12, 20, 19, 18, 17, 8, 7, 3, 2, 1, 0 | same |
| red inner | 14, 11, 10, 9, 16, 15, 6, 5, 4 | same |
| red outer | 13, 12, 20, 19, 18, 17, 8, 7, 3, 2, 1, 0 | same |
| green and blue inner (10 last, double) | 4, 14, 16, 15, 6, 11, 9, 5, 10 | 4, 16, 14, 15, 6, 11, 9, 5, 10 |
| green and blue outer | 20, 3, 0, 18, 13, 7, 17, 19, 2, 8, 12, 1 | 3, 0, 18, 13, 7, 17, 19, 20, 2, 8, 12, 1 |

Row-1 interior (narrow `100021e0` @ 10003667; 3 × 3 indices 0..8, 4 = the pixel):
- c_0 .. c_4 kept double, c_5 .. c_8 f32 (x87 register pressure).
- W = f32(sum 8, 7, 6, 5, 4, 3, 2, 1, 0); c and red sums in the order 8, 7, .., 0.
- Green sum order 6, 8, 7, 0, 2, 5, 3, 4, 1; blue 6, 8, 7, 0, 2, 5, 3, 1, 4.
- G and D as 5.4; colour = f32(sum / W + G).

Corner (0, 0) (`100021e0` start; indices: 0 = pixel, 1 = right, 2 = below, 3 = below-right):
all four c kept double; W = f32(a3 + a2 + a1 + a0); sums in the order 3, 2, 1, 0 for c, red,
green and blue.

### 6.2 All clipped 3 × 3 (edge) sections [C, transcribed 2026-12-09, ice-exact]

Method: a symbolic data-flow pass over the disassembly (work/agent_ice_exact/x87trace.py,
recipe.py; static, nothing executed) rebuilt the expression for each of the four AntiLog
arguments of all 40 edge sections (10 per code copy) and checked each against the shape of 5.4;
it reproduces the hand transcription of the row-1 section and the corner above.

Rules common to every edge section, both variants, both threads:
- Shape exactly 5.4: colour = f32(sum(alpha·P) / f32(W) + f32(D · gain[trunc D])),
  D = M - sum(alpha·c) / f32(W); IR = f32(k · LUT[new R] + M / inv).
- W, the c sum and the red sum: descending 3 × 3 index (index k = (dy + 1)·3 + (dx + 1), 4 = the
  pixel; absent neighbours skipped).
- c of the first five present neighbours in raster order stays double, from the sixth on it is
  stored single (alpha computed from the same value). 4-pixel corners: all double.
- Alpha cap: 1.0 narrow, 0.99 wide.
- The wide top copy's edge sections equal the narrow top copy's; the wide bottom copy differs
  from the narrow bottom copy only in the 9-neighbour orders marked below.

Green and blue orders (3 × 3 indices; one list = both colours):

| thread | section | green | blue |
|---|---|---|---|
| top | (0, 0) | 8, 7, 5, 4 | same |
| top | row 0, 0 < x < w-1 | 6, 8, 7, 5, 3, 4 | same |
| top | (0, w-1) | 6, 3, 4, 7 | same |
| top | (1, 0) and (y, 0) | 8, 7, 2, 5, 4, 1 | same |
| top | row 1, 0 < x < w-1; (y, 1); (y, w-2) | 6, 8, 7, 0, 2, 5, 3, 4, 1 | 6, 8, 7, 0, 2, 5, 3, 1, 4 |
| top | (1, w-1) | 0, 1, 6, 3, 4, 7 | same |
| top | (y, w-1) | 6, 7, 0, 1, 3, 4 | same |
| bottom | (y, 0) and (h-2, 0) | 8, 7, 2, 5, 4, 1 | same |
| bottom | (y, 1); (y, w-2); row h-2, 0 < x < w-1 | narrow 0, 6, 8, 7, 2, 5, 3, 4, 1; wide 0, 8, 6, 7, 2, 5, 3, 4, 1 | same as green |
| bottom | (y, w-1) | 0, 1, 6, 7, 3, 4 | same |
| bottom | (h-2, w-1) | 0, 1, 6, 3, 4, 7 | 0, 1, 6, 3, 7, 4 |
| bottom | (h-1, 0) | 2, 5, 4, 1 | same |
| bottom | row h-1, 0 < x < w-1 | 0, 2, 5, 3, 4, 1 | same |
| bottom | (h-1, w-1) | 0, 1, 3, 4 | same |

"y" is a general row of that thread (top: 2 .. ceil(h/2)-1, bottom: ceil(h/2) .. h-3). Section
entry points (top narrow / bottom narrow): 10002394, 10002772, 10002cdd, 10003099, 10003667,
10003ebd, 10004478, 10004a01, 10006809, 1000703b / 1000769a, 10007bc1, 10009851, 10009ffc,
1000a57d, 1000aacf, 1000b2a8, 1000b7d3, 1000bba3, 1000c0ec.

## 7. What ICE does not do

No iteration (one pass), no multi-pass mask growth (the in-place raster order is the only
propagation: a cleaned neighbour has a clean IR value and gets alpha near 1), no grain or
texture synthesis, no separate defect mask, no use of the "300" and film-type fields, no
dependence on resolution other than the width switch at 2000 and the statistics step at one
megapixel.

## 8. Edge cases [C unless marked]

1. k = 1.0 → 0.99999 inside the cleaner only.
2. Pixels with I = 0 invalidate their statistics block, but the per-sample sums A, B, Q and
   the running N still include the samples before it in the band.
3. Gain index below 0 (narrow interior, D <= -1) or at/above FS: reads outside the filled
   part of the 65 536-entry table, i.e. the LUT's unwritten tail or the other gain table's
   tail. The object comes from a ~780 KB `operator new`, which on Windows is fresh zeroed
   memory, so those reads give 0.0 and G = 0 [I, strong]. Replicate as "gain = 0 outside
   0..FS-1". Layout (from the cleaners' set-up, 100021e0..1000226e): LUT at object +0x28C4,
   low-crosstalk gain table at +0x428C4, high-crosstalk at +0x828C4, 65 536 floats each, object
   end +0xC38C8. A negative index on either gain table lands in the unwritten tail of the table
   before it (LUT entries >= 16384, or the low table's entries >= FS), an index >= FS in its
   own unwritten tail, for every |D| <= FS. The object (800 968 bytes) is above the Windows
   heap's direct-allocation threshold (about 508 KB), so the heap takes it straight from
   VirtualAlloc, whose pages are zero; nothing in Begin writes those tails. Still [I]: the
   heap mechanism is the OS's, not read from this binary.
4. Pixel order across the thread split (5.1) [I, strong].
5. AntiLog of an argument <= -1.5 gives a negative n and the code 0xFFFF; possible only for
   extreme negative corrections [C for the mechanics, reachability not studied].
6. nby = 0 (image under 8·s rows) makes the band loop run ~2^32 times in the original; TLB
   frames never hit it.

## 9. Status and remaining transcription

| Part | Status |
|---|---|
| Interface, TLB call, buffer layout | complete [C] |
| Tables (LUT, HI/LO, gain, ramp, threshold) | complete, robustness checked |
| Statistics k, M | complete; per-operation rounding listed in 4 except the quadrant-sum chains (reverse raster, first red quadrant mean kept double) |
| Defect test, alphas, neighbourhood rules | complete |
| Narrow interior formula | complete incl. all sum orders, both threads (6.1) |
| Wide interior formula | complete incl. all sum orders, both threads (6.1; outer G/B differ from narrow) |
| Edge sections (10 per code copy, 40) | complete: orders and storage (6.2) |
| Bottom-half threads | same formulas and storage as the top copy, different summation orders (6.1, 6.2; correction 2026-12-09: earlier text said identical) |
| Remaining inexactness | thread race (5.1, [I]); gain reads outside the filled tables read zero (8.3, [I]); 53-bit precision control ([I]) |
| ROI variants, DefectCount | not needed by TLB |
