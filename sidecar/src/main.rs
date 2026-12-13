//! `dtm`: command-line front end for the devtunnel sidecar.

use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use devtunnel_sidecar::api::{self, Auth, GetOptions, ManagementClient};
use devtunnel_sidecar::auth::{Accounts, MicrosoftFlow, Provider, SignInPrompt, resolve_tenant};
use devtunnel_sidecar::contracts::Tunnel;
use devtunnel_sidecar::relay::{self, RelayEvent};
use devtunnel_sidecar::store::SessionStore;
use devtunnel_sidecar::tunnel_ref::TunnelRef;
use devtunnel_sidecar::{Error, Result, jwt};
use serde_json::json;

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
    /// Sign in with GitHub, Microsoft or the Azure CLI.
    Login(LoginArgs),
    /// Forget the stored credential.
    Logout,
    /// Open a local web page to sign in, manage and host tunnels, and show QR codes.
    Ui {
        /// Local port for the page (default: any free port).
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Print the page URL without opening a browser.
        #[arg(long)]
        no_open: bool,
    },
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
    /// Shortcut for `--provider azure-cli`: use the account `az` is signed in to.
    #[arg(long, conflicts_with_all = ["provider", "client_id", "tenant", "device", "open_with"])]
    azure_cli: bool,
    /// OAuth client ID override (also DTM_GITHUB_CLIENT_ID / DTM_ENTRA_CLIENT_ID).
    /// GitHub defaults to the Dev Tunnels service app; Microsoft requires an ID.
    #[arg(long)]
    client_id: Option<String>,
    /// Microsoft only: your tenant ID, or `consumers` for a personal Microsoft account.
    #[arg(long, env = "DTM_ENTRA_TENANT_ID")]
    tenant: Option<String>,
    /// Microsoft only: sign in with a device code instead of a browser redirect.
    #[arg(long)]
    device: bool,
    /// Microsoft browser sign-in: open the URL with this program (for example a
    /// browser's path or name) instead of only printing it.
    #[arg(long, value_name = "PROGRAM")]
    open_with: Option<std::ffi::OsString>,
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
    let accounts = Accounts::new(SessionStore::default_location()?);
    let json_output = cli.json;
    match cli.command {
        Command::Login(args) => login(&accounts, args, json_output).await,
        Command::Logout => {
            let removed = accounts.sign_out().await?;
            print_out(json_output, json!({ "signedOut": removed }), || {
                if removed {
                    "Signed out.".into()
                } else {
                    "Not signed in.".into()
                }
            });
            Ok(())
        }
        Command::Ui { port, no_open } => {
            let ui = devtunnel_sidecar::ui::Ui::bind(accounts, cli.service_uri, port).await?;
            let url = ui.url();
            if json_output {
                println!("{}", json!({ "event": "listening", "url": url }));
            } else {
                eprintln!("dtm ui is running at:\n{url}\nPress Ctrl+C to stop.");
            }
            if !no_open && let Err(e) = open_browser(&url) {
                eprintln!("could not open a browser ({e}); open the URL above");
            }
            ui.serve(ctrl_c()).await
        }
        Command::Status => {
            let session = accounts.session()?;
            let value = match &session {
                None => json!({ "signedIn": false }),
                Some(s) => json!({
                    "signedIn": true,
                    "provider": s.provider,
                    "tenantId": s.tenant_id,
                    "accountId": s.account_id,
                    "expiresAt": s.expires_at,
                    "canRefresh": s.provider != Provider::Github,
                }),
            };
            print_out(json_output, value, || match &session {
                None => "Not signed in.".into(),
                Some(s) => match (&s.tenant_id, &s.account_id) {
                    (Some(t), Some(a)) => {
                        format!("Signed in with {:?} (account {a}, tenant {t}).", s.provider)
                    }
                    _ => format!("Signed in with {:?}.", s.provider),
                },
            });
            Ok(())
        }
        command => {
            let client = signed_in_client(&accounts, cli.service_uri)?;
            run_tunnel_command(&client, command, json_output).await
        }
    }
}

async fn login(accounts: &Accounts, args: LoginArgs, json_output: bool) -> Result<()> {
    let provider = if args.azure_cli {
        Provider::AzureCli
    } else {
        args.provider
    };
    let open_with = args.open_with;
    let show = move |prompt: &SignInPrompt| {
        if json_output {
            println!("{}", json!({ "event": "signInPrompt", "prompt": prompt }));
        }
        match prompt {
            SignInPrompt::DeviceCode {
                verification_uri,
                user_code,
                ..
            } => {
                if !json_output {
                    eprintln!("To sign in, open {verification_uri} and enter the code {user_code}");
                }
            }
            SignInPrompt::Browser { url } => {
                if !json_output {
                    eprintln!("To sign in, open this URL in a browser:\n{url}");
                }
                if let Some(program) = &open_with
                    && let Err(e) = std::process::Command::new(program).arg(url).spawn()
                {
                    eprintln!("could not start {}: {e}", program.to_string_lossy());
                }
            }
        }
    };
    let session = match provider {
        Provider::Github => {
            let client_id = provider
                .resolve_client_id(args.client_id, std::env::var(provider.client_id_env()).ok())?;
            accounts
                .sign_in_github(client_id, show, &tokio_util::sync::CancellationToken::new())
                .await?
        }
        Provider::Microsoft => {
            let client_id = provider
                .resolve_client_id(args.client_id, std::env::var(provider.client_id_env()).ok())?;
            let tenant = args.tenant.ok_or_else(|| {
                Error::Invalid(
                    "pass --tenant <tenant-id> (or `consumers` for a personal Microsoft account)"
                        .into(),
                )
            })?;
            let flow = if args.device {
                MicrosoftFlow::DeviceCode
            } else {
                MicrosoftFlow::Browser
            };
            accounts
                .sign_in_microsoft(client_id, resolve_tenant(&tenant)?, flow, show)
                .await?
        }
        Provider::AzureCli => accounts.sign_in_azure_cli().await?,
    };
    print_out(
        json_output,
        json!({ "event": "signedIn", "provider": session.provider, "accountId": session.account_id }),
        || "Signed in.".into(),
    );
    Ok(())
}

/// A management client for the stored user. Each request asks auth-sdk for a
/// current token, so Microsoft tokens are refreshed as they near expiry.
fn signed_in_client(accounts: &Accounts, base: Option<url::Url>) -> Result<ManagementClient> {
    let auth = Auth::UserToken(std::sync::Arc::new(accounts.authenticator()?));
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
        Command::Login(_) | Command::Logout | Command::Status | Command::Ui { .. } => {
            unreachable!("handled in run")
        }
    }
    Ok(())
}

/// Opens `url` in the default browser.
fn open_browser(url: &str) -> std::io::Result<()> {
    let mut command = if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else if cfg!(windows) {
        // `start` would read `&` in the URL as a command separator; this does not.
        let mut c = std::process::Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    } else {
        std::process::Command::new("xdg-open")
    };
    command.arg(url).spawn().map(|_| ())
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
