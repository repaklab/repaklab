//! Functional tests of the worker: the event queue's drop rules, and (feature `sim`, with the
//! user's EEPROM backup in work/eeprom-backup; skipped without it) Stop during calibration and
//! during a scan, Shutdown during a scan, a poll error, a panic inside a job, and the live-line
//! queue filling up. No USB: the worker runs against the simulator; the idle device-list read is
//! off in every test.

use super::*;

fn queue(max_lines: usize) -> Arc<Queue> {
    Arc::new(Queue {
        inner: Mutex::new(QueueInner {
            q: VecDeque::new(),
            lines: 0,
        }),
        cv: Condvar::new(),
        max_lines,
        dropped: AtomicUsize::new(0),
        wake: None,
    })
}

fn block(first: usize) -> Event {
    Event::Job(job::Event::Lines(LineBlock {
        first,
        data: Arc::from(vec![0u16; 6]),
    }))
}

/// A full queue drops preview blocks (and counts them), never control events; unread status
/// events coalesce; the order of what is kept stays.
#[test]
fn queue_drops_previews_only() {
    let q = queue(2);
    let rx = EventRx(q.clone());
    for i in 0..5 {
        q.push(block(i));
    }
    q.push(Event::JobStarted(JobKind::Scan));
    q.push(Event::Disconnected { why: "x".into() });
    assert_eq!(rx.dropped_line_blocks(), 3);
    let mut got = Vec::new();
    while let Some(e) = rx.try_recv() {
        got.push(e);
    }
    assert_eq!(got.len(), 4);
    assert!(matches!(&got[0], Event::Job(job::Event::Lines(b)) if b.first == 0));
    assert!(matches!(&got[1], Event::Job(job::Event::Lines(b)) if b.first == 1));
    assert!(matches!(got[2], Event::JobStarted(JobKind::Scan)));
    assert!(matches!(got[3], Event::Disconnected { .. }));
    // room again after reading
    q.push(block(9));
    assert!(rx.try_recv().is_some());
    assert!(rx.recv_timeout(Duration::from_millis(20)).is_none(), "bounded wait on an empty queue");
}

/// Stop with nothing running, a job with no connection: refused, nothing sent, thread ends.
#[test]
fn jobs_without_a_connection_are_refused_and_shutdown_is_bounded() {
    let (w, rx) = Worker::spawn(WorkerOpts {
        enumerate_every: None,
        ..Default::default()
    });
    w.stop();
    w.send(Command::LampOff);
    let e = rx.recv_timeout(Duration::from_secs(5)).expect("an answer");
    assert!(
        matches!(&e, Event::JobFinished(JobResult { kind: JobKind::LampOff, outcome: Err(JobError::Refused(_)), .. })),
        "{e:?}"
    );
    assert!(w.shutdown(Duration::from_secs(5)));
}

#[cfg(feature = "sim")]
mod with_sim {
    use super::*;
    use crate::session::mode::{FilmType, Resolution};
    use crate::session::sim::{Sim, SimSource};
    use std::path::Path;
    use std::sync::mpsc::{channel, sync_channel};

    fn work() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../work")
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("pakon-worker-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    /// A hand-made stored Base-16 scan (flat tables, `n` film lines), as the simulator's tests.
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

    /// The simulator over a fixture of `n` lines, or None when the EEPROM backup is absent.
    fn sim(name: &str, n: usize) -> Option<(Sim, PathBuf)> {
        let ee = work().join("eeprom-backup");
        if !ee.join("sectionA-primary.bin").exists() {
            eprintln!("skipped: EEPROM backup not in work/eeprom-backup");
            return None;
        }
        let dir = scratch(name);
        fixture(&dir, n + 40);
        let s = Sim::open(&SimSource {
            scan_dir: dir.clone(),
            eeprom_dir: ee,
            first_line: 40,
            lines: Some(n),
        })
        .unwrap();
        Some((s, dir))
    }

    fn quick() -> WorkerOpts {
        WorkerOpts {
            poll_every: Duration::from_millis(20),
            enumerate_every: None,
            ..Default::default()
        }
    }

    /// Events up to and including the first that `pred` accepts (bounded by `secs`).
    fn until(rx: &EventRx, secs: u64, mut pred: impl FnMut(&Event) -> bool) -> Vec<Event> {
        let end = Instant::now() + Duration::from_secs(secs);
        let mut v = Vec::new();
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            if let Some(e) = rx.recv_timeout(left) {
                let stop = pred(&e);
                v.push(e);
                if stop {
                    return v;
                }
            }
        }
        panic!("event not seen within {secs} s; got {} events: {v:?}", v.len());
    }

