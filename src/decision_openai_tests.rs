use super::*;

fn project(value: &Value, alias: &str, surface: Surface) -> Validation<Plan> {
    project_request(value, &serde_json::to_vec(value).unwrap(), alias, surface)
}

#[test]
fn openai_text_history_projects_to_one_noul_question() {
    let chat = json!({
        "model":"decide",
        "messages":[
            {"role":"system","content":"Use only the supplied evidence."},
            {"role":"assistant","content":"I can classify it."},
            {"role":"user","content":[{"type":"text","text":"Color: blue."},
                                     {"type":"text","text":"Is it green?"}]}
        ]
    });
    let plan = project(&chat, "decide", Surface::Chat).unwrap();
    assert!(plan.fields.is_none());
    assert_eq!(plan.request.state["messages"][0]["role"], "system");
    assert_eq!(
        plan.request.state["messages"][2]["content"],
        "Color: blue.\nIs it green?"
    );
    assert_eq!(plan.request.questions[PLAIN_QUESTION]["type"], "noul");
    for (p, expected) in [(0.499_999, "no"), (0.5, "yes"), (0.9, "yes")] {
        let reply = json!({"answers":{(PLAIN_QUESTION):{"type":"noul","noul":p}}});
        assert_eq!(project_answer(&reply, None), expected);
    }

    let responses = json!({"model":"decide","instructions":"Use supplied evidence.",
        "input":"Color: blue. Is it green?"});
    let plan = project(&responses, "decide", Surface::Responses).unwrap();
    assert_eq!(plan.request.state["messages"][0]["role"], "developer");
    assert_eq!(plan.request.state["messages"][1]["role"], "user");
}

#[test]
fn responses_accepts_completed_assistant_text_for_stateless_replay() {
    let completed = output_message("msg_fixture", "completed", json!([output_part("yes")]));
    let request = json!({"model":"decide","input":[
        {"role":"user","content":"Is the light on?"},
        completed,
        {"role":"user","content":"Is the light still on?"}
    ]});
    let plan = project(&request, "decide", Surface::Responses).unwrap();
    assert_eq!(
        plan.request.state["messages"][1],
        json!({"role":"assistant","content":"yes"})
    );

    for (path, value) in [
        ("/status", json!("in_progress")),
        ("/id", json!("")),
        ("/role", json!("user")),
        ("/content/0/type", json!("input_text")),
        ("/content/0/annotations", json!([{"type":"file_citation"}])),
    ] {
        let mut invalid = request.clone();
        *invalid["input"][1].pointer_mut(path).unwrap() = value;
        assert!(
            project(&invalid, "decide", Surface::Responses).is_err(),
            "{path}"
        );
    }
}

fn strict_schema() -> Value {
    json!({
        "name":"Decision","strict":true,
        "schema":{
            "type":"object","required":["enabled","quality","color"],"additionalProperties":false,
            "$defs":{"Shade":{"type":"string","enum":["red","blue"]}},
            "properties":{
                "enabled":{"type":"boolean","description":"Whether the feature is enabled."},
                "quality":{"type":"number","minimum":0,"maximum":1,
                           "description":"Probability the feature meets the requirements."},
                "color":{"$ref":"#/$defs/Shade","description":"Which color was chosen?"}
            }
        }
    })
}

#[test]
fn typed_schema_projects_and_recovers_boolean_enum_and_probability() {
    let chat = json!({
        "model":"decide","messages":[{"role":"user","content":"Classify the input."}],
        "response_format":{"type":"json_schema","json_schema":strict_schema()}
    });
    let plan = project(&chat, "decide", Surface::Chat).unwrap();
    let fields = plan.fields.unwrap();
    assert_eq!(
        &fields,
        &[
            (
                "color".into(),
                DecisionField::Choice(vec!["red".into(), "blue".into()])
            ),
            ("enabled".into(), DecisionField::Boolean),
            ("quality".into(), DecisionField::Probability)
        ]
    );
    assert_eq!(plan.request.questions[&answer_key(0)]["type"], "choice");
    assert_eq!(
        plan.request.questions[&answer_key(0)]["criteria"]["option1"],
        "blue"
    );
    let reply = json!({"answers":{
        (answer_key(0)):{"type":"choice","choice":"option1"},
        (answer_key(1)):{"type":"noul","noul":0.3},
        (answer_key(2)):{"type":"noul","noul":0.75},
    }});
    assert_eq!(
        serde_json::from_str::<Value>(&project_answer(&reply, Some(&fields))).unwrap(),
        json!({"color":"blue","enabled":false,"quality":0.75})
    );

    let mut format = strict_schema();
    format["type"] = json!("json_schema");
    let responses =
        json!({"model":"decide","input":"Classify the input.", "text":{"format":format}});
    let plan = project(&responses, "decide", Surface::Responses).unwrap();
    assert_eq!(plan.fields.unwrap(), fields);
}

