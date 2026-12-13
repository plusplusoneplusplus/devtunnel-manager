//! `dtm ui` against a mock tunnel service, with an in-memory secret store.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use auth_sdk::{CredentialStore, Secret};
use devtunnel_sidecar::auth::Accounts;
use devtunnel_sidecar::store::{LEGACY_CREDENTIALS_FILE, SessionStore};
use devtunnel_sidecar::ui::{ConnectCode, QR_KIND, Ui};
use serde_json::{Value, json};
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[derive(Default)]
struct MemoryStore(Mutex<HashMap<String, String>>);

impl CredentialStore for MemoryStore {
    fn read(&self, key: &str) -> auth_sdk::Result<Option<Secret>> {
        Ok(self.0.lock().unwrap().get(key).cloned().map(Secret::new))
    }
    fn write(&self, key: &str, value: &Secret) -> auth_sdk::Result<()> {
        self.0
            .lock()
            .unwrap()
            .insert(key.into(), value.expose().into());
        Ok(())
    }
    fn delete(&self, key: &str) -> auth_sdk::Result<()> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
}

struct Running {
    _dir: tempfile::TempDir,
    origin: String,
    key: String,
    http: reqwest::Client,
    _stop: tokio::sync::oneshot::Sender<()>,
}

impl Running {
    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.http
            .get(format!("{}{path}", self.origin))
            .header("x-dtm-key", &self.key)
    }
    fn post(&self, path: &str, body: Value) -> reqwest::RequestBuilder {
        self.http
            .post(format!("{}{path}", self.origin))
            .header("x-dtm-key", &self.key)
            .json(&body)
    }
}

/// Starts the UI signed in with a GitHub token, talking to `service`.
async fn start(service: &MockServer, signed_in: bool) -> Running {
    let dir = tempfile::tempdir().unwrap();
    let sessions = SessionStore::in_dir(dir.path().join("dtm"));
    if signed_in {
        // The 0.1 credential file is the quickest way to seed a GitHub session.
        std::fs::create_dir_all(sessions.dir()).unwrap();
        std::fs::write(
            sessions.dir().join(LEGACY_CREDENTIALS_FILE),
            json!({"provider": "github", "clientId": "app", "accessToken": "gho_ui"}).to_string(),
        )
        .unwrap();
    }
    let accounts = Accounts::with_secret_store(sessions, Arc::new(MemoryStore::default()));
    let ui = Ui::bind(accounts, Some(service.uri().parse().unwrap()), 0)
        .await
        .unwrap();
    let url = ui.url();
    let (origin, key) = url.split_once("/#key=").unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(ui.serve(async move {
        let _ = stopped.await;
    }));
    Running {
        _dir: dir,
        origin: origin.to_string(),
        key: key.to_string(),
        http: reqwest::Client::builder().no_proxy().build().unwrap(),
        _stop: stop,
    }
}

#[tokio::test]
async fn page_is_served_with_a_strict_policy_and_api_needs_the_key() {
    let service = MockServer::start().await;
    let ui = start(&service, false).await;
    assert!(ui.key.len() == 64);

    let page = ui.http.get(format!("{}/", ui.origin)).send().await.unwrap();
    assert_eq!(page.status(), 200);
    let csp = page.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .to_string();
    assert!(csp.contains("default-src 'none'") && csp.contains("frame-ancestors 'none'"));
    assert!(page.text().await.unwrap().contains("Dev Tunnels"));

    let no_key = ui
        .http
        .get(format!("{}/api/status", ui.origin))
        .send()
        .await
        .unwrap();
    assert_eq!(no_key.status(), 401);
    let wrong_key = ui
        .http
        .get(format!("{}/api/status", ui.origin))
        .header("x-dtm-key", "0".repeat(64))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_key.status(), 401);

    // A DNS-rebinding page would arrive with its own host name.
    let rebind = ui
        .get("/api/status")
        .header("host", "evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(rebind.status(), 403);

    let status: Value = ui
        .get("/api/status")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["session"], Value::Null);
    assert_eq!(status["login"]["state"], "idle");

    // Signed out: tunnel calls say so.
    let tunnels = ui.get("/api/tunnels").send().await.unwrap();
    assert_eq!(tunnels.status(), 401);
    let body: Value = tunnels.json().await.unwrap();
    assert_eq!(body["kind"], "not-signed-in");
}

#[tokio::test]
async fn bad_sign_in_input_is_rejected_up_front() {
    let service = MockServer::start().await;
    let ui = start(&service, false).await;
    let res = ui
        .post("/api/login", json!({"provider": "microsoft", "clientId": "11111111-2222-3333-4444-555555555555", "tenant": "organizations"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 400);
    let body: Value = res.json().await.unwrap();
    assert!(body["error"].as_str().unwrap().contains("tenant"));
    let res = ui
        .post(
            "/api/login",
            json!({"provider": "microsoft", "tenant": "consumers"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 400);
}

#[tokio::test]
async fn lists_tunnels_and_makes_a_connect_qr() {
    let service = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tunnels"))
        .and(header("authorization", "github client_id=app gho_ui"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [{"clusterId": "usw2", "value": [{
                "tunnelId": "alpha", "clusterId": "usw2",
                "ports": [{"portNumber": 4000, "protocol": "http",
                           "portForwardingUris": ["https://abc123-4000.usw2.devtunnels.ms/"]}]
            }]}]
        })))
        .mount(&service)
        .await;
    // exp 4102444800 = 2100-01-01.
    let token = "eyJhbGciOiJub25lIn0.eyJleHAiOjQxMDI0NDQ4MDAsInNjcCI6ImNvbm5lY3QifQ.sig";
    Mock::given(method("GET"))
        .and(path("/tunnels/alpha"))
        .and(query_param("tokenScopes", "connect"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tunnelId": "alpha", "clusterId": "usw2",
            "accessTokens": {"connect": token},
            "ports": [{"portNumber": 4000, "portForwardingUris": ["https://abc123-4000.usw2.devtunnels.ms/"]}]
        })))
        .mount(&service)
        .await;
    let ui = start(&service, true).await;

    let status: Value = ui
        .get("/api/status")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["session"]["provider"], "github");

    let tunnels: Value = ui
        .get("/api/tunnels")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(tunnels[0]["id"], "alpha.usw2");
    assert_eq!(tunnels[0]["ports"][0]["port"], 4000);
    assert_eq!(
        tunnels[0]["ports"][0]["url"],
        "https://abc123-4000.usw2.devtunnels.ms/"
    );
    assert_eq!(tunnels[0]["host"], Value::Null);

    let qr: Value = ui
        .post("/api/tunnels/alpha.usw2/qr", json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(qr["svg"].as_str().unwrap().contains("<svg"));
    assert_eq!(qr["expiresAt"], 4102444800u64);
    let code: ConnectCode = serde_json::from_str(qr["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        code,
        ConnectCode {
            kind: QR_KIND.into(),
            v: 1,
            tunnel: "alpha.usw2".into(),
            url: "https://abc123-4000.usw2.devtunnels.ms/".into(),
            token: token.into(),
            expires_at: Some(4102444800),
        }
    );

    // The user's own sign-in never appears in a QR code.
    assert!(!qr.to_string().contains("gho_ui"));
}
