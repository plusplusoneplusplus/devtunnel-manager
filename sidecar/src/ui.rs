//! `dtm ui`: a local web page for signing in, managing tunnels, hosting them
//! and showing a tunnel as a QR code a phone can scan.
//!
//! The server binds `127.0.0.1` only. The page itself is static; every
//! `/api/*` call must carry the one-time key from the page URL's fragment in
//! an `X-Dtm-Key` header, and every request must name the loopback host, so
//! other local apps and web pages (including DNS-rebinding ones) can't drive it.
//!
//! The QR code holds a connect-scope tunnel token minted here. The phone uses
//! it as `X-Tunnel-Authorization: tunnel <token>` and never signs in to Dev
//! Tunnels itself; the code stops working when the token expires.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::api::{self, Auth, GetOptions, ManagementClient};
use crate::auth::{Accounts, MicrosoftFlow, Provider, SignInPrompt, now_secs, resolve_tenant};
use crate::contracts::{Tunnel, scopes};
use crate::relay::{self, HostOptions, PortInfo, RelayEvent};
use crate::tunnel_ref::TunnelRef;
use crate::{Error, Result, jwt};

const PAGE: &str = include_str!("ui.html");
const KEY_HEADER: &str = "x-dtm-key";
/// Kind tag at the start of every QR payload.
pub const QR_KIND: &str = "devtunnel-connect";

