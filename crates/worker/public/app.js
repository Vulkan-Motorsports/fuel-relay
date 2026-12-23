"use strict";

// Connections cost requests, so only stay connected while someone is looking.
const GRACE_MS = 30_000;
// Moving the cursor in and out, or editing teams, must not cause a burst of connections.
const CONNECT_GAP_MS = 10_000;
const RETRY_MAX_MS = 5 * 60_000;
const STALE_MS = 6 * 60_000;
// These four match crates/core/src/protocol.rs.
const TEAM_SLOTS = 8;
const CLOSE_REPLACED = 4001;
const CLOSE_FULL = 4002;
const CLOSE_UNKNOWN = 4003;

// The hub looks at no more than this many.
const MAX_KEYS = 16;
const isKey = (text) => /^[0-9a-f]{48}$/.test(text);

const LITRES_PER_GALLON = 3.785411784;

const $ = (id) => document.getElementById(id);
const cars = new Map();
const teams = new Map();
// Each team keeps its elements, so buttons don't vanish under the cursor or lose focus.
const sections = new Map();
let keys = JSON.parse(localStorage.getItem("keys") ?? "[]").filter(isKey);
let name = localStorage.getItem("name") ?? "";
let unit = localStorage.getItem("unit") ?? (navigator.language === "en-US" ? "gal" : "L");
let full = [];
let socket = null;
let lastConnect = Number(sessionStorage.getItem("lastConnect") ?? 0);
let clockOffset = 0;
let hovering = false;
let graceTimer = null;
let retryTimer = null;
let retryDelay = CONNECT_GAP_MS;
// Set when reconnecting by itself would be wrong. Cleared by the Resume button.
let stopped = "";

// A link can carry keys after the #, which browsers never send to the server. The app's own link
// also carries the driver's name.
function takeKeysFromLink() {
  const parts = location.hash.slice(1).split(",");
  const found = parts.filter(isKey);
  if (!found.length) return;
  const hex = parts.find((part) => /^name\.([0-9a-f]{2})+$/.test(part))?.slice(5);
  // Never over a name someone already has, because anyone can make a link.
  if (hex && !name) {
    const bytes = Uint8Array.from(hex.match(/../g), (pair) => parseInt(pair, 16));
    name = [...new TextDecoder().decode(bytes)].slice(0, 24).join("");
    $("name").value = name;
  }
  history.replaceState(null, "", location.pathname);
  save(name, [...keys, ...found]);
}

function save(nextName, nextKeys) {
  name = nextName.trim();
  keys = [...new Set(nextKeys)].slice(-MAX_KEYS);
  localStorage.setItem("name", name);
  localStorage.setItem("keys", JSON.stringify(keys));
  cars.clear();
  teams.clear();
  full = [];
  restart();
}

function restart() {
  disconnect();
  stopped = "";
  retryDelay = CONNECT_GAP_MS;
  update();
}

const isLooking = () => document.visibilityState === "visible" && (document.hasFocus() || hovering);

function update() {
  if (isLooking()) {
    clearTimeout(graceTimer);
    graceTimer = null;
    if (!socket && !retryTimer && !stopped && keys.length && name) connectSoon();
  } else if (socket && !graceTimer) {
    graceTimer = setTimeout(() => {
      graceTimer = null;
      disconnect();
      render();
    }, GRACE_MS);
  }
  render();
}

function connectSoon() {
  const wait = lastConnect + CONNECT_GAP_MS - Date.now();
  if (wait > 0 && wait <= CONNECT_GAP_MS) retryIn(wait);
  else connect();
}

function retryIn(delay) {
  retryTimer = setTimeout(() => {
    retryTimer = null;
    update();
  }, delay);
}

function connect() {
  lastConnect = Date.now();
  sessionStorage.setItem("lastConnect", lastConnect);
  const hex = [...new TextEncoder().encode(name)].map((byte) => byte.toString(16).padStart(2, "0")).join("");
  const scheme = location.protocol === "https:" ? "wss:" : "ws:";
  const ws = new WebSocket(`${scheme}//${location.host}/ws/watch`, ["fuel-relay", `name.${hex}`, ...keys]);
  socket = ws;
  ws.onmessage = (event) => {
    if (socket !== ws) return;
    const packet = JSON.parse(event.data);
    retryDelay = CONNECT_GAP_MS;
    clockOffset = packet.now - Date.now();
    if (packet.full.length) full = packet.full;
    for (const car of packet.cars) cars.set(`${car.team}/${car.car}`, car);
    for (const team of packet.teams) teams.set(team.team, team);
    render();
  };
  ws.onclose = (event) => {
    if (socket !== ws) return;
    socket = null;
    if (event.code === CLOSE_REPLACED) stopped = `${name} connected somewhere else`;
    else if (event.code === CLOSE_FULL) stopped = `All ${TEAM_SLOTS} slots are taken`;
    else if (event.code === CLOSE_UNKNOWN) stopped = "This link doesn't work any more. Open the page from the app again";
    else {
      retryIn(retryDelay);
      retryDelay = Math.min(retryDelay * 2, RETRY_MAX_MS);
    }
    render();
  };
}

