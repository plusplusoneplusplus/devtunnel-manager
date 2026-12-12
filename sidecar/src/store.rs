//! Credential storage.
//!
//! One JSON file under the sidecar's config directory, written atomically
//! (temp file + rename) and readable only by the owner on Unix. An OS-keychain
//! backend can replace this later behind the same [`CredentialStore`] API.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::auth::Provider;
use crate::{Error, Result};

/// File name of the credential file inside the config directory.
pub const CREDENTIALS_FILE: &str = "credentials.json";

/// A signed-in user's credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Credential {
    pub provider: Provider,
    /// OAuth client ID the token was issued to; needed to refresh it.
    pub client_id: String,
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Access token expiry in seconds since the Unix epoch, when the provider says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

impl Credential {
    /// The `Authorization` header value the tunnel service expects.
    pub fn authorization_header(&self) -> String {
        match self.provider {
            Provider::Github => {
                format!("github client_id={} {}", self.client_id, self.access_token)
            }
            Provider::Microsoft => format!("Bearer {}", self.access_token),
        }
    }
}

/// Reads and writes the stored credential.
#[derive(Debug, Clone)]
pub struct CredentialStore {
    path: PathBuf,
}

impl CredentialStore {
    /// A store whose credential file lives in `dir`.
    pub fn in_dir(dir: impl AsRef<Path>) -> Self {
        Self {
            path: dir.as_ref().join(CREDENTIALS_FILE),
        }
    }

    /// The default store: `$DTM_HOME`, else the per-user config directory.
    pub fn default_location() -> Result<Self> {
        Ok(Self::in_dir(default_config_dir()?))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The stored credential, or `None` when nobody is signed in.
    pub fn load(&self) -> Result<Option<Credential>> {
        match fs::read(&self.path) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Replaces the stored credential.
    pub fn save(&self, credential: &Credential) -> Result<()> {
        let dir = self
            .path
            .parent()
            .ok_or_else(|| Error::Invalid("credential path has no parent".into()))?;
        fs::create_dir_all(dir)?;
        let tmp = dir.join(format!(".{CREDENTIALS_FILE}.{}.tmp", std::process::id()));
        {
            let mut file = open_private(&tmp)?;
            file.write_all(&serde_json::to_vec_pretty(credential)?)?;
            file.sync_all()?;
        }
        if let Err(e) = fs::rename(&tmp, &self.path) {
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    }

    /// Deletes the stored credential. Returns whether one existed.
    pub fn clear(&self) -> Result<bool> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(unix)]
fn open_private(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn open_private(path: &Path) -> std::io::Result<fs::File> {
    // On Windows the file inherits the per-user profile directory's ACL.
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
}

/// `$DTM_HOME`, else `%APPDATA%\devtunnel-sidecar` on Windows, else
/// `$XDG_CONFIG_HOME/devtunnel-sidecar`, else `~/.config/devtunnel-sidecar`.
pub fn default_config_dir() -> Result<PathBuf> {
    config_dir_from(|name| std::env::var_os(name).filter(|v| !v.is_empty()))
}

fn config_dir_from(env: impl Fn(&str) -> Option<std::ffi::OsString>) -> Result<PathBuf> {
    const APP: &str = "devtunnel-sidecar";
    if let Some(home) = env("DTM_HOME") {
        return Ok(PathBuf::from(home));
    }
    if cfg!(windows)
        && let Some(appdata) = env("APPDATA")
    {
        return Ok(PathBuf::from(appdata).join(APP));
    }
    if let Some(xdg) = env("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(xdg).join(APP));
    }
    if let Some(home) = env("HOME").or_else(|| env("USERPROFILE")) {
        return Ok(PathBuf::from(home).join(".config").join(APP));
    }
    Err(Error::Invalid(
        "cannot find a config directory; set DTM_HOME".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn sample() -> Credential {
        Credential {
            provider: Provider::Github,
            client_id: "client".into(),
            access_token: "gho_secret".into(),
            refresh_token: None,
            expires_at: None,
        }
    }

    #[test]
    fn save_load_clear_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = CredentialStore::in_dir(dir.path().join("nested"));
        assert_eq!(store.load().unwrap(), None);
        store.save(&sample()).unwrap();
        assert_eq!(store.load().unwrap(), Some(sample()));
        let mut updated = sample();
        updated.access_token = "gho_new".into();
        store.save(&updated).unwrap();
        assert_eq!(store.load().unwrap().unwrap().access_token, "gho_new");
        assert!(store.clear().unwrap());
        assert!(!store.clear().unwrap());
        assert_eq!(store.load().unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn credential_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = CredentialStore::in_dir(dir.path());
        store.save(&sample()).unwrap();
        let mode = fs::metadata(store.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn authorization_header_uses_provider_scheme() {
        assert_eq!(
            sample().authorization_header(),
            "github client_id=client gho_secret"
        );
        let entra = Credential {
            provider: Provider::Microsoft,
            access_token: "eyJ".into(),
            ..sample()
        };
        assert_eq!(entra.authorization_header(), "Bearer eyJ");
    }

    #[test]
    fn config_dir_prefers_dtm_home() {
        let env = |name: &str| match name {
            "DTM_HOME" => Some(OsString::from("/custom")),
            "HOME" => Some(OsString::from("/home/u")),
            _ => None,
        };
        assert_eq!(config_dir_from(env).unwrap(), PathBuf::from("/custom"));
    }

    #[cfg(not(windows))]
    #[test]
    fn config_dir_falls_back_to_xdg_then_home() {
        let xdg = |name: &str| match name {
            "XDG_CONFIG_HOME" => Some(OsString::from("/xdg")),
            "HOME" => Some(OsString::from("/home/u")),
            _ => None,
        };
        assert_eq!(
            config_dir_from(xdg).unwrap(),
            PathBuf::from("/xdg/devtunnel-sidecar")
        );
        let home = |name: &str| (name == "HOME").then(|| OsString::from("/home/u"));
        assert_eq!(
            config_dir_from(home).unwrap(),
            PathBuf::from("/home/u/.config/devtunnel-sidecar")
        );
        assert!(config_dir_from(|_| None).is_err());
    }
}
