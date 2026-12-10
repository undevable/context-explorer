use cx_core::config::Config;
use cx_engine::scheduler::{ConfigReloadReport, EngineService};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Hot-reloads the YAML config into a running [`EngineService`] (`cx/reload` RPC + file polling).
pub struct ConfigWatcher {
    path: PathBuf,
    socket_override: Option<String>,
    last_digest: Mutex<Option<[u8; 32]>>,
}

impl ConfigWatcher {
    pub fn new(path: PathBuf, socket_override: Option<String>) -> Self {
        let digest = file_digest(&path);
        Self {
            path,
            socket_override,
            last_digest: Mutex::new(digest),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Re-read the config file and apply it, even if unchanged on disk.
    pub fn reload(&self, service: &EngineService) -> anyhow::Result<ConfigReloadReport> {
        let digest = file_digest(&self.path);
        let cfg = self.load()?;
        *self.last_digest.lock() = digest;
        Ok(service.apply_config(cfg))
    }

    /// Apply the config only if the file content changed since the last load.
    /// Invalid files are reported and the previous config stays active.
    pub fn poll(&self, service: &EngineService) -> Option<anyhow::Result<ConfigReloadReport>> {
        let digest = file_digest(&self.path);
        if digest.is_none() || digest == *self.last_digest.lock() {
            return None;
        }
        *self.last_digest.lock() = digest;
        Some(self.load().map(|cfg| service.apply_config(cfg)))
    }

    fn load(&self) -> anyhow::Result<Config> {
        let mut cfg = if self.path.exists() {
            Config::load(Some(&self.path))?
        } else {
            let mut c = Config::default();
            c.model.apply_env_overrides();
            c
        };
        if let Some(sock) = &self.socket_override {
            cfg.daemon.socket = sock.clone();
        }
        Ok(cfg)
    }
}

fn file_digest(path: &Path) -> Option<[u8; 32]> {
    std::fs::read(path).ok().map(|b| Sha256::digest(&b).into())
}
