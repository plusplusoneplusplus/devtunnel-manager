//! OAuth 2.0 device-code sign-in (RFC 8628) against GitHub or Microsoft Entra ID.
//!
//! The tunnel service accepts the resulting user token in the `Authorization`
//! header as `github client_id=<id> <token>` or `Bearer <token>`. GitHub login
//! defaults to the service GitHub app published in Microsoft's Dev Tunnels SDK.
//! Entra login requires the caller's own registered public-client app.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::store::Credential;
use crate::{Error, Result, USER_AGENT};

/// Microsoft's production Dev Tunnels service application (token audience).
pub const DEV_TUNNELS_APP_ID: &str = "46da2f7e-b5ef-422a-88d4-2a7f9de6a0b2";

/// Service GitHub app documented for client applications in Microsoft's SDK.
pub const DEV_TUNNELS_GITHUB_CLIENT_ID: &str = tunnels::contracts::PROD_GITHUB_APP_CLIENT_ID;

const DEVICE_CODE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// Identity provider for user sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Github,
    Microsoft,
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
                Self::Microsoft => None,
            })
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "no OAuth client ID: pass --client-id or set {}",
                    self.client_id_env()
                ))
            })
    }

    /// Authorization scheme the tunnel service expects for this provider's tokens.
    pub fn auth_scheme(self) -> &'static str {
        match self {
            Provider::Github => "github",
            Provider::Microsoft => "Bearer",
        }
    }

    /// Environment variable holding the OAuth client ID for this provider.
    pub fn client_id_env(self) -> &'static str {
        match self {
            Provider::Github => "DTM_GITHUB_CLIENT_ID",
            Provider::Microsoft => "DTM_ENTRA_CLIENT_ID",
        }
    }

    /// Production device-code endpoints for this provider.
    pub fn endpoints(self) -> Endpoints {
        match self {
            Provider::Github => Endpoints {
                device_code: "https://github.com/login/device/code".into(),
                token: "https://github.com/login/oauth/access_token".into(),
            },
            Provider::Microsoft => Endpoints {
                device_code:
                    "https://login.microsoftonline.com/organizations/oauth2/v2.0/devicecode".into(),
                token: "https://login.microsoftonline.com/organizations/oauth2/v2.0/token".into(),
            },
        }
    }

    /// OAuth scopes to request.
    pub fn default_scopes(self) -> String {
        match self {
            Provider::Github => "read:user read:org".into(),
            Provider::Microsoft => {
                format!("{DEV_TUNNELS_APP_ID}/.default offline_access openid profile")
            }
        }
    }
}

/// Device-code and token endpoint URLs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    pub device_code: String,
    pub token: String,
}

/// What the user must do to finish signing in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceCodePrompt {
    pub verification_uri: String,
    pub user_code: String,
    /// Seconds until the code expires.
    pub expires_in: u64,
}

#[derive(Debug, Deserialize)]
struct DeviceCodeResponse {
    device_code: String,
    user_code: String,
    #[serde(alias = "verification_url")]
    verification_uri: String,
    expires_in: u64,
    #[serde(default)]
    interval: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    error: Option<String>,
    error_description: Option<String>,
    #[serde(default)]
    interval: Option<u64>,
}

/// A device-code sign-in client for one provider and OAuth app.
#[derive(Debug, Clone)]
pub struct DeviceCodeFlow {
    http: reqwest::Client,
    provider: Provider,
    client_id: String,
    scopes: String,
    endpoints: Endpoints,
    /// Overrides the provider's polling interval (tests use zero).
    poll_interval: Option<Duration>,
}

impl DeviceCodeFlow {
    pub fn new(provider: Provider, client_id: impl Into<String>) -> Self {
        let client_id = client_id.into();
        // GitHub Apps use their registered permissions rather than OAuth scopes.
        let scopes = if provider == Provider::Github && client_id == DEV_TUNNELS_GITHUB_CLIENT_ID {
            String::new()
        } else {
            provider.default_scopes()
        };
        Self {
            http: reqwest::Client::builder()
                .user_agent(USER_AGENT)
                .timeout(Duration::from_secs(30))
                .build()
                .expect("static reqwest config"),
            provider,
            client_id,
            scopes,
            endpoints: provider.endpoints(),
            poll_interval: None,
        }
    }

    pub fn with_endpoints(mut self, endpoints: Endpoints) -> Self {
        self.endpoints = endpoints;
        self
    }

