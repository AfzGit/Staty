//! Embedded HTTP server + JSON API. See `docs/CONTRACT.md`.
//!
//! Uses `tiny_http` in a blocking single-threaded handling loop. All assets are
//! embedded at compile time with `include_str!`. The shared snapshot lock is
//! only held long enough to clone the snapshot; JSON serialization and socket
//! writes happen without the lock.

use std::io::Cursor;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::model::Snapshot;

const INDEX_HTML: &str = include_str!("../web/index.html");
const STYLE_CSS: &str = include_str!("../web/style.css");
const APP_JS: &str = include_str!("../web/app.js");
const FAVICON_SVG: &str = include_str!("../web/favicon.svg");
// Pre-compressed with gzip -9; served when the client advertises gzip support.
const INDEX_HTML_GZ: &[u8] = include_bytes!("../web/index.html.gz");
const STYLE_CSS_GZ: &[u8] = include_bytes!("../web/style.css.gz");
const APP_JS_GZ: &[u8] = include_bytes!("../web/app.js.gz");

const HEALTH_BODY: &str = r#"{"status":"ok","service":"staty","version":"0.1.1"}"#;
const CSP: &str = "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'";

/// Blocking HTTP server loop. Prints the listening line to stderr after a
/// successful bind. Accept errors are logged and retried.
pub fn serve(bind: &str, shared: Arc<RwLock<Snapshot>>) -> Result<(), String> {
    serve_with_announce(bind, shared, true)
}

