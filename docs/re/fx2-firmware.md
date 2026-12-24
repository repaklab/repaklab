# Pakon F-135 Plus: EZ-USB FX2 firmware analysis

Scope: the device-side 8051 firmware that the Windows loader driver RAM-loads into the
scanner's Cypress EZ-USB FX2. Primary subject is `Pakon7.hex` from the `F135Driver` folder
(md5 07f5001a…). Other builds are compared at the end. All addresses are 8051 code/xdata
addresses in that build unless stated otherwise.

Legend: **[C]** confirmed from the code at the cited address; **[I]** inferred (plausible
reading, not proven); **[?]** open question.

Tooling and scratch output (not committed) live in `work/fx2/`:
`scripts/fx2dis.py` (hex→bin converter + FX2-aware recursive 8051 disassembler with Keil
`?C?CCASE` table support), `scripts/runall.py` (all builds), `scripts/Fx2Label.java` (Ghidra
headless post-script: labels FX2 XDATA/SFR registers, decompiles), `scripts/ldrextract.py`
and `scripts/ldrsys.py` (stage-1 loader extraction / x86 listing of `F235Ldr.sys`). The Ghidra
project is `work/fx2/ghidra/pakon7`. Ghidra's decompiler does poorly on Keil jump tables, so
the claims below rest on the disassembly listings (`work/fx2/out/*.lst`).

---

## 1. Image layout and toolchain

* The firmware is Keil C51 output built on the Cypress FX2 "frameworks" (`fw.c`, `periph.c`,
  `ezusb.lib` I2C, Vend_Ax-style vendor requests) plus the GPIF Designer `gpif.c`. **[C]**
  (framework structure: main loop 3B2D, SETUP dispatch 3228, autovector table 3A00, Keil
  runtime helpers 2777–29A6, `?C?CCASE` at 2855.)
* Hex records (all type 00, no extended-address records, no checksum errors) cover:
  `0000-0002`, `0033-0035`, `0043-0045`, `004B-004D`, `0053-0055` (vectors),
  `1000-10BD` (USB descriptors, with small alignment gaps), `2000-478F` (code + const). **[C]**
* XDATA variables live at `B001-B1A2`; the GPIF waveform is staged at `B101-B187`. **[C]**
* Code at `4000-478F` and data at `B000+` lie outside on-chip RAM on any FX2/FX2LP, so the
  board must have external memory on the 128-pin FX2 bus. Loading therefore needs the
  two-stage EZ-USB method (section 9). **[C for the addresses, I for the board wiring]**
  `REVCTL` is written (3CC8), which only exists on FX2LP; the chip is probably a
  CY7C68013A-128. **[I]**

### Interrupt vectors **[C]**

| Vector | Target | Purpose |
|---|---|---|
| 0000 reset | 3DCE | Keil startup: clear IDATA, SP=0x21, run C51 init table at 3D3F, jump to `main` 3AB8 |
| 0033 (resume / WAKEUP) | 4766 | clear `EICON.RESI` |
| 0043 INT2 (USB) | 3A00 | autovector jump table (INT2IVEC) |
| 004B INT3 (I2C) | 3427 | interrupt-driven I2C master state machine (Cypress `ezusb.lib` style) |
| 0053 INT4 (FIFO/GPIF) | 3A00 (+0x80) | autovector, only GPIFDONE/GPIFWF used |

Autovector entries that do real work (table at 3A00) **[C]**: SUDAV→46A7 (sets `GotSUD` bit
21.2), SOF→46ED, SUTOK→46D7, SUSPEND→46BF, USBRESET→4147, HISPEED→40EF, EP0ACK→39FF,
EP1IN→422E, EP1OUT→4277, ERRLIMIT→4659, GPIFDONE→37C5, GPIFWF→4675. All others are bare
`RETI` stubs (4772–478F).

---

## 2. Hardware set-up done by `main` (3AB8 → 3CAD) **[C unless marked]**

