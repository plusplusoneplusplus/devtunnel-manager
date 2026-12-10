# devtunnel-sidecar (`dtm`)

A standalone Rust client for [Microsoft Dev Tunnels](https://learn.microsoft.com/azure/developer/dev-tunnels/overview). It talks to the Dev Tunnels service directly instead of running the `devtunnel` CLI. It is separate from the Node library in this repo, which still drives the `devtunnel` executable.

Status: sign-in and the management API work. Hosting and connecting through the relay come next, using the relay from Microsoft's MIT-licensed [dev-tunnels Rust SDK](https://github.com/microsoft/dev-tunnels/tree/main/rs).

## Build

```sh
cd sidecar
cargo build --release   # binary: target/release/dtm
cargo test
```

Rust 1.88 or newer. TLS uses rustls, so there is no OpenSSL dependency.

## Sign in

The service accepts a GitHub token (`Authorization: github …`) or a Microsoft Entra token (`Authorization: Bearer …`). `dtm` gets one with the OAuth device-code flow. It has **no built-in OAuth client ID**: register your own app and pass its ID. Reusing Microsoft's or another product's client ID would impersonate that product.

- **GitHub:** create an OAuth app (Settings → Developer settings → OAuth Apps), and enable Device Flow. Then run `DTM_GITHUB_CLIENT_ID=<id> dtm login`.
- **Microsoft Entra:** register a public-client app with the Dev Tunnels API permission. Then run `DTM_ENTRA_CLIENT_ID=<id> dtm login --provider microsoft`. Whether the service accepts third-party Entra apps is still unverified.

The credential is stored in `credentials.json`, which is owner-only on Unix. The file lives under `$DTM_HOME`, `%APPDATA%\devtunnel-sidecar`, `$XDG_CONFIG_HOME/devtunnel-sidecar` or `~/.config/devtunnel-sidecar`, checked in that order. An Entra token is refreshed automatically five minutes before it expires.

## Commands

| Command | What it does |
| --- | --- |
| `dtm login [--provider github\|microsoft] [--client-id ID]` | Device-code sign-in |
| `dtm logout`, `dtm status` | Forget or show the stored credential |
| `dtm list` | Your tunnels across all clusters |
| `dtm show <tunnel>` | One tunnel with its ports and public URLs |
| `dtm create <tunnel>` | Create a private tunnel (fails if it exists) |
| `dtm delete <tunnel>` | Delete a tunnel |
| `dtm port list\|add\|delete <tunnel> [-p N] [--protocol http]` | Manage ports |
| `dtm token <tunnel> [--scopes connect,host]` | Issue tunnel access tokens (JWTs) |
| `dtm url <tunnel> -p N` | Public web URL for a port |

`<tunnel>` is `id` or `id.cluster` (for example `my-box.usw2`). Without a cluster, `dtm` looks the tunnel up. Add `--json` to any command for machine-readable output. Errors are then printed on stderr as `{"error", "kind"}`. `--service-uri` or `DTM_SERVICE_URI` points at another service.

A `connect` token lets scripts reach a private tunnel's web URL without a browser sign-in. Send it as `X-Tunnel-Authorization: tunnel <token>`. Tokens last about 24 hours.

## Layout

- `src/auth.rs`: device-code flow and refresh (RFC 8628) for GitHub and Entra.
- `src/store.rs`: the credential file (atomic write, owner-only on Unix).
- `src/api.rs`: the management REST client: cluster routing, `api-version`, tunnels, ports, endpoints, tokens, and error mapping.
- `src/contracts.rs`: the service's JSON contracts. Unknown fields are kept.
- `src/jwt.rs`: unverified reading of token claims (`exp`, scopes) for refresh and logs.
- `src/tunnel_ref.rs`: `id[.cluster]` parsing.
- `tests/`: HTTP-level tests against a local mock server. No network or account needed.