/// Same as [`serve`], but allows suppressing the startup line. The combined
/// `--web --tui` mode uses `announce = false` so the background server thread
/// never writes into the alternate screen owned by the terminal UI.
pub fn serve_with_announce(
    bind: &str,
    shared: Arc<RwLock<Snapshot>>,
    announce: bool,
) -> Result<(), String> {
    let server = Server::http(bind).map_err(|err| format!("failed to bind {bind}: {err}"))?;
    if announce {
        eprintln!("staty: web dashboard listening on http://{bind}");
    }

    loop {
        match server.recv() {
            Ok(request) => handle_request(request, &shared),
            Err(err) => {
                eprintln!("staty: web accept error: {err}");
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

fn handle_request(request: Request, shared: &Arc<RwLock<Snapshot>>) {
    let is_read = matches!(request.method(), Method::Get | Method::Head);
    let path = request
        .url()
        .split('?')
        .next()
        .unwrap_or("/")
        .to_string();

    let gzip = is_read && request_accepts_gzip(&request);
    let response = if is_read {
        match resolve_route(&path) {
            Route::Index => asset_response(
                INDEX_HTML,
                INDEX_HTML_GZ,
                "text/html; charset=utf-8",
                gzip,
            ),
            Route::StyleCss => asset_response(
                STYLE_CSS,
                STYLE_CSS_GZ,
                "text/css; charset=utf-8",
                gzip,
            ),
            Route::AppJs => asset_response(
                APP_JS,
                APP_JS_GZ,
                "text/javascript; charset=utf-8",
                gzip,
            ),
            Route::FaviconSvg => static_response(FAVICON_SVG, "image/svg+xml"),
            Route::FaviconIco => no_content_response(),
            Route::Snapshot => snapshot_response(shared),
            Route::Healthz => health_response(),
            Route::NotFound => api_error(StatusCode(404), "not found", &[]),
        }
    } else {
        api_error(
            StatusCode(405),
            "method not allowed",
            &[("Allow", "GET, HEAD")],
        )
    };

    if let Err(err) = request.respond(response) {
        eprintln!("staty: failed to send response: {err}");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Index,
    StyleCss,
    AppJs,
    FaviconSvg,
    FaviconIco,
    Snapshot,
    Healthz,
    NotFound,
}

fn resolve_route(path: &str) -> Route {
    match path {
        "/" | "/index.html" => Route::Index,
        "/style.css" => Route::StyleCss,
        "/app.js" => Route::AppJs,
        "/favicon.svg" => Route::FaviconSvg,
        "/favicon.ico" => Route::FaviconIco,
        "/api/snapshot" => Route::Snapshot,
        "/api/healthz" => Route::Healthz,
        _ => Route::NotFound,
    }
}

fn add_header(response: &mut Response<Cursor<Vec<u8>>>, name: &[u8], value: &[u8]) {
    if let Ok(header) = Header::from_bytes(name, value) {
        response.add_header(header);
    }
}

fn base_response(
    status: StatusCode,
    content_type: Option<&str>,
    body: Vec<u8>,
    extra_headers: &[(&str, &str)],
) -> Response<Cursor<Vec<u8>>> {
    // A large chunk threshold keeps responses as Content-Length + body instead
    // of chunked transfer encoding (and gives HEAD the right Content-Length).
    let mut response = Response::from_data(body)
        .with_status_code(status)
        .with_chunked_threshold(usize::MAX);

    if let Some(ct) = content_type {
        add_header(&mut response, b"Content-Type", ct.as_bytes());
    }
    add_header(&mut response, b"X-Content-Type-Options", b"nosniff");
    add_header(&mut response, b"Referrer-Policy", b"no-referrer");
    add_header(&mut response, b"Content-Security-Policy", CSP.as_bytes());
    // NOTE: tiny_http 0.12 filters out `Connection` headers in add_header();
    // this call documents intent and will take effect if that changes.
    add_header(&mut response, b"Connection", b"close");
    for (name, value) in extra_headers {
        add_header(&mut response, name.as_bytes(), value.as_bytes());
    }
    response
}

/// True when an `Accept-Encoding` header value permits gzip (gzip token present
/// and not explicitly disabled with q=0 or q=0.0).
fn accepts_gzip_encoding(header_value: &str) -> bool {
    header_value.split(',').any(|part| {
        let mut params = part.trim().split(';');
        let coding = params.next().unwrap_or("").trim();
        if !coding.eq_ignore_ascii_case("gzip") {
            return false;
        }
        !params.any(|p| {
            let p = p.trim();
            p.eq_ignore_ascii_case("q=0")
                || p.eq_ignore_ascii_case("q=0.0")
                || p.eq_ignore_ascii_case("q=0.00")
                || p.eq_ignore_ascii_case("q=0.000")
        })
    })
}

fn request_accepts_gzip(request: &Request) -> bool {
    request.headers().iter().any(|h| {
        h.field
            .as_str()
            .as_str()
            .eq_ignore_ascii_case("Accept-Encoding")
            && accepts_gzip_encoding(h.value.as_str())
    })
}

fn static_response(body: &str, content_type: &str) -> Response<Cursor<Vec<u8>>> {
    base_response(
        StatusCode(200),
        Some(content_type),
        body.as_bytes().to_vec(),
        &[("Vary", "Accept-Encoding")],
    )
}

fn gzip_static_response(body: &[u8], content_type: &str) -> Response<Cursor<Vec<u8>>> {
    base_response(
        StatusCode(200),
        Some(content_type),
        body.to_vec(),
        &[("Content-Encoding", "gzip"), ("Vary", "Accept-Encoding")],
    )
}

fn asset_response(
    raw: &str,
    gz: &[u8],
    content_type: &str,
    gzip: bool,
) -> Response<Cursor<Vec<u8>>> {
    if gzip {
        gzip_static_response(gz, content_type)
    } else {
        static_response(raw, content_type)
    }
}

fn no_content_response() -> Response<Cursor<Vec<u8>>> {
    base_response(StatusCode(204), None, Vec::new(), &[])
}

fn health_response() -> Response<Cursor<Vec<u8>>> {
    base_response(
        StatusCode(200),
        Some("application/json"),
        HEALTH_BODY.as_bytes().to_vec(),
        &[("Cache-Control", "no-store")],
    )
}

fn api_error(
    status: StatusCode,
    message: &str,
    extra_headers: &[(&str, &str)],
) -> Response<Cursor<Vec<u8>>> {
    let body = serde_json::json!({ "error": message }).to_string();
    base_response(
        status,
        Some("application/json"),
        body.into_bytes(),
        extra_headers,
    )
}

fn snapshot_response(shared: &Arc<RwLock<Snapshot>>) -> Response<Cursor<Vec<u8>>> {
    // Clone under the lock and release it immediately; never serialize or write
    // to a potentially slow client while holding the RwLock.
    let snapshot = match shared.read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    match serde_json::to_string(&snapshot) {
        Ok(body) => base_response(
            StatusCode(200),
            Some("application/json"),
            body.into_bytes(),
            &[("Cache-Control", "no-store")],
        ),
        Err(err) => {
            eprintln!("staty: failed to serialize snapshot: {err}");
            api_error(StatusCode(500), "snapshot serialization failed", &[])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn header_value<'a>(
        response: &'a Response<Cursor<Vec<u8>>>,
        name: &str,
    ) -> Option<&'a str> {
        response
            .headers()
            .iter()
            .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str())
    }

    fn body_of(response: Response<Cursor<Vec<u8>>>) -> String {
        let mut cursor = response.into_reader();
        let mut out = String::new();
        cursor.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn routes_resolve_per_contract() {
        assert_eq!(resolve_route("/"), Route::Index);
        assert_eq!(resolve_route("/style.css"), Route::StyleCss);
        assert_eq!(resolve_route("/app.js"), Route::AppJs);
        assert_eq!(resolve_route("/favicon.svg"), Route::FaviconSvg);
        assert_eq!(resolve_route("/favicon.ico"), Route::FaviconIco);
        assert_eq!(resolve_route("/api/snapshot"), Route::Snapshot);
        assert_eq!(resolve_route("/api/healthz"), Route::Healthz);
        assert_eq!(resolve_route("/nope"), Route::NotFound);
        assert_eq!(resolve_route("/api/snapshot/extra"), Route::NotFound);
    }

    #[test]
    fn static_response_has_type_and_security_headers() {
        let response = static_response("<h1>hi</h1>", "text/html; charset=utf-8");
        assert_eq!(response.status_code().0, 200);
        assert_eq!(
            header_value(&response, "Content-Type"),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(header_value(&response, "X-Content-Type-Options"), Some("nosniff"));
        assert_eq!(header_value(&response, "Referrer-Policy"), Some("no-referrer"));
        assert_eq!(
            header_value(&response, "Content-Security-Policy"),
            Some(CSP)
        );
        assert_eq!(response.data_length(), Some(11));
        assert_eq!(body_of(response), "<h1>hi</h1>");
    }

    #[test]
    fn health_and_errors_are_json() {
        let health = health_response();
        assert_eq!(health.status_code().0, 200);
        assert_eq!(header_value(&health, "Content-Type"), Some("application/json"));
        assert_eq!(body_of(health), HEALTH_BODY);

        let (status, allow, body) = {
            let resp = api_error(
                StatusCode(405),
                "method not allowed",
                &[("Allow", "GET, HEAD")],
            );
            (
                resp.status_code().0,
                header_value(&resp, "Allow").map(str::to_string),
                body_of(resp),
            )
        };
        assert_eq!(status, 405);
        assert_eq!(allow.as_deref(), Some("GET, HEAD"));
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["error"], "method not allowed");
    }

    #[test]
    fn snapshot_response_serializes_shared_snapshot() {
        let shared = Arc::new(RwLock::new(Snapshot::default()));
        let response = snapshot_response(&shared);
        assert_eq!(response.status_code().0, 200);
        assert_eq!(header_value(&response, "Content-Type"), Some("application/json"));
        assert_eq!(header_value(&response, "Cache-Control"), Some("no-store"));
        let parsed: serde_json::Value = serde_json::from_str(&body_of(response)).unwrap();
        assert_eq!(parsed["schema_version"], 1);
        // The read lock must have been released before serializing/responding.
        assert!(shared.try_write().is_ok());
    }

    #[test]
    fn no_content_has_204_and_no_body() {
        let response = no_content_response();
        assert_eq!(response.status_code().0, 204);
        assert_eq!(header_value(&response, "X-Content-Type-Options"), Some("nosniff"));
        assert_eq!(response.data_length(), Some(0));
    }

    #[test]
    fn gzip_negotiation_handles_q_values_and_multiple_codings() {
        assert!(accepts_gzip_encoding("gzip, deflate, br"));
        assert!(accepts_gzip_encoding("br;q=1.0, gzip;q=0.8"));
        assert!(accepts_gzip_encoding("GZIP"));
        assert!(!accepts_gzip_encoding("br, deflate"));
        assert!(!accepts_gzip_encoding("gzip;q=0"));
        assert!(!accepts_gzip_encoding("gzip; q=0.00, br"));
        assert!(!accepts_gzip_encoding("identity"));
        assert!(!accepts_gzip_encoding(""));
    }

    #[test]
    fn gzip_asset_has_encoding_and_vary_headers() {
        let response = gzip_static_response(b"compressed", "text/css; charset=utf-8");
        assert_eq!(response.status_code().0, 200);
        assert_eq!(
            header_value(&response, "Content-Type"),
            Some("text/css; charset=utf-8")
        );
        assert_eq!(header_value(&response, "Content-Encoding"), Some("gzip"));
        assert_eq!(header_value(&response, "Vary"), Some("Accept-Encoding"));
        assert_eq!(response.data_length(), Some(10));
        let raw = static_response("plain", "text/plain");
        assert_eq!(header_value(&raw, "Content-Encoding"), None);
        assert_eq!(header_value(&raw, "Vary"), Some("Accept-Encoding"));
    }

    #[test]
    fn embedded_gzip_assets_are_valid_gzip() {
        for bytes in [INDEX_HTML_GZ, STYLE_CSS_GZ, APP_JS_GZ] {
            assert!(bytes.len() > 2);
            assert_eq!(&bytes[..2], &[0x1f, 0x8b]);
        }
    }
}
