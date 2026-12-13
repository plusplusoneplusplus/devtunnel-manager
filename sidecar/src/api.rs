//! Client for the Dev Tunnels management REST API.
//!
//! Requests start at the global endpoint (`global.rel.tunnels.api.visualstudio.com`);
//! once a tunnel's cluster is known, they go to `<cluster>.rel.tunnels.api.visualstudio.com`.
//! Every request carries `api-version`. Authentication is a user token
//! (`github …` / `Bearer …`) or a tunnel access token (`tunnel …`).

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use reqwest::{Method, RequestBuilder, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use url::Url;

use crate::auth::UserToken;
use crate::contracts::{
    ClusterRecommendationResponse, ProblemDetails, Tunnel, TunnelEndpoint,
    TunnelListByRegionResponse, TunnelPort, TunnelPortListResponse, scopes,
};
use crate::error::ServiceError;
use crate::tunnel_ref::TunnelRef;
use crate::{Error, Result, USER_AGENT};

/// Production service URI.
pub const PROD_SERVICE_URI: &str = "https://global.rel.tunnels.api.visualstudio.com/";
/// Management API version this client speaks.
pub const API_VERSION: &str = "2023-09-27-preview";

const CLUSTER_SOURCE_HEADER: &str = "X-Tunnel-Cluster-Source";
const REQUEST_ID_HEADER: &str = "VsSaaS-Request-Id";

/// How a request authenticates.
#[derive(Clone)]
pub enum Auth {
    /// No `Authorization` header.
    Anonymous,
    /// A full header value for a user, such as `github gho_…` or `Bearer eyJ…`.
    User(String),
    /// A user whose header is fetched for every request, so long-running
    /// hosts keep working as tokens are refreshed.
    UserToken(Arc<dyn UserToken>),
    /// A tunnel access token, sent as `tunnel <token>`.
    Tunnel(String),
}

impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print secrets.
        f.write_str(match self {
            Auth::Anonymous => "Anonymous",
            Auth::User(_) => "User(..)",
            Auth::UserToken(_) => "UserToken(..)",
            Auth::Tunnel(_) => "Tunnel(..)",
        })
    }
}

impl Auth {
    async fn header(&self) -> Result<Option<String>> {
        Ok(match self {
            Auth::Anonymous => None,
            Auth::User(value) => Some(value.clone()),
            Auth::UserToken(source) => Some(source.authorization().await?),
            Auth::Tunnel(token) => Some(format!("tunnel {token}")),
        })
    }
}

/// Options for reading a tunnel.
#[derive(Debug, Clone, Default)]
pub struct GetOptions {
    pub include_ports: bool,
    /// Tunnel access tokens to issue in `Tunnel::access_tokens`.
    pub token_scopes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ManagementClient {
    http: reqwest::Client,
    base: Url,
    auth: Auth,
}

impl ManagementClient {
    /// A client for the production service.
    pub fn new(auth: Auth) -> Self {
        Self::with_base(PROD_SERVICE_URI.parse().expect("static URL"), auth)
    }

