//! Bounded, opt-in speech and transcription routing to local audio services.

use super::*;
use axum::{
    body::{Body, to_bytes},
    extract::{FromRequest, Multipart, Request},
};
use reqwest::multipart::{Form, Part};
use std::sync::LazyLock;

const MAX_SPEECH_JSON: usize = 64 * 1024;
const MAX_UPLOAD: usize = 25 * 1024 * 1024;
const MAX_REPLY: usize = 25 * 1024 * 1024;
static ADMISSION: Semaphore = Semaphore::const_new(4);
static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(120))
        .build()
        .expect("audio HTTP client")
});

fn invalid(message: &str) -> Response {
    json_error(StatusCode::BAD_REQUEST, "invalid_audio_request", message)
}

fn upstream_failed() -> Response {
    json_error(
        StatusCode::BAD_GATEWAY,
        "audio_upstream_error",
        "Audio service returned an invalid response",
    )
}

fn valid_transcription_reply(content_type: &str, bytes: &[u8]) -> bool {
    if content_type == "application/json" {
        return serde_json::from_slice::<Value>(bytes)
            .ok()
            .is_some_and(|body| body.get("text").is_some_and(Value::is_string));
    }
    std::str::from_utf8(bytes).is_ok()
}

fn speech(body: &[u8]) -> Result<(String, Value), Response> {
    let payload: Value =
        serde_json::from_slice(body).map_err(|_| invalid("Expected speech JSON"))?;
    let obj = payload
        .as_object()
        .ok_or_else(|| invalid("Expected speech JSON object"))?;
    if obj.keys().any(|k| {
        ![
            "model",
            "input",
            "voice",
            "response_format",
            "speed",
            "instructions",
            "stream_format",
        ]
        .contains(&k.as_str())
    }) {
        return Err(invalid("Unknown speech field"));
    }
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .ok_or_else(|| invalid("Missing or invalid model"))?;
    let bounded_text = |key: &str, max: usize| {
        obj.get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= max)
    };
    if !bounded_text("input", 4096) || !bounded_text("voice", 128) {
        return Err(invalid(
            "Speech requires input (up to 4096 characters) and voice",
        ));
    }
    if obj
        .get("speed")
        .is_some_and(|v| !v.as_f64().is_some_and(|n| (0.25..=4.0).contains(&n)))
        || (obj.contains_key("instructions") && !bounded_text("instructions", 4096))
        || obj
            .get("stream_format")
            .is_some_and(|v| v.as_str() != Some("audio"))
        || obj.get("response_format").is_some_and(|v| {
            !matches!(
                v.as_str(),
                Some("mp3" | "wav" | "opus" | "aac" | "flac" | "pcm")
            )
        })
    {
        return Err(invalid("Invalid or unsupported speech options"));
    }
    Ok((model.to_owned(), payload))
}

struct Upload {
    model: String,
    options: Vec<(String, String)>,
    bytes: axum::body::Bytes,
    filename: String,
}

fn audio_content_type(filename: &str) -> &'static str {
    match filename.rsplit_once('.').map(|(_, ext)| ext) {
        Some("wav") => "audio/wav",
        Some("mp3" | "mpeg" | "mpga") => "audio/mpeg",
        Some("mp4" | "m4a") => "audio/mp4",
        Some("ogg" | "oga") => "audio/ogg",
        Some("webm") => "audio/webm",
        Some("flac") => "audio/flac",
        _ => "application/octet-stream",
    }
}

