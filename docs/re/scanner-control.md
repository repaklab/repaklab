# Scanner-control DLLs: TLA, TLB, TLC

Scope: the three model-specific COM servers of the F-X35 software (`TLA.dll`, `TLB.dll`,
`TLC.dll` in `F-X35 COM SERVER`). They sit between `tlx.dll` (the COM façade) and the kernel
drivers, and speak the "PPB" protocol (host-stack.md §3) to the FX2 and the PICs. The F-135 /
F-135 Plus server is TLB, so most of this document describes TLB. Where a claim comes from
TLA or TLC it says so.

Tags: **[C]** confirmed from code or data, **[I]** inferred. Addresses are virtual addresses
at the preferred image base (`0x10000000`); function names in quotes are the vendor's own
(recovered from the `FN_*` name table that every DLL embeds). Material is in our own words;
no code is reproduced. This file is the companion to `host-stack.md` and uses the same
numbering for protocol facts; where this file corrects that one, the item is listed in §12.

---

## 1. Model to DLL mapping

All three DLLs are one code base (same classes, same 359-entry `FN_*` table, same
`CN_*` class table, same 243-entry error-code table, same 2007-04-18 build). They differ
in the driver device they open, the registry root they use, and which hardware classes they
carry.

| | TLA | TLB | TLC |
|---|---|---|---|
| Device opened (`bDrvOpen`) | `\\.\Loopback` | `\\.\Pakon135` | `\\.\Pakonx35` |
| Registry root | `Software\Pakon\TLA` | `Software\Pakon\TLB` | `Software\Pakon\TLC` |
| Kernel driver (host-stack §1) | `F235usb2.sys` | `F135usb2.sys` | `FX35usb2.sys` |
| Scanner types handled | 7, 8 (F-235, F-235C) **[I]** | 1350 (F-135), 1351 (F-135 Plus) **[C]** | 3350, 3351 (F-335, F-335C) **[C]** for 3350 default |
| PIC node addresses used as literals | `0xF4 0xF6 0xFA 0xFE` (and `0xF0` for updates) | none literal; variables `0x20/0x24`, `0x40/0x44`, focus board `0x28` | `0x30 0x34 0x38 0x3C 0xFE` |
| FX2 local opcodes | `0x84 0x85` + reg-word 3 | `0x84 0x85 0x8F` + reg-word 3 | `0x84 0x85` + reg-word 3 |
| APS magnetic-data (MOF/AID) | yes | no | yes (plus `CiDLLPakonMof`, `AIDRoll`) |
| Film guides, pressure rollers, retract | yes | no | yes |
| Filter wheel | yes (`bDrvMoveFilterWheel`) | no | no |
| Lamp temperature control | no | yes (PicL thresholds) | yes, with extra "change lamp temperature" state machine |
| Extra CCD functions | `bDrvPutCcdExposures` | FPGA/AFE through PicM | `bDrvPutCcdExposures`, `bDrvCcdClockSpeed`, `bDrvGetHardwareStatusCcd` |

Evidence **[C]**: the device and registry strings are literal UTF-16 constants in each
image (`TLA`/`TLB`/`TLC` decompiles, three occurrences each of the device name); the
scanner-type defaults are in each DLL's configuration constructor (TLB: 1351; TLC: 3350; the
TLA default was not located, so 7/8 is deduced from the `SCANNER_TYPE` enum, where the F-235
is the remaining family). Every DLL also carries the same picture-info code that tests all
of 1350, 1351, 3350 and 3351, so those tests say nothing about the model. The node
addresses are the literal arguments
of the PIC update and register calls (TLA: `bInit2` at `1000f910`; TLC: its `bInit2`
counterpart, which probes `0x34`, `0xFE`, `0x3C`, `0x30` and `0x38`).

**Why TLB is the F-135 Plus DLL [C].** TLB's configuration object defaults to scanner type
1351 (Plus) and is switched to 1350 only when `bDrvFindPicControllers` (`1000afd0`) finds the
motor PIC at `0x24`/`0x26` instead of `0x44`/`0x46` (it then calls `CiConfigMain::bSetF135`,
`10011510`, which sets type 1350 and the F-135 motor-speed defaults). The motor-speed clamp
in `bDriveMotorAdvanceFilm` (`1000b6d0`) has the two ranges (Plus 1000..32766, F-135
400..9500). Nothing in TLB refers to guides, rollers, a filter wheel or APS. The calibration
mirror `HKLM\SOFTWARE\Pakon\TLB` therefore belongs to the F-135 family, as suspected.

A consequence for a replacement driver: TLB is the only one of the three that needs to be
reproduced for the F-135 Plus. TLA and TLC are useful as variants of the same protocol (the
generic PIC commands, EEPROM format and error handling are identical), not as sources of F-135
behaviour.

---

## 2. Function-level diff of the three DLLs

Method: Ghidra function lists were matched pairwise by instruction shape and by the `FN_*`
names and string constants each function uses. "Identical" means identical instruction
shape (addresses and constants may differ); "changed" means matched but different.

| Pair | Functions A / B | Identical | Changed | Only in A | Only in B |
|---|---|---|---|---|---|
| TLB / TLA | 1762 / 1836 | 1191 | 170 | 401 | 475 |
| TLB / TLC | 1762 / 1922 | 1389 | 239 | 134 | 294 |
| TLA / TLC | 1836 / 1922 | 1298 | 177 | 361 | 447 |

TLB and TLC are the closest pair. What the differences are **[C]** (function names from the
`FN_*` table):

- **Only TLA and TLC (absent from TLB):** APS film handling (`bDrvApsFilmControl`,
  `bDrvApsReadMofData`, `bGetPicMofDataPacket`, `bReadInternalMof`, `bProcessMofWithAid`,
  `bAid*`, `ApsManualRetract`), film guides and pressure rollers (`bDrvMoveFilmGuides`,
  `bDrvMoveFilmPressureRollers`, `PutFilmGuidePosition`, `PutFilmPressureRollerPosition`),
  retract and stop-motors (`bRetract`, `bStopMotors`), the entry/exit sensor calibration
  (`bEntryAndExitSensorCalibration`), a PIC interrupt handler (`bPicInterruptHandler`,
  `bGetErrors`, `bResetErrors`), PIC-EEPROM byte reads (`bReadPicEEPromByte`), the tower-stepper
  test (`CalibrateTestTowerSteppers`) and `CalibrateMofReader`.
