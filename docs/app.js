// Page logic: connect over WebHID, show and stage settings, write them.

import {
  DEVICE_FILTERS,
  SETTINGS,
  Logger,
  applyChanges,
  checkLimits,
  gbLength,
  isClock,
  isNote,
  isTemp,
  isText,
  readSettings,
} from "./frigga.js";

const CLOCK_TICK_MS = 1000;
const UNIT_FAHRENHEIT = 1;
const BUTTON_IDS = ["connect", "sync-clock", "reload", "write"];

const $ = (id) => document.getElementById(id);

// Everything the page knows about the connected logger.
const ui = {
  logger: null, // Logger, or null when nothing is connected
  state: {}, // setting name -> raw value read from the logger (null: unsupported)
  staged: {}, // setting name -> raw value waiting to be written
  errors: {}, // setting name -> parse error for the text in its field
  rows: {}, // setting name -> {row, field, message, counter} DOM nodes
  displayUnit: "C", // unit for temperature fields: "C" or "F"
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

function setBusy(busy) {
  ui.busy = busy;
  for (const id of BUTTON_IDS) $(id).disabled = busy;
  for (const { field } of Object.values(ui.rows)) field.disabled = busy;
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

// State as it will be after writing; the clock keeps its read value.
function stagedView() {
  const view = { ...ui.state };
  for (const [name, raw] of Object.entries(ui.staged)) if (name !== clockSetting.name) view[name] = raw;
  return view;
}

function editText(s, raw) {
  return isTemp(s) ? s.editText(raw, ui.displayUnit) : s.editText(raw, ui.state);
}

// --------------------------------------------------------------------------
// Rendering
// --------------------------------------------------------------------------

function renderInfo() {
  const shown = SETTINGS.filter((s) => (!s.writable || isClock(s)) && ui.state[s.name] != null);
  $("info").replaceChildren(
    ...shown.flatMap((s) => [
      el("dt", { textContent: s.label }),
      el("dd", { textContent: s.format(ui.state[s.name], ui.state), id: `info-${s.name}` }),
    ]),
  );
}

function tickClock() {
  const node = $(`info-${clockSetting.name}`);
  const raw = ui.state[clockSetting.name];
  if (node && raw) node.textContent = clockSetting.format(raw, ui.state);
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

function renderSettings() {
  ui.rows = {};
  const rows = writableSettings().map((s) => {
    const id = `field-${s.name}`;
    const field = Object.assign(fieldFor(s), { id });
    const counter = isText(s) ? el("span", { className: "counter" }) : null;
    const message = el("span", { className: "message" });
    const revert = el("button", { type: "button", className: "revert", textContent: "Revert" });
    const hint = el("span", { className: "hint", textContent: s.hint });
    if (counter) hint.append(" ", counter);
    const row = el("div", { className: "row" }, [
      el("label", { htmlFor: id, textContent: s.label }),
      field,
      revert,
      hint,
      message,
    ]);
    ui.rows[s.name] = { row, field, message, counter };
    field.addEventListener(s.choices ? "change" : "input", () => onEdit(s));
    revert.addEventListener("click", () => revertSetting(s));
    fillField(s);
    return row;
  });
  $("settings").replaceChildren(...rows);
}

function fillField(s) {
  const raw = currentOrStaged(s.name);
  ui.rows[s.name].field.value = s.choices ? String(raw) : editText(s, raw);
  delete ui.errors[s.name];
  refreshRow(s);
}

function refreshRow(s) {
  const { row, field, message, counter } = ui.rows[s.name];
  const staged = s.name in ui.staged;
  const error = ui.errors[s.name];
  row.classList.toggle("staged", staged);
  row.classList.toggle("invalid", Boolean(error));
  if (error) message.textContent = error;
  else if (staged) message.textContent = `will write: ${s.formatStaged(ui.staged[s.name], stagedView())}`;
  else message.textContent = "";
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
  for (const input of document.querySelectorAll('input[name="display-unit"]')) {
    input.checked = input.value === ui.displayUnit;
  }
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

function onEdit(s) {
  const text = ui.rows[s.name].field.value;
  try {
    const raw = isTemp(s) ? s.parse(text, ui.displayUnit) : s.parse(text);
    delete ui.errors[s.name];
    stage(s, raw);
  } catch (err) {
    ui.errors[s.name] = err.message;
    delete ui.staged[s.name];
  }
  refreshRow(s);
  // Staged temperature messages are shown in the logger's display unit.
  if (s.name === "unit") for (const t of writableSettings().filter(isTemp)) refreshRow(t);
  updateWriteButton();
}

function revertSetting(s) {
  delete ui.staged[s.name];
  if (isClock(s)) ui.clockSync = false;
  fillField(s);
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

function setDisplayUnit(unit) {
  ui.displayUnit = unit;
  for (const s of writableSettings().filter(isTemp)) {
    if (!ui.errors[s.name]) ui.rows[s.name].field.value = editText(s, currentOrStaged(s.name));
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
    Object.assign(ui, { state, staged: {}, errors: {}, clockSync: false });
    ui.displayUnit = state.unit === UNIT_FAHRENHEIT ? "F" : "C";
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
  } catch (err) {
    setStatus(`Could not open the logger: ${err.message}  Another program may be using it, or the OS may not allow access.`, true);
    return;
  }
  await load();
}

function detach() {
  Object.assign(ui, { logger: null, state: {}, staged: {}, errors: {}, rows: {} });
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
  if (ui.logger && ui.logger.device !== devices[0]) {
    await ui.logger.close().catch(() => {});
    detach();
  }
  await attach(devices[0]);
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
  const after = stagedView();
  const problem = checkLimits(after);
  if (problem) {
    setStatus(problem, true);
    return;
  }
  const lines = SETTINGS.filter((s) => s.name in ui.staged).map(
    (s) => `${s.label}: ${s.format(ui.state[s.name], ui.state)} -> ${s.formatStaged(ui.staged[s.name], after)}`,
  );
  if (!(await ask("Write these changes to the logger?", lines, "Write"))) return;

  setBusy(true);
  let results;
  try {
    results = await applyChanges(ui.logger, ui.staged, ui.state, (s) => setStatus(`Writing ${s.label.toLowerCase()}...`));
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
  $("connect").addEventListener("click", connect);
  $("reload").addEventListener("click", reload);
  $("write").addEventListener("click", write);
  $("sync-clock").addEventListener("click", syncClock);
  for (const input of document.querySelectorAll('input[name="display-unit"]')) {
    input.addEventListener("change", () => setDisplayUnit(input.value));
  }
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
