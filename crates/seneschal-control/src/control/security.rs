//! Shared request security for the Control API and remote WebSocket server
//! (issue #52).
//!
//! The helpers in this module deliberately avoid logging credentials or
//! accepting them in URL query strings. Authentication is header based
//! (`Authorization: Bearer` or a dedicated token header). Loopback browser
//! sessions are protected against DNS rebinding and cross-site requests with
//! Host/Origin allowlists and `Sec-Fetch-Site` checks.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use subtle::ConstantTimeEq;
use uuid::Uuid;

pub const MIN_ACCESS_TOKEN_LEN: usize = 32;
/// Maximum failed token/pairing attempts per window before returning 429.
pub const MAX_AUTH_FAILURES: usize = 10;
pub const AUTH_FAILURE_WINDOW: Duration = Duration::from_secs(60);
/// Coarse request cap to keep a single client from saturating the loopback API.
pub const MAX_REQUESTS_PER_WINDOW: usize = 120;
pub const REQUEST_WINDOW: Duration = Duration::from_secs(60);
pub const PAIRING_CODE_TTL_SECS: u64 = 10 * 60;
pub const PAIRING_SESSION_TTL_SECS: u64 = 24 * 60 * 60;
pub const MAX_SESSIONS: usize = 64;

/// Validate a configured long-lived access token with the same rules as the
/// Presentation Board credential.
pub fn validate_access_token(name: &str, token: &str) -> Result<(), String> {
    if token.trim() != token {
        return Err(format!("{name} must not have surrounding whitespace"));
    }
    if token.len() < MIN_ACCESS_TOKEN_LEN {
        return Err(format!(
            "{name} must be at least {MIN_ACCESS_TOKEN_LEN} characters"
        ));
    }
    if token.chars().any(char::is_control) {
        return Err(format!("{name} must not contain control characters"));
    }
    Ok(())
}

/// First present environment variable from a preference-ordered list.
pub fn env_first(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| std::env::var(name).ok())
}

