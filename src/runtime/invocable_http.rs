//! Server #1746 (slice 4): the outbound HTTP client for invocable carriers
//! (`invocable_http`). The security design is in
//! `docs/design/native-authored-service-calls.md`, "Slice 4".
//!
//! - **Configuration.** Carriers come only from the operator's file named by
//!   `DW_INVOCABLE_CARRIERS_PATH`, read and validated once at startup. A
//!   catalog binding names a carrier. It never supplies a target: a URL in a
//!   binding resolves only when it equals the configured one.
//! - **Egress guard.** Every resolved address is classified. Unspecified,
//!   link-local, metadata, multicast, reserved and documentation addresses
//!   are always refused. Loopback and private addresses are refused unless
//!   the carrier opts in. An IPv4 address embedded in IPv6 is classified as
//!   IPv4. The socket address that passed is the one dialed, and each
//!   redirect hop is resolved and checked again.
//! - **Transport.** HTTP/1.1, one connection per delivery, rustls with
//!   certificate and hostname verification always on. Connect and delivery
//!   timeouts, request and response size limits.
//! - **Secrets.** Bearer tokens and HMAC keys live in zeroizing buffers with
//!   redacted `Debug`, and are only ever written into request headers.
use std::{
    collections::{BTreeMap, HashSet},
    fmt,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use http_body_util::{BodyExt, Full};
use hyper::header::{self, HeaderValue};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    sync::Semaphore,
};
use zeroize::Zeroizing;

/// The setting naming the carrier file.
pub const SETTING: &str = "DW_INVOCABLE_CARRIERS_PATH";
/// The carrier file's schema and version.
pub const CONFIG_SCHEMA: &str = "durable-workflow.invocable-carriers.config";
pub const CONFIG_VERSION: i64 = 1;
/// The carrier type this client sends.
pub const CARRIER_TYPE: &str = "invocable_http";

pub(crate) const INPUT_SCHEMA: &str = "durable-workflow.v2.external-task-input";
pub(crate) const RESULT_SCHEMA: &str = "durable-workflow.v2.external-task-result";
const INPUT_MEDIA_TYPE: &str = "application/vnd.durable-workflow.external-task-input+json";
const RESULT_MEDIA_TYPE: &str = "application/vnd.durable-workflow.external-task-result+json";

const DEFAULT_TIMEOUT_SECONDS: u64 = 30;
const MAX_TIMEOUT_SECONDS: u64 = 900;
const DEFAULT_CONNECT_TIMEOUT_SECONDS: u64 = 5;
const MAX_CONNECT_TIMEOUT_SECONDS: u64 = 60;
const DEFAULT_BODY_BYTES: u64 = 4 * 1024 * 1024;
const MAX_BODY_BYTES: u64 = 64 * 1024 * 1024;
const MIN_RESPONSE_BYTES: u64 = 1024;
const MAX_REDIRECTS: u64 = 5;
const MAX_ATTEMPTS: u64 = 5;
const MAX_BACKOFF_SECONDS: u64 = 300;
const DEFAULT_CONCURRENT: u64 = 32;
/// A carrier's own default in-flight limit, within the node-wide one.
const DEFAULT_CARRIER_CONCURRENT: u64 = 8;
const MAX_CONCURRENT: u64 = 1024;
/// How many call ids a node remembers having logged as left alone.
const MAX_LEFT_ALONE_LOGGED: usize = 4096;
/// HTTP/1 read buffer, which bounds a response's status line and headers.
const MAX_HEAD_BYTES: usize = 64 * 1024;
/// The longest typed failure a result envelope may name, and its message.
const MAX_FAILURE_TYPE_CHARS: usize = 191;
const MAX_FAILURE_MESSAGE_CHARS: usize = 2000;

// ---------------------------------------------------------------------------
// Typed failures.

/// The typed failures a delivery can end in: the caller's `exception_type`.
pub(crate) mod reasons {
    pub(crate) const TIMEOUT: &str = "invocable_carrier_timeout";
    pub(crate) const UNREACHABLE: &str = "invocable_carrier_unreachable";
    pub(crate) const MALFORMED: &str = "invocable_carrier_malformed_output";
    pub(crate) const TARGET_REFUSED: &str = "invocable_carrier_target_refused";
    pub(crate) const REDIRECT_REFUSED: &str = "invocable_carrier_redirect_refused";
    pub(crate) const TLS_FAILED: &str = "invocable_carrier_tls_failed";
    pub(crate) const RESPONSE_TOO_LARGE: &str = "invocable_carrier_response_too_large";
    pub(crate) const REQUEST_TOO_LARGE: &str = "invocable_carrier_request_too_large";
    pub(crate) const AUTH_UNAVAILABLE: &str = "invocable_carrier_auth_unavailable";
    pub(crate) const ABANDONED: &str = "invocable_carrier_delivery_abandoned";
    pub(crate) const RESULT_TOO_LARGE: &str = "invocable_carrier_result_too_large";
    pub(crate) const HANDLER_FAILED: &str = "invocable_carrier_handler_failed";
}

// ---------------------------------------------------------------------------
// URLs.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scheme {
    Https,
    Http,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Host {
    Name(String),
    Ip(IpAddr),
}

/// A carrier URL, parsed and validated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    scheme: Scheme,
    host: Host,
    port: u16,
    /// The request target: a path starting with `/`, and any query.
    path: String,
}

impl Target {
    /// An absolute `http` or `https` URL without user info or fragment, with
    /// an ASCII host. A host whose last label is numeric must be a canonical
    /// dotted-quad IPv4 address.
    pub(crate) fn parse(url: &str) -> Result<Self, String> {
        if url.is_empty() || url.len() > 2048 {
            return Err("the url must be 1 to 2048 characters".into());
        }
        if !url.is_ascii() || url.bytes().any(|byte| byte <= b' ' || byte == 0x7f || byte == b'\\') {
            return Err("the url must be ASCII without whitespace, control characters or backslashes".into());
        }
        let (scheme, rest) = match url.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") => (Scheme::Https, rest),
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => (Scheme::Http, rest),
            _ => return Err("the url must be absolute http or https".into()),
        };
        if rest.contains('#') {
            return Err("the url must not have a fragment".into());
        }
        let split = rest.find(['/', '?']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(split);
        if authority.contains('@') {
            return Err("the url must not embed credentials".into());
        }
        let (host, port) = split_host_port(authority)?;
        let port = match port {
            Some(port) => port,
            None if scheme == Scheme::Https => 443,
            None => 80,
        };
        let path = if path.is_empty() {
            "/".to_owned()
        } else if path.starts_with('?') {
            format!("/{path}")
        } else {
            path.to_owned()
        };
        // The request target hyper sends: a path it would refuse fails here,
        // at startup, and not at every delivery.
        if path.parse::<hyper::Uri>().is_err() {
            return Err("the url's path or query has characters an HTTP request target cannot carry".into());
        }
        Ok(Self { scheme, host: parse_host(host)?, port, path })
    }

    /// The same scheme, host and port.
    fn same_origin(&self, other: &Self) -> bool {
        self.scheme == other.scheme && self.host == other.host && self.port == other.port
    }

    /// A loopback literal (or `localhost`): the only host plain HTTP, or a
    /// carrier without auth, may name, for local development. Every address
    /// such a host resolves to must also be loopback (`Carrier::loopback_only`).
    fn loopback_literal(&self) -> bool {
        match &self.host {
            Host::Name(name) => name == "localhost",
            Host::Ip(ip) => ip.is_loopback(),
        }
    }

    /// The `Host` header.
    fn authority(&self) -> String {
        let host = match &self.host {
            Host::Name(name) => name.clone(),
            Host::Ip(IpAddr::V4(ip)) => ip.to_string(),
            Host::Ip(IpAddr::V6(ip)) => format!("[{ip}]"),
        };
        let default = if self.scheme == Scheme::Https { 443 } else { 80 };
        if self.port == default { host } else { format!("{host}:{}", self.port) }
    }

    /// The target a redirect's `Location` names: an absolute URL or an
    /// absolute path, kept on this origin.
    fn redirect(&self, location: &str) -> Result<Self, String> {
        let next = if location.starts_with('/') && !location.starts_with("//") {
            Self::parse(&format!("{}://{}{location}", if self.scheme == Scheme::Https { "https" } else { "http" }, self.authority()))?
        } else if location.contains("://") {
            Self::parse(location)?
        } else {
            return Err("the redirect location is not an absolute URL or path".into());
        };
        if !self.same_origin(&next) {
            return Err("the redirect leaves the carrier's origin".into());
        }
        Ok(next)
    }
}

fn split_host_port(authority: &str) -> Result<(&str, Option<u16>), String> {
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']').ok_or("the url's IPv6 host is not closed")?;
        let after = &rest[end + 1..];
        let port = match after {
            "" => None,
            _ => Some(after.strip_prefix(':').ok_or("the url's authority is malformed")?),
        };
        (&authority[..end + 2], port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    let port = match port {
        None => None,
        Some(port) => {
            let digits = !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) && !port.starts_with('0');
            Some(port.parse::<u16>().ok().filter(|port| digits && *port > 0).ok_or("the url's port must be 1 to 65535")?)
        }
    };
    Ok((host, port))
}

/// A host: a bracketed IPv6 literal, a canonical IPv4 literal, or a DNS name.
fn parse_host(host: &str) -> Result<Host, String> {
    if let Some(inner) = host.strip_prefix('[') {
        let inner = inner.strip_suffix(']').ok_or("the url's IPv6 host is not closed")?;
        if inner.contains('%') {
            return Err("the url's IPv6 host must not have a zone".into());
        }
        return inner.parse::<Ipv6Addr>().map(|ip| Host::Ip(IpAddr::V6(ip))).map_err(|_| "the url's IPv6 host is invalid".into());
    }
    let host = host.to_ascii_lowercase();
    let host = host.strip_suffix('.').unwrap_or(&host);
    if host.is_empty() || host.len() > 253 {
        return Err("the url's host must be 1 to 253 characters".into());
    }
    let labels: Vec<&str> = host.split('.').collect();
    let last = labels.last().copied().unwrap_or_default();
    let numeric = !last.is_empty()
        && (last.bytes().all(|byte| byte.is_ascii_digit())
            || (last.len() > 2 && last.starts_with("0x") && last[2..].bytes().all(|byte| byte.is_ascii_hexdigit()))
            || last == "0x");
    if numeric {
        return canonical_ipv4(&labels).map(|ip| Host::Ip(IpAddr::V4(ip))).ok_or_else(|| {
            "the url's host is a numeric IPv4 form other than a canonical dotted quad (decimal, octal, hexadecimal or short forms are refused)".into()
        });
    }
    for label in &labels {
        let valid = !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
        if !valid {
            return Err("the url's host is not a valid DNS name".into());
        }
    }
    Ok(Host::Name(host.to_owned()))
}

/// Four decimal labels from 0 to 255 without leading zeros.
fn canonical_ipv4(labels: &[&str]) -> Option<Ipv4Addr> {
    if labels.len() != 4 {
        return None;
    }
    let mut octets = [0_u8; 4];
    for (octet, label) in octets.iter_mut().zip(labels) {
        if label.is_empty() || label.len() > 3 || !label.bytes().all(|byte| byte.is_ascii_digit()) || (label.len() > 1 && label.starts_with('0')) {
            return None;
        }
        *octet = label.parse().ok()?;
    }
    Some(Ipv4Addr::from(octets))
}

// ---------------------------------------------------------------------------
// The egress guard.

