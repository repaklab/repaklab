# USB captures of the original software (XP VM, TLXClientDemo, TLB.dll)

First captures of Kodak's own stack driving our F-135 Plus: Windows XP in VirtualBox, `F235Ldr` loading the FX2
firmware, then `TLXClientDemo` (TLA/TLB) initialising the scanner. Captured with `VBoxManage usbattach
--capturefile` (pcapng, link type 220 = usbmon mmapped). Decoded with `work/captures/tools/usbmon.py`
(`python -I usbmon.py <pcap> [--all] [--abs]`); the pairing/compression used for the tables below is
`work/agent_xp-capture/pairs.py`. The captures themselves stay in `work/captures/` (gitignored).

| Run | Files | What the user did |
|---|---|---|
| 1 | `xp_f235.pcap`, `xp_f135.pcap` | power on, firmware load, TLXClientDemo start (auto-init, t = 92 s), Scan Settings → Light Correction (t = 534.7 s): "WTO_HardwareError: Film in Guide Error (0x2000000); CN_Global FN_uiDriverPollPPB EC_HardwareFault (135) 0xC0000100"; OK and retry (t = 600.7 s): "FN_bDrvGetHardwareStatusDx EC_FilmInGuides (129) / FN_ForceCorrections EC_FilmInGuides (129)"; two more process starts (t = 613 s, 654 s) with film-advance tests |
| 2 | `run2/xp_f235.pcap`, `run2/xp_f135.pcap` | power cycle, firmware load, TLXClientDemo start (22:42:35), Light Correction (22:42:39.3), same EC_FilmInGuides, quit (22:43:54) |
| 3 | `run3/xp_f235.pcap`, `run3/xp_f135.pcap` | as run 2, plus a full reel fed through with Advance Film; path then empty; Light Correction still reports film in guides (22:49:19.5 and 22:50:36.2) |

Tags: **[V]** seen in the capture, **[C]** read from code (TLB decompilation, PicL NL050A / PicM NM0506
disassembly, addresses given), **[I]** inferred.

---

## 1. Capture format notes (for the decoder)

- VirtualBox records a control transfer as up to three stages, each an S/C pair on EP 0x00 or 0x80: SETUP (S,
  length 8, setup bytes at header offset 40), DATA (S with length = wLength; IN data in the C record) and STATUS
  (length 0). URB ids are reused across stages, and there are extra `dev=0` completion records duplicating
  setup+data. The old decoder printed each stage as its own "CTRL S" line; `usbmon.py` now runs one state machine
  over EP0 and prints one line per transfer [V].
- **OUT data of control transfers is not captured** (captured length 0). Only the first `min(8, wLength)` bytes
  are visible, overlaid on the setup copy of the DATA-stage S record; printed as `out~`. A firmware load can
  therefore only be compared on those bytes [V].
- EP1 bulk OUT/IN payloads are complete. EP6 (image data) was never used in these runs.
- The usbmon `sec/usec` fields are host wall-clock time (`--abs` prints it).

---

## 2. The original's init sequence (run 2, after a fresh power cycle; runs 1 and 3 send the same packets)

Times are seconds from the first packet of the F135 capture (enumeration at 0.000-0.331 s: descriptors, SET_ADDRESS,
SET_CONFIGURATION 1). The poll thread starts during `bInit3`, so its FX2 STATUS reads interleave with the init writes
at slightly different places in each run [V]. Every write was answered `07 02 addr 00`; every STATUS poll after a
write was clear on the first read (PicL answers `03 02 40 80` = interrupt pending, not busy).