async fn transcription(req: Request) -> Result<Upload, Response> {
    let mut body = Multipart::from_request(req, &())
        .await
        .map_err(|_| invalid("Expected multipart/form-data"))?;
    let mut names = std::collections::HashSet::new();
    let mut model = None;
    let mut clip = None;
    let mut options = Vec::new();
    while let Some(field) = body
        .next_field()
        .await
        .map_err(|_| invalid("Invalid multipart upload"))?
    {
        let name = field
            .name()
            .ok_or_else(|| invalid("Unnamed multipart field"))?
            .to_owned();
        if !names.insert(name.clone()) {
            return Err(invalid("Duplicate multipart field"));
        }
        if name == "file" {
            let filename = field
                .file_name()
                .ok_or_else(|| invalid("Expected an uploaded audio file"))?;
            let ext = filename
                .rsplit_once('.')
                .map(|(_, ext)| ext.to_ascii_lowercase());
            let ext = ext
                .filter(|e| {
                    matches!(
                        e.as_str(),
                        "wav"
                            | "mp3"
                            | "mp4"
                            | "m4a"
                            | "mpeg"
                            | "mpga"
                            | "webm"
                            | "ogg"
                            | "flac"
                            | "oga"
                    )
                })
                .ok_or_else(|| invalid("Unsupported audio file extension"))?;
            let bytes = field
                .bytes()
                .await
                .map_err(|_| invalid("Invalid audio file"))?;
            if bytes.is_empty() {
                return Err(invalid("Empty audio file"));
            }
            clip = Some((bytes, format!("audio.{ext}")));
        } else {
            if field.file_name().is_some()
                || !matches!(
                    name.as_str(),
                    "model" | "language" | "prompt" | "response_format" | "temperature" | "stream"
                )
            {
                return Err(invalid("Unsupported transcription field"));
            }
            let val = field
                .text()
                .await
                .map_err(|_| invalid("Invalid transcription option"))?;
            if val.len() > 4096 {
                return Err(invalid("Transcription option too long"));
            }
            match name.as_str() {
                "model" => {
                    if val.is_empty() || val.len() > 64 {
                        return Err(invalid("Invalid model"));
                    }
                    model = Some(val);
                }
                "response_format"
                    if !matches!(
                        val.as_str(),
                        "json" | "text" | "srt" | "vtt" | "verbose_json"
                    ) =>
                {
                    return Err(invalid("Unsupported transcription response format"));
                }
                "temperature" if !val.parse::<f64>().is_ok_and(|n| (0.0..=1.0).contains(&n)) => {
                    return Err(invalid("Invalid transcription temperature"));
                }
                "stream" if val != "false" => {
                    return Err(invalid("Streaming transcription is not supported"));
                }
                "stream" => {}
                _ => options.push((name, val)),
            }
        }
    }
    let (bytes, filename) = clip.ok_or_else(|| invalid("Missing audio file"))?;
    Ok(Upload {
        model: model.ok_or_else(|| invalid("Missing model"))?,
        options,
        bytes,
        filename,
    })
}

