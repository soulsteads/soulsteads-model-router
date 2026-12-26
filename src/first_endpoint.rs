//! One-time authoring of the ordinary Router configuration, shared by CLI and console.
use crate::{config, dashboard_accounts::random_token};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    ffi::{CStr, CString},
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    net::Ipv4Addr,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
};

const ROUTER_PORT: u16 = 4011;
const CONFIG: &CStr = c"config.yaml";
const KEY: &CStr = c"client.key";

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FirstEndpoint {
    pub(super) alias: String,
    #[serde(default = "default_provider")]
    pub(super) provider: String,
    pub(super) base_url: String,
    pub(super) model: String,
    pub(super) context_limit: u32,
    #[serde(default = "default_lanes")]
    pub(super) lanes: usize,
    #[serde(default, skip_serializing)]
    pub(super) api_key: Option<String>,
}
fn default_provider() -> String {
    "local".into()
}
fn default_lanes() -> usize {
    1
}
pub(super) const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

fn invalid(text: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, text)
}

fn conflict() -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        "The initial Router config changed or already has an endpoint",
    )
}

fn uid() -> u32 {
    // SAFETY: geteuid takes no arguments.
    unsafe { libc::geteuid() }
}

fn trusted_directory(path: &Path) -> io::Result<(PathBuf, File)> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(invalid("Router setup requires a real directory"));
    }
    let path = fs::canonicalize(path)?;
    for ancestor in path.ancestors() {
        let m = fs::symlink_metadata(ancestor)?;
        let protected = m.mode() & 0o022 == 0 || (m.uid() == 0 && m.mode() & 0o1000 != 0);
        if !m.is_dir() || (m.uid() != uid() && m.uid() != 0) || !protected {
            return Err(invalid("Router setup directory requires trusted parents"));
        }
    }
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&path)?;
    Ok((path, dir))
}

fn private_directory(path: &Path) -> io::Result<(PathBuf, File)> {
    let (path, dir) = trusted_directory(path)?;
    let m = dir.metadata()?;
    if m.uid() != uid() || m.mode() & 0o077 != 0 {
        return Err(invalid(
            "Router setup directory must be private and owned by you",
        ));
    }
    Ok((path, dir))
}

