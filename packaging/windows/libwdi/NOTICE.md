# libwdi (the Windows installer's driver step)

The Windows installer sets up the scanner's USB driver with `wdi-simple.exe`, a separate program
built from **libwdi** by Pete Batard and contributors: https://github.com/pbatard/libwdi

- Version: tag v1.5.1 (commit 9b23b82a2dd1cbffc16d46c212f92c6bf8c0c602), modified by the Repak Lab
  project to use only the WinUSB driver that comes with Windows:
  - `msvc/config.h`: the libusb0 and libusbK drivers are left out, and `WINUSB_INBOX_ONLY` is set;
  - `libwdi/embedder_files.h`: with `WINUSB_INBOX_ONLY`, no Windows Driver Kit files are embedded;
  - `libwdi/winusb.inf.in`, `libwdi/winusb.cat.in`: no WDF co-installers (as libwdi already does
    for ARM64), and a fixed driver version.

  The changed files and the build steps are in the Repak Lab source: `packaging/windows/libwdi/`
  and `.github/workflows/release.yml` (job `libwdi`).
- Licence: GNU Lesser General Public License, version 3 or later (`LIBWDI-COPYING-LGPL.txt`,
  which builds on the GNU GPL version 3, `LIBWDI-COPYING.txt`). Its getopt is from the GNU C
  Library, under the LGPL as well.

wdi-simple.exe only runs during installation and is not kept on the PC. Repak Lab itself does
not include or link to libwdi.
