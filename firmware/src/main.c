/* Repak Lab's own FX2 firmware: start-up in the order of design section 8, endpoint configuration, EP0 standard
 * and vendor requests, renumeration, suspend, the EP6 stall watchdog and the main loop. Written from
 * docs/design/firmware.md (sections 3, 4, 6, 7, 8).
 *
 * USB events and the I2C master are polled; the only interrupts are GPIFDONE (INT4, the image path's re-trigger,
 * crt0.asm) and the resume interrupt that ends a suspend.
 *
 * Bring-up stage builds (stage.h, design 16): hw1 leaves out I2C and everything of sections 6 and 7 (pins, IFCLK,
 * GPIF, the EP6 FIFO interface, INT4); hw2 leaves out I2C only. */
#include "fx2regs.h"
#include "descr.h"
#include "stage.h"
#include "ep1.h"
#if FW_HAS_I2C
#include "i2c.h"
#endif
#if FW_HAS_GPIF
#include "gpif.h"
#endif

extern void delay_1ms(void);
extern void syncdelay(void); /* crt0.asm: a few cycles' pause, TRM "SYNCDELAY" between some register writes */

#define RENUM_DISCONNECT_MS 3000 /* design section 8 step 9 */

static u8 config_value;   /* current configuration: 0 or 1 */
static u8 remote_wakeup;  /* DEVICE_REMOTE_WAKEUP feature, declared in the descriptor, never used */
#if FW_HAS_I2C
static u8 ee_selected;    /* vendor A4 0x00A5 seen: A9 may read the calibration EEPROM */
#endif

#define SYNCDELAY syncdelay()

static void ep_toggle_reset(u8 tog) /* tog = endpoint number | (IN ? bmTOG_IN : 0) */
{
    TOGCTL = tog;
    TOGCTL = tog | bmTOG_R;
}

/* Endpoint configuration and FIFO reset (design section 3.2; the GPIF-related registers wait for F4). */
static void endpoints_init(void)
{
    REVCTL = 0x02;     /* DYN_OUT = 1, ENH_PKT = 0 */
    SYNCDELAY;
    EP1OUTCFG = 0xA0;  /* valid, bulk */
    EP1INCFG = 0xA0;
    EP2CFG = 0x00;     /* unused */
    EP4CFG = 0x00;
    EP8CFG = 0x00;
    EP6CFG = 0xE0;     /* valid, IN, bulk, 512 bytes, quad buffered */
    SYNCDELAY;
    FIFORESET = 0x80;  /* NAK all, then reset each FIFO, then release */
    SYNCDELAY;
    FIFORESET = 0x02;
    SYNCDELAY;
    FIFORESET = 0x04;
    SYNCDELAY;
    FIFORESET = 0x06;
    SYNCDELAY;
    FIFORESET = 0x08;
    SYNCDELAY;
    FIFORESET = 0x00;
    SYNCDELAY;
#if FW_HAS_GPIF /* the EP6 side of the GPIF/FIFO interface (design 6.1 step 13); hw1 leaves it as the boot ROM did */
    EP6FIFOCFG = 0x4D; /* INFM1, AUTOIN, ZEROLENIN, WORDWIDE */
    SYNCDELAY;
    GPIFREADYCFG = 0x60; /* design 6.1 step 13: INTRDY = 0, SAS = 1, TCXRDY5 = 1 */
    EP6AUTOINLENH = 0x02; /* 512-byte automatic packets */
    SYNCDELAY;
    EP6AUTOINLENL = 0x00;
    SYNCDELAY;
    EP6GPIFPFSTOP = 0x00; /* the GPIF does not stop on the programmable flag */
    SYNCDELAY;
#endif
    /* EP6GPIFFLGSEL and EP6FIFOPFH/L are left at their power-on values, as the original leaves them (design 3.2):
     * neither the boot ROM nor the loader touches them, so they hold the same values under either firmware. */
}

/* GPIFDONE on INT4 (design 8.1), highest priority of ours; and the resume interrupt that ends a suspend. */
static void interrupts_init(void)
{
#if FW_HAS_GPIF
    INTSETUP = bmINT4SRC; /* INT4 from the FIFO/GPIF block, no autovectoring (one source) */
    GPIFIRQ = 0x03;       /* drop stale GPIFDONE/GPIFWF requests */
    EXIF &= ~0x40;
    GPIFIE = 0x01;        /* GPIFDONE only; GPIFWF is not used by waveform 0 */
    EIP |= 0x04;          /* PX4: high priority */
    EIE |= 0x04;          /* EX4 */
#endif
    ERESI = 1;
}

/* Bus suspend (design 8.2): enter the FX2's low-power suspend as the original does. Clear the wake-up source
 * flags, request suspend, and idle the 8051; the oscillator stops (so does IFCLK; the PICs keep running) until
 * the host resumes, when the resume interrupt (vector 0x33) ends the idle and the main loop continues. */
static void suspend(void)
{
    WAKEUPCS |= 0xC0;
    SUSPEND = 0;
    PCON |= 0x01;
}

