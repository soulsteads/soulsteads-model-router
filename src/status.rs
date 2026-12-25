use super::*;
use sha2::{Digest, Sha256};

const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const QUALIFICATION_REUSE_TARGET: Duration = Duration::from_secs(600);
pub(super) const QUALIFICATION_MAX_AGE: Duration = Duration::from_secs(900);

pub(super) fn can_reuse_qualification(age: Duration, refresh_every: Duration) -> bool {
    // If we skip renewal now, the next refresh needs time for discovery, readiness
    // and serving before the current qualification expires.
    age < QUALIFICATION_REUSE_TARGET
        && age + refresh_every + HEALTH_PROBE_TIMEOUT * 3 < QUALIFICATION_MAX_AGE
}

pub(super) fn record_probe(
    runtime: &Runtime,
    idx: usize,
    stage: &'static str,
    outcome: &'static str,
    http_status: Option<u16>,
    started: Instant,
) {
    if outcome == "skipped_busy" {
        let diagnostic = ProbeDiagnostic {
            stage,
            outcome,
            http_status,
            latency_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            at: Instant::now(),
        };
        runtime.observations.lock().unwrap()[idx].last_probe = Some(diagnostic);
        return;
    }
    let diagnostic = ProbeDiagnostic {
        stage,
        outcome,
        http_status,
        latency_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        at: Instant::now(),
    };
    let mut observations = runtime.observations.lock().unwrap();
    observations[idx].last_probe = Some(diagnostic);
    if outcome != "success" {
        observations[idx].last_failed_probe = Some(diagnostic);
        drop(observations);
        warn!(route=%runtime.policy.routes[idx].config.name, stage, outcome, ?http_status,
            latency_ms=diagnostic.latency_ms, "route probe failed");
    }
}

pub(super) fn mark_failure(runtime: &Runtime, idx: usize) {
    let mut observations = runtime.observations.lock().unwrap();
    let obs = &mut observations[idx];
    obs.invalidation_epoch = obs.invalidation_epoch.wrapping_add(1);
    let prior = obs.status;
    obs.failures = obs.failures.saturating_add(1);
    obs.served = None;
    if obs.qualified.is_some() {
        obs.last_successful_qualification = obs.qualified;
    }
    obs.qualified = None;
    let seconds = 2u64.saturating_pow(obs.failures.min(6)).min(60);
    obs.cooldown_until = Some(Instant::now() + Duration::from_secs(seconds));
    obs.status = RouteStatus::CoolingDown;
    drop(observations);
    runtime.route_failure_events[idx].fetch_add(1, Ordering::Relaxed);
    if prior != RouteStatus::CoolingDown {
        warn!(route=%runtime.policy.routes[idx].config.name,from=prior.name(),to="cooling_down",cooldown_seconds=seconds,"route health changed");
    }
}
pub(super) fn mark_success(runtime: &Runtime, idx: usize) {
    let mut observations = runtime.observations.lock().unwrap();
    let obs = &mut observations[idx];
    let prior = obs.status;
    obs.failures = 0;
    obs.cooldown_until = None;
    obs.served = Some(Instant::now());
    let qualified = obs
        .qualified
        .is_some_and(|at| at.elapsed() <= QUALIFICATION_MAX_AGE);
    obs.status = if qualified || runtime.policy.routes[idx].config.kind == RouteKind::Systemone {
        RouteStatus::Serving
    } else {
        RouteStatus::Ready
    };
    let next = obs.status;
    drop(observations);
    if prior != next {
        info!(route=%runtime.policy.routes[idx].config.name,from=prior.name(),to=next.name(),reason="successful_serving_evidence","route health changed");
    }
}

#[derive(PartialEq, Eq)]
enum RefreshOutcome {
    Finished,
    Busy,
    TimedOut,
}

pub(super) async fn refresh_one(runtime: Arc<Runtime>, idx: usize) -> bool {
    let mut outcome = refresh_once(runtime.clone(), idx).await;
    if outcome == RefreshOutcome::TimedOut {
        tokio::time::sleep(Duration::from_secs(2)).await;
        outcome = refresh_once(runtime, idx).await;
    }
    outcome == RefreshOutcome::Busy
}

