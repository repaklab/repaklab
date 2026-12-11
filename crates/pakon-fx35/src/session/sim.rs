//! A simulated Pakon F-135 Plus for the GUI/worker development, the tests of the job layer and
//! the `scan --simulate` of the CLI. Feature `sim` (off by default); it never talks to USB.
//!
//! The simulator is an implementation of the three transports ([`Channel`] for EP1,
//! [`DataChannel`] for EP6, [`eeprom::Bus`] for the control requests) behind one shared device
//! state ([`Sim`]). It is only reachable through [`Sim::open`] and `job::open_sim`; nothing
//! selects it for a real device.
//!
//! * **Allow-lists.** Every packet that arrives is checked against the union of the allow-lists
//!   of the sessions (fixed requests, the range-checked offset/gain/lamp builders, the
//!   reg-6 acknowledge only with the flags last read from that PIC, the guide-threshold step,
//!   the scan's motor/LED/window requests) and refused otherwise, with an error that says so:
//!   a simulated run that sends something unknown fails loudly. Addresses other than the Plus's
//!   PicL 0x40 / PicM 0x44 / FX2 0x10 are refused too (the simulator is an F-135 Plus).
//! * **Replies.** Acknowledges for writes and commands, STATUS 0, PIC interrupt registers 0
//!   (nothing pending, so no acknowledge is ever needed), DevInfo, FX2 version, a warm lamp
//!   (status 0x02 "stable", plus bit 4 whenever all three LED currents last written are zero,
//!   setpoint 40.0 degC, lamp 40.1, board 31.0), the guide-threshold step's EEPROM bytes
//!   (0xE6) and live guide readings (empty gate), an empty DX event buffer (or, after
//!   [`Sim::replay_dx`], the stored scan's [dx] replies at their lines).
//! * **EEPROM.** The four copies from a stored backup directory (`sectionA-primary.bin`, ...)
//!   at their EEPROM addresses; only the select and IN requests of `eeprom::read_all`.
//! * **EP 0x86.** Lines of 16-bit samples (R, G, B per pixel), the start-of-line marker (bit 0
//!   of the first sample, every other bit 0 clear), one blank sample first. Before the motor
//!   runs they are calibration lines from a sensor model (dark level from the AFE offset, light
//!   from LED current x on-time x PGA gain, per-pixel response of the stored scan); with the
//!   motor running they are open-gate lines (the same sensor model at the scan's on-times),
//!   then the stored strip's lines **verbatim** (a range of `strip.raw`), then open gate again.
//!   The sensor model is fitted to the stored scan (its `scan.toml` [corrections], its
//!   dark/bright tables), so the host's own corrections come out close to the stored scan's
//!   and the film start and end are found where the strip begins and ends.
//!
//! Not modelled (inferred, not measured): noise, temperature drift, lamp warm-up, the FPGA's
//! timing, EP6 throughput (lines come as fast as they are read), guide sensors seeing film.

use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use super::capture::{CHANNELS, DataChannel, TRANSFER_BYTES};
use super::darkcal::{self, OFFSET_RANGE};
use super::ledcal::{self, GAIN_START};
use super::mode::Mode;
use super::scan;
use super::{COMMAND, Channel, FX2, Model, Packet, READ, STATUS, WRITE, dxdiag, init, lamp};
use crate::eeprom;
use crate::roll;

/// Gate lines served before the strip (the film detector needs three to re-base its levels).
pub const LEAD_IN_LINES: usize = 60;
/// AFE offset: dark counts per offset step (the real slope is not measured; TLB's step rule
/// assumes about 37).
const OFFSET_SLOPE: f64 = 30.0;
/// The offset at which each channel's black level is the search target (300): the search
/// starts at +10 and settles within two or three passes.
const OFFSET_REF: [i32; CHANNELS] = [14, 13, 15];
/// Calibration black level at `OFFSET_REF` (TLB's target).
const BLACK_LEVEL: f64 = darkcal::TARGET as f64;
/// The ADC's ceiling (LSB is the line marker).
const ADC_MAX: f64 = 65534.0;

/// A failure of the simulated device. The text names the packet or file.
#[derive(Debug, Clone, thiserror::Error)]
#[error("simulator: {0}")]
pub struct SimError(pub String);

fn err<T>(s: impl Into<String>) -> Result<T, SimError> {
    Err(SimError(s.into()))
}

