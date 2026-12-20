//! Advance film: run the transport forward at full speed for a while, to move a strip out of the
//! scanner (e.g. one left halfway after a stopped scan).
//!
//! This is Kodak's own `AdvanceFilm(ms, speed)` (TLA `CiTLAMain_AdvanceFilm` 10040ee0 ->
//! `CiCmdComm::bDriveMotorAdvanceFilm` 1000b6d0): PicM WRITE 0xA5 speed, COMMAND 0xA0 (forward),
//! wait `ms` in 20 ms steps that end early on the stop flag, COMMAND 0xA2 (stop). Captured
//! [V run 6, PSI]: `02 05 44 02 A5 FE 7F`, `04 03 44 00 A0`, 0.51 s, `04 03 44 00 A2` after every
//! PSI scan (PSI's eject, 500 ms); TLX's "Advance Film" button is the same call with 30 000 ms
//! (run 5) or 3 000 ms (capture-xp). Speed 0x7FFE is the clamp maximum for PicM 0x44.
//! work/reports/psi-capture.txt §4.
//!
//! Forward by default; `reverse` sends 0xA1 instead of 0xA0 (Kodak's call for a negative speed,
//! to back a stuck strip out of the entry side; CLI `advance --reverse` only). The motor stop
//! (0xA2) is sent on every path once the run command may have gone out. Nothing else is touched
//! (LEDs, FPGA).
//!
//! [`eject`] (ours, the GUI's Eject button, user request 2026-12-20) is the same forward run
//! that also reads the guide sensors (PicL 0x93, read-only) and stops once they have read clear
//! and the tail has had time to leave the exit, instead of after a fixed time.

use super::init::{self, write};
use super::scan::{motor_reverse_request, motor_run_request, motor_speed_request};
use super::{Channel, Model, ProbeError, Step, find_picm};

/// Transport speed: the PicM 0x44 clamp maximum, as Kodak's eject and Advance Film use.
pub const SPEED: u16 = 0x7FFE;
// (PSI's eject after a scan runs 500 ms at this speed.)
/// TLX's "Advance Film" button (run 5), and the longest run we allow.
pub const MAX_MS: u32 = 30_000;
/// Eject's own limit: a 38-frame roll still covered the sensors after 30 s at full speed
/// (2026-12-20). The sensors end it; this only bounds a sensor that never clears.
pub const EJECT_MAX_MS: u32 = 180_000;
/// Wait step (Kodak's 20 ms).
const STEP_MS: u32 = 20;

/// A completed advance.
#[derive(Debug, Clone, Copy)]
pub struct Advanced {
    pub model: Model,
    /// How long the motor ran, ms (to the nearest step).
    pub ran_ms: u32,
    /// The stop flag ended it early.
    pub stopped: bool,
    /// [`eject`] only: the guide sensors read clear before the time limit (`Some(false)`: the
    /// film was still in the guides when it ran out). `None` for a timed run.
    pub out: Option<bool>,
}

/// Guide channels (0 and 2, the PicL's film-in-guide sensors) below this read covered: the
/// empty-gate floor of the guide-threshold step ([`super::dxdiag::EMPTY_MIN`]; empty gate reads
/// 140-175, film at most 76).
pub fn film_in_guides(v: [u8; 4]) -> bool {
    v[0] < super::dxdiag::EMPTY_MIN || v[2] < super::dxdiag::EMPTY_MIN
}

/// Eject: the film's tail has reached the guide sensors once either guide channel reads clear.
/// Full-width film covers both; the half-width leader tongue covers only one, and once the
/// drive lets go of it the tongue lies in the feed guide over that sensor without moving
/// (hardware, 2026-12-20: one channel clear, the other covered until the film was pulled out).
pub fn tail_at_guides(v: [u8; 4]) -> bool {
    v[0] >= super::dxdiag::EMPTY_MIN || v[2] >= super::dxdiag::EMPTY_MIN
}

/// Eject: a guide channel must read clear this long in a row before the tail counts as reached
/// (a frame gap or a sprocket hole reads clear only briefly).
pub const CLEAR_MS: u32 = 300;
/// Eject: run on this long once the sensors are clear, to carry the tail through the gate and
/// out of the exit. The sensors sit about 10 mm from the scan line (the film-found record comes
/// ~870 Base-16 lines after the image's film start, docs/re/dx-framing.md); PSI's eject after a
/// scan runs 500 ms from the gate's film end. Three times that.
pub const OUT_MS: u32 = 1_500;
/// Eject: pause between sensor readings, ms.
const EJECT_GAP_MS: u64 = 20;

