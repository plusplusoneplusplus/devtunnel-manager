//! Signing in to the Dev Tunnels service, built on auth-sdk.
//!
//! The service accepts a user token in the `Authorization` header as
//! `github client_id=<id> <token>` or `Bearer <Entra token>`. This module only
//! holds Dev Tunnels specifics (app IDs, scopes, header formats); the OAuth
//! flows, token refresh and OS keychain storage come from auth-sdk:
//!
//! - **GitHub:** device-code sign-in. Defaults to the service GitHub app that
//!   Microsoft's Dev Tunnels SDK publishes for client applications. The token
//!   is kept in the OS credential store.
//! - **Microsoft:** browser (PKCE) or device-code sign-in with the caller's
//!   registered Entra app in one tenant (`consumers` for personal accounts).
//!   auth-sdk verifies the ID token, keeps the refresh token in the OS
//!   credential store and refreshes access tokens on demand.
//! - **Azure CLI:** the account `az` is signed in to; nothing is stored.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use auth_sdk::github::{GitHubDeviceSignIn, GitHubDeviceSignInOptions};
use auth_sdk::microsoft::{
    AzureCliOptions, AzureCliSelection, MicrosoftOAuthSignIn, MicrosoftTokenProvider,
    MicrosoftTokenSource, OAuthOptions, ProviderOptions,
};
use auth_sdk::{
    Account, AuthError, AuthSdkCredentialStore, CredentialStore, ErrorCode, Refresh, Secret,
    credential_key,
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::store::{Session, SessionStore};
use crate::{Error, Result};

/// Microsoft's production Dev Tunnels service application (token audience).
pub const DEV_TUNNELS_APP_ID: &str = "46da2f7e-b5ef-422a-88d4-2a7f9de6a0b2";

/// Service GitHub app documented for client applications in Microsoft's SDK.
pub const DEV_TUNNELS_GITHUB_CLIENT_ID: &str = tunnels::contracts::PROD_GITHUB_APP_CLIENT_ID;

/// The fixed Entra tenant that personal Microsoft accounts belong to.
pub const CONSUMERS_TENANT_ID: &str = "9188040d-6c67-4c5b-b112-36a304b66dad";

/// auth-sdk namespace for everything this crate stores.
pub const NAMESPACE: &str = "devtunnel-sidecar";

const MICROSOFT_AUTHORITY: &str = "https://login.microsoftonline.com";
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(900);
const TOKEN_TIMEOUT: Duration = Duration::from_secs(60);
/// Refresh a Microsoft token this many seconds before it expires.
const REFRESH_MARGIN_SECS: u64 = 300;

/// Identity provider for user sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "kebab-case")]
pub enum Provider {
    Github,
    Microsoft,
    /// The Azure CLI's signed-in account (`az login`).
    AzureCli,
}

impl Provider {
    /// Explicit option, environment override, then the service's GitHub app.
    /// Entra has no built-in client identity; its resource ID is not a client ID.
    pub fn resolve_client_id(
        self,
        explicit: Option<String>,
        environment: Option<String>,
    ) -> Result<String> {
        explicit
            .filter(|id| !id.trim().is_empty())
            .or_else(|| environment.filter(|id| !id.trim().is_empty()))
            .or_else(|| match self {
                Self::Github => Some(DEV_TUNNELS_GITHUB_CLIENT_ID.into()),
                Self::Microsoft | Self::AzureCli => None,
            })
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "no OAuth client ID: pass --client-id or set {}",
                    self.client_id_env()
                ))
            })
    }

    /// Environment variable holding the OAuth client ID for this provider.
    pub fn client_id_env(self) -> &'static str {
        match self {
            Provider::Github => "DTM_GITHUB_CLIENT_ID",
            Provider::Microsoft | Provider::AzureCli => "DTM_ENTRA_CLIENT_ID",
        }
    }
}