| Register | Value | Where | Meaning |
|---|---|---|---|
| CPUCS | 0x10 | 3CB0 | 48 MHz CPU clock, CLKOUT disabled |
| IFCONFIG | 0xCE then 0xFA | 3F59, 3CC2 | final: internal IFCLK, 48 MHz, IFCLK driven out, inverted, ASYNC=1, GPIF master mode |
| REVCTL | 0x02 | 3CCB | DYN_OUT=1, ENH_PKT=0 |
| EP1OUTCFG / EP1INCFG | 0xA0 | 4461, 446A | valid, bulk |
| EP2CFG / EP4CFG / EP8CFG | 0x20 / 0x20 / 0x60 | 4474–4484 | invalid (unused) |
| EP6CFG | 0xE0 | 448A | valid, IN, bulk, 512 B, quad-buffered |
| FIFORESET | 0x80, 4, 6, 8, 0 | 41E6–4205 | NAK-all, reset FIFOs |
| EP6FIFOCFG | 0x4D | 4209 | INFM1, AUTOIN, ZEROLENIN, WORDWIDE (16-bit FD bus) |
| EP6AUTOINLEN | 0x0200 | 421B–4225 | 512-byte auto-committed packets |
| GPIFREADYCFG | 0xC0 (init), 0x60 | 3F69, 4212 | final: SAS=1, TCXRDY5=1 |
| GPIFCTLCFG / IDLECS / IDLECTL / WFSELECT | 0x00 / 0x00 / 0xF7 / 0xE4 | 3F6D–3F89 | from GPIF Designer `InitData` |
| WAVEDATA E400–E47F | 128 bytes copied from xdata B101 | 3F92–3FAE | GPIF waveforms (autopointer copy) |
| PORTCCFG, OEC | 0, 0 | 3FB2 | port C plain inputs |
| PORTECFG.7 | cleared | 3FB8 | no GPIFA8 |
| GPIFADRH/L | 0 | 3FC6, 3FCD | |
| USBERRIE | 0x01 | 4490 | ERRLIMIT interrupt |
| INTSETUP | \|=0x09 then \|=0x03 | 3B05, 453D | INT2 and INT4 autovectoring |
| USBIE | \|=0x3D | 3B0C | SUDAV, SUTOK, SUSPEND, USBRESET, HISPEED |
| EPIE | \|=0x0C | 4564 | EP1IN, EP1OUT |
| GPIFIE | 0x03 | 4556 | GPIFDONE, GPIFWF |
| BREAKPT/BPADDR | BPADDR=0xB1A2, BREAKPT\|=6 | 3D29–3D3B | breakpoint debug aid, harmless |

General-purpose I/O (3CB6, 3CF1–3D03, 38F5–3919) **[C]**:

| Pin | Dir | Initial | Use |
|---|---|---|---|
| PA0 | in | – | sampled every main-loop pass; status bit 7 = PA0 low |
| PA1 | in (untouched) | – | |
| PA2 | out | 0 | set by local command 0x8F |
| PA3 | in | – | only used when board-type variable B19F==2 (never in this build, see 4.6) |
| PA4–PA7 | out | 0,1,0,1 | written (inverted) by local command 0x90 |
| PE4 | out | 0 | local commands 0x8C (high) / 0x8D (low) |
| PE7 | out | 1 | local command 0x8E |

What these pins drive in the scanner is unknown **[?]**; plausibly reset/enable lines of the
image front-end or PICs.

Main then: arms the GPIF (36BD, see section 6), copies the string "F235 Boot" into the status
string buffer B072 (3D17), records the boot-EEPROM I2C address in B19E (0xA0 | I2CS.ID1;
3D1A), connects to USB and, if `USBCS.RENUM` is not yet set, performs a disconnect/renumerate
(3B15 → 459C: `USBCS |= DISCON|RENUM`, ~3 s delay, clear DISCON). **[C]**

Main loop (3B2D–3B64) **[C]**: handle SETUP (3228) when SUDAV fired; handle suspend (4625:
WAKEUPCS, SUSPEND, `PCON.0` idle) and remote wakeup (39D3); then 38F0 (status pins, EP1
message engine 3EDA, EP6 stall watchdog).

---

## 3. USB descriptors (on-chip RAM 0x1000) **[C]**

Device (0x1000): USB 2.00, class 0/0/0, EP0 max 64, **VID 0x0F05, PID 0xF135,
bcdDevice 0x0002**, iManufacturer 1, iProduct 2, iSerial 3, 1 configuration.
Device qualifier at 0x1014 (USB 2.00, EP0 64, 1 other-speed config).

High-speed configuration (0x1020, wTotalLength 0x27): 1 interface, bmAttributes 0xA0
(bus-powered + remote wakeup, as declared), MaxPower 100 mA; interface 0 alt 0, class 0xFF,
3 endpoints:

| EP | Type | wMaxPacketSize | Role |
|---|---|---|---|
| 0x01 OUT | bulk | 512 | command messages (section 4) |
| 0x81 IN | bulk | 512 | command responses |
| 0x86 IN | bulk | 512 | image data (GPIF → EP6 AUTOIN) |

Full-speed configuration (0x1048, wTotalLength 0x20): same but only EP 0x01 OUT and
0x81 IN, 64 bytes each; **no EP6 at full speed**, so imaging needs a high-speed link.