- **Only TLA:** the filter wheel (`bDrvMoveFilterWheel`, `CalibratePutFilterWheelPosition`),
  lamp warm-up and standby (`bLampWarmUp`, `bLampWarmupFromStandby`, `bLampSaver`),
  incandescent lamp level (`bDrvPutLampLevel`, `bDrvPutLampLevelIr`), exposure calibration
  (`bCalibrateFindExposures`, `bCalibrateFindLiteAndDark`, `bCalibrateFindOpenGateExposures`),
  PIC loading with the older word-wise loader (`bLoadPic`, `bVerifyPic`,
  `bFirmwarePutProgramWord`, `bFirmwareGetProgramWord`) instead of TLB's "Large" 16-byte-row loader.
  TLA is the incandescent-lamp, filter-wheel scanner.
- **Only TLC:** a lamp temperature state machine (`bChangeLampTemperature`, `...AfterDelay`,
  `...LampOff`, `...Scanning`, `bSetLockedLampTemp`, `bSetLampStartingDifferential`,
  `bLampDelayOff`, `bLogHardwareStatusLamp`), `bDrvCcdClockSpeed`, `bDrvGetHardwareStatusCcd`,
  `bDrvGetPpbDeviceBusy`.
- **Only TLB:** the CCD register access through PicM (`bDrvGetRegisterCcd`, `bDrvPutRegisterCcd`
  FPGA/AFE path), `bDrvInitCcd`, `bDrvLampOn`/`bDrvLampOff`, `bDrvInitLampTemperatures`,
  `bLampTemperatureStable`, `bDrvGetHardwareStatusPicF` and the focus-board path,
  `bSetF135`, `bStateMachineLedFilm`, `bProcessorVersion` (only in TLB and TLC, but different),
  and the multi-section EEPROM routines `bEEPromReadSection`/`bEEPromWriteSection`,
  `bReadEEPromToRegistry`, `bWriteEEPromCalWiz`, `bWriteEEPromAdjust`. TLA and TLC read and
  write their EEPROM with a different routine pair (`bReadEEPromData`, `bWriteEEProm`).
- **Same in all three:** the whole PPB transport (`bDrvPacketExecuteNL`,
  `bDrvPacketHandleErrorNL`, `bDrvGetByteArrayNL`, `bDrvWritePacketNL`, the status polling),
  the IOCTL layer, error reporting, the picture/strip/buffer classes, the colour pipeline, the
  COM wrapper classes, the firmware update flow structure, and the ring-buffer consumer.
  Changed-but-matched functions are mostly the same code with different constants (device
  name, node addresses, model checks), plus the ones listed above.

---

## 3. FX2 local opcodes and USB vendor requests

**FX2 node `0x10` over PPB.** Across all three DLLs the only node-`0x10` traffic is the list
below **[C]** (search of every call that passes a literal `0x10` node, plus the one wrapper
that reads register-word 3):

| Cmd | Kind | Payload | Meaning | When sent |
|---|---|---|---|---|
| STATUS | `03 01 10` | none | Host status byte: bit7 PIC interrupt pending, bit1 FIFO overflow | Every status poll |
| `0x03` | READ word | 16-bit word; high byte = major, low byte = minor (TLA and TLC divide by 100 if the high byte is 0) | FX2 firmware version | `bInit2`; also re-read when status shows bit5 |
| `0x84` | WRITE | 1 byte, always 2 | Re-arm image capture: reset all FIFOs and restart the endless GPIF to EP6 read (firmware side: fx2-firmware.md §6) | `bDrvResetFifos` (TLB `1000a730`): before every scan, in `bAfterScan`, at init |
| `0x85` | COMMAND | none | Clear the FX2 status byte | First packet of `bInit2`; after a status-bit5 event |
| `0x8F` | WRITE | 1 byte 0 or 1 | Drive FX2 pin PA2 (focus-board enable, **[I]** for the wiring) | TLB only. 0 at init; 1 only while probing PicF (`0x28`); 0 afterwards and at shutdown |

The opcodes `0x8C`, `0x8D`, `0x8E` and `0x90` are **not** used by any of TLA, TLB or TLC
**[C]**. They exist only in the firmware, and nothing in the original host stack calls them.
A new driver has no reason to use them.

**USB vendor requests (EEPROM).** Sent through IOCTL `0x222059` (host-stack §6); used only
by the EEPROM routines (`bEEPromSendVendReq` `10015d80`). The host allows request codes
`0xA0` and `0xA2`..`0xAC`. TLB uses: `0xA4` select the I2C device (wValue =
`((dev | 0x50) << 1) | wide`), then `0xA2` (8-bit address) or `0xA9` (16-bit address) to
read (IN) or write (OUT) up to 32 bytes per call; wIndex is always `0x1234` **[C]**. TLB's
calibration EEPROM is `dev = 2`, wide = 1 (the code reads with 16-bit addressing).

---

## 4. PPB transport behaviour

Packet formats and the status/NAK code table are in host-stack §3.1. The following adds the
host-side retry and timing logic, all from TLB **[C]** (TLA and TLC are the same code):

| Item | Value | Where |
|---|---|---|
| Transaction | one `DeviceIoControl(0x222090)`: input `pkt[1]+2` bytes, output buffer 0x40 bytes, overlapped | `bDrvPacketExecuteNL` `10008530` |
| Timeout | 2000 ms wait on the overlapped event; on timeout (error `EC_WIN_WaitForSingleObject` 0x9F), on failure of the ioctl or of the result call the handle is closed and the call fails | same |
| Reply type check | type 1 or 3 must echo the request type; type 7 (host ack/nak) accepted for any request; anything else is error `0x3EC` | same |
| Serialisation | one critical section for all transactions | `bDrv*NL` functions |
| Error handling | `bDrvPacketHandleErrorNL` (`100087a0`): node status bit0 (busy) is retried; bit2 (command error, ignored for FX2) and bit4 (communication error) are retried until the retry counter reaches 2, then reported (`0x3F2`, `0x3F1`); bit5 reported at once (`0x3F2`). Host nak codes: 1 NoAck (`0x3F3`, node absent, no retry), 2 format (`0x3F4`), 3 checksum (retry, then `0x3F5`), 4 endpoint format (`0x3F6`), 5 endpoint length (`0x3F8`), 6 endpoint timeout (retry) | |
| Write | send, retry as above, then poll STATUS until not busy, at most 44 polls | `bDrvWritePacketNL` `100095a0` |
| Read | send READ; if busy, poll STATUS and send READ with cmd `0x07` | `bDrvGetByteArrayNL` `10009410` |
| Motor advance wait | polled in 20 ms steps against an abort flag | `bDriveMotorAdvanceFilm` |
| After any nak on a non-FX2 node | the cached "register shadow" validity flag is cleared (`*param_6 = 0`) so the next write re-sends | `bDrvPacketHandleErrorNL` **[I]** |

