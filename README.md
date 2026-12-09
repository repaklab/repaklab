# pakon-fx35

An open-source, cross-platform driver and scanning tool for the **Kodak Pakon F-X35 family** of film scanners. It targets Windows 10/11, Linux and macOS. The name follows Pakon's own naming for the F-135/F-235/F-335 software line ("F-X35"). The first target is the **F-135 / F-135 Plus**, the hardware we can test on.

The original Pakon software runs only on 32-bit Windows XP-era systems. This project talks to the scanner from user space through libusb-style USB access, so it needs no kernel driver.

## Status

Scanning works on the F-135 Plus: calibration, Base 16 and Base 8 film scans, frame finding, DX film-code reading, and Kodak-style colour-negative rendering, from the command line and a desktop GUI. The scanner's USB controller runs our own firmware (`firmware/`, design in `docs/design/firmware.md`), loaded at every power-on; no Kodak software or firmware is needed. Base 4 with infrared is built but not yet tried on hardware.

## Layout

- `crates/pakon-fx35` — the library (USB transport, firmware loading, scanner protocol, colour rendering).
- `crates/pakon-fx35-cli` — the `pakon-fx35` command-line tool.
- `crates/pakon-fx35-gui` — the desktop app (Slint).
- `firmware/` — our own FX2 USB-controller firmware (C, SDCC) and its built images.
- `docs/` — protocol notes and the reverse-engineering log (`docs/re/`), designs (`docs/design/`).
- `original/` — *not committed.* Your own copy of the vendor software, used for analysis.
- `work/` — *not committed.* Scratch analysis output (Ghidra projects, disassembly, captures).

## Legal

This project contains no Kodak or Pakon code or firmware; the USB-controller firmware is our own. Kodak's colour-processing data (parameter files, tables, profiles) ships as data only in `crates/pakon-fx35/data/kodak/`, which is Kodak's and not under this project's licence (see the NOTICE there). A Kodak firmware file can still be loaded explicitly (`load-firmware --firmware <hex>`) from your own copy of the original driver.
