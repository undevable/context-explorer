use crate::assembler::ContextAssembler;
use crate::lsp::{language_for_path, LspManager};
use crate::model_port::{build_model_adapter, DecisionModelPort};
use crate::normalizer::QueryNormalizer;
use crate::relevance::{RelevanceEngine, ScoreRequest, ScoringThresholds};
use crate::resolver::SymbolResolver;
use crate::retriever::{CandidateRetriever, MAX_CANDIDATES};
use cx_core::config::Config;
use cx_core::metrics::{ExploreMetricSample, Metrics};
use cx_core::security::{validate_workspace_root, CxError};
use cx_core::types::{
    DegradedReason, DirectorySummary, ExploreCodebaseInput, ExploreCodebaseOutput, ExploreStats,
    IndexState, Level, ResolveSymbolInput, ResolveSymbolOutput, WorkspaceOverviewInput,
    WorkspaceOverviewOutput,
};
use cx_index::indexer::WorkspaceIndexer;
use cx_index::store::IndexStore;
use dashmap::DashMap;
use parking_lot::RwLock;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tracing::{info, warn};
use uuid::Uuid;

const CACHE_TTL: Duration = Duration::from_secs(60);
const MAX_CACHE_ENTRIES: usize = 512;

struct QueueGuard(Arc<AtomicUsize>);

impl Drop for QueueGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Sections changed by [`EngineService::apply_config`] and those that still need a restart.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ConfigReloadReport {
    pub changed: Vec<String>,
    pub restart_required: Vec<String>,
}

fn section_changed<T: Serialize>(old: &T, new: &T) -> bool {
    serde_json::to_value(old).ok() != serde_json::to_value(new).ok()
}

struct CachedExplore {
    output: ExploreCodebaseOutput,
    baseline_file_tokens: usize,
    inserted_at: Instant,
}

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub session_id: String,
    pub client_name: String,
    pub pid: u32,
    pub workspaces: HashSet<PathBuf>,
}

/// Coordinates sessions, worktrees, machine-wide model queue, deadlines, degraded fallback,
/// and cross-session result cache (§6.2, §8.1, §8.2, §11.2).
pub struct EngineService {
    config: RwLock<Arc<Config>>,
    pub indexer: Arc<WorkspaceIndexer>,
    model: RwLock<Arc<dyn DecisionModelPort>>,
    pub normalizer: QueryNormalizer,
    pub retriever: CandidateRetriever,
    pub relevance: RelevanceEngine,
    pub lsp: Arc<LspManager>,
    pub metrics: Arc<Metrics>,

    model_semaphore: Arc<Semaphore>,
    queued_requests: Arc<AtomicUsize>,
    result_cache: DashMap<String, CachedExplore>,

    sessions: DashMap<String, SessionInfo>,
    last_session_disconnect: parking_lot::Mutex<Option<Instant>>,
    started_at: Instant,
}

impl EngineService {
    pub fn new(config: Config) -> Self {
        let model = build_model_adapter(&config.model);
        Self::with_model(config, model)
    }

    pub fn with_model(config: Config, model: Arc<dyn DecisionModelPort>) -> Self {
        let store = Arc::new(IndexStore::new());
        let indexer = Arc::new(WorkspaceIndexer::new(store, &config.index));
        let max_conc = config.limits.max_concurrent_model_requests.max(1);
        let lsp = Arc::new(LspManager::new(config.lsp.clone()));

        Self {
            config: RwLock::new(Arc::new(config)),
            indexer,
            model: RwLock::new(model),
            normalizer: QueryNormalizer::new(),
            retriever: CandidateRetriever::new(),
            relevance: RelevanceEngine::new(ScoringThresholds::default()),
            lsp,
            metrics: Arc::new(Metrics::new()),
            model_semaphore: Arc::new(Semaphore::new(max_conc)),
            queued_requests: Arc::new(AtomicUsize::new(0)),
            result_cache: DashMap::new(),
            sessions: DashMap::new(),
            last_session_disconnect: parking_lot::Mutex::new(None),
            started_at: Instant::now(),
        }
    }

