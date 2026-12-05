# Pakon kernel drivers: `F235Ldr.sys`, `F235Lib.sys`, `F135usb2.sys` (+ `F235usb2.sys`, `FX35usb2.sys`)

Findings in our own words from static analysis (Ghidra 12.2, x86 listings) of the files in
`original/iso/fx35install/program files/Pakon/F-135/F135Driver/`, cross-checked against Kyle
Kaufman's open-source reimplementation (see section 8). No hardware was involved.
Evidence tags: **[V]** verified in the binary (address given); **[K]** also matches Kaufman's source;
**[I]** inferred.

Addresses are image VAs (image base 0x10000). Pool tag everywhere: `'Wdm '` (0x206D6457).

---

## 1. The five files

| File | Size | SHA-1 | Linker/build | Role |
|---|---|---|---|---|
| `F235Ldr.sys` | 16000 | 764f5b17... | 2002-11-21 16:27 UTC | Firmware loader (service `WDGTLDR`). Binds to the blank/EEPROM-identity device (0F05:F235 etc.). Cypress "Ezusb/ezloader" sample, modified. |
| `F235Lib.sys` | 16000 | 61503095... | 2002-11-21 16:26 UTC | Export library, not a PnP driver: a build of Walter Oney's `GENERIC.SYS` (PnP/power/remove-lock/request-queue helpers). `entry` just returns 0. |
| `F135usb2.sys` | 12928 | 51ed4fb2... | 2002-11-21 16:25 UTC | Scanner function driver for F-135 / F-135 Plus (0F05:F135). Device `\DosDevices\PAKON135`. |
| `F235usb2.sys` | 12928 | a333acf8... | same | **Identical code**, device name `\DosDevices\LOOPBACK` (F-235). |
| `FX35usb2.sys` | 12928 | b543ff4c... | same | **Identical code**, device name `\DosDevices\PAKONX35` (F-335). |

PDB paths embedded: `D:\kirk\src\pakon\driver\ezloader\objfre_w2K_x86\i386\F235Ldr.pdb`,
`...\driver\sys\objfre_w2K_x86\i386\F235usb2.pdb` (the same PDB name in all three usb2 files),
`...\driver\Generic\objfre_w2K_x86\i386\F235Lib.pdb`. Built with the W2K DDK build environment
(PE linker 7.00, OS version 5.1). **[V]**

### 1.1 The three `*usb2.sys` differ only in the device name **[V]**
Byte compare of the three files (whole file):
* `F135usb2` vs `FX35usb2`: 3 bytes: PE checksum (file offsets 0x130/0x131) and the 4th letter of the name
  (0x38E, `1` vs `X`).
* `F135usb2` vs `F235usb2`: 10 bytes: PE checksum and the 8 UTF-16 letters of the name at 0x384..0x392
  (`PAKON135` vs `LOOPBACK`).

Everything else (code, strings such as `F235usb2 - StartDevice: ...`, PDB name, import table) is
identical. So the name was patched after the build, and there is exactly one scanner function driver
in three skins. User mode opens `\\.\Pakon135` (TLB, tlx, FirmwareLoaderCom), `\\.\Loopback`
(TLA, tlx, FirmwareLoaderCom) or `\\.\Pakonx35` (TLC, FirmwareLoaderCom) **[V]** (strings of those DLLs).

### 1.2 Binding (from `F235usb2.inf`, ANSI text, DriverVer 05/19/2004, class Image) **[V]**

| Hardware ID | Installs | Note |
|---|---|---|
| `USB\VID_0F05&PID_F235&REV_AA05`, `..._AA07`, `..._AA08` (+ `REV_::05/::07/::08`) | `WDGTLDR` = `F235Ldr.sys` | "Unloaded" scanner: the EEPROM only holds an identity. `AA05`: Rev B1 board; `AA07`: F135 motherboard; `AA08`: gated-FIFO/rev E (the `::` forms are unexplained duplicates) |
| `USB\VID_0547&PID_1002`, `USB\VID_04B4&PID_8613` (+`&REV_0000`) | `WDGTLDR` | Cypress default IDs ("EEPROM not loaded") |
| `USB\VID_4705&PID_0211&REV_0000` | `WDGTLDR` | development boards (REV_0001..7 select usb2 variants) |
| `USB\VID_0F05&PID_F135&REV_0002` | `F135usb2` | loaded F-135 / F-135 Plus |
| `USB\VID_0F05&PID_35F2&REV_0001/0002` | `F235usb2` | F-235 (note the byte-swapped PID) |
| `USB\VID_0F05&PID_F335&REV_0002` | `FX35usb2` | F-335 |