Presence detection (`bDrvFindPicController`, `10008ba0`): COMMAND `04 03 addr 00 00` up to
twice; a type-7 reply with code 0 means present.

---

## 5. Session flow, F-135 Plus (TLB)

Everything below is sent after `ITLXMain.InitializeScanner` has reached TLB. Names in
quotes are the vendor's.

### 5.1 Open and device discovery (`CiCmdComm::bInit2`, `1000b100`) [C]

| Step | Packet or action | Notes |
|---|---|---|
| 1 | `CreateFileW(\\.\Pakon135)`, read/write, overlapped | `bDrvOpen` `10008460` |
| 2 | FX2 COMMAND `0x85` | clear status |
| 3 | If the focus-board flag was set before: FX2 WRITE `0x8F`=0 | |
| 4 | Only if the focus-board option is on (`INITIALIZE_FocusBoardConnected`): FX2 WRITE `0x8F`=1, sleep 100 ms, probe node `0x28` (PicF) twice, `0x8F`=0 again on failure | Never in a normal run |
| 5 | Otherwise FX2 WRITE `0x8F`=0 | |
| 6 | Probe PIC nodes (`bDrvFindPicControllers` `1000afd0`): COMMAND `0x00` to `0x44`; if silent, to `0x46`; if still silent, to `0x24`, then `0x26`. A reply at `0x44` or `0x46` means Plus; at `0x24` or `0x26` means F-135 and sets PicM=`0x24`, PicL=`0x20`. No answer at all gives `EC_PicM_NotFound` | Probing the bootloader addresses `0x46`/`0x26` is part of the stock logic; our driver must probe only `0x44` and `0x24` (host-stack §3.2) |
| 7 | EEPROM read, sections A then B (§9): vendor `0xA4` select dev 2, then `0xA9` reads of 8 bytes (length/CRC header) and the payload, in 32-byte chunks | `bReadEEPromToRegistry` `10016a90` |
| 8 | FX2 READ word cmd `0x03` (firmware version) | stored as major/minor in the config |
| 9 | Firmware update gate: `bUpdate(addr 0, resume)` then `bUpdate(PicL, initControl & 2)` then `bUpdate(PicM, initControl & 2)` | With bit 2 clear these return before searching for any file (§10). The first call is the resume path of an interrupted flash |
| 10 | For each PIC: READ cmd `0x03` with a one-byte write first (`bDrvGetDevInfo` `1000a370`), 12 bytes back: firmware and hardware version | Versions are logged as "USB x,y PicL x,y PicM x,y" |
| 11 | Optional debug files (`EEPromDebug.txt`, `LightStabilityLog.txt`) | Registry-controlled |

### 5.2 Scanner-level init (`CiScanner::bInit2` `10028d30`, `bInit3` `1002e910`, `bDrvInitCcd` `1002d5c0`) [C]

| Step | Packet | Notes |
|---|---|---|
| a | After `CiCmdComm::bInit2`: load `PakonIMAu.dll` and the colour tables | host side |
| b | `bDrvResetFifos`: FX2 WRITE `0x84`=2, PicL COMMAND `0x8A` | |
| c | Lamp thresholds ("bDrvInitLampTemperatures" `1002d190`): PicL WRITE `0x8F`, `0x8C`, `0x8B`, `0x8D` (4 bytes each), optional `0x8E` (word, only if `UseTemperatureSetpoints`), then `0xD0`=0, `0xD1`=1 | Details host-stack §3.3 |
| d | `bDrvInitCcd`: PicL WRITE `0x87`=0 (word); LampOn with the "all off" arguments then LampOff; PicL WRITE `0x89`=0; FPGA window (height 2000, offset 0x3E, integration 0xFFD); FPGA regs 1, 2, 3 = 0; FPGA reg 0x0A = 0x400; **AFE reg 0 = 0x78, AFE reg 1 = 0x80** (new here: host-stack lists only registers 2 to 7) | PicM `0x82` / `0x84` writes through `bDrvPutRegisterCcd` |
| e | `bInit3`: PicM COMMAND `0xA2` (motor stop). If `INITIALIZE_MotorSelfTest` (bit 4): sleep 1000 ms, PicM READ `0xEF` (running bit must be 0), motor run at speed 0x7FFE (Plus) or 0x251C (F-135) with zero duration, sleep 200 ms, READ `0xEF` (bit must be 1, else `EC_SelfTestFailedFilmDrive`), `0xA2` stop | Speeds are exactly the maximum of the two ranges |
| f | `bResetAllPicErrors`: sets a flag and signals the poll thread, waits up to 200 x 10 ms for it to finish | Poll thread then runs the interrupt acknowledge cycle (§5.5) |
| g | Start the poll thread ("uiDriverPollPPB" `1002eb70`) | |

### 5.3 LEDs and lamp

Lamp (`bDrvLampOn` `1002c5f0`, `bDrvLampOff` `1000c4d0`) **[C]**:

| Node | Cmd | Payload | Meaning |
|---|---|---|---|
| PicL | `0x81` | 5 bytes `{B, IR, R, 0, G}` | LED drive currents. Host clamps: Plus R<=4, G<=20, B<=20, IR 0 (no IR) or 8/24/24/8 with IR; F-135 6/8/8/0 or 8/8/8/8 |
| PicL | `0x82` | 12 bytes, six LE u16 `{B, IR, R, 0, G, period}` | LED on-times; `period = int(integration x 0.6)`; each on-time = `min(int(period x duty), period-2)`. **[Corrected]** rounded up: `min(ceil(p x duty), period-2)` with the unrounded p = integration x 1e6 / (2 x 833333.3) (`FUN_100490b0` = ceil before `_ftol2`, 1002cd06; session.md §7.2, §10.2) |
| PicL | `0x80` | 1 byte: bit0 visible, bit1 IR | LED enable. LampOff writes 0, only if the host believes the lamp is on |

LampOn order is `0x81`, `0x82`, then `0x80` **[C]** (current and timing are set before the
LEDs are enabled). **[Corrected]** The order in `bDrvLampOn` 1002c5f0 is `0x80` (only when the enable value changes),
`0x81` (only when a current changes), `0x82` (always): the pushes are at 1002c697, 1002cc26, 1002cdf0 [C]; so the
enable comes first (session.md §10.4). Lamp status is read with PicL `0x83` (bits in host-stack §3.3), temperatures
with `0x88`, setpoint with `0x84`.

