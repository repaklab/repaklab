# Command session: stage 1 read-only probe, stage 2 minimal init (§6), stage 3 lamp and poll loop (§7), stage 4 dark read (§8), stage 5 dark calibration (§9), stage 6 LED calibration (§10)

Scope: the first traffic our driver sends to a scanner whose FX2 runs Pakon7 (`0F05:F135`):
how one command ("PPB") transaction travels from TLB.dll through `F135usb2.sys` to the FX2
and on to the PICs, and a probe made only of reads that TLB itself sends. Implementation:
`crates/repak-lab/src/session.rs`, command `repak-lab-cli probe [--dry-run]`.

**[Added 2026-12-05]** Captures of the original software now exist: `docs/re/capture-xp.md` (init sequence as sent,
diff against ours in its §3: PicM 0x97 = 1, FX2 0x8F = 0, PicL 0xD0/0xD1 are sent by TLB on every start; the `0x82`
period is 982, not 2455). The text below predates them. There was no USB capture of the original software. Every packet
below is taken from the decompiled TLB.dll and checked against the Pakon7 firmware source;
addresses are TLB virtual addresses (base `0x10000000`), `F135usb2.sys` addresses (base
`0x10000`) and 8051 code addresses. Tags: **[C]** read from code, **[I]** inferred.

---

## 1. One transaction, layer by layer

| Layer | What happens | Evidence |
|---|---|---|
| TLB | Builds the packet; `DeviceIoControl(0x222090 PPB_TRANSACT)` with input `pkt[1] + 2` bytes and a 0x40-byte output buffer, overlapped; waits 2000 ms on the event; on timeout or failure it closes the device handle and fails. All transactions are serialised by one critical section. | `bDrvPacketExecuteNL` 10008530 [C] |
| TLB | Reply check: type 1 or 3 must equal the request's type, type 7 is accepted for any request, anything else is `EC_DRV_InvalidPacketType` (0x3EC). The address byte is not checked. | same [C] |
| F135usb2 | PPB_TRANSACT = a bulk OUT URB on pipe 0 (EP 0x01) with the input bytes, then a bulk IN URB on pipe 1 (EP 0x81), length = output size, short transfer OK. A failed OUT returns before the IN. Each URB waits at most 32 s, then the pipe is aborted. No pipe reset or CLEAR_FEATURE on the command pipes. | drivers.md §4.4 [C] |
| FX2 receive | EP1 OUT ISR (359F): the message must arrive in one USB packet; `len = msg[1]` must be 1..33 and the total `len + 2` ≤ 35, otherwise framing error 5, which stalls EP1 for good. | fx2-firmware.md §5.1 [C] |
| FX2 engine | Address byte `0x10`: executed by the FX2 itself (3800 → 2C84). Any other address: relayed over I2C (3000) as type 1 query, 2 write, 3 one-byte read, 4 header-0 write. | fx2-firmware.md §5.2, §5.3 [C] |
| FX2 reply | One EP1 IN packet `[type][len][addr][status or code][data…]`, `len + 2` bytes. **EP1 OUT is re-armed only after the reply has gone**, so the host must read every reply before sending the next packet. | 2F01, 2FCF [C] |

### 1.1 Request packets (host-stack §3.1)

| Type | Bytes | FX2 action for a PIC address | FX2 action for 0x10 |
|---|---|---|---|
| 1 READ | `01 03 addr count cmd` | I2C write `[count|0x80, cmd, CK]` ("reply wanted"), short wait, I2C read `count + 2` bytes `[H', data…, CK']`, checksum verified (status 3 on mismatch) | run local opcode `cmd` with `N = count`, return `N` output bytes |
| 2 WRITE | `02 (n+3) addr n cmd data…` | I2C write `[n, cmd, data…, CK]` | run local opcode |
| 3 STATUS | `03 01 addr` | I2C read of one byte, nothing written | no execution; return the FX2 STATUS byte |
| 4 COMMAND | `04 03 addr 00 cmd` | I2C write `[0x00, cmd, CK]` | run local opcode |

### 1.2 Replies

| Reply | Meaning |
|---|---|
| `07 02 addr code` | FX2 host ack/nak. 0 OK, 1 NoAck (node did not acknowledge its I2C address), 2 format, 3 checksum, 4 endpoint format, 5 endpoint length, 6 endpoint timeout, 7 algorithm, 8 OK (engine reset), 9 bus. Every type 2 and 4 request gets this reply. |
| `01 (N+2) addr S data[N]` | READ answered. For a PIC, `S` is the header byte of the PIC's reply frame; for 0x10 it is the FX2 STATUS byte. |
| `03 02 addr S` | STATUS of a PIC: the byte read. |
| `03 (n+2) 10 S AA…` | STATUS of the FX2. `n` is the `N` of the previous local command (quirk: 38A2 takes the length from the old command buffer), the filler is `0xAA` (memset at 386B). Right after the firmware starts, `n = 0` (3E5A clears the buffer). [C] |

Status bits `S` as TLB treats them (`bDrvPacketHandleErrorNL` 100087a0) [C]: bit0 busy, bit2
command error (ignored for 0x10), bit4 communication error, bit5 command error; the STATUS poll
(`bDrvGetPpbDeviceReadyNL` 100092f0) collects mask 0x36. In a PIC's READ reply bit7 means
"interrupt pending" (`bDrvGetPpbInterruptStatus` 1000bdd0 acknowledges through reg 6 when it is
set). FX2 STATUS byte [C, firmware 381F/3840/2EFD/38F5]: bit0 command executing (cleared before the
reply), bit1 and bit6 events (only on board type 2; this firmware sets type 3 at 3CD4), bit3 the
last local command was a READ, bit5 unknown opcode, bit7 PA0 low (a PIC interrupt is pending).

### 1.3 TLB's retry rules (reference; the probe does not retry)

| Situation | TLB | Where |
|---|---|---|
| READ answered busy (bit0) | poll STATUS of the node (≤ 44 polls, the n-th poll waits n ms), then re-send the READ with `cmd = 0x07` ("fetch result"), up to 3 times | `bDrvGetByteArrayNL` 10009410, `bDrvGetRegisterWord` 1000a0c0, delay `sub_10022f70` |
| Checksum (3), endpoint timeout (6), bus (9), comm error (bit4) | retried, at most 3 sends in total, then reported | `bDrvPacketHandleErrorNL` |
| NoAck (1), format (2), endpoint format/length (4/5), algorithm (7), bit5 | reported at once | same |
| FX2 version READ with status bit5 | sends FX2 COMMAND 0x85 and takes version 100 | `bDrvGetRegisterWord` |
| WRITE / COMMAND | The reply is always the type-7 host code: 0 or 8 OK; 3, 6, 9 re-sent (at most 3 sends); 1, 2, 4, 5, 7 fail. After an OK, a PIC (not 0x10) is STATUS-polled until bit0 clears (≤ 44 polls, the n-th followed by n ms while busy); the polls OR their status bits `& 0x36` into one byte, which then goes through the same host-code switch: 0 OK, 6 (bits 1+2) re-sends the write, anything else fails the write. No polls for cmds 0x01, 0x0D, 0x25. **Correction (session-init):** the earlier "re-sent while busy" was wrong; a write reply never carries a busy bit [C] | `bDrvWritePacketNL` 100095a0, `bDrvGetPpbDeviceReadyNL` 100092f0 |
| Ping | sent twice at most; found only on `07 02 addr 00` | `bDrvFindPicController` 10008ba0 |

### 1.4 How our executor maps this

- nusb on interface 0 (the only interface; alt 0 holds EP 0x01, 0x81, 0x86). WinUSB configures
  configuration 1 itself, which is what `F135usb2`'s SELECT_CONFIGURATION does.
- OUT: exactly the packet bytes, one transfer. IN: one transfer of the endpoint's max packet size
  (nusb requires whole packets; 512 at high speed). The FX2 sends one short packet (≤ 35 bytes),
  so the transfer ends there; only the first 0x40 bytes are used, as TLB's buffer would.
- Each transfer has TLB's 2000 ms timeout. On timeout the transfer is cancelled, the
  cancellation is awaited for at most 3 s, and the probe stops.
- A STALL on EP1 is reported as fatal: the firmware's message engine cannot leave that state
  (fx2-firmware.md §5.1); power-cycle and reload the firmware. No CLEAR_FEATURE is sent (the
  original never sends one either, and it would not help).
- No retries, apart from the ping's two attempts. Busy, an error bit or an unexpected host code
  stops the probe with the raw reply printed.
- The reply's address byte must match the request's (TLB does not check it; a mismatch would mean
  the channel is out of step, so we stop).

---

## 2. The probe

In order. `L`/`M` are PicL/PicM: `0x40`/`0x44` on the F-135 Plus, `0x20`/`0x24` on the F-135.

| # | Bytes | Request | TLB source | Why it is read-only | Expected answer |
|---|---|---|---|---|---|
| 1 | `03 01 10` | FX2 host status | `bDrvGetPpbHostStatusByte` 10008d70, from the poll thread `uiDriverPollPPB` 1002eb70 | Type 3 to 0x10 skips command execution entirely: 3800 branches to 3811/386B/38A2 and only copies STATUS into the reply [C] | `03 02 10 S`, S = 0x00 (0x80 if a PIC holds its interrupt line) |
| 2 | `01 03 10 02 03` | FX2 firmware version, reg-word 3 | `bDrvGetRegisterWord` 1000a0c0, from `CiCmdComm::bInit2` 1000b100 | Local opcode 0x03 with N = 2 (2D7C → 2D9C) copies `[0x0F, board type]` into the output buffer; the only other effect is STATUS bit3 [C] | `01 04 10 08 0F 03`: word 0x030F, which TLB stores as major 3, minor 0x0F and logs as `USB 0x03,0x0f` [C for Pakon7 F135Driver; the fx35install build has the same tables, fx2-firmware.md §8] |
| 3 | `04 03 44 00 00` (at most twice), then only if both were NoAck `04 03 24 00 00` (at most twice) | PicM presence: command 0x00 | `bDrvFindPicController` 10008ba0 via `bDrvFindPicControllers` 1000afd0 | FX2 side: an I2C write of `[00, 00, CK]` [C]. PIC side: command 0x00 is the stock discovery ping, sent at every init and by `bUpdate` (CiFirmware 1001c3e0), and is the "no-op" of the generic table [I: no PIC firmware analysed]. Unlike TLB we never ping 0x46/0x26 (bootloader addresses, host-stack §3.2) | `07 02 44 00` present (F-135 Plus); `07 02 44 01` NoAck |
| 4 | `03 01 M` | PicM status byte | `bDrvGetPpbDeviceReadyNL` 100092f0 (after every PicM write) | Relay type 3 is a bare one-byte I2C read; nothing is written to the PIC [C, 3199] | `03 02 M S`, S without bit0 |
| 5 | `03 01 L` | PicL status byte; also the PicL presence check (TLB never pings PicL) | same | same | `03 02 L S`; `07 02 L 01` would mean PicL absent (the probe stops) |
| 6 | `01 03 M 01 02` | PicM interrupt status, reg 2 | `bDrvGetPpbInterruptStatus` 1000bdd0 | A query frame (flag 0x80). TLB clears interrupts with a separate write to reg 6, so the read itself does not acknowledge [I] | `01 03 M H d`: d = interrupt bits, H bit7 = pending |
| 7 | `01 03 L 01 02` | PicL interrupt status, reg 2 | same | same | same |
| ~~8~~ | ~~`01 03 M 01 EF`~~ | PicM motor state: **removed** after the hardware run (§5) | `CiScanner::bInit3` 1002e910, motor self-test only | Before TLB's init writes the PIC answers busy + command error | — |
| 9 | `01 03 L 01 83` | PicL lamp status | `bDrvGetHardwareStatusLamp` 1000b890 | Query, read by the poll thread throughout a session [C usage, I effect] | bits as host-stack §3.3 (bit0, 5, 6 raise callbacks; 1, 3 temperature loop) |
| 10 | `01 03 L 02 84` | PicL temperature setpoint | same | same | LE u16, 1/16 degC; before init has written the thresholds, its value is whatever the PIC holds |
| 11 | `01 03 L 04 88` | PicL temperatures | same | same | two LE u16 in 1/16 degC: light board, mainboard; should read near room temperature on a cold scanner |
| 12 | `03 01 10` | FX2 host status again | as #1 | as #1 | `03 04 10 S AA AA` (length from #2's N, see §1.2); S bit3 set from #2 |

The allow-list in `session.rs` is exactly these packets for both address sets (`allowed()`), and a
`Packet` cannot be built outside the module, so the `Channel` trait cannot be asked to send
anything else.

### 2.1 Left out, and why

| Packet | TLB use | Reason |
|---|---|---|
| FX2 COMMAND 0x85 `04 03 10 00 85` | First packet of `bInit2` | A write (clears the FX2 STATUS byte). Harmless and known, but not needed to read anything; the probe reports the STATUS as it is |
| FX2 WRITE 0x8F `02 04 10 01 8F 00` | `bInit2`, focus-board pin | A write that drives pin PA2; its wiring is unknown |
| Pings of `0x46` / `0x26` | `bDrvFindPicControllers` | Bootloader addresses (host-stack §7 F2) |
| DevInfo: WRITE `02 04 addr 01 03 01`, then READ `01 03 addr 0C 07` | `bDrvGetDevInfo` 1000a370, from `bUpdate` on every init | The version read is only defined after a WRITE of cmd 0x03. By analogy with the FX2's own opcodes 0x03 (sub-op 1 = 12-byte info block) and 0x07 (return the pending output) it only selects what the PIC returns [I], but the PIC firmware is not analysed. First candidate for stage 2 |
| READ with cmd 0x07 (fetch result) | the busy path of every READ | Only meaningful after a busy answer; the probe stops instead |
| WRITE reg 6 `{0, mask}` | interrupt acknowledge in the poll thread | A write |
| READ PicL 0x90 (DX event buffer, 30 bytes) | poll thread | Probably consumes the PIC's DX event queue [I]; not a pure read |
| PicL 0x93 (DX hardware get) | track test only | Part of the DX-pot path whose writes (0x94/0x96/0x97) are unresolved |

---

## 3. What comes after the probe in TLB's init

Order of TLB's init after the packets the probe already covers, for the main session and the user
to choose the next stage. "Read" = reads only; "write" = changes PIC/FX2 state with a known
effect; "unknown" = effect not established.

| # | TLB step | Packets | Kind | Notes |
|---|---|---|---|---|
| 1 | `CiCmdComm::bInit2` 1000b100 | FX2 COMMAND 0x85 | write (FX2 RAM only) | Clears STATUS; known, no hardware effect |
| 2 | same | FX2 WRITE 0x8F = 0 | write | FX2 pin PA2 to its idle level (fx35install build) or 0 (F135Driver build); what PA2 drives is [I] (focus-board enable) |
| 3 | `bDrvFindPicControllers` 1000afd0 | pings 0x44 / (0x46) / 0x24 / (0x26) | read (ping) | In the probe, without the bootloader addresses |
| 4 | `bReadEEPromToRegistry` 10016a90 | vendor A4 + A9 IN | read | Done by `eeprom-backup` |
| 5 | `bDrvGetRegisterWord(0x10, 3)` | FX2 version | read | In the probe |
| 6 | `CiFirmware::bUpdate(0, 1)` 1001c3e0 | resume of an interrupted PIC flash | forbidden | Only acts if the persisted retry record is non-zero; our driver never does this |
| 7 | `bUpdate(PicL, 0)`, `bUpdate(PicM, 0)` | `bDrvGetDevInfo`: WRITE `02 04 L 01 03 01` + STATUS polls + READ `01 03 L 0C 07`; same for M | unknown (write-then-read) | Firmware/hardware version of each PIC (`[1]` fw, `[2]` hw). With the update flag clear `bUpdate` returns right after this [C, 1001c5da]. Stage-2 candidate |
| 8 | `CiScanner::bInit2` 10028d30 → `bDrvResetFifos` 1000a730 | FX2 WRITE 0x84 = 2; PicL COMMAND 0x8A | write | FX2: abort GPIF, reset FIFOs, re-arm EP6 [C]. PicL 0x8A is **not** a FIFO reset: it re-sends the lamp pot values and control word to the light board, so it moves hardware (pic-firmware.md) [C] |
| 9 | `bDrvInitLampTemperatures` 1002d190 | PicL WRITE 0x8F, 0x8C, 0x8B, 0x8D (4 bytes each), optional 0x8E, then 0xD0 = 0, 0xD1 = 1 | write | Thermal warning/fault thresholds and TEC mode; whether the PIC keeps them across power-off is unknown |
| 10 | `CiScanner::bInit3` 1002e910 → `bDrvInitCcd` 1002d5c0 | PicL WRITE 0x87 = 0 (word) | unknown | Meaning of 0x87 unknown |
| 11 | same | LampOn with all-off values (PicL 0x81, 0x82, 0x80), LampOff (0x80 = 0) | write (lamp) | Switches the LED enable; with zero currents |
| 12 | same | PicL 0x89 = 0; PicM 0x82 FPGA window (height 2000, offset 0x3E, integration 0xFFD), regs 1/2/3 = 0, reg 0x0A = 0x400; PicM 0x84 AFE reg 0 = 0x78, reg 1 = 0x80 | write | CCD timing and AFE set-up; FPGA regs 1/2/3/0x0A meaning unknown |
| 13 | `bInit3` | PicM COMMAND 0xA2 | write (motor stop) | Stops the film drive |
| 14 | `bInit3`, only with `INITIALIZE_MotorSelfTest` | READ 0xEF, motor run 0xA5 + 0xA0, READ 0xEF, 0xA2 | motion | Moves the film drive; off in a normal start |
| 15 | `bResetAllPicErrors` 1002a690 → poll thread 1002eb70 | FX2 STATUS; READ reg 2 of PicL/PicM; WRITE reg 6 `{0, mask}`; READ PicL 0x90, 0x83, 0x84, 0x88 | write (acknowledge) + reads | The acknowledge is the first write a status monitor needs |
| 16 | `bDrvSetLed` 1000c1f0 | PicM FPGA reg 9 | write (front LEDs) | Only if the LED option is enabled |

Verdicts from the PIC firmware disassembly (docs/re/pic-firmware.md §5): **safe** — DevInfo (the 0x03 write only
selects the reply block), lamp thermal limits 0x8F/0x8B/0x8C/0x8D (RAM only), PicL 0x87 = 0 (lamp control word),
PicM motor stop 0xA2, reg 6 acknowledge (clears RAM flags only). **Moves hardware, wait until lamp state is
understood** — PicL 0x8A, lamp on/off 0x80-0x82, PicM FPGA 0x82 / AFE 0x84 set-up. **Unknown** — PicL 0xD0, 0xD1.
The PicM 0xEF busy reply was a read that arrived before the command's delay loop finished, not an init dependency.

Never: PIC bootloader entry and flashing, PIC data-EEPROM writes (host-stack §7 F9), EEPROM writes, the track test with its DX-pot writes
(PicL 0x94/0x96/0x97, 0xD2), PknInit. **[Corrected, capture-xp.md §3]** PicM 0x97 was listed here as "written only
after a PIC flash"; TLB sends `02 04 44 01 97 01` on every process start (`bUpdate` 1001c49b), and in NM0506 it only sets
RAM flag 0x2B.3 (enables the front-panel LED command 0x98). It is not the PicL 0x97 EEPROM write.

---

## 4. Open questions

All three are answered by the PIC firmware disassembly (pic-firmware.md); kept for the record.

1. ~~The PIC side of everything above is inferred.~~ Command 0x00, the register reads and the DevInfo pair are
   confirmed from the images (pic-firmware.md §3) and on hardware (§5, §6.6).
2. ~~Whether a PIC answers its first READ busy.~~ A READ that hits a busy PIC gets header bit 5 and stale bytes
   (pic-firmware.md §2). On hardware only `0xEF` did so (§5); it is no longer in the probe.
3. ~~Whether the PIC header byte `H'` uses the same bits for every register.~~ Yes: one header byte, filled in the
   interrupt routine, for every reply (pic-firmware.md §2).

---

## 5. Hardware result (2026-12-05, F-135 Plus, Pakon7 loaded by our loader, Windows 11, WinUSB)

First run: requests 1–7 answered; PicM `0xEF` answered `01 03 44 29 81` (status 0x29 = busy + command
error), so the probe stopped. `0xEF` belongs to the motor self-test, which TLB runs only after its
init writes, so it was removed from the probe. Second run, complete:

| Request | Reply | Meaning |
|---|---|---|
| FX2 status | `03 04 10 88 AA AA` (first run, fresh firmware: `03 02 10 80`) | bit7: a PIC holds its interrupt line; length quirk of §1.2 confirmed |
| FX2 version | `01 04 10 88 0F 03` | firmware word 0x030F, as predicted |
| PicM ping 0x44 | `07 02 44 00` | present: **F-135 Plus** addressing |
| PicM status | `03 02 44 00` | idle |
| PicL status | `03 02 40 88` | interrupt pending |
| PicM reg 2 | `01 03 44 08 00` | no interrupt bits |
| PicL reg 2 | `01 03 40 88 22` | interrupt bits 0x22 pending (not acknowledged: that is a write) |
| PicL 0x83 | `01 03 40 88 12` | lamp status 0x12 (bit1 temperature loop) |
| PicL 0x84 | `01 04 40 88 80 02` | setpoint 0x0280 = 40.00 degC |
| PicL 0x88 | `01 06 40 88 82 02 09 02` | light board 40.12 degC, mainboard 32.56 degC |

The command path (EP1 OUT/IN through WinUSB, FX2 relay over I2C to both PICs) works as described in §1,
and every reply had the predicted shape. The PicL holds its light board at its 40 degC setpoint with
no host init at all.

---

## 6. Stage 2: minimal init

Implementation: `crates/repak-lab/src/session/init.rs`, command `repak-lab-cli init [--dry-run]`. Only the steps
the PIC firmware disassembly classes as safe (pic-firmware.md §5, §3 verdicts above), in TLB's order, then the
stage-1 probe again. Run on hardware: §6.6.

