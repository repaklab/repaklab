# Open questions

What is still open across `docs/`, as of 2026-12-24. The numbered lists in the individual documents keep the answered
questions with a pointer to the answer; this page lists what is left. When something here is settled, record the answer
in the document it belongs to and delete the row.

## Affects results or users

| Question | What it needs | Where |
|---|---|---|
| Linux builds with a scanner (udev rule, load, scan) | a Linux machine | design/release.md §7 |
| Kodak colour: the neutral balance is checked on Kodak's own scan for four dense frames only; normal and thin frames, rolls with a DX code and the skin step (reference frame f21, about 45 codes off) are not | a raw capture together with Kodak's saved pictures of such a roll | re/ansel.md §13, "The balance on Kodak's own scan" |
| IR scans: B reads about 3 % lower than in a plain scan, cause not found (the G offset is explained: Kodak's own behaviour, kept) | offline analysis first, then perhaps a test scan | design/session.md §11.9b |
| Half-frame and XPan framing, only checked on synthetic rolls | real film in those formats | design/frame-geometry.md §1 |
| Slide colour, never compared with a real slide | a slide scan | re/ansel.md §16 |
| How long the host may stall before image data is lost | a dark read with a deliberately slow reader | design/firmware.md §18 q5 |

## Open, but nothing depends on it

We reproduce the original's behaviour here, or do not use the feature.

- FX2 pins PE4, PE7 and PA4-PA7, the CTL steps of the arm sequence, the exact I2C speed, USB suspend during a session,
  `A0` after renumeration: design/firmware.md §18.
- FPGA registers 1, 2, 3 and 0xA (we write the original's values): re/host-stack.md §3.3.
- PicL commands 0xD5 / 0xD6 and PicM 0xB3 / 0xB4 / 0xA7 / 0x86 (never sent), and why the light-board timing device did
  not gate the LEDs in our early tests: re/pic-firmware.md §7.
- What drives the guide/DX emitters and what the DX pots do: re/capture-xp.md §7.
- Why a sync loss repeats in the original's scans: re/capture-scan.md §8.
- FX2 type-5 messages and the info block `10 20 00 30`: re/fx2-firmware.md §10.
- KCMS's grid and interpolation (we use our own standard evaluation): design/session.md §12, re/ansel.md.