Note: EP1 is declared with 512-byte packets at high speed, but the FX2's EP1 buffers are
64 bytes and the firmware moves at most 64 bytes per packet (B0C5:B0C6 = 0x0040, 456C).
Keep EP1 transfers ≤ 64 bytes (messages are ≤ 35 bytes anyway). **[C/I]**

The HISPEED (40EF) and USBRESET (4147) ISRs swap the "current" and "other-speed"
configuration pointers (B18E / B191) and patch the descriptor type byte to 2 or 7, as in the
Cypress framework. **[C]**

Strings (table at 0x106A; lookup 44CF): 0 = LANGID 0x0409; 1 = "Pakon";
2 = "F135-USB Film Scanner"; 3 = "010-203-04" (fixed, not a per-unit serial). **[C]**

---

## 4. EP0 control requests

Dispatcher 3228: `switch (SETUPDAT[1])` via `?C?CCASE` (table 322F). **bmRequestType is not
checked**: any request (vendor or standard) with bRequest 0x00–0x0B is handled as the standard
request of that number. **[C]**

### 4.1 Standard requests **[C]** (stock Cypress framework behaviour)

| bRequest | Handler | Notes |
|---|---|---|
| 0x00 GET_STATUS | 32BB | device / interface / endpoint (stall bit from EPxCS) |
| 0x01 CLEAR_FEATURE | 3335 | remote wakeup; endpoint halt → clear stall + reset toggle (TOGCTL) |
| 0x03 SET_FEATURE | 33B4 | remote wakeup, endpoint halt, test mode |
| 0x06 GET_DESCRIPTOR | 324B | types 1, 2, 3, 6, 7 via SUDPTR; others stall |
| 0x08 GET_CONFIGURATION | 4703 | returns B1A0 |
| 0x09 SET_CONFIGURATION | 2FF4 | stores wValueL in B1A0; **does not** reset endpoints or the EP1 message engine |
| 0x0A GET_INTERFACE | 4717 | returns B19D |
| 0x0B SET_INTERFACE | 474F | stores wValueL in B19D |

Anything else goes to the vendor handler 29A7 (default case 3413). The vendor handler always
returns "no stall" (2C82), so **unknown requests are silently ACKed, never stalled** (an IN
request with a data stage will just time out). **[C]**

### 4.2 Vendor requests (29A7; jump table at 29CE indexed by bRequest−0xA2) **[C]**

These are the Cypress `Vend_Ax` requests, almost verbatim. wIndex is ignored by all of them.

| bReq | Dir | wValue | wLength | Action | Risk |
|---|---|---|---|---|---|
| 0xA2 | IN 0xC0 / OUT 0x40 | EEPROM byte address | n | read / write the I2C EEPROM at device address B19E, 64-byte chunks (read 3B66, write 4198 → 403A) | **DANGEROUS (OUT)** |
| 0xA3 | IN 0xC0 / OUT 0x40 | xdata address | n | read / write any XDATA (RAM, external RAM, FX2 registers) in 64-byte chunks (2AFF, 2BFD) | OUT is dangerous (arbitrary memory poke) |
| 0xA4 | any, no data | low byte = I2C device address byte | 0 | `B19E = wValueL`: selects the I2C target used by A2/A9 (2A0C) | **DANGEROUS** in combination with A2/A9 OUT |
| 0xA5 | IN | – | 1 | returns B1A1 ("16-bit address EEPROM" flag) (29E4) | safe |
| 0xA6 | IN | – | 1 | returns REVID (E60A) (29EA) | safe |
| 0xA7 | IN | – | 1 | returns constant 0x0F (29F3) | safe |
| 0xA8 | IN | – | 1 | returns 0x07, waits ~1 s, then disconnect + renumerate (2A30 → 459C) | disruptive |
| 0xA9 | IN / OUT | EEPROM address | n | like A2 but forces 16-bit EEPROM addressing (B1A1=1, B19E\|=1) (2A7E) | **DANGEROUS (OUT)** |
| 0xAA | – | – | 0 | `I2CTL &= ~1` (100 kHz I2C) (2A16) | benign |
| 0xAB | – | – | 0 | `I2CTL |= 1` (400 kHz I2C) (2A1E) | benign |
| 0xAC | IN | address | n | sends n bytes from address wValue via SUDPTR (manual length mode) (2A55) | read-only |

Direction is taken from bmRequestType exactly: 0xC0 = read, 0x40 = write; other values do
nothing (2AC1, 2BCA). IN reads of the EEPROM pre-fill EP0BUF with 0xCD. **[C]**

