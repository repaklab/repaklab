//! Functional tests of the jobs against the fake scanner of `session::replay` (no USB): a stop
//! request mid-corrections and mid-scan takes the clean stop path, the lamp-off job and its
//! error mapping, and the scan's event stream.

use super::*;
use crate::session::capture::CHANNELS;
use crate::session::replay::{self as rp, ReplayErr, Scanner, Stream};
use std::cell::RefCell;
use std::rc::Rc;

/// EP 0x86 wrapper counting `stop` (cancel) calls.
struct Watch<D> {
    inner: D,
    stops: usize,
}

impl<D: DataChannel> DataChannel for Watch<D> {
    type Error = D::Error;
    fn start(&mut self, len: usize, depth: usize) -> Result<(), D::Error> {
        self.inner.start(len, depth)
    }
    fn next(&mut self, t: Duration) -> Result<Option<Vec<u8>>, D::Error> {
        self.inner.next(t)
    }
    fn stop(&mut self) -> Result<(), D::Error> {
        self.stops += 1;
        self.inner.stop()
    }
}

/// A packed roll's path in a fresh scratch folder for one test's scan.
fn scratch(name: &str) -> PathBuf {
    pack::scratch(&format!("job-{name}")).join("roll.fx35")
}

/// Removes a test roll's scratch folder.
fn cleanup(roll: &Path) {
    let _ = std::fs::remove_dir_all(roll.parent().unwrap());
}

/// Bytes of a stored plane of the roll.
fn plane_len(roll: &Path, name: &str) -> usize {
    pack::open_plane(&roll.join(name)).unwrap().len() as usize
}

/// Base-16 scan lines (2000 px R, G, B; marker = bit 0 of the first sample): lines 0-19 open
/// gate (raw G 65000), 20-119 film (G 25000), 120-199 open gate; the stream starts one sample
/// early (as `scan_fake_device_film_and_marker_loss`).
fn film_stream() -> Vec<u8> {
    let mut v = vec![0u8, 0];
    for j in 0..200 {
        let g: u16 = if (20..120).contains(&j) { 25000 } else { 65000 };
        for p in 0..scan::PIXELS {
            for (c, x) in [30000u16, g, 30000].into_iter().enumerate() {
                let x = if p == 0 && c == 0 { x | 1 } else { x & !1 };
                v.extend(x.to_le_bytes());
            }
        }
    }
    v
}

/// The scan's stop path in order (Plus): acquire off, currents 0, on-times 0, 0x80 = 0,
/// ResetFifos (FX2 0x84), motor stop. Returns the positions in `w` (last occurrence).
fn stop_path_at(w: &[String]) -> Vec<usize> {
    let seq = [
        "02 06 44 03 82 00 60 00",
        "02 08 40 05 81 00 00 00 00 00",
        "02 0F 40 0C 82 00 00 00 00 00 00 00 00 00 00 D6 03",
        "02 04 40 01 80 00",
        "02 04 10 01 84 02",
        "04 03 44 00 A2",
    ];
    let at: Vec<usize> = seq
        .iter()
        .map(|h| {
            w.iter()
                .rposition(|x| x == h)
                .unwrap_or_else(|| panic!("{h} not sent"))
        })
        .collect();
    assert!(at.windows(2).all(|p| p[0] < p[1]), "stop path order {at:?}");
    at
}

const LED_STOPPED: &str = "02 06 44 03 82 09 17 02";

