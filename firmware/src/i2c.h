/* I2C master and the safety choke point (docs/design/firmware.md sections 5.5, 5.6 and 4). */
#ifndef I2C_H
#define I2C_H

#include "fx2regs.h"

/* results of i2c_frame() */
#define I2C_OK 0
#define I2C_NAK 1      /* the slave did not acknowledge (address or data byte) */
#define I2C_REFUSED 2  /* the choke point refused the frame: nothing went on the wire */
#define I2C_TIMEOUT 9  /* a byte phase or the STOP did not complete in time, or a bus error */

/* 8-bit address bytes (7-bit address << 1); bit 0 = read */
#define I2C_PICL 0x40   /* F-135 Plus */
#define I2C_PICM 0x44
#define I2C_PICL_F135 0x20 /* F-135 */
#define I2C_PICM_F135 0x24
#define I2C_CALEE 0xA4  /* calibration EEPROM, 7-bit 0x52 (24Cxx-class, two-byte word address) */

#define CALEE_SIZE 0x2000 /* offsets 0x0000-0x1FFF */

void i2c_init(void);

/* The only function that puts anything on the I2C bus. addr8 = 8-bit address byte (bit 0 set = read).
 * Write: sends buf[0..n-1] after the address. Read: receives n (>= 1) bytes into buf.
 * Checks the frame against the design 5.6 rules before the START; returns I2C_REFUSED with the bus untouched. */
u8 i2c_frame(u8 addr8, volatile __xdata u8 *buf, u8 n);

/* Calibration EEPROM read (design 4): offset write [offH, offL] to 0x52, STOP, then a read of n bytes. */
u8 i2c_eeprom_read(u16 offset, volatile __xdata u8 *buf, u8 n);

#endif
