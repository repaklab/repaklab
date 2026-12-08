"""Functional tests of our own FX2 firmware, milestone F2: the EP1 PPB engine and the FX2's node 0x10.

usage: python -I firmware/test/test_ep1.py

1. replay: every packet addressed to node 0x10 in the XP captures of the original (work/captures/run2 and run4,
   xp_f135.txt, as decoded by usbmon.py) is sent to our firmware in the emulator; each reply must equal the captured
   one, except that STATUS replies carry no filler bytes (design 5.8; compared on type, length 2, address and S)
2. flow control, error codes (design 5.2/5.8), unknown opcode / STATUS bits, identity (0x02) and capability (0xC0) ops
3. no read of uninitialised memory

Needs the emulator (PAKON_EMU_DIR, default work/decomp/firmware/tools) and the captures (work/captures, gitignored);
parts that lack their input print SKIP.
"""
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
sys.dont_write_bytecode = True
import test_enum as T  # noqa: E402  (build helper, emulator host model, check())

ROOT = T.ROOT
CAPS = os.path.join(ROOT, "work", "captures")


def capture_node10(path):
    """[(request bytes, reply bytes)] for requests addressed to 0x10, in file order."""
    pairs, pending = [], None
    with open(path, encoding="utf-8-sig", errors="replace") as f:
        for line in f:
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
                pending = bytes(data) if len(data) > 2 and data[2] == 0x10 else None
            elif pending is not None:
                pairs.append((pending, bytes(data)))
                pending = None
    return pairs


class Dev:
    """The firmware in the emulator, enumerated and configured."""

    def __init__(self, hexpath, delay, mods):
        self.h = T.Host(hexpath, delay, mods)
        self.h.renumerate()
        fx = self.h.fx
        fx.host_irq(mods[1].USBIRQ, 0x10)
        self.h.run_steps(2000, lambda: False)
        assert self.h.request(T.std(0x00, 9, 1), "set config") == b""
        self.fx, self.cpu = fx, self.h.cpu
        self.settle()

    def settle(self):
        assert self.h.run_steps(100_000, lambda: self.fx.out_armed), "EP1 OUT not re-armed"

    def xfer(self, pkt, pin_low=None):
        if pin_low is not None:
            self.fx.pins_a = 0xFE if pin_low else 0xFF
        assert self.fx.send(self.cpu, pkt), "EP1 OUT NAKed"
        assert self.h.run_steps(200_000, lambda: self.fx.in_busy), "no reply to %s" % pkt.hex()
        rep = self.fx.recv()
        self.settle()
        return rep


