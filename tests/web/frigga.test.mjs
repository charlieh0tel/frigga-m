// Tests for docs/frigga.js against the mock logger.  Run from the repo
// root: node --test tests/web/*.test.mjs

import { readFileSync } from "node:fs";
import assert from "node:assert/strict";
import { before, describe, test } from "node:test";

globalThis.window = globalThis;
// Node before 21 has no navigator.
globalThis.navigator ??= {};
(0, eval)(readFileSync(new URL("./mock-hid.js", import.meta.url), "utf8"));
const { mockLog, mockState } = window;

const F = await import(new URL("../../docs/frigga.js", import.meta.url));
const G = await import(new URL("../../docs/gb2312.js", import.meta.url));
const B = F.BY_NAME;

const SERIAL = "M5010282";
const FOREIGN = "AT+GETHIGHT2:0;";

describe("gb2312", () => {
  test("round trips sample text", () => {
    const sample = "Ship 12\uff08\u51b7\u94fe\uff09\u6e29\u5ea6\u8bb0\u5f55\u4eea abc";
    assert.equal(G.decodeGb2312(G.encodeGb2312(sample)), sample);
  });

  test("encodes every hanzi as the platform's GBK decoder does", () => {
    const decoder = new TextDecoder("gbk");
    let count = 0;
    for (let lead = 0xb0; lead <= 0xf7; lead++) {
      for (let trail = 0xa1; trail <= 0xfe; trail++) {
        const ch = decoder.decode(Uint8Array.of(lead, trail));
        const code = ch.codePointAt(0);
        if (ch.length !== 1 || ch === "\ufffd" || (code >= 0xe000 && code <= 0xf8ff)) continue;
        assert.deepEqual([...G.encodeGb2312(ch)], [lead, trail]);
        count++;
      }
    }
    assert.ok(count > 6700, `hanzi count ${count}`);
  });

  test("rejects characters outside GB2312", () => {
    assert.throws(() => G.encodeGb2312("emoji \u{1f600}"), G.Gb2312Error);
    assert.throws(() => G.encodeGb2312("\u20ac"), G.Gb2312Error);
  });
});

describe("values", () => {
  test("durations", () => {
    assert.equal(F.parseDuration("600"), 600);
    assert.equal(F.parseDuration("1h30m"), 5400);
    assert.equal(F.parseDuration("2d"), 172800);
    assert.throws(() => F.parseDuration("10x"));
    assert.equal(F.formatDuration(5400), "1h30m");
    assert.equal(F.formatDuration(0), "0s");
  });

  test("temperatures", () => {
    assert.equal(F.parseTemp("8"), 80);
    assert.equal(F.parseTemp("-18.5"), -185);
    assert.equal(F.parseTemp("46.4F"), 80);
    assert.equal(F.parseTemp("46.4", "F"), 80);
    assert.equal(F.parseTemp("8c", "F"), 80);
    assert.equal(F.parseTemp("0.25"), 2);
    assert.equal(F.parseTemp("0.35"), 4);
    assert.equal(F.degrees(80, F.FAHRENHEIT).toFixed(1), "46.4");
    assert.equal(F.degrees(-185, F.CELSIUS), -18.5);
  });

  test("offsets", () => {
    assert.equal(F.parseOffset("+08:00"), 480);
    assert.equal(F.parseOffset("-0930"), -570);
    assert.equal(F.parseOffset("utc"), 0);
    assert.throws(() => F.parseOffset("+15:00"));
    assert.equal(F.formatOffset(-570), "UTC-09:30");
  });

  test("settings parse", () => {
    assert.equal(F.cleanText("a(b)\nAT+GETc"), "a\uff08b\uff09c");
    assert.throws(() => B["display-time"].parse("4"), /must be 5 to 60 s$/);
    assert.equal(B["pdf-language"].parse("English"), 1);
    assert.throws(() => B["shipment-id"].parse("x".repeat(41)));
    assert.equal(B["shipment-note"].split("x".repeat(80)).map((c) => c.length).join(), "39,39,2");
    assert.equal(B["shipment-note"].split("\u6e29".repeat(30)).map((c) => c.length).join(), "19,11");
    assert.throws(() => B["shipment-note"].parse("x".repeat(274)));
  });
});