/// How the guard sees one address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AddressClass {
    Public,
    /// Loopback, private or shared address space: refused unless the
    /// carrier sets `allow_private_targets`.
    Private(&'static str),
    /// Never dialed.
    Forbidden(&'static str),
}

fn v4_in(ip: Ipv4Addr, network: [u8; 4], prefix: u32) -> bool {
    let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
    u32::from(ip) & mask == u32::from(Ipv4Addr::from(network)) & mask
}

fn v6_in(ip: Ipv6Addr, network: Ipv6Addr, prefix: u32) -> bool {
    let mask = if prefix == 0 { 0 } else { u128::MAX << (128 - prefix) };
    u128::from(ip) & mask == u128::from(network) & mask
}

pub(crate) fn classify(ip: IpAddr) -> AddressClass {
    match ip {
        IpAddr::V4(ip) => classify_v4(ip),
        IpAddr::V6(ip) => classify_v6(ip),
    }
}

fn classify_v4(ip: Ipv4Addr) -> AddressClass {
    use AddressClass::{Forbidden, Private, Public};
    // Cloud metadata services, refused before their enclosing ranges.
    if ip == Ipv4Addr::new(169, 254, 169, 254) || ip == Ipv4Addr::new(169, 254, 170, 2) || ip == Ipv4Addr::new(100, 100, 100, 200) {
        return Forbidden("metadata");
    }
    let forbidden: [([u8; 4], u32, &'static str); 10] = [
        ([0, 0, 0, 0], 8, "unspecified"),
        ([169, 254, 0, 0], 16, "link_local"),
        ([192, 0, 0, 0], 24, "reserved"),
        ([192, 0, 2, 0], 24, "documentation"),
        ([192, 88, 99, 0], 24, "reserved"),
        ([198, 18, 0, 0], 15, "benchmarking"),
        ([198, 51, 100, 0], 24, "documentation"),
        ([203, 0, 113, 0], 24, "documentation"),
        ([224, 0, 0, 0], 4, "multicast"),
        // Holds the limited broadcast address 255.255.255.255.
        ([240, 0, 0, 0], 4, "reserved"),
    ];
    for (network, prefix, class) in forbidden {
        if v4_in(ip, network, prefix) {
            return Forbidden(class);
        }
    }
    let private: [([u8; 4], u32, &'static str); 5] = [
        ([127, 0, 0, 0], 8, "loopback"),
        ([10, 0, 0, 0], 8, "private"),
        ([172, 16, 0, 0], 12, "private"),
        ([192, 168, 0, 0], 16, "private"),
        ([100, 64, 0, 0], 10, "shared"),
    ];
    for (network, prefix, class) in private {
        if v4_in(ip, network, prefix) {
            return Private(class);
        }
    }
    Public
}

fn classify_v6(ip: Ipv6Addr) -> AddressClass {
    use AddressClass::{Forbidden, Private, Public};
    let segments = ip.segments();
    // IPv4 embedded in IPv6 is classified as the IPv4 address it reaches.
    if let Some(v4) = ip.to_ipv4_mapped() {
        return classify_v4(v4);
    }
    if ip == Ipv6Addr::UNSPECIFIED {
        return Forbidden("unspecified");
    }
    if ip == Ipv6Addr::LOCALHOST {
        return Private("loopback");
    }
    // `::ffff:0:a.b.c.d`, the IPv4-translated form (`::ffff:0:0/96`).
    if segments[..4].iter().all(|segment| *segment == 0) && segments[4] == 0xffff && segments[5] == 0 {
        return classify_v4(Ipv4Addr::new((segments[6] >> 8) as u8, segments[6] as u8, (segments[7] >> 8) as u8, segments[7] as u8));
    }
    // `::a.b.c.d`, the deprecated IPv4-compatible form.
    if segments[..6].iter().all(|segment| *segment == 0) {
        return classify_v4(Ipv4Addr::new((segments[6] >> 8) as u8, segments[6] as u8, (segments[7] >> 8) as u8, segments[7] as u8));
    }
    // NAT64 well-known prefix `64:ff9b::/96`.
    if v6_in(ip, Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, 0, 0), 96) {
        return classify_v4(Ipv4Addr::new((segments[6] >> 8) as u8, segments[6] as u8, (segments[7] >> 8) as u8, segments[7] as u8));
    }
    // 6to4 `2002::/16` carries an IPv4 address in its next 32 bits.
    if segments[0] == 0x2002 {
        let embedded = Ipv4Addr::new((segments[1] >> 8) as u8, segments[1] as u8, (segments[2] >> 8) as u8, segments[2] as u8);
        return match classify_v4(embedded) {
            Public => Public,
            Private(class) | Forbidden(class) => Forbidden(class),
        };
    }
    if ip == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254) {
        return Forbidden("metadata");
    }
    let forbidden: [(Ipv6Addr, u32, &'static str); 8] = [
        (Ipv6Addr::new(0x64, 0xff9b, 1, 0, 0, 0, 0, 0), 48, "reserved"),
        (Ipv6Addr::new(0x100, 0, 0, 0, 0, 0, 0, 0), 64, "reserved"),
        (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0), 32, "documentation"),
        (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 23, "reserved"),
        (Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10, "link_local"),
        (Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0), 10, "site_local"),
        (Ipv6Addr::new(0xff00, 0, 0, 0, 0, 0, 0, 0), 8, "multicast"),
        (Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 0), 20, "documentation"),
    ];
    for (network, prefix, class) in forbidden {
        if v6_in(ip, network, prefix) {
            return Forbidden(class);
        }
    }
    if v6_in(ip, Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0), 7) {
        return Private("private");
    }
    Public
}

/// Whether a carrier may dial `ip`: the refused class, if not.
pub(crate) fn admit(ip: IpAddr, allow_private: bool) -> Result<(), &'static str> {
    match classify(ip) {
        AddressClass::Public => Ok(()),
        AddressClass::Private(_) if allow_private => Ok(()),
        AddressClass::Private(class) | AddressClass::Forbidden(class) => Err(class),
    }
}

// ---------------------------------------------------------------------------
// Secrets and auth.

/// A secret value. Its `Debug` output never shows it.
#[derive(Clone)]
struct Secret(Zeroizing<String>);

impl fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Secret([redacted])")
    }
}

#[derive(Clone, Debug)]
enum AuthSource {
    Bearer(Secret),
    BearerFile(PathBuf),
    Hmac { key: Secret, key_id: Option<String> },
}

#[derive(Clone, Debug)]
struct Auth {
    /// The auth_ref's name, the only part diagnostics show.
    name: String,
    source: AuthSource,
}

/// A bearer token as a header value, refused when it cannot be one. The
/// `Bearer <token>` text is built once, at its final size, in a zeroizing
/// buffer, so no unzeroized copy of the token is left behind; the header
/// value itself is marked sensitive and dropped with the request.
fn bearer_header(token: &str) -> Option<HeaderValue> {
    const PREFIX: &[u8] = b"Bearer ";
    let token = token.trim();
    if token.is_empty() {
        return None;
    }
    let mut text = Zeroizing::new(Vec::with_capacity(PREFIX.len() + token.len()));
    text.extend_from_slice(PREFIX);
    text.extend_from_slice(token.as_bytes());
    let mut value = HeaderValue::from_bytes(&text).ok()?;
    value.set_sensitive(true);
    Some(value)
}

fn read_secret_file(path: &PathBuf) -> io::Result<Secret> {
    let bytes = Zeroizing::new(std::fs::read(path)?);
    let text = std::str::from_utf8(&bytes).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "not UTF-8"))?;
    Ok(Secret(Zeroizing::new(text.trim().to_owned())))
}

// ---------------------------------------------------------------------------
// Configuration.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusRule {
    Code(u16),
    ServerErrors,
}

#[derive(Clone, Debug)]
struct RetryPolicy {
    max_attempts: u32,
    backoff_seconds: Vec<u64>,
    statuses: Vec<StatusRule>,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self { max_attempts: 1, backoff_seconds: Vec::new(), statuses: vec![StatusRule::Code(408), StatusRule::Code(429), StatusRule::ServerErrors] }
    }
}

impl RetryPolicy {
    fn retryable_status(&self, status: u16) -> bool {
        self.statuses.iter().any(|rule| match rule {
            StatusRule::Code(code) => *code == status,
            StatusRule::ServerErrors => (500..600).contains(&status),
        })
    }

    /// The wait before the delivery after `attempt`: its entry, else the
    /// last entry, else none.
    fn backoff(&self, attempt: u32) -> Duration {
        let index = usize::try_from(attempt.saturating_sub(1)).unwrap_or(usize::MAX);
        Duration::from_secs(self.backoff_seconds.get(index).or(self.backoff_seconds.last()).copied().unwrap_or(0))
    }
}

/// One configured carrier.
#[derive(Clone)]
pub(crate) struct Carrier {
    pub(crate) name: String,
    url: String,
    target: Target,
    /// Target namespaces whose operations may bind it; `None` is every one.
    namespaces: Option<Vec<String>>,
    timeout: Duration,
    connect_timeout: Duration,
    max_request_bytes: u64,
    max_response_bytes: u64,
    retry: RetryPolicy,
    allow_private: bool,
    /// The carrier uses the loopback development exemption (plain `http`,
    /// or no auth_ref): every address its host resolves to must be loopback.
    loopback_only: bool,
    max_redirects: u32,
    auth: Option<Auth>,
    tls: Option<Arc<rustls::ClientConfig>>,
    /// This carrier's in-flight deliveries on this node
    /// (`max_concurrent_deliveries`), within the node-wide slots.
    slots: Arc<Semaphore>,
}

impl fmt::Debug for Carrier {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Carrier").field("name", &self.name).field("target", &self.target)
            .field("auth_ref", &self.auth.as_ref().map(|auth| auth.name.as_str())).finish_non_exhaustive()
    }
}

impl Carrier {
    /// Whether an operation in `namespace` may bind this carrier.
    pub(crate) fn allows(&self, namespace: &str) -> bool {
        self.namespaces.as_ref().is_none_or(|names| names.iter().any(|name| name.eq_ignore_ascii_case(namespace)))
    }

    /// How long one dispatch may hold its call: every delivery's timeout and
    /// every backoff.
    pub(crate) fn budget(&self) -> Duration {
        let deliveries = self.timeout * self.retry.max_attempts;
        let backoff: Duration = (1..self.retry.max_attempts).map(|attempt| self.retry.backoff(attempt)).sum();
        deliveries + backoff
    }
}

/// The node's network, which the tests replace to point checked public
/// addresses at local listeners.
pub(crate) trait Network: Send + Sync {
    fn resolve<'a>(&'a self, host: &'a str, port: u16) -> BoxFuture<'a, io::Result<Vec<SocketAddr>>>;
    fn connect(&self, address: SocketAddr) -> BoxFuture<'_, io::Result<TcpStream>>;
}

struct SystemNetwork;

impl Network for SystemNetwork {
    fn resolve<'a>(&'a self, host: &'a str, port: u16) -> BoxFuture<'a, io::Result<Vec<SocketAddr>>> {
        Box::pin(async move { Ok(tokio::net::lookup_host((host, port)).await?.collect()) })
    }

    fn connect(&self, address: SocketAddr) -> BoxFuture<'_, io::Result<TcpStream>> {
        Box::pin(TcpStream::connect(address))
    }
}

/// The configured carriers, the node's delivery slots and the delivery
/// counters.
#[derive(Clone)]
pub struct Carriers {
    carriers: Arc<BTreeMap<String, Arc<Carrier>>>,
    /// The node-wide delivery slots, the outer bound over every carrier's own.
    slots: Arc<Semaphore>,
    /// The calls this node is waiting to send or sending, so a recovery pass
    /// does not queue a second waiter for the same call.
    pending: Arc<Mutex<HashSet<String>>>,
    /// The calls this node has logged as left alone, so each is logged once.
    left_alone: Arc<Mutex<HashSet<String>>>,
    metrics: Arc<Mutex<BTreeMap<(String, String), u64>>>,
    network: Arc<dyn Network>,
}

impl Default for Carriers {
    fn default() -> Self {
        Self {
            carriers: Arc::default(),
            slots: Arc::new(Semaphore::new(1)),
            pending: Arc::default(),
            left_alone: Arc::default(),
            metrics: Arc::default(),
            network: Arc::new(SystemNetwork),
        }
    }
}

impl fmt::Debug for Carriers {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_list().entries(self.carriers.values()).finish()
    }
}

fn whole(value: &Value, field: &str, default: u64, min: u64, max: u64) -> Result<u64, String> {
    match value {
        Value::Null => Ok(default),
        Value::Number(number) => number.as_u64().filter(|number| (min..=max).contains(number))
            .ok_or_else(|| format!("{field} must be an integer from {min} to {max}")),
        _ => Err(format!("{field} must be an integer from {min} to {max}")),
    }
}

fn text<'a>(value: &'a Value, field: &str) -> Result<Option<&'a str>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) if !text.trim().is_empty() => Ok(Some(text.trim())),
        _ => Err(format!("{field} must be a non-empty string")),
    }
}

impl Carriers {
    /// No carrier: every `invocable_http` call keeps its unconfigured
    /// answers.
    pub fn none() -> Self {
        Self::default()
    }

