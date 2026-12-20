#!/bin/sh
# Installs the udev rule that lets you use a Pakon scanner without root, then reloads udev.
# Run once: sudo ./install-udev.sh     Remove: sudo ./install-udev.sh --remove
set -eu

RULE=70-repak-lab.rules
DEST=/etc/udev/rules.d/$RULE
HERE=$(cd "$(dirname "$0")" && pwd)

if [ "$(id -u)" -ne 0 ]; then
    echo "Please run this with sudo:  sudo $0 ${1:-}" >&2
    exit 1
fi

if [ "${1:-}" = "--remove" ]; then
    rm -f "$DEST"
    echo "Removed $DEST"
else
    install -m 0644 "$HERE/$RULE" "$DEST"
    echo "Installed $DEST"
fi

if command -v udevadm >/dev/null 2>&1; then
    udevadm control --reload-rules
    udevadm trigger --subsystem-match=usb --attr-match=idVendor=0f05 || true
fi

echo "Done. If the scanner is plugged in, unplug it and plug it back in."
