# The original software's film scan, from a USB capture (run 5)

Run 5 (`work/captures/run5/xp_f135.pcap`, 839 MB, gitignored): power on, F235Ldr firmware load, TLXClientDemo start
(auto-init), then the user fed a 35 mm colour negative and scanned it more than once. One scan reported "CN_Global
FN_uiGetScanLines EC_DRV_LostSync (1003)". Same set-up and capture method as `capture-xp.md` (VirtualBox, XP guest,
TLA/TLB, F-135 Plus: PicL 0x40, PicM 0x44).

Tools (all under `work/agent_scan-from-capture/`): `stream.py` (streaming pcapng decoder: event log plus the EP6
payload per segment), `compress.py` (pairs EP1 OUT/IN, folds repeating cycles), `markers.py`, `tailgrid.py`,
`xferphase.py` (line-marker and per-transfer analysis), `rate.py`, `chanlag.py`, `strip.py` (images). Derived files:
`work/captures/run5/dec/` (events, compressed timeline, EP6 segments), `work/captures/run5/frames/` (PNGs).

Tags: **[V]** seen in the capture, **[C]** read from code (TLB decompilation, firmware disassembly), **[I]** inferred.
Times are seconds from the first packet of the F135 capture.

---

## 1. Timeline

| t (s) | What | EP6 |
|---|---|---|
| 0.0-5.4 | enumeration, TLB init: the same packets as capture-xp.md §2 | none |
| 93.1-96.2 | Advance Film: forced poll pass, `A5 FE 7F`, `A0`, 3.0 s, `A2` (capture-xp.md §5) | none |
| 100.2-258.6 | **film track test** (§6): PicL `D2 = 0`, motor at three speeds, 22 000 PicL `0x93` reads, motor stop, `D2 = 1` | none |
| 313.79-335.47 | run-time corrections before the first scan: dark offsets, LED current/duty, gain (§2) | segment 0: 5 244 transfers |
| 347.94-409.27 | **scan 1** (§3): 60.6 s of data, ends by sync loss (§5) | segment 1: 16 241 transfers |
| 428.14-507.26 | **scan 2**: same sequence, 73.3 s of data, ends by sync loss | segment 2: 19 997 transfers |
| 599.61-629.71 | Advance Film 30 s (`A5 FE 7F`, `A0` … `A2`): the film is run out | none |
| 634.10-634.15 | process exit: FPGA reg 9 = 0x001F, 0x0017 | none |

Every EP6 transfer in the capture is exactly **0x5000 = 20 480 bytes**, completed with status 0, fully captured;
there is no short, failed or zero-length EP6 completion [V]. VirtualBox records each EP6 submission at the same
timestamp as its completion, so the guest's queue depth cannot be read from the capture [V]; TLB's default is one
transfer in flight (session.md §8.3) [C].

---

## 2. The corrections that run before a scan (313.79-335.47) [V]

The user pressed Scan at about 313.8 s; TLB first ran the run-time corrections (scanner-control.md §9.4), because
none had been made in this process. They follow the run-4 calibration of capture-xp.md §8, but with the **Base 16**
resolution entry instead of Base 8:

| Step | Packets | Values |
|---|---|---|
| forced poll pass | FX2 STATUS, PicL reg 2, `90`, `83`, `84`, `88`, PicM reg 2 | `90` → `01 30` (guide sensors "covered", capture-xp.md §4) |
| ResetFifos, DX start | `02 04 10 01 84 02`, `04 03 40 00 8A`, PicL `02 06 40 03 91 3C 00 01` | 0x91 = DX start `{u16 0x003C, u8 1}` |
| calibration window | PicM `82` reg 4 = **0x0006**, reg 5 = **0x0821** | 2081 = H 2000 + O 81 (this unit's EEPROM Base-16 offset, cal-from-capture) |
| ResetFifos, acquire, LED | `84 02`, `8A`, reg 0 = 0x0061, AFE gains regs 2/3/4 = 0x0D, reg 9 = 0x0310 | |
| dark offsets | AFE regs 5/6/7 from 0x0A in steps of 8 (each pass: ResetFifos, ~0.2 s of lines) | final reg 5 = 0x2F, reg 6 = 0x2C, reg 7 = 0x2E |
| LED currents | `80 01`, then `81` stepping from `01 00 01 00 01` to `05 00 04 00 07`, each followed by `82` and ~1.4 s of lines | final `{B 5, IR 0, R 4, G 7}` |
| duty/gain passes | `82` on-times stepped (B ≈ 0xA5, R ≈ 0x2A1-0x2C3, G ≈ 0x17B), AFE reg 2 (gain of the first sample) stepped 0x0E → **0x20** | regs 3, 4 stay 0x0D |
| end | reg 0 = 0x0060, ResetFifos, **reg 4 = 0x0051** (scan window), `82 5B 03 00 00 CB 03 00 00 B9 03 D6 03`, reg 9 = 0x0014 | lamp left on |

Calibration line length, measured: markers every **6225 samples = 2075 px** (= P + O − 6 = 2000 + 75) [V], the
Base-16 counterpart of run 4's 4671 samples. Period word 0x03D6 = 982 throughout (integration 0x0FFD unchanged since
init, clock 2 083 333, cal-from-capture) [V]. The calibration segment has 83 irregular marker spacings, each right
after a ResetFifos (~27 ms gap): the flushes between passes, not data loss [V].

---

## 3. Scan sequence (scan 1; scan 2 differs only where noted) [V unless tagged]

