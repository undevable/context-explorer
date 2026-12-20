use crate::git_history::HistorySignals;
use crate::graph::CodeGraph;
use crate::lexical::{CompiledBm25s, LexicalHit, LexicalIndex};
use crate::parsers::ParsedFile;
use cx_core::types::{Block, BlockTag, IndexState};
use dashmap::DashMap;
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Content-addressed shared block store + per-worktree state (§7.4).
pub struct IndexStore {
    /// Content-addressed cache: `file_hash` (or git blob hash) -> parsed file.
    /// Identical files across worktrees share parsed blocks.
    blob_store: DashMap<String, Arc<ParsedFile>>,
    /// Per-worktree live index state, keyed by canonical workspace_root.
    worktrees: DashMap<PathBuf, Arc<RwLock<WorktreeState>>>,
}

/// Consistent point-in-time snapshot of a worktree index for a single request (§11.2).
#[derive(Debug, Clone)]
pub struct WorktreeSnapshot {
    pub generation: u64,
    pub workspace_root: PathBuf,
    pub index_version: String,
    pub index_state: IndexState,
    pub blocks: Arc<HashMap<String, Block>>,
    pub file_to_symbols: Arc<HashMap<String, Vec<String>>>,
    pub base_lexical: Arc<LexicalIndex>,
    pub delta_lexical: Arc<LexicalIndex>,
    pub tombstones: Arc<HashSet<String>>,
    pub graph: Arc<CodeGraph>,
    pub history: Arc<HistorySignals>,
    pub recent_edits: HashSet<String>,
}

impl WorktreeSnapshot {
    pub fn search_lexical(&self, terms: &[String], limit: usize) -> Vec<LexicalHit> {
        LexicalIndex::search_layered(
            &self.base_lexical,
            &self.delta_lexical,
            &self.tombstones,
            terms,
            limit,
        )
    }

    /// Whether `term` occurs anywhere in the base or delta lexical vocabulary.
    pub fn has_term(&self, term: &str) -> bool {
        self.base_lexical.compiled.vocab.contains_key(term)
            || self.delta_lexical.compiled.vocab.contains_key(term)
    }

    pub fn block(&self, symbol_id: &str) -> Option<&Block> {
        if self.tombstones.contains(symbol_id) {
            return None;
        }
        self.blocks.get(symbol_id)
    }
}

pub struct WorktreeState {
    generation: u64,
    pub workspace_root: PathBuf,
    pub base_commit: String,
    pub delta_version: u64,
    pub index_state: IndexState,
    /// relative_path -> file_hash
    pub path_map: HashMap<String, String>,
    /// relative_path -> imports
    pub file_imports: HashMap<String, Vec<String>>,
    /// active symbol_id -> Block
    pub blocks: Arc<HashMap<String, Block>>,
    /// relative_path -> symbol_ids currently belonging to that file
    pub file_to_symbols: Arc<HashMap<String, Vec<String>>>,
    pub base_lexical: Arc<LexicalIndex>,
    pub delta_lexical: Arc<LexicalIndex>,
    pub tombstones: Arc<HashSet<String>>,
    pub graph: Arc<CodeGraph>,
    pub history: Arc<HistorySignals>,
    pub recent_edits: HashMap<String, Instant>,
    pub last_accessed: parking_lot::Mutex<Instant>,
    pub delta_file_count: usize,
}

