# Architecture

Researched 2026-12-22. Status: the sending rules, Worker, hub, a basic viewer
page and the driver's Windows client exist. The client hasn't been tried in a live session, and
nothing is deployed.

## Overview

```
Driver's PC                      Cloudflare                        Teammates
iRacing shared memory
  -> fuel-relay client  --wss-->  Worker -> Durable Object  --wss-->  web page
     (Rust, publishing)           (Rust)    (one shared hub)
```

iRacing gives live fuel only to the client of whoever is driving. That client publishes to
the Worker with no browser open, and everyone else sees it on the web page. The client only sends.
Viewing is always in the browser.

## Decisions

### 1. Only the picked driver publishes

A client that isn't driving has no fuel data: in a dump from a teammate's PC during a 24-hour race,
`FuelLevel` and `LapCompleted` were both 0. So fuel can only come from the PC of whoever is in the car.

- Every teammate's client goes online when they are in a team session (`TeamRacing`), then stays silent.
- Anyone on the team's page picks the current driver. The hub tells that client to send and the
  previous one to stop. A pick costs one message; messages from the hub are free.
- The picked client sends only while its user is in the car (`IsOnTrack` true, `IsReplayPlaying`
  false). Any other client reports only getting in or out, so the page can say who is in the car.
- Until the first pick, the first driver in the car is picked. After that only people change it, so at a
  driver swap the page asks for a pick.

| While driving | Sends |
|---|---|
| More than 5 laps of fuel left | Once per lap, when `LapCompleted` goes up |
| 5 laps or fewer left | Live: every 5 seconds, slower only if the budget requires it (decision 4) |
| Below 10 km/h, whatever the fuel level | Every 5 minutes |
| Entering or leaving pit road, getting in or out of the car | Straight away |

- "Laps left" uses the average of the last 3 clean laps, never a whole-race average.
- Live mode ends above 6 laps left, so a changing average can't switch it on and off.
- Until a clean lap is complete there is no estimate, so the car sends once per lap.
- A client never sends twice within 5 seconds. Events inside that gap merge into the next message.
- Viewers see how old each reading is. Estimating the level between updates can come later.

The rules are in `crates/core/src/publish.rs`.

Lap history stays in the Durable Object, so the next driver continues it. If the publisher drops out, everyone sees the age of the last update instead
of an old number that looks live.

### 2. Our own small shared-memory reader

We need about 15 variables, so we write a small reader on `windows-sys` instead of taking
a dependency.

| Crate | Why not |
|---|---|
| `kerb` 0.6.0 | Active and MIT, and the best reference. But it opens the event `IRSDKDataValidEventName`, while the SDK header and pyirsdk both use `IRSDKDataValidEvent`. If the open fails it falls back to a 16 ms sleep. Its `read_frame` also skips the overwrite check in step 4 below. |
| `pitwall` 0.1.0 | Single release, October 2025. Brings in Tokio. |
| `iracing` 0.4.1 | Last released in 2020. |

How the reader works:

1. Open `Local\IRSDKMemMapFileName` read-only and wait on `Local\IRSDKDataValidEvent`.
2. Check the header version and the connected bit. Bounds-check every offset.
3. Look variables up by name. Offsets are not fixed, and the list varies by car.
4. Choose the buffer with the highest `tickCount`, copy it, then read `tickCount` again.
   If it changed, the sim overwrote the buffer during the copy: discard it and retry.
5. Parse the session YAML only when `sessionInfoUpdate` changes. It may be UTF-8 or
   Windows-1252, so check for the encoding marker.

### 3. A Rust Worker with one shared hub

The `worker` crate (0.9.0) supports Durable Objects, SQLite storage, hibernating WebSockets
and per-socket attachments. That lets the client and Worker share the same message types and
fuel maths.

All teams use a single Durable Object, the hub. One object per team was the first idea, but a
single hub is better at this size (about 12 cars and 100 viewers):

- It sees every message, so it can enforce the shared budget without extra requests.
- A viewer needs one connection for any number of teams.
- An object that never sleeps uses about 11,000 of the 13,000 GB-s allowed per day. One hub fits
  even then. Twelve objects would not.

