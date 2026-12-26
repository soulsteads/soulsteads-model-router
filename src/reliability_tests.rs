use super::*;

const FIXTURE_KEY: &str = "local-reliability-fixture-key-only";

async fn wait_for_upstream_release(runtime: &Runtime) {
    let permit = tokio::time::timeout(Duration::from_secs(5), runtime.semaphores[0].acquire())
        .await
        .expect("upstream drain must be bounded")
        .expect("route semaphore must stay open");
    drop(permit);
}

async fn assert_local_capacity_quarantined(runtime: &Runtime) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while runtime.local_capacity_quarantine.count(0) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the local transport must settle in quarantine");
    assert_eq!(runtime.local_capacity_quarantine.count(0), 1);
    assert_eq!(runtime.semaphores[0].available_permits(), 0);
}

// A local backend can continue to generate after the downstream client vanishes.
// Keep the upstream response open until the fixture explicitly finishes it.
async fn local_disconnect_keeps_capacity(streaming: bool, first_output_timeout: bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicU64::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    let reply = |content| json!({"model":"fixture","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":content}}]});
    let primary_reply = reply("primary");
    let backend = {
        let (calls, started, finish, primary_reply) = (
            calls.clone(),
            started.clone(),
            finish.clone(),
            primary_reply.clone(),
        );
        axum::Router::new().fallback(axum::routing::post(move || {
            let (calls, started, finish, primary_reply) =
                (calls.clone(), started.clone(), finish.clone(), primary_reply.clone());
            async move {
                if calls.fetch_add(1, Ordering::Relaxed) != 0 {
                    return axum::response::IntoResponse::into_response(axum::Json(primary_reply));
                }
                started.notify_one();
                if !streaming || first_output_timeout {
                    finish.notified().await;
                    return axum::response::IntoResponse::into_response(axum::Json(primary_reply));
                }
                let body = Body::from_stream(async_stream::stream! {
                    yield Ok::<_, std::io::Error>(Bytes::from_static(b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"start\"},\"finish_reason\":null}]}\n\n"));
                    finish.notified().await;
                    yield Ok(Bytes::from_static(b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"));
                });
                axum::response::IntoResponse::into_response(([(header::CONTENT_TYPE,"text/event-stream")],body))
            }
        }))
    };
    let routes = [
        MockRoute {
            address,
            task: tokio::spawn(async move { axum::serve(listener, backend).await.unwrap() }),
            calls,
        },
        mock_route(reply("fallback")).await,
    ];
    let policy = if first_output_timeout {
        json!({"class_timeout_budgets":{"test":{"attempt_seconds":2,"total_seconds":2,"min_retry_seconds":2,"first_output_seconds":1}}})
    } else {
        json!({})
    };
    let (_dir, runtime, headers) = fixture_with_policy(&routes, "chat", policy);
    let class = runtime.auth.read().unwrap().credentials["fixture"]
        .class_semaphore
        .clone();
    let idle_class_capacity = class.available_permits();
    let first = tokio::spawn(invoke(
        runtime.clone(),
        headers.clone(),
        "chat",
        json!({"stream":streaming}),
    ));
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    if first_output_timeout {
        let response = first.await.unwrap();
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    } else if streaming {
        use futures_util::StreamExt;
        let mut body = first.await.unwrap().into_body().into_data_stream();
        let chunk = tokio::time::timeout(Duration::from_secs(2), body.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&chunk).contains("start"));
        drop(body);
    } else {
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
    }
    assert_eq!(
        runtime.semaphores[0].available_permits(),
        0,
        "client disconnect must not free a busy backend slot"
    );
    assert_eq!(class.available_permits(), idle_class_capacity - 1);
    let next = invoke(runtime.clone(), headers.clone(), "chat", json!({})).await;
    assert_eq!(next.status(), StatusCode::OK);
    assert_eq!(routes[0].calls.load(Ordering::Relaxed), 1);
    assert_eq!(routes[1].calls.load(Ordering::Relaxed), 1);
    finish.notify_one();
    let permit = tokio::time::timeout(Duration::from_secs(2), runtime.semaphores[0].acquire())
        .await
        .unwrap()
        .unwrap();
    drop(permit);
    assert_eq!(class.available_permits(), idle_class_capacity);
    let next = invoke(runtime, headers, "chat", json!({})).await;
    assert_eq!(next.status(), StatusCode::OK);
    assert_eq!(routes[0].calls.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn local_stream_disconnect_keeps_capacity_until_upstream_finishes() {
    local_disconnect_keeps_capacity(true, false).await;
}

#[tokio::test]
async fn local_nonstream_disconnect_keeps_capacity_until_upstream_finishes() {
    local_disconnect_keeps_capacity(false, false).await;
}

#[tokio::test]
async fn local_first_output_timeout_keeps_capacity_until_upstream_finishes() {
    local_disconnect_keeps_capacity(true, true).await;
}

async fn local_hard_transport_timeout_does_not_free_unconfirmed_slot(streaming: bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicU64::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    let backend = {
        let (calls, started, finish) = (calls.clone(), started.clone(), finish.clone());
        axum::Router::new().fallback(axum::routing::post(move || {
            let (calls, started, finish) = (calls.clone(), started.clone(), finish.clone());
            async move {
                calls.fetch_add(1, Ordering::Relaxed);
                started.notify_one();
                if !streaming {
                    finish.notified().await;
                    return axum::response::IntoResponse::into_response(axum::Json(json!({
                        "model":"fixture","choices":[managed_contract_choice(0,"late")]
                    })));
                }
                let body = Body::from_stream(async_stream::stream! {
                    yield Ok::<_, std::io::Error>(Bytes::from_static(b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"start\"},\"finish_reason\":null}]}\n\n"));
                    finish.notified().await;
                });
                axum::response::IntoResponse::into_response(([(header::CONTENT_TYPE,"text/event-stream")],body))
            }
        }))
    };
    let routes = [
        MockRoute {
            address,
            task: tokio::spawn(async move { axum::serve(listener, backend).await.unwrap() }),
            calls,
        },
        mock_route(json!({"model":"fixture","choices":[managed_contract_choice(0,"fallback")]}))
            .await,
    ];
    let (_dir, runtime, headers) = fixture(&routes, "chat");
    let class = runtime.auth.read().unwrap().credentials["fixture"]
        .class_semaphore
        .clone();
    let full_class = class.available_permits();
    let request = tokio::spawn(invoke(
        runtime.clone(),
        headers.clone(),
        "chat",
        json!({"stream":streaming}),
    ));
    tokio::time::timeout(Duration::from_secs(1), started.notified())
        .await
        .unwrap();
    if streaming {
        use futures_util::StreamExt;
        let mut body = tokio::time::timeout(Duration::from_secs(1), request)
            .await
            .unwrap()
            .unwrap()
            .into_body()
            .into_data_stream();
        assert!(body.next().await.unwrap().is_ok());
        drop(body);
    } else {
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
    }
    // Cross the real two-second reqwest deadline, not just a caller/output timeout.
    tokio::time::timeout(Duration::from_secs(4), async {
        while class.available_permits() != full_class {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the detached HTTP exchange should have ended at the hard timeout");
    assert_eq!(
        runtime.semaphores[0].available_permits(),
        0,
        "transport timeout is not evidence that the backend stopped"
    );
    let report = status_payload(&runtime);
    assert_eq!(report["routes"]["route-0"]["quarantined"], 1);
    assert_eq!(report["routes"]["route-0"]["active"], 1);
    let reloaded = make_runtime(
        config::load(&_dir.path().join("config.json")).unwrap(),
        Some(&runtime),
    )
    .unwrap();
    assert_eq!(
        status_payload(&reloaded)["routes"]["route-0"]["quarantined"],
        1
    );
    assert_eq!(reloaded.semaphores[0].available_permits(), 0);
    let response = invoke(reloaded, headers, "chat", json!({})).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(routes[0].calls.load(Ordering::Relaxed), 1);
    assert_eq!(routes[1].calls.load(Ordering::Relaxed), 1);
    finish.notify_one();
}

#[tokio::test]
async fn local_nonstream_transport_timeout_does_not_free_unconfirmed_slot() {
    local_hard_transport_timeout_does_not_free_unconfirmed_slot(false).await;
}

#[tokio::test]
async fn local_stream_transport_timeout_does_not_free_unconfirmed_slot() {
    local_hard_transport_timeout_does_not_free_unconfirmed_slot(true).await;
}

#[tokio::test]
async fn local_connection_refusal_does_not_quarantine_a_slot() {
    let fallback = mock_route(json!({
        "model": "fixture", "choices": [managed_contract_choice(0, "fallback")]
    }))
    .await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let routes = [
        MockRoute {
            address,
            task: tokio::spawn(std::future::pending()),
            calls: Arc::new(AtomicU64::new(0)),
        },
        fallback,
    ];
    let (_dir, mut runtime, headers) = fixture(&routes, "chat");
    let client = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    Arc::get_mut(&mut runtime).unwrap().client = client.clone();
    drop(listener);
    let socket_error = tokio::net::TcpStream::connect(address).await.unwrap_err();
    assert_eq!(socket_error.kind(), std::io::ErrorKind::ConnectionRefused);
    let connector_error = client
        .post(format!("http://{address}/v1/chat/completions"))
        .json(&json!({"model": "fixture"}))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .unwrap_err();
    assert!(
        connector_error.is_connect() && !connector_error.is_timeout(),
        "fixture must fail before HTTP dispatch: {connector_error:?}"
    );
    let response = invoke(runtime.clone(), headers, "chat", json!({})).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(routes[1].calls.load(Ordering::Relaxed), 1);
    assert_eq!(runtime.semaphores[0].available_permits(), 1);
    assert_eq!(
        status_payload(&runtime)["routes"]["route-0"]["quarantined"],
        0
    );
}

#[tokio::test]
async fn reported_finish_reason_requires_a_recognized_json_value() {
    let reply = |text, reason: Option<Value>| {
        let mut choice = json!({"index":0,"message":{"role":"assistant","content":text}});
        if let Some(reason) = reason {
            choice["finish_reason"] = reason;
        }
        json!({"model":"fixture","choices":[choice]})
    };
    for reason in [
        None,
        Some(Value::Null),
        Some(json!("unexpected")),
        Some(json!(17)),
    ] {
        let routes = [
            mock_route(reply("primary", reason.clone())).await,
            mock_route(reply("fallback", Some(json!("length")))).await,
        ];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(runtime, headers, "chat", json!({})).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body["choices"][0]["message"]["content"], "fallback",
            "{reason:?}"
        );
        assert_eq!(body["choices"][0]["finish_reason"], "length");
        assert_eq!(routes[0].calls.load(Ordering::Relaxed), 1);
        assert_eq!(routes[1].calls.load(Ordering::Relaxed), 1);
    }
    let routes = [mock_route(reply("invalid", Some(Value::Null))).await];
    let (_dir, runtime, headers) = fixture(&routes, "chat");
    let response = invoke(runtime, headers, "chat", json!({})).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
}

fn managed_contract_choice(index: u64, content: &str) -> Value {
    json!({"index":index,"message":{"role":"assistant","content":content},"finish_reason":"stop"})
}

#[tokio::test]
async fn reported_chat_contract_requires_requested_choice_count() {
    let primary = json!({"model":"fixture","choices":[managed_contract_choice(0, "partial")]});
    let fallback = json!({"model":"fixture","choices":[managed_contract_choice(1, "second"), managed_contract_choice(0, "first")]});
    let routes = [mock_route(primary.clone()).await];
    let (_dir, runtime, headers) = fixture(&routes, "chat");
    let response = invoke(runtime, headers, "chat", json!({})).await;
    assert_eq!(response.status(), StatusCode::OK);

    let routes = [mock_route(primary).await, mock_route(fallback).await];
    let (_dir, runtime, headers) = fixture(&routes, "chat");
    let response = invoke(runtime, headers, "chat", json!({"n":2})).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["choices"].as_array().unwrap().len(), 2);
    assert_eq!(body["choices"][0]["index"], 1);
    assert_eq!(routes[0].calls.load(Ordering::Relaxed), 1);
    assert_eq!(routes[1].calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn reported_chat_contract_requires_exact_choice_indexes() {
    for bad_indexes in [[0, 0], [0, 2]] {
        let primary = json!({"model":"fixture","choices":bad_indexes.map(|i| managed_contract_choice(i, "invalid"))});
        let routes = [mock_route(primary).await];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(runtime, headers, "chat", json!({"n":2})).await;
        assert_eq!(
            response.status(),
            StatusCode::BAD_GATEWAY,
            "{bad_indexes:?}"
        );
    }
}

#[tokio::test]
async fn reported_chat_contract_rejects_invalid_json_usage() {
    let valid = json!({"prompt_tokens":2,"completion_tokens":3,"total_tokens":5,"prompt_tokens_details":{"cached_tokens":1}});
    for invalid in [
        json!({"prompt_tokens":"unknown","completion_tokens":3,"total_tokens":5}),
        json!({"prompt_tokens":2,"completion_tokens":-1,"total_tokens":5}),
        json!({"prompt_tokens":2,"completion_tokens":3}),
        json!([]),
    ] {
        let primary = json!({"model":"fixture","choices":[managed_contract_choice(0,"primary")],"usage":invalid});
        let fallback = json!({"model":"fixture","choices":[managed_contract_choice(0,"fallback")],"usage":valid});
        let routes = [mock_route(primary).await, mock_route(fallback).await];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(runtime, headers, "chat", json!({})).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["usage"], valid);
        assert_eq!(routes[1].calls.load(Ordering::Relaxed), 1);
    }
}

#[tokio::test]
async fn reported_chat_contract_validates_usage_after_sse_output() {
    let good = json!({"prompt_tokens":2,"completion_tokens":0,"total_tokens":2});
    for (usage, accepted) in [
        (good, true),
        (
            json!({"prompt_tokens":"unknown","completion_tokens":0,"total_tokens":2}),
            false,
        ),
        (Value::Null, false),
    ] {
        let bytes = format!(
            "data:{}\n\ndata:{}\n\ndata:[DONE]\n\n",
            json!({"choices":[{"index":0,"delta":{"content":"one"},"finish_reason":"stop"}],"usage":null}),
            json!({"choices":[],"usage":usage})
        );
        let routes = [mock_http(StatusCode::OK,"text/event-stream",Bytes::from(bytes),true).await,
            mock_route(json!({"model":"fixture","choices":[managed_contract_choice(0,"unexpected fallback")]})).await];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(
            runtime,
            headers,
            "chat",
            json!({"stream":true,"stream_options":{"include_usage":true}}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096).await;
        assert_eq!(body.is_ok(), accepted, "{usage}");
        if let Ok(body) = body {
            let text = String::from_utf8_lossy(&body);
            assert!(text.contains("\"completion_tokens\":0"));
            assert!(text.contains("[DONE]"));
        }
        assert_eq!(routes[1].calls.load(Ordering::Relaxed), 0);
    }
}

#[path = "stream_progress_integration_tests.rs"]
mod stream_progress_integration_tests;

#[path = "qualification_load_tests.rs"]
mod qualification_load_tests;

#[tokio::test]
async fn remediation_nonstream_choice_errors_fail_over_without_exposure() {
    for choice in [
        json!({"finish_reason":"stop","error":{"message":"private-upstream-text"},"message":{"content":"ok"}}),
        json!({"finish_reason":"stop","message":{"error":{"message":"private-upstream-text"},"content":"ok"}}),
    ] {
        let routes = vec![
            mock_route(json!({"model":"fixture","choices":[choice]})).await,
            mock_route(json!({"model":"fixture","choices":[{"message":{"content":"safe"},"finish_reason":"stop"}]})).await,
        ];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(runtime.clone(), headers, "chat", json!({})).await;
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("private-upstream-text"));
        assert_eq!(routes[1].calls.load(Ordering::Relaxed), 1);
        assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn remediation_stream_errors_and_premature_done_fail_without_replay() {
    for bytes in [
        "data:{\"choices\":[{\"error\":{\"message\":\"private-upstream-text\"},\"delta\":{}}]}\n\ndata:[DONE]\n\n",
        "data:{\"choices\":[{\"message\":{\"error\":{\"message\":\"private-upstream-text\"}},\"delta\":{}}]}\n\ndata:[DONE]\n\n",
        "data:{\"choices\":[{\"delta\":{\"error\":{\"message\":\"private-upstream-text\"}}}]}\n\ndata:[DONE]\n\n",
        "data:[DONE]\n\n",
        ": comment\n\ndata:[DONE]\n\n",
        "data:{\"choices\":[],\"usage\":{}}\n\ndata:[DONE]\n\n",
    ] {
        let routes = vec![
            mock_http(
                StatusCode::OK,
                "text/event-stream",
                Bytes::from(bytes),
                true,
            )
            .await,
            mock_route(json!({"model":"fixture","choices":[{"message":{"content":"replayed"},"finish_reason":"stop"}]}))
                .await,
        ];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(runtime.clone(), headers, "chat", json!({"stream":true})).await;
        runtime.observations.lock().unwrap()[0].failures = 2;
        let mut stream = response.into_body().into_data_stream();
        let mut failed = false;
        while let Some(chunk) = tokio::time::timeout(Duration::from_millis(500), stream.next())
            .await
            .unwrap()
        {
            match chunk {
                Ok(chunk) => {
                    let text = String::from_utf8_lossy(&chunk);
                    assert!(!text.contains("private-upstream-text"));
                    assert!(!text.contains("[DONE]"));
                }
                Err(error) => {
                    assert!(!error.to_string().contains("private-upstream-text"));
                    failed = true;
                }
            }
        }
        assert!(failed, "{bytes}");
        assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
        assert_eq!(runtime.upstream_errors.load(Ordering::Relaxed), 1);
        assert_eq!(routes[1].calls.load(Ordering::Relaxed), 0);
        assert_local_capacity_quarantined(&runtime).await;
        assert_eq!(
            runtime.auth.read().unwrap().credentials["fixture"]
                .class_semaphore
                .available_permits(),
            8
        );
        let observations = runtime.observations.lock().unwrap();
        assert_eq!(observations[0].failures, 3);
        assert!(observations[0].cooldown_until.is_some());
        assert!(observations[0].served.is_none());
    }
}

#[tokio::test]
async fn managed_chat_finish_reason_rejects_unknown_and_empty_reasons() {
    check_managed_chat_finish_reasons(false).await;
}

#[tokio::test]
async fn managed_chat_finish_reason_rejects_reopened_choices() {
    check_managed_chat_finish_reasons(true).await;
}

async fn check_managed_chat_finish_reasons(reopened: bool) {
    let frame = |choice: Value| {
        format!(
            "data: {}\n\n",
            json!({"model":"fixture", "choices":[choice]})
        )
    };
    for (case, before_rejected, rejected, expect_error) in [
        (
            "unknown",
            None,
            json!({"index":0,"delta":{},"finish_reason":"unknown-reason"}),
            true,
        ),
        (
            "empty",
            None,
            json!({"index":0,"delta":{},"finish_reason":""}),
            true,
        ),
        (
            "wrong type",
            None,
            json!({"index":0,"delta":{},"finish_reason":false}),
            true,
        ),
        (
            "reopened",
            Some("stop"),
            json!({"index":0,"delta":{"content":"late-delta"},"finish_reason":null}),
            true,
        ),
        (
            "finished twice",
            Some("stop"),
            json!({"index":0,"delta":{},"finish_reason":"stop"}),
            true,
        ),
        (
            "stop",
            None,
            json!({"index":0,"delta":{},"finish_reason":"stop"}),
            false,
        ),
        (
            "length",
            None,
            json!({"index":0,"delta":{},"finish_reason":"length"}),
            false,
        ),
        (
            "content_filter",
            None,
            json!({"index":0,"delta":{},"finish_reason":"content_filter"}),
            false,
        ),
    ] {
        if reopened != before_rejected.is_some() {
            continue;
        }
        let first = json!({"index":0,"delta":{"content":"first-delta"},"finish_reason":null});
        let mut upstream = frame(first);
        if let Some(reason) = before_rejected {
            upstream.push_str(&frame(json!({"index":0,"delta":{},"finish_reason":reason})));
        }
        upstream.push_str(&frame(rejected));
        upstream.push_str("data: {\"choices\":[],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":3,\"total_tokens\":5}}\n\ndata: [DONE]\n\n");
        let routes = [
            mock_http(
                StatusCode::OK,
                "text/event-stream",
                Bytes::from(upstream),
                true,
            )
            .await,
            mock_route(json!({"model":"fixture","choices":[{"message":{"content":"replayed"}}]}))
                .await,
        ];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(runtime.clone(), headers, "chat", json!({"stream":true})).await;
        assert_eq!(response.status(), StatusCode::OK, "{case}");
        let mut stream = response.into_body().into_data_stream();
        let mut frames = Vec::new();
        let mut failed = false;
        while let Some(chunk) = tokio::time::timeout(Duration::from_millis(500), stream.next())
            .await
            .unwrap()
        {
            match chunk {
                Ok(chunk) => frames.push(String::from_utf8(chunk.to_vec()).unwrap()),
                Err(_) => failed = true,
            }
        }
        assert!(frames[0].contains("first-delta"), "{case}");
        assert_eq!(failed, expect_error, "{case}");
        assert_eq!(
            frames.iter().any(|frame| frame.contains("[DONE]")),
            !expect_error,
            "{case}"
        );
        assert_eq!(
            frames.len(),
            if expect_error {
                1 + usize::from(before_rejected.is_some())
            } else {
                4
            },
            "{case}"
        );
        assert_eq!(
            runtime.route_completions[0].load(Ordering::Relaxed),
            u64::from(!expect_error)
        );
        assert_eq!(
            runtime.upstream_errors.load(Ordering::Relaxed),
            u64::from(expect_error)
        );
        assert_eq!(routes[1].calls.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn managed_chat_tool_parse_failure_isolated_from_route_health() {
    let error = json!({"error": {
        "object": "error", "type": "malformed_tool_call", "code": 500,
        "param": null, "message": "fixture diagnostic, not downstream content"
    }});
    let mut other_error = error.clone();
    other_error["error"]["type"] = json!("internal_error");
    let mut mixed_frame = error.clone();
    mixed_frame["choices"] = json!([{ "delta": {"content":"not a valid chunk"} }]);
    for (event, request_local) in [(error, true), (other_error, false), (mixed_frame, false)] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let backend = {
            let calls = calls.clone();
            post(move || {
                let call = calls.fetch_add(1, Ordering::Relaxed);
                let event = event.clone();
                async move {
                    let first = json!({"model":"fixture","choices":[{
                        "index":0,"delta":{"content":"prefix"},"finish_reason":null
                    }]});
                    let last = if call == 0 {
                        event
                    } else {
                        json!({"model":"fixture","choices":[{
                            "index":0,"delta":{"content":"recovered"},"finish_reason":"stop"
                        }]})
                    };
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        format!("data: {first}\n\ndata: {last}\n\ndata: [DONE]\n\n"),
                    )
                }
            })
        };
        let app = axum::Router::new().route("/v1/chat/completions", backend);
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let routes = [MockRoute {
            address,
            task,
            calls,
        }];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let streaming = json!({"stream":true});
        let first = invoke(runtime.clone(), headers.clone(), "chat", streaming.clone()).await;
        assert_eq!(first.status(), StatusCode::OK);
        let mut body = first.into_body().into_data_stream();
        assert!(
            body.next()
                .await
                .unwrap()
                .unwrap()
                .windows(6)
                .any(|w| w == b"prefix")
        );
        assert!(
            body.next().await.unwrap().is_err(),
            "failed request must not produce a terminal success frame"
        );
        assert!(body.next().await.is_none());
        assert_eq!(routes[0].calls.load(Ordering::Relaxed), 1, "no replay");
        assert_eq!(runtime.upstream_errors.load(Ordering::Relaxed), 1);
        assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
        // The physical slot stays held until the upstream drain observes EOF.
        let permit = tokio::time::timeout(Duration::from_secs(1), runtime.semaphores[0].acquire())
            .await
            .expect("upstream response was not drained")
            .unwrap();
        drop(permit);
        let next = invoke(runtime.clone(), headers, "chat", streaming).await;
        if request_local {
            assert_eq!(
                next.status(),
                StatusCode::OK,
                "a malformed tool call must not cool the route"
            );
            let body = axum::body::to_bytes(next.into_body(), 4096).await.unwrap();
            let body = std::str::from_utf8(&body).unwrap();
            assert!(body.contains("recovered") && body.contains("[DONE]"));
            assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 1);
            assert_eq!(routes[0].calls.load(Ordering::Relaxed), 2);
        } else {
            assert_eq!(next.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body = axum::body::to_bytes(next.into_body(), 4096).await.unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"]["code"], "no_serving_capacity");
            assert_eq!(routes[0].calls.load(Ordering::Relaxed), 1);
        }
    }
}

#[tokio::test]
async fn remediation_terminal_only_fails() {
    let routes = vec![
        mock_http(
            StatusCode::OK,
            "text/event-stream",
            Bytes::from_static(b"data:[DONE]\n\n"),
            true,
        )
        .await,
    ];
    let (_dir, runtime, headers) = fixture(&routes, "chat");
    let response = invoke(runtime.clone(), headers, "chat", json!({"stream":true})).await;
    assert!(
        axum::body::to_bytes(response.into_body(), 4096)
            .await
            .is_err()
    );
    assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn remediation_choice_bearing_tool_and_length_streams_succeed() {
    for choice in [
        json!({"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_echo","type":"function","function":{"name":"echo","arguments":"{\"error\":\"model-generated\"}"}}]},"finish_reason":"tool_calls"}),
        json!({"index":0,"delta":{},"finish_reason":"length"}),
        json!({"index":0,"delta":{"content":"{\"error\":\"model-generated\"}"},"finish_reason":"stop"}),
    ] {
        let bytes = format!("data:{}\n\ndata:[DONE]\n\n", json!({"choices":[choice]}));
        let routes = vec![
            mock_http(
                StatusCode::OK,
                "text/event-stream",
                Bytes::from(bytes),
                true,
            )
            .await,
        ];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(runtime.clone(), headers, "chat", json!({"stream":true})).await;
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("[DONE]"));
        assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 1);
        assert_eq!(runtime.upstream_errors.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn release_managed_stream_accepts_mixed_case_content_type() {
    for choice in [
        json!({"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_echo","type":"function","function":{"name":"echo","arguments":"{\"error\":\"model-generated\"}"}}]},"finish_reason":"tool_calls"}),
        json!({"index":0,"delta":{},"finish_reason":"length"}),
        json!({"index":0,"delta":{"content":"{\"error\":\"model-generated\"}"},"finish_reason":"stop"}),
    ] {
        let bytes = format!("data:{}\n\ndata:[DONE]\n\n", json!({"choices":[choice]}));
        let routes = vec![
            mock_http(
                StatusCode::OK,
                "Text/Event-Stream; charset=utf-8",
                Bytes::from(bytes),
                true,
            )
            .await,
        ];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(runtime.clone(), headers, "chat", json!({"stream":true})).await;
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("[DONE]"));
        assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 1);
        assert_eq!(runtime.upstream_errors.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn managed_chat_stream_requires_all_requested_choices_before_done() {
    let bytes = format!(
        "data:{}\n\ndata:[DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"content":"one"},"finish_reason":"stop"}]})
    );
    let routes = vec![
        mock_http(
            StatusCode::OK,
            "text/event-stream",
            Bytes::from(bytes),
            true,
        )
        .await,
    ];
    let (_dir, runtime, headers) = fixture(&routes, "chat");
    let response = invoke(runtime, headers, "chat", json!({"stream":true,"n":2})).await;
    let body = axum::body::to_bytes(response.into_body(), 4096).await;
    assert!(body.is_err(), "one choice must not satisfy n=2");
}

struct MockRoute {
    address: SocketAddr,
    task: tokio::task::JoinHandle<()>,
    calls: Arc<AtomicU64>,
}

impl Drop for MockRoute {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn mock_route(payload: Value) -> MockRoute {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicU64::new(0));
    let counter = calls.clone();
    let router = axum::Router::new().fallback(axum::routing::post(move || {
        let payload = payload.clone();
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, Ordering::Relaxed);
            axum::Json(payload)
        }
    }));
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    MockRoute {
        address,
        task,
        calls,
    }
}

fn fixture(routes: &[MockRoute], endpoint: &str) -> (tempfile::TempDir, Arc<Runtime>, HeaderMap) {
    fixture_with_policy(routes, endpoint, json!({}))
}

fn fixture_with_policy(
    routes: &[MockRoute],
    endpoint: &str,
    policy: Value,
) -> (tempfile::TempDir, Arc<Runtime>, HeaderMap) {
    let capabilities = match endpoint {
        "embedding" => json!(["text"]),
        "chat" => json!(["text", "responses", "json_schema"]),
        _ => json!(["text", "responses"]),
    };
    fixture_with_capabilities(routes, endpoint, policy, capabilities)
}

fn fixture_with_capabilities(
    routes: &[MockRoute],
    endpoint: &str,
    policy: Value,
    capabilities: Value,
) -> (tempfile::TempDir, Arc<Runtime>, HeaderMap) {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("fixture.key");
    fs::write(&key, FIXTURE_KEY).unwrap();
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    let route_configs: Vec<_> = routes.iter().enumerate().map(|(index, route)| json!({
        "name":format!("route-{index}"), "kind":if endpoint == "embedding" { "embedding" } else { "local" },
        "base_url":format!("http://{}/v1",route.address), "model":"fixture", "safe_concurrency":1,
        "context_limit":2000, "adapter_version":"mock-v1", "capabilities":capabilities,
        "streaming":endpoint != "embedding", "timeout_seconds":2, "enabled":true
    })).collect();
    let entries: Vec<_> = routes
        .iter()
        .enumerate()
        .map(|(index, _)| json!({"route":format!("route-{index}"),"priority":index}))
        .collect();
    let mut config = json!({"bind":"100.127.255.254","port":14022,"credentials":[{
        "name":"fixture","key_file":key,"aliases":["test"],"class":"test","max_in_flight":8,"burst":100
    }],"routes":route_configs,"aliases":{"test":{
        "endpoint":endpoint,"context_limit":2000,"capabilities":capabilities,
        "streaming":endpoint != "embedding","routes":entries
    }}});
    config
        .as_object_mut()
        .unwrap()
        .extend(policy.as_object().unwrap().clone());
    let path = dir.path().join("config.json");
    fs::write(&path, config.to_string()).unwrap();
    let app = AppState::new(path.clone(), config::load(&path).unwrap()).unwrap();
    let runtime = app.current();
    for observation in runtime.observations.lock().unwrap().iter_mut() {
        observation.status = RouteStatus::Serving;
        observation.checked = Some(Instant::now());
        observation.qualified = Some(Instant::now());
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {FIXTURE_KEY}").parse().unwrap(),
    );
    (dir, runtime, headers)
}

async fn invoke(
    runtime: Arc<Runtime>,
    headers: HeaderMap,
    endpoint: &str,
    extra: Value,
) -> Response {
    let mut request = match endpoint {
        "chat" => {
            json!({"model":"test","messages":[{"role":"user","content":"hello"}],"max_tokens":16})
        }
        "responses" => json!({"model":"test","input":"hello","max_output_tokens":16}),
        _ => json!({"model":"test","input":["one","two"]}),
    };
    request
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let body = Bytes::from(request.to_string());
    match endpoint {
        "chat" => chat(State(runtime), headers, body).await,
        "responses" => responses(State(runtime), headers, body).await,
        _ => embeddings(State(runtime), headers, body).await,
    }
}

#[tokio::test]
async fn cloud_policy_catalog_requires_an_explicit_cloud_grant() {
    let routes = [mock_route(json!({})).await];
    let key = tempfile::NamedTempFile::new().unwrap();
    fs::write(key.path(), FIXTURE_KEY).unwrap();
    for (kind, opt_in, allowed, visible) in [
        (RouteKind::Cloud, false, vec!["route-0"], false),
        (RouteKind::Cloud, true, vec![], false),
        (RouteKind::Cloud, true, vec!["route-0"], true),
        (RouteKind::Local, false, vec![], true),
    ] {
        let (_dir, mut runtime, headers) = fixture_with_policy(
            &routes,
            "chat",
            json!({
                "credentials":[{"name":"fixture","key_file":key.path(),"aliases":["test"],
                    "allowed_routes":allowed,"cloud_allowed":opt_in,"class":"test"}]
            }),
        );
        let policy = &mut Arc::get_mut(&mut runtime).unwrap().policy;
        policy.routes[0].config.kind = kind;
        policy.config.routes[0].kind = kind;
        let response = models(State(runtime), headers).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        let catalog: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            catalog["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|model| model["id"] == "test"),
            visible
        );
        assert_eq!(routes[0].calls.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn managed_cloud_responses_dispatches_statelessly() {
    use axum::response::IntoResponse;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let stores = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(AtomicU64::new(0));
    let backend = {
        let (stores, calls) = (stores.clone(), calls.clone());
        Router::new().route("/v1/responses", post(move |axum::Json(request): axum::Json<Value>| {
            let (stores, calls) = (stores.clone(), calls.clone());
            async move {
                calls.fetch_add(1, Ordering::Relaxed);
                stores.lock().unwrap().push(request.get("store").cloned());
                assert_eq!(request["model"], "fixture");
                let reply = json!({"object":"response","model":"fixture","status":"completed",
                    "output":[{"type":"message","status":"completed","content":[{"type":"output_text","text":"ok"}]}]});
                if request["stream"] == true {
                    let terminal = json!({"type":"response.completed","response":reply});
                    ([(header::CONTENT_TYPE, "text/event-stream")], format!("data: {terminal}\n\n")).into_response()
                } else {
                    axum::Json(reply).into_response()
                }
            }
        }))
    };
    let routes = [MockRoute {
        address,
        task: tokio::spawn(async move { axum::serve(listener, backend).await.unwrap() }),
        calls,
    }];
    let key = tempfile::NamedTempFile::new().unwrap();
    fs::write(key.path(), FIXTURE_KEY).unwrap();
    for kind in [RouteKind::Local, RouteKind::Cloud] {
        let (_dir, mut runtime, headers) = fixture_with_policy(
            &routes,
            "chat",
            json!({
                "credentials":[{"name":"fixture","key_file":key.path(),"aliases":["test"],
                    "allowed_routes":["route-0"],"cloud_allowed":true,"class":"test","max_in_flight":8,"burst":100}]
            }),
        );
        // Exercise managed Cloud dispatch without weakening the production URL
        // restriction or ever constructing a request to a real provider.
        let policy = &mut Arc::get_mut(&mut runtime).unwrap().policy;
        policy.routes[0].config.kind = kind;
        policy.config.routes[0].kind = kind;
        for stream in [false, true] {
            for store in [None, Some(false), Some(true)] {
                let before = routes[0].calls.load(Ordering::Relaxed);
                let attempts = runtime.route_attempts[0].load(Ordering::Relaxed);
                let mut request =
                    json!({"model":"test","input":"hello","max_output_tokens":16,"stream":stream});
                if let Some(store) = store {
                    request["store"] = json!(store);
                }
                let mut request = axum::http::Request::post("/v1/responses")
                    .body(Body::from(request.to_string()))
                    .unwrap();
                *request.headers_mut() = headers.clone();
                let reply = passthrough::dispatch(runtime.clone(), request, "/responses").await;
                let status = reply.status();
                let bytes = axum::body::to_bytes(reply.into_body(), 8192).await.unwrap();
                if store == Some(true) {
                    assert_eq!(status, StatusCode::BAD_REQUEST);
                    let reply: Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(reply["error"]["code"], "unsupported_parameter");
                    assert_eq!(routes[0].calls.load(Ordering::Relaxed), before);
                    assert_eq!(runtime.route_attempts[0].load(Ordering::Relaxed), attempts);
                } else {
                    let body = std::str::from_utf8(&bytes).unwrap();
                    assert_eq!(status, StatusCode::OK, "{body}");
                    assert!(body.contains("\"model\":\"test\""), "{body}");
                    assert_eq!(routes[0].calls.load(Ordering::Relaxed), before + 1);
                    assert_eq!(
                        runtime.route_attempts[0].load(Ordering::Relaxed),
                        attempts + 1
                    );
                    let cloud = kind == RouteKind::Cloud;
                    let expected = if cloud {
                        Some(json!(false))
                    } else {
                        store.map(Value::Bool)
                    };
                    assert_eq!(
                        stores.lock().unwrap().last(),
                        Some(&expected),
                        "cloud={cloud}, stream={stream}, store={store:?}"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn managed_chat_replays_an_indexed_tool_call_from_a_completion() {
    let canonical = json!({
        "id":"call_fixture_0", "type":"function",
        "function":{"name":"lookup_color","arguments":"{\"name\":\"sky\"}"}
    });
    let mut indexed = canonical.clone();
    indexed["index"] = json!(0);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicU64::new(0));
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let backend = {
        let calls = calls.clone();
        let requests = requests.clone();
        let indexed = indexed.clone();
        post(move |axum::Json(request): axum::Json<Value>| {
            let calls = calls.clone();
            let requests = requests.clone();
            let indexed = indexed.clone();
            async move {
                calls.fetch_add(1, Ordering::Relaxed);
                let is_replay = request["messages"]
                    .as_array()
                    .unwrap()
                    .last()
                    .is_some_and(|message| message["role"] == "tool");
                requests.lock().unwrap().push(request);
                let choice = if is_replay {
                    json!({"finish_reason":"stop","message":{"role":"assistant","content":"Sky is blue."}})
                } else {
                    json!({"finish_reason":"tool_calls","message":{"role":"assistant",
                        "content":null,"tool_calls":[indexed]}})
                };
                axum::Json(json!({"model":"fixture","choices":[choice]}))
            }
        })
    };
    let app = axum::Router::new().route("/v1/chat/completions", backend);
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let routes = [MockRoute {
        address,
        task,
        calls,
    }];
    let (_dir, runtime, headers) =
        fixture_with_capabilities(&routes, "chat", json!({}), json!(["text", "tools"]));
    let first = invoke(
        runtime.clone(),
        headers.clone(),
        "chat",
        json!({
            "stream":false,
            "tools":[{"type":"function","function":{"name":"lookup_color",
                "parameters":{"type":"object","properties":{"name":{"type":"string"}}}}}],
            "tool_choice":{"type":"function","function":{"name":"lookup_color"}}
        }),
    )
    .await;
    assert_eq!(first.status(), StatusCode::OK);
    let first: Value =
        serde_json::from_slice(&axum::body::to_bytes(first.into_body(), 4096).await.unwrap())
            .unwrap();
    assert_eq!(first["choices"][0]["finish_reason"], "tool_calls");
    let emitted = first["choices"][0]["message"]["tool_calls"][0].clone();
    assert_eq!(
        emitted, indexed,
        "The first request really emitted the provider index"
    );
    let history = |call: Value| {
        json!([
            {"role":"user","content":"What color is the sky?"},
            {"role":"assistant","content":null,"tool_calls":[call]},
            {"role":"tool","tool_call_id":"call_fixture_0","content":"blue"}
        ])
    };
    for call in [emitted, canonical.clone()] {
        let reply = invoke(
            runtime.clone(),
            headers.clone(),
            "chat",
            json!({"stream":false,"messages":history(call)}),
        )
        .await;
        let status = reply.status();
        let bytes = axum::body::to_bytes(reply.into_body(), 4096).await.unwrap();
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        let reply: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(reply["choices"][0]["message"]["content"], "Sky is blue.");
    }
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[0]["tool_choice"]["function"]["name"],
            "lookup_color"
        );
        assert_eq!(requests[1]["messages"], history(canonical.clone()));
        assert_eq!(requests[2]["messages"], history(canonical.clone()));
    }
    let mut invalid_histories = vec![];
    for patch in [
        json!({"index":-1}),
        json!({"index":"0"}),
        json!({"index":0.5}),
        json!({"index":128}),
        json!({"extension":0}),
        json!({"id":""}),
        json!({"type":"custom"}),
        json!({"function":{"name":"not a valid name","arguments":"{}"}}),
        json!({"function":{"name":"lookup_color","arguments":{}}}),
    ] {
        let mut call = canonical.clone();
        call.as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        invalid_histories.push(history(call));
    }
    let mut wrong_role = history(canonical.clone());
    wrong_role[1]["role"] = json!("user");
    invalid_histories.push(wrong_role);
    let mut missing_result_id = history(canonical.clone());
    missing_result_id[2]["tool_call_id"] = json!("");
    invalid_histories.push(missing_result_id);
    for invalid in invalid_histories {
        let response = invoke(
            runtime.clone(),
            headers.clone(),
            "chat",
            json!({"messages":invalid}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{invalid}");
    }
    let (_no_tools_dir, no_tools, no_tools_headers) = fixture(&routes, "chat");
    let denied = invoke(
        no_tools,
        no_tools_headers,
        "chat",
        json!({"messages":history(indexed)}),
    )
    .await;
    assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
    assert!(
        String::from_utf8_lossy(
            &axum::body::to_bytes(denied.into_body(), 4096)
                .await
                .unwrap()
        )
        .contains("tools are unsupported for this alias")
    );
    assert_eq!(routes[0].calls.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn managed_responses_completed_output_json_rejects_in_progress_items() {
    let item = |status| {
        json!({"type":"message","role":"assistant","status":status,
        "content":[{"type":"output_text","text":"fixture text","annotations":[]}]})
    };
    let reply = |status| {
        json!({"object":"response","model":"fixture","status":"completed",
        "output":[item("completed"), item(status)]})
    };
    let routes = [
        mock_route(reply("in_progress")).await,
        mock_route(reply("completed")).await,
    ];
    let (_dir, runtime, headers) = fixture(&routes, "chat");
    let response = invoke(runtime.clone(), headers, "responses", json!({})).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["output"][1]["status"], "completed");
    assert_eq!(routes[0].calls.load(Ordering::Relaxed), 1);
    assert_eq!(routes[1].calls.load(Ordering::Relaxed), 1);
    assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
    assert_eq!(runtime.route_completions[1].load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn managed_responses_completed_output_sse_rejects_in_progress_terminal_items() {
    let item = |status| {
        json!({"id":"msg_fixture","type":"message","role":"assistant","status":status,
        "content":[{"type":"output_text","text":"fixture text","annotations":[]}]})
    };
    for (response_status, item_status, valid) in [
        ("completed", "in_progress", false),
        ("completed", "completed", true),
    ] {
        let added = json!({"type":"response.output_item.added", "output_index":0,
            "item":item("in_progress")});
        let terminal = json!({"type":format!("response.{response_status}"),"response":{
            "object":"response","model":"fixture","status":response_status,"output":[item(item_status)]}});
        let upstream = format!("data: {added}\n\ndata: {terminal}\n\n");
        let routes = [
            mock_http(
                StatusCode::OK,
                "text/event-stream",
                Bytes::from(upstream),
                true,
            )
            .await,
            mock_route(
                json!({"object":"response","model":"fixture","status":"completed","output":[]}),
            )
            .await,
        ];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(
            runtime.clone(),
            headers,
            "responses",
            json!({"stream":true}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut stream = response.into_body().into_data_stream();
        let mut text = String::new();
        let mut errors = 0;
        while let Some(chunk) = tokio::time::timeout(Duration::from_millis(500), stream.next())
            .await
            .unwrap()
        {
            match chunk {
                Ok(chunk) => text.push_str(std::str::from_utf8(&chunk).unwrap()),
                Err(_) => errors += 1,
            }
        }
        assert!(text.contains("response.output_item.added") && text.contains("in_progress"));
        assert_eq!(errors, u64::from(!valid), "{item_status}");
        assert_eq!(text.contains("response.completed"), valid);
        assert_eq!(
            runtime.route_completions[0].load(Ordering::Relaxed),
            u64::from(valid)
        );
        assert_eq!(runtime.upstream_errors.load(Ordering::Relaxed), errors);
        assert_eq!(routes[1].calls.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn malformed_nonstream_is_safe_and_not_a_success() {
    for payload in [
        json!({"error":{"message":"private-upstream-text"},"model":"wrong"}),
        json!(7),
        json!({"model":"wrong","choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}),
        json!({"model":"fixture","choices":[]}),
    ] {
        let routes = vec![mock_route(payload).await];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(runtime.clone(), headers, "chat", json!({})).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("private-upstream-text"));
        assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
        assert_eq!(runtime.upstream_errors.load(Ordering::Relaxed), 1);
    }
}

#[tokio::test]
async fn managed_chat_round_trips_structured_output_refusals() {
    let refusal = json!({"role":"assistant","refusal":"I don't have access to that record."});
    let mut null_content = refusal.clone();
    null_content["content"] = Value::Null;
    let refusals = [refusal, null_content];
    let replies = refusals.clone().map(|message| {
        json!({"model":"fixture","choices":[{"index":0,"message":message,"finish_reason":"stop"}]})
    });
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = requests.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = axum::Router::new().fallback(axum::routing::post(
        move |axum::Json(body): axum::Json<Value>| {
            let mut seen = seen.lock().unwrap();
            let reply = replies[seen.len() / 2].clone();
            seen.push(body);
            std::future::ready(axum::Json(reply))
        },
    ));
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let routes = [MockRoute {
        address,
        task,
        calls: Arc::new(AtomicU64::new(0)),
    }];
    let (_dir, runtime, headers) = fixture(&routes, "chat");
    let format = json!({"type":"json_schema","json_schema":{
        "name":"record","strict":true,
        "schema":{"type":"object","properties":{"name":{"type":"string"}},
                  "required":["name"],"additionalProperties":false}
    }});
    for (i, refusal) in refusals.iter().enumerate() {
        let first = invoke(
            runtime.clone(),
            headers.clone(),
            "chat",
            json!({"response_format":format}),
        )
        .await;
        let status = first.status();
        let body = axum::body::to_bytes(first.into_body(), 4096).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let body: Value = serde_json::from_slice(&body).unwrap();
        let history = &body["choices"][0]["message"];
        assert_eq!(history, refusal);
        let next = invoke(
            runtime.clone(),
            headers.clone(),
            "chat",
            json!({"response_format":format,"messages":[
                {"role":"user","content":"Show my record"}, history,
                {"role":"user","content":"How can I request access?"}
            ]}),
        )
        .await;
        let status = next.status();
        let body = axum::body::to_bytes(next.into_body(), 4096).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let requests = requests.lock().unwrap();
        assert_eq!(requests[i * 2]["response_format"], format);
        assert_eq!(requests[i * 2 + 1]["messages"][1], *history);
    }
    for message in [
        json!({"role":"user","content":"hello","refusal":"wrong role"}),
        json!({"role":"assistant","content":"hello","refusal":42}),
        json!({"role":"assistant","refusal":""}),
    ] {
        let next = invoke(
            runtime.clone(),
            headers.clone(),
            "chat",
            json!({"messages":[message]}),
        )
        .await;
        assert_eq!(next.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(requests.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn managed_chat_preserves_content_filtered_terminal_replies_without_text() {
    for message in [
        json!({"role":"assistant","content":null}),
        json!({"role":"assistant"}),
    ] {
        let routes = [
            mock_route(json!({"model":"fixture","choices":[{
                "index":0,"message":message,"finish_reason":"content_filter"
            }]}))
            .await,
            mock_route(json!({"model":"fixture","choices":[{
                "index":0,"message":{"role":"assistant","content":"Fallback reply"},
                "finish_reason":"stop"
            }]}))
            .await,
        ];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(runtime, headers, "chat", json!({})).await;
        assert_eq!(response.status(), StatusCode::OK, "case: {message}");
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            body["choices"][0]["finish_reason"], "content_filter",
            "case: {message}"
        );
        assert_eq!(body["choices"][0]["message"], message);
        assert_eq!(routes[0].calls.load(Ordering::SeqCst), 1);
        assert_eq!(routes[1].calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn managed_chat_invalid_refusal_replies_fail_over() {
    for message in [
        json!({"role":"assistant"}),
        json!({"role":"assistant","content":null}),
        json!({"role":"assistant","content":null,"refusal":null}),
        json!({"role":"assistant","refusal":" "}),
        json!({"role":"assistant","content":"text","refusal":42}),
    ] {
        let reply = |message| json!({"model":"fixture","choices":[{"index":0,"message":message,"finish_reason":"stop"}]});
        let fallback = json!({"role":"assistant","content":"Fallback reply","refusal":null});
        let routes = [
            mock_route(reply(message.clone())).await,
            mock_route(reply(fallback.clone())).await,
        ];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(runtime, headers, "chat", json!({})).await;
        assert_eq!(response.status(), StatusCode::OK, "case: {message}");
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["choices"][0]["message"], fallback, "case: {message}");
        assert_eq!(routes[0].calls.load(Ordering::SeqCst), 1);
        assert_eq!(routes[1].calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn malformed_nonstream_fails_over_before_alias_normalization() {
    let valid = json!({"model":"fixture","choices":[{"message":{"content":null,"tool_calls":[{"id":"call","type":"function","function":{"name":"echo","arguments":"{}"}}]},"finish_reason":"tool_calls"}]});
    let routes = vec![mock_route(json!(7)).await, mock_route(valid).await];
    let (_dir, runtime, headers) = fixture(&routes, "chat");
    let response = invoke(runtime.clone(), headers, "chat", json!({})).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["model"],
        "test"
    );
    assert_eq!(routes[1].calls.load(Ordering::Relaxed), 1);
    assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn managed_responses_replays_assistant_output_with_logprobs() {
    let part = json!({"type":"output_text","text":"a","annotations":[],"logprobs":[
        {"token":"a","bytes":[97],"logprob":-0.1,"top_logprobs":[{"token":"a","bytes":[97],"logprob":-0.1}]}
    ]});
    let routes = [mock_route(
        json!({"object":"response","model":"fixture","status":"completed",
        "output":[{"type":"message","role":"assistant","content":[part]}]}),
    )
    .await];
    let (_dir, runtime, headers) = fixture(&routes, "chat");
    let first = invoke(
        runtime.clone(),
        headers.clone(),
        "responses",
        json!({"store":false}),
    )
    .await;
    assert_eq!(first.status(), StatusCode::OK);
    let data = axum::body::to_bytes(first.into_body(), 4096).await.unwrap();
    let response: Value = serde_json::from_slice(&data).unwrap();
    let history = &response["output"][0];
    assert_eq!(history["content"][0], part);
    let next = invoke(
        runtime.clone(),
        headers.clone(),
        "responses",
        json!({"store":false,
        "input":[history,{"role":"user","content":"Continue"}]}),
    )
    .await;
    assert_eq!(next.status(), StatusCode::OK);
    for (field, invalid) in [
        ("bytes", json!([256])),
        ("logprob", json!("-0.1")),
        ("top_logprobs", json!({})),
    ] {
        let mut history = history.clone();
        history["content"][0]["logprobs"][0][field] = invalid;
        let next = invoke(
            runtime.clone(),
            headers.clone(),
            "responses",
            json!({"input":[history]}),
        )
        .await;
        assert_eq!(next.status(), StatusCode::BAD_REQUEST, "{field}");
    }
    let mut part = part;
    part["type"] = json!("input_text");
    let next = invoke(
        runtime,
        headers,
        "responses",
        json!({"input":[{"role":"user","content":[part]}]}),
    )
    .await;
    assert_eq!(next.status(), StatusCode::BAD_REQUEST);
    assert_eq!(routes[0].calls.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn responses_and_embeddings_reject_invalid_envelopes() {
    for (endpoint, payload) in [
        (
            "responses",
            json!({"object":"response","model":"fixture","status":"failed","output":[],"error":{"message":"private"}}),
        ),
        (
            "responses",
            json!({"object":"response","model":"wrong","status":"completed","output":[]}),
        ),
        (
            "embedding",
            json!({"model":"fixture","data":[{"index":0,"embedding":[0.1]}]}),
        ),
        (
            "embedding",
            json!({"model":"fixture","data":[{"index":0,"embedding":[0.1]},{"index":0,"embedding":[0.2]}]}),
        ),
    ] {
        let routes = vec![mock_route(payload).await];
        let (_dir, runtime, headers) = fixture(
            &routes,
            if endpoint == "embedding" {
                "embedding"
            } else {
                "chat"
            },
        );
        let response = invoke(runtime.clone(), headers, endpoint, json!({})).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{endpoint}");
        assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn managed_embeddings_reject_invalid_dimensions_before_dispatch() {
    let routes = [mock_route(json!({
        "object":"list", "model":"fixture",
        "data":[{"object":"embedding", "index":0, "embedding":[0.1,0.2]}]
    }))
    .await];
    let (_dir, runtime, headers) = fixture(&routes, "embedding");
    for dimensions in [
        json!(0),
        json!(-1),
        json!(1.5),
        json!(2.0),
        json!("2"),
        json!(true),
        json!(null),
    ] {
        let response = invoke(
            runtime.clone(),
            headers.clone(),
            "embedding",
            json!({"input":"hello", "dimensions":dimensions}),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "dimensions={dimensions}"
        );
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("dimensions"));
        assert_eq!(routes[0].calls.load(Ordering::Relaxed), 0);
    }

    for (extra, expected) in [
        (json!({"input":"hello"}), StatusCode::OK),
        (json!({"input":"hello", "dimensions":2}), StatusCode::OK),
        (
            json!({"input":"hello", "dimensions":1}),
            StatusCode::BAD_GATEWAY,
        ),
    ] {
        let response = invoke(runtime.clone(), headers.clone(), "embedding", extra).await;
        assert_eq!(response.status(), expected);
    }
    assert_eq!(routes[0].calls.load(Ordering::Relaxed), 3);
    assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn managed_embeddings_reject_empty_text_without_filtering_batches() {
    for (input, expected_status) in [
        (json!(""), StatusCode::BAD_REQUEST),
        (json!([""]), StatusCode::BAD_REQUEST),
        (json!(["hello", ""]), StatusCode::BAD_REQUEST),
        (json!(["", "hello"]), StatusCode::BAD_REQUEST),
        // Whitespace-only text remains accepted as an element of the batch.
        (json!(["hello", " \t"]), StatusCode::OK),
    ] {
        let count = input.as_array().map_or(1, Vec::len);
        let data: Vec<_> = (0..count)
            .map(|index| json!({"object":"embedding", "index":index, "embedding":[0.1]}))
            .collect();
        let routes = [mock_route(json!({"object":"list", "model":"fixture", "data":data})).await];
        let (_dir, runtime, headers) = fixture(&routes, "embedding");
        let response = invoke(runtime, headers, "embedding", json!({"input":input})).await;
        assert_eq!(response.status(), expected_status, "input={input}");
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        if expected_status == StatusCode::OK {
            let reply: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(reply["data"].as_array().unwrap().len(), count);
            assert_eq!(routes[0].calls.load(Ordering::Relaxed), 1);
        } else {
            assert!(String::from_utf8_lossy(&body).contains("empty"));
            assert_eq!(routes[0].calls.load(Ordering::Relaxed), 0);
        }
    }
}

#[tokio::test]
async fn nonstream_contracts_preserve_valid_endpoint_shapes() {
    for (endpoint, payload, extra) in [
        (
            "chat",
            json!({"model":"fixture","choices":[{"message":{"content":"","reasoning_content":"reasoning"},"finish_reason":"length"}]}),
            json!({}),
        ),
        (
            "responses",
            json!({"object":"response","model":"fixture","status":"incomplete","output":[],"incomplete_details":{"reason":"max_output_tokens"}}),
            json!({}),
        ),
        (
            "responses",
            json!({"object":"response","model":"fixture","status":"completed","output":[{"type":"function_call","call_id":"call","name":"echo","arguments":"{}"}]}),
            json!({}),
        ),
        (
            "embedding",
            json!({"model":"fixture","data":[{"index":1,"embedding":[0.1,0.2]},{"index":0,"embedding":[0.3,0.4]}]}),
            json!({}),
        ),
        (
            "embedding",
            json!({"model":"fixture","data":[{"index":0,"embedding":"zczMPc3MTD4="},{"index":1,"embedding":"zczMPc3MTD4="}]}),
            json!({"encoding_format":"base64"}),
        ),
    ] {
        let routes = vec![mock_route(payload).await];
        let (_dir, runtime, headers) = fixture(
            &routes,
            if endpoint == "embedding" {
                "embedding"
            } else {
                "chat"
            },
        );
        let response = invoke(runtime.clone(), headers, endpoint, extra).await;
        assert_eq!(response.status(), StatusCode::OK, "{endpoint}");
        assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 1);
    }
}

async fn mock_http(
    status: StatusCode,
    content_type: &'static str,
    bytes: Bytes,
    hold: bool,
) -> MockRoute {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicU64::new(0));
    let counter = calls.clone();
    let router = axum::Router::new().fallback(axum::routing::post(move || {
        let bytes = bytes.clone();
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, Ordering::Relaxed);
            let body = async_stream::stream! {
                yield Ok::<_, io::Error>(bytes);
                if hold { std::future::pending::<()>().await; }
            };
            let mut response = Response::new(Body::from_stream(body));
            *response.status_mut() = status;
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
            response
        }
    }));
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    MockRoute {
        address,
        task,
        calls,
    }
}

#[tokio::test]
async fn managed_responses_replays_assistant_refusal_unchanged() {
    let refusal = json!({"type":"refusal","refusal":"I don't have access to that record."});
    let reply = json!({"object":"response","model":"fixture","status":"completed","output":[
        {"type":"message","role":"assistant","status":"completed","content":[refusal]}
    ]});
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = requests.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = axum::Router::new().fallback(axum::routing::post(
        move |axum::Json(body): axum::Json<Value>| {
            seen.lock().unwrap().push(body);
            std::future::ready(axum::Json(reply.clone()))
        },
    ));
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let routes = [MockRoute {
        address,
        task,
        calls: Arc::new(AtomicU64::new(0)),
    }];
    let (_dir, runtime, headers) = fixture(&routes, "chat");
    let first = invoke(
        runtime.clone(),
        headers.clone(),
        "responses",
        json!({"store":false}),
    )
    .await;
    assert_eq!(first.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(first.into_body(), 4096).await.unwrap();
    let response: Value = serde_json::from_slice(&bytes).unwrap();
    let history = &response["output"][0];
    assert_eq!(history["content"][0], refusal);
    let next = invoke(
        runtime.clone(),
        headers.clone(),
        "responses",
        json!({"store":false,
        "input":[history,{"role":"user","content":"How can I request access?"}]}),
    )
    .await;
    assert_eq!(next.status(), StatusCode::OK);
    assert_eq!(requests.lock().unwrap()[1]["input"][0], *history);
    for (role, content) in [
        ("user", refusal),
        ("assistant", json!({"type":"refusal","refusal":42})),
        (
            "assistant",
            json!({"type":"refusal","refusal":"No access","text":"extra"}),
        ),
    ] {
        let denied = invoke(
            runtime.clone(),
            headers.clone(),
            "responses",
            json!({"input":[
                {"type":"message","role":role,"content":[content]}
            ]}),
        )
        .await;
        assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn terminal_sse_releases_permits_before_delivery_without_eof() {
    let routes = vec![
        mock_http(
            StatusCode::OK,
            "text/event-stream",
            Bytes::from_static(b"data:{\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"),
            true,
        )
        .await,
    ];
    let (_dir, runtime, headers) = fixture(&routes, "chat");
    let response = invoke(runtime.clone(), headers, "chat", json!({"stream":true})).await;
    assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
    let mut stream = response.into_body().into_data_stream();
    assert!(stream.next().await.unwrap().is_ok());
    let first = tokio::time::timeout(Duration::from_millis(500), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&first).contains("[DONE]"));
    assert_eq!(runtime.semaphores[0].available_permits(), 1);
    assert_eq!(
        runtime.auth.read().unwrap().credentials["fixture"]
            .class_semaphore
            .available_permits(),
        8
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(500), stream.next())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn sse_framing_and_errors_are_validated_without_replay() {
    for (bytes, valid) in [
        ("data:[DONE]\r\n\r\n", false),
        (
            "data: {\r\ndata:\"model\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\r\n\r\ndata:[DONE]\r\n\r\n",
            true,
        ),
        (
            "data:{\"error\":{\"message\":\"private-data\"}}\n\ndata:[DONE]\n\n",
            false,
        ),
        ("data:garbage\n\ndata:[DONE]\n\n", false),
        ("data:7\n\ndata:[DONE]\n\n", false),
        (
            "data:{\"model\":\"wrong\",\"choices\":[{\"delta\":{}}]}\n\ndata:[DONE]\n\n",
            false,
        ),
    ] {
        let routes = vec![
            mock_http(
                StatusCode::OK,
                "text/event-stream",
                Bytes::from(bytes),
                true,
            )
            .await,
            mock_route(json!({"model":"fixture","choices":[{"message":{"content":"replayed"},"finish_reason":"stop"}]}))
                .await,
        ];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(runtime.clone(), headers, "chat", json!({"stream":true})).await;
        let body = tokio::time::timeout(
            Duration::from_millis(500),
            axum::body::to_bytes(response.into_body(), 4096),
        )
        .await
        .unwrap();
        assert_eq!(body.is_ok(), valid, "{bytes}");
        if let Ok(body) = body {
            assert!(!String::from_utf8_lossy(&body).contains("fixture"));
        }
        assert_eq!(
            runtime.route_completions[0].load(Ordering::Relaxed),
            u64::from(valid)
        );
        assert_eq!(
            runtime.upstream_errors.load(Ordering::Relaxed),
            u64::from(!valid)
        );
        if valid {
            wait_for_upstream_release(&runtime).await;
            assert_eq!(runtime.local_capacity_quarantine.count(0), 0);
        } else {
            assert_local_capacity_quarantined(&runtime).await;
        }
        assert_eq!(routes[1].calls.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn responses_sse_rewrites_opening_model_with_or_without_leading_bom() {
    let mut bodies = Vec::new();
    for prefix in ["", "\u{feff}"] {
        let mut bytes = prefix.to_owned();
        for (kind, status) in [("created", "in_progress"), ("completed", "completed")] {
            let event = json!({
                "type": format!("response.{kind}"),
                "response": {
                    "id": "resp_fixture_test", "object": "response", "model": "fixture",
                    "status": status, "output": []
                }
            });
            bytes.push_str(&format!("data: {event}\n\n"));
        }
        let routes = [mock_http(
            StatusCode::OK,
            "text/event-stream",
            Bytes::from(bytes),
            true,
        )
        .await];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(
            runtime.clone(),
            headers,
            "responses",
            json!({"stream":true}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 1);
        bodies.push(body);
    }
    assert_eq!(
        bodies[0], bodies[1],
        "a leading BOM must not change managed SSE"
    );
    let text = std::str::from_utf8(&bodies[0]).unwrap();
    let events: Vec<Value> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["type"], "response.created");
    assert_eq!(events[1]["type"], "response.completed");
    let alias = events[0]["response"]["model"].as_str().unwrap();
    assert_ne!(alias, "fixture");
    assert_eq!(events[1]["response"]["model"], alias);
}

#[tokio::test]
async fn responses_sse_preserves_qualified_tails_and_incomplete_outputs() {
    for tail in [false, true] {
        for terminal in ["completed", "incomplete"] {
            let bytes = format!(
                "event:response.{terminal}\r\ndata:{{\"type\":\"response.{terminal}\",\"response\":{{\"object\":\"response\",\"model\":\"fixture\",\"status\":\"{terminal}\",\"output\":[]}}}}\r\n\r\n{}",
                if tail {
                    "event:response.done\ndata:{\"type\":\"response.done\",\"response\":{\"object\":\"response\",\"model\":\"fixture\"}}\n\n"
                } else {
                    ""
                }
            );
            let routes = vec![
                mock_http(
                    StatusCode::OK,
                    "text/event-stream",
                    Bytes::from(bytes),
                    true,
                )
                .await,
            ];
            let (dir, _runtime, headers) = fixture(&routes, "chat");
            let mut policy = config::load(&dir.path().join("config.json")).unwrap();
            policy.routes[0].config.responses_done_tail = tail;
            let runtime = make_runtime(policy, None).unwrap();
            for obs in runtime.observations.lock().unwrap().iter_mut() {
                obs.status = RouteStatus::Serving;
                obs.checked = Some(Instant::now());
                obs.qualified = Some(Instant::now());
            }
            let response = invoke(
                runtime.clone(),
                headers,
                "responses",
                json!({"stream":true}),
            )
            .await;
            let body = tokio::time::timeout(
                Duration::from_millis(500),
                axum::body::to_bytes(response.into_body(), 4096),
            )
            .await
            .unwrap()
            .unwrap();
            let text = String::from_utf8_lossy(&body);
            assert_eq!(text.contains("[DONE]"), tail);
            assert!(!text.contains("fixture"));
            assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 1);
            assert_eq!(runtime.semaphores[0].available_permits(), 1);
        }
    }
}

#[tokio::test]
async fn managed_responses_usage_json_rejects_malformed_counters() {
    let good = json!({"object":"response","model":"fixture","status":"completed","output":[],
        "usage":{"input_tokens":24,"output_tokens":16,"total_tokens":40}});
    for (field, value) in [
        ("input_tokens", json!("24")),
        ("output_tokens", json!(-1)),
        ("total_tokens", json!(1.5)),
        ("input_tokens", Value::Null),
    ] {
        let mut malformed = good.clone();
        malformed["usage"][field] = value;
        let routes = [mock_route(malformed).await, mock_route(good.clone()).await];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(runtime.clone(), headers, "responses", json!({})).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["usage"], good["usage"], "{field}");
        assert_eq!(routes[0].calls.load(Ordering::Relaxed), 1);
        assert_eq!(routes[1].calls.load(Ordering::Relaxed), 1);
        assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
        assert_eq!(runtime.route_completions[1].load(Ordering::Relaxed), 1);
    }
}

#[tokio::test]
async fn managed_responses_usage_sse_rejects_malformed_terminal_counters() {
    for (usage, accepted) in [
        (
            Some(json!({"input_tokens":"24","output_tokens":16,"total_tokens":40})),
            false,
        ),
        (Some(json!({"input_tokens":24,"output_tokens":16})), false),
        (Some(json!(40)), false),
        (
            Some(json!({"input_tokens":0,"output_tokens":0,"total_tokens":0})),
            true,
        ),
        (Some(Value::Null), true),
        (None, true),
    ] {
        let mut terminal = json!({"type":"response.completed","response":{
            "object":"response","model":"fixture","status":"completed","output":[]
        }});
        if let Some(usage) = &usage {
            terminal["response"]["usage"] = usage.clone();
        }
        let prefix = json!({"type":"response.output_text.delta","delta":"visible-prefix"});
        let frames = format!("data: {prefix}\n\ndata: {terminal}\n\n");
        let routes = [
            mock_http(
                StatusCode::OK,
                "text/event-stream",
                Bytes::from(frames),
                true,
            )
            .await,
            mock_route(
                json!({"object":"response","model":"fixture","status":"completed","output":[]}),
            )
            .await,
        ];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(
            runtime.clone(),
            headers,
            "responses",
            json!({"stream":true}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut stream = response.into_body().into_data_stream();
        let mut forwarded = Vec::new();
        let mut errors = 0;
        while let Some(chunk) = tokio::time::timeout(Duration::from_millis(500), stream.next())
            .await
            .unwrap()
        {
            match chunk {
                Ok(chunk) => forwarded.push(chunk),
                Err(_) => errors += 1,
            }
        }
        assert!(
            std::str::from_utf8(&forwarded[0])
                .unwrap()
                .contains("visible-prefix")
        );
        assert_eq!(errors, u64::from(!accepted), "{usage:?}");
        assert_eq!(forwarded.len(), if accepted { 2 } else { 1 });
        if accepted {
            let event = std::str::from_utf8(&forwarded[1])
                .unwrap()
                .strip_prefix("data: ")
                .unwrap();
            let event: Value = serde_json::from_str(event).unwrap();
            assert_eq!(event["type"], "response.completed");
            assert_eq!(event["response"].get("usage"), usage.as_ref());
        }
        assert_eq!(
            runtime.route_completions[0].load(Ordering::Relaxed),
            u64::from(accepted)
        );
        assert_eq!(runtime.upstream_errors.load(Ordering::Relaxed), errors);
        assert_eq!(routes[1].calls.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn managed_responses_usage_rejects_malformed_adapter_tail() {
    let completed = json!({"type":"response.completed","response":{
        "object":"response","model":"fixture","status":"completed","output":[]
    }});
    let done = json!({"type":"response.done","response":{
        "object":"response","model":"fixture","usage":{"input_tokens":"24","output_tokens":16,"total_tokens":40}
    }});
    let frames = format!("data: {completed}\n\ndata: {done}\n\n");
    let routes = [mock_http(
        StatusCode::OK,
        "text/event-stream",
        Bytes::from(frames),
        true,
    )
    .await];
    let (dir, _runtime, headers) = fixture(&routes, "chat");
    let mut policy = config::load(&dir.path().join("config.json")).unwrap();
    policy.routes[0].config.responses_done_tail = true;
    let runtime = make_runtime(policy, None).unwrap();
    for obs in runtime.observations.lock().unwrap().iter_mut() {
        obs.status = RouteStatus::Serving;
        obs.checked = Some(Instant::now());
        obs.qualified = Some(Instant::now());
    }
    let response = invoke(
        runtime.clone(),
        headers,
        "responses",
        json!({"stream":true}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    let first = tokio::time::timeout(Duration::from_millis(500), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        std::str::from_utf8(&first)
            .unwrap()
            .contains("response.completed")
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(500), stream.next())
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(500), stream.next())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
    assert_eq!(runtime.upstream_errors.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn retries_reach_third_distinct_route_for_every_endpoint() {
    for (endpoint, payload) in [
        (
            "chat",
            json!({"model":"fixture","choices":[{"message":{"content":"third"},"finish_reason":"stop"}]}),
        ),
        (
            "responses",
            json!({"object":"response","model":"fixture","output":[],"status":"completed"}),
        ),
        (
            "embedding",
            json!({"model":"fixture","data":[{"index":0,"embedding":[0.1]},{"index":1,"embedding":[0.2]}]}),
        ),
    ] {
        let routes = vec![
            mock_http(
                StatusCode::SERVICE_UNAVAILABLE,
                "application/json",
                Bytes::from_static(b"{}"),
                false,
            )
            .await,
            mock_http(
                StatusCode::SERVICE_UNAVAILABLE,
                "application/json",
                Bytes::from_static(b"{}"),
                false,
            )
            .await,
            mock_route(payload).await,
        ];
        let (_dir, runtime, headers) = fixture(
            &routes,
            if endpoint == "embedding" {
                "embedding"
            } else {
                "chat"
            },
        );
        let response = invoke(runtime.clone(), headers, endpoint, json!({})).await;
        assert_eq!(response.status(), StatusCode::OK, "{endpoint}");
        assert_eq!(
            routes
                .iter()
                .map(|route| route.calls.load(Ordering::Relaxed))
                .collect::<Vec<_>>(),
            vec![1, 1, 1]
        );
        assert_eq!(runtime.route_completions[2].load(Ordering::Relaxed), 1);
    }
}

#[tokio::test]
async fn retries_are_bounded_and_do_not_replay_client_errors() {
    for status in [StatusCode::SERVICE_UNAVAILABLE, StatusCode::BAD_REQUEST] {
        let mut routes = Vec::new();
        for _ in 0..4 {
            routes.push(
                mock_http(status, "application/json", Bytes::from_static(b"{}"), false).await,
            );
        }
        let (_dir, runtime, headers) =
            fixture_with_policy(&routes, "chat", json!({"retry_policy":{"max_attempts":3}}));
        let response = invoke(runtime.clone(), headers, "chat", json!({})).await;
        assert_eq!(
            response.status(),
            if status == StatusCode::BAD_REQUEST {
                status
            } else {
                StatusCode::BAD_GATEWAY
            }
        );
        let expected = if status == StatusCode::BAD_REQUEST {
            vec![1, 0, 0, 0]
        } else {
            vec![1, 1, 1, 0]
        };
        assert_eq!(
            routes
                .iter()
                .map(|route| route.calls.load(Ordering::Relaxed))
                .collect::<Vec<_>>(),
            expected
        );
        assert!(
            runtime
                .semaphores
                .iter()
                .all(|semaphore| semaphore.available_permits() == 1)
        );
    }
}

#[tokio::test]
async fn total_deadline_covers_body_reads_for_every_endpoint() {
    for endpoint in ["chat", "responses", "embedding"] {
        let routes = vec![
            mock_http(
                StatusCode::OK,
                "application/json",
                Bytes::from_static(b"{}"),
                true,
            )
            .await,
            mock_route(json!({})).await,
        ];
        let (_dir, runtime, headers) = fixture_with_policy(
            &routes,
            if endpoint == "embedding" {
                "embedding"
            } else {
                "chat"
            },
            json!({"class_timeout_budgets":{"test":{"attempt_seconds":1,"total_seconds":1}}}),
        );
        let started = Instant::now();
        let response = invoke(runtime.clone(), headers, endpoint, json!({})).await;
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT, "{endpoint}");
        assert!(started.elapsed() < Duration::from_millis(2500));
        assert_eq!(routes[0].calls.load(Ordering::Relaxed), 1);
        assert_eq!(routes[1].calls.load(Ordering::Relaxed), 0);
        assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
        if endpoint == "embedding" {
            assert_eq!(runtime.local_capacity_quarantine.count(0), 0);
            assert_eq!(runtime.semaphores[0].available_permits(), 1);
        } else {
            assert_local_capacity_quarantined(&runtime).await;
        }
        assert_eq!(runtime.semaphores[1].available_permits(), 1);
    }
}

fn incomplete_response(details: Value) -> Value {
    json!({"object":"response", "model":"fixture", "status":"incomplete",
        "output":[], "incomplete_details":details})
}

#[tokio::test]
async fn managed_responses_incomplete_reason_json_falls_back_on_unknown_reason() {
    let routes = [
        mock_route(incomplete_response(json!({"reason":"unknown_reason"}))).await,
        mock_route(incomplete_response(json!({"reason":"content_filter"}))).await,
    ];
    let (_dir, runtime, headers) = fixture(&routes, "chat");
    let response = invoke(runtime.clone(), headers, "responses", json!({})).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["status"], "incomplete");
    assert_eq!(body["incomplete_details"]["reason"], "content_filter");
    assert_eq!(routes[0].calls.load(Ordering::Relaxed), 1);
    assert_eq!(routes[1].calls.load(Ordering::Relaxed), 1);
    assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn managed_responses_incomplete_reason_sse_checks_reported_reason() {
    for (details, valid) in [
        (json!({"reason":"unknown_reason"}), false),
        (json!({"reason":42}), false),
        (json!("max_output_tokens"), false),
        (json!({"reason":"max_output_tokens"}), true),
        (json!({"reason":"content_filter"}), true),
        (json!({"reason":null}), true),
        (json!({}), true),
        (Value::Null, true),
    ] {
        let prefix = json!({"type":"response.output_text.delta", "delta":"visible-prefix"});
        let terminal =
            json!({"type":"response.incomplete", "response":incomplete_response(details.clone())});
        let upstream = format!("data: {prefix}\n\ndata: {terminal}\n\n");
        let routes = [
            mock_http(
                StatusCode::OK,
                "text/event-stream",
                Bytes::from(upstream),
                true,
            )
            .await,
            mock_route(incomplete_response(Value::Null)).await,
        ];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(
            runtime.clone(),
            headers,
            "responses",
            json!({"stream":true}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut stream = response.into_body().into_data_stream();
        let mut text = String::new();
        let mut errors = 0;
        while let Some(chunk) = tokio::time::timeout(Duration::from_millis(500), stream.next())
            .await
            .unwrap()
        {
            match chunk {
                Ok(chunk) => text.push_str(std::str::from_utf8(&chunk).unwrap()),
                Err(_) => errors += 1,
            }
        }
        assert!(text.contains("visible-prefix"));
        assert_eq!(errors, u64::from(!valid), "{details}");
        assert_eq!(text.contains("\"response.incomplete\""), valid, "{details}");
        assert_eq!(
            runtime.route_completions[0].load(Ordering::Relaxed),
            u64::from(valid)
        );
        assert_eq!(runtime.upstream_errors.load(Ordering::Relaxed), errors);
        assert_eq!(routes[1].calls.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn oversized_nonstream_body_is_bounded_and_fails_over() {
    let routes = vec![
        mock_http(
            StatusCode::OK,
            "application/json",
            Bytes::from(vec![b'x'; MAX_RESPONSE_BYTES + 1]),
            true,
        )
        .await,
        mock_route(json!({"model":"fixture","choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]})).await,
    ];
    let (_dir, runtime, headers) = fixture(&routes, "chat");
    let response = invoke(runtime.clone(), headers, "chat", json!({})).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
    assert_eq!(routes[1].calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn managed_embedding_replies_fill_missing_object_tags() {
    for (omit_list, omit_item, base64) in [
        (true, false, false),
        (false, true, false),
        (true, true, true),
    ] {
        let vector = if base64 {
            json!("zczMPc3MTD4=")
        } else {
            json!([0.1, 0.2])
        };
        // Keep the upstream order, even when it differs from input order.
        let mut expected = json!({
            "object":"list", "model":"test",
            "data":[
                {"object":"embedding", "index":1, "embedding":vector},
                {"object":"embedding", "index":0, "embedding":vector}
            ]
        });
        if !base64 {
            expected["usage"] = json!({"prompt_tokens":4, "total_tokens":4});
        }
        let mut upstream = expected.clone();
        upstream["model"] = json!("fixture");
        if omit_list {
            upstream.as_object_mut().unwrap().remove("object");
        }
        if omit_item {
            upstream["data"][1]
                .as_object_mut()
                .unwrap()
                .remove("object");
        }
        let routes = [mock_route(upstream).await];
        let (_dir, runtime, headers) = fixture(&routes, "embedding");
        let encoding = if base64 { "base64" } else { "float" };
        let response = invoke(
            runtime.clone(),
            headers,
            "embedding",
            json!({"encoding_format":encoding}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);
        assert_eq!(routes[0].calls.load(Ordering::Relaxed), 1);
        assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 1);
    }
}

#[tokio::test]
async fn managed_embedding_replies_fail_over_on_incorrect_object_tags() {
    let valid = json!({
        "object":"list", "model":"fixture",
        "data":[
            {"object":"embedding", "index":0, "embedding":[0.1]},
            {"object":"embedding", "index":1, "embedding":[0.2]}
        ]
    });
    for path in ["/object", "/data/1/object"] {
        for invalid in [json!("wrong"), Value::Null] {
            let mut primary = valid.clone();
            *primary.pointer_mut(path).unwrap() = invalid;
            let routes = [mock_route(primary).await, mock_route(valid.clone()).await];
            let (_dir, runtime, headers) = fixture(&routes, "embedding");
            let response = invoke(runtime.clone(), headers, "embedding", json!({})).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(routes[0].calls.load(Ordering::Relaxed), 1);
            assert_eq!(routes[1].calls.load(Ordering::Relaxed), 1);
            assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
            assert_eq!(runtime.route_completions[1].load(Ordering::Relaxed), 1);
        }
    }
}

#[tokio::test]
async fn managed_embedding_usage_is_checked_on_loopback() {
    for (usage, expected_status) in [
        (None, StatusCode::OK),
        (
            Some(json!({"prompt_tokens": 3, "total_tokens": 4})),
            StatusCode::OK,
        ),
        (Some(json!("not-an-object")), StatusCode::BAD_GATEWAY),
        (Some(json!({"prompt_tokens": 3})), StatusCode::BAD_GATEWAY),
        (
            Some(json!({"prompt_tokens": -1, "total_tokens": 4})),
            StatusCode::BAD_GATEWAY,
        ),
        (
            Some(json!({"prompt_tokens": 3, "total_tokens": -1})),
            StatusCode::BAD_GATEWAY,
        ),
        (
            Some(json!({"prompt_tokens": 3.5, "total_tokens": 4})),
            StatusCode::BAD_GATEWAY,
        ),
        (
            Some(json!({"prompt_tokens": 3, "total_tokens": "4"})),
            StatusCode::BAD_GATEWAY,
        ),
    ] {
        let mut response = json!({
            "object": "list",
            "model": "fixture",
            "data": [
                {"object": "embedding", "index": 0, "embedding": [0.1, 0.2]},
                {"object": "embedding", "index": 1, "embedding": [0.3, 0.4]}
            ]
        });
        if let Some(usage) = usage {
            response["usage"] = usage;
        }
        let routes = vec![mock_route(response).await];
        let (_dir, runtime, headers) = fixture(&routes, "embedding");
        let actual = invoke(runtime.clone(), headers, "embedding", json!({}))
            .await
            .status();
        assert_eq!(actual, expected_status);
    }
}

#[tokio::test]
async fn embedding_vectors_encoding_dimensions_and_indices_are_checked() {
    for (vectors, extra) in [
        (
            json!([{"index":0,"embedding":[]},{"index":1,"embedding":[]}]),
            json!({}),
        ),
        (
            json!([{"index":0,"embedding":[0.1]},{"index":2,"embedding":[0.2]}]),
            json!({}),
        ),
        (
            json!([{"index":0,"embedding":[0.1]},{"index":1,"embedding":[0.2,0.3]}]),
            json!({}),
        ),
        (
            json!([{"index":0,"embedding":["0.1"]},{"index":1,"embedding":[0.2]}]),
            json!({}),
        ),
        (
            json!([{"index":0,"embedding":"AAAAfw=="},{"index":1,"embedding":"AAAAfw=="}]),
            json!({}),
        ),
        (
            json!([{"index":0,"embedding":"AACAfw=="},{"index":1,"embedding":"AACAfw=="}]),
            json!({"encoding_format":"base64"}),
        ),
        (
            json!([{"index":0,"embedding":"AAAA"},{"index":1,"embedding":"AAAA"}]),
            json!({"encoding_format":"base64"}),
        ),
        (
            json!([{"index":0,"embedding":[0.1]},{"index":1,"embedding":[0.2]}]),
            json!({"encoding_format":"base64"}),
        ),
    ] {
        let routes = vec![mock_route(json!({"model":"fixture","data":vectors})).await];
        let (_dir, runtime, headers) = fixture(&routes, "embedding");
        assert_eq!(
            invoke(runtime.clone(), headers, "embedding", extra)
                .await
                .status(),
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
    }
}

#[derive(Clone)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl io::Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn full_route_is_rejected_immediately_by_default() {
    let reply = json!({"model":"fixture","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"ok"}}]});
    let routes = vec![mock_route(reply).await];
    let (_dir, runtime, headers) = fixture(&routes, "chat");
    assert_eq!(runtime.queue_wait_ms.load(Ordering::Relaxed), 0);
    let lanes = runtime.semaphores[0].available_permits() as u32;
    let _held = runtime.semaphores[0]
        .clone()
        .try_acquire_many_owned(lanes)
        .unwrap();
    let started = Instant::now();
    let response = invoke(runtime.clone(), headers, "chat", json!({})).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        started.elapsed() < Duration::from_millis(250),
        "must not queue by default"
    );
}

#[tokio::test]
async fn full_route_is_queued_until_a_lane_frees() {
    let reply = json!({"model":"fixture","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"ok"}}]});
    let routes = vec![mock_route(reply).await];
    let (_dir, runtime, headers) = fixture(&routes, "chat");
    // Queueing is opt-in: the default returns 503 immediately.
    runtime.queue_wait_ms.store(3000, Ordering::Relaxed);
    let lanes = runtime.semaphores[0].available_permits() as u32;
    let held = runtime.semaphores[0]
        .clone()
        .try_acquire_many_owned(lanes)
        .unwrap();
    let request = tokio::spawn(invoke(runtime.clone(), headers, "chat", json!({})));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !request.is_finished(),
        "a full route should queue, not reject"
    );
    drop(held);
    assert_eq!(request.await.unwrap().status(), StatusCode::OK);
}

#[tokio::test]
async fn missing_capability_logs_exact_safe_enums_with_request_id() {
    let routes = vec![mock_route(json!({})).await];
    let (_dir, runtime, _headers) = fixture(&routes, "chat");
    let buffer = LogBuffer(Arc::new(Mutex::new(Vec::new())));
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        let span = tracing::info_span!("request", request_id = "opaque-fixture-request-id");
        let _entered = span.enter();
        assert!(
            select_route(
                &runtime,
                "test",
                &runtime.policy.config.aliases["test"],
                false,
                100,
                RequestCapabilities {
                    image: true,
                    tools: true,
                    json_object: true,
                    ..Default::default()
                },
                &[],
                None,
                &[],
                false
            )
            .is_none()
        );
    });
    let logs = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    for capability in ["image", "tools", "json_object"] {
        assert!(
            logs.contains(&format!("\"missing_capability\":\"{capability}\"")),
            "{logs}"
        );
    }
    assert!(
        logs.lines()
            .all(|line| line.contains("opaque-fixture-request-id"))
    );
    assert!(!logs.contains("isolated-reliability-key"));
    assert_eq!(runtime.route_skips.lock().unwrap()[&(0, "capability")], 1);
}

#[tokio::test]
async fn nested_errors_and_event_only_responses_failures_cannot_complete() {
    for (endpoint, bytes) in [
        (
            "chat",
            "data:{\"choices\":[{\"delta\":{\"error\":{\"message\":\"private-data\"}}}]}\n\ndata:[DONE]\n\n",
        ),
        ("responses", "event:response.failed\n\ndata:[DONE]\n\n"),
        (
            "responses",
            "data:{\"type\":\"response.done\",\"response\":{\"object\":\"response\",\"model\":\"fixture\"}}\n\n",
        ),
        (
            "responses",
            "data:{\"type\":\"response.completed\",\"response\":{\"object\":\"response\",\"model\":\"wrong\"}}\n\n",
        ),
    ] {
        let routes = vec![
            mock_http(
                StatusCode::OK,
                "text/event-stream",
                Bytes::from(bytes),
                false,
            )
            .await,
        ];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(runtime.clone(), headers, endpoint, json!({"stream":true})).await;
        assert!(
            axum::body::to_bytes(response.into_body(), 4096)
                .await
                .is_err(),
            "{endpoint}"
        );
        assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn stream_cancellation_releases_class_but_quarantines_unconfirmed_capacity() {
    let routes = vec![
        mock_http(
            StatusCode::OK,
            "text/event-stream",
            Bytes::from_static(b"data:{\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n"),
            true,
        )
        .await,
    ];
    let (_dir, runtime, headers) = fixture(&routes, "chat");
    let response = invoke(runtime.clone(), headers, "chat", json!({"stream":true})).await;
    let mut stream = response.into_body().into_data_stream();
    assert!(stream.next().await.unwrap().is_ok());
    assert_eq!(runtime.semaphores[0].available_permits(), 0);
    drop(stream);
    assert_local_capacity_quarantined(&runtime).await;
    assert_eq!(
        runtime.auth.read().unwrap().credentials["fixture"]
            .class_semaphore
            .available_permits(),
        8
    );
    assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
}

#[test]
fn response_validation_rejects_semantic_errors_and_incomplete_results() {
    for payload in [
        json!({"object":"response","model":"fixture","status":"completed","output":[{"type":"message","error":{"message":"private"},"content":[{"type":"output_text","text":"hello"}]}]}),
        json!({"object":"response","model":"fixture","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"hello"},{"type":"output_text","error":{"message":"private"}}]}]}),
        json!({"object":"response","model":"fixture"}),
    ] {
        assert!(
            !super::upstream::valid_responses(&payload, "fixture", true),
            "{payload}"
        );
    }
    let control = json!({"object":"response","model":"fixture","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"error: is user text"}]}]});
    assert!(super::upstream::valid_responses(&control, "fixture", true));
}

#[tokio::test]
async fn chat_null_function_call_preserves_text_and_modern_tools_without_failover() {
    for message in [
        json!({"role":"assistant","content":"OK","tool_calls":[],"function_call":null}),
        json!({"role":"assistant","content":null,"tool_calls":[{"id":"call_ping","type":"function","function":{"name":"ping","arguments":"{}"}}],"function_call":null}),
    ] {
        let payload = json!({"object":"chat.completion","model":"fixture","choices":[{"index":0,"message":message,"finish_reason":"stop"}]});
        let routes = vec![
            mock_route(payload.clone()).await,
            mock_route(json!({"model":"fixture","choices":[{"message":{"content":"fallback"},"finish_reason":"stop"}]}))
                .await,
        ];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(runtime.clone(), headers, "chat", json!({})).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let actual: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(actual["choices"], payload["choices"]);
        assert_eq!(routes[0].calls.load(Ordering::Relaxed), 1);
        assert_eq!(routes[1].calls.load(Ordering::Relaxed), 0);
        assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 1);
        assert_eq!(runtime.upstream_errors.load(Ordering::Relaxed), 0);
        let observations = runtime.observations.lock().unwrap();
        assert_eq!(observations[0].failures, 0);
        assert!(observations[0].cooldown_until.is_none());
    }
}

#[test]
fn chat_optional_legacy_function_call_keeps_nonnull_validation() {
    let payload = |message: Value| json!({"model":"fixture","choices":[{"message":message,"finish_reason":"stop"}]});
    for message in [
        json!({"content":"OK"}),
        json!({"content":"OK","function_call":null}),
        json!({"content":null,"function_call":{"name":"ping","arguments":"{}"}}),
    ] {
        assert!(
            super::upstream::valid_chat(&payload(message.clone()), "fixture"),
            "{message}"
        );
    }
    for function in [
        json!(false),
        json!("ping"),
        json!([]),
        json!({}),
        json!({"name":"ping"}),
        json!({"arguments":"{}"}),
        json!({"name":"bad name","arguments":"{}"}),
        json!({"name":"ping","arguments":{}}),
        json!({"name":"ping","arguments":"x".repeat(65537)}),
    ] {
        let message = json!({"content":"OK","function_call":function});
        assert!(
            !super::upstream::valid_chat(&payload(message.clone()), "fixture"),
            "{message}"
        );
    }
    for call in [
        json!({"id":"","type":"function","function":{"name":"ping","arguments":"{}"}}),
        json!({"id":"c1","type":"function","function":{"name":"ping","arguments":{}}}),
        json!({"id":"c1","type":"function","function":null}),
    ] {
        let message = json!({"content":"OK","function_call":null,"tool_calls":[call]});
        assert!(
            !super::upstream::valid_chat(&payload(message.clone()), "fixture"),
            "{message}"
        );
    }
    let semantic_error = json!({"content":"OK","function_call":null,"error":{"message":"failed"}});
    assert!(!super::upstream::valid_chat(
        &payload(semantic_error),
        "fixture"
    ));
}

#[test]
fn chat_tool_calls_require_nonempty_continuation_ids() {
    for call in [
        json!({"id":"","type":"function","function":{"name":"ping","arguments":"{}"}}),
        json!({"type":"function","function":{"name":"ping","arguments":"{}"}}),
    ] {
        let payload = json!({"model":"fixture","choices":[{"message":{"role":"assistant","tool_calls":[call]},"finish_reason":"tool_calls"}]});
        assert!(
            !super::upstream::valid_chat(&payload, "fixture"),
            "{payload}"
        );
    }
}

#[test]
fn output_tools_obey_continuation_request_bounds() {
    for call in [
        json!({"id":"x".repeat(129),"type":"function","function":{"name":"ping","arguments":"{}"}}),
        json!({"id":"c1","type":"function","function":{"name":"bad name","arguments":"{}"}}),
        json!({"id":"c1","type":"function","function":{"name":"ping","arguments":"x".repeat(65537)}}),
    ] {
        let payload = json!({"model":"fixture","choices":[{"message":{"tool_calls":[call]}}]});
        assert!(!super::upstream::valid_chat(&payload, "fixture"));
    }
}

#[tokio::test]
async fn streaming_tools_cannot_invent_missing_metadata() {
    for call in [
        json!({"index":0,"id":"c1","function":{"name":"ping","arguments":"{}"}}),
        json!({"index":0,"id":"c1","type":"function","function":{"name":"ping"}}),
    ] {
        let bytes = format!(
            "data:{}\n\ndata:[DONE]\n\n",
            json!({"choices":[{"delta":{"tool_calls":[call]}}]})
        );
        let routes = vec![
            mock_http(
                StatusCode::OK,
                "text/event-stream",
                Bytes::from(bytes),
                true,
            )
            .await,
        ];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(runtime.clone(), headers, "chat", json!({"stream":true})).await;
        assert!(
            axum::body::to_bytes(response.into_body(), 4096)
                .await
                .is_err()
        );
        assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
        assert_local_capacity_quarantined(&runtime).await;
    }
}

#[tokio::test]
async fn stream_tool_assembly_has_a_global_call_limit() {
    let choices:Vec<Value>=(0..129).map(|i|json!({"index":i/128,"delta":{"tool_calls":[{"index":i%128,"id":format!("c{i}"),"type":"function","function":{"name":"ping","arguments":"{}"}}]}})).collect();
    let bytes = format!("data:{}\n\ndata:[DONE]\n\n", json!({"choices":choices}));
    let routes = vec![
        mock_http(
            StatusCode::OK,
            "text/event-stream",
            Bytes::from(bytes),
            true,
        )
        .await,
    ];
    let (_dir, runtime, headers) = fixture(&routes, "chat");
    let response = invoke(runtime.clone(), headers, "chat", json!({"stream":true})).await;
    assert!(
        axum::body::to_bytes(response.into_body(), 128 * 1024)
            .await
            .is_err()
    );
    assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
    assert_local_capacity_quarantined(&runtime).await;
}

#[test]
fn response_tools_match_responses_continuation_bounds() {
    let payload = |id: &str, args: &str| json!({"object":"response","model":"fixture","status":"completed","output":[{"type":"function_call","call_id":id,"name":"ping","arguments":args}]});
    assert!(!super::upstream::valid_responses(
        &payload(&"x".repeat(129), "{}"),
        "fixture",
        true
    ));
    assert!(super::upstream::valid_responses(
        &payload("c1", &"x".repeat(70000)),
        "fixture",
        true
    ));
    assert!(!super::upstream::valid_responses(
        &payload("c1", &"x".repeat(512 * 1024 + 1)),
        "fixture",
        true
    ));
}

#[test]
fn response_tool_identity_is_continuable() {
    let call = json!({"type":"function_call","call_id":"c1","name":"ping","arguments":"{}"});
    let mut bad_id = call.clone();
    bad_id["id"] = Value::String("x".repeat(129));
    for items in [vec![call.clone(), call], vec![bad_id]] {
        assert!(!super::upstream::valid_responses(
            &json!({"object":"response","model":"fixture","status":"completed","output":items}),
            "fixture",
            true
        ));
    }
}

#[tokio::test]
async fn managed_responses_stream_requires_consistent_function_arguments() {
    let actual = r#"{"shelf":"A"}"#;
    let wrong = r#"{"shelf":"B"}"#;
    let item = |arguments| {
        json!({"id":"item_lookup","type":"function_call",
        "call_id":"call_lookup","name":"inventory_lookup","arguments":arguments,"status":"completed"})
    };
    for (scenario, valid) in [
        ("matching", true),
        ("no-deltas", true),
        ("arguments-done", false),
        ("item-done", false),
        ("completed", false),
        ("missing-arguments", false),
        ("matching-incomplete", true),
        ("incomplete-omits-call", true),
        ("contradictory-incomplete", false),
    ] {
        let arguments = |stage| if scenario == stage { wrong } else { actual };
        let incomplete = matches!(
            scenario,
            "matching-incomplete" | "incomplete-omits-call" | "contradictory-incomplete"
        );
        let (terminal, status) = if incomplete {
            ("response.incomplete", "incomplete")
        } else {
            ("response.completed", "completed")
        };
        let output = match scenario {
            "missing-arguments" | "incomplete-omits-call" => json!([]),
            "contradictory-incomplete" => json!([item(wrong)]),
            _ => json!([item(arguments("completed"))]),
        };
        let mut response = json!({"id":"resp_fixture","object":"response","model":"fixture",
            "status":status,"output":output});
        if incomplete {
            response["incomplete_details"] = json!({"reason":"max_output_tokens"});
        }
        let mut added = item("");
        added["status"] = json!("in_progress");
        let mut frames = vec![
            json!({"type":"response.created","response":{"id":"resp_fixture","object":"response","model":"fixture"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":added}),
        ];
        if scenario != "no-deltas" {
            for delta in [r#"{"shelf":"#, r#""A"}"#] {
                frames.push(
                    json!({"type":"response.function_call_arguments.delta","item_id":"item_lookup",
                    "output_index":0,"delta":delta}),
                );
            }
        }
        frames.extend([
            json!({"type":"response.function_call_arguments.done","item_id":"item_lookup",
                "output_index":0,"name":"inventory_lookup","arguments":arguments("arguments-done")}),
            json!({"type":"response.output_item.done","output_index":0,"item":item(arguments("item-done"))}),
            json!({"type":terminal,"response":response}),
        ]);
        let wire: String = frames
            .iter()
            .map(|frame| format!("data: {frame}\n\n"))
            .collect();
        let routes =
            [mock_http(StatusCode::OK, "text/event-stream", Bytes::from(wire), true).await];
        let cap = json!(["text", "responses", "tools"]);
        let (_dir, runtime, headers) = fixture_with_policy(
            &routes,
            "chat",
            json!({
                "routes":[{"name":"route-0","kind":"local",
                    "base_url":format!("http://{}/v1",routes[0].address),"model":"fixture",
                    "safe_concurrency":1,"context_limit":4096,"adapter_version":"fixture",
                    "capabilities":cap,"streaming":true,"enabled":true}],
                "aliases":{"test":{"context_limit":4096,"capabilities":cap,
                    "streaming":true,"routes":[{"route":"route-0","priority":0}]}}
            }),
        );
        let reply = invoke(
            runtime.clone(),
            headers,
            "responses",
            json!({
                "input":"Check an inventory shelf.","stream":true,"store":false,
                "tools":[{"type":"function","name":"inventory_lookup",
                    "parameters":{"type":"object","properties":{"shelf":{"type":"string"}}}}]
            }),
        )
        .await;
        assert_eq!(reply.status(), StatusCode::OK);
        let mut body = reply.into_body().into_data_stream();
        let mut visible = Vec::new();
        let mut failures = 0;
        while let Some(chunk) = tokio::time::timeout(Duration::from_secs(1), body.next())
            .await
            .unwrap()
        {
            match chunk {
                Ok(bytes) => visible.extend_from_slice(&bytes),
                Err(_) => failures += 1,
            }
        }
        let visible = String::from_utf8(visible).unwrap();
        let delivered: Vec<Value> = visible
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        assert!(
            delivered.iter().all(|event| {
                event["arguments"] != wrong
                    && event["item"]["arguments"] != wrong
                    && event["response"]["output"][0]["arguments"] != wrong
            }),
            "{scenario}: {visible}"
        );
        if scenario != "no-deltas" {
            let assembled: String = delivered
                .iter()
                .filter(|event| event["type"] == "response.function_call_arguments.delta")
                .filter_map(|event| event["delta"].as_str())
                .collect();
            assert_eq!(assembled, actual, "{scenario}");
        }
        assert_eq!(visible.contains(terminal), valid, "{scenario}: {visible}");
        assert_eq!(failures, usize::from(!valid), "{scenario}");
        assert_eq!(
            runtime.route_completions[0].load(Ordering::Relaxed),
            u64::from(valid)
        );
        assert_eq!(
            runtime.upstream_errors.load(Ordering::Relaxed),
            u64::from(!valid)
        );
        assert_eq!(
            routes[0].calls.load(Ordering::Relaxed),
            1,
            "The stream must not retry"
        );
    }
}

#[tokio::test]
async fn managed_responses_stream_requires_consistent_final_text() {
    let actual = "The notebook inventory is ready.";
    let wrong = "The notebook inventory is unavailable.";
    let item = |text| {
        json!({"id":"msg_inventory","type":"message","role":"assistant",
        "status":"completed","content":[{"type":"output_text","text":text}]})
    };
    for (scenario, valid) in [
        ("matching", true),
        ("final-only", true),
        ("text-done", false),
        ("part-done", false),
        ("item-done", false),
        ("completed", false),
        ("missing-completed-text", false),
        ("matching-incomplete", true),
        ("missing-incomplete-text", true),
        ("contradictory-incomplete", false),
    ] {
        let text = |stage| if scenario == stage { wrong } else { actual };
        let incomplete = matches!(
            scenario,
            "matching-incomplete" | "missing-incomplete-text" | "contradictory-incomplete"
        );
        let (terminal, status) = if incomplete {
            ("response.incomplete", "incomplete")
        } else {
            ("response.completed", "completed")
        };
        let output = match scenario {
            "missing-completed-text" | "missing-incomplete-text" => json!([]),
            "contradictory-incomplete" => json!([item(wrong)]),
            _ => json!([item(text("completed"))]),
        };
        let mut response = json!({"id":"resp_fixture","object":"response","model":"fixture",
            "status":status,"output":output});
        if incomplete {
            response["incomplete_details"] = json!({"reason":"max_output_tokens"});
        }
        let mut frames = vec![
            json!({"type":"response.created","response":{"id":"resp_fixture","object":"response","model":"fixture"}}),
        ];
        if scenario != "final-only" {
            for delta in ["The notebook inventory is ", "ready."] {
                frames.push(
                    json!({"type":"response.output_text.delta","item_id":"msg_inventory",
                    "output_index":0,"content_index":0,"delta":delta}),
                );
            }
        }
        frames.extend([
            json!({"type":"response.output_text.done","item_id":"msg_inventory",
                "output_index":0,"content_index":0,"text":text("text-done")}),
            json!({"type":"response.content_part.done","item_id":"msg_inventory",
                "output_index":0,"content_index":0,"part":{"type":"output_text","text":text("part-done")}}),
            json!({"type":"response.output_item.done","output_index":0,"item":item(text("item-done"))}),
            json!({"type":terminal,"response":response}),
        ]);
        let wire: String = frames
            .iter()
            .map(|frame| format!("data: {frame}\n\n"))
            .collect();
        let routes =
            [mock_http(StatusCode::OK, "text/event-stream", Bytes::from(wire), true).await];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let reply = invoke(
            runtime.clone(),
            headers,
            "responses",
            json!({"input":"Check a notebook inventory.","stream":true,"store":false}),
        )
        .await;
        assert_eq!(reply.status(), StatusCode::OK);
        let mut body = reply.into_body().into_data_stream();
        let mut visible = Vec::new();
        let mut failures = 0;
        while let Some(chunk) = tokio::time::timeout(Duration::from_secs(1), body.next())
            .await
            .unwrap()
        {
            match chunk {
                Ok(bytes) => visible.extend_from_slice(&bytes),
                Err(_) => failures += 1,
            }
        }
        let visible = String::from_utf8(visible).unwrap();
        assert!(!visible.contains(wrong), "{scenario}: {visible}");
        assert_eq!(visible.contains(terminal), valid, "{scenario}: {visible}");
        if scenario != "final-only" {
            assert!(visible.contains("The notebook inventory is "));
        }
        assert_eq!(failures, usize::from(!valid), "{scenario}");
        assert_eq!(
            runtime.route_completions[0].load(Ordering::Relaxed),
            u64::from(valid),
            "{scenario}"
        );
        assert_eq!(
            runtime.upstream_errors.load(Ordering::Relaxed),
            u64::from(!valid),
            "{scenario}"
        );
        assert_eq!(
            routes[0].calls.load(Ordering::Relaxed),
            1,
            "The stream must not retry"
        );
    }
}

#[tokio::test]
async fn managed_responses_stream_keeps_one_response_id() {
    let original = "resp_fixture_original";
    let changed = "resp_fixture_changed";
    for (status, terminal_id) in [
        ("completed", changed),
        ("incomplete", changed),
        ("completed", original),
        ("incomplete", original),
    ] {
        let created = json!({"type":"response.created", "response":{
            "id":original, "object":"response", "model":"fixture", "status":"in_progress", "output":[]
        }});
        let delta = json!({"type":"response.output_text.delta", "item_id":"msg_fixture", "output_index":0,
            "content_index":0, "delta":"visible-prefix"});
        let mut terminal = json!({"type":format!("response.{status}"), "response":{
            "id":terminal_id, "object":"response", "model":"fixture", "status":status, "output":[]
        }});
        if status == "incomplete" {
            terminal["response"]["incomplete_details"] = json!({"reason":"max_output_tokens"});
        }
        let upstream = format!("data: {created}\n\ndata: {delta}\n\ndata: {terminal}\n\n");
        let routes = [
            mock_http(
                StatusCode::OK,
                "text/event-stream",
                Bytes::from(upstream),
                true,
            )
            .await,
            mock_route(
                json!({"object":"response","model":"fixture","status":"completed","output":[]}),
            )
            .await,
        ];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(
            runtime.clone(),
            headers,
            "responses",
            json!({"stream":true}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut stream = response.into_body().into_data_stream();
        let mut chunks = Vec::new();
        let mut errors = 0;
        while let Some(chunk) = tokio::time::timeout(Duration::from_millis(500), stream.next())
            .await
            .unwrap()
        {
            match chunk {
                Ok(chunk) => chunks.push(String::from_utf8(chunk.to_vec()).unwrap()),
                Err(error) => {
                    assert!(!error.to_string().contains(changed));
                    errors += 1;
                }
            }
        }
        let invalid = terminal_id != original;
        assert_eq!(errors, u64::from(invalid), "{status}");
        assert_eq!(chunks.len(), if invalid { 2 } else { 3 }, "{status}");
        assert!(chunks[0].contains(original));
        assert!(chunks[1].contains("visible-prefix"));
        assert!(chunks.iter().all(|chunk| !chunk.contains(changed)));
        if !invalid {
            assert!(
                chunks[2].contains(&format!("response.{status}")) && chunks[2].contains(original)
            );
        }
        assert_eq!(
            runtime.route_completions[0].load(Ordering::Relaxed),
            u64::from(!invalid)
        );
        assert_eq!(runtime.upstream_errors.load(Ordering::Relaxed), errors);
        assert_eq!(routes[1].calls.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn responses_event_content_errors_are_rejected_before_exposure() {
    let bad = json!({"type":"message","content":[{"type":"output_text","error":{"message":"private-nested-event"}}]});
    for event in [
        json!({"type":"response.output_item.added","item":bad}),
        json!({"type":"response.created","response":{"object":"response","model":"fixture","output":[bad]}}),
    ] {
        let bytes = format!("data:{event}\n\n");
        let routes = vec![
            mock_http(
                StatusCode::OK,
                "text/event-stream",
                Bytes::from(bytes),
                true,
            )
            .await,
        ];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(
            runtime.clone(),
            headers,
            "responses",
            json!({"stream":true}),
        )
        .await;
        let mut stream = response.into_body().into_data_stream();
        assert!(stream.next().await.unwrap().is_err());
        drop(stream);
        assert_eq!(runtime.route_completions[0].load(Ordering::Relaxed), 0);
        assert_local_capacity_quarantined(&runtime).await;
    }
}

#[test]
fn response_tool_calls_require_complete_continuable_fields() {
    for output_item in [
        json!({"type":"function_call","name":"echo","arguments":"{}"}),
        json!({"type":"function_call","call_id":"c1","arguments":"{}"}),
        json!({"type":"function_call","call_id":"c1","name":"echo"}),
    ] {
        let payload = json!({"object":"response","model":"fixture","status":"completed","output":[output_item]});
        assert!(
            !super::upstream::valid_responses(&payload, "fixture", true),
            "{payload}"
        );
    }
}

#[tokio::test]
async fn timeout_fix_retry_floor_prevents_late_replay_and_quarantines_capacity() {
    let routes = vec![
        mock_http(
            StatusCode::OK,
            "application/json",
            Bytes::from_static(b"{}"),
            true,
        )
        .await,
        mock_route(json!({"model":"fixture","choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]})).await,
    ];
    let (_dir, runtime, headers) = fixture_with_policy(
        &routes,
        "chat",
        json!({"class_timeout_budgets":{"test":{"attempt_seconds":2,"total_seconds":3,"min_retry_seconds":2}}}),
    );
    let response = invoke(runtime.clone(), headers, "chat", json!({})).await;
    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"]["code"],
        "timeout_budget"
    );
    assert_eq!(routes[0].calls.load(Ordering::Relaxed), 1);
    assert_eq!(routes[1].calls.load(Ordering::Relaxed), 0);
    assert_local_capacity_quarantined(&runtime).await;
    assert_eq!(runtime.semaphores[1].available_permits(), 1);
    assert_eq!(
        runtime.auth.read().unwrap().credentials["fixture"]
            .class_semaphore
            .available_permits(),
        8
    );
}

#[tokio::test]
async fn timeout_fix_nonstream_deadline_preserves_existing_qualification() {
    let routes = vec![
        mock_http(
            StatusCode::OK,
            "application/json",
            Bytes::from_static(b"{}"),
            true,
        )
        .await,
    ];
    let (_dir, runtime, headers) = fixture_with_policy(
        &routes,
        "chat",
        json!({"class_timeout_budgets":{"test":{"attempt_seconds":1,"total_seconds":1}}}),
    );
    let qualified = runtime.observations.lock().unwrap()[0].qualified;
    let response = invoke(runtime.clone(), headers, "chat", json!({})).await;
    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    drop(response);
    let observations = runtime.observations.lock().unwrap();
    assert_eq!(observations[0].qualified, qualified);
    assert_eq!(observations[0].status, RouteStatus::Serving);
    assert_eq!(observations[0].failures, 0);
    assert!(observations[0].cooldown_until.is_none());
    assert_eq!(runtime.route_failure_events[0].load(Ordering::Relaxed), 0);
    assert_local_capacity_quarantined(&runtime).await;
    assert_eq!(
        runtime.auth.read().unwrap().credentials["fixture"]
            .class_semaphore
            .available_permits(),
        8
    );
}

#[tokio::test]
async fn timeout_fix_early_failures_still_retry_with_sufficient_budget() {
    for code in [
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::TOO_MANY_REQUESTS,
    ] {
        let routes = vec![
            mock_http(code, "application/json", Bytes::from_static(b"{}"), false).await,
            mock_route(json!({"model":"fixture","choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]})).await,
        ];
        let (_dir, runtime, headers) = fixture_with_policy(
            &routes,
            "chat",
            json!({"class_timeout_budgets":{"test":{"attempt_seconds":2,"total_seconds":3,"min_retry_seconds":2}}}),
        );
        let response = invoke(runtime.clone(), headers, "chat", json!({})).await;
        assert_eq!(response.status(), StatusCode::OK);
        drop(response);
        assert_eq!(routes[1].calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            runtime.observations.lock().unwrap()[0].status,
            RouteStatus::CoolingDown
        );
        assert!(
            runtime
                .semaphores
                .iter()
                .all(|s| s.available_permits() == 1)
        );
    }
}

#[tokio::test]
async fn timeout_fix_retry_floor_is_disabled_by_default() {
    for policy in
        [json!({"class_timeout_budgets":{"test":{"attempt_seconds":1,"total_seconds":2}}})]
    {
        let routes = vec![
            mock_http(
                StatusCode::OK,
                "application/json",
                Bytes::from_static(b"{}"),
                true,
            )
            .await,
            mock_route(json!({"model":"fixture","choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]})).await,
        ];
        let (_dir, runtime, headers) = fixture_with_policy(&routes, "chat", policy);
        let response = invoke(runtime.clone(), headers, "chat", json!({})).await;
        assert_eq!(response.status(), StatusCode::OK);
        drop(response);
        assert_eq!(routes[1].calls.load(Ordering::Relaxed), 1);
    }
}

#[tokio::test]
async fn managed_chat_stream_keeps_one_completion_id() {
    let ids = ("chatcmpl-original", "chatcmpl-changed");
    for (case, change_at) in [
        ("delta", Some(2)),
        ("terminal", Some(3)),
        ("usage", Some(4)),
        ("non-string ID", Some(2)),
        ("stable", None),
    ] {
        let mut upstream = String::new();
        for (idx, mut event) in [
            json!({"choices":[{"index":0,"delta":{"content":"prefix"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"content":"without-id"}}]}),
            json!({"choices":[{"index":0,"delta":{"content":"suffix"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}),
        ].into_iter().enumerate() {
            event["model"] = json!("fixture");
            if case == "non-string ID" && change_at == Some(idx) {
                event["id"] = Value::Null;
            } else if idx != 1 {
                event["id"] = json!(if change_at == Some(idx) { ids.1 } else { ids.0 });
            }
            upstream.push_str(&format!("data: {event}\n\n"));
        }
        upstream.push_str("data: [DONE]\n\n");
        let routes = [
            mock_http(
                StatusCode::OK,
                "text/event-stream",
                Bytes::from(upstream),
                true,
            )
            .await,
            mock_route(json!({"model":"fixture","choices":[{"message":{"content":"replayed"}}]}))
                .await,
        ];
        let (_dir, runtime, headers) = fixture(&routes, "chat");
        let response = invoke(runtime.clone(), headers, "chat", json!({"stream":true})).await;
        assert_eq!(response.status(), StatusCode::OK, "{case}");
        let mut stream = response.into_body().into_data_stream();
        let mut frames = Vec::new();
        let mut failures = 0;
        while let Some(chunk) = tokio::time::timeout(Duration::from_millis(500), stream.next())
            .await
            .unwrap()
        {
            match chunk {
                Ok(chunk) => frames.push(String::from_utf8(chunk.to_vec()).unwrap()),
                Err(error) => {
                    assert!(!error.to_string().contains(ids.1));
                    failures += 1;
                }
            }
        }
        assert_eq!(failures, u64::from(change_at.is_some()), "{case}");
        assert_eq!(frames.len(), change_at.unwrap_or(6), "{case}");
        assert!(
            frames[0].contains("prefix") && frames[0].contains(ids.0),
            "{case}"
        );
        assert!(
            frames[1].contains("without-id") && !frames[1].contains(ids.0),
            "{case}"
        );
        assert!(frames.iter().all(|frame| !frame.contains(ids.1)), "{case}");
        assert_eq!(
            frames.iter().any(|frame| frame.contains("[DONE]")),
            change_at.is_none(),
            "{case}"
        );
        assert_eq!(
            runtime.route_completions[0].load(Ordering::Relaxed),
            u64::from(change_at.is_none())
        );
        assert_eq!(runtime.upstream_errors.load(Ordering::Relaxed), failures);
        assert_eq!(routes[1].calls.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn managed_responses_normalizes_nullable_structured_text_controls() {
    use axum::response::IntoResponse;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let texts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let calls = Arc::new(AtomicU64::new(0));
    let upstream = {
        let texts = texts.clone();
        let calls = calls.clone();
        post(move |axum::Json(request): axum::Json<Value>| {
            let texts = texts.clone();
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::Relaxed);
                texts.lock().unwrap().push(request.get("text").cloned());
                let output = "{\"notebooks\":2}";
                let reply = json!({"object":"response","model":"fixture","status":"completed",
                "output":[{"type":"message","status":"completed","content":[
                    {"type":"output_text","text":output}
                ]}]});
                if request["stream"] == true {
                    let prefix = json!({"type":"response.output_text.delta","delta":output});
                    let completed = json!({"type":"response.completed","response":reply});
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        format!("data: {prefix}\n\ndata: {completed}\n\n"),
                    )
                        .into_response()
                } else {
                    axum::Json(reply).into_response()
                }
            }
        })
    };
    let upstream = Router::new().route("/v1/responses", upstream);
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let routes = [MockRoute {
        address,
        task,
        calls,
    }];
    let caps = json!(["text", "responses", "json_schema", "responses_json_schema"]);
    let runtime_for = |capabilities: Value| {
        fixture_with_policy(
            &routes,
            "chat",
            json!({
                "routes":[{"name":"route-0","kind":"local","base_url":format!("http://{address}/v1"),
                    "model":"fixture","safe_concurrency":1,"context_limit":4096,
                    "adapter_version":"fixture","streaming":true,"enabled":true,"capabilities":caps}],
                "aliases":{"test":{"context_limit":4096,"streaming":true,
                    "routes":[{"route":"route-0","priority":0}],"capabilities":capabilities}}
            }),
        )
    };
    let (_dir, runtime, headers) = runtime_for(caps.clone());
    let (_weak_dir, weak, weak_headers) = runtime_for(json!(["text", "responses", "json_schema"]));
    let schema = json!({"type":"json_schema","name":"inventory_count",
        "schema":{"type":"object","properties":{"notebooks":{"type":"integer"}},
            "required":["notebooks"],"additionalProperties":false}});
    let mut nullable = schema.clone();
    nullable["strict"] = Value::Null;
    let mut explicit = schema.clone();
    explicit["strict"] = json!(false);
    let mut invalid = schema.clone();
    invalid["strict"] = json!("true");
    for stream in [false, true] {
        for (text, expected) in [
            (json!({"format":schema}), Some(json!({"format":schema}))),
            (json!({"format":nullable}), Some(json!({"format":schema}))),
            (
                json!({"format":explicit,"verbosity":null}),
                Some(json!({"format":explicit})),
            ),
            (
                json!({"format":nullable,"verbosity":null}),
                Some(json!({"format":schema})),
            ),
            (
                json!({"format":explicit,"verbosity":"low"}),
                Some(json!({"format":explicit,"verbosity":"low"})),
            ),
            (json!({"verbosity":null}), None),
        ] {
            let reply = invoke(
                runtime.clone(),
                headers.clone(),
                "responses",
                json!({"stream":stream,"store":false,"text":text}),
            )
            .await;
            let status = reply.status();
            let bytes = axum::body::to_bytes(reply.into_body(), 8192).await.unwrap();
            let body = String::from_utf8_lossy(&bytes);
            assert_eq!(status, StatusCode::OK, "{text}: {body}");
            if stream {
                assert!(body.contains("response.completed"), "{body}");
            } else {
                let decoded: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(
                    decoded["output"][0]["content"][0]["text"],
                    "{\"notebooks\":2}"
                );
            }
            assert_eq!(texts.lock().unwrap().last(), Some(&expected));
        }
        let before = routes[0].calls.load(Ordering::Relaxed);
        for text in [
            json!({"format":invalid}),
            json!({"format":schema,"verbosity":"unknown"}),
            json!({"format":{"type":"json_object","strict":null}}),
            json!({"format":null}),
            Value::Null,
        ] {
            let reply = invoke(
                runtime.clone(),
                headers.clone(),
                "responses",
                json!({"stream":stream,"text":text}),
            )
            .await;
            assert_eq!(reply.status(), StatusCode::BAD_REQUEST, "{text}");
        }
        let rejected = invoke(
            weak.clone(),
            weak_headers.clone(),
            "responses",
            json!({
                "stream":stream,"text":{"format":nullable,"verbosity":null}
            }),
        )
        .await;
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
        assert!(
            String::from_utf8_lossy(
                &axum::body::to_bytes(rejected.into_body(), 4096)
                    .await
                    .unwrap()
            )
            .contains("Model does not support Responses JSON schema")
        );
        assert_eq!(routes[0].calls.load(Ordering::Relaxed), before);
    }
}
