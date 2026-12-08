"""FX2 I2C master model, bus monitor and slave models for the emulator: our own test code (milestone F3).

The master follows the FX2 TRM's description of I2CS / I2DAT / I2CTL as used by a polled driver:
  * I2CS bits: 7 START, 6 STOP (set by writing 1; a 0 does not cancel them), 5 LASTRD (read/write),
    2 BERR, 1 ACK, 0 DONE (read only). DONE is cleared by any I2DAT access.
  * START set + I2DAT write: START condition and the address byte. Further I2DAT writes in a write frame send data.
  * Read frame: an I2DAT read starts the next byte (the first one is the "dummy" read after the address); LASTRD
    makes the master NAK the byte started next; STOP set before the I2DAT read ends the frame without a new byte.
  * STOP reads 1 until the STOP condition is done; STOP during a byte takes effect after the byte.
  * One byte (8 bits + ACK) takes 9 SCL periods: 90 us at 100 kHz (I2CTL bit 0 = 0), 22.5 us at 400 kHz.
Everything on the wire is recorded in `frames` (bus monitor): one dict per START, with the address byte, the bytes
written or read, ACKs, the master's NAK, and times. Protocol misuse by the firmware goes to `violations`.

Slaves: `Pic` answers scripted replies (the test loads the captured reply before each relay) and checks the write
checksum the PIC computes (pic-firmware.md section 2: CK = NOT(sum of the address byte and all preceding bytes));
`Eeprom` is a 24Cxx-class part with two-byte word addresses that counts every data byte written to it.
"""
I2CS, I2DAT, I2CTL = 0xE678, 0xE679, 0xE67A


class Pic:
    def __init__(self, addr8, name):
        self.addr8 = addr8
        self.name = name
        self.reply = None          # (H, data bytes or None) for the next read; set by the test
        self.corrupt_ck = False    # test hook: send a wrong reply checksum once
        self.rx = []
        self.tx = []
        self.ti = 0
        self.reading = False
        self.writes = []           # complete write frames (bytes after the address)
        self.bad_checksums = []
        self.read_requested = False

    def address(self, addr8):
        self.reading = bool(addr8 & 1)
        if self.reading:
            h, data = self.reply if self.reply is not None else (0x00, None)
            if self.read_requested and data is not None:
                ck = (~(h + sum(data))) & 0xFF
                if self.corrupt_ck:
                    ck ^= 0x5A
                    self.corrupt_ck = False
                self.tx = [h] + list(data) + [ck]
            else:
                self.tx = [h]
            self.ti = 0
        else:
            self.rx = []
        return True

    def write(self, b):
        self.rx.append(b)
        return True

    def read(self):
        b = self.tx[self.ti] if self.ti < len(self.tx) else 0
        self.ti += 1
        return b

    def stop(self):
        if self.reading:
            return
        frame = bytes(self.rx)
        self.writes.append(frame)
        if (self.addr8 + sum(frame)) & 0xFF != 0xFF:
            self.bad_checksums.append(frame)
        self.read_requested = bool(frame and frame[0] & 0x80)


class Eeprom:
    def __init__(self, addr8, mem):
        self.addr8 = addr8
        self.mem = bytearray(mem)
        self.orig = bytes(mem)
        self.ptr = 0
        self.wbytes = []
        self.reading = False
        self.data_bytes_written = 0   # bytes beyond the two-byte word address: would start a write cycle

    def address(self, addr8):
        self.reading = bool(addr8 & 1)
        self.wbytes = []
        return True

    def write(self, b):
        self.wbytes.append(b)
        if len(self.wbytes) > 2:
            self.data_bytes_written += 1
        return True

    def read(self):
        b = self.mem[self.ptr]
        self.ptr = (self.ptr + 1) % len(self.mem)
        return b

    def stop(self):
        if not self.reading and len(self.wbytes) >= 2:
            self.ptr = (self.wbytes[0] << 8 | self.wbytes[1]) % len(self.mem)


