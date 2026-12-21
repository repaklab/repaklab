//! Read-only probe of a loaded scanner (0F05:F135, Pakon7 running) over its command channel.
//!
//! The command channel is the "PPB" protocol (docs/re/host-stack.md §3): one short packet on
//! bulk EP 0x01 OUT, one reply packet on bulk EP 0x81 IN. TLB.dll does exactly that through the
//! kernel driver's `PPB_TRANSACT` ioctl. The design, the byte-level citations and the reasons
//! each request is read-only are in docs/design/session.md.
//!
//! Safety by construction: a [`Packet`] can only be one of the fixed entries of this module's
//! request tables (its fields are private and it has no public constructor), and the [`Channel`]
//! trait can only send a `Packet`. The probe's table holds only READ (type 1), STATUS (type 3)
//! and the presence ping (type 4, command 0x00 to PicM's application address). The child
//! modules are the only other places that can build a `Packet`: the stage-2 writes in [`init`],
//! the stage-3 lamp set-up and poll loop in [`lamp`], the stage-4 dark read (FPGA acquire, AFE
//! dark gains/offsets, EP6 data) in [`capture`], the stage-5 dark calibration (offset search,
//! fixed-pattern dark table) in [`darkcal`], the stage-6 LED calibration (PicL 0x80/0x81/0x82
//! with range-checked currents and on-times, AFE gains) in [`ledcal`], the stage-7 scan (motor,
//! scan window, DX start) in [`scan`], the film-guide sensor reads and RAM thresholds in
//! [`dxdiag`], and the film transport outside a scan in [`advance`]. No table has a packet to a
//! PIC bootloader address.

pub mod advance;
pub mod capture;
pub mod darkcal;
pub mod dx;
pub mod dxdiag;
pub mod dxraw;
pub mod init;
pub mod lamp;
pub mod ledcal;
pub mod mode;
pub mod scan;
#[cfg(feature = "sim")]
pub mod sim;
#[cfg(test)]
pub(crate) mod replay;

use std::fmt;
use std::time::Duration;

/// Command OUT endpoint (pipe 0 of interface 0).
pub const EP_OUT: u8 = 0x01;
/// Command IN endpoint (pipe 1 of interface 0).
pub const EP_IN: u8 = 0x81;
/// TLB waits 2000 ms for each transaction (`bDrvPacketExecuteNL` 10008530).
pub const TIMEOUT: Duration = Duration::from_millis(2000);
/// Largest reply TLB accepts (its output buffer is 0x40 bytes).
pub const REPLY_MAX: usize = 0x40;

/// Node address of the FX2 itself.
pub const FX2: u8 = 0x10;

const READ: u8 = 1;
const WRITE: u8 = 2;
const STATUS: u8 = 3;
const COMMAND: u8 = 4;
/// Reply type of an FX2 "host" ack/nak.
pub const HOST_ACK: u8 = 7;

/// Most data bytes any allow-listed WRITE carries (PicL 0x82 lamp timings: six words).
const WRITE_MAX: usize = 12;

/// One request packet as it goes on the wire (`pkt[1] + 2` bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet {
    bytes: [u8; 5 + WRITE_MAX],
}

