/* USB descriptors of the F-135 (design section 3.1). */
#include "fx2regs.h"
#include "descr.h"
#include "stage.h"

#define C(x) x, 0 /* one UTF-16LE character of the Latin-1 range */

__code __at(DESC_DEVICE) const u8 dev_desc[18] = {
    18, 1,              /* bLength, DEVICE */
    0x00, 0x02,         /* USB 2.00 */
    0, 0, 0,            /* class, subclass, protocol: per interface */
    64,                 /* EP0 max packet */
    0x05, 0x0F,         /* VID 0x0F05 */
    0x35, 0xF1,         /* PID 0xF135 */
    FW_BCD_LO, 0x01,    /* bcdDevice 0x01xx: ours (Kodak's firmware reports 0x0002); stage builds 0x01F1/0x01F2 */
    1, 2, 3,            /* iManufacturer, iProduct, iSerialNumber */
    1                   /* one configuration */
};

__code __at(DESC_QUALIFIER) const u8 qual_desc[10] = {
    10, 6, 0x00, 0x02, 0, 0, 0, 64, 1, 0
};

/* Configuration: interface 0 alt 0, vendor class, endpoints in the order the host's pipe numbering relies on:
 * 0x01 OUT, 0x81 IN, 0x86 IN (high speed only). bmAttributes 0xA0 (bus powered + remote wakeup), 100 mA. */
#define CFG_HEAD(type, total, neps)                                                     \
    9, (type), (total), 0, 1, 1, 0, 0xA0, 50,                                            \
    9, 4, 0, 0, (neps), 0xFF, 0, 0, 0
#define EP(addr, mps_lo, mps_hi) 7, 5, (addr), 0x02, (mps_lo), (mps_hi), 0

__code __at(DESC_CFG_HS) const u8 cfg_hs[39] = {
    CFG_HEAD(2, 39, 3), EP(0x01, 0x00, 0x02), EP(0x81, 0x00, 0x02), EP(0x86, 0x00, 0x02)
};
__code __at(DESC_CFG_FS) const u8 cfg_fs[32] = {
    CFG_HEAD(2, 32, 2), EP(0x01, 64, 0), EP(0x81, 64, 0)
};
__code __at(DESC_OCFG_HS) const u8 ocfg_hs[39] = {
    CFG_HEAD(7, 39, 3), EP(0x01, 0x00, 0x02), EP(0x81, 0x00, 0x02), EP(0x86, 0x00, 0x02)
};
__code __at(DESC_OCFG_FS) const u8 ocfg_fs[32] = {
    CFG_HEAD(7, 32, 2), EP(0x01, 64, 0), EP(0x81, 64, 0)
};

__code __at(DESC_STR0) const u8 str0[4] = { 4, 3, 0x09, 0x04 };

/* "Pakon" */
__code __at(DESC_STR1) const u8 str1[12] = {
    12, 3, C('P'), C('a'), C('k'), C('o'), C('n')
};

/* "F135-USB Film Scanner" */
__code __at(DESC_STR2) const u8 str2[44] = {
    44, 3, C('F'), C('1'), C('3'), C('5'), C('-'), C('U'), C('S'), C('B'), C(' '), C('F'), C('i'), C('l'),
    C('m'), C(' '), C('S'), C('c'), C('a'), C('n'), C('n'), C('e'), C('r')
};

/* "010-203-04": the same on every unit, as with Kodak's firmware */
__code __at(DESC_STR3) const u8 str3[22] = {
    22, 3, C('0'), C('1'), C('0'), C('-'), C('2'), C('0'), C('3'), C('-'), C('0'), C('4')
};