impl WorktreeState {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self {
            generation: 0,
            workspace_root,
            base_commit: "warming".to_string(),
            delta_version: 0,
            index_state: IndexState::Warming,
            path_map: HashMap::new(),
            file_imports: HashMap::new(),
            blocks: Arc::new(HashMap::new()),
            file_to_symbols: Arc::new(HashMap::new()),
            base_lexical: Arc::new(LexicalIndex::new()),
            delta_lexical: Arc::new(LexicalIndex::new()),
            tombstones: Arc::new(HashSet::new()),
            graph: Arc::new(CodeGraph::default()),
            history: Arc::new(HistorySignals::default()),
            recent_edits: HashMap::new(),
            last_accessed: parking_lot::Mutex::new(Instant::now()),
            delta_file_count: 0,
        }
    }

    pub fn index_version(&self) -> String {
        format!("base:{}+delta:{}", self.base_commit, self.delta_version)
    }

    pub fn snapshot(&self) -> WorktreeSnapshot {
        *self.last_accessed.lock() = Instant::now();
        let cutoff = Instant::now().checked_sub(Duration::from_secs(30 * 60));
        let recent_edits: HashSet<String> = self
            .recent_edits
            .iter()
            .filter(|(_, ts)| cutoff.map(|c| **ts >= c).unwrap_or(true))
            .map(|(p, _)| p.clone())
            .collect();

        WorktreeSnapshot {
            generation: self.generation,
            workspace_root: self.workspace_root.clone(),
            index_version: self.index_version(),
            index_state: self.index_state,
            blocks: Arc::clone(&self.blocks),
            file_to_symbols: Arc::clone(&self.file_to_symbols),
            base_lexical: Arc::clone(&self.base_lexical),
            delta_lexical: Arc::clone(&self.delta_lexical),
            tombstones: Arc::clone(&self.tombstones),
            graph: Arc::clone(&self.graph),
            history: Arc::clone(&self.history),
            recent_edits,
        }
    }

    /// Apply a full base index build atomically.
    pub fn install_base(
        &mut self,
        base_commit: String,
        files: Vec<(String, String, Arc<ParsedFile>)>,
        history: HistorySignals,
    ) {
        self.install_snapshot(base_commit, &files, history, None);
    }

    pub(crate) fn install_snapshot(
        &mut self,
        base_commit: String,
        files: &[(String, String, Arc<ParsedFile>)],
        history: HistorySignals,
        restored: Option<CompiledBm25s>,
    ) {
        let mut path_map = HashMap::new();
        let mut file_imports = HashMap::new();
        let mut blocks = HashMap::new();
        let mut file_to_symbols = HashMap::new();
        let mut base_lex = LexicalIndex::new();
        let mut all_files = HashSet::new();

        for (rel_path, fhash, parsed) in files {
            all_files.insert(rel_path.clone());
            path_map.insert(rel_path.clone(), fhash.clone());
            file_imports.insert(rel_path.clone(), parsed.imports.clone());
            let mut syms = Vec::with_capacity(parsed.blocks.len());
            for b in &parsed.blocks {
                if restored.is_none() {
                    base_lex.upsert(b);
                }
                syms.push(b.symbol_id.clone());
                blocks.insert(b.symbol_id.clone(), b.clone());
            }
            file_to_symbols.insert(rel_path.clone(), syms);
        }
        if let Some(compiled) = restored {
            base_lex.compiled = compiled;
        } else {
            base_lex.compile();
        }

        let graph = CodeGraph::rebuild(blocks.values(), &file_imports, &all_files);
        // Tag blocks in hub files with `BlockTag::Hub` (§7.1).
        for b in blocks.values_mut() {
            if graph.hub_files.contains(&b.file_path) {
                b.tags.insert(BlockTag::Hub);
            }
        }

        // A rebuild or eviction can reuse the same HEAD and delta number with new contents.
        static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
        self.generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
        self.base_commit = base_commit;
        self.delta_version = 0;
        self.delta_file_count = 0;
        self.path_map = path_map;
        self.file_imports = file_imports;
        self.blocks = Arc::new(blocks);
        self.file_to_symbols = Arc::new(file_to_symbols);
        self.base_lexical = Arc::new(base_lex);
        self.delta_lexical = Arc::new(LexicalIndex::new());
        self.tombstones = Arc::new(HashSet::new());
        self.graph = Arc::new(graph);
        self.history = Arc::new(history);
        self.index_state = IndexState::Ready;
    }

    /// Copy-on-write delta upsert for a modified or created file (§8.4, §11.2).
    pub fn upsert_file_delta(&mut self, rel_path: &str, fhash: String, parsed: Arc<ParsedFile>) {
        let mut delta_lex = (*self.delta_lexical).clone();
        let mut tombstones = (*self.tombstones).clone();
        let blocks = Arc::make_mut(&mut self.blocks);
        let file_to_symbols = Arc::make_mut(&mut self.file_to_symbols);

        // Tombstone previous blocks from this file.
        if let Some(old_syms) = file_to_symbols.remove(rel_path) {
            for sym in old_syms {
                blocks.remove(&sym);
                delta_lex.remove(&sym);
                tombstones.insert(sym);
            }
        }

        let mut new_syms = Vec::with_capacity(parsed.blocks.len());
        for b in &parsed.blocks {
            tombstones.remove(&b.symbol_id);
            delta_lex.upsert(b);
            new_syms.push(b.symbol_id.clone());
            blocks.insert(b.symbol_id.clone(), b.clone());
        }

        self.path_map.insert(rel_path.to_string(), fhash);
        self.file_imports
            .insert(rel_path.to_string(), parsed.imports.clone());
        file_to_symbols.insert(rel_path.to_string(), new_syms);
        delta_lex.compile_with_corpus_stats(Some(&self.base_lexical));
        self.delta_lexical = Arc::new(delta_lex);
        self.tombstones = Arc::new(tombstones);
        self.recent_edits
            .insert(rel_path.to_string(), Instant::now());
        self.delta_version += 1;
        self.delta_file_count += 1;

        // Recompute code graph incrementally.
        let all_files: HashSet<String> = self.path_map.keys().cloned().collect();
        let graph = CodeGraph::rebuild(blocks.values(), &self.file_imports, &all_files);
        for b in blocks.values_mut() {
            if graph.hub_files.contains(&b.file_path) {
                b.tags.insert(BlockTag::Hub);
            } else {
                b.tags.remove(&BlockTag::Hub);
            }
        }
        self.graph = Arc::new(graph);
    }

    /// Tombstone all blocks belonging to a deleted file (§8.4).
    pub fn remove_file_delta(&mut self, rel_path: &str) {
        let mut delta_lex = (*self.delta_lexical).clone();
        let mut tombstones = (*self.tombstones).clone();
        let blocks = Arc::make_mut(&mut self.blocks);
        let file_to_symbols = Arc::make_mut(&mut self.file_to_symbols);

        let had_entry =
            file_to_symbols.contains_key(rel_path) || self.path_map.contains_key(rel_path);
        if let Some(old_syms) = file_to_symbols.remove(rel_path) {
            for sym in old_syms {
                blocks.remove(&sym);
                delta_lex.remove(&sym);
                tombstones.insert(sym);
            }
        }
        self.path_map.remove(rel_path);
        self.file_imports.remove(rel_path);
        if !had_entry {
            return;
        }
        delta_lex.compile_with_corpus_stats(Some(&self.base_lexical));
        self.delta_lexical = Arc::new(delta_lex);
        self.tombstones = Arc::new(tombstones);
        self.delta_version += 1;
        self.delta_file_count += 1;

        let all_files: HashSet<String> = self.path_map.keys().cloned().collect();
        let graph = CodeGraph::rebuild(blocks.values(), &self.file_imports, &all_files);
        for b in blocks.values_mut() {
            if graph.hub_files.contains(&b.file_path) {
                b.tags.insert(BlockTag::Hub);
            } else {
                b.tags.remove(&BlockTag::Hub);
            }
        }
        self.graph = Arc::new(graph);
    }
}

