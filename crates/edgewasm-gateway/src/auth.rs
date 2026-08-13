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
//! second) with two backends:
//!
//! - `Local` — in-process, dependency-free, correct for a single daemon.
//! - `Redis` — distributed fixed window via an atomic INCR + EXPIRE Lua
//!   script, correct for multi-replica deployments (shared per-key budgets).
//!
//! The Redis backend fails **closed**: if the store is unreachable the
//! gateway answers `503 rate_limiter_unavailable` rather than letting every
//! request through.

use parking_lot::Mutex;
use redis::aio::ConnectionManager;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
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
    /// The Redis backend could not be reached at startup.
    RedisUnavailable(String),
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
            Self::RedisUnavailable(reason) => {
                write!(f, "rate limiter backend unavailable: {reason}")
            }
        }
    }
}

impl std::error::Error for ParseError {}

/// Failure mode for a rate-limit check against a live backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitError {
    /// The backend (e.g. Redis) could not be reached; the check could not be
    /// evaluated. Gateways map this to `503 rate_limiter_unavailable` — fail
    /// closed, never open.
    BackendUnavailable,
}

impl fmt::Display for RateLimitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BackendUnavailable => write!(f, "rate limiter backend unavailable"),
        }
    }
}

impl std::error::Error for RateLimitError {}

/// Which rate-limit backend to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RateLimitBackend {
    /// In-process fixed window (single daemon).
    #[default]
    Local,
    /// Distributed fixed window via Redis (multi-replica deployments).
    Redis,
}

impl RateLimitBackend {
    /// Stable lowercase identifier (also the CLI/env value).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Redis => "redis",
        }
    }
}

impl FromStr for RateLimitBackend {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "local" => Ok(Self::Local),
            "redis" => Ok(Self::Redis),
            other => Err(format!(
                "unknown rate-limit backend `{other}` (expected `local` or `redis`)"
            )),
        }
    }
}

impl fmt::Display for RateLimitBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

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

/// Concrete rate-limit backend state.
#[derive(Debug)]
enum Limiter {
    /// In-process fixed window (single daemon).
    Local(Mutex<FixedWindow>),
    /// Distributed fixed window via Redis.
    Redis {
        /// Multiplexed async connection manager (cloneable, self-healing).
        conn: ConnectionManager,
        /// Requests per second per key; `0` disables limiting.
        rps: u64,
    },
}

impl Default for Limiter {
    fn default() -> Self {
        Self::Local(Mutex::new(FixedWindow::default()))
    }
}

impl Clone for Limiter {
    fn clone(&self) -> Self {
        match self {
            Self::Local(m) => Self::Local(Mutex::new(m.lock().clone())),
            Self::Redis { conn, rps } => Self::Redis {
                conn: conn.clone(),
                rps: *rps,
            },
        }
    }
}

/// Authentication configuration: key digests → role, plus the rate limiter.
///
/// An empty key set means authentication is **disabled** (open dev mode);
/// the gateway logs a warning in that case.
#[derive(Debug, Default)]
pub struct AuthConfig {
    keys: HashMap<[u8; 32], KeyRole>,
    limiter: Limiter,
}

