use crate::key_manager::{self, AuthSnapshot};
use regex::Regex;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs,
    net::IpAddr,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::Arc,
};
use tokenizers::Tokenizer;

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub bind: IpAddr,
    #[serde(default)]
    pub listener_mode: ListenerMode,
    pub port: u16,
    #[serde(default = "default_refresh")]
    pub refresh_seconds: u64,
    #[serde(default = "default_affinity_lease")]
    pub affinity_lease_seconds: u64,
    #[serde(default)]
    pub codex: CodexConfig,
    #[serde(default)]
    pub copilot: CopilotConfig,
    #[serde(default)]
    pub hindsight: crate::hindsight::Config,
    #[serde(default)]
    pub credentials: Vec<Credential>,
    #[serde(default)]
    pub key_store: Option<String>,
    pub routes: Vec<Route>,
    pub aliases: HashMap<String, Alias>,
    #[serde(default)]
    pub auto_alias: AutoAlias,
    #[serde(default)]
    pub routing_policies: HashMap<String, RoutingPolicy>,
    #[serde(default)]
    pub class_timeout_budgets: HashMap<String, ClassTimeoutBudget>,
    #[serde(default)]
    pub retry_policy: RetryPolicy,
    #[serde(default)]
    pub metadata_matchers: Vec<Matcher>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AutoAlias {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_auto_alias_name")]
    pub name: String,
    #[serde(default = "default_auto_context")]
    pub context_limit: u32,
}
fn default_auto_alias_name() -> String {
    "auto".into()
}
fn default_auto_context() -> u32 {
    32768
}
impl Default for AutoAlias {
    fn default() -> Self {
        Self {
            enabled: false,
            name: default_auto_alias_name(),
            context_limit: default_auto_context(),
        }
    }
}

impl Config {
    pub(crate) fn key_store_path(&self) -> Result<Option<&Path>, String> {
        let path = self.key_store.as_deref().map(Path::new);
        if path.is_some_and(|path| !path.is_absolute() || !self.credentials.is_empty()) {
            return Err("key_store requires an absolute path and no legacy credentials".into());
        }
        Ok(path)
    }
}

/// Deployment boundary. Loopback is explicit; authentication is unchanged.
#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ListenerMode {
    #[default]
    Tailnet,
    Loopback,
}

fn validate_listener(config: &Config) -> Result<(), String> {
    match config.listener_mode {
        ListenerMode::Loopback if config.bind.is_loopback() => Ok(()),
        ListenerMode::Tailnet
            if matches!(config.bind, IpAddr::V4(v) if v.octets()[0] == 100 && (64..=127).contains(&v.octets()[1])) => Ok(()),
        ListenerMode::Loopback => Err("loopback listener mode requires a numeric loopback address".into()),
        ListenerMode::Tailnet => Err("bind must be an explicit Tailnet IPv4 address (or explicitly select listener_mode: loopback)".into()),
    }
}

#[derive(Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CodexConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub alias: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub account_file: Option<String>,
    #[serde(default)]
    pub auth_source: CodexAuthSource,
    #[serde(default)]
    pub cli_auth_file: Option<String>,
    #[serde(default)]
    pub auth_base_url: Option<String>,
    #[serde(default)]
    pub responses_url: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CodexAuthSource {
    #[default]
    Auto,
    CodexCli,
    Managed,
}

impl CodexConfig {
    pub(crate) fn resolved_auth_source(&self) -> Result<CodexAuthSource, String> {
        match self.auth_source {
            CodexAuthSource::Auto => {
                match (self.account_file.is_some(), self.cli_auth_file.is_some()) {
                    (true, false) => Ok(CodexAuthSource::Managed),
                    (false, _) => Ok(CodexAuthSource::CodexCli),
                    (true, true) => Err("Codex auth source/path combination is ambiguous".into()),
                }
            }
            CodexAuthSource::CodexCli if self.account_file.is_none() => {
                Ok(CodexAuthSource::CodexCli)
            }
            CodexAuthSource::Managed
                if self.account_file.is_some() && self.cli_auth_file.is_none() =>
            {
                Ok(CodexAuthSource::Managed)
            }
            _ => Err("Codex auth source/path combination is invalid".into()),
        }
    }

    pub(crate) fn auth_base_url(&self) -> &str {
        self.auth_base_url
            .as_deref()
            .unwrap_or("https://auth.openai.com")
    }

    pub(crate) fn responses_url(&self) -> &str {
        self.responses_url
            .as_deref()
            .unwrap_or("https://chatgpt.com/backend-api/codex/responses")
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        self.validate_pure()?;
        self.validate_account_storage()
    }

    // Configuration shape only: no account-derived filesystem access.
    pub(crate) fn validate_pure(&self) -> Result<(), String> {
        let auth_source = self.resolved_auth_source()?;
        for (name, value) in [
            ("auth_base_url", self.auth_base_url.as_deref()),
            ("responses_url", self.responses_url.as_deref()),
        ] {
            if let Some(value) = value {
                let url =
                    reqwest::Url::parse(value).map_err(|_| format!("invalid Codex {name}"))?;
                if !url.username().is_empty()
                    || url.password().is_some()
                    || url.query().is_some()
                    || url.fragment().is_some()
                {
                    return Err(format!("invalid Codex {name}"));
                }
                let host = url.host_str().unwrap_or_default();
                let ip_host = host.trim_start_matches('[').trim_end_matches(']');
                let loopback = ip_host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback());
                let production = match name {
                    "auth_base_url" => {
                        url.scheme() == "https"
                            && host == "auth.openai.com"
                            && url.port_or_known_default() == Some(443)
                            && (url.path().is_empty() || url.path() == "/")
                    }
                    "responses_url" => {
                        url.scheme() == "https"
                            && host == "chatgpt.com"
                            && url.port_or_known_default() == Some(443)
                            && url.path() == "/backend-api/codex/responses"
                    }
                    _ => false,
                };
                let fixture = url.scheme() == "http" && loopback;
                if !production && !fixture {
                    return Err(format!(
                        "unsafe Codex {name}; use HTTPS or a loopback fixture"
                    ));
                }
            }
        }
        if self.enabled {
            let alias = self
                .alias
                .as_deref()
                .filter(|value| !value.trim().is_empty());
            let model = self
                .model
                .as_deref()
                .filter(|value| !value.trim().is_empty());
            let account_file = self
                .account_file
                .as_deref()
                .filter(|value| !value.trim().is_empty());
            if alias.is_none()
                || model.is_none()
                || (auth_source == CodexAuthSource::Managed && account_file.is_none())
            {
                return Err(
                    "enabled Codex requires alias and model, plus account_file for managed auth"
                        .into(),
                );
            }
            if auth_source == CodexAuthSource::Managed {
                let account_file = std::path::Path::new(account_file.unwrap());
                if !account_file.is_absolute() || account_file.file_name().is_none() {
                    return Err("Codex account_file must be an absolute file path".into());
                }
            }
            if let Some(path) = self
                .cli_auth_file
                .as_deref()
                .filter(|_| auth_source == CodexAuthSource::CodexCli)
            {
                let path = std::path::Path::new(path);
                if !path.is_absolute()
                    || path.file_name().is_none()
                    || path.components().any(|part| {
                        matches!(
                            part,
                            std::path::Component::ParentDir | std::path::Component::CurDir
                        )
                    })
                {
                    return Err(
                        "Codex cli_auth_file must be a normalized absolute file path".into(),
                    );
                }
            }
        }
        if self
            .alias
            .as_deref()
            .is_some_and(|alias| alias.trim().is_empty())
            || self
                .model
                .as_deref()
                .is_some_and(|model| model.trim().is_empty())
        {
            return Err("Codex alias and model must not be empty".into());
        }
        Ok(())
    }
    // Serving retains the storage guard in addition to all pure checks.
    fn validate_account_storage(&self) -> Result<(), String> {
        if self.enabled && self.resolved_auth_source()? == CodexAuthSource::Managed {
            let account_file = Path::new(
                self.account_file
                    .as_deref()
                    .expect("validated managed path"),
            );
            if account_file
                .ancestors()
                .any(|ancestor| ancestor.join(".git").exists())
            {
                return Err("Codex account_file must be outside a Git worktree".into());
            }
        }
        Ok(())
    }
}

fn default_refresh() -> u64 {
    60
}
fn default_affinity_lease() -> u64 {
    900
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct RetryPolicy {
    pub max_attempts: usize,
    pub total_seconds: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 8,
            total_seconds: 1800,
        }
    }
}

impl RetryPolicy {
    pub fn remaining(
        &self,
        budget: Option<&ClassTimeoutBudget>,
        started: std::time::Instant,
    ) -> Option<std::time::Duration> {
        let total = budget.map_or(self.total_seconds, |budget| budget.total_seconds);
        std::time::Duration::from_secs(total)
            .checked_sub(started.elapsed())
            .filter(|remaining| !remaining.is_zero())
    }

    pub fn attempt_timeout(
        &self,
        route_seconds: u64,
        budget: Option<&ClassTimeoutBudget>,
        started: std::time::Instant,
    ) -> Option<std::time::Duration> {
        Some(self.remaining(budget, started)?.min(upstream_timeout(
            route_seconds,
            budget,
            started,
        )?))
    }
}

