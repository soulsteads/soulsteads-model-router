use super::*;

#[test]
fn later_tool_fragment_with_null_id_and_name_is_valid() {
    let payload = json!({
        "id": "chatcmpl-1",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "model",
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": null,
                    "type": "function",
                    "function": {"name": null, "arguments": "{}"}
                }]
            },
            "finish_reason": null
        }]
    });

    assert!(valid_chat_chunk(&payload, "model"));
}

#[test]
fn later_null_tool_identity_fragment_preserves_earlier_metadata() {
    let mut tools = ChatToolFragments::default();
    let initial = json!({
        "choices": [{
            "index": 0,
            "delta": {"tool_calls": [{
                "index": 0,
                "id": "call-1",
                "type": "function",
                "function": {"name": "lookup", "arguments": "{"}
            }]}
        }]
    });
    let later = json!({
        "choices": [{
            "index": 0,
            "delta": {"tool_calls": [{
                "index": 0,
                "id": null,
                "type": "function",
                "function": {"name": null, "arguments": "}"}
            }]},
            "finish_reason": "tool_calls"
        }]
    });

    tools.absorb(&initial).unwrap();
    tools.absorb(&later).unwrap();

    assert!(tools.choices_complete());
    assert!(tools.complete("model".into()));
}

#[test]
fn chat_done_without_choice_finish_reason_is_rejected() {
    let payload = json!({
        "id": "chatcmpl-1",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "model",
        "choices": [{
            "index": 0,
            "delta": {"content": "hello"},
            "finish_reason": null
        }]
    });
    let mut tools = ChatToolFragments::default();
    tools.absorb(&payload).unwrap();
    let event = SseEvent {
        data: Some(b"[DONE]".to_vec()),
        fields: Vec::new(),
        event: None,
    };
    let result = normalize_event(
        event,
        "alias",
        "model",
        false,
        false,
        &mut ResponseStreamState::default(),
        &mut tools,
    );

    assert!(result.is_err());
}

#[test]
fn chat_done_with_non_contiguous_choice_indexes_is_rejected() {
    let payload = json!({
        "id": "chatcmpl-1",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "model",
        "choices": [{
            "index": 1,
            "delta": {"content": "hello"},
            "finish_reason": "stop"
        }]
    });
    let mut tools = ChatToolFragments::default();
    tools.absorb(&payload).unwrap();
    let event = SseEvent {
        data: Some(b"[DONE]".to_vec()),
        fields: Vec::new(),
        event: None,
    };
    let result = normalize_event(
        event,
        "alias",
        "model",
        false,
        false,
        &mut ResponseStreamState::default(),
        &mut tools,
    );

    assert!(result.is_err());
}

#[test]
fn every_contiguous_chat_choice_must_finish_before_done() {
    let payload = json!({
        "id": "chatcmpl-1",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "model",
        "choices": [
            {"index": 0, "delta": {"content": "a"}, "finish_reason": "stop"},
            {"index": 1, "delta": {"content": "b"}, "finish_reason": "stop"}
        ]
    });
    let mut tools = ChatToolFragments::default();
    tools.absorb(&payload).unwrap();
    let event = SseEvent {
        data: Some(b"[DONE]".to_vec()),
        fields: Vec::new(),
        event: None,
    };
    let result = normalize_event(
        event,
        "alias",
        "model",
        false,
        false,
        &mut ResponseStreamState::default(),
        &mut tools,
    );

    assert!(result.is_ok());
}

#[test]
fn requested_choice_count_must_be_complete_before_done() {
    let payload = json!({
        "id": "chatcmpl-1",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "model",
        "choices": [
            {"index": 0, "delta": {}, "finish_reason": "stop"},
            {"index": 1, "delta": {}, "finish_reason": "stop"}
        ]
    });
    let mut tools = ChatToolFragments {
        expected_choices: Some(2),
        ..ChatToolFragments::default()
    };
    tools.absorb(&payload).unwrap();
    let event = SseEvent {
        data: Some(b"[DONE]".to_vec()),
        fields: Vec::new(),
        event: None,
    };

    let result = normalize_event(
        event,
        "alias",
        "model",
        false,
        false,
        &mut ResponseStreamState::default(),
        &mut tools,
    );

    assert!(result.is_ok());
}

