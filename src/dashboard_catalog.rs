//! Validate edits against a disposable copy of the loaded catalog. Never read
//! staged files, instantiate a runtime, probe an upstream, or publish a change.
use super::*;

pub(super) const BODY_LIMIT: usize = 32 * 1024;
const EDIT_LIMIT: usize = 32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Draft {
    policy_sha256: String,
    generation: u64,
    changes: Vec<Change>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Change {
    AddBackend {
        route: DraftBackend,
    },
    RemoveBackend {
        name: String,
    },
    AddMapping {
        alias: String,
        mapping: DraftMapping,
    },
    RemoveMapping {
        alias: String,
        route: String,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum BackendKind {
    Local,
    Embedding,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Capability {
    Text,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DraftBackend {
    name: String,
    kind: BackendKind,
    base_url: String,
    model: String,
    context_limit: u32,
    safe_concurrency: usize,
    adapter_version: String,
    health_path: String,
    capabilities: [Capability; 1],
    streaming: bool,
    enabled: bool,
}

impl From<DraftBackend> for config::Route {
    fn from(route: DraftBackend) -> Self {
        let [Capability::Text] = route.capabilities;
        Self {
            name: route.name,
            kind: match route.kind {
                BackendKind::Local => config::RouteKind::Local,
                BackendKind::Embedding => config::RouteKind::Embedding,
            },
            base_url: route.base_url,
            private_http_ip: None,
            model: route.model,
            physical_route: None,
            health_path: route.health_path,
            safe_concurrency: route.safe_concurrency,
            context_limit: route.context_limit,
            adapter_version: route.adapter_version,
            capabilities: vec!["text".into()],
            streaming: route.streaming,
            responses_done_tail: false,
            credential_file: None,
            disable_thinking: false,
            timeout_seconds: config::default_timeout(),
            enabled: route.enabled,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DraftMapping {
    route: String,
    priority: u32,
    fallback_only: bool,
    enabled: bool,
}

// Apply each edit in order; validate dependencies in the final catalog so a
// single draft can remove a backend and its mappings together.
fn apply_changes(candidate: &mut config::Config, changes: Vec<Change>) -> Result<(), String> {
    for change in changes {
        match change {
            Change::AddBackend { route } => {
                if matches!(route.name.as_str(), "codex" | "copilot") {
                    return Err("Use a name that is not reserved for a native provider.".into());
                }
                if candidate.routes.iter().any(|item| item.name == route.name) {
                    return Err("A backend with that name already exists.".into());
                }
                if route.model.trim().is_empty() || route.model.chars().any(char::is_control) {
                    return Err("Enter a nonempty backend model without control characters.".into());
                }
                candidate.routes.push(route.into());
            }
            Change::RemoveBackend { name } => {
                let before = candidate.routes.len();
                candidate.routes.retain(|route| route.name != name);
                if before == candidate.routes.len() {
                    return Err("The backend to remove does not exist in the draft.".into());
                }
            }
            Change::AddMapping { alias, mapping } => {
                let Some(alias) = candidate.aliases.get_mut(&alias) else {
                    return Err("Mappings require an existing configured alias.".into());
                };
                if alias
                    .routes
                    .iter()
                    .any(|entry| entry.route == mapping.route)
                {
                    return Err("This alias already has a mapping for that backend.".into());
                }
                alias.routes.push(config::AliasRoute {
                    route: mapping.route,
                    priority: mapping.priority,
                    fallback_only: mapping.fallback_only,
                    enabled: mapping.enabled,
                });
            }
            Change::RemoveMapping { alias, route } => {
                let Some(alias) = candidate.aliases.get_mut(&alias) else {
                    return Err("Mappings require an existing configured alias.".into());
                };
                let before = alias.routes.len();
                alias.routes.retain(|entry| entry.route != route);
                if before == alias.routes.len() {
                    return Err("The mapping to remove does not exist in the draft.".into());
                }
            }
        }
    }
    Ok(())
}

fn stale() -> Response {
    problem(
        StatusCode::CONFLICT,
        "The loaded catalog changed. Refresh the dashboard and review the draft again.",
    )
}

pub(super) async fn handle(State(console): State<Shared>, request: Request) -> Response {
    if !console.signed_in(request.headers())
        || request.headers().contains_key(header::AUTHORIZATION)
    {
        return problem(
            StatusCode::UNAUTHORIZED,
            "Sign in to validate catalog drafts.",
        );
    }
    let Json(draft) = match Json::<Draft>::from_request(request, &console).await {
        Ok(draft) => draft,
        Err(error) if error.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return problem(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Catalog draft exceeds 32 KiB.",
            );
        }
        Err(_) => {
            return problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Catalog draft has an invalid field or value.",
            );
        }
    };
    let runtime = console.app.current();
    if draft.policy_sha256 != runtime.policy_digest || draft.generation != runtime.policy_generation
    {
        return stale();
    }
    if draft.changes.len() > EDIT_LIMIT {
        return problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Catalog drafts can contain at most 32 edits.",
        );
    }
    let auth = runtime.auth.read().unwrap().clone();
    if auth.credentials.is_empty() {
        return unavailable();
    }
    let mut candidate = runtime.policy.config.clone();
    let validation = apply_changes(&mut candidate, draft.changes)
        .and_then(|()| config::validate_provider_config_pure(&candidate))
        .and_then(|()| config::validate_catalog(&candidate));
    if let Err(error) = validation {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": error})),
        )
            .into_response();
    }
    // The running grant graph may have changed since policy load. Only inspect
    // already-loaded grant metadata, not verifier material or key storage.
    if auth.credentials.values().any(|credential| {
        config::validate_credential_catalog(&candidate, &credential.config).is_err()
    }) {
        return problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "A configured credential would lose a required backend or mapping.",
        );
    }
    let current = console.app.current.read().unwrap();
    if !Arc::ptr_eq(&current, &runtime) || !Arc::ptr_eq(&runtime.auth.read().unwrap(), &auth) {
        return stale();
    }
    Json(json!({"valid": true, "policy_sha256": runtime.policy_digest, "generation": runtime.policy_generation})).into_response()
}