async fn refresh_once(runtime: Arc<Runtime>, idx: usize) -> RefreshOutcome {
    let route = &runtime.policy.routes[idx].config;
    if !route.enabled || route.kind == RouteKind::Systemone {
        return RefreshOutcome::Finished;
    }
    {
        let observations = runtime.observations.lock().unwrap();
        if observations[idx]
            .cooldown_until
            .is_some_and(|until| Instant::now() < until)
        {
            return RefreshOutcome::Finished;
        }
    }
    let base = &route.base_url;
    let mut models_request = runtime.probes.get(format!("{base}/models"));
    if let Some(key) = &runtime.policy.routes[idx].key {
        models_request = models_request.bearer_auth(String::from_utf8_lossy(key).as_ref());
    }
    let started = Instant::now();
    let (models, outcome, http_status) = match models_request.send().await {
        Ok(r) => {
            let code = r.status().as_u16();
            if !r.status().is_success() {
                (None, "http_error", Some(code))
            } else {
                match r.json::<Value>().await {
                    Ok(body) => (Some(body), "success", Some(code)),
                    Err(_) => (None, "invalid_response", Some(code)),
                }
            }
        }
        Err(e) => (
            None,
            if e.is_timeout() {
                "timeout"
            } else {
                "transport_error"
            },
            None,
        ),
    };
    let catalog_valid = models
        .as_ref()
        .and_then(|v| v.get("data"))
        .and_then(Value::as_array)
        .is_some();
    let present = models
        .as_ref()
        .and_then(|v| v.get("data"))
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items
                .iter()
                .any(|m| m.get("id").and_then(Value::as_str) == Some(route.model.as_str()))
        });
    let prior_status = {
        let mut observations = runtime.observations.lock().unwrap();
        let obs = &mut observations[idx];
        let prior = obs.status;
        obs.checked = Some(Instant::now());
        obs.model_present = present;
        if !present {
            obs.served = None;
            obs.qualified = None;
            obs.invalidation_epoch = obs.invalidation_epoch.wrapping_add(1);
        }
        prior
    };
    if !present {
        record_probe(
            &runtime,
            idx,
            "discovery",
            if catalog_valid {
                "expected_model_missing"
            } else if models.is_some() {
                "invalid_response"
            } else {
                outcome
            },
            http_status,
            started,
        );
        set_status(
            &runtime,
            idx,
            if models.is_none() {
                RouteStatus::Unreachable
            } else {
                RouteStatus::Stale
            },
            if models.is_none() {
                "discovery_failed"
            } else {
                "expected_model_missing"
            },
        );
        return RefreshOutcome::Finished;
    }
    record_probe(&runtime, idx, "discovery", "success", http_status, started);
    if prior_status != RouteStatus::Serving {
        set_status(
            &runtime,
            idx,
            RouteStatus::Advertised,
            "expected_model_present",
        )
    }
    if route.kind == RouteKind::Cloud {
        // Authenticated /v1/models above is the readiness check; OpenAI has no /health.
        record_probe(
            &runtime,
            idx,
            "readiness",
            "success",
            http_status,
            Instant::now(),
        );
    } else {
        let health_url = format!("{}{}", base.trim_end_matches("/v1"), route.health_path);
        let started = Instant::now();
        let (healthy, outcome, http_status) = match runtime.probes.get(health_url).send().await {
            Ok(r) => (
                r.status().is_success(),
                if r.status().is_success() {
                    "success"
                } else {
                    "http_error"
                },
                Some(r.status().as_u16()),
            ),
            Err(e) => (
                false,
                if e.is_timeout() {
                    "timeout"
                } else {
                    "transport_error"
                },
                None,
            ),
        };
        record_probe(&runtime, idx, "readiness", outcome, http_status, started);
        if !healthy {
            let mut observations = runtime.observations.lock().unwrap();
            observations[idx].served = None;
            observations[idx].qualified = None;
            observations[idx].invalidation_epoch =
                observations[idx].invalidation_epoch.wrapping_add(1);
            drop(observations);
            set_status(&runtime, idx, RouteStatus::Reachable, "readiness_failed");
            return RefreshOutcome::Finished;
        }
    }
    let recent = {
        let observations = runtime.observations.lock().unwrap();
        let refresh_every = Duration::from_secs(runtime.policy.config.refresh_seconds);
        observations[idx]
            .qualified
            .is_some_and(|t| can_reuse_qualification(t.elapsed(), refresh_every))
            && observations[idx]
                .served
                .is_some_and(|t| t.elapsed() < QUALIFICATION_REUSE_TARGET)
    };
    if recent {
        set_status(
            &runtime,
            idx,
            RouteStatus::Serving,
            "recent_serving_evidence",
        );
        return RefreshOutcome::Finished;
    }
    if prior_status != RouteStatus::Serving {
        set_status(&runtime, idx, RouteStatus::Ready, "readiness_passed")
    }
    let Ok(_qualification_guard) = runtime.qualification_locks[idx].clone().try_lock_owned() else {
        record_probe(
            &runtime,
            idx,
            "serving",
            "skipped_busy",
            None,
            Instant::now(),
        );
        return RefreshOutcome::Busy;
    };
    let epoch = runtime.observations.lock().unwrap()[idx].invalidation_epoch;
    if route.kind == RouteKind::Cloud {
        // The authenticated model listing above proves the credential and the
        // model. A completion probe would be billed on every refresh, even when
        // nothing routes here, so cloud routes are never sent one.
        let mut observations = runtime.observations.lock().unwrap();
        if observations[idx].invalidation_epoch == epoch {
            let now = Instant::now();
            observations[idx].last_probe = Some(ProbeDiagnostic {
                stage: "serving",
                outcome: "success",
                http_status,
                latency_ms: 0,
                at: now,
            });
            observations[idx].qualified = Some(now);
            observations[idx].last_successful_qualification = Some(now);
            observations[idx].served = Some(now);
            observations[idx].failures = 0;
            observations[idx].cooldown_until = None;
            observations[idx].status = RouteStatus::Serving;
        }
        return RefreshOutcome::Finished;
    }
    // A bounded fixed text fixture qualifies serving. It is never counted as client traffic.
    let (path, mut fixture) = if route.kind == RouteKind::Embedding {
        ("embeddings", json!({"model":route.model,"input":"ping"}))
    } else {
        (
            "chat/completions",
            json!({"model":route.model,"messages":[{"role":"user","content":"ping"}],"max_tokens":1,"stream":false}),
        )
    };
    let tokenizer = runtime
        .policy
        .config
        .aliases
        .iter()
        .find_map(|(name, alias)| {
            if alias.routes.iter().any(|entry| entry.route == route.name) {
                runtime.policy.tokenizers.get(name)
            } else {
                None
            }
        });
    if route.disable_thinking || tokenizer.is_some() {
        fixture["chat_template_kwargs"] = json!({"enable_thinking":false});
    }
    let expected_prompt = tokenizer
        .and_then(|t| {
            tokenized_prompt(
                fixture["messages"].as_array()?,
                fixture.get("chat_template_kwargs"),
                t,
                false,
            )
        })
        .map(|n| n - 32);
    let Ok(_probe_permit) = runtime.semaphores[idx].clone().try_acquire_owned() else {
        record_probe(
            &runtime,
            idx,
            "serving",
            "skipped_busy",
            None,
            Instant::now(),
        );
        return RefreshOutcome::Busy;
    };
    let mut probe = runtime.probes.post(format!("{base}/{path}")).json(&fixture);
    if let Some(key) = &runtime.policy.routes[idx].key {
        probe = probe.bearer_auth(String::from_utf8_lossy(key).as_ref());
    }
    let started = Instant::now();
    let (payload, outcome, http_status) = match probe.send().await {
        Ok(response) => {
            let code = response.status().as_u16();
            if !response.status().is_success() {
                (None, "http_error", Some(code))
            } else {
                match response.json::<Value>().await {
                    Ok(body) => (Some(body), "success", Some(code)),
                    Err(e) => (
                        None,
                        if e.is_timeout() {
                            "timeout"
                        } else {
                            "invalid_response"
                        },
                        Some(code),
                    ),
                }
            }
        }
        Err(e) => (
            None,
            if e.is_timeout() {
                "timeout"
            } else {
                "transport_error"
            },
            None,
        ),
    };
    let valid = payload.as_ref().is_some_and(|body| {
        let identity = body
            .get("model")
            .and_then(Value::as_str)
            .is_some_and(|model| {
                model == route.model
                    || (route.kind == RouteKind::Cloud
                        && model
                            .strip_prefix(route.model.as_str())
                            .is_some_and(|suffix| suffix.starts_with('-')))
            });
        if route.kind == RouteKind::Embedding {
            identity
                && body
                    .get("data")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty())
        } else {
            identity
                && body
                    .get("choices")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty())
                && expected_prompt.is_none_or(|n| {
                    body.get("usage")
                        .and_then(|u| u.get("prompt_tokens"))
                        .and_then(Value::as_u64)
                        == Some(n)
                })
        }
    });
    if valid {
        // Check the epoch and publish qualification in the same critical section.
        let mut observations = runtime.observations.lock().unwrap();
        if observations[idx].invalidation_epoch != epoch {
            return RefreshOutcome::Finished;
        }
        let now = Instant::now();
        observations[idx].last_probe = Some(ProbeDiagnostic {
            stage: "serving",
            outcome: "success",
            http_status,
            latency_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            at: now,
        });
        observations[idx].qualified = Some(now);
        observations[idx].last_successful_qualification = Some(now);
        observations[idx].served = Some(now);
        observations[idx].failures = 0;
        observations[idx].cooldown_until = None;
        observations[idx].status = RouteStatus::Serving;
    } else {
        record_probe(
            &runtime,
            idx,
            "serving",
            if payload.is_some() {
                "invalid_response"
            } else {
                outcome
            },
            http_status,
            started,
        );
        let mut observations = runtime.observations.lock().unwrap();
        observations[idx].invalidation_epoch = observations[idx].invalidation_epoch.wrapping_add(1);
        observations[idx].served = None;
        observations[idx].qualified = None;
        drop(observations);
        set_status(&runtime, idx, RouteStatus::Stale, "serving_probe_failed");
        warn!(route=%route.name,"serving qualification failed");
        if outcome == "timeout" {
            return RefreshOutcome::TimedOut;
        }
    }
    RefreshOutcome::Finished
}

