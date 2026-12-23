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

Open <http://localhost:8787/#dev-a-view>. The first build takes a few minutes.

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

Open the address, type a team name and press **Create team**. The page shows two links **once**:

- **Driver link:** for drivers. They paste it into `fuel-relay.exe`. It also works in a browser for
  watching, so give it only to drivers.
- **Viewer link:** for everyone else. They open it, enter their name once, and the page remembers
  both. Each team has 8 slots. Opening a second team's link adds that team.

If a link leaks, use **Replace a team's links** on the page with the current driver link. If the
driver link is lost, create a new team.

There is room for 12 teams. Change `MAX_TEAMS` in `wrangler.toml` and redeploy for more, but they all
share one daily allowance.

## Driver app

Build it from the repo root:

```
cargo build --release -p fuel-relay-client
```

The result is `target/release/fuel-relay.exe`. It asks for the driver link the first time, then
remembers it in `%APPDATA%\FuelRelay`. Each driver leaves it running. It sends only while they are
in the car in a team session.

- `fuel-relay --setup` enters a new link.
- `fuel-relay --solo` also sends outside team sessions, for trying it out. It uses the shared daily
  allowance.

## Check usage

After the first real session, compare the hub's requests, duration and rows written in the
Cloudflare dashboard with the budget in [architecture.md](architecture.md#4-free-plan-budget).
