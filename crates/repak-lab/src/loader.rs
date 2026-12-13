//! Firmware loader for a scanner waiting as 0F05:F235: the same request sequence as Kodak's
//! `F235Ldr.sys`, minus its EEPROM read, with our own stage-1. Design and evidence:
//! docs/design/loader.md; the original's sequence: docs/re/drivers.md §2.3.
//!
//! [`plan`] is pure: it turns the firmware's hex records into the exact list of control
//! transfers. [`execute`] sends a plan through any [`Control`] (nusb in the CLI, a model in
//! the tests) and holds the 8051 in reset if anything fails before the firmware is started.

use std::fmt;

use crate::firmware::{self, FirmwareCheck, KnownFirmware};
use crate::ids::{self, DeviceState};
use crate::ihex::{Image, Record};
use crate::stage1;

/// Boot ROM request (handled by the FX2's USB core, not the 8051): read/write on-chip RAM and
/// `CPUCS`.
pub const REQ_A0: u8 = 0xA0;
/// Stage-1 request: read/write any XDATA address.
pub const REQ_A3: u8 = 0xA3;
/// FX2 `CPUCS`; bit 0 holds the 8051 in reset.
pub const CPUCS: u16 = 0xE600;
/// `CPUCS` of the older AN21xx parts. The original writes it before every FX2 `CPUCS` write;
/// we do the same (docs/design/loader.md §2.1).
pub const CPUCS_AN21XX: u16 = 0x7F92;
/// Highest address written with `0xA0`; everything above goes by `0xA3` while the stage-1 runs
/// (`F235Ldr.sys` `MAX_INTERNAL_ADDRESS`).
pub const MAX_INTERNAL: u16 = 0x1B3F;

/// What a step is for; used for printing and for error reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Hold the 8051 in reset before the stage-1 goes in (sent twice, as the original does).
    HoldForStage1,
    /// Stage-1 bytes by `0xA0`.
    Stage1,
    /// Release the 8051: the stage-1 runs.
    StartStage1,
    /// Firmware records above [`MAX_INTERNAL`] by `0xA3`, in file order.
    External,
    /// Hold the 8051 in reset again; the stage-1 stops.
    HoldForFirmware,
    /// Firmware records up to [`MAX_INTERNAL`] by `0xA0`, in file order.
    Internal,
    /// Final reset pair: hold, then release. The firmware starts and re-enumerates.
    Start,
}

/// One control transfer, `bmRequestType` 0x40 (OUT) or 0xC0 (IN), `wIndex` 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transfer {
    /// Vendor OUT with a data stage.
    Out {
        request: u8,
        value: u16,
        data: Vec<u8>,
    },
    /// Vendor IN of `skip + expect.len()` bytes from `value`; the bytes after `skip` must equal
    /// `expect`. Only in plans made with `verify`; the original never reads back.
    Verify {
        request: u8,
        value: u16,
        skip: usize,
        expect: Vec<u8>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub phase: Phase,
    pub transfer: Transfer,
}

/// The transfers of one load, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub steps: Vec<Step>,
}

/// `Reset(hold)` of the original (`Ezusb_8051Reset`): `0x7F92` first, then `0xE600`.
fn reset(phase: Phase, hold: bool) -> [Step; 2] {
    let w = |value| Step {
        phase,
        transfer: Transfer::Out {
            request: REQ_A0,
            value,
            data: vec![hold as u8],
        },
    };
    [w(CPUCS_AN21XX), w(CPUCS)]
}

/// Read-back of `rec` with `request`. The boot ROM's `0xA0` read ignores address bit 0
/// (docs/re/fx2-firmware.md §9.3), so odd addresses are read from the byte below.
fn verify(phase: Phase, request: u8, rec: &Record) -> Step {
    let skip = if request == REQ_A0 {
        (rec.addr & 1) as usize
    } else {
        0
    };
    Step {
        phase,
        transfer: Transfer::Verify {
            request,
            value: rec.addr - skip as u16,
            skip,
            expect: rec.data.clone(),
        },
    }
}

