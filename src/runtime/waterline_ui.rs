//! The Waterline UI's files and how the Server serves them under
//! `DW_WATERLINE_PATH` (server#1691).
//!
//! A build embeds the UI when `DW_WATERLINE_UI_DIST` names a built `ui/dist`
//! (see `build.rs`); a plain `cargo build` embeds none. The binary refuses
//! `DW_WATERLINE_ENABLED=true` without one ([`WaterlineUi::for_startup`]).
//!
//! Under the base path, `{base}/session` and `{base}/api/*` belong to
//! `waterline.rs`. Every other request is the UI's:
//!
//! - `{base}` redirects to `{base}/`.
//! - `{base}/assets/*` is a content-hashed asset, cached as immutable, or
//!   `404` when the build has no such file.
//! - Another path that names a file of the build, such as `{base}/favicon.svg`,
//!   is that file, revalidated on each use.
//! - Every other path is `index.html`, never cached, so the UI's client-side
//!   router handles it. Its `="./` references are rewritten to `="{base}/`
//!   once, when the Server starts.
//!
//! Every response under the base path, the session and API ones included,
//! carries [`CONTENT_SECURITY_POLICY`] and the other headers in [`secure`].
//! Text assets that shrink are compressed with gzip at startup and sent to
//! clients that accept it.
use std::{borrow::Cow, collections::HashMap};

use axum::{
    body::Body,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/waterline_ui.rs"));
}

/// The policy the UI is built for: no inline script or style, nothing from
/// another origin, and no framing.
pub const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
connect-src 'self'; font-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";
/// The placeholder in `index.html` the base path replaces.
const BASE_META: &str = r#"<meta name="dw-waterline-base" content="./""#;
const IMMUTABLE: &str = "public, max-age=31536000, immutable";
/// Files outside `assets/` keep their names across builds.
const REVALIDATE: &str = "no-cache";
/// Gzip copies are kept for text files of at least this size that shrink by
/// a tenth or more.
const MIN_COMPRESSIBLE_BYTES: usize = 1024;

/// A built Waterline UI: `index.html` and the files beside it.
pub struct WaterlineUi {
    files: HashMap<String, UiFile>,
}

struct UiFile {
    bytes: Cow<'static, [u8]>,
    gzip: Option<Vec<u8>>,
    content_type: &'static str,
}

impl std::fmt::Debug for WaterlineUi {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("WaterlineUi").field("files", &self.files.len()).finish()
    }
}

/// Why this binary cannot serve Waterline.
pub const NO_UI: &str = "DW_WATERLINE_ENABLED is true, but this Server build has no Waterline UI. \
Use a published durableworkflow/server image, or build the Server with DW_WATERLINE_UI_DIST=ui/dist after \
npm ci && npm run build in ui/. Unset DW_WATERLINE_ENABLED to start without the UI.";

impl WaterlineUi {
    /// The UI this build embeds, or `None` for a build without one.
    pub fn embedded() -> Option<Self> {
        if embedded::FILES.is_empty() {
            return None;
        }
        let files = embedded::FILES.iter().map(|(path, bytes)| ((*path).to_owned(), Cow::Borrowed(*bytes)));
        Some(Self::from_parts(files).expect("build.rs checked the embedded UI"))
    }

    /// The UI a starting Server serves: `None` while Waterline is off, the
    /// embedded UI when it is on, and a refusal when it is on in a build
    /// without one.
    pub fn for_startup(enabled: bool, embedded: Option<Self>) -> Result<Option<Self>, String> {
        match (enabled, embedded) {
            (false, _) => Ok(None),
            (true, Some(ui)) => Ok(Some(ui)),
            (true, None) => Err(NO_UI.to_owned()),
        }
    }

    /// A UI from `(path, bytes)` pairs, paths relative to the build directory
    /// with `/` separators. `index.html` must carry the base placeholder.
    pub fn from_files(files: impl IntoIterator<Item = (String, Vec<u8>)>) -> Result<Self, String> {
        Self::from_parts(files.into_iter().map(|(path, bytes)| (path, Cow::Owned(bytes))))
    }

