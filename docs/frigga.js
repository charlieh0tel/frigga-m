// Frigga M1/M2 logger protocol and settings, independent of the page.
// See PROTOCOL.md for the wire format.  Mirrors old/frigga.py.

import { encodeGb2312, decodeGb2312 } from "./gb2312.js";

export const DEVICE_FILTERS = [
  { vendorId: 0x28e9, productId: 0x0277 },
  { vendorId: 0x464d, productId: 0x0402 },
];

const OUT_REPORT_ID = 1;
const IN_REPORT_ID = 2;
const DEFAULT_OUT_REPORT_BYTES = 61;
const BITS_PER_BYTE = 8;
const REPLY_TIMEOUT_MS = 1500;
const REPLY_GAP_MS = 200;
const ASCII_LIMIT = 0x80;
const STRIPPED_BYTES = new Set([0x00, 0x02]);
const SECONDS_PER_MINUTE = 60;
const MINUTES_PER_HOUR = 60;
const MAX_OFFSET_MINUTES = 14 * MINUTES_PER_HOUR;
const MS_PER_SECOND = 1000;
const MS_PER_MINUTE = SECONDS_PER_MINUTE * MS_PER_SECOND;
const CLOCK_IN_SYNC_SECONDS = 3;
const CLOCK_VERIFY_SECONDS = 5;
const MIN_TEXT_BYTES = 2;
const SET_OK = "OK";
const QUERY_TERMINATOR = ";";
// Every command starts with this; seeing it inside a reply value means
// another program's reply got mixed in.
const COMMAND_PREFIX = "AT+";
// Tries per command when replies get mixed; the vendor app also tries 3 times.
const ATTEMPTS = 3;

// Set commands the firmware applies without replying (see PROTOCOL.md).
const SILENT_SETS = new Set(["AT+SETDSTARTTIME:", "AT+SETHIGHTEMP:"]);

export const STATES = {
  0: "initial",
  1: "factory",
  2: "silent (not started)",
  3: "start delay",
  4: "recording",
  5: "stopped",
  6: "paused",
};

export class FriggaError extends Error {}

// --------------------------------------------------------------------------
// Transport
// --------------------------------------------------------------------------

function outReportBytes(device) {
  for (const collection of device.collections ?? []) {
    for (const report of collection.outputReports ?? []) {
      if (report.reportId !== OUT_REPORT_ID) continue;
      const bits = report.items.reduce((sum, item) => sum + item.reportSize * item.reportCount, 0);
      if (bits > 0) return bits / BITS_PER_BYTE;
    }
  }
  return DEFAULT_OUT_REPORT_BYTES;
}

function encodeAscii(text) {
  const bytes = new Uint8Array(text.length);
  for (let i = 0; i < text.length; i++) {
    const code = text.charCodeAt(i);
    if (code >= ASCII_LIMIT) throw new FriggaError(`character "${text[i]}" cannot be sent to the logger`);
    bytes[i] = code;
  }
  return bytes;
}

// One open logger.  Commands are serialized: each waits for the previous
// reply, because replies carry no tag tying them to a command.
export class Logger {
  constructor(device) {
    this.device = device;
    this.outBytes = outReportBytes(device);
    this.queue = Promise.resolve();
    this.lastReplyAt = 0; // Date.now() when the last reply's first report arrived
  }

  static async open(device) {
    if (!device.opened) await device.open();
    return new Logger(device);
  }

  async close() {
    if (this.device.opened) await this.device.close();
  }

  // Resolves to the reply text, or "" if the logger stays silent.
  command(cmd, gb = false) {
    const run = () => this.#exchange(cmd, gb);
    const result = this.queue.then(run, run);
    this.queue = result.catch(() => {});
    return result;
  }

