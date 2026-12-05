# Command session, stage 1: read-only probe

Scope: the first traffic our driver sends to a scanner whose FX2 runs Pakon7 (`0F05:F135`):
how one command ("PPB") transaction travels from TLB.dll through `F135usb2.sys` to the FX2
and on to the PICs, and a probe made only of reads that TLB itself sends. Implementation:
`crates/pakon-fx35/src/session.rs`, command `pakon-fx35 probe [--dry-run]`.

There is no USB capture of the original software (the user decided to skip it). Every packet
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
| WRITE | re-sent while busy, then STATUS polled until not busy (except cmds 0x01, 0x0D, 0x25) | `bDrvWritePacketNL` 100095a0 |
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
(PicL 0x94/0x96/0x97, 0xD2), PicM 0x97 (written only after a PIC flash, CiFirmware), PknInit.

---

## 4. Open questions

1. The PIC side of everything above is inferred: the PIC firmware (`NLxxyy`/`NMxxyy.HEX`) has
   not been disassembled. Command 0x00, the register reads and the DevInfo pair would all be
   confirmed by it.
2. Whether a PIC answers its first READ busy (TLB has a fallback for it; the probe stops and
   shows the reply).
3. Whether the PIC header byte `H'` in a READ reply uses the same bits for every register.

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