In the hub:

- Cars are stored by `SubSessionID` + `TeamID`, so a team can run several.
- Use the hibernation API (`accept_web_socket`), never `ws.accept()`, which bills for the
  whole connection.
- Memory is lost on hibernation. Laps and the budget live in SQLite, saved once per lap. The
  latest state and each socket's role live in socket attachments, which cost no row writes.
- Avoid timers, because they prevent hibernation. Keep-alives are WebSocket protocol pings,
  which Cloudflare doesn't bill.

Trade-off: `workers-rs` describes itself as having rough edges, and `wrangler` needs Node on
developer machines and in CI. Drivers need neither.

### 4. Free-plan budget

The limits belong to the Cloudflare account, so all teams share them. The target is 12 teams, each
with one car and up to 8 teammates.

| Limit (per day) | Free plan | 12 teams racing for 24 hours |
|---|---|---|
| Object requests | 100,000 | About 47,000: 33,400 from drivers, 13,800 from viewers reconnecting |
| Object duration | 13,000 GB-s | At most about 11,000 |
| SQLite rows written | 100,000 | Roughly 40,000: laps, cars, connections and usage |

The first row is simulated with 90-second laps, 40-lap stints, all teams pitting together, and every
teammate returning to the page every 10 minutes. Cloudflare bills 20 incoming messages as one
request, but doesn't say whether that applies to the free limit, so we assume it doesn't. Messages
sent out to viewers are free, and so are static files.

**Sharing the allowance.** No VPS is needed. The hub counts every message and connection, and plans
for 80,000 a day to keep a reserve.

- While the day is on pace, every live car sends every 5 seconds. The day may run 10,000 ahead.
- Beyond that, the interval is seconds until midnight UTC x live cars / requests left.
- If that passes 60 seconds, or the allowance is spent, live updates stop. Laps still arrive.
- The hub sends the interval to the driver's client. If none arrives, the client uses 15 seconds.
- The hub disconnects any client that ignores its interval.

The rules are in `crates/core/src/budget.rs`.

### 5. Teammates get data only while they are looking

Sending to viewers is free, but every connection and every message from a viewer counts.

- **Looking** means the page is visible, and either has focus or has the cursor over it.
- After 30 seconds of not looking, the page disconnects. The delay stops quick tab switches from
  costing a request each. While disconnected it receives nothing and costs nothing.
- On return it reconnects, which costs one request, and gets the latest state at once.
- While paused, the page dims and shows the age of its data, so old numbers never look live.
- Viewers send only picks.

**One packet, chosen teams.** A viewer picks teams from those it has a link for. On connecting it
gets one packet covering all of them, then only the cars that change. Teams it has no link for are
never sent, because fuel data is useful to rivals.

**Named slots.** Each team has 8 slots for viewers, and everyone watching a team sees the names in
them. A slot is held only while connected, so a paused page frees its slot. Connecting again under
the same name takes over that person's slot. The old page then waits for a click instead of
fighting for it. Names are typed by the viewer, not verified. Drivers don't use slots; their name
comes from iRacing and is shown beside the team name on the car.

### 6. Teams, access and spam

- Teams register themselves. A client joins with iRacing's `TeamID`, `TeamName` and `UserID`. The team is
  online until its last client leaves, which also clears the pick.
- Each client makes a random secret and sends it when joining. Only the same secret can replace a connection.
  An impostor using a teammate's name and ID shows up as a second driver, and the page numbers both. We
  chose this over refusing a second PC, which could lock out a driver who changes PCs, or whose ID a rival
  used first. The page sees only a hash of the secret, never the iRacing ID.
- Only the picked driver's laps are saved, and none beyond the lap the car is on.
- The hub gives each team one long random key and hands it to every client that joins. The client keeps
  it off the screen, opens it with Enter and copies it with `c`. The link stays the same for 30 days after its last use, so a
  dropout doesn't break open pages.
