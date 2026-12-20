use super::*;
use axum::{Json, response::IntoResponse};
use tower::ServiceExt;

const CLIENT_KEY: &str = "synthetic-systemone-router-bearer";
const PRIVATE_KEY: &str = "synthetic-systemone-local-only-key";
const WILDCARD_KEY: &str = "synthetic-systemone-no-route-key";

fn configuration(dir: &Path, address: SocketAddr) -> Value {
    let credentials: Vec<_> = [
        ("approved", CLIENT_KEY, true, json!(["decision-provider"])),
        (
            "local-only",
            PRIVATE_KEY,
            false,
            json!(["decision-provider"]),
        ),
        ("no-route", WILDCARD_KEY, true, json!([])),
    ]
    .iter()
    .map(|(name, key, cloud_allowed, routes)| {
        let file = dir.join(name);
        fs::write(&file, key).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        json!({"name":name,"key_file":file,"class":"decisions","cloud_allowed":cloud_allowed,
            "allowed_routes":routes,"aliases":["decide"],"burst":30})
    })
    .collect();
    json!({
        "bind":"127.0.0.1","listener_mode":"loopback","port":0,"credentials":credentials,
        "routes":[{"name":"decision-provider","kind":"systemone","model":"provider-decider",
            "base_url":format!("http://decider.invalid:{}/v1", address.port()),"private_http_ip":"127.0.0.1",
            "safe_concurrency":1,"context_limit":2048,"adapter_version":"systemone-v1",
            "streaming":false,"enabled":true,"timeout_seconds":1}],
        "aliases":{"decide":{"endpoint":"systemone","context_limit":2048,"streaming":false,
            "routes":[{"route":"decision-provider","priority":1}]}}
    })
}

fn load(config: &Value) -> Result<Policy, String> {
    crate::config::load_parsed(serde_json::from_value(config.clone()).expect("configuration shape"))
}

#[test]
fn systemone_policy_rejects_unsafe_and_non_decision_routes() {
    let dir = tempfile::tempdir().unwrap();
    let base = configuration(dir.path(), "127.0.0.1:3210".parse().unwrap());
    assert!(load(&base).is_ok());
    for (field, value) in [
        ("private_http_ip", Value::Null),
        ("private_http_ip", json!("8.8.8.8")),
        ("base_url", json!("http://127.0.0.2:3210/v1")),
        (
            "base_url",
            json!("http://decider.invalid:3210/v1?path=/different"),
        ),
        ("base_url", json!("http://decider.invalid:3210/arbitrary")),
        ("credential_file", json!("/unused/provider.key")),
        ("kind", json!("local")),
        ("streaming", json!(true)),
        ("capabilities", json!(["responses"])),
    ] {
        let mut candidate = base.clone();
        candidate["routes"][0][field] = value;
        assert!(load(&candidate).is_err(), "{field} accepted");
    }
    let mut candidate = base.clone();
    candidate["aliases"]["decide"]["endpoint"] = json!("chat");
    assert!(load(&candidate).is_err());
    let mut candidate = base.clone();
    candidate["aliases"]["decide"]["routes"][0]["fallback_only"] = json!(true);
    assert!(load(&candidate).is_err());

    let mut https = base;
    https["routes"][0]["base_url"] = json!("https://decider.invalid/v1");
    https["routes"][0]["private_http_ip"] = Value::Null;
    assert!(load(&https).is_ok());
}

async fn invoke(router: &Router, path: &str, key: Option<&str>, body: Value) -> Response {
    invoke_raw(router, path, key, body.to_string()).await
}

