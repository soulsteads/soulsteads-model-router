//! Review and activate only the operator-staged routing policy. No HTTP
//! configuration upload, file writer, key refresh, or generic reload endpoint.
use super::*;
use crate::{AuthState, config, make_runtime, publish_reload, validate_reload};
use sha2::{Digest, Sha256};
use std::{io::Read, os::unix::fs::OpenOptionsExt, sync::Weak};

pub(super) struct Review {
    session: [u8; 32],
    token: [u8; 32],
    source: [u8; 32],
    generation: u64,
    auth: Weak<AuthState>,
    deadline: Instant,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Action {
    Preview {},
    Activate { ticket: String },
}

fn conflict() -> Response {
    problem(
        StatusCode::CONFLICT,
        "Check the staged routing-only change and review it again.",
    )
}

// Read one bounded snapshot. Compare the parsed configuration before opening
// referenced files: a staged edit cannot redirect the console to another store.
fn staged(path: PathBuf, current: Arc<crate::Runtime>) -> Option<([u8; 32], config::Policy)> {
    const LIMIT: u64 = 4 * 1024 * 1024;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > LIMIT {
        return None;
    }
    let parsed: config::Config = serde_yaml::from_str(std::str::from_utf8(&bytes).ok()?).ok()?;
    let mut expected = current.policy.config.clone();
    if parsed.routing_policies == expected.routing_policies {
        return None;
    }
    expected
        .routing_policies
        .clone_from(&parsed.routing_policies);
    if expected.key_store.is_some() {
        expected.credentials.clear();
    }
    if parsed != expected {
        return None;
    }
    let candidate = config::load_parsed(parsed).ok()?;
    validate_reload(&current.policy, &candidate).ok()?;
    Some((Sha256::digest(&bytes).into(), candidate))
}

pub(super) async fn handle(
    State(console): State<Shared>,
    headers: HeaderMap,
    Json(action): Json<Action>,
) -> Response {
    let Some(slot) = &console.routing_review else {
        return problem(StatusCode::FORBIDDEN, "Routing reload is disabled.");
    };
    let Some(session) = cookie_digest(&headers)
        .filter(|_| console.signed_in(&headers) && !headers.contains_key(header::AUTHORIZATION))
    else {
        return problem(
            StatusCode::UNAUTHORIZED,
            "Sign in to review routing changes.",
        );
    };
    let app = &console.app;
    let Ok(_guard) = app.reload_lock.try_lock() else {
        return conflict();
    };
    let current = app.current();
    let auth = current.auth.read().unwrap().clone();
    let review = match action {
        Action::Preview {} => None,
        Action::Activate { ticket } => {
            let Ok(mut pending) = slot.lock() else {
                return unavailable();
            };
            let Some(review) =
                pending.take_if(|r| r.session == session && r.token == digest(&ticket))
            else {
                return conflict();
            };
            if review.generation != current.policy_generation
                || !review.auth.ptr_eq(&Arc::downgrade(&auth))
                || Instant::now() >= review.deadline
            {
                return conflict();
            }
            Some(review)
        }
    };
    let path = app.path.clone();
    let base = current.clone();
    let Ok(Some((source, candidate))) =
        tokio::task::spawn_blocking(move || staged(path, base)).await
    else {
        return conflict();
    };
    let Ok(next) = make_runtime(candidate, Some(&current)) else {
        return conflict();
    };
    if let Some(review) = review {
        if review.source != source || Instant::now() >= review.deadline {
            return conflict();
        }
        // A logout during validation revokes publication too.
        let Ok(sessions) = console.sessions.lock() else {
            return unavailable();
        };
        if !sessions
            .get(&session)
            .is_some_and(|deadline| *deadline > Instant::now())
        {
            return conflict();
        }
        let receipt = json!({"generation":next.policy_generation, "sha256":next.policy_digest});
        publish_reload(app, &current, next);
        return Json(receipt).into_response();
    }
    if !console.signed_in(&headers) {
        return conflict();
    }
    let old = &current.policy.config.routing_policies;
    let new = &next.policy.config.routing_policies;
    let mut changes = serde_json::Map::new();
    for (name, policy) in new {
        if old.get(name) != Some(policy) {
            changes.insert(
                name.clone(),
                json!({"projection":status::routing_status_projection(policy),
                "policy_sha256":crate::model_routing::policy_hash(&next.policy.config, name)}),
            );
        }
    }
    for name in old.keys().filter(|name| !new.contains_key(*name)) {
        changes.insert(name.clone(), serde_json::Value::Null);
    }
    let Ok(ticket) = random_token() else {
        return unavailable();
    };
    let Ok(mut pending) = slot.lock() else {
        return unavailable();
    };
    *pending = Some(Review {
        session,
        token: digest(&ticket),
        source,
        generation: current.policy_generation,
        auth: Arc::downgrade(&auth),
        deadline: Instant::now() + Duration::from_secs(120),
    });
    Json(json!({"ticket":ticket, "generation":current.policy_generation, "changes":changes, "sha256":next.policy_digest})).into_response()
}