pub(super) async fn dispatch(runtime: Arc<Runtime>, req: Request, endpoint: Endpoint) -> Response {
    let credential = match authorize(&runtime, req.headers()).await {
        Ok(c) => c,
        Err(e) => return e,
    };
    let Ok(_class) = credential.class_semaphore.clone().try_acquire_owned() else {
        return json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "class_capacity",
            "Too many requests",
        );
    };
    let Ok(_audio) = ADMISSION.try_acquire() else {
        return json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "audio_capacity",
            "Audio request limit reached",
        );
    };
    let (parts, body) = req.into_parts();
    let limit = if endpoint == Endpoint::Speech {
        MAX_SPEECH_JSON
    } else {
        MAX_UPLOAD
    };
    let body = match tokio::time::timeout(Duration::from_secs(30), to_bytes(body, limit)).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request_too_large",
                "Cannot read audio request within its byte limit",
            );
        }
        Err(_) => {
            return json_error(
                StatusCode::REQUEST_TIMEOUT,
                "upload_timeout",
                "Audio upload took too long",
            );
        }
    };
    let (alias_name, payload) = if endpoint == Endpoint::Speech {
        let is_json = parts
            .headers
            .get("content-type")
            .and_then(|h| h.to_str().ok())
            .is_some_and(|s| {
                s.split(';')
                    .next()
                    .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json"))
            });
        if !is_json {
            return invalid("Speech requires application/json");
        }
        match speech(&body) {
            Ok((m, v)) => (m, Ok(v)),
            Err(e) => return e,
        }
    } else {
        match transcription(Request::from_parts(parts, Body::from(body))).await {
            Ok(mut upload) => (std::mem::take(&mut upload.model), Err(upload)),
            Err(e) => return e,
        }
    };
    if !credential.config.aliases.contains(&alias_name) {
        return json_error(
            StatusCode::FORBIDDEN,
            "model_not_allowed",
            "Model is not authorized",
        );
    }
    let Some(alias) = runtime.policy.config.aliases.get(&alias_name) else {
        return json_error(
            StatusCode::NOT_FOUND,
            "model_not_found",
            "Audio model is not configured",
        );
    };
    if alias.endpoint != endpoint {
        return json_error(
            StatusCode::BAD_REQUEST,
            "wrong_endpoint",
            "Model does not support this endpoint",
        );
    }
    let Some(entry) = alias.routes.iter().find(|entry| entry.enabled) else {
        return upstream_failed();
    };
    if !credential.config.allowed_routes.is_empty()
        && !credential.config.allowed_routes.contains(&entry.route)
    {
        return json_error(
            StatusCode::FORBIDDEN,
            "route_not_allowed",
            "Route is not authorized",
        );
    }
    let Some((idx, route)) = runtime
        .policy
        .routes
        .iter()
        .enumerate()
        .find(|(_, route)| route.config.enabled && route.config.name == entry.route)
    else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "route_unavailable",
            "Audio route is unavailable",
        );
    };
    let Ok(_route) = runtime.semaphores[idx].clone().try_acquire_owned() else {
        return json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "route_capacity",
            "Audio model is at capacity",
        );
    };
    let path = if endpoint == Endpoint::Speech {
        "/audio/speech"
    } else {
        "/audio/transcriptions"
    };
    let mut request = CLIENT.post(format!(
        "{}{path}",
        route.config.base_url.trim_end_matches('/')
    ));
    if let Some(key) = route
        .key
        .as_deref()
        .and_then(|key| std::str::from_utf8(key).ok())
    {
        request = request.bearer_auth(key);
    }
    match payload {
        Ok(mut json) => {
            json["model"] = Value::String(route.config.model.clone());
            request = request.json(&json);
        }
        Err(upload) => {
            let mut form = Form::new().text("model", route.config.model.clone()).part(
                "file",
                Part::stream(upload.bytes)
                    .mime_str(audio_content_type(&upload.filename))
                    .expect("static audio MIME type")
                    .file_name(upload.filename),
            );
            for (name, val) in upload.options {
                form = form.text(name, val);
            }
            request = request.multipart(form);
        }
    }
    runtime.route_attempts[idx].fetch_add(1, Ordering::Relaxed);
    let Ok(mut reply) = request.send().await else {
        return upstream_failed();
    };
    if !reply.status().is_success() {
        return if reply.status() == StatusCode::BAD_REQUEST
            || reply.status() == StatusCode::UNPROCESSABLE_ENTITY
        {
            invalid("Audio service rejected the request")
        } else {
            upstream_failed()
        };
    }
    let Some(content_type) = reply.headers().get("content-type").cloned() else {
        return upstream_failed();
    };
    let kind = content_type
        .to_str()
        .ok()
        .and_then(|s| s.split(';').next())
        .unwrap_or("")
        .trim();
    let permitted = if endpoint == Endpoint::Speech {
        kind.starts_with("audio/") || kind == "application/octet-stream"
    } else {
        matches!(
            kind,
            "application/json" | "text/plain" | "text/vtt" | "application/x-subrip"
        )
    };
    if !permitted || reply.content_length().is_some_and(|n| n > MAX_REPLY as u64) {
        return upstream_failed();
    }
    let mut bytes = Vec::new();
    loop {
        match reply.chunk().await {
            Ok(Some(chunk)) if bytes.len().saturating_add(chunk.len()) <= MAX_REPLY => {
                bytes.extend_from_slice(&chunk)
            }
            Ok(None) => break,
            _ => return upstream_failed(),
        }
    }
    if bytes.is_empty()
        || (endpoint == Endpoint::Transcriptions && !valid_transcription_reply(kind, &bytes))
    {
        return upstream_failed();
    }
    runtime.route_completions[idx].fetch_add(1, Ordering::Relaxed);
    let mut response = Response::new(Body::from(bytes));
    response
        .headers_mut()
        .insert(axum::http::header::CONTENT_TYPE, content_type);
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn audio_transcription_rejects_malformed_success_replies() {
        assert!(valid_transcription_reply(
            "application/json",
            br#"{"text":""}"#
        ));
        assert!(!valid_transcription_reply(
            "application/json",
            br#"{"error":"no audio"}"#
        ));
        assert!(!valid_transcription_reply(
            "application/json",
            br#"{"text":42}"#
        ));
        assert!(!valid_transcription_reply("application/json", b"not JSON"));
        assert!(!valid_transcription_reply("text/plain", &[0xff]));
        assert!(valid_transcription_reply("text/plain", b"hello"));
    }

    #[tokio::test]
    async fn audio_transcription_preserves_bytes_and_rejects_duplicate_or_streaming_fields() {
        let model = "--test\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nstt\r\n";
        let file = "--test\r\nContent-Disposition: form-data; name=\"file\"; filename=\"private-name.WAV\"\r\n\r\nclip\r\n";
        let stream = "--test\r\nContent-Disposition: form-data; name=\"stream\"\r\n\r\ntrue\r\n";
        let request = |extra| {
            Request::builder()
                .header("content-type", "multipart/form-data; boundary=test")
                .body(Body::from(format!("{file}{model}{extra}--test--\r\n")))
                .unwrap()
        };

        let upload = transcription(request("")).await.unwrap();
        assert_eq!(upload.model, "stt");
        assert_eq!(upload.filename, "audio.wav");
        assert_eq!(upload.bytes.as_ref(), b"clip");
        assert!(transcription(request(model)).await.is_err());
        assert!(transcription(request(stream)).await.is_err());
    }

    #[test]
    fn audio_speech_json_validates_fields_and_does_not_allow_sse() {
        let valid = json!({"model":"tts","input":"hello","voice":"alloy","response_format":"wav","speed":1.0});
        assert_eq!(
            speech(&serde_json::to_vec(&valid).unwrap()).unwrap().0,
            "tts"
        );
        for (key, value) in [
            ("stream_format", json!("sse")),
            ("speed", json!(0.1)),
            ("voice", json!("")),
            ("input", json!("x".repeat(4097))),
            ("unexpected", json!(true)),
        ] {
            let mut invalid = valid.clone();
            invalid[key] = value;
            assert!(
                speech(&serde_json::to_vec(&invalid).unwrap()).is_err(),
                "{key}"
            );
        }
    }
}
