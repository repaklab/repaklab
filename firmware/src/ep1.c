/* EP1 command channel engine (milestones F2, F3). Written from docs/design/firmware.md sections 5.1-5.8 and 11 (I1).
 * One message per packet, one reply per message. The FX2's own node is address 0x10; every other address is
 * relayed to a PIC over I2C (F3), through the choke point in i2c.c.
 *
 * Stage builds (stage.h): without I2C (hw1, hw2) every relay is refused with 07 02 addr 02, nothing else happens;
 * without the GPIF (hw1) the local opcodes 0x84 and 0x8F are unknown opcodes (STATUS bit 5) and touch nothing. */
#include "fx2regs.h"
#include "stage.h"
#include "ep1.h"
#if FW_HAS_I2C
#include "i2c.h"
#endif
#if FW_HAS_GPIF
#include "gpif.h"
#endif

extern void delay_500us(void); /* crt0.asm: just over 0.5 ms */

#define EP1OUTBUF ((volatile __xdata u8 *)0xE780)
#define EP1INBUF ((volatile __xdata u8 *)0xE7C0)

#define FX2_NODE 0x10
#define MAX_LEN 33  /* len field: 1..33, so a packet is at most 35 bytes */
#define MAX_READ 30 /* N of a read, as the PIC protocol allows; the same limit is kept for the FX2 node */
#define MAX_WRITE 29 /* n of a PIC write: [n, cmd, d[n], CK] stays within the PIC's 32-byte frame */

/* host codes (design 5.2) */
#define CODE_OK 0
#define CODE_BAD 2
#define CODE_CHECKSUM 3
#define CODE_FRAMING 5
#define CODE_RESET 8

/* STATUS bits (design 5.4) */
#define ST_PIC_INT 0x80 /* PA0 low */
#define ST_UNKNOWN 0x20 /* last local opcode unknown */
#define ST_READ 0x08    /* last local command was a read */

static __data u8 status;
static __data u8 reply_pending;
static __bit ep6_stall_seen;     /* the EP6 stall watchdog fired: op 0x02 reports "ep 6 stall" (design 6.4) */
static __data u8 feat_lo, feat_hi; /* enabled optional features (0xC1) */
static __data u8 cnt_framing;
#if FW_HAS_I2C
static __data u8 cnt_nak, cnt_timeout, cnt_checksum; /* PIC relay errors (0xC2) */
#endif
static __xdata u8 outb[MAX_READ + 2]; /* output bytes of a local read */
#if FW_HAS_I2C
static __xdata u8 frame[MAX_WRITE + 3]; /* one I2C frame to or from a PIC (at most 32 bytes either way) */
#endif

static const __code u8 ident[] = FW_IDENT; /* local op 0x02; keep in step with FW_NAME_* (stage.h) */
static const __code u8 ident_stall[] = "ep 6 stall";

void ep1_note_ep6_stall(void)
{
    ep6_stall_seen = 1;
}

void ep1_engine_reset(void)
{
    reply_pending = 0;
    EP1OUTBC = 0; /* any write arms EP1 OUT */
}

/* PA0 is the PICs' shared open-drain interrupt line, low = pending. Pins are inputs until F4 configures them. */
static void sample_status(void)
{
    if (IOA & 0x01)
        status &= 0x7F;
    else
        status |= ST_PIC_INT;
}

static void send(u8 n)
{
    EP1INBC = n; /* commits the packet in EP1INBUF */
    reply_pending = 1;
}

static void reply_code(u8 addr, u8 code)
{
    EP1INBUF[0] = 0x07;
    EP1INBUF[1] = 0x02;
    EP1INBUF[2] = addr;
    EP1INBUF[3] = code;
    send(4);
}

