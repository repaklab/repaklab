//! The nusb transports: device enumeration, opening the loaded scanner, and the implementations
//! of [`session::Channel`] (EP1), [`session::capture::DataChannel`] (EP6), [`Control`] and
//! [`eeprom::Bus`] (control transfers on the claimed interface).
//!
//! Feature `usb`. Every wait is bounded. These types only carry what the session code hands
//! them; the allow-lists live in `session`, `loader` and `eeprom`.

use std::time::Duration;

use nusb::MaybeFuture;
use nusb::transfer::{
    Buffer, Bulk, ControlIn, ControlOut, ControlType, In, Out, Recipient, TransferError,
};

use crate::eeprom;
use crate::ids::DeviceState;
use crate::loader::{self, Control};
use crate::session;

/// Per-transfer timeout of control transfers. The original waits forever; every control
/// transfer here is one the boot ROM, the stage-1 or the loaded firmware answers within
/// milliseconds.
pub const TRANSFER_TIMEOUT: Duration = Duration::from_secs(1);
/// How long to wait for a cancelled bulk transfer to come back.
pub const CANCEL_WAIT: Duration = Duration::from_secs(3);

type Source = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, thiserror::Error)]
pub enum UsbError {
    #[error("enumerating USB devices: {0}")]
    Enumerate(#[source] Source),
    #[error("no loaded scanner (0f05:f135) found; load the firmware first")]
    NotFound,
    #[error("more than one 0f05:f135 scanner; connect only one")]
    Several,
    #[error("opening the scanner (on Windows it must be bound to WinUSB, e.g. with Zadig): {0}")]
    Open(#[source] Source),
    #[error("claiming interface 0: {0}")]
    Claim(#[source] Source),
    #[error("opening {what}: {source}")]
    Endpoint {
        what: &'static str,
        #[source]
        source: Source,
    },
}

/// One USB device from the OS device list.
pub struct Found {
    pub vid: u16,
    pub pid: u16,
    pub bcd_device: u16,
    pub bus_id: String,
    pub port_chain: Vec<u8>,
    /// The bound driver, as the OS reports it (`WinUSB` expected on Windows).
    pub driver: Option<String>,
    /// `Some` if this is a Pakon scanner (any of its device states).
    pub state: Option<DeviceState>,
    info: nusb::DeviceInfo,
}

impl Found {
    /// Open the device and claim interface 0. macOS leaves a device that no driver matched (the
    /// scanner's vendor-class identities) unconfigured, so it has no interface 0 yet: then the
    /// device is set to its one configuration and the claim tried again. Linux and Windows
    /// configure the device themselves and never take that path.
    pub fn open(&self) -> Result<Link, UsbError> {
        let device = self
            .info
            .open()
            .wait()
            .map_err(|e| UsbError::Open(Box::new(e)))?;
        let interface = match device.claim_interface(0).wait() {
            Err(e) if e.kind() == nusb::ErrorKind::NotFound && device.active_configuration().is_err() => {
                device.set_configuration(1).wait().map_err(|e| UsbError::Claim(Box::new(e)))?;
                device.claim_interface(0).wait()
            }
            r => r,
        }
        .map_err(|e| UsbError::Claim(Box::new(e)))?;
        Ok(Link {
            interface,
            _device: device,
        })
    }
}

/// Every USB device the OS lists. Sends no USB traffic.
pub fn enumerate() -> Result<Vec<Found>, UsbError> {
    let list = nusb::list_devices()
        .wait()
        .map_err(|e| UsbError::Enumerate(Box::new(e)))?;
    Ok(list
        .map(|d| Found {
            vid: d.vendor_id(),
            pid: d.product_id(),
            bcd_device: d.device_version(),
            bus_id: d.bus_id().to_string(),
            port_chain: d.port_chain().to_vec(),
            driver: driver(&d),
            state: DeviceState::classify(d.vendor_id(), d.product_id(), d.device_version()),
            info: d,
        })
        .collect())
}

/// The device's bound driver; nusb reports it on Windows only.
#[cfg(windows)]
fn driver(d: &nusb::DeviceInfo) -> Option<String> {
    d.driver().map(str::to_string)
}

#[cfg(not(windows))]
fn driver(_: &nusb::DeviceInfo) -> Option<String> {
    None
}

/// One claimed device, interface 0. Dropping it releases the interface, then the device.
pub struct Link {
    // Field order is the drop order: interface first, then the device.
    interface: nusb::Interface,
    _device: nusb::Device,
}

impl Link {
    /// Open the one loaded scanner (0F05:F135).
    pub fn open_loaded() -> Result<Link, UsbError> {
        let mut found: Vec<Found> = enumerate()?
            .into_iter()
            .filter(|d| (d.vid, d.pid) == loader::ARRIVAL)
            .collect();
        match found.len() {
            0 => Err(UsbError::NotFound),
            1 => found.remove(0).open(),
            _ => Err(UsbError::Several),
        }
    }

    /// Control transfers on the claimed interface (Windows only allows them there).
    pub fn control(&self) -> UsbControl<'_> {
        UsbControl {
            interface: &self.interface,
        }
    }

    /// The EP1 command pipe pair.
    pub fn command(&self) -> Result<UsbChannel, UsbError> {
        Ok(UsbChannel {
            out: self
                .interface
                .endpoint::<Bulk, Out>(session::EP_OUT)
                .map_err(|e| UsbError::Endpoint {
                    what: "EP 0x01 OUT",
                    source: Box::new(e),
                })?,
            inp: self
                .interface
                .endpoint::<Bulk, In>(session::EP_IN)
                .map_err(|e| UsbError::Endpoint {
                    what: "EP 0x81 IN",
                    source: Box::new(e),
                })?,
        })
    }

    /// The EP 0x86 bulk IN data pipe.
    pub fn data(&self) -> Result<UsbData, UsbError> {
        Ok(UsbData {
            ep: self
                .interface
                .endpoint::<Bulk, In>(session::capture::EP_DATA)
                .map_err(|e| UsbError::Endpoint {
                    what: "EP 0x86 IN",
                    source: Box::new(e),
                })?,
            len: 0,
        })
    }
}

/// Open the one loaded scanner (0F05:F135) and its EP1 command pipe pair.
pub fn open_command_channel() -> Result<(Link, UsbChannel), UsbError> {
    let link = Link::open_loaded()?;
    let ch = link.command()?;
    Ok((link, ch))
}

/// EP 0x86 bulk IN. Every wait is bounded; `stop` cancels and waits at most [`CANCEL_WAIT`] per
/// transfer.
pub struct UsbData {
    ep: nusb::Endpoint<Bulk, In>,
    len: usize,
}

impl session::capture::DataChannel for UsbData {
    type Error = std::io::Error;

    fn start(&mut self, len: usize, depth: usize) -> std::io::Result<()> {
        self.len = len;
        for _ in 0..depth {
            self.ep.submit(Buffer::new(len));
        }
        Ok(())
    }

    fn next(&mut self, timeout: Duration) -> std::io::Result<Option<Vec<u8>>> {
        let Some(c) = self.ep.wait_next_complete(timeout) else {
            return Ok(None);
        };
        c.status.map_err(std::io::Error::other)?;
        let n = c.actual_len;
        let mut v = c.buffer.into_vec();
        v.truncate(n);
        self.ep.submit(Buffer::new(self.len));
        Ok(Some(v))
    }

    fn stop(&mut self) -> std::io::Result<()> {
        self.ep.cancel_all();
        for _ in 0..self.ep.pending() {
            if self.ep.wait_next_complete(CANCEL_WAIT).is_none() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "EP 0x86 transfer did not return after cancel",
                ));
            }
        }
        Ok(())
    }
}