pub fn parse_csv_env(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

/// True when a URL query string appears to carry credentials. Values are
/// never inspected or logged.
pub fn query_has_credentials(uri: &Uri) -> bool {
    let Some(query) = uri.query() else {
        return false;
    };
    query.split(['&', ';']).any(|pair| {
        let key = pair
            .split('=')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        matches!(
            key.as_str(),
            "token"
                | "access_token"
                | "accesstoken"
                | "api_key"
                | "apikey"
                | "auth"
                | "authorization"
                | "bearer"
                | "key"
                | "secret"
                | "password"
        )
    })
}

/// Host/Origin allowlist for a loopback-first service.
#[derive(Debug, Clone)]
pub struct HostOriginPolicy {
    bind_host: IpAddr,
    allowed_hosts: Vec<String>,
    allowed_origins: Vec<String>,
}

impl HostOriginPolicy {
    pub fn new(bind_host: IpAddr) -> Self {
        Self {
            bind_host,
            allowed_hosts: Vec::new(),
            allowed_origins: Vec::new(),
        }
    }

    pub fn allowed_hosts(mut self, hosts: impl IntoIterator<Item = String>) -> Self {
        self.allowed_hosts = hosts
            .into_iter()
            .map(|host| host.trim().to_ascii_lowercase())
            .filter(|host| !host.is_empty())
            .collect();
        self
    }

    pub fn allowed_origins(mut self, origins: impl IntoIterator<Item = String>) -> Self {
        self.allowed_origins = origins
            .into_iter()
            .map(|origin| normalize_origin(&origin))
            .filter(|origin| !origin.is_empty())
            .collect();
        self
    }

    pub fn host_allowlist(&self) -> &[String] {
        &self.allowed_hosts
    }

    pub fn origin_allowlist(&self) -> &[String] {
        &self.allowed_origins
    }

    fn host_name_allowed(&self, raw_host: &str) -> bool {
        let host = raw_host.trim().trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return false;
        }
        if self
            .allowed_hosts
            .iter()
            .any(|allowed| allowed == &host || *allowed == raw_host.to_ascii_lowercase())
        {
            return true;
        }
        if host == "localhost" {
            return true;
        }
        let Ok(ip) = host.parse::<IpAddr>() else {
            return false;
        };
        if self.bind_host.is_loopback() {
            ip.is_loopback()
        } else {
            // On an explicit LAN/WAN bind, IP-literal Host headers are valid
            // (the machine's LAN address is not known until runtime), while
            // arbitrary hostnames stay rejected unless allowlisted.
            ip.is_loopback() || !ip.is_unspecified()
        }
    }

    /// Validate the `Host` header. Missing Host is tolerated for in-process
    /// `oneshot` tests and HTTP/1.0 clients; credentials are still required.
    pub fn check_host(&self, headers: &HeaderMap) -> Result<(), &'static str> {
        let Some(value) = headers.get(header::HOST) else {
            return Ok(());
        };
        let Ok(raw) = value.to_str() else {
            return Err("invalid Host header");
        };
        let host = host_without_port(raw.trim());
        if host.is_empty() {
            return Err("invalid Host header");
        }
        if self.host_name_allowed(host) {
            Ok(())
        } else {
            Err("Host header is not allowlisted")
        }
    }

    /// Validate an `Origin` header when present.
    pub fn check_origin(&self, headers: &HeaderMap) -> Result<(), &'static str> {
        let Some(value) = headers.get(header::ORIGIN) else {
            return Ok(());
        };
        let Ok(raw) = value.to_str() else {
            return Err("invalid Origin header");
        };
        let origin = raw.trim();
        if origin.is_empty() || origin.eq_ignore_ascii_case("null") {
            return Err("Origin is not allowlisted");
        }
        let normalized = normalize_origin(origin);
        if normalized.is_empty() {
            return Err("Origin is not allowlisted");
        }
        if self
            .allowed_origins
            .iter()
            .any(|allowed| allowed == &normalized)
        {
            return Ok(());
        }
        let Some(host) = origin_host(&normalized) else {
            return Err("Origin is not allowlisted");
        };
        if self.host_name_allowed(host) {
            Ok(())
        } else {
            Err("Origin is not allowlisted")
        }
    }

    /// Host, Origin and cross-site fetch checks shared by REST and WS.
    pub fn check_request_headers(
        &self,
        method: Option<&Method>,
        headers: &HeaderMap,
    ) -> Result<(), &'static str> {
        self.check_host(headers)?;
        self.check_origin(headers)?;
        if let Some(value) = headers.get("sec-fetch-site")
            && let Ok(site) = value.to_str()
            && site.trim().eq_ignore_ascii_case("cross-site")
        {
            return Err("cross-site requests are not allowed");
        }
        // Unsafe browser requests without an Origin must still carry the
        // non-ambient Authorization header (verified later); no cookie auth is
        // accepted by Control, so an allowed Origin plus Bearer token is a
        // valid same-origin/CSRF-protected flow.
        let _ = method;
        Ok(())
    }
}

fn host_without_port(raw: &str) -> &str {
    if let Some(rest) = raw.strip_prefix('[') {
        // [IPv6] or [IPv6]:port
        return rest.split(']').next().unwrap_or("");
    }
    match raw.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => host,
        _ => raw,
    }
}

fn normalize_origin(origin: &str) -> String {
    origin.trim().trim_end_matches('/').to_ascii_lowercase()
}

fn origin_host(origin: &str) -> Option<&str> {
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))?;
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some(host_without_port(authority))
}

/// Fixed-window in-memory limiter for failed authentication attempts and
/// overall requests. It is scoped to one server/router instance.
pub struct RateLimits {
    failures: Mutex<VecDeque<Instant>>,
    requests: Mutex<VecDeque<Instant>>,
    max_failures: usize,
    max_requests: usize,
}

impl RateLimits {
    pub fn new() -> Self {
        Self::with_limits(MAX_AUTH_FAILURES, MAX_REQUESTS_PER_WINDOW)
    }

    pub fn with_limits(max_failures: usize, max_requests: usize) -> Self {
        Self {
            failures: Mutex::new(VecDeque::new()),
            requests: Mutex::new(VecDeque::new()),
            max_failures,
            max_requests,
        }
    }

    fn prune(queue: &mut VecDeque<Instant>, now: Instant, window: Duration) {
        while let Some(front) = queue.front() {
            if now.duration_since(*front) > window {
                queue.pop_front();
            } else {
                break;
            }
        }
    }

