//! USB identifiers for Pakon scanners, taken from the vendor driver INF (`F235usb2.inf`).

/// Vendor ID Pakon used for its scanners.
pub const PAKON_VID: u16 = 0x0F05;

/// Product ID of an F-135/F-235/F-335 whose FX2 has no firmware loaded yet.
/// The `bcdDevice` tells the board variants apart (see [`DeviceState`]).
pub const PID_UNLOADED: u16 = 0xF235;

/// Product ID of an F-135 after its firmware is running.
pub const PID_F135: u16 = 0xF135;

/// Product ID of an F-235/F-335 after its firmware is running.
pub const PID_F335: u16 = 0xF335;

/// A bare Cypress FX2 with no EEPROM configuration (factory or faulty board).
pub const CYPRESS_VID: u16 = 0x04B4;
pub const CYPRESS_FX2_PID: u16 = 0x8613;

/// Cypress EZ-USB FX2 sample ID (VID, PID), also bound to the loader by the original INF.
pub const CYPRESS_EZUSB: (u16, u16) = (0x0547, 0x1002);

/// What a connected device is, from its USB IDs alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceState {
    /// Waiting for firmware. `firmware` names the vendor hex file the INF maps this board to.
    Unloaded {
        bcd_device: u16,
        firmware: Option<&'static str>,
    },
    /// An F-135 running its firmware.
    F135Ready { bcd_device: u16 },
    /// An F-235/F-335 running its firmware (not a target of this project yet).
    F335Ready { bcd_device: u16 },
    /// A bare FX2 with no identity at all.
    BlankFx2,
}

impl DeviceState {
    /// Classify a device, or return `None` if it is not a Pakon scanner.
    pub fn classify(vid: u16, pid: u16, bcd_device: u16) -> Option<Self> {
        match (vid, pid) {
            (PAKON_VID, PID_UNLOADED) => Some(Self::Unloaded {
                bcd_device,
                firmware: firmware_for(bcd_device),
            }),
            (PAKON_VID, PID_F135) => Some(Self::F135Ready { bcd_device }),
            (PAKON_VID, PID_F335) => Some(Self::F335Ready { bcd_device }),
            (CYPRESS_VID, CYPRESS_FX2_PID) => Some(Self::BlankFx2),
            _ => None,
        }
    }
}

/// The vendor firmware file the loader driver uses for an unloaded board's `bcdDevice`
/// (INF `[WDGTLDR.AddServiceReg]`). The F-135 motherboard reports `0xAA07`.
pub fn firmware_for(bcd_device: u16) -> Option<&'static str> {
    match bcd_device {
        0xAA05 => Some("Pakon5.hex"),
        0xAA07 => Some("Pakon7.hex"),
        0xAA08 => Some("Pakon8.hex"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_f135_motherboard() {
        assert_eq!(
            DeviceState::classify(0x0F05, 0xF235, 0xAA07),
            Some(DeviceState::Unloaded {
                bcd_device: 0xAA07,
                firmware: Some("Pakon7.hex")
            })
        );
        assert_eq!(
            DeviceState::classify(0x0F05, 0xF135, 0x0002),
            Some(DeviceState::F135Ready { bcd_device: 2 })
        );
        assert_eq!(DeviceState::classify(0x1234, 0xF135, 0), None);
    }
}