    /// Current configuration snapshot (cheap `Arc` clone; replaced atomically on reload).
    pub fn config(&self) -> Arc<Config> {
        Arc::clone(&self.config.read())
    }

    /// Current decision model adapter.
    pub fn model(&self) -> Arc<dyn DecisionModelPort> {
        Arc::clone(&self.model.read())
    }

    /// Apply a new configuration without restarting `cxd`.
    ///
    /// Workspaces, model, limits (except `max_concurrent_model_requests`), LSP, daemon idle
    /// timers and observability apply immediately; `daemon.socket`, `index.*` and
    /// `limits.max_concurrent_model_requests` need a daemon restart.
    pub fn apply_config(&self, new: Config) -> ConfigReloadReport {
        let old = self.config();
        let mut report = ConfigReloadReport::default();

        if section_changed(&old.workspaces, &new.workspaces) {
            report.changed.push("workspaces".into());
        }
        if section_changed(&old.model, &new.model) {
            report.changed.push("model".into());
            let model = build_model_adapter(&new.model);
            if new.model.warmup_on_start && !self.sessions.is_empty() {
                let m = Arc::clone(&model);
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let _ = m.warmup().await;
                    });
                }
            }
            *self.model.write() = model;
        }
        if section_changed(&old.limits, &new.limits) {
            report.changed.push("limits".into());
            if old.limits.max_concurrent_model_requests != new.limits.max_concurrent_model_requests
            {
                report
                    .restart_required
                    .push("limits.max_concurrent_model_requests".into());
            }
        }
        if section_changed(&old.lsp, &new.lsp) {
            report.changed.push("lsp".into());
            self.lsp.set_config(new.lsp.clone());
            if !new.lsp.enabled {
                let lsp = Arc::clone(&self.lsp);
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move { lsp.shutdown_all().await });
                }
            }
        }
        if section_changed(&old.daemon, &new.daemon) {
            report.changed.push("daemon".into());
            if old.daemon.socket != new.daemon.socket {
                report.restart_required.push("daemon.socket".into());
            }
        }
        if section_changed(&old.index, &new.index) {
            report.changed.push("index".into());
            report.restart_required.push("index".into());
        }
        if section_changed(&old.observability, &new.observability) {
            report.changed.push("observability".into());
        }

        if !report.changed.is_empty() {
            self.result_cache.clear();
            *self.config.write() = Arc::new(new);
            info!(changed = ?report.changed, restart_required = ?report.restart_required, "config reloaded");
        }
        report
    }

    pub fn register_session(&self, client_name: String, pid: u32) -> String {
        let session_id = Uuid::new_v4().to_string();
        self.sessions.insert(
            session_id.clone(),
            SessionInfo {
                session_id: session_id.clone(),
                client_name,
                pid,
                workspaces: HashSet::new(),
            },
        );
        *self.last_session_disconnect.lock() = None;

        // Fire-and-forget warm-up request if enabled (§8.5, §10).
        if self.config().model.warmup_on_start {
            let model = self.model();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = model.warmup().await;
                });
            }
        }
        session_id
    }

    pub fn unregister_session(&self, session_id: &str) {
        self.sessions.remove(session_id);
        if self.sessions.is_empty() {
            *self.last_session_disconnect.lock() = Some(Instant::now());
        }
    }

    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    pub fn should_idle_exit(&self) -> bool {
        if !self.sessions.is_empty() {
            return false;
        }
        let idle_since = self
            .last_session_disconnect
            .lock()
            .unwrap_or(self.started_at);
        idle_since.elapsed() >= self.config().daemon.idle_exit
    }

    pub fn evict_idle_worktrees(&self) -> usize {
        let mut active = HashSet::new();
        for entry in self.sessions.iter() {
            active.extend(entry.value().workspaces.iter().cloned());
        }
        let evicted = self
            .indexer
            .store()
            .evict_idle_worktrees(self.config().daemon.worktree_idle_evict, &active);
        for root in &evicted {
            self.indexer.stop_watcher(root);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let lsp = Arc::clone(&self.lsp);
                let r = root.clone();
                handle.spawn(async move {
                    lsp.evict_workspace(&r).await;
                });
            }
        }
        evicted.len()
    }

    pub fn queued_request_count(&self) -> usize {
        self.queued_requests.load(Ordering::SeqCst)
    }

    /// Execute `explore_codebase` end-to-end (§8.1, §8.2, §9.1).
    pub async fn explore_codebase(
        &self,
        session_id: Option<&str>,
        input: ExploreCodebaseInput,
    ) -> Result<ExploreCodebaseOutput, CxError> {
        let started = Instant::now();
        let config = self.config();
        let deadline = started + Duration::from_millis(config.limits.deadline_ms.max(200));

        input
            .validate(config.limits.client_max_output_tokens)
            .map_err(CxError::InvalidInput)?;

        let canonical_root =
            validate_workspace_root(&input.workspace_root, &config.workspaces.allow)?;

        if let Some(sid) = session_id {
            if let Some(mut sess) = self.sessions.get_mut(sid) {
                sess.workspaces.insert(canonical_root.clone());
            }
        }

        // Ensure worktree is indexed and watched.
        let indexer = Arc::clone(&self.indexer);
        let root_for_idx = canonical_root.clone();
        let snapshot =
            tokio::task::spawn_blocking(move || indexer.ensure_indexed_sync(&root_for_idx))
                .await
                .map_err(|e| CxError::Internal(e.to_string()))?;

        if snapshot.blocks.is_empty() && snapshot.index_state == IndexState::Warming {
            return Err(CxError::WorkspaceNotIndexed(
                canonical_root.display().to_string(),
            ));
        }

        // Shared result cache check (§6.2, §11.2).
        let ws_name = canonical_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("workspace")
            .to_string();
        let cache_key = compute_cache_key(
            &canonical_root,
            snapshot.generation,
            &snapshot.index_version,
            &input,
        );
        if let Some(entry) = self.result_cache.get(&cache_key) {
            if entry.inserted_at.elapsed() <= CACHE_TTL {
                let mut cached = entry.output.clone();
                let baseline_tokens = entry.baseline_file_tokens;
                cached.stats.latency_ms = started.elapsed().as_millis() as u64;
                let (full_blocks, skeleton_blocks) = count_block_levels(&cached.blocks);
                self.metrics.record_explore(ExploreMetricSample {
                    workspace: ws_name,
                    intent: input.intent.clone(),
                    latency_ms: cached.stats.latency_ms,
                    degraded_reason: cached.stats.degraded_reason,
                    widened: cached.stats.widened_query,
                    budget_exhausted: cached.stats.budget_exhausted,
                    cache_hit: true,
                    returned_tokens: cached.stats.estimated_tokens,
                    baseline_tokens,
                    full_blocks,
                    skeleton_blocks,
                    max_p_full: cached.stats.max_p_full,
                    low_confidence: cached.low_confidence_hint.is_some(),
                });
                return Ok(cached);
            }
            drop(entry);
            self.result_cache.remove(&cache_key);
        }

        // 1. Normalize query + retrieve candidates.
        let normalized = self.normalizer.normalize(&input);
        let candidates =
            self.retriever
                .retrieve(&normalized, input.task_type, &snapshot, MAX_CANDIDATES);
        let pinned_count = candidates.iter().filter(|c| c.pinned).count();

        // Lazily start LSP for the top code candidate's language without blocking.
        if config.lsp.enabled {
            if let Some(lang) = candidates
                .iter()
                .find_map(|c| language_for_path(&c.block.file_path))
            {
                self.lsp.ensure_started(&canonical_root, lang);
            }
        }

        // A direct lookup must not wait behind unrelated model requests.
        let direct =
            if config.limits.adaptive_reranking && snapshot.index_state == IndexState::Ready {
                RelevanceEngine::exact_lookup(&normalized, input.task_type, &candidates)
            } else {
                None
            };
        let exact_lookup = direct.is_some();
        let mut degraded_reason: Option<DegradedReason> = None;
        let outcome = if let Some(outcome) = direct {
            outcome
        } else if snapshot.index_state == IndexState::Warming {
            degraded_reason = Some(DegradedReason::IndexWarming);
            RelevanceEngine::degraded_from_candidates(&candidates)
        } else {
            let queued_before = self.queued_requests.fetch_add(1, Ordering::SeqCst);
            let _queue_guard = QueueGuard(Arc::clone(&self.queued_requests));
            let remaining = deadline.saturating_duration_since(Instant::now());
            let max_conc = config.limits.max_concurrent_model_requests.max(1);
            // Estimate ~600ms per queued batch ahead of us; if wait would blow deadline, degrade immediately.
            let batches_ahead = queued_before / max_conc;
            let est_wait = Duration::from_millis((batches_ahead as u64) * 600);
            if remaining <= Duration::from_millis(250) && queued_before == 0 {
                degraded_reason = Some(DegradedReason::Deadline);
                RelevanceEngine::degraded_from_candidates(&candidates)
            } else if est_wait + Duration::from_millis(250) >= remaining {
                degraded_reason = Some(DegradedReason::QueueTimeout);
                RelevanceEngine::degraded_from_candidates(&candidates)
            } else {
                let acquire = tokio::time::timeout(
                    remaining.saturating_sub(Duration::from_millis(200)),
                    self.model_semaphore.acquire(),
                )
                .await;

                match acquire {
                    Ok(Ok(_permit)) => {
                        let model = self.model();
                        let req = ScoreRequest {
                            adaptive: config.limits.adaptive_reranking,
                            model: model.as_ref(),
                            retriever: &self.retriever,
                            query: &normalized,
                            task_type: input.task_type,
                            snapshot: &snapshot,
                            candidates: &candidates,
                            deadline,
                            trace_dir: config.observability.trace_dir.as_deref(),
                        };
                        match self.relevance.score_candidates(req).await {
                            Ok(o) => o,
                            Err(err) => {
                                warn!(error = %err, "decision model failed; serving degraded response");
                                degraded_reason = Some(err.to_degraded_reason());
                                RelevanceEngine::degraded_from_candidates(&candidates)
                            }
                        }
                    }
                    _ => {
                        degraded_reason = Some(DegradedReason::QueueTimeout);
                        RelevanceEngine::degraded_from_candidates(&candidates)
                    }
                }
            }
        };

        // 3. Optional LSP enrichment + context assembly from disk (§8.1).
        let lsp_related = if config.lsp.enabled {
            let remaining = deadline.saturating_duration_since(Instant::now());
            self.lsp
                .enrich_blocks(
                    &canonical_root,
                    &snapshot,
                    &outcome.scored_blocks,
                    remaining,
                )
                .await
        } else {
            Vec::new()
        };

        let assembly = ContextAssembler::assemble_with_lsp(
            &canonical_root,
            &snapshot,
            &outcome.scored_blocks,
            input.token_budget,
            &lsp_related,
        );

        let latency_ms = started.elapsed().as_millis() as u64;
        let output = ExploreCodebaseOutput {
            stats: ExploreStats {
                exact_lookup,
                index_version: snapshot.index_version.clone(),
                index_state: snapshot.index_state,
                candidates: candidates.len(),
                scored: outcome.scored_count,
                pinned: pinned_count,
                degraded: degraded_reason.is_some(),
                degraded_reason,
                widened_query: outcome.widened_query,
                latency_ms,
                estimated_tokens: assembly.estimated_tokens,
                budget_exhausted: assembly.budget_exhausted,
                max_p_full: outcome.max_p_full,
            },
            blocks: assembly.blocks,
            resolved_workspace_root: resolved_root_if_narrowed(
                &input.workspace_root,
                &canonical_root,
            ),
            low_confidence_hint: outcome.low_confidence_hint,
        };

        // Cache only healthy non-degraded results across sessions, with bounded capacity.
        if snapshot.index_state == IndexState::Ready && degraded_reason.is_none() {
            if self.result_cache.len() >= MAX_CACHE_ENTRIES {
                self.result_cache
                    .retain(|_, v| v.inserted_at.elapsed() <= CACHE_TTL);
                if self.result_cache.len() >= MAX_CACHE_ENTRIES {
                    if let Some(first_key) =
                        self.result_cache.iter().next().map(|e| e.key().clone())
                    {
                        self.result_cache.remove(&first_key);
                    }
                }
            }
            self.result_cache.insert(
                cache_key,
                CachedExplore {
                    output: output.clone(),
                    baseline_file_tokens: assembly.baseline_file_tokens,
                    inserted_at: Instant::now(),
                },
            );
        }

        let (full_blocks, skeleton_blocks) = count_block_levels(&output.blocks);
        self.metrics.record_explore(ExploreMetricSample {
            workspace: ws_name,
            intent: input.intent,
            latency_ms,
            degraded_reason,
            widened: outcome.widened_query,
            budget_exhausted: assembly.budget_exhausted,
            cache_hit: false,
            returned_tokens: assembly.estimated_tokens,
            baseline_tokens: assembly.baseline_file_tokens,
            full_blocks,
            skeleton_blocks,
            max_p_full: outcome.max_p_full,
            low_confidence: output.low_confidence_hint.is_some(),
        });

        info!(
            workspace = %canonical_root.display(),
            index_version = %output.stats.index_version,
            candidates = output.stats.candidates,
            returned = output.blocks.len(),
            degraded = output.stats.degraded,
            latency_ms = latency_ms,
            "explore_codebase completed"
        );

        Ok(output)
    }

    /// Execute `resolve_symbol` (§8.3, §9.2).
    pub async fn resolve_symbol(
        &self,
        session_id: Option<&str>,
        input: ResolveSymbolInput,
    ) -> Result<ResolveSymbolOutput, CxError> {
        input.validate().map_err(CxError::InvalidInput)?;
        let canonical_root =
            validate_workspace_root(&input.workspace_root, &self.config().workspaces.allow)?;

        if let Some(sid) = session_id {
            if let Some(mut sess) = self.sessions.get_mut(sid) {
                sess.workspaces.insert(canonical_root.clone());
            }
        }

        let indexer = Arc::clone(&self.indexer);
        let root_for_idx = canonical_root.clone();
        let snapshot =
            tokio::task::spawn_blocking(move || indexer.ensure_indexed_sync(&root_for_idx))
                .await
                .map_err(|e| CxError::Internal(e.to_string()))?;

        let mut out = SymbolResolver::resolve(&canonical_root, &snapshot, &input);
        out.resolved_workspace_root =
            resolved_root_if_narrowed(&input.workspace_root, &canonical_root);
        self.metrics.record_resolve(out.status);
        Ok(out)
    }

    /// Execute optional `workspace_overview` (deterministic, zero model calls).
    pub async fn workspace_overview(
        &self,
        session_id: Option<&str>,
        input: WorkspaceOverviewInput,
    ) -> Result<WorkspaceOverviewOutput, CxError> {
        input.validate().map_err(CxError::InvalidInput)?;
        let canonical_root =
            validate_workspace_root(&input.workspace_root, &self.config().workspaces.allow)?;

        if let Some(sid) = session_id {
            if let Some(mut sess) = self.sessions.get_mut(sid) {
                sess.workspaces.insert(canonical_root.clone());
            }
        }

        let indexer = Arc::clone(&self.indexer);
        let root_for_idx = canonical_root.clone();
        let snapshot =
            tokio::task::spawn_blocking(move || indexer.ensure_indexed_sync(&root_for_idx))
                .await
                .map_err(|e| CxError::Internal(e.to_string()))?;

        let mut languages: BTreeMap<String, usize> = BTreeMap::new();
        let mut dir_files: HashMap<String, usize> = HashMap::new();
        let mut dir_blocks: HashMap<String, usize> = HashMap::new();
        let mut dir_syms: HashMap<String, Vec<String>> = HashMap::new();

        for (rel_path, syms) in snapshot.file_to_symbols.iter() {
            let ext = std::path::Path::new(rel_path)
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_else(|| "other".to_string());
            *languages.entry(ext).or_insert(0) += 1;

            let dir_key = directory_bucket(rel_path, input.max_depth);
            *dir_files.entry(dir_key.clone()).or_insert(0) += 1;

            let mut live_count = 0usize;
            for sym_id in syms {
                if let Some(b) = snapshot.block(sym_id) {
                    live_count += 1;
                    let entry = dir_syms.entry(dir_key.clone()).or_default();
                    if entry.len() < 4 && !b.name.is_empty() && !entry.contains(&b.name) {
                        entry.push(b.name.clone());
                    }
                }
            }
            *dir_blocks.entry(dir_key).or_insert(0) += live_count;
        }

        let mut directories: Vec<DirectorySummary> = dir_files
            .into_iter()
            .map(|(path, files)| {
                let blocks = dir_blocks.get(&path).copied().unwrap_or(0);
                let top_symbols = dir_syms.remove(&path).unwrap_or_default();
                DirectorySummary {
                    path,
                    files,
                    blocks,
                    top_symbols,
                }
            })
            .collect();
        directories.sort_by(|a, b| b.blocks.cmp(&a.blocks).then_with(|| a.path.cmp(&b.path)));
        directories.truncate(input.max_entries);

        let mut hub_files: Vec<String> = snapshot.graph.hub_files.iter().cloned().collect();
        hub_files.sort();

        let total_blocks = snapshot
            .blocks
            .keys()
            .filter(|id| !snapshot.tombstones.contains(*id))
            .count();

        Ok(WorkspaceOverviewOutput {
            index_version: snapshot.index_version.clone(),
            total_files: snapshot.file_to_symbols.len(),
            total_blocks,
            languages,
            hub_files,
            directories,
            resolved_workspace_root: resolved_root_if_narrowed(
                &input.workspace_root,
                &canonical_root,
            ),
        })
    }
}