/// Turns `--tenant` input into a tenant ID. `consumers` means personal
/// Microsoft accounts; `organizations` and `common` are refused because
/// auth-sdk verifies ID tokens against one tenant.
pub fn resolve_tenant(input: &str) -> Result<String> {
    let value = input.trim().to_ascii_lowercase();
    match value.as_str() {
        "consumers" => Ok(CONSUMERS_TENANT_ID.into()),
        "organizations" | "common" => Err(Error::Invalid(
            "pass your organization's tenant ID (a GUID), or `consumers` for a personal Microsoft account".into(),
        )),
        v if is_guid(v) => Ok(value),
        _ => Err(Error::Invalid(format!(
            "tenant must be a tenant ID (GUID) or `consumers`, not `{input}`"
        ))),
    }
}

fn is_guid(v: &str) -> bool {
    v.len() == 36
        && v.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

/// What the user must do to finish signing in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "kind"
)]
pub enum SignInPrompt {
    /// Open `verification_uri` and enter `user_code`.
    DeviceCode {
        verification_uri: String,
        user_code: String,
        /// Seconds until the code expires.
        expires_in: u64,
    },
    /// Open `url` in a browser; it redirects back to a local port.
    Browser { url: String },
}

/// How to run a Microsoft sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MicrosoftFlow {
    #[default]
    Browser,
    DeviceCode,
}

/// Source of the `Authorization` header for user requests. Implemented by
/// [`Authenticator`]; tests and embedders can supply their own.
pub trait UserToken: Send + Sync {
    /// A full header value such as `github client_id=… gho_…` or `Bearer eyJ…`.
    fn authorization(&self) -> Pin<Box<dyn Future<Output = Result<String>> + Send + '_>>;
}

/// The OS credential store, as auth-sdk configures it.
pub fn os_store() -> Arc<dyn CredentialStore> {
    Arc::new(AuthSdkCredentialStore::os())
}

/// Signs in, signs out and hands out tokens for the session in a [`SessionStore`].
#[derive(Clone)]
pub struct Accounts {
    sessions: SessionStore,
    secrets: Arc<dyn CredentialStore>,
}

impl Accounts {
    /// Sessions in `sessions`, secrets in the OS credential store.
    pub fn new(sessions: SessionStore) -> Self {
        Self::with_secret_store(sessions, os_store())
    }

    /// Trusted injection for tests and embedders (GitHub tokens only; Microsoft
    /// refresh tokens always use auth-sdk's default OS store).
    pub fn with_secret_store(sessions: SessionStore, secrets: Arc<dyn CredentialStore>) -> Self {
        Self { sessions, secrets }
    }

    pub fn sessions(&self) -> &SessionStore {
        &self.sessions
    }

    /// The current session, migrating a sidecar 0.1 `credentials.json` first.
    pub fn session(&self) -> Result<Option<Session>> {
        self.migrate_legacy()?;
        self.sessions.load()
    }

    /// GitHub device-code sign-in. `prompt` is called once with the code to show.
    pub async fn sign_in_github(
        &self,
        client_id: String,
        prompt: impl FnOnce(&SignInPrompt),
        cancel: &CancellationToken,
    ) -> Result<Session> {
        // GitHub Apps use their registered permissions rather than OAuth scopes.
        let scopes = if client_id == DEV_TUNNELS_GITHUB_CLIENT_ID {
            vec![]
        } else {
            vec!["read:user".into(), "read:org".into()]
        };
        let flow = GitHubDeviceSignIn::new(GitHubDeviceSignInOptions {
            host: "github.com".into(),
            client_id: client_id.clone(),
            scopes,
        })?;
        self.finish_github(flow, client_id, prompt, cancel).await
    }