/// (a) Stop requested at the first dark-offset pass of the corrections: the scan never starts
/// the motor, the session's stop path runs (EP6 cancelled, acquire off, LEDs off confirmed,
/// ResetFifos, motor stop) and the job ends with the corrections' stop as its `End`.
#[test]
fn stop_mid_corrections_takes_the_stop_path() {
    let entry = darkcal::Entry::base16(81).unwrap();
    let mut s = rp::scanner();
    let data = rp::Data {
        sh: s.sh.clone(),
        passes: vec![(32, vec![300 * 32; entry.pixels() * CHANNELS])],
        line: 0,
        pass: 0,
    };
    let mut d = Watch {
        inner: data,
        stops: 0,
    };
    let dir = scratch("mid-cal");
    let files = ScanFiles::create(&dir).unwrap();
    let stop = StopToken::new();
    let mut events = Vec::new();
    let from = ScanFrom::Run {
        unit: scan::EXAMPLE_UNIT,
        mode: Mode {
            res: Resolution::Base16,
            film: FilmType::Negative,
        },
    };
    let done = scan_core(&mut s, &mut d, from, scan::Limits::default(), files, &stop, &mut |e| {
        if matches!(e, Event::Phase(Phase::DarkOffset(_))) {
            stop.request();
        }
        events.push(e);
    })
    .unwrap();
    assert!(
        matches!(&done.end, scan::End::Calibration(w) if w.contains("stop requested")),
        "{:?}",
        done.end
    );
    assert_eq!(d.stops, 1, "EP6 cancelled once");
    let w = rp::writes(&s);
    let at = stop_path_at(&w);
    // Nothing of the scan proper: no motor run, no LED on after the stop path.
    assert!(!w.iter().any(|h| h == "04 03 44 00 A0"));
    assert!(w[at[3]..].iter().all(|h| !h.starts_with("02 04 40 01 80 01")));
    assert!(events.iter().any(|e| matches!(e, Event::Phase(Phase::DarkOffset(_)))));
    assert!(!events.iter().any(|e| matches!(e, Event::ScanStarted(_))));
    cleanup(&dir);
}

/// (b) Stop requested at the first data-flow progress report: the scan ends `UserStop`, the
/// stop path runs in order with the front LED stopped then ready, and strip.raw holds exactly
/// the lines stored.
#[test]
fn stop_mid_scan_takes_the_stop_path() {
    let mut s = rp::scanner();
    let mut d = Watch {
        inner: Stream {
            bytes: film_stream(),
            pos: 0,
        },
        stops: 0,
    };
    let dir = scratch("mid-scan");
    let files = ScanFiles::create(&dir).unwrap();
    let stop = StopToken::new();
    let from = ScanFrom::Warm {
        unit: scan::EXAMPLE_UNIT,
        cal: Box::new(rp::calibrated([0.98, 0.96, 0.87])),
    };
    let done = scan_core(&mut s, &mut d, from, scan::Limits::default(), files, &stop, &mut |e| {
        if matches!(e, Event::ScanProgress(_)) {
            stop.request();
        }
    })
    .unwrap();
    assert_eq!(done.end, scan::End::UserStop);
    assert_eq!(d.stops, 1, "EP6 cancelled once");
    let w = rp::writes(&s);
    let at = stop_path_at(&w);
    let run = w.iter().rposition(|h| h == "04 03 44 00 A0").unwrap();
    assert!(run < at[0]);
    let led = w.iter().rposition(|h| h == LED_STOPPED).unwrap();
    assert!(led > at[5] && w[led + 1].starts_with("02 06 44 03 82 09"), "front LED stopped, then ready");
    assert!(w[at[5] + 1..].iter().all(|h| !h.contains(" A0") && !h.starts_with("02 04 40 01 80 01")));
    // `scan::emergency_stop` (the worker's after-panic clean-up) sends exactly this stop path.
    let mut e = rp::scanner();
    scan::emergency_stop(&mut e, Model::Plus, true, |_| {}).unwrap();
    assert_eq!(rp::writes(&e), w[at[0]..=led + 1]);
    let mut e = rp::scanner();
    scan::emergency_stop(&mut e, Model::Plus, false, |_| {}).unwrap();
    assert_eq!(rp::writes(&e), w[at[0]..led]);
    let stored = done.status.stored;
    assert!(stored > 0 && stored < 100, "stored {stored}");
    assert_eq!(plane_len(&dir, "strip.raw"), stored * scan::LINE_BYTES);
    cleanup(&dir);
}

