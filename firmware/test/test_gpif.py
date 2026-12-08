"""Functional tests of our own FX2 firmware, milestone F4: image path (design 6), pins (7), start-up order (8), suspend.

usage: python -I firmware/test/test_gpif.py

1. two builds byte-identical, committed hex equal to a fresh build, image layout (descriptors at the top of the image)
2. start-up order (design 8): CPUCS and PE4 before IFCONFIG; 6.1 steps 1-12 in order (IFCLK driven out last); then
   the endpoint set-up with GPIFREADYCFG 0x60 and EP6GPIFPFSTOP; then the arm sequence; then the pins; then DISCON
3. WAVEDATA waveform 0 equals the encoding of the design 6.2 state table (encoded here independently from the TRM's
   instruction format), waveforms 1-3 go idle at once
4. pins (design 7): directions first, then levels; PA2 driven at its sampled boot level (high and low boards); 0x8F
5. 0x84 (design 6.3): CTL steps, waits, FIFO resets, TCB3, one trigger; no re-trigger while arming
6. endless re-trigger with the GPIF going idle every 26.7 us: GPIFDONE -> GPIFTRIG latency < 5 us, also while an
   I2C relay (30-byte PIC read) and an EP0 request (A9 EEPROM read) run
7. EP6 stall watchdog, suspend/resume

Needs the emulator (PAKON_EMU_DIR, default work/decomp/firmware/tools); prints SKIP without it.
"""
import bisect
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
sys.dont_write_bytecode = True
import test_enum as T  # noqa: E402
import i2cmodel as I  # noqa: E402

GPIF_IDLE_CYCLES = 320          # 1280 IFCLK cycles at 48 MHz = 26.7 us = 320 CPU cycles at 48 MHz (design 6.2)
CPU_HZ = 12e6                   # instruction cycles per second at CPUCS 48 MHz
SFR = {0x80: "IOA", 0xB2: "OEA", 0xB1: "IOE", 0xB6: "OEE", 0xBB: "GPIFTRIG"}
X = {0xE600: "CPUCS", 0xE601: "IFCONFIG", 0xE604: "FIFORESET", 0xE60B: "REVCTL", 0xE61A: "EP6FIFOCFG",
     0xE624: "EP6AUTOINLENH", 0xE625: "EP6AUTOINLENL", 0xE6E3: "EP6GPIFPFSTOP", 0xE6F3: "GPIFREADYCFG",
     0xE6F5: "GPIFABORT", 0xE6C0: "GPIFWFSELECT", 0xE6C1: "GPIFIDLECS", 0xE6C2: "GPIFIDLECTL", 0xE6C3: "GPIFCTLCFG",
     0xE6C4: "GPIFADRH", 0xE6C5: "GPIFADRL", 0xE6CE: "GPIFTCB3", 0xE671: "PORTCCFG", 0xE672: "PORTECFG",
     0xE680: "USBCS", 0xE614: "EP6CFG", 0xE668: "INTSETUP", 0xE660: "GPIFIE", 0xE681: "SUSPEND", 0xE682: "WAKEUPCS"}


def expected_wave0():
    """Design 6.2 in the TRM's GPIF instruction format (LENGTH/BRANCH, OPCODE, OUTPUT, LOGIC; 8 entries each)."""
    dp, data = 0x01, 0x02
    rest, strobe = 0xF7, 0xF6           # CTL5..0 = 11 0111 / 11 0110 (bits 7-6 without pins: set)
    lenbr = [1 << 3 | 2, 0 << 3 | 7] + [0] * 5 + [7]      # S0: RDY2 -> S1 / S2; S1: flag -> S0 / IDLE; S2-6: 256
    opc = [dp, dp | data] + [0] * 6
    out = [rest, strobe] + [rest] * 6
    logic = [0 << 6 | 2 << 3 | 2, 0 << 6 | 6 << 3 | 6] + [0] * 5 + [0x3F]   # AND(RDY2, RDY2), AND(FIFO flag, flag)
    return bytes(lenbr + opc + out + logic)


