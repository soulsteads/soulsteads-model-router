//! Bounded in-memory request lifecycle telemetry for the operator dashboard.
//! Events carry correlation and timing metadata only: never prompt/response text.
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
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
    agent_loop_detected: u64,
    shingle_requests: HashMap<u64, Vec<(Instant, String)>>,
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
    if stage == "agent_loop_detected" {
        store.agent_loop_detected = store.agent_loop_detected.saturating_add(1);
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
        "agent_loop_detected_total": store.agent_loop_detected,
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

    #[test]
    fn shingle_is_shared_only_after_three_distinct_requests() {
        let shingle = 0x5eed_0001;
        assert!(!observe_shingle(Some("a"), shingle));
        assert!(!observe_shingle(Some("a"), shingle));
        assert!(!observe_shingle(Some("b"), shingle));
        assert!(observe_shingle(Some("c"), shingle));
    }

    #[test]
    fn breaker_opens_per_route_and_per_instance() {
        let breaker = Breaker::default();
        for _ in 1..breaker_threshold() {
            assert!(!breaker.record_failure(0));
        }
        assert!(breaker.record_failure(0));
        assert!(breaker.is_open(0));
        assert!(!breaker.is_open(1));
        assert!(!Breaker::default().is_open(0));
    }
}


/// Cross-request loop signal: same output sequence appearing in at least
/// three distinct requests within five minutes. Hashes only, no text stored.
pub(crate) fn observe_shingle(request_id: Option<&str>, shingle: u64) -> bool {
    let Some(request_id) = request_id else { return false };
    let mut store = store().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    let entries = store.shingle_requests.entry(shingle).or_default();
    entries.retain(|(at, _)| now.duration_since(*at).as_secs() <= 300);
    if !entries.iter().any(|(_, id)| id == request_id) {
        entries.push((now, request_id.to_owned()));
    }
    // Three distinct request IDs are enough; keep only the newest three.
    if entries.len() > 3 {
        entries.remove(0);
    }
    let shared = entries.len() >= 3;
    if store.shingle_requests.len() > 8192 {
        store.shingle_requests.retain(|_, entries| {
            entries.retain(|(at, _)| now.duration_since(*at).as_secs() <= 300);
            !entries.is_empty()
        });
        // Still full of live entries: drop them rather than grow and rescan.
        if store.shingle_requests.len() > 8192 {
            store.shingle_requests.clear();
        }
    }
    shared
}

fn breaker_threshold() -> usize {
    std::env::var("SOULSTEADS_BREAKER_THRESHOLD")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|v| *v > 0)
        .unwrap_or(3)
}

/// Fallback-storm guard: repeated failures in 60s open the breaker for a route.
#[derive(Default)]
pub(crate) struct Breaker(Mutex<HashMap<usize, Vec<Instant>>>);

impl Breaker {
    /// Records a failure and returns whether the breaker is now open.
    pub(crate) fn record_failure(&self, route: usize) -> bool {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let entries = map.entry(route).or_default();
        entries.retain(|at| at.elapsed().as_secs() < 60);
        entries.push(Instant::now());
        entries.len() >= breaker_threshold()
    }

    pub(crate) fn is_open(&self, route: usize) -> bool {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        map.get_mut(&route).is_some_and(|entries| {
            entries.retain(|at| at.elapsed().as_secs() < 60);
            entries.len() >= breaker_threshold()
        })
    }
}
