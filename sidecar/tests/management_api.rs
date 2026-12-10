use devtunnel_sidecar::Error;
use devtunnel_sidecar::api::{Auth, GetOptions, ManagementClient};
use devtunnel_sidecar::contracts::TunnelEndpoint;
use devtunnel_sidecar::tunnel_ref::TunnelRef;
use serde_json::json;
use wiremock::matchers::{body_json, header, header_exists, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const API: &str = "2023-09-27-preview";

fn client(server: &MockServer) -> ManagementClient {
    ManagementClient::with_base(
        server.uri().parse().unwrap(),
        Auth::User("github gho_user".into()),
    )
}

fn tref(s: &str) -> TunnelRef {
    s.parse().unwrap()
}

#[tokio::test]
async fn list_flattens_regions_and_sends_user_token() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tunnels"))
        .and(query_param("global", "true"))
        .and(query_param("includePorts", "true"))
        .and(query_param("api-version", API))
        .and(header("authorization", "github gho_user"))
        .and(header_exists("user-agent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                {"regionName": "US West 2", "clusterId": "usw2", "value": [
                    {"tunnelId": "alpha", "clusterId": "usw2", "ports": [{"portNumber": 4000, "protocol": "http"}]}
                ]},
                {"regionName": "Europe West", "clusterId": "euw", "value": [
                    {"tunnelId": "beta", "clusterId": "euw"}
                ]}
            ]
        })))
        .mount(&server)
        .await;

    let tunnels = client(&server).list_tunnels().await.unwrap();
    let ids: Vec<String> = tunnels.iter().map(|t| t.display_id()).collect();
    assert_eq!(ids, vec!["alpha.usw2", "beta.euw"]);
    assert_eq!(tunnels[0].ports[0].port_number, 4000);
}

#[tokio::test]
async fn resolve_finds_the_cluster() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tunnels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [{"clusterId": "usw2", "value": [{"tunnelId": "alpha", "clusterId": "usw2"}]}]
        })))
        .mount(&server)
        .await;
    let c = client(&server);
    assert_eq!(c.resolve(&tref("alpha")).await.unwrap(), tref("alpha.usw2"));
    // Already-qualified references skip the lookup.
    assert_eq!(
        c.resolve(&tref("other.euw")).await.unwrap(),
        tref("other.euw")
    );
    let err = c.resolve(&tref("missing")).await.unwrap_err();
    assert!(
        matches!(err, Error::Service(ref s) if s.is_not_found()),
        "{err}"
    );
}

#[tokio::test]
async fn issue_tokens_requests_scopes_and_picks_them() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tunnels/alpha"))
        .and(query_param("tokenScopes", "connect,host"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tunnelId": "alpha", "clusterId": "usw2",
            "accessTokens": {"connect": "jwt-connect", "host": "jwt-host"}
        })))
        .mount(&server)
        .await;
    let tokens = client(&server)
        .issue_tokens(&tref("alpha.usw2"), &["connect".into(), "host".into()])
        .await
        .unwrap();
    assert_eq!(
        tokens,
        vec![
            ("connect".into(), "jwt-connect".into()),
            ("host".into(), "jwt-host".into())
        ]
    );
}

#[tokio::test]
async fn issue_tokens_reports_a_missing_scope() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tunnels/alpha"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"tunnelId": "alpha"})))
        .mount(&server)
        .await;
    let err = client(&server)
        .issue_tokens(&tref("alpha.usw2"), &["manage".into()])
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Invalid(ref m) if m.contains("manage")),
        "{err}"
    );
}

#[tokio::test]
async fn unknown_scope_is_rejected_before_any_request() {
    let server = MockServer::start().await;
    let err = client(&server)
        .get_tunnel(
            &tref("alpha.usw2"),
            &GetOptions {
                include_ports: false,
                token_scopes: vec!["admin".into()],
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Invalid(_)));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn create_uses_the_recommended_cluster_and_never_overwrites() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/clusters/recommendations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "recommendedClusterId": "usw2", "recommendations": []
        })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/tunnels/alpha"))
        .and(header("if-none-match", "*"))
        .and(header("x-tunnel-cluster-source", "recommended"))
        .and(body_json(json!({"tunnelId": "alpha", "clusterId": "usw2"})))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"tunnelId": "alpha", "clusterId": "usw2"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let t = client(&server).create_tunnel(&tref("alpha")).await.unwrap();
    assert_eq!(t.display_id(), "alpha.usw2");
}