- While a teammate drives, iRacing shows only the driver's name and gives this user as an ID. The client
  remembers its user's name from when they last drove, and shows `Driver <ID>` until then.
- Trade-off: team IDs aren't secret, so a modified client could join as a new teammate, get the link,
  see the fuel and pick itself. It can't replace a real driver, and shows up in the list.
  iRacing offers nothing that proves membership. A shared password would close this, but every
  driver would have to enter it, so we chose to do without.
- Anyone with the link can watch and pick.
- The page sends its key in the `Sec-WebSocket-Protocol` header, the only one a browser can set. In the
  link it comes after the `#`, so it isn't in the page request.

| Abuse | What stops it |
|---|---|
| Connecting over and over | 10 attempts per address per minute, refused before the hub |
| Too many teams | 12 online at once (`MAX_TEAMS`), and 3 per address. When full, a team that has sent no fuel for 15 minutes gives way, and so does anyone using `--solo` |
| Using up the daily allowance | 8,000 messages and connections and 3,000 saved laps per address per day |
| Huge messages | Measured before they are copied into the hub's memory, then refused above 4 KB |
| Other websites joining as a driver | Refused if the browser's `Origin` header is present |
| Too many viewers | 8 slots per team |
| Too many drivers' clients | 16 per team, iRacing's own limit, and 8 per address |
| Sending or picking too fast, or invalid data | Disconnected, and the address is refused for 10 minutes |
| The page itself reconnecting too often | At least 10 seconds between connections, with growing delays after failures |

Cloudflare's rate limiter is approximate and counts separately in each of its locations. Requests it
refuses still count toward the Worker's own limit of 100,000 a day, but not toward the hub's. If the
Worker's limit ran out, new connections would fail until midnight UTC. People sharing one internet
connection share one address, so a block affects all of them. An IPv6 /64 network counts as one address.

The address limits are in `crates/core/src/access.rs`. Cloudflare's request logs are off, because they would
include links, names and addresses. Errors are still logged.

## Data

**Telemetry:** `FuelLevel`, `FuelLevelPct`, `FuelUsePerHour`, `Lap`, `LapCompleted`,
`LapDistPct`, `SessionNum`, `SessionState`, `SessionTime`, `SessionTimeRemain`,
`SessionLapsTotal`, `SessionFlags`, `OnPitRoad`, `IsOnTrack`, `IsReplayPlaying`.

**Session YAML:** `SubSessionID`, `TeamID`, `TeamName`, `UserName`, `DriverCarIdx`,
`DriverCarFuelMaxLtr`, `DriverCarMaxFuelPct`, `DriverCarFuelKgPerLtr`.

`FuelLevel` is in litres, or kWh for electric cars. `FuelUsePerHour` is in kg/h, so
converting it needs `DriverCarFuelKgPerLtr`.

## Fuel maths

- **Fuel per lap:** the level when `LapCompleted` goes up, minus the level the next time it does. The
  sim detects the finish line, so we don't.
- **Units:** everything is stored and sent in litres. The page has its own litres/US gallons choice, and
  the app follows iRacing's `DisplayUnits`.
- **Skipped laps:** any lap that touched pit road, gained fuel, included a tow or reset, or
  wasn't seen from start to finish. Caution laps are kept but flagged.
- **Rolling windows:** the last 3, 5 and 10 clean laps. There is no whole-race average.
- **Laps left in tank:** level / 3-lap average.
- **Shown:** last clean lap and all three averages.
- **Laps to the finish:** `SessionLapsTotal` minus `LapCompleted`, or `SessionTimeRemain` / average
  time of the last 10 clean laps, rounded up to the line. If both limits exist, the nearer one.
- **Fuel to add:** (laps to finish + 1 spare) x 10-lap average - level. It covers the rest of the
  race, so it can take several stops. The hub works it out, so it survives driver swaps.
- **Stops:** fuel to add / usable tank, rounded up. Usable tank is `DriverCarFuelMaxLtr` x `DriverCarMaxFuelPct` (to be confirmed live).