    /// Runs an already-configured GitHub flow (tests inject a fake transport).
    pub async fn finish_github(
        &self,
        flow: GitHubDeviceSignIn,
        client_id: String,
        prompt: impl FnOnce(&SignInPrompt),
        cancel: &CancellationToken,
    ) -> Result<Session> {
        let authorization = flow.begin().await?;
        prompt(&SignInPrompt::DeviceCode {
            verification_uri: authorization.code.verification_uri.clone(),
            user_code: authorization.code.user_code.clone(),
            expires_in: (authorization.code.expires_at / 1000).saturating_sub(now_secs()),
        });
        let token = flow.wait(&authorization, cancel).await?;
        self.sign_out().await?;
        self.secrets
            .write(&github_key(&client_id), &token.access_token)?;
        let session = Session {
            provider: Provider::Github,
            client_id: Some(client_id),
            tenant_id: None,
            account_id: None,
            expires_at: token.expires_at.map(|ms| ms / 1000),
        };
        self.sessions.save(&session)?;
        Ok(session)
    }

    /// Microsoft sign-in to `tenant_id` with a registered Entra public-client app.
    pub async fn sign_in_microsoft(
        &self,
        client_id: String,
        tenant_id: String,
        flow: MicrosoftFlow,
        prompt: impl FnOnce(&SignInPrompt),
    ) -> Result<Session> {
        let options = self.oauth_options(&client_id, &tenant_id)?;
        let sign_in = MicrosoftOAuthSignIn::new(options, None, SIGN_IN_TIMEOUT)?;
        let instructions = match flow {
            MicrosoftFlow::Browser => sign_in.begin_browser().await?,
            MicrosoftFlow::DeviceCode => sign_in.begin_device().await?,
        };
        match (instructions.authorization_url, instructions.user_code) {
            (Some(url), _) => prompt(&SignInPrompt::Browser { url }),
            (None, Some(user_code)) => prompt(&SignInPrompt::DeviceCode {
                verification_uri: instructions.verification_uri.unwrap_or_default(),
                user_code,
                expires_in: (instructions.expires_at / 1000).saturating_sub(now_secs()),
            }),
            (None, None) => return Err(Error::Auth("sign-in returned no instructions".into())),
        }
        let result = sign_in.wait().await?;
        let new_account = result.account.id.clone();
        // Replace any previous session, but keep the refresh token just stored
        // when the same account signs in again.
        if let Some(old) = self.sessions.load()?
            && !(old.provider == Provider::Microsoft
                && old.account_id.as_deref() == Some(&new_account)
                && old.client_id.as_deref() == Some(&client_id)
                && old.tenant_id.as_deref() == Some(&tenant_id))
        {
            self.forget(&old).await?;
        }
        let session = Session {
            provider: Provider::Microsoft,
            client_id: Some(client_id),
            tenant_id: Some(tenant_id),
            account_id: Some(new_account),
            expires_at: None,
        };
        self.sessions.save(&session)?;
        Ok(session)
    }

    /// Uses the Azure CLI's signed-in account. Fetches a token once to prove it works.
    pub async fn sign_in_azure_cli(&self) -> Result<Session> {
        let session = Session {
            provider: Provider::AzureCli,
            client_id: None,
            tenant_id: None,
            account_id: None,
            expires_at: None,
        };
        let authenticator = Authenticator::for_session(self, session.clone())?;
        authenticator.authorization().await?;
        self.sign_out().await?;
        self.sessions.save(&session)?;
        Ok(session)
    }

    /// Forgets the signed-in user and their stored tokens. Returns whether anyone was signed in.
    pub async fn sign_out(&self) -> Result<bool> {
        self.migrate_legacy()?;
        let Some(session) = self.sessions.load()? else {
            return Ok(false);
        };
        self.forget(&session).await?;
        self.sessions.clear()?;
        Ok(true)
    }

    async fn forget(&self, session: &Session) -> Result<()> {
        match session.provider {
            Provider::Github => {
                if let Some(client_id) = &session.client_id {
                    self.secrets.delete(&github_key(client_id))?;
                }
            }
            Provider::Microsoft => {
                if let Ok(provider) = self.microsoft_provider(session) {
                    provider
                        .delete_credentials(&CancellationToken::new())
                        .await?;
                }
            }
            Provider::AzureCli => {}
        }
        Ok(())
    }

    /// A token source for the stored session.
    pub fn authenticator(&self) -> Result<Authenticator> {
        let session = self.session()?.ok_or(Error::NotSignedIn)?;
        Authenticator::for_session(self, session)
    }

