# devtunnel-manager

Standalone, Electron-free Microsoft Dev Tunnels host management for Node (`@plusplusoneplusplus/devtunnel`). See README.md for the public API. Keep it usable by any app: no app-specific wiring or UI here.

- Nothing app-specific: no app names, paths, env prefixes or defaults; apps pass theirs in as options.
- No runtime dependencies and no Electron import. Node built-ins only.
- `cli.ts`: resolves the `devtunnel` binary (PATH, then caller-supplied `extraDirs`), creates or reuses the tunnel (never anonymous access), and keeps exactly one HTTP port binding on the active port.
- `host.ts`: `DevTunnelHostManager` runs one `devtunnel host` child, selects the public URL for the port, probes liveness, reconnects with jittered backoff, re-hosts periodically, and serializes Start/Stop/Retry. `DEVTUNNEL_MANAGER_*` env vars tune timeouts.
- `config.ts`: the versioned preference file (default `devtunnel.json`, `fileName` overrides) (`tunnelId`, `enabled`, `version`, optional `publicUrl`) under a caller-supplied data dir, written atomically. Missing means off. `publicUrl` caches the persistent tunnel's web URL: Dev Tunnels assigns the `<code>` in `https://<code>-<port>.<cluster>.devtunnels.ms` itself (the tunnel ID never appears in it), and the URL stays the same for the life of the tunnel, so callers can show the cached one in every state.
- `launch.ts`: the launch gate (`shouldAutoStartTunnel`) and non-blocking auto-start.
- Every process, filesystem, clock, and env dependency is injectable, so tests run under plain Node. Keep it that way, and keep tests passing on Linux, macOS and Windows.
- Ships CommonJS from `dist/` so an Electron main process can load it.
- Workflow: `npm ci`, `npm run build`, `npm run test:run`.
