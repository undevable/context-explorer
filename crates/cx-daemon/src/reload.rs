use cx_core::config::Config;
use cx_engine::scheduler::{ConfigReloadReport, EngineService};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Cheap change detector: `(mtime, size, inode)` from a single `stat` call.
type FileStamp = (Option<SystemTime>, u64, u64);

/// Hot-reloads the YAML config into a running [`EngineService`] (`cx/reload` RPC + file polling).
pub struct ConfigWatcher {
    path: PathBuf,
    socket_override: Option<String>,
    last_digest: Mutex<Option<[u8; 32]>>,
    last_stamp: Mutex<Option<FileStamp>>,
}

impl ConfigWatcher {
    pub fn new(path: PathBuf, socket_override: Option<String>) -> Self {
        let stamp = file_stamp(&path);
        let digest = file_digest(&path);
        Self {
            path,
            socket_override,
            last_digest: Mutex::new(digest),
            last_stamp: Mutex::new(stamp),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Re-read the config file and apply it, even if unchanged on disk.
    pub fn reload(&self, service: &EngineService) -> anyhow::Result<ConfigReloadReport> {
        let stamp = file_stamp(&self.path);
        let digest = file_digest(&self.path);
        let cfg = self.load()?;
        *self.last_digest.lock() = digest;
        *self.last_stamp.lock() = stamp;
        Ok(service.apply_config(cfg))
    }

    /// Apply the config only if the file content changed since the last load.
    /// Costs one `stat` per call; the file is read and hashed only when its stamp changes.
    /// Invalid files are reported and the previous config stays active.
    pub fn poll(&self, service: &EngineService) -> Option<anyhow::Result<ConfigReloadReport>> {
        let stamp = file_stamp(&self.path);
        if stamp == *self.last_stamp.lock() {
            return None;
        }
        *self.last_stamp.lock() = stamp;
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

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let ino = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let ino = 0;
    Some((meta.modified().ok(), meta.len(), ino))
}

fn file_digest(path: &Path) -> Option<[u8; 32]> {
    std::fs::read(path).ok().map(|b| Sha256::digest(&b).into())
}
