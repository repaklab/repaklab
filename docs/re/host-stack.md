# Pakon F-135 / F-135 Plus: Windows host stack

Scope: the Windows XP host software from the F-X35 install CD (`original/iso/fx35install`).
This covers the kernel driver, the user-space COM server and its protocol, the scan data
path, calibration, and the firmware-flash paths that a replacement driver must never
touch. The FX2 8051 firmware is covered elsewhere.

Each claim is tagged **[C]** (confirmed: read directly from code or data) or **[I]**
(inferred: consistent with the code but not proven). Citations use `module @ address`.
Addresses are virtual addresses at the image's preferred base (`F135usb2.sys` 0x10000, DLLs
0x10000000). Function names in quotes are the vendor's own names. The modules embed
`FN_*` name tables for their error reporter `FUN_1001acd0(ctx, obj, FN_id, EC, ...)`, and
the FN id in each function's error calls maps back to its name. That is how the TLB function
names below were recovered.

Scratch material (Ghidra projects, decompiled C, ILSpy output, string dumps) is in
`work/host/`. It is not committed.

---

## 1. Module map

| Module | Role |
|---|---|
| `F135usb2.sys` (F-135), `FX35usb2.sys` (F-235/335, `\DosDevices\PAKONX35`), `F235usb2.sys` (`\DosDevices\LOOPBACK`) | One binary built three times. Only the device name differs (3 bytes) **[C]**. A pass-through derived from the Cypress EZ-USB "GPD" (`ezusb.sys`) sample, using Oney's GENERIC library (`F235Lib.sys`). PDB path `D:\kirk\src\pakon\driver\sys\...\F235usb2.pdb`. |
| `F235Ldr.sys` | FX2 RAM loader. Binds the unprogrammed or "personality" IDs and loads `Pakon7.hex` for `0F05:F235 rev AA07` (F-135), per `F235usb2.inf` **[C]**. |
| `tlx.dll` | COM façade (`TLXLib`, `ITLXMain`, `IScanPictures`, ...). It probes `\\.\Pakon135`, then `\\.\PakonX35`, with `CreateFileW` and closes the handle at once. Then it `CoCreateInstance`s the model-specific server (`tlx.dll @ 10005bcc`, `@ ~10006f00`) **[C]**. It sends no IOCTLs itself. |
| **`TLB.dll`** | The model-specific server for F-135 and F-135 Plus. It is the only scan-path module that talks to `\\.\Pakon135` (`TLB @ 10008460`) **[C]**. Registry root `HKLM\SOFTWARE\Pakon\TLB`. |
| `TLA.dll`, `TLC.dll` | The same code base for F-235 (TLA) and F-335 (TLC, `\\.\Pakonx35`) **[C]**. |
| `FirmwareLoaderCom.dll` (`LLCLib`, `IFWLoaderMain`) | Service tool for PIC flashing and USB-EEPROM "personality" writes. Opens `\\.\Pakon135` / `\\.\Pakonx35` and uses the same two IOCTLs as TLB **[C]**. **Forbidden** (section 7). |
| `Config\Firmware\FirmwareLoader.exe` | GUI front end for the above. |
| `PakonIMAu.dll` | Kodak "IMA" image-processing library: resampling, red-eye, gain/offset ops, JPEG/ICC. Host-side image processing only. |
| `DMLDICELib.dll` | Digital ICE (dust and scratch removal from the IR channel). Interface and algorithm: `ice.md`. |
| `AIDToolkit.dll` | APS/IX magnetic and optical data ("MOF"/AID). Not relevant to the F-135. |
| `anselinstalldir\` (37 MB) | Kodak "Ansel" image-science data (ICC, LUTs, minilab settings) for the premium colour path. Not needed for scanning. |
| `PTS\*.exe/dll` (.NET) | Pakon Trouble Shooter. Drives `TLXLib` (ICalibrationWizard) and `LLCLib` (firmware/personality). |

Call chain for a scan: client → `tlx.dll` → `TLB.dll` → `DeviceIoControl` / `ReadFile` on
`\\.\Pakon135` → `F135usb2.sys` → USB.

---

## 2. Kernel driver `F135usb2.sys`

### 2.1 Device object and dispatch
- `AddDevice @ 103aa`: `IoCreateDevice(name = "\DosDevices\PAKON135", FILE_DEVICE_UNKNOWN, FILE_DEVICE_SECURE_OPEN)`. The device object is named directly in the DosDevices namespace, so there is no symbolic link and only one scanner instance is possible. Sets `DO_DIRECT_IO` **[C]**.
- `DriverEntry @ 12600`: CREATE `1055e` and CLOSE `1057e` only count opens. READ and WRITE (`10ee0`) queue to StartIo `11634` through `_StartPacket`. DEVICE_CONTROL goes to `10fee`. INTERNAL_DEVICE_CONTROL goes to `10fa2`. POWER and PnP go to the GENERIC library **[C]**.
- An IOCTL that the switch does not handle returns `STATUS_INVALID_PARAMETER`, and the IRP is then passed down to the USB stack (`10fee`) **[C]**.

### 2.2 Pipe assignment (StartDevice, around `10e3f`)
Configuration 1, interface 0. Before select-config it sets `MaximumTransferSize = 0x1000` on pipes 0 and 1. It then reads `bNumEndpoints` **[C]**:

| Pipes (interface order) | Extension slot | Use |
|---|---|---|
| pipe[0] | `+0x8C` | Command **OUT** (bulk) |
| pipe[1] | `+0x88` | Command **IN** (bulk) |
| pipe[2] if 3 EPs, pipe[3] if 4 EPs | `+0x90` | Scan data **IN** (ReadFile) |
| pipe[2] if 4 EPs | `+0x9C` | Stored but never used |
| none | `+0x94` | "Write data" pipe, never assigned |

The endpoint numbers come from the FX2 firmware descriptors (see the firmware analysis).

### 2.3 IOCTL table
`CTL_CODE(FILE_DEVICE_UNKNOWN=0x22, 0x800+n, method, FILE_ANY_ACCESS)`, dispatched in
`FUN_000123b2`. The names follow the Cypress `ezusbsys.h` convention. The last three IOCTLs
are Pakon additions. "In" and "Out" lengths are the DeviceIoControl input and output buffer
lengths.

| IOCTL | n | Method | Name (inferred) | Behaviour **[C]** | Used by TLB/LLC |
|---|---|---|---|---|---|
| `0x222014` | 5 | BUFFERED | VENDOR_REQUEST | Input: `{u8 bRequest; u16 wValue; u16 wIndex; u16 wLength; u8 dirIn; u8 bData}`. URB `VENDOR_DEVICE`. IN: data lands in SystemBuffer, Information = bytes. OUT: sends `bData` if wLength==1, otherwise a 0,1,2,... test pattern (`12044`). | no |
| `0x222018` | 6 | BUFFERED | GET_CURRENT_CONFIG | Stub, returns success with 0 bytes. | no |
| `0x22201C` | 7 | BUFFERED | ANCHOR_DOWNLOAD (512 B) | In==2 (start address), maps `Irp->MdlAddress`, vendor req **0xA0** in 0x200 chunks (`121d2`). Buffered I/O has no MDL, so this path looks broken. Do not use. | no |
| `0x222031` | 12 | IN_DIRECT | RESET | `IOCTL_INTERNAL_USB_RESET_PORT` (`1216a`). | no |
| `0x222054` | 21 | BUFFERED | GET_CURRENT_FRAME_NUMBER | URB func 7, 4-byte output. | no |
| `0x222059` | 22 | IN_DIRECT | VENDOR_OR_CLASS_REQUEST | Input (In==10): `{u8 dirIn; u8 type(1=class,2=vendor); u8 recipient(0..3); u8 rsvd; u8 bRequest; u8 pad; u16 wValue; u16 wIndex}`. Data buffer = output MDL, length = Out (`11f34`). | **yes** (I2C EEPROM, §6) |
| `0x22205C` | 23 | BUFFERED | GET_LAST_ERROR | Returns the last failing USBD status (ext `+0xAC`). | no |
| `0x22206D` | 27 | IN_DIRECT | ANCHOR_DOWNLOAD (64 B) | Like 0x22201C, with 0x40-byte chunks and the MDL from the output buffer. FX2 RAM download through 0xA0. | no |
| `0x222074` | 29 | BUFFERED | GET_DRIVER_VERSION | Writes 6 zero bytes. | no |
| `0x222084` | 33 | BUFFERED | SET_FEATURE | In==4 `{u16 selector; u16 index}`, URB `SET_FEATURE_TO_DEVICE`. The IOCTL always returns `STATUS_UNSUCCESSFUL`. | no |
| `0x222088` | 34 | BUFFERED | PPB_READ | Bulk IN on the command-IN pipe, length = Out ≤ 0x200. Writes straight into `Irp->UserBuffer` (`122f2`, flag 3 = IN + SHORT_OK). | no |
| `0x22208C` | 35 | BUFFERED | PPB_WRITE | Bulk OUT on the command-OUT pipe, SystemBuffer, length = In ≤ 0x200. | no |
| **`0x222090`** | 36 | BUFFERED | **PPB_TRANSACT** | PPB_WRITE (In bytes) followed by PPB_READ (Out bytes). Information = bytes read. | **yes** (all scanner commands) |

There are no pipe-reset or abort IOCTLs. The driver handles stalls internally. When a data
URB fails with `0xC0000004`/`...11`/`...12`, it sends `SYNC_RESET_PIPE_AND_CLEAR_STALL` (URB
0x1E, `10816`). If that fails it resets the port (`1059e`), and if that fails too it aborts
the pipe (URB 2, `106da`) (`11290`) **[C]**. The data pipe is also reset before every new
ReadFile (`11634`) **[C]**.

Every completion waits with a 50 s timeout (`11e70`). On timeout the pipe is aborted.

### 2.4 ReadFile: the streaming ring ("Kirk's ringtail")
- **WriteFile is unsupported.** Its pipe slot `+0x94` is never set, so it fails with `STATUS_NO_SUCH_DEVICE` (`11634`) **[C]**.
- **ReadFile** (direct I/O) passes a single locked user buffer that starts with a 0x38-byte header. The driver maps the header, references the event handle stored in it, and keeps **N bulk-IN URBs** in flight on the data pipe, one ring slot per URB (≤ 0x5000 bytes). It resubmits each URB to the next free slot when it completes and signals the event. The IRP stays pending until the stop flag is set, an error occurs, or the IRP is cancelled (`11634`, `11290`, `11c2a`, `11bc0`, `11de0`, `11e2c`) **[C]**.

Header layout (filled by `TLB @ 10028af0`; read by the driver):

| Off | Field | Set by |
|---|---|---|
| 0x00 | `cbHeader = 0x38` (checked) | host |
| 0x04 | total buffer bytes (header page + ring, page-rounded). Passed as the ReadFile length | host |
| 0x0C | slot count N (ring modulus) | host |
| 0x10 | URBs (IRPs) kept in flight | host |
| 0x14 | index: slots released by the consumer | host |
| 0x18 | index: slots consumed by the host parser | host |
| 0x1C | index: slots completed by the driver | driver |
| 0x20 | index: slots submitted by the driver | driver |
| 0x24 | slot size in bytes | host |
| 0x28 | event trigger. The driver calls `KeSetEvent` when `(idx1C − idx18) mod N ≥ [0x28]` | host |
| 0x2C | event HANDLE ("EventScanPacketReady") | host |
| 0x30 | u8 stop request | host |
| 0x31 | u8 "active/finished" flag | driver |
| 0x32 | u8 overflow: no free slot, the IRP ends with `0xC0000231` | driver |
| 0x34 | user VA of slot 0 (= header + 0x1000) | host |

Ring sizes come from the registry (`RingTailDriverBytes`, `DriverTriggerBytes`). The COM API
exposes them through `GetScannerInfo001` **[C]** (`TLB @ 2084x`, `ITLXMain`).

---

## 3. User-space command protocol ("PPB")

All control traffic is one IOCTL, **`0x222090` (PPB_TRANSACT)**. The host writes a short
packet to the command-OUT pipe and reads up to **0x40** bytes back from the command-IN pipe.
The FX2 acts as a bus master and routes each packet to a node address on an internal bus to
the PICs. The FX2 reports NoAck, timeout and checksum errors, so the bus is probably I2C
**[I]**. The vendor calls this "PPB" (`FN_uiDriverPollPPB`, `PakonPpbDebugDx`). TLB opens the
device with `GENERIC_READ|WRITE`, share R/W and `FILE_FLAG_OVERLAPPED`. Each transaction
waits up to 2000 ms, and a timeout closes the handle (`TLB @ 10008530`, "bDrvPacketExecuteNL")
**[C]**. All transactions are serialised by one critical section.

### 3.1 Packet format
Request (bytes on the wire = `pkt[1] + 2`) **[C]**:

| Type `pkt[0]` | Layout | Meaning |
|---|---|---|
| `1` READ | `01 03 addr count cmd` | Ask node `addr` for `count` bytes of register/command `cmd` |
| `2` WRITE | `02 (n+3) addr n cmd d0..d(n-1)` | Write `n` data bytes to `cmd` |
| `3` STATUS | `03 01 addr` | Poll node status |
| `4` COMMAND | `04 03 addr 00 cmd` | Command with no data |

Response (up to 64 bytes): `[0]=type`, `[2]=addr`, `[3]=status/code`, `[4..]=data` **[C]**
(`10008530`, `100087a0`, `10009410`). Byte `[1]` is probably a length **[I]**.
- Type `1` or `3`: must echo the request type. `resp[3]` holds node status bits. Bit0 = busy (retry). Bit2 = command error (0x3F2; ignored for addr 0x10). Bit4 = comm error (retry, then 0x3F1). Bit5 = command error (0x3F2). The STATUS poll masks `0x36` as error bits.
- Type `7`: an FX2 "host" ack or nak. `resp[3]` codes: 0 and 8 = OK. 1 = NoAck (node absent). 2 = format. 3 = checksum (retry). 4 = endpoint format. 5 = endpoint length. 6 = endpoint timeout (retry). 7 = algorithm. 9 = bus (retry). Anything else = undefined. These map to `EC_DRV_PacketHostError*` 1011–1019 **[C]** (`100087a0`).

Transaction patterns:
- **Write** ("bDrvWritePacketNL" `100095a0`): send. On a busy/retry status, resend up to 3 times. Then poll STATUS until not busy (≤ 44 polls, `100092f0`). The post-write poll is skipped for cmds `0x01`, `0x0D`, `0x25` (bootloader entry).
- **Read** ("bDrvGetByteArrayNL" `10009410`): send `01 03 addr count cmd`. If the node answers busy, poll STATUS, then send `01 03 addr count 07` (cmd 7 = "fetch result"). Data starts at `resp+4`.
- **Discovery** ("bDrvFindPicController" `10008ba0`): send `04 03 addr 00 00` up to twice. A type-7 reply with code 0 means the node is present.

Multi-byte values in WRITE payloads are copied from x86 memory, so they are little-endian
**[C]**. Word reads are returned little-endian, except the DX event buffer, which is
big-endian **[C]** (`10009790`).

### 3.2 Node addresses **[C]** (`TLB @ 1000ae30`, `1000afd0`, `1001c3e0`; `ReadmeF135.txt`)

| Addr | Node | Notes |
|---|---|---|
| `0x10` | FX2 itself ("USB") | Firmware version through reg-word 3 |
| `0x40` | **PicL** (light/LED, DX, temperatures), F-135 **Plus** | Firmware files `NLxxyy.HEX` |
| `0x44` | **PicM** (film motor, CCD FPGA and AFE), F-135 **Plus** | `NMxxyy.HEX` |
| `0x20` / `0x24` | PicL / PicM on the original F-135 | `PL`/`PM` files |
| `0x42`/`0x46`/`0x22`/`0x26` | The same PICs in **bootloader** state (addr+2) | Probed at init. **Forbidden** to write |
| `0x28` | "PicF", the focus board (calibration fixture). Probed only with `INITIALIZE_FocusBoardConnected` | Focus and CCD steppers |

Model detection: probe `0x44`, then `0x46`. If either answers, the scanner is a Plus
(PicM=0x44, PicL=0x40). Otherwise probe `0x24`/`0x26` (PicM=0x24, PicL=0x20).
**[Corrected]** An answer at `0x46` or `0x26` means the motor PIC is sitting in its
bootloader, for example after an interrupted flash. The probe itself is COMMAND `0x00`, the
same packet that "bPicToBootLoaderState" sends to a bootloader address as its last step. The
stock software therefore sends one packet to a bootloader address whenever the motor PIC
fails to answer at its normal address. Our driver must not copy this: probe only `0x44` and
`0x24`, and report "PIC missing or in bootloader" if neither answers. The EEPROM
scanner type is `1350` = F-135, `1351` = F-135 Plus **[C]** (`TLB @ 1000afd0`, `10027d..`).

### 3.3 Command and register table
"W" = WRITE, "R" = READ, "C" = COMMAND. The node column uses the Plus addresses. Names are
the vendor's FN names.

**Generic (all PICs)** **[C]**
| Cmd | Kind | Meaning |
|---|---|---|
| 0x00 | C | No-op / ping (discovery) |
| 0x02 | R 1 | Interrupt/status byte (`bDrvGetPpbInterruptStatus` `1000bdd0`) |
| 0x03 | W 1 (=1) then R 12 via cmd 7 | Device info. `[1]` = firmware version, `[2]` = hardware version (`bDrvGetDevInfo` `1000a370`) |
| 0x06 | W 2 `{0, mask}` | Acknowledge/clear interrupt bits **[I]** |
| 0x07 | R n | Fetch the pending result |
| 0x0A, 0x25, 0x01, 0x0D | W/C | **Bootloader entry. Forbidden** (§7) |

**FX2 node 0x10** **[C]**
| Cmd | Kind | Meaning |
|---|---|---|
| STATUS `03 01 10` | | Host status byte. Bit7 = a PIC interrupt is pending, bit1 = FIFO overflow (`10008d70`, `1000bdd0`) |
| 0x03 | R word | FX2 firmware version (hi, lo) |
| 0x84 | W 1 (=2) | Reset data FIFOs ("bDrvResetFifos" `1000a730`). **[Corrected]** In the FX2 firmware this is the "(re)arm image capture" opcode: abort GPIF, reset all FIFOs, restart the endless GPIF→EP6 read (fx2-firmware.md §6). TLB always sends the value 2; the firmware ignores it |
| 0x85 | C | **[Corrected]** Clears the FX2 STATUS byte (firmware: STATUS = 0). It is not a reset. Sent first in `bInit2`, and by "bDrvGetRegisterWord" when reading FX2 reg 3 returns status bit5 |
| 0x8F | W 1 (0/1) | **[Corrected]** Drives FX2 port pin PA2 (`PA2 = value != 0`). TLB sets it to 1 only while it probes or uses the focus board (PicF, 0x28), and back to 0 otherwise and on shutdown. What PA2 is wired to is still **[I]** |

TLB, TLA and TLC use no other FX2 local opcodes. 0x8C–0x8E and 0x90 never appear with node
0x10 in any of the three DLLs **[C]** (see `scanner-control.md` §3).

**PicM (0x44): film drive, CCD timing FPGA and analogue front end** **[C]**
| Cmd | Kind | Meaning |
|---|---|---|
| 0xA5 | W word | Film motor speed. Clamped to 1000..32766 (Plus) or 400..9500 (F-135) (`bDriveMotorAdvanceFilm` `1000b6d0`) |
| 0xA0 / 0xA1 | C | Run the motor forward / reverse. **0xA1 is a reverse run, not a stop** (NM0506: both set the direction flag and start the step timer; TLB picks 0xA1 for a negative speed, i.e. eject). An external reference (pakon-reference, CC BY 4.0) names 0xA1 "StopFilmDrive"; that is wrong and would keep the film moving, backwards |
| 0xA2 | C | Stop the motor (`1000a440`; NM0506 0x15D4 clears the run flag and disables the step-timer interrupt). This is the only stop: PicM 0x82 reg 0 is the FPGA control word (bit 0 = acquire), not a motor speed, and TLB never touches it to stop the motor **[C, V run 5]**. (The same external reference reports, from another project, that only rewriting reg 0 stopped the motor; unexplained, not seen on our unit) |
| 0x82 | W 3 `{reg, u16}` | Write a CCD-FPGA register. Optional read-back through 0x83 (`bDrvPutRegisterCcd` `1000a5d0`) |
| 0x84 | W 3 `{reg, u16}` | Write an AFE register. Read-back through 0x85 |
| 0xEF | R 1 | **[Corrected]** Motor state. Bit0 = film drive running. The `bInit3` motor self-test checks that it is 0 at rest, 1 about 200 ms after 0xA0, and that 0xA2 stops it |

FPGA registers (cmd 0x82) **[C]** (`10029770`, `1002c340`):
| Reg | Meaning |
|---|---|
| 0 | Control bits (mask 0x3FF). bit0 = **acquire** (scan on), bit1 = half-resolution/binned readout (max 1060 px instead of 2120), 0x20/0x40 = set once at first configuration, 0x100 = **IR mode** |
| 4 | First CCD pixel (offset, ≥ 6, or ≥ 3 when binned) |
| 5 | Last pixel (offset + height, ≤ 2120 / 1060) |
| 6 | Integration time (≤ 0xFFD) |
| 0xB | Cleared to 0 at first configuration |
| 1, 2, 3 | **[Added]** Written 0 by "bDrvInitCcd"; meaning unknown |
| 9 | **[Added]** Front-panel LEDs: status LED and film LED bit fields, shadowed by the host (initial 0x0010). See `scanner-control.md` §6 |
| 0xA | **[Added]** Written 0x400 by "bDrvInitCcd"; meaning unknown |

AFE registers (cmd 0x84). The layout matches an **AD9826**-class 16-bit, 3-channel CCD AFE
**[I]**. Reg 2/3/4 = R/G/B PGA gain (6-bit, 0..63). Reg 5/6/7 = R/G/B offset
(sign-magnitude, 9-bit: bit8 = negative, ±255) **[C]** (`100298b0`, `100299c0`).

**PicL (0x40): LEDs, temperatures, DX reader** **[C]**
| Cmd | Kind | Meaning |
|---|---|---|
| 0x80 | W 1 | LED enable. bit0 = visible RGB, bit1 = IR. 0 = lamp off (`bDrvLampOn` `1002c5f0`, `bDrvLampOff` `1000c4d0`) |
| 0x81 | W 5 | LED drive currents, byte order `{B, IR, R, 0, G}` **[C]** (**[Corrected]**: the order was marked [I]). Values are clamped by the host: Plus R≤4, G≤20, B≤20, IR=0 without IR, or 8/24/24/8 with IR; F-135 6/8/8/0 or 8/8/8/8 |
| 0x82 | W 12 | **[Corrected]** Six little-endian u16: `{B, IR, R, 0, G, period}`. `period = trunc(integration × 0.6)`; each colour's on-time = `min(trunc(period × duty), period − 2)` **[C]** (`1002c5f0`) |
| 0x83 | R 1 | Lamp status. Bit0 → HARDWARE_CB 0x4000 (only when PicL firmware > 3), bit5 → 0x40, bit6 → 0x80; bits 1 and 3 are temperature-loop state used internally (`1000b890`) |
| 0x84 | R word | Temperature setpoint in 1/16 °C **[C]** |
| 0x87 | W word | **[Corrected]** Written 0 at the start of "bDrvInitCcd" (`1002d5c0`). This is a PicL command, not PicM. Meaning unknown |
| 0x88 | R 4 | Temperatures, two LE u16 in 1/16 °C: `[0..1]` light board, `[2..3]` mainboard |
| 0x89 | W 1 | Four-line mode flag (set with the FPGA window; `height % 4 == 0` is required when it is 1). "bDrvInitCcd" writes 0 |
| 0x8A | C | **[Corrected]** Re-applies the stored pot/timing values and the light-board control word (pic-firmware.md §3.2, NL050A). It is not a FIFO or DX-buffer reset and is not sent per line; TLB sends it as the second half of `bDrvResetFifos` (after FX2 0x84) |
| 0x8B/0x8C/0x8D/0x8F | W 4 | Temperature-control thresholds ("bDrvInitLampTemperatures" `1002d190`): 0x8F = light-board warning `{s16 −low, u16 high}`, 0x8C = light-board fault (same form), 0x8B = mainboard warning `{u16 low, u16 high}`, 0x8D = mainboard fault |
| 0x8E | W word | **[Corrected: missing before]** Light-board working setpoint (`LampTempWorking`, 1/16 °C), sent only when `UseTemperatureSetpoints` ≠ 0 |
| 0xD0 / 0xD1 | W 1 | TEC/temperature-control mode ("Direct TEC control" in the firmware readme) **[I]** |
| 0x90 | R 30 | DX/perforation event buffer: `[0..1]` timestamp, `[2]` count, then 5-byte events (`bDrvGetHardwareStatusDx` `10009790`) |
| 0x91 | W 3 | DX start `{u16 timing, u8 mode}` (`bDrvDxStart` `1000a7b0`) |
| 0x92 | C | TLB calls it "DX stop" (`10009da0`), but in the PicL firmware it is a DX calibration step that **writes PicL data EEPROM** when the pot readings changed (pic-firmware.md §3.2; forbidden, §7 F9) |
| 0x93 / 0x94 / 0x96 | R4 / W8 / W4 | DX hardware get / put / change pots (sensor calibration) |
| 0x97 | W 1 | Written after a firmware update (=1) and in AdjustDxPots (=0xFF) **[I]** |

**PicF (0x28, focus fixture)**: 0xEA status, 0x87/0x8A stop or home, 0x88 lens steps
(word), 0x8B CCD steps (word) (`bDrvMoveFocusSteppers` `1002d850`) **[C]**.

### 3.4 Status and interrupts
A poll thread ("uiDriverPollPPB" `1002eb70`) reads the FX2 host status byte. When bit7 is
set, `bDrvGetPpbInterruptStatus` reads reg 2 from PicL, PicM and PicF in turn, clears the
bits through reg 6, and pulls DX events (cmd 0x90) and lamp status (0x83/0x84/0x88)
(`1000bdd0`) **[C]**. The resulting flags drive the `HARDWARE_CB_*` callbacks: film entry
and exit sensors, lamp, temperature and motor faults **[C]** (TLXLib enum).

### 3.5 Typical session (TLB) **[C unless marked]**
1. **Open** `\\.\Pakon135` ("bDrvOpen" `10008460`).
2. **Init** ("bInit2" `1000b100`):
   - FX2 cmd `0x85`, then reg `0x8F` = 0 (or = 1 to probe PicF at 0x28).
   - Find the PICs (§3.2).
   - Read the EEPROM into the registry ("bReadEEPromToRegistry" `10016a90`).
   - Read the FX2 version (reg-word 3).
   - "bUpdate" for each node, which flashes only if `INITIALIZE_FirmwareUpdate`, see §7.
   - Log the versions ("USB x,y PicL x,y PicM x,y").
   - **[Corrected]** Lamp temperature init and CCD init come later, from `CiScanner::bInit2` / `bInit3`, not from `CiCmdComm::bInit2`. Exact order: ResetFifos; lamp thresholds 0x8F, 0x8C, 0x8B, 0x8D, optional 0x8E, then 0xD0=0, 0xD1=1; then "bDrvInitCcd": PicL 0x87=0, LampOn then LampOff, PicL 0x89=0, FPGA window (height 2000, offset 0x3E, integration 0xFFD), FPGA regs 1/2/3=0 and reg 0x0A=0x400, AFE reg0=0x78, reg1=0x80; then motor stop (PicM 0xA2), the optional motor self-test, and a reset of all PIC errors. Full tables in `scanner-control.md` §5 **[C]**.
3. **LED warm-up and corrections** (dark offset, LED current, duty cycle, fixed pattern; see §5).
4. **Before scan** ("bBeforeScan" `1002dbd0`):
   - ResetFifos: FX2 reg 0x84 = 2 and PicL cmd 0x8A.
   - FPGA window and integration time, AFE offsets then gains.
   - LampOn: PicL 0x80, 0x81, 0x82.
   - Motor speed (PicM 0xA5) and direction (0xA0).
   - Allocate the ring and set up the DX parameters.
   - **[Corrected]** Order: reset PIC errors, ResetFifos, (re-run corrections if stale), FPGA, AFE offsets, AFE gains, LampOn, optional second LampOn with the open-gate duties, DX timing, and **the motor is started last, before acquisition begins**. Speed = `MotorSpeed[_Ir] × MotorAdjustDrag / 1000`.
5. **Scan** ("iScanStrips" `10029b80` / `1001fe10`):
   - Start a worker thread.
   - Post the overlapped `ReadFile(ring)`, which should return `ERROR_IO_PENDING`.
   - "bDrvCcdAcquireAndDxStart" (`10009bf0`) sets FPGA reg0 bit0 (acquire) and sends PicL 0x91 (DX start).
   - The host consumes slots as the event fires and polls the PPB status for film-exit and DX events.
6. **Stop**: clear the acquire bit (`10029810(...,0)`), set the ring stop flag or `CancelIo`, then `GetOverlappedResult`. **[Corrected]** Actual order: `CancelIo`, set the stop flags, signal the packet event, wait up to 500 ms for ring byte `+0x31` to clear, **then** clear the acquire bit, then `GetOverlappedResult` (`ERROR_OPERATION_ABORTED` is accepted), then join the worker threads (6000 ms each).
7. **After scan** ("bAfterScan" `1002a900`): PicL 0x80 = 0 (LEDs off), ResetFifos, "DX stop" (PicL 0x92: actually an EEPROM-writing DX calibration step, see §7 F9; our driver never sends it), motor stop (PicM 0xA2).
8. "AdvanceFilm(ms, speed)": PicM 0xA5 + 0xA0/0xA1, wait, then 0xA2. Eject works the same way. The F-135 has no film-guide or pressure-roller actuators **[I]**.

---

## 4. Scan data format (as received in the ring)

- A stream of **16-bit little-endian samples** **[C]**.
- **Line sync:** the parser looks for the first sample whose least-significant bit is 1 and treats it as the start of a line. If it cannot find one it raises `EC_DRV_CannotFindStartOfScanLine` (`TLB @ 1002f240`, `1001d170`) **[C]**. So the sample LSB is a start-of-line flag, and the usable precision is probably 15 bits **[I]**.
- **Line layout** for `P` pixels and `ch` channels (`bGetScanLines` `1001d170`) **[C]**:
  `R0 G0 B0 R1 G1 B1 ... R(P-1) G(P-1) B(P-1)` (pixel-interleaved RGB), then, when ch = 4, `IR0 IR1 ... IR(P-1)` (a planar IR block). Line length = `P × ch × 2` bytes.
- **P** = the CCD window set in FPGA regs 4/5: up to 2120 pixels, or 1060 in binned mode, across the film width. The long axis comes from film transport, one line per CCD integration **[C/I]**.
- **IR channel:** IR LED plus FPGA IR mode (reg0 bit 0x100). Used for Digital ICE (`DMLDICELib`) and for "four channel save" (release notes) **[C]**. ~~Whether IR is captured in the same integration or interleaved with visible lines is unknown [I].~~ **[Corrected, modes task]** IR samples are in the same line (P × 4, RGB then a planar IR block) **[C, R]**; the line period in IR mode is two IR integrations **[I, strong; capture-scan.md §11.3]**. External corroboration (pakon-reference, measured on two units at Base 4): lines of 4000 samples = 1000 px × (RGB + a planar IR block) in one line, i.e. not separate IR lines; strides without IR 4500 (Base 8) and 3000 (Base 4) samples, matching the P × ch rule.
- **Resolutions** (TLXLib `FRAME_SIZES_000`; user manual) **[C]**:

| Setting | 35 mm output frame (H × W px) | F-135 | F-135 Plus |
|---|---|---|---|
| Base 4 | 1000 × 1500 | yes | yes |
| Base 8 | 1500 × 2250 (`BASE8_35_135`) | yes | yes |
| Base 16 | 2000 × 3000 | no (not offered; the F-135's EEPROM still holds a Base-16 entry, e.g. unit 2233 in the external reference's dumps) | **Plus only** |

24 mm sizes also exist in the enum but apply to other models. The supported films are 35 mm colour negative, plus B&W C41 since SDK 3.x. Strips of 3–40 frames are accepted, with at least 4 frames needed for DX reading (manual).
- Host-side ring parameters: `RingTailDriverBytes`, `DriverTriggerBytes`, and timeouts `ScanPacketReadyTimeOut` and `NoFilmTimeOut` (`GetScannerInfo000/001`).

---

## 5. Calibration

### 5.1 What gets calibrated (`ICalibrationWizard`, TLB `bCalibrate*`) **[C]**
- **Dark offset:** "bCalibrateFindDarkOffset". AFE offsets per channel.
- **Gain and exposure:** AFE gains, integration time (FPGA reg 6), LED currents (PicL 0x81) and duty cycles (0x82). "bCalibrateFindLedCurrent" and "...LedDutyCycle". Per resolution, film colour and format: `Gain_R/G/B`, `Offset_R/G/B`, `Current_R/G/B/Ir`, `DutyCycle_R/G/B/Ir`, `DutyCycleOpenGate_*`, `DetectWhite_G`, `DetectFilm_G`.
- **Fixed-pattern (per-pixel) correction:** dark, bright and "IrLag" ("bCalibrateFixedPatternDark", "...Bright", "...IrLag", "bCalibrateFindSmearAndFPC"). Files `%s\PFS%02d.bin` **[I: file content]**. **[Corrected]** `PFS%02d.bin` are disk spill buffers for strips, not correction files. The per-pixel tables are computed in memory at each correction run and applied by TLB itself, in the line reader thread, before any other processing (`scanner-control.md` §8).
- **Geometry and transport (DPI):** `HeightToCcd`, `Height`, `Offset`, `MotorSpeed[_Ir]`, `MotorAdjust[Drag][_Ir]`, `StepperLens`, `StepperCCD`.
- **Colour:** 3×4 and 3×10 matrices per film type, plus LUTs in `Config\ColorCorrection`.
- **LED temperature stabilisation:** ambient, locked, visible and IR temperatures. Thermal setpoints through PicL 0x8B–0x8F. `Logs\LightStabilityLog.txt`.

"Run-time corrections" (dark, gain and exposure) happen automatically at power-up and
periodically (`DarkPointCorrectIntervalMinutes`). Factory colour calibration is a service
operation (user manual p.7). The full wizard needs `CalibrationEnable("~TLA key to complete
calibration~")`, a fixed string found in PTS `ScannerSettings.cs`.

### 5.2 Where results are stored **[C]**
- **Scanner EEPROM**, an I2C device on the FX2 bus (§6). It is mirrored into the registry at init ("bReadEEPromToRegistry") and written by `CalibrationPutEEProm` / "bWriteEEPromCalWiz" / "bWriteEEPromAdjust".
- **Registry** `HKLM\SOFTWARE\Pakon\TLB` (`\Scan`, `\Scan\Test`): the run-time light corrections, rewritten every session (release notes).
- **Files:** `Config\ColorCorrection\*`, `Logs\PakonCalibrationLog_*.csv`, `Logs\Corrections_*.txt`, `PFS*.bin`.

---

## 6. FX2 vendor requests used by the host (I2C EEPROM)
Sent through IOCTL `0x222059` with type = vendor and recipient = device (`TLB @ 10015d80`
"bEEPromSendVendReq"). The host only allows requests `0xA0` and `0xA2..0xAC`. Data ≤ 0x5000
bytes, wIndex is always `0x1234` **[C]**.

| Step | Request | Dir | wValue | Data |
|---|---|---|---|---|
| Select I2C device | `0xA4` | OUT | `((dev | 0x50) << 1) | wide`, where wide=1 means 16-bit addressing | none |
| Read (≤ 32 B per call) | `0xA2` (8-bit addr) / `0xA9` (16-bit addr) | IN | EEPROM offset | bytes |
| Write (≤ 32 B per call) | `0xA2` / `0xA9` | OUT | EEPROM offset | bytes |

**Direction rule (safety):** whether `0xA2`/`0xA9` read or write is decided by bmRequestType
alone (0xC0 = read, 0x40 = write; Pakon7 2AC1/2BCA, fx2-firmware.md §4.2) **[C]**. `0xA9` OUT
writes. An allow-list must therefore fix bmRequestType 0xC0, not just the request code. The
low bit of the `0xA4` select is TLB's "wide" (16-bit addressing) flag, not a direction bit, and
the firmware ignores wIndex in every vendor request. (An external reference, pakon-reference,
states that 0xA2 is the write and 0xA9 the read; that is the caller's choice in TLB, not the
firmware's rule.) `eeprom.rs` builds only `0xA4` OUT without data and `0xA9` IN (0xC0).

Calibration EEPROM: `dev = 2` (I2C 0x52), 8 KB (offsets < 0x2000). Data is stored as
sections `{u32 length; u32 crc32; payload}` using the standard reflected CRC-32
(poly 0x04C11DB7) (`100160a0`, `100163c0`) **[C]**. `dev = 1` (I2C 0x51) is the **FX2 boot
EEPROM** (§7). Not yet reconciled: the Windows loader reads the boot-EEPROM header with select
wValue `0xA1` = I2C 0x50 with the wide flag (fx2-firmware.md §9), not 0x51. Which address the
board's boot EEPROM answers on is unverified **[open]**; neither is ever written.

**[Added]** Section placement **[C]**: section A ("CalWiz", 0x18E bytes including the 8-byte
header) at offset `0x0000` with a backup copy at `0x0400`; section B ("Adjust", 0x24 bytes) at
`0x0800` with a backup at `0x0A00`. The `length` field includes the header and the CRC covers
only the payload (init 0xFFFFFFFF, final inversion). Field layout and registry mapping:
`scanner-control.md` §9.

---

## 7. FORBIDDEN: firmware and personality writes

Never issue any of the following.

| # | What | How | Where |
|---|---|---|---|
| F1 | Put a PIC into bootloader mode | WRITE cmd `0x0A` with `00 55` (word 0x5500), then COMMAND `0x01` (or `0x0D` for addr 0x24). Or WRITE cmd `0x25` with `{x, 0x55, 0xAA}`. Then COMMAND `0x00` | "bPicToBootLoaderState" `TLB @ 1001b9b0`. Same sequence in `FirmwareLoaderCom @ 10008410` |
| F2 | Erase or program PIC flash | Any packet to the bootloader addresses **0x22, 0x26, 0x42, 0x46** (and 0x2A, 0x3A, ...). Cmd `0x04` = erase row (3-byte address). Cmd `0x02` = write 16 bytes (`{addr24, 16 data}`). Cmd `0x01` + read cmd `0x07` = verify. Cmd `0x08` = leave bootloader | "bLoadPicLarge" `1001bb10`, "bVerifyPicLarge" `1001bdf0`, "bFirmwarePutProgramData" `10008ee0`, "bFirmwareWritePacketNL" `10008e30` |
| F3 | Post-flash commit | WRITE cmd `0x0A` with `{0x00, 0xAA}` to the application address | `1001c3e0` |
| F4 | Automatic flash during init | `ITLXMain.InitializeScanner` with **`INITIALIZE_FirmwareUpdate` (2)**. "bUpdate" (`1001c3e0`) compares PIC versions with `Config\Firmware\{NL,NM,PL,PM}<hw><ver>.HEX` and reflashes the PIC if the file is newer | TLB `bInit2` `1000b100` |
| F5 | Rewrite the FX2 boot EEPROM ("personality") | Vendor `0xA4` select dev **1** (I2C 0x51), then OUT `0xA2`/`0xA9`. That includes the size probe that writes and restores offset 0x1FFF | `IFWLoaderMain.SetPersonality`, `FindPersonality` (`FirmwareLoaderCom @ 10002eb0`, size probe `@ 10004110`; PPB transact `@ 10002900`) |
| F6 | Erase or overwrite the calibration EEPROM | Vendor OUT `0xA2`/`0xA9` to dev **2**. COM methods `EraseEEPROM`, `CalibrationPutEEProm`, `CalibrationPutIdentification` | `FirmwareLoaderCom`, TLB "bEEPromWrite" `10016230` |
| F7 | FX2 RAM download (0xA0) | Volatile, but it is how firmware gets in. Only the agreed loader should do it | IOCTL 0x22201C / 0x22206D |
| F9 | Write a PIC's own data EEPROM (persistent settings, lamp timers, DX calibration) | Both PICs: WRITE cmd `0x0A` (raw `{addr, value}`, no range check), cmd `0x10`. PicL also: `0x92`, `0x94`, `0x97`, `0xDC`, `0xDE`, `0xDF`. Also never COMMAND `0x01` (soft reset) or PicM `0x0D` (jump to boot code) | PIC18F452 application images nl050A / nm0506, docs/re/pic-firmware.md §4 |
| F8 | COM methods | `IFWLoaderMain.LoadFirmware`, `CancelFirmware`, `SetPersonality`, `EraseEEPROM`. `ICalibrationWizard.CalibrationPutEEProm` | `Interop.LLCLib.dll`, `Interop.TLXLib.dll` |

**Personality files** (`FirmwareLoader\Personalities\*.bin`, 9 bytes) are FX2 **C0 boot
records**. `C0 05 0F 35 F2 07 AA 04 02` decodes as VID 0x0F05, PID 0xF235, DID **0xAA07**
(F135), config 0x04, plus one extra byte (02). DDR and FIFO use DID 0xAA05 and F335 uses
0xAA08. The INF maps `0F05:F235 REV_AA07` to the `F235Ldr` loader with `Pakon7.hex`, which
then re-enumerates as `0F05:F135 rev 0002` **[C]**.

**PIC firmware naming** (`ReadmeF135.txt`): `NLxxyy` / `NMxxyy` = PicL / PicM for the Plus,
`PLxxyy` / `PMxxyy` for the F-135, where xx = hardware version (PCB #125430A/B/C = 03/04/05)
and yy = firmware version. The latest are NL..0A and NM..06.

---

## 8. COM interfaces (high-level semantics)
From `Interop.TLXLib.dll` and `Interop.LLCLib.dll` (ILSpy):
- **ITLXMain**: `InitializeScanner(control, saveToMemoryTimeout)`, `GetAndClearLastError`, `GetInitializeWarnings`.
- **IScanPictures**: `ScanPictures(res, filmColor, filmFormat, stripMode, scanControl, rollId)`, `ScanCancel`, `ForceCorrections`, `FilmTrackTest`, `AdvanceFilm(ms, speed)`, `StopFilmDrive`, `LampManualControl(level)`, `ResetStatusLeds`, `AdjustMotorSpeed`, `Get/PutScannerInfo000/001/002`, `GetScannerInfoPreFrame[User]`, `ResetFactoryDefaults`, `ImportFromFile`.
- **ISavePictures(1..3)**: roll, strip and picture bookkeeping, framing, colour settings, `SaveToDisk` / `SaveToClientMemory` (planar 16, planar 8, DIB 8).
- **ICalibrationWizard**: see §5. Includes `CalibrationAcquire(lines)`, `CalibrationFocus`, `CalibrationStepperTest`, `CalibrationMofReader`.
- **IFWLoaderMain** (LLC): `InitializeScanner`, `FindPersonality`, `SetPersonality`, `FirmwareAssess` (reads all PIC hardware and software versions; safe), `LoadFirmware`, `CancelFirmware`, `DriveMotorRun(%)`, `ReleasePressureRollers`, `MoveFilmGuides`, `EraseEEPROM`.
- Useful enums: `SCANNER_TYPE` (1350/1351), `FILM_COLOR` (neg=1, pos=2, BnW=4, BnW C41=8), `SCAN_CONTROL` (ScratchRemoval=8, PreScan=0x10000, ...), `HARDWARE_CB` (fault and sensor bits), `INITIALIZE_CONTROL` (FirmwareUpdate=2, MotorSelfTest=4, FocusBoardConnected=0x80000000), `PIC_000` (MOTOR=0, LAMP=1; `iPIC_COUNT_F135 = 2`).

## 9. Release notes and manual highlights
- F-135: 4 Base and 8 Base. F-135 Plus adds 16 Base. LED light source. 35 mm colour negative, B&W C41 added in SDK 3.x. Digital ICE is supported (manual).
- Notes: IR light level was reduced from 60000 to 40000 counts to avoid CCD lag with newer CCDs. TLB resets all PIC errors before each scan. The F-135 is identified by its motor PIC address. Older PICM uploads failed (bug 697). Run-time LED corrections are cached per serial number in the registry.
- Status LED: green = ready, blinking green = scanning, blinking yellow = busy, blinking red = error. Film LED: blinking green = insert film, blinking yellow = remove film.

## 10. Open questions for USB captures
Written before the captures; only the motor-speed unit in 3 is still open.

1. ~~Endpoint addresses and max-packet sizes.~~ Answered: EP 0x01, 0x81 and 0x86, 512 bytes at high speed (session.md §1.4).
2. ~~Byte `[1]` and any checksum in the PPB response.~~ Answered: `[1]` is a length, the FX2 checks the PIC's checksum itself and does not pass it on, and a reply is one short packet of at most 35 bytes (session.md §1.2, §1.4; fx2-firmware.md §5.2).
3. ~~Exact payloads of PicL 0x81 and 0x82~~ **[Resolved statically, see §3.3]**. Still open: the physical unit of PicM 0xA5 (motor speed). Not needed: the value to send is known (capture-scan.md §9.2).
4. ~~Whether the sample LSB is a pure line-start flag, and when the IR plane is present.~~ Answered: yes, 15-bit data (capture-scan.md §5.1); the IR plane is there only in IR mode (capture-scan.md §11.3, session.md §11.9a).
5. ~~Any per-line header or trailer in binned or 4-line mode.~~ Answered: none; the markers repeat at exactly the line length (4-line: capture-xp.md §8.3; binned: session.md §11.9a).
6. ~~Default FPGA and AFE values written by "bDrvInitCcd" and the full init order~~ **[Resolved statically, see §3.5 and `scanner-control.md` §5]**, and confirmed by capture (capture-xp.md §2).
7. ~~The interrupt-clear semantics of reg 6 and the host status bits.~~ Answered: session.md §1.2 and §7.3, fx2-firmware.md §5.3.
8. ~~The contents of the EEPROM sections on a real unit.~~ Read and backed up; values in capture-scan.md §9.2 and §11.1.

---

## 11. Safe capture procedure (running the vendor software against a real scanner)

### 11.1 What decides whether init flashes the PICs
`TLB bInit2 @ 1000b100` calls "bUpdate" (`1001c3e0`) three times **[C]** (decompile lines around `TLB @ 1000b5xx`):
1. `bUpdate(addr 0, doUpdate = 1)`. This is a resume path for an interrupted flash. It acts only if the persisted "retry" record in the config object (`DAT_10075554 + 0x4d0/+0x4d4`) is non-zero **[C]**. Those fields are probably the registry values `FirmwareLoadRetry` / `FirmwareLoadRetrySerial` **[I]**. They are 0 on a clean install.
2. `bUpdate(PicL, initControl & 2)` and `bUpdate(PicM, initControl & 2)`. With bit 2 clear, the function returns success **before** it searches for any file **[C]** (`1001c3e0`, the `param_3 == 0` early return).

When an update is requested, the firmware directory is `\\?\<ProgramPath>\Config\Firmware\`, where `<ProgramPath>` is config field `+0x43c` (`1001c62f`), probably the `ProgramPath` registry value **[I]**. The search pattern is `<dir><NL|NM|PL|PM><hw>??.hex`. If `FindFirstFileW` fails, because the folder is missing or holds no matching file, bUpdate returns **success** and init continues normally **[C]** (`1001c4e4`..). The same holds for the resume path. Removing the files is therefore a clean and reliable safeguard.

### 11.2 Clients
| Client | Init control passed to `ITLXMain.InitializeScanner` | Source |
|---|---|---|
| **PSI.exe** (native MFC) | `1`. If the setting `LoadFirmwareAtStartupAlways` is non-zero, `3` with no prompt. Otherwise, if `LoadFirmwareAtStartup` is non-zero (**default 1**), PSI shows a Yes/No box ("Scanner firmware may need updating...", string 5), and **Yes ORs in 2**. Timeout 200000. | `PSI @ 00445af0`. Defaults set in the constructor `00449530` (`[5]=1`, `[6]=0`). Settings are read in `004483c0` **[C]** |
| **TLXClientDemo.exe** (native MFC) | `1`, or `3` if `HKLM\Software\Pakon\TLXClientDemo\General\LoadFirmwareAtStartup` ≠ 0 (default 0; checkbox "Load Firmware At Startup"). Timeout 20000. | `TLXClientDemo @ 004051f6..0040522f`. The checkbox writes it at `0040889e` **[C]** |
| **PTS.exe** (.NET) | Always `0x40000001` (CSharpClient \| ProgressPercent). Never sets 2. | `Pakon.ScannerSettings.OpenTLX` **[C]** |

### 11.3 Other writes reachable without a firmware update **[C]**
- **The EEPROM is not written during init or scanning.** TLB's only EEPROM writers are "bWriteEEPromCalWiz" (`10016dd0`, reached only through COM `CalibrationPutEEProm`) and "bWriteEEPromAdjust" (`10016f50`). The second is called only by **`AdjustMotorSpeed`** (`1002a5d0`), a COM method. The 0x1FFF EEPROM size probe exists only in `FirmwareLoaderCom` (`10004110`), not in TLB.
- **Film Track Test** (`bFilmTrackTest 1002b620`) calls "bAdjustDxPots" (`1002ace0`) and "bDrvDxPutHardware" (`1000a8b0`, PicL 0x94). These rewrite the DX-sensor pot settings, which are probably non-volatile **[I]**. Avoid it.
- Run-time corrections (dark, gain, LED) write only the **registry** and the log files.

### 11.4 Procedure
1. Before the first launch, in the VM, **move every `*.hex` out of `...\F-X35 COM SERVER\Config\Firmware\`**, or rename the folder. This turns any firmware path into a no-op (§11.1).
2. Before starting PSI, set `LoadFirmwareAtStartup = 0` and `LoadFirmwareAtStartupAlways = 0` in PSI's settings, or answer **No** to the prompt. Leave "Load Firmware At Startup" unticked in TLXClientDemo. TLXClientDemo is the simplest client for captures.
3. Do **not** run `FirmwareLoader.exe`, and do not use the PTS Firmware/USB-board pages (`LoadFirmware`, `SetPersonality`) or PTS Advanced → EraseEEPROM.
4. In PSI or TLXClientDemo, avoid **Calibration Wizard**, **Track Test**, **Focus Test**, **Adjust motor speed**, and Reset Factory Defaults (the last is unverified, so treat it as risky). Init, scanning (all resolutions, with and without ICE/IR), Advance/Eject, Force Corrections and Lamp control are safe as far as can be determined.
5. Start the capture **before** the scanner enumerates, so that the `F235Ldr` FX2 RAM download (0xA0) and the re-enumeration as `0F05:F135` are both recorded.
6. If the log ever shows `Firmware Update ...` progress or a `WTO_FirmwareUpdate*` callback, do not power off. Let it finish.