  #exchange(cmd, gb) {
    const body = gb ? encodeGb2312(cmd) : encodeAscii(cmd);
    if (body.length > this.outBytes) throw new FriggaError(`command too long for one report: ${cmd}`);
    const data = new Uint8Array(this.outBytes);
    data.set(body);
    return new Promise((resolve, reject) => {
      const chunks = [];
      let timer = null;
      const finish = () => {
        this.device.removeEventListener("inputreport", onReport);
        const joined = chunks.flatMap((chunk) => [...chunk]).filter((b) => !STRIPPED_BYTES.has(b));
        const bytes = Uint8Array.from(joined);
        resolve((gb ? decodeGb2312(bytes) : new TextDecoder().decode(bytes)).trim());
      };
      const onReport = (event) => {
        if (event.reportId !== IN_REPORT_ID) return;
        if (chunks.length === 0) this.lastReplyAt = Date.now();
        const view = event.data;
        chunks.push(new Uint8Array(view.buffer.slice(view.byteOffset, view.byteOffset + view.byteLength)));
        clearTimeout(timer);
        timer = setTimeout(finish, REPLY_GAP_MS);
      };
      this.device.addEventListener("inputreport", onReport);
      timer = setTimeout(finish, REPLY_TIMEOUT_MS);
      this.device.sendReport(OUT_REPORT_ID, data).catch((err) => {
        clearTimeout(timer);
        this.device.removeEventListener("inputreport", onReport);
        reject(new FriggaError(`lost contact with the logger: ${err.message}`));
      });
    });
  }

  // Like command, but resends while mixed(cmd, reply) says the reply has
  // another command's reply mixed in.
  async #checked(cmd, gb, mixed) {
    let reply = "";
    for (let attempt = 0; attempt < ATTEMPTS; attempt++) {
      reply = await this.command(cmd, gb);
      if (!mixed(cmd, reply)) return reply;
    }
    throw new FriggaError(
      `replies to ${cmd} keep mixing with another program's (last: ${JSON.stringify(reply)}); close it`,
    );
  }

  // Sends a GET command; resolves to its value, or null if unsupported.
  async query(cmd, gb = false) {
    const reply = await this.#checked(cmd, gb, queryMixed);
    return reply === "" ? null : queryValue(cmd, reply);
  }

  // Sends a SET command; throws unless the logger answers OK.  Some sets
  // take effect without any reply; for those silentOk accepts silence and
  // the caller relies on reading the value back.
  async send(cmd, gb = false, silentOk = false) {
    const reply = await this.#checked(cmd, gb, (_, whole) => whole.includes(COMMAND_PREFIX));
    if (reply === SET_OK || (silentOk && reply === "")) return;
    throw new FriggaError(`${cmd} -> ${reply || "no reply"}`);
  }
}

// True if a query reply is, or has mixed in, another command's reply: it
// echoes a different command, or its value holds a command.
function queryMixed(cmd, reply) {
  return (
    (reply.startsWith(COMMAND_PREFIX) && !reply.startsWith(cmd)) || queryValue(cmd, reply).includes(COMMAND_PREFIX)
  );
}

// The value in a query reply: without the echoed command (or, when the
// echo is partial, everything through the first ':') and one trailing ';'.
function queryValue(cmd, reply) {
  let value = reply;
  if (value.startsWith(cmd)) value = value.slice(cmd.length);
  else if (value.includes(":")) value = value.slice(value.indexOf(":") + 1);
  return value.endsWith(QUERY_TERMINATOR) ? value.slice(0, -QUERY_TERMINATOR.length) : value;
}

// --------------------------------------------------------------------------
// Value helpers
// --------------------------------------------------------------------------

// Duration unit suffixes and their length in seconds, largest first.
const DURATION_UNITS = [
  ["d", 86400],
  ["h", 3600],
  ["m", 60],
  ["s", 1],
];

export function parseDuration(text) {
  const t = text.trim().toLowerCase().replaceAll(" ", "");
  if (/^\d+$/.test(t)) return Number(t);
  if (!/^(\d+[dhms])+$/.test(t)) throw new RangeError("expected a duration such as 600, 90s, 10m, 1h30m or 2d");
  const sizes = Object.fromEntries(DURATION_UNITS);
  return [...t.matchAll(/(\d+)([dhms])/g)].reduce((sum, [, n, unit]) => sum + Number(n) * sizes[unit], 0);
}

