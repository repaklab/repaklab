"""Functional tests of our own FX2 firmware (milestone F1).

usage: python -I firmware/test/test_enum.py

1. build.py twice (different scratch dirs) -> byte-identical hex, and equal to the committed firmware/pakon-fx35-fw.hex
2. image checks: record layout, everything inside 0x0000-0x1B3F, nothing at 0x1F92/0x3F92
3. the image runs in our 8051/FX2 emulator: start-up registers, ~3 s DISCON/RENUM renumeration, then the host
   enumerates it: descriptor fetch (parsed and checked), SET_CONFIGURATION, status/halt/interface requests, STALL for
   what must STALL (vendor request, bad string index)

The emulator (mcs51emu.py + fx2model.py) is ours; it lives in work/decomp/firmware/tools/ for now (override with
PAKON_EMU_DIR). The 1 ms delay helper is measured once for real (exactly 12000 cycles) and then fast-forwarded.
"""
import os
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True
HERE = os.path.dirname(os.path.abspath(__file__))
FW = os.path.dirname(HERE)
ROOT = os.path.dirname(FW)
EMU = os.environ.get("PAKON_EMU_DIR", os.path.join(ROOT, "work", "decomp", "firmware", "tools"))

fails = []


def check(cond, what):
    print(("ok    " if cond else "FAIL  ") + what)
    if not cond:
        fails.append(what)


def build(tmp, name):
    out = os.path.join(tmp, name + ".hex")
    obj = os.path.join(tmp, name + "_obj")
    r = subprocess.run([sys.executable, "-I", os.path.join(FW, "build.py"), "--out", out, "--obj", obj],
                       stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=200)
    if r.returncode:
        print(r.stdout)
        raise SystemExit("build failed")
    return out, obj


def read_bytes(p):
    with open(p, "rb") as f:
        return f.read()


def parse_hex_strict(path):
    """Standard Intel HEX: only type 00 records (<= 16 bytes) and one final type 01; returns {addr: byte}."""
    mem, lines = {}, read_bytes(path).decode("ascii").split("\n")
    assert lines[-1] == "" and lines[-2] == ":00000001FF", "no end record"
    last = -1
    for ln in lines[:-2]:
        b = bytes.fromhex(ln[1:])
        assert ln[0] == ":" and sum(b) & 0xFF == 0 and b[3] == 0 and b[0] <= 16
        addr = b[1] << 8 | b[2]
        assert addr > last, "records not in address order"
        for i in range(b[0]):
            mem[addr + i] = b[4 + i]
        last = addr + b[0] - 1
    return mem


# ---- descriptor parsing -------------------------------------------------------------------------------------
def parse_config(d):
    """Return (config fields, [interface dicts with endpoints]) and check the length bookkeeping."""
    assert d[0] == 9 and d[1] in (2, 7)
    total = d[2] | d[3] << 8
    assert total == len(d), "wTotalLength %d != %d" % (total, len(d))
    cfg = dict(type=d[1], n_if=d[4], value=d[5], attr=d[7], power_ma=d[8] * 2)
    ifs, i = [], 9
    while i < len(d):
        ln, ty = d[i], d[i + 1]
        if ty == 4:
            ifs.append(dict(num=d[i + 2], alt=d[i + 3], n_ep=d[i + 4], cls=d[i + 5], eps=[]))
        elif ty == 5:
            ifs[-1]["eps"].append((d[i + 2], d[i + 3] & 3, d[i + 4] | d[i + 5] << 8))
        else:
            raise AssertionError("unexpected descriptor type %d" % ty)
        i += ln
    assert i == len(d)
    return cfg, ifs


def utf16(d):
    assert d[1] == 3 and d[0] == len(d)
    return bytes(d[2:]).decode("utf-16-le")


# ---- emulator host model ------------------------------------------------------------------------------------
def load_emulator():
    if not os.path.isdir(EMU):
        print("SKIP  emulator tests: %s not found (set PAKON_EMU_DIR)" % EMU)
        return None
    sys.path.insert(0, EMU)
    import mcs51emu, fx2model
    return mcs51emu, fx2model


