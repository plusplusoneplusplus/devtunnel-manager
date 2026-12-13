//! Sign-in through auth-sdk with a fake identity provider and an in-memory
//! secret store, then management requests against a mock tunnel service.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use auth_sdk::github::{GitHubDeviceSignIn, GitHubDeviceSignInOptions};
use auth_sdk::oauth::{HttpResponse, HttpTransport};
use auth_sdk::{CredentialStore, Secret, SystemClock};
use devtunnel_sidecar::Error;
use devtunnel_sidecar::api::{Auth, ManagementClient};
use devtunnel_sidecar::auth::{Accounts, DEV_TUNNELS_GITHUB_CLIENT_ID, Provider, SignInPrompt};
use devtunnel_sidecar::store::{LEGACY_CREDENTIALS_FILE, Session, SessionStore};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

type Request = (String, Vec<(String, String)>);

/// Scripted identity provider responses, in order.
struct FakeIdp {
    responses: Mutex<VecDeque<(u16, String)>>,
    requests: Mutex<Vec<Request>>,
}

impl FakeIdp {
    fn new(responses: &[(u16, serde_json::Value)]) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(responses.iter().map(|(s, b)| (*s, b.to_string())).collect()),
            requests: Mutex::default(),
        })
    }
}

#[async_trait::async_trait]
impl HttpTransport for FakeIdp {
    async fn request(
        &self,
        url: &str,
        form: Option<&[(String, String)]>,
    ) -> auth_sdk::Result<HttpResponse> {
        self.requests
            .lock()
            .unwrap()
            .push((url.into(), form.unwrap_or_default().to_vec()));
        let (status, body) = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("response");
        Ok(HttpResponse {
            status,
            body: Secret::new(body),
        })
    }
}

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

fn device_code() -> serde_json::Value {
    json!({
        "device_code": "dev-123", "user_code": "ABCD-EFGH",
        "verification_uri": "https://github.com/login/device", "expires_in": 900, "interval": 1
    })
}

fn github_flow(idp: Arc<FakeIdp>, client_id: &str, scopes: &[&str]) -> GitHubDeviceSignIn {
    GitHubDeviceSignIn::with_transport(
        GitHubDeviceSignInOptions {
            host: "github.com".into(),
            client_id: client_id.into(),
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
        },
        idp,
        Arc::new(SystemClock),
    )
    .unwrap()
}

struct Fixture {
    _dir: tempfile::TempDir,
    sessions: SessionStore,
    secrets: Arc<MemoryStore>,
    accounts: Accounts,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let sessions = SessionStore::in_dir(dir.path().join("dtm"));
    let secrets = Arc::new(MemoryStore::default());
    let accounts = Accounts::with_secret_store(sessions.clone(), secrets.clone());
    Fixture {
        _dir: dir,
        sessions,
        secrets,
        accounts,
    }
}