### 5.4 Before scan, scan, stop, after scan

Order of PPB traffic **[C]** (`bBeforeScan` `1002dbd0`, `iScanStrips` `10029b80`,
`bAfterScan` `1002a900`):

1. Reset PIC errors (§5.2 f). `bDrvResetFifos` (FX2 `0x84`=2, PicL `0x8A`).
2. If corrections are stale (interval `DarkPointCorrectIntervalMinutes`), run the run-time corrections first (dark offset, LED current/duty, gain), see §9.4.
3. FPGA window and integration time: PicM `0x82` regs 4, 5, 6 (and reg 0 mode bits, IR bit `0x100`); PicL `0x89` four-line flag.
4. AFE offsets (PicM `0x84` regs 5..7), then gains (regs 2..4).
5. LampOn (§5.3); optionally a second LampOn with open-gate duties.
6. DX timing: PicL `0x91` start (`{u16 timing, u8 mode}`).
7. Motor: PicM WRITE `0xA5` speed word, then COMMAND `0xA0` (forward). Speed = `MotorSpeed[_Ir] x MotorAdjustDrag / 1000`, clamped to 1000..32766. The motor starts last, just before acquisition.
8. Post the overlapped `ReadFile` on the ring (host-stack §2.4); acquire: PicM FPGA reg 0 bit0 = 1 (`bDrvCcdAcquireControl`) and DX start (`bDrvCcdAcquireAndDxStart` `10009bf0`).
9. While scanning: the poll thread watches FX2 STATUS bit7; film-exit and DX events come from PicL `0x90` (30 bytes).
10. Stop: `CancelIo`, set the ring stop flags (`+0x30`), wait up to 500 ms for `+0x31` to clear, clear FPGA reg 0 bit0, `GetOverlappedResult` (aborted is accepted), join the worker threads (6000 ms each).
11. After scan: PicL `0x80`=0 (LEDs off), ResetFifos, "DX stop" (PicL `0x92`; per the PicL firmware this step writes PicL data EEPROM when values changed, see pic-firmware.md §3.2 and host-stack §7 F9: our driver never sends it), motor stop (PicM `0xA2`).

Timeouts that govern a scan: `ScanPacketReadyTimeOut`, `NoFilmTimeOut` (registry), the 50 s
per-IRP timeout in the kernel driver, 2000 ms per PPB packet.

### 5.5 Status poll thread

`uiDriverPollPPB` (`1002eb70`) reads the FX2 host status byte; when bit7 is set it reads reg 2
(interrupt status) from PicL, PicM (and PicF if present), writes reg 6 to acknowledge, then
reads lamp status, temperatures and the DX buffer. The poll interval and the callbacks are
as in host-stack §3.4. `bShutDownPollPPB` (`10008c90`) stops it at close.

---

## 6. Front-panel LEDs

The two front-panel LED groups are not on a PIC register of their own: they are bit fields of
**PicM FPGA register 9** (cmd `0x82`, reg 9, 16-bit value), shadowed by the host in
`CiCmdComm` (initial value `0x0010`) **[C]** (`bDrvSetLed` `1000c1f0`). The function does
nothing unless both a per-object enable and a config option are set.

A control value is `selector | colour`, where selector bits `0xC0` are 0 for one LED group
(**group X**) and `0x40` for the other (**group Y**); any other selector is an error.

| Colour code | Group X bits changed (mask `0x30C`) | Group Y bits changed (mask `0xC3`) |
|---|---|---|
| 0 | bits 2,3 set, bits 8,9 clear | bits 0,1 set, bits 6,7 clear |
| 1 | bit 3 set, bit 2 clear, bits 8,9 clear | bit 1 set, bit 0 clear, bits 6,7 clear |
| 2 | bit 2 set, bit 3 clear, bits 8,9 clear | bit 0 set, bit 1 clear, bits 6,7 clear |
| 3 | bits 2,3 clear, bits 8,9 clear | bits 0,1 clear, bits 6,7 clear |
| 4 | bits 3 and 8 set, bits 2 and 9 clear | bits 1 and 6 set, bits 0 and 7 clear |
| 8 | bits 2 and 9 set, bits 3 and 8 clear | bits 0 and 7 set, bits 1 and 6 clear |
| 0xC | bits 8,9 set, bits 2,3 clear | bits 6,7 set, bits 0,1 clear |

Reading: each group has two steady-colour bits (2,3 and 0,1) and two blink-mode bits (8,9 and
6,7); codes 0..3 select steady states and 4, 8, 0xC the blinking states **[I]** (the colour
names are not in the code). The write is skipped if the value does not change. `bStateMachineLedFilm`
(`1000c420`) maps four film-LED states (0..3) to control values `0x40`, `0x42`, `0x48`, `0x4C`
and sends them through the same function; `bUpdate` sets value `0x0C` (via the same call) while
flashing. The documented meaning of states (green ready, blinking green scanning, blinking
yellow busy, blinking red error; film LED blinking green insert film, blinking yellow remove
film) comes from the user manual (host-stack §9). **[I]** for the mapping from the bits to
colours.

---

## 7. Film transport

All of it is PicM (`0x44` Plus / `0x24` F-135) **[C]** (`bDriveMotorAdvanceFilm` `1000b6d0`,
`bDriveMotorStop` `1000a440`):

| Cmd | Kind | Payload | Meaning |
|---|---|---|---|
| `0xA5` | WRITE | LE u16 speed | Film motor speed. Plus clamp 1000..32766 (0x3E8..0x7FFE); F-135 400..9500 (0x190..0x251C) |
| `0xA0` | COMMAND | none | Run forward (positive speed) |
| `0xA1` | COMMAND | none | Run reverse (negative speed: the sign selects the command) |
| `0xA2` | COMMAND | none | Stop |
| `0xEF` | READ | 1 byte | Bit0 = drive running (used by the self-test) |

`AdvanceFilm(ms, speed)` = `0xA5` (speed), `0xA0`/`0xA1`, wait `ms` (a negative or zero
duration waits until an external flag ends it, polling every 50 ms; a positive duration polls
every 20 ms against the abort flag), then `0xA2`. Eject is the same command with the
reverse sign. The units of the speed word are unknown **[I]**: higher is faster in the host's
own code, because track-test speed is 0x960 (2400) and the self-test uses the maximum.
There are no film guides or rollers on the F-135 family **[C]** (no such code in TLB).

Motor speed correction: the effective scan speed is the registry/EEPROM `MotorSpeed`
(per resolution and visible/IR) multiplied by `MotorAdjustDrag / 1000`; `MotorAdjust`
(900..1100, centre 1000) similarly scales another speed term (§9.3).

