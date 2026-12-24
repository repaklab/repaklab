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
[C: compare `~CK == sum`]. **[Added 2026-12-07]** "Preceding bytes" includes the I2C address byte: on the address match
the handler loads the received address byte into the running sum (NL050A 0x04F6-0x04FA, `SSPBUF` → 0x124) [C], which is
why Pakon7 adds the address byte to the write checksum (fx2-firmware.md §5.2). If bit 7 of the first byte (`r`) is set the frame is a **read request**: it then has no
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
| 0x80 | lamp enable bits: data bit 0 sets or clears the low nibble of the control word (all four LED enables), bit 1 sets/clears bit 4; main loop writes the word to the light board [C 0x3E4C]. **[Corrected 2026-12-05]** It does not touch the LED currents; on its own it did not switch a lit lamp off on hardware. See section 8 | HW |
| 0x81 (and 0x71) | four lamp setpoints (bytes 0, 1, 2, 4 of the data) -> RAM 0x68-0x6B, flag 0xCB.0 [C]. The alias 0x71/0x75 is an artifact of the compiler's compare chain [C]. **[Added]** The LED drive currents (TLB `bDrvLampOn` sends `{B, IR, R, 0, G}`): data[2] -> 0x68 (R), data[4] -> 0x69 (G), data[0] -> 0x6A (B), data[1] -> 0x6B (IR) (handler 0x3E9C); the main loop (0x66BE, on 0xCB.0) uses G and B as indices into 25-byte RAM tables at 0x36 / 0x4F (`0x1D + 0x19 / + 0x32`) for light-board channels 1/2 (function_032), then function_014 (0xEDA) handles R and splits a G/B value > 16 into a range bit (0x7E.0/0x7E.1) and two halves of value - 8. No range check in the PIC [C for the addressing; I that the tables are current settings]. The PicL fault routine 0x19A6 (flag 0x01) zeroes 0x68-0x6B and clears the LED enables (`0x8C &= 0xE0`) [C]. Host limits: session.md §10. **[Corrected 2026-12-05]** function_014 is the LED current itself: six 8-bit segment codes shifted out and latched, not a G/B trim; **`0x81` with all zeros is what switches the LEDs off** (section 8) | HW |
| 0x82 | six 16-bit values -> RAM 0x6C-0x77; sets main-loop flag 0xB3.6, which makes the loop write **all six digital-pot / DAC channels and then the control word** to the light board (function at 0x1130) [C] | HW |
| 0x85 (0x75) | set one of the four lamp setpoints, `data[0]` selects (0..3), `data[1]` value [C] | HW |
| 0x86 | `{index, value16}`: stores into the table and writes that channel to the light board immediately (serial write routine 0x1036) [C] | HW |
| 0x87 | write the 16-bit **lamp control word** (RAM 0x8C/0x8D) and flag 0xB3.7 so the main loop sends it to the light board. `0` = all enables and all bits off [C 0x3E68; the word is the one 0x80 and 0x89 edit] | HW |
| 0x89 | set/clear bit 1 of the control word's high byte, same flag [C] | HW |
| 0x8A | **sets flag 0xB3.6, the same flag command 0x82 sets: re-applies the stored pot values and the control word to the light board** [C 0x3FE0, main loop 0x6720]. It is **not** a FIFO reset (session.md's guess is wrong; see section 6) | HW |
| 0x83 | lamp status: 2 bytes from RAM 0x106/0x107 [C]. **[Added]** byte 0 bit 4 = **all four LED currents are 0** (set/cleared by function_014 each time it loads the currents, 0x0FE0-0x100A) [C]; bit 5 = fault routine ran (0x19D6) [C] | R |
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
| **0xDF** | `{n}` -> RAM 0x118 and EEPROM address 0x2B; **[Corrected]** values below 5 are raised to 5 (`n <= 4` -> 5) [C 0x44EA]. 0x118 is the lamp **inactivity timeout** (section 8.4), default 0x90, 0xFF = off | **EE** |
| 0x90 | DX event buffer: replies with TMR1 and moves queued event bytes into the reply, consuming them (pops the queue count in RAM) [C]. **Consumes a RAM queue**; no EEPROM, no hardware | RAM |
| 0x91 | `{word}` sets a DX sample parameter (RAM 0xAF/0xB0) and a mode flag, then a helper at 0x34AC [C], meaning [I]. **[Added 2026-12-08]** It starts a DX session: round period = 0x1829 / word Timer0 ticks (§10.1), session flag 0x10D.1, all reader state reset | RAM |
| **0x92** | DX stop + calibration. **[Corrected 2026-12-06]** Clears the DX-session flag (0x10D.1). Only if at least 22 DX frames were decoded in the session (RAM 0x210 > 21) and a side was detected (0x1B2 = 1 top, 2 bottom) does it do more: guide threshold T = M - (M >> 4) (M = the highest clock-channel reading since power-up, RAM 0x214 / 0x215) if M exceeds the highest reading seen inside decoded DX frames by more than 32 **and T is below the current threshold** -> RAM 0x16A / 0x16C and EEPROM 6 / 8 (it only ever lowers); the DX levels in RAM 0x166-0x169 are averaged with EEPROM 2-5 when they differ by more than 12. Then the DX-session reset (queue and flags 0x04 / 0x20 / 0x80 cleared) [C 0x3B94-0x3D68; function 0x148C calls at 0x3BDE, 0x3C2A, 0x3C7A, 0x3CBC, 0x3D08, 0x3D58]. Run 5's two 0x92 could not have written (gate not reached) | **EE** |
| 0x93 | read 4 bytes = RAM 0x1B7-0x1BA, the latest readings of ADC channels 0-3 (channels 0 and 2 are the film-guide sensors, capture-xp.md §4.2); **[Corrected]** answered only when the sample index 0x1B6 is > 3, otherwise the error exit [C 0x3D6C] | R |
| **0x94** | 8 data bytes -> data EEPROM addresses 2-9 [C 0x3D8E] | **EE** |
| 0x95 | the same 8 bytes -> RAM 0x166-0x16D only, in order (same layout as EEPROM 2-9), no other effect; 0x94 is this plus the EEPROM write [C 0x3E0E]. RAM 0x166 / 0x168 = clock-channel (ch0 / ch2) level seeds, 0x167 / 0x169 = data-channel slicers (re-adapted at each DX frame end, 0x5882 / 0x5964), **0x16A / 0x16C = the guide thresholds of ch0 / ch2**; 0x16B / 0x16D (EEPROM 7 / 9) are read by nothing after the power-up load. Send the other bytes with the values read back from EEPROM 2-9 so that only the thresholds change. **[Corrected 2026-12-08]** That rule only existed because of 0x92 (never sent by us). The clock levels 0x166 / 0x168 are the clock slicers themselves, and the data levels 0x167 / 0x169 are the data slicers between codes; both must sit inside the film's swing, see §10.3. Our `dxdiag::set_levels` is the only builder (session.md §10.11) | RAM |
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

**[Corrected, xp-capture]** PicL 0x08 is not a pure read: it calls function_024 (0x16C4), the DX self-test that
sets the four DX pots to 0xE1 and 0x1F (via 0x120C) and sweeps the ADC, and replies with the result byte 0x108; the
same test runs at start-up (0x2908). **[Corrected 2026-12-06]** It is also an EEPROM writer (result bytes to data
EEPROM 0x13 / 0x14, function 0x148C at 0x197A-0x1994), and it leaves the DX pots at the test's end value rather than
the EEPROM 0x0A-0x0D values (the pots are not re-applied from EEPROM after power-up). The driver never sends it
(`FORBIDDEN_CMDS`). 0x0B is a data-EEPROM byte read (address in the write's data byte; fetch with
0x07). The film-guide state (RAM 0x1B3) reported through 0x90 is described in `capture-xp.md` §4.

Safe, pure reads [C]: 0x00 ping, 0x02, 0x03+0x07 (DevInfo), 0x07, 0x09, 0x0B, 0x0E, 0x11, PicL 0x83/0x84/0x88/0x90 (queue pop only)/0x93/0xD3/0xD7/0xD9/0xDB/0xDD, PicM 0x83/0x85/0xA6/0xEF/0xEA/0x89.
RAM-only writes: 0x06 (acknowledge), PicL 0x8B-0x8F thresholds, 0x95, 0xD0/D1/DA.
Moves hardware: lamp (PicL 0x80-0x89, 0x8A), TEC (0xD2, 0xD8), motor (PicM 0xA0-0xA5), FPGA/AFE registers (PicM 0x80-0x85, 0x97-0x9A, 0xAA-0xAC).
Persistent or bootloader-related: section 4. Not to be sent by the driver without a specific reason: 0x0A, 0x01, 0x0D, 0x10, PicL 0x08, 0x92, 0x94, 0x97, 0xDC, 0xDE, 0xDF.

The guide comparison (RAM 0x16A / 0x16C against the raw 0x93 values of channels 0 / 2) has **no hysteresis margin**: the
state bits 0x10D.3 / .4 are only edge memory. They are set at power-up, which is why the first 0x90 after power-up
carries two "covered" (type 7) records.

## 6. Corrections to existing text

- `docs/design/session.md` §3 item 8 and `docs/re/host-stack.md` where PicL `0x8A` is described as a FIFO / DX-buffer
  reset: the image shows 0x8A only sets the main-loop flag that re-sends the lamp pot values and control word to the
  light board; it does not touch the DX queue (that is 0x90's job) [C].
- PicL 0x87 is the lamp control word, not an unknown (item 10).
- **[2026-12-05]** "0x80 = 0 / 0x87 = 0 switches the LEDs off" (session.md §7, §10, earlier rows of section 3.2) is
  wrong: the LED current is set only by 0x81/0x85 (section 8). The function_014 note in the 0x81 row ("splits G/B into a
  range bit and halves") is right, but it is the current output itself, not a trim.
- PicM `0x82` is an FPGA register write and `0x84` an AFE register write, with the register number as the first data byte [C].
- `H` bit meanings (host-stack §3.3): bit 0 busy, bit 5 command error, bit 7 interrupt pending; bit 3 is an echo of
  "last frame was a read request", not a status bit.

## 7. Open points

- Bootloader behaviour (EEPROM flag check) is not in the images; only the 0x55 convention comes from TLB.
- Meaning of PicL 0xD5/D6 and PicM 0xB3/B4/A7/86 not established; we send none of them. (0xD0 and 0xD1 are explained
  in §9, 0x91 in §10.1, 0x96 as far as read in §3.2.)
- The older images (e.g. NL0509, PL, PM) were disassembled but not diffed command by command; their tables are expected to
  be subsets of the ones above.
- Dependence of any command on state set at initialisation (for example the lamp control word before 0x87) is only partly read.
- What the light-board timing device (channels 0-6, section 8.2) needs before its enables and on-times gate the LEDs:
  on hardware they had no visible effect (section 8.5). Its logic is not in the PIC image.

## 8. Lamp (LED) drive, PicL NL050A (added 2026-12-05, after the lamp-off failure of session.md §7.8)

Two separate paths reach the light board, and only one of them carries the LED current. Everything here is [C] from
NL050A unless marked; the hardware effects are from capture `work/captures/ledcal1.log` and its `summary.txt`.

### 8.1 Path A: LED currents (commands 0x81, 0x85) — this is what makes light

- `0x81 {B, IR, R, 0, G}` stores R/G/B/IR in RAM 0x68/0x69/0x6A/0x6B and sets flag 0xCB.0 (handler 0x3E9C). `0x85
  {index, value}` sets one of them, same flag (0x3ECC). Nothing is sent from the handler.
- Main loop 0x66BE, on 0xCB.0 (cleared there): (1) G and B each index a 25-byte RAM table (0x36 + G, 0x4F + B) and the
  byte goes to one of two serial devices by `function_032` 0x1EB0 (chip selects = light-board shift-register bits
  0x10A.5 / 0x10A.4, clock RB4, data RB5; skipped when the cached value is unchanged) [C]; [I] digital trim pots, one
  per current level, tables loaded at start-up. (2) `function_014` 0x0EDA builds **six 8-bit segment codes**: R, G as
  two halves, B as two halves, IR; each code is `table[n]` from flash 0x486 = `00 08 18 58 5A 5E 7E 7F FF` (verified
  in the HEX: the number of 1-bits equals n). G or B above 16 sets a range bit (0x7E.0 / 0x7E.1, output on 0x10A.0 /
  0x10A.1, active low) and uses n − 8. The 48 bits go out on RB5/RB4 and are latched by a pulse on 0x10A.6
  (`function_011`) [C]. [I, strong] the codes switch parallel current-sink segments: n segments on for current n,
  **code 0x00 = no segment on = no LED current**. (3) `function_014` then sets RAM 0x106 bit 4 if all four currents
  are 0 and clears it otherwise; `0x83` byte 0 returns 0x106, so **lamp status bit 4 = "currents all zero"**.
- Corroboration [I, strong; source: photos in the external reference pakon-reference, CC BY 4.0]: an F-135 Plus main
  board (PCB 125430 REV C, our hardware family) carries five Allegro serial-input, latched, constant-current LED sink
  drivers (A6277 at U8/U25/U26/U29, A6275 at U27). That is the device class the segment chain above implies: the
  current code is the number of driver outputs switched on. A red ceiling (light that stops rising with more outputs,
  red-divergence) then reads as output-voltage headroom of the red string, which also fits a red-only line-to-line
  flicker (capture-scan.md §5.5). [V 2026-12-06: both were the supply: on the rated 15 V instead of 12 V the red
  response is linear and the flicker is gone.] The same photos show four X9015 digital pots (U20-U23); the only firmware path
  that steps pots by signed counts is the DX pot path (0x96 → RAM 0x271-0x274 → `function_019`), so they are most
  likely the four DX-sensor pots, not LED trims [I, moderate].
- Hardware [verified, ledcal1.log]: lamp status read 0x10/0x12 until the first `0x81` with non-zero currents and 0x00
  from then on, including after our `0x80 = 0`, after stage-2 `0x87 = 0` and after `lamp-test`, i.e. the whole time the
  light stayed on. Brightness followed the currents: currents 1/1/1 → 2/2/1 at the same on-times took R from 45376 to
  saturation (summary.txt, current passes 1-2).

### 8.2 Path B: control word and timing channels (0x80, 0x82, 0x86, 0x87, 0x89, 0x8A)

- `0x80`, `0x87`, `0x89` edit the 12-bit control word RAM 0x8C (low byte) / 0x8D (low nibble) and set flag 0xB3.7:
  `0x80` data bit 0 → 0x8C bits 0-3 all set/clear, data bit 1 → 0x8C bit 4 (0x3E4C); `0x87 {lo, hi}` replaces the word
  (0x3E68); `0x89` sets/clears 0x8D bit 1 (0x3E8E). Main loop 0x673A, on 0xB3.7: `function_010` (thermal
  bookkeeping, no output to the LEDs) then `function_016` 0x1036 writes **channel 0** = the control word; then 0xCB.1 =
  (0x8C & 0x1F == 0), "enables all off".
- `0x82` stores six words in RAM 0x6C-0x77 and sets 0xB3.6; `0x8A` only sets 0xB3.6 (0x3FE0). Main loop 0x6720, on
  0xB3.6: `function_017` 0x1130 writes channels 6, 1, 2, 3, 4, 5 (the six words) and then channel 0 (control word).
  `0x86 {index, value16}` writes one channel at once.
- `function_016` is a 16-bit full-duplex serial frame `[channel:4][value:12]`, MSB first on RB5 with clock RB4, read-back
  on RB3, chip select 0x10A.3 low during the frame; it keeps a copy in RAM 0x78 + 2 × channel. The device behind it
  (timing generator for the on-times and period [I]) is on the light board; its logic is not in the image.
- **None of path B touches RAM 0x68-0x6B or the segment latch.** Not one of 0x80, 0x82, 0x87, 0x89, 0x8A changes the LED
  current [C].

### 8.3 The PIC's own lamp-off (both internal paths do the same) [C]

| Path | Trigger | Writes |
|---|---|---|
| Fault, `function_026` 0x19A6 | temperature beyond the fault limits while 0xB3.1 is set (0x61E8, 0x62EA), also 0x5FA2, 0x1D0A | 0x68-0x6B = 0, 0xCB.0 set (currents re-shifted as 0), `0x8C &= 0xE0`, 0xB3.7 set (control word re-sent), TEC off (0xB3.5 clear, CCPR1L = 0), 0x106 bit 5 set |
| Inactivity timeout 0x67E2-0x6818 | counter 0x119 reaches 0 | 0x68-0x6B = 0, 0xCB.0 set, `0x8C &= 0xE0`, 0xB3.7 set, 0x119 reloaded |

So the firmware's own definition of "off" is: **currents to 0 (path A) and enables cleared (path B)**.

### 8.4 Inactivity timeout [C]

0x118 = timeout, 0x119 = counter. 0x118 comes from data EEPROM 0x2B at start-up (0x2B72; raised to 5 and written back
if below), or 0x90 from the routine at 0x29AA that also writes it to EEPROM 0x2B ([I] the EEPROM-defaults routine),
and from `0xDF`. The counter is reloaded from 0x118 at the common exit
of **every executed command** (0x4538), read requests included (only the never-queued READ 0x07 is not a command run).
It is decremented on the main-loop tick 0xB3.2 (every 8 Timer3 overflows, 0x4610; T3CON = 0xB5, Fosc/4 with 1:8
prescale → 16 777 216 / Fosc per tick; [I] about 0.42 s at 40 MHz, so 0x90 ≈ 60 s, or 2 min at 20 MHz; the oscillator
frequency is not known), but only while 0x118 ≠ 0xFF, **the enables are on** (0xCB.1 clear) and **a current is non-zero**
(0x106.4 clear). At 2 it raises interrupt flag 0x40 (warning), at 0 it switches off as above. (The tick path goes
0x678A → temperature read → regulation → thermal checks 0x61A8 → 0x6348 → 0x67C4; that every regulation branch ends
there is [I, strong].) Consequences: a host that
polls (any command) never lets it expire, and after `0x80 = 0` it never runs at all, even with the currents still on.

### 8.5 Why each off attempt on 2026-12-05 failed

| Sent | PIC effect | Why the light stayed on |
|---|---|---|
| `0x80 = 0` (led-cal end) | 0x8C bits 0-4 cleared, channel 0 re-sent | currents 2/2/1 still latched (status 0x00); and the timeout is now suspended (enables off) |
| `0x87 = 0` (stage-2 init) | whole control word 0, channel 0 re-sent | same; 0x87 never touches currents |
| `0x8A`, `0x80 = 1`, `0x82` with on-times 0, `0x80 = 0` (lamp-test) | channels 0-6 re-sent with zero on-times | same; and our 200 ms polls reloaded the timeout counter |
| power cycle | RAM cleared | currents 0 |

Hardware also shows that path B had no visible effect on the light at all in our set-up [verified, summary.txt]: during
the duty rounds the on-times fell from 882/489/237 to 417/231/112 (2.1×) at constant currents and every channel stayed
saturated (65534). Why the light-board timing device does not gate the LEDs here is open [I: it may apply its registers
only on a line-sync edge from the CCD board, or the LED drive bypasses it when idle]. TLB itself relies on path B (its
`bDrvLampOff` is `0x80 = 0` only; session.md §7.9), so in TLB's full set-up it may work; for us it does not.

### 8.6 Rule

**Switch the LEDs off with `0x81 {0, 0, 0, 0, 0}`** (path A, as the PIC's own fault and timeout paths do), then clear the
enables with `0x80 = 0`, and confirm with READ `0x83`: byte 0 bit 4 set means `function_014` has latched all-zero
currents. `0x80`/`0x87`/`0x82` alone are not a lamp-off. Packets and the hardware check: session.md §7.9.

## 9. Temperature regulation, PicL NL050A (added 2026-12-06; from the lamp-thermal analysis) [C unless tagged]

Temperatures are in 1/16 degC.

- **Measurement.** The sensor is read bit-banged at 0x1A9E. A range check at 0x1ACE-0x1AF6 drops implausible samples and
  sets an error flag; there is no smoothing. RAM 0x90/0x91 holds the light-board temperature (the word that READ 0x88
  returns, handler 0x3FE4). 0x98/0x99 = temperature minus setpoint (0x94) (0x1B02-0x1B0E); 0x9C/0x9D = change since the
  last tick.
- **Mode flags (RAM 0xB3).** Power-up (init 0x2880-0x28A8): bit0 = 0, bit1 = 1 (the PIC switches the lamp off itself on a
  fault), bit5 = 1 (regulation of the cooling element on), bits 3 and 4 = 1 (settling, first warm-up). Host 0xD0 sets or
  clears bit0 (handler 0x4262: if set, flag 0x40 on every tick, 0x67C4); 0xD1 sets or clears bit1 (0x426E). Both are RAM
  only. TLB writes D0 = 0, D1 = 1, equal to the defaults.
- **Settling is re-armed by every lamp write.** Each 0x82 / 0x8A (main loop 0x6720-0x6738), each control-word write
  0x80 / 0x87 / 0x89 (0x673A-0x6788) and each current write 0x81 (function_014 tail 0x100C-0x101A) sets bit3 of 0xB3,
  clears status bits 1-3 (0x106) and zeroes the settle counter 0x8E/0x8F. [V] 0x83 reads in the run-5 capture: status
  0x12 (ready) before the corrections, 0x00 12.5 s after the last 0x82, ready flag 0x02 17.6 s after the next one.
- **While settling.** The band checks at 0x61A8 are skipped. The regulation path (0x5C98, with bit5) counts ticks: 0x22D
  counts ticks with temperature minus target in -5..+4 (1/16 degC), 0x22E ticks with a small rate. Ready when
  (0x22D > 10 and 0x22E > 15) or (0x22D > 20 and 0x22E > 5) (0x5EAC-0x5EC2): status bit1 set, flag 0x02, settling cleared
  (0x5EC4-0x5F30). Otherwise 0x8E/0x8F counts up; past 0x13C (316) ticks a fault follows (function_026: currents zero,
  lamp and cooling element off, status bit6, flag 0x01) if still in first warm-up (bit4) or the deviation is outside the
  warning band (0x5F40-0x5FB8). The tick is every 8 Timer3 overflows; ready came 9.6 s after init with at least 16 ticks,
  so a tick is at most about 0.6 s and the settle timeout at most about 190 s [I].
- **Regulated (bit3 clear), every tick.** Deviation outside the fault band (0xAB..0xAE, written by host 0x8C): if bit1
  of 0xB3, function_026, status bit3 set and bit1 clear, flag 0x10 (0x61BA-0x61FE). Otherwise outside the warning band
  (0xA3..0xA6, host 0x8F) with enables on and a non-zero current: flag 0x08 (0x6200-0x6254). The mainboard fault (0x8D) /
  warning (0x8B) checks (0x62AE-0x6346) run in both modes: flag 0x10 + status bit7 (+ lamp off), or flag 0x08 + bit7. So
  once ready, the PIC itself switches the LEDs off on the same band, from the same reading; the host only learns of it
  through the flags.
- **function_026 is latched.** It zeroes the current RAM 0x68-0x6B (held until the host writes 0x81 again), clears bit5 of
  0xB3 and CCPR1L, so the cooling element stays off until host 0xD2 is non-zero (0x41BA) or 0x8E is written (0x4018), and
  sets status bit5 (0x106.5). Nothing clears it by itself. TLB sends D2 01 only after the film-track test.
- Packets TLB sends at scan time (forced pass, ResetFifos, 0x82, motor set-up, 0x91 DX writes) change nothing thermal;
  0x91 writes only DX RAM (handler 0x3B5A). PIC commands reload the inactivity counter, so our per-tick reads do too.

## 10. DX edge-code reader, PicL NL050A (added 2026-12-08, from an offline model run on 0x93 traces) [C unless tagged]

Two sensor pairs read the DX barcode on the film edge: top = ch0 clock / ch1 data, bottom = ch2 clock / ch3 data. A
session runs from 0x91 to 0x92 (we never send 0x92). Records reach the host through 0x90 (type 5 = code position,
type 3 = 21-bit code; layouts in work/reports/dx-read.txt §1.7). An offline model of everything below, with addresses,
is work/dxsim/dxsim.py.

### 10.1 Round clock
- The sampler (0x4548) runs once per **Timer0 overflow**, polled in the main loop at 0x6690. T0CON = 0xC0 (0x27D2):
  8-bit, Fosc/4, prescaler 1:2, never reloaded, so one tick = 512 instruction cycles = 2048 / Fosc. Ticks are lost
  only when one main-loop pass takes longer than a tick [I].
- A round converts ch0-ch4 (two ticks per channel) and restarts when the tick count reaches 0x218 = 0x1829 / word
  (0x34AC). Base 16 word 0x3C gives 103 ticks per round.
- Oscillator: CONFIG1H = 0x26 means HS with the 4x PLL [C]. The crystal is not in the code. 10 MHz (Fosc = 40 MHz, the
  part's maximum) fits all the evidence: the Base-16 round is then 103 x 51.2 us = **5.27 ms**; at that period the start
  pattern's last two data runs are 22-27 rounds on a Base-16-speed trace, which is the PLL's target of 24, so Kodak's
  word matches the scan speed; and the model reproduces the scans' bottom-pair behaviour only for a start period of
  4.5-7.0 ms (32 MHz would give 6.6 ms, 20 MHz 10.5 ms) [I, strong].
- PLL (function_043 at 0x4A16, run at each sync): new period = period x (last data dark + bright run) / 24, limited
  to +10 % (0x4AD2) and -5 % (0x4B66) per sync.

### 10.2 Binarising, runs, sync, bits
- bit = 1 (dark) when ADC < level (function_040). Clock channels always use 0x166 / 0x168. Data channels between
  codes use min(0x167 / 0x169, data minimum tracker + 16); the tracker is reset to "invalid" whenever the clock has
  been bright for more than 11 rounds (0x51BC, 0x54A6), so **in the gap between codes the data channel is sliced at
  the plain RAM level 0x167 / 0x169**. Inside a code the data slicer is 0x213 (clock dark) or 0x212 (clock bright),
  set at the sync from the data minimum, maximum and maximum-while-clock-dark (function_044); this cancels the clock
  crosstalk visible on the data channels.
- Run lengths (function_042): signed, +n dark / -n bright, saturating at +126 / -127; history R0..R5 per channel.
  The state code runs only in rounds after some channel changed (edge flags 0x1A6).
- Sync search in state 0, when the clock has been bright for more than 5 rounds after a dark bar of 30-83 rounds
  preceded by more than 5 bright rounds, and the data is bright for 1-17 rounds:
  - **backward** (state 5, no record): data runs R1..R3 dark/bright/dark, each 1-25 rounds, sum within 17 of the bar,
    bar at most 50 rounds, and the data bright run before them (R4) longer than 5 rounds (0x52B8-0x52F4);
  - **forward** (state 4, type-5 record): five data runs R1..R5 (dark/bright/dark/bright/dark, each 1-25 rounds),
    sum within 17 of the bar, bar **at least 50** rounds (0x5336) (correction to dx-read §1.6, which had "<= 49").
  - On this film (Kodak Portra 160 at Base-16 speed) the long start bar is ~340 ms with five data runs and the end bar
    ~200 ms with three; forward reading syncs on the long bar, reading the film end-first syncs backward on the short one.
- Bits: one per clock run, taken in its 6th round, 1 when the data run is dark. A clock run of 5 rounds or less aborts;
  more than 23 rounds without a bit times out. A clock dark run of more than 25 rounds ends the code: the last two bits
  are dropped, and the code counts only with 21 (type 3) or 12 bits. A backward code end clears only one of the two
  dropped bits (0x4F10-0x4F62); the stale bit is bit 21, outside the 21 decoded bits.
- Level adaptation: clock level -1 or +1 at each bit towards 50 % duty (0x4E1A-0x4E46); data level = (min + max) / 2
  at each valid code end (0x5862, 0x5944), so it corrects itself only after a first code has been read.
- After the first valid code the session stays on that side (0x1B2 is only cleared while no code has been decoded).
  A code end with a bad bit count before any valid code clears the side, and state 6 then waits for its timeout of
  184 rounds instead of the next clock edge [C 0x58CC, 0x59C0].

### 10.3 Rule: the data levels must be below the film-base reading of the data channel
- On 2026-12-08 a Portra 160 roll decoded nothing at Base 16 with data levels 147 / 63 (EEPROM). Base 16 0x93 traces
  (work/captures/dx-run-up.csv, dx-run-down.csv) show film base at 140-144 on ch1 and 37-38 on ch3, below those
  levels. Between codes the data channel therefore reads dark throughout, the first data run of the start pattern
  merges with the gap and saturates, and both sync sums fail. Top: no sync at all. Bottom (film read end first): the
  backward sync fails, the forward sync fires on the long bar at the code's far end and the "code" after it is the gap.
  This is exactly what the scans recorded: no type 5 with the barcode up, a type 5 at every code and no type 3 with it
  down [V model against both scans].
- Not the round period: no start period from 2 to 15 ms decodes with 147 / 63, and with data levels 97 / 27 every start period
  from 4.5 to 7.0 ms decodes on both traces (top alone: 3.5-7.0 ms) (model).
- With data levels anywhere in 60-140 (top) and 15-37 (bottom) the model reads 95-14 (DX 115344) from both traces at
  40 and 32 MHz: 8 forward codes on top (frame fields 126, 127, 0, 0, 2-5) and 4 backward codes on the bottom
  (73-70). About 0.4 x the empty-gate reading of the data channel (242 -> 97, 67 -> 27) sits mid-window on both
  pairs. Clear-base films read higher, so they stay above the level.
- RAM only through 0x95, sent before the 0x91. The ch3 empty reading has varied between sessions (67, 116, 141-152), so
  take it fresh at each scan.

### 10.4 Low-contrast B&W film: why the chip reads nothing, and the in-code slicer (added 2026-12-21) [V model on traces]
Evidence: scan 2026-12-21_2104 (Ilford HP5 Plus, Base 16, B&W; levels sent 47,96,51,56) and eight other rolls; work/reports/dx-bw.txt.
- Film readings (HP5 / Portra 160 of 2026-12-08_2225): top clock base 37 / 71, clock bars 0-3 / about 27-34; top data
  base 75 / 140, data bars under a dark clock 1-2 / about 52-67. Empty gate 151-162 (clock) and 243 (data) on both.
- **The clock levels must also be below the film-base reading of the clock channel** (extends §10.3): 0.3125 x the empty
  gate gives 47 / 51 here, above the clock base (37 top, 42 bottom), so the clock reads dark throughout the film: no
  clock runs, no sync, nothing at all. On HP5 the clock's bright cells between bars peak at only 25-30 (the sensor blurs
  the bars), so the clock level must be below that. Portra needs a clock level above its bar reading (about 27-34). As
  fractions of the empty gate the two windows do not overlap (HP5 <= 0.15, Portra >= 0.20-0.25): no fixed fraction of the
  empty reading fits both. As fractions of the *film-base* reading (90th percentile with film in the gate) they do:
  clock 0.6-0.7 and data 0.7 of the base read the film code on all nine rolls with the chip's reader (Portra 74-77
  codes, within one of today's levels, Superia 6, HP5 16-19 valid, two other B&W rolls 25-28 and 63 valid) [V model].
- **In-code data slicer** (function_044): 0x212 (clock bright) = data maximum - k, with k = half the data swing while the
  clock is dark. This assumes that a bright data cell under a bright clock cell reads as high as the film base. On HP5 a
  lone bright data cell there peaks at 49-71 (base 75, slicer 60) and reads dark: bits flip 0 -> 1 in clock-bright
  cells (product 109 read as 111, generation 9 as 13), and parity rejects the code. (The rarer 125 for 109 is a
  clock-dark bit, so not this slicer.) With the right clock levels
  the chip still reads only about a third of the codes validly, which is enough for the film code. `dxsoft.rs` (our
  search) replaces 0x212/0x213 by Otsu thresholds of its own bit readings per clock state: 39 of 42 codes valid.
- This HP5 Plus roll reads as **109-9**: 39 codes with even parity, all agreeing, 38 of them with the frame field their
  position predicts (one reads 32 for 36: a double bit error passes parity); a code read by hand cell by cell gives the
  same. Of the 62 positions between the first and last code, 20 gave no code: in the ones looked at, the bright data runs
  inside the long bar peak at only 12-13, below the state-0 slicer (tracker minimum + 16), so the sync fails. Not checked against an outside DX list. Kodak's product table (2003)
  lists Ilford only at 110 and nothing at 109 or 108. Two other B&W rolls read 109-15 and 108-10.