export function formatDuration(seconds) {
  if (seconds === 0) return "0s";
  let rest = seconds;
  const parts = [];
  for (const [unit, size] of DURATION_UNITS) {
    const n = Math.floor(rest / size);
    rest %= size;
    if (n) parts.push(`${n}${unit}`);
  }
  return parts.join("");
}

const FAHRENHEIT_SCALE = 1.8;
const FAHRENHEIT_ZERO = 32;
const TENTHS = 10;

// Temperature units: the one temperatures are shown in, and that a bare
// typed number means.
export const CELSIUS = "C";
export const FAHRENHEIT = "F";

// Rounds halves to the even neighbor, as the CLI does.
function roundTiesEven(x) {
  const n = Math.round(x);
  return n - x === 0.5 && n % 2 !== 0 ? n - 1 : n;
}

// Returns tenths of a degree C.  A trailing C or F picks the unit; a bare
// number is in unit.
export function parseTemp(text, unit = CELSIUS) {
  const m = /^\s*([+-]?\d+(?:\.\d+)?)\s*\u00b0?\s*([cCfF]?)\s*$/.exec(text);
  if (!m) throw new RangeError("expected a temperature such as 8, -18.5, 8C or 46.4F");
  const value = Number(m[1]);
  const celsius = (m[2].toUpperCase() || unit) === FAHRENHEIT ? (value - FAHRENHEIT_ZERO) / FAHRENHEIT_SCALE : value;
  return roundTiesEven(celsius * TENTHS);
}

// Tenths of a degree C as degrees in unit.
export function degrees(tenths, unit) {
  const celsius = tenths / TENTHS;
  return unit === FAHRENHEIT ? celsius * FAHRENHEIT_SCALE + FAHRENHEIT_ZERO : celsius;
}

export function localOffsetMinutes() {
  return -new Date().getTimezoneOffset();
}

// Returns a UTC offset in minutes from "+08:00", "-0930", "utc", "local"...
export function parseOffset(text) {
  const t = text.trim().toLowerCase();
  if (t === "local") return localOffsetMinutes();
  if (t === "utc" || t === "z") return 0;
  const m = /^(?:utc)?([+-]?)(\d{1,2})(?::?(\d{2}))?$/.exec(t);
  if (!m) throw new RangeError("expected a UTC offset such as +08:00, -0930, utc or local");
  const mins = Number(m[3] ?? 0);
  const total = Number(m[2]) * MINUTES_PER_HOUR + mins;
  if (total > MAX_OFFSET_MINUTES || mins >= MINUTES_PER_HOUR) throw new RangeError("UTC offset out of range");
  return m[1] === "-" ? -total : total;
}

const pad2 = (n) => String(n).padStart(2, "0");

function offsetDigits(minutes) {
  const abs = Math.abs(minutes);
  return pad2(Math.floor(abs / MINUTES_PER_HOUR)) + pad2(abs % MINUTES_PER_HOUR);
}

export function formatOffset(minutes) {
  const digits = offsetDigits(minutes);
  return `UTC${minutes < 0 ? "-" : "+"}${digits.slice(0, 2)}:${digits.slice(2)}`;
}

// The vendor app strips these before sending; the firmware evidently
// treats ASCII parentheses and command prefixes specially.
export function cleanText(text) {
  return text
    .replaceAll("\n", "")
    .replaceAll("\r", "")
    .replaceAll("(", "\uff08")
    .replaceAll(")", "\uff09")
    .replaceAll("AT+GET", "")
    .replaceAll("AT+SET", "");
}

export function gbLength(text) {
  try {
    return encodeGb2312(text).length;
  } catch (err) {
    throw new RangeError(err.message);
  }
}

const rstrip = (s) => s.replace(/\s+$/, "");

// "YYYYMMDDHHMMSS" as a millisecond count, treating the wall time as UTC.
function wallToMs(digits) {
  const [y, mo, d, h, mi, s] = [0, 4, 6, 8, 10, 12].map((i, k) => Number(digits.slice(i, k ? i + 2 : 4)));
  return Date.UTC(y, mo - 1, d, h, mi, s);
}

