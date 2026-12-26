//! Loopback-only operator UI. Sessions do not authorize the inference listener.
use super::{
    AppState, config, dashboard,
    dashboard_accounts::{Accounts, LoginError, digest, random_token},
    status,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Request, State},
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

#[path = "dashboard_reload.rs"]
mod reload;

struct Console {
    routing_review: Option<Mutex<Option<reload::Review>>>,
    first_endpoint: bool,
    manager_origin: Option<String>,
    launches: Mutex<HashMap<[u8; 32], Instant>>,
    mode: AuthMode,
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
    let request_origin = match (request.method(), request.uri().path()) {
        (&Method::POST, "/dashboard/login/manager/issue") => false,
        (&Method::POST, "/dashboard/login/manager/redeem") => console
            .manager_origin
            .as_ref()
            .is_some_and(|origin| exact_header(request.headers(), header::ORIGIN, origin)),
        _ => !write || exact_header(request.headers(), header::ORIGIN, &console.origin),
    };
    let mut response = if !valid_host || !request_origin {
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
        return dashboard::account_page(console.first_endpoint);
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
    if !console.mode.password() {
        return problem(
            StatusCode::FORBIDDEN,
            "Password authentication is disabled.",
        );
    }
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
    let signed_in = console.signed_in(&headers);
    if !signed_in && !status_key_valid(&console, &headers) {
        return problem(StatusCode::UNAUTHORIZED, "Sign in to view router status.");
    }
    let runtime = console.app.current();
    let mut payload = status::http_status_payload(&runtime);
    if signed_in {
        if console.routing_review.is_some() {
            payload["routing_reload_enabled"] = json!(true);
        }
        let config = &runtime.policy.config;
        let targets: std::collections::BTreeMap<_, _> = config
            .aliases
            .keys()
            .chain(config.codex.alias.iter())
            .chain(config.copilot.models.iter().map(|model| &model.alias))
            .filter(|alias| config::concrete_routing_target(config, alias))
            .map(|alias| (alias, crate::routing_plan::kind_of(config, alias)))
            .collect();
        payload["routing_authoring"] = json!({"targets": targets});
    }
    Json(payload).into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum DraftIntent {
    Create,
    Replace,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoutingDraft {
    intent: DraftIntent,
    alias: String,
    policy: config::RoutingPolicy,
}

async fn validate_routing_draft(State(console): State<Shared>, request: Request) -> Response {
    if !console.signed_in(request.headers()) {
        return problem(
            StatusCode::UNAUTHORIZED,
            "Sign in to validate routing drafts.",
        );
    }
    let Json(draft) = match Json::<RoutingDraft>::from_request(request, &console).await {
        Ok(draft) => draft,
        Err(error) if error.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return problem(StatusCode::PAYLOAD_TOO_LARGE, "Draft exceeds 256 KiB.");
        }
        Err(_) => {
            return problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Draft has an invalid field, value, or user-text regex.",
            );
        }
    };
    let runtime = console.app.current();
    let exists = runtime
        .policy
        .config
        .routing_policies
        .contains_key(&draft.alias);
    match (draft.intent, exists) {
        (DraftIntent::Create, true) => {
            return problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "This virtual alias already exists. Start a replacement draft to replace it.",
            );
        }
        (DraftIntent::Replace, false) => {
            return problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "This virtual alias no longer exists. Start a new routing policy draft to create it.",
            );
        }
        _ => {}
    }
    match config::validate_routing_draft(&runtime.policy.config, &draft.alias, &draft.policy) {
        Ok(()) => {
            Json(json!({"valid": true, "policy_sha256": runtime.policy_digest})).into_response()
        }
        Err(message) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": message})),
        )
            .into_response(),
    }
}

pub(super) struct Enabled {
    pub(super) listener: TcpListener,
    router: Router,
    launch: Option<(tokio::net::UnixListener, Router)>,
}

impl Enabled {
    pub(super) async fn serve<F>(self, shutdown: impl Fn() -> F) -> io::Result<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let browser = axum::serve(self.listener, self.router).with_graceful_shutdown(shutdown());
        if let Some((socket, issuer)) = self.launch {
            let issuer = axum::serve(
                socket,
                issuer.into_make_service_with_connect_info::<LaunchPeer>(),
            )
            .with_graceful_shutdown(shutdown());
            tokio::try_join!(browser, issuer)?;
        } else {
            browser.await?;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct LaunchPeer(bool);

impl
    axum::extract::connect_info::Connected<
        axum::serve::IncomingStream<'_, tokio::net::UnixListener>,
    > for LaunchPeer
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, tokio::net::UnixListener>) -> Self {
        // SAFETY: geteuid takes no arguments.
        let uid = unsafe { libc::geteuid() };
        Self(stream.io().peer_cred().is_ok_and(|peer| peer.uid() == uid))
    }
}

fn launch_directory(dir: &std::path::Path) -> io::Result<()> {
    use std::{fs, os::unix::fs::MetadataExt};
    // SAFETY: geteuid takes no arguments.
    let uid = unsafe { libc::geteuid() };
    for ancestor in dir
        .ancestors()
        .skip(1)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        let meta = fs::symlink_metadata(ancestor)?;
        // A root-owned sticky directory (such as /tmp) also protects the
        // next entry once that entry's trusted owner has been checked.
        let protected = meta.mode() & 0o022 == 0 || (meta.uid() == 0 && meta.mode() & 0o1000 != 0);
        if !meta.is_dir() || (meta.uid() != 0 && meta.uid() != uid) || !protected {
            return Err(io::Error::other(
                "Manager launch requires trusted, non-writable ancestors",
            ));
        }
    }
    Ok(())
}

