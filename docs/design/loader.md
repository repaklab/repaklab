# Firmware loader design

How `repak-lab-cli load-firmware` brings a Pakon F-135 / F-135 Plus from its boot-ROM identity
(0F05:F235, bcdDevice 0xAA07) to the running scanner firmware (0F05:F135). Status: implemented
(`crates/repak-lab/src/loader.rs`, `stage1.rs`, CLI `load-firmware`), checked in tests and in the
8051 emulator, and in use on hardware since 2026-12-05 (§11).

Principle: send the same transfers as Kodak's loader `F235Ldr.sys`, in the same order and the same
sizes, because that sequence is the one known to bring the scanner up. Where we differ, the reason is
safety (no EEPROM access, no `PknInit.hex`), legality (our own stage-1) or a bounded wait instead of an
unbounded one. Each choice below cites its evidence; **[V]** verified (matched source, emulator or
hardware), **[I]** inferred, with a hardware check in §11.

Sources: the original's sequence `docs/re/drivers.md` §2.3 (byte-identical rebuild of `F235Ldr.sys`),
firmware selection §2.5, the stage-1 and Pakon7 behaviour `docs/re/fx2-firmware.md` §2, §4.2, §9,
hardware notes §9.3, and the emulator runs in `work/decomp/firmware/emu/chain_*.txt` (§10).

---

## 1. The sequence

`Reset(x)` = two vendor OUT `0xA0` transfers with one data byte `x`: wValue `0x7F92`, then `0xE600`.
All transfers are `bmRequestType 0x40` (vendor, OUT, device), wIndex 0.

| # | Phase | Transfers | Original (`F235Ldr.sys`, drivers.md §2.3) |
|---|---|---|---|
| 1 | HoldForStage1 | `Reset(1)` | same (StartDevice) |
| 2 | HoldForStage1 | `Reset(1)` | same (inside DownloadIntelHex, between its two passes; pass 1 is empty for a stage-1) |
| 3 | Stage1 | 10 `A0` records: `0000` (3 B: `LJMP 0080h`), `0080..0103` in 16-byte pieces | 360 `A0` records of the vendor stage-1 (4476 B at 0000..11EF) |
| 4 | StartStage1 | `Reset(0)` | same |
| - | | (nothing) | `A4` wValue 0x00A1, then `A9` IN 8 bytes (EEPROM header) |
| 5 | External | one `A3` per firmware record with address > 0x1B3F, file order, <= 16 B | same |
| 6 | HoldForFirmware | `Reset(1)` | same |
| 7 | Internal | one `A0` per firmware record with address <= 0x1B3F, file order, <= 16 B | same |
| 8 | Start | `Reset(1)`, `Reset(0)` | same |

For the F135Driver `Pakon7.hex` this is 750 transfers: 4 + 10 + 2 + 709 + 2 + 19 + 4. The complete list
is printed by `repak-lab-cli load-firmware --firmware Pakon7.hex --dry-run` and checked transfer by
transfer in the test `loader::tests::plan_for_pakon7` (skipped when `original/` is absent).

### 1.1 Why we keep the `0x7F92` writes [V for the original, I for the effect]
`0x7F92` is the CPUCS address of the older AN21xx chips; on an FX2 it means nothing to the 8051, and the
boot ROM's `0xA0` handler (in the USB core) decides what happens to it. Two readings:
* it is ignored (the usual assumption, and what our first, experimental loader relied on), or
* the core decodes only the low address bits, so the write lands in on-chip RAM. On a 16 KB part
  (`REVCTL` is written by Pakon7, so the chip is probably an FX2LP) that is **0x3F92**, which in Pakon7 is the
  first byte of `MOV AUTOPTRSETUP,#07h` right before the GPIF waveform copy (fx2-firmware.md §2,
  Pakon7 3F92). The original's last write there is the `00` of the final `Reset(0)`, so it would start
  Pakon7 with that byte turned into a `NOP`.

We cannot tell which from the documents, and the emulator cannot either (it shows come-up unaffected
in both cases; with an "APTREN gates the autopointer" model the waveform copy then writes nothing, §10).
Sending the two writes exactly as the original does makes the 8051's memory identical to the original's
whichever reading is true. Leaving them out is the one change that could alter the bytes the firmware
runs. Our experimental loader left them out (drivers.md §5); this design does not. A read-only check
is in §11.

### 1.2 Reset counts and the final pair [V]
Both double resets are kept: `Reset(1)` twice before the stage-1, and `Reset(1)` + `Reset(0)` at the
end although the 8051 is already held. They are redundant on paper, cost 4 transfers and make the trace
identical.

