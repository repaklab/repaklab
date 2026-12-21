//! Kodak's colour data and where it comes from. Ansel's `key = value` parameter files
//! (`.dpi`), the lookup tables and the ICC profiles are Kodak's DATA (never code). They ship
//! with this project as the bundle `data/kodak/` (see its `NOTICE.md`), embedded in the binary
//! ([`Source::embedded`], the default), or are read from a directory ([`Source::dir`]: the
//! user's own install, kept as an override for verification). The few numeric tables that
//! sit in `PakonIMAu.dll` are not shipped as a DLL: the bundle holds them as the text file
//! [`TABLES_FILE`] ([`Tables`], extracted by the hidden `kodak-data` command from the user's
//! install; the DLL is only ever read as data, nothing is executed).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::Result;

/// The bundle file with the numbers taken from `PakonIMAu.dll` (format: [`Tables`]).
pub const TABLES_FILE: &str = "pakonimau.tables";

// `BUNDLE: &[(&str, &[u8])]`, written by `kodak-data` next to the data files.
include!("../../data/kodak/index.rs");

/// Where Kodak's data files are read from. Names are relative paths with `/` in the bundle's
/// layout: `dataPathItems/...`, `Config/ColorCorrection/...` and [`TABLES_FILE`].
pub struct Source {
    kind: Kind,
    seen: Mutex<Vec<String>>,
}

enum Kind {
    Embedded,
    Dir(PathBuf),
}

impl Source {
    /// The bundle compiled into this binary.
    pub fn embedded() -> Source {
        Source { kind: Kind::Embedded, seen: Mutex::new(Vec::new()) }
    }

    /// A Kodak install (the `F-X35 COM SERVER` directory or a directory above it). The
    /// numeric tables are read from its `PakonIMAu.dll` (sha256 checked) on request.
    pub fn dir(p: &Path) -> Result<Source> {
        let com = com_server_dir(p)
            .ok_or_else(|| format!("{}: no Kodak install (F-X35 COM SERVER with anselinstalldir) found", p.display()))?;
        Ok(Source { kind: Kind::Dir(com), seen: Mutex::new(Vec::new()) })
    }

    /// The install path a bundle name comes from (relative to the COM server directory).
    pub fn origin(rel: &str) -> String {
        if rel == TABLES_FILE {
            "PakonIMAu.dll (numbers only)".to_string()
        } else if rel.starts_with("dataPathItems/") {
            format!("anselinstalldir/{rel}")
        } else {
            rel.to_string()
        }
    }

    /// Names read so far, in order, without repeats.
    pub fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }

    /// Where this source is, for messages.
    pub fn describe(&self) -> String {
        match &self.kind {
            Kind::Embedded => "the bundled data (data/kodak)".to_string(),
            Kind::Dir(p) => p.display().to_string(),
        }
    }

    pub fn read(&self, rel: &str) -> Result<std::borrow::Cow<'static, [u8]>> {
        {
            let mut s = self.seen.lock().unwrap();
            if !s.iter().any(|x| x == rel) {
                s.push(rel.to_string());
            }
        }
        match &self.kind {
            Kind::Embedded => BUNDLE
                .iter()
                .find(|(n, _)| *n == rel)
                .map(|(_, b)| std::borrow::Cow::Borrowed(*b))
                .ok_or_else(|| format!("{rel}: not in the bundled Kodak data")),
            Kind::Dir(com) => {
                if rel == TABLES_FILE {
                    let dll = Pe::read_file(&com.join("PakonIMAu.dll"))?;
                    return Ok(Tables::extract(&dll)?.to_text().into_bytes().into());
                }
                let p = if rel.starts_with("dataPathItems/") { com.join("anselinstalldir").join(rel) } else { com.join(rel) };
                std::fs::read(&p).map(Into::into).map_err(|e| format!("{}: {e}", p.display()))
            }
        }
    }

    /// A file as Latin-1 text (every byte one char).
    pub fn text(&self, rel: &str) -> Result<String> {
        Ok(self.read(rel)?.iter().map(|&c| c as char).collect())
    }

    pub fn tables(&self) -> Result<Tables> {
        Tables::parse(&self.text(TABLES_FILE)?)
    }
}

/// Known `PakonIMAu.dll` build (sha256): the table addresses below belong to it.
pub const DLL_SHA256: &str = "0ede8d9813af4ee95dddd85e5adc495a27f014a8fd4817cfbc3b3b1e107f511f";
/// Mode-1 feature table (22 words) in that build.
const MODE1_TABLE_VA: u64 = 0x1069_d0f0;
/// Weight bytes and region masks for orientation "unknown" (TLB's path never sets one).
const TABS_UNKNOWN_VA: (u64, u64) = (0x105a_9b90, 0x1069_f320);

