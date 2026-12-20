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
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap()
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
