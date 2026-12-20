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

use super::init::{self, write};
use super::scan::{motor_reverse_request, motor_run_request, motor_speed_request};
use super::{Channel, Model, ProbeError, Step, find_picm};

/// Transport speed: the PicM 0x44 clamp maximum, as Kodak's eject and Advance Film use.
pub const SPEED: u16 = 0x7FFE;
// (PSI's eject after a scan runs 500 ms at this speed.)
/// TLX's "Advance Film" button (run 5), and the longest run we allow.
pub const MAX_MS: u32 = 30_000;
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
}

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
        }),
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
        (Ok(()), Ok(())) => Ok((Advanced { model, ran_ms, stopped }, samples)),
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
    }
    #[derive(Debug, thiserror::Error)]
    #[error("fake")]
    struct FakeErr;
    impl Channel for Fake {
        type Error = FakeErr;
        fn send(&mut self, p: &crate::session::Packet) -> Result<(), FakeErr> {
            let b = p.bytes().to_vec();
            self.next = match (b[0], b[2], b.get(4)) {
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
        let mut f = Fake { sent: vec![], next: vec![] };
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
        let mut f = Fake { sent: vec![], next: vec![] };
        let (done, _) = advance_watching(&mut f, 30_000, WATCH_SPEED, || true, |_| {}).unwrap();
        assert!(done.stopped);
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
