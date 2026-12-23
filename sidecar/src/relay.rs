//! Hosting and connecting through the tunnel relay.
//!
//! The wire protocol (TLS WebSocket, SSH session, port-forwarding channels)
//! comes from Microsoft's `tunnels` crate. This module adds what a long-running
//! process needs around it: tunnel tokens from [`ManagementClient`], token
//! refresh, reconnect with backoff, and progress events.

use std::future::Future;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use devtunnel_rules::retry;
use serde::Serialize;
use tunnels::connections::{RelayTunnelClient, RelayTunnelHost};
use tunnels::management::{
    Authorization, AuthorizationProvider, BoxFuture, HttpError, TunnelLocator,
    TunnelManagementClient, new_tunnel_management,
};

use crate::api::{GetOptions, ManagementClient};
use crate::contracts::{TunnelEndpoint, scopes};
use crate::error::ServiceError;
use crate::tunnel_ref::TunnelRef;
use crate::{Error, Result, USER_AGENT};

/// Progress reported while hosting or connecting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "event",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum RelayEvent {
    /// Starting a connection. `attempt` is 1 plus the number of failed or
    /// dropped connections in a row (a successful connection resets it).
    Connecting { attempt: u32 },
    /// Connected. `ports` lists what is reachable: public URLs when hosting,
    /// local addresses when connecting.
    Connected { ports: Vec<PortInfo> },
    /// The connection dropped or failed; retrying after `retry_in_ms`.
    Disconnected { reason: String, retry_in_ms: u64 },
    /// Stopped on request.
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PortInfo {
    pub port: u16,
    pub address: String,
}

/// Exponential reconnect delay: `base`, `2 * base`, ... up to `max`.
#[derive(Debug, Clone)]
pub struct Backoff {
    base: Duration,
    max: Duration,
    failures: u32,
}

impl Backoff {
    pub fn new(base: Duration, max: Duration) -> Self {
        Self {
            base,
            max,
            failures: 0,
        }
    }

    /// The delay before the next attempt, growing with each consecutive failure.
    pub fn next_delay(&mut self) -> Duration {
        let nanos = |d: Duration| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        let wait = retry::delay(nanos(self.base), nanos(self.max), self.failures);
        self.failures = self.failures.saturating_add(1);
        Duration::from_nanos(wait)
    }

    pub fn reset(&mut self) {
        self.failures = 0;
    }

    /// Consecutive failures since the last reset.
    pub fn failures(&self) -> u32 {
        self.failures
    }
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new(Duration::from_secs(1), Duration::from_secs(60))
    }
}

/// Why a connection attempt failed.
#[derive(Debug)]
pub enum AttemptError {
    /// Worth retrying (network drop, relay restart).
    Retry(String),
    /// Retrying will not help (signed out, access revoked, tunnel deleted).
    Fatal(Error),
}

impl From<Error> for AttemptError {
    fn from(e: Error) -> Self {
        match &e {
            Error::NotSignedIn | Error::Invalid(_) | Error::Auth(_) => AttemptError::Fatal(e),
            Error::Service(s) if s.is_unauthorized() || s.is_forbidden() || s.is_not_found() => {
                AttemptError::Fatal(e)
            }
            _ => AttemptError::Retry(e.to_string()),
        }
    }
}

