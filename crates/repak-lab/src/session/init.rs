//! Stage 2 of the command session: a minimal init made only of steps the PIC firmware
//! disassembly shows to be safe (docs/re/pic-firmware.md §5), in the order TLB.dll sends them.
//! The table with bytes, sources and evidence is docs/design/session.md §6.
//!
//! Sequence, as the original software sends it (USB capture run 4, docs/re/capture-xp.md §8.1):
//! FX2 COMMAND 0x85 (clear the FX2 STATUS byte); FX2 0x8F = 0; PicM presence ping (for the
//! model); FX2 version; PicM ping again and PicM 0x97 = 1 (`CiFirmware::bUpdate`: a PicM RAM
//! flag that enables the front-panel LED writes); DevInfo of PicL then PicM; ResetFifos (FX2
//! 0x84 = 2, PicL 0x8A); the four PicL lamp/mainboard thermal limits (0x8F, 0x8C, 0x8B, 0x8D)
//! with TLB's default values; PicL 0xD0 = 0, 0xD1 = 1 (RAM flags); PicL 0x87 = 0 (lamp control
//! word); our own PicL 0x81 currents = 0 (not in the capture: kept so a process never starts
//! with currents left by an earlier one); interrupt acknowledge of PicL then PicM; then the
//! stage-1 probe again. The `bDrvInitCcd` part that follows in TLB's `bInit3` (lamp enable
//! pulse, FPGA, AFE, motor stop) is stage 3's [`super::lamp::SETUP`]. The calibration EEPROM
//! reads TLB makes between the first ping and the version read are vendor control requests and
//! not part of this module.
//!
//! Every packet is a fixed allow-listed entry except the reg-6 acknowledge, whose mask is the
//! only data-dependent byte: [`ack_request`] builds it only for a PicL/PicM application address
//! and only with a non-zero mask that is a subset of the interrupt bits just read from reg 2. A
//! compile-time check (`const _` below) refuses any WRITE or COMMAND in the tables whose command
//! byte is in [`FORBIDDEN_CMDS`] and any packet to a bootloader address.

use super::{
    COMMAND, Channel, Decode, FX2, FX2_STATUS, Model, PIC_READS, Packet, ProbeError, Reply,
    Request, Step, WRITE, find_picm, hex, run_with, step,
};

/// Command bytes never sent by this driver (host-stack.md §7 F1/F3/F9, pic-firmware.md §4):
/// EEPROM writes (0x0A, 0x10, PicL 0x92/0x94/0x97/0xDC/0xDE/0xDF), soft reset 0x01, PicM jump to
/// boot code 0x0D, the 0x25 bootloader request, the track-test DX-pot writes 0x96/0xD2, and PicL
/// 0x08 (self-test: drives the DX pots and writes EEPROM 0x13/0x14). PicL 0x95 (RAM only, see
/// `dxdiag::set_levels`) is deliberately not in the list.
/// The check is address-aware for 0x97: only `WRITE PicM 0x97 = 1` is let through (see
/// [`PICM_ADDRS`]); 0x97 to any other address stays forbidden.
pub const FORBIDDEN_CMDS: [u8; 14] = [
    0x01, 0x08, 0x0A, 0x0D, 0x10, 0x25, 0x92, 0x94, 0x96, 0x97, 0xD2, 0xDC, 0xDE, 0xDF,
];

/// PIC bootloader addresses (host-stack.md §7 F2): never addressed at all.
pub const BOOTLOADER_ADDRS: [u8; 6] = [0x22, 0x26, 0x42, 0x46, 0x2A, 0x3A];

/// Interrupt acknowledge command (reg 6), `{0, mask}` clears the bits in `mask`.
const ACK_CMD: u8 = 0x06;

/// TLB's STATUS-poll budget after a PIC write (`bDrvGetPpbDeviceReadyNL` 100092f0): at most 44
/// polls; while busy, the n-th poll is followed by an n ms wait.
pub const READY_POLLS: u64 = 44;
/// Status bits `bDrvGetPpbDeviceReadyNL` collects over the polls (1, 2, 4, 5); TLB's write
/// fails if any of them was seen.
const READY_ERRORS: u8 = 0x36;

