//! The activity log: what the scanner is doing, step by step, in plain words, from the job's
//! own event stream ([`Event`]). The GUI's activity panel shows the same lines; a scan writes
//! them to `activity.txt` in its roll folder ([`Log`]), each with the local wall-clock time.
//! Nothing here sends anything or changes what is stored.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use super::{Event, Phase, WarmChange};
use crate::session::scan::{End, Film};

/// The roll folder's activity log file.
pub const FILE: &str = "activity.txt";

fn secs(d: std::time::Duration) -> String {
    let s = d.as_secs();
    if s >= 60 {
        format!("{} min {:02} s", s / 60, s % 60)
    } else {
        format!("{:.1} s", d.as_secs_f64())
    }
}

/// Why a data flow ended, in plain words.
pub fn end_text(e: &End) -> String {
    match e {
        End::FilmEnd => "film end".into(),
        End::MaxLines => "film-length bound reached".into(),
        End::NoFilm => "no film arrived within the wait".into(),
        End::TimeLimit => "time limit reached".into(),
        End::UserStop => "stopped by the user".into(),
        End::MarkerLost { line } => format!("line marker lost at line {line}"),
        End::DataTimeout => "data stopped arriving".into(),
        End::Fault(f) => format!("scanner fault: {f}"),
        End::Output(o) => format!("writing failed: {o}"),
        End::Calibration(c) => format!("calibration did not finish: {c}"),
        End::TransferBound => "transfer bound reached".into(),
        End::Done => "roll finished (Done)".into(),
    }
}

/// One event in plain words, or `None` for events too frequent or too technical for the log
/// (USB steps, ticks, line blocks, DX replies, all but the first and every tenth progress).
pub fn describe(e: &Event) -> Option<String> {
    Some(match e {
        Event::Eeprom { copy } if *copy == 0 => "reading the unit's calibration EEPROM (read-only)".into(),
        Event::Phase(p) => match p {
            Phase::Guide(_) => "guide sensors checked (DX and film-guide thresholds set, RAM only)".into(),
            Phase::LampReady { ticks } => format!("lamp temperature ready ({ticks} checks)"),
            Phase::DarkOffset(p) if p.n == 1 => "calibrating: dark offsets (LEDs off)".into(),
            Phase::FixedPattern { n, .. } => format!("calibrating: dark pattern pass {n} done"),
            Phase::Current(p) if p.n == 1 => "calibrating: LED currents".into(),
            Phase::Duty(p) if p.n == 1 && p.round == 1 => "calibrating: LED duty cycles".into(),
            Phase::Bump { .. } => "calibrating: raising LED current / gain".into(),
            Phase::Bright => "calibrating: bright pattern done".into(),
            _ => return None,
        },
        Event::ScanStarted(s) => format!(
            "scan starts: {} {}, motor on; waiting for film",
            s.mode.res.name(),
            s.mode.film.name()
        ),
        Event::StripWaiting { index } if *index > 1 => {
            format!("waiting for strip {index}: feed it, or press Done")
        }
        Event::StripWaiting { .. } => return None,
        Event::StripScanned { index, stored, end } => format!(
            "strip {index} scanned: {stored} lines, {}; LEDs off, motor stopped",
            end_text(end)
        ),
        Event::Warm(w) => match w {
            WarmChange::Kept { idle } => format!(
                "roll done; scanner stays warm (LEDs lit, motor stopped, corrections kept) for up to {}",
                secs(*idle)
            ),
            WarmChange::HotStart { age } => format!(
                "hot start: no calibration needed (corrections {} old)",
                secs(*age)
            ),
            WarmChange::Ended { why, confirmed } => format!(
                "scanner cooled down ({why}): {}",
                if *confirmed { "LEDs off, confirmed" } else { "LEDS NOT CONFIRMED OFF" }
            ),
            WarmChange::Cold => "roll done; stop path ran: LEDs off (confirmed), motor stopped".into(),
        },
        Event::Note(n) if n.starts_with("end:") || n.starts_with("data:") => n.clone(),
        Event::Warning(w) => format!("warning: {w}"),
        _ => return None,
    })
}

/// Lines between two "scanning: N lines stored" entries.
pub const PROGRESS_EVERY: usize = 20_000;

/// [`describe`] plus what needs memory: "film detected" once per strip and a line count every
/// [`PROGRESS_EVERY`] stored lines (from the scan's progress reports).
#[derive(Debug, Default, Clone)]
pub struct Activity {
    film: bool,
    next: usize,
}

impl Activity {
    pub fn text(&mut self, e: &Event) -> Option<String> {
        match e {
            Event::ScanStarted(_) | Event::StripWaiting { .. } => {
                self.film = false;
                self.next = PROGRESS_EVERY;
            }
            Event::ScanProgress(s) => {
                if !self.film && let Film::Film { start } | Film::Ended { start, .. } = s.film {
                    self.film = true;
                    return Some(format!("film detected (line {start}); scanning"));
                }
                if self.next > 0 && s.stored >= self.next {
                    self.next = (s.stored / PROGRESS_EVERY + 1) * PROGRESS_EVERY;
                    return Some(format!("scanning: {} lines stored", s.stored));
                }
                return None;
            }
            _ => {}
        }
        describe(e)
    }
}

/// The local wall-clock time, `HH:MM:SS`.
pub fn now_text() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

/// `activity.txt` of one roll folder: one timestamped line per described event, written as it
/// happens (buffered, flushed at the end of the job).
pub struct Log {
    out: Out,
    act: Activity,
}

enum Out {
    File(BufWriter<File>),
    /// A packed roll's log, stored in the archive when the job ends ([`Log::into_text`]).
    Memory(Vec<u8>),
}

impl Write for Out {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        match self {
            Out::File(f) => f.write(b),
            Out::Memory(v) => v.write(b),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Out::File(f) => f.flush(),
            Out::Memory(_) => Ok(()),
        }
    }
}

impl Log {
    /// Create (or append to) `dir/activity.txt`.
    pub fn create(dir: &Path) -> std::io::Result<Log> {
        let f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(FILE))?;
        Self::start(Out::File(BufWriter::new(f)), dir)
    }

    /// A log kept in memory (a packed roll: `roll` is the archive's path).
    pub fn memory(roll: &Path) -> Log {
        Self::start(Out::Memory(Vec::new()), roll).expect("writing to memory")
    }

    fn start(mut out: Out, dir: &Path) -> std::io::Result<Log> {
        writeln!(
            out,
            "{}  activity log of {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            dir.display()
        )?;
        Ok(Log {
            out,
            act: Activity::default(),
        })
    }

    /// The text of a memory log (empty for a file log).
    pub fn into_text(self) -> String {
        match self.out {
            Out::Memory(v) => String::from_utf8_lossy(&v).into_owned(),
            Out::File(_) => String::new(),
        }
    }

    /// Log `e` if [`Activity::text`] has words for it.
    pub fn event(&mut self, e: &Event) {
        if let Some(t) = self.act.text(e) {
            self.line(&t);
        }
    }

    /// One timestamped line (write errors are ignored: the log never fails a scan).
    pub fn line(&mut self, text: &str) {
        let _ = writeln!(self.out, "{}  {text}", now_text());
    }

    pub fn flush(&mut self) {
        let _ = self.out.flush();
    }
}
