use super::validate_responses_request;
use crate::config::{self, Endpoint};
use serde_json::{Value, json};

fn alias() -> config::Alias {
    config::Alias {
        passthrough_route: None,
        context_limit: 10000,
        tokenizer: None,
        endpoint: Endpoint::Chat,
        routes: Vec::new(),
        capabilities: vec!["text".into(), "responses".into()],
        streaming: true,
    }
}

fn validate(input_item: Value) -> Result<(), axum::response::Response> {
    let request = json!({
        "model": "inventory",
        "input": [
            json!({"role": "user", "content": "Choose a sample inventory tag."}),
            input_item,
            json!({"role": "user", "content": "Repeat the tag you chose."}),
        ],
        "store": false,
    });
    validate_responses_request(&request, &alias(), None, false).map(|_| ())
}

#[test]
fn managed_responses_accepts_empty_annotations_on_assistant_output_text_replay() {
    assert!(
        validate(json!({
            "type": "message",
            "role": "assistant",
            "content": [{
                "type": "output_text",
                "text": "inventory-tag-amber-271",
                "annotations": [],
            }],
        }))
        .is_ok()
    );
}

#[test]
fn managed_responses_rejects_nonempty_output_text_annotations() {
    assert!(
        validate(json!({
            "type": "message",
            "role": "assistant",
            "content": [{
                "type": "output_text",
                "text": "inventory-tag-amber-271",
                "annotations": [{"type": "url_citation"}],
            }],
        }))
        .is_err()
    );
}

#[test]
fn managed_responses_rejects_malformed_output_text_annotations() {
    assert!(
        validate(json!({
            "type": "message",
            "role": "assistant",
            "content": [{
                "type": "output_text",
                "text": "inventory-tag-amber-271",
                "annotations": null,
            }],
        }))
        .is_err()
    );
}

#[test]
fn managed_responses_does_not_allow_annotations_on_user_input_text() {
    assert!(
        validate(json!({
            "type": "message",
            "role": "user",
            "content": [{
                "type": "input_text",
                "text": "inventory-tag-amber-271",
                "annotations": [],
            }],
        }))
        .is_err()
    );
}