/// What the simulated scanner holds: a stored scan and a stored EEPROM backup.
#[derive(Debug, Clone)]
pub struct SimSource {
    /// A scan directory (`strip.raw`, `scan.toml`, `dark_*.u16`, `bright_*.u32`).
    pub scan_dir: PathBuf,
    /// A backup directory (`sectionA-primary.bin`, ...) as `eeprom-backup` writes it.
    pub eeprom_dir: PathBuf,
    /// First stored line served as film.
    pub first_line: usize,
    /// How many lines of the strip are served as film (`None`: to the end of `strip.raw`).
    pub lines: Option<usize>,
}

/// Development pacing (GUI screenshots of each scan phase, manual checks). Off by default: the
/// simulator then answers at once, as the tests expect. Pacing only adds sleeps; no reply, line
/// or packet check changes.
#[derive(Debug, Clone, Copy, Default)]
pub struct SimPace {
    /// Each session delay (`Channel::delay`) sleeps this fraction of its length (0 = none); one
    /// sleep is at most 2 s.
    pub delay_scale: f64,
    /// Open-gate lines served before the strip (`None`: [`LEAD_IN_LINES`]).
    pub lead_in: Option<usize>,
    /// Lines per second while the motor runs (`None`: as fast as they are read).
    pub lines_per_sec: Option<f64>,
    /// Cut strips: the stored strip is served on this many motor starts only (one per strip
    /// fed); later starts see an empty gate. `None`: on every start.
    pub strips: Option<usize>,
}

/// Everything the sensor model needs, fitted to the stored scan.
struct Sensor {
    mode: Mode,
    /// Scan pixels per line.
    p: usize,
    /// Dark level of each scan pixel at the reference offset, per channel.
    dark: [Vec<u16>; CHANNELS],
    /// Per-pixel light of the bright pass, relative to the brightest pixel (0..=1).
    shape: [Vec<f64>; CHANNELS],
    /// Light counts of the brightest pixel per unit of current x duty x PGA gain ratio.
    k: [f64; CHANNELS],
}

/// Hardware state written by the host.
#[derive(Default)]
struct Hw {
    offset: [i32; CHANNELS],
    gain: [u16; CHANNELS],
    enabled: bool,
    /// R, G, B.
    current: [u32; CHANNELS],
    /// R, G, B on-times and the period word.
    on: [u16; CHANNELS],
    period: u16,
    reg4: u16,
    reg5: u16,
    four_line: bool,
    acquire: bool,
    motor: bool,
    ee_addr: u8,
    levels: Option<[u8; 8]>,
}

struct Strip {
    file: BufReader<File>,
    first: usize,
    count: usize,
}

struct State {
    sensor: Sensor,
    hw: Hw,
    strip: Strip,
    eeprom: Vec<u8>,
    /// Reg-2 flags last read from each PIC (PicL, PicM): the only masks an acknowledge may use.
    irq: [u8; 2],
    resets: usize,
    transfer: usize,
    buf: VecDeque<u8>,
    lead: bool,
    scan_line: usize,
    src_left: usize,
    /// Motor starts (PicM 0xA0) so far.
    motor_starts: usize,
    next_reply: Vec<u8>,
    sent: Vec<Vec<u8>>,
    /// The scanner was "unplugged": every EP1 transfer fails from now on.
    unplugged: bool,
    pace: SimPace,
    scan_dir: PathBuf,
    /// DX replay ([`Sim::replay_dx`]): the stored scan's 0x90 replies, each with its line
    /// relative to the stored film start (TMR1 counts one per scan line, reset by the 0x91 at
    /// acquire on, so a reply's TMR1 minus the stored scan's film-start line).
    dx: VecDeque<(i64, Vec<u8>)>,
    /// The last 0x90 reply served (an empty queue answers with its TMR1 and no record).
    dx_last: Vec<u8>,
}

/// The simulated scanner. Cloning the handles (`channel`, `data`, `bus`) shares the state.
#[derive(Clone)]
pub struct Sim {
    state: Arc<Mutex<State>>,
}

/// AD9826 PGA gain for a code (the same law `ledcal` assumes).
fn pga(code: u16) -> f64 {
    6.0 / (1.0 + 5.0 * (63.0 - code as f64) / 63.0)
}