function msToWall(ms) {
  const t = new Date(ms);
  return (
    t.getUTCFullYear() +
    pad2(t.getUTCMonth() + 1) +
    pad2(t.getUTCDate()) +
    pad2(t.getUTCHours()) +
    pad2(t.getUTCMinutes()) +
    pad2(t.getUTCSeconds())
  );
}

function formatWall(ms) {
  return new Date(ms).toISOString().slice(0, 19).replace("T", " ");
}

// --------------------------------------------------------------------------
// Settings
// --------------------------------------------------------------------------

// Typed and shown for an alarm that is off.
export const OFF = "off";
// Between the low and high limit of a typed or edited alarm.
const RANGE_SEPARATOR = "..";
// Between the low and high limit of a shown alarm.
const RANGE_SHOWN = " .. ";
const HUMIDITY_UNIT = "%RH";
// Alarm limits the vendor app allows on any model, in tenths of a degree C.
const MIN_ALARM_TENTHS = -400;
const MAX_ALARM_TENTHS = 800;
const MIN_HUMIDITY = 0;
const MAX_HUMIDITY = 100;
// Model-string prefix of humidity models: 'M', a digit, 'H'.
const HUMIDITY_MODEL = /^M\dH/;

// One configurable value.  "raw" is what read() returns and write() takes:
// a number for most settings, a string for text, {low, high} for alarms,
// {wallMs, offset, readAt} for the clock (or a bare offset when staged for
// writing).  unit, where taken, is the temperature unit (CELSIUS or
// FAHRENHEIT) values are shown and typed in.
class Setting {
  writable = true;
  choices = null; // [raw, label] pairs for enumerated settings
  hint = "";
  humidityOnly = false; // true if only humidity models answer it

  constructor(name, label, get, set = null) {
    Object.assign(this, { name, label, get, set });
  }

  supported(devtype) {
    return !this.humidityOnly || HUMIDITY_MODEL.test(devtype ?? "");
  }

  async read(dev) {
    return this.decode(await dev.query(this.get));
  }

  async write(dev, raw) {
    await dev.send(this.set + this.encode(raw), false, SILENT_SETS.has(this.set));
  }

  decode(value) {
    return value;
  }

  encode(raw) {
    return String(raw);
  }

  format(raw, _unit) {
    return String(raw);
  }

  formatStaged(raw, unit) {
    return this.format(raw, unit);
  }

  // Text to put in the edit field.
  editText(raw, _unit) {
    return String(raw);
  }

  same(a, b) {
    return a === b;
  }
}

const toInt = (value) => (value === null ? null : Number.parseInt(value, 10));

class Info extends Setting {
  writable = false;

  constructor(name, label, get, fmt = null) {
    super(name, label, get);
    this.fmt = fmt;
  }

  format(raw) {
    return this.fmt ? this.fmt(raw) : String(raw);
  }
}

class IntSetting extends Setting {
  constructor(name, label, get, set, lo, hi, unit = "") {
    super(name, label, get, set);
    Object.assign(this, { lo, hi, unit });
    this.range = `${lo} to ${hi}${unit ? " " + unit : ""}`;
    this.hint = this.range;
  }

  decode(value) {
    return toInt(value);
  }

  parse(text) {
    if (!/^\s*[+-]?\d+\s*$/.test(text)) throw new RangeError("expected a whole number");
    const n = Number(text);
    if (n < this.lo || n > this.hi) throw new RangeError(`must be ${this.range}`);
    return n;
  }

  format(raw) {
    return this.unit ? `${raw} ${this.unit}` : String(raw);
  }
}

class DurationSetting extends IntSetting {
  constructor(name, label, get, set, lo, hi, note = "") {
    super(name, label, get, set, lo, hi);
    this.hint = `${formatDuration(lo)} to ${formatDuration(hi)}, e.g. 600, 10m, 1h30m${note}`;
  }

  parse(text) {
    const n = parseDuration(text);
    if (n < this.lo || n > this.hi) {
      throw new RangeError(`must be ${formatDuration(this.lo)} to ${formatDuration(this.hi)}`);
    }
    return n;
  }

  format(raw) {
    return `${formatDuration(raw)} (${raw} s)`;
  }