/// Runs `connect` until `shutdown` resolves, reconnecting with `backoff`.
///
/// `connect` returns the reachable ports and a session future that resolves
/// when the connection ends. Returns `Ok(())` after a requested stop, or the
/// error of the first fatal attempt.
pub async fn supervise<C, CF, S>(
    mut connect: C,
    mut on_event: impl FnMut(RelayEvent),
    shutdown: impl Future<Output = ()>,
    mut backoff: Backoff,
) -> Result<()>
where
    C: FnMut() -> CF,
    CF: Future<Output = std::result::Result<(Vec<PortInfo>, S), AttemptError>>,
    S: Future<Output = std::result::Result<(), String>>,
{
    tokio::pin!(shutdown);
    loop {
        on_event(RelayEvent::Connecting {
            attempt: backoff.failures().saturating_add(1),
        });
        let reason = tokio::select! {
            _ = &mut shutdown => {
                on_event(RelayEvent::Stopped);
                return Ok(());
            }
            attempt = connect() => match attempt {
                Ok((ports, session)) => {
                    backoff.reset();
                    on_event(RelayEvent::Connected { ports });
                    tokio::select! {
                        _ = &mut shutdown => {
                            on_event(RelayEvent::Stopped);
                            return Ok(());
                        }
                        ended = session => match ended {
                            Ok(()) => "the relay closed the connection".to_string(),
                            Err(e) => e,
                        },
                    }
                }
                Err(AttemptError::Retry(reason)) => reason,
                Err(AttemptError::Fatal(e)) => return Err(e),
            },
        };
        let delay = backoff.next_delay();
        on_event(RelayEvent::Disconnected {
            reason,
            retry_in_ms: u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
        });
        tokio::select! {
            _ = &mut shutdown => {
                on_event(RelayEvent::Stopped);
                return Ok(());
            }
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

/// A tunnel access token shared with the `tunnels` crate's management client,
/// so a refreshed token is used for its later requests too.
#[derive(Clone)]
struct SharedToken(Arc<RwLock<String>>);

impl SharedToken {
    fn get(&self) -> String {
        self.0.read().map(|t| t.clone()).unwrap_or_default()
    }
    fn set(&self, token: String) {
        if let Ok(mut t) = self.0.write() {
            *t = token;
        }
    }
}

impl AuthorizationProvider for SharedToken {
    fn get_authorization(&self) -> BoxFuture<'_, std::result::Result<Authorization, HttpError>> {
        let token = self.get();
        Box::pin(async move { Ok(Authorization::Tunnel(token)) })
    }
}

/// True for `localhost` and loopback IPs: a local or mock service.
pub(crate) fn is_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(d)) => d == "localhost" || d.ends_with(".localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// The SDK's management client, pointed at `base`.
///
/// The SDK puts the cluster in front of the service host name
/// (`usw2.<host>`), which cannot work for `127.0.0.1`. For a loopback service
/// it talks to `<cluster>.localhost` instead, pins that name to the service's
/// address and skips any proxy, so a local mock service works end to end.
fn sdk_management(
    base: &url::Url,
    token: SharedToken,
    cluster: Option<&str>,
) -> TunnelManagementClient {
    let mut builder = new_tunnel_management(USER_AGENT);
    builder.authorization_provider(token);
    if base.as_str() != crate::api::PROD_SERVICE_URI {
        let mut env = tunnels::contracts::env_production();
        let mut service = base.clone();
        if is_loopback(base) {
            let port = base.port_or_known_default().unwrap_or(80);
            let addr = base
                .socket_addrs(|| None)
                .ok()
                .and_then(|a| a.iter().find(|a| a.is_ipv4()).or(a.first()).copied())
                .unwrap_or_else(|| std::net::SocketAddr::from(([127, 0, 0, 1], port)));
            let _ = service.set_host(Some("localhost"));
            let mut http = reqwest::Client::builder().no_proxy();
            if let Some(cluster) = cluster {
                http = http.resolve(&format!("{cluster}.localhost"), addr);
            }
            if let Ok(http) = http.build() {
                builder.client(http);
            }
        }
        env.service_uri = service.to_string();
        builder.environment(env);
    }
    builder.into()
}

fn locator(tunnel: &TunnelRef) -> Result<TunnelLocator> {
    let cluster = tunnel
        .cluster_id
        .clone()
        .ok_or_else(|| Error::Invalid("tunnel cluster is not resolved".into()))?;
    Ok(TunnelLocator::ID {
        cluster,
        id: tunnel.tunnel_id.clone(),
    })
}

async fn fresh_token(client: &ManagementClient, tunnel: &TunnelRef, scope: &str) -> Result<String> {
    let tokens = client.issue_tokens(tunnel, &[scope.to_string()]).await?;
    tokens
        .into_iter()
        .next()
        .map(|(_, token)| token)
        .ok_or_else(|| Error::Invalid(format!("no '{scope}' token issued")))
}

/// Options for [`host`].
#[derive(Debug, Clone)]
pub struct HostOptions {
    /// Tunnel to host; its cluster must be resolved.
    pub tunnel: TunnelRef,
    /// Local ports to expose. Empty means every port already on the tunnel.
    pub ports: Vec<u16>,
    /// Protocol for ports this call adds (`auto`, `http`, `https`).
    pub protocol: Option<String>,
}

/// Hosts `options.tunnel`, forwarding relay connections to `127.0.0.1:<port>`,
/// until `shutdown` resolves. Unregisters the host endpoint on the way out.
pub async fn host(
    client: &ManagementClient,
    options: HostOptions,
    on_event: impl FnMut(RelayEvent),
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let tunnel = options.tunnel.clone();
    let token = SharedToken(Arc::new(RwLock::new(
        fresh_token(client, &tunnel, scopes::HOST).await?,
    )));
    let mgmt = sdk_management(client.base(), token.clone(), tunnel.cluster_id.as_deref());
    let mut relay = RelayTunnelHost::new(locator(&tunnel)?, mgmt);
    if is_loopback(client.base()) {
        // A local service hands out a local relay; the SDK would otherwise
        // send it to $HTTPS_PROXY, ignoring NO_PROXY.
        relay.proxy = None;
    }
    let relay = Arc::new(tokio::sync::Mutex::new(relay));

    let ports = if options.ports.is_empty() {
        client
            .list_ports(&tunnel)
            .await?
            .into_iter()
            .map(|p| p.port_number)
            .collect()
    } else {
        options.ports.clone()
    };
    if ports.is_empty() {
        return Err(Error::Invalid(
            "the tunnel has no ports; pass -p <port>".into(),
        ));
    }
    {
        let relay = relay.lock().await;
        for &port in &ports {
            let tunnel_port = tunnels::contracts::TunnelPort {
                port_number: port,
                protocol: options.protocol.clone(),
                ..Default::default()
            };
            relay
                .add_port(&tunnel_port)
                .await
                .map_err(|e| Error::Invalid(format!("could not add port {port}: {e}")))?;
        }
    }

    let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let result = supervise(
        || {
            let relay = relay.clone();
            let token = token.clone();
            let tunnel = tunnel.clone();
            let ports = ports.clone();
            let first = first.clone();
            async move {
                // The first attempt uses the token issued above; later ones
                // get a new one, which also covers expiry and revoked tokens.
                if !first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    token.set(fresh_token(client, &tunnel, scopes::HOST).await?);
                }
                let handle = relay
                    .lock()
                    .await
                    .connect(&token.get())
                    .await
                    .map_err(|e| AttemptError::Retry(e.to_string()))?;
                let format = handle.endpoint().port_uri_format.clone();
                let infos = ports
                    .iter()
                    .map(|&port| PortInfo {
                        port,
                        address: format
                            .as_deref()
                            .map(|f| f.replace(crate::contracts::PORT_TOKEN, &port.to_string()))
                            .unwrap_or_default(),
                    })
                    .collect();
                Ok((
                    infos,
                    async move { handle.await.map_err(|e| e.to_string()) },
                ))
            }
        },
        on_event,
        shutdown,
        Backoff::default(),
    )
    .await;

    // Best effort: drop this host's endpoint so clients stop trying it.
    let _ = relay.lock().await.unregister().await;
    result
}

/// Picks the relay endpoint clients connect to.
pub fn client_endpoint(endpoints: &[TunnelEndpoint]) -> Result<&TunnelEndpoint> {
    endpoints
        .iter()
        .find(|e| e.connection_mode == TunnelEndpoint::TUNNEL_RELAY && e.client_relay_uri.is_some())
        .ok_or_else(|| {
            Error::Service(ServiceError {
                status: 404,
                message: "the tunnel has no host connected".into(),
                request_id: None,
            })
        })
}

/// Connects to `tunnel` as a client and forwards each remote port to the same
/// port on `127.0.0.1`, until `shutdown` resolves. Empty `ports` means all.
pub async fn connect(
    client: &ManagementClient,
    tunnel: &TunnelRef,
    ports: Vec<u16>,
    on_event: impl FnMut(RelayEvent),
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    supervise(
        || {
            let ports = ports.clone();
            async move {
                let t = client
                    .get_tunnel(
                        tunnel,
                        &GetOptions {
                            include_ports: true,
                            token_scopes: vec![scopes::CONNECT.into()],
                        },
                    )
                    .await?;
                let token = t
                    .access_token(scopes::CONNECT)
                    .ok_or_else(|| Error::Invalid("the service issued no 'connect' token".into()))?
                    .to_string();
                let endpoint = client_endpoint(&t.endpoints)
                    .map_err(|e| AttemptError::Retry(e.to_string()))?;
                let sdk_endpoint: tunnels::contracts::TunnelEndpoint =
                    serde_json::from_value(serde_json::to_value(endpoint).map_err(Error::from)?)
                        .map_err(Error::from)?;
                let ports = if ports.is_empty() {
                    t.ports.iter().map(|p| p.port_number).collect()
                } else {
                    ports
                };
                let mgmt = sdk_management(
                    client.base(),
                    SharedToken(Arc::new(RwLock::new(token.clone()))),
                    tunnel.cluster_id.as_deref(),
                );
                let mut relay = RelayTunnelClient::new(mgmt);
                if endpoint
                    .client_relay_uri
                    .as_deref()
                    .and_then(|u| url::Url::parse(u).ok())
                    .is_some_and(|u| is_loopback(&u))
                {
                    relay.proxy = None;
                }
                let handle = relay
                    .connect(&sdk_endpoint, &token)
                    .await
                    .map_err(|e| AttemptError::Retry(e.to_string()))?;
                let mut infos = Vec::new();
                for port in ports {
                    let addr = handle.forward_port_locally(port).await.map_err(|e| {
                        AttemptError::Fatal(Error::Invalid(format!(
                            "cannot listen on local port {port}: {e}"
                        )))
                    })?;
                    infos.push(PortInfo {
                        port,
                        address: addr.to_string(),
                    });
                }
                let session = async move {
                    while !handle.is_closed() {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    let _ = handle.close().await;
                    Ok(())
                };
                Ok((infos, session))
            }
        },
        on_event,
        shutdown,
        Backoff::default(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    #[test]
    fn loopback_detection() {
        for u in [
            "http://localhost:1",
            "http://usw2.localhost:1",
            "http://127.0.0.1:1",
            "http://[::1]:1",
        ] {
            assert!(is_loopback(&u.parse().unwrap()), "{u}");
        }
        for u in [
            crate::api::PROD_SERVICE_URI,
            "http://10.0.0.1",
            "https://example.com",
        ] {
            assert!(!is_loopback(&u.parse().unwrap()), "{u}");
        }
    }

    #[test]
    fn backoff_doubles_up_to_the_cap_and_resets() {
        let mut b = Backoff::new(Duration::from_secs(1), Duration::from_secs(10));
        let delays: Vec<u64> = (0..6).map(|_| b.next_delay().as_secs()).collect();
        assert_eq!(delays, vec![1, 2, 4, 8, 10, 10]);
        b.reset();
        assert_eq!(b.next_delay(), Duration::from_secs(1));
        // Many failures never overflow.
        for _ in 0..100 {
            b.next_delay();
        }
        assert_eq!(b.next_delay(), Duration::from_secs(10));
    }

    #[test]
    fn error_classification() {
        let fatal = |e: Error| matches!(AttemptError::from(e), AttemptError::Fatal(_));
        assert!(fatal(Error::NotSignedIn));
        let svc = |status| {
            Error::Service(ServiceError {
                status,
                message: String::new(),
                request_id: None,
            })
        };
        assert!(fatal(svc(401)));
        assert!(fatal(svc(403)));
        assert!(fatal(svc(404)));
        assert!(!fatal(svc(503)));
    }

    #[test]
    fn events_serialize_as_tagged_json() {
        let e = RelayEvent::Connected {
            ports: vec![PortInfo {
                port: 4000,
                address: "https://x-4000".into(),
            }],
        };
        assert_eq!(
            serde_json::to_value(&e).unwrap(),
            serde_json::json!({"event": "connected", "ports": [{"port": 4000, "address": "https://x-4000"}]})
        );
        let d = RelayEvent::Disconnected {
            reason: "drop".into(),
            retry_in_ms: 1000,
        };
        assert_eq!(serde_json::to_value(&d).unwrap()["retryInMs"], 1000);
    }

    #[test]
    fn client_endpoint_needs_a_relay_uri() {
        let none = TunnelEndpoint {
            connection_mode: "LocalNetwork".into(),
            ..Default::default()
        };
        assert!(client_endpoint(std::slice::from_ref(&none)).is_err());
        let relay = TunnelEndpoint {
            connection_mode: TunnelEndpoint::TUNNEL_RELAY.into(),
            client_relay_uri: Some("wss://relay/client".into()),
            ..Default::default()
        };
        assert_eq!(client_endpoint(&[none, relay.clone()]).unwrap(), &relay);
    }

    #[test]
    fn our_endpoint_converts_to_the_sdk_contract() {
        let ours = TunnelEndpoint {
            id: Some("h1-relay".into()),
            connection_mode: TunnelEndpoint::TUNNEL_RELAY.into(),
            host_id: "h1".into(),
            host_public_keys: vec!["AAAA".into()],
            client_relay_uri: Some("wss://relay/client".into()),
            ..Default::default()
        };
        let sdk: tunnels::contracts::TunnelEndpoint =
            serde_json::from_value(serde_json::to_value(&ours).unwrap()).unwrap();
        assert_eq!(sdk.host_public_keys, vec!["AAAA"]);
        assert_eq!(
            sdk.tunnel_relay_tunnel_endpoint.client_relay_uri.as_deref(),
            Some("wss://relay/client")
        );
    }

    type Script =
        Mutex<VecDeque<std::result::Result<std::result::Result<(), String>, AttemptError>>>;

    /// Runs `supervise` against scripted attempts: `Ok(session_end)` connects and
    /// ends with `session_end`; `Err` fails the attempt. After the script runs
    /// out, attempts hang until shutdown.
    async fn run_script(script: Script, stop_after: Duration) -> (Result<()>, Vec<RelayEvent>) {
        let events = Mutex::new(Vec::new());
        let result = supervise(
            || {
                let next = script.lock().unwrap().pop_front();
                async move {
                    match next {
                        None => std::future::pending().await,
                        Some(Err(e)) => Err(e),
                        Some(Ok(end)) => Ok((
                            vec![PortInfo {
                                port: 1,
                                address: "a".into(),
                            }],
                            async move { end },
                        )),
                    }
                }
            },
            |e| events.lock().unwrap().push(e),
            tokio::time::sleep(stop_after),
            Backoff::new(Duration::from_secs(1), Duration::from_secs(60)),
        )
        .await;
        (result, events.into_inner().unwrap())
    }

    #[tokio::test(start_paused = true)]
    async fn supervise_retries_with_backoff_and_resets_after_success() {
        let script = Mutex::new(VecDeque::from([
            Err(AttemptError::Retry("dns".into())),
            Err(AttemptError::Retry("refused".into())),
            Ok(Err("relay dropped".into())),
        ]));
        let (result, events) = run_script(script, Duration::from_secs(100)).await;
        assert!(result.is_ok());
        let connected = RelayEvent::Connected {
            ports: vec![PortInfo {
                port: 1,
                address: "a".into(),
            }],
        };
        assert_eq!(
            events,
            vec![
                RelayEvent::Connecting { attempt: 1 },
                RelayEvent::Disconnected {
                    reason: "dns".into(),
                    retry_in_ms: 1000
                },
                RelayEvent::Connecting { attempt: 2 },
                RelayEvent::Disconnected {
                    reason: "refused".into(),
                    retry_in_ms: 2000
                },
                RelayEvent::Connecting { attempt: 3 },
                connected,
                // The success reset the backoff, so the next delay is the base again.
                RelayEvent::Disconnected {
                    reason: "relay dropped".into(),
                    retry_in_ms: 1000
                },
                RelayEvent::Connecting { attempt: 2 },
                RelayEvent::Stopped,
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn supervise_stops_on_a_fatal_error() {
        let script = Mutex::new(VecDeque::from([
            Err(AttemptError::Retry("blip".into())),
            Err(AttemptError::Fatal(Error::NotSignedIn)),
        ]));
        let (result, events) = run_script(script, Duration::from_secs(100)).await;
        assert!(matches!(result, Err(Error::NotSignedIn)));
        assert_eq!(events.len(), 3, "{events:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn supervise_stops_while_connected() {
        let script = Mutex::new(VecDeque::from([Ok(Ok(()))]));
        // A session that ends cleanly counts as a drop; then the next attempt hangs.
        let (result, events) = run_script(script, Duration::from_secs(5)).await;
        assert!(result.is_ok());
        assert_eq!(events.last(), Some(&RelayEvent::Stopped));
        assert!(events.contains(&RelayEvent::Disconnected {
            reason: "the relay closed the connection".into(),
            retry_in_ms: 1000
        }));
    }
}