impl Packet {
    const fn head(kind: u8, len: u8, addr: u8, b3: u8, cmd: u8) -> Packet {
        let mut bytes = [0u8; 5 + WRITE_MAX];
        bytes[0] = kind;
        bytes[1] = len;
        bytes[2] = addr;
        bytes[3] = b3;
        bytes[4] = cmd;
        Packet { bytes }
    }
    /// READ `01 03 addr count cmd`.
    const fn read(addr: u8, count: u8, cmd: u8) -> Packet {
        Packet::head(READ, 3, addr, count, cmd)
    }
    /// STATUS `03 01 addr`.
    const fn status(addr: u8) -> Packet {
        Packet::head(STATUS, 1, addr, 0, 0)
    }
    /// COMMAND `04 03 addr 00 cmd`.
    const fn command(addr: u8, cmd: u8) -> Packet {
        Packet::head(COMMAND, 3, addr, 0, cmd)
    }
    /// WRITE `02 (n+3) addr n cmd data[n]`, as `bDrvWritePacketNL` 100095a0 sets `pkt[1]`.
    const fn write(addr: u8, cmd: u8, data: &[u8]) -> Packet {
        assert!(!data.is_empty() && data.len() <= WRITE_MAX);
        let n = data.len() as u8;
        let mut bytes = Packet::head(WRITE, n + 3, addr, n, cmd).bytes;
        let mut i = 0;
        while i < data.len() {
            bytes[5 + i] = data[i];
            i += 1;
        }
        Packet { bytes }
    }
    /// Command byte of a READ, WRITE or COMMAND (byte 4); 0 for a STATUS.
    pub fn cmd(&self) -> u8 {
        self.bytes[4]
    }
    /// The bytes to send.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..self.bytes[1] as usize + 2]
    }
    pub fn kind(&self) -> u8 {
        self.bytes[0]
    }
    pub fn addr(&self) -> u8 {
        self.bytes[2]
    }
    /// Data bytes a READ asks for (0 for the other kinds).
    pub fn count(&self) -> usize {
        if self.kind() == READ {
            self.bytes[3] as usize
        } else {
            0
        }
    }
}

impl fmt::Display for Packet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", hex(self.bytes()))
    }
}

/// Bytes as `"09 9C 02 ..."` (upper-case hex, space separated): packets in logs, DX replies in
/// scan.toml ([`crate::meta::parse_hex_bytes`] reads them back).
pub fn hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// How an answer is interpreted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decode {
    /// FX2 host status byte (type 3 to 0x10).
    HostStatus,
    /// FX2 firmware version word (READ 0x03, 2 bytes).
    Fx2Version,
    /// Presence ping: type-7 code 0 = present, 1 = no I2C ACK.
    Ping,
    /// PIC status byte (raw one-byte I2C read).
    PicStatus,
    /// PIC register 2, interrupt status.
    InterruptStatus,
    /// PicL 0x83 lamp status.
    LampStatus,
    /// PicL 0x84 temperature setpoint, LE u16 in 1/16 degC.
    Setpoint,
    /// PicL 0x88 temperatures, two LE u16 in 1/16 degC.
    Temperatures,
    /// WRITE or COMMAND: only the FX2 host ack `07 02 addr 00` is accepted.
    Ack,
    /// PIC DevInfo block (READ cmd 0x07 after WRITE 0x03 = 1), 12 bytes.
    DevInfo,
    /// PicL 0x90 DX event buffer, 30 bytes (read to drain the queue, shown raw).
    DxEvents,
    /// Data bytes shown as they are (diagnostic reads).
    Raw,
}

/// One allow-listed request.
#[derive(Debug, Clone, Copy)]
pub struct Request {
    pub name: &'static str,
    pub packet: Packet,
    /// TLB.dll function and address it comes from.
    pub source: &'static str,
    pub decode: Decode,
}

/// PIC addresses of one model (host-stack §3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Model {
    /// F-135 Plus: PicL 0x40, PicM 0x44.
    Plus,
    /// F-135: PicL 0x20, PicM 0x24.
    F135,
}

impl Model {
    pub const ALL: [Model; 2] = [Model::Plus, Model::F135];
    /// The model's row in the per-model tables: 0 for the Plus, 1 for the F-135.
    pub(crate) const fn index(self) -> usize {
        match self {
            Model::Plus => 0,
            Model::F135 => 1,
        }
    }
    /// The model whose PicL sits at address `l` (0x40: Plus, anything else: F-135).
    pub(crate) const fn of_pic_l(l: u8) -> Model {
        if l == 0x40 { Model::Plus } else { Model::F135 }
    }
    pub fn pic_l(self) -> u8 {
        [0x40, 0x20][self.index()]
    }
    pub fn pic_m(self) -> u8 {
        [0x44, 0x24][self.index()]
    }
}

impl fmt::Display for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Model::Plus => "F-135 Plus (PicL 0x40, PicM 0x44)",
            Model::F135 => "F-135 (PicL 0x20, PicM 0x24)",
        })
    }
}

