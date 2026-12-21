//! Static help texts: driver set-up for the user's own platform (short, plain; the technical
//! detail is in docs/design/gui.md §5) and the licence notice shown beside Slint's `AboutSlint`.

pub const LICENCE: &str = "Repak Lab is open source, licensed MIT OR Apache-2.0. It is an independent project and is not \
affiliated with Kodak.\n\n\
The user interface is built with Slint, used under the Slint Royalty-free Desktop, Mobile and Web \
Applications License 2.0 (https://slint.dev).\n\n\
The fonts are IBM Plex Sans and IBM Plex Mono, © 2017 IBM Corp., licensed under the SIL Open Font \
License 1.1.\n\n\
The film names and codes are derived from The Big Film Database, © 2018 Dxdatabase, licensed CC BY-SA \
4.0 (github.com/dxdatabase/Open-source-film-database; creativecommons.org/licenses/by-sa/4.0). Changes: \
only codes found on film edges, names shortened, the same films merged, brand and type added. The film \
list is shared under the same licence.";

const WINDOWS: &str = "Windows needs a one-time driver set-up for the scanner.\n\n\
1. Plug the scanner straight into the computer (not through a hub) and switch it on.\n\
2. Download and start Zadig (zadig.akeo.ie).\n\
3. In Zadig, choose Options > List All Devices, pick the Pakon scanner, choose WinUSB and click \
Install Driver.\n\
4. The scanner then restarts once and appears again: repeat step 3 for it.\n\n\
After that the scanner is found by itself every time.";

const LINUX: &str = "Linux needs permission for your user to use the scanner, set up once.\n\n\
Save these two lines as /etc/udev/rules.d/70-repak-lab.rules (as administrator):\n\
  SUBSYSTEM==\"usb\", ATTR{idVendor}==\"0f05\", ATTR{idProduct}==\"f235\", TAG+=\"uaccess\"\n\
  SUBSYSTEM==\"usb\", ATTR{idVendor}==\"0f05\", ATTR{idProduct}==\"f135\", TAG+=\"uaccess\"\n\
Then unplug the scanner and plug it in again.";

const MACOS: &str = "macOS needs no driver.\n\n\
The first time, macOS may refuse to open the app: right-click it and choose Open.";

/// The driver help for the platform the program runs on.
pub fn driver_help() -> String {
    if cfg!(windows) {
        WINDOWS
    } else if cfg!(target_os = "macos") {
        MACOS
    } else {
        LINUX
    }
    .to_string()
}