pub(super) async fn refresh_loop(app: Arc<AppState>) {
    // Reloads retain the route count, order and physical capacity mapping.
    let jobs = (0..app.current().policy.routes.len()).map(|idx| refresh_route(&app, idx));
    futures_util::future::join_all(jobs).await;
}

async fn refresh_route(app: &AppState, idx: usize) {
    // The remote decision protocol supports on-demand requests. A configured
    // destination does not authorize periodic traffic or synthetic inference.
    if app.current().policy.routes[idx].config.kind == RouteKind::Systemone {
        return;
    }
    loop {
        let runtime = app.current();
        tokio::join!(
            refresh_route_health(app, runtime.clone(), idx),
            crate::backend_telemetry::refresh(runtime, idx)
        );
    }
}

async fn refresh_route_health(app: &AppState, runtime: Arc<Runtime>, idx: usize) {
    let busy = refresh_one(runtime.clone(), idx).await;
    let next_refresh =
        tokio::time::Instant::now() + Duration::from_secs(runtime.policy.config.refresh_seconds);
    if busy {
        // Wait without reserving a client slot. Keep the check pending if a
        // client or a shared probe takes the slot during discovery or readiness.
        while tokio::time::Instant::now() < next_refresh {
            let cooled_down = runtime.observations.lock().unwrap()[idx]
                .cooldown_until
                .is_none_or(|until| Instant::now() >= until);
            let can_retry = cooled_down
                && runtime.semaphores[idx].available_permits() > 0
                && runtime.qualification_locks[idx].try_lock().is_ok();
            if can_retry && refresh_once(app.current(), idx).await != RefreshOutcome::Busy {
                break;
            }
            let check_again = tokio::time::Instant::now() + Duration::from_secs(1);
            tokio::time::sleep_until(check_again.min(next_refresh)).await;
        }
    }
    tokio::time::sleep_until(next_refresh).await;
}