function disconnect() {
  clearTimeout(retryTimer);
  retryTimer = null;
  const ws = socket;
  socket = null;
  ws?.close();
}

function element(tag, className, text) {
  const node = document.createElement(tag);
  node.className = className;
  node.textContent = text;
  return node;
}

const number = (value, digits) => (value == null ? "–" : value.toFixed(digits));

// iRacing and the relay always use litres.
const inUnit = (litres) => (litres == null || unit === "L" ? litres : litres / LITRES_PER_GALLON);

function age(ms) {
  const seconds = Math.max(0, Math.round(ms / 1000));
  if (seconds < 60) return `${seconds} s ago`;
  const minutes = Math.floor(seconds / 60);
  return minutes < 60 ? `${minutes} min ago` : `${Math.floor(minutes / 60)} h ago`;
}

function finish(car) {
  if (car.fuel_to_add == null) return "Finish: not known yet";
  const laps = `Finish: ${number(car.laps_to_go, 1)} laps to go`;
  if (car.fuel_to_add === 0) return `${laps}, no more fuel needed`;
  const stops = car.stops == null ? "" : car.stops === 1 ? ", 1 stop" : `, ${car.stops} stops`;
  // Rounded up, because rounding down could leave the car short.
  return `${laps}, add ${number(Math.ceil(inUnit(car.fuel_to_add) * 10) / 10, 1)} ${unit}${stops}`;
}

function carCard(car) {
  const old = Date.now() + clockOffset - car.updated_at;
  const node = element("article", "", "");
  node.classList.toggle("low", car.laps_left != null && car.laps_left <= 5);
  node.classList.toggle("stale", !car.connected || old > STALE_MS);
  const laps = element("p", "laps", number(car.laps_left, 1));
  laps.append(element("small", "", " laps left"));
  const where = !car.connected ? "Not updating" : car.on_pit_road ? "On pit road" : `Lap ${car.lap}`;
  node.append(
    element("h3", "", `${car.team_name} · ${car.driver}`),
    element("p", "detail", `${where}, ${age(old)}`),
    laps,
    element("p", "", `Fuel ${number(inUnit(car.fuel), 1)} ${unit}`),
    element("p", "finish", finish(car)),
    averages(car),
  );
  return node;
}

function averages(car) {
  const list = element("dl", "averages", "");
  list.setAttribute("aria-label", `Fuel per lap in ${unit}`);
  for (const [label, value] of [
    ["Last lap", car.last_lap],
    ["3 laps", car.short_average],
    ["5 laps", car.middle_average],
    ["10 laps", car.long_average],
  ]) {
    const item = element("div", "", "");
    item.append(element("dt", "", label), element("dd", "", number(inUnit(value), 2)));
    list.append(item);
  }
  return list;
}

function newSection() {
  const node = element("section", "", "");
  const parts = {
    title: element("h2", "", ""),
    drivers: element("div", "drivers", ""),
    hint: element("p", "hint", ""),
    cars: element("div", "cars", ""),
    slots: element("ul", "slots", ""),
  };
  parts.drivers.setAttribute("role", "group");
  parts.hint.setAttribute("role", "status");
  node.append(...Object.values(parts));
  return { node, parts, shown: "" };
}

function pick(team, driver) {
  if (socket?.readyState === WebSocket.OPEN) socket.send(JSON.stringify({ team, driver }));
}

// Two apps can use one name: a second PC, or someone posing as a teammate. The app shows its number.
function label(team, driver) {
  const same = team.drivers.filter((other) => other.name.toLowerCase() === driver.name.toLowerCase());
  return same.length > 1 ? `${driver.name} #${String(driver.id % 1000).padStart(3, "0")}` : driver.name;
}

function driverButton(team, driver) {
  const button = element("button", "", label(team, driver));
  button.type = "button";
  button.setAttribute("aria-pressed", String(driver.id === team.picked));
  if (driver.in_car) button.append(element("small", "", " in the car"));
  button.addEventListener("click", () => { if (driver.id !== team.picked) pick(team.team, driver.id); });
  return button;
}

