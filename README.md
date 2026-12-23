# Fuel Relay

Live fuel for iRacing team events, shared with the whole team.

iRacing only gives the live fuel level to whoever is in the car. Fuel Relay is a small Windows app that
each driver leaves running. The current driver's app sends their fuel to a web page, so the rest of the
team can plan the next stop from any browser or phone. It works alongside any overlay.

> **Status:** early. It works in automated tests against a simulated iRacing. It hasn't been used in a
> live race yet, and there is no public server or download.

## What the page shows

- **Laps left** with the fuel in the tank, from the average of the last 3 laps
- **Fuel level**, in litres or US gallons
- **Fuel per lap:** the last lap, and averages of the last 3, 5 and 10 laps
- **To the finish:** laps to go, fuel to add and the fewest stops needed
- **The team:** who is connected, who is in the car, and who is watching

Laps with a pit stop, a refuel or a tow don't count toward the averages.

## Using it

1. Every driver starts `fuel-relay.exe` and leaves it running. There is nothing to set up: in a team
   session, the team goes online under its iRacing name.
2. Press Enter in the app's window to open the team's page. For someone without the app, send them the
   link that the app shows.
3. After a driver swap, press the new driver's name on the page. Only that driver's app sends fuel.

The team goes offline when the last app leaves the session.

To try it alone, start it with `fuel-relay --solo`.

## How it works

```
iRacing  ->  fuel-relay.exe  ->  Cloudflare Worker  ->  web page
             (picked driver)     (one shared hub)       (the team)
```

- **Read-only.** The app reads iRacing's official telemetry interface and never touches the game itself.
- **Quiet.** It sends once per lap, and every 5 seconds or so once about 5 laps of fuel are left. A slow or
  parked car sends every 5 minutes. The page disconnects when nobody is looking at it.
- **Free to run.** The design fits 12 teams on Cloudflare's free plan, which share one daily allowance.
- **Dropouts lose nothing.** The app keeps finished laps until the server confirms them.

The reasoning and the numbers are in [docs/architecture.md](docs/architecture.md).

### What is shared

While you're in a team session, the app sends your iRacing name and user ID, your team's name and ID, and
whether you're in the car. While you're also the picked driver, it adds fuel, lap and race time.

Anyone with your team's link can see this and pick the driver, so share it only with your team. There is no
password: a modified app could pose as a teammate.

## Building it

You need [Rust](https://rustup.rs). The driver app builds on Windows:

```
cargo release-app
```

The result is `target/release/fuel-relay.exe`. It connects to a server on your own PC unless you set
`FUEL_RELAY_URL` while building. GitHub builds the released version when a version tag is pushed.

To run or deploy the server you also need Node.js and the `wasm32-unknown-unknown` Rust target. See
[docs/deploy.md](docs/deploy.md).

| Folder | Contents |
|---|---|
| `crates/core` | Fuel maths, sending rules and message types |
| `crates/client` | The Windows app |
| `crates/worker` | The Cloudflare Worker, its hub and the web page |
| `crates/tools` | End-to-end tests and a build helper |

## Contributing

Turn on the commit hook after cloning:

```
git config core.hooksPath .githooks
```

Run the tests with `cargo test --workspace`. The project is Rust only, plus plain HTML, CSS and JavaScript for
the page. It contains no Python, and the hook and CI reject it.

## License

[AGPL-3.0](LICENSE). If you run a modified version for others, you must offer them its source.

Fuel Relay is not affiliated with or endorsed by iRacing.
