# `tlx.dll`: the top-level COM server, and the start-up path to the scanner

Scope: what `tlx.dll` (TLX COM Server 3.1, VC 7.1 + ATL 7.1, 32-bit, image base `0x10000000`) is,
how it picks a model backend, how a client session reaches the kernel driver, and the exact
device traffic of `InitializeScanner` up to "ready". Findings are in our own words. Evidence
tags: **[C]** read directly from decompiled code or data, **[I]** inferred. Addresses are
`module @ VA`. The raw device protocol is in `host-stack.md`; the TLB internals are covered
further in `scanner-control.md`. This file only restates them where the start-up order needs it.

The decompilation work files (not committed) are under `work/decomp/tlx/` (Ghidra exports,
type-library dumps, a compilable C++ reconstruction) and `work/decomp/tl/` (TLB).

---

## 1. Architecture

### 1.1 What tlx.dll is

`tlx.dll` is a thin façade. It is an in-process ATL server (`ThreadingModel = Both`,
ProgID `Tlx.TLXMain`, one coclass) that forwards every call to one of three model-specific
in-process servers (`TLA.dll`, `TLB.dll`, `TLC.dll`) **[C]** (`tlx.dll.101.rgs`).
**It never talks to the kernel driver for scanning.** The module has no `DeviceIoControl`
import or call, and its only `ReadFile` is inside the C runtime **[C]**. Its only device
access is three `CreateFileW` presence probes (§1.4), each closed immediately.

| Item | Value |
|---|---|
| Library | `TLXLib`, `{DEAE21C7-F1FF-407E-BC28-F907A2E2821A}`, v1.1, "tlx 3.1" |
| Coclass `TLXMain` | `{EA82986B-E47C-4C0F-97EA-FB50ED216D2E}` |
| Class names (vendor string table) | `CiTLXMain`, `CiTLAWrapper`, `CiTLBWrapper`, `CiTLCWrapper`, `CiConfigMain`, `CiErrorLog`, `CiNotifyThread`, `CiTLxEventSink` per backend |
| Registry | `HKLM\Software\Pakon\TLX`: `ProgramPath` (default `C:\Program Files\Pakon\TLX COM Server`), `SimulatorPresent` (default 0), `Version` (written at start). Missing values are created with their defaults, so the DLL writes the registry at first start **[C]** (`tlx @ 1000c0b7`, `1000125c`) |
| Log | `<ProgramPath>\Logs\PakonErrorLogTLX.txt` |

### 1.2 Interfaces (names from `Interop.TLXLib.dll` and the embedded type library)

| Interface | IID | Methods | Notes |
|---|---|---|---|
| `ITLXMain` | `{3CAEB4F2-1F27-4FAF-9948-562D3502B856}` | 3: `InitializeScanner(iInitializeControl, iSaveToMemoryTimeout)`, `GetAndClearLastError(iShort_IID, ...)`, `GetInitializeWarnings` | dual |
| `ILongOpsCB` | `{DDDCF399-7F80-4A56-8627-744C68625F0F}` | `CBAdvise(ICallBackClient*)`, `CBUnadvise`, `CBHelperNTS(op, status)` | client registers its callback here |
| `ICallBackClient` | `{1A2F6DDF-AAD8-40FB-BAAB-4FEE015ADCD5}` | `Awake(lOperation, lStatus)` | implemented by the client |
| `_ITLXMainEvents` | `{0B30DE8F-FDFA-40AE-85DF-FF18A07AB012}` | outgoing dispinterface | connection point, used by .NET clients |
| `IScanPictures` | `{AC3017C5-F047-4F45-BE66-3F7F5E4D3114}` | 25 | scanning, film drive, lamp, scanner info |
| `ISavePictures` / `1` / `2` / `3` | `{17219B13-...}` / `{EE563E47-...}` / `{E12FC74C-...}` / `{2F35CA6A-...}` | 38 / 2 / 4 / 5 | roll and picture bookkeeping, `SaveToDisk`, `SaveToClientMemory` |
| `IScanPictures2` | `{FBA1A881-76CC-41E3-AEED-04B02CE21C5B}` | 1 (`ImportFromFile2`) | |
| `ICalibrationWizard` | `{EDB9A2A4-DDA2-4385-869E-A3E404E882B1}` | 26 | calibration. Forbidden territory, see §3 |

