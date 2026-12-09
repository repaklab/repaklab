# Own FX2 firmware: design

Goal (user decision 2026-12-07): replace Kodak's FX2 firmware `Pakon7.hex` with our own clean-room firmware, so the
application ships without any Kodak firmware. Our loader (`docs/design/loader.md`) RAM-loads it exactly as it loads
Pakon7 today; the scanner then re-enumerates as `0F05:F135`, and our host driver (`crates/pakon-fx35`) talks to it
unchanged. Nothing is ever written to the FX2 boot EEPROM, the calibration EEPROM or the PIC flash.

Status: milestones F1-F4 implemented in `firmware/` and verified in the emulator only (`firmware/test/`: enumeration,
EP1 engine and node 0x10, I2C relay with the §5.6 choke point and the A4/A9 read path, image path/pins/start-up/suspend
with a differential run against Pakon7, §15.1). F5 done (host integration, §13) together with the bring-up stage
builds HW-1/HW-2 (§16), verified in the emulator and by `cargo test`; F6 onwards open. Nothing here has run on
hardware.

Sources: `docs/re/fx2-firmware.md` (Pakon7 analysis), `docs/re/host-stack.md` (TLB, the forbidden list §7),
`docs/re/pic-firmware.md` §2 (the PICs' I2C slave), `docs/re/capture-xp.md` (captures of the original),
`docs/design/session.md` and `docs/design/loader.md` (what our host sends and expects), the host code in
`crates/pakon-fx35/src`, and, for the hardware facts in §6 and §7 only, the reassembled Pakon7 listing in
`work/decomp/firmware/asm/` (described here in our own words as register values and state tables).

Tags: **[C]** read from code (decompiled firmware, TLB, our host code); **[V]** verified on a capture or on our
hardware; **[I]** inferred. **†** marks an item that is only knowable from the decompilation (no capture or document
shows it) and is therefore given here as a clean-room description: what the hardware needs, as data with its meaning.

---

## 0. Scope in one table

| Area | Our firmware must | Section |
|---|---|---|
| USB identity | enumerate as `0F05:F135`, interface 0 with EP 0x01 OUT, 0x81 IN, 0x86 IN (high speed) | §3 |
| Control requests | standard requests; vendor `A4` (select calibration EEPROM) and `A9` IN (read it), nothing else | §4 |
| PPB command channel (EP1) | Pakon7's framing and replies; the FX2's own node `0x10`; relay of types 1-4 to the PICs over I2C | §5 |
| Image path | IFCLK out, GPIF FIFO-read waveform into EP6 AUTOIN, the arm/re-arm sequence (`0x84`), endless re-trigger | §6 |
| Pins | Pakon7's GPIO levels and order; PA0 as the PIC interrupt line; PA2 via `0x8F` | §7 |
| Start-up | the same come-up order, renumeration with a ~3 s disconnect | §8 |
| Not in the release build | EEPROM writes, PIC bootloader/flash traffic, arbitrary memory pokes, `PknInit` features (tiered rules, §10.2) | §10 |

Baseline rule (user, 2026-12-07): the first firmware (milestones F1-F9, §17) is **behaviour-compatible with the current
host driver**: every packet the host sends today gets the reply it gets from Pakon7, apart from the few documented,
host-invisible differences in §3.4 and §5.8. Improvements (§11) come afterwards as separate optional milestones, each
switchable or detectable by the host, so the host keeps working with either firmware.

---

## 1. Clean-room rules

- The firmware is written from this document, the FX2 Technical Reference Manual (Cypress/Infineon, public) and the
  USB specifications. The implementer does not open `work/decomp/firmware/` or any Kodak binary.
- Values that only the decompilation shows (marked †) are given here as hardware facts: register values, pin levels,
  orderings, durations and a GPIF state table, each with its meaning. They are encoded by the implementer from the
  tables, not copied as byte blobs.
- Equivalence with Pakon7 is checked black-box (§15): the same stimuli to both images in the emulator, comparing what
  leaves the chip (USB replies, I2C wire bytes, pin levels, register state after init). Pakon7 is only ever used from
  the user's own copy and only in `work/`.
- No Cypress framework source (`fw.c`, `periph.c`, `fx2regs.h`, `ezusb.lib`), no GPIF Designer output, no fx2lib:
  our own register header from the TRM's register table (addresses and bit names are hardware facts).
- The source and the built `.hex` are ours and live in the repo (`firmware/`, §12). Decompiled material stays in
  `work/decomp/`.

---

## 2. Platform

| Fact | Value | Evidence |
|---|---|---|
| Chip | Cypress EZ-USB FX2, probably FX2LP `CY7C68013A-128` (Pakon7 writes `REVCTL`, which only exists on FX2LP; external memory bus used, so a 128-pin package) | [C for REVCTL, I for the part] |
| CPU clock | 48 MHz, CLKOUT disabled (`CPUCS = 0x10`) | † [C] |
| On-chip RAM | 0x0000-0x1FFF (FX2) or 0x0000-0x3FFF (FX2LP) code/data; 0xE000-0xE1FF data | FX2 TRM |
| External RAM | present on this board (Pakon7 runs code at 0x4000-0x478F and keeps variables at 0xB000-0xB1A2; our stage-1 wrote and read back 0x2000-0x478F) | [V, fx2-firmware.md §9.3] |
| Boot | FX2 boot ROM enumerates `0F05:F235` rev `AA07` from the C0 boot EEPROM; our loader loads the image by `A0` (on-chip, through the boot ROM) and `A3` (above 0x1B3F, through our stage-1) | [V] |

**Memory plan.** The whole image lives in **0x0000-0x1B3F** (6976 bytes) and all variables in on-chip memory
(IDATA and 0xE000-0xE1FF). Reasons: it works on FX2 and FX2LP alike; it does not depend on the board's external RAM
wiring; every record goes by the boot ROM's `A0` (the loader's 0x1B3F split, loader.md §1.3, puts nothing in the `A3`
pass); and the two addresses that the loader's `0x7F92` CPUCS write might alias to (0x1F92 on an 8 KB part, 0x3F92 on
16 KB, loader.md §1.1) are outside the image. Descriptors must be in on-chip RAM at even addresses (the FX2's
`SUDPTR` requirement). If the code grows past 0x1B3F, the external part still loads through stage-1 as Pakon7 does,
but the size budget is a design goal (§12).

---

## 3. USB identity and EP0

### 3.1 Descriptors (Pakon7's, which the host sees) [C, V the identity and strings on hardware, fx2-firmware.md §9.4]

| Item | Value |
|---|---|
| Device | USB 2.00, class/subclass/protocol 0/0/0, EP0 max packet 64, VID `0x0F05`, PID `0xF135`, iManufacturer 1, iProduct 2, iSerial 3, 1 configuration |
| bcdDevice | Pakon7: `0x0002`. Ours: a distinct value, `0x01xx` (`xx` = our firmware version in BCD), so the host can tell the firmwares apart at enumeration (§3.4). Release image `0x0101`; bring-up builds (§16) `0x01F1` (HW-1) and `0x01F2` (HW-2), never a BCD version |
| Device qualifier | USB 2.00, EP0 64, 1 other-speed configuration |
| High-speed configuration | 1 interface, bmAttributes `0xA0` (bus-powered + remote wakeup, as declared by Pakon7), MaxPower 100 mA; interface 0 alt 0, class `0xFF`, 3 endpoints: `0x01` bulk OUT 512, `0x81` bulk IN 512, `0x86` bulk IN 512 |
| Full-speed configuration | same, but only `0x01` / `0x81`, 64 bytes each; **no EP6** (imaging needs high speed) |
| Strings | 0 = LANGID 0x0409; 1 = "Pakon"; 2 = "F135-USB Film Scanner"; 3 = "010-203-04" (fixed, the same on every unit) |

The host uses: VID/PID (`ids.rs`, any bcdDevice), interface 0, the three endpoint addresses (`usb.rs`), EP 0x81's
max packet size as its read length [C]. Kodak's driver configured pipes by order (host-stack §2.2); keep the endpoint
order 0x01, 0x81, 0x86.

### 3.2 Endpoint configuration † [C]

| Register | Value | Meaning |
|---|---|---|
| EP1OUTCFG, EP1INCFG | 0xA0 | valid, bulk (EP1 buffers are 64 bytes on the FX2; every message and reply fits one packet) |
| EP2CFG, EP4CFG, EP8CFG | valid bit clear | unused |
| EP6CFG | 0xE0 | valid, IN, bulk, 512-byte buffers, quad-buffered (2 KB) |
| REVCTL | 0x02 | DYN_OUT = 1, ENH_PKT = 0 |
| EP6FIFOCFG | 0x4D | INFM1, AUTOIN, ZEROLENIN, WORDWIDE (16-bit FD bus) |
| EP6AUTOINLEN | 0x0200 | the GPIF commits 512-byte packets on its own |
| EP6GPIFPFSTOP | 0 | the GPIF does not stop on the programmable flag |
| EP6GPIFFLGSEL, EP6FIFOPF* | **not written** by Pakon7: power-on defaults. ~~Ours writes their TRM power-on values explicitly~~ **Correction (F4):** ours does not write them either: neither the boot ROM nor the loader touches them, so they hold their power-on values under both firmwares, and writing a value from memory of the TRM could only introduce a difference | [C, I for relevance] |
| FIFORESET | 0x80, then 2, 4, 6, 8, then 0 | NAK all, reset each FIFO, release; the TRM's synchronisation delay between these writes |

### 3.3 Standard requests

Handled as the USB 2.0 specification says, with `bmRequestType` checked: GET_STATUS, CLEAR_FEATURE / SET_FEATURE
(device remote wakeup, endpoint halt, test mode), GET_DESCRIPTOR (device, configuration, string, qualifier,
other-speed configuration; anything else STALL), GET/SET_CONFIGURATION, GET/SET_INTERFACE (only alt 0). SET_ADDRESS
is done by the FX2 core. On USB reset and on the high-speed handshake, the current and other-speed configuration
descriptors swap as on any FX2 [C, Pakon7 4147/40EF]. CLEAR_FEATURE(ENDPOINT_HALT) clears the stall and resets the
data toggle of that endpoint [C].

### 3.4 Deliberate differences at EP0 (invisible to our host)