---

## 8. Scan setup, capture, line format and IR

Register layout of the CCD timing FPGA and the AFE, and the data format, are documented in
host-stack §3.3 and §4 and were re-checked here:

- **Capture pattern [C]:** one overlapped `ReadFile` on the data pipe with a 0x38-byte header
  and a ring of slots. The kernel driver keeps N bulk-IN URBs in flight; the host is woken by
  an event whenever `(completed - consumed) >= trigger`. The ring is consumed by
  `uiGetCorrections` (`1001cea0`, for calibration lines) and the scan driver thread (for
  scan lines). A ring overflow raises `EC_DRV_RingTailOverflow` (`0x3EA`).
- **Line format [C]:** 16-bit little-endian samples. The scan-line reader (`uiGetScanLines_2`
  `1002f240`) tests the low bit of the first byte of each candidate sample for 1 (start-of-line)
  and skips samples until it finds one, else raises `EC_DRV_CannotFindStartOfScanLine`
  (`0x3E9`). A line then holds pixel-interleaved R,G,B (and a planar IR block for 4 channels).
- **IR [C]:** FPGA reg 0 bit `0x100` selects IR mode; LED `0x80` bit1 enables the IR LED;
  IR LED currents have their own limits (host-stack §3.3). ~~TLB scans a dedicated IR pass with its own
  `MotorSpeed_Ir`/`MotorAdjust_Ir` and offsets [I]; whether visible and IR lines alternate within one pass is not
  established.~~ **[Corrected, modes task]** With Scratch Removal the scan is one pass with the film's IR light
  config (ColNegIr, BnWIr, BnW_C41Ir; IR integrations 0x9C2 / 0x850 / 0x4E2 at Base 16 / 8 / 4) at `Speed_Ir ×
  Adjust_Ir`; each line holds P × 4 samples (RGB, then a planar IR block) [C, R], and the line period is two IR
  integrations [I, strong]: docs/re/capture-scan.md §11.3.

---

## 9. Calibration data

### 9.1 Where it lives

| Store | Content | Written by |
|---|---|---|
| Scanner EEPROM (I2C `0x52`, FX2 vendor requests) | Identity, per-resolution motor offsets and speeds, two colour matrices (section A); per-resolution motor adjust values (section B) | `CalibrationPutEEProm` (via `bWriteEEPromCalWiz` + `bWriteEEPromAdjust`), `AdjustMotorSpeed` (section B), the shutdown path (§10.3) |
| Registry `HKLM\SOFTWARE\Pakon\TLB` | Everything configurable and the run-time light corrections | Every run |
| In-memory per-pixel tables | Dark and bright fixed-pattern corrections | Each correction run |
| `Logs\Corrections_*.txt`, `PakonCalibrationLog_*.csv` | Diagnostics | host |

The registry access functions are "get or create": a value that is missing is created with its
built-in default, so a fresh install builds `HKLM\SOFTWARE\Pakon\TLB` on first use
(`CiColorCorrection::sub_1000c940` and relatives, `10022c30`..`10022d40`). **[C]**

### 9.2 EEPROM layout [C]

Both areas use the same container: `{u32 length; u32 crc; payload}`. `length` counts the
8-byte header plus the payload. `crc` is the standard reflected CRC-32 (init `0xFFFFFFFF`,
final inversion) over the payload only.

Placement (`bReadEEPromToRegistry` `10016a90`, `bWriteEEPromCalWiz` `10016dd0`,
`bWriteEEPromAdjust` `10016f50`):

| Section | Primary offset | Backup offset | Length | Max accepted |
|---|---|---|---|---|
| A ("CalWiz") | `0x0000` | `0x0400` | `0x18E` | `0x400` |
| B ("Adjust") | `0x0800` | `0x0A00` | `0x24` | `0x200` |

Read rule (`bEEPromReadSection` `100162e0`, caller `bReadEEPromToRegistry`): read the 8-byte
header; a length of 0 or above the maximum counts as blank and the header is re-read once;
if the second read is also blank, the "blank" flag (bit0) is set. Otherwise read the payload
and verify the CRC; a mismatch sets the "bad CRC" flag (bit1). The caller tries the primary
copy and, if any flag is set, the backup copy. If both copies set flags, nothing is loaded
(the in-memory/registry values stay), the flags are merged into the config (`+0xC8`) and
`EC_EEPromWarningBlank` / `EC_EEPromWarningCheckSumBad` are raised as warnings; init
continues. A bad-CRC section is therefore never used when it is the last copy tried. **[C]**

Write rule (`bEEPromWriteSection` `100164f0`): write the section, read it back, compare
byte by byte; one retry. The caller writes the primary and then the backup copy and builds a
mask of the copies that verified. Both verified is success. Only one verified is an
`EC_EEPromCorrupted` failure for the calibration-wizard write and for mode 1 of the adjust
write; mode 0 of the adjust write (the shutdown path) reports the error but returns success.
**[C]**

**Section A, 0x18E bytes (field offsets from the start of the section)** **[C]** unless marked:

| Offset | Size | Field |
|---|---|---|
| 0x00 | u32 | length = 0x18E |
| 0x04 | u32 | CRC-32 of bytes 0x08..0x18D |
| 0x08 | u32 | Scanner hardware version (config `+0x4C8`, "Version HW") |
| 0x0C | u32 | Scanner type (1350 or 1351; config `+0x4C4`) |
| 0x10 | u32 | Scanner serial number (config `+0x4CC`) |
| 0x14 | 3 x u16 | **Base 4 (35 mm)**: Offset, Speed, Speed_Ir |
| 0x1A | 3 x u16 | **Base 8**: Offset, Speed, Speed_Ir |
| 0x20 | 3 x u16 | **Base 16**: Offset, Speed, Speed_Ir |
| 0x26 | 30 x f32 | Colour matrix 1 ("negative"): 3 rows of 10 floats |
| 0x9E | 30 x f32 | Colour matrix 2 ("positive"): 3 rows of 10 floats |
| 0x116 | 0x78 bytes | Not read or written by TLB logic; **[I]** reserved. The section is rewritten whole, so the bytes round-trip as they were read |

Notes: the three-column groups map to the three resolution configs in memory (config
`+0x1008` Base 4, `+0xA70` Base 8, `+0x4D8` Base 16). The "Offset" is the CCD start
position; "Speed" and "Speed_Ir" are the base film speeds (the same names as the
registry values `MotorSpeed` and `MotorSpeed_Ir`). If the colour tables were loaded from a
file the EEPROM colour matrices are not applied and `bWriteEEPromCalWiz` refuses to write
(`EC_ColorCalibrationFromFile`).

