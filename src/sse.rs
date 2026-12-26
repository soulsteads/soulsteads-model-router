use super::*;

pub(super) const MAX_EVENT_BYTES: usize = 1024 * 1024;

#[cfg(test)]
#[path = "audit_sse_tests.rs"]
mod audit_sse_tests;

#[cfg(test)]
#[path = "stream_progress_tests.rs"]
mod stream_progress_tests;

#[cfg(test)]
#[path = "managed_chat_stream_tests.rs"]
mod managed_chat_stream_tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StreamFailure {
    FirstOutput,
    Idle,
    Deadline,
    MalformedToolCall,
    Invalid(&'static str),
    Transport,
}
impl StreamFailure {
    pub(super) fn category(self) -> &'static str {
        match self {
            Self::FirstOutput => "first_output_timeout",
            Self::Idle => "stream_idle_timeout",
            Self::Deadline => "deadline_exceeded",
            Self::MalformedToolCall => "malformed_tool_call",
            Self::Invalid(_) => "stream_validation",
            Self::Transport => "stream_transport",
        }
    }
    fn affects_route_health(self) -> bool {
        matches!(self, Self::Invalid(_) | Self::Transport)
    }
}

impl From<&'static str> for StreamFailure {
    fn from(reason: &'static str) -> Self {
        Self::Invalid(reason)
    }
}

pub(super) struct PreparedStream {
    pub response: crate::upstream::UpstreamResponse,
    pub clock: Option<ProgressClock>,
    pub handed_off: tokio::time::Instant,
    pub expected_choices: u64,
}

pub(super) struct ProgressClock {
    hard: tokio::time::Instant,
    progress_deadline: Option<tokio::time::Instant>,
    idle: Option<Duration>,
    saw_progress: bool,
}
impl ProgressClock {
    pub(super) fn new(
        start: tokio::time::Instant,
        hard: Duration,
        first: Option<u64>,
        idle: Option<u64>,
    ) -> Self {
        Self {
            hard: start + hard,
            progress_deadline: first.map(|seconds| start + Duration::from_secs(seconds)),
            idle: idle.map(Duration::from_secs),
            saw_progress: false,
        }
    }
    pub(super) fn deadline(&self) -> tokio::time::Instant {
        self.progress_deadline
            .map_or(self.hard, |progress| progress.min(self.hard))
    }
    pub(super) fn hard_deadline(&self) -> tokio::time::Instant {
        self.hard
    }
    pub(super) fn tracks_progress(&self) -> bool {
        self.progress_deadline.is_some() || self.idle.is_some()
    }
    pub(super) fn failure_at(&self, now: tokio::time::Instant) -> Option<StreamFailure> {
        if now >= self.hard {
            Some(StreamFailure::Deadline)
        } else if self
            .progress_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            Some(if self.saw_progress {
                StreamFailure::Idle
            } else {
                StreamFailure::FirstOutput
            })
        } else {
            None
        }
    }
    pub(super) fn progress(&mut self, now: tokio::time::Instant) {
        self.saw_progress = true;
        self.progress_deadline = self.idle.map(|idle| now + idle);
    }
    pub(super) fn pause(&mut self, duration: Duration) {
        if let Some(deadline) = &mut self.progress_deadline {
            *deadline += duration;
        }
    }
}

#[derive(Default)]
struct StreamModel(Option<String>);