  editText(raw) {
    return formatDuration(raw);
  }
}

class EnumSetting extends Setting {
  constructor(name, label, get, set, choices) {
    super(name, label, get, set);
    this.choices = choices;
    this.hint = choices.map(([, l]) => l).join(" | ");
  }

  decode(value) {
    return toInt(value);
  }

  parse(text) {
    const t = text.trim().toLowerCase();
    const hit = this.choices.find(([raw, l]) => t === l.toLowerCase() || t === String(raw));
    if (!hit) throw new RangeError(`expected one of: ${this.hint}`);
    return hit[0];
  }

  format(raw) {
    const hit = this.choices.find(([r]) => r === raw);
    return hit ? hit[1] : `unknown (${raw})`;
  }
}

// Units and range of an alarm's limits: tenths of a degree C.
const TEMPERATURE_SCALE = {
  min: MIN_ALARM_TENTHS,
  max: MAX_ALARM_TENTHS,
  hint:
    `${OFF}, or LOW${RANGE_SEPARATOR}HIGH; a bare number is in the chosen unit, ` +
    `e.g. 2${RANGE_SEPARATOR}8, 35.6F${RANGE_SEPARATOR}46.4F, -25${RANGE_SEPARATOR}-18`,

  symbol: (unit) => unit,

  // One limit as typed, in tenths.
  parseLimit(text, unit) {
    const tenths = parseTemp(text, unit);
    if (tenths < this.min || tenths > this.max) {
      const whole = (n) => `${degrees(n, unit).toFixed(0)} ${unit}`;
      throw new RangeError(`limits must be ${whole(this.min)} to ${whole(this.max)}`);
    }
    return tenths;
  },

  limitText: (n, unit) => degrees(n, unit).toFixed(1),
};

// Units and range of an alarm's limits: percent relative humidity.
const HUMIDITY_SCALE = {
  min: MIN_HUMIDITY,
  max: MAX_HUMIDITY,
  hint: `${OFF}, or LOW${RANGE_SEPARATOR}HIGH ${HUMIDITY_UNIT} within ${MIN_HUMIDITY} to ${MAX_HUMIDITY}, e.g. 20${RANGE_SEPARATOR}80`,

  symbol: () => HUMIDITY_UNIT,

  parseLimit(text) {
    if (!/^\s*[+-]?\d+\s*$/.test(text)) throw new RangeError("expected whole numbers");
    const n = Number(text);
    if (n < this.min || n > this.max) throw new RangeError(`limits must be ${this.min} to ${this.max} ${HUMIDITY_UNIT}`);
    return n;
  },

  limitText: (n) => String(n),
};

// The logger has no alarm on/off switch: both limits 0 is off, as the
// vendor's report treats it.
export const ALARM_OFF = Object.freeze({ low: 0, high: 0 });
export const isAlarmOff = (raw) => raw.low === ALARM_OFF.low && raw.high === ALARM_OFF.high;

// An alarm: a low and a high limit, each with its own get and set command,
// read and written together; raw is {low, high} in the scale's units.
class AlarmSetting extends Setting {
  // low and high are {get, set} commands; scale is TEMPERATURE_SCALE or
  // HUMIDITY_SCALE.
  constructor(name, label, low, high, scale) {
    super(name, label, null);
    Object.assign(this, { low, high, scale });
    this.hint = scale.hint;
  }

  // Both limits, or null if the logger does not answer either.
  async read(dev) {
    const low = await dev.query(this.low.get);
    const high = await dev.query(this.high.get);
    return low === null || high === null ? null : { low: toInt(low), high: toInt(high) };
  }

  // Low then high; off is both 0.
  async write(dev, raw) {
    for (const [limit, n] of [
      [this.low, raw.low],
      [this.high, raw.high],
    ]) {
      await dev.send(limit.set + n, false, SILENT_SETS.has(limit.set));
    }
  }

