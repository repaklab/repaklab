"""Functional tests of our own FX2 firmware, milestone F3: I2C master, relay to the PICs, the design 5.6 choke point,
and the read-only calibration-EEPROM path (vendor A4/A9).

usage: python -I firmware/test/test_relay.py

1. replay: the XP captures of the original (work/captures/run2 and run4, xp_f135.txt: init, DevInfo, lamp, the run-4
   calibration) in file order: every EP1 packet and every A4/A9 control request goes to our firmware in the emulator,
   with PIC models that answer the captured reply and an EEPROM model holding the captured EEPROM bytes. Each reply
   must equal the captured one (STATUS of 0x10 without filler, design 5.8; PicL 0x92 is refused by design 5.6), and
   the I2C frames on the wire must be exactly the ones design 5.5 / 4 prescribe for that request
2. bus monitor: every frame of the whole run checked against design 5.6 by an independent implementation of the rules
   (i2cmodel.policy_violations); EEPROM model: no data byte ever written, contents unchanged
3. refusal vectors: every never-list command to every PIC address with types 1, 2 and 4, and bootloader / EEPROM /
   other addresses with every type: reply 07 02 addr 02 and nothing on the wire
4. error paths: no acknowledge (code 1), reply checksum (code 3), stuck bus (code 9 within the bound, then recovery),
   bad A4/A9 requests STALL with nothing on the wire
5. timing: >= 0.5 ms between query write and reply read; worst EP1 transaction < 50 ms

Needs the emulator (PAKON_EMU_DIR, default work/decomp/firmware/tools) and the captures (work/captures, gitignored).
"""
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
sys.dont_write_bytecode = True
import test_enum as T  # noqa: E402
import test_ep1 as E  # noqa: E402
import i2cmodel as I  # noqa: E402

CAPS = os.path.join(T.ROOT, "work", "captures")
RUNS = ("run2", "run4")
NEVER = I.NEVER


def parse_capture(path):
    """[('ep1', req, reply) | ('ctrl', setup8, data or None)] in file order (requests without a reply dropped)."""
    out, pending = [], None
    rx = re.compile(r"CTRL\s+bmRT=(\w\w) bReq=(\w\w) wValue=(\w{4}) wIndex=(\w{4}) wLength=(\d+)(?:\s+in\[\d+\]:\s*(.*))?")
    with open(path, encoding="utf-8-sig", errors="replace") as f:
        for line in f:
            m = rx.search(line)
            if m:
                bm, br, val, idx, ln = int(m[1], 16), int(m[2], 16), int(m[3], 16), int(m[4], 16), int(m[5])
                if br in (0xA4, 0xA9):
                    data = bytes.fromhex(m[6]) if m[6] else None
                    out.append(("ctrl", T.std(bm, br, val, idx, ln), data))
                continue
            t = line.split()
            kinds = [i for i, x in enumerate(t) if x in ("OUT", "IN")]
            if not kinds:
                continue
            i = kinds[0]
            data = []
            for x in t[i + 1:]:
                if len(x) == 2 and all(c in "0123456789ABCDEF" for c in x):
                    data.append(int(x, 16))
                else:
                    break
            if t[i] == "OUT":
                pending = bytes(data)
            elif pending is not None and data:  # (the summary line "EP6 IN completions: ..." carries no packet)
                out.append(("ep1", pending, bytes(data)))
                pending = None
    return out


def eeprom_image():
    """8 KB: the EEPROM bytes the captures show at their offsets, a fixed pattern elsewhere."""
    mem = bytearray((i * 7 + 3) & 0xFF for i in range(0x2000))
    for run in RUNS:
        p = os.path.join(CAPS, run, "xp_f135.txt")
        if os.path.exists(p):
            for kind, setup, data in parse_capture(p):
                if kind == "ctrl" and setup[1] == 0xA9 and data:
                    off = setup[2] | setup[3] << 8
                    mem[off:off + len(data)] = data
    return mem


def ck(addr8, bs):
    return (~(addr8 + sum(bs))) & 0xFF


def expected_frames(req):
    """The wire frames design 5.5 prescribes for one PIC request: [(addr8, bytes written or count read)]."""
    typ, ln, a = req[0], req[1], req[2]
    if typ == 1:
        f = [req[3] | 0x80, req[4]]
        return [(a, bytes(f + [ck(a, f)])), (a | 1, req[3] + 2)]
    if typ == 2:
        f = list(req[3:3 + ln - 1])
        return [(a, bytes(f + [ck(a, f)]))]
    if typ == 3:
        return [(a | 1, 1)]
    f = [0, req[4]]
    return [(a, bytes(f + [ck(a, f)]))]


