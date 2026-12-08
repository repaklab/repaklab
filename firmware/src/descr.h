/* Fixed code-space addresses of the USB descriptors. Code space is on-chip RAM on the FX2 and the SUDPTR
 * transfer engine needs even addresses, so every descriptor sits at an explicit even address. The whole image
 * stays inside 0x0000-0x1B3F (design section 2). The descriptors sit at the top of that range (0x19E0-0x1B35) so
 * that the code, which the linker places upwards from 0x0100, can grow to 0x19DF; build.py fails on any overlap. */
#ifndef DESCR_H
#define DESCR_H

#define FW_VERSION_BCD 0x01 /* firmware version 0.1 (BCD); bcdDevice = 0x0100 | this */

#define DESC_BASE 0x19E0
#define DESC_DEVICE (DESC_BASE + 0x000)
#define DESC_QUALIFIER (DESC_BASE + 0x020)
#define DESC_CFG_HS (DESC_BASE + 0x030)     /* high-speed configuration, type 2 */
#define DESC_CFG_FS (DESC_BASE + 0x060)     /* full-speed configuration, type 2 */
#define DESC_OCFG_HS (DESC_BASE + 0x090)    /* high-speed configuration as other-speed (type 7) */
#define DESC_OCFG_FS (DESC_BASE + 0x0C0)    /* full-speed configuration as other-speed (type 7) */
#define DESC_STR0 (DESC_BASE + 0x0F0)       /* LANGID */
#define DESC_STR1 (DESC_BASE + 0x100)       /* manufacturer */
#define DESC_STR2 (DESC_BASE + 0x110)       /* product */
#define DESC_STR3 (DESC_BASE + 0x140)       /* serial number */
#define DESC_STRING_COUNT 4

#endif
