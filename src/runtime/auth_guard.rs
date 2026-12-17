//! Failed-authentication throttling, trusted-proxy client IP extraction,
//! bounded negative caching of unknown runtime-credential token hashes, and
//! auth-failure structured logging & Prometheus metrics.
use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write as _,
    io::Write as _,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::Mutex,
    time::{Duration, Instant},
};

use axum::http::{HeaderMap, StatusCode};
use serde_json::json;

/// Default maximum failed authentication attempts per client IP in one window.
pub const DEFAULT_FAILURE_LIMIT: u32 = 30;
/// Default failed-auth rate-limit window length in seconds.
pub const DEFAULT_FAILURE_WINDOW_SECONDS: u64 = 60;
/// Default TTL for negatively cached unknown runtime-credential hashes.
pub const DEFAULT_NEGATIVE_CACHE_TTL_SECONDS: u64 = 5;

const MAX_FAILURE_WINDOW_SECONDS: u64 = 3_600;
const MAX_NEGATIVE_CACHE_TTL_SECONDS: u64 = 300;
const MAX_TRACKED_CLIENTS: usize = 10_000;
const MAX_NEGATIVE_ENTRIES: usize = 10_000;
const OVERFLOW_BUCKET: &str = "__overflow__";
const METRIC_FAMILY: &str = "dw_auth_failures_total";

/// An IPv4 or IPv6 CIDR block used to match trusted reverse proxies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cidr {
    V4 { network: u32, mask: u32 },
    V6 { network: u128, mask: u128 },
}

impl Cidr {
    fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let (addr_str, prefix_str) = match trimmed.split_once('/') {
            Some((addr, prefix)) => (addr.trim(), Some(prefix.trim())),
            None => (trimmed, None),
        };
        let ip: IpAddr = addr_str
            .parse()
            .map_err(|_| format!("invalid trusted proxy IP or CIDR: {trimmed}"))?;
        match ip {
            IpAddr::V4(v4) => {
                let prefix: u32 = match prefix_str {
                    Some(p) => p
                        .parse::<u32>()
                        .ok()
                        .filter(|&bits| bits <= 32)
                        .ok_or_else(|| format!("invalid IPv4 prefix length in {trimmed}"))?,
                    None => 32,
                };
                let mask = if prefix == 0 { 0 } else { !0u32 << (32 - prefix) };
                Ok(Self::V4 {
                    network: u32::from(v4) & mask,
                    mask,
                })
            }
            IpAddr::V6(v6) => {
                let prefix: u32 = match prefix_str {
                    Some(p) => p
                        .parse::<u32>()
                        .ok()
                        .filter(|&bits| bits <= 128)
                        .ok_or_else(|| format!("invalid IPv6 prefix length in {trimmed}"))?,
                    None => 128,
                };
                let mask = if prefix == 0 { 0 } else { !0u128 << (128 - prefix) };
                Ok(Self::V6 {
                    network: u128::from(v6) & mask,
                    mask,
                })
            }
        }
    }

    fn contains(&self, ip: IpAddr) -> bool {
        match (*self, ip) {
            (Self::V4 { network, mask }, IpAddr::V4(v4)) => (u32::from(v4) & mask) == network,
            (Self::V6 { network, mask }, IpAddr::V6(v6)) => (u128::from(v6) & mask) == network,
            (Self::V4 { network, mask }, IpAddr::V6(v6)) => {
                // Handle IPv4-mapped IPv6 addresses (::ffff:a.b.c.d) transparently.
                v6.to_ipv4_mapped()
                    .is_some_and(|v4: Ipv4Addr| (u32::from(v4) & mask) == network)
            }
            (Self::V6 { network, mask }, IpAddr::V4(v4)) => {
                let mapped: Ipv6Addr = v4.to_ipv6_mapped();
                (u128::from(mapped) & mask) == network
            }
        }
    }
}

/// Configured reverse-proxy IP/CIDR allowlist (`DW_TRUSTED_PROXIES`).
/// Empty by default: `X-Forwarded-For` is ignored unless the direct peer IP
/// matches an entry here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrustedProxies {
    cidrs: Vec<Cidr>,
}

impl TrustedProxies {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let mut cidrs = Vec::new();
        for entry in raw.split(',') {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                continue;
            }
            cidrs.push(Cidr::parse(trimmed)?);
        }
        Ok(Self { cidrs })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        self.cidrs.iter().any(|cidr| cidr.contains(ip))
    }
}

