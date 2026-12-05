# PIC controller firmware (PicL, PicM)

Static analysis of the F-135 Plus PIC images shipped in the driver package's `Config/Firmware/` directory
(`NLxxyy.HEX`, `NMxxyy.HEX`; the plain F-135 uses `PL`/`PM`). Disassembled with gputils 1.5.2 `gpdasm`; listings and
helper scripts are kept out of the repo in `work/decomp/pic/` (see `ANNOTATIONS.txt` there). Tags: **[C]** read directly
from the code, **[I]** inferred. Nothing here was run on a PIC; no hardware was touched.

## 1. Part and memory map

| Item | Value |
|---|---|
| Part | **PIC18F452** [C: the `.HEX` trailer comment says so, config words are at 0x300000, instruction set is PIC18, the code uses MSSP (`SSPBUF`/`SSPSTAT`/`SSPCON1`), `EECON1`/`EECON2` data-EEPROM unlock (0x55, 0xAA), CCP1/CCP2, ADCON0 and TMR1/T3] |
| Flash | 32 KB (0x0000-0x7FFF). The image occupies **0x0340-0x6B5A** only. 0x0000-0x033F is the resident **bootloader**, not in the file [I: the file's first record is at 0x340; the image redirects the interrupt vectors to 0x348 (high) and 0x358 (low) and its entry at 0x340 is a `goto 0x6518`] |
| Data EEPROM | 256 bytes, written by application commands (section 5) |
| Flash writes | **None in the application.** Neither image contains a single table-write (`TBLWT`) instruction [C, whole-image scan]. Flash can only be written by the bootloader |
| Config (0x300000...) | `00 26 07 0B 00 01 81 00 0F C0 0F E0 0F 40` (same in both). Watchdog enabled (the code calls `CLRWDT` in its loops); low-voltage programming bit off |
| Slave address | set at start-up from a RAM byte into `SSPADD` (`0x40`/`0x44` on the Plus, bootloader = address + 2) [C for the mechanism, address values from host-stack] |

Which files: TLB's updater (`CiFirmware::bUpdate` 1001c3e0) uses prefix `NL` for address 0x40 (PicL) and `NM` for 0x44
(PicM) [C: the strings at 10065a94/10065aa4]; `PL`/`PM` for 0x20/0x24. File name = `xx` hardware version + `yy`
firmware version; `ReadmeF135.txt` in the same directory lists them (hw 05 = PCB 125430C, NL 0A = "report film in
scanner at power-up", NM 06 = "Add F135 Plus/Hybrid support"). Analysed in depth: **NL050A** (PicL) and **NM0506**
(PicM), the newest of each. Also disassembled: NL0509, PL050A, PM0506. Not looked at: the other ~30 older images
(their command sets are expected to be subsets; not verified).

## 2. The I2C slave as the PIC sees it

The interrupt handler (NL050A at 0x0490, NM0506 at 0x054C) runs a state machine on `SSPSTAT & 0x2D` [C]:

| State | Meaning | Action |
|---|---|---|
| `0x09` | own address, master writes | reset rx index and buffer pointer; clear the error bits 1-5 of the header byte |
| `0x21`, `0x29` | data byte written | store, add to running sum, evaluate (below) |
| `0x0C` | own address, master reads | prepare reply, load header byte H into `SSPBUF` |
| `0x2C`, `0x24` | data byte read | send next reply byte |
| `0x28` | master NACK / end | reset tx index |
| other | | clear `SSPOV`/`WCOL`, release clock |

`SSPOV` at entry: the byte is dropped, H bit 1 set.

### Write frame (host to PIC)

`[n|r, cmd, data[n], CK]` with **CK = NOT(sum of all preceding bytes)** (the sum includes the first byte with its bit 7)
[C: compare `~CK == sum`]. If bit 7 of the first byte (`r`) is set the frame is a **read request**: it then has no
data bytes (`n` is the number of bytes wanted in the reply) and the frame ends after `cmd` and CK [C]. At most 30
bytes (0x1D) are accepted; more sets the error flags and error code 6.

When a frame is complete and its checksum is right:
- if H bit 0 is already set (previous command still pending) the frame is **rejected**: H bits 4 and 1 set, error code 6, nothing queued [C];
- otherwise the frame is copied to the command buffer and **H bit 0 (busy)** is set; the main loop executes it later
  and clears the bit at the common exit (NL 0x4538, NM 0x22e6) [C];
- exception: a read request for **command 0x07** is not queued (so it never raises busy). It just returns the current
  reply buffer [C].

A wrong checksum sets H bits 4 and 2 and error code 3; the frame is dropped [C].

### Read (PIC to host)

The reply is `[H, data[n], CK']` with `CK' = NOT(H + sum of the data bytes)` [C]. Bytes beyond the reply return 0.
At the address phase, if the last frame was a read request:
- not busy: the 30-byte reply buffer (RAM 0xDA.. on PicL, 0x42.. on PicM) is copied to the transmit buffer;
- **busy**: the transmit buffer is left alone, H bit 5 is set (error code 8). The "data" is then whatever the receive
  buffer holds, namely the request's own bytes (see 0xEF below) [C].

If the last frame was *not* a read request (bit 3 of H clear), only H is sent (bare STATUS read) [C].

### Header byte H (RAM 0x125 on PicL)

| Bit | Meaning | Set by | Cleared |
|---|---|---|---|
| 0 | **busy**: a command is queued or running | accepted frame | end of command |
| 1 | frame rejected (busy, overflow, overrun) | ISR | after H is sent |
| 2 | checksum error | ISR | after H is sent |
| 3 | last frame was a read request (reply wanted) | first byte of a frame | next write address |
| 4 | error summary (set with bits 1 or 2) | ISR | after H is sent |
| 5 | **command error**: unknown command, or a read hit a busy PIC | executor / ISR | after H is sent |
| 6 | never set in either image | | |
| 7 | **interrupt pending** (interrupt-flag byte non-zero) | mirrored from the flag byte at ISR entry | when flags clear |

Bits 1, 2, 4, 5 are cleared by reading H [C: mask 0xC9 after the byte is sent]. So an error shows up once. Your
hardware observation `H = 0x88` = bit 7 + bit 3, and `0x29` = bits 0, 3, 5, fit this exactly.

### Interrupt flag byte and register 2 / 6

RAM `0x12F` (PicL) / `0xD4` (PicM) holds the pending interrupt bits; it drives H bit 7 and the open-drain interrupt
line (RC5 low = asserted) [C]. **Command 0x02 (READ reg 2) only reads it**: reply `[flags, 0x128, 0x129, 0x25F]` on
PicL (`[flags, cmd, data0, 0x13D]` on PicM); it does not clear anything [C]. **Command 0x06** is the acknowledge:
`{0, mask}` clears the bits in `mask` (the line is released when the byte reaches 0); `{non-zero, mask}` **sets**
the bits and asserts the line [C, NL 0x39C2, NM 0x1E12]. So the host's `WRITE reg 6 {0, mask}` is a safe RAM-only
write.

## 3. Command tables

Class: **R** read-only/reply from RAM; **RAM** writes RAM state only; **HW** also changes a hardware output
(applied by the main loop, or immediately); **EE** writes the data EEPROM; **RST** resets / leaves the application.
Count is the number of data bytes. Reply bytes are written to the reply buffer.

### 3.1 Common to both

| Cmd | PicL (NL050A) | PicM (NM0506) | Class |
|---|---|---|---|
| 0x00 | ping: echoes the sent data bytes back [C 0x38F2 / 0x1D44]. With count 0 the reply is empty | same | R |
| 0x01 | **soft reset**: interrupts off, protocol state cleared, `RESET` [C 0x3678-0x3682] | RA4 pin set high, then the same, `RESET` [C 0x1DA8, 0x1AAE-0x1AB8] | RST |
| 0x02 | interrupt status (reg 2), see section 2 | same | R |
| 0x03 | selects what 0x07 will return: data `01` = a 12-byte block (version info) copied into the reply buffer, `04` = a 4-byte block; any other value does nothing [C 0x3914 / 0x1D64]. **Only selects; no side effect** | same | R |
| 0x06 | interrupt acknowledge / set (section 2) | same | RAM |
| 0x07 | return the reply buffer as it is (handled in the ISR; never busy) | same | R |
| 0x08 / 0x0E | read one 16-bit internal variable into the reply (0x08 runs a small helper first) | same | R |
| 0x09 | copy the last executed command block (14 bytes) into the reply | same | R |
| **0x0A** | **raw data-EEPROM write: `{address, value}`, no address check** [C NL 0x3972, NM 0x1DC6] | same | **EE** |
| 0x0B | raw data-EEPROM read: `{address}` -> 1 byte [C] | same | R |
| 0x10 | stores a 1-byte flag in data EEPROM (NL address 0x12, NM address 0x02): `{0}` or `{non-zero}` [C] | same | **EE** |
| 0x11 | A/D conversion of channel `data[0]` (0-7), returns the 8-bit result [C] | same | R |
| unknown cmd | error code 1, reply H bit 5 set | same | R |

### 3.2 PicL only (NL050A)

| Cmd | What it does | Class |
|---|---|---|
| 0x80 | lamp enable bits: data bit 0 sets or clears the low nibble of the control word (all four LED enables), bit 1 sets/clears bit 4; main loop writes the word to the light board [C 0x3E4C] | HW |
| 0x81 (and 0x71) | four lamp setpoints (bytes 0, 1, 2, 4 of the data) -> RAM 0x68-0x6B, flag 0xCB.0 [C]. The alias 0x71/0x75 is an artifact of the compiler's compare chain [C] | HW |
| 0x82 | six 16-bit values -> RAM 0x6C-0x77; sets main-loop flag 0xB3.6, which makes the loop write **all six digital-pot / DAC channels and then the control word** to the light board (function at 0x1130) [C] | HW |
| 0x85 (0x75) | set one of the four lamp setpoints, `data[0]` selects (0..3), `data[1]` value [C] | HW |
| 0x86 | `{index, value16}`: stores into the table and writes that channel to the light board immediately (serial write routine 0x1036) [C] | HW |
| 0x87 | write the 16-bit **lamp control word** (RAM 0x8C/0x8D) and flag 0xB3.7 so the main loop sends it to the light board. `0` = all enables and all bits off [C 0x3E68; the word is the one 0x80 and 0x89 edit] | HW |
| 0x89 | set/clear bit 1 of the control word's high byte, same flag [C] | HW |
| 0x8A | **sets flag 0xB3.6, the same flag command 0x82 sets: re-applies the stored pot values and the control word to the light board** [C 0x3FE0, main loop 0x6720]. It is **not** a FIFO reset (session.md's guess is wrong; see section 6) | HW |
| 0x83 | lamp status: 2 bytes from RAM 0x106/0x107 [C] | R |
| 0x84 | temperature setpoint: 2 bytes (0x94/0x95) [C] | R |
| 0x88 | temperatures: 4 bytes (light board and mainboard words) [C] | R |
| 0x8E | `{lo, hi}` set the temperature setpoint, enables the regulation flags (0xB3.5, 0xB3.3), clears 0x06 bits [C 0x4018] | RAM/HW |
| 0x8F, 0x8B, 0x8C, 0x8D | four pairs of 16-bit thermal limits (RAM 0xA3-0xB2) from the two word arguments each; **RAM only, never written to EEPROM** [C 0x4060-0x4196] | RAM |
| 0xD0, 0xD1 | set/clear flags 0xB3.0 / 0xB3.1 (main-loop mode flags; D0 makes the loop raise interrupt-flag bit 0x40) [C flag, I meaning] | RAM |
| 0xD2 | `{0}`: TEC off (PWM duty register CCPR1L = 0, flag 0xB3.5 cleared); `{non-zero}`: enable regulation [C 0x41BA]. **Direct TEC / PWM control** [I from readme "Direct TEC control"] | HW |
| 0xD8 | sets the TEC PWM duty (16-bit value, capped at 0x190, written into CCPR1L/CCP1CON) and toggles port C bit 1 (polarity) [C 0x41E8] | HW |
| 0xD3 / 0xD4 | read / write RAM 0x10A and shift it out on PORTB (RB0 clock, RB5 data) = a serial shift register on the light board [C] | R / HW |
| 0xD5, 0xD6 | helpers at 0x2054 / 0x1EB0: not understood; neither reaches an EEPROM write [C] | unknown |
| 0xD7 | read 4 bytes (two words from RAM 0x9E-0xA1, extra temperatures) [C] | R |
| 0xD9 / 0xDA | read / write a 16-bit RAM variable (0x116/0x117) [C] | R / RAM |
| 0xDB / 0xDD | read 4 bytes each from RAM 0x10E.. / 0x112.. [C] | R |
| **0xDC**, **0xDE** | write two words (4 bytes) to RAM 0x10E / 0x112 *and* write ten bytes to data EEPROM: DC -> addresses 0x17-0x20, DE -> 0x21-0x2A (derived values stored five times over, with a checksum byte) [C]. Readme firmware 09 mentions "light timers" [I: these are the lamp-hours counters] | **EE** |
| **0xDF** | `{n}` (limited to 5) -> RAM 0x118 and EEPROM address 0x2B [C] | **EE** |
| 0x90 | DX event buffer: replies with TMR1 and moves queued event bytes into the reply, consuming them (pops the queue count in RAM) [C]. **Consumes a RAM queue**; no EEPROM, no hardware | RAM |
| 0x91 | `{word}` sets a DX sample parameter (RAM 0xAF/0xB0) and a mode flag, then a helper at 0x34AC [C], meaning [I] | RAM |
| **0x92** | DX calibration step: reads the ADC-derived pot readings and **writes data EEPROM addresses 8, 4, 5, 6, 2, 3** when values change [C: function 0x148C calls at 0x3BDE, 0x3C2A, 0x3C7A, 0x3CBC, 0x3D08, 0x3D58] | **EE** |
| 0x93 | read 4 bytes (DX hardware values) if the sampling index <= 3 [C] | R |
| **0x94** | 8 data bytes -> data EEPROM addresses 2-9 [C 0x3D8E] | **EE** |
| 0x95 | the same 8 bytes -> RAM 0x166-0x16D only [C 0x3E0E] | RAM |
| 0x96 | 4 bytes -> RAM 0x271-0x274 and a helper at 0x120C (clamps and stores the DX offset values into RAM 0x21B-0x21E, as far as read) [C/I] | RAM |
| **0x97** | `{mask}`: for every set bit n (0-3), **EEPROM[0x0A + n] = RAM[0x21B + n]** [C 0x369C]. Persists what 0x96 loaded | **EE** |

### 3.3 PicM only (NM0506)

| Cmd | What it does | Class |
|---|---|---|
| 0x0D | RA4 high, state cleared, **`GOTO 0x000000`** (jump to the reset vector without a hardware reset) [C 0x1DAC, 0x1ABE-0x1AC8] | RST |
| 0xEA | read RAM 0x109 (1 byte) [C] | R |
| 0x89 | read RAM 0x27 (flag byte) [C] | R |
| 0xA0 / 0xA1 / 0xF0 | set motor flags (0x107.4 direction, 0x107.2 "update") [C]; 0xF0 chooses by data bit 0 | HW |
| **0xA2**, 0x8F | **motor stop**: clears 0x107.0, drives PORTD bit 0 high, disables the CCP2 compare interrupt (the step timer) [C 0x15D4] | HW |
| 0xA5 | `{16-bit rate}` -> step timer setup (T3CON, CCP2CON = 6) in the helper at 0x1AF8 [C setup; I: motor speed] | HW |
| 0xA6 | read 2 bytes (RAM 0x103/0x104) [C] | R |
| **0xEF** | clears flag 0x2B.7, sets a delay count to 6, runs the delay loop at 0x87C (about 45 000 cycles, several ms) and replies with RAM 0x138 (1 = flag 0x2B.7 got set during the delay) [C]. Meaning [I]: a presence/ready probe of the FPGA side |  R |
| 0x82 | `{reg, value16}` **FPGA register write** through the serial writer at 0x8E4 (PORTC bit-banged), register number <= 0x0B [C]. The window/exposure setup of session.md §3 item 12 | HW |
| 0x83 | FPGA register read `{reg}` -> 2 bytes [C] | R |
| 0x80 / 0x81 | FPGA register bit set / clear: read the register, OR/AND, write back [C] | HW |
| 0x84 | `{reg, value16}` **AFE register write** (bit-banged on PORTB RB2/RB4, PORTC RC0) [C]. **[Added]** NM 0xD7C keeps `reg & 7` and value bit 8 only, and shifts the 16-bit word `0, reg(3), 000, value(9)` out MSB first: the AD9826 serial format, so values above 0x1FF are truncated by the PIC [C] | HW |
| 0x85 | AFE register read `{reg}` -> 2 bytes [C] | R |
| 0x97, 0x98, 0x99, 0x9A | build and write FPGA register 9 (a bit-field of drive/enable controls in RAM 0xC5/0xC6): 0x97 sets the enable (flag 0x2B.3), 0x98 modifies bit groups by the top two bits of `data[0]`, 0x99 sets the whole word, 0x9A sets flag 0x2B.4 plus bit 5 [C] | HW |
| 0xAA / 0xAB | PORTD bit 6 low / high (a control line) [C] | HW |
| 0xAC | pulse PORTD bit 7 low around a delay [C] | HW |
| 0xB7 | set/clear flag 0x2B.1 [C] | RAM |
| 0xB0-0xB2, 0xB8, 0xB9, 0xAE, 0xAF, 0xB5, 0xB6 | copy 8-byte (or 4-byte) parameter blocks between RAM tables and the reply buffer (read/write of two stored sets and indexed byte reads) [C moves, I purpose: motor/scan parameter sets] | R / RAM |
| 0xB3 | `{a, b}` -> helper at 0x7E8 [unknown] | unknown |
| 0xB4, 0xA7, 0x86 | helpers at 0x8AE / 0x1B7C / 0x14C6 (return 1 byte or nothing); not understood | unknown |

PicM has **no** command that writes EEPROM other than 0x0A and 0x10 [C: only these two reach the unlock/WR sequence].

### 3.4 What PicM's `01 03 44 29 81` is

Read request `[0x81, 0xEF, CK]` was accepted and queued (H bit 0). The host's read arrived before the main loop had
finished the 0xEF delay loop, so the PIC replied with the busy form: H = 0x29 (busy + reply wanted + bit 5), and the
"data" byte is the first byte of the receive buffer, i.e. the request's own `0x81` [C]. Nothing in the ISR
depends on initialisation, so "before init" is not the cause [I]. Retrying the read (a bare `[0x81, 0x07, CK]`
read-request for command 7, which is answered from the finished reply buffer and never busy) would return the result.
The busy reply itself has no side effect.

## 4. Paths that write EEPROM or flash or leave the application

| Path | Exact bytes (before CK) | Effect |
|---|---|---|
| Any EEPROM byte, both PICs | WRITE `[02, 0A, addr, value]` | one EEPROM byte; no range check [C]. **Used for the bootloader flag** (host-stack F1: `[02, 0A, 00, 55]`) [I: bootloader checks EEPROM 0 for 0x55; the bootloader is not in the image] |
| PicL EEPROM 2-9 | `[08, 94, d0..d7]` | DX pot table |
| PicL EEPROM 8,4,5,6,2,3 | `[xx, 92, ...]` | DX calibration step, only if measured values changed |
| PicL EEPROM 0x0A-0x0D | `[01, 97, mask]` | persists RAM 0x21B-0x21E |
| PicL EEPROM 0x17-0x20 / 0x21-0x2A / 0x2B | `[04, DC, ...]` / `[04, DE, ...]` / `[01, DF, n]` | lamp timers [I] |
| PicL EEPROM 0x12 / PicM EEPROM 0x02 | `[01, 10, 0 or 1]` | one-byte flag (purpose unknown) |
| Soft reset | COMMAND `[00, 01]` | resets the PIC. From a normal EEPROM this restarts the application. If EEPROM 0 holds the flag, the bootloader presumably stays [I] |
| PicM jump to boot code | COMMAND `[00, 0D]` | `GOTO 0` without hardware reset [C]; same bootloader decision [I] |
| Flash | none in the application | the bootloader (addresses 0x42/0x46/0x22/0x26) owns flash writes; **never send there** (host-stack §7) |
| Command 0x25 `{x, 0x55, 0xAA}` (host-stack F1 alternative) | not in the command table of NL050A or NM0506 | answered as unknown command (H bit 5); may exist in older images [I] |

Order of danger: 0x0A (anything), 0x01 and 0x0D (only dangerous after 0x0A 00 55), then the calibration writers.

## 5. Safe/unsafe summary for the driver

Safe, pure reads [C]: 0x00 ping, 0x02, 0x03+0x07 (DevInfo), 0x07, 0x08, 0x09, 0x0B, 0x0E, 0x11, PicL 0x83/0x84/0x88/0x90 (queue pop only)/0x93/0xD3/0xD7/0xD9/0xDB/0xDD, PicM 0x83/0x85/0xA6/0xEF/0xEA/0x89.
RAM-only writes: 0x06 (acknowledge), PicL 0x8B-0x8F thresholds, 0x95, 0xD0/D1/DA.
Moves hardware: lamp (PicL 0x80-0x89, 0x8A), TEC (0xD2, 0xD8), motor (PicM 0xA0-0xA5), FPGA/AFE registers (PicM 0x80-0x85, 0x97-0x9A, 0xAA-0xAC).
Persistent or bootloader-related: section 4. Not to be sent by the driver without a specific reason: 0x0A, 0x01, 0x0D, 0x10, PicL 0x92, 0x94, 0x97, 0xDC, 0xDE, 0xDF.

## 6. Corrections to existing text

- `docs/design/session.md` §3 item 8 and `docs/re/host-stack.md` where PicL `0x8A` is described as a FIFO / DX-buffer
  reset: the image shows 0x8A only sets the main-loop flag that re-sends the lamp pot values and control word to the
  light board; it does not touch the DX queue (that is 0x90's job) [C].
- PicL 0x87 is the lamp control word, not an unknown (item 10).
- PicM `0x82` is an FPGA register write and `0x84` an AFE register write, with the register number as the first data byte [C].
- `H` bit meanings (host-stack §3.3): bit 0 busy, bit 5 command error, bit 7 interrupt pending; bit 3 is an echo of
  "last frame was a read request", not a status bit.

## 7. Open points

- Bootloader behaviour (EEPROM flag check) is not in the images; only the 0x55 convention comes from TLB.
- Meaning of PicL 0xD0/D1/D5/D6/0x91/0x96 and PicM 0xB3/B4/A7/86 not established.
- The older images (e.g. NL0509, PL, PM) were disassembled but not diffed command by command; their tables are expected to
  be subsets of the ones above.
- Dependence of any command on state set at initialisation (for example the lamp control word before 0x87) is only partly read.