    fn from_parts(files: impl IntoIterator<Item = (String, Cow<'static, [u8]>)>) -> Result<Self, String> {
        let mut map = HashMap::new();
        for (path, bytes) in files {
            let plain = path.split('/').all(|segment| !segment.is_empty() && segment != "." && segment != ".."
                && segment.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte)));
            if !plain {
                return Err(format!("{path} is not a plain UI file path"));
            }
            let content_type = content_type(&path);
            let gzip = (compressible(content_type) && bytes.len() >= MIN_COMPRESSIBLE_BYTES)
                .then(|| super::response_compression::gzip(&bytes))
                .filter(|gzip| gzip.len() * 10 <= bytes.len() * 9);
            map.insert(path, UiFile { bytes, gzip, content_type });
        }
        let index = map.get("index.html").ok_or("the UI has no index.html")?;
        if !index.bytes.windows(BASE_META.len()).any(|window| window == BASE_META.as_bytes()) {
            return Err(format!("index.html has no {BASE_META}> placeholder"));
        }
        Ok(Self { files: map })
    }

    /// Files and their total size, for the startup line.
    pub fn size(&self) -> (usize, usize) {
        (self.files.len(), self.files.values().map(|file| file.bytes.len()).sum())
    }

    /// `index.html` with every `="./` pointing at `base` instead.
    fn index_for(&self, base: &str) -> Vec<u8> {
        let index = String::from_utf8_lossy(&self.files["index.html"].bytes).into_owned();
        index.replace("=\"./", &format!("=\"{base}/")).into_bytes()
    }
}

/// A UI mounted at one base path, with its `index.html` rewritten for it.
pub(super) struct MountedUi {
    ui: std::sync::Arc<WaterlineUi>,
    base: String,
    index: axum::body::Bytes,
}

impl MountedUi {
    pub(super) fn new(ui: std::sync::Arc<WaterlineUi>, base: &str) -> Self {
        let index = ui.index_for(base).into();
        Self { ui, base: base.to_owned(), index }
    }

    /// The answer for `rest`, the request path after the base path, which is
    /// empty or starts with `/` and is neither the session nor the API.
    pub(super) fn respond(&self, method: &Method, rest: &str, query: Option<&str>, headers: &HeaderMap) -> Response {
        if !matches!(*method, Method::GET | Method::HEAD) {
            let mut response = plain(StatusCode::METHOD_NOT_ALLOWED, "Waterline pages answer GET and HEAD.\n");
            response.headers_mut().insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
            return response;
        }
        if rest.is_empty() {
            let location = match query {
                Some(query) => format!("{}/?{query}", self.base),
                None => format!("{}/", self.base),
            };
            let mut response = StatusCode::PERMANENT_REDIRECT.into_response();
            if let Ok(location) = HeaderValue::from_str(&location) {
                response.headers_mut().insert(header::LOCATION, location);
            }
            return response;
        }
        let path = &rest[1..];
        let response = if path.starts_with("assets/") {
            match self.ui.files.get(path) {
                Some(file) => file_response(file, IMMUTABLE, headers),
                None => plain(StatusCode::NOT_FOUND, "No Waterline asset has this name.\n"),
            }
        } else {
            match self.ui.files.get(path).filter(|_| path != "index.html") {
                Some(file) => file_response(file, REVALIDATE, headers),
                None => self.index(),
            }
        };
        if *method == Method::HEAD {
            let (mut parts, body) = response.into_parts();
            if let Some(length) = axum::body::HttpBody::size_hint(&body).exact() {
                parts.headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
            }
            return Response::from_parts(parts, Body::empty());
        }
        response
    }

    fn index(&self) -> Response {
        let mut response = Body::from(self.index.clone()).into_response();
        let headers = response.headers_mut();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        response
    }
}

