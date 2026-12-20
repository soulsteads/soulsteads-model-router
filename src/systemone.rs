//! Direct, alias-scoped requests to an operator-configured System One provider.

use super::*;
use axum::{body::to_bytes, extract::Request};
use serde_json::Map;
use upstream::{UpstreamFailure, bounded_body};

pub(super) const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BYTES: usize = 128 * 1024;
pub(super) const MAX_UPLOAD_TIME: Duration = Duration::from_secs(10);

pub(super) fn client(route: &config::Route) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(3));
    if let Some(ip) = route.private_http_ip {
        let url = reqwest::Url::parse(&route.base_url).map_err(|_| "Invalid System One URL")?;
        let host = url.host_str().ok_or("Missing System One host")?;
        let port = url
            .port_or_known_default()
            .ok_or("Missing System One port")?;
        builder = builder.resolve(host, SocketAddr::from((ip, port)));
    } else {
        builder = builder.https_only(true);
    }
    builder
        .build()
        .map_err(|_| "System One HTTP client initialization failed".into())
}

pub(super) fn route_allowed(credential: &config::Credential, alias: &config::Alias) -> bool {
    authorize_route(credential, alias).is_ok()
}

pub(super) fn authorize_route(
    credential: &config::Credential,
    alias: &config::Alias,
) -> Result<(), DecisionError> {
    if !credential.cloud_allowed {
        return Err(DecisionError(
            StatusCode::FORBIDDEN,
            "cloud_not_allowed",
            "External decisions require explicit cloud permission",
        ));
    }
    if !alias
        .routes
        .first()
        .is_some_and(|entry| credential.allowed_routes.contains(&entry.route))
    {
        return Err(DecisionError(
            StatusCode::FORBIDDEN,
            "route_not_allowed",
            "Decision route is not authorized",
        ));
    }
    Ok(())
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DecisionRequest {
    pub(super) model: String,
    pub(super) state: Value,
    pub(super) questions: Map<String, Value>,
}

// Parse every object before key normalization so ambiguous provider evidence
// and ambiguous caller state never become a validated decision.
pub(super) fn unique_json(bytes: &[u8]) -> serde_json::Result<Value> {
    #[derive(serde::Deserialize)]
    #[serde(transparent)]
    struct Unique(#[serde(deserialize_with = "unique_value")] Value);

    fn unique_value<'de, D>(input: D) -> Result<Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Value;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("JSON without duplicate object members")
            }

            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Value, E> {
                Ok(value.into())
            }
            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Value, E> {
                Ok(value.into())
            }
            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Value, E> {
                Ok(value.into())
            }
            fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Value, E> {
                serde_json::Number::from_f64(value)
                    .map(Value::Number)
                    .ok_or_else(|| E::custom("invalid JSON number"))
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Value, E> {
                Ok(value.into())
            }
            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Value, E> {
                Ok(value.into())
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut input: A,
            ) -> Result<Value, A::Error> {
                let mut values = Vec::new();
                while let Some(Unique(value)) = input.next_element()? {
                    values.push(value);
                }
                Ok(Value::Array(values))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut input: A,
            ) -> Result<Value, A::Error> {
                let mut values = Map::new();
                while let Some((key, Unique(value))) = input.next_entry()? {
                    if values.insert(key, value).is_some() {
                        return Err(serde::de::Error::custom("duplicate JSON member"));
                    }
                }
                Ok(Value::Object(values))
            }
        }
        input.deserialize_any(Visitor)
    }
    serde_json::from_slice::<Unique>(bytes).map(|value| value.0)
}

pub(super) fn name(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 128 && !value.chars().any(char::is_control)
}

fn structured_text(value: &Value) -> bool {
    value.is_string() || value.is_object() || value.is_array()
}

// Disallow inline or remote image references as well as explicit provider
// execution modes. Ordinary URL strings may be part of the text being judged.
fn contains_image(value: &Value) -> bool {
    match value {
        Value::Object(obj) => {
            obj.contains_key("image_url")
                || obj.get("type").and_then(Value::as_str) == Some("image_url")
                || obj.values().any(contains_image)
        }
        Value::Array(array) => array.iter().any(contains_image),
        _ => false,
    }
}