### 6.1 Sequence (F-135 Plus addresses; the F-135 uses 0x20/0x24)

| # | Bytes | Request | TLB source | PIC/FX2-side evidence | Expected answer |
|---|---|---|---|---|---|
| 1 | `04 03 10 00 85` | FX2 clear STATUS | `CiCmdComm::bInit2` 1000b100, first packet (`bDrvPutCommand` 10009a40) | Pakon7 opcode 0x85 (2E63): STATUS = 0, nothing else (fx2-firmware.md §5.3) [C] | `07 02 10 00`; no STATUS polls for 0x10 (`bDrvGetPpbDeviceReadyNL` returns at once) |
| 2 | `04 03 44 00 00` (0x24 fallback as in the probe) | PicM presence | `bDrvFindPicControllers` 1000afd0 (TLB's next step after the FX2 0x8F write we leave out) | command 0x00 = echo (pic-firmware.md §3.1) [C] | `07 02 44 00` |
| 3 | `02 04 40 01 03 01`, STATUS polls, `01 03 40 0C 07` | PicL DevInfo | `bDrvGetDevInfo` 1000a370 from `CiFirmware::bUpdate` 1001c3e0 (PicL first, then PicM; update flag clear) | 0x03 data 1 copies a 12-byte RAM block into the reply buffer (NL 0x3914); a read request for 0x07 is answered in the ISR and never goes busy [C] | `07 02 40 00`; polls end with bit0 clear; `01 0E 40 H` + 12 bytes |
| 4 | same with `44` | PicM DevInfo | same | NM 0x1D64 [C] | same |
| 5 | `02 07 40 04 8F E8 FF 18 00` | lamp warning limits `{-WarningLow, WarningHigh}` | `CiScanner::bDrvInitLampTemperatures` 1002d190 (called from `CiScanner::bInit2` after `bDrvResetFifos`) | NL 0x4060-0x4196: RAM 0xA3-0xB2 only, no EEPROM [C] | `07 02 40 00`, polls |
| 6 | `02 07 40 04 8C E0 FF 20 00` | lamp fault limits `{-FaultLow, FaultHigh}` | same | same | same |
| 7 | `02 07 40 04 8B F0 00 20 03` | mainboard warning limits `{WarningLow, WarningHigh}` | same | same | same |
| 8 | `02 07 40 04 8D A0 00 70 03` | mainboard fault limits `{FaultLow, FaultHigh}` | same | same | same |
| 9 | `02 05 40 02 87 00 00` | lamp control word = 0 | `CiScanner::bDrvInitCcd` 1002d5c0 (`bDrvPutRegisterWord`), from `CiScanner::bInit3` 1002e910 | NL 0x3E68: word to RAM 0x8C/0x8D, main loop sends it to the light board; 0 = all enables off [C] | `07 02 40 00`, polls |
| 10 | `04 03 44 00 A2` | motor stop | `bDriveMotorStop` 1000a440 (`bDrvPutCommandAlt`), from `bInit3` | NM 0x15D4: run flag off, PORTD.0 high, step-timer interrupt off [C] | `07 02 44 00`, polls |
| 11 | `03 01 10`, `01 03 40 01 02`, then only if the reply's header has bit7 and flags `f` ≠ 0: `02 05 40 02 06 00 f` + polls | PicL interrupt acknowledge | `bResetAllPicErrors` 1002a690 wakes the poll thread `uiDriverPollPPB` 1002eb70, which runs `bDrvGetPpbInterruptStatus` 1000bdd0 forced: FX2 status, reg 2, and on header bit7 `bDrvPutRegister(addr, 6, {0, f})` | reg 2 only reads the flag byte; `{0, mask}` to 6 clears those bits and releases the line (NL 0x39C2) [C] | e.g. hardware §5: `01 03 40 88 22` → `02 05 40 02 06 00 22` |
| 12 | same for `44` | PicM interrupt acknowledge | same (PicL before PicM, TLB's address table) | NM 0x1E12 [C] | §5: `01 03 44 08 00` → nothing sent |
| 13 | the stage-1 probe (§2) | clean state | — | — | FX2 STATUS 0 (or bit7 if a PIC raised a new interrupt), PicL reg 2 = 0 |

Write handling follows `bDrvWritePacketNL` (§1.3) without its resends: the host code must be 0 (8 is not
accepted either), then up to 44 STATUS polls with TLB's waits; any of bits 0x36 seen during the polls, or still
busy after 44, stops the init. Every transfer has the 2000 ms timeout.

### 6.2 Where the limit values come from

`bDrvInitLampTemperatures` reads ten fields of the `CiConfigTest` object at `g_pConfig + 0x15A0` (loaded by
`sub_10010cc0`, called from CiTLAMain): `+0xB4` UseTemperatureSetpoints, `+0xB8` LampTempFaultLow, `+0xBC`
LampTempWarningLow, `+0xC0` LampTempWorking, `+0xC4` LampTempWarningHigh, `+0xC8` LampTempFaultHigh, `+0xCC..+0xD8`
MotherBoardTemp FaultLow / WarningLow / WarningHigh / FaultHigh [C]. The registry values are read **only if
UseTemperatureSetpoints is non-zero**; its default is 0 and nothing in the install sets these names (they occur only
inside TLB.dll on the ISO), so TLB sends the constructor defaults (`sub_10010b60`) [C]:

| Field | Default | degC (1/16) | Sent in |
|---|---|---|---|
| LampTempFaultLow / FaultHigh | 0x20 / 0x20 | 2.0 below / above the setpoint | 0x8C (low negated) |
| LampTempWarningLow / WarningHigh | 0x18 / 0x18 | 1.5 below / above | 0x8F (low negated) |
| LampTempWorking | 0x280 | 40.0 | 0x8E, sent only if UseTemperatureSetpoints ≠ 0: **not sent by TLB by default**, and left out here. Matches the 0x0280 setpoint the PicL reported on hardware (§5) |
| MotherBoardTempFaultLow / FaultHigh | 0xA0 / 0x370 | 10.0 / 55.0 absolute | 0x8D |
| MotherBoardTempWarningLow / WarningHigh | 0xF0 / 0x320 | 15.0 / 50.0 absolute | 0x8B |

The values are not model-dependent. The registry clamps (applied only when the registry is used) accept all of
these defaults unchanged.

### 6.3 DevInfo block (from the images)

12 bytes [C, NL 0x65D6/0x33C0, NM 0x2C28/0x1A1A]: `[0]` board id (0x0F PicL, 0x10 PicM), `[1]` firmware version,
`[2]` hardware version, `[3]`, `[4]` 0, `[5..]` a NUL-terminated string that the image initialises to `"12345"`
(whether anything changes it was not checked), last byte 0. NL050A gives `0F 0A 05 00 00 31 32 33 34 35 00 00`,
NM0506 `10 06 05 00 00 31 32 33 34 35 00 00`. TLB uses `[1]` and `[2]` (`bUpdate` stores them per PIC and picks the
`NL`/`NM<hw><fw>.HEX` file name from them).

### 6.4 Deliberately different from TLB

PicL 0xD0 = 0 and 0xD1 = 1 are NOT left out: init sends them right after the limits, as TLB does. Their meaning is now
known (pic-firmware.md §9): 0xD0 sets or clears the PIC's mode flag that raises interrupt flag 0x40 on every regulation
tick, 0xD1 sets or clears "the PIC switches the lamp off itself on a thermal fault". TLB's values (0 and 1) equal the
power-up defaults, so the writes only make the state explicit.

- No resends, no 0x07 fetch-retry: busy or an error stops the init and prints the reply.
- Left out between TLB's steps: FX2 WRITE 0x8F (PA2), FX2 0x84 + PicL 0x8A (`bDrvResetFifos`), LampOn/LampOff (0x81/0x82/0x80), PicL 0x89, PicM FPGA 0x82
  and AFE 0x84, the motor self-test (0xEF/0xA5/0xA0), PicL 0x90 (DX queue pop, part of TLB's forced interrupt poll),
  the lamp reads of that poll (the probe repeats them), and FX2 version (the probe repeats it).
- TLB acknowledges a pending interrupt (header bit7) with mask 0xFF when the flag byte reads 0; we only send masks
  that are non-zero subsets of the bits just read, so that case is reported and nothing is sent.

### 6.5 Allow-list

`init::allowed()` = the probe's packets + FX2 0x85 + the ten fixed packets per model; the STATUS polls are probe
packets. The reg-6 acknowledge is the only data-dependent packet and only `init::ack_request` can build it (PicL or
PicM application address, mask ≠ 0, mask ⊆ bits read). A `const` assertion fails the build if any fixed WRITE/COMMAND
uses a command byte of `FORBIDDEN_CMDS` (0x01, 0x0A, 0x0D, 0x10, 0x25, 0x92, 0x94, 0x96, 0x97, 0xD2, 0xDC, 0xDE,
0xDF) or any packet goes to a bootloader address (0x22, 0x26, 0x42, 0x46, 0x2A, 0x3A); checked by temporarily
changing the motor stop to 0x0D, which stopped the build (`E0080`).

### 6.6 Hardware result (2026-12-05, F-135 Plus)

Every write answered `07 02 addr 00`; every STATUS poll was clear on the first try (bit0 never set).
- DevInfo: PicL `0F 0A 05 00 00 "12345"` (fw 0x0A, hw 0x05), PicM `10 06 05 00 00 "12345"` (fw 0x06, hw 0x05):
  exactly the nl050A / nm0506 images predicted in §6.3, so the disassembled images are the ones in this unit.
- PicL reg 2 read `0x22` → acknowledged with `02 05 40 02 06 00 22`; afterwards PicL status 0x00, FX2 status 0x00,
  reg 2 = 0 on both PICs.
- Right after the init the lamp status read 0x10 (bit1 clear); a probe a few seconds later read 0x12 again with the
  light board at 40.12 degC and the setpoint unchanged at 40.00 degC, so 0x87 = 0 did not stop the temperature loop;
  bit1 toggles as the loop runs [I]. PicL raised its interrupt line again shortly afterwards (header bit7): a
  session needs TLB's continuous poll-and-acknowledge loop.

---

## 7. Stage 3: non-motion set-up, lamp, poll loop

Implementation: `crates/repak-lab/src/session/lamp.rs`, command `repak-lab-cli lamp-test [--seconds N] [--dry-run]`
(N = 1..120, default 20). It runs the stage-2 init (§6, with its probe), the set-up below, the lamp on, the poll
loop for N seconds, the lamp off (always, also after an error or an early stop) and the stage-1 probe. No film motion.
Run on hardware: §7.7.

### 7.1 Sequence (F-135 Plus addresses; the F-135 uses 0x20/0x24)

Every write is handled as in stage 2 (§6.1: host ack 0 required, then STATUS polls for a PIC).

| # | Bytes | Request | TLB source | PIC/FX2-side evidence | What physically happens | Expected answer |
|---|---|---|---|---|---|---|
| 1 | `02 04 10 01 84 02` | FX2 re-arm capture | `CiCmdComm::bDrvResetFifos` 1000a730 (`bDrvPutRegisterByteAlt`), from `CiScanner::bInit2` | Pakon7 opcode 0x84 (2E38 → 36BD): GPIF abort, all FIFOs reset, endless GPIF→EP6 read re-armed, STATUS bits 1/6 cleared; the data byte is ignored (fx2-firmware.md §5.3, §6) [C] | The FX2 image path restarts; it is already armed since boot (3CEC), so nothing visible | `07 02 10 00`, no polls (FX2) |
| 2 | `04 03 40 00 8A` | PicL re-apply pots + control word | same (`bDrvPutCommandAlt`) | NL 0x3FE0 sets main-loop flag 0xB3.6; the main loop (0x6720 → 0x1130) writes all six pot/DAC channels and the control word to the light board [C] | The light board gets the stored values again; after stage 2's 0x87 = 0 the control word is 0 (all LED enables off) | `07 02 40 00`, polls |
| 3 | `02 04 40 01 80 01` | LED enable, visible | `CiScanner::bDrvLampOn` 1002c5f0, called by `bDrvInitCcd` 1002d5c0 as `LampOn(vis 1, IR 0, currents 0, integration 0xFFD, duties 0)` | NL 0x3E4C: data bit0 sets the low nibble of the control word (four LED enables), bit1 (IR) clears bit4 [C] | LED drivers enabled; with every on-time 0 (step 4) the LEDs should stay dark [I] | `07 02 40 00`, polls |
| 4 | `02 0F 40 0C 82` + `00`×10 + `97 09` | lamp timings `{B, IR, R, 0, G, period}` = `{0, 0, 0, 0, 0, 2455}` | same (`bDrvPutRegister`, 12 bytes) | NL: six words to RAM 0x6C-0x77, flag 0xB3.6 → all six channels and the control word go to the light board [C]. The frame (15 bytes) is within the PIC's 30-byte limit and its count 12 ≤ 14 [C] | Light-board timing channels loaded with zero on-times and period 2455 | `07 02 40 00`, polls |
| 5 | `02 04 40 01 80 00` | LED enable off | `CiCmdComm::bDrvLampOff` 1000c4d0, from `bDrvInitCcd` | 0x80 data 0 clears the four enables [C] | **[Corrected, §7.9]** enables off only; the LED currents are untouched (here they are still 0 from power-up, so dark) | same |
| 6 | `02 04 40 01 89 00` | control-word high byte bit1 = 0 (four-line flag) | `bDrvInitCcd` (`bDrvPutRegisterByte`) | NL: set/clear bit1 of the control word's high byte, main loop sends the word [C] | Control word re-sent, unchanged (already 0) | same |
| 7 | `02 06 44 03 82 06 FD 0F` | FPGA reg 6 integration = 0xFFD | `CiScanner::bDrvPutCcdFpgaSettings` 1002c340 (2000, 0x3E, 0xFFD, IR 0, binned 0, four-line 0) from `bDrvInitCcd` | NM 0x82: `{reg, u16}` → bit-banged FPGA write (0x8E4), reg ≤ 0x0B [C] | CCD integration time to its maximum | `07 02 44 00`, polls |
| 8 | `02 06 44 03 82 00 60 00` | FPGA reg 0 control = 0x0060 | `bDrvPutCcdFpgaControlReg` 10029770, first configuration only (integration shadow was −1) | same | Control bits 0x20/0x40 ("set once at first configuration"); bit0 acquire stays off | same |
| 9 | `02 06 44 03 82 0B 00 00` | FPGA reg 0xB = 0 | `bDrvPutCcdFpgaSettings`, first configuration | same | unknown register cleared | same |
| 10 | `02 06 44 03 82 04 3E 00` | FPGA reg 4 first pixel = 0x3E | `bDrvPutCcdFpgaSettings` | same | CCD window start | same |
| 11 | `02 06 44 03 82 05 0E 08` | FPGA reg 5 last pixel = 2062 | same (offset + height) | same | CCD window end | same |
| 12-14 | `02 06 44 03 82 0n 00 00`, n = 1, 2, 3 | FPGA regs 1, 2, 3 = 0 | `bDrvInitCcd` (`bDrvPutRegisterCcd` 1000a5d0) | same | meaning of the registers unknown | same |
| 15 | `02 06 44 03 82 0A 00 04` | FPGA reg 0xA = 0x400 | same | same | meaning unknown | same |
| 16 | `02 06 44 03 84 00 78 00` | AFE reg 0 = 0x78 | same | NM 0x84: `{reg, u16}` → bit-banged AFE write (0xD7C) [C] | AFE configuration register (AD9826-class [I]) | same |
| 17 | `02 06 44 03 84 01 80 00` | AFE reg 1 = 0x80 | same | same | AFE MUX/channel register [I] | same |
| 18-19 | as 3 and 4 | lamp on for the test | as 3-4 (the same `bDrvLampOn` values) | as 3-4 | as 3-4 | as 3-4 |
| 20 | §7.3 | poll loop, N s, 200 ms ticks | `CiScanner::uiDriverPollPPB` 1002eb70 | §7.3 | none (reads and acknowledges) | §7.6 |
| 21 | `02 04 40 01 80 00` | lamp off, always | `bDrvLampOff` 1000c4d0 | as 5 | **[Corrected]** not a lamp-off if currents were ever set; replace by §7.9's sequence | `07 02 40 00`, polls |
| 22 | stage-1 probe (§2) | final state | — | — | — | as §5 |

TLB order for comparison [C]: `bInit2` = FX2 0x85, 0x8F, pings, EEPROM, version, `bUpdate`, then `CiScanner::bInit2`
10028d30 = `bDrvResetFifos` (1-2) → `bDrvInitLampTemperatures` (limits, 0xD0/0xD1); `bInit3` 1002e910 =
`bDrvInitCcd` (0x87 = 0, then 3-17) → motor stop 0xA2 → (self-test) → `bResetAllPicErrors`.

### 7.2 Where the values come from

All stage-3 values are constants in TLB's code; no registry value and no EEPROM field enters them [C]:

- **0x80 = 1 / 0** (steps 3, 5): `bDrvLampOn` builds `vis | ir << 1` and writes 0x80 only when it differs from its
  cache at `CiScanner+0x29c` (= `CiCmdComm+0xD4`, 0 in the `CiCmdComm` constructor 1000ae30); `bDrvLampOff` writes 0 only
  when the cache is non-zero and clears it.
- **No 0x81** at init: `bDrvLampOn` writes 0x81 only when a current differs from its cache `+0x2A0..+0x2AC` (0 from the
  constructor); `bDrvInitCcd` passes 0 [C, 1002cc26 is reached only on a change].
- **0x82 always**: the "changed" test compares the integration time with `+0x2B0` (1002cc69) but nothing ever stores
  it there (checked in the disassembly), so 0x82 is sent on every `bDrvLampOn` [C]. Layout [C, stores at
  1002cd2f-1002ce04]: `{B, IR, R, 0, G, period}`, LE words. `period = _ftol2(integration × 1e6 / (2 × 833333.3))`
  (1002cb93; 833333.3 is the `CiConfigMain` constructor constant at +0x450, `0x41296E6A9999999A`; `FUN_10048e9c` is
  `_ftol2`, truncating) = 2455 = 0x0997 for 0xFFD. Each on-time is `min(ceil(period × duty), period − 2)`
  (`FUN_100490b0` is `ceil`), so 0 for duty 0. With all currents unchanged the settle wait at the end of `bDrvLampOn`
  is 0 (no sleep).
- **FPGA**: `bDrvInitCcd` first resets the shadows (`+0x340..+0x364` = −1, control shadow `+0x358` = 0), then calls
  `bDrvPutCcdFpgaSettings(2000, 0x3E, 0xFFD, 0, 0, 0, 0)`: IR mode off → no write (shadow already clear); reg 6 =
  0xFFD; first configuration → control |= 0x60 (reg 0 = 0x0060) and reg 0xB = 0; control bit 2 clear → no write;
  reg 4 = 0x3E; reg 5 = 2000 + 0x3E; 0x89 not sent here because its shadow `+0x38C` was set to 0 by `bInit3`, equal to
  the argument. Then regs 1/2/3 = 0, 0xA = 0x400, AFE 0 = 0x78, AFE 1 = 0x80, literal in `bDrvInitCcd`.
- None of these depend on the model.

### 7.3 The poll loop as TLB runs it

`uiDriverPollPPB` 1002eb70 [C]: wait up to 200 ms on its event (1 ms while the poll thread is in its scanning mode,
`+0x74`), then `bDrvGetPpbInterruptStatus` 1000bdd0. A forced pass (flag `+0xD4`, set by `bResetAllPicErrors`) reads
everything; a normal pass:

1. FX2 STATUS. If bit7 (a PIC holds the interrupt line) is clear and the DX scan mode is not active, the pass ends
   (STATUS bit1 = FIFO overflow is only logged).
2. For PicL, PicM and the focus board 0x28 (only if found): READ reg 2. If its header has bit7, acknowledge with reg-6
   `{0, flags}` (`{0, 0xFF}` if the flags read 0). After a PIC that had an interrupt, the next PIC is preceded by
   another FX2 STATUS; if bit7 is then clear the pass ends. A PIC without one is followed directly by the next reg 2.
3. PicL with an interrupt: READ 0x90 (30 bytes) if the DX mode is not active or `flags & 0xA4`; then, on the Plus,
   if `flags & 0x5B`, `bDrvGetHardwareStatusLamp` 1000b890: READ 0x83 if `flags & 0x18` (or forced), and READ 0x84 +
   0x88. PicM: nothing more. PicF: READ 0xEA.
4. The lamp reading is turned into status-word bits: lamp status bit0 → 0x4000 (PicL firmware > 3), bit5 → 0x40,
   bit6 → 0x80; light board below setpoint − FaultLow → 0x10000, else below − WarningLow → 0x20000; above + FaultHigh →
   0x800, else above + WarningHigh → 0x400; mainboard below FaultLow → 0x40000, else below WarningLow → 0x80000; above
   FaultHigh → 0x4000000, else above WarningHigh → 0x2000000 (limits as §6.2). [C] The compares run only when 0x83
   was read in the same call and either the pass was not forced (so flags & 0x18) or 0x83 bit3 is set
   (1000ba25-1000ba34). A pass for flag 0x02 ("ready") reads 0x84 and 0x88 but not 0x83 and compares nothing [V run 5:
   no band compare ever ran in the whole capture]. Our `lamp::tick` does the same: the status bits always count, the
   band checks only when the tick serviced a PicL interrupt with flag 0x08/0x10 (or on a forced pass with bit3);
   otherwise an out-of-band reading is only logged. On a thermal stop we print the reading, the setpoint, the time
   since the last lamp write and the 0x83 status after the switch-off; after a PIC fault indication (0x83 bit5, flag
   0x01, or flag 0x10 with bit3/bit6) the run refuses lamp-on writes and tells the user to power-cycle.
5. New bits: `EC_HardwareFault` is logged and client callback 13 carries the status word. Bits in the fault mask
   0x05F5FBFF (everything except the four warnings 0x400, 0x20000, 0x80000, 0x2000000) set the front-panel LED state
   to 4 (error) and, while a long operation in states 3-6 runs, abort it. **TLB does not switch the lamp off from the
   poll thread** (no `bDrvLampOff` in it); on its own fault the PicL stops regulation (flag 0x01 below).

**Lamp ready** (`bLampTemperatureStable` 1002cf10, called from `bCalibrateFindCorrections` 10021590 before the first
calibration, not from init) [C]: waits until `CiCmdComm+0xD0` > 0. That field starts at −1, becomes 0 when lamp status
bit1 or PicL flag 0x02 is seen and 1 on the next full lamp read, and never goes back, so the wait is once per process.
It checks every 250 ms, sends progress callbacks (0x18), and fails with `EC_LampWarmUpFailure` after 300 000 ms or at
once if any of 0x040548C0 is set. There is no separate LED warm-up; the only lamp settling is `bDrvLampOn`'s computed
sleep when currents or duties rise (0 here). TLB has no temperature gate at scan time: the PicL re-enters its
settling mode on every lamp write and suppresses its band checks until it signals ready (flag 0x02).

**PicL interrupt flags** (who raises them in NL050A: every call site of the set routine 0x1478) [C for the sites, I
for the names]:

| Flag | Raised at | Together with | TLB reaction |
|---|---|---|---|
| 0x01 | 0x5FA2 | lamp status bit6, regulation flag 0xB3.3 cleared, routine 0x19A6 | lamp read; status bit6 → fault 0x80 |
| 0x02 | 0x5EC4 | lamp status bit1 (temperature in window after a stable count) | lamp read; "lamp ready" |
| 0x04 | 0x4F6C (TMR1 overflow, flag 0x10D.1) | — | DX read |
| 0x08 | 0x6246, 0x6338 | RAM 0x006 bits, lamp status bit7 | lamp read with 0x83 |
| 0x10 | 0x193E, 0x1956, 0x2220, 0x61EC, 0x62EE | lamp status bit3 (bit1 cleared) or bit7; at 0x2220 bit3 of the second status byte (RAM 0x107) | lamp read with 0x83 |
| 0x20 | 0x47FE | DX event queue holds more than 30 bytes, or event type 7/8 | DX read |
| 0x40 | 0x67C4 (only with mode flag 0xB3.0, PicL 0xD0), 0x682E | — | lamp read |
| 0x80 | 0x182E, 0x1850, 0x5822, 0x58F2 | DX state bits | DX read |

**PicL 0x90, decision**: the queue is safe to leave unread [C]: events are appended only while `index + 5 ≤ 0x4F`
(NL 0x477C-0x4784), so a full queue drops events and cannot overrun RAM; nothing in the lamp or temperature path reads
it. Not reading it only means flag 0x20 is raised again for each new event once more than 30 bytes are queued. We
read it anyway when a DX flag (0xA4) is set, as TLB does, because it is a RAM-only pop (pic-firmware.md §3.2) and keeps
the queue as TLB would; we skip TLB's "DX mode inactive" reason to read it on lamp-only interrupts.

### 7.4 Left out, and why

| Item | Reason |
|---|---|
| Lamp on with the values of a real scan (0x81 currents, 0x82 with duties) | Per unit: `Current_R/G/B/Ir` and `DutyCycle_*` (registry `Light` keys, `CiConfigLight` 1000fd80) are found by `bCalibrateFindLedCurrent` 1001e7b0 / `...DutyCycle` in a closed loop on image data; the constructor defaults (currents 1, duties 0) are placeholders. Not pinned down statically, so the test uses `bDrvInitCcd`'s values. **[Added]** the search itself is §10 |
| PicL 0x8E | Not sent by TLB by default (§6.2). 0xD0 / 0xD1 are no longer left out: init sends them (§6.2) |
| FX2 0x8F (PA2), focus board 0x28 polling | PA2 wiring unknown; we never look for 0x28 |
| Front-panel LEDs (`bDrvSetLed` 1000c1f0, FPGA reg 9) | Only with the LED option; not needed |
| The READ busy fallback (STATUS polls + READ 0x07) | Not implemented: a busy reply stops the test, then the lamp-off follows. None of these reads went busy on hardware |
| Acknowledge with 0xFF when the flags read 0 | As stage 2 (§6.4) |
| Motor, self-test, DX-pot path, everything in host-stack §7 | Out of scope / forbidden |

### 7.5 Deliberately different from TLB

- Order: TLB sends steps 1-2 before the thermal limits and before 0x87 = 0; we send them after stage 2, so 0x8A
  re-applies a control word that is already 0.
- The lamp is switched on twice: steps 3-5 are `bDrvInitCcd`'s on/off pair, 18-19 the same values again for the test.
- The three lamp reads run every tick (TLB: only on a lamp interrupt); they are pure reads.
- Any warning or fault condition of §7.3 item 4, PicL flag 0x01, or lamp status bit0/5/6 stops the loop, and the lamp
  is switched off. TLB only reports warnings, flags faults, and never switches the lamp off from the poll thread. A
  light board more than 1.5 degC from its setpoint (e.g. just after power-on) therefore stops the test at once.
- The lamp-off write is always sent (TLB: only if its cache says on). Enter on stdin stops the loop cleanly; Ctrl-C
  is not trapped (it would end the process without the lamp off; the LEDs are dark here only because no current was
  ever set; **[Corrected]** zero on-times do not darken a lit lamp, §7.9).

### 7.6 What to expect on hardware

Every write `07 02 addr 00` and STATUS polls clear, as in §6.6. Per tick: FX2 status 0x00 most of the time; lamp
status 0x10/0x12, setpoint 0x0280 (40.00 degC), light board within ±1.5 degC of it, mainboard about 32 degC. PicL
interrupts with flags 0x02, 0x10 or 0x08 as the temperature loop moves; 0x20 once if the power-up film report is
still queued. No visible light is expected [I].

### 7.7 Hardware result (2026-12-05, F-135 Plus, 20 s run)

Every set-up write (FX2 0x84, PicL 0x8A/0x80/0x82/0x89, PicM FPGA 0x82 ×9, AFE 0x84 ×2, lamp on) acked `07 02 addr 00`,
polls clear. 100 poll ticks, 200 ms apart: FX2 status 0x00 on 99 ticks; one PicL interrupt (flags 0x02, tick 33)
acknowledged, no PicM interrupt, no DX flags. Lamp status 0x10 (32 ticks) / 0x12 (68 ticks), the temperature-stable
bit toggling as in §6.6; light board 40.12 degC throughout, mainboard 33.12-33.19 degC, setpoint 40.00. No warning
or fault. Lamp off acked; the final probe found both PICs and the FX2 clean (reg 2 = 0, status 0x00).
No light was visible during the run (observed by the user), as expected with LED enable on and all on-times 0.

---

### 7.8 HAZARD found 2026-12-05: our "lamp off" does not switch the LEDs off

After a `led-cal` run (currents 2/2/1, on-times > 0) the light stayed on (bluish) although every one of these was
sent and acked: PicL `0x80 = 0` (LED enable off, our lamp-off), then a stage-2 `init` (`0x87 = 0`, lamp status read
0x00), then `lamp-test` (`0x8A`, `0x80 = 1`, `0x82` with all on-times 0, `0x80 = 0`). Only a power cycle switched it
off. The `lamp-test` run earlier showed no light only because the LEDs had never been lit (on-times 0 from power-up).
So the model in §7 (0x80 = enable, 0x82 = on-times, 0x87 = control word) is wrong or incomplete for switching a lit
lamp off. **Do not run `lamp-test` or `led-cal` until the PicL firmware analysis says what turns the LEDs off and it
is verified on hardware.**

(Record kept as written. Analysis: §7.9 and pic-firmware.md §8. Short answer: the LED current is set only by PicL
`0x81`; none of `0x80`, `0x82`, `0x87`, `0x89`, `0x8A` changes it, and the lamp status read 0x00 = "currents non-zero"
throughout.)

### 7.9 Lamp off, corrected (analysis 2026-12-05; verified on hardware, see the end of this section)

**The model in §7.1 (rows 5, 21), §7.5, §10.4-§10.6 was wrong**: `0x80 = 0` clears the enable bits of the light-board
control word, but the LED current is a separate latch that only `0x81`/`0x85` load (pic-firmware.md §8.1-8.2). The
PIC's own fault and inactivity paths switch the LEDs off by zeroing the four currents *and* clearing the enables
(pic-firmware.md §8.3). On our hardware the enables and on-times had no visible effect at all: during the led-cal duty
rounds a 2.1× cut in every on-time left all channels saturated, while a current step changed the reading at once
(`work/captures/ledcal1/summary.txt`) [verified]. Why each attempt failed: pic-firmware.md §8.5.

**Every way TLB switches the light off** [C, TLB decompilation]:

| Where | What it sends |
|---|---|
| `CiCmdComm::bDrvLampOff` 1000c4d0 | `0x80 = 0`, only if the enable cache `CiCmdComm+0xD4` (= `CiScanner+0x29C`) is non-zero; clears the cache. **Currents are not touched and their cache (+0xD8..+0xE4) is kept**, so the next `bDrvLampOn` with the same currents sends no 0x81 |
| `CiScanner::bAfterScan` 1002a900 | `bDrvLampOff` |
| `CiScanner::bCalibrateAfter` 1001dd80 | `bDrvLampOff` (end argument, error, or state tests) |
| `CiScanner::bCalibrateLEDs` 10020dc0 | `bDrvLampOff` before its dark offset / fixed-pattern dark passes; then `bDrvLampOn` with the same currents (no 0x81) |
| `CiScanner::bCalibrateEndDataFlow` 1001d8e0 | nothing for the lamp |
| `CiTLAMain::FuncCorrections` 100347b0 | `bDrvLampOff` |
| `CiScanner` destructor 100294f0 | `bDrvSetLed(0)`, `bDrvSetLed(0x40)` (front panel, LED option only), `bDrvLampOff` |
| `CiScanner::bDrvInitCcd` 1002d5c0 (from `bInit3`) | `0x87 = 0`; `bDrvLampOn(vis 1, IR 0, currents 0, 0xFFD, duties 0)` = `0x80 = 1` if the enable cache is 0, **`0x81 {0, 0, 0, 0, 0}` if the current cache is non-zero**, `0x82 {0, 0, 0, 0, 0, 2455}`; `bDrvLampOff` (`0x80 = 0`); `0x89 = 0` |
| poll thread, error paths | no lamp writes (§7.3) |

So `bDrvInitCcd` is TLB's only path that zeroes the currents, and it is TLB's own packet: in a process that has lit
the lamp it sends exactly `02 08 40 05 81 00 00 00 00 00`. TLB otherwise relies on the enables (path B), which in
TLB's full scan set-up may work; on our set-up they do not, so we cannot rely on them.

**Correct lamp-off** (F-135 Plus; PicL 0x20 on the F-135), each a WRITE acked `07 02 40 00` with STATUS polls as §6.1:

| # | Bytes | Why |
|---|---|---|
| 1 | `02 08 40 05 81 00 00 00 00 00` | currents R/G/B/IR = 0: main loop shifts all-zero segment codes and latches them (the step that removes the light) [C] |
| 2 | `02 0F 40 0C 82 00 00 00 00 00 00 00 00 00 00 97 09` | on-times 0, period 2455 (as `bDrvInitCcd`) |
| 3 | `02 04 40 01 80 00` | enables off (as `bDrvLampOff`) |
| 4 | READ `01 03 40 01 83`, repeat ≤ 10 times 100 ms apart | **confirm**: byte 0 bit 4 set (0x10 / 0x12) = `function_014` has latched all-zero currents [C]. Not set → treat the lamp as on: report, tell the user to power-cycle |

This is `bDrvInitCcd`'s lamp sequence in the "already lit" state, without its `0x87`/`0x89`. Every write is a shape
and value TLB sends; nothing from host-stack §7 F1-F9. Order 1 before 3 also keeps the PIC's inactivity timeout armed
until the currents are gone (it only runs while the enables are on; pic-firmware.md §8.4).

**Hardware check** (main session, user watching the film gate; lowest light TLB sends):

1. Power-cycle; stage-2 init; READ 0x83 → expect 0x10/0x12; user confirms dark.
2. Lamp on with the first lamp-on of TLB's current search (`bCalibrateFindLedCurrent`, already sent in the led-cal run):
   `02 04 40 01 80 01`, `02 08 40 05 81 01 00 01 00 01`, `02 0F 40 0C 82 DA 01 00 00 E3 06 00 00 D2 03 97 09`. READ 0x83
   → expect bit 4 clear (0x00/0x02); user confirms a dim light.
3. Send only lamp-off step 1 (`81` zeros); READ 0x83 until bit 4 set. User confirms dark. **This is the test.**
4. Send steps 2-3; READ 0x83 → 0x10/0x12; user confirms still dark.
5. If the light stays after 3 or 4: power-cycle, stop, record. No other packets are tried.

Expected [I, strong]: dark after step 3. (Optional, only if wanted: between 2 and 3 send `80 00` alone and watch, to
re-confirm on purpose that the enables do not darken it; leaves the light on at the lowest setting.)

**Hardware check done (2026-12-05) [C]:** after a fresh firmware load, `init` (now with the zero-currents write) read
lamp status 0x10 (bit 4: currents zero), dark. `lamp-check-on` (currents 1/1/1, TLB's start) set the currents (status
0x00) but gave **no light visible from outside**. `lamp-check-on --current 2,2,1` gave a **dim red** light. `lamp-off`
(`81` zeros, `82` zeros, `80 00`) read status 0x10 on the first read and the user saw the light go out. The off
sequence in this section is confirmed; `lamp-off` is the emergency command.

## 8. Stage 4: dark read

Implementation: `crates/repak-lab/src/session/capture.rs`, command
`repak-lab-cli dark-read [--lines N] [--out <file>] [--dry-run]` (N = 1..1000, default 32). It runs the stage-2 init, the
stage-3 set-up **without** the lamp-on pair, TLB's dark data flow, reads N lines from EP 0x86, cleans up, polls once and
runs the stage-1 probe. The LEDs are never enabled, nothing moves. Run on hardware: §8.9.

### 8.1 Data flows without film motion [C]

TLB reads dark lines with the motor stopped. Its run-time corrections are
`bCalibrateFindCorrections` 10021590 → `bCalibrateStartDataFlow` 1001fe10 → `bCalibrateLEDs` 10020dc0 →
`bCalibrateEndDataFlow` 1001d8e0, with `bCalibrateBefore` 1001daa0 / `bCalibrateAfter` 1001dd80 around them. None of
these sends PicM 0xA5/0xA0 (the only motion there is `bExerciseSteppers`, PicF focus steppers, only with option bit
0x40). The data path does not depend on the motor either:

| Layer | What starts line output | Evidence |
|---|---|---|
| TLB | FPGA reg 0 bit 0 ("acquire") via `bDrvCcdAcquireControl(1)` 10029810 → `bDrvPutCcdFpgaControlReg` 10029770 = PicM WRITE 0x82 reg 0 = shadow \| 1. With the stage-3 shadow 0x0060 that is `02 06 M 03 82 00 61 00` | [C] |
| PicM | 0x82 is a plain bit-banged FPGA register write (NM 0x8E4); PicM has no capture state of its own. Its motor step timer (CCP2, 0xA5/0xA0) is a separate path | pic-firmware.md §3.3 [C]; what the FPGA does with reg 0 bit 0 is [I] |
| FX2 | Capture is armed since boot and free-running: endless GPIF FIFO-read into EP6, AUTOIN 512-byte packets; 0x84 aborts, resets the FIFOs and re-arms | fx2-firmware.md §6 [C] |
| F135usb2 | ReadFile ring on the EP6 pipe (3-endpoint layout: pipe 2) | drivers.md §4.3, §4.5 [C] |

`bCalibrateBefore` also sends PicL 0x91 (DX start, `bDrvDxStart`) before it allocates the ring. 0x91's effect in the PIC
is not established (pic-firmware.md §7), it belongs to the DX/film-edge reader on PicL, not to the CCD path on PicM, and
the scan path sends it again separately (`bDrvCcdAcquireAndDxStart` 10009bf0). **Left out.** If no data arrives on
hardware, 0x91 is the first candidate to examine (§8.7).

### 8.2 Sequence (F-135 Plus addresses; the F-135 uses 0x20/0x24)

Writes are handled as in stage 2 (host ack 0, then STATUS polls for a PIC).

| # | Bytes / action | Request | TLB source | Notes |
|---|---|---|---|---|
| 1 | stage-2 init (§6) | init + probe | — | |
| 2-16 | §7.1 steps 1, 2, 5-17 | FX2 0x84, PicL 0x8A, **0x80 = 0**, 0x89 = 0, FPGA regs 6, 0, 0xB, 4, 5, 1, 2, 3, 0xA, AFE 0, 1 | `bInit2` / `bDrvInitCcd` | §7.1 steps 3-4 (LED enable on, 0x82 timings) and 18-19 are **not** sent. 0x80 = 0 is `bDrvInitCcd`'s LampOff and `bCalibrateLEDs`' `bDrvLampOff` call (10020dc0) |
| 17-18 | `02 04 10 01 84 02`, `04 03 40 00 8A` | ResetFifos | `bCalibrateStartDataFlow` 1001fe10 → `bDrvResetFifos` 1000a730 | |
| 19 | EP 0x86: queue 4 bulk IN transfers of 0x5000 bytes | the ring `ReadFile` | same, posted before the acquire bit | §8.3 |
| 20 | `02 06 44 03 82 00 61 00` | FPGA reg 0 = 0x0061, acquire on | `bDrvCcdAcquireControl(1)` 10029810, last step of `bCalibrateStartDataFlow` | |
| 21-23 | `02 06 44 03 84 0r 0D 00`, r = 2, 3, 4 | AFE gains = 13 | `bCalibrateFindDarkOffset` 1001e1c0 → `bDrvPutCcdAtoDGains` 100298b0 | `sub_100201d0(1.2)` = ceil((1 − 1/1.2) × 75.6) = 13 for all three |
| 24-26 | `02 06 44 03 84 0r 0A 00`, r = 5, 6, 7 | AFE offsets = +10 | same, first pass → `bDrvPutCcdAtoDOffsets` 100299c0 | sign-magnitude 9-bit (bit 8 = negative); TLB starts at 10 |
| 27-28 | `02 04 10 01 84 02`, `04 03 40 00 8A` | ResetFifos (flush) | `bGetScanLines` 1001d170 → `bCalibrateFlush` 1001d0d0 | done while acquiring and with the read posted, as TLB does |
| 29 | read loop | drop 6 transfers, keep data until N + 1 lines have arrived | `uiGetCorrections` 1001cea0, `bGetScanLines` | §8.3. A poll tick (§7.3 / `lamp::tick`) every 8 transfers and after each timeout |
| 30 | EP 0x86: cancel all, wait for each (≤ 3 s) | stop the read | `bCalibrateEndDataFlow` 1001d8e0 (`CancelIo`, wait ≤ 1000 ms, `GetOverlappedResult`) | always, once the transfers were queued |
| 31 | `02 06 44 03 82 00 60 00` | FPGA reg 0 = 0x0060, acquire off | `bCalibrateEndDataFlow` → `bDrvCcdAcquireControl(0)` | always |
| 32-33 | `02 04 10 01 84 02`, `04 03 40 00 8A` | ResetFifos | `bAfterScan` 1002a900 (not in the calibration end) | always; drops the partial EP6 packet the FX2 never commits (no INPKTEND, fx2-firmware.md §6) |
| 34 | one poll tick | acknowledge what the PICs raised | `uiDriverPollPPB` 1002eb70 | |
| 35 | stage-1 probe (§2) | final state | — | |

New packets compared with stage 3: FPGA reg 0 = 0x0061 / 0x0060 (0x0060 is already in the stage-3 set-up) and AFE regs
2-7. All are PicM 0x82/0x84 writes of registers TLB writes in every calibration and scan.

### 8.3 Transfers on EP 0x86

| Item | TLB / F135usb2 | Ours |
|---|---|---|
| Transfer size | ring slot = `CiConfigTest` +0x60, constructor default 0x5000 (sub_10010b60), raised only by the registry; StartIo cuts a slot into URBs of ≤ 0x5000 bytes, so one 0x5000-byte URB per slot, flags IN \| short-OK [C, drivers.md §4.5] | 0x5000 (40 packets of 512) |
| In flight | `DriverSimultaneousPackets` (+0x64), constructor default **1**, registry range 1..0x80; event trigger = the same value [C, CiConfigTest 10010b60/10010cc0, `bCalibrateBefore` 1001daa0] | 4 (a design choice: keeps EP6 busy while the command channel is polled) |
| Ring | 0x800000 / 0x5000 = 409 slots + header page (`sub_10028af0`) | none: data is appended to one buffer |
| Re-arm | the completion routine resubmits the slot's URB to the next free slot at once (OnSubComplete) | one transfer re-queued per completion |
| Timeouts | ring URBs have no timeout; the consumer waits `12 ms × slots missing` per pass, `bGetScanLines` gives up after 6000 × 1 ms ("Worker Pause", `EC_ScanLineAcquisition`) | 1000 ms per transfer; the read ends after 5 timeouts in total |
| Discard after flush | `bCalibrateFlush` sets +0x15c = 2; the consumer then marks everything completed as consumed, twice, 20 ms apart | the first 6 transfers (the 4 queued when the FIFOs were reset + 2) |
| End | after the requested lines (`bGetScanLines` counts lines, not bytes) | after (N + 1) × 12000 bytes, at most 6 + ⌈(N + 1) × 12000 / 0x5000⌉ transfers |

The FX2 only ever sends full 512-byte packets (AUTOIN, no INPKTEND), so every transfer should complete full; short
transfers are counted and reported.

### 8.4 Line format

- 16-bit little-endian samples, pixel-interleaved R, G, B (`bGetScanLines` 1001d170: first sample of a pixel into the
  first sum array, which `bCalibrateFindDarkOffset` pairs with AFE offset reg 5; host-stack §4 names them R, G, B) [C].
  No IR block: FPGA reg 0 bit 0x100 is clear.
- Start of line: the reader skips samples until one has bit 0 set, takes `pixels × 3` samples, and continues right
  after them, searching again (so a line that starts with its marker costs no skip) [C]. Which sample carries the
  marker within a line is not stated by the code; the parse assumes the first (R0), as the reader does.
- Pixels per line = FPGA reg 5 − reg 4. `bCalibrateLEDs` sets the window to height `H + O − 6` at offset 6 and reads
  lines of `P + O − 6` pixels, where `CiConfigScan` sets H (+0x64) = P (+0x68) = 2000 and O = 0x3E for the base-16
  setting [C]; with `bDrvInitCcd`'s window (reg 4 = 0x3E, reg 5 = 2062, our stage 3) that is **2000 pixels = 6000
  samples = 12000 bytes per line** [C for TLB's arithmetic; that `bCalibrateLEDs`' argument is that `CiConfigScan`
  entry, and that the FPGA emits exactly that many samples, are I].
- No header or footer other than the marker bit is known. Whether bit 0 of other samples is always 0 (15-bit data) is
  [I]; the tool counts set LSBs inside lines (`inner LSB`) to settle it.

### 8.5 Clean stop

Cancel the EP6 transfers and wait for every one to return, FPGA acquire off, then ResetFifos (FX2 0x84 aborts GPIF,
resets all FIFOs and re-arms EP6, so no stale or partial packet survives). The clean-up runs in every case once the
stage-2 init has completed; if it fails, the tool says to power-cycle.

### 8.6 What TLB does with dark data

- **Dark offset** (`bCalibrateFindDarkOffset` 1001e1c0): gains 13, offsets start at +10; up to 8 passes of: write
  offsets 5/6/7, average 0x20 lines per pixel (`bCalibrateAcquireAndAverageLines` 1001d590 sums, then divides by the
  line count), take the mean of the first `6` pixels of each channel (3 when binned: the window starts at CCD pixel 6,
  so these are the first pixels after the calibration offset, [I] optically black), and accept a channel when it lies in
  300 ± 32 (`sub_1001ce50(v, 300, 32, 32)`); otherwise step that channel's offset and repeat. Results go to the light
  config +0x4C/+0x50/+0x54 (Offset R/G/B).
- **Fixed-pattern dark** (`bCalibrateFixedPatternDark` 1001e4a0): with gains 13 again, average 0x80 lines and keep the
  per-pixel means as u16 tables (R, G, B, or the IR table in IR mode) in the fixed-pattern object; they are subtracted
  per pixel in the scan-line path (scanner-control.md §9.4).
- Then `bCalibrateLEDs` switches the LEDs on with the light config and continues with the bright/LED-current part.

Our tool only reads and reports; it does not search the offset. The expected dark level with TLB's starting values is
near 300 counts only after the search; the first pass can be anywhere [I]. **[Corrected, §9]**: the window TLB
calibrates with starts at CCD pixel 6 (FPGA reg 4 = 6) and ends at 2062 as ours, so its line is 2056 pixels, not the
stage-4 2000; the 6 measured pixels are CCD pixels 6-11 and are not in the stage-4 line. The step and the failure
behaviour are in §9.2.

### 8.7 Deliberately different from TLB, and what is left out

- Window: TLB's calibration window starts at CCD pixel 6 (`bCalibrateLEDs`); we keep `bDrvInitCcd`'s window (0x3E,
  2000) that stage 3 already sends, because the calibration's H/O/P come from the per-resolution scan config.
- Four transfers in flight instead of one; six transfers discarded instead of TLB's two time-based passes.
- No PicL 0x91 DX start (§8.1), no 0x92 DX stop (PicL 0x92 writes data EEPROM, pic-firmware.md §4: forbidden).
- No offset search and no fixed-pattern tables.
- Poll ticks during the read: faults (PicL flag 0x01, a condition in TLB's fault mask) stop it; warnings are only shown
  (the LEDs are off).
- **If nothing arrives** (5 timeouts, 0 bytes): the tool still cleans up and reports it. Next step then is not motion:
  compare with `bCalibrateBefore`, i.e. examine PicL 0x91 in NL050A before adding it, and read FPGA reg 0 back with PicM
  READ 0x83 (a pure read, pic-firmware.md §5) to confirm the acquire bit is set.

### 8.9 Hardware result (2026-12-05, F-135 Plus, 32 lines, LEDs off, no motion)

- Every write acked; acquire on/off and the clean-up ran; final probe clean.
- **Data flows on EP 0x86 without film motion** [C now]: 26 transfers of 0x5000 bytes, none short, no timeouts.
- Line markers (a sample with bit 0 set) exactly every **12000 bytes = 6000 samples = 2000 px × 3 channels**,
  confirming §8.4. The first kept line started 2475 samples into the kept data.
- Every other sample was **0**: 409566 of 409600 bytes zero, the only set bits are the 34 line markers (`inner LSB 0`
  on every line). With TLB's first-pass AFE values (gain 13, offset +10) and the LEDs off, the dark signal sits below
  the AFE's output floor. That is consistent with §8.6: TLB's offset search steps the offsets until the first pixels
  read 300 ± 32, so +10 is only its starting point [I until the search is run]. Raw data and log:
  `work/captures/dark1.raw`, `dark1.log`.

### 8.8 Allow-list

`capture::allowed()` = the stage-3 list + `CAPTURE` (acquire on, AFE 2-7, acquire off) per model; the reg-6 acknowledge
is still only built by `init::ack_request`. A `const` assertion covers the new tables (forbidden command bytes,
bootloader addresses). EP 0x86 is only ever read.

---

## 9. Stage 5: dark calibration

Implementation: `crates/repak-lab/src/session/darkcal.rs`, command `repak-lab-cli dark-cal [--out <dir>] [--dry-run]`.
It runs the stage-2 init, the stage-4 dark set-up and data flow start, then TLB's dark-offset search and its
fixed-pattern dark passes, cleans up, polls once and runs the stage-1 probe. LEDs never enabled, nothing moves. The
read loop is stage 4's (`capture::read_flushed`, §8.3). Run on hardware: §9.10.

Sources: `CiScanner::bCalibrateLEDs` 10020dc0 (window, order), `bCalibrateFindDarkOffset` 1001e1c0,
`bCalibrateFixedPatternDark` 1001e4a0, `bCalibrateAcquireAndAverageLines` 1001d590, `bGetScanLines` 1001d170, the mean
helper `sub_1001d4c0`, the window test `sub_1001ce50`, `bDrvPutCcdAtoDOffsets` 100299c0, `bDrvPutCcdFpgaSettings`
1002c340. Ghidra lost the floating-point step of 1001e1c0 (it shows a bare `_ftol2` call); the step below is from the
disassembly (1001e334-1001e359) and the doubles at 10065c88/10065c80 [C].

### 9.1 The AFE (PicM 0x84) [C for the encoding, I for the part]

- **PIC side** (NM0506 function_013 at 0xD7C, reached from the 0x84 handler): `reg &= 7`, `value_hi &= 1`, then a
  16-bit frame `0 | reg(3) | 000 | value(9)` is shifted out MSB first on RB4 with RB2 as clock and RC0 as load. So only
  the low 9 bits of the value reach the chip; registers 0-7. This is exactly the AD9826 serial word (R/W̄, A2-A0, three
  don't-care bits, D8-D0), which with the register use below makes the AD9826 identification firm [I, no part marking
  seen].
- **Registers**: 0 configuration (`bDrvInitCcd` 0x78), 1 MUX (0x80), 2/3/4 R/G/B PGA gain (6 bit; `bDrvPutCcdAtoDGains`
  100298b0 clamps to 0x3F), 5/6/7 R/G/B offset.
- **Offset encoding** (`bDrvPutCcdAtoDOffsets` 100299c0): the int is clamped to −255..+255, then sign-magnitude: low 8
  bits = |v|, bit 8 = 1 for v < 0. Legal register values are therefore 0x000-0x0FF and 0x101-0x1FF (TLB never sends
  0x100, "−0"). Each register is written only when the value differs from its shadow (`+0x34C/+0x350/+0x354`).
- **Direction**: TLB raises the offset value when the dark mean is below 300 (§9.2), so a larger signed offset gives a
  larger output code [C for TLB's assumption]. This agrees with the AD9826 data sheet, where the offset DAC
  (±300 mV, added before the PGA) is positive for D8 = 0 [I, from the data sheet, not checked against hardware].
- **Gain**: `sub_100201d0(g)` = ceil((1 − 1/g) × 75.6) is the inverse of the AD9826 PGA law
  gain = 6 / (1 + 5 × (63 − code)/63) (75.6 = 63 × 6/5), so code 13 = gain 1.21 for TLB's 1.2 [C for the formula; the
  match to the data sheet is I].
- **Config 0x78** decodes, with the AD9826 data sheet layout, to: 2 V input range, internal reference, 3-channel mode,
  CDS on, 4 V clamp bias, not powered down [I].

### 9.2 `bCalibrateFindDarkOffset` 1001e1c0, exactly

Arguments from `bCalibrateLEDs`: measured pixels n = 6 (3 when binned), line length = the calibration line (§9.4),
buffer of 3 × line u32 sums.

1. Gains R/G/B = `sub_100201d0(1.2)` = 13 (AFE 2-4, shadowed).
2. Search values R = G = B = **+10** (1001e1e4); done flags clear; pass counter **8** (1001e26d).
3. Each pass: if the client aborted, return success without storing; if all three are done, leave the loop. Write
   the offsets (only changed registers), then `bCalibrateAcquireAndAverageLines(channels 3, first pixel 0, line
   pixels, **0x20 lines**, no division)` = `bGetScanLines` (flush, then sum each pixel over 32 lines into u32).
4. For each channel not yet done: mean = `sub_1001d4c0(sums, 0, 6, 0x20)` = trunc(Σ sums[0..6] / (6 × 32)), i.e. the
   mean of **pixels 0-5 of the calibration line** over 32 lines (the start-of-line marker bit in R0 is summed too).
   Accept when `sub_1001ce50(mean, 300, 32, 32)`: **268 ≤ mean ≤ 332**. Otherwise
   `offset += _ftol2((mean − 300.0) × 2 × −0.013392857142857142)`, i.e. step = trunc(−(mean − 300) × 3/112): about
   one offset unit per 37.3 counts, upward when too dark. Mean 0 gives +8; |mean − 300| ≤ 37 gives **0** (so a
   channel at 263-267 or 333-337 never moves and is not accepted: TLB just spends the remaining passes).
5. After at most **8 passes** the three search values go to the light config (+0x4C/+0x50/+0x54 = `Offset_R/G/B`).
   **There is no failure path**: when a channel never converged, the value stored is the last measured one plus its
   last step, which was never written or measured; the function still returns success. Only a transfer error
   (EC_PreviousError) fails it.

### 9.3 `bCalibrateFixedPatternDark` 1001e4a0

Called right after (gains 13 again, no packet because of the shadow; IR mode only with the IR option). With
`UseFixedPatternCorrection` off (g_pConfig +0x15DC; the `CiConfigTest` default at +0x3C is 1 [C], that the two are the
same field is [I]) it only zeroes the tables. Otherwise:

1. `bCalibrateAcquireAndAverageLines(channels, 0, line pixels, **0x80 lines**, divide)`: per pixel, sum of 128 lines /
   128 (integer division).
2. The **dark tables** (`CiConfigFixedPatternCorrection` +0x20/+0x24/+0x28 = R/G/B, IR +0x2C) get the low 16 bits of
   the averages of line pixels **56..2056** (`O − 6` .. line end, 2000 entries) = CCD pixels 0x3E..2061, exactly the
   scan window. They are subtracted per pixel in the scan-line path (scanner-control.md §9.4).
3. Unless aborted, a second 0x80-line read without division; then `sub_1001d4c0(.., divisor 1)` gives, per channel,
   the mean over pixels 0-5 and over pixels 56..2056 of the **128-line sums** (128 × the per-line mean) into
   `bCalibrateLEDs` locals. Their later use was not traced [open].
4. `bCalibrateLEDs` then switches the LEDs on for the bright part (not done here).

### 9.4 Calibration window: switched to TLB's

`bCalibrateLEDs` calls `bDrvPutCcdFpgaSettings(height = H + O − 6, offset = 6, integration = light +0x28, IR 0,
binned +0x8C, four-line +0x90)` with the per-resolution `CiConfigScan` values. For the base-16 entry
(`CiConfigScan::sub_10011a60`, resolution argument 2: H (+0x64) = P (+0x68) = 2000, O (+0x20) = 0x3E, colour/BnW light configs at +0xB8/+0x258/+0x3F8
whose +0x28 integration is 0xFFD, +0x8C/+0x90 not set) [C]:

| Register | Stage 3 (`bDrvInitCcd`) | Calibration | Sent? |
|---|---|---|---|
| reg 4 first pixel | 0x3E | **6** | yes (shadow differs) |
| reg 5 last pixel | 2062 | 6 + 2056 = 2062 | no (offset + height unchanged) |
| reg 6 integration | 0xFFD | 0xFFD | no (shadow equal) |
| reg 0 value 2 (bit 1, binned; corrected from "bit 2", modes task), IR bit, PicL 0x89 | 0 | 0 | no |

So the only window packet is **`02 06 44 03 82 04 06 00`**; lines become **2056 px = 12336 bytes**. The offset
search measures CCD pixels 6-11, the first pixels the FPGA allows (6 is `bDrvPutCcdFpgaSettings`' minimum,
"uiCcdPixelOffset < uiCalibrationOffset"), 50 pixels before the image window, which TLB treats as the optical-black
reference [I that they are masked; C that TLB measures them]. With our stage-4 window these pixels are not in the line
at all, and the dark table would start at line pixel 0 instead of 56; using TLB's window makes both measurements the
same as TLB's. At the end we write reg 4 = 0x3E back (the stage-3 packet); TLB leaves 6 there until its next scan
set-up rewrites it.

### 9.5 Sequence (F-135 Plus addresses; the F-135 uses 0x20/0x24)

| # | Bytes / action | TLB source |
|---|---|---|
| 1 | stage-2 init (§6) | — |
| 2-18 | §8.2 steps 2-19: dark set-up (no LED enable), ResetFifos, EP 0x86 4 × 0x5000 queued | `bInit2`/`bDrvInitCcd`, `bCalibrateStartDataFlow` 1001fe10 |
| 19 | `02 06 44 03 82 00 61 00` acquire on | `bDrvCcdAcquireControl(1)` |
| 20 | `02 06 44 03 82 04 06 00` FPGA reg 4 = 6 | `bCalibrateLEDs` → `bDrvPutCcdFpgaSettings` |
| 21-23 | `02 06 44 03 84 0r 0D 00`, r = 2, 3, 4 | `bCalibrateFindDarkOffset` → gains |
| 24 | ≤ 8 passes: offset writes `02 06 44 03 84 0r lo hi` (r = 5-7, changed channels only, first pass `0A 00` ×3), ResetFifos, drop 6 transfers, 33 lines (407 088 bytes, ≤ 26 transfers), means of px 0-5, accept/step | 1001e1c0 |
| 25 | ResetFifos, drop 6, 129 lines (1 591 344 bytes, ≤ 84 transfers): dark tables | 1001e4a0, first read |
| 26 | ResetFifos, drop 6, 129 lines: black/scan sums | 1001e4a0, second read |
| 27 | EP 0x86 cancel, wait | `bCalibrateEndDataFlow` |
| 28 | `02 06 44 03 82 00 60 00` acquire off | same |
| 29 | `02 06 44 03 82 04 3E 00` window back | ours (stage-3 packet) |
| 30-31 | ResetFifos | as §8.2 |
| 32-33 | one poll tick, stage-1 probe | — |

Data per run: at most 8 × 26 + 2 × 84 = 376 transfers (7.7 MB). Steps 27-31 run on every path once step 1 completed
(error, data timeout, a fault tick, too few lines). Poll ticks during the reads as stage 4 (faults stop, warnings
shown).

### 9.6 Output (`--out <dir>`)

Created before any USB access with create-new (an existing file stops the command): `offsets.txt` (TLB's stored
values R G B, signed), `dark_r.u16` / `dark_g.u16` / `dark_b.u16` (2000 LE u16 each, scan pixels 0x3E..2061, empty if
the run stopped before), `summary.txt` (per-pass offsets/means, converged or not, table min/mean/max, second-pass sums,
stop reason). The command fails (after writing) if it stopped early or did not converge.

### 9.7 Deliberately different from TLB, and left out

- Window reg 4 is restored to 0x3E at the end (TLB: at the next scan).
- The three means are computed every pass (TLB computes only those not yet done); only TLB's decisions use them.
- No LED part of `bCalibrateLEDs` (lamp on, `bCalibrateFindLedCurrent`, duty cycle), no IR fixed pattern, no
  `Corrections_*.txt` log (only with logging level > 1), no binned/four-line variants. Results are not stored in the
  scanner (TLB keeps them in memory/registry only, too).
- Same data-path differences as §8.7 (4 transfers in flight, 6 dropped per flush, no PicL 0x91/0x92).

### 9.8 What to expect on hardware [I]

Pass 1 reads 0 on all channels (as §8.9 at +10), so the offsets step +8 per pass until the dark level leaves the floor;
by TLB's own scale (37.3 counts per unit) the 300 target is about 8 units above the floor, so convergence in 3-5 passes
is likely if the floor lies between +10 and +66 (the most 8 passes can reach). If the means stay 0 after 8 passes the
search reports "NOT converged" with offsets near +66: then the AFE direction or the zero data need another look
(read the AFE back with PicM 0x85, a pure read) before anything else. The dark tables should be flat around 300 with
small per-pixel structure.

### 9.9 Allow-list

`darkcal::allowed()` = stage 4's list + `WINDOW` (reg 4 = 6, reg 4 = 0x3E; the latter is the stage-3 packet). The
only run-time packets are the offsets from `offset_request`, which clamps to ±255 and checks the result with
`is_offset_packet` (PicM address, 0x84, reg 5-7, value ≤ 0x1FF and ≠ 0x100, and the forbidden-byte/bootloader check);
the reg-6 acknowledge stays with `init::ack_request`. A `const` assertion covers `WINDOW`.

### 9.10 Hardware result (2026-12-05, F-135 Plus, LEDs off, no motion)

350 transfers on EP 0x86, none short, no timeouts; every write acked; clean-up and final probe clean.

| Pass | Offsets R/G/B | Means (first 6 px, 32 lines) R/G/B |
|---|---|---|
| 1-4 | +10 / +18 / +26 / +34 (all channels) | 0 / 0 / 0 |
| 5 | +42 / +42 / +42 | 71 / 199 / 116 |
| 6 | +48 / +44 / +46 | 354 / 290 ok / 294 ok |
| 7 | +47 / +44 / +46 | 286 ok / 292 / 294 |

- **Converged after 7 passes**, offsets R/G/B = **+47 / +44 / +46**. Positive offsets raise the output [C now: the
  §9.1 polarity is confirmed on hardware]. About 25-30 counts per offset step near the threshold.
- Fixed-pattern dark (128 lines, scan pixels 56..2055): R mean 271.4 (263-299), G 284.0 (277-311), B 286.4 (280-325).
  The scan pixels read slightly below CCD pixels 6-11 (second pass: black 286/291/293, scan 271/284/287 per line).
- Output: `work/captures/darkcal1/` (offsets, per-channel u16 dark tables, summary), log `work/captures/darkcal1.log`.

---

## 10. Stage 6: LED calibration

> **Reference since 2026-12-05: the original software's own calibration, captured with EP6 data
> (docs/re/capture-xp.md §8).** Where this section and the capture disagree, the capture wins. Corrections already
> applied in the code: lamp clock 2083333.3 on the Plus (periods 982 at init, **675** in the calibration; 2455 was
> the F-135 value), calibration window = the `DpiBase8_35` entry (reg 6 0xAFD, reg 4 6, reg 5 0x822, PicL 0x89 = 1,
> 1557-px lines, scan pixels from 57; O = 82 is this unit's EEPROM offset; since 2026-12-06 `dark-cal` and
> `led-cal` read O from EEPROM section A +0x1A at run time, before the init, with the read-only A4/A9 reads, and the
> window (reg 5 = 2000 + O) and line layout ((O − 6) × 1500 / 2000 px before the scan pixels) follow it;
> `darkcal::Entry::base8` refuses an O outside 7..120 or with 1994 + O not a multiple of 4), settle wait in seconds (≤ 5 s, not
> ms), init order and extras (FX2 0x8F, PicM 0x97, PicL 0xD0/0xD1; ResetFifos before the limits; motor stop after
> AFE), no window restore. The 2455-based numbers below (on-times 1763/978/474, ≤ 5 ms) are **superseded**.

Implementation: `crates/repak-lab/src/session/ledcal.rs`, command `repak-lab-cli led-cal [--out <dir>] [--dry-run]`.
It runs the stage-2 init, TLB's lamp-ready wait, the whole stage-5 dark calibration (§9, shared code), then the LED
part of `bCalibrateLEDs` 10020dc0: the current search, the duty-cycle rounds and the bright fixed-pattern pass; then the
LEDs off, stage 5's clean-up, a poll tick and the stage-1 probe. No film motion, nothing in the film path. Run on
hardware, converged: firmware.md §16.2 (HW-5).

Sources (TLB.dll): `bCalibrateFindCorrections` 10021590, `bCalibrateLEDs` 10020dc0, `bCalibrateFindLedCurrent`
1001e7b0, `bCalibrateFindLedDutyCycle` 1001ec90, `bCalibrateFixedPatternBright` 1001f550, `bDrvLampOn` 1002c5f0,
`sub_10020230` (densities), `sub_100203c0` (current limits), `sub_1001e020` (duty back-off), `CiConfigLight`
1000fc10/1000fd80/10010250, `CiConfigTest` 10010b60 (`WaitForLamp_*`). Constants were read from the image
(10065e80-10065eb8, 10065d40-10065d50, 1005d348) and the compares checked in the disassembly (1001e8da, 1001e92d,
1001e97a, 1001e9c8, 1001ee68-1001ef12) [C]. PicL side: NL050A [C where an address is given].

### 10.1 Which path TLB takes, and where the start values come from

- `bCalibrateFindCorrections` passes `full = option bit 0 | CiConfigLight::sub_10010250(light)`; the latter is true when
  more than 72000 s (20 h) have passed since `FullLightCorrections` (light config +0x30, a time stamp). `full = 0` uses
  the stored `Current_*` / `DutyCycleOpenGate_*` / `Gain_*` and only runs the duty rounds; `full = 1` searches the
  currents first [C].
- The light config (`CiConfigLight`, one per film type/resolution in `CiConfigScan`, ColNeg at +0xB8) is loaded from the
  registry only (`Light` keys, sub_1000fd80); the constructor defaults are currents 1, gains 0xD, offsets 0, duties 0,
  `FullLightCorrections` 0 [C]. We found no shipped registry values for it (an ASCII search of the extracted ISO finds
  `Current_R` / `DutyCycleOpenGate` only in the DLLs; an installer-created value is not excluded) [I, strong], so a
  fresh install runs the full path, and so do we (we keep no state).
- **The calibration EEPROM does not seed it**: section A holds identity, motor offsets/speeds and colour matrices;
  light `Gain/Offset/Current/DutyCycle` are registry-only (scanner-control.md §9, table "registry only") [C]. The
  backup in `work/eeprom-backup/` is not used.
- Film type: `CiScanner+0x374` = 1 after `bInit3` (constructor and bInit3 set 1, IR flag `+0x378` = 0) [C]; type 1 is the
  colour-negative case of `sub_10020230`. IR is off (`+0x378` = 0), so the IR channel is "done" from the start in both
  searches (1001e83a: state = (IR ? 0 : 2); 1001ec90: `local_90 = IR == 0`) and its current and on-time are 0. **IR is
  left out** (not needed for a visible-light calibration).
- Before the first calibration of a process TLB waits for the lamp temperature (`bLampTemperatureStable`, §7.3):
  250 ms checks, 300 s limit [C].

### 10.2 The numbers

| Item | Value | Source |
|---|---|---|
| Max current R/G/B (IR) | **F-135 Plus 4/20/20 (0)**, F-135 6/8/8 (0); with IR 8/24/24/8 (Plus), 8/8/8/8 | `sub_100203c0`; the model test is `CiScanner+0x2F8 == 0x44`, the byte `bInit3` 1002e910 uses as the address of its PicM 0xEF read (+0x2F9 is the PicL address of every lamp write) [C; that +0x2F8 always holds the PicM address is I, strong] |
| Densities D (film type 1) | R 0.144, G 0.4, B 0.715 (type 8: 0.1/0.25/0.25/IR 0.08; others 0/0.03/0) | `sub_10020230`, `pow(10, D)` via `_CIpow` 10049210 |
| Open-gate duty cap | 10^−D = **0.7178 / 0.3981 / 0.1928** | same, `param_1 = 1` takes the reciprocal |
| Film duty | open-gate × 10^D, ≤ 1.0 (`DutyCycle_R/G/B`) | end of 1001ec90 |
| Period | trunc(0xFFD × 1e6 / (2 × 833333.3)) = **2455**; unrounded 2455.80 | `bDrvLampOn`, §7.2 |
| On-time | **min(ceil(2455.80 × duty), 2453)**, duty clamped to 0..1 | `bDrvLampOn` 1002cd06-1002cdb8 |
| Saturation (current search) | brightest pixel > **0xFA00** (R, G), > **0xFFDC** (B) | 1001e8da, 1001e92d, 1001e97a |
| Duty target / window | scale to **63968**; accept **0xF9C0..=0xFA00** (63936-64000) | 10065d50, 1001ee68 |
| Lines per pass | 32, averaged per pixel (`bCalibrateAcquireAndAverageLines(.., 0x20, divide 1)`) | 1001e8a8, 1001edfd |
| Pixels measured | the **maximum** over scan pixels 56..2056 of the calibration line (CCD 0x3E..2061) | loops from `O − 6` to the line end |
| Gains | start 13 (`sub_100201d0(1.2)`); bump +1; error 0xDA when a gain is already > 0x3E | `bCalibrateLEDs` |
| Settle wait | `WaitForLamp_R/G/B` = 5.0 ms (constructor), scaled: enable rising → current/max × 5 × duty; else rise in current/max × 5 (× rise in duty if any), or rise in duty × 5; max over channels, truncated; **≤ 5 ms** | `bDrvLampOn` (wait at 1002ce43-1002ce5c), `CiConfigTest` 10010b60 (+0x90.. = 0x4014000000000000) |

### 10.3 Algorithm, exactly

1. Dark part as §9 (window reg 4 = 6, gains 13, offset search, fixed-pattern dark; the second dark pass's per-pixel
   128-line sums are kept for step 6).
2. Full path set-up: currents R = G = B = 1, open-gate duties = 1.0 × the caps (`bCalibrateLEDs`, full branch, then
   `sub_10020230(.., 1, ..)`).
3. **Current search** (`bCalibrateFindLedCurrent`): `bDrvLampOn(currents, duties)`; then each pass: (abort check)
   read 32 lines, for each channel still searching take the brightest scan pixel: above the saturation limit → state 2
   (saturated), else if current < max → current + 1, else state 1 (at the limit); `bDrvLampOn` again. When all three
   have a state: duty = cap × (c − 1)/c (cap / 2 for c < 3), `bDrvLampOn`, return. No pass limit in TLB; each pass raises
   a current or ends a channel, so at most max + 1 passes (Plus 21).
4. Gains 13 into the light config (the AFE already has 13; nothing sent).
5. **Duty rounds** (`bCalibrateLEDs` loop around `bCalibrateFindLedDutyCycle`), each round at most 32 passes; per round:
   duty = the stored open-gate duties, on-time history (last two) 0/0, confirm count 2. Each pass: read 32 lines
   (the first pass of a round measures with the lamp as the previous round left it); per channel:
   - not yet done: done if the brightest pixel is in 63936..=64000, or duty > 1.0, or the on-time just measured equals
     one of the two before (history updated); else duty × 2 if the brightest is 0, else duty / brightest × 63968;
   - already done: duty / brightest × 63968 anyway;
   - then if duty > cap: done, duty = cap + 0.001 (marks "short of light").
   (Abort check.) When all are done: flags = channels with duty > cap; any flag → the round ends; else confirm − 1 and,
   on the second all-done pass, the round ends; else wait 200 ms. Otherwise `bDrvLampOn(currents, duty)`.
   After the passes: duties clamped to the caps → `DutyCycleOpenGate_*`; with no flag also the film duties.
   Back in `bCalibrateLEDs`: no flag → done. Per flagged channel (R, G, B order): current < max → gain = 13,
   current + 1; else gain > 0x3E → **error 0xDA** (channel name, the brightest value), the calibration fails; else
   gain + 1. Then `bDrvPutCcdAtoDGains` (changed registers only), and if a current rose, every open-gate duty =
   cap × (c − 1)/c (`sub_1001e020`). Next round. TLB has no round limit (each round raises a current or a gain).
6. `CiScanner+0x390` = 1 if any gain ≥ 0x33 (meaning not traced). **Bright fixed pattern** (`bCalibrateFixedPatternBright`,
   `UseFixedPatternCorrection` on): read 128 lines **summed**; bb = mean of the sums over pixels 0-5, bs = over 56..2056
   (`sub_1001d4c0` divisor 1, checked: `push 1` at 1001f6c4); db/ds the same from the second dark pass. Per channel:
   - leak = (bb − db) × 65536 / (bs − ds) if bs > ds, kept only if 1..=699, else 0 → fixed-pattern config +0x40/+0x44/+0x48;
   - per scan pixel p: v = bright[p] − dark[p] − bb + db (u32), gain = 0 if v = 0 else min((125 << 32) / v, 0x3FFFF)
     → u32 tables +0x30/+0x34/+0x38 (16.16: 0x10000 = 1.0 ↔ 64000 counts per line after dark subtraction). The dark
     sums are buffer arrays 4-6 (`bCalibrateFixedPatternDark` reads its second pass to `param_6 + 4 × pixels`) [C].
   With the option off TLB fills 0x10000.
7. `bCalibrateEndDataFlow` stops the data flow (acquire off) and leaves the LEDs as they are; `bCalibrateAfter`
   1001dd80, which closes a calibration/scan session, calls `bDrvLampOff` when called with its "end" argument set or
   after an error (and in its other branch only under further state tests) [C].

### 10.4 Packets

All lamp writes are PicL WRITEs (Plus 0x40, F-135 0x20), acked `07 02 40 00`, then STATUS polls (§6.1). Order inside
`bDrvLampOn` is **0x80, 0x81, 0x82** (1002c697 < 1002cc26 < 1002cdf0) [C].

| Packet | When | TLB | PicL side (NL050A) [C] |
|---|---|---|---|
| `02 04 40 01 80 01` LED enable | first `bDrvLampOn` (enable cache `+0x29C` was 0) | `bDrvLampOn` | 0x3E4C: low nibble of the control word set (four enables); main loop sends the word |
| `02 08 40 05 81 B 00 R 00 G` currents | when a clamped current differs from its cache | `bDrvLampOn` (`{B, IR, R, 0, G}`) | handler 0x3E9C: data[2] → 0x68 (R), data[4] → 0x69 (G), data[0] → 0x6A (B), data[1] → 0x6B (IR), flag 0xCB.0; main loop 0x66BE: G and B index 25-byte tables at RAM 0x36/0x4F (`0x1D + 0x19`, `+ 0x32`) and go to light-board channels 1/2 (function_032), then function_014 0xEDA writes R and splits G/B values > 16 (bit 0x7E.0/1 set, value − 8) into two halves. No range check in the PIC; TLB's maxima (≤ 20) stay inside the 25-entry tables [C for the addressing, I for the meaning "current DAC"] |
| `02 0F 40 0C 82 {B, 0, R, 0, G, 2455}` on-times | every `bDrvLampOn` | `bDrvLampOn` | six words → RAM 0x6C-0x77, flag 0xB3.6, all channels and the control word re-sent (§7.1) |
| `02 06 44 03 84 0r gain 00`, r = 2-4 | after a bump, changed channels | `bDrvPutCcdAtoDGains` 100298b0 | AFE PGA (§9.1); ≤ 0x3F |
| `02 04 40 01 80 00` LED enable off | ours, first clean-up step | `bDrvLampOff` 1000c4d0 | 0x80 data 0 clears the enables. **[Corrected]** this alone left the LEDs on (§7.8); the clean-up must be §7.9's sequence starting with `81` zeros |

Examples (Plus): first lamp-on = `80 01`, currents `02 08 40 05 81 01 00 01 00 01`, on-times
`02 0F 40 0C 82 DA 01 00 00 E3 06 00 00 D2 03 97 09` (R 1763, G 978, B 474). Highest currents ever sent:
`02 08 40 05 81 14 00 04 00 14`.

### 10.5 Safety limits

- **Currents**: clamped to the model's maxima (TLB's), checked again on the packet (`is_lamp_packet`: R/G/B ≤ max, IR
  and byte 3 = 0, PicL address). **On-times** ≤ period − 2 = 2453 (TLB's cap: the light is never on for the whole
  period), IR and word 3 = 0, period exactly 2455. **Gains** ≤ 63. Anything else panics before it is sent.
- **Thermal**: the PicL regulates the light board itself; on a lamp temperature fault it raises flag 0x01, and its fault
  routine 0x19A6 clears the four current bytes 0x68-0x6B and the LED enables (`0x8C &= 0xE0`) and re-sends the control
  word [C]: a hardware-side interlock that switches the LEDs off by itself (it zeroes the currents, which is why it
  works; pic-firmware.md §8.3). On our side the poll ticks during every
  read (every 8 transfers, §8.3) stop the run on any condition in TLB's fault mask or flag 0x01; the LEDs are then
  switched off at once (first clean-up step). Warnings are printed only (TLB only reports them).
- **Warm-up**: TLB has no LED warm-up beyond the ≤ 5 ms `bDrvLampOn` settle wait and the once-per-process lamp
  temperature wait (§7.3), which we run before the dark part.
- **Time with light**: at most 21 current passes + 64 rounds × 32 passes of 33 lines (our bounds); realistic runs are a
  few dozen passes.
- Ctrl-C is not trapped: it would leave the LEDs lit until power-off (**[Corrected]** stage-2 init's 0x87 = 0 does not
  switch them off, §7.8/§7.9; the PIC's inactivity timeout does not fire either while we poll, and not at all after
  0x80 = 0, pic-firmware.md §8.4). Enter on stdin stops cleanly; the LEDs are only off if the clean-up is §7.9's.

### 10.6 Sequence (F-135 Plus; the F-135 uses 0x20/0x24)

| # | Step |
|---|---|
| 0 | stage-2 init (§6) with its probe |
| 1 | lamp-ready wait: poll ticks every 250 ms until lamp status bit1 / PicL flag 0x02 was seen and one more tick followed (≤ 1200 ticks) |
| 2-27 | §9.5 steps 2-26: dark set-up, data flow, window 6, gains 13, offset search, two fixed-pattern dark passes |
| 28 | current search (10.3 step 3) |
| 29 | duty rounds (step 5), gain writes |
| 30 | bright pass (step 6) |
| 31 | `02 04 40 01 80 00` LEDs off (every path). **[Corrected]** must become §7.9's lamp-off (`81` zeros, `82` zeros, `80 00`, READ 0x83 bit 4) |
| 32-36 | EP6 cancel, acquire off, reg 4 = 0x3E, ResetFifos (§9.5 27-31) |
| 37-38 | poll tick, stage-1 probe |

### 10.7 Output (`--out <dir>`)

Created before any USB access, never overwritten: `light.txt` (Offset/Gain/Current/DutyCycleOpenGate/DutyCycle as TLB
would store them), `bright_r/g/b.u32` (2000 LE u32, 16.16), `dark_r/g/b.u16` (as stage 5), `summary.txt` (every pass,
results, table statistics, stop reason). The command fails after writing if it stopped, failed (error 0xDA or our
bound) or did not converge.

### 10.8 Deliberately different from TLB, and left out

- Bounds TLB does not have: 32 current passes, 64 rounds (the loops end earlier by construction).
- The lamp-ready wait runs before the stage-3 set-up writes (TLB: after `bInit3`, before `bCalibrateStartDataFlow`);
  none of those writes touches the temperature loop [I].
- LEDs switched off right after the calibration, before the data-flow end (TLB: in `bCalibrateAfter`, after it); 0x80 = 0
  is sent even if our cache says off. **[Corrected]** 0x80 = 0 alone did not switch them off (§7.8); see §7.9.
- No IR (§10.1), no `bCalibrateFixedPatternIrLag`, no binned/four-line variants, no normal (stored-values) path, no
  registry or time stamp, no `Corrections_*.txt` log. The front-panel LED and client callbacks are not modelled.
- Results stay in files; nothing is written to the scanner (no EEPROM, no PIC data EEPROM).
- Floating point: TLB computes in x87 extended precision, we in f64; an on-time could differ by one count at a ceil
  boundary [I].

### 10.9 What to expect on hardware [I]

- Dark part as §9.10 (offsets near +47/+44/+46).
- Then the LEDs come on: a dim light through the film gate at currents 1, getting brighter pass by pass as the
  currents step up; colour roughly white to blue-ish as B (cap 19 % duty, limit 20) climbs furthest. Light pulses at the
  line rate (~1.5 ms) and should look steady. **[Corrected by the 2026-12-05 run]** the on-times had no measurable
  effect (§7.9); the light behaved as steady, set by the currents alone. The current search likely ends within 5-21 passes; G or B may reach
  saturation early (the CCD is most sensitive in G).
- R (limit 4 on the Plus) is the most likely to end at its current limit and need gain bumps (+1 code ≈ +1.6 % near code 13, up to ≈ +4 % near 50).
  Error 0xDA would mean R cannot reach 64000 even at gain 63: then the light path or the limit is wrong; stop and look.
- Final brightest pixels near 63968; bright gains around 1.0-1.3 across the line (lens fall-off at the edges).
- Light-board temperature should stay within the warning band; a warning is printed, a fault stops with the LEDs off.
- Data: each pass ≤ 26 transfers; whole run typically < 150 passes → < 30 MB.

### 10.10 Allow-list

`ledcal` adds no fixed table: the enable packets are stage 3's (`LAMP_ON[0]`, `LAMP_OFF`). Run-time packets come only
from `currents_request` / `timings_request` (checked by `is_lamp_packet`) and `gain_request` (checked by
`is_gain_packet`), plus stage 5's `offset_request`. A `const` assertion checks the command bytes/addresses of the
run-time packet shapes against the forbidden list and the bootloader addresses.

### 10.11 Guide-threshold step (before any LED is lit)

Why: the film-guide sensors (PicL ADC channels 0 and 2) are compared with thresholds the PicL loaded from its EEPROM at
power-up; on this unit they are 230 / 211 while the empty gate reads 164 / 174, so the PIC reports "film in the
guides" forever (analysis: pic-firmware.md §3.2, rows 0x92 / 0x95). The step lowers them in the PIC's RAM only; they
last until the PicL loses power. Nothing is written to EEPROM, and TLB never does this (its 0x92 only lowers them after
22 decoded DX frames).

Sequence (`dxdiag::set_thresholds`; `led-cal` runs it right after the init, `dx-diag --set-thresholds` alone after the
PicM ping; the film path must be empty, the LEDs are off):

1. EEPROM bytes 2..9: `WRITE 0x0B = addr` + STATUS polls + `READ 0x07` (the existing diagnosis reads).
2. 16 usable `READ 0x93` samples (at most 32 attempts, 20 ms apart; the not-ready error reply is reported and retried).
3. Skip, reporting why (the LED calibration carries on), if fewer than 8 samples, EEPROM[2] is 0x00/0xFF, a guide
   channel spreads by more than 6 between its samples, its minimum is below 124, or no new threshold is below the
   current one.
4. Per guide channel with minimum E: T = E - (E >> 3), kept within [108, E - 8]. A channel whose T is not below its
   current threshold keeps it. (Kodak's own rule uses the brightest reading and 1/16, leaving about 10 counts; run 5
   shows the empty level drifting by about 7, so the margin here is about 20.)
5. One `WRITE PicL 0x95`, 8 bytes: EEPROM 2..9 with bytes 6 and 8 replaced, e.g. EEPROM `83 93 58 3F E6 F3 D3 C7` and
   readings 164 / 174 give `02 0B 40 08 95 83 93 58 3F 90 F3 99 C7`, then STATUS polls. The only builder is
   `dxdiag::set_levels`; a compile-time check pins it to command 0x95 on PicL, accepted by the allow-list, while 0x92,
   0x94, 0x0A and 0x08 stay refused (0x08 joined the forbidden list: it drives the DX pots and writes EEPROM 0x13/0x14).
6. 50 ms later PicL reg 2 (up to 10 reads, 20 ms apart) should show flag 0x20 (two type-8 "uncovered" events queued).
   Drain `READ 0x90` (at most 8 reads, until the queue is empty), send the acknowledge `02 05 40 02 06 00 20` only if
   reg 2 showed the flag (the usual reg-6 rule), STATUS polls, then one more 0x90 and one 0x93.
7. Confirmed if 0x90 byte 3 & 0x30 == 0 and the 0x93 readings of channels 0 and 2 exceed the new thresholds. Not
   confirmed is reported (console and `summary.txt`), not fatal, not retried. A transport or write failure ends the
   run like any other command error (LEDs off path).

Expected on hardware: [I] reply to the 0x95 write as for any write; flag 0x20 set within one sample round (a few ms);
after the acknowledge the first 0x90 byte 3 reads 0x00 instead of 0x30.

## 11. Stage 7: film scan (`scan`, v1)

`repak-lab-cli scan --out <dir> [--res 16|8] [--film neg|pos|bw|bw-c41] [--max-seconds N] [--dry-run]`, module
`session/scan.rs`. Version 1 covered one case: colour negative, Base 16 (2000 px across the frame), one strip, F-135
Plus (the scan was captured only on that model; another model stops after the init). §11.1-§11.8 describe that case;
§11.9 the other resolutions and film colours (phase A of the modes task). Everything sent is either in the run-5 capture of the original's scans
(docs/re/capture-scan.md §2-§3) or already sent by the earlier stages. The values TLB computes at run time are
computed the same way (capture-scan.md §9); none of them is copied from the capture.

### 11.1 Inputs read at run time

| Value | From | This unit |
|---|---|---|
| Base-16 CCD start offset O | EEPROM section A +0x20 (`eeprom::read_all`, first CRC-good copy, primary then backup) | 81 |
| MotorSpeed (Base 16) | section A +0x22 | 5780 |
| MotorAdjust (Base 16) | section B +0x18, clamped to 900..1100 as TLB does | 1014 |
| motor speed word | trunc(MotorSpeed × MotorAdjust / 1000), clamped to 1000..32766 | 5860 = `A5 E4 16` (= run 5) |
| scan on-times | per channel min(ceil(p × min(1, open-gate duty × 10^D)), trunc(p) − 2), D = R 0.144, G 0.4, B 0.715, p = 0xFFD × 10^6 / (2 × 2 083 333.3) = 982.32 | from this run's corrections |
| correction tables | dark (128-line average) and bright (16.16 gain to 64 000) per scan pixel, from this run's corrections | |
| NegMatrix | section A +0x26, 30 f32 (3 rows × 10), for the colour path (§11.8) | diagonal 0.297 / 0.299 / 0.322, constants 176 / 457 / 650 |

The EEPROM is read before the init with the same A4/A9 reads as `eeprom-backup` (read-only). The drag variant
(MotorAdjustDrag) is not used: TLB takes it only for scan controls with the film-drag flag.

### 11.2 Corrections at Base 16

`darkcal::Entry` describes a resolution entry (H, P, O, integration, four-line mode); `Entry::base8(O)` (Base-8
Offset from the EEPROM) is the one `dark-cal`/`led-cal` use, `Entry::base16(O)` the scan's (`Entry::BASE8` = this
unit's O = 82, for dry runs and tests). At Base 16 the calibration window is FPGA reg 4 = 6 and reg 5 =
H + O = 2081 only: the run-5 corrections send no reg 6 (the integration stays at the set-up's 0xFFD) and no PicL 0x89
(no four-line mode). Calibration lines are P + (O − 6) = 2075 px (6225 samples; **[corrected, modes task]** the rule
is (O − first) × 1500 / 2000 only in four-line mode, else O − first, first = 3 when binned; the earlier "(O − 6) × P /
H" gave the same at Base 8 and 16 but not at Base 4), as the capture's markers
show; the scan pixels are 75..2075 of them, i.e. CCD pixels O..O + 2000, the scan window. Every 0x82 carries period
982. The rest is `led-cal` unchanged (guide-threshold step, set-up, lamp-ready wait, dark-offset search, both
fixed-pattern dark passes, LED current search, duty rounds, bright pass), run through `ledcal::calibrate`.

Replay check (`led_cal_base16_replays_run5`, against the decoded run-5 corrections 313.8-335.4 s): the first 77
comparable writes are identical: the window, the dark-offset search to 0x2F / 0x2C / 0x2E, both fixed-pattern passes,
the current search to R 4, G 7, B 5 and the first duty passes. The second duty pass then sends G on-time 0x175 where
the original sent 0x174: our test extract picks a slightly different 32-line window than TLB (which drops two ring
chunks after each flush), the same 0.1-0.4 % effect capture-scan.md §9.1 found for R.

### 11.3 Sequence

From the end of the corrections, in the captured order (run 5, 335.36 s and 347.94-409.27 s):

1. End of corrections: cancel the calibration transfers, reg 0 = 0x0060, ResetFifos, **reg 4 = O** (scan window;
   reg 5 = H + O stays), 0x82 with the scan on-times (`bDrvLampOn`: the LEDs stay enabled, the currents are unchanged,
   so no 0x80/0x81; the settle wait follows TLB's rule for the rise in duty), reg 9 = 0x0014.
2. Forced poll pass: PicL reg 2, 0x90, 0x83, 0x84, 0x88, FX2 STATUS, PicM reg 2 (a pending interrupt is acknowledged
   with exactly the flags read).
3. ResetFifos; 0x82 with the scan on-times (if the LEDs were off: 0x80 = 1 and the currents first, then the ≈ 5 s
   settle the original showed before scan 2).
4. `A5` motor speed, `A0` motor run, reg 9 = 0x0214, 16 EP6 transfers of 0x5000 queued, reg 0 = 0x0061.
5. Data (11.4). After the first poll tick: reg 9 = 0x0215.
6. Stop path (11.5).

Left out against the original: PicL 0x91 (DX start; only needed for edge-code reading, and its partner 0x92 may write
the PicL EEPROM), PicL 0x92, the CLEAR_FEATURE(ENDPOINT_HALT) on EP 0x86 that TLB sent before scan 1 only, and reg 9 =
0x0310 during the corrections. Replay check (`scan_replays_run5_scan1`): fed this unit's EEPROM backup, film duties
reconstructed from the captured on-times and the first 1000 lines of the captured scan-1 stream, our writes from the
end of the corrections to the end of the stop path equal the original's 20 writes, apart from the listed differences,
the interrupt acknowledges and the original's error LED after its sync loss.

### 11.4 Data

- Lines are 6000 samples (2000 px × R, G, B, 16-bit LE). The stream starts one sample before the first marker; the
  reader skips to the first sample with bit 0 set (within the first line, else it stops at line 0), then requires
  **bit 0 of the first sample of every line**. A missing marker stops the scan at once and reports the line number
  (no resynchronisation in v1; TLB reports `EC_DRV_LostSync` there). FX2 STATUS bit 1 is not relied on.
- 16 transfers stay queued (each completion re-queues one): run 5's sync losses came from gaps between transfers
  with only one in flight.
- A poll tick (FX2 STATUS, interrupts and their acknowledge, lamp reads) every 64 transfers (≈ 0.24 s); a fault ends
  the scan.
- Film detection on the dark/bright-corrected G mean of each line (corrected = (raw − dark) × bright / 65536, 0..65535):
  thresholds white 61 000 / film 54 000; at the third line, if it is above the film threshold, both are re-based: white
  = mean of lines 0-2 − 100, film = white − 7000. Film start = first line below film; film end = after the start, the
  first line at or above white. Lines from film start (inclusive) to film end (exclusive) are kept.
- Bounds: film end; 150 000 lines (strip capacity; TLB's value not decoded, ≈ 1.76 m of film at ≈ 85 lines/mm); no
  film within 10 s (TLB's `NoFilmTimeOut` default not found; **[corrected 2026-12-10]** it is 60 s, §11.12); `--max-seconds` (default 360, at most 900); Enter; 5
  data timeouts of 1 s; a transfer bound derived from the line bound.

### 11.5 Stop path

Runs on every path once the init has completed (end of film, any bound, user stop, marker loss, command or EP6
error), every step attempted even if an earlier one failed: cancel the EP6 transfers, reg 0 = 0x0060, LEDs off
(`lamp::switch_off`: 0x81 currents 0, 0x82 on-times 0, 0x80 = 0, then 0x83 until bit 4), ResetFifos, `A2` motor stop,
reg 9 = 0x0217 (and 0x011B after a marker loss, as the original after its sync loss). Then one poll tick and the
stage-1 probe. The original's stop order is acquire off, LampOff (0x80 = 0 only), ResetFifos, 0x92, motor stop; ours
adds the currents/on-times zeroing (§7.9) and leaves out 0x92.

### 11.6 Output

A scan writes one packed roll, a `.fx35` file (§11.13): the raw image plane `strip.raw` (u16 LE as received, marker
bit included, lines × 2000 px × R, G, B, from film start) stored as the zstd entry `strip.raw.zst`, and `scan.toml`
(EEPROM values, window, period, corrections, on-times, speed, end reason, line counts, timings; §11.14). No
quick-look picture is made any more (the `strip.png` of earlier versions is gone, 2026-12-11); the GUI and `frames`
render from the roll.

The roll also keeps the scan's correction tables (`dark_r/g/b.u16`, `bright_r/g/b.u32`, 2000 LE values each, as
`led-cal`) and the unit's NegMatrix (`negmatrix.txt`: three rows of ten values that read back to the same f32), and
the scan then runs the framing below on the roll it has just written (a framing failure does not fail the scan).

### 11.6a Frames (`frames <roll.fx35>`, offline)

`crates/repak-lab/src/frames.rs` implements TLB's post-scan framing (rules: `docs/re/capture-scan.md` §10); the
CLI side (`crates/repak-lab-cli/src/frames.rs`) only reads the roll and writes files, so it runs on any packed roll
without a scanner.

`repak-lab-cli frames <dir> [--tables <led-cal dir>] [--eeprom <eeprom-backup dir>] [--out <dir>] [--kodak12]`.

1. Tables: the scan's own if present, else `--tables <led-cal dir>`, else per-pixel gains from the strip's film base
   (99.5th percentile of every 8th line, no dark subtraction). NegMatrix: `--eeprom <dir>` (section A from an
   `eeprom-backup` directory, first CRC-good copy) if given, else the scan's `negmatrix.txt`; without either the
   command stops (scans before 2026-12-06 did not save it: use `--eeprom work/eeprom-backup`).
2. One pass over `strip.raw`: registration, the framing statistic per 8 lines from the 16-bit correction (255 −
   8-bit mean for negatives; unchanged by the colour path), and TLB's 14-bit corrected values of every 8th line /
   4th pixel for the display step.
3. `frames::find`: peak threshold, tuned for nominal-length runs, nice pictures, frames between them, extrapolation
   to both ends, blind placement if nothing is found. Every frame is TLB's fixed rectangle: 3000 lines from the
   found start, all 2000 pixels.
4. Output `<stem>_frames/` beside the roll (or `--out`): `frame_NN.tif` (16-bit RGB, 3000 × 2000, film travel
   along the width; the display value of §11.8, linear in density, one mapping for the whole roll; with `--kodak12`
   TLB's 12-bit output × 16 instead), `frame_NN.png` (8-bit, 1/4 size, gamma 1/1.6) and `frames.toml` (tables and
   matrix source, the display step's film base and span, threshold, skip, run count, and per frame first and last
   line, first and last pixel, how it was found). Lines are registered lines counted from the first stored line of
   `strip.raw`.

### 11.7 Not verified, and what to watch on the first hardware scan [I]

**Verified since** (firmware.md §16.2, HW-6, 2026-12-09): Base 16 corrections converged, 9043 transfers without a marker
loss, the scan ended on `FilmEnd`, and the user stop left motor and lamp off. The list below predates that.

- The corrections at Base 16 have only been replayed up to the duty search; the full run converging at Base 16 is
  unverified (run 5 shows the original converging with currents R 4, G 7, B 5, AFE gain R 0x20).
- Film detection thresholds on our corrected scale: the open gate at the scan on-times clips at 65535 after
  correction, film base (raw G ≈ 28 600 in run 5) is far below; the film end needs the gate to read open again
  right after the film.
- Whether 16 queued transfers and a poll tick every 64 transfers keep the stream free of marker losses natively.
- Watch: the motor starts only after the corrections; the LEDs go dark and the motor stops at the end (also after
  Enter); the progress lines show `markers ok`; scan.toml's end reason.

### 11.8 Colour: TLB's part and ours (`crates/repak-lab/src/colour.rs`)

`strip.raw` is never altered: it holds exactly what the scanner delivered. The positive in the GUI and in
`frames` follows TLB's own colour-negative path (docs/re/scanner-control.md §9.5) as far as it is decoded, then one
small display step of ours. No correction that TLB does not make is added; a hardware problem shows in the output
as it is (e.g. the red-LED line-to-line flicker of capture-scan.md §5.5, which turned out to be a 12 V supply on a
15 V scanner).

| Step | Whose | What |
|---|---|---|
| 1. correction | TLB (`CiList::sub_100246d0`) | x = min(16383, (raw −sat dark) × (bright >> 2) >> 16): 14 bits. TLB's per-channel black-level leak term is not applied (our tables do not carry it) |
| 2. density LUT | TLB (`sub_1000dfc0`, K = 3500) | D = LUT[x], LUT[0] = 16383, LUT[i] = trunc(3500 × log10(16383 / i)) |
| 3. NegMatrix | TLB (`bReadMatrix_3x10_2`) | out_k = clamp(trunc(f32(Σ m_kj · term_j + m_k9 + 0.5)), 0, 4095) with terms R, G, B, R², G², B², RG, RB, GB of the densities; the unit's matrix from the EEPROM: 12-bit output |
| 4. display | ours | base = step 3 applied to the film base (per channel the 99.5th percentile of x over the strip: clear film between frames); span = 99.5th percentile of out − base over all samples and all three channels together; x_k = clamp((out_k − base_k) / span, 0, 1) |
| 5. encoding | ours | TIFF: 16-bit x (linear in density); PNG: x^(1/1.6) in 8 bits. `--kodak12`: TIFF = step 3's output × 16, no display step |

Why step 4 exists: TLB hands step 3's output to Kodak's Ansel scene balance and ICC profiles, which are not decoded.
Step 3's output still carries the film-base density that the matrix constants put back (≈ 230 / 511 / 705 on scan2),
so a viewable positive needs it removed. Step 4 removes exactly the film base's own value per channel and scales all
channels alike; it does no per-channel stretch and no white balance, so casts that Ansel would balance stay visible.
Bit-exactness of steps 1-3: same operations and order as the disassembly; TLB's x87 code keeps a², b² and the sum in
extended precision where we use f64, so a value at an exact rounding boundary could differ by one count [I].

Checked on scan2 (no saved tables or matrix: `frames work/captures/scan2 --eeprom work/eeprom-backup --out
work/captures/scan2/frames_tlb`): the same 38 frames as before (framing unchanged); against the earlier per-channel
stretch, R is about 5 % lower and B about 4 % higher in the 8-bit previews, G unchanged, i.e. a slightly cooler
rendering; the images are otherwise alike.

### 11.9 Scan modes: `--res` and `--film` (phase A)

Values and sources: docs/re/capture-scan.md §11. Code: `session/mode.rs` (`Resolution`, `FilmType`, `Mode`),
`darkcal::Entry` (`base4` / `base8` / `base16`, `with_ir`), `Unit::entry_at` / `speed_at`, `ledcal::Outcome::with_film`, `colour::Path` / `Render`.

| | Base 16 (default) | Base 8 | Base 4 |
|---|---|---|---|
| status | v1, captured | supported; values by TLB's rules, only 0x52 and 0x2BC3 not captured | **refused** (binned bit never captured) |
| corrections window | reg 4 6, reg 5 H + O | reg 6 0xAFD, reg 4 6, reg 5 H + O, PicL 89 01 (= run 4) | — |
| calibration line / scan pixels | P + (O − 6) / 75.. | P + (O − 6) × 3/4 / 57.. (O = 82) | — |
| scan window | reg 4 = O (0x51 here) | reg 4 = O (0x52 here); reg 5, reg 6 and 0x89 stay from the corrections | — |
| 0x82 period | 982 | 675 (the run-4 calibration period) | — |
| motor speed | Speed[2] × Adjust (B +0x18) = 5860 | Speed[1] × Adjust (B +0x10) = 11203 = `A5 C3 2B` | — |
| scan line | 6000 samples | 4500 samples | — |
| stagger, frame length / pitch | 8, 3000 / 3206 | 6, 2250 / 2405 | — |
| line bound | 150 000 | 112 523 (same film length) | — |

| | neg (default) | pos | bw | bw-c41 |
|---|---|---|---|---|
| light config, D | ColNeg, .144 / .4 / .715 | ColNeg (same corrections) | BnW, 0 / .03 / 0 | BnW_C41, .1 / .25 / .25 |
| scan 0x82 | film duties | film duties, then a second 0x82 with the open-gate duties (end of corrections and before the motor) | film duties | film duties |
| film detect white / film | 61000 / 54000 | 61000 / 54000 | 63500 / 61500 | 61000 / 54000 |
| framing statistic | 255 − mean | mean | 255 − mean | 255 − mean |
| quick look / frames | TLB path + display step | **ours**: linear transmission (corrected / 16000, no inversion); TLB's PosMatrix + `ColRev` path is decoded since 2026-12-21 (ansel.md §16, `render::slide`: the app's Kodak colour for slides) | as neg, then grey (mean of R, G, B) | as bw |

`--ir` (Scratch Removal) and `--res 4` are refused before any file or USB access, with a message naming the XP
capture they need (capture-scan.md §11.4). `scan` writes the mode into scan.toml `[mode]` (resolution 4/8/16,
film neg/pos/bw/bw-c41, ir; §11.14); `frames` reads it (a scan.toml without `[mode]` is an error) and takes P,
stagger, frame length, pitch, framing polarity and the colour path from them. `strip.raw` stays exactly as received
(P × 3 samples per line).

Tests (no hardware): `darkcal::resolution_entries` (B4/B8/B16 windows, line pixels, black pixels, stagger; Base 4's
window refused), `ledcal::film_caps_and_duties` (B&W and B&W C41 caps and film duties), `scan::base8_plan_values`
(Base-8 plan: run-4 calibration window, reg 4 = 0x52, period 675, `A5 C3 2B`, 4500-sample lines, Base 4 refused),
`replay::scan_fake_device_modes` (Base 8 on the fake device; positive's two 0x82 at both places; linear quick look),
`mode::film_values_and_scan_txt`. The run-4, run-5 and scan-1 replays are unchanged.

Not verified on hardware [I]: everything of Base 8 after the corrections (scan window 0x52, motor 0x2BC3, 4500-sample
lines, the film speed matching the line rate), the corrections and film detection for B&W / B&W C41, and positive
film's second 0x82. Captures 2, 4 and 5 of capture-scan.md §11.4 would verify them 1:1. **Since then:** Base 8 with IR
runs on hardware (§11.9b), and B&W film scans at Base 16 (pic-firmware.md §10.4). No hardware result is recorded here
for B&W C41 or positive film.

### 11.9a Base 4 with the IR lane (`scan --res 4 --ir`, phase B/C, 2026-12-08)

Built from the run-6 PSI capture (Kodak PSI scanning a colour-negative strip at Base 4 with Scratch Removal;
`work/captures/run6-psi`, analysis work/reports/psi-capture.txt §1-§3) and TLB's IR branches (`bCalibrateFindLedCurrent`
1001e7b0, `bCalibrateFindLedDutyCycle` 1001ec90, `bCalibrateLEDs` 10020dc0, `bCalibrateFixedPatternIrLag` 1001fb80,
`sub_1001e020`, `sub_100203c0`, `bDrvLampOn` 1002c5f0). Run 6 is the only Base-4 capture and it has IR on, so Base 4 is
built only as that mode: in the code `Resolution::Base4` implies the IR lane (`Resolution::ir`). **Refused** (nothing
sent): Base 4 without IR (reg 6 0x753, reg 0 0x62/0x63, period 450, A5 0x6277, 3000-sample lines: never captured), IR at
Base 8 / 16 (reg 6 0x850 / 0x9C2, IR speeds and 0x91 words: never captured), and Base 4 with positive, B&W or B&W C41
film (positive's second 0x82 and the IR density .08 configs: never captured at Base 4).

| step | packets (this unit) | source |
|---|---|---|
| DX start before the warm-up | PicL `91 C5 00 01` (the IR word) | run 6 29.357 s; `bCalibrateBefore` +0xB0 |
| calibration window | reg 0 0x160 (IR mode), reg 6 0x4E2 (IR integration), reg 0 0x162 (binned), reg 4 3, reg 5 0x411 (H + O) | 50.996-51.051 s |
| data flow, dark-offset search | ResetFifos, reg 0 0x163 (acquire), reg 0 0x63 (IR mode off), gains 0x0D, offsets; lines 1038 × 3 | 51.07-52.28 s |
| fixed-pattern dark | reg 0 0x163 (IR on), 2 × 128 lines of 1038 × 4 (R, G, B interleaved, then the IR plane) | 52.366 s |
| LED current search | `80 03`; `81 {B, IR, R, 0, G}` from 1/1/1/1; `82` period 300, IR on-time; IR-mode ceilings R 8, G 24, B 24, IR 8; IR stops above 0x9C40 | 52.94-59.62 s |
| duty rounds | IR target 39 968 (accept 0x9C00..0x9C40); IR flagged only if short of light **and** its max < 10 000 | 59.99-62.83 s |
| bright pass, IR-lag pass | 128 lines; then `80 02` (visible off, IR on), `82` with the scan on-times in all fields, 128 lines | 62.98, 63.28 s |
| end of corrections | reg 0 0x162 (acquire off), ResetFifos, reg 4 0x29 (O = 41), `80 03`, `82` scan on-times (settle 3.0 s: visible lane rising) | 63.62-63.70 s |
| scan | A5 `19 4B` (MotorSpeed_Ir 19225 × MotorAdjust_Ir 1000, section A +0x18 / section B +0x0C), A0, reg 0 0x163, `91 C5 00 01` | 66.73-66.91 s |
| stop | reg 0 0x162, our LED-off (81 0, 82 0, 80 00), ResetFifos, A2 | 91.09-91.24 s |

Code: `darkcal::Entry::base4` (IR entry, `planes()` 4, `acquire()`), `darkcal::control_request` (only the four captured
reg-0 values), `ledcal::lamp_on_lanes` (0x80 = visible | IR << 1 on change, per-lane rising for the settle, 0x81 when
any current changed, 0x82 always), `ledcal::is_lamp_packet` (an IR current only with the IR ceilings, an IR on-time only
at the IR period 300), `ledcal::Ir` (IR current, duties, max, IR bright table, IR-lag tables).

Data: a scan line is 4000 samples (1000 px R, G, B interleaved, then the IR plane; marker on sample 0). The scan hands
the whole line to the sink; `job` writes the first 3000 samples to strip.raw and the IR plane to **strip-ir.raw**, each
byte for byte, so every existing reader of strip.raw is unchanged. Tables beside them: dark_ir.u16, bright_ir.u32
(IR plane, same rules as the visible ones; TLB builds them in its `+0x378` branches) and irlag_r/g/b.u16 (the visible
planes' response to the IR LED alone, minimum shifted to 300). The colour path does not use IR; the opt-in cleaning
(`frames --ir-clean`, `ir`) is docs/design/ir-clean.md. Registration [V run 6]: G +4, B +8 lines after R; IR 2 lines
before R. **Correction 2026-12-09** [V b4ir-1, ir-clean.md]: in our stored files the IR defects line up with R strip
line j itself (offset 0, ≈ −0.4 line), i.e. strip-ir.raw line j belongs to registered line j; the "2 lines before"
does not hold for strip.raw / strip-ir.raw as written.

Deliberate differences from run 6 (`replay::scan_base4_ir_replays_run6_scan1`, all other writes equal in order and
value): our scan start repeats ResetFifos and the 0x82 (TLB's order in run 5 and run-6 scan 2; PSI's scan 1 skipped
them right after its corrections); no second `91 C5` near the film end (scan 1 only, not traced); never 0x92; our
LED-off zeros currents and on-times first; front-panel reg 9 values are ours (run 5's).

**Calibration replay against run 6** [V replay, 2026-12-09; `replay::led_cal_base4_ir_replays_run6`]: our `led-cal`
at the IR entry (Offset 41) fed, pass by pass, the captured EP6 lines of PSI's corrections (extract
`work/agent_base4-cal-replay/run6cal.py`: one pass per ResetFifos, 1038-px lines, 3 planes while reg 0 has the IR bit
clear (the dark-offset search), 4 planes from the 0x163 before the fixed pattern; first 32/128 lines after two
dropped transfers). All 156 writes from the window (reg 0 0x160) to the end of the IR-lag pass are equal in order and
value (window, data-flow start, gains, 7 offset passes to R/G/B 0x30/0x2D/0x2F, both fixed-pattern passes, the whole
current search with the IR lane to `81 09 04 04 00 0E`, duty round 1, G short of light → `81 .. 0F`, round 2, bright
pass, `80 02` + the scan on-times, IR-lag read), except three 0x82 on-time words one count apart in round 1 (G at
114/117, IR at 123): an on-time at a rounding edge depends on which 32 lines are averaged (for G at 60.59 s, 109 of the
2016 32-line window pairs in the capture give TLB's 119, the others our 120; the last-32-lines rule of run5cal.py
gives the first of them at write 111 instead). Finding: PSI's own bright pass had **B clipped** (128-line average up
to 65534; 381 of 1038 pixels at or above 0xFE00) and TLB kept that B table; our clip check (`CLIP_LEVEL`, ours) would
stop there, so the test holds B just below the clip level in that pass to replay the IR-lag pass (deliberate
difference, kept). Our end differs as everywhere: LED-off, then acquire off (0x60), where PSI goes on into the scan.

Not verified [I]: the IR bright table formula detail; the film speed vs line rate (run 6 geometry: 677 lines/s ≈ 2 ×
IR integration).

**First hardware scan, 2026-12-09** [V hardware, F-135 Plus, our own FX2 firmware, release CLI; work/captures/b4ir-1]:
a short Fuji 200 strip. Corrections converged: offsets R/G/B 48/46/48, currents 4/15/8, open-gate duties
0.533/0.383/0.154, scan on-times 223/289/240 at period 300; IR current 4, open-gate duty 0.811, scan on-time 244. Data
9.36 s, 3026 transfers, 0 timeouts, markers all ok, `FilmEnd` (6442 lines stored, ~690 lines/s); colour strip and 4
frames correct. strip-ir.raw (1000 samples per line, 7534..40206, mean 32944): no picture content, every scratch, dust
speck and hair of the strip dark against the base, i.e. the defect map ICE works from (preview without the IR
dark/bright correction: work/b4ir/ir_preview.py). DX: chip 6/6 valid 35-3; our decoder (§11.10.1) read nothing from
dx-raw.csv: at Base 4 the film moves ~3.3 × faster, so the 4.8 ms sampling leaves one or two samples per bar (the chip
samples every ~1 ms). The calibration replay against run 6 is done (above). IR cleaning: docs/design/ir-clean.md
(2026-12-09).

### 11.9b The IR lane at Base 8 and Base 16 (`scan --res 16|8 --ir`, 2026-12-09)

User decision 2026-12-09: Scratch Removal at every resolution. Every IR packet *kind* is now proven on hardware by the
Base-4 scan above; Base 8 / 16 differ only in values, all derived from TLB's per-resolution tables and the rules of
§11.9a. None of them is captured. Labels: [C] TLB code / config tables (capture-scan.md §11.1, §11.3, §9.4), [E] this
unit's EEPROM, [R] external reference, [I] inferred.

| value | Base 8 + IR | Base 16 + IR | label |
|---|---|---|---|
| IR config integration, FPGA reg 6 (Plus; F-135) | 0x850 (0x913) | 0x9C2 (0xC1A) | [C] `CiConfigScan` IR configs +0x28, `bSetF135` |
| calibration window (`bDrvPutCcdFpgaSettings` order, each on change) | reg 0 0x160, reg 6 0x850, reg 4 6, reg 5 H + O, PicL 89 01 | reg 0 0x160, reg 6 0x9C2, reg 4 6, reg 5 H + O | [C] run-6 order without the binned bit; 89 01 as run 4 |
| reg 0: acquire on / IR off in the dark-offset search / acquire off | 0x161 / 0x61 / 0x160 | 0x161 / 0x61 / 0x160 | [C] shadow 0x60 \| IR 0x100 \| acquire 1 (§11.1) |
| calibration line | 1557 px × 3 (search) / × 4 | 2075 px × 3 / × 4 | [C] as visible, IR plane added |
| 0x82 period / on-time cap (bDrvLampOn with the IR integration) | 510 / 508 | 599 / 597 | [C] formula; Base 4's 300 [V] |
| LED ceilings, IR target 39968, IR-lag pass, IR flag < 10000 | as Base 4 | as Base 4 | [C] not resolution-dependent (sub_100203c0 takes only the IR flag) |
| scan line | 6000 samples (1500 px × 3 + IR plane) | 8000 (2000 × 3 + IR plane) | [C 10032d90] |
| motor speed MotorSpeed_Ir × MotorAdjust_Ir / 1000 (this unit) | 7405 × 1000 → `A5 ED 1C` | 4739 × 1000 → `A5 83 12` | [C 1002e655 + E] |
| PicL 0x91 IR word | 0x4D | 0x31 | [C+R]: TLB's 118.5 formula with the IR integration; equals the reference's measured words and gives run 6's captured 0xC5 at Base 4 |
| line period | 2 × 2128 clocks | 2 × 2498 clocks | [I strong, V at Base 4 via geometry] |

Films: colour negative only, at every resolution (`mode::IR_FILM_REFUSED`). B&W / B&W C41 have IR configs with D_Ir
.08 [C], but no capture or hardware run; positive film's second 0x82 at the scan (which IR duty it carries) is not
traced. Base 4 without IR stays refused. The IR flag travels in `scan::Limits::ir` (the GUI builds `Mode` literally);
`Unit::entry_at_ir`, `Unit::speed_at_ir`, `scan::dx_word_ir`, `scan::plan_ir`, `Entry::with_ir`, `Entry::acquire_ir_off`.
strip-ir.raw then holds P = 1500 / 2000 samples per line, the IR tables 1500 / 2000 entries (job.rs splits at P × 3).
Test: `scan::tests::base16_ir_scan_on_a_fake_device` (end of corrections, scan and stop with the values above, whole
8000-sample lines handed on). **Base 8 + IR on hardware, 2026-12-09** [V hardware, from the GUI, our FX2 firmware;
user's scan folder 2026-12-09_2252, Fuji 200 strip]: corrections converged (offsets 48/45/47, currents 4/19/10,
open-gate duties 0.628/0.382/0.145; IR current 4, open-gate duty 0.961); data 20.74 s, 5924 transfers, 0 timeouts,
markers all ok, `FilmEnd`, 9841 lines; strip-ir.raw 1500 samples per line; DX chip 6/6 valid 35-3 with the 0x4D word
(so Base 8 does read DX with IR), our decoder 6/6; IR dust removal in the Roll screen judged good by the user.

**Base 16 + IR on hardware, 2026-12-09** [V hardware, our FX2 firmware, release CLI; work/captures/b16ir-1]: the Fuji
200 strip. Corrections converged at period 599: offsets 47/45/47, currents 4/15/9, open-gate duties
0.535/0.385/0.140, scan on-times 447/580/436; IR current 4 (as at Base 4), open-gate duty 0.806, scan on-time 484.
Data 36.05 s, 11702 transfers, 0 timeouts, markers all ok, `FilmEnd`, 13104 lines; strip-ir.raw 2000 samples per
line. Film speed matches the line rate: frame starts 136 / 3376 / 6624 / 9840 (pitch ≈ 3235, plain Base 16 scan of the
same strip ≈ 3200; nominal 3206), frames not stretched. DX: chip 6/6 valid 35-3 with the 0x31 word, our decoder 5/5.
`frames --ir-clean` at 3000 × 2000: 2.3-3.3 % of each frame masked, all filled; scratches and dust removed while the
picture's real point lights stay (work/b4ir/b16_crop01.png).

**IR light in the visible channels** [V hardware, work/b4ir/leak_compare.py: hw6-b16 (Base 16, no IR) against b16ir-1
(Base 16 + IR), same strip, corrected values per frame and channel]: an IR scan reads an additive ~100-130 counts higher
in R, G and B (dense frames' low percentiles up to +20-24 %); separately B reads ~3-3.5 % lower everywhere (a gain
difference, cause not found). The IR-lag tables (visible off, IR on, scan on-times) measure the leak: used as the dark
level (`roll::load_tables`, max(dark, irlag) per pixel, only when irlag_*.u16 exist) R and B agree with the plain scan
within ~1 % in the dense areas; G stays ~50 counts high (+7-9 % at its low percentiles): its IR-lag table (mean 54 over
dark) under-measures the scan's G leak (~125). Open: the B gain
difference. The G remainder is Kodak's own behaviour and stays (correction below).

**Correction 2026-12-09 (ice-exact): TLB's rule is "IR-lag table = visible dark table", not max(dark, IR-lag)** [C]:
the fixed-pattern object (`CiConfigFixedPatternCorrection`, tables Dark_R/G/B/Ir at +0x20..+0x2C, gains +0x30..+0x3C,
as its FixedPatternData.txt log names them) is the one both passes write. In IR mode (`CiScanner+0x378`)
`bCalibrateFixedPatternDark` 1001e4a0 writes only Dark_Ir (plane 3) and leaves Dark_R/G/B alone, and
`bCalibrateFixedPatternIrLag` 1001fb80, run only in IR mode after the bright pass, writes Dark_R/G/B = the IR-lag
reading minus its minimum plus 300 (exactly our irlag_*.u16). The bright pass does not read Dark_R/G/B (it subtracts
its own averaged dark lines), so the scan-time 14-bit correction of an IR scan subtracts the IR-lag tables, and that is
also what ICE receives. `roll::load_tables` now uses the IR-lag tables as the dark tables (was max per pixel). On
work/captures/b16ir-1 the change is small: R identical (IR-lag >= dark everywhere: dark 256..282, IR-lag 300..432),
G lower by up to 15 counts on 201 of 2000 pixels (mean 0.53; G dark 307..330 sits above the shifted IR-lag minimum
300), B on 13 pixels by up to 4. The G under-correction above is therefore Kodak's own behaviour, kept.

### 11.10 Optional raw DX sensor capture (`scan --dx-raw`, experimental, 2026-12-08)

Purpose: record the four DX/guide sensor channels raw during a scan, so DX barcodes can be decoded in our own
software (e.g. `work/dxsim/dxsim.py`) instead of relying on the PicL reader. Off by default (`scan::Limits::dx_raw`;
CLI `--dx-raw`; GUI check box "Record raw DX sensor data (experimental)"). Code: `session/dxraw.rs`, `scan.rs`
`Run::read` / `read_loop`.

- What is sent: only PicL READ 0x93 (`01 03 40 04 93`, read-only; the reading `dx-diag` and the original's Film
  Track Test use). Nothing else changes: with the option off the scan sends exactly the same packets as before
  (run-5 replay test unchanged); with it on, every packet other than the 0x93 reads is identical and in the same
  order (test `sim::tests::dx_raw_adds_only_sensor_reads_and_writes_the_csv`).
- When: a sampler thread (`std::thread::scope`) for the duration of the read loop only, from the first EP6 read
  to the loop's end; it is joined before the DX drain and the stop path, which therefore run with EP1 to
  themselves. Pace: one 0x93 read, then 2 ms pause (as `advance_watching`); about every 5 ms on hardware
  [I: USB round trip + the PIC's I2C relay], every ~2.5 ms on the simulator.
- Sharing EP1: the channel sits in a `Mutex`; the scan's side (`dxraw::Shared`, a `Channel`) takes the lock at
  `send` and releases it after the matching `receive` (or a failed send), so a transaction of either side is never
  interleaved with the other's. Each poll tick (and the one LED-scanning write) raises `Gate::busy`; the sampler
  starts no read while it is up (checked before and again after taking the lock). Worst case for the scan: a tick
  waits for the one 0x93 round trip already on the bus, once per tick. The EP6 data reads never touch the lock,
  so the image data path never waits for the sampler.
- Errors: a failed 0x93 transfer ends sampling (kept as "sampling ended early: ..." in the scan log), never the scan;
  a panicking sampler likewise. Busy (soft) PIC replies are counted and skipped. The sampler also stops by
  itself at `max_seconds` + 60 s (bounded loop).
- Output: `dx-raw.csv` beside the strip's scan.toml in the packed roll, `ms,line,stored,ch0,ch1,ch2,ch3` (ms since the read loop started, 0.1 ms;
  scan lines read and film lines stored when the reading came back; the four channels as read, nothing
  corrected), and a scan log line `dx-raw: ... N samples, interval mean / max, K busy replies skipped`. The `ms`
  and `ch0..ch3` columns match `dx-diag --watch N --run-film --out` (`ms,ch0,ch1,ch2,ch3`); `dx-diag --watch`
  alone writes `ch0..ch3` only. Tools that read columns by name (dxsim.py: `csv.DictReader`, `float(ms)`) read
  all three.
- Requires `C: Send` for the scan's command channel (UsbChannel, SimChannel and the test fakes are).

#### 11.10.1 Decoding the trace in our own software (`dxsoft.rs`, 2026-12-08)

- `dxsoft::decode` is a faithful port of the PicL reader model (work/dxsim/dxsim.py; docs/re/pic-firmware.md §10):
  rounds every `period x 0.0512 ms` (word 0x3C at Base 16 -> 103 Timer0 ticks, PLL at each sync), the trace
  linearly interpolated at the round times, the scan's 0x95 levels. [V] Same (frame field, valid) sequence as
  dxsim.py on both 2026-12-08 captures (76 codes each) and none with the old 147/63 data levels, as dxsim.
- `dxsoft::search` (default, ours): the same reader per sensor pair over an 8 x 8 grid of clock/data levels at
  0.15..0.85 of the channel's 1st..99th percentile range (the other pair at level 0: never dark, never locks the
  reader); the most agreeing valid codes win, ties go to the grid point nearest the winners' centre. It does not
  need the scan's levels: on all four traces we have (the two captures, dx-run-up/down) it reads 95-14 with the
  same count as the reader at good levels (76 / 76 / 8 / 4) where the reader at the EEPROM levels 147/63 reads 0.
  Winning plateau: 8 of 64 pairs (top, barcode up), 30 of 64 (bottom, barcode down).
- Sample spacing [V, experiments in work/reports/dx-soft-decoder.txt]: every 2nd sample kept (~9.6 ms) loses
  nothing; every 3rd (~14 ms) gives one top code that passes the parity check with a wrong product (75 of
  76 agree: the vote, not the parity, is what makes a reading safe); a 45 ms hole every 0.5 s (far denser than the
  real captures' rare 45 ms gaps) turns 6 of 76 top codes invalid (parity), none on the bottom. No resampling
  change was needed for the real captures.
- Output: one scan log line `dx-soft: <ours>; chip's reader on the same trace: <faithful>; decoded from
  dx-raw.csv` and `ScanDone::dx_soft`; no file. `dx-decode <roll.fx35|strip inside one|csv>` repeats it offline. The film code for
  Kodak's colour (GUI export, CLI `frames`) is the chip's vote (scan.toml [dx], >= `dx::MIN_VOTES`), else ours under the
  same rule, and the note says which.

### 11.11 Cut strips: several strips as one roll (`scan --strips`, GUI "Cut strips", 2026-12-10)

**Kodak (static reading of TLB/TLX, no capture of a multi-strip session yet).**

- The COM call is `ScanPictures(iResolution, iFilmColor, iFilmFormat, iStripMode, iScanControl, bstrRollId)`
  (TLX type library). One call scans **one strip**: `FuncScanPictures` 10035040 runs `bBeforeScan`, `iScanStrips`
  10029b80 (one data flow, ended by the image rule of capture-scan.md §9.5), then `bAfterScan` 1002a900, which turns
  the LEDs off (PicL 0x80 = 0), resets the FIFOs, sends the DX stop and stops the motor, then frames that strip's
  buffer on its own [C]. So between two strips the original has the **LEDs off and the motor stopped**; the next
  call's `bBeforeScan` lights the LEDs and starts the motor again and the image rule waits for the film [C]. The
  corrections are re-run only when older than `DarkPointCorrectIntervalMinutes` (scanner-control.md §5.4 step 2)
  [C]; the interval's default was not found.
- Strip mode: `STRIP_MODE_000` = FULL_ROLL 0, MULTI_STRIPS_4/5/6_FRAMES 4/5/6; `ScanPictures1` 1003c1d0 accepts 0
  or 4..6 and stores it (+0x45c of the interface) [C]; where it is read was not traced [I: a framing / UI hint].
- Grouping: strips carry a roll index and a strip index (`GetStripInfo`, `GetPictureInfo`:
  `piRollIndexFromStrip`, `piStripIndexFromStrip`), and the scan group counts rolls, strips and pictures
  (`GetRollCountScanGroup`, `GetPictureCountScanGroup(iRollIndex, &strips, &pictures, ...)`,
  `MoveOldestRollToSaveGroup`) [C]. That strips of one roll share `bstrRollId` and that the client application
  (PSI, not decompiled) decides when a roll is complete and calls ScanPictures again for each strip is inferred
  [I]. TLB refuses a new scan once rolls + pending strips in the scan group reach 25 (`EC_TooManyRolls`) [C].
- DX: each call starts its own DX session (0x91 in `bDrvCcdAcquireAndDxStart`) and keeps the film product per strip
  (`GetStripInfo` `piFilmProduct`) [C]; frame numbers are the film's own DX numbers, per strip [I].
- `NoFilmTimeOut` in `uiGetScanLines_5` (1002f550): with a flag of the scan-driver object set (+0x10) the timeout
  ends the read quietly (status bit 1) instead of raising `EC_NoFilmTimeOut` (status bit 2) [C]; that this is the
  "no further strip" end of a client loop is inferred [I].

**Ours** (`Limits::strips`, `scan::Strips { wait, max }`; `None` = the uncut roll, unchanged packet for packet).

- Per strip exactly TLB's bracket, minus the corrections: `Run::scan` (forced poll pass, ResetFifos, LampOn with the
  scan on-times and its settle, motor speed + run, front LED scan, EP6 queued, acquire on, DX start where the
  resolution has a word), the read loop; after the film end the DX drain and our full stop path (acquire off, LEDs
  off confirmed by 0x83 bit 4, ResetFifos, motor stop, front LED stopped then ready). The corrections and tables
  of the one calibration are kept for all strips.
- Lamp shadow rule: our stop path zeroes the 0x81 currents (TLB's LampOff only clears the enable), so after it the
  host's lamp state is reset to dark (`ledcal::Lamp::zeroed`); the next LampOn then sends 0x81 again and settles
  from dark. Without it the second strip ran with zero currents (found by the simulator test).
- Bounds: the first strip as today (`no_film`, `max_seconds`); each later strip must arrive within `wait` (default
  120 s, at most 600 s), else the roll ends cleanly (`End::NoFilm` on the empty wait); at most 25 strips
  (`MAX_STRIPS`, TLB's number); `max_seconds`, `max_lines` per strip.
- Done (`run_strips`/`scan_with_strips` `done`, `job::scan_to_dir_strips`, `Worker::done`, CLI Enter, GUI "Done —
  finish roll"): with the gate empty it ends the read (`End::Done`) and the stop path runs; during a strip it takes
  effect after that strip's own stop path. Stop / Ctrl-C stop at once as before.
- Files (inside the packed roll, §11.13): the archive's root holds scan.toml (mode, one `[[strip]]` per strip) and
  `roll.toml` (strip folders in feed order; §11.14); each strip that stored film gets `strip_NN/` (01, 02, ...)
  holding a complete single-strip scan exactly as an uncut roll's root (strip.raw.zst / strip-ir.raw.zst as
  received, scan.toml with the DX replies, tables, negmatrix.txt, dx-raw.csv). Reason: every per-strip tool
  (`frames`, `dx-decode`, IR, the simulator) works on a strip unchanged, and a strip's raw data is never mixed with
  another's. A roll with strip.raw at its root is an uncut roll, read as a roll of one strip (`roll::strip_dirs`)
  through the same per-part code as cut strips (no one-strip shortcuts since 2026-12-11; same framing, display fit
  and DX list on scan5 and rolls/2026-12-10_2245). Each strip's scan.toml is parsed once when the roll opens
  (`roll::Part::meta`) and serves its DX numbers, its film code and the strip order.
- Joined roll (`roll::Roll`): `parts` sorted by their DX frame numbers (`roll::strip_order`, 2026-12-11), whatever
  order and way round the strips were fed: ascending, descending when most strips with numbers were read backward,
  so the joined roll reads as one uncut roll fed that way; a strip without numbers stays behind the strip fed before
  it; with no numbers at all, feed order (the first real roll, 2026-12-11_1815: ten strips each read backward, fed
  in film order, had opened strip 10 first). `Roll::dirs` (`roll::Directions`): the roll's direction and the line
  ranges of strips read against it; `Order::apply` runs their frames the other way and their default orientation
  is the roll's turned 180 degrees (`Directions::default_orient`). The overview still shows such a strip as
  scanned (its frames upside down and running backward there). Each cut strip's
  registered lines rounded down to whole framing lines so the overview columns join; each strip framed on its own
  (as TLB frames each strip buffer), frames moved to roll lines; one display fit over all strips; a frame box
  spanning two strips is refused; DX lists per strip moved and joined (`Roll::dx_list`); the film code from the
  first strip that has one (`Part::film_code`, GUI `export::roll_film_code`); IR cleaning per strip (`ir::Cleaner` holds one
  IR plane per strip and cleans a box on its own strip).

- Scan more (2026-12-11, GUI "Scan more strips into this roll"): a cut-strips scan in the roll's own mode (and IR
  as its first strip) straight into the roll's file (`ScanFiles::more_into`, §11.13): its strips become the roll's
  next `strip_NN`, roll.toml, scan.toml and activity.txt are continued, edits.toml is set aside as
  `edits-before-more.toml` (the new strips move the roll lines). The target is the roll open on the Roll screen,
  else the last scan, when it is a cut-strips roll. A strip wait that runs out (`scan::STRIP_WAIT`, 2 min) ends the
  roll as before; Scan more continues it. [corrected 2026-12-11: the folder path (`<roll>_more`, then
  `roll::append_strips`) is gone with folder rolls.]

### 11.12 Hot start between rolls, batches, activity log (2026-12-10)

**Kodak (static reading of TLB, no capture of the interval expiring).**

- `DarkPointCorrectIntervalMinutes` defaults to **60** [C]: the `CiConfigScan` constructor 10011fd0 sets its +0x38
  to 0x3C; that object sits at `g_pConfig`+0x458 (loaded from the `\Scan` registry key, which does not contain this
  value), so +0x38 is `g_pConfig`+0x490, the field `GetScannerInfo000` 10041200 returns and `PutScannerInfo000`
  10041400 sets (1..525 600 min accepted). Only a client's `PutScannerInfo000` changes it.
- **[corrected: §11.4 and §11.11 said "not found"]** `NoFilmTimeOut` defaults to **60 s** [C]: the same
  constructor's +0x60 = 0x3C (`g_pConfig`+0x4b8, `PutScannerInfo000` accepts 10..300), read by `uiGetScanLines_5`.
  `ScanPacketReadyTimeOut` is 3000, `ColorPortraitMode` 0.
- The staleness test in `bBeforeScan` 1002dbd0 [C]: per light config (resolution and film colour): no correction
  data, or `interval × 60 < now − time of its last corrections` (now + 900 s if scan-control bit 0x10000 is set),
  or more than 72 000 s (20 h) since its +0x30 time, means corrections first; otherwise none. The light config
  and its correction times are kept in the registry (SDK release notes), so they survive a restart.
- Between scans the LEDs are off and the motor stopped (`bAfterScan`, §11.11) [C]; run 5's second scan relit
  them (80 01) and waited 4.95 s (`bDrvLampOn` settle from dark) without corrections [V]. TLB has no lamp saver
  (`iLampSaverSec` is TLC's; the TLB wrapper returns 0) [C]. After its corrections TLB holds the LEDs lit with the
  motor stopped until the scan starts (run 5: 12.5 s) [V], and up to 300 s in `bLampTemperatureStable` [C].

**Measured (the scans' metadata, then scan.txt; total run − data):** Base 16 18.5-21.3 s, Base 8 + IR 24.4-26.8 s per roll go to the
EEPROM read, the init, the guide step, the lamp-ready wait and the corrections (Kodak's own corrections took
21.7 s in run 5). Relighting from dark costs `bDrvLampOn`'s settle (≈ 4.3-4.8 s on this unit).

**Ours** (`scan::Limits::keep_warm`, `job::Warm`, user decision 2026-12-10: at most 5 minutes idle).

- After a clean end of a roll (`End::keeps_warm`: film end, Done, the no-film bound) the stop path runs as always
  except the LED-off step: acquire off, ResetFifos, motor stop, front LED stopped then ready. The LEDs stay lit
  at the roll's scan on-times: exactly TLB's state between its corrections and the motor start. Any failure
  there, or a fault in the final tick, switches them off (confirmed) instead. A user stop, a fault, a marker
  loss or any other bound ends cold, as before.
- While warm (`job::poll_warm`, the worker's idle poll every 200 ms): the same poll tick as every session, with
  the scan's fault test (`scan::tick_fault`: TLB's fault mask, PicL flag 0x01). A fault, the idle bound
  (`Connected::warm_idle`, `job::WARM_IDLE` = 5 min), corrections older than 60 min (Kodak's interval), a failed
  tick, Disconnect, Shutdown (closing the app), LampOff, Calibrate, a scan of another mode, a panic (emergency
  stop) or dropping the connection end it: `lamp::switch_off` (0x81 zeros, 0x82 zeros, 0x80 = 0, 0x83 until
  bit 4). The motor is already stopped.
- Hot start (`job::scan_to_dir_strips`): with a warm state of the same resolution, film colour and IR lane, the
  scan runs `scan::scan_with_strips` with the kept corrections: no EEPROM read, no init, no guide step, no
  lamp-ready wait, no corrections. Sent: acquire off, ResetFifos, scan window reg 4, 0x82 with the same on-times
  (no 0x80, no 0x81, no settle: nothing changed), front LED ready, then the scan bracket of §11.3 (forced pass,
  ResetFifos, 0x82, motor speed + run, LED, EP6, acquire on, DX start). Nothing TLB does not send; the only
  difference from TLB is the LEDs held lit (≤ 5 min) instead of the relight + settle.
- Batch (GUI): rolls go to `<Save scans in>/<YYYY-MM-DD_HHMM>_batch/roll_01.fx35`, `roll_02.fx35`, …
  (`job::next_roll_dir`: one above the highest `roll_NN`, so a roll that stored no film and was removed leaves no
  gap). Each is a complete packed roll (uncut or cut strips) and opens on the Roll screen. The next roll starts
  with one click ("Scan next roll (warm)"); it is not started by itself when film is fed: the only film detection
  is the image rule while the motor runs, and running the transport (and holding the lamp) open-ended waiting for
  someone to feed is not something to do unattended (Kodak bounds that wait at 60 s).
- Activity log (`job::activity`): every job event that matters in plain words with the local time; the GUI's
  Activity panel (Scan screen) and `activity.txt` in each packed roll (kept in memory by the job and stored when it
  ends, so the CLI writes it too).
- Auto-export (GUI, `autoexport.rs`): a finished roll is exported on a background thread with the Roll screen's
  export code: JPEG 95 into `<stem>_export` beside the `.fx35`, Kodak colour when available, IR dust removal when
  the roll has IR.

### 11.13 Packed rolls (`.fx35`, 2026-12-11)

One file per roll (GUI; CLI `scan --out X.fx35`). User decision 2026-12-11: the format is final and the only one;
folder rolls are gone (no folder writer, no folder reader, no converter: every stored roll, e.g.
`work/captures/scan5.fx35`, `rolls/2026-12-11_1815.fx35`, was packed once and checked byte for byte). Anything but a
`.fx35` file is refused where a roll is opened (`roll::strip_dirs`, `roll::read_mode`) or written
(`job::ScanFiles::create_for`). Code: `crates/repak-lab/src/pack.rs` (+ `pack/zip.rs`, `pack/seekable.rs`,
`pack/scan.rs`).

**Container.** A ZIP archive (PKWARE APPNOTE 6.3), so any zip tool opens it after renaming to `.zip`:
- every entry is *stored* (method 0, no zip-level compression), CRC-32 set, general-purpose flag bit 11 (UTF-8
  names), names with `/` separators, no directory entries, no data descriptors, no encryption;
- local header: version needed 4.5, 32-bit sizes `0xFFFFFFFF` and a ZIP64 extra field (id `0x0001`, 16 bytes:
  uncompressed size, compressed size, both u64), as Python's `zipfile` writes large members; CRC and sizes are
  patched into the local header when an entry is complete;
- central directory: real 32-bit values where they fit, else `0xFFFFFFFF` and the value in the ZIP64 extra field
  (order: uncompressed size, compressed size, local header offset);
- always a ZIP64 end-of-central-directory record and locator, then the classic end record (with real values
  where they fit, entry counts capped at `0xFFFF`), no comment.

**Layout inside**: an uncut roll has its files at the root (a roll of one strip); a cut-strips roll has
`roll.toml`, `scan.toml`, `activity.txt` at the root and `strip_NN/...` per strip (§11.11). `edits.toml` lives
inside too. No `strip.png` (no quick-look picture is made any more). The raw planes are `strip.raw.zst` and
`strip-ir.raw.zst`; readers address them as `strip.raw` / `strip-ir.raw`.

**Planes: zstd seekable format** (facebook/zstd `contrib/seekable_format`): independent zstd frames (level 3) of
256 whole lines each (Base 16 visible: 256 × 12 000 B = 3 MB raw per frame; the last frame partial), then one
skippable frame, magic `0x184D2A5E`, size = 8 × frames + 9, holding per frame its compressed size (u32 LE) and
decompressed size (u32 LE), no checksums, then the footer: frame count (u32 LE), descriptor byte `0`, seekable
magic `0x8F92EAB1` (u32 LE). `zstd -d strip.raw.zst` (plain decoder: it skips the skippable frame) gives back
`strip.raw` byte for byte; the bytes are never transformed. Readers map a byte range to frames through the seek
table and decompress only those (`pack::seekable::SeekReader`: positional, `&self`, thread-safe, 6 decoded frames
cached).

**Virtual paths.** A file inside a packed roll is addressed as the archive path joined with the entry path
(`D:/scans/2026-12-11_1815.fx35/strip_01/scan.toml`). `pack::split` resolves one by its text alone (the first
ancestor named `*.fx35`, no file access); `pack::{exists, open_plane, write_file}` work only inside an archive;
`pack::read` / `read_to_string` also read a plain file on disk (a `frames.toml` beside a roll, the DX sensor traces
in `work/captures/dx-raw/`, which are not rolls). A plane `X.raw` is stored as `X.raw.zst` (tests may store plain
`X.raw`). Every reader of scan files goes through them (`roll::strip_dirs`, `read_mode`, `load_tables`,
`load_matrix`, `StripFile`, `ir::IrFile`/`IrTables`/`Cleaner`, `dxframes::for_dir`, `session::dx::read_dir`,
`dxsoft::read_dir`, `meta::ScanMeta::read_dir`, edits), with `Part.dir` a virtual path (`Roll::open` parses each
strip's scan.toml once into `Part.meta`; `dxframes::for_meta`, `dx::read_meta` and `dxsoft::scan_film_code_meta`
take the parsed file). Opened archives are cached
per path and re-read when the file changed.

**Append-update.** Writing an entry into an existing archive (`zip::Writer::append`) writes it where the old
central directory began, then a new central directory and end records, and cuts the file there. An entry written
again replaces the old one in the directory; the old bytes stay as dead space. Saving edits = this (`roll::
write_edits` -> `pack::write_file`).

**Scanning into a packed roll** (`job::ScanFiles::create_for(path.fx35, cut)`, `pack::scan::ScanPack`): no working
folder, no temp files. The archive is created at the start (never overwritten). The visible plane of the strip
being read is compressed frame by frame on the scan's thread and streamed straight into its entry; the IR plane
is compressed into memory and written when the strip ends; the central directory is committed after every strip
(the file is a valid archive after each strip; crash safety is not a goal: film can be rescanned). The small files
(scan.toml, tables, negmatrix.txt, dx-raw.csv) follow when the roll ends; the activity log is kept in
memory and stored as `activity.txt` last. A scan that stored no film removes the file (`discard_if_no_film`:
only when it holds no plane). Memory peak: the IR plane of one strip compressed (an uncut Base 16 + IR roll:
~0.5 GB raw IR, ~0.42 GB compressed at the measured 84 %) plus one frame buffer per plane (~4 MB); the visible
plane never sits in memory. Compression cost: ~500-650 MB/s on one core (measured with `pack`), so a 3 MB frame
takes ~5 ms against the ~0.64 s its 256 lines take to arrive at Base 16; it runs inline in the line sink.

**Scan more** into a packed cut-strips roll (`ScanFiles::more_into`, chosen by the worker when the target is an
existing `.fx35`): the new strips are appended as the next `strip_NN`, `roll.toml`, `scan.toml` (with a `scan more:`
line) and `activity.txt` are continued, and the saved `edits.toml` is set aside as `edits-before-more.toml`
(new strips can move roll lines: strips are joined in DX order). A scan more that stored nothing leaves the roll
unchanged; a new roll that stored nothing is removed (`job::discard_if_no_film`: only a file holding no plane).

**Outputs beside a packed roll** (`pack::beside`): exports `<parent>/<stem>_export/` (GUI, auto-export), CLI
`frames` `<stem>_frames/` (a strip inside: `<stem>_frames/strip_NN/`; `roll::read_frames` reads frames.toml there),
CLI `ir` `<stem>_ir/`.

**Simulator** (`--simulate <roll.fx35>`, feature `sim`): `Sim::open` serves the first strip of a packed roll
(`pack::open_plane`, positional reads); `Sim::write_flat_scan` writes its test fixture as a packed roll.
Its allow-list is the fixed tables plus the acceptance checks that live next to each run-time builder
(`darkcal::is_offset_packet`, `ledcal::is_gain_packet` / `is_lamp_packet`, `scan::is_entry_packet` for the
entries' FPGA control/window/integration writes, `scan::is_dx_start_packet`). Rule: a new run-time builder
gets its check beside it, and the simulator only calls it; a hand-made copy in the simulator drifts (the IR
entry, the IR LED enable and the IR DX words were refused until 2026-12-21). A simulated IR scan runs
(`sim::tests::ir_scan_is_allowed`).

**Edits (GUI).** Edits are no longer written on every change: they are kept in memory, the Roll section's title
says "unsaved" and its Save button stores them (append-update into the roll; §11.14). Opening
another roll, Start scan, Scan more, the automatic opening of a finished scan and closing the window ask Save /
Discard / Cancel when there are unsaved edits. A picture-format change reopens the roll with the
edits in memory (not written). Every edit goes through one place (`RollUi::mark_dirty`) for a later undo.

Measured (release, warm file cache): `2026-12-10_2245` (uncut Base 8 + IR) planes 1 163 736 000 B -> 1 005 352 996 B
(86.4 %; visible 87.2 %, IR 84.0 %) in 1.8 s; `2026-12-11_1815` (cut, Base 16 + IR, 10 strips) 2 002 864 000 B ->
1 702 014 509 B (85.0 %) in 4.0 s. `unzip -t` and Python's `zipfile.testzip()` report no errors.

### 11.14 Metadata files: TOML (2026-12-11)

User decision 2026-12-11: our metadata files are TOML (`toml` crate; a standard format, easier to read than
JSON). Every scan, roll and save writes TOML, and the readers read only TOML. The earlier plain-text files
(`scan.txt`, `dx.txt`, `roll.txt`, `edits.txt`, `frames.txt`, `settings.txt`) are no longer read at all (user
decision 2026-12-11, unreleased software: no backward compatibility; every stored scan was converted by hand and the
one-off converter removed).

| File | Written by | Read by |
|---|---|---|
| `scan.toml` | `job::write_outputs` (each strip / uncut roll), `job::write_roll_files` (cut roll's own) | `meta::ScanMeta::read_dir` (mode, IR, film start, DX levels, corrections, DX replies) |
| `roll.toml` | `ScanPack::finish` (new roll and scan more) | `roll::read_roll_list` / `strip_dirs` |
| `edits.toml` | `roll::write_edits` (GUI Save) | `roll::read_edits` |
| `frames.toml` | CLI `frames` (in `<stem>_frames/` beside the roll) | `roll::read_frames` / `read_frames_in` |
| `settings.toml` (GUI) | GUI `Settings::save` | `Settings::load` |

**scan.toml** (`meta::ScanDoc`): `format = "repak-lab scan"`, `version = 1`, then tables: `[scanner]` model;
`[mode]` resolution (16/8/4), film (`scan --film` word), ir; `[eeprom]` offset, motor_speed, motor_adjust;
`[window]` entry, reg4, reg5, four_line, pixels, period, integration, film, light_config, density, detect_white /
detect_film; `[corrections]` offsets, gains, currents, open_gate_duties, film_duties, converged (failed);
`[scan]` on_times (open_gate_on_times), motor_speed, stagger_g_lines / stagger_b_lines, end, lines_read,
lines_stored, strip_raw_bytes, film_start_line / film_end_line (read lines), threshold_white / threshold_film,
data_seconds, transfers, timeouts, markers_ok, total_seconds; `[files]` tables, neg_matrix (an older `strip_png`
key is ignored); `[ir]` file,
current, density, open_gate_duty, film_duty, scan_on_time, max, tables; `[guide]` eeprom (PicL data EEPROM 2..9),
applied, dx_levels (c0, d1, c2, d3: what the chip's DX reader ran with); `[dx]` started, replies (the raw 0x90 reply
data bytes as hex strings, in read order), codes, valid, product / generation / votes;
`[dx_raw]` file, samples, busy, soft_product / soft_generation / soft_votes (our decoder); a cut roll's own file
has `[roll]` strips, end and one `[[strip]]` (name, end, lines_stored, data_seconds) per strip. Last, `[log]
lines`: the summary lines exactly as shown (`job::Event::Note`). Readers take the structured tables only; the log
is kept for people and never parsed. A table that is missing means "unknown" (no film start, no DX levels, no
corrections: `None`), except `[mode]`: a scan.toml without it is an error (`ScanMeta::mode`, `roll::read_mode`),
never a default mode.

**roll.toml**: `format = "repak-lab roll"`, `version = 1`, `strips = ["strip_01", ...]` in feed order. Scan more
(`ScanPack::finish`) writes the whole list into roll.toml and the merged roll-level
scan.toml (`meta::merge_more`: the old file's tables kept, the new `[[strip]]` tables and a `scan more: ...` line
plus the new log appended). Saved edits are set aside as `edits-before-more.toml`.

**edits.toml** (`Edits::to_toml` / `from_toml`): `format = "repak-lab edits"`, `version = 1`, `roll_orient =
{ quarter_turns, mirror }`, `order` (film / reversed / manual), `picture_format` (auto / full / half / xpan),
`ir_clean` (an `even_light` key of older files is passed over), `film` (scan / unknown / other / code with `film_code = [product, generation]` and, optional, the chosen film's `film_name` and `film_iso`; those two also with `other`, for a chosen film without a DX code), `roll_adjust = { ... }`, `roll_noise` (noise reduction 1..100, only when on; a box has `noise` beside its `adjust`), `roll_tone_warm` / `roll_tone_sepia` (B&W: Kodak's tone 1..100, only when on; a box has `tone_warm` / `tone_sepia`), `slide_kodak = true` and `slide_auto_brightness = true` (slides, only when on), then one `[[box]]` per box in the order shown: `lines = [first, last]`,
`pixels = [first, last]`, `origin` (auto / user), `include`, `orient = { ... }` (absent: the roll's), `adjust = {
... }` (absent: the roll's; `{}`: its own, neutral). An adjust table holds the non-zero controls by their
`adjust::CONTROLS` keys and the non-identity curves as `curve_rgb = [[x, y], ...]` (0..255).

**frames.toml** (CLI `frames`): `notes` (the summary lines it prints), then `[[frame]]` per frame in film order:
number, lines, pixels, found, film (Kodak's label), file, scan (scan-order index), picture_format. The printed
table is unchanged.

Unchanged: activity.txt and export.txt (logs), dx-raw.csv, negmatrix.txt, the binary tables, kodak.txt.

## 12. Rendering colour negatives: TLB, Kodak's Ansel, ours

Three renderings of the same TLB 12-bit planes (§11.8 steps 1-3), kept apart:

| Output | Whose | What |
|---|---|---|
| `frame_NN.tif` / `.png` | TLB steps 1-3, then **our display step** (§11.8) | film base removed, one common span; no balance |
| `frame_NN.tif` with `--kodak12` | **TLB** | the 12-bit planes × 16, exactly what TLB hands to Ansel |
| `frame_NN_kodak.png` with `--kodak` (or `--kodak-install <dir>`) | **Kodak's Ansel rules, our implementation** (`crates/repak-lab/src/render/`) | 8-bit sRGB as the original software would save it, within the gaps below |

`--kodak` (on `frames` and `scan`) turns it on with Kodak's data as bundled with the program
(`crates/repak-lab/data/kodak/`, Kodak's data files, see its NOTICE.md; data only, never code): the Ansel data files
(SBA model, SFS table, dpi files, flesh tables, TTC curves, `rpd.pf`, `srgb.pf`, the DX product-code table) and the
few integer tables taken from `PakonIMAu.dll` (saved as the text file `pakonimau.tables`). `--kodak-install` names the
user's own install (e.g. `original/iso/fx35install`) and reads the same data from there instead (the DLL is refused
unless its SHA-256 is the known build); it is the verification override, and a test checks that both give identical
rendering. The rules are in docs/re/ansel.md.

Order (docs/re/ansel.md §1): roll analysis over all frames (block planes, feature engine, FOS, SBA pass A,
SCPLut, pass B, setShifts, flesh) → per frame balance LUT (SCPLut, then clamp(v + T + delta)) → lens falloff →
auto tone (CNA, DRA, ToneHelper, ContrastAdjust, CITRAS or AST) → rpd.pf → srgb.pf → 8 bits. `kodak.txt` lists the
roll's FOS records, SCPLut slopes and per frame the pass A/B shifts, T, flesh diagnostics, final shifts and tone mode.
The auto-tone step runs only with `frames --kodak-tone`: against Kodak's own saved output of the same film
(docs/re/ansel.md §13) our decoded tone curves diverge (washed-out look) while Kodak's transfer is close to linear,
so the default rendering leaves it out (`scan` never runs it). Likewise the SCPLut stays identity by default:
Kodak's saved output of the same film carries no SCPLut slope, and the table built from the FOS line as decoded
gives a yellow cast; `frames --kodak-scplut` builds it (docs/re/ansel.md §8, §13). Our scans read no DX code,
and Kodak's FOS needs one (docs/re/ansel.md §6): by default the roll is balanced without FOS (no illuminant line,
no thin-frame blend), as Kodak does with DX-less film; `frames --kodak-dx PRODUCT-GEN` supplies a code and
turns FOS on (the `sba-CN-default` dpi is still used for every code; Kodak's `sba.map` picks other dpi files
for products 43, 78, 79 and 96).

Ours, not Kodak's: the ICC evaluation (trilinear in rpd.pf's grid, linear output curves, exact Lab → XYZ →
inverse matrix → inverse TRC, rounding to 8 bits; KCMS's combined-transform interpolation is not decoded and may
differ by a few levels in saturated colours); the film base handed to the SBA as Dmin is our display step's film
base (TLB's 12-bit output of the 99.5th-percentile clear film), which matches what TLB passes in kind.
Not reproduced: PNR noise reduction (not decoded); the falloff exposure gate (falloff always applies); the
splice-column crop of the SBA statistics; frames beyond the 40th get balanced with the FOS of the first 40 [I].
Output is an uncompressed PNG (no image dependency).

Verified [V] on work/captures/scan3 against the Python references (work/agent_flesh/balance.py and the
scripts it builds on, work/agent_tone3): identical FOS records, SCPLut slopes and per-frame shifts, T, flesh
thresholds/counts/deltas and final shifts for all 38 frames; rendered pixels identical on the sampled grid.
Kodak's own output for this roll does not exist, so agreement with Kodak itself is verified only for the shift
conversion (Kodak's debug dump in the install).
