"""Functional tests of the bring-up stage builds hw1 and hw2 (design section 16; milestone F5 task).

usage: python -I firmware/test/test_stages.py

1. build.py --stage hw1/hw2 twice each (different scratch dirs) -> byte-identical, equal to the committed
   firmware/rpl-f135p-hw1.hex / -hw2.hex; image range checks; the full image is unchanged
2. hw1 in the emulator, with every register write logged (XDATA 0xE400-0xE6FF and SFRs): enumerates as 0F05:F135
   with bcdDevice 0x01F1; answers the FX2-node STATUS and version packets (design 16 row HW-1); a relay to a PIC
   gets 07 02 addr 02; 0x84/0x8F are unknown opcodes; vendor A4 STALLs; and through all of it: no I2C register
   written, no I2C frame, none of the pin / IFCLK / GPIF / FIFO-interface / INT4 registers written
3. hw2 in the emulator: bcdDevice 0x01F2; its pin, IFCLK, GPIF and WAVEDATA writes (order and values, from reset
   through renumeration, and for one 0x84) are equal to the full image's; no I2C register written, no I2C frame;
   relays refused with 07 02 addr 02; 0xC2 reports PA2's boot level

Needs the emulator (PAKON_EMU_DIR, default work/decomp/firmware/tools); prints SKIP without it.
"""
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
sys.dont_write_bytecode = True
import test_enum as T  # noqa: E402

I2C_REGS = {0xE678, 0xE679, 0xE67A}                           # I2CS, I2DAT, I2CTL
# what hw1 must leave as the boot ROM left it (design 6, 7, 8.1): IFCONFIG, EP6 FIFO interface, GPIF interrupt
# set-up, port configuration, the whole GPIF register block, WAVEDATA; SFRs: ports and their output enables,
# GPIFTRIG, EXIF, EIE/EIP (INT4)
IMAGE_X = ({0xE601, 0xE61A, 0xE624, 0xE625, 0xE660, 0xE661, 0xE668, 0xE670, 0xE671, 0xE672}
           | set(range(0xE6C0, 0xE700)) | set(range(0xE400, 0xE480)))
IMAGE_S = {0x80, 0x90, 0xA0, 0xB0, 0xB1, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xBB, 0x91, 0xE8, 0xF8}


class Log:
    """Every XDATA register write (0xE400-0xE6FF) and every SFR write, in order."""

    def __init__(self, cpu):
        self.w = []
        ox, osw = cpu.xwrite, cpu.swrite

        def xw(a, v):
            if 0xE400 <= a < 0xE700:
                self.w.append(("X", a, v))
            return ox(a, v)

        def sw(a, v):
            self.w.append(("S", a, v))
            return osw(a, v)
        cpu.xwrite, cpu.swrite = xw, sw

    def image(self, lo=0, hi=None):
        """The pin/IFCLK/GPIF/FIFO-interface/INT4 writes among self.w[lo:hi]."""
        return [e for e in self.w[lo:hi] if (e[0] == "X" and e[1] in IMAGE_X) or (e[0] == "S" and e[1] in IMAGE_S)]

    def i2c(self):
        return [e for e in self.w if e[0] == "X" and e[1] in I2C_REGS]


def symbols(obj):
    sym = {}
    with open(os.path.join(obj, "own.map"), errors="replace") as f:
        for ln in f:
            p = ln.split()
            if len(p) >= 3 and p[0] == "C:" and p[2].startswith("_"):
                sym[p[2]] = int(p[1], 16)
    return sym


class Dev:
    """One image in the emulator, logged from reset, renumerated, enumerated at high speed and configured."""

    def __init__(self, hexpath, obj, mods, pa=0xFF):
        self.h = T.Host(hexpath, symbols(obj)["_delay_1ms"], mods)
        self.h.measured = 11996          # delay_1ms cost (measured in test_enum.py); fast-forwarded from the start
        self.fx, self.cpu = self.h.fx, self.h.cpu
        self.fx.pins_a = pa
        self.log = Log(self.cpu)
        self.h.renumerate()
        self.boot_writes = len(self.log.w)
        self.fx.host_irq(mods[1].USBIRQ, 0x10)
        self.h.run_steps(2000, lambda: False)
        self.fx.host_irq(mods[1].USBIRQ, 0x20)
        self.h.run_steps(2000, lambda: False)
        self.dev = self.h.request(T.get_desc(1, 0, 18), "device")
        assert self.h.request(T.std(0x00, 9, 1), "set config") == b""
        assert self.h.run_steps(100_000, lambda: self.fx.out_armed), "EP1 OUT not armed"

    def xfer(self, pkt):
        assert self.fx.send(self.cpu, pkt), "EP1 OUT NAKed"
        assert self.h.run_steps(2_000_000, lambda: self.fx.in_busy), "no reply to %s" % pkt.hex()
        rep = self.fx.recv()
        assert self.h.run_steps(100_000, lambda: self.fx.out_armed), "EP1 OUT not re-armed"
        return rep

    def bcd(self):
        return self.dev[12] | self.dev[13] << 8