fn setup_session(console: &Console, headers: &HeaderMap) -> Option<[u8; 32]> {
    (!headers.contains_key(header::AUTHORIZATION) && console.signed_in(headers))
        .then(|| cookie_digest(headers))
        .flatten()
}

async fn first_endpoint_status(State(console): State<Shared>, headers: HeaderMap) -> Response {
    if !console.first_endpoint {
        return problem(StatusCode::NOT_FOUND, "Endpoint setup is disabled.");
    }
    if setup_session(&console, &headers).is_none() {
        return problem(StatusCode::UNAUTHORIZED, "Sign in to set up an endpoint.");
    }
    let path = console.app.path.clone();
    let runtime = console.app.current();
    match tokio::task::spawn_blocking(move || {
        crate::first_endpoint::setup_status(&path, &runtime.policy)
    })
    .await
    {
        Ok(Ok((endpoints, pending_restart))) => Json(
            json!({"can_save": true, "endpoints": endpoints, "pending_restart": pending_restart}),
        )
        .into_response(),
        _ => Json(json!({"can_save": false, "endpoints": []})).into_response(),
    }
}

async fn save_first_endpoint(
    State(console): State<Shared>,
    headers: HeaderMap,
    Json(endpoint): Json<crate::first_endpoint::FirstEndpoint>,
) -> Response {
    if !console.first_endpoint {
        return problem(StatusCode::NOT_FOUND, "Endpoint setup is disabled.");
    }
    let Some(session) = setup_session(&console, &headers) else {
        return problem(StatusCode::UNAUTHORIZED, "Sign in to set up an endpoint.");
    };
    if crate::first_endpoint::validate_for_save(&endpoint).is_err() {
        return invalid_endpoint_fields();
    }
    let openai = endpoint.provider == "openai";
    let api_key = discovery_key(openai, endpoint.api_key.as_deref());
    let client = match discovery_client(Duration::from_secs(if openai { 10 } else { 5 })) {
        Ok(client) => client,
        Err(_) => return unavailable(),
    };
    // Discovery is advisory. Recheck the selected model before any write.
    let ready = if openai {
        api_key.is_some()
    } else {
        local_endpoint_ready(&client, &endpoint.base_url).await
    };
    if !ready
        || !endpoint_models(&client, &endpoint.base_url, api_key)
            .await
            .is_some_and(|models| {
                models
                    .iter()
                    .any(|model| model["id"].as_str() == Some(endpoint.model.as_str()))
            })
    {
        return problem(
            StatusCode::BAD_REQUEST,
            if openai {
                "OpenAI key or model could not be verified. Check live models first."
            } else {
                "The local server is not ready or no longer advertises the selected model. Check live models again."
            },
        );
    }
    let saved = tokio::task::spawn_blocking(move || {
        // Keep session revocation and file publication ordered.
        let sessions = console
            .sessions
            .lock()
            .map_err(|_| io::Error::other("session state unavailable"))?;
        if !sessions
            .get(&session)
            .is_some_and(|deadline| *deadline > Instant::now())
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Expired session",
            ));
        }
        crate::first_endpoint::save(&console.app.path, &endpoint)
    })
    .await;
    match saved {
        Ok(Ok(())) => StatusCode::CREATED.into_response(),
        Ok(Err(error)) if error.kind() == io::ErrorKind::AlreadyExists => problem(
            StatusCode::CONFLICT,
            "The configuration changed or that alias already exists. Review config.yaml before restarting.",
        ),
        Ok(Err(error)) if error.kind() == io::ErrorKind::PermissionDenied => {
            problem(StatusCode::UNAUTHORIZED, "Sign in to set up an endpoint.")
        }
        Ok(Err(error)) if error.kind() == io::ErrorKind::InvalidData => invalid_endpoint_fields(),
        _ => unavailable(),
    }
}

fn invalid_endpoint_fields() -> Response {
    problem(
        StatusCode::BAD_REQUEST,
        "Check the endpoint fields. A model alias starts with a lowercase letter or digit and can contain up to 58 lowercase letters, digits, hyphens, or underscores.",
    )
}

fn discovery_client(timeout: Duration) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
}

async fn local_endpoint_ready(client: &reqwest::Client, base_url: &str) -> bool {
    let origin = base_url.trim_end_matches("/v1");
    matches!(client.get(format!("{origin}/health")).send().await,
        Ok(response) if response.status().is_success())
}