Services: all kernel, demand-start (StartType 3), `ErrorControl 1`. `WDGTLDR` service key values written
by the INF (`[WDGTLDR.AddServiceReg]`): `FirmwareDirectory` = `\SystemRoot\System32\F235Firmware`,
`F235_AA05` = `Pakon5.hex`, `F235_AA07` = `Pakon7.hex`, `F235_AA08` = `Pakon8.hex`. Files copied:
`F235Ldr.sys`, `F235Lib.sys` and the usb2 drivers to `System32\Drivers`; `PknInit.hex`,
`Pakon5/7/8.hex` to `System32\F235Firmware`. The INF has no `CatalogFile` (unsigned).

---

## 2. `F235Ldr.sys`: the firmware loader

Filter-less WDM function driver on the PnP stack of the unloaded device. No device name, no symbolic
link, no CREATE/CLOSE/IOCTL handlers: **user mode cannot talk to it**. All work happens inside
`IRP_MN_START_DEVICE`. Imports: only `ntoskrnl` (26 functions, among them `ZwOpenKey`, `ZwQueryValueKey`,
`ZwCreateFile`, `ZwReadFile`, `IoBuildDeviceIoControlRequest`); **no `KeDelayExecutionThread` or
`KeStallExecutionProcessor`, so there are no delays anywhere** **[V]**.

**Matching rebuild (2026-12-05) [V]:** a C reconstruction (two objects, `F235Ldr.c` + `loader.c`, laid out like Cypress's
`ezloader.c`/`loader.c` sample) rebuilt with the XP SP1 DDK is byte-identical to the original (SHA-256 `785bd29f…06504838ed2f1`, all 24
functions), with only the build-time fields carried over. The behaviour in this section is therefore confirmed by compiled source, not
only by reading the disassembly. The hex reader's record fill sets the record address in both arms of the length check, and parses
address and length through a signed temporary checked for `< 0`. The reconstruction stays outside the repository
(`work/decomp/drivers/F235Ldr/`).

### 2.1 DriverEntry (`11518`) and dispatch **[V]**

| Slot | Handler |
|---|---|
| `DriverUnload` | `Ezusb_Unload` (`103d0`): frees the saved registry path |
| `DriverExtension->AddDevice` | `Ezusb_PnPAddDevice` (`103fc`) |
| `IRP_MJ_PNP` | `Ezusb_DispatchPnp` (`1147a`) |
| `IRP_MJ_POWER` | **also** `Ezusb_DispatchPnp` (see 2.4) |
| everything else | not set (I/O manager default: `STATUS_INVALID_DEVICE_REQUEST`), including `IRP_MJ_SYSTEM_CONTROL` |

It copies the `RegistryPath` argument (the service key, `\Registry\Machine\System\CurrentControlSet\Services\WDGTLDR`)
to a pool buffer; StartDevice later opens that key. Function names follow Cypress's `ezloader.c`; the
mapping is in `work/decomp/drivers/names/F235Ldr.txt`.

### 2.2 AddDevice / PnP / device extension **[V]**
* `IoCreateDevice(ext size 0x20, no name, type 0x22 = FILE_DEVICE_UNKNOWN, characteristics 0, not exclusive)`;
  clears `DO_DEVICE_INITIALIZING`, sets `DO_DIRECT_IO`; attaches to the PDO.
* Extension: PDO, lower (stack) device, usage count (starts at 1), remove event (notification), `removing` flag at +0x1C.
* `Ezusb_DispatchPnp`: `LockDevice`; if the device is being removed it completes with `STATUS_DELETE_PENDING` (0xC0000056).
  Handled minors: `START_DEVICE` (0), `REMOVE_DEVICE` (2), `QUERY_CAPABILITIES` (9: forward and wait, then set
  `SurpriseRemovalOK` in the returned capabilities). Anything else is passed down (`IoSkip` style, `IofCallDriver`).
* `START_DEVICE`: forward to the lower driver and wait; if that fails complete with its status; otherwise run
  `Ezusb_StartDevice` **inline** and complete the IRP with its result (so the load happens before the PnP manager
  considers the device started). A failed load leaves the devnode in a "cannot start" state.
* `REMOVE_DEVICE`: set `removing`, release the lock twice, wait (no timeout) for in-flight users, detach/delete, pass the IRP down.
* URBs are sent by `Ezusb_CallUSBD` (`10462`): `IoBuildDeviceIoControlRequest(IOCTL_INTERNAL_USB_SUBMIT_URB = 0x220003)`
  to the lower device, then an **unbounded** `KeWaitForSingleObject` if pending.
* `Ezusb_VendorRequest` (`10536`) builds one `URB_FUNCTION_VENDOR_DEVICE` (0x17, 0x50-byte URB). TransferFlags: OUT = 2
  (short transfer ok), IN = 3. Bulk record loader (`10964`) leaves TransferFlags at 0 (OUT).

### 2.3 Exact load sequence (StartDevice, `10ffd`..`11446`) **[V][K]**
`Reset(x)` below = `Ezusb_8051Reset` (`10922`): two OUT vendor requests `0xA0`, wLength 1, data `x`,
**wValue 0x7F92 first** (the AN21xx CPUCS, meaningless on an FX2), **then wValue 0xE600** (FX2 CPUCS).
The second is only sent if the first succeeded; the function returns the status of the last request sent.
wIndex is 0 for every transfer below. Every transfer is a separate synchronous control transfer; no delay, no timeout, no read-back.

