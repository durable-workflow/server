//! PHP's `CompressResponse` middleware: a JSON answer of 1024 bytes or more
//! is sent gzip- or deflate-encoded when the request's `Accept-Encoding`
//! allows it, unless `DW_COMPRESSION_ENABLED` is false (default true).
//!
//! As in PHP, gzip wins over deflate at equal weight, `*` stands for both,
//! `q=0` refuses an encoding, an answer that already has a
//! `Content-Encoding` is left alone, and every eligible answer varies on
//! `Accept-Encoding`, including an identity response.
//! `deflate` is the zlib format (RFC 1950) that HTTP's `deflate` coding names,
//! not raw DEFLATE. Only answers whose whole body is already in memory (an
//! exact size hint) are encoded; streamed bodies pass through unchanged.
//! Bodies above [`INLINE_MAX_BYTES`] are encoded on a blocking thread, so a
//! large answer never stalls the runtime's async workers.
use axum::{
    body::{Body, HttpBody as _},
    extract::Request,
    http::{HeaderMap, HeaderValue, header},
    middleware::Next,
    response::Response,
};
use std::sync::OnceLock;

/// `CompressResponse::MIN_COMPRESS_BYTES`.
const MIN_COMPRESS_BYTES: u64 = 1024;
/// The largest in-memory answer that is encoded; bigger ones pass through.
const MAX_COMPRESS_BYTES: u64 = 64 * 1024 * 1024;
/// The largest body encoded on an async worker (measured about 10 ms at level
/// 6, 22-36 MB/s; see `encode_cost`); bigger bodies move to a blocking thread.
const INLINE_MAX_BYTES: usize = 256 * 1024;
/// zlib's default level, which PHP's `gzencode` and `gzdeflate` use.
const LEVEL: u8 = 6;

/// `config('server.compression.enabled')`: `filter_var(DW_COMPRESSION_ENABLED
/// ?? WORKFLOW_SERVER_COMPRESSION_ENABLED ?? true, FILTER_VALIDATE_BOOLEAN,
/// FILTER_NULL_ON_FAILURE) ?? true`, read once.
pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| configured(|name| std::env::var(name).ok()))
}

fn configured(lookup: impl Fn(&str) -> Option<String>) -> bool {
    crate::config_audit::effective(lookup, "DW_COMPRESSION_ENABLED", Some("WORKFLOW_SERVER_COMPRESSION_ENABLED"))
        .is_none_or(|value| value.filter_bool().unwrap_or(true))
}

/// The encodings advertised as `response_compression`.
pub(super) fn advertised() -> &'static [&'static str] {
    if enabled() { &["gzip", "deflate"] } else { &[] }
}

pub(super) async fn compress(request: Request, next: Next) -> Response {
    let active = enabled();
    let encoding = if active { preferred(request.headers()) } else { None };
    let mut response = next.run(request).await;
    let size = response.body().size_hint().exact();
    if !active
        || response.headers().contains_key(header::CONTENT_ENCODING)
        || !json(response.headers())
        || !size.is_some_and(|size| (MIN_COMPRESS_BYTES..=MAX_COMPRESS_BYTES).contains(&size))
    {
        return response;
    }
    let headers = response.headers_mut();
    let varies = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',').map(str::trim))
        .any(|field| field == "*" || field.eq_ignore_ascii_case("accept-encoding"));
    if !varies {
        headers.append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    match encoding {
        Some(encoding) => encode(response, encoding).await,
        None => response,
    }
}

/// `CompressResponse::preferredEncoding` over every `Accept-Encoding` value.
fn preferred(headers: &HeaderMap) -> Option<&'static str> {
    let (gzip, deflate) = weights(headers);
    if gzip > 0.0 && gzip >= deflate {
        Some("gzip")
    } else if deflate > 0.0 {
        Some("deflate")
    } else {
        None
    }
}

/// Whether `Accept-Encoding` admits gzip, for the Waterline UI's assets.
pub(super) fn accepts_gzip(headers: &HeaderMap) -> bool {
    weights(headers).0 > 0.0
}

