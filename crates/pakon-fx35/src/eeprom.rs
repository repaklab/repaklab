//! Read-only backup of the scanner's calibration EEPROM (I2C device 2, 16-bit addressing),
//! with the same request sequence TLB.dll uses to read it (docs/re/scanner-control.md §3, §9.2).
//!
//! The only requests this module can produce are vendor `0xA4` (select the I2C device, no data
//! stage) and vendor `0xA9` IN (read up to 32 bytes), both with `wIndex` 0x1234. The [`Bus`]
//! trait has no method that could send a data stage to the device, so there is no write path.

use std::fmt;

use sha2::{Digest, Sha256};

/// Select the I2C device used by the following `0xA9` reads.
pub const REQ_SELECT: u8 = 0xA4;
/// 16-bit-address EEPROM read (IN only here).
pub const REQ_READ: u8 = 0xA9;
/// `wIndex` of every EEPROM request, as TLB sends it.
pub const WINDEX: u16 = 0x1234;
/// I2C device number of the calibration EEPROM (address 0x50 | 2).
pub const DEVICE: u8 = 2;
/// `wValue` of the select request: `((dev | 0x50) << 1) | wide`, dev 2, wide 1.
pub const SELECT_VALUE: u16 = (((DEVICE as u16) | 0x50) << 1) | 1;
/// Most bytes per read request.
pub const CHUNK: usize = 32;
const HEADER: usize = 8;

/// One of the four stored copies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Copy {
    pub file: &'static str,
    pub offset: u16,
    /// Largest accepted `length` (header included); more counts as blank.
    pub max: u32,
    /// Length a healthy unit stores (informational).
    pub expected: u32,
}

/// The copies in TLB's order: section A primary, backup, then section B.
pub const COPIES: [Copy; 4] = [
    Copy {
        file: "sectionA-primary.bin",
        offset: 0x0000,
        max: 0x400,
        expected: 0x18E,
    },
    Copy {
        file: "sectionA-backup.bin",
        offset: 0x0400,
        max: 0x400,
        expected: 0x18E,
    },
    Copy {
        file: "sectionB-primary.bin",
        offset: 0x0800,
        max: 0x200,
        expected: 0x24,
    },
    Copy {
        file: "sectionB-backup.bin",
        offset: 0x0A00,
        max: 0x200,
        expected: 0x24,
    },
];

/// Reflected CRC-32 (init 0xFFFFFFFF, final inversion).
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The 8-byte header, little endian.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub length: u32,
    pub crc: u32,
}

impl Header {
    pub fn parse(b: &[u8]) -> Option<Header> {
        let b: &[u8; HEADER] = b.get(..HEADER)?.try_into().ok()?;
        Some(Header {
            length: u32::from_le_bytes(b[..4].try_into().unwrap()),
            crc: u32::from_le_bytes(b[4..].try_into().unwrap()),
        })
    }

    /// Blank by TLB's rule: length 0 or above the maximum (also below the header size, which
    /// leaves no payload to read).
    pub fn is_blank(&self, max: u32) -> bool {
        self.length < HEADER as u32 || self.length > max
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Blank,
    BadCrc,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Status::Ok => "ok",
            Status::Blank => "blank",
            Status::BadCrc => "bad CRC",
        })
    }
}

/// What was read from one copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyResult {
    pub copy: Copy,
    pub header: Header,
    /// Header + payload exactly as read (just the 8 header bytes if blank).
    pub raw: Vec<u8>,
    /// CRC of the payload as read; `None` if blank.
    pub computed_crc: Option<u32>,
    pub status: Status,
}

/// Judge a header and its payload (pure; the executor only fetches the bytes).
pub fn check(copy: Copy, raw: Vec<u8>) -> Option<CopyResult> {
    let header = Header::parse(&raw)?;
    if header.is_blank(copy.max) {
        return Some(CopyResult {
            copy,
            header,
            raw: raw[..HEADER].to_vec(),
            computed_crc: None,
            status: Status::Blank,
        });
    }
    let payload = raw.get(HEADER..header.length as usize)?;
    let computed = crc32(payload);
    Some(CopyResult {
        copy,
        header,
        raw: raw[..header.length as usize].to_vec(),
        computed_crc: Some(computed),
        status: if computed == header.crc {
            Status::Ok
        } else {
            Status::BadCrc
        },
    })
}