def common_checks(d, name):
    """Packets and refusals both stage builds answer alike (no I2C in either)."""
    x = d.xfer
    T.check(x(bytes([3, 1, 0x10])) == bytes([3, 2, 0x10, 0x00]), "%s: FX2 STATUS 03 01 10 -> 03 02 10 00" % name)
    T.check(x(bytes([1, 3, 0x10, 2, 3])) == bytes([1, 4, 0x10, 0x08, 0x0F, 0x03]),
            "%s: version 01 03 10 02 03 -> 01 04 10 08 0F 03" % name)
    T.check(x(bytes([4, 3, 0x10, 0, 0x85])) == bytes([7, 2, 0x10, 0]), "%s: clear STATUS 0x85 acked" % name)
    d.fx.pins_a = 0xFE
    T.check(x(bytes([3, 1, 0x10])) == bytes([3, 2, 0x10, 0x80]), "%s: STATUS bit 7 follows PA0 (low)" % name)
    d.fx.pins_a = 0xFF
    T.check(x(bytes([3, 1, 0x10])) == bytes([3, 2, 0x10, 0x00]), "%s: STATUS bit 7 clear again (PA0 high)" % name)
    refusals = [bytes([3, 1, 0x40]), bytes([1, 3, 0x40, 1, 0x83]), bytes([2, 4, 0x40, 1, 0x80, 0]),
                bytes([4, 3, 0x44, 0, 0x00]), bytes([3, 1, 0x24])]
    T.check(all(x(p) == bytes([7, 2, p[2], 2]) for p in refusals),
            "%s: relays (types 1-4 to PicL/PicM) refused with 07 02 addr 02" % name)
    T.check(d.h.request(T.std(0x40, 0xA4, 0xA5, 0x1234), "A4") is None and
            d.h.request(T.std(0xC0, 0xA9, 0, 0x1234, 8), "A9") is None, "%s: vendor A4/A9 STALL (no I2C)" % name)


