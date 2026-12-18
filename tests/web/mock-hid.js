// Mock Frigga M2D logger behind a fake navigator.hid, for testing the web
// page without hardware.  A classic script: load it before the page's
// modules (see mock.html), or evaluate it in node with globalThis.window set
// (see frigga.test.mjs).  Exposes window.mockHid, mockDevice, mockState and
// mockLog.
(() => {
  const OUT_REPORT_ID = 1;
  const IN_REPORT_ID = 2;
  const IN_DATA_BYTES = 23;
  const OUT_DATA_BYTES = 61;
  const BITS_PER_BYTE = 8;
  const REPORT_DELAY_MS = 5;
  const SET_OK = "OK";
  const MINUTES_PER_HOUR = 60;
  const MS_PER_MINUTE = 60000;
  const NOTE_SLOTS = 7;
  // Another program's reply, mixed into ours while crosstalk is pending.
  const FOREIGN_REPLY = "AT+GETHIGHT2:0;";

  // Strings are Latin-1 here: one char per byte, so GB2312 text round-trips.
  const latin1 = (bytes) => String.fromCharCode(...bytes);
  const bytesOf = (text) => Uint8Array.from(text, (c) => c.charCodeAt(0));
  const pad2 = (n) => String(n).padStart(2, "0");

  // What the logger holds, as the strings it replies with.
  const state = {
    devtype: "M2D#V1#1",
    serial: "M5010282",
    mode: "2",
    battery: "3",
    expiry: "1798732800",
    bootMode: "0",
    bootTime: "0",
    unit: "1",
    interval: "600",
    startDelay: "300",
    high: "50",
    low: "6",
    high2: "0",
    low2: "0",
    high3: "0",
    low3: "0",
    keyStop: "0",
    multiStart: "1",
    sleep: "5",
    pdfLanguage: "1",
    shipmentId: "",
    noteSlots: Array(NOTE_SLOTS).fill(""),
    // The logger clock runs in real time from when it was last set: it read
    // clockSetUtcMs (UTC) at host time clockSetAtMs.  Set as the mock loads.
    clockSetUtcMs: Date.now(),
    clockSetAtMs: Date.now(),
    offsetMinutes: -480,
    crosstalk: 0, // replies still to have FOREIGN_REPLY appended
    swapped: 0, // replies still to be replaced by FOREIGN_REPLY, as if ours went elsewhere
  };
  const log = []; // [command, reply] for every command received

  function wallNow() {
    const utcMs = state.clockSetUtcMs + (Date.now() - state.clockSetAtMs);
    const t = new Date(utcMs + state.offsetMinutes * MS_PER_MINUTE);
    return (
      t.getUTCFullYear() +
      pad2(t.getUTCMonth() + 1) +
      pad2(t.getUTCDate()) +
      pad2(t.getUTCHours()) +
      pad2(t.getUTCMinutes()) +
      pad2(t.getUTCSeconds())
    );
  }

  // The zone as GETTIME shows it: leading zeros dropped, e.g. -800.
  function zoneReply() {
    const abs = Math.abs(state.offsetMinutes);
    const digits = String(Number(pad2(Math.floor(abs / MINUTES_PER_HOUR)) + pad2(abs % MINUTES_PER_HOUR)));
    return (state.offsetMinutes < 0 ? "-" : "") + digits;
  }

  // GET command -> [reply style, state key, field name].  Style "echo"
  // replies command + value + ";"; "name" replies field name + ":" + value.
  const GETS = {
    "AT+GETSN:": ["echo", "serial"],
    "AT+GETMODE:": ["echo", "mode"],
    "AT+GETBATVOL:": ["echo", "battery"],
    "AT+GETMULTID:EXPTIME:": ["name", "expiry", "EXPTIME"],
    "AT+GETMULTID:BootMode:": ["name", "bootMode", "BootMode"],
    "AT+GETMULTID:BootTime:": ["name", "bootTime", "BootTime"],
    "AT+GETMULTID:UNIT:": ["name", "unit", "UNIT"],
    "AT+GETMULTID:SLEEPTIME:": ["name", "sleep", "SLEEPTIME"],
    "AT+GETTEMPPERIOD:": ["echo", "interval"],
    "AT+GETDSTARTTIME:": ["echo", "startDelay"],
    "AT+GETHIGHTEMP:": ["echo", "high"],
    "AT+GETLOWTEMP:": ["echo", "low"],
    "AT+GETHIGHT2:": ["echo", "high2"],
    "AT+GETLOWT2:": ["echo", "low2"],
    "AT+GETHIGHT3:": ["echo", "high3"],
    "AT+GETLOWT3:": ["echo", "low3"],
    "AT+KEYSTOPENABLEGET:": ["echo", "keyStop"],
    "AT+GETMULTID:MULTON:": ["echo", "multiStart"],
    "AT+GETPDFLAN:": ["echo", "pdfLanguage"],
    "AT+GETMULTID:SID:": ["echo", "shipmentId"],
  };
  // SET prefix -> [state key, true if the firmware replies nothing].
  const SETS = {
    "AT+SETTEMPPERIOD:": ["interval"],
    "AT+SETDSTARTTIME:": ["startDelay", true],
    "AT+SETHIGHTEMP:": ["high", true],
    "AT+SETLOWTEMP:": ["low"],
    "AT+SETHIGHT2:": ["high2"],
    "AT+SETLOWT2:": ["low2"],
    "AT+SETHIGHT3:": ["high3"],
    "AT+SETLOWT3:": ["low3"],
    "AT+KEYSTOPENABLESET:": ["keyStop"],
    "AT+SETMULTID:MULTON:": ["multiStart"],
    "AT+SETMULTID:UNIT:": ["unit"],
    "AT+SETMULTID:SLEEPTIME:": ["sleep"],
    "AT+SETPDFLAN:": ["pdfLanguage"],
    "AT+SETMULTID:SID:": ["shipmentId"],
  };

  function respond(command) {
    if (command === "AT+GETDEVTYPE:") return state.devtype;
    if (command === "AT+GETTIME:") return `${wallNow()}TZ:${zoneReply()}`;
    if (GETS[command]) {
      const [style, key, field] = GETS[command];
      return style === "echo" ? `${command}${state[key]};` : `${field}:${state[key]}`;
    }
    const noteGet = /^AT\+GETMULTID:SD([1-7]):$/.exec(command);
    if (noteGet) return `${command}${state.noteSlots[noteGet[1] - 1]};`;
    const noteSet = /^AT\+SETMULTID:SD([1-7]):(.*)$/s.exec(command);
    if (noteSet) {
      state.noteSlots[noteSet[1] - 1] = noteSet[2];
      return SET_OK;
    }
    const clock = /^AT\+SETTIMEZONE:(\d{14})TZ:(-?)(\d{2})(\d{2})$/.exec(command);
    if (clock) {
      const [, wall, sign, hours, minutes] = clock;
      state.offsetMinutes = (sign ? -1 : 1) * (Number(hours) * MINUTES_PER_HOUR + Number(minutes));
      const field = (start, length) => Number(wall.slice(start, start + length));
      const wallMs = Date.UTC(field(0, 4), field(4, 2) - 1, field(6, 2), field(8, 2), field(10, 2), field(12, 2));
      state.clockSetUtcMs = wallMs - state.offsetMinutes * MS_PER_MINUTE;
      state.clockSetAtMs = Date.now();
      return SET_OK;
    }
    for (const [prefix, [key, silent]] of Object.entries(SETS)) {
      if (command.startsWith(prefix)) {
        state[key] = command.slice(prefix.length);
        return silent ? "" : SET_OK;
      }
    }
    return "";
  }

  // Our reply, with another program's mixed in while crosstalk or swapped
  // is pending.
  function reply(command) {
    const ours = respond(command);
    if (state.swapped > 0) {
      state.swapped--;
      return FOREIGN_REPLY;
    }
    if (state.crosstalk > 0) {
      state.crosstalk--;
      return ours + FOREIGN_REPLY;
    }
    return ours;
  }

  class MockDevice extends EventTarget {
    vendorId = 0x28e9;
    productId = 0x0277;
    productName = "GD32 Composite HID MSC (mock)";
    opened = false;
    collections = [
      {
        outputReports: [{ reportId: OUT_REPORT_ID, items: [{ reportSize: BITS_PER_BYTE, reportCount: OUT_DATA_BYTES }] }],
        inputReports: [{ reportId: IN_REPORT_ID, items: [{ reportSize: BITS_PER_BYTE, reportCount: IN_DATA_BYTES }] }],
      },
    ];

    async open() {
      this.opened = true;
    }

    async close() {
      this.opened = false;
    }

    async sendReport(reportId, data) {
      if (!this.opened) throw new DOMException("device not opened", "InvalidStateError");
      if (reportId !== OUT_REPORT_ID || data.byteLength !== OUT_DATA_BYTES) {
        throw new Error(`bad report ${reportId} of ${data.byteLength} bytes`);
      }
      const bytes = new Uint8Array(data.buffer ?? data);
      const end = bytes.indexOf(0);
      const command = latin1(bytes.subarray(0, end < 0 ? bytes.length : end));
      const text = reply(command);
      log.push([command, text]);
      const out = bytesOf(text);
      for (let i = 0; i < out.length; i += IN_DATA_BYTES) {
        const chunk = new Uint8Array(IN_DATA_BYTES);
        chunk.set(out.subarray(i, i + IN_DATA_BYTES));
        setTimeout(
          () => {
            const event = Object.assign(new Event("inputreport"), {
              reportId: IN_REPORT_ID,
              device: this,
              data: new DataView(chunk.buffer),
            });
            this.dispatchEvent(event);
          },
          REPORT_DELAY_MS * (i / IN_DATA_BYTES + 1),
        );
      }
    }
  }

  const device = new MockDevice();

  class MockHid extends EventTarget {
    granted = false;

    async getDevices() {
      return this.granted ? [device] : [];
    }

    async requestDevice() {
      this.granted = true;
      return [device];
    }

    unplug() {
      this.dispatchEvent(Object.assign(new Event("disconnect"), { device }));
    }

    plug() {
      this.dispatchEvent(Object.assign(new Event("connect"), { device }));
    }
  }

  Object.assign(window, { mockHid: new MockHid(), mockDevice: device, mockState: state, mockLog: log });
  Object.defineProperty(navigator, "hid", { value: window.mockHid, configurable: true });
})();