impl Sim {
    /// Open the stored scan and the EEPROM backup. Fails if the scan lacks a `scan.toml` with
    /// [mode] and [corrections], its correction tables or `strip.raw`.
    pub fn open(src: &SimSource) -> Result<Sim, SimError> {
        let meta = crate::meta::ScanMeta::read_dir(&src.scan_dir)
            .map_err(|e| SimError(format!("{}: no scan.toml: {e}", src.scan_dir.display())))?;
        let mode = meta.mode().map_err(SimError)?;
        let p = mode.res.pixels();
        let (tables, _) = roll::load_tables(&src.scan_dir, None, p)
            .map_err(|e| SimError(e.to_string()))?
            .ok_or_else(|| SimError(format!("{}: no correction tables", src.scan_dir.display())))?;
        let (gains, currents, duties) = meta
            .corrections()
            .ok_or_else(|| SimError("the scan file has no corrections (gains, currents, open-gate duties)".into()))?;
        let mut k = [0.0; CHANNELS];
        let mut shape: [Vec<f64>; CHANNELS] = Default::default();
        for c in 0..CHANNELS {
            let l: Vec<f64> = tables.bright[c]
                .iter()
                .map(|&b| if b == 0 { 0.0 } else { 64000.0 * 65536.0 / b as f64 })
                .collect();
            let max = l.iter().cloned().fold(0.0, f64::max);
            if max <= 0.0 {
                return err(format!("channel {c}: the bright table is empty"));
            }
            shape[c] = l.iter().map(|x| x / max).collect();
            let at_ref = currents[c] * duties[c] * pga(gains[c] as u16) / pga(GAIN_START as u16);
            k[c] = max / at_ref;
        }
        let line_bytes = p * CHANNELS * 2;
        let strip_path = src.scan_dir.join("strip.raw");
        let f = File::open(&strip_path).map_err(|e| SimError(format!("{}: {e}", strip_path.display())))?;
        let total = f.metadata().map_err(|e| SimError(e.to_string()))?.len() as usize / line_bytes;
        if src.first_line >= total {
            return err(format!("strip.raw has {total} lines, first line {} is past the end", src.first_line));
        }
        let count = src.lines.unwrap_or(total).min(total - src.first_line);
        let mut ee = vec![0xFFu8; 0x1000];
        for c in eeprom::COPIES {
            let p = src.eeprom_dir.join(c.file);
            if let Ok(b) = std::fs::read(&p) {
                let o = c.offset as usize;
                let n = b.len().min(ee.len() - o);
                ee[o..o + n].copy_from_slice(&b[..n]);
            }
        }
        let sensor = Sensor {
            mode,
            p,
            dark: tables.dark,
            shape,
            k,
        };
        let state = State {
            sensor,
            hw: Hw {
                gain: [GAIN_START as u16; CHANNELS],
                period: 2455,
                ..Hw::default()
            },
            strip: Strip {
                file: BufReader::new(f),
                first: src.first_line,
                count,
            },
            eeprom: ee,
            irq: [0; 2],
            resets: 0,
            transfer: 0,
            buf: VecDeque::new(),
            lead: true,
            scan_line: 0,
            src_left: 0,
            motor_starts: 0,
            next_reply: Vec::new(),
            sent: Vec::new(),
            unplugged: false,
            pace: SimPace::default(),
            scan_dir: src.scan_dir.clone(),
            dx: VecDeque::new(),
            dx_last: Vec::new(),
        };
        Ok(Sim {
            state: Arc::new(Mutex::new(state)),
        })
    }