class Host:
    def __init__(self, hexpath, delay_addr, mods):
        self.emu, self.F = mods
        segs = self.emu.parse_ihex(hexpath)
        sys.path.insert(0, HERE)
        import ep1model
        import i2cmodel
        self.fx = i2cmodel.make(ep1model.make(self.F))()  # EP1 buffers + I2C master; no slaves unless a test adds them
        self.cpu = self.emu.CPU(self.fx)
        self.fx.install(self.cpu)
        self.cpu.load(segs)
        self.fx.reg[self.F.USBCS] = 0x80
        self.fx.reg[self.F.USBIRQ] = 0
        self.delay = delay_addr
        self.delay_calls = 0
        self.measured = None
        self._entry = None
        self.cpu.trace_hook = self.hook

    def hook(self, c, pc, op):
        if pc != self.delay:
            if self._entry and pc == self._entry[1]:
                self.measured = c.cycles - self._entry[0]
                self._entry = None
            return
        self.delay_calls += 1
        sp = c.sfr[c.SP]
        ret = c.iram[sp] << 8 | c.iram[sp - 1]
        if self.measured is None:
            self._entry = (c.cycles, ret)          # first call: run for real and measure
            return
        c.sfr[c.SP] = sp - 2                       # later calls: skip, charging the measured cost
        c.pc = ret
        c.insns += 1
        c.cycles += self.measured                  # the LCALL's own 4 cycles were already counted
        self.fx.tick(c, self.measured)
        raise Skip()

    def run_steps(self, n, until):
        for _ in range(n):
            try:
                self.cpu.step()
            except Skip:
                pass
            if until():
                return True
        return False

    def renumerate(self):
        fx = self.fx
        ok = self.run_steps(5_000_000, lambda: len(fx.discon_history) >= 2)
        assert ok, "no DISCON/reconnect"
        return fx.discon_history

    def request(self, pkt, label):
        fx = self.fx
        n0, t0 = len(fx.ep0_events), fx.time
        fx.host_setup(self.cpu, pkt)
        done = lambda: any(e[0] in ("HSNAK", "STALL") for e in fx.ep0_events[n0:])
        assert self.run_steps(200_000, done), "no answer to " + label
        ev = fx.ep0_events[n0:]
        if any(e[0] == "STALL" for e in ev):
            return None
        wlen = pkt[6] | pkt[7] << 8
        ptr = [e[1] for e in ev if e[0] == "SUDPTR"]
        m = self.cpu.mem
        if ptr:
            p = ptr[0]
            if pkt[3] in (2, 7):
                ln = m[p + 2] | m[p + 3] << 8
            else:
                ln = m[p]
            return bytes(m[p:p + min(ln, wlen)])
        cnt = [e[1] for e in ev if e[0] == "EP0BCL"]
        if cnt:
            return bytes(m[0xE740:0xE740 + min(cnt[-1], wlen)])
        return b""


class Skip(Exception):
    pass


def std(bm, br, val=0, idx=0, ln=0):
    return bytes([bm, br, val & 0xFF, val >> 8, idx & 0xFF, idx >> 8, ln & 0xFF, ln >> 8])


def get_desc(typ, idx, ln=255):
    return std(0x80, 6, typ << 8 | idx, 0, ln)