/// The resolved root when `validate_workspace_root` narrowed a parent folder to an allowed
/// repository inside it, so callers know which root `file_path`s are relative to.
fn resolved_root_if_narrowed(requested: &str, canonical_root: &Path) -> Option<String> {
    match std::fs::canonicalize(requested) {
        Ok(req) if req == canonical_root => None,
        _ => Some(canonical_root.display().to_string()),
    }
}

fn count_block_levels(blocks: &[cx_core::types::OutputBlock]) -> (usize, usize) {
    let mut full = 0usize;
    let mut skel = 0usize;
    for b in blocks {
        match b.level {
            Level::Full => full += 1,
            Level::Skeleton => skel += 1,
        }
    }
    (full, skel)
}

fn directory_bucket(rel_path: &str, max_depth: usize) -> String {
    let parts: Vec<&str> = rel_path.split('/').collect();
    if parts.len() <= 1 {
        return ".".to_string();
    }
    let dir_parts = &parts[..parts.len() - 1];
    let take = dir_parts.len().min(max_depth);
    dir_parts[..take].join("/")
}

fn compute_cache_key(
    root: &std::path::Path,
    generation: u64,
    index_version: &str,
    input: &ExploreCodebaseInput,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(generation.to_le_bytes());
    hasher.update(root.to_string_lossy().as_bytes());
    hasher.update(b"|");
    hasher.update(index_version.as_bytes());
    hasher.update(b"|");
    if let Ok(js) = serde_json::to_vec(input) {
        hasher.update(&js);
    }
    hex::encode(hasher.finalize())
}
