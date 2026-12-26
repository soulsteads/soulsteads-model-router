use super::*;
use base64::Engine;
use tokio::sync::OwnedSemaphorePermit;

pub(super) const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(super) enum ResponseContract {
    Chat,
    Responses,
    Embeddings {
        count: usize,
        base64: bool,
        dimensions: Option<u64>,
    },
}

impl ResponseContract {
    fn path(self) -> &'static str {
        match self {
            Self::Chat => "chat/completions",
            Self::Responses => "responses",
            Self::Embeddings { .. } => "embeddings",
        }
    }

    fn valid<'a>(
        self,
        payload: &Value,
        model: impl Into<ExpectedModel<'a>>,
        expected_choices: u64,
    ) -> bool {
        let model = model.into();
        match self {
            Self::Chat => {
                valid_chat(payload, model)
                    && valid_chat_choice_indexes(payload, expected_choices)
                    && valid_chat_finish_reasons(payload)
            }
            Self::Responses => valid_responses(payload, model, true),
            Self::Embeddings {
                count,
                base64,
                dimensions,
            } => valid_embeddings(payload, model, count, base64, dimensions),
        }
    }
}

pub(super) enum ValidatedBody {
    Json(Value),
    Stream(super::sse::PreparedStream),
}

#[derive(Clone, Copy)]
pub(super) enum UpstreamFailure {
    InvalidBody,
    Transport,
    Timeout,
    FirstOutputTimeout,
    Rejected(StatusCode),
}

impl UpstreamFailure {
    fn response(self) -> Response {
        let status = match self {
            Self::Timeout | Self::FirstOutputTimeout => StatusCode::GATEWAY_TIMEOUT,
            Self::Rejected(status)
                if !status.is_server_error() && status != StatusCode::TOO_MANY_REQUESTS =>
            {
                status
            }
            _ => StatusCode::BAD_GATEWAY,
        };
        json_error(
            status,
            "upstream_error",
            "Upstream response failed validation or delivery",
        )
    }

    pub(super) fn category(self) -> &'static str {
        match self {
            Self::InvalidBody => "invalid_body",
            Self::Transport => "transport",
            Self::Timeout => "timeout",
            Self::FirstOutputTimeout => "first_output_timeout",
            Self::Rejected(_) => "status",
        }
    }
}

// Holds only physical route permits, bounded by configured capacity. An
// ambiguous transport failure cannot confirm generation stopped. Reloads
// preserve this state along with the semaphores it protects.
#[derive(Default)]
pub(crate) struct LocalCapacityQuarantine {
    held: Mutex<HashMap<usize, Vec<Arc<OwnedSemaphorePermit>>>>,
}

impl LocalCapacityQuarantine {
    pub(super) fn count(&self, physical_route: usize) -> usize {
        self.held
            .lock()
            .unwrap()
            .get(&physical_route)
            .map_or(0, Vec::len)
    }

    fn hold(&self, physical_route: usize, permit: Arc<OwnedSemaphorePermit>) -> usize {
        let mut held = self.held.lock().unwrap();
        let slots = held.entry(physical_route).or_default();
        slots.push(permit);
        slots.len()
    }
}

// Keep managed local generation charged to both admission limits if the caller
// disconnects. Dropping the HTTP connection alone does not stop all backends.
struct LocalCapacity {
    route: Arc<OwnedSemaphorePermit>,
    _class: Arc<OwnedSemaphorePermit>,
    quarantine: Arc<LocalCapacityQuarantine>,
    physical_route: usize,
    physical_name: String,
}

impl LocalCapacity {
    fn quarantine(self, error: &reqwest::Error) {
        let reason = if error.is_timeout() {
            "timeout"
        } else {
            "transport"
        };
        let slots = self.quarantine.hold(self.physical_route, self.route);
        tracing::warn!(route = %self.physical_name, reason, slots,
            "quarantined local capacity after unconfirmed upstream termination");
        // The workload permit is released. Only the physical slot is uncertain;
        // the workload must still be able to use a different backend.
    }
}

pub(super) struct UpstreamResponse {
    response: Option<reqwest::Response>,
    capacity: Option<LocalCapacity>,
}

impl UpstreamResponse {
    fn response(&self) -> &reqwest::Response {
        self.response
            .as_ref()
            .expect("upstream response is present")
    }

    pub(super) async fn chunk(&mut self) -> Result<Option<Bytes>, reqwest::Error> {
        let result = self
            .response
            .as_mut()
            .expect("upstream response is present")
            .chunk()
            .await;
        match result {
            Ok(None) => {
                self.complete();
                Ok(None)
            }
            Ok(Some(chunk)) => Ok(Some(chunk)),
            Err(error) => {
                if let Some(capacity) = self.capacity.take() {
                    capacity.quarantine(&error);
                }
                Err(error)
            }
        }
    }