| t (s) | Packet → reply | Meaning (TLB, scanner-control.md §5.4) |
|---|---|---|
| 347.94-347.99 | forced poll pass: PicL reg 2 → `00`; `90` → `… 01 30 …`; `83` → `00`; `84` → `80 02`; `88`; FX2 STATUS; PicM reg 2 | `bBeforeScan` → `bResetAllPicErrors` |
| 348.00, 348.02 | `02 04 10 01 84 02`, `04 03 40 00 8A` (+STATUS) | ResetFifos |
| 348.04 | `02 0F 40 0C 82 5B 03 00 00 CB 03 00 00 B9 03 D6 03` | LampOn: scan on-times **B 859, R 971, G 953, period 982** (the LEDs are still enabled from §2, so no `80`/`81`) |
| 348.06 | `02 05 44 02 A5 E4 16` | motor speed **0x16E4 = 5860** |
| 348.08 | `04 03 44 00 A0` | motor run forward |
| 348.17 | control `CLEAR_FEATURE(ENDPOINT_HALT)` on EP 0x86 (bmRT 02, wIndex 0x0086) | pipe reset before the first ReadFile; **scan 1 only** (none before scan 2 or before the calibration) |
| 348.20 | PicM `82` reg 9 = **0x0214** | front panel: scanning |
| 348.24 | PicM `82` reg 0 = **0x0061** | acquire on; first EP6 data 5 ms later |
| 348.25 | PicL `02 06 40 03 91 3C 00 01` | DX start (`bDrvCcdAcquireAndDxStart` 10009bf0: `82 00 61` then `91`) [C] |
| 348.47 | reg 9 = **0x0215** | film LED state |
| 348.49-408.82 | FX2 STATUS `03 01 10` every ~10-12 ms (all `00 AA` or `80 AA`); one PicL flag 0x02 pass at 365.64 (ack `06 00 02`, `90`, `84`, `88`) | poll thread + scan-line reader; no motor or lamp command during the scan |
| 408.83 | reg 0 = **0x0060** | acquire off (after the sync loss, §5) |
| 408.84 | PicL reg 2 → `00` | |
| 408.85 | `02 04 40 01 80 00` | LampOff (LED enable 0) |
| 408.87-408.90 | `84 02`, `8A` | ResetFifos |
| 408.93 | `04 03 40 00 92` | PicL **0x92** "DX stop" (COMMAND, no data) |
| 408.97 | `04 03 44 00 A2` | motor stop |
| 409.00, 409.27 | reg 9 = 0x0217, then **0x011B** | scan over, then status LED "error" (§4) |
| 409.28-428.13 | poll cycle FX2 STATUS, PicL reg 2, FX2 STATUS, PicM reg 2, ~33 ms | error-state polling |

Scan 2 (user restarted it): forced pass 428.15, reg 9 = 0x0017, ResetFifos, **`80 01`** (the LEDs were switched off
after scan 1), the same `82` on-times (428.31), then **4.95 s idle** (lamp settle, `bDrvLampOn`'s WaitForLamp, see
cal-from-capture), `A5 E4 16` 433.28, `A0` 433.30, reg 9 = 0x0217 → 0x0295, reg 0 = 0x0061 433.46, `91 3C 00 01`
433.48, reg 9 = 0x0215 433.58; data until 506.76; the same stop sequence 506.77-506.96 and reg 9 = 0x011B at 507.26.
Order rule [V twice]: lamp on-times → (settle) → motor speed → motor run → acquire → DX start; stop: acquire off →
LampOff → ResetFifos → 0x92 → motor stop.

What is **not** sent at scan time: no FPGA reg 6 (integration stays 0x0FFD from init), no reg 5 (0x0821 from §2), no
AFE write, no `81`, no PicL `0x89` [V]. All corrections-derived values were set in §2 and stay.

### 3.1 Values: from the calibration or constant

| Item | Value | Source |
|---|---|---|
| FPGA reg 4 / reg 5 | 0x0051 / 0x0821 → 2000 px | EEPROM Base-16 Offset (81) and H = 2000: per unit and resolution [V, C via cal-from-capture] |
| FPGA reg 6, period | 0x0FFD, 982 | init constant (Plus clock) |
| AFE gains 2/3/4, offsets 5/6/7 | 0x20/0x0D/0x0D, 0x2F/0x2C/0x2E | calibration result (§2) |
| LED currents `81` | B 5, R 4, G 7 | calibration result |
| LED on-times `82` at scan | B 859, R 971, G 953 | **not** the calibration's open-gate on-times (B 165, R 673, G 380): about ×5.2 / ×1.44 / ×2.5 of them. A film-dependent (colour-negative mask) boost computed by TLB [I]; R is near the cap period − 11 [I] |
| motor speed | 0x16E4 = 5860 | registry/EEPROM `MotorSpeed` × `MotorAdjustDrag`/1000 (scanner-control.md §5.4) [I which entry] |
| DX start | `91 3C 00 01` | constant here [V] |
| EP6 transfer | 0x5000 | TLB default [C] |

---

## 4. Front panel (FPGA reg 9) [V values; bit groups from capture-xp.md §2.1]

| Value | Status group (bits 2, 3, 8, 9) | Film group (bits 0, 1, 6, 7) | When |
|---|---|---|---|
| 0x0014 | code 2 (ready) | code 3 | idle after init, after the corrections |
| 0x0310 | code 0xC | code 3 | corrections running |
| 0x0214 | code 8 | code 3 | scan 1 start, before acquire |
| 0x0295 | code 8 | code 8 | scan 2 start, before acquire |
| 0x0215 | code 8 | code 2 | scanning (both scans, ~0.2 s after acquire) |
| 0x0217 | code 8 | code 0 | scan stopped |
| 0x011B | code 4 (error) | code 0 | after both scans (sync loss) |
| 0x0017 | code 2 | code 0 | idle with film loaded |
| 0x001F | code 0 | code 0 | exit (`CiScanner` destructor) |

User observation: orange while idle, green while scanning, a dim red glow at idle. So the idle states 0x0014/0x0017
(status code 2) show orange, and code 8 (bit 2 with bit 9) shows green [I: the mapping of bits to LED colours is
inferred from one observation per state; the "error" LED state after each scan was not reported].

---

## 5. Image data

### 5.1 Format [V]

- 16-bit LE samples; line = **6000 samples = 2000 px × 3**, pixel-interleaved; the first sample of a line has bit 0
  set, every other sample has bit 0 clear (27 683 of 27 683 good lines in scan 1, 34 064 in scan 2: no stray odd
  sample). So the data is 15-bit with the line marker in bit 0, and the marker sample is a data sample (c0 of pixel 0).
- The stream after ResetFifos + acquire starts **one sample before** the first marker (marker at sample 1 in both
  scans).
- Channel order: c0, c1, c2 = **R, G, B** (the frames look natural with that assignment: sky blue, grass green, skin)
  [V by eye].
- **Channels are offset along the film**: features appear in c1 ~7.9 lines and in c2 ~15.8 lines after c0, constant
  across the line (18 bands) and in both scans (`chanlag.py`) [V]. The sensor rows are spaced ≈ 8 lines at this
  speed; a scan path must delay R by 16 and G by 8 lines (or resample) to register the colours. Where TLB does this is
  not found yet (open question).
- Other resolutions (not scanned by us; external corroboration from pakon-reference, measured on two units): Base 8
  without IR 4500 samples (1500 px × 3), Base 4 without IR 3000 (1000 px × 3), Base 4 with IR 4000 (1000 px × RGB,
  then a planar IR block in the same line). All follow host-stack.md §4's P × ch rule. Calibration lines are longer
  (P + scan-offset pixels, §2), so scan strides must not be reused for them.