    /// The mode the stored scan was made in (a scan of another mode is refused at the first
    /// line it reads).
    pub fn mode(&self) -> Mode {
        self.lock().sensor.mode
    }
    /// Lines of the stored strip served as film.
    pub fn strip_lines(&self) -> usize {
        self.lock().strip.count
    }
    /// Every packet accepted so far, in order (EP1 OUT bytes).
    pub fn sent(&self) -> Vec<Vec<u8>> {
        self.lock().sent.clone()
    }
    /// The LED currents last written (R, G, B).
    pub fn currents(&self) -> [u32; CHANNELS] {
        self.lock().hw.current
    }
    /// The LED enable (PicL 0x80) and the motor (PicM 0xA0 .. 0xA2) as last written.
    pub fn lamp_and_motor(&self) -> (bool, bool) {
        let s = self.lock();
        (s.hw.enabled, s.hw.motor)
    }
    /// Make every later EP1 transfer fail, as if the cable was pulled (for tests of the
    /// worker's poll-error handling).
    pub fn unplug(&self) {
        self.lock().unplugged = true;
    }
    /// Slow the simulator down to real-looking timing (development only, [`SimPace`]).
    pub fn set_pace(&self, pace: SimPace) {
        self.lock().pace = pace;
    }
    /// Development (live DX display): replay the stored scan's DX replies (scan.toml [dx])
    /// during the scan, read only. Each stored 0x90 reply is served, bytes unchanged and in
    /// order, once the simulated scan reaches its line (TMR1 minus the stored film start, scan.toml
    /// [scan] film_start_line, placed at the same distance from the served strip's start;
    /// approximate, by line). While a reply is due, PicL reg 2 reads interrupt pending with flag
    /// 0x20 (the PIC's queue flag), so the session drains the queue as on hardware. Returns the
    /// replies loaded (0 without [dx] replies). Off unless called: the tests' packet sequences
    /// stay as they are.
    pub fn replay_dx(&self) -> Result<usize, SimError> {
        let mut st = self.lock();
        let dir = st.scan_dir.clone();
        let Ok(meta) = crate::meta::ScanMeta::read_dir(&dir) else { return Ok(0) };
        let replies = match meta.dx_replies() {
            Some(r) => r.map_err(SimError)?,
            None => return Ok(0),
        };
        let film_start = meta.film_start().unwrap_or(0) as i64;
        let (mut wraps, mut last) = (0i64, 0u16);
        st.dx.clear();
        for d in replies {
            if d.len() < 3 {
                continue;
            }
            let now = u16::from_be_bytes([d[0], d[1]]);
            if now < last {
                wraps += 1;
            }
            last = now;
            st.dx.push_back(((wraps << 16 | now as i64) - film_start, d));
        }
        Ok(st.dx.len())
    }

    /// A hand-made stored Base-16 colour-negative scan in `dir` for tests and development:
    /// flat tables (dark 288, light 60000), `n` film lines whose samples count the line number,
    /// and a scan.toml with the [mode] and [corrections] [`Sim::open`] reads.
    pub fn write_flat_scan(dir: &std::path::Path, n: usize) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let px = 2000;
        for c in ["r", "g", "b"] {
            std::fs::write(dir.join(format!("dark_{c}.u16")), 288u16.to_le_bytes().repeat(px))?;
            let bright = (64000.0f64 * 65536.0 / 60000.0) as u32;
            std::fs::write(dir.join(format!("bright_{c}.u32")), bright.to_le_bytes().repeat(px))?;
        }
        let mut raw = Vec::with_capacity(n * px * CHANNELS * 2);
        for j in 0..n {
            for s in 0..px * CHANNELS {
                let x = (20000 + 2 * (j % 100) as u16 + 2 * (s % 3) as u16) & !1;
                raw.extend((if s == 0 { x | 1 } else { x }).to_le_bytes());
            }
        }
        std::fs::write(dir.join("strip.raw"), raw)?;
        let mut doc = crate::meta::ScanDoc::new();
        doc.mode = Some(crate::meta::ModeT::of(Mode::default(), false));
        doc.corrections = Some(crate::meta::Corrections {
            offsets: vec![47, 44, 46],
            gains: vec![21, 13, 13],
            currents: vec![4, 7, 5],
            open_gate_duties: vec![0.70945, 0.38105, 0.16150],
            converged: true,
            ..Default::default()
        });
        std::fs::write(dir.join(crate::meta::SCAN_FILE), doc.to_toml())
    }

    pub(crate) fn channel(&self) -> SimChannel {
        SimChannel(self.clone())
    }
    pub(crate) fn data(&self) -> SimData {
        SimData(self.clone(), 0)
    }
    pub(crate) fn bus(&self) -> SimBus {
        SimBus(self.clone())
    }
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The fixed packets of every session (stages 1-6, the scan's motor/LED requests).
fn fixed() -> &'static HashSet<Vec<u8>> {
    static SET: OnceLock<HashSet<Vec<u8>>> = OnceLock::new();
    SET.get_or_init(|| {
        let mut s: HashSet<Vec<u8>> = darkcal::allowed().map(|r| r.packet.bytes().to_vec()).collect();
        let m = Model::Plus;
        s.insert(scan::motor_run_request(m).packet.bytes().to_vec());
        for v in [scan::LED_READY, scan::LED_SCAN, scan::LED_SCANNING, scan::LED_STOPPED, scan::LED_ERROR] {
            s.insert(scan::led_request(m, v).packet.bytes().to_vec());
        }
        s.insert(dxdiag::ee_fetch(m.pic_l()).packet.bytes().to_vec());
        s.insert(dxdiag::live(m.pic_l()).packet.bytes().to_vec());
        s
    })
}