### 1.3 Pass split at 0x1B3F [V]
A record is "external" when its start address is above 0x1B3F (the original's `MAX_INTERNAL_ADDRESS`,
from the AN2131's RAM size), whatever the FX2 has. For Pakon7: 0x2000..0x478F by `A3`, vectors and
descriptors (0x0000..0x10BD) by `A0`. External records go first, while the stage-1 runs; then the 8051 is
held and the low records overwrite the stage-1's reset vector.

## 2. Transfer granularity: one transfer per hex record [V]
The original sends each hex line as one transfer, splitting longer lines into 16-byte pieces
(`ihex::MAX_RECORD`), in file order (Keil's order, not sorted: Pakon7's first `A3` goes to 0x4639).
We do the same (`ihex::parse_records`). Larger chunks would be faster (the boot ROM takes up to 4 KB per
`A0`), but 750 short control transfers take about a second, and identical
traffic removes a variable from the come-up problem (§11). The order also matters for one case: the
reset vector at 0x0000 is the last `A0` record of Pakon7, as in the original.

## 3. Our stage-1

### 3.1 Feature set: `A3` only [V]
What the load needs from the stage-1 is `A3` OUT (write XDATA). We add `A3` IN (read XDATA) because
`--verify` uses it; it has no side effects. Nothing else: no `A2`/`A9` (EEPROM read/write), no `A4`
(I2C address), no `A8` (renumerate), no I2C code at all, so the stage-1 cannot write the EEPROM or reach
the PICs even if a stray request arrived. The program (`stage1.rs`, 3 + 132 bytes) is the experimental
stub's logic, which wrote and read back all 10,128 external bytes of Pakon7 on the real scanner
(fx2-firmware.md §9.3), moved from 0x0000 to 0x0080. It polls `USBIRQ.SUDAV` with interrupts off,
serves `0x40/0xC0 A3` with `wLength` 0..64 (the plan sends <= 16), ignores everything else (no stall,
no answer), and never touches `USBCS`, so `RENUM` stays 0 and the USB core keeps handling `0xA0` and
standard requests.

### 3.2 Why we leave out `A4`/`A9` [V for the stage-1 behaviour, I for the equivalence]
What the vendor stage-1 does for them (rebuilt asm, `work/decomp/firmware/asm/stage1.asm`):
* Its vendor-request handler (0697) starts **every** vendor request by recomputing the EEPROM
  address variable (XDATA 0E0F) from `I2CS.ID1` (0x50, or 0x51 for a 16-bit-address EEPROM) and the
  "two address bytes" flag 0E11 from its bit 0. `A4` (073B) only stores wValueL into 0E0F, and the
  next request's own prologue overwrites it. **So `A4` has no effect on the `A9` that follows.**
  Emulator: `A4(0xA1)` sets 0E0F to A1, the next vendor request leaves it at 0x51
  (`chain_vendor_a4.txt`).
* `A9` (07BC) sets the two-byte flag and address bit 0, then runs the `A2` read path: an I2C write of
  the two address bytes (0000) to the boot EEPROM and an 8-byte I2C read, returned on EP0. It changes
  only the I2C controller's transient state and the stage-1's own variables.
* Pakon7's come-up does no I2C. It reads `I2CS` once, for the ID bits only (3D1A, set by the boot
  ROM), and starts its I2C driver afresh. The emulator shows Pakon7 reading no byte it did not load
  itself after either stage-1 (§3.3). So no state from `A4`/`A9` reaches Pakon7.
* What `A9` returns adds nothing the loader uses beyond what the boot ROM reports. The FX2 boot ROM
  enumerates with VID/PID/bcdDevice from the very same EEPROM header (`C0`, VID, PID, DID): a device
  that shows up as 0F05:F235 rev AA07 has header `C0 05 0F 35 F2 07 AA ..`. Byte 7 (FX2 config byte) is
  not used by the loader (drivers.md §2.5). The `C2` and blank cases are discussed in §5.

Reading the EEPROM is allowed by the safety rules (the original does it), but it would add I2C
traffic and 50+ lines of I2C code to our stage-1 for no information. Left out. The cost: we choose the
firmware from the USB descriptor instead of the EEPROM (§5).

### 3.3 Location and leftovers [V in the emulator]
| | Vendor stage-1 | Ours |
|---|---|---|
| Code | reset/interrupt vectors + 0x0080..0x11EF, variables at XDATA 0x0E00..0x0E2B | `LJMP 0080h` at 0x0000, code at 0x0080..0x0103, no variables |
| Overwritten by Pakon7's `A0` pass | vectors 0000/0033/0043/004B/0053, and 0x1000..0x10BD | 0x0000..0x0002 |
| Leftover bytes after the load | 0x0003..0x11EF minus Pakon7's ranges (code, descriptors, variables) | 0x0080..0x0103 |
| FX2 registers left set | `USBIE` = 0x3D, `INTSETUP` = 0x09 (Pakon7 ORs in the same bits itself) | none beyond power-on state |
| 8051 core | reset by `CPUCS` (SFRs, `EA` = 0); IDATA cleared by Pakon7's startup (3DCE) | same |

