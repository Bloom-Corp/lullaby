//! The static files the router serves. `/assets/*` and `/fonts/*` carry their content hash in the file name, so they
//! are cached for a year as immutable, and a missing one is a 404 that is never cached. Other files revalidate. The
//! app's page keeps the `no-store` that `security_headers` gives every response without a `public` `Cache-Control`.
//! No file carries CORS headers; every other response keeps them. Scripts and styles of `/assets/*` are sent from
//! their `.br` or `.gz` sibling when the request accepts it. No database is needed.

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};

use crate::test_support::{request, send, test_state, test_state_with};

/// A throwaway static directory: an `index.html`, one font, one script, two un-hashed files. Removed when dropped.
struct StaticDir(std::path::PathBuf);

impl StaticDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("lullaby-static-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("fonts")).unwrap();
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("index.html"), "<!doctype html><title>x</title>").unwrap();
        std::fs::write(dir.join("fonts/face.0123abcd.woff2"), b"wOF2").unwrap();
        std::fs::write(dir.join("assets/app.0123abcd.js"), "export {}").unwrap();
        std::fs::write(dir.join("favicon.svg"), "<svg/>").unwrap();
        std::fs::write(dir.join("docs.html"), "<!doctype html><title>d</title>").unwrap();
        Self(dir)
    }
}

impl Drop for StaticDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn header_of(res: &crate::test_support::TestResponse, name: header::HeaderName) -> String {
    res.headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

const IMMUTABLE: &str = "public, max-age=31536000, immutable";

/// A request as a browser sends it for a `crossorigin` subresource: with an `Origin`, and optionally a validator.
fn from_origin(method: Method, path: &str, modified_since: Option<&str>) -> Request<Body> {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::ORIGIN, "http://localhost:3900");
    if let Some(date) = modified_since {
        req = req.header(header::IF_MODIFIED_SINCE, date);
    }
    req.body(Body::empty()).unwrap()
}

#[tokio::test]
async fn hashed_files_are_immutable_and_other_files_revalidate() {
    let dir = StaticDir::new();
    let app = crate::routes::build_app(test_state().await, &dir.0).await;

    for (path, cache) in [
        ("/assets/app.0123abcd.js", IMMUTABLE),
        ("/fonts/face.0123abcd.woff2", IMMUTABLE),
        ("/favicon.svg", "public, no-cache"),
    ] {
        let res = send(&app, from_origin(Method::GET, path, None)).await;
        assert_eq!(res.status, StatusCode::OK, "{path}");
        assert_eq!(header_of(&res, header::CACHE_CONTROL), cache, "{path}");
        assert_eq!(header_of(&res, header::PRAGMA), "", "{path}");
        // The other security headers are still there.
        assert_eq!(header_of(&res, header::X_CONTENT_TYPE_OPTIONS), "nosniff");

        // A revalidation is answered 304 with the same caching rule.
        let date = header_of(&res, header::LAST_MODIFIED);
        let again = send(&app, from_origin(Method::GET, path, Some(&date))).await;
        assert_eq!(again.status, StatusCode::NOT_MODIFIED, "{path}");
        assert_eq!(header_of(&again, header::CACHE_CONTROL), cache, "{path}");
    }

    // A missing hashed file (a page from before a deploy asks for one) is a 404, not the app's page, and is not
    // cached: the next release, or another replica, may have it.
    for path in [
        "/assets/gone.9999ffff.js",
        "/assets/",
        "/fonts/nope.woff2",
        "/fonts/",
    ] {
        let res = request(&app, Method::GET, path).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{path}");
        assert!(
            header_of(&res, header::CACHE_CONTROL).contains("no-store"),
            "{path}: {:?}",
            res.headers
        );
    }

    // The app's page, and any HTML file, is never stored.
    for path in [
        "/universal-login",
        "/index.html",
        "/docs.html",
        "/favicon.ico",
    ] {
        let res = request(&app, Method::GET, path).await;
        assert_eq!(res.status, StatusCode::OK, "{path}");
        assert!(
            header_of(&res, header::CACHE_CONTROL).contains("no-store"),
            "{path}: {:?}",
            res.headers
        );
    }
}

/// `Vary: origin` makes WebKit download a cached font again, so files carry no CORS headers. Everything else answers
/// cross-origin requests as before.
#[tokio::test]
async fn files_carry_no_cors_headers_and_the_api_keeps_them() {
    let dir = StaticDir::new();
    // An allow list that names the origin: other tests register clients with origins of their own, and those are
    // added to it.
    let state = test_state_with(|c| {
        c.cors.allowed_origins = vec!["http://localhost:3900".to_string()];
    })
    .await;
    let app = crate::routes::build_app(state, &dir.0).await;

    // A script or style varies on the encoding it may be sent in, and on nothing else.
    for (path, vary) in [
        ("/assets/app.0123abcd.js", "accept-encoding"),
        ("/fonts/face.0123abcd.woff2", ""),
        ("/favicon.svg", ""),
    ] {
        let res = send(&app, from_origin(Method::GET, path, None)).await;
        assert_eq!(res.status, StatusCode::OK, "{path}");
        assert_eq!(header_of(&res, header::VARY), vary, "{path}");
        for name in [
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
        ] {
            assert!(
                !res.headers.contains_key(&name),
                "{path}: {:?}",
                res.headers
            );
        }
    }

    for path in ["/health", "/universal-login"] {
        let res = send(&app, from_origin(Method::GET, path, None)).await;
        assert!(
            res.headers
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN),
            "{path}: {:?}",
            res.headers
        );
        let vary = res
            .headers
            .get_all(header::VARY)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect::<Vec<_>>()
            .join(", ");
        assert!(vary.contains("origin"), "{path}: {vary}");
    }

    // A preflight is answered by the CORS layer, whatever the path.
    let preflight = Request::builder()
        .method(Method::OPTIONS)
        .uri("/token")
        .header(header::ORIGIN, "http://localhost:3900")
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
        .body(Body::empty())
        .unwrap();
    let res = send(&app, preflight).await;
    assert!(res.status.is_success(), "{}", res.status);
    assert!(res
        .headers
        .contains_key(header::ACCESS_CONTROL_ALLOW_METHODS));
}

