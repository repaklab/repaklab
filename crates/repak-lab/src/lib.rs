//! User-space driver for Kodak Pakon F-135 film scanners.
//!
//! Reverse-engineering notes live in `docs/re/`. Nothing here sends a request that hasn't been
//! seen from the original software, and nothing writes the scanner's flash or EEPROM.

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
pub mod render;
pub mod roll;
pub mod session;
pub mod stage1;
#[cfg(feature = "usb")]
pub mod usb;
#[cfg(feature = "usb")]
pub mod worker;