#[test]
fn decision_alias_rejects_unsupported_controls_and_schema_features() {
    let base = json!({"model":"decide","messages":[{"role":"user","content":"Is it green?"}]});
    for (key, value) in [
        ("tools", json!([{"type":"function"}])),
        ("temperature", json!(0)),
        ("max_completion_tokens", json!(128)),
        ("store", json!(true)),
        ("n", json!(2)),
        ("stream_options", json!({"include_usage":true})),
    ] {
        let mut request = base.clone();
        request[key] = value;
        assert!(project(&request, "decide", Surface::Chat).is_err(), "{key}");
    }
    for (path, value) in [
        ("/strict", json!(false)),
        ("/schema/properties/quality/maximum", json!(10)),
        (
            "/schema/properties/color/$ref",
            json!("https://external.invalid/schema"),
        ),
        ("/schema/$defs/Shade/enum", json!(["a", "a"])),
        ("/schema/required", json!(["enabled", "quality"])),
        ("/schema/additionalProperties", json!(true)),
    ] {
        let mut schema = strict_schema();
        *schema.pointer_mut(path).unwrap() = value;
        let mut request = base.clone();
        request["response_format"] = json!({"type":"json_schema","json_schema":schema});
        assert!(
            project(&request, "decide", Surface::Chat).is_err(),
            "{path}"
        );
    }
    let input = json!({"model":"decide","input":[{"role":"user","content":[{"type":"input_image","image_url":"https://synthetic.invalid/image"}]}]});
    assert!(project(&input, "decide", Surface::Responses).is_err());
}

#[tokio::test]
async fn decision_sse_keeps_observed_usage_omissions_and_single_delta() {
    for (usage, expected_total) in [
        (None, None),
        (chat_usage(&json!({"usage":{"input_tokens":3}})), None),
        (
            chat_usage(&json!({"usage":{"input_tokens":3,"output_tokens":0}})),
            Some(3),
        ),
    ] {
        let response = chat_sse("chatcmpl-test", "decide", 12, "yes", true, usage.as_ref());
        let body = axum::body::to_bytes(response.into_body(), 2048)
            .await
            .unwrap();
        let wire = std::str::from_utf8(&body).unwrap();
        let chunks: Vec<Value> = wire
            .lines()
            .filter_map(|line| serde_json::from_str(line.strip_prefix("data: ")?).ok())
            .collect();
        assert_eq!(chunks.len(), if expected_total.is_some() { 4 } else { 3 });
        assert_eq!(chunks[0]["choices"][0]["delta"]["role"], "assistant");
        assert!(chunks[0]["choices"][0]["delta"].get("content").is_none());
        assert_eq!(chunks[1]["choices"][0]["delta"]["content"], "yes");
        assert_eq!(chunks[2]["choices"][0]["finish_reason"], "stop");
        assert_eq!(
            chunks.last().unwrap()["usage"]["total_tokens"].as_u64(),
            expected_total
        );
        assert!(wire.ends_with("data: [DONE]\n\n"));
    }
}

#[test]
fn strict_projection_follows_schema_wire_order_and_escapes_keys() {
    const SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"properties":{
        "zeta":{"type":"boolean"}, "a\"b":{"type":"boolean"}, "middle":{"type":"boolean"}
    },"required":["middle","zeta","a\"b"]}"#;
    let chat = format!(
        r#"{{"messages":[{{"role":"user","content":"test"}}],
        "response_format":{{"type":"json_schema","json_schema":
            {{"name":"Order","strict":true,"schema":{SCHEMA}}}}}}}"#
    );
    let responses = format!(
        r#"{{"input":"test","text":{{"format":
        {{"type":"json_schema","name":"Order","strict":true,"schema":{SCHEMA}}}}}}}"#
    );
    for (surface, raw) in [(Surface::Chat, chat), (Surface::Responses, responses)] {
        let value = systemone::unique_json(raw.as_bytes()).unwrap();
        let plan = project_request(&value, raw.as_bytes(), "decide", surface).unwrap();
        let reply = json!({"answers":{
            (answer_key(0)):{"type":"noul","noul":0.9},
            (answer_key(1)):{"type":"noul","noul":0.2},
            (answer_key(2)):{"type":"noul","noul":0.8}
        }});
        let output = project_answer(&reply, plan.fields.as_deref());
        assert_eq!(output, r#"{"zeta":true,"a\"b":false,"middle":true}"#);
    }
}
