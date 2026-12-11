//! DX edge-code reading, host side (work/reports/dx-read.txt §5.3-5.5): the parser of the PicL
//! `0x90` replies (the DX event queue), the decode of the 21-bit and 12-bit codes, the
//! product/generation vote, the pairing of codes with their film positions, and the reader of
//! Kodak's `common-ProdCodeTable.dpi` (bundled; film ISO and label per product/generation). Pure
//! functions; nothing here talks to the scanner.
//!
//! A reply is `d0:d1` = the PIC's TMR1 (big-endian), `d2` = record count, then five-byte
//! records `{type | flags, side, b2, b3, b4}` from `d3`; a slot whose type nibble is 0 is empty.
//! Types: 3 = 21-bit code (`b2` bits 0-7, `b3` bits 8-15, `b4` bits 16-20), 4 = 12-bit code,
//! 5 = code position (`b2:b3` = TMR1), 7/8 = guide sensor covered / uncovered. `side` 1 = top
//! sensor pair, 2 = bottom. The type byte also carries the PIC's flag bits 4-7; bit 7 is seen
//! with backward codes.

use std::path::Path;

/// Raw replies are kept as the data bytes of the `0x90` read (28 or 30 bytes).
pub type Reply = Vec<u8>;

/// One record of a reply with its position resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// Record type (low nibble of the type byte): 3, 4, 5, 7, 8 (others are kept as read).
    pub kind: u8,
    /// High nibble of the type byte (the PIC's flag bits).
    pub flags: u8,
    /// 1 = top sensor pair, 2 = bottom (guide records: the sensor mask).
    pub side: u8,
    pub b: [u8; 3],
    /// TMR1 position extended with its wrap count: for types 5/7/8 the record's own counter,
    /// for the others the time of the reply.
    pub pos: u32,
}

/// TMR1 counts behind `now` after which a record's counter is taken to belong to the previous
/// wrap (TLB's rule, dx-read.txt §2).
const BEHIND: u32 = 10_000;

/// Parse replies in the order read: the TMR1 wrap rule (a wrap when the 16-bit value decreases
/// between replies) and every non-empty record slot.
pub fn parse_replies(replies: &[Reply]) -> Vec<Record> {
    let mut out = Vec::new();
    let mut wraps = 0u32;
    let mut last = 0u16;
    for d in replies {
        if d.len() < 3 {
            continue;
        }
        let now16 = u16::from_be_bytes([d[0], d[1]]);
        if now16 < last {
            wraps += 1;
        }
        last = now16;
        let now = wraps << 16 | now16 as u32;
        for k in 0..(d[2] as usize).min(5) {
            let o = 3 + 5 * k;
            if d.len() < o + 5 || d[o] & 0x0F == 0 {
                continue;
            }
            let kind = d[o] & 0x0F;
            let b = [d[o + 2], d[o + 3], d[o + 4]];
            let pos = if matches!(kind, 5 | 7 | 8) {
                let mut p = wraps << 16 | (b[0] as u32) << 8 | b[1] as u32;
                if p + BEHIND < now {
                    p += 0x10000;
                }
                p
            } else {
                now
            };
            out.push(Record {
                kind,
                flags: d[o] & 0xF0,
                side: d[o + 1],
                b,
                pos,
            });
        }
    }
    out
}

/// A decoded code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Code {
    pub side: u8,
    /// 3 (21 bits, with a frame field) or 4 (12 bits).
    pub kind: u8,
    pub product: u8,
    pub generation: u8,
    /// Frame field of a 21-bit code (values above 121 mean value - 128), `None` for type 4.
    pub field: Option<i16>,
    /// Even parity and the must-be-zero bit held.
    pub valid: bool,
    /// Position of the code (see [`pair_positions`]), if one was paired.
    pub pos: Option<u32>,
    /// The code's bits as the record holds them (21 for type 3, 12 for type 4; bit 0 = the
    /// record's `b2` bit 0), for drawing the code.
    pub bits: u32,
    /// Read film end first (the PIC's flag bit 7 seen at or before it): its position record
    /// follows the code instead of preceding it.
    pub backward: bool,
}

impl Code {
    /// Frame number and half-frame flag of the frame field (inferred meaning: 2 x frame + half).
    pub fn frame(&self) -> Option<(i16, bool)> {
        self.field.map(|f| (f.div_euclid(2), f.rem_euclid(2) == 1))
    }
}

