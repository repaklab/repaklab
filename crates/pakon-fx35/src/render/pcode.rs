//! Ansel SBA model files ("pcode", e.g. `pcode-dls_1.7`): the header (feature-engine tables and
//! scalars) and the stack-machine programs that turn the 733 frame features into the balance
//! outputs. Format and semantics in our words: `docs/re/ansel.md` §3. Arithmetic as Kodak's
//! interpreter: 32-bit wrapping add/sub/mul, division truncating toward zero.

use super::{Result, cdiv, rot_div};

/// Case marker inside a program, bracketed by 0xFE words.
const MARK_CASE: i64 = 9191;
/// End-of-switch marker.
const MARK_END: i64 = 9292;

/// A parsed model file.
#[derive(Debug, Clone)]
pub struct Pcode {
    /// Feature-engine table words by header offset (0x00, 0x2C, 0x58, 0x84, 0xB0), 22 each.
    pub tables: Vec<(u16, [u16; 22])>,
    /// Header scalars by struct offset (0xDC..0x136).
    scalars: Vec<Option<i64>>,
    /// Programs by index: (is_output, code words).
    pub programs: Vec<Option<(bool, Vec<i64>)>>,
}

impl Pcode {
    pub fn read(path: &std::path::Path) -> Result<Pcode> {
        let b = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Pcode::parse(&b)
    }

    /// Header scalar at struct offset `off` (0 if the file does not set it).
    pub fn sc(&self, off: usize) -> i64 {
        self.scalars.get(off).copied().flatten().unwrap_or(0)
    }

    pub fn table(&self, off: u16) -> Option<&[u16; 22]> {
        self.tables.iter().find(|(o, _)| *o == off).map(|(_, t)| t)
    }

    pub fn parse(b: &[u8]) -> Result<Pcode> {
        let n = b.len() / 2;
        let be: Vec<i64> = (0..n).map(|i| i16::from_be_bytes([b[2 * i], b[2 * i + 1]]) as i64).collect();
        let w: Vec<i64> = if be.first() == Some(&0xfb) {
            be
        } else {
            (0..n).map(|i| i16::from_le_bytes([b[2 * i], b[2 * i + 1]]) as i64).collect()
        };
        let bad = |what: &str| format!("pcode: {what}");
        let at = |i: usize| w.get(i).copied().ok_or_else(|| bad("truncated"));
        let mut p = Pcode { tables: Vec::new(), scalars: vec![None; 0x140], programs: Vec::new() };
        let mut i = 0usize;
        // Header: tagged entries until the 0xFA section marker.
        for _ in 0..n {
            let t = at(i)?;
            match t {
                0x0b..=0x0f => {
                    let off = [0x00u16, 0x2c, 0x58, 0x84, 0xb0][(t - 0x0b) as usize];
                    let mut tab = [0u16; 22];
                    for (k, e) in tab.iter_mut().enumerate() {
                        *e = at(i + 2 + k)? as u16;
                    }
                    p.tables.push((off, tab));
                    i += 24;
                }
                0x10 | 0x21 => {
                    // Percentages of the 864 blocks: a = round(v * 864 / 100), b = the rest.
                    let v = at(i + 2)?;
                    let x = v * 864;
                    let a = if x >= 0 { (x + 50) / 100 } else { -((-x + 50) / 100) };
                    let bb = if (100 - v) * 864 >= 0 { (86450 - x) / 100 } else { (86350 - x) / 100 };
                    let (oa, ob) = if t == 0x10 { (0xdc, 0xde) } else { (0xe0, 0xe2) };
                    p.scalars[oa] = Some(a);
                    p.scalars[ob] = Some(if bb == 0 { 1 } else { bb });
                    i += 3;
                }
                0x11..=0x20 | 0x22..=0x2c | 0x2e..=0x3b => {
                    let off = match t {
                        0x11..=0x20 => 0xe4 + 2 * (t - 0x11),
                        0x22..=0x2c => 0x104 + 2 * (t - 0x22),
                        _ => 0x11a + 2 * (t - 0x2e),
                    } as usize;
                    p.scalars[off] = Some(at(i + 2)?);
                    i += 3;
                }
                _ => i = (i as i64 + 1 + at(i + 1)? + 1) as usize,
            }
            if i >= n || (at(i)? & 0xff) == 0xfa {
                break;
            }
        }
        if at(i)? != 0xfa {
            return Err(bad("no section marker"));
        }
        i += 2;
        // Sections: only the programs (7) are kept; the others are skipped by their sizes.
        for _ in 0..n {
            let s = at(i)?;
            if s > 0xfd {
                break;
            }
            let cnt = at(i + 1)?.max(0) as usize;
            match s {
                0xfd => i += 2,
                0 => i += 5,
                1 => i += 2 + cnt * 22,
                2 => i += 2 + cnt * 4,
                3 => i += 2 + cnt * 8,
                4 => {
                    i += 2;
                    for _ in 0..cnt {
                        let ln = at(i + 1)?.max(0) as usize;
                        i += 2 + 2 * ln;
                    }
                }
                5 => i += 2 + cnt * 5,
                6 => {
                    i += 2;
                    for _ in 0..cnt {
                        let typ = at(i + 2)?;
                        i += 3 + match typ {
                            4 | 6 => 1,
                            8 => 4,
                            0xb => 5,
                            5 => 7,
                            _ => 0,
                        };
                    }
                }
                7 => {
                    i += 2;
                    for _ in 0..cnt {
                        let (idx, typ, ln) = (at(i)?, at(i + 1)?, at(i + 2)?.max(0) as usize);
                        let code = w.get(i + 3..i + 3 + ln).ok_or_else(|| bad("program truncated"))?.to_vec();
                        let idx = usize::try_from(idx).map_err(|_| bad("program index"))?;
                        if p.programs.len() <= idx {
                            p.programs.resize(idx + 1, None);
                        }
                        p.programs[idx] = Some((typ == 1, code));
                        i += 3 + ln;
                    }
                }
                0x10..=0x12 => i += 2,
                _ => return Err(bad(&format!("section {s:#x}"))),
            }
        }
        if at(i)? != 0xff {
            return Err(bad("no end marker"));
        }
        Ok(p)
    }

