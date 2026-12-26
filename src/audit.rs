use crate::{Runtime, audit_identity, audit_sink};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

pub(crate) const BUCKETS: [u64; 17] = [
    1, 5, 10, 25, 50, 100, 250, 500, 1000, 2500, 5000, 10000, 30000, 60000, 120000, 300000, 900000,
];
const MAX_GROUPS: usize = 1024;
const OUTCOMES: [&str; 8] = [
    "success_first_attempt",
    "recovered_after_retry",
    "failed",
    "failed_after_retry",
    "overload",
    "rejected",
    "cancelled",
    "passthrough_complete",
];

#[derive(Clone, Default)]
struct Histogram {
    counts: [u64; 18],
    sum: u64,
}
impl Histogram {
    fn observe(&mut self, elapsed: u64) {
        self.counts[BUCKETS.partition_point(|bound| *bound < elapsed)] += 1;
        self.sum = self.sum.saturating_add(elapsed);
    }
    fn render(&self, name: &str, labels: &str, output: &mut String) {
        let mut count = 0;
        for (idx, bound) in BUCKETS.iter().enumerate() {
            count += self.counts[idx];
            output.push_str(&format!(
                "soulsteads_router_audit_{name}_milliseconds_bucket{{{labels},le=\"{bound}\"}} {count}\n"
            ));
        }
        count += self.counts[BUCKETS.len()];
        output.push_str(&format!("soulsteads_router_audit_{name}_milliseconds_bucket{{{labels},le=\"+Inf\"}} {count}\nsoulsteads_router_audit_{name}_milliseconds_sum{{{labels}}} {}\nsoulsteads_router_audit_{name}_milliseconds_count{{{labels}}} {count}\n",self.sum));
    }
}
#[derive(Clone, Default)]
struct Group {
    duration: Histogram,
    headers: Histogram,
    first_output: Histogram,
    attempts: Histogram,
    outcomes: [u64; 8],
    backend_complete: u64,
    backend_failed: u64,
    backend_incomplete: u64,
    backend_unknown: u64,
    delivery_complete: u64,
    usage_samples: [u64; 3],
    usage_tokens: [u64; 3],
}
#[derive(Default)]
pub(crate) struct Metrics {
    groups: Mutex<BTreeMap<(String, String, &'static str), Group>>,
    pub(crate) dropped: AtomicU64,
}
impl Metrics {
    fn update(
        &self,
        route: &str,
        class: &str,
        endpoint: &'static str,
        update: impl FnOnce(&mut Group),
    ) {
        let mut groups = self
            .groups
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let key = (label(route).to_owned(), label(class).to_owned(), endpoint);
        if !groups.contains_key(&key) && groups.len() >= MAX_GROUPS {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        update(groups.entry(key).or_default());
    }
    pub(crate) fn snapshot(&self) -> Value {
        json!({"groups":self.groups.lock().unwrap_or_else(|error| error.into_inner()).len(),"max_groups":MAX_GROUPS,"observations_dropped":self.dropped.load(Ordering::Relaxed)})
    }
    pub(crate) fn render(&self) -> String {
        let mut output = format!(
            "soulsteads_router_audit_observations_dropped_total {}\n",
            self.dropped.load(Ordering::Relaxed)
        );
        for name in ["duration", "headers", "first_output", "attempt"] {
            output.push_str(&format!(
                "# TYPE soulsteads_router_audit_{name}_milliseconds histogram\n"
            ));
        }
        for (name, counter) in [
            ("queue_full", &audit_sink::COUNTERS.full),
            ("format_dropped", &audit_sink::COUNTERS.oversize),
            ("sink_errors", &audit_sink::COUNTERS.errors),
            ("disconnected", &audit_sink::COUNTERS.disconnected),
            ("written", &audit_sink::COUNTERS.written),
            ("abandoned", &audit_sink::COUNTERS.abandoned),
        ] {
            output.push_str(&format!(
                "soulsteads_router_audit_log_{name}_total {}\n",
                counter.load(Ordering::Relaxed)
            ));
        }
        let groups = self
            .groups
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        for ((route, class, endpoint), group) in &groups {
            let labels = format!(
                "route={},class={},endpoint=\"{endpoint}\"",
                json!(route),
                json!(class)
            );
            for (name, histogram) in [
                ("duration", &group.duration),
                ("headers", &group.headers),
                ("first_output", &group.first_output),
                ("attempt", &group.attempts),
            ] {
                histogram.render(name, &labels, &mut output);
            }
            for (idx, outcome) in OUTCOMES.iter().enumerate() {
                output.push_str(&format!(
                    "soulsteads_router_audit_outcomes_total{{{labels},outcome=\"{outcome}\"}} {}\n",
                    group.outcomes[idx]
                ));
            }
            output.push_str(&format!("soulsteads_router_audit_backend_total{{{labels},outcome=\"complete\"}} {}\nsoulsteads_router_audit_backend_total{{{labels},outcome=\"failed\"}} {}\n",group.backend_complete,group.backend_failed));
            output.push_str(&format!("soulsteads_router_audit_backend_total{{{labels},outcome=\"incomplete\"}} {}\nsoulsteads_router_audit_backend_total{{{labels},outcome=\"unknown\"}} {}\nsoulsteads_router_audit_delivery_completed_total{{{labels}}} {}\n",group.backend_incomplete,group.backend_unknown,group.delivery_complete));
            for (idx, name) in ["input", "output", "total"].iter().enumerate() {
                output.push_str(&format!("soulsteads_router_audit_usage_{name}_tokens_samples_total{{{labels}}} {}\nsoulsteads_router_audit_usage_{name}_tokens_total{{{labels}}} {}\n",group.usage_samples[idx],group.usage_tokens[idx]));
            }
        }
        output
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Usage {
    pub(crate) input: Option<u64>,
    pub(crate) output: Option<u64>,
    pub(crate) total: Option<u64>,
}
impl Usage {
    pub(crate) fn read(value: &Value) -> Self {
        let usage = value.get("usage").or_else(|| {
            value
                .get("response")
                .and_then(|response| response.get("usage"))
        });
        let get = |names: &[&str]| {
            usage.and_then(|usage| {
                names.iter().find_map(|name| {
                    usage
                        .get(*name)
                        .and_then(Value::as_u64)
                        .filter(|count| *count <= 1_000_000_000)
                })
            })
        };
        Self {
            input: get(&["input_tokens", "prompt_tokens"]),
            output: get(&["output_tokens", "completion_tokens"]),
            total: get(&["total_tokens"]),
        }
    }
    fn merge(&mut self, next: Self) {
        if next.input.is_some() {
            self.input = next.input;
        }
        if next.output.is_some() {
            self.output = next.output;
        }
        if next.total.is_some() {
            self.total = next.total;
        }
    }
}

pub(crate) struct RequestAudit {
    pub(crate) started: Instant,
    request_id: Option<String>,
    runtime: Option<Arc<Runtime>>,
    endpoint: &'static str,
    route: String,
    class: String,
    attempts: u64,
    failed_attempts: u64,
    last_attempt_outcome: &'static str,
    last_attempt_status: Option<u16>,
    passthrough_target: Option<(Arc<Runtime>, usize)>,
    first_output: Option<u64>,
    usage: Usage,
    reported_model: bool,
    backend: &'static str,
    passthrough: bool,
    requested_alias: Option<String>,
    policy_reason: Option<&'static str>,
    selected: Option<RouteSelection>,
    /// Hashes of the last 8 output words, as a ring indexed by `words_seen`.
    tail: [u64; 8],
    words_seen: u64,
    shingles: HashMap<u64, u16>,
    repetition_reported: bool,
    /// Fingerprint of the request input, so identical prompts count once.
    input_fingerprint: Option<u64>,
    loop_shingles: HashSet<u64>,
}

struct RouteSelection {
    idx: usize,
    alias: String,
    reason: &'static str,
    fallback_reason: Option<&'static str>,
    status_at_attempt: Option<&'static str>,
    prior_attempt: Option<&'static str>,
}

#[derive(Clone)]
pub(crate) struct RouteReceipt {
    observed: Instant,
    request_id: Option<String>,
    endpoint: &'static str,
    requested_alias: Option<String>,
    selected_alias: String,
    selection_reason: &'static str,
    policy_reason: Option<&'static str>,
    fallback_reason: Option<&'static str>,
    prior_attempt: Option<&'static str>,
    route_status: &'static str,
    outcome: &'static str,
    backend_outcome: &'static str,
    model_confirmed: bool,
    elapsed_ms: u64,
    first_output_ms: Option<u64>,
    attempts: u64,
    usage: Usage,
}

impl RouteReceipt {
    pub(crate) fn snapshot(&self, route: &crate::config::Route) -> Option<Value> {
        let age = self.observed.elapsed();
        if age > Duration::from_secs(300) {
            return None;
        }
        let address_scope = if route.kind == crate::RouteKind::Cloud {
            Some("cloud")
        } else if route.kind == crate::RouteKind::Systemone {
            route.private_http_ip.map(|ip| {
                let [first, second, ..] = ip.octets();
                if ip.is_loopback() {
                    "loopback"
                } else if first == 100 && (64..=127).contains(&second) {
                    "tailnet"
                } else {
                    "private_lan"
                }
            })
        } else {
            reqwest::Url::parse(&route.base_url)
                .ok()
                .and_then(|url| url.host_str()?.parse::<std::net::IpAddr>().ok())
                .map(|ip| {
                    if ip.is_loopback() {
                        "loopback"
                    } else {
                        "tailnet"
                    }
                })
        };
        Some(json!({
            "request_id": self.request_id,
            "age_seconds": age.as_secs(),
            "endpoint": self.endpoint,
            "requested_alias": self.requested_alias,
            "selected_alias": self.selected_alias,
            "selection_reason": self.selection_reason,
            "policy_reason": self.policy_reason,
            "fallback_reason": self.fallback_reason,
            "prior_attempt_outcome": self.prior_attempt,
            "route_status_at_attempt": self.route_status,
            "endpoint_address_scope": address_scope,
            "validated_upstream_model": self.model_confirmed.then_some(&route.model),
            "outcome": self.outcome,
            "backend_outcome": self.backend_outcome,
            "elapsed_ms": self.elapsed_ms,
            "first_output_ms": self.first_output_ms,
            "attempts": self.attempts,
            "usage": {"input_tokens": self.usage.input, "output_tokens": self.usage.output, "total_tokens": self.usage.total},
        }))
    }
}

pub(crate) type Context = Arc<Mutex<RequestAudit>>;
tokio::task_local! { pub(crate) static CURRENT: Context; }
tokio::task_local! { static INTERNAL_INFERENCE: (); }

pub(crate) async fn without_request_accounting<T>(
    inference: impl std::future::Future<Output = T>,
) -> T {
    INTERNAL_INFERENCE.scope((), inference).await
}

fn request_context() -> Option<Context> {
    if INTERNAL_INFERENCE.try_with(|_| ()).is_ok() {
        return None;
    }
    CURRENT.try_with(Clone::clone).ok()
}

pub(crate) fn context(
    started: Instant,
    endpoint: &'static str,
    request_id: Option<String>,
) -> Context {
    Arc::new(Mutex::new(RequestAudit {
        started,
        request_id,
        runtime: None,
        endpoint,
        route: "unselected".into(),
        class: "unknown".into(),
        attempts: 0,
        failed_attempts: 0,
        last_attempt_outcome: "unavailable",
        last_attempt_status: None,
        passthrough_target: None,
        first_output: None,
        usage: Usage::default(),
        reported_model: false,
        backend: "unavailable",
        passthrough: false,
        requested_alias: None,
        policy_reason: None,
        selected: None,
        tail: [0; 8],
        words_seen: 0,
        shingles: HashMap::new(),
        repetition_reported: false,
        input_fingerprint: None,
        loop_shingles: HashSet::new(),
    }))
}
fn current(update: impl FnOnce(&mut RequestAudit)) {
    if let Some(context) = request_context() {
        update(&mut context.lock().unwrap_or_else(|error| error.into_inner()));
    }
}
fn telemetry(request: &RequestAudit, stage: &'static str, detail: impl Into<String>) {
    telemetry_for_route(request, &request.route, stage, detail);
}

fn telemetry_for_route(
    request: &RequestAudit,
    route: &str,
    stage: &'static str,
    detail: impl Into<String>,
) {
    crate::realtime_telemetry::record(
        request.request_id.as_deref(),
        stage,
        request.endpoint,
        route,
        request
            .selected
            .as_ref()
            .map(|s| s.alias.as_str())
            .or(request.requested_alias.as_deref()),
        request.started.elapsed().as_millis() as u64,
        detail,
    );
}
pub(crate) fn bind(runtime: &Arc<Runtime>) {
    current(|request| {
        if request.runtime.is_none() {
            request.runtime = Some(runtime.clone());
            tracing::info!(build_source_sha256=audit_identity::BUILD,policy_sha256=%runtime.policy_digest,policy_generation=runtime.policy_generation,"request policy");
        }
    });
}
pub(crate) fn category(class: &str) {
    current(|request| {
        if request.runtime.as_ref().is_some_and(|runtime| {
            runtime
                .policy
                .config
                .credentials
                .iter()
                .any(|credential| credential.class == class)
        }) {
            request.class = label(class).to_owned();
        }
    });
}

pub(crate) fn rejection(reason: &'static str) {
    current(|request| telemetry(request, "rejected", reason));
}
pub(crate) fn requested_alias(alias: &str) {
    current(|request| request.requested_alias = Some(label(alias).to_owned()));
}

pub(crate) fn policy_selection(reason: &'static str) {
    current(|request| request.policy_reason = Some(reason));
}

pub(crate) fn route_selection(alias: &str, selected: &crate::routing::SelectedRoute) {
    current(|request| {
        request.reported_model = false;
        request.selected = Some(RouteSelection {
            idx: selected.idx,
            alias: label(alias).to_owned(),
            reason: selected.reason,
            fallback_reason: selected.fallback_reason,
            status_at_attempt: None,
            prior_attempt: (request.attempts > 0).then_some(request.last_attempt_outcome),
        });
        // The attempt has not started yet, so request.route still identifies
        // the previous attempt (or is unselected on the first attempt).
        let route = request
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.policy.routes.get(selected.idx))
            .map_or("unknown", |route| label(&route.config.name));
        telemetry_for_route(request, route, "route_selected", selected.reason);
    });
}

pub(crate) fn label(value: &str) -> &str {
    if !value.is_empty()
        && value.len() <= 64
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        value
    } else {
        "unknown"
    }
}
pub(crate) fn passthrough(runtime: &Arc<Runtime>, idx: usize) {
    current(|request| {
        request.passthrough = true;
        request.passthrough_target = Some((runtime.clone(), idx));
    });
}
pub(crate) fn passthrough_target() -> Option<(Arc<Runtime>, usize)> {
    request_context().and_then(|context| {
        context
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .passthrough_target
            .clone()
    })
}
pub(crate) struct Attempt<'runtime> {
    runtime: &'runtime Runtime,
    idx: usize,
    started: Instant,
    context: Option<Context>,
    number: u64,
    finished: bool,
}
impl<'runtime> Attempt<'runtime> {
    pub(crate) fn new(runtime: &'runtime Runtime, idx: usize) -> Self {
        let context = request_context();
        let number = if let Some(context) = &context {
            let mut request = context.lock().unwrap_or_else(|error| error.into_inner());
            request.attempts = request.attempts.saturating_add(1);
            request.route = label(&runtime.policy.routes[idx].config.name).to_owned();
            let route_status = runtime.observations.lock().unwrap()[idx].status.name();
            if let Some(selected) = &mut request.selected
                && selected.idx == idx
            {
                selected.status_at_attempt = Some(route_status);
            }
            tracing::info!(
                attempt = request.attempts,
                route = label(&runtime.policy.routes[idx].config.name),
                route_status,
                "upstream attempt started"
            );
            telemetry(
                &request,
                "attempt_started",
                format!("attempt {}", request.attempts),
            );
            request.attempts
        } else {
            0
        };
        Self {
            runtime,
            idx,
            started: Instant::now(),
            context,
            number,
            finished: false,
        }
    }
    pub(crate) fn finish(&mut self, outcome: &'static str, http_status: Option<u16>) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(context) = &self.context {
            let mut request = context.lock().unwrap_or_else(|error| error.into_inner());
            request.last_attempt_outcome = outcome;
            request.last_attempt_status = http_status;
            if !matches!(
                outcome,
                "validated" | "stream_headers" | "passthrough_headers" | "cancelled"
            ) {
                request.failed_attempts = request.failed_attempts.saturating_add(1);
            }
            let elapsed = self.started.elapsed().as_millis() as u64;
            if request.endpoint != "other" {
                self.runtime.audit_metrics.update(
                    &self.runtime.policy.routes[self.idx].config.name,
                    &request.class,
                    request.endpoint,
                    |group| group.attempts.observe(elapsed),
                );
            }
            tracing::info!(
                attempt = self.number,
                route = label(&self.runtime.policy.routes[self.idx].config.name),
                elapsed_ms = elapsed,
                outcome,
                http_status,
                "upstream attempt finished"
            );
            telemetry(&request, "attempt_finished", outcome);
        }
    }
}
impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        self.finish("cancelled", None);
    }
}
/// Distinct sampled 8-word windows shared with other prompts before a request
/// counts as looping. Windows are sampled one in `SHINGLE_SAMPLE`, so six
/// samples are about 24 windows (roughly 31 consecutive words), which keeps a
/// stock opening line from counting.
const LOOP_SHINGLES: usize = 6;
const SHINGLE_SAMPLE: u64 = 4;