/// FX2 host status read, `bDrvGetPpbHostStatusByte`.
pub static FX2_STATUS: Request = Request {
    name: "FX2 host status",
    packet: Packet::status(FX2),
    source: "CiCmdComm::bDrvGetPpbHostStatusByte 10008d70 (poll thread uiDriverPollPPB 1002eb70)",
    decode: Decode::HostStatus,
};

pub(crate) const FX2_VERSION_REQ: Request = Request {
    name: "FX2 firmware version",
    packet: Packet::read(FX2, 2, 0x03),
    source: "CiCmdComm::bDrvGetRegisterWord 1000a0c0, called by CiCmdComm::bInit2 1000b100",
    decode: Decode::Fx2Version,
};

/// FX2 firmware version, `bDrvGetRegisterWord(0x10, 3)` from `bInit2`.
pub static FX2_VERSION: Request = FX2_VERSION_REQ;

/// Our own FX2 firmware's diagnostic block (docs/design/firmware.md I1, §16.1): 7 bytes, I2C NAK /
/// timeout / checksum counts, GPIF re-triggers, EP6-full events, EP1 framing errors, PA2's boot
/// level (HW-2 and later). A read of FX2 RAM; for our firmware only (`probe --fx2-only --diag`),
/// never sent to Pakon7.
pub static FX2_DIAG: Request = Request {
    name: "FX2 diagnostics (our firmware)",
    packet: Packet::read(FX2, 7, 0xC2),
    source: "ours: docs/design/firmware.md I1 (op 0xC2)",
    decode: Decode::Raw,
};

pub(super) const fn ping(m: u8) -> Request {
    Request {
        name: "PicM presence (command 0x00)",
        packet: Packet::command(m, 0x00),
        source: "CiCmdComm::bDrvFindPicController 10008ba0 via bDrvFindPicControllers 1000afd0",
        decode: Decode::Ping,
    }
}

/// PicM presence pings, Plus address first (bootloader addresses 0x46/0x26 deliberately absent).
pub static PING_PICM: [Request; 2] = [ping(0x44), ping(0x24)];

/// PicM 0xEF (motor state) is not here: TLB reads it only in the motor self-test after its init
/// writes, and on hardware before init it answers with busy + command error (status 0x29).
const fn pic_reads(l: u8, m: u8) -> [Request; 7] {
    [
        Request {
            name: "PicM status byte",
            packet: Packet::status(m),
            source: "CiCmdComm::bDrvGetPpbDeviceReadyNL 100092f0",
            decode: Decode::PicStatus,
        },
        Request {
            name: "PicL status byte",
            packet: Packet::status(l),
            source: "CiCmdComm::bDrvGetPpbDeviceReadyNL 100092f0",
            decode: Decode::PicStatus,
        },
        Request {
            name: "PicM interrupt status (reg 2)",
            packet: Packet::read(m, 1, 0x02),
            source: "CiCmdComm::bDrvGetPpbInterruptStatus 1000bdd0 (bDrvGetRegisterByte 10009700)",
            decode: Decode::InterruptStatus,
        },
        Request {
            name: "PicL interrupt status (reg 2)",
            packet: Packet::read(l, 1, 0x02),
            source: "CiCmdComm::bDrvGetPpbInterruptStatus 1000bdd0 (bDrvGetRegisterByte 10009700)",
            decode: Decode::InterruptStatus,
        },
        Request {
            name: "PicL lamp status (0x83)",
            packet: Packet::read(l, 1, 0x83),
            source: "CiCmdComm::bDrvGetHardwareStatusLamp 1000b890",
            decode: Decode::LampStatus,
        },
        Request {
            name: "PicL temperature setpoint (0x84)",
            packet: Packet::read(l, 2, 0x84),
            source: "CiCmdComm::bDrvGetHardwareStatusLamp 1000b890 (bDrvGetRegisterWord)",
            decode: Decode::Setpoint,
        },
        Request {
            name: "PicL temperatures (0x88)",
            packet: Packet::read(l, 4, 0x88),
            source: "CiCmdComm::bDrvGetHardwareStatusLamp 1000b890 (bDrvGetByteArray)",
            decode: Decode::Temperatures,
        },
    ]
}

