"use strict";

// Connections cost requests, so only stay connected while someone is looking.
const GRACE_MS = 30_000;
const RETRY_MIN_MS = 5_000;
const RETRY_MAX_MS = 5 * 60_000;
const STALE_MS = 6 * 60_000;

const $ = (id) => document.getElementById(id);
const cars = new Map();
let keys = JSON.parse(localStorage.getItem("keys") ?? "[]");
let socket = null;
let clockOffset = 0;
let hovering = false;
let graceTimer = null;
let retryTimer = null;
let retryDelay = RETRY_MIN_MS;

// A link can carry keys after the #, which browsers never send to the server.
function takeKeysFromLink() {
  const found = location.hash.slice(1).split(",").filter((key) => /^[A-Za-z0-9-]+$/.test(key));
  if (!found.length) return;
  history.replaceState(null, "", location.pathname);
  setKeys([...keys, ...found]);
}

function setKeys(next) {
  keys = [...new Set(next)];
  localStorage.setItem("keys", JSON.stringify(keys));
  cars.clear();
  disconnect();
  retryDelay = RETRY_MIN_MS;
  update();
}

const isLooking = () => document.visibilityState === "visible" && (document.hasFocus() || hovering);

function update() {
  if (isLooking()) {
    clearTimeout(graceTimer);
    graceTimer = null;
    if (!socket && !retryTimer && keys.length) connect();
  } else if (socket && !graceTimer) {
    graceTimer = setTimeout(() => {
      graceTimer = null;
      disconnect();
      render();
    }, GRACE_MS);
  }
  render();
}

function connect() {
  const scheme = location.protocol === "https:" ? "wss:" : "ws:";
  const ws = new WebSocket(`${scheme}//${location.host}/ws/watch`, ["fuel-relay", ...keys]);
  socket = ws;
  ws.onmessage = (event) => {
    if (socket !== ws) return;
    const packet = JSON.parse(event.data);
    retryDelay = RETRY_MIN_MS;
    clockOffset = packet.now - Date.now();
    for (const car of packet.cars) cars.set(`${car.team}/${car.car}`, car);
    render();
  };
  ws.onclose = () => {
    if (socket !== ws) return;
    socket = null;
    retryTimer = setTimeout(() => {
      retryTimer = null;
      update();
    }, retryDelay);
    retryDelay = Math.min(retryDelay * 2, RETRY_MAX_MS);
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

function card(car) {
  const old = Date.now() + clockOffset - car.updated_at;
  const node = element("article", "", "");
  node.classList.toggle("low", car.laps_left != null && car.laps_left <= 5);
  node.classList.toggle("stale", !car.connected || old > STALE_MS);
  const laps = element("p", "laps", number(car.laps_left, 1));
  laps.append(element("small", "", " laps left"));
  const where = !car.connected ? "not connected" : car.on_pit_road ? "on pit road" : `lap ${car.lap}`;
  node.append(
    element("h2", "", car.team_name),
    element("p", "detail", `${car.driver}, ${where}`),
    laps,
    element("p", "", `Fuel ${number(car.fuel, 1)}`),
    element("p", "", `Per lap: ${number(car.short_average, 2)} (last 3), ${number(car.long_average, 2)} (last 10)`),
    element("p", "detail", age(old)),
  );
  return node;
}

function render() {
  const open = socket?.readyState === WebSocket.OPEN;
  document.body.classList.toggle("paused", !open);
  const status = !keys.length ? "Add a viewer key to start"
    : open ? (cars.size ? "Connected" : "Connected, no cars yet")
    : !isLooking() ? "Paused. Click or point here to resume"
    : retryTimer ? "Can't connect. Check the key, or wait for a retry"
    : "Connecting";
  // Only touch the text when it changes, or screen readers repeat it every second.
  if ($("status").textContent !== status) $("status").textContent = status;
  const sorted = [...cars.values()].sort((a, b) => a.team_name.localeCompare(b.team_name) || a.car.localeCompare(b.car));
  $("cars").replaceChildren(...sorted.map(card));
}

$("add").addEventListener("submit", (event) => {
  event.preventDefault();
  setKeys([...keys, $("key").value.trim()]);
  $("key").value = "";
});
$("forget").addEventListener("click", () => setKeys([]));
document.documentElement.addEventListener("pointerenter", () => { hovering = true; update(); });
document.documentElement.addEventListener("pointerleave", () => { hovering = false; update(); });
document.addEventListener("visibilitychange", update);
addEventListener("focus", update);
addEventListener("blur", update);
addEventListener("hashchange", takeKeysFromLink);
setInterval(() => { if (document.visibilityState === "visible") render(); }, 1000);

takeKeysFromLink();
update();
