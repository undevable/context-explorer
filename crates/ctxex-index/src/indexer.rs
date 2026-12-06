use crate::chunkers::ChunkerRegistry;
use crate::git_history::{git_head_short, HistorySignals};
use crate::parsers::{ParsedFile, ParserRegistry};
use crate::store::{IndexStore, WorktreeSnapshot};
use ctxex_core::config::IndexConfig;
use ctxex_core::exclusions::ExclusionFilter;
use ctxex_core::hash::file_hash;
use ctxex_core::security::resolve_confined_path;
use ctxex_core::types::IndexState;
use dashmap::DashMap;
use ignore::gitignore::GitignoreBuilder;
use ignore::WalkBuilder;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

const DELTA_REBUILD_THRESHOLD: usize = 64;

/// Manages indexing and file watching for worktrees (one watcher per worktree §6.2, §8.4).
pub struct WorkspaceIndexer {
    store: Arc<IndexStore>,
    parsers: Arc<ParserRegistry>,
    chunkers: Arc<ChunkerRegistry>,
    exclusions: Arc<ExclusionFilter>,
    extra_ignore_file: String,
    watchers: DashMap<PathBuf, RecommendedWatcher>,
    init_locks: DashMap<PathBuf, Arc<parking_lot::Mutex<()>>>,
}

impl WorkspaceIndexer {
    pub fn new(store: Arc<IndexStore>, config: &IndexConfig) -> Self {
        Self {
            store,
            parsers: Arc::new(ParserRegistry::new()),
            chunkers: Arc::new(ChunkerRegistry::new()),
            exclusions: Arc::new(ExclusionFilter::new(config.max_file_bytes)),
            extra_ignore_file: config.extra_ignore_file.clone(),
            watchers: DashMap::new(),
            init_locks: DashMap::new(),
        }
    }

    pub fn store(&self) -> &Arc<IndexStore> {
        &self.store
    }

    /// Ensure a worktree is indexed and watched; builds synchronously on first use.
    pub fn ensure_indexed_sync(self: &Arc<Self>, canonical_root: &Path) -> WorktreeSnapshot {
        if let Some(snap) = self.store.snapshot(canonical_root) {
            if snap.index_state != IndexState::Warming {
                return snap;
            }
        }
        let lock = self
            .init_locks
            .entry(canonical_root.to_path_buf())
            .or_insert_with(|| Arc::new(parking_lot::Mutex::new(())))
            .clone();
        let _guard = lock.lock();
        if let Some(snap) = self.store.snapshot(canonical_root) {
            if snap.index_state != IndexState::Warming {
                return snap;
            }
        }
        self.index_workspace_full(canonical_root);
        self.start_watcher(canonical_root);
        self.store
            .snapshot(canonical_root)
            .unwrap_or_else(|| {
                self.index_workspace_full(canonical_root);
                self.store
                    .snapshot(canonical_root)
                    .expect("worktree just indexed")
            })
    }

    /// Full workspace walk and base index build (§7.4, §7.5).
    pub fn index_workspace_full(&self, canonical_root: &Path) {
        let wt = self.store.get_or_create_worktree(canonical_root);
        {
            let mut g = wt.write();
            if g.index_state == IndexState::Ready {
                g.index_state = IndexState::Rebuilding;
            }
        }

        let mut builder = WalkBuilder::new(canonical_root);
        builder
            .hidden(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true);
        if !self.extra_ignore_file.is_empty() {
            builder.add_custom_ignore_filename(&self.extra_ignore_file);
        }

        let mut parsed_files: Vec<(String, String, Arc<ParsedFile>)> = Vec::new();
        for entry in builder.build().flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Ok(rel) = path.strip_prefix(canonical_root) else {
                continue;
            };
            if self.exclusions.is_excluded_path(rel) {
                continue;
            }
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if let Some((fhash, parsed)) = self.parse_file(canonical_root, &rel_str) {
                parsed_files.push((rel_str, fhash, parsed));
            }
        }

        let history = HistorySignals::mine(canonical_root);
        let base_commit = history.head_short.clone();