/// EP1 bulk pair. Every transfer has a timeout; a timed-out transfer is cancelled and waited
/// for at most [`CANCEL_WAIT`] more.
pub struct UsbChannel {
    out: nusb::Endpoint<Bulk, Out>,
    inp: nusb::Endpoint<Bulk, In>,
}

fn bounded<D: nusb::transfer::EndpointDirection>(
    ep: &mut nusb::Endpoint<Bulk, D>,
    buf: Buffer,
) -> std::io::Result<nusb::transfer::Completion> {
    ep.submit(buf);
    if let Some(c) = ep.wait_next_complete(session::TIMEOUT) {
        return Ok(c);
    }
    ep.cancel_all();
    match ep.wait_next_complete(CANCEL_WAIT) {
        Some(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "no completion within {} ms (transfer cancelled)",
                session::TIMEOUT.as_millis()
            ),
        )),
        None => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "transfer timed out and did not return after cancel",
        )),
    }
}

impl session::Channel for UsbChannel {
    type Error = std::io::Error;

    fn send(&mut self, packet: &session::Packet) -> std::io::Result<()> {
        let c = bounded(&mut self.out, Buffer::from(packet.bytes()))?;
        c.status.map_err(std::io::Error::other)?;
        if c.actual_len != packet.bytes().len() {
            return Err(std::io::Error::other(format!(
                "short OUT: {} of {} bytes",
                c.actual_len,
                packet.bytes().len()
            )));
        }
        Ok(())
    }

