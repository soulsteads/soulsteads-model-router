use serde_json::{Value, json};

fn completion(choices: Value) -> Value {
    json!({
        "model": "test-model",
        "object": "chat.completion",
        "choices": choices,
    })
}

fn choice(index: usize, message: Value) -> Value {
    json!({
        "index": index,
        "message": message,
        "finish_reason": "stop",
    })
}

fn text_message() -> Value {
    json!({"role": "assistant", "content": "hello"})
}

fn valid(payload: &Value) -> bool {
    crate::upstream::valid_chat(payload, "test-model")
}

#[test]
fn managed_chat_accepts_null_tool_calls_for_text_reply() {
    let mut message = text_message();
    message["tool_calls"] = Value::Null;
    assert!(valid(&completion(json!([choice(0, message)]))));
}
