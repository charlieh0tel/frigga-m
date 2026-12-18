// Page logic: connect over WebHID, show and stage settings, write them.

import {
  ALARM_OFF,
  CELSIUS,
  FAHRENHEIT,
  ON_OFF,
  DEVICE_FILTERS,
  SETTINGS,
  Logger,
  applyChanges,
  gbLength,
  isAlarm,
  isAlarmOff,
  isClock,
  isNote,
  isText,
  readSettings,
} from "./frigga.js";

const CLOCK_TICK_MS = 1000;
const BUTTON_IDS = ["connect", "sync-clock", "reload", "write"];
const CONNECT_LABEL = "Connect logger";
const DISCONNECT_LABEL = "Disconnect";
const MISSING_LIMITS = "enter both a low and a high limit";
// Logger display unit setting value meaning Fahrenheit.
const LOGGER_UNIT_FAHRENHEIT = 1;
const DISPLAY_UNIT = "unit";
const DISPLAY_UNIT_HINT = "the logger's screen, and temperatures on this page";

// The page's temperature unit for a logger display unit setting value.
const pageUnit = (raw) => (raw === LOGGER_UNIT_FAHRENHEIT ? FAHRENHEIT : CELSIUS);

// Alarm hints for the page's On checkbox and Low/High boxes, in place of the
// typed "off" / "LOW..HIGH" syntax the hints from frigga.js describe.
const TEMPERATURE_ALARM_HINT = "low below high; a number ending in C or F overrides the display unit";
const HUMIDITY_ALARM_HINT = "whole numbers, low below high";

function hintFor(s) {
  if (isOnOff(s)) return "";
  if (isAlarm(s)) return s.scale.symbol(CELSIUS) === CELSIUS ? TEMPERATURE_ALARM_HINT : HUMIDITY_ALARM_HINT;
  if (s.name === DISPLAY_UNIT) return `${s.hint}; ${DISPLAY_UNIT_HINT}`;
  return s.hint;
}

const $ = (id) => document.getElementById(id);

// Everything the page knows about the connected logger.
const ui = {
  logger: null, // Logger, or null when nothing is connected
  state: {}, // setting name -> raw value read from the logger (null: unsupported)
  staged: {}, // setting name -> raw value waiting to be written
  errors: {}, // setting name -> parse error for the text in its field
  // setting name -> its row: {row, message} DOM nodes, plus {field,
  // counter} for most settings or, for alarms, {on, low, high, symbol}
  // (the "On" checkbox, the limit inputs and their unit) and saved, the
  // [low, high] texts from before "On" was unchecked, or null.
  rows: {},
  tempUnit: CELSIUS, // temperatures are shown in, and bare ones typed in, this unit: the logger's display unit, staged or not
  clockSync: false, // true when the clock should be written even if the zone is unchanged
  busy: false,
};

// --------------------------------------------------------------------------
// Helpers
// --------------------------------------------------------------------------

function el(tag, props = {}, children = []) {
  const node = Object.assign(document.createElement(tag), props);
  node.append(...children);
  return node;
}

const plural = (n, word) => `${n} ${word}${n === 1 ? "" : "s"}`;

function setStatus(text, error = false) {
  $("status").textContent = text;
  $("status").classList.toggle("error", error);
}

// Enables a row's controls unless busy; an alarm's limits only while "On".
function enableRow(entry) {
  if (!entry.on) {
    entry.field.disabled = ui.busy;
    return;
  }
  entry.on.disabled = ui.busy;
  for (const input of [entry.low, entry.high]) input.disabled = ui.busy || !entry.on.checked;
}

function setBusy(busy) {
  ui.busy = busy;
  for (const id of BUTTON_IDS) $(id).disabled = busy;
  for (const entry of Object.values(ui.rows)) enableRow(entry);
  if (!busy) updateWriteButton();
}

function ask(title, lines, okLabel) {
  $("confirm-title").textContent = title;
  $("confirm-lines").replaceChildren(...lines.map((line) => el("li", { textContent: line })));
  $("confirm-ok").textContent = okLabel;
  const dialog = $("confirm");
  dialog.returnValue = "";
  dialog.showModal();
  return new Promise((resolve) => {
    dialog.addEventListener("close", () => resolve(dialog.returnValue === "ok"), { once: true });
  });
}

const clockSetting = SETTINGS.find(isClock);
const writableSettings = () => SETTINGS.filter((s) => s.writable && ui.state[s.name] != null);
const currentOrStaged = (name) => (name in ui.staged ? ui.staged[name] : ui.state[name]);

// --------------------------------------------------------------------------
// Rendering
// --------------------------------------------------------------------------

