# fuel-relay

Live fuel calculator for iRacing teams. A small background app on each driver's PC reads
fuel data from iRacing and relays it through a Cloudflare Worker, so the whole team can see it.

**Status:** the Worker, viewer page and driver app run locally. Next is a test in a live session.

- [How it works](docs/architecture.md)
- [Running and deploying the Worker](docs/deploy.md)

## Setup

After cloning, turn on the commit hook:

```
git config core.hooksPath .githooks
```

This repo contains no Python. The hook and CI both reject it.

## License

[AGPL-3.0](LICENSE)
