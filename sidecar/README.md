# devtunnel-sidecar (`dtm`)

A standalone Rust client for [Microsoft Dev Tunnels](https://learn.microsoft.com/azure/developer/dev-tunnels/overview). It talks to the Dev Tunnels service directly instead of running the `devtunnel` CLI. It is separate from the Node library in this repo, which still drives the `devtunnel` executable.

Sign-in, token storage and the management API are this crate's own code. Hosting and connecting reuse the relay (TLS WebSocket + SSH) from Microsoft's MIT-licensed [dev-tunnels Rust SDK](https://github.com/microsoft/dev-tunnels/tree/main/rs) (`tunnels` crate, pinned git commit), wrapped with token refresh, reconnect and progress events.

## Install

**CLI:** download the archive for your platform (Windows x64, macOS arm64, Linux x64) from the repo's [Releases](https://github.com/plusplusoneplusplus/devtunnel-manager/releases) (tags `sidecar-v*`), unpack it, and put `dtm` on `PATH`. `SHA256SUMS.txt` has the checksums. The macOS binary is unsigned: run `xattr -d com.apple.quarantine dtm` once. Other platforms build from source.

**SDK (Rust library):** add it as a git dependency at a release tag, without the CLI's dependencies:

```toml
[dependencies]
devtunnel-sidecar = { git = "https://github.com/plusplusoneplusplus/devtunnel-manager", tag = "sidecar-v0.1.1", default-features = false }
```

The library is `devtunnel_sidecar`: `auth::Accounts` for sign-in and `auth::Authenticator` for tokens, `store::SessionStore`, `api::ManagementClient` for tunnels, ports and tokens, and `relay::host` / `relay::connect`. It is not on crates.io, because crates.io refuses crates with git dependencies and Microsoft's `tunnels` crate is only on GitHub.

**Releasing:** bump `version` in `Cargo.toml`, merge, then push the tag `sidecar-v<version>`. The `Sidecar release` workflow builds Windows x64, macOS arm64 and Linux x64 and publishes the release (pull requests build Windows only). Node and Rust CI still run on both Linux and Windows.

## Build

```sh
cd sidecar
cargo build --release   # binary: target/release/dtm
cargo test
```

Rust 1.88 or newer. The relay's SSH layer needs OpenSSL, which is built from source (`vendored-openssl`), so you need a C compiler and Perl, but not a system OpenSSL.

## Sign in

The service accepts a GitHub token (`Authorization: github client_id=<id> <token>`) or a Microsoft Entra token (`Authorization: Bearer …`). Sign-in, token refresh and token storage come from [auth-sdk](https://github.com/plusplusoneplusplus/auth-sdk), so the sidecar and other apps share one implementation. This is a separate sign-in from the Microsoft `devtunnel` CLI; it does not import its credentials or your Windows sign-in.

- **GitHub (default):** run `dtm login`, open the displayed URL, and approve the device code. In PowerShell, use `.\dtm.exe login` if the executable is in the current directory. It defaults to the service GitHub app that [Microsoft's Dev Tunnels SDK documents for client applications](https://github.com/microsoft/dev-tunnels/blob/c16eb5a16b55521eedb3fdbdee81e51d604ad076/rs/src/contracts/tunnel_service_properties.rs#L83), so no app registration or client ID is needed. For your own OAuth app, enable Device Flow and use `dtm login --client-id <id>` or `DTM_GITHUB_CLIENT_ID`. Precedence: command-line ID, nonempty environment ID, then the service app. The service GitHub app uses its registered permissions; custom OAuth apps request `read:user read:org`.
- **Microsoft (work, school or personal account):** register a public-client app with the Dev Tunnels API permission and a `http://localhost` redirect URI (for personal accounts, allow "personal Microsoft accounts"). Then run `dtm login --provider microsoft --client-id <id> --tenant <tenant-id>`, or `--tenant consumers` for a personal account (also `DTM_ENTRA_CLIENT_ID`, `DTM_ENTRA_TENANT_ID`). `dtm` prints a sign-in URL; finish it in any browser on this machine, or pass `--open-with <browser>` to have `dtm` open it. `--device` uses a device code instead. The ID token is verified, and access tokens are refreshed shortly before they expire, including during a long `dtm host`. Whether the service accepts third-party Entra apps is still unverified.
- **Azure CLI:** `dtm login --azure-cli` uses the account `az login` signed in to, with no app registration. It works only if the service accepts Azure CLI tokens for its API.

Tokens are kept in the OS credential store (Windows Credential Manager, macOS Keychain, Linux Secret Service), never in a file. A locked or missing keyring makes sign-in fail rather than fall back to plain text. The config directory (`$DTM_HOME`, `%APPDATA%\devtunnel-sidecar`, `$XDG_CONFIG_HOME/devtunnel-sidecar` or `~/.config/devtunnel-sidecar`, checked in that order) holds `session.json` (provider, tenant and account IDs) and a private `locks/` directory. A `credentials.json` from sidecar 0.1 is migrated on first use (GitHub) or removed with a prompt to sign in again (Microsoft).

## Commands

| Command | What it does |
| --- | --- |
| `dtm login [--provider github\|microsoft\|azure-cli] [--client-id ID] [--tenant ID\|consumers] [--device] [--open-with PROGRAM]` | Sign in (see [Sign in](#sign-in)) |
| `dtm logout`, `dtm status` | Forget or show the signed-in account |
| `dtm ui [--port N] [--no-open]` | Local web page: sign in, manage and host tunnels, show a tunnel as a QR code (see [UI](#ui)) |
| `dtm list` | Your tunnels across all clusters |
| `dtm show <tunnel>` | One tunnel with its ports and public URLs |
| `dtm create <tunnel>` | Create a private tunnel (fails if it exists) |
| `dtm delete <tunnel>` | Delete a tunnel |
| `dtm port list\|add\|delete <tunnel> [-p N] [--protocol http]` | Manage ports |
| `dtm token <tunnel> [--scopes connect,host]` | Issue tunnel access tokens (JWTs) |
| `dtm url <tunnel> -p N` | Public web URL for a port |
| `dtm host <tunnel> [-p N ...] [--protocol http]` | Host the tunnel: forward relay connections to `127.0.0.1:N` until Ctrl+C |
| `dtm connect <tunnel> [-p N ...]` | Connect as a client: forward the tunnel's ports to `127.0.0.1:N` until Ctrl+C |

`host` and `connect` reconnect on their own, with backoff from 1 s up to 60 s. They fetch a fresh tunnel token on every reconnect and stop on errors that retrying won't fix (signed out, access revoked, tunnel deleted). With `--json` they print one event per line: `connecting`, `connected` (with ports and public URLs or local addresses), `disconnected` (with reason and `retryInMs`) and `stopped`. On exit, `host` removes its endpoint from the tunnel.

`<tunnel>` is `id` or `id.cluster` (for example `my-box.usw2`). Without a cluster, `dtm` looks the tunnel up. Add `--json` to any command for machine-readable output. Errors are then printed on stderr as `{"error", "kind"}`. `--service-uri` or `DTM_SERVICE_URI` points at another service.

A `connect` token lets scripts reach a private tunnel's web URL without a browser sign-in. Send it as `X-Tunnel-Authorization: tunnel <token>`. Tokens last about 24 hours.

## UI

`dtm ui` serves a small page on `127.0.0.1` and opens it in your browser; Ctrl+C stops it (and any tunnel it hosts). The page signs in with any provider, lists your tunnels with their ports and public URLs, creates and deletes tunnels and ports, hosts a tunnel from this machine (Host here / Stop hosting), and shows a tunnel as a QR code.

Only the page's own tab can use it: `/api/*` calls need the one-time key from the URL fragment (`#key=…`, never sent to the server in the page request or in referrers), and requests must name the loopback host, which blocks other local apps, other websites and DNS rebinding. The page has a strict Content Security Policy.

**QR code.** Show QR mints a `connect`-scope tunnel token on this computer and encodes, as JSON:

```json
{"kind":"devtunnel-connect","v":1,"tunnel":"id.cluster","url":"https://<code>-<port>.<cluster>.devtunnels.ms/","token":"<connect token>","expiresAt":1797220000}
```

A scanning app sends `X-Tunnel-Authorization: tunnel <token>` to `url` and never signs in to Dev Tunnels itself. The token lasts about a day (`expiresAt`, seconds since the epoch); New code mints a fresh one. Anyone holding the code can reach the tunnel until then. The `ui` feature (in the default `cli` feature) holds the server and QR dependencies; the library exposes it as `devtunnel_sidecar::ui`.

## Testing

`cargo test` needs no network or account. Besides the unit tests:

- `tests/auth_flow.rs` runs sign-in through auth-sdk with a fake identity provider and an in-memory secret store, including the 0.1 credential migration. `tests/management_api.rs` runs the REST client against a mock HTTP server.
- `tests/relay_mock.rs` runs `host` and `connect` end to end against a mock service and a mock relay (a local WebSocket server speaking SSH, like the real relay). It checks that the right tunnel token reaches the endpoint update and the relay, the relay subprotocols and host id header, reconnect with a freshly issued token after the relay drops, endpoint removal on exit, the client's host-key check, and bytes making the round trip from a local port through a `direct-tcpip` channel. It cannot cover the host's data path, because the real relay opens a custom SSH channel type that the mock's SSH server can't, so that part is in the manual test below.

A loopback `--service-uri` (such as `http://localhost:8080`) also turns off the proxy for the relay, so `dtm` can run against a local mock.

### Manual test against the real service

Use the built-in GitHub login (see [Sign in](#sign-in)), and ideally a second machine for step 6.

1. `cargo build --release`, then put `target/release` on `PATH`.
2. `dtm login` and approve the code at github.com/login/device. `dtm status` shows the account and provider.
3. `dtm create dtm-test-<something>`, then `dtm port add dtm-test-<something> -p 8000 --protocol http`. `dtm list` and `dtm show` should both show it.
4. Start something on port 8000, for example `python3 -m http.server 8000`. Then run `dtm --json host dtm-test-<something> -p 8000` and leave it running. Expect `connecting` and then `connected` with the public URL.
5. Open the public URL in a browser signed in to the same GitHub account; you should see the directory listing. Without a browser: `curl -H "X-Tunnel-Authorization: tunnel $(dtm token dtm-test-<something>)" -H "X-Tunnel-Skip-AntiPhishing-Page: true" <url>`.
6. On another machine (port 8000 is taken on this one), sign in the same way, then run `dtm connect dtm-test-<something> -p 8000` and `curl http://127.0.0.1:8000/`.
7. Reconnect: turn Wi-Fi off for about 30 seconds while `host` runs, then turn it back on. Expect `disconnected` with a retry delay, then `connected` again with no restart.
8. Ctrl+C the host. It prints `stopped` and removes its endpoint, so a `dtm connect` now reports that no host is connected. Then `dtm delete dtm-test-<something>` and `dtm logout`.

## Layout

- `src/auth.rs`: Dev Tunnels sign-in on top of auth-sdk: app IDs, scopes, header formats, `Accounts` (sign in/out) and `Authenticator` (a fresh header per request).
- `src/ui.rs`, `src/ui.html`: `dtm ui`, the local page and its JSON API.
- `src/store.rs`: the session file (atomic write, owner-only on Unix) and auth-sdk's lock directory.
- `src/api.rs`: the management REST client: cluster routing, `api-version`, tunnels, ports, endpoints, tokens, and error mapping.
- `src/contracts.rs`: the service's JSON contracts. Unknown fields are kept.
- `src/jwt.rs`: unverified reading of token claims (`exp`, scopes) for refresh and logs.
- `src/tunnel_ref.rs`: `id[.cluster]` parsing.
- `src/relay.rs`: `host` and `connect` over the SDK relay, plus the reconnect supervisor (unit-tested with a paused clock).
- `tests/`: tests against a local mock service and mock relay. No network or account needed.