/// Configuration for failed-auth throttling, negative token caching, trusted
/// proxies and structured failure logging.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthGuardSettings {
    /// Max failed auth attempts per client IP per window; `0` disables throttling.
    pub failure_limit: u32,
    pub failure_window: Duration,
    /// Negative cache TTL for unknown runtime-credential hashes; `0` disables caching.
    pub negative_cache_ttl: Duration,
    pub trusted_proxies: TrustedProxies,
    /// Whether structured `auth_failure` logs include `client_ip` when known.
    pub log_client_ip: bool,
}

impl Default for AuthGuardSettings {
    fn default() -> Self {
        Self {
            failure_limit: DEFAULT_FAILURE_LIMIT,
            failure_window: Duration::from_secs(DEFAULT_FAILURE_WINDOW_SECONDS),
            negative_cache_ttl: Duration::from_secs(DEFAULT_NEGATIVE_CACHE_TTL_SECONDS),
            trusted_proxies: TrustedProxies::default(),
            log_client_ip: true,
        }
    }
}

impl AuthGuardSettings {
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let mut settings = Self::default();
        if let Some(raw) = lookup("DW_AUTH_FAILURE_LIMIT") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                settings.failure_limit = trimmed
                    .parse::<u32>()
                    .map_err(|_| "DW_AUTH_FAILURE_LIMIT must be a non-negative integer".to_owned())?;
            }
        }
        if let Some(raw) = lookup("DW_AUTH_FAILURE_WINDOW_SECONDS") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let secs = trimmed
                    .parse::<u64>()
                    .ok()
                    .filter(|secs| (1..=MAX_FAILURE_WINDOW_SECONDS).contains(secs))
                    .ok_or_else(|| {
                        format!(
                            "DW_AUTH_FAILURE_WINDOW_SECONDS must be an integer from 1 to {MAX_FAILURE_WINDOW_SECONDS}"
                        )
                    })?;
                settings.failure_window = Duration::from_secs(secs);
            }
        }
        if let Some(raw) = lookup("DW_AUTH_NEGATIVE_CACHE_TTL_SECONDS") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let secs = trimmed
                    .parse::<u64>()
                    .ok()
                    .filter(|secs| *secs <= MAX_NEGATIVE_CACHE_TTL_SECONDS)
                    .ok_or_else(|| {
                        format!(
                            "DW_AUTH_NEGATIVE_CACHE_TTL_SECONDS must be an integer from 0 to {MAX_NEGATIVE_CACHE_TTL_SECONDS}"
                        )
                    })?;
                settings.negative_cache_ttl = Duration::from_secs(secs);
            }
        }
        if let Some(raw) = lookup("DW_TRUSTED_PROXIES") {
            settings.trusted_proxies = TrustedProxies::parse(&raw)
                .map_err(|error| format!("DW_TRUSTED_PROXIES is invalid: {error}"))?;
        }
        if let Some(raw) = lookup("DW_AUTH_FAILURE_LOG_CLIENT_IP") {
            match raw.trim() {
                "" | "true" | "1" => settings.log_client_ip = true,
                "false" | "0" => settings.log_client_ip = false,
                _ => {
                    return Err(
                        "DW_AUTH_FAILURE_LOG_CLIENT_IP must be true, false, 1 or 0".to_owned(),
                    );
                }
            }
        }
        Ok(settings)
    }
}

/// Fixed-window per-client-IP counter for failed authentication attempts.
struct FailureLimiter {
    limit: u32,
    window: Duration,
    clients: Mutex<HashMap<String, (Instant, u32)>>,
}

impl FailureLimiter {
    fn new(limit: u32, window: Duration) -> Self {
        Self {
            limit,
            window,
            clients: Mutex::default(),
        }
    }

    fn retry_after(&self, client: &str) -> Option<u64> {
        if self.limit == 0 {
            return None;
        }
        let clients = self
            .clients
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (started, attempts) = clients
            .get(client)
            .or_else(|| clients.get(OVERFLOW_BUCKET))?;
        let remaining = self.window.checked_sub(started.elapsed())?;
        (*attempts >= self.limit).then(|| remaining.as_secs().max(1))
    }