/// The reads of a payload of `len` bytes at `payload_addr`: (address, length) of each chunk.
pub fn payload_reads(payload_addr: u16, len: usize) -> Vec<(u16, u16)> {
    (0..len)
        .step_by(CHUNK)
        .map(|o| (payload_addr + o as u16, (len - o).min(CHUNK) as u16))
        .collect()
}

/// The request sequence of a backup as far as it is known without the device: the header read of
/// each copy (the payload reads follow from the headers). Every read is preceded by the select.
pub fn dry_run_lines() -> Vec<String> {
    let mut v = vec![format!(
        "40 {REQ_SELECT:02X} wValue={SELECT_VALUE:04X} wIndex={WINDEX:04X} wLength=0   select I2C dev {DEVICE}, 16-bit address: sent before EVERY read below, as TLB does"
    )];
    for c in COPIES {
        v.push(format!(
            "C0 {REQ_READ:02X} wValue={:04X} wIndex={WINDEX:04X} wLength={HEADER}   header of {} (blank: re-read once)",
            c.offset, c.file
        ));
        v.push(format!(
            "C0 {REQ_READ:02X} wValue={:04X}.. wIndex={WINDEX:04X} wLength<=32  payload of {} in 32-byte chunks, length from the header (max {:#X}, healthy {:#X})",
            c.offset + HEADER as u16, c.file, c.max, c.expected
        ));
    }
    v
}

/// The two request kinds this module may send. Deliberately no OUT with data.
pub trait Bus {
    type Error: std::error::Error + Send + Sync + 'static;
    /// Vendor OUT `request`, no data stage (`bmRequestType` 0x40, wLength 0).
    fn select(&mut self, request: u8, value: u16, index: u16) -> Result<(), Self::Error>;
    /// Vendor IN (`bmRequestType` 0xC0) of up to `len` bytes.
    fn read(
        &mut self,
        request: u8,
        value: u16,
        index: u16,
        len: u16,
    ) -> Result<Vec<u8>, Self::Error>;
}

#[derive(Debug, thiserror::Error)]
pub enum ReadError<E: std::error::Error + 'static> {
    #[error("transfer failed ({what}): {source}")]
    Transfer { what: String, source: E },
    #[error("short read at {addr:#06x}: wanted {want} bytes, got {got}")]
    Short { addr: u16, want: usize, got: usize },
}

/// One `bEEPromRead` chunk as TLB sends it (CiCmdComm.c 10016130 loop): `A4` select before every
/// `A9` IN read.
fn read_at<B: Bus>(bus: &mut B, addr: u16, len: usize) -> Result<Vec<u8>, ReadError<B::Error>> {
    bus.select(REQ_SELECT, SELECT_VALUE, WINDEX)
        .map_err(|source| ReadError::Transfer {
            what: "A4 select".into(),
            source,
        })?;
    let got = bus
        .read(REQ_READ, addr, WINDEX, len as u16)
        .map_err(|source| ReadError::Transfer {
            what: format!("A9 IN at {addr:#06x}"),
            source,
        })?;
    if got.len() < len {
        return Err(ReadError::Short {
            addr,
            want: len,
            got: got.len(),
        });
    }
    Ok(got[..len].to_vec())
}

/// `bEEPromReadSection`: header (re-read once if blank), then the payload in 32-byte chunks.
pub fn read_copy<B: Bus>(bus: &mut B, copy: Copy) -> Result<CopyResult, ReadError<B::Error>> {
    let mut raw = read_at(bus, copy.offset, HEADER)?;
    let mut header = Header::parse(&raw).expect("8 bytes");
    if header.is_blank(copy.max) {
        raw = read_at(bus, copy.offset, HEADER)?;
        header = Header::parse(&raw).expect("8 bytes");
    }
    if !header.is_blank(copy.max) {
        let len = header.length as usize - HEADER;
        for (addr, n) in payload_reads(copy.offset + HEADER as u16, len) {
            raw.extend(read_at(bus, addr, n as usize)?);
        }
    }
    Ok(check(copy, raw).expect("header and payload are complete"))
}

/// Read all four copies. `progress` gets each copy's index first.
pub fn read_all<B: Bus>(
    bus: &mut B,
    mut progress: impl FnMut(usize),
) -> Result<Vec<CopyResult>, ReadError<B::Error>> {
    let mut out = Vec::new();
    for (i, c) in COPIES.iter().enumerate() {
        progress(i);
        out.push(read_copy(bus, *c)?);
    }
    Ok(out)
}