// Thermal limits, 1/16 degC. CiConfigTest defaults (constructor 10010b60, fields +0xB8..+0xD8 of
// the object at g_pConfig + 0x15A0). TLB reads the registry values LampTemp* and
// MotherBoardTemp* only when UseTemperatureSetpoints is non-zero (sub_10010cc0); its default is
// 0 and the install sets none of these values, so these are what TLB sends.
/// Lamp: fault below the setpoint (`LampTempFaultLow`), 2.0 degC.
pub const LAMP_FAULT_LOW: u16 = 0x20;
/// Lamp: warning below the setpoint (`LampTempWarningLow`), 1.5 degC.
pub const LAMP_WARNING_LOW: u16 = 0x18;
/// Lamp: warning above the setpoint (`LampTempWarningHigh`), 1.5 degC.
pub const LAMP_WARNING_HIGH: u16 = 0x18;
/// Lamp: fault above the setpoint (`LampTempFaultHigh`), 2.0 degC.
pub const LAMP_FAULT_HIGH: u16 = 0x20;
/// Mainboard: fault low (`MotherBoardTempFaultLow`), 10.0 degC.
pub const MB_FAULT_LOW: u16 = 0xA0;
/// Mainboard: warning low (`MotherBoardTempWarningLow`), 15.0 degC.
pub const MB_WARNING_LOW: u16 = 0xF0;
/// Mainboard: warning high (`MotherBoardTempWarningHigh`), 50.0 degC.
pub const MB_WARNING_HIGH: u16 = 0x320;
/// Mainboard: fault high (`MotherBoardTempFaultHigh`), 55.0 degC.
pub const MB_FAULT_HIGH: u16 = 0x370;

/// Two words, little-endian, as `bDrvInitLampTemperatures` 1002d190 lays them out.
const fn words(a: u16, b: u16) -> [u8; 4] {
    let a = a.to_le_bytes();
    let b = b.to_le_bytes();
    [a[0], a[1], b[0], b[1]]
}

/// 0x8F: `{-LampTempWarningLow, LampTempWarningHigh}` (the low limit is sent negated).
pub const LIMITS_8F: [u8; 4] = words(
    (LAMP_WARNING_LOW as i16).wrapping_neg() as u16,
    LAMP_WARNING_HIGH,
);
/// 0x8C: `{-LampTempFaultLow, LampTempFaultHigh}`.
pub const LIMITS_8C: [u8; 4] = words(
    (LAMP_FAULT_LOW as i16).wrapping_neg() as u16,
    LAMP_FAULT_HIGH,
);
/// 0x8B: `{MotherBoardTempWarningLow, MotherBoardTempWarningHigh}`.
pub const LIMITS_8B: [u8; 4] = words(MB_WARNING_LOW, MB_WARNING_HIGH);
/// 0x8D: `{MotherBoardTempFaultLow, MotherBoardTempFaultHigh}`.
pub const LIMITS_8D: [u8; 4] = words(MB_FAULT_LOW, MB_FAULT_HIGH);

const FX2_CLEAR_REQ: Request = Request {
    name: "FX2 clear STATUS (command 0x85)",
    packet: Packet::command(FX2, 0x85),
    source: "CiCmdComm::bInit2 1000b100 (bDrvPutCommand 10009a40), first packet of the init",
    decode: Decode::Ack,
};

/// FX2 COMMAND 0x85: STATUS = 0 (Pakon7 handler 2E63, fx2-firmware.md §5.3).
pub static FX2_CLEAR: Request = FX2_CLEAR_REQ;

const FX2_8F_REQ: Request = Request {
    name: "FX2 0x8F = 0 (port A bit 2)",
    packet: Packet::write(FX2, 0x8F, &[0x00]),
    source: "CiCmdComm::bInit2 1000b100, second packet of the init (capture run 2-4)",
    decode: Decode::Ack,
};

/// FX2 WRITE 0x8F = 0, sent right after [`FX2_CLEAR`] (Pakon7: PA2 only, fx2-firmware.md).
pub static FX2_8F: Request = FX2_8F_REQ;

/// Number of fixed stage-2 requests per model (after the ping).
pub const STAGE2_LEN: usize = 17;