- Line rate (VM timestamps): 457.6 lines/s (scan 1), 465.7 lines/s (scan 2) = 5.5-5.6 MB/s [V].
- Geometry: frame pitch ≈ 3240 lines, frames ≈ 3080-3110 lines long, 2000 px across the 24 mm frame height
  (the full frame fits) → ≈ 85 lines/mm along the film at speed 5860 [V from the images].

### 5.2 Scans and lines

| Scan | EP6 bytes | Grid lines | Good lines (marker on grid) | Data time | Content |
|---|---|---|---|---|---|
| corrections | 107 397 120 | (6225-sample lines) | — | 21.3 s | dark/LED passes |
| 1 | 332 615 680 | 27 717 | 27 683 | 60.57 s | film leader (≈ 3000 lines of base), then ≈ 8 frames (by eye on the strip), stopped mid-frame |
| 2 | 409 538 560 | 34 128 | 34 064 | 73.29 s | starts mid-frame (the film had stayed in the transport), ≈ 10 frames, stopped mid-film |

### 5.3 The LostSync failure: where and why

**Where [V].** Both scans end the same way. In scan 1 the markers sit on the 6000-sample grid up to line 27 682
(stream byte 332 186 004, transfer 16 219, t = 408.73); from transfer 16 220 on the marker lands elsewhere in the
line and jumps again 9 more times over the last 35 lines (transfers 16 220-16 240). Scan 2: the same from line
34 063 (transfer 19 959, t = 506.63), 5 jumps. TLB's reader checks bit 0 of each line's first sample; on a miss it
reads FX2 STATUS and reports `EC_DRV_FifoOverflow` (0x3EE) if bit 1 is set, else **`EC_DRV_LostSync` (0x3EB)**
(`CiScanner::uiGetScanLines_5` 1002f550, the branch just before label 1003033c) [C]. Every FX2 STATUS reply in both
scans is `00`/`80` (bit 1 clear) [V], so TLB raised LostSync. TLB stopped 94 ms (scan 1) and 138 ms (scan 2) after
the first bad transfer arrived (acquire off at 408.83 / 506.77) and set the status LED to error (0x011B) both times.
So **both** scans ended with LostSync, not only the one the user noticed [V for the data and LED; I that the second
dialog was not noticed or not shown].

**What was lost [V].**
- On the USB side nothing: every transfer is a full 20 480 bytes, status 0, in order, no gap above 18 ms anywhere in
  the scans, and none of the transfers after the first jump repeats any of the 200 transfers before it
  (`xferphase.py`).
- The jumps are not whole USB packets: the first one is a loss of 3899 samples (mod 6000), and no loss of the form
  3899 + 6000k samples is a multiple of 256 samples (512 bytes). Samples were dropped **before** the FX2 packed them
  into 512-byte packets, i.e. between the FPGA and the FX2 FIFO.
- Every jump falls in the stretch between the last marker of one 20 480-byte transfer and the first marker of the
  next; inside each transfer the markers stay exactly 6000 samples apart (15 of 15 jumps; by chance alone ≈ 0.6^15).
  In the persistent phase several consecutive transfers start their first line exactly 200 or 208 samples in.

**Why [I, strong].** Data is lost at the moments when one transfer has completed and the next has not yet been
posted: the FX2's EP6 FIFOs (4 × 512 bytes, AUTOIN, fx2-firmware.md §6) fill, the GPIF stops reading, and the
FPGA-side buffer overruns and drops samples. That is a host-side throughput/latency problem (one 20 KB transfer in
flight under TLB's default, passed through VirtualBox), not a scanner fault. The FX2 overflow flag (STATUS bit 1) did
not report it; per the firmware that flag is only set in one mode (`B19F == 2`, fx2-firmware.md §5) [C], so the
device gives no warning. Not explained: why the first loss leads to repeated losses for the rest of the scan (the
host did not visibly slow down; the VM timestamps are reap times, not bus times).

**For our driver.** Keep several transfers queued on EP 0x86 at all times (we already queue 4), check the marker on
every line, and on a miss stop or resynchronise and report the line number; FX2 STATUS bit 1 cannot be relied on.

### 5.5 Red-LED line-to-line flicker: caused by a wrong power supply (12 V instead of 15 V) [V data, C for TLB]

- **Cause, verified 2026-12-06**: every scan and calibration up to then, ours and the original's XP runs 4/5, ran on
  a 12 V 3 A supply; the scanner is rated 15 V 3 A. On 15 V the red flicker is gone (excess R-vs-G line rms over the
  G-vs-B control: 0.60 % on 12 V (scan3) → 0.00 % on 15 V (scan8-15v), same reel, Base 16), and the red current
  response is linear again (current 1 → 2 → 3: ×2.0, then saturated; on 12 V ×1.75, ×1.9, ceiling). The
  constant-current red string had run out of headroom (pic-firmware.md §8.1). Not a fault of the unit. The
  measurements below are kept as the record of the 12 V behaviour.
- **What on 12 V** (banding analysis, work/reports/banding.txt): the R channel has abrupt, multiplicative, common-mode steps
  from one scan line to the next (all pixels together, step size proportional to the level, i.e. the red light),
  holding for a few lines and jumping back; G and B do not. Robust line-step sigma R/G/B: ours 0.52/0.22/0.20 %,
  the original's scan 1 0.57/0.19/0.16 %, scan 2 0.48/0.21/0.19 %; steps above 1 % per 1000 lines: ours 85, the
  original's 87 and 63. In uniform areas the R level jumps by up to ~3 % for a few lines; this shows as faint
  cyan/pink bands across the film travel. The original's open-gate calibration lines show it too (R line-mean rms
  1.56 % vs G 0.20 %, B 0.22 %), and so do the original's own duty rounds (R on-time jumping 673..707 between passes
  while G and B stay put). Step positions are weakly phase-locked to a ~35-line period in ours and both original
  scans; the mechanism is inside the light board [I] (a constant-current red string at the edge of its headroom fits,
  pic-firmware.md §8.1 [I]).
- **Same in the original's data**: it is the scanner, not our driver (same operating point, same size).
- **TLB does not correct it**: its line reader (`CiList::sub_100246d0`) applies per-pixel dark/bright tables only;
  there is no per-line light normalisation, and the scan window carries no reference pixels [C].
- **Our rule**: `strip.raw` stays exactly what the scanner delivered, and `frames` follows TLB's own pipeline only;
  we deliberately do **not** add a flicker correction that would mask a hardware problem. (An offline estimator
  that reduces the bands exists as a prototype in work/agent_banding/, analysis only.)

### 5.4 Frames rebuilt (`work/captures/run5/frames/`) [V]