#[cfg(test)]
mod retry_floor_tests {
    use super::*;

    #[test]
    fn streaming_progress_limits_are_optional_positive_and_bounded() {
        let omitted: ClassTimeoutBudget = serde_json::from_value(serde_json::json!({
            "attempt_seconds": 3, "total_seconds": 4
        }))
        .unwrap();
        assert!(omitted.validate().is_ok());
        let enabled: ClassTimeoutBudget = serde_json::from_value(serde_json::json!({
            "attempt_seconds": 3, "total_seconds": 4,
            "first_output_seconds": 1, "stream_idle_seconds": 2
        }))
        .unwrap();
        assert!(enabled.validate().is_ok());
        for field in ["first_output_seconds", "stream_idle_seconds"] {
            for value in [0, 4] {
                let mut json = serde_json::json!({"attempt_seconds": 3, "total_seconds": 4});
                json[field] = value.into();
                let invalid: ClassTimeoutBudget = serde_json::from_value(json).unwrap();
                assert!(invalid.validate().is_err(), "{field}={value}");
            }
        }
    }

    #[test]
    fn class_retry_floor_is_optional_and_cannot_exceed_total_budget() {
        let defaulted: ClassTimeoutBudget = serde_json::from_value(serde_json::json!({
            "attempt_seconds": 540, "total_seconds": 570
        }))
        .unwrap();
        assert_eq!(defaulted.min_retry_seconds, 0);
        let floor: ClassTimeoutBudget = serde_json::from_value(serde_json::json!({
            "attempt_seconds": 540, "total_seconds": 570, "min_retry_seconds": 120
        }))
        .unwrap();
        assert!(floor.validate().is_ok());
        let invalid: ClassTimeoutBudget = serde_json::from_value(serde_json::json!({
            "attempt_seconds": 540, "total_seconds": 570, "min_retry_seconds": 571
        }))
        .unwrap();
        assert!(invalid.validate().is_err());
        let over_attempt: ClassTimeoutBudget = serde_json::from_value(serde_json::json!({
            "attempt_seconds": 540, "total_seconds": 570, "min_retry_seconds": 541
        }))
        .unwrap();
        assert!(over_attempt.validate().is_err());
    }
}

#[cfg(test)]
mod affinity_default_tests {
    #[test]
    fn profile_affinity_defaults_to_fifteen_minutes() {
        assert_eq!(super::default_affinity_lease(), 900);
    }
}

#[cfg(test)]
mod timeout_budget_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn class_override_extends_one_attempt_but_caps_retry_at_remaining_budget() {
        let budget = ClassTimeoutBudget {
            attempt_seconds: 300,
            total_seconds: 390,
            min_retry_seconds: 0,
            ..Default::default()
        };
        let started = Instant::now();
        assert_eq!(
            upstream_timeout(120, Some(&budget), started),
            Some(Duration::from_secs(300))
        );
        let elapsed = Instant::now() - Duration::from_secs(301);
        assert!(upstream_timeout(120, Some(&budget), elapsed).unwrap() <= Duration::from_secs(89));
        let expired = Instant::now() - Duration::from_secs(391);
        assert_eq!(upstream_timeout(120, Some(&budget), expired), None);
        assert_eq!(
            upstream_timeout(120, None, expired),
            Some(Duration::from_secs(120))
        );
    }

    #[test]
    fn timeout_budget_rejects_zero_and_inverted_or_unbounded_limits() {
        assert!(
            ClassTimeoutBudget {
                attempt_seconds: 0,
                total_seconds: 390,
                min_retry_seconds: 0,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            ClassTimeoutBudget {
                attempt_seconds: 300,
                total_seconds: 299,
                min_retry_seconds: 0,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            ClassTimeoutBudget {
                attempt_seconds: 301,
                total_seconds: 1801,
                min_retry_seconds: 0,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            ClassTimeoutBudget {
                attempt_seconds: 300,
                total_seconds: 390,
                min_retry_seconds: 0,
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
    }
}

#[derive(Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ClassTimeoutBudget {
    pub attempt_seconds: u64,
    pub total_seconds: u64,
    #[serde(default)]
    pub min_retry_seconds: u64,
    #[serde(default)]
    pub first_output_seconds: Option<u64>,
    #[serde(default)]
    pub stream_idle_seconds: Option<u64>,
}

impl ClassTimeoutBudget {
    fn validate(&self) -> Result<(), String> {
        if [self.first_output_seconds, self.stream_idle_seconds]
            .into_iter()
            .flatten()
            .any(|seconds| seconds == 0 || seconds > self.attempt_seconds)
        {
            return Err(
                "invalid streaming progress limit (positive and <= attempt_seconds)".into(),
            );
        }
        if self.attempt_seconds == 0
            || self.attempt_seconds > 1800
            || self.total_seconds < self.attempt_seconds
            || self.total_seconds > 1800
            || self.min_retry_seconds > self.attempt_seconds
        {
            return Err(
                "invalid class timeout budget (attempt 1..1800; total >= attempt and <= 1800)"
                    .into(),
            );
        }
        Ok(())
    }
}

pub fn upstream_timeout(
    route_seconds: u64,
    budget: Option<&ClassTimeoutBudget>,
    started: std::time::Instant,
) -> Option<std::time::Duration> {
    let Some(budget) = budget else {
        return Some(std::time::Duration::from_secs(route_seconds));
    };
    let remaining =
        std::time::Duration::from_secs(budget.total_seconds).checked_sub(started.elapsed())?;
    if remaining.is_zero() {
        return None;
    }
    Some(remaining.min(std::time::Duration::from_secs(budget.attempt_seconds)))
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Credential {
    pub name: String,
    #[serde(default)]
    pub key_file: Option<String>,
    pub aliases: Vec<String>,
    #[serde(default)]
    pub allowed_routes: Vec<String>,
    pub class: String,
    #[serde(default = "default_rpm")]
    pub requests_per_minute: u32,
    #[serde(default = "default_burst")]
    pub burst: u32,
    #[serde(default = "default_inflight")]
    pub max_in_flight: usize,
    #[serde(default)]
    pub operator: bool,
    #[serde(default)]
    pub cloud_allowed: bool,
    #[serde(default)]
    pub agent_affinity: bool,
    #[serde(default)]
    pub expires_at: Option<i64>,
}

impl Credential {
    pub(crate) fn can_use_codex(&self, codex: &CodexConfig) -> bool {
        codex.enabled && self.cloud_allowed
    }
}

fn default_rpm() -> u32 {
    60
}
fn default_burst() -> u32 {
    10
}
fn default_inflight() -> usize {
    2
}

#[derive(Clone, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CopilotAuthSource {
    #[default]
    Managed,
    #[serde(rename = "oauth_token_file")]
    OAuthTokenFile,
}

#[cfg(test)]
mod copilot_auth_source_wire_contract {
    use super::CopilotAuthSource;

    #[test]
    fn documented_oauth_token_file_source_name_deserializes() {
        let source = serde_yaml::from_str::<CopilotAuthSource>("oauth_token_file")
            .expect("the documented read-only source spelling must deserialize");
        assert!(matches!(source, CopilotAuthSource::OAuthTokenFile));
    }
}

#[cfg(test)]
mod copilot_key_policy_contract {
    use super::{Config, key_credentials_from_snapshot};
    use crate::key_manager::{AuthSnapshot, KeyPolicy, SnapshotKey};

    fn config() -> Config {
        serde_json::from_value(serde_json::json!({
            "bind": "100.127.255.254", "port": 4000,
            "refresh_seconds": 30, "affinity_lease_seconds": 300,
            "credentials": [], "routes": [], "aliases": {},
            "copilot": {
                "enabled": true, "auth_source": "oauth_token_file",
                "oauth_token_file": "/synthetic/github-oauth",
                "models": [{"alias": "copilot-test", "model": "synthetic-chat", "endpoint": "chat_completions"}]
            }
        })).unwrap()
    }

    fn snapshot(route: &str) -> AuthSnapshot {
        let policy: KeyPolicy = serde_json::from_value(serde_json::json!({
            "id": "copilot-workload", "aliases": ["copilot-test"],
            "class": "interactive", "requests_per_minute": 60,
            "burst": 10, "max_in_flight": 1, "operator": false,
            "agent_affinity": true, "allowed_routes": [route],
            "cloud_allowed": true
        }))
        .unwrap();
        AuthSnapshot::from([(
            "synthetic-prefix".into(),
            SnapshotKey {
                verifier: "synthetic-verifier".into(),
                policy,
                expires_at: None,
            },
        )])
    }

    #[test]
    fn copilot_scoped_key_snapshot_loads_without_local_alias() {
        let credentials = key_credentials_from_snapshot(&config(), &snapshot("copilot"))
            .expect("Copilot aliases must validate against their native route");
        assert_eq!(credentials.len(), 1);
        assert!(credentials[0].cloud_allowed);
    }

    #[test]
    fn copilot_alias_rejects_other_native_route_without_panicking() {
        assert!(key_credentials_from_snapshot(&config(), &snapshot("codex")).is_err());
    }

    #[test]
    fn copilot_scoped_file_policy_loads_without_local_alias() {
        let directory = tempfile::tempdir().unwrap();
        let key_path = directory.path().join("client-key");
        let config_path = directory.path().join("config.json");
        std::fs::write(&key_path, "synthetic-workload-key-for-native-copilot-only").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let data = serde_json::json!({
            "bind": "100.127.255.254", "port": 4000,
            "refresh_seconds": 30, "affinity_lease_seconds": 300,
            "credentials": [{
                "name": "copilot-file-workload", "key_file": key_path,
                "aliases": ["copilot-test"], "class": "interactive",
                "requests_per_minute": 60, "burst": 10, "max_in_flight": 1,
                "allowed_routes": ["copilot"], "cloud_allowed": true
            }],
            "routes": [], "aliases": {},
            "copilot": {
                "enabled": true, "auth_source": "oauth_token_file",
                "oauth_token_file": "/synthetic/github-oauth",
                "models": [{"alias": "copilot-test", "model": "synthetic-chat", "endpoint": "chat_completions"}]
            }
        });
        std::fs::write(&config_path, serde_json::to_vec(&data).unwrap()).unwrap();
        super::load(&config_path)
            .expect("Copilot-only file policies must load without local aliases");
    }
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CopilotEndpoint {
    ChatCompletions,
    Responses,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CopilotModel {
    pub alias: String,
    pub model: String,
    pub endpoint: CopilotEndpoint,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CopilotConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub auth_source: CopilotAuthSource,
    #[serde(default)]
    pub oauth_token_file: Option<String>,
    #[serde(default)]
    pub managed_auth_file: Option<String>,
    #[serde(default)]
    pub models: Vec<CopilotModel>,
}

impl Default for CopilotConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            auth_source: CopilotAuthSource::Managed,
            oauth_token_file: None,
            managed_auth_file: None,
            models: Vec::new(),
        }
    }
}

impl CopilotConfig {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.enabled && self.models.is_empty() {
            return Err("Copilot requires at least one explicitly configured model".into());
        }
        match self.auth_source {
            CopilotAuthSource::Managed => {
                if self.oauth_token_file.is_some() {
                    return Err(
                        "copilot.oauth_token_file is valid only with oauth_token_file auth_source"
                            .into(),
                    );
                }
                if self
                    .managed_auth_file
                    .as_ref()
                    .is_some_and(|path| !Path::new(path).is_absolute())
                {
                    return Err("copilot.managed_auth_file must be absolute".into());
                }
            }
            CopilotAuthSource::OAuthTokenFile => {
                let Some(path) = self.oauth_token_file.as_ref() else {
                    return Err(
                        "copilot.oauth_token_file is required for oauth_token_file auth_source"
                            .into(),
                    );
                };
                if !Path::new(path).is_absolute() {
                    return Err("copilot.oauth_token_file must be absolute".into());
                }
                if self.managed_auth_file.is_some() {
                    return Err("copilot.managed_auth_file cannot be used with oauth_token_file auth_source".into());
                }
            }
        }
        let mut aliases = HashSet::new();
        for model in &self.models {
            for value in [&model.alias, &model.model] {
                if value.is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
                    return Err(
                        "Copilot aliases and model names must be 1-128 printable characters".into(),
                    );
                }
            }
            if model.alias.trim() != model.alias || model.model.trim() != model.model {
                return Err(
                    "Copilot aliases and model names cannot have surrounding whitespace".into(),
                );
            }
            if !aliases.insert(&model.alias) {
                return Err("Copilot model aliases must be unique".into());
            }
        }
        Ok(())
    }

    pub(crate) fn model_for_alias(&self, alias: &str) -> Option<&CopilotModel> {
        self.models.iter().find(|model| model.alias == alias)
    }
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub name: String,
    pub kind: RouteKind,
    pub base_url: String,
    #[serde(default)]
    pub private_http_ip: Option<std::net::Ipv4Addr>,
    pub model: String,
    #[serde(default)]
    pub physical_route: Option<String>,
    #[serde(default = "default_health_path")]
    pub health_path: String,
    pub safe_concurrency: usize,
    pub context_limit: u32,
    pub adapter_version: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default = "default_true")]
    pub streaming: bool,
    #[serde(default)]
    pub responses_done_tail: bool,
    #[serde(default)]
    pub credential_file: Option<String>,
    #[serde(default)]
    pub disable_thinking: bool,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub enabled: bool,
}
fn default_true() -> bool {
    true
}
fn default_timeout() -> u64 {
    120
}
fn default_health_path() -> String {
    "/health".into()
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RouteKind {
    Local,
    Cloud,
    Headroom,
    Embedding,
    Systemone,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Alias {
    #[serde(default)]
    pub passthrough_route: Option<String>,
    pub context_limit: u32,
    #[serde(default)]
    pub tokenizer: Option<TokenizerSpec>,
    #[serde(default)]
    pub endpoint: Endpoint,
    pub routes: Vec<AliasRoute>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default = "default_true")]
    pub streaming: bool,
}

