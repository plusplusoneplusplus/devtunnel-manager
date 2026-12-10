# devtunnel-manager

Electron-free Microsoft Dev Tunnels host management (`@plusplusoneplusplus/devtunnel`). CoC (`plusplusoneplusplus/shortcuts`) consumes this repo as a git submodule at `packages/devtunnel`; its `coc-desktop` package owns the Electron wiring (`devtunnel-glue.ts`) and the Configure dialog (`devtunnel-modal.ts`).

- Never import Electron or CoC packages. Node built-ins only.
- `cli.ts`: resolves the `devtunnel` binary (PATH, then `~/.coc/bin`), creates or reuses the tunnel (never anonymous access), and keeps exactly one HTTP port binding on the active port.
- `host.ts`: `DevTunnelHostManager` runs one `devtunnel host` child, selects the public URL for the port, probes liveness, reconnects with jittered backoff, re-hosts periodically, and serializes Start/Stop/Retry. `COC_DEVTUNNEL_*` env vars tune timeouts.
- `config.ts`: the versioned `desktop-devtunnel.json` preference (`tunnelId`, `enabled`, `version`, optional `publicUrl`) under a caller-supplied data dir, written atomically. Missing means off. `publicUrl` caches the persistent tunnel's web URL: Dev Tunnels assigns the `<code>` in `https://<code>-<port>.<cluster>.devtunnels.ms` itself (the tunnel ID never appears in it), and the URL stays the same for the life of the tunnel, so Copy Public URL offers the cached one in every state.
- `launch.ts`: the launch gate (`shouldAutoStartTunnel`) and non-blocking auto-start.
- Every process, filesystem, clock, and env dependency is injectable, so tests run under plain Node. Keep it that way, and keep tests passing on Linux, macOS and Windows.
- Ships CommonJS from `dist/`, since Electron's main process loads it. CoC's `coc-desktop` `prebuild` builds it, and its vitest aliases it to `src/`.
- Workflow: `npm ci`, `npm run build`, `npm run test:run`. A change CoC needs lands here first, then shortcuts bumps the submodule.