/// Decode a type-3 record: 21 bits, even parity over all of them, bit 13 zero; product bits
/// 20-14, generation bits 12-9, frame field bits 8-2.
pub fn decode_type3(side: u8, b: [u8; 3]) -> Code {
    let raw = (b[2] as u32 & 0x1F) << 16 | (b[1] as u32) << 8 | b[0] as u32;
    let mut f = (raw >> 2 & 0x7F) as i16;
    if f > 121 {
        f -= 128;
    }
    Code {
        side,
        kind: 3,
        product: (raw >> 14 & 0x7F) as u8,
        generation: (raw >> 9 & 0x0F) as u8,
        field: Some(f),
        valid: raw.count_ones() % 2 == 0 && raw >> 13 & 1 == 0,
        pos: None,
        bits: raw,
        backward: false,
    }
}

/// Decode a type-4 record: 12 bits (`b[0]` and the low five bits of `b[1]`), bit 5 of `b[1]`
/// zero, even parity; product and generation only.
pub fn decode_type4(side: u8, b: [u8; 3]) -> Code {
    let bits = (b[1] as u32 & 0x1F) << 8 | b[0] as u32;
    Code {
        side,
        kind: 4,
        product: (b[0] >> 6 | (b[1] & 0x1F) << 2) & 0x7F,
        generation: b[0] >> 1 & 0x0F,
        field: None,
        valid: bits.count_ones() % 2 == 0 && b[1] & 0x20 == 0,
        pos: None,
        bits,
        backward: false,
    }
}

/// Decode the code records and pair them with positions, per side: a forward code is preceded
/// by its type-5 position record, a backward one (flag bit 7 seen on a record at or before it)
/// followed by it. Codes without a position keep `pos = None`. Order of the records is kept.
pub fn pair_positions(records: &[Record]) -> Vec<Code> {
    let mut codes: Vec<Code> = Vec::new();
    // Per side (index side - 1): the last unpaired position, and the code waiting for one.
    let mut pending_pos: [Option<u32>; 2] = [None; 2];
    let mut waiting: [Option<usize>; 2] = [None; 2];
    let mut backward = false;
    for r in records {
        backward |= r.flags & 0x80 != 0;
        let s = match r.side {
            1 => 0,
            2 => 1,
            _ => continue,
        };
        match r.kind {
            3 | 4 => {
                let mut c = if r.kind == 3 {
                    decode_type3(r.side, r.b)
                } else {
                    decode_type4(r.side, r.b)
                };
                c.backward = backward;
                if let Some(p) = pending_pos[s].take() {
                    c.pos = Some(p);
                } else if backward {
                    waiting[s] = Some(codes.len());
                }
                codes.push(c);
            }
            5 => match waiting[s].take() {
                Some(i) => codes[i].pos = Some(r.pos),
                None => pending_pos[s] = Some(r.pos),
            },
            _ => {}
        }
    }
    codes
}

/// The voted film code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vote {
    pub product: u8,
    pub generation: u8,
    /// Valid codes that agree / valid codes / all codes read.
    pub votes: usize,
    pub valid: usize,
    pub total: usize,
}

/// Majority vote of product and generation over the valid codes (the earliest wins a tie).
pub fn vote(codes: &[Code]) -> Option<Vote> {
    let valid: Vec<&Code> = codes.iter().filter(|c| c.valid).collect();
    let mut best: Option<((u8, u8), usize)> = None;
    for c in &valid {
        let key = (c.product, c.generation);
        let n = valid
            .iter()
            .filter(|o| (o.product, o.generation) == key)
            .count();
        if best.is_none_or(|(_, bn)| n > bn) {
            best = Some((key, n));
        }
    }
    best.map(|((product, generation), votes)| Vote {
        product,
        generation,
        votes,
        valid: valid.len(),
        total: codes.len(),
    })
}

/// Everything read from a scan's replies.
#[derive(Debug, Clone)]
pub struct Reading {
    pub codes: Vec<Code>,
    pub vote: Option<Vote>,
}

/// Parse, decode, pair and vote.
pub fn read(replies: &[Reply]) -> Reading {
    let codes = pair_positions(&parse_replies(replies));
    let vote = vote(&codes);
    Reading { codes, vote }
}

/// Name of the raw-replies file in an older scan directory (new scans keep the replies in
/// scan.toml's [dx]).
pub const FILE: &str = "dx.txt";

/// Fewest agreeing valid codes before `frames` takes the film code on its own: one 21-bit
/// parity-checked code can still be a false positive (half of random bit patterns pass).
pub const MIN_VOTES: usize = 2;