def wire(frames):
    return [(f["addr8"], len(f["data"]) if f["read"] else bytes(f["data"])) for f in frames]


class Rig(E.Dev):
    def __init__(self, hexpath, delay, mods, eemem):
        super().__init__(hexpath, delay, mods)
        fx = self.fx
        self.picl, self.picm = I.Pic(0x40, "PicL"), I.Pic(0x44, "PicM")
        self.ee = I.Eeprom(0xA4, eemem)
        fx.slaves = {0x20: self.picl, 0x22: self.picm, 0x52: self.ee}
        self.worst = (0.0, None)

    def pic(self, addr8):
        return {0x40: self.picl, 0x44: self.picm}.get(addr8)

    def x(self, pkt, pin_low=None):
        t0 = self.fx.time
        rep = self.xfer(pkt, pin_low)
        dt = self.fx.time - t0
        if dt > self.worst[0]:
            self.worst = (dt, bytes(pkt).hex())
        return rep

    def ctrl(self, setup):
        return self.h.request(setup, "ctrl %s" % setup.hex())


def replay(rig, path):
    fx = rig.fx
    stats = dict(pic=0, fx2=0, ctrl=0, refused92=0)
    bad, gaps = [], []
    for kind, req, want in parse_capture(path):
        n0 = len(fx.frames)
        if kind == "ctrl":
            got = rig.ctrl(req)
            exp_wire = []
            if req[1] == 0xA9:
                off = req[2] | req[3] << 8
                exp_wire = [(0xA4, bytes([off >> 8, off & 0xFF])), (0xA5, req[6])]
            if got != (want if want is not None else b"") or wire(fx.frames[n0:]) != exp_wire:
                bad.append(("ctrl", req.hex(), want and want.hex(), got and got.hex(), wire(fx.frames[n0:])))
            stats["ctrl"] += 1
            continue
        a = req[2]
        if a == 0x10:
            low = bool(want[3] & 0x80) if want[0] in (1, 3) and len(want) > 3 else None
            got = rig.x(req, low)
            ok = (len(got) == 4 and got[1] == 2 and (got[0], got[2], got[3]) == (want[0], want[2], want[3])
                  if req[0] == 3 else got == want)
            ok = ok and len(fx.frames) == n0
            stats["fx2"] += 1
        else:
            pic = rig.pic(a)
            if want[0] == 1:
                pic.reply = (want[3], want[4:4 + req[3]])
            elif want[0] == 3:
                pic.reply = (want[3], None)
            forbidden = req[0] in (1, 2, 4) and req[4] in NEVER and not (req[4] == 0x97 and a == 0x44)
            got = rig.x(req)
            if forbidden:  # the original sends PicL 0x92 (type 4) once in run 4; ours refuses it (design 5.6)
                ok = got == bytes([7, 2, a, 2]) and len(fx.frames) == n0
                stats["refused92"] += 1
            else:
                ok = got == want and wire(fx.frames[n0:]) == expected_frames(req)
                if req[0] == 1 and ok:
                    gaps.append(fx.frames[n0 + 1]["t_start"] - fx.frames[n0]["t_stop"])
            stats["pic"] += 1
        if not ok:
            bad.append(("ep1", req.hex(), want.hex(), got.hex(), wire(fx.frames[n0:])))
    return stats, bad, gaps