async fn invoke_raw(router: &Router, path: &str, key: Option<&str>, body: String) -> Response {
    let mut request = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, "sensitive=client-private")
        .header("x-api-key", "client-header");
    if let Some(key) = key {
        request = request.header(header::AUTHORIZATION, format!("Bearer {key}"));
    }
    router
        .clone()
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires loopback socket permission; explicit HTTP verification"]
async fn decision_stream_deadline_applies_to_the_complete_provider_reply() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut config = configuration(dir.path(), listener.local_addr().unwrap());
    config["routes"][0]["timeout_seconds"] = json!(4);
    config["class_timeout_budgets"] = json!({
        "decisions": {"attempt_seconds": 4, "total_seconds": 5, "first_output_seconds": 1}
    });
    let app = Arc::new(AppState::new(dir.path().join("unused"), load(&config).unwrap()).unwrap());
    let router = Router::new()
        .route("/v1/chat/completions", post(crate::current_chat))
        .route("/v1/responses", post(crate::current_responses))
        .with_state(app.clone())
        .layer(axum::middleware::from_fn(crate::request_logging::correlate));
    let provider = tokio::spawn(async move {
        let routes = Router::new().route(
            "/v1/systemone",
            post(|Json(request): Json<Value>| async move {
                let answer = request["questions"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .next()
                    .unwrap();
                let reply = json!({"answers":{(answer):{"type":"noul","noul":0.9}}});
                let chunks = futures_util::stream::once(async move {
                    tokio::time::sleep(Duration::from_millis(1600)).await;
                    Ok::<_, std::convert::Infallible>(reply.to_string())
                });
                Response::builder()
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from_stream(chunks))
                    .unwrap()
            }),
        );
        axum::serve(listener, routes).await.unwrap();
    });

    for (path, input) in [
        (
            "/v1/chat/completions",
            json!({"messages":[{"role":"user","content":"Decide"}]}),
        ),
        ("/v1/responses", json!({"input":"Decide"})),
    ] {
        let mut request = input;
        request["model"] = json!("decide");
        request["stream"] = json!(true);
        let before = app.current().route_attempts[0].load(Ordering::Relaxed);
        let response = invoke(&router, path, Some(CLIENT_KEY), request).await;
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["code"],
            "first_output_timeout"
        );
        assert_eq!(
            app.current().route_attempts[0].load(Ordering::Relaxed),
            before + 1
        );
    }
    provider.abort();
    assert!(provider.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn unrelated_embedding_passthrough_keeps_managed_intake_on_both_text_endpoints() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = configuration(dir.path(), "127.0.0.1:3210".parse().unwrap());
    let routes = config["routes"].as_array_mut().unwrap();
    routes.extend([
        json!({"name":"managed-route","kind":"local","model":"managed-provider",
            "base_url":"http://127.0.0.1:3210/v1","context_limit":4096,"adapter_version":"fixture",
            "capabilities":["responses"],"safe_concurrency":1,"enabled":true,"timeout_seconds":2}),
        json!({"name":"embedding-route","kind":"embedding","model":"embedding-provider",
            "base_url":"http://127.0.0.1:3210/v1","context_limit":4096,"adapter_version":"fixture",
            "safe_concurrency":1,"enabled":true,"timeout_seconds":2}),
    ]);
    config["aliases"]["managed"] = json!({
        "endpoint":"chat","context_limit":4096,"capabilities":["responses"],
        "routes":[{"route":"managed-route","priority":1}]
    });
    config["aliases"]["embedding-only"] = json!({
        "endpoint":"embedding","context_limit":4096,"passthrough_route":"embedding-route",
        "routes":[{"route":"embedding-route","priority":1}]
    });
    config["credentials"][0]["allowed_routes"] =
        json!(["decision-provider", "managed-route", "embedding-route"]);
    for aliases in [
        json!(["decide", "managed"]),
        json!(["decide", "managed", "embedding-only"]),
    ] {
        config["credentials"][0]["aliases"] = aliases;
        let app =
            Arc::new(AppState::new(dir.path().join("unused"), load(&config).unwrap()).unwrap());
        let router = Router::new()
            .route("/v1/chat/completions", post(crate::current_chat))
            .route("/v1/responses", post(crate::current_responses))
            .with_state(app);
        for (path, input) in [
            (
                "/v1/chat/completions",
                r#""messages":[{"role":"user","content":"Decide"}]"#,
            ),
            ("/v1/responses", r#""input":"Decide""#),
        ] {
            let body = format!(
                r#"{{"padding":"{}",{input},"model":"managed"}}"#,
                "x".repeat(MAX_REQUEST_BYTES + 1024)
            );
            let request = Request::builder()
                .method("POST")
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {CLIENT_KEY}"))
                .body(Body::from(body))
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
            let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
            let error = serde_json::from_slice::<Value>(&bytes).unwrap();
            assert_eq!(
                error["error"]["message"],
                "Unsupported model argument: padding"
            );
        }
    }
}

#[tokio::test]
async fn unusable_decision_grant_preserves_legacy_intake_and_its_own_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = configuration(dir.path(), "127.0.0.1:3210".parse().unwrap());
    config["routes"].as_array_mut().unwrap().push(json!({
        "name":"managed-route","kind":"local","model":"managed-provider",
        "base_url":"http://127.0.0.1:3210/v1","context_limit":4096,"adapter_version":"fixture",
        "capabilities":["responses"],"safe_concurrency":1,"enabled":true,"timeout_seconds":2
    }));
    config["aliases"]["managed"] = json!({
        "endpoint":"chat","context_limit":4096,"capabilities":["responses"],
        "routes":[{"route":"managed-route","priority":1}]
    });
    config["aliases"]["passthrough"] = json!({
        "endpoint":"chat","context_limit":4096,"passthrough_route":"managed-route",
        "routes":[{"route":"managed-route","priority":1}]
    });
    for (index, (aliases, routes)) in [
        (
            json!(["decide", "managed", "passthrough"]),
            json!(["decision-provider", "managed-route"]),
        ),
        (
            json!(["decide", "managed", "passthrough"]),
            json!(["decision-provider", "managed-route"]),
        ),
        (json!(["decide", "managed", "passthrough"]), json!([])),
    ]
    .into_iter()
    .enumerate()
    {
        config["credentials"][index]["aliases"] = aliases;
        config["credentials"][index]["allowed_routes"] = routes;
    }
    let app = Arc::new(AppState::new(dir.path().join("unused"), load(&config).unwrap()).unwrap());
    let router = Router::new()
        .route("/v1/chat/completions", post(crate::current_chat))
        .route("/v1/responses", post(crate::current_responses))
        .with_state(app.clone());

    for (path, input) in [
        (
            "/v1/chat/completions",
            r#""messages":[{"role":"user","content":"Decide"}]"#,
        ),
        ("/v1/responses", r#""input":"Decide""#),
    ] {
        let body = format!(
            r#"{{"padding":"{}",{input},"model":"managed"}}"#,
            "x".repeat(MAX_REQUEST_BYTES + 1024)
        );
        assert_eq!(
            invoke_raw(&router, path, Some(CLIENT_KEY), body.clone())
                .await
                .status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        for (key, refusal) in [
            (PRIVATE_KEY, "cloud_not_allowed"),
            (WILDCARD_KEY, "route_not_allowed"),
        ] {
            let managed = invoke_raw(&router, path, Some(key), body.clone()).await;
            assert_eq!(
                managed.status(),
                StatusCode::BAD_REQUEST,
                "{path}, {refusal}"
            );
            let bytes = to_bytes(managed.into_body(), 4096).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["message"],
                "Unsupported model argument: padding"
            );
            let direct = invoke_raw(
                &router,
                path,
                Some(key),
                format!(r#"{{"model":"decide",{input}}}"#),
            )
            .await;
            assert_eq!(direct.status(), StatusCode::FORBIDDEN, "{path}, {refusal}");
            let bytes = to_bytes(direct.into_body(), 4096).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["code"],
                refusal
            );
        }
    }
    assert_eq!(app.current().route_attempts[0].load(Ordering::Relaxed), 0);
}

#[tokio::test]
#[ignore = "requires loopback socket permission; explicit HTTP verification"]
async fn systemone_dispatch_pins_provider_and_denies_before_egress() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let config = configuration(dir.path(), listener.local_addr().unwrap());
    let app = Arc::new(AppState::new(dir.path().join("unused"), load(&config).unwrap()).unwrap());
    let router = Router::new()
        .route("/v1/systemone", post(dispatch))
        .route("/v1/chat/completions", post(crate::current_chat))
        .with_state(app.clone())
        .layer(axum::middleware::from_fn(crate::request_logging::correlate));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let provider_calls = calls.clone();
    let provider = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route(
                "/v1/systemone",
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let calls = provider_calls.clone();
                    async move {
                        calls.lock().unwrap().push((headers, body.clone()));
                        if body["state"] == "redirect" {
                            return (
                                StatusCode::TEMPORARY_REDIRECT,
                                [(header::LOCATION, "/v1/systemone")],
                            )
                                .into_response();
                        }
                        Json(json!({
                            "answers":{"match":{"type":"noul","noul":0.99}},
                            "usage":{"input_tokens":17,"output_tokens":0}
                        }))
                        .into_response()
                    }
                }),
            ),
        )
        .await
        .unwrap();
    });
    let request = json!({
        "model":"decide","state":"green",
        "questions":{"match":{"type":"noul","instructions":"Is it green?"}}
    });
    for (path, key, status) in [
        ("/v1/systemone", None, StatusCode::UNAUTHORIZED),
        ("/v1/systemone", Some(PRIVATE_KEY), StatusCode::FORBIDDEN),
        ("/v1/systemone", Some(WILDCARD_KEY), StatusCode::FORBIDDEN),
        (
            "/v1/chat/completions",
            Some(CLIENT_KEY),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        assert_eq!(
            invoke(&router, path, key, request.clone()).await.status(),
            status
        );
    }
    let mut disallowed = request.clone();
    disallowed["mode"] = json!("web_grounding");
    assert_eq!(
        invoke(&router, "/v1/systemone", Some(CLIENT_KEY), disallowed)
            .await
            .status(),
        StatusCode::BAD_REQUEST,
    );
    assert!(calls.lock().unwrap().is_empty());

    let response = invoke(&router, "/v1/systemone", Some(CLIENT_KEY), request.clone()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-soulsteads-router-model"], "decide");
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    let reply = serde_json::from_slice::<Value>(&bytes).unwrap();
    assert_eq!(reply["usage"]["output_tokens"], 0);
    assert!(!reply.as_object().unwrap().contains_key("model"));
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let (headers, body) = &calls[0];
        assert!(
            headers[header::HOST]
                .to_str()
                .unwrap()
                .starts_with("decider.invalid:")
        );
        assert!(!headers.contains_key(header::AUTHORIZATION));
        assert!(!headers.contains_key(header::COOKIE));
        assert!(!headers.contains_key("x-api-key"));
        let mut expected = request.clone();
        expected["model"] = json!("provider-decider");
        assert_eq!(*body, expected);
    }

    let mut redirect = request;
    redirect["state"] = json!("redirect");
    assert_eq!(
        invoke(&router, "/v1/systemone", Some(CLIENT_KEY), redirect)
            .await
            .status(),
        StatusCode::BAD_GATEWAY
    );
    assert_eq!(calls.lock().unwrap().len(), 2);
    let runtime = app.current();
    assert_eq!(runtime.route_attempts[0].load(Ordering::Relaxed), 2);
    assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 1);
    provider.abort();
}