pub(super) async fn health(State(runtime): State<Arc<Runtime>>, headers: HeaderMap) -> Response {
    let credential = match authorize(&runtime, &headers).await {
        Ok(x) => x,
        Err(e) => return e,
    };
    if !credential.operator {
        return json_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Operator credential required",
        );
    }
    let observations = runtime.observations.lock().unwrap();
    let (attempts, recent) = traffic_counts(&runtime);
    let total: u64 = attempts.iter().sum();
    let recent_total: u64 = recent.iter().sum();
    let routes: HashMap<_,_>=runtime.policy.routes.iter().enumerate().map(|(idx,r)|(&r.config.name,json!({
        "state":effective_route_status(&runtime,idx,&observations).name(),
        "model_present": (r.config.kind != RouteKind::Systemone).then_some(observations[idx].model_present),
        "active":r.config.safe_concurrency-runtime.semaphores[idx].available_permits(),"limit":r.config.safe_concurrency,
        "last_checked_age_seconds":observations[idx].checked.map(|t|t.elapsed().as_secs()),
        "last_served_age_seconds":observations[idx].served.map(|t|t.elapsed().as_secs()),
        "last_qualified_age_seconds":observations[idx].qualified.map(|t|t.elapsed().as_secs()),
        "attempts_total":attempts[idx],"completed_total":runtime.route_completions[idx].load(Ordering::Relaxed),
        "traffic_percent_total":percent(attempts[idx],total),"traffic_percent_5m":percent(recent[idx],recent_total)
    }))).collect();
    let mut response = Response::new(Body::from(json!({"routes":routes}).to_string()));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}
pub(super) async fn status(State(runtime): State<Arc<Runtime>>, headers: HeaderMap) -> Response {
    let credential = match authorize(&runtime, &headers).await {
        Ok(value) => value,
        Err(error) => return error,
    };
    if !credential.operator {
        return json_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Operator credential required",
        );
    }
    let payload = http_status_payload(&runtime);
    let mut response = Response::new(Body::from(payload.to_string()));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

pub(super) fn http_status_payload(runtime: &Runtime) -> Value {
    // Keep receipts off the policy-control socket: its CLI reader is size-bounded.
    let mut payload = status_payload(runtime);
    let receipts = runtime.route_receipts.lock().unwrap();
    for (route, receipt) in runtime.policy.routes.iter().zip(receipts.iter()) {
        payload["routes"][&route.config.name]["recent_request"] = receipt
            .as_ref()
            .and_then(|receipt| receipt.snapshot(&route.config))
            .unwrap_or(Value::Null);
    }
    payload
}