Full method signatures are in the `Interop.TLXLib.dll` assembly and in `host-stack.md` §8.
Each `TLX` interface method is a forwarder: it looks up the selected backend wrapper and calls
the same vtable slot. If no backend was selected yet it fails with `EC_ScannerNotInitialized`
(10) and an `AtlSetErrorInfo` error object **[C]**.

### 1.3 Backends and the call interface tlx uses

Each backend exports one coclass `TLAMain` (the same name in all three libraries) with the same
set of interfaces. The IIDs differ per library, except that `ISavePictures` in TLB shares the TLA
IID. Backend CLSIDs **[C]** (`tlx @ 100020c3..10002343`):

| Backend | Class `TLAMain` CLSID | Device | Model |
|---|---|---|---|
| TLA | `{8DDDFE2E-EF6D-46A6-821B-4D3EE6380B3B}` | `\\.\Loopback` | F-235 (and the simulator) |
| **TLB** | `{52B5538B-7926-40AD-9DBE-810228E147AD}` | `\\.\Pakon135` | **F-135 and F-135 Plus** |
| TLC | `{6449DE65-60A9-4A45-A3A1-337F5E6B41E0}` | `\\.\PakonX35` | F-335 |

`CoCreateInstance(CLSID, NULL, CLSCTX_INPROC_SERVER, IID_ILongOpsCB)` creates the backend. Then
tlx queries nine more interfaces on it and stores them in a 0x30-byte wrapper object per backend:
`ITLAMain` (`+0x10`), `IScanPictures` (`+0x14`), `ISavePictures` (`+0x18`), `IScanPictures1`
(`+0x1c`), `ISavePictures1` (`+0x20`), `IScanPictures2` (`+0x24`), `ISavePictures2` (`+0x28`),
`ICalibrationWizard` (`+0x2c`), with `ILongOpsCB` at `+0x08` **[C]**. A failed `QueryInterface`
reports a numbered error (`EC_QueryInterface*`, 11004..11024 and 12103..12108) and the
connection fails. Finally tlx registers its own `Awake` sink (`CiTLBEventSink`, 0x10 bytes) with
`CBAdvise` on the backend. The sink maps backend hardware-status words onto the common
`HARDWARE_CB_*` bit layout for operations 12 and 13 (`WTO_HardwareProgress` / `WTO_HardwareError`)
and passes the rest through unchanged. The TLB and TLC maps differ, the TLA map is the identity
**[C]** (`MapTlbHardwareStatusToTlx`, `MapTlcHardwareStatusToTlx` in the reconstruction).

The backend's own `ITLAMain::InitializeScanner` takes a third argument,
`i_uiSaveToSharedMemorySize`. tlx always passes 0 **[C]** (`tlx @ 100042a3`).
The TLB wrapper also rejects `ForceCorrections` with the focus flags (`CALIBRATE_Focus`,
`CALIBRATE_FocusAdvanceFilm`) and does not implement the film-guide, pressure-roller, APS
retract and filter-wheel methods (the F-135 has none) **[C]**.

### 1.4 How a backend is chosen

Selection is by **device-node presence only**. tlx does not read USB descriptors, `bcdDevice`
or PIC addresses. `CiTLXMain::bInit` (`tlx @ 1000bc6b`) runs when `InitializeScanner` is first
called and a backend is not yet selected:

1. If `CiTLXMain` already has a selected backend (`+0x5c`), return success. Initialisation is
   idempotent.
2. **Module guard.** Scan all processes (`EnumProcesses`, `EnumProcessModules`) for a loaded
   module whose path contains one of two fixed strings, `PakonImau` or
   `FirmwareLoaderComxxxooo899`. On a hit, fail with `EC_ProcessAlreadyLoaded` (22) naming the
   module. The intent is plainly "refuse to run while the firmware loader (or a second copy of
   the imaging library) is loaded in another process" **[I]**. As shipped, neither string matches
   a real module (the real names are `PakonIMAu.dll` and `FirmwareLoaderCom.dll`, and the
   comparison is case-sensitive), so the guard is inert **[C]** (`tlx @ 1000200d`, `10001eb1`).
3. Create the three wrappers.
4. **TLA first.** `CiTLAWrapper::Connect(skipProbe = SimulatorPresent & 1)`. Unless the simulator
   flag is set, it does `CreateFileW(L"\\\\.\\Loopback")` and closes the handle at once. If that
   fails it returns **2** (not present). Otherwise it creates and wires the backend (§1.3).
