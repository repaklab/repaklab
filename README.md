# Repak Lab

An open-source, cross-platform driver and scanning app for the **Kodak Pakon F-X35 family** of film scanners (Pakon's own name for the F-135/F-235/F-335 line). It targets Windows 10/11, Linux and macOS. The first target is the **F-135 / F-135 Plus**, the hardware we can test on.

The original Pakon software runs only on 32-bit Windows XP-era systems. This project talks to the scanner from user space through libusb-style USB access, so it needs no kernel driver.

## Status

Scanning works on the F-135 Plus: calibration, Base 16 and Base 8 film scans, frame finding, DX film-code reading, and Kodak-style colour-negative rendering, from the command line and a desktop GUI. The scanner's USB controller runs our own firmware (`firmware/`, design in `docs/design/firmware.md`), loaded at every power-on; no Kodak software or firmware is needed. Base 4 with infrared is built but not yet tried on hardware.

## Layout

- `crates/repak-lab` — the library (USB transport, firmware loading, scanner protocol, colour rendering).
- `crates/repak-lab-cli` — `repak-lab-cli`, the command-line test tool.
- `crates/repak-lab-gui` — the desktop app `repak-lab` (Slint).
- `firmware/` — our own FX2 USB-controller firmware (C, SDCC) and its built images.
- `docs/` — protocol notes and the reverse-engineering log (`docs/re/`), designs (`docs/design/`).
- `original/` — *not committed.* Your own copy of the vendor software, used for analysis.
- `work/` — *not committed.* Scratch analysis output (Ghidra projects, disassembly, captures).

## Legal

This project contains no Kodak or Pakon code or firmware; the USB-controller firmware is our own. Kodak's colour-processing data (parameter files, tables, profiles) ships as data only in `crates/repak-lab/data/kodak/`, which is Kodak's and not under this project's licence (see the NOTICE there). A Kodak firmware file can still be loaded explicitly (`load-firmware --firmware <hex>`) from your own copy of the original driver.