**Why A2/A9 OUT are dangerous:** the blank board enumerates as 0F05:F235 with
bcdDevice 0xAA07, which the FX2 boot ROM can only get from a "C0/C2" boot EEPROM on I2C. That
EEPROM's ID bytes are what the host uses to pick `Pakon7.hex`. Writing it can make the scanner
unrecognisable. With A4 the same path reaches any other I2C slave, including the PICs.
A2/A9 IN (reads) are harmless; the Windows loader itself uses A4 wValue=0xA1 + A9 IN 8 bytes
to read the EEPROM header (section 9). **[C for code, I for the EEPROM contents]**

---

## 5. Bulk message channel on EP1 (the main command path)

The host does **not** talk to the scanner through EP0 vendor requests. It sends small framed
messages on EP 0x01 OUT and gets exactly one framed reply on EP 0x81 IN. The FX2 either
executes the message itself (I2C address byte 0x10) or relays it over I2C to another device,
almost certainly the PICs (section 7).

### 5.1 Framing **[C]**

Buffer `msg` = xdata B0A1…B0C3 (35 bytes). Receive: EP1OUT ISR → 359F. Engine: 3EDA (main
loop). Transmit: 2F01 (EP1IN ISR and main loop).

```
host → FX2 (EP1 OUT), one transfer:
  msg[0] = type          (1..5 normal; 6 or 8 = reset the engine)
  msg[1] = len           (1..33) number of bytes that follow
  msg[2] = A8            8-bit I2C address byte (7-bit addr << 1); 0x10 = the FX2 itself
  msg[3..] = payload     (len-1 bytes)
total length must equal len + 2 (≤ 35)
```

Receive checks (35D2–368C): accumulates EP1OUTBC; length > 35 or len outside 1..33 → error 5
(framing); partial message → re-arm EP1 OUT and wait; complete → state "ready" (B09B=4).
The append offset is computed as `count * 0x23` (360D), a source bug that only works for
the first packet, so **send each message in one USB packet**. **[C for code, I for intent]**

Reply (2F01): `[type][len][A8][data…]`, total len+2 bytes, one EP1 IN packet. A generic
**status reply** is `[0x07][0x02][A8][code]` (31D3, 38BB, 3F23). EP1 OUT is only re-armed
after the reply packet has gone (2FCF), so the host must read the reply to every message
before sending the next. **[C]**

