/* Image data path (milestone F4), written from docs/design/firmware.md section 6: interface clock and GPIF set-up
 * (6.1), the FIFO-read waveform 0 (6.2), the FIFO reset and arming sequence (6.3). The endless re-trigger (6.4) is
 * the GPIFDONE interrupt handler in crt0.asm; it leaves the GPIF alone while gpif_arming is set.
 *
 * The CPU never touches image data: the GPIF moves 16-bit words from the front end into EP6, which commits 512-byte
 * packets by itself (AUTOIN). */
#include "fx2regs.h"
#include "gpif.h"

extern void syncdelay(void);
extern void delay_500us(void);
extern void delay_1ms(void);
#define SYNCDELAY syncdelay()

/* ---- waveform encoding (TRM: GPIF state instructions) ------------------------------------------------------
 * Each waveform is 32 bytes of WAVEDATA: LENGTH/BRANCH[8], OPCODE[8], OUTPUT[8], LOGIC FUNCTION[8], one entry per
 * state S0-S6 and a last entry for the IDLE state (7). */
#define OP_DP 0x01   /* decision point: branch on the logic function */
#define OP_DATA 0x02 /* move one data word (FIFO read: FD bus into the FIFO) */

#define BRANCH(on1, on0) ((on1) << 3 | (on0)) /* decision point: next state if the function is true / false */
#define WAIT(cycles) ((cycles) & 0xFF)          /* non-decision point: IFCLK cycles in the state, 256 encodes as 0 */
#define S_IDLE 7

#define LOGIC(fn, a, b) ((fn) << 6 | (a) << 3 | (b))
#define LF_AND 0
#define T_RDY2 2     /* term: RDY2 input */
#define T_FIFOFLAG 6 /* term: the FIFO flag selected for the endpoint */

/* OUTPUT, GPIFCTLCFG = 0 (CTL0-5 CMOS, no tri-state): bits 5..0 = CTL5..CTL0. Bits 7-6 have no pins; they are set,
 * as in the idle level 0xF7 of section 6.1. */
#define CTL_REST 0xF7   /* CTL3 low, the others high */
#define CTL_STROBE 0xF6 /* CTL0 and CTL3 low: the FX2's strobe/acknowledge while a word is read */

/* Waveform 0, FIFO read (design 6.2):
 *   S0     decision: RDY2 AND RDY2; true -> S1, false -> S2
 *   S1     decision + data: read a word into EP6; FIFO flag true -> S0, false -> IDLE
 *   S2-S6  256 IFCLK cycles each, no data; after S6 the waveform goes IDLE (26.7 us without data)
 * The LOGIC entries of non-decision states are not evaluated by the GPIF; they are 0 here. */
static const __code u8 wf_read[4][8] = {
    /* LENGTH/BRANCH */
    {BRANCH(1, 2), BRANCH(0, S_IDLE), WAIT(256), WAIT(256), WAIT(256), WAIT(256), WAIT(256), S_IDLE},
    /* OPCODE */
    {OP_DP, OP_DP | OP_DATA, 0, 0, 0, 0, 0, 0},
    /* OUTPUT */
    {CTL_REST, CTL_STROBE, CTL_REST, CTL_REST, CTL_REST, CTL_REST, CTL_REST, CTL_REST},
    /* LOGIC FUNCTION */
    {LOGIC(LF_AND, T_RDY2, T_RDY2), LOGIC(LF_AND, T_FIFOFLAG, T_FIFOFLAG), 0, 0, 0, 0, 0,
     LOGIC(LF_AND, 7, 7)},
};

/* Waveforms 1-3 are never triggered; each is loaded as "go idle at once": S0 a decision point that branches to
 * IDLE either way, outputs at the rest levels. */
static const __code u8 wf_idle[4] = {BRANCH(S_IDLE, S_IDLE), OP_DP, CTL_REST, 0};

static void load_waveforms(void)
{
    u8 i, j;
    volatile __xdata u8 *w = WAVEDATA;

    for (i = 0; i < 4; i++)
        for (j = 0; j < 8; j++)
            w[i * 8 + j] = wf_read[i][j];
    for (w = WAVEDATA + 32; w < WAVEDATA + 128; w += 32)
        for (i = 0; i < 4; i++)
            for (j = 0; j < 8; j++)
                w[i * 8 + j] = j ? wf_read[i][7] : wf_idle[i];
}

/* Design 6.1 steps 1-12, in this order: the GPIF is fully configured before IFCLK appears on the pin. Called with
 * gpif_arming set, so a GPIFDONE from the abort is not re-triggered. */
