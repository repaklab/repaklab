//! Which FX2 firmware images we are willing to load, identified by [`Image::digest`].
//!
//! The firmware is Kodak's and isn't distributed with this project: users point the tool at
//! the `.hex` from their own copy of the original driver package. The table pins exact images
//! so a wrong file, especially the service firmware `PknInit.hex`, is never loaded by accident.

use crate::ihex::Image;

#[derive(Debug, PartialEq, Eq)]
pub struct KnownFirmware {
    pub name: &'static str,
    /// The unloaded board's `bcdDevice` this image is for.
    pub bcd_device: u16,
    pub digest: &'static str,
    pub note: &'static str,
}

pub const KNOWN: &[KnownFirmware] = &[
    KnownFirmware {
        name: "Pakon7.hex",
        bcd_device: 0xAA07,
        digest: "934b003731db42786d8d4d527ac1ddb4a10597f98762f9f02eddbb66908d5171",
        note: "F-135 motherboard; copy in program files\\Pakon\\F-135\\F135Driver",
    },
    KnownFirmware {
        name: "Pakon7.hex",
        bcd_device: 0xAA07,
        digest: "a28450db680505501a013ccb968380484d0e0e3ef713015fe6ecd49781c72fb7",
        note: "F-135 motherboard; copy at the root of fx35install (samples PA2 polarity at boot)",
    },
    KnownFirmware {
        name: "Pakon5.hex",
        bcd_device: 0xAA05,
        digest: "7ae290ce8570ec2561b28c4a95827bda2b793d06186b1e0d201653fa48ebc42b",
        note: "F-235 USB board Rev B1 (untested)",
    },
    KnownFirmware {
        name: "Pakon8.hex",
        bcd_device: 0xAA08,
        digest: "623d7bc91dc5b6243e9bc7273cc05cfb0902753f64a374e80cb714aceb86200c",
        note: "F-235/F-335 (untested)",
    },
];

/// `PknInit.hex`: inferred to be service/PIC-programming firmware (docs/re/fx2-firmware.md §8).
pub const FORBIDDEN_PKNINIT: &str =
    "2941df724a199acdb774dbdaaefe34bf72f2bc505326ca9f3d3d9667fa761e54";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FirmwareCheck {
    #[error("this is PknInit.hex, a service firmware; it must not be loaded for normal use")]
    PknInit,
    #[error("unrecognised firmware image (digest {0}); only known Pakon images are loaded")]
    Unknown(String),
    #[error(
        "{name} is for boards reporting bcdDevice {expected:#06x}, but this one reports {actual:#06x}"
    )]
    WrongBoard {
        name: &'static str,
        expected: u16,
        actual: u16,
    },
}

/// Accept `image` only if it is one of the [`KNOWN`] images.
pub fn identify(image: &Image) -> Result<&'static KnownFirmware, FirmwareCheck> {
    let digest = image.digest();
    if digest == FORBIDDEN_PKNINIT {
        return Err(FirmwareCheck::PknInit);
    }
    KNOWN
        .iter()
        .find(|k| k.digest == digest)
        .ok_or(FirmwareCheck::Unknown(digest))
}

/// Accept `image` only if it is a known image for a board reporting `bcd_device`.
pub fn check(image: &Image, bcd_device: u16) -> Result<&'static KnownFirmware, FirmwareCheck> {
    let known = identify(image)?;
    if known.bcd_device != bcd_device {
        return Err(FirmwareCheck::WrongBoard {
            name: known.name,
            expected: known.bcd_device,
            actual: bcd_device,
        });
    }
    Ok(known)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_image_is_refused() {
        let img = Image::parse(":0300000002000AF1\n:00000001FF\n").unwrap();
        assert!(matches!(
            check(&img, 0xAA07),
            Err(FirmwareCheck::Unknown(_))
        ));
    }
}