5. **Then TLB.** Same, with `\\.\Pakon135`, no simulator bypass.
6. **Then TLC.** Same, with `\\.\PakonX35`.
7. The `Connect` result code per backend: **0** = connected, **1** = device present but COM
   setup failed (error 25, stop: no further backend is tried), **2** = device node absent (try
   the next). If all three return 2, the error is `EC_NoScannerDetected` (11000) (`tlx @ 1000bc6b`).
8. On success the selected wrapper is stored and the other two are destroyed.

All three `CreateFileW` probes use the same arguments: access `GENERIC_READ|GENERIC_WRITE`
(`0xC0000000`), share `FILE_SHARE_READ|FILE_SHARE_WRITE`, `OPEN_EXISTING`, flags
`FILE_FLAG_OVERLAPPED|FILE_ATTRIBUTE_NORMAL` (`0x40000080`) **[C]**
(`tlx @ 10003db6`, `10005bcc`, `~10007a..`). The kernel driver counts opens only, so the open
and close have no USB traffic.

**Which one serves the F-135 Plus.** TLB. The chain of facts, all **[C]** from the INF and the
drivers:

| Stage | Hardware ID | Bound to | Result |
|---|---|---|---|
| Power-up (blank FX2 or "personality" EEPROM) | `USB\VID_0F05&PID_F235&REV_AA07` | `F235Ldr.sys` | loads `Pakon7.hex` into FX2 RAM (INF value `F235_AA07`) |
| After firmware start (re-enumeration) | `USB\VID_0F05&PID_F135&REV_0002` | `F135usb2.sys` | creates `\DosDevices\PAKON135` |
| (F-335 equivalent) | `PID_F335 REV_0002` | `FX35usb2.sys` | `\DosDevices\PAKONX35`, `Pakon8.hex` for `AA08` |
| (F-235 equivalent) | `PID_F235 REV_AA05` loads `Pakon5.hex` | `F235usb2.sys` | `\DosDevices\LOOPBACK` |

The F-135 and the F-135 Plus therefore look identical to tlx. The distinction (motor PIC at
node `0x44` for the Plus, `0x24` for the F-135; EEPROM scanner type 1351 or 1350) is made inside
TLB (§2, step 7).

### 1.5 Threads and callbacks

* **Client threads** call straight into the wrapper. There is no tlx-internal serialisation.
* **`CiNotifyThread`** (one thread, priority −1, started by `InitializeScanner` after a
  backend is connected): every 100 ms it asks the error log whether a new entry is pending and,
  if so, fires callback operation 41 (`WTO_TLXError`) with status 0 through the connection
  point. It is stopped by an event pair (`tlx @ 10001d98..10001e0d`) **[C]**.
* **Callback path.** The backend calls the tlx event sink (`Awake`), which calls
  `CiTLXMain::OnScannerEvent`, which fires the client's `Awake(op, status)` (the
  `ICallBackClient` given to `CBAdvise`, and the `_ITLXMainEvents` connection point). The
  `CBAdvise` return value is a cookie equal to the object pointer. Only one client may advise
  (a second call is `EC_CBAdviseAlreadyCalled`, 20) **[C]**.
* **Backend threads** (TLB): the worker threads are described in §2.
* Operations in the `WORKER_THREAD_OPERATION` enum: 0 `WTO_InitializeProgress`,
  1 `WTO_InitializeError`, 2..11 `WTO_FirmwareUpdate{Aps,Ccd,Dx,Lamp,Motor}{Progress,Error}`,
  12/13 hardware progress/error, 40 `WTO_TLXProgress`, 41 `WTO_TLXError`. Progress values:
  `WTP_ProgressStart` 1000, `WTP_ProgressEnd` 2000, `WTP_ProgressComplete` 3000 **[C]** (type library).

### 1.6 Path to the kernel driver (all in TLB for the F-135)

