//! Tunnel references as users type them: `my-tunnel` or `my-tunnel.usw2`.

use std::fmt;
use std::str::FromStr;

use devtunnel_rules::tunnel_ref::{Parsed, parse};

use crate::Error;

/// A tunnel ID with an optional cluster ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelRef {
    pub tunnel_id: String,
    pub cluster_id: Option<String>,
}

impl TunnelRef {
    pub fn new(tunnel_id: impl Into<String>, cluster_id: Option<String>) -> Self {
        Self {
            tunnel_id: tunnel_id.into(),
            cluster_id,
        }
    }
}

impl FromStr for TunnelRef {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        match parse(s.as_bytes()) {
            Parsed::Id => Ok(Self::new(s, None)),
            Parsed::IdAndCluster(dot) => Ok(Self::new(&s[..dot], Some(s[dot + 1..].into()))),
            Parsed::BadId(end) => Err(Error::Invalid(format!(
                "invalid tunnel ID '{}': use 3-60 lowercase letters, digits or '-'",
                &s[..end]
            ))),
            Parsed::BadCluster(dot) => Err(Error::Invalid(format!(
                "invalid cluster ID '{}'",
                &s[dot + 1..]
            ))),
        }
    }
}

impl fmt::Display for TunnelRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.cluster_id {
            Some(c) => write!(f, "{}.{}", self.tunnel_id, c),
            None => f.write_str(&self.tunnel_id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_with_and_without_cluster() {
        let r: TunnelRef = "box-coc.usw2".parse().unwrap();
        assert_eq!(r, TunnelRef::new("box-coc", Some("usw2".into())));
        assert_eq!(r.to_string(), "box-coc.usw2");
        let r: TunnelRef = "box-coc".parse().unwrap();
        assert_eq!(r.cluster_id, None);
        assert_eq!(r.to_string(), "box-coc");
    }

    #[test]
    fn rejects_bad_ids() {
        for bad in [
            "", "ab", "Box", "-abc", "abc-", "a_b_c", "abc.US", "abc.", "abc.a.b",
        ] {
            assert!(
                bad.parse::<TunnelRef>().is_err(),
                "{bad} should be rejected"
            );
        }
    }
}
