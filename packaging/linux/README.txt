Repak Lab for Linux
===================

Repak Lab is a free driver and scanning app for Kodak Pakon F-135 film scanners.
https://repaklab.app

This is a portable build: nothing needs installing apart from a one-time udev rule.

1. Let your user account reach the scanner (once per computer):

       sudo ./install-udev.sh

   Then unplug the scanner and plug it back in. Without this step only root can open the
   scanner. To undo it later: sudo ./install-udev.sh --remove

2. Start the app:

       ./repak-lab

   You can keep this folder anywhere, e.g. ~/Applications/repak-lab.

Optional: to get Repak Lab in your desktop's app menu, copy repak-lab.png to
~/.local/share/icons/ and repak-lab.desktop to ~/.local/share/applications/,
after changing the Exec= line in it to where you put the repak-lab binary.

What it needs from your system
------------------------------
Any desktop Linux from about 2022 on (glibc 2.35 or newer) with the usual libraries:
fontconfig, xkbcommon, GTK 3 (for the file picker), and X11 or Wayland. OpenGL is used
when available, with a software fallback.

On Debian/Ubuntu, if something is missing:
    sudo apt install libfontconfig1 libxkbcommon0 libxkbcommon-x11-0 libgtk-3-0 libgl1

On Fedora:
    sudo dnf install fontconfig libxkbcommon libxkbcommon-x11 gtk3 mesa-libGL

Your settings are kept in ~/.config/repak-lab/.

Licences
--------
Repak Lab is MIT OR Apache-2.0 (LICENSE-MIT, LICENSE-APACHE). THIRD-PARTY.md lists the
libraries it is built from and their licences. The Kodak colour data inside the app is
Kodak's and not under our licence: see KODAK-DATA-NOTICE.md. The film list is
derived from The Big Film Database, CC BY-SA 4.0: see FILM-LIST-NOTICE.md. Fonts: IBM Plex,
under the SIL Open Font License (OFL.txt).