    pub(super) fn complete(&mut self) {
        // A validated terminal event or the end of the HTTP exchange no longer
        // needs a background drain.
        self.capacity.take();
    }
}

impl Drop for UpstreamResponse {
    fn drop(&mut self) {
        let (Some(capacity), Some(mut response)) = (self.capacity.take(), self.response.take())
        else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                // Discard output without buffering it and retain the original
                // reqwest timeout. This is one attempt, never a fallback/retry.
                loop {
                    match response.chunk().await {
                        Ok(Some(_)) => continue,
                        Ok(None) => break,
                        Err(error) => {
                            capacity.quarantine(&error);
                            break;
                        }
                    }
                }
            });
        }
    }
}

impl From<reqwest::Response> for UpstreamResponse {
    fn from(response: reqwest::Response) -> Self {
        Self {
            response: Some(response),
            capacity: None,
        }
    }
}

pub(super) async fn bounded_json(
    response: impl Into<UpstreamResponse>,
    max_bytes: usize,
) -> Result<Value, UpstreamFailure> {
    let bytes = bounded_body(response, max_bytes).await?;
    serde_json::from_slice(&bytes).map_err(|_| UpstreamFailure::InvalidBody)
}

pub(super) async fn bounded_body(
    response: impl Into<UpstreamResponse>,
    max_bytes: usize,
) -> Result<Vec<u8>, UpstreamFailure> {
    let mut response = response.into();
    if response
        .response()
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(UpstreamFailure::InvalidBody);
    }
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if chunk.len() > max_bytes - bytes.len() {
                    return Err(UpstreamFailure::InvalidBody);
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(error) => {
                return Err(if error.is_timeout() {
                    UpstreamFailure::Timeout
                } else {
                    UpstreamFailure::Transport
                });
            }
        }
    }
    Ok(bytes)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Preserve the existing forwarding interface for this scoped validation fix"
)]
#[expect(
    clippy::result_large_err,
    reason = "Return the existing Axum error response without changing handler contracts"
)]
pub(super) async fn forward_validated(
    runtime: &Runtime,
    credential: &CredentialState,
    alias_name: &str,
    alias: &config::Alias,
    request: &Value,
    stream: bool,
    required_context: u32,
    needs: RequestCapabilities,
    affinity: Option<&[u8; 32]>,
    started: Instant,
    contract: ResponseContract,
    mut selection: Option<&mut super::model_routing::Selection>,
    class_permit: Option<&Arc<OwnedSemaphorePermit>>,
) -> Result<(usize, Arc<OwnedSemaphorePermit>, ValidatedBody), Response> {
    let expected_choices = request["n"].as_u64().unwrap_or(1);
    let mut tried = Vec::new();
    let mut queue_started: Option<Instant> = None;
    let mut last_failure: Option<UpstreamFailure> = None;
    let policy = &runtime.policy.config.retry_policy;
    let budget = runtime
        .policy
        .config
        .class_timeout_budgets
        .get(&credential.class);
    loop {
        if policy.remaining(budget, started).is_none() {
            return Err(json_error(
                StatusCode::GATEWAY_TIMEOUT,
                "timeout_budget",
                "Request deadline exceeded",
            ));
        }
        if tried.len() >= policy.max_attempts {
            return Err(last_failure.unwrap().response());
        }
        if !tried.is_empty()
            && budget.is_some_and(|budget| {
                policy
                    .remaining(Some(budget), started)
                    .is_some_and(|remaining| {
                        remaining < Duration::from_secs(budget.min_retry_seconds)
                    })
            })
        {
            return Err(json_error(
                StatusCode::GATEWAY_TIMEOUT,
                "timeout_budget",
                "Insufficient request deadline remaining for another attempt",
            ));
        }
        let selected = match select_route(
            runtime,
            alias_name,
            alias,
            stream,
            required_context,
            needs,
            &tried,
            affinity,
            &credential.allowed_routes,
            credential.cloud_allowed,
        ) {
            Some(candidate) => candidate,
            None => {
                // Capacity queue: wait briefly for a slot instead of instant
                // 503. Fairness jitter spreads retries by credential so one
                // looping client does not win every freed slot.
                let wait_ms = runtime.queue_wait_ms.load(Ordering::Relaxed);
                let at_capacity = alias.routes.iter().any(|entry| {
                    entry.enabled
                        && (credential.allowed_routes.is_empty()
                            || credential.allowed_routes.contains(&entry.route))
                        && runtime
                            .policy
                            .routes
                            .iter()
                            .enumerate()
                            .any(|(idx, route)| {
                                route.config.name == entry.route
                                    && cloud_route_permitted(
                                        route.config.kind,
                                        credential.cloud_allowed,
                                        &credential.allowed_routes,
                                    )
                                    && route_ineligibility(
                                        runtime,
                                        idx,
                                        stream,
                                        required_context,
                                        needs,
                                    ) == Some("full")
                            })
                });
                if tried.is_empty() && at_capacity && wait_ms > 0 {
                    let first_poll = queue_started.is_none();
                    let since = *queue_started.get_or_insert_with(Instant::now);
                    if since.elapsed() < Duration::from_millis(wait_ms) {
                        if first_poll {
                            crate::audit::rejection("queued_for_capacity");
                        }
                        let mut hasher = std::collections::hash_map::DefaultHasher::new();
                        use std::hash::{Hash, Hasher};
                        credential.name.hash(&mut hasher);
                        credential.class.hash(&mut hasher);
                        let jitter = Duration::from_millis((hasher.finish() % 4) * 100);
                        let pause = Duration::from_millis(250) + jitter;
                        // Never queue past the request's total deadline.
                        let pause = policy
                            .remaining(budget, started)
                            .map_or(pause, |left| pause.min(left));
                        tokio::time::sleep(pause).await;
                        continue;
                    }
                }
                return Err(last_failure.map_or_else(
                    || {
                        runtime.rejects.fetch_add(1, Ordering::Relaxed);
                        crate::audit::rejection("no_serving_capacity");
                        json_error(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "no_serving_capacity",
                            "No compatible serving route has capacity",
                        )
                    },
                    UpstreamFailure::response,
                ));
            }
        };
        let idx = selected.idx;
        let candidate = &runtime.policy.routes[idx];
        let Some(timeout) =
            policy.attempt_timeout(candidate.config.timeout_seconds, budget, started)
        else {
            return Err(json_error(
                StatusCode::GATEWAY_TIMEOUT,
                "timeout_budget",
                "Request deadline exceeded",
            ));
        };
        let mut body = request.clone();
        body["model"] = Value::String(candidate.config.model.clone());
        if candidate.config.kind == config::RouteKind::Cloud
            && let Some(object) = body.as_object_mut()
        {
            if matches!(contract, ResponseContract::Responses) {
                // Managed Responses is stateless; OpenAI stores responses by default.
                object.insert("store".into(), Value::Bool(false));
            }
            if let Some(max_tokens) = object.remove("max_tokens") {
                object.entry("max_completion_tokens").or_insert(max_tokens);
            }
            object.remove("chat_template_kwargs");
        }
        if matches!(contract, ResponseContract::Embeddings { .. }) {
            body.as_object_mut().unwrap().remove("metadata");
        } else if candidate.config.disable_thinking && body.get("chat_template_kwargs").is_none() {
            body["chat_template_kwargs"] = json!({"enable_thinking":false});
        }
        let mut outbound = runtime
            .client
            .post(format!("{}/{}", candidate.config.base_url, contract.path()))
            .json(&body)
            .timeout(timeout);
        if let Some(key) = &candidate.key {
            outbound = outbound.bearer_auth(String::from_utf8_lossy(key).as_ref());
        }
        let outbound = outbound.build();
        // A permit and a valid outbound request are both necessary before a
        // first request can commit its session pin. Nothing awaits here, and
        // the pin lock is released before the HTTP client is polled.
        if let (Ok(_), Some(selection)) = (&outbound, selection.as_deref_mut()) {
            selection.admit(runtime)?;
        }
        let mut http_status = None;
        crate::audit::route_selection(alias_name, &selected);
        let permit = selected.permit;
        let mut attempt = crate::audit::Attempt::new(runtime, idx);
        let attempt_started = tokio::time::Instant::now();
        // Recompute remaining total time after preparing the request: preparation
        // must not extend the absolute workload deadline for opted-in streams.
        let stream_hard_timeout =
            timeout.min(policy.remaining(budget, started).unwrap_or(Duration::ZERO));
        let first = if stream {
            budget.and_then(|budget| budget.first_output_seconds)
        } else {
            None
        };
        let permit = Arc::new(permit);
        let capacity = class_permit
            .filter(|_| candidate.config.kind == config::RouteKind::Local)
            .map(|class| {
                let physical_route = physical_route_index(&runtime.policy, idx).unwrap_or(idx);
                LocalCapacity {
                    route: permit.clone(),
                    _class: class.clone(),
                    quarantine: runtime.local_capacity_quarantine.clone(),
                    physical_route,
                    physical_name: runtime.policy.routes[physical_route].config.name.clone(),
                }
            });
        let retain_capacity = capacity.is_some();
        let client = runtime.client.clone();
        let execute = async move {
            let outbound = outbound.map_err(|_| UpstreamFailure::Transport)?;
            let response = match client.execute(outbound).await {
                Ok(response) => response,
                Err(error) => {
                    let failure = if error.is_timeout() {
                        UpstreamFailure::Timeout
                    } else {
                        UpstreamFailure::Transport
                    };
                    // A connector failure proves dispatch never reached the upstream.
                    // A timeout or other send failure is ambiguous once dispatch is possible.
                    if !error.is_connect()
                        && let Some(capacity) = capacity
                    {
                        capacity.quarantine(&error);
                    }
                    return Err(failure);
                }
            };
            Ok(UpstreamResponse {
                response: Some(response),
                capacity,
            })
        };
        let send = async {
            if retain_capacity {
                let (result, reply) = tokio::sync::oneshot::channel();
                tokio::spawn(async move {
                    // Don't dispatch if the caller already left. Once sent, the
                    // attempt retains capacity independently of the caller.
                    if !result.is_closed() {
                        let _ = result.send(execute.await);
                    }
                });
                reply.await.map_err(|_| UpstreamFailure::Transport)?
            } else {
                execute.await
            }
        };
        let reply = if let Some(seconds) = first {
            let first_timeout = Duration::from_secs(seconds);
            let deadline = attempt_started + first_timeout.min(stream_hard_timeout);
            let expired = || {
                if stream_hard_timeout <= first_timeout {
                    UpstreamFailure::Timeout
                } else {
                    UpstreamFailure::FirstOutputTimeout
                }
            };
            if tokio::time::Instant::now() >= deadline {
                Err(expired())
            } else {
                tokio::time::timeout_at(deadline, send)
                    .await
                    .unwrap_or_else(|_| Err(expired()))
            }
        } else {
            send.await
        };
        let failure = match reply {
            Ok(response) if response.response().status().is_success() => {
                http_status = Some(response.response().status().as_u16());
                if stream {
                    if response
                        .response()
                        .headers()
                        .get(header::CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok())
                        .is_some_and(|value| {
                            let media_type = value.split_once(';').map_or(value, |(kind, _)| kind);
                            media_type.trim().eq_ignore_ascii_case("text/event-stream")
                        })
                    {
                        attempt.finish("stream_headers", http_status);
                        crate::audit::backend("unavailable");
                        let idle = budget.and_then(|budget| budget.stream_idle_seconds);
                        let clock = if first.is_some() || idle.is_some() {
                            Some(super::sse::ProgressClock::new(
                                attempt_started,
                                stream_hard_timeout,
                                first,
                                idle,
                            ))
                        } else {
                            None
                        };
                        return Ok((
                            idx,
                            permit,
                            ValidatedBody::Stream(super::sse::PreparedStream {
                                response,
                                clock,
                                handed_off: tokio::time::Instant::now(),
                                expected_choices,
                            }),
                        ));
                    }
                    UpstreamFailure::InvalidBody
                } else {
                    match bounded_json(response, MAX_RESPONSE_BYTES).await {
                        Ok(payload)
                            if contract.valid(
                                &payload,
                                ExpectedModel::new(&candidate.config.model, candidate.config.kind),
                                expected_choices,
                            ) =>
                        {
                            crate::audit::observe(&payload, None);
                            crate::audit::backend("complete");
                            attempt.finish("validated", http_status);
                            return Ok((idx, permit, ValidatedBody::Json(payload)));
                        }
                        Ok(_) => UpstreamFailure::InvalidBody,
                        Err(failure) => failure,
                    }
                }
            }
            Ok(mut response) => {
                let status = response.response().status();
                http_status = Some(status.as_u16());
                response.complete();
                UpstreamFailure::Rejected(status)
            }
            Err(failure) => failure,
        };
        attempt.finish(failure.category(), http_status);
        crate::audit::backend("failed");
        runtime.upstream_errors.fetch_add(1, Ordering::Relaxed);
        warn!(
            alias = crate::audit::label(alias_name),
            route = crate::audit::label(&candidate.config.name),
            class = crate::audit::label(&credential.class),
            error_category = failure.category(),
            "upstream request failed"
        );
        if matches!(failure, UpstreamFailure::Rejected(status) if !status.is_server_error() && status != StatusCode::TOO_MANY_REQUESTS)
        {
            return Err(failure.response());
        }
        if !(matches!(failure, UpstreamFailure::FirstOutputTimeout)
            || matches!(failure, UpstreamFailure::Timeout) && !stream)
        {
            mark_failure(runtime, idx);
            if runtime.breaker.record_failure(idx) {
                crate::audit::rejection("circuit_breaker_opened");
            }
        }
        tried.push(idx);
        drop(permit);
        last_failure = Some(failure);
    }
}