/// The gzip and deflate weights `Accept-Encoding` gives, `*` included.
fn weights(headers: &HeaderMap) -> (f64, f64) {
    let mut accept = String::new();
    for value in headers.get_all(header::ACCEPT_ENCODING) {
        if let Ok(value) = value.to_str() {
            if !accept.is_empty() {
                accept.push(',');
            }
            accept.push_str(value);
        }
    }
    let (mut gzip, mut deflate, mut wildcard) = (None::<f64>, None::<f64>, None::<f64>);
    for part in accept.to_ascii_lowercase().split(',') {
        let mut segments = part.split(';').map(str::trim);
        let name = segments.next().unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let mut weight = 1.0;
        for segment in segments {
            if let Some(value) = segment.strip_prefix("q=") {
                weight = value.trim().parse::<f64>().ok().filter(|q| q.is_finite()).map_or(0.0, |q| q.clamp(0.0, 1.0));
            }
        }
        match name {
            "*" => wildcard = Some(weight),
            "gzip" => gzip = Some(gzip.map_or(weight, |q| q.max(weight))),
            "deflate" => deflate = Some(deflate.map_or(weight, |q| q.max(weight))),
            _ => {}
        }
    }
    (gzip.or(wildcard).unwrap_or(0.0), deflate.or(wildcard).unwrap_or(0.0))
}

fn json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("application/json"))
}

async fn encode(response: Response, encoding: &'static str) -> Response {
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, MAX_COMPRESS_BYTES as usize).await else {
        // An exact-sized in-memory body cannot fail to collect.
        return Response::from_parts(parts, Body::empty());
    };
    let encoded = if bytes.len() <= INLINE_MAX_BYTES {
        encode_bytes(&bytes, encoding)
    } else {
        let source = bytes.clone();
        match tokio::task::spawn_blocking(move || encode_bytes(&source, encoding)).await {
            Ok(encoded) => encoded,
            // A failed encoder thread leaves the answer as it was.
            Err(_) => return Response::from_parts(parts, Body::from(bytes)),
        }
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static(encoding));
    Response::from_parts(parts, Body::from(encoded))
}

fn encode_bytes(bytes: &[u8], encoding: &str) -> Vec<u8> {
    match encoding {
        "gzip" => gzip(bytes),
        _ => miniz_oxide::deflate::compress_to_vec_zlib(bytes, LEVEL),
    }
}

