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

  // Sends a GET command; resolves to its value, or null if unsupported.
  async query(cmd, gb = false) {
    let reply = await this.command(cmd, gb);
    if (reply === "") return null;
    if (reply.startsWith(cmd)) reply = reply.slice(cmd.length);
    else if (reply.includes(":")) reply = reply.slice(reply.indexOf(":") + 1);
    return reply.endsWith(";") ? reply.slice(0, -1) : reply;
  }

  // Sends a SET command; throws unless the logger answers OK.  Some sets
  // take effect without any reply; for those silentOk accepts silence and
  // the caller relies on reading the value back.
  async send(cmd, gb = false, silentOk = false) {
    const reply = await this.command(cmd, gb);
    if (reply === "OK" || (silentOk && reply === "")) return;
    throw new FriggaError(`${cmd} -> ${reply || "no reply"}`);
  }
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

export const cToF = (c) => c * FAHRENHEIT_SCALE + FAHRENHEIT_ZERO;

// Returns tenths of a degree C.  A bare number is in defaultUnit ("C" or "F").
export function parseTemp(text, defaultUnit = "C") {
  const m = /^\s*([+-]?\d+(?:\.\d+)?)\s*\u00b0?\s*([cCfF]?)\s*$/.exec(text);
  if (!m) throw new RangeError("expected a temperature such as 8, -18.5, 8C or 46.4F");
  const unit = (m[2] || defaultUnit).toUpperCase();
  const value = Number(m[1]);
  const celsius = unit === "F" ? (value - FAHRENHEIT_ZERO) / FAHRENHEIT_SCALE : value;
  return Math.round(celsius * TENTHS);
}

export function formatTemp(tenths, fahrenheit) {
  const c = tenths / TENTHS;
  return fahrenheit ? `${cToF(c).toFixed(1)} F (${c.toFixed(1)} C)` : `${c.toFixed(1)} C`;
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

// One configurable value.  "raw" is what read() returns and write() takes:
// a number for most settings, a string for text, {wallMs, offset, readAt}
// for the clock (or a bare offset when staged for writing).
class Setting {
  writable = true;
  choices = null; // [raw, label] pairs for enumerated settings
  hint = "";

  constructor(name, label, get, set = null) {
    Object.assign(this, { name, label, get, set });
  }

  supported(_devtype) {
    return true;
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

  format(raw, _state) {
    return String(raw);
  }

  formatStaged(raw, state) {
    return this.format(raw, state);
  }

  // Text to put in the edit field.
  editText(raw, _state) {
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
    this.hint = `${lo} to ${hi}${unit ? " " + unit : ""}`;
  }

  decode(value) {
    return toInt(value);
  }

  parse(text) {
    if (!/^\s*[+-]?\d+\s*$/.test(text)) throw new RangeError("expected a whole number");
    const n = Number(text);
    if (n < this.lo || n > this.hi) throw new RangeError(`must be ${this.hint}`);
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

const TEMP_LO = -400;
const TEMP_HI = 800;

class TempSetting extends Setting {
  hint = "degrees; bare number is in the display unit, e.g. 8, -18.5, 46.4F";

  constructor(name, label, get, set, lo = TEMP_LO, hi = TEMP_HI) {
    super(name, label, get, set);
    Object.assign(this, { lo, hi });
  }

  decode(value) {
    return toInt(value);
  }

  parse(text, displayUnit = "C") {
    const tenths = parseTemp(text, displayUnit);
    if (tenths < this.lo || tenths > this.hi) {
      throw new RangeError(`must be ${this.lo / TENTHS} to ${this.hi / TENTHS} C`);
    }
    return tenths;
  }

  format(raw, state) {
    return formatTemp(raw, state.unit === 1);
  }

  editText(raw, displayUnit = "C") {
    const c = raw / TENTHS;
    return (displayUnit === "F" ? cToF(c) : c).toFixed(1);
  }
}

class HumiditySetting extends IntSetting {
  supported(devtype) {
    return /^M\dH/.test(devtype ?? "");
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
export const isTemp = (s) => s instanceof TempSetting;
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

const ON_OFF = [
  [0, "off"],
  [1, "on"],
];

const MAX_START_DELAY = 864000;
const MIN_INTERVAL = 60;
const MAX_INTERVAL = 86400;
const MIN_DISPLAY_SECONDS = 5;
const MAX_DISPLAY_SECONDS = 60;
const MAX_HUMIDITY = 100;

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
  new TempSetting("high-temp", "High temp alarm", "AT+GETHIGHTEMP:", "AT+SETHIGHTEMP:"),
  new TempSetting("low-temp", "Low temp alarm", "AT+GETLOWTEMP:", "AT+SETLOWTEMP:"),
  new TempSetting("high-temp2", "High temp alarm 2", "AT+GETHIGHT2:", "AT+SETHIGHT2:"),
  new TempSetting("low-temp2", "Low temp alarm 2", "AT+GETLOWT2:", "AT+SETLOWT2:"),
  new TempSetting("high-temp3", "High temp alarm 3", "AT+GETHIGHT3:", "AT+SETHIGHT3:"),
  new TempSetting("low-temp3", "Low temp alarm 3", "AT+GETLOWT3:", "AT+SETLOWT3:"),
  new HumiditySetting("high-humidity", "High humidity alarm", "AT+GETHIGHHUMI:", "AT+SETHIGHHUMI:", 0, MAX_HUMIDITY, "%RH"),
  new HumiditySetting("low-humidity", "Low humidity alarm", "AT+GETLOWHUMI:", "AT+SETLOWHUMI:", 0, MAX_HUMIDITY, "%RH"),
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

// Cross-field checks the vendor app enforces; returns an error or null.
const LIMIT_PAIRS = [
  ["high-temp", "low-temp", "temperature"],
  ["high-humidity", "low-humidity", "humidity"],
];

export function checkLimits(state) {
  for (const [hi, lo, what] of LIMIT_PAIRS) {
    if (state[hi] != null && state[lo] != null && state[hi] <= state[lo]) {
      return `high ${what} alarm must be above the low ${what} alarm`;
    }
  }
  return null;
}

// Writes {name: raw} in table order, reads each back, and resolves to a list
// of {setting, ok, message}.  "state" is updated with what the logger holds.
export async function applyChanges(dev, changes, state, onProgress = () => {}) {
  const results = [];
  for (const s of SETTINGS) {
    if (!(s.name in changes)) continue;
    const wanted = changes[s.name];
    onProgress(s);
    let actual;
    try {
      await s.write(dev, wanted);
      actual = await s.read(dev);
    } catch (err) {
      results.push({ setting: s, ok: false, message: err.message });
      continue;
    }
    state[s.name] = actual;
    const ok = isClock(s) ? s.verify(actual, wanted) : actual !== null && s.same(actual, wanted);
    const shown = actual === null ? "no reply" : s.format(actual, state);
    results.push({
      setting: s,
      ok,
      message: ok ? shown : `wrote ${s.formatStaged(wanted, state)} but logger reports ${shown}`,
    });
  }
  return results;
}
