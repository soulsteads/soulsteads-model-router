use super::*;
use axum::http::HeaderName;
use std::net::IpAddr;

const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; base-uri 'none'; connect-src 'self'; form-action 'none'; frame-ancestors 'none'; img-src 'self'; object-src 'none'; script-src 'self'; style-src 'self'";
const DASHBOARD_HTML: &str = include_str!("../assets/dashboard.html");
const DASHBOARD_CSS: &str = include_str!("../assets/dashboard.css");
const DASHBOARD_JS: &str = include_str!("../assets/dashboard.js");
const DASHBOARD_LOGIN_HTML: &str = include_str!("../assets/dashboard-login.html");
const DASHBOARD_LOGIN_JS: &str = include_str!("../assets/dashboard-login.js");
// Uses the exact transparent glyph docs/assets/product-marks/model-router.png
// from soulsteads/soulsteads (glyph blob f5fa80ecd5da1717d31ed1ab3fdf3199b54921dc).
const PRODUCT_TILE: &[u8] = include_bytes!("../assets/favicon.png");
const FAVICON: &str = include_str!("../assets/favicon.svg");

fn asset(body: impl Into<Body>, content_type: &'static str) -> Response {
    let mut response = Response::new(body.into());
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response.headers_mut().insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    response
}

async fn page() -> Response {
    asset(DASHBOARD_HTML, "text/html; charset=utf-8")
}

pub(super) fn legacy_routes<S: Clone + Send + Sync + 'static>(
    bind: IpAddr,
    account_console_enabled: bool,
) -> Router<S> {
    if !bind.is_loopback() || account_console_enabled {
        return Router::new();
    }
    Router::new()
        .route("/dashboard", get(page))
        .route("/favicon.svg", get(favicon))
        .route("/favicon.png", get(product_tile))
        .route("/assets/dashboard.css", get(css))
        .route("/assets/dashboard.js", get(javascript))
}

pub(super) fn account_page(first_endpoint: bool) -> Response {
    let body = if first_endpoint {
        "<body data-operator-session data-first-endpoint"
    } else {
        "<body data-operator-session"
    };
    asset(
        DASHBOARD_HTML.replacen("<body", body, 1),
        "text/html; charset=utf-8",
    )
}

pub(super) fn login_page(needs_setup: bool) -> Response {
    let content = if needs_setup {
        DASHBOARD_LOGIN_HTML.replacen("<body", "<body data-first-run", 1)
    } else {
        DASHBOARD_LOGIN_HTML.to_owned()
    };
    asset(content, "text/html; charset=utf-8")
}

pub(super) async fn login_script() -> Response {
    asset(DASHBOARD_LOGIN_JS, "application/javascript; charset=utf-8")
}

pub(super) async fn css() -> Response {
    asset(DASHBOARD_CSS, "text/css; charset=utf-8")
}

pub(super) async fn javascript() -> Response {
    asset(DASHBOARD_JS, "application/javascript; charset=utf-8")
}

pub(super) async fn product_tile() -> Response {
    asset(PRODUCT_TILE, "image/png")
}

pub(super) async fn favicon() -> Response {
    asset(FAVICON, "image/svg+xml")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    #[tokio::test]
    async fn product_tile_serves_the_same_local_image_used_by_both_views() {
        for response in [account_page(false), account_page(true), login_page(true), login_page(false)] {
            let html = axum::body::to_bytes(response.into_body(), 128 * 1024)
                .await
                .unwrap();
            let html = std::str::from_utf8(&html).unwrap();
            assert!(html.contains(r#"rel="icon""#));
            assert!(html.contains(r#"href="/favicon.png""#));
            assert!(html.contains(r#"src="/favicon.png" width="32" height="32" alt="""#));
        }

        let router = legacy_routes::<()>(IpAddr::from([127, 0, 0, 1]), false);
        let response = router
            .oneshot(
                axum::http::Request::builder()
                    .uri("/favicon.png")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let bytes = axum::body::to_bytes(response.into_body(), 32 * 1024)
            .await
            .unwrap();
        assert_eq!(bytes.as_ref(), PRODUCT_TILE);
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[tokio::test]
    async fn legacy_dashboard_routes_require_a_loopback_inference_bind() {
        for (ip, managed, expected) in [
            ("127.0.0.1", false, StatusCode::OK),
            ("::1", false, StatusCode::OK),
            ("100.64.1.2", false, StatusCode::NOT_FOUND),
            ("127.0.0.1", true, StatusCode::NOT_FOUND),
            ("100.64.1.2", true, StatusCode::NOT_FOUND),
        ] {
            let router = legacy_routes::<()>(ip.parse().unwrap(), managed);
            for path in [
                "/dashboard",
                "/favicon.svg",
                "/favicon.png",
                "/assets/dashboard.css",
                "/assets/dashboard.js",
            ] {
                let request = axum::http::Request::builder()
                    .uri(path)
                    .body(Body::empty())
                    .unwrap();
                let response = router.clone().oneshot(request).await.unwrap();
                assert_eq!(response.status(), expected, "{ip} {managed} {path}");
            }
        }
    }
}