impl Alias {
    /// Includes enabled fallback entries: an alias can eventually send a request to them.
    pub(crate) fn enabled_routes<'a>(
        &self,
        routes: impl Iterator<Item = &'a Route> + Clone,
    ) -> impl Iterator<Item = &'a Route> {
        self.routes
            .iter()
            .filter(|entry| entry.enabled)
            .filter_map(move |entry| {
                routes
                    .clone()
                    .find(|route| route.enabled && route.name == entry.route)
            })
    }
}

#[derive(Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RoutingPolicy {
    #[serde(default)]
    pub mode: RoutingMode,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub rules: Vec<RoutingRule>,
    #[serde(default)]
    pub decision_model: Option<String>,
    #[serde(default)]
    pub decision_targets: Vec<String>,
    #[serde(default = "default_decision_timeout")]
    pub decision_timeout_seconds: u64,
    #[serde(default)]
    pub decision_prompt: String,
    #[serde(default)]
    pub default_target: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RoutingMode {
    #[default]
    Active,
    Shadow,
}
impl RoutingMode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Shadow => "shadow",
        }
    }
}

// The wire representation is the authority; compiled regex state is derived once.
#[derive(Clone, serde::Serialize)]
pub struct RoutingUserText {
    pub keywords: Vec<String>,
    pub regex: Option<String>,
    pub case_sensitive: bool,
    #[serde(skip)]
    compiled: Regex,
}
impl PartialEq for RoutingUserText {
    fn eq(&self, other: &Self) -> bool {
        self.keywords == other.keywords
            && self.regex == other.regex
            && self.case_sensitive == other.case_sensitive
    }
}
impl Eq for RoutingUserText {}
impl<'de> Deserialize<'de> for RoutingUserText {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            #[serde(default)]
            keywords: Vec<String>,
            #[serde(default)]
            regex: Option<String>,
            #[serde(default)]
            case_sensitive: bool,
        }
        let wire = Wire::deserialize(deserializer)?;
        if wire.regex.is_some() == !wire.keywords.is_empty()
            || wire.keywords.len() > 16
            || wire
                .keywords
                .iter()
                .any(|word| word.is_empty() || word.len() > 128)
            || wire
                .regex
                .as_ref()
                .is_some_and(|pattern| pattern.is_empty() || pattern.len() > 512)
        {
            return Err(serde::de::Error::custom("invalid routing user_text"));
        }
        let pattern = wire.regex.clone().unwrap_or_else(|| {
            wire.keywords
                .iter()
                .map(|word| regex::escape(word))
                .collect::<Vec<_>>()
                .join("|")
        });
        let compiled = regex::RegexBuilder::new(&pattern)
            .case_insensitive(!wire.case_sensitive)
            .size_limit(64 * 1024)
            .dfa_size_limit(64 * 1024)
            .build()
            .map_err(|_| serde::de::Error::custom("invalid routing user_text regex"))?;
        Ok(Self {
            keywords: wire.keywords,
            regex: wire.regex,
            case_sensitive: wire.case_sensitive,
            compiled,
        })
    }
}

fn default_decision_timeout() -> u64 {
    10
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RoutingRule {
    pub id: String,
    pub target: String,
    #[serde(rename = "when")]
    pub predicate: RoutingPredicate,
}

#[derive(Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RoutingPredicate {
    #[serde(default)]
    pub user_text: Option<RoutingUserText>,
    #[serde(default)]
    pub credential_classes: Vec<String>,
    #[serde(default)]
    pub endpoints: Vec<RoutingEndpoint>,
    #[serde(default)]
    pub stream: Option<bool>,
    #[serde(default)]
    pub tools: Option<bool>,
    #[serde(default)]
    pub image: Option<bool>,
    #[serde(default)]
    pub min_input_bytes: Option<usize>,
    #[serde(default)]
    pub max_input_bytes: Option<usize>,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RoutingEndpoint {
    Chat,
    Responses,
}

#[derive(Clone, Copy)]
pub struct RoutingRequestShape<'a> {
    pub user_text: Option<&'a str>,
    pub endpoint: RoutingEndpoint,
    pub stream: bool,
    pub tools: bool,
    pub image: bool,
    pub input_bytes: usize,
}

