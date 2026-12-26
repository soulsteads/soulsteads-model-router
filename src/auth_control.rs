use super::*;

pub(super) fn initial_auth(policy: &Policy) -> Arc<AuthState> {
    let mut classes = HashMap::new();
    let mut credentials = HashMap::new();
    for item in &policy.credentials {
        let cfg = item.config.clone();
        let class_semaphore = classes
            .entry(cfg.class.clone())
            .or_insert_with(|| Arc::new(Semaphore::new(cfg.max_in_flight)))
            .clone();
        credentials.insert(
            cfg.name.clone(),
            Arc::new(CredentialState {
                rate: Mutex::new(RateState {
                    tokens: cfg.burst as f64,
                    last: Instant::now(),
                }),
                class_semaphore,
                config: cfg,
            }),
        );
    }
    Arc::new(AuthState {
        snapshot: policy.key_snapshot.clone(),
        credentials,
    })
}

pub(super) fn replaced_auth(
    previous: &AuthState,
    configs: Vec<config::Credential>,
    snapshot: Arc<key_manager::AuthSnapshot>,
) -> Arc<AuthState> {
    let mut classes: HashMap<(String, usize), Arc<Semaphore>> = HashMap::new();
    for state in previous.credentials.values() {
        classes
            .entry((state.class.clone(), state.max_in_flight))
            .or_insert_with(|| state.class_semaphore.clone());
    }
    let mut credentials = HashMap::new();
    for cfg in configs {
        let state = match previous.credentials.get(&cfg.name) {
            Some(existing) if existing.config == cfg => existing.clone(),
            _ => {
                let class_semaphore = classes
                    .entry((cfg.class.clone(), cfg.max_in_flight))
                    .or_insert_with(|| Arc::new(Semaphore::new(cfg.max_in_flight)))
                    .clone();
                Arc::new(CredentialState {
                    rate: Mutex::new(RateState {
                        tokens: cfg.burst as f64,
                        last: Instant::now(),
                    }),
                    class_semaphore,
                    config: cfg.clone(),
                })
            }
        };
        credentials.insert(cfg.name.clone(), state);
    }
    Arc::new(AuthState {
        snapshot: Some(snapshot),
        credentials,
    })
}

pub(super) async fn reload_auth(app: &AppState, path: &Path) -> bool {
    let _guard = app.reload_lock.lock().await;
    let runtime = app.current();
    let path = path.to_path_buf();
    let loaded = tokio::task::spawn_blocking(move || {
        key_manager::snapshot(&path).map_err(|error| error.to_string())
    })
    .await;
    let current = runtime.auth.read().unwrap().clone();
    let replacement = match loaded {
        Ok(Ok(keys)) => {
            match config::key_credentials_from_snapshot(&runtime.policy.config, &keys) {
                Ok(credentials) => Some(replaced_auth(&current, credentials, Arc::new(keys))),
                Err(error) => {
                    warn!(error=%error, "key store policy invalid; authentication closed");
                    None
                }
            }
        }
        Ok(Err(error)) => {
            warn!(error=%error, "key store reload failed; authentication closed");
            None
        }
        Err(error) => {
            warn!(error=%error, "key store reload task failed; authentication closed");
            None
        }
    };
    let valid = replacement.is_some();
    *runtime.auth.write().unwrap() = replacement.unwrap_or_else(|| {
        Arc::new(AuthState {
            snapshot: Some(Arc::new(HashMap::new())),
            credentials: current.credentials.clone(),
        })
    });
    valid
}

pub(super) fn bind_auth_control(store: &Path) -> io::Result<(UnixListener, PathBuf)> {
    bind_control_socket(key_manager::control_socket_path(store))
}

pub(super) fn policy_control_path(policy: &Path, store: Option<&Path>) -> PathBuf {
    // A policy may live in a shared/read-only repository directory. With a
    // verifier store, use its existing private, service-writable directory.
    if store.is_none() && policy == Path::new(crate::layout::SYSTEM_CONFIG) {
        // Systemd creates this private runtime directory for the non-root
        // service. Read-only system config does not contain a live socket.
        return PathBuf::from(crate::layout::SYSTEM_CONTROL_SOCKET);
    }
    let mut path = store.unwrap_or(policy).as_os_str().to_os_string();
    path.push(".policy.sock");
    PathBuf::from(path)
}

pub(super) fn bind_policy_control(
    policy: &Path,
    store: Option<&Path>,
) -> io::Result<(UnixListener, PathBuf)> {
    bind_control_socket(policy_control_path(policy, store))
}

/// Validate the actual pathname without binding, connecting, or creating files.
pub(super) fn validate_control_path(socket: &Path) -> io::Result<()> {
    std::os::unix::net::SocketAddr::from_pathname(socket).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Router control socket path is too long or invalid; choose a shorter private configuration or key store path",
        )
    })?;
    Ok(())
}

pub(super) fn validate_control_paths(policy: &Path, store: Option<&Path>) -> io::Result<()> {
    validate_control_path(&policy_control_path(policy, store))?;
    if let Some(store) = store {
        validate_control_path(&key_manager::control_socket_path(store))?;
    }
    Ok(())
}