def main():
    tmp = tempfile.mkdtemp(prefix="fwtest_")
    h1, obj1 = build(tmp, "a")
    h2, _ = build(tmp, "b")
    committed = os.path.join(FW, "pakon-fx35-fw.hex")
    check(read_bytes(h1) == read_bytes(h2), "two builds are byte-identical (whole-file compare)")
    check(os.path.exists(committed) and read_bytes(committed) == read_bytes(h1),
          "committed firmware/pakon-fx35-fw.hex equals a fresh build")

    mem = parse_hex_strict(h1)
    check(max(mem) < 0x1B40 and 0x1F92 not in mem and 0x3F92 not in mem,
          "image inside 0x0000-0x1B3F, nothing at 0x1F92/0x3F92 (%d bytes, top %04X)" % (len(mem), max(mem)))
    check(mem[0] == 0x02, "reset vector is an LJMP")

    mods = load_emulator()
    if mods is None:
        return 1 if fails else 0
    F = mods[1]
    delay = None
    with open(os.path.join(obj1, "own.map"), errors="replace") as f:
        for ln in f:
            p = ln.split()
            if len(p) >= 3 and p[0] == "C:" and p[2] == "_delay_1ms":
                delay = int(p[1], 16)
    check(delay is not None, "found _delay_1ms in the map (%s)" % (delay and "%04X" % delay))
    host = Host(h1, delay, mods)
    fx, cpu = host.fx, host.cpu

    hist = host.renumerate()
    check(host.measured == 11996, "delay_1ms costs exactly 12000 cycles incl. LCALL (measured %s+4)" % host.measured)
    disc, recon = hist[0], hist[1]
    check(disc[1] is True and recon[1] is False, "DISCON set, then cleared")
    dt = recon[0] - disc[0]
    check(2.99 < dt < 3.02, "renumeration disconnect %.3f s (~3 s)" % dt)
    check(fx.reg[F.USBCS] & 0x02, "RENUM stays set (firmware handles EP0)")
    r = fx.reg
    check(r[F.CPUCS] & 0x18 == 0x10, "CPUCS: 48 MHz")
    check((r[0xE610], r[0xE611], r[0xE614]) == (0xA0, 0xA0, 0xE0), "EP1 OUT/IN bulk valid, EP6 IN bulk 512 quad")
    check(r[0xE604] == 0x00 and r[0xE60B] == 0x02 and r[0xE61A] == 0x4D, "FIFORESET released, REVCTL, EP6FIFOCFG")
    check(cpu.sfr[0xA8] == 0x80 and cpu.sfr[0xE8] == 0x04 and cpu.sfr[0xD8] & 0x20,
          "interrupts: only INT4 (GPIFDONE) and the resume interrupt; USB and I2C polled")

    # ---- enumeration, high speed ----
    fx.host_irq(F.USBIRQ, 0x10)
    host.run_steps(2000, lambda: False)
    fx.host_irq(F.USBIRQ, 0x20)
    host.run_steps(2000, lambda: False)

    dev = host.request(get_desc(1, 0, 64), "device")
    check(dev is not None and len(dev) == 18, "device descriptor fetched (18 bytes)")
    vid, pid, bcd = dev[8] | dev[9] << 8, dev[10] | dev[11] << 8, dev[12] | dev[13] << 8
    check((vid, pid) == (0x0F05, 0xF135), "VID:PID %04X:%04X" % (vid, pid))
    check(bcd >> 8 == 0x01, "bcdDevice %04X is ours (0x01xx)" % bcd)
    check(dev[7] == 64 and dev[4:7] == bytes(3) and dev[2:4] == b"\x00\x02" and dev[17] == 1, "EP0 64, USB 2.00, 1 config")
    check(host.request(get_desc(1, 0, 8), "device 8") == dev[:8], "wLength truncates the device descriptor")

    cfg9 = host.request(get_desc(2, 0, 9), "config 9")
    check(cfg9 is not None and len(cfg9) == 9 and (cfg9[2] | cfg9[3] << 8) == 39, "config header says 39 bytes")
    cfgd = host.request(get_desc(2, 0, 39), "config")
    cfg, ifs = parse_config(cfgd)
    check(cfg["n_if"] == 1 and cfg["value"] == 1 and cfg["attr"] == 0xA0 and cfg["power_ma"] == 100,
          "HS config: 1 interface, bus powered + remote wakeup, 100 mA")
    check(ifs[0]["num"] == 0 and ifs[0]["alt"] == 0 and ifs[0]["cls"] == 0xFF and ifs[0]["n_ep"] == 3,
          "interface 0 alt 0, vendor class, 3 endpoints")
    check(ifs[0]["eps"] == [(0x01, 2, 512), (0x81, 2, 512), (0x86, 2, 512)],
          "endpoints 0x01 OUT, 0x81 IN, 0x86 IN, bulk, 512, in that order")
    ocfg, oifs = parse_config(host.request(get_desc(7, 0, 255), "other-speed"))
    check(ocfg["type"] == 7 and oifs[0]["eps"] == [(0x01, 2, 64), (0x81, 2, 64)],
          "other-speed config (type 7) is the full-speed one: 0x01/0x81, 64 bytes, no EP6")
    q = host.request(get_desc(6, 0, 10), "qualifier")
    check(q is not None and len(q) == 10 and q[7] == 64 and q[8] == 1, "device qualifier: EP0 64, 1 other-speed config")

    s0 = host.request(get_desc(3, 0), "string 0")
    check(s0 == bytes([4, 3, 9, 4]), "string 0: LANGID 0x0409")
    strs = [utf16(host.request(get_desc(3, i), "string %d" % i)) for i in (1, 2, 3)]
    check(strs == ["Pakon", "F135-USB Film Scanner", "010-203-04"], "strings: %r" % strs)
    check(host.request(get_desc(3, 4), "string 4") is None, "string index 4 STALLs")
    check(host.request(get_desc(0x0F, 0), "BOS") is None, "BOS (not yet implemented) STALLs")
    check(host.request(get_desc(2, 1), "config 1") is None, "configuration index 1 STALLs")

    # ---- configuration and status ----
    check(host.request(std(0x80, 8, 0, 0, 1), "get config") == b"\x00", "GET_CONFIGURATION = 0 before SET")
    check(host.request(std(0x82, 0, 0, 0x86, 2), "ep6 status before config") is None, "endpoint status before configuration STALLs")
    check(host.request(std(0x00, 9, 1), "set config") == b"", "SET_CONFIGURATION(1) acked")
    check(host.request(std(0x80, 8, 0, 0, 1), "get config") == b"\x01", "GET_CONFIGURATION = 1")
    check(host.request(std(0x00, 9, 2), "set config 2") is None, "SET_CONFIGURATION(2) STALLs")
    check(host.request(std(0x80, 0, 0, 0, 2), "dev status") == b"\x00\x00", "GET_STATUS(device) bus powered, no wakeup")
    check(host.request(std(0x00, 3, 1), "set rw") == b"", "SET_FEATURE(remote wakeup)")
    check(host.request(std(0x80, 0, 0, 0, 2), "dev status") == b"\x02\x00", "GET_STATUS shows remote wakeup")
    check(host.request(std(0x82, 0, 0, 0x86, 2), "ep6 status") == b"\x00\x00", "GET_STATUS(EP 0x86) not halted")
    # EP6's halt is cleared at once by the main loop's stall watchdog (design 6.4; more in test_gpif.py)
    check(host.request(std(0x02, 3, 0, 0x86), "halt ep6") == b"", "SET_FEATURE(ENDPOINT_HALT, 0x86)")
    check(host.request(std(0x82, 0, 0, 0x86, 2), "ep6 status") == b"\x00\x00",
          "EP 0x86 halt cleared again by the stall watchdog")
    check(host.request(std(0x02, 1, 0, 0x86), "clear halt ep6") == b"", "CLEAR_FEATURE(ENDPOINT_HALT, 0x86)")
    check(host.request(std(0x82, 0, 0, 0x86, 2), "ep6 status") == b"\x00\x00", "EP 0x86 not halted")
    check(host.request(std(0x02, 3, 0, 0x85), "halt ep5") is None, "halt on a non-existent endpoint STALLs")
    check(host.request(std(0x81, 10, 0, 0, 1), "get if") == b"\x00", "GET_INTERFACE = 0")
    check(host.request(std(0x01, 11, 0, 0), "set if 0") == b"", "SET_INTERFACE(0, 0) acked")
    check(host.request(std(0x01, 11, 1, 0), "set if alt 1") is None, "SET_INTERFACE alt 1 STALLs")
    check(host.request(std(0x40, 0xA4, 0xA1, 0x1234), "A4 A1") is None, "vendor A4 with wValue other than 0x00A5 STALLs")
    check(host.request(std(0x40, 0xA4, 0xA5, 0x1234), "A4") == b"", "vendor A4 0x00A5 (calibration EEPROM) acked")
    check(host.request(std(0xC0, 0xA9, 0, 0x1234, 8), "A9") is None,
          "vendor A9 STALLs when no EEPROM acknowledges (no I2C slave in this test; reads: test_relay.py)")
    check(host.request(std(0x80, 0x0C, 0, 0, 2), "bad req") is None, "unknown standard request STALLs")

    # ---- full speed: descriptors swap ----
    fx.reg[F.USBCS] &= 0x7F
    fcfg, fifs = parse_config(host.request(get_desc(2, 0, 255), "fs config"))
    check(fcfg["type"] == 2 and fifs[0]["eps"] == [(0x01, 2, 64), (0x81, 2, 64)],
          "at full speed the current configuration has only 0x01/0x81, 64 bytes (no EP6)")
    hcfg, hifs = parse_config(host.request(get_desc(7, 0, 255), "fs other"))
    check(hcfg["type"] == 7 and len(hifs[0]["eps"]) == 3, "at full speed the other-speed configuration is the high-speed one")

    check(not cpu.uninit_reads, "no read of memory the image does not initialise: %r" % (sorted(cpu.uninit_reads),))
    print("\n%d failed" % len(fails) if fails else "\nall passed")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