| Pakon7 | Ours | Why |
|---|---|---|
| bmRequestType not checked: any request with bRequest 0x00-0x0B runs as the standard request of that number | checked | spec behaviour; the host sends only proper standard requests |
| unknown requests ACKed, never stalled (an IN with data times out) | STALL | spec behaviour; the host sends none |
| SET_CONFIGURATION does not reset endpoints | resets EP1/EP6 data toggles (USB 2.0 §9.4.5) and the EP1 message engine | recovery; Windows/WinUSB send it once after enumeration, before any EP1 traffic |
| bcdDevice 0x0002 | 0x01xx | identification (§11 I1); `ids.rs` accepts any bcdDevice for F135 [C] |

---

## 4. Vendor control requests

The host after renumeration uses only these two, from `eeprom.rs` (`eeprom-backup`, `scan::Unit`) and TLB's
`bReadEEPromToRegistry` [C, V capture-xp.md §2]:

| Request | bmRequestType | wValue | wIndex | wLength | Our firmware |
|---|---|---|---|---|---|
| `0xA4` select | 0x40, no data | `0x00A5` = I2C device 0x52 (calibration EEPROM) with the "16-bit offset" flag | 0x1234 (ignored) | 0 | accept **only** `0x00A5`; any other value STALL |
| `0xA9` read | 0xC0 | EEPROM offset (< 0x2000) | 0x1234 (ignored) | 1..64 (host: ≤ 32) | I2C: write the two offset bytes to 0x52, STOP, then read `wLength` bytes from 0x52; return them on EP0. No EP0 OUT data path exists |

EEPROM read on the wire: `S A4 offH offL P S A5 d0 .. dn-1(NACK) P` (7-bit 0x52). A 24Cxx-class EEPROM starts no
write cycle when only the word address is sent [I, standard 24Cxx behaviour]. If the EEPROM does not acknowledge,
the request STALLs (Pakon7 returns `0xCD` filler, fx2-firmware.md §4.2; the host checks section CRCs either way).

Everything else (`A2`, `A3`, `A5`-`A8`, `A9` OUT, `AA`-`AC`, any other code) STALLs. The loader's `A0`/`A3` go to the
boot ROM and our stage-1 before this firmware runs (loader.md); they are not this firmware's business.

---

## 5. EP1 command channel ("PPB")

### 5.1 Framing [C, V]

```
host -> FX2, EP 0x01, one USB packet:   [type][len][addr][payload: len-1 bytes]      total len+2 <= 35
FX2 -> host, EP 0x81, one USB packet:   [type][len][addr][status or code][data ...]   total len+2
```