**Section B, 0x24 bytes:**

| Offset | Size | Field |
|---|---|---|
| 0x00 | u32 | length = 0x24 |
| 0x04 | u32 | CRC-32 of bytes 0x08..0x23 |
| 0x08 | 4 x u16 | Base 4 motor adjust values `{MotorAdjust, MotorAdjustDrag, MotorAdjust_Ir, MotorAdjustDrag_Ir}` (order of the first and second pair **[I]** from the field mapping in `sub_10016610`) |
| 0x10 | 4 x u16 | Same for Base 8 |
| 0x18 | 4 x u16 | Same for Base 16 |
| 0x20 | u32 | One scalar kept in config `+0x68` (meaning unknown) |

On read, each motor adjust value is clamped to 900..1100 (`0x384`..`0x44C`) before it is
used. The adjust values default to 1000 (Drag 1008 in the factory reset); the quantity
scales speeds in thousandths.

**Values on five units** (ours plus four published dumps in the external reference pakon-reference, decoded with
this layout; all CRCs recomputed, both copies good except where noted) **[V data]**:

| Unit (type) | Base 4 Offset / Speed / Speed_Ir | Base 8 | Base 16 | IR/visible speed 4 / 8 / 16 | Section B |
|---|---|---|---|---|---|
| ours 17354 (Plus) | 41 / 25207 / 19225 | 82 / 11203 / 7405 | 81 / 5780 / 4739 | 0.763 / 0.661 / 0.820 | Base-16 MotorAdjust **1014**, rest default |
| 2233 (F-135) | 27 / 8162 / 6119 | 54 / 3627 / 2720 | 54 / 2325 / 1530 | 0.750 / 0.750 / 0.658 | Base-4 MotorAdjust_Ir 1008, rest default |
| 5963 (Plus) | 29 / 25512 / 19117 | 58 / 11338 / 7494 | 59 / 5850 / 4796 | 0.749 / 0.661 / 0.820 | default |
| 16402 (Plus, primary A bad CRC) | 30 / 25726 / 19278 | 58 / 11434 / 7557 | 60 / 5900 / 4836 | 0.749 / 0.661 / 0.820 | default |
| 17157 (Plus) | 34 / 25498 / 19107 | 66 / 11332 / 7490 | 68 / 5847 / 4793 | 0.749 / 0.661 / 0.820 | default |

("Default" section B = `1000 1008 1000 1008` per base, trailing u32 0.) All five: hardware version 400, PosMatrix a
plain 0.25 diagonal, bytes 0x116-0x18D zero, NegMatrix diagonal 0.26-0.34 with quadratic and cross terms
~1e-8..6e-5. Ours stands out: the largest Offsets (and Base 16 below Base 8, unique), the only written section-B word
(1014, which TLB uses: run 5's scan speed 5860 = trunc(5780 × 1014 / 1000) [V]), a Base-4 IR ratio off the 0.749
design value, and NegMatrix constants R 176 / G 457 above the others' 145-166 / 386-445 (B 650 in range). The Offset
spread (27-41 at Base 4, 54-82 at Base 8) is why the driver reads it from the EEPROM instead of hard-coding it. The
F-135 (2233) holds a full Base-16 entry although that model does not offer Base 16.

### 9.3 Registry mapping [C names, I for exact key paths]

The EEPROM values are loaded into the same in-memory configuration object that the registry
fills, overriding the registry for the fields in the table. The registry value names
(per resolution key `Scan\DpiBase4_35`, `DpiBase8_35`, `DpiBase16_35`, plus `\ColorKodak`, `\Test`,
`\Light`) are:

| Registry value | EEPROM source |
|---|---|
| `Offset`, `MotorSpeed`, `MotorSpeed_Ir` (`MotorSpeedPlus`, `MotorSpeedPlus_Ir` for the Plus) | Section A, per resolution |
| `MotorAdjust`, `MotorAdjust_Ir`, `MotorAdjustDrag`, `MotorAdjustDrag_Ir` | Section B, per resolution |
| `ScannerType`, hardware version, serial | Section A header |
| colour matrices | Section A matrices (stored in the `ColorKodak` config) |
| `StepperLens`, `StepperCCD`, `HeightToCcd`, `Height`, light `Gain/Offset/Current/DutyCycle`, fixed-pattern, `DetectWhite_G`, `DetectFilm_G` | Registry only |

After init the registry is not rewritten from the EEPROM; the EEPROM section values simply
replace the in-memory values on every start. The F-135 defaults (when PicM is found at
`0x24`) set the motor-speed defaults per resolution key (0x913, 0xD9D or 0xFF0 depending
on the resolution) and a motor-speed band; see `CiConfigDpi::bSetF135` (`10010430`).

### 9.4 How the run-time calibration is applied

The corrections that are not in the EEPROM are computed by the host at power-up and every
`DarkPointCorrectIntervalMinutes`, and also on request (`ForceCorrections`) **[C]**
(`bCalibrateFindCorrections` `10021590`, `bCalibrateBefore`, `bCalibrateAfter`):

1. Dark offset: with the lamp off, acquire lines at the current integration and set the three AFE
   offset registers (PicM `0x84` regs 5..7, sign-magnitude 9-bit) until the average dark level is on target
   (`bCalibrateFindDarkOffset`).
2. LED current and duty: acquire with the LEDs on, adjust the PicL `0x81` currents and `0x82`
   timings until the white level reaches target (`bCalibrateFindLedCurrent`,
   `bCalibrateFindLedDutyCycle`); the IR target is lower than visible (release note: 40000 counts).
3. Gain: AFE PGA registers 2..4 (6-bit).
4. Per-pixel fixed-pattern tables: a dark table and a bright table, plus an IR-lag table
   (`bCalibrateFixedPatternDark`, `...Bright`, `...IrLag`). These are held in memory and applied
   to each line in the scan-line path; they are not persisted (the `PFS%02d.bin` files are spill
   buffers for strips, host-stack §5).
5. Results go to the registry (light config) and to `Logs\Corrections_*.txt`, never to the EEPROM.

The classic per-pixel form is subtract dark, multiply by white/bright, applied in the
host; the exact arithmetic (fixed-point width and rounding) was not extracted for this
report **[I]**. **[Corrected, 2026-12-06]** Now extracted (`CiList::sub_100246d0`, MMX): per
sample `(raw −sat dark[p]) −sat leak[c]`, then `pmulhuw` with `bright[p] >> 2` (the 16.16 gain,
clamped to 0x3FFFF when computed, stored as a 16-bit multiplier), then a saturating clamp to
0x3FFF (add/subtract 0xC000). The corrected line is therefore **14-bit** (0..16383; open gate
about 16000) **[C]**.

### 9.5 Colour-negative path after the scan (F-135 line) **[C, TLB.dll 3.1.0.28]**

What turns the corrected 14-bit lines into colour output when a picture is loaded
(`CiPicture`, the call site at CiPicture.c:908-926, when the colour flag 0x10 is set):

1. **LUT** (`sub_10022a60`, dst = table[src], no shift): `CiConfigColorKodak` +0x40 for
   colour negative and B&W, +0x44 for positive, applied in place to the three planes. The
   default table is built by `sub_1000dfc0` (1000dfc0): entry 0 = 0x3FFF, entry i = truncate
   (−K × log10(i × 6.103888e-05)) = trunc(K × log10(16383 / i)) for i = 1..16383, with K =
   `CiConfigColorKodak` +0x20 = 0xDAC = **3500** from the constructor (x87 `fldlg2`/`fyl2x`,
   then `_ftol`). Higher value = denser negative; one density decade = 3500 counts. A client
   LUT file (`bLoadClientLut` 1000ec20) can replace the table.
2. **3×10 matrix** (`bReadMatrix_3x10_2` 1000d880; the arithmetic is in x87 code the
   decompiler drops, read from the disassembly 1000d936-1000da47): per pixel, with a, b, c =
   the R, G, B planes after the LUT, for output k = 0..2 (row k, ten f32 coefficients
   m0..m9): `m0·a + m1·b + m2·c + m3·a² + m4·b² + m5·c² + m6·ab + m7·ac + m8·bc + m9 + 0.5`,
   summed in that order (c², ab, ac, bc are rounded to f32 first), stored as f32, clamped to
   0..4095, truncated: a **12-bit** output, written back in place. The matrix is chosen by
   film colour (jump table at 1000dbd8): colour negative (1) and B&W (4, 8) use
   `CiConfigColorKodak` +0x50 = **NegMatrix0..29** (the EEPROM section A +0x26 matrix,
   §9.3); positive (2) uses +0xC8 (PosMatrix) and then calls the PakonIma `ColRev` kernel
   (+0x4C). Other film colours are rejected (`EC_InvalidParameter`).
3. Then Kodak's Ansel scene-balance stages and the ICC output profiles (`InputProfileFile` /
   `OutputProfileFile`); not decoded (proprietary), not reproduced by us.