/// The model identity a route is expected to report in its responses.
///
/// OpenAI may answer an unpinned model request with a `-YYYY-MM-DD` snapshot,
/// e.g. `gpt-4o-2024-08-06` for `gpt-4o`. Already dated IDs and non-Cloud
/// models are exact-match only.
#[derive(Clone, Copy)]
pub(super) struct ExpectedModel<'a> {
    pub(super) name: &'a str,
    pub(super) snapshots: bool,
}

impl<'a> ExpectedModel<'a> {
    pub(super) fn new(name: &'a str, kind: RouteKind) -> Self {
        Self {
            name,
            snapshots: kind == RouteKind::Cloud,
        }
    }

    pub(super) fn matches(self, actual: &str) -> bool {
        actual == self.name
            || (self.snapshots
                && actual
                    .strip_prefix(self.name)
                    .is_some_and(is_dated_snapshot_suffix)
                && !self
                    .name
                    .get(self.name.len().saturating_sub(11)..)
                    .is_some_and(is_dated_snapshot_suffix))
    }
}

fn is_dated_snapshot_suffix(suffix: &str) -> bool {
    fn number(part: Option<&str>, width: usize) -> Option<u16> {
        part.filter(|p| p.len() == width && p.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|p| p.parse().ok())
    }
    let Some(date) = suffix.strip_prefix('-') else {
        return false;
    };
    let mut parts = date.split('-');
    let (Some(year), Some(month), Some(day), None) = (
        number(parts.next(), 4),
        number(parts.next(), 2),
        number(parts.next(), 2),
        parts.next(),
    ) else {
        return false;
    };
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        _ => return false,
    };
    year != 0 && (1..=days).contains(&day)
}

