//! API-key authentication and per-key rate limiting.
//!
//! Model: a configured set of keys, each with a role. `admin` keys may
//! invoke *and* manage (upload/delete/list/metrics); `invoke` keys may only
//! invoke. Keys are configured as a comma-separated list where each entry is
//! `key` (role defaults to `admin`) or `key:role`:
//!
//! ```text
//! EDGEWASM_API_KEYS="prod-admin-1,svc-a:invoke,svc-b:invoke"
//! ```
//!
//! Only the **SHA-256 digest** of each key is stored, and presented keys are
//! hashed before lookup, so comparison is over fixed-length digests — there
//! is no length or prefix timing side channel on the key material itself.
//!
//! Rate limiting is a per-key fixed window (`rps` requests per wall-clock
//! second). It is deliberately in-process: honest and dependency-free for a
//! single daemon, and documented as per-replica for multi-node deployments
//! (a shared store like Redis would be the clustered answer).

use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

/// Header carrying the API key.
pub const API_KEY_HEADER: &str = "x-api-key";

/// What a key is allowed to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyRole {
    /// May invoke functions only.
    Invoke,
    /// May invoke and manage (upload / delete / list / metrics).
    Admin,
}

/// The result of a successful authentication: the role and the digest used
/// for rate-limit bucketing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Principal {
    /// Authorized role.
    pub role: KeyRole,
    /// SHA-256 of the presented key (rate-limit bucket identity).
    pub digest: [u8; 32],
}

/// Authentication failure reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    /// No key was presented.
    Missing,
    /// A key was presented but does not match any configured key.
    Invalid,
}

/// Configuration parse failure (fail fast at startup, never silently drop
/// a mistyped key).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// An entry was empty or had no key material.
    EmptyKey,
    /// The role token is not `admin` or `invoke`.
    InvalidRole(String),
    /// The same key appears more than once.
    DuplicateKey(String),
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyKey => write!(f, "empty API key entry"),
            Self::InvalidRole(role) => write!(
                f,
                "invalid API key role `{role}` (expected `admin` or `invoke`)"
            ),
            Self::DuplicateKey(key) => {
                write!(f, "duplicate API key `{key}` in configuration")
            }
        }
    }
}

impl std::error::Error for ParseError {}

/// Per-key fixed-window rate limiter (window = one wall-clock second).
#[derive(Debug, Clone, Default)]
struct FixedWindow {
    /// Requests per second per key; `0` disables limiting.
    rps: u64,
    /// digest → (window_secs, requests_in_window).
    buckets: HashMap<[u8; 32], (u64, u64)>,
}

impl FixedWindow {
    fn new(rps: u64) -> Self {
        Self {
            rps,
            buckets: HashMap::new(),
        }
    }

    /// Record one request for `key` in window `now`; `false` = over budget.
    fn allow_at(&mut self, key: [u8; 32], now: u64) -> bool {
        if self.rps == 0 {
            return true;
        }
        // Bound memory: drop buckets from older windows once the map grows.
        if self.buckets.len() > 10_000 {
            self.buckets.retain(|_, (window, _)| *window == now);
        }
        let entry = self.buckets.entry(key).or_insert((now, 0));
        if entry.0 != now {
            *entry = (now, 0);
        }
        if entry.1 >= self.rps {
            return false;
        }
        entry.1 += 1;
        true
    }
}

/// Authentication configuration: key digests → role, plus the rate limiter.
///
/// An empty key set means authentication is **disabled** (open dev mode);
/// the gateway logs a warning in that case.
#[derive(Debug, Default)]
pub struct AuthConfig {
    keys: HashMap<[u8; 32], KeyRole>,
    limiter: Mutex<FixedWindow>,
}

impl Clone for AuthConfig {
    fn clone(&self) -> Self {
        Self {
            keys: self.keys.clone(),
            limiter: Mutex::new(self.limiter.lock().clone()),
        }
    }
}

/// SHA-256 of a presented key.
fn digest(key: &str) -> [u8; 32] {
    Sha256::digest(key.as_bytes()).into()
}