def main():
    tmp = T.tempfile.mkdtemp(prefix="fwtest_")
    h1, obj1 = T.build(tmp, "a")
    h2, _ = T.build(tmp, "b")
    committed = os.path.join(T.FW, "pakon-fx35-fw.hex")
    T.check(T.read_bytes(h1) == T.read_bytes(h2), "two builds are byte-identical (whole-file compare)")
    T.check(T.read_bytes(committed) == T.read_bytes(h1), "committed firmware/pakon-fx35-fw.hex equals a fresh build")
    mem = T.parse_hex_strict(h1)
    T.check(max(mem) < 0x1B40, "image inside 0x0000-0x1B3F (%d bytes)" % len(mem))
    mods = T.load_emulator()
    if mods is None:
        return 1 if T.fails else 0
    delay = None
    with open(os.path.join(obj1, "own.map"), errors="replace") as f:
        for ln in f:
            p = ln.split()
            if len(p) >= 3 and p[0] == "C:" and p[2] == "_delay_1ms":
                delay = int(p[1], 16)
    d = Dev(h1, delay, mods)

    # ---- 1. replay of the captures
    for run in ("run2", "run4"):
        path = os.path.join(CAPS, run, "xp_f135.txt")
        if not os.path.exists(path):
            print("SKIP  %s: capture not found" % path)
            continue
        pairs = capture_node10(path)
        bad, kinds = [], {}
        for req, want in pairs:
            low = bool(want[3] & 0x80) if want[0] in (1, 3) and len(want) > 3 else None
            got = d.xfer(req, low)
            if req[0] == 3:  # STATUS: no filler bytes in ours
                ok = len(got) == 4 and got[1] == 2 and (got[0], got[2], got[3]) == (want[0], want[2], want[3])
            else:
                ok = got == want
            kinds[req[0]] = kinds.get(req[0], 0) + 1
            if not ok:
                bad.append((req.hex(), want.hex(), got.hex()))
        T.check(len(pairs) > 5 and not bad,
                "%s: %d node-0x10 packets (types %s) replied as captured%s"
                % (run, len(pairs), dict(sorted(kinds.items())), "" if not bad else "; first diffs %r" % bad[:3]))

    # ---- 2. engine behaviour
    x = d.xfer
    T.check(x(bytes([3, 1, 0x10]), False) == bytes([3, 2, 0x10, 0x00]), "STATUS with the PIC line high: 03 02 10 00")
    T.check(x(bytes([3, 1, 0x10]), True) == bytes([3, 2, 0x10, 0x80]), "STATUS bit 7 follows PA0 low")
    T.check(x(bytes([1, 3, 0x10, 2, 0x03]), False) == bytes([1, 4, 0x10, 0x08, 0x0F, 0x03]),
            "version read: 01 04 10 08 0F 03 (bit 3 = last local command was a read)")
    T.check(x(bytes([3, 1, 0x10]))[3] == 0x08, "bit 3 stays until a local write")
    T.check(x(bytes([4, 3, 0x10, 0, 0x85])) == bytes([7, 2, 0x10, 0]) and x(bytes([3, 1, 0x10]))[3] == 0x00,
            "0x85 clears STATUS")
    x(bytes([2, 4, 0x10, 1, 0x77, 0]))
    T.check(x(bytes([3, 1, 0x10]))[3] == 0x20, "unknown opcode: normal reply, STATUS bit 5")
    x(bytes([4, 3, 0x10, 0, 0x85]))
    T.check(x(bytes([3, 1, 0x10]))[3] == 0x00, "bit 5 cleared by 0x85")

    ident = x(bytes([1, 3, 0x10, 20, 0x02]))
    T.check(ident[:4] == bytes([1, 22, 0x10, 0x08]) and ident[4:].rstrip(b"\0") == b"pakon-fx35-fw 0.2",
            "op 0x02 returns the identity string %r" % bytes(ident[4:]).rstrip(b"\0"))
    cap = x(bytes([1, 3, 0x10, 8, 0xC0]))
    T.check(cap[:6] == bytes([1, 10, 0x10, 0x08, 0x50, 0x58]) and len(cap) == 12,
            "op 0xC0: 'P' 'X' major minor caps enabled -> %s" % cap[4:].hex())
    T.check(cap[3] & 0x20 == 0, "0xC0 is known to us (no unknown-opcode bit)")
    T.check(x(bytes([2, 5, 0x10, 2, 0xC1, 0xFF, 0xFF])) == bytes([7, 2, 0x10, 0])
            and x(bytes([1, 3, 0x10, 8, 0xC0]))[10:12] == b"\x00\x00",
            "0xC1 enables only features the build has (none yet)")

    # errors and refusals (design 5.2, 5.8)
    T.check(x(bytes([1, 3, 0x10, 31, 0x03])) == bytes([7, 2, 0x10, 2]), "read of 31 bytes: code 2")
    T.check(x(bytes([3, 2, 0x10, 0])) == bytes([7, 2, 0x10, 2]), "type 3 with len 2: code 2")
    T.check(x(bytes([3, 5, 0x10])) == bytes([7, 2, 0x10, 5]), "len field larger than the packet: code 5 (framing)")
    T.check(x(bytes([3, 0, 0x10])) == bytes([7, 2, 0x10, 5]), "len 0: code 5")
    T.check(x(bytes([0, 1, 0x10])) == bytes([7, 2, 0x10, 2]), "type 0: code 2 (engine not stuck)")
    T.check(x(bytes([5, 1, 0x10])) == bytes([7, 2, 0x10, 2]), "type 5: code 2")
    T.check(x(bytes([6, 1, 0x10])) == bytes([7, 2, 0x10, 8]) and x(bytes([8, 1, 0x40])) == bytes([7, 2, 0x40, 8]),
            "types 6/8: code 8")
    T.check(x(bytes([3, 1, 0x10]))[:3] == bytes([3, 2, 0x10]), "engine still alive after all of the above")
    T.check(x(bytes([4, 3, 0x44, 0, 0x00])) == bytes([7, 2, 0x44, 1]) and
            x(bytes([1, 3, 0x40, 1, 0x84])) == bytes([7, 2, 0x40, 1]),
            "PIC addresses are relayed (F3); no PIC on this test's bus: code 1 (no acknowledge)")
    T.check(x(bytes([3, 1, 0x42])) == bytes([7, 2, 0x42, 2]), "bootloader address 0x42: refused, code 2")
    cnt = x(bytes([1, 3, 0x10, 6, 0xC2]))
    T.check(cnt[9] >= 2, "0xC2: EP1 framing error counter = %d" % cnt[9])

    # flow control: OUT is NAKed until the reply has been taken
    fx = d.fx
    T.check(fx.send(d.cpu, bytes([3, 1, 0x10])), "armed: message accepted")
    T.check(not fx.send(d.cpu, bytes([3, 1, 0x10])), "second message NAKed while the first is unanswered")
    d.h.run_steps(200_000, lambda: fx.in_busy)
    d.h.run_steps(5_000, lambda: False)
    T.check(not fx.out_armed, "OUT stays unarmed until the host has read the reply")
    T.check(fx.recv() is not None, "reply read")
    d.settle()
    T.check(fx.out_armed, "OUT armed again after the reply was taken")

    T.check(not d.cpu.uninit_reads, "no read of uninitialised memory: %r" % (sorted(d.cpu.uninit_reads),))
    print("\n%d failed" % len(T.fails) if T.fails else "\nall passed")
    return 1 if T.fails else 0


if __name__ == "__main__":
    sys.exit(main())
