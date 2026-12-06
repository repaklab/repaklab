# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

`pakon-fx35`: an open-source, cross-platform (Windows 11, Linux, macOS) user-space driver for Kodak Pakon F-X35 film scanners, F-135 / F-135 Plus first. The original software only runs on Windows XP. It is written in Rust (`crates/pakon-fx35` library, `crates/pakon-fx35-cli` binary `pakon-fx35`) on top of `nusb`.

Two strands of work:
- **Reverse engineering** of the original stack (kernel drivers, Cypress FX2 firmware `Pakon7.hex`, COM server DLLs), with findings in `docs/re/`. Since 2026-12-05 this includes a decompilation: byte-for-byte matching rebuilds of the four `.sys` drivers (Windows XP DDK) and of `Pakon7.hex` (reassemblable 8051 asm), and compilable, non-matching C++ of `tlx`/`TLA`/`TLB`/`TLC.dll` (matching them is only a stretch goal).
- **The driver**, written from the protocol documentation in `docs/re/`, never copied from decompiled code.

## Safety (the scanner is real and irreplaceable)

- Only send requests observed from the original software. Never send PIC-flash, PIC-bootloader or EEPROM-write traffic: the forbidden list is `docs/re/host-stack.md` §7. Never load `PknInit.hex`. Never run `FirmwareLoader.exe` or other Kodak binaries on the host.
- **Hardware access is for the main session only, with the user present.** Subagents never open, enumerate or send anything to USB devices.
- Firmware loads go to RAM only. The loader is being redesigned from the decompiled original (`work/decomp/drivers/F235Ldr/`); the first, guessed attempt is kept out of the repo in `work/experimental-loader/` for reference only.
- Only commit what we are keeping: no guesswork, no decompiled code.

## Legal

- Kodak binaries and firmware are never redistributed. `original/` (the user's copy of the driver ISO, extracted) is gitignored; the tool reads firmware from the user's own copy.
- Decompiled or rebuilt Kodak code is a derivative work: it lives only under `work/decomp/` (gitignored), never in `crates/` or `docs/`. `docs/re/` holds findings in our own words (behaviour, request codes, tables, addresses).

## Layout

- `crates/pakon-fx35/src/`: `ids.rs` (USB IDs, device states), `ihex.rs` (Intel HEX, file-order records), `firmware.rs` (allow-list of known firmware digests; refuses `PknInit.hex`), `stage1.rs` (our own 8051 stage-1, `A3` only), `loader.rs` (load plan as the original sends it, executor that holds the 8051 in reset on failure, firmware selection), `eeprom.rs` (read-only calibration-EEPROM backup: only vendor `A4` select and `A9` IN, no write path), `session.rs` (PPB command channel on EP1: packet builder/parser and a read-only probe; the transport can only send packets from its fixed allow-list), `session/init.rs` (stage-2 minimal init: fixed allow-listed writes in TLB's order, reg-6 acknowledge only with masks just read from reg 2, compile-time check against forbidden command bytes), `session/lamp.rs` (stage 3: TLB's non-motion set-up, lamp on with `bDrvInitCcd`'s values, bounded poll-and-acknowledge loop with TLB's thermal checks, lamp off always), `session/capture.rs` (stage 4 dark read: set-up without the lamp, FPGA acquire on/off, AFE dark gains/offsets, bounded bulk IN on EP6 0x86, start-of-line parsing, clean-up always).
- `crates/pakon-fx35/src/render/`: Kodak-style colour-negative rendering, our own code from docs/re/ansel.md: roll scene balance (pcode VM, feature engine, SFS, FOS, two SBA passes, setShifts, flesh), lens falloff with Kodak's exposure gate, auto tone (CNA, DRA, ContrastAdjust, CITRAS/AST; opt-in, `--kodak-tone`, because it does not match Kodak's output yet), SCPLut (identity by default to match Kodak's output, cause undecoded; `--kodak-scplut` builds it), ICC rpd.pf -> srgb.pf (our standard evaluation, not kodakcms.dll). Kodak data (dpi files, tables, profiles, small tables from the user's PakonIMAu.dll by SHA-256-checked offsets) read at run time from the user's install via `--kodak-install`; nothing Kodak embedded. Not done: noise reduction (PNR), Digital ICE, slide/B&W Kodak paths.
- `crates/pakon-fx35/src/usb.rs` (feature `usb`, default on): the only nusb code: `enumerate`, `Found`, `Link` (claimed interface 0), `UsbChannel` EP1, `UsbData` EP6, `UsbControl` control transfers, bounded waits. `cargo build -p pakon-fx35 --no-default-features` builds without nusb. The GUI design (Slint, v1 scope, milestones) is docs/design/gui.md.
- `crates/pakon-fx35-cli/src/main.rs` (no nusb dependency; USB goes through `pakon_fx35::usb`): `list`, `fw-info`, `load-firmware --firmware <hex> [--dry-run] [--verify]`, `eeprom-backup --out <dir> [--dry-run]`, `probe [--dry-run]`, `init [--dry-run]`, `lamp-test [--seconds N] [--dry-run]`, `dark-read [--lines N] [--out <file>] [--dry-run]`, `dark-cal [--out <dir>] [--dry-run]` (stage 5, `session/darkcal.rs`: AFE dark-offset search + fixed-pattern dark), `led-cal [--out <dir>] [--dry-run]` (stage 6, `session/ledcal.rs`: TLB's LED current search, duty-cycle rounds, bright fixed pattern; the only builder of PicL 0x81/0x82 and AFE gain packets; constants from the captured original: lamp clock 2083333.3 Hz, period 675, Base-8 window, settle in seconds; converges on hardware; `darkcal::Entry` parameterises both by resolution entry, Base 8 by default; both read the unit's Base-8 Offset from the calibration EEPROM at run time, read-only, `Entry::base8`), `scan --out <dir> [--res 16|8] [--film neg|pos|bw|bw-c41] [--max-seconds N] [--dry-run]` (stage 7, `session/scan.rs`, docs/design/session.md §11; modes in `session/mode.rs` with TLB's per-resolution/per-film values, `--res 4` and IR refused until an XP capture shows their packets; positive film's Kodak path not decoded (linear display); one strip, Plus only; no feed timeout: waits for film up to --max-seconds; Enter or Ctrl-C take the clean stop path; temperature band checked only when TLB checks it (PicL flag 0x08/0x10 or forced pass with 0x83 bit3); EEPROM offset/motor speed/NegMatrix read at run time (`scan::Unit`), corrections at Base 16, the captured scan order, marker checked on every line, image-based film start/end, stop path with LEDs off + motor stop on every path, never 0x91/0x92; front panel back to ready after a clean end; writes strip.raw (exactly as received, never corrected), scan.txt, strip.png, its dark_/bright_ tables, negmatrix.txt, then runs the framing), `frames <scan dir> [--tables <led-cal dir>] [--eeprom <eeprom-backup dir>] [--out <dir>] [--kodak12]` (offline, no USB; CLI `frames.rs` over the library's `frames.rs`: TLB's post-scan frame finding, docs/re/capture-scan.md §10; colour via `colour.rs`: TLB's 14-bit correction, density LUT 3500 log10(16383/x) and the unit's 3x10 NegMatrix to 12 bits, then our film-base/common-span display step, session.md §11.8; writes `frames/frame_NN.tif` 16-bit RGB positive 3000 x 2000, `frame_NN.png` 1/4-size previews, `frames.txt` rectangles), `session/replay.rs` (tests: init/setup/dark passes against run 4, Base-16 corrections against run 5, the scan against run-5 scan 1, a fake-device scan), `lamp-off [--dry-run]` (emergency/standard lamp off: currents 0, on-times 0, enable off, confirmed by 0x83 bit 4), `lamp-check-on [--current R,G,B] [--dry-run]` (lights the LEDs and leaves them on, for checks), `dx-diag [--set-thresholds] [--dry-run]` (`session/dxdiag.rs`: PicL data-EEPROM DX table via 0x0B/0x07, live guide-sensor readings via 0x93, and the guide-threshold step that led-cal also runs first: RAM-only 0x95 thresholds from the empty-gate readings, never EEPROM; 0x0B and 0x95 are not sent by the original, approved by the user), hidden `stage1-hex`.
- `docs/re/`: `fx2-firmware.md`, `host-stack.md`, and the decompilation write-ups (`drivers.md`, `tlx.md`, `scanner-control.md`). `docs/design/loader.md`: the loader design and its evidence. `docs/design/session.md`: the command transaction layer by layer, the probe, and stages 2-4 (init, lamp/poll loop, dark read on EP6).
- `original/` (gitignored): the driver ISO and its extraction under `original/iso/`.
- `work/` (gitignored): scratch, tool output, Ghidra projects (`work/ghidra/`), decompilation (`work/decomp/<area>/`), agent reports (`work/reports/`).

