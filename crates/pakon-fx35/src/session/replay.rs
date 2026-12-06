//! Replay test: our `led-cal` against a scanner simulated from the original software's USB
//! capture (run 4, docs/re/capture-xp.md §8). The simulated EP 0x86 serves, after the k-th
//! ResetFifos, lines equal to the 32/128-line average the original measured in its k-th read
//! (extract `work/agent_cal-from-capture/run4_passes.bin`, made by
//! `work/captures/tools/calcheck.py`); the captured command stream is
//! `work/agent_cal-from-capture/run4_seq.txt` (`calpass.py`). Both stay in `work/` (gitignored);
//! the test is skipped when they are absent.

use super::capture::{CHANNELS, DataChannel, TRANSFER_BYTES};
use super::ledcal;
use super::{Channel, FX2, Packet, hex};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
#[error("replay")]
struct ReplayErr;

#[derive(Default)]
struct Shared {
    /// ResetFifos writes seen (FX2 0x84 = 2).
    resets: usize,
    currents_zero: bool,
}

/// Command side: every write acked, PIC STATUS clear, a warm lamp (status bit 1).
struct Scanner {
    sh: Rc<RefCell<Shared>>,
    next: Vec<u8>,
    sent: Vec<Vec<u8>>,
}

impl Channel for Scanner {
    type Error = ReplayErr;
    fn send(&mut self, p: &Packet) -> Result<(), ReplayErr> {
        let b = p.bytes().to_vec();
        let a = b[2];
        self.sent.push(b.clone());
        if b == [2, 4, FX2, 1, 0x84, 2] {
            self.sh.borrow_mut().resets += 1;
        }
        if b[0] == 2 && a == 0x40 && b[4] == 0x81 {
            self.sh.borrow_mut().currents_zero = b[5..10].iter().all(|x| *x == 0);
        }
        self.next = match b[0] {
            2 | 4 => vec![7, 2, a, 0],
            3 => vec![3, 2, a, 0],
            1 => {
                let n = b[3] as usize;
                let mut d = vec![0u8; n];
                match (a, b[4]) {
                    (0x40, 0x07) if n == 12 => {
                        d.copy_from_slice(b"\x0F\x0A\x05\x00\x0012345\x00\x00")
                    }
                    // the guide-threshold step's EEPROM reads (readings stay 0: step skipped)
                    (0x40, 0x07) => d[0] = 0x0F,
                    (0x44, 0x07) => d.copy_from_slice(b"\x10\x06\x05\x00\x0012345\x00\x00"),
                    (FX2, 0x03) => d.copy_from_slice(&[0x0F, 0x03]),
                    (0x40, 0x83) => {
                        d[0] = 0x02
                            | if self.sh.borrow().currents_zero {
                                0x10
                            } else {
                                0
                            }
                    }
                    (0x40, 0x84) => d.copy_from_slice(&[0x80, 0x02]),
                    (0x40, 0x88) => d.copy_from_slice(&[0x82, 0x02, 0xEE, 0x01]),
                    _ => {}
                }
                let mut v = vec![1, n as u8 + 2, a, 0x08];
                v.extend(d);
                v
            }
            _ => unreachable!(),
        };
        Ok(())
    }
    fn receive(&mut self) -> Result<Vec<u8>, ReplayErr> {
        Ok(std::mem::take(&mut self.next))
    }
    fn delay(&mut self, _ms: u64) {}
}

/// EP 0x86: after the k-th ResetFifos, lines whose per-pixel sum over any `n` consecutive lines
/// is exactly the original's sum in its k-th read (`n` = 32 or 128 lines; line j of a cycle has
/// `sum / n + (j < sum % n)`). Two lines per transfer, the rest zero, so every transfer starts
/// with a line marker and the original's own sample values (odd ones included) are kept.
struct Data {
    sh: Rc<RefCell<Shared>>,
    passes: Vec<(usize, Vec<u32>)>,
    line: usize,
    pass: usize,
}

impl DataChannel for Data {
    type Error = ReplayErr;
    fn start(&mut self, _len: usize, _depth: usize) -> Result<(), ReplayErr> {
        Ok(())
    }
    fn next(&mut self, _t: Duration) -> Result<Option<Vec<u8>>, ReplayErr> {
        let k = self.sh.borrow().resets.saturating_sub(1);
        if k != self.pass {
            self.pass = k;
            self.line = 0;
        }
        let (n, sums) = &self.passes[k.min(self.passes.len() - 1)];
        let n = (*n).max(1);
        let mut v = Vec::with_capacity(TRANSFER_BYTES);
        for _ in 0..2 {
            let j = (self.line % n) as u32;
            for (i, s) in sums.iter().enumerate() {
                let x = s / n as u32 + u32::from(j < s % n as u32);
                let x = if i == 0 { x | 1 } else { x };
                v.extend((x.min(0xFFFF) as u16).to_le_bytes());
            }
            self.line += 1;
        }
        // A short transfer of exactly two lines (the reader accepts and counts short ones).
        Ok(Some(v))
    }
    fn stop(&mut self) -> Result<(), ReplayErr> {
        Ok(())
    }
}

