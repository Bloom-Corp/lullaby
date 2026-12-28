//! The static files the router serves. `/assets/*` and `/fonts/*` carry their content hash in the file name, so they
//! are cached for a year as immutable, and a missing one is a 404 that is never cached. Other files revalidate. The
//! app's page keeps the `no-store` that `security_headers` gives every response without a `public` `Cache-Control`.
//! No file carries CORS headers; every other response keeps them. No database is needed.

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

    for path in [
        "/assets/app.0123abcd.js",
        "/fonts/face.0123abcd.woff2",
        "/favicon.svg",
    ] {
        let res = send(&app, from_origin(Method::GET, path, None)).await;
        assert_eq!(res.status, StatusCode::OK, "{path}");
        for name in [
            header::VARY,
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
