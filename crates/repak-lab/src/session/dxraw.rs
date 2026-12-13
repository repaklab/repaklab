//! Optional raw capture of the four DX/guide sensors during a scan (`scan --dx-raw`, off by
//! default): a sampler thread reads PicL 0x93 (read-only, the reading `dx-diag` and the
//! original's Film Track Test use) every few ms for the duration of the scan's read loop, so the
//! DX barcodes can later be decoded in our own software from the raw sensor traces
//! (docs/design/session.md §11.10).
//!
//! Sharing EP1. The scan and the sampler use the one command channel; each holds it for whole
//! transactions only (send + receive under one lock, [`Shared`]), so the two never interleave.
//! While the scan's read loop runs a poll tick it raises [`Gate::busy`]; the sampler does not
//! start a 0x93 read while it is raised (checked before and again after taking the lock), so a
//! poll tick waits at most for the one 0x93 transaction already on the bus: one round trip, or
//! the channel's transfer timeouts if that read fails. The EP6 data reads never touch the lock.
//! The sampler ends when the read loop ends ([`Gate::done`], set by a [`Finish`] guard, so also
//! when the read loop panics), before the DX drain and the stop path, which therefore run with
//! the channel to themselves.
//!
//! Nothing besides 0x93 reads is sent. A failed read ends the sampling (the error is kept in
//! [`Capture::ended`]) and raises [`Gate::failed`], which ends the scan with a fault: a reply
//! arriving after its timeout could otherwise be taken for the reply to the scan's next
//! transaction. Replies that are not a usable reading (busy) are counted and skipped; nothing
//! else is corrected or dropped.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::{Channel, Packet, dxdiag};

/// Output file of each strip in the packed roll.
pub const FILE: &str = "dx-raw.csv";
/// Its header. `ms` (since the read loop started, 0.1 ms) and `ch0..ch3` are the columns of
/// `dx-diag --watch --run-film` (`ms,ch0,ch1,ch2,ch3`); `line` / `stored` are the scan's lines
/// read / stored when the reading came back.
pub const HEADER: &str = "ms,line,stored,ch0,ch1,ch2,ch3";
/// Pause after each reading, ms (as `advance_watching`): with the USB round trip and the PIC's
/// I2C relay about one reading every 5 ms.
pub const GAP_MS: u64 = 2;
/// Pause while a poll tick holds the channel, ms.
const BACKOFF_MS: u64 = 1;
/// The sampler stops by itself this long after the scan's own time limit (it normally stops
/// when the read loop ends).
const SLACK: Duration = Duration::from_secs(60);

/// One reading.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    /// Since the read loop started, ms.
    pub ms: f64,
    /// Scan lines read so far (the line count of the stream, gate lines included).
    pub line: usize,
    /// Film lines stored so far (= lines in strip.raw).
    pub stored: usize,
    pub ch: [u8; 4],
}

/// What the sampler read.
#[derive(Debug, Clone, Default)]
pub struct Capture {
    pub samples: Vec<Sample>,
    /// Replies that were not a usable reading (busy / soft replies), skipped.
    pub busy: usize,
    /// Why sampling ended early (a transfer error or the sampler's own bound); `None` when it
    /// ran until the read loop ended.
    pub ended: Option<String>,
}

impl Capture {
    /// The CSV ([`HEADER`], one row per sample).
    pub fn to_csv(&self) -> String {
        let mut t = String::with_capacity(32 * self.samples.len() + 40);
        t.push_str(HEADER);
        t.push('\n');
        for s in &self.samples {
            let c = s.ch;
            t.push_str(&format!(
                "{:.1},{},{},{},{},{},{}\n",
                s.ms, s.line, s.stored, c[0], c[1], c[2], c[3]
            ));
        }
        t
    }

    /// Mean and largest interval between consecutive samples, ms.
    pub fn intervals(&self) -> Option<(f64, f64)> {
        let s = &self.samples;
        if s.len() < 2 {
            return None;
        }
        let max = s.windows(2).map(|w| w[1].ms - w[0].ms).fold(0.0, f64::max);
        Some(((s[s.len() - 1].ms - s[0].ms) / (s.len() - 1) as f64, max))
    }

    /// The scan log's `dx-raw:` line.
    pub fn summary(&self) -> String {
        format!(
            "dx-raw: PicL 0x93 sampled during the read loop, {} samples{}, {} busy replies skipped{}; raw in {FILE}",
            self.samples.len(),
            self.intervals()
                .map(|(m, x)| format!(", interval mean {m:.1} ms / max {x:.1} ms"))
                .unwrap_or_default(),
            self.busy,
            self.ended
                .as_ref()
                .map(|e| format!("; sampling ended early: {e}"))
                .unwrap_or_default()
        )
    }
}

/// What the read loop shares with the sampler.
#[derive(Debug, Default)]
pub(super) struct Gate {
    /// A poll tick (or its LED write) is using the channel: no new 0x93 read.
    pub busy: AtomicBool,
    /// The read loop has ended: the sampler stops.
    pub done: AtomicBool,
    /// A 0x93 read of the sampler failed: the read loop ends the scan (EP1 may be out of step).
    pub failed: AtomicBool,
    pub lines: AtomicUsize,
    pub stored: AtomicUsize,
}