impl StreamModel {
    fn observe(
        &mut self,
        expected: ExpectedModel<'_>,
        envelope: &Value,
    ) -> Result<(), &'static str> {
        // The envelope already passed per-event validation. Missing model
        // fields are allowed where supported, but never reset the binding.
        if expected.snapshots
            && let Some(actual) = envelope.get("model").and_then(Value::as_str)
        {
            match self.0.as_deref() {
                Some(previous) if previous != actual => {
                    return Err("Upstream stream model changed");
                }
                Some(_) => {}
                None => self.0 = Some(actual.to_owned()),
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct ChatToolFragments {
    upstream_model: StreamModel,
    completion_id: Option<String>,
    calls: std::collections::BTreeMap<(u64, u64), Value>,
    choices: std::collections::BTreeSet<u64>,
    finished_choices: std::collections::BTreeSet<u64>,
    expected_choices: Option<u64>,
}

impl ChatToolFragments {
    fn absorb(&mut self, value: &Value) -> Result<(), &'static str> {
        // A missing ID is allowed for compatible upstreams, but it must not
        // reset the ID established by an earlier chunk.
        if let Some(id) = value.get("id") {
            let id = id.as_str().ok_or("Invalid Chat completion ID")?;
            match self.completion_id.as_deref() {
                Some(previous) if previous != id => return Err("Chat completion ID changed"),
                Some(_) => {}
                None => self.completion_id = Some(id.to_owned()),
            }
        }
        for choice in value["choices"].as_array().ok_or("Invalid choices")? {
            let choice_index = match choice.get("index").and_then(Value::as_u64) {
                Some(index) => index,
                None if self.expected_choices.is_some_and(|count| count > 1) => {
                    return Err("Missing choice index in multi-choice stream");
                }
                None => 0,
            };
            if choice_index >= 128 {
                return Err("Invalid choice index");
            }
            if self.finished_choices.contains(&choice_index) {
                return Err("Chat choice already finished");
            }
            let finished = match choice.get("finish_reason") {
                None | Some(Value::Null) => false,
                Some(reason)
                    if matches!(
                        reason.as_str(),
                        Some("stop" | "length" | "tool_calls" | "content_filter" | "function_call")
                    ) =>
                {
                    true
                }
                Some(_) => return Err("Invalid Chat finish reason"),
            };
            self.choices.insert(choice_index);
            if let Some(calls) = choice["delta"]
                .get("tool_calls")
                .filter(|calls| !calls.is_null())
            {
                for fragment in calls.as_array().ok_or("Invalid tools")? {
                    let index = fragment
                        .get("index")
                        .and_then(Value::as_u64)
                        .ok_or("Missing tool index")?;
                    if index >= 128 || fragment.as_object().is_none_or(|v| v.len() < 2) {
                        return Err("Invalid tool fragment");
                    }
                    if !self.calls.contains_key(&(choice_index, index)) && self.calls.len() >= 128 {
                        return Err("Too many assembled tools");
                    }
                    let call = self
                        .calls
                        .entry((choice_index, index))
                        .or_insert_with(|| json!({"id":"","function":{"name":""}}));
                    for (key, bound) in [("id", 128), ("name", 64), ("arguments", 65536)] {
                        let part = if key == "id" {
                            fragment.get(key)
                        } else {
                            fragment.get("function").and_then(|f| f.get(key))
                        };
                        if let Some(part) = part.filter(|part| !part.is_null()) {
                            let part = part.as_str().ok_or("Invalid tool fragment field")?;
                            let target = if key == "id" {
                                &mut call[key]
                            } else {
                                &mut call["function"][key]
                            };
                            let old = if target.is_null() {
                                ""
                            } else {
                                target.as_str().ok_or("Invalid tool assembly")?
                            };
                            if old.len().saturating_add(part.len()) > bound {
                                return Err("Tool fragment limit");
                            }
                            *target = Value::String(format!("{old}{part}"));
                        }
                    }
                    if fragment.get("type").is_some() {
                        call["type"] = Value::String("function".into());
                    }
                }
            }
            if finished {
                self.finished_choices.insert(choice_index);
            }
        }
        Ok(())
    }
    fn complete(&self, model: ExpectedModel<'_>) -> bool {
        self.calls.iter().all(|((choice_index, _), call)| {
            valid_chat(
                &json!({
                    "model": model.name,
                    "choices": [{
                        "index": choice_index,
                        "message": {"role": "assistant", "tool_calls": [call]}
                    }]
                }),
                model,
            )
        })
    }
    fn choices_complete(&self) -> bool {
        if let Some(expected) = self.expected_choices {
            expected > 0
                && u64::try_from(self.choices.len()).ok() == Some(expected)
                && self.choices == self.finished_choices
                && self.choices.first() == Some(&0)
                && self.choices.last() == Some(&(expected - 1))
        } else {
            !self.choices.is_empty()
                && self.choices == self.finished_choices
                && self
                    .choices
                    .iter()
                    .next_back()
                    .is_some_and(|max| self.choices.len() == *max as usize + 1)
        }
    }
}

#[derive(Default)]
pub(super) struct SseDecoder {
    line: Vec<u8>,
    data: Option<Vec<u8>>,
    fields: Vec<u8>,
    event: Option<String>,
    size: usize,
    after_cr: bool,
    stream_started: bool,
}

pub(super) struct SseEvent {
    pub(super) data: Option<Vec<u8>>,
    fields: Vec<u8>,
    pub(super) event: Option<String>,
}

impl SseDecoder {
    pub(super) fn next_event(
        &mut self,
        input: &mut &[u8],
    ) -> Result<Option<SseEvent>, &'static str> {
        while let Some((&byte, rest)) = input.split_first() {
            *input = rest;
            if !self.stream_started {
                // SSE ignores one leading UTF-8 BOM. Hold a possible prefix
                // across chunks, and count those bytes only if it isn't a BOM.
                const BOM: &[u8] = b"\xef\xbb\xbf";
                if BOM.get(self.line.len()) == Some(&byte) {
                    self.line.push(byte);
                    if self.line.len() == BOM.len() {
                        self.line.clear();
                        self.stream_started = true;
                    }
                    continue;
                }
                self.stream_started = true;
                self.size = self.line.len();
            }
            if self.after_cr {
                self.after_cr = false;
                if byte == b'\n' {
                    continue;
                }
            }
            self.size += 1;
            if self.size > MAX_EVENT_BYTES {
                return Err("SSE event too large");
            }
            if byte != b'\r' && byte != b'\n' {
                self.line.push(byte);
                continue;
            }
            self.after_cr = byte == b'\r';
            if self.line.is_empty() {
                self.size = 0;
                if self.data.is_some() || !self.fields.is_empty() {
                    return Ok(Some(SseEvent {
                        data: self.data.take(),
                        fields: std::mem::take(&mut self.fields),
                        event: self.event.take(),
                    }));
                }
                self.event = None;
                continue;
            }
            let line = std::mem::take(&mut self.line);
            let text = std::str::from_utf8(&line).map_err(|_| "Invalid SSE encoding")?;
            let (field, value) = text.split_once(':').unwrap_or((text, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            if field == "data" {
                if let Some(data) = &mut self.data {
                    data.push(b'\n');
                }
                let data = self.data.get_or_insert_with(Vec::new);
                data.extend_from_slice(value.as_bytes());
            } else {
                if field == "event" {
                    self.event = Some(value.to_owned());
                }
                self.fields.extend_from_slice(&line);
                self.fields.push(b'\n');
            }
        }
        Ok(None)
    }
}

impl SseEvent {
    fn encode(self, data: Option<&[u8]>) -> Vec<u8> {
        let mut bytes = self.fields;
        if let Some(data) = data {
            bytes.extend_from_slice(b"data: ");
            bytes.extend_from_slice(data);
            bytes.push(b'\n');
        }
        bytes.push(b'\n');
        bytes
    }
}

fn valid_chat_chunk<'a>(payload: &Value, model: impl Into<ExpectedModel<'a>>) -> bool {
    let model = model.into();
    valid_envelope(payload, model, false)
        && payload
            .get("usage")
            .is_none_or(|usage| usage.is_null() || valid_chat_usage(usage))
        && payload
            .get("object")
            .is_none_or(|object| object.as_str() == Some("chat.completion.chunk"))
        && payload
            .get("choices")
            .and_then(Value::as_array)
            .is_some_and(|choices| {
                (!choices.is_empty() || payload.get("usage").is_some_and(Value::is_object))
                    && choices.iter().all(|choice| {
                        choice.is_object()
                            && choice.get("error").is_none_or(Value::is_null)
                            && choice.get("message").is_none_or(|message| {
                                message.get("error").is_none_or(Value::is_null)
                            })
                            && choice
                                .get("index")
                                .is_none_or(|index| index.as_u64().is_some())
                            && choice
                                .get("finish_reason")
                                .is_none_or(|reason| reason.is_null() || reason.is_string())
                            && choice.get("delta").is_some_and(|delta| {
                                valid_envelope(delta, model, false)
                                    && delta.get("role").is_none_or(|role| {
                                        role.is_null() || role.as_str() == Some("assistant")
                                    })
                                    && ["content", "reasoning", "reasoning_content"].iter().all(
                                        |key| {
                                            delta.get(key).is_none_or(|value| {
                                                value.is_null() || value.is_string()
                                            })
                                        },
                                    )
                                    && delta.get("tool_calls").is_none_or(|calls| {
                                        if calls.is_null() {
                                            return true;
                                        }
                                        calls.as_array().is_some_and(|calls| {
                                            calls.iter().all(|call| {
                                                call.is_object()
                                                    && call.get("index").is_none_or(|index| {
                                                        index.as_u64().is_some()
                                                    })
                                                    && call.get("type").is_none_or(|kind| {
                                                        kind.as_str() == Some("function")
                                                    })
                                                    && call.get("id").is_none_or(|id| {
                                                        id.is_null() || id.is_string()
                                                    })
                                                    && call.get("function").is_none_or(|function| {
                                                        function.is_object()
                                                            && ["name", "arguments"].iter().all(
                                                                |key| {
                                                                    function.get(key).is_none_or(
                                                                        |value| {
                                                                            value.is_string()
                                                                                || (key == &"name"
                                                                                    && value
                                                                                        .is_null())
                                                                        },
                                                                    )
                                                                },
                                                            )
                                                    })
                                            })
                                        })
                                    })
                            })
                    })
            })
}

#[derive(Default)]
struct ResponseStreamState {
    upstream_model: StreamModel,
    id: Option<String>,
    saw_completed: bool,
    text: ResponsesText,
    arguments: ResponsesArguments,
}

const MAX_RESPONSE_TEXT_PARTS: usize = 512;

#[derive(Default)]
struct StreamedValue {
    appended: Option<Sha256>,
    finalized: Option<[u8; 32]>,
}

impl StreamedValue {
    fn append(&mut self, value: &str) -> bool {
        if self.finalized.is_some() {
            return false;
        }
        self.appended.get_or_insert_with(Sha256::new).update(value);
        true
    }

    fn agrees(&self, digest: [u8; 32]) -> bool {
        self.finalized.is_none_or(|previous| previous == digest)
            && self.appended.as_ref().is_none_or(|state| {
                let appended: [u8; 32] = state.clone().finalize().into();
                appended == digest
            })
    }

    fn finish(&mut self, value: &str) -> bool {
        let digest = Sha256::digest(value).into();
        if !self.agrees(digest) {
            return false;
        }
        self.finalized = Some(digest);
        true
    }
}

#[derive(Default)]
struct ResponsesText {
    // The coordinates of output text are stable across an item's deltas and
    // snapshots. Hash the accumulated text instead of retaining a second copy.
    parts: std::collections::BTreeMap<(usize, usize), StreamedValue>,
}

impl ResponsesText {
    fn index(event: &Value, name: &str) -> Option<usize> {
        usize::try_from(event.get(name)?.as_u64()?).ok()
    }

    fn output_text(part: &Value) -> Option<&str> {
        (part["type"] == "output_text")
            .then(|| part["text"].as_str())
            .flatten()
    }

    fn part(&mut self, key: (usize, usize)) -> Result<&mut StreamedValue, &'static str> {
        if self.parts.len() >= MAX_RESPONSE_TEXT_PARTS && !self.parts.contains_key(&key) {
            return Err("Too many indexed Responses text parts");
        }
        Ok(self.parts.entry(key).or_default())
    }

    fn observe(&mut self, kind: &str, event: &Value) -> Result<(), &'static str> {
        let output = Self::index(event, "output_index");
        let part = output.zip(Self::index(event, "content_index"));
        match kind {
            "response.output_text.delta" | "response.content_part.added" => {
                let text = if kind == "response.output_text.delta" {
                    event["delta"].as_str()
                } else {
                    Self::output_text(&event["part"])
                };
                if let (Some(key), Some(text)) = (part, text.filter(|text| !text.is_empty()))
                    && !self.part(key)?.append(text)
                {
                    return Err("Responses text delta after finalization");
                }
            }
            "response.output_text.done" | "response.content_part.done" => {
                let text = if kind == "response.output_text.done" {
                    event["text"].as_str()
                } else {
                    Self::output_text(&event["part"])
                };
                if let (Some(key), Some(text)) = (part, text)
                    && !self.part(key)?.finish(text)
                {
                    return Err("Conflicting Responses final text");
                }
            }
            "response.output_item.done" => {
                if event["item"]["type"] == "message"
                    && let (Some(output), Some(content)) =
                        (output, event["item"]["content"].as_array())
                {
                    for (index, part) in content.iter().enumerate() {
                        if let Some(text) = Self::output_text(part)
                            && !self.part((output, index))?.finish(text)
                        {
                            return Err("Conflicting Responses final text");
                        }
                    }
                }
            }
            "response.completed" | "response.incomplete" | "response.done" => {
                let output = &event["response"]["output"];
                // Configured tails may contain usage but no output snapshot.
                if kind == "response.done" && output.is_null() {
                    return Ok(());
                }
                for (&(item, part), observed) in &self.parts {
                    let text = output
                        .get(item)
                        .filter(|item| item["type"] == "message")
                        .and_then(|item| item.get("content"))
                        .and_then(|content| content.get(part))
                        .and_then(Self::output_text);
                    if let Some(text) = text {
                        if !observed.agrees(Sha256::digest(text).into()) {
                            return Err("Conflicting Responses final text");
                        }
                    } else if kind == "response.completed" && observed.finalized.is_some() {
                        return Err("Missing finalized Responses text");
                    }
                    // Preserve compact streams that emit indexed deltas but
                    // never explicitly finalize the part outside the terminal.
                }
            }
            _ => {}
        }
        Ok(())
    }
}

