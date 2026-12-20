//! OpenAI text and structured output adapters for the System One decision route.

use super::*;
use serde_json::Map;
use systemone::{DecisionRequest, invalid, name};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Surface {
    Chat,
    Responses,
}

impl Surface {
    pub(super) fn from_path(path: &str) -> Option<Self> {
        match path {
            "/chat/completions" => Some(Self::Chat),
            "/responses" => Some(Self::Responses),
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq)]
enum DecisionField {
    Boolean,
    Choice(Vec<String>),
    Probability,
}

struct Plan {
    request: DecisionRequest,
    fields: Option<Vec<(String, DecisionField)>>,
    format: Option<Value>,
    stream: bool,
    include_usage: bool,
}

const PLAIN_QUESTION: &str = "answer";
const PLAIN_INSTRUCTIONS: &str = "Answer the yes-or-no question in the final user message. A true result means the answer is yes.";

type Validation<T> = Result<T, &'static str>;

fn keys_allowed(value: &Map<String, Value>, allowed: &[&str]) -> bool {
    value.keys().all(|key| allowed.contains(&key.as_str()))
}

fn optional_text(value: Option<&Value>) -> bool {
    value.is_none_or(Value::is_string)
}

fn optional_bool(value: Option<&Value>, default: bool) -> Validation<bool> {
    value
        .map(|value| value.as_bool().ok_or("Expected a boolean OpenAI option"))
        .unwrap_or(Ok(default))
}

fn message_text(content: &Value, surface: Surface, replay: bool) -> Validation<String> {
    if let Some(text) = content.as_str().filter(|_| !replay) {
        return (!text.trim().is_empty())
            .then(|| text.to_owned())
            .ok_or("Decision messages must contain text");
    }
    let parts = content
        .as_array()
        .filter(|parts| !parts.is_empty())
        .ok_or("Decision messages must contain text")?;
    let kind = if replay {
        "output_text"
    } else if surface == Surface::Chat {
        "text"
    } else {
        "input_text"
    };
    let text: Option<Vec<_>> = parts
        .iter()
        .map(|part| {
            let part = part.as_object()?;
            let allowed = if replay {
                keys_allowed(part, &["type", "text", "annotations"])
                    && part
                        .get("annotations")
                        .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty))
            } else {
                keys_allowed(part, &["type", "text"])
            };
            (allowed && part["type"] == kind)
                .then(|| part.get("text").and_then(Value::as_str))
                .flatten()
        })
        .collect();
    text.map(|parts| parts.join("\n"))
        .filter(|text| !text.trim().is_empty())
        .ok_or("Decision aliases accept text only; images, files and audio are unsupported")
}

fn decision_state(body: &Map<String, Value>, surface: Surface) -> Validation<Value> {
    let mut messages = Vec::new();
    if let Some(instructions) = body.get("instructions") {
        let instructions = instructions
            .as_str()
            .ok_or("Responses instructions must be text")?;
        if !instructions.trim().is_empty() {
            messages.push(json!({"role":"developer","content":instructions}));
        }
    }
    let input = if surface == Surface::Chat {
        body.get("messages")
    } else {
        body.get("input")
    }
    .ok_or("Send Chat messages or Responses input to the decision alias")?;
    if surface == Surface::Responses && input.is_string() {
        messages.push(json!({"role":"user","content":message_text(input, surface, false)?}));
    } else {
        let items = input
            .as_array()
            .filter(|items| !items.is_empty())
            .ok_or("Expected an array of text messages")?;
        for message in items {
            let item = message.as_object().ok_or("Expected text messages")?;
            let Some(role @ ("system" | "developer" | "user" | "assistant")) =
                item.get("role").and_then(Value::as_str)
            else {
                return Err(
                    "Decision aliases accept system, developer, user and assistant messages",
                );
            };
            let replay = surface == Surface::Responses
                && role == "assistant"
                && item.get("type").and_then(Value::as_str) == Some("message")
                && item.get("status").and_then(Value::as_str) == Some("completed")
                && item
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.trim().is_empty());
            let fields: &[&str] = if replay {
                &["role", "content", "type", "id", "status"]
            } else if surface == Surface::Chat {
                &["role", "content"]
            } else {
                &["role", "content", "type"]
            };
            if !keys_allowed(item, fields) || item.get("type").is_some_and(|kind| kind != "message")
            {
                return Err(
                    "Decision aliases accept text messages and no tool or stateful history",
                );
            }
            let content = item
                .get("content")
                .ok_or("Decision message is missing content")?;
            messages.push(json!({"role":role,"content":message_text(content, surface, replay)?}));
        }
    }
    if messages
        .last()
        .is_none_or(|message| message["role"] != "user")
    {
        return Err("The final decision message must have the user role");
    }
    Ok(json!({"messages":messages}))
}