impl<'a> From<&'a str> for ExpectedModel<'a> {
    fn from(name: &'a str) -> Self {
        Self {
            name,
            snapshots: false,
        }
    }
}

impl<'a> From<&'a String> for ExpectedModel<'a> {
    fn from(name: &'a String) -> Self {
        name.as_str().into()
    }
}

pub(super) fn valid_envelope<'a>(
    payload: &Value,
    model: impl Into<ExpectedModel<'a>>,
    require_model: bool,
) -> bool {
    let model = model.into();
    payload.is_object()
        && payload.get("error").is_none_or(Value::is_null)
        && match payload.get("model") {
            Some(value) => value.as_str().is_some_and(|actual| model.matches(actual)),
            None => !require_model,
        }
}

fn valid_function(function: &Value) -> bool {
    valid_function_with_limit(function, 65536)
}

fn valid_function_with_limit(function: &Value, arguments_limit: usize) -> bool {
    function.is_object()
        && function
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(super::request_validation::valid_function_name)
        && function
            .get("arguments")
            .and_then(Value::as_str)
            .is_some_and(|args| args.len() <= arguments_limit)
}

fn valid_chat_finish_reasons(payload: &Value) -> bool {
    payload
        .get("choices")
        .and_then(Value::as_array)
        .is_some_and(|choices| {
            choices.iter().all(|choice| {
                matches!(
                    choice.get("finish_reason").and_then(Value::as_str),
                    Some("stop" | "length" | "tool_calls" | "content_filter" | "function_call")
                )
            })
        })
}

