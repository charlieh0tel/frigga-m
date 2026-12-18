#!/usr/bin/env python3
"""Configure a Frigga M1/M2 USB temperature logger from Linux.

The logger enumerates as a composite USB device (28e9:0277): a small FAT
volume holding the PDF/CSV reports, plus a vendor HID interface that carries
plain ASCII "AT+..." commands. Protocol, as used by Frigga Data Center 1.4.4:

  host -> device : output report, ID 0x01, followed by the command text
  device -> host : input report(s), ID 0x02, followed by the reply text; long
                   replies span several 23-byte reports

Shipment text is GB2312; everything else is ASCII. Temperatures are stored in
tenths of a degree Celsius whatever the display unit is.

Commands (-F/--fahrenheit shows temperatures, and reads bare typed ones, in
Fahrenheit; the default is Celsius):
  frigga.py                     show every setting (same as "status")
  frigga.py status [--json]
  frigga.py get NAME...
  frigga.py set NAME=VALUE...   write settings and read them back
  frigga.py sync-time [--tz OFFSET]
  frigga.py raw 'AT+GETSN:'     send one command and print the reply
  frigga.py action NAME --yes   restore | reset | format | reboot | bootmode
  frigga.py settings            list setting names and accepted values

No dependencies beyond the Python standard library. Needs read/write access
to the logger's /dev/hidrawN node; see udev/70-frigga.rules.
"""

import argparse
import collections
import datetime as dt
import fcntl
import glob
import json
import os
import re
import select
import sys

USB_IDS = {(0x28E9, 0x0277), (0x464D, 0x0402)}
OUT_REPORT_LEN = 62  # report ID + 61 data bytes
MAX_COMMAND_BYTES = OUT_REPORT_LEN - 1
REPLY_TIMEOUT = 1.5
REPLY_GAP = 0.2
SET_OK = "OK"
QUERY_TERMINATOR = ";"
# Every command starts with this; seeing it inside a reply value means
# another program's reply got mixed in.
COMMAND_PREFIX = "AT+"
# Tries per command when replies get mixed; the vendor app also tries 3 times.
ATTEMPTS = 3

STATES = {
    0: "initial",
    1: "factory",
    2: "silent (not started)",
    3: "start delay",
    4: "recording",
    5: "stopped",
    6: "paused",
}

ACTIONS = {
    "restore": ("AT+DEVRESTORE:", "reset the logger back to its silent (not started) state"),
    "reset": ("AT+DEVRESET:", "restart the logger"),
    "format": ("AT+FORMATFS:", "format the logger's USB disk"),
    "reboot": ("AT+REBOOTMCU", "reboot the logger's microcontroller"),
    "bootmode": ("AT+BOOTMODE=2", "send the 'start writing parameters' command the vendor app sends before a save"),
}


class FriggaError(Exception):
    pass


class InUse(FriggaError):
    """Another frigga holds the logger's lock."""


# --------------------------------------------------------------------------
# Transport
# --------------------------------------------------------------------------

def find_hidraws():
    """hidraw nodes of every attached logger."""
    found = []
    for dev in sorted(glob.glob("/sys/class/hidraw/hidraw*")):
        try:
            with open(os.path.join(dev, "device", "uevent")) as f:
                uevent = dict(line.strip().split("=", 1) for line in f if "=" in line)
        except OSError:
            continue
        # HID_ID looks like 0003:000028E9:00000277
        parts = uevent.get("HID_ID", "").split(":")
        if len(parts) == 3 and (int(parts[1], 16), int(parts[2], 16)) in USB_IDS:
            found.append("/dev/" + os.path.basename(dev))
    return found


def open_logger(device=None):
    """Open the logger named by device (else $FRIGGA_DEVICE): a hidraw path
    or a logger serial number. With neither, open the first attached one."""
    paths = find_hidraws()
    wanted = device or os.environ.get("FRIGGA_DEVICE")
    if not wanted:
        if not paths:
            raise FriggaError("no Frigga logger found (is it plugged in?)")
        return Logger(paths[0])
    if wanted in paths:
        return Logger(wanted)
    busy = None
    for path in paths:
        try:
            dev = Logger(path)
        except InUse as e:
            busy = e
            continue
        if dev.query("AT+GETSN:") == wanted:
            return dev
        dev.close()
    raise busy or FriggaError("no attached logger has path or serial %r" % wanted)