fn file_response(file: &UiFile, cache_control: &'static str, request: &HeaderMap) -> Response {
    let (bytes, encoded) = match &file.gzip {
        Some(gzip) if super::response_compression::accepts_gzip(request) => (gzip.clone(), true),
        _ => (file.bytes.to_vec(), false),
    };
    let mut response = Body::from(bytes).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(file.content_type));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache_control));
    if file.gzip.is_some() {
        headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    if encoded {
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    response
}

fn plain(status: StatusCode, body: &'static str) -> Response {
    let mut response = (status, body).into_response();
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    response
}

/// The headers every response under the base path carries. A response that
/// set no `Cache-Control` gets `no-store`.
pub(super) fn secure(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(CONTENT_SECURITY_POLICY));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert("cross-origin-opener-policy", HeaderValue::from_static("same-origin"));
    if !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, extension)| extension.to_ascii_lowercase()).as_deref() {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("webmanifest") => "application/manifest+json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("webp") => "image/webp",
        Some("woff2") => "font/woff2",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn compressible(content_type: &str) -> bool {
    content_type.starts_with("text/") || content_type.starts_with("application/") && content_type.contains("json")
        || content_type == "image/svg+xml"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_types_cover_what_vite_emits() {
        assert_eq!(content_type("assets/index-Ab12.js"), "text/javascript; charset=utf-8");
        assert_eq!(content_type("assets/index-Ab12.CSS"), "text/css; charset=utf-8");
        assert_eq!(content_type("favicon.svg"), "image/svg+xml");
        assert_eq!(content_type("assets/index.js.map"), "application/json");
        assert_eq!(content_type("LICENSE"), "application/octet-stream");
        assert!(compressible("text/javascript; charset=utf-8") && compressible("image/svg+xml") && compressible("application/json"));
        assert!(!compressible("image/png") && !compressible("application/octet-stream"));
    }

    #[test]
    fn a_ui_needs_an_index_with_the_base_placeholder_and_plain_paths() {
        let index = |html: &str| ("index.html".to_owned(), html.as_bytes().to_vec());
        assert!(WaterlineUi::from_files([index(r#"<meta name="dw-waterline-base" content="./" />"#)]).is_ok());
        assert!(WaterlineUi::from_files([index("<html></html>")]).unwrap_err().contains("placeholder"));
        assert!(WaterlineUi::from_files([("assets/a.js".to_owned(), vec![])]).unwrap_err().contains("no index.html"));
        for path in ["../x", "assets//a.js", "a b.js", "assets/./a.js", "/abs.js", "x?y"] {
            let files = [index(r#"<meta name="dw-waterline-base" content="./">"#), (path.to_owned(), vec![])];
            assert!(WaterlineUi::from_files(files).is_err(), "{path}");
        }
    }

    #[test]
    fn startup_refuses_waterline_without_a_ui() {
        let ui = || WaterlineUi::from_files([("index.html".to_owned(), BASE_META.as_bytes().to_vec())]).unwrap();
        assert!(WaterlineUi::for_startup(false, None).unwrap().is_none());
        assert!(WaterlineUi::for_startup(false, Some(ui())).unwrap().is_none());
        assert!(WaterlineUi::for_startup(true, Some(ui())).unwrap().is_some());
        let refusal = WaterlineUi::for_startup(true, None).unwrap_err();
        assert!(refusal.starts_with("DW_WATERLINE_ENABLED is true, but this Server build has no Waterline UI."), "{refusal}");
        assert!(refusal.contains("DW_WATERLINE_UI_DIST"), "{refusal}");
    }

    #[test]
    fn the_embedded_ui_is_present_exactly_when_the_build_named_one() {
        let named = option_env!("DW_WATERLINE_UI_DIST").is_some_and(|dist| !dist.trim().is_empty());
        let embedded = WaterlineUi::embedded();
        assert_eq!(embedded.is_some(), named);
        if let Some(ui) = embedded {
            // Every asset index.html names is in the build.
            let index = String::from_utf8(ui.index_for("/waterline")).unwrap();
            let referenced: Vec<&str> = index.split("=\"/waterline/").skip(1)
                .filter_map(|rest| rest.split('"').next()).filter(|path| !path.is_empty()).collect();
            assert!(referenced.iter().any(|path| path.starts_with("assets/") && path.ends_with(".js")), "{index}");
            for path in referenced {
                assert!(ui.files.contains_key(path), "index.html names {path}, which the build lacks");
            }
        }
    }
}
