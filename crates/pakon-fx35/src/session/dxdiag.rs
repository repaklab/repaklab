//! Read-only diagnosis of the film-guide (DX) sensors: the PicL data-EEPROM DX table and the
//! live ADC readings (docs/re/capture-xp.md §4).
//!
//! - DX table: for each data-EEPROM address 2..=0x0D, `WRITE PicL 0x0B = {address}` (NL050A's raw
//!   data-EEPROM *read*: it copies that byte into the reply buffer, pic-firmware.md §3.1), the
//!   STATUS polls TLB sends after any PIC write, then `READ PicL 0x07` (1 byte, the reply buffer).
//!   Addresses 2-5 are the DX levels, 6-9 the guide thresholds (6 = channel 0, 8 = channel 2),
//!   0x0A-0x0D the DX pot values. 0x0B is not sent by the original software; the user approved
//!   this read (2026-12-06).
//! - Live readings: `READ PicL 0x93`, 4 bytes = the latest readings of ADC channels 0-3, as TLB's
//!   track test reads them (also in the run-5 capture). The PIC answers with an error until it has
//!   taken enough samples, so an error reply is reported and the read repeated, not fatal.
//!
//! Nothing here writes: 0x0B and 0x07 only read, and the compile-time check below refuses any
//! forbidden command byte or bootloader address.

use super::init::{safe, write};
use super::{
    Channel, Decode, Model, Packet, ProbeError, Reply, Request, Step, find_picm, interpret, step,
    transact,
};

/// The DX table in the PicL data EEPROM (capture-xp.md §4.2).
pub const TABLE: std::ops::RangeInclusive<u8> = 0x02..=0x0D;
/// Live-reading samples and the gap between them.
pub const SAMPLES: u32 = 10;
pub const SAMPLE_GAP_MS: u64 = 200;

const EE_READ: u8 = 0x0B;
const FETCH: u8 = 0x07;
const LIVE: u8 = 0x93;

/// `02 04 <PicL> 01 0B <address>`: put data-EEPROM byte `address` into the reply buffer.
pub const fn ee_select(l: u8, address: u8) -> Request {
    Request {
        name: "PicL data-EEPROM read select (WRITE 0x0B = addr)",
        packet: Packet::write(l, EE_READ, &[address]),
        source: "NL050A handler for 0x0B (raw data-EEPROM read, pic-firmware.md §3.1); not sent by TLB",
        decode: Decode::Ack,
    }
}

/// `01 03 <PicL> 01 07`: the reply buffer, 1 byte.
pub const fn ee_fetch(l: u8) -> Request {
    Request {
        name: "PicL reply buffer (READ 0x07, 1 byte)",
        packet: Packet::read(l, 1, FETCH),
        source: "NL050A 0x07 (return the reply buffer), as bDrvGetDevInfo fetches DevInfo",
        decode: Decode::Raw,
    }
}

/// `01 03 <PicL> 04 93`: ADC channels 0-3.
pub const fn live(l: u8) -> Request {
    Request {
        name: "PicL sensor readings (READ 0x93, 4 bytes)",
        packet: Packet::read(l, 4, LIVE),
        source: "TLB track test (bDrvGetRegisterArray 0x93); capture run 5",
        decode: Decode::Raw,
    }
}

const _: () = {
    let mut a = *TABLE.start();
    while a <= *TABLE.end() {
        assert!(safe(&ee_select(0x40, a).packet) && safe(&ee_select(0x20, a).packet));
        a += 1;
    }
    assert!(safe(&ee_fetch(0x40).packet) && safe(&live(0x40).packet));
    assert!(safe(&ee_fetch(0x20).packet) && safe(&live(0x20).packet));
};

/// What the diagnosis read.
#[derive(Debug, Clone)]
pub struct Diag {
    pub model: Model,
    /// `(address, value)` for each address of [`TABLE`].
    pub table: Vec<(u8, u8)>,
    /// ADC channels 0-3 per successful sample.
    pub live: Vec<[u8; 4]>,
}

/// The PicM ping (for the model), the DX table, then [`SAMPLES`] live readings.
pub fn run<C: Channel>(
    ch: &mut C,
    mut report: impl FnMut(&Step),
) -> Result<Diag, ProbeError<C::Error>> {
    let report = &mut report;
    let model = find_picm(ch, report)?;
    let l = model.pic_l();
    let mut table = Vec::new();
    for a in TABLE {
        write(ch, model, &ee_select(l, a), report)?;
        let Reply::Data { data, .. } = step(ch, &ee_fetch(l), report)? else {
            unreachable!("interpret rejects host replies to a READ")
        };
        table.push((a, data[0]));
    }
    let req = live(l);
    let mut samples = Vec::new();
    for _ in 0..SAMPLES {
        let (raw, reply) = transact(ch, &req)?;
        let answer = interpret(&req, &reply).unwrap_or_else(|e| format!("not answered: {e}"));
        if let Reply::Data { data, .. } = &reply
            && !answer.starts_with("not answered")
        {
            samples.push([data[0], data[1], data[2], data[3]]);
        }
        report(&Step {
            request: req,
            raw,
            answer,
        });
        ch.delay(SAMPLE_GAP_MS);
    }
    Ok(Diag {
        model,
        table,
        live: samples,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The packets on the wire: the select is the documented read form, never 0x0A (the write).
    #[test]
    fn packets() {
        assert_eq!(ee_select(0x40, 6).packet.bytes(), [0x02, 0x04, 0x40, 0x01, 0x0B, 0x06]);
        assert_eq!(ee_fetch(0x40).packet.bytes(), [0x01, 0x03, 0x40, 0x01, 0x07]);
        assert_eq!(live(0x40).packet.bytes(), [0x01, 0x03, 0x40, 0x04, 0x93]);
    }
}