/// Whether `b` is a packet some session of ours sends (the union of the allow-lists), for the
/// Plus. `irq` is what reg 2 of each PIC last read.
fn check_allowed(b: &[u8], irq: [u8; 2]) -> Result<(), String> {
    let m = Model::Plus;
    if b.len() < 3 || b[1] as usize + 2 != b.len() {
        return Err("malformed packet".into());
    }
    if ![FX2, m.pic_l(), m.pic_m()].contains(&b[2]) {
        return Err(format!("address {:#04x} is not the F-135 Plus the simulator emulates", b[2]));
    }
    if fixed().contains(b) || (b[0] == STATUS && b.len() == 3) {
        return Ok(());
    }
    if b[0] == WRITE && (6..=5 + 12).contains(&b.len()) && b[3] as usize == b.len() - 5 {
        let p = Packet::write(b[2], b[4], &b[5..]);
        let (l, pm) = (m.pic_l(), m.pic_m());
        // reg-6 acknowledge: only the flags just read from that PIC
        if b[4] == 0x06 && b.len() == 7 {
            let read = if b[2] == l { irq[0] } else { irq[1] };
            let ok = init::ack_request(m, b[2], read, b[6]).is_some_and(|r| r.packet.bytes() == b);
            return if ok {
                Ok(())
            } else {
                Err("interrupt acknowledge of flags that were not read".into())
            };
        }
        if darkcal::is_offset_packet(m, &p)
            || ledcal::is_gain_packet(m, &p)
            || ledcal::is_lamp_packet(m, &p)
        {
            return Ok(());
        }
        let v = |i: usize| b.get(i).map(|_| u16::from_le_bytes([b[i], b[i + 1]]));
        // scan: motor speed, window first pixel, front-panel LED (the LED values are fixed above)
        if b[2] == pm && b[4] == 0xA5 && b.len() == 7 && scan::SPEED_RANGE.contains(&(v(5).unwrap() as u32)) {
            return Ok(());
        }
        // the calibration/scan window of a run-time entry: first pixel 6 or O, last pixel H + O,
        // integration of the entry
        if b[2] == pm && b[4] == 0x82 && b.len() == 8 {
            let x = v(6).unwrap();
            let ok = match b[5] {
                4 => x == darkcal::CAL_FIRST_PIXEL || OFFSET_RANGE.contains(&x),
                5 => OFFSET_RANGE.contains(&x.wrapping_sub(2000)),
                6 => x == lamp::INTEGRATION || darkcal::CAL_INTEGRATION.contains(&x),
                _ => false,
            };
            if ok {
                return Ok(());
            }
        }
        // guide-threshold step: EEPROM select and the RAM-only threshold write
        if b[2] == l && b[4] == 0x0B && b.len() == 6 && dxdiag::TABLE.contains(&b[5]) {
            return Ok(());
        }
        if b[2] == l && b[4] == 0x95 && b.len() == 13 {
            return Ok(());
        }
        // the scan's DX session start: only the captured words (the stop 0x92 is never allowed)
        if b[2] == l
            && b[4] == 0x91
            && super::mode::Resolution::ALL
                .iter()
                .filter_map(|r| scan::dx_word(*r))
                .any(|w| scan::dx_start_request(m, w).packet.bytes() == b)
        {
            return Ok(());
        }
    }
    Err("not in any allow-list".into())
}