| Step | Call | Detail | Evidence |
|---|---|---|---|
| Open | `CreateFileW(L"\\\\.\\Pakon135", 0xC0000000, 3, NULL, OPEN_EXISTING, 0x40000080)` | Opened lazily on the first packet, handle shared in one object, reopened after any failure | `TLB @ 10008460` |
| Command transaction | `DeviceIoControl(h, 0x222090, in, in[1]+2, out, 0x40, &n, &ov)` | The "PPB" packet. Overlapped; completion waited 2000 ms; on error the handle is closed | `TLB @ 10008530` |
| EEPROM / vendor requests | `DeviceIoControl(h, 0x222059, ...)` | 10-byte input header plus data buffer, see `host-stack.md` §6 | `TLB @ 10015d80` |
| Scan data | `ReadFile(h, ring, ringBytes, ..., &ov)` | A single long overlapped read on a page-aligned ring with a 0x38-byte header; completes only on stop or error, `ERROR_IO_PENDING` is the normal return | `TLB @ 10028af0`; layout in `host-stack.md` §2.4 |
| Close | `CloseHandle` | at exit and after a failed transaction | `TLB @ 100084d0` |
| `WriteFile` | not used (the driver rejects it) | | `host-stack.md` §2.4 |

The only IOCTL codes used by TLB are **`0x222090`** (PPB_TRANSACT) and **`0x222059`**
(vendor/class request). No other IOCTL, in particular not the FX2 RAM download pair
(`0x22201C`, `0x22206D`), is reachable from TLB or TLX **[C]**.

---

## 2. `InitializeScanner` to ready: the transaction sequence

`InitializeScanner(control, timeoutMs)` returns as soon as the work is *queued*. The client sees
the progress through `Awake(op, status)`. All device traffic below happens on TLB's own
threads. "PPB" means one `0x222090` transaction (an EP1 packet out, one reply of up to 64
bytes back). Packet formats are `host-stack.md` §3.1. Hex bytes are `type len addr ...`.
The control word bits: `1` progress as percent, **`2` firmware update (forbidden)**, `4` motor
self-test, `0x20000000` report Dmin as Tmax, `0x40000000` C# client, `0x80000000` focus board
connected.

### 2.1 Client-visible sequence (tlx, no packets)

| # | Where | Action |
|---|---|---|
| 1 | client | `CoCreateInstance(TLXMain)`, `CBAdvise(callbackObject)` |
| 2 | tlx | `InitializeScanner`: config (§1.1), log file, module guard, probes, backend creation (§1.4). Failure gives `E_FAIL` with an error object whose text is the short code |
| 3 | tlx | start `CiNotifyThread`, forward to the backend with timeout and 0 |
| 4 | TLB | returns `S_OK` once its worker thread is created |

Error codes visible here: 22 module loaded, 25 previous error, 141 out of memory, 11000 no
scanner, 11001..11024 and 12103..12108 per-backend COM failures.

### 2.2 TLB worker (`FuncInitializeScanner`, `TLB @ 100341b0`)

TLB runs this on a new thread (`CoInitialize`, then):

* Creates four manual-reset events (`EventScanPacketReady`, `EventScanWriteToDisk`,
  `EventScanCalibrate`, `EventSaveToClientMemory`).
* Reads `HKLM\Software\Pakon\TLB` (`ProgramPath`, `HiResPath` and sizes, test flags).
  `HiResPath` must start with a drive letter and the megabyte limits must be sane (`≥ 1000`
  total), else the init fails with an "invalid parameter" error naming the value **[C]**.
* Opens the hi-res buffer file system, loads `DMLDICELib.dll` (Digital ICE) if present.
* Constructs `CiScanner` and calls `CiScanner::bInit` (`10028c40`), which calls
  `CiCmdComm::bInit` (`100080e0`) and so **creates the PPB poll thread** (`uiDriverPollPPB`,
  `1002eb70`, stack 0x1000) with the poll event `m_hDriverEventPollPPB`.
  The poll thread starts **paused**. `CiCmdComm::bInit` waits for it to announce itself:
  up to 60 × 50 ms = **3 s**, else `EC_WorkerThreadStartTimeout`. After `bInit` returns, the
  scanner object clears the pause flag. The poll thread then performs the whole hardware init
  (§2.3) **[C]**.
* The worker then sits in `bClientCallBackLoop` (`100326a0`), a queue that turns internal
  results into client callbacks. An internal "init part 1 done" message (op 0, status `−1`)
  triggers `CiScanner::bInit3` (§2.4). An internal failure message (op 0, status `−2`) makes it
  send `WTO_InitializeError` (1, 3000) to the client and stop. The loop's wait has no timeout.

### 2.3 Hardware init on the poll thread (`CiScanner::bInit2 @ 10028d30`)

