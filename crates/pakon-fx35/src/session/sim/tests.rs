//! Functional tests of the simulator under the job layer: a scan of a stored strip writes a
//! strip.raw equal to the served range, the lamp-off and the LED calibration run against it,
//! and a packet outside the allow-lists is refused. The EEPROM backup (`work/eeprom-backup`,
//! the user's unit) is needed for the unit's values; those tests skip when it is absent.

use super::*;
use crate::job::{self, Event, ScanFiles, ScanOpts, StopToken};
use crate::session::mode::{FilmType, Resolution};
use crate::session::scan::{End, Film, Limits};
use crate::session::Packet;

fn work() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../work")
}

fn eeprom_dir() -> Option<PathBuf> {
    let d = work().join("eeprom-backup");
    d.join("sectionA-primary.bin").exists().then_some(d)
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("pakon-sim-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// A hand-made stored Base-16 scan: flat tables (dark 288, light 60000), `n` film lines whose
/// samples count the line number, and the `scan.txt` lines the simulator reads.
fn fixture(dir: &Path, n: usize) {
    std::fs::create_dir_all(dir).unwrap();
    let px = 2000;
    for c in ["r", "g", "b"] {
        std::fs::write(dir.join(format!("dark_{c}.u16")), 288u16.to_le_bytes().repeat(px)).unwrap();
        let bright = (64000.0f64 * 65536.0 / 60000.0) as u32;
        std::fs::write(dir.join(format!("bright_{c}.u32")), bright.to_le_bytes().repeat(px)).unwrap();
    }
    let mut raw = Vec::new();
    for j in 0..n {
        for s in 0..px * 3 {
            let x = (20000 + 2 * (j % 100) as u16 + 2 * (s % 3) as u16) & !1;
            raw.extend((if s == 0 { x | 1 } else { x }).to_le_bytes());
        }
    }
    std::fs::write(dir.join("strip.raw"), raw).unwrap();
    let mode = Mode {
        res: Resolution::Base16,
        film: FilmType::Negative,
    };
    std::fs::write(
        dir.join("scan.txt"),
        format!(
            "{}corrections: offsets R/G/B [47, 44, 46], gains [21, 13, 13], currents [4, 7, 5], open-gate duties [0.70945, 0.38105, 0.16150], film duties None, converged true\n",
            mode.to_text()
        ),
    )
    .unwrap();
}

/// Scan the simulator's strip through `job::scan_to_dir` and compare the written strip.raw
/// with the served range byte for byte.
fn scan_and_compare(src: &SimSource, out: &Path, want_lines: usize) {
    let sim = Sim::open(src).unwrap();
    let mut c = job::open_sim(sim.clone());
    let files = ScanFiles::create(out).unwrap();
    let mut events = Vec::new();
    let done = job::scan_to_dir(
        &mut c,
        files,
        &ScanOpts {
            mode: sim.mode(),
            limits: Limits::default(),
        },
        &StopToken::new(),
        &mut |e| events.push(e),
    )
    .unwrap();
    assert_eq!(done.end, End::FilmEnd, "{:?}", done.end);
    assert!(done.status.markers_ok);
    assert_eq!(
        done.status.film,
        Film::Ended {
            start: LEAD_IN_LINES,
            end: LEAD_IN_LINES + want_lines
        }
    );
    assert_eq!(done.status.stored, want_lines);
    let lb = scan::LINE_BYTES;
    let all = std::fs::read(src.scan_dir.join("strip.raw")).unwrap();
    let want = &all[src.first_line * lb..(src.first_line + want_lines) * lb];
    let got = std::fs::read(out.join("strip.raw")).unwrap();
    assert!(got == want, "strip.raw differs from the served range ({} bytes)", got.len());
    // The job layer ran its whole sequence: tables, scan.txt and the calibration events.
    assert!(events.iter().any(|e| matches!(e, Event::ScanStarted(_))));
    assert!(out.join("scan.txt").exists() && out.join("dark_g.u16").exists());
    // Everything the host sent was allow-listed (the simulator refuses anything else), and the
    // LEDs ended off.
    assert!(sim.sent().len() > 100);
    assert_eq!(sim.currents(), [0; 3]);
}

/// A hand-made stored scan, scanned through the simulator by the real job code.
#[test]
fn scan_of_a_stored_fixture_equals_the_served_range() {
    let Some(ee) = eeprom_dir() else {
        eprintln!("skipped: EEPROM backup not in work/eeprom-backup");
        return;
    };
    let (dir, out) = (scratch("fixture"), scratch("fixture-out"));
    fixture(&dir, 300);
    let src = SimSource {
        scan_dir: dir.clone(),
        eeprom_dir: ee,
        first_line: 40,
        lines: Some(200),
    };
    scan_and_compare(&src, &out, 200);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// The acceptance case: a range of the real short strip (work/captures/scan5, colour negative,
/// Base 16) comes back as the same bytes, with film start and end found.
#[test]
fn scan_of_the_stored_strip_equals_the_source_range() {
    let (Some(ee), scan5) = (eeprom_dir(), work().join("captures/scan5")) else {
        eprintln!("skipped: EEPROM backup not in work/");
        return;
    };
    if !scan5.join("strip.raw").exists() {
        eprintln!("skipped: work/captures/scan5 absent");
        return;
    }
    let out = scratch("scan5-out");
    let src = SimSource {
        scan_dir: scan5,
        eeprom_dir: ee,
        first_line: 3000,
        lines: Some(600),
    };
    scan_and_compare(&src, &out, 600);
    let _ = std::fs::remove_dir_all(&out);
}

/// The lamp-off job against the simulator: bit 4 of 0x83 follows the currents, the job's writes
/// bring it up, and the LEDs read off.
#[test]
fn lamp_off_and_the_status_bit_follows_the_currents() {
    let Some(ee) = eeprom_dir() else {
        eprintln!("skipped: EEPROM backup not in work/eeprom-backup");
        return;
    };
    let dir = scratch("lampoff");
    fixture(&dir, 10);
    let sim = Sim::open(&SimSource {
        scan_dir: dir.clone(),
        eeprom_dir: ee,
        first_line: 0,
        lines: None,
    })
    .unwrap();
    let mut ch = sim.channel();
    let status = |ch: &mut SimChannel| {
        ch.send(&super::super::PIC_READS[0][4].packet).unwrap();
        ch.receive().unwrap()[4]
    };
    assert_eq!(status(&mut ch) & 0x12, 0x12);
    // currents R 4, G 7, B 5 (PicL 0x81 data: B, 0, R, 0, G)
    ch.send(&Packet::write(0x40, 0x81, &[5, 0, 4, 0, 7])).unwrap();
    ch.receive().unwrap();
    assert_eq!(sim.currents(), [4, 7, 5]);
    assert_eq!(status(&mut ch) & 0x10, 0, "bit 4 clear while a current is set");
    let mut c = job::open_sim(sim.clone());
    let r = job::lamp_off(&mut c, &mut |_| {}).unwrap();
    assert_eq!(r.model, Model::Plus);
    assert_eq!(sim.currents(), [0; 3]);
    assert_eq!(status(&mut ch) & 0x10, 0x10);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The LED calibration (`led-cal`) against the simulated sensor converges with the stored
/// scan's key figures, and leaves the LEDs off.
#[test]
fn led_cal_converges_on_the_simulated_sensor() {
    let (Some(ee), scan5) = (eeprom_dir(), work().join("captures/scan5")) else {
        eprintln!("skipped: EEPROM backup not in work/");
        return;
    };
    // Any stored scan will do for the sensor model; the fixture has flat tables, scan5 the
    // real per-pixel response.
    let dir = scratch("cal");
    let scan_dir = if scan5.join("dark_g.u16").exists() {
        scan5
    } else {
        fixture(&dir, 10);
        dir.clone()
    };
    let sim = Sim::open(&SimSource {
        scan_dir,
        eeprom_dir: ee,
        first_line: 0,
        lines: Some(10),
    })
    .unwrap();
    let mut c = job::open_sim(sim.clone());
    let mut phases = 0;
    let o = job::calibrate(&mut c, Resolution::Base16, &StopToken::new(), &mut |e| {
        phases += matches!(e, Event::Phase(_)) as usize;
    })
    .unwrap();
    assert_eq!(o.failed, None);
    assert!(o.converged, "calibration did not converge: {:?}", o.failed);
    assert!(phases > 10);
    assert!(o.dark.search.converged());
    assert_eq!(sim.currents(), [0; 3], "LEDs off after the calibration");
    let _ = std::fs::remove_dir_all(&dir);
}

/// What is not in the allow-lists is refused, loudly: a bootloader address, the PicL 0x97
/// EEPROM write, an acknowledge of flags that were never read, and another model's addresses.
#[test]
fn refuses_what_no_session_sends() {
    let dir = scratch("refuse");
    fixture(&dir, 10);
    let sim = Sim::open(&SimSource {
        scan_dir: dir.clone(),
        eeprom_dir: dir.clone(),
        first_line: 0,
        lines: None,
    })
    .unwrap();
    let mut ch = sim.channel();
    for p in [
        Packet::write(0x46, 0x00, &[1]),
        Packet::write(0x40, 0x97, &[1]),
        Packet::write(0x40, 0x06, &[0, 0x20]),
        Packet::write(0x24, 0x84, &[2, 13, 0]),
        Packet::write(0x44, 0x84, &[5, 0x00, 0x01]),
    ] {
        let e = ch.send(&p).unwrap_err().to_string();
        assert!(e.contains("refused packet"), "{e}");
    }
    assert!(sim.sent().is_empty());
    // an EEPROM write request is not even representable on the bus; an unknown read is refused
    let mut bus = sim.bus();
    assert!(eeprom::Bus::select(&mut bus, 0xA5, 0, 0).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}
