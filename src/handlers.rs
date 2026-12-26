use super::*;

pub(super) async fn chat(state: State<Arc<Runtime>>, headers: HeaderMap, body: Bytes) -> Response {
    let runtime = state.0.clone();
    let mut selection = None;
    let response = chat_inner(state, headers, body, &mut selection).await;
    model_routing::finish_response(&runtime, selection.as_ref(), response)
}
async fn chat_inner(
    State(runtime): State<Arc<Runtime>>,
    headers: HeaderMap,
    body: Bytes,
    selection: &mut Option<model_routing::Selection>,
) -> Response {
    runtime.requests.fetch_add(1, Ordering::Relaxed);
    let credential = match authorize(&runtime, &headers).await {
        Ok(x) => x,
        Err(e) => {
            runtime.rejects.fetch_add(1, Ordering::Relaxed);
            return e;
        }
    };
    let class = credential.class.clone();
    let matcher = matcher_id(&runtime, &credential, &headers);
    let class_permit = match credential.class_semaphore.clone().try_acquire_owned() {
        Ok(x) => x,
        Err(_) => {
            return json_error(
                StatusCode::TOO_MANY_REQUESTS,
                "class_capacity",
                "Workload capacity exceeded",
            );
        }
    };
    if body.len() > 8 * 1024 * 1024 {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request_too_large",
            "Request body too large",
        );
    }
    let mut request: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "invalid_json", "Invalid JSON"),
    };
    let mut alias_name = match request.get("model").and_then(Value::as_str) {
        Some(x) => x.to_owned(),
        None => return json_error(StatusCode::BAD_REQUEST, "invalid_model", "Missing model"),
    };
    if !credential.aliases.contains(&alias_name) {
        runtime.rejects.fetch_add(1, Ordering::Relaxed);
        return json_error(
            StatusCode::FORBIDDEN,
            "model_not_allowed",
            "Model is not authorized",
        );
    }
    crate::audit::requested_alias(&alias_name);
    crate::audit::input_fingerprint(&request);
    if let Some(target) = match policy_target(
        &runtime,
        &credential,
        &alias_name,
        config::RoutingEndpoint::Chat,
        &request,
        body.len(),
    )
    .await
    {
        Ok(target) => target,
        Err(error) => return error,
    } {
        // Policy inspection validated the flattened view. Preserve the native
        // provider's envelope when projecting the outgoing assistant history.
        if let Err(error) = project_virtual_chat_reasoning(&mut request) {
            runtime.rejects.fetch_add(1, Ordering::Relaxed);
            return json_error(StatusCode::BAD_REQUEST, error.code, error.message);
        }
        alias_name = target.target.clone();
        *selection = Some(target);
        request["model"] = Value::String(alias_name.clone());
    }
    if let Some(endpoint) = runtime
        .policy
        .config
        .copilot
        .model_for_alias(&alias_name)
        .map(|model| model.endpoint)
    {
        if !copilot::eligible(&credential, &runtime.policy.config.copilot) {
            return json_error(
                StatusCode::FORBIDDEN,
                "cloud_not_allowed",
                "Copilot requires explicit workload, model and route permission",
            );
        }
        return copilot::forward(
            runtime,
            credential,
            headers,
            request,
            endpoint,
            class_permit,
        )
        .await;
    }
    if runtime.policy.config.codex.alias.as_ref() == Some(&alias_name) {
        if !codex::eligible(&credential, &runtime.policy.config.codex) {
            return json_error(
                StatusCode::FORBIDDEN,
                "cloud_not_allowed",
                "Codex requires explicit workload, model and route permission",
            );
        }
        return codex::forward(runtime, credential, headers, request, true, class_permit).await;
    }
    let alias = match runtime.policy.config.aliases.get(&alias_name) {
        Some(x) => x,
        None => {
            return json_error(
                StatusCode::NOT_FOUND,
                "model_not_found",
                "Model unavailable",
            );
        }
    };
    if alias.endpoint != Endpoint::Chat {
        return json_error(
            StatusCode::BAD_REQUEST,
            "wrong_endpoint",
            "Model does not support Chat Completions",
        );
    }
    if let Err(error) = project_managed_chat(&mut request) {
        runtime.rejects.fetch_add(1, Ordering::Relaxed);
        return json_error(StatusCode::BAD_REQUEST, error.code, error.message);
    }
    let default_thinking = alias
        .routes
        .iter()
        .filter(|entry| entry.enabled)
        .filter_map(|entry| {
            runtime
                .policy
                .routes
                .iter()
                .find(|r| r.config.name == entry.route)
        })
        .any(|route| route.config.enabled && !route.config.disable_thinking);
    let tokenizer = runtime
        .policy
        .tokenizers
        .get(&alias_name)
        .map(|t| t.as_ref());
    let (stream, _reserve, required_context, needs) =
        match validate_request(&request, alias, tokenizer, default_thinking) {
            Ok(x) => x,
            Err(e) => {
                runtime.rejects.fetch_add(1, Ordering::Relaxed);
                return crate::validation::explain_context_rejection(e, &alias_name);
            }
        };
    if needs.image
        && !alias.routes.iter().any(|entry| {
            entry.enabled
                && (credential.allowed_routes.is_empty()
                    || credential.allowed_routes.contains(&entry.route))
                && runtime.policy.routes.iter().any(|route| {
                    route.config.enabled
                        && route.config.name == entry.route
                        && route.config.capabilities.iter().any(|c| c == "image")
                })
        })
    {
        runtime.rejects.fetch_add(1, Ordering::Relaxed);
        return json_error(
            StatusCode::BAD_REQUEST,
            "unsupported_modality",
            "No authorized image-capable route for this model",
        );
    }
    let affinity_key = match affinity_key(&headers, &credential, &alias_name) {
        Ok(key) => key,
        Err(error) => {
            runtime.rejects.fetch_add(1, Ordering::Relaxed);
            return error;
        }
    };
    strip_tool_call_history_indexes(&mut request);
    let started = Instant::now();
    let class_permit = Arc::new(class_permit);
    let (route_idx, route_permit, prepared) = match forward_validated(
        &runtime,
        &credential,
        &alias_name,
        alias,
        &request,
        stream,
        required_context,
        needs,
        affinity_key.as_ref(),
        started,
        ResponseContract::Chat,
        selection.as_mut(),
        Some(&class_permit),
    )
    .await
    {
        Ok(result) => result,
        Err(error) => return error,
    };
    info!(alias=crate::audit::label(&alias_name),route=crate::audit::label(&runtime.policy.routes[route_idx].config.name),class=crate::audit::label(&class),matcher=matcher.as_deref().map(crate::audit::label),latency_ms=%started.elapsed().as_millis(),"request routed");
    let response = match prepared {
        ValidatedBody::Json(mut payload) => {
            payload["model"] = Value::String(alias_name);
            runtime.route_completions[route_idx].fetch_add(1, Ordering::Relaxed);
            mark_success(&runtime, route_idx);
            drop((route_permit, class_permit));
            return normalized_json(payload);
        }
        ValidatedBody::Stream(response) => response,
    };
    let mut result = Response::new(Body::empty());
    result.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    result
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    result
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    // An abandoned local exchange retains its permits while it drains upstream.
    *result.body_mut() = validated_sse(
        runtime,
        route_idx,
        route_permit,
        class_permit,
        response,
        alias_name,
        false,
    );
    result
}