Laps are stored under car + lap number. The car's ID is `SubSessionID`, `TeamID` and `SessionNum`,
because laps start again from 1 in practice, qualifying and race. After a dropout the client can resend them
without creating duplicates.

## Layout

```
crates/core/     message types and fuel maths; no I/O, runs everywhere
crates/client/   Windows app: reader, lap tracking, upload
crates/worker/   Worker, hub and static viewer page
crates/tools/    end-to-end tests, and a build wrapper that keeps local paths out
```

The client uses the Windows TLS stack (`native-tls`), which avoids a C toolchain dependency.

**Client behaviour:**

- Reads iRacing 10 times a second. After 10 seconds without new values it treats the sim as closed.
- Connects while in a team session. Idle time costs nothing, because Cloudflare answers pings for free.
- Waits for each answer, then at least 5 seconds. After a failure it waits 10 to 60 seconds, or 2
  minutes if the relay refused it, then joins again and sends the newest values. Unconfirmed laps follow, the
  newest first and 10 at a time. No answer for 90 seconds counts as a failure too.
- Only one copy runs per PC.
- **Updates itself** from the repository's GitHub releases (`update.rs`), so a relay change can't strand
  anyone. Only release builds do this; the workflow gives them the address. It installs only a higher
  version, over https, after checking the SHA-256 that GitHub recorded and that the new file runs and reports
  that version. The old file is kept until the new one has started.
- **Only files from a runner.** GitHub's API says who published a release and who uploaded each file. Both must
  be `github-actions[bot]`, so a file that a person adds or swaps by hand is refused.
- It looks at startup, then every 6 hours while iRacing is closed, or every 5 minutes if the relay refuses
  this version. The new version opens a window, so it never happens while driving.
- Trade-off: someone who can push a tag or change the workflow can still have a runner build a bad app.
  Closing that needs a signing key kept offline. The workflow also signs a public record of each build, which
  the app doesn't check but anyone can.

## Milestones

1. **Local calculator.** `core` and `client`: read iRacing and print live fuel numbers in a
   terminal. Add `--record` so real sessions can be replayed in tests.
   *Done when the numbers match the in-car fuel display over a stint that includes a pit stop.*
2. **Relay.** Worker, Durable Object and a basic viewer page.
   *Done when a teammate who isn't driving sees live fuel in a browser and on a phone, and a
   network dropout loses no laps.*
3. **Team race.** Driver swaps, stint history, several cars.
   *Done when a real two-driver session keeps one continuous history.*
4. **Easy to install.** Signed single `.exe`, tray icon, start with Windows.

**Measure in milestone 2:** real daily usage in the Cloudflare dashboard, against the table above.

Milestone 1 comes first because everything depends on correct numbers, and it needs no
Cloudflare account.

## To confirm in a live session

- That `IsOnTrack` switches cleanly between the two clients at a driver swap. Tests cover this with a
  simulated sim, using values from the race dump.
- Whether `DriverCarFuelMaxLtr` already includes the session's fuel limit.
- That `SessionTimeRemain` counts down to the end of the race while `SessionState` is racing.
- That `LapCompleted` goes up once per lap, and carries on counting after a driver swap.

## Sources

- iRacing: [SDK header (mirror)](https://github.com/apihlaja/node-irsdk/blob/master/src/cpp/irsdk/irsdk_defines.h),
  [variable list](https://github.com/mpapenbr/goirsdk/blob/v0.6.0/variables.md),
  [unofficial SDK docs](https://sajax.github.io/irsdkdocs/),
  [kerb](https://docs.rs/crate/kerb/0.6.0)
- Cloudflare: [Durable Objects pricing](https://developers.cloudflare.com/durable-objects/platform/pricing/),
  [WebSockets](https://developers.cloudflare.com/durable-objects/best-practices/websockets/),
  [Workers limits](https://developers.cloudflare.com/workers/platform/limits/),
  [static assets](https://developers.cloudflare.com/workers/static-assets/billing-and-limitations/),
  [workers-rs](https://github.com/cloudflare/workers-rs)
