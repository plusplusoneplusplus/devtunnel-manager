# devtunnel-manager

Keep a [Microsoft Dev Tunnel](https://learn.microsoft.com/azure/developer/dev-tunnels/) hosting a local HTTP port from a Node.js app, without babysitting the `devtunnel` CLI.

It finds the CLI, creates or reuses a persistent tunnel, keeps exactly one HTTP port bound to it, runs `devtunnel host` as a managed child process, reports the public URL, and reconnects with backoff when the host drops. A small on-disk preference remembers whether hosting is on and caches the tunnel's public URL so you can show it even while the host is offline.

It has no runtime dependencies and works in plain Node or an Electron main process.

## Platforms

Windows is the supported and tested host platform. The code also runs on macOS and Linux (it finds `devtunnel` on `PATH` and spawns the host the same way), but hosting there hasn't been tested against the real CLI, and stopping the host kills only the `devtunnel` process rather than its whole process tree.

## Requirements

- Node.js 24 or later
- The [`devtunnel` CLI](https://learn.microsoft.com/azure/developer/dev-tunnels/get-started), installed and signed in (`devtunnel user login`). This package never installs it.

## Install

```sh
npm install @plusplusoneplusplus/devtunnel-manager
```

The package ships prebuilt CommonJS with type declarations in `dist/`. Releases are published from this repository's CI with npm provenance. Until the first release is on npm, install from Git instead (`npm install github:plusplusoneplusplus/devtunnel-manager`) and build with `npm run build`.

## Quick start

```ts
import { createDevTunnelHostManager } from '@plusplusoneplusplus/devtunnel-manager';

const manager = createDevTunnelHostManager({
    onStateChange: (state) => {
        // state.status: 'off' | 'starting' | 'online' | 'failed'
        if (state.status === 'online') console.log('Public URL:', state.publicUrl);
        if (state.status === 'failed') console.error(state.error?.message);
    },
});

// Create or reuse the tunnel, bind port 4000, and host it.
await manager.start({ tunnelId: 'my-box-app', port: 4000 }, { trigger: 'manual' });

// Later:
await manager.stop();
manager.dispose();
```

The tunnel is never created with anonymous access, so visitors sign in with the account that owns it (or one you grant with `devtunnel access`).

## What it does

**Hosting.** `DevTunnelHostManager` runs one `devtunnel host` child at a time and moves through `off`, `starting`, `online` and `failed`. Once online it:

- probes the service for a connected host (when you pass `probeHostConnections`, for example `probeDevTunnelHostConnections`) and treats repeated misses as a drop;
- reconnects after an unexpected exit or a missed probe, with exponential backoff from 2 s up to 2 min and 20% jitter. While hosting is on, every failure keeps retrying, including a failed `start` or `retry`;
- re-hosts every 6 hours, because long-running host sessions can go stale.

Call `nudge(reason)` when the connection may have changed, for example on system resume or screen unlock: it probes right away when online, or retries now with a fresh backoff when failed. `devtunnel` management calls, the binding step and the liveness probe are time-boxed, so a hung call can't stall reconnects. Every state change is logged through `log`.

`start`, `stop`, `retry` and `reconfigure({ tunnelId, port })` are serialized, so overlapping calls never spawn a second host. `onFailureNotification` fires once per failure episode rather than on every retry.

**Tunnel and port setup.** `ensureDevTunnelHttpBinding({ tunnelId, port })` creates the tunnel if it doesn't exist and makes sure it has exactly one HTTP port, the one you asked for. It replaces a stale port and refuses to guess when the tunnel has several. Failures come back as a category (`cli-missing`, `not-logged-in`, `multiple-http-ports`, `reconcile-failed` and so on) with a user-facing message, not an exception. `readDevTunnelHttpPort` reads the bound port without changing anything.

**Finding the CLI.** `resolveDevTunnelCliPath({ extraDirs })` searches `PATH`, then any extra directories you pass (for example an app-private `bin` folder). The setup, hosting and URL helpers accept the same options as `resolve`.

**Public URL.** Dev Tunnels assigns the web URL itself, as `https://<code>-<port>.<region>.devtunnels.ms`. The tunnel ID never appears in it, but the URL stays the same for the life of a persistent tunnel. `readDevTunnelPublicUrl` looks it up with `devtunnel port list`, and helpers such as `selectDevTunnelUrl` and `canonicalDevTunnelPublicUrl` parse and normalize it.

**Saved preference.** `readDevTunnelConfig(dataDir)` and `writeDevTunnelConfig(dataDir, config)` store `{ tunnelId, enabled, version, publicUrl? }` in `devtunnel.json` (or the `fileName` you pass in the store options) under a directory you choose, written atomically. A missing file means hosting is off. A corrupt one throws `DevTunnelConfigError` instead of silently resetting. `setDevTunnelEnabled`, `setDevTunnelId` and `setDevTunnelPublicUrl` update one field. `defaultTunnelId()` derives `<hostname>-devtunnel`; pass a `defaultSuffix` in the store options so each app on a machine gets its own tunnel.

**Auto-start.** `autoStartDevTunnelOnLaunch({ port, readConfig, manager })` starts hosting on app launch when the saved preference is on. It never blocks or throws, so a tunnel problem can't delay your app's startup.

## Tuning

| Environment variable | Default | Meaning |
| --- | --- | --- |
| `DEVTUNNEL_MANAGER_URL_TIMEOUT_SEC` | 30 | Seconds to wait for the host to print its public URL |
| `DEVTUNNEL_MANAGER_LIVENESS_INTERVAL_SEC` | 60 | Seconds between liveness probes |
| `DEVTUNNEL_MANAGER_RESTART_INTERVAL_HOURS` | 6 | Hours between periodic re-hosts |
| `DEVTUNNEL_MANAGER_CLI_TIMEOUT_SEC` | 30 | Seconds before a `devtunnel` management call (`create`, `port list`, `show`) is killed |

Each one can also be passed directly to `createDevTunnelHostManager` (`urlTimeoutMs`, `livenessIntervalMs`, `restartIntervalMs`, plus `probeTimeoutMs` and `bindingTimeoutMs`), or you can pass your own `env` object.

## Testing your integration

Every process, filesystem, timer and environment dependency can be injected (`spawn`, `ensureBinding`, `resolveCliPath`, `setTimer`, the config store's `readText`/`writeText`, CLI `runner`s), so you can test against fakes without the real CLI.

## Develop

```sh
npm ci
npm run build
npm run test:run
```

CI runs the build and tests on Linux and Windows, then checks and packs the npm archive (`npm run test:release`, `npm run check:package`, `npm run pack:release`).

## Releasing

Versions follow semver; while the package is 0.x, a minor bump may break the API.

1. Merge a PR that bumps `version` in `package.json` (and `package-lock.json`).
2. Tag the merge commit on `main` with `v<version>` (for example `v0.3.0`, or `v0.3.0-beta.1` for the `next` dist-tag) and push the tag.
3. `.github/workflows/publish.yml` checks the tag matches `package.json` and is on `main`, re-runs CI on that commit, and after approval in the `npm` environment publishes the exact Ubuntu archive with npm trusted publishing (OIDC). There is no npm token; provenance is generated automatically. Run the workflow by hand with an existing tag and `publish` left off to validate without publishing, or with `publish` on to retry. Versions already on npm are skipped only when their bytes match.

The Rust `dtm` CLI is released separately with `sidecar-v*` tags (see below).

### One-time setup

- **First version.** npm can only trust a publisher for a package that exists, so `0.2.0` is published by hand: on a clean checkout of the release commit run `npm ci && npm run pack:release`, sign in with `npm login` (2FA), then `npm publish ./plusplusoneplusplus-devtunnel-manager-0.2.0.tgz --ignore-scripts --access public --tag latest`.
- **Trusted publisher.** On npmjs.com, in the package's settings, add a GitHub Actions trusted publisher: owner `plusplusoneplusplus`, repository `devtunnel-manager`, workflow `publish.yml`, environment `npm`. A new trust configuration must be used for a publish within two days.
- **Environment.** In this repository's settings, create the `npm` environment, ideally with a required reviewer and a `v*` tag rule.

## Rust sidecar

`sidecar/` holds a separate, standalone Rust client (`dtm`) that talks to the Dev Tunnels service directly: device-code sign-in, tunnels, ports and access tokens, with no `devtunnel` executable. The Node library does not use it. See [sidecar/README.md](sidecar/README.md).

## License

MIT