  // "off" or "LOW..HIGH".
  parse(text, unit = CELSIUS) {
    if (text.trim().toLowerCase() === OFF) return ALARM_OFF;
    const at = text.indexOf(RANGE_SEPARATOR);
    if (at < 0) throw new RangeError(`expected ${OFF} or LOW${RANGE_SEPARATOR}HIGH`);
    return this.parseLimits(text.slice(0, at), text.slice(at + RANGE_SEPARATOR.length), unit);
  }

  // The low and high limit, typed apart; low must be below high.
  parseLimits(lowText, highText, unit = CELSIUS) {
    const low = this.scale.parseLimit(lowText, unit);
    const high = this.scale.parseLimit(highText, unit);
    if (low >= high) throw new RangeError("low limit must be below high limit");
    return { low, high };
  }

  // Unit symbol of the limits: "C", "F" or "%RH".
  symbol(unit = CELSIUS) {
    return this.scale.symbol(unit);
  }

  // The low and high limit as edit text in unit, e.g. ["2.0", "8.0"].
  limitTexts(raw, unit) {
    return [raw.low, raw.high].map((n) => this.scale.limitText(n, unit));
  }

  format(raw, unit = CELSIUS) {
    if (isAlarmOff(raw)) return OFF;
    return `${this.limitTexts(raw, unit).join(RANGE_SHOWN)} ${this.symbol(unit)}`;
  }

  editText(raw, unit = CELSIUS) {
    return isAlarmOff(raw) ? OFF : this.limitTexts(raw, unit).join(RANGE_SEPARATOR);
  }

  same(a, b) {
    return a.low === b.low && a.high === b.high;
  }
}

class TextSetting extends Setting {
  gb = true;
  maxBytes = 40;
  hint = "up to 40 bytes of text; empty to clear";

  async read(dev) {
    const value = await dev.query(this.get, this.gb);
    return value === null ? null : rstrip(value);
  }

  parse(text) {
    const t = rstrip(cleanText(text));
    if (gbLength(t) > this.maxBytes) throw new RangeError(`too long: at most ${this.maxBytes} bytes`);
    return t;
  }

  // The vendor app never sends an empty or one-character value.
  async write(dev, raw) {
    await dev.send(this.set + raw.padEnd(MIN_TEXT_BYTES), this.gb);
  }

  format(raw) {
    return raw || "(empty)";
  }
}

const NOTE_SLOTS = 7;
const NOTE_SLOT_BYTES = 39;
const SLOT_MARK = "%d";

class NoteSetting extends TextSetting {
  hint = `up to about ${NOTE_SLOTS * NOTE_SLOT_BYTES} bytes of text; empty to clear`;

  constructor(name, label) {
    super(name, label, `AT+GETMULTID:SD${SLOT_MARK}:`, `AT+SETMULTID:SD${SLOT_MARK}:`);
  }

  async read(dev) {
    const parts = [];
    for (let i = 1; i <= NOTE_SLOTS; i++) {
      const value = await dev.query(this.get.replace(SLOT_MARK, i), this.gb);
      if (value === null) return null;
      parts.push(value);
    }
    return rstrip(parts.join(""));
  }

  split(text) {
    const chunks = [];
    let current = "";
    for (const ch of text) {
      if (gbLength(current + ch) > NOTE_SLOT_BYTES) {
        chunks.push(current);
        current = "";
      }
      current += ch;
    }
    if (current) chunks.push(current);
    return chunks;
  }

  parse(text) {
    const t = rstrip(cleanText(text));
    if (this.split(t).length > NOTE_SLOTS) {
      throw new RangeError(`too long: at most ${NOTE_SLOTS * NOTE_SLOT_BYTES} bytes`);
    }
    return t;
  }

  async write(dev, raw) {
    const chunks = this.split(raw);
    for (let i = 1; i <= NOTE_SLOTS; i++) {
      await dev.send(this.set.replace(SLOT_MARK, i) + (chunks[i - 1] ?? "").padEnd(MIN_TEXT_BYTES), this.gb);
    }
  }

  // Slots are space-padded, so compare ignoring padding at the seams.
  same(a, b) {
    return a.replaceAll(" ", "") === b.replaceAll(" ", "");
  }
}

