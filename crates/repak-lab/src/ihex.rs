//! Minimal Intel HEX reader for FX2 firmware images (16-bit address space).

use std::fmt;

/// A contiguous block of bytes to be written at `addr`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub addr: u16,
    pub data: Vec<u8>,
}

impl Segment {
    /// Address one past the last byte, as u32 so a segment ending at 0xFFFF fits.
    pub fn end(&self) -> u32 {
        self.addr as u32 + self.data.len() as u32
    }
}

/// A parsed firmware image: segments sorted by address, adjacent records merged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Image {
    pub segments: Vec<Segment>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum HexError {
    #[error("line {line}: {msg}")]
    Syntax { line: usize, msg: &'static str },
    #[error("line {line}: checksum mismatch")]
    Checksum { line: usize },
    #[error("line {line}: record type {kind:#04x} not supported (FX2 images are 16-bit)")]
    Unsupported { line: usize, kind: u8 },
    #[error("line {line}: data overlaps an earlier record at {addr:#06x}")]
    Overlap { line: usize, addr: u16 },
    #[error("no end-of-file record")]
    MissingEof,
}

/// One data record as it appears in the file, at most [`MAX_RECORD`] bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub addr: u16,
    pub data: Vec<u8>,
}

/// Longest record the original loader sends in one transfer: `F235Ldr.sys` splits every hex
/// line into pieces of at most 16 bytes (docs/re/drivers.md §2.3).
pub const MAX_RECORD: usize = 16;

/// The data records of `text` in file order, each line split into pieces of at most
/// [`MAX_RECORD`] bytes, empty records dropped. Checks the same things as [`Image::parse`]
/// (syntax, checksums, end record, no overlaps).
pub fn parse_records(text: &str) -> Result<Vec<Record>, HexError> {
    parse_with_records(text).map(|(_, records)| records)
}

/// [`Image::parse`] and [`parse_records`] of the same text, read once.
pub fn parse_with_records(text: &str) -> Result<(Image, Vec<Record>), HexError> {
    let lines = read_lines(text)?;
    let image = Image::from_lines(lines.clone())?;
    let mut out = Vec::new();
    for (_, addr, data) in lines {
        for (i, piece) in data.chunks(MAX_RECORD).enumerate() {
            out.push(Record {
                addr: addr + (i * MAX_RECORD) as u16,
                data: piece.to_vec(),
            });
        }
    }
    Ok((image, out))
}

/// Every data record as (line, address, bytes), in file order.
fn read_lines(text: &str) -> Result<Vec<(usize, u16, Vec<u8>)>, HexError> {
    let mut records: Vec<(usize, u16, Vec<u8>)> = Vec::new();
    let mut saw_eof = false;

    for (i, raw) in text.lines().enumerate() {
        let line = i + 1;
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        if saw_eof {
            return Err(HexError::Syntax {
                line,
                msg: "data after end-of-file record",
            });
        }
        let body = raw.strip_prefix(':').ok_or(HexError::Syntax {
            line,
            msg: "missing ':'",
        })?;
        let bytes = decode_hex(body).ok_or(HexError::Syntax {
            line,
            msg: "bad hex digits",
        })?;
        if bytes.len() < 5 || bytes.len() != bytes[0] as usize + 5 {
            return Err(HexError::Syntax {
                line,
                msg: "length field does not match record",
            });
        }
        if bytes.iter().fold(0u8, |a, b| a.wrapping_add(*b)) != 0 {
            return Err(HexError::Checksum { line });
        }
        let addr = u16::from_be_bytes([bytes[1], bytes[2]]);
        let data = &bytes[4..bytes.len() - 1];
        match bytes[3] {
            0x00 => {
                if addr as u32 + data.len() as u32 > 0x1_0000 {
                    return Err(HexError::Syntax {
                        line,
                        msg: "record crosses 64 KiB",
                    });
                }
                if !data.is_empty() {
                    records.push((line, addr, data.to_vec()));
                }
            }
            0x01 => saw_eof = true,
            kind => return Err(HexError::Unsupported { line, kind }),
        }
    }
    if !saw_eof {
        return Err(HexError::MissingEof);
    }
    Ok(records)
}