/// `gzencode`: an RFC 1952 member around one raw DEFLATE stream.
pub(super) fn gzip(data: &[u8]) -> Vec<u8> {
    const CRC32: crc::Crc<u32> = crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC);
    // Magic, deflate method, no flags or time, default level, Unix.
    let mut member = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3];
    member.extend(miniz_oxide::deflate::compress_to_vec(data, LEVEL));
    member.extend(CRC32.checksum(data).to_le_bytes());
    member.extend((data.len() as u32).to_le_bytes());
    member
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::StatusCode, middleware, response::IntoResponse, routing::get};
    use tower::ServiceExt as _;

    fn accept(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_str(value).unwrap());
        headers
    }

    #[test]
    fn preferred_encoding_follows_php() {
        assert_eq!(preferred(&HeaderMap::new()), None);
        assert_eq!(preferred(&accept("gzip")), Some("gzip"));
        assert_eq!(preferred(&accept("br, gzip")), Some("gzip"));
        assert_eq!(preferred(&accept("deflate")), Some("deflate"));
        assert_eq!(preferred(&accept("deflate, gzip")), Some("gzip"));
        assert_eq!(preferred(&accept("gzip;q=0.5, deflate")), Some("deflate"));
        assert_eq!(preferred(&accept("gzip;q=0")), None);
        assert_eq!(preferred(&accept("GZIP")), Some("gzip"));
        assert_eq!(preferred(&accept("*")), Some("gzip"));
        assert_eq!(preferred(&accept("*;q=0")), None);
        assert_eq!(preferred(&accept("gzip;q=0, *")), Some("deflate"));
        assert_eq!(preferred(&accept("br, zstd")), None);
        assert_eq!(preferred(&accept("identity")), None);
        assert_eq!(preferred(&accept("gzip;q=x")), None);
    }

    #[test]
    fn setting_defaults_to_enabled_and_reads_the_legacy_name() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| (*value).to_owned())
        };
        assert!(configured(env(&[])));
        assert!(configured(env(&[("DW_COMPRESSION_ENABLED", "true")])));
        assert!(!configured(env(&[("DW_COMPRESSION_ENABLED", "false")])));
        assert!(!configured(env(&[("DW_COMPRESSION_ENABLED", "0")])));
        assert!(!configured(env(&[("DW_COMPRESSION_ENABLED", "")])));
        assert!(configured(env(&[("DW_COMPRESSION_ENABLED", "maybe")])));
        assert!(!configured(env(&[("WORKFLOW_SERVER_COMPRESSION_ENABLED", "off")])));
        assert!(configured(env(&[("DW_COMPRESSION_ENABLED", "on"), ("WORKFLOW_SERVER_COMPRESSION_ENABLED", "off")])));
    }

    fn app() -> Router {
        Router::new()
            .route("/big", get(|| async { axum::Json(serde_json::json!({"blob": "x".repeat(4096)})) }))
            .route("/small", get(|| async { axum::Json(serde_json::json!({"ok": true})) }))
            .route("/large", get(|| async {
                // Above INLINE_MAX_BYTES: encoded on a blocking thread.
                let events: Vec<String> = (0..40_000).map(|n| format!("event-{n:08}-{}", "y".repeat(16))).collect();
                axum::Json(serde_json::json!({"events": events}))
            }))
            .route("/text", get(|| async { "y".repeat(4096) }))
            .route(
                "/encoded",
                get(|| async {
                    ([(header::CONTENT_TYPE, "application/json"), (header::CONTENT_ENCODING, "identity")], "z".repeat(4096))
                        .into_response()
                }),
            )
            .route(
                "/streamed",
                get(|| async {
                    let chunks = futures_util::stream::iter(vec![Ok::<_, std::io::Error>("w".repeat(4096))]);
                    ([(header::CONTENT_TYPE, "application/json")], Body::from_stream(chunks)).into_response()
                }),
            )
            .layer(middleware::from_fn(compress))
    }

    async fn get_with(path: &str, accept_encoding: Option<&str>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut request = axum::http::Request::builder().uri(path);
        if let Some(value) = accept_encoding {
            request = request.header(header::ACCEPT_ENCODING, value);
        }
        let response = app().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
        let (parts, body) = response.into_parts();
        (parts.status, parts.headers, axum::body::to_bytes(body, usize::MAX).await.unwrap().to_vec())
    }

    #[tokio::test]
    async fn large_json_answers_are_encoded_and_decode_to_the_same_bytes() {
        let (_, plain_headers, plain) = get_with("/big", None).await;
        assert!(!plain_headers.contains_key(header::CONTENT_ENCODING));
        assert_eq!(plain_headers[header::VARY], "Accept-Encoding");
        let (_, identity_headers, identity) = get_with("/big", Some("gzip;q=0, identity")).await;
        assert!(!identity_headers.contains_key(header::CONTENT_ENCODING));
        assert_eq!(identity_headers[header::VARY], "Accept-Encoding");
        assert_eq!(identity, plain);
        let (status, headers, gzipped) = get_with("/big", Some("br, gzip")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_ENCODING], "gzip");
        assert_eq!(headers[header::VARY], "Accept-Encoding");
        assert!(gzipped.len() < plain.len() / 10);
        assert_eq!(&gzipped[..2], &[0x1f, 0x8b]);
        let crc = u32::from_le_bytes(gzipped[gzipped.len() - 8..gzipped.len() - 4].try_into().unwrap());
        let length = u32::from_le_bytes(gzipped[gzipped.len() - 4..].try_into().unwrap());
        let inflated = miniz_oxide::inflate::decompress_to_vec(&gzipped[10..gzipped.len() - 8]).unwrap();
        assert_eq!(inflated, plain);
        assert_eq!(length as usize, plain.len());
        assert_eq!(crc, crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC).checksum(&plain));

        let (_, headers, deflated) = get_with("/big", Some("deflate")).await;
        assert_eq!(headers[header::CONTENT_ENCODING], "deflate");
        // HTTP `deflate` is the zlib format: a CMF/FLG header, then DEFLATE.
        assert_eq!(deflated[0] & 0x0f, 8);
        assert_eq!((u16::from(deflated[0]) << 8 | u16::from(deflated[1])) % 31, 0);
        assert_eq!(miniz_oxide::inflate::decompress_to_vec_zlib(&deflated).unwrap(), plain);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_large_answer_is_encoded_off_the_async_workers_and_decodes_to_the_same_bytes() {
        let (_, _, plain) = get_with("/large", None).await;
        assert!(plain.len() > INLINE_MAX_BYTES, "{}", plain.len());
        let (_, headers, gzipped) = get_with("/large", Some("gzip")).await;
        assert_eq!(headers[header::CONTENT_ENCODING], "gzip");
        let inflated = miniz_oxide::inflate::decompress_to_vec(&gzipped[10..gzipped.len() - 8]).unwrap();
        assert_eq!(inflated, plain);
        let (_, headers, deflated) = get_with("/large", Some("deflate")).await;
        assert_eq!(headers[header::CONTENT_ENCODING], "deflate");
        assert_eq!(miniz_oxide::inflate::decompress_to_vec_zlib(&deflated).unwrap(), plain);
    }

    /// Level-6 cost by answer size, which sizes INLINE_MAX_BYTES:
    /// `cargo test --release --lib response_compression::tests::encode_cost -- --ignored --nocapture`.
    #[test]
    #[ignore = "benchmark"]
    fn encode_cost() {
        for size in [17 * 1024, 256 * 1024, 8 * 1024 * 1024] {
            let body = serde_json::to_vec(&(0..size / 24).map(|n| format!("event-{n:08}-{}", n % 97)).collect::<Vec<_>>()).unwrap();
            let started = std::time::Instant::now();
            let encoded = gzip(&body);
            let elapsed = started.elapsed();
            println!("{} -> {} bytes in {:?} ({:.0} MB/s)", body.len(), encoded.len(), elapsed,
                body.len() as f64 / elapsed.as_secs_f64() / 1e6);
        }
    }

    #[tokio::test]
    async fn small_non_json_encoded_and_streamed_answers_pass_through() {
        for path in ["/small", "/text", "/encoded", "/streamed"] {
            let (_, plain_headers, plain) = get_with(path, None).await;
            let (_, headers, body) = get_with(path, Some("gzip")).await;
            assert_eq!(body, plain, "{path}");
            assert_eq!(headers.get(header::CONTENT_ENCODING), plain_headers.get(header::CONTENT_ENCODING), "{path}");
            assert!(!headers.contains_key(header::VARY), "{path}");
        }
    }

    #[test]
    fn fuzz_accept_encoding_and_lossless_compression_roundtrip() {
        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }
            fn pick<'a, T>(&mut self, slice: &'a [T]) -> &'a T {
                &slice[(self.next() as usize) % slice.len()]
            }
        }
        let parts = [
            "gzip", "deflate", "br", "zstd", "identity", "*", "", "GZIP", "Deflate",
            ";q=0", ";q=0.0", ";q=0.5", ";q=1", ";q=1.5", ";q=-1", ";q=NaN", ";q=inf",
            ";q=abc", ";foo=bar", " ", ",", ";",
        ];
        let mut rng = Rng(0xc011_e551_0900_1234);
        for _ in 0..1000 {
            let mut headers = HeaderMap::new();
            let header_count = 1 + (rng.next() as usize % 3);
            for _ in 0..header_count {
                let mut val = String::new();
                let toks = 1 + (rng.next() as usize % 8);
                for _ in 0..toks {
                    val.push_str(rng.pick(&parts));
                }
                if let Ok(hv) = HeaderValue::from_str(&val) {
                    headers.append(header::ACCEPT_ENCODING, hv);
                }
            }
            let (gz, df) = weights(&headers);
            assert!(gz.is_finite() && (0.0..=1.0).contains(&gz));
            assert!(df.is_finite() && (0.0..=1.0).contains(&df));
            let pref = preferred(&headers);
            assert_eq!(accepts_gzip(&headers), gz > 0.0);
            if gz > 0.0 && gz >= df {
                assert_eq!(pref, Some("gzip"));
            } else if df > 0.0 {
                assert_eq!(pref, Some("deflate"));
            } else {
                assert_eq!(pref, None);
            }
        }
        for _ in 0..200 {
            let len = rng.next() as usize % 4096;
            let payload: Vec<u8> = (0..len).map(|_| (rng.next() & 0xff) as u8).collect();
            let gz = encode_bytes(&payload, "gzip");
            assert_eq!(&gz[..2], &[0x1f, 0x8b]);
            let inflated_gz = miniz_oxide::inflate::decompress_to_vec(&gz[10..gz.len() - 8]).unwrap();
            assert_eq!(inflated_gz, payload);
            let df = encode_bytes(&payload, "deflate");
            let inflated_df = miniz_oxide::inflate::decompress_to_vec_zlib(&df).unwrap();
            assert_eq!(inflated_df, payload);
        }
    }
}