Emulator (`work/decomp/firmware/tools/run_chain.py`, §10): with either stage-1, Pakon7 reads **no** code,
XDATA or IDATA byte it did not supply itself during start-up, disconnect, reconnect and enumeration.
Our leftovers sit where the vendor's leftovers also are, below 0x1000 and away from Pakon7's descriptors.

## 4. Delays and timeouts
* **No delays** [V], as in the original (it imports no delay function). After `Reset(0)` the first `A3`
  may arrive before the stage-1 runs. That is safe: the USB core latches the SETUP into `SETUPDAT`, sets
  `SUDAV` and NAKs the data stage until the 8051 arms EP0. Our stage-1 does not clear `SUDAV` before it
  starts polling, so it serves that request (in the emulator the first `A3` is served whatever its timing).
* **Per-transfer timeout 1 s** (the original waits forever). Every transfer is answered by the USB core
  or by the stage-1 within milliseconds.
* **Arrival timeout 15 s** after the start. Pakon7 sets `DISCON|RENUM` about 4 ms after the release and
  clears `DISCON` after 3.05 s (emulator, unscaled run, §10); enumeration by the host follows.

## 5. Firmware selection
The original reads the 8-byte EEPROM header with `A9` and decides (drivers.md §2.5). We decide from the
device descriptor the boot ROM reports, which comes from the same header (§3.2), and from the pinned
image digests (`firmware.rs`):

| Device | Original | Ours |
|---|---|---|
| 0F05:F235, bcdDevice in {AA05, AA07, AA08} (header `C0`, VID 0F05) | registry `F235_<DID>` -> `Pakon5/7/8.hex` | the image must be the known digest for that bcdDevice; anything else is refused (`WrongBoard`, `Unknown`) |
| 0F05:F235, other bcdDevice | registry value missing -> start fails | refused (`UnknownBoard`) |
| header `C0` with another VID | `STATUS_UNKNOWN_REVISION` | never matched (we only look at 0F05:F235) |
| header `C2` | no download, only the reset toggles | [I] cannot be seen without `A9`: with `C2` the boot ROM loads firmware from the EEPROM and the 8051's firmware enumerates, not the boot ROM. If such firmware ever showed up as 0F05:F235 we would load into RAM over it; no EEPROM is touched either way. No `C2` board is known |
| blank EEPROM: 04B4:8613 or 0547:1002 | loads `PknInit.hex` | **refused** (`BlankEeprom`); `PknInit.hex` is refused by digest anywhere |

Tested in `loader::tests::firmware_selection`.

## 6. Verification: off by default, `--verify` to enable
The original never reads back. By default our plan has no reads, so the bus traffic is the original's
minus `A4`/`A9`. `--verify` adds reads after each write pass, before the 8051 is released: `A0` IN of
the stage-1 and the low records (read from the even address below, because the boot ROM's `A0` IN ignores
address bit 0, fx2-firmware.md §9.3) and `A3` IN of the external records. These are read-only: `A0` IN is
served by the USB core, `A3` IN by our stage-1 (the vendor stage-1 implements it too). A mismatch aborts
with the 8051 held (§7). Use it to diagnose a failing load, not routinely: the experimental loader read
everything back and still failed, so reads are not known to be harmless to the come-up either.

## 7. Errors and abort
* Any failure before the last transfer (a transfer error or a read-back mismatch) stops the plan and
  sends `Reset(1)`: the 8051 stays held, the firmware is never started, and the board stays at its
  boot-ROM identity (power-cycle or re-run to retry). The error reports whether the hold was acknowledged.
  Tested in `loader::tests::abort_holds_8051_in_reset`.
* The original instead ignores a failure in the `A3` pass (its status is overwritten by the next pass)
  and starts whatever it loaded. We do not start a partial image.
* The last transfer (`E600 <- 00`) may fail because the firmware starts and drops off the bus during the
  status stage; that is reported and the tool waits for the arrival anyway.

## 8. After re-enumeration
The tool only detects the arrival of 0F05:F135 (polls the device list every 250 ms for 15 s) and prints
its revision and driver. What the original's scanner driver then does once (drivers.md §4.3): device
and configuration descriptors, `SELECT_CONFIGURATION` with configuration 1, interface 0 alternate 0,
endpoint check by `bNumEndpoints` (3 at high speed: EP1 OUT/IN 512, EP6 IN 512). No vendor request.
On Windows the F135 identity is a new device and needs its own WinUSB binding (as F235 does for the
loader); on Linux/macOS nusb can open it directly. That step belongs to the scanner session code, not
the loader.

## 9. Differences from the original

