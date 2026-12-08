/* EP1 command channel ("PPB") engine, design section 5. */
#ifndef EP1_H
#define EP1_H

#include "fx2regs.h"

/* Identity and capability bits (design section 11, I1). No optional feature exists yet: caps = 0. */
#define FW_NAME_MAJOR 0
#define FW_NAME_MINOR 2
#define FW_CAPS 0x0000

void ep1_engine_reset(void); /* USB reset, SET_CONFIGURATION, CLEAR_FEATURE(HALT): drop state, re-arm EP1 OUT */
void ep1_poll(void);         /* one pass of the engine; call from the main loop */
void ep1_note_ep6_stall(void); /* EP6 stall watchdog fired: op 0x02 then returns "ep 6 stall" */

#endif