pub(super) async fn responses(
    state: State<Arc<Runtime>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let runtime = state.0.clone();
    let mut selection = None;
    let response = responses_inner(state, headers, body, &mut selection).await;
    model_routing::finish_response(&runtime, selection.as_ref(), response)
}
async fn responses_inner(
    State(runtime): State<Arc<Runtime>>,
    headers: HeaderMap,
    body: Bytes,
    selection: &mut Option<model_routing::Selection>,
) -> Response {
    runtime.requests.fetch_add(1, Ordering::Relaxed);
    let credential = match authorize(&runtime, &headers).await {
        Ok(value) => value,
        Err(error) => {
            runtime.rejects.fetch_add(1, Ordering::Relaxed);
            return error;
        }
    };
    let class_permit = match credential.class_semaphore.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            return json_error(
                StatusCode::TOO_MANY_REQUESTS,
                "class_capacity",
                "Workload capacity exceeded",
            );
        }
    };
    if body.len() > 8 * 1024 * 1024 {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request_too_large",
            "Request body too large",
        );
    }
    let mut request: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "invalid_json", "Invalid JSON"),
    };
    let mut alias_name = match request.get("model").and_then(Value::as_str) {
        Some(value) => value.to_owned(),
        None => return json_error(StatusCode::BAD_REQUEST, "invalid_model", "Missing model"),
    };
    if !credential.aliases.contains(&alias_name) {
        runtime.rejects.fetch_add(1, Ordering::Relaxed);
        return json_error(
            StatusCode::FORBIDDEN,
            "model_not_allowed",
            "Model is not authorized",
        );
    }
    crate::audit::requested_alias(&alias_name);
    crate::audit::input_fingerprint(&request);
    if let Some(target) = match policy_target(
        &runtime,
        &credential,
        &alias_name,
        config::RoutingEndpoint::Responses,
        &request,
        body.len(),
    )
    .await
    {
        Ok(target) => target,
        Err(error) => return error,
    } {
        alias_name = target.target.clone();
        *selection = Some(target);
        request["model"] = Value::String(alias_name.clone());
    }
    if let Some(endpoint) = runtime
        .policy
        .config
        .copilot
        .model_for_alias(&alias_name)
        .map(|model| model.endpoint)
    {
        if endpoint != config::CopilotEndpoint::Responses
            || !copilot::eligible(&credential, &runtime.policy.config.copilot)
        {
            return json_error(
                StatusCode::FORBIDDEN,
                "cloud_not_allowed",
                "Copilot requires explicit workload, model and route permission",
            );
        }
        return copilot::forward(
            runtime,
            credential,
            headers,
            request,
            endpoint,
            class_permit,
        )
        .await;
    }
    if runtime.policy.config.codex.alias.as_ref() == Some(&alias_name) {
        if !codex::eligible(&credential, &runtime.policy.config.codex) {
            return json_error(
                StatusCode::FORBIDDEN,
                "cloud_not_allowed",
                "Codex requires explicit workload, model and route permission",
            );
        }
        return codex::forward(runtime, credential, headers, request, false, class_permit).await;
    }
    let Some(alias) = runtime.policy.config.aliases.get(&alias_name) else {
        return json_error(
            StatusCode::NOT_FOUND,
            "model_not_found",
            "Model unavailable",
        );
    };
    if alias.endpoint != Endpoint::Chat || !alias.capabilities.iter().any(|c| c == "responses") {
        return json_error(
            StatusCode::BAD_REQUEST,
            "wrong_endpoint",
            "Model does not support /v1/responses",
        );
    }
    if let Err(error) = normalize_extra_body(&mut request, true) {
        runtime.rejects.fetch_add(1, Ordering::Relaxed);
        return error;
    }
    let tool_projection = match crate::responses_compat::prepare_local(&mut request) {
        Ok(report) => {
            if report != Default::default() {
                info!(
                    client_metadata = report.client_metadata,
                    prompt_cache_key = report.prompt_cache_key,
                    reasoning_items_dropped = report.reasoning_items_dropped,
                    custom_tools = report.custom_tools,
                    custom_items = report.custom_items,
                    dropped_tools = report.dropped_tools.join(",").as_str(),
                    dropped_tool_count = report.dropped_tool_count,
                    "local responses compatibility applied"
                );
            }
            report.projection
        }
        Err(error) => {
            runtime.rejects.fetch_add(1, Ordering::Relaxed);
            return error;
        }
    };
    let default_thinking = alias
        .routes
        .iter()
        .filter(|entry| entry.enabled)
        .filter_map(|entry| {
            runtime
                .policy
                .routes
                .iter()
                .find(|route| route.config.name == entry.route)
        })
        .any(|route| route.config.enabled && !route.config.disable_thinking);
    let tokenizer = runtime
        .policy
        .tokenizers
        .get(&alias_name)
        .map(|t| t.as_ref());
    let (
        stream,
        required_context,
        needs_tools,
        needs_responses_json_schema,
        needs_responses_json_object,
    ) = match validate_responses_request(&request, alias, tokenizer, default_thinking) {
        Ok(value) => value,
        Err(error) => {
            runtime.rejects.fetch_add(1, Ordering::Relaxed);
            return crate::validation::explain_context_rejection(error, &alias_name);
        }
    };
    let affinity_key = match affinity_key(&headers, &credential, &alias_name) {
        Ok(value) => value,
        Err(error) => {
            runtime.rejects.fetch_add(1, Ordering::Relaxed);
            return error;
        }
    };
    let started = Instant::now();
    let class_permit = Arc::new(class_permit);
    let (route_idx, route_permit, prepared) = match forward_validated(
        &runtime,
        &credential,
        &alias_name,
        alias,
        &request,
        stream,
        required_context,
        RequestCapabilities {
            tools: needs_tools,
            responses: true,
            responses_json_schema: needs_responses_json_schema,
            responses_json_object: needs_responses_json_object,
            ..Default::default()
        },
        affinity_key.as_ref(),
        started,
        ResponseContract::Responses,
        selection.as_mut(),
        Some(&class_permit),
    )
    .await
    {
        Ok(result) => result,
        Err(error) => return error,
    };
    info!(alias=crate::audit::label(&alias_name),route=crate::audit::label(&runtime.policy.routes[route_idx].config.name),class=crate::audit::label(&credential.class),endpoint="responses",latency_ms=%started.elapsed().as_millis(),"request routed");
    let response = match prepared {
        ValidatedBody::Json(mut payload) => {
            payload["model"] = Value::String(alias_name);
            if let Err(reason) = tool_projection.restore_response(&mut payload) {
                return json_error(StatusCode::BAD_GATEWAY, "invalid_tool_output", reason);
            }
            if let Some(outcome) = responses_json_backend_outcome(&payload) {
                crate::audit::backend(outcome);
            }
            runtime.route_completions[route_idx].fetch_add(1, Ordering::Relaxed);
            mark_success(&runtime, route_idx);
            drop((route_permit, class_permit));
            return normalized_json(payload);
        }
        ValidatedBody::Stream(response) => response,
    };
    let mut result = Response::new(Body::empty());
    result.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    result
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    result
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    *result.body_mut() = crate::sse::validated_sse_with_tools(
        runtime,
        route_idx,
        route_permit,
        class_permit,
        response,
        alias_name,
        true,
        Some(tool_projection),
    );
    result
}