    fn finished(e: &Event, k: JobKind) -> bool {
        matches!(e, Event::JobFinished(r) if r.kind == k)
    }

    fn connect(w: &Worker, rx: &EventRx, sim: &Sim) {
        w.send(Command::ConnectSim(sim.clone()));
        let ev = until(rx, 20, |e| finished(e, JobKind::Connect));
        let Some(Event::JobFinished(r)) = ev.last() else { unreachable!() };
        assert!(r.outcome.is_ok(), "{r:?}");
        assert!(ev.iter().any(|e| matches!(e, Event::Connected { model: Model::Plus, .. })));
    }

    fn hex_writes(sim: &Sim, from: usize) -> Vec<String> {
        // writes and commands only (the reads and status polls in between are not the point)
        sim.sent()[from..]
            .iter()
            .filter(|b| matches!(b[0], 0x02 | 0x04))
            .map(|b| b.iter().map(|x| format!("{x:02X}")).collect::<Vec<_>>().join(" "))
            .collect()
    }

    const STOP_PATH: [&str; 6] = [
        "02 06 44 03 82 00 60 00", // acquire off
        "02 08 40 05 81 00 00 00 00 00", // currents 0
        "02 0F 40 0C 82 00 00 00 00 00 00 00 00 00 00 D6 03", // on-times 0
        "02 04 40 01 80 00", // enable off
        "02 04 10 01 84 02", // ResetFifos
        "04 03 44 00 A2",    // motor stop
    ];
    const LED_STOPPED: &str = "02 06 44 03 82 09 17 02";

    /// The stop path's six steps in order, all after `from`; returns their positions.
    fn stop_path_after(sim: &Sim, from: usize) -> Vec<usize> {
        order_after(sim, from, &STOP_PATH)
    }

    /// The calibration's own clean-up (ledcal): LEDs off confirmed, then acquire off, ResetFifos.
    fn cal_stop_after(sim: &Sim, from: usize) -> Vec<usize> {
        order_after(sim, from, &[STOP_PATH[1], STOP_PATH[2], STOP_PATH[3], STOP_PATH[0], STOP_PATH[4]])
    }

    fn order_after(sim: &Sim, from: usize, seq: &[&str]) -> Vec<usize> {
        let w = hex_writes(sim, from);
        let at: Vec<usize> = seq
            .iter()
            .map(|h| w.iter().rposition(|x| x == h).unwrap_or_else(|| panic!("{h} not sent after {from}")))
            .collect();
        assert!(at.windows(2).all(|p| p[0] < p[1]), "stop path order {at:?}");
        at
    }

    /// A hook that, on the first event `hit` accepts, tells the test and holds the job until the
    /// test releases it (bounded), so a stop can be requested at a known point.
    fn hold_at(
        hit: impl Fn(&job::Event) -> bool + Send + 'static,
    ) -> (EventHook, Receiver<()>, Sender<()>) {
        let (seen_tx, seen_rx) = sync_channel(1);
        let (go_tx, go_rx) = channel::<()>();
        let mut done = false;
        let hook = move |e: &job::Event| {
            if !done && hit(e) {
                done = true;
                let _ = seen_tx.send(());
                let _ = go_rx.recv_timeout(Duration::from_secs(20));
            }
            false
        };
        (Box::new(hook), seen_rx, go_tx)
    }