- One message per packet, one reply per message. `len` 1..33. A message split across packets is not supported
  (Pakon7's reassembly is broken beyond the first packet [C]); the host never splits [C, `usb.rs` sends one transfer].
- **Flow control:** EP1 OUT is re-armed only after the reply packet has been taken by the host; until then the FX2
  NAKs further messages [C, Pakon7 2FCF]. The host always reads the reply before the next send [C].
- Replies are at most 35 bytes; the host reads with a 512-byte request and accepts a short packet [C, `usb.rs`].
- Every message gets exactly one reply within the host's 2000 ms timeout (TLB and ours [C]). Our firmware's worst
  case (a 30-byte PIC read with both I2C waits) must stay far below that: target < 50 ms, hard bound < 1 s (§9).

### 5.2 Reply kinds [C, V]

| Reply | When |
|---|---|
| `07 02 addr code` | every type 2 and type 4 message; any error |
| `01 (N+2) addr S data[N]` | type 1 answered (`S` = the PIC's header byte, or the FX2 STATUS for 0x10) |
| `03 02 addr S` | type 3 answered (one byte read from the PIC, or the FX2 STATUS) |

Host codes (`code`): 0 OK; 1 the I2C slave did not acknowledge its address; 2 bad request (format, length, unknown
type, refused, §5.6); 3 checksum mismatch in a PIC's reply; 5 framing; 7 internal/unexpected I2C state; 8 engine reset
acknowledged (types 6/8); 9 I2C bus error or timeout. Pakon7's codes 4-6 (engine state, framing, endpoint timeout)
stall EP1 for good; ours replies with the code instead (§5.8). Our host maps 0/8 to OK, retries nothing itself in the probe, and treats the rest as
failures (`session.rs` `host_code_name`, `parse_reply`) [C].

`parse_reply` requires `len + 2 ≤` the received bytes, the address byte to match the request, and for types 1/3 the
type to match; data may be longer than requested [C]. So the reply length of a STATUS to 0x10 is free (§5.8).

### 5.3 The FX2's own node, address 0x10

What our host sends to 0x10, in full [C, allow-lists in `session.rs`, `session/init.rs`, `session/lamp.rs`; V captures]:

| Packet | Meaning | Reply (Pakon7, [V]) | Ours |
|---|---|---|---|
| `03 01 10` | STATUS | `03 (n+2) 10 S AA..` (n from the previous local command, quirk) | `03 02 10 S` |
| `01 03 10 02 03` | version word | `01 04 10 S 0F 03` (S has bit 3 set) | identical: data `0F 03` (§11 I1 for identification) |
| `04 03 10 00 85` | clear STATUS | `07 02 10 00` | identical; STATUS = 0 (then bit 7 is re-sampled) |
| `02 04 10 01 8F 00` | PA2 to its idle level | `07 02 10 00` | identical (§7) |
| `02 04 10 01 84 02` | re-arm image capture (`ResetFifos`) | `07 02 10 00` after the arm sequence completes | identical; the argument is ignored (§6.4) |

Execution semantics of the FX2 node [C, fx2-firmware.md §5.3]: the bytes after `addr` are `H, op, args`; `N = H & 0x3F`.
Type 1 executes `op` and returns `N` output bytes (zeroed before the command runs), type 2/4 execute and reply
`07 02 10 00`, type 3 executes nothing and returns STATUS. Local opcodes kept: `0x03` (N = 2 → `0F 03`), `0x84`,
`0x85`, `0x8F`. Optional, cheap and harmless: `0x00` (echo the argument bytes), `0x02` (a NUL-terminated identity
string, Pakon7 returns "F235 Boot" or "ep 6 stall"; ours returns its own name and version, §11 I1), `0x08` (out[0] = 0).
Any other opcode: STATUS = 0x20 (bit 5, "unknown opcode") and a normal reply, as Pakon7 [C]. TLB's reaction to bit 5
on the version read is to send `0x85` and assume version 100 [C]; our host does not depend on bit 5.

### 5.4 STATUS byte (FX2 node) [C, V]

| Bit | Meaning | Ours |
|---|---|---|
| 7 | PA0 is low: a PIC holds its open-drain interrupt line (PicL RC5, pic-firmware.md §2 [C]; that both PICs share PA0 is [I]) | sampled on every main-loop pass and immediately before a STATUS or local reply is built. **The host's poll loop depends on it** (`lamp.rs` reads reg 2 only when bit 7 is set [C]) |
| 5 | last local opcode was unknown | set by an unknown opcode, cleared by `0x85` |
| 3 | last local command was a type-1 read | set by a local read (visible in that read's own reply, [V] `01 04 10 88 0F 03`), cleared by a local write |
| 1, 6 | event flags of another board type; never set on this board (board type 3) | never set in the baseline (bit 1 is reused by §11 I4, opt-in) |
| 0 | command executing (cleared before the reply) | never visible |

### 5.5 Relay to the PICs (any address other than 0x10)

Host addresses: PicL `0x40`, PicM `0x44` (F-135 Plus), `0x20`/`0x24` (F-135) [C, V]. The relay is transparent: the
firmware adds the checksum, runs the I2C transaction and passes the PIC's bytes back; it interprets no PIC command.

| Type | Host payload | I2C on the wire (7-bit address `a = addr >> 1`) | Reply |
|---|---|---|---|
| 1 READ | `01 03 addr N cmd`, len must be 3 | write `[N|0x80, cmd, CK]`; wait **≥ 0.5 ms** †; read `N+2` bytes `[H', d0..dN-1, CK']`; check `CK' = ~(H' + Σd)`, else code 3 | `01 (N+2) addr H' d[N]` |
| 2 WRITE | `02 (n+3) addr n cmd d0..dn-1` | write `[n, cmd, d.., CK]` | `07 02 addr code` |
| 3 STATUS | `03 01 addr`, len must be 1 | read 1 byte | `03 02 addr H` |
| 4 COMMAND | `04 03 addr 00 cmd`, len must be 3, header 0 | write `[0x00, cmd, CK]` | `07 02 addr code` |

Write checksum `CK = ~(addr_byte + H + cmd + Σdata) & 0xFF` with the 8-bit write address byte included. Both sides
agree: Pakon7 sums the address byte [C, fx2-firmware.md §5.2], and the PIC starts its running sum with the address
byte it received on the address match (NL050A 0x04F6-0x04FA loads `SSPBUF` into the sum register 0x124) [C]; every
write on our hardware was acknowledged with clean STATUS polls [V]. (pic-firmware.md §2's "sum of all preceding bytes"
therefore includes the address byte.) Read checksum `CK' = ~(H' + Σd)` excludes the address byte [C, V].

Limits: READ `N` 1..30 (host maximum 0x1E for PicL 0x90 [C]; the PIC accepts at most 30, pic-firmware.md §2), WRITE
`n` 1..29 (host maximum 12 [C, `WRITE_MAX`]). Out of range → code 2.

The **≥ 0.5 ms wait** between the query write and the read † [C: Pakon7 waits a fixed delay of about 0.5 ms
(603 iterations of a 40-clock loop at 48 MHz) only when the write was acknowledged]: the PIC queues the read request
and its main loop builds the reply; reading too early returns the busy header (bit 0, or bit 5 with the request's own
bytes, pic-firmware.md §2), which TLB and our host recover from by STATUS polls and a `cmd 0x07` fetch [C]. Keep 0.5 ms
in the baseline (same busy rate as Pakon7); it is a named constant.

I2C bus: FX2 hardware I2C master, **100 kHz** (`I2CTL` bit 0 = 0). Pakon7 never writes `I2CTL`, so it runs at the speed
the boot ROM set from the C0 config byte `0x04` (bit 0 clear = 100 kHz) [C for no write, V for the config byte
`C0 05 0F 35 F2 07 AA 04`, I for the boot ROM rule]. Ours writes 100 kHz explicitly. Clock stretching by the PIC is
handled by the FX2 hardware. Every wait on the I2C controller is bounded (Pakon7: ~65 k polling iterations, about
0.1-0.3 s [I]); ours: **20 ms per byte phase**, then STOP and code 9.

### 5.6 Safety choke point (new; invisible to our host)

All I2C traffic goes through one function that checks the wire bytes immediately before the START, so no code path
can emit a forbidden frame:

- **Write frames** (`addr|W` followed by header/cmd): address must be one of `0x40, 0x44, 0x20, 0x24` (8-bit); the
  command byte (second byte after the address, for types 1, 2 and 4) must not be on the never-list:
  `0x01, 0x08, 0x0A, 0x0D, 0x10, 0x25, 0x92, 0x94, 0x96, 0x97, 0xD2, 0xDC, 0xDE, 0xDF`, except `0x97` to PicM
  (`0x44`/`0x24`, a RAM flag TLB sends at every start [C, V]). This is our host's `FORBIDDEN_CMDS` (session/init.rs)
  and host-stack §7 F1-F3, F9. A read request also counts: the PIC queues and executes the command of a read request
  [C, pic-firmware.md §2].
- **EEPROM**: only device `0x52`, only the two-byte offset write immediately followed by a read (§4). No other byte
  is ever written to an EEPROM address; `0x50`/`0x51` (boot EEPROM) are never addressed at all.
- Bootloader addresses (`0x22, 0x26, 0x42, 0x46`, and any other address) are refused for every type.
- Refusal: reply `07 02 addr 02`, nothing on the wire.

As implemented (F3, `firmware/src/i2c.c` `i2c_frame`, verified in the emulator) [C ours, V emulator]: `i2c_frame` is
the only code that writes `I2CS.START`; its rule check runs first and a refused frame returns before any register is
touched. Details the list above leaves open: an EEPROM read frame (`0xA5`) is allowed only as the very next frame after
an acknowledged two-byte offset write (a flag that every frame start clears); the offset's high byte must be `< 0x20`;
a PIC write frame needs at least two bytes (header and command); an odd address byte from the host is refused (the
direction bit is the firmware's); `0x97` passes to `0x44`/`0x24` with any data. The relay additionally refuses
malformed messages (type 1: `len` 3, `N` 1..30; type 2: `n` 1..29 and `len = n + 3`; type 3: `len` 1; type 4: `len` 3,
header 0) with code 2 before any I2C. `I2CS` is always written whole (one control bit, the others 0), never
read-modify-write, so a stale `LASTRD` cannot carry into the next frame. Proof: `firmware/test/test_relay.py` replays
captures run 2 and run 4 (724 PIC relays, 32 EEPROM requests) and checks every frame on the wire with an independent
implementation of these rules (`firmware/test/i2cmodel.py` `policy_violations`).

This is a deny-list for commands (so a newly approved read such as dx-diag's `0x0B`/`0x93`/`0x95` needs no firmware
change) and an allow-list for addresses. The host's allow-lists stay the primary control; this layer catches host
bugs and any other program that opens the device.

### 5.7 Every PPB path the host uses

The firmware is transparent to PIC commands, so this is a list of shapes, not of commands [C, the session allow-lists;
V captures run 2 / run 4 and our hardware runs]:

| Stage | FX2 node | PIC traffic (shapes) |
|---|---|---|
| probe | STATUS, version | type 4 ping `cmd 0x00` (PicM), type 3 STATUS (both), type 1 reads `0x02, 0x83` (N 1), `0x84` (N 2), `0x88` (N 4) |
| init | `0x85`, `0x8F = 0`, version | DevInfo: type 2 `0x03 = 01` + type 3 polls + type 1 `cmd 0x07 N 12`; PicM `0x97 = 1`; type 2 writes with STATUS polls after each |
| lamp / poll loop | STATUS every ~200 ms; `0x84` | type 2 `0x80-0x82, 0x87, 0x89, 0x8B-0x8F, 0xD0, 0xD1`, reg-6 acknowledge `{0, mask}`; type 1 `0x02, 0x83, 0x84, 0x88, 0x90 (N 30)`; type 4 `0x8A` |
| dark / LED calibration, scan | `0x84` before every read | PicM type 2 `0x82` (FPGA, 3 data), `0x84` (AFE, 3 data), `0xA5`; type 4 `0xA0, 0xA2`; PicL `0x81` (5 data), `0x82` (12 data), `0x91` (scan DX start) |
| dx-diag | | PicL type 1 `0x0B`, `0x93`; type 2 `0x95` (user-approved, never in the original) |
| stop paths | `0x84` | PicL `0x80 = 0`, `0x81` zeros, `0x82` zeros; PicM `0xA2` |

Timing seen on the original: one transaction every 8-15 ms during init, STATUS polls every ~200 ms when idle
[V capture-xp.md §2]. EP1 and EP6 are independent: commands flow while EP6 streams [V run 4].

### 5.8 Deliberate differences on EP1 (invisible to our host)

| Pakon7 | Ours | Why |
|---|---|---|
| STATUS of 0x10 returns `n` filler bytes `0xAA` (n from the previous local command) | `03 02 10 S` | the host ignores extra bytes [C `parse_reply`]; the quirk carries no information |
| framing/state errors stall EP1 for good (codes 4-6), recoverable only by power cycle | reply `07 02 addr 05`, engine reset; SET_CONFIGURATION and CLEAR_FEATURE(HALT) also reset the engine | the host never sends malformed messages; a permanent stall has no value |
| type 0 leaves the engine stuck; type 5 echoes the receive buffer; types 6/8 reset | type 0 and 5: code 2; 6/8: code 8 and reset | |
| relay to any address, including bootloader and EEPROM addresses | §5.6 refusal | safety |
| type 3 to 0x10 takes its length from the previous command | fixed | |
| relays PicL COMMAND `04 03 40 00 92` (DX stop + calibration; may write the PIC's EEPROM, pic-firmware.md §3.2), which TLB sends once in capture run 4 | §5.6 refusal `07 02 40 02` | on the never-list; our host never sends it [C `FORBIDDEN_CMDS`]; found by the F3 replay [V emulator] |

---

## 6. Image data path

The CPU never touches image data: the GPIF reads 16-bit words from the front end (FPGA [I]) into EP6, and the EP6
FIFO commits 512-byte packets to the host by itself. Everything in this section is a hardware fact of the board's
FPGA interface; the register values are † unless noted.

### 6.1 Interface clock and GPIF registers † [C]

| Order | Register | Value | Meaning |
|---|---|---|---|
| 1 | IFCONFIG | 0xCE | internal IFCLK, 48 MHz, **IFCLK not yet driven out**, ASYNC = 1, GSTATE = 1, GPIF mode |
| 2 | GPIFABORT | 0xFF | stop any GPIF transaction |
| 3 | GPIFREADYCFG | 0xC0 | INTRDY = 1, SAS = 1 (synchronous RDY sampling) |
| 4 | GPIFCTLCFG | 0x00 | CTL0-5 CMOS outputs, not tri-stated |
| 5 | GPIFIDLECS | 0x00 | FD bus not driven when idle (it is an input bus) |
| 6 | GPIFIDLECTL | 0xF7 | idle levels: CTL3 low, CTL0-2, 4, 5 high |
| 7 | GPIFWFSELECT | 0xE4 | FIFO-read uses waveform 0 (single-write 3, single-read 2, FIFO-write 1) |
| 8 | WAVEDATA waveform 0 | §6.2 | the only waveform ever triggered; waveforms 1-3 are never used: ours loads them as "go idle at once" |
| 9 | PORTCCFG, OEC | 0, 0 | port C plain inputs (no GPIF address lines) |
| 10 | PORTECFG bit 7, OEE bit 7 | cleared | no GPIFA8; PE7 an input for now (driven later, §7) |
| 11 | GPIFADRH/L | 0 | |
| 12 | IFCONFIG | **0xFA** | as 1, plus **IFCLK driven out, inverted** (ASYNC = 1, GSTATE = 0). From here the board sees a 48 MHz clock on IFCLK; the FPGA probably runs from it [I] |
| 13 | (endpoint set-up §3.2, then) GPIFREADYCFG | 0x60 | INTRDY = 0, SAS = 1, **TCXRDY5 = 1** (RDY5 input replaced by "transaction count expired") |

Keep this order: the GPIF is fully configured before IFCLK appears on the pin.

Black-box addition (F4 differential, [V emulator]): between steps 7 and 8 Pakon7 also writes `0x11` to 0xE6F4
(GPIFREADYSTAT, read-only in the TRM: no effect). Ours does not write it.

### 6.2 Waveform 0 (FIFO read), as a state table † [C for the encoded values, I for what the FPGA means by them]

IFCLK cycles at 48 MHz. CTL levels listed as CTL5..CTL0.

| State | Kind | Action | Outputs CTL5..0 | Next |
|---|---|---|---|---|
| S0 | decision | test **RDY2** (logic RDY2 AND RDY2) | `11 0111` (CTL3 low) | RDY2 = 1 → S1; RDY2 = 0 → S2 |
| S1 | decision + data | **read FD[15:0] into the EP6 FIFO** (one 16-bit word) | `11 0110` (CTL0 and CTL3 low: CTL0 is the FX2's strobe/acknowledge [I]) | test the **FIFO flag** selected for EP6 (TRM term code 6; selection at its power-on default, §3.2): true → S0, false → IDLE |
| S2-S6 | wait | 256 IFCLK cycles each, no data | `11 0111` | S3, S4, S5, S6, then IDLE (S2-S6 = 1280 cycles = **26.7 µs**) |
| IDLE | | transaction ends: GPIFDONE | GPIFIDLECTL levels | (re-trigger, §6.4) |

Encoding notes (F4, [V emulator] by the differential run): OUTPUT bits 7-6 (no pins with GPIFCTLCFG = 0) are set, as
in Pakon7 (`F7`/`F6`); the eighth entry of each array (the IDLE slot, not executed) holds `07`/`00`/`F7`/`3F`, as in
Pakon7. The only difference in waveform 0's 32 bytes: the LOGIC entries of the non-decision states S2-S6, which the GPIF
does not evaluate; ours writes 0 there, Pakon7 has leftover values. HW-5 confirms.

So RDY2 is the front end's "word available" [I], each S1 pass moves one word, and when RDY2 has been low for a
sample the waveform ends after ~27 µs and must be re-triggered by the firmware. The emulator's GPIF timing runs
(`boot_gpif27us`) used the same 27 µs [C].

### 6.3 FIFO reset and arming sequence (local opcode `0x84`, and once at boot) † [C]

Pakon7 runs this at boot (until it reports success) and on every `0x84`; TLB and our host send `0x84` before every
EP6 read and in every stop path [C, V].

| Step | Action | Wait after |
|---|---|---|
| 1 | mark "arming" (the GPIFDONE handler must not re-trigger, §6.4) | |
| 2 | GPIFABORT = 0xFF | |
| 3 | GPIFIDLECTL = **0x01** (CTL0 high, CTL1-5 low) | ~0.5 ms |
| 4 | GPIFIDLECTL = **0x20** (CTL5 high only) | ~0.5 ms |
| 5 | GPIFIDLECTL = **0x22** (CTL5, CTL1 high) | ~0.5 ms |
| 6 | GPIFIDLECTL = **0x23** (CTL5, CTL1, CTL0 high) | sync delay |
| 7 | FIFORESET 0x80, 2, 4, 6, 8, 0 (all FIFOs: drops any partial EP6 packet) | sync delay between writes |
| 8 | GPIFIDLECTL = **0x37** (CTL0, 1, 2, 4, 5 high, CTL3 low) | sync delay |
| 9 | GPIF transaction count byte 3 (GPIFTCB3) = 0xFF (about 4 G transactions: effectively endless) | |
| 10 | clear STATUS bits 1 and 6 | |
| 11 | **GPIFTRIG = 0x06** (FIFO read into EP6) | |
| 12 | clear "arming"; reply to `0x84` | |

The CTL steps 3-8 look like a reset/restart handshake with the front end (several control lines low, then released
one by one) [I]. Keep the levels, the order and waits of at least 0.5 ms; exact durations are not known to matter.

**Corrections from the F4 differential run** (Pakon7 and ours in the emulator, [V emulator], firmware-f4 report):
- Pakon7 writes `GPIFREADYCFG = 0x60` once more between steps 3 and 4 (same value, no effect). Ours does the same.
- On `0x84` Pakon7's waits are **~5.4 ms each, not 0.5 ms** (the whole `0x84` takes ~16.8 ms; the boot arm 1.6 ms).
  Cause: step 2 aborts a running GPIF, which raises GPIFDONE; Pakon7's handler, seeing "arming", clears GPIFIRQ but not
  the INT4 request in EXIF, so INT4 re-enters continuously (7430 entries in one `0x84`) and the wait loop runs at ~10 %
  speed. When "arming" is cleared, the still-pending INT4 re-triggers at once: a second abort + trigger ~4 µs after
  step 11. At boot the GPIF is idle, so no GPIFDONE and the waits are 0.5 ms. The front end has therefore only ever
  seen ~5.4 ms steps after a `0x84`; **ours waits 5.5 ms on `0x84` and 0.5 ms at boot**, and its handler clears the
  INT4 request in both paths (no interrupt storm, no double trigger). [I: that real hardware storms the same way
  follows from the TRM's EXIF.IE4 being cleared only by firmware.]
After step 8 the idle levels are 0x37, not the 0xF7 of §6.1 (bits 6-7 have no pins; same CTL levels). The data seen
on hardware after this sequence: line markers every 12000 bytes from the first lines on [V session.md §8.9].

### 6.4 Endless capture (GPIFDONE)

- GPIFDONE interrupt (INT4): unless "arming" is set, abort, set GPIFTCB3 = 0xFF, `GPIFTRIG = 0x06`, clear the
  interrupt † [C, Pakon7 37C5]. Data therefore flows whenever the front end strobes RDY2; there is no start/stop on the
  FX2 side. Acquisition is switched by the host through the FPGA (PicM FPGA reg 0 bit 0) [C, V].
- **Latency requirement:** the re-trigger runs in the interrupt handler, never from the main loop, so that I2C
  transactions (up to ~4 ms) and EP0 requests cannot delay it. Pakon7 re-triggers about 2-3 µs after entry [C];
  ours must do the same order (handler entry to `GPIFTRIG` write < 5 µs, measured in the emulator, §15).
- GPIFWF (waveform interrupt) is not used by waveform 0; ours does not enable it.
- No `INPKTEND` is ever written: a final partial packet stays in the FIFO until the next `0x84` flushes it [C]. The host
  sizes its reads in whole 512-byte packets and resets with `0x84` after every read [C, V].
- **EP6 stall watchdog:** if EP6 is ever stalled (by a host SET_FEATURE(HALT)), the main loop clears the stall and
  resets the data toggle; Pakon7 also sets its status string to "ep 6 stall" [C]. Ours does the same (status string
  via op `0x02`). Our host never stalls EP6.
- Host side (for reference): 0x5000-byte bulk IN transfers, 4-16 queued, every transfer full (512-byte packets only),
  lines marked by the LSB of the first sample [V session.md §8.3/§8.9, capture-xp.md §8.3]. The marker and the line
  layout come from the FPGA; the FX2 only moves words.

---

## 7. GPIO † [C]

| Pin | Dir | Level | When | Use |
|---|---|---|---|---|
| PE4 | out | 0 | first thing, before IFCONFIG (§8 step 2) | unknown [I: an enable or reset of the front end]. Pakon7 opcodes 0x8C/0x8D drive it; never sent by TLB or us |
| PA0 | in | | always | PIC interrupt line → STATUS bit 7 when low |
| PA1 | in (untouched) | | | unknown |
| PA2 | out | idle level (below) | after the boot arm | focus-fixture select [I]; set by `0x8F` |
| PA3 | in | | | used only on another board type; ignore |
| PA4, PA5, PA6, PA7 | out | 0, 1, 0, 1 | after the boot arm, **direction first, then levels** (Pakon7 enables the outputs and then writes the levels, so PA5/PA7 drive low for a few instruction cycles first) | unknown; opcode 0x90 (never sent) drives them |
| PE7 | out | 1 | last, **direction first, then level** (same sub-µs low pulse) | unknown; opcode 0x8E (never sent) |

**PA2 and `0x8F`.** Two Pakon7 builds differ here [C, fx2-firmware.md §8]: the F135Driver copy drives PA2 low at boot
and `0x8F` sets `PA2 = (arg != 0)`; the fx35install copy (the one Kodak's installer loads, [V] capture-xp.md §6)
samples PA2 as an input at boot, then drives it at the sampled level ("idle"), and `0x8F 0` = idle, `0x8F ≠0` = the
inverted idle level. Ours follows the **fx35install** behaviour: identical to the F135Driver build whenever PA2 reads
low at boot, and the right thing if the board pulls it high. The host only ever sends `0x8F 0` [C]. Reading PA2's
boot level is one of the bring-up observations (§18).

**As observed and implemented (F4, [V emulator] differential run).** Exact order: PE4 `OEE |= 0x10` then
`IOE &= ~0x10` (read-modify-write: the latches of PE input pins take the pins' levels, so PE7's later "low pulse"
exists only if PE7 reads low at that moment); at step 7: PA2 sampled as an input, `OEA = 0xF4` (PA2 and PA4-7 driven
from their latches, 0), then **one write sets PA7, PA5 and PA2 high** and PA4/PA6 low, **then PA2 is set to its sampled
level**: on a board whose PA2 reads low at boot, PA2 goes low, high (~1 µs), low; then `OEE |= 0x80`, `IOE |= 0x80`.
Ours does exactly this (same read-modify-write pattern, so the same latch contents whatever the reset state).

The original pin order, including the brief low pulses, is reproduced in the baseline (conservative: identical pin
waveforms). Driving the levels before enabling the outputs would be cleaner; it is listed in §11 as not worth the risk
until the pins' functions are known.

---

## 8. Start-up order, renumeration, suspend

| Step | Action | Evidence |
|---|---|---|
| 1 | clear IDATA, set the stack; I2C driver idle; interrupts on (only what §8.1 lists) | [C] |
| 2 | CPUCS = 0x10; PE4 output low | † [C] |
| 3 | GPIF and IFCLK set-up, §6.1 steps 1-12 | † [C] |
| 4 | REVCTL, endpoint configuration and FIFO resets, EP6FIFOCFG, GPIFREADYCFG 0x60, EP6AUTOINLEN, EP6GPIFPFSTOP (§3.2, §6.1 step 13) | † [C] |
| 5 | EP1 message engine reset; EP1 OUT armed | [C] |
| 6 | arm sequence §6.3 | † [C] |
| 7 | GPIO PA (§7), then PE7 | † [C] |
| 8 | STATUS = 0; status string set | [C] |
| 9 | `USBCS |= DISCON | RENUM`; wait **~3 s**; clear DISCON → the device re-enumerates as `0F05:F135` | [C], [V] emulator 3.05 s, hardware: F135 seen on a root-hub port (fx2-firmware.md §9.4) |
| 10 | main loop: SETUP handling, suspend, EP1 engine, PA0 sampling, EP6 stall watchdog | [C] |

All of steps 2-8 complete within a few milliseconds of the start, while the boot-ROM identity is still connected
(DISCON is set about 4 ms after the release in the emulator [C]).

### 8.1 Interrupts

| Source | Use |
|---|---|
| INT4 (GPIF/FIFO) | GPIFDONE re-trigger (§6.4); highest priority of ours. As implemented (F4): `INTSETUP = 0x02` (INT4SRC, no autovector), `GPIFIE = 0x01`, EX4 + PX4, handler in `crt0.asm` (A and DPTR only) |
| Resume (vector 0x33) | ends the 8051 idle of a suspend (§8.2); ERESI on, the handler clears RESI |
| INT2 (USB) | optional: SUDAV, USBRESET, HISPEED, SUSPEND may be polled in the main loop instead (as our stage-1 does); EP0 timing is not critical at millisecond scale |
| INT3 (I2C) | optional: the I2C master may be polled with bounded waits, since only the GPIF path is time-critical |

The design choice (polled USB and I2C, interrupt-driven GPIF) keeps the code small and makes the time-critical path
independent of everything else. Main-loop period without I2C activity: < 100 µs; with a 30-byte PIC read: ~4 ms.

### 8.2 Suspend, reset, speed

- **Suspend:** Pakon7 enters the FX2's low-power suspend on a bus suspend [C, 4625]: the oscillator stops, so IFCLK to
  the FPGA stops; the PICs keep running (lamp and motor stay as they were). The baseline does the same. Whether any
  host OS ever suspends the scanner during a session is open (§18); improvement I2 covers a safe reaction.
- **USB bus reset:** the FX2 core resets its endpoint state; the firmware swaps descriptors (full/high speed) and
  resets the EP1 engine. Remote wakeup: accepted as a feature (declared in the descriptor), never used.
- **Full speed:** EP1 works (64-byte packets); EP6 does not exist; image reads are impossible, as with Pakon7.

---

## 9. Timing summary

| Item | Pakon7 | Ours (baseline) | Host limit |
|---|---|---|---|
| Disconnect during renumeration | ~3 s † [C, V emulator] | ~3 s | arrival watch 15 s (loader.md §4) |
| Query write → reply read (PIC) | ~0.5 ms † [C] | 0.5 ms | busy replies handled by the host |
| I2C wait bound | ~0.1-0.3 s [I] | 20 ms per phase | 2000 ms per transaction |
| Worst-case EP1 transaction | a few ms [I] | < 50 ms target | 2000 ms |
| GPIFDONE → re-trigger | ~2-3 µs † [C] | 2.9 µs max, entry → trigger 2.6 µs [V emulator, also under I2C + EP0 load] | FPGA buffering unknown |
| GPIF no-data timeout | 26.7 µs † [C] | same (waveform) | |
| Arm sequence (`0x84`) | ~~about 1.5 ms~~ ~16.8 ms (boot arm ~1.6 ms) [V emulator, §6.3 correction] | 16.6 ms (boot 1.5 ms) | 2000 ms |
| STATUS bit 7 freshness | every main-loop pass | every pass and before every reply | host polls every 200 ms |

---

## 10. What we leave out

### 10.1 Not needed (the host never uses it) [C: host code and allow-lists; TLB/TLA/TLC use no other FX2 opcodes, host-stack §3.3]

| Pakon7 feature | Why not |
|---|---|
| Vendor `A2` (8-bit-address EEPROM read/write), `A3` (read/write any XDATA), `A5`, `A6`, `A7`, `A8` (renumerate on request), `AA`/`AB` (I2C speed), `AC` (send memory from an address) | the host uses only `A4` + `A9` IN after renumeration (§4); `A3` belongs to the loader's stage-1 |
| `A4` selecting anything but `0xA5` | only the calibration EEPROM is read |
| Local opcodes `0x01` (bookkeeping), `0x03` sub-ops 1/2 and N = 4, `0x04`-`0x07`, `0x09`, `0x81`-`0x83` (clear bits that are never set on this board), `0x8C`/`0x8D` (PE4), `0x8E` (PE7), `0x90` (PA4-7) | never sent; the pins keep their boot levels |
| Board-type-2 logic (PA3 events, STATUS bits 1/6) | other boards |
| Relay type 5 (echo) | never sent |
| GPIF waveforms 1-3, GPIFWF handler | never triggered |
| UART `printf`, breakpoint debug aid, formatted status strings | dead code / debug |
| The GPIF transaction-offset bookkeeping (variables that `PknInit` exposes as 0x8A/0x8B) | unused in Pakon7 |
| Support for other boards (`AA05`/`AA08`: Pakon5/Pakon8, different waveforms and pins) | F-135 / F-135 Plus (`AA07`) only; the loader refuses our image for other boards (§13) |

### 10.2 Not in the release build; experiments by the tier rules

The project's safety rules are tiered by what a mistake costs (CLAUDE.md "Safety", user decision 2026-12-07):
reversible experiments are open, writes to backed-up EEPROMs are deliberate and approved per kind, and potentially
permanent writes (PIC flash/bootloader, boot EEPROM `0x50`/`0x51`) need a written plan with backup and recovery path
that the user approves. This list is not fixed either: if the factory firmware or software could do something and it
is useful (e.g. calibration-EEPROM writes for a calibration feature), it can move into the release build, decided
case by case and kept in its tier (backup + read-back for tier 2, an approved plan for tier 3), with the §5.6 choke
point extended for exactly that path. Until such a decision, the **release build** (the image the app ships and loads
for scanning) contains none of the paths below and keeps the §5.6 choke point exactly as specified. An **experimental
build** (separate image, separate bcdDevice, never the app's default) may add a tier-1 path (e.g. arbitrary RAM pokes,
other I2C addresses for reads, unused pins/opcodes) when an experiment needs it; a tier-2 path (an EEPROM write) only
for an approved experiment, with backup and read-back; tier-3 paths only under an approved plan.

Left out of the release build:

- Any EEPROM write path: `A2`/`A9` OUT, the EEPROM write routine, the boot-EEPROM size probe; any I2C write to
  `0x50`/`0x51`, and to `0x52` beyond the two-byte offset of a read (host-stack §7 F5, F6).
- Arbitrary memory writes (`A3` OUT) and anything that changes the I2C checksum convention (`PknInit`'s `0x89`).
- Any frame to a PIC bootloader address, the bootloader-entry and flash commands, PIC data-EEPROM writes, soft reset
  and jump-to-boot (host-stack §7 F1-F4, F9), enforced at the I2C choke point (§5.6).
- `PknInit` opcodes `0x86`-`0x8B`.
- Autonomous PIC traffic in the baseline: the baseline firmware sends nothing to a PIC that the host did not ask for.
  (Improvements I2 and I5 relax this only for fixed, already-approved packets, opt-in.)

---

## 11. Improvements over the original

Rules (user, 2026-12-07): the baseline (§17 F1-F9) stays behaviour-compatible with the current host driver;
improvements come after it as separate, optional milestones; each is switchable or detectable by the host, so the host
works with either firmware; no improvement in the release build touches PIC flash, EEPROM writes or anything on
host-stack §7 (experiments follow the tiers in §10.2).

**Detection and switching (I1, prerequisite).** The host recognises our firmware by bcdDevice `0x01xx` at enumeration
(the loader already reads it, `ids.rs`). Only then does it send the capability read, a new local opcode that no Kodak
build has (Pakon7/Pakon5/Pakon8/PknInit use 0x00-0x09, 0x81-0x90 [C]):

```
READ  01 03 10 N C0            -> 01 (N+2) 10 S  'P' 'X' major minor caps_lo caps_hi enabled_lo enabled_hi ...
WRITE 02 05 10 02 C1 lo hi     -> 07 02 10 00     enable optional features (bit mask), default all off
```

Opcode values 0xC0-0xC7 are reserved for ours; none is in the host's `FORBIDDEN_CMDS`. Pakon7 would answer `0xC0` with
STATUS bit 5 and zeros, which is also a safe detection if a host ever probes without the bcdDevice check (then it
sends `0x85`, as TLB does after bit 5). Every feature below is off until the host enables it, except those that are
inherent to enumeration (I7, I8, I10), which the host detects from the descriptors.

| # | Improvement | Benefit | Risk to PICs / FPGA / lamp | Host change | Switch / detect | Priority |
|---|---|---|---|---|---|---|
| I1 | Identity: distinct bcdDevice, `0xC0` capabilities, `0x02` identity string, error counters (I2C NAK/timeout/checksum, GPIF re-triggers, EP6-full events, EP1 framing errors) in a `0xC2` read. As implemented (F2-F4), `01 03 10 07 C2` returns 7 bytes: I2C NAK, I2C timeout, I2C checksum (saturating), GPIF re-triggers (wrapping, counted by the GPIFDONE handler), EP6 full (always 0 so far), EP1 framing (saturating), PA2's boot level (0/1, §18 q1) | the host and logs know which firmware runs; field diagnosis | none (reads of FX2 RAM) | read and log on connect | bcdDevice; `0xC0` | first; part of the baseline milestone F2 (invisible to the current host) |
| I2 | **Host-loss safety ("dead-man")**: once armed with a timeout T (e.g. 10 s), if no EP1 message arrives for T, or on USB reset, suspend or SET_CONFIGURATION 0, the firmware itself sends **exactly** the verified stop packets: PicL `0x81` zeros, `0x82` zeros, `0x80 = 0`, PicM `0xA2` (session.md §7.9 lamp-off, motor stop), then records "dead-man fired" in STATUS/caps | the LEDs and the film motor no longer stay on when the host crashes, is killed, or the cable is pulled (the lamp-off hazard: the LEDs only go dark when the currents are zeroed) | firmware-originated PIC writes, but only these fixed, approved packets, through the §5.6 choke point, only when the EP1 engine is idle; never on by default | arm with timeout at session start, disarm at clean exit; the 200 ms poll tick is the keep-alive; report "fired" to the user | enable bit + `0xC3 {T}`; caps | **high**: real safety gain |
| I3 | Recoverable EP1 errors (no permanent stall) | no power cycle after a malformed packet | none | none | — | in the baseline (§5.8) |
| I4 | **EP6 overrun reporting**: set STATUS bit 1 (TLB's own meaning, "FIFO overflow", host-stack §3.3 [C]) and count events when the front end signals data (RDY2) while EP6 is full; cleared by `0x81` (Pakon7's clear for bit 1) | a scan that lost data (host too slow, OS hiccup) is detected instead of producing a silently sheared strip | none (reads GPIF/FIFO flags only) | scan/capture: check bit 1 on every tick, end or mark the strip; our host currently uses only bit 7, so the bit is harmless when not enabled | enable bit; caps | high; needs an emulator/hardware check that RDY2-while-full is observable from the 8051 [I] |
| I5 | Batched poll: one local read `0xC4` performs the poll tick's pure PIC reads (PicL/PicM reg 2, PicL `0x83`, `0x84`, `0x88`) and returns them with their headers | one EP1 round trip instead of up to six; lower latency for film-entry events | firmware-originated PIC **reads** only (no reg-6 acknowledge, no `0x90`, which consumes the DX queue [I]); a busy header is passed back and the host falls back to single reads | `lamp::tick` variant | enable bit; caps | low |
| I6 | Interrupt notification: an alternate setting 1 of interface 0 adds an interrupt IN endpoint (EP8, 0x88) that reports PA0 falling edges | no 200 ms STATUS polling; events arrive at once | none | `SET_INTERFACE(1)` when supported; poll loop driven by notifications with a slow fallback poll | alt setting present in the descriptors; opt-in by selecting it | low |
| I7 | **Microsoft OS 2.0 descriptors** (§14): Windows binds WinUSB to `0F05:F135` automatically | no Zadig step for the F135 identity on Windows 8.1+ | none to hardware; a malformed BOS could make Windows fail enumeration (recover: power cycle, load Pakon7) | none required; installer docs drop the F135 Zadig step | bcdUSB `0x0201` + BOS in the descriptors | medium |
| I8 | Shorter renumeration disconnect (e.g. 1 s instead of 3 s) | faster load | none to hardware; some hubs/OSes may miss a short disconnect (USB needs only 2.5 µs, OS debounce is ~100 ms [I]). The ASMedia-hub failure (fx2-firmware.md §9.4) is unexplained, so measure on both port types first | none (arrival timeout already 15 s) | build constant; visible as arrival time | low |
| I9 | Loader without stage-1: our image is entirely ≤ 0x1B3F, so the boot ROM's `A0` alone loads it; larger `A0` chunks | simpler, faster load (no stage-1, no `A3` pass) | none (boot ROM `A0` only, as today) | `loader::plan` variant for our image (identified by digest) | image digest | medium; after F9 |
| I10 | Per-unit USB serial number from the calibration EEPROM (section A offset 0x10, u32, CRC-checked, read-only at boot; fallback "010-203-04") | two scanners on one PC are distinguishable; the GUI knows the unit before any EEPROM read | an EEPROM read (device 0x52) before connecting; bounded; no write | none required; GUI may show it | string 3 differs from "010-203-04" | low; note: on Windows each serial is a new device instance (WinUSB binding again unless I7) |
| I11 | Firmware deny-list (§5.6) | defence in depth for PIC/EEPROM safety | none | none | — | in the baseline |

**Considered and rejected:**

| Idea | Why not |
|---|---|
| Faster EP6 (bigger buffers, a different endpoint, a changed waveform without the 27 µs timeout) | the observed rates (~7 MB/s at Base 16, 586 lines/s at Base 8 [V]) are far below what the FX2 moves; a different endpoint breaks compatibility; changing the waveform changes the FPGA handshake, whose meaning is only inferred |
| Firmware I2C retries for writes | writes are not idempotent; the host already retries what TLB retries |
| Lamp/motor/thermal policy in firmware (beyond I2's fixed stop) | policy stays in the host where it is tested against TLB; the firmware stays a transport |
| Glitch-free pin start-up (levels before directions, §7) | the pins' functions are unknown; the original's short pulses are part of the known-good behaviour. Revisit when a schematic or scope trace exists |
| Reloading firmware without a power cycle (the FX2 core's `A0` may stay active after renumeration [I, TRM check]) | the board state after a hot reload is untested; power cycle stays the fallback |

---

## 12. Toolchain

**Proposal: C with SDCC, plus one small assembler file for the vectors and the GPIFDONE handler.**

| Item | Choice |
|---|---|
| Compiler | **SDCC 4.5.0** (mcs51 port; current release line; pin the exact version, record `sdcc --version` in the build log). Portable install in `D:\Tools\sdcc-4.5.0` (extract the Windows release; verify against the checksums SourceForge publishes for the file, record the SHA-256 in `firmware/TOOLCHAIN.txt`). Linux/macOS: the same version from the source tarball or a distro package of that version |
| Assembler / linker | SDCC's `sdas8051` / `sdld` (same package). Fallback for an all-assembler build: ASEM-51 V1.3, already in `D:\Tools\asem51` (used by the decompilation; its use there does not taint our sources) |
| Libraries | none: no SDCC library calls in the time-critical code; our own FX2 register header from the TRM; SDCC's mcs51 runtime (GPL with linking exception) only if the compiler pulls helpers in |
| Model | `--model-small`, ~~`--code-loc 0x0000`~~ **`--code-loc 0x0100`** (vectors, start-up and the INT4 entry are an absolute area at 0x0000-0x007F, F1), `--code-size 0x1B40`, `--xram-loc 0xE000 --xram-size 0x0200`, `--iram-size 256`; descriptors at fixed, even addresses in code space (code space is on-chip RAM on the FX2): **0x19E0-0x1B35** since F4 (`descr.h` `DESC_BASE`), so the code can grow from 0x0100 to 0x19DF; F4's image is 4558 bytes, code ends near 0x1190 |
| Why C | readable against this spec, reviewable by the main session, unit-testable logic; the GPIF ISR and start-up in assembler for exact latency |
| Size budget | ≤ 6 KB code + descriptors (the Cypress-framework stage-1 with all of Vend_Ax is 4.4 KB; our feature set is smaller) |

**Reproducibility.** The build (`firmware/build.py`, Python 3 standard library only) runs SDCC with fixed flags,
packs the `.ihx` into standard Intel HEX (16-byte records, address order), and compares the result with the
committed `firmware/pakon-fx35-fw.hex`: two builds with the pinned SDCC must give byte-identical files (whole-file
compare). The `.ihx` carries no timestamps. `cargo` never needs SDCC: the committed `.hex` is what the crate embeds.

**Image form.** Standard Intel HEX: type-00 records and one type-01 end record, no extended-address records, valid
checksums, no overlaps; exactly what `ihex::Image::parse` and `ihex::parse_records` accept [C]. Address order is fine:
the loader holds the 8051 in reset during the whole `A0` pass, so the reset vector need not be the last record.

---

## 13. Host integration

- `firmware.rs`: a new `KnownFirmware` entry `{ name: "pakon-fx35-fw", bcd_device: 0xAA07, digest, note: "our own
  firmware" }`, where `digest` is `Image::digest()` of the committed hex (segment-based, independent of the record
  layout [C]); and `pub const OWN: &str = include_str!(...)` so no user file is needed. A unit test parses `OWN`, checks
  its digest against the table, that every byte lies in 0x0000-0x1B3F and that 0x1F92/0x3F92 are not in the image.
- `loader::select` already checks the board's bcdDevice: our image is accepted only for `AA07` [C].
- CLI/GUI: `load-firmware` without `--firmware` loads `OWN` (milestone F10); `--firmware <Kodak hex>` stays for the
  Pakon7 fallback, with the same digest allow-list.

**As built (F5)** [C ours; tests]:
- `firmware.rs`: `KnownFirmware` gained `bring_up: bool`. Three entries for our images, all for the board's boot-ROM
  rev `AA07`: `pakon-fx35-fw` (release), `pakon-fx35-fw-hw1` and `pakon-fx35-fw-hw2` (bring-up only, §16).
  `OWN`, `OWN_HW1`, `OWN_HW2` are `include_str!` of `firmware/pakon-fx35-fw.hex`, `-hw1.hex`, `-hw2.hex`;
  `OwnStage::{Full, Hw1, Hw2}` gives each image's text, file name and the bcdDevice it arrives with (`0x0101`,
  `0x01F1`, `0x01F2`). Test `own_images_are_known_and_in_range`: each embedded image parses, its digest is in the
  table (for `AA07`), every segment lies in 0x0000-0x1B3F, 0x1F92/0x3F92 are not in it, and its load plan has only
  `A0` transfers. **A rebuilt image changes its digest: update the table with it** (the test fails until then).
- CLI: `load-firmware --own [--stage hw1|hw2|full] [--dry-run] [--verify]` loads the embedded image through the same
  path as a file (`loader::plan`, `job::load_firmware`, `loader::select`); `--firmware <hex>` is unchanged and the
  two are mutually exclusive (one is required). The dry-run prints the same lines as for Pakon7, labelled
  `(embedded) <file name>`, plus a "bring-up build" line for HW-1/HW-2. Plans: release 324 transfers, HW-1 180, HW-2
  229, all `A0` (resets, our stage-1, the image; no `A3` pass, since nothing is above 0x1B3F). The loader still loads
  and starts the stage-1 first, as for Pakon7; skipping it is improvement I9 (milestone I-d). After a real load the
  CLI notes it if the arriving bcdDevice is not the one the image should report.
- Not yet: the default without `--firmware` stays an error until F10; the GUI's firmware picker is unchanged.
- Session code: unchanged for the baseline. After F10, `session` reads `0xC0` when bcdDevice is ours (I1).
- The emulator harness (§15) is ours and may move from `work/decomp/firmware/tools/` to `firmware/test/` for the
  firmware's own tests; runs that load Pakon7 stay in `work/`.

---

## 14. Windows: Microsoft OS 2.0 descriptors (improvement I7)

**Can it work?** Yes, for the `F135` identity. Windows 8.1 and later read the BOS descriptor of a device whose bcdUSB
is ≥ 0x0201; a "Microsoft OS 2.0 platform capability" there names a vendor request code; Windows fetches the MS OS
2.0 descriptor set with it (`bmRequestType 0xC0`, `bRequest` = that code, `wIndex 0x0007`) and installs WinUSB for a
compatible ID "WINUSB". Our firmware provides:

| Piece | Content |
|---|---|
| Device descriptor | bcdUSB **0x0201** (only change) |
| BOS (GET_DESCRIPTOR type 0x0F) | BOS header; USB 2.0 Extension capability with **LPM not supported** (bmAttributes 0); platform capability with the MS OS 2.0 UUID `D8DD60DF-4589-4CC7-9CD2-659D9E648A9F`, dwWindowsVersion 0x06030000, the set's total length, a vendor request code of our choice outside `0xA0`-`0xAC` (proposed `0xB7`; `0xA0` in particular may be served by the FX2 core itself, §18 q9) |
| MS OS 2.0 set | set header (Windows 8.1); compatible ID `WINUSB`; registry property `DeviceInterfaceGUIDs` (REG_MULTI_SZ) with our own fixed GUID. No configuration/function subsets: the device has one interface |

**Why the GUID property is required:** nusb (0.2.9, the version in our lock file) opens a WinUSB device through the
`DeviceInterfaceGUIDs` (or `DeviceInterfaceGUID`) registry value and fails without it
[C: `nusb-0.2.9/src/platform/windows_winusb/enumeration.rs` line 312].

**FX2 detail:** serve the BOS and the MS OS 2.0 set with the EP0 data written by the firmware (manual length,
packets of 64 bytes, length `min(wLength, total)`), not the `SUDPTR` automatic mode, which the FX2 designed for the
classic descriptor types [I, TRM check in F-I7].

**Risks to the host:**
- A malformed BOS or set makes Windows fail the enumeration ("device descriptor request failed", Code 43). No hardware
  effect; power-cycle and load Pakon7 to recover; develop it in the emulator first and test on a spare Windows install.
- Windows caches OS-descriptor results per VID/PID/bcdDevice [I]; our distinct bcdDevice (§3.1) keeps that cache
  separate from Pakon7's, and each new firmware version that changes the set must bump bcdDevice.
- An existing Zadig WinUSB binding for `VID_0F05&PID_F135` still matches and wins; both are WinUSB, so nothing changes.
- On Linux and macOS the BOS is ignored or harmless.
- **Not covered:** the boot-ROM identity `0F05:F235` (rev AA07) gets its descriptors from the boot EEPROM, which we never
  write, so the loader still needs a WinUSB binding for F235 (Zadig, or an INF shipped with the application). Only the
  second binding disappears.

---

## 15. Test strategy (offline)

| Level | What | Tool | Proof |
|---|---|---|---|
| Build | reproducible hex; size and address-range checks; descriptors parse (device/config/strings at the fixed address); no image bytes at 0x1F92/0x3F92 | `firmware/build.py`, Rust unit test on the embedded hex | whole-file compare of two builds; `cargo test` |
| Logic | the EP1 framing, relay and checksum code compiled for the host as well (the same C, a test `main`), fed with the captured EP1 conversations | host C compiler or SDCC + emulator | byte-equal replies |
| Emulator, single image | our firmware in our 8051 emulator (`mcs51emu.py` + `fx2model.py`, extended with: EP1 OUT/IN buffers, the I2C master registers and interrupt, PIC slave models that follow pic-firmware.md §2 (header byte, checksums, busy, reply buffer), EP6 FIFO-full flag, RDY2 source, cycle counting) | Python 3, our own code | enumeration as `0F05:F135`; the probe, init, lamp, dark-read and scan command streams from captures run 2/4 and from our host's `--dry-run` plans give the captured replies (except §5.8); an I2C monitor proves no frame ever violates §5.6 (plus a small vector set of refused packets); GPIFDONE latency < 5 µs while an I2C read and an EP0 request are in progress |
| Emulator, differential (work/ only) | the same stimuli to Pakon7 (user's copy) and to ours | same | equal: EP1 replies, I2C wire bytes, final values of every FX2 register in §3.2/§6.1, WAVEDATA for waveform 0, pin levels and their order; listed differences only |
| Host | `cargo test`, `cargo clippy --all-targets`; the session replays (`session/replay.rs`) and the simulator are unchanged | cargo | green before and after |

### 15.1 F4 differential result (Pakon7 fx35install copy vs ours, emulator, [V emulator])

Equal: the come-up pin trajectory (PA2 high and PA2 low boards), the pins after enumeration and after `0x8F 0/1/0`,
the order and values of §6.1 steps 1-12 and §3.2/§6.1 step 13, the `0x84` register sequence and its timing (16.6 vs
16.8 ms), the suspend writes (WAKEUPCS, SUSPEND, PCON.0). Waveform 0: equal except the don't-care LOGIC entries of
S2-S6 (§6.2). Listed differences in the final register state, all deliberate:

| Register | Pakon7 | Ours | Why |
|---|---|---|---|
| USBIE 3D, EPIE 0C, USBERRIE 01, INTSETUP 0B, EIE 07 | interrupt-driven USB/EP1/I2C | INTSETUP 02, EIE 04 (INT4 only), USBIE/EPIE 0 | polled USB and I2C (§8.1) |
| GPIFIE | 03 (DONE + WF) | 01 | GPIFWF unused (§6.4) |
| EIP | 00 | 04 | PX4: GPIFDONE highest (§8.1) |
| EP2CFG/EP4CFG/EP8CFG | 20/20/60 | 00 | valid bit clear in both (unused endpoints) |
| BREAKPT, BPADDRH/L (0xE605-7) | 06, B1A2 | power-on | debug breakpoint on a data address (fx2-firmware.md register table: "debug aid, harmless") |
| 0xE6F4 GPIFREADYSTAT | 11 written | not written | read-only register (§6.1) |
| TOGCTL | 00 | 36 | ours resets toggles on SET_CONFIGURATION (§3.4) |
| CKCON | 00 (MOVX stretch 0, set after renumeration) | 01 (power-on) | ours keeps the default; I2C wait bounds are calibrated with it |
| `0x84` | INT4 storm while arming, double trigger after | one trigger, handler clears INT4 | §6.3 corrections |

Is the emulator trustworthy? It is ours, it runs Pakon7's whole come-up and matches the hardware where comparable
(renumeration at 3.05 s, loader.md §10) [V]. It does not model USB electrical timing, real GPIF/FPGA timing, the hub or
Windows; those are hardware stages. The SDCC simulator `ucsim` (s51) models a plain 8051 without FX2 peripherals, so
it adds nothing here.

---

## 16. Hardware bring-up (main session, with the user)

Every stage has the same fallback: **power-cycle the scanner** (the FX2 loses its RAM and comes back as `0F05:F235`
from the boot ROM), then load Pakon7 with the existing loader if needed; `lamp-off` works with either firmware once
the relay works. Nothing in any stage writes non-volatile memory.

| Stage | Firmware build | Host action | Pass | Extra fallback |
|---|---|---|---|---|
| HW-1 | "local only": enumeration, EP0, EP1 engine, FX2 node; **no I2C, no pin set-up, no IFCLK, no GPIF** (the board stays as the boot ROM left it: pins inputs, no IFCLK) | `load-firmware --own --stage hw1`; `list`; `probe --fx2-only` (FX2 STATUS, version, STATUS; nothing to a PIC address) | arrives as `0F05:F135` rev 0x01xx on the root-hub port; `03 02 10 S`, `01 04 10 08 0F 03` | |
| HW-2 | + pins, IFCLK, GPIF arm (§6, §7), still no I2C | same; observe PA2's boot level via `0xC2`; LEDs/front panel unchanged by eye | stable for 10 min of STATUS polls; bit 7 follows the PICs' line | |
| HW-3 | + I2C relay, read-only use | `probe` | every reply equal in shape and value to session.md §5 (Pakon7) | |
| HW-4 | full baseline | `init`, `lamp-off`, then `lamp-test --seconds 10` | writes acked, `0x83` bit 4 after lamp-off, temperatures as with Pakon7 | `lamp-off` with Pakon7 after a power cycle if unsure |
| HW-5 | full | `dark-read`, `dark-cal`, `led-cal` | markers every 12000 B from the start, no short transfers; calibration values within noise of a Pakon7 run on the same day | |
| HW-6 | full | `scan` Base 16 and Base 8 neg, Stop/Ctrl-C paths, `frames` | strip comparable to a Pakon7 scan of the same strip; LEDs dark and motor stopped on every stop path | |
| HW-7+ | improvement builds | per §11 | per §17 | |

Port: a USB 2.0 port on the chipset's root hub (fx2-firmware.md §9.4). HW-1 on the ASMedia-hub port as well, once, to
see whether our come-up behaves differently there (§18).

### 16.1 Stage builds HW-1 and HW-2 (as built) [C ours, V emulator]

`python -I firmware/build.py --stage hw1|hw2|full` (default `full`). The stages are preprocessor switches, so excluded
code is not compiled in at all: `firmware/src/stage.h` turns `FW_STAGE` (passed as `-DFW_STAGE=1`/`2`; the full build
passes nothing) into `FW_HAS_GPIF` and `FW_HAS_I2C`; build.py also leaves `gpif.c` (HW-1) and `i2c.c` (HW-1, HW-2) out
of the link, and assembles `crt0.asm` with the symbol `FW_NO_GPIF` for HW-1 (a generated wrapper in the scratch
directory, since `sdas8051` has no `-D`): the GPIFDONE handler and its flag are then absent and the INT4 vector is a
bare `RETI`. build.py checks the linker map: a stage image that links any excluded symbol (`_i2c_frame`,
`_gpif_init`, `_gpif_done_isr`, ...) fails the build. The full image is byte-identical to the image before the switch
existed (whole-file compare).

| Build | File | bcdDevice | Contains | Left out |
|---|---|---|---|---|
| HW-1 | `firmware/pakon-fx35-fw-hw1.hex` (2254 B) | `0x01F1` | start-up with `CPUCS = 0x10` (the delays are calibrated for 48 MHz), endpoint configuration (REVCTL, EP1/EP2/4/8/EP6 CFG, FIFORESET), EP0 standard requests, renumeration, suspend, EP6 stall watchdog, EP1 engine, FX2 node 0x10 | I2C; PE4, port A, PE7; IFCONFIG; GPIF registers and WAVEDATA; EP6FIFOCFG, GPIFREADYCFG, EP6AUTOINLEN, EP6GPIFPFSTOP; INT4 (INTSETUP, GPIFIE, GPIFIRQ, EIE/EIP); the arm sequence |
| HW-2 | `firmware/pakon-fx35-fw-hw2.hex` (3045 B) | `0x01F2` | HW-1 + everything of §6, §7 and §8.1 exactly as in the full image | I2C (`I2CTL` is not even written) |
| full | `firmware/pakon-fx35-fw.hex` | `0x0101` | everything | |

Behaviour of the stage builds where they differ from the full image:
- **Relays** (any address other than 0x10, every type) get the §5.6 refusal **`07 02 addr 02`** (code 2), with
  nothing else done. Our host reports it as code 2, "format error" (`session.rs` `host_code_name`).
- Vendor `A4`/`A9` STALL (no calibration EEPROM without I2C), as any unsupported request (§4).
- HW-1: local opcodes `0x84` and `0x8F` are unknown opcodes (STATUS bit 5, normal `07 02 10 00` reply), nothing is
  touched. Op `0xC2` returns 0 for the I2C counters (both stages) and for the re-trigger count and PA2's boot level
  (HW-1); in HW-2 byte 6 is PA2's boot level, the §18 q1 observation.
- Op `0x02` identity: `pakon-fx35-fw 0.2 hw1` / `... hw2`.

Load: `pakon-fx35 load-firmware --own --stage hw1` (or `hw2`), `--dry-run` first (§13). Both images are in the
host's allow-list marked bring-up only (`KnownFirmware.bring_up`).

Proof (`firmware/test/test_stages.py`, emulator, [V emulator]): two builds per stage byte-identical and equal to the
committed files; HW-1 enumerates as `0F05:F135` rev `01F1`, answers `03 01 10` → `03 02 10 00` and `01 03 10 02 03`
→ `01 04 10 08 0F 03`, STATUS bit 7 follows PA0, every relay type gets `07 02 addr 02`; and from reset through all of
that the register-write log has no write to any pin, IFCLK, GPIF, FIFO-interface, INT4 or I2C register and the I2C
bus monitor sees no frame (HW-1 writes only CPUCS, FIFORESET, REVCTL, EP1-EP8 CFG, USBIRQ, USBCS, TOGCTL,
EP1OUTBC/EP1INBC, EP0CS, SUDPTRH/L, SUDPTRCTL). HW-2: rev `01F2`; its 170 pin/IFCLK/GPIF/WAVEDATA writes from reset
to renumeration, and those of one `0x84`, equal the full image's in order and value; no I2C register write, no frame.

### 16.2 Hardware results

**HW-1 passed, 2026-12-08** [V hardware, F-135 Plus, root-hub port, Windows 11, CLI built from commit 37c642d]:
power-cycled board `0F05:F235` rev `AA07` → `load-firmware --own --stage hw1` (180 `A0` transfers) → arrived as
`0F05:F135` rev `01F1` after 5.8 s, WinUSB bound without a new binding (same VID/PID as Pakon7's identity) →
`probe --fx2-only`: `03 01 10` → `03 02 10 80`; `01 03 10 02 03` → `01 04 10 88 0F 03` (version word 0x030F);
`03 01 10` → `03 02 10 88`. STATUS bit 7 was set throughout: PA0 low, i.e. the PICs hold their interrupt line (nobody
services them without I2C in HW-1), as designed ("bit 7 follows PA0"); bit 3 after the local read, as designed. Still
listed as rev `01F1` afterwards. Recovery: power cycle (back to `F235`, then the app loads Pakon7). Not yet done: the
ASMedia-hub port (§18 q8). Next: HW-2.

**HW-2, 2026-12-09** [V hardware, same unit and root-hub port, CLI from a5c86f8 + `probe --diag/--watch`]:
power-cycled `F235` rev `AA07` → `load-firmware --own --stage hw2` (229 `A0` transfers) → `0F05:F135` rev `01F2`
after 6.3 s → `probe --fx2-only --diag --watch 600`: STATUS/version/STATUS as HW-1 (`03 02 10 80`, `01 04 10 88 0F 03`,
`03 02 10 88`); `0xC2` = `00 00 00 00 00 00 01` before and after: no I2C, GPIF, EP6 or EP1 events, **PA2's boot
level 1** (§18 q1); 601 STATUS polls over 600 s, all answered, status `0x88` throughout (bit 7: PA0 low, nobody
services the PICs without I2C, as designed). LEDs and front panel unchanged by eye (user). **HW-2 passed.**

**HW-3 passed, 2026-12-09** [V hardware, same set-up, CLI from 40051d7]: power-cycled `F235` rev `AA07` →
`load-firmware --own` (full image, 324 `A0` transfers) → `0F05:F135` rev `0101` after 6.3 s → `probe` (read-only;
the I2C relay's first use) answered every request, three runs over ~1 min plus one after the light board warmed.
Every reply equals Pakon7's (session.md §5) in shape and value: ping `07 02 44 00`, PicM status `03 02 44 00`, PicL
status `03 02 40 88`, PicM reg 2 `01 03 44 08 00`, PicL reg 2 `01 03 40 88 22`, setpoint `01 04 40 88 80 02`,
temperatures `01 06 40 88 82 02 ..` (light board 40.12 °C as with Pakon7). State, not firmware, explains the two
early differences: PicL status bit 3 was clear on the first read after power-up (set from the second on), and the
temperature-loop bit 1 (reg 2 `0x20` → `0x22`, `0x83` `0x10` → `0x12`) came on once the light board reached its
40 °C setpoint (38.2 °C at the first probe). `0xC2` afterwards: `00 00 00 00 00 00 01` (no I2C NAK, timeout or
checksum error). Next: HW-4.

**HW-4 passed, 2026-12-09** [V hardware, same load of the full image, no power cycle after HW-3]: `init`: every
write acked `07 02 addr 00`; DevInfo PicL fw 0x0A hw 0x05, PicM fw 0x06 hw 0x05; after the reg-6 acknowledge the PicL
released its line and FX2 STATUS bit 7 cleared (0x80 → 0x00): bit 7 follows the PICs' line, as designed. `lamp-off`:
acked, `0x83` = 0x10 (bit 4). `lamp-test --seconds 10`: 50 ticks over 10.3 s, lamp status 0x12, light board 40.12 °C,
no warning or fault, lamp-off confirmed (no light expected: zero currents, as with Pakon7, session.md §7.7). Lit-lamp
check (session.md §7.9): `lamp-check-on --current 2,2,1` → status 0x00, light seen in the gate (blue/green; the
2026-12-05 "dim red" under Pakon7 is no comparison: same currents and duties, but period 2455 then, 675 now);
`lamp-off` → `0x83` = 0x10 on the first read and the light went out (user). Per channel, current 2 in one colour at a
time (`--current 2,0,0` / `0,2,0` / `0,0,2`, 5 s each, then `lamp-off`): the user saw red, then green, then blue,
then dark, each as expected. Next: HW-5.

**HW-5 passed, 2026-12-09** [V hardware, same load; outputs in work/captures/hw5/]: the first image data through our
GPIF → EP6 path. `dark-read`: 409 600 bytes, 34 markers, every gap 6000 samples, no other value than Pakon7's run
(`dark1`: identical structure, only the start phase differs, first marker at sample 3521 vs 2475). `dark-cal`: 262
transfers, 0 short, 0 timeouts; offsets R/G/B 48/45/47 in 6 passes (Pakon7 runs on this unit: 47/44/46, 47/44/47,
48/45/47); dark tables mean 324/310/296. `led-cal` (empty gate): 723 transfers, 0 short, 0 timeouts; converged on
currents 3/12/7, open-gate duties 0.646/0.388/0.158 (Pakon7 Base 8 earlier: 3/12/8, 0.646/0.389/0.144); bright tables
mean gain 1.06/1.12/1.11; lamp off confirmed (`0x83` 0x10) and dark afterwards (user). The calibration values are
within the spread of earlier Pakon7 runs (no same-day Pakon7 run). Next: HW-6.

**HW-6 passed, 2026-12-09** [V hardware, same load; work/captures/hw6-b16, hw6-stop2]: `scan --res 16 --film neg
--dx-raw` of a short Fuji 200 strip: corrections offsets 47/44/47, currents 2/6/5, open-gate duties
0.665/0.395/0.151 (last night's Pakon7 scan: 47/44/47, 2/6/5, 0.669/0.395/0.151); 9043 transfers, 0 timeouts,
markers all ok; `FilmEnd` with the motor stopping as the trailing edge cleared the light path (user); 4 frames found;
DX 35-3 from the chip (6/6) and our decoder (5/5). Enter mid-film (second scan): `UserStop` at 15.9 s, motor and lamp
stopped (user), 2 frames written. Ctrl-C is not tested: by user decision a Ctrl-C'd CLI may leave the scanner in any
state (`lamp-off` / power cycle recover it). Not compared: the image against a Pakon7 scan of the same strip (no
same-strip Pakon7 scan); the raw DX capture's longest sample gap was 106 ms (45 ms last night), not yet looked at.
Bring-up HW-1..HW-6 complete on the root-hub port; the ASMedia-hub port (§18 q8) is still open.

---

## 17. Milestones

| # | Milestone | Who | Proof |
|---|---|---|---|
| F0 | This design reviewed; open points in §18 accepted as hardware items | main session | review notes |
| F1 | Toolchain in `D:\Tools\sdcc-4.5.0` (hash recorded); `firmware/` skeleton: start-up, descriptors, EP0 standard requests, renumeration, bcdDevice 0x01xx; `build.py` | worker | two builds byte-identical (whole-file compare); emulator enumerates `0F05:F135`; descriptor parse test |
| F2 | EP1 engine and FX2 node (§5.1-5.4, §5.8), op `0x02`/`0xC0` identity (I1) | worker | emulator replays the node-0x10 packets of captures run 2/4: replies equal (STATUS length excepted) |
| F3 | I2C master, relay types 1-4, the 0.5 ms query wait, bounded waits, §5.6 choke point, `A4`/`A9` read-only | **escalation** (safety-critical) | emulator with PIC models: full init + run-4 calibration command streams give the captured replies; I2C monitor: no forbidden frame; refusal vectors; EEPROM model: reads only, no data byte ever written |
| F4 | IFCLK/GPIF/EP6 (§6), pins (§7), start-up order (§8), suspend; GPIFDONE ISR in assembler | **escalation** | differential against Pakon7 in the emulator: register state, WAVEDATA (waveform 0), pin trajectories equal; ISR latency < 5 µs under load |
| F5 | Host: `firmware.rs` entry + embedded `OWN`, digest/range test, `load-firmware --own` (default unchanged), dry-run. **Done** (§13 as built), together with the HW-1/HW-2 stage builds and `--own --stage hw1\|hw2` (§16.1) | worker | `cargo test`, `cargo clippy --all-targets` clean; dry-run lists only `A0` records for our image [V: 324/180/229 transfers, all `A0`]; `firmware/test/test_stages.py` |
| F6 | **HW-1, HW-2** (images: §16.1) | main + user | §16 rows |
| F7 | **HW-3, HW-4** | main + user | §16 rows; logs in `work/captures/` |
| F8 | **HW-5** | main + user | §16 row |
| F9 | **HW-6**: baseline done | main + user | §16 row |
| F10 | Our firmware becomes the default; Pakon7 an optional fallback; docs (CLAUDE.md, README) updated | worker | tests; dry-run |
| I-a | I2 dead-man (firmware + host arm/keep-alive/disarm) | escalation | emulator: host stops talking → exactly the four stop packets, once; HW: kill the CLI during `lamp-test` → LEDs dark within T, `0x83` bit 4 |
| I-b | I4 overrun reporting | escalation | emulator: stalled host → bit 1 + counter; HW: deliberately slow reader in a dark read |
| I-c | I7 MS OS 2.0 | worker (descriptors) + main (Windows) | emulator: BOS and set parse with a reference parser; HW on Windows: WinUSB bound without Zadig, nusb opens it |
| I-d | I9 loader without stage-1 | worker | dry-run plan; HW load |
| I-e | I8, I10, I5, I6 as wanted | worker | per §11 |

---

## 18. Open questions (need a hardware observation)

1. **PA2's level at boot** (decides between the two Pakon7 behaviours for `0x8F`, §7): readable by our firmware in
   HW-2 (sample before driving, report through `0xC2`).
2. **What PE4, PE7, PA4-PA7 drive**, and whether the sub-microsecond low pulses at start-up matter (§7). Needs the
   board or a scope; until then the baseline reproduces them.
3. **What the CTL steps of the arm sequence do in the FPGA** (§6.3), and whether the 0.5 ms waits are needed. The
   baseline keeps them.
4. **The FIFO-flag term in waveform state S1** (§6.2): which EP6 flag the power-on selection gives and when it is
   false. Settled in the emulator against the TRM, and by HW-5 (data must flow exactly as with Pakon7).
5. **The FPGA's buffering**: how long the host may stall EP6 before data is lost (relevant to I4 and to the host's
   queue depth). Measurable in HW-5 with a deliberately slow reader, with I4's counter.
6. **I2C speed**: 100 kHz inferred from the boot config byte; a scope, or timing of a 30-byte read in HW-3, confirms it.
7. **Whether any host OS suspends the scanner during a session** (§8.2), and what the scanner does when IFCLK stops.
8. **The ASMedia-hub come-up failure** (fx2-firmware.md §9.4): does our firmware fail the same way there (HW-1), and
   does a shorter or longer disconnect (I8) change it?
9. **Whether the FX2 core keeps serving `A0` after renumeration** (FX2 TRM; affects only the rejected hot-reload idea
   and the choice of the MS vendor code).
10. ~~The write checksum convention~~ **Resolved statically** (§5.5): the address byte is included on both sides.