/* Disconnect for about 3 s and come back as the F135 device; the boot-ROM identity goes away. */
static void renumerate(void)
{
    u16 ms;
    USBCS |= bmDISCON | bmRENUM;
    for (ms = 0; ms < RENUM_DISCONNECT_MS; ms++)
        delay_1ms();
    USBIRQ = 0xFF; /* drop anything left over */
    USBCS &= ~bmDISCON;
}

/* ---- EP0 ---------------------------------------------------------------------------------------------- */

static void ep0_stall(void) { EP0CS = bmEPSTALL; }
static void ep0_ack(void) { EP0CS = bmHSNAK; }

/* Send n (1 or 2) bytes from the EP0 buffer to the host. */
static void ep0_reply(u8 b0, u8 b1, u8 n)
{
    EP0BUF[0] = b0;
    EP0BUF[1] = b1;
    EP0BCH = 0;
    EP0BCL = n;
}

/* Status/halt register and toggle-control value for an endpoint address; 0 for an endpoint we do not have. */
static volatile __xdata u8 *ep_cs(u8 addr, __data u8 *tog)
{
    switch (addr) {
    case 0x00: case 0x80: *tog = 0; return &EP0CS;
    case 0x01: *tog = 0x01; return &EP1OUTCS;
    case 0x81: *tog = 0x11; return &EP1INCS;
    case 0x86: *tog = 0x16; return &EP6CS;
    }
    return 0;
}

static void set_descriptor_pointer(u16 addr)
{
    SUDPTRH = (u8)(addr >> 8);
    SUDPTRL = (u8)addr; /* writing the low byte starts the transfer; the core limits it to wLength */
}

/* Returns 1 when handled. Descriptor lengths are taken from the descriptors themselves (SUDPTRCTL.SDPAUTO). */
static u8 get_descriptor(const __data u8 *s)
{
    u8 type = s[3], index = s[2];
    u8 hs = USBCS & bmHSM;
    u16 p;

    if (type == 1 && index == 0)
        p = DESC_DEVICE;
    else if (type == 6 && index == 0)
        p = DESC_QUALIFIER;
    else if (type == 2 && index == 0)
        p = hs ? DESC_CFG_HS : DESC_CFG_FS;
    else if (type == 7 && index == 0)
        p = hs ? DESC_OCFG_FS : DESC_OCFG_HS;
    else if (type == 3 && index < DESC_STRING_COUNT)
        p = (index == 0) ? DESC_STR0 : (index == 1) ? DESC_STR1 : (index == 2) ? DESC_STR2 : DESC_STR3;
    else
        return 0;
    set_descriptor_pointer(p);
    return 1;
}

/* Vendor requests (design 4): only A4 select with wValue 0x00A5 (calibration EEPROM, 16-bit offsets) and A9 IN
 * (read it). No EP0 OUT data path exists; everything else STALLs. Returns 1 when handled. */
static u8 vendor_request(const __data u8 *s)
{
#if !FW_HAS_I2C /* stage builds without I2C: no calibration EEPROM, every vendor request STALLs */
    (void)s;
    return 0;
#else
    u16 offset = s[2] | (u16)s[3] << 8;
    u8 n = s[6];

    if (s[0] == 0x40 && s[1] == 0xA4) {
        if (offset != 0x00A5 || s[6] || s[7])
            return 0;
        ee_selected = 1;
        return 1;
    }
    if (s[0] == 0xC0 && s[1] == 0xA9) {
        if (!ee_selected || s[7] || n == 0 || n > 64 || offset >= CALEE_SIZE || offset + n > CALEE_SIZE)
            return 0;
        if (i2c_eeprom_read(offset, EP0BUF, n) != I2C_OK)
            return 0; /* no acknowledge, bus error or timeout */
        EP0BCH = 0;
        EP0BCL = n;
        return 1;
    }
    return 0;
#endif
}

