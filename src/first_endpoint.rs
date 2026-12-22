//! Private, persistent first-time setup for a Router with no upstreams.
use crate::{config, dashboard_accounts::random_token};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    net::Ipv4Addr,
    os::{fd::AsRawFd, unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt}},
    path::{Path, PathBuf},
};

pub(super) const DASHBOARD_PORT: u16 = 4012;
const ROUTER_PORT: u16 = 4011;
const POLICY: &str = "policy.json";
const ENDPOINTS: &str = "endpoints.json";
const MAX_ENDPOINTS: usize = 16;
const KEY: &str = "client.key";

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FirstEndpoint {
    pub(super) alias: String,
    pub(super) base_url: String,
    pub(super) model: String,
    pub(super) context_limit: u32,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    revision: u32,
    endpoints: Vec<FirstEndpoint>,
}

fn invalid(text: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, text)
}

fn owned_directory(dir: &Path) -> io::Result<PathBuf> {
    let metadata = fs::symlink_metadata(dir)?;
    // SAFETY: geteuid takes no arguments.
    let uid = unsafe { libc::geteuid() };
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err(invalid("Router setup directory must be owned by you, mode 0700, and not a link"));
    }
    let canonical = fs::canonicalize(dir)?;
    for ancestor in canonical.ancestors().skip(1) {
        let m = fs::symlink_metadata(ancestor)?;
        let protected = m.mode() & 0o022 == 0 || (m.uid() == 0 && m.mode() & 0o1000 != 0);
        if !m.is_dir() || (m.uid() != uid && m.uid() != 0) || !protected {
            return Err(invalid("Router setup directory requires trusted parents"));
        }
    }
    Ok(canonical)
}

fn read_private(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = file.metadata()?;
    // SAFETY: geteuid takes no arguments.
    let uid = unsafe { libc::geteuid() };
    if !m.is_file() || m.nlink() != 1 || m.uid() != uid || m.mode() & 0o077 != 0 {
        return Err(invalid("Router setup files must be private regular files owned by you"));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(invalid("Router setup file exceeds its size limit"));
    }
    Ok(bytes)
}

// A same-directory link publishes a complete file and can never replace an
// existing endpoint. A competing browser or CLI writer therefore loses safely.
fn persist_new(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let temporary = dir.join(format!(".setup-{}", random_token()?));
    let path = dir.join(name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result: io::Result<()> = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::hard_link(&temporary, &path)?;
        Ok(())
    })();
    let cleanup = fs::remove_file(&temporary);
    result?;
    cleanup?;
    File::open(dir)?.sync_all()
}

fn base_policy(dir: &Path, endpoints: &[FirstEndpoint]) -> io::Result<Value> {
    let key = dir.join(KEY);
    let key = key
        .to_str()
        .ok_or_else(|| invalid("Router setup path must be UTF-8"))?;
    let mut policy = json!({
        "bind": "127.0.0.1",
        "listener_mode": "loopback",
        "port": ROUTER_PORT,
        "credentials": [{"name":"setup-client","key_file":key,"aliases":[],"class":"interactive","operator":false}],
        "routes": [],
        "aliases": {}
    });
    let mut names = HashSet::new();
    let mut upstreams = HashSet::new();
    let mut routes = Vec::with_capacity(endpoints.len());
    let mut allowed_routes = Vec::with_capacity(endpoints.len());
    let mut allowed_aliases = Vec::with_capacity(endpoints.len());
    if endpoints.len() > MAX_ENDPOINTS {
        return Err(invalid("Router setup has too many endpoints"));
    }
    for (index, endpoint) in endpoints.iter().enumerate() {
        validate(endpoint)?;
        if !names.insert(&endpoint.alias) || !upstreams.insert(&endpoint.base_url) {
            return Err(invalid("Duplicate model alias or server URL"));
        }
        let route = format!("setup-local-{}", index + 1);
        routes.push(json!({
            "name":route,"kind":"local","base_url":endpoint.base_url,
            "model":endpoint.model,"safe_concurrency":1,"context_limit":endpoint.context_limit,
            "adapter_version":"setup-local-text","capabilities":["text"],"streaming":false,"enabled":true
        }));
        policy["aliases"][endpoint.alias.as_str()] = json!({
            "context_limit":endpoint.context_limit,"capabilities":["text"],"streaming":false,
            "routes":[{"route":route,"priority":10}]
        });
        allowed_routes.push(route);
        allowed_aliases.push(endpoint.alias.as_str());
    }
    policy["routes"] = json!(routes);
    policy["credentials"][0]["allowed_routes"] = json!(allowed_routes);
    policy["credentials"][0]["aliases"] = json!(allowed_aliases);
    Ok(policy)
}