function hint(team) {
  const picked = team.drivers.find((driver) => driver.id === team.picked);
  const inCar = team.drivers.find((driver) => driver.in_car);
  const twin = team.drivers.find((driver) => label(team, driver) !== driver.name);
  if (twin) return `Two apps are connected as ${twin.name}. The number in each app's window shows which is which`;
  if (!team.drivers.length) return "Offline. Nobody in this team has the app connected";
  if (picked?.in_car) return "";
  if (inCar) return `${inCar.name} is in the car. Pick them to see their fuel`;
  if (picked) return `${picked.name} isn't in the car yet`;
  return team.picked == null ? "Nobody is in the car yet" : "The picked driver's app is offline. Pick someone else";
}

function updateSection(section, id, open) {
  const { parts } = section;
  const team = teams.get(id);
  const signature = JSON.stringify([team, open]);
  if (section.shown !== signature) {
    section.shown = signature;
    parts.title.textContent = team.team_name;
    parts.drivers.setAttribute("aria-label", `Current driver for ${team.team_name}`);
    const focused = [...parts.drivers.children].indexOf(document.activeElement);
    const buttons = team.drivers.map((driver) => driverButton(team, driver));
    for (const button of buttons) button.disabled = !open;
    parts.drivers.replaceChildren(...buttons);
    buttons[focused]?.focus();
    parts.hint.textContent = open ? hint(team) : "";
    parts.slots.setAttribute("aria-label", `Watching ${team.team_name}`);
    parts.slots.hidden = !open;
    parts.slots.replaceChildren(...Array.from({ length: TEAM_SLOTS }, (_, slot) =>
      team.watching[slot] ? element("li", "", team.watching[slot]) : element("li", "free", "Free")));
  }
  // A car has separate data for practice, qualifying and race. Show only the newest.
  const newest = new Map();
  for (const car of cars.values()) {
    if (car.team !== id) continue;
    const event = car.car.slice(0, car.car.lastIndexOf("-"));
    if (!(newest.get(event)?.updated_at > car.updated_at)) newest.set(event, car);
  }
  const teamCars = [...newest.values()].sort((a, b) => b.updated_at - a.updated_at);
  parts.cars.replaceChildren(...teamCars.map(carCard));
}

function render() {
  const open = socket?.readyState === WebSocket.OPEN;
  document.body.classList.toggle("paused", !open);
  const status = !keys.length ? "Press Enter in the Fuel Relay app to open your team here"
    : !name ? "Enter your name to start"
    : stopped ? stopped
    : open ? (full.length ? `Connected. No free slot in ${full.join(", ")}` : "Connected")
    : !isLooking() ? "Paused. Click or point here to resume"
    : retryTimer ? "Waiting to connect"
    : "Connecting";
  // Only touch the text when it changes, or screen readers repeat it every second.
  if ($("status").textContent !== status) $("status").textContent = status;
  $("resume").hidden = !stopped;

  const ids = [...teams.values()].sort((a, b) => a.team_name.localeCompare(b.team_name)).map((team) => team.team);
  for (const id of sections.keys()) if (!teams.has(id)) sections.delete(id);
  for (const id of ids) {
    if (!sections.has(id)) sections.set(id, newSection());
    updateSection(sections.get(id), id, open);
  }
  const nodes = ids.map((id) => sections.get(id).node);
  const current = [...$("teams").children];
  if (nodes.length !== current.length || nodes.some((node, i) => node !== current[i])) $("teams").replaceChildren(...nodes);
}

// Accepts a whole link or just its key.
const keyFromLink = (text) => text.split(/[#,\s]/).find(isKey);

$("name").value = name;
$("unit").value = unit;
$("unit").addEventListener("change", (event) => {
  unit = event.target.value;
  localStorage.setItem("unit", unit);
  render();
});
$("settings").addEventListener("submit", (event) => {
  event.preventDefault();
  const key = keyFromLink($("key").value);
  save($("name").value, key ? [...keys, key] : keys);
  $("key").value = "";
});
$("forget").addEventListener("click", () => save(name, []));
$("resume").addEventListener("click", restart);
document.documentElement.addEventListener("pointerenter", () => { hovering = true; update(); });
document.documentElement.addEventListener("pointerleave", () => { hovering = false; update(); });
document.addEventListener("visibilitychange", update);
addEventListener("focus", update);
addEventListener("blur", update);
addEventListener("hashchange", takeKeysFromLink);
setInterval(() => { if (document.visibilityState === "visible") render(); }, 1000);

// Without TLS anyone on the network could read the key. Local testing is fine.
if (location.protocol === "http:" && !["localhost", "127.0.0.1"].includes(location.hostname)) {
  location.protocol = "https:";
} else {
  takeKeysFromLink();
  update();
}