    /// A client for another service URI (staging, a local test server...).
    pub fn with_base(base: Url, auth: Auth) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(20))
            .build()
            .expect("static reqwest config");
        Self { http, base, auth }
    }

    /// The service URI this client was built with.
    pub fn base(&self) -> &Url {
        &self.base
    }

    pub fn auth(&self) -> &Auth {
        &self.auth
    }

    /// The service URL for `path` on `cluster` (or the global host), with `api-version`.
    pub fn url(&self, cluster: Option<&str>, path: &str, query: &[(&str, String)]) -> Url {
        let mut url = self.base.clone();
        if let (Some(cluster), Some(host)) = (cluster, self.base.host_str())
            && let Some(rest) = cluster_host_suffix(host)
        {
            let _ = url.set_host(Some(&format!("{cluster}{rest}")));
        }
        let base_path = url.path().trim_end_matches('/').to_string();
        url.set_path(&format!("{base_path}{path}"));
        {
            let mut pairs = url.query_pairs_mut();
            pairs.clear();
            for (k, v) in query {
                pairs.append_pair(k, v);
            }
            pairs.append_pair("api-version", API_VERSION);
        }
        url
    }

    async fn request(
        &self,
        method: Method,
        url: Url,
        auth: Option<&Auth>,
    ) -> Result<RequestBuilder> {
        let mut req = self.http.request(method, url);
        if let Some(value) = auth.unwrap_or(&self.auth).header().await? {
            req = req.header(reqwest::header::AUTHORIZATION, value);
        }
        Ok(req)
    }

    async fn send<T: DeserializeOwned>(&self, req: RequestBuilder) -> Result<T> {
        let response = req.send().await?;
        let status = response.status();
        if status.is_success() {
            Ok(response.json().await?)
        } else {
            Err(service_error(response).await)
        }
    }

    async fn send_empty(&self, req: RequestBuilder) -> Result<bool> {
        let response = req.send().await?;
        let status = response.status();
        if status.is_success() {
            Ok(true)
        } else if status == StatusCode::NOT_FOUND {
            Ok(false)
        } else {
            Err(service_error(response).await)
        }
    }

    /// Every tunnel the signed-in user can see, across all clusters.
    pub async fn list_tunnels(&self) -> Result<Vec<Tunnel>> {
        let url = self.url(
            None,
            "/tunnels",
            &[("global", "true".into()), ("includePorts", "true".into())],
        );
        let response: TunnelListByRegionResponse = self
            .send(self.request(Method::GET, url, None).await?)
            .await?;
        Ok(response
            .value
            .into_iter()
            .flat_map(|region| region.value)
            .collect())
    }

    /// Fills in a missing cluster ID by finding the tunnel in [`Self::list_tunnels`].
    pub async fn resolve(&self, tunnel: &TunnelRef) -> Result<TunnelRef> {
        if tunnel.cluster_id.is_some() {
            return Ok(tunnel.clone());
        }
        let found = self
            .list_tunnels()
            .await?
            .into_iter()
            .find(|t| t.tunnel_id.as_deref() == Some(tunnel.tunnel_id.as_str()))
            .ok_or_else(|| {
                Error::Service(ServiceError {
                    status: 404,
                    message: format!("tunnel '{}' not found for this account", tunnel.tunnel_id),
                    request_id: None,
                })
            })?;
        Ok(TunnelRef::new(tunnel.tunnel_id.clone(), found.cluster_id))
    }

    /// Reads one tunnel. `tunnel` must include its cluster (see [`Self::resolve`]).
    pub async fn get_tunnel(&self, tunnel: &TunnelRef, options: &GetOptions) -> Result<Tunnel> {
        let mut query = Vec::new();
        if options.include_ports {
            query.push(("includePorts", "true".to_string()));
        }
        if !options.token_scopes.is_empty() {
            for scope in &options.token_scopes {
                if !scopes::is_valid(scope) {
                    return Err(Error::Invalid(format!(
                        "unknown tunnel access scope '{scope}'"
                    )));
                }
            }
            query.push(("tokenScopes", options.token_scopes.join(",")));
        }
        let url = self.url(tunnel.cluster_id.as_deref(), &tunnel_path(tunnel), &query);
        self.send(self.request(Method::GET, url, None).await?).await
    }

    /// The service's recommended cluster for a new tunnel, if it gives one.
    pub async fn recommended_cluster(&self) -> Result<Option<String>> {
        let url = self.url(None, "/clusters/recommendations", &[]);
        let response: ClusterRecommendationResponse = self
            .send(self.request(Method::GET, url, None).await?)
            .await?;
        Ok(response.recommended_cluster_id.filter(|c| !c.is_empty()))
    }

    /// Creates a tunnel with this ID. Fails with a 409 service error if it exists.
    ///
    /// Without a cluster in `tunnel`, the recommended cluster is used; if the
    /// recommendation fails the request goes through global routing.
    pub async fn create_tunnel(&self, tunnel: &TunnelRef) -> Result<Tunnel> {
        let (cluster, source) = match &tunnel.cluster_id {
            Some(c) => (Some(c.clone()), "explicit"),
            None => match self.recommended_cluster().await {
                Ok(Some(c)) => (Some(c), "recommended"),
                Ok(None) => (None, "fallback-empty"),
                Err(Error::Service(e)) if e.is_unauthorized() => (None, "fallback-auth-failed"),
                Err(_) => (None, "fallback-error"),
            },
        };
        let body = Tunnel {
            tunnel_id: Some(tunnel.tunnel_id.clone()),
            cluster_id: cluster.clone(),
            ..Default::default()
        };
        let url = self.url(cluster.as_deref(), &tunnel_path(tunnel), &[]);
        let req = self
            .request(Method::PUT, url, None)
            .await?
            .header("If-None-Match", "*")
            .header(CLUSTER_SOURCE_HEADER, source)
            .json(&body);
        self.send(req).await
    }

    /// Deletes a tunnel. Returns `false` if it did not exist.
    pub async fn delete_tunnel(&self, tunnel: &TunnelRef) -> Result<bool> {
        let url = self.url(tunnel.cluster_id.as_deref(), &tunnel_path(tunnel), &[]);
        self.send_empty(self.request(Method::DELETE, url, None).await?)
            .await
    }

    pub async fn list_ports(&self, tunnel: &TunnelRef) -> Result<Vec<TunnelPort>> {
        let path = format!("{}/ports", tunnel_path(tunnel));
        let url = self.url(tunnel.cluster_id.as_deref(), &path, &[]);
        let response: TunnelPortListResponse = self
            .send(self.request(Method::GET, url, None).await?)
            .await?;
        Ok(response.value)
    }

    /// Adds a port. `protocol` is `auto`, `http` or `https`. Fails with 409 if it exists.
    pub async fn create_port(
        &self,
        tunnel: &TunnelRef,
        port: u16,
        protocol: Option<&str>,
    ) -> Result<TunnelPort> {
        let path = format!("{}/ports/{port}", tunnel_path(tunnel));
        let url = self.url(tunnel.cluster_id.as_deref(), &path, &[]);
        let body = TunnelPort {
            port_number: port,
            protocol: protocol.map(String::from),
            ..Default::default()
        };
        let req = self
            .request(Method::PUT, url, None)
            .await?
            .header("If-None-Match", "*")
            .json(&body);
        self.send(req).await
    }

    /// Removes a port. Returns `false` if it did not exist.
    pub async fn delete_port(&self, tunnel: &TunnelRef, port: u16) -> Result<bool> {
        let path = format!("{}/ports/{port}", tunnel_path(tunnel));
        let url = self.url(tunnel.cluster_id.as_deref(), &path, &[]);
        self.send_empty(self.request(Method::DELETE, url, None).await?)
            .await
    }

    /// Registers or replaces a host endpoint (needs `host` access), returning
    /// the service's copy with relay URIs filled in.
    pub async fn update_endpoint(
        &self,
        tunnel: &TunnelRef,
        endpoint: &TunnelEndpoint,
        auth: Option<&Auth>,
    ) -> Result<TunnelEndpoint> {
        let id = endpoint
            .id
            .as_deref()
            .ok_or_else(|| Error::Invalid("endpoint ID is required".into()))?;
        let path = format!("{}/endpoints/{id}", tunnel_path(tunnel));
        let url = self.url(
            tunnel.cluster_id.as_deref(),
            &path,
            &[("connectionMode", endpoint.connection_mode.clone())],
        );
        self.send(self.request(Method::PUT, url, auth).await?.json(endpoint))
            .await
    }

    /// Removes a host endpoint. Returns `false` if it did not exist.
    pub async fn delete_endpoint(
        &self,
        tunnel: &TunnelRef,
        endpoint_id: &str,
        auth: Option<&Auth>,
    ) -> Result<bool> {
        let path = format!("{}/endpoints/{endpoint_id}", tunnel_path(tunnel));
        let url = self.url(tunnel.cluster_id.as_deref(), &path, &[]);
        self.send_empty(self.request(Method::DELETE, url, auth).await?)
            .await
    }

    /// Issues tunnel access tokens for `scopes` (for example `connect`).
    /// Returns `(scope, token)` pairs in the order asked.
    pub async fn issue_tokens(
        &self,
        tunnel: &TunnelRef,
        scopes: &[String],
    ) -> Result<Vec<(String, String)>> {
        if scopes.is_empty() {
            return Err(Error::Invalid("at least one scope is required".into()));
        }
        let t = self
            .get_tunnel(
                tunnel,
                &GetOptions {
                    include_ports: false,
                    token_scopes: scopes.to_vec(),
                },
            )
            .await?;
        scopes
            .iter()
            .map(|scope| {
                t.access_token(scope)
                    .map(|token| (scope.clone(), token.to_string()))
                    .ok_or_else(|| {
                        Error::Invalid(format!(
                            "the service issued no '{scope}' token; this account may lack that access"
                        ))
                    })
            })
            .collect()
    }

    /// The public web URL for `port`: the port's own forwarding URI, else the
    /// relay endpoint's `portUriFormat`.
    pub async fn port_url(&self, tunnel: &TunnelRef, port: u16) -> Result<Option<String>> {
        let t = self
            .get_tunnel(
                tunnel,
                &GetOptions {
                    include_ports: true,
                    token_scopes: Vec::new(),
                },
            )
            .await?;
        Ok(public_port_url(&t, port))
    }
}