/// A random 256-bit key, hex encoded.
pub fn new_key() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What the QR code encodes, as compact JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectCode {
    /// Always [`QR_KIND`].
    pub kind: String,
    /// Format version.
    pub v: u32,
    /// `id.cluster`.
    pub tunnel: String,
    /// Public web URL of the chosen port.
    pub url: String,
    /// Connect-scope tunnel token; send as `X-Tunnel-Authorization: tunnel <token>`.
    pub token: String,
    /// Token expiry, seconds since the Unix epoch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

impl ConnectCode {
    pub fn to_text(&self) -> String {
        serde_json::to_string(self).expect("plain struct")
    }
}

/// An SVG QR code for `text`.
pub fn qr_svg(text: &str) -> Result<String> {
    let code = qrcode::QrCode::with_error_correction_level(text, qrcode::EcLevel::L)
        .map_err(|e| Error::Invalid(format!("cannot make a QR code: {e}")))?;
    Ok(code
        .render::<qrcode::render::svg::Color>()
        .min_dimensions(320, 320)
        .quiet_zone(true)
        .build())
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase", tag = "state")]
enum LoginState {
    #[default]
    Idle,
    Starting,
    Waiting {
        prompt: SignInPrompt,
    },
    Failed {
        error: String,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct HostStatus {
    /// connecting, connected, disconnected, stopped or failed.
    state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    ports: Vec<PortInfo>,
}

struct HostTask {
    stop: CancellationToken,
    status: HostStatus,
}

struct Inner {
    accounts: Accounts,
    base: Option<url::Url>,
    key: String,
    allowed_hosts: Vec<String>,
    login: Mutex<(LoginState, Option<CancellationToken>)>,
    client: Mutex<Option<ManagementClient>>,
    hosts: Mutex<HashMap<String, HostTask>>,
}

type Shared = Arc<Inner>;

/// A running UI server.
pub struct Ui {
    inner: Shared,
    listener: TcpListener,
}

impl Ui {
    /// Binds `127.0.0.1:<port>` (0 picks a free port).
    pub async fn bind(accounts: Accounts, base: Option<url::Url>, port: u16) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port)).await?;
        let port = listener.local_addr()?.port();
        Ok(Self {
            inner: Arc::new(Inner {
                accounts,
                base,
                key: new_key(),
                allowed_hosts: vec![format!("127.0.0.1:{port}"), format!("localhost:{port}")],
                login: Mutex::default(),
                client: Mutex::default(),
                hosts: Mutex::default(),
            }),
            listener,
        })
    }

    /// The page URL, key included (in the fragment, so it never reaches logs or referrers).
    pub fn url(&self) -> String {
        format!(
            "http://{}/#key={}",
            self.inner.allowed_hosts[0], self.inner.key
        )
    }

    /// Serves until `shutdown` resolves, then stops every tunnel it hosts.
    pub async fn serve(self, shutdown: impl Future<Output = ()> + Send + 'static) -> Result<()> {
        let inner = self.inner.clone();
        axum::serve(self.listener, router(self.inner))
            .with_graceful_shutdown(shutdown)
            .await?;
        stop_all_hosts(&inner).await;
        Ok(())
    }
}

fn router(inner: Shared) -> Router {
    let api = Router::new()
        .route("/status", get(status))
        .route("/login", post(login))
        .route("/login/cancel", post(cancel_login))
        .route("/logout", post(logout))
        .route("/tunnels", get(list_tunnels).post(create_tunnel))
        .route("/tunnels/{tunnel}", axum::routing::delete(delete_tunnel))
        .route("/tunnels/{tunnel}/ports", post(add_port))
        .route(
            "/tunnels/{tunnel}/ports/{port}",
            axum::routing::delete(remove_port),
        )
        .route("/tunnels/{tunnel}/host", post(start_host).delete(stop_host))
        .route("/tunnels/{tunnel}/qr", post(make_qr))
        .layer(middleware::from_fn_with_state(inner.clone(), require_key));
    Router::new()
        .route("/", get(page))
        .nest("/api", api)
        .layer(middleware::from_fn_with_state(inner.clone(), require_host))
        .with_state(inner)
}

/// Blocks DNS rebinding: the Host header must be our loopback address.
async fn require_host(
    State(inner): State<Shared>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let ok = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|h| inner.allowed_hosts.iter().any(|a| a == h));
    if !ok {
        return (StatusCode::FORBIDDEN, "wrong host").into_response();
    }
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

/// API calls need the one-time key. A custom header also forces a CORS
/// preflight, which this server never answers, so other origins can't call it.
async fn require_key(
    State(inner): State<Shared>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let given = req
        .headers()
        .get(KEY_HEADER)
        .map(|v| v.as_bytes())
        .unwrap_or_default();
    if !constant_time_eq(given, inner.key.as_bytes()) {
        return api_error(StatusCode::UNAUTHORIZED, "bad or missing key", "key");
    }
    next.run(req).await
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn page() -> impl IntoResponse {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
             img-src data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
    );
    (headers, PAGE)
}

fn api_error(status: StatusCode, message: &str, kind: &str) -> Response {
    (status, Json(json!({ "error": message, "kind": kind }))).into_response()
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, kind) = match &self {
            Error::NotSignedIn => (StatusCode::UNAUTHORIZED, "not-signed-in"),
            Error::Invalid(_) => (StatusCode::BAD_REQUEST, "invalid"),
            Error::Auth(_) => (StatusCode::BAD_REQUEST, "auth"),
            Error::Service(s) if s.is_not_found() => (StatusCode::NOT_FOUND, "not-found"),
            Error::Service(s) if s.is_conflict() => (StatusCode::CONFLICT, "conflict"),
            Error::Service(s) if s.is_unauthorized() || s.is_forbidden() => {
                (StatusCode::FORBIDDEN, "unauthorized")
            }
            Error::Service(_) | Error::Http(_) => (StatusCode::BAD_GATEWAY, "service"),
            Error::Io(_) | Error::Json(_) => (StatusCode::INTERNAL_SERVER_ERROR, "local"),
        };
        api_error(status, &self.to_string(), kind)
    }
}

type ApiResult = std::result::Result<Json<Value>, Error>;

fn client(inner: &Inner) -> Result<ManagementClient> {
    let mut cached = inner.client.lock().expect("client lock");
    if let Some(c) = cached.as_ref() {
        return Ok(c.clone());
    }
    let auth = Auth::UserToken(Arc::new(inner.accounts.authenticator()?));
    let c = match &inner.base {
        Some(base) => ManagementClient::with_base(base.clone(), auth),
        None => ManagementClient::new(auth),
    };
    *cached = Some(c.clone());
    Ok(c)
}

fn parse_tunnel(raw: &str) -> Result<TunnelRef> {
    raw.parse()
}