static void standard_request(void)
{
    __data u8 s[8];
    u8 i, tog, req, recip, ok = 0;
    volatile __xdata u8 *cs;

    for (i = 0; i < 8; i++)
        s[i] = SETUPDAT[i];
    req = s[1];
    recip = s[0] & 0x1F;

    if ((s[0] & 0x60) == 0x40) { /* vendor */
        if (vendor_request(s))
            ep0_ack();
        else
            ep0_stall();
        return;
    }
    if ((s[0] & 0x60) != 0) { /* class requests: none */
        ep0_stall();
        return;
    }

    switch (req) {
    case 0x00: /* GET_STATUS */
        if (!(s[0] & 0x80))
            break;
        if (recip == 0) {
            ep0_reply(remote_wakeup ? 0x02 : 0x00, 0, 2);
            ok = 1;
        } else if (recip == 1) {
            if (s[4] == 0 && config_value) {
                ep0_reply(0, 0, 2);
                ok = 1;
            }
        } else if (recip == 2) {
            cs = ep_cs(s[4], &tog);
            if (cs && ((s[4] & 0x7F) == 0 || config_value)) {
                ep0_reply(*cs & bmEPSTALL, 0, 2);
                ok = 1;
            }
        }
        break;

    case 0x01: /* CLEAR_FEATURE */
    case 0x03: /* SET_FEATURE */
        if (s[0] & 0x80)
            break;
        if (recip == 0 && s[2] == 1 && s[3] == 0) { /* DEVICE_REMOTE_WAKEUP */
            remote_wakeup = (req == 0x03);
            ok = 1;
        } else if (recip == 2 && s[2] == 0 && s[3] == 0) { /* ENDPOINT_HALT */
            cs = ep_cs(s[4], &tog);
            if (cs && ((s[4] & 0x7F) == 0 || config_value)) {
                if (req == 0x03) {
                    *cs |= bmEPSTALL;
                } else {
                    *cs &= ~bmEPSTALL;
                    if (tog) {
                        ep_toggle_reset(tog);
                        ep1_engine_reset();
                    }
                }
                ok = 1;
            }
        } /* TEST_MODE and anything else: STALL (open item for F2+) */
        break;

    case 0x05: /* SET_ADDRESS: done by the FX2 core */
        ok = 1;
        break;

    case 0x06: /* GET_DESCRIPTOR */
        if (s[0] == 0x80)
            ok = get_descriptor(s);
        break;

    case 0x08: /* GET_CONFIGURATION */
        if (s[0] == 0x80) {
            ep0_reply(config_value, 0, 1);
            ok = 1;
        }
        break;

    case 0x09: /* SET_CONFIGURATION */
        if (s[0] == 0x00 && s[2] <= 1 && s[3] == 0) {
            config_value = s[2];
            ep_toggle_reset(0x01); /* EP1 OUT, EP1 IN, EP6 IN back to DATA0 (USB 2.0 section 9.4.5) */
            ep_toggle_reset(0x11);
            ep_toggle_reset(0x16);
            ep1_engine_reset();
            ok = 1;
        }
        break;

    case 0x0A: /* GET_INTERFACE: one interface, alternate setting 0 */
        if (s[0] == 0x81 && s[4] == 0 && config_value) {
            ep0_reply(0, 0, 1);
            ok = 1;
        }
        break;

    case 0x0B: /* SET_INTERFACE */
        if (s[0] == 0x01 && s[4] == 0 && s[2] == 0 && config_value)
            ok = 1;
        break;

    default: /* SET_DESCRIPTOR, SYNCH_FRAME and unknown numbers */
        break;
    }

    if (ok)
        ep0_ack();
    else
        ep0_stall();
}

/* Not named "main": SDCC would then link its own start-up code (and our crt0 provides ours). */
void fw_main(void)
{
    u8 irq;

#if FW_HAS_GPIF
    u8 i;
#endif

    /* design section 8, steps 1-9 in order */
    config_value = 0;
    remote_wakeup = 0;
#if FW_HAS_I2C
    ee_selected = 0;
#endif
#if FW_HAS_GPIF
    gpif_arming = 1; /* until the boot arm: GPIFDONE does not re-trigger */
#endif
#if FW_HAS_I2C
    i2c_init();      /* step 1: I2C driver idle, 100 kHz; interrupts on (sources enabled in step 4) */
#endif
    EA = 1;

    CPUCS = 0x10;    /* step 2: 48 MHz, CLKOUT off (every stage: the delays are calibrated for 48 MHz); PE4 output low */
    SYNCDELAY;
#if FW_HAS_GPIF
    pins_pe4();
    gpif_init();     /* step 3: GPIF and IFCLK (design 6.1 steps 1-12) */
#endif
    endpoints_init(); /* step 4: endpoints, FIFOs, GPIFREADYCFG, EP6 AUTOIN (3.2, 6.1 step 13) */
    interrupts_init();
    ep1_engine_reset(); /* step 5 */
#if FW_HAS_GPIF
    for (i = 0; i < 4 && !gpif_arm(1); i++) /* step 6: arm sequence (6.3), repeated until it succeeds (bounded) */
        ;
    pins_init();     /* step 7: port A, then PE7 */
#endif
    /* step 8: STATUS = 0 and the status string: both are their start-up values (IRAM cleared) */
    SUDPTRCTL = 0x01; /* automatic descriptor length */
    renumerate();    /* step 9 */

    for (;;) {       /* step 10 */
        ep1_poll();
        if (EP6CS & bmEPSTALL) { /* EP6 stall watchdog (design 6.4) */
            EP6CS &= ~bmEPSTALL;
            ep_toggle_reset(0x16);
            ep1_note_ep6_stall();
        }
        irq = USBIRQ;
        if (irq & bmURES) {
            USBIRQ = bmURES;
            config_value = 0;
            remote_wakeup = 0;
#if FW_HAS_I2C
            ee_selected = 0;
#endif
            ep1_engine_reset();
        }
        if (irq & bmSUSP) {
            USBIRQ = bmSUSP;
            suspend();
        }
        if (irq & bmHSGRANT)
            USBIRQ = bmHSGRANT; /* speed is read from USBCS.HSM when needed */
        if (irq & bmSUDAV) {
            USBIRQ = bmSUDAV;
            standard_request();
        }
    }
}