## Commands

Windows, Git Bash or PowerShell; Python 3 with `capstone`. Cargo is at `%USERPROFILE%\.cargo\bin\cargo.exe` (not on PATH in every shell).

```sh
cargo test                     # unit tests (no hardware)
cargo clippy --all-targets     # must stay clean
cargo build                    # target/debug/pakon-fx35(.exe)
target/debug/pakon-fx35 list   # main session only: touches USB
python -I work/fx2/scripts/fx2dis.py <in.hex> <outprefix>   # 8051 disassembler with FX2 register names
python -I work/ghidra/scripts/richhdr.py <pe file>          # PE Rich header: compiler/linker builds
```

## Tools (outside the repo, in D:\Tools)

- Ghidra 12.2: `D:\Tools\ghidra_12.2_PUBLIC` (needs Java 25: `support/launch.properties` points at `D:\Tools\jdk-25.0.5.1+2`). Headless: `"/d/Tools/ghidra_12.2_PUBLIC/support/analyzeHeadless.bat" <projDir> <name> -import <file> -overwrite -scriptPath "D:/Projects/pakon/work/ghidra/scripts" -postScript ExportDecomp.java <out.c>`. One process per Ghidra project at a time: give each agent its own project dir under `work/ghidra/`.
- New tools go in `D:\Tools\<name>`, portable builds preferred, verified against published hashes.

## Agents

Use the project agents in `.claude/agents/` for delegated work:
- `pakon-worker` (Sonnet): routine, well-scoped tasks: decompiling/documenting a given binary area, matching a list of functions, implementing a specified Rust change with tests.
- `pakon-escalation` (Opus): what a worker left unfinished or got stuck on, cross-cutting doc consolidation, toolchain/matching research, protocol synthesis across areas, and design-level Rust work.

Brief them with a task name, explicit scope, inputs and the deliverable; they write a checkpointed report to `work/reports/<task>.txt`. The main session reviews reports and relays results; agents never touch hardware or git.

A PreToolUse hook (`.claude/hooks/shell_guard.py`, tests beside it) blocks heredocs, `python -`, `sed -i` and redirects, `tee` or `Set-Content` into the repo outside `work/` and `target/`. Write files with the Write and Edit tools.