impl Default for IndexStore {
    fn default() -> Self {
        Self::new()
    }
}

impl IndexStore {
    pub fn new() -> Self {
        Self {
            blob_store: DashMap::new(),
            worktrees: DashMap::new(),
        }
    }

    pub fn get_blob(&self, fhash: &str) -> Option<Arc<ParsedFile>> {
        self.blob_store.get(fhash).map(|v| Arc::clone(v.value()))
    }

    pub fn put_blob(&self, fhash: String, parsed: Arc<ParsedFile>) {
        const MAX_BLOBS: usize = 20_000;
        if self.blob_store.len() >= MAX_BLOBS {
            self.blob_store.clear();
        }
        self.blob_store.insert(fhash, parsed);
    }

    pub fn get_or_create_worktree(&self, root: &Path) -> Arc<RwLock<WorktreeState>> {
        self.worktrees
            .entry(root.to_path_buf())
            .or_insert_with(|| Arc::new(RwLock::new(WorktreeState::new(root.to_path_buf()))))
            .clone()
    }

    pub fn snapshot(&self, root: &Path) -> Option<WorktreeSnapshot> {
        let wt = self.worktrees.get(root)?;
        let guard = wt.read();
        Some(guard.snapshot())
    }

    pub fn contains_worktree(&self, root: &Path) -> bool {
        self.worktrees.contains_key(root)
    }

    /// Evict per-worktree state unused longer than `idle_limit` (§6.2, §10), returning evicted roots.
    pub fn evict_idle_worktrees(
        &self,
        idle_limit: Duration,
        active_roots: &HashSet<PathBuf>,
    ) -> Vec<PathBuf> {
        let now = Instant::now();
        let to_remove: Vec<PathBuf> = self
            .worktrees
            .iter()
            .filter_map(|entry| {
                let root = entry.key();
                if active_roots.contains(root) {
                    return None;
                }
                let st = entry.value().read();
                let last = *st.last_accessed.lock();
                if now.duration_since(last) >= idle_limit {
                    Some(root.clone())
                } else {
                    None
                }
            })
            .collect();

        for root in &to_remove {
            self.worktrees.remove(root);
        }
        to_remove
    }

    pub fn worktree_count(&self) -> usize {
        self.worktrees.len()
    }
}
