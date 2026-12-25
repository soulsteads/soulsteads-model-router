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
    pub(super) base_url: String,
    pub(super) model: String,
    pub(super) context_limit: u32,
}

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
    let key = key.to_str().ok_or_else(|| invalid("Router setup path must be UTF-8"))?;
    let mut routes = Vec::new();
    let mut aliases = serde_json::Map::new();
    let mut allowed_routes = Vec::new();
    let mut allowed_aliases = Vec::new();
    for e in endpoints {
        validate(e)?;
        if aliases.contains_key(&e.alias) { return Err(conflict()); }
        let route = format!("setup-{}", e.alias);
        routes.push(json!({
            "name":route, "kind":"local", "base_url":e.base_url, "model":e.model,
            "safe_concurrency":1, "context_limit":e.context_limit, "adapter_version":"setup-local-text",
            "capabilities":["text"], "streaming":false, "enabled":true
        }));
        aliases.insert(e.alias.clone(), json!({
            "context_limit":e.context_limit, "capabilities":["text"], "streaming":false,
            "routes":[{"route":route, "priority":10}]
        }));
        allowed_routes.push(json!(route));
        allowed_aliases.push(json!(e.alias));
    }
    let value = json!({
        "bind": "127.0.0.1", "listener_mode": "loopback", "port": ROUTER_PORT,
        "credentials": [{"name":"setup-client", "key_file":key, "aliases":allowed_aliases, "allowed_routes":allowed_routes, "class":"interactive", "operator":false}],
        "routes": routes, "aliases": aliases
    });
    let mut bytes = serde_json::to_vec_pretty(&value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn parse_managed(dir: &Path, bytes: &[u8]) -> io::Result<Vec<FirstEndpoint>> {
    if bytes == policy(dir, None)? { return Ok(Vec::new()); }
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| conflict())?;
    let routes = value.get("routes").and_then(|v| v.as_array()).ok_or_else(conflict)?;
    let aliases = value.get("aliases").and_then(|v| v.as_object()).ok_or_else(conflict)?;
    let mut endpoints = Vec::new();
    for route in routes {
        let route_name = route.get("name").and_then(|v| v.as_str()).ok_or_else(conflict)?;
        let alias = aliases.iter().find_map(|(alias, spec)| {
            spec.get("routes")?.as_array()?.iter().any(|r| r.get("route").and_then(|v| v.as_str()) == Some(route_name)).then(|| alias.clone())
        }).ok_or_else(conflict)?;
        endpoints.push(FirstEndpoint {
            alias,
            base_url: route.get("base_url").and_then(|v| v.as_str()).ok_or_else(conflict)?.into(),
            model: route.get("model").and_then(|v| v.as_str()).ok_or_else(conflict)?.into(),
            context_limit: route.get("context_limit").and_then(|v| v.as_u64()).and_then(|v| u32::try_from(v).ok()).ok_or_else(conflict)?,
        });
    }
    // Accept only configs this setup flow generated (including the legacy
    // single local-server route), never arbitrary operator config.
    if bytes == policy_many(dir, &endpoints)? { return Ok(endpoints); }
    if endpoints.len() == 1 {
        let e = &endpoints[0];
        let key = dir.join("client.key");
        let key = key.to_str().ok_or_else(|| invalid("Router setup path must be UTF-8"))?;
        let legacy = json!({
            "bind":"127.0.0.1","listener_mode":"loopback","port":ROUTER_PORT,
            "credentials":[{"name":"setup-client","key_file":key,"aliases":[e.alias],"allowed_routes":["local-server"],"class":"interactive","operator":false}],
            "routes":[{"name":"local-server","kind":"local","base_url":e.base_url,"model":e.model,"safe_concurrency":1,"context_limit":e.context_limit,"adapter_version":"setup-local-text","capabilities":["text"],"streaming":false,"enabled":true}],
            "aliases":{e.alias.clone():{"context_limit":e.context_limit,"capabilities":["text"],"streaming":false,"routes":[{"route":"local-server","priority":10}]}}
        });
        let mut legacy_bytes = serde_json::to_vec_pretty(&legacy)?;
        legacy_bytes.push(b'\n');
        if bytes == legacy_bytes { return Ok(endpoints); }
    }
    Err(conflict())
}

pub(super) fn validate_url(base_url: &str) -> io::Result<()> {
    validate(&FirstEndpoint { alias: "probe".into(), base_url: base_url.into(), model: "probe".into(), context_limit: 4096 })
}

pub(super) fn models_from_json(value: &serde_json::Value) -> Vec<serde_json::Value> {
    fn context(item: &serde_json::Value) -> Option<u64> {
        const KEYS: [&str; 8] = ["max_model_len", "context_length", "context_window", "max_context_length", "max_context_window", "context_limit", "n_ctx", "num_ctx"];
        for key in KEYS {
            if let Some(v) = item.get(key).and_then(|v| v.as_u64()).filter(|v| (256..=2_000_000).contains(v)) { return Some(v); }
        }
        for nested in ["meta", "metadata", "details", "parameters"] {
            if let Some(v) = item.get(nested).and_then(context) { return Some(v); }
        }
        None
    }
    let mut models: Vec<serde_json::Value> = value.get("data").and_then(|v| v.as_array()).map(|items| items.iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(|v| v.as_str())?;
            if id.is_empty() || id.len() > 128 || id.trim() != id || id.chars().any(char::is_control) { return None; }
            Some(json!({"id": id, "context_limit": context(item)}))
        }).collect()).unwrap_or_default();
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
    {
        return Err(invalid(
            "Use a lowercase alias, the exact model ID, and a tested context limit",
        ));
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

pub(super) fn list(config: &Path) -> io::Result<Vec<FirstEndpoint>> {
    let (path, dir) = config_directory(config)?;
    parse_managed(&path, &snapshot(&dir, CONFIG, 65536)?.0)
}

pub(super) fn save(config: &Path, endpoint: &FirstEndpoint) -> io::Result<()> {
    write_managed(config, |endpoints| {
        if endpoints.iter().any(|e| e.alias == endpoint.alias) { return Err(conflict()); }
        endpoints.push(endpoint.clone());
        Ok(())
    })
}

pub(super) fn remove(config: &Path, alias: &str) -> io::Result<()> {
    write_managed(config, |endpoints| {
        let before = endpoints.len();
        endpoints.retain(|e| e.alias != alias);
        if endpoints.len() == before { return Err(conflict()); }
        Ok(())
    })
}

fn write_managed(config: &Path, change: impl FnOnce(&mut Vec<FirstEndpoint>) -> io::Result<()>) -> io::Result<()> {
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
    change(&mut endpoints)?;
    let (_, key) = snapshot(&dir, KEY, 256)?;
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
    Ok(())
}

fn init(path: &Path) -> io::Result<()> {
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
            println!("Usage: soulsteads-router setup init DIR | setup add-endpoint DIR ALIAS BASE_URL MODEL CONTEXT");
            println!("Initialize an empty private Router config, then connect a running model server when ready.");
            Ok(())
        }
        [command, dir] if command == "init" => init(Path::new(dir)),
        [command, dir, alias, base_url, model, context_limit] if command == "add-endpoint" => {
            save(
                &Path::new(dir).join("config.yaml"),
                &FirstEndpoint {
                    alias: alias.clone(),
                    base_url: base_url.clone(),
                    model: model.clone(),
                    context_limit: context_limit
                        .parse()
                        .map_err(|_| invalid("CONTEXT must be a positive tested context limit"))?,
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