    /// The carriers the process environment configures
    /// (`DW_INVOCABLE_CARRIERS_PATH`), as `Runtime::open` loads them.
    pub fn from_env() -> Result<Self, String> {
        Self::from_setting(std::env::var(SETTING).ok().as_deref(), &|name| std::env::var(name).ok())
    }

    /// The carriers named by `DW_INVOCABLE_CARRIERS_PATH`, or none when it
    /// is unset or empty. Secrets are read through `lookup`.
    pub fn from_setting(path: Option<&str>, lookup: &dyn Fn(&str) -> Option<String>) -> Result<Self, String> {
        let Some(path) = path.map(str::trim).filter(|path| !path.is_empty()) else {
            return Ok(Self::none());
        };
        let text = std::fs::read_to_string(path).map_err(|error| format!("{SETTING}: the carrier file cannot be read ({})", error.kind()))?;
        let document: Value = serde_json::from_str(&text).map_err(|error| format!("{SETTING}: the carrier file is not JSON ({error})"))?;
        Self::from_document(&document, lookup).map_err(|error| format!("{SETTING}: {error}"))
    }

    /// The carriers a `durable-workflow.invocable-carriers.config` document
    /// configures, validated fail-closed.
    pub fn from_document(document: &Value, lookup: &dyn Fn(&str) -> Option<String>) -> Result<Self, String> {
        let Some(fields) = document.as_object() else {
            return Err("the carrier file must be a JSON object".into());
        };
        for key in fields.keys() {
            if !matches!(key.as_str(), "schema" | "version" | "carriers" | "auth_refs" | "max_concurrent_deliveries") {
                return Err(format!("unknown field {key}"));
            }
        }
        if document["schema"] != CONFIG_SCHEMA || document["version"] != CONFIG_VERSION {
            return Err(format!("schema must be {CONFIG_SCHEMA} and version {CONFIG_VERSION}"));
        }
        let concurrent = whole(&document["max_concurrent_deliveries"], "max_concurrent_deliveries", DEFAULT_CONCURRENT, 1, MAX_CONCURRENT)?;
        let refs = match &document["auth_refs"] {
            Value::Null => serde_json::Map::new(),
            Value::Object(refs) => refs.clone(),
            _ => return Err("auth_refs must be an object".into()),
        };
        let Some(carriers) = document["carriers"].as_object() else {
            return Err("carriers must be an object".into());
        };
        let mut parsed = BTreeMap::new();
        for (name, carrier) in carriers {
            let valid_name = !name.is_empty() && name.len() <= 191
                && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
            if !valid_name {
                return Err(format!("carrier name {name:?} must match [A-Za-z0-9._-]{{1,191}}"));
            }
            let carrier = Self::carrier(name, carrier, &refs, concurrent, lookup).map_err(|error| format!("carrier {name}: {error}"))?;
            parsed.insert(name.clone(), Arc::new(carrier));
        }
        Ok(Self {
            carriers: Arc::new(parsed),
            slots: Arc::new(Semaphore::new(usize::try_from(concurrent).unwrap_or(1))),
            pending: Arc::default(),
            left_alone: Arc::default(),
            metrics: Arc::default(),
            network: Arc::new(SystemNetwork),
        })
    }

    fn carrier(name: &str, carrier: &Value, refs: &serde_json::Map<String, Value>, node_concurrent: u64, lookup: &dyn Fn(&str) -> Option<String>)
        -> Result<Carrier, String>
    {
        let Some(fields) = carrier.as_object() else {
            return Err("must be an object".into());
        };
        const KNOWN: &[&str] = &["type", "url", "method", "namespaces", "auth_ref", "timeout_seconds", "connect_timeout_seconds",
            "max_request_bytes", "max_response_bytes", "retry_policy", "allow_private_targets", "max_redirects", "ca_bundle_path",
            "max_concurrent_deliveries", "capabilities", "description"];
        if let Some(key) = fields.keys().find(|key| !KNOWN.contains(&key.as_str())) {
            return Err(format!("unknown field {key}"));
        }
        if carrier["type"] != CARRIER_TYPE {
            return Err(format!("type must be {CARRIER_TYPE}"));
        }
        if let Some(capabilities) = carrier.get("capabilities")
            && !capabilities.as_array().is_some_and(|items| items.iter().all(|item| item == "activity_task"))
        {
            return Err("capabilities may list only activity_task (invalid_invocable_carrier_scope)".into());
        }
        let url = text(&carrier["url"], "url")?.ok_or("url is required (invalid_carrier_target)")?;
        let target = Target::parse(url).map_err(|error| format!("{error} (invalid_carrier_target)"))?;
        if let Some(method) = text(&carrier["method"], "method")?
            && !method.eq_ignore_ascii_case("POST")
        {
            return Err("method must be POST (invalid_carrier_target)".into());
        }
        let allow_private = match &carrier["allow_private_targets"] {
            Value::Null => false,
            Value::Bool(flag) => *flag,
            _ => return Err("allow_private_targets must be a boolean".into()),
        };
        if target.scheme == Scheme::Http && !(target.loopback_literal() && allow_private) {
            return Err("an http url is allowed only for a loopback host with allow_private_targets (invalid_carrier_target)".into());
        }
        if let Host::Ip(ip) = &target.host
            && let Err(class) = admit(*ip, allow_private)
        {
            return Err(format!("the url's address is refused ({class})"));
        }
        let namespaces = match &carrier["namespaces"] {
            Value::Array(items) if !items.is_empty() => {
                let mut names = Vec::new();
                for item in items {
                    let name = item.as_str().map(str::trim).filter(|name| !name.is_empty()).ok_or("namespaces must list non-empty strings")?;
                    names.push(name.to_ascii_lowercase());
                }
                if names.iter().any(|name| name == "*") { None } else { Some(names) }
            }
            _ => return Err("namespaces is required: the target namespaces that may bind this carrier, or [\"*\"]".into()),
        };
        let timeout = whole(&carrier["timeout_seconds"], "timeout_seconds", DEFAULT_TIMEOUT_SECONDS, 1, MAX_TIMEOUT_SECONDS)?;
        let connect = whole(&carrier["connect_timeout_seconds"], "connect_timeout_seconds", DEFAULT_CONNECT_TIMEOUT_SECONDS.min(timeout), 1,
            MAX_CONNECT_TIMEOUT_SECONDS.min(timeout))?;
        let request = whole(&carrier["max_request_bytes"], "max_request_bytes", DEFAULT_BODY_BYTES, MIN_RESPONSE_BYTES, MAX_BODY_BYTES)?;
        let response = whole(&carrier["max_response_bytes"], "max_response_bytes", DEFAULT_BODY_BYTES, MIN_RESPONSE_BYTES, MAX_BODY_BYTES)?;
        let redirects = whole(&carrier["max_redirects"], "max_redirects", 0, 0, MAX_REDIRECTS)?;
        let concurrent = whole(&carrier["max_concurrent_deliveries"], "max_concurrent_deliveries", DEFAULT_CARRIER_CONCURRENT.min(node_concurrent), 1,
            node_concurrent).map_err(|error| format!("{error} (at most the file-level max_concurrent_deliveries)"))?;
        let retry = Self::retry_policy(&carrier["retry_policy"])?;
        let auth = match text(&carrier["auth_ref"], "auth_ref")? {
            Some(reference) => Some(Self::auth(reference, refs.get(reference), lookup)?),
            None if target.loopback_literal() => None,
            None => return Err("auth_ref is required unless the url is a loopback development target (missing_invocable_auth_ref)".into()),
        };
        let tls = match target.scheme {
            Scheme::Http => None,
            Scheme::Https => Some(Self::tls(text(&carrier["ca_bundle_path"], "ca_bundle_path")?)?),
        };
        let loopback_only = target.scheme == Scheme::Http || auth.is_none();
        Ok(Carrier {
            name: name.to_owned(),
            url: url.to_owned(),
            target,
            namespaces,
            timeout: Duration::from_secs(timeout),
            connect_timeout: Duration::from_secs(connect),
            max_request_bytes: request,
            max_response_bytes: response,
            retry,
            allow_private,
            loopback_only,
            max_redirects: u32::try_from(redirects).unwrap_or(0),
            auth,
            tls,
            slots: Arc::new(Semaphore::new(usize::try_from(concurrent).unwrap_or(1))),
        })
    }

    fn retry_policy(policy: &Value) -> Result<RetryPolicy, String> {
        let mut parsed = RetryPolicy::default();
        let fields = match policy {
            Value::Null => return Ok(parsed),
            Value::Object(fields) => fields,
            _ => return Err("retry_policy must be an object".into()),
        };
        if let Some(key) = fields.keys().find(|key| !matches!(key.as_str(), "max_attempts" | "backoff_seconds" | "retryable_status_codes")) {
            return Err(format!("retry_policy has an unknown field {key}"));
        }
        parsed.max_attempts = u32::try_from(whole(&policy["max_attempts"], "retry_policy.max_attempts", 1, 1, MAX_ATTEMPTS)?).unwrap_or(1);
        match &policy["backoff_seconds"] {
            Value::Null => {}
            Value::Array(items) if items.len() <= 5 => {
                for item in items {
                    parsed.backoff_seconds.push(whole(item, "retry_policy.backoff_seconds", 0, 0, MAX_BACKOFF_SECONDS)?);
                }
            }
            _ => return Err("retry_policy.backoff_seconds must list at most 5 integers from 0 to 300".into()),
        }
        match &policy["retryable_status_codes"] {
            Value::Null => {}
            Value::Array(items) => {
                parsed.statuses.clear();
                for item in items {
                    parsed.statuses.push(match item {
                        Value::Number(code) if matches!(code.as_u64(), Some(408 | 425 | 429)) => StatusRule::Code(code.as_u64().unwrap_or(0) as u16),
                        Value::String(rule) if rule == "5xx" => StatusRule::ServerErrors,
                        _ => return Err("retry_policy.retryable_status_codes may list only 408, 425, 429 and \"5xx\"".into()),
                    });
                }
            }
            _ => return Err("retry_policy.retryable_status_codes must be an array".into()),
        }
        Ok(parsed)
    }

    fn auth(name: &str, reference: Option<&Value>, lookup: &dyn Fn(&str) -> Option<String>) -> Result<Auth, String> {
        let Some(reference) = reference.and_then(Value::as_object) else {
            return Err(format!("auth_ref {name} is not defined in auth_refs (unknown_auth_ref)"));
        };
        let field = |key: &str| reference.get(key).and_then(Value::as_str).map(str::trim).filter(|value| !value.is_empty());
        let env_secret = |variable: &str| -> Result<Secret, String> {
            let valid = !variable.is_empty() && variable.bytes().next().is_some_and(|byte| byte.is_ascii_uppercase() || byte == b'_')
                && variable.bytes().all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_');
            if !valid {
                return Err(format!("auth_ref {name}: env must name an environment variable ([A-Z_][A-Z0-9_]*)"));
            }
            lookup(variable).map(|value| Secret(Zeroizing::new(value.trim().to_owned()))).filter(|secret| !secret.0.is_empty())
                .ok_or_else(|| format!("auth_ref {name}: the environment variable {variable} is unset or empty"))
        };
        let file_secret = |path: &str| -> Result<(PathBuf, Secret), String> {
            let path = PathBuf::from(path);
            let secret = read_secret_file(&path).map_err(|error| format!("auth_ref {name}: the secret file cannot be read ({})", error.kind()))?;
            if secret.0.is_empty() {
                return Err(format!("auth_ref {name}: the secret file is empty"));
            }
            Ok((path, secret))
        };
        let source = match field("type") {
            Some("env") => {
                let secret = env_secret(field("env").ok_or_else(|| format!("auth_ref {name}: env is required"))?)?;
                if bearer_header(&secret.0).is_none() {
                    return Err(format!("auth_ref {name}: the token is not a valid header value"));
                }
                AuthSource::Bearer(secret)
            }
            Some("token_file") => {
                let (path, secret) = file_secret(field("path").ok_or_else(|| format!("auth_ref {name}: path is required"))?)?;
                if bearer_header(&secret.0).is_none() {
                    return Err(format!("auth_ref {name}: the token is not a valid header value"));
                }
                AuthSource::BearerFile(path)
            }
            Some("hmac_sha256") => {
                let key = match (field("env"), field("path")) {
                    (Some(variable), None) => env_secret(variable)?,
                    (None, Some(path)) => file_secret(path)?.1,
                    _ => return Err(format!("auth_ref {name}: hmac_sha256 needs exactly one of env or path")),
                };
                let key_id = field("key_id").map(str::to_owned);
                if key_id.as_deref().is_some_and(|id| HeaderValue::from_str(id).is_err()) {
                    return Err(format!("auth_ref {name}: key_id is not a valid header value"));
                }
                AuthSource::Hmac { key, key_id }
            }
            Some(other @ ("profile" | "mtls" | "signed_headers")) => {
                return Err(format!("auth_ref {name}: type {other} is not supported by the Server; use env, token_file or hmac_sha256"));
            }
            _ => return Err(format!("auth_ref {name}: type must be env, token_file or hmac_sha256")),
        };
        Ok(Auth { name: name.to_owned(), source })
    }