#[test]
fn response_requires_correlated_typed_answers_and_observed_usage() {
    let request: DecisionRequest = serde_json::from_value(json!({
        "model":"alias","state":"blue",
        "questions":{
            "b":{"type":"choice","criteria":{"blue":null,"green":null}},
            "s":{"type":"score","criteria":["zero","one"]}
        }
    }))
    .unwrap();
    let reply = json!({
        "answers":{
            "b":{"type":"choice","choice":"blue","confidence":1,"probabilities":{"blue":1,"green":0}},
            "s":{"type":"score","score":0.9,"confidence":0.8,"legend":{"0":"zero","1":"one"},
                "probabilities":{"0":0.1,"1":0.9}}
        }
    });
    assert!(valid_response(&reply, &request, "provider"));
    for (pointer, value) in [
        ("/answers/b/choice", json!("wrong")),
        ("/answers/b/probabilities/blue", json!(2)),
        ("/answers/s/legend/0", json!("different")),
        ("/answers/s/score", json!(2)),
        ("/answers/s/type", json!("noul")),
    ] {
        let mut bad = reply.clone();
        *bad.pointer_mut(pointer).unwrap() = value;
        assert!(!valid_response(&bad, &request, "provider"), "{pointer}");
    }
    let mut bad = reply.clone();
    bad["usage"] = json!({"input_tokens":"unknown"});
    assert!(!valid_response(&bad, &request, "provider"));
    bad = reply;
    bad["model"] = json!("wrong");
    assert!(!valid_response(&bad, &request, "provider"));
}

