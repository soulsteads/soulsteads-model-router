//! Bound mixed-grant uploads until their top-level JSON model is known.
use super::*;

enum Prefix {
    Incomplete,
    Model(String),
    Unclassified,
}

#[derive(Default)]
struct ModelPrefix {
    offset: usize,
    depth: usize,
    expecting_key: bool,
    model_key: bool,
    awaiting_model: bool,
    string: Option<usize>,
    escaped: bool,
    unclassified: bool,
}

impl ModelPrefix {
    // This scanner only recognizes a top-level string model. The established
    // JSON parser still makes every syntax and authorization decision.
    fn scan(&mut self, prefix: &[u8]) -> Prefix {
        if self.unclassified {
            return Prefix::Unclassified;
        }
        let result = self.scan_next(prefix);
        self.unclassified = matches!(&result, Prefix::Unclassified);
        result
    }

    fn scan_next(&mut self, prefix: &[u8]) -> Prefix {
        while let Some(&byte) = prefix.get(self.offset) {
            let at = self.offset;
            self.offset += 1;
            if let Some(start) = self.string {
                if std::mem::take(&mut self.escaped) {
                    continue;
                }
                match byte {
                    b'\\' => self.escaped = true,
                    b'"' => {
                        self.string = None;
                        if self.depth == 1 && (self.expecting_key || self.awaiting_model) {
                            let Ok(text) = serde_json::from_slice::<String>(&prefix[start..=at])
                            else {
                                return Prefix::Unclassified;
                            };
                            if self.awaiting_model {
                                return Prefix::Model(text);
                            }
                            self.model_key = text == "model";
                            self.expecting_key = false;
                        }
                    }
                    _ => {}
                }
                continue;
            }
            if matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
                continue;
            }
            if self.depth == 0 {
                if byte == b'{' && prefix[..at].iter().all(u8::is_ascii_whitespace) {
                    self.depth = 1;
                    self.expecting_key = true;
                    continue;
                }
                return Prefix::Unclassified;
            }
            if self.awaiting_model && byte != b'"' {
                self.awaiting_model = false;
            }
            match byte {
                b'"' => self.string = Some(at),
                b'{' | b'[' => self.depth += 1,
                b'}' | b']' => {
                    self.depth -= 1;
                    if self.depth == 0 {
                        return Prefix::Unclassified;
                    }
                }
                b',' if self.depth == 1 => {
                    self.expecting_key = true;
                    self.model_key = false;
                }
                b':' if self.depth == 1 => {
                    self.awaiting_model = std::mem::take(&mut self.model_key);
                }
                _ => {}
            }
        }
        Prefix::Incomplete
    }
}

#[derive(Clone, Copy)]
pub(super) enum IntakeError {
    Timeout,
    Unidentified,
    AliasLimit,
    Body,
}

impl IntakeError {
    pub(super) fn response(self) -> Response {
        let message = match self {
            Self::Timeout => {
                return json_error(
                    StatusCode::REQUEST_TIMEOUT,
                    "upload_timeout",
                    "Decision upload took too long",
                );
            }
            Self::Unidentified => "Supply the model within the first 65536 request bytes",
            Self::AliasLimit => "Decision request exceeds its alias byte limit",
            Self::Body => "Cannot read request body",
        };
        json_error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large", message)
    }
}

pub(super) async fn collect(
    runtime: &Runtime,
    credential: &CredentialState,
    headers: &HeaderMap,
    body: Body,
    legacy_limit: usize,
    started: Instant,
) -> Result<(Bytes, bool), IntakeError> {
    let policy = &runtime.policy.config;
    let class_budget = policy.class_timeout_budgets.get(&credential.class);
    let remaining = policy
        .retry_policy
        .remaining(class_budget, started)
        .ok_or(IntakeError::Timeout)?;
    let upload_remaining = systemone::MAX_UPLOAD_TIME
        .checked_sub(started.elapsed())
        .ok_or(IntakeError::Timeout)?;
    let deadline = tokio::time::Instant::now() + remaining.min(upload_remaining);
    let mut stream = body.into_data_stream();
    let mut prefix = Vec::new();
    let mut scanner = ModelPrefix::default();
    let passthrough = legacy_limit == usize::MAX;
    let classification_limit = if passthrough {
        systemone::MAX_REQUEST_BYTES
    } else {
        legacy_limit
    };
    let classification_error = if passthrough {
        IntakeError::Unidentified
    } else {
        IntakeError::Body
    };
    let mut decision_limit = None;
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|len| len.parse::<usize>().ok());
    loop {
        let Some(chunk) = tokio::time::timeout_at(deadline, stream.next())
            .await
            .map_err(|_| IntakeError::Timeout)?
        else {
            return Ok((prefix.into(), decision_limit.is_some()));
        };
        let chunk = chunk.map_err(|_| IntakeError::Body)?;
        let total = prefix.len().saturating_add(chunk.len());
        if let Some(limit) = decision_limit {
            if total > limit {
                return Err(IntakeError::AliasLimit);
            }
            prefix.extend_from_slice(&chunk);
            continue;
        }
        let needed = (classification_limit - prefix.len()).min(chunk.len());
        prefix.extend_from_slice(&chunk[..needed]);
        match scanner.scan(&prefix) {
            Prefix::Model(model) => {
                if let Some(alias) = policy
                    .aliases
                    .get(&model)
                    .filter(|alias| alias.endpoint == Endpoint::Systemone)
                {
                    let limit = alias.context_limit as usize;
                    if total > limit || declared.is_some_and(|size| size > limit) {
                        return Err(IntakeError::AliasLimit);
                    }
                    decision_limit = Some(limit);
                } else {
                    let rest = chunk.slice(needed..);
                    let chunks = futures_util::stream::iter([Ok(Bytes::from(prefix)), Ok(rest)]);
                    return axum::body::to_bytes(
                        Body::from_stream(chunks.chain(stream)),
                        legacy_limit,
                    )
                    .await
                    .map(|body| (body, false))
                    .map_err(|_| IntakeError::Body);
                }
            }
            Prefix::Incomplete if total >= classification_limit => {
                return Err(classification_error);
            }
            Prefix::Unclassified if total > classification_limit => {
                return Err(classification_error);
            }
            Prefix::Incomplete | Prefix::Unclassified => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_prefix_ignores_nested_names_and_handles_split_escapes() {
        let input = br#" { "state":[{"model":"fake"}, "\"model\""], "m\u006fdel" : "d\u0065cide", "other":"tail"}"#;
        let mut scanner = ModelPrefix::default();
        for end in 1..=input.len() {
            match scanner.scan(&input[..end]) {
                Prefix::Incomplete => {}
                Prefix::Model(model) => {
                    assert_eq!(model, "decide");
                    assert_eq!(input[end - 1], b'"');
                    assert!(end < input.len());
                    return;
                }
                Prefix::Unclassified => panic!("valid input lost its model"),
            }
        }
        panic!("no model found");
    }
}
