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

const $ = (id) => document.getElementById(id);
const cars = new Map();
const watchers = new Map();
let keys = JSON.parse(localStorage.getItem("keys") ?? "[]");
let name = localStorage.getItem("name") ?? "";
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

// A link can carry keys after the #, which browsers never send to the server.
function takeKeysFromLink() {
  const found = location.hash.slice(1).split(",").filter((key) => /^[A-Za-z0-9-]+$/.test(key));
  if (!found.length) return;
  history.replaceState(null, "", location.pathname);
  // The link opened last is the one the app gets.
  save(name, [...keys.filter((key) => !found.includes(key)), ...found]);
}

function save(nextName, nextKeys) {
  name = nextName.trim();
  keys = [...new Set(nextKeys)];
  localStorage.setItem("name", name);
  localStorage.setItem("keys", JSON.stringify(keys));
  cars.clear();
  watchers.clear();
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
    for (const team of packet.watchers) watchers.set(team.team, team);
    render();
  };
  ws.onclose = (event) => {
    if (socket !== ws) return;
    socket = null;
    if (event.code === CLOSE_REPLACED) stopped = `${name} connected somewhere else`;
    else if (event.code === CLOSE_FULL) stopped = `All ${TEAM_SLOTS} slots are taken`;
    else if (event.code === CLOSE_UNKNOWN) stopped = "This link doesn't work any more. Ask your team for a new one";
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
  return `${laps}, add ${number(Math.ceil(car.fuel_to_add * 10) / 10, 1)}${stops}`;
}

function carCard(car) {
  const old = Date.now() + clockOffset - car.updated_at;
  const node = element("article", "", "");
  node.classList.toggle("low", car.laps_left != null && car.laps_left <= 5);
  node.classList.toggle("stale", !car.connected || old > STALE_MS);
  const laps = element("p", "laps", number(car.laps_left, 1));
  laps.append(element("small", "", " laps left"));
  const where = !car.connected ? "Not connected" : car.on_pit_road ? "On pit road" : `Lap ${car.lap}`;
  node.append(
    element("h3", "", `${car.team_name} · ${car.driver}`),
    element("p", "detail", `${where}, ${age(old)}`),
    laps,
    element("p", "", `Fuel ${number(car.fuel, 1)}`),
    element("p", "finish", finish(car)),
    averages(car),
  );
  return node;
}

function averages(car) {
  const list = element("dl", "averages", "");
  for (const [label, value] of [
    ["Last lap", car.last_lap],
    ["3 laps", car.short_average],
    ["5 laps", car.middle_average],
    ["10 laps", car.long_average],
  ]) {
    const item = element("div", "", "");
    item.append(element("dt", "", label), element("dd", "", number(value, 2)));
    list.append(item);
  }
  return list;
}

function teamSection(id, teamName, connected) {
  const section = element("section", "", "");
  section.append(element("h2", "", teamName));
  const slots = element("ul", "slots", "");
  const names = connected ? watchers.get(id)?.names ?? [] : [];
  slots.setAttribute("aria-label", `Watching ${teamName}`);
  for (let slot = 0; slot < TEAM_SLOTS; slot++) {
    slots.append(names[slot] ? element("li", "", names[slot]) : element("li", "free", "Free"));
  }
  // A car has separate data for practice, qualifying and race. Show only the newest.
  const newest = new Map();
  for (const car of cars.values()) {
    if (car.team !== id) continue;
    const event = car.car.slice(0, car.car.lastIndexOf("-"));
    if (!(newest.get(event)?.updated_at > car.updated_at)) newest.set(event, car);
  }
  const teamCars = [...newest.values()].sort((a, b) => b.updated_at - a.updated_at);
  const grid = element("div", "cars", "");
  grid.append(...teamCars.map(carCard));
  if (connected) section.append(slots);
  section.append(teamCars.length ? grid : element("p", "detail", "No car on track yet"));
  return section;
}

function render() {
  const open = socket?.readyState === WebSocket.OPEN;
  document.body.classList.toggle("paused", !open);
  const status = !keys.length ? "Open the link your team shared, or create a team below"
    : !name ? "Enter your name to start"
    : stopped ? stopped
    : open ? (full.length ? `Connected. No free slot in ${full.join(", ")}` : "Connected")
    : !isLooking() ? "Paused. Click or point here to resume"
    : retryTimer ? "Waiting to connect"
    : "Connecting";
  // Only touch the text when it changes, or screen readers repeat it every second.
  if ($("status").textContent !== status) $("status").textContent = status;
  $("resume").hidden = !stopped;
  $("app").hidden = !keys.length || !navigator.userAgent.includes("Windows");

  const teams = new Map();
  for (const team of watchers.values()) teams.set(team.team, team.team_name);
  for (const car of cars.values()) teams.set(car.team, car.team_name);
  const sorted = [...teams].sort(([, a], [, b]) => a.localeCompare(b));
  $("teams").replaceChildren(...sorted.map(([id, teamName]) => teamSection(id, teamName, open)));
}

// Accepts a whole link or just its key.
const teamLink = (key) => `${location.origin}/#${key}`;
const keyFromLink = (text) => text.slice(text.lastIndexOf("#") + 1).trim();

// Asks for a team's key and shows it as a link. It can't be fetched again later.
async function requestLink(form, path, body) {
  const button = form.querySelector("button");
  button.disabled = true;
  $("problem").textContent = "";
  try {
    const response = await fetch(path, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
    if (!response.ok) throw new Error(await response.text());
    const team = await response.json();
    form.reset();
    $("link-title").textContent = `Link for ${team.name}`;
    $("link").value = teamLink(team.key);
    $("new-link").hidden = false;
    $("link-title").focus();
    save(name, [...keys.filter((key) => key !== body.key), team.key]);
  } catch (error) {
    $("problem").textContent = error instanceof TypeError ? "Couldn't reach Fuel Relay. Try again" : error.message;
  } finally {
    button.disabled = false;
  }
}

$("name").value = name;
$("create").addEventListener("submit", (event) => {
  event.preventDefault();
  requestLink(event.target, "/api/teams", { name: $("team-name").value });
});
$("replace").addEventListener("submit", (event) => {
  event.preventDefault();
  if (!confirm("Replace this team's link? The old one stops working straight away.")) return;
  requestLink(event.target, "/api/teams/replace-key", { key: keyFromLink($("old-link").value) });
});
$("copy").addEventListener("click", async () => {
  $("link").select();
  try {
    await navigator.clipboard.writeText($("link").value);
    $("copy").textContent = "Copied";
  } catch {
    $("copy").textContent = "Press Ctrl+C";
  }
  setTimeout(() => { $("copy").textContent = "Copy"; }, 2000);
});
$("link-done").addEventListener("click", () => {
  $("new-link").hidden = true;
  $("link").value = "";
});
// Windows opens the driver app for this kind of address, once the app has been started before.
$("connect-app").addEventListener("click", () => { location.href = `fuel-relay:${teamLink(keys.at(-1))}`; });
$("settings").addEventListener("submit", (event) => {
  event.preventDefault();
  const key = keyFromLink($("key").value);
  save($("name").value, key ? [...keys.filter((old) => old !== key), key] : keys);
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

takeKeysFromLink();
update();
