//! Addresses that secrets may be sent to.

use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;

/// An address that is encrypted (`https://`), or on this machine (`http://localhost`).
///
/// Passwords, client secrets and tokens must never cross a network unencrypted, and neither may
/// the keys that sign-ins are checked with. [`SecureUrl::parse`] is the only way to get one of
/// these, so code that takes a `SecureUrl` instead of a `String` cannot forget the check, and
/// nobody can remove it somewhere else. Use it for every new address that gets a secret.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct SecureUrl(String);

impl SecureUrl {
    /// The error does not repeat the address, which can have a secret in it.
    pub fn parse(url: &str) -> Result<Self, &'static str> {
        let secure = reqwest::Url::parse(url).is_ok_and(|parsed| match parsed.scheme() {
            "https" => true,
            "http" => matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
            _ => false,
        });
        if secure {
            Ok(Self(url.to_string()))
        } else {
            Err("must use https:// (except localhost/127.0.0.1)")
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SecureUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

// Not derived, which would skip the check
impl<'de> Deserialize<'de> for SecureUrl {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let url = String::deserialize(deserializer)?;
        Self::parse(&url).map_err(|err| serde::de::Error::custom(format!("the address {err}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_localhost_may_do_without_https() {
        let from_config = |url: &str| serde_json::from_value::<SecureUrl>(url.into());
        for good in [
            "https://a.example",
            "http://localhost:8080",
            "http://127.0.0.1/x",
            "http://[::1]/x",
        ] {
            assert_eq!(SecureUrl::parse(good).unwrap().as_str(), good);
            assert_eq!(from_config(good).unwrap().as_str(), good);
        }
        for bad in [
            "http://a.example",
            "http://localhost.a.example",
            "http://localhost@a.example",
            "ftp://localhost",
            "x",
            "",
        ] {
            assert!(SecureUrl::parse(bad).is_err(), "{bad}");
            assert!(from_config(bad).is_err(), "{bad}");
        }
    }
}