pub(super) fn status_payload(runtime: &Runtime) -> Value {
    let observations = runtime.observations.lock().unwrap();
    let telemetry = runtime.backend_telemetry.lock().unwrap();
    let (attempts, recent) = traffic_counts(runtime);
    let total: u64 = attempts.iter().sum();
    let recent_total: u64 = recent.iter().sum();
    let routes: HashMap<_, _> = runtime.policy.routes.iter().enumerate().map(|(idx, route)| {
        let cfg = &route.config;
        (cfg.name.clone(), json!({
            "base_url": cfg.base_url, "model": cfg.model, "enabled": cfg.enabled,
            "physical_route": cfg.physical_route,
            "server_metrics": telemetry[physical_route_index(&runtime.policy, idx).unwrap_or(idx)].view_at(Instant::now(), Duration::from_secs(runtime.policy.config.refresh_seconds.saturating_mul(3))),
            "state": effective_route_status(runtime, idx, &observations).name(),
            "model_present": (cfg.kind != RouteKind::Systemone).then_some(observations[idx].model_present),
            "last_checked_age_seconds": observations[idx].checked.map(|at| at.elapsed().as_secs()),
            "last_qualified_age_seconds": observations[idx].qualified.map(|at| at.elapsed().as_secs()),
            "last_successful_qualification_age_seconds": observations[idx].last_successful_qualification.map(|at| at.elapsed().as_secs()),
            "last_probe": observations[idx].last_probe.map(|probe| json!({
                "stage": probe.stage, "outcome": probe.outcome,
                "http_status": probe.http_status,
                "latency_ms": probe.latency_ms,
                "age_seconds": probe.at.elapsed().as_secs(),
            })),
            "last_failed_probe": observations[idx].last_failed_probe.map(|probe| json!({
                "stage": probe.stage, "outcome": probe.outcome,
                "http_status": probe.http_status,
                "latency_ms": probe.latency_ms,
                "age_seconds": probe.at.elapsed().as_secs(),
            })),
            "active": cfg.safe_concurrency - runtime.semaphores[idx].available_permits(),
            "quarantined": runtime.local_capacity_quarantine.count(
                physical_route_index(&runtime.policy, idx).unwrap_or(idx)
            ),
            "limit": cfg.safe_concurrency, "lanes": cfg.safe_concurrency, "free_lanes": runtime.semaphores[idx].available_permits(), "attempts_total": attempts[idx],
            "attempts_5m": recent[idx],
            "traffic_percent_total": percent(attempts[idx], total),
            "traffic_percent_5m": percent(recent[idx], recent_total),
        }))
    }).collect();
    drop(observations);
    let auth = runtime.auth.read().unwrap().clone();
    let active_credentials: Vec<&config::Credential> = auth
        .credentials
        .values()
        .filter(|c| {
            auth.snapshot
                .as_ref()
                .is_none_or(|snapshot| snapshot.values().any(|key| key.policy.id == c.name))
        })
        .map(|c| &c.config)
        .collect();
    let credentials: HashMap<_, _> = active_credentials
        .iter()
        .map(|c| {
            let aliases: HashMap<_, _> = c
                .aliases
                .iter()
                .filter_map(|name| {
                    let alias = runtime.policy.config.aliases.get(name)?;
                    if alias.endpoint == Endpoint::Systemone
                        && !crate::systemone::route_allowed(c, alias)
                    {
                        return None;
                    }
                    let entries: Vec<_> = alias
                        .routes
                        .iter()
                        .filter(|entry| entry.enabled)
                        .filter(|entry| {
                            c.allowed_routes.is_empty() || c.allowed_routes.contains(&entry.route)
                        })
                        .filter_map(|entry| {
                            let route = runtime
                                .policy
                                .routes
                                .iter()
                                .find(|r| r.config.name == entry.route && r.config.enabled)?;
                            Some(
                                json!({"route": entry.route, "endpoint": route.config.base_url,
                        "priority": entry.priority, "fallback_only": entry.fallback_only}),
                            )
                        })
                        .collect();
                    Some((name.clone(), entries))
                })
                .collect();
            (
                c.name.clone(),
                json!({"class": c.class, "agent_affinity": c.agent_affinity,
            "operator": c.operator, "aliases": aliases}),
            )
        })
        .collect();
    let now = Instant::now();
    let lease_ttl = runtime.policy.config.affinity_lease_seconds;
    let mut leases: Vec<_> = runtime.selection.lock().unwrap().leases.values()
        .filter(|lease| now.duration_since(lease.last_seen).as_secs_f64() < lease_ttl as f64)
        .filter_map(|lease| runtime.policy.routes.get(lease.route_idx).map(|route| json!({
            "route": route.config.name,
            "age_seconds": now.duration_since(lease.created_at).as_secs(),
            "idle_seconds": now.duration_since(lease.last_seen).as_secs(),
            "remaining_seconds": lease_ttl.saturating_sub(now.duration_since(lease.last_seen).as_secs()),
        }))).collect();
    leases.sort_by(|a, b| {
        a["route"]
            .as_str()
            .cmp(&b["route"].as_str())
            .then_with(|| a["age_seconds"].as_u64().cmp(&b["age_seconds"].as_u64()))
    });
    // Report the static policy catalog separately from client grants.
    let alias_catalog: serde_json::Map<String, Value> = runtime.policy.config.aliases.iter()
        .map(|(name, alias)| {
            let endpoint = alias.endpoint.as_str();
            let routes: Vec<_> = alias.routes.iter().map(|route| json!({
                "name": route.route, "priority": route.priority,
                "fallback_only": route.fallback_only, "enabled": route.enabled,
            })).collect();
            (name.clone(), json!({"endpoint": endpoint, "context_limit": alias.context_limit, "routes": routes}))
        }).collect();
    json!({"routes": routes, "alias_catalog": alias_catalog, "credentials": credentials, "leases": leases, "audit":crate::audit_identity::status(runtime),
        "routing_policies": routing_policies_payload(&runtime.policy.config, &active_credentials),
        "lease_ttl_seconds": lease_ttl, "traffic_window_seconds": 300,
        "requests_total": runtime.requests.load(Ordering::Relaxed),
        "rejects_total": runtime.rejects.load(Ordering::Relaxed),
        "upstream_errors_total": runtime.upstream_errors.load(Ordering::Relaxed), "realtime_telemetry": crate::realtime_telemetry::snapshot(100),})
}

// Display allowlist: the audit identity projection includes private matcher literals.
pub(super) fn routing_status_projection(policy: &config::RoutingPolicy) -> Value {
    let rules: Vec<_> = policy
        .rules
        .iter()
        .map(|rule| {
            let predicate = &rule.predicate;
            let user_text = predicate.user_text.as_ref().map(|text| {
                json!({
                    "keyword_count": text.keywords.len(),
                    "has_regex": text.regex.is_some(),
                    "case_sensitive": text.case_sensitive,
                })
            });
            let endpoints: Vec<_> = predicate
                .endpoints
                .iter()
                .map(|endpoint| match endpoint {
                    config::RoutingEndpoint::Chat => "chat",
                    config::RoutingEndpoint::Responses => "responses",
                })
                .collect();
            json!({"id": rule.id, "target": rule.target, "when": {
                "user_text": user_text, "credential_classes": predicate.credential_classes,
                "endpoints": endpoints, "stream": predicate.stream, "tools": predicate.tools,
                "image": predicate.image, "min_input_bytes": predicate.min_input_bytes,
                "max_input_bytes": predicate.max_input_bytes,
            }})
        })
        .collect();
    json!({
        "mode": policy.mode, "version": policy.version, "rules": rules,
        "decision_model": policy.decision_model, "decision_targets": policy.decision_targets,
        "decision_timeout_seconds": policy.decision_timeout_seconds,
        "decision_prompt_sha256": format!("{:x}", Sha256::digest(policy.decision_prompt.as_bytes())),
        "default_target": policy.default_target,
    })
}