fn valid_chat_choice_indexes(payload: &Value, expected: u64) -> bool {
    let Some(choices) = payload.get("choices").and_then(Value::as_array) else {
        return false;
    };
    if u64::try_from(choices.len()).ok() != Some(expected) {
        return false;
    }
    let mut seen = std::collections::HashSet::with_capacity(choices.len());
    choices.iter().all(|choice| {
        match choice.get("index") {
            // Retain compatibility with single-choice providers that omit index 0.
            None => expected == 1,
            Some(index) => index
                .as_u64()
                .is_some_and(|idx| idx < expected && seen.insert(idx)),
        }
    })
}

pub(super) fn valid_chat_usage(usage: &Value) -> bool {
    ["prompt_tokens", "completion_tokens", "total_tokens"]
        .into_iter()
        .all(|key| usage.get(key).and_then(Value::as_u64).is_some())
}

// Older upstreams may omit the index for the only choice.
fn valid_choice_indexes(choices: &[Value]) -> bool {
    let mut seen = std::collections::HashSet::with_capacity(choices.len());
    choices.iter().all(|choice| match choice.get("index") {
        None => choices.len() == 1,
        Some(index) => index
            .as_u64()
            .is_some_and(|index| index < choices.len() as u64 && seen.insert(index)),
    })
}

#[cfg(test)]
#[test]
fn managed_choice_indexes_allow_a_legacy_single_choice() {
    use serde_json::json;
    assert!(valid_choice_indexes(&[json!({})]));
    assert!(valid_choice_indexes(&[
        json!({"index": 1}),
        json!({"index": 0})
    ]));
    assert!(!valid_choice_indexes(&[
        json!({"index": 0}),
        json!({"index": 0})
    ]));
    assert!(!valid_choice_indexes(&[json!({"index": 1})]));
    assert!(!valid_choice_indexes(&[json!({}), json!({"index": 1})]));
}

