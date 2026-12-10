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

The package (`@plusplusoneplusplus/devtunnel`) is not on npm yet. Add it from Git, or as a git submodule inside an npm workspace:

```sh
npm install github:plusplusoneplusplus/devtunnel-manager
```

It ships CommonJS with type declarations in `dist/`, built by `npm run build`.

## Quick start

```ts
import { createDevTunnelHostManager } from '@plusplusoneplusplus/devtunnel';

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
- reconnects after an unexpected exit or a missed probe, with exponential backoff from 2 s up to 2 min and 20% jitter;
- re-hosts every 6 hours, because long-running host sessions can go stale.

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

Each one can also be passed directly to `createDevTunnelHostManager` (`urlTimeoutMs`, `livenessIntervalMs`, `restartIntervalMs`), or you can pass your own `env` object.

## Testing your integration

Every process, filesystem, timer and environment dependency can be injected (`spawn`, `ensureBinding`, `resolveCliPath`, `setTimer`, the config store's `readText`/`writeText`, CLI `runner`s), so you can test against fakes without the real CLI.

## Develop

```sh
npm ci
npm run build
npm run test:run
```

CI runs the build and tests on Linux and Windows.

## Rust sidecar

`sidecar/` holds a separate, standalone Rust client (`dtm`) that talks to the Dev Tunnels service directly: device-code sign-in, tunnels, ports and access tokens, with no `devtunnel` executable. The Node library does not use it. See [sidecar/README.md](sidecar/README.md).

## License

MIT
