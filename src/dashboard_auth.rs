//! Loopback-only operator UI. Sessions do not authorize the inference listener.
use super::{
    AppState, dashboard,
    dashboard_accounts::{Accounts, LoginError, digest, random_token},
    status,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::HashMap,
    env, io,
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, sync::Semaphore};

const COOKIE: &str = "soulsteads_router_dashboard";
const COOKIE_SCOPE: &str = "; Path=/dashboard; Secure; HttpOnly; SameSite=Strict";
const SESSION_TTL: Duration = Duration::from_secs(8 * 60 * 60);
const SESSION_LIMIT: usize = 32;
const ATTEMPT_INTERVAL: Duration = Duration::from_millis(400);

struct Console {
    app: Arc<AppState>,
    authority: String,
    origin: String,
    accounts: Mutex<Accounts>,
    needs_setup: AtomicBool,
    sessions: Mutex<HashMap<[u8; 32], Instant>>,
    auth_worker: Arc<Semaphore>,
    next_attempt: Mutex<Instant>,
}

type Shared = Arc<Console>;

impl Console {
    fn signed_in(&self, headers: &HeaderMap) -> bool {
        let Some(key) = cookie_digest(headers) else {
            return false;
        };
        self.sessions.lock().is_ok_and(|sessions| {
            sessions
                .get(&key)
                .is_some_and(|deadline| *deadline > Instant::now())
        })
    }

    fn new_session(&self, headers: &HeaderMap) -> Result<HeaderValue, ()> {
        let token = random_token().map_err(|_| ())?;
        let mut sessions = self.sessions.lock().map_err(|_| ())?;
        let now = Instant::now();
        let previous = cookie_digest(headers);
        sessions.retain(|key, deadline| Some(*key) != previous && *deadline > now);
        if sessions.len() >= SESSION_LIMIT {
            if let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, deadline)| *deadline)
                .map(|(key, _)| *key)
            {
                sessions.remove(&oldest);
            }
        }
        sessions.insert(digest(&token), now + SESSION_TTL);
        HeaderValue::from_str(&format!(
            "{COOKIE}={token}{COOKIE_SCOPE}; Max-Age={}",
            SESSION_TTL.as_secs()
        ))
        .map_err(|_| ())
    }
}

fn cookie_digest(headers: &HeaderMap) -> Option<[u8; 32]> {
    let mut value = None;
    for part in headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|h| h.to_str().ok())
        .flat_map(|h| h.split(';'))
    {
        if let Some((name, token)) = part.trim().split_once('=') {
            if name == COOKIE {
                if value.is_some()
                    || token.len() != 43
                    || !token
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
                {
                    return None;
                }
                value = Some(digest(token));
            }
        }
    }
    value
}