- `scan_N_raw.png`: whole strip, 16-bit RGB, raw samples (no correction), film travel horizontal, averaged 8 × 8
  (3460 × 250 and 4258 × 250).
- `scan_N_pos.png`: quick-look positive of the same: transmission = sample / film base (per pixel, the median of 200
  leader lines of scan 1, also used for scan 2, which has no leader), density = −log10, stretched per channel between
  the 0.5 and 99.5 percentiles, gamma 1/1.6. No dark subtraction, no fixed-pattern correction, no channel
  registration.
- `scan_N_fKK_pos.png`: the frames found by a simple gap detector (lines near film-base level in all channels), half
  resolution (≈ 1550 × 1000). Scan 1: frames at lines 3092, 6335, 9568, (14080 partial), 16045, 19436; scan 2: 1305,
  4551, 14303, 17784, 20814, 24170, 27256, 30474. Frames with large thin (sky) areas near base level are missed by
  this detector (scan 1 after line 22383, scan 2 lines 7661-14303); they are in the strips.
- They look like correct photographs: landscapes with sky and clouds, a person on a boardwalk, plants, a metal grate
  with feet; correct orientation and aspect, natural colour after the base normalisation. Visible defects: colour
  fringes along film travel (the 8/16-line channel offset, §5.1), slight banding, no dust/scratch handling.

---

## 6. The film track test (100.2-258.6) [V, C for names]

`CiTLAMain::FuncScanPictures` control 0x10 ("track test", scanner-control.md §10.4): PicL `02 04 40 01 D2 00` (TEC
off), `A5 D8 0E` (3800) + `A0`, 61 s; `A5 60 09` (2400) + `A0`, 28.5 s; `A5 A8 61` (25 000) + `A0`, 68.7 s; `A2`;
`D2 01`. Throughout, PicL `01 03 40 04 93` back to back (21 982 reads, ~7 ms each) → 4 bytes = ADC channels 0-3
(pic-firmware.md §3.2): the readings move while the film runs (e.g. `A3 F3 AC 8D` → `0E 16 AB 8D` in the first phase,
bytes 2-3 `75 68` → `50 4D` in the second), so the four sensor channels respond to film [V]; but no type-7/8 guide
event was queued and `90` stayed `01 30` (compare capture-xp.md §4.4, which assumed the readings never rise above the
thresholds). No lamp, no EP6, no DX events. Who started it (the user or TLXClientDemo) is not visible in the
capture.

---

## 7. Safety notes

- TLB sends PicL **0x92** (`04 03 40 00 92`) after every scan and calibration. NL050A treats 0x92 as a DX-calibration
  step that can write the PicL data EEPROM (pic-firmware.md §3.2, host-stack.md §7 F9). The original software sent
  it twice in this run; our driver must not. Whether the PicL data EEPROM changed can be checked read-only with PicL
  0x0B (capture-xp.md §4.5) [I that it changed; not verified].
- Nothing else in the scan is outside what our session code already sends, apart from the motor (PicM 0xA5/0xA0/0xA2,
  already observed in Advance Film), PicL 0x91 (DX start: RAM only per pic-firmware.md §3.2) and the
  CLEAR_FEATURE(ENDPOINT_HALT) on EP 0x86.

---

## 8. Open questions

1. ~~Where TLB registers the channels, and what the offset depends on.~~ Answered: §9.3 (8 / 6 / 4 lines per
   resolution, applied when a picture is copied out of the strip).
2. ~~How TLB derives the scan on-times from the calibration.~~ Answered: §9.1.
3. ~~How a normal scan ends.~~ Answered: §9.5 (from the image, not the guide sensors).
4. Why the sync loss repeats for the rest of a scan once it starts (§5.3). Open, but only seen with the original
   software in the VM; our scans keep 16 transfers queued and stop at the first missing marker (session.md §11.4).
5. ~~What PicL 0x91's word means.~~ Answered: §9.4 and pic-firmware.md §10.1 (the DX reader's round period). What
   mode 1 selects is not written down; we send the captured value.

---

## 9. Scan parameters: where TLB gets them (scan-params) [C, checked against run 5]

Tags as above; **[C]** = TLB code (addresses), **[V]** = this capture, **[E]** = this unit's EEPROM backup
(`work/eeprom-backup/`, both copies CRC-good).

### 9.1 Scan LED on-times (`82` at scan)

The light config of each film/IR entry (`CiConfigLight`, registry `Scan\DpiBase*_35\ColNeg`, `\BnW`, ...) keeps two
duty sets as fractions of the line period: `DutyCycleOpenGate_R/G/B/Ir` (+0x90..+0xA8) and `DutyCycle_R/G/B/Ir`
(+0x70..+0x88) [C, registry names in `CiConfigLight` 1000fd80].

- `bCalibrateFindLedDutyCycle` (1001ec90) ends with the open-gate duties: after the last pass it still rescales
  every channel once more, duty × 63968 / (brightest 32-line average), and stores that (so the stored open-gate duty
  is one step past the last `82` the scanner saw) [C, store at 1001f3ff].
- If no channel was flagged, it then stores `DutyCycle_c = min(1, OpenGate_c × 10^D_c)` [C 1001f445 `sub_10020230`
  with its "reciprocal" argument 0, stores from 1001f4ba].
- `D` depends on the film colour (`CiScanner+0x374` = the `FILM_COLOR` of the scan) [C 10020230, constants read from
  the DLL at 10065e80-10065eb8]:

  | Film colour | D_R | D_G | D_B | D_Ir |
  |---|---|---|---|---|
  | 1 colour negative | 0.144 | 0.4 | 0.715 | 0 |
  | 8 B&W C41 | 0.1 | 0.25 | 0.25 | 0.08 |
  | any other (B&W 4) | 0 | 0.03 | 0 | 0.08 |

  The same factors, inverted, are the open-gate duty caps during the search (10^−D; a channel above its cap is set
  to cap + 0.001: the 707 R on-times in §2 are exactly that cap).
- At scan time `bBeforeScan` (1002dbd0) calls `bDrvLampOn` with `DutyCycle_*` (through `sub_1002d7f0`); for
  **positive** film (colour 2) the corrections run as colour 1 and a second `bDrvLampOn` then uses the open-gate
  duties (no boost) [C: first LampOn 1002e137, second 1002e40a].
- `bDrvLampOn` (1002c5f0): exact period p = integration × 10^6 / (2 × clock); each on-time =
  `min(ceil(p × duty), trunc(p) − 2)` [C, scanner-control.md §5.3]. Base 16: integration 0xFFD, clock 2 083 333.3 →
  p = 982.32, cap 980.