function renderInfo() {
  const shown = SETTINGS.filter((s) => (!s.writable || isClock(s)) && ui.state[s.name] != null);
  $("info").replaceChildren(
    ...shown.flatMap((s) => [
      el("dt", { textContent: s.label }),
      el("dd", { textContent: s.format(ui.state[s.name], ui.tempUnit), id: `info-${s.name}` }),
    ]),
  );
}

function tickClock() {
  const node = $(`info-${clockSetting.name}`);
  const raw = ui.state[clockSetting.name];
  if (node && raw) node.textContent = clockSetting.format(raw, ui.tempUnit);
}

const isOnOff = (s) => s.choices === ON_OFF;
const ON = ON_OFF.find(([, label]) => label === "on")[0];
const OFF = ON_OFF.find(([, label]) => label === "off")[0];

// An on/off setting's control: an "On" checkbox, as alarms have.
function onOffField(id) {
  const box = el("input", { type: "checkbox", id });
  return [el("div", { className: "controls" }, [el("label", { className: "on" }, [box, " On"])]), box];
}

function fieldFor(s) {
  if (s.choices) {
    return el(
      "select",
      {},
      s.choices.map(([raw, label]) => el("option", { value: String(raw), textContent: label })),
    );
  }
  if (isNote(s)) return el("textarea", { rows: 3 });
  return el("input", { type: "text", spellcheck: false });
}

// An alarm's controls: an "On" checkbox and Low and High inputs.  Returns
// the field to put in the row and its part of the row's entry.
function alarmField(s, id) {
  const limitInput = (which) => el("input", { type: "text", spellcheck: false, className: "limit", id: `${id}-${which}` });
  const on = el("input", { type: "checkbox", id });
  const [low, high] = [limitInput("low"), limitInput("high")];
  const symbol = el("span", { className: "symbol" });
  const field = el("div", { className: "controls" }, [
    el("label", { className: "on" }, [on, " On"]),
    el("label", { htmlFor: low.id, textContent: "Low" }),
    low,
    el("label", { htmlFor: high.id, textContent: "High" }),
    high,
    symbol,
  ]);
  on.addEventListener("change", () => onToggle(s));
  for (const input of [low, high]) input.addEventListener("input", () => onEdit(s));
  return [field, { on, low, high, symbol, saved: null }];
}

function renderSettings() {
  ui.rows = {};
  const rows = writableSettings().map((s) => {
    const id = `field-${s.name}`;
    let field;
    let controls;
    if (isAlarm(s)) {
      [field, controls] = alarmField(s, id);
    } else {
      let input;
      if (isOnOff(s)) [field, input] = onOffField(id);
      else field = input = Object.assign(fieldFor(s), { id });
      controls = { field: input };
      input.addEventListener(s.choices ? "change" : "input", () => onEdit(s));
    }
    const counter = isText(s) ? el("span", { className: "counter" }) : null;
    const message = el("span", { className: "message" });
    const revert = el("button", { type: "button", className: "revert", textContent: "Revert" });
    const hint = el("span", { className: "hint", textContent: hintFor(s) });
    if (counter) hint.append(" ", counter);
    const row = el("div", { className: "row" }, [
      el("label", { htmlFor: id, textContent: s.label }),
      field,
      revert,
      hint,
      message,
    ]);
    ui.rows[s.name] = { row, message, counter, ...controls };
    revert.addEventListener("click", () => revertSetting(s));
    fillField(s);
    return row;
  });
  $("settings").replaceChildren(...rows);
}

// Shows an alarm's current or staged value in the chosen unit.
function fillAlarm(s) {
  const entry = ui.rows[s.name];
  const raw = currentOrStaged(s.name);
  entry.on.checked = !isAlarmOff(raw);
  [entry.low.value, entry.high.value] = entry.on.checked ? s.limitTexts(raw, ui.tempUnit) : ["", ""];
  enableRow(entry);
}

function fillField(s) {
  if (isAlarm(s)) {
    ui.rows[s.name].saved = null;
    fillAlarm(s);
  } else {
    const raw = currentOrStaged(s.name);
    const { field } = ui.rows[s.name];
    if (isOnOff(s)) field.checked = raw === ON;
    else field.value = s.choices ? String(raw) : s.editText(raw, ui.tempUnit);
  }
  delete ui.errors[s.name];
  refreshRow(s);
}

