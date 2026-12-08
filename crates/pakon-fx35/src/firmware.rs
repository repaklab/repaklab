//! Which FX2 firmware images we are willing to load, identified by [`Image::digest`].
//!
//! Kodak's firmware isn't distributed with this project: users point the tool at the `.hex`
//! from their own copy of the original driver package. Our own clean-room firmware
//! (`firmware/`, docs/design/firmware.md) is embedded: [`OWN`], and the two bring-up builds
//! [`OWN_HW1`] / [`OWN_HW2`] (design §16). The table pins exact images so a wrong file,
//! especially the service firmware `PknInit.hex`, is never loaded by accident.

use crate::ihex::Image;

#[derive(Debug, PartialEq, Eq)]
pub struct KnownFirmware {
    pub name: &'static str,
    /// The unloaded board's `bcdDevice` this image is for.
    pub bcd_device: u16,
    pub digest: &'static str,
    pub note: &'static str,
    /// A hardware bring-up build of our firmware (design §16): a subset of the firmware for
    /// one test stage, never for scanning.
    pub bring_up: bool,
}

/// Our own FX2 firmware, the release image (`firmware/pakon-fx35-fw.hex`, built by
/// `firmware/build.py`); enumerates as `0F05:F135` rev `0x0101`.
pub const OWN: &str = include_str!("../../../firmware/pakon-fx35-fw.hex");
/// Bring-up build HW-1 ("local only": USB, EP1 engine, FX2 node 0x10; no I2C, no pins, no
/// IFCLK, no GPIF); enumerates as rev `0x01F1`. Every PIC relay is refused (`07 02 addr 02`).
pub const OWN_HW1: &str = include_str!("../../../firmware/pakon-fx35-fw-hw1.hex");
/// Bring-up build HW-2 (HW-1 plus pins, IFCLK and the GPIF arm; still no I2C); rev `0x01F2`.
pub const OWN_HW2: &str = include_str!("../../../firmware/pakon-fx35-fw-hw2.hex");

/// Which of our embedded images (design §16).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnStage {
    /// The release image.
    Full,
    /// Bring-up stage HW-1.
    Hw1,
    /// Bring-up stage HW-2.
    Hw2,
}

impl OwnStage {
    /// The image's Intel HEX text.
    pub fn hex(self) -> &'static str {
        match self {
            OwnStage::Full => OWN,
            OwnStage::Hw1 => OWN_HW1,
            OwnStage::Hw2 => OWN_HW2,
        }
    }

    /// The `bcdDevice` the image enumerates with after it has started.
    pub fn arrives_as(self) -> u16 {
        match self {
            OwnStage::Full => 0x0101,
            OwnStage::Hw1 => 0x01F1,
            OwnStage::Hw2 => 0x01F2,
        }
    }

    /// The file name the image is built to (and its name in [`KNOWN`] without `.hex`).
    pub fn file_name(self) -> &'static str {
        match self {
            OwnStage::Full => "pakon-fx35-fw.hex",
            OwnStage::Hw1 => "pakon-fx35-fw-hw1.hex",
            OwnStage::Hw2 => "pakon-fx35-fw-hw2.hex",
        }
    }
}

pub const KNOWN: &[KnownFirmware] = &[
    KnownFirmware {
        name: "pakon-fx35-fw",
        bcd_device: 0xAA07,
        digest: "68977ac27319487865adc040046170e5d82ed01d9f76c804e193a5bf9a148593",
        note: "our own firmware (embedded); arrives as 0F05:F135 rev 0101",
        bring_up: false,
    },
    KnownFirmware {
        name: "pakon-fx35-fw-hw1",
        bcd_device: 0xAA07,
        digest: "4d583f85fc45540cd25a1391ddaa0121c2999f8cfa302ba01d31fe23ccef9b20",
        note: "our own firmware, BRING-UP ONLY (HW-1: no I2C, pins, IFCLK or GPIF); arrives as rev 01F1",
        bring_up: true,
    },
    KnownFirmware {
        name: "pakon-fx35-fw-hw2",
        bcd_device: 0xAA07,
        digest: "8394397105cb5a4a4fb8dd510a96c1758df0014fde695afe247a038fc8f2f14b",
        note: "our own firmware, BRING-UP ONLY (HW-2: pins, IFCLK, GPIF; no I2C); arrives as rev 01F2",
        bring_up: true,
    },
    KnownFirmware {
        name: "Pakon7.hex",
        bcd_device: 0xAA07,
        digest: "934b003731db42786d8d4d527ac1ddb4a10597f98762f9f02eddbb66908d5171",
        note: "F-135 motherboard; copy in program files\\Pakon\\F-135\\F135Driver",
        bring_up: false,
    },
    KnownFirmware {
        name: "Pakon7.hex",
        bcd_device: 0xAA07,
        digest: "a28450db680505501a013ccb968380484d0e0e3ef713015fe6ecd49781c72fb7",
        note: "F-135 motherboard; copy at the root of fx35install (samples PA2 polarity at boot)",
        bring_up: false,
    },
    KnownFirmware {
        name: "Pakon5.hex",
        bcd_device: 0xAA05,
        digest: "7ae290ce8570ec2561b28c4a95827bda2b793d06186b1e0d201653fa48ebc42b",
        note: "F-235 USB board Rev B1 (untested)",
        bring_up: false,
    },
    KnownFirmware {
        name: "Pakon8.hex",
        bcd_device: 0xAA08,
        digest: "623d7bc91dc5b6243e9bc7273cc05cfb0902753f64a374e80cb714aceb86200c",
        note: "F-235/F-335 (untested)",
        bring_up: false,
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

    /// Our embedded images (design §2, §13): known for the AA07 board, every byte in
    /// 0x0000-0x1B3F (so the load is `A0` only), nothing where the loader's `0x7F92` CPUCS
    /// write may alias (0x1F92, 0x3F92).
    #[test]
    fn own_images_are_known_and_in_range() {
        use crate::loader::{self, Transfer, MAX_INTERNAL, REQ_A0};
        for (stage, name, bring_up) in [
            (OwnStage::Full, "pakon-fx35-fw", false),
            (OwnStage::Hw1, "pakon-fx35-fw-hw1", true),
            (OwnStage::Hw2, "pakon-fx35-fw-hw2", true),
        ] {
            let image = Image::parse(stage.hex()).unwrap();
            let known = check(&image, 0xAA07).unwrap();
            assert_eq!((known.name, known.bring_up), (name, bring_up));
            assert_eq!(format!("{name}.hex"), stage.file_name());
            for s in &image.segments {
                assert!(s.end() <= MAX_INTERNAL as u32 + 1, "{name}: bytes above 0x1B3F");
                for a in [0x1F92u32, 0x3F92] {
                    assert!(!(s.addr as u32..s.end()).contains(&a), "{name}: byte at {a:#06x}");
                }
            }
            let records = crate::ihex::parse_records(stage.hex()).unwrap();
            let plan = loader::plan(&records, false);
            assert!(plan
                .steps
                .iter()
                .all(|s| matches!(s.transfer, Transfer::Out { request, .. } if request == REQ_A0)));
        }
    }

    #[test]
    fn unknown_image_is_refused() {
        let img = Image::parse(":0300000002000AF1\n:00000001FF\n").unwrap();
        assert!(matches!(
            check(&img, 0xAA07),
            Err(FirmwareCheck::Unknown(_))
        ));
    }
}