/// PicL 0x81 with every LED current 0, a fixed allow-list entry: the step that actually removes
/// the light (pic-firmware.md §8). Sent by stage 2 (so a fresh process never starts with
/// currents left over from an earlier one) and by the lamp-off sequence.
const fn zero_currents(l: u8) -> Request {
    Request {
        name: "PicL LED currents = 0 (0x81 {0, 0, 0, 0, 0})",
        packet: Packet::write(l, 0x81, &[0x00; 5]),
        source: "CiScanner::bDrvInitCcd 1002d5c0 (bDrvLampOn 1002c5f0, bDrvPutRegister 0x81, 5 bytes)",
        decode: Decode::Ack,
    }
}

pub(super) const ZERO_CURRENTS_TABLE: [Request; 2] = [zero_currents(0x40), zero_currents(0x20)];

/// The zero-currents write per model ([`Model::Plus`], [`Model::F135`]).
pub static ZERO_CURRENTS: [Request; 2] = ZERO_CURRENTS_TABLE;

const fn stage2(l: u8, m: u8) -> [Request; STAGE2_LEN] {
    const DEVINFO_W: &str = "CiCmdComm::bDrvGetDevInfo 1000a370 (bDrvWritePacketNL 100095a0), from CiFirmware::bUpdate 1001c3e0 in CiCmdComm::bInit2";
    const DEVINFO_R: &str =
        "CiCmdComm::bDrvGetDevInfo 1000a370 (bDrvGetByteArrayNL 10009410, cmd 0x07, 12 bytes)";
    const LIMITS: &str =
        "CiScanner::bDrvInitLampTemperatures 1002d190 (bDrvPutRegister 10009ae0, 4 bytes)";
    [
        Request {
            name: "FX2 firmware version",
            packet: Packet::read(FX2, 2, 0x03),
            source: "CiCmdComm::bDrvGetRegisterWord 1000a0c0, called by CiCmdComm::bInit2 1000b100",
            decode: Decode::Fx2Version,
        },
        super::ping(m),
        Request {
            name: "PicM front-panel LED enable flag (WRITE 0x97 = 1)",
            packet: Packet::write(m, 0x97, &[0x01]),
            source: "CiFirmware::bUpdate 1001c3e0 (1001c49b), once per process; NM0506 handler 0x200E: RAM flag 0x2B.3 only",
            decode: Decode::Ack,
        },
        Request {
            name: "PicL DevInfo select (WRITE 0x03 = 1)",
            packet: Packet::write(l, 0x03, &[0x01]),
            source: DEVINFO_W,
            decode: Decode::Ack,
        },
        Request {
            name: "PicL DevInfo (READ 0x07, 12 bytes)",
            packet: Packet::read(l, 12, 0x07),
            source: DEVINFO_R,
            decode: Decode::DevInfo,
        },
        Request {
            name: "PicM DevInfo select (WRITE 0x03 = 1)",
            packet: Packet::write(m, 0x03, &[0x01]),
            source: DEVINFO_W,
            decode: Decode::Ack,
        },
        Request {
            name: "PicM DevInfo (READ 0x07, 12 bytes)",
            packet: Packet::read(m, 12, 0x07),
            source: DEVINFO_R,
            decode: Decode::DevInfo,
        },
        Request {
            name: "FX2 re-arm capture / reset FIFOs (0x84 = 2)",
            packet: Packet::write(FX2, 0x84, &[0x02]),
            source: "CiCmdComm::bDrvResetFifos 1000a730 (bDrvPutRegisterByteAlt), from CiScanner::bInit2 10028d30",
            decode: Decode::Ack,
        },
        Request {
            name: "PicL re-send pots + control word (0x8A)",
            packet: Packet::command(l, 0x8A),
            source: "CiCmdComm::bDrvResetFifos 1000a730 (bDrvPutCommandAlt)",
            decode: Decode::Ack,
        },
        Request {
            name: "PicL lamp warning limits (0x8F)",
            packet: Packet::write(l, 0x8F, &LIMITS_8F),
            source: LIMITS,
            decode: Decode::Ack,
        },
        Request {
            name: "PicL lamp fault limits (0x8C)",
            packet: Packet::write(l, 0x8C, &LIMITS_8C),
            source: LIMITS,
            decode: Decode::Ack,
        },
        Request {
            name: "PicL mainboard warning limits (0x8B)",
            packet: Packet::write(l, 0x8B, &LIMITS_8B),
            source: LIMITS,
            decode: Decode::Ack,
        },
        Request {
            name: "PicL mainboard fault limits (0x8D)",
            packet: Packet::write(l, 0x8D, &LIMITS_8D),
            source: LIMITS,
            decode: Decode::Ack,
        },
        Request {
            name: "PicL flag 0xD0 = 0 (RAM 0x0B3.0)",
            packet: Packet::write(l, 0xD0, &[0x00]),
            source: "CiScanner::bDrvInitLampTemperatures 1002d190; NL050A handler 0x4262 (RAM only)",
            decode: Decode::Ack,
        },
        Request {
            name: "PicL flag 0xD1 = 1 (RAM 0x0B3.1)",
            packet: Packet::write(l, 0xD1, &[0x01]),
            source: "CiScanner::bDrvInitLampTemperatures 1002d190; NL050A handler 0x426E (RAM only)",
            decode: Decode::Ack,
        },
        Request {
            name: "PicL lamp control word = 0 (0x87)",
            packet: Packet::write(l, 0x87, &[0x00, 0x00]),
            source: "CiScanner::bDrvInitCcd 1002d5c0 (bDrvPutRegisterWord 10009d40), from CiScanner::bInit3 1002e910",
            decode: Decode::Ack,
        },
        zero_currents(l),
    ]
}

