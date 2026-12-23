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

The first build takes a few minutes. Then start `fuel-relay --solo`, get in a car, and press Enter in its
window to open the page.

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

3. Put that address in `DEFAULT` in `crates/client/src/relay.rs`, and build the driver app.

## Use it

There is nothing to set up. Each driver starts `fuel-relay.exe` and leaves it running. In a team session
the team goes online by itself, under its iRacing name.

- **Open the page:** press Enter in the app's window. For someone without the app, send them the link it
  shows. Each team has 8 places for watching.
- **Driver swap:** anyone on the page presses the new driver's name. Only that driver's app sends fuel.
- The team goes offline when the last app leaves the session.

There is room for 12 teams online. Change `MAX_TEAMS` in `wrangler.toml` and redeploy for more, but they
all share one daily allowance.

## Driver app

Build it from the repo root:

```
cargo release-app
```

Always build it this way before sharing it. A plain `cargo build` puts your PC's folder names, and so
usually your user name, inside the file.

The result is `target/release/fuel-relay.exe`. It keeps only the user's own iRacing name, in
`%APPDATA%\FuelRelay`.

- `fuel-relay --solo` also works outside team sessions, for trying it out. It uses the shared daily
  allowance.
- `fuel-relay --relay http://localhost:8787` uses another relay.

## Check usage

After the first real session, compare the hub's requests, duration and rows written in the
Cloudflare dashboard with the budget in [architecture.md](architecture.md#4-free-plan-budget).