| Aspect | Original `F235Ldr.sys` | Ours | Reason |
|---|---|---|---|
| Stage-1 image | vendor Cypress Vend_Ax build, 4476 B at 0x0000..0x11EF | own 135 B: vector + 0x0080..0x0103, `A3` only | legal (no vendor code) and safety (no EEPROM/I2C code); leftovers not read by Pakon7 (§3.3) |
| `A4` + `A9` after the stage-1 starts | sent | not sent | `A4` is a no-op in the vendor stage-1; `A9` duplicates the descriptor's VID/PID/DID (§3.2); avoids EEPROM traffic |
| Firmware choice | EEPROM header + registry | descriptor + pinned digests | §5; refuses `PknInit.hex` and blank boards |
| Hex parsing | checksums not checked, spaced variant accepted, up to 0x1000 records | checksums checked, overlaps refused, standard format only | stricter; the known images parse identically |
| Error in the `A3` pass | masked, firmware started anyway | abort with the 8051 held | never start a partial image |
| Waits | unbounded per transfer | 1 s per transfer, 15 s for the arrival | an unattended tool must not hang |
| Read-back | none | none by default; `--verify` adds read-only reads | diagnosis only (§6) |
| Re-enumeration | PnP builds the new devnode, `F135usb2.sys` configures it | detect the arrival only | the scanner session does the configuration (§8) |

Everything else (both `0x7F92` writes, reset counts, pass order and split, per-record transfers in
file order, no delays) is identical by design.

## 10. Emulator check
`work/decomp/firmware/tools/run_chain.py <stage1.hex> <firmware.hex>` runs the whole load: the stage-1
code itself services every `A3` SETUP and OUT data stage, then the CPU is reset (core only; FX2 registers
and RAM keep their values [I], TRM behaviour of `CPUCS.8051RES`), the low records are written, and
`run_boot.simulate()` runs Pakon7's come-up against a host model (bus reset, descriptors, strings,
`SET_CONFIGURATION`). Results (`work/decomp/firmware/emu/`):

| Run | `A3` records | Disconnect / reconnect | Enumeration | Non-image reads |
|---|---|---|---|---|
| ours, unscaled (`chain_ours_unscaled.txt`) | 709 / 709 landed | DISCON at 3.9 ms, reconnect at 3.054 s | all 10 requests answered | none |
| ours, `0x7F92` modelled as a write to 0x3F92 (`chain_ours_unscaled_7f92alias.txt`) | 709 / 709 | same | same | none |
| vendor stage-1 + `A4` (`chain_vendor_a4.txt`, delay helper shortened 100x) | 709 / 709 | reached | same | none |

The emulator does not model GPIF timing, the hub, or Windows; it shows that our load produces a come-up
identical to the vendor stage-1's, not why the experimental load failed on hardware (fx2-firmware.md §9.3).

## 11. Hardware checks (main session, with the user)
In order; each only uses requests from the plan or read-only ones.
1. `--dry-run` reviewed against drivers.md §2.3.
2. Plain load (no `--verify`). Expect 0F05:F135 about 3 s after the start. If it does not come up like
   the experimental loader's (two minutes, descriptor failure), the remaining differences from the
   original are only the stage-1 contents and `A4`/`A9`.
3. Only if 2 fails: `--verify` to rule out a bad write.
4. To settle §1.1 (optional, read-only): with the 8051 held after a load's `Reset(1)` pair, an `A0` IN of 2
   bytes at 0x3F92 returns `01 AF` if the alias exists (Pakon7 has `75 AF` there), `75 AF` if not. Needs a
   one-off debug command; not part of the tool.

**Result (2026-12-05):** checks 1 and 2 done. Directly on the Intel xHCI root hub the plain load brings the scanner up
as 0F05:F135 "F135-USB Film Scanner"; behind the motherboard's ASMedia 174C:2074 hub Pakon7 failed with a descriptor
error (fx2-firmware.md §9.4; settled 2026-12-24 with our own firmware). Check 3 was not needed; check 4 is still open. Known gap: on Windows the tool cannot see
the arrived F135 until it has a WinUSB binding (nusb lists only devices with a driver), so it reports "did not appear"
although the load worked; the arrival check needs a Windows device-list query.

## 12. Implementation map
* `ihex::parse_records`: file-order records split to 16 bytes.
* `stage1`: hand-assembled bytes with listing; `stage1::to_hex()` (hidden CLI `stage1-hex`) feeds the
  emulator. Cross-checked against ASEM-51 V1.3 assembling the same listing (identical hex).
* `loader::plan` (pure), `loader::execute` (any `Control`), `loader::select`.
* CLI: `repak-lab-cli load-firmware --firmware <hex> [--dry-run] [--verify]`; the nusb `Control` lives in the
  CLI (control transfers through claimed interface 0, which WinUSB requires).
