/* Our own FX2 register header, written from the EZ-USB FX2 Technical Reference Manual's register table
 * (addresses and bit names are hardware facts). No Cypress framework source is used. Only what the firmware
 * touches is listed; extend it as milestones need. */
#ifndef FX2REGS_H
#define FX2REGS_H

typedef unsigned char u8;
typedef unsigned int u16;

#define XREG(a) (*(volatile __xdata u8 *)(a))

/* chip / interface */
#define CPUCS XREG(0xE600)
#define IFCONFIG XREG(0xE601)
#define FIFORESET XREG(0xE604)
#define REVCTL XREG(0xE60B)

/* endpoint configuration */
#define EP1OUTCFG XREG(0xE610)
#define EP1INCFG XREG(0xE611)
#define EP2CFG XREG(0xE612)
#define EP4CFG XREG(0xE613)
#define EP6CFG XREG(0xE614)
#define EP8CFG XREG(0xE615)
#define EP6FIFOCFG XREG(0xE61A)
#define EP6AUTOINLENH XREG(0xE624)
#define EP6AUTOINLENL XREG(0xE625)

/* GPIF (TRM chapter "General Programmable Interface") */
#define WAVEDATA ((volatile __xdata u8 *)0xE400) /* 4 waveforms x 32 bytes: LENGTH/BRANCH, OPCODE, OUTPUT, LOGIC */
#define GPIFWFSELECT XREG(0xE6C0)
#define GPIFIDLECS XREG(0xE6C1)
#define GPIFIDLECTL XREG(0xE6C2)
#define GPIFCTLCFG XREG(0xE6C3)
#define GPIFADRH XREG(0xE6C4)
#define GPIFADRL XREG(0xE6C5)
#define GPIFTCB3 XREG(0xE6CE)
#define EP6GPIFPFSTOP XREG(0xE6E3)
#define GPIFREADYCFG XREG(0xE6F3)
#define GPIFABORT XREG(0xE6F5)
#define GPIFIE XREG(0xE660)
#define GPIFIRQ XREG(0xE661) /* write 1 to clear; bit 0 GPIFDONE */
#define INTSETUP XREG(0xE668)
#define bmINT4SRC 0x02 /* INT4 comes from the FIFO/GPIF block, not the INT4 pin */

/* port configuration */
#define PORTCCFG XREG(0xE671)
#define PORTECFG XREG(0xE672)

/* suspend */
#define SUSPEND XREG(0xE681)  /* any write: enter suspend once the 8051 idles */
#define WAKEUPCS XREG(0xE682) /* bits 7/6: wake-up source flags, write 1 to clear */

/* SFRs */
__sfr __at(0x80) IOA;
__sfr __at(0x87) PCON;
__sfr __at(0x91) EXIF;
__sfr __at(0xB1) IOE;
__sfr __at(0xB2) OEA;
__sfr __at(0xB4) OEC;
__sfr __at(0xB6) OEE;
__sfr __at(0xBB) GPIFTRIG; /* write: start a transaction (bit 2 read, bits 1-0 endpoint: 2 = EP6); bit 7 read: idle */
__sfr __at(0xD8) EICON;
__sfr __at(0xE8) EIE;
__sfr __at(0xF8) EIP;
__sbit __at(0xAF) EA;
__sbit __at(0xDD) ERESI; /* EICON.5: resume interrupt enable */

/* USB interrupt request flags (write 1 to clear) */
#define USBIRQ XREG(0xE65D)
#define bmSUDAV 0x01
#define bmSOF 0x02
#define bmSUTOK 0x04
#define bmSUSP 0x08
#define bmURES 0x10
#define bmHSGRANT 0x20

/* I2C master (TRM chapter "I2C Bus Controller") */
#define I2CS XREG(0xE678)
#define bmI2C_START 0x80  /* the next I2DAT write is sent after a START */
#define bmI2C_STOP 0x40   /* STOP after the current byte; reads 1 until the STOP is done */
#define bmI2C_LASTRD 0x20 /* the next byte received is the last: the master does not acknowledge it */
#define bmI2C_BERR 0x04   /* bus error */
#define bmI2C_ACK 0x02    /* the slave acknowledged the last byte sent */
#define bmI2C_DONE 0x01   /* byte transfer complete; cleared by an I2DAT access */
#define I2DAT XREG(0xE679)
#define I2CTL XREG(0xE67A)  /* bit 0: 400 kHz; bit 1: STOP interrupt enable */

/* USB control */
#define USBCS XREG(0xE680)
#define bmRENUM 0x02
#define bmDISCON 0x08
#define bmHSM 0x80 /* read only: running at high speed */
#define TOGCTL XREG(0xE683)
#define bmTOG_R 0x20 /* reset the data toggle of the endpoint named in bits 0-4 */
#define bmTOG_IN 0x10

/* endpoint 0 */
#define EP0CS XREG(0xE6A0)
#define bmEPSTALL 0x01
#define bmHSNAK 0x80
#define EP1OUTCS XREG(0xE6A1)
#define EP1INCS XREG(0xE6A2)
#define EP6CS XREG(0xE6A5)
#define EP1OUTBC XREG(0xE68D)
#define EP1INBC XREG(0xE68F)
#define EP0BCH XREG(0xE68A)
#define EP0BCL XREG(0xE68B)

#define SUDPTRH XREG(0xE6B3)
#define SUDPTRL XREG(0xE6B4)
#define SUDPTRCTL XREG(0xE6B5)
#define SETUPDAT ((volatile __xdata u8 *)0xE6B8)
#define EP0BUF ((volatile __xdata u8 *)0xE740)

#endif