// Clock and time zone.  Reads as {wallMs, offset, readAt}; written as an
// offset, which also sets the clock from this computer.  readAt is the host
// time when the GETTIME reply arrived, so drift excludes render delay.
class ClockSetting extends Setting {
  hint = "UTC offset, e.g. -08:00, +0530, utc, local; also sets the clock from this computer";

  async read(dev) {
    const reply = await dev.command(this.get);
    const m = /(\d{14})TZ:(-?)(\d*)/.exec(reply);
    if (!m) return null;
    let digits = m[3];
    if (digits.length === 1 || digits.length === 3) digits = "0" + digits;
    digits = digits.padEnd(4, "0");
    const offset = Number(digits.slice(0, 2)) * MINUTES_PER_HOUR + Number(digits.slice(2, 4));
    return { wallMs: wallToMs(m[1]), offset: m[2] ? -offset : offset, readAt: dev.lastReplyAt };
  }

  parse(text) {
    return parseOffset(text);
  }

  async write(dev, raw) {
    const offset = typeof raw === "number" ? raw : raw.offset;
    const wall = msToWall(Date.now() + offset * MS_PER_MINUTE);
    await dev.send(`${this.set}${wall}TZ:${offset < 0 ? "-" : ""}${offsetDigits(offset)}`);
  }

  // Logger wall time now, advanced by the time elapsed since it was read.
  static wallNow(raw) {
    return raw.wallMs + (Date.now() - raw.readAt);
  }

  // Seconds the logger's clock is ahead of this computer's.
  static drift(raw) {
    return (raw.wallMs - raw.offset * MS_PER_MINUTE - raw.readAt) / MS_PER_SECOND;
  }

  format(raw) {
    const drift = ClockSetting.drift(raw);
    const note = Math.abs(drift) < CLOCK_IN_SYNC_SECONDS ? "in sync" : `${drift > 0 ? "+" : ""}${drift.toFixed(0)} s vs this computer`;
    return `${formatWall(ClockSetting.wallNow(raw))} ${formatOffset(raw.offset)} (${note})`;
  }

  formatStaged(raw) {
    return `set from this computer, ${formatOffset(raw)}`;
  }

  editText(raw) {
    return formatOffset(typeof raw === "number" ? raw : raw.offset).slice("UTC".length);
  }

  verify(actual, offset) {
    return actual !== null && actual.offset === offset && Math.abs(ClockSetting.drift(actual)) < CLOCK_VERIFY_SECONDS;
  }
}

export const isClock = (s) => s instanceof ClockSetting;
export const isAlarm = (s) => s instanceof AlarmSetting;
export const isNote = (s) => s instanceof NoteSetting;
export const isText = (s) => s instanceof TextSetting;

function formatExpiry(value) {
  const seconds = Number(value);
  if (!Number.isFinite(seconds)) return String(value);
  return `${formatWall(seconds * MS_PER_SECOND).slice(0, 16)} UTC (epoch ${value})`;
}

function formatState(value) {
  const n = Number(value);
  return Number.isInteger(n) ? `${value}: ${STATES[n] ?? "unknown"}` : String(value);
}

export const ON_OFF = [
  [0, "off"],
  [1, "on"],
];

const MAX_START_DELAY = 864000;
const MIN_INTERVAL = 60;
const MAX_INTERVAL = 86400;
const MIN_DISPLAY_SECONDS = 5;
const MAX_DISPLAY_SECONDS = 60;

// Get and set commands for one alarm limit, e.g. AT+GETLOWT2: and AT+SETLOWT2:.
const limit = (word) => ({ get: `AT+GET${word}:`, set: `AT+SET${word}:` });

