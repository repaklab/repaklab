/* Image data path: IFCLK, GPIF, EP6 (design section 6). */
#ifndef GPIF_H
#define GPIF_H

#include "fx2regs.h"

#define GPIFTRIG_EP6_READ 0x06 /* GPIFTRIG: FIFO read (bit 2) into EP6 (endpoint index 2) */

/* Set while the arm sequence or the set-up runs: the GPIFDONE handler (crt0.asm) then only clears its interrupt and
 * does not re-trigger (design 6.3 step 1, 6.4). Lives in bit-addressable RAM; cleared by the start-up IRAM clear. */
extern volatile __bit gpif_arming;
extern __bit pa2_idle;                 /* PA2's boot level (1 = high) */
extern volatile __data u8 gpif_retrig; /* re-triggers by the GPIFDONE handler, wrapping */

void gpif_init(void); /* design 6.1 steps 1-12 */
u8 gpif_arm(u8 boot); /* design 6.3; boot: 0.5 ms waits, else 5.5 ms (0x84); 1 = waveform 0 triggered */

void pins_pe4(void);    /* design 8 step 2: PE4 output low */
void pins_init(void);   /* design 8 step 7: port A (PA2 sampled, then driven), then PE7 */
void pins_pa2(u8 arg);  /* local opcode 0x8F */

#endif