impl RoutingPredicate {
    pub fn matches(&self, credential_class: &str, request: RoutingRequestShape<'_>) -> bool {
        self.user_text.as_ref().is_none_or(|condition| {
            request
                .user_text
                .is_some_and(|text| condition.compiled.is_match(text))
        }) && (self.credential_classes.is_empty()
            || self
                .credential_classes
                .iter()
                .any(|class| class == credential_class))
            && (self.endpoints.is_empty() || self.endpoints.contains(&request.endpoint))
            && self.stream.is_none_or(|value| value == request.stream)
            && self.tools.is_none_or(|value| value == request.tools)
            && self.image.is_none_or(|value| value == request.image)
            && self
                .min_input_bytes
                .is_none_or(|minimum| request.input_bytes >= minimum)
            && self
                .max_input_bytes
                .is_none_or(|maximum| request.input_bytes <= maximum)
    }

    fn is_empty(&self) -> bool {
        self.user_text.is_none()
            && self.credential_classes.is_empty()
            && self.endpoints.is_empty()
            && self.stream.is_none()
            && self.tools.is_none()
            && self.image.is_none()
            && self.min_input_bytes.is_none()
            && self.max_input_bytes.is_none()
    }
}

impl RoutingPolicy {
    pub fn rule_target(
        &self,
        credential_class: &str,
        request: RoutingRequestShape<'_>,
    ) -> Option<&str> {
        self.rules
            .iter()
            .find(|rule| rule.predicate.matches(credential_class, request))
            .map(|rule| rule.target.as_str())
    }
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TokenizerSpec {
    pub file: String,
    pub sha256: String,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Endpoint {
    #[default]
    Chat,
    Embedding,
    Speech,
    Transcriptions,
    Systemone,
}

impl Endpoint {
    pub(crate) fn is_audio(self) -> bool {
        matches!(self, Self::Speech | Self::Transcriptions)
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Embedding => "embedding",
            Self::Speech => "speech",
            Self::Transcriptions => "transcriptions",
            Self::Systemone => "systemone",
        }
    }
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AliasRoute {
    pub route: String,
    pub priority: u32,
    #[serde(default)]
    pub fallback_only: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Matcher {
    pub id: String,
    pub class: String,
    pub source: MatcherSource,
    pub regex: String,
}
#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MatcherSource {
    UserAgent,
    CredentialName,
}

pub struct LoadedCredential {
    pub config: Credential,
    pub key: Option<Vec<u8>>,
}
pub struct LoadedRoute {
    pub config: Route,
    pub key: Option<Vec<u8>>,
}
pub struct LoadedMatcher {
    pub config: Matcher,
    pub regex: Regex,
}
pub struct Policy {
    pub config: Config,
    pub credentials: Vec<LoadedCredential>,
    pub routes: Vec<LoadedRoute>,
    pub matchers: Vec<LoadedMatcher>,
    pub tokenizers: HashMap<String, Arc<Tokenizer>>,
    pub key_snapshot: Option<Arc<AuthSnapshot>>,
}

pub fn key_credentials_from_snapshot(
    config: &Config,
    keys: &AuthSnapshot,
) -> Result<Vec<Credential>, String> {
    let mut policies: HashMap<String, key_manager::KeyPolicy> = HashMap::new();
    for key in keys.values() {
        match policies.get(&key.policy.id) {
            Some(existing) if existing != &key.policy => {
                return Err("inconsistent key policy versions".into());
            }
            Some(_) => {}
            None => {
                policies.insert(key.policy.id.clone(), key.policy.clone());
            }
        }
    }
    let mut credentials: Vec<_> = policies
        .into_values()
        .map(|policy| Credential {
            name: policy.id,
            key_file: None,
            aliases: policy.aliases,
            allowed_routes: policy.allowed_routes,
            class: policy.class,
            cloud_allowed: policy.cloud_allowed,
            requests_per_minute: policy.requests_per_minute,
            burst: policy.burst,
            max_in_flight: policy.max_in_flight,
            operator: policy.operator,
            agent_affinity: policy.agent_affinity,
            expires_at: policy.expires_at,
        })
        .collect();
    credentials.sort_by(|a, b| a.name.cmp(&b.name));
    let mut class_limits = HashMap::new();
    for credential in &credentials {
        if credential.aliases.iter().any(|alias| {
            !config.aliases.contains_key(alias)
                && !config.routing_policies.contains_key(alias)
                && config.codex.alias.as_deref() != Some(alias.as_str())
                && !config
                    .copilot
                    .models
                    .iter()
                    .any(|model| model.alias == *alias)
        }) {
            return Err(format!("unknown authorized alias for {}", credential.name));
        }
        if !credential.allowed_routes.is_empty() {
            let allowed: HashSet<_> = credential.allowed_routes.iter().collect();
            if allowed.len() != credential.allowed_routes.len()
                || credential.allowed_routes.iter().any(|name| {
                    name != "codex"
                        && name != "copilot"
                        && !config.routes.iter().any(|route| &route.name == name)
                })
                || credential.aliases.iter().any(|name| {
                    if config.codex.alias.as_ref() == Some(name) {
                        return !allowed.contains(&"codex".to_string());
                    }
                    if config
                        .copilot
                        .models
                        .iter()
                        .any(|model| model.alias == *name)
                    {
                        return !allowed.contains(&"copilot".to_string());
                    }
                    if config.routing_policies.contains_key(name) {
                        return false;
                    }
                    !config.aliases[name].routes.iter().any(|entry| {
                        entry.enabled
                            && allowed.contains(&entry.route)
                            && config
                                .routes
                                .iter()
                                .any(|route| route.name == entry.route && route.enabled)
                    })
                })
            {
                return Err(format!("invalid allowed_routes for {}", credential.name));
            }
        }
        if let Some(limit) = class_limits.insert(&credential.class, credential.max_in_flight)
            && limit != credential.max_in_flight
        {
            return Err(format!(
                "inconsistent in-flight limit for class {}",
                credential.class
            ));
        }
    }
    Ok(credentials)
}

fn load_tokenizer(spec: &TokenizerSpec) -> Result<Arc<Tokenizer>, String> {
    let path = Path::new(&spec.file);
    if !path.is_absolute() {
        return Err("tokenizer file must be absolute".into());
    }
    let bytes = fs::read(path).map_err(|e| format!("tokenizer read: {e}"))?;
    if bytes.len() > 40 * 1024 * 1024 || bytes.is_empty() {
        return Err("tokenizer size invalid".into());
    }
    let digest = format!("{:x}", Sha256::digest(&bytes));
    if digest != spec.sha256.to_ascii_lowercase() {
        return Err("tokenizer checksum mismatch".into());
    }
    Tokenizer::from_bytes(bytes)
        .map(Arc::new)
        .map_err(|e| format!("tokenizer parse: {e}"))
}

fn read_key(path: &str) -> Result<Vec<u8>, String> {
    let p = Path::new(path);
    if !p.is_absolute() {
        return Err("credential file must be absolute".into());
    }
    let metadata = fs::metadata(p).map_err(|e| format!("cannot stat credential file: {e}"))?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
        return Err("credential file must be regular and private (mode 0600 or stricter)".into());
    }
    let key = fs::read(p).map_err(|e| format!("cannot read credential file: {e}"))?;
    let key = key.strip_suffix(b"\n").unwrap_or(&key).to_vec();
    if key.len() < 24 || key.len() > 4096 {
        return Err("credential length outside 24..4096".into());
    }
    Ok(key)
}

pub(crate) fn concrete_routing_target(config: &Config, target: &str) -> bool {
    config
        .aliases
        .get(target)
        .is_some_and(|alias| alias.endpoint == Endpoint::Chat && alias.passthrough_route.is_none())
        || config.codex.alias.as_deref() == Some(target)
        || config.copilot.model_for_alias(target).is_some()
}

pub(crate) fn local_routing_judge(config: &Config, model: &str) -> bool {
    config.aliases.get(model).is_some_and(|alias| {
        if alias.endpoint != Endpoint::Chat || alias.passthrough_route.is_some() {
            return false;
        }
        let mut routes = alias.enabled_routes(config.routes.iter()).peekable();
        routes.peek().is_some()
            && routes.all(|route| matches!(route.kind, RouteKind::Local | RouteKind::Headroom))
    })
}

pub(crate) fn validate_routing_policies(
    config: &Config,
    alias_name_re: &Regex,
) -> Result<(), String> {
    if config.routing_policies.len() > 128 {
        return Err("too many routing policies".into());
    }
    validate_routing_entries(
        config,
        alias_name_re,
        config
            .routing_policies
            .iter()
            .map(|(name, policy)| (name.as_str(), policy)),
    )
}

const ALIAS_NAME_PATTERN: &str = "^[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}$";

pub(crate) fn validate_routing_draft(
    config: &Config,
    name: &str,
    policy: &RoutingPolicy,
) -> Result<(), String> {
    let name_re = Regex::new(ALIAS_NAME_PATTERN).expect("fixed alias pattern");
    if !name_re.is_match(name) {
        return Err("Invalid virtual alias. Use 1–64 letters, digits, dots, dashes or underscores; start with a letter or digit.".into());
    }
    if config.routing_policies.len() >= 128 && !config.routing_policies.contains_key(name) {
        return Err("Too many routing policies.".into());
    }
    validate_routing_entries(config, &name_re, [(name, policy)])
}

fn validate_routing_entries<'a>(
    config: &Config,
    alias_name_re: &Regex,
    entries: impl IntoIterator<Item = (&'a str, &'a RoutingPolicy)>,
) -> Result<(), String> {
    for (name, policy) in entries {
        if (policy.mode == RoutingMode::Shadow && policy.default_target.is_none())
            || policy.version.as_ref().is_some_and(|version| {
                version.is_empty()
                    || version.len() > 64
                    || !version
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
        {
            return Err("invalid routing mode or version".into());
        }
        let decision_targets: HashSet<_> = policy.decision_targets.iter().collect();
        if policy.rules.len() > 128
            || policy.decision_targets.len() > 16
            || decision_targets.len() != policy.decision_targets.len()
            || policy.decision_prompt.len() > 4096
            || !(1..=30).contains(&policy.decision_timeout_seconds)
            || policy
                .decision_targets
                .iter()
                .any(|target| !concrete_routing_target(config, target))
            || (policy.decision_model.is_some() && policy.decision_targets.is_empty())
            || (policy.decision_model.is_none()
                && (!policy.decision_targets.is_empty()
                    || !policy.decision_prompt.is_empty()
                    || policy.decision_timeout_seconds != default_decision_timeout()))
        {
            return Err(format!("invalid decision settings in {name}"));
        }
        if !alias_name_re.is_match(name)
            || config.aliases.contains_key(name)
            || config.codex.alias.as_deref() == Some(name)
            || config.copilot.model_for_alias(name).is_some()
        {
            return Err(format!("invalid virtual routing alias {name}"));
        }
        if policy.rules.is_empty()
            && policy.decision_model.is_none()
            && policy.default_target.is_none()
        {
            return Err(format!("routing policy {name} has no selection"));
        }
        let mut ids = HashSet::new();
        for rule in &policy.rules {
            if rule.id.is_empty()
                || rule.id.len() > 64
                || rule.id.chars().any(char::is_control)
                || !ids.insert(&rule.id)
                || rule.predicate.is_empty()
                || rule.predicate.credential_classes.len() > 64
                || rule.predicate.credential_classes.iter().any(|class| {
                    class.is_empty() || class.len() > 128 || class.chars().any(char::is_control)
                })
                || rule.predicate.endpoints.len() > 2
                || rule
                    .predicate
                    .min_input_bytes
                    .is_some_and(|n| n > 8 * 1024 * 1024)
                || rule
                    .predicate
                    .max_input_bytes
                    .is_some_and(|n| n > 8 * 1024 * 1024)
                || rule
                    .predicate
                    .min_input_bytes
                    .zip(rule.predicate.max_input_bytes)
                    .is_some_and(|(minimum, maximum)| minimum > maximum)
                || !concrete_routing_target(config, &rule.target)
            {
                return Err(format!("invalid routing rule in {name}"));
            }
        }
        if let Some(target) = &policy.default_target
            && !concrete_routing_target(config, target)
        {
            return Err(format!("invalid routing default target in {name}"));
        }
        if let Some(decision_model) = &policy.decision_model
            && !local_routing_judge(config, decision_model)
        {
            return Err(format!(
                "decision model for {name} must be a managed local chat alias"
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_provider_identity(config: &Config) -> Result<(), String> {
    config.codex.validate()?;
    validate_provider_aliases(config)
}

// Offline validates the same provider shape and identities without storage probes.
pub(crate) fn validate_provider_config_pure(config: &Config) -> Result<(), String> {
    config.codex.validate_pure()?;
    validate_provider_aliases(config)
}

fn validate_provider_aliases(config: &Config) -> Result<(), String> {
    config.copilot.validate()?;
    config.hindsight.validate()?;
    if config
        .codex
        .alias
        .as_ref()
        .is_some_and(|name| config.aliases.contains_key(name))
        || config.copilot.models.iter().any(|model| {
            config.aliases.contains_key(&model.alias)
                || config.codex.alias.as_ref() == Some(&model.alias)
        })
        || (config.codex.enabled && config.routes.iter().any(|route| route.name == "codex"))
        || (config.copilot.enabled && config.routes.iter().any(|route| route.name == "copilot"))
    {
        return Err("Cloud provider alias and route identity must be exclusive".into());
    }
    Ok(())
}

pub fn load(path: &Path) -> Result<Policy, String> {
    load_parsed(read(path)?)
}

pub(crate) fn read(path: &Path) -> Result<Config, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("config read: {e}"))?;
    serde_yaml::from_str(&text).map_err(|e| format!("config parse: {e}"))
}

pub(crate) fn load_parsed(mut config: Config) -> Result<Policy, String> {
    if config.auto_alias.enabled && !config.aliases.contains_key(&config.auto_alias.name) {
        let context = config.auto_alias.context_limit;
        // Cloud routes bill per request, so they are never picked implicitly:
        // route to them only through an alias that names them.
        let mut fitting: Vec<_> = config
            .routes
            .iter()
            .filter(|route| {
                route.enabled
                    && route.context_limit >= context
                    && !matches!(
                        route.kind,
                        RouteKind::Embedding | RouteKind::Systemone | RouteKind::Cloud
                    )
            })
            .collect();
        fitting.sort_by_key(|route| std::cmp::Reverse(route.safe_concurrency));
        // An alias may only stream when every one of its routes can.
        let streaming = fitting.iter().all(|route| route.streaming);
        // Every route is a primary at the same priority, so selection balances
        // across them by live occupancy and a failed attempt retries on the others.
        let routes: Vec<AliasRoute> = fitting
            .into_iter()
            .map(|route| AliasRoute {
                route: route.name.clone(),
                priority: 10,
                fallback_only: false,
                enabled: true,
            })
            .collect();
        if routes.is_empty() {
            return Err("auto_alias enabled but no route fits its context_limit".into());
        }
        config.aliases.insert(
            config.auto_alias.name.clone(),
            Alias {
                passthrough_route: None,
                context_limit: context,
                tokenizer: None,
                endpoint: Endpoint::default(),
                routes,
                capabilities: vec!["text".into()],
                streaming,
            },
        );
    }
    validate_provider_identity(&config)?;
    let key_snapshot = if let Some(path) = config.key_store_path()? {
        let keys =
            key_manager::snapshot(path).map_err(|e| format!("key store unavailable: {e}"))?;
        if keys.is_empty() {
            return Err("key store has no active credentials".into());
        }
        config.credentials = key_credentials_from_snapshot(&config, &keys)?;
        Some(Arc::new(keys))
    } else {
        None
    };
    if config.retry_policy.max_attempts == 0
        || config.retry_policy.max_attempts > 16
        || config.retry_policy.total_seconds == 0
        || config.retry_policy.total_seconds > 1800
    {
        return Err("invalid retry policy (max_attempts 1..16; total_seconds 1..1800)".into());
    }
    for (class, budget) in &config.class_timeout_budgets {
        budget.validate()?;
        if !config
            .credentials
            .iter()
            .any(|credential| &credential.class == class)
        {
            return Err(format!(
                "timeout budget for unknown credential class {class}"
            ));
        }
    }
    if config.port == 4001
        || config.refresh_seconds < 30
        || config.refresh_seconds > 3600
        || config.affinity_lease_seconds == 0
        || config.affinity_lease_seconds > 3600
    {
        return Err("port 4001 is reserved for incumbent; refresh_seconds must be 30..3600 and affinity_lease_seconds 1..3600".into());
    }
    validate_listener(&config)?;
    let route_name_re = Regex::new("^[a-z0-9][a-z0-9_-]{0,63}$").unwrap();
    let mut route_names = HashSet::new();
    for route in &config.routes {
        if !route_name_re.is_match(&route.name) {
            return Err("invalid route name".into());
        }
        if !route_names.insert(route.name.as_str()) {
            return Err(format!("duplicate route {}", route.name));
        }
        if route.safe_concurrency == 0
            || route.safe_concurrency > 64
            || route.context_limit == 0
            || route.timeout_seconds < 1
            || route.timeout_seconds > 1800
        {
            return Err(format!("invalid limits on route {}", route.name));
        }
        if route.adapter_version.trim().is_empty() {
            return Err(format!("missing adapter version on route {}", route.name));
        }
        if !route.health_path.starts_with('/')
            || route.health_path.starts_with("//")
            || route.health_path.contains('?')
            || route.health_path.contains('#')
            || route.health_path.len() > 100
        {
            return Err(format!("invalid health path on route {}", route.name));
        }
        let url = reqwest::Url::parse(&route.base_url)
            .map_err(|_| format!("invalid URL on route {}", route.name))?;
        if url.username() != ""
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.path().ends_with("/v1")
        {
            return Err(format!("unsafe URL on route {}", route.name));
        }
        if route.kind == RouteKind::Systemone {
            validate_systemone_route(route, &url)?;
            continue;
        }
        if route.kind == RouteKind::Cloud {
            if route.base_url != "https://api.openai.com/v1"
                || route.private_http_ip.is_some()
                || route.physical_route.is_some()
                || route.disable_thinking
                || route.responses_done_tail
                || route
                    .credential_file
                    .as_deref()
                    .is_none_or(|path| !Path::new(path).is_absolute())
                || route.model.trim().is_empty()
                || route.model.len() > 128
                || route.model.chars().any(char::is_control)
                || !route.capabilities.iter().all(|c| {
                    matches!(
                        c.as_str(),
                        "text"
                            | "image"
                            | "tools"
                            | "json_schema"
                            | "json_object"
                            | "responses"
                            | "responses_json_schema"
                            | "responses_json_object"
                    )
                })
            {
                return Err(format!(
                    "cloud route {} must be OpenAI https://api.openai.com/v1 with an absolute private credential_file",
                    route.name
                ));
            }
            continue;
        }
        if url.scheme() != "http" || route.private_http_ip.is_some() {
            return Err(format!("unsafe URL on route {}", route.name));
        }
        let host = url.host_str().ok_or("missing route host")?;
        let ip: IpAddr = host
            .parse()
            .map_err(|_| format!("route {} must use a fixed IP", route.name))?;
        if route.kind == RouteKind::Headroom && !ip.is_loopback() {
            return Err(format!("Headroom route {} must be loopback", route.name));
        }
        if route.kind != RouteKind::Headroom
            && !ip.is_loopback()
            && !matches!(ip, IpAddr::V4(v) if v.octets()[0] == 100 && v.octets()[1] >= 64 && v.octets()[1] <= 127)
        {
            return Err(format!("route {} must be loopback or Tailnet", route.name));
        }
        if !route.capabilities.iter().all(|c| {
            c == "text"
                || c == "image"
                || c == "tools"
                || c == "json_schema"
                || c == "json_object"
                || c == "responses"
                || c == "responses_json_schema"
                || c == "responses_json_object"
                || c == crate::embedding_audio::CAPABILITY
        }) || (route.kind == RouteKind::Embedding
            && route
                .capabilities
                .iter()
                .any(|c| c != "text" && c != crate::embedding_audio::CAPABILITY))
            || (route
                .capabilities
                .iter()
                .any(|c| c == crate::embedding_audio::CAPABILITY)
                && (route.kind != RouteKind::Embedding || !ip.is_loopback()))
            || (route.responses_done_tail
                && (!route.streaming || !route.capabilities.iter().any(|c| c == "responses")))
        {
            return Err(format!(
                "route {} has an unsupported capability",
                route.name
            ));
        }
    }
    for route in &config.routes {
        match (route.kind, route.physical_route.as_deref()) {
            (RouteKind::Headroom, Some(name)) => {
                if route.health_path != "/healthz" {
                    return Err(format!("Headroom route {} must use /healthz", route.name));
                }
                let physical = config
                    .routes
                    .iter()
                    .find(|candidate| candidate.name == name)
                    .ok_or_else(|| format!("unknown physical route for {}", route.name))?;
                if physical.kind != RouteKind::Local
                    || !physical.enabled
                    || physical.model != route.model
                    || physical.safe_concurrency != route.safe_concurrency
                    || physical.context_limit < route.context_limit
                    || (route.streaming && !physical.streaming)
                    || route.disable_thinking != physical.disable_thinking
                    || !route
                        .capabilities
                        .iter()
                        .all(|capability| physical.capabilities.contains(capability))
                {
                    return Err(format!("incompatible physical route for {}", route.name));
                }
                // Tools and structured output require serving fixtures. Image
                // forwarding requires separate adapter and physical-route evidence.
            }
            (RouteKind::Headroom, None) => {
                return Err(format!(
                    "Headroom route {} needs physical_route",
                    route.name
                ));
            }
            (_, Some(_)) => {
                return Err(format!(
                    "physical_route is only valid for Headroom route {}",
                    route.name
                ));
            }
            (_, None) => {}
        }
    }
    let alias_name_re = Regex::new(ALIAS_NAME_PATTERN).unwrap();
    for (name, alias) in &config.aliases {
        if !alias_name_re.is_match(name) {
            return Err("invalid alias name".into());
        }
        if alias.context_limit == 0
            || alias.routes.is_empty()
            || !alias.capabilities.iter().all(|c| {
                c == "text"
                    || c == "image"
                    || c == "tools"
                    || c == "json_schema"
                    || c == "json_object"
                    || c == "responses"
                    || c == "responses_json_schema"
                    || c == "responses_json_object"
                    || c == crate::embedding_audio::CAPABILITY
            })
            || (alias.endpoint == Endpoint::Embedding
                && alias
                    .capabilities
                    .iter()
                    .any(|c| c != "text" && c != crate::embedding_audio::CAPABILITY))
        {
            return Err(format!("invalid alias {name}"));
        }
        if alias
            .capabilities
            .iter()
            .any(|c| c == crate::embedding_audio::CAPABILITY)
            && (alias.endpoint != Endpoint::Embedding
                || alias.passthrough_route.is_some()
                || alias.routes.iter().filter(|entry| entry.enabled).count() != 1)
        {
            return Err(format!(
                "audio embedding alias {name} requires one managed embedding route"
            ));
        }
        if alias.endpoint.is_audio()
            && (alias.streaming
                || alias.passthrough_route.is_some()
                || alias.routes.iter().filter(|entry| entry.enabled).count() != 1)
        {
            return Err(format!(
                "audio alias {name} requires one managed non-streaming route"
            ));
        }
        if alias.endpoint == Endpoint::Systemone
            && (alias.streaming
                || alias.passthrough_route.is_some()
                || !alias.capabilities.is_empty()
                || alias.context_limit > crate::systemone::MAX_REQUEST_BYTES as u32
                || alias.routes.len() != 1
                || !alias.routes[0].enabled
                || alias.routes[0].fallback_only)
        {
            return Err(format!(
                "System One alias {name} requires one managed non-streaming route without fallback"
            ));
        }
        if let Some(target) = &alias.passthrough_route {
            let matching: Vec<_> = alias.routes.iter().filter(|e| e.enabled).collect();
            let route = config
                .routes
                .iter()
                .find(|r| &r.name == target)
                .ok_or_else(|| format!("unknown passthrough route in alias {name}"))?;
            if route.kind == RouteKind::Cloud {
                return Err(format!("cloud passthrough is unsupported in alias {name}"));
            }
            if matching.len() != 1
                || &matching[0].route != target
                || matching[0].fallback_only
                || !route.enabled
                || (alias.endpoint == Endpoint::Embedding) != (route.kind == RouteKind::Embedding)
            {
                return Err(format!(
                    "passthrough requires one enabled compatible pinned route in alias {name}"
                ));
            }
        }
        let mut seen = HashSet::new();
        let mut enabled = false;
        let mut full_capability_route = false;
        for entry in &alias.routes {
            if !seen.insert(&entry.route) {
                return Err(format!("duplicate route in alias {name}"));
            }
            let route = config
                .routes
                .iter()
                .find(|r| r.name == entry.route)
                .ok_or_else(|| format!("unknown route in alias {name}"))?;
            if entry.enabled && route.enabled {
                enabled = true;
                if alias
                    .capabilities
                    .iter()
                    .all(|capability| route.capabilities.contains(capability))
                {
                    full_capability_route = true;
                }
            }
            if alias.endpoint.is_audio()
                && (route.kind != RouteKind::Local
                    || !reqwest::Url::parse(&route.base_url)
                        .ok()
                        .and_then(|url| {
                            url.host_str()?
                                .trim_matches(['[', ']'])
                                .parse::<std::net::IpAddr>()
                                .ok()
                        })
                        .is_some_and(|ip| ip.is_loopback()))
            {
                return Err(format!(
                    "audio alias {name} requires a loopback local route"
                ));
            }
            if alias.context_limit > route.context_limit
                || alias.streaming && !route.streaming
                || (alias.endpoint == Endpoint::Embedding) != (route.kind == RouteKind::Embedding)
                || (alias.endpoint == Endpoint::Systemone) != (route.kind == RouteKind::Systemone)
            {
                return Err(format!("alias/route incompatible: {name}/{}", route.name));
            }
        }
        if !enabled || !full_capability_route {
            return Err(format!(
                "alias {name} has no enabled route covering its full capabilities"
            ));
        }
    }
    validate_routing_policies(&config, &alias_name_re)?;
    let mut tokenizers = HashMap::new();
    let mut tokenizer_cache: HashMap<String, Arc<Tokenizer>> = HashMap::new();
    for (name, alias) in &config.aliases {
        if let Some(spec) = &alias.tokenizer {
            if alias.endpoint != Endpoint::Chat {
                return Err(format!("tokenizer only supported for chat alias {name}"));
            }
            let key = format!("{}:{}", spec.file, spec.sha256);
            let tokenizer = if let Some(cached) = tokenizer_cache.get(&key) {
                cached.clone()
            } else {
                let loaded = load_tokenizer(spec)?;
                tokenizer_cache.insert(key, loaded.clone());
                loaded
            };
            tokenizers.insert(name.clone(), tokenizer);
        }
    }
    let mut credential_names = HashSet::new();
    let mut class_limits = HashMap::new();
    let mut credentials = Vec::new();
    for credential in &config.credentials {
        if !credential_names.insert(credential.name.as_str())
            || (config.key_store.is_none() && credential.key_file.is_none())
            || credential.class.is_empty()
            || credential.requests_per_minute == 0
            || credential.burst == 0
            || credential.max_in_flight == 0
        {
            return Err("invalid credential".into());
        }
        if credential.aliases.iter().any(|a| {
            !config.aliases.contains_key(a)
                && !config.routing_policies.contains_key(a)
                && config.codex.alias.as_ref() != Some(a)
                && !config.copilot.models.iter().any(|model| &model.alias == a)
        }) {
            return Err(format!("unknown authorized alias for {}", credential.name));
        }
        if !credential.allowed_routes.is_empty() {
            let allowed: HashSet<_> = credential.allowed_routes.iter().collect();
            if allowed.len() != credential.allowed_routes.len()
                || credential.allowed_routes.iter().any(|name| {
                    name != "codex"
                        && name != "copilot"
                        && !config.routes.iter().any(|route| &route.name == name)
                })
                || credential.aliases.iter().any(|name| {
                    if config.codex.alias.as_ref() == Some(name) {
                        return !allowed.contains(&"codex".to_string());
                    }
                    if config
                        .copilot
                        .models
                        .iter()
                        .any(|model| model.alias == *name)
                    {
                        return !allowed.contains(&"copilot".to_string());
                    }
                    if config.routing_policies.contains_key(name) {
                        return false;
                    }
                    !config.aliases[name].routes.iter().any(|entry| {
                        entry.enabled
                            && allowed.contains(&entry.route)
                            && config
                                .routes
                                .iter()
                                .any(|route| route.name == entry.route && route.enabled)
                    })
                })
            {
                return Err(format!("invalid allowed_routes for {}", credential.name));
            }
        }
        if let Some(limit) = class_limits.insert(credential.class.clone(), credential.max_in_flight)
            && limit != credential.max_in_flight
        {
            return Err(format!(
                "inconsistent in-flight limit for class {}",
                credential.class
            ));
        }
        credentials.push(LoadedCredential {
            config: credential.clone(),
            key: credential.key_file.as_deref().map(read_key).transpose()?,
        });
    }
    if credentials.is_empty() {
        return Err("no credentials".into());
    }
    for i in 0..credentials.len() {
        for j in i + 1..credentials.len() {
            if credentials[i].key.is_some() && credentials[i].key == credentials[j].key {
                return Err("duplicate credential material".into());
            }
        }
    }
    let mut routes = Vec::new();
    for route in &config.routes {
        let key = route
            .credential_file
            .as_ref()
            .map(|path| read_key(path))
            .transpose()?;
        if route.kind == RouteKind::Systemone
            && key
                .as_ref()
                .is_some_and(|bytes| !bytes.iter().all(u8::is_ascii_graphic))
        {
            return Err(format!(
                "invalid System One provider credential for {}",
                route.name
            ));
        }
        routes.push(LoadedRoute {
            config: route.clone(),
            key,
        });
    }
    let mut matchers = Vec::new();
    for matcher in &config.metadata_matchers {
        if matcher.regex.len() > 256 || !config.credentials.iter().any(|c| c.class == matcher.class)
        {
            return Err(format!("invalid matcher {}", matcher.id));
        }
        matchers.push(LoadedMatcher {
            config: matcher.clone(),
            regex: Regex::new(&matcher.regex).map_err(|e| format!("regex: {e}"))?,
        });
    }
    Ok(Policy {
        config,
        credentials,
        routes,
        matchers,
        tokenizers,
        key_snapshot,
    })
}

fn validate_systemone_route(route: &Route, url: &reqwest::Url) -> Result<(), String> {
    let approved_dest = match (url.scheme(), route.private_http_ip, url.host_str()) {
        ("https", None, Some(_)) => true,
        ("http", Some(ip), Some(host)) => {
            let [first, second, ..] = ip.octets();
            let private = ip.is_private()
                || ip.is_loopback()
                || (first == 100 && (64..=127).contains(&second));
            private
                && route.credential_file.is_none()
                && host
                    .trim_matches(['[', ']'])
                    .parse::<IpAddr>()
                    .ok()
                    .is_none_or(|host_ip| host_ip == IpAddr::V4(ip))
        }
        _ => false,
    };
    if !approved_dest {
        return Err(format!(
            "System One route {} requires HTTPS or an explicit private HTTP IPv4 pin without credentials",
            route.name
        ));
    }
    if route.streaming
        || route.responses_done_tail
        || route.disable_thinking
        || route.physical_route.is_some()
        || !route.capabilities.is_empty()
        || route.context_limit > crate::systemone::MAX_REQUEST_BYTES as u32
        || route.model.trim().is_empty()
        || route.model.len() > 128
        || route.model.chars().any(char::is_control)
    {
        return Err(format!("invalid System One route {}", route.name));
    }
    Ok(())
}

#[cfg(test)]
mod copilot_config_tdd_tests {
    use super::*;

    #[test]
    fn copilot_auth_sources_are_disjoint_and_aliases_are_unique() {
        let managed_with_external = CopilotConfig {
            enabled: false,
            auth_source: CopilotAuthSource::Managed,
            oauth_token_file: Some("/synthetic/oauth-token".into()),
            managed_auth_file: None,
            models: Vec::new(),
        };
        assert!(managed_with_external.validate().is_err());

        let read_only_with_managed = CopilotConfig {
            enabled: false,
            auth_source: CopilotAuthSource::OAuthTokenFile,
            oauth_token_file: Some("/synthetic/oauth-token".into()),
            managed_auth_file: Some("/synthetic/managed-auth.json".into()),
            models: Vec::new(),
        };
        assert!(read_only_with_managed.validate().is_err());

        let duplicate_aliases = CopilotConfig {
            enabled: true,
            auth_source: CopilotAuthSource::Managed,
            oauth_token_file: None,
            managed_auth_file: None,
            models: vec![
                CopilotModel {
                    alias: "same-alias".into(),
                    model: "first-model".into(),
                    endpoint: CopilotEndpoint::ChatCompletions,
                },
                CopilotModel {
                    alias: "same-alias".into(),
                    model: "second-model".into(),
                    endpoint: CopilotEndpoint::Responses,
                },
            ],
        };
        assert!(duplicate_aliases.validate().is_err());
    }

    #[test]
    fn native_copilot_configuration_is_a_first_class_config_section() {
        let yaml = r#"
bind: 127.0.0.1
port: 8080
routes: []
aliases: {}
copilot:
  enabled: true
  auth_source: managed
  models:
    - alias: copilot-haiku
      model: claude-haiku-5.5
      endpoint: chat_completions
"#;
        let parsed = serde_yaml::from_str::<Config>(yaml);
        assert!(parsed.is_ok(), "Copilot config must parse");
    }
}

#[cfg(test)]
mod routing_policy_tdd_tests {
    use super::Config;

    #[test]
    fn decision_model_has_an_explicit_bounded_target_set() {
        let parsed = serde_json::from_value::<super::RoutingPolicy>(serde_json::json!({
            "decision_model": "local-judge",
            "decision_targets": ["local-small", "cloud-large"],
            "decision_timeout_seconds": 2,
            "decision_prompt": "Prefer local for simple questions."
        }));
        assert!(parsed.is_ok(), "bounded decision configuration must parse");
    }

    #[test]
    fn decision_configuration_rejects_missing_targets_and_orphan_settings() {
        let base: Config = serde_json::from_value(serde_json::json!({
            "bind":"100.127.255.254", "port":4000, "routes":[], "aliases": {
                "judge": {"context_limit":1000,"routes":[],"capabilities":["text"]}
            }
        }))
        .unwrap();
        let name_re = regex::Regex::new("^[a-z]+$").unwrap();
        for value in [
            serde_json::json!({"decision_model":"judge"}),
            serde_json::json!({"default_target":"judge","decision_targets":["judge"]}),
            serde_json::json!({"decision_model":"judge","decision_targets":["judge"],"decision_timeout_seconds":0}),
            serde_json::json!({"decision_model":"judge","decision_targets":["judge","judge"]}),
        ] {
            let mut config = base.clone();
            config
                .routing_policies
                .insert("smart".into(), serde_json::from_value(value).unwrap());
            assert!(super::validate_routing_policies(&config, &name_re).is_err());
        }
    }

    #[test]
    fn routing_policy_virtual_alias_accepts_an_ordered_local_target_rule() {
        let config = serde_yaml::from_str::<Config>(
            r#"
bind: 100.127.255.254
port: 4000
credentials: []
routes: []
aliases: {}
routing_policies:
  smart:
    rules:
      - id: local-small
        target: local-small
        when:
          credential_classes: [interactive]
          endpoints: [chat]
"#,
        );
        assert!(
            config.is_ok(),
            "routing policies must be part of the policy schema"
        );
    }

    #[test]
    fn routing_policy_uses_first_matching_rule_and_all_predicates() {
        let policy: super::RoutingPolicy = serde_yaml::from_str(
            r#"
rules:
  - id: local-stream
    target: local-small
    when:
      credential_classes: [interactive]
      endpoints: [chat]
      stream: true
      max_input_bytes: 100
  - id: cloud-fallback
    target: cloud
    when:
      credential_classes: [interactive]
      endpoints: [chat]
"#,
        )
        .unwrap();
        let stream = super::RoutingRequestShape {
            user_text: None,
            endpoint: super::RoutingEndpoint::Chat,
            stream: true,
            tools: false,
            image: false,
            input_bytes: 100,
        };
        assert_eq!(
            policy.rule_target("interactive", stream),
            Some("local-small")
        );
        assert_eq!(
            policy.rule_target(
                "interactive",
                super::RoutingRequestShape {
                    stream: false,
                    ..stream
                }
            ),
            Some("cloud")
        );
        assert_eq!(policy.rule_target("batch", stream), None);
    }
}

#[cfg(test)]
mod listener_tests {
    use super::*;
    #[test]
    fn loopback_requires_explicit_mode_and_never_accepts_nonlocal_addresses() {
        let mut config: Config = serde_json::from_value(serde_json::json!({
            "bind":"127.0.0.1", "port":8080, "routes":[], "aliases":{}
        }))
        .unwrap();
        assert!(validate_listener(&config).is_err());
        config.listener_mode = ListenerMode::Loopback;
        for address in ["127.0.0.1", "::1"] {
            config.bind = address.parse().unwrap();
            assert!(validate_listener(&config).is_ok());
        }
        for address in ["0.0.0.0", "::", "192.0.2.10", "100.127.255.254"] {
            config.bind = address.parse().unwrap();
            assert!(validate_listener(&config).is_err());
        }
        config.listener_mode = ListenerMode::Tailnet;
        assert!(validate_listener(&config).is_ok());
    }
}

#[cfg(test)]
mod cloud_policy_tests {
    use super::*;
    use serde_json::json;

    fn fixture(root: &Path) -> Config {
        let key = root.join("synthetic.key");
        fs::write(&key, b"synthetic-config-test-credential").unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        serde_json::from_value(json!({
            "bind":"127.0.0.1","listener_mode":"loopback","port":4000,
            "routes":[
                {"name":"local","kind":"local","base_url":"http://127.0.0.1:9/v1",
                 "model":"synthetic","safe_concurrency":1,"context_limit":8192,
                 "adapter_version":"fixture","enabled":true},
                {"name":"headroom","kind":"headroom","base_url":"http://127.0.0.1:9/v1",
                 "model":"synthetic","safe_concurrency":1,"context_limit":8192,
                 "adapter_version":"fixture","enabled":true,"physical_route":"local","health_path":"/healthz"},
                {"name":"cloud","kind":"cloud","base_url":"https://api.openai.com/v1",
                 "model":"synthetic","safe_concurrency":1,"context_limit":8192,
                 "adapter_version":"fixture","enabled":true,"credential_file":key}
            ],
            "aliases":{
                "target":{"context_limit":8192,"routes":[{"route":"local","priority":1}]},
                "judge":{"context_limit":8192,"routes":[{"route":"headroom","priority":1}]}
            },
            "credentials":[{"name":"fixture","class":"test","aliases":["target","judge"],"key_file":key}]
        })).unwrap()
    }

    #[test]
    fn cloud_policy_refuses_cloud_chat_passthrough_at_load() {
        let root = tempfile::tempdir().unwrap();
        let mut config = fixture(root.path());
        let alias = config.aliases.get_mut("target").unwrap();
        alias.routes[0].route = "cloud".into();
        assert!(load_parsed(config.clone()).is_ok(), "managed cloud control");

        let alias = config.aliases.get_mut("target").unwrap();
        alias.passthrough_route = Some("cloud".into());
        assert_eq!(
            load_parsed(config.clone()).err().as_deref(),
            Some("cloud passthrough is unsupported in alias target")
        );

        let alias = config.aliases.get_mut("target").unwrap();
        alias.routes[0].route = "local".into();
        alias.passthrough_route = Some("local".into());
        assert!(load_parsed(config).is_ok(), "local passthrough control");
    }

    #[test]
    fn cloud_policy_refuses_cloud_judges_at_load_and_in_drafts() {
        let root = tempfile::tempdir().unwrap();
        let mut config = fixture(root.path());
        let policy: RoutingPolicy = serde_json::from_value(json!({
            "decision_model":"judge","decision_targets":["target"]
        }))
        .unwrap();
        config
            .routing_policies
            .insert("smart".into(), policy.clone());
        let check = |config: &Config, expected: Option<&str>| {
            assert_eq!(load_parsed(config.clone()).err().as_deref(), expected);
            assert_eq!(
                validate_routing_draft(config, "smart", &policy)
                    .err()
                    .as_deref(),
                expected
            );
        };
        check(&config, None); // Headroom is backed by a local physical route.

        let fallback: AliasRoute = serde_json::from_value(json!({
            "route":"cloud","priority":2,"fallback_only":true
        }))
        .unwrap();
        config
            .aliases
            .get_mut("judge")
            .unwrap()
            .routes
            .push(fallback);
        let expected = Some("decision model for smart must be a managed local chat alias");
        check(&config, expected); // Cloud fallback cannot send judge input off-host.

        config.aliases.get_mut("judge").unwrap().routes[1].enabled = false;
        check(&config, None); // A disabled alias entry cannot be picked.
        config.aliases.get_mut("judge").unwrap().routes[1].enabled = true;
        config.routes[2].enabled = false;
        check(&config, None); // A disabled physical route cannot be picked.

        config.routes[2].enabled = true;
        let alias = config.aliases.get_mut("judge").unwrap();
        alias.routes.remove(0);
        alias.routes[0].fallback_only = false;
        check(&config, expected);
    }
}

#[cfg(test)]
mod auto_alias_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn auto_policy(routes: serde_json::Value, auto: serde_json::Value) -> Result<Policy, String> {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let state = root.path().join("router");
        crate::first_endpoint::init(&state).unwrap();
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(state.join("config.yaml")).unwrap()).unwrap();
        value["routes"] = routes;
        value["auto_alias"] = auto;
        load_parsed(serde_json::from_value(value).unwrap())
    }

    fn route(
        name: &str,
        kind: &str,
        capacity: u32,
        context: u32,
        streaming: bool,
    ) -> serde_json::Value {
        serde_json::json!({"name":name, "kind":kind, "base_url":"http://127.0.0.1:8000/v1",
            "model":name, "safe_concurrency":capacity, "context_limit":context,
            "adapter_version":"test", "capabilities":["text"], "streaming":streaming, "enabled":true})
    }

    fn cloud_route(dir: &Path) -> serde_json::Value {
        let key = dir.join("openai.key");
        std::fs::write(&key, "synthetic-cloud-config-test\n").unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut cloud = route("openai", "cloud", 64, 128000, true);
        cloud["base_url"] = "https://api.openai.com/v1".into();
        cloud["credential_file"] = key.to_str().unwrap().into();
        cloud
    }

    fn auto_routes(policy: &Policy) -> Vec<(&str, u32, bool)> {
        policy.config.aliases["auto"]
            .routes
            .iter()
            .map(|r| (r.route.as_str(), r.priority, r.fallback_only))
            .collect()
    }

    #[test]
    fn auto_alias_leaves_out_embedding_routes() {
        let policy = auto_policy(
            serde_json::json!([
                route("chat", "local", 1, 32768, false),
                route("vectors", "embedding", 1, 32768, false)
            ]),
            serde_json::json!({"enabled": true}),
        )
        .unwrap();
        assert_eq!(auto_routes(&policy), [("chat", 10, false)]);
        assert!(!policy.config.aliases["auto"].streaming);
    }

    #[test]
    fn auto_alias_never_selects_cloud_routes() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let cloud = cloud_route(root.path());
        let policy = auto_policy(
            serde_json::json!([
                cloud,
                route("small", "local", 1, 32768, true),
                route("big", "local", 4, 32768, true)
            ]),
            serde_json::json!({"enabled": true}),
        )
        .unwrap();
        // The cloud route has the most lanes but must not join the alias.
        assert_eq!(
            auto_routes(&policy),
            [("big", 10, false), ("small", 10, false)]
        );
    }

    #[test]
    fn auto_alias_with_only_cloud_routes_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let cloud = cloud_route(root.path());
        let error = auto_policy(
            serde_json::json!([cloud]),
            serde_json::json!({"enabled": true}),
        )
        .err()
        .unwrap();
        assert!(error.contains("no route fits"), "{error}");
    }

    #[test]
    fn auto_alias_streams_only_when_every_route_streams() {
        let mixed = auto_policy(
            serde_json::json!([
                route("a", "local", 2, 32768, true),
                route("b", "local", 1, 32768, false)
            ]),
            serde_json::json!({"enabled": true}),
        )
        .unwrap();
        assert!(!mixed.config.aliases["auto"].streaming);
        let all = auto_policy(
            serde_json::json!([
                route("a", "local", 2, 32768, true),
                route("b", "local", 1, 32768, true)
            ]),
            serde_json::json!({"enabled": true}),
        )
        .unwrap();
        assert!(all.config.aliases["auto"].streaming);
    }

    #[test]
    fn auto_alias_drops_routes_below_its_context_limit() {
        let routes = serde_json::json!([
            route("short", "local", 8, 8192, false),
            route("long", "local", 1, 65536, false)
        ]);
        let policy = auto_policy(
            routes.clone(),
            serde_json::json!({"enabled": true, "context_limit": 32768}),
        )
        .unwrap();
        assert_eq!(auto_routes(&policy), [("long", 10, false)]);
        let error = auto_policy(
            routes,
            serde_json::json!({"enabled": true, "context_limit": 131072}),
        )
        .err()
        .unwrap();
        assert!(error.contains("no route fits"), "{error}");
    }
}
