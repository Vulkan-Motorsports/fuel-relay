# Running and deploying the Worker

You need Rust with the `wasm32-unknown-unknown` target, and Node.js for Cloudflare's `wrangler`
tool. Drivers only need `fuel-relay.exe`, and viewers only a browser.

## Run it locally

No Cloudflare account is needed. From `crates/worker`:

```
npm ci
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

3. Tell GitHub the address, so release builds of the driver app use it:

   ```
   gh variable set FUEL_RELAY_URL --body https://<address>
   ```

   Installed apps keep the address they were built with, so changing it later means a new release.

## Use it

There is nothing to set up. Each driver starts `fuel-relay.exe` and leaves it running. In a team session
the team goes online by itself, under its iRacing name.

- **Open the page:** press Enter in the app's window. For someone without the app, type `c` and Enter to copy
  the link. Each team has 8 places for watching.
- **Driver swap:** anyone on the page presses the new driver's name. Only that driver's app sends fuel.
- The team goes offline when the last app leaves the session.

There is room for 12 teams online. Change `MAX_TEAMS` in `wrangler.toml` and redeploy for more, but they
all share one daily allowance.

## Driver app

Build it from the repo root:

```
cargo release-app
```

It uses the relay on your own PC unless the environment variable `FUEL_RELAY_URL` is set while building.

Always build it this way before sharing it. A plain `cargo build` puts your PC's folder names, and so
usually your user name, inside the file.

The result is `target/release/fuel-relay.exe`. It keeps the user's own iRacing name and a random
secret for each relay in `%APPDATA%\FuelRelay`.

- `fuel-relay --solo` also works outside team sessions, for trying it out. It uses the shared daily
  allowance.
- `fuel-relay --relay http://localhost:8787` uses another relay.

## Release the driver app

Set `version` in `Cargo.toml`, merge that to `main`, then tag it:

```
git switch main
git pull
git tag v0.1.1
git push origin v0.1.1
```

GitHub tests the code, builds the app and publishes it with its SHA-256 checksum. It refuses if the tag and
version differ, or if `FUEL_RELAY_URL` isn't set.

Released apps install a newer release by themselves, so **whatever you publish runs on every driver's PC**.
Keep two-factor login on for every GitHub account that can write to this repository.

When the messages between the app and the relay change, publish the app first if it still works with the old
relay, then deploy the relay. Apps that the relay refuses look for an update every 5 minutes, unless their
driver is in the car. Don't do this during a race. For 0.1.1, publish the app first. Version 0.1.0 has no
updater, so its users must download 0.1.1 by hand before the relay is deployed.

Don't add or replace files on a release by hand, because the apps refuse them. To check that a runner built a
file:

```
gh attestation verify fuel-relay.exe --repo Vulkan-Motorsports/fuel-relay
```

This works from 0.1.1. Every later version must keep answering `--version` with just its number. The updater checks that before
installing it.

## Dependencies

A hijacked package is usually found within days, so nothing here should be less than 14 days old.

- `Cargo.lock` and `package-lock.json` fix every version by checksum. Builds use `--locked` and `npm ci`.
- `.cargo/config.toml` and `crates/worker/.npmrc` make updates skip newer versions. That needs Cargo 1.100
  and npm 11.10. Older ones only print a warning, so check the dates by hand.
- npm install scripts are off, and GitHub Actions are fixed to a commit rather than a tag.
- Take a newer version early only for a security fix, and say why in the pull request.
- Not covered: `worker-build` downloads `esbuild`, `binaryen` and `wasm-bindgen` at versions it chooses, over
  https but without a checksum of its own. They only run on the PC that deploys.

## Check usage

After the first real session, compare the hub's requests, duration and rows written in the
Cloudflare dashboard with the budget in [architecture.md](architecture.md#4-free-plan-budget).