/// Sensor line for the current hardware state: `n` pixels, the first `first` of them outside
/// the image (black reference), the rest scan pixels 0.. .
fn synth_line(st: &State, n: usize, first: usize) -> Vec<u16> {
    let (s, hw) = (&st.sensor, &st.hw);
    let mut v = Vec::with_capacity(n * CHANNELS);
    let on = |c: usize| hw.on[c] as f64 / hw.period.max(1) as f64;
    let light = |c: usize| {
        if hw.enabled {
            s.k[c] * hw.current[c] as f64 * on(c) * pga(hw.gain[c]) / pga(GAIN_START as u16)
        } else {
            0.0
        }
    };
    let amp: [f64; CHANNELS] = std::array::from_fn(light);
    for i in 0..n {
        for c in 0..CHANNELS {
            let adj = OFFSET_SLOPE * (hw.offset[c] - OFFSET_REF[c]) as f64;
            let (dark, l) = if i < first {
                (BLACK_LEVEL + adj, 0.0)
            } else {
                let q = (i - first).min(s.p - 1);
                (s.dark[c][q] as f64 + adj, amp[c] * s.shape[c][q])
            };
            let x = (dark.max(0.0) + l).min(ADC_MAX) as u16;
            v.push(x & !1);
        }
    }
    v[0] |= 1;
    v
}

impl State {
    /// Pixels per line and pixels before the image, from the FPGA window (reg 4 first pixel,
    /// reg 5 last; four-line mode keeps 3 of 4; the image is H = 2000 pixels ending at reg 5).
    fn window(&self) -> (usize, usize) {
        let h = &self.hw;
        let (a, z) = (h.reg4 as usize, h.reg5 as usize);
        let scale = |x: usize| if h.four_line { x * 3 / 4 } else { x };
        let n = scale(z.saturating_sub(a));
        let image = z.saturating_sub(2000);
        (n, scale(image.saturating_sub(a)))
    }

    /// The next replayed DX reply is due: the motor runs and the served lines have reached its
    /// place (the strip is served after the lead-in, from its `first` line on).
    fn dx_due(&self) -> bool {
        let Some((rel, _)) = self.dx.front() else {
            return false;
        };
        let lead = self.pace.lead_in.unwrap_or(LEAD_IN_LINES) as i64;
        self.hw.motor && self.scan_line as i64 >= lead + rel - self.strip.first as i64
    }

    fn reset_stream(&mut self) {
        self.buf.clear();
        self.lead = true;
    }

    fn next_line(&mut self) -> Result<Vec<u8>, SimError> {
        let (n, first) = self.window();
        if n == 0 {
            return err("EP 0x86 read with an empty FPGA window (regs 4/5 never written)");
        }
        if self.hw.motor {
            if n != self.sensor.p {
                return err(format!(
                    "the stored scan is {} ({} px per line), the host scans {n} px per line",
                    self.sensor.mode.res.name(),
                    self.sensor.p
                ));
            }
            let j = self.scan_line;
            self.scan_line += 1;
            if j >= self.pace.lead_in.unwrap_or(LEAD_IN_LINES) && self.src_left > 0 {
                self.src_left -= 1;
                let mut b = vec![0u8; n * CHANNELS * 2];
                self.strip
                    .file
                    .read_exact(&mut b)
                    .map_err(|e| SimError(format!("strip.raw: {e}")))?;
                return Ok(b);
            }
        }
        let l = synth_line(self, n, first);
        Ok(l.iter().flat_map(|x| x.to_le_bytes()).collect())
    }
}

/// EP1 of the simulated scanner.
pub(crate) struct SimChannel(Sim);

impl Channel for SimChannel {
    type Error = SimError;

    fn send(&mut self, p: &Packet) -> Result<(), SimError> {
        let b = p.bytes().to_vec();
        let mut st = self.0.lock();
        if st.unplugged {
            return err("device unplugged");
        }
        check_allowed(&b, st.irq)
            .map_err(|why| SimError(format!("refused packet {}: {why}", super::hex(&b))))?;
        st.next_reply = reply(&mut st, &b)?;
        st.sent.push(b);
        Ok(())
    }

    fn receive(&mut self) -> Result<Vec<u8>, SimError> {
        let r = std::mem::take(&mut self.0.lock().next_reply);
        if r.is_empty() {
            return err("receive with no reply pending");
        }
        Ok(r)
    }

    fn delay(&mut self, ms: u64) {
        let scale = self.0.lock().pace.delay_scale;
        if scale > 0.0 {
            std::thread::sleep(Duration::from_secs_f64((ms as f64 * scale / 1000.0).min(2.0)));
        }
    }
}

