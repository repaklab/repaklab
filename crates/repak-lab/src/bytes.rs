//! 16-bit samples as little-endian bytes: the byte order of every raw plane and table the
//! scanner sends and we store (strip.raw, strip-ir.raw, the dark/bright tables).

/// The samples as little-endian bytes.
pub fn u16s_to_le(v: &[u16]) -> Vec<u8> {
    let mut b = Vec::with_capacity(v.len() * 2);
    extend_le(&mut b, v);
    b
}

/// Appends the samples to `out` as little-endian bytes (for a reused buffer).
pub fn extend_le(out: &mut Vec<u8>, v: &[u16]) {
    out.reserve(v.len() * 2);
    for s in v {
        out.extend_from_slice(&s.to_le_bytes());
    }
}

/// Little-endian bytes as samples; an odd last byte is ignored.
pub fn u16s_from_le(b: &[u8]) -> Vec<u16> {
    b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect()
}

/// 32-bit values (the bright tables) as little-endian bytes.
pub fn u32s_to_le(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// Little-endian bytes as 32-bit values; a partial last value is ignored.
pub fn u32s_from_le(b: &[u8]) -> Vec<u32> {
    b.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

/// The bytes as lowercase hex without separators (how digests are printed).
pub fn lower_hex(b: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        let _ = write!(s, "{x:02x}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let v = [0x0102u16, 0xFFFE, 0];
        let b = u16s_to_le(&v);
        assert_eq!(b, [2, 1, 0xFE, 0xFF, 0, 0]);
        assert_eq!(u16s_from_le(&b), v);
        assert_eq!(u16s_from_le(&b[..5]), v[..2]);
        assert_eq!(u32s_from_le(&u32s_to_le(&[7, u32::MAX])), [7, u32::MAX]);
    }
}