| t (s) | Packet → reply | TLB function |
|---|---|---|
| 1.982 | `04 03 10 00 85` → `07 02 10 00` | `CiCmdComm::bInit2` 1000b100: FX2 clear STATUS |
| 1.990 | `02 04 10 01 8F 00` → `07 02 10 00` | same: FX2 0x8F = 0 (PA2) |
| 1.998 | `04 03 44 00 00` → `07 02 44 00` | `bDrvFindPicControllers` 1000afd0: PicM ping (found, so no 0x24/0x46/0x26 pings) |
| 2.007-2.188 | vendor `A4` (wValue 0x00A5, wIndex 0x1234) + `A9` IN, 8 bytes at 0x0000, then 32-byte reads at 0x0008…0x0188 (last 6 bytes), then 0x0800 (8) and 0x0808 (28) | `bReadEEPromToRegistry` 10016a90: calibration EEPROM, the same reads as our `eeprom-backup` |
| 2.197 | `01 03 10 02 03` → `01 04 10 88 0F 03` | `bDrvGetRegisterWord(0x10, 3)`: FX2 version 0x030F |
| 2.203 | `04 03 44 00 00` → `07 02 44 00` | `CiFirmware::bUpdate` 1001c3e0: `bDrvFindPicController(PicM)` |
| 2.209 | `02 04 44 01 97 01` → `07 02 44 00`, STATUS `03 02 44 00` | `bUpdate` 1001c49b: **PicM 0x97 = 1, once per process** (sets `CiCmdComm+0xC0`, which gates `bDrvSetLed`) |
| 2.226-2.238 | `02 04 40 01 03 01`, STATUS, `01 03 40 0C 07` → `01 0E 40 88 0F 0A 05 00 00 "12345" 00 00` | `bDrvGetDevInfo` 1000a370 (PicL fw 0x0A, hw 0x05) |
| 2.246-2.258 | same for 0x44 → `… 10 06 05 00 00 "12345" …` | PicM fw 0x06, hw 0x05 |
| 2.591 | `02 04 10 01 84 02` | `CiScanner::bInit2` 10028d30 → `bDrvResetFifos` 1000a730 |
| 2.616 | `04 03 40 00 8A` + STATUS | same |
| 2.629-2.669 | `8F E8 FF 18 00`, `8C E0 FF 20 00`, `8B F0 00 20 03`, `8D A0 00 70 03` (each `02 07 40 04 …` + STATUS) | `bDrvInitLampTemperatures` 1002d190 (defaults, as session.md §6.2) |
| 2.682 | `02 04 40 01 D0 00` + STATUS | same: **PicL 0xD0 = 0** |
| 2.696 | `02 04 40 01 D1 01` + STATUS | same: **PicL 0xD1 = 1** |
| 2.712 | `02 05 40 02 87 00 00` + STATUS | `bInit3` 1002e910 → `bDrvInitCcd` 1002d5c0 |
| 2.726 | `02 04 40 01 80 01` + STATUS | `bDrvLampOn` (enable) |
| 2.738 | `02 0F 40 0C 82 00 00 00 00 00 00 00 00 00 00 D6 03` + STATUS | `bDrvLampOn`: on-times 0, **period 0x03D6 = 982** |
| 2.750 | `02 04 40 01 80 00` + STATUS | `bDrvLampOff` |
| 2.764 | `02 04 40 01 89 00` + STATUS | `bDrvInitCcd` |
| 2.778-2.895 | PicM `82` FPGA: reg 6 = 0x0FFD, reg 0 = 0x0060, reg 0xB = 0, reg 4 = 0x3E, reg 5 = 0x080E, regs 1/2/3 = 0, reg 0xA = 0x400 (each + STATUS) | `bDrvPutCcdFpgaSettings` / `bDrvInitCcd` |
| 2.902, 2.924 | PicM `84` AFE reg 0 = 0x78, reg 1 = 0x80 | `bDrvInitCcd` |
| 2.917 | `03 01 10` → `03 03 10 80 AA` | poll thread, first pass (PicL line low) |
| 2.940 | `01 03 40 01 02` → `01 03 40 88 20` | poll: PicL flags 0x20 (DX queue) |
| 2.945 | `04 03 44 00 A2` + STATUS | `bInit3`: motor stop |
| 2.957 | `02 05 40 02 06 00 20` + STATUS → `03 02 40 00` | poll: acknowledge 0x20 |
| 2.971 | `01 03 40 1E 90` → `01 20 40 08 5C D1 02 37 01 00 06 CC 07 02 00 06 CC 00…` | poll: `bDrvGetHardwareStatusDx` 10009790 (§4) |
| 2.980-2.992 | FX2 STATUS; `02 06 44 03 82 09 1C 00` | `bDrvSetLed` 1000c1f0 / `bStateMachineLedFilm` 1000c420: FPGA reg 9 (front-panel LEDs) |
| 2.998-3.069 | FX2 STATUS; PicL reg 2 → `08 00`; `01 03 40 1E 90` → `… 5C E6 01 30 00…`; `83` → `10`; `84` → `80 02`; `88` → `75 02 0B 02`; FX2 STATUS; PicM reg 2 → `08 00`; reg 9 = 0x0014 | `bResetAllPicErrors` 1002a690 (end of `bInit3`): one **forced** poll pass |
| 3.269-6.233 | `03 01 10` → `03 03 10 00 AA` ×16, every 200 ms | poll thread idle ticks |
| 6.238-6.292 | forced pass: reg 2, `90` → `… 63 4F 01 30 …`, `83`, `84`, `88`, PicM reg 2, **reg 9 = 0x0118** | Light Correction: `CiTLAMain::ForceCorrections` 10040670 → `bResetAllPicErrors` (§4.3) |
| 6.490-38.427 | idle ticks ×160 | |
| 38.628 | FX2 `80`; PicL reg 2 → `88 02`; ack `06 00 02`; `90` → `… A3 9C 01 30 …`; `84`; `88` | poll: PicL flag 0x02 (temperature stable) → lamp read without 0x83 (flags & 0x18 = 0) |
| 38.677-81.707 | idle ticks ×215 | |
| 81.838, 81.850 | reg 9 = 0x001C, 0x001F | `CiScanner` destructor 100294f0: `bDrvSetLed(0)`, `bDrvSetLed(0x40)` |

No `bDrvLampOff` at exit (the enable cache was 0), no motor command at exit [V].

The idle poll tick is exactly one FX2 STATUS read every ~200 ms; the reg 2 / 0x90 / lamp reads appear only when the
FX2 STATUS has bit 7 or on a forced pass, as session.md §7.3 describes [V].

### 2.1 FPGA reg 9 (front panel) values seen [V; decode C from `bDrvSetLed` 1000c1f0]