    /// Returns `Err(retry_after_secs)` once the request budget is exhausted.
    pub fn check_request(&self) -> Result<(), u64> {
        let now = Instant::now();
        let mut requests = self.requests.lock().unwrap();
        Self::prune(&mut requests, now, REQUEST_WINDOW);
        if requests.len() >= self.max_requests {
            return Err(REQUEST_WINDOW.as_secs().max(1));
        }
        requests.push_back(now);
        Ok(())
    }

    /// Returns `true` while failed-auth attempts are rate limited.
    pub fn auth_blocked(&self) -> bool {
        let now = Instant::now();
        let mut failures = self.failures.lock().unwrap();
        Self::prune(&mut failures, now, AUTH_FAILURE_WINDOW);
        failures.len() >= self.max_failures
    }

    pub fn record_failure(&self) {
        let now = Instant::now();
        let mut failures = self.failures.lock().unwrap();
        Self::prune(&mut failures, now, AUTH_FAILURE_WINDOW);
        failures.push_back(now);
    }

    pub fn reset_failures(&self) {
        self.failures.lock().unwrap().clear();
    }
}

impl Default for RateLimits {
    fn default() -> Self {
        Self::new()
    }
}

struct PairingState {
    code: String,
    expires: Instant,
}

struct SessionStore {
    sessions: Mutex<HashMap<String, Instant>>,
}

impl SessionStore {
    fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn insert(&self, token: String, expires: Instant) {
        let now = Instant::now();
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, expiry| *expiry > now);
        if sessions.len() >= MAX_SESSIONS
            && let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, expiry)| **expiry)
                .map(|(key, _)| key.clone())
        {
            sessions.remove(&oldest);
        }
        sessions.insert(token, expires);
    }

    fn contains(&self, token: &str) -> bool {
        let now = Instant::now();
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, expiry| *expiry > now);
        sessions.contains_key(token)
    }

    fn revoke(&self, token: &str) {
        self.sessions.lock().unwrap().remove(token);
    }
}

#[derive(Debug, Clone)]
pub struct PairingView {
    pub code: String,
    pub expires_in_secs: u64,
    pub qr_uri: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFailure {
    Missing,
    Invalid,
    RateLimited,
}

/// Authentication, pairing and rate limiting state for the Control API.
pub struct ControlSecurity {
    access_token: Option<String>,
    bind_host: IpAddr,
    port: u16,
    policy: HostOriginPolicy,
    limiter: RateLimits,
    sessions: SessionStore,
    pairing: Mutex<PairingState>,
}

impl std::fmt::Debug for ControlSecurity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlSecurity")
            .field("authentication_enabled", &self.access_token.is_some())
            .field("bind_host", &self.bind_host)
            .field("port", &self.port)
            .finish()
    }
}

impl ControlSecurity {
    /// Build security state for an explicit access token. An empty token
    /// leaves the server fail-closed (no request can authenticate).
    pub fn new(access_token: impl Into<String>) -> Self {
        let token = access_token.into();
        let access_token = if token.is_empty() { None } else { Some(token) };
        Self {
            access_token,
            bind_host: IpAddr::from([127, 0, 0, 1]),
            port: 0,
            policy: HostOriginPolicy::new(IpAddr::from([127, 0, 0, 1])),
            limiter: RateLimits::new(),
            sessions: SessionStore::new(),
            pairing: Mutex::new(PairingState {
                code: new_pairing_code(),
                expires: Instant::now() + Duration::from_secs(PAIRING_CODE_TTL_SECS),
            }),
        }
    }

