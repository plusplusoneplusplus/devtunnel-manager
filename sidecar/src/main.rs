//! `dtm`: command-line front end for the devtunnel sidecar.

use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use devtunnel_sidecar::api::{self, Auth, GetOptions, ManagementClient};
use devtunnel_sidecar::auth::{DeviceCodeFlow, Provider, now_secs};
use devtunnel_sidecar::contracts::Tunnel;
use devtunnel_sidecar::relay::{self, RelayEvent};
use devtunnel_sidecar::store::{Credential, CredentialStore};
use devtunnel_sidecar::tunnel_ref::TunnelRef;
use devtunnel_sidecar::{Error, Result, jwt};
use serde_json::json;

/// Refresh a user token this many seconds before it expires.
const REFRESH_MARGIN_SECS: u64 = 300;

#[derive(Parser)]
#[command(
    name = "dtm",
    version,
    about = "Standalone Microsoft Dev Tunnels client"
)]
struct Cli {
    /// Tunnel service URI (defaults to production).
    #[arg(long, global = true, env = "DTM_SERVICE_URI")]
    service_uri: Option<url::Url>,

    /// Print machine-readable JSON instead of text.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Sign in with a device code.
    Login(LoginArgs),
    /// Forget the stored credential.
    Logout,
    /// Show who is signed in.
    Status,
    /// List your tunnels.
    List,
    /// Show one tunnel with its ports and endpoints.
    Show { tunnel: TunnelRef },
    /// Create a tunnel with this ID (private: no anonymous access).
    Create { tunnel: TunnelRef },
    /// Delete a tunnel.
    Delete { tunnel: TunnelRef },
    /// Manage a tunnel's ports.
    #[command(subcommand)]
    Port(PortCommand),
    /// Issue tunnel access tokens, for example a `connect` token.
    Token {
        tunnel: TunnelRef,
        /// Comma-separated scopes: connect, host, manage, manage:ports, inspect.
        #[arg(long, value_delimiter = ',', default_value = "connect")]
        scopes: Vec<String>,
    },
    /// Print the public web URL for a port.
    Url {
        tunnel: TunnelRef,
        #[arg(short, long)]
        port: u16,
    },
    /// Host the tunnel: forward relay connections to local ports until Ctrl+C.
    Host {
        tunnel: TunnelRef,
        /// Local port to expose (repeatable). Default: every port on the tunnel.
        #[arg(short, long = "port")]
        ports: Vec<u16>,
        /// Protocol for ports this adds: auto, http or https.
        #[arg(long)]
        protocol: Option<String>,
    },
    /// Connect as a client: forward the tunnel's ports to 127.0.0.1 until Ctrl+C.
    Connect {
        tunnel: TunnelRef,
        /// Remote port to forward (repeatable). Default: every port on the tunnel.
        #[arg(short, long = "port")]
        ports: Vec<u16>,
    },
}

#[derive(Args)]
struct LoginArgs {
    /// Identity provider.
    #[arg(long, value_enum, default_value = "github")]
    provider: Provider,
    /// OAuth client ID of your registered app. Defaults to
    /// DTM_GITHUB_CLIENT_ID or DTM_ENTRA_CLIENT_ID.
    #[arg(long)]
    client_id: Option<String>,
}

#[derive(Subcommand)]
enum PortCommand {
    /// List ports.
    List { tunnel: TunnelRef },
    /// Add a port.
    Add {
        tunnel: TunnelRef,
        #[arg(short, long)]
        port: u16,
        /// auto, http or https.
        #[arg(long)]
        protocol: Option<String>,
    },
    /// Remove a port.
    Delete {
        tunnel: TunnelRef,
        #[arg(short, long)]
        port: u16,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let json_output = cli.json;
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            if json_output {
                eprintln!(
                    "{}",
                    json!({ "error": e.to_string(), "kind": error_kind(&e) })
                );
            } else {
                eprintln!("error: {e}");
            }
            ExitCode::FAILURE
        }
    }
}

fn error_kind(e: &Error) -> &'static str {
    match e {
        Error::NotSignedIn => "not-signed-in",
        Error::Auth(_) => "auth",
        Error::Service(s) if s.is_unauthorized() || s.is_forbidden() => "unauthorized",
        Error::Service(s) if s.is_not_found() => "not-found",
        Error::Service(s) if s.is_conflict() => "conflict",
        Error::Service(_) => "service",
        Error::Http(_) => "network",
        Error::Invalid(_) => "invalid",
        Error::Io(_) | Error::Json(_) => "local",
    }
}