    fn tls(bundle: Option<&str>) -> Result<Arc<rustls::ClientConfig>, String> {
        use rustls_pki_types::{CertificateDer, pem::PemObject};
        let mut roots = rustls::RootCertStore::empty();
        match bundle {
            Some(path) => {
                let certificates = CertificateDer::pem_file_iter(path)
                    .map_err(|_| "ca_bundle_path cannot be read as PEM".to_owned())?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| "ca_bundle_path holds an invalid certificate".to_owned())?;
                let (added, _) = roots.add_parsable_certificates(certificates);
                if added == 0 {
                    return Err("ca_bundle_path holds no usable certificate".into());
                }
            }
            None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
        }
        let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|error| format!("TLS configuration: {error}"))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }

    /// Whether any carrier is configured.
    pub fn is_empty(&self) -> bool {
        self.carriers.is_empty()
    }

    /// The carriers by name, for startup diagnostics: name, URL host and
    /// auth_ref, never a secret.
    pub fn summary(&self) -> Vec<String> {
        self.carriers.values().map(|carrier| format!("{} -> {} (auth_ref: {})", carrier.name, carrier.target.authority(),
            carrier.auth.as_ref().map_or("none", |auth| auth.name.as_str()))).collect()
    }

    /// Replaces the node's network (tests).
    #[cfg(test)]
    pub(crate) fn with_network(mut self, network: Arc<dyn Network>) -> Self {
        self.network = network;
        self
    }

    /// A carrier by name, whatever namespace binds it.
    pub(crate) fn named(&self, name: &str) -> Option<Arc<Carrier>> {
        self.carriers.get(name).cloned()
    }

    /// The carrier a binding names, for a call in `namespace`: by `carrier`
    /// (or `carrier_name`), else by an endpoint string that is a carrier's
    /// name or exactly its configured URL. A binding that names a carrier
    /// and also an endpoint URL resolves only when the URL is the carrier's.
    pub(crate) fn resolve(&self, named: Option<&str>, endpoint: Option<&str>, namespace: &str) -> Option<Arc<Carrier>> {
        let endpoint_url = endpoint.filter(|endpoint| endpoint.contains("://"));
        let carrier = match named {
            Some(name) => self.carriers.get(name).cloned().filter(|carrier| endpoint_url.is_none_or(|url| url == carrier.url)),
            None => {
                let endpoint = endpoint?;
                self.carriers.get(endpoint).cloned().or_else(|| self.carriers.values().find(|carrier| carrier.url == endpoint).cloned())
            }
        };
        carrier.filter(|carrier| carrier.allows(namespace))
    }

    /// The carrier a dispatch sends to, re-checked at send time against the
    /// current configuration: the carrier must still be configured and still
    /// list the call's target namespace. None leaves the dispatch alone
    /// (nothing is sent and nothing is recorded), and the call's own deadline
    /// bounds it. The first time this node leaves a call alone it logs one
    /// redacted line.
    pub(crate) fn sendable(&self, name: &str, namespace: &str, call_id: &str) -> Option<Arc<Carrier>> {
        let carrier = self.carriers.get(name).filter(|carrier| carrier.allows(namespace)).cloned();
        if carrier.is_none() {
            let mut logged = self.left_alone.lock().unwrap_or_else(|error| error.into_inner());
            if logged.len() >= MAX_LEFT_ALONE_LOGGED {
                logged.clear();
            }
            if logged.insert(call_id.to_owned()) {
                let reason = if self.carriers.contains_key(name) { "namespace_not_listed" } else { "carrier_not_configured" };
                eprintln!("{}", json!({"event": "invocable_carrier_dispatch_left_alone", "carrier": name, "service_call_id": call_id,
                    "namespace": namespace, "reason": reason}));
            }
        }
        carrier
    }

    fn count(&self, carrier: &str, result: &str) {
        let mut metrics = self.metrics.lock().unwrap_or_else(|error| error.into_inner());
        *metrics.entry((carrier.to_owned(), result.to_owned())).or_default() += 1;
    }

    /// `dw_invocable_carrier_deliveries_total`, on the process-wide scrape.
    pub(crate) fn append_exposition(&self, out: &mut String) {
        use std::fmt::Write as _;
        if self.carriers.is_empty() {
            return;
        }
        let metrics = self.metrics.lock().unwrap_or_else(|error| error.into_inner()).clone();
        let family = "dw_invocable_carrier_deliveries_total";
        let _ = writeln!(out, "# HELP {family} Invocable carrier HTTP deliveries, by carrier and result.");
        let _ = writeln!(out, "# TYPE {family} counter");
        for ((carrier, result), count) in metrics {
            let _ = writeln!(out, "{family}{{carrier=\"{carrier}\",result=\"{result}\"}} {count}");
        }
    }
}

// ---------------------------------------------------------------------------
// Deliveries.

/// A failed delivery, typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Failure {
    pub(crate) reason: &'static str,
    pub(crate) message: String,
    pub(crate) retryable: bool,
}

impl Failure {
    fn new(reason: &'static str, message: impl Into<String>, retryable: bool) -> Self {
        Self { reason, message: message.into(), retryable }
    }
}

/// A dispatch's outcome.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Outcome {
    /// A `succeeded` result envelope: its result payload, `{codec, blob}`,
    /// or none.
    Succeeded(Option<Value>),
    /// A `failed` result envelope or a typed transport failure.
    Failed { reason: String, message: String, details: Value },
}

/// What one dispatch did.
#[derive(Clone, Debug)]
pub(crate) struct Dispatched {
    pub(crate) outcome: Outcome,
    pub(crate) deliveries: u32,
    pub(crate) http_status: Option<u16>,
    pub(crate) duration_ms: u64,
}

impl Dispatched {
    /// The result label of the dispatch log and the call's metadata.
    pub(crate) fn result(&self) -> &str {
        match &self.outcome {
            Outcome::Succeeded(_) => "succeeded",
            Outcome::Failed { reason, .. } => reason,
        }
    }
}

/// How a response reads.
#[derive(Debug, PartialEq)]
enum Mapped {
    Envelope(Outcome),
    Malformed(String),
    /// A `succeeded` envelope whose decoded result is over the Server's
    /// payload limit.
    TooLarge(String),
}

fn clipped(text: &str, chars: usize) -> String {
    text.chars().filter(|character| !character.is_control()).take(chars).collect()
}

/// `InvocableCarrierResultMapper::map`: a result envelope for this task, or
/// malformed output.
fn map_response(status: u16, body: &[u8], task_id: &str, key: &str, max_result_bytes: usize) -> Mapped {
    let Ok(envelope) = serde_json::from_slice::<Value>(body) else {
        return Mapped::Malformed(format!("The carrier answered HTTP {status} without a JSON result envelope."));
    };
    let valid = envelope["schema"] == RESULT_SCHEMA
        && envelope["version"] == 1
        && envelope["task"]["kind"] == "activity_task"
        && envelope["task"]["id"] == task_id
        && envelope["task"]["idempotency_key"] == key
        && envelope["outcome"].is_object();
    if !valid {
        return Mapped::Malformed(format!("The carrier answered HTTP {status} with an invalid external task result envelope for this task."));
    }
    match envelope["outcome"]["status"].as_str() {
        Some("succeeded") if (200..300).contains(&status) => match &envelope["result"]["payload"] {
            Value::Null => Mapped::Envelope(Outcome::Succeeded(None)),
            payload => {
                let codec = payload["codec"].as_str().map(str::trim);
                let blob = payload["blob"].as_str();
                match (codec, blob.and_then(decoded_len)) {
                    (Some(codec), Some(length)) if codec.eq_ignore_ascii_case("avro") && length > max_result_bytes => Mapped::TooLarge(format!(
                        "The carrier's result payload is {length} bytes, over the Server's payload limit of {max_result_bytes} bytes.")),
                    (Some(codec), Some(_)) if codec.eq_ignore_ascii_case("avro") => {
                        Mapped::Envelope(Outcome::Succeeded(Some(json!({"codec": "avro", "blob": blob}))))
                    }
                    _ => Mapped::Malformed("The carrier's result payload is not an avro envelope with a base64 blob.".into()),
                }
            }
        },
        Some("succeeded") => Mapped::Malformed(format!("The carrier answered HTTP {status} with a succeeded result envelope.")),
        Some("failed") => {
            let failure = &envelope["failure"];
            let text = |value: &Value| value.as_str().map(str::trim).filter(|text| !text.is_empty()).map(str::to_owned);
            let reason = text(&failure["type"]).or_else(|| text(&failure["kind"])).map(|reason| clipped(&reason, MAX_FAILURE_TYPE_CHARS))
                .filter(|reason| !reason.is_empty()).unwrap_or_else(|| reasons::HANDLER_FAILED.to_owned());
            let message = text(&failure["message"]).map(|message| clipped(&message, MAX_FAILURE_MESSAGE_CHARS))
                .unwrap_or_else(|| "External activity handler failed.".to_owned());
            let mut details = serde_json::Map::new();
            for key in ["kind", "classification", "timeout_type"] {
                if let Some(value) = text(&failure[key]) {
                    details.insert(key.into(), json!(clipped(&value, MAX_FAILURE_TYPE_CHARS)));
                }
            }
            details.insert("retryable".into(), json!(envelope["outcome"]["retryable"].as_bool().unwrap_or(false)));
            details.insert("cancelled".into(), json!(failure["cancelled"].as_bool().unwrap_or(false)));
            Mapped::Envelope(Outcome::Failed { reason, message, details: Value::Object(details) })
        }
        _ => Mapped::Malformed("The carrier's result envelope has an unsupported outcome status.".into()),
    }
}

/// The decoded size of a base64 blob, or none when it is not base64.
fn decoded_len(blob: &str) -> Option<usize> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.decode(blob).ok().map(|bytes| bytes.len())
}

/// A request to send: the envelope for each delivery, by delivery number and
/// the delivery's expiry.
pub(crate) struct Request<'a> {
    pub(crate) task_id: &'a str,
    pub(crate) call_id: &'a str,
    pub(crate) deadline: Option<DateTime<Utc>>,
    pub(crate) envelope: &'a (dyn Fn(u32, DateTime<Utc>) -> Value + Sync),
}

/// Aborts the HTTP/1 connection task when a delivery ends, by any path.
struct ConnectionTask(tokio::task::JoinHandle<()>);

impl Drop for ConnectionTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn io_failure(error: &io::Error, stage: &str) -> Failure {
    let tls = error.get_ref().is_some_and(|inner| inner.downcast_ref::<rustls::Error>().is_some());
    if tls {
        Failure::new(reasons::TLS_FAILED, format!("The carrier's TLS handshake failed: {}", error.get_ref().map_or_else(String::new, ToString::to_string)), false)
    } else {
        Failure::new(reasons::UNREACHABLE, format!("The carrier could not be reached ({stage}: {}).", error.kind()), true)
    }
}

/// The delivery slots one dispatch holds for its whole run: its carrier's
/// own, then one of the node's. Dropping it frees both and lets a later pass
/// queue the call again.
pub(crate) struct Slots {
    _node: tokio::sync::OwnedSemaphorePermit,
    _carrier: tokio::sync::OwnedSemaphorePermit,
    _pending: Pending,
}

/// A call this node is waiting to send or sending.
struct Pending {
    calls: Arc<Mutex<HashSet<String>>>,
    call_id: String,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.calls.lock().unwrap_or_else(|error| error.into_inner()).remove(&self.call_id);
    }
}