// Configured target routes and live alias grants are separate facts, not an
// evaluation of credential-specific reachability or dispatch eligibility.
fn routing_policies_payload(config: &config::Config, credentials: &[&config::Credential]) -> Value {
    fn reachable_routes(config: &config::Config, target: &str) -> Vec<String> {
        let mut routes: Vec<String> = config
            .aliases
            .get(target)
            .map(|alias| {
                alias
                    .routes
                    .iter()
                    .filter(|entry| entry.enabled)
                    .filter(|entry| {
                        config
                            .routes
                            .iter()
                            .any(|route| route.name == entry.route && route.enabled)
                    })
                    .map(|entry| entry.route.clone())
                    .collect()
            })
            .unwrap_or_default();
        routes.sort();
        routes.dedup();
        routes
    }
    let targets: Vec<String> = config
        .routing_policies
        .values()
        .flat_map(|policy| {
            policy
                .rules
                .iter()
                .map(|rule| rule.target.clone())
                .chain(policy.decision_model.clone())
                .chain(policy.decision_targets.iter().cloned())
                .chain(policy.default_target.clone())
        })
        .collect();
    let mut targets: Vec<String> = targets.into_iter().collect();
    targets.sort();
    targets.dedup();
    let target_catalog: serde_json::Map<String, Value> = targets
        .iter()
        .map(|target| {
            let kind = crate::routing_plan::kind_of(config, target);
            // Provider targets expand through their own adapters, not the route catalog.
            let entry = if matches!(kind, "codex" | "copilot") {
                json!({"kind": kind, "endpoints": null, "routes": []})
            } else {
                json!({
                    "kind": kind,
                    "endpoints": config.aliases.get(target).map(|_| ["chat"]),
                    "routes": reachable_routes(config, target),
                })
            };
            (target.clone(), entry)
        })
        .collect();
    let granted: HashMap<String, Vec<String>> = credentials
        .iter()
        .map(|credential| {
            let mut aliases: Vec<String> = credential.aliases.clone();
            aliases.sort();
            aliases.dedup();
            (credential.name.clone(), aliases)
        })
        .collect();
    let mut classes: Vec<&String> = credentials
        .iter()
        .map(|credential| &credential.class)
        .collect();
    classes.sort_unstable();
    classes.dedup();
    let policies: serde_json::Map<String, Value> = config
        .routing_policies
        .iter()
        .map(|(name, policy)| {
            (
                name.clone(),
                json!({
                    "projection": routing_status_projection(policy),
                    "policy_sha256": crate::model_routing::policy_hash(config, name),
                    "targets": target_catalog,
                    "credential_grants": granted,
                    "credential_classes": classes,
                }),
            )
        })
        .collect();
    Value::Object(policies)
}

