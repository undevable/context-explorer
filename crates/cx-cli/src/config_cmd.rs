use crate::bridge;
use anyhow::Context;
use clap::Subcommand;
use cx_core::config::Config;
use cx_core::config_edit::ConfigDocument;
use std::path::{Path, PathBuf};

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Print the config file path.
    Path,
    /// Print the effective config (file + defaults; secrets masked).
    Show,
    /// Print one effective value, e.g. `cx config get model.backend`.
    Get { key: String },
    /// Set a value and apply it to the running daemon, e.g. `cx config set limits.deadline_ms 5000`.
    Set { key: String, value: String },
    /// Remove a value so its default applies again.
    Unset { key: String },
}

/// Where edits go and which daemon socket to notify.
pub struct Target<'a> {
    pub config_path: PathBuf,
    pub socket_override: Option<&'a Path>,
}

impl Target<'_> {
    fn socket(&self, doc: &ConfigDocument) -> PathBuf {
        if let Some(s) = self.socket_override {
            return s.to_path_buf();
        }
        doc.to_config()
            .unwrap_or_else(|_| Config::default())
            .resolved_socket_path()
    }
}

pub async fn add(target: &Target<'_>, paths: &[PathBuf]) -> anyhow::Result<()> {
    let mut doc = ConfigDocument::load(&target.config_path)?;
    let paths = if paths.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        paths.to_vec()
    };
    let mut changed = false;
    for p in &paths {
        let canonical = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        if doc
            .add_workspace(p)
            .context("Run `cx add` from an existing repository directory or supply its path")?
        {
            println!("+ {}", canonical.display());
            changed = true;
        } else {
            println!("= {} (already allowed)", canonical.display());
        }
    }
    finish(target, &doc, changed).await
}

pub async fn remove(target: &Target<'_>, paths: &[PathBuf]) -> anyhow::Result<()> {
    let mut doc = ConfigDocument::load(&target.config_path)?;
    let paths = if paths.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        paths.to_vec()
    };
    let mut changed = false;
    for p in &paths {
        let removed = doc.remove_workspace(p)?;
        if removed.is_empty() {
            println!("? {} (not in workspaces.allow)", p.display());
        }
        for r in removed {
            println!("- {}", r.display());
            changed = true;
        }
    }
    finish(target, &doc, changed).await
}

pub fn list(target: &Target<'_>) -> anyhow::Result<()> {
    let doc = ConfigDocument::load(&target.config_path)?;
    let allow = doc.workspaces();
    if allow.is_empty() {
        println!("No workspaces allowed yet. Add one with `cx add <path>`.");
    }
    for p in allow {
        let mark = if p.is_dir() { " " } else { "!" };
        println!("{mark} {}", p.display());
    }
    Ok(())
}

pub async fn run(target: &Target<'_>, cmd: ConfigCommand) -> anyhow::Result<()> {
    match cmd {
        ConfigCommand::Path => println!("{}", target.config_path.display()),
        ConfigCommand::Show => {
            let doc = ConfigDocument::load(&target.config_path)?;
            let v = doc.effective("")?.unwrap_or_default();
            print!("{}", serde_yaml::to_string(&v)?);
        }
        ConfigCommand::Get { key } => {
            let doc = ConfigDocument::load(&target.config_path)?;
            match doc.effective(&key)? {
                Some(serde_yaml::Value::String(s)) => println!("{s}"),
                Some(v) => print!("{}", serde_yaml::to_string(&v)?),
                None => anyhow::bail!("unknown config key `{key}`"),
            }
        }
        ConfigCommand::Set { key, value } => {
            let mut doc = ConfigDocument::load(&target.config_path)?;
            doc.set(&key, &value)?;
            println!("{key} = {}", display_value(&doc, &key));
            finish(target, &doc, true).await?;
        }
        ConfigCommand::Unset { key } => {
            let mut doc = ConfigDocument::load(&target.config_path)?;
            let removed = doc.unset(&key)?;
            if removed {
                println!("{key} reset to default ({})", display_value(&doc, &key));
            } else {
                println!("{key} was not set");
            }
            finish(target, &doc, removed).await?;
        }
    }
    Ok(())
}

fn display_value(doc: &ConfigDocument, key: &str) -> String {
    match doc.effective(key).ok().flatten() {
        Some(serde_yaml::Value::String(s)) => s,
        Some(v) => serde_yaml::to_string(&v)
            .map(|s| s.trim_end().to_string())
            .unwrap_or_default(),
        None => "null".into(),
    }
}

/// Persist the document and hot-reload the running daemon (if any).
async fn finish(target: &Target<'_>, doc: &ConfigDocument, changed: bool) -> anyhow::Result<()> {
    if !changed {
        return Ok(());
    }
    doc.save()?;
    reload_daemon(&target.socket(doc), Some(&target.config_path)).await;
    Ok(())
}

/// Ask a running `cxd` to reload its config; prints the outcome.
pub async fn reload_daemon(socket: &Path, edited: Option<&Path>) {
    if !socket.exists() {
        println!("cxd is not running; changes apply when it starts.");
        return;
    }
    match bridge::send_control_rpc(socket, "cx/reload").await {
        Ok(v) => {
            let restart: Vec<String> = v
                .get("restart_required")
                .and_then(|r| serde_json::from_value(r.clone()).ok())
                .unwrap_or_default();
            let daemon_path = v.get("config_path").and_then(|p| p.as_str());
            if let (Some(edited), Some(dp)) = (edited, daemon_path) {
                if Path::new(dp) != edited {
                    println!(
                        "warning: running cxd reads {dp}, not {}; restart it with `cx shutdown`.",
                        edited.display()
                    );
                    return;
                }
            }
            if restart.is_empty() {
                println!("Applied to running cxd (no restart needed).");
            } else {
                println!(
                    "Applied to running cxd; restart needed for: {} (run `cx shutdown`, cxd restarts on next use).",
                    restart.join(", ")
                );
            }
        }
        Err(e) if e.to_string().contains("method not found") => {
            println!("Running cxd is too old to hot-reload; restart it with `cx shutdown`.")
        }
        Err(_) => println!("cxd is not reachable; changes apply when it starts."),
    }
}