The USB driver (`F135usb2.sys`) is already running and the FX2 firmware (`Pakon7.hex`) is
already loaded. **tlx and TLB never load or wait for the FX2 firmware**: they have no
re-enumeration handling. The FX2 firmware load is done by `F235Ldr.sys` at plug-in, and the
host software simply fails with "no scanner" (§1.4 step 7) if `\\.\Pakon135` does not exist yet.
The first transaction below also is the first time TLB opens the device. A client that starts
before the re-enumeration finishes must retry.

| # | Transaction | Detail | Timing, retry |
|---|---|---|---|
| 1 | open `\\.\Pakon135` | lazily, in `bDrvOpen` | single attempt |
| 2 | PPB COMMAND to FX2 | `04 03 10 00 85` (clear FX2 status) | each PPB packet: wait ≤ 2000 ms; busy: retry up to 3 times; then poll STATUS (`03 01 <addr>`) up to 44 times |
| 3 | PPB WRITE to FX2 | cmd `0x8F` = 0 (PA2 low, no focus board). Only with the control bit `0x80000000` is it set to 1, followed by a 100 ms sleep and a probe of node `0x28` (PicF), then back to 0 | |
| 4 | PPB COMMAND probe | `04 03 44 00 00`, up to twice (a type-7 reply with code 0 = present). If answered: Plus, PicM = `0x44`, PicL = `0x40`, done | `bDrvFindPicControllers @ 1000afd0` |
| 4b | (not on a Plus) | The original probes `0x46` (**a bootloader address**), then `0x24`, then `0x26`. An answer at `0x24` means F-135 (PicM `0x24`, PicL `0x20`) and calls a config "set F-135" routine. Our driver must stop after `0x44` and `0x24` (`host-stack.md` §3.2) | |
| 5 | EEPROM read | `bReadEEPromToRegistry @ 10016a90`: vendor requests `0xA4` (select I2C device 2) and `0xA2`/`0xA9` reads in ≤ 32-byte pieces of the sections at EEPROM offsets `0x0000` (backup `0x0400`) and `0x0800` (backup `0x0A00`), CRC-32 checked, copied into the TLB registry config. A blank or bad-CRC EEPROM sets `INITIALIZEW_EEPROM_BLANK` (1) or `INITIALIZEW_EEPROM_CHECKSUM_BAD` (2), readable through `GetInitializeWarnings`. **Read-only** (`host-stack.md` §11.3) | |
| 6 | PPB READ FX2 reg 3 | `01 03 10 02 03` then possibly fetch with cmd 7: FX2 firmware version (hi, lo) | |
| 7 | `bUpdate(0, 1)` (resume check) | If the retry record in the config is clear (normal), this sends **PPB COMMAND `04 03 44 00 00`** (PicM presence) and, **when PicM answers, PPB WRITE to PicM (`0x44`) cmd `0x97` = 1** (plus the post-write STATUS poll), then returns success without searching for files. See §2.5 | `CiFirmware::bUpdate @ 1001c3e0` |
| 8 | `bUpdate(PicL, control & 2)` and `bUpdate(PicM, control & 2)` | With control bit 2 clear: no packet at all, immediate success. With bit 2 set: firmware search and flash (§3, **forbidden**) | |
| 9 | log line | "USB x,y PicL x,y PicM x,y": nothing on the wire. The PIC versions come from the earlier info reads (`bDrvGetDevInfo`: WRITE cmd 3 = 1 then READ 12 bytes through cmd 7) | |
| — | back in `CiScanner::bInit2` | loads `PakonImau.dll` (host imaging library, nothing on the wire) and initialises the colour pipeline | |
| 10 | ResetFifos | PPB WRITE FX2 `0x84` = 2, PPB COMMAND PicL `0x8A` | |
| 11 | lamp thresholds | PicL `0x8F`, `0x8C`, `0x8B`, `0x8D` (4-byte writes), optional `0x8E` (only when `UseTemperatureSetpoints`), then `0xD0` = 0 and `0xD1` = 1 (`bDrvInitLampTemperatures @ 1002d190`) | values from registry/EEPROM, `scanner-control.md` §5 |
| 12 | internal message | `bSendClientCallBack(0, −1)`: "init part 1 done" | |

### 2.4 Part 2 on the worker thread (`CiScanner::bInit3 @ 1002e910`)

