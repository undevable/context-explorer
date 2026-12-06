use crate::git_history::HistorySignals;
use crate::graph::CodeGraph;
use crate::lexical::{LexicalHit, LexicalIndex};
use crate::parsers::ParsedFile;
use ctxex_core::types::{Block, BlockTag, IndexState};
use dashmap::DashMap;
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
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
    pub workspace_root: PathBuf,
    pub index_version: String,
    pub index_state: IndexState,
    pub blocks: HashMap<String, Block>,
    pub file_to_symbols: HashMap<String, Vec<String>>,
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

    pub fn block(&self, symbol_id: &str) -> Option<&Block> {
        if self.tombstones.contains(symbol_id) {
            return None;
        }
        self.blocks.get(symbol_id)
    }
}

pub struct WorktreeState {
    pub workspace_root: PathBuf,
    pub base_commit: String,
    pub delta_version: u64,
    pub index_state: IndexState,
    /// relative_path -> file_hash
    pub path_map: HashMap<String, String>,
    /// relative_path -> imports
    pub file_imports: HashMap<String, Vec<String>>,
    /// active symbol_id -> Block
    pub blocks: HashMap<String, Block>,
    /// relative_path -> symbol_ids currently belonging to that file
    pub file_to_symbols: HashMap<String, Vec<String>>,
    pub base_lexical: Arc<LexicalIndex>,
    pub delta_lexical: Arc<LexicalIndex>,
    pub tombstones: Arc<HashSet<String>>,
    pub graph: Arc<CodeGraph>,
    pub history: Arc<HistorySignals>,
    pub recent_edits: HashMap<String, Instant>,
    pub last_accessed: Instant,
    pub delta_file_count: usize,
}

impl WorktreeState {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self {
            workspace_root,
            base_commit: "warming".to_string(),
            delta_version: 0,
            index_state: IndexState::Warming,
            path_map: HashMap::new(),
            file_imports: HashMap::new(),
            blocks: HashMap::new(),
            file_to_symbols: HashMap::new(),
            base_lexical: Arc::new(LexicalIndex::new()),
            delta_lexical: Arc::new(LexicalIndex::new()),
            tombstones: Arc::new(HashSet::new()),
            graph: Arc::new(CodeGraph::default()),
            history: Arc::new(HistorySignals::default()),
            recent_edits: HashMap::new(),
            last_accessed: Instant::now(),
            delta_file_count: 0,
        }
    }

    pub fn index_version(&self) -> String {
        format!("base:{}+delta:{}", self.base_commit, self.delta_version)
    }

    pub fn snapshot(&mut self) -> WorktreeSnapshot {
        self.last_accessed = Instant::now();
        let cutoff = Instant::now() - Duration::from_secs(30 * 60);
        let recent_edits: HashSet<String> = self
            .recent_edits
            .iter()
            .filter(|(_, ts)| **ts >= cutoff)
            .map(|(p, _)| p.clone())
            .collect();

        WorktreeSnapshot {
            workspace_root: self.workspace_root.clone(),
            index_version: self.index_version(),
            index_state: self.index_state,
            blocks: self.blocks.clone(),
            file_to_symbols: self.file_to_symbols.clone(),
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
        let mut path_map = HashMap::new();
        let mut file_imports = HashMap::new();
        let mut blocks = HashMap::new();
        let mut file_to_symbols = HashMap::new();
        let mut base_lex = LexicalIndex::new();
        let mut all_files = HashSet::new();

        for (rel_path, fhash, parsed) in files {
            all_files.insert(rel_path.clone());
            path_map.insert(rel_path.clone(), fhash);
            file_imports.insert(rel_path.clone(), parsed.imports.clone());
            let mut syms = Vec::with_capacity(parsed.blocks.len());
            for b in &parsed.blocks {
                base_lex.upsert(b);
                syms.push(b.symbol_id.clone());
                blocks.insert(b.symbol_id.clone(), b.clone());
            }
            file_to_symbols.insert(rel_path, syms);
        }
        base_lex.compile();

        let graph = CodeGraph::rebuild(blocks.values(), &file_imports, &all_files);
        // Tag blocks in hub files with `BlockTag::Hub` (§7.1).
        for b in blocks.values_mut() {
            if graph.hub_files.contains(&b.file_path) {
                b.tags.insert(BlockTag::Hub);
            }
        }

        self.base_commit = base_commit;
        self.delta_version = 0;
        self.delta_file_count = 0;
        self.path_map = path_map;
        self.file_imports = file_imports;
        self.blocks = blocks;
        self.file_to_symbols = file_to_symbols;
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

        // Tombstone previous blocks from this file.
        if let Some(old_syms) = self.file_to_symbols.remove(rel_path) {
            for sym in old_syms {
                self.blocks.remove(&sym);
                delta_lex.remove(&sym);
                tombstones.insert(sym);
            }
        }

        let mut new_syms = Vec::with_capacity(parsed.blocks.len());
        for b in &parsed.blocks {
            tombstones.remove(&b.symbol_id);
            delta_lex.upsert(b);
            new_syms.push(b.symbol_id.clone());
            self.blocks.insert(b.symbol_id.clone(), b.clone());
        }

        self.path_map.insert(rel_path.to_string(), fhash);
        self.file_imports
            .insert(rel_path.to_string(), parsed.imports.clone());
        self.file_to_symbols.insert(rel_path.to_string(), new_syms);
        delta_lex.compile();
        self.delta_lexical = Arc::new(delta_lex);
        self.tombstones = Arc::new(tombstones);
        self.recent_edits
            .insert(rel_path.to_string(), Instant::now());
        self.delta_version += 1;
        self.delta_file_count += 1;

        // Recompute code graph incrementally.
        let all_files: HashSet<String> = self.path_map.keys().cloned().collect();
        let graph = CodeGraph::rebuild(self.blocks.values(), &self.file_imports, &all_files);
        for b in self.blocks.values_mut() {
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

        if let Some(old_syms) = self.file_to_symbols.remove(rel_path) {
            for sym in old_syms {
                self.blocks.remove(&sym);
                delta_lex.remove(&sym);
                tombstones.insert(sym);
            }
        }
        self.path_map.remove(rel_path);
        self.file_imports.remove(rel_path);
        delta_lex.compile();
        self.delta_lexical = Arc::new(delta_lex);
        self.tombstones = Arc::new(tombstones);
        self.delta_version += 1;
        self.delta_file_count += 1;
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
        let mut guard = wt.write();
        Some(guard.snapshot())
    }

    pub fn contains_worktree(&self, root: &Path) -> bool {
        self.worktrees.contains_key(root)
    }

    /// Evict per-worktree state unused longer than `idle_limit` (§6.2, §10).
    pub fn evict_idle_worktrees(&self, idle_limit: Duration, active_roots: &HashSet<PathBuf>) -> usize {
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
                if now.duration_since(st.last_accessed) >= idle_limit {
                    Some(root.clone())
                } else {
                    None
                }
            })
            .collect();

        let count = to_remove.len();
        for root in to_remove {
            self.worktrees.remove(&root);
        }
        count
    }

    pub fn worktree_count(&self) -> usize {
        self.worktrees.len()
    }
}
