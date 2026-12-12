use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use devtunnel_sidecar::Error;
use devtunnel_sidecar::api::{Auth, ManagementClient};
use devtunnel_sidecar::auth::{DEV_TUNNELS_GITHUB_CLIENT_ID, DeviceCodeFlow, Endpoints, Provider};
use devtunnel_sidecar::store::Credential;
use serde_json::json;
use wiremock::matchers::{body_string, body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// Returns the queued responses in order, repeating the last one.
struct Sequence {
    responses: Vec<ResponseTemplate>,
    calls: AtomicUsize,
}

impl Respond for Sequence {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let i = self.calls.fetch_add(1, Ordering::SeqCst);
        self.responses[i.min(self.responses.len() - 1)].clone()
    }
}

async fn server_with_device_code() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/device"))
        .and(body_string_contains("client_id=my-app"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "device_code": "dev-123", "user_code": "ABCD-EFGH",
            "verification_uri": "https://example.test/device", "expires_in": 900, "interval": 5
        })))
        .mount(&server)
        .await;
    server
}

fn flow(server: &MockServer, provider: Provider) -> DeviceCodeFlow {
    DeviceCodeFlow::new(provider, "my-app")
        .with_endpoints(Endpoints {
            device_code: format!("{}/device", server.uri()),
            token: format!("{}/token", server.uri()),
        })
        .with_poll_interval(Duration::ZERO)
}

#[tokio::test]
async fn github_sign_in_polls_until_approved() {
    let server = server_with_device_code().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("device_code=dev-123"))
        .respond_with(Sequence {
            responses: vec![
                ResponseTemplate::new(200).set_body_json(json!({"error": "authorization_pending"})),
                ResponseTemplate::new(200)
                    .set_body_json(json!({"error": "slow_down", "interval": 0})),
                ResponseTemplate::new(200)
                    .set_body_json(json!({"access_token": "gho_abc", "token_type": "bearer"})),
            ],
            calls: AtomicUsize::new(0),
        })
        .expect(3)
        .mount(&server)
        .await;

    let shown = Mutex::new(None);
    let cred = flow(&server, Provider::Github)
        .sign_in(|p| *shown.lock().unwrap() = Some(p.clone()))
        .await
        .unwrap();

    let prompt = shown.into_inner().unwrap().unwrap();
    assert_eq!(prompt.user_code, "ABCD-EFGH");
    assert_eq!(prompt.verification_uri, "https://example.test/device");
    assert_eq!(cred.provider, Provider::Github);
    assert_eq!(cred.access_token, "gho_abc");
    assert_eq!(cred.client_id, "my-app");
    assert_eq!(cred.refresh_token, None);
    assert_eq!(
        cred.authorization_header(),
        "github client_id=my-app gho_abc"
    );
}

#[tokio::test]
async fn service_github_login_uses_app_permissions_and_authenticates_management_requests() {
    let server = MockServer::start().await;
    let client_id = Provider::Github.resolve_client_id(None, None).unwrap();
    Mock::given(method("POST"))
        .and(path("/device"))
        // GitHub Apps use app permissions; do not send OAuth scope parameters.
        .and(body_string(format!(
            "client_id={DEV_TUNNELS_GITHUB_CLIENT_ID}"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "device_code": "service-device", "user_code": "TEST-CODE",
            "verification_uri": "https://example.test/device", "expires_in": 900
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains(format!(
            "client_id={DEV_TUNNELS_GITHUB_CLIENT_ID}"
        )))
        .and(body_string_contains("device_code=service-device"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"access_token":"ghu_test"})))
        .expect(1)
        .mount(&server)
        .await;
    let credential = DeviceCodeFlow::new(Provider::Github, client_id)
        .with_endpoints(Endpoints {
            device_code: format!("{}/device", server.uri()),
            token: format!("{}/token", server.uri()),
        })
        .with_poll_interval(Duration::ZERO)
        .sign_in(|_| {})
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = devtunnel_sidecar::store::CredentialStore::in_dir(dir.path());
    store.save(&credential).unwrap();
    let credential = store.load().unwrap().unwrap();
    Mock::given(method("GET"))
        .and(path("/tunnels"))
        .and(header(
            "authorization",
            format!("github client_id={DEV_TUNNELS_GITHUB_CLIENT_ID} ghu_test"),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value":[]})))
        .expect(1)
        .mount(&server)
        .await;
    let client = ManagementClient::with_base(
        server.uri().parse().unwrap(),
        Auth::User(credential.authorization_header()),
    );
    assert!(client.list_tunnels().await.unwrap().is_empty());
}

#[tokio::test]
async fn entra_sign_in_keeps_refresh_token_and_expiry() {
    let server = server_with_device_code().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(Sequence {
            responses: vec![
                // Entra reports pending with HTTP 400.
                ResponseTemplate::new(400).set_body_json(json!({"error": "authorization_pending"})),
                ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": "eyJ.at", "refresh_token": "rt-1", "expires_in": 3600
                })),
            ],
            calls: AtomicUsize::new(0),
        })
        .mount(&server)
        .await;

    let cred = flow(&server, Provider::Microsoft)
        .sign_in(|_| {})
        .await
        .unwrap();
    assert_eq!(cred.authorization_header(), "Bearer eyJ.at");
    assert_eq!(cred.refresh_token.as_deref(), Some("rt-1"));
    assert!(cred.expires_at.unwrap() > devtunnel_sidecar::auth::now_secs());
}

#[tokio::test]
async fn declined_sign_in_is_an_auth_error() {
    let server = server_with_device_code().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"error": "access_denied"})))
        .mount(&server)
        .await;
    let err = flow(&server, Provider::Github)
        .sign_in(|_| {})
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Auth(ref m) if m.contains("declined")),
        "{err}"
    );
}

#[tokio::test]
async fn expired_code_is_an_auth_error() {
    let server = server_with_device_code().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": "expired_token"})))
        .mount(&server)
        .await;
    let err = flow(&server, Provider::Microsoft)
        .sign_in(|_| {})
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Auth(ref m) if m.contains("expired")),
        "{err}"
    );
}

#[tokio::test]
async fn rejected_device_code_request_is_an_auth_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/device"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let err = flow(&server, Provider::Github)
        .sign_in(|_| {})
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Auth(_)), "{err}");
}

fn entra_credential() -> Credential {
    Credential {
        provider: Provider::Microsoft,
        client_id: "my-app".into(),
        access_token: "old".into(),
        refresh_token: Some("rt-1".into()),
        expires_at: Some(0),
    }
}

#[tokio::test]
async fn refresh_rotates_tokens() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("grant_type=refresh_token"))
        .and(body_string_contains("refresh_token=rt-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "new", "expires_in": 3600
        })))
        .mount(&server)
        .await;
    let cred = flow(&server, Provider::Microsoft)
        .refresh(&entra_credential())
        .await
        .unwrap();
    assert_eq!(cred.access_token, "new");
    // The provider did not rotate the refresh token, so the old one is kept.
    assert_eq!(cred.refresh_token.as_deref(), Some("rt-1"));
}

#[tokio::test]
async fn refresh_with_revoked_grant_means_signed_out() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})))
        .mount(&server)
        .await;
    let err = flow(&server, Provider::Microsoft)
        .refresh(&entra_credential())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::NotSignedIn), "{err}");
}