fn work() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../work/agent_cal-from-capture")
}

fn load_passes(raw: &[u8]) -> Vec<(usize, Vec<u32>)> {
    assert_eq!(&raw[..6], b"PKCAL2");
    let u32_at = |o: usize| u32::from_le_bytes(raw[o..o + 4].try_into().unwrap());
    let (pixels, n) = (u32_at(6) as usize, u32_at(10) as usize);
    let mut o = 14;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let lines = u32_at(o) as usize;
        o += 4;
        let len = pixels * CHANNELS;
        out.push((lines, (0..len).map(|i| u32_at(o + 4 * i)).collect()));
        o += 4 * len;
    }
    out
}

/// The writes that both sides send for the same reason: everything except STATUS polls, reads,
/// interrupt acknowledges, the front-panel LED (FPGA reg 9), the DX start/stop (PicL 0x91 /
/// 0x92, not sent by us), our guide-threshold step (EEPROM selects 0x0B, 0x95) and our own
/// zero-current safety writes.
fn comparable(h: &str) -> bool {
    !(h.starts_with("02 05 40 02 06")
        || h.starts_with("02 04 40 01 0B ")
        || h.starts_with("02 0B 40 08 95 ")
        || h.starts_with("02 06 44 03 82 09")
        || h.starts_with("02 06 40 03 91")
        || h == "04 03 40 00 92"
        // PicM pings: the original's two are in the init (checked by init's own test); ours
        // also come from the stage-1 probe that ends `init::run`.
        || h == "04 03 44 00 00"
        || h == "02 08 40 05 81 00 00 00 00 00")
}

#[test]
fn led_cal_replays_the_original() {
    let (Ok(raw), Ok(seq)) = (
        std::fs::read(work().join("run4_passes.bin")),
        std::fs::read_to_string(work().join("run4_seq.txt")),
    ) else {
        eprintln!("skipped: capture extract not in work/agent_cal-from-capture");
        return;
    };
    let captured: Vec<String> = seq
        .lines()
        .filter(|l| l.contains("  ack"))
        .filter_map(|l| l.trim_start().split("  ").nth(1).map(str::to_string))
        .filter(|h| comparable(h))
        .collect();
    let sh = Rc::new(RefCell::new(Shared::default()));
    let mut s = Scanner {
        sh: sh.clone(),
        next: vec![],
        sent: vec![],
    };
    let mut d = Data {
        sh,
        passes: load_passes(&raw),
        line: 0,
        pass: 0,
    };
    let out = ledcal::run(&mut s, &mut d, |_| {}, |_| {}, |_| {}, || false).unwrap();
    let ours: Vec<String> = s
        .sent
        .iter()
        .filter(|p| matches!(p[0], 2 | 4))
        .map(|p| hex(p))
        .filter(|h| comparable(h))
        .collect();
    // Up to the end of the calibration: the original then sends acquire off, DX stop and
    // 80 00; we switch the LEDs off first (81 0, 82 0, 80 00), then acquire off.
    let end_c = captured
        .iter()
        .rposition(|h| h == "02 06 44 03 82 00 60 00")
        .unwrap();
    let end_o = ours
        .iter()
        .rposition(|h| h.starts_with("02 0F 40 0C 82 00 00 00 00 00 00 00 00 00 00"))
        .unwrap();
    let n = end_c.min(end_o);
    let first_diff = (0..n).find(|&i| captured[i] != ours[i]);
    if let Some(i) = first_diff {
        let lo = i.saturating_sub(3);
        panic!(
            "first difference at write {i}:\n captured {:?}\n ours     {:?}",
            &captured[lo..(i + 3).min(captured.len())],
            &ours[lo..(i + 3).min(ours.len())]
        );
    }
    // The deterministic part: init, set-up, window, data-flow start, gains and the whole
    // dark-offset search (8 passes; R never enters 268..=332, as in the capture). The replay
    // simulator cannot yet feed the 128-line fixed-pattern reads (two lines per short transfer
    // fall below the reader's byte budget), so the run stops there; follow-up: dense lines.
    assert!(n >= 76, "only {n} writes compared");
    assert!(out.dark.search.passes.len() == 8 && !out.dark.search.converged());
}