/// PicM motor stop, the last packet of TLB's `bInit3` (after the `bDrvInitCcd` writes); sent at
/// the end of stage 3's [`super::lamp::SETUP`].
pub(super) const fn motor_stop(m: u8) -> Request {
    Request {
        name: "PicM motor stop (command 0xA2)",
        packet: Packet::command(m, 0xA2),
        source: "CiCmdComm::bDriveMotorStop 1000a440 (bDrvPutCommandAlt 10009e50), from CiScanner::bInit3 1002e910",
        decode: Decode::Ack,
    }
}

const STAGE2_TABLE: [[Request; STAGE2_LEN]; 2] = [stage2(0x40, 0x44), stage2(0x20, 0x24)];

/// The fixed stage-2 requests per model ([`Model::Plus`], [`Model::F135`]), in send order.
pub static STAGE2: [[Request; STAGE2_LEN]; 2] = STAGE2_TABLE;

const fn contains(set: &[u8], b: u8) -> bool {
    let mut i = 0;
    while i < set.len() {
        if set[i] == b {
            return true;
        }
        i += 1;
    }
    false
}

/// A packet is acceptable if it never addresses a bootloader and, when it is a WRITE or a
/// COMMAND, its command byte is not in [`FORBIDDEN_CMDS`].
pub(super) const fn safe(p: &Packet) -> bool {
    let kind = p.bytes[0];
    !contains(&BOOTLOADER_ADDRS, p.bytes[2])
        && (picm_97(p)
            || !((kind == WRITE || kind == COMMAND) && contains(&FORBIDDEN_CMDS, p.bytes[4])))
}

/// PicM application addresses (F-135 Plus 0x44, F-135 0x24). PicM 0x97 is not the PicL 0x97
/// EEPROM write: in NM0506 its handler (0x200E) only sets or clears RAM flag 0x2B.3, which
/// enables PicM 0x98 / FPGA reg 9 front-panel LED writes (docs/re/capture-xp.md §3). TLB sends
/// `PicM 0x97 = 1` in `CiFirmware::bUpdate` 1001c49b on every process start (run 2-4 captures).
pub const PICM_ADDRS: [u8; 2] = [0x44, 0x24];

/// The one 0x97 packet allowed: `02 04 <PicM> 01 97 01`.
const fn picm_97(p: &Packet) -> bool {
    p.bytes[0] == WRITE
        && p.bytes[1] == 4
        && contains(&PICM_ADDRS, p.bytes[2])
        && p.bytes[3] == 1
        && p.bytes[4] == 0x97
        && p.bytes[5] == 1
}

pub(super) const fn all_safe(reqs: &[Request]) -> bool {
    let mut i = 0;
    while i < reqs.len() {
        if !safe(&reqs[i].packet) {
            return false;
        }
        i += 1;
    }
    true
}