#[derive(Debug, thiserror::Error)]
pub enum AdvanceError<E: std::error::Error + 'static> {
    /// Finding the scanner failed; nothing was sent to the motor.
    #[error("{0}")]
    Probe(ProbeError<E>),
    /// Speed or run command failed; the motor stop was sent afterwards and went through.
    #[error("{0} (the motor stop was sent afterwards)")]
    Run(ProbeError<E>),
    /// The motor stop failed.
    #[error("MOTOR STOP FAILED: {0}{1}; switch the scanner off")]
    Stop(ProbeError<E>, String),
}

/// Advance film for `ms` (1..=[`MAX_MS`], clamped) or until `stop()` returns true; `reverse`
/// runs the transport backwards (0xA1).
pub fn advance<C: Channel>(
    ch: &mut C,
    ms: u32,
    reverse: bool,
    mut stop: impl FnMut() -> bool,
    mut report: impl FnMut(&Step),
) -> Result<Advanced, AdvanceError<C::Error>> {
    let report = &mut report;
    let ms = ms.clamp(1, MAX_MS);
    let model = find_picm(ch, report).map_err(AdvanceError::Probe)?;
    let mut ran_ms = 0;
    let mut stopped = false;
    let run = (|| {
        write(ch, model, &motor_speed_request(model, SPEED), report)?;
        let go = if reverse { motor_reverse_request(model) } else { motor_run_request(model) };
        write(ch, model, &go, report)?;
        while ran_ms < ms {
            if stop() {
                stopped = true;
                break;
            }
            let d = STEP_MS.min(ms - ran_ms);
            ch.delay(d as u64);
            ran_ms += d;
        }
        Ok(())
    })();
    // Always: the motor stop, whatever happened above.
    let halt = write(ch, model, &init::motor_stop(model.pic_m()), report);
    match (run, halt) {
        (Ok(()), Ok(())) => Ok(Advanced {
            model,
            ran_ms,
            stopped,
            out: None,
        }),
        (Err(e), Ok(())) => Err(AdvanceError::Run(e)),
        (run, Err(e)) => Err(AdvanceError::Stop(
            e,
            run.err().map(|r| format!(" (after: {r})")).unwrap_or_default(),
        )),
    }
}

/// Eject: run the transport forward at [`SPEED`] while reading the guide sensors (PicL 0x93,
/// read-only), until either guide channel has read clear for [`CLEAR_MS`] ([`tail_at_guides`])
/// and then [`OUT_MS`] more, or until
/// `max_ms` (clamped to [`EJECT_MAX_MS`]) or `stop()`. Only [`advance`]'s motor commands are sent
/// besides the reads, and the motor stop on every path. A busy sensor reply counts as no
/// reading (the clear run is not reset).
pub fn eject<C: Channel>(
    ch: &mut C,
    max_ms: u32,
    mut stop: impl FnMut() -> bool,
    mut report: impl FnMut(&Step),
) -> Result<Advanced, AdvanceError<C::Error>> {
    let report = &mut report;
    let max_ms = max_ms.clamp(1, EJECT_MAX_MS);
    let model = find_picm(ch, report).map_err(AdvanceError::Probe)?;
    let mut ran_ms = 0;
    let mut stopped = false;
    let mut out_at: Option<u32> = None;
    let run = (|| {
        write(ch, model, &motor_speed_request(model, SPEED), report)?;
        write(ch, model, &motor_run_request(model), report)?;
        let t0 = std::time::Instant::now();
        let mut clear_since: Option<u32> = None;
        loop {
            ran_ms = t0.elapsed().as_millis().min(u32::MAX as u128) as u32;
            if ran_ms >= max_ms || out_at.is_some_and(|t| ran_ms >= t + OUT_MS) {
                break;
            }
            if stop() {
                stopped = true;
                break;
            }
            if out_at.is_none()
                && let Some(v) = super::dxdiag::read_live(ch, model.pic_l(), report)?
            {
                if !tail_at_guides(v) {
                    clear_since = None;
                } else if ran_ms - *clear_since.get_or_insert(ran_ms) >= CLEAR_MS {
                    out_at = Some(ran_ms);
                }
            }
            ch.delay(EJECT_GAP_MS);
        }
        Ok(())
    })();
    let halt = write(ch, model, &init::motor_stop(model.pic_m()), report);
    match (run, halt) {
        (Ok(()), Ok(())) => Ok(Advanced { model, ran_ms, stopped, out: Some(out_at.is_some()) }),
        (Err(e), Ok(())) => Err(AdvanceError::Run(e)),
        (run, Err(e)) => Err(AdvanceError::Stop(
            e,
            run.err().map(|r| format!(" (after: {r})")).unwrap_or_default(),
        )),
    }
}