/// Apply a write or command, then build the reply to `b`.
fn reply(st: &mut State, b: &[u8]) -> Result<Vec<u8>, SimError> {
    let (kind, a) = (b[0], b[2]);
    let m = Model::Plus;
    match kind {
        WRITE | COMMAND => {
            apply(st, b);
            Ok(vec![7, 2, a, 0])
        }
        // FX2 STATUS bit 7: a PIC interrupt is pending (only the DX replay raises one)
        STATUS if a == FX2 && st.dx_due() => Ok(vec![3, 2, a, 0x80]),
        STATUS => Ok(vec![3, 2, a, 0]),
        READ => {
            let n = b[3] as usize;
            let mut d = vec![0u8; n];
            let mut header = 0x08u8;
            match (a, b[4]) {
                (0x40, 0x02) if n == 1 && st.dx_due() => {
                    // DX replay: the queue flag, interrupt pending
                    d[0] = 0x20;
                    header |= 0x80;
                    st.irq[0] = d[0];
                }
                (0x40, 0x07) if n == 12 => d.copy_from_slice(b"\x0F\x0A\x05\x00\x0012345\x00\x00"),
                (0x40, 0x07) if n == 1 => d[0] = guide_eeprom(st.hw.ee_addr),
                (0x44, 0x07) if n == 12 => d.copy_from_slice(b"\x10\x06\x05\x00\x0012345\x00\x00"),
                (FX2, 0x03) if n == 2 => d.copy_from_slice(&[0x0F, 0x03]),
                (0x40, 0x02) | (0x44, 0x02) if n == 1 => {
                    // nothing ever pending; remember what was read for the acknowledge check
                    st.irq[(a == m.pic_m()) as usize] = 0;
                }
                (0x40, 0x83) if n == 1 => {
                    let zero = st.hw.current == [0; CHANNELS];
                    d[0] = lamp::LAMP_STATUS_STABLE | if zero { lamp::LAMP_STATUS_CURRENTS_ZERO } else { 0 };
                }
                (0x40, 0x84) if n == 2 => d.copy_from_slice(&0x0280u16.to_le_bytes()),
                (0x40, 0x88) if n == 4 => d.copy_from_slice(&[0x82, 0x02, 0xEE, 0x01]),
                (0x40, 0x90) => {
                    if st.dx_due() {
                        let (_, r) = st.dx.pop_front().expect("due");
                        st.dx_last = r;
                        let k = n.min(st.dx_last.len());
                        d[..k].copy_from_slice(&st.dx_last[..k]);
                    } else if st.dx_last.len() >= 3 {
                        // nothing new: the last TMR1, no record (type nibbles 0)
                        let k = n.min(st.dx_last.len());
                        d[..k].copy_from_slice(&st.dx_last[..k]);
                        for s in 0..5 {
                            if let Some(t) = d.get_mut(3 + 5 * s) {
                                *t &= 0xF0;
                            }
                        }
                    }
                }
                (0x40, 0x93) if n == 4 => d.copy_from_slice(&[164, 140, 174, 141]),
                _ => return err(format!("no model for the read {}", super::hex(b))),
            }
            let mut v = vec![1, n as u8 + 2, a, header];
            v.extend(d);
            Ok(v)
        }
        _ => err("unknown packet kind"),
    }
}


/// The data-EEPROM byte the guide-threshold step reads (levels all 0xE6, as the bench unit).
fn guide_eeprom(_addr: u8) -> u8 {
    0xE6
}