    fn record(&self, client: &str) {
        if self.limit == 0 {
            return;
        }
        let mut clients = self
            .clients
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if clients.len() >= MAX_TRACKED_CLIENTS && !clients.contains_key(client) {
            clients.retain(|_, (started, _)| started.elapsed() < self.window);
        }
        let key = if clients.len() >= MAX_TRACKED_CLIENTS && !clients.contains_key(client) {
            OVERFLOW_BUCKET
        } else {
            client
        };
        let entry = clients.entry(key.to_owned()).or_insert((Instant::now(), 0));
        if entry.0.elapsed() >= self.window {
            *entry = (Instant::now(), 0);
        }
        entry.1 = entry.1.saturating_add(1);
    }
}

/// Short-lived bounded cache of unknown runtime-credential SHA-256 hashes.
struct NegativeTokenCache {
    ttl: Duration,
    entries: Mutex<HashMap<String, Instant>>,
}

impl NegativeTokenCache {
    fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: Mutex::default(),
        }
    }

    fn contains(&self, token_hash: &str) -> bool {
        if self.ttl.is_zero() {
            return false;
        }
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match entries.get(token_hash) {
            Some(expires_at) if Instant::now() < *expires_at => true,
            Some(_) => {
                entries.remove(token_hash);
                false
            }
            None => false,
        }
    }

    fn insert(&self, token_hash: &str) {
        if self.ttl.is_zero() {
            return;
        }
        let now = Instant::now();
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if entries.len() >= MAX_NEGATIVE_ENTRIES && !entries.contains_key(token_hash) {
            entries.retain(|_, expires_at| now < *expires_at);
        }
        if entries.len() >= MAX_NEGATIVE_ENTRIES && !entries.contains_key(token_hash) {
            // Bound memory strictly: drop one oldest/arbitrary entry or skip when saturated.
            return;
        }
        entries.insert(token_hash.to_owned(), now + self.ttl);
    }

    fn invalidate(&self, token_hash: &str) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        entries.remove(token_hash);
    }
}

/// Process-local failed-auth guard shared across `Runtime` clones and namespaces.
pub(crate) struct AuthGuard {
    settings: AuthGuardSettings,
    limiter: FailureLimiter,
    negative_cache: NegativeTokenCache,
    failures: Mutex<BTreeMap<(&'static str, &'static str), u64>>,
}

impl AuthGuard {
    pub(crate) fn new(settings: AuthGuardSettings) -> Self {
        let limiter = FailureLimiter::new(settings.failure_limit, settings.failure_window);
        let negative_cache = NegativeTokenCache::new(settings.negative_cache_ttl);
        Self {
            settings,
            limiter,
            negative_cache,
            failures: Mutex::default(),
        }
    }

    /// Resolves the logical client IP from the direct peer address and, only
    /// when that peer is in `DW_TRUSTED_PROXIES`, from the rightmost untrusted
    /// entry of `X-Forwarded-For`.
    pub(crate) fn client_ip(&self, peer: Option<IpAddr>, headers: &HeaderMap) -> Option<String> {
        let peer = peer?;
        if !self.settings.trusted_proxies.contains(peer) {
            return Some(peer.to_string());
        }
        // Walk all X-Forwarded-For header values from right to left.
        let mut hops: Vec<IpAddr> = Vec::new();
        for value in headers.get_all("x-forwarded-for") {
            let Ok(text) = value.to_str() else {
                continue;
            };
            for part in text.split(',') {
                if let Ok(ip) = part.trim().parse::<IpAddr>() {
                    hops.push(ip);
                }
            }
        }
        for ip in hops.into_iter().rev() {
            if !self.settings.trusted_proxies.contains(ip) {
                return Some(ip.to_string());
            }
        }
        Some(peer.to_string())
    }

    pub(crate) fn retry_after(&self, client_ip: Option<&str>) -> Option<u64> {
        let client = client_ip?;
        self.limiter.retry_after(client)
    }

    pub(crate) fn record_auth_failure_attempt(&self, client_ip: Option<&str>) {
        if let Some(client) = client_ip {
            self.limiter.record(client);
        }
    }

    pub(crate) fn is_negatively_cached(&self, token_hash: &str) -> bool {
        self.negative_cache.contains(token_hash)
    }

    pub(crate) fn cache_negative_token(&self, token_hash: &str) {
        self.negative_cache.insert(token_hash);
    }