fn valid_question(question: &Value) -> bool {
    let Some(question) = question.as_object() else {
        return false;
    };
    let instructions = question.get("instructions");
    let criteria = question.get("criteria");
    if question
        .keys()
        .any(|key| !matches!(key.as_str(), "type" | "instructions" | "criteria"))
        || instructions.is_some_and(|v| !v.is_null() && !structured_text(v))
    {
        return false;
    }
    match question.get("type").and_then(Value::as_str) {
        Some("noul") => {
            let criteria = criteria.filter(|value| !value.is_null());
            let definitions = criteria.and_then(Value::as_object);
            let valid_definitions = definitions.is_some_and(|values| {
                values.iter().all(|(key, value)| {
                    matches!(key.as_str(), "true" | "false")
                        && (value.is_null() || structured_text(value))
                })
            });
            (criteria.is_none() || valid_definitions)
                && (instructions.is_some_and(structured_text)
                    || definitions.is_some_and(|values| values.values().any(structured_text)))
        }
        Some("choice") => criteria.and_then(Value::as_object).is_some_and(|options| {
            (1..=255).contains(&options.len())
                && options
                    .iter()
                    .all(|(key, v)| name(key) && (v.is_null() || structured_text(v)))
        }),
        Some("score") => criteria.and_then(Value::as_array).is_some_and(|levels| {
            (1..=10).contains(&levels.len()) && levels.iter().all(structured_text)
        }),
        _ => false,
    }
}

fn probability(value: &Value) -> bool {
    value.as_f64().is_some_and(|n| (0.0..=1.0).contains(&n))
}

fn probabilities(probabilities: &Value, keys: &Map<String, Value>) -> bool {
    probabilities.as_object().is_some_and(|values| {
        values.len() == keys.len()
            && keys
                .keys()
                .all(|key| values.get(key).is_some_and(probability))
            && (values.values().filter_map(Value::as_f64).sum::<f64>() - 1.0).abs()
                <= DISTRIBUTION_TOLERANCE
    })
}

// The provider emits binary64 values, with exact ties allowed. The small
// tolerances also accommodate portable decimal serialization of weighted scores.
const CHOICE_TOLERANCE: f64 = 8.0 * f64::EPSILON;
const SCORE_TOLERANCE: f64 = 1e-6;
const DISTRIBUTION_TOLERANCE: f64 = 1e-6;

fn maximum_choice(answer: &Value) -> bool {
    let weights = &answer["probabilities"];
    let Some(selected_weight) = answer["choice"]
        .as_str()
        .and_then(|choice| weights[choice].as_f64())
    else {
        return false;
    };
    weights.as_object().is_some_and(|weights| {
        weights
            .values()
            .filter_map(Value::as_f64)
            .all(|weight| weight - selected_weight <= CHOICE_TOLERANCE)
    })
}

fn weighted_score(answer: &Value, max_level: usize) -> bool {
    let expected: f64 = (0..=max_level)
        .map(|level| {
            level as f64
                * answer["probabilities"][level.to_string()]
                    .as_f64()
                    .unwrap_or(0.0)
        })
        .sum();
    answer["score"].as_f64().is_some_and(|score| {
        (0.0..=max_level as f64).contains(&score)
            && (score - expected).abs() <= SCORE_TOLERANCE * max_level.max(1) as f64
    })
}

fn valid_answer(answer: &Value, question: &Value) -> bool {
    if !answer.is_object() || answer["type"] != question["type"] {
        return false;
    }
    let field_count = answer.as_object().map_or(0, Map::len);
    match answer["type"].as_str() {
        Some("noul") => field_count == 2 && probability(&answer["noul"]),
        Some("choice") => question["criteria"].as_object().is_some_and(|options| {
            field_count == 4
                && probability(&answer["confidence"])
                && answer["choice"]
                    .as_str()
                    .is_some_and(|choice| options.contains_key(choice))
                && probabilities(&answer["probabilities"], options)
                && maximum_choice(answer)
        }),
        Some("score") => {
            let Some(levels) = question["criteria"].as_array() else {
                return false;
            };
            let Some(legend) = answer["legend"].as_object() else {
                return false;
            };
            field_count == 5
                && legend.len() == levels.len()
                && levels
                    .iter()
                    .enumerate()
                    .all(|(index, level)| legend.get(&index.to_string()) == Some(level))
                && probability(&answer["confidence"])
                && probabilities(&answer["probabilities"], legend)
                && weighted_score(answer, levels.len() - 1)
        }
        _ => false,
    }
}