fn validate(endpoint: &FirstEndpoint) -> io::Result<()> {
    let name = endpoint.alias.as_bytes();
    if name.is_empty() || name.len() > 64
        || !(name[0].is_ascii_lowercase() || name[0].is_ascii_digit())
        || !name.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"-_".contains(c))
        || endpoint.model.is_empty() || endpoint.model.trim() != endpoint.model
        || endpoint.model.len() > 128 || endpoint.model.chars().any(char::is_control)
        || !(256..=2_000_000).contains(&endpoint.context_limit)
    {
        return Err(invalid("Use a lowercase alias, a real model ID, and a tested context limit from 256 through 2000000"));
    }
    let url = reqwest::Url::parse(&endpoint.base_url)
        .map_err(|_| invalid("Use a numeric loopback or Tailnet HTTP URL ending in /v1"))?;
    let ip: Ipv4Addr = url.host_str()
        .and_then(|host| host.parse().ok())
        .ok_or_else(|| invalid("Use a numeric loopback or Tailnet HTTP URL ending in /v1"))?;
    let port = url.port_or_known_default()
        .ok_or_else(|| invalid("Include the endpoint's HTTP port"))?;
    let octets = ip.octets();
    let tailnet = octets[0] == 100 && (64..=127).contains(&octets[1]);
    if (ip != Ipv4Addr::LOCALHOST && !tailnet)
        || port == 0
        || (ip == Ipv4Addr::LOCALHOST && matches!(port, ROUTER_PORT | DASHBOARD_PORT))
        || endpoint.base_url != format!("http://{ip}:{port}/v1")
    {
        return Err(invalid("Use a numeric loopback or Tailnet HTTP URL with an explicit port and /v1; do not point it at Router"));
    }
    Ok(())
}

fn verify_base(dir: &Path) -> io::Result<()> {
    let data = read_private(&dir.join(POLICY), 4096)?;
    let actual: Value = serde_json::from_slice(&data)
        .map_err(|_| invalid("Router setup policy is not the generated policy"))?;
    if actual != base_policy(dir, &[])? {
        return Err(invalid("Router setup will not edit or replace a manually configured policy"));
    }
    let _key = read_private(&dir.join(KEY), 256)?;
    Ok(())
}

fn registry(dir: &Path) -> io::Result<Registry> {
    match read_private(&dir.join(ENDPOINTS), 16 * 1024) {
        Ok(bytes) => {
            let state: Registry = serde_json::from_slice(&bytes)
                .map_err(|_| invalid("Invalid saved endpoint registry"))?;
            if state.revision as usize != state.endpoints.len() || state.endpoints.is_empty()
                || state.endpoints.len() > MAX_ENDPOINTS
            {
                return Err(invalid("Invalid endpoint registry revision"));
            }
            Ok(state)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Registry::default()),
        Err(e) => Err(e),
    }
}

pub(super) fn status(dir: &Path) -> io::Result<(u32, usize)> {
    let dir = owned_directory(dir)?;
    verify_base(&dir)?;
    let state = registry(&dir)?;
    base_policy(&dir, &state.endpoints)?;
    Ok((state.revision, state.endpoints.len()))
}

fn replace_registry(dir: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = dir.join(format!(".endpoints-{}", random_token()?));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result: io::Result<()> = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, dir.join(ENDPOINTS))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result?;
    File::open(dir)?.sync_all()
}

pub(super) fn save(dir: &Path, endpoint: &FirstEndpoint, expected: Option<u32>) -> io::Result<u32> {
    let dir = owned_directory(dir)?;
    let lock = OpenOptions::new().read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&dir)?;
    // SAFETY: flock takes a live file descriptor and the documented lock flags.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "Another setup change is in progress"));
    }
    verify_base(&dir)?;
    let mut state = registry(&dir)?;
    if expected.is_some_and(|revision| revision != state.revision)
        || state.endpoints.iter().any(|current| current.alias == endpoint.alias || current.base_url == endpoint.base_url)
    {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "Endpoint alias or registry changed"));
    }
    validate(endpoint)?;
    if state.endpoints.len() == MAX_ENDPOINTS {
        return Err(invalid("This setup supports up to 16 endpoints"));
    }
    state.endpoints.push(endpoint.clone());
    let policy = base_policy(&dir, &state.endpoints)?;
    // Validate all registered routes and their scoped grant before publication.
    // Registration has no upstream side effects; probes occur after restart.
    let parsed = serde_json::from_value(policy).map_err(io::Error::other)?;
    config::load_parsed(parsed).map_err(io::Error::other)?;
    state.revision += 1;
    let bytes = serde_json::to_vec_pretty(&state)?;
    if state.revision == 1 {
        persist_new(&dir, ENDPOINTS, &bytes)?;
    } else {
        replace_registry(&dir, &bytes)?;
    }
    Ok(state.revision)
}