fn option_key(index: usize) -> String {
    format!("option{index}")
}

fn answer_key(index: usize) -> String {
    format!("question{index}")
}

fn parse_field(root: &Value, field: &Value) -> Validation<(DecisionField, String)> {
    let outer = field
        .as_object()
        .ok_or("Schema properties must be typed objects")?;
    let shape = if let Some(reference) = outer.get("$ref") {
        if !keys_allowed(outer, &["$ref", "title", "description"]) {
            return Err("Referenced decision fields may only add a title or description");
        }
        let pointer = reference
            .as_str()
            .and_then(|reference| reference.strip_prefix('#'))
            .filter(|pointer| {
                pointer
                    .strip_prefix("/$defs/")
                    .is_some_and(|id| !id.is_empty() && !id.contains('/'))
            })
            .ok_or("Only direct local references to schema definitions are supported")?;
        root.pointer(pointer)
            .and_then(Value::as_object)
            .ok_or("Unknown decision schema definition")?
    } else {
        outer
    };
    if !optional_text(outer.get("title"))
        || !optional_text(outer.get("description"))
        || !optional_text(shape.get("title"))
        || !optional_text(shape.get("description"))
    {
        return Err("Decision schema titles and descriptions must be text");
    }
    let rules = match shape.get("type").and_then(Value::as_str) {
        Some("boolean") if keys_allowed(shape, &["type", "title", "description"]) => {
            DecisionField::Boolean
        }
        Some("string")
            if keys_allowed(shape, &["type", "title", "description", "enum", "const"]) =>
        {
            let options = match (shape.get("enum"), shape.get("const")) {
                (Some(Value::Array(options)), None) => options.iter().collect::<Vec<_>>(),
                (None, Some(value)) => vec![value],
                _ => return Err("String decision fields must declare enum options or a constant"),
            };
            if !(1..=255).contains(&options.len()) {
                return Err("String decisions require one to 255 unique text options");
            }
            let mut seen = std::collections::HashSet::with_capacity(options.len());
            let mut result = Vec::with_capacity(options.len());
            for option in options {
                let option = option.as_str().filter(|text| name(text)).ok_or(
                    "String decisions require non-empty text options of at most 128 bytes",
                )?;
                if !seen.insert(option) {
                    return Err("String decisions require unique options");
                }
                result.push(option.to_owned());
            }
            DecisionField::Choice(result)
        }
        Some("number")
            if keys_allowed(
                shape,
                &["type", "title", "description", "minimum", "maximum"],
            ) && shape.get("minimum").and_then(Value::as_f64) == Some(0.0)
                && shape.get("maximum").and_then(Value::as_f64) == Some(1.0) =>
        {
            DecisionField::Probability
        }
        _ => {
            return Err(
                "Supported schema fields are boolean, string enum and number with minimum 0 and maximum 1",
            );
        }
    };
    let description = outer
        .get("description")
        .or_else(|| shape.get("description"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Ok((rules, description))
}

fn schema_fields(
    root: &Value,
    order: &[String],
) -> Validation<Vec<(String, DecisionField, String)>> {
    let schema = root
        .as_object()
        .ok_or("Decision json_schema must be an object")?;
    if !keys_allowed(
        schema,
        &[
            "type",
            "title",
            "description",
            "properties",
            "required",
            "additionalProperties",
            "$defs",
        ],
    ) || schema.get("type").and_then(Value::as_str) != Some("object")
        || schema.get("additionalProperties") != Some(&Value::Bool(false))
        || schema
            .get("$defs")
            .is_some_and(|definitions| !definitions.is_object())
        || !optional_text(schema.get("title"))
        || !optional_text(schema.get("description"))
    {
        return Err(
            "Decision json_schema requires an object with additionalProperties set to false",
        );
    }
    let props = schema
        .get("properties")
        .and_then(Value::as_object)
        .filter(|props| (1..=4).contains(&props.len()))
        .ok_or("Decision json_schema requires one to four properties")?;
    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .ok_or("Every property must be required in decision json_schema")?;
    let required: std::collections::HashSet<_> =
        required.iter().filter_map(Value::as_str).collect();
    if required.len() != props.len()
        || schema["required"]
            .as_array()
            .is_none_or(|items| items.len() != props.len())
        || !props
            .keys()
            .all(|key| name(key) && required.contains(key.as_str()))
    {
        return Err("Every decision property must have a unique name and be required");
    }
    if order.len() != props.len() || order.iter().any(|key| !props.contains_key(key)) {
        return Err("Decision json_schema property order is unavailable");
    }
    order
        .iter()
        .map(|key| {
            let (rules, description) = parse_field(root, &props[key])?;
            Ok((key.to_owned(), rules, description))
        })
        .collect()
}

fn provider_question(
    property: &str,
    field: &DecisionField,
    description: &str,
    schema_description: &str,
) -> Value {
    let subject = format!(
        "Use the conversation and answer the final user request for the field {property:?}. Output description: {schema_description}. Field description: {description}."
    );
    match field {
        DecisionField::Boolean | DecisionField::Probability => json!({
            "type":"noul",
            "instructions":format!("{subject} Evaluate whether the field's proposition is true.")
        }),
        DecisionField::Choice(options) => {
            let criteria: Map<String, Value> = options
                .iter()
                .enumerate()
                .map(|(index, option)| (option_key(index), json!(option)))
                .collect();
            json!({"type":"choice","instructions":format!("{subject} Select the option that fits best."),
                   "criteria":criteria})
        }
    }
}

fn request_options(body: &Map<String, Value>, surface: Surface) -> Validation<(bool, bool)> {
    let allowed: &[&str] = match surface {
        Surface::Chat => &[
            "model",
            "messages",
            "response_format",
            "stream",
            "stream_options",
            "n",
            "store",
            "tools",
            "tool_choice",
            "parallel_tool_calls",
        ],
        Surface::Responses => &[
            "model",
            "input",
            "instructions",
            "text",
            "stream",
            "store",
            "background",
            "tools",
            "tool_choice",
            "parallel_tool_calls",
            "include",
        ],
    };
    if body.keys().any(|key| {
        matches!(
            key.as_str(),
            "temperature"
                | "top_p"
                | "max_tokens"
                | "max_completion_tokens"
                | "max_output_tokens"
                | "reasoning"
        )
    }) {
        return Err(
            "Decision models do not support sampling, reasoning settings or generation token limits",
        );
    }
    if body
        .get("tools")
        .is_some_and(|value| value.as_array().is_none_or(|tools| !tools.is_empty()))
        || body.get("tool_choice").is_some_and(|value| value != "none")
        || optional_bool(body.get("parallel_tool_calls"), false)?
    {
        return Err("Decision aliases do not support tool calls");
    }
    if !keys_allowed(body, allowed) {
        return Err("Unsupported OpenAI request option for this decision alias");
    }
    if optional_bool(body.get("store"), false)?
        || optional_bool(body.get("background"), false)?
        || body
            .get("include")
            .is_some_and(|value| value.as_array().is_none_or(|items| !items.is_empty()))
    {
        return Err("Decision aliases support synchronous, stateless text responses only");
    }
    if body.get("n").is_some_and(|value| value.as_u64() != Some(1)) {
        return Err("Decision aliases produce one result; Chat n must equal 1");
    }
    let stream = optional_bool(body.get("stream"), false)?;
    let include_usage = if let Some(options) = body.get("stream_options") {
        let options = options
            .as_object()
            .filter(|options| stream && keys_allowed(options, &["include_usage"]))
            .ok_or("Chat stream_options accepts include_usage when stream is true")?;
        optional_bool(options.get("include_usage"), false)?
    } else {
        false
    };
    Ok((stream, include_usage))
}

fn response_format(body: &Map<String, Value>, surface: Surface) -> Validation<Option<Value>> {
    let format = if surface == Surface::Chat {
        body.get("response_format")
    } else if let Some(text) = body.get("text") {
        let text = text
            .as_object()
            .filter(|text| keys_allowed(text, &["format"]))
            .ok_or("Responses text options only support a format")?;
        text.get("format")
    } else {
        None
    };
    let Some(format) = format else {
        return Ok(None);
    };
    let fields = format
        .as_object()
        .ok_or("Expected an OpenAI text or strict json_schema format")?;
    match fields.get("type").and_then(Value::as_str) {
        Some("text") if fields.len() == 1 => Ok(None),
        Some("json_schema") => {
            let schema_format = if surface == Surface::Chat {
                if !keys_allowed(fields, &["type", "json_schema"]) {
                    return Err("Chat strict json_schema uses response_format.json_schema");
                }
                fields
                    .get("json_schema")
                    .and_then(Value::as_object)
                    .ok_or("Missing Chat json_schema")?
            } else {
                fields
            };
            let allowed = if surface == Surface::Chat {
                &["name", "description", "schema", "strict"][..]
            } else {
                &["type", "name", "description", "schema", "strict"][..]
            };
            if !keys_allowed(schema_format, allowed)
                || schema_format.get("strict") != Some(&Value::Bool(true))
                || !optional_text(schema_format.get("description"))
                || schema_format
                    .get("name")
                    .and_then(Value::as_str)
                    .is_none_or(|name| {
                        name.is_empty()
                            || name.len() > 64
                            || !name
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                    })
            {
                return Err("Decision json_schema requires strict true and a valid schema name");
            }
            if !schema_format.contains_key("schema") {
                return Err("Decision json_schema is missing its schema");
            }
            Ok(Some(Value::Object(schema_format.clone())))
        }
        _ => Err("Decision aliases support text or strict json_schema response formats"),
    }
}

// Capture only the wire order of the schema properties. The normal JSON
// representation and all existing serialization continue to use sorted maps.
fn property_order(bytes: &[u8], surface: Surface) -> serde_json::Result<Vec<String>> {
    #[derive(serde::Deserialize)]
    struct Chat {
        response_format: ChatFormat,
    }

    #[derive(serde::Deserialize)]
    struct ChatFormat {
        json_schema: Format,
    }

    #[derive(serde::Deserialize)]
    struct Responses {
        text: ResponsesText,
    }

    #[derive(serde::Deserialize)]
    struct ResponsesText {
        format: Format,
    }

    #[derive(serde::Deserialize)]
    struct Format {
        schema: Schema,
    }

    #[derive(serde::Deserialize)]
    struct Schema {
        #[serde(deserialize_with = "keys")]
        properties: Vec<String>,
    }

    fn keys<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
        struct Keys;
        impl<'de> serde::de::Visitor<'de> for Keys {
            type Value = Vec<String>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a decision property map")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                let mut names = Vec::new();
                while let Some((name, _)) = map.next_entry::<String, serde::de::IgnoredAny>()? {
                    names.push(name);
                }
                Ok(names)
            }
        }
        deserializer.deserialize_map(Keys)
    }

    let format = match surface {
        Surface::Chat => {
            serde_json::from_slice::<Chat>(bytes)?
                .response_format
                .json_schema
        }
        Surface::Responses => serde_json::from_slice::<Responses>(bytes)?.text.format,
    };
    Ok(format.schema.properties)
}