async fn status(State(inner): State<Shared>) -> ApiResult {
    let session = inner.accounts.session()?;
    let login = inner.login.lock().expect("login lock").0.clone();
    Ok(Json(json!({ "session": session, "login": login })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginBody {
    provider: Provider,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    tenant: Option<String>,
    #[serde(default)]
    device: bool,
}

async fn login(State(inner): State<Shared>, Json(body): Json<LoginBody>) -> ApiResult {
    // Validate up front so mistakes show at once instead of as a failed state.
    let client_id = match body.provider {
        Provider::AzureCli => None,
        p => Some(
            p.resolve_client_id(
                body.client_id
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.trim().to_string()),
                std::env::var(p.client_id_env()).ok(),
            )?,
        ),
    };
    let tenant = match body.provider {
        Provider::Microsoft => Some(resolve_tenant(body.tenant.as_deref().unwrap_or_default())?),
        _ => None,
    };
    let cancel = CancellationToken::new();
    {
        let mut login = inner.login.lock().expect("login lock");
        if matches!(login.0, LoginState::Starting | LoginState::Waiting { .. }) {
            return Err(Error::Invalid("a sign-in is already in progress".into()));
        }
        *login = (LoginState::Starting, Some(cancel.clone()));
    }
    let task_inner = inner.clone();
    tokio::spawn(async move {
        let set_prompt = {
            let inner = task_inner.clone();
            move |prompt: &SignInPrompt| {
                inner.login.lock().expect("login lock").0 = LoginState::Waiting {
                    prompt: prompt.clone(),
                };
            }
        };
        let accounts = task_inner.accounts.clone();
        let result = tokio::select! {
            r = async {
                match body.provider {
                    Provider::Github => accounts
                        .sign_in_github(client_id.unwrap_or_default(), set_prompt, &cancel)
                        .await,
                    Provider::Microsoft => {
                        let flow = if body.device { MicrosoftFlow::DeviceCode } else { MicrosoftFlow::Browser };
                        accounts
                            .sign_in_microsoft(client_id.unwrap_or_default(), tenant.unwrap_or_default(), flow, set_prompt)
                            .await
                    }
                    Provider::AzureCli => accounts.sign_in_azure_cli().await,
                }
            } => r.map(|_| ()),
            _ = cancel.cancelled() => Err(Error::Auth("sign-in was cancelled".into())),
        };
        if result.is_ok() {
            stop_all_hosts(&task_inner).await;
            *task_inner.client.lock().expect("client lock") = None;
        }
        task_inner.login.lock().expect("login lock").0 = match result {
            Ok(()) => LoginState::Idle,
            Err(e) => LoginState::Failed {
                error: e.to_string(),
            },
        };
    });
    Ok(Json(json!({ "started": true })))
}

async fn cancel_login(State(inner): State<Shared>) -> ApiResult {
    let mut login = inner.login.lock().expect("login lock");
    if let Some(cancel) = login.1.take() {
        cancel.cancel();
    }
    login.0 = LoginState::Idle;
    Ok(Json(json!({ "cancelled": true })))
}

async fn logout(State(inner): State<Shared>) -> ApiResult {
    stop_all_hosts(&inner).await;
    let removed = inner.accounts.sign_out().await?;
    *inner.client.lock().expect("client lock") = None;
    Ok(Json(json!({ "signedOut": removed })))
}

fn tunnel_view(t: &Tunnel, host: Option<&HostStatus>) -> Value {
    let ports: Vec<Value> = t
        .ports
        .iter()
        .map(|p| {
            json!({
                "port": p.port_number,
                "protocol": p.protocol.as_deref().unwrap_or("auto"),
                "url": api::public_port_url(t, p.port_number),
            })
        })
        .collect();
    json!({
        "id": t.display_id(),
        "ports": ports,
        "hostConnections": t.endpoints.len(),
        "host": host,
    })
}

async fn list_tunnels(State(inner): State<Shared>) -> ApiResult {
    let tunnels = client(&inner)?.list_tunnels().await?;
    let hosts = inner.hosts.lock().expect("hosts lock");
    let views: Vec<Value> = tunnels
        .iter()
        .map(|t| tunnel_view(t, hosts.get(&t.display_id()).map(|h| &h.status)))
        .collect();
    Ok(Json(json!(views)))
}

#[derive(Deserialize)]
struct CreateBody {
    id: String,
}

async fn create_tunnel(State(inner): State<Shared>, Json(body): Json<CreateBody>) -> ApiResult {
    let tunnel = parse_tunnel(&body.id)?;
    let t = client(&inner)?.create_tunnel(&tunnel).await?;
    Ok(Json(tunnel_view(&t, None)))
}

async fn delete_tunnel(State(inner): State<Shared>, Path(raw): Path<String>) -> ApiResult {
    let c = client(&inner)?;
    let tunnel = c.resolve(&parse_tunnel(&raw)?).await?;
    stop_host_task(&inner, &tunnel.to_string()).await;
    let deleted = c.delete_tunnel(&tunnel).await?;
    Ok(Json(json!({ "deleted": deleted })))
}

#[derive(Deserialize)]
struct PortBody {
    port: u16,
    #[serde(default)]
    protocol: Option<String>,
}

async fn add_port(
    State(inner): State<Shared>,
    Path(raw): Path<String>,
    Json(body): Json<PortBody>,
) -> ApiResult {
    if body.port == 0 {
        return Err(Error::Invalid("port must be 1-65535".into()));
    }
    let c = client(&inner)?;
    let tunnel = c.resolve(&parse_tunnel(&raw)?).await?;
    let protocol = body.protocol.filter(|p| !p.is_empty() && p != "auto");
    let port = c
        .create_port(&tunnel, body.port, protocol.as_deref())
        .await?;
    Ok(Json(json!(port)))
}

async fn remove_port(
    State(inner): State<Shared>,
    Path((raw, port)): Path<(String, u16)>,
) -> ApiResult {
    let c = client(&inner)?;
    let tunnel = c.resolve(&parse_tunnel(&raw)?).await?;
    let deleted = c.delete_port(&tunnel, port).await?;
    Ok(Json(json!({ "deleted": deleted })))
}

async fn start_host(State(inner): State<Shared>, Path(raw): Path<String>) -> ApiResult {
    let c = client(&inner)?;
    let tunnel = c.resolve(&parse_tunnel(&raw)?).await?;
    let id = tunnel.to_string();
    let stop = CancellationToken::new();
    {
        let mut hosts = inner.hosts.lock().expect("hosts lock");
        if hosts.get(&id).is_some_and(|h| !h.stop.is_cancelled()) {
            return Ok(Json(json!({ "hosting": true })));
        }
        hosts.insert(
            id.clone(),
            HostTask {
                stop: stop.clone(),
                status: HostStatus {
                    state: "connecting".into(),
                    detail: None,
                    ports: Vec::new(),
                },
            },
        );
    }
    let task_inner = inner.clone();
    tokio::spawn(async move {
        let update = |state: &str, detail: Option<String>, ports: Option<Vec<PortInfo>>| {
            if let Some(task) = task_inner.hosts.lock().expect("hosts lock").get_mut(&id) {
                task.status.state = state.into();
                task.status.detail = detail;
                if let Some(ports) = ports {
                    task.status.ports = ports;
                }
            }
        };
        let options = HostOptions {
            tunnel,
            ports: Vec::new(),
            protocol: None,
        };
        let result = relay::host(
            &c,
            options,
            |event| match event {
                RelayEvent::Connecting { attempt } => update(
                    "connecting",
                    (attempt > 1).then(|| format!("attempt {attempt}")),
                    None,
                ),
                RelayEvent::Connected { ports } => update("connected", None, Some(ports)),
                RelayEvent::Disconnected {
                    reason,
                    retry_in_ms,
                } => update(
                    "disconnected",
                    Some(format!(
                        "{reason}; retrying in {}s",
                        retry_in_ms.div_ceil(1000)
                    )),
                    None,
                ),
                RelayEvent::Stopped => update("stopped", None, Some(Vec::new())),
            },
            stop.clone().cancelled_owned(),
        )
        .await;
        match result {
            Err(e) => update("failed", Some(e.to_string()), Some(Vec::new())),
            Ok(()) => {
                // Stopped on request: forget it.
                let mut hosts = task_inner.hosts.lock().expect("hosts lock");
                if hosts.get(&id).is_some_and(|h| h.stop.is_cancelled()) {
                    hosts.remove(&id);
                }
            }
        }
    });
    Ok(Json(json!({ "hosting": true })))
}

async fn stop_host(State(inner): State<Shared>, Path(raw): Path<String>) -> ApiResult {
    let c = client(&inner)?;
    let tunnel = c.resolve(&parse_tunnel(&raw)?).await?;
    let stopped = stop_host_task(&inner, &tunnel.to_string()).await;
    Ok(Json(json!({ "stopped": stopped })))
}

/// Asks a host task to stop and waits briefly for it to remove its endpoint.
async fn stop_host_task(inner: &Inner, id: &str) -> bool {
    let stop = {
        let mut hosts = inner.hosts.lock().expect("hosts lock");
        match hosts.get(id) {
            // A failed task has already ended.
            Some(h) if h.status.state == "failed" => {
                hosts.remove(id);
                return true;
            }
            Some(h) => h.stop.clone(),
            None => return false,
        }
    };
    stop.cancel();
    for _ in 0..50 {
        if !inner.hosts.lock().expect("hosts lock").contains_key(id) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    inner.hosts.lock().expect("hosts lock").remove(id);
    true
}

async fn stop_all_hosts(inner: &Inner) {
    let ids: Vec<String> = inner
        .hosts
        .lock()
        .expect("hosts lock")
        .keys()
        .cloned()
        .collect();
    for id in ids {
        stop_host_task(inner, &id).await;
    }
}

#[derive(Deserialize, Default)]
struct QrBody {
    #[serde(default)]
    port: Option<u16>,
}

async fn make_qr(
    State(inner): State<Shared>,
    Path(raw): Path<String>,
    body: Option<Json<QrBody>>,
) -> ApiResult {
    let body = body.map(|b| b.0).unwrap_or_default();
    let c = client(&inner)?;
    let tunnel = c.resolve(&parse_tunnel(&raw)?).await?;
    let t = c
        .get_tunnel(
            &tunnel,
            &GetOptions {
                include_ports: true,
                token_scopes: vec![scopes::CONNECT.to_string()],
            },
        )
        .await?;
    let port = match body.port {
        Some(p) => p,
        None => t
            .ports
            .first()
            .map(|p| p.port_number)
            .ok_or_else(|| Error::Invalid("add a port to the tunnel first".into()))?,
    };
    let url = api::public_port_url(&t, port).ok_or_else(|| {
        Error::Invalid(format!(
            "port {port} has no public URL yet; add it and host the tunnel"
        ))
    })?;
    let token = t
        .access_token(scopes::CONNECT)
        .ok_or_else(|| Error::Invalid("the service issued no connect token".into()))?
        .to_string();
    let expires_at = jwt::parse(&token).and_then(|c| c.expires_at);
    let code = ConnectCode {
        kind: QR_KIND.into(),
        v: 1,
        tunnel: t.display_id(),
        url: url.clone(),
        token,
        expires_at,
    };
    let text = code.to_text();
    Ok(Json(json!({
        "svg": qr_svg(&text)?,
        "text": text,
        "url": url,
        "port": port,
        "expiresAt": expires_at,
        "now": now_secs(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_random_hex() {
        let a = new_key();
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(a, new_key());
    }

    #[test]
    fn connect_code_round_trips_and_fits_a_qr() {
        let code = ConnectCode {
            kind: QR_KIND.into(),
            v: 1,
            tunnel: "box.usw2".into(),
            url: "https://abc123-4000.usw2.devtunnels.ms/".into(),
            token: "e".repeat(900),
            expires_at: Some(1_800_000_000),
        };
        let text = code.to_text();
        assert!(text.starts_with(r#"{"kind":"devtunnel-connect","v":1,"#));
        assert_eq!(serde_json::from_str::<ConnectCode>(&text).unwrap(), code);
        let svg = qr_svg(&text).unwrap();
        assert!(svg.contains("<svg"));
    }

    #[test]
    fn key_comparison() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"", b"abc"));
    }
}