impl CopyResult {
    pub fn summary_line(&self) -> String {
        format!(
            "{:<22} offset {:#06x}  length {:#06x}  stored CRC {:08x}  computed CRC {}  {}  sha256 {}",
            self.copy.file,
            self.copy.offset,
            self.header.length,
            self.header.crc,
            self.computed_crc
                .map_or("--------".to_string(), |c| format!("{c:08x}")),
            self.status,
            sha256_hex(&self.raw)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A section as stored: header + payload, `len` total.
    fn section(payload: &[u8]) -> Vec<u8> {
        let mut v = ((payload.len() + HEADER) as u32).to_le_bytes().to_vec();
        v.extend(crc32(payload).to_le_bytes());
        v.extend(payload);
        v
    }

    #[derive(Debug, thiserror::Error)]
    #[error("model")]
    struct ModelErr;

    /// A device with a 4 KiB EEPROM that records every request.
    struct Model {
        mem: Vec<u8>,
        sent: Vec<(bool, u8, u16, u16, usize)>, // (is_in, request, value, index, len)
    }

    impl Bus for Model {
        type Error = ModelErr;
        fn select(&mut self, request: u8, value: u16, index: u16) -> Result<(), ModelErr> {
            self.sent.push((false, request, value, index, 0));
            Ok(())
        }
        fn read(
            &mut self,
            request: u8,
            value: u16,
            index: u16,
            len: u16,
        ) -> Result<Vec<u8>, ModelErr> {
            self.sent.push((true, request, value, index, len as usize));
            Ok(self.mem[value as usize..][..len as usize].to_vec())
        }
    }

    /// Header parse and CRC check: good, corrupted and blank copies.
    #[test]
    fn check_ok_badcrc_blank() {
        let payload: Vec<u8> = (0..0x40u8).collect();
        let good = section(&payload);
        let r = check(COPIES[2], good.clone()).unwrap();
        assert_eq!(r.status, Status::Ok);
        assert_eq!(r.header.length, 0x48);
        assert_eq!(r.computed_crc, Some(r.header.crc));
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);

        let mut bad = good;
        bad[20] ^= 1;
        assert_eq!(check(COPIES[2], bad).unwrap().status, Status::BadCrc);

        let blank = check(COPIES[2], vec![0xFF; 8]).unwrap(); // 0xFFFFFFFF > max
        assert_eq!(blank.status, Status::Blank);
        assert_eq!(check(COPIES[0], vec![0; 8]).unwrap().status, Status::Blank);
    }

    /// The executor sends only A4 (no data) and A9 IN, always with wIndex 0x1234, reads
    /// the payload in 32-byte chunks and re-reads a blank header once.
    #[test]
    fn executor_sends_only_select_and_reads() {
        let mut mem = vec![0xFF; 0x1000];
        let p: Vec<u8> = (0..0x4Bu8).collect(); // 8 + 75 = 83 bytes: chunks 32, 32, 11
        let s = section(&p);
        mem[..s.len()].copy_from_slice(&s);
        mem[0x400..0x400 + 8].fill(0); // blank backup
        let s = section(&[7; 0x1C]);
        mem[0x800..0x800 + s.len()].copy_from_slice(&s);
        let mut m = Model { mem, sent: vec![] };
        let res = read_all(&mut m, |_| {}).unwrap();
        let st: Vec<_> = res.iter().map(|r| r.status).collect();
        assert_eq!(st, [Status::Ok, Status::Blank, Status::Ok, Status::Blank]);
        assert_eq!(res[0].raw, section(&p));

        // As TLB: A4 select (OUT, no data) before every A9 IN read, all with wIndex 0x1234.
        for pair in m.sent.chunks(2) {
            assert_eq!(pair[0], (false, 0xA4, 0x00A5, 0x1234, 0));
            assert!(pair[1].0 && pair[1].1 == 0xA9 && pair[1].3 == 0x1234 && pair[1].4 <= 32);
        }
        let reads: Vec<_> = m.sent.iter().filter(|s| s.0).map(|s| (s.2, s.4)).collect();
        assert_eq!(reads[..4], [(0, 8), (8, 32), (40, 32), (72, 11)]);
        // blank backup: header read twice, nothing else
        let backup = reads.iter().filter(|r| r.0 == 0x400).count();
        assert_eq!(backup, 2);
    }
}