async fn endpoint_models(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
) -> Option<Vec<serde_json::Value>> {
    let mut request = client.get(format!("{base_url}/models"));
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    let response = request.send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let value = response.json::<serde_json::Value>().await.ok()?;
    value.get("data")?.as_array()?;
    Some(crate::first_endpoint::models_from_json(&value))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiscoverEndpoint {
    base_url: String,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    probe: bool,
}

async fn discover_endpoint(
    State(console): State<Shared>,
    headers: HeaderMap,
    Json(input): Json<DiscoverEndpoint>,
) -> Response {
    if !console.first_endpoint {
        return problem(StatusCode::NOT_FOUND, "Endpoint setup is disabled.");
    }
    if setup_session(&console, &headers).is_none() {
        return problem(StatusCode::UNAUTHORIZED, "Sign in to set up an endpoint.");
    }
    let openai = input.provider.as_deref() == Some("openai");
    if openai {
        if input.base_url != crate::first_endpoint::OPENAI_BASE_URL
            || input
                .api_key
                .as_deref()
                .is_none_or(|key| !key.starts_with("sk-") || key.len() < 20)
        {
            return problem(
                StatusCode::BAD_REQUEST,
                "Enter an OpenAI API key to check live models.",
            );
        }
    } else if crate::first_endpoint::validate_url(&input.base_url).is_err() {
        return problem(
            StatusCode::BAD_REQUEST,
            "Use a numeric loopback or Tailnet HTTP URL with an explicit port ending in /v1.",
        );
    }
    let client = match discovery_client(Duration::from_secs(5)) {
        Ok(client) => client,
        Err(_) => return unavailable(),
    };
    if !openai && !local_endpoint_ready(&client, &input.base_url).await {
        // A model catalog alone is not evidence that this chat endpoint can
        // serve. Do not offer those models or send it capability requests.
        return Json(json!({"healthy": false, "live": false, "models": [], "capabilities": null}))
            .into_response();
    }
    let api_key = discovery_key(openai, input.api_key.as_deref());
    let listing = endpoint_models(&client, &input.base_url, api_key).await;
    let healthy = listing.is_some();
    let models = listing
        .map(|models| {
            if openai {
                models
                    .into_iter()
                    .filter(|model| {
                        let id = model["id"].as_str().unwrap_or_default();
                        (id.starts_with("gpt-")
                            || id.starts_with("chatgpt-")
                            || ["o1", "o3", "o4"].iter().any(|prefix| {
                                id == *prefix || id.starts_with(&format!("{prefix}-"))
                            }))
                            && ![
                                "embedding",
                                "whisper",
                                "tts",
                                "dall-e",
                                "image",
                                "audio",
                                "realtime",
                                "transcribe",
                                "moderation",
                            ]
                            .iter()
                            .any(|part| id.contains(part))
                    })
                    .collect()
            } else {
                models
            }
        })
        .unwrap_or_default();
    let capabilities = if input.probe {
        let model = input.model.clone().or_else(|| {
            models
                .first()
                .and_then(|m| m.get("id"))
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        });
        match model {
            Some(model)
                if models
                    .iter()
                    .any(|m| m.get("id").and_then(|v| v.as_str()) == Some(model.as_str())) =>
            {
                // Probes run real completions that can run past the short discovery timeout.
                match discovery_client(Duration::from_secs(30)) {
                    Ok(probe_client) => Some(
                        probe_capabilities(&probe_client, &input.base_url, &model, api_key).await,
                    ),
                    Err(_) => return unavailable(),
                }
            }
            _ => None,
        }
    } else {
        None
    };
    Json(json!({"healthy": healthy, "live": healthy && !models.is_empty(), "models": models, "capabilities": capabilities})).into_response()
}

/// The key belongs to OpenAI. A local URL is operator-supplied, so it never
/// receives one, even if the request carries a key.
fn discovery_key(openai: bool, key: Option<&str>) -> Option<&str> {
    key.filter(|_| openai)
}

/// Result of one capability test request.
enum Reply {
    /// The endpoint answered with a body.
    Body(serde_json::Value),
    /// The endpoint refused the feature request: the feature is unsupported.
    Refused,
    /// Auth failure, timeout, transport error, rate limit or server error: nothing learned.
    Unknown,
}

/// A successful probe needs actual Chat SSE, not a body containing "data:".
async fn complete_probe_stream(mut response: reqwest::Response) -> Option<bool> {
    if !response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("text/event-stream"))
    {
        return None;
    }
    let mut decoder = crate::sse::SseDecoder::default();
    let mut total = 0usize;
    let (mut text, mut stopped) = (false, false);
    while let Some(chunk) = response.chunk().await.ok()? {
        total += chunk.len();
        if total > 256 * 1024 {
            return None;
        }
        let mut bytes = chunk.as_ref();
        while let Some(event) = decoder.next_event(&mut bytes).ok()? {
            if event.event.as_deref() == Some("error") {
                return None;
            }
            let Some(data) = event.data else { continue };
            if data == b"[DONE]" {
                return (text && stopped).then_some(true);
            }
            let value: serde_json::Value = serde_json::from_slice(&data).ok()?;
            if value.get("error").is_some_and(|error| !error.is_null()) {
                return None;
            }
            for choice in value.get("choices")?.as_array()? {
                if stopped || choice["index"].as_u64() != Some(0) {
                    return None;
                }
                let delta = choice.get("delta")?.as_object()?;
                text |= delta
                    .get("content")
                    .and_then(|v| v.as_str())
                    .is_some_and(|v| !v.trim().is_empty());
                match choice.get("finish_reason").filter(|v| !v.is_null()) {
                    None => {}
                    Some(reason) if reason == "stop" => stopped = true,
                    Some(_) => return None,
                }
            }
        }
    }
    None
}