describe("alarms", () => {
  const alarm = B.alarm;
  const humidity = B["humidity-alarm"];

  test("old pair names are gone", () => {
    for (const name of ["high-temp", "low-temp", "high-temp2", "low-temp3", "high-humidity", "low-humidity"]) {
      assert.equal(B[name], undefined);
    }
  });

  test("parse off or a range", () => {
    assert.deepEqual(alarm.parse(" Off "), F.ALARM_OFF);
    assert.deepEqual(alarm.parse("0.6..5.0"), { low: 6, high: 50 });
    assert.deepEqual(alarm.parse("2 .. 8"), { low: 20, high: 80 });
    assert.deepEqual(alarm.parse("35.6F..46.4F"), { low: 20, high: 80 });
    assert.deepEqual(alarm.parse("35.6..46.4", F.FAHRENHEIT), { low: 20, high: 80 });
    assert.deepEqual(alarm.parse("2C..46.4", F.FAHRENHEIT), { low: 20, high: 80 });
    assert.deepEqual(alarm.parse("-25..-18"), { low: -250, high: -180 });
    assert.deepEqual(humidity.parse("20..80"), { low: 20, high: 80 });
  });

  test("errors match the CLI", () => {
    assert.throws(() => alarm.parse("5"), /^RangeError: expected off or LOW\.\.HIGH$/);
    assert.throws(() => alarm.parse("8..2"), /^RangeError: low limit must be below high limit$/);
    assert.throws(() => alarm.parse("2..2"), /low limit must be below high limit/);
    assert.throws(() => alarm.parse("-41..0"), /^RangeError: limits must be -40 C to 80 C$/);
    assert.throws(() => alarm.parse("0..177", F.FAHRENHEIT), /^RangeError: limits must be -40 F to 176 F$/);
    assert.throws(() => humidity.parse("0..101"), /^RangeError: limits must be 0 to 100 %RH$/);
    assert.throws(() => humidity.parse("2.5..80"), /^RangeError: expected whole numbers$/);
    assert.throws(() => B.interval.parse("off"));
  });

  test("shown and edited in the chosen unit", () => {
    const raw = { low: 6, high: 50 };
    assert.equal(alarm.format(raw, F.CELSIUS), "0.6 .. 5.0 C");
    assert.equal(alarm.format(raw, F.FAHRENHEIT), "33.1 .. 41.0 F");
    assert.equal(alarm.editText(raw, F.CELSIUS), "0.6..5.0");
    assert.equal(alarm.format(F.ALARM_OFF, F.CELSIUS), "off");
    assert.equal(alarm.editText(F.ALARM_OFF, F.FAHRENHEIT), "off");
    assert.equal(humidity.format({ low: 20, high: 80 }, F.FAHRENHEIT), "20 .. 80 %RH");
    assert.ok(F.isAlarmOff({ low: 0, high: 0 }));
    assert.ok(!F.isAlarmOff({ low: -10, high: 0 }));
  });

  test("hints match the CLI", () => {
    assert.equal(alarm.hint, "off, or LOW..HIGH; a bare number is in the chosen unit, e.g. 2..8, 35.6F..46.4F, -25..-18");
    assert.equal(humidity.hint, "off, or LOW..HIGH %RH within 0 to 100, e.g. 20..80");
  });
});

