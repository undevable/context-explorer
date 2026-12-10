use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

/// Git history signals mined per repository (§7.4, §8.3).
#[derive(Debug, Clone, Default)]
pub struct HistorySignals {
    /// file_path -> (cochanged_file_path -> count)
    pub cochange: HashMap<String, HashMap<String, u32>>,
    /// old_path -> new_path rename history (for `resolve_symbol` §8.3)
    pub renames: HashMap<String, String>,
    /// Current HEAD short commit SHA (or "untracked" if not a git repo)
    pub head_short: String,
}

impl HistorySignals {
    /// Mine recent Git history, excluding bulk commits (> 20 files, formatting/rename/deps) (§7.4).
    pub fn mine(workspace_root: &Path) -> Self {
        let head_short = git_head_short(workspace_root).unwrap_or_else(|| "local".to_string());
        let mut signals = Self {
            cochange: HashMap::new(),
            renames: HashMap::new(),
            head_short,
        };

        // Mine co-change from last 200 commits.
        let output = Command::new("git")
            .arg("-C")
            .arg(workspace_root)
            .args([
                "-c",
                "core.quotepath=false",
                "log",
                "-n",
                "200",
                "--name-status",
                "--find-renames",
                "--pretty=format:---COMMIT--- %s",
            ])
            .output();

        let Ok(out) = output else {
            return signals;
        };
        if !out.status.success() {
            return signals;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);

        let mut current_files: Vec<String> = Vec::new();
        let mut current_subject = String::new();

        let flush_commit =
            |subject: &str,
             files: &[String],
             cochange: &mut HashMap<String, HashMap<String, u32>>| {
                // Exclude bulk commits (> 20 files) and formatting/deps commits (§7.4).
                let lower = subject.to_ascii_lowercase();
                let is_bulk = files.len() > 20
                    || lower.contains("format")
                    || lower.contains("prettier")
                    || lower.contains("rustfmt")
                    || lower.contains("bump ")
                    || lower.contains("chore(deps)");
                if is_bulk || files.len() < 2 {
                    return;
                }
                for i in 0..files.len() {
                    for j in (i + 1)..files.len() {
                        *cochange
                            .entry(files[i].clone())
                            .or_default()
                            .entry(files[j].clone())
                            .or_insert(0) += 1;
                        *cochange
                            .entry(files[j].clone())
                            .or_default()
                            .entry(files[i].clone())
                            .or_insert(0) += 1;
                    }
                }
            };

        for line in stdout.lines() {
            if let Some(subj) = line.strip_prefix("---COMMIT--- ") {
                flush_commit(&current_subject, &current_files, &mut signals.cochange);
                current_subject = subj.to_string();
                current_files.clear();
                continue;
            }
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() >= 2 {
                let status = parts[0];
                if status.starts_with('R') && parts.len() >= 3 {
                    let old_p = parts[1].to_string();
                    let new_p = parts[2].to_string();
                    // Keep newest rename mapping.
                    signals
                        .renames
                        .entry(old_p)
                        .or_insert_with(|| new_p.clone());
                    current_files.push(new_p);
                } else {
                    current_files.push(parts[1].to_string());
                }
            }
        }
        flush_commit(&current_subject, &current_files, &mut signals.cochange);

        signals
    }

    /// Return co-changed files for `file_path`, sorted by descending count.
    pub fn cochanged_with(&self, file_path: &str, limit: usize) -> Vec<(String, u32)> {
        let Some(map) = self.cochange.get(file_path) else {
            return Vec::new();
        };
        let mut items: Vec<(String, u32)> = map.iter().map(|(k, v)| (k.clone(), *v)).collect();
        items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        items.truncate(limit);
        items
    }
}

pub fn git_head_short(workspace_root: &Path) -> Option<String> {
    let out = Command::new("git")
        .args([
            "-C",
            workspace_root.to_str()?,
            "rev-parse",
            "--short",
            "HEAD",
        ])
        .output()
        .ok()?;
    if out.status.success() {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}