#[tokio::test(start_paused = true)]
async fn service_github_login_keeps_the_token_out_of_files_and_authenticates_requests() {
    let f = fixture();
    let idp = FakeIdp::new(&[
        (200, device_code()),
        (200, json!({"error": "authorization_pending"})),
        (
            200,
            json!({"access_token": "ghu_test", "token_type": "bearer"}),
        ),
    ]);
    let client_id = Provider::Github.resolve_client_id(None, None).unwrap();
    let mut shown = None;
    let session = f
        .accounts
        .finish_github(
            github_flow(idp.clone(), &client_id, &[]),
            client_id.clone(),
            |p| shown = Some(p.clone()),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(matches!(
        shown,
        Some(SignInPrompt::DeviceCode { ref user_code, .. }) if user_code == "ABCD-EFGH"
    ));
    assert_eq!(session.provider, Provider::Github);
    // GitHub Apps use app permissions; no OAuth scope parameter is sent.
    let requests = idp.requests.lock().unwrap().clone();
    assert!(!requests[0].1.iter().any(|(k, _)| k == "scope"));
    assert!(
        requests[0]
            .1
            .contains(&("client_id".into(), DEV_TUNNELS_GITHUB_CLIENT_ID.into()))
    );

    // The session file is metadata only; the token sits in the secret store.
    let file = std::fs::read_to_string(f.sessions.path()).unwrap();
    assert!(!file.contains("ghu_test"));
    assert_eq!(f.secrets.0.lock().unwrap().len(), 1);

    // Real time for real sockets: paused time would fire reqwest's timeouts at once.
    tokio::time::resume();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tunnels"))
        .and(header(
            "authorization",
            format!("github client_id={DEV_TUNNELS_GITHUB_CLIENT_ID} ghu_test"),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": []})))
        .expect(1)
        .mount(&server)
        .await;
    let client = ManagementClient::with_base(
        server.uri().parse().unwrap(),
        Auth::UserToken(Arc::new(f.accounts.authenticator().unwrap())),
    );
    assert!(client.list_tunnels().await.unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn custom_oauth_app_requests_scopes() {
    let f = fixture();
    let idp = FakeIdp::new(&[
        (200, device_code()),
        (
            200,
            json!({"access_token": "gho_custom", "token_type": "bearer"}),
        ),
    ]);
    f.accounts
        .finish_github(
            github_flow(idp.clone(), "my-app", &["read:user", "read:org"]),
            "my-app".into(),
            |_| {},
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let requests = idp.requests.lock().unwrap().clone();
    assert!(
        requests[0]
            .1
            .contains(&("scope".into(), "read:user read:org".into()))
    );
}

#[tokio::test(start_paused = true)]
async fn declined_sign_in_is_an_auth_error_and_keeps_the_old_session() {
    let f = fixture();
    let old = Session {
        provider: Provider::AzureCli,
        client_id: None,
        tenant_id: None,
        account_id: None,
        expires_at: None,
    };
    f.sessions.save(&old).unwrap();
    let idp = FakeIdp::new(&[
        (200, device_code()),
        (200, json!({"error": "access_denied"})),
    ]);
    let err = f
        .accounts
        .finish_github(
            github_flow(idp, "my-app", &[]),
            "my-app".into(),
            |_| {},
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Auth(m) if m.contains("declined")));
    assert_eq!(f.sessions.load().unwrap(), Some(old));
}

#[tokio::test(start_paused = true)]
async fn sign_out_forgets_token_and_session() {
    let f = fixture();
    let idp = FakeIdp::new(&[
        (200, device_code()),
        (
            200,
            json!({"access_token": "ghu_test", "token_type": "bearer"}),
        ),
    ]);
    f.accounts
        .finish_github(
            github_flow(idp, "my-app", &[]),
            "my-app".into(),
            |_| {},
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(f.accounts.sign_out().await.unwrap());
    assert!(f.secrets.0.lock().unwrap().is_empty());
    assert_eq!(f.accounts.session().unwrap(), None);
    assert!(!f.accounts.sign_out().await.unwrap());
    assert!(matches!(
        f.accounts.authenticator(),
        Err(Error::NotSignedIn)
    ));
}

#[tokio::test]
async fn expired_github_token_means_signed_out() {
    let f = fixture();
    f.sessions
        .save(&Session {
            provider: Provider::Github,
            client_id: Some("my-app".into()),
            tenant_id: None,
            account_id: None,
            expires_at: Some(1),
        })
        .unwrap();
    let auth = f.accounts.authenticator().unwrap();
    let client = ManagementClient::with_base(
        "http://127.0.0.1:9/".parse().unwrap(),
        Auth::UserToken(Arc::new(auth)),
    );
    assert!(matches!(
        client.list_tunnels().await,
        Err(Error::NotSignedIn)
    ));
}

#[tokio::test]
async fn sidecar_0_1_github_credential_file_is_migrated_and_removed() {
    let f = fixture();
    std::fs::create_dir_all(f.sessions.dir()).unwrap();
    let legacy = f.sessions.dir().join(LEGACY_CREDENTIALS_FILE);
    std::fs::write(
        &legacy,
        json!({"provider": "github", "clientId": "my-app", "accessToken": "gho_old"}).to_string(),
    )
    .unwrap();
    let session = f.accounts.session().unwrap().unwrap();
    assert_eq!(session.provider, Provider::Github);
    assert!(!legacy.exists());
    let values: Vec<String> = f.secrets.0.lock().unwrap().values().cloned().collect();
    assert_eq!(values, ["gho_old"]);
}

#[tokio::test]
async fn sidecar_0_1_entra_credential_file_is_removed_and_needs_a_new_sign_in() {
    let f = fixture();
    std::fs::create_dir_all(f.sessions.dir()).unwrap();
    let legacy = f.sessions.dir().join(LEGACY_CREDENTIALS_FILE);
    std::fs::write(
        &legacy,
        json!({
            "provider": "microsoft", "clientId": "app", "accessToken": "eyJ", "refreshToken": "r"
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(f.accounts.session().unwrap(), None);
    assert!(!legacy.exists());
    assert!(f.secrets.0.lock().unwrap().is_empty());
}
