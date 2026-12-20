use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Single YAML configuration file read at start (§10).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub daemon: DaemonConfig,
    #[serde(default)]
    pub workspaces: WorkspacesConfig,
    #[serde(default)]
    pub model: ModelConfig,
    #[serde(default)]
    pub limits: LimitsConfig,
    #[serde(default)]
    pub index: IndexConfig,
    #[serde(default)]
    pub lsp: LspConfig,
    #[serde(default)]
    pub observability: ObservabilityConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LspConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_lsp_timeout_ms")]
    pub request_timeout_ms: u64,
    #[serde(default)]
    pub servers: HashMap<String, Vec<String>>,
}

fn default_lsp_timeout_ms() -> u64 {
    800
}

impl Default for LspConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            request_timeout_ms: default_lsp_timeout_ms(),
            servers: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonConfig {
    #[serde(default = "default_socket")]
    pub socket: String,
    #[serde(default = "default_idle_exit", with = "humantime_serde")]
    pub idle_exit: Duration,
    #[serde(default = "default_worktree_idle_evict", with = "humantime_serde")]
    pub worktree_idle_evict: Duration,
}

fn default_socket() -> String {
    "auto".to_string()
}

fn default_idle_exit() -> Duration {
    Duration::from_secs(30 * 60)
}