class Logger:
    def __init__(self, path):
        try:
            self.fd = os.open(path, os.O_RDWR | os.O_NONBLOCK)
        except PermissionError:
            raise FriggaError("no permission for %s -- install udev/70-frigga.rules (see that file)" % path)
        except OSError as e:
            raise FriggaError("cannot open %s: %s" % (path, e.strerror))
        # Held while open so two copies of frigga (this or the Rust one)
        # cannot mix their replies.
        try:
            fcntl.flock(self.fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            os.close(self.fd)
            raise InUse("logger %s is in use by another frigga" % path)
        self.path = path

    def close(self):
        os.close(self.fd)

    def _read(self, first_timeout, gap_timeout):
        chunks = []
        timeout = first_timeout
        while select.select([self.fd], [], [], timeout)[0]:
            report = os.read(self.fd, 64)
            chunks.append(report[1:] if report[:1] == b"\x02" else report)
            timeout = gap_timeout
        return b"".join(chunks)

    def command(self, cmd, encoding="ascii"):
        """Send one command; return the reply text ('' if the logger stays silent)."""
        try:
            data = cmd.encode(encoding)
        except UnicodeEncodeError as e:
            raise FriggaError("character %r cannot be sent to the logger" % cmd[e.start])
        if len(data) > MAX_COMMAND_BYTES:
            raise FriggaError("command too long for one report: %r" % cmd)
        try:
            self._read(0, 0)  # drop anything stale
            os.write(self.fd, (b"\x01" + data).ljust(OUT_REPORT_LEN, b"\x00"))
            raw = self._read(REPLY_TIMEOUT, REPLY_GAP)
        except OSError as e:
            raise FriggaError("lost contact with the logger: %s" % e.strerror)
        raw = raw.replace(b"\x00", b"").replace(b"\x02", b"")
        return raw.decode("gbk" if encoding != "ascii" else "utf-8", "replace").strip()

    def _checked(self, cmd, encoding, mixed):
        """Like command, but resend while mixed(cmd, reply) says the reply
        has another command's reply mixed in."""
        for _ in range(ATTEMPTS):
            reply = self.command(cmd, encoding)
            if not mixed(cmd, reply):
                return reply
        raise FriggaError("replies to %s keep mixing with another program's (last: %r); close it" % (cmd, reply))

    def query(self, cmd, encoding="ascii"):
        """Send a GET command; return its value, or None if unsupported."""
        reply = self._checked(cmd, encoding, query_mixed)
        return None if reply == "" else query_value(cmd, reply)

    def send(self, cmd, encoding="ascii", silent_ok=False):
        """Send a SET command; raise unless the logger answers OK.
        silent_ok: firmware applies some sets without replying (the vendor
        app special-cases the same ones); callers must read back instead."""
        reply = self._checked(cmd, encoding, lambda _, whole: COMMAND_PREFIX in whole)
        if reply == SET_OK or (silent_ok and reply == ""):
            return
        raise FriggaError("%s -> %s" % (cmd, reply or "no reply"))


def query_mixed(cmd, reply):
    """True if a query reply is, or has mixed in, another command's reply:
    it echoes a different command, or its value holds a command."""
    return ((reply.startswith(COMMAND_PREFIX) and not reply.startswith(cmd))
            or COMMAND_PREFIX in query_value(cmd, reply))


def query_value(cmd, reply):
    """The value in a query reply: without the echoed command (or, when the
    echo is partial, everything through the first ':') and one trailing ';'."""
    if reply.startswith(cmd):
        reply = reply[len(cmd):]
    elif ":" in reply:
        reply = reply.split(":", 1)[1]
    return reply[:-len(QUERY_TERMINATOR)] if reply.endswith(QUERY_TERMINATOR) else reply


# --------------------------------------------------------------------------
# Value helpers
# --------------------------------------------------------------------------

def parse_duration(text):
    text = text.strip().lower().replace(" ", "")
    if re.fullmatch(r"\d+", text):
        return int(text)
    if not re.fullmatch(r"(\d+[dhms])+", text):
        raise ValueError("expected a duration such as 600, 90s, 10m, 1h30m or 2d")
    units = {"d": 86400, "h": 3600, "m": 60, "s": 1}
    return sum(int(n) * units[u] for n, u in re.findall(r"(\d+)([dhms])", text))


def format_duration(seconds):
    if seconds == 0:
        return "0s"
    parts = []
    for unit, size in (("d", 86400), ("h", 3600), ("m", 60), ("s", 1)):
        n, seconds = divmod(seconds, size)
        if n:
            parts.append("%d%s" % (n, unit))
    return "".join(parts)


# Temperature units: the one temperatures are shown in, and that a bare
# typed number means.
CELSIUS = "C"
FAHRENHEIT = "F"
FAHRENHEIT_SCALE = 1.8
FAHRENHEIT_ZERO = 32
TENTHS = 10


def parse_temp(text, unit=CELSIUS):
    """Return tenths of a degree Celsius. A trailing C or F picks the unit;
    a bare number is in unit."""
    m = re.fullmatch(r"\s*([+-]?\d+(?:\.\d+)?)\s*\u00b0?\s*([cCfF]?)\s*", text, re.ASCII)
    if not m:
        raise ValueError("expected a temperature such as 8, -18.5, 8C or 46.4F")
    value = float(m.group(1))
    if (m.group(2).upper() or unit) == FAHRENHEIT:
        value = (value - FAHRENHEIT_ZERO) / FAHRENHEIT_SCALE
    return round(value * TENTHS)


def degrees(tenths, unit):
    """Tenths of a degree Celsius as degrees in unit."""
    celsius = tenths / TENTHS
    return celsius * FAHRENHEIT_SCALE + FAHRENHEIT_ZERO if unit == FAHRENHEIT else celsius


def parse_offset(text):
    """Return a UTC offset in minutes from '+08:00', '-0930', 'utc', 'local'..."""
    text = text.strip().lower()
    if text == "local":
        return int(dt.datetime.now().astimezone().utcoffset().total_seconds() // 60)
    if text in ("utc", "z"):
        return 0
    m = re.fullmatch(r"(?:utc)?([+-]?)(\d{1,2})(?::?(\d{2}))?", text)
    if not m:
        raise ValueError("expected a UTC offset such as +08:00, -0930, utc or local")
    minutes = int(m.group(2)) * 60 + int(m.group(3) or 0)
    if minutes > 14 * 60 or int(m.group(3) or 0) > 59:
        raise ValueError("UTC offset out of range")
    return -minutes if m.group(1) == "-" else minutes


def format_offset(minutes):
    sign = "-" if minutes < 0 else "+"
    return "UTC%s%02d:%02d" % (sign, abs(minutes) // 60, abs(minutes) % 60)


def clean_text(text):
    # The vendor app strips these before sending; the firmware evidently
    # treats ASCII parentheses and command prefixes specially.
    text = text.replace("\n", "").replace("(", "\uff08").replace(")", "\uff09")
    return text.replace("AT+GET", "").replace("AT+SET", "")


def gb_len(text):
    try:
        return len(text.encode("gb2312"))
    except UnicodeEncodeError as e:
        raise ValueError("character %r is not in GB2312, which is all the logger stores" % text[e.start])


# --------------------------------------------------------------------------
# Settings
# --------------------------------------------------------------------------

# Typed and shown for an alarm that is off.
OFF = "off"
# Between the low and high limit of a typed or edited alarm.
RANGE_SEPARATOR = ".."
# Between the low and high limit of a shown alarm.
RANGE_SHOWN = " .. "
HUMIDITY_UNIT = "%RH"
# Model-string prefix of humidity models: 'M', a digit, 'H'.
HUMIDITY_MODEL = re.compile(r"M\dH")


class Setting:
    """One configurable value. The 'raw' form is what read() returns. unit,
    where taken, is the temperature unit (CELSIUS or FAHRENHEIT) values are
    shown and typed in."""
    writable = True
    choices = None  # list of (raw, label) for enumerated settings
    hint = ""
    humidity_only = False  # True if only humidity models answer it

    def __init__(self, name, label, get, set_=None):
        self.name, self.label, self.get, self.set = name, label, get, set_

    def supported(self, devtype):
        return not self.humidity_only or bool(HUMIDITY_MODEL.match(devtype or ""))

    def read(self, dev):
        return self.decode(dev.query(self.get))

    def write(self, dev, raw):
        dev.send(self.set + self.encode(raw), silent_ok=self.set in SILENT_SETS)

    def decode(self, value):
        return value

    def encode(self, raw):
        return str(raw)

    def parse(self, text, unit=CELSIUS):
        raise NotImplementedError

    def format(self, raw, unit):
        return str(raw)

    def format_staged(self, raw, unit):
        return self.format(raw, unit)

    def same(self, a, b):
        return a == b


class Info(Setting):
    writable = False

    def __init__(self, name, label, get, fmt=None):
        super().__init__(name, label, get)
        self.fmt = fmt

    def format(self, raw, unit):
        return self.fmt(raw) if self.fmt else str(raw)


class IntSetting(Setting):
    def __init__(self, name, label, get, set_, lo, hi, unit=""):
        super().__init__(name, label, get, set_)
        self.lo, self.hi, self.unit = lo, hi, unit
        self.range = "%d to %d%s" % (lo, hi, " " + unit if unit else "")
        self.hint = self.range

    def decode(self, value):
        return None if value is None else int(value)

    def parse(self, text, unit=CELSIUS):
        try:
            n = int(text.strip())
        except ValueError:
            raise ValueError("expected a whole number")
        if not self.lo <= n <= self.hi:
            raise ValueError("must be %s" % self.range)
        return n

    def format(self, raw, unit):
        return "%d %s" % (raw, self.unit) if self.unit else str(raw)


class DurationSetting(IntSetting):
    def __init__(self, name, label, get, set_, lo, hi, note=""):
        super().__init__(name, label, get, set_, lo, hi)
        self.hint = "%s to %s, e.g. 600, 10m, 1h30m%s" % (format_duration(lo), format_duration(hi), note)

    def parse(self, text, unit=CELSIUS):
        n = parse_duration(text)
        if not self.lo <= n <= self.hi:
            raise ValueError("must be %s to %s" % (format_duration(self.lo), format_duration(self.hi)))
        return n

    def format(self, raw, unit):
        return "%s (%d s)" % (format_duration(raw), raw)


class EnumSetting(Setting):
    def __init__(self, name, label, get, set_, choices):
        super().__init__(name, label, get, set_)
        self.choices = choices
        self.hint = " | ".join(label for _, label in choices)

    def decode(self, value):
        return None if value is None else int(value)

    def parse(self, text, unit=CELSIUS):
        text = text.strip().lower()
        aliases = {"on": "1", "yes": "1", "true": "1", "off": "0", "no": "0", "false": "0"}
        for raw, label in self.choices:
            if text in (label.lower(), str(raw)):
                return raw
        for raw, label in self.choices:
            if aliases.get(text) == str(raw) and label in ("on", "off"):
                return raw
        raise ValueError("expected one of: %s" % self.hint)

    def format(self, raw, unit):
        return dict(self.choices).get(raw, "unknown (%s)" % raw)


class TemperatureScale:
    """Units and range of an alarm's limits: tenths of a degree Celsius."""
    # Limits the vendor app allows on any model.
    min = -400
    max = 800
    hint = ("%s, or LOW%sHIGH; a bare number is in the chosen unit, e.g. 2%s8, 35.6F%s46.4F, -25%s-18"
            % (OFF, RANGE_SEPARATOR, RANGE_SEPARATOR, RANGE_SEPARATOR, RANGE_SEPARATOR))

    @staticmethod
    def symbol(unit):
        return unit

    def parse_limit(self, text, unit):
        """One limit as typed, in tenths."""
        tenths = parse_temp(text, unit)
        if not self.min <= tenths <= self.max:
            raise ValueError("limits must be %.0f %s to %.0f %s"
                             % (degrees(self.min, unit), unit, degrees(self.max, unit), unit))
        return tenths

    @staticmethod
    def limit_text(n, unit):
        return "%.1f" % degrees(n, unit)


class HumidityScale:
    """Units and range of an alarm's limits: percent relative humidity."""
    min = 0
    max = 100
    hint = "%s, or LOW%sHIGH %s within %d to %d, e.g. 20%s80" % (
        OFF, RANGE_SEPARATOR, HUMIDITY_UNIT, min, max, RANGE_SEPARATOR)

    @staticmethod
    def symbol(unit):
        return HUMIDITY_UNIT

    def parse_limit(self, text, unit):
        if not re.fullmatch(r"\s*[+-]?\d+\s*", text, re.ASCII):
            raise ValueError("expected whole numbers")
        n = int(text)
        if not self.min <= n <= self.max:
            raise ValueError("limits must be %d to %d %s" % (self.min, self.max, HUMIDITY_UNIT))
        return n

    @staticmethod
    def limit_text(n, unit):
        return str(n)


# An alarm's low and high limit, in its scale's units.
Limits = collections.namedtuple("Limits", "low high")
# The logger has no alarm on/off switch: both limits 0 is off, as the
# vendor's report treats it.
ALARM_OFF = Limits(0, 0)


class AlarmSetting(Setting):
    """A low and a high limit, each with its own get and set command, read
    and written together. Reads as Limits, ALARM_OFF when off."""

    def __init__(self, name, label, low, high, scale, humidity_only=False):
        """low and high: limit command words, e.g. "LOWT2" for AT+GETLOWT2:
        and AT+SETLOWT2:."""
        super().__init__(name, label, None)
        self.limits = [("AT+GET%s:" % word, "AT+SET%s:" % word) for word in (low, high)]
        self.scale = scale
        self.hint = scale.hint
        self.humidity_only = humidity_only

    def read(self, dev):
        """Both limits, or None if the logger does not answer either."""
        values = [dev.query(get) for get, _ in self.limits]
        return None if None in values else Limits(*map(int, values))

    def write(self, dev, raw):
        """Low then high; off is both 0."""
        for (_, set_), n in zip(self.limits, raw):
            dev.send(set_ + str(n), silent_ok=set_ in SILENT_SETS)

    def parse(self, text, unit=CELSIUS):
        """'off' or 'LOW..HIGH'; low must be below high."""
        if text.strip().lower() == OFF:
            return ALARM_OFF
        low, sep, high = text.partition(RANGE_SEPARATOR)
        if not sep:
            raise ValueError("expected %s or LOW%sHIGH" % (OFF, RANGE_SEPARATOR))
        low, high = self.scale.parse_limit(low, unit), self.scale.parse_limit(high, unit)
        if low >= high:
            raise ValueError("low limit must be below high limit")
        return Limits(low, high)

    def format(self, raw, unit):
        if raw == ALARM_OFF:
            return OFF
        return "%s %s" % (RANGE_SHOWN.join(self.scale.limit_text(n, unit) for n in raw), self.scale.symbol(unit))


class TextSetting(Setting):
    """Shipment ID: one GB2312 string of up to 40 bytes."""
    encoding = "gb2312"
    max_bytes = 40
    hint = "up to 40 bytes of text; empty to clear"

    def read(self, dev):
        value = dev.query(self.get, self.encoding)
        return None if value is None else value.rstrip()

    def parse(self, text, unit=CELSIUS):
        text = clean_text(text).rstrip()
        if gb_len(text) > self.max_bytes:
            raise ValueError("too long: at most %d bytes" % self.max_bytes)
        return text

    def write(self, dev, raw):
        # The vendor app never sends an empty or one-character value.
        dev.send(self.set + raw.ljust(2), self.encoding)

    def format(self, raw, unit):
        return raw if raw else "(empty)"


class NoteSetting(TextSetting):
    """Shipment description: seven 39-byte GB2312 slots, SD1..SD7."""
    slots = 7
    slot_bytes = 39
    hint = "up to about 273 bytes of text; empty to clear"

    def __init__(self, name, label):
        super().__init__(name, label, "AT+GETMULTID:SD%d:", "AT+SETMULTID:SD%d:")

    def read(self, dev):
        parts = []
        for i in range(1, self.slots + 1):
            value = dev.query(self.get % i, self.encoding)
            if value is None:
                return None
            parts.append(value)
        return "".join(parts).rstrip()

    def split(self, text):
        chunks, current = [], ""
        for ch in text:
            if gb_len(current + ch) > self.slot_bytes:
                chunks.append(current)
                current = ""
            current += ch
        if current:
            chunks.append(current)
        return chunks

    def parse(self, text, unit=CELSIUS):
        text = clean_text(text).rstrip()
        if len(self.split(text)) > self.slots:
            raise ValueError("too long: at most %d bytes" % (self.slots * self.slot_bytes))
        return text

    def write(self, dev, raw):
        chunks = self.split(raw)
        for i in range(1, self.slots + 1):
            chunk = chunks[i - 1] if i <= len(chunks) else ""
            dev.send(self.set % i + chunk.ljust(2), self.encoding)

    def same(self, a, b):
        # Slots are space-padded, so compare ignoring padding at the seams.
        return a.replace(" ", "") == b.replace(" ", "")


# A clock reading: logger wall time, its UTC offset in minutes, and this
# computer's UTC time when the reading arrived (for drift).
ClockReading = collections.namedtuple("ClockReading", "when offset read_at")


class ClockSetting(Setting):
    """Clock and time zone. Reads as a ClockReading; written as an offset,
    which also sets the clock from this computer -- the two cannot be set apart."""
    hint = "UTC offset, e.g. -08:00, +0530, utc, local; also sets the clock from this computer"

    def decode(self, value):
        return value

    def read(self, dev):
        reply = dev.command(self.get)
        read_at = dt.datetime.now(dt.timezone.utc)
        m = re.search(r"(\d{14})TZ:(-?)(\d*)", reply)
        if not m:
            return None
        digits = m.group(3)
        if len(digits) in (1, 3):
            digits = "0" + digits
        digits = digits.ljust(4, "0")
        offset = int(digits[:2]) * 60 + int(digits[2:4])
        when = dt.datetime.strptime(m.group(1), "%Y%m%d%H%M%S")
        return ClockReading(when, -offset if m.group(2) else offset, read_at)

    def parse(self, text, unit=CELSIUS):
        return parse_offset(text)

    def write(self, dev, raw):
        offset = raw[1] if isinstance(raw, tuple) else raw
        now = dt.datetime.now(dt.timezone.utc) + dt.timedelta(minutes=offset)
        tz = "%s%02d%02d" % ("-" if offset < 0 else "", abs(offset) // 60, abs(offset) % 60)
        dev.send("%s%sTZ:%s" % (self.set, now.strftime("%Y%m%d%H%M%S"), tz))

    @staticmethod
    def drift(raw):
        """Seconds the logger's clock is ahead of this computer's."""
        utc = (raw.when - dt.timedelta(minutes=raw.offset)).replace(tzinfo=dt.timezone.utc)
        return (utc - raw.read_at).total_seconds()

    def format(self, raw, unit):
        drift = self.drift(raw)
        note = "in sync" if abs(drift) < 3 else "%+.0f s vs this computer" % drift
        return "%s %s (%s)" % (raw.when.strftime("%Y-%m-%d %H:%M:%S"), format_offset(raw.offset), note)

    def format_staged(self, raw, unit):
        return "set from this computer, %s" % format_offset(raw)

    def same(self, a, b):
        if isinstance(a, tuple) and isinstance(b, tuple):
            return a[1] == b[1] and abs((a[0] - b[0]).total_seconds()) < 5
        return a == b


def format_expiry(value):
    try:
        when = dt.datetime.fromtimestamp(int(value), dt.timezone.utc)
    except (ValueError, OverflowError, OSError):
        return str(value)
    return "%s UTC (epoch %s)" % (when.strftime("%Y-%m-%d %H:%M"), value)


def format_state(value):
    try:
        return "%s: %s" % (value, STATES.get(int(value), "unknown"))
    except ValueError:
        return str(value)


ON_OFF = [(0, "off"), (1, "on")]

# Sets the firmware applies without replying OK (seen on M2D#V1#1).
SILENT_SETS = {"AT+SETDSTARTTIME:", "AT+SETHIGHTEMP:"}

SETTINGS = [
    Info("model", "Model", "AT+GETDEVTYPE:"),
    Info("serial", "Serial number", "AT+GETSN:"),
    Info("state", "State", "AT+GETMODE:", format_state),
    Info("battery", "Battery level", "AT+GETBATVOL:"),
    Info("expiry", "Expiry", "AT+GETMULTID:EXPTIME:", format_expiry),
    Info("start-mode", "Start mode", "AT+GETMULTID:BootMode:"),
    Info("start-time", "Timed start", "AT+GETMULTID:BootTime:"),
    ClockSetting("timezone", "Clock / time zone", "AT+GETTIME:", "AT+SETTIMEZONE:"),
    DurationSetting("interval", "Log interval", "AT+GETTEMPPERIOD:", "AT+SETTEMPPERIOD:", 60, 86400,
                    "; vendor app offers 1, 2, 5, 10, 30, 60 min"),
    DurationSetting("start-delay", "Start delay", "AT+GETDSTARTTIME:", "AT+SETDSTARTTIME:", 0, 864000),
    EnumSetting("unit", "Display unit", "AT+GETMULTID:UNIT:", "AT+SETMULTID:UNIT:", [(0, "C"), (1, "F")]),
    AlarmSetting("alarm", "Temp alarm", "LOWTEMP", "HIGHTEMP", TemperatureScale()),
    AlarmSetting("alarm2", "Temp alarm 2", "LOWT2", "HIGHT2", TemperatureScale()),
    AlarmSetting("alarm3", "Temp alarm 3", "LOWT3", "HIGHT3", TemperatureScale()),
    AlarmSetting("humidity-alarm", "Humidity alarm", "LOWHUMI", "HIGHHUMI", HumidityScale(), humidity_only=True),
    EnumSetting("button-stop", "Stop by button", "AT+KEYSTOPENABLEGET:", "AT+KEYSTOPENABLESET:", ON_OFF),
    EnumSetting("repeat-start", "Repeat start", "AT+GETMULTID:MULTON:", "AT+SETMULTID:MULTON:", ON_OFF),
    IntSetting("display-time", "Display on time", "AT+GETMULTID:SLEEPTIME:", "AT+SETMULTID:SLEEPTIME:", 5, 60, "s"),
    EnumSetting("pdf-language", "PDF language", "AT+GETPDFLAN:", "AT+SETPDFLAN:", [(0, "chinese"), (1, "english")]),
    TextSetting("shipment-id", "Shipment ID", "AT+GETMULTID:SID:", "AT+SETMULTID:SID:"),
    NoteSetting("shipment-note", "Shipment description"),
]
BY_NAME = {s.name: s for s in SETTINGS}


def read_settings(dev, names=None):
    """Return {name: raw}; None marks a setting this logger does not answer."""
    state = {}
    devtype = None
    for s in SETTINGS:
        if names and s.name not in names and s.name != "model":
            continue
        if s.name != "model" and not s.supported(devtype):
            state[s.name] = None
            continue
        state[s.name] = s.read(dev)
        if s.name == "model":
            devtype = state[s.name]
    return state


def apply_changes(dev, changes, state, unit=CELSIUS):
    """Write {name: raw} in table order, read back, and return a list of
    (setting, ok, message), temperatures in unit. 'state' is updated with
    what the logger now holds."""
    written = []  # (setting, wanted, actual, error); error is None on success
    for s in SETTINGS:
        if s.name not in changes:
            continue
        wanted = changes[s.name]
        try:
            s.write(dev, wanted)
            actual = s.read(dev)
        except FriggaError as e:
            written.append((s, wanted, None, str(e)))
            continue
        state[s.name] = actual
        written.append((s, wanted, actual, None))
    # Described only once all are written.
    results = []
    for s, wanted, actual, error in written:
        if error is not None:
            results.append((s, False, error))
            continue
        if isinstance(s, ClockSetting):
            ok = actual is not None and actual[1] == wanted and abs(s.drift(actual)) < 5
        else:
            ok = actual is not None and s.same(actual, wanted)
        shown = s.format(actual, unit) if actual is not None else "no reply"
        results.append((s, ok, shown if ok else "wrote %s but logger reports %s" % (s.format_staged(wanted, unit), shown)))
    return results


# --------------------------------------------------------------------------
# CLI
# --------------------------------------------------------------------------

def jsonable(raw):
    if isinstance(raw, Limits):
        return None if raw == ALARM_OFF else raw._asdict()
    if isinstance(raw, tuple):
        return {"time": raw[0].strftime("%Y-%m-%dT%H:%M:%S"), "utc_offset": format_offset(raw[1])}
    return raw


def temp_unit(args):
    return FAHRENHEIT if getattr(args, "fahrenheit", False) else CELSIUS


def print_state(state, as_json, unit):
    if as_json:
        print(json.dumps({k: jsonable(v) for k, v in state.items() if v is not None}, indent=2, ensure_ascii=False))
        return
    for s in SETTINGS:
        raw = state.get(s.name)
        if raw is not None:
            print("%-15s %-22s %s" % (s.name, s.label, s.format(raw, unit)))


def cmd_status(dev, args):
    print_state(read_settings(dev), args.json, temp_unit(args))
    return 0


def cmd_get(dev, args):
    for name in args.names:
        if name not in BY_NAME:
            raise FriggaError("unknown setting %r (try: frigga.py settings)" % name)
    state = read_settings(dev, set(args.names))
    status = 0
    for name in args.names:
        if state[name] is None:
            print("%s: not supported by this logger" % name, file=sys.stderr)
            status = 1
        elif args.json:
            continue
        else:
            print(BY_NAME[name].format(state[name], temp_unit(args)))
    if args.json:
        print(json.dumps({n: jsonable(state[n]) for n in args.names if state[n] is not None}, indent=2, ensure_ascii=False))
    return status


def cmd_set(dev, args):
    unit = temp_unit(args)
    changes = {}
    for item in args.assignments:
        name, sep, text = item.partition("=")
        s = BY_NAME.get(name)
        if not sep or s is None:
            raise FriggaError("expected NAME=VALUE with a known name, got %r (try: frigga.py settings)" % item)
        if not s.writable:
            raise FriggaError("%s is read-only" % name)
        try:
            changes[name] = s.parse(text, unit)
        except ValueError as e:
            raise FriggaError("%s: %s" % (name, e))
    state = read_settings(dev)
    for name in changes:
        if state[name] is None:
            raise FriggaError("%s is not supported by this logger" % name)
    status = 0
    for s, ok, message in apply_changes(dev, changes, state, unit):
        print("%-15s %s%s" % (s.name, "" if ok else "FAILED: ", message))
        status = status or (0 if ok else 1)
    return status


def cmd_sync_time(dev, args):
    s = BY_NAME["timezone"]
    current = s.read(dev)
    if args.tz is not None:
        try:
            offset = parse_offset(args.tz)
        except ValueError as e:
            raise FriggaError(str(e))
    elif current is not None:
        offset = current[1]
    else:
        offset = parse_offset("local")
    state = {}
    for s, ok, message in apply_changes(dev, {"timezone": offset}, state):
        print("%s%s" % ("" if ok else "FAILED: ", message))
        return 0 if ok else 1


def cmd_raw(dev, args):
    reply = dev.command(args.command, args.encoding)
    print(reply)
    return 0 if reply else 1


def cmd_action(dev, args):
    cmd, what = ACTIONS[args.name]
    if not args.yes:
        raise FriggaError("this will %s (%s); repeat with --yes to go ahead" % (what, cmd))
    reply = dev.command(cmd)
    print(reply or "(no reply)")
    return 0


def cmd_settings(args):
    for s in SETTINGS:
        kind = "" if s.writable else "read-only"
        print("%-15s %-22s %s" % (s.name, s.label, s.hint or kind))
    return 0


# --------------------------------------------------------------------------

def main(argv=None):
    # Options accepted before or after the command, as in the Rust CLI.
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("-F", "--fahrenheit", action="store_true", default=argparse.SUPPRESS,
                        help="show temperatures in Fahrenheit, and read bare typed ones as Fahrenheit")
    p = argparse.ArgumentParser(prog="frigga.py", description="Configure a Frigga M1/M2 USB temperature logger.",
                                parents=[common])
    p.add_argument("--device", help="logger to use: hidraw path or serial number (default: $FRIGGA_DEVICE, else the first found)")
    sub = p.add_subparsers(dest="cmd")
    sp = sub.add_parser("status", help="show every setting", parents=[common])
    sp.add_argument("--json", action="store_true")
    sp = sub.add_parser("get", help="print one or more settings", parents=[common])
    sp.add_argument("names", nargs="+", metavar="NAME")
    sp.add_argument("--json", action="store_true")
    sp = sub.add_parser("set", help="write settings and read them back", parents=[common])
    sp.add_argument("assignments", nargs="+", metavar="NAME=VALUE")
    sp = sub.add_parser("sync-time", help="set the logger's clock from this computer", parents=[common])
    sp.add_argument("--tz", metavar="OFFSET", help="UTC offset such as -08:00, utc or local (default: keep the logger's)")
    sp = sub.add_parser("raw", help="send one AT command and print the reply", parents=[common])
    sp.add_argument("command")
    sp.add_argument("--encoding", default="ascii", help="ascii (default) or gb2312 for shipment text")
    sp = sub.add_parser("action", help="device actions: " + ", ".join(ACTIONS), parents=[common])
    sp.add_argument("name", choices=sorted(ACTIONS))
    sp.add_argument("--yes", action="store_true", help="really do it")
    sub.add_parser("settings", help="list setting names and accepted values", parents=[common])
    # argparse takes "--tz -09:30" as two options; bind the value to the flag.
    argv = list(sys.argv[1:] if argv is None else argv)
    for i in range(len(argv) - 1):
        if argv[i] == "--tz":
            argv[i:i + 2] = ["--tz=" + argv[i + 1]]
            break
    args = p.parse_args(argv)

    if args.cmd == "settings":
        return cmd_settings(args)
    handlers = {None: cmd_status, "status": cmd_status, "get": cmd_get, "set": cmd_set,
                "sync-time": cmd_sync_time, "raw": cmd_raw, "action": cmd_action}
    if args.cmd is None:
        args.json = False
    try:
        dev = open_logger(args.device)
        try:
            return handlers[args.cmd](dev, args)
        finally:
            dev.close()
    except FriggaError as e:
        print("frigga: %s" % e, file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        return 130


if __name__ == "__main__":
    sys.exit(main())