// Every known setting in read and write order.
export const SETTINGS = [
  new Info("model", "Model", "AT+GETDEVTYPE:"),
  new Info("serial", "Serial number", "AT+GETSN:"),
  new Info("state", "State", "AT+GETMODE:", formatState),
  new Info("battery", "Battery level", "AT+GETBATVOL:"),
  new Info("expiry", "Expiry", "AT+GETMULTID:EXPTIME:", formatExpiry),
  new Info("start-mode", "Start mode", "AT+GETMULTID:BootMode:"),
  new Info("start-time", "Timed start", "AT+GETMULTID:BootTime:"),
  new ClockSetting("timezone", "Clock / time zone", "AT+GETTIME:", "AT+SETTIMEZONE:"),
  new DurationSetting("interval", "Log interval", "AT+GETTEMPPERIOD:", "AT+SETTEMPPERIOD:", MIN_INTERVAL, MAX_INTERVAL, "; vendor app offers 1, 2, 5, 10, 30, 60 min"),
  new DurationSetting("start-delay", "Start delay", "AT+GETDSTARTTIME:", "AT+SETDSTARTTIME:", 0, MAX_START_DELAY),
  new EnumSetting("unit", "Display unit", "AT+GETMULTID:UNIT:", "AT+SETMULTID:UNIT:", [
    [0, "C"],
    [1, "F"],
  ]),
  new AlarmSetting("alarm", "Temp alarm", limit("LOWTEMP"), limit("HIGHTEMP"), TEMPERATURE_SCALE),
  new AlarmSetting("alarm2", "Temp alarm 2", limit("LOWT2"), limit("HIGHT2"), TEMPERATURE_SCALE),
  new AlarmSetting("alarm3", "Temp alarm 3", limit("LOWT3"), limit("HIGHT3"), TEMPERATURE_SCALE),
  Object.assign(new AlarmSetting("humidity-alarm", "Humidity alarm", limit("LOWHUMI"), limit("HIGHHUMI"), HUMIDITY_SCALE), {
    humidityOnly: true,
  }),
  new EnumSetting("button-stop", "Stop by button", "AT+KEYSTOPENABLEGET:", "AT+KEYSTOPENABLESET:", ON_OFF),
  new EnumSetting("repeat-start", "Repeat start", "AT+GETMULTID:MULTON:", "AT+SETMULTID:MULTON:", ON_OFF),
  new IntSetting("display-time", "Display on time", "AT+GETMULTID:SLEEPTIME:", "AT+SETMULTID:SLEEPTIME:", MIN_DISPLAY_SECONDS, MAX_DISPLAY_SECONDS, "s"),
  new EnumSetting("pdf-language", "PDF language", "AT+GETPDFLAN:", "AT+SETPDFLAN:", [
    [0, "chinese"],
    [1, "english"],
  ]),
  new TextSetting("shipment-id", "Shipment ID", "AT+GETMULTID:SID:", "AT+SETMULTID:SID:"),
  new NoteSetting("shipment-note", "Shipment description"),
];

export const BY_NAME = Object.fromEntries(SETTINGS.map((s) => [s.name, s]));

// Resolves to {name: raw}; null marks a setting this logger does not answer.
export async function readSettings(dev, onProgress = () => {}) {
  const state = {};
  for (const s of SETTINGS) {
    onProgress(s);
    state[s.name] = s.name === "model" || s.supported(state.model) ? await s.read(dev) : null;
  }
  return state;
}

// Writes {name: raw} in table order, reads each back, and resolves to a list
// of {setting, ok, message}, temperatures in unit.  "state" is updated with
// what the logger holds.
export async function applyChanges(dev, changes, state, unit = CELSIUS, onProgress = () => {}) {
  const written = []; // {setting, wanted, actual} or {setting, error}
  for (const s of SETTINGS) {
    if (!(s.name in changes)) continue;
    const wanted = changes[s.name];
    onProgress(s);
    try {
      await s.write(dev, wanted);
      const actual = await s.read(dev);
      state[s.name] = actual;
      written.push({ setting: s, wanted, actual });
    } catch (err) {
      written.push({ setting: s, error: err.message });
    }
  }
  // Described only once all are written.
  return written.map(({ setting: s, wanted, actual, error }) => {
    if (error !== undefined) return { setting: s, ok: false, message: error };
    const ok = isClock(s) ? s.verify(actual, wanted) : actual !== null && s.same(actual, wanted);
    const shown = actual === null ? "no reply" : s.format(actual, unit);
    return {
      setting: s,
      ok,
      message: ok ? shown : `wrote ${s.formatStaged(wanted, unit)} but logger reports ${shown}`,
    };
  });
}