// Compile-time guard: the build fails if a stage-2 table entry (or the acknowledge command)
// ever uses a forbidden command byte or a bootloader address.
const _: () = assert!(
    all_safe(&STAGE2_TABLE[0])
        && all_safe(&STAGE2_TABLE[1])
        && all_safe(&ZERO_CURRENTS_TABLE)
        && safe(&FX2_CLEAR_REQ.packet)
        && safe(&FX2_8F_REQ.packet)
        && safe(&motor_stop(0x44).packet)
        && safe(&motor_stop(0x24).packet)
        && !contains(&FORBIDDEN_CMDS, ACK_CMD)
        // The address-aware 0x97 rule: PicM 0x97 = 1 passes, PicL 0x97 never does.
        && safe(&Packet::write(0x44, 0x97, &[1]))
        && !safe(&Packet::write(0x40, 0x97, &[1]))
        && !safe(&Packet::write(0x20, 0x97, &[1]))
        && !safe(&Packet::write(0x44, 0x97, &[0xFF]))
);

/// Every fixed packet `init` can send: the probe's, [`FX2_CLEAR`], [`FX2_8F`] and [`STAGE2`].
/// The only other packet is the reg-6 acknowledge from [`ack_request`].
pub fn allowed() -> impl Iterator<Item = &'static Request> {
    super::allowed()
        .chain(std::iter::once(&FX2_CLEAR))
        .chain(std::iter::once(&FX2_8F))
        .chain(STAGE2.iter().flatten())
}

/// The reg-6 interrupt acknowledge WRITE `02 05 addr 02 06 00 mask`, exactly as
/// `bDrvGetPpbInterruptStatus` 1000bdd0 builds it (`bDrvPutRegister(addr, 6, {0, mask})`).
/// `None` unless `addr` is the model's PicL or PicM, `mask` is non-zero and `mask` is a subset of
/// `read_flags`, the reg-2 bits just read from that PIC.
pub fn ack_request(model: Model, addr: u8, read_flags: u8, mask: u8) -> Option<Request> {
    let name = if addr == model.pic_l() {
        "PicL interrupt acknowledge (WRITE reg 6 {0, mask})"
    } else if addr == model.pic_m() {
        "PicM interrupt acknowledge (WRITE reg 6 {0, mask})"
    } else {
        return None;
    };
    if mask == 0 || mask & !read_flags != 0 {
        return None;
    }
    let packet = Packet::write(addr, ACK_CMD, &[0x00, mask]);
    debug_assert!(safe(&packet));
    Some(Request {
        name,
        packet,
        source: "CiCmdComm::bDrvGetPpbInterruptStatus 1000bdd0 (bDrvPutRegister 10009ae0), poll thread uiDriverPollPPB 1002eb70 after bResetAllPicErrors 1002a690",
        decode: Decode::Ack,
    })
}