impl Clone for AuthConfig {
    fn clone(&self) -> Self {
        Self {
            keys: self.keys.clone(),
            limiter: self.limiter.clone(),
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

/// Lowercase hex encoding of a digest (no external dep needed).
fn hex_digest(d: [u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(64);
    for b in d {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// Redis key for one key in one fixed window: `ewr:rl:<hex-digest>:<secs>`.
fn redis_window_key(digest: [u8; 32], now_secs: u64) -> String {
    format!("ewr:rl:{}:{}", hex_digest(digest), now_secs)
}

/// Atomic fixed-window Lua: INCR, set EXPIRE on first hit, allow if the
/// count is within budget. Single round-trip, no read-modify-write races
/// between replicas.
fn redis_allow_script() -> redis::Script {
    redis::Script::new(
        r"
        local c = redis.call('INCR', KEYS[1])
        if c == 1 then
            redis.call('EXPIRE', KEYS[1], 2)
        end
        return c <= tonumber(ARGV[1])
        ",
    )
}

/// Parse the `key[:role]` list into a digest → role map.
fn parse_keys(keys: &str) -> Result<HashMap<[u8; 32], KeyRole>, ParseError> {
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
    Ok(parsed)
}

impl AuthConfig {
    /// Parse a comma-separated `key[:role]` list and an `rps` rate limit,
    /// using the in-process local backend.
    ///
    /// # Errors
    ///
    /// Returns [`ParseError`] on empty entries, unknown roles, or duplicate
    /// keys.
    pub fn parse(keys: &str, rate_limit_rps: u64) -> Result<Self, ParseError> {
        Ok(Self {
            keys: parse_keys(keys)?,
            limiter: Limiter::Local(Mutex::new(FixedWindow::new(rate_limit_rps))),
        })
    }

    /// Parse keys and build the selected rate-limit backend.
    ///
    /// The Redis backend connects eagerly at startup: an unreachable store is
    /// a hard startup failure (`RedisUnavailable`), never a silent
    /// fail-open at request time.
    ///
    /// # Errors
    ///
    /// Returns [`ParseError`] on malformed keys, a bad Redis URL, or an
    /// unreachable Redis store.
    pub async fn parse_backend(
        keys: &str,
        rate_limit_rps: u64,
        backend: RateLimitBackend,
        redis_url: &str,
    ) -> Result<Self, ParseError> {
        let keys = parse_keys(keys)?;
        let limiter = match backend {
            RateLimitBackend::Local => Limiter::Local(Mutex::new(FixedWindow::new(rate_limit_rps))),
            RateLimitBackend::Redis => {
                let client = redis::Client::open(redis_url)
                    .map_err(|e| ParseError::RedisUnavailable(e.to_string()))?;
                let conn = client
                    .get_connection_manager()
                    .await
                    .map_err(|e| ParseError::RedisUnavailable(e.to_string()))?;
                Limiter::Redis {
                    conn,
                    rps: rate_limit_rps,
                }
            }
        };
        Ok(Self { keys, limiter })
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
    ///
    /// `Ok(true)` = within budget, `Ok(false)` = over budget (429). An
    /// `Err` means the backend could not evaluate the check (503) — the
    /// gateway fails closed rather than admitting unbounded traffic.
    ///
    /// # Errors
    ///
    /// Returns [`RateLimitError::BackendUnavailable`] when the backend
    /// cannot be reached.
    pub async fn allow(&self, principal: &Principal) -> Result<bool, RateLimitError> {
        match &self.limiter {
            Limiter::Local(limiter) => Ok(limiter.lock().allow_at(principal.digest, now_secs())),
            Limiter::Redis { conn, rps } => {
                if *rps == 0 {
                    return Ok(true);
                }
                let key = redis_window_key(principal.digest, now_secs());
                let allowed: bool = redis_allow_script()
                    .key(key)
                    .arg(*rps)
                    .invoke_async(&mut conn.clone())
                    .await
                    .map_err(|_| RateLimitError::BackendUnavailable)?;
                Ok(allowed)
            }
        }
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

    #[test]
    fn backend_parse_roundtrip() {
        assert_eq!(
            "local".parse::<RateLimitBackend>().expect("local"),
            RateLimitBackend::Local
        );
        assert_eq!(
            "REDIS".parse::<RateLimitBackend>().expect("redis"),
            RateLimitBackend::Redis
        );
        assert!("nope".parse::<RateLimitBackend>().is_err());
        assert_eq!(RateLimitBackend::Redis.to_string(), "redis");
    }

    #[test]
    fn redis_window_key_is_stable() {
        // digest of "k" (deterministic), fixed window
        assert_eq!(
            redis_window_key(digest("k"), 1_700_000_000),
            format!("ewr:rl:{}:1700000000", hex_digest(digest("k")))
        );
        // two windows differ only in the suffix
        assert_ne!(
            redis_window_key(digest("k"), 1),
            redis_window_key(digest("k"), 2)
        );
        // two keys differ in the digest portion
        assert_ne!(
            redis_window_key(digest("a"), 1),
            redis_window_key(digest("b"), 1)
        );
        assert_eq!(hex_digest(digest("k")).len(), 64);
    }

    #[tokio::test]
    async fn local_allow_still_works_async() {
        let cfg = AuthConfig::parse("k", 2).expect("parses");
        let p = cfg.authenticate("k").expect("authenticates");
        let mut allowed = 0;
        for _ in 0..1_000 {
            if cfg.allow(&p).await.expect("checked") {
                allowed += 1;
            }
        }
        // rps = 2 per second; a burst can cross at most a couple of window
        // boundaries, so only a handful may succeed. Upper bound keeps the
        // test deterministic (no wall-clock flake).
        assert!(allowed <= 6, "too many requests allowed: {allowed}");
    }

    #[tokio::test]
    async fn redis_backend_fails_fast_when_unreachable() {
        // Port 1 is never listening: startup must fail, not silently open.
        let err = AuthConfig::parse_backend("k", 2, RateLimitBackend::Redis, "redis://127.0.0.1:1")
            .await
            .expect_err("unreachable redis must fail at startup");
        assert!(
            matches!(err, ParseError::RedisUnavailable(_)),
            "got {err:?}"
        );
    }

    /// Live window-boundary semantics of the Redis fixed-window limiter.
    ///
    /// Gated on `EDGEWASM_TEST_REDIS_URL` (skips when unset, so the suite
    /// runs without a Redis). Uses fixed synthetic window numbers passed to
    /// [`redis_window_key`], so the assertions are deterministic — no
    /// wall-clock flakes. Verifies: budget within one window, a fresh budget
    /// on the next window, per-key isolation, and that over-budget keys get
    /// a fresh budget after a window rollover.
    #[tokio::test]
    async fn redis_window_boundary_semantics() {
        const RPS: u64 = 2;
        const WINDOW_ONE: u64 = 1_700_000_000;
        const WINDOW_TWO: u64 = 1_700_000_001;

        let Ok(url) = std::env::var("EDGEWASM_TEST_REDIS_URL") else {
            eprintln!("skipping: EDGEWASM_TEST_REDIS_URL not set (no live Redis)");
            return;
        };
        let client = redis::Client::open(url).expect("redis url parses");
        let mut conn = client
            .get_connection_manager()
            .await
            .expect("redis connects");
        let script = redis_allow_script();

        let alice_first_window = redis_window_key(digest("a"), WINDOW_ONE);
        let alice_next_window = redis_window_key(digest("a"), WINDOW_TWO);
        let bob_first_window = redis_window_key(digest("b"), WINDOW_ONE);

        // budget within a single window: rps=2 allows exactly 2
        let allowed: bool = script
            .key(&alice_first_window)
            .arg(RPS)
            .invoke_async(&mut conn)
            .await
            .expect("script runs");
        assert!(allowed, "1st in window allowed");
        let allowed: bool = script
            .key(&alice_first_window)
            .arg(RPS)
            .invoke_async(&mut conn)
            .await
            .expect("script runs");
        assert!(allowed, "2nd in window allowed");
        let allowed: bool = script
            .key(&alice_first_window)
            .arg(RPS)
            .invoke_async(&mut conn)
            .await
            .expect("script runs");
        assert!(!allowed, "3rd in window rejected");

        // window rollover grants a fresh budget immediately
        let allowed: bool = script
            .key(&alice_next_window)
            .arg(RPS)
            .invoke_async(&mut conn)
            .await
            .expect("script runs");
        assert!(allowed, "new window resets budget");

        // keys are isolated: b's budget is untouched by a's traffic
        let allowed: bool = script
            .key(&bob_first_window)
            .arg(RPS)
            .invoke_async(&mut conn)
            .await
            .expect("script runs");
        assert!(allowed, "different key unaffected");

        // keys expire (EXPIRE 2 set on first INCR) — no cleanup needed
        let ttl: i64 = redis::cmd("TTL")
            .arg(&alice_first_window)
            .query_async(&mut conn)
            .await
            .expect("ttl query");
        assert!(ttl > 0, "rate-limit key expires (ttl={ttl})");

        // cleanup this test's keys so repeated runs stay deterministic
        for key in [&alice_first_window, &alice_next_window, &bob_first_window] {
            let _: () = redis::cmd("DEL")
                .arg(key)
                .query_async(&mut conn)
                .await
                .expect("del");
        }
    }
}
