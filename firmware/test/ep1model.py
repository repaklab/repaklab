"""EP1 (bulk OUT 0x01 / bulk IN 0x81) model for the emulator's FX2 peripheral: our own test code.

Subclasses fx2model.FX2 (the emulator's peripheral model) with the EP1 buffer handshake as the TRM describes it:
  * EP1OUTCS bit 1 BUSY = 1 while the endpoint is armed and empty; the host's packet clears it and sets EP1OUTBC;
    the CPU arms again by writing EP1OUTBC. A host packet sent while BUSY = 0 is NAKed (send() returns False).
  * EP1INCS bit 1 BUSY = 1 from the CPU's write to EP1INBC until the host has read the packet (recv()).
"""
EP1OUTBC, EP1INBC, EP1OUTCS, EP1INCS = 0xE68D, 0xE68F, 0xE6A1, 0xE6A2
EP1OUTBUF, EP1INBUF = 0xE780, 0xE7C0


def make(F):
    class Ep1FX2(F.FX2):
        def __init__(self, *a, **k):
            super().__init__(*a, **k)
            self.out_armed = False   # CPU has armed EP1 OUT and no packet arrived yet
            self.out_count = 0
            self.in_busy = False
            self.in_packet = None
            self.arm_count = 0

        def xread(self, cpu, a):
            if a == EP1OUTCS:
                return 0x00 if not self.out_armed else 0x02
            if a == EP1INCS:
                return 0x02 if self.in_busy else 0x00
            if a == EP1OUTBC:
                return self.out_count
            return super().xread(cpu, a)

        def xwrite(self, cpu, a, v):
            if a == EP1OUTBC:
                self.out_armed = True
                self.out_count = 0
                self.arm_count += 1
                return True
            if a == EP1INBC:
                self.in_packet = bytes(cpu.mem[EP1INBUF:EP1INBUF + v])
                self.in_busy = True
                return True
            return super().xwrite(cpu, a, v)

        # ---- host side
        def send(self, cpu, pkt):
            """Host sends one packet on EP1 OUT; False = NAK (not armed)."""
            if not self.out_armed:
                return False
            cpu.mem[EP1OUTBUF:EP1OUTBUF + len(pkt)] = pkt
            cpu.minit[EP1OUTBUF:EP1OUTBUF + len(pkt)] = b"\x01" * len(pkt)
            self.out_count = len(pkt)
            self.out_armed = False
            return True

        def recv(self):
            """Host reads EP1 IN; None = NAK (nothing committed)."""
            if not self.in_busy:
                return None
            self.in_busy = False
            return self.in_packet

    return Ep1FX2