const MAX_RESPONSE_ARGUMENTS: usize = 128;

#[derive(Default)]
struct ResponsesArguments {
    calls: std::collections::BTreeMap<usize, StreamedValue>,
}

impl ResponsesArguments {
    fn item_arguments(item: &Value) -> Option<&str> {
        (item["type"] == "function_call")
            .then(|| item["arguments"].as_str())
            .flatten()
    }

    fn call(&mut self, index: usize) -> Result<&mut StreamedValue, &'static str> {
        if self.calls.len() >= MAX_RESPONSE_ARGUMENTS && !self.calls.contains_key(&index) {
            return Err("Too many indexed Responses function calls");
        }
        Ok(self.calls.entry(index).or_default())
    }

    fn observe(&mut self, kind: &str, event: &Value) -> Result<(), &'static str> {
        let index = ResponsesText::index(event, "output_index");
        match kind {
            "response.function_call_arguments.delta" | "response.output_item.added" => {
                let chunk = if kind == "response.function_call_arguments.delta" {
                    event["delta"].as_str()
                } else {
                    Self::item_arguments(&event["item"])
                };
                if let (Some(index), Some(chunk)) = (index, chunk.filter(|chunk| !chunk.is_empty()))
                    && !self.call(index)?.append(chunk)
                {
                    return Err("Responses argument delta after finalization");
                }
            }
            "response.function_call_arguments.done" | "response.output_item.done" => {
                let arguments = if kind == "response.function_call_arguments.done" {
                    event["arguments"].as_str()
                } else {
                    Self::item_arguments(&event["item"])
                };
                if let (Some(index), Some(arguments)) = (index, arguments)
                    && !self.call(index)?.finish(arguments)
                {
                    return Err("Conflicting Responses final function arguments");
                }
            }
            "response.completed" | "response.incomplete" | "response.done" => {
                let output = &event["response"]["output"];
                // Usage-only tails and compact streams may omit argument snapshots.
                for (&index, observed) in &self.calls {
                    if let Some(arguments) = output.get(index).and_then(Self::item_arguments) {
                        if !observed.agrees(Sha256::digest(arguments).into()) {
                            return Err("Conflicting Responses final function arguments");
                        }
                    } else if kind == "response.completed" && observed.finalized.is_some() {
                        return Err("Missing finalized Responses function arguments");
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn normalize_event<'a>(
    event: SseEvent,
    alias: &str,
    model: impl Into<ExpectedModel<'a>>,
    responses: bool,
    needs_tail: bool,
    response_state: &mut ResponseStreamState,
    tools: &mut ChatToolFragments,
) -> Result<(Vec<u8>, bool, bool, bool), StreamFailure> {
    let model = model.into();
    if matches!(
        event.event.as_deref(),
        Some("error" | "response.error" | "response.failed")
    ) {
        return Err("Upstream SSE error".into());
    }
    let Some(data) = event.data.as_ref() else {
        return Ok((event.encode(None), false, false, false));
    };
    if data == b"[DONE]" {
        if responses {
            return Err("Responses terminal missing".into());
        }
        if !tools.complete(model) {
            return Err("Incomplete tool calls".into());
        }
        if !tools.choices_complete() {
            return Err("Missing choice finish reason".into());
        }
        return Ok((event.encode(Some(b"[DONE]")), true, false, false));
    }
    let mut value: Value = serde_json::from_slice(data).map_err(|_| "Invalid SSE data")?;
    // SGLang emits a data-only error after rejecting a generated tool call.
    // Fail this request without accepting the event or cooling the route.
    if !responses
        && event.event.is_none()
        && let Some(envelope) = value.as_object()
        && envelope.len() == 1
        && let Some(error) = envelope.get("error").and_then(Value::as_object)
        && error.get("object").and_then(Value::as_str) == Some("error")
        && error.get("type").and_then(Value::as_str) == Some("malformed_tool_call")
        && error.get("code").and_then(Value::as_u64) == Some(500)
        && error.get("message").is_some_and(Value::is_string)
    {
        return Err(StreamFailure::MalformedToolCall);
    }
    if !valid_envelope(&value, model, false) {
        return Err("Invalid SSE envelope".into());
    }
    let mut terminal = false;
    if responses {
        response_state.upstream_model.observe(model, &value)?;
        if super::upstream::responses_semantic_error(&value) {
            return Err("Responses semantic error".into());
        }
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .ok_or("Invalid Responses event")?
            .to_owned();
        if !kind.starts_with("response.")
            || matches!(kind.as_str(), "response.failed" | "response.error")
            || event.event.as_ref().is_some_and(|name| name != &kind)
        {
            return Err("Upstream Responses event failed".into());
        }
        // Track response envelope IDs, not item or tool call IDs. Omitting an
        // ID does not reset the identity established by an earlier event.
        if let Some(id) = value.get("response").and_then(|r| r.get("id")) {
            let id = id.as_str().ok_or("Invalid Responses ID")?;
            match response_state.id.as_deref() {
                Some(previous) if previous != id => return Err("Responses ID changed".into()),
                Some(_) => {}
                None => response_state.id = Some(id.to_owned()),
            }
        }
        for key in ["item", "part", "message"] {
            if value
                .get(key)
                .and_then(Value::as_object)
                .is_some_and(|object| object.get("error").is_some_and(|e| !e.is_null()))
            {
                return Err("Responses semantic error".into());
            }
        }
        let completed = matches!(kind.as_str(), "response.completed" | "response.incomplete");
        if completed || kind == "response.done" {
            let response = value
                .get("response")
                .ok_or("Missing terminal Responses object")?;
            let valid_terminal = if kind == "response.done" {
                response_state.saw_completed
                    && valid_envelope(response, model, true)
                    && response.get("object").and_then(Value::as_str) == Some("response")
                    && super::upstream::valid_responses_usage(response)
            } else {
                valid_responses(response, model, true)
                    && response.get("status").and_then(Value::as_str)
                        == Some(if kind == "response.completed" {
                            "completed"
                        } else {
                            "incomplete"
                        })
            };
            if !valid_terminal {
                return Err("Invalid terminal Responses object".into());
            }
            if kind == "response.done" {
                if !needs_tail || !response_state.saw_completed {
                    return Err("Responses tail out of order".into());
                }
                terminal = true;
            } else {
                response_state.saw_completed = true;
                terminal = !needs_tail;
            }
        }
        if let Some(response) = value.get_mut("response") {
            if !valid_envelope(response, model, true)
                || response.get("object").and_then(Value::as_str) != Some("response")
            {
                return Err("Invalid Responses object".into());
            }
            response_state.upstream_model.observe(model, response)?;
            response["model"] = Value::String(alias.to_owned());
        }
        if value.get("delta").is_some_and(|delta| !delta.is_string()) {
            return Err("Invalid Responses delta".into());
        }
        response_state.text.observe(&kind, &value)?;
        response_state.arguments.observe(&kind, &value)?;
    } else {
        if !valid_chat_chunk(&value, model) {
            return Err("Invalid chat chunk".into());
        }
        tools.upstream_model.observe(model, &value)?;
        if model.snapshots {
            for choice in value["choices"].as_array_mut().ok_or("Invalid choices")? {
                let delta = &mut choice["delta"];
                tools.upstream_model.observe(model, delta)?;
                if let Some(reported) = delta.get_mut("model") {
                    *reported = Value::String(alias.to_owned());
                }
            }
        }
        tools.absorb(&value)?;
    }
    crate::audit::observe(&value, crate::audit::meaningful(&value, responses));
    if responses && value.get("type").and_then(Value::as_str) == Some("response.incomplete") {
        crate::audit::backend("incomplete");
    } else if responses && value.get("type").and_then(Value::as_str) == Some("response.completed") {
        crate::audit::backend("complete");
    }
    if value.get("model").is_some() {
        value["model"] = Value::String(alias.to_owned());
    }
    let mut bytes = event.encode(Some(value.to_string().as_bytes()));
    if terminal && needs_tail {
        bytes.extend_from_slice(b"data: [DONE]\n\n");
    }
    let choice_bearing = !responses
        && value
            .get("choices")
            .and_then(Value::as_array)
            .is_some_and(|choices| !choices.is_empty());
    let progress = crate::audit::meaningful(&value, responses).is_some()
        && (!responses
            || value
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.ends_with(".delta")));
    Ok((bytes, terminal, choice_bearing, progress))
}

pub(super) fn validated_sse(
    runtime: Arc<Runtime>,
    route_idx: usize,
    route_permit: Arc<OwnedSemaphorePermit>,
    class_permit: Arc<OwnedSemaphorePermit>,
    prepared: PreparedStream,
    alias: String,
    responses: bool,
) -> Body {
    validated_sse_with_tools(
        runtime,
        route_idx,
        route_permit,
        class_permit,
        prepared,
        alias,
        responses,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn validated_sse_with_tools(
    runtime: Arc<Runtime>,
    route_idx: usize,
    route_permit: Arc<OwnedSemaphorePermit>,
    class_permit: Arc<OwnedSemaphorePermit>,
    prepared: PreparedStream,
    alias: String,
    responses: bool,
    projection: Option<crate::responses_tools::ToolProjection>,
) -> Body {
    let model = runtime.policy.routes[route_idx].config.model.clone();
    let model_kind = runtime.policy.routes[route_idx].config.kind;
    let needs_tail = responses && runtime.policy.routes[route_idx].config.responses_done_tail;
    let stream = async_stream::stream! {
        let mut permits = Some((route_permit, class_permit));
        let mut clock = prepared.clock;
        let expected_choices = prepared.expected_choices;
        if let Some(clock) = &mut clock { clock.pause(prepared.handed_off.elapsed()); }
        let mut upstream = Some(prepared.response);
        let mut decoder = SseDecoder::default();
        let mut response_state = ResponseStreamState::default();
        let mut tools = ChatToolFragments { expected_choices: Some(expected_choices), ..ChatToolFragments::default() };
        let mut saw_chat_choices = false;
        let mut projection = projection.map(|p| p.stream());
        let failure = 'upstream: loop {
            if let Some(failure) = clock.as_ref().and_then(|clock| clock.failure_at(tokio::time::Instant::now())) { break failure; }
            let next = if let Some(clock) = &clock {
                match tokio::time::timeout_at(clock.deadline(), upstream.as_mut().unwrap().chunk()).await {
                    Ok(next) => next,
                    Err(_) => break clock.failure_at(tokio::time::Instant::now()).unwrap(),
                }
            } else { upstream.as_mut().unwrap().chunk().await };
            let chunk = match next {
                Ok(Some(chunk)) => chunk,
                Err(error) => break if error.is_timeout() { StreamFailure::Deadline } else { StreamFailure::Transport },
                Ok(None) => break StreamFailure::Invalid("Upstream SSE ended without terminal"),
            };
            let mut input = chunk.as_ref();
            loop {
                if let Some(failure) = clock.as_ref().and_then(|clock| clock.failure_at(tokio::time::Instant::now())) { break 'upstream failure; }
                let event = match decoder.next_event(&mut input) {
                    Ok(Some(event)) => event,
                    Ok(None) => break,
                    Err(error) => break 'upstream StreamFailure::Invalid(error),
                };
                match normalize_event(event, &alias, ExpectedModel::new(&model, model_kind), responses, needs_tail, &mut response_state, &mut tools) {
                    Ok((bytes, terminal, choice_bearing, progress)) => {
                        let bytes = match projection.as_mut().map(|p| p.restore(bytes.clone())) {
                            Some(Ok(bytes)) => bytes,
                            Some(Err(reason)) => break 'upstream StreamFailure::Invalid(reason),
                            None => bytes,
                        };
                        if progress && let Some(clock) = &mut clock { clock.progress(tokio::time::Instant::now()); }
                        if terminal && !responses && !saw_chat_choices {
                            break 'upstream StreamFailure::Invalid("Chat terminal missing valid choices");
                        }
                        saw_chat_choices |= choice_bearing;
                        if terminal {
                            if !responses {crate::audit::backend("complete");}
                            upstream.as_mut().unwrap().complete();
                        drop(upstream.take());
                            drop(permits.take());
                            mark_success(&runtime, route_idx);
                            runtime.route_completions[route_idx].fetch_add(1, Ordering::Relaxed);
                            yield Ok::<Bytes, io::Error>(Bytes::from(bytes));
                            return;
                        }
                        let suspended = tokio::time::Instant::now();
                        yield Ok(Bytes::from(bytes));
                        if let Some(clock) = &mut clock { clock.pause(suspended.elapsed()); }
                    }
                    Err(failure) => break 'upstream failure,
                }
            }
        };
        drop(upstream.take());
        drop(permits.take());
        runtime.upstream_errors.fetch_add(1, Ordering::Relaxed);
        crate::audit::backend("failed");
        if failure.affects_route_health() { mark_failure(&runtime, route_idx); }
        // Only static validator reasons, never response bytes or tool arguments.
        let validation_reason = match failure { StreamFailure::Invalid(reason) => Some(reason), _ => None };
        warn!(route=%runtime.policy.routes[route_idx].config.name,error_category=failure.category(),validation_reason, "upstream stream failed");
        yield Err(io::Error::other(failure.category()));
    };
    Body::from_stream(stream)
}

#[cfg(test)]
mod decoder_tests {
    use super::{MAX_EVENT_BYTES, SseDecoder};

    #[test]
    fn strips_one_leading_bom_across_chunks_only_at_stream_start() {
        let mut decoder = SseDecoder::default();
        assert!(
            decoder
                .next_event(&mut b"\xef".as_slice())
                .unwrap()
                .is_none()
        );
        assert!(
            decoder
                .next_event(&mut b"\xbb".as_slice())
                .unwrap()
                .is_none()
        );
        let mut input = b"\xbfdata: first\r\n\r\n\xef\xbb\xbfdata: later\n\n".as_slice();
        let event = decoder.next_event(&mut input).unwrap().unwrap();
        assert_eq!(event.data.as_deref(), Some(b"first".as_slice()));
        let event = decoder.next_event(&mut input).unwrap().unwrap();
        assert!(event.data.is_none());

        let mut decoder = SseDecoder::default();
        let mut input = b"\xef\xbb\xbf\xef\xbb\xbfdata: double\n\n".as_slice();
        assert!(
            decoder
                .next_event(&mut input)
                .unwrap()
                .unwrap()
                .data
                .is_none()
        );
    }

    #[test]
    fn leading_bom_only_line_is_empty_and_partial_matches_are_not_discarded() {
        let mut decoder = SseDecoder::default();
        let mut input = b"\xef\xbb\xbf\r\n\r\n".as_slice();
        assert!(decoder.next_event(&mut input).unwrap().is_none());

        let mut decoder = SseDecoder::default();
        let mut input = b"\xef\xbb\xbe: value\n\n".as_slice();
        let event = decoder.next_event(&mut input).unwrap().unwrap();
        assert_eq!(event.fields, b"\xef\xbb\xbe: value\n");
    }

    #[test]
    fn leading_bom_does_not_change_event_byte_limit() {
        let mut frame = b"\xef\xbb\xbfdata: ".to_vec();
        let payload_len = MAX_EVENT_BYTES - b"data: \n\n".len();
        frame.extend(std::iter::repeat_n(b'x', payload_len));
        frame.extend_from_slice(b"\n\n");
        let mut decoder = SseDecoder::default();
        let event = decoder.next_event(&mut frame.as_slice()).unwrap().unwrap();
        assert_eq!(event.data.unwrap().len(), payload_len);
    }
}

#[cfg(test)]
mod qwen4_stream_role_tests {
    use super::*;

    #[test]
    fn qwen4_null_role_tool_delta_is_valid() {
        let mut frame = serde_json::json!({
            "object": "chat.completion.chunk", "model": "qwen4",
            "choices": [{"index": 0, "finish_reason": null, "delta": {
                "role": null, "content": null,
                "tool_calls": [{"index": 0, "id": "call_fixture", "type": "function",
                                "function": {"name": "record_probe", "arguments": "{}"}}]
            }}]
        });
        assert!(valid_chat_chunk(&frame, "qwen4"));
        for invalid in [serde_json::json!("user"), serde_json::json!(0)] {
            frame["choices"][0]["delta"]["role"] = invalid;
            assert!(!valid_chat_chunk(&frame, "qwen4"));
        }
    }
}
