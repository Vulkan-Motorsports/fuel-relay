# Running and deploying the Worker

You need Rust with the `wasm32-unknown-unknown` target, and Node.js for Cloudflare's `wrangler`
tool. Drivers only need `fuel-relay.exe`, and viewers only a browser.

## Run it locally

No Cloudflare account is needed. From `crates/worker`:

```
npm install
cp .dev.vars.example .dev.vars
npm run dev
```

Open <http://localhost:8787/#dev-a>. The first build takes a few minutes.

With the Worker running, test it from the repo root:

```
cargo test -p fuel-relay-tools -p fuel-relay-client -- --ignored
```

## Deploy it

1. Sign in to Cloudflare, from `crates/worker`:

   ```
   npx wrangler login
   ```

2. Deploy, from `crates/worker`:

   ```
   npm run deploy
   ```

   This uploads the Worker, the hub and the viewer page, and prints the address. The hub is created
   on its first use. A later deploy keeps the teams but briefly disconnects everyone.

## Add a team

Open the address, type a team name and press **Create team**. The page shows the team link **once**.
Send it to everyone in the team. Each person then:

1. Starts `fuel-relay.exe` once.
2. Opens the team link in a browser and enters their name.
3. Presses **Connect the app on this PC**, lets the browser open Fuel Relay, and presses Enter in
   its window.

After that they only leave the app running. Whoever is in the car sends, and driver swaps need no
clicks. Someone who only watches can skip steps 1 and 3. Each team has 8 slots for watching.
Opening a second team's link adds that team to the page.

If the link leaks, use **Replace a team's link** on the page, then everyone opens the new one and
connects their app again. If nobody has the link any more, create a new team.

There is room for 12 teams. Change `MAX_TEAMS` in `wrangler.toml` and redeploy for more, but they all
share one daily allowance.

## Driver app

Build it from the repo root:

```
cargo build --release -p fuel-relay-client
```

The result is `target/release/fuel-relay.exe`. It sends only while its user is in the car in a team
session. It remembers the team link in `%APPDATA%\FuelRelay`. The link can also be pasted into its
window instead of using the page's button. To uninstall, delete the program, that folder and the
registry key `HKCU\Software\Classes\fuel-relay`.

- `fuel-relay --setup` joins another team.
- `fuel-relay --solo` also sends outside team sessions, for trying it out. It uses the shared daily
  allowance.

## Check usage

After the first real session, compare the hub's requests, duration and rows written in the
Cloudflare dashboard with the budget in [architecture.md](architecture.md#4-free-plan-budget).
