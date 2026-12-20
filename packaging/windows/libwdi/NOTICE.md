# libwdi (the Windows installer's driver step)

The Windows installer sets up the scanner's USB driver with `wdi-simple.exe`, a separate program
built from **libwdi** by Pete Batard and contributors: https://github.com/pbatard/libwdi

- Version: tag v1.5.1 (commit 9b23b82a2dd1cbffc16d46c212f92c6bf8c0c602), built unmodified
  except for one build setting: `msvc/config.h` with the libusb0 and libusbK drivers left out
  (WinUSB only). The patch and the build steps are in the Repak Lab source:
  `packaging/windows/libwdi/` and `.github/workflows/release.yml` (job `libwdi`).
- Licence: GNU Lesser General Public License, version 3 or later (`LIBWDI-COPYING-LGPL.txt`,
  which builds on the GNU GPL version 3, `LIBWDI-COPYING.txt`). Its getopt is from the GNU C
  Library, under the LGPL as well.
- wdi-simple.exe carries two Microsoft redistributable files from the Windows Driver Kit 8.0
  (Windows Driver Frameworks 1.11 co-installers, `WdfCoInstaller01011.dll` and
  `winusbcoinstaller2.dll`), redistributed under Microsoft's licence for those files.

wdi-simple.exe only runs during installation and is not kept on the PC. Repak Lab itself does
not include or link to libwdi.