/// Probes a model with four small requests and reports each capability as
/// `true`, `false`, or `null` when the test could not decide (auth failure,
/// timeout, rate limit, or a reasoning model that spent its token budget).
async fn probe_capabilities(
    client: &reqwest::Client,
    base_url: &str,
    model: &str,
    api_key: Option<&str>,
) -> serde_json::Value {
    async fn send(
        request: reqwest::RequestBuilder,
        api_key: Option<&str>,
    ) -> Option<reqwest::Response> {
        let request = match api_key {
            Some(key) => request.bearer_auth(key),
            None => request,
        };
        request.send().await.ok()
    }
    fn classify(status: reqwest::StatusCode) -> Option<Reply> {
        if status.is_success() {
            None
        } else if status.is_client_error()
            && !matches!(
                status,
                StatusCode::UNAUTHORIZED
                    | StatusCode::FORBIDDEN
                    | StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::REQUEST_TIMEOUT
            )
        {
            Some(Reply::Refused)
        } else {
            Some(Reply::Unknown)
        }
    }
    async fn post(
        client: &reqwest::Client,
        url: &str,
        body: serde_json::Value,
        api_key: Option<&str>,
    ) -> Reply {
        let Some(response) = send(client.post(url).json(&body), api_key).await else {
            return Reply::Unknown;
        };
        if let Some(reply) = classify(response.status()) {
            return reply;
        }
        response
            .json::<serde_json::Value>()
            .await
            .map_or(Reply::Unknown, Reply::Body)
    }
    // Reasoning models spend completion tokens thinking before they answer.
    let reasoning = ["o1", "o3", "o4", "gpt-5"]
        .iter()
        .any(|prefix| model == *prefix || model.starts_with(&format!("{prefix}-")));
    let budget = |base: u32| if reasoning { base.max(2048) } else { base };
    // Local models can emit reasoning before their short answer without a
    // reasoning-specific model name. Leave room without raising billed probes.
    let text_budget = budget(if api_key.is_none() { 96 } else { 16 });
    let truncated = |v: &serde_json::Value| {
        v.pointer("/choices/0/finish_reason")
            .and_then(|r| r.as_str())
            == Some("length")
    };
    // true/false when decided, null when the test could not tell.
    let verdict =
        |reply: &Reply, check: &dyn Fn(&serde_json::Value) -> bool| -> serde_json::Value {
            match reply {
                Reply::Body(v) if truncated(v) => serde_json::Value::Null,
                Reply::Body(v) if check(v) => json!(true),
                Reply::Body(_) | Reply::Refused => json!(false),
                Reply::Unknown => serde_json::Value::Null,
            }
        };
    let url = format!("{base_url}/chat/completions");
    let started = Instant::now();
    let text_request = post(
        client,
        &url,
        json!({"model":model,"messages":[{"role":"user","content":"Reply with OK"}],"max_completion_tokens":text_budget}),
        api_key,
    );
    let tools_request = post(
        client,
        &url,
        json!({"model":model,"messages":[{"role":"user","content":"Call ping"}],"max_completion_tokens":budget(128),
        "tools":[{"type":"function","function":{"name":"ping","description":"Ping","parameters":{"type":"object","properties":{}}}}],
        "tool_choice":"required"}),
        api_key,
    );
    let structured_request = post(
        client,
        &url,
        json!({"model":model,"messages":[{"role":"user","content":"Return {\"ok\":true}"}],"max_completion_tokens":budget(64),
        "response_format":{"type":"json_schema","json_schema":{"name":"ok","strict":true,"schema":{"type":"object","properties":{"ok":{"type":"boolean"}},"required":["ok"],"additionalProperties":false}}}}),
        api_key,
    );
    let stream_request = async {
        let body = json!({"model":model,"messages":[{"role":"user","content":"Reply with OK"}],"max_completion_tokens":text_budget,"stream":true});
        let Some(response) = send(client.post(&url).json(&body), api_key).await else {
            return json!(null);
        };
        if let Some(reply) = classify(response.status()) {
            return if matches!(reply, Reply::Refused) {
                json!(false)
            } else {
                json!(null)
            };
        }
        json!(complete_probe_stream(response).await)
    };
    // Independent requests run together, bounding the click to one timeout.
    let (text, tools, structured, streaming) = tokio::join!(
        text_request,
        tools_request,
        structured_request,
        stream_request
    );
    let text_ok = verdict(&text, &|v| {
        v.pointer("/choices/0/message/content")
            .and_then(|content| content.as_str())
            .is_some_and(|content| content.trim().eq_ignore_ascii_case("OK"))
    });
    let tools_ok = verdict(&tools, &|v| {
        v.pointer("/choices/0/message/tool_calls")
            .and_then(|c| c.as_array())
            .is_some_and(|calls| {
                matches!(calls.as_slice(), [call]
                if call["type"] == "function"
                && call["id"].as_str().is_some_and(|id| !id.is_empty() && id.len() <= 128)
                && call["function"]["name"] == "ping"
                && call["function"]["arguments"].as_str()
                    .and_then(|args| serde_json::from_str::<serde_json::Value>(args).ok())
                    .is_some_and(|args| args == json!({})))
            })
    });
    let structured_ok = verdict(&structured, &|v| {
        v.pointer("/choices/0/message/content")
            .and_then(|c| c.as_str())
            .and_then(|c| serde_json::from_str::<serde_json::Value>(c).ok())
            .is_some_and(|c| c == json!({"ok": true}))
    });
    json!({"model":model,"text":text_ok,"tools":tools_ok,"structured_output":structured_ok,"streaming":streaming,
        "latency_ms":started.elapsed().as_millis() as u64})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveEndpoint {
    alias: String,
}

async fn remove_endpoint(
    State(console): State<Shared>,
    headers: HeaderMap,
    Json(input): Json<RemoveEndpoint>,
) -> Response {
    if !console.first_endpoint {
        return problem(StatusCode::NOT_FOUND, "Endpoint setup is disabled.");
    }
    let Some(session) = setup_session(&console, &headers) else {
        return problem(StatusCode::UNAUTHORIZED, "Sign in to set up an endpoint.");
    };
    let removed = tokio::task::spawn_blocking(move || {
        let sessions = console
            .sessions
            .lock()
            .map_err(|_| io::Error::other("session state unavailable"))?;
        if !sessions
            .get(&session)
            .is_some_and(|deadline| *deadline > Instant::now())
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Expired session",
            ));
        }
        crate::first_endpoint::remove(&console.app.path, &input.alias)
    })
    .await;
    match removed {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(error)) if error.kind() == io::ErrorKind::AlreadyExists => problem(
            StatusCode::CONFLICT,
            "That endpoint is no longer in the managed setup config.",
        ),
        Ok(Err(error)) if error.kind() == io::ErrorKind::PermissionDenied => {
            problem(StatusCode::UNAUTHORIZED, "Sign in to set up an endpoint.")
        }
        _ => unavailable(),
    }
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
    let (authority, origin) = console_origin(port)?;
    let mode = match env::var("SOULSTEADS_ROUTER_DASHBOARD_AUTH").as_deref() {
        Ok("key") => AuthMode::Key,
        Ok("password") => AuthMode::Password,
        Ok("both") | Err(env::VarError::NotPresent) => AuthMode::Both,
        _ => {
            return Err(
                io::Error::other("dashboard auth mode must be key, password or both").into(),
            );
        }
    };
    let manager_origin = match env::var("SOULSTEADS_ROUTER_DASHBOARD_MANAGER_ORIGIN") {
        Ok(value) if mode.key() && loopback_origin(&origin) && loopback_origin(&value)
            && value != origin => Some(value),
        Err(env::VarError::NotPresent) => None,
        _ => return Err(io::Error::other("Manager launch requires key login and a different canonical http://127.0.0.1:PORT console origin").into()),
    };
    let routing_review = match env::var("SOULSTEADS_ROUTER_DASHBOARD_ROUTING_RELOAD").as_deref() {
        Ok("1") => Some(Mutex::new(None)),
        Ok("0") | Err(env::VarError::NotPresent) => None,
        _ => return Err(io::Error::other("set dashboard routing reload to 0 or 1").into()),
    };
    let first_endpoint = env::var("SOULSTEADS_ROUTER_FIRST_ENDPOINT").as_deref() == Ok("1")
        && loopback_origin(&origin)
        && manager_origin.is_none()
        && routing_review.is_none()
        && crate::first_endpoint::available(&app.path).unwrap_or(false);
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let listener = TcpListener::bind(address).await?;
    if manager_origin.is_some() {
        launch_directory(&dir)?;
    }
    let accounts = Accounts::open(&dir)?;
    let needs_setup = AtomicBool::new(accounts.needs_setup()?);
    let console = Arc::new(Console {
        routing_review,
        first_endpoint,
        manager_origin,
        launches: Mutex::new(HashMap::new()),
        app,
        origin,
        mode,
        authority,
        accounts: Mutex::new(accounts),
        needs_setup,
        sessions: Mutex::new(HashMap::new()),
        auth_worker: Arc::new(Semaphore::new(1)),
        next_attempt: Mutex::new(Instant::now()),
    });
    let launch = if console.manager_origin.is_some() {
        let (socket, _) = crate::auth_control::bind_control_socket(dir.join("launch.sock"))?;
        let issuer = Router::new()
            .route("/dashboard/login/manager/issue", post(issue_manager_launch))
            .with_state(console.clone());
        Some((socket, issuer))
    } else {
        None
    };
    let router = Router::new()
        .route("/", get(|| async { Redirect::to("/dashboard") }))
        .route("/dashboard", get(page))
        .route("/dashboard/auth-options", get(auth_options))
        .route("/dashboard/setup/key", post(setup_key))
        .route("/dashboard/login/key", post(login_key))
        .route(
            "/dashboard/login/manager/redeem",
            post(redeem_manager_launch),
        )
        .route("/dashboard/setup", post(setup))
        .route("/dashboard/login", post(login))
        .route("/dashboard/logout", post(logout))
        .route("/dashboard/status", get(router_status))
        .route(
            "/dashboard/setup/endpoints",
            get(first_endpoint_status)
                .post(save_first_endpoint)
                .delete(remove_endpoint),
        )
        .route(
            "/dashboard/setup/endpoints/discover",
            post(discover_endpoint),
        )
        .route("/dashboard/routing/reload", post(reload::handle))
        .route("/favicon.svg", get(dashboard::favicon))
        .route("/favicon.png", get(dashboard::product_tile))
        .route("/assets/dashboard.css", get(dashboard::css))
        .route("/assets/dashboard.js", get(dashboard::javascript))
        .route("/assets/dashboard-login.js", get(dashboard::login_script))
        .layer(DefaultBodyLimit::max(4096))
        .route(
            "/dashboard/routing/validate",
            post(validate_routing_draft).layer(DefaultBodyLimit::max(256 * 1024)),
        )
        .layer(middleware::from_fn_with_state(
            console.clone(),
            browser_boundary,
        ))
        .with_state(console);
    Ok(Some(Enabled {
        listener,
        router,
        launch,
    }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AuthMode {
    Key,
    Password,
    Both,
}

impl AuthMode {
    fn key(self) -> bool {
        self != Self::Password
    }
    fn password(self) -> bool {
        self != Self::Key
    }
}

pub(super) fn console_origin(port: u16) -> io::Result<(String, String)> {
    let Ok(raw) = env::var("SOULSTEADS_ROUTER_DASHBOARD_ORIGIN") else {
        if env::var_os("SOULSTEADS_ROUTER_DASHBOARD_ORIGIN").is_some() {
            return Err(io::Error::other("invalid dashboard origin"));
        }
        let authority = format!("127.0.0.1:{port}");
        return Ok((authority.clone(), format!("http://{authority}")));
    };
    let bad = || io::Error::other("dashboard origin must be a canonical HTTPS origin");
    let url = reqwest::Url::parse(&raw).map_err(|_| bad())?;
    let origin = url.origin().ascii_serialization();
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || raw != origin
    {
        return Err(bad());
    }
    Ok((origin.trim_start_matches("https://").to_owned(), origin))
}

async fn auth_options(State(console): State<Shared>) -> Response {
    Json(serde_json::json!({"key": console.mode.key(), "password": console.mode.password()}))
        .into_response()
}

#[derive(serde::Deserialize)]
struct KeySetup {
    code: String,
    verifier: Option<[u8; 32]>,
    password_login: Option<Login>,
}

#[derive(serde::Deserialize)]
struct KeyLogin {
    key: String,
}

fn key_attempt(console: &Console) -> Result<tokio::sync::OwnedSemaphorePermit, Response> {
    let limited = || {
        problem(
            StatusCode::TOO_MANY_REQUESTS,
            "Wait a moment and try again.",
        )
    };
    let permit = console
        .auth_worker
        .clone()
        .try_acquire_owned()
        .map_err(|_| limited())?;
    let mut next = console.next_attempt.lock().map_err(|_| unavailable())?;
    let now = Instant::now();
    if *next > now {
        return Err(limited());
    }
    *next = now + ATTEMPT_INTERVAL;
    Ok(permit)
}

async fn setup_key(State(console): State<Shared>, Json(setup): Json<KeySetup>) -> Response {
    if !console.mode.key() || (setup.password_login.is_some() && !console.mode.password()) {
        return problem(StatusCode::FORBIDDEN, "This onboarding method is disabled.");
    }
    if !console.needs_setup.load(Ordering::Acquire) {
        return problem(StatusCode::CONFLICT, "Operator already configured.");
    }
    let permit = match key_attempt(&console) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let Some(verifier) = setup.verifier.filter(|v| *v != [0; 32]) else {
        return problem(StatusCode::BAD_REQUEST, "A saved key verifier is required.");
    };
    let worker = console.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let accounts = worker.accounts.lock().map_err(|_| LoginError::Internal)?;
        let login = setup
            .password_login
            .as_ref()
            .map(|p| (p.username.as_str(), p.password.as_str()));
        accounts.setup_key(&setup.code, login, verifier)?;
        worker.needs_setup.store(false, Ordering::Release);
        Ok::<(), LoginError>(())
    })
    .await;
    match result {
        Ok(Ok(())) => StatusCode::CREATED.into_response(),
        Ok(Err(LoginError::Invalid)) => problem(
            StatusCode::UNAUTHORIZED,
            "Invalid setup code or account details.",
        ),
        Ok(Err(LoginError::AlreadyConfigured)) => {
            problem(StatusCode::CONFLICT, "Operator already configured.")
        }
        _ => unavailable(),
    }
}