async fn run(cli: Cli) -> Result<()> {
    let store = CredentialStore::default_location()?;
    let json_output = cli.json;
    match cli.command {
        Command::Login(args) => login(&store, args, json_output).await,
        Command::Logout => {
            let removed = store.clear()?;
            print_out(json_output, json!({ "signedOut": removed }), || {
                if removed {
                    "Signed out.".into()
                } else {
                    "Not signed in.".into()
                }
            });
            Ok(())
        }
        Command::Status => {
            let cred = store.load()?;
            let value = match &cred {
                None => json!({ "signedIn": false }),
                Some(c) => json!({
                    "signedIn": true,
                    "provider": c.provider,
                    "expiresAt": c.expires_at,
                    "canRefresh": c.refresh_token.is_some(),
                }),
            };
            print_out(json_output, value, || match &cred {
                None => "Not signed in.".into(),
                Some(c) => format!("Signed in with {:?}.", c.provider),
            });
            Ok(())
        }
        command => {
            let client = signed_in_client(&store, cli.service_uri).await?;
            run_tunnel_command(&client, command, json_output).await
        }
    }
}

async fn login(store: &CredentialStore, args: LoginArgs, json_output: bool) -> Result<()> {
    let client_id = args
        .client_id
        .or_else(|| std::env::var(args.provider.client_id_env()).ok())
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            Error::Invalid(format!(
                "no OAuth client ID: pass --client-id or set {}",
                args.provider.client_id_env()
            ))
        })?;
    let flow = DeviceCodeFlow::new(args.provider, client_id);
    let credential = flow
        .sign_in(|prompt| {
            if json_output {
                println!("{}", json!({ "event": "deviceCode", "prompt": prompt }));
            } else {
                eprintln!(
                    "To sign in, open {} and enter the code {}",
                    prompt.verification_uri, prompt.user_code
                );
            }
        })
        .await?;
    store.save(&credential)?;
    print_out(
        json_output,
        json!({ "event": "signedIn", "provider": credential.provider }),
        || "Signed in.".into(),
    );
    Ok(())
}

/// A management client for the stored user, refreshing an expiring Entra token first.
async fn signed_in_client(
    store: &CredentialStore,
    base: Option<url::Url>,
) -> Result<ManagementClient> {
    let mut cred: Credential = store.load()?.ok_or(Error::NotSignedIn)?;
    let expiring = cred
        .expires_at
        .is_some_and(|exp| exp <= now_secs() + REFRESH_MARGIN_SECS);
    if expiring {
        if cred.refresh_token.is_none() {
            return Err(Error::NotSignedIn);
        }
        cred = DeviceCodeFlow::new(cred.provider, cred.client_id.clone())
            .refresh(&cred)
            .await?;
        store.save(&cred)?;
    }
    let auth = Auth::User(cred.authorization_header());
    Ok(match base {
        Some(base) => ManagementClient::with_base(base, auth),
        None => ManagementClient::new(auth),
    })
}

