//! Programmatic, validated edits of the YAML config file (`cx add`, `cx config set`, ...).
//!
//! Edits operate on the raw YAML document so only keys the user set are persisted
//! (defaults and `CX_*` environment overrides are never written back).

use crate::config::Config;
use anyhow::{bail, Context};
use serde_yaml::{Mapping, Value};
use std::path::{Path, PathBuf};

const SECRET_KEYS: &[&str] = &["model.api_key"];
const MASK: &str = "********";

/// Raw YAML config document bound to a file path.
pub struct ConfigDocument {
    pub path: PathBuf,
    root: Value,
}

impl ConfigDocument {
    /// Load the document at `path`; a missing or empty file yields an empty mapping.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let root = match std::fs::read_to_string(path) {
            Ok(raw) if raw.trim().is_empty() => Value::Mapping(Mapping::new()),
            Ok(raw) => serde_yaml::from_str(&raw)
                .with_context(|| format!("invalid YAML in {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Mapping(Mapping::new()),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        let root = match root {
            Value::Null => Value::Mapping(Mapping::new()),
            v @ Value::Mapping(_) => v,
            _ => bail!("{} must contain a YAML mapping", path.display()),
        };
        Ok(Self {
            path: path.to_path_buf(),
            root,
        })
    }

    /// Parse into a typed `Config` (defaults filled in, no env overrides).
    pub fn to_config(&self) -> anyhow::Result<Config> {
        serde_yaml::from_value(self.root.clone()).context("invalid config")
    }

    /// Effective value (file + defaults) at a dotted key, with secrets masked.
    pub fn effective(&self, key: &str) -> anyhow::Result<Option<Value>> {
        let full = serde_yaml::to_value(self.to_config()?)?;
        if key.is_empty() {
            return Ok(Some(mask_secrets(full)));
        }
        Ok(get_path(&full, key).cloned().map(|v| {
            if SECRET_KEYS.contains(&key) && !v.is_null() {
                Value::String(MASK.into())
            } else {
                mask_secrets(v)
            }
        }))
    }

    /// Set a dotted key. `raw_value` is parsed as YAML (`3000`, `true`, `[a, b]`, `15m`, ...).
    pub fn set(&mut self, key: &str, raw_value: &str) -> anyhow::Result<()> {
        let value = serde_yaml::from_str::<Value>(raw_value)
            .unwrap_or_else(|_| Value::String(raw_value.to_string()));
        let mut next = self.root.clone();
        set_path(&mut next, key, value)?;
        let cfg: Config = serde_yaml::from_value(next.clone())
            .with_context(|| format!("invalid value for `{key}`"))?;
        if get_path(&serde_yaml::to_value(&cfg)?, key).is_none() {
            bail!("unknown config key `{key}` (see `cx config show`)");
        }
        self.root = next;
        Ok(())
    }

    /// Remove a dotted key so its default applies again. Returns whether it was present.
    pub fn unset(&mut self, key: &str) -> anyhow::Result<bool> {
        let mut next = self.root.clone();
        let removed = unset_path(&mut next, key);
        if removed {
            let _: Config = serde_yaml::from_value(next.clone()).context("invalid config")?;
            self.root = next;
        }
        Ok(removed)
    }

    pub fn workspaces(&self) -> Vec<PathBuf> {
        self.to_config()
            .map(|c| c.workspaces.allow)
            .unwrap_or_default()
    }

    /// Add a workspace root (canonicalised). Returns `false` if it was already allowed.
    pub fn add_workspace(&mut self, path: &Path) -> anyhow::Result<bool> {
        let canonical = std::fs::canonicalize(path)
            .with_context(|| format!("workspace not found: {}", path.display()))?;
        if !canonical.is_dir() {
            bail!("not a directory: {}", canonical.display());
        }
        let mut allow = self.workspaces();
        if allow
            .iter()
            .any(|p| p == &canonical || std::fs::canonicalize(p).ok().as_ref() == Some(&canonical))
        {
            return Ok(false);
        }
        allow.push(canonical);
        self.set_workspaces(allow)?;
        Ok(true)
    }

    /// Remove a workspace root by literal or canonical path. Returns the removed entries.
    pub fn remove_workspace(&mut self, path: &Path) -> anyhow::Result<Vec<PathBuf>> {
        let canonical = std::fs::canonicalize(path).ok();
        let (removed, kept): (Vec<PathBuf>, Vec<PathBuf>) =
            self.workspaces().into_iter().partition(|p| {
                p == path
                    || canonical.as_ref() == Some(p)
                    || (canonical.is_some() && std::fs::canonicalize(p).ok() == canonical)
            });
        if !removed.is_empty() {
            self.set_workspaces(kept)?;
        }
        Ok(removed)
    }

    fn set_workspaces(&mut self, allow: Vec<PathBuf>) -> anyhow::Result<()> {
        let seq = Value::Sequence(
            allow
                .into_iter()
                .map(|p| Value::String(p.display().to_string()))
                .collect(),
        );
        set_path(&mut self.root, "workspaces.allow", seq)
    }

