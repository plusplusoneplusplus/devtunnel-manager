//! Unverified parsing of tunnel access tokens (JWTs).
//!
//! The service signs these tokens; clients only read them for diagnostics and
//! to schedule refreshes. As the Microsoft SDK warns, rely on `exp` and treat
//! every other claim as informational.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use serde_json::Value;

/// Claims read from a tunnel access token.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenClaims {
    pub tunnel_id: Option<String>,
    pub cluster_id: Option<String>,
    pub ports: Vec<u16>,
    pub scopes: Vec<String>,
    pub issuer: Option<String>,
    /// Expiry, in seconds since the Unix epoch.
    pub expires_at: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawClaims {
    tunnel_id: Option<String>,
    cluster_id: Option<String>,
    tunnel_ports: Option<Value>,
    scp: Option<String>,
    iss: Option<String>,
    exp: Option<f64>,
}

/// Parses the claims of `token` without checking its signature.
/// Returns `None` when it is not a three-part JWT with a JSON body.
pub fn parse(token: &str) -> Option<TokenClaims> {
    let mut parts = token.split('.');
    let (_header, body, _sig) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(body.trim_end_matches('=')).ok()?;
    let raw: RawClaims = serde_json::from_slice(&bytes).ok()?;
    let ports = match raw.tunnel_ports {
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|p| u16::try_from(p).ok())
            .into_iter()
            .collect(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_u64().and_then(|p| u16::try_from(p).ok()))
            .collect(),
        _ => Vec::new(),
    };
    Some(TokenClaims {
        tunnel_id: raw.tunnel_id,
        cluster_id: raw.cluster_id,
        ports,
        scopes: raw
            .scp
            .map(|s| {
                s.split(' ')
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default(),
        issuer: raw.iss,
        expires_at: raw.exp.filter(|e| *e >= 0.0).map(|e| e as u64),
    })
}

impl TokenClaims {
    /// Whether the token expires within `margin_secs` of `now_secs`.
    /// A token with no `exp` claim never counts as expiring.
    pub fn expires_within(&self, now_secs: u64, margin_secs: u64) -> bool {
        self.expires_at
            .is_some_and(|exp| exp <= now_secs.saturating_add(margin_secs))
    }
}

/// A short, secret-free description of a token for logs: never the token itself.
pub fn describe(token: &str) -> String {
    match parse(token) {
        None => "token".to_string(),
        Some(c) => {
            let mut parts = Vec::new();
            if let Some(id) = &c.tunnel_id {
                match &c.cluster_id {
                    Some(cluster) => parts.push(format!("tunnel={id}.{cluster}")),
                    None => parts.push(format!("tunnel={id}")),
                }
            }
            if !c.scopes.is_empty() {
                parts.push(format!("scopes=[{}]", c.scopes.join(", ")));
            }
            if let Some(exp) = c.expires_at {
                parts.push(format!("exp={exp}"));
            }
            parts.join(", ")
        }
    }
}

#[cfg(test)]
pub(crate) fn make_test_token(body: &serde_json::Value) -> String {
    let enc = |v: &[u8]| URL_SAFE_NO_PAD.encode(v);
    format!(
        "{}.{}.{}",
        enc(br#"{"alg":"none"}"#),
        enc(body.to_string().as_bytes()),
        enc(b"sig")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_tunnel_claims() {
        let token = make_test_token(&json!({
            "tunnelId": "t1", "clusterId": "usw2", "tunnelPorts": [4000, 5000],
            "scp": "host connect", "iss": "https://tunnels.api.visualstudio.com/", "exp": 1700000000
        }));
        let c = parse(&token).unwrap();
        assert_eq!(c.tunnel_id.as_deref(), Some("t1"));
        assert_eq!(c.cluster_id.as_deref(), Some("usw2"));
        assert_eq!(c.ports, vec![4000, 5000]);
        assert_eq!(c.scopes, vec!["host", "connect"]);
        assert_eq!(c.expires_at, Some(1_700_000_000));
        assert_eq!(
            describe(&token),
            "tunnel=t1.usw2, scopes=[host, connect], exp=1700000000"
        );
    }

    #[test]
    fn single_port_claim_is_a_number() {
        let token = make_test_token(&json!({"tunnelPorts": 8080}));
        assert_eq!(parse(&token).unwrap().ports, vec![8080]);
    }

    #[test]
    fn rejects_non_jwts() {
        assert!(parse("not-a-token").is_none());
        assert!(parse("a.b").is_none());
        assert!(parse("a.b.c.d").is_none());
        assert!(parse("a.!!!.c").is_none());
        assert_eq!(describe("opaque"), "token");
    }

    #[test]
    fn expiry_margin() {
        let c = TokenClaims {
            expires_at: Some(1000),
            ..Default::default()
        };
        assert!(c.expires_within(900, 100));
        assert!(!c.expires_within(800, 100));
        assert!(!TokenClaims::default().expires_within(u64::MAX, 0));
    }
}