class Rec:
    """Records register/SFR writes and GPIF events with cycle stamps; an independent observer of the firmware."""

    def __init__(self, host, isr_lo, isr_hi):
        fx, cpu = host.fx, host.cpu
        self.log, self.dones, self.trigs, self.entries = [], [], [], []
        ox, osw, od, cxw = fx.xwrite, fx.swrite, fx.gpif_done, cpu.xwrite

        def xw(c, a, v):
            if a in X:
                self.log.append(("X", X[a], v, c.cycles, fx.time, isr_lo <= c.pc_at < isr_hi))
            return ox(c, a, v)

        def sw(c, a, v):
            if a in SFR:
                self.log.append(("S", SFR[a], v, c.cycles, fx.time, isr_lo <= c.pc_at < isr_hi))
            if a == 0xBB:
                self.trigs.append((c.cycles + 3, isr_lo <= c.pc_at < isr_hi))   # + the MOV's own 3 cycles
            return osw(c, a, v)

        def done(c, why):
            self.dones.append(c.cycles)
            return od(c, why)

        def cx(a, v):
            if 0xE400 <= a < 0xE480:
                self.log.append(("W", a - 0xE400, v, cpu.cycles, fx.time, False))
            return cxw(a, v)
        fx.xwrite, fx.swrite, fx.gpif_done, cpu.xwrite = xw, sw, done, cx
        old = cpu.trace_hook

        def hook(c, pc, op):
            if pc == 0x0053:
                self.entries.append(c.cycles)
            return old(c, pc, op)
        cpu.trace_hook = hook

    def names(self, kinds=("X", "S")):
        return [(e[1], e[2]) for e in self.log if e[0] in kinds]


def latencies(rec, since):
    """For each GPIFDONE after `since` (cycles): cycles to the next ISR GPIFTRIG write, and handler entry to it."""
    out = []
    trigs = [t for t, isr in rec.trigs if isr and t > since]
    for d in [d for d in rec.dones if d > since]:
        i, j = bisect.bisect_right(trigs, d), bisect.bisect_left(rec.entries, d)
        if i < len(trigs) and j < len(rec.entries):
            out.append((trigs[i] - d, trigs[i] - rec.entries[j]))
    return out


def boot(h1, delay, mods, isr, pa=0xFF, idle=GPIF_IDLE_CYCLES):
    h = T.Host(h1, delay, mods)
    h.fx.pins_a = pa
    h.fx.gpif_idle_after = idle
    h.measured = 11996   # delay_1ms cost without interrupts (measured in test_enum.py); fast-forwarded from the start
    rec = Rec(h, *isr)
    h.renumerate()
    return h, rec