fn valid_response(body: &Value, request: &DecisionRequest, model: &str) -> bool {
    body.as_object().is_some_and(|obj| {
        obj.keys()
            .all(|key| matches!(key.as_str(), "answers" | "usage" | "model"))
            && obj
                .get("model")
                .is_none_or(|value| value.as_str() == Some(model))
            && obj.get("usage").is_none_or(|value| {
                value.as_object().is_some_and(|usage| {
                    usage.iter().all(|(key, value)| {
                        matches!(
                            key.as_str(),
                            "input_tokens" | "output_tokens" | "total_tokens" | "sequences"
                        ) && value.as_u64().is_some_and(|n| n <= 1_000_000_000)
                    }) && match (
                        usage.get("input_tokens").and_then(Value::as_u64),
                        usage.get("output_tokens").and_then(Value::as_u64),
                        usage.get("total_tokens").and_then(Value::as_u64),
                    ) {
                        (Some(input), Some(output), Some(total)) => input + output == total,
                        _ => true,
                    }
                })
            })
            && obj
                .get("answers")
                .and_then(Value::as_object)
                .is_some_and(|answers| {
                    answers.len() == request.questions.len()
                        && request.questions.iter().all(|(name, question)| {
                            answers
                                .get(name)
                                .is_some_and(|answer| valid_answer(answer, question))
                        })
                })
    })
}

pub(super) fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case("application/json"))
}

pub(super) fn invalid(message: &'static str) -> Response {
    json_error(StatusCode::BAD_REQUEST, "invalid_decision_request", message)
}

fn timeout() -> Response {
    json_error(
        StatusCode::GATEWAY_TIMEOUT,
        "timeout_budget",
        "Decision request deadline exceeded",
    )
}

pub(super) async fn dispatch(State(app): State<Arc<AppState>>, req: Request) -> Response {
    let runtime = app.current();
    crate::audit::bind(&runtime);
    runtime.requests.fetch_add(1, Ordering::Relaxed);
    let response = dispatch_inner(&runtime, req).await;
    if response.status().is_client_error() {
        runtime.rejects.fetch_add(1, Ordering::Relaxed);
    }
    response
}

async fn dispatch_inner(runtime: &Runtime, req: Request) -> Response {
    let started = Instant::now();
    let credential = match authorize(runtime, req.headers()).await {
        Ok(credential) => credential,
        Err(error) => return error,
    };
    crate::audit::category(&credential.class);
    let Ok(_class_permit) = credential.class_semaphore.clone().try_acquire_owned() else {
        return json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "class_capacity",
            "Workload capacity exceeded",
        );
    };
    if !is_json(req.headers()) {
        return invalid("System One requires application/json");
    }
    let policy = &runtime.policy.config;
    let budget = policy.class_timeout_budgets.get(&credential.class);
    let Some(remaining) = policy.retry_policy.remaining(budget, started) else {
        return timeout();
    };
    let body = match tokio::time::timeout(
        remaining.min(MAX_UPLOAD_TIME),
        to_bytes(req.into_body(), MAX_REQUEST_BYTES),
    )
    .await
    {
        Ok(Ok(body)) => body,
        Ok(Err(_)) => {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request_too_large",
                "Decision request exceeds its byte limit",
            );
        }
        Err(_) => {
            return json_error(
                StatusCode::REQUEST_TIMEOUT,
                "upload_timeout",
                "Decision upload took too long",
            );
        }
    };
    let request: DecisionRequest = match unique_json(&body).and_then(serde_json::from_value) {
        Ok(request) => request,
        Err(_) => return invalid("Expected model, state and questions"),
    };
    let alias_name = request.model.clone();
    let reply = match evaluate(
        runtime,
        &credential,
        &alias_name,
        request,
        body.len(),
        started,
        false,
    )
    .await
    {
        Ok(reply) => reply,
        Err(error) => return error.response(),
    };
    with_alias(handlers::normalized_json(reply), &alias_name)
}

