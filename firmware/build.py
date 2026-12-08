"""Reproducible build of our own FX2 firmware (docs/design/firmware.md section 12).

usage: python -I firmware/build.py [--stage hw1|hw2|full] [--out FILE] [--obj DIR]

  --stage which image (design section 16; default full):
            full  the release image, firmware/pakon-fx35-fw.hex
            hw1   bring-up "local only": enumeration, EP0, EP1 engine, FX2 node 0x10; no I2C, no pins, no IFCLK, no
                  GPIF (C: -DFW_STAGE=1, gpif.c and i2c.c not linked; crt0.asm with FW_NO_GPIF), bcdDevice 0x01F1,
                  firmware/pakon-fx35-fw-hw1.hex
            hw2   hw1 + pins, IFCLK, GPIF and the arm sequence; no I2C (-DFW_STAGE=2, i2c.c not linked),
                  bcdDevice 0x01F2, firmware/pakon-fx35-fw-hw2.hex
          The full build passes no define and is built exactly as before the stages existed.
  --out   output Intel HEX (default: the stage's committed image named above; design section 12/13)
  --obj   scratch directory for objects/map (default firmware/build/obj, or obj-hw1 / obj-hw2; wiped first)

SDCC is found through the environment variable PAKON_SDCC (the install directory that holds bin/sdcc) or the default
D:\\Tools\\sdcc-4.5.0. Only SDCC 4.5.0 #15242 is accepted. Python 3 standard library only.

Reproducibility: fixed flags, sources only, no timestamps or paths reach the .ihx; this script re-packs the .ihx into
plain Intel HEX (16-byte records, address order, no extended-address records) so the output is independent of the
linker's record layout. Two builds give byte-identical files.
"""
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
DEFAULT_SDCC = r"D:\Tools\sdcc-4.5.0"
REQUIRED_VERSION = "4.5.0 #15242"
OUT_NAME = "pakon-fx35-fw.hex"       # committed output, next to build.py
CODE_LIMIT =0x1B40                  # image lives in 0x0000-0x1B3F (design section 2)
FORBIDDEN_ADDRS = (0x1F92, 0x3F92)   # where the loader's CPUCS write may alias (loader.md 1.1)

SOURCES_C = ["src/main.c", "src/descr.c", "src/ep1.c", "src/i2c.c", "src/gpif.c"]
SOURCE_ASM = "src/crt0.asm"

# stage -> (output name, C defines, C sources left out, assembler symbols defined ahead of crt0.asm)
STAGES = {
    "full": (OUT_NAME, [], [], []),
    "hw1": ("pakon-fx35-fw-hw1.hex", ["-DFW_STAGE=1"], ["src/i2c.c", "src/gpif.c"], ["FW_NO_GPIF"]),
    "hw2": ("pakon-fx35-fw-hw2.hex", ["-DFW_STAGE=2"], ["src/i2c.c"], []),
}


def sdcc_home():
    return os.environ.get("PAKON_SDCC", DEFAULT_SDCC)


def run(cmd, cwd, env):
    r = subprocess.run(cmd, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=120)
    if r.returncode != 0:
        sys.stderr.write(r.stdout)
        raise SystemExit("command failed (rc %d): %s" % (r.returncode, " ".join(cmd)))
    return r.stdout


def parse_ihx(path):
    mem = {}
    with open(path, "r", encoding="ascii") as f:
        for line in f:
            line = line.strip()
            if not line.startswith(":"):
                continue
            b = bytes.fromhex(line[1:])
            if sum(b) & 0xFF:
                raise SystemExit("bad checksum in %s" % path)
            n, addr, typ = b[0], b[1] << 8 | b[2], b[3]
            if typ == 1:
                break
            if typ != 0:
                raise SystemExit("unexpected record type %d" % typ)
            for i in range(n):
                if addr + i in mem:
                    raise SystemExit("overlapping bytes at %04X" % (addr + i))
                mem[addr + i] = b[4 + i]
    return mem


def write_hex(mem, path):
    lines = []
    addrs = sorted(mem)
    i = 0
    while i < len(addrs):
        j = i
        while j + 1 < len(addrs) and addrs[j + 1] == addrs[j] + 1 and j + 1 - i < 16:
            j += 1
        chunk = bytes(mem[a] for a in addrs[i:j + 1])
        rec = bytes([len(chunk), addrs[i] >> 8, addrs[i] & 0xFF, 0]) + chunk
        rec += bytes([(-sum(rec)) & 0xFF])
        lines.append(":" + rec.hex().upper())
        i = j + 1
    lines.append(":00000001FF")
    with open(path, "wb") as f:
        f.write(("\n".join(lines) + "\n").encode("ascii"))


