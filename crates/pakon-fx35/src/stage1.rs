//! Our own stage-1 loader: a small 8051 program that adds vendor request `0xA3` (read/write
//! any XDATA address) to the FX2 while the boot ROM's `0xA0` still handles on-chip RAM and
//! `CPUCS`. The loader runs it to place firmware bytes above 0x1B3F (docs/design/loader.md §4).
//!
//! Written for this project from the documented behaviour (docs/re/fx2-firmware.md §9.1), not
//! derived from the vendor's stage-1. It implements nothing but `0xA3`:
//!
//! * `bmRequestType 0x40, bRequest 0xA3, wValue = XDATA address, wLength 1..=64`: copy the
//!   data stage to `wValue..`, then complete the status stage (HSNAK).
//! * `bmRequestType 0xC0`, same fields: return `wLength` bytes read from `wValue..` (used only by
//!   `--verify`).
//! * `wLength 0`: acknowledge without writing.
//! * Anything else is left alone: no stall, no answer. The loader never sends anything else
//!   while the stage-1 runs. There is no EEPROM or I2C code of any kind.
//!
//! It runs with interrupts off (the reset state) and polls `USBIRQ.SUDAV`, so it needs no
//! interrupt vectors. It never touches `USBCS`, so `RENUM` stays 0 and the USB core keeps
//! answering standard requests and `0xA0`. It does not clear `SUDAV` before it starts polling,
//! so a SETUP that arrives before the 8051 runs is still served (no delay needed after the
//! release).
//!
//! Layout mirrors the vendor's: `LJMP 0080h` at the reset vector, code at 0x0080..0x0103. That
//! is below 0x1000, so the firmware's `0xA0` pass overwrites only the vector, and the leftover
//! bytes sit where the vendor's stage-1 also leaves code. The firmware does not read them
//! (emulator, docs/design/loader.md §4.3). Registers used: R2..R6 of bank 0, DPTR0/DPTR1, DPS.
//!
//! The logic is that of the experimental stub that wrote and read back all 10,128 external
//! bytes of Pakon7 on real hardware (docs/re/fx2-firmware.md §9.3), moved from 0x0000 to 0x0080.
//! The bytes are hand-assembled; the listing below was cross-checked with ASEM-51 V1.3 (same
//! bytes). Branch offsets are relative to the next instruction.

use crate::ihex::{MAX_RECORD, Record};

/// Where [`CODE`] goes; [`RESET_VECTOR`] jumps there.
pub const ORIGIN: u16 = 0x0080;

/// `LJMP 0080h` at 0x0000.
pub const RESET_VECTOR: [u8; 3] = [0x02, 0x00, 0x80];

