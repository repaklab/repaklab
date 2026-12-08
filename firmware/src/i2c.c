/* I2C master and the safety choke point (milestone F3). Written from docs/design/firmware.md sections 4, 5.5 and 5.6
 * and the FX2 TRM's description of the I2C controller (I2CS / I2DAT / I2CTL, polled).
 *
 * i2c_frame() is the only code that writes I2CS.START, so every frame on the wire passes frame_allowed() first:
 *   - write frames only to the PIC application addresses 0x40, 0x44, 0x20, 0x24, and the command byte (second byte
 *     after the address) never on the never-list; 0x97 is let through to PicM only (a RAM flag there);
 *   - reads only from those PIC addresses, or from the calibration EEPROM 0x52 right after an offset write;
 *   - EEPROM 0x52: a write frame is exactly the two offset bytes (no data byte can follow, so no write cycle);
 *   - every other address (boot EEPROM 0x50/0x51, PIC bootloaders 0x22/0x26/0x42/0x46, anything else): refused.
 * Release build: there is no other path and no switch. */
#include "fx2regs.h"
#include "i2c.h"

/* Every wait on the controller is bounded: 20 ms per byte phase (design 5.5) = 240000 instruction cycles at 48 MHz.
 * Poll counts from the loops SDCC 4.5.0 generates: wait_done() 26 cycles per poll, wait_stop() 20 (MOVX with the
 * default one-cycle stretch); firmware/test/test_relay.py measures both bounds in time (stuck-bus test). */
#define DONE_POLLS 9231u
#define STOP_POLLS 12000u

/* Command bytes that must never reach a PIC (host-stack.md section 7 F1-F3, F9; our host's FORBIDDEN_CMDS). */
static const __code u8 never_cmds[] = {
    0x01, 0x08, 0x0A, 0x0D, 0x10, 0x25, 0x92, 0x94, 0x96, 0x97, 0xD2, 0xDC, 0xDE, 0xDF,
};
#define PICM_RAM_FLAG_CMD 0x97 /* allowed to PicM only */

static __data u8 ee_offset_sent; /* 1 between an acknowledged EEPROM offset write and the next frame */

void i2c_init(void)
{
    I2CTL = 0x00; /* 100 kHz, no STOP interrupt: polled (design 5.5, 8.1) */
    ee_offset_sent = 0;
}

static u8 is_pic(u8 a)
{
    return a == I2C_PICL || a == I2C_PICM || a == I2C_PICL_F135 || a == I2C_PICM_F135;
}

/* The design 5.6 rules for one frame, before anything goes on the wire. 1 = allowed. */
static u8 frame_allowed(u8 addr8, volatile __xdata u8 *buf, u8 n)
{
    u8 a = addr8 & 0xFE, cmd, i;

    if (n == 0)
        return 0;
    if (a == I2C_CALEE) {
        if (addr8 & 1)
            return ee_offset_sent;            /* read: only straight after the offset write */
        return n == 2 && buf[0] < (CALEE_SIZE >> 8); /* the two offset bytes and nothing else */
    }
    if (!is_pic(a))
        return 0;
    if (addr8 & 1)
        return 1; /* a read: the PIC only sends */
    if (n < 2)
        return 0;
    cmd = buf[1];
    if (cmd == PICM_RAM_FLAG_CMD && (a == I2C_PICM || a == I2C_PICM_F135))
        return 1;
    for (i = 0; i < sizeof never_cmds; i++)
        if (cmd == never_cmds[i])
            return 0;
    return 1;
}

/* Wait for DONE of the current byte. 0, or I2C_TIMEOUT on a bus error or after 20 ms. */
static u8 wait_done(void)
{
    u16 n = DONE_POLLS;
    u8 s;

    do {
        s = I2CS;
        if (s & bmI2C_BERR)
            return I2C_TIMEOUT;
        if (s & bmI2C_DONE)
            return 0;
    } while (--n);
    return I2C_TIMEOUT;
}

/* Wait until a requested STOP has gone out (STOP reads 0 again). 0, or I2C_TIMEOUT after 20 ms. */
static u8 wait_stop(void)
{
    u16 n = STOP_POLLS;

    do {
        if (!(I2CS & bmI2C_STOP))
            return 0;
    } while (--n);
    return I2C_TIMEOUT;
}

/* End the frame with a STOP and wait for it; an earlier error takes precedence. */
static u8 stop(u8 r)
{
    I2CS = bmI2C_STOP;
    if (wait_stop() && r == I2C_OK)
        r = I2C_TIMEOUT;
    return r;
}

/* I2CS is written whole, never read-modify-write: a write sets the one control bit wanted and writes 0 to the
 * others, so a LASTRD left from an earlier read cannot carry into the next frame, and a DONE/ACK value read back
 * is never written. START is only written when no STOP is pending. */
u8 i2c_frame(u8 addr8, volatile __xdata u8 *buf, u8 n)
{
    u8 i, r, ok;

    /* ---- choke point: nothing below runs for a refused frame */
    ok = frame_allowed(addr8, buf, n);
    ee_offset_sent = 0; /* an EEPROM read is allowed only as the very next frame after its offset write */
    if (!ok)
        return I2C_REFUSED;
    if (wait_stop())
        return I2C_TIMEOUT; /* the previous STOP never completed: do not start on a busy bus */

    I2CS = bmI2C_START;
    I2DAT = addr8;
    r = wait_done();
    if (r)
        return stop(r);
    if (!(I2CS & bmI2C_ACK))
        return stop(I2C_NAK);

    if (!(addr8 & 1)) {
        for (i = 0; i < n; i++) {
            I2DAT = buf[i];
            r = wait_done();
            if (r)
                return stop(r);
            if (!(I2CS & bmI2C_ACK))
                return stop(I2C_NAK);
        }
        r = stop(I2C_OK);
        if (r == I2C_OK && (addr8 & 0xFE) == I2C_CALEE)
            ee_offset_sent = 1; /* frame_allowed() let only the two offset bytes through */
        return r;
    }

    /* read: the master acknowledges every byte but the last (LASTRD), then STOP before the last I2DAT read */
    if (n == 1)
        I2CS = bmI2C_LASTRD;
    (void)I2DAT; /* starts the first byte */
    for (i = 0; i < n; i++) {
        r = wait_done();
        if (r)
            return stop(r);
        if (i == n - 1) {
            I2CS = bmI2C_STOP; /* before the read, so it starts no further byte */
            buf[i] = I2DAT;
        } else {
            if (i == n - 2)
                I2CS = bmI2C_LASTRD;
            buf[i] = I2DAT; /* also starts the next byte */
        }
    }
    if (wait_stop())
        return I2C_TIMEOUT;
    return I2C_OK;
}

u8 i2c_eeprom_read(u16 offset, volatile __xdata u8 *buf, u8 n)
{
    u8 r;

    buf[0] = (u8)(offset >> 8);
    buf[1] = (u8)offset;
    r = i2c_frame(I2C_CALEE, buf, 2);
    if (r)
        return r;
    return i2c_frame(I2C_CALEE | 1, buf, n);
}
