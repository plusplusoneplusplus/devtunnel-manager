use std::fmt;

/// Errors returned by the sidecar library.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Network or TLS failure before an HTTP response arrived.
    #[error("request failed: {0}")]
    Http(#[from] reqwest::Error),

    /// The tunnel service answered with a non-success status.
    #[error("{0}")]
    Service(ServiceError),

    /// The identity provider refused or ended a device-code sign-in.
    #[error("sign-in failed: {0}")]
    Auth(String),

    /// No stored credential, or it cannot be used any more.
    #[error("not signed in: run `dtm login` first")]
    NotSignedIn,

    /// Bad input from the caller (tunnel reference, port, scope...).
    #[error("{0}")]
    Invalid(String),

    /// Credential file could not be read or written.
    #[error("credential store: {0}")]
    Io(#[from] std::io::Error),

    /// A response or stored file was not the JSON we expected.
    #[error("unexpected JSON: {0}")]
    Json(#[from] serde_json::Error),
}

/// A non-success response from the tunnel management API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceError {
    pub status: u16,
    /// Best available description: ProblemDetails `detail`, then `title`, then the status text.
    pub message: String,
    /// `VsSaaS-Request-Id` response header, useful when reporting service issues.
    pub request_id: Option<String>,
}

impl ServiceError {
    pub fn is_unauthorized(&self) -> bool {
        self.status == 401
    }
    pub fn is_forbidden(&self) -> bool {
        self.status == 403
    }
    pub fn is_not_found(&self) -> bool {
        self.status == 404
    }
    pub fn is_conflict(&self) -> bool {
        self.status == 409
    }
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "tunnel service returned {}: {}",
            self.status, self.message
        )?;
        if let Some(id) = &self.request_id {
            write!(f, " (request id {id})")?;
        }
        Ok(())
    }
}

pub type Result<T> = std::result::Result<T, Error>;
