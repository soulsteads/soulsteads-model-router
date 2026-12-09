use super::*;
use axum::http::HeaderName;
use std::net::IpAddr;

const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; base-uri 'none'; connect-src 'self'; form-action 'none'; frame-ancestors 'none'; img-src 'self'; object-src 'none'; script-src 'self'; style-src 'self'";
const DASHBOARD_HTML: &str = include_str!("../assets/dashboard.html");
const DASHBOARD_CSS: &str = include_str!("../assets/dashboard.css");
const DASHBOARD_JS: &str = include_str!("../assets/dashboard.js");
const DASHBOARD_LOGIN_HTML: &str = include_str!("../assets/dashboard-login.html");
const DASHBOARD_LOGIN_JS: &str = include_str!("../assets/dashboard-login.js");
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
        .route("/assets/dashboard.css", get(css))
        .route("/assets/dashboard.js", get(javascript))
}

pub(super) fn account_page() -> Response {
    asset(
        DASHBOARD_HTML.replacen("<body", "<body data-operator-session", 1),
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

pub(super) async fn favicon() -> Response {
    asset(FAVICON, "image/svg+xml")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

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