fn project_request(
    root: &Value,
    raw_body: &[u8],
    alias: &str,
    surface: Surface,
) -> Validation<Plan> {
    let body = root
        .as_object()
        .ok_or("Expected an OpenAI request object")?;
    let (stream, include_usage) = request_options(body, surface)?;
    let state = decision_state(body, surface)?;
    let format = response_format(body, surface)?;
    let mut questions = Map::new();
    let fields = if let Some(format) = &format {
        let schema = &format["schema"];
        let schema_description = format["description"]
            .as_str()
            .or_else(|| schema["description"].as_str())
            .unwrap_or_default();
        let order = property_order(raw_body, surface)
            .map_err(|_| "Decision json_schema properties must be an object")?;
        let fields = schema_fields(schema, &order)?;
        let mut output = Vec::with_capacity(fields.len());
        for (index, (property, field, description)) in fields.into_iter().enumerate() {
            questions.insert(
                answer_key(index),
                provider_question(&property, &field, &description, schema_description),
            );
            output.push((property, field));
        }
        Some(output)
    } else {
        questions.insert(
            PLAIN_QUESTION.to_owned(),
            json!({"type":"noul","instructions":PLAIN_INSTRUCTIONS}),
        );
        None
    };
    Ok(Plan {
        request: DecisionRequest {
            model: alias.to_owned(),
            state,
            questions,
        },
        fields,
        format,
        stream,
        include_usage,
    })
}