pub(super) fn bind_control_socket(socket: PathBuf) -> io::Result<(UnixListener, PathBuf)> {
    validate_control_path(&socket)?;
    let parent = socket
        .parent()
        .ok_or_else(|| io::Error::other("control socket needs a parent"))?;
    let parent_meta = fs::symlink_metadata(parent)?;
    if !parent_meta.file_type().is_dir()
        || parent_meta.uid() != unsafe { libc::geteuid() }
        || parent_meta.permissions().mode() & 0o077 != 0
    {
        return Err(io::Error::other(
            "control directory must be owned by the service and private (0700)",
        ));
    }
    match fs::symlink_metadata(&socket) {
        Ok(meta) => {
            if !meta.file_type().is_socket() || meta.uid() != unsafe { libc::geteuid() } {
                return Err(io::Error::other("unsafe existing control socket path"));
            }
            match std::os::unix::net::UnixStream::connect(&socket) {
                Ok(_) => {
                    return Err(io::Error::other("control socket is already active"));
                }
                Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                    fs::remove_file(&socket)?
                }
                Err(error) => return Err(error),
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    // The private parent prevents other users from reaching the socket while
    // its permissions are tightened after bind.
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    Ok((listener, socket))
}

pub(super) fn lock_auth_store(store: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    key_manager::check_private(store)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(store)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::other(
            "key store must be a private regular file (0600)",
        ));
    }
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

pub(super) struct ControlSocketGuard {
    path: PathBuf,
    device: u64,
    inode: u64,
}
impl ControlSocketGuard {
    pub(super) fn new(path: PathBuf) -> io::Result<Self> {
        let meta = fs::symlink_metadata(&path)?;
        if !meta.file_type().is_socket() {
            return Err(io::Error::other("control path is not a socket"));
        }
        Ok(Self {
            path,
            device: meta.dev(),
            inode: meta.ino(),
        })
    }
}
impl Drop for ControlSocketGuard {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.path)
            && meta.file_type().is_socket()
            && meta.dev() == self.device
            && meta.ino() == self.inode
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(super) async fn auth_reload_loop(app: Arc<AppState>, path: PathBuf, listener: UnixListener) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = interval.tick() => { reload_auth(&app, &path).await; }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        // One task serializes timer and control reloads. An
                        // acknowledgment follows the snapshot swap.
                        handle_auth_control(&app, &path, stream).await;
                    }
                    Err(error) => warn!(error=%error, "key store control accept failed"),
                }
            }
        }
    }
}

pub(super) async fn handle_auth_control(app: &AppState, path: &Path, mut stream: UnixStream) {
    let mut command = [0u8; 7];
    let accepted =
        tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut command)).await;
    if !matches!(accepted, Ok(Ok(_))) {
        let _ = stream.write_all(b"no\n").await;
        return;
    }
    if &command == key_manager::ISSUE_COMMAND {
        handle_issue(app, path, stream).await;
        return;
    }
    if command != *b"reload\n" {
        let _ = stream.write_all(b"no\n").await;
        return;
    }
    let response = if reload_auth(app, path).await {
        b"ok\n".as_slice()
    } else {
        b"no\n".as_slice()
    };
    let _ = stream.write_all(response).await;
}

async fn handle_issue(app: &AppState, path: &Path, mut stream: UnixStream) {
    // This is the private administrator socket, not an inference endpoint.
    let result = match stream.peer_cred() {
        Ok(peer) if peer.uid() == unsafe { libc::geteuid() } => {
            match tokio::time::timeout(Duration::from_secs(2), read_issue_policy(&mut stream)).await
            {
                Ok(Ok(policy)) => issue_and_reload(app, path, policy).await,
                _ => Err("invalid key issuance request".into()),
            }
        }
        _ => Err("key issuance requires the service account".into()),
    };
    if let Ok(reply) = serde_json::to_vec(&result)
        && reply.len() <= key_manager::MAX_ISSUE_REPLY
    {
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            stream
                .write_all(&(reply.len() as u32).to_be_bytes())
                .await?;
            stream.write_all(&reply).await
        })
        .await;
    }
}

async fn read_issue_policy(stream: &mut UnixStream) -> io::Result<key_manager::KeyPolicy> {
    let size = stream.read_u32().await? as usize;
    if size == 0 || size > key_manager::MAX_ISSUE_REQUEST {
        return Err(io::Error::other("invalid key issuance request size"));
    }
    let mut request = vec![0; size];
    stream.read_exact(&mut request).await?;
    serde_json::from_slice(&request).map_err(io::Error::other)
}

async fn issue_and_reload(
    app: &AppState,
    path: &Path,
    policy: key_manager::KeyPolicy,
) -> Result<String, String> {
    // Hold the same lock as policy/auth reloads. Validate the uncommitted
    // store with the live route policy, then publish only after commit.
    let _guard = app.reload_lock.lock().await;
    let runtime = app.current();
    let config = runtime.policy.config.clone();
    let path = path.to_path_buf();
    let actor = format!("uid:{}", unsafe { libc::geteuid() });
    let (raw, (keys, credentials)) = tokio::task::spawn_blocking(move || {
        key_manager::issue_transaction(&path, &policy, &actor, |transaction| {
            let keys = key_manager::snapshot_from(transaction)?;
            let credentials = config::key_credentials_from_snapshot(&config, &keys)
                .map_err(|error| io::Error::other(format!("key policy rejected: {error}")))?;
            Ok((keys, credentials))
        })
        .map_err(|error| error.to_string())
    })
    .await
    .map_err(|_| "key issuance task failed; check the store before retrying".to_string())??;
    let previous = runtime.auth.read().unwrap().clone();
    *runtime.auth.write().unwrap() = replaced_auth(&previous, credentials, Arc::new(keys));
    Ok(raw)
}