    fn receive(&mut self) -> std::io::Result<Vec<u8>> {
        // nusb wants IN lengths in whole packets; the FX2 answers with one short packet.
        let len = self.inp.max_packet_size();
        let c = bounded(&mut self.inp, Buffer::new(len))?;
        c.status.map_err(|e| {
            if e == nusb::transfer::TransferError::Stall {
                std::io::Error::other(
                    "EP 0x81 stalled: the FX2 message engine is stuck (fx2-firmware.md §5.1); power-cycle the scanner and reload the firmware",
                )
            } else {
                std::io::Error::other(e)
            }
        })?;
        let n = c.actual_len;
        let mut v = c.buffer.into_vec();
        v.truncate(n);
        Ok(v)
    }
}

/// [`Control`] and [`eeprom::Bus`] over an nusb interface. Windows only allows control
/// transfers through a claimed interface (WinUSB), so this goes through `Interface` on every OS.
pub struct UsbControl<'a> {
    interface: &'a nusb::Interface,
}

impl UsbControl<'_> {
    /// A vendor request to the device, host to device, with an optional data stage.
    fn out(&self, request: u8, value: u16, index: u16, data: &[u8]) -> Result<(), TransferError> {
        let c = ControlOut { control_type: ControlType::Vendor, recipient: Recipient::Device, request, value, index, data };
        self.interface.control_out(c, TRANSFER_TIMEOUT).wait()
    }

    /// A vendor request to the device, device to host, `len` bytes at most.
    fn inp(&self, request: u8, value: u16, index: u16, len: u16) -> Result<Vec<u8>, TransferError> {
        let c = ControlIn { control_type: ControlType::Vendor, recipient: Recipient::Device, request, value, index, length: len };
        self.interface.control_in(c, TRANSFER_TIMEOUT).wait()
    }
}

impl eeprom::Bus for UsbControl<'_> {
    type Error = TransferError;

    fn select(&mut self, request: u8, value: u16, index: u16) -> Result<(), Self::Error> {
        self.out(request, value, index, &[])
    }

    fn read(&mut self, request: u8, value: u16, index: u16, len: u16) -> Result<Vec<u8>, Self::Error> {
        self.inp(request, value, index, len)
    }
}

impl Control for UsbControl<'_> {
    type Error = TransferError;

    fn vendor_out(&mut self, request: u8, value: u16, data: &[u8]) -> Result<(), Self::Error> {
        self.out(request, value, 0, data)
    }

    fn vendor_in(&mut self, request: u8, value: u16, len: u16) -> Result<Vec<u8>, Self::Error> {
        self.inp(request, value, 0, len)
    }
}