    /// Runs every program in index order on `inputs`; returns the output variables in index
    /// order (`outputs[22]` is the neutral balance estimate).
    pub fn run(&self, inputs: &[i64]) -> Result<Vec<i64>> {
        let mut var = vec![0i64; self.programs.len()];
        for (idx, prog) in self.programs.iter().enumerate() {
            if let Some((_, code)) = prog {
                let rest = run_program(code, &mut var, inputs)?;
                if rest != 0 {
                    return Err(format!("pcode program {idx}: stack not empty"));
                }
            }
        }
        Ok(self
            .programs
            .iter()
            .enumerate()
            .filter(|(_, p)| matches!(p, Some((true, _))))
            .map(|(i, _)| var[i])
            .collect())
    }
}

fn wrap32(v: i64) -> i64 {
    v as i32 as i64
}

/// Executes one program; returns the number of values left on the stack.
pub fn run_program(code: &[i64], var: &mut [i64], inp: &[i64]) -> Result<usize> {
    let mut st: Vec<i64> = Vec::new();
    let mut pc = 0usize;
    let err = |m: &str| format!("pcode: {m}");
    let get = |p: usize| code.get(p).copied().ok_or_else(|| err("ran past the end"));
    // A program never runs more steps than a generous multiple of its length (no loops exist:
    // jumps only go forward).
    for _ in 0..code.len() * 4 + 16 {
        let op = get(pc)?;
        macro_rules! pop {
            () => {
                st.pop().ok_or_else(|| err("stack underflow"))?
            };
        }
        match op {
            0xff => return Ok(st.len()),
            1 => {
                let (mode, a) = (get(pc + 1)?, get(pc + 2)?);
                match mode {
                    3 => {
                        st.push(*var.get(a as usize).ok_or_else(|| err("variable"))?);
                        pc += 3;
                    }
                    4 => {
                        st.push(wrap32(((a & 0xffff) << 16) | (get(pc + 3)? & 0xffff)));
                        pc += 4;
                    }
                    6 => {
                        st.push(*inp.get(a as usize).ok_or_else(|| err("input index"))?);
                        pc += 3;
                    }
                    _ => return Err(err(&format!("push mode {mode}"))),
                }
                continue;
            }
            2 => {
                let a = get(pc + 1)? as usize;
                let v = pop!();
                *var.get_mut(a).ok_or_else(|| err("variable"))? = v;
                pc += 2;
                continue;
            }
            _ => {}
        }
        pc += 1;
        match op {
            3 => {
                let (a, b) = (pop!(), pop!());
                st.push(wrap32(a + b));
            }
            4 => {
                let (a, b) = (pop!(), pop!());
                st.push(wrap32(b - a));
            }
            5 => {
                let (a, b) = (pop!(), pop!());
                st.push(wrap32(a.wrapping_mul(b)));
            }
            6 => {
                let (a, b) = (pop!(), pop!());
                if a == 0 {
                    return Err(err("division by zero"));
                }
                st.push(cdiv(b, a));
            }
            7 => {
                let a = pop!();
                st.push(-a);
            }
            0x10 => {
                // tanh(x * 0.001f) * 1000, truncated.
                let a = pop!();
                st.push(((a as f64 * 0.001f32 as f64).tanh() * 1000.0) as i64);
            }
            0x1b..=0x1e => {
                let n = pop!();
                let mut vals = Vec::new();
                for _ in 0..n.max(0) {
                    vals.push(pop!());
                }
                st.push(match op {
                    0x1b => vals.iter().sum(),
                    0x1c => cdiv(vals.iter().sum(), n),
                    0x1d => vals.iter().copied().max().unwrap_or(0),
                    _ => vals.iter().copied().min().unwrap_or(0),
                });
            }
            0x1f..=0x24 => {
                let (c, v, x, y) = (pop!(), pop!(), pop!(), pop!());
                let cond = match op {
                    0x1f => y > x,
                    0x20 => y < x,
                    0x21 => y == x,
                    0x22 => y >= x,
                    0x23 => y <= x,
                    _ => y != x,
                };
                st.push(if cond { v } else { c });
            }
            0x2a => {
                let (b, g, r) = (pop!(), pop!(), pop!());
                st.push(rot_div(r - b, super::ILL_D));
                st.push(rot_div(2 * g - r - b, super::GM_D));
                st.push(rot_div(g + r + b, super::N_D));
            }
            0x30 => {
                let v = pop!();
                st.push(if v < 0 { v } else { -v });
            }
            0x31 => {
                let v = pop!();
                st.push(v);
                st.push(v);
            }
            0x32 => {
                let (a, b) = (pop!(), pop!());
                st.push(a);
                st.push(b);
            }
            0x38..=0x3d => {
                let (a, b) = (pop!(), pop!());
                let c = match op {
                    0x38 => b > a,
                    0x39 => b < a,
                    0x3a => b == a,
                    0x3b => b >= a,
                    0x3c => b <= a,
                    _ => b != a,
                };
                st.push(c as i64);
            }
            0x3e => {
                let (a, b) = (pop!(), pop!());
                st.push((a != 0 && b != 0) as i64);
            }
            0x3f => {
                let (a, b) = (pop!(), pop!());
                st.push((a != 0 || b != 0) as i64);
            }
            0x40 => {
                let a = pop!();
                st.push((a == 0) as i64);
            }
            0x44 => {
                let (a, b) = (pop!(), pop!());
                st.push(a & b);
            }
            0x45 => {
                let (a, b) = (pop!(), pop!());
                st.push(a | b);
            }
            0x37 => {
                // if: true continues after the first case marker, false after the second.
                let c = pop!();
                let need = if c == 0 { 1 } else { 0 };
                let mut k = -1;
                let mut p = pc;
                loop {
                    if is_mark(code, p, MARK_CASE) {
                        k += 1;
                    }
                    p += 1;
                    if k >= need {
                        break;
                    }
                    if p >= code.len() {
                        return Err(err("if without case marker"));
                    }
                }
                pc = p;
            }
            0x36 => {
                // switch(n): continue after the n-th case marker (0-based) or at the end marker.
                let n = pop!();
                let mut k = -1;
                let mut p = pc;
                if n > -1 {
                    loop {
                        if is_mark(code, p, MARK_END) {
                            break;
                        }
                        if is_mark(code, p, MARK_CASE) {
                            k += 1;
                        }
                        p += 1;
                        if k >= n {
                            break;
                        }
                        if p >= code.len() {
                            return Err(err("switch without end marker"));
                        }
                    }
                }
                pc = p;
            }
            0xfd | 0xfe => {}
            _ => return Err(err(&format!("op {op:#x}"))),
        }
    }
    Err(err("program did not end"))
}