fn dashboard_key_valid(console: &Console, key: &str) -> bool {
    console.mode.key()
        && console
            .accounts
            .try_lock()
            .is_ok_and(|accounts| accounts.login_key(key).is_ok())
}

fn status_key_valid(console: &Console, headers: &HeaderMap) -> bool {
    let mut entries = headers.get_all(header::AUTHORIZATION).iter();
    let Some(first) = entries.next() else {
        return false;
    };
    if entries.next().is_some() {
        return false;
    }
    first
        .to_str()
        .ok()
        .and_then(|s| s.strip_prefix("Bearer "))
        .is_some_and(|key| dashboard_key_valid(console, key))
}

async fn login_key(
    State(console): State<Shared>,
    headers: HeaderMap,
    Json(login): Json<KeyLogin>,
) -> Response {
    if !console.mode.key() {
        return problem(StatusCode::FORBIDDEN, "Key login is disabled.");
    }
    let _permit = match key_attempt(&console) {
        Ok(p) => p,
        Err(e) => return e,
    };
    if !dashboard_key_valid(&console, &login.key) {
        return problem(StatusCode::UNAUTHORIZED, "Invalid operator key.");
    }
    match console.new_session(&headers) {
        Ok(cookie) => (StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response(),
        Err(()) => unavailable(),
    }
}

// The initial adapter is deliberately same-machine only. Do not infer trust
// from localhost names, forwarded hosts or private IP ranges.
fn loopback_origin(origin: &str) -> bool {
    origin
        .strip_prefix("http://127.0.0.1:")
        .is_some_and(|port| {
            port.parse::<u16>()
                .is_ok_and(|number| number != 0 && number != 80 && number.to_string() == port)
        })
}

const LAUNCH_TTL: Duration = Duration::from_secs(20);
const LAUNCH_LIMIT: usize = 32;

async fn issue_manager_launch(
    State(console): State<Shared>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<LaunchPeer>,
    headers: HeaderMap,
) -> Response {
    if !peer.0
        || headers.contains_key(header::ORIGIN)
        || !exact_header(&headers, header::HOST, &console.authority)
    {
        return problem(StatusCode::FORBIDDEN, "Use the local launch socket.");
    }
    let _permit = match key_attempt(&console) {
        Ok(permit) => permit,
        Err(error) => return error,
    };
    if !status_key_valid(&console, &headers) {
        return problem(StatusCode::UNAUTHORIZED, "Invalid console operator key.");
    }
    let Ok(ticket) = random_token() else {
        return unavailable();
    };
    let Ok(mut launches) = console.launches.lock() else {
        return unavailable();
    };
    let now = Instant::now();
    launches.retain(|_, expires| *expires > now);
    if launches.len() >= LAUNCH_LIMIT {
        return problem(StatusCode::TOO_MANY_REQUESTS, "Wait and try again.");
    }
    launches.insert(digest(&ticket), now + LAUNCH_TTL);
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"ticket": ticket})),
    )
        .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LaunchTicket {
    ticket: String,
}