TLB never calls PakonIma's ColNeg kernels (+0x44/+0x48) on this path; no 3×4 matrix is used.
Why the matrix looks as it does **[I, strong]**: the diagonal (~0.3) maps 3500 counts per
decade to ~1000-1190 12-bit counts per decade, and the constants (ours 176 / 457 / 650) are
close to the orange-mask densities that the scan's LED film-duty boost already removed
optically (capture-scan.md §9.1: D 0.144 / 0.4 / 0.715 × 3500 × diagonal ≈ 151 / 420 / 801).
So the film base is compensated once, optically, and the constants re-encode it for Ansel;
the 12-bit output is not yet a viewable positive.

Our `frames` and the GUI's plain rendering reproduce steps 1-2 exactly (with the tables we
have, without the leak term) and then apply our own display step, described in
docs/design/session.md §11.8.

---

## 10. Dangerous operations: exactly which code paths send them

All addresses are TLB. TLA and TLC contain the same routines at different addresses (and their
own PIC node addresses); the structure is the same except where §10.5 says.

### 10.1 PIC bootloader entry and flash

| Operation | Function (address) | Callers | Gate |
|---|---|---|---|
| Enter bootloader: WRITE cmd `0x0A` payload `00 55`, sleep 100 ms, COMMAND `0x01` (`0x0D` for node `0x24`), sleep 1000 ms, then COMMAND `0x00` to the bootloader node. Alternative form (mode 0): WRITE cmd `0x25` payload `{x, 0x55, 0xAA}`, sleep 1000 ms, COMMAND `0x00` | `CiFirmware::bPicToBootLoaderState` (`1001b9b0`) | **only** `CiFirmware::bUpdate` (`1001c3e0`) | `bUpdate` flashing branch |
| Erase and program: packets to the bootloader nodes (`addr + 2`, i.e. `0x42`, `0x46`, `0x22`, `0x26`), 16-byte rows | `bLoadPicLarge` (`1001bb10`), `bFirmwarePutProgramData` (`10008ee0`), `bFirmwareWritePacketNL` (`10008e30`) | only `bUpdate` | |
| Verify: read-back through bootloader nodes | `bVerifyPicLarge` (`1001bdf0`), `bFirmwareGetProgramWords8` (`100090f0`), `bFirmwareGetByteArrayNL` | only `bUpdate` | |
| Commit: WRITE cmd `0x0A` payload `{00, AA}` to the application node, version re-read | inside `bUpdate` | | |
| Resume after interruption | `bUpdate` with address 0 | `CiCmdComm::bInit2` | persisted retry record in config `+0x4D0/+0x4D4` (names `m_uiFirmwareLoadRetry`, `...Serial`) is non-zero, **[C]** names; it is zero on a clean machine |
| Automatic flash | `bUpdate(PicL/PicM, initControl & 2)` | `CiCmdComm::bInit2` | `INITIALIZE_FirmwareUpdate` (2) set by the client |

`bUpdate` flashes only when all hold **[C]**: the update flag is set; a file
`Config\Firmware\<NL|NM|PL|PM><hw>??.hex` is found (if `FindFirstFileW` fails, the function
returns success and does not touch the PIC); its version is newer than the PIC's
(`GetDevInfo`). The status LEDs are set to a "busy" colour (control value `0x0C`) during the flash.
Nothing else in TLB (no calibration, scan or track-test path) calls any of these functions
**[C]**: reverse call search over all 1761 decompiled functions.

Also forbidden because of how the stock code reaches them: the probe of `0x46`/`0x26` in
`bDrvFindPicControllers` is a COMMAND `0x00` to a bootloader address. It is read-only on the
device side but is the same packet the bootloader entry ends with. A new driver should not
send it.

### 10.2 Calibration EEPROM writes