pub(super) fn configuration(dir: &Path) -> io::Result<(PathBuf, config::Config)> {
    let dir = owned_directory(dir)?;
    verify_base(&dir)?;
    let state = registry(&dir)?;
    let config = serde_json::from_value(base_policy(&dir, &state.endpoints)?)
        .map_err(io::Error::other)?;
    Ok((dir, config))
}

fn init(dir: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).create(dir)?;
    let dir = owned_directory(dir)?;
    let key = format!("{}\n", random_token()?);
    persist_new(&dir, KEY, key.as_bytes())?;
    let data = serde_json::to_vec_pretty(&base_policy(&dir, &[])?)?;
    persist_new(&dir, POLICY, &data)?;
    if let Some(parent) = dir.parent() {
        File::open(parent)?.sync_all()?;
    }
    println!("Router state: {}", dir.display());
    println!("Client key file: {}", dir.join(KEY).display());
    println!("Start Router with: soulsteads-router setup start DIR");
    Ok(())
}

pub(super) fn run(args: &[String]) -> io::Result<()> {
    match args {
        [command, dir] if command == "init" => init(Path::new(dir)),
        [command, dir] if command == "check" => {
            let (_, policy) = configuration(Path::new(dir))?;
            config::load_parsed(policy).map_err(io::Error::other)?;
            println!("soulsteads-router setup configuration valid");
            Ok(())
        }
        [command, dir, alias, base_url, model, context_limit] if command == "add-endpoint" => {
            let endpoint = FirstEndpoint {
                alias: alias.clone(), base_url: base_url.clone(), model: model.clone(),
                context_limit: context_limit.parse()
                    .map_err(|_| invalid("CONTEXT must be a positive tested context limit"))?,
            };
            save(Path::new(dir), &endpoint, None)?;
            println!("Endpoint saved. Restart with the same setup start command to activate.");
            Ok(())
        }
        _ => Err(invalid("Usage: soulsteads-router setup init DIR | setup check DIR | setup start DIR | setup add-endpoint DIR ALIAS BASE_URL MODEL CONTEXT")),
    }
}

pub(super) fn policy_path(dir: &Path) -> PathBuf {
    dir.join(POLICY)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> FirstEndpoint {
        FirstEndpoint { alias:"local-chat".into(), base_url:"http://127.0.0.1:8000/v1".into(),
            model:"real-model".into(), context_limit:8192 }
    }

    #[test]
    fn empty_then_two_durable_endpoints_no_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("router");
        init(&root).unwrap();
        assert!(init(&root).is_err());
        let (_, initial) = configuration(&root).unwrap();
        let initial = config::load_parsed(initial).unwrap();
        assert!(initial.routes.is_empty() && initial.config.aliases.is_empty());
        assert!(initial.credentials[0].config.aliases.is_empty());
        assert_eq!(status(&root).unwrap(), (0, 0));
        let before = fs::read(root.join(POLICY)).unwrap();
        let key = fs::read(root.join(KEY)).unwrap();
        assert_eq!(save(&root, &endpoint(), Some(0)).unwrap(), 1);
        assert_eq!(status(&root).unwrap(), (1, 1));
        assert!(save(&root, &endpoint(), Some(1)).is_err());
        let mut second = endpoint();
        second.alias = "second-chat".into();
        second.base_url = "http://127.0.0.1:8001/v1".into();
        assert!(save(&root, &second, Some(0)).is_err());
        assert_eq!(status(&root).unwrap(), (1, 1));
        assert_eq!(save(&root, &second, Some(1)).unwrap(), 2);
        let (_, after) = configuration(&root).unwrap();
        let after = config::load_parsed(after).unwrap();
        assert_eq!(after.config.routes.len(), 2);
        assert!(after.config.aliases.contains_key("local-chat"));
        assert!(after.config.aliases.contains_key("second-chat"));
        assert_eq!(after.credentials[0].config.aliases, ["local-chat", "second-chat"]);
        assert!(!after.credentials[0].config.operator);
        assert_eq!(before, fs::read(root.join(POLICY)).unwrap());
        assert_eq!(key, fs::read(root.join(KEY)).unwrap());
    }

    #[test]
    fn unsafe_endpoint_or_manual_policy_never_creates_registration() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("router");
        init(&root).unwrap();
        for url in ["http://127.0.0.1:4011/v1", "http://127.0.0.1:4012/v1",
            "http://example.com:8000/v1", "http://169.254.169.254:80/v1",
            "http://user@127.0.0.1:8000/v1", "http://127.0.0.1:8000/v1?x=1"] {
            let mut bad = endpoint();
            bad.base_url = url.into();
            assert!(save(&root, &bad, Some(0)).is_err(), "{url}");
        }
        assert!(!root.join(ENDPOINTS).exists());
        fs::write(root.join(POLICY), b"{}").unwrap();
        assert!(save(&root, &endpoint(), Some(0)).is_err());
        assert!(!root.join(ENDPOINTS).exists());
    }
}