async fn redeem_manager_launch(
    State(console): State<Shared>,
    headers: HeaderMap,
    axum::Form(form): axum::Form<LaunchTicket>,
) -> Response {
    let Some(origin) = console.manager_origin.as_ref() else {
        return unavailable();
    };
    let redeemed = {
        let Ok(mut launches) = console.launches.lock() else {
            return unavailable();
        };
        form.ticket.len() == 43
            && form
                .ticket
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            && launches
                .remove(&digest(&form.ticket))
                .is_some_and(|expires| expires > Instant::now())
    };
    let mut response = if !redeemed {
        problem(
            StatusCode::UNAUTHORIZED,
            "This launch expired or was already used.",
        )
    } else {
        match console.new_session(&headers) {
            Ok(cookie) => (StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response(),
            Err(()) => unavailable(),
        }
    };
    let headers = response.headers_mut();
    if let Ok(origin) = HeaderValue::from_str(origin) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    }
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
        HeaderValue::from_static("true"),
    );
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    response
}

#[cfg(test)]
mod manager_launch_tests {
    use super::loopback_origin;

    // Exercise the production dashboard listener in isolation when the test
    // environment cannot start the separate inference/control listeners.
    // The test harness is not built into the installed router.
    #[tokio::test]
    #[ignore = "disposable browser fixture; started explicitly by cross-product QA"]
    async fn serve_dashboard_fixture() {
        let path = std::path::PathBuf::from(std::env::var_os("ROUTER_FIXTURE_POLICY").unwrap());
        let policy = crate::config::load(&path).unwrap();
        let app = std::sync::Arc::new(crate::AppState::new(path, policy).unwrap());
        let dashboard = super::from_env(app).await.unwrap().unwrap();
        dashboard.serve(std::future::pending).await.unwrap();
    }

