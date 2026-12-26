//! Product configuration paths; OS service units and runtime data stay separate.
use std::{
    env,
    path::{Component, Path, PathBuf},
};

pub(crate) const SYSTEM_CONFIG: &str = "/etc/soulsteads/router/config.yaml";
pub(crate) const SYSTEM_CONTROL_SOCKET: &str = "/run/soulsteads-router/config.yaml.policy.sock";

pub(crate) fn user_config_dir(home: &Path) -> Result<PathBuf, String> {
    if !home.is_absolute()
        || home
            .components()
            .any(|c| !matches!(c, Component::RootDir | Component::Normal(_)))
    {
        return Err("HOME must be a normalized absolute path".into());
    }
    Ok(home.join(".soulsteads/router"))
}

pub(crate) fn current_user_config_dir() -> Result<PathBuf, String> {
    let home =
        env::var_os("HOME").ok_or("HOME is required for the default Router configuration")?;
    user_config_dir(Path::new(&home))
}

pub(crate) fn user_policy() -> Result<PathBuf, String> {
    if let Some(path) = env::var_os("SOULSTEADS_ROUTER_CONFIG") {
        return Ok(PathBuf::from(path));
    }
    Ok(current_user_config_dir()?.join("config.yaml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn product_scope_and_separate_system_state() {
        assert_eq!(
            user_config_dir(Path::new("/home/router-user")).unwrap(),
            PathBuf::from("/home/router-user/.soulsteads/router")
        );
        assert!(user_config_dir(Path::new("relative")).is_err());
        assert!(user_config_dir(Path::new("/home/../other")).is_err());
        assert!(SYSTEM_CONFIG.starts_with("/etc/soulsteads/"));
        assert!(SYSTEM_CONTROL_SOCKET.starts_with("/run/"));
    }
}