pub(super) async fn metrics(State(runtime): State<Arc<Runtime>>, headers: HeaderMap) -> Response {
    let credential = match authorize(&runtime, &headers).await {
        Ok(x) => x,
        Err(e) => return e,
    };
    if !credential.operator {
        return json_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Operator credential required",
        );
    }
    let affinity_leases = runtime
        .selection
        .lock()
        .unwrap()
        .leases
        .values()
        .filter(|lease| {
            lease.last_seen.elapsed()
                < Duration::from_secs(runtime.policy.config.affinity_lease_seconds)
        })
        .count();
    let observations = runtime.observations.lock().unwrap();
    let (attempts, recent) = traffic_counts(&runtime);
    let total: u64 = attempts.iter().sum();
    let recent_total: u64 = recent.iter().sum();
    let mut lines = format!(
        "soulsteads_router_requests_total {}\nsoulsteads_router_rejects_total {}\nsoulsteads_router_upstream_errors_total {}\nsoulsteads_router_affinity_leases {}\nsoulsteads_router_affinity_hits_total {}\nsoulsteads_router_affinity_rebinds_total {}\nsoulsteads_router_affinity_expired_total {}\n",
        runtime.requests.load(Ordering::Relaxed),
        runtime.rejects.load(Ordering::Relaxed),
        runtime.upstream_errors.load(Ordering::Relaxed),
        affinity_leases,
        runtime.affinity_hits.load(Ordering::Relaxed),
        runtime.affinity_rebinds.load(Ordering::Relaxed),
        runtime.affinity_expired.load(Ordering::Relaxed)
    );
    lines.push_str(&runtime.audit_metrics.render());
    for (idx, route) in runtime.policy.routes.iter().enumerate() {
        let name = &route.config.name;
        let obs = &observations[idx];
        let cap = route.config.safe_concurrency;
        let free = runtime.semaphores[idx].available_permits();
        lines.push_str(&format!("soulsteads_router_route_active{{route=\"{name}\"}} {}\nsoulsteads_router_route_capacity{{route=\"{name}\"}} {cap}\nsoulsteads_router_route_free{{route=\"{name}\"}} {free}\nsoulsteads_router_route_state{{route=\"{name}\",state=\"{}\"}} 1\n",cap-free,effective_route_status(&runtime,idx,&observations).name()));
        if route.config.kind != RouteKind::Systemone {
            lines.push_str(&format!(
                "soulsteads_router_route_model_present{{route=\"{name}\"}} {}\n",
                u8::from(obs.model_present)
            ));
        }
        lines.push_str(&format!("soulsteads_router_route_attempts_total{{route=\"{name}\"}} {}\nsoulsteads_router_route_completions_total{{route=\"{name}\"}} {}\nsoulsteads_router_route_failure_events_total{{route=\"{name}\"}} {}\nsoulsteads_router_route_traffic_percent{{route=\"{name}\",window=\"total\"}} {:.4}\nsoulsteads_router_route_traffic_percent{{route=\"{name}\",window=\"5m\"}} {:.4}\n",attempts[idx],runtime.route_completions[idx].load(Ordering::Relaxed),runtime.route_failure_events[idx].load(Ordering::Relaxed),percent(attempts[idx],total),percent(recent[idx],recent_total)));
        if let Some(at) = obs.checked {
            lines.push_str(&format!(
                "soulsteads_router_route_last_checked_age_seconds{{route=\"{name}\"}} {}\n",
                at.elapsed().as_secs()
            ));
        }
        if let Some(at) = obs.qualified {
            lines.push_str(&format!(
                "soulsteads_router_route_last_qualified_age_seconds{{route=\"{name}\"}} {}\n",
                at.elapsed().as_secs()
            ));
        }
    }
    for ((idx, reason), count) in runtime.route_skips.lock().unwrap().iter() {
        // The backend gauges below are not admission or routing inputs.
        let name = &runtime.policy.routes[*idx].config.name;
        lines.push_str(&format!(
            "soulsteads_router_route_skips_total{{route=\"{name}\",reason=\"{reason}\"}} {count}\n"
        ));
    }
    let telemetry = runtime.backend_telemetry.lock().unwrap();
    for (idx, route) in runtime.policy.routes.iter().enumerate() {
        let name = &route.config.name;
        let m = telemetry[idx].view_at(
            Instant::now(),
            Duration::from_secs(runtime.policy.config.refresh_seconds.saturating_mul(3)),
        );
        lines.push_str(&format!(
            "soulsteads_router_backend_metrics_available{{route=\"{name}\"}} {}\n",
            u8::from(m["status"] == "available")
        ));
        lines.push_str(&format!(
            "soulsteads_router_backend_acceptance_supported{{route=\"{name}\"}} {}\n",
            u8::from(m["acceptance_supported"] == true)
        ));
        for (field, metric) in [
            (
                "generation_tokens_per_second",
                "generation_tokens_per_second",
            ),
            ("prompt_tokens_per_second", "prompt_tokens_per_second"),
            ("acceptance_ratio", "acceptance_ratio"),
            ("age_seconds", "sample_age_seconds"),
            ("window_seconds", "window_seconds"),
            (
                "reported_generation_tokens_per_second",
                "reported_generation_tokens_per_second",
            ),
            (
                "reported_prompt_tokens_per_second",
                "reported_prompt_tokens_per_second",
            ),
            ("requests_running", "requests_running"),
            ("requests_waiting", "requests_waiting"),
            ("kv_cache_tokens", "kv_cache_tokens"),
            ("kv_cache_usage_ratio", "kv_cache_usage_ratio"),
            ("slots_total", "slots_total"),
        ] {
            if let Some(value) = m[field].as_f64() {
                lines.push_str(&format!(
                    "soulsteads_router_backend_{metric}{{route=\"{name}\"}} {value}\n"
                ));
            }
        }
    }
    let mut response = Response::new(Body::from(lines));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4"),
    );
    response
}