`bDrvSetLed(v)` changes a 16-bit shadow (`CiCmdComm+0x68`, starts 0x001F) and writes it to PicM FPGA reg 9 only when
it changes; it does nothing unless PicM 0x97 was sent in this process (`+0xC0`) and the LED option (`g_pConfig+0x15D8`)
is on. Group 0x00 (status LED): state 0 `|0x0C`, 2 `&0xFCF7|0x04` (ready), 4 `&0xFDFB|0x108` (error). Group 0x40 (film
LED, `bStateMachineLedFilm`): states 0-3 select bits 0-1 / 6-7. Run 2: 0x1C (film LED state 3) → 0x14 (status ready) →
0x118 (status error, after Light Correction) → 0x1C / 0x1F at exit.

---

## 3. Our sequences against the original's

| Item | Original (captured) | Ours (session.md) | Verdict |
|---|---|---|---|
| FX2 `0x8F = 0` | sent 2nd, every process start | left out (§2.1, §6.4) | Now observed; may be added (FX2 RAM/pin PA2 only) |
| PicM `0x97 = 1` | sent once per process after the PicM ping in `bUpdate` | on our "never" list as "written only after a PIC flash" | **Correction**: TLB sends it on every start [C 1001c49b, V]. PicM NM0506 0x97 (handler 0x200E) only sets/clears RAM flag 0x2B.3, which enables PicM 0x98 (front-panel LED bit groups) [C]. Not the PicL 0x97 EEPROM write. Safe; only needed for the LEDs |
| DevInfo PicL, PicM | as ours | §6.1 3-4 | same |
| ResetFifos (FX2 0x84, PicL 0x8A) | before the thermal limits | after stage 2 (§7.5) | order differs; harmless as documented |
| Thermal limits | same four packets, same values | §6.1 5-8 | identical bytes |
| PicL `0xD0 = 0`, `0xD1 = 1` | always, after the limits | left out ("unknown") | Now observed. NL050A: 0xD0 clears/sets RAM 0x0B3.0, 0xD1 RAM 0x0B3.1 (handlers 0x4262 / 0x426E) [C]; RAM only |
| `0x87 = 0` | yes | yes | same |
| LampOn/LampOff in `bDrvInitCcd` | `80 01`; `82` with **period 982 (0x03D6)**; `80 00` | period **2455 (0x0997)** | **Discrepancy**: session.md §7.2 derived 2455 from `integration × 1e6 / (2 × 833333.3)` (CiScanner 6315). The original sends 982 = 2455 / 2.5 while FPGA reg 6 is still 0x0FFD, so at run time `g_pConfig+0x450` is ≈ 2 083 333 (or the integration argument differs) [I]. Follow-up below. No `0x81` at init (current cache 0) [V] |
| `0x89 = 0`, FPGA 0x82 ×9, AFE 0x84 ×2 | identical bytes | §7.1 6-17 | same |
| Motor stop `0xA2` | after AFE | yes | same |
| Interrupt acknowledge | `06 00 20` (flags read 0x20) | §6.1 11 | same mechanism |
| PicL `0x90` | read on every PicL interrupt and every forced pass | read when a DX flag is set (§7.3) | Original reads it on forced passes too; it is how TLB learns the film-in-guide state (§4) |
| FPGA reg 9 (LEDs) | written by the poll thread after every forced pass and at exit | left out | Optional; needs PicM 0x97 first |
| FX2 version | read once | probe | same |

Our `init` (§6) writes are a subset of the original's, byte for byte, apart from the period word of `0x82`.

---

## 4. Why "film in guides" with an empty path

### 4.1 The 0x90 reply, field by field [C NL050A 0x3A80-0x3B56, function_041 0x4734; V]

Reply `01 20 40 H d[0..29]` (30 data bytes):