/// The reading of the scan's raw replies: scan.toml [dx] replies, else `dir/dx.txt`; `None` if
/// the scan kept none (DX not read).
pub fn read_dir(dir: &Path) -> Result<Option<Reading>, String> {
    if let Ok(m) = crate::meta::ScanMeta::read_dir(dir)
        && m.toml
    {
        return m.dx_replies().transpose().map(|r| r.map(|r| read(&r)));
    }
    let p = dir.join(FILE);
    match crate::pack::read_to_string(&p) {
        Ok(t) => Ok(Some(read(&replies_from_text(&t)?))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", p.display())),
    }
}

/// The raw replies as text for the scan directory (`dx.txt`): one `reply <hex bytes>` line per
/// reply, `#` lines are comments.
pub fn replies_to_text(replies: &[Reply]) -> String {
    let mut t = String::from(
        "# raw PicL 0x90 replies read during the scan (data bytes: TMR1 hi lo, count, records of 5)\n",
    );
    for d in replies {
        let h: Vec<String> = d.iter().map(|b| format!("{b:02X}")).collect();
        t.push_str(&format!("reply {}\n", h.join(" ")));
    }
    t
}

/// Inverse of [`replies_to_text`]; unreadable lines are errors.
pub fn replies_from_text(t: &str) -> Result<Vec<Reply>, String> {
    let mut out = Vec::new();
    for (n, line) in t.lines().enumerate() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("reply ") else {
            continue;
        };
        let d: Result<Vec<u8>, _> = rest
            .split_whitespace()
            .map(|x| u8::from_str_radix(x, 16))
            .collect();
        out.push(d.map_err(|e| format!("dx.txt line {}: {e}", n + 1))?);
    }
    Ok(out)
}

/// The bundle name of the film table.
pub const PROD_TABLE: &str = "dataPathItems/common/common-ProdCodeTable.dpi";

/// Film speed and label per product/generation (Kodak's data: bundled, or from an install).
#[derive(Debug, Clone)]
pub struct ProdTable {
    /// 128 rows of 16 ISO values (0 = unassigned).
    rows: Vec<[u32; 16]>,
    labels: Vec<String>,
}