fn open_child(dir: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    // SAFETY: dir is live, name is a NUL-terminated leaf, and openat owns the returned FD.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            // openat is variadic: Darwin's 16-bit mode_t must be promoted.
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new owned descriptor and it has no other owner.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn identity(m: &Metadata) -> (u64, u64, u32, u32, u64, u64, i64, i64, i64, i64) {
    (
        m.dev(),
        m.ino(),
        m.mode(),
        m.uid(),
        m.nlink(),
        m.size(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    )
}

fn snapshot(dir: &File, name: &CStr, limit: u64) -> io::Result<(Vec<u8>, Metadata)> {
    let mut file = open_child(dir, name, libc::O_RDONLY | libc::O_NONBLOCK)?;
    let before = file.metadata()?;
    if !before.is_file()
        || before.uid() != uid()
        || before.mode() & 0o077 != 0
        || before.nlink() != 1
        || before.len() > limit
    {
        return Err(invalid(
            "Router setup files must be private regular files within their size limit",
        ));
    }
    let mut bytes = Vec::new();
    (&mut file).take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != before.len() || identity(&file.metadata()?) != identity(&before) {
        return Err(conflict());
    }
    Ok((bytes, before))
}

fn write_new(dir: &File, name: &CStr, bytes: &[u8]) -> io::Result<File> {
    let mut file = open_child(dir, name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(file)
}

fn policy(dir: &Path, endpoint: Option<&FirstEndpoint>) -> io::Result<Vec<u8>> {
    let key = dir.join("client.key");
    let key = key
        .to_str()
        .ok_or_else(|| invalid("Router setup path must be UTF-8"))?;
    let value = json!({
        "bind": "127.0.0.1", "listener_mode": "loopback", "port": ROUTER_PORT,
        "credentials": [{"name":"setup-client", "key_file":key, "aliases":[], "allowed_routes":[], "class":"interactive", "operator":false}],
        "routes": [], "aliases": {}
    });
    if let Some(e) = endpoint {
        return policy_many(dir, std::slice::from_ref(e));
    }
    // JSON is a subset of YAML; the normal config reader accepts these stable bytes.
    let mut bytes = serde_json::to_vec_pretty(&value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn policy_many(dir: &Path, endpoints: &[FirstEndpoint]) -> io::Result<Vec<u8>> {
    let key = dir.join("client.key");
    let key = key
        .to_str()
        .ok_or_else(|| invalid("Router setup path must be UTF-8"))?;
    let mut routes = Vec::new();
    let mut aliases = serde_json::Map::new();
    let mut allowed_routes = Vec::new();
    let mut allowed_aliases = Vec::new();
    for e in endpoints {
        validate(e)?;
        if aliases.contains_key(&e.alias) {
            return Err(conflict());
        }
        let route = format!("setup-{}", e.alias);
        if e.provider == "openai" {
            let credential = dir.join(format!("openai-{}.key", e.alias));
            let credential = credential
                .to_str()
                .ok_or_else(|| invalid("Router setup path must be UTF-8"))?;
            routes.push(json!({
                "name":route, "kind":"cloud", "base_url":OPENAI_BASE_URL, "model":e.model,
                "health_path":"/v1/models", "credential_file":credential,
                "safe_concurrency":e.lanes, "context_limit":e.context_limit, "adapter_version":"openai-cloud",
                "capabilities":["text","tools","json_schema","json_object","responses","responses_json_schema","responses_json_object"],
                "streaming":true, "timeout_seconds":120, "enabled":true
            }));
            aliases.insert(
                e.alias.clone(),
                json!({
                    "context_limit":e.context_limit, "capabilities":["text"], "streaming":true,
                    "routes":[{"route":route, "priority":10}]
                }),
            );
        } else {
            routes.push(json!({
                "name":route, "kind":"local", "base_url":e.base_url, "model":e.model,
                "safe_concurrency":e.lanes, "context_limit":e.context_limit, "adapter_version":"setup-local-text",
                "capabilities":["text"], "streaming":false, "enabled":true
            }));
            aliases.insert(
                e.alias.clone(),
                json!({
                    "context_limit":e.context_limit, "capabilities":["text"], "streaming":false,
                    "routes":[{"route":route, "priority":10}]
                }),
            );
        }
        allowed_routes.push(json!(route));
        allowed_aliases.push(json!(e.alias));
    }
    let mut credential = json!({"name":"setup-client", "key_file":key, "aliases":allowed_aliases, "allowed_routes":allowed_routes, "class":"interactive", "operator":false});
    if endpoints.iter().any(|e| e.provider == "openai") {
        credential["cloud_allowed"] = json!(true);
    }
    let value = json!({
        "bind": "127.0.0.1", "listener_mode": "loopback", "port": ROUTER_PORT,
        "credentials": [credential],
        "routes": routes, "aliases": aliases
    });
    let mut bytes = serde_json::to_vec_pretty(&value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn parse_managed(dir: &Path, bytes: &[u8]) -> io::Result<Vec<FirstEndpoint>> {
    if bytes == policy(dir, None)? {
        return Ok(Vec::new());
    }
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| conflict())?;
    let routes = value
        .get("routes")
        .and_then(|v| v.as_array())
        .ok_or_else(conflict)?;
    let aliases = value
        .get("aliases")
        .and_then(|v| v.as_object())
        .ok_or_else(conflict)?;
    let mut endpoints = Vec::new();
    for route in routes {
        let route_name = route
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or_else(conflict)?;
        let alias = aliases
            .iter()
            .find_map(|(alias, spec)| {
                spec.get("routes")?
                    .as_array()?
                    .iter()
                    .any(|r| r.get("route").and_then(|v| v.as_str()) == Some(route_name))
                    .then(|| alias.clone())
            })
            .ok_or_else(conflict)?;
        endpoints.push(FirstEndpoint {
            alias,
            provider: if route.get("kind").and_then(|v| v.as_str()) == Some("cloud") {
                "openai".into()
            } else {
                "local".into()
            },
            base_url: route
                .get("base_url")
                .and_then(|v| v.as_str())
                .ok_or_else(conflict)?
                .into(),
            model: route
                .get("model")
                .and_then(|v| v.as_str())
                .ok_or_else(conflict)?
                .into(),
            context_limit: route
                .get("context_limit")
                .and_then(|v| v.as_u64())
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(conflict)?,
            lanes: route
                .get("safe_concurrency")
                .and_then(|v| v.as_u64())
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(1),
            api_key: None,
        });
    }
    // Accept only configs this setup flow generated (including the legacy
    // single local-server route), never arbitrary operator config.
    if bytes == policy_many(dir, &endpoints)? {
        return Ok(endpoints);
    }
    if endpoints.len() == 1 {
        let e = &endpoints[0];
        let key = dir.join("client.key");
        let key = key
            .to_str()
            .ok_or_else(|| invalid("Router setup path must be UTF-8"))?;
        let legacy = json!({
            "bind":"127.0.0.1","listener_mode":"loopback","port":ROUTER_PORT,
            "credentials":[{"name":"setup-client","key_file":key,"aliases":[e.alias],"allowed_routes":["local-server"],"class":"interactive","operator":false}],
            "routes":[{"name":"local-server","kind":"local","base_url":e.base_url,"model":e.model,"safe_concurrency":1,"context_limit":e.context_limit,"adapter_version":"setup-local-text","capabilities":["text"],"streaming":false,"enabled":true}],
            "aliases":{e.alias.clone():{"context_limit":e.context_limit,"capabilities":["text"],"streaming":false,"routes":[{"route":"local-server","priority":10}]}}
        });
        let mut legacy_bytes = serde_json::to_vec_pretty(&legacy)?;
        legacy_bytes.push(b'\n');
        if bytes == legacy_bytes {
            return Ok(endpoints);
        }
    }
    Err(conflict())
}

pub(super) fn validate_url(base_url: &str) -> io::Result<()> {
    validate(&FirstEndpoint {
        alias: "probe".into(),
        provider: "local".into(),
        base_url: base_url.into(),
        model: "probe".into(),
        context_limit: 4096,
        lanes: 1,
        api_key: None,
    })
}

pub(super) fn models_from_json(value: &serde_json::Value) -> Vec<serde_json::Value> {
    fn context(item: &serde_json::Value) -> Option<u64> {
        const KEYS: [&str; 8] = [
            "max_model_len",
            "context_length",
            "context_window",
            "max_context_length",
            "max_context_window",
            "context_limit",
            "n_ctx",
            "num_ctx",
        ];
        for key in KEYS {
            if let Some(v) = item
                .get(key)
                .and_then(|v| v.as_u64())
                .filter(|v| (256..=2_000_000).contains(v))
            {
                return Some(v);
            }
        }
        for nested in ["meta", "metadata", "details", "parameters"] {
            if let Some(v) = item.get(nested).and_then(context) {
                return Some(v);
            }
        }
        None
    }
    let mut models: Vec<serde_json::Value> = value
        .get("data")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let id = item.get("id").and_then(|v| v.as_str())?;
                    if id.is_empty()
                        || id.len() > 128
                        || id.trim() != id
                        || id.chars().any(char::is_control)
                    {
                        return None;
                    }
                    Some(json!({"id": id, "context_limit": context(item)}))
                })
                .collect()
        })
        .unwrap_or_default();
    models.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    models.dedup_by(|a, b| a["id"] == b["id"]);
    models.truncate(200);
    models
}

fn validate(e: &FirstEndpoint) -> io::Result<()> {
    let name = e.alias.as_bytes();
    if name.is_empty()
        || name.len() > 64
        || !(name[0].is_ascii_lowercase() || name[0].is_ascii_digit())
        || !name
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"-_".contains(c))
        || e.model.is_empty()
        || e.model.trim() != e.model
        || e.model.len() > 128
        || e.model.chars().any(char::is_control)
        || !(256..=2_000_000).contains(&e.context_limit)
        || !(1..=64).contains(&e.lanes)
        || !matches!(e.provider.as_str(), "local" | "openai")
        || e.api_key.as_deref().is_some_and(|key| {
            !(20..=4096).contains(&key.len())
                || !key.starts_with("sk-")
                || key.chars().any(|c| c.is_whitespace() || c.is_control())
        })
    {
        return Err(invalid(
            "Use a lowercase alias, the exact model ID, and a tested context limit",
        ));
    }
    if e.provider == "openai" {
        if e.base_url != OPENAI_BASE_URL {
            return Err(invalid("OpenAI endpoints use https://api.openai.com/v1"));
        }
        return Ok(());
    }
    let bad_url = || {
        invalid(
            "Use a numeric loopback or Tailnet HTTP URL with an explicit port and /v1; do not point it at Router",
        )
    };
    let url = reqwest::Url::parse(&e.base_url).map_err(|_| bad_url())?;
    let ip: Ipv4Addr = url
        .host_str()
        .and_then(|s| s.parse().ok())
        .ok_or_else(bad_url)?;
    let port = url.port_or_known_default().ok_or_else(bad_url)?;
    let octets = ip.octets();
    let tailnet = octets[0] == 100 && (64..=127).contains(&octets[1]);
    if (!tailnet && ip != Ipv4Addr::LOCALHOST)
        || port == 0
        || (ip == Ipv4Addr::LOCALHOST && matches!(port, ROUTER_PORT | 4012))
        || e.base_url != format!("http://{ip}:{port}/v1")
    {
        return Err(bad_url());
    }
    Ok(())
}

fn config_directory(config: &Path) -> io::Result<(PathBuf, File)> {
    if config.file_name().is_none_or(|n| n != "config.yaml") {
        return Err(invalid("Onboarding only writes the initial config.yaml"));
    }
    private_directory(parent(config))
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub(super) fn available(config: &Path) -> io::Result<bool> {
    let (path, dir) = config_directory(config)?;
    Ok(parse_managed(&path, &snapshot(&dir, CONFIG, 65536)?.0).is_ok())
}

#[cfg(test)]
fn list(config: &Path) -> io::Result<Vec<FirstEndpoint>> {
    let (path, dir) = config_directory(config)?;
    parse_managed(&path, &snapshot(&dir, CONFIG, 65536)?.0)
}

pub(super) fn setup_status(
    config: &Path,
    loaded: &config::Policy,
) -> io::Result<(Vec<FirstEndpoint>, bool)> {
    let (path, dir) = config_directory(config)?;
    let bytes = snapshot(&dir, CONFIG, 65536)?.0;
    let endpoints = parse_managed(&path, &bytes)?;
    let saved: config::Config = serde_json::from_slice(&bytes)?;
    // Startup can synthesize an `auto` alias. The managed routes and the
    // credential's exact alias grants distinguish additions and removals.
    let pending = saved.routes != loaded.config.routes
        || saved.credentials != loaded.config.credentials
        || saved
            .aliases
            .iter()
            .any(|(alias, spec)| loaded.config.aliases.get(alias) != Some(spec))
        // Paths can be unchanged when a managed alias is removed and then
        // saved with a new key. Compare the private files to the loaded bytes.
        || !loaded.credentials.iter().all(|credential| {
            managed_key_matches(
                &dir,
                credential.config.key_file.as_deref(),
                credential.key.as_deref(),
            )
        })
        || !loaded.routes.iter().all(|route| {
            managed_key_matches(
                &dir,
                route.config.credential_file.as_deref(),
                route.key.as_deref(),
            )
        });
    Ok((endpoints, pending))
}

fn managed_key_matches(dir: &File, file: Option<&str>, loaded: Option<&[u8]>) -> bool {
    use subtle::ConstantTimeEq;

    let (Some(file), Some(loaded)) = (file, loaded) else {
        return file.is_none() && loaded.is_none();
    };
    // The matching managed config proved the path is a generated file here.
    // Read through the held directory descriptor, never through a symlink.
    let Some(name) = Path::new(file)
        .file_name()
        .and_then(|name| CString::new(name.as_bytes()).ok())
    else {
        return false;
    };
    // Match startup's one optional trailing newline (outside the key limit).
    snapshot(dir, &name, 4097).is_ok_and(|(bytes, _)| {
        bool::from(loaded.ct_eq(bytes.strip_suffix(b"\n").unwrap_or(&bytes)))
    })
}

pub(super) fn validate_for_save(endpoint: &FirstEndpoint) -> io::Result<()> {
    validate(endpoint)?;
    // The generated `setup-` route name also has a 64-byte limit.
    if endpoint.alias.len() > 58 {
        return Err(invalid("Use an alias of at most 58 characters"));
    }
    Ok(())
}

pub(super) fn save(config: &Path, endpoint: &FirstEndpoint) -> io::Result<()> {
    validate_for_save(endpoint)?;
    write_managed(config, |dir, endpoints| {
        if endpoints.iter().any(|e| e.alias == endpoint.alias) {
            return Err(conflict());
        }
        if endpoint.provider == "openai" {
            let key = endpoint
                .api_key
                .as_deref()
                .ok_or_else(|| invalid("An OpenAI API key is required"))?;
            let name =
                CString::new(format!("openai-{}.key", endpoint.alias)).map_err(io::Error::other)?;
            // Only the lock-held config can establish that an old key has
            // no endpoint. Keep the new key on an uncertain config write;
            // a later locked save can replace it if the alias is still absent.
            remove_key_file(dir, &endpoint.alias)?;
            write_new(dir, &name, format!("{key}\n").as_bytes())?;
            // Make the key's directory entry durable before any config can
            // refer to it, even if the later config directory sync fails.
            dir.sync_all()?;
        }
        let mut stored = endpoint.clone();
        stored.api_key = None;
        endpoints.push(stored);
        Ok(None)
    })
}

/// Deletes `openai-<alias>.key` through the held private directory, so a
/// symlink swapped into the path cannot redirect the unlink. A missing file is fine.
fn remove_key_file(dir: &File, alias: &str) -> io::Result<()> {
    let name = CString::new(format!("openai-{alias}.key")).map_err(io::Error::other)?;
    // SAFETY: `name` is a live C string scoped to the held directory FD.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::NotFound {
            return Err(error);
        }
    }
    Ok(())
}