pub(super) fn make_runtime(
    policy: Policy,
    previous: Option<&Arc<Runtime>>,
) -> Result<Arc<Runtime>, String> {
    let route_count = policy.routes.len();
    let policy_digest = crate::audit_identity::digest(&policy.config);
    if let Some(old) = previous {
        let auth = if old.policy.config.routing_policies != policy.config.routing_policies {
            if old.auth.read().unwrap().snapshot != policy.key_snapshot {
                return Err("routing reload cannot update verifier authority".into());
            }
            old.auth.clone()
        } else if let Some(snapshot) = policy.key_snapshot.as_ref() {
            let previous_auth = old.auth.read().unwrap().clone();
            Arc::new(RwLock::new(replaced_auth(
                &previous_auth,
                policy.config.credentials.clone(),
                snapshot.clone(),
            )))
        } else {
            old.auth.clone()
        };
        return Ok(Arc::new(Runtime {
            policy_digest,
            policy_generation: old.policy_generation + 1,
            audit_metrics: old.audit_metrics.clone(),
            route_receipts: Mutex::new(vec![None; route_count]),
            policy,
            auth,
            auth_limiter: old.auth_limiter.clone(),
            client: old.client.clone(),
            probes: old.probes.clone(),
            systemone_clients: old.systemone_clients.clone(),
            codex_semaphore: old.codex_semaphore.clone(),
            codex_client: old.codex_client.clone(),
            hindsight_client: old.hindsight_client.clone(),
            semaphores: old.semaphores.clone(),
            local_capacity_quarantine: old.local_capacity_quarantine.clone(),
            qualification_locks: old.qualification_locks.clone(),
            observations: old.observations.clone(),
            backend_telemetry: old.backend_telemetry.clone(),
            selection: old.selection.clone(),
            requests: old.requests.clone(),
            rejects: old.rejects.clone(),
            upstream_errors: old.upstream_errors.clone(),
            route_attempts: old.route_attempts.clone(),
            route_completions: old.route_completions.clone(),
            route_failure_events: old.route_failure_events.clone(),
            route_skips: old.route_skips.clone(),
            recent_routes: old.recent_routes.clone(),
            affinity_hits: old.affinity_hits.clone(),
            affinity_rebinds: old.affinity_rebinds.clone(),
            affinity_expired: old.affinity_expired.clone(),
            pins: old.pins.clone(),
            breaker: old.breaker.clone(),
            queue_wait_ms: old.queue_wait_ms.clone(),
        }));
    }
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .pool_idle_timeout(Duration::from_secs(90))
        .build()
        .map_err(|e| e.to_string())?;
    let probes = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(2))
        .timeout(HEALTH_PROBE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())?;
    let codex_client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .pool_idle_timeout(Duration::from_secs(90))
        .build()
        .map_err(|_| "Codex transport initialization failed".to_string())?;
    let systemone_clients = policy
        .routes
        .iter()
        .map(|route| {
            (route.config.kind == RouteKind::Systemone && route.config.enabled)
                .then(|| crate::systemone::client(&route.config))
                .transpose()
        })
        .collect::<Result<Vec<_>, _>>()?;
    let now = Instant::now();
    let auth = initial_auth(&policy);
    let physical_semaphores: Vec<_> = policy
        .routes
        .iter()
        .map(|route| Arc::new(Semaphore::new(route.config.safe_concurrency)))
        .collect();
    let semaphores = (0..route_count)
        .map(|idx| {
            physical_route_index(&policy, idx)
                .map(|physical_idx| physical_semaphores[physical_idx].clone())
                .unwrap_or_else(|| physical_semaphores[idx].clone())
        })
        .collect();
    let physical_locks: Vec<_> = (0..route_count)
        .map(|_| Arc::new(tokio::sync::Mutex::new(())))
        .collect();
    let qualification_locks = (0..route_count)
        .map(|idx| {
            physical_route_index(&policy, idx)
                .map(|physical_idx| physical_locks[physical_idx].clone())
                .unwrap_or_else(|| physical_locks[idx].clone())
        })
        .collect();
    Ok(Arc::new(Runtime {
        policy_digest,
        policy_generation: 1,
        audit_metrics: Arc::new(crate::audit::Metrics::default()),
        route_receipts: Mutex::new(vec![None; route_count]),
        codex_semaphore: Arc::new(Semaphore::new(8)),
        codex_client,
        hindsight_client: if policy.config.hindsight.enabled {
            Some(hindsight::client()?)
        } else {
            None
        },
        semaphores,
        local_capacity_quarantine: Arc::default(),
        qualification_locks,
        auth: Arc::new(RwLock::new(auth)),
        auth_limiter: Arc::new(Semaphore::new(8)),
        observations: Arc::new(Mutex::new(
            policy
                .routes
                .iter()
                .map(|_| RouteObservation {
                    status: RouteStatus::Unknown,
                    checked: None,
                    served: None,
                    qualified: None,
                    last_successful_qualification: None,
                    cooldown_until: None,
                    failures: 0,
                    model_present: false,
                    last_probe: None,
                    last_failed_probe: None,
                    invalidation_epoch: 0,
                })
                .collect(),
        )),
        backend_telemetry: Arc::new(Mutex::new(
            (0..route_count)
                .map(|_| crate::backend_telemetry::Track::default())
                .collect(),
        )),
        selection: Arc::new(Mutex::new(SelectionState {
            sequence: 0,
            last_selected: vec![0; route_count],
            leases: HashMap::new(),
            last_prune: now,
        })),
        policy,
        client,
        probes,
        systemone_clients,
        requests: Arc::new(AtomicU64::new(0)),
        rejects: Arc::new(AtomicU64::new(0)),
        upstream_errors: Arc::new(AtomicU64::new(0)),
        route_attempts: (0..route_count)
            .map(|_| Arc::new(AtomicU64::new(0)))
            .collect(),
        route_completions: (0..route_count)
            .map(|_| Arc::new(AtomicU64::new(0)))
            .collect(),
        route_failure_events: (0..route_count)
            .map(|_| Arc::new(AtomicU64::new(0)))
            .collect(),
        route_skips: Arc::new(Mutex::new(HashMap::new())),
        recent_routes: Arc::new(Mutex::new(VecDeque::new())),
        affinity_hits: Arc::new(AtomicU64::new(0)),
        affinity_rebinds: Arc::new(AtomicU64::new(0)),
        affinity_expired: Arc::new(AtomicU64::new(0)),
        pins: Arc::new(Mutex::new(crate::session_pin::PinStore::default())),
        breaker: Arc::default(),
        queue_wait_ms: Arc::new(AtomicU64::new(
            std::env::var("SOULSTEADS_QUEUE_WAIT_MS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(0),
        )),
    }))
}