#[rustfmt::skip]
pub const CODE: &[u8] = &[
    // loop:  wait for a SETUP packet
    0x90, 0xE6, 0x5D,   // 0080  MOV  DPTR,#USBIRQ
    0xE0,               // 0083  MOVX A,@DPTR
    0x30, 0xE0, 0xF9,   // 0084  JNB  ACC.0,loop          ; SUDAV clear: keep polling
    0x74, 0x01,         // 0087  MOV  A,#01h
    0xF0,               // 0089  MOVX @DPTR,A             ; clear SUDAV (write 1)
    // decode SETUPDAT
    0x90, 0xE6, 0xB8,   // 008A  MOV  DPTR,#SETUPDAT
    0xE0,               // 008D  MOVX A,@DPTR             ; bmRequestType
    0xFD,               // 008E  MOV  R5,A                ; keep it: bit 7 = direction
    0x54, 0x7F,         // 008F  ANL  A,#7Fh
    0xB4, 0x40, 0xEC,   // 0091  CJNE A,#40h,loop         ; vendor, to device: 0x40 or 0xC0
    0xA3,               // 0094  INC  DPTR
    0xE0,               // 0095  MOVX A,@DPTR             ; bRequest
    0xB4, 0xA3, 0xE7,   // 0096  CJNE A,#0A3h,loop
    0xA3,               // 0099  INC  DPTR
    0xE0,               // 009A  MOVX A,@DPTR             ; wValueL
    0xFA,               // 009B  MOV  R2,A
    0xA3,               // 009C  INC  DPTR
    0xE0,               // 009D  MOVX A,@DPTR             ; wValueH
    0xFB,               // 009E  MOV  R3,A
    0xA3, 0xA3, 0xA3,   // 009F  INC  DPTR (x3)           ; skip wIndex, to wLengthL
    0xE0,               // 00A2  MOVX A,@DPTR             ; wLengthL
    0xFC,               // 00A3  MOV  R4,A
    0xA3,               // 00A4  INC  DPTR
    0xE0,               // 00A5  MOVX A,@DPTR             ; wLengthH
    0x70, 0xD8,         // 00A6  JNZ  loop                ; >= 256 bytes: not ours
    0xEC,               // 00A8  MOV  A,R4
    0x60, 0x50,         // 00A9  JZ   ack                 ; no data stage
    0xB4, 0x41, 0x00,   // 00AB  CJNE A,#41h,$+3          ; C = (wLength < 65)
    0x50, 0xD0,         // 00AE  JNC  loop                ; > 64 bytes: not ours
    0xED,               // 00B0  MOV  A,R5
    0x20, 0xE7, 0x28,   // 00B1  JB   ACC.7,read          ; device-to-host
    // write: arm EP0 for the OUT data stage and wait for it
    0x90, 0xE6, 0x8A,   // 00B4  MOV  DPTR,#EP0BCH
    0xE4,               // 00B7  CLR  A
    0xF0,               // 00B8  MOVX @DPTR,A             ; EP0BCH = 0
    0xA3,               // 00B9  INC  DPTR
    0xF0,               // 00BA  MOVX @DPTR,A             ; EP0BCL = 0: arms EP0 OUT
    0x90, 0xE6, 0xA0,   // 00BB  MOV  DPTR,#EP0CS
    0xE0,               // 00BE  MOVX A,@DPTR             ; busy:
    0x20, 0xE1, 0xFC,   // 00BF  JB   ACC.1,busy          ; wait while EP0CS.BUSY
    0x90, 0xE6, 0x8B,   // 00C2  MOV  DPTR,#EP0BCL
    0xE0,               // 00C5  MOVX A,@DPTR             ; bytes actually received
    0xFC,               // 00C6  MOV  R4,A
    0x60, 0x32,         // 00C7  JZ   ack
    // copy EP0BUF -> XDATA[wValue], DPTR0 = source, DPTR1 = destination
    0x90, 0xE7, 0x40,   // 00C9  MOV  DPTR,#EP0BUF        ; DPS = 0 here, so this sets DPTR0
    0x8A, 0x84,         // 00CC  MOV  DPL1,R2
    0x8B, 0x85,         // 00CE  MOV  DPH1,R3
    0xE0,               // 00D0  MOVX A,@DPTR             ; copy:
    0xA3,               // 00D1  INC  DPTR
    0x05, 0x86,         // 00D2  INC  DPS                 ; -> DPTR1 (only bit 0 matters)
    0xF0,               // 00D4  MOVX @DPTR,A
    0xA3,               // 00D5  INC  DPTR
    0x05, 0x86,         // 00D6  INC  DPS                 ; -> DPTR0
    0xDC, 0xF6,         // 00D8  DJNZ R4,copy
    0x80, 0x1F,         // 00DA  SJMP ack
    // read: copy XDATA[wValue] -> EP0BUF, DPTR1 = source, DPTR0 = destination
    0xEC,               // 00DC  MOV  A,R4                ; read:
    0xFE,               // 00DD  MOV  R6,A                ; length, for EP0BCL
    0x90, 0xE7, 0x40,   // 00DE  MOV  DPTR,#EP0BUF        ; DPS = 0: DPTR0
    0x8A, 0x84,         // 00E1  MOV  DPL1,R2
    0x8B, 0x85,         // 00E3  MOV  DPH1,R3
    0x05, 0x86,         // 00E5  INC  DPS                 ; -> DPTR1
    0xE0,               // 00E7  MOVX A,@DPTR             ; rcopy:
    0xA3,               // 00E8  INC  DPTR
    0x05, 0x86,         // 00E9  INC  DPS                 ; -> DPTR0
    0xF0,               // 00EB  MOVX @DPTR,A
    0xA3,               // 00EC  INC  DPTR
    0x05, 0x86,         // 00ED  INC  DPS                 ; -> DPTR1
    0xDC, 0xF6,         // 00EF  DJNZ R4,rcopy
    0x05, 0x86,         // 00F1  INC  DPS                 ; back to DPTR0
    0x90, 0xE6, 0x8A,   // 00F3  MOV  DPTR,#EP0BCH
    0xE4,               // 00F6  CLR  A
    0xF0,               // 00F7  MOVX @DPTR,A             ; EP0BCH = 0
    0xA3,               // 00F8  INC  DPTR
    0xEE,               // 00F9  MOV  A,R6
    0xF0,               // 00FA  MOVX @DPTR,A             ; EP0BCL = length: sends the IN data
    // ack: finish the status stage
    0x90, 0xE6, 0xA0,   // 00FB  MOV  DPTR,#EP0CS         ; ack:
    0x74, 0x80,         // 00FE  MOV  A,#80h
    0xF0,               // 0100  MOVX @DPTR,A             ; HSNAK
    0x02, 0x00, 0x80,   // 0101  LJMP loop                ; out of SJMP range
];

