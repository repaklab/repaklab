# ECN-2 motion-picture colour negative (Kodak Vision3)

Support for motion-picture colour negative developed in the ECN-2 process: Kodak Vision3 50D
(5203), 250D (5207), 200T (5213), 500T (5219), bought as 35 mm stills film with or without the
remjet backing removed (CineStill's films are remjet-free Vision3). **Everything here is ours**:
the original software has no ECN-2 film (§1). Code: `crates/pakon-fx35/src/ecn2.rs`,
`session::mode::FilmType::Ecn2`, `colour::Path::Ecn2`, `roll::FilmChoice::Ecn2`; GUI Scan screen
film control and the Roll screen's film list. Labels: [V] verified (measured or tested),
[I] inferred (film knowledge, not measured on an ECN-2 roll here).

## 1. What Kodak's software knows about ECN-2: nothing [V]

- The DX product table Kodak ships (`common-ProdCodeTable.dpi`, last revised 2006) lists ISO
  speeds of consumer still films only (Konica, Fuji, Agfa, Kodak Gold/Max/Royal Gold/Advantix,
  Imation, ORWO, ...): no motion-picture stock.
- The Ansel install's film-dependent data (noise, sharpening, PNR profiles, scene balance) exist
  for source types colour negative 35 mm / APS / 110 / 120, colour positive, archive and digital
  camera, and PNR profiles per consumer film; nothing for ECN-2.
- TLB / TLA / tlx / PakonIMAu know the film colours colour negative, positive, B&W and B&W C41
  (light configs ColNeg, BnW, BnW_C41); no ECN, Vision or motion-picture string.
- The only per-film hook in Kodak's colour-negative rendering is the film LUT before the SCPLut
  (`docs/re/ansel.md` §1 step 2), keyed by product / generation code; the install's one table is
  the identity. We leave it at the identity for ECN-2 too (§4).

## 2. Scanning: exactly as colour negative

`FilmType::Ecn2` takes colour negative's light config (ColNeg: D = 0.144 / 0.4 / 0.715, film
duties = open-gate duties × 10^D), thresholds (DetectWhite_G / DetectFilm_G 61000 / 54000),
FILM_COLOR 1, IR, Base 4. `scan.txt` says `film ecn2`; the hardware sees no difference.

Why that is right, in numbers [V on three C-41 rolls of this unit, `work/captures/hw6-b16`,
`scan9-bali`, `scan5`; ECN-2 side I]:

| | R | G | B |
|---|---|---|---|
| film base, 14-bit corrected (99.5th percentile; open gate = 16000) | ~9500 | ~6800 | ~8450 |
| film base as scanner density | 0.37 | 0.77 | 0.99 |
| a base thinner by this saturates (clip margin) | 0.23 D | 0.37 D | 0.28 D |
| G film-start/end margin against 54000 (re-based 58435) | | 0.29 D (0.32 D) | |
| densest part of the negative above the 14-bit floor | > 2 D | > 2 D | > 2 D |

The film duties do not adapt to the film (G already sits at its cap of 1.0): the base only
moves the whole histogram. Vision3's base (Status M roughly R 0.2, G 0.6, B 0.85) is within about
0.1 D of consumer C-41 bases [I], well inside these margins: nothing clips, film start and end are
found, and a slightly denser base costs at most a tenth of the more than 2 D of headroom.

**Remjet left on** (film developed without the ECN-2 pre-bath): the carbon backing makes the
strip nearly opaque in visible light and IR. The scan finds the film (it is dense) but the
pictures are near black. [`ecn2::remjet_suspect`] flags a colour-negative roll whose film base is
below 1500 (14-bit) in every channel, about 0.65 D denser than the C-41 bases above; the Roll
screen then says so instead of the rendering note. **Remjet residue** (specks) is opaque in IR as
well, so the IR plane marks it as defects and IR cleaning fills it in like dust [I]; Vision3's dyes
are IR-transparent like C-41's, so IR scanning works as for C-41 [I].

## 3. Plain rendering: colour negative's, balanced per channel (ours)