fn project_answer(reply: &Value, fields: Option<&[(String, DecisionField)]>) -> String {
    let answers = &reply["answers"];
    let Some(fields) = fields else {
        return if answers[PLAIN_QUESTION]["noul"]
            .as_f64()
            .expect("validated noul")
            >= 0.5
        {
            "yes".into()
        } else {
            "no".into()
        };
    };
    let mut bytes = Vec::new();
    let mut serializer = serde_json::Serializer::new(&mut bytes);
    let mut output = serde::Serializer::serialize_map(&mut serializer, Some(fields.len()))
        .expect("serializing to memory");
    for (index, (name, rule)) in fields.iter().enumerate() {
        let result = &answers[answer_key(index)];
        let value = match rule {
            DecisionField::Boolean => {
                json!(result["noul"].as_f64().expect("validated noul") >= 0.5)
            }
            DecisionField::Probability => result["noul"].clone(),
            DecisionField::Choice(options) => {
                let selected = result["choice"]
                    .as_str()
                    .and_then(|key| key.strip_prefix("option"))
                    .and_then(|key| key.parse::<usize>().ok())
                    .and_then(|index| options.get(index))
                    .expect("validated decision option key");
                json!(selected)
            }
        };
        serde::ser::SerializeMap::serialize_entry(&mut output, name, &value)
            .expect("serializing decision field");
    }
    serde::ser::SerializeMap::end(output).expect("serializing decision object");
    String::from_utf8(bytes).expect("JSON is UTF-8")
}