| # | Request | Dir | wValue | wLength | Data / note |
|---|---|---|---|---|---|
| 1 | `Reset(1)` = A0 | OUT | 7F92, then E600 | 1 | `01`: hold 8051 in reset |
| 2 | stage-1 download (`DownloadIntelHex`, 0x11700 records): pass 1 sends records with addr > 0x1B3F by `A3`: none in stage-1 | | | | |
| 3 | `Reset(1)` again (inside DownloadIntelHex between passes) | OUT | 7F92, E600 | 1 | `01` |
| 4 | pass 2: one `A0` per record (addr <= 0x1B3F), file order | OUT | record address | record length (<= 16) | stage-1 image: ~360 records, 4476 bytes at 0x0000..0x11EF |
| 5 | `Reset(0)` | OUT | 7F92, E600 | 1 | `00`: stage-1 runs |
| 6 | `A4` | OUT | `0x00A1` | 0 | no data. Selects the boot EEPROM (per fx2-firmware.md §9.2: 0x50, 16-bit address). Sent immediately after step 5 |
| 7 | `A9` ("get personality") | IN | 0 | 8 | 8-byte boot-EEPROM header, layout below |
| 8 | firmware selection (registry), read and parse the hex file, **before** step 9 | | | | see 2.5 |
| 9 | firmware `DownloadIntelHex`: pass 1: one **`A3`** per record with addr > 0x1B3F (wValue = record address, length <= 16), file order | OUT | addr | <= 16 | stage-1 writes XDATA |
| 10 | `Reset(1)` (inside DownloadIntelHex) | OUT | 7F92, E600 | 1 | `01`: overwrites stage-1 |
| 11 | pass 2: one `A0` per record with addr <= 0x1B3F | OUT | addr | <= 16 | vectors + descriptors for Pakon7 (0x0000..0x10BD) |
| 12 | `Reset(1)` then `Reset(0)` | OUT | 7F92, E600 each | 1 | firmware starts, re-enumerates |
| 13 | complete the START IRP with the status of the last step | | | | |

Notes on the quirks **[V]**:
* The error of pass 1 is overwritten by pass 2 (the loop breaks on error, then `Reset(1)` and pass 2 run and replace the status).
  Only a failure in pass 2 or in the other steps fails the start. Kaufman's source has the same shape.
* A record is "external" when its start address is above 0x1B3F (AN2131 on-chip RAM limit), whatever the FX2 has.
* Hex parsing (`10a66`): up to 0x1000 records; each line is split into <= 16-byte records; record types 0 (data), 1 (end) and 2 (parsed, ignored)
  are understood, others skipped; **the line checksum is not verified**; a bad character/length makes the whole load fail with
  `STATUS_UNSUCCESSFUL`. It also accepts a spaced variant (`: LL AAAA TT ...`, selected when the byte after `:` is a space).
* There is **no wait between `Reset(0)` of the stage-1 and the `A4`**. Stage-1 starts in about a millisecond on XP's slower stack; a faster
  stack could hit it before it runs (inferred risk, not shown to fail).
* Nothing in the loader handles the re-enumeration. After step 12 the device drops off the bus; the PnP manager removes the old devnode
  (`REMOVE_DEVICE`, surprise-removal OK) and builds a new one for `USB\VID_0F05&PID_F135&REV_0002`.

### 2.4 `IRP_MJ_POWER` is routed into the PnP dispatcher **[V]**
`DriverEntry` stores `Ezusb_DispatchPnp` into `MajorFunction[IRP_MJ_POWER]` (`+0x90`). A power IRP's minor code is then
interpreted as a PnP minor: `IRP_MN_SET_POWER` (2) is treated as **`IRP_MN_REMOVE_DEVICE`** (deletes the device object),
`IRP_MN_WAIT_WAKE` (0) as `START_DEVICE`; and `PoStartNextPowerIrp`/`PoCallDriver` are never called, so the power-IRP queue of
the stack stalls. Kaufman's reimplementation keeps the same assignment. It does not hurt during a normal load because no power
IRP arrives between add and start of this devnode on XP, but it is a latent fault on any OS that sends `SET_POWER` to an
idle stack. See 8.2.

### 2.5 Firmware selection **[V][K]**
The 8 bytes returned by `A9` (called the "personality" in the host stack):

| Offset | Size | Meaning |
|---|---|---|
| 0 | 1 | format/ID byte: `0xC0` = identity record, `0xC2` = "no firmware", anything else = unprogrammed EEPROM |
| 1 | 2 LE | VID |
| 3 | 2 LE | PID (e.g. 0xF235) |
| 5 | 2 LE | DID / bcdDevice (e.g. 0xAA07) |
| 7 | 1 | unknown (not used by the loader) |