fn problem(status: StatusCode, message: &'static str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

fn unavailable() -> Response {
    problem(
        StatusCode::SERVICE_UNAVAILABLE,
        "Operator console is unavailable.",
    )
}

fn exact_header(headers: &HeaderMap, name: header::HeaderName, expected: &str) -> bool {
    let values = headers.get_all(name);
    let mut values = values.iter();
    values.next().is_some_and(|value| value == expected) && values.next().is_none()
}

async fn browser_boundary(State(console): State<Shared>, request: Request, next: Next) -> Response {
    let valid_host = exact_header(request.headers(), header::HOST, &console.authority)
        && request
            .uri()
            .authority()
            .is_none_or(|authority| authority.as_str() == console.authority);
    let write = request.method() != Method::GET && request.method() != Method::HEAD;
    let mut response = if !valid_host
        || (write && !exact_header(request.headers(), header::ORIGIN, &console.origin))
    {
        problem(
            StatusCode::FORBIDDEN,
            "Use the local operator console origin.",
        )
    } else {
        next.run(request).await
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn page(State(console): State<Shared>, headers: HeaderMap) -> Response {
    if console.signed_in(&headers) {
        return dashboard::account_page();
    }
    dashboard::login_page(console.needs_setup.load(Ordering::Acquire))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Login {
    username: String,
    password: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Setup {
    username: String,
    password: String,
    code: String,
}

async fn authenticate(
    console: Shared,
    headers: HeaderMap,
    username: String,
    password: String,
    code: Option<String>,
) -> Response {
    let limited = || {
        problem(
            StatusCode::TOO_MANY_REQUESTS,
            "Wait a moment and try again.",
        )
    };
    let Ok(permit) = console.auth_worker.clone().try_acquire_owned() else {
        return limited();
    };
    {
        let Ok(mut next) = console.next_attempt.lock() else {
            return unavailable();
        };
        let now = Instant::now();
        if *next > now {
            return limited();
        }
        *next = now + ATTEMPT_INTERVAL;
    }
    let worker = console.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let accounts = worker.accounts.lock().map_err(|_| LoginError::Internal)?;
        match code {
            Some(code) => {
                accounts.setup(&code, &username, &password)?;
                worker.needs_setup.store(false, Ordering::Release);
                Ok(())
            }
            None => accounts.login(&username, &password),
        }
    })
    .await;
    match result {
        Ok(Ok(())) => match console.new_session(&headers) {
            Ok(cookie) => (StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response(),
            Err(()) => unavailable(),
        },
        Ok(Err(LoginError::Invalid)) => problem(
            StatusCode::UNAUTHORIZED,
            "Check your sign-in or setup details and try again.",
        ),
        Ok(Err(LoginError::AlreadyConfigured)) => problem(
            StatusCode::CONFLICT,
            "Setup is complete. Reload the page to sign in.",
        ),
        _ => unavailable(),
    }
}

async fn login(
    State(console): State<Shared>,
    headers: HeaderMap,
    Json(login): Json<Login>,
) -> Response {
    authenticate(console, headers, login.username, login.password, None).await
}

async fn setup(
    State(console): State<Shared>,
    headers: HeaderMap,
    Json(setup): Json<Setup>,
) -> Response {
    authenticate(
        console,
        headers,
        setup.username,
        setup.password,
        Some(setup.code),
    )
    .await
}

async fn logout(State(console): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(key) = cookie_digest(&headers) {
        let Ok(mut sessions) = console.sessions.lock() else {
            return unavailable();
        };
        sessions.remove(&key);
    }
    let cookie = HeaderValue::from_str(&format!("{COOKIE}={COOKIE_SCOPE}; Max-Age=0"))
        .expect("fixed cookie format");
    (StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response()
}

async fn router_status(State(console): State<Shared>, headers: HeaderMap) -> Response {
    if !console.signed_in(&headers) {
        return problem(StatusCode::UNAUTHORIZED, "Sign in to view router status.");
    }
    Json(status::status_payload(&console.app.current())).into_response()
}

pub(super) struct Enabled {
    pub(super) listener: TcpListener,
    pub(super) router: Router,
}

pub(super) async fn from_env(
    app: Arc<AppState>,
) -> super::dashboard_accounts::Result<Option<Enabled>> {
    let port = env::var_os("SOULSTEADS_ROUTER_DASHBOARD_PORT");
    let dir = env::var_os("SOULSTEADS_ROUTER_DASHBOARD_STATE_DIR");
    let (port, dir) = match (port, dir) {
        (None, None) => return Ok(None),
        (Some(port), Some(dir)) => (port, PathBuf::from(dir)),
        _ => return Err(io::Error::other(
            "set both SOULSTEADS_ROUTER_DASHBOARD_PORT and SOULSTEADS_ROUTER_DASHBOARD_STATE_DIR",
        )
        .into()),
    };
    let port: u16 = port
        .to_str()
        .and_then(|port| port.parse().ok())
        .filter(|port| *port != 0)
        .ok_or_else(|| io::Error::other("dashboard port must be between 1 and 65535"))?;
    if !dir.is_absolute()
        || dir.file_name().is_none()
        || dir
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(
            io::Error::other("dashboard state requires a dedicated absolute directory").into(),
        );
    }
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let listener = TcpListener::bind(address).await?;
    let accounts = Accounts::open(&dir)?;
    let needs_setup = AtomicBool::new(accounts.needs_setup()?);
    let authority = address.to_string();
    let console = Arc::new(Console {
        app,
        origin: format!("http://{authority}"),
        authority,
        accounts: Mutex::new(accounts),
        needs_setup,
        sessions: Mutex::new(HashMap::new()),
        auth_worker: Arc::new(Semaphore::new(1)),
        next_attempt: Mutex::new(Instant::now()),
    });
    let router = Router::new()
        .route("/", get(|| async { Redirect::to("/dashboard") }))
        .route("/dashboard", get(page))
        .route("/dashboard/setup", post(setup))
        .route("/dashboard/login", post(login))
        .route("/dashboard/logout", post(logout))
        .route("/dashboard/status", get(router_status))
        .route("/favicon.svg", get(dashboard::favicon))
        .route("/assets/dashboard.css", get(dashboard::css))
        .route("/assets/dashboard.js", get(dashboard::javascript))
        .route("/assets/dashboard-login.js", get(dashboard::login_script))
        .layer(DefaultBodyLimit::max(4096))
        .layer(middleware::from_fn_with_state(
            console.clone(),
            browser_boundary,
        ))
        .with_state(console);
    Ok(Some(Enabled { listener, router }))
}