/* Execute one local opcode. args points into the OUT buffer; out is zeroed by the caller (N bytes are returned). */
static void local_op(u8 op, volatile __xdata u8 *args, u8 nargs, u8 n)
{
    u8 i;

    switch (op) {
    case 0x00: /* echo the argument bytes */
        for (i = 0; i < n && i < nargs; i++)
            outb[i] = args[i];
        break;
    case 0x02: { /* identity string, NUL terminated if it fits; "ep 6 stall" once the watchdog fired */
        const __code u8 *s = ep6_stall_seen ? ident_stall : ident;
        for (i = 0; i < n && s[i]; i++)
            outb[i] = s[i];
        break;
    }
    case 0x03: /* version word 0x0F03 */
        if (n >= 1)
            outb[0] = 0x0F;
        if (n >= 2)
            outb[1] = 0x03;
        break;
    case 0x08: /* out[0] = 0: already zero */
        break;
#if FW_HAS_GPIF
    case 0x84: /* re-arm image capture (design 6.3), argument ignored; the reply follows the whole sequence */
        gpif_arm(0);
        status &= ~0x42; /* step 10: STATUS bits 1 and 6 (never set in the baseline) */
        break;
#endif
    case 0x85: /* clear STATUS; bit 7 is sampled again with the next reply */
        status = 0;
        break;
#if FW_HAS_GPIF
    case 0x8F: /* PA2: 0 = idle level, anything else = inverted idle level (design 7) */
        if (nargs >= 1)
            pins_pa2(args[0]);
        break;
#endif
    case 0xC0: /* identity and capabilities (I1) */
        outb[0] = 'P';
        outb[1] = 'X';
        outb[2] = FW_NAME_MAJOR;
        outb[3] = FW_NAME_MINOR;
        outb[4] = FW_CAPS & 0xFF;
        outb[5] = FW_CAPS >> 8;
        outb[6] = feat_lo;
        outb[7] = feat_hi;
        break;
    case 0xC1: /* enable optional features: only bits the build has */
        if (nargs >= 2) {
            feat_lo = args[0] & (FW_CAPS & 0xFF);
            feat_hi = args[1] & (FW_CAPS >> 8);
        }
        break;
    case 0xC2: /* counters: I2C NAK, I2C timeout, I2C checksum, GPIF re-triggers (wrapping), EP6 full (not yet),
                * EP1 framing; then PA2's boot level (0/1, design 18 q1) */
#if FW_HAS_I2C
        outb[0] = cnt_nak;
        outb[1] = cnt_timeout;
        outb[2] = cnt_checksum;
#endif
#if FW_HAS_GPIF
        outb[3] = gpif_retrig;
#endif
        outb[5] = cnt_framing;
#if FW_HAS_GPIF
        outb[6] = pa2_idle;
#endif
        break;
    default:
        status |= ST_UNKNOWN;
        break;
    }
}

/* The FX2's own node. buf = the received message, type = buf[0], len = buf[1]. */
static void node_fx2(volatile __xdata u8 *buf)
{
    u8 type = buf[0], len = buf[1], i, n;

    sample_status();
    if (type == 3) {
        if (len != 1) {
            reply_code(FX2_NODE, CODE_BAD);
            return;
        }
        EP1INBUF[0] = 0x03;
        EP1INBUF[1] = 0x02;
        EP1INBUF[2] = FX2_NODE;
        EP1INBUF[3] = status;
        send(4);
        return;
    }
    /* types 1, 2, 4: [H][op][args...], H & 0x3F = N */
    if (len < 3 || (type != 2 && len != 3)) {
        reply_code(FX2_NODE, CODE_BAD);
        return;
    }
    n = buf[3] & 0x3F;
    if (type == 1 && n > MAX_READ) {
        reply_code(FX2_NODE, CODE_BAD);
        return;
    }
    for (i = 0; i < sizeof outb; i++)
        outb[i] = 0;
    if (type == 1)
        status |= ST_READ;
    else
        status &= ~ST_READ;
    local_op(buf[4], buf + 5, len - 3, n);
    sample_status();
    if (type == 1) {
        EP1INBUF[0] = 0x01;
        EP1INBUF[1] = n + 2;
        EP1INBUF[2] = FX2_NODE;
        EP1INBUF[3] = status;
        for (i = 0; i < n; i++)
            EP1INBUF[4 + i] = outb[i];
        send(n + 4);
    } else {
        reply_code(FX2_NODE, CODE_OK);
    }
}

#if !FW_HAS_I2C
/* Stage builds without I2C: every relay gets the design 5.6 refusal, 07 02 addr 02; nothing else happens. */
static void node_pic(volatile __xdata u8 *buf)
{
    reply_code(buf[2], CODE_BAD);
}
#else
static void count(__data u8 *c)
{
    if (*c != 0xFF)
        (*c)++;
}

/* Map an i2c_frame() result to a host code and count it (0xC2). */
static u8 i2c_code(u8 r)
{
    if (r == I2C_NAK)
        count(&cnt_nak);
    else if (r == I2C_TIMEOUT)
        count(&cnt_timeout);
    return r; /* I2C_OK 0, I2C_NAK 1, I2C_REFUSED 2, I2C_TIMEOUT 9 are the host codes (design 5.2) */
}

