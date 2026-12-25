# Repak Lab

An open-source, cross-platform driver and scanning app for the **Kodak Pakon F-X35 family** of film scanners (Pakon's own name for the F-135/F-235/F-335 line). It targets Windows 10/11, Linux and macOS. The first target is the **F-135 / F-135 Plus**, the hardware we can test on.

The original Pakon software runs only on 32-bit Windows XP-era systems. This project talks to the scanner from user space through libusb-style USB access, so it needs no kernel driver.

Website and downloads: **[repaklab.app](https://repaklab.app)**. Installers for Windows, macOS and Linux are on the [releases page](https://github.com/repaklab/repaklab/releases).

## Status

Scanning works on the F-135 Plus: calibration, Base 16, Base 8 and Base 4 film scans with infrared, dust and scratch removal (a port of Kodak's Digital ICE), frame finding, DX film-code reading, cut strips, and Kodak-style colour-negative rendering, in the desktop app. The scanner's USB controller runs our own firmware (`firmware/`, design in `docs/design/firmware.md`), loaded at every power-on; no Kodak software or firmware is needed. A scanned roll is kept as one packed file (`.fx35`) holding the raw scan exactly as received; edits are saved into it and exports (JPEG, TIFF, PNG) go beside it. Noise reduction, Kodak's automatic tone and slide film colour are in; slide colour hasn't been tried on real slides yet.

## Building

Rust (stable) on Windows, Linux or macOS:

```sh
cargo build --release -p repak-lab-gui   # the app: target/release/repak-lab(.exe)
cargo build --release -p repak-lab-cli   # the test tool: target/release/repak-lab-cli(.exe)
cargo test
```

The app is one file: the fonts (IBM Plex, OFL) and Kodak's colour data are built in. Settings and the recent-rolls list are kept in the per-user config folder (`repak-lab`).

## Layout

- `crates/repak-lab` — the library (USB transport, firmware loading, scanner protocol, colour rendering).
- `crates/repak-lab-cli` — `repak-lab-cli`, the command-line test tool.
- `crates/repak-lab-gui` — the desktop app `repak-lab` (Slint).
- `firmware/` — our own FX2 USB-controller firmware (C, SDCC) and its built images.
- `docs/` — protocol notes and the reverse-engineering log (`docs/re/`), designs (`docs/design/`).
- `original/` — *not committed.* Your own copy of the vendor software, used for analysis.
- `work/` — *not committed.* Scratch analysis output (Ghidra projects, disassembly, captures).

## Legal

Repak Lab is licensed under either of the MIT licence (`LICENSE-MIT`) or the Apache License 2.0 (`LICENSE-APACHE`), at your option. Release builds also list the libraries they are built from in `THIRD-PARTY.md` (docs/design/release.md).

This project contains no Kodak or Pakon code or firmware; the USB-controller firmware is our own. Kodak's colour-processing data (parameter files, tables, profiles) ships as data only in `crates/repak-lab/data/kodak/`, which is Kodak's and not under this project's licence (see the NOTICE there). A Kodak firmware file can still be loaded explicitly (`load-firmware --firmware <hex>`) from your own copy of the original driver.