/// This unit's Base-16 scan speed (scan log "motor speed 5860"): the film moves past the DX
/// sensors as it does in a scan, slow enough for a few readings per barcode bar.
pub const WATCH_SPEED: u16 = 5860;
/// Pause between live readings while the film runs, ms (each reading is a USB round trip and an
/// I2C relay on top).
const WATCH_GAP_MS: u64 = 2;

/// The motor stop every run ends with (for dry-run listings).
pub fn stop_request(model: Model) -> super::Request {
    init::motor_stop(model.pic_m())
}

/// One live reading while the film runs: ms since the motor started, channels 0-3.
pub type Sample = (u32, [u8; 4]);

/// Experimental (DX diagnosis): run the transport forward at `speed` for `ms` (or until `stop()`)
/// and read the four guide/DX sensors (PicL 0x93, read-only) as fast as the bus allows the whole
/// time. Only the motor commands of [`advance`] are sent besides the reads, and the motor stop
/// on every path. Nothing is written to any EEPROM or RAM setting; the lamp is not touched.
pub fn advance_watching<C: Channel>(
    ch: &mut C,
    ms: u32,
    speed: u16,
    mut stop: impl FnMut() -> bool,
    mut report: impl FnMut(&Step),
) -> Result<(Advanced, Vec<Sample>), AdvanceError<C::Error>> {
    let report = &mut report;
    let ms = ms.clamp(1, MAX_MS);
    let model = find_picm(ch, report).map_err(AdvanceError::Probe)?;
    let mut samples = Vec::new();
    let mut ran_ms = 0;
    let mut stopped = false;
    let run = (|| {
        write(ch, model, &motor_speed_request(model, speed), report)?;
        write(ch, model, &motor_run_request(model), report)?;
        let t0 = std::time::Instant::now();
        loop {
            ran_ms = t0.elapsed().as_millis().min(u32::MAX as u128) as u32;
            if ran_ms >= ms {
                break;
            }
            if stop() {
                stopped = true;
                break;
            }
            if let Some(v) = super::dxdiag::read_live(ch, model.pic_l(), report)? {
                samples.push((t0.elapsed().as_millis() as u32, v));
            }
            ch.delay(WATCH_GAP_MS);
        }
        Ok(())
    })();
    let halt = write(ch, model, &init::motor_stop(model.pic_m()), report);
    match (run, halt) {
        (Ok(()), Ok(())) => Ok((Advanced { model, ran_ms, stopped, out: None }, samples)),
        (Err(e), Ok(())) => Err(AdvanceError::Run(e)),
        (run, Err(e)) => Err(AdvanceError::Stop(
            e,
            run.err().map(|r| format!(" (after: {r})")).unwrap_or_default(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::hex;

    /// A scanner that acks everything and answers 0x93 with fixed readings.
    struct Fake {
        sent: Vec<Vec<u8>>,
        next: Vec<u8>,
        /// This many 0x93 replies read film on guide channel 0 first (then clear).
        covered: usize,
    }
    #[derive(Debug, thiserror::Error)]
    #[error("fake")]
    struct FakeErr;
    impl Channel for Fake {
        type Error = FakeErr;
        fn send(&mut self, p: &crate::session::Packet) -> Result<(), FakeErr> {
            let b = p.bytes().to_vec();
            self.next = match (b[0], b[2], b.get(4)) {
                (1, a, Some(0x93)) if self.covered > 0 => {
                    self.covered -= 1;
                    vec![1, 6, a, 0, 60, 150, 60, 140]
                }
                (1, a, Some(0x93)) => vec![1, 6, a, 0, 160, 150, 170, 140],
                (1, a, _) => vec![1, 2 + b[3], a, 0].into_iter().chain(std::iter::repeat_n(0, b[3] as usize)).collect(),
                (3, a, _) => vec![3, 2, a, 0],
                (_, a, _) => vec![7, 2, a, 0],
            };
            self.sent.push(b);
            Ok(())
        }
        fn receive(&mut self) -> Result<Vec<u8>, FakeErr> {
            Ok(std::mem::take(&mut self.next))
        }
        fn delay(&mut self, ms: u64) {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
    }

    /// The film-running watch: speed, run, only 0x93 reads while running, the motor stop last;
    /// the stop flag ends it early and the stop is still sent.
    #[test]
    fn watching_run_reads_only_and_always_stops() {
        let mut f = Fake { sent: vec![], next: vec![], covered: 0 };
        let (done, s) = advance_watching(&mut f, 60, WATCH_SPEED, || false, |_| {}).unwrap();
        assert!(!done.stopped && !s.is_empty());
        assert!(s.iter().all(|(_, v)| *v == [160, 150, 170, 140]));
        // Without the STATUS polls that follow each write.
        let sent: Vec<&Vec<u8>> = f.sent.iter().filter(|p| p[0] != 3).collect();
        let speed = motor_speed_request(Model::Plus, WATCH_SPEED);
        let i = sent.iter().position(|p| *p == speed.packet.bytes()).expect("speed sent");
        assert_eq!(sent[i + 1], motor_run_request(Model::Plus).packet.bytes());
        let stop = init::motor_stop(0x44);
        assert_eq!(*sent.last().unwrap(), stop.packet.bytes());
        assert!(sent[i + 2..sent.len() - 1].iter().all(|p| p.as_slice() == [1, 3, 0x40, 4, 0x93]), "only 0x93 reads while running");
        let mut f = Fake { sent: vec![], next: vec![], covered: 0 };
        let (done, _) = advance_watching(&mut f, 30_000, WATCH_SPEED, || true, |_| {}).unwrap();
        assert!(done.stopped);
        let sent: Vec<&Vec<u8>> = f.sent.iter().filter(|p| p[0] != 3).collect();
        assert_eq!(*sent.last().unwrap(), stop.packet.bytes());
    }

    /// Eject: runs while the guides read film, stops CLEAR_MS + OUT_MS after they clear (a brief
    /// clear reading does not count); film still in the guides at the limit is reported; the
    /// motor stop is the last packet either way.
    #[test]
    fn eject_stops_after_the_guides_clear() {
        let stop = init::motor_stop(0x44);
        let mut f = Fake { sent: vec![], next: vec![], covered: 10 };
        let done = eject(&mut f, MAX_MS, || false, |_| {}).unwrap();
        assert_eq!(done.out, Some(true));
        assert!((CLEAR_MS + OUT_MS..CLEAR_MS + OUT_MS + 1500).contains(&done.ran_ms), "{}", done.ran_ms);
        let sent: Vec<&Vec<u8>> = f.sent.iter().filter(|p| p[0] != 3).collect();
        assert_eq!(*sent.last().unwrap(), stop.packet.bytes());
        assert!(film_in_guides([60, 150, 170, 140]) && film_in_guides([160, 150, 60, 140]));
        assert!(!film_in_guides([160, 20, 170, 20]), "data channels do not count");
        // The leader tongue over one guide sensor: still film, but the tail has arrived.
        assert!(tail_at_guides([161, 243, 7, 4]) && !tail_at_guides([60, 243, 60, 243]));
        let mut f = Fake { sent: vec![], next: vec![], covered: usize::MAX };
        let done = eject(&mut f, 200, || false, |_| {}).unwrap();
        assert_eq!(done.out, Some(false));
        let sent: Vec<&Vec<u8>> = f.sent.iter().filter(|p| p[0] != 3).collect();
        assert_eq!(*sent.last().unwrap(), stop.packet.bytes());
    }

    /// The packets on the wire are the captured eject's.
    #[test]
    fn eject_packets() {
        let m = Model::Plus;
        assert_eq!(hex(motor_speed_request(m, SPEED).packet.bytes()), "02 05 44 02 A5 FE 7F");
        assert_eq!(hex(motor_run_request(m).packet.bytes()), "04 03 44 00 A0");
        assert_eq!(hex(init::motor_stop(m.pic_m()).packet.bytes()), "04 03 44 00 A2");
    }
}
