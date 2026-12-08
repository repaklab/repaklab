; Our start-up code for the FX2: reset and interrupt vectors, internal-RAM clear, stack, and an exact delay.
; No SDCC initialised-data support: firmware variables are zero-filled (idata) or set by main (xdata).
; Vectors and start-up sit in an absolute area at 0x0000-0x007F; the linker places everything else from 0x0100.
        .module crt0
        .globl  _fw_main
        .globl  _delay_1ms
        .globl  _syncdelay
        .globl  _delay_500us

        .area   HOME    (CODE)
        .area   CSEG    (CODE)
        .area   CONST   (CODE)
        .area   SSEG    (DATA)
__start__stack:
        .ds     1

; Stage build hw1 (design 16, firmware/src/stage.h): build.py assembles a one-line file defining FW_NO_GPIF ahead of
; this one; the GPIFDONE handler and its flag are then not assembled at all and INT4's vector is a bare RETI.
        .area   BSEG    (BIT)
        .ifndef FW_NO_GPIF
_gpif_arming::                  ; design 6.3 step 1: the GPIFDONE handler must not re-trigger while set
        .ds     1
        .endif

        .area   VECT    (ABS,CODE)
        .org    0x0000
__reset:
        ljmp    __startup

; The 13 interrupt vectors of the FX2 (TRM): all unused so far, each a bare RETI. Later milestones
; replace the INT4 (GPIF) entry at 0x53.
        .org    0x0003
        reti
        .org    0x000B
        reti
        .org    0x0013
        reti
        .org    0x001B
        reti
        .org    0x0023
        reti
        .org    0x002B
        reti
        .org    0x0033          ; resume (wake-up) interrupt: ends the 8051 idle of a USB suspend (design 8.2)
        clr     0xDC            ; EICON.4 RESI: wake-up interrupt flag
        reti
        .org    0x003B
        reti
        .org    0x0043
        reti
        .org    0x004B
        reti
        .org    0x0053          ; INT4 (FIFO/GPIF block, INTSETUP.INT4SRC, no autovector): only GPIFDONE is enabled
        .ifdef FW_NO_GPIF
        reti                    ; hw1: INT4 is never enabled
        .else
        ljmp    _gpif_done_isr
        .endif
        .org    0x005B
        reti
        .org    0x0063
        reti

        .org    0x0070
__startup:
        clr     ea
        mov     r0,#0xFF        ; zero all of internal RAM (0x00-0xFF, indirect addressing)
        clr     a
00001$: mov     @r0,a
        djnz    r0,00001$
        mov     @r0,a
        mov     sp,#(__start__stack - 1)
        ljmp    _fw_main        ; fw_main never returns

        .area   CSEG    (CODE)
        .ifndef FW_NO_GPIF
; GPIFDONE (design 6.4): unless the arm sequence or the set-up holds the GPIF (gpif_arming), restart waveform 0 at
; once: abort (harmless on an idle GPIF), transaction count byte 3 = 0xFF, GPIFTRIG = FIFO read into EP6. The
; re-trigger comes before the interrupt bookkeeping so that it is as early as possible after entry; only A and DPTR
; are used (PSW.P follows A and comes back with it; no register bank, no flags touched).
_gpif_done_isr::                ; global only so that the map (and the latency test) shows it
        push    acc
        push    dpl
        push    dph
        jb      _gpif_arming,00020$
        mov     dptr,#0xE6F5    ; GPIFABORT
        mov     a,#0xFF
        movx    @dptr,a
        mov     dptr,#0xE6CE    ; GPIFTCB3
        movx    @dptr,a
        mov     0xBB,#0x06      ; GPIFTRIG: FIFO read into EP6
        inc     _gpif_retrig    ; re-trigger count (wraps), reported by local op 0xC2
00020$: anl     0x91,#0xBF      ; EXIF.IE4: INT4 request
        mov     dptr,#0xE661    ; GPIFIRQ: write 1 to clear GPIFDONE
        mov     a,#0x01
        movx    @dptr,a
        pop     dph
        pop     dpl
        pop     acc
        reti
        .endif

; syncdelay: 3 NOPs plus the call overhead, the FX2 TRM's pause between back-to-back writes to some registers.
_syncdelay:
        nop
        nop
        nop
        ret

; delay_1ms: exactly 12000 instruction cycles including the LCALL and RET = 1 ms at 48 MHz (4 clocks per
; cycle; DJNZ Rn is 3 cycles, MOV Rn,#imm 2, NOP 1, LCALL 4, RET 4). Interrupts are not used during delays
; in F1; later milestones accept the small stretch an ISR adds.
_delay_1ms:
        mov     r6,#16          ; 2
00002$: mov     r7,#248         ; 2   per outer pass: 2 + 248*3 + 3 = 749
00003$: djnz    r7,00003$       ; 3
        djnz    r6,00002$       ; 3
        nop                     ; padding: 8 (LCALL+RET) + 2 + 16*749 = 11994, plus 6
        nop
        nop
        nop
        nop
        nop
        ret

; delay_500us: 6002 instruction cycles including the LCALL and RET, just over 0.5 ms at 48 MHz: the wait between
; a PIC query write and the read of its reply (design 5.5). 8 (LCALL+RET) + 2 + 8*749 = 6002.
_delay_500us:
        mov     r6,#8           ; 2
00004$: mov     r7,#248         ; 2
00005$: djnz    r7,00005$       ; 3
        djnz    r6,00004$       ; 3
        ret