fn output_text(value: &Value) -> Option<&str> {
    if let Some(text) = value.get("delta").and_then(Value::as_str) {
        return Some(text);
    }
    value.get("choices")?.as_array()?.iter().find_map(|choice| {
        let delta = choice.get("delta")?;
        delta
            .get("content")
            .and_then(Value::as_str)
            .or_else(|| delta.get("reasoning_content").and_then(Value::as_str))
            .or_else(|| delta.get("reasoning").and_then(Value::as_str))
    })
}

/// Case-folded hash of a word without its surrounding punctuation, computed
/// without allocating. `None` when nothing alphanumeric remains.
fn word_hash(word: &str) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut any = false;
    for c in word
        .trim_matches(|c: char| !c.is_alphanumeric())
        .chars()
        .flat_map(char::to_lowercase)
    {
        c.hash(&mut hasher);
        any = true;
    }
    any.then(|| hasher.finish())
}

fn hash_input(value: &Value, hasher: &mut impl std::hash::Hasher) {
    use std::hash::Hash;
    match value {
        Value::Null => 0u8.hash(hasher),
        Value::Bool(b) => b.hash(hasher),
        Value::Number(n) => n.to_string().hash(hasher),
        Value::String(text) => text.hash(hasher),
        Value::Array(items) => items.iter().for_each(|item| hash_input(item, hasher)),
        Value::Object(map) => map.iter().for_each(|(key, item)| {
            key.hash(hasher);
            hash_input(item, hasher);
        }),
    }
}