def main():
    args = sys.argv[1:]
    stage, out, obj = "full", None, None
    while args:
        a = args.pop(0)
        if a == "--out" and args:
            out = os.path.abspath(args.pop(0))
        elif a == "--obj" and args:
            obj = os.path.abspath(args.pop(0))
        elif a == "--stage" and args and args[0] in STAGES:
            stage = args.pop(0)
        else:
            raise SystemExit(__doc__)
    out_name, defines, left_out, asm_syms = STAGES[stage]
    if out is None:
        out = os.path.join(HERE, out_name)
    if obj is None:
        obj = os.path.join(HERE, "build", "obj" if stage == "full" else "obj-" + stage)

    home = sdcc_home()
    bindir = os.path.join(home, "bin")
    sdcc = os.path.join(bindir, "sdcc.exe" if os.name == "nt" else "sdcc")
    sdas = os.path.join(bindir, "sdas8051.exe" if os.name == "nt" else "sdas8051")
    if not os.path.exists(sdcc):
        raise SystemExit("SDCC not found at %s (set PAKON_SDCC)" % home)
    env = dict(os.environ)
    env["PATH"] = bindir + os.pathsep + env.get("PATH", "")
    ver = run([sdcc, "--version"], HERE, env).splitlines()[0]
    if REQUIRED_VERSION not in ver:
        raise SystemExit("need SDCC %s, found: %s" % (REQUIRED_VERSION, ver))

    shutil.rmtree(obj, ignore_errors=True)
    os.makedirs(obj)
    os.makedirs(os.path.dirname(out), exist_ok=True)
    # Work on a copy of the sources inside the scratch directory: the assembler writes its outputs next to its input,
    # and identical relative names keep the build independent of where the repository lives.
    for d in ("src", "include"):
        shutil.copytree(os.path.join(HERE, d), os.path.join(obj, d))

    flags = ["-mmcs51", "--model-small", "-Iinclude"]
    asm = SOURCE_ASM
    if asm_syms:
        # sdas8051 has no -D: a generated wrapper (scratch directory only) defines the symbols and includes crt0.asm;
        # the full build keeps the plain call on crt0.asm.
        asm = "src/crt0_stage.asm"
        with open(os.path.join(obj, asm), "w", encoding="ascii", newline="\n") as f:
            f.write("".join("%s = 1\n" % s for s in asm_syms) + '        .include "crt0.asm"\n')
    run([sdas, "-plosgff", asm], obj, env)
    rels = [asm[:-4] + ".rel"]
    for src in SOURCES_C:
        if src in left_out:
            continue
        run([sdcc] + flags + defines + ["-c", src], obj, env)
        rels.append(os.path.basename(src)[:-2] + ".rel")
    run([sdcc] + flags + ["--code-loc", "0x0100", "--code-size", "0x1B40", "--xram-loc", "0xE000",
                          "--xram-size", "0x0200", "--iram-size", "256"] + rels + ["-o", "own.ihx"], obj, env)

    mem = parse_ihx(os.path.join(obj, "own.ihx"))
    if not mem:
        raise SystemExit("empty image")
    if max(mem) >= CODE_LIMIT:
        raise SystemExit("image reaches %04X, limit is %04X" % (max(mem), CODE_LIMIT - 1))
    for a in FORBIDDEN_ADDRS:
        if a in mem:
            raise SystemExit("image has a byte at %04X" % a)
    with open(os.path.join(obj, "own.map"), "r", errors="replace") as f:
        mp = f.read()
    # no SDCC start-up or initialised-data support may be linked in; only our crt0 provides start-up
    for m in re.finditer(r"^(XINIT|GSINIT\d*|GSFINAL)\s+[0-9A-F]{8}\s+([0-9A-F]{8})", mp, re.M):
        if int(m.group(2), 16):
            raise SystemExit("SDCC start-up/initialised data linked in (%s)" % m.group(1))
    if "Libraries Linked" in mp and re.search(r"\[ (crt|_startup|_gptr)", mp):
        raise SystemExit("unexpected SDCC runtime modules linked in")
    # a stage build must not contain the code it leaves out (checked on the linker's symbol map)
    absent = {"hw1": ["_i2c_frame", "_i2c_init", "_gpif_init", "_gpif_arm", "_pins_init", "_pins_pe4",
                      "_gpif_done_isr", "_gpif_arming"],
              "hw2": ["_i2c_frame", "_i2c_init", "_i2c_eeprom_read"]}.get(stage, [])
    for s in absent:
        if re.search(r"\s%s\s" % re.escape(s), mp):
            raise SystemExit("stage %s links %s, which it must leave out" % (stage, s))
    write_hex(mem, out)
    print("%s (%s): %d bytes in %d..%04X, SDCC %s" % (out, stage, len(mem), min(mem), max(mem), ver))


if __name__ == "__main__":
    main()