impl Carriers {
    /// Waits for `carrier`'s own slot (its `max_concurrent_deliveries`), then
    /// for one of the node's (the file-level `max_concurrent_deliveries`).
    /// The caller takes the dispatch's lease only once it holds both, so a
    /// call that waits holds no lease and spends no claim. None when this
    /// node is already waiting for or sending `call_id`.
    pub(crate) async fn slots(&self, carrier: &Carrier, call_id: &str) -> Option<Slots> {
        if !self.pending.lock().unwrap_or_else(|error| error.into_inner()).insert(call_id.to_owned()) {
            return None;
        }
        let pending = Pending { calls: self.pending.clone(), call_id: call_id.to_owned() };
        let carrier = carrier.slots.clone().acquire_owned().await.ok()?;
        let node = self.slots.clone().acquire_owned().await.ok()?;
        Some(Slots { _node: node, _carrier: carrier, _pending: pending })
    }

    /// Sends `request` to `carrier` under its retry policy, bounded by the
    /// call's deadline, and maps the answer. The caller holds a delivery
    /// slot.
    pub(crate) async fn dispatch(&self, carrier: &Carrier, request: &Request<'_>) -> Dispatched {
        let started = std::time::Instant::now();
        let mut deliveries = 0;
        let mut http_status = None;
        let finished = |outcome: Outcome, deliveries: u32, http_status: Option<u16>| Dispatched {
            outcome,
            deliveries,
            http_status,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        };
        let failed = |failure: Failure| Outcome::Failed { reason: failure.reason.to_owned(), message: failure.message, details: Value::Null };
        for attempt in 1..=carrier.retry.max_attempts {
            let now = Utc::now();
            let remaining = request.deadline.map(|deadline| (deadline - now).to_std().unwrap_or_default());
            if remaining.is_some_and(|remaining| remaining.is_zero()) {
                return finished(failed(Failure::new(reasons::TIMEOUT, "The service call's deadline passed before the carrier answered.", false)),
                    deliveries, http_status);
            }
            let timeout = remaining.map_or(carrier.timeout, |remaining| remaining.min(carrier.timeout));
            let expiry = now + chrono::Duration::from_std(timeout).unwrap_or_default();
            let body = match serde_json::to_vec(&(request.envelope)(attempt, expiry)) {
                Ok(body) => body,
                Err(error) => return finished(failed(Failure::new(reasons::REQUEST_TOO_LARGE, format!("The request could not be encoded: {error}"), false)),
                    deliveries, http_status),
            };
            if u64::try_from(body.len()).unwrap_or(u64::MAX) > carrier.max_request_bytes {
                self.count(&carrier.name, "request_too_large");
                return finished(failed(Failure::new(reasons::REQUEST_TOO_LARGE,
                    format!("The request envelope is {} bytes, over the carrier's max_request_bytes of {}.", body.len(), carrier.max_request_bytes), false)),
                    deliveries, http_status);
            }
            deliveries = attempt;
            let answer = match tokio::time::timeout(timeout, self.deliver(carrier, request, attempt, Bytes::from(body))).await {
                Ok(answer) => answer,
                Err(_) => Err(Failure::new(reasons::TIMEOUT, format!("The carrier did not answer within {} seconds.", timeout.as_secs_f64()), true)),
            };
            let failure = match answer {
                Ok((status, body)) => {
                    http_status = Some(status);
                    match map_response(status, &body, request.task_id, request.task_id, super::payload_limits::max_payload_bytes()) {
                        Mapped::Envelope(outcome) => {
                            self.count(&carrier.name, if matches!(outcome, Outcome::Succeeded(_)) { "succeeded" } else { "failed" });
                            return finished(outcome, deliveries, http_status);
                        }
                        Mapped::Malformed(message) => Failure::new(reasons::MALFORMED, message, carrier.retry.retryable_status(status)),
                        Mapped::TooLarge(message) => Failure::new(reasons::RESULT_TOO_LARGE, message, false),
                    }
                }
                Err(failure) => failure,
            };
            let backoff = carrier.retry.backoff(attempt);
            let fits = request.deadline.is_none_or(|deadline| Utc::now() + chrono::Duration::from_std(backoff).unwrap_or_default() < deadline);
            if !failure.retryable || attempt == carrier.retry.max_attempts || !fits {
                self.count(&carrier.name, failure.reason.trim_start_matches("invocable_carrier_"));
                return finished(failed(failure), deliveries, http_status);
            }
            self.count(&carrier.name, "retried");
            tokio::time::sleep(backoff).await;
        }
        finished(failed(Failure::new(reasons::UNREACHABLE, "The carrier was not reached.", false)), deliveries, http_status)
    }

    /// One delivery: resolve and check, connect, send, and read the answer,
    /// following the redirects the carrier allows.
    async fn deliver(&self, carrier: &Carrier, request: &Request<'_>, attempt: u32, body: Bytes) -> Result<(u16, Vec<u8>), Failure> {
        let mut target = carrier.target.clone();
        let mut hops = 0;
        loop {
            let (status, location, body_bytes) = self.send(carrier, &target, request, attempt, body.clone()).await?;
            if !(300..400).contains(&status) {
                return Ok((status, body_bytes));
            }
            if hops >= carrier.max_redirects || !matches!(status, 307 | 308) {
                return Err(Failure::new(reasons::REDIRECT_REFUSED,
                    format!("The carrier answered HTTP {status} with a redirect the carrier policy does not follow."), false));
            }
            let location = location.ok_or_else(|| Failure::new(reasons::REDIRECT_REFUSED, "The carrier's redirect has no Location.", false))?;
            target = target.redirect(&location).map_err(|error| Failure::new(reasons::REDIRECT_REFUSED, format!("Redirect refused: {error}."), false))?;
            hops += 1;
        }
    }

    /// The checked socket addresses of `target`.
    async fn addresses(&self, carrier: &Carrier, target: &Target) -> Result<Vec<SocketAddr>, Failure> {
        let addresses = match &target.host {
            Host::Ip(ip) => vec![SocketAddr::new(*ip, target.port)],
            Host::Name(name) => self.network.resolve(name, target.port).await
                .map_err(|error| Failure::new(reasons::UNREACHABLE, format!("The carrier's host did not resolve ({}).", error.kind()), true))?,
        };
        if addresses.is_empty() {
            return Err(Failure::new(reasons::UNREACHABLE, "The carrier's host resolved to no address.", true));
        }
        for address in &addresses {
            if let Err(class) = admit(address.ip(), carrier.allow_private) {
                return Err(Failure::new(reasons::TARGET_REFUSED,
                    format!("The carrier's host resolved to a refused address ({class}); set allow_private_targets only for a loopback or private carrier."), false));
            }
            // The loopback development exemption holds only while the host
            // reaches loopback and nothing else.
            if carrier.loopback_only && classify(address.ip()) != AddressClass::Private("loopback") {
                return Err(Failure::new(reasons::TARGET_REFUSED,
                    "The carrier uses the loopback development exemption (plain http or no auth_ref), and its host resolved to an address that is not loopback.", false));
            }
        }
        Ok(addresses)
    }

    async fn send(&self, carrier: &Carrier, target: &Target, request: &Request<'_>, attempt: u32, body: Bytes)
        -> Result<(u16, Option<String>, Vec<u8>), Failure>
    {
        let addresses = self.addresses(carrier, target).await?;
        let mut last = None;
        let mut stream = None;
        for address in addresses {
            match tokio::time::timeout(carrier.connect_timeout, self.network.connect(address)).await {
                Ok(Ok(connected)) => {
                    stream = Some(connected);
                    break;
                }
                Ok(Err(error)) => last = Some(io_failure(&error, "connect")),
                Err(_) => last = Some(Failure::new(reasons::TIMEOUT,
                    format!("The carrier did not accept a connection within {} seconds.", carrier.connect_timeout.as_secs()), true)),
            }
        }
        let Some(stream) = stream else {
            return Err(last.unwrap_or_else(|| Failure::new(reasons::UNREACHABLE, "The carrier could not be reached.", true)));
        };
        let _ = stream.set_nodelay(true);
        let headers = self.headers(carrier, target, request, attempt, &body)?;
        match &carrier.tls {
            None => self.exchange(carrier, stream, headers, target, body).await,
            Some(config) => {
                let name = match &target.host {
                    Host::Name(name) => rustls_pki_types::ServerName::try_from(name.clone())
                        .map_err(|_| Failure::new(reasons::TLS_FAILED, "The carrier's host is not a valid TLS server name.", false))?,
                    Host::Ip(ip) => rustls_pki_types::ServerName::IpAddress((*ip).into()),
                };
                let tls = tokio_rustls::TlsConnector::from(config.clone()).connect(name, stream).await
                    .map_err(|error| io_failure(&error, "TLS"))?;
                self.exchange(carrier, tls, headers, target, body).await
            }
        }
    }

    fn headers(&self, carrier: &Carrier, target: &Target, request: &Request<'_>, attempt: u32, body: &[u8]) -> Result<hyper::HeaderMap, Failure> {
        let mut headers = hyper::HeaderMap::new();
        let value = |text: &str| HeaderValue::from_str(text).map_err(|_| Failure::new(reasons::MALFORMED, "A request header is not valid.", false));
        headers.insert(header::HOST, value(&target.authority())?);
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(INPUT_MEDIA_TYPE));
        headers.insert(header::ACCEPT, value(&format!("{RESULT_MEDIA_TYPE}, application/json"))?);
        headers.insert(header::USER_AGENT, value(&format!("durable-workflow-server/{}", option_env!("DW_SERVER_VERSION").unwrap_or("dev")))?);
        headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
        headers.insert("idempotency-key", value(request.task_id)?);
        headers.insert("x-durable-workflow-service-call-id", value(request.call_id)?);
        headers.insert("x-durable-workflow-delivery-attempt", value(&attempt.to_string())?);
        match carrier.auth.as_ref().map(|auth| (&auth.name, &auth.source)) {
            None => {}
            Some((_, AuthSource::Bearer(secret))) => {
                headers.insert(header::AUTHORIZATION, bearer_header(&secret.0)
                    .ok_or_else(|| Failure::new(reasons::AUTH_UNAVAILABLE, "The carrier's token is not a valid header value.", false))?);
            }
            Some((name, AuthSource::BearerFile(path))) => {
                let secret = read_secret_file(path).ok().filter(|secret| !secret.0.is_empty());
                let header = secret.as_ref().and_then(|secret| bearer_header(&secret.0)).ok_or_else(|| Failure::new(reasons::AUTH_UNAVAILABLE,
                    format!("The carrier's auth_ref {name} could not be read."), false))?;
                headers.insert(header::AUTHORIZATION, header);
            }
            Some((_, AuthSource::Hmac { key, key_id })) => {
                use hmac::{Hmac, KeyInit, Mac};
                let timestamp = Utc::now().timestamp().to_string();
                let mut mac = Hmac::<sha2::Sha256>::new_from_slice(key.0.as_bytes()).expect("HMAC accepts any key length");
                mac.update(timestamp.as_bytes());
                mac.update(b".");
                mac.update(body);
                let signature = mac.finalize().into_bytes();
                let hex: String = signature.iter().map(|byte| format!("{byte:02x}")).collect();
                headers.insert("x-durable-workflow-timestamp", value(&timestamp)?);
                let mut signed = value(&format!("v1={hex}"))?;
                signed.set_sensitive(true);
                headers.insert("x-durable-workflow-signature", signed);
                if let Some(id) = key_id {
                    headers.insert("x-durable-workflow-key-id", value(id)?);
                }
            }
        }
        Ok(headers)
    }

