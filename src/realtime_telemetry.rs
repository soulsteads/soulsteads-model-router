//! Bounded in-memory request lifecycle telemetry for the operator dashboard.
//! Events carry correlation and timing metadata only: never prompt/response text.
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Mutex, OnceLock},
    time::Instant,
};

const CAPACITY: usize = 500;

#[derive(Clone)]
struct Event {
    seq: u64,
    at: Instant,
    request_id: Option<String>,
    stage: &'static str,
    endpoint: &'static str,
    route: String,
    alias: Option<String>,
    elapsed_ms: u64,
    detail: String,
}

#[derive(Default)]
struct Store {
    seq: u64,
    events: VecDeque<Event>,
    repetition_detected: u64,
}

fn store() -> &'static Mutex<Store> {
    static STORE: OnceLock<Mutex<Store>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(Store::default()))
}

pub(crate) fn record(
    request_id: Option<&str>,
    stage: &'static str,
    endpoint: &'static str,
    route: &str,
    alias: Option<&str>,
    elapsed_ms: u64,
    detail: impl Into<String>,
) {
    let mut store = store().lock().unwrap_or_else(|e| e.into_inner());
    store.seq = store.seq.saturating_add(1);
    if stage == "repetition_detected" {
        store.repetition_detected = store.repetition_detected.saturating_add(1);
    }
    let seq = store.seq;
    store.events.push_back(Event {
        seq,
        at: Instant::now(),
        request_id: request_id.map(str::to_owned),
        stage,
        endpoint,
        route: route.to_owned(),
        alias: alias.map(str::to_owned),
        elapsed_ms,
        detail: detail.into(),
    });
    while store.events.len() > CAPACITY {
        store.events.pop_front();
    }
}

pub(crate) fn snapshot(limit: usize) -> Value {
    let store = store().lock().unwrap_or_else(|e| e.into_inner());
    let events: Vec<Value> = store
        .events
        .iter()
        .rev()
        .take(limit.min(CAPACITY))
        .map(|event| {
            json!({
                "seq": event.seq,
                "age_seconds": event.at.elapsed().as_secs(),
                "request_id": event.request_id,
                "stage": event.stage,
                "endpoint": event.endpoint,
                "route": event.route,
                "alias": event.alias,
                "elapsed_ms": event.elapsed_ms,
                "detail": event.detail,
            })
        })
        .collect();
    json!({
        "capacity": CAPACITY,
        "retained": store.events.len(),
        "repetition_detected_total": store.repetition_detected,
        "events": events,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_is_bounded_and_newest_first() {
        record(Some("req"), "admission", "chat", "route", Some("alias"), 1, "ok");
        let value = snapshot(1);
        assert_eq!(value["events"][0]["stage"], "admission");
        assert_eq!(value["capacity"], CAPACITY);
    }
}