/// The full transfer list for loading `firmware` (hex records in file order, as from
/// [`crate::ihex::parse_records`]). With `verify`, every write pass is followed by reads of
/// what it wrote, before the 8051 is released.
pub fn plan(firmware: &[Record], verify_writes: bool) -> Plan {
    let mut steps = Vec::new();
    let s1 = stage1::records();
    let (ext, int): (Vec<&Record>, Vec<&Record>) =
        firmware.iter().partition(|r| r.addr > MAX_INTERNAL);

    steps.extend(reset(Phase::HoldForStage1, true));
    steps.extend(reset(Phase::HoldForStage1, true));
    for r in &s1 {
        steps.push(Step {
            phase: Phase::Stage1,
            transfer: Transfer::Out {
                request: REQ_A0,
                value: r.addr,
                data: r.data.clone(),
            },
        });
    }
    if verify_writes {
        steps.extend(s1.iter().map(|r| verify(Phase::Stage1, REQ_A0, r)));
    }
    steps.extend(reset(Phase::StartStage1, false));
    for r in &ext {
        steps.push(Step {
            phase: Phase::External,
            transfer: Transfer::Out {
                request: REQ_A3,
                value: r.addr,
                data: r.data.clone(),
            },
        });
    }
    if verify_writes {
        steps.extend(ext.iter().map(|r| verify(Phase::External, REQ_A3, r)));
    }
    steps.extend(reset(Phase::HoldForFirmware, true));
    for r in &int {
        steps.push(Step {
            phase: Phase::Internal,
            transfer: Transfer::Out {
                request: REQ_A0,
                value: r.addr,
                data: r.data.clone(),
            },
        });
    }
    if verify_writes {
        steps.extend(int.iter().map(|r| verify(Phase::Internal, REQ_A0, r)));
    }
    steps.extend(reset(Phase::Start, true));
    steps.extend(reset(Phase::Start, false));
    Plan { steps }
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hex = |d: &[u8]| {
            d.iter()
                .map(|b| format!("{b:02X}"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        match &self.transfer {
            Transfer::Out {
                request,
                value,
                data,
            } => write!(
                f,
                "{:<15} 40 {request:02X} wValue={value:04X} wIndex=0000 wLength={:<2}  {}",
                format!("{:?}", self.phase),
                data.len(),
                hex(data)
            ),
            Transfer::Verify {
                request,
                value,
                skip,
                expect,
            } => write!(
                f,
                "{:<15} C0 {request:02X} wValue={value:04X} wIndex=0000 wLength={:<2}  expect {}{}",
                format!("{:?}", self.phase),
                skip + expect.len(),
                if *skip > 0 { "(skip 1) " } else { "" },
                hex(expect)
            ),
        }
    }
}

/// Control transfers to the unloaded device (vendor type, recipient device, `wIndex` 0).
pub trait Control {
    type Error: std::error::Error + Send + Sync + 'static;
    fn vendor_out(&mut self, request: u8, value: u16, data: &[u8]) -> Result<(), Self::Error>;
    fn vendor_in(&mut self, request: u8, value: u16, len: u16) -> Result<Vec<u8>, Self::Error>;
}

#[derive(Debug, thiserror::Error)]
pub enum LoadError<E: std::error::Error + 'static> {
    #[error("step {step} ({phase:?}) failed: {source}; 8051 {}", held_text(*held))]
    Transfer {
        step: usize,
        phase: Phase,
        source: E,
        held: bool,
    },
    #[error("step {step} ({phase:?}): read-back differs at {addr:#06x}; 8051 {}", held_text(*held))]
    Verify {
        step: usize,
        phase: Phase,
        addr: u16,
        held: bool,
    },
}

fn held_text(held: bool) -> &'static str {
    if held {
        "held in reset, firmware not started"
    } else {
        "could not be put back into reset"
    }
}

/// How a load ended when nothing before the start failed.
#[derive(Debug)]
pub enum Started<E> {
    /// The release was acknowledged.
    Acknowledged,
    /// The release itself (the last transfer) reported an error. The firmware may still have
    /// started and dropped off the bus before the status stage; wait for it anyway.
    Unconfirmed(E),
}