Check against run 5 [V + C]: the last duty pass (334.79 s, after the `82` with B 165 / R 673 / G 380) measured,
by our re-implementation of TLB's 32-line average (`work/agent_scan-params/dutypass.py`), maxima R ≈ 61 900-61 970,
G ≈ 63 990, B ≈ 63 770. Rescaled open-gate on-time equivalents: R ≈ 694.7-696.0, G ≈ 379.9, B ≈ 165.5.
× 10^D and ceil: **G → 953 (pass), B → 859 (pass, at the top of the interval), R → 968-970 vs 971 captured**: R
needs a maximum of 61 675-61 831, 0.1-0.4 % below ours; R is the noisiest channel (its pass-to-pass maximum moves by
±3 % at the same on-time), and we do not reproduce TLB's exact line window, so R is consistent but not reproduced to
the count. The rule itself (×10^D, cap 1, ceil, cap p − 2) is verified on G and B and on the 707 caps.

Our `ledcal.rs` already stores both sets the same way (`Outcome.open_gate`, `Outcome.film`); a scan sends
`Outcome.film`, provided the corrections ran at the scan's integration time.

### 9.2 Motor speed (`A5` at scan)

`bBeforeScan` 1002e655-1002e6a0 [C]: speed = `MotorSpeed × Adjust / 1000` in 32-bit signed integers (truncating),
where for a visible scan `MotorSpeed` = DPI entry +0x44 and `Adjust` = `MotorAdjust` (+0x24), or `MotorAdjustDrag`
(+0x2C) when the scan control has `SCAN_HasFilmDrag` (0x1000); for an IR scan +0x48 with `MotorAdjust_Ir` (+0x28) or
`MotorAdjustDrag_Ir` (+0x30). `bDriveMotorAdvanceFilm` then clamps to 1000..32766 (Plus) and sends `A5`, `A0`.

The DPI entry is filled from the EEPROM at init (`CiConfigScan::sub_10011a60` lays out the section images:
section A +0x14/+0x1A/+0x20 = Base 4/8/16 `{Offset, MotorSpeed, MotorSpeed_Ir}`, section B +0x08/+0x10/+0x18 =
Base 4/8/16 `{MotorAdjust, MotorAdjustDrag, MotorAdjust_Ir, MotorAdjustDrag_Ir}`; this confirms the field order that
scanner-control.md §9.2 marked [I]) [C]. Registry/compiled defaults, used only if the EEPROM is unusable:
MotorAdjust 1000, MotorAdjustDrag 1008, MotorSpeed(Plus) = round(100 × q) with q as in §9.4 [C 10011e2c-10011e9d].

This unit [E]:

| Resolution | MotorSpeed | MotorAdjust | Speed sent | |
|---|---|---|---|---|
| Base 16 | 5780 (0x1694) | 1014 | 5780 × 1014 / 1000 = **5860 = 0x16E4** | = run 5 [V] |
| Base 8 | 11203 (0x2BC3) | 1000 | **11203 = 0x2BC3** | not captured |
| Base 4 | 25207 (0x6277) | 1000 | **25207 = 0x6277** | not captured |

(Drag variants: 1008 everywhere → 5826 / 11292 / 25408. IR: Speed_Ir 4739 / 7405 / 19225 × 1000/1000.)

### 9.3 Channel registration

TLB stores each scan line as R, G, B planes of the same sensor line and registers the channels only when it copies a
picture out of the strip (`CiBuffer::sub_100013b0` 100013b0, called from `CiBufferStrip::sub_10005600` and
`CiBufferHiRes::bLoadImageFromFilm`) [C]: output R line j = strip line j, **G line j = strip line j + s, B line j =
strip line j + 2s** (the first s output lines get R only, the next s R and G). The stagger s is a per-resolution
constant of the DPI entry (+0x88), installed by `CiBufferStrip::bInit` (10004f35-10004f45) [C]:

| Resolution | s (lines) | G lag | B lag |
|---|---|---|---|
| Base 16 | 8 | 8 | 16 |
| Base 8 | 6 | 6 | 12 |
| Base 4 | 4 | 4 | 8 |

Base 16 matches the measured lag (G 7.9, B 15.8 lines, §5) [V]. The three values also fit a fixed RGB row spacing on
the CCD: lag ∝ 1 / (motor speed × integration) gives 8 → 6.1 → 4.1 from Base 16 to 8 to 4 [I]. The same +0x88 is
also the strip's line-chunk size and the decimation of its 250-pixel-wide framing image (H / +0x88 = 250 at every
resolution) [C].

### 9.4 PicL 0x91 at acquire

`bDrvCcdAcquireAndDxStart` (CiCmdComm 10009bf0) sends `91 {u16 word, u8 mode}` with word = `CiCmdComm+0x58`, set in
`bBeforeScan` from DPI entry +0xAC (visible) or +0xB0 (IR) [C 1002e655]. +0xAC is computed at config load as
q = round(clock × 237 / (integration × P)) [C 10011e2c-10011e8c, constants 237.0 and 0.5 read from the DLL], P = the
entry's pixels per line (+0x68: 2000 / 1500 / 1000). **[Corrected, modes task]** This section first wrote H (the CCD
height, +0x64); that is right only at Base 16 where H = P: Base 8's 117 needs P = 1500 (with H = 2000 it would be 88).
Base 16: 2 083 333.3 × 237 / (4093 × 2000) = 60.3 → **60 = 0x3C** (= run 5 [V]); Base 8: 117 (0x75); Base 4: 263
(0x107, = run 4's `91 07 01 01` [V], §11). The visible words agree with the table in the external reference
pakon-reference (0x3C/0x75/0x107). IR: the same with 118.5 and the IR integration (§11.3): 0xC5 / 0x4D / 0x31, the
reference's IR words exactly. The word is 12.5 × the film speed in mm/s at every resolution [I]. So the word is a line-rate/film-speed timing for the PicL's
DX (edge code) reader; with 0x92 it brackets DX reading. TLB's film detection (§9.5) does not use it. Our scan does
not need it for image data (stage 4 streamed lines without it) [I]; leaving it out also keeps the 0x91/0x92 pair,
whose 0x92 half we may not send, unused.

### 9.5 Film start, film end, frames (without guide sensors)

The scan-line reader (`uiGetScanLines_5` 1002f550) decides from the image, not from the guide sensors [C]:

- Per line, `CiList::sub_100246d0` (100246d0) returns a line mean (one channel accumulator of the corrected line,
  ×4 / H; the G channel by the registry names below [I]).
- Thresholds: light config `DetectWhite_G` (+0x44) and `DetectFilm_G` (+0x48); defaults colour negative 61 000 /
  54 000, B&W 63 500 / 61 500 [C, CiConfigDpi 10010280]. At the third line, if that line is above the film
  threshold, both are re-based on the first 3 lines: white = (sum of the 3 means) / 3 − 100, film = white − (old
  white − old film).
- **Film start**: the first line with mean < film threshold. Before it, nothing is stored; if none is found by
  `NoFilmTimeOut` seconds → `EC_NoFilmTimeOut` (0xC6).
- **Film end** (registry `Test\SenseFilm`, default 1): after film start, the first line with mean ≥ white threshold
  (open gate again) ends the scan; a line counter equal to the strip capacity ends it with `SCANW_MAX_FILM_LENGTH_
  EXCEEDED` (0x1000) instead.
- Run 5 [V]: scan 1 starts with ~100 saturated open-gate lines (raw G 65 534), then film base (raw G ≈ 28 600), so
  the start rule fires at about line 100; the end never came (sync loss first).
- **Frames** are found after the scan, on the strip's decimated framing image (`CiBufferStrip::iFramePictures`
  100079c0, `iFramingFindPictures` 10006e70, ...), with nominal frame length DPI +0x6C (Base 16: 3000 lines) and
  pitch +0x70 (3206). *Correction (framing task):* the algorithm is now decoded, see §10.