| Bytes | Meaning | Source |
|---|---|---|
| d[0], d[1] | TMR1 high, low at the time of the read (free-running, ≈ 508 counts/s measured from the captures) | 0x3A80/0x3A84 |
| d[2] | number of 5-byte records that follow; **1 when the queue is empty** | 0x3B48 |
| d[3 + 5k …] | queued records `[type, channel mask, TMR1 hi, TMR1 lo, 0xCC]`, oldest first | function_041 0x477C-0x47E6 |
| d[3] (first record's type byte) | **ORed with RAM 0x1B3** (guide-sensor state, below); when the queue is empty d[3] = RAM 0x1B3 and d[4..7] = 0 | 0x3AFC-0x3B00, 0x3B4E |

Run 2 power-up reply: `5C D1 | 02 | 37 01 00 06 CC | 07 02 00 06 CC` = two records, both **type 7**, channel masks 0x01
and 0x02, both stamped TMR1 = 0x0006 (right after the PIC's start), and the first type byte ORed with 0x30. Every
later reply in all three runs: `tt tt | 01 | 30 00 00 00 00` = empty queue, RAM 0x1B3 = **0x30** [V]. Run 1 and run 3
power-up replies are the same with TMR1 = 0x0007.

### 4.2 What sets RAM 0x1B3 [C NL050A]

The main loop samples ADC channels 0-7 round-robin into RAM 0x1B7-0x1BE (0x4558-0x45C2, index 0x1B6) and, after
each round of at least four samples, sets flag 0x10D.7 (0x4606). The guide check (0x4F86-0x5078) then compares:

| Sensor | Reading | Threshold | "Covered" when | Sets / clears | Event |
|---|---|---|---|---|---|
| channel 0 | RAM 0x1B7 | RAM 0x16A = data EEPROM[6] | reading ≤ threshold | 0x1B3.5 set, hysteresis bit 0x10D.3 cleared | type 7, mask 0x01 |
| channel 0 | | | reading > threshold | 0x1B3.5 clear, 0x10D.3 set | type 8, mask 0x01 |
| channel 2 | RAM 0x1B9 | RAM 0x16C = data EEPROM[8] | reading ≤ threshold | 0x1B3.4 set, 0x10D.4 cleared | type 7, mask 0x02 |
| channel 2 | | | reading > threshold | 0x1B3.4 clear, 0x10D.4 set | type 8, mask 0x02 |

At start-up (0x2826) the firmware clears 0x1B3 and sets 0x10D.3/0x10D.4 ("uncovered"), so a sensor that is covered at
power-up produces a type-7 event at once: this is NL 0x0A's "Initialize state machine to report film in scanner at
powerup" (`ReadmeF135.txt`). Event types 7/8 raise PicL interrupt flag 0x20 (0x47F2-0x47FE), which is the 0x20 seen at
power-up in every run, ours included (session.md §5: reg 2 = 0x22).

Thresholds: at start-up EEPROM[2] is read into 0x166; if it is 0x00 or 0xFF the firmware writes defaults to the
data EEPROM (EEPROM[2..5] = 0x50 DX levels, EEPROM[6..9] = 0xD2 guide thresholds, 0x0A-0x0D = 0x03 DX pot values) and
uses them (0x2540-0x2634); otherwise it loads EEPROM[3..9] into 0x167-0x16D and EEPROM[0x0A..0x0D] **without any
check** (0x2638-0x26E4). The thresholds are later changed only by PicL 0x92 (DX calibration, writes EEPROM; sets
0x16A/0x16C at 0x3CAE/0x3BD0), 0x94 (EEPROM 2-9) and 0x95 (RAM 0x166-0x16D only) [C]; none of these was sent by us or
by the original in these captures [V].

### 4.3 How TLB turns it into EC_FilmInGuides [C TLB]

- `bDrvGetHardwareStatusDx` 10009790 reads 0x90 and takes `d[3]` of the first record: bit 0x20 → status word bit
  0x40000000, bit 0x10 → 0x80000000 (both kept across forced passes: mask 0xC40548C0). The low nibble is the event type
  passed on to `CiDxAndApsHole` (DX decoding) only in DX scan mode.
- If the scanner state (`CiCmdComm+0x3C`) is 3 or 4, the film-in-guide check is enabled (`g_pConfig+0x1614`) and
  `d[3] & 0x30` ≠ 0: state := 2, status |= 0x100, `EC_FilmInGuides` from `FN_bDrvGetHardwareStatusDx`, film-LED state 3.
- `CiTLAMain::ForceCorrections` 10040670 (Light Correction) sets state 4, calls `bResetAllPicErrors` (one forced poll
  pass, waits ≤ 2 s), and if the state is no longer 4 reports `EC_FilmInGuides` from `FN_ForceCorrections`
  (`bBeforeScan` does the same with state 3). The poll thread meanwhile logs `EC_HardwareFault` with the new status
  word 0xC0000100 (0x100 is in the fault mask 0x05F5FBFF → status LED "error", reg 9 = 0x118).

Captured [V]: the forced passes at run 1 534.70 s and 600.75 s, run 2 6.24 s, run 3 113.15 s and 189.84 s are the
Light Correction clicks; each 0x90 reply carries `01 30`, and the error LED write (0x0118) follows the first one. (The
earlier impression that run 2 had no traffic around the click came from the old decoder; the forced pass at
22:42:39.3 is it.)

### 4.4 Diagnosis

**The PicL itself reports both guide sensors covered, continuously, from power-up on.** TLB only relays it.

- It is not state left over from our sessions: PIC RAM is reset by the power cycle, the condition is reported at TMR1 =
  6-7 counts after the PIC starts (before any host traffic) in runs 1-3, and our very first probe of this unit already
  saw flag 0x20 at power-up. The only persistent state involved is the PIC data EEPROM (thresholds, DX pots), which
  neither we nor the original wrote [V for the captures, C for our allow-lists].
- Run 3 (the with-film / without-film comparison): while a whole reel went through, the record stayed `01 30` and
  **no type-7/8 event was ever queued** [V]. A working sensor would produce a type-8 event the first time its reading
  rose above the threshold (empty gate between frames, or after the film left). So channel 0's reading never rose
  above EEPROM[6], and channel 2's never above EEPROM[8], with or without film.
- Both channels are stuck the same way, so a common cause is more likely than two independent faults [I]:
  1. **Thresholds too high** for this unit's sensors: EEPROM[6]/[8] are loaded unchecked; a value of 0xFF makes
     "reading ≤ threshold" true for every 8-bit reading, i.e. permanent "film". Only EEPROM[2] is validated.
  2. **No light at the receivers / no signal**: guide emitter off or dead, receiver or cable to the sensor board
     unplugged, both giving readings near 0.
  3. Debris or a film chip covering both sensors (less likely: a reel went through and nothing changed).
- The PicL power-up self-test (function_024 at 0x16C4, called at 0x2908) sweeps the four DX pots and checks that ADC
  channels 0-3 move by more than 0x3F; a failure sets error bits 0x108.5/0x108.6 and interrupt flag 0x80. No 0x80 was
  ever seen at power-up (reg 2 = 0x20/0x22) [V], which suggests the ADC chain and pots respond [I: whether the pots
  drive the emitters or the receiver gain is not established], and points towards cause 1 over cause 2.

**Outcome (later, work/reports/dx-threshold-cal.txt; known hardware fault of this unit).** Cause 1 in effect, from
dimmed guide light: the sensors work and respond to film, but the empty-gate clock-channel readings are only about
163-174 (ch0 163-164, ch2 172-174; run 5 and our `dx-diag`) [V], far below the EEPROM guide thresholds 230 (ch0) /
211 (ch2) that the PicL compares against [V]. Those thresholds fit Kodak's own rule (threshold = empty maximum − 1/16)
for empty levels of about 245/225, i.e. the emitter/receiver light has dropped since they were set [I]. The bottom
reader never crosses its threshold, so the original's "film in guides" with an empty path is this fault, not a host
problem. Our driver does not write the PicL EEPROM to hide it: `led-cal` and `scan` lower the thresholds in PicL RAM
only (0x95, until power-off), and only when the empty gate reads clearly above the new value (docs/design/session.md
§10.11). The same symptom (no bottom-guide event ever) is reported for an external reference unit [I].

### 4.5 Next diagnostic steps

Read-only first (each is a pure RAM/EEPROM read in NL050A; none is in host-stack §7; the main session decides,
since only 0x93 occurs in TLB and none of them in these captures):

1. **PicL 0x93** `01 03 40 04 93` (TLB's track-test read): returns RAM 0x1B7-0x1BA = the live readings of ADC
   channels 0-3 (only when the sample index 0x1B6 > 3, otherwise an error reply; handler 0x3D6C) [C]. Read it with the
   gate empty, then with a strip of film (or a card) pushed into the guides. Readings near 0 that do not change →
   emitter/receiver/cable; readings that change with film but stay at or below the thresholds → thresholds.
2. **PicL 0x0E** `01 03 40 01 0E`: returns RAM 0x108, the self-test/error byte (bits 5/6 = DX channel pairs failed the
   pot sweep) [C 0x38A6].
3. **PicL 0x0B** (data EEPROM byte read, handler 0x39AA): `02 04 40 01 0B 06`, STATUS polls, `01 03 40 01 07`; then the
   same with 08 (and 02-0D for the whole DX table). A write-then-fetch like DevInfo; reads EEPROM only [C]. Gives the
   thresholds the comparison uses.

Physical checks for the user (no software): look into the film entrance with a torch for a chip of film, tape or dust
over the sensors in the film guides; view the entrance with a phone's front camera (usually no IR filter) with the
scanner on, to see whether the guide/DX emitters glow; if the case is opened, check the cable between the film-guide
sensor board and the main board. Which physical sensor is "channel 0" and "channel 2" is not known from code [I: two of
the four DX sensors at the film entry, one per film edge].

Not recommended without a separate decision: rewriting the thresholds (0x95 RAM-only would be the least invasive; 0x92
/ 0x94 write EEPROM and are forbidden, host-stack §7).

---

## 5. Film advance (run 3; first captured film-transport sequence)

TLXClientDemo "Advance Film", twelve times (run 3 at 41.1, 49.9, 63.1, 69.3, 78.5, 105.0, 120.8, 157.4, 162.2, 167.2,
173.0, 177.9 s) [V]:

| Step | Packet | Meaning |
|---|---|---|
| 1 | forced poll pass: FX2 STATUS, PicL reg 2, `90`, `83`, `84`, `88`, FX2 STATUS, PicM reg 2 (`bResetAllPicErrors`) | status check before motion; the 0x90 reply still `01 30` |
| 2 | `02 05 44 02 A5 FE 7F` + STATUS | PicM 0xA5: step-timer rate word 0x7FFE (pic-firmware.md: T3/CCP2 set-up) |
| 3 | `04 03 44 00 A0` + STATUS | PicM 0xA0: run (motor flags) |
| 4 | idle poll ticks for ≈ 3.0 s (one run: 30.0 s, 120.8 → 150.9) | film moving |
| 5 | `04 03 44 00 A2` + STATUS | motor stop |

No PicL or DX traffic during the motion, no image data. Run 1 contains the same pattern at 634.2-637.2 s.

---

## 6. Firmware load by F235Ldr (`xp_f235.pcap`, both runs identical in order)

| t (s) | Transfers | Meaning |
|---|---|---|
| 0.000-0.290 | GET_DESCRIPTOR device (bcdDevice 0xAA07, PID F235), SET_ADDRESS, config (171 bytes) | enumeration |
| 0.295-0.305 | `A0` 0x7F92 = 01, 0xE600 = 01, twice | CPUCS hold (FX and FX2 addresses) |
| 0.308-1.538 | `A0` writes 0x0080-0x11EF (+ vector patches at 0x0033, 0x0043, 0x0053, 0x004B, 0x0000) | **F235Ldr's own stage-1 loader (≈ 4.4 KB)**, not a small stub |
| 1.541-1.544 | `A0` 0x7F92 = 00, 0xE600 = 00 | run stage 1 |
| 1.548-1.551 | `A4` wValue 0x00A1, then `A9` IN 8 bytes at 0 → `C0 05 0F 35 F2 07 AA 04` | **reads the FX2 boot EEPROM header** (C0 format: VID 0F05, PID F235, DID AA07, config 04): F235Ldr's board check |
| 1.560-≈4.2 | 711 `A3` writes, 16 bytes each, external RAM 0x29A7-0x47AC in the file's record order | Pakon7 external part |
| 4.229-4.233 | `A0` 0x7F92 = 01, 0xE600 = 01 | hold |
| … -4.303 | `A0` writes of the internal part, then 0x004B, 0x0043, 0x0053, 0x0000 (`02 34 27`, `02 3A 00`, `02 3A 00`, `02 3D E3`) | Pakon7 internal part, reset vector last |
| 4.307-4.317 | hold, hold, then 0x7F92 = 00, 0xE600 = 00 | start Pakon7 |

**Which file**: comparing the visible bytes, the loaded image is the `fx35install\Pakon7.hex` /
`program files\Pakon\FX35Driver\Pakon7.hex` build (MD5 bfdd3942…), 5427 bytes matching, 108 differing (inside the
stage-1 and vector writes, [I]); not the `F-135\F135Driver\Pakon7.hex` copy (MD5 07f5001a…) that our dry run
(`work/agent_loader-design/dryrun_pakon7.txt`) uses: there the reset vector is `02 3D CE` and the external part
starts at 0x4639 instead of 0x464E. Both builds answer version 0x030F [V].

Against our loader plan: same hold/run CPUCS pattern and the same external-then-internal order; differences are
(1) our own small stage-1 instead of F235Ldr's (by design), (2) F235Ldr reads the boot EEPROM header with `A4`/`A9`
after starting stage 1, which our plan does not (our board check uses bcdDevice), (3) the firmware file chosen by the
XP install is the FX35Driver build. Script: `work/agent_xp-capture/loadcmp.py`.

---

## 7. Open questions

1. ~~The `0x82` period: 982 captured vs 2455 derived.~~ Answered by run 4, below.
2. What drives the guide/DX emitters, and what the four DX pots (EEPROM 0x0A-0x0D → 0x271-0x274) control. Open; we never
   change the pots, and set the thresholds in RAM instead (session.md §10.11).
3. ~~The physical position of ADC channels 0 and 2.~~ Answered as far as we need: channel 0 is the clock sensor of the
   top pair, channel 2 of the bottom pair (pic-firmware.md §10).
4. ~~PicL 0xD1 = 1: what the flag gates.~~ Answered: the PIC switches the lamp off itself on a thermal fault
   (pic-firmware.md §9).

**Answered by run 4 (§8)**: question 1 — the clock is 2083333.3 on the F-135 Plus (`CiConfigMain` constructor
10012390, double 0x413FCA054CCCCCCD); `bSetF135` 10011510 replaces it with 833333.3 only for the F-135 (PicM at
0x24). Our 2455 was the F-135 value; our stage-6 LED calibration did use the wrong period [V capture, C TLB].

---

## 8. Run 4: a complete Light Correction (calibration) with EP6 data

Run 4 (`run4/xp_f135.pcap`, 146 MB with EP6): power cycle, firmware load, TLXClientDemo start (auto-init), Scan
Settings → Light Correction with registry `RequireDxSensorsDuringLightCalibration = 0`; it completed. Decoders:
`work/captures/tools/calpass.py` (command stream, compressed, one line per EP6 read) and `calcheck.py` (what TLB
measured in every read). Times below are seconds from the first EP1 packet (the `.txt` decode counts from
enumeration: add 3.94 s). Outputs: `work/agent_cal-from-capture/run4_seq.txt`, `run4_check.txt`.

### 8.1 Init (0.000-1.10 s) [V]

Identical to run 2 (§2), in this order: FX2 `85`; FX2 `8F = 0`; PicM ping; EEPROM `A4`/`A9` reads; FX2 version;
PicM ping; PicM `97 = 1`; DevInfo PicL, PicM; ResetFifos (`84 02`, PicL `8A`); limits `8F 8C 8B 8D`; `D0 = 0`;
`D1 = 1`; `87 = 0`; `80 01`; `82` zeros period **0x03D6**; `80 00`; `89 00`; FPGA regs 6 (0xFFD), 0 (0x60), B, 4
(0x3E), 5 (0x80E), 1, 2, 3, A (0x400); AFE 0 = 0x78, 1 = 0x80; motor stop `A2`. Poll-thread reads/acks
interleave. Forced pass at 1.04 s, LED reg 9 = 0x1C / 0x14.

### 8.2 Calibration command sequence [V]

| t (s) | Packets | TLB |
|---|---|---|
| 3.597 | forced pass (reg 2, `90`, `83`, `84`, `88`, PicM reg 2) | `ForceCorrections` → `bResetAllPicErrors` |
| 3.672 | PicL `02 06 40 03 91 07 01 01` | DX start (timing 0x0107, mode 1). **[Added, modes task]** 0x107 is the Base-4 visible word: `bCalibrateBefore` takes the word from the scanner's current entry (Base 4 after `bInit3`), not from the Base-8 entry being calibrated [C]; capture-scan.md §11 |
| 3.849 | FPGA reg 9 = 0x0310 | front-panel LED |
| 4.06-8.30 | idle ticks ×21, then PicL flag `0x02` (reg 2 = `88 02`), ack `06 00 02`, `90`, `84`, `88` | `bLampTemperatureStable` |
| 8.377-8.420 | FPGA reg 6 = **0x0AFD**, reg 4 = **6**, reg 5 = **0x0822**, PicL **`89 01`** | `bCalibrateLEDs` → `bDrvPutCcdFpgaSettings` |
| 8.435-8.479 | ResetFifos, FPGA reg 0 = 0x61 (acquire) | `bCalibrateStartDataFlow` |
| 8.492-8.565 | AFE gains 2/3/4 = 0x0D; offsets 5/6/7 = 0x0A | `bCalibrateFindDarkOffset` |
| 8.58-9.95 | 8 offset passes (ResetFifos + read), offset writes after passes 1-5 only | §8.4 |
| 9.95, 10.27 | ResetFifos + 128-line reads ×2 | `bCalibrateFixedPatternDark` |
| 10.580-10.613 | `80 01`; `81 01 00 01 00 01`; `82 83 00 00 00 E5 01 00 00 0D 01 A3 02` | first `bDrvLampOn` |
| 11.54-19.91 | 13 current passes (§8.5) | `bCalibrateFindLedCurrent` |
| 19.91-37.01 | duty rounds: 92 passes, `82` writes, 31 gain writes (`84 02 0E…2B`), one `81` (G 13 → 14) | `bCalibrateFindLedDutyCycle` + bumps |
| 37.03, 37.18 | ResetFifos + 32-line read; ResetFifos + 128-line read | (last duty confirm), `bCalibrateFixedPatternBright` |
| 37.499 | FPGA reg 0 = 0x60 (acquire off) | `bCalibrateEndDataFlow` |
| 37.512 | PicL COMMAND **`92`** | "DX stop" (an EEPROM-writing step, host-stack §7 F9: **never sent by us**) |
| 37.549 | PicL `80 00` | `bDrvLampOff` (no `81`/`82` zeros) |
| 37.617, 47.3 | FPGA reg 9 = 0x14; 0x1C, 0x1F at exit | LEDs |

The window is **not** restored. Every write was followed by a clean STATUS poll.

### 8.3 EP6 read pattern [V]

- Transfers of **0x5000** bytes only (7039 completions, 144 158 720 bytes), one submission per completion
  (`DriverSimultaneousPackets` 1). Each read starts with ResetFifos (`84 02`, `8A`) and data streams continuously.
- Line markers (bit 0) every **4671 samples = 1557 px × 3**; no other set LSBs in dark reads.
- Lines per read: offset/duty passes 55-94 complete lines (TLB uses 32 after its flush), 128-line reads 165-185,
  current passes 229-828 (they include the `bDrvLampOn` settle wait, §8.5).
- **Line rate** ≈ 586 lines/s = integration 0xAFD / (2 × 833333.3) s: the FPGA counts integration at 1.667 MHz,
  whatever the lamp clock.

### 8.4 Dark-offset search (gains 13) [V]

Means of line pixels 0-5 over the 32 lines TLB used:

| Pass | Offsets R/G/B | Means R/G/B | Written next |
|---|---|---|---|
| 1-4 | +10 / +18 / +26 / +34 | 0 / 0 / 0 | +8 each |
| 5 | +42 | 49 / 182 / 99 | R +6, G +3, B +5 → 0x30 / 0x2D / 0x2F |
| 6 | 48 / 45 / 47 | 333 / 315 / 316 | none: R 333 > 332 but step trunc(−33 × 3/112) = 0; G, B accepted |
| 7, 8 | same | 334 / 315 / 316, 335 / 315 / 315 | none |

**R never converged**; TLB spent all 8 passes and kept +48 (§9.2 of session.md predicted exactly this dead zone).
Fixed-pattern dark (128 lines): black 334 / 314 / 315, scan pixels mean 327 / 310 / 311.

### 8.5 LED current search [V]

Currents in `81 {B, 0, R, 0, G}`; on-times stay at the caps (B 131, R 485, G 269 of period 675). Maxima = brightest
32-line-averaged scan pixel (line pixels 57-1556):

| Pass | R/G/B current | Max R / G / B | Decision |
|---|---|---|---|
| 1 | 1/1/1 | 22048 / 11655 / 11199 | all +1 |
| 2 | 2/2/2 | 33461 / 20357 / 21636 | +1 |
| 3 | 3/3/3 | 35860 / 27615 / 31050 | +1 |
| 4 | 4/4/4 | 36248 / 33748 / 39599 | R at limit 4 (state 1); G, B +1 |
| 5-7 | 4 / 5-7 / 5-7 | … / 39009-47603 / 47200-60512 | G, B +1 |
| 8 | 4/8/8 | 37632 / 51296 / **65534** | B > 0xFFDC: saturated at 8 |
| 9-12 | 4 / 9-12 / 8 | G 54411 → 62165 | G +1 |
| 13 | 4/13/8 | 37741 / **64492** / 65534 | G > 0xFA00: saturated at 13 → duties cap × (c−1)/c: `82 72 00 / 6C 01 / F9 00` (B 114, R 364, G 249) |

The settle wait of `bDrvLampOn` is in **seconds**: `WaitForLamp` = 5.0 × the rise in current/max (× duty when the
enable rises): 0.93 s after the first lamp-on (R 1/4 × 5 × 0.718 = 0.90), 1.27 s after each R step of 1/4, 0.27 s
after G/B steps of 1/20 [V timing].

### 8.6 Duty rounds and gains [V]

Every pass computes duty × 63968 / max; on-time = ceil(675.12 × duty). Pass 1 of round 1: R 28945 → duty 1.19 > cap
0.7178 → R done, "short of light", on-time cap + 0.001 → **486**; G 60072 → 265; B 64753 → 113 (all exactly
TLB's arithmetic). R is flagged in every round: gain R +1 per round, 0x0E → 0x1F (rounds of 2-3 passes; R's maximum
rises 37k → 49.8k). At 28.98 s G is flagged too (on-time 270 > cap 269): G current 13 → 14 (`81 08 00 04 00 0E`,
gain G back to 13: no packet), duties reset to cap × (c−1)/c, and the next pass scales them (`82 73 / 1D3 / FB`).
R gains then continue 0x20 → **0x2B**. Last round: R 64478, G 64030, B 63897 (all in 63936..64000 or within the
on-time-repeat rule); final on-times `82 6A 00 00 00 E1 01 00 00 03 01` (B 106, R 481, G 259).

### 8.7 Final values the original settled on (this scanner, this configuration) [V]

| | R | G | B |
|---|---|---|---|
| AFE offset | +48 (0x30; not converged) | +45 (0x2D) | +47 (0x2F) |
| AFE gain | 0x2B (43) | 0x0D | 0x0D |
| Current | 4 (limit) | 14 | 8 |
| Last on-time (period 675) | 481 | 259 | 106 |
| Bright pass max (128 lines) | 62837 | 63992 | 63879 |

### 8.8 Where the values that differed from ours come from [C, matched to V]

| Value | Origin | Scope |
|---|---|---|
| Lamp clock 2083333.3 → periods 982 (0xFFD) and 675 (0xAFD) | `CiConfigMain` constructor 10012390; `bSetF135` 10011510 sets 833333.3 (F-135 only) | per model |
| Integration 0xAFD, H 2000, P 1500, four-line (`89 01`, `+0x90 = 1`) | `CiConfigScan::sub_10011a60` with index 1 = the **`DpiBase8_35`** entry (index 2 `DpiBase16_35`: 0xFFD, P 2000; index 0 `DpiBase4_35`: 0x753, P 1000, binned) | per resolution |
| reg 5 = 0x822: height H + O − 6 = 2076 | O = registry/EEPROM `Offset` of that entry: this scanner's EEPROM section A +0x1A = **82** (Base 4 41, Base 16 81) | per scanner and resolution |
| Line 1557 px, scan pixels from 57 | `bCalibrateLEDs`: (O − 6) × 1500/2000 = 57, P + 57 | per resolution |
| Settle wait seconds | `WaitForLamp_*` 5.0, used as seconds | constant |
| PicM `97`, PicL `D0`/`D1`, FX2 `8F` | `bUpdate`, `bDrvInitLampTemperatures`, `bInit2` (§3) | every start |

**Which resolution**: the user selected "Base 16", but the window, integration and line length are unambiguously the
`DpiBase8_35` entry with this unit's Base-8 offset (Base 16 would give 0xFFD, reg 5 = 0x821, 2075 px). Either the
TLXClientDemo list maps "Base 16" to that entry or Light Correction calibrates it regardless [open].

### 8.9 Our implementation against it

`led-cal` now sends, as captured: the init order of §8.1 (plus our `81` zeros after `87`, and the stage-1 probe),
the window of §8.2, the data-flow start, gains, offsets and the offset-search decisions; the replay test
(`crates/repak-lab/src/session/replay.rs`, data from `work/`) checks the first 76 comparable writes byte for byte.
Deliberate differences: no PicL `91`/`92` (DX start; `92` is forbidden), no FPGA reg 9 LED writes, the lamp-off is
§7.9's (`81` zeros, `82` zeros, `80 00`, `83` check) before acquire off, and no EEPROM reads (the window uses this
unit's offset 82 as a constant).