/// Records which prompt this request answers. Cross-request loop detection
/// counts distinct prompts, so a retry or a temperature-0 replay of the same
/// prompt, which legitimately repeats its output, never raises an alert.
pub(crate) fn input_fingerprint(request: &Value) {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut found = false;
    for key in ["messages", "input", "instructions", "prompt"] {
        if let Some(part) = request.get(key) {
            found = true;
            hash_input(part, &mut hasher);
        }
    }
    if found {
        let fingerprint = hasher.finish();
        current(|request| request.input_fingerprint = Some(fingerprint));
    }
}

pub(crate) fn observe(value: &Value, output_kind: Option<&'static str>) {
    current(|request| {
        if let Some(text) = output_text(value) {
            let mut sampled: Vec<u64> = Vec::new();
            for word in text.split_whitespace() {
                let Some(hash) = word_hash(word) else {
                    continue;
                };
                request.tail[(request.words_seen % 8) as usize] = hash;
                request.words_seen += 1;
                if request.words_seen < 8 {
                    continue;
                }
                use std::hash::{Hash, Hasher};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                for offset in 0..8 {
                    request.tail[((request.words_seen + offset) % 8) as usize].hash(&mut hasher);
                }
                let shingle = hasher.finish();
                let count = request.shingles.entry(shingle).or_insert(0);
                *count = count.saturating_add(1);
                if *count >= 3 && !request.repetition_reported {
                    request.repetition_reported = true;
                    telemetry(
                        request,
                        "repetition_detected",
                        "same 8-word sequence repeated at least 3 times",
                    );
                }
                if shingle.is_multiple_of(SHINGLE_SAMPLE)
                    && request.loop_shingles.len() < LOOP_SHINGLES
                {
                    sampled.push(shingle);
                }
            }
            if request.shingles.len() > 4096 {
                request.shingles.clear();
            }
            // One lock acquisition per output chunk, and none at all for
            // requests without a prompt fingerprint or after reporting.
            if let Some(fingerprint) = request.input_fingerprint.filter(|_| !sampled.is_empty()) {
                for shared in crate::realtime_telemetry::observe_shingles(fingerprint, &sampled) {
                    if request.loop_shingles.insert(shared)
                        && request.loop_shingles.len() == LOOP_SHINGLES
                    {
                        telemetry(
                            request,
                            "agent_loop_detected",
                            "long output passage shared by at least 3 different prompts within 5 minutes",
                        );
                    }
                }
            }
        }
        request.usage.merge(Usage::read(value));
        request.reported_model |= value.get("model").is_some()
            || (request.endpoint == "responses"
                && value
                    .get("response")
                    .is_some_and(|response| response.get("model").is_some()));
        if request.first_output.is_none()
            && let Some(kind) = output_kind
        {
            let elapsed = request.started.elapsed().as_millis() as u64;
            request.first_output = Some(elapsed);
            tracing::info!(
                elapsed_ms = elapsed,
                output_kind = kind,
                "request first output"
            );
            telemetry(request, "first_output", kind);
        }
    });
}
pub(crate) fn backend(outcome: &'static str) {
    current(|request| request.backend = outcome);
}
fn nonempty(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|text| !text.is_empty())
}
pub(crate) fn meaningful(value: &Value, responses: bool) -> Option<&'static str> {
    if responses {
        let kind = value.get("type").and_then(Value::as_str)?;
        if nonempty(value.get("delta")) {
            return match kind {
                "response.output_text.delta" | "response.refusal.delta" => Some("text"),
                "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                    Some("reasoning")
                }
                "response.function_call_arguments.delta" => Some("tool_arguments"),
                _ => None,
            };
        }
        fn item_kind(item: &Value) -> Option<&'static str> {
            match item.get("type").and_then(Value::as_str)? {
                "function_call" if nonempty(item.get("arguments")) => Some("tool_arguments"),
                "reasoning"
                    if item
                        .get("summary")
                        .and_then(Value::as_array)
                        .is_some_and(|parts| {
                            parts.iter().any(|part| nonempty(part.get("text")))
                        }) =>
                {
                    Some("reasoning")
                }
                "message"
                    if item
                        .get("content")
                        .and_then(Value::as_array)
                        .is_some_and(|parts| {
                            parts.iter().any(|part| {
                                nonempty(part.get("text")) || nonempty(part.get("refusal"))
                            })
                        }) =>
                {
                    Some("text")
                }
                _ => None,
            }
        }
        if matches!(
            kind,
            "response.output_item.added" | "response.output_item.done"
        ) {
            return value.get("item").and_then(item_kind);
        }
        if matches!(kind, "response.completed" | "response.incomplete") {
            return value
                .get("response")
                .and_then(|response| response.get("output"))
                .and_then(Value::as_array)
                .and_then(|items| items.iter().find_map(item_kind));
        }
        return None;
    }
    value
        .get("choices")
        .and_then(Value::as_array)?
        .iter()
        .find_map(|choice| {
            let delta = choice.get("delta")?;
            if nonempty(delta.get("content")) || nonempty(delta.get("refusal")) {
                Some("text")
            } else if nonempty(delta.get("reasoning")) || nonempty(delta.get("reasoning_content")) {
                Some("reasoning")
            } else if delta
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|calls| {
                    calls.iter().any(|call| {
                        nonempty(
                            call.get("function")
                                .and_then(|function| function.get("arguments")),
                        )
                    })
                })
            {
                Some("tool_arguments")
            } else {
                None
            }
        })
}
pub(crate) fn headers(context: &Context, elapsed: u64) {
    let request = context.lock().unwrap_or_else(|error| error.into_inner());
    telemetry(&request, "headers", format!("{elapsed} ms to headers"));
    if request.endpoint != "other"
        && let Some(runtime) = &request.runtime
    {
        runtime
            .audit_metrics
            .update(&request.route, &request.class, request.endpoint, |group| {
                group.headers.observe(elapsed)
            });
    }
}
pub(crate) fn terminal(context: &Context, status: u16, message: &'static str) {
    let request = context.lock().unwrap_or_else(|error| error.into_inner());
    let cancelled = matches!(
        message,
        "request body cancelled" | "request handler cancelled"
    );
    let failed = message == "request stream failed" || status >= 500;
    let outcome = if cancelled {
        "cancelled"
    } else if status == 429 || (status == 503 && request.attempts == 0) {
        "overload"
    } else if failed && request.attempts > 1 {
        "failed_after_retry"
    } else if failed {
        "failed"
    } else if status >= 400 {
        "rejected"
    } else if request.passthrough {
        "passthrough_complete"
    } else if request.attempts > 1 {
        "recovered_after_retry"
    } else {
        "success_first_attempt"
    };
    let elapsed = request.started.elapsed().as_millis() as u64;
    if request.endpoint != "other"
        && let Some(runtime) = &request.runtime
    {
        if let Some(selected) = &request.selected
            && let Some(route_status) = selected.status_at_attempt
        {
            let mut receipts = runtime.route_receipts.lock().unwrap();
            receipts[selected.idx] = Some(RouteReceipt {
                observed: Instant::now(),
                request_id: request.request_id.clone(),
                endpoint: request.endpoint,
                requested_alias: request.requested_alias.clone(),
                selected_alias: selected.alias.clone(),
                selection_reason: selected.reason,
                policy_reason: request.policy_reason,
                fallback_reason: selected.fallback_reason,
                prior_attempt: selected.prior_attempt,
                route_status,
                outcome,
                backend_outcome: request.backend,
                model_confirmed: request.reported_model && request.backend == "complete",
                elapsed_ms: elapsed,
                first_output_ms: request.first_output,
                attempts: request.attempts,
                usage: request.usage,
            });
        }
        runtime
            .audit_metrics
            .update(&request.route, &request.class, request.endpoint, |group| {
                group.duration.observe(elapsed);
                group.outcomes[OUTCOMES.iter().position(|name| *name == outcome).unwrap()] += 1;
                if let Some(first) = request.first_output {
                    group.first_output.observe(first);
                }
                group.backend_complete += u64::from(request.backend == "complete");
                group.backend_failed += u64::from(request.backend == "failed");
                group.backend_incomplete += u64::from(request.backend == "incomplete");
                group.backend_unknown += u64::from(request.backend == "unavailable");
                group.delivery_complete +=
                    u64::from(message == "request body completed" && status < 400);
                for (idx, tokens) in [
                    request.usage.input,
                    request.usage.output,
                    request.usage.total,
                ]
                .into_iter()
                .enumerate()
                {
                    if let Some(tokens) = tokens {
                        group.usage_samples[idx] += 1;
                        group.usage_tokens[idx] = group.usage_tokens[idx].saturating_add(tokens);
                    }
                }
            });
    }
    telemetry(&request, "terminal", outcome);
    tracing::info!(message,status,elapsed_ms=elapsed,outcome,attempts=request.attempts,failed_attempts=request.failed_attempts,last_attempt_outcome=request.last_attempt_outcome,last_attempt_status=request.last_attempt_status,retries=request.attempts.saturating_sub(1),route=%request.route,class=%request.class,build_source_sha256=audit_identity::BUILD,policy_sha256=request.runtime.as_ref().map(|runtime|runtime.policy_digest.as_str()),policy_generation=request.runtime.as_ref().map(|runtime|runtime.policy_generation),first_output_ms=request.first_output,input_tokens=request.usage.input,output_tokens=request.usage.output,total_tokens=request.usage.total,backend_outcome=request.backend);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn realtime_route_selection_tracks_primary_and_fallback_through_completion() {
        use std::{fs, os::unix::fs::PermissionsExt as _};

        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("client.key");
        fs::write(&key, b"synthetic-audit-fixture-key-12345").unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        let path = dir.path().join("policy.yaml");
        fs::write(
            &path,
            format!(
                r#"
bind: 127.0.0.1
port: 4012
listener_mode: loopback
credentials:
  - {{name: fixture, key_file: {}, aliases: [fixture-model], class: test, operator: true}}
routes:
  - {{name: primary, kind: local, base_url: 'http://127.0.0.1:18104/v1', model: fixture-model, safe_concurrency: 1, context_limit: 4096, adapter_version: mock-v1, capabilities: [text], enabled: true}}
  - {{name: fallback, kind: local, base_url: 'http://127.0.0.1:18105/v1', model: fixture-model, safe_concurrency: 1, context_limit: 4096, adapter_version: mock-v1, capabilities: [text], enabled: true}}
aliases:
  fixture-model: {{context_limit: 4096, capabilities: [text], routes: [{{route: primary, priority: 10}}, {{route: fallback, priority: 20}}]}}
"#,
                key.display()
            ),
        )
        .unwrap();
        let runtime = crate::make_runtime(crate::config::load(&path).unwrap(), None).unwrap();
        let request_id = "realtime-primary-fallback-fixture";
        let context = context(Instant::now(), "chat", Some(request_id.into()));
        CURRENT
            .scope(context.clone(), async {
                bind(&runtime);
                requested_alias("fixture-model");
                for (idx, reason, result, status) in [
                    (0, "priority_tie", "invalid_body", 200),
                    (1, "only_eligible", "validated", 200),
                ] {
                    let selected = crate::routing::SelectedRoute {
                        idx,
                        permit: runtime.semaphores[idx].clone().try_acquire_owned().unwrap(),
                        reason,
                        fallback_reason: (idx != 0).then_some("invalid_body"),
                    };
                    route_selection("fixture-model", &selected);
                    Attempt::new(&runtime, idx).finish(result, Some(status));
                }
                observe(&json!({"model": "fixture-model"}), Some("text"));
                backend("complete");
                headers(&context, 1);
                terminal(&context, 200, "request body completed");
            })
            .await;

        let snapshot = crate::realtime_telemetry::snapshot(500);
        let events: Vec<_> = snapshot["events"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .filter(|event| event["request_id"] == request_id)
            .map(|event| {
                assert_eq!(event["alias"], "fixture-model");
                assert_eq!(event["endpoint"], "chat");
                (
                    event["stage"].as_str().unwrap(),
                    event["route"].as_str().unwrap(),
                    event["detail"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            events,
            [
                ("route_selected", "primary", "priority_tie"),
                ("attempt_started", "primary", "attempt 1"),
                ("attempt_finished", "primary", "invalid_body"),
                ("route_selected", "fallback", "only_eligible"),
                ("attempt_started", "fallback", "attempt 2"),
                ("attempt_finished", "fallback", "validated"),
                ("first_output", "fallback", "text"),
                ("headers", "fallback", "1 ms to headers"),
                ("terminal", "fallback", "recovered_after_retry"),
            ]
        );
    }

    #[test]
    fn metrics_are_bounded_and_histogram_buckets_are_cumulative() {
        let metrics = Metrics::default();
        metrics.update("route", "bad\nclass", "chat", |group| {
            for elapsed in [0, 5, 6, 900001] {
                group.duration.observe(elapsed);
            }
        });
        let output = metrics.render();
        let labels = "route=\"route\",class=\"unknown\",endpoint=\"chat\"";
        assert!(output.contains(&format!(
            "duration_milliseconds_bucket{{{labels},le=\"5\"}} 2"
        )));
        assert!(output.contains(&format!(
            "duration_milliseconds_bucket{{{labels},le=\"10\"}} 3"
        )));
        assert!(output.contains(&format!(
            "duration_milliseconds_bucket{{{labels},le=\"+Inf\"}} 4"
        )));
        assert!(output.contains(&format!("duration_milliseconds_sum{{{labels}}} 900012")));
        assert!(output.contains(&format!("duration_milliseconds_count{{{labels}}} 4")));
        assert!(output.contains(&format!("first_output_milliseconds_count{{{labels}}} 0")));
        for idx in 0..MAX_GROUPS {
            metrics.update(&format!("route-{idx}"), "class", "chat", |_| {});
        }
        assert_eq!(metrics.snapshot()["groups"], MAX_GROUPS);
        assert_eq!(metrics.snapshot()["observations_dropped"], 1);
        for invalid in ["", "\n", "quoted\"", "ユニコード", &"x".repeat(65)] {
            assert_eq!(label(invalid), "unknown");
        }
    }
}

#[cfg(test)]
mod loop_detection_tests {
    use super::*;

    /// A passage unique to one test, so parallel tests never share shingles.
    fn passage(salt: &str) -> String {
        (0..200)
            .map(|i| format!("{salt}w{i}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    async fn answer(id: &str, prompt: Option<&str>, text: &str) {
        let context = context(Instant::now(), "chat", Some(id.into()));
        CURRENT
            .scope(context, async {
                if let Some(prompt) = prompt {
                    input_fingerprint(&json!({"messages":[{"role":"user","content":prompt}]}));
                }
                // Stream the passage in several chunks, as an upstream would.
                for chunk in text.split(' ').collect::<Vec<_>>().chunks(25) {
                    observe(&json!({"choices":[{"delta":{"content": format!("{} ", chunk.join(" "))}}]}), None);
                }
            })
            .await;
    }

    fn flagged(id: &str) -> bool {
        crate::realtime_telemetry::snapshot(500)["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["request_id"] == id && event["stage"] == "agent_loop_detected")
    }

    #[tokio::test]
    async fn the_same_passage_for_three_different_prompts_is_a_loop() {
        let text = passage("distinct");
        answer("loop-distinct-1", Some("prompt one"), &text).await;
        answer("loop-distinct-2", Some("prompt two"), &text).await;
        assert!(!flagged("loop-distinct-1") && !flagged("loop-distinct-2"));
        answer("loop-distinct-3", Some("prompt three"), &text).await;
        assert!(flagged("loop-distinct-3"));
    }

    #[tokio::test]
    async fn replaying_one_prompt_is_not_a_loop() {
        let text = passage("replay");
        for n in 0..5 {
            answer(&format!("loop-replay-{n}"), Some("the same prompt"), &text).await;
            assert!(!flagged(&format!("loop-replay-{n}")));
        }
    }

    #[tokio::test]
    async fn requests_without_a_prompt_fingerprint_are_never_flagged() {
        let text = passage("anonymous");
        for n in 0..4 {
            answer(&format!("loop-anonymous-{n}"), None, &text).await;
            assert!(!flagged(&format!("loop-anonymous-{n}")));
        }
    }

    #[tokio::test]
    async fn a_short_shared_opening_is_not_a_loop() {
        let opening = "Sure, here is what I found about that topic for you today";
        for n in 0..4 {
            let text = format!("{opening} {}", passage(&format!("tail{n}")));
            answer(
                &format!("loop-opening-{n}"),
                Some(&format!("prompt {n}")),
                &text,
            )
            .await;
            assert!(!flagged(&format!("loop-opening-{n}")));
        }
    }
}