/// Picks the public web URL for `port` from a tunnel read with ports.
pub fn public_port_url(tunnel: &Tunnel, port: u16) -> Option<String> {
    tunnel
        .ports
        .iter()
        .find(|p| p.port_number == port)
        .and_then(|p| p.port_forwarding_uris.first().cloned())
        .or_else(|| tunnel.endpoints.iter().find_map(|e| e.port_uri(port)))
}

fn tunnel_path(tunnel: &TunnelRef) -> String {
    format!("/tunnels/{}", tunnel.tunnel_id)
}

/// For `global.rel.tunnels…` or `usw2.rel.tunnels…`, the part after the first
/// label (`.rel.tunnels…`); `None` for hosts with no cluster prefix (localhost, IPs).
fn cluster_host_suffix(host: &str) -> Option<&str> {
    if host == "localhost" || host.parse::<std::net::IpAddr>().is_ok() {
        return None;
    }
    let dot = host.find('.')?;
    let first = &host[..dot];
    let is_cluster_label = first == "global"
        || (!first.is_empty()
            && first.len() <= 12
            && first
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()));
    (is_cluster_label && host[dot..].starts_with(".rel.")).then(|| &host[dot..])
}

async fn service_error(response: reqwest::Response) -> Error {
    let status = response.status();
    let request_id = response
        .headers()
        .get(REQUEST_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let body = response.text().await.unwrap_or_default();
    let problem: Option<ProblemDetails> = serde_json::from_str(&body).ok();
    let message = problem
        .and_then(|p| p.detail.filter(|d| !d.is_empty()).or(p.title))
        .unwrap_or_else(|| status.canonical_reason().unwrap_or("error").to_string());
    Error::Service(ServiceError {
        status: status.as_u16(),
        message,
        request_id,
    })
}

/// Serializes `value` for `--json` output.
pub fn to_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| "null".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client() -> ManagementClient {
        ManagementClient::new(Auth::Anonymous)
    }

    #[test]
    fn url_routes_to_cluster_and_adds_api_version() {
        let url = client().url(
            Some("usw2"),
            "/tunnels/t1",
            &[("includePorts", "true".into())],
        );
        assert_eq!(
            url.as_str(),
            "https://usw2.rel.tunnels.api.visualstudio.com/tunnels/t1?includePorts=true&api-version=2023-09-27-preview"
        );
        let global = client().url(None, "/tunnels", &[]);
        assert_eq!(
            global.as_str(),
            "https://global.rel.tunnels.api.visualstudio.com/tunnels?api-version=2023-09-27-preview"
        );
    }

    #[test]
    fn url_keeps_local_hosts() {
        let c = ManagementClient::with_base(
            "http://127.0.0.1:9000/base/".parse().unwrap(),
            Auth::Anonymous,
        );
        assert_eq!(
            c.url(Some("usw2"), "/tunnels/t1", &[]).as_str(),
            "http://127.0.0.1:9000/base/tunnels/t1?api-version=2023-09-27-preview"
        );
    }

    #[test]
    fn cluster_suffix_detection() {
        assert_eq!(
            cluster_host_suffix("global.rel.tunnels.api.visualstudio.com"),
            Some(".rel.tunnels.api.visualstudio.com")
        );
        assert_eq!(
            cluster_host_suffix("euw.rel.tunnels.api.visualstudio.com"),
            Some(".rel.tunnels.api.visualstudio.com")
        );
        assert_eq!(cluster_host_suffix("example.com"), None);
        assert_eq!(cluster_host_suffix("localhost"), None);
    }

    struct Counting(std::sync::atomic::AtomicUsize);

    impl UserToken for Counting {
        fn authorization(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + Send + '_>>
        {
            let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move { Ok(format!("Bearer t{n}")) })
        }
    }

    #[tokio::test]
    async fn auth_headers() {
        assert_eq!(Auth::Anonymous.header().await.unwrap(), None);
        assert_eq!(
            Auth::User("github abc".into())
                .header()
                .await
                .unwrap()
                .as_deref(),
            Some("github abc")
        );
        assert_eq!(
            Auth::Tunnel("jwt".into())
                .header()
                .await
                .unwrap()
                .as_deref(),
            Some("tunnel jwt")
        );
        // A token source is asked again for every request.
        let source = Auth::UserToken(Arc::new(Counting(Default::default())));
        assert_eq!(source.header().await.unwrap().as_deref(), Some("Bearer t0"));
        assert_eq!(source.header().await.unwrap().as_deref(), Some("Bearer t1"));
        assert_eq!(format!("{:?}", Auth::User("secret".into())), "User(..)");
    }
}
