//! Tunnel references as users type them: `my-tunnel` or `my-tunnel.usw2`.

use std::fmt;
use std::str::FromStr;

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

/// Tunnel IDs: lowercase letters, digits and `-`, 3 to 60 characters
/// (a conservative reading of the service's `TunnelConstraints`).
fn valid_tunnel_id(id: &str) -> bool {
    (3..=60).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !id.starts_with('-')
        && !id.ends_with('-')
}

/// Cluster IDs: 2 to 12 lowercase letters and digits, such as `usw2` or `euw`.
fn valid_cluster_id(id: &str) -> bool {
    (2..=12).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

impl FromStr for TunnelRef {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        let (id, cluster) = match s.split_once('.') {
            Some((id, cluster)) => (id, Some(cluster)),
            None => (s, None),
        };
        if !valid_tunnel_id(id) {
            return Err(Error::Invalid(format!(
                "invalid tunnel ID '{id}': use 3-60 lowercase letters, digits or '-'"
            )));
        }
        if let Some(cluster) = cluster
            && !valid_cluster_id(cluster)
        {
            return Err(Error::Invalid(format!("invalid cluster ID '{cluster}'")));
        }
        Ok(Self::new(id, cluster.map(String::from)))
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