        {
            let mut g = wt.write();
            g.install_base(base_commit, parsed_files, history);
        }
        info!(root = %canonical_root.display(), "indexed workspace");
    }

    /// Parse a single file after verifying symlink confinement and file size limits.
    pub fn parse_file(
        &self,
        canonical_root: &Path,
        rel_path: &str,
    ) -> Option<(String, Arc<ParsedFile>)> {
        let resolved = resolve_confined_path(canonical_root, rel_path).ok()?;
        let meta = std::fs::metadata(&resolved).ok()?;
        if !meta.is_file() || meta.len() as usize > self.exclusions.max_file_bytes() {
            return None;
        }
        let bytes = std::fs::read(&resolved).ok()?;
        if self.exclusions.is_excluded_content(&bytes) {
            return None;
        }
        let fhash = file_hash(&bytes);
        // Content-addressed cache key combines blob hash and rel_path (since symbol_id embeds rel_path).
        let cache_key = format!("{fhash}:{rel_path}");
        if let Some(cached) = self.store.get_blob(&cache_key) {
            return Some((fhash, cached));
        }

        let source = String::from_utf8(bytes).ok()?;
        let parsed = if let Some(parser) = self.parsers.parser_for(rel_path) {
            parser.parse(rel_path, &source, &fhash)
        } else {
            self.chunkers.chunk(rel_path, &source, &fhash)
        };
        let arc = Arc::new(parsed);
        self.store.put_blob(cache_key, Arc::clone(&arc));
        Some((fhash, arc))
    }

    /// Re-index a single changed or deleted file into the worktree delta (§8.4).
    pub fn apply_file_change(&self, canonical_root: &Path, abs_path: &Path) {
        let Ok(rel) = abs_path.strip_prefix(canonical_root) else {
            return;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if self.exclusions.is_excluded_path(rel) || self.is_gitignored(canonical_root, abs_path, false) {
            let wt = self.store.get_or_create_worktree(canonical_root);
            wt.write().remove_file_delta(&rel_str);
            return;
        }
        let wt = self.store.get_or_create_worktree(canonical_root);

        if !abs_path.exists() {
            let mut g = wt.write();
            g.remove_file_delta(&rel_str);
            return;
        }

        if let Some((fhash, parsed)) = self.parse_file(canonical_root, &rel_str) {
            let mut needs_rebuild = false;
            {
                let mut g = wt.write();
                if g.path_map.get(&rel_str) == Some(&fhash) {
                    return;
                }
                g.upsert_file_delta(&rel_str, fhash, parsed);
                if g.delta_file_count >= DELTA_REBUILD_THRESHOLD {
                    needs_rebuild = true;
                }
            }
            if needs_rebuild {
                debug!(root = %canonical_root.display(), "delta threshold exceeded; rebuilding base index");
                self.index_workspace_full(canonical_root);
            }
        } else {
            // File became binary, oversized, non-UTF8, or an escaping symlink: remove stale blocks.
            let mut g = wt.write();
            g.remove_file_delta(&rel_str);
        }
    }

    fn is_gitignored(&self, canonical_root: &Path, abs_path: &Path, is_dir: bool) -> bool {
        let mut builder = GitignoreBuilder::new(canonical_root);
        let root_gi = canonical_root.join(".gitignore");
        if root_gi.exists() {
            let _ = builder.add(root_gi);
        }
        let exclude_gi = canonical_root.join(".git/info/exclude");
        if exclude_gi.exists() {
            let _ = builder.add(exclude_gi);
        }
        if !self.extra_ignore_file.is_empty() {
            let extra = canonical_root.join(&self.extra_ignore_file);
            if extra.exists() {
                let _ = builder.add(extra);
            }
        }
        if let Ok(gi) = builder.build() {
            gi.matched_path_or_any_parents(abs_path, is_dir).is_ignore()
        } else {
            false
        }
    }

    /// Start one debounced watcher per worktree (§8.4, §11.2).
    pub fn start_watcher(self: &Arc<Self>, canonical_root: &Path) {
        if self.watchers.contains_key(canonical_root) {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };

        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<PathBuf>>();
        let watcher_res = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
            if let Ok(event) = res {
                if !event.paths.is_empty() {
                    let _ = tx.send(event.paths);
                }
            }
        });

        let mut watcher = match watcher_res {
            Ok(w) => w,
            Err(e) => {
                warn!(error = %e, "failed to create file watcher");
                return;
            }
        };

        if let Err(e) = watcher.watch(canonical_root, RecursiveMode::Recursive) {
            warn!(error = %e, root = %canonical_root.display(), "failed to watch workspace");
            return;
        }

        self.watchers.insert(canonical_root.to_path_buf(), watcher);

        let indexer = Arc::clone(self);
        let root = canonical_root.to_path_buf();
        handle.spawn(async move {
            let mut pending: HashSet<PathBuf> = HashSet::new();
            let debounce = Duration::from_millis(120);
            loop {
                let first = match rx.recv().await {
                    Some(paths) => paths,
                    None => break,
                };
                pending.extend(first);
                // Coalesce burst of events within debounce window (§8.4).
                let deadline = tokio::time::Instant::now() + debounce;
                loop {
                    match tokio::time::timeout_at(deadline, rx.recv()).await {
                        Ok(Some(more)) => pending.extend(more),
                        Ok(None) => return,
                        Err(_) => break,
                    }
                }

                // Check for git HEAD branch switch.
                let mut head_changed = false;
                for p in &pending {
                    if p.ends_with(".git/HEAD") {
                        head_changed = true;
                        break;
                    }
                }

                let batch: Vec<PathBuf> = pending.drain().collect();
                let idx = Arc::clone(&indexer);
                let r = root.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if head_changed {
                        let new_head = git_head_short(&r).unwrap_or_else(|| "local".into());
                        let wt = idx.store.get_or_create_worktree(&r);
                        let old_head = wt.read().base_commit.clone();
                        if new_head != old_head {
                            idx.index_workspace_full(&r);
                            return;
                        }
                    }
                    for path in batch {
                        idx.apply_file_change(&r, &path);
                    }
                })
                .await;
            }
        });
    }

    pub fn stop_watcher(&self, canonical_root: &Path) {
        self.watchers.remove(canonical_root);
    }
}