function refreshRow(s) {
  const { row, field, message, counter, symbol } = ui.rows[s.name];
  const staged = s.name in ui.staged;
  const error = ui.errors[s.name];
  row.classList.toggle("staged", staged);
  row.classList.toggle("invalid", Boolean(error));
  if (error) message.textContent = error;
  else if (staged) message.textContent = `will write: ${s.formatStaged(ui.staged[s.name], ui.tempUnit)}`;
  else message.textContent = "";
  if (symbol) symbol.textContent = s.symbol(ui.tempUnit);
  if (counter) {
    try {
      counter.textContent = `(${gbLength(field.value)} bytes)`;
    } catch {
      counter.textContent = "";
    }
  }
}

function updateWriteButton() {
  const count = Object.keys(ui.staged).length;
  $("write").textContent = count ? `Write ${plural(count, "change")}` : "Write";
  $("write").disabled = ui.busy || count === 0;
}

function renderAll() {
  renderInfo();
  renderSettings();
  updateWriteButton();
}

// --------------------------------------------------------------------------
// Editing
// --------------------------------------------------------------------------

function stage(s, raw) {
  const current = ui.state[s.name];
  const unchanged = isClock(s) ? raw === current.offset && !ui.clockSync : s.same(current, raw);
  if (unchanged) delete ui.staged[s.name];
  else ui.staged[s.name] = raw;
}

// The raw value a row's controls stand for; throws if they are invalid.
function typedValue(s) {
  const entry = ui.rows[s.name];
  if (isOnOff(s)) return entry.field.checked ? ON : OFF;
  if (!isAlarm(s)) return s.parse(entry.field.value, ui.tempUnit);
  if (!entry.on.checked) return ALARM_OFF;
  const [low, high] = [entry.low.value, entry.high.value];
  if (!low.trim() || !high.trim()) throw new RangeError(MISSING_LIMITS);
  return s.parseLimits(low, high, ui.tempUnit);
}

function onEdit(s) {
  try {
    stage(s, typedValue(s));
    delete ui.errors[s.name];
  } catch (err) {
    ui.errors[s.name] = err.message;
    delete ui.staged[s.name];
  }
  refreshRow(s);
  followDisplayUnit(s);
  updateWriteButton();
}

// The page shows temperatures in the logger's display unit, staged or not.
function followDisplayUnit(s) {
  if (s.name !== DISPLAY_UNIT) return;
  const unit = pageUnit(currentOrStaged(DISPLAY_UNIT));
  if (unit !== ui.tempUnit) setTempUnit(unit);
}

// Unchecking an alarm's "On" stages off and keeps the limits typed so far;
// checking it again brings them back.
function onToggle(s) {
  const entry = ui.rows[s.name];
  const { low, high } = entry;
  if (entry.on.checked) {
    [low.value, high.value] = entry.saved ?? ["", ""];
    entry.saved = null;
  } else {
    entry.saved = [low.value, high.value];
    low.value = high.value = "";
  }
  enableRow(entry);
  onEdit(s);
}

function revertSetting(s) {
  if (isClock(s)) ui.clockSync = false;
  delete ui.staged[s.name];
  fillField(s);
  followDisplayUnit(s);
  updateWriteButton();
}

function syncClock() {
  if (!ui.rows[clockSetting.name]) return;
  ui.clockSync = true;
  if (!(clockSetting.name in ui.staged)) ui.staged[clockSetting.name] = ui.state[clockSetting.name].offset;
  refreshRow(clockSetting);
  updateWriteButton();
  setStatus("Clock will be set from this computer when you write.");
}

// Shows temperatures in unit, and reads bare typed ones as unit from now on.
function setTempUnit(unit) {
  const before = ui.tempUnit;
  ui.tempUnit = unit;
  for (const s of writableSettings().filter(isAlarm)) {
    const entry = ui.rows[s.name];
    if (entry.saved) {
      try {
        entry.saved = s.limitTexts(s.parseLimits(...entry.saved, before), unit);
      } catch {
        // Kept as typed; checked again when "On" is.
      }
    }
    // Valid limits are converted; invalid ones are checked again in unit.
    if (ui.errors[s.name]) onEdit(s);
    else fillAlarm(s);
    refreshRow(s);
  }
}

// --------------------------------------------------------------------------
// Device
// --------------------------------------------------------------------------

async function load() {
  setBusy(true);
  $("results").replaceChildren();
  try {
    const state = await readSettings(ui.logger, (s) => setStatus(`Reading ${s.label.toLowerCase()}...`));
    if (state.model == null) throw new Error("the device did not answer; is it a Frigga logger?");
    Object.assign(ui, { state, staged: {}, errors: {}, clockSync: false, tempUnit: pageUnit(state.unit) });
    $("device").hidden = false;
    $("intro").hidden = true;
    renderAll();
    setStatus("");
  } catch (err) {
    setStatus(`Could not read the logger: ${err.message}`, true);
  } finally {
    setBusy(false);
  }
}