/// (b2) The same stop with the raw DX sampler running: the same writes in the same order as
/// without it (the stop path complete and last), every sensor read before the stop path, and
/// dx-raw.csv written.
#[test]
fn stop_mid_scan_with_the_dx_sampler_takes_the_stop_path() {
    let run = |dx_raw: bool| {
        let mut s = rp::scanner();
        let mut d = Stream {
            bytes: film_stream(),
            pos: 0,
        };
        let dir = scratch(if dx_raw { "mid-scan-dxraw" } else { "mid-scan-plain" });
        let files = ScanFiles::create(&dir).unwrap();
        let stop = StopToken::new();
        let from = ScanFrom::Warm {
            unit: scan::EXAMPLE_UNIT,
            cal: Box::new(rp::calibrated([0.98, 0.96, 0.87])),
        };
        let limits = scan::Limits {
            dx_raw,
            ..Default::default()
        };
        let done = scan_core(&mut s, &mut d, from, limits, files, &stop, &mut |e| {
            if matches!(e, Event::ScanProgress(_)) {
                // Give the sampler's thread time to run beside the read loop before the stop
                // (enough on a busy machine too; 30 ms was not).
                if dx_raw && !stop.is_requested() {
                    std::thread::sleep(Duration::from_millis(400));
                }
                stop.request();
            }
        })
        .unwrap();
        assert_eq!(done.end, scan::End::UserStop);
        let csv = pack::read_to_string(&dir.join(crate::session::dxraw::FILE)).ok();
        cleanup(&dir);
        (s.sent, csv)
    };
    let (plain, none) = run(false);
    let (with, csv) = run(true);
    assert!(none.is_none());
    let live = crate::session::dxdiag::live(0x40).packet.bytes().to_vec();
    let hexes = |s: &[Vec<u8>]| {
        s.iter()
            .filter(|p| **p != live)
            .map(|p| crate::session::hex(p))
            .collect::<Vec<_>>()
    };
    assert_eq!(hexes(&with), hexes(&plain));
    let w = hexes(&with);
    let at = stop_path_at(&w);
    // Every sensor read came before the stop path's first packet (acquire off).
    let acq_off = with
        .iter()
        .rposition(|p| crate::session::hex(p) == "02 06 44 03 82 00 60 00")
        .unwrap();
    let last93 = with.iter().rposition(|p| *p == live).expect("the sampler read the sensors");
    assert!(last93 < acq_off && at[0] < at[5]);
    let csv = csv.expect("dx-raw.csv written");
    assert!(csv.starts_with(crate::session::dxraw::HEADER) && csv.lines().count() >= 2, "{csv}");
}

/// (c) The lamp-off job: PicM ping, then exactly the three lamp-off writes and the 0x83
/// confirmation; a PicL that never reports bit 4 maps to `StopFailed`.
#[test]
fn lamp_off_job_and_its_failure() {
    let mut s = rp::scanner();
    let mut steps = 0;
    let r = lamp_off_core(&mut s, &mut |e| {
        assert!(matches!(e, Event::Step(_)));
        steps += 1;
    })
    .unwrap();
    assert_eq!((r.model, r.reads), (Model::Plus, 1));
    let w = rp::writes(&s);
    let n = w.len();
    assert_eq!(
        w[n - 3..],
        [
            "02 08 40 05 81 00 00 00 00 00",
            "02 0F 40 0C 82 00 00 00 00 00 00 00 00 00 00 D6 03",
            "02 04 40 01 80 00",
        ]
    );
    assert!(steps >= n);

    /// The fake scanner with a PicL whose lamp status never sets bit 4.
    struct NoZero(Scanner);
    impl Channel for NoZero {
        type Error = ReplayErr;
        fn send(&mut self, p: &crate::session::Packet) -> Result<(), ReplayErr> {
            self.0.send(p)
        }
        fn receive(&mut self) -> Result<Vec<u8>, ReplayErr> {
            let mut v = self.0.receive()?;
            let last = self.0.sent.last().unwrap();
            if last[0] == 1 && last[2] == 0x40 && last[4] == 0x83 {
                v[4] &= !lamp::LAMP_STATUS_CURRENTS_ZERO;
            }
            Ok(v)
        }
        fn delay(&mut self, _ms: u64) {}
    }
    let mut bad = NoZero(rp::scanner());
    let e = lamp_off_core(&mut bad, &mut |_| {}).unwrap_err();
    assert!(matches!(e, JobError::StopFailed(_)), "{e:?}");
    assert!(e.to_string().contains("power-cycle"));
}