    /// Atomically write the document (temp file + rename, `0600`).
    pub fn save(&self) -> anyhow::Result<()> {
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;
        let yaml = serde_yaml::to_string(&self.root)?;
        let tmp = parent.join(format!(
            ".{}.tmp-{}",
            self.path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("config.yaml"),
            std::process::id()
        ));
        std::fs::write(&tmp, yaml)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("cannot write {}", self.path.display()))?;
        Ok(())
    }
}

fn mask_secrets(mut full: Value) -> Value {
    for key in SECRET_KEYS {
        if let Some(v) = get_path(&full, key) {
            if !v.is_null() {
                let _ = set_path(&mut full, key, Value::String(MASK.into()));
            }
        }
    }
    full
}

fn get_path<'a>(root: &'a Value, key: &str) -> Option<&'a Value> {
    key.split('.').try_fold(root, |v, seg| {
        v.as_mapping()?.get(Value::String(seg.into()))
    })
}

fn set_path(root: &mut Value, key: &str, value: Value) -> anyhow::Result<()> {
    let segs: Vec<&str> = key.split('.').collect();
    if segs.iter().any(|s| s.is_empty()) {
        bail!("invalid config key `{key}`");
    }
    let mut cur = root;
    for seg in &segs[..segs.len() - 1] {
        if !cur.is_mapping() {
            *cur = Value::Mapping(Mapping::new());
        }
        cur = cur
            .as_mapping_mut()
            .expect("mapping")
            .entry(Value::String((*seg).into()))
            .or_insert_with(|| Value::Mapping(Mapping::new()));
    }
    if !cur.is_mapping() {
        *cur = Value::Mapping(Mapping::new());
    }
    cur.as_mapping_mut()
        .expect("mapping")
        .insert(Value::String(segs[segs.len() - 1].into()), value);
    Ok(())
}

fn unset_path(root: &mut Value, key: &str) -> bool {
    fn remove(map: &mut Mapping, segs: &[&str]) -> bool {
        let k = Value::String(segs[0].into());
        if segs.len() == 1 {
            return map.remove(&k).is_some();
        }
        let Some(child) = map.get_mut(&k).and_then(Value::as_mapping_mut) else {
            return false;
        };
        let removed = remove(child, &segs[1..]);
        if removed && child.is_empty() {
            map.remove(&k);
        }
        removed
    }
    let segs: Vec<&str> = key.split('.').collect();
    root.as_mapping_mut().is_some_and(|m| remove(m, &segs))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(dir: &Path) -> ConfigDocument {
        ConfigDocument::load(&dir.join("config.yaml")).unwrap()
    }

    #[test]
    fn set_validates_keys_and_types() {
        let dir = tempfile::tempdir().unwrap();
        let mut d = doc(dir.path());
        d.set("limits.deadline_ms", "5000").unwrap();
        d.set("model.backend", "remote").unwrap();
        d.set("daemon.idle_exit", "45m").unwrap();
        assert!(d.set("limits.deadline_ms", "soon").is_err());
        assert!(d.set("model.backend", "nope").is_err());
        assert!(d.set("limits.typo_key", "1").is_err());
        d.save().unwrap();

        let reloaded = doc(dir.path());
        let cfg = reloaded.to_config().unwrap();
        assert_eq!(cfg.limits.deadline_ms, 5000);
        assert_eq!(cfg.daemon.idle_exit.as_secs(), 45 * 60);
        // Only explicitly set keys are persisted.
        let raw = std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();
        assert!(!raw.contains("default_token_budget"));
    }

    #[test]
    fn add_remove_workspaces_are_canonical_and_deduped() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("repo");
        std::fs::create_dir(&ws).unwrap();
        let mut d = doc(dir.path());
        assert!(d.add_workspace(&ws).unwrap());
        assert!(!d.add_workspace(&ws.join("../repo")).unwrap());
        assert_eq!(d.workspaces(), vec![std::fs::canonicalize(&ws).unwrap()]);
        assert!(d.add_workspace(&dir.path().join("missing")).is_err());
        assert_eq!(d.remove_workspace(&ws).unwrap().len(), 1);
        assert!(d.workspaces().is_empty());
    }

    #[test]
    fn unset_restores_default_and_secrets_are_masked() {
        let dir = tempfile::tempdir().unwrap();
        let mut d = doc(dir.path());
        d.set("model.api_key", "super-secret").unwrap();
        assert_eq!(
            d.effective("model.api_key").unwrap(),
            Some(Value::String(MASK.into()))
        );
        let all = serde_yaml::to_string(&d.effective("").unwrap().unwrap()).unwrap();
        assert!(!all.contains("super-secret"));
        assert!(d.unset("model.api_key").unwrap());
        assert!(d.effective("model").unwrap().is_some());
        assert!(
            get_path(&d.root, "model").is_none(),
            "empty parents are pruned"
        );
        assert!(!d.unset("model.api_key").unwrap());
        assert_eq!(d.to_config().unwrap().model.api_key, None);
    }
}