    pub(crate) fn invalidate_negative_token(&self, token_hash: &str) {
        self.negative_cache.invalidate(token_hash);
    }

    /// Builds the structured auth-failure JSON log line without ever including
    /// credentials or request bodies.
    pub(crate) fn format_failure_log(
        &self,
        route_group: &'static str,
        reason: &'static str,
        status: StatusCode,
        client_ip: Option<&str>,
    ) -> serde_json::Value {
        if self.settings.log_client_ip {
            if let Some(ip) = client_ip {
                return json!({
                    "event": "auth_failure",
                    "route_group": route_group,
                    "reason": reason,
                    "status": status.as_u16(),
                    "client_ip": ip,
                });
            }
        }
        json!({
            "event": "auth_failure",
            "route_group": route_group,
            "reason": reason,
            "status": status.as_u16(),
        })
    }

    /// Records a structured auth-failure log line to stderr and increments
    /// `dw_auth_failures_total{route_group,reason}`.
    pub(crate) fn record_failure(
        &self,
        route_group: &'static str,
        reason: &'static str,
        status: StatusCode,
        client_ip: Option<&str>,
    ) {
        {
            let mut failures = self
                .failures
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let count = failures.entry((route_group, reason)).or_insert(0);
            *count = count.saturating_add(1);
        }
        let entry = self.format_failure_log(route_group, reason, status, client_ip);
        let _ = writeln!(std::io::stderr().lock(), "{entry}");
    }

    /// Appends `dw_auth_failures_total` in Prometheus text format 0.0.4.
    pub(crate) fn append_exposition(&self, out: &mut String) {
        let snapshot = self
            .failures
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let _ = writeln!(
            out,
            "# HELP {METRIC_FAMILY} Total authentication and authorization failures by route group and reason."
        );
        let _ = writeln!(out, "# TYPE {METRIC_FAMILY} counter");
        for ((route_group, reason), count) in snapshot {
            let _ = writeln!(
                out,
                "{METRIC_FAMILY}{{route_group=\"{route_group}\",reason=\"{reason}\"}} {count}"
            );
        }
    }
}