def main():
    tmp = T.tempfile.mkdtemp(prefix="fwtest_")
    h1, obj1 = T.build(tmp, "a")
    h2, _ = T.build(tmp, "b")
    committed = os.path.join(T.FW, "pakon-fx35-fw.hex")
    T.check(T.read_bytes(h1) == T.read_bytes(h2), "two builds are byte-identical (whole-file compare)")
    T.check(T.read_bytes(committed) == T.read_bytes(h1), "committed firmware/pakon-fx35-fw.hex equals a fresh build")
    mem = T.parse_hex_strict(h1)
    T.check(max(mem) < 0x1B40 and 0x1F92 not in mem and 0x3F92 not in mem,
            "image inside 0x0000-0x1B3F, nothing at 0x1F92/0x3F92 (%d bytes, top %04X)" % (len(mem), max(mem)))
    T.check(mem.get(0x19E0) == 18 and mem.get(0x19E1) == 1, "device descriptor at 0x19E0")
    T.check(mem.get(0x53) == 0x02, "INT4 vector (0x53) jumps to the GPIFDONE handler")
    mods = T.load_emulator()
    if mods is None:
        return 1 if T.fails else 0
    sym = {}
    with open(os.path.join(obj1, "own.map"), errors="replace") as f:
        for ln in f:
            p = ln.split()
            if len(p) >= 3 and p[0] == "C:" and p[2].startswith("_"):
                sym[p[2]] = int(p[1], 16)
    delay = sym["_delay_1ms"]
    isr = (sym["_gpif_done_isr"], sym["_gpif_done_isr"] + 0x30)

    # ---- 2. start-up order
    h, rec = boot(h1, delay, mods, isr)
    fx, cpu = h.fx, h.cpu
    seq = rec.names()
    first = lambda item, start=0: next(i for i in range(start, len(seq)) if seq[i] == item)
    i_cpu, i_ifc = first(("CPUCS", 0x10)), first(("IFCONFIG", 0xCE))
    i_pe4 = first(("OEE", 0x10))
    i_ifclk = first(("IFCONFIG", 0xFA))
    gpif61 = [n for n, v in seq[i_ifc:i_ifclk + 1] if n in ("IFCONFIG", "GPIFABORT", "GPIFREADYCFG", "GPIFCTLCFG",
                                                            "GPIFIDLECS", "GPIFIDLECTL", "GPIFWFSELECT", "PORTCCFG",
                                                            "PORTECFG", "GPIFADRH", "GPIFADRL")]
    T.check(i_cpu < i_pe4 < i_ifc, "step 2 before 3: CPUCS 0x10, PE4 output, then IFCONFIG")
    T.check(gpif61 == ["IFCONFIG", "GPIFABORT", "GPIFREADYCFG", "GPIFCTLCFG", "GPIFIDLECS", "GPIFIDLECTL",
                       "GPIFWFSELECT", "PORTCCFG", "PORTECFG", "GPIFADRH", "GPIFADRL", "IFCONFIG"],
            "design 6.1 steps 1-12 in order, IFCLK driven out (0xFA) last")
    T.check([v for n, v in seq[i_ifc:i_ifclk] if n in ("GPIFREADYCFG", "GPIFCTLCFG", "GPIFIDLECS", "GPIFIDLECTL",
                                                         "GPIFWFSELECT")] == [0xC0, 0x00, 0x00, 0xF7, 0xE4],
            "6.1 values: READYCFG C0, CTLCFG 00, IDLECS 00, IDLECTL F7, WFSELECT E4")
    pos = [(i, e) for i, e in enumerate(rec.log)]
    p_ce = next(i for i, e in pos if e[1] == "IFCONFIG" and e[2] == 0xCE)
    p_fa = next(i for i, e in pos if e[1] == "IFCONFIG" and e[2] == 0xFA)
    p_w = [i for i, e in pos if e[0] == "W"]
    T.check(len(p_w) == 128 and p_ce < min(p_w) and max(p_w) < p_fa,
            "all 128 WAVEDATA bytes written after IFCONFIG 0xCE and before IFCLK is driven out")
    i_rev = first(("REVCTL", 0x02))
    tail = [n for n, v in seq[i_rev:] if n in ("EP6FIFOCFG", "GPIFREADYCFG", "EP6AUTOINLENH", "EP6GPIFPFSTOP")]
    T.check(i_ifclk < i_rev and tail[:4] == ["EP6FIFOCFG", "GPIFREADYCFG", "EP6AUTOINLENH", "EP6GPIFPFSTOP"],
            "step 4 after 3: endpoints, EP6FIFOCFG, GPIFREADYCFG 0x60, EP6AUTOINLEN, EP6GPIFPFSTOP")
    i_arm = first(("GPIFIDLECTL", 0x01), i_rev)
    i_trig = first(("GPIFTRIG", 0x06), i_arm)
    i_oea = first(("OEA", 0xF4), i_trig)
    i_disc = next(i for i in range(len(seq)) if seq[i][0] == "USBCS" and seq[i][1] & 0x08)
    T.check(i_rev < i_arm < i_trig < i_oea < i_disc, "steps 4, 6 (arm), 7 (pins), 9 (DISCON) in order")
    r = fx.reg
    T.check((r[0xE601], r[0xE6F3], r[0xE6C3], r[0xE6C1], r[0xE6C2], r[0xE6C0]) == (0xFA, 0x60, 0x00, 0x00, 0x37, 0xE4),
            "final GPIF state: IFCONFIG FA, READYCFG 60, CTLCFG 00, IDLECS 00, IDLECTL 37 (after the arm), WFSELECT E4")
    T.check((r[0xE614], r[0xE61A], r[0xE624], r[0xE625], r[0xE6E3], r[0xE6CE]) == (0xE0, 0x4D, 0x02, 0x00, 0x00, 0xFF),
            "final EP6 state: EP6CFG E0, EP6FIFOCFG 4D, AUTOINLEN 0x0200, PFSTOP 00, TCB3 FF")
    T.check(r[0xE668] == 0x02 and r[0xE660] == 0x01 and cpu.sfr[0xE8] & 0x04 and cpu.sfr[0xA8] & 0x80,
            "INT4 from the GPIF (INTSETUP 02), GPIFDONE only, EX4 and EA on")

    # ---- 3. waveforms
    wave = bytes(cpu.mem[0xE400:0xE480])
    T.check(wave[:32] == expected_wave0(), "WAVEDATA waveform 0 = design 6.2 state table: %s" % wave[:32].hex())
    T.check(all(wave[32 * w] == 0x3F and wave[32 * w + 8] == 0x01 for w in (1, 2, 3)),
            "waveforms 1-3: S0 is a decision point that branches to IDLE either way")

    # ---- 4. pins
    def traj(log):
        st, out = {"IOA": 0, "OEA": 0, "IOE": 0, "OEE": 0}, []
        for e in log:
            if e[0] == "S" and e[1] in st:
                st[e[1]] = e[2]
                s = (st["OEA"], st["IOA"] & st["OEA"], st["OEE"], st["IOE"] & st["OEE"])
                if not out or out[-1] != s:
                    out.append(s)
        return out
    # PE7's latch already holds 1 here: PE4's read-modify-write copied the (input) pin level, which the model reads
    # high; so PE7 goes straight to high in the emulator, as with the original (differential run, firmware-f4).
    want_hi = [(0x00, 0x00, 0x10, 0x00), (0xF4, 0x00, 0x10, 0x00), (0xF4, 0xA4, 0x10, 0x00), (0xF4, 0xA4, 0x90, 0x80)]
    tj = traj(rec.log)
    T.check(tj == want_hi, "pin trajectory (PA2 reads high at boot): PE4 out low; PA2/PA4-7 out (latch 0), then "
            "levels PA7..4 = 1010, PA2 high; PE7 out at its latch (high): %s"
            % ["%02X/%02X %02X/%02X" % s for s in tj])
    T.check(not (cpu.sfr[0xB2] & 0x0B), "PA0, PA1, PA3 stay inputs")
    dev = T_dev(h, mods)
    x = dev.xfer
    T.check(x(bytes([2, 4, 0x10, 1, 0x8F, 1])) == bytes([7, 2, 0x10, 0]) and cpu.sfr[0x80] & 0x04 == 0,
            "0x8F 01: PA2 to the inverted idle level (low)")
    T.check(x(bytes([2, 4, 0x10, 1, 0x8F, 0])) == bytes([7, 2, 0x10, 0]) and cpu.sfr[0x80] & 0x04,
            "0x8F 00: PA2 back to its idle level (high)")
    hl, recl = boot(h1, delay, mods, isr, pa=0xFB)
    tjl = traj(recl.log)
    want_lo = want_hi[:3] + [(0xF4, 0xA0, 0x10, 0x00), (0xF4, 0xA0, 0x90, 0x80)]
    T.check(tjl == want_lo, "pin trajectory (PA2 reads low at boot): as above, then PA2 back low (the original's "
            "order: PA2 high with PA5/PA7 first, then its idle level): %s" % ["%02X/%02X %02X/%02X" % s for s in tjl])
    devl = T_dev(hl, mods)
    T.check(devl.xfer(bytes([2, 4, 0x10, 1, 0x8F, 1])) == bytes([7, 2, 0x10, 0]) and hl.cpu.sfr[0x80] & 0x04,
            "low board: 0x8F 01 drives PA2 high")

    # ---- 5. 0x84
    n0, c0 = len(rec.log), cpu.cycles
    ntrig0 = len([t for t in rec.trigs if not t[1]])
    rep = x(bytes([2, 4, 0x10, 1, 0x84, 2]))
    arm = [e for e in rec.log[n0:] if not e[5]]       # the sequence's own writes (not the handler's)
    names = [(e[1], e[2]) for e in arm if e[1] in ("GPIFABORT", "GPIFIDLECTL", "FIFORESET", "GPIFTCB3", "GPIFTRIG",
                                                     "GPIFREADYCFG")]
    c_abort = next(e[3] for e in arm if e[1] == "GPIFABORT")
    c_trig = next(e[3] for e in arm if e[1] == "GPIFTRIG")
    T.check(rep == bytes([7, 2, 0x10, 0]), "0x84 replies 07 02 10 00 after the sequence")
    T.check(names == [("GPIFABORT", 0xFF), ("GPIFIDLECTL", 0x01), ("GPIFREADYCFG", 0x60), ("GPIFIDLECTL", 0x20),
                      ("GPIFIDLECTL", 0x22), ("GPIFIDLECTL", 0x23), ("FIFORESET", 0x80), ("FIFORESET", 0x02),
                      ("FIFORESET", 0x04), ("FIFORESET", 0x06), ("FIFORESET", 0x08), ("FIFORESET", 0x00),
                      ("GPIFIDLECTL", 0x37), ("GPIFTCB3", 0xFF), ("GPIFTRIG", 0x06)],
            "0x84: abort, CTL 01/20/22/23, FIFORESET 80,2,4,6,8,0, CTL 37, TCB3 FF, GPIFTRIG 06 (design 6.3)")
    t = {}
    for e in arm:
        if e[1] == "GPIFIDLECTL":
            t[e[2]] = e[4]
    gaps = [t[0x20] - t[0x01], t[0x22] - t[0x20], t[0x23] - t[0x22]]
    T.check(all(g >= 0.5e-3 for g in gaps), "0x84 CTL steps at least 0.5 ms apart (%s ms)" %
            ", ".join("%.2f" % (g * 1e3) for g in gaps))
    isr_trigs_in_arm = [tc for tc, isr_ in rec.trigs if isr_ and c_abort < tc < c_trig]
    handler_runs = [c for c in rec.entries if c_abort < c < c_trig]
    T.check(not isr_trigs_in_arm and handler_runs and len([t_ for t_ in rec.trigs if not t_[1]]) == ntrig0 + 1,
            "no re-trigger by the handler while arming (it ran %d time(s), for the abort's GPIFDONE); exactly one "
            "trigger by the sequence" % len(handler_runs))

    # ---- 6. endless re-trigger and latency
    c1 = cpu.cycles
    h.run_steps(60_000, lambda: False)
    lat = latencies(rec, c1)
    T.check(len(lat) > 100, "endless capture: %d GPIFDONE -> re-trigger cycles in %.1f ms of idle front end"
            % (len(lat), (cpu.cycles - c1) / CPU_HZ * 1e3))
    worst = max(a for a, b in lat) / CPU_HZ * 1e6
    worst_e = max(b for a, b in lat) / CPU_HZ * 1e6
    T.check(worst < 5 and worst_e < 5, "latency idle loop: GPIFDONE -> GPIFTRIG max %.2f us, entry -> GPIFTRIG max "
            "%.2f us (< 5 us)" % (worst, worst_e))
    # under load: a 30-byte PicL read over I2C and an A9 EEPROM read on EP0
    picl, ee = I.Pic(0x40, "PicL"), I.Eeprom(0xA4, bytes(range(256)) * 32)
    fx.slaves = {0x20: picl, 0x52: ee}
    picl.reply = (0x00, bytes(range(30)))
    c2 = cpu.cycles
    rep = x(bytes([1, 3, 0x40, 30, 0x90]))
    T.check(rep is not None and rep[:3] == bytes([1, 32, 0x40]) and rep[4:34] == bytes(range(30)),
            "30-byte PicL read relayed while the GPIF re-triggers")
    T.check(h.request(T.std(0x40, 0xA4, 0xA5, 0x1234), "A4") == b"", "A4 select")
    got = h.request(T.std(0xC0, 0xA9, 0x0100, 0x1234, 64), "A9")
    T.check(got == bytes(range(256))[0:64], "A9 64-byte EEPROM read on EP0 while the GPIF re-triggers")
    lat2 = latencies(rec, c2)
    w2 = max(a for a, b in lat2) / CPU_HZ * 1e6
    w2e = max(b for a, b in lat2) / CPU_HZ * 1e6
    T.check(len(lat2) > 200 and w2 < 5 and w2e < 5,
            "latency under load (I2C relay + EP0): %d re-triggers, GPIFDONE -> GPIFTRIG max %.2f us, entry -> "
            "GPIFTRIG max %.2f us (< 5 us)" % (len(lat2), w2, w2e))

    c3 = x(bytes([1, 3, 0x10, 7, 0xC2]))
    c4 = x(bytes([1, 3, 0x10, 7, 0xC2]))
    T.check(c3[4 + 3] != c4[4 + 3] and c3[4 + 6] == 1, "op 0xC2: re-trigger counter moves (%d -> %d), PA2 boot level 1"
            % (c3[7], c4[7]))
    T.check(devl.xfer(bytes([1, 3, 0x10, 7, 0xC2]))[4 + 6] == 0, "op 0xC2 on the low board: PA2 boot level 0")

    # ---- 7. EP6 stall watchdog, suspend
    T.check(h.request(T.std(0x02, 3, 0, 0x86), "halt ep6") == b"", "SET_FEATURE(ENDPOINT_HALT, 0x86) acked")
    h.run_steps(5000, lambda: False)
    T.check(not (fx.reg[0xE6A5] & 0x01), "EP6 stall cleared by the main loop's watchdog (design 6.4)")
    rep = x(bytes([1, 3, 0x10, 0x0B, 0x02]))
    T.check(rep is not None and rep[4:15] == b"ep 6 stall\x00", "op 0x02 then reports 'ep 6 stall': %r" % rep)
    n0 = len(rec.log)
    fx.host_irq(mods[1].USBIRQ, 0x08)
    pcon = []
    oldsw = fx.swrite

    def sw(c, a, v):
        if a == 0x87 and v & 1:
            pcon.append(c.cycles)
            c.sfr[0xD8] |= 0x10   # the host resumes at once: wake-up interrupt request (EICON.4 RESI)
        return oldsw(c, a, v)
    fx.swrite = sw
    h.run_steps(5000, lambda: False)
    fx.swrite = oldsw
    sus = [(e[1], e[2]) for e in rec.log[n0:] if e[1] in ("WAKEUPCS", "SUSPEND")]
    T.check(sus and sus[0][0] == "WAKEUPCS" and sus[0][1] & 0xC0 == 0xC0 and sus[1][0] == "SUSPEND" and pcon,
            "suspend: wake-up flags cleared, SUSPEND written, 8051 idle (PCON.0)")
    T.check(not (cpu.sfr[0xD8] & 0x10) and cpu.sfr[0xD8] & 0x20, "resume interrupt enabled (ERESI) and its flag cleared")
    T.check(x(bytes([3, 1, 0x10])) is not None, "EP1 answers after the resume")
    T.check(not cpu.uninit_reads, "no read of memory the image does not initialise: %r" % (sorted(cpu.uninit_reads),))
    print("\n%d failed" % len(T.fails) if T.fails else "\nall passed")
    return 1 if T.fails else 0


class T_dev:
    """EP1 on an already booted Host: bus reset, SET_CONFIGURATION, then xfer() as test_ep1.Dev."""

    def __init__(self, h, mods):
        self.h, self.fx, self.cpu = h, h.fx, h.cpu
        self.fx.host_irq(mods[1].USBIRQ, 0x10)
        h.run_steps(2000, lambda: False)
        assert h.request(T.std(0x00, 9, 1), "set config") == b""
        assert h.run_steps(100_000, lambda: self.fx.out_armed)

    def xfer(self, pkt):
        assert self.fx.send(self.cpu, pkt), "EP1 OUT NAKed"
        assert self.h.run_steps(2_000_000, lambda: self.fx.in_busy), "no reply to %s" % pkt.hex()
        rep = self.fx.recv()
        assert self.h.run_steps(100_000, lambda: self.fx.out_armed)
        return rep


if __name__ == "__main__":
    sys.exit(main())
