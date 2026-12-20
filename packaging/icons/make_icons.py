"""Render the Repak Lab app icon into the files each platform needs.

Run from anywhere:  python -I packaging/icons/make_icons.py [path-to-chrome]

Renders repak-lab.svg (and repak-lab-small.svg for 16-32 px) with headless Chrome, then writes, beside this script:
  png/repak-lab-<N>.png   N = 16 .. 1024
  repak-lab.ico           Windows (PNG entries, 16-256)
  repak-lab.icns          macOS (PNG entries, 16-1024)
The outputs are committed, so builds need neither Chrome nor this script. Standard library only.
"""

import os
import struct
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
BIG = os.path.join(HERE, "repak-lab.svg")
SMALL = os.path.join(HERE, "repak-lab-small.svg")
SIZES = [16, 24, 32, 48, 64, 128, 256, 512, 1024]
DEFAULT_CHROME = r"C:\Program Files\Google\Chrome\Application\chrome.exe"


def render(chrome, svg, size, out):
    # A page that shows the SVG at exactly size x size on a transparent background.
    page = (
        "<!DOCTYPE html><html><head><style>html,body{margin:0;background:transparent}"
        "img{display:block;width:%dpx;height:%dpx}</style></head><body>"
        '<img src="file:///%s"></body></html>' % (size, size, svg.replace("\\", "/"))
    )
    with tempfile.TemporaryDirectory() as tmp:
        html = os.path.join(tmp, "icon.html")
        with open(html, "w", encoding="utf-8") as f:
            f.write(page)
        subprocess.run(
            [
                chrome,
                "--headless=new",
                "--disable-gpu",
                "--hide-scrollbars",
                "--force-device-scale-factor=1",
                "--default-background-color=00000000",
                "--allow-file-access-from-files",
                "--window-size=%d,%d" % (size, size),
                "--screenshot=%s" % out,
                "file:///" + html.replace("\\", "/"),
            ],
            check=True,
            capture_output=True,
            timeout=60,
        )
    with open(out, "rb") as f:
        head = f.read(24)
    w, h = struct.unpack(">II", head[16:24])
    if (w, h) != (size, size):
        raise SystemExit("%s: rendered %dx%d, wanted %d" % (out, w, h, size))


def write_ico(path, pngs):
    entries = [(s, open(p, "rb").read()) for s, p in pngs]
    header = struct.pack("<HHH", 0, 1, len(entries))
    offset = 6 + 16 * len(entries)
    table = b""
    for size, data in entries:
        dim = 0 if size >= 256 else size
        table += struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(data), offset)
        offset += len(data)
    with open(path, "wb") as f:
        f.write(header + table + b"".join(d for _, d in entries))


# icns element types that hold PNG data, by pixel size (the @2x types reuse the bigger renders).
ICNS_TYPES = [
    (b"icp4", 16), (b"icp5", 32), (b"icp6", 64), (b"ic07", 128), (b"ic08", 256), (b"ic09", 512),
    (b"ic10", 1024), (b"ic11", 32), (b"ic12", 64), (b"ic13", 256), (b"ic14", 512),
]


def write_icns(path, by_size):
    body = b""
    for kind, size in ICNS_TYPES:
        data = open(by_size[size], "rb").read()
        body += kind + struct.pack(">I", 8 + len(data)) + data
    with open(path, "wb") as f:
        f.write(b"icns" + struct.pack(">I", 8 + len(body)) + body)


def main():
    chrome = sys.argv[1] if len(sys.argv) > 1 else DEFAULT_CHROME
    out_dir = os.path.join(HERE, "png")
    os.makedirs(out_dir, exist_ok=True)
    by_size = {}
    for size in SIZES:
        out = os.path.join(out_dir, "repak-lab-%d.png" % size)
        render(chrome, SMALL if size <= 32 else BIG, size, out)
        by_size[size] = out
        print("rendered", out)
    write_ico(os.path.join(HERE, "repak-lab.ico"), [(s, by_size[s]) for s in SIZES if s <= 256])
    write_icns(os.path.join(HERE, "repak-lab.icns"), by_size)
    print("wrote repak-lab.ico and repak-lab.icns")


if __name__ == "__main__":
    main()