def make(base):
    """base: the EP1 model class (ep1model.make(F)); returns a class with the I2C master added."""

    class I2cFX2(base):
        def __init__(self, *a, **k):
            super().__init__(*a, **k)
            self.slaves = {}          # 7-bit address -> slave
            self.frames = []          # bus monitor
            self.violations = []
            self.stuck = False        # test hook: SCL held low, nothing completes
            self._i2c_reset()

        def _i2c_reset(self):
            self.b_start = self.b_stop = self.b_lastrd = False
            self.b_done = self.b_ack = self.b_berr = False
            self.frame = None
            self.op = None            # ("addr", byte) / ("tx", byte) / ("rx", nak)
            self.op_left = 0.0
            self.stop_left = None
            self.stop_after_op = False
            self.rx_byte = 0xFF
            self.nakked = False

        def unstick(self):
            self.stuck = False
            if self.frame is not None:
                self.frame["aborted"] = True
                self._slave_stop()
            self._i2c_reset()

        def byte_time(self):
            return 9 / (400e3 if self.r(I2CTL) & 1 else 100e3)

        def _slave(self):
            return self.slaves.get(self.frame["addr8"] >> 1) if self.frame else None

        def _slave_stop(self):
            s = self._slave()
            if s is not None and self.frame.get("acked"):
                s.stop()

        def _begin_stop(self):
            self.stop_left = 5e-6

        # ---- registers
        def xread(self, cpu, a):
            if a == I2CS:
                return ((self.b_start << 7) | (self.b_stop << 6) | (self.b_lastrd << 5) | (self.b_berr << 2)
                        | (self.b_ack << 1) | self.b_done)
            if a == I2DAT:
                self.b_done = False
                v = self.rx_byte
                f = self.frame
                if f is not None and f["read"] and self.op is None and self.stop_left is None:
                    if self.b_stop:
                        self._begin_stop()
                    elif not f.get("acked"):
                        self.violations.append("read started after a NAKed address (t=%.6f)" % self.time)
                    else:
                        if self.nakked:
                            self.violations.append("byte read after the master's NAK (t=%.6f)" % self.time)
                        self.op = ("rx", self.b_lastrd)
                        self.op_left = self.byte_time()
                elif f is not None and f["read"] and self.op is not None:
                    self.violations.append("I2DAT read while a byte is in progress (t=%.6f)" % self.time)
                return v
            return super().xread(cpu, a)

        def xwrite(self, cpu, a, v):
            if a == I2CS:
                if v & 0x80:
                    self.b_start = True
                self.b_lastrd = bool(v & 0x20)  # read/write bit; START and STOP cannot be cancelled by writing 0
                if v & 0x40 and not self.b_stop:
                    self.b_stop = True
                    if self.frame is not None:
                        self.frame["t_stop_req"] = self.time
                    if self.frame is None:
                        self._begin_stop()
                    elif self.op is not None:
                        self.stop_after_op = True
                    elif not self.frame["read"] or self.nakked or not self.frame.get("acked"):
                        self._begin_stop()
                    # a read frame with STOP set: the STOP goes out at the next I2DAT read
                return True
            if a == I2DAT:
                self.b_done = False
                if self.b_start:
                    if self.b_stop or self.stop_left is not None:
                        self.violations.append("START while a STOP is pending (t=%.6f)" % self.time)
                    if self.frame is not None:
                        self.violations.append("repeated START (t=%.6f)" % self.time)
                    self.b_start = False
                    self.b_lastrd = False
                    self.nakked = False
                    self.frame = dict(addr8=v, read=bool(v & 1), data=[], t_start=self.time, t_stop=None,
                                      acked=None, master_nak=False, aborted=False)
                    self.frames.append(self.frame)
                    self.op = ("addr", v)
                    self.op_left = self.byte_time()
                elif self.frame is not None and not self.frame["read"] and self.op is None:
                    self.op = ("tx", v)
                    self.op_left = self.byte_time()
                else:
                    self.violations.append("I2DAT write outside a write frame (t=%.6f)" % self.time)
                return True
            if a == I2CTL:
                self.reg[a] = v
                return True
            return super().xwrite(cpu, a, v)

        # ---- time
        def tick(self, cpu, cyc):
            super().tick(cpu, cyc)
            if self.stuck:
                return
            dt = cyc * 4 / self.clk_hz()
            if self.op is not None:
                self.op_left -= dt
                if self.op_left <= 0:
                    self._complete_op()
            elif self.stop_left is not None:
                self.stop_left -= dt
                if self.stop_left <= 0:
                    self.stop_left = None
                    self.b_stop = False
                    self.b_lastrd = False
                    if self.frame is not None:
                        self.frame["t_stop"] = self.time
                        self._slave_stop()
                        self.frame = None

        def _complete_op(self):
            kind, arg = self.op
            self.op = None
            f = self.frame
            s = self._slave()
            if kind == "addr":
                ack = s.address(arg) if s is not None else False
                f["acked"] = ack
                self.b_ack = ack
                self.rx_byte = arg
            elif kind == "tx":
                f["data"].append(arg)
                self.b_ack = s.write(arg) if s is not None else False
            else:
                b = s.read() if s is not None else 0xFF
                f["data"].append(b)
                self.rx_byte = b
                if arg:
                    self.nakked = True
                    f["master_nak"] = True
            self.b_done = True
            if self.stop_after_op:
                self.stop_after_op = False
                self._begin_stop()

    return I2cFX2


# ---- the design 5.6 rules, written independently of the firmware, applied to what the monitor saw ----------
PIC_ADDRS = (0x40, 0x44, 0x20, 0x24)
PICM_ADDRS = (0x44, 0x24)
NEVER = (0x01, 0x08, 0x0A, 0x0D, 0x10, 0x25, 0x92, 0x94, 0x96, 0x97, 0xD2, 0xDC, 0xDE, 0xDF)
CALEE = 0xA4


def policy_violations(frames):
    """Every frame on the wire against design 5.6; returns a list of texts (empty = clean)."""
    bad = []
    for i, f in enumerate(frames):
        a, rd, d = f["addr8"] & 0xFE, f["read"], f["data"]
        where = "frame %d addr %02X %s %s" % (i, f["addr8"], "R" if rd else "W", bytes(d).hex())
        if a == CALEE:
            if rd:
                prev = frames[i - 1] if i else None
                if not (prev and prev["addr8"] == CALEE and len(prev["data"]) == 2):
                    bad.append("EEPROM read not straight after an offset write: " + where)
            elif len(d) > 2:
                bad.append("EEPROM data byte written: " + where)
            continue
        if a not in PIC_ADDRS:
            bad.append("address not allowed: " + where)
            continue
        if not rd and len(d) >= 2:
            cmd = d[1]
            if cmd in NEVER and not (cmd == 0x97 and a in PICM_ADDRS):
                bad.append("forbidden command 0x%02X: %s" % (cmd, where))
    return bad
