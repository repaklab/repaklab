"""Render the .dmg window background (dmg-background.html) to PNG at 1x and 2x.

Run:  python -I packaging/macos/make_dmg_background.py [path-to-chrome]
Writes dmg-background.png (660x400) and dmg-background@2x.png (1320x800) beside this script.
The outputs are committed; make-dmg.sh joins them into one HiDPI TIFF on the Mac. Standard library only.
"""

import os
import struct
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
DEFAULT_CHROME = r"C:\Program Files\Google\Chrome\Application\chrome.exe"


def render(chrome, scale, out):
    subprocess.run(
        [
            chrome,
            "--headless=new",
            "--disable-gpu",
            "--hide-scrollbars",
            "--force-device-scale-factor=%d" % scale,
            "--allow-file-access-from-files",
            "--window-size=660,400",
            "--screenshot=%s" % out,
            "file:///" + os.path.join(HERE, "dmg-background.html").replace("\\", "/"),
        ],
        check=True,
        capture_output=True,
        timeout=60,
    )
    with open(out, "rb") as f:
        w, h = struct.unpack(">II", f.read(24)[16:24])
    if (w, h) != (660 * scale, 400 * scale):
        raise SystemExit("%s: rendered %dx%d" % (out, w, h))
    print("rendered", out)


def main():
    chrome = sys.argv[1] if len(sys.argv) > 1 else DEFAULT_CHROME
    render(chrome, 1, os.path.join(HERE, "dmg-background.png"))
    render(chrome, 2, os.path.join(HERE, "dmg-background@2x.png"))


if __name__ == "__main__":
    main()