fn chat_usage(reply: &Value) -> Option<Value> {
    let usage = reply.get("usage")?;
    let input = usage["input_tokens"].as_u64()?;
    let output = usage["output_tokens"].as_u64()?;
    let total = usage["total_tokens"].as_u64().unwrap_or(input + output);
    Some(json!({"prompt_tokens":input,"completion_tokens":output,"total_tokens":total}))
}

fn chat_value(id: &str, alias: &str, created: u64, content: &str, usage: Option<&Value>) -> Value {
    let mut response = json!({
        "id":id,"object":"chat.completion","created":created,"model":alias,
        "choices":[{"index":0,"message":{"role":"assistant","content":content,"refusal":null},
                    "finish_reason":"stop","logprobs":null}]
    });
    if let Some(usage) = usage {
        response["usage"] = usage.clone();
    }
    response
}

fn responses_value(
    id: &str,
    alias: &str,
    created: u64,
    item: Value,
    format: Option<Value>,
) -> Value {
    json!({
        "id":id,"object":"response","created_at":created,"model":alias,"status":"completed",
        // The Responses schema requires token details this provider does not report.
        "error":null,"incomplete_details":null,"output":[item],"usage":null,
        "tools":[],"tool_choice":"none","parallel_tool_calls":false,"store":false,
        "text":{"format":format.unwrap_or_else(|| json!({"type":"text"}))}
    })
}

fn output_part(content: &str) -> Value {
    json!({"type":"output_text","text":content,"annotations":[]})
}

fn output_message(id: &str, status: &str, content: Value) -> Value {
    json!({"id":id,"type":"message","role":"assistant","status":status,"content":content})
}

fn push_data(output: &mut String, event: Option<&str>, value: &Value) {
    use std::fmt::Write as _;
    if let Some(event) = event {
        let _ = writeln!(output, "event: {event}");
    }
    let _ = writeln!(output, "data: {value}\n");
}