| # | Transaction | Detail |
|---|---|---|
| 13 | "bDrvInitCcd" | PicL `0x87` = 0, LampOn then LampOff (PicL `0x80`, `0x81`, `0x82`, then `0x80` = 0), PicL `0x89` = 0, FPGA window (PicM `0x82` regs 4, 5, 6 = offset `0x3E`, height 2000, integration `0xFFD`), FPGA regs 1/2/3 = 0, reg `0x0A` = `0x400`, AFE (PicM `0x84`) reg 0 = `0x78`, reg 1 = `0x80` |
| 14 | motor stop | PicM `0xA2` (COMMAND) |
| 15 | optional motor self-test (control bit 4) | wait 1000 ms (the clock starts at the stop), read PicM `0xEF` (bit 0 must be 0), PicM `0xA5` = 0x7FFE (Plus) or `0x251C` (F-135), PicM `0xA0` (run), wait 200 ms, read `0xEF` (bit 0 must be 1), PicM `0xA2` (stop), 1 ms. **Spins the film motor.** Do not use it in a safe client |
| 16 | reset PIC errors | `bResetAllPicErrors` (PicL/PicM interrupt-clear writes, cmd 6) |
| 17 | client callbacks | `Awake(0, 2000)` (`WTP_ProgressEnd`), then `Awake(0, 3000)` (`WTP_ProgressComplete`): the scanner is ready. The status LED is not changed on success |

On failure of any step the worker reports the error, calls `bDrvSetLed(4)` (an LED code,
probably the "blinking red" error state of `host-stack.md` §9 **[I]**) and sends
`WTO_InitializeError` **[C]** (`TLB @ 100341b0`, `1002eb70`). Step 16 is the "reset all PIC
errors" helper; I read the exact packets as the interrupt-clear writes of `host-stack.md` §3.3
but did not re-verify them here **[I]**.

### 2.5 Details worth knowing

* **Idle polling after init.** The poll thread waits on its event for 200 ms (1 ms while the
  mode is "scanning"), then reads the FX2 host status byte (`03 01 10`), and only when bit 7 is
  set reads the PIC interrupt registers (`host-stack.md` §3.4). So an idle session produces one
  EP1 STATUS exchange about every 200 ms.
* **Timeouts and retries summary.** PPB transaction 2000 ms; busy or comm-error retry 3 times;
  post-write STATUS polling ≤ 44; PIC discovery 2 tries per address; poll-thread start 3 s;
  worker callback queue unlimited. There is no timeout and no retry on `CreateFile` in the
  start-up path: the scanner must already be enumerated as `0F05:F135`.
* **New finding: PicM cmd `0x97` = 1 on every normal init** (step 7). In `bUpdate(0, 1)`, if
  the PicM node answers, TLB writes this one byte and sets an internal flag so the write is
  not repeated, before testing for a pending interrupted update. The original table
  (`host-stack.md` §3.3) lists `0x97` only under PicL "written after a firmware update". The
  decompilation shows it goes to the **motor** PIC address (`CiCmdComm +0x130`) at every init
  **[C]** (`TLB @ 1001c3e0`, the branch after `FindPicController`). Its meaning is unknown
  (candidate: "application is running OK, clear the update-pending flag") **[I]**. It is in the
  observed-from-original category and not on the forbidden list. A capture of one TLXClientDemo
  start-up should confirm it; until then our driver should not send it.
* **TLXClientDemo** (the simplest client, `TLXClientDemo.exe`) runs this session: `CoInitializeEx`,
  create `TLXMain`, `CBAdvise`, `InitializeScanner(1 or 3, 20000)`, wait for the
  "Scanner Initialized" callbacks, `GetScannerInfo000` and friends for the model, serial and
  hardware version, then `ForceCorrections` + `ScanPictures` (+ "Lamp Warm Up", "Scanning",
  "Finished Scanning" progress), `SaveToDisk` or `SaveToClientMemory`, `AdvanceFilm`, `ScanCancel`.
  The string table confirms those menu actions and messages **[C]**; the exact call order is
  **[I]**.

---

## 3. Forbidden operations reachable from tlx

Everything in `host-stack.md` §7 applies. This section lists exactly how each is reached
**from the COM server**, so a client or our own tool can avoid it.