/// The PIC reads, per model, in probe order.
pub static PIC_READS: [[Request; 7]; 2] = [pic_reads(0x40, 0x44), pic_reads(0x20, 0x24)];

/// Every packet the probe can send.
pub fn allowed() -> impl Iterator<Item = &'static Request> {
    [&FX2_STATUS, &FX2_VERSION, &FX2_DIAG]
        .into_iter()
        .chain(PING_PICM.iter())
        .chain(PIC_READS.iter().flatten())
}

/// Probe order for one model, as printed by the dry run (the executor stops early on errors and
/// pings 0x24 only if 0x44 does not answer).
pub fn plan(model: Model) -> Vec<&'static Request> {
    let mut v = vec![&FX2_STATUS, &FX2_VERSION];
    if model == Model::F135 {
        v.push(&PING_PICM[0]);
    }
    v.push(&PING_PICM[model.index()]);
    v.extend(PIC_READS[model.index()].iter());
    v.push(&FX2_STATUS);
    v
}

/// A parsed reply (host-stack §3.1, fx2-firmware §5.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// Type 7: FX2 host ack/nak with its code.
    Host(u8),
    /// Type 1 or 3 (echoing the request): node status byte and data.
    Data { status: u8, data: Vec<u8> },
}

impl Reply {
    /// The status byte and data of a reply to a READ or STATUS request. [`interpret`] never
    /// passes a host reply for those.
    pub fn into_data(self) -> (u8, Vec<u8>) {
        match self {
            Reply::Data { status, data } => (status, data),
            Reply::Host(_) => unreachable!("interpret rejects host replies to READ/STATUS"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReplyError {
    #[error("reply too short ({0} bytes)")]
    TooShort(usize),
    #[error("reply declares {declared} bytes but {got} arrived")]
    Length { declared: usize, got: usize },
    #[error("reply type {got:#04x} to a type {sent:#04x} request (TLB: EC_DRV_InvalidPacketType)")]
    Type { sent: u8, got: u8 },
    #[error("reply from address {got:#04x}, request went to {sent:#04x}")]
    Addr { sent: u8, got: u8 },
    #[error("reply carries {got} data bytes, {want} were asked for")]
    MissingData { want: usize, got: usize },
}

/// Parse a reply to `req`: `[type][len][addr][status or code][data...]`, `len + 2` bytes.
pub fn parse_reply(req: &Packet, raw: &[u8]) -> Result<Reply, ReplyError> {
    if raw.len() < 4 {
        return Err(ReplyError::TooShort(raw.len()));
    }
    let declared = raw[1] as usize + 2;
    if raw.len() < declared {
        return Err(ReplyError::Length {
            declared,
            got: raw.len(),
        });
    }
    if raw[2] != req.addr() {
        return Err(ReplyError::Addr {
            sent: req.addr(),
            got: raw[2],
        });
    }
    if raw[0] == HOST_ACK {
        return Ok(Reply::Host(raw[3]));
    }
    if raw[0] != req.kind() || !matches!(raw[0], READ | STATUS) {
        return Err(ReplyError::Type {
            sent: req.kind(),
            got: raw[0],
        });
    }
    let data = raw[4..declared].to_vec();
    if data.len() < req.count() {
        return Err(ReplyError::MissingData {
            want: req.count(),
            got: data.len(),
        });
    }
    Ok(Reply::Data {
        status: raw[3],
        data,
    })
}

/// Name of a type-7 host code (`bDrvPacketHandleErrorNL` 100087a0, firmware B09E).
pub fn host_code_name(code: u8) -> &'static str {
    match code {
        0 => "OK",
        1 => "NoAck (no I2C acknowledge: node absent)",
        2 => "format error",
        3 => "checksum error",
        4 => "endpoint format error",
        5 => "endpoint length error",
        6 => "endpoint timeout",
        7 => "algorithm error",
        8 => "OK (engine reset acknowledged)",
        9 => "bus error",
        _ => "undefined",
    }
}

fn bits(b: u8, names: &[(u8, &str)]) -> String {
    let set: Vec<_> = names
        .iter()
        .filter(|(m, _)| b & m != 0)
        .map(|(_, n)| *n)
        .collect();
    if set.is_empty() {
        format!("{b:#04x}")
    } else {
        format!("{b:#04x} ({})", set.join(", "))
    }
}

const FX2_BITS: &[(u8, &str)] = &[
    (0x01, "bit0 command executing"),
    (0x02, "bit1 FIFO overflow"),
    (0x08, "bit3 last local transaction was a read"),
    (0x20, "bit5 unknown opcode"),
    (0x40, "bit6 event"),
    (0x80, "bit7 PIC interrupt pending (PA0 low)"),
];
const PIC_BITS: &[(u8, &str)] = &[
    (0x01, "bit0 busy"),
    (0x02, "bit1"),
    (0x04, "bit2 command error"),
    (0x10, "bit4 communication error"),
    (0x20, "bit5 command error"),
    (0x80, "bit7 interrupt pending"),
];

/// Error bits that make TLB fail or retry (`bDrvPacketHandleErrorNL`): busy, command error
/// (bit 2 ignored for the FX2), communication error, command error.
fn error_bits(addr: u8, status: u8) -> u8 {
    status & if addr == FX2 { 0x31 } else { 0x35 }
}

fn deg(raw: u16) -> String {
    format!("{:.2} degC", raw as f64 / 16.0)
}

/// Interpret an answer. `Err` means the probe stops here, with the reason.
pub fn interpret(req: &Request, reply: &Reply) -> Result<String, String> {
    let addr = req.packet.addr();
    let (status, data) = match reply {
        Reply::Host(code) if matches!(req.decode, Decode::Ping | Decode::Ack) => {
            return match code {
                0 if req.decode == Decode::Ping => Ok("present (host ack 0)".into()),
                0 => Ok("host ack 0 (OK)".into()),
                _ => Err(format!("host code {code}: {}", host_code_name(*code))),
            };
        }
        Reply::Host(code) => {
            return Err(format!(
                "host code {code} ({}) instead of data",
                host_code_name(*code)
            ));
        }
        Reply::Data { .. } if matches!(req.decode, Decode::Ping | Decode::Ack) => {
            return Err("data reply to a write (TLB: EC_DRV_InvalidPacketType)".into());
        }
        Reply::Data { status, data } => (*status, data.as_slice()),
    };
    let names = if addr == FX2 { FX2_BITS } else { PIC_BITS };
    // Status reads are informational (TLB polls them while busy); data reads go through TLB's
    // error check.
    if !matches!(req.decode, Decode::HostStatus | Decode::PicStatus) {
        let e = error_bits(addr, status);
        if e != 0 {
            return Err(format!(
                "node status {} has error/busy bits {e:#04x}; TLB would retry or fail here, the probe stops",
                bits(status, names)
            ));
        }
    }
    let st = bits(status, names);
    let word = |i: usize| u16::from_le_bytes([data[i], data[i + 1]]);
    Ok(match req.decode {
        Decode::HostStatus | Decode::PicStatus => st,
        Decode::Fx2Version => {
            let w = word(0);
            format!(
                "version word {w:#06x}: TLB logs \"USB 0x{:02x},0x{:02x}\" (major = high byte, minor = low byte); status {st}",
                w >> 8,
                w & 0xFF
            )
        }
        Decode::InterruptStatus => format!("interrupt bits {:#04x}; header status {st}", data[0]),
        Decode::LampStatus => format!(
            "{}; status {st}",
            bits(
                data[0],
                &[
                    (0x01, "bit0 -> HARDWARE_CB 0x4000"),
                    (0x02, "bit1 temp loop"),
                    (0x08, "bit3 temp loop"),
                    (0x20, "bit5 -> HARDWARE_CB 0x40"),
                    (0x40, "bit6 -> HARDWARE_CB 0x80"),
                ]
            )
        ),
        Decode::Setpoint => format!("setpoint {:#06x} = {}; status {st}", word(0), deg(word(0))),
        Decode::Temperatures => format!(
            "light board {}, mainboard {} (raw {:#06x} {:#06x}); status {st}",
            deg(word(0)),
            deg(word(2)),
            word(0),
            word(2)
        ),
        Decode::DevInfo => {
            // Block layout from the PIC images (pic-firmware.md §3.1): [0] board id (0x0F PicL,
            // 0x10 PicM), [1] firmware version, [2] hardware version, [3..5] 0, [5..] a
            // NUL-terminated string the image initialises to "12345". TLB uses [1] and [2]
            // (CiFirmware::bUpdate 1001c3e0).
            let text: String = data[5..12]
                .iter()
                .take_while(|&&c| c != 0)
                .map(|&c| if c.is_ascii_graphic() { c as char } else { '.' })
                .collect();
            format!(
                "id {:#04x}, firmware {:#04x}, hardware {:#04x} (image xx=hw yy=fw: {:02X}{:02X}), string \"{text}\"; status {st}",
                data[0], data[1], data[2], data[2], data[1]
            )
        }
        Decode::DxEvents => format!(
            "DX queue: timer {:#06x}, {} event(s), byte 3 {:#04x}; status {st}",
            u16::from_be_bytes([data[0], data[1]]),
            data[2],
            data[3]
        ),
        Decode::Raw => format!("data [{}]; status {st}", hex(&data[..req.packet.count()])),
        Decode::Ping | Decode::Ack => unreachable!(),
    })
}

/// The only two things the probe does on the bus: bulk OUT of an allow-listed packet on
/// [`EP_OUT`], and bulk IN of one reply on [`EP_IN`].
pub trait Channel {
    type Error: std::error::Error + Send + Sync + 'static;
    /// Bulk OUT of exactly `packet.bytes()`, one USB packet.
    fn send(&mut self, packet: &Packet) -> Result<(), Self::Error>;
    /// Bulk IN of one reply (at most [`REPLY_MAX`] bytes are used).
    fn receive(&mut self) -> Result<Vec<u8>, Self::Error>;
    /// Wait between STATUS polls (TLB's `sub_10022f70`, in ms). Tests replace it.
    fn delay(&mut self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

/// Result of one request.
#[derive(Debug, Clone)]
pub struct Step {
    pub request: Request,
    pub raw: Vec<u8>,
    pub answer: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ProbeError<E: std::error::Error + 'static> {
    #[error("{what}: transfer failed: {source}")]
    Transfer { what: &'static str, source: E },
    #[error("{what}: bad reply [{raw}]: {source}")]
    Reply {
        what: &'static str,
        raw: String,
        source: ReplyError,
    },
    #[error("{what}: stopped: {reason} (reply [{raw}])")]
    Stop {
        what: &'static str,
        raw: String,
        reason: String,
    },
    #[error(
        "PicM answered neither at 0x44 (F-135 Plus) nor at 0x24 (F-135): absent, or in its bootloader (0x46/0x26 are never probed)"
    )]
    NoPicM,
}

/// One transaction: send, then read the reply (the FX2 re-arms EP1 OUT only after the reply is
/// read, fx2-firmware §5.1). Returns the raw reply and its parse.
fn transact<C: Channel>(
    ch: &mut C,
    req: &Request,
) -> Result<(Vec<u8>, Reply), ProbeError<C::Error>> {
    ch.send(&req.packet)
        .map_err(|source| ProbeError::Transfer {
            what: req.name,
            source,
        })?;
    let mut raw = ch.receive().map_err(|source| ProbeError::Transfer {
        what: req.name,
        source,
    })?;
    raw.truncate(REPLY_MAX);
    let reply = parse_reply(&req.packet, &raw).map_err(|source| ProbeError::Reply {
        what: req.name,
        raw: hex(&raw),
        source,
    })?;
    Ok((raw, reply))
}

fn step<C: Channel>(
    ch: &mut C,
    req: &Request,
    report: &mut impl FnMut(&Step),
) -> Result<Reply, ProbeError<C::Error>> {
    let (raw, reply) = transact(ch, req)?;
    match interpret(req, &reply) {
        Ok(answer) => {
            report(&Step {
                request: *req,
                raw,
                answer,
            });
            Ok(reply)
        }
        Err(reason) => Err(ProbeError::Stop {
            what: req.name,
            raw: hex(&raw),
            reason,
        }),
    }
}

/// `bDrvFindPicController`: the ping, at most twice; present on a type-7 code 0. NoAck both
/// times means absent. Anything else stops the probe.
fn find<C: Channel>(
    ch: &mut C,
    req: &'static Request,
    report: &mut impl FnMut(&Step),
) -> Result<bool, ProbeError<C::Error>> {
    for _ in 0..2 {
        let (raw, reply) = transact(ch, req)?;
        match reply {
            Reply::Host(1) => report(&Step {
                request: *req,
                raw,
                answer: "no answer (NoAck)".into(),
            }),
            _ => {
                let answer = interpret(req, &reply).map_err(|reason| ProbeError::Stop {
                    what: req.name,
                    raw: hex(&raw),
                    reason,
                })?;
                report(&Step {
                    request: *req,
                    raw,
                    answer,
                });
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Run the probe: FX2 status and version, find PicM (0x44, else 0x24), the PIC reads of that
/// model, FX2 status again. Stops at the first error. `report` sees every answered request.
pub fn run<C: Channel>(
    ch: &mut C,
    mut report: impl FnMut(&Step),
) -> Result<Model, ProbeError<C::Error>> {
    run_with(ch, &mut report)
}

fn run_with<C: Channel>(
    ch: &mut C,
    report: &mut impl FnMut(&Step),
) -> Result<Model, ProbeError<C::Error>> {
    step(ch, &FX2_STATUS, report)?;
    step(ch, &FX2_VERSION, report)?;
    let model = find_picm(ch, report)?;
    for req in &PIC_READS[model.index()] {
        step(ch, req, report)?;
    }
    step(ch, &FX2_STATUS, report)?;
    Ok(model)
}

/// The FX2 node only (0x10): status, version, status. Nothing goes to a PIC address, so it suits
/// our HW-1/HW-2 bring-up firmware, which has no I2C (docs/design/firmware.md §16).
pub const FX2_ONLY_PLAN: [&Request; 3] = [&FX2_STATUS, &FX2_VERSION, &FX2_STATUS];

/// Run [`FX2_ONLY_PLAN`]. Stops at the first error.
pub fn run_fx2_only<C: Channel>(
    ch: &mut C,
    mut report: impl FnMut(&Step),
) -> Result<(), ProbeError<C::Error>> {
    for req in FX2_ONLY_PLAN {
        step(ch, req, &mut report)?;
    }
    Ok(())
}

/// One FX2 STATUS read (node 0x10); `Ok` holds the status byte.
pub fn fx2_status<C: Channel>(
    ch: &mut C,
    mut report: impl FnMut(&Step),
) -> Result<u8, ProbeError<C::Error>> {
    match step(ch, &FX2_STATUS, &mut report)? {
        Reply::Data { status, .. } => Ok(status),
        Reply::Host(code) => Ok(code),
    }
}

/// [`FX2_DIAG`]: our firmware's 7 diagnostic bytes.
pub fn fx2_diag<C: Channel>(
    ch: &mut C,
    mut report: impl FnMut(&Step),
) -> Result<Vec<u8>, ProbeError<C::Error>> {
    match step(ch, &FX2_DIAG, &mut report)? {
        Reply::Data { data, .. } => Ok(data),
        Reply::Host(code) => Ok(vec![code]),
    }
}

/// PicM at 0x44 (F-135 Plus), else at 0x24 (F-135), as `bDrvFindPicControllers` 1000afd0.
fn find_picm<C: Channel>(
    ch: &mut C,
    report: &mut impl FnMut(&Step),
) -> Result<Model, ProbeError<C::Error>> {
    for m in Model::ALL {
        if find(ch, &PING_PICM[m.index()], report)? {
            return Ok(m);
        }
    }
    Err(ProbeError::NoPicM)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FX2 version read: the bytes TLB builds and the reply Pakon7 gives (op 0x03 with N = 2
    /// returns [0x0F, board type 3], status bit 3 set by a local read).
    #[test]
    fn fx2_version_packet_and_reply() {
        assert_eq!(FX2_VERSION.packet.bytes(), [0x01, 0x03, 0x10, 0x02, 0x03]);
        let raw = [0x01, 0x04, 0x10, 0x08, 0x0F, 0x03];
        let reply = parse_reply(&FX2_VERSION.packet, &raw).unwrap();
        assert_eq!(
            reply,
            Reply::Data {
                status: 0x08,
                data: vec![0x0F, 0x03]
            }
        );
        let text = interpret(&FX2_VERSION, &reply).unwrap();
        assert!(text.contains("USB 0x03,0x0f"), "{text}");
        // A NoAck to a ping is a host reply, not data.
        let nak = parse_reply(&PING_PICM[0].packet, &[0x07, 0x02, 0x44, 0x01]).unwrap();
        assert_eq!(nak, Reply::Host(1));
    }

    #[derive(Debug, thiserror::Error)]
    #[error("model")]
    struct ModelErr;

    /// A scanner model: an F-135 (PicM at 0x24, nothing at 0x44) that records what it is sent.
    struct Scanner {
        sent: Vec<Vec<u8>>,
        next: Vec<u8>,
    }

    impl Channel for Scanner {
        type Error = ModelErr;
        fn send(&mut self, p: &Packet) -> Result<(), ModelErr> {
            let b = p.bytes();
            self.sent.push(b.to_vec());
            self.next = match (b[0], b[2]) {
                (4, 0x44) => vec![7, 2, 0x44, 1],
                (4, a) => vec![7, 2, a, 0],
                (3, a) => vec![3, 2, a, 0],
                (1, a) => {
                    let mut v = vec![1, b[3] + 2, a, 0];
                    v.extend((0..b[3]).map(|i| i + 1));
                    v
                }
                _ => vec![7, 2, b[2], 2],
            };
            Ok(())
        }
        fn receive(&mut self) -> Result<Vec<u8>, ModelErr> {
            Ok(std::mem::take(&mut self.next))
        }
    }

    /// The FX2-only probe (HW-1/HW-2 bring-up) sends nothing but packets to node 0x10, and
    /// accepts the replies our HW-1 image gives in the emulator (firmware/test/test_stages.py).
    #[test]
    fn fx2_only_probe_stays_on_node_0x10() {
        let mut s = Scanner {
            sent: vec![],
            next: vec![],
        };
        let mut answers = Vec::new();
        run_fx2_only(&mut s, |st| answers.push(st.answer.clone())).unwrap();
        assert_eq!(s.sent, [vec![3, 1, 0x10], vec![1, 3, 0x10, 2, 3], vec![3, 1, 0x10]]);
        assert_eq!(answers.len(), 3);
        let version = parse_reply(&FX2_VERSION.packet, &[0x01, 0x04, 0x10, 0x08, 0x0F, 0x03]).unwrap();
        assert!(interpret(&FX2_VERSION, &version).is_ok());
    }

    /// The executor sends only allow-listed packets, never a WRITE or a bootloader address,
    /// and falls back from 0x44 to 0x24 the way TLB does.
    #[test]
    fn sends_only_allowed_packets() {
        let mut s = Scanner {
            sent: vec![],
            next: vec![],
        };
        let mut seen = 0;
        let model = run(&mut s, |_| seen += 1).unwrap();
        assert_eq!(model, Model::F135);
        let allowed: Vec<&[u8]> = allowed().map(|r| r.packet.bytes()).collect();
        for p in &s.sent {
            assert!(
                allowed.contains(&p.as_slice()),
                "not allow-listed: {p:02X?}"
            );
            assert_ne!(p[0], 2, "WRITE sent");
            assert!(
                ![0x22, 0x26, 0x42, 0x46].contains(&p[2]),
                "bootloader address"
            );
        }
        // two pings to 0x44 (NoAck), one to 0x24, then the F-135 reads
        assert_eq!(
            s.sent[2..5],
            [
                vec![4, 3, 0x44, 0, 0],
                vec![4, 3, 0x44, 0, 0],
                vec![4, 3, 0x24, 0, 0]
            ]
        );
        assert_eq!(s.sent.len(), 2 + 3 + 7 + 1);
        assert_eq!(seen, s.sent.len());
        for p in &allowed {
            assert!(matches!(p[0], 1 | 3 | 4));
        }
    }
}