### 9.6 Rules for our `scan` (from 9.1-9.5)

- On-times: `min(ceil(p × min(1, open_gate_c × 10^D_c)), trunc(p) − 2)`, D by film colour, open-gate duties from
  corrections made at the scan's integration time.
- Motor: `trunc(EEPROM Speed[res] × EEPROM MotorAdjust[res] / 1000)`, clamp 1000..32766.
- Registration: delay G by s and B by 2s lines (s = 8/6/4 for Base 16/8/4).
- Start/end of film from the per-line G mean against DetectFilm/DetectWhite (re-based on the first 3 lines); never
  from the PicL guide sensors.
- PicL 0x91 is optional; never 0x92.

## 10. Frame finding after the scan (framing task) [C unless tagged]

TLB frames a strip once the scan has ended (`bAfterScan` → `CiBufferStrip::iFramePictures` 100079c0 →
`iFramePicturesSub` 100072c0 → `iFramingFindPictures` 10006e70). Our implementation: `crates/repak-lab/src/frames.rs`.

### 10.1 Inputs and constants

Per resolution (`CiConfigScan` 10011a60, passed to `CiBufferStrip::bInit`):

| | Base 16 | Base 8 | Base 4 |
|---|---|---|---|
| pixels per line (+0x68) | 2000 | 1500 | 1000 |
| nominal frame length L, lines (+0x6C / +0x94) | 3000 | 2250 | 1500 |
| nominal pitch P, lines (+0x70 / +0x98) | 3206 | 2405 | 1603 |
| framing decimation d (+0x88) | 8 | 6 | 4 |
| framing image height (+0x74 = pixels / d) | 250 | 250 | 250 |
| frame rectangle (+0x9C..+0xA8): line offsets 0..L−1, pixels 0..pixels−1 | 0..2999, 0..1999 | 0..2249, 0..1499 | 0..1499, 0..999 |
| film height covered by the line (+0x60) | 23 700 µm | same | same |

- The **framing image** is one 8-bit RGB triple per d strip lines (`CiBufferStrip+0x6C`, sized max lines / d + 2).
  The routine that fills it was not found in the decompiled C (no direct writer of +0x6C); that it holds the
  per-line mean transmission (not the inverted positive) follows from the polarity rule below [I].
- **Statistic** per framing line (`sub_10006870`): s = (R + G + B) / 3 for positive film (`FILM_COLOR` 2), else
  s = 255 − (R + G + B) / 3. On a negative the film base between frames is the clearest part, so s is low in the
  gaps and high in pictures; on a slide the unexposed gap is black, the same rule with the mean itself.
- **Edge skip**: if the strip is longer than 10 pitches, the statistic is used only from framing line k to
  n − k − 1, k = h × 25 400 / 23 700 (h = the getter at vtable +0x10, read as the framing-image height 250 → k = 267
  framing lines ≈ one inch of film) [C formula, I meaning of the getter]. Cut strips use everything.
- All framing works in framing lines: L/d = 375, P/d = 400 at Base 16; gap G = P/d − L/d = 25.

### 10.2 Threshold and picture runs

1. Histogram of s over the used range. **Peak threshold** (`sub_10005d20`, argument 0): walk the bins up from 0,
   tracking the largest bin; stop once that maximum exceeds (count / 150) and a bin falls below 3/5 of it (the first
   dominant peak from the low end = the film base). From the peak, walk down while bins ≥ max/20 (lo) and up (at
   most 50 bins) while bins ≥ max/10 (hi). If (peak − lo) × 4 < (hi − peak): threshold = first bin above the peak
   below max/2; else threshold = hi + (hi − peak) / 2.
2. Lines with s > threshold are picture lines; **runs** of them are classified against L: nominal if
   0.95 L < length < 1.15 L, too long if ≥ 1.15 L, too short otherwise (`iFramingCreateOnesArray` 10006140).
3. Fewer than two runs: threshold = the bin where the cumulative histogram passes 2 % (argument −1).
4. **Tuning** (`iFramePicturesSub`): from the start threshold, raise it in steps of 2 (below 250) while there are
   too-long runs, keeping the threshold with the most nominal runs and stopping when the count drops; then from the
   start threshold lower it in steps of 2 (while 26..255) until there are no too-short runs and more than one run,
   again keeping the best and stopping when the count drops below the last improvement. The best threshold's runs
   go on. (TLB logs the result to the strip log as "Framing Ones": LoLim, Target, HiLim, Actual, Variance, edges.)

### 10.3 Placing frames (`iFramingFindPictures`)