fn is_mark(code: &[i64], p: usize, m: i64) -> bool {
    p >= 1 && code.get(p) == Some(&m) && code[p - 1] == 0xfe && code.get(p + 1) == Some(&0xfe)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hand-written program: v0 = 7 * 6; v1 = if v0 > 40 { 1 } else { 2 }; switch(1) picks
    /// the second case; the `0x2a` rotation of a grey triple has zero colour.
    #[test]
    fn vm_programs() {
        let mut var = vec![0i64; 4];
        let p0 = [1, 4, 0, 7, 1, 4, 0, 6, 5, 2, 0, 0xff];
        assert_eq!(run_program(&p0, &mut var, &[]).unwrap(), 0);
        assert_eq!(var[0], 42);
        // if (v0 > 40) { v1 = 1 } else { v1 = 2 } end
        let p1 = [
            1, 3, 0, 1, 4, 0, 40, 0x38, 0x37, 0xfe, MARK_CASE, 0xfe, 1, 4, 0, 1, 2, 1, 0xff, 0xfe, MARK_CASE, 0xfe, 1,
            4, 0, 2, 2, 1, 0xff,
        ];
        run_program(&p1, &mut var, &[]).unwrap();
        assert_eq!(var[1], 1);
        var[0] = 3;
        run_program(&p1, &mut var, &[]).unwrap();
        assert_eq!(var[1], 2);
        // switch(input 0): case 0 -> 10, case 1 -> 20
        let p2 = [
            1, 6, 0, 0x36, 0xfe, MARK_CASE, 0xfe, 1, 4, 0, 10, 2, 2, 0xff, 0xfe, MARK_CASE, 0xfe, 1, 4, 0, 20, 2, 2, 0xff,
            0xfe, MARK_END, 0xfe, 0xff,
        ];
        run_program(&p2, &mut var, &[1]).unwrap();
        assert_eq!(var[2], 20);
        let p3 = [1, 4, 0, 500, 1, 4, 0, 500, 1, 4, 0, 500, 0x2a, 2, 3, 2, 3, 2, 3, 0xff];
        run_program(&p3, &mut var, &[]).unwrap();
        assert_eq!(var[3], 0); // ILL of a grey triple (popped last)
    }
}
