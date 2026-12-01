use super::*;
use std::io::{self, Write};
use tracing::instrument::WithSubscriber;

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Capture {
    fn events(&self) -> Vec<Value> {
        let bytes = self.0.lock().unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        eprintln!("{text}");
        assert!(!text.contains(WORKLOAD_KEY));
        assert!(!text.contains("private task data"));
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

fn audit_fixture(upstream: &Upstream, max_attempts: usize) -> Fixture {
    *upstream.state.decision_usage.lock().unwrap() =
        Some(json!({"prompt_tokens":701,"completion_tokens":103,"total_tokens":804}));
    *upstream.state.target_usage.lock().unwrap() =
        Some(json!({"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}));
    let mut fixture = fixture_with_custom_config(
        upstream,
        json!({"decision_model":"judge","decision_targets":["target"],"decision_timeout_seconds":1}),
        None,
        true,
        |config| {
            config["retry_policy"]["max_attempts"] = json!(max_attempts);
            config["credentials"][0]["requests_per_minute"] = json!(600);
            config["credentials"][0]["burst"] = json!(10);
            config["credentials"][0]["allowed_routes"] =
                json!(["judge-route", "target-primary", "target-backup"]);
            let route = config["routes"][0].clone();
            config["routes"] = json!([route.clone(), route.clone(), route]);
            for (index, name) in ["judge-route", "target-primary", "target-backup"]
                .into_iter()
                .enumerate()
            {
                config["routes"][index]["name"] = json!(name);
                config["routes"][index]["model"] = json!(name);
            }
            config["aliases"]["judge"]["routes"] = json!([{"route":"judge-route","priority":0}]);
            config["aliases"]["target"]["routes"] = json!([
                {"route":"target-primary","priority":0},
                {"route":"target-backup","priority":1}
            ]);
        },
        |_| {},
    );
    fixture.router = fixture
        .router
        .layer(axum::middleware::from_fn(crate::request_logging::correlate));
    fixture
}

async fn audited_request(fixture: &Fixture, model: &str) -> (StatusCode, String) {
    let response = fixture
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::AUTHORIZATION, format!("Bearer {WORKLOAD_KEY}"))
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-request-id", "caller-controlled-id")
                .body(Body::from(json!({
                    "model":model,"messages":[{"role":"user","content":"private task data"}],"max_tokens":16
                }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let request_id = response.headers()["x-request-id"]
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(request_id.len(), 32);
    assert_ne!(request_id, "caller-controlled-id");
    axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    (status, request_id)
}

fn terminal<'event>(events: &'event [Value], request_id: &str) -> &'event Value {
    let terminals: Vec<_> = events
        .iter()
        .filter(|event| {
            event["span"]["request_id"] == request_id
                && matches!(
                    event["fields"]["message"].as_str(),
                    Some("request body completed" | "request handler cancelled")
                )
        })
        .collect();
    assert_eq!(terminals.len(), 1, "one correlated terminal event");
    &terminals[0]["fields"]
}

fn assert_permits(fixture: &Fixture) {
    let runtime = fixture.app.current();
    for semaphore in &runtime.semaphores {
        assert_eq!(semaphore.available_permits(), 1);
    }
    assert_eq!(
        runtime.auth.read().unwrap().credentials["fixture"]
            .class_semaphore
            .available_permits(),
        1
    );
    assert!(crate::audit::CURRENT.try_with(|_| ()).is_err());
}

fn assert_metric(metrics: &str, name: &str, route: &str, extra: &str, value: u64) {
    let expected = format!(
        "soulsteads_router_audit_{name}{{route=\"{route}\",class=\"fixture\",endpoint=\"chat\"{extra}}} {value}"
    );
    assert!(
        metrics.lines().any(|line| line == expected),
        "missing {expected}\n{metrics}"
    );
}

#[tokio::test]
async fn context_rejection_reports_budget_without_dispatch_or_payload() {
    let upstream = decision_upstream().await;
    let fixture = audit_fixture(&upstream, 1);
    let capture = Capture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(move || writer.clone())
        .finish();
    let marker = "fixture content must not be echoed";
    let mut cases = Vec::new();
    async {
        for (uri, request, reserve, reason) in [
            (
                "/v1/chat/completions",
                json!({"model":"target","max_completion_tokens":4096,"messages":[{"role":"user","content":marker}]}),
                4096,
                "input_and_output_exceed_limit",
            ),
            (
                "/v1/responses",
                json!({"model":"target","max_output_tokens":4096,"input":marker}),
                4096,
                "input_and_output_exceed_limit",
            ),
            (
                "/v1/chat/completions",
                json!({"model":"target","max_tokens":4097,"messages":[{"role":"user","content":marker}]}),
                4097,
                "output_reserve_exceeds_limit",
            ),
            (
                "/v1/responses",
                json!({"model":"target","max_output_tokens":4097,"input":marker}),
                4097,
                "output_reserve_exceeds_limit",
            ),
            (
                "/v1/chat/completions",
                json!({"model":"target","max_tokens":0,"messages":[{"role":"user","content":marker}]}),
                0,
                "zero_output_reserve",
            ),
            (
                "/v1/responses",
                json!({"model":"target","max_output_tokens":0,"input":marker}),
                0,
                "zero_output_reserve",
            ),
        ] {
            let response = fixture
                .router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header(header::AUTHORIZATION, format!("Bearer {WORKLOAD_KEY}"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(request.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(!response.headers().contains_key(header::RETRY_AFTER));
            let id = response.headers()["x-request-id"].to_str().unwrap().to_owned();
            let body = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
            assert!(!String::from_utf8_lossy(&body).contains(marker));
            let body: Value = serde_json::from_slice(&body).unwrap();
            let error = &body["error"];
            assert_eq!(error["code"], "context_length_exceeded");
            assert_eq!(error["type"], "invalid_request_error");
            assert_eq!(error["model"], "target", "budget must identify the authorized alias");
            assert_eq!(error["context_limit"], 4096);
            assert_eq!(error["reserved_output_tokens"], reserve);
            assert_eq!(error["reason"], reason);
            let message = error["message"].as_str().unwrap();
            if reserve == 4096 {
                assert!(message.contains("exceeds the context window"));
                let prompt = error["estimated_input_tokens"].as_u64().unwrap();
                assert!(prompt > 0);
                assert_eq!(error["count_method"], "conservative_bytes");
            } else {
                assert_eq!(error.get("estimated_input_tokens"), Some(&Value::Null));
                assert_eq!(error.get("count_method"), Some(&Value::Null));
                if reserve == 0 {
                    assert!(!message.contains("context window"));
                } else {
                    // The client must lower its reserve. Compaction cannot help.
                    assert!(message.contains("Reduce the requested output tokens"));
                    assert!(!message.contains("context window"));
                }
            }
            cases.push((id, error.clone()));
        }
        let (status, invalid_id) = audited_request(&fixture, "not-an-authorized-alias").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let events = capture.events();
        assert!(!serde_json::to_string(&events).unwrap().contains(marker));
        for (id, error) in &cases {
            let audit_fields: Vec<_> = events
                .iter()
                .filter(|event| event["span"]["request_id"] == *id && event["fields"]["message"] == "context admission rejected")
                .map(|event| &event["fields"])
                .collect();
            assert_eq!(audit_fields.len(), 1);
            for field in ["code", "model", "context_limit", "estimated_input_tokens", "reserved_output_tokens", "count_method", "reason"] {
                if error[field].is_null() {
                    assert!(audit_fields[0].get(field).is_none());
                } else {
                    assert_eq!(audit_fields[0][field], error[field], "{field}");
                }
            }
            assert_eq!(terminal(&events, id)["attempts"], 0);
        }
        assert!(!events.iter().any(|event| event["span"]["request_id"] == invalid_id && event["fields"]["message"] == "context admission rejected"));
    }
    .with_subscriber(subscriber)
    .await;
    assert!(upstream.state.requests.lock().unwrap().is_empty());
    assert_permits(&fixture);
}

#[tokio::test]
async fn context_rejection_tokenized_tool_history_preserves_exact_boundary() {
    let upstream = decision_upstream().await;
    let fixture = fixture_with_custom_config(
        &upstream,
        json!({"default_target":"target"}),
        None,
        true,
        |config| {
            config["credentials"][0]["burst"] = json!(10);
            config["aliases"]["target"]["capabilities"] = json!(["text", "tools", "responses"]);
            config["routes"][0]["capabilities"] = json!(["text", "tools", "responses"]);
        },
        |policy| {
            let model = tokenizers::models::wordlevel::WordLevel::builder()
                .vocab([("[UNK]".to_owned(), 0)].into_iter().collect())
                .unk_token("[UNK]".to_owned())
                .build()
                .unwrap();
            policy
                .tokenizers
                .insert("target".to_owned(), Arc::new(Tokenizer::new(model)));
        },
    );
    let mut request = json!({
        "model":"target", "max_tokens":4096, "chat_template_kwargs":{"enable_thinking":false},
        "messages":[
            {"role":"user","content":"Read a synthetic file."},
            {"role":"assistant","content":null,"reasoning_content":"Need the fixture text.","tool_calls":[
                {"id":"call-fixture","type":"function","function":{"name":"read_file","arguments":"{}"}}
            ]},
            {"role":"tool","tool_call_id":"call-fixture","content":"Fixture file text."}
        ],
        "tools":[{"type":"function","function":{"name":"read_file","parameters":{"type":"object"}}}],
        "tool_choice":"auto"
    });
    let send = |request: &Value| {
        fixture.router.clone().oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::AUTHORIZATION, format!("Bearer {WORKLOAD_KEY}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(request.to_string()))
                .unwrap(),
        )
    };
    let error = |response: Response| async move {
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        serde_json::from_slice::<Value>(&body).unwrap()["error"].clone()
    };
    let sizing = error(send(&request).await.unwrap()).await;
    assert_eq!(sizing["count_method"], "tokenizer_estimate");
    let estimate = sizing["estimated_input_tokens"].as_u64().unwrap();
    let limit = sizing["context_limit"].as_u64().unwrap();
    assert!(estimate > 0 && estimate < limit);
    request["max_tokens"] = json!(limit - estimate + 1);
    let overflow = error(send(&request).await.unwrap()).await;
    assert_eq!(overflow["estimated_input_tokens"], estimate);
    assert_eq!(overflow["reserved_output_tokens"], limit - estimate + 1);
    assert_eq!(overflow["code"], "context_length_exceeded");
    assert!(upstream.state.requests.lock().unwrap().is_empty());

    request["max_tokens"] = json!(limit - estimate);
    let accepted = send(&request).await.unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
    {
        let requests = upstream.state.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].1["messages"], request["messages"]);
        assert_eq!(requests[0].1["tools"], request["tools"]);
        assert_eq!(requests[0].1["max_tokens"], request["max_tokens"]);
    }

    request["chat_template_kwargs"]["fixture_option"] = json!(true);
    request["max_tokens"] = json!(limit);
    let fallback = error(send(&request).await.unwrap()).await;
    assert_eq!(fallback["count_method"], "conservative_bytes");
    assert_eq!(upstream.state.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn decision_audit_success_counts_only_target() {
    let upstream = decision_upstream().await;
    let fixture = audit_fixture(&upstream, 1);
    let capture = Capture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(move || writer.clone())
        .finish();
    let (status, request_id) = audited_request(&fixture, "smart")
        .with_subscriber(subscriber)
        .await;
    assert_eq!(status, StatusCode::OK);
    let events = capture.events();
    let fields = terminal(&events, &request_id);
    assert_eq!(
        fields["attempts"], 1,
        "judge inference must not count as a target attempt"
    );
    assert_eq!(fields["retries"], 0);
    assert_eq!(fields["failed_attempts"], 0);
    assert_eq!(fields["outcome"], "success_first_attempt");
    assert_eq!(fields["backend_outcome"], "complete");
    assert_eq!(fields["last_attempt_outcome"], "validated");
    assert_eq!(fields["last_attempt_status"], 200);
    assert_eq!(fields["route"], "target-primary");
    assert_eq!(fields["input_tokens"], 11);
    assert_eq!(fields["output_tokens"], 7);
    assert_eq!(fields["total_tokens"], 18);
    let attempts: Vec<_> = events
        .iter()
        .filter(|event| event["fields"]["message"] == "upstream attempt finished")
        .collect();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0]["span"]["request_id"], request_id);
    assert_eq!(attempts[0]["fields"]["route"], "target-primary");
    assert_eq!(attempts[0]["fields"]["attempt"], 1);
    let runtime = fixture.app.current();
    let metrics = runtime.audit_metrics.render();
    assert!(!metrics.contains("route=\"judge-route\""));
    assert_metric(
        &metrics,
        "attempt_milliseconds_count",
        "target-primary",
        "",
        1,
    );
    assert_metric(
        &metrics,
        "outcomes_total",
        "target-primary",
        ",outcome=\"success_first_attempt\"",
        1,
    );
    assert_metric(
        &metrics,
        "outcomes_total",
        "target-primary",
        ",outcome=\"recovered_after_retry\"",
        0,
    );
    assert_metric(
        &metrics,
        "usage_total_tokens_total",
        "target-primary",
        "",
        18,
    );
    assert_eq!(
        runtime.route_completions[0].load(AtomicOrdering::Relaxed),
        1
    );
    assert_eq!(
        runtime.route_completions[1].load(AtomicOrdering::Relaxed),
        1
    );
    assert_permits(&fixture);
}

#[tokio::test]
async fn decision_audit_missing_target_usage_stays_unknown() {
    let upstream = decision_upstream().await;
    let fixture = audit_fixture(&upstream, 1);
    *upstream.state.target_usage.lock().unwrap() = None;
    let capture = Capture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(move || writer.clone())
        .finish();
    let (status, request_id) = audited_request(&fixture, "smart")
        .with_subscriber(subscriber)
        .await;
    assert_eq!(status, StatusCode::OK);
    let events = capture.events();
    let fields = terminal(&events, &request_id);
    for field in ["input_tokens", "output_tokens", "total_tokens"] {
        assert!(
            fields[field].is_null(),
            "target without usage must not inherit judge {field}: {fields}"
        );
    }
    assert_eq!(fields["attempts"], 1);
    assert_eq!(fields["route"], "target-primary");
    let metrics = fixture.app.current().audit_metrics.render();
    for kind in ["input", "output", "total"] {
        assert_metric(
            &metrics,
            &format!("usage_{kind}_tokens_samples_total"),
            "target-primary",
            "",
            0,
        );
    }
    assert_permits(&fixture);
}

#[tokio::test]
async fn decision_audit_genuine_target_retry_is_preserved() {
    let upstream = decision_upstream().await;
    let fixture = audit_fixture(&upstream, 2);
    *upstream.state.failing_target.lock().unwrap() = Some("target-primary".into());
    let capture = Capture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(move || writer.clone())
        .finish();
    let (status, request_id) = audited_request(&fixture, "smart")
        .with_subscriber(subscriber)
        .await;
    assert_eq!(status, StatusCode::OK);
    let events = capture.events();
    let fields = terminal(&events, &request_id);
    assert_eq!(fields["attempts"], 2);
    assert_eq!(fields["retries"], 1);
    assert_eq!(fields["failed_attempts"], 1);
    assert_eq!(fields["outcome"], "recovered_after_retry");
    assert_eq!(fields["backend_outcome"], "complete");
    assert_eq!(fields["route"], "target-backup");
    assert_eq!(fields["total_tokens"], 18);
    let attempts: Vec<_> = events
        .iter()
        .filter(|event| event["fields"]["message"] == "upstream attempt finished")
        .collect();
    assert_eq!(attempts.len(), 2);
    for (index, event) in attempts.iter().enumerate() {
        assert_eq!(event["span"]["request_id"], request_id);
        assert_eq!(event["fields"]["attempt"], index + 1);
    }
    assert_eq!(attempts[0]["fields"]["http_status"], 502);
    assert_eq!(attempts[1]["fields"]["outcome"], "validated");
    let metrics = fixture.app.current().audit_metrics.render();
    assert!(!metrics.contains("route=\"judge-route\""));
    assert_metric(
        &metrics,
        "attempt_milliseconds_count",
        "target-primary",
        "",
        1,
    );
    assert_metric(
        &metrics,
        "attempt_milliseconds_count",
        "target-backup",
        "",
        1,
    );
    assert_metric(
        &metrics,
        "outcomes_total",
        "target-backup",
        ",outcome=\"recovered_after_retry\"",
        1,
    );
    assert_permits(&fixture);
}

#[tokio::test]
async fn decision_audit_target_failure_is_not_a_retry() {
    let upstream = decision_upstream().await;
    let fixture = audit_fixture(&upstream, 1);
    *upstream.state.failing_target.lock().unwrap() = Some("target-primary".into());
    let capture = Capture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(move || writer.clone())
        .finish();
    let (status, request_id) = audited_request(&fixture, "smart")
        .with_subscriber(subscriber)
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let events = capture.events();
    let fields = terminal(&events, &request_id);
    assert_eq!(fields["attempts"], 1);
    assert_eq!(fields["retries"], 0);
    assert_eq!(fields["failed_attempts"], 1);
    assert_eq!(fields["outcome"], "failed");
    assert_eq!(fields["backend_outcome"], "failed");
    assert_eq!(fields["route"], "target-primary");
    assert!(fields["total_tokens"].is_null());
    let metrics = fixture.app.current().audit_metrics.render();
    assert_metric(
        &metrics,
        "outcomes_total",
        "target-primary",
        ",outcome=\"failed\"",
        1,
    );
    assert_metric(
        &metrics,
        "backend_total",
        "target-primary",
        ",outcome=\"failed\"",
        1,
    );
    assert_permits(&fixture);
}

#[tokio::test]
async fn decision_audit_failures_do_not_claim_target_execution() {
    for mode in ["invalid", "failure", "timeout"] {
        let upstream = decision_upstream().await;
        let fixture = audit_fixture(&upstream, 1);
        match mode {
            "invalid" => *upstream.state.decision_reply.lock().unwrap() = DecisionReply::Malformed,
            "failure" => {
                *upstream.state.decision_status.lock().unwrap() = Some(StatusCode::BAD_GATEWAY)
            }
            _ => *upstream.state.decision_reply.lock().unwrap() = DecisionReply::Timeout,
        }
        let capture = Capture::default();
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(move || writer.clone())
            .finish();
        let (status, request_id) = audited_request(&fixture, "smart")
            .with_subscriber(subscriber)
            .await;
        assert!(status.is_server_error());
        assert_eq!(
            status,
            match mode {
                "invalid" => StatusCode::BAD_GATEWAY,
                "failure" => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::GATEWAY_TIMEOUT,
            }
        );
        let events = capture.events();
        let fields = terminal(&events, &request_id);
        assert_eq!(fields["attempts"], 0, "{mode}");
        assert_eq!(fields["retries"], 0);
        assert_eq!(fields["failed_attempts"], 0);
        assert_eq!(fields["route"], "unselected");
        assert_eq!(fields["backend_outcome"], "unavailable");
        assert!(fields["total_tokens"].is_null());
        assert_eq!(upstream.state.target_calls.load(AtomicOrdering::Relaxed), 0);
        assert_permits(&fixture);
    }
}

#[tokio::test]
async fn decision_audit_cancellation_restores_context_and_permits() {
    let upstream = decision_upstream().await;
    let fixture = audit_fixture(&upstream, 1);
    *upstream.state.decision_reply.lock().unwrap() = DecisionReply::Timeout;
    let capture = Capture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(move || writer.clone())
        .finish();
    let (_, next_request_id) = async {
        {
            let request = audited_request(&fixture, "smart");
            tokio::pin!(request);
            tokio::select! {
                _ = &mut request => panic!("judge must still be in flight"),
                _ = tokio::time::timeout(Duration::from_secs(1), async {
                    while upstream.state.decision_calls.load(AtomicOrdering::Relaxed) == 0 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }) => assert_eq!(upstream.state.decision_calls.load(AtomicOrdering::Relaxed), 1),
            }
        }
        assert_eq!(upstream.state.target_calls.load(AtomicOrdering::Relaxed), 0);
        assert_permits(&fixture);
        audited_request(&fixture, "target").await
    }
    .with_subscriber(subscriber)
    .await;
    let events = capture.events();
    let cancelled: Vec<_> = events
        .iter()
        .filter(|event| event["fields"]["message"] == "request handler cancelled")
        .collect();
    assert_eq!(cancelled.len(), 1);
    let fields = &cancelled[0]["fields"];
    assert_eq!(fields["attempts"], 0);
    assert_eq!(fields["retries"], 0);
    assert_eq!(fields["outcome"], "cancelled");
    assert_eq!(fields["backend_outcome"], "unavailable");
    assert_ne!(cancelled[0]["span"]["request_id"], next_request_id);
    let next = terminal(&events, &next_request_id);
    assert_eq!(next["attempts"], 1);
    assert_eq!(next["outcome"], "success_first_attempt");
    assert_eq!(next["total_tokens"], 18);
    assert_permits(&fixture);
}

#[tokio::test]
async fn decision_record_carries_local_share_and_overhead_fields() {
    let upstream = decision_upstream().await;
    let fixture = audit_fixture(&upstream, 1);
    let capture = Capture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(move || writer.clone())
        .finish();
    let (status, request_id) = audited_request(&fixture, "smart")
        .with_subscriber(subscriber)
        .await;
    assert_eq!(status, StatusCode::OK);
    let events = capture.events();
    let selected: Vec<_> = events
        .iter()
        .filter(|e| {
            e["fields"]["message"] == "routing policy selected"
                && e["span"]["request_id"] == request_id
        })
        .collect();
    assert_eq!(selected.len(), 1, "exactly one decision record per request");
    let fields = &selected[0]["fields"];
    assert_eq!(fields["reason"], "decision");
    assert_eq!(fields["target"], "target");
    assert_eq!(fields["provider_kind"], "local");
    assert_eq!(fields["candidates"], "target");
    assert_eq!(fields["candidate_kinds"], "local");
    assert_eq!(fields["continuation_state"], false);
    assert_eq!(fields["pin_hit"], false);
    assert_eq!(fields["mode"], "active");
    assert!(
        fields["decision_ms"].as_u64().is_some(),
        "overhead is recorded"
    );
    // The same request id joins the terminal record carrying retries, elapsed time and tokens.
    let fields = terminal(&events, &request_id);
    assert!(fields["elapsed_ms"].as_u64().is_some());
    assert_eq!(fields["total_tokens"], 18);
}
