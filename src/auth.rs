//! Role-based access control with static API keys.
//!
//! Configured as `name:role[+role…]:secret`. With no keys configured, RAIL is open, as it always
//! was, and every caller is `anonymous` holding every role. Redirects are always public: a link
//! printed on a poster cannot present a bearer token.

use std::{fmt, str::FromStr};

use axum::http::{HeaderMap, header::AUTHORIZATION};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    /// May provision links.
    Requester,
    /// May approve pending links for the Change Advisory Board.
    Approver,
    /// May read the link inventory and the audit log.
    Auditor,
    /// Data Protection Officer: may erase links.
    Dpo,
    /// Every role.
    Admin,
}

impl Role {
    pub fn title(self) -> &'static str {
        match self {
            Self::Requester => "Link Requester",
            Self::Approver => "Link Approver",
            Self::Auditor => "Link Auditor",
            Self::Dpo => "Data Protection Officer",
            Self::Admin => "Link Administrator",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.title())
    }
}

impl FromStr for Role {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "requester" => Ok(Self::Requester),
            "approver" => Ok(Self::Approver),
            "auditor" => Ok(Self::Auditor),
            "dpo" => Ok(Self::Dpo),
            "admin" => Ok(Self::Admin),
            other => Err(format!(
                "unknown role {other:?} (expected requester, approver, auditor, dpo or admin)"
            )),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ApiKey {
    pub name: String,
    pub roles: Vec<Role>,
    secret: String,
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiKey")
            .field("name", &self.name)
            .field("roles", &self.roles)
            .finish_non_exhaustive()
    }
}

impl ApiKey {
    /// A stand-in for the secret, for duplicate checks without holding copies of it.
    pub fn fingerprint(&self) -> String {
        use sha2::{Digest, Sha256};
        crate::otel::hex(&Sha256::digest(self.secret.as_bytes()))
    }
}

impl FromStr for ApiKey {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.trim().splitn(3, ':');
        let (Some(name), Some(roles), Some(secret)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err("API keys are name:role[+role]:secret".into());
        };
        if name.is_empty() || secret.is_empty() {
            return Err("API key name and secret must not be empty".into());
        }
        if secret.len() < 8 {
            return Err(format!(
                "the secret for {name} is shorter than 8 characters, which the auditors will notice"
            ));
        }
        Ok(Self {
            name: name.to_owned(),
            roles: roles.split('+').map(str::parse).collect::<Result<_, _>>()?,
            secret: secret.to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub name: String,
    roles: Vec<Role>,
}

impl Principal {
    pub fn anonymous() -> Self {
        Self {
            name: "anonymous".into(),
            roles: vec![Role::Admin],
        }
    }

    pub fn holds(&self, role: Role) -> bool {
        self.roles.iter().any(|&r| r == role || r == Role::Admin)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Denied {
    /// No (or an unknown) bearer token.
    Unauthenticated,
    /// Known caller without the role.
    Forbidden { principal: String, role: Role },
}

/// Constant-time comparison, so the secret cannot be guessed one byte at a time.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// Who is calling, and whether they may do what needs `role`.
pub fn authorize(keys: &[ApiKey], headers: &HeaderMap, role: Role) -> Result<Principal, Denied> {
    if keys.is_empty() {
        return Ok(Principal::anonymous());
    }
    let token = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .ok_or(Denied::Unauthenticated)?;
    let key = keys
        .iter()
        .find(|k| same(&k.secret, token))
        .ok_or(Denied::Unauthenticated)?;
    let principal = Principal {
        name: key.name.clone(),
        roles: key.roles.clone(),
    };
    if principal.holds(role) {
        Ok(principal)
    } else {
        Err(Denied::Forbidden {
            principal: principal.name,
            role,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bearer(token: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
        h
    }

    #[test]
    fn parses_keys_and_checks_roles() {
        let keys: Vec<ApiKey> = [
            "alice:requester:alice-secret",
            "olga:requester+approver:olga-secret",
        ]
        .iter()
        .map(|k| k.parse().unwrap())
        .collect();
        assert_eq!(
            authorize(&keys, &bearer("alice-secret"), Role::Requester)
                .unwrap()
                .name,
            "alice"
        );
        assert_eq!(
            authorize(&keys, &bearer("alice-secret"), Role::Approver),
            Err(Denied::Forbidden {
                principal: "alice".into(),
                role: Role::Approver
            })
        );
        assert!(authorize(&keys, &bearer("olga-secret"), Role::Approver).is_ok());
        assert_eq!(
            authorize(&keys, &bearer("nope"), Role::Requester),
            Err(Denied::Unauthenticated)
        );
        assert_eq!(
            authorize(&keys, &HeaderMap::new(), Role::Requester),
            Err(Denied::Unauthenticated)
        );
        assert!(authorize(&[], &HeaderMap::new(), Role::Dpo).is_ok());
    }

    #[test]
    fn rejects_bad_keys() {
        assert!("alice:requester".parse::<ApiKey>().is_err());
        assert!("alice:wizard:long-enough".parse::<ApiKey>().is_err());
        assert!("alice:requester:short".parse::<ApiKey>().is_err());
        assert!("alice:requester:has:colons:ok".parse::<ApiKey>().is_ok());
    }
}