pub(super) fn remove(config: &Path, alias: &str) -> io::Result<()> {
    write_managed(config, |_, endpoints| {
        let index = endpoints
            .iter()
            .position(|e| e.alias == alias)
            .ok_or_else(conflict)?;
        let removed = endpoints.remove(index);
        Ok((removed.provider == "openai").then_some(removed.alias))
    })
}

fn write_managed(
    config: &Path,
    change: impl FnOnce(&File, &mut Vec<FirstEndpoint>) -> io::Result<Option<String>>,
) -> io::Result<()> {
    let (path, dir) = config_directory(config)?;
    // SAFETY: flock acts on the live private directory FD. CLI and console share this lock.
    if unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = io::Error::last_os_error();
        return Err(if error.kind() == io::ErrorKind::WouldBlock {
            conflict()
        } else {
            error
        });
    }
    let (before, original) = snapshot(&dir, CONFIG, 65536)?;
    let mut endpoints = parse_managed(&path, &before)?;
    let (_, key) = snapshot(&dir, KEY, 256)?;
    let delete_key_after_publish = change(&dir, &mut endpoints)?;
    let bytes = policy_many(&path, &endpoints)?;
    let parsed = serde_yaml::from_slice(&bytes).map_err(io::Error::other)?;
    config::load_parsed(parsed).map_err(io::Error::other)?;
    let name =
        CString::new(format!(".config-{}.tmp", random_token()?)).map_err(io::Error::other)?;
    let staged = write_new(&dir, &name, &bytes)?.metadata()?;
    let held = dir.metadata()?;
    let (rebound_path, rebound) = config_directory(config)?;
    let rebound = rebound.metadata()?;
    // The enclosing directory is private. This checks local edits before the
    // rename; the directory lock serializes the supported CLI and web writers.
    if rebound_path != path
        || (rebound.dev(), rebound.ino()) != (held.dev(), held.ino())
        || identity(&snapshot(&dir, CONFIG, 65536)?.1) != identity(&original)
        || identity(&snapshot(&dir, KEY, 256)?.1) != identity(&key)
        || identity(&snapshot(&dir, &name, 65536)?.1) != identity(&staged)
    {
        return Err(conflict());
    }
    let fd = dir.as_raw_fd();
    // SAFETY: both names are live C strings scoped to the held private directory.
    if unsafe { libc::renameat(fd, name.as_ptr(), fd, CONFIG.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    dir.sync_all()?;
    let (rebound_path, rebound) = config_directory(config)?;
    let (published, m) = snapshot(&rebound, CONFIG, 65536)?;
    if rebound_path != path
        || published != bytes
        || (m.dev(), m.ino()) != (staged.dev(), staged.ino())
    {
        return Err(io::Error::other("Could not confirm the saved config"));
    }
    // Keep cleanup inside the same transaction so it cannot delete a key
    // installed by a successful re-add of this alias.
    if let Some(alias) = delete_key_after_publish
        && let Err(error) = remove_key_file(&dir, &alias).and_then(|()| dir.sync_all())
    {
        tracing::warn!(%error, "removed endpoint but could not confirm key file deletion");
    }
    Ok(())
}

pub(super) fn init(path: &Path) -> io::Result<()> {
    let (root, parent) = trusted_directory(parent(path))?;
    let name = path
        .file_name()
        .ok_or_else(|| invalid("Supply a new Router setup directory"))?;
    let dir_path = root.join(name);
    // The documented startup/service command uses the absolute config path.
    crate::auth_control::validate_control_paths(&dir_path.join("config.yaml"), None)?;
    let bytes = policy(&dir_path, None)?;
    let key = format!("{}\n", random_token()?);
    let name = CString::new(name.as_bytes()).map_err(io::Error::other)?;
    // SAFETY: name is one NUL-terminated leaf beneath the live parent FD.
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let dir = open_child(&parent, &name, libc::O_DIRECTORY | libc::O_RDONLY)?;
    let created = dir.metadata()?;
    if created.uid() != uid() || created.mode() & 0o077 != 0 {
        return Err(invalid(
            "Router setup directory must be private and owned by you",
        ));
    }
    write_new(&dir, KEY, key.as_bytes())?;
    write_new(&dir, CONFIG, &bytes)?;
    dir.sync_all()?;
    parent.sync_all()?;
    println!("Router config: {}", dir_path.join("config.yaml").display());
    println!("Client key file: {}", dir_path.join("client.key").display());
    Ok(())
}

pub(super) fn run(args: &[String]) -> io::Result<()> {
    match args {
        [flag] if flag == "--help" || flag == "-h" => {
            println!(
                "Usage: soulsteads-router setup init DIR | setup add-endpoint DIR ALIAS BASE_URL MODEL CONTEXT"
            );
            println!(
                "Initialize an empty private Router config, then connect a running model server when ready."
            );
            Ok(())
        }
        [command, dir] if command == "init" => init(Path::new(dir)),
        [command, dir, alias, base_url, model, context_limit] if command == "add-endpoint" => {
            save(
                &Path::new(dir).join("config.yaml"),
                &FirstEndpoint {
                    alias: alias.clone(),
                    provider: "local".into(),
                    base_url: base_url.clone(),
                    model: model.clone(),
                    context_limit: context_limit
                        .parse()
                        .map_err(|_| invalid("CONTEXT must be a positive tested context limit"))?,
                    lanes: 1,
                    api_key: None,
                },
            )?;
            println!("Endpoint saved in config.yaml. Start or restart Router to activate it.");
            Ok(())
        }
        _ => Err(invalid(
            "Usage: soulsteads-router setup init DIR | setup add-endpoint DIR ALIAS BASE_URL MODEL CONTEXT",
        )),
    }
}

#[cfg(test)]
mod openai_endpoint_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fixture_key(label: &str) -> String {
        format!("sk-fixture-{label}-placeholder")
    }

    #[test]
    fn openai_endpoint_stores_key_separately_and_removes_it() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let state = root.path().join("router");
        init(&state).unwrap();
        let config = state.join("config.yaml");
        let endpoint = FirstEndpoint {
            alias: "cloud-chat".into(),
            provider: "openai".into(),
            base_url: OPENAI_BASE_URL.into(),
            model: "gpt-test".into(),
            context_limit: 32768,
            lanes: 4,
            api_key: Some(fixture_key("initial")),
        };
        save(&config, &endpoint).unwrap();
        let config_text = fs::read_to_string(&config).unwrap();
        assert!(!config_text.contains("sk-fixture-"));
        assert!(config_text.contains("\"kind\": \"cloud\""));
        assert!(config_text.contains("\"cloud_allowed\": true"));
        let key_file = state.join("openai-cloud-chat.key");
        assert_eq!(
            fs::metadata(&key_file).unwrap().permissions().mode() & 0o077,
            0
        );
        let listed = list(&config).unwrap();
        assert_eq!(listed[0].provider, "openai");
        assert_eq!(listed[0].lanes, 4);
        assert!(listed[0].api_key.is_none());
        remove(&config, "cloud-chat").unwrap();
        assert!(!key_file.exists());
    }

    fn managed_state() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let state = root.path().join("router");
        init(&state).unwrap();
        (root, state)
    }

    fn openai(alias: &str) -> FirstEndpoint {
        FirstEndpoint {
            alias: alias.into(),
            provider: "openai".into(),
            base_url: OPENAI_BASE_URL.into(),
            model: "gpt-4o".into(),
            context_limit: 128000,
            lanes: 4,
            api_key: Some(fixture_key("initial")),
        }
    }

    fn local(alias: &str) -> FirstEndpoint {
        FirstEndpoint {
            alias: alias.into(),
            provider: "local".into(),
            base_url: "http://127.0.0.1:8000/v1".into(),
            model: "qwen".into(),
            context_limit: 32768,
            lanes: 2,
            api_key: None,
        }
    }

    #[test]
    fn cloud_alias_readded_with_rotated_key_needs_restart() {
        let (_root, state) = managed_state();
        let config = state.join("config.yaml");
        let mut endpoint = openai("cloud-chat");
        save(&config, &endpoint).unwrap();
        let original_config = fs::read(&config).unwrap();
        let load = || config::load_parsed(config::read(&config).unwrap()).unwrap();
        let loaded = load();
        assert!(!setup_status(&config, &loaded).unwrap().1);

        remove(&config, &endpoint.alias).unwrap();
        save(&config, &endpoint).unwrap();
        assert_eq!(fs::read(&config).unwrap(), original_config);
        assert!(!setup_status(&config, &loaded).unwrap().1);

        remove(&config, &endpoint.alias).unwrap();
        endpoint.api_key = Some(fixture_key("rotated"));
        save(&config, &endpoint).unwrap();
        assert_eq!(fs::read(&config).unwrap(), original_config);
        let (endpoints, pending) = setup_status(&config, &loaded).unwrap();
        assert!(
            pending,
            "an identical config does not mean the loaded key matches"
        );
        assert!(endpoints.iter().all(|endpoint| endpoint.api_key.is_none()));
        let reloaded = load();
        assert!(!setup_status(&config, &reloaded).unwrap().1);

        fs::remove_file(state.join("openai-cloud-chat.key")).unwrap();
        assert!(setup_status(&config, &reloaded).unwrap().1);
    }

    #[test]
    fn a_leftover_key_file_does_not_block_registering_the_alias_again() {
        let (_root, state) = managed_state();
        let config = state.join("config.yaml");
        let stale = state.join("openai-cloud-chat.key");
        fs::write(&stale, format!("{}\n", fixture_key("stale"))).unwrap();
        fs::set_permissions(&stale, fs::Permissions::from_mode(0o644)).unwrap();
        save(&config, &openai("cloud-chat")).unwrap();
        assert_eq!(
            fs::read_to_string(&stale).unwrap(),
            format!("{}\n", fixture_key("initial"))
        );
        assert_eq!(
            fs::metadata(&stale).unwrap().permissions().mode() & 0o077,
            0
        );
    }

    #[test]
    fn losing_the_directory_lock_leaves_cloud_key_and_config_unchanged() {
        let (_root, state) = managed_state();
        let config = state.join("config.yaml");
        let original_policy = fs::read(&config).unwrap();
        let key_name = c"openai-cloud-chat.key";
        let original_key = b"unregistered synthetic key file\n";
        let (_, locked_dir) = config_directory(&config).unwrap();
        write_new(&locked_dir, key_name, original_key).unwrap();
        // Another managed operation owns the directory transaction.
        assert_eq!(
            unsafe { libc::flock(locked_dir.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let error = save(&config, &openai("cloud-chat")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&config).unwrap(), original_policy);
        assert_eq!(
            fs::read(state.join("openai-cloud-chat.key")).unwrap(),
            original_key
        );
    }

    #[test]
    fn saving_a_registered_alias_again_keeps_its_key() {
        let (_root, state) = managed_state();
        let config = state.join("config.yaml");
        save(&config, &openai("cloud-chat")).unwrap();
        let mut again = openai("cloud-chat");
        again.api_key = Some(fixture_key("conflicting"));
        assert!(save(&config, &again).is_err());
        assert_eq!(
            fs::read_to_string(state.join("openai-cloud-chat.key")).unwrap(),
            format!("{}\n", fixture_key("initial"))
        );
    }

    #[test]
    fn cloud_route_is_granted_by_name_to_the_setup_client() {
        let (_root, state) = managed_state();
        let config = state.join("config.yaml");
        save(&config, &local("local-chat")).unwrap();
        save(&config, &openai("cloud-chat")).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        let credential = &value["credentials"][0];
        assert_eq!(credential["cloud_allowed"], true);
        let allowed: Vec<_> = credential["allowed_routes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r.as_str())
            .collect();
        let cloud: Vec<_> = value["routes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|route| route["kind"] == "cloud")
            .filter_map(|route| route["name"].as_str())
            .collect();
        // An empty allowed_routes means "every route" and would not reach the cloud.
        assert_eq!(cloud.len(), 1);
        assert!(
            allowed.contains(&cloud[0]),
            "{allowed:?} must name {cloud:?}"
        );
        assert_eq!(allowed.len(), 2);
    }

    #[test]
    fn managed_endpoints_round_trip_and_hand_edits_are_never_rewritten() {
        let (_root, state) = managed_state();
        let config = state.join("config.yaml");
        save(&config, &local("local-chat")).unwrap();
        save(&config, &openai("cloud-chat")).unwrap();
        let listed = list(&config).unwrap();
        let by_alias = |alias: &str| listed.iter().find(|e| e.alias == alias).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(by_alias("local-chat").provider, "local");
        assert_eq!(by_alias("local-chat").lanes, 2);
        assert_eq!(by_alias("cloud-chat").provider, "openai");
        assert_eq!(by_alias("cloud-chat").model, "gpt-4o");
        assert!(listed.iter().all(|e| e.api_key.is_none()));

        // An operator edit makes the file something this flow did not generate.
        let mut edited = fs::read(&config).unwrap();
        edited.extend_from_slice(b"\n");
        fs::write(&config, &edited).unwrap();
        assert!(!available(&config).unwrap());
        assert!(save(&config, &local("another")).is_err());
        assert!(remove(&config, "local-chat").is_err());
        assert_eq!(fs::read(&config).unwrap(), edited);
    }

    #[test]
    fn model_discovery_reads_context_windows_and_drops_unsafe_ids() {
        let listing = json!({"data": [
            {"id": "b-model", "max_model_len": 8192},
            {"id": "a-model", "meta": {"n_ctx": 4096}},
            {"id": "c-model", "context_length": 12},
            {"id": "d-model", "details": {"parameters": {"num_ctx": 65536}}},
            {"id": "a-model", "max_model_len": 999999},
            {"id": " padded "},
            {"id": ""},
            {"id": "bad\nid"},
            {"name": "no-id"}
        ]});
        let models = models_from_json(&listing);
        let summary: Vec<_> = models
            .iter()
            .map(|m| (m["id"].as_str().unwrap(), m["context_limit"].as_u64()))
            .collect();
        // Sorted and deduplicated; out-of-range windows are ignored.
        assert_eq!(
            summary,
            [
                ("a-model", Some(4096)),
                ("b-model", Some(8192)),
                ("c-model", None),
                ("d-model", Some(65536))
            ]
        );
        assert!(models_from_json(&json!({"object": "list"})).is_empty());
    }
}