impl Image {
    pub fn parse(text: &str) -> Result<Self, HexError> {
        Image::from_lines(read_lines(text)?)
    }

    /// The image of the data records `records` (from [`read_lines`]): sorted by address,
    /// adjacent records joined, overlaps refused.
    fn from_lines(mut records: Vec<(usize, u16, Vec<u8>)>) -> Result<Self, HexError> {
        records.sort_by_key(|r| r.1);
        let mut segments: Vec<Segment> = Vec::new();
        for (line, addr, data) in records {
            match segments.last_mut() {
                Some(last) if last.end() > addr as u32 => {
                    return Err(HexError::Overlap { line, addr });
                }
                Some(last) if last.end() == addr as u32 => last.data.extend_from_slice(&data),
                _ => segments.push(Segment { addr, data }),
            }
        }
        Ok(Image { segments })
    }

    /// Write the image as Intel HEX, 16 data bytes per record.
    pub fn to_hex(&self) -> String {
        let mut out = String::new();
        for s in &self.segments {
            for (i, chunk) in s.data.chunks(16).enumerate() {
                let addr = s.addr + (i * 16) as u16;
                let mut rec = vec![chunk.len() as u8, (addr >> 8) as u8, addr as u8, 0x00];
                rec.extend_from_slice(chunk);
                rec.push(rec.iter().fold(0u8, |a, b| a.wrapping_sub(*b)));
                out.push(':');
                out.extend(rec.iter().map(|b| format!("{b:02X}")));
                out.push('\n');
            }
        }
        out.push_str(":00000001FF\n");
        out
    }

    pub fn total_bytes(&self) -> usize {
        self.segments.iter().map(|s| s.data.len()).sum()
    }

    /// SHA-256 of the memory contents (address, length, bytes per segment), as lowercase hex.
    /// The same as long as the bytes and addresses are, however the file was formatted.
    pub fn digest(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        for s in &self.segments {
            h.update(s.addr.to_be_bytes());
            h.update((s.data.len() as u32).to_be_bytes());
            h.update(&s.data);
        }
        crate::bytes::lower_hex(&h.finalize())
    }
}

impl fmt::Display for Image {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for s in &self.segments {
            writeln!(
                f,
                "{:04X}-{:04X}  {:5} bytes",
                s.addr,
                s.end() - 1,
                s.data.len()
            )?;
        }
        write!(
            f,
            "total {} bytes in {} segments",
            self.total_bytes(),
            self.segments.len()
        )
    }
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_merges_adjacent_records() {
        let hex = ":0300000002000AF1\n:02000300AABB96\n:01001000559A\n:00000001FF\n";
        let img = Image::parse(hex).unwrap();
        assert_eq!(
            img.segments,
            vec![
                Segment {
                    addr: 0x0000,
                    data: vec![0x02, 0x00, 0x0A, 0xAA, 0xBB]
                },
                Segment {
                    addr: 0x0010,
                    data: vec![0x55]
                },
            ]
        );
    }

    #[test]
    fn to_hex_round_trips() {
        let img = Image::parse(":0300000002000AF1\n:02000300AABB96\n:01001000559A\n:00000001FF\n")
            .unwrap();
        assert_eq!(Image::parse(&img.to_hex()).unwrap(), img);
        let big = Image {
            segments: vec![Segment {
                addr: 0x1FF8,
                data: (0..40).collect(),
            }],
        };
        assert_eq!(Image::parse(&big.to_hex()).unwrap(), big);
    }

    #[test]
    fn rejects_bad_checksum() {
        assert_eq!(
            Image::parse(":0300000002000AF2\n:00000001FF\n"),
            Err(HexError::Checksum { line: 1 })
        );
    }

    #[test]
    fn requires_eof() {
        assert_eq!(
            Image::parse(":0300000002000AF1\n"),
            Err(HexError::MissingEof)
        );
    }

    #[test]
    fn rejects_overlap() {
        let hex = ":0300000002000AF1\n:0100010055A9\n:00000001FF\n";
        assert!(matches!(Image::parse(hex), Err(HexError::Overlap { .. })));
    }
}
