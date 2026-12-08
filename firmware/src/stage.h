/* Build stages (docs/design/firmware.md section 16). build.py --stage passes -DFW_STAGE=1 (hw1) or 2 (hw2); the
 * release build passes nothing and gets the full image. Excluded parts are not compiled in at all: build.py also
 * leaves gpif.c (hw1) and i2c.c (hw1, hw2) out of the link, and assembles crt0.asm with FW_NO_GPIF for hw1.
 *
 *   hw1  "local only": enumeration, EP0, the EP1 engine, the FX2 node 0x10. No I2C, no pin set-up, no IFCLK, no
 *        GPIF/FIFO interface set-up: the board stays as the boot ROM left it.
 *   hw2  hw1 + pins, IFCLK, GPIF and the arm sequence (design 6, 7), still no I2C.
 *   full everything (the release image, firmware/pakon-fx35-fw.hex).
 *
 * Without I2C every relay (any address other than 0x10) is refused with 07 02 addr 02 (code 2, the design 5.6
 * refusal), and the vendor requests A4/A9 STALL. Each stage build enumerates with its own bcdDevice. */
#ifndef STAGE_H
#define STAGE_H

#ifndef FW_STAGE
#define FW_STAGE 3
#endif

#define FW_HAS_GPIF (FW_STAGE >= 2) /* pins, IFCLK, GPIF, the EP6 FIFO interface, local ops 0x84/0x8F */
#define FW_HAS_I2C (FW_STAGE >= 3)  /* I2C master, PIC relay, calibration-EEPROM reads (A4/A9) */

/* bcdDevice low byte: the release's firmware version (BCD), or 0xF1/0xF2 for the bring-up builds (never a BCD
 * version, so a bring-up image can never be mistaken for a release). */
#if FW_STAGE == 1
#define FW_BCD_LO 0xF1
#define FW_IDENT "pakon-fx35-fw 0.2 hw1"
#elif FW_STAGE == 2
#define FW_BCD_LO 0xF2
#define FW_IDENT "pakon-fx35-fw 0.2 hw2"
#else
#define FW_BCD_LO FW_VERSION_BCD
#define FW_IDENT "pakon-fx35-fw 0.2"
#endif

#endif