/// The state changes of a write or command (the packet was allow-listed).
fn apply(st: &mut State, b: &[u8]) {
    let hw = &mut st.hw;
    let w = |i: usize| u16::from_le_bytes([b[5 + 2 * i], b[6 + 2 * i]]);
    match (b[0], b[2], b[4]) {
        (WRITE, 0x40, 0x80) => hw.enabled = b[5] & 1 != 0,
        (WRITE, 0x40, 0x81) if b.len() == 10 => hw.current = [b[7], b[9], b[5]].map(u32::from),
        (WRITE, 0x40, 0x82) if b.len() == 17 => {
            hw.on = [w(2), w(4), w(0)];
            hw.period = w(5);
        }
        (WRITE, 0x40, 0x89) => hw.four_line = b[5] & 1 != 0,
        (WRITE, 0x40, 0x0B) => hw.ee_addr = b[5],
        (WRITE, 0x40, 0x95) => hw.levels = b[5..13].try_into().ok(),
        (WRITE, 0x44, 0x84) if b.len() == 8 => {
            let v = u16::from_le_bytes([b[6], b[7]]);
            match b[5] {
                2..=4 => hw.gain[(b[5] - 2) as usize] = v,
                5..=7 => {
                    let m = (v & 0xFF) as i32;
                    hw.offset[(b[5] - 5) as usize] = if v & 0x100 != 0 { -m } else { m };
                }
                _ => {}
            }
        }
        (WRITE, 0x44, 0x82) if b.len() == 8 => {
            let v = u16::from_le_bytes([b[6], b[7]]);
            match b[5] {
                0 => hw.acquire = v & 1 != 0,
                4 => hw.reg4 = v,
                5 => hw.reg5 = v,
                _ => {}
            }
        }
        (COMMAND, 0x44, 0xA0) => {
            hw.motor = true;
            st.scan_line = 0;
            st.motor_starts += 1;
            st.src_left = if st.pace.strips.is_some_and(|n| st.motor_starts > n) {
                0
            } else {
                st.strip.count
            };
            let off = (st.strip.first * st.sensor.p * CHANNELS * 2) as u64;
            // A failed seek shows up as a failed read of the first strip line.
            let _ = st.strip.file.seek(SeekFrom::Start(off));
            st.reset_stream();
        }
        (COMMAND, 0x44, 0xA2) => {
            hw.motor = false;
            st.reset_stream();
        }
        (WRITE, 0x10, 0x84) if b[5] == 2 => {
            st.resets += 1;
            st.reset_stream();
        }
        _ => {}
    }
}

/// EP 0x86 of the simulated scanner.
pub(crate) struct SimData(Sim, usize);

impl DataChannel for SimData {
    type Error = SimError;

    fn start(&mut self, len: usize, _depth: usize) -> Result<(), SimError> {
        if len == 0 || len % 512 != 0 {
            return err(format!("transfer length {len} is not a multiple of 512"));
        }
        self.1 = len;
        Ok(())
    }

    fn next(&mut self, _timeout: Duration) -> Result<Option<Vec<u8>>, SimError> {
        let len = if self.1 == 0 { TRANSFER_BYTES } else { self.1 };
        let mut st = self.0.lock();
        if !st.hw.acquire {
            return Ok(None);
        }
        while st.buf.len() < len {
            if st.lead {
                st.lead = false;
                st.buf.extend([0u8, 0]);
            }
            let l = st.next_line()?;
            st.buf.extend(l);
        }
        st.transfer += 1;
        let out: Vec<u8> = st.buf.drain(..len).collect();
        let pause = match st.pace.lines_per_sec {
            Some(lps) if lps > 0.0 && st.hw.motor => {
                let line_bytes = (st.sensor.p * CHANNELS * 2) as f64;
                Some(Duration::from_secs_f64((len as f64 / line_bytes / lps).min(2.0)))
            }
            _ => None,
        };
        drop(st);
        if let Some(d) = pause {
            std::thread::sleep(d);
        }
        Ok(Some(out))
    }

    fn stop(&mut self) -> Result<(), SimError> {
        Ok(())
    }
}

/// The control-request side (EEPROM reads) of the simulated scanner.
pub(crate) struct SimBus(Sim);

impl eeprom::Bus for SimBus {
    type Error = SimError;

    fn select(&mut self, request: u8, value: u16, index: u16) -> Result<(), SimError> {
        if (request, value, index) != (eeprom::REQ_SELECT, eeprom::SELECT_VALUE, eeprom::WINDEX) {
            return err(format!("refused control request {request:#04x} {value:#06x} {index:#06x}"));
        }
        Ok(())
    }

    fn read(&mut self, request: u8, value: u16, index: u16, len: u16) -> Result<Vec<u8>, SimError> {
        if (request, index) != (eeprom::REQ_READ, eeprom::WINDEX) {
            return err(format!("refused control request {request:#04x} {value:#06x} {index:#06x}"));
        }
        let st = self.0.lock();
        let a = value as usize;
        match st.eeprom.get(a..a + len as usize) {
            Some(s) => Ok(s.to_vec()),
            None => err(format!("EEPROM read {a:#06x}+{len} is outside the 4 KiB image")),
        }
    }
}

#[cfg(test)]
mod tests;