    /// Build from `CONTROL_ACCESS_TOKEN` (or aliases) and related env vars.
    pub fn from_env(port: u16) -> Self {
        let token = env_first(&[
            "CONTROL_ACCESS_TOKEN",
            "CONTROL_API_TOKEN",
            "CONTROL_AUTH_TOKEN",
            "CONTROL_API_KEY",
            "CONTROL_TOKEN",
            "SENESCHAL_CONTROL_TOKEN",
            "SENESCHAL_CONTROL_ACCESS_TOKEN",
        ])
        .unwrap_or_default();
        let bind_host = std::env::var("CONTROL_HOST")
            .ok()
            .and_then(|value| value.parse::<IpAddr>().ok())
            .unwrap_or(IpAddr::from([127, 0, 0, 1]));
        let allowed_hosts = std::env::var("CONTROL_ALLOWED_HOSTS")
            .map(|value| parse_csv_env(&value))
            .unwrap_or_default();
        let allowed_origins = std::env::var("CONTROL_ALLOWED_ORIGINS")
            .map(|value| parse_csv_env(&value))
            .unwrap_or_default();
        Self::new(token)
            .with_bind_host(bind_host)
            .with_port(port)
            .with_allowed_hosts(allowed_hosts)
            .with_allowed_origins(allowed_origins)
    }

    pub fn with_bind_host(mut self, bind_host: IpAddr) -> Self {
        self.bind_host = bind_host;
        self.policy = HostOriginPolicy::new(bind_host);
        self
    }

    pub fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    pub fn with_allowed_hosts(mut self, hosts: impl IntoIterator<Item = String>) -> Self {
        let existing_hosts = self
            .policy
            .allowed_hosts
            .iter()
            .cloned()
            .chain(hosts)
            .collect::<Vec<_>>();
        let existing_origins = self.policy.allowed_origins.clone();
        self.policy = HostOriginPolicy::new(self.bind_host)
            .allowed_hosts(existing_hosts)
            .allowed_origins(existing_origins);
        self
    }

    pub fn with_allowed_origins(mut self, origins: impl IntoIterator<Item = String>) -> Self {
        let existing_hosts = self.policy.allowed_hosts.clone();
        let existing_origins = self
            .policy
            .allowed_origins
            .iter()
            .cloned()
            .chain(origins)
            .collect::<Vec<_>>();
        self.policy = HostOriginPolicy::new(self.bind_host)
            .allowed_hosts(existing_hosts)
            .allowed_origins(existing_origins);
        self
    }

    /// Override the initial pairing code (tests and deterministic fixtures).
    pub fn with_pairing_code(self, code: impl Into<String>) -> Self {
        *self.pairing.lock().unwrap() = PairingState {
            code: code.into(),
            expires: Instant::now() + Duration::from_secs(PAIRING_CODE_TTL_SECS),
        };
        self
    }

    pub fn with_rate_limits(self, max_failures: usize, max_requests: usize) -> Self {
        Self {
            limiter: RateLimits::with_limits(max_failures, max_requests),
            ..self
        }
    }

    pub fn authentication_enabled(&self) -> bool {
        self.access_token.is_some()
    }