/// Send `plan`. If any transfer before the last one fails, or a read-back differs, the 8051
/// is put back into reset (the original's `Reset(1)` pair) and the error says whether that
/// worked. `progress` is called with the index of each step before it is sent.
pub fn execute<C: Control>(
    plan: &Plan,
    dev: &mut C,
    mut progress: impl FnMut(usize),
) -> Result<Started<C::Error>, LoadError<C::Error>> {
    let last = plan.steps.len() - 1;
    for (i, step) in plan.steps.iter().enumerate() {
        progress(i);
        let failure = match &step.transfer {
            Transfer::Out {
                request,
                value,
                data,
            } => match dev.vendor_out(*request, *value, data) {
                Ok(()) => None,
                Err(e) if i == last => return Ok(Started::Unconfirmed(e)),
                Err(e) => Some(Err(e)),
            },
            Transfer::Verify {
                request,
                value,
                skip,
                expect,
            } => match dev.vendor_in(*request, *value, (skip + expect.len()) as u16) {
                Err(e) => Some(Err(e)),
                Ok(got) => {
                    let got = got.get(*skip..).unwrap_or_default();
                    (0..expect.len())
                        .find(|&k| got.get(k) != Some(&expect[k]))
                        .map(|k| Ok(*value + (skip + k) as u16))
                }
            },
        };
        if let Some(f) = failure {
            let held = hold(dev);
            return Err(match f {
                Err(source) => LoadError::Transfer {
                    step: i,
                    phase: step.phase,
                    source,
                    held,
                },
                Ok(addr) => LoadError::Verify {
                    step: i,
                    phase: step.phase,
                    addr,
                    held,
                },
            });
        }
    }
    Ok(Started::Acknowledged)
}

/// Abort path: `Reset(1)` as the original sends it. True if both writes were acknowledged.
fn hold<C: Control>(dev: &mut C) -> bool {
    reset(Phase::HoldForFirmware, true)
        .iter()
        .all(|s| match &s.transfer {
            Transfer::Out {
                request,
                value,
                data,
            } => dev.vendor_out(*request, *value, data).is_ok(),
            Transfer::Verify { .. } => unreachable!(),
        })
}

/// Why a device/firmware pair is refused before anything is sent.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SelectError {
    #[error(
        "{vid:04x}:{pid:04x} is a bare FX2 (no EEPROM identity); the original would load the \
         service firmware PknInit.hex here, which this tool never does"
    )]
    BlankEeprom { vid: u16, pid: u16 },
    #[error("unloaded Pakon board with bcdDevice {0:#06x}: no firmware is known for it")]
    UnknownBoard(u16),
    #[error("{vid:04x}:{pid:04x} is not a scanner waiting for firmware")]
    NotUnloaded { vid: u16, pid: u16 },
    #[error(transparent)]
    Firmware(#[from] FirmwareCheck),
}

/// Cypress EZ-USB FX2 sample ID, also bound to the loader by the original INF.
const CYPRESS_EZUSB: (u16, u16) = (0x0547, 0x1002);

/// Firmware selection from what the boot ROM reports (the EEPROM header's VID/PID/DID; see
/// docs/design/loader.md §5): only a 0F05:F235 board whose `bcdDevice` maps to a known image,
/// and only that exact image.
pub fn select(
    vid: u16,
    pid: u16,
    bcd_device: u16,
    image: &Image,
) -> Result<&'static KnownFirmware, SelectError> {
    match DeviceState::classify(vid, pid, bcd_device) {
        Some(DeviceState::Unloaded {
            firmware: Some(_), ..
        }) => Ok(firmware::check(image, bcd_device)?),
        Some(DeviceState::Unloaded { firmware: None, .. }) => {
            Err(SelectError::UnknownBoard(bcd_device))
        }
        Some(DeviceState::BlankFx2) => Err(SelectError::BlankEeprom { vid, pid }),
        _ if (vid, pid) == CYPRESS_EZUSB => Err(SelectError::BlankEeprom { vid, pid }),
        _ => Err(SelectError::NotUnloaded { vid, pid }),
    }
}

