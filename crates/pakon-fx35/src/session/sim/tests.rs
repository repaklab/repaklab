//! Functional tests of the simulator under the job layer: a scan of a stored strip writes a
//! strip.raw equal to the served range, the lamp-off and the LED calibration run against it,
//! and a packet outside the allow-lists is refused. The EEPROM backup (`work/eeprom-backup`,
//! the user's unit) is needed for the unit's values; those tests skip when it is absent.

use std::path::Path;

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
    // A folder's strip.raw, or a packed roll's strip.raw.zst decompressed.
    let got = crate::pack::read(&out.join("strip.raw")).unwrap();
    assert!(got == want, "strip.raw differs from the served range ({} bytes)", got.len());
    // The job layer ran its whole sequence: tables, scan.txt and the calibration events.
    assert!(events.iter().any(|e| matches!(e, Event::ScanStarted(_))));
    assert!(crate::pack::exists(&out.join(crate::meta::SCAN_FILE)) && crate::pack::exists(&out.join("dark_g.u16")));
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
    // The same scan into a packed roll: strip.raw.zst gives the served range back, the roll
    // opens, and there is no strip.png and no working folder.
    let packed = out.join("roll.fx35");
    scan_and_compare(&src, &packed, 200);
    let a = crate::pack::archive(&packed).unwrap();
    assert!(a.entry("strip.raw.zst").is_some() && a.entry("strip.png").is_none() && a.entry("activity.txt").is_some());
    assert_eq!(crate::roll::Roll::open(&packed, &Default::default()).unwrap().parts.len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// Cut strips through the job: the stored strip is fed `fed` times (one per motor start), then
/// the gate stays empty. `done_after` requests Done when that strip has been scanned. Returns
/// the job's result, the strips reported and the packets sent.
type CutRun = (PathBuf, job::ScanDone, Vec<(usize, usize)>, Vec<Vec<u8>>);

fn cut_strips_run(name: &str, fed: usize, done_after: Option<usize>) -> Option<CutRun> {
    cut_strips_into(name, fed, done_after, None)
}

/// [`cut_strips_run`] into the packed roll `packed` (a new one, or scan more into it when it
/// exists).
fn cut_strips_into(name: &str, fed: usize, done_after: Option<usize>, packed: Option<&Path>) -> Option<CutRun> {
    let ee = eeprom_dir()?;
    let (dir, out) = (scratch(name), packed.map_or_else(|| scratch(&format!("{name}-out")), Path::to_path_buf));
    let files = match packed {
        Some(p) if p.exists() => ScanFiles::more_into(p).unwrap(),
        _ => ScanFiles::create_for(&out, true).unwrap(),
    };
    fixture(&dir, 300);
    let sim = Sim::open(&SimSource {
        scan_dir: dir.clone(),
        eeprom_dir: ee,
        first_line: 40,
        lines: Some(200),
    })
    .unwrap();
    sim.set_pace(SimPace {
        strips: Some(fed),
        ..Default::default()
    });
    let mut c = job::open_sim(sim.clone());
    let limits = Limits {
        strips: Some(scan::Strips {
            wait: Duration::from_millis(300),
            max: 5,
        }),
        ..Limits::default()
    };
    let (stop, done) = (StopToken::new(), StopToken::new());
    let mut strips = Vec::new();
    let r = job::scan_to_dir_strips(
        &mut c,
        files,
        &ScanOpts { mode: sim.mode(), limits },
        false,
        &stop,
        &done,
        &mut |e| {
            if let Event::StripScanned { index, stored, .. } = e {
                strips.push((index, stored));
                if done_after == Some(index) {
                    done.request();
                }
            }
        },
    )
    .unwrap();
    let all = std::fs::read(dir.join("strip.raw")).unwrap();
    let lb = scan::LINE_BYTES;
    // This scan's strips: the last `r.strips` of roll.toml (scan more numbers on).
    let names = crate::roll::read_roll_list(&out).unwrap().unwrap();
    for k in 1..=r.strips {
        let name = &names[names.len() - r.strips + k - 1];
        let got = crate::pack::read(&out.join(name).join("strip.raw")).unwrap();
        let want = &all[40 * lb..240 * lb];
        let first_diff = got.chunks(lb).zip(want.chunks(lb)).position(|(a, b)| a != b);
        assert!(
            got == want,
            "strip {k}: strip.raw = the served range, as received ({} vs {} lines, first differing line {first_diff:?})",
            got.len() / lb,
            want.len() / lb
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
    Some((out, r, strips, sim.sent()))
}

fn count(sent: &[Vec<u8>], r: &crate::session::Request) -> usize {
    sent.iter().filter(|p| p.as_slice() == r.packet.bytes()).count()
}

/// Two cut strips with a gap, then nothing until the wait bound: two strip folders, one roll
/// (roll.txt; `Roll::open` joins them in feed order), each motor start followed by its stop
/// path (LEDs off, motor stop) before the next, and the roll ends cleanly on the wait.
#[test]
fn cut_strips_two_strips_then_the_wait_ends_the_roll() {
    let Some((out, r, strips, sent)) = cut_strips_run("cut2", 2, None) else {
        eprintln!("skipped: EEPROM backup not in work/eeprom-backup");
        return;
    };
    assert_eq!((r.strips, r.end.clone()), (2, End::NoFilm));
    assert_eq!(strips, vec![(1, 200), (2, 200)]);
    assert!(!out.join("strip.raw").exists(), "no strip.raw in the roll folder");
    assert_eq!(crate::roll::read_roll_list(&out).unwrap().unwrap(), ["strip_01", "strip_02"]);
    assert!(!out.join(crate::roll::ROLL_TXT).exists() && !out.join(crate::meta::SCAN_TXT).exists());
    // The roll's scan.toml: its mode and one [[strip]] per strip; each strip's scan.toml gives the
    // mode and film start the readers use.
    let rm = crate::meta::ScanMeta::read_dir(&out).unwrap();
    let names: Vec<&str> = rm.doc.strips.iter().map(|s| s.name.as_str()).collect();
    assert_eq!((names, rm.doc.strips[0].lines_stored), (vec!["strip_01", "strip_02"], 200));
    for s in ["strip_01", "strip_02"] {
        let sm = crate::meta::ScanMeta::read_dir(&out.join(s)).unwrap();
        assert_eq!(sm.mode(), rm.mode());
        assert_eq!(sm.film_start(), sm.doc.scan.as_ref().unwrap().film_start_line.map(|v| v as usize));
        assert_eq!(crate::roll::read_mode(&out.join(s)).unwrap().0, rm.mode().unwrap());
    }
    let m = Model::Plus;
    let (run, stop) = (scan::motor_run_request(m), init::motor_stop(m.pic_m()));
    // Two strips and the final (empty) wait: three motor starts, each closed by a motor stop.
    assert_eq!(count(&sent, &run), 3);
    let mut open = false;
    for p in &sent {
        if p.as_slice() == run.packet.bytes() {
            assert!(!open, "a motor start before the previous one was stopped");
            open = true;
        } else if p.as_slice() == stop.packet.bytes() {
            open = false;
        }
    }
    assert!(!open, "the motor was left running");
    let roll = crate::roll::Roll::open(&out, &Default::default()).unwrap();
    assert_eq!(roll.parts.len(), 2);
    assert_eq!((roll.parts[1].offset, roll.reg_lines), (roll.parts[0].reg_lines, 2 * roll.parts[0].reg_lines));
    let _ = std::fs::remove_dir_all(&out);
}

/// Cut strips into a packed roll, then scan more into the same file: strip_01/02, then strip_03
/// appended, roll.txt and scan.txt continued, saved edits set aside, one directory entry per
/// name, and the roll opens with three parts.
#[test]
fn cut_strips_into_a_packed_roll_and_scan_more() {
    let base = scratch("packed-cut");
    std::fs::create_dir_all(&base).unwrap();
    let p = base.join("roll.fx35");
    let Some((_, r, _, _)) = cut_strips_into("pcut", 2, None, Some(&p)) else {
        eprintln!("skipped: EEPROM backup not in work/eeprom-backup");
        return;
    };
    assert_eq!(r.strips, 2);
    assert_eq!(crate::roll::read_roll_list(&p).unwrap().unwrap(), ["strip_01", "strip_02"]);
    // The roll-level scan.toml: mode and one [[strip]] per strip, read back.
    let m = crate::meta::ScanMeta::read_dir(&p).unwrap();
    assert!(m.toml && m.doc.strips.len() == 2 && m.mode().is_ok());
    crate::roll::write_edits(&p, &crate::roll::Edits::default()).unwrap();
    let (_, r, _, _) = cut_strips_into("pmore", 1, None, Some(&p)).unwrap();
    assert_eq!(r.strips, 1);
    assert_eq!(crate::roll::read_roll_list(&p).unwrap().unwrap(), ["strip_01", "strip_02", "strip_03"]);
    let m = crate::meta::ScanMeta::read_dir(&p).unwrap();
    assert!(m.text().contains("scan more: strip_03") && m.doc.strips.len() == 3);
    let a = crate::pack::archive(&p).unwrap();
    assert!(a.entry("edits.toml").is_none() && a.entry("edits-before-more.toml").is_some());
    assert!(a.entry("roll.txt").is_none() && a.entry("scan.txt").is_none());
    let mut names: Vec<&str> = a.entries().iter().map(|e| e.name.as_str()).collect();
    let n = names.len();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), n, "one directory entry per name");
    assert!(names.contains(&"strip_03/strip.raw.zst") && !names.iter().any(|n| n.ends_with("strip.png")));
    assert_eq!(crate::roll::Roll::open(&p, &Default::default()).unwrap().parts.len(), 3);
    let _ = std::fs::remove_dir_all(&base);
}

/// Done pressed after the first strip ends the roll there (no second motor start).
#[test]
fn cut_strips_done_after_a_strip_ends_the_roll() {
    let Some((out, r, strips, sent)) = cut_strips_run("cutdone", 3, Some(1)) else {
        eprintln!("skipped: EEPROM backup not in work/eeprom-backup");
        return;
    };
    assert_eq!((r.strips, r.end.clone()), (1, End::Done));
    assert_eq!(strips, vec![(1, 200)]);
    assert_eq!(count(&sent, &scan::motor_run_request(Model::Plus)), 1);
    // A single-strip roll in cut mode still opens (one part).
    assert_eq!(crate::roll::Roll::open(&out, &Default::default()).unwrap().parts.len(), 1);
    let _ = std::fs::remove_dir_all(&out);
}

/// Hot start in a batch: two rolls into `batch/roll_01` and `roll_02` (`job::next_roll_dir`)
/// with `keep_warm`. The first runs the full init and corrections and leaves the LEDs lit with
/// the motor stopped; the second starts hot: no 0x80 enable (the LEDs stayed on), no 0x81
/// current write, no AFE gain write, one motor start closed by a motor stop, a fraction of the
/// first roll's packets, and its strip.raw is the served range. Both folders get activity.txt.
#[test]
fn hot_start_second_roll_skips_the_corrections() {
    let Some(ee) = eeprom_dir() else {
        eprintln!("skipped: EEPROM backup not in work/eeprom-backup");
        return;
    };
    let (dir, batch) = (scratch("hot"), scratch("hot-batch"));
    fixture(&dir, 300);
    let sim = Sim::open(&SimSource {
        scan_dir: dir.clone(),
        eeprom_dir: ee,
        first_line: 40,
        lines: Some(200),
    })
    .unwrap();
    let mut c = job::open_sim(sim.clone());
    let opts = ScanOpts {
        mode: sim.mode(),
        limits: Limits {
            keep_warm: true,
            ..Limits::default()
        },
    };
    let roll = |c: &mut job::Connected| {
        let out = job::next_roll_dir(&batch).unwrap();
        let from = sim.sent().len();
        let mut events = Vec::new();
        let r = job::scan_to_dir(c, ScanFiles::create(&out).unwrap(), &opts, &StopToken::new(), &mut |e| events.push(e))
            .unwrap();
        assert_eq!((r.end, r.status.stored), (End::FilmEnd, 200));
        (out, sim.sent()[from..].to_vec(), events)
    };
    let (out1, sent1, ev1) = roll(&mut c);
    assert_eq!(out1.file_name().unwrap(), "roll_01");
    assert!(c.is_warm() && ev1.iter().any(|e| matches!(e, Event::Warm(job::WarmChange::Kept { .. }))));
    assert_eq!(sim.lamp_and_motor(), (true, false));
    let (out2, sent2, ev2) = roll(&mut c);
    assert_eq!(out2.file_name().unwrap(), "roll_02");
    assert!(ev2.iter().any(|e| matches!(e, Event::Warm(job::WarmChange::HotStart { .. }))));
    assert!(!ev2.iter().any(|e| matches!(e, Event::Phase(_))), "no calibration phase in the hot roll");
    let m = Model::Plus;
    let has = |sent: &[Vec<u8>], cmd: u8, addr: u8| sent.iter().any(|p| p[0] == 0x02 && p.len() > 4 && p[2] == addr && p[4] == cmd);
    assert!(has(&sent1, 0x80, 0x40) && has(&sent1, 0x81, 0x40), "roll 1 lights the LEDs");
    assert!(!has(&sent2, 0x80, 0x40) && !has(&sent2, 0x81, 0x40), "roll 2: LEDs already lit, currents unchanged");
    // AFE writes (PicM 0x84: offsets, gains) belong to the corrections only.
    assert!(has(&sent1, 0x84, 0x44) && !has(&sent2, 0x84, 0x44), "roll 2 sends no AFE offset/gain");
    assert!(sent2.len() * 3 < sent1.len(), "{} vs {} packets", sent2.len(), sent1.len());
    assert_eq!(count(&sent2, &scan::motor_run_request(m)), 1);
    assert_eq!(count(&sent2, &init::motor_stop(m.pic_m())), 1);
    let lb = scan::LINE_BYTES;
    let all = std::fs::read(dir.join("strip.raw")).unwrap();
    assert!(std::fs::read(out2.join("strip.raw")).unwrap() == all[40 * lb..240 * lb]);
    let log2 = std::fs::read_to_string(out2.join(job::activity::FILE)).unwrap();
    assert!(log2.contains("hot start") && log2.contains("stays warm"), "{log2}");
    assert!(std::fs::read_to_string(out1.join(job::activity::FILE)).unwrap().contains("calibrating"));
    // Ending the warm state: LEDs off, confirmed.
    job::end_warm(&mut c, "test", &mut |_| {}).unwrap();
    assert_eq!((sim.currents(), sim.lamp_and_motor()), ([0; 3], (false, false)));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&batch);
}