    fn oauth_options(&self, client_id: &str, tenant_id: &str) -> Result<OAuthOptions> {
        Ok(OAuthOptions {
            namespace: NAMESPACE.into(),
            authority: format!("{MICROSOFT_AUTHORITY}/{tenant_id}"),
            client_id: client_id.into(),
            scopes: vec![
                format!("{DEV_TUNNELS_APP_ID}/.default"),
                "openid".into(),
                "profile".into(),
                "offline_access".into(),
            ],
            target: DEV_TUNNELS_APP_ID.into(),
            resource: None,
            coordination_dir: self.sessions.lock_dir()?,
        })
    }

    fn microsoft_provider(&self, session: &Session) -> Result<MicrosoftTokenProvider> {
        let source = match session.provider {
            Provider::Microsoft => {
                let (Some(client_id), Some(tenant), Some(account)) =
                    (&session.client_id, &session.tenant_id, &session.account_id)
                else {
                    return Err(Error::NotSignedIn);
                };
                MicrosoftTokenSource::OAuth {
                    options: self.oauth_options(client_id, tenant)?,
                    account: Account {
                        id: account.clone(),
                        tenant: tenant.clone(),
                    },
                }
            }
            Provider::AzureCli => MicrosoftTokenSource::AzureCli(AzureCliOptions {
                namespace: NAMESPACE.into(),
                resource: DEV_TUNNELS_APP_ID.into(),
                selection: AzureCliSelection::ActiveAccount,
            }),
            Provider::Github => return Err(Error::Invalid("not a Microsoft session".into())),
        };
        let mut options = ProviderOptions::new(source, Refresh::Auto);
        options.expiry_margin_seconds = REFRESH_MARGIN_SECS;
        options.timeout = TOKEN_TIMEOUT;
        Ok(MicrosoftTokenProvider::new(options)?)
    }

    /// Moves a sidecar 0.1 GitHub token into the OS credential store and
    /// deletes the plain-text file. Microsoft tokens from 0.1 were issued
    /// without an ID token, so those users sign in again.
    fn migrate_legacy(&self) -> Result<()> {
        let Some(legacy) = self.sessions.load_legacy()? else {
            return Ok(());
        };
        if self.sessions.load()?.is_none() && legacy.provider == Provider::Github {
            self.secrets.write(
                &github_key(&legacy.client_id),
                &Secret::new(legacy.access_token),
            )?;
            self.sessions.save(&Session {
                provider: Provider::Github,
                client_id: Some(legacy.client_id),
                tenant_id: None,
                account_id: None,
                expires_at: legacy.expires_at,
            })?;
        }
        self.sessions.remove_legacy()?;
        Ok(())
    }
}

/// Hands out a current `Authorization` header for one session, refreshing
/// Microsoft tokens through auth-sdk as they near expiry.
pub struct Authenticator {
    session: Session,
    kind: Kind,
}

enum Kind {
    Github {
        secrets: Arc<dyn CredentialStore>,
        client_id: String,
    },
    Microsoft(Box<MicrosoftTokenProvider>),
}

impl Authenticator {
    fn for_session(accounts: &Accounts, session: Session) -> Result<Self> {
        let kind = match session.provider {
            Provider::Github => Kind::Github {
                secrets: accounts.secrets.clone(),
                client_id: session.client_id.clone().ok_or(Error::NotSignedIn)?,
            },
            Provider::Microsoft | Provider::AzureCli => {
                Kind::Microsoft(Box::new(accounts.microsoft_provider(&session)?))
            }
        };
        Ok(Self { session, kind })
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    async fn header(&self) -> Result<String> {
        match &self.kind {
            Kind::Github { secrets, client_id } => {
                if self.session.expires_at.is_some_and(|exp| exp <= now_secs()) {
                    return Err(Error::NotSignedIn);
                }
                let token = secrets
                    .read(&github_key(client_id))?
                    .ok_or(Error::NotSignedIn)?;
                Ok(format!("github client_id={client_id} {}", token.expose()))
            }
            Kind::Microsoft(provider) => {
                let token = provider.get_token(false, &CancellationToken::new()).await?;
                Ok(format!("Bearer {}", token.access_token.expose()))
            }
        }
    }
}

impl UserToken for Authenticator {
    fn authorization(&self) -> Pin<Box<dyn Future<Output = Result<String>> + Send + '_>> {
        Box::pin(self.header())
    }
}

