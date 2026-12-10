//! JSON data contracts for the tunnel management API.
//!
//! Field names follow the service's camelCase contracts (see
//! `ts/src/contracts` in microsoft/dev-tunnels). Only the fields this crate uses
//! are typed; everything else is kept in `extra` so a read-modify-write does
//! not drop data the service sent.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Tunnel access scopes (`TunnelAccessScopes`).
pub mod scopes {
    pub const CREATE: &str = "create";
    pub const MANAGE: &str = "manage";
    pub const MANAGE_PORTS: &str = "manage:ports";
    pub const HOST: &str = "host";
    pub const INSPECT: &str = "inspect";
    pub const CONNECT: &str = "connect";

    /// Every scope the service accepts in `tokenScopes`.
    pub const ALL: &[&str] = &[CREATE, MANAGE, MANAGE_PORTS, HOST, INSPECT, CONNECT];

    /// Whether `scope` is a known tunnel access scope.
    pub fn is_valid(scope: &str) -> bool {
        ALL.contains(&scope)
    }
}

/// Token placeholder in [`TunnelEndpoint::port_uri_format`].
pub const PORT_TOKEN: &str = "{port}";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tunnel {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cluster_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tunnel_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub access_tokens: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub endpoints: Vec<TunnelEndpoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<TunnelPort>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Tunnel {
    /// A tunnel access token whose scope key includes `scope`.
    ///
    /// Keys may be a single scope or a space-separated list of scopes.
    pub fn access_token(&self, scope: &str) -> Option<&str> {
        self.access_tokens
            .iter()
            .find(|(key, token)| !token.is_empty() && key.split(' ').any(|s| s == scope))
            .map(|(_, token)| token.as_str())
    }

    /// `id.cluster`, the form the `devtunnel` CLI prints.
    pub fn display_id(&self) -> String {
        match (&self.tunnel_id, &self.cluster_id) {
            (Some(id), Some(cluster)) => format!("{id}.{cluster}"),
            (Some(id), None) => id.clone(),
            _ => String::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelPort {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cluster_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tunnel_id: Option<String>,
    pub port_number: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub port_forwarding_uris: Vec<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelEndpoint {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub connection_mode: String,
    pub host_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_public_keys: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port_uri_format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tunnel_uri: Option<String>,
    /// Relay URI for hosts (`TunnelRelayTunnelEndpoint.hostRelayUri`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_relay_uri: Option<String>,
    /// Relay URI for clients (`TunnelRelayTunnelEndpoint.clientRelayUri`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_relay_uri: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl TunnelEndpoint {
    /// Connection mode for the service's built-in relay.
    pub const TUNNEL_RELAY: &'static str = "TunnelRelay";

    /// The public web URI for `port`, from [`Self::port_uri_format`].
    pub fn port_uri(&self, port: u16) -> Option<String> {
        self.port_uri_format
            .as_ref()
            .map(|format| format.replace(PORT_TOKEN, &port.to_string()))
    }
}

/// `GET /tunnels` response: tunnels grouped by region.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelListByRegionResponse {
    #[serde(default)]
    pub value: Vec<TunnelListByRegion>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelListByRegion {
    pub region_name: Option<String>,
    pub cluster_id: Option<String>,
    #[serde(default)]
    pub value: Vec<Tunnel>,
}

/// `GET /tunnels/{id}/ports` response.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelPortListResponse {
    #[serde(default)]
    pub value: Vec<TunnelPort>,
}

/// `GET /clusters/recommendations` response.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterRecommendationResponse {
    pub recommended_cluster_id: Option<String>,
    pub preferred_cluster_id: Option<String>,
    #[serde(default)]
    pub is_fallback: bool,
}

/// RFC 7807 problem details the service returns on errors.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ProblemDetails {
    pub title: Option<String>,
    pub detail: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_token_matches_single_and_multi_scope_keys() {
        let mut tunnel = Tunnel::default();
        tunnel
            .access_tokens
            .insert("host connect".into(), "multi".into());
        tunnel
            .access_tokens
            .insert("manage".into(), "single".into());
        assert_eq!(tunnel.access_token("connect"), Some("multi"));
        assert_eq!(tunnel.access_token("host"), Some("multi"));
        assert_eq!(tunnel.access_token("manage"), Some("single"));
        assert_eq!(tunnel.access_token("inspect"), None);
    }

    #[test]
    fn port_uri_substitutes_the_port() {
        let endpoint = TunnelEndpoint {
            port_uri_format: Some("https://abc-{port}.usw2.devtunnels.ms/".into()),
            ..Default::default()
        };
        assert_eq!(
            endpoint.port_uri(4000).as_deref(),
            Some("https://abc-4000.usw2.devtunnels.ms/")
        );
    }

    #[test]
    fn unknown_fields_survive_a_round_trip() {
        let json = r#"{"tunnelId":"t1","clusterId":"usw2","status":{"hostConnectionCount":1}}"#;
        let tunnel: Tunnel = serde_json::from_str(json).unwrap();
        assert_eq!(tunnel.display_id(), "t1.usw2");
        let back = serde_json::to_value(&tunnel).unwrap();
        assert_eq!(back["status"]["hostConnectionCount"], 1);
    }

    #[test]
    fn scope_validation() {
        assert!(scopes::is_valid("connect"));
        assert!(scopes::is_valid("manage:ports"));
        assert!(!scopes::is_valid("admin"));
    }
}