#[tokio::test]
async fn create_falls_back_to_global_routing() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/clusters/recommendations"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/tunnels/alpha"))
        .and(header("x-tunnel-cluster-source", "fallback-error"))
        .and(body_json(json!({"tunnelId": "alpha"})))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"tunnelId": "alpha", "clusterId": "euw"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let t = client(&server).create_tunnel(&tref("alpha")).await.unwrap();
    assert_eq!(t.cluster_id.as_deref(), Some("euw"));
}

#[tokio::test]
async fn create_conflict_and_problem_details_become_service_errors() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/tunnels/alpha"))
        .respond_with(
            ResponseTemplate::new(409)
                .insert_header("VsSaaS-Request-Id", "req-42")
                .set_body_json(json!({"title": "Conflict", "detail": "Tunnel ID already exists."})),
        )
        .mount(&server)
        .await;
    let err = client(&server)
        .create_tunnel(&tref("alpha.usw2"))
        .await
        .unwrap_err();
    match err {
        Error::Service(s) => {
            assert!(s.is_conflict());
            assert_eq!(s.message, "Tunnel ID already exists.");
            assert_eq!(s.request_id.as_deref(), Some("req-42"));
        }
        other => panic!("unexpected {other}"),
    }
}

#[tokio::test]
async fn port_crud() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tunnels/alpha/ports"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [{"portNumber": 4000, "protocol": "http"}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/tunnels/alpha/ports/5000"))
        .and(header("if-none-match", "*"))
        .and(body_json(json!({"portNumber": 5000, "protocol": "http"})))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"portNumber": 5000, "protocol": "http"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/tunnels/alpha/ports/4000"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(true)))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/tunnels/alpha/ports/6000"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let c = client(&server);
    let t = tref("alpha.usw2");
    assert_eq!(c.list_ports(&t).await.unwrap()[0].port_number, 4000);
    assert_eq!(
        c.create_port(&t, 5000, Some("http"))
            .await
            .unwrap()
            .port_number,
        5000
    );
    assert!(c.delete_port(&t, 4000).await.unwrap());
    assert!(!c.delete_port(&t, 6000).await.unwrap());
}

#[tokio::test]
async fn port_url_prefers_port_uri_then_endpoint_format() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tunnels/alpha"))
        .and(query_param("includePorts", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tunnelId": "alpha", "clusterId": "usw2",
            "ports": [{"portNumber": 4000, "portForwardingUris": ["https://abc-4000.usw2.devtunnels.ms/"]}],
            "endpoints": [{"connectionMode": "TunnelRelay", "hostId": "h1",
                           "portUriFormat": "https://abc-{port}.usw2.devtunnels.ms/"}]
        })))
        .mount(&server)
        .await;
    let c = client(&server);
    let t = tref("alpha.usw2");
    assert_eq!(
        c.port_url(&t, 4000).await.unwrap().as_deref(),
        Some("https://abc-4000.usw2.devtunnels.ms/")
    );
    assert_eq!(
        c.port_url(&t, 5000).await.unwrap().as_deref(),
        Some("https://abc-5000.usw2.devtunnels.ms/")
    );
}

#[tokio::test]
async fn endpoint_update_can_use_a_tunnel_token() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/tunnels/alpha/endpoints/h1-relay"))
        .and(query_param("connectionMode", "TunnelRelay"))
        .and(header("authorization", "tunnel jwt-host"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "h1-relay", "connectionMode": "TunnelRelay", "hostId": "h1",
            "hostRelayUri": "wss://usw2-data.rel.tunnels.api.visualstudio.com/api/v1/Host/Connect/alpha"
        })))
        .mount(&server)
        .await;
    let endpoint = TunnelEndpoint {
        id: Some("h1-relay".into()),
        connection_mode: TunnelEndpoint::TUNNEL_RELAY.into(),
        host_id: "h1".into(),
        host_public_keys: vec!["AAAA".into()],
        ..Default::default()
    };
    let result = client(&server)
        .update_endpoint(
            &tref("alpha.usw2"),
            &endpoint,
            Some(&Auth::Tunnel("jwt-host".into())),
        )
        .await
        .unwrap();
    assert!(result.host_relay_uri.unwrap().starts_with("wss://"));
}

#[tokio::test]
async fn unauthorized_is_reported() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tunnels"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let err = client(&server).list_tunnels().await.unwrap_err();
    assert!(
        matches!(err, Error::Service(ref s) if s.is_unauthorized()),
        "{err}"
    );
}