fn github_key(client_id: &str) -> String {
    credential_key(&[NAMESPACE, "github", "github.com", client_id])
}

impl From<AuthError> for Error {
    fn from(e: AuthError) -> Self {
        match e.code {
            ErrorCode::LoginRequired
            | ErrorCode::InteractionRequired
            | ErrorCode::TokenExpired
            | ErrorCode::AccountMismatch => Error::NotSignedIn,
            ErrorCode::CliUnavailable => {
                Error::Auth("Azure CLI not found or not signed in; run `az login`".into())
            }
            ErrorCode::AccessDenied => Error::Auth("sign-in was declined".into()),
            ErrorCode::TimedOut => Error::Auth("sign-in timed out".into()),
            ErrorCode::Cancelled => Error::Auth("sign-in was cancelled".into()),
            ErrorCode::InvalidConfiguration => Error::Invalid(
                "invalid sign-in settings (client ID must be a GUID for Microsoft)".into(),
            ),
            ErrorCode::StorageUnavailable
            | ErrorCode::StorageLocked
            | ErrorCode::StorageDenied
            | ErrorCode::StorageFailed => Error::Auth(format!(
                "OS credential store unavailable ({:?}); unlock your keychain or keyring",
                e.code
            )),
            other => Error::Auth(format!("{other:?}")),
        }
    }
}

/// Seconds since the Unix epoch.
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_client_id_precedence() {
        assert_eq!(
            Provider::Github.resolve_client_id(None, None).unwrap(),
            DEV_TUNNELS_GITHUB_CLIENT_ID
        );
        assert_eq!(
            Provider::Github
                .resolve_client_id(None, Some("custom-env".into()))
                .unwrap(),
            "custom-env"
        );
        assert_eq!(
            Provider::Github
                .resolve_client_id(Some("custom-cli".into()), Some("custom-env".into()))
                .unwrap(),
            "custom-cli"
        );
        assert_eq!(
            Provider::Github
                .resolve_client_id(Some(" ".into()), Some(String::new()))
                .unwrap(),
            DEV_TUNNELS_GITHUB_CLIENT_ID
        );
    }

    #[test]
    fn microsoft_requires_its_own_client_id() {
        assert!(
            matches!(Provider::Microsoft.resolve_client_id(None, None), Err(Error::Invalid(m)) if m.contains("DTM_ENTRA_CLIENT_ID"))
        );
    }

    #[test]
    fn tenants() {
        assert_eq!(resolve_tenant("Consumers").unwrap(), CONSUMERS_TENANT_ID);
        assert_eq!(
            resolve_tenant("AAAAAAAA-bbbb-cccc-dddd-eeeeeeeeeeee").unwrap(),
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
        );
        assert!(matches!(
            resolve_tenant("organizations"),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            resolve_tenant("contoso.com"),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn provider_serializes_kebab_case() {
        assert_eq!(
            serde_json::to_string(&Provider::AzureCli).unwrap(),
            "\"azure-cli\""
        );
        assert_eq!(
            serde_json::from_str::<Provider>("\"microsoft\"").unwrap(),
            Provider::Microsoft
        );
        assert_eq!(
            serde_json::from_str::<Provider>("\"github\"").unwrap(),
            Provider::Github
        );
    }

    #[test]
    fn auth_errors_map_to_sidecar_errors() {
        assert!(matches!(
            Error::from(AuthError::new(ErrorCode::LoginRequired)),
            Error::NotSignedIn
        ));
        assert!(matches!(
            Error::from(AuthError::new(ErrorCode::AccessDenied)),
            Error::Auth(_)
        ));
    }
}