/// Low-cardinality route group label for auth-failure logs and metrics.
pub(crate) fn route_group(path: &str, waterline: bool) -> &'static str {
    if waterline {
        return "waterline";
    }
    if path == "/metrics" {
        return "metrics";
    }
    if path == "/api/worker" || path.starts_with("/api/worker/") {
        return "worker";
    }
    if path == "/api/external-payloads/v1" || path.starts_with("/api/external-payloads/v1/") {
        return "external_payloads";
    }
    if path == "/api/runtime-credentials"
        || path.starts_with("/api/runtime-credentials/")
        || path == "/api/namespaces"
        || path.starts_with("/api/namespaces/")
        || path == "/api/service-endpoints"
        || path.starts_with("/api/service-endpoints/")
        || path == "/api/storage/test"
    {
        return "admin";
    }
    if path.starts_with("/api/system/") {
        return "system";
    }
    if path.starts_with("/api/") {
        return "control_plane";
    }
    "other"
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn settings_parse_defaults_and_reject_invalid_values() {
        let empty = |_: &str| None;
        assert_eq!(AuthGuardSettings::from_lookup(empty), Ok(AuthGuardSettings::default()));

        let custom = AuthGuardSettings::from_lookup(|name| match name {
            "DW_AUTH_FAILURE_LIMIT" => Some("15".into()),
            "DW_AUTH_FAILURE_WINDOW_SECONDS" => Some("120".into()),
            "DW_AUTH_NEGATIVE_CACHE_TTL_SECONDS" => Some("10".into()),
            "DW_TRUSTED_PROXIES" => Some("10.0.0.0/8, ::1".into()),
            "DW_AUTH_FAILURE_LOG_CLIENT_IP" => Some("false".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(custom.failure_limit, 15);
        assert_eq!(custom.failure_window, Duration::from_secs(120));
        assert_eq!(custom.negative_cache_ttl, Duration::from_secs(10));
        assert!(custom.trusted_proxies.contains("10.5.6.7".parse().unwrap()));
        assert!(custom.trusted_proxies.contains("::1".parse().unwrap()));
        assert!(!custom.log_client_ip);

        for (key, bad) in [
            ("DW_AUTH_FAILURE_LIMIT", "-1"),
            ("DW_AUTH_FAILURE_WINDOW_SECONDS", "0"),
            ("DW_AUTH_FAILURE_WINDOW_SECONDS", "3601"),
            ("DW_AUTH_NEGATIVE_CACHE_TTL_SECONDS", "301"),
            ("DW_TRUSTED_PROXIES", "10.0.0.1/33"),
            ("DW_TRUSTED_PROXIES", "not-an-ip"),
            ("DW_AUTH_FAILURE_LOG_CLIENT_IP", "yes"),
        ] {
            assert!(
                AuthGuardSettings::from_lookup(|name| (name == key).then(|| bad.to_owned())).is_err(),
                "{key}={bad} must be rejected"
            );
        }
    }

    #[test]
    fn trusted_proxies_ignores_xff_from_untrusted_peers_and_walks_right_to_left() {
        let guard = AuthGuard::new(AuthGuardSettings {
            trusted_proxies: TrustedProxies::parse("10.0.0.0/8, fd00::/8").unwrap(),
            ..Default::default()
        });
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("1.2.3.4, 203.0.113.5, 10.1.2.3"),
        );

        // Direct untrusted peer: X-Forwarded-For is ignored.
        assert_eq!(
            guard.client_ip(Some("198.51.100.9".parse().unwrap()), &headers).as_deref(),
            Some("198.51.100.9")
        );
        // Trusted proxy peer: rightmost untrusted hop is chosen (203.0.113.5, not forged 1.2.3.4).
        assert_eq!(
            guard.client_ip(Some("10.0.0.5".parse().unwrap()), &headers).as_deref(),
            Some("203.0.113.5")
        );
        // IPv4-mapped IPv6 peer matches IPv4 CIDR.
        assert_eq!(
            guard.client_ip(Some("::ffff:10.0.0.5".parse().unwrap()), &headers).as_deref(),
            Some("203.0.113.5")
        );
        // IPv6 trusted proxy peer also works.
        assert_eq!(
            guard.client_ip(Some("fd00::1".parse().unwrap()), &headers).as_deref(),
            Some("203.0.113.5")
        );
    }

    #[test]
    fn failure_log_respects_log_client_ip_and_never_includes_secrets() {
        let with_ip = AuthGuard::new(AuthGuardSettings {
            log_client_ip: true,
            ..Default::default()
        });
        let entry = with_ip.format_failure_log("admin", "forbidden", StatusCode::FORBIDDEN, Some("203.0.113.5"));
        assert_eq!(entry["event"], "auth_failure");
        assert_eq!(entry["route_group"], "admin");
        assert_eq!(entry["reason"], "forbidden");
        assert_eq!(entry["status"], 403);
        assert_eq!(entry["client_ip"], "203.0.113.5");

        let without_ip = AuthGuard::new(AuthGuardSettings {
            log_client_ip: false,
            ..Default::default()
        });
        let entry = without_ip.format_failure_log("worker", "unauthorized", StatusCode::UNAUTHORIZED, Some("203.0.113.5"));
        assert!(entry.get("client_ip").is_none());
    }

    #[test]
    fn negative_cache_expires_and_invalidates_cleanly() {
        let cache = NegativeTokenCache::new(Duration::from_millis(50));
        cache.insert("hash-a");
        assert!(cache.contains("hash-a"));
        cache.invalidate("hash-a");
        assert!(!cache.contains("hash-a"));

        cache.insert("hash-b");
        assert!(cache.contains("hash-b"));
        std::thread::sleep(Duration::from_millis(60));
        assert!(!cache.contains("hash-b"));
    }

    #[test]
    fn route_groups_distinguish_admin_system_worker_control_plane_and_waterline() {
        assert_eq!(route_group("/waterline/session", true), "waterline");
        assert_eq!(route_group("/metrics", false), "metrics");
        assert_eq!(route_group("/api/worker/workflow-tasks/poll", false), "worker");
        assert_eq!(route_group("/api/external-payloads/v1", false), "external_payloads");
        assert_eq!(route_group("/api/runtime-credentials", false), "admin");
        assert_eq!(route_group("/api/namespaces/prod", false), "admin");
        assert_eq!(route_group("/api/service-endpoints", false), "admin");
        assert_eq!(route_group("/api/system/repair/pass", false), "system");
        assert_eq!(route_group("/api/workflows", false), "control_plane");
    }
}
