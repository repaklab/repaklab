# pakon-fx35

An open-source, cross-platform driver and scanning tool for the **Kodak Pakon F-X35 family** of film scanners. It targets Windows 10/11, Linux and macOS. The name follows Pakon's own naming for the F-135/F-235/F-335 software line ("F-X35"). The first target is the **F-135 / F-135 Plus**, the hardware we can test on.

The original Pakon software runs only on 32-bit Windows XP-era systems. This project talks to the scanner from user space through libusb-style USB access, so it needs no kernel driver.

## Status

Reverse engineering in progress. The firmware loader is written (`pakon-fx35 load-firmware --firmware <your Pakon7.hex> --dry-run` shows every USB transfer it would send; design in `docs/design/loader.md`) but not yet tested on hardware. No scanning yet.

## Layout

- `crates/pakon-fx35` — the library (USB transport, firmware loading, scanner protocol).
- `crates/pakon-fx35-cli` — the `pakon-fx35` command-line tool.
- `docs/` — protocol notes and the reverse-engineering log (`docs/re/`), designs (`docs/design/`).
- `original/` — *not committed.* Your own copy of the vendor software, used for analysis and as the source of the USB controller firmware the scanner needs at power-on.
- `work/` — *not committed.* Scratch analysis output (Ghidra projects, disassembly, captures).

## Legal

This project contains no Kodak or Pakon code or firmware. The scanner's USB controller has no built-in firmware and needs it uploaded at every power-on. The tool will read that firmware from the user's own copy of the original driver package.
