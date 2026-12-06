//! Reading the user's Kodak install at run time: locating the COM server directory, Ansel's
//! `key = value` parameter files (`.dpi`) and small integer tables from the user's own copy of
//! `PakonIMAu.dll` (read as data; nothing is executed). Nothing Kodak is embedded in this crate.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::Result;

/// The `F-X35 COM SERVER` directory under `p` (the directory itself, the install root or the
/// extracted ISO's `fx35install`), recognised by its `anselinstalldir`.
pub fn com_server_dir(p: &Path) -> Option<PathBuf> {
    let cands = [
        p.to_path_buf(),
        p.join("F-X35 COM SERVER"),
        p.join("Pakon").join("F-X35 COM SERVER"),
        p.join("program files").join("Pakon").join("F-X35 COM SERVER"),
    ];
    cands.into_iter().find(|c| c.join("anselinstalldir").is_dir())
}

/// One Ansel parameter file: `key = value` lines, `#` starts a comment.
#[derive(Debug, Clone, Default)]
pub struct Dpi(HashMap<String, String>);

impl Dpi {
    pub fn read(path: &Path) -> Result<Dpi> {
        let b = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        // Latin-1: every byte is one char.
        let t: String = b.iter().map(|&c| c as char).collect();
        Ok(Dpi::parse(&t))
    }

    pub fn parse(t: &str) -> Dpi {
        let mut m = HashMap::new();
        for line in t.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if let Some((k, v)) = line.split_once('=') {
                m.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
        Dpi(m)
    }

    pub fn str(&self, k: &str) -> Result<&str> {
        self.0.get(k).map(String::as_str).ok_or_else(|| format!("dpi key {k} missing"))
    }

    /// All numbers of a value (one or a triple).
    pub fn nums(&self, k: &str) -> Result<Vec<f64>> {
        self.str(k)?
            .split_whitespace()
            .map(|w| w.parse::<f64>().map_err(|e| format!("dpi {k} = {w}: {e}")))
            .collect()
    }

    pub fn num(&self, k: &str) -> Result<f64> {
        self.nums(k)?.first().copied().ok_or_else(|| format!("dpi {k}: empty"))
    }

    pub fn int(&self, k: &str) -> Result<i64> {
        Ok(self.num(k)? as i64)
    }

    pub fn triple(&self, k: &str) -> Result<[i64; 3]> {
        let v = self.nums(k)?;
        if v.len() != 3 {
            return Err(format!("dpi {k}: {} values, expected 3", v.len()));
        }
        Ok([v[0] as i64, v[1] as i64, v[2] as i64])
    }

    pub fn flag(&self, k: &str) -> Result<bool> {
        Ok(matches!(self.str(k)?.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    }
}

/// Minimal PE image reader: bytes at a virtual address (zero-filled past the raw data).
pub struct Pe {
    b: Vec<u8>,
    secs: Vec<(u64, u64, usize, usize)>,
}

impl Pe {
    pub fn read_file(path: &Path) -> Result<Pe> {
        let b = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Pe::parse(b)
    }

    pub fn parse(b: Vec<u8>) -> Result<Pe> {
        let u16at = |o: usize| b.get(o..o + 2).map(|x| u16::from_le_bytes([x[0], x[1]]) as usize);
        let u32at = |o: usize| b.get(o..o + 4).map(|x| u32::from_le_bytes([x[0], x[1], x[2], x[3]]) as usize);
        let bad = || "not a PE image".to_string();
        let pe = u32at(0x3c).ok_or_else(bad)?;
        let nsec = u16at(pe + 6).ok_or_else(bad)?;
        let opt = u16at(pe + 20).ok_or_else(bad)?;
        let base = u32at(pe + 24 + 28).ok_or_else(bad)? as u64;
        let mut secs = Vec::new();
        for i in 0..nsec {
            let o = pe + 24 + opt + 40 * i;
            let (vsz, va, rsz, rp) = (
                u32at(o + 8).ok_or_else(bad)?,
                u32at(o + 12).ok_or_else(bad)?,
                u32at(o + 16).ok_or_else(bad)?,
                u32at(o + 20).ok_or_else(bad)?,
            );
            secs.push((base + va as u64, vsz.max(rsz) as u64, rp, rsz));
        }
        Ok(Pe { b, secs })
    }

    pub fn bytes(&self) -> &[u8] {
        &self.b
    }

    pub fn read(&self, va: u64, n: usize) -> Result<Vec<u8>> {
        for &(s, sz, rp, rs) in &self.secs {
            if s <= va && va < s + sz {
                let off = (va - s) as usize;
                let end = (off + n).min(rs);
                let mut d = if off < end { self.b.get(rp + off..rp + end).unwrap_or(&[]).to_vec() } else { Vec::new() };
                d.resize(n, 0);
                return Ok(d);
            }
        }
        Err(format!("address {va:#x} not in the image"))
    }
}
