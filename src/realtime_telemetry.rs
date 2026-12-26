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
        record(
            Some("req"),
            "admission",
            "chat",
            "route",
            Some("alias"),
            1,
            "ok",
        );
        let value = snapshot(1);
        assert_eq!(value["events"][0]["stage"], "admission");
        assert_eq!(value["capacity"], CAPACITY);
    }

    #[test]
    fn shingle_is_shared_only_after_three_distinct_prompts() {
        let shingle = 0x5eed_0001;
        assert!(observe_shingles(1, &[shingle]).is_empty());
        // A replay of the same prompt must not count again.
        assert!(observe_shingles(1, &[shingle]).is_empty());
        assert!(observe_shingles(2, &[shingle]).is_empty());
        assert_eq!(observe_shingles(3, &[shingle]), [shingle]);
    }

    #[test]
    fn shared_shingles_survive_a_generation_rotation() {
        let base = 0x5eed_1000;
        // Fill a generation so the next call rotates it into `previous`.
        let filler: Vec<u64> = (0..SHINGLE_GENERATION_CAPACITY as u64)
            .map(|i| 0x7000_0000 + i)
            .collect();
        assert!(observe_shingles(10, &[base]).is_empty());
        assert!(observe_shingles(11, &[base]).is_empty());
        observe_shingles(12, &filler);
        assert_eq!(observe_shingles(13, &[base]), [base]);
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

/// Prompts that produced a shingle, remembered as fingerprints only.
#[derive(Clone, Copy, Default)]
struct Seen {
    prompts: [u64; 3],
    len: usize,
}

/// Shingles seen in recent output, in two generations. A generation is dropped
/// whole when it ages out or fills, so memory is bounded without scanning, and
/// the previous generation keeps the signal alive across a rotation.
#[derive(Default)]
struct ShingleWindow {
    current: HashMap<u64, Seen>,
    previous: HashMap<u64, Seen>,
    rotated: Option<Instant>,
}

const SHINGLE_GENERATION_SECONDS: u64 = 150;
const SHINGLE_GENERATION_CAPACITY: usize = 16384;

/// Cross-request loop signal: the same output passage appearing for at least
/// three different prompts within five minutes. Only hashes are stored.
///
/// Returns the subset of `shingles` that is now shared. Counting prompts rather
/// than requests keeps retries and temperature-0 replays of one prompt, which
/// legitimately repeat their output, from looking like a loop.
pub(crate) fn observe_shingles(prompt: u64, shingles: &[u64]) -> Vec<u64> {
    static WINDOW: OnceLock<Mutex<ShingleWindow>> = OnceLock::new();
    let mut window = WINDOW
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    let rotated = *window.rotated.get_or_insert(now);
    if now.duration_since(rotated).as_secs() >= SHINGLE_GENERATION_SECONDS
        || window.current.len() >= SHINGLE_GENERATION_CAPACITY
    {
        window.previous = std::mem::take(&mut window.current);
        window.rotated = Some(now);
    }
    let mut shared = Vec::new();
    for &shingle in shingles {
        let mut seen = match window.current.get(&shingle) {
            Some(seen) => *seen,
            None => window.previous.get(&shingle).copied().unwrap_or_default(),
        };
        if !seen.prompts[..seen.len].contains(&prompt) && seen.len < seen.prompts.len() {
            seen.prompts[seen.len] = prompt;
            seen.len += 1;
        }
        if seen.len >= seen.prompts.len() {
            shared.push(shingle);
        }
        window.current.insert(shingle, seen);
    }
    shared
}

/// Failures within 60 seconds that open a route's breaker. Read once.
fn breaker_threshold() -> usize {
    static THRESHOLD: OnceLock<usize> = OnceLock::new();
    *THRESHOLD.get_or_init(|| {
        std::env::var("SOULSTEADS_BREAKER_THRESHOLD")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|v| *v > 0)
            .unwrap_or(3)
    })
}

/// Fallback-storm guard: repeated failures in 60s open the breaker for a route.
///
/// Keyed by route index. That is stable for the life of a `Runtime` and across
/// reloads, because `validate_reload` rejects any change to route identity,
/// order or capacity, so the same index always names the same route.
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
