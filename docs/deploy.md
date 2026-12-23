# Running and deploying the Worker

You need Rust with the `wasm32-unknown-unknown` target, and Node.js for Cloudflare's `wrangler`
tool. Drivers and viewers need neither.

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
cargo test -p fuel-relay-tools -- --ignored
```

## Deploy it

1. Create keys for each team, from the repo root:

   ```
   cargo run --bin add-team -- vlkn "Vulkan Motorsports"
   ```

   This prints a driver key and a viewer key **once**. Save them somewhere safe. Only their hashes
   go into `crates/worker/secrets.json`, which Git ignores. Keep that file: you need it to add
   teams later, and Cloudflare won't show it to you again.

2. Sign in to Cloudflare, from `crates/worker`:

   ```
   npx wrangler login
   ```

3. Deploy, from `crates/worker`:

   ```
   npm run deploy
   ```

   This uploads the Worker, the hub, the viewer page and the team hashes together, and prints the
   address. The hub is created on its first use.

To add a team later, repeat steps 1 and 3.

## Share it

- **Drivers** get the driver key. It can also watch.
- **Teammates** get a link: `https://<address>/#<viewer key>`. For several teams, separate the keys
  with commas. They enter their name once, and the page remembers both. Each team has 8 slots.

To replace a leaked key, remove the team's entry from `secrets.json`, add the team again and
redeploy. A redeploy also disconnects everyone, so old connections don't stay open.

## Check usage

After the first real session, compare the hub's requests, duration and rows written in the
Cloudflare dashboard with the budget in [architecture.md](architecture.md#4-free-plan-budget).