| Reached through | Condition | What goes on the wire |
|---|---|---|
| `ITLXMain.InitializeScanner` | `iInitializeControl & 2` (`INITIALIZE_FirmwareUpdate`) **and** a `Config\Firmware\{NL,NM,PL,PM}<hw><ver>.HEX` newer than the PIC's version exists | PIC bootloader entry (cmd `0x0A` word `0x5500`, then `0x01`/`0x0D`; or cmd `0x25`), then writes to bootloader nodes `0x42`/`0x46`/`0x22`/`0x26` (erase/program/verify), then `0x0A {0,0xAA}` commit. Progress callbacks `WTO_FirmwareUpdate*` (2..11) |
| `InitializeScanner` with the control bit clear | **a previous update was interrupted** (config `FirmwareLoadRetry` non-zero **and** `FirmwareLoadRetrySerial` equal to the scanner serial) | `bUpdate(0)` resumes: it re-probes the PIC and, if the PIC does not answer at the application address, behaves like an update request for that PIC: bootloader entry and flash. On a clean install both values are 0, so this path stays closed |
| `InitializeScanner` with `INITIALIZE_FocusBoardConnected` | bit `0x80000000` | PicF (node `0x28`) probe; not a write to flash, but it toggles FX2 PA2 and addresses an unexpected node. Do not use |
| `ITLXMain.InitializeScanner` with `INITIALIZE_MotorSelfTest` | bit 4 | runs the film drive for 200 ms at full speed. Not destructive, but physically moves film |
| `ICalibrationWizard.CalibrationPutEEProm`, `CalibrationPutIdentification` | any call | vendor requests `0xA4` + OUT `0xA2`/`0xA9` to I2C device 2: **overwrites the calibration EEPROM** (`host-stack.md` §7 F6). The rest of the wizard (`CalibrationBegin`, `...Put*` light/DPI/matrix calls, `CalibrationAcquire`, `CalibrationFocus`, stepper test) changes registry state, drives the lamp and motor, or moves the focus board: avoid the whole interface. `CalibrationEnable(license)` is a licence-string gate **[I]** |
| `IScanPictures.AdjustMotorSpeed` | any call | rewrites the "Adjust" EEPROM section (`bWriteEEPromAdjust`, `host-stack.md` §11.3) |
| `IScanPictures.FilmTrackTest(bDxPotsAdjust, ...)` | any call | PicL `0x94` DX-sensor potentiometer writes (probably non-volatile) |
| `IScanPictures.ResetFactoryDefaults` | any call | registry reset, unverified whether it also writes the EEPROM; treat as unsafe |
| `IFWLoaderMain` (`FirmwareLoaderCom.dll`) | not reachable from tlx; it is a separate COM server | `LoadFirmware`, `SetPersonality`, `EraseEEPROM`: the FX2 boot-EEPROM writer (vendor `0xA4` select device 1) and PIC flashing |
| The three RAM-download IOCTLs (`0x22201C`, `0x22206D`) and the raw vendor-request IOCTL `0x222014` | not used by tlx or TLB | FX2 RAM write through request `0xA0`. Only the loader driver (and a host-side firmware loader like ours) does this |

**Statement for our driver**: of the traffic in §2, the only operations our tool needs (and may
send) are steps 2 to 6, 10 to 16 (without the optional self-test), the idle STATUS polling, and
read-only EEPROM access. It must skip the `04 03 46/26 00 00` bootloader probes and the PicM
`0x97` write until a capture confirms the latter.

---

## 4. Corrections to `host-stack.md`

| Where | Correction |
|---|---|
| §1 module map row `tlx.dll` | tlx probes **three** device names in the fixed order `\\.\Loopback` (TLA), `\\.\Pakon135` (TLB), `\\.\PakonX35` (TLC); the Loopback probe is skipped when the registry value `SimulatorPresent` bit 0 is set. It also runs a process scan for two module-name fragments before choosing (inert as shipped) |
| §1 | the probe handle is opened with `FILE_FLAG_OVERLAPPED` (`0x40000080`), like TLB's |
| §3.5 step 1 | TLB does not open the device at the start of init; `bDrvOpen` is lazy and is first reached from `bInit2` |
| §3.3, `0x97` | see §2.5: PicM `0x97` = 1 is also sent on every normal init (`bUpdate(0,1)`), not only after a flash |
| §11.1 | agreed. Additionally the probe in `bUpdate(0, 1)` is a presence probe of the **application** PicM address. It does not involve bootloader addresses unless a retry record is pending |