async function attach(device) {
  if (ui.logger?.device === device) return;
  try {
    ui.logger = await Logger.open(device);
    $("connect").textContent = DISCONNECT_LABEL;
  } catch (err) {
    setStatus(`Could not open the logger: ${err.message}  Another program may be using it, or the OS may not allow access.`, true);
    return;
  }
  await load();
}

function detach() {
  Object.assign(ui, { logger: null, state: {}, staged: {}, errors: {}, rows: {} });
  $("connect").textContent = CONNECT_LABEL;
  $("device").hidden = true;
  $("intro").hidden = false;
  $("results").replaceChildren();
}

async function connect() {
  let devices;
  try {
    devices = await navigator.hid.requestDevice({ filters: DEVICE_FILTERS });
  } catch (err) {
    setStatus(`Could not request a device: ${err.message}`, true);
    return;
  }
  if (devices.length === 0) {
    setStatus("No logger selected.");
    return;
  }
  await attach(devices[0]);
}

async function disconnect() {
  const count = Object.keys(ui.staged).length;
  if (count && !(await ask(`Discard ${plural(count, "unsaved change")} and disconnect?`, [], DISCONNECT_LABEL))) return;
  const { logger } = ui;
  detach();
  await logger.close().catch(() => {});
  setStatus("Disconnected.");
}

async function reload() {
  const count = Object.keys(ui.staged).length;
  if (count && !(await ask(`Discard ${plural(count, "unsaved change")} and reload?`, [], "Reload"))) return;
  await load();
}

async function write() {
  if (Object.keys(ui.errors).length) {
    setStatus("Fix the fields marked in red first.", true);
    return;
  }
  const lines = SETTINGS.filter((s) => s.name in ui.staged).map(
    (s) => `${s.label}: ${s.format(ui.state[s.name], ui.tempUnit)} -> ${s.formatStaged(ui.staged[s.name], ui.tempUnit)}`,
  );
  if (!(await ask("Write these changes to the logger?", lines, "Write"))) return;

  setBusy(true);
  let results;
  try {
    results = await applyChanges(ui.logger, ui.staged, ui.state, ui.tempUnit, (s) =>
      setStatus(`Writing ${s.label.toLowerCase()}...`),
    );
  } catch (err) {
    setStatus(`Write failed: ${err.message}`, true);
    setBusy(false);
    return;
  }
  for (const r of results.filter((r) => r.ok)) {
    delete ui.staged[r.setting.name];
    if (isClock(r.setting)) ui.clockSync = false;
  }
  renderAll();
  setBusy(false);
  $("results").replaceChildren(
    ...results.map((r) =>
      el("li", {
        className: r.ok ? "ok" : "failed",
        textContent: `${r.setting.label}: ${r.ok ? "" : "FAILED: "}${r.message}`,
      }),
    ),
  );
  const failed = results.filter((r) => !r.ok).length;
  if (failed) setStatus(`${failed} of ${plural(results.length, "write")} failed; see below.`, true);
  else setStatus(`Wrote ${plural(results.length, "setting")}; read back and verified.`);
}

// --------------------------------------------------------------------------
// Startup
// --------------------------------------------------------------------------

function unsupportedReason() {
  if (!window.isSecureContext) return "This page must be opened over https (or from localhost) to use WebHID.";
  if (!("hid" in navigator)) {
    return "This browser does not support WebHID.  Use a desktop Chromium browser such as Chrome, Edge or Brave.";
  }
  return null;
}

async function start() {
  const reason = unsupportedReason();
  if (reason) {
    $("unsupported").textContent = reason;
    $("unsupported").hidden = false;
    return;
  }
  $("connect").hidden = false;
  $("connect").addEventListener("click", () => (ui.logger ? disconnect() : connect()));
  $("reload").addEventListener("click", reload);
  $("write").addEventListener("click", write);
  $("sync-clock").addEventListener("click", syncClock);
  $("settings").addEventListener("submit", (event) => event.preventDefault());

  navigator.hid.addEventListener("disconnect", (event) => {
    if (event.device !== ui.logger?.device) return;
    detach();
    setStatus("Logger disconnected.");
  });
  navigator.hid.addEventListener("connect", (event) => {
    if (!ui.logger && !ui.busy) attach(event.device);
  });

  setInterval(tickClock, CLOCK_TICK_MS);
  window.addEventListener("beforeunload", (event) => {
    if (Object.keys(ui.staged).length) event.preventDefault();
  });

  const [granted] = await navigator.hid.getDevices();
  if (granted) await attach(granted);
}

start();