    pub fn with_scopes(mut self, scopes: impl Into<String>) -> Self {
        self.scopes = scopes.into();
        self
    }

    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = Some(interval);
        self
    }

    /// Runs the whole flow: requests a code, calls `prompt` so the caller can
    /// show it, then polls until the user approves, declines, or the code expires.
    pub async fn sign_in(&self, prompt: impl FnOnce(&DeviceCodePrompt)) -> Result<Credential> {
        let mut form = vec![("client_id", self.client_id.as_str())];
        if !self.scopes.is_empty() {
            form.push(("scope", self.scopes.as_str()));
        }
        let code: DeviceCodeResponse = self
            .http
            .post(&self.endpoints.device_code)
            .header("Accept", "application/json")
            .form(&form)
            .send()
            .await?
            .error_for_status()
            .map_err(|e| Error::Auth(format!("device code request rejected: {e}")))?
            .json()
            .await?;

        prompt(&DeviceCodePrompt {
            verification_uri: code.verification_uri.clone(),
            user_code: code.user_code.clone(),
            expires_in: code.expires_in,
        });

        let mut interval = Duration::from_secs(code.interval.unwrap_or(5).max(1));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(code.expires_in);
        loop {
            tokio::time::sleep(self.poll_interval.unwrap_or(interval)).await;
            if tokio::time::Instant::now() > deadline {
                return Err(Error::Auth("the sign-in code expired".into()));
            }
            let response = self
                .request_token(&[
                    ("client_id", self.client_id.as_str()),
                    ("grant_type", DEVICE_CODE_GRANT),
                    ("device_code", code.device_code.as_str()),
                ])
                .await?;
            match response.error.as_deref() {
                None => return self.credential_from(response, None),
                Some("authorization_pending") => {}
                Some("slow_down") => {
                    // RFC 8628 3.5: add 5 seconds, or use the interval the server sends.
                    interval = response
                        .interval
                        .map(Duration::from_secs)
                        .unwrap_or(interval + Duration::from_secs(5));
                }
                Some("expired_token") => {
                    return Err(Error::Auth("the sign-in code expired".into()));
                }
                Some("access_denied") | Some("authorization_declined") => {
                    return Err(Error::Auth("sign-in was declined".into()));
                }
                Some(other) => return Err(token_error(other, response.error_description)),
            }
        }
    }

    /// Exchanges a refresh token for a new access token (Entra only; GitHub
    /// OAuth app tokens do not expire unless the app opts in).
    pub async fn refresh(&self, credential: &Credential) -> Result<Credential> {
        let refresh_token = credential
            .refresh_token
            .as_deref()
            .ok_or(Error::NotSignedIn)?;
        let response = self
            .request_token(&[
                ("client_id", self.client_id.as_str()),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
                ("scope", self.scopes.as_str()),
            ])
            .await?;
        if let Some(error) = response.error.as_deref() {
            return Err(match error {
                "invalid_grant" => Error::NotSignedIn,
                other => token_error(other, response.error_description),
            });
        }
        self.credential_from(response, Some(refresh_token))
    }

    async fn request_token(&self, form: &[(&str, &str)]) -> Result<TokenResponse> {
        // Both providers return errors such as `authorization_pending` in a JSON
        // body, with 200 (GitHub) or 400 (Entra), so the status is not checked here.
        let response = self
            .http
            .post(&self.endpoints.token)
            .header("Accept", "application/json")
            .form(form)
            .send()
            .await?;
        let status = response.status();
        let body = response.text().await?;
        serde_json::from_str(&body).map_err(|_| {
            Error::Auth(format!(
                "token endpoint returned {status} with an unreadable body"
            ))
        })
    }

    fn credential_from(
        &self,
        response: TokenResponse,
        previous_refresh: Option<&str>,
    ) -> Result<Credential> {
        let access_token = response
            .access_token
            .filter(|t| !t.is_empty())
            .ok_or_else(|| Error::Auth("token endpoint returned no access token".into()))?;
        Ok(Credential {
            provider: self.provider,
            client_id: self.client_id.clone(),
            access_token,
            refresh_token: response
                .refresh_token
                .or(previous_refresh.map(String::from)),
            expires_at: response.expires_in.map(|secs| now_secs() + secs),
        })
    }
}

fn token_error(code: &str, description: Option<String>) -> Error {
    match description {
        Some(d) => Error::Auth(format!("{code}: {d}")),
        None => Error::Auth(code.to_string()),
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
        assert_eq!(
            Provider::Microsoft
                .resolve_client_id(None, Some("entra-app".into()))
                .unwrap(),
            "entra-app"
        );
    }

    #[test]
    fn provider_schemes_and_scopes() {
        assert_eq!(Provider::Github.auth_scheme(), "github");
        assert_eq!(Provider::Microsoft.auth_scheme(), "Bearer");
        assert!(
            Provider::Microsoft
                .default_scopes()
                .starts_with(DEV_TUNNELS_APP_ID)
        );
        assert!(
            Provider::Microsoft
                .default_scopes()
                .contains("offline_access")
        );
        assert_eq!(Provider::Github.default_scopes(), "read:user read:org");
    }

    #[test]
    fn provider_serializes_lowercase() {
        assert_eq!(
            serde_json::to_string(&Provider::Github).unwrap(),
            "\"github\""
        );
        assert_eq!(
            serde_json::from_str::<Provider>("\"microsoft\"").unwrap(),
            Provider::Microsoft
        );
    }
}
