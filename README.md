# devtunnel-manager

Electron-free management of a [Microsoft Dev Tunnels](https://learn.microsoft.com/azure/developer/dev-tunnels/) host for Node: resolve the `devtunnel` CLI, create or reuse a persistent tunnel, keep one HTTP port bound, run `devtunnel host` with liveness probes and jittered reconnect, and persist an on/off preference with the tunnel's stable public URL.

Published under the package name `@plusplusoneplusplus/devtunnel`. It is not on npm; [CoC](https://github.com/plusplusoneplusplus/shortcuts) consumes it as a git submodule at `packages/devtunnel` inside its npm workspace.

## Modules

- `cli.ts`: finds the `devtunnel` binary (PATH, then `~/.coc/bin`), creates or reuses the tunnel (never anonymous access), and keeps exactly one HTTP port binding on the active port.
- `host.ts`: `DevTunnelHostManager` runs one `devtunnel host` child, selects the public URL for the port, probes liveness, reconnects with jittered backoff, re-hosts periodically, and serializes Start/Stop/Retry. `COC_DEVTUNNEL_*` env vars tune timeouts.
- `config.ts`: the versioned `desktop-devtunnel.json` preference (`tunnelId`, `enabled`, `version`, optional `publicUrl`) under a caller-supplied data dir, written atomically.
- `launch.ts`: the launch gate (`shouldAutoStartTunnel`) and non-blocking auto-start.

## Develop

```sh
npm ci
npm run build      # CommonJS + .d.ts into dist/
npm run test:run
```

Requires Node 24+.

## Changing it from CoC

Land the change here first, then bump the submodule in `plusplusoneplusplus/shortcuts`. History before the move (when this code lived under `packages/coc-desktop/src/devtunnel-*`) is in the shortcuts repo.

## License

MIT