Frames live in slots of half a pitch (slot = 2 × start / P; 2n/P slots), each start, length, how-found code
(1 picture, 2 between, 3 beginning, 4 end, 9 blind: TLB's log codes).

1. **Nice pictures** (`sub_10006930`, log "LookForNicePictures"): every nominal run gives a frame starting at
   run start + (run length − L) / 3 (a third of any excess before the frame, two thirds after); a run of length
   between 0.95 L + P and 1.15 L + P is two pictures with no visible gap: one at start + (length − P − L) / 3,
   one at start + P. Starts are kept after the used range's first line; the length is L or cut at its end.
   (For APS film each frame must also match the film's frame holes, `sub_10006310` with `CiDxAndApsHole`; skipped
   when the hole object reports none [I: 35 mm].)
2. **Between ends** (`sub_100063d0`, "FramingLookInBetweenEnds"), with two or more nice pictures: for each pair of
   neighbours, centre distance D; k = D / P, minus one if the remainder is below P/4; k > 0 → k frames evenly at
   D / (k + 1) after the first. This is what recovers blank, very thin or very dense frames inside the roll.
3. **Towards the end** (`bFramingLookAtEnd` 10006ae0): from the last frame's end + G/2, while short of the used
   end − L/2: stop if there is no picture run ahead within 20 gaps (`sub_10006630`); otherwise
   `iFramingEstimatePlacement` (100064e0) slides a window of L over G start positions and takes the one covering the
   most picture lines (ties: nearest the middle; none: the middle), places a frame there and continues from its end +
   G/2. When less than G/2 + P remains, a last (possibly short) frame goes at + G if at least P/2 + G/2 remains.
4. **Towards the beginning** (`bFramingLookAtBeginning` 10006ca0): the same backwards from the first frame's start
   − G/2 down to the used range's start; the last frame is placed at − G/2 − L, or from the range start if that is
   before it.
5. Nothing found at all: `bAfterScan` calls `iFramePictures` again in blind mode (`sub_10006720`,
   "FramingBlindlyPlacePictures"): frames every P from (P − L)/2, a last one if more than L/2 remains.

### 10.4 Rectangles

For a roll (`CiBufferStrip+0xC98` = 0; the flag comes from `CiScanner+0x370`, read as the strip mode [I]) every
slot with a non-zero start becomes a picture of **fixed size**: strip lines d × start + 0 .. + L − 1 (clamped to the
strip), pixels 0 .. pixels − 1. So TLB never crops across the film (the 2000-px window is already the image height,
§9) and every frame has the nominal length. In strip mode short frames at the very start are anchored to their end
instead (a frame shorter than L that starts within the first 5 framing lines ends where its run ends),
and frames shorter than 16 × d lines are stretched to that [C, not used by us].

### 10.5 Checked on our scan (`work/captures/scan2`, colour negative, Base 16) [V]

- 128 079 lines; threshold 62; 44 picture runs; **38 frames**: 35 nice, 2 between (frames 17 and 26, whose runs
  were not of nominal length at the chosen threshold), 1 at the beginning (frame 1: the fogged leader, blank).
  Nothing is placed in the fogged tail (no picture runs ahead).
- On this unit the picture runs are 3060-3086 lines long and the pitch is 3224-3232 lines (nominal 3000 / 3206):
  the motor runs about 0.6 % slow against the nominal pitch, and the 3000-line rectangle sits inside the picture
  with ~20 lines cut at the start and ~50 at the end (the (length − L)/3 rule). No frame shows the film base.

### 10.6 Where our `frames.rs` differs [I, our choices]

- The statistic comes from our corrected, *registered* lines (R j, G j + 8, B j + 16), mean over the whole line and
  the d lines, top 8 bits. TLB's framing image may be built before registration; the difference is at most 2 × s
  lines at the run edges.
- After the 2 % fallback threshold TLB keeps the run counts of the peak threshold for the first tuning test; we
  recount. Slot indices outside the array are dropped (TLB does not check).
- Roll mode only; no APS hole test; strip-mode anchoring not implemented.
- Picture formats: TLB/tlx know one 35 mm frame size (tlx `FRAME_SIZES_000` `_35` entries; the `_24`
  entries and `FRAME_TYPE_000` H/P/C print aspect ratios are APS) [C]. Our half-frame and XPan framing,
  the default `auto` choice and the even-light step are ours: docs/design/frame-geometry.md. With
  `--format full` (and on every full-frame roll we have under `auto`) the frames are the ones above.
- If a scan kept no correction tables, `frames` derives per-pixel gains from the strip's own film base (99.5th
  percentile of each pixel, no dark subtraction); the thresholds are histogram-relative, so framing does not depend
  on the absolute scale.

### 10.7 Frame numbers from the DX code

The framing above is the only thing that places and counts frames; on 135 film TLB uses the DX codes only to
**name** the frames it found (nearest half-frame code to each frame centre, labels `17`, `17A`, `0`, `00`, `X`,
`XX`, or `DX_ERROR`). Details, the index list repair and our calibrated position-to-line mapping:
[dx-framing.md](dx-framing.md).

## 11. Scan modes: resolution, film colour, IR (modes task) [C unless tagged]

`ScanPictures` takes iResolution (0 Base 4, 1 Base 8, 2 Base 16), iFilmColor (1 negative, 2 positive, 4 B&W, 8 B&W
C41) and the scan-control flags (8 = Scratch Removal = the IR lane; 0x1000 film drag). The resolution picks a DPI
entry (`CiConfigSave::sub_1000f330`, 35 mm only); the film colour and the IR flag pick one of the entry's six light
configs (`CiConfigDpi::sub_100109f0`). The start-up entry is Base 4 (`bInit3` 1002e910); `bCalibrateBefore` takes the
0x91 word from the scanner's *current* entry, which is why run 4 (a Base-8 Light Correction) sent the Base-4 word
`91 07 01 01` [C+V]. Labels: [V] captured (run 4 = Base 8 corrections, run 5 = Base 16), [E] this unit's EEPROM,
[R] external reference (cross-check only), [I] inferred.

### 11.1 Per resolution (F-135 Plus; `CiConfigScan::sub_10011a60`, `bDrvPutCcdFpgaSettings` 1002c340)

| value | Base 4 | Base 8 | Base 16 | evidence |
|---|---|---|---|---|
| H, CCD window height (+0x64) | 1000 (binned) | 2000 | 2000 | [C] |
| P, pixels per scan line (+0x68) | 1000 | 1500 | 2000 | [C]; B16 [V run 5], B8 cal line [V run 4] |
| binned (FPGA reg 0 value 2) | yes | no | no | [C] |
| four-line mode (PicL 0x89 = 1) | no | yes | no | [C]; B8 [V run 4] |
| integration, visible / IR | 0x753 / 0x4E2 | 0xAFD / 0x850 | 0xFFD / 0x9C2 | [C]; 0xAFD [V run 4], 0xFFD [V] |
| 0x82 period (trunc) / on-time cap | 450 / 448 | 675 / 673 | 982 / 980 | [C]; 675 [V run 4], 982 [V run 5] |
| calibration first pixel = black pixels | 3 | 6 | 6 | [C `bCalibrateLEDs` 10020dc0]; 6 [V] |
| calibration reg 5 = H + O (this unit) | 0x411 | 0x822 | 0x821 | [C+E]; B8, B16 [V] |
| calibration line, pixels | P + (O − 3) = 1038 | P + (O − 6) × 1500/2000 = 1557 | P + (O − 6) = 2075 | [C]; 1557 [V run 4], 2075 [V run 5] |
| scan window reg 4 = O (this unit) | 41 | 82 = 0x52 | 81 = 0x51 | [C+E]; B16 [V]; reg 5 and 0x89 stay from the calibration |
| scan line samples, no IR / IR | 3000 / 4000 | 4500 / 6000 | 6000 / 8000 | [C 10032d90]; B16 [V]; [R] |
| stagger s (G +s, B +2s) | 4 | 6 | 8 | [C]; B16 [V] |
| frame length / pitch (lines) | 1500 / 1603 | 2250 / 2405 | 3000 / 3206 | [C] |
| motor speed (this unit) Speed × Adjust / 1000 | 25207 = 0x6277 | 11203 = 0x2BC3 | 5860 = 0x16E4 | [C 1002e655 + E]; B16 [V] |
| motor speed IR (Speed_Ir × Adjust_Ir) | 0x4B19 | 0x1CED | 0x1283 | [C+E], not captured |
| PicL 0x91 word visible / IR | 0x107 / 0xC5 | 0x75 / 0x4D | 0x3C / 0x31 | [C] §9.4; 0x107 [V run 4], 0x3C [V run 5]; all [R] |