pub(super) fn valid_chat<'a>(payload: &Value, model: impl Into<ExpectedModel<'a>>) -> bool {
    let model = model.into();
    valid_envelope(payload, model, true)
        && payload
            .get("usage")
            .is_none_or(|usage| usage.is_null() || valid_chat_usage(usage))
        && payload
            .get("object")
            .is_none_or(|object| object.as_str() == Some("chat.completion"))
        && payload
            .get("choices")
            .and_then(Value::as_array)
            .is_some_and(|choices| {
                !choices.is_empty()
                    && valid_choice_indexes(choices)
                    && choices.iter().all(|choice| {
                        choice.is_object()
                            && choice.get("error").is_none_or(Value::is_null)
                            && choice
                                .get("index")
                                .is_none_or(|index| index.as_u64().is_some())
                            && choice
                                .get("finish_reason")
                                .is_none_or(|reason| reason.is_null() || reason.is_string())
                            && choice.get("message").is_some_and(|message| {
                                valid_envelope(message, model, false)
                                    && message
                                        .get("role")
                                        .is_none_or(|role| role.as_str() == Some("assistant"))
                                    && message.get("content").is_none_or(|content| {
                                        content.is_null() || content.is_string()
                                    })
                                    && ["reasoning", "reasoning_content", "refusal"].iter().all(|key| {
                                        message.get(key).is_none_or(|value| {
                                            value.is_null() || value.is_string()
                                        })
                                    })
                                    && message.get("tool_calls").is_none_or(|calls| {
                                        calls.is_null() || calls.as_array().is_some_and(|calls| {
                                            calls.iter().all(|call| {
                                                call.is_object()
                                                    && call
                                                        .get("id")
                                                        .and_then(Value::as_str)
                                                        .is_some_and(|id| {
                                                            !id.is_empty() && id.len() <= 128
                                                        })
                                                    && call.get("type").and_then(Value::as_str)
                                                        == Some("function")
                                                    && call.get("function").is_some_and(
                                                        |function| {
                                                            valid_function(function)
                                                                && function
                                                                    .get("name")
                                                                    .and_then(Value::as_str)
                                                                    .is_some_and(|name| {
                                                                        name.len() <= 256
                                                                    })
                                                                && function
                                                                    .get("arguments")
                                                                    .and_then(Value::as_str)
                                                                    .is_some_and(|args| {
                                                                        args.len() <= 1024 * 1024
                                                                    })
                                                        },
                                                    )
                                            })
                                        })
                                    })
                                    // Optional legacy call: null means absent, not malformed.
                                    // Non-null calls still obey the continuation contract.
                                    && message.get("function_call").is_none_or(|function| {
                                        function.is_null() || valid_function(function)
                                    })
                                    && (message.get("content").is_some_and(Value::is_string)
                                        || message.get("refusal").and_then(Value::as_str).is_some_and(|refusal| !refusal.trim().is_empty())
                                        || [
                                        "tool_calls",
                                        "function_call",
                                        "reasoning",
                                        "reasoning_content",
                                    ]
                                    .iter()
                                    .any(|key| message.get(key).is_some())
                                        || matches!(
                                            choice.get("finish_reason").and_then(Value::as_str),
                                            Some("length" | "content_filter")
                                        ))
                            })
                    })
            })
}

pub(super) fn responses_semantic_error(payload: &Value) -> bool {
    fn visit(value: &Value, depth: usize) -> bool {
        if depth > 16 {
            return true;
        }
        let Some(object) = value.as_object() else {
            return false;
        };
        object.get("error").is_some_and(|error| !error.is_null())
            || ["response", "item", "part", "message"].iter().any(|key| {
                object
                    .get(*key)
                    .is_some_and(|child| visit(child, depth + 1))
            })
            || ["output", "content"].iter().any(|key| {
                object
                    .get(*key)
                    .and_then(Value::as_array)
                    .is_some_and(|children| children.iter().any(|child| visit(child, depth + 1)))
            })
    }
    // Traverse only protocol envelope positions, never generated text or arguments.
    visit(payload, 0)
}

fn valid_incomplete_details(payload: &Value) -> bool {
    payload.get("incomplete_details").is_none_or(|details| {
        details.is_null()
            || details.as_object().is_some_and(|details| {
                details.get("reason").is_none_or(|reason| {
                    reason.is_null()
                        || matches!(
                            reason.as_str(),
                            Some("max_output_tokens" | "content_filter")
                        )
                })
            })
    })
}

