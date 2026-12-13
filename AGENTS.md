# devtunnel-manager

Standalone, Electron-free Microsoft Dev Tunnels host management for Node (npm: `@plusplusoneplusplus/devtunnel-manager`). See README.md for the public API. Keep it usable by any app: no app-specific wiring or UI here.

- Nothing app-specific: no app names, paths, env prefixes or defaults; apps pass theirs in as options.
- No runtime dependencies and no Electron import. Node built-ins only.
- `cli.ts`: resolves the `devtunnel` binary (PATH, then caller-supplied `extraDirs`), creates or reuses the tunnel (never anonymous access), and keeps exactly one HTTP port binding on the active port.
- `host.ts`: `DevTunnelHostManager` runs one `devtunnel host` child, selects the public URL for the port, probes liveness, re-hosts periodically, and serializes Start/Stop/Retry. While enabled, every failure (including a failed manual Start/Retry) reconnects with jittered backoff; `nudge()` checks or retries right away. The binding step, liveness probe and CLI calls are time-boxed, and every transition is logged. `DEVTUNNEL_MANAGER_*` env vars tune timeouts.
- `config.ts`: the versioned preference file (default `devtunnel.json`, `fileName` overrides) (`tunnelId`, `enabled`, `version`, optional `publicUrl`) under a caller-supplied data dir, written atomically. Missing means off. `publicUrl` caches the persistent tunnel's web URL: Dev Tunnels assigns the `<code>` in `https://<code>-<port>.<cluster>.devtunnels.ms` itself (the tunnel ID never appears in it), and the URL stays the same for the life of the tunnel, so callers can show the cached one in every state.
- `launch.ts`: the launch gate (`shouldAutoStartTunnel`) and non-blocking auto-start.
- Every process, filesystem, clock, and env dependency is injectable, so tests run under plain Node. Keep it that way, and keep tests passing on Linux, macOS and Windows.
- Ships CommonJS from `dist/` so an Electron main process can load it.
- Workflow: `npm ci`, `npm run build`, `npm run test:run`, `npm run test:release`.
- Published to npm by `.github/workflows/publish.yml` on a `v<package.json version>` tag (trusted publishing, environment `npm`, no token). Only `dist/`, README, LICENSE ship; `scripts/check-package.mjs` enforces it. See README "Releasing".

## sidecar/ (Rust, standalone)

`sidecar/` is a separate Cargo project (`dtm` binary, `devtunnel_sidecar` lib) that reimplements the Dev Tunnels client primitives in Rust: sign-in (GitHub/Entra/Azure CLI), management REST API, tunnel tokens. It is not wired into the Node library. The relay (`dtm host` / `dtm connect`, `src/relay.rs`) reuses Microsoft's `tunnels` crate (git dependency at a pinned commit, `vendored-openssl`); sign-in, token refresh and OS-keychain storage come from auth-sdk (git dependency by tag, imported as `auth_sdk`); keep OAuth flow code in auth-sdk and only Dev Tunnels specifics (app IDs, scopes, header formats) in `src/auth.rs`. REST and reconnect are our own code. Never write tokens to files. Bump the pinned commit deliberately and re-run the relay tests.

- GitHub login defaults to the service GitHub app explicitly documented for client apps in Microsoft's Dev Tunnels SDK (`PROD_GITHUB_APP_CLIENT_ID`). Preserve caller overrides (`--client-id`, `DTM_GITHUB_CLIENT_ID`). Never copy VS Code's product IDs. Entra requires the caller's own `--client-id` / `DTM_ENTRA_CLIENT_ID` and a tenant ID (`consumers` for personal accounts); the service audience ID is not an OAuth client ID. GitHub management authorization includes the issuing client ID.
- Never log or print tokens except where the user asked for them (`dtm token`); use `jwt::describe` for diagnostics.
- Tests use `wiremock` and must not need network or an account. `tests/relay_mock.rs` is a mock relay (tokio-tungstenite + russh server pinned to the SDK's russh version); keep its pins in step with the `tunnels` commit.
- Shipped two ways: the `dtm` CLI as GitHub Release binaries (`.github/workflows/sidecar-release.yml`, tag `sidecar-v<Cargo version>`), and the library as a git dependency with `default-features = false` (the `cli` feature holds clap and tokio's signal support). Keep the library building without `cli`.
- `dtm ui` (`src/ui.rs` + `src/ui.html`, feature `ui`): loopback-only axum server; every `/api` call needs the one-time `X-Dtm-Key` and a loopback Host header; the page builds DOM with textContent only (no innerHTML). QR codes carry only a connect-scope tunnel token, never the user's sign-in.
- Workflow: `cd sidecar && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`.