async fn run_tunnel_command(
    client: &ManagementClient,
    command: Command,
    json_output: bool,
) -> Result<()> {
    match command {
        Command::List => {
            let tunnels = client.list_tunnels().await?;
            print_out(json_output, json!(tunnels), || {
                if tunnels.is_empty() {
                    return "No tunnels.".into();
                }
                tunnels
                    .iter()
                    .map(|t| {
                        let ports: Vec<String> =
                            t.ports.iter().map(|p| p.port_number.to_string()).collect();
                        format!("{}  ports: [{}]", t.display_id(), ports.join(", "))
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        }
        Command::Show { tunnel } => {
            let tunnel = client.resolve(&tunnel).await?;
            let t = client
                .get_tunnel(
                    &tunnel,
                    &GetOptions {
                        include_ports: true,
                        token_scopes: Vec::new(),
                    },
                )
                .await?;
            print_out(json_output, json!(t), || describe_tunnel(&t));
        }
        Command::Create { tunnel } => {
            let t = client.create_tunnel(&tunnel).await?;
            print_out(json_output, json!(t), || {
                format!("Created {}.", t.display_id())
            });
        }
        Command::Delete { tunnel } => {
            let tunnel = client.resolve(&tunnel).await?;
            let deleted = client.delete_tunnel(&tunnel).await?;
            print_out(json_output, json!({ "deleted": deleted }), || {
                if deleted {
                    format!("Deleted {tunnel}.")
                } else {
                    format!("{tunnel} did not exist.")
                }
            });
        }
        Command::Port(PortCommand::List { tunnel }) => {
            let tunnel = client.resolve(&tunnel).await?;
            let ports = client.list_ports(&tunnel).await?;
            print_out(json_output, json!(ports), || {
                ports
                    .iter()
                    .map(|p| {
                        format!(
                            "{} {}",
                            p.port_number,
                            p.protocol.as_deref().unwrap_or("auto")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        }
        Command::Port(PortCommand::Add {
            tunnel,
            port,
            protocol,
        }) => {
            let tunnel = client.resolve(&tunnel).await?;
            let p = client
                .create_port(&tunnel, port, protocol.as_deref())
                .await?;
            print_out(json_output, json!(p), || {
                format!("Added port {port} to {tunnel}.")
            });
        }
        Command::Port(PortCommand::Delete { tunnel, port }) => {
            let tunnel = client.resolve(&tunnel).await?;
            let deleted = client.delete_port(&tunnel, port).await?;
            print_out(json_output, json!({ "deleted": deleted }), || {
                if deleted {
                    format!("Removed port {port}.")
                } else {
                    format!("Port {port} did not exist.")
                }
            });
        }
        Command::Token { tunnel, scopes } => {
            let tunnel = client.resolve(&tunnel).await?;
            let tokens = client.issue_tokens(&tunnel, &scopes).await?;
            let value: serde_json::Map<String, serde_json::Value> = tokens
                .iter()
                .map(|(scope, token)| {
                    (scope.clone(), json!({ "token": token, "expiresAt": jwt::parse(token).and_then(|c| c.expires_at) }))
                })
                .collect();
            print_out(json_output, json!(value), || {
                tokens
                    .iter()
                    .map(|(scope, token)| format!("{scope}: {token}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        }
        Command::Url { tunnel, port } => {
            let tunnel = client.resolve(&tunnel).await?;
            let url = client.port_url(&tunnel, port).await?.ok_or_else(|| {
                Error::Invalid(format!(
                    "no public URL for port {port}; add the port and host the tunnel first"
                ))
            })?;
            print_out(json_output, json!({ "url": url }), || url.clone());
        }
        Command::Host {
            tunnel,
            ports,
            protocol,
        } => {
            let tunnel = client.resolve(&tunnel).await?;
            let options = relay::HostOptions {
                tunnel,
                ports,
                protocol,
            };
            relay::host(client, options, |e| print_event(json_output, &e), ctrl_c()).await?;
        }
        Command::Connect { tunnel, ports } => {
            let tunnel = client.resolve(&tunnel).await?;
            relay::connect(
                client,
                &tunnel,
                ports,
                |e| print_event(json_output, &e),
                ctrl_c(),
            )
            .await?;
        }
        Command::Login(_) | Command::Logout | Command::Status => unreachable!("handled in run"),
    }
    Ok(())
}

async fn ctrl_c() {
    // If the handler cannot be installed, run until killed.
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Relay progress: JSON lines on stdout with `--json`, else text on stderr.
fn print_event(json_output: bool, event: &RelayEvent) {
    if json_output {
        println!("{}", serde_json::to_string(event).unwrap_or_default());
        return;
    }
    match event {
        RelayEvent::Connecting { attempt } if *attempt > 1 => {
            eprintln!("Connecting (attempt {attempt})...")
        }
        RelayEvent::Connecting { .. } => eprintln!("Connecting..."),
        RelayEvent::Connected { ports } => {
            eprintln!("Connected. Press Ctrl+C to stop.");
            for p in ports {
                eprintln!("  port {} -> {}", p.port, p.address);
            }
        }
        RelayEvent::Disconnected {
            reason,
            retry_in_ms,
        } => {
            eprintln!(
                "Disconnected: {reason}. Retrying in {:.1}s.",
                *retry_in_ms as f64 / 1000.0
            )
        }
        RelayEvent::Stopped => eprintln!("Stopped."),
    }
}

fn describe_tunnel(t: &Tunnel) -> String {
    let mut lines = vec![format!("Tunnel {}", t.display_id())];
    for p in &t.ports {
        let url = api::public_port_url(t, p.port_number).unwrap_or_default();
        lines.push(format!(
            "  port {} {} {}",
            p.port_number,
            p.protocol.as_deref().unwrap_or("auto"),
            url
        ));
    }
    lines.push(format!("  host connections: {}", t.endpoints.len()));
    lines.join("\n")
}

fn print_out(json_output: bool, value: serde_json::Value, text: impl FnOnce() -> String) {
    if json_output {
        println!("{}", api::to_json(&value));
    } else {
        println!("{}", text());
    }
}