/// Sends `method path` with the given `Accept-Encoding` and `Range`.
async fn encoded(
    app: &axum::Router,
    method: Method,
    path: &str,
    accept: &str,
    range: Option<&str>,
) -> crate::test_support::TestResponse {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::ACCEPT_ENCODING, accept);
    if let Some(range) = range {
        req = req.header(header::RANGE, range);
    }
    send(app, req.body(Body::empty()).unwrap()).await
}

/// The web build writes `.br` and `.gz` siblings beside the scripts and styles of `/assets/`. They are stand-ins
/// here (the server never reads inside them), so no web build is needed.
#[tokio::test]
async fn assets_are_sent_precompressed_and_nothing_else_is() {
    let dir = StaticDir::new();
    for (file, body) in [
        ("assets/app.0123abcd.js.br", "BROTLI"),
        ("assets/app.0123abcd.js.gz", "GZIPPED-BYTES"),
        ("assets/plain.0123abcd.css", "a{}"),
        ("assets/face.0123abcd.woff2", "wOF2"),
        // Never used: these names carry no content hash, so a sibling could be stale.
        ("assets/face.0123abcd.woff2.br", "STALE"),
        ("favicon.svg.br", "STALE"),
        ("index.html.br", "STALE"),
        ("docs.html.br", "STALE"),
    ] {
        std::fs::write(dir.0.join(file), body).unwrap();
    }
    let app = crate::routes::build_app(test_state().await, &dir.0).await;
    let js = "/assets/app.0123abcd.js";

    for (accept, coding, body) in [
        ("gzip, deflate, br, zstd", "br", "BROTLI"),
        ("gzip, deflate", "gzip", "GZIPPED-BYTES"),
        ("br;q=0, gzip", "gzip", "GZIPPED-BYTES"),
        ("identity", "", "export {}"),
        ("", "", "export {}"),
    ] {
        for method in [Method::GET, Method::HEAD] {
            let res = encoded(&app, method.clone(), js, accept, None).await;
            assert_eq!(res.status, StatusCode::OK, "{accept}");
            assert_eq!(
                header_of(&res, header::CONTENT_ENCODING),
                coding,
                "{accept}"
            );
            assert_eq!(header_of(&res, header::VARY), "accept-encoding", "{accept}");
            assert_eq!(
                header_of(&res, header::CONTENT_LENGTH),
                body.len().to_string(),
                "{method} {accept}"
            );
            assert!(header_of(&res, header::CONTENT_TYPE).contains("javascript"));
            assert_eq!(header_of(&res, header::CACHE_CONTROL), IMMUTABLE);
            if method == Method::GET {
                assert_eq!(res.body, body.as_bytes(), "{accept}");
            }
        }
    }

    // A range counts the bytes of the representation the request selects.
    let part = encoded(&app, Method::GET, js, "br", Some("bytes=1-3")).await;
    assert_eq!(part.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(header_of(&part, header::CONTENT_ENCODING), "br");
    assert_eq!(header_of(&part, header::CONTENT_RANGE), "bytes 1-3/6");
    assert_eq!(header_of(&part, header::VARY), "accept-encoding");
    assert_eq!(part.body, b"ROT");
    let past = encoded(&app, Method::GET, js, "br", Some("bytes=600-700")).await;
    assert_eq!(past.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(header_of(&past, header::CONTENT_ENCODING), "");

    // A file the build wrote no sibling for is sent as it is.
    let plain = encoded(
        &app,
        Method::GET,
        "/assets/plain.0123abcd.css",
        "br, gzip",
        None,
    )
    .await;
    assert_eq!(plain.status, StatusCode::OK);
    assert_eq!(plain.body, b"a{}");
    assert_eq!(header_of(&plain, header::CONTENT_ENCODING), "");
    assert_eq!(header_of(&plain, header::VARY), "accept-encoding");

    // A missing asset stays a 404, and fonts, un-hashed files and HTML are never negotiated.
    let gone = encoded(&app, Method::GET, "/assets/gone.9999ffff.js", "br", None).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    assert_eq!(header_of(&gone, header::CONTENT_ENCODING), "");
    for path in [
        "/assets/face.0123abcd.woff2",
        "/favicon.svg",
        "/docs.html",
        "/index.html",
        "/universal-login",
    ] {
        let res = encoded(&app, Method::GET, path, "br, gzip", None).await;
        assert_eq!(res.status, StatusCode::OK, "{path}");
        assert_eq!(header_of(&res, header::CONTENT_ENCODING), "", "{path}");
        assert_ne!(res.body, b"STALE", "{path}");
        assert!(!header_of(&res, header::VARY).contains("accept-encoding"));
    }
}