pub(super) fn with_alias(mut response: Response, alias_name: &str) -> Response {
    response.headers_mut().insert(
        "x-soulsteads-router-model",
        HeaderValue::from_str(alias_name).expect("validated alias"),
    );
    response
}

pub(super) struct DecisionError(StatusCode, &'static str, &'static str);

impl DecisionError {
    pub(super) fn response(self) -> Response {
        json_error(self.0, self.1, self.2)
    }
}

pub(super) async fn evaluate(
    runtime: &Runtime,
    credential: &CredentialState,
    alias_name: &str,
    mut request: DecisionRequest,
    original_bytes: usize,
    started: Instant,
    streamed_output: bool,
) -> Result<Value, DecisionError> {
    let policy = &runtime.policy.config;
    let budget = policy.class_timeout_budgets.get(&credential.class);
    if !credential
        .aliases
        .iter()
        .any(|allowed| allowed == alias_name)
    {
        return Err(DecisionError(
            StatusCode::FORBIDDEN,
            "model_not_allowed",
            "Model is not authorized",
        ));
    }
    crate::audit::requested_alias(alias_name);
    let Some(alias) = policy
        .aliases
        .get(alias_name)
        .filter(|alias| alias.endpoint == Endpoint::Systemone)
    else {
        return Err(DecisionError(
            StatusCode::BAD_REQUEST,
            "wrong_endpoint",
            "Model does not support System One",
        ));
    };
    authorize_route(credential, alias)?;
    if original_bytes > alias.context_limit as usize {
        return Err(DecisionError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request_too_large",
            "Decision request exceeds its alias byte limit",
        ));
    }
    if !structured_text(&request.state)
        || contains_image(&request.state)
        || !(1..=4).contains(&request.questions.len())
        || request.questions.iter().any(|(key, question)| {
            !name(key) || !valid_question(question) || contains_image(question)
        })
    {
        return Err(DecisionError(
            StatusCode::BAD_REQUEST,
            "invalid_decision_request",
            "Expected text state and one to four named noul, choice or score questions",
        ));
    }
    let Some((idx, route)) = runtime
        .policy
        .routes
        .iter()
        .enumerate()
        .find(|(_, route)| route.config.enabled && route.config.name == alias.routes[0].route)
    else {
        return Err(DecisionError(
            StatusCode::SERVICE_UNAVAILABLE,
            "route_unavailable",
            "Decision route is unavailable",
        ));
    };
    let Some(client) = &runtime.systemone_clients[idx] else {
        return Err(DecisionError(
            StatusCode::SERVICE_UNAVAILABLE,
            "route_unavailable",
            "Decision route is unavailable",
        ));
    };
    // A provider call is a single attempt. No redirect, fallback, background
    // request or replay sends the caller's state to any other destination.
    let Some(deadline) =
        policy
            .retry_policy
            .attempt_timeout(route.config.timeout_seconds, budget, started)
    else {
        return Err(DecisionError(
            StatusCode::GATEWAY_TIMEOUT,
            "timeout_budget",
            "Decision request deadline exceeded",
        ));
    };
    if runtime.observations.lock().unwrap()[idx]
        .cooldown_until
        .is_some_and(|at| at > Instant::now())
    {
        record_skip(runtime, alias_name, idx, "cooldown");
        return Err(DecisionError(
            StatusCode::SERVICE_UNAVAILABLE,
            "route_unavailable",
            "Decision route is cooling down",
        ));
    }
    let Ok(permit) = runtime.semaphores[idx].clone().try_acquire_owned() else {
        record_skip(runtime, alias_name, idx, "capacity");
        return Err(DecisionError(
            StatusCode::TOO_MANY_REQUESTS,
            "route_capacity",
            "Decision model is at capacity",
        ));
    };
    let selected = SelectedRoute {
        idx,
        permit,
        reason: "only_eligible",
        fallback_reason: None,
    };
    request.model.clone_from(&route.config.model);
    let payload = serde_json::to_vec(&request).expect("serializable decision request");
    if payload.len() > alias.context_limit as usize {
        return Err(DecisionError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request_too_large",
            "Decision request exceeds its alias byte limit",
        ));
    }
    let mut outbound = client
        .post(format!("{}/systemone", route.config.base_url))
        .timeout(deadline)
        .header(header::CONTENT_TYPE, "application/json")
        .body(payload);
    if let Some(key) = route
        .key
        .as_deref()
        .and_then(|key| std::str::from_utf8(key).ok())
    {
        outbound = outbound.bearer_auth(key);
    }
    let outbound = match outbound.build() {
        Ok(request) => request,
        Err(_) => {
            return Err(DecisionError(
                StatusCode::BAD_GATEWAY,
                "decision_upstream_error",
                "Decision provider could not be contacted",
            ));
        }
    };
    crate::audit::route_selection(alias_name, &selected);
    record_attempt(runtime, idx);
    let mut attempt = crate::audit::Attempt::new(runtime, idx);
    let mut status = None;
    let receive = async {
        match client.execute(outbound).await {
            Ok(response) => {
                status = Some(response.status().as_u16());
                if !response.status().is_success() {
                    Err(UpstreamFailure::Rejected(response.status()))
                } else if !is_json(response.headers()) {
                    Err(UpstreamFailure::InvalidBody)
                } else {
                    bounded_body(response, MAX_RESPONSE_BYTES)
                        .await
                        .and_then(|body| {
                            unique_json(&body).map_err(|_| UpstreamFailure::InvalidBody)
                        })
                        .and_then(|reply| {
                            if valid_response(&reply, &request, &route.config.model) {
                                Ok(reply)
                            } else {
                                Err(UpstreamFailure::InvalidBody)
                            }
                        })
                }
            }
            Err(error) if error.is_timeout() => Err(UpstreamFailure::Timeout),
            Err(_) => Err(UpstreamFailure::Transport),
        }
    };
    // The provider is buffered, so only a complete validated reply can start SSE.
    let first_output = budget
        .filter(|_| streamed_output)
        .and_then(|budget| budget.first_output_seconds)
        .map(Duration::from_secs)
        .filter(|first| *first < deadline);
    let result = if let Some(first) = first_output {
        let end = tokio::time::Instant::now() + first;
        match tokio::time::timeout_at(end, receive).await {
            Ok(result) if tokio::time::Instant::now() < end => result,
            _ => Err(UpstreamFailure::FirstOutputTimeout),
        }
    } else {
        receive.await
    };
    match result {
        Ok(reply) => {
            attempt.finish("validated", status);
            crate::audit::observe(&reply, Some("decision"));
            crate::audit::backend("complete");
            runtime.route_completions[idx].fetch_add(1, Ordering::Relaxed);
            mark_success(runtime, idx);
            Ok(reply)
        }
        Err(failure) => {
            attempt.finish(failure.category(), status);
            crate::audit::backend("failed");
            runtime.upstream_errors.fetch_add(1, Ordering::Relaxed);
            if matches!(
                failure,
                UpstreamFailure::Rejected(
                    StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
                )
            ) {
                return Err(DecisionError(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "decision_upstream_rejected",
                    "Decision provider rejected the request",
                ));
            }
            if matches!(failure, UpstreamFailure::FirstOutputTimeout) {
                return Err(DecisionError(
                    StatusCode::GATEWAY_TIMEOUT,
                    "first_output_timeout",
                    "Decision provider did not produce a result by the first-output deadline",
                ));
            }
            mark_failure(runtime, idx);
            if matches!(failure, UpstreamFailure::Timeout) {
                return Err(DecisionError(
                    StatusCode::GATEWAY_TIMEOUT,
                    "decision_upstream_timeout",
                    "Decision provider did not respond by the deadline",
                ));
            }
            Err(DecisionError(
                StatusCode::BAD_GATEWAY,
                "decision_upstream_error",
                "Decision provider did not return a valid result",
            ))
        }
    }
}

#[cfg(test)]
#[path = "systemone_tests.rs"]
mod tests;