/// Ends the sampler when dropped: clears `busy` and sets `done`. Made before the read loop
/// runs, so the sampler also stops when the read loop panics (the scope would otherwise wait
/// for the sampler's own bound before the panic could reach the stop path).
pub(super) struct Finish<'a>(pub &'a Gate);

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::SeqCst);
        self.0.done.store(true, Ordering::SeqCst);
    }
}

impl Gate {
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::SeqCst)
    }
    pub fn set_busy(&self, on: bool) {
        self.busy.store(on, Ordering::SeqCst);
    }
    pub fn count(&self, lines: usize, stored: usize) {
        self.lines.store(lines, Ordering::Relaxed);
        self.stored.store(stored, Ordering::Relaxed);
    }
}

fn lock<'a, T>(m: &'a Mutex<T>) -> MutexGuard<'a, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The scan's side of the shared channel: the lock is taken at `send` and released after the
/// matching `receive` (or a failed `send`), so one transaction is never interleaved with a 0x93
/// read of the sampler.
pub(super) struct Shared<'a, 'c, C> {
    m: &'a Mutex<&'c mut C>,
    g: Option<MutexGuard<'a, &'c mut C>>,
}

impl<'a, 'c, C> Shared<'a, 'c, C> {
    pub fn new(m: &'a Mutex<&'c mut C>) -> Self {
        Shared { m, g: None }
    }
}

impl<C: Channel> Channel for Shared<'_, '_, C> {
    type Error = C::Error;
    fn send(&mut self, p: &Packet) -> Result<(), C::Error> {
        let g = self.g.get_or_insert_with(|| lock(self.m));
        let r = g.send(p);
        if r.is_err() {
            self.g = None;
        }
        r
    }
    fn receive(&mut self) -> Result<Vec<u8>, C::Error> {
        let mut g = self.g.take().unwrap_or_else(|| lock(self.m));
        g.receive()
    }
    fn delay(&mut self, ms: u64) {
        // The channel's own delay (the simulator scales it); only inside a poll tick, while
        // the sampler stays out anyway.
        match self.g.as_mut() {
            Some(g) => g.delay(ms),
            None => lock(self.m).delay(ms),
        }
    }
}

/// The sampler: 0x93 reads of PicL `l` until `gate.done`, the time bound `limit` (+ slack) or
/// the first transfer error.
pub(super) fn sample<C: Channel>(
    m: &Mutex<&mut C>,
    gate: &Gate,
    l: u8,
    t0: Instant,
    limit: Duration,
) -> Capture {
    let mut cap = Capture::default();
    let bound = limit + SLACK;
    // Every pass sleeps at least 1 ms, so this also bounds the loop by itself.
    let max_passes = bound.as_millis() as u64;
    for _ in 0..max_passes {
        if gate.done.load(Ordering::SeqCst) {
            return cap;
        }
        if gate.busy.load(Ordering::SeqCst) {
            if t0.elapsed() >= bound {
                break;
            }
            std::thread::sleep(Duration::from_millis(BACKOFF_MS));
            continue;
        }
        let r = {
            let mut g = lock(m);
            // A poll tick raised the flag while we waited for the lock: let it go first.
            if gate.busy.load(Ordering::SeqCst) || gate.done.load(Ordering::SeqCst) {
                None
            } else {
                Some(dxdiag::read_live(&mut **g, l, &mut |_| {}))
            }
        };
        match r {
            None => {
                std::thread::sleep(Duration::from_millis(BACKOFF_MS));
                continue;
            }
            Some(Ok(Some(ch))) => cap.samples.push(Sample {
                ms: t0.elapsed().as_secs_f64() * 1000.0,
                line: gate.lines.load(Ordering::Relaxed),
                stored: gate.stored.load(Ordering::Relaxed),
                ch,
            }),
            Some(Ok(None)) => cap.busy += 1,
            Some(Err(e)) => {
                cap.ended = Some(e.to_string());
                gate.failed.store(true, Ordering::SeqCst);
                return cap;
            }
        }
        if t0.elapsed() >= bound {
            break;
        }
        std::thread::sleep(Duration::from_millis(GAP_MS));
    }
    if !gate.done.load(Ordering::SeqCst) {
        cap.ended = Some(format!("sampler bound reached ({} s)", bound.as_secs()));
    }
    cap
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_and_summary() {
        let c = Capture {
            samples: vec![
                Sample { ms: 0.5, line: 0, stored: 0, ch: [164, 140, 174, 141] },
                Sample { ms: 5.5, line: 3, stored: 0, ch: [160, 139, 170, 140] },
                Sample { ms: 12.5, line: 7, stored: 2, ch: [60, 139, 170, 140] },
            ],
            busy: 1,
            ended: None,
        };
        assert_eq!(
            c.to_csv(),
            "ms,line,stored,ch0,ch1,ch2,ch3\n0.5,0,0,164,140,174,141\n5.5,3,0,160,139,170,140\n12.5,7,2,60,139,170,140\n"
        );
        assert_eq!(c.intervals(), Some((6.0, 7.0)));
        assert!(c.summary().contains("3 samples, interval mean 6.0 ms / max 7.0 ms, 1 busy"));
    }
}