    #[test]
    fn only_canonical_explicit_loopback_origins() {
        assert!(loopback_origin("http://127.0.0.1:7310"));
        let fixture_userinfo = format!("{}{}@invalid.test", "http://", "127.0.0.1:7310");
        for bad in [
            "http://localhost:7310",
            "http://127.0.0.1:0",
            "http://127.0.0.1:80",
            "http://127.0.0.1:07310",
            "http://127.0.0.1:7310/",
            "https://127.0.0.1:7310",
            &fixture_userinfo,
        ] {
            assert!(!loopback_origin(bad), "{bad}");
        }
    }
}

#[cfg(test)]
mod capability_probe_tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    #[test]
    fn only_openai_discovery_carries_a_key() {
        assert_eq!(discovery_key(true, Some("sk-x")), Some("sk-x"));
        assert_eq!(discovery_key(false, Some("sk-x")), None);
        assert_eq!(discovery_key(true, None), None);
    }

    /// Serves canned chat completions and records the Authorization header and
    /// the completion-token budget of every request.
    async fn serve(
        behaviour: fn(&serde_json::Value) -> (StatusCode, serde_json::Value),
    ) -> (String, Arc<StdMutex<Vec<(Option<String>, u64)>>>) {
        serve_with_stream(
            behaviour,
            concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"OK\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ),
            "Text/Event-Stream; charset=utf-8",
        )
        .await
    }

    async fn serve_with_stream(
        behaviour: fn(&serde_json::Value) -> (StatusCode, serde_json::Value),
        stream: &'static str,
        media_type: &'static str,
    ) -> (String, Arc<StdMutex<Vec<(Option<String>, u64)>>>) {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let log = seen.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(
                move |headers: HeaderMap, Json(body): Json<serde_json::Value>| {
                    let log = log.clone();
                    async move {
                        let auth = headers
                            .get(header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        log.lock()
                            .unwrap()
                            .push((auth, body["max_completion_tokens"].as_u64().unwrap_or(0)));
                        let (status, payload) = behaviour(&body);
                        if body["stream"] == true && status.is_success() {
                            return ([(header::CONTENT_TYPE, media_type)], stream).into_response();
                        }
                        (status, Json(payload)).into_response()
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}/v1"), seen)
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
    }

    fn capable(body: &serde_json::Value) -> (StatusCode, serde_json::Value) {
        if body.get("tools").is_some() {
            return (
                StatusCode::OK,
                json!({"choices":[{"finish_reason":"tool_calls","message":{"tool_calls":[{"id":"1","type":"function","function":{"name":"ping","arguments":"{}"}}]}}]}),
            );
        }
        if body.get("response_format").is_some() {
            return (
                StatusCode::OK,
                json!({"choices":[{"finish_reason":"stop","message":{"content":"{\"ok\":true}"}}]}),
            );
        }
        (
            StatusCode::OK,
            json!({"choices":[{"finish_reason":"stop","message":{"content":"OK"}}]}),
        )
    }

    #[tokio::test]
    async fn incomplete_or_non_sse_responses_do_not_prove_streaming() {
        for (media_type, frames) in [
            ("text/plain", "data: [DONE]\n\n"),
            (
                "text/event-stream",
                "data: {\"error\":{\"message\":\"not streaming\"}}\n\ndata: [DONE]\n\n",
            ),
            (
                "text/event-stream",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"OK\"}}]}\n\n",
            ),
            (
                "text/event-stream",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            ),
        ] {
            let (base, _) = serve_with_stream(capable, frames, media_type).await;
            let result = probe_capabilities(&client(), &base, "qwen", None).await;
            assert!(result["streaming"].is_null(), "{result}");
            assert_eq!(result["text"], true);
        }
    }

    #[tokio::test]
    async fn mismatched_probe_outputs_do_not_prove_capabilities() {
        fn wrong(body: &serde_json::Value) -> (StatusCode, serde_json::Value) {
            let message = if body.get("tools").is_some() {
                json!({"tool_calls":[{"type":"function","function":{"name":"wrong","arguments":"{}"}}]})
            } else if body.get("response_format").is_some() {
                json!({"content":"{\"ok\":\"true\"}"})
            } else {
                json!({"content":"","reasoning_content":"still thinking"})
            };
            (
                StatusCode::OK,
                json!({"choices":[{"finish_reason":"stop","message":message}]}),
            )
        }
        let (base, _) = serve(wrong).await;
        let result = probe_capabilities(&client(), &base, "qwen", None).await;
        for feature in ["text", "tools", "structured_output"] {
            assert_eq!(result[feature], false, "{result}");
        }
        assert_eq!(result["streaming"], true);
    }

    #[tokio::test]
    async fn incomplete_text_is_unknown_and_wrong_completed_text_is_not_a_pass() {
        fn partial(body: &serde_json::Value) -> (StatusCode, serde_json::Value) {
            if body.get("tools").is_none() && body.get("response_format").is_none() {
                return (
                    StatusCode::OK,
                    json!({"choices":[{"finish_reason":"length","message":{"content":"O"}}]}),
                );
            }
            capable(body)
        }
        fn unrelated(_: &serde_json::Value) -> (StatusCode, serde_json::Value) {
            (
                StatusCode::OK,
                json!({"choices":[{"finish_reason":"stop","message":{"content":"unrelated"}}]}),
            )
        }
        let (base, _) = serve(partial).await;
        assert!(probe_capabilities(&client(), &base, "qwen", None).await["text"].is_null());
        let (base, _) = serve(unrelated).await;
        assert_eq!(
            probe_capabilities(&client(), &base, "qwen", None).await["text"],
            false
        );
    }

    #[tokio::test]
    async fn short_local_probes_leave_room_for_reasoning_before_text() {
        let (base, seen) = serve(capable).await;
        probe_capabilities(&client(), &base, "qwen", None).await;
        assert!(seen.lock().unwrap().iter().all(|(_, budget)| *budget >= 64));
    }

    #[tokio::test]
    async fn tool_probe_requires_a_usable_call_id() {
        fn without_id(body: &serde_json::Value) -> (StatusCode, serde_json::Value) {
            let (status, mut reply) = capable(body);
            if let Some(call) = reply.pointer_mut("/choices/0/message/tool_calls/0") {
                call.as_object_mut().unwrap().remove("id");
            }
            (status, reply)
        }
        let (base, _) = serve(without_id).await;
        let result = probe_capabilities(&client(), &base, "qwen", None).await;
        assert_eq!(result["tools"], false, "{result}");
    }

    #[tokio::test]
    async fn a_capable_model_reports_every_capability() {
        let (base, seen) = serve(capable).await;
        let result = probe_capabilities(&client(), &base, "gpt-4o", Some("sk-test")).await;
        assert_eq!(
            (
                &result["text"],
                &result["tools"],
                &result["structured_output"],
                &result["streaming"]
            ),
            (&json!(true), &json!(true), &json!(true), &json!(true))
        );
        assert!(
            seen.lock()
                .unwrap()
                .iter()
                .all(|(auth, _)| auth.as_deref() == Some("Bearer sk-test"))
        );
    }

    #[tokio::test]
    async fn no_credential_is_sent_when_none_is_given() {
        let (base, seen) = serve(capable).await;
        probe_capabilities(&client(), &base, "qwen", None).await;
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        assert!(seen.iter().all(|(auth, _)| auth.is_none()));
    }

    #[tokio::test]
    async fn a_refusal_is_unsupported_but_a_server_error_is_unknown() {
        fn refuses_tools(body: &serde_json::Value) -> (StatusCode, serde_json::Value) {
            if body.get("tools").is_some() {
                return (StatusCode::BAD_REQUEST, json!({"error":"no tools"}));
            }
            if body.get("response_format").is_some() {
                return (StatusCode::TOO_MANY_REQUESTS, json!({"error":"slow down"}));
            }
            capable(body)
        }
        let (base, _) = serve(refuses_tools).await;
        let result = probe_capabilities(&client(), &base, "qwen", None).await;
        assert_eq!(result["text"], true);
        assert_eq!(
            result["tools"], false,
            "a 400 means the feature is unsupported"
        );
        assert!(
            result["structured_output"].is_null(),
            "a rate limit says nothing about support"
        );
    }

    #[tokio::test]
    async fn auth_failures_leave_capability_probes_inconclusive() {
        fn denied(body: &serde_json::Value) -> (StatusCode, serde_json::Value) {
            let status = if body["stream"] == true || body.get("response_format").is_some() {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::UNAUTHORIZED
            };
            (status, json!({"error": "access denied"}))
        }
        let (base, seen) = serve(denied).await;
        let result = probe_capabilities(&client(), &base, "gpt-4o", Some("sk-test")).await;
        assert_eq!(seen.lock().unwrap().len(), 4);
        for feature in ["text", "tools", "structured_output", "streaming"] {
            assert_eq!(
                result.get(feature),
                Some(&json!(null)),
                "{feature}: {result}"
            );
        }
    }

    #[tokio::test]
    async fn a_reasoning_model_that_runs_out_of_budget_is_unknown_not_unsupported() {
        fn thinks_too_long(body: &serde_json::Value) -> (StatusCode, serde_json::Value) {
            if body.get("tools").is_some() || body.get("response_format").is_some() {
                return (
                    StatusCode::OK,
                    json!({"choices":[{"finish_reason":"length","message":{"content":""}}]}),
                );
            }
            capable(body)
        }
        let (base, seen) = serve(thinks_too_long).await;
        let result = probe_capabilities(&client(), &base, "o3-mini", None).await;
        assert!(
            result["tools"].is_null() && result["structured_output"].is_null(),
            "{result}"
        );
        assert!(
            seen.lock()
                .unwrap()
                .iter()
                .all(|(_, budget)| *budget >= 2048),
            "reasoning models need room to think"
        );
        let (base, seen) = serve(capable).await;
        probe_capabilities(&client(), &base, "gpt-4o", None).await;
        assert!(
            seen.lock()
                .unwrap()
                .iter()
                .any(|(_, budget)| *budget <= 128),
            "other models keep the small, cheap budget"
        );
    }
}