#[test]
fn noul_accepts_live_nullable_and_single_definition_forms() {
    assert!(valid_question(&json!({
        "type":"noul","instructions":"Is the color green?","criteria":null
    })));
    assert!(valid_question(&json!({
        "type":"noul","criteria":{"true":"The color is green"}
    })));
    assert!(!valid_question(
        &json!({"type":"noul","criteria":{"true":null}})
    ));
    assert!(!valid_question(&json!({
        "type":"noul","instructions":"Is the color green?","criteria":{"other":"Green"}
    })));
}

#[test]
fn duplicate_json_members_are_rejected_at_each_depth() {
    for bad in [
        r#"{"model":"one","model":"two"}"#,
        r#"{"questions":{"one":{"type":"choice","t\u0079pe":"score"}}}"#,
        r#"{"state":[{"name":"first","name":"second"}]}"#,
        r#"{"answers":{"one":{"choice":"low","choice":"high"}}}"#,
        r#"{"usage":{"output_tokens":9000,"output_tokens":0}}"#,
    ] {
        assert!(unique_json(bad.as_bytes()).is_err(), "{bad}");
    }
    let valid = br#"{"state":["{ \"same\": 1, \"same\": 2 }",{"a":true,"n":-1.25},{"a":null}],"usage":{"output_tokens":0}}"#;
    assert_eq!(
        unique_json(valid).unwrap(),
        serde_json::from_slice::<Value>(valid).unwrap()
    );
}