/// Largest `wLength` the stage-1 serves (one EP0 packet).
pub const MAX_TRANSFER: usize = 64;

/// The stage-1 as hex-style records: the reset vector, then [`CODE`] in pieces of at most
/// [`MAX_RECORD`] bytes, in address order. These are what the loader sends with `0xA0`.
pub fn records() -> Vec<Record> {
    let mut out = vec![Record {
        addr: 0x0000,
        data: RESET_VECTOR.to_vec(),
    }];
    for (i, piece) in CODE.chunks(MAX_RECORD).enumerate() {
        out.push(Record {
            addr: ORIGIN + (i * MAX_RECORD) as u16,
            data: piece.to_vec(),
        });
    }
    out
}

/// Intel HEX of the stage-1 (for the emulator and for review).
pub fn to_hex() -> String {
    use crate::ihex::{Image, Segment};
    Image {
        segments: vec![
            Segment {
                addr: 0,
                data: RESET_VECTOR.to_vec(),
            },
            Segment {
                addr: ORIGIN,
                data: CODE.to_vec(),
            },
        ],
    }
    .to_hex()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Instruction length of the opcodes this program uses (anything else is a typo).
    fn len(op: u8) -> usize {
        match op {
            0x90 | 0x30 | 0x20 | 0xB4 | 0x02 => 3,
            0x74 | 0x54 | 0x70 | 0x60 | 0x50 | 0x8A | 0x8B | 0x05 | 0xDC | 0x80 => 2,
            0xE0 | 0xF0 | 0xA3 | 0xFA | 0xFB | 0xFC | 0xFD | 0xFE | 0xEC | 0xED | 0xEE | 0xE4 => 1,
            other => panic!("unexpected opcode {other:#04x}"),
        }
    }

    /// The code decodes into whole instructions, every relative branch and LJMP (including the
    /// reset vector) lands on an instruction start inside the code, and it stays below 0x1000
    /// (the firmware's descriptors) and far below the 0xA3 split at 0x1B40.
    #[test]
    fn assembles_and_branches_land_on_instructions() {
        let mut starts = Vec::new();
        let mut pc = 0;
        while pc < CODE.len() {
            starts.push(ORIGIN as usize + pc);
            pc += len(CODE[pc]);
        }
        assert_eq!(pc, CODE.len(), "last instruction runs past the end");
        let ljmp = |at: &[u8]| u16::from_be_bytes([at[1], at[2]]) as usize;
        assert!(starts.contains(&ljmp(&RESET_VECTOR)), "reset vector");
        for &at in &starts {
            let i = at - ORIGIN as usize;
            let rel = match CODE[i] {
                0x30 | 0x20 | 0xB4 => Some(CODE[i + 2]),
                0x70 | 0x60 | 0x50 | 0xDC | 0x80 => Some(CODE[i + 1]),
                _ => None,
            };
            if let Some(rel) = rel {
                let target = (at + len(CODE[i])) as isize + rel as i8 as isize;
                assert!(
                    starts.contains(&(target as usize)),
                    "branch at {at:#06x} to {target:#06x}"
                );
            }
            if CODE[i] == 0x02 {
                assert!(starts.contains(&ljmp(&CODE[i..])), "LJMP at {at:#06x}");
            }
        }
        assert_eq!(ORIGIN as usize + CODE.len(), 0x0104);
        let recs = records();
        assert_eq!(recs.len(), 1 + CODE.len().div_ceil(MAX_RECORD));
        assert!(
            recs.iter()
                .all(|r| r.data.len() <= MAX_RECORD && r.addr as usize + r.data.len() <= 0x1000)
        );
    }
}