impl ProdTable {
    /// Parse the table text: `#` lines are comments except the row labels `# <n> <label>`
    /// (and `# ProdCode <n>`) in front of row `n`; data lines are 16 integers; exactly 128 rows.
    pub fn parse(text: &str) -> Result<ProdTable, String> {
        let mut rows: Vec<[u32; 16]> = Vec::new();
        let mut labels: Vec<String> = Vec::new();
        let mut label = String::new();
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if let Some(c) = line.strip_prefix('#') {
                let mut it = c.trim().splitn(2, char::is_whitespace);
                let (first, rest) = (it.next().unwrap_or(""), it.next().unwrap_or("").trim());
                if first == "ProdCode" {
                    if rest.parse::<usize>().ok() == Some(rows.len()) {
                        label.clear();
                    }
                } else if first.parse::<usize>().ok() == Some(rows.len()) {
                    label = rest.to_string();
                }
                continue;
            }
            if line.is_empty() {
                continue;
            }
            let v: Result<Vec<u32>, _> = line.split_whitespace().map(str::parse).collect();
            let v = v.map_err(|e| format!("line {}: {e}", n + 1))?;
            let row: [u32; 16] = v
                .try_into()
                .map_err(|v: Vec<u32>| format!("line {}: {} values, expected 16", n + 1, v.len()))?;
            rows.push(row);
            labels.push(std::mem::take(&mut label));
        }
        if rows.len() != 128 {
            return Err(format!("{} data rows, expected 128", rows.len()));
        }
        Ok(ProdTable { rows, labels })
    }

    /// Read `common-ProdCodeTable.dpi` from a user's install (any directory
    /// [`crate::render::data::com_server_dir`] accepts): the override of [`ProdTable::bundled`].
    pub fn load(install: &Path) -> Result<ProdTable, String> {
        ProdTable::from_source(&crate::render::data::Source::dir(install)?)
    }

    /// The table bundled with the project (Kodak's data, `data/kodak`).
    pub fn bundled() -> Result<ProdTable, String> {
        ProdTable::from_source(&crate::render::data::Source::embedded())
    }

    pub fn from_source(src: &crate::render::data::Source) -> Result<ProdTable, String> {
        let rel = PROD_TABLE;
        ProdTable::parse(&src.text(rel)?).map_err(|e| format!("{rel}: {e}"))
    }

    /// Film ISO of a code (`None` = unassigned or out of range).
    pub fn iso(&self, product: u8, generation: u8) -> Option<u32> {
        let v = *self.rows.get(product as usize)?.get(generation as usize)?;
        (v != 0).then_some(v)
    }

    /// The manufacturer / product-line label of a product (may be empty).
    pub fn label(&self, product: u8) -> &str {
        self.labels.get(product as usize).map_or("", String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 21-bit code with product 43, generation 1, frame field 9, even parity.
    fn code_bits(product: u32, gen_: u32, field: u32) -> [u8; 3] {
        let mut raw = product << 14 | gen_ << 9 | field << 2;
        if raw.count_ones() % 2 == 1 {
            raw |= 1;
        }
        [raw as u8, (raw >> 8) as u8, (raw >> 16) as u8]
    }

    fn reply(tmr: u16, recs: &[[u8; 5]]) -> Reply {
        let mut d = vec![(tmr >> 8) as u8, tmr as u8, recs.len().max(1) as u8];
        for r in recs {
            d.extend(r);
        }
        d.resize(28, 0);
        d
    }

    /// A type-5/type-3 pair decodes (parity good), a flipped bit makes the code invalid, the
    /// vote ignores it, TMR1 wraps extend the position.
    #[test]
    fn pair_decode_and_vote() {
        let c = code_bits(43, 1, 9);
        let mut bad = c;
        bad[0] ^= 0x10;
        let t5 = |side, tmr: u16| [0x05, side, (tmr >> 8) as u8, tmr as u8, 0];
        let t3 = |side, b: [u8; 3]| [0x03, side, b[0], b[1], b[2]];
        let replies = vec![
            reply(0xF000, &[t5(1, 0xEF00), t3(1, c), t5(1, 0xEF80), t3(1, bad)]),
            // TMR1 wrapped: now 0x0100 < 0xF000
            reply(0x0100, &[t5(2, 0x0050), t3(2, c)]),
        ];
        let r = read(&replies);
        assert_eq!(r.codes.len(), 3);
        assert!(r.codes[0].valid && !r.codes[1].valid && r.codes[2].valid);
        assert_eq!((r.codes[0].product, r.codes[0].generation), (43, 1));
        assert_eq!(r.codes[0].frame(), Some((4, true)));
        assert_eq!(r.codes[0].pos, Some(0xEF00));
        assert_eq!(r.codes[2].pos, Some(0x1_0050));
        let v = r.vote.unwrap();
        assert_eq!((v.product, v.generation, v.votes, v.valid, v.total), (43, 1, 2, 2, 3));
        // the text form round-trips
        assert_eq!(replies_from_text(&replies_to_text(&replies)).unwrap(), replies);
    }

    /// Type 4 (12 bits) and the leader-mark frame field.
    #[test]
    fn short_code_and_leader() {
        // product 43 = 0b0101011, generation 1: a = product bits 0-1 << 6 | gen << 1 | parity
        let (p, g) = (43u32, 1u32);
        let mut bits = (p >> 2) << 8 | (p & 3) << 6 | g << 1;
        if bits.count_ones() % 2 == 1 {
            bits |= 1;
        }
        let c = decode_type4(2, [bits as u8, (bits >> 8) as u8, 0]);
        assert!(c.valid && (c.product, c.generation) == (43, 1) && c.field.is_none());
        let l = decode_type3(1, code_bits(43, 1, 126));
        assert_eq!(l.field, Some(-2));
    }

    /// The table parser on a synthetic 128 x 16 text with label lines; the real file is never
    /// embedded.
    #[test]
    fn table_parser() {
        let mut t = String::from("# header comment\n");
        for p in 0..128 {
            if p == 0 {
                t.push_str("# ProdCode 0\n");
            } else if p == 43 {
                t.push_str("# 43 TEST FILM 135\n");
            } else {
                t.push_str(&format!("# {p}\n"));
            }
            let row: Vec<String> = (0..16)
                .map(|g| if p == 43 && g == 1 { "400".into() } else { "0".into() })
                .collect();
            t.push_str(&row.join(" "));
            t.push('\n');
        }
        let tab = ProdTable::parse(&t).unwrap();
        assert_eq!(tab.iso(43, 1), Some(400));
        assert_eq!(tab.iso(43, 2), None);
        assert_eq!(tab.label(43), "TEST FILM 135");
        assert_eq!(tab.label(5), "");
        assert!(ProdTable::parse("1 2 3\n").is_err());
    }
}