/* Relay to a PIC (design 5.5). The firmware adds the checksum and interprets no PIC command; every frame goes
 * through i2c_frame(), whose choke point (design 5.6) refuses forbidden addresses and commands with nothing on
 * the wire: the reply is then 07 02 addr 02. */
static void node_pic(volatile __xdata u8 *buf)
{
    u8 type = buf[0], len = buf[1], addr = buf[2], n, cmd, i, sum, r;

    if (addr & 1) { /* the direction bit is the firmware's */
        reply_code(addr, CODE_BAD);
        return;
    }
    if (type == 3) { /* STATUS: read the header byte */
        if (len != 1) {
            reply_code(addr, CODE_BAD);
            return;
        }
        r = i2c_code(i2c_frame(addr | 1, frame, 1));
        if (r) {
            reply_code(addr, r);
            return;
        }
        EP1INBUF[0] = 0x03;
        EP1INBUF[1] = 0x02;
        EP1INBUF[2] = addr;
        EP1INBUF[3] = frame[0];
        send(4);
        return;
    }
    if (len < 3) {
        reply_code(addr, CODE_BAD);
        return;
    }
    n = buf[3];
    cmd = buf[4];
    if (type == 1) { /* READ: query write [N|0x80, cmd, CK], 0.5 ms, read [H', d[N], CK'] */
        if (len != 3 || n < 1 || n > MAX_READ) {
            reply_code(addr, CODE_BAD);
            return;
        }
        frame[0] = n | 0x80;
        frame[1] = cmd;
        frame[2] = ~(u8)(addr + frame[0] + cmd);
        r = i2c_code(i2c_frame(addr, frame, 3));
        if (r) {
            reply_code(addr, r);
            return;
        }
        delay_500us();
        r = i2c_code(i2c_frame(addr | 1, frame, n + 2));
        if (r) {
            reply_code(addr, r);
            return;
        }
        sum = 0;
        for (i = 0; i <= n; i++)
            sum += frame[i];
        if ((u8)~sum != frame[n + 1]) {
            count(&cnt_checksum);
            reply_code(addr, CODE_CHECKSUM);
            return;
        }
        EP1INBUF[0] = 0x01;
        EP1INBUF[1] = n + 2;
        EP1INBUF[2] = addr;
        for (i = 0; i <= n; i++)
            EP1INBUF[3 + i] = frame[i];
        send(n + 4);
        return;
    }
    /* WRITE [n, cmd, d[n], CK] (n 1..29, n = the data bytes present) or COMMAND [0, cmd, CK] (len 3, header 0) */
    if (type == 2 ? (n < 1 || n > MAX_WRITE || len != (u8)(n + 3)) : (len != 3 || n != 0)) {
        reply_code(addr, CODE_BAD);
        return;
    }
    sum = addr;
    for (i = 0; i < n + 2; i++) {
        frame[i] = buf[3 + i];
        sum += frame[i];
    }
    frame[n + 2] = ~sum;
    reply_code(addr, i2c_code(i2c_frame(addr, frame, n + 3)));
}
#endif

static void process(void)
{
    volatile __xdata u8 *buf = EP1OUTBUF;
    u8 cnt = EP1OUTBC, type, len, addr;

    if (cnt < 3 || buf[1] == 0 || buf[1] > MAX_LEN || cnt != (u8)(buf[1] + 2)) {
        if (cnt_framing != 0xFF)
            cnt_framing++;
        reply_code(cnt >= 3 ? buf[2] : 0, CODE_FRAMING);
        return;
    }
    type = buf[0];
    len = buf[1];
    addr = buf[2];
    (void)len;
    if (type == 6 || type == 8) { /* engine reset requests: acknowledged */
        reply_code(addr, CODE_RESET);
        return;
    }
    if (type < 1 || type > 4) { /* 0, 5, 7 and above */
        reply_code(addr, CODE_BAD);
        return;
    }
    if (addr == FX2_NODE)
        node_fx2(buf);
    else
        node_pic(buf);
}

void ep1_poll(void)
{
    if (reply_pending) {
        if (EP1INCS & 0x02) /* BUSY: the host has not taken the reply yet; OUT stays unarmed (NAK) */
            return;
        reply_pending = 0;
        EP1OUTBC = 0; /* re-arm for the next message */
        return;
    }
    if (!(EP1OUTCS & 0x02)) /* BUSY clear: a packet is in the buffer */
        process();
}
