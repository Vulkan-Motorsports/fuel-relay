# Fuel Relay

Live fuel calculator for iRacing teams. Read `docs/architecture.md` before changing the design.

- Rust only for the client, the Worker and tooling. The viewer page may use plain HTML, CSS and JavaScript.
- Never add or run Python, including for one-off scripts. `scripts/no-python.sh` enforces this.
- Read iRacing only through its official shared-memory SDK, read-only. Never attach to, inject into or read the memory of the sim process.
- Fuel maths belongs in the platform-independent core crate, with tests.