The plain rendering of colour negative subtracts the film base and divides all three channels by
one common span (the 99.5th percentile of density above base), relying on the unit's NegMatrix to
make C-41 neutral. For ECN-2 (`colour::Path::Ecn2`) each channel is additionally scaled to its own
span: gain_c = span / span_c, limited to 1/1.5 .. 1.5 (`ecn2::balance_gains`,
`colour::Display::gain`), so the densest part of each channel (the positive's highlights) maps to
the same display value. This one step covers what differs from C-41 on the plain rendering:

- contrast: the span is measured on the roll, so the lower gamma of Vision3 is normalised like
  any other roll's range;
- dye set and mask: per-channel differences of contrast against the C-41-calibrated NegMatrix;
- daylight / tungsten: a tungsten stock shot in daylight (or the reverse) gives a per-channel
  density shift that the balance removes. A deliberately warm or cool roll is balanced too;
  the user's colour adjustments and curves (docs/design/gui.md §7.8) put a look back.

The gains are 1 for every other film, and the display value is then computed exactly as before
(`x / span × 1.0`), so C-41 output is bit-identical.

## 4. Kodak rendering: Kodak's colour-negative path, film step on

Kodak's path runs unchanged on ECN-2 (`colour::Path::colour_negative`): TLB's 12 bits, scene
balance per frame, falloff, `rpd.pf` → `srgb.pf`. Why no ECN-2 terms:

- Kodak's scene balance (SBA) balances every frame against its own content and the roll's film
  base (Dmin), so a tungsten / daylight mismatch is corrected like any C-41 film shot under the
  "wrong" light, and the mask is handled by the measured Dmin.
- Vision3's contrast is about Portra's (gamma ~0.55-0.6) [I], a film Kodak's path renders well.
- There are no Kodak data for ECN-2 to fill the film-LUT hook with, and a guessed contrast LUT
  would be ours pretending to be Kodak's.

ECN-2 film carries no DX edge code (Vision3 has KeyKode edge print; respooled rolls have no DX
on the film). Without a code Kodak's film step (FOS, docs/re/ansel.md §6) would not run and leave
casts, so on an ECN-2 roll "Read from scan" without a code, and any chosen Vision3 stock, give the
roll correction the same placeholder code as "Other colour negative film". The CLI `frames
--kodak` does the same for an ECN-2 scan without `--kodak-dx`.

## 5. Choosing ECN-2

- **Scan screen**: the Film control reads C-41 / ECN-2 / Slide / B&W. ECN-2 allows IR and
  Base 4 like C-41. Settings keep the old numbers (`film = 0` C-41, 1 slide, 2 B&W, 3 ECN-2).
- **Roll screen**: on an ECN-2 roll the film list holds the four Vision3 stocks with their
  balance and speed ("Vision3 500T (tungsten, ISO 500)") instead of the C-41
  films; `edits.txt` saves the choice as `film ecn2 500t`. The stock names the film; both
  renderings balance the light themselves (§3, §4), so the stock's T / D does not change the
  pixels.
- **CLI**: `scan --film ecn2`; `frames` reads `film ecn2` from scan.txt.
- A roll scanned as C-41 can be rendered as ECN-2 by changing its scan.txt line to `film ecn2`
  (nothing else in the scan differs).

## 6. To verify on a real Vision3 roll

Nothing above has seen ECN-2 film. What to scan, and what to look at:

1. A remjet-free Vision3 roll (e.g. CineStill 800T or 50D, or Vision3 developed in ECN-2),
   Base 16, ECN-2, IR on: scan.txt's corrections line and the film base (the strip's clear
   film; `work/agent_ecn2/base_margin.py <scan dir>` prints it) against §2's table; frames found
   as on C-41.
2. The same stock shot in matching light and in mismatched light (500T in daylight without a
   filter): plain and Kodak renderings both neutral by default (§3, §4).
3. A frame with a grey card or other known neutral: the neutral picker and the default render.
4. If available, an ECN-2 roll developed in C-41 with remjet residue: the IR plane shows the
   specks, IR cleaning removes them; and, if a strip still has its full remjet, the Roll screen's
   remjet note.
5. A C-41 roll (e.g. Portra 400) in the same session for comparison of contrast: if Vision3 comes
   out clearly flatter than Portra in Kodak's rendering, measure the ratio of the two films'
   density ranges on a grey scale and consider an ECN-2 film LUT (§1) or a default contrast.