fn default_worktree_idle_evict() -> Duration {
    Duration::from_secs(60 * 60)
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            socket: default_socket(),
            idle_exit: default_idle_exit(),
            worktree_idle_evict: default_worktree_idle_evict(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WorkspacesConfig {
    #[serde(default)]
    pub allow: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ModelBackend {
    #[default]
    Ollama,
    Remote,
    Sglang,
    Vllm,
    Mock,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelConfig {
    #[serde(default)]
    pub backend: ModelBackend,
    #[serde(default = "default_model_url")]
    pub url: String,
    #[serde(default = "default_model_name")]
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default = "default_idle_unload", with = "humantime_serde")]
    pub idle_unload: Duration,
    #[serde(default = "default_true")]
    pub warmup_on_start: bool,
}

fn default_model_url() -> String {
    "http://127.0.0.1:11434".to_string()
}

fn default_model_name() -> String {
    "clef-flash:latest".to_string()
}

fn default_idle_unload() -> Duration {
    Duration::from_secs(15 * 60)
}

fn default_true() -> bool {
    true
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            backend: ModelBackend::Ollama,
            url: default_model_url(),
            model: default_model_name(),
            api_key: None,
            api_key_env: None,
            idle_unload: default_idle_unload(),
            warmup_on_start: true,
        }
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

impl ModelConfig {
    /// Resolve API key in priority order:
    /// `CX_API_KEY` -> configured `api_key_env` -> `api_key`.
    pub fn resolve_api_key(&self) -> Option<String> {
        if let Some(k) = non_empty_env("CX_API_KEY") {
            return Some(k);
        }
        if let Some(env_name) = &self.api_key_env {
            if let Some(k) = non_empty_env(env_name) {
                return Some(k);
            }
        }
        self.api_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToString::to_string)
    }

    /// Apply optional `CX_MODEL_BACKEND`, `CX_MODEL_URL`, and `CX_MODEL_NAME` environment overrides.
    pub fn apply_env_overrides(&mut self) {
        if let Some(b) = non_empty_env("CX_MODEL_BACKEND") {
            match b.to_ascii_lowercase().as_str() {
                "ollama" => self.backend = ModelBackend::Ollama,
                "remote" => self.backend = ModelBackend::Remote,
                "sglang" => self.backend = ModelBackend::Sglang,
                "vllm" => self.backend = ModelBackend::Vllm,
                "mock" => self.backend = ModelBackend::Mock,
                _ => {}
            }
        }
        if let Some(u) = non_empty_env("CX_MODEL_URL") {
            self.url = u;
        }
        if let Some(m) = non_empty_env("CX_MODEL_NAME") {
            self.model = m;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LimitsConfig {
    #[serde(default = "default_true")]
    pub adaptive_reranking: bool,
    #[serde(default = "default_deadline_ms")]
    pub deadline_ms: u64,
    #[serde(default = "default_token_budget")]
    pub default_token_budget: usize,
    #[serde(default = "default_client_max_output_tokens")]
    pub client_max_output_tokens: usize,
    #[serde(default = "default_max_concurrent_model_requests")]
    pub max_concurrent_model_requests: usize,
}

fn default_deadline_ms() -> u64 {
    3000
}

fn default_token_budget() -> usize {
    6000
}

fn default_client_max_output_tokens() -> usize {
    20_000
}

fn default_max_concurrent_model_requests() -> usize {
    1
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            adaptive_reranking: true,
            deadline_ms: default_deadline_ms(),
            default_token_budget: default_token_budget(),
            client_max_output_tokens: default_client_max_output_tokens(),
            max_concurrent_model_requests: default_max_concurrent_model_requests(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexConfig {
    #[serde(default = "default_true")]
    pub persist: bool,
    #[serde(default = "default_extra_ignore_file")]
    pub extra_ignore_file: String,
    #[serde(default = "default_max_file_bytes")]
    pub max_file_bytes: usize,
}

fn default_extra_ignore_file() -> String {
    ".cxignore".to_string()
}

fn default_max_file_bytes() -> usize {
    1_048_576
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            persist: true,
            extra_ignore_file: default_extra_ignore_file(),
            max_file_bytes: default_max_file_bytes(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ObservabilityConfig {
    #[serde(default)]
    pub trace_dir: Option<PathBuf>,
}

impl Config {
    /// Default config file path: `~/.config/cx/config.yaml`.
    pub fn default_config_path() -> PathBuf {
        if let Some(home) = dirs::home_dir() {
            home.join(".config").join("cx").join("config.yaml")
        } else {
            dirs::config_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("cx")
                .join("config.yaml")
        }
    }

    fn explicit_path(explicit: Option<&Path>) -> Option<PathBuf> {
        explicit.map(PathBuf::from).or_else(|| {
            std::env::var_os("CX_CONFIG")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
    }

    /// Config file path in priority order: explicit `--config`, `$CX_CONFIG`, default path.
    pub fn resolve_path(explicit: Option<&Path>) -> PathBuf {
        Self::explicit_path(explicit).unwrap_or_else(Self::default_config_path)
    }

    /// Load config from an explicit path, `$CX_CONFIG`, or default path;
    /// falls back to defaults only when no explicit path was given and default file does not exist.
    pub fn load(explicit: Option<&Path>) -> anyhow::Result<Self> {
        let mut cfg = if let Some(path) = Self::explicit_path(explicit) {
            if !path.exists() {
                anyhow::bail!("config file not found: {}", path.display());
            }
            let raw = std::fs::read_to_string(&path)?;
            serde_yaml::from_str(&raw)?
        } else {
            let path = Self::default_config_path();
            if path.exists() {
                let raw = std::fs::read_to_string(&path)?;
                serde_yaml::from_str(&raw)?
            } else {
                Config::default()
            }
        };

        cfg.model.apply_env_overrides();
        Ok(cfg)
    }

    /// Resolve the Unix domain socket path (§10: `$TMPDIR/cx-$UID/cxd.sock` when `auto`).
    pub fn resolved_socket_path(&self) -> PathBuf {
        if self.daemon.socket != "auto" && !self.daemon.socket.is_empty() {
            return PathBuf::from(&self.daemon.socket);
        }
        let uid = unsafe { libc::geteuid() };
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join(format!("cx-{uid}")).join("cxd.sock")
    }

    /// Start lock file adjacent to the Unix socket (§8.5, §10).
    pub fn start_lock_path(&self) -> PathBuf {
        let sock = self.resolved_socket_path();
        sock.with_file_name("cxd.lock")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_api_key_from_config_or_env() {
        let mut cfg = ModelConfig {
            backend: ModelBackend::Remote,
            api_key: Some("  inline-secret  ".into()),
            api_key_env: Some("CX_TEST_CUSTOM_KEY".into()),
            ..Default::default()
        };
        assert_eq!(cfg.resolve_api_key().as_deref(), Some("inline-secret"));

        std::env::set_var("CX_TEST_CUSTOM_KEY", "from-custom-env");
        assert_eq!(cfg.resolve_api_key().as_deref(), Some("from-custom-env"));
        std::env::remove_var("CX_TEST_CUSTOM_KEY");

        cfg.api_key = None;
        cfg.api_key_env = None;
        assert_eq!(cfg.resolve_api_key(), None);
    }
}