Decision (`11105`..`11333`):

| Byte 0 | Action |
|---|---|
| `0xC0`, VID = 0x0F05 | key name `"%4.4X_%4.4X"` with (PID, DID), e.g. `F235_AA07`; read that REG_SZ value from the service key = hex file name (`Pakon7.hex`). Missing value -> start fails with that status |
| `0xC0`, VID != 0x0F05 | `STATUS_UNKNOWN_REVISION` (0xC0000058): start fails |
| `0xC2` | success, **no firmware download** (path stays empty); the stage-1 stays running, then step 12's reset toggles run anyway |
| other (blank EEPROM) | file name `PknInit.hex` from the same directory. **PknInit.hex must never be loaded by us** (host-stack.md §7) |

The directory is the `FirmwareDirectory` value (REG_SZ/REG_EXPAND_SZ; other value types fail). Path building (`107b4` TrimPath, three
passes) removes trailing tab/CR/LF/backslash/space from the directory, appends one `\` and the file name, then trims whitespace again. The file is
opened with `ZwCreateFile` (GENERIC_READ, OBJ_CASE_INSENSITIVE, share-read, FILE_OPEN, synchronous) and read whole into a pool buffer. The
Kaufman package ships `Pakon5/7/8.hex` for F135/F335 and `Pakon.hex/Pakon1.hex/pakon2.hex/Pakon5.hex` for F235.

### 2.6 Stage-1 image in the loader
`.data` at 0x11700 holds the stage-1 records (details in fx2-firmware.md §9.1): Cypress frameworks + Vend_Ax, adds `A3`, `A4`, `A9`
(and A2/A5..AC; see that section). Our loader replaces it with a clean-room 132-byte stub that implements only `A3`.

---

## 3. `F235Lib.sys`: generic library (Walter Oney's GENERIC.SYS) **[V][K]**

48 exports (decorated stdcall): `GenericDispatchPnp@8`, `GenericDispatchPower@8`, `GenericAcquireRemoveLock@8`,
`GenericReleaseRemoveLock@8`, `GenericReleaseRemoveLockAndWait@8`, `GenericInitializeRemoveLock@16`,
`InitializeGenericExtension@8`, `CleanupGenericExtension@4`, `GetSizeofGenericExtension@0` (returns 0x158),
`GenericGetVersion@0` (returns 0x10008), `IsWin98@0` (`!IoIsWdmVersionAvailable(1,0x10)`), the DEVQUEUE API (`InitializeQueue`,
`StartPacket@16`, `StartNextPacket@8`, `CancelRequest`, `CleanupRequests`, `Allow/Stall/Abort/RestartRequests`, ...),
`GenericRegisterInterface/EnableInterface/DeregisterInterface`, idle-detection and wake-up helpers (`GenericIdleDevice`, `GenericWakeupControl`, ...),
and `GenericHandlePowerIoctl` (the 0x223FC0/C4/CB private power IOCTLs). Kaufman's `FX35USB/generic/` is the matching source (Oney's book
sample, which carries its own copyright). The PnP dispatch table is at 0x12A80:

**Matching rebuild (2026-12-05) [V]:** the binary is Oney's GENERIC **1.8**, not the published 2.0 source, built with WIN98SAFE
(no DllInitialize/DllUnload). A reconstruction rebuilt with the XP SP1 DDK is byte-identical to the original (SHA-256 `6cfba708…42995059`,
all 91 functions), with only the build-time fields carried over. Differences from 2.0 that decide behaviour: the GENERIC_EXTENSION has no
FlushPendingIo/GetDevicePowerState and uses a FAST_MUTEX for the interface lock; pending IOCTLs share one global spin lock with a
completion routine; the 1.8 `RestartRequests` loop has no `CurrentIrp` check; the PnP handlers make fewer wake-up calls and use no
critical regions. The reconstruction itself stays outside the repository (`work/decomp/drivers/F235Lib/`).

| Minor | Handler | Behaviour (as in the book sample) |
|---|---|---|
| 0 START | `1222C` | forward and wait; then call the driver's StartDevice callback; mark working; restart queues |
| 1 QUERY_REMOVE | `12122` | state check, pend |
| 2 REMOVE | `125A4` | abort queued requests, deregister interfaces, call RemoveDevice callback, release lock and wait, cleanup |
| 3 CANCEL_REMOVE | `1202E` | back to working |
| 4 STOP / 5 QUERY_STOP / 6 CANCEL_STOP | `122DE` / `121D8` / `1207E` | stop callback; stall/abort queues |
| 9 QUERY_CAPABILITIES | `120CA` | forward; inspect power states |
| 0x14 QUERY_PNP_DEVICE_STATE | `12194` | forward |
| 0x16 DEVICE_USAGE_NOTIFICATION | `1260A` | paging/hibernate/dump-file counters |
| 0x17 SURPRISE_REMOVAL | `12322` | abort queues, mark removed |
| others | `11FB2` | pass down |

`GenericDispatchPower` (`118C0`) handles `SET_POWER`/`QUERY_POWER` by the standard device-power state machine (power-IRP requests via `PoRequestPowerIrp`),
`WAIT_WAKE`/other minors pass down with `PoCallDriver`. `F135usb2` initialises it with flags 0x20 (surprise removal OK), no idle detection, no wake-up.
The library registers only its own private power-control interface (always, `InitializeGenericExtension`); there is no scanner interface GUID, so
the only user-visible name is the DosDevices name. Request queue: one `DEVQUEUE` (`pdx+0x2C`) serialises
ReadFile/WriteFile.

---

## 4. `F135usb2.sys` (= `F235usb2.sys` = `FX35usb2.sys`): scanner driver

**Reconstruction (2026-12-05) [V]:** six C++ objects (the Rich header shows 6 C++ compilations), built with the XP SP1
DDK. The header, import table and section layout match the original, and 37 of 38 functions are identical. The exception is
`OnSubComplete` (the completion routine of the ReadFile sub-requests): its behaviour is reconstructed, but the compiler
lays out its final block differently (register assignment), which leaves the file 15 bytes short. The three variants
build from the same source and differ only in the device name. Matching stopped there because the behaviour is
fully known. The reconstruction stays outside the repository (`work/decomp/drivers/usb2/`).

### 4.1 DriverEntry (`12600`) and dispatch table **[V]**
`IoIsWdmVersionAvailable(1,0)` must be true; saves the registry path; sets:

| Slot | Handler |
|---|---|
| Unload | `10300` (frees saved path) |
| AddDevice | `103AA` |
| CREATE `1055E` | counts opens (`InterlockedIncrement`), completes success; no exclusivity, several handles can be open |
| CLOSE `1057E` | decrements the counter, completes success |
| READ `10EE0`, WRITE `10EE0` | mark pending, `StartPacket` on the device queue; StartIo is `11634` |
| DEVICE_CONTROL `10FEE` | remove-lock, `123B2` switch (4.4); an unknown code gives `STATUS_INVALID_PARAMETER`, and that status makes the dispatcher **pass the IRP down** the stack |
| INTERNAL_DEVICE_CONTROL `10FA2` | remove-lock, pass down |
| POWER `10326` | `GenericDispatchPower` |
| PNP `1030E` | `GenericDispatchPnp` |
| SYSTEM_CONTROL | **not set** (default invalid-request) |

No CLEANUP, FLUSH or SHUTDOWN handler. Outstanding ReadFile IRPs are therefore ended only by the stop flag, an error or cancel (IoCancelIrp path).

### 4.2 AddDevice (`103AA`) **[V]**
`IoCreateDevice(ext = 0xB0 + GetSizeofGenericExtension (0x158), name = "\DosDevices\PAKON135" | "...\LOOPBACK" | "...\PAKONX35", type 0x22 (UNKNOWN), characteristics 0x100 (FILE_DEVICE_SECURE_OPEN), not exclusive)`.
Because the name is given in the `\DosDevices` namespace there is no separate symbolic link: user mode's `\\.\Pakon135` resolves straight to this object
and a second scanner of the same kind cannot be added (the second `IoCreateDevice` fails on the name). Flags: `DO_DIRECT_IO` (0x10) + `DO_POWER_PAGABLE` (0x2000);
attaches to the PDO; initialises the GENERIC extension with callbacks StartDevice `10941`, StopDevice `10692`, RemoveDevice `1033E`, StartIo `11634`,
debug name "F235usb2", flags 0x20; clears `DO_DEVICE_INITIALIZING`.

Device extension (selected offsets) **[V]**: +0x00 FDO, +0x04 lower device, +0x08 PDO, +0x0C remove lock, +0x24 name, +0x2C DEVQUEUE,
+0x60 pointer to the GENERIC extension (at +0xB0), +0x68 device descriptor copy (0x12 bytes), +0x7C configuration handle, +0x80 configuration
descriptor, +0x84 first LANGID, +0x88/+0x8C/+0x90/+0x94/+0x98/+0x9C pipe handles (4.3), +0xA8 max transfer size, +0xAC last USBD status.

### 4.3 StartDevice (`10941`): what runs once after re-enumeration **[V]**
Called by GENERIC after the lower stack has started. In order (all `IOCTL_INTERNAL_USB_SUBMIT_URB`, indefinite wait):

1. `GET_DESCRIPTOR_FROM_DEVICE` (URB function 0xB), device descriptor, 0x12 bytes -> ext+0x68. Failure aborts the start.
2. Up to three string descriptors (iManufacturer/iProduct/iSerial, via `10702`: GET_DESCRIPTOR type 3, first LANGID cached at +0x84), printed with `DbgPrint` only.
3. `GET_DESCRIPTOR_FROM_DEVICE` configuration index 0: first 9 bytes for `wTotalLength` (read at +2), then the full descriptor (pool, kept at +0x80).
   Configuration string printed.
4. `USBD_ParseConfigurationDescriptorEx` (first interface), `USBD_CreateConfigurationRequestEx` for that single interface (alternate setting 0). The driver
   validates the endpoint list **before** submitting, by `bNumEndpoints`:

| bNumEndpoints | Required endpoints (all bulk) | Else |
|---|---|---|
| 2 | EP1 OUT (0x01) 64 B, EP1 IN (0x81) 64 B | fail with 0xC0000182 (`STATUS_DEVICE_CONFIGURATION_ERROR`) |
| 3 | EP1 OUT 512 B, EP1 IN 512 B, EP6 IN (0x86) 512 B | same |
| 4 | EP1 OUT 512 B, EP1 IN 512 B, EP6 IN 512 B, EP8 IN (0x88) 512 B | same |

   So the 3/4-endpoint layouts only start in **high-speed** configuration; the 2-endpoint layout is the full-speed layout.
5. `MaximumTransferSize = 0x1000` on every pipe; `+0xA8 = 0x1000`.
6. `SELECT_CONFIGURATION` submitted; configuration handle saved at +0x7C.
7. Pipe slots (pipe index = endpoint order in the interface descriptor):

| Slot | 2-EP | 3-EP | 4-EP | Use |
|---|---|---|---|---|
| +0x8C | pipe 0 (EP1 OUT) | pipe 0 | pipe 0 | command OUT |
| +0x88 | pipe 1 (EP1 IN) | pipe 1 | pipe 1 | command IN |
| +0x90 | none | pipe 2 (EP6 IN) | **pipe 3 (EP8 IN)** | scan data IN (ReadFile) |
| +0x9C | none | none | pipe 2 (EP6 IN) | stored, never used |
| +0x94 | none | none | none | "write" pipe, never assigned |

Nothing else: **no SET_INTERFACE, no vendor request, no pipe reset or CLEAR_FEATURE, no SET_CONFIGURATION other than the one inside
SELECT_CONFIGURATION (configuration value taken from the descriptor, i.e. 1), no EEPROM or PIC traffic.** Everything the scanner needs after
that is sent by the DLLs through the IOCTLs below.

StopDevice (`10692`): if asked to, submit `SELECT_CONFIGURATION` with no configuration (unconfigure, 0x3C-byte URB), free the saved descriptor.
RemoveDevice (`1033E`): free the name, detach, delete.

### 4.4 IOCTLs (`123B2`) **[V]**
`CTL_CODE(FILE_DEVICE_UNKNOWN, 0x800+n, method, FILE_ANY_ACCESS)`. "In"/"Out" = input/output buffer length. `STATUS_INVALID_PARAMETER` here is
the signal "pass the IRP to the lower driver". Behaviour in the corrected form below; the earlier table is host-stack.md §2.3.

| Code | n / method | Name | Input / output | URB, pipe | Return |
|---|---|---|---|---|---|
| 0x222014 | 5 BUFFERED | VENDOR_REQUEST | in: {u8 request @0, u16 wValue @2, u16 wIndex @4, u16 wLength @6, u8 dirIn @8, u8 data @9} | URB 0x17 (VENDOR_DEVICE); wLength bytes. OUT: wLength==1 -> `data`, otherwise a 0,1,2,... pattern is sent (from the Cypress sample). IN: the system buffer itself is the target, flags=1 (no short-ok) | status of the transfer, bytes in Information. **No check that the buffer holds wLength bytes** |
| 0x222018 | 6 BUFFERED | GET_CURRENT_CONFIG | none | none | success, 0 bytes |
| 0x22201C | 7 BUFFERED | ANCHOR_DOWNLOAD (0x200) | in 2 (u16 start address), Out = byte count | URB 0x17 OUT, request A0, 0x200-byte chunks, wValue = start + 0x200*i | needs `Irp->MdlAddress`, which a buffered IOCTL does not have: **a NULL dereference (bug check)** if ever called **[I]** |
| 0x222031 | 12 IN_DIRECT | RESET | none | `IOCTL_INTERNAL_USB_RESET_PORT` (0x220007) sent down | status of reset |
| 0x222054 | 21 BUFFERED | GET_CURRENT_FRAME_NUMBER | out >= 4 | URB 0x07 | 4-byte frame number |
| 0x222059 | 22 IN_DIRECT | VENDOR_OR_CLASS_REQUEST | **in must be 10**: {u8 dirIn @0, u8 type @1 (1 class, 2 vendor), u8 recipient @2 (0 dev, 1 iface, 2 ep, 3 other), u8 request @4, u16 wValue @6, u16 wIndex @8}; data = output MDL | URB function by (type, recipient): class 0x1A/0x1B/0x1C/0x1F, vendor 0x17/0x18/0x19/0x20; TransferFlags 2 (OUT) or 3 (IN, short ok); buffer = MDL; length = Out | status, Information = bytes transferred. Other type/recipient -> `STATUS_INVALID_PARAMETER` (and passed down) |
| 0x22205C | 23 BUFFERED | GET_LAST_ERROR | out >= 4 | none | last failing URB status (ext+0xAC) |
| 0x22206D | 27 IN_DIRECT | ANCHOR_DOWNLOAD (0x40) | in 2 (u16 address), data = output MDL | URB 0x17 OUT, request A0, 0x40-byte chunks | status. FX2 RAM download; not used by TLB/TLA/TLC |
| 0x222074 | 29 BUFFERED | GET_DRIVER_VERSION | out >= 6 | none | six zero bytes |
| 0x222084 | 33 BUFFERED | SET_FEATURE | in must be 4 | sends a SET_FEATURE_TO_DEVICE URB (0x0D) | **always `STATUS_UNSUCCESSFUL`** |
| 0x222088 | 34 BUFFERED | PPB_READ | out <= 0x200 | URB 9 bulk IN on slot +0x88, flags 3, buffer = `Irp->UserBuffer` | status, Information = bytes read |
| 0x22208C | 35 BUFFERED | PPB_WRITE | in <= 0x200 | URB 9 bulk OUT on slot +0x8C, flags 2, buffer = SystemBuffer | status |
| **0x222090** | 36 BUFFERED | **PPB_TRANSACT** | in <= 0x200 (command), out <= 0x200 (reply) | write as above, then read as above, same IOCTL | Information = bytes read; a failed write returns before the read. Pipe slot 0 -> `STATUS_INVALID_PARAMETER` |

Any other code -> `STATUS_INVALID_PARAMETER`, passed down. Length > 0x200 or a missing pipe slot -> `STATUS_INVALID_PARAMETER` too (also passed down).

**Timeouts and errors (`11E70`) [V]:** every URB the driver sends waits at most **32 s** (relative timeout -320,000,000 x 100 ns; the same
constant appears in Kaufman's source). host-stack.md says 50 s: that number is the (positive, hence absolute and already expired) timeout of the
port-reset helper `1059E`, which therefore does not really wait. On timeout the pipe is aborted (URB 2) and the call returns `0xC0000103`-class
(`status | 0xC0000001`). A negative URB status is stored in ext+0xAC and the IRP fails with 0xC0000001 (the real USBD code only through GET_LAST_ERROR).
Pipe recovery inside the ring path is as host-stack §2.3 describes: stall -> `SYNC_RESET_PIPE_AND_CLEAR_STALL` (URB 0x1E, `10816`); failure -> port
reset (`1059E`); failure -> abort pipe (`106DA`).

### 4.5 ReadFile / WriteFile **[V]**
* **WriteFile**: queued, then `11634` sees slot +0x94 == 0 and completes `STATUS_NO_SUCH_DEVICE` (0xC000000E). Unusable.
* **ReadFile** (direct I/O, `11634` StartIo, completion `11290`): the header/ring protocol of host-stack.md §2.4 (0x38-byte header, N slots,
  up to 16 partial MDLs of <= 0x5000 bytes per slot, event, stop flag) is confirmed. Ring errors: no free slot -> 0xC0000231 with overflow flag;
  slot bookkeeping failure -> 0xC0000232; MDL map failure -> 0xC000009A. Completion routine re-arms the slot's URBs and signals the user event when the
  fill reaches the trigger count. One detail to re-check: the data pipe reset URB (`10816`) is issued when an interlocked flag shows a previous
  read has run, so "before every new ReadFile" in host-stack.md is probably "from the second ReadFile on" **[I]**.
* **Cancelling a ReadFile [V, confirmed by matched source]:** a cancelled read frees all of its sub-IRPs, URBs and MDLs and completes the
  IRP with `STATUS_CANCELLED`; it does not report an allocation failure.

---

## 5. Differences from our first, experimental loader

That loader (a guessed sequence with a clean-room stage-1) was tried once on hardware and failed to come up. It is no longer in the
repo; it is kept for reference in the gitignored `work/experimental-loader/`. Our real loader will be designed from the decompiled
original. The table records how the two differed.

| Aspect | Original `F235Ldr.sys` | Ours | Consequence |
|---|---|---|---|
| CPUCS write | two OUT `A0`: wValue 0x7F92, then 0xE600 | only 0xE600 | 0x7F92 is the AN21xx address; harmless on the FX2 boot ROM (the original works), skipping it is right |
| Reset-hold before stage-1 | `Reset(1)` twice (once in StartDevice, once inside DownloadIntelHex between passes) | once | none |
| Transfer size | one transfer per hex record (<= 16 bytes), file order | `A0` 1023 B, `A3` 64 B | none functionally; ours is faster |
| Stage-1 image | Cypress Vend_Ax (4476 B at 0x0000..0x11EF): `A3`, `A4`, `A9`, ... | own 132-byte stub: `A3` only | ours can't read the EEPROM personality; theirs offers A2/A5..AC (PIC/I2C side) |
| Delay after releasing stage-1 | none | 50 ms `settle` | ours is safer on fast stacks |
| Personality / firmware choice | `A4(0xA1)` + `A9` (8 B) -> registry `PID_DID` -> hex file; `0xC2` = no firmware; unknown ID byte = `PknInit.hex` | firmware chosen by the user/allow-list; never reads the EEPROM; never loads `PknInit.hex` | we skip an EEPROM read (safe); we must not copy the `PknInit.hex` fallback |
| Verification | none | every byte read back before start | ours detects a broken stage-1 |
| Order | A3 pass, reset(1), A0 pass, reset(1), reset(0) | same split at 0x1B40 | identical |
| Error handling | first failing transfer aborts a pass, pass-1 error is masked by pass 2; failing final reset fails the PnP start | final reset error tolerated (device disconnects); any earlier failure aborts and leaves the firmware unstarted | ours is stricter |
| Waits | unbounded wait per transfer | host timeouts | ours cannot hang |
| After re-enumeration | nothing; the usb2 driver then starts (4.3) | nothing yet | we still owe: wait for 0F05:F135, SET_CONFIGURATION 1, interface 0 alt 0, endpoint map by `bNumEndpoints` (4.3) |
| Hex checksum | not checked | `ihex.rs` (not reviewed here) | n/a |

---

## 6. The "critical bug" on Vista and later (Kaufman's README)
Kaufman's README only says the 32-bit drivers "had a critical bug that prevented them from working on Vista or later" and points to a blog post
that is not in the repository. The code gives these candidates, in decreasing likelihood **[I]**:

1. **No `IRP_MJ_SYSTEM_CONTROL` handler** in `F235Ldr.sys` and in the three `*usb2.sys` (slot `+0x94` of the driver object is not written; **[V]**).
   The default handler fails WMI IRPs with `STATUS_INVALID_DEVICE_REQUEST` instead of passing them down. Kaufman's reimplementations of *both* drivers
   add a `DispatchWmi` that skips the stack location and calls the lower driver. That is the only structural change he made to both, and it is the only
   difference in dispatch tables that concerns an IRP class that Vista+ sends to every started device stack, so it is the best candidate.
2. **`IRP_MJ_POWER` -> PnP dispatch in the loader** (2.4). Power IRPs are sent to every devnode on Vista+ (D-state changes, sleep, shutdown);
   the loader would delete its device on `SET_POWER` and stall the power queue. Kaufman kept this mapping unchanged, so by itself it is evidently survivable, but the original
   is wrong here.
3. Speed of the stack (no delay between the stage-1 start and the first `A4`; 2.3).

The code does **not** show a bug in the scan path itself (F135usb2 goes through the Oney library for PnP/power); that part of the Kaufman rewrite
is a port to current WDK APIs (`ExAllocatePool2`, etc.). Verification would need his post or a Vista+ trace.

---

## 7. Corrections to earlier docs (also listed as merge items in the report)
* host-stack.md §2.3, last paragraph: per-URB timeout is **32 s**, not 50 s (50 s is the already-expired absolute timeout of the port-reset helper).
* host-stack.md §2.3: IOCTL 0x22201C (buffered, MDL needed) would crash, not just "look broken"; 0x222084 sends a SET_FEATURE URB and still fails.
* host-stack.md §2.2: with 4 endpoints the data pipe is **pipe 3 = EP8 IN**, pipe 2 (EP6 IN) is stored but unused; the driver demands exact endpoint addresses (EP1 OUT/IN, EP6, EP8) and sizes (64/512). Already in the table; add the addresses and the high-speed requirement.
* fx2-firmware.md §9.2: `Reset8051` is two transfers (7F92 then E600); `DownloadIntelHex` itself resets between passes, so a second `Reset(1)` precedes the stage-1 records; step 4's decision also covers `0xC2` (no download) and unknown ID byte (`PknInit.hex`, forbidden).

## 8. Third-party reference (read only)
`work/decomp/drivers/ref/FX35/`: Kyle Kaufman's FX35Loader / FX35USB (C/C++, WDK), including Walter Oney's GENERIC sources. The snapshot contains
**no licence file** and the README states none; the Oney files carry his book's sample-code terms. Treat it as reference only, copy nothing. It matches the original
nearly one-to-one for the loader (names, sequence, personality layout `DEVICE_PERSONALITY{id, VID, PID, rev, unk}`, `PAKON_GET_PERSONALITY 0xA9`,
`MAX_INTERNAL_ADDRESS 0x1B3F`) and for the usb2 IOCTL numbers (it has `static_assert`s on the same codes). Where it differs: adds `IRP_MJ_SYSTEM_CONTROL`
pass-through, uses `ExAllocatePool2`, ships its own firmware package/INFs, device type `FILE_DEVICE_USB` (same value 0x22), and logs.