pub(super) fn valid_responses<'a>(
    payload: &Value,
    model: impl Into<ExpectedModel<'a>>,
    require_output: bool,
) -> bool {
    valid_envelope(payload, model, true)
        && valid_responses_usage(payload)
        && !responses_semantic_error(payload)
        && payload.get("object").and_then(Value::as_str) == Some("response")
        && match payload.get("status").and_then(Value::as_str) {
            Some("completed") => true,
            Some("incomplete") => valid_incomplete_details(payload),
            _ => false,
        }
        && match payload.get("output") {
            None => !require_output,
            Some(output) => output.as_array().is_some_and(|items| {
                let mut call_ids = std::collections::HashSet::new();
                items.iter().all(|item| {
                    item.is_object()
                        && !(payload["status"] == "completed" && item["status"] == "in_progress")
                        && item.get("error").is_none_or(Value::is_null)
                        && match item.get("type").and_then(Value::as_str) {
                            Some("message") => {
                                item.get("error").is_none_or(Value::is_null)
                                    && item.get("content").and_then(Value::as_array).is_some_and(
                                        |content| {
                                            content.iter().all(|part| {
                                                part.is_object()
                                                    && part.get("error").is_none_or(Value::is_null)
                                                    && match part
                                                        .get("type")
                                                        .and_then(Value::as_str)
                                                    {
                                                        Some("output_text") => part
                                                            .get("text")
                                                            .is_some_and(Value::is_string),
                                                        Some("refusal") => part
                                                            .get("refusal")
                                                            .is_some_and(Value::is_string),
                                                        _ => false,
                                                    }
                                            })
                                        },
                                    )
                            }
                            Some("function_call") => {
                                valid_function_with_limit(item, 512 * 1024)
                                    && item.get("call_id").and_then(Value::as_str).is_some_and(
                                        |id| {
                                            !id.is_empty()
                                                && id.len() <= 128
                                                && call_ids.insert(id.to_owned())
                                        },
                                    )
                                    && item.get("id").is_none_or(|id| {
                                        id.as_str().is_some_and(|id| id.len() <= 128)
                                    })
                                    && item
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .is_some_and(|name| !name.is_empty() && name.len() <= 256)
                                    && item.get("arguments").is_some_and(Value::is_string)
                            }
                            Some("reasoning") => item.get("summary").is_none_or(|summary| {
                                summary.as_array().is_some_and(|parts| {
                                    parts
                                        .iter()
                                        .all(|part| part.get("text").is_some_and(Value::is_string))
                                })
                            }),
                            _ => false,
                        }
                })
            }),
        }
}

#[cfg(test)]
mod embedding_dimensions_tests {
    use super::*;

    #[test]
    fn requested_dimensions_match_float_and_base64_vectors() {
        for (base64, vector) in [(false, json!([1.0, 2.0])), (true, json!("AACAPwAAAEA="))] {
            let payload = json!({"model":"m", "object":"list", "data":[{"object":"embedding", "index":0, "embedding":vector}]});
            for (dimensions, accepted) in [(None, true), (Some(2), true), (Some(3), false)] {
                let contract = ResponseContract::Embeddings {
                    count: 1,
                    base64,
                    dimensions,
                };
                assert_eq!(
                    contract.valid(&payload, "m", 1),
                    accepted,
                    "base64={base64}, dimensions={dimensions:?}"
                );
            }
        }
    }
}

pub(super) fn valid_responses_usage(payload: &Value) -> bool {
    payload.get("usage").is_none_or(|usage| {
        usage.is_null()
            || usage.as_object().is_some_and(|usage| {
                ["input_tokens", "output_tokens", "total_tokens"]
                    .iter()
                    .all(|key| usage.get(*key).and_then(Value::as_u64).is_some())
            })
    })
}

fn valid_embeddings<'a>(
    payload: &Value,
    model: impl Into<ExpectedModel<'a>>,
    count: usize,
    base64: bool,
    requested_dimensions: Option<u64>,
) -> bool {
    if !valid_envelope(payload, model, true)
        || !payload
            .get("object")
            .is_none_or(|object| object.as_str() == Some("list"))
    {
        return false;
    }
    if let Some(usage) = payload.get("usage") {
        let Some(usage) = usage.as_object() else {
            return false;
        };
        for field in ["prompt_tokens", "total_tokens"] {
            if usage.get(field).and_then(Value::as_u64).is_none() {
                return false;
            }
        }
    }
    let Some(data) = payload.get("data").and_then(Value::as_array) else {
        return false;
    };
    if data.len() != count {
        return false;
    }
    let mut seen = vec![false; count];
    let mut dimensions = None;
    for item in data {
        let Some(index) = item
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|index| usize::try_from(index).ok())
        else {
            return false;
        };
        if index >= count
            || seen[index]
            || !item
                .get("object")
                .is_none_or(|object| object.as_str() == Some("embedding"))
        {
            return false;
        }
        seen[index] = true;
        let length = if base64 {
            let Some(encoded) = item.get("embedding").and_then(Value::as_str) else {
                return false;
            };
            let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded) else {
                return false;
            };
            if bytes.len() % 4 != 0
                || !bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|chunk| f32::from_le_bytes(*chunk).is_finite())
            {
                return false;
            }
            bytes.len() / 4
        } else {
            let Some(vector) = item.get("embedding").and_then(Value::as_array) else {
                return false;
            };
            if !vector
                .iter()
                .all(|number| number.as_f64().is_some_and(f64::is_finite))
            {
                return false;
            }
            vector.len()
        };
        if length == 0
            || dimensions.is_some_and(|previous| previous != length)
            || requested_dimensions
                .is_some_and(|expected| u64::try_from(length).ok() != Some(expected))
        {
            return false;
        }
        dimensions = Some(length);
    }
    true
}

#[cfg(test)]
#[path = "chat_null_tool_calls_test.rs"]
mod chat_null_tool_calls_test;

