//! User-space driver for Kodak Pakon F-135 film scanners.
//!
//! Reverse-engineering notes live in `docs/re/`. What may be sent to the scanner follows the
//! safety tiers in CLAUDE.md: every packet comes from a fixed allow-list or a range-checked
//! builder in [`session`]; the firmware goes to the FX2's RAM only ([`loader`]); the calibration
//! EEPROM is only read ([`eeprom`]); PicL thresholds are changed in RAM only; nothing writes PIC
//! flash or the FX2 boot EEPROM.

pub mod adjust;
pub mod bytes;
pub mod colour;
pub mod dxframes;
pub mod dxsoft;
pub mod eeprom;
pub mod firmware;
pub mod flat;
pub mod frames;
pub mod ids;
pub mod ice;
pub mod ihex;
pub mod ir;
#[cfg(feature = "usb")]
pub mod job;
pub mod loader;
pub mod meta;
pub mod pack;
pub mod print;
pub mod redeye;
pub mod render;
pub mod roll;
pub mod session;
pub mod stage1;
#[cfg(feature = "usb")]
pub mod usb;
#[cfg(feature = "usb")]
pub mod worker;