#[test]
fn done_is_rejected_when_requested_choice_is_missing() {
    let payload = json!({
        "id": "chatcmpl-1",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "model",
        "choices": [
            {"index": 0, "delta": {}, "finish_reason": "stop"}
        ]
    });
    let mut tools = ChatToolFragments {
        expected_choices: Some(2),
        ..ChatToolFragments::default()
    };
    tools.absorb(&payload).unwrap();
    let event = SseEvent {
        data: Some(b"[DONE]".to_vec()),
        fields: Vec::new(),
        event: None,
    };

    let result = normalize_event(
        event,
        "alias",
        "model",
        false,
        false,
        &mut ResponseStreamState::default(),
        &mut tools,
    );

    assert!(result.is_err());
}

#[test]
fn multi_choice_stream_requires_an_explicit_zero_index() {
    let mut tools = ChatToolFragments {
        expected_choices: Some(2),
        ..ChatToolFragments::default()
    };
    let chunk = json!({"model":"model","choices":[{"delta":{},"finish_reason":"stop"},{"index":1,"delta":{},"finish_reason":"stop"}]});
    let result = normalize_event(
        SseEvent {
            data: Some(chunk.to_string().into_bytes()),
            fields: Vec::new(),
            event: None,
        },
        "alias",
        "model",
        false,
        false,
        &mut ResponseStreamState::default(),
        &mut tools,
    );
    assert!(
        result.is_err(),
        "accepted a multi-choice chunk with an omitted index"
    );
}

#[test]
fn release_managed_stream_accepts_null_tool_call_container() {
    let mut tools = ChatToolFragments {
        expected_choices: Some(1),
        ..ChatToolFragments::default()
    };
    let mut response_state = ResponseStreamState::default();
    let chunk = json!({"model":"model","choices":[{"index":0,"delta":{"content":"Inventory is ready.","tool_calls":null},"finish_reason":"stop"}]});
    let result = normalize_event(
        SseEvent {
            data: Some(chunk.to_string().into_bytes()),
            fields: Vec::new(),
            event: None,
        },
        "alias",
        "model",
        false,
        false,
        &mut response_state,
        &mut tools,
    );
    assert!(
        result.is_ok(),
        "valid null tool-call container was rejected"
    );
    let terminal = normalize_event(
        SseEvent {
            data: Some(b"[DONE]".to_vec()),
            fields: Vec::new(),
            event: None,
        },
        "alias",
        "model",
        false,
        false,
        &mut response_state,
        &mut tools,
    );
    assert!(terminal.is_ok(), "normal text completion did not finish");
}

fn stream_chunk_result(
    reported: &str,
    expected: ExpectedModel<'_>,
) -> Result<(Vec<u8>, bool, bool, bool), StreamFailure> {
    let chunk = json!({"model":reported,"choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]});
    normalize_event(
        SseEvent {
            data: Some(chunk.to_string().into_bytes()),
            fields: Vec::new(),
            event: None,
        },
        "alias",
        expected,
        false,
        false,
        &mut ResponseStreamState::default(),
        &mut ChatToolFragments {
            expected_choices: Some(1),
            ..ChatToolFragments::default()
        },
    )
}

#[test]
fn cloud_stream_accepts_a_dated_snapshot_of_the_requested_model() {
    let cloud = ExpectedModel::new("gpt-4o", RouteKind::Cloud);
    assert!(stream_chunk_result("gpt-4o", cloud).is_ok());
    assert!(stream_chunk_result("gpt-4o-2024-08-06", cloud).is_ok());
    assert!(
        stream_chunk_result("gpt-4o-mini", cloud).is_ok(),
        "any `-` suffix names a variant of the same family"
    );
    assert!(stream_chunk_result("gpt-4", cloud).is_err());
    assert!(stream_chunk_result("gpt-4ox", cloud).is_err());
    assert!(stream_chunk_result("other-model", cloud).is_err());
}

#[test]
fn local_stream_keeps_exact_model_matching() {
    let local = ExpectedModel::new("qwen", RouteKind::Local);
    assert!(stream_chunk_result("qwen", local).is_ok());
    assert!(stream_chunk_result("qwen-2024-08-06", local).is_err());
}

#[test]
fn cloud_tool_calls_complete_under_a_dated_model() {
    let mut tools = ChatToolFragments {
        expected_choices: Some(1),
        ..ChatToolFragments::default()
    };
    tools
        .absorb(&json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"lookup","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}))
        .unwrap();
    assert!(tools.complete(ExpectedModel::new("gpt-4o", RouteKind::Cloud)));
}