/// Wall-clock seconds since the epoch.
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl AuthConfig {
    /// Parse a comma-separated `key[:role]` list and an `rps` rate limit.
    ///
    /// # Errors
    ///
    /// Returns [`ParseError`] on empty entries, unknown roles, or duplicate
    /// keys.
    pub fn parse(keys: &str, rate_limit_rps: u64) -> Result<Self, ParseError> {
        let mut parsed = HashMap::new();
        for entry in keys.split(',').map(str::trim) {
            if entry.is_empty() {
                continue; // trailing comma / empty list
            }
            let (key, role) = match entry.split_once(':') {
                Some((key, role)) => (key.trim(), Some(role.trim())),
                None => (entry, None),
            };
            if key.is_empty() {
                return Err(ParseError::EmptyKey);
            }
            let role = match role {
                Some(r) if r.eq_ignore_ascii_case("admin") => KeyRole::Admin,
                Some(r) if r.eq_ignore_ascii_case("invoke") => KeyRole::Invoke,
                Some(r) => return Err(ParseError::InvalidRole(r.to_owned())),
                None => KeyRole::Admin, // bare keys are admin
            };
            let d = digest(key);
            if parsed.insert(d, role).is_some() {
                return Err(ParseError::DuplicateKey(key.to_owned()));
            }
        }
        Ok(Self {
            keys: parsed,
            limiter: Mutex::new(FixedWindow::new(rate_limit_rps)),
        })
    }

    /// True when no keys are configured (open dev mode).
    #[must_use]
    pub fn disabled(&self) -> bool {
        self.keys.is_empty()
    }

    /// Validate a presented key against the configured set.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::Missing`] for an empty/whitespace presentation
    /// and [`AuthError::Invalid`] for a key that matches nothing.
    pub fn authenticate(&self, presented: &str) -> Result<Principal, AuthError> {
        if presented.trim().is_empty() {
            return Err(AuthError::Missing);
        }
        let d = digest(presented);
        let role = *self.keys.get(&d).ok_or(AuthError::Invalid)?;
        Ok(Principal { role, digest: d })
    }

    /// Check the per-key rate limit for an already-authenticated principal.
    #[must_use]
    pub fn allow(&self, principal: &Principal) -> bool {
        self.limiter.lock().allow_at(principal.digest, now_secs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_config_is_disabled() {
        let cfg = AuthConfig::parse("", 0).expect("parses");
        assert!(cfg.disabled());
    }

    #[test]
    fn bare_keys_are_admin() {
        let cfg = AuthConfig::parse("alpha,beta", 0).expect("parses");
        assert!(!cfg.disabled());
        let p = cfg.authenticate("alpha").expect("alpha authenticates");
        assert_eq!(p.role, KeyRole::Admin);
        assert_eq!(cfg.authenticate("beta").expect("beta").role, KeyRole::Admin);
    }

    #[test]
    fn roles_parse_case_insensitively() {
        let cfg = AuthConfig::parse("a:admin,b:invoke,c:INVOKE", 0).expect("parses");
        assert_eq!(cfg.authenticate("a").expect("a").role, KeyRole::Admin);
        assert_eq!(cfg.authenticate("b").expect("b").role, KeyRole::Invoke);
        assert_eq!(cfg.authenticate("c").expect("c").role, KeyRole::Invoke);
    }

    #[test]
    fn unknown_or_missing_keys_fail() {
        let cfg = AuthConfig::parse("a", 0).expect("parses");
        assert_eq!(cfg.authenticate("nope"), Err(AuthError::Invalid));
        assert_eq!(cfg.authenticate("  "), Err(AuthError::Missing));
        assert_eq!(cfg.authenticate(""), Err(AuthError::Missing));
    }

    #[test]
    fn malformed_configs_are_rejected() {
        assert_eq!(
            AuthConfig::parse(":admin", 0).unwrap_err(),
            ParseError::EmptyKey
        );
        assert_eq!(
            AuthConfig::parse("a:superuser", 0).unwrap_err(),
            ParseError::InvalidRole("superuser".to_owned())
        );
        assert_eq!(
            AuthConfig::parse("a,a", 0).unwrap_err(),
            ParseError::DuplicateKey("a".to_owned())
        );
    }

    #[test]
    fn rate_limiter_enforces_window() {
        let mut w = FixedWindow::new(2);
        assert!(w.allow_at([0; 32], 100));
        assert!(w.allow_at([0; 32], 100));
        assert!(!w.allow_at([0; 32], 100)); // third request in same window
        assert!(w.allow_at([0; 32], 101)); // new window resets
        // different key is unaffected
        assert!(w.allow_at([1; 32], 100));
    }

    #[test]
    fn rate_limiter_zero_disables() {
        let mut w = FixedWindow::new(0);
        for _ in 0..1_000 {
            assert!(w.allow_at([7; 32], 100));
        }
    }

    #[test]
    fn presented_key_is_hashed_before_lookup() {
        // Whitespace around a valid key must not authenticate: the stored
        // digest is of the configured key exactly.
        let cfg = AuthConfig::parse("secret", 0).expect("parses");
        assert_eq!(cfg.authenticate(" secret"), Err(AuthError::Invalid));
    }
}