fn chat_sse(
    id: &str,
    alias: &str,
    created: u64,
    content: &str,
    include_usage: bool,
    usage: Option<&Value>,
) -> Response {
    let mut output = String::new();
    let mut chunk =
        json!({"id":id,"object":"chat.completion.chunk","created":created,"model":alias});
    if include_usage {
        chunk["usage"] = Value::Null;
    }
    for choices in [
        json!([{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]),
        json!([{"index":0,"delta":{"content":content},"finish_reason":null}]),
        json!([{"index":0,"delta":{},"finish_reason":"stop"}]),
    ] {
        chunk["choices"] = choices;
        push_data(&mut output, None, &chunk);
    }
    if let (true, Some(usage)) = (include_usage, usage) {
        chunk["choices"] = json!([]);
        chunk["usage"] = usage.clone();
        push_data(&mut output, None, &chunk);
    }
    output.push_str("data: [DONE]\n\n");
    sse_response(output)
}

fn responses_sse(response: Value, item_id: &str, content: &str) -> Response {
    let mut begun = response.clone();
    begun["status"] = json!("in_progress");
    begun["output"] = json!([]);
    begun["usage"] = Value::Null;
    let mut output = String::new();
    let item_pos = json!({"item_id":item_id,"output_index":0,"content_index":0});
    let part = output_part(content);
    let sequence = [
        ("response.created", json!({"response":begun})),
        ("response.in_progress", json!({"response":begun})),
        (
            "response.output_item.added",
            json!({"output_index":0,
            "item":output_message(item_id,"in_progress",json!([]))}),
        ),
        (
            "response.content_part.added",
            json!({"part":output_part("")}),
        ),
        (
            "response.output_text.delta",
            json!({"delta":content,"logprobs":[]}),
        ),
        (
            "response.output_text.done",
            json!({"text":content,"logprobs":[]}),
        ),
        ("response.content_part.done", json!({"part":part})),
        (
            "response.output_item.done",
            json!({"output_index":0,"item":response["output"][0]}),
        ),
        ("response.completed", json!({"response":response})),
    ];
    for (index, (event, mut envelope)) in sequence.into_iter().enumerate() {
        envelope["type"] = json!(event);
        envelope["sequence_number"] = json!(index);
        if (3..=6).contains(&index) {
            envelope
                .as_object_mut()
                .expect("event object")
                .extend(item_pos.as_object().expect("event metadata").clone());
        }
        push_data(&mut output, Some(event), &envelope);
    }
    sse_response(output)
}

fn sse_response(output: String) -> Response {
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-accel-buffering", "no")
        .body(Body::from(output))
        .expect("fixed response headers")
}

pub(super) async fn dispatch(
    runtime: &Runtime,
    credential: &CredentialState,
    headers: &HeaderMap,
    body: (Value, Bytes),
    alias: &str,
    surface: Surface,
    started: Instant,
) -> Response {
    runtime.requests.fetch_add(1, Ordering::Relaxed);
    let response =
        dispatch_inner(runtime, credential, headers, body, alias, surface, started).await;
    if response.status().is_client_error() {
        runtime.rejects.fetch_add(1, Ordering::Relaxed);
    }
    response
}

async fn dispatch_inner(
    runtime: &Runtime,
    credential: &CredentialState,
    headers: &HeaderMap,
    (body, raw_body): (Value, Bytes),
    alias: &str,
    surface: Surface,
    started: Instant,
) -> Response {
    crate::audit::requested_alias(alias);
    if let Err(retry_after) = rate_check(credential) {
        return rate_limited(retry_after);
    }
    let Ok(_class_permit) = credential.class_semaphore.clone().try_acquire_owned() else {
        return json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "class_capacity",
            "Workload capacity exceeded",
        );
    };
    if !systemone::is_json(headers) {
        return invalid("Decision aliases require application/json");
    }
    let body_size = raw_body.len();
    if body_size > runtime.policy.config.aliases[alias].context_limit as usize {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request_too_large",
            "Decision request exceeds its alias byte limit",
        );
    }
    let plan = match project_request(&body, &raw_body, alias, surface) {
        Ok(plan) => plan,
        Err(error) => return invalid(error),
    };
    let request_id = headers.get("x-request-id").and_then(|id| id.to_str().ok());
    let Some(request_id) = request_id else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "request_id_unavailable",
            "Request correlation unavailable",
        );
    };
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let reply = match systemone::evaluate(
        runtime,
        credential,
        alias,
        plan.request,
        body_size,
        started,
        plan.stream,
    )
    .await
    {
        Ok(reply) => reply,
        Err(error) => return error.response(),
    };
    let content = project_answer(&reply, plan.fields.as_deref());
    let response = match surface {
        Surface::Chat => {
            let usage = chat_usage(&reply);
            let id = format!("chatcmpl-{request_id}");
            if plan.stream {
                chat_sse(
                    &id,
                    alias,
                    created,
                    &content,
                    plan.include_usage,
                    usage.as_ref(),
                )
            } else {
                handlers::normalized_json(chat_value(&id, alias, created, &content, usage.as_ref()))
            }
        }
        Surface::Responses => {
            let id = format!("resp_{request_id}");
            let item_id = format!("msg_{request_id}");
            let item = output_message(&item_id, "completed", json!([output_part(&content)]));
            let value = responses_value(&id, alias, created, item, plan.format);
            if plan.stream {
                responses_sse(value, &item_id, &content)
            } else {
                handlers::normalized_json(value)
            }
        }
    };
    systemone::with_alias(response, alias)
}

#[cfg(test)]
#[path = "decision_openai_tests.rs"]
mod tests;