/// One line of the planned sequence (for the dry run).
#[derive(Debug, Clone, Copy)]
pub enum Planned {
    /// A fixed request.
    Send(&'static Request),
    /// After a write to this PIC: STATUS polls until bit 0 clears (at most [`READY_POLLS`]).
    Polls(u8),
    /// Interrupt acknowledge of this PIC, sent only if its reg-2 reply just before had header
    /// bit 7 set and non-zero flags; the mask is those flags.
    AckIfPending(u8),
    /// The stage-1 probe ([`super::plan`]) for this model.
    Probe(Model),
}

/// The sequence for one model, as the dry run prints it. The executor stops at the first error
/// and pings 0x24 only if 0x44 does not answer.
pub fn plan(model: Model) -> Vec<Planned> {
    let mut v = vec![Planned::Send(&FX2_CLEAR), Planned::Send(&FX2_8F)];
    if model == Model::F135 {
        v.push(Planned::Send(&super::PING_PICM[0]));
    }
    v.push(Planned::Send(&super::PING_PICM[model.index()]));
    for r in &STAGE2[model.index()] {
        v.push(Planned::Send(r));
        if r.decode == Decode::Ack {
            v.push(Planned::Polls(r.packet.addr()));
        }
    }
    let reads = &PIC_READS[model.index()];
    for (reg2, addr) in [(&reads[3], model.pic_l()), (&reads[2], model.pic_m())] {
        v.push(Planned::Send(&FX2_STATUS));
        v.push(Planned::Send(reg2));
        v.push(Planned::AckIfPending(addr));
        v.push(Planned::Polls(addr));
    }
    v.push(Planned::Probe(model));
    v
}

/// The STATUS poll TLB sends after a PIC write (an allow-listed probe packet).
fn poll_request(model: Model, addr: u8) -> Request {
    Request {
        name: if addr == model.pic_l() {
            "PicL status poll"
        } else {
            "PicM status poll"
        },
        packet: Packet::status(addr),
        source: "CiCmdComm::bDrvGetPpbDeviceReadyNL 100092f0, from bDrvWritePacketNL 100095a0",
        decode: Decode::PicStatus,
    }
}

/// `bDrvWritePacketNL` without its resends: the write, its host ack (code 0 only), then for a
/// PIC the STATUS polls until not busy; any error bit seen during the polls stops the init.
pub(super) fn write<C: Channel>(
    ch: &mut C,
    model: Model,
    req: &Request,
    report: &mut impl FnMut(&Step),
) -> Result<(), ProbeError<C::Error>> {
    if let Err(reason) = super::lamp::lamp_write_gate(model, req) {
        return Err(ProbeError::Stop {
            what: req.name,
            raw: String::new(),
            reason,
        });
    }
    step(ch, req, report)?;
    let addr = req.packet.addr();
    if addr == FX2 {
        // bDrvGetPpbDeviceReadyNL returns at once for the FX2.
        return Ok(());
    }
    let poll = poll_request(model, addr);
    let mut seen = 0u8;
    for n in 1..=READY_POLLS {
        let status = match step(ch, &poll, report)? {
            Reply::Data { status, .. } => status,
            Reply::Host(_) => unreachable!("interpret rejects host replies to a STATUS"),
        };
        seen |= status & READY_ERRORS;
        if status & 0x01 == 0 {
            if seen != 0 {
                return Err(ProbeError::Stop {
                    what: req.name,
                    raw: hex(&[status]),
                    reason: format!(
                        "status bits {seen:#04x} seen while waiting for the write to finish; TLB fails the write here"
                    ),
                });
            }
            return Ok(());
        }
        ch.delay(n);
    }
    Err(ProbeError::Stop {
        what: req.name,
        raw: String::new(),
        reason: format!("still busy after {READY_POLLS} STATUS polls (TLB: EC_DRV_PacketBusy)"),
    })
}

/// Run stage 2 and then the stage-1 probe. Stops at the first error. `report` sees every
/// answered request (including STATUS polls), and a line with an empty `raw` for an interrupt
/// that is pending without flag bits (TLB would acknowledge mask 0xFF; we do not).
pub fn run<C: Channel>(
    ch: &mut C,
    mut report: impl FnMut(&Step),
) -> Result<Model, ProbeError<C::Error>> {
    let report = &mut report;
    write(ch, Model::Plus, &FX2_CLEAR, report)?;
    write(ch, Model::Plus, &FX2_8F, report)?;
    let model = find_picm(ch, report)?;
    for req in &STAGE2[model.index()] {
        if req.decode == Decode::Ack {
            write(ch, model, req, report)?;
        } else {
            step(ch, req, report)?;
        }
    }
    let reads = &PIC_READS[model.index()];
    for (reg2, addr) in [(&reads[3], model.pic_l()), (&reads[2], model.pic_m())] {
        step(ch, &FX2_STATUS, report)?;
        let Reply::Data { status, data } = step(ch, reg2, report)? else {
            unreachable!("interpret rejects host replies to a READ")
        };
        let flags = data[0];
        // TLB acknowledges only when the header shows an interrupt pending (bit 7).
        if status & 0x80 == 0 {
            continue;
        }
        match ack_request(model, addr, flags, flags) {
            Some(ack) => write(ch, model, &ack, report)?,
            None => report(&Step {
                request: *reg2,
                raw: Vec::new(),
                answer: format!(
                    "interrupt pending (header {status:#04x}) but no flag bits: TLB would acknowledge mask 0xFF; not sent (only masks read from reg 2 are allowed)"
                ),
            }),
        }
    }
    let again = run_with(ch, report)?;
    if again != model {
        return Err(ProbeError::Stop {
            what: "stage-1 probe after init",
            raw: String::new(),
            reason: format!("PicM answered as {again}, during init as {model}"),
        });
    }
    Ok(model)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, thiserror::Error)]
    #[error("model")]
    struct ModelErr;

    /// An F-135 Plus as the PIC images describe it: writes are acked by the FX2; the first PIC
    /// write is still executing at the first STATUS poll; reg 2 of PicL holds 0x22 with header
    /// bit 7 until the reg-6 acknowledge clears it; the DevInfo blocks are NL050A's / NM0506's.
    struct Scanner {
        sent: Vec<Vec<u8>>,
        next: Vec<u8>,
        busy: u8,
        busy_once: bool,
        flags_l: u8,
        delays: u64,
    }

    impl Channel for Scanner {
        type Error = ModelErr;
        fn send(&mut self, p: &Packet) -> Result<(), ModelErr> {
            let b = p.bytes().to_vec();
            let a = b[2];
            let pending = |s: &Scanner| a == 0x40 && s.flags_l != 0;
            self.next = match b[0] {
                2 | 4 => {
                    if b[0] == 2 && b[4] == 0x06 && a == 0x40 {
                        self.flags_l &= !b[6];
                    }
                    if a != FX2 && self.busy_once {
                        self.busy = 1;
                        self.busy_once = false;
                    }
                    vec![7, 2, a, 0]
                }
                3 if a == FX2 => vec![3, 2, a, 0],
                3 => {
                    let s = self.busy | (u8::from(pending(self)) << 7);
                    self.busy = 0;
                    vec![3, 2, a, s]
                }
                1 => {
                    let n = b[3] as usize;
                    let mut data = vec![0u8; n];
                    match (a, b[4]) {
                        (0x40, 0x07) => data.copy_from_slice(b"\x0F\x0A\x05\x00\x0012345\x00\x00"),
                        (0x44, 0x07) => data.copy_from_slice(b"\x10\x06\x05\x00\x0012345\x00\x00"),
                        (0x40, 0x02) => data[0] = self.flags_l,
                        (FX2, 0x03) => data.copy_from_slice(&[0x0F, 0x03]),
                        _ => {}
                    }
                    let mut v = vec![1, n as u8 + 2, a, 0x08 | (u8::from(pending(self)) << 7)];
                    v.extend(data);
                    v
                }
                _ => unreachable!(),
            };
            self.sent.push(b);
            Ok(())
        }
        fn receive(&mut self) -> Result<Vec<u8>, ModelErr> {
            Ok(std::mem::take(&mut self.next))
        }
        fn delay(&mut self, ms: u64) {
            self.delays += ms;
        }
    }

    /// The planned sequence against the simulated scanner: exact stage-2 bytes, one STATUS poll
    /// per PIC write, the acknowledge only for PicL with the mask it read, then the probe.
    #[test]
    fn stage2_sequence() {
        let mut s = Scanner {
            sent: vec![],
            next: vec![],
            busy: 0,
            busy_once: true,
            flags_l: 0x22,
            delays: 0,
        };
        let mut answers = vec![];
        let model = run(&mut s, |st| answers.push(st.answer.clone())).unwrap();
        assert_eq!(model, Model::Plus);
        // The original's init order (capture run 4), STATUS polls after each PIC write.
        let expect: Vec<Vec<u8>> = vec![
            vec![4, 3, 0x10, 0, 0x85],
            vec![2, 4, 0x10, 1, 0x8F, 0],
            vec![4, 3, 0x44, 0, 0],
            vec![1, 3, 0x10, 2, 0x03],
            vec![4, 3, 0x44, 0, 0],
            vec![2, 4, 0x44, 1, 0x97, 1],
            vec![3, 1, 0x44], // busy
            vec![3, 1, 0x44], // after 1 ms: done
            vec![2, 4, 0x40, 1, 0x03, 1],
            vec![3, 1, 0x40],
            vec![1, 3, 0x40, 12, 0x07],
            vec![2, 4, 0x44, 1, 0x03, 1],
            vec![3, 1, 0x44],
            vec![1, 3, 0x44, 12, 0x07],
            vec![2, 4, 0x10, 1, 0x84, 2],
            vec![4, 3, 0x40, 0, 0x8A],
            vec![3, 1, 0x40],
            vec![2, 7, 0x40, 4, 0x8F, 0xE8, 0xFF, 0x18, 0x00],
            vec![3, 1, 0x40],
            vec![2, 7, 0x40, 4, 0x8C, 0xE0, 0xFF, 0x20, 0x00],
            vec![3, 1, 0x40],
            vec![2, 7, 0x40, 4, 0x8B, 0xF0, 0x00, 0x20, 0x03],
            vec![3, 1, 0x40],
            vec![2, 7, 0x40, 4, 0x8D, 0xA0, 0x00, 0x70, 0x03],
            vec![3, 1, 0x40],
            vec![2, 4, 0x40, 1, 0xD0, 0],
            vec![3, 1, 0x40],
            vec![2, 4, 0x40, 1, 0xD1, 1],
            vec![3, 1, 0x40],
            vec![2, 5, 0x40, 2, 0x87, 0, 0],
            vec![3, 1, 0x40],
            vec![2, 8, 0x40, 5, 0x81, 0, 0, 0, 0, 0], // LED currents 0 (ours)
            vec![3, 1, 0x40],
            vec![3, 1, 0x10],
            vec![1, 3, 0x40, 1, 0x02],
            vec![2, 5, 0x40, 2, 0x06, 0x00, 0x22],
            vec![3, 1, 0x40],
            vec![3, 1, 0x10],
            vec![1, 3, 0x44, 1, 0x02],
        ];
        assert_eq!(s.sent[..expect.len()], expect[..]);
        // then exactly the stage-1 probe for the Plus
        let probe: Vec<&[u8]> = crate::session::plan(Model::Plus)
            .iter()
            .map(|r| r.packet.bytes())
            .collect();
        let rest: Vec<&[u8]> = s.sent[expect.len()..]
            .iter()
            .map(|v| v.as_slice())
            .collect();
        assert_eq!(rest, probe);
        assert_eq!(s.flags_l, 0, "PicL interrupt acknowledged");
        assert_eq!(s.delays, 1, "one 1 ms wait after the busy poll");
        let devinfo = answers
            .iter()
            .any(|a| a.contains("firmware 0x0a, hardware 0x05"));
        assert!(devinfo, "PicL DevInfo decoded");
        // nothing outside the allow-list (+ the one acknowledge)
        let ack = ack_request(Model::Plus, 0x40, 0x22, 0x22).unwrap();
        for p in &s.sent {
            assert!(
                allowed().any(|r| r.packet.bytes() == p.as_slice())
                    || p.as_slice() == ack.packet.bytes()
                    || p.as_slice() == [3, 1, 0x40]
                    || p.as_slice() == [3, 1, 0x44],
                "not allow-listed: {p:02X?}"
            );
        }
    }

    /// No allow-listed WRITE/COMMAND uses a forbidden command byte or a bootloader address, and
    /// the acknowledge cannot be built with a mask that was not read, or for another address.
    #[test]
    fn forbidden_bytes_cannot_appear() {
        for r in allowed() {
            let p = r.packet.bytes();
            assert!(!BOOTLOADER_ADDRS.contains(&p[2]), "{p:02X?}");
            if matches!(p[0], 2 | 4) {
                assert!(
                    !FORBIDDEN_CMDS.contains(&p[4]) || (p[4] == 0x97 && PICM_ADDRS.contains(&p[2])),
                    "{p:02X?}"
                );
            }
        }
        assert!(ack_request(Model::Plus, 0x40, 0x22, 0x23).is_none());
        assert!(ack_request(Model::Plus, 0x40, 0x22, 0x00).is_none());
        assert!(ack_request(Model::Plus, 0x42, 0x22, 0x22).is_none());
        assert!(ack_request(Model::Plus, 0x20, 0x22, 0x22).is_none());
        let a = ack_request(Model::F135, 0x24, 0x81, 0x01).unwrap();
        assert_eq!(a.packet.bytes(), [2, 5, 0x24, 2, 0x06, 0x00, 0x01]);
    }
}