    /// Sends the request on a connected stream and reads the response, with
    /// the body bounded by `max_response_bytes`.
    async fn exchange<S>(&self, carrier: &Carrier, stream: S, headers: hyper::HeaderMap, target: &Target, body: Bytes)
        -> Result<(u16, Option<String>, Vec<u8>), Failure>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let protocol = |error: hyper::Error| {
            if error.is_parse() || error.is_parse_too_large() || error.is_parse_status() {
                Failure::new(reasons::MALFORMED, "The carrier's answer is not a valid HTTP/1.1 response.", false)
            } else {
                Failure::new(reasons::UNREACHABLE, "The carrier closed the connection before its response was complete.", true)
            }
        };
        let (mut sender, connection) = hyper::client::conn::http1::Builder::new()
            .max_buf_size(MAX_HEAD_BYTES)
            .handshake::<_, Full<Bytes>>(hyper_util::rt::TokioIo::new(stream))
            .await
            .map_err(protocol)?;
        let _connection = ConnectionTask(tokio::spawn(async move {
            let _ = connection.await;
        }));
        let mut builder = hyper::Request::builder().method(hyper::Method::POST).uri(target.path.as_str());
        if let Some(map) = builder.headers_mut() {
            *map = headers;
        }
        let request = builder.body(Full::new(body))
            .map_err(|_| Failure::new(reasons::MALFORMED, "The carrier request could not be built.", false))?;
        let response = sender.send_request(request).await.map_err(protocol)?;
        let status = response.status().as_u16();
        let location = response.headers().get(header::LOCATION).and_then(|value| value.to_str().ok()).map(str::to_owned);
        let too_large = || Failure::new(reasons::RESPONSE_TOO_LARGE,
            format!("The carrier's response is over its max_response_bytes of {}.", carrier.max_response_bytes), false);
        let declared = response.headers().get(header::CONTENT_LENGTH).and_then(|value| value.to_str().ok()).and_then(|value| value.parse::<u64>().ok());
        if declared.is_some_and(|length| length > carrier.max_response_bytes) {
            return Err(too_large());
        }
        let mut body = response.into_body();
        let mut read = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(protocol)?;
            if let Ok(data) = frame.into_data() {
                if u64::try_from(read.len() + data.len()).unwrap_or(u64::MAX) > carrier.max_response_bytes {
                    return Err(too_large());
                }
                read.extend_from_slice(&data);
            }
        }
        Ok((status, location, read))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// The result limit the mapping tests use.
    const LIMIT: usize = 2 * 1024 * 1024;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn urls_are_absolute_https_without_credentials_or_ambiguous_ipv4() {
        let target = Target::parse("https://Carrier.Example.com/dw/invoke?x=1").unwrap();
        assert_eq!((target.host.clone(), target.port, target.path.as_str(), target.authority()),
            (Host::Name("carrier.example.com".into()), 443, "/dw/invoke?x=1", "carrier.example.com".to_owned()));
        assert_eq!(Target::parse("https://[2606:4700::1111]:8443").unwrap().authority(), "[2606:4700::1111]:8443");
        assert_eq!(Target::parse("http://127.0.0.1:9000").unwrap().path, "/");
        for refused in [
            "ftp://example.com/", "//example.com/", "example.com", "https://user:pass@example.com/", "https://example.com/#frag",
            "https://exa mple.com/", "https://exämple.com/", "https://example.com:0/", "https://example.com:65536/", "https://example.com:08/",
            "https://[fe80::1%25eth0]/", "https://[::1/", "https://-bad.example/", "https://ex_ample.com/", "https://a..b/", "https:///path",
            "https://example.com\\@evil/",
            // Request targets hyper refuses are refused at startup.
            "https://example.com/a`b", "https://example.com/a<b", "https://example.com/a>b", "https://example.com/?q=<x>",
            // Decimal, octal, hexadecimal and short IPv4 forms.
            "https://2130706433/", "https://0177.0.0.1/", "https://0x7f.0.0.1/", "https://0x7f000001/", "https://127.1/", "https://127.0.1/",
            "https://017700000001/", "https://1.2.3.04/", "https://256.1.1.1/", "https://1.2.3.4.5/", "https://example.0x10/",
        ] {
            assert!(Target::parse(refused).is_err(), "{refused} is refused");
        }
        assert_eq!(Target::parse("https://1.2.3.4/").unwrap().host, Host::Ip(ip("1.2.3.4")));
        assert_eq!(Target::parse("https://example.com./").unwrap().host, Host::Name("example.com".into()));
    }

    #[test]
    fn redirects_stay_on_the_carrier_origin() {
        let base = Target::parse("https://carrier.example/invoke").unwrap();
        assert_eq!(base.redirect("/v2/invoke").unwrap().path, "/v2/invoke");
        assert_eq!(base.redirect("https://carrier.example/v3").unwrap().path, "/v3");
        for refused in ["https://other.example/", "http://carrier.example/", "https://carrier.example:8443/", "//other.example/x", "next",
            "https://169.254.169.254/"] {
            assert!(base.redirect(refused).is_err(), "{refused} is refused");
        }
    }

    #[test]
    fn ipv4_ranges_are_classified() {
        use AddressClass::{Forbidden, Private, Public};
        for (address, class) in [
            ("8.8.8.8", Public), ("93.184.216.34", Public), ("172.32.0.1", Public), ("100.128.0.1", Public),
            ("127.0.0.1", Private("loopback")), ("127.255.255.254", Private("loopback")), ("10.1.2.3", Private("private")),
            ("172.16.0.1", Private("private")), ("172.31.255.255", Private("private")), ("192.168.1.1", Private("private")),
            ("100.64.0.1", Private("shared")), ("0.0.0.0", Forbidden("unspecified")), ("0.1.2.3", Forbidden("unspecified")),
            ("169.254.169.254", Forbidden("metadata")), ("169.254.170.2", Forbidden("metadata")), ("100.100.100.200", Forbidden("metadata")),
            ("169.254.1.1", Forbidden("link_local")), ("224.0.0.1", Forbidden("multicast")), ("239.255.255.250", Forbidden("multicast")),
            ("240.0.0.1", Forbidden("reserved")), ("255.255.255.255", Forbidden("reserved")), ("192.0.2.1", Forbidden("documentation")),
            ("198.51.100.7", Forbidden("documentation")), ("203.0.113.9", Forbidden("documentation")), ("198.18.0.1", Forbidden("benchmarking")),
            ("192.0.0.8", Forbidden("reserved")), ("192.88.99.1", Forbidden("reserved")),
        ] {
            assert_eq!(classify(ip(address)), class, "{address}");
        }
    }

    #[test]
    fn ipv6_ranges_and_embedded_ipv4_are_classified() {
        use AddressClass::{Forbidden, Private, Public};
        for (address, class) in [
            ("2606:4700:4700::1111", Public), ("2a00:1450:4001::1", Public),
            ("::1", Private("loopback")), ("::", Forbidden("unspecified")), ("fc00::1", Private("private")), ("fd12:3456::1", Private("private")),
            ("fd00:ec2::254", Forbidden("metadata")), ("fe80::1", Forbidden("link_local")), ("febf::1", Forbidden("link_local")),
            ("fec0::1", Forbidden("site_local")), ("ff02::1", Forbidden("multicast")), ("2001:db8::1", Forbidden("documentation")),
            ("2001::1", Forbidden("reserved")), ("2001:0:4136:e378::1", Forbidden("reserved")), ("100::1", Forbidden("reserved")),
            ("64:ff9b:1::1", Forbidden("reserved")), ("3fff::1", Forbidden("documentation")),
            // IPv4-mapped, IPv4-compatible, NAT64 and 6to4 forms of IPv4.
            ("::ffff:127.0.0.1", Private("loopback")), ("::ffff:169.254.169.254", Forbidden("metadata")), ("::ffff:10.0.0.1", Private("private")),
            ("::ffff:8.8.8.8", Public), ("::ffff:7f00:1", Private("loopback")), ("::127.0.0.1", Private("loopback")),
            ("::169.254.169.254", Forbidden("metadata")), ("64:ff9b::7f00:1", Private("loopback")), ("64:ff9b::a9fe:a9fe", Forbidden("metadata")),
            ("64:ff9b::808:808", Public), ("2002:7f00:1::1", Forbidden("loopback")), ("2002:a9fe:a9fe::1", Forbidden("metadata")),
            ("2002:0808:0808::1", Public),
            // The IPv4-translated form `::ffff:0:a.b.c.d`.
            ("::ffff:0:a9fe:a9fe", Forbidden("metadata")), ("::ffff:0:169.254.1.1", Forbidden("link_local")),
            ("::ffff:0:7f00:1", Private("loopback")), ("::ffff:0:a00:1", Private("private")), ("::ffff:0:808:808", Public),
        ] {
            assert_eq!(classify(ip(address)), class, "{address}");
        }
    }

    #[test]
    fn the_opt_in_opens_private_ranges_only() {
        assert_eq!(admit(ip("127.0.0.1"), false), Err("loopback"));
        assert_eq!(admit(ip("127.0.0.1"), true), Ok(()));
        assert_eq!(admit(ip("::ffff:192.168.0.1"), true), Ok(()));
        assert_eq!(admit(ip("169.254.169.254"), true), Err("metadata"));
        assert_eq!(admit(ip("::ffff:169.254.169.254"), true), Err("metadata"));
        assert_eq!(admit(ip("fe80::1"), true), Err("link_local"));
        assert_eq!(admit(ip("0.0.0.0"), true), Err("unspecified"));
        assert_eq!(admit(ip("2002:7f00:1::1"), true), Err("loopback"), "6to4 never reaches a private address");
        assert_eq!(admit(ip("8.8.8.8"), false), Ok(()));
    }

    fn lookup(name: &str) -> Option<String> {
        match name {
            "CARRIER_TOKEN" => Some("s3cret-token".into()),
            "SIGNING_KEY" => Some("signing-key".into()),
            _ => None,
        }
    }

    fn document(carrier: Value) -> Value {
        json!({"schema": CONFIG_SCHEMA, "version": 1, "carriers": {"billing": carrier},
            "auth_refs": {"token": {"type": "env", "env": "CARRIER_TOKEN"}, "signing": {"type": "hmac_sha256", "env": "SIGNING_KEY", "key_id": "k1"}}})
    }

    #[test]
    fn configuration_is_validated_fail_closed_without_echoing_secrets() {
        let valid = json!({"type": "invocable_http", "url": "https://billing.example/invoke", "namespaces": ["billing"], "auth_ref": "token"});
        let carriers = Carriers::from_document(&document(valid.clone()), &lookup).unwrap();
        assert!(!carriers.is_empty());
        assert_eq!(carriers.summary(), ["billing -> billing.example (auth_ref: token)"]);
        assert!(!format!("{carriers:?}").contains("s3cret"), "Debug never shows a secret");
        let cases = [
            (json!({"url": "http://billing.example/"}), "http url"),
            (json!({"url": "https://user@billing.example/"}), "credentials"),
            (json!({"url": "https://2130706433/"}), "numeric IPv4"),
            (json!({"url": "https://169.254.169.254/"}), "refused (metadata)"),
            (json!({"url": "https://10.0.0.1/"}), "refused (private)"),
            (json!({"method": "GET"}), "POST"),
            (json!({"namespaces": []}), "namespaces is required"),
            (json!({"timeout_seconds": 901}), "timeout_seconds"),
            (json!({"timeout_seconds": 0}), "timeout_seconds"),
            (json!({"max_response_bytes": 10}), "max_response_bytes"),
            (json!({"max_redirects": 6}), "max_redirects"),
            (json!({"retry_policy": {"max_attempts": 6}}), "max_attempts"),
            (json!({"retry_policy": {"backoff_seconds": [301]}}), "backoff_seconds"),
            (json!({"retry_policy": {"retryable_status_codes": [404]}}), "retryable_status_codes"),
            (json!({"auth_ref": null}), "missing_invocable_auth_ref"),
            (json!({"auth_ref": "nope"}), "unknown_auth_ref"),
            (json!({"capabilities": ["workflow_task"]}), "invalid_invocable_carrier_scope"),
            (json!({"surprise": true}), "unknown field surprise"),
            (json!({"type": "process"}), "type must be"),
            (json!({"url": "https://billing.example/a`b"}), "request target"),
            (json!({"max_concurrent_deliveries": 0}), "max_concurrent_deliveries"),
            (json!({"max_concurrent_deliveries": 33}), "at most the file-level max_concurrent_deliveries"),
        ];
        for (change, expected) in cases {
            let mut carrier = valid.clone();
            for (key, value) in change.as_object().unwrap() {
                carrier[key] = value.clone();
            }
            let error = Carriers::from_document(&document(carrier), &lookup).unwrap_err();
            assert!(error.contains(expected), "{change}: {error}");
            assert!(!error.contains("s3cret"), "{error}");
        }
        let unset = json!({"schema": CONFIG_SCHEMA, "version": 1, "carriers": {"billing": valid},
            "auth_refs": {"token": {"type": "env", "env": "MISSING_TOKEN"}}});
        assert!(Carriers::from_document(&unset, &lookup).unwrap_err().contains("MISSING_TOKEN is unset"));
        let mtls = json!({"schema": CONFIG_SCHEMA, "version": 1, "carriers": {}, "auth_refs": {}});
        assert!(Carriers::from_document(&mtls, &lookup).unwrap().is_empty());
        assert!(Carriers::from_document(&json!({"schema": "other", "version": 1, "carriers": {}}), &lookup).is_err());
        // The loopback development target may omit auth, with the opt-in.
        let local = json!({"type": "invocable_http", "url": "http://127.0.0.1:9000/", "namespaces": ["*"], "allow_private_targets": true});
        assert!(Carriers::from_document(&document(local.clone()), &lookup).is_ok());
        let mut closed = local;
        closed["allow_private_targets"] = json!(false);
        assert!(Carriers::from_document(&document(closed), &lookup).is_err());
        assert!(Carriers::from_setting(None, &lookup).unwrap().is_empty());
        assert!(Carriers::from_setting(Some("  "), &lookup).unwrap().is_empty());
        assert!(Carriers::from_setting(Some("/nonexistent/carriers.json"), &lookup).unwrap_err().starts_with(SETTING));
    }

    #[test]
    fn bindings_resolve_only_to_configured_carriers_and_namespaces() {
        let carrier = json!({"type": "invocable_http", "url": "https://billing.example/invoke", "namespaces": ["billing"], "auth_ref": "token"});
        let carriers = Carriers::from_document(&document(carrier), &lookup).unwrap();
        assert!(carriers.resolve(Some("billing"), None, "billing").is_some());
        assert!(carriers.resolve(Some("billing"), None, "BILLING").is_some());
        assert!(carriers.resolve(Some("billing"), None, "other").is_none(), "the carrier does not list the namespace");
        assert!(carriers.resolve(None, Some("billing"), "billing").is_some());
        assert!(carriers.resolve(None, Some("https://billing.example/invoke"), "billing").is_some());
        assert!(carriers.resolve(None, Some("https://billing.example/other"), "billing").is_none());
        assert!(carriers.resolve(None, Some("https://evil.example/"), "billing").is_none(), "a binding URL is never a target");
        assert!(carriers.resolve(Some("billing"), Some("https://evil.example/"), "billing").is_none());
        assert!(carriers.resolve(Some("billing"), Some("https://billing.example/invoke"), "billing").is_some());
        assert!(carriers.resolve(Some("missing"), None, "billing").is_none());
        assert!(carriers.resolve(None, None, "billing").is_none());
    }

    #[test]
    fn result_envelopes_map_as_the_mapper_does() {
        let success = json!({"schema": RESULT_SCHEMA, "version": 1, "outcome": {"status": "succeeded", "recorded": true},
            "task": {"id": "T1", "kind": "activity_task", "attempt": 1, "idempotency_key": "T1"},
            "result": {"payload": {"codec": "avro", "blob": "AA=="}}});
        let body = serde_json::to_vec(&success).unwrap();
        assert_eq!(map_response(200, &body, "T1", "T1", LIMIT), Mapped::Envelope(Outcome::Succeeded(Some(json!({"codec": "avro", "blob": "AA=="})))));
        assert!(matches!(map_response(200, &body, "T2", "T2", LIMIT), Mapped::Malformed(_)), "another task's envelope");
        assert!(matches!(map_response(500, &body, "T1", "T1", LIMIT), Mapped::Malformed(_)), "success needs a 2xx");
        assert!(matches!(map_response(200, b"{not json", "T1", "T1", LIMIT), Mapped::Malformed(_)));
        let mut bad_blob = success.clone();
        bad_blob["result"]["payload"]["blob"] = json!("%%%");
        assert!(matches!(map_response(200, &serde_json::to_vec(&bad_blob).unwrap(), "T1", "T1", LIMIT), Mapped::Malformed(_)));
        let mut empty = success.clone();
        empty["result"] = json!({});
        assert_eq!(map_response(200, &serde_json::to_vec(&empty).unwrap(), "T1", "T1", LIMIT), Mapped::Envelope(Outcome::Succeeded(None)));
        let failure = json!({"schema": RESULT_SCHEMA, "version": 1, "outcome": {"status": "failed", "retryable": true, "recorded": true},
            "task": {"id": "T1", "kind": "activity_task", "attempt": 1, "idempotency_key": "T1"},
            "failure": {"kind": "application", "classification": "application_error", "message": "Card declined.\u{0}", "type": "CardDeclined"}});
        let Mapped::Envelope(Outcome::Failed { reason, message, details }) = map_response(422, &serde_json::to_vec(&failure).unwrap(), "T1", "T1", LIMIT) else {
            panic!("a failure envelope");
        };
        assert_eq!((reason.as_str(), message.as_str()), ("CardDeclined", "Card declined."));
        assert_eq!(details, json!({"kind": "application", "classification": "application_error", "retryable": true, "cancelled": false}));
        let mut untyped = failure;
        untyped["failure"] = json!({});
        let Mapped::Envelope(Outcome::Failed { reason, .. }) = map_response(200, &serde_json::to_vec(&untyped).unwrap(), "T1", "T1", LIMIT) else {
            panic!("a failure envelope");
        };
        assert_eq!(reason, reasons::HANDLER_FAILED);
    }

    #[test]
    fn a_result_over_the_payload_limit_is_typed_as_too_large() {
        use base64::Engine as _;
        let result = |bytes: usize| {
            let blob = base64::engine::general_purpose::STANDARD.encode(vec![7_u8; bytes]);
            serde_json::to_vec(&json!({"schema": RESULT_SCHEMA, "version": 1, "outcome": {"status": "succeeded"},
                "task": {"id": "T1", "kind": "activity_task", "idempotency_key": "T1"}, "result": {"payload": {"codec": "avro", "blob": blob}}})).unwrap()
        };
        assert!(matches!(map_response(200, &result(1024), "T1", "T1", 1024), Mapped::Envelope(Outcome::Succeeded(Some(_)))));
        let Mapped::TooLarge(message) = map_response(200, &result(1025), "T1", "T1", 1024) else { panic!("too large") };
        assert!(message.contains("1025 bytes") && message.contains("1024"), "{message}");
    }

    #[test]
    fn bearer_headers_are_sensitive_and_exact() {
        let header = bearer_header("  abc.def  ").unwrap();
        assert_eq!(header.as_bytes(), b"Bearer abc.def");
        assert!(header.is_sensitive());
        assert!(bearer_header("bad\ntoken").is_none() && bearer_header("bad\u{7f}").is_none() && bearer_header("   ").is_none());
    }

    #[tokio::test]
    async fn a_carriers_own_limit_bounds_its_deliveries_within_the_node_and_one_call_waits_once() {
        let carrier = |limit: u64| json!({"type": "invocable_http", "url": "https://billing.example/invoke", "namespaces": ["*"],
            "auth_ref": "token", "max_concurrent_deliveries": limit});
        let file = json!({"schema": CONFIG_SCHEMA, "version": 1, "max_concurrent_deliveries": 3,
            "carriers": {"slow": carrier(1), "fast": carrier(3)}, "auth_refs": {"token": {"type": "env", "env": "CARRIER_TOKEN"}}});
        let carriers = Carriers::from_document(&file, &lookup).unwrap();
        let (slow, fast) = (carriers.named("slow").unwrap(), carriers.named("fast").unwrap());
        let held = carriers.slots(&slow, "call-1").await.expect("the first slow call");
        assert!(carriers.slots(&slow, "call-1").await.is_none(), "a call already pending on this node is not queued twice");
        let waiting = tokio::time::timeout(Duration::from_millis(100), carriers.slots(&slow, "call-2")).await;
        assert!(waiting.is_err(), "the slow carrier's own limit holds its second call");
        // The other carrier still has node slots.
        let a = carriers.slots(&fast, "call-3").await.unwrap();
        let b = carriers.slots(&fast, "call-4").await.unwrap();
        // The node-wide limit (3) is the outer bound.
        assert!(tokio::time::timeout(Duration::from_millis(100), carriers.slots(&fast, "call-5")).await.is_err());
        drop((held, a, b));
        assert!(carriers.slots(&slow, "call-1").await.is_some(), "a finished call frees its slots and its pending mark");
        // The default is 8, within the node's limit.
        let default = json!({"schema": CONFIG_SCHEMA, "version": 1, "max_concurrent_deliveries": 2,
            "carriers": {"billing": {"type": "invocable_http", "url": "https://billing.example/invoke", "namespaces": ["*"], "auth_ref": "token"}},
            "auth_refs": {"token": {"type": "env", "env": "CARRIER_TOKEN"}}});
        let carriers = Carriers::from_document(&default, &lookup).unwrap();
        assert_eq!(carriers.named("billing").unwrap().slots.available_permits(), 2);
        let carriers = Carriers::from_document(&document(json!({"type": "invocable_http", "url": "https://billing.example/invoke",
            "namespaces": ["*"], "auth_ref": "token"})), &lookup).unwrap();
        assert_eq!(carriers.named("billing").unwrap().slots.available_permits(), 8);
    }

    #[test]
    fn a_send_time_check_leaves_an_unconfigured_or_unlisted_carrier_alone() {
        let carrier = json!({"type": "invocable_http", "url": "https://billing.example/invoke", "namespaces": ["billing"], "auth_ref": "token"});
        let carriers = Carriers::from_document(&document(carrier), &lookup).unwrap();
        assert!(carriers.sendable("billing", "billing", "c1").is_some());
        assert!(carriers.sendable("billing", "other", "c2").is_none(), "the carrier no longer lists the namespace");
        assert!(carriers.sendable("gone", "billing", "c3").is_none(), "the carrier left the configuration");
    }

    /// A network whose names resolve from a script, one answer per lookup,
    /// and whose every address dials one local listener.
    struct Scripted {
        answers: Mutex<BTreeMap<String, VecDeque<Vec<IpAddr>>>>,
        listener: SocketAddr,
        dialed: Mutex<Vec<SocketAddr>>,
    }

    impl Network for Scripted {
        fn resolve<'a>(&'a self, host: &'a str, port: u16) -> BoxFuture<'a, io::Result<Vec<SocketAddr>>> {
            Box::pin(async move {
                let mut answers = self.answers.lock().unwrap();
                let queue = answers.get_mut(host).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such host"))?;
                let answer = if queue.len() > 1 { queue.pop_front().unwrap() } else { queue.front().cloned().unwrap_or_default() };
                Ok(answer.into_iter().map(|ip| SocketAddr::new(ip, port)).collect())
            })
        }

        fn connect(&self, address: SocketAddr) -> BoxFuture<'_, io::Result<TcpStream>> {
            self.dialed.lock().unwrap().push(address);
            Box::pin(TcpStream::connect(self.listener))
        }
    }

    /// Serves each connection the next scripted raw response, after reading
    /// the request. Returns the listener and the requests it read.
    async fn serve(responses: Vec<String>) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let requests = seen.clone();
        tokio::spawn(async move {
            for response in responses {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let mut buffer = vec![0; 65536];
                let mut read = 0;
                loop {
                    let n = socket.read(&mut buffer[read..]).await.unwrap_or(0);
                    read += n;
                    let text = String::from_utf8_lossy(&buffer[..read]).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length = text.lines().find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length: ").map(|n| n.trim().parse::<usize>().unwrap()))
                            .unwrap_or(0);
                        if read >= end + 4 + length || n == 0 {
                            requests.lock().unwrap().push(text);
                            break;
                        }
                    }
                    if n == 0 {
                        break;
                    }
                }
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (address, seen)
    }

    fn scripted(listener: SocketAddr, answers: &[(&str, Vec<Vec<&str>>)]) -> Arc<Scripted> {
        let answers = answers.iter().map(|(host, lookups)| {
            ((*host).to_owned(), lookups.iter().map(|ips| ips.iter().map(|text| ip(text)).collect()).collect())
        }).collect();
        Arc::new(Scripted { answers: Mutex::new(answers), listener, dialed: Mutex::new(Vec::new()) })
    }

    fn plain_carriers(url: &str, extra: Value) -> Carriers {
        let mut carrier = json!({"type": "invocable_http", "url": url, "namespaces": ["*"], "auth_ref": "token", "timeout_seconds": 5});
        for (key, value) in extra.as_object().cloned().unwrap_or_default() {
            carrier[key] = value;
        }
        let mut carriers = Carriers::from_document(&document(carrier), &lookup).unwrap();
        // The tests speak plain HTTP to a public-looking name that the
        // scripted network dials locally.
        let mut parsed = (*carriers.carriers["billing"]).clone();
        parsed.target.scheme = Scheme::Http;
        parsed.target.port = 80;
        parsed.tls = None;
        carriers.carriers = Arc::new(BTreeMap::from([("billing".to_owned(), Arc::new(parsed))]));
        carriers
    }

    fn envelope(_attempt: u32, _expiry: DateTime<Utc>) -> Value {
        json!({"schema": INPUT_SCHEMA, "version": 1})
    }

    fn success_body() -> String {
        json!({"schema": RESULT_SCHEMA, "version": 1, "outcome": {"status": "succeeded"},
            "task": {"id": "T1", "kind": "activity_task", "idempotency_key": "T1"}, "result": {"payload": {"codec": "avro", "blob": "AA=="}}}).to_string()
    }

    fn http(status: &str, headers: &str, body: &str) -> String {
        format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}", body.len())
    }

    #[tokio::test]
    async fn dns_rebinding_through_a_redirect_is_refused_at_the_second_hop() {
        let (listener, requests) = serve(vec![http("307 Temporary Redirect", "Location: /again\r\n", ""), http("200 OK", "", &success_body())]).await;
        // The first lookup answers a public address, the second loopback.
        let network = scripted(listener, &[("carrier.test", vec![vec!["93.184.216.34"], vec!["127.0.0.1"]])]);
        let carriers = plain_carriers("https://carrier.test/invoke", json!({"max_redirects": 2})).with_network(network.clone());
        let carrier = carriers.named("billing").unwrap();
        let request = Request { task_id: "T1", call_id: "c1", deadline: None, envelope: &envelope };
        let dispatched = carriers.dispatch(&carrier, &request).await;
        let Outcome::Failed { reason, message, .. } = &dispatched.outcome else { panic!("{dispatched:?}") };
        assert_eq!(reason, reasons::TARGET_REFUSED, "{message}");
        assert!(message.contains("loopback"), "{message}");
        assert_eq!(requests.lock().unwrap().len(), 1, "the rebound hop is never sent");
        assert_eq!(network.dialed.lock().unwrap().as_slice(), [SocketAddr::new(ip("93.184.216.34"), 80)]);
        let first = requests.lock().unwrap()[0].clone();
        assert!(first.starts_with("POST /invoke HTTP/1.1"), "{first}");
        assert!(first.to_ascii_lowercase().contains("authorization: bearer s3cret-token"), "{first}");
        assert!(first.to_ascii_lowercase().contains("idempotency-key: t1"), "{first}");
    }

    #[tokio::test]
    async fn a_name_with_any_refused_address_is_refused_before_connecting() {
        let (listener, requests) = serve(vec![http("200 OK", "", &success_body())]).await;
        let network = scripted(listener, &[("carrier.test", vec![vec!["93.184.216.34", "10.0.0.5"]])]);
        let carriers = plain_carriers("https://carrier.test/invoke", json!({})).with_network(network.clone());
        let carrier = carriers.named("billing").unwrap();
        let request = Request { task_id: "T1", call_id: "c1", deadline: None, envelope: &envelope };
        let dispatched = carriers.dispatch(&carrier, &request).await;
        assert!(matches!(&dispatched.outcome, Outcome::Failed { reason, .. } if reason == reasons::TARGET_REFUSED), "{dispatched:?}");
        assert!(network.dialed.lock().unwrap().is_empty() && requests.lock().unwrap().is_empty());
        // Mapped and NAT64 forms of a metadata address are refused too.
        for rebound in ["::ffff:169.254.169.254", "64:ff9b::a9fe:a9fe"] {
            let network = scripted(listener, &[("carrier.test", vec![vec![rebound]])]);
            let carriers = plain_carriers("https://carrier.test/invoke", json!({"allow_private_targets": true})).with_network(network.clone());
            let dispatched = carriers.dispatch(&carriers.named("billing").unwrap(), &request).await;
            assert!(matches!(&dispatched.outcome, Outcome::Failed { reason, .. } if reason == reasons::TARGET_REFUSED), "{rebound}");
            assert!(network.dialed.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn the_loopback_exemption_needs_every_address_to_be_loopback() {
        let request = Request { task_id: "T1", call_id: "c1", deadline: None, envelope: &envelope };
        // Plain http without auth, and https without auth, both on the
        // exemption.
        for url in ["http://localhost/run", "https://localhost/run"] {
            let config = json!({"type": "invocable_http", "url": url, "namespaces": ["*"], "allow_private_targets": true, "timeout_seconds": 5});
            for (answer, sent) in [(vec!["10.0.0.5"], false), (vec!["127.0.0.1", "192.168.1.9"], false), (vec!["::ffff:10.0.0.5"], false),
                (vec!["127.0.0.1", "::1"], true)] {
                let (listener, requests) = serve(vec![http("200 OK", "", &success_body())]).await;
                let network = scripted(listener, &[("localhost", vec![answer.clone()])]);
                let mut carriers = Carriers::from_document(&document(config.clone()), &lookup).unwrap().with_network(network.clone());
                let mut parsed = (*carriers.carriers["billing"]).clone();
                assert!(parsed.loopback_only, "{url}");
                parsed.target.scheme = Scheme::Http;
                parsed.target.port = 80;
                parsed.tls = None;
                carriers.carriers = Arc::new(BTreeMap::from([("billing".to_owned(), Arc::new(parsed))]));
                let dispatched = carriers.dispatch(&carriers.named("billing").unwrap(), &request).await;
                if sent {
                    assert_eq!(dispatched.outcome, Outcome::Succeeded(Some(json!({"codec": "avro", "blob": "AA=="}))), "{url} {answer:?}");
                } else {
                    let Outcome::Failed { reason, message, .. } = &dispatched.outcome else { panic!("{dispatched:?}") };
                    assert_eq!(reason, reasons::TARGET_REFUSED, "{url} {answer:?}: {message}");
                    assert!(message.contains("loopback development exemption"), "{message}");
                    assert!(network.dialed.lock().unwrap().is_empty() && requests.lock().unwrap().is_empty());
                }
            }
        }
        // An authenticated https carrier with the opt-in is not on the
        // exemption, and may reach a private address.
        let config = json!({"type": "invocable_http", "url": "https://carrier.test/run", "namespaces": ["*"], "auth_ref": "token",
            "allow_private_targets": true});
        assert!(!Carriers::from_document(&document(config), &lookup).unwrap().named("billing").unwrap().loopback_only);
    }

    #[tokio::test]
    async fn a_same_origin_307_is_followed_and_signed_requests_carry_their_signature() {
        let (listener, requests) = serve(vec![http("307 Temporary Redirect", "Location: /v2\r\n", ""), http("200 OK", "", &success_body())]).await;
        let network = scripted(listener, &[("carrier.test", vec![vec!["93.184.216.34"]])]);
        let carriers = plain_carriers("https://carrier.test/invoke", json!({"max_redirects": 1, "auth_ref": "signing"})).with_network(network);
        let request = Request { task_id: "T1", call_id: "c1", deadline: None, envelope: &envelope };
        let dispatched = carriers.dispatch(&carriers.named("billing").unwrap(), &request).await;
        assert_eq!(dispatched.outcome, Outcome::Succeeded(Some(json!({"codec": "avro", "blob": "AA=="}))));
        let seen = requests.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        assert!(seen[1].starts_with("POST /v2 HTTP/1.1"), "{}", seen[1]);
        let lower = seen[1].to_ascii_lowercase();
        assert!(lower.contains("x-durable-workflow-signature: v1=") && lower.contains("x-durable-workflow-key-id: k1"), "{lower}");
        assert!(!lower.contains("signing-key") && !lower.contains("authorization:"), "{lower}");
    }

    #[tokio::test]
    async fn redirects_are_refused_by_default_and_across_origins() {
        let request = Request { task_id: "T1", call_id: "c1", deadline: None, envelope: &envelope };
        for (location, extra, status) in [("/again", json!({}), "307 Temporary Redirect"), ("https://other.test/", json!({"max_redirects": 3}), "307 Temporary Redirect"),
            ("/again", json!({"max_redirects": 3}), "302 Found")] {
            let (listener, requests) = serve(vec![http(status, &format!("Location: {location}\r\n"), "")]).await;
            let network = scripted(listener, &[("carrier.test", vec![vec!["93.184.216.34"]]), ("other.test", vec![vec!["93.184.216.35"]])]);
            let carriers = plain_carriers("https://carrier.test/invoke", extra).with_network(network.clone());
            let dispatched = carriers.dispatch(&carriers.named("billing").unwrap(), &request).await;
            assert!(matches!(&dispatched.outcome, Outcome::Failed { reason, .. } if reason == reasons::REDIRECT_REFUSED), "{location}: {dispatched:?}");
            assert_eq!(requests.lock().unwrap().len(), 1);
            assert_eq!(network.dialed.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn oversize_and_malformed_answers_are_typed() {
        let request = Request { task_id: "T1", call_id: "c1", deadline: None, envelope: &envelope };
        let big = "x".repeat(4096);
        for (response, reason) in [
            (http("200 OK", "", &big), reasons::RESPONSE_TOO_LARGE),
            (format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1000\r\n{big}\r\n0\r\n\r\n"), reasons::RESPONSE_TOO_LARGE),
            (http("200 OK", "", "{\"not\": \"an envelope\"}"), reasons::MALFORMED),
            ("garbage\r\n\r\n".to_owned(), reasons::MALFORMED),
        ] {
            let (listener, _) = serve(vec![response]).await;
            let network = scripted(listener, &[("carrier.test", vec![vec!["93.184.216.34"]])]);
            let carriers = plain_carriers("https://carrier.test/invoke", json!({"max_response_bytes": 1024})).with_network(network);
            let dispatched = carriers.dispatch(&carriers.named("billing").unwrap(), &request).await;
            assert!(matches!(&dispatched.outcome, Outcome::Failed { reason: got, .. } if got == reason), "{reason}: {dispatched:?}");
        }
    }

    #[tokio::test]
    async fn retries_stop_before_the_deadline() {
        let responses = (0..5).map(|_| http("503 Service Unavailable", "", "")).collect();
        let (listener, requests) = serve(responses).await;
        let network = scripted(listener, &[("carrier.test", vec![vec!["93.184.216.34"]])]);
        let carriers = plain_carriers("https://carrier.test/invoke", json!({"retry_policy": {"max_attempts": 5, "backoff_seconds": [1]}}))
            .with_network(network);
        let deadline = Utc::now() + chrono::Duration::milliseconds(1500);
        let request = Request { task_id: "T1", call_id: "c1", deadline: Some(deadline), envelope: &envelope };
        let dispatched = carriers.dispatch(&carriers.named("billing").unwrap(), &request).await;
        assert!(matches!(&dispatched.outcome, Outcome::Failed { reason, .. } if reason == reasons::MALFORMED), "{dispatched:?}");
        assert_eq!((dispatched.deliveries, dispatched.http_status), (2, Some(503)), "the third delivery would start past the deadline");
        assert_eq!(requests.lock().unwrap().len(), 2);
        assert!(Utc::now() < deadline + chrono::Duration::milliseconds(500));
    }

    #[tokio::test]
    async fn a_request_over_its_limit_is_never_sent() {
        let (listener, requests) = serve(vec![http("200 OK", "", &success_body())]).await;
        let network = scripted(listener, &[("carrier.test", vec![vec!["93.184.216.34"]])]);
        let carriers = plain_carriers("https://carrier.test/invoke", json!({"max_request_bytes": 1024})).with_network(network.clone());
        let large = |_: u32, _: DateTime<Utc>| json!({"padding": "y".repeat(2048)});
        let request = Request { task_id: "T1", call_id: "c1", deadline: None, envelope: &large };
        let dispatched = carriers.dispatch(&carriers.named("billing").unwrap(), &request).await;
        assert!(matches!(&dispatched.outcome, Outcome::Failed { reason, .. } if reason == reasons::REQUEST_TOO_LARGE), "{dispatched:?}");
        assert!(requests.lock().unwrap().is_empty() && network.dialed.lock().unwrap().is_empty());
        assert_eq!(dispatched.deliveries, 0);
        let mut text = String::new();
        carriers.append_exposition(&mut text);
        assert!(text.contains("dw_invocable_carrier_deliveries_total{carrier=\"billing\",result=\"request_too_large\"} 1"), "{text}");
    }
}