    pub fn bind_host(&self) -> IpAddr {
        self.bind_host
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn policy(&self) -> &HostOriginPolicy {
        &self.policy
    }

    pub fn limiter(&self) -> &RateLimits {
        &self.limiter
    }

    /// Constant-time comparison against the configured token or an active
    /// pairing session. Session lookups are bounded and expire.
    pub fn verify_token(&self, provided: &str) -> bool {
        if let Some(expected) = &self.access_token {
            let a = provided.as_bytes();
            let b = expected.as_bytes();
            if a.len() == b.len() && bool::from(a.ct_eq(b)) {
                return true;
            }
        }
        self.sessions.contains(provided)
    }

    /// Extract a token from non-query headers. Returns `None` when no
    /// credential header is present.
    pub fn token_from_headers(headers: &HeaderMap) -> Option<String> {
        if let Some(value) = headers.get(header::AUTHORIZATION) {
            let value = value.to_str().ok()?;
            let mut parts = value.splitn(2, ' ');
            let scheme = parts.next().unwrap_or("");
            let token = parts.next().unwrap_or("").trim();
            if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() {
                return Some(token.to_string());
            }
            // A malformed Authorization header is still an attempted invalid
            // credential, not a missing one.
            return Some(String::new());
        }
        for name in [
            "x-seneschal-token",
            "x-control-token",
            "x-api-key",
            "x-auth-token",
        ] {
            if let Some(value) = headers.get(name)
                && let Ok(token) = value.to_str()
                && !token.trim().is_empty()
            {
                return Some(token.trim().to_string());
            }
        }
        None
    }

    pub fn authenticate_headers(&self, headers: &HeaderMap) -> Result<(), AuthFailure> {
        if self.limiter.auth_blocked() {
            return Err(AuthFailure::RateLimited);
        }
        let Some(token) = Self::token_from_headers(headers) else {
            return Err(AuthFailure::Missing);
        };
        if self.verify_token(&token) {
            self.limiter.reset_failures();
            Ok(())
        } else {
            self.limiter.record_failure();
            Err(AuthFailure::Invalid)
        }
    }

    /// Revoke a session token issued by pairing.
    pub fn revoke_session(&self, token: &str) {
        self.sessions.revoke(token);
    }

    fn create_session(&self) -> (String, u64) {
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let ttl = PAIRING_SESSION_TTL_SECS;
        self.sessions
            .insert(token.clone(), Instant::now() + Duration::from_secs(ttl));
        (token, ttl)
    }

    fn pairing_code_locked(&self) -> (String, u64) {
        let now = Instant::now();
        let mut pairing = self.pairing.lock().unwrap();
        if pairing.expires <= now || pairing.code.is_empty() {
            pairing.code = new_pairing_code();
            pairing.expires = now + Duration::from_secs(PAIRING_CODE_TTL_SECS);
        }
        let remaining = pairing.expires.saturating_duration_since(now).as_secs();
        (pairing.code.clone(), remaining)
    }

    fn pairing_uri(&self, code: &str) -> String {
        let host = if self.bind_host.is_unspecified() {
            "127.0.0.1".to_string()
        } else if self.bind_host.is_ipv6() {
            format!("[{}]", self.bind_host)
        } else {
            self.bind_host.to_string()
        };
        format!(
            "seneschal://pair?host={}&port={}&code={}",
            host, self.port, code
        )
    }

    /// Current pairing code and QR-ready URI (never contains the long-lived
    /// access token).
    pub fn pairing_view(&self) -> PairingView {
        let (code, expires_in_secs) = self.pairing_code_locked();
        let qr_uri = self.pairing_uri(&code);
        PairingView {
            code,
            expires_in_secs,
            qr_uri,
        }
    }

    pub fn rotate_pairing_code(&self) -> PairingView {
        {
            let mut pairing = self.pairing.lock().unwrap();
            pairing.code = new_pairing_code();
            pairing.expires = Instant::now() + Duration::from_secs(PAIRING_CODE_TTL_SECS);
        }
        self.pairing_view()
    }

    /// Exchange a one-time pairing code for a bounded bearer session token.
    /// Failed attempts share the authentication rate limiter.
    pub fn redeem_pairing_code(&self, code: &str) -> Result<(String, u64), AuthFailure> {
        if self.limiter.auth_blocked() {
            return Err(AuthFailure::RateLimited);
        }
        let now = Instant::now();
        let expected = {
            let pairing = self.pairing.lock().unwrap();
            if pairing.expires <= now || pairing.code.is_empty() {
                return Err(AuthFailure::Invalid);
            }
            pairing.code.clone()
        };
        let provided = code.trim().as_bytes();
        let expected_bytes = expected.as_bytes();
        let matches =
            provided.len() == expected_bytes.len() && bool::from(provided.ct_eq(expected_bytes));
        if !matches {
            self.limiter.record_failure();
            return Err(AuthFailure::Invalid);
        }
        // One-time code: rotate immediately after use.
        {
            let mut pairing = self.pairing.lock().unwrap();
            pairing.code = new_pairing_code();
            pairing.expires = now + Duration::from_secs(PAIRING_CODE_TTL_SECS);
        }
        self.limiter.reset_failures();
        Ok(self.create_session())
    }
}

fn new_pairing_code() -> String {
    Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(8)
        .collect::<String>()
        .to_ascii_uppercase()
}

/// Shared auth error response for HTTP handlers.
pub fn auth_failure_response(failure: AuthFailure) -> (StatusCode, &'static str) {
    match failure {
        AuthFailure::Missing => (StatusCode::UNAUTHORIZED, "authentication required"),
        AuthFailure::Invalid => (StatusCode::UNAUTHORIZED, "invalid access token"),
        AuthFailure::RateLimited => (
            StatusCode::TOO_MANY_REQUESTS,
            "too many failed authentication attempts; try again later",
        ),
    }
}

/// Convenience for unit tests/fixtures: true if a host belongs to loopback.
pub fn is_loopback_host(host: &str) -> bool {
    let host = host_without_port(host);
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

/// Normalize a comma list of unique strings (used by config/env helpers).
pub fn dedup_sorted(items: Vec<String>) -> Vec<String> {
    let mut set: HashSet<String> = items
        .into_iter()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .collect();
    let mut out: Vec<String> = set.drain().collect();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_tokens_like_presentation_board() {
        let token = "0123456789abcdef0123456789abcdef";
        assert!(validate_access_token("CONTROL_ACCESS_TOKEN", token).is_ok());
        assert!(validate_access_token("CONTROL_ACCESS_TOKEN", "short").is_err());
        assert!(validate_access_token("CONTROL_ACCESS_TOKEN", &format!(" {token}")).is_err());
        assert!(validate_access_token("CONTROL_ACCESS_TOKEN", &format!("{token}\n")).is_err());
    }

    #[test]
    fn detects_credentials_in_query_strings_without_echoing_values() {
        let cases = [
            "/control/history?token=secret",
            "/control/history?ACCESS_TOKEN=secret",
            "/control/config?api_key=secret",
            "/ws?code=1&token=secret",
        ];
        for case in cases {
            let uri: Uri = case.parse().unwrap();
            assert!(query_has_credentials(&uri), "{case}");
        }
        let clean: Uri = "/control/history?limit=10".parse().unwrap();
        assert!(!query_has_credentials(&clean));
    }

    #[test]
    fn host_origin_policy_rejects_foreign_values_on_loopback() {
        let policy = HostOriginPolicy::new(IpAddr::from([127, 0, 0, 1]))
            .allowed_hosts(["seneschal.local".to_string()])
            .allowed_origins(["https://seneschal.example".to_string()]);

        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "127.0.0.1:9001".parse().unwrap());
        headers.insert(header::ORIGIN, "http://localhost:9001".parse().unwrap());
        assert!(policy.check_request_headers(None, &headers).is_ok());

        headers.insert(header::HOST, "evil.example:9001".parse().unwrap());
        assert!(policy.check_request_headers(None, &headers).is_err());

        headers.insert(header::HOST, "127.0.0.1:9001".parse().unwrap());
        headers.insert(header::ORIGIN, "https://evil.example".parse().unwrap());
        assert!(policy.check_request_headers(None, &headers).is_err());

        headers.insert(header::ORIGIN, "null".parse().unwrap());
        assert!(policy.check_request_headers(None, &headers).is_err());

        headers.insert(header::ORIGIN, "https://seneschal.example".parse().unwrap());
        assert!(policy.check_request_headers(None, &headers).is_ok());
        headers.insert("sec-fetch-site", "cross-site".parse().unwrap());
        assert!(policy.check_request_headers(None, &headers).is_err());
    }

    #[test]
    fn auth_rate_limiter_blocks_after_failures() {
        let security = ControlSecurity::new("0123456789abcdef0123456789abcdef");
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer wrong".parse().unwrap());
        for _ in 0..MAX_AUTH_FAILURES {
            assert_eq!(
                security.authenticate_headers(&headers),
                Err(AuthFailure::Invalid)
            );
        }
        assert_eq!(
            security.authenticate_headers(&headers),
            Err(AuthFailure::RateLimited)
        );
    }

    #[test]
    fn pairing_code_exchanges_for_a_bounded_session_token() {
        let security =
            ControlSecurity::new("0123456789abcdef0123456789abcdef").with_pairing_code("ABCD1234");
        let view = security.pairing_view();
        assert_eq!(view.code, "ABCD1234");
        assert!(view.qr_uri.contains("code=ABCD1234"));
        assert!(!view.qr_uri.contains("0123456789abcdef0123456789abcdef"));
        let (token, ttl) = security.redeem_pairing_code("ABCD1234").unwrap();
        assert!(ttl > 0);
        assert!(security.verify_token(&token));
        assert!(security.redeem_pairing_code("ABCD1234").is_err());
        security.revoke_session(&token);
        assert!(!security.verify_token(&token));
    }
}
