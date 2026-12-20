use crate::chunkers::ChunkerRegistry;
use crate::disk_cache::{DiskCache, Image};
use crate::git_history::{git_head_short, HistorySignals};
use crate::parsers::{ParsedFile, ParserRegistry};
use crate::store::{IndexStore, WorktreeSnapshot};
use cx_core::config::IndexConfig;
use cx_core::exclusions::ExclusionFilter;
use cx_core::hash::file_hash;
use cx_core::security::resolve_confined_path;
use cx_core::types::IndexState;
use dashmap::DashMap;
use ignore::{IncrementalIgnore, WalkBuilder};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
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
    cache_dir: Option<PathBuf>,
    restored_indexes: AtomicUsize,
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
            cache_dir: config.persist.then(dirs::cache_dir).flatten(),
            restored_indexes: AtomicUsize::new(0),
        }
    }

    pub fn store(&self) -> &Arc<IndexStore> {
        &self.store
    }

    pub fn restored_indexes(&self) -> usize {
        self.restored_indexes.load(Ordering::Relaxed)
    }

    fn current_snapshot(&self, root: &Path) -> Option<WorktreeSnapshot> {
        let snap = self.store.snapshot(root)?;
        if snap.index_state != IndexState::Ready {
            return None;
        }
        // In a linked worktree .git is a pointer file; HEAD changes outside our watcher.
        if root.join(".git").is_file()
            && git_head_short(root).is_some_and(|head| head != snap.history.head_short)
        {
            return None;
        }
        Some(snap)
    }

    /// Ensure a worktree is indexed and watched; builds synchronously on first use.
    pub fn ensure_indexed_sync(self: &Arc<Self>, canonical_root: &Path) -> WorktreeSnapshot {
        if let Some(snap) = self.current_snapshot(canonical_root) {
            return snap;
        }
        let lock = self
            .init_locks
            .entry(canonical_root.to_path_buf())
            .or_insert_with(|| Arc::new(parking_lot::Mutex::new(())))
            .clone();
        let _guard = lock.lock();
        if let Some(snap) = self.current_snapshot(canonical_root) {
            return snap;
        }
        // Queue writes that arrive during the first walk. The watcher takes this
        // same root's init lock before applying its batch.
        self.start_watcher(canonical_root);
        self.index_workspace_full(canonical_root);
        self.store.snapshot(canonical_root).unwrap_or_else(|| {
            self.index_workspace_full(canonical_root);
            self.store
                .snapshot(canonical_root)
                .expect("worktree just indexed")
        })
    }

    fn workspace_walk(&self, canonical_root: &Path) -> WalkBuilder {
        let mut builder = WalkBuilder::new(canonical_root);
        builder
            .hidden(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true);
        // Honor .gitignore in exported source trees without inheriting unrelated
        // parent rules. Inside Git, let the walker honor repository boundaries.
        if !canonical_root.ancestors().any(|p| p.join(".git").exists()) {
            builder.parents(false).require_git(false);
        }
        if !matches!(
            self.extra_ignore_file.as_str(),
            "" | ".gitignore" | ".ignore"
        ) {
            builder.add_custom_ignore_filename(&self.extra_ignore_file);
        }
        builder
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

        let disk = self
            .cache_dir
            .as_deref()
            .and_then(|dir| DiskCache::open(dir, canonical_root));
        let mut image = disk.as_ref().and_then(DiskCache::load);
        let mut all_hit = true;
        let mut parsed_files: Vec<(String, String, Arc<ParsedFile>)> = Vec::new();
        for entry in self.workspace_walk(canonical_root).build().flatten() {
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
            if let Some((fhash, parsed, hit)) =
                self.parse_cached(canonical_root, &rel_str, image.as_mut())
            {
                all_hit &= hit;
                parsed_files.push((rel_str, fhash, parsed));
            }
        }

        let history = HistorySignals::mine(canonical_root);
        let base_commit = history.head_short.clone();

        // New, deleted, ignored or changed files require new corpus statistics.
        let compiled = image.and_then(|img| img.complete(all_hit));
        let restored = compiled.is_some();
        let base = {
            let mut g = wt.write();
            g.install_snapshot(base_commit, &parsed_files, history, compiled);
            Arc::clone(&g.base_lexical)
        };
        if restored {
            self.restored_indexes.fetch_add(1, Ordering::Relaxed);
        } else if let Some(cache) = disk {
            if let Err(error) = cache.save(&parsed_files, &base.compiled) {
                debug!(%error, "skipping persistent index");
            }
        }
        info!(root = %canonical_root.display(), restored, "indexed workspace");
    }

    /// Parse a single file after verifying symlink confinement and file size limits.
    pub fn parse_file(
        &self,
        canonical_root: &Path,
        rel_path: &str,
    ) -> Option<(String, Arc<ParsedFile>)> {
        self.parse_cached(canonical_root, rel_path, None)
            .map(|(hash, file, _)| (hash, file))
    }

    fn parse_cached(
        &self,
        canonical_root: &Path,
        rel_path: &str,
        image: Option<&mut Image>,
    ) -> Option<(String, Arc<ParsedFile>, bool)> {
        let resolved = resolve_confined_path(canonical_root, rel_path).ok()?;
        if self
            .exclusions
            .is_excluded_path(resolved.strip_prefix(canonical_root).ok()?)
        {
            return None;
        }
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
        let source = String::from_utf8(bytes).ok()?;
        let cached = image.and_then(|img| img.take(rel_path, &fhash, &source));
        let hit = cached.is_some();
        if let Some(shared) = self.store.get_blob(&cache_key) {
            return Some((fhash, shared, hit));
        }
        let parsed = if let Some(file) = cached {
            file
        } else if let Some(parser) = self.parsers.parser_for(rel_path) {
            parser.parse(rel_path, &source, &fhash)
        } else {
            self.chunkers.chunk(rel_path, &source, &fhash)
        };
        let arc = Arc::new(parsed);
        self.store.put_blob(cache_key, Arc::clone(&arc));
        Some((fhash, arc, hit))
    }

    /// Re-index a single changed or deleted file into the worktree delta (§8.4).
    pub fn apply_file_change(&self, canonical_root: &Path, abs_path: &Path) {
        self.apply_changes(canonical_root, &[abs_path]);
    }

    fn apply_changes(&self, root: &Path, paths: &[impl AsRef<Path>]) {
        if paths.iter().any(|path| {
            let p = path.as_ref();
            p.starts_with(root)
                && (p.ends_with(".gitignore")
                    || p.ends_with(".ignore")
                    || p.ends_with(".git/info/exclude")
                    || (!self.extra_ignore_file.is_empty() && p.ends_with(&self.extra_ignore_file)))
        }) {
            self.index_workspace_full(root);
            return;
        }

        // Directory rules are cached by the matcher. Share them within a batch
        // only, so the next batch observes changes without a daemon restart.
        let mut matchers = self.workspace_walk(root).build_matchers();
        for path in paths {
            self.apply_delta(root, path.as_ref(), &mut matchers[0]);
        }
    }

    fn apply_delta(&self, canonical_root: &Path, abs_path: &Path, rules: &mut IncrementalIgnore) {
        let Ok(rel) = abs_path.strip_prefix(canonical_root) else {
            return;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if self.exclusions.is_excluded_path(rel) || rules.matched(rel, false).is_ignore() {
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
                if !event.kind.is_access() && !event.paths.is_empty() {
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
                    let lock = idx.init_locks.get(&r).map(|v| v.clone());
                    let _guard = lock.as_ref().map(|l| l.lock());
                    if !idx.store.contains_worktree(&r) {
                        return;
                    }
                    if head_changed {
                        let new_head = git_head_short(&r).unwrap_or_else(|| "local".into());
                        let wt = idx.store.get_or_create_worktree(&r);
                        let old_head = wt.read().base_commit.clone();
                        if new_head != old_head {
                            idx.index_workspace_full(&r);
                            return;
                        }
                    }
                    idx.apply_changes(&r, &batch);
                })
                .await;
            }
        });
    }

    pub fn stop_watcher(&self, canonical_root: &Path) {
        self.watchers.remove(canonical_root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn nested_gitignore_matches_full_walk_on_live_edits() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path().canonicalize().unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("src/output")).unwrap();
        fs::write(root.join(".gitignore"), "*.rs\n").unwrap();
        let rules = root.join("src/.gitignore");
        fs::write(&rules, "!keep.rs\noutput/\n").unwrap();
        let idx = WorkspaceIndexer::new(
            Arc::new(IndexStore::new()),
            &IndexConfig {
                persist: false,
                ..Default::default()
            },
        );
        let files = ["src/keep.rs", "src/skip.rs", "src/output/file.py"];
        for path in files {
            fs::write(root.join(path), "fn original() {}\n").unwrap();
        }
        idx.index_workspace_full(&root);
        let check = || {
            let view = idx.store.snapshot(&root).unwrap();
            for path in files {
                assert_eq!(
                    view.file_to_symbols.contains_key(path),
                    path == "src/keep.rs",
                    "{path}"
                );
            }
        };
        check();
        for path in files {
            fs::write(root.join(path), "fn changed() {}\n").unwrap();
            idx.apply_file_change(&root, &root.join(path));
        }
        check();
        assert!(idx
            .store
            .snapshot(&root)
            .unwrap()
            .block("src/keep.rs::changed")
            .is_some());
        fs::write(&rules, "!skip.rs\noutput/\n").unwrap();
        idx.apply_file_change(&root, &rules);
        let view = idx.store.snapshot(&root).unwrap();
        assert!(view.block("src/keep.rs::changed").is_none());
        assert!(view.block("src/skip.rs::changed").is_some());
        fs::remove_file(&rules).unwrap();
        idx.apply_file_change(&root, &rules);
        let view = idx.store.snapshot(&root).unwrap();
        assert!(view.block("src/skip.rs::changed").is_none());
        assert!(view.file_to_symbols.contains_key("src/output/file.py"));
    }

    #[test]
    fn gitignore_and_existing_extra_rules_both_apply_without_git_metadata() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path().canonicalize().unwrap();
        fs::write(root.join(".gitignore"), "git_skip.rs\n").unwrap();
        fs::write(root.join(".cxignore"), "legacy_skip.rs\n").unwrap();
        let idx = WorkspaceIndexer::new(
            Arc::new(IndexStore::new()),
            &IndexConfig {
                persist: false,
                ..Default::default()
            },
        );
        for path in ["git_skip.rs", "legacy_skip.rs", "visible.rs"] {
            fs::write(root.join(path), "fn sample() {}\n").unwrap();
        }
        idx.index_workspace_full(&root);
        for path in ["git_skip.rs", "legacy_skip.rs"] {
            assert!(!idx
                .store
                .snapshot(&root)
                .unwrap()
                .file_to_symbols
                .contains_key(path));
            idx.apply_file_change(&root, &root.join(path));
            assert!(!idx
                .store
                .snapshot(&root)
                .unwrap()
                .file_to_symbols
                .contains_key(path));
        }
        assert!(idx
            .store
            .snapshot(&root)
            .unwrap()
            .block("visible.rs::sample")
            .is_some());
    }

    #[test]
    fn persisted_base_validates_live_files_and_recovers_from_corruption() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path().canonicalize().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let build = || {
            let mut idx =
                WorkspaceIndexer::new(Arc::new(IndexStore::new()), &IndexConfig::default());
            idx.cache_dir = Some(cache.path().to_path_buf());
            idx.index_workspace_full(&root);
            idx
        };
        fs::write(root.join("a.rs"), "fn lookup_value() -> u32 { 11 }\n").unwrap();
        fs::write(root.join("b.rs"), "fn keep_me() {}\n").unwrap();
        fs::write(root.join(".env"), "PRIVATE_TEST_MARKER=1").unwrap();
        let cold = build();
        let warm = build();
        assert_eq!(cold.restored_indexes(), 0);
        assert_eq!(warm.restored_indexes(), 1);
        let snapshot = |idx: &WorkspaceIndexer| idx.store.snapshot(&root).unwrap();
        let warm_view = snapshot(&warm);
        assert!(warm_view
            .block("a.rs::lookup_value")
            .unwrap()
            .body
            .contains("11"));
        assert!(!warm_view.file_to_symbols.contains_key(".env"));
        let scores = |idx: &WorkspaceIndexer| {
            snapshot(idx)
                .search_lexical(&["lookup".into()], 10)
                .into_iter()
                .map(|h| (h.symbol_id, h.total_score))
                .collect::<Vec<_>>()
        };
        assert_eq!(scores(&cold), scores(&warm));
        fs::write(root.join("a.rs"), "fn lookup_value() -> u32 { 22 }\n").unwrap();
        for idx in [&cold, &warm] {
            idx.apply_file_change(&root, &root.join("a.rs"));
        }
        assert_eq!(scores(&cold), scores(&warm));
        fs::write(root.join(".gitignore"), "b.rs\n").unwrap();
        let changed = build();
        assert_eq!(changed.restored_indexes(), 0);
        let view = snapshot(&changed);
        assert!(view
            .block("a.rs::lookup_value")
            .unwrap()
            .body
            .contains("22"));
        assert!(view.block("b.rs::keep_me").is_none());
        fs::remove_file(root.join("a.rs")).unwrap();
        let deleted = build();
        assert!(scores(&deleted).is_empty());
        let dir = cache.path().join("cx-index-cache");
        let path = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        fs::write(&path, "truncated").unwrap();
        assert_eq!(build().restored_indexes(), 0);
        assert_eq!(build().restored_indexes(), 1);
    }
}