/// The ID the firmware enumerates with after the load (0F05:F135 for Pakon7).
pub const ARRIVAL: (u16, u16) = (ids::PAKON_VID, ids::PID_F135);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ihex::parse_records;
    use std::path::PathBuf;

    /// The boot ROM and our stage-1 as seen from the bus: A0 always works on on-chip RAM and
    /// CPUCS, A3 only while the 8051 runs. Records every OUT transfer.
    #[derive(Default)]
    struct Fx2Model {
        mem: Vec<u8>,
        held: bool,
        sent: Vec<(u8, u16, Vec<u8>)>,
        fail_on: Option<(u8, u16)>,
        lose_a3: bool,
    }

    #[derive(Debug, thiserror::Error)]
    #[error("stall")]
    struct Stall;

    impl Fx2Model {
        fn new() -> Self {
            Fx2Model {
                mem: vec![0; 0x10000],
                ..Default::default()
            }
        }
    }

    impl Control for Fx2Model {
        type Error = Stall;
        fn vendor_out(&mut self, request: u8, value: u16, data: &[u8]) -> Result<(), Stall> {
            self.sent.push((request, value, data.to_vec()));
            if self.fail_on == Some((request, value)) {
                return Err(Stall);
            }
            match (request, value) {
                (REQ_A0, CPUCS) => self.held = data[0] & 1 == 1,
                (REQ_A0, CPUCS_AN21XX) => {}
                (REQ_A0, a) if a <= MAX_INTERNAL => {
                    self.mem[a as usize..][..data.len()].copy_from_slice(data)
                }
                (REQ_A3, _) if !self.held && self.lose_a3 => {}
                (REQ_A3, a) if !self.held => {
                    self.mem[a as usize..][..data.len()].copy_from_slice(data)
                }
                _ => return Err(Stall),
            }
            Ok(())
        }
        fn vendor_in(&mut self, request: u8, value: u16, len: u16) -> Result<Vec<u8>, Stall> {
            let a = if request == REQ_A0 { value & !1 } else { value } as usize;
            Ok(self.mem[a..a + len as usize].to_vec())
        }
    }

    fn original(name: &str) -> Option<String> {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../original/iso/fx35install/program files/Pakon/F-135/F135Driver")
            .join(name);
        match std::fs::read_to_string(&p) {
            Ok(t) => Some(t),
            Err(_) => {
                eprintln!(
                    "skipped: {} not present (needs the user's original/ copy)",
                    p.display()
                );
                None
            }
        }
    }

    /// (1) The plan for the real Pakon7.hex: the original's order and reset pairs, one
    /// transfer per record in file order on the right side of the split, and sending it to a
    /// model of the device leaves exactly the firmware image (plus stage-1 leftovers below
    /// 0x1000) in memory with the 8051 released.
    #[test]
    fn plan_for_pakon7() {
        let Some(text) = original("Pakon7.hex") else {
            return;
        };
        let recs = parse_records(&text).unwrap();
        let image = Image::parse(&text).unwrap();
        let p = plan(&recs, false);
        let out = |s: &Step| match &s.transfer {
            Transfer::Out {
                request,
                value,
                data,
            } => (*request, *value, data.clone()),
            Transfer::Verify { .. } => panic!("no reads without verify"),
        };
        let steps: Vec<_> = p.steps.iter().map(out).collect();
        let r = |hold: u8| {
            vec![
                (REQ_A0, CPUCS_AN21XX, vec![hold]),
                (REQ_A0, CPUCS, vec![hold]),
            ]
        };
        let s1 = stage1::records().len();
        let ext: Vec<_> = recs.iter().filter(|r| r.addr > MAX_INTERNAL).collect();
        let int: Vec<_> = recs.iter().filter(|r| r.addr <= MAX_INTERNAL).collect();
        assert_eq!((ext.len(), int.len()), (709, 19));
        assert_eq!(steps.len(), 4 + s1 + 2 + 709 + 2 + 19 + 4);
        assert_eq!(steps[..4], [r(1), r(1)].concat());
        assert_eq!(steps[4 + s1..6 + s1], r(0));
        let a3 = &steps[6 + s1..6 + s1 + 709];
        assert!(
            a3.iter()
                .zip(&ext)
                .all(|(s, r)| *s == (REQ_A3, r.addr, r.data.clone()))
        );
        assert_eq!(a3[0].1, 0x4639, "file order, not address order");
        assert_eq!(steps[715 + s1..717 + s1], r(1));
        let a0 = &steps[717 + s1..736 + s1];
        assert!(
            a0.iter()
                .zip(&int)
                .all(|(s, r)| *s == (REQ_A0, r.addr, r.data.clone()))
        );
        assert_eq!(steps[736 + s1..], [r(1), r(0)].concat());
        assert!(p.steps.iter().all(|s| match &s.transfer {
            Transfer::Out { data, .. } => data.len() <= 16,
            _ => true,
        }));

        let mut dev = Fx2Model::new();
        assert!(matches!(
            execute(&p, &mut dev, |_| {}),
            Ok(Started::Acknowledged)
        ));
        assert!(!dev.held);
        for seg in &image.segments {
            assert_eq!(dev.mem[seg.addr as usize..seg.end() as usize], seg.data[..]);
        }
        assert_eq!(
            dev.mem[0x80..0x104],
            stage1::CODE[..],
            "stage-1 code left in place, untouched by the firmware"
        );
    }

    /// (2) Selection takes the matching image only; PknInit, a mismatched board and a bare FX2
    /// are refused.
    #[test]
    fn firmware_selection() {
        let blank = Image::parse(":0300000002000AF1\n:00000001FF\n").unwrap();
        assert_eq!(
            select(0x04B4, 0x8613, 0, &blank),
            Err(SelectError::BlankEeprom {
                vid: 0x04B4,
                pid: 0x8613
            })
        );
        assert_eq!(
            select(0x0547, 0x1002, 0, &blank),
            Err(SelectError::BlankEeprom {
                vid: 0x0547,
                pid: 0x1002
            })
        );
        assert_eq!(
            select(0x0F05, 0xF235, 0xAA09, &blank),
            Err(SelectError::UnknownBoard(0xAA09))
        );
        assert_eq!(
            select(0x0F05, 0xF135, 0x0002, &blank),
            Err(SelectError::NotUnloaded {
                vid: 0x0F05,
                pid: 0xF135
            })
        );
        assert!(matches!(
            select(0x0F05, 0xF235, 0xAA07, &blank),
            Err(SelectError::Firmware(FirmwareCheck::Unknown(_)))
        ));
        let (Some(p7), Some(pkn)) = (original("Pakon7.hex"), original("PknInit.hex")) else {
            return;
        };
        let p7 = Image::parse(&p7).unwrap();
        assert_eq!(
            select(0x0F05, 0xF235, 0xAA07, &p7).unwrap().name,
            "Pakon7.hex"
        );
        assert!(matches!(
            select(0x0F05, 0xF235, 0xAA05, &p7),
            Err(SelectError::Firmware(FirmwareCheck::WrongBoard { .. }))
        ));
        let pkn = Image::parse(&pkn).unwrap();
        assert_eq!(
            select(0x0F05, 0xF235, 0xAA07, &pkn),
            Err(SelectError::Firmware(FirmwareCheck::PknInit))
        );
    }

    /// (3) A failure while the stage-1 runs puts the 8051 back into reset; no firmware byte
    /// goes to on-chip RAM and nothing releases the 8051 afterwards. A read-back mismatch does
    /// the same.
    #[test]
    fn abort_holds_8051_in_reset() {
        let recs = vec![
            Record {
                addr: 0x0000,
                data: vec![0x02, 0x20, 0x00],
            },
            Record {
                addr: 0x2000,
                data: vec![0x80, 0xFE],
            },
        ];
        let mut dev = Fx2Model {
            fail_on: Some((REQ_A3, 0x2000)),
            ..Fx2Model::new()
        };
        let err = execute(&plan(&recs, false), &mut dev, |_| {}).unwrap_err();
        assert!(matches!(
            err,
            LoadError::Transfer {
                phase: Phase::External,
                held: true,
                ..
            }
        ));
        assert!(dev.held);
        let tail = &dev.sent[dev.sent.len() - 3..];
        assert_eq!(tail[0], (REQ_A3, 0x2000, vec![0x80, 0xFE]));
        assert_eq!(
            tail[1..],
            [(REQ_A0, CPUCS_AN21XX, vec![1]), (REQ_A0, CPUCS, vec![1])]
        );
        assert_eq!(
            dev.mem[..3],
            [0x02, 0x00, 0x80],
            "only the stage-1 is in on-chip RAM"
        );

        // a stage-1 that acknowledges A3 but stores nothing: caught by --verify before start
        let mut dev = Fx2Model {
            lose_a3: true,
            ..Fx2Model::new()
        };
        let err = execute(&plan(&recs, true), &mut dev, |_| {}).unwrap_err();
        assert!(matches!(
            err,
            LoadError::Verify {
                phase: Phase::External,
                addr: 0x2000,
                held: true,
                ..
            }
        ));
        assert!(dev.held);
        assert_eq!(dev.mem[..3], [0x02, 0x00, 0x80]);
    }
}