pub(super) async fn embeddings(
    State(runtime): State<Arc<Runtime>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    runtime.requests.fetch_add(1, Ordering::Relaxed);
    let credential = match authorize(&runtime, &headers).await {
        Ok(x) => x,
        Err(e) => {
            runtime.rejects.fetch_add(1, Ordering::Relaxed);
            return e;
        }
    };
    let class_permit = match credential.class_semaphore.clone().try_acquire_owned() {
        Ok(x) => x,
        Err(_) => {
            return json_error(
                StatusCode::TOO_MANY_REQUESTS,
                "class_capacity",
                "Workload capacity exceeded",
            );
        }
    };
    let mut request: Value = match serde_json::from_slice(&body) {
        Ok(x) => x,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "invalid_json", "Invalid JSON"),
    };
    if let Err(error) = normalize_extra_body(&mut request, false) {
        runtime.rejects.fetch_add(1, Ordering::Relaxed);
        return error;
    }
    let Some(object) = request.as_object() else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "JSON object required",
        );
    };
    if !object.iter().all(|(k, v)| {
        ["model", "input", "encoding_format"].contains(&k.as_str())
            || k == "metadata" && v.is_object() && safe_extra_value(v, 0)
            || safe_extra_name(k) && safe_extra_value(v, 0)
    }) || object
        .get("encoding_format")
        .is_some_and(|v| !matches!(v.as_str(), Some("float" | "base64")))
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            "unsupported_parameter",
            "Unsupported embedding parameter",
        );
    }
    let Some(alias_name) = request.get("model").and_then(Value::as_str) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_model", "Missing model");
    };
    if !credential.aliases.iter().any(|a| a == alias_name) {
        return json_error(
            StatusCode::FORBIDDEN,
            "model_not_allowed",
            "Model is not authorized",
        );
    }
    crate::audit::requested_alias(alias_name);
    let Some(alias) = runtime.policy.config.aliases.get(alias_name) else {
        return json_error(
            StatusCode::NOT_FOUND,
            "model_not_found",
            "Model unavailable",
        );
    };
    if alias.endpoint != Endpoint::Embedding {
        return json_error(
            StatusCode::BAD_REQUEST,
            "wrong_endpoint",
            "Model requires /v1/chat/completions",
        );
    }
    let Some(input) = request.get("input") else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_request", "Missing input");
    };
    let audio = input.get("type").and_then(Value::as_str) == Some("input_audio");
    let (input_count, needed) = if audio {
        if !alias
            .capabilities
            .iter()
            .any(|cap| cap == crate::embedding_audio::CAPABILITY)
        {
            return json_error(
                StatusCode::BAD_REQUEST,
                "unsupported_modality",
                "Model does not accept audio embeddings",
            );
        }
        let Some(needed) = crate::embedding_audio::context_tokens(input) else {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_audio_input",
                "Expected one inline 16 kHz mono PCM16 WAV clip of at most 30 seconds",
            );
        };
        (1, needed as u64)
    } else {
        let inputs: Vec<&str> = if let Some(s) = input.as_str() {
            vec![s]
        } else if let Some(a) = input.as_array() {
            if a.is_empty() || a.len() > 128 {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Invalid input array",
                );
            }
            match a.iter().map(Value::as_str).collect::<Option<Vec<_>>>() {
                Some(v) => v,
                None => {
                    return json_error(
                        StatusCode::BAD_REQUEST,
                        "unsupported_modality",
                        "Embedding input must be text",
                    );
                }
            }
        } else {
            return json_error(
                StatusCode::BAD_REQUEST,
                "unsupported_modality",
                "Embedding input must be text",
            );
        };
        if inputs.iter().any(|text| text.is_empty()) {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Embedding input must not contain empty strings",
            );
        }
        (inputs.len(), embedding_batch_context_tokens(&inputs))
    };
    let dimensions = match request.get("dimensions") {
        None => None,
        Some(value) => match value.as_u64().filter(|&n| n > 0) {
            Some(width) => Some(width),
            None => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Embedding dimensions must be a positive integer",
                );
            }
        },
    };
    if needed > alias.context_limit as u64 {
        return json_error(
            StatusCode::BAD_REQUEST,
            "context_length_exceeded",
            "Embedding input exceeds alias context",
        );
    }
    let started = Instant::now();
    let (idx, permit, prepared) = match forward_validated(
        &runtime,
        &credential,
        alias_name,
        alias,
        &request,
        false,
        needed.min(u32::MAX as u64) as u32,
        RequestCapabilities::default(),
        None,
        started,
        ResponseContract::Embeddings {
            count: input_count,
            base64: request.get("encoding_format").and_then(Value::as_str) == Some("base64"),
            dimensions,
        },
        None,
        None,
    )
    .await
    {
        Ok(result) => result,
        Err(error) => return error,
    };
    let ValidatedBody::Json(mut payload) = prepared else {
        unreachable!()
    };
    payload["model"] = Value::String(alias_name.into());
    // The embedding validator tolerates omitted tags, but rejects wrong ones.
    // Supply the required literals only after the rest of the reply is valid.
    if payload.get("object").is_none() {
        payload["object"] = Value::String("list".into());
    }
    for item in payload["data"]
        .as_array_mut()
        .expect("validated embeddings")
    {
        if item.get("object").is_none() {
            item["object"] = Value::String("embedding".into());
        }
    }
    runtime.route_completions[idx].fetch_add(1, Ordering::Relaxed);
    mark_success(&runtime, idx);
    info!(alias=crate::audit::label(alias_name),route=crate::audit::label(&runtime.policy.routes[idx].config.name),class=crate::audit::label(&credential.class),latency_ms=%started.elapsed().as_millis(),"embedding routed");
    drop((permit, class_permit));
    normalized_json(payload)
}

fn responses_json_backend_outcome(payload: &Value) -> Option<&'static str> {
    match payload.get("status").and_then(Value::as_str) {
        Some("incomplete") => Some("incomplete"),
        Some("completed") => Some("complete"),
        _ => None,
    }
}

pub(super) fn normalized_json(payload: Value) -> Response {
    let mut result = Response::new(Body::from(payload.to_string()));
    result.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    result
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    result
}

#[cfg(test)]
mod issue_regression_tests {
    use super::responses_json_backend_outcome;
    use serde_json::json;

    #[test]
    fn incomplete_json_responses_are_not_audited_as_complete() {
        assert_eq!(
            responses_json_backend_outcome(&json!({"status":"incomplete"})),
            Some("incomplete")
        );
        assert_eq!(
            responses_json_backend_outcome(&json!({"status":"completed"})),
            Some("complete")
        );
        assert_eq!(
            responses_json_backend_outcome(&json!({"status":"queued"})),
            None
        );
    }
}
