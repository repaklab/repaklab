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

1. Where TLB registers the channels (the ≈ 8 / 16-line offset) and whether the offset depends on the motor speed or
   resolution.
2. How TLB derives the scan on-times (859/971/953) from the calibration (film type / "Base" mask multipliers).
3. How a normal scan ends: no scan here ended normally; the guide sensors never reported film exit (`90` stayed
   `01 30`, capture-xp.md §4), so end-of-film detection (image-based, NoFilmTimeOut, or frame count) was not seen.
4. Why the sync loss repeats for the rest of a scan once it starts (§5.3).
5. What PicL 0x91's word 0x003C and mode 1 mean.