/// The numbers the renderer takes from `PakonIMAu.dll`. Text file, one section per table:
///
/// ```text
/// repak-lab kodak tables v1
/// # free comment lines start with #
/// [mode1 u16 22]
/// 1 2 3 ...            (whitespace-separated decimal values, any number of lines)
/// [tabs_weight i8 N]
/// ...
/// [tabs_mask u32 N]
/// ...
/// ```
///
/// `mode1`: the feature engine's mode-1 table; `tabs_weight` / `tabs_mask`: block weights and
/// region masks for the "unknown" orientation (N = [`super::features::NB`] blocks each).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tables {
    pub mode1: [u16; 22],
    pub weight: Vec<i8>,
    pub mask: Vec<u32>,
}

impl Tables {
    /// From the known `PakonIMAu.dll` build only.
    pub fn extract(dll: &Pe) -> Result<Tables> {
        use sha2::Digest;
        let d = sha2::Sha256::digest(dll.bytes());
        let digest: String = d.iter().map(|b| format!("{b:02x}")).collect();
        if digest != DLL_SHA256 {
            return Err(format!("PakonIMAu.dll sha256 {digest}: not the known build (its tables are read at fixed addresses)"));
        }
        let nb = super::features::NB;
        let mode1 = crate::bytes::u16s_from_le(&dll.read(MODE1_TABLE_VA, 44)?)
            .try_into()
            .map_err(|_| "PakonIMAu.dll: mode1 table cut short".to_string())?;
        let weight = dll.read(TABS_UNKNOWN_VA.0, nb)?.iter().map(|&b| b as i8).collect();
        let mask = crate::bytes::u32s_from_le(&dll.read(TABS_UNKNOWN_VA.1, nb * 4)?);
        Ok(Tables { mode1, weight, mask })
    }

    pub fn to_text(&self) -> String {
        fn sect<T: std::fmt::Display>(out: &mut String, name: &str, ty: &str, v: &[T]) {
            out.push_str(&format!("[{name} {ty} {}]\n", v.len()));
            for line in v.chunks(16) {
                let l: Vec<String> = line.iter().map(|x| x.to_string()).collect();
                out.push_str(&l.join(" "));
                out.push('\n');
            }
        }
        let mut s = String::from("repak-lab kodak tables v1\n");
        s.push_str(&format!("# numbers read from PakonIMAu.dll (sha256 {DLL_SHA256}) at\n"));
        s.push_str(&format!("# {MODE1_TABLE_VA:#x} (mode1), {:#x} (tabs_weight), {:#x} (tabs_mask)\n", TABS_UNKNOWN_VA.0, TABS_UNKNOWN_VA.1));
        sect(&mut s, "mode1", "u16", &self.mode1);
        sect(&mut s, "tabs_weight", "i8", &self.weight);
        sect(&mut s, "tabs_mask", "u32", &self.mask);
        s
    }

    pub fn parse(t: &str) -> Result<Tables> {
        let mut lines = t.lines();
        if !lines.next().map(str::trim).is_some_and(|h| crate::meta::format_is(h, "repak-lab kodak tables v1")) {
            return Err("tables file: bad header".into());
        }
        let mut secs: HashMap<String, (String, usize, Vec<i64>)> = HashMap::new();
        let mut cur: Option<String> = None;
        for l in lines.map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            if let Some(h) = l.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
                let w: Vec<&str> = h.split_whitespace().collect();
                let [name, ty, n] = w[..] else { return Err(format!("tables file: bad section {l}")) };
                let n = n.parse::<usize>().map_err(|e| format!("tables file: {l}: {e}"))?;
                secs.insert(name.to_string(), (ty.to_string(), n, Vec::new()));
                cur = Some(name.to_string());
            } else {
                let s = secs.get_mut(cur.as_deref().ok_or("tables file: values before a section")?).unwrap();
                for w in l.split_whitespace() {
                    s.2.push(w.parse::<i64>().map_err(|e| format!("tables file: {w}: {e}"))?);
                }
            }
        }
        let mut get = |name: &str, ty: &str, n: Option<usize>, lo: i64, hi: i64| -> Result<Vec<i64>> {
            let (t, cnt, v) = secs.remove(name).ok_or_else(|| format!("tables file: section {name} missing"))?;
            if t != ty || v.len() != cnt || n.is_some_and(|n| n != cnt) || v.iter().any(|&x| x < lo || x > hi) {
                return Err(format!("tables file: section {name} is not {ty} x {}", n.unwrap_or(cnt)));
            }
            Ok(v)
        };
        let nb = super::features::NB;
        let m = get("mode1", "u16", Some(22), 0, 65535)?;
        let w = get("tabs_weight", "i8", Some(nb), -128, 127)?;
        let k = get("tabs_mask", "u32", Some(nb), 0, u32::MAX as i64)?;
        Ok(Tables {
            mode1: std::array::from_fn(|i| m[i] as u16),
            weight: w.iter().map(|&x| x as i8).collect(),
            mask: k.iter().map(|&x| x as u32).collect(),
        })
    }
}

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
    pub fn read(src: &Source, rel: &str) -> Result<Dpi> {
        // Latin-1: every byte is one char.
        Ok(Dpi::parse(&src.text(rel)?))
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
