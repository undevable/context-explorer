use serde::{Deserialize, Serialize};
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
    pub observability: ObservabilityConfig,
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
    #[serde(default = "default_idle_unload", with = "humantime_serde")]
    pub idle_unload: Duration,
    #[serde(default = "default_true")]
    pub warmup_on_start: bool,
}

fn default_model_url() -> String {
    "http://127.0.0.1:11434".to_string()
}

fn default_model_name() -> String {
    "clef-flash:9b-mlx-bf16".to_string()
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
            idle_unload: default_idle_unload(),
            warmup_on_start: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LimitsConfig {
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
            deadline_ms: default_deadline_ms(),
            default_token_budget: default_token_budget(),
            client_max_output_tokens: default_client_max_output_tokens(),
            max_concurrent_model_requests: default_max_concurrent_model_requests(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexConfig {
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

    /// Load config from an explicit path, `$CX_CONFIG` (or `$CTXEX_CONFIG`), or default path;
    /// falls back to defaults only when no explicit path was given and default file does not exist.
    pub fn load(explicit: Option<&Path>) -> anyhow::Result<Self> {
        let explicit_env = std::env::var_os("CX_CONFIG")
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var_os("CTXEX_CONFIG").filter(|v| !v.is_empty()))
            .map(PathBuf::from);
        let explicit_path = explicit.map(PathBuf::from).or(explicit_env);

        if let Some(path) = explicit_path {
            if !path.exists() {
                anyhow::bail!("config file not found: {}", path.display());
            }
            let raw = std::fs::read_to_string(&path)?;
            let cfg: Config = serde_yaml::from_str(&raw)?;
            return Ok(cfg);
        }

        let path = Self::default_config_path();
        if path.exists() {
            let raw = std::fs::read_to_string(&path)?;
            let cfg: Config = serde_yaml::from_str(&raw)?;
            Ok(cfg)
        } else {
            Ok(Config::default())
        }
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