def main():
    tmp = T.tempfile.mkdtemp(prefix="fwtest_")
    h1, obj1 = T.build(tmp, "a")
    h2, _ = T.build(tmp, "b")
    committed = os.path.join(T.FW, "pakon-fx35-fw.hex")
    T.check(T.read_bytes(h1) == T.read_bytes(h2), "two builds are byte-identical (whole-file compare)")
    T.check(T.read_bytes(committed) == T.read_bytes(h1), "committed firmware/pakon-fx35-fw.hex equals a fresh build")
    mods = T.load_emulator()
    if mods is None:
        return 1 if T.fails else 0
    delay = None
    with open(os.path.join(obj1, "own.map"), errors="replace") as f:
        for ln in f:
            p = ln.split()
            if len(p) >= 3 and p[0] == "C:" and p[2] == "_delay_1ms":
                delay = int(p[1], 16)
    eemem = eeprom_image()

    def fr(a, d):
        return dict(addr8=a, read=bool(a & 1), data=list(d))
    T.check(len(I.policy_violations([fr(0x40, [0, 0x92, 0]), fr(0x44, [1, 0x97, 1, 0]), fr(0x40, [1, 0x97, 1, 0]),
                                     fr(0x42, []), fr(0xA0, [0, 0]), fr(0xA4, [0, 0, 0x55]), fr(0xA5, [1]),
                                     fr(0xA4, [0, 0]), fr(0xA5, [1, 2])])) == 6,
            "the bus monitor's rule check flags forbidden frames (PicL 0x92/0x97, 0x42, 0xA0, EEPROM data byte, "
            "EEPROM read without offset) and passes allowed ones")

    # ---- 1. replay of the captures, 2. bus monitor
    all_gaps, rig = [], None
    for run in RUNS:
        path = os.path.join(CAPS, run, "xp_f135.txt")
        if not os.path.exists(path):
            print("SKIP  %s: capture not found" % path)
            continue
        rig = Rig(h1, delay, mods, eemem)
        T.check(rig.fx.r(I.I2CTL) == 0x00, "%s: I2CTL = 0x00 (100 kHz, polled)" % run)
        stats, bad, gaps = replay(rig, path)
        all_gaps += gaps
        T.check(not bad and stats["pic"] > 50,
                "%s: replies and wire frames as captured / prescribed: %r%s"
                % (run, stats, "" if not bad else "; first diffs %r" % bad[:3]))
        fx = rig.fx
        T.check(not I.policy_violations(fx.frames), "%s: bus monitor, %d frames, none against design 5.6 %r"
                % (run, len(fx.frames), I.policy_violations(fx.frames)[:3]))
        T.check(not fx.violations, "%s: no I2C protocol misuse %r" % (run, fx.violations[:3]))
        reads = [f for f in fx.frames if f["read"]]
        T.check(all(f["master_nak"] and f["t_stop"] for f in reads) and all(f["t_stop"] for f in fx.frames),
                "%s: every read ends with the master's NAK, every frame with a STOP" % run)
        T.check(not rig.picl.bad_checksums and not rig.picm.bad_checksums,
                "%s: every write frame carries the checksum the PIC expects (address byte included)" % run)
        T.check(rig.ee.data_bytes_written == 0 and bytes(rig.ee.mem) == rig.ee.orig,
                "%s: EEPROM model: %d reads, no data byte written, contents unchanged"
                % (run, sum(1 for f in fx.frames if f["addr8"] == 0xA5)))
        T.check(rig.worst[0] < 0.050, "%s: worst EP1 transaction %.2f ms (%s) < 50 ms"
                % (run, rig.worst[0] * 1e3, rig.worst[1]))
        T.check(not rig.cpu.uninit_reads, "%s: no read of uninitialised memory %r" % (run, sorted(rig.cpu.uninit_reads)))
    if all_gaps:
        T.check(min(all_gaps) >= 0.5e-3 and max(all_gaps) < 1.0e-3,
                "query write STOP -> reply read START: %.3f..%.3f ms over %d reads (>= 0.5 ms)"
                % (min(all_gaps) * 1e3, max(all_gaps) * 1e3, len(all_gaps)))
    if rig is None:
        rig = Rig(h1, delay, mods, eemem)

    # ---- 3. refusal vectors: nothing on the wire
    fx, x = rig.fx, rig.x
    n0, wrong = len(fx.frames), []
    for a in I.PIC_ADDRS:
        for c in NEVER:
            if c == 0x97 and a in I.PICM_ADDRS:
                continue
            for pkt in (bytes([1, 3, a, 1, c]), bytes([2, 4, a, 1, c, 0]), bytes([2, 5, a, 2, c, 0, 0x55]),
                        bytes([4, 3, a, 0, c])):
                if x(pkt) != bytes([7, 2, a, 2]):
                    wrong.append(pkt.hex())
    T.check(not wrong and len(fx.frames) == n0,
            "never-list commands %s to every PIC address, types 1/2/4: all 07 02 addr 02, nothing on the wire%s"
            % (" ".join("%02X" % c for c in NEVER), "" if not wrong else " %r" % wrong[:4]))
    for a in (0x22, 0x26, 0x42, 0x46, 0x2A, 0x3A, 0xA0, 0xA2, 0xA4, 0xA6, 0x00, 0x12, 0x30, 0x48, 0xFE, 0x41, 0x45):
        for pkt in (bytes([1, 3, a, 1, 0x02]), bytes([2, 4, a, 1, 0x80, 0]), bytes([3, 1, a]), bytes([4, 3, a, 0, 0x8A]),
                    bytes([2, 5, a, 2, 0x00, 0x00, 0x00])):
            if x(pkt) != bytes([7, 2, a, 2]):
                wrong.append(pkt.hex())
    T.check(not wrong and len(fx.frames) == n0,
            "bootloader (22 26 42 46 2A 3A), EEPROM (A0 A2 A4 A6), other and odd addresses, types 1-4: refused, "
            "nothing on the wire%s" % ("" if not wrong else " %r" % wrong[:4]))
    T.check(x(bytes([2, 4, 0x40, 1, 0x97, 1])) == bytes([7, 2, 0x40, 2]) and len(fx.frames) == n0,
            "0x97 to PicL (EEPROM write there): refused")
    T.check(x(bytes([2, 4, 0x44, 1, 0x97, 1])) == bytes([7, 2, 0x44, 0]) and
            wire(fx.frames[n0:]) == [(0x44, bytes([1, 0x97, 1, ck(0x44, [1, 0x97, 1])]))],
            "0x97 to PicM (RAM flag): relayed")
    n0 = len(fx.frames)
    rig.picl.reply = (0x08, bytes(12))
    r1 = x(bytes([1, 3, 0x40, 12, 0x0B]))
    rig.picl.reply = (0x08, bytes(4))
    r2 = x(bytes([1, 3, 0x40, 4, 0x93]))
    T.check(r1[:4] == bytes([1, 14, 0x40, 0x08]) and r2[:4] == bytes([1, 6, 0x40, 0x08]) and
            x(bytes([2, 7, 0x40, 4, 0x95, 1, 2, 3, 4])) == bytes([7, 2, 0x40, 0]) and len(fx.frames) == n0 + 5,
            "dx-diag's user-approved PicL 0x0B / 0x93 reads and 0x95 (RAM) write are relayed (deny-list, no firmware change)")
    n0 = len(fx.frames)
    for pkt in (bytes([1, 3, 0x40, 0, 0x02]), bytes([1, 3, 0x40, 31, 0x90]), bytes([1, 4, 0x40, 1, 0x02, 0]),
                bytes([2, 3, 0x40, 0, 0x80]), bytes([2, 5, 0x40, 1, 0x80, 0, 0]), bytes([2, 33, 0x40, 30, 0x82] + [0] * 30),
                bytes([3, 2, 0x40, 0]), bytes([4, 3, 0x40, 1, 0x8A]), bytes([4, 4, 0x40, 0, 0x8A, 0])):
        if x(pkt) != bytes([7, 2, 0x40, 2]):
            wrong.append(pkt.hex())
    T.check(not wrong and len(fx.frames) == n0,
            "malformed relays (N 0/31, n 0/30, length mismatch, type 4 header != 0): code 2, nothing on the wire%s"
            % ("" if not wrong else " %r" % wrong[:4]))
    long_w = bytes([2, 32, 0x40, 29, 0x82] + list(range(29)))
    T.check(x(long_w) == bytes([7, 2, 0x40, 0]) and len(fx.frames[n0][ "data"]) == 32,
            "longest write (n = 29): one 32-byte frame")

    # ---- 4. error paths
    n0 = len(fx.frames)
    T.check(x(bytes([3, 1, 0x24])) == bytes([7, 2, 0x24, 1]) and x(bytes([2, 4, 0x20, 1, 0x80, 0])) == bytes([7, 2, 0x20, 1]),
            "F-135 addresses with no PIC there: code 1 (address not acknowledged)")
    T.check(all(f["acked"] is False and f["t_stop"] for f in fx.frames[n0:]), "... address NAKed, then STOP")
    rig.picl.reply, rig.picl.corrupt_ck = (0x08, bytes([1, 2, 3, 4])), True
    T.check(x(bytes([1, 3, 0x40, 4, 0x88])) == bytes([7, 2, 0x40, 3]), "reply checksum wrong: code 3")
    T.check(x(bytes([1, 3, 0x40, 4, 0x88])) == bytes([1, 6, 0x40, 0x08, 1, 2, 3, 4]), "next read fine again")
    rig.picl.reply = (0x08, bytes(range(30)))
    t0 = fx.time
    T.check(x(bytes([1, 3, 0x40, 30, 0x90])) == bytes([1, 32, 0x40, 0x08]) + bytes(range(30)),
            "30-byte read in %.2f ms" % ((fx.time - t0) * 1e3))
    cnt = x(bytes([1, 3, 0x10, 6, 0xC2]))
    T.check(cnt[4] >= 2 and cnt[6] == 1, "0xC2 counters: NAK %d, timeout %d, checksum %d" % (cnt[4], cnt[5], cnt[6]))

    fx.stuck = True
    assert fx.send(rig.cpu, bytes([3, 1, 0x40]))
    t0 = fx.time
    rig.h.run_steps(3_000_000, lambda: fx.in_busy)
    dt = fx.time - t0
    rep = fx.recv()
    sf = fx.frames[-1]
    p1, p2 = sf["t_stop_req"] - sf["t_start"], t0 + dt - sf["t_stop_req"]
    T.check(rep == bytes([7, 2, 0x40, 9]) and 0.019 < p1 < 0.022 and 0.019 < p2 < 0.022,
            "SCL held low: code 9; byte phase gave up after %.2f ms, STOP wait after %.2f ms (20 ms each, design 5.5; "
            "host allows 2000 ms)" % (p1 * 1e3, p2 * 1e3))
    rig.settle()
    fx.unstick()
    rig.picl.reply = (0x00, None)
    T.check(x(bytes([3, 1, 0x40])) == bytes([3, 2, 0x40, 0x00]), "bus released: next STATUS read works")

    # A4 / A9 edge cases: STALL, nothing on the wire
    n0 = len(fx.frames)
    S = T.std
    stalls = [S(0x40, 0xA4, 0x00A1, 0x1234), S(0x40, 0xA4, 0x00A3, 0x1234), S(0x40, 0xA4, 0x0001, 0x1234),
              S(0x40, 0xA4, 0x00A5, 0x1234, 1), S(0xC0, 0xA9, 0x2000, 0x1234, 8), S(0xC0, 0xA9, 0x1FFC, 0x1234, 8),
              S(0xC0, 0xA9, 0, 0x1234, 0), S(0xC0, 0xA9, 0, 0x1234, 65), S(0x40, 0xA9, 0, 0x1234, 8),
              S(0x40, 0xA2, 0, 0x1234, 8), S(0xC0, 0xA2, 0, 0x1234, 8), S(0x40, 0xA3, 0xE000, 0, 1),
              S(0xC0, 0xAC, 0, 0, 8), S(0x40, 0xA8, 0, 0, 0)]
    res = [rig.ctrl(s) for s in stalls]
    T.check(all(r is None for r in res) and len(fx.frames) == n0,
            "A4 other than 0x00A5, A9 beyond 0x1FFF / length 0 or 65 / OUT, A2, A3, A8, AC: STALL, nothing on the wire")
    T.check(rig.ctrl(S(0x40, 0xA4, 0x00A5, 0x1234)) == b"" and rig.ctrl(S(0xC0, 0xA9, 0x1FC0, 0x1234, 64)) ==
            bytes(eemem[0x1FC0:0x2000]), "A9 of 64 bytes at the top of the EEPROM")
    T.check(wire(fx.frames[n0:]) == [(0xA4, b"\x1f\xc0"), (0xA5, 64)], "... on the wire: offset write, then the read")
    rig.ee.slave_off = True
    fx.slaves.pop(0x52)
    T.check(rig.ctrl(S(0xC0, 0xA9, 0, 0x1234, 8)) is None, "A9 with no EEPROM acknowledge: STALL")
    T.check(rig.ee.data_bytes_written == 0 and bytes(rig.ee.mem) == rig.ee.orig, "EEPROM: still nothing written")

    T.check(not I.policy_violations(fx.frames) and not fx.violations,
            "bus monitor over the vector and error tests: clean %r %r" % (I.policy_violations(fx.frames)[:2], fx.violations[:2]))
    T.check(not rig.cpu.uninit_reads, "no read of uninitialised memory: %r" % (sorted(rig.cpu.uninit_reads),))
    print("\n%d failed" % len(T.fails) if T.fails else "\nall passed")
    return 1 if T.fails else 0


if __name__ == "__main__":
    sys.exit(main())