    /// Stop during the calibration: the job ends with the session's stop path (EP6 cancelled,
    /// acquire off, LEDs off, ResetFifos, motor stop), and the idle poll resumes.
    #[test]
    fn stop_during_calibration() {
        let Some((sim, dir)) = sim("cal", 100) else { return };
        let (hook, seen, go) = hold_at(|e| matches!(e, job::Event::Phase(job::Phase::DarkOffset(_))));
        let (w, rx) = Worker::spawn(WorkerOpts {
            event_hook: Some(hook),
            ..quick()
        });
        connect(&w, &rx, &sim);
        let before = sim.sent().len();
        w.send(Command::Calibrate(Mode {
            res: Resolution::Base16,
            film: FilmType::Negative,
        }));
        seen.recv_timeout(Duration::from_secs(20)).expect("calibration reached its first pass");
        w.stop();
        go.send(()).unwrap();
        let ev = until(&rx, 30, |e| finished(e, JobKind::Calibrate));
        let Some(Event::JobFinished(JobResult { outcome: Ok(JobDone::Calibrated(o)), panicked: false, .. })) = ev.last()
        else {
            panic!("{:?}", ev.last())
        };
        assert!(o.dark.stopped.is_some(), "the calibration reports the stop");
        cal_stop_after(&sim, before);
        assert_eq!(sim.currents(), [0; 3]);
        // idle again: Status events keep coming
        until(&rx, 10, |e| matches!(e, Event::Status(s) if s.leds_off_confirmed));
        assert!(w.shutdown(Duration::from_secs(10)));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Stop during the scan, with a job command and a Disconnect sent meanwhile: the scan ends
    /// `UserStop` with the stop path and the front LED; the extra job is refused, the Disconnect
    /// is carried out after the job; live line blocks arrived and strip.raw holds the lines.
    #[test]
    fn stop_during_scan_and_commands_meanwhile() {
        let Some((sim, dir)) = sim("scan", 1500) else { return };
        let out = scratch("scan-out");
        let (hook, seen, go) = hold_at(|e| matches!(e, job::Event::ScanProgress(_)));
        let (w, rx) = Worker::spawn(WorkerOpts {
            event_hook: Some(hook),
            ..quick()
        });
        connect(&w, &rx, &sim);
        let before = sim.sent().len();
        w.send(Command::Scan {
            dir: out.clone(),
            opts: ScanOpts {
                mode: sim.mode(),
                limits: scan::Limits::default(),
            },
        });
        seen.recv_timeout(Duration::from_secs(30)).expect("the scan produced progress");
        w.send(Command::LampOff);
        w.send(Command::Disconnect);
        w.stop();
        go.send(()).unwrap();
        let mut ev = until(&rx, 30, |e| finished(e, JobKind::Scan));
        let Some(Event::JobFinished(JobResult { outcome: Ok(JobDone::Scanned(done)), .. })) = ev.last() else {
            panic!("{:?}", ev.last())
        };
        assert_eq!(done.end, scan::End::UserStop);
        let stored = done.status.stored;
        assert!(stored > 0 && stored < 1500, "stored {stored}");
        let at = stop_path_after(&sim, before);
        let w_all = hex_writes(&sim, before);
        let led = w_all.iter().rposition(|x| x == LED_STOPPED).unwrap();
        assert!(led > at[5] && w_all[led + 1].starts_with("02 06 44 03 82 09"), "front LED stopped, then ready");
        assert_eq!(sim.currents(), [0; 3]);
        let raw = std::fs::read(out.join("strip.raw")).unwrap();
        assert_eq!(raw.len(), stored * scan::LINE_BYTES);
        // the rest: the refused job, then the disconnect
        ev.extend(until(&rx, 10, |e| matches!(e, Event::Disconnected { .. })));
        assert!(ev.iter().any(|e| matches!(e, Event::JobFinished(JobResult { kind: JobKind::LampOff, outcome: Err(JobError::Refused(_)), .. }))));
        let lines: usize = ev
            .iter()
            .filter_map(|e| match e {
                Event::Job(job::Event::Lines(b)) => Some(b.data.len() / (scan::PIXELS * 3)),
                _ => None,
            })
            .sum();
        assert_eq!(lines, stored, "every stored line was handed over (queue not full)");
        assert!(w.shutdown(Duration::from_secs(10)));
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(out);
    }

    /// Shutdown during a scan: the stop path runs, the thread ends within the bound.
    #[test]
    fn shutdown_during_scan() {
        let Some((sim, dir)) = sim("shut", 1500) else { return };
        let out = scratch("shut-out");
        let (hook, seen, go) = hold_at(|e| matches!(e, job::Event::ScanProgress(_)));
        let (w, rx) = Worker::spawn(WorkerOpts {
            event_hook: Some(hook),
            ..quick()
        });
        connect(&w, &rx, &sim);
        let before = sim.sent().len();
        w.send(Command::Scan {
            dir: out.clone(),
            opts: ScanOpts {
                mode: sim.mode(),
                limits: scan::Limits::default(),
            },
        });
        seen.recv_timeout(Duration::from_secs(30)).expect("the scan produced progress");
        // release the held job shortly after `shutdown` has set the stop and the end request
        let rel = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            let _ = go.send(());
        });
        let t0 = Instant::now();
        assert!(w.shutdown(Duration::from_secs(30)), "worker thread joined within its bound");
        assert!(t0.elapsed() < Duration::from_secs(30));
        rel.join().unwrap();
        stop_path_after(&sim, before);
        assert_eq!(sim.currents(), [0; 3]);
        let mut ev = Vec::new();
        while let Some(e) = rx.try_recv() {
            ev.push(e);
        }
        assert!(ev.iter().any(|e| matches!(e, Event::JobFinished(JobResult { outcome: Ok(JobDone::Scanned(d)), .. }) if d.end == scan::End::UserStop)));
        assert!(ev.iter().any(|e| matches!(e, Event::Disconnected { .. })));
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(out);
    }

    /// A poll error ends the connection with an event and the worker does not poll again.
    #[test]
    fn poll_error_ends_the_connection() {
        let Some((sim, dir)) = sim("poll", 10) else { return };
        let (w, rx) = Worker::spawn(quick());
        connect(&w, &rx, &sim);
        until(&rx, 10, |e| matches!(e, Event::Status(_)));
        sim.unplug();
        let ev = until(&rx, 10, |e| matches!(e, Event::Disconnected { .. }));
        let Some(Event::Disconnected { why }) = ev.last() else { unreachable!() };
        assert!(why.contains("poll failed"), "{why}");
        // nothing more is polled
        let n = sim.sent().len();
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_none());
        assert_eq!(sim.sent().len(), n);
        assert!(w.shutdown(Duration::from_secs(5)));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A panic inside a scan (injected in its event sink) still runs the emergency stop on the
    /// worker thread before it reports; the worker survives and can connect again.
    #[test]
    fn panic_in_a_scan_runs_the_emergency_stop() {
        let Some((sim, dir)) = sim("panic", 1500) else { return };
        let out = scratch("panic-out");
        let at_panic = Arc::new(AtomicUsize::new(0));
        let (s2, a2) = (sim.clone(), at_panic.clone());
        let (w, rx) = Worker::spawn(WorkerOpts {
            event_hook: Some(Box::new(move |e| {
                let hit = matches!(e, job::Event::ScanProgress(_));
                if hit {
                    a2.store(s2.sent().len(), Ordering::SeqCst);
                }
                hit
            })),
            ..quick()
        });
        connect(&w, &rx, &sim);
        w.send(Command::Scan {
            dir: out.clone(),
            opts: ScanOpts {
                mode: sim.mode(),
                limits: scan::Limits::default(),
            },
        });
        let ev = until(&rx, 30, |e| matches!(e, Event::Disconnected { .. }));
        let r = ev
            .iter()
            .find_map(|e| match e {
                Event::JobFinished(r) => Some(r),
                _ => None,
            })
            .expect("JobFinished before Disconnected");
        assert!(r.panicked);
        assert!(matches!(&r.outcome, Err(JobError::Failed(m)) if m.to_string().contains("panicked")), "{r:?}");
        let from = at_panic.load(Ordering::SeqCst);
        assert!(from > 0);
        let at = stop_path_after(&sim, from);
        let w_all = hex_writes(&sim, from);
        let led = w_all.iter().rposition(|x| x == LED_STOPPED).unwrap();
        assert!(led > at[5], "scan was running: the front LED is stopped as well");
        assert_eq!(sim.currents(), [0; 3]);
        // the worker thread lives on
        w.send(Command::ConnectSim(sim.clone()));
        until(&rx, 20, |e| matches!(e, Event::Connected { .. }));
        assert!(w.shutdown(Duration::from_secs(10)));
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(out);
    }

    /// Nobody reads the live lines and the queue holds two blocks: previews are dropped (counted),
    /// the job's end is not, and strip.raw is the served range byte for byte.
    #[test]
    fn full_live_queue_drops_previews_not_strip_raw() {
        let Some((sim, dir)) = sim("live", 1200) else { return };
        let out = scratch("live-out");
        let (w, rx) = Worker::spawn(WorkerOpts {
            lines_queue: 2,
            ..quick()
        });
        connect(&w, &rx, &sim);
        w.send(Command::Scan {
            dir: out.clone(),
            opts: ScanOpts {
                mode: sim.mode(),
                limits: scan::Limits::default(),
            },
        });
        // do not read: wait for scan.toml (written last), bounded
        let meta = out.join(crate::meta::SCAN_FILE);
        for _ in 0..600 {
            if std::fs::metadata(&meta).map(|m| m.len() > 0).unwrap_or(false) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let ev = until(&rx, 10, |e| finished(e, JobKind::Scan));
        let blocks = ev.iter().filter(|e| matches!(e, Event::Job(job::Event::Lines(_)))).count();
        assert!(blocks <= 2, "{blocks}");
        assert!(rx.dropped_line_blocks() > 0, "1200 lines are 19 blocks");
        assert!(matches!(ev.last(), Some(Event::JobFinished(JobResult { outcome: Ok(JobDone::Scanned(_)), .. }))));
        let all = std::fs::read(dir.join("strip.raw")).unwrap();
        let lb = scan::LINE_BYTES;
        let got = std::fs::read(out.join("strip.raw")).unwrap();
        assert!(got == all[40 * lb..(40 + 1200) * lb], "strip.raw differs from the served range");
        assert!(w.shutdown(Duration::from_secs(10)));
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(out);
    }

    /// Hot start: one roll with `keep_warm`, run to its end; returns the worker with the
    /// scanner warm (LEDs lit, motor stopped) and the idle status showing it.
    fn warm_roll(name: &str, warm_idle: Duration) -> Option<(Sim, PathBuf, PathBuf, Worker, EventRx)> {
        let (sim, dir) = sim(name, 200)?;
        let out = scratch(&format!("{name}-out"));
        let (w, rx) = Worker::spawn(WorkerOpts { warm_idle, ..quick() });
        connect(&w, &rx, &sim);
        w.send(Command::Scan {
            dir: out.clone(),
            opts: ScanOpts {
                mode: sim.mode(),
                limits: scan::Limits {
                    keep_warm: true,
                    ..Default::default()
                },
            },
        });
        let ev = until(&rx, 30, |e| finished(e, JobKind::Scan));
        assert!(matches!(ev.last(), Some(Event::JobFinished(JobResult { outcome: Ok(JobDone::Scanned(_)), .. }))), "{:?}", ev.last());
        assert!(ev.iter().any(|e| matches!(e, Event::Job(job::Event::Warm(job::WarmChange::Kept { .. })))));
        assert_eq!(sim.lamp_and_motor(), (true, false), "warm: LEDs lit, motor stopped");
        assert_ne!(sim.currents(), [0; 3]);
        Some((sim, dir, out, w, rx))
    }

    fn cooled(e: &Event) -> bool {
        matches!(e, Event::Job(job::Event::Warm(job::WarmChange::Ended { confirmed: true, .. })))
    }

    /// The warm state's idle bound (scaled down to 400 ms): the idle poll shows the time left,
    /// then ends it with the LEDs off confirmed (0x83 bit 4), the motor still stopped.
    #[test]
    fn warm_state_ends_after_the_idle_limit() {
        let Some((sim, dir, out, w, rx)) = warm_roll("warm-idle", Duration::from_millis(400)) else { return };
        let ev = until(&rx, 10, cooled);
        assert!(ev.iter().any(|e| matches!(e, Event::Status(s) if s.warm.is_some_and(|x| x.left <= Duration::from_millis(400)))));
        assert_eq!(sim.currents(), [0; 3]);
        assert_eq!(sim.lamp_and_motor(), (false, false));
        // The next idle ticks read the LEDs off (0x83 bit 4) and no warm state.
        let ev = until(&rx, 5, |e| matches!(e, Event::Status(s) if s.leds_off_confirmed));
        assert!(matches!(ev.last(), Some(Event::Status(s)) if s.warm.is_none()));
        assert!(std::fs::read_to_string(out.join(job::activity::FILE)).unwrap().contains("stays warm"));
        assert!(w.shutdown(Duration::from_secs(10)));
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(out);
    }

    /// Disconnect while warm: the LEDs go off (confirmed) before the link is released.
    #[test]
    fn disconnect_while_warm_turns_the_leds_off() {
        let Some((sim, dir, out, w, rx)) = warm_roll("warm-disc", job::WARM_IDLE) else { return };
        w.send(Command::Disconnect);
        let ev = until(&rx, 10, |e| matches!(e, Event::Disconnected { .. }));
        assert!(ev.iter().any(cooled), "{ev:?}");
        assert_eq!(sim.currents(), [0; 3]);
        assert_eq!(sim.lamp_and_motor(), (false, false));
        assert!(w.shutdown(Duration::from_secs(10)));
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(out);
    }

    /// Closing the app while warm (Shutdown): the LEDs go off before the thread ends.
    #[test]
    fn shutdown_while_warm_turns_the_leds_off() {
        let Some((sim, dir, out, w, _rx)) = warm_roll("warm-shut", job::WARM_IDLE) else { return };
        assert!(w.shutdown(Duration::from_secs(10)));
        assert_eq!(sim.currents(), [0; 3]);
        assert_eq!(sim.lamp_and_motor(), (false, false));
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(out);
    }
}
