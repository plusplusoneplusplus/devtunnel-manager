//! Sign-in state on disk.
//!
//! Secrets never touch this directory: tokens live in the OS credential store
//! through auth-sdk. The directory holds `session.json` (provider, account and
//! tenant IDs, written atomically, owner-only on Unix) and `locks/`, auth-sdk's
//! private coordination directory.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::auth::Provider;
use crate::{Error, Result};

/// File name of the session file inside the config directory.
pub const SESSION_FILE: &str = "session.json";
/// Plain-text credential file written by sidecar 0.1; migrated and removed on first use.
pub const LEGACY_CREDENTIALS_FILE: &str = "credentials.json";

/// Who is signed in, without any secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub provider: Provider,
    /// OAuth client ID (GitHub or Entra). Absent for Azure CLI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// Entra tenant ID (Microsoft only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    /// Entra object ID of the signed-in user (Microsoft only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// GitHub token expiry in seconds since the Unix epoch, when GitHub says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

/// The sidecar 0.1 credential file, read only to migrate it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegacyCredential {
    pub provider: Provider,
    pub client_id: String,
    pub access_token: String,
    #[serde(default)]
    pub expires_at: Option<u64>,
}

/// Reads and writes the session file and owns the lock directory.
#[derive(Debug, Clone)]
pub struct SessionStore {
    dir: PathBuf,
}

impl SessionStore {
    /// A store rooted at `dir`.
    pub fn in_dir(dir: impl AsRef<Path>) -> Self {
        Self {
            dir: dir.as_ref().to_path_buf(),
        }
    }

    /// The default store: `$DTM_HOME`, else the per-user config directory.
    pub fn default_location() -> Result<Self> {
        Ok(Self::in_dir(default_config_dir()?))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(SESSION_FILE)
    }

    pub(crate) fn legacy_path(&self) -> PathBuf {
        self.dir.join(LEGACY_CREDENTIALS_FILE)
    }

    /// auth-sdk's coordination directory: absolute and private, created on demand.
    pub fn lock_dir(&self) -> Result<PathBuf> {
        let dir = std::path::absolute(self.dir.join("locks"))?;
        create_private_dir(&self.dir)?;
        create_private_dir(&dir)?;
        Ok(dir)
    }

    /// The stored session, or `None` when nobody is signed in.
    pub fn load(&self) -> Result<Option<Session>> {
        read_json(&self.path())
    }

    pub(crate) fn load_legacy(&self) -> Result<Option<LegacyCredential>> {
        read_json(&self.legacy_path())
    }

    pub(crate) fn remove_legacy(&self) -> Result<bool> {
        remove(&self.legacy_path())
    }

    /// Replaces the stored session.
    pub fn save(&self, session: &Session) -> Result<()> {
        create_private_dir(&self.dir)?;
        let path = self.path();
        let tmp = self
            .dir
            .join(format!(".{SESSION_FILE}.{}.tmp", std::process::id()));
        {
            let mut file = open_private(&tmp)?;
            file.write_all(&serde_json::to_vec_pretty(session)?)?;
            file.sync_all()?;
        }
        if let Err(e) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    }

    /// Deletes the session file. Returns whether one existed.
    pub fn clear(&self) -> Result<bool> {
        remove(&self.path())
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn remove(path: &Path) -> Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if !dir.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    // auth-sdk refuses a coordination directory that group or others can open.
    let mode = fs::metadata(dir)?.permissions().mode();
    if mode & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode & 0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> Result<()> {
    // On Windows the directory inherits the per-user profile directory's ACL.
    fs::create_dir_all(dir)?;
    Ok(())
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

    fn sample() -> Session {
        Session {
            provider: Provider::Microsoft,
            client_id: Some("11111111-2222-3333-4444-555555555555".into()),
            tenant_id: Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".into()),
            account_id: Some("99999999-8888-7777-6666-555555555555".into()),
            expires_at: None,
        }
    }

    #[test]
    fn save_load_clear_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::in_dir(dir.path().join("nested"));
        assert_eq!(store.load().unwrap(), None);
        store.save(&sample()).unwrap();
        assert_eq!(store.load().unwrap(), Some(sample()));
        assert!(store.clear().unwrap());
        assert!(!store.clear().unwrap());
        assert_eq!(store.load().unwrap(), None);
    }

    #[test]
    fn session_file_has_no_secret_fields() {
        let json = serde_json::to_value(sample()).unwrap();
        let keys: Vec<_> = json.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["accountId", "clientId", "provider", "tenantId"]);
    }

    #[cfg(unix)]
    #[test]
    fn session_file_and_lock_dir_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::in_dir(dir.path().join("home"));
        store.save(&sample()).unwrap();
        let mode = fs::metadata(store.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let locks = store.lock_dir().unwrap();
        assert!(locks.is_absolute());
        let mode = fs::metadata(&locks).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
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