Window writes go through one routine in a fixed order, each only when its value changes: IR mode (reg 0 bit 0x100),
reg 6, the binned bit, reg 4, reg 5, PicL 0x89. Limits: not binned H + O ≤ 0x848, offset ≥ 6, four-line mode needs
(H + O − 6) % 4 = 0; binned H + O ≤ 0x424, offset ≥ 3. Acquire = control shadow | 1: 0x61 (Base 8/16), 0x63 (Base 4),
0x161 / 0x163 with IR. **Rule:** the calibration's first pixel and black-pixel count are 3 when binned, else 6; the
3/4 scaling of the pixels before the scan pixels applies only in four-line mode (Base 8). Section B per resolution:
+0x08 / +0x10 / +0x18 hold `MotorAdjust` first (scanner-control.md §9.2).

### 11.2 Per film colour

`bBeforeScan` maps positive (2) to colour negative (1) before choosing the light config (1002dd5b): positive film is
corrected and detected exactly like colour negative.

| value | negative (1) | positive (2) | B&W (4) | B&W C41 (8) |
|---|---|---|---|---|
| light config | ColNeg | ColNeg | BnW | BnW_C41 |
| D R / G / B (/ IR) (`sub_10020230`) | .144 / .4 / .715 (/ 0) | as negative | 0 / .03 / 0 (/ .08) | .1 / .25 / .25 (/ .08) |
| duty caps 10^−D | .718 / .398 / .193 | as negative | 1 / .933 / 1 | .794 / .562 / .562 |
| scan on-times (first `bDrvLampOn`) | min(ceil(p × min(1, og × 10^D)), trunc(p) − 2) | same | same | same |
| second `bDrvLampOn` at the scan | none | open-gate duties, same currents (1002e40a): one more 0x82 | none | none |
| DetectWhite_G / DetectFilm_G | 61000 / 54000 | 61000 / 54000 | 63500 / 61500 | 61000 / 54000 |
| framing statistic (`sub_10006870`) | 255 − mean | mean | 255 − mean | 255 − mean |
| LUT / 3×10 matrix (jump table 1000dbd8) | +0x40 / NegMatrix | +0x44 (same formula) / PosMatrix (+0xC8) | +0x40 / NegMatrix | +0x40 / NegMatrix |
| after the matrix | Ansel | PakonIma `ColRev` kernel | Ansel / B&W effect | same |

No film colour changes the LEDs used, the line reader or the film start/end rule (only its thresholds); no film colour
adds a packet kind. The PosMatrix (section A +0x9E) is a plain 0.25 diagonal on all five known units (no per-unit
information). The `ColRev` kernel is in a proprietary Kodak DLL and is **not decoded**.

### 11.3 IR (Scratch Removal, flag 8)

Selects the *Ir light config of the film (own integration, currents, duties, thresholds = the visible twin's), the
IR fields of the DPI entry (Speed_Ir, Adjust_Ir, 0x91 IR word) and FPGA reg 0 bit 0x100. LEDs: 0x80 = 3, IR in the
second field of 0x81 / 0x82; IR-mode current ceilings R 8, G 24, B 24, IR 8. Corrections: dark-offset search with IR
mode off, then IR on; LED search includes IR (target 39 968); then an IR-lag pass with 0x80 = 2 (visible off, IR on,
128 lines) giving per-pixel IR-to-visible crosstalk tables. Line: P × 4 samples, RGB interleaved then a planar IR
block [C, R]. Line period = 2 × the IR integration [I, strong]: the IR/visible motor-speed ratios 0.820 / 0.661 /
0.749 equal the line-period ratios integ / (2 × integ_IR), and the IR 0x91 words follow from 118.5 = 237 / 2.

### 11.4 Capture status and what our driver does

Captured values: FPGA reg 6 0xFFD / 0xAFD; reg 0 0x60 / 0x61; reg 4 6 / 0x3E / 0x51; reg 5 0x80E / 0x821 / 0x822;
PicL 89 00 / 89 01; 80 00 / 80 01; 91 {0x3C, 1} / {0x107, 1}; A5 0x16E4 and track-test values; 81 / 82 with IR
fields 0. **Never captured:** the binned bit (reg 0 0x62 / 0x63), reg 6 0x753, the Base-4 window (3 / 0x411), period
450, A5 0x6277 (above any captured speed), anything of the IR lane (reg 0 0x100, 0x80 = 2 / 3, IR currents, reg 6
0x9C2 / 0x850 / 0x4E2, IR speeds). Not captured but made only of captured packet kinds: Base 8's scan window reg 4 =
0x52 and A5 0x2BC3; the B&W / B&W C41 on-times; positive film's second 0x82.

XP captures wanted (TLXClientDemo, fresh start so the corrections run, EP6 captured): (1) Base 4 colour negative,
**required** before the driver sends the binned bit; (2) Base 8 colour negative, recommended (values 0x52, 0x2BC3,
4500-sample lines); (3) Base 16 with Scratch Removal (needs DMLDICELib), **required** before any IR packet; (4)
Base 16 positive (the second 0x82); (5) Base 16 B&W and B&W C41. Do not tick "Reset Motor Speed Adjust" (EEPROM
write), "Set Film Track", the focus options or "Pre-Scan" in those runs.

Our `scan` (phase A, docs/design/session.md §11.9): `--res 16|8`, `--film neg|pos|bw|bw-c41`; Base 4 and `--ir` are
refused with the capture they need.