void gpif_init(void)
{
    IFCONFIG = 0xCE;     /* internal 48 MHz IFCLK, not driven out yet; ASYNC, GSTATE, GPIF mode */
    SYNCDELAY;
    GPIFABORT = 0xFF;    /* stop any transaction */
    GPIFREADYCFG = 0xC0; /* INTRDY = 1, SAS = 1 */
    GPIFCTLCFG = 0x00;   /* CTL0-5 CMOS outputs */
    GPIFIDLECS = 0x00;   /* FD bus not driven when idle */
    GPIFIDLECTL = 0xF7;  /* idle: CTL3 low, CTL0-2, 4, 5 high */
    GPIFWFSELECT = 0xE4; /* FIFO read: waveform 0; single write 3, single read 2, FIFO write 1 */
    load_waveforms();
    PORTCCFG = 0x00;     /* port C plain inputs: no GPIF address lines */
    OEC = 0x00;
    PORTECFG &= ~0x80;   /* no GPIFA8 */
    OEE &= ~0x80;        /* PE7 an input for now (driven in section 7's order) */
    GPIFADRH = 0x00;
    SYNCDELAY;
    GPIFADRL = 0x00;
    SYNCDELAY;
    IFCONFIG = 0xFA;     /* as above, plus IFCLK driven out, inverted (ASYNC = 1, GSTATE = 0) */
    SYNCDELAY;
}

/* ---- GPIO (design section 7) -------------------------------------------------------------------------------
 * Levels, directions and their order as the original sets them: outputs enabled first, levels written second (so
 * PA2/PA5/PA7 and PE7 may drive their latch level for a few instruction cycles first; the pins' functions are
 * unknown and the original's waveforms are the known-good behaviour). Port bits are changed by read-modify-write,
 * so latches of input pins keep what the original's sequence would leave in them. */
__sbit __at(0x82) PA2;
__bit pa2_idle;              /* PA2's level sampled at boot (fx35install behaviour, design 7); op 0xC2 reports it */
volatile __data u8 gpif_retrig; /* incremented by the GPIFDONE handler after each re-trigger (wraps at 256) */

/* Design 8 step 2: PE4 output low, before IFCONFIG. */
void pins_pe4(void)
{
    OEE |= 0x10;
    IOE &= ~0x10;
}

/* Design 8 step 7: port A, then PE7. PA0 (PIC interrupt line), PA1 and PA3 stay inputs. */
void pins_init(void)
{
    OEA &= ~0x04; /* PA2 an input while it is sampled */
    pa2_idle = (IOA & 0x04) ? 1 : 0;
    OEA = 0xF4;   /* PA2, PA4-PA7 outputs */
    IOA = (IOA & 0x0B) | 0xA4; /* PA4 0, PA5 1, PA6 0, PA7 1, and PA2 high, */
    PA2 = pa2_idle;            /* then PA2 to its idle level: the original's order (on a board whose PA2 reads low
                                * at boot, PA2 is high for about a microsecond; differential run, firmware-f4) */
    OEE |= 0x80;  /* PE7 output */
    IOE |= 0x80;  /* PE7 high */
}

/* Local opcode 0x8F: 0 = PA2 at its idle level, anything else = the inverted idle level. */
void pins_pa2(u8 arg)
{
    PA2 = (arg != 0) ^ pa2_idle;
}

/* The wait after each of the first three CTL steps. At boot the original waits 0.5 ms. On `0x84` its waits are
 * stretched to about 5.4 ms each (emulator, differential run of firmware-f4: its GPIFDONE handler does not clear the
 * INT4 request while arming, so the interrupt re-enters until the sequence ends and the wait loop gets ~10 % of the
 * CPU). The front end has therefore only ever seen ~5.4 ms steps after a 0x84; ours waits 5.5 ms there. */
static void arm_wait(u8 boot)
{
    u8 i;

    if (!boot)
        for (i = 0; i < 5; i++)
            delay_1ms();
    delay_500us();
}

/* Design 6.3, steps 2-9 and 11 (step 1 and 12 are the gpif_arming flag, step 10 is the caller's STATUS update).
 * boot = 1 at start-up (0.5 ms waits), 0 for local opcode 0x84 (5.5 ms waits, see arm_wait).
 * Returns 1 when waveform 0 was triggered, 0 if the GPIF did not report idle (bounded wait). */
u8 gpif_arm(u8 boot)
{
    u8 n;

    gpif_arming = 1;
    GPIFABORT = 0xFF;
    GPIFIDLECTL = 0x01; /* CTL0 high, CTL1-5 low */
    arm_wait(boot);
    GPIFREADYCFG = 0x60; /* written again here by the original (same value as 6.1 step 13; no effect) */
    GPIFIDLECTL = 0x20; /* CTL5 high only */
    arm_wait(boot);
    GPIFIDLECTL = 0x22; /* CTL5, CTL1 high */
    arm_wait(boot);
    GPIFIDLECTL = 0x23; /* CTL5, CTL1, CTL0 high */
    SYNCDELAY;
    FIFORESET = 0x80;   /* NAK all, reset every FIFO (drops any partial EP6 packet), release */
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
    GPIFIDLECTL = 0x37; /* CTL0, 1, 2, 4, 5 high, CTL3 low */
    SYNCDELAY;
    GPIFTCB3 = 0xFF;    /* transaction count about 4 G: effectively endless */
    SYNCDELAY;
    for (n = 0; n < 100 && !(GPIFTRIG & 0x80); n++) /* DONE: the GPIF is idle (it was just aborted) */
        ;
    if (!(GPIFTRIG & 0x80))
        return 0;
    GPIFTRIG = GPIFTRIG_EP6_READ;
    gpif_arming = 0;
    return 1;
}