| Function | Reached from | Writes |
|---|---|---|
| `bEEPromWrite` (`10016230`) (vendor `0xA4` select + `0xA2`/`0xA9` writes, 32 bytes per call) | `bEEPromWriteSection` only | any EEPROM area |
| `bWriteEEPromCalWiz` (`10016dd0`): section A, both copies | `CiTLAMain::PutCalibrateEEProm` (`1003fca0`), COM method `ICalibrationWizard.CalibrationPutEEProm` | `0x0000` and `0x0400` |
| `bWriteEEPromAdjust` (`10016f50`): section B, both copies | `PutCalibrateEEProm` (mode 1: unconditional write), `CiScanner::AdjustMotorSpeed` (`1002a5d0`, COM `IScanPictures.AdjustMotorSpeed`), the `CiCmdComm` destructor (§10.3) | `0x0800` and `0x0A00` |

`PutCalibrateEEProm` requires the calibration wizard to be active (`CalibrationEnable` with the
licence string, `CiConfigMain::sub_10012af0`). It never runs in a scan session.

### 10.3 The destructor write (new) [C structure, I for when it fires]

`CiCmdComm::Destructor` (`10009170`) calls `bWriteEEPromAdjust` in mode 0 before closing the
device. Mode 0 compares the in-memory motor adjust values with the section B image
(`sub_10016a10`) and returns without writing if they are equal. The call is guarded by:
the owner object exists and does not have flag `0x10` (meaning unknown); a counter in the
object is positive (**[I]**: at least one successful transaction); the device handle is open;
and the EEPROM read at init raised **no** blank/CRC warning (the `+0xC8` flags are zero). So in a healthy unit
whose values are unchanged, no write happens. A write is possible when the in-memory values
differ from the EEPROM: for example if an EEPROM value was outside 900..1100 and was clamped
on read, or if `ResetFactoryDefaults(FACTORY_RESET_MotorSpeed)` or `AdjustMotorSpeed` changed them. A
replacement driver should never write; if emulating the original's behaviour for diagnostics,
this path is the one that can write without any explicit user command.

### 10.4 DX pot and track-test writes

| Operation | Function | Reached from | Gate |
|---|---|---|---|
| PicL WRITE `0x94` (8 bytes): set DX sensor pots | `bDrvDxPutHardware` (`1000a8b0`) | `CiScanner::bFilmTrackTest` (`1002b620`) only | inside the track test, under a condition tied to the pot-adjust mode |
| PicL WRITE `0x96` (4 signed bytes): step pots | `bDrvDxChangePots` (`1000a950`, wrapper `1002a7e0`) | `bAdjustDxPots` (`1002ace0`) only | `bFilmTrackTest` with its argument non-zero (`IScanPictures.FilmTrackTest(bDxPotsAdjust)`) |
| PicL WRITE `0x97`=0xFF | in `bAdjustDxPots` | same | |
| PicL WRITE `0xD2` 0 before and 1 after the test | `CiTLAMain::FuncScanPictures` | the worker thread for scan control value `0x10` ("track test") | the same worker |

`FuncScanPictures` (`10035040`) starts the track test only when the client's scan control
equals `0x10`. The track test also drives the film at speed 0x960. Whether the pots are
volatile or stored in a PIC non-volatile memory is **[I]** unknown; treat as persistent.

### 10.5 Other write-capable items

- `ResetFactoryDefaults(control, resolution, film format)` (`10041d80`): **only changes the in-memory** adjust
  values (`MotorAdjust`, `MotorAdjust_Ir` to 1000, the two Drag values to 1008) when the MotorSpeed bit (2) is set; it does
  **not** write the EEPROM by itself, but sets up a later write by `AdjustMotorSpeed` or the destructor (§10.3). **[C]**
- `CalibrationFocus`, `CalibrationStepperTest`, `bExerciseSteppers`: PicF (`0x28`) commands `0x87`, `0x88`, `0x8A`, `0x8B` (stepper moves) and PicM motion. Only with the focus fixture (FX2 PA2 = 1). No EEPROM or flash writes.
- `bWriteEEPromAdjust`, `bWriteEEPromCalWiz` in TLA/TLC: use the older single-area routines `bWriteEEProm` / `bReadEEPromData`; same vendor requests. TLA/TLC also have `bReadPicEEPromByte` (read), TLC has pressure-roller and guide commands. None of these were examined for writes beyond the call structure.
- **FX2 boot EEPROM (dev 1, the "personality")** and `0xA0` RAM download are outside TLx: only `FirmwareLoaderCom` and the kernel driver loader write them.
- The size probe that writes and restores offset `0x1FFF` exists only in `FirmwareLoaderCom`.

### 10.6 Safe set (what the stock stack does without any of the above)

Open, FX2 `0x85`/`0x8F`, PicL/PicM presence probes at `0x40/0x44` (and `0x24/0x20`), EEPROM
reads, reg-word and DevInfo reads, lamp, FPGA, AFE, motor, DX start/stop, ring reads. These
are what a new driver can reproduce.

---

## 11. Differences to expect for TLA and TLC (not verified in depth)

- Node addresses differ (§1). TLA and TLC address five PICs plus the FX2, with commands
  such as `0x80/0x81/0x82/0x85/0x87/0x88/0x8A/0x8B/0x98/0x9A/0xE4/0xE5/0xEA/0xEB/0xEE/0xEF` on
  the main board node (`0xF4` / `0x34`), `0x90..0x98` on the transport nodes (`0xFA`/`0x3C`,
  `0xF6`, `0xFE`), and for TLC node `0x38` a block of `0x80`..`0x95` commands (lamp and CCD).
- They issue extra PIC commands `0x98` / `0x9A` (value `0xC`) to the main node when the PIC
  firmware version is above 13.
- They have no FX2 `0x8F` and no PicF.
- The PIC bootloader address convention (`addr + 2`) was confirmed for TLB only.

---

## 12. Corrections and additions to host-stack.md (merge items)

1. §3.3 PicL table: add cmd `0xD2` (WRITE 1 byte, 0 then 1 around the track test, sent from
   `FuncScanPictures`), and note PicL `0x97`=0xFF in `bAdjustDxPots`.
2. §3.3 AFE: registers 0 and 1 are written by `bDrvInitCcd` (`0x78`, `0x80`).
3. §3.2: "TLB defaults to Plus (1351); `bSetF135` switches to 1350" instead of detecting a Plus.
4. §11.3 says the EEPROM is not written during init or scanning. The destructor path (§10.3)
   is conditional, but it exists; the statement should read "only if the in-memory motor
   adjust values differ from the EEPROM".
5. §6 / §7 section B layout and the section A field layout are in §9.2 above.
6. The model-detect and node tables for TLA and TLC (§1) were not in host-stack.md.