/// Live DX: with the stored dx.txt replayed, the job reports every 0x90 reply it reads as an
/// `Event::Dx`, exactly the replies (and order) of the dx.txt it writes, and strip.raw is still
/// the served range.
#[test]
fn dx_events_are_the_replies_of_dx_txt() {
    let Some(ee) = eeprom_dir() else {
        eprintln!("skipped: EEPROM backup not in work/eeprom-backup");
        return;
    };
    let (dir, out) = (scratch("dx"), scratch("dx-out"));
    fixture(&dir, 300);
    // The stored scan's film started at line 1000; a guide record at TMR1 1090, then a code
    // 35-3 (position 1184) and an empty reply: due at served lines 120 and 220.
    let mut meta = std::fs::read_to_string(dir.join("scan.txt")).unwrap();
    meta.push_str("end: FilmEnd; lines read 1400, stored 300, film Ended { start: 1000, end: 1300 }\n");
    std::fs::write(dir.join("scan.txt"), meta).unwrap();
    let pad = " 00".repeat(15);
    let stored = format!(
        "reply 04 4C 01 27 01 04 42 CC{pad} 00 00 00 00 00\nreply 04 B0 02 35 01 04 A0 CC 03 01 98 C6 08{pad}\nreply 04 B1 01 30 01 04 A0 CC{pad} 00 00 00 00 00\n"
    );
    std::fs::write(dir.join(crate::session::dx::FILE), &stored).unwrap();
    let sim = Sim::open(&SimSource {
        scan_dir: dir.clone(),
        eeprom_dir: ee,
        first_line: 40,
        lines: Some(200),
    })
    .unwrap();
    assert_eq!(sim.replay_dx().unwrap(), 3);
    let mut c = job::open_sim(sim.clone());
    let mut events = Vec::new();
    let mode = sim.mode();
    job::scan_to_dir(
        &mut c,
        ScanFiles::create(&out).unwrap(),
        &ScanOpts { mode, limits: Limits::default() },
        &StopToken::new(),
        &mut |e| events.push(e),
    )
    .unwrap();
    let live: Vec<Vec<u8>> = events
        .iter()
        .filter_map(|e| match e {
            Event::Dx(d) => Some(d.clone()),
            _ => None,
        })
        .collect();
    // New scans keep the replies in scan.toml's [dx] (no dx.txt).
    assert!(!out.join(crate::session::dx::FILE).exists());
    let written = crate::meta::ScanMeta::read_dir(&out).unwrap().dx_replies().unwrap().unwrap();
    assert_eq!(live, written);
    assert_eq!(crate::session::dx::read_dir(&out).unwrap().unwrap().vote.map(|v| v.product), Some(35));
    let r = crate::session::dx::read(&live);
    let v = r.vote.expect("the replayed code is read");
    assert_eq!((v.product, v.generation, v.valid), (35, 3, 1));
    let lb = scan::LINE_BYTES;
    let all = std::fs::read(dir.join("strip.raw")).unwrap();
    assert!(std::fs::read(out.join("strip.raw")).unwrap() == all[40 * lb..240 * lb]);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// The fixture of `dx_events_are_the_replies_of_dx_txt` (300 lines, a stored code due at served
/// lines 120 and 220), scanned at 4000 lines/s with `dx_raw` on or off. Returns the packets sent
/// and the scan.txt.
fn scan_dx_fixture(dir: &Path, out: &Path, ee: &Path, dx_raw: bool) -> (Vec<Vec<u8>>, String) {
    let sim = Sim::open(&SimSource {
        scan_dir: dir.to_path_buf(),
        eeprom_dir: ee.to_path_buf(),
        first_line: 40,
        lines: Some(200),
    })
    .unwrap();
    assert_eq!(sim.replay_dx().unwrap(), 3);
    sim.set_pace(SimPace {
        lines_per_sec: Some(4000.0),
        ..Default::default()
    });
    let mut c = job::open_sim(sim.clone());
    let mode = sim.mode();
    let done = job::scan_to_dir(
        &mut c,
        ScanFiles::create(out).unwrap(),
        &ScanOpts {
            mode,
            limits: Limits {
                dx_raw,
                ..Limits::default()
            },
        },
        &StopToken::new(),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(done.end, End::FilmEnd);
    let lb = scan::LINE_BYTES;
    let all = std::fs::read(dir.join("strip.raw")).unwrap();
    assert!(std::fs::read(out.join("strip.raw")).unwrap() == all[40 * lb..240 * lb], "strip.raw = served range");
    (sim.sent(), crate::meta::ScanMeta::read_dir(out).unwrap().text())
}

/// `--dx-raw`: the sampler adds 0x93 reads and nothing else (every other packet identical and
/// in the same order as without it), all of them before the stop path; strip.raw and dx.txt are
/// unchanged, and dx-raw.csv holds the simulator's empty-gate readings stamped with line counts.
#[test]
fn dx_raw_adds_only_sensor_reads_and_writes_the_csv() {
    let Some(ee) = eeprom_dir() else {
        eprintln!("skipped: EEPROM backup not in work/eeprom-backup");
        return;
    };
    let (dir, off, on) = (scratch("dxraw"), scratch("dxraw-off"), scratch("dxraw-on"));
    fixture(&dir, 300);
    let mut meta = std::fs::read_to_string(dir.join("scan.txt")).unwrap();
    meta.push_str("end: FilmEnd; lines read 1400, stored 300, film Ended { start: 1000, end: 1300 }\n");
    std::fs::write(dir.join("scan.txt"), meta).unwrap();
    let pad = " 00".repeat(15);
    std::fs::write(
        dir.join(crate::session::dx::FILE),
        format!("reply 04 4C 01 27 01 04 42 CC{pad} 00 00 00 00 00\nreply 04 B0 02 35 01 04 A0 CC 03 01 98 C6 08{pad}\nreply 04 B1 01 30 01 04 A0 CC{pad} 00 00 00 00 00\n"),
    )
    .unwrap();
    let (sent_off, txt_off) = scan_dx_fixture(&dir, &off, &ee, false);
    let (sent_on, txt_on) = scan_dx_fixture(&dir, &on, &ee, true);
    let live = dxdiag::live(0x40).packet.bytes().to_vec();
    let others = |s: &[Vec<u8>]| s.iter().filter(|p| **p != live).cloned().collect::<Vec<_>>();
    assert_eq!(others(&sent_on), others(&sent_off), "only 0x93 reads added");
    let n93 = |s: &[Vec<u8>]| s.iter().filter(|p| **p == live).count();
    let added = n93(&sent_on) - n93(&sent_off);
    // The stop path (acquire off ... motor stop, front LED) follows the last sensor read.
    let last93 = sent_on.iter().rposition(|p| *p == live).unwrap();
    let acq_off = sent_on.iter().rposition(|p| *p == [2, 6, 0x44, 3, 0x82, 0, 0x60, 0]).unwrap();
    let motor_stop = sent_on.iter().rposition(|p| *p == [4, 3, 0x44, 0, 0xA2]).unwrap();
    assert!(last93 < acq_off && acq_off < motor_stop);
    let replies = |d: &Path| crate::meta::ScanMeta::read_dir(d).unwrap().dx_replies().unwrap().unwrap();
    assert_eq!(replies(&off), replies(&on));
    assert!(!off.join(crate::session::dxraw::FILE).exists() && !txt_off.contains("dx-raw"));
    let csv = std::fs::read_to_string(on.join(crate::session::dxraw::FILE)).unwrap();
    let mut rows = csv.lines();
    assert_eq!(rows.next(), Some(crate::session::dxraw::HEADER));
    let rows: Vec<Vec<f64>> = rows.map(|r| r.split(',').map(|x| x.parse().unwrap()).collect()).collect();
    // ≈ 0.07 s of data flow at 4000 lines/s; at least a few readings, all of them answered.
    assert!(rows.len() >= 3 && rows.len() == added, "{} rows, {added} reads added", rows.len());
    assert!(rows.iter().all(|r| r[3..] == [164.0, 140.0, 174.0, 141.0]));
    assert!(rows.windows(2).all(|w| w[0][0] <= w[1][0] && w[0][1] <= w[1][1] && w[0][2] <= w[1][2]));
    assert!(rows.last().unwrap()[1] <= 260.0 + 1.0);
    let note = txt_on.lines().find(|l| l.starts_with("dx-raw:")).expect("scan.txt dx-raw line");
    assert!(note.contains(&format!("{} samples", rows.len())) && note.contains("0 busy"), "{note}");
    // Our decoder's line follows (crate::dxsoft): the empty gate holds no code.
    let soft = txt_on.lines().find(|l| l.starts_with("dx-soft:")).expect("scan.txt dx-soft line");
    assert!(soft.starts_with("dx-soft: 0 codes, none valid"), "{soft}");
    assert!(!txt_off.contains("dx-soft"));
    for d in [&dir, &off, &on] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// A panic in the read loop with `--dx-raw` on (here: the job's event callback) reaches the
/// caller at once: the sampler is told to stop as the panic unwinds, instead of the scope waiting
/// for its own bound (the time limit + 60 s, with the LEDs on and nothing polled).
#[test]
fn dx_raw_sampler_ends_when_the_read_loop_panics() {
    let Some(ee) = eeprom_dir() else {
        eprintln!("skipped: EEPROM backup not in work/eeprom-backup");
        return;
    };
    let (dir, out) = (scratch("dxraw-panic"), scratch("dxraw-panic-out"));
    fixture(&dir, 300);
    let sim = Sim::open(&SimSource {
        scan_dir: dir.clone(),
        eeprom_dir: ee,
        first_line: 40,
        lines: Some(200),
    })
    .unwrap();
    sim.set_pace(SimPace {
        lines_per_sec: Some(4000.0),
        ..Default::default()
    });
    let mut c = job::open_sim(sim.clone());
    let opts = ScanOpts {
        mode: sim.mode(),
        limits: Limits {
            dx_raw: true,
            ..Limits::default()
        },
    };
    let t = std::time::Instant::now();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        job::scan_to_dir_live(
            &mut c,
            ScanFiles::create(&out).unwrap(),
            &opts,
            true,
            &StopToken::new(),
            &mut |e| {
                if matches!(e, job::Event::Lines(_)) {
                    panic!("test: callback fails mid-scan");
                }
            },
        )
    }));
    assert!(r.is_err(), "the panic reaches the caller");
    assert!(t.elapsed() < std::time::Duration::from_secs(30), "took {:?}", t.elapsed());
    for d in [&dir, &out] {
        let _ = std::fs::remove_dir_all(d);
    }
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