def main():
    tmp = T.tempfile.mkdtemp(prefix="fwstage_")
    built = {}
    for stage in ("hw1", "hw2"):
        outs = []
        for k in "ab":
            out, obj = os.path.join(tmp, stage + k + ".hex"), os.path.join(tmp, stage + k + "_obj")
            r = T.subprocess.run([sys.executable, "-I", os.path.join(T.FW, "build.py"), "--stage", stage,
                                  "--out", out, "--obj", obj], stdout=T.subprocess.PIPE,
                                 stderr=T.subprocess.STDOUT, text=True, timeout=200)
            if r.returncode:
                print(r.stdout)
                raise SystemExit("build failed")
            outs.append((out, obj))
        built[stage] = outs[0]
        committed = os.path.join(T.FW, "rpl-f135p-%s.hex" % stage)
        T.check(T.read_bytes(outs[0][0]) == T.read_bytes(outs[1][0]), "%s: two builds byte-identical" % stage)
        T.check(os.path.exists(committed) and T.read_bytes(committed) == T.read_bytes(outs[0][0]),
                "%s: committed %s equals a fresh build" % (stage, os.path.basename(committed)))
        mem = T.parse_hex_strict(outs[0][0])
        T.check(max(mem) < 0x1B40 and 0x1F92 not in mem and 0x3F92 not in mem,
                "%s: image inside 0x0000-0x1B3F, nothing at 0x1F92/0x3F92 (%d bytes)" % (stage, len(mem)))
    full = T.build(tmp, "full")
    T.check(T.read_bytes(full[0]) == T.read_bytes(os.path.join(T.FW, "rpl-f135p.hex")),
            "full: committed firmware/rpl-f135p.hex equals a fresh build (unchanged by the stage switch)")
    T.check(T.parse_hex_strict(built["hw1"][0])[0x53] == 0x32, "hw1: INT4 vector is a bare RETI")

    mods = T.load_emulator()
    if mods is None:
        return 1 if T.fails else 0

    # ---- hw1
    d = Dev(*built["hw1"], mods)
    T.check((d.dev[8] | d.dev[9] << 8, d.dev[10] | d.dev[11] << 8, d.bcd()) == (0x0F05, 0xF135, 0x01F1),
            "hw1: enumerates as 0F05:F135 rev %04X (0x01F1)" % d.bcd())
    common_checks(d, "hw1")
    x = d.xfer
    T.check(x(bytes([2, 4, 0x10, 1, 0x84, 2])) == bytes([7, 2, 0x10, 0]) and
            x(bytes([2, 4, 0x10, 1, 0x8F, 0])) == bytes([7, 2, 0x10, 0]) and
            x(bytes([3, 1, 0x10]))[3] & 0x20, "hw1: 0x84 and 0x8F are unknown opcodes (STATUS bit 5), nothing armed")
    ident = bytes(x(bytes([1, 3, 0x10, 21, 0x02]))[4:]).rstrip(b"\0")
    T.check(ident == b"rpl-f135p 0.2 hw1", "hw1: op 0x02 identity %r" % ident)
    img = d.log.image()
    T.check(not img, "hw1: no pin/IFCLK/GPIF/FIFO-interface/INT4 register written (%d writes, first %r)"
            % (len(img), ["%s%04X=%02X" % e for e in img[:5]]))
    T.check(not d.log.i2c() and not d.fx.frames, "hw1: no I2C register written, no I2C frame on the bus")
    T.check(d.fx.reg[0xE600] & 0x18 == 0x10 and d.fx.gpif_triggers == 0, "hw1: CPUCS 48 MHz; GPIF never triggered")
    xs = sorted({a for k, a, v in d.log.w if k == "X"})
    print("      hw1 wrote XDATA registers: %s" % " ".join("%04X" % a for a in xs))
    T.check(not d.cpu.uninit_reads, "hw1: no read of uninitialised memory")

    # ---- hw2 against the full image
    d2 = Dev(*built["hw2"], mods)
    df = Dev(*full, mods)
    T.check(d2.bcd() == 0x01F2 and df.bcd() == 0x0101, "hw2: bcdDevice %04X (full image %04X)" % (d2.bcd(), df.bcd()))
    i2, i_f = d2.log.image(0, d2.boot_writes), df.log.image(0, df.boot_writes)
    T.check(len(i_f) > 100 and i2 == i_f,
            "hw2: pin/IFCLK/GPIF/WAVEDATA writes from reset to renumeration equal the full image's (%d writes)" % len(i_f))
    common_checks(d2, "hw2")
    n2, nf = len(d2.log.w), len(df.log.w)
    arm = bytes([2, 4, 0x10, 1, 0x84, 2])
    T.check(d2.xfer(arm) == df.xfer(arm) == bytes([7, 2, 0x10, 0]), "hw2: 0x84 acked like the full image")
    a2, af = d2.log.image(n2), df.log.image(nf)
    T.check(a2 and a2 == af and ("S", 0xBB, 0x06) in a2, "hw2: the 0x84 arm sequence writes equal the full image's")
    T.check(d2.xfer(bytes([1, 3, 0x10, 7, 0xC2]))[4 + 6] == 1, "hw2: op 0xC2 reports PA2's boot level (1 here)")
    ident = bytes(d2.xfer(bytes([1, 3, 0x10, 21, 0x02]))[4:]).rstrip(b"\0")
    T.check(ident == b"rpl-f135p 0.2 hw2", "hw2: op 0x02 identity %r" % ident)
    T.check(not d2.log.i2c() and not d2.fx.frames, "hw2: no I2C register written, no I2C frame on the bus")
    T.check(df.log.i2c(), "control: the full image does write the I2C registers (I2CTL at start-up)")
    T.check(not d2.cpu.uninit_reads, "hw2: no read of uninitialised memory")

    print("\n%d failed" % len(T.fails) if T.fails else "\nall passed")
    return 1 if T.fails else 0


if __name__ == "__main__":
    sys.exit(main())