Status codes (B09E) **[C for where they're set, I for names]**:

| code | meaning | set at |
|---|---|---|
| 0 | OK | |
| 1 | I2C slave did not ACK | 3214 (I2C result 7) |
| 2 | bad request / parameter / unknown type | 3026, 30C5, 310C, 3191, 31BA, 38DC, 3F0F |
| 3 | checksum mismatch in the slave's reply | 3189 |
| 4 | engine state error → EP1 IN stalled, no reply | 36A3, 2FDA |
| 5 | framing error → EP1 IN/OUT stalled, no reply | 3682, 2FC7 |
| 7 | internal step error / unexpected I2C result | 31FA, 321C, 38E4 |
| 8 | engine reset acknowledged (type 6 or 8) | 3F07 |
| 9 | I2C bus error or timeout | 320C |

Codes 4–6 stall the endpoint (45EE) and put the engine in state 8. Nothing short of a type-6/8
message (which can't be received in that state), a firmware reload or a power cycle seems to
clear this. Neither SET_CONFIGURATION nor CLEAR_FEATURE(HALT) resets B09B. **Treat an EP1 stall
as fatal and reload the firmware.** A message with type 0 also leaves the engine stuck in
state 4 (3EE1: no branch for 0). **[I, from 359F/2F01/3EDA]**

### 5.2 Relay to I2C slaves (A8 ≠ 0x10): 3000 **[C]**

Each type runs a short script from the const table at 472B (3 steps per type, one step per
main-loop pass):

| type | steps | effect |
|---|---|---|
| 1 | query (3114) → reply (31C2) | write a request frame with the "reply wanted" flag, then read the reply frame and verify it |
| 2 | write (307A) → status (31D3) | write a command frame, return status |
| 3 | read1 (3199) → reply | raw single-byte I2C read (len must be 1) |
| 4 | write0 (30CD) → status | write a frame whose header byte must be 0 (len must be 3) |
| 5 | reply only | echoes the receive buffer back (purpose unclear) **[?]** |

Slave frame format (what goes on the I2C wire), from the checks and the checksum routine
43DF/43E5 **[C for bytes, I for naming]**:

```
H   = header: bits 5..0 = N, bits 7..6 = flags (0x80 = "reply requested")
OP  = first byte after H (opcode)
ARG = N argument bytes
CK  = (~sum) & 0xFF  (XOR with B092, which is 0xFF)

type 2 write:  host payload = A8, H(flags=0), OP, ARG×N            (len = N+3)
               I2C: START A8|W, H, OP, ARG…, CK, STOP
               CK = ~(A8 + H + OP + ΣARG)  (address byte included)
type 4 write0: host payload = A8, 0x00, OP                         (len = 3)
               I2C: START A8|W, 0x00, OP, CK, STOP
type 1 query:  host payload = A8, H(N = expected reply data count), OP  (len must be 3)
               I2C: START A8|W, H|0x80, OP, CK, STOP
               short busy-wait (4614), then START A8|R, read N+2 bytes: H', D×N, CK'
               verify CK' == ~(H' + ΣD)   (address byte NOT included); else status 3
               reply to host: [1][N+2][A8][H'][D×N]
type 3 read1:  host payload = A8; I2C: START A8|R, 1 byte; reply [3][2][A8][byte]
```

The FX2 computes and appends CK itself; the host sends frames without it. I2C transfers use
the interrupt-driven driver (start-write 4308, start-read 4421, ISR 3427, wait-with-timeout
4398/4505). The result codes 8 = OK, 7 = NAK, 6 = bus error/timeout are mapped at 3200.
**[C]**

### 5.3 The FX2's own command set (A8 = 0x10): 3800 → 2C84 **[C]**

Messages addressed to 0x10 never reach I2C. The bytes from H onward (32 bytes) are copied to
the command buffer B022, executed by 2C84, and the result is built in B002.

```
cmd[0] = H (N = H & 0x3F, capped at 32)
cmd[1] = opcode
cmd[2..] = arguments
type 1 (read):  execute, reply [1][N+2][0x10][STATUS][out[0..N-1]]
type 2/4:       execute, reply status [7][2][0x10][code]
type 3:         reply [3][…][0x10][STATUS]  (length taken from the previous command's H — quirk)
type 5:         status 2
```

Unless the opcode is 0x07, the output buffer is zeroed before the command runs (2CC9). After
the command, it is saved to B042 so opcode 0x09 can return it again (2EC0).

| op | Handler | Action |
|---|---|---|
| 0x00 | 2D4E | echo: out = cmd[2..2+N) |
| 0x01 | 2DFC | re-initialise info/GPIF bookkeeping variables (3E5A); skipped for type-1 reads; out[0]=0 |
| 0x02 | 2E14 | copy the status string (B072, NUL-terminated, max N) into out. At boot it is "F235 Boot"; after an EP6 stall it becomes "ep 6 stall" (3960–397A) |
| 0x03 | 2D7C | version/info: N=2 → out = [0x0F, hw]; N=4 → [0x0F, hw, 0, 0]; else sub-op cmd[2]: 1 → 12-byte block B062 = [00, 0F, hw, 00, 00, "00000", 00, 00]; 2 → 4 bytes [10 20 00 30]. In this build hw (B064, copied from B19F) = 3 |
| 0x04–0x07 | 2EC0 | no-op |
| 0x08 | 2D2A | out[0] = 0 (no-op / ping) |
| 0x09 | 2D33 | return the previous command's output (B042) |
| 0x81 | 2E48 | STATUS &= ~0x02 |
| 0x82 | 2E51 | STATUS &= ~0x40 |
| 0x83 | 2E5A | STATUS &= ~0x08 |
| 0x84 | 2E38 | **(re)arm image capture**: 36BD (section 6) |
| 0x85 | 2E63 | STATUS = 0 |
| 0x8C / 0x8D | 2E6A / 2E6F | PE4 = 1 / 0 |
| 0x8E | 2E74 | PE7 = (cmd[2] != 0) |
| 0x8F | 2EA2 | PA2 = (cmd[2] != 0) |
| 0x90 | 2E8C | PA7..PA4 = NOT cmd[2] bits 7..4 |
| other | 2EBA | STATUS = 0x20 (unknown opcode) |

STATUS byte (xdata B001) **[C for bits set, I for meaning]**: bit0 = command executing
(transient); bit1, bit6 = event flags (set together from PA3 only when B19F==2, cleared by
0x81/0x82 and on re-arm 378A); bit3 = last local transaction was a read; bit5 = unknown
opcode; bit7 = PA0 is low (sampled continuously, 38F5).

---

## 6. Image data path **[C unless marked]**

* GPIF master, 16-bit bus (WORDWIDE), FIFO-read waveform 0, into **EP6**, **AUTOIN 512-byte
  packets**, sent to the host on **bulk IN 0x86**. The CPU never touches the data.
* Arm sequence 36BD (run once at boot (3CEC) and by local opcode 0x84): GPIFABORT; toggle
  GPIFIDLECTL with short delays; reset all FIFOs (FIFORESET 0x80/2/4/6/8/0); GPIFIDLECTL
  \|=0x14; **GPIFTCB3 = 0xFF** (transaction count ≈ 4 G, effectively endless); clear STATUS
  bits 1 and 6; `GPIFTRIG = 0x06` (FIFO read into EP6).
* GPIFDONE ISR 37C5: unless an arm is in progress (bit 21.6), it immediately re-aborts, reloads
  TCB3=0xFF and re-triggers `GPIFTRIG = 0x06`. **Capture is free-running**: data flows whenever
  the scanner front end strobes it. The host just reads EP 0x86.
* No INPKTEND is ever written, so a final partial (<512 B) packet stays in the FIFO until the
  next 0x84 re-arm flushes it. Read in multiples of 512 B and size the transfer from the
  expected image size. **[I]**
* Main loop 3922–39D1: if the host stalls EP6, the firmware clears the stall, resets the data
  toggle (TOGCTL) and sets the status string to "ep 6 stall".
* Waveform 0 (FIFO read; B101…, C51 init table at 3D3F) decoded **[I]**: S0 decision on RDY2
  (CTL3 low); S1 = DATA (latch FD[15:0] into the FIFO) with CTL0 and CTL3 low, loop to S0 while
  the FIFO flag allows, else go idle; idle CTL = 0xF7 (CTL3 low). So RDY2 looks like the
  front end's "word valid" and CTL0 the FX2's acknowledge strobe. Waveforms 1–3 (single
  read/write, FIFO write) are present but no code triggers them.

Is there a bulk OUT command channel that the 8051 parses? Yes: EP1 OUT, section 5. There is
no host→FX2 bulk data path (EP2/EP4/EP8 are invalid).

---

## 7. How the FX2 reaches the rest of the scanner

* **I2C (400/100 kHz master)** is the only command path. The boot EEPROM sits at 0x50/0x51,
  and everything else is reached by the EP1 relay (section 5.2). The checksummed `H/OP/ARG/CK`
  frames with a "reply requested" flag are a typical PIC-firmware I2C-slave protocol, so the
  PICL/PICM controllers are almost certainly I2C slaves. Their addresses aren't in this
  firmware: the host supplies A8. **[I]**
* **GPIF / 16-bit parallel bus** carries the image data only (inbound to EP6), probably from a
  CPLD/FPGA/ASIC. Only RDY2 and CTL0/CTL3 are used. **[I]**
* **GPIO**: PA0/PA3 inputs, PA2, PA4–7, PE4, PE7 outputs (section 2).
* **UART0**: Keil `printf` → `putchar` (45C7, with XON/XOFF) is linked but only reachable from
  dead code. The live path uses `sprintf` into B072. No serial traffic in practice. **[C]**

**PIC flash programming: DANGEROUS.** The FX2 has no PIC-programming code of its own. The
FirmwareLoader can only flash the PICs by relaying their bootloader protocol through the
generic I2C relay (EP1 message types 1–4 with A8 = a PIC address), or through A4+A2/A9.
So the firmware gives no safe opcode whitelist. The host-side analysis has to pin down which
A8/OP values the normal driver uses, and the Rust driver should refuse everything else,
plus vendor requests A2/A9/A3 OUT and A4. **[I]**

---

## 8. Other builds (functional diff, cheap pass)

Compared by normalised instruction streams (`work/fx2/out/*.norm`).

| Build | PID / product string | Notable differences from Pakon7 (F135Driver) |
|---|---|---|
| `fx35install\Pakon7.hex` (bfdd39…) | 0xF135 / "F135-USB Film Scanner" | Same protocol and tables. At boot it samples PA2 as an input, then drives PA2 back to that level and keeps the sampled polarity in bit 21.6. Opcode 0x8F then means "PA2 = idle level" (arg 0) / "PA2 = inverted idle level" (arg ≠ 0) (2EA2 in that build). The GPIF-arm flag moved to bit 21.5. ~0x15-byte code shift. **[C]** |
| Pakon5.hex (AA05 boards) | 0xF235 / "F235-USB Film Scanner" | No opcodes 0x8E/0x8F/0x90; different GPIO set-up (PA2 out high, PA3–PA7 out low, PE1/5/6/7 out, `OEE = 0xFF`); different GPIF waveform; extra board-type (B19F) logic. Same vendor requests and EP1 protocol. **[C for tables, I beyond]** |
| Pakon8.hex (AA08 boards) | 0xF335 / "X35-USB Film Scanner" | Like Pakon5 (no 0x8E–0x90), different waveform. **[C]** |
| PknInit.hex | 0xF235 / "F235-USB Film Scanner" | Superset command set. Adds local opcodes 0x86–0x88 (read 4-byte values at B0AE/B0B2/B0B6), 0x89 (**sets the checksum XOR mask B092**), 0x8A/0x8B (get/set B093:B094, a GPIF transaction offset). IFCONFIG = 0xF6 (synchronous GPIF). Different waveform. Same vendor requests and EP1 framing. **[C]** |

What PknInit is **[I]**: it uses the same PID as the blank board, adds an adjustable I2C
checksum mask and extra diagnostic/GPIF controls, and has its own waveform. That points to an
initialisation, service or (PIC-)programming firmware for F235-family boards, not the
normal scanning firmware. **Don't load it.** Settable checksum mask 0x89 is exactly what
talking to a PIC bootloader with a different checksum convention would need.

---

## 9. Firmware load sequence (from `F235Ldr.sys`)

### 9.1 Stage-1 loader embedded in F235Ldr.sys **[C]**

`F235Ldr.sys` .data at file offset 0x1700 (VA 0x11700) holds 360 Ezusb `INTEL_HEX_RECORD`s
(22 bytes each: len, pad, addr LE16, type, data[16]), ending with a type-1 record at
file offset 0x35F0. Together they hold 4476 bytes at 0x0000–0x11EF (vectors + 0x0080–0x11EF),
all in on-chip RAM. Extracted to `work/fx2/out/F235Ldr_stage1.hex` / `ldr.bin`.

It is the Cypress FX2 frameworks + **Vend_Ax** firmware: descriptors 0547:1002 "Cypress /
EZ-USB FX2". It does **not** renumerate (it only clears DISCON, 02A4), so the device keeps
its EEPROM identity (0F05:F235/AA07). The FX2 core still passes non-0xA0 vendor requests to the
8051. Its vendor handler (06AF, jump table 06C4) implements the same A2–AC set as Pakon7
(section 4.2). Only A6 differs: it returns `CPUCS >> 4` (0701).

**0xA3 protocol (stage-1, 07C9–09D8)**, exactly what a clean-room stub must implement:

```
bmRequestType 0x40 (vendor, OUT, device) = write; 0xC0 = read; anything else: ignored
bRequest      0xA3
wValue        16-bit XDATA start address (MOVX space: on-chip RAM, external RAM, registers)
wIndex        ignored
wLength       byte count (any length; moved in EP0 chunks of ≤ 64 bytes)
write: loop { EP0BCH=0; EP0BCL=0 (arm EP0 OUT); wait !(EP0CS & 0x02 BUSY);
              n = EP0BCL; copy EP0BUF[0..n) → xdata[addr..addr+n); addr += n; len -= n }
read:  loop { wait !(EP0CS & BUSY); n = min(len,64); copy xdata → EP0BUF; EP0BCH=0; EP0BCL=n; … }
status stage: handshake by the framework (EP0CS |= HSNAK)
```

### 9.2 Sequence performed by F235Ldr.sys **[C]** (x86 at VA 0x10FFE–0x11446)

Helper 0x10536 issues one vendor control transfer per call. 0x10922 = `Reset8051(hold)`
writes 1 byte via **0xA0** to 0x7F92 (the AN21xx CPUCS) and then to **0xE600**.
0x10964 = `DownloadIntelHex(records)`.

1. `Reset8051(1)`: A0, wValue 0xE600, data {0x01} (also a write to 0x7F92 first; skip that
   on FX2).
2. Download the stage-1 records via 0x10964. All are ≤ 0x1B3F, so all go by **0xA0**, one
   control transfer per hex record (≤ 16 bytes).
3. `Reset8051(0)`: CPUCS = 0, stage-1 runs.
4. Vendor **0xA4**, OUT, wValue = **0xA1**, wLength 0 (select EEPROM 0x50 with 16-bit
   addressing). Then **0xA9**, IN, wValue 0, wLength **8**: reads the boot-EEPROM header
   (C0/C2, VID, PID, DID). bcdDevice/DID selects the firmware file.
5. Read the firmware file named in the registry, parse the Intel HEX (0x10A66), then
   `DownloadIntelHex(firmware)` (0x10964):
   * records with address **> 0x1B3F** → vendor **0xA3** OUT, wValue = record address,
     wLength = record length (≤ 16), **one transfer per record**, while stage-1 runs
     (109C0);
   * `Reset8051(1)` (109E9);
   * records with address **≤ 0x1B3F** → **0xA0** OUT, same per-record granularity (10A23).
6. `Reset8051(1)` then `Reset8051(0)` (1142D, 1143A). The firmware starts, sees RENUM clear,
   and disconnects/re-enumerates as 0F05:F135/0x0002 (section 2).

For Pakon7 that means 0x2000–0x478F via A3 and 0x0000–0x10BD (vectors + descriptors) via A0.
A clean-room host can use larger chunks (A0 ≤ 4 KB, A3 any length in 64-byte EP0 packets),
but per-record transfers match the original exactly. Constraints for our own stub: don't
overlap the stub's own RAM with the A3 targets, write all external/high segments before the
final reset, and never use A3 for the region the stub occupies.

### 9.3 Observed on hardware (2026-12-05, F-135 Plus, bcdDevice AA07, Windows 11) **[C]**

These come from our first, experimental loader (a guessed sequence and a clean-room stage-1,
now kept out of the repo in `work/experimental-loader/`), not from the original's sequence.

* The boot ROM's **0xA0 IN** (read on-chip RAM) ignores bit 0 of wValue: a read at 0x0033
  returns bytes from 0x0032. Writes at odd addresses land correctly. A verifying loader has to
  read from the even address below.
* The experimental stage-1 worked: all 10,128 bytes at 0x2000–0x478F were
  written via A3 and read back identically via A3 IN. External RAM there is readable and
  writable with no port set-up.
* First start of Pakon7 (F135Driver copy), every byte verified: F235 dropped off the bus, and
  only after roughly two minutes something reconnected and failed the device-descriptor request
  (Windows: `USB\VID_0000&PID_0002`, "Device Descriptor Request Failed"). Via an ASMedia
  174C:2074 hub. Cause not known; settled in practice, see the end of §9.4.

### 9.4 Our loader on hardware (2026-12-05) **[C]**

Our loader (`docs/design/loader.md`) sends the original's sequence with our own stage-1, without `A4`/`A9`.
* **Behind the motherboard's ASMedia 174C:2074 hub** (rear port, `port [3, 2]`): all 750 transfers accepted and the
  firmware started, but about 29 s later Windows saw a device that failed the device-descriptor request
  (`USB\VID_0000&PID_0002`), the same failure as §9.3.
* **Directly on the Intel xHCI root hub** (8086:7A60, `port [11]`), same command, same scanner: the scanner re-enumerated
  as `USB\VID_0F05&PID_F135\010-203-04`, product "F135-USB Film Scanner", descriptors read; the only problem is
  `CM_PROB_FAILED_INSTALL` (no driver bound yet).

The failing port is one of the board's blue USB 3.0 ports, wired through an ASMedia hub chip (`174C:3074` SuperSpeed
side, `174C:2074` USB 2.0 side; the scanner, a high-speed USB 2.0 device, ran through the 2.0 side). The working port is
a USB 2.0 port wired directly to the chipset's xHCI root hub. The scanner ran at USB 2.0 high speed on both, so the
difference is the hub chip in the path. The experimental loader's failure in §9.3 went through the same hub. Why the hub
broke it (high-speed handshake, timing after the ~3 s disconnect) was never found.

**Settled 2026-12-24** (user): with our own firmware the scanner loads and answers the probe on a USB 3 port. If a load
fails on some other PC, trying a port directly on the computer is still the first thing to do.

---

## 10. Open questions for USB captures

Written before the captures; all but 6 are answered by them.

1. ~~Which I2C addresses and opcodes the Windows driver sends over EP1.~~ Answered: capture-xp.md §2 and §8,
   capture-scan.md; the meanings are in pic-firmware.md §3.
2. ~~Whether the driver uses local opcodes 0x8C–0x90.~~ Answered: only `0x8F 0`, once per process start and before the
   first 0x84 (capture-xp.md §2).
3. ~~The exact EP6 read pattern.~~ Answered: full 0x5000-byte transfers, 0x84 before each separate read, not per
   line or frame (capture-xp.md §8.3, capture-scan.md §5.3). A scan is ended by the host, not by a short packet.
4. ~~Whether the driver ever issues A2/A9 OUT, A3 OUT or A8 after load.~~ None appears in the captured sequences; the
   only vendor requests listed after the load are the EEPROM reads, `A4` and `A9` IN (capture-xp.md §2).
5. ~~The boot-EEPROM header on a real unit.~~ Answered: `C0 05 0F 35 F2 07 AA 04` (capture-xp.md §6).
6. The meaning of type-5 messages and of the 4-byte info block `10 20 00 30` (op 0x03 sub 2). Open, and not needed: we
   use neither.