#[cfg(test)]
mod managed_embedding_usage_contract_tests {
    use super::valid_embeddings;
    use serde_json::json;

    fn response(usage: Option<serde_json::Value>) -> serde_json::Value {
        let mut payload = json!({
            "object": "list",
            "model": "model",
            "data": [{"object": "embedding", "index": 0, "embedding": [0.1, 0.2]}]
        });
        if let Some(usage) = usage {
            payload["usage"] = usage;
        }
        payload
    }

    #[test]
    fn managed_embedding_usage_is_optional_and_validated() {
        assert!(valid_embeddings(&response(None), "model", 1, false, None));
        assert!(valid_embeddings(
            &response(Some(json!({"prompt_tokens": 3, "total_tokens": 4}))),
            "model",
            1,
            false,
            None
        ));

        for malformed in [
            json!("not-an-object"),
            json!({"prompt_tokens": 3}),
            json!({"prompt_tokens": -1, "total_tokens": 4}),
            json!({"prompt_tokens": 3, "total_tokens": -1}),
            json!({"prompt_tokens": 3.5, "total_tokens": 4}),
            json!({"prompt_tokens": 3, "total_tokens": "4"}),
        ] {
            assert!(
                !valid_embeddings(&response(Some(malformed.clone())), "model", 1, false, None),
                "accepted malformed usage: {malformed}"
            );
        }
    }
}

#[cfg(test)]
mod expected_model_tests {
    use super::*;

    fn chat(model: &str) -> Value {
        json!({"model":model,"object":"chat.completion","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"ok"}}]})
    }

    #[test]
    fn cloud_routes_accept_only_exact_or_dated_model_ids() {
        let cloud = ExpectedModel::new("gpt-4o", RouteKind::Cloud);
        assert!(cloud.matches("gpt-4o"));
        assert!(cloud.matches("gpt-4o-2024-08-06"));
        assert!(cloud.matches("gpt-4o-2024-11-20"));
        for wrong in [
            "gpt-4o-mini",
            "gpt-4o-mini-2024-07-18",
            "gpt-4o-2024-08-06-preview",
            "gpt-4o-2024-8-06",
            "gpt-4o-2024-08",
            "gpt-4o-2024-13-01",
            "gpt-4o-2024-11-31",
            "gpt-4o-2025-02-29",
            "gpt-4o-",
            "gpt-4ox",
            "gpt-4",
            "xgpt-4o",
        ] {
            assert!(!cloud.matches(wrong), "incorrectly accepted {wrong}");
        }

        let pinned = ExpectedModel::new("gpt-4o-2024-08-06", RouteKind::Cloud);
        assert!(pinned.matches("gpt-4o-2024-08-06"));
        assert!(!pinned.matches("gpt-4o-2024-08-06-2024-11-20"));
        assert!(!pinned.matches("gpt-4o-2024-11-20"));
    }

    #[test]
    fn non_cloud_routes_stay_exact() {
        for kind in [
            RouteKind::Local,
            RouteKind::Headroom,
            RouteKind::Embedding,
            RouteKind::Systemone,
        ] {
            let expected = ExpectedModel::new("qwen", kind);
            assert!(expected.matches("qwen"));
            assert!(!expected.matches("qwen-2024-08-06"));
        }
    }

    #[test]
    fn a_dated_cloud_response_is_a_valid_body() {
        let cloud = ExpectedModel::new("gpt-4o", RouteKind::Cloud);
        let dated = chat("gpt-4o-2024-08-06");
        assert!(valid_chat(&dated, cloud));
        assert!(ResponseContract::Chat.valid(&dated, cloud, 1));
        assert!(
            !valid_chat(&dated, "gpt-4o"),
            "a local route must reject it"
        );
        assert!(!ResponseContract::Chat.valid(&chat("gpt-3.5-turbo"), cloud, 1));
    }

    #[test]
    fn cloud_responses_and_embeddings_use_the_same_identity_rule() {
        let cloud = ExpectedModel::new("gpt-4o", RouteKind::Cloud);
        let mut response = json!({"model":"gpt-4o-2024-08-06","object":"response","status":"completed",
            "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]});
        assert!(ResponseContract::Responses.valid(&response, cloud, 1));
        assert!(!ResponseContract::Responses.valid(&response, "gpt-4o", 1));
        response["model"] = json!("gpt-4o-mini-2024-07-18");
        assert!(!ResponseContract::Responses.valid(&response, cloud, 1));

        let mut embedding = json!({"model":"text-embedding-3-small","object":"list","data":[{"object":"embedding","index":0,"embedding":[1.0]}]});
        let expected = ExpectedModel::new("text-embedding-3-small", RouteKind::Cloud);
        assert!(valid_embeddings(&embedding, expected, 1, false, None));
        embedding["model"] = json!("text-embedding-3-small-2024");
        assert!(!valid_embeddings(&embedding, expected, 1, false, None));
    }
}