describe("logger", () => {
  let dev;
  let state;

  before(async () => {
    const [device] = await navigator.hid.requestDevice({ filters: F.DEVICE_FILTERS });
    dev = await F.Logger.open(device);
    state = await F.readSettings(dev);
  });

  test("reads settings", () => {
    assert.equal(dev.outBytes, 61);
    assert.equal(state.model, "M2D#V1#1");
    assert.equal(state.serial, SERIAL);
    assert.equal(state.interval, 600);
    assert.equal(state["humidity-alarm"], null);
    assert.ok(!mockLog.some(([command]) => command.includes("HUMI")));
    assert.equal(state.timezone.offset, -480);
    assert.ok(Math.abs(B.timezone.constructor.drift(state.timezone)) < 2);
    assert.deepEqual(state.alarm, { low: 6, high: 50 });
    assert.equal(B.alarm.format(state.alarm, F.CELSIUS), "0.6 .. 5.0 C");
    assert.equal(B.alarm2.format(state.alarm2, F.CELSIUS), "off");
  });

  test("writes and reads back", async () => {
    const note = B["shipment-note"].parse(
      "Cold chain\uff08\u51b7\u94fe\uff09shipment from Oakland to Reno, keep 2-8 C, handle with care please",
    );
    const changes = {
      interval: 300,
      "start-delay": 0,
      alarm: { low: 20, high: 80 },
      "shipment-id": "PO-1234 \u51b7\u94fe",
      "shipment-note": note,
      timezone: 330,
      "button-stop": 1,
    };
    const start = mockLog.length;
    const results = await F.applyChanges(dev, changes, state);
    assert.deepEqual(results.filter((r) => !r.ok), []);
    const alarmCommands = mockLog
      .slice(start)
      .map(([command]) => command)
      .filter((command) => /TEMP:/.test(command));
    assert.deepEqual(alarmCommands, ["AT+SETLOWTEMP:20", "AT+SETHIGHTEMP:80", "AT+GETLOWTEMP:", "AT+GETHIGHTEMP:"]);
    assert.equal(results.length, Object.keys(changes).length);
    const again = await F.readSettings(dev);
    assert.equal(again["shipment-note"], note);
    assert.equal(again.timezone.offset, 330);
  });

  test("an alarm written off writes both limits 0", async () => {
    const results = await F.applyChanges(dev, { alarm: B.alarm.parse("off") }, state);
    assert.deepEqual(
      results.map((r) => [r.setting.name, r.ok, r.message]),
      [["alarm", true, "off"]],
    );
    assert.equal(mockState.high, "0");
    assert.equal(mockState.low, "0");
  });

  test("results show temperatures in the chosen unit", async () => {
    const changes = { alarm2: B.alarm2.parse("35.6..46.4", F.FAHRENHEIT) };
    const results = await F.applyChanges(dev, changes, state, F.FAHRENHEIT);
    assert.deepEqual(
      results.map((r) => [r.ok, r.message]),
      [[true, "35.6 .. 46.4 F"]],
    );
    assert.deepEqual([mockState.low2, mockState.high2], ["20", "80"]);
  });


  test("unsupported commands and failed sets", async () => {
    assert.equal(await dev.command("AT+GETHIGHHUMI:"), "");
    assert.equal(await dev.query("AT+GETHIGHHUMI:"), null);
    await assert.rejects(dev.send("AT+SETBOGUS:1"));
  });

  test("concurrent commands do not mix replies", async () => {
    const replies = await Promise.all([
      dev.query("AT+GETSN:"),
      dev.query("AT+GETMULTID:UNIT:"),
      dev.query("AT+GETTEMPPERIOD:"),
    ]);
    assert.deepEqual(replies, [SERIAL, "1", "300"]);
  });
});

describe("crosstalk", () => {
  let dev;

  before(async () => {
    const [device] = await navigator.hid.getDevices();
    dev = await F.Logger.open(device);
  });

  const sent = async (run) => {
    const start = mockLog.length;
    const result = await run();
    return { result, count: mockLog.length - start };
  };

  test("a query resends until the reply is clean", async () => {
    mockState.crosstalk = 2;
    const { result, count } = await sent(() => dev.query("AT+GETSN:"));
    assert.equal(result, SERIAL);
    assert.equal(count, 3);
  });

  test("a query answered with another command's echo resends", async () => {
    mockState.swapped = 1;
    const { result, count } = await sent(() => dev.query("AT+GETLOWT3:"));
    assert.equal(result, "0");
    assert.equal(count, 2);
    mockState.swapped = 3;
    await assert.rejects(dev.query("AT+GETHIGHHUMI:"), /keep mixing/);
  });

  test("a set resends until the reply is clean", async () => {
    mockState.crosstalk = 1;
    const { count } = await sent(() => dev.send("AT+SETLOWT3:0"));
    assert.equal(count, 2);
  });

  test("gives up after 3 tries", async () => {
    mockState.crosstalk = 3;
    await assert.rejects(dev.query("AT+GETSN:"), (err) => {
      assert.ok(err instanceof F.FriggaError);
      assert.equal(
        err.message,
        `replies to AT+GETSN: keep mixing with another program's (last: ${JSON.stringify(`AT+GETSN:${SERIAL};${FOREIGN}`)}); close it`,
      );
      return true;
    });
    mockState.crosstalk = 3;
    await assert.rejects(dev.send("AT+SETLOWT3:0"), /keep mixing/);
  });

  test("the raw command is not checked", async () => {
    mockState.crosstalk = 1;
    assert.equal(await dev.command("AT+GETSN:"), `AT+GETSN:${SERIAL};${FOREIGN}`);
    assert.equal(mockState.crosstalk, 0);
  });
});