#[test]
fn choice_maximum_tolerance_accepts_ties_and_machine_precision_only() {
    let question = json!({"type":"choice","criteria":{"left":"Left","right":"Right"}});
    let mut answer = json!({
        "type":"choice","choice":"left","confidence":0,
        "probabilities":{"left":0.5,"right":0.5}
    });
    for choice in ["left", "right"] {
        answer["choice"] = json!(choice);
        assert!(valid_answer(&answer, &question));
    }
    answer["choice"] = json!("left");
    answer["probabilities"] = json!({"left":0.5 - f64::EPSILON,"right":0.5 + f64::EPSILON});
    assert!(valid_answer(&answer, &question));
    answer["probabilities"] = json!({"left":0.499999,"right":0.500001});
    assert!(!valid_answer(&answer, &question));
    answer["probabilities"] = json!({"left":0.01,"right":0.99});
    assert!(!valid_answer(&answer, &question));
    assert!(valid_answer(
        &json!({
            "type":"choice","choice":"only","confidence":1,"probabilities":{"only":1}
        }),
        &json!({"type":"choice","criteria":{"only":"Only"}})
    ));
}

#[test]
fn score_requires_the_weighted_rubric_index() {
    let question = json!({"type":"score","criteria":["none","some","all"]});
    let mut answer = json!({
        "type":"score","score":1.6,"confidence":0.1,"legend":{"0":"none","1":"some","2":"all"},
        "probabilities":{"0":0.1,"1":0.2,"2":0.7}
    });
    assert!(valid_answer(&answer, &question));
    answer["score"] = json!(1.6000019);
    assert!(valid_answer(&answer, &question));
    answer["score"] = json!(1.6000021);
    assert!(!valid_answer(&answer, &question));
    answer["score"] = json!(0.01);
    assert!(!valid_answer(&answer, &question));
    assert!(valid_answer(
        &json!({
            "type":"score","score":0,"confidence":1,"legend":{"0":"only"},"probabilities":{"0":1}
        }),
        &json!({"type":"score","criteria":["only"]})
    ));
}