/// (d) The event stream of a scan to the film end: `ScanStarted` with the correction tables
/// first, then data-flow progress, then the summary notes (= scan.toml's log), and the files.
#[test]
fn scan_event_stream() {
    let mut s = rp::scanner();
    let mut d = Stream {
        bytes: film_stream(),
        pos: 0,
    };
    let dir = scratch("events");
    let files = ScanFiles::create(&dir).unwrap();
    let events = Rc::new(RefCell::new(Vec::new()));
    let from = ScanFrom::Warm {
        unit: scan::EXAMPLE_UNIT,
        cal: Box::new(rp::calibrated([0.98, 0.96, 0.87])),
    };
    let ev2 = events.clone();
    let done = scan_core(&mut s, &mut d, from, scan::Limits::default(), files, &StopToken::new(), &mut |e| {
        ev2.borrow_mut().push(e)
    })
    .unwrap();
    assert_eq!(done.end, scan::End::FilmEnd);
    assert!(done.frameable);
    let ev = events.borrow();
    let start = ev
        .iter()
        .position(|e| matches!(e, Event::ScanStarted(_)))
        .expect("ScanStarted");
    let Event::ScanStarted(st) = &ev[start] else {
        unreachable!()
    };
    assert!(st.tables.usable() && st.tables.pixels() == scan::PIXELS);
    assert_eq!((st.pixels, st.stagger), (scan::PIXELS, 8));
    let first_progress = ev
        .iter()
        .position(|e| matches!(e, Event::ScanProgress(_)))
        .expect("ScanProgress");
    let first_note = ev
        .iter()
        .position(|e| matches!(e, Event::Note(_)))
        .expect("Note");
    assert!(start < first_progress && first_progress < first_note);
    let notes: String = ev
        .iter()
        .filter_map(|e| match e {
            Event::Note(t) => Some(format!("{t}\n")),
            _ => None,
        })
        .collect();
    assert!(notes.contains("end: FilmEnd"));
    // scan.toml: the notes as its log, and the structured values the readers use.
    let meta = crate::meta::ScanMeta::read_dir(&dir).unwrap();
    assert_eq!(meta.text(), notes);
    let (mode, _) = roll::read_mode(&dir).unwrap();
    assert_eq!(meta.mode(), Ok(mode));
    let scan_t = meta.doc.scan.as_ref().unwrap();
    assert_eq!((scan_t.end.as_str(), scan_t.lines_stored), ("FilmEnd", 100));
    // The film start the DX labels use equals the one the log line names.
    let start = meta.film_start().expect("film start");
    assert!(notes.contains(&format!("start: {start}")), "{notes}");
    assert_eq!(plane_len(&dir, "strip.raw"), 100 * scan::LINE_BYTES);
    assert!(!pack::exists(&dir.join("strip.png")), "strip.png is never stored");
    // Existing files are never overwritten: a second scan to the same roll is refused, and a
    // roll is only ever a .fx35 file.
    assert!(matches!(ScanFiles::create(&dir), Err(JobError::File { .. })));
    assert!(matches!(ScanFiles::create(dir.parent().unwrap()), Err(JobError::Refused(_))));
    cleanup(&dir);
}

/// A packed roll is removed while it holds no plane, kept once it holds one.
#[test]
fn a_roll_without_film_is_removed_but_never_one_with_data() {
    let packed = scratch("discard");
    drop(ScanFiles::create(&packed).unwrap());
    assert!(discard_if_no_film(&packed).unwrap() && !packed.exists());
    let mut w = pack::zip::Writer::create(&packed).unwrap();
    w.add("strip.raw.zst", b"x").unwrap();
    w.commit().unwrap();
    assert!(!discard_if_no_film(&packed).unwrap() && packed.exists());
    cleanup(&packed);
}
