use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Stability classification of a symbol ID (§7.1, §7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdStability {
    Stable,
    Positional,
}

/// Kind of indexed block (§7.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    Function,
    Method,
    Class,
    Struct,
    Interface,
    Trait,
    Impl,
    Route,
    ConfigBlock,
    DocBlock,
}

/// Tags attached to a block (§7.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockTag {
    Hub,
    Test,
    Generated,
}

/// Indexed unit of code or documentation (§7.1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Block {
    pub symbol_id: String,
    pub id_stability: IdStability,
    pub kind: BlockKind,
    pub name: String,
    pub scope_chain: Vec<String>,
    pub file_path: String,
    /// 1-based inclusive line range.
    pub line_range: [usize; 2],
    /// Byte offset range in the file for exact slicing.
    pub byte_range: [usize; 2],
    pub file_hash: String,
    pub block_hash: String,
    pub signature: String,
    pub doc: String,
    pub body: String,
    pub tags: BTreeSet<BlockTag>,
    /// Extracted call targets (symbol names referenced inside this block).
    pub calls: Vec<String>,
    /// Extracted type / interface references implemented or bound.
    pub implements: Vec<String>,
    /// DI bindings declared on or by this block (e.g. @Injectable, @Bean, fx.Provide).
    pub di_bindings: Vec<String>,
}

/// Task type hint for `explore_codebase` (§9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TaskType {
    Bugfix,
    Feature,
    Refactor,
    Architecture,
    #[default]
    Explain,
    Test,
}

/// Presentation level of a returned block (§9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Skeleton,
    Full,
}

/// Why a block was included in results (§9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Lexical,
    Fuzzy,
    Cochange,
    Recent,
    Import,
    Hub,
    Pinned,
    BodyMatch,
    Widened,
    Related,
    DiImpl,
}

/// State of a workspace index (§9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexState {
    Ready,
    Warming,
    Rebuilding,
}

/// Reason why a request took the degraded path (§8.2, §9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DegradedReason {
    ModelUnavailable,
    ModelLoading,
    QueueTimeout,
    Deadline,
    IndexWarming,
}

/// Status returned by `resolve_symbol` (§8.3, §9.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolveStatus {
    Unchanged,
    Modified,
    Moved,
    Ambiguous,
    Deleted,
}

/// Input parameters for `explore_codebase` (§9.1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExploreCodebaseInput {
    pub intent: String,
    #[serde(default)]
    pub keywords_or_symbols: Vec<String>,
    #[serde(default)]
    pub task_type: TaskType,
    #[serde(default)]
    pub scope_hints: Vec<String>,
    pub workspace_root: String,
    #[serde(default = "default_token_budget")]
    pub token_budget: usize,
}

fn default_token_budget() -> usize {
    6000
}

impl ExploreCodebaseInput {
    pub fn validate(&self, max_output_tokens: usize) -> Result<(), String> {
        if self.intent.trim().is_empty() {
            return Err("intent must not be empty".to_string());
        }
        if self.intent.chars().count() > 500 {
            return Err("intent exceeds maxLength of 500 characters".to_string());
        }
        if self.keywords_or_symbols.len() > 20 {
            return Err("keywords_or_symbols exceeds maxItems of 20".to_string());
        }
        if self.scope_hints.len() > 10 {
            return Err("scope_hints exceeds maxItems of 10".to_string());
        }
        if self.workspace_root.trim().is_empty() {
            return Err("workspace_root must not be empty".to_string());
        }
        let max_budget = max_output_tokens.clamp(1000, 20_000);
        if self.token_budget < 1000 || self.token_budget > max_budget {
            return Err(format!(
                "token_budget must be between 1000 and {max_budget}"
            ));
        }
        Ok(())
    }
}

/// Stats returned with `explore_codebase` (§9.1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExploreStats {
    /// A unique definition lookup served without scheduling the decision model.
    #[serde(default)]
    pub exact_lookup: bool,
    pub index_version: String,
    pub index_state: IndexState,
    pub candidates: usize,
    pub scored: usize,
    pub pinned: usize,
    pub degraded: bool,
    pub degraded_reason: Option<DegradedReason>,
    pub widened_query: bool,
    pub latency_ms: u64,
    pub estimated_tokens: usize,
    pub budget_exhausted: bool,
    pub max_p_full: f32,
}

/// A single code block returned by `explore_codebase` (§9.1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputBlock {
    pub symbol_id: String,
    pub id_stability: IdStability,
    pub kind: BlockKind,
    pub file_path: String,
    pub file_hash: String,
    pub block_hash: String,
    pub line_range: [usize; 2],
    pub level: Level,
    pub p_full: f32,
    pub reasons: Vec<Reason>,
    pub pinned: bool,
    pub ambiguous_di: bool,
    pub di_group: Option<String>,
    pub related_to: Option<String>,
    pub content: String,
}

/// Hint returned when confidence is low across all candidates (§8.1, §9.1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LowConfidenceHint {
    pub suggested_scopes: Vec<String>,
    pub suggested_symbols: Vec<String>,
    pub message: String,
}

/// Output of `explore_codebase` (§9.1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExploreCodebaseOutput {
    pub stats: ExploreStats,
    pub blocks: Vec<OutputBlock>,
    pub low_confidence_hint: Option<LowConfidenceHint>,
    /// Set only when `workspace_root` was a parent folder resolved to the single allowed
    /// repository inside it; block `file_path`s are relative to this root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_workspace_root: Option<String>,
}

/// Input parameters for `resolve_symbol` (§9.2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolveSymbolInput {
    pub workspace_root: String,
    pub symbol_id: String,
    #[serde(default)]
    pub block_hash: Option<String>,
    #[serde(default = "default_include_content")]
    pub include_content: bool,
}

fn default_include_content() -> bool {
    true
}

impl ResolveSymbolInput {
    pub fn validate(&self) -> Result<(), String> {
        if self.workspace_root.trim().is_empty() {
            return Err("workspace_root must not be empty".to_string());
        }
        if self.symbol_id.trim().is_empty() {
            return Err("symbol_id must not be empty".to_string());
        }
        Ok(())
    }
}

/// Candidate returned when `resolve_symbol` is ambiguous (§9.2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AmbiguousCandidate {
    pub symbol_id: String,
    pub file_path: String,
    pub line_range: [usize; 2],
    pub block_hash: String,
    pub similarity: f32,
}

/// Output of `resolve_symbol` (§9.2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolveSymbolOutput {
    pub status: ResolveStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_workspace_root: Option<String>,
    pub symbol_id: String,
    pub file_path: Option<String>,
    pub file_hash: Option<String>,
    pub block_hash: Option<String>,
    pub line_range: Option<[usize; 2]>,
    pub content: Option<String>,
    pub candidates: Option<Vec<AmbiguousCandidate>>,
}

/// Input parameters for optional `workspace_overview`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceOverviewInput {
    pub workspace_root: String,
    #[serde(default = "default_overview_max_depth")]
    pub max_depth: usize,
    #[serde(default = "default_overview_max_entries")]
    pub max_entries: usize,
}

fn default_overview_max_depth() -> usize {
    2
}

fn default_overview_max_entries() -> usize {
    40
}

impl WorkspaceOverviewInput {
    pub fn validate(&self) -> Result<(), String> {
        if self.workspace_root.trim().is_empty() {
            return Err("workspace_root must not be empty".to_string());
        }
        if self.max_depth == 0 || self.max_depth > 6 {
            return Err("max_depth must be between 1 and 6".to_string());
        }
        if self.max_entries == 0 || self.max_entries > 200 {
            return Err("max_entries must be between 1 and 200".to_string());
        }
        Ok(())
    }
}

/// Per-directory summary in `WorkspaceOverviewOutput`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectorySummary {
    pub path: String,
    pub files: usize,
    pub blocks: usize,
    pub top_symbols: Vec<String>,
}

/// Output of `workspace_overview`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceOverviewOutput {
    pub index_version: String,
    pub total_files: usize,
    pub total_blocks: usize,
    pub languages: std::collections::BTreeMap<String, usize>,
    pub hub_files: Vec<String>,
    pub directories: Vec<DirectorySummary>,
    /// Set only when `workspace_root` was a parent folder resolved to the single allowed
    /// repository inside it; paths are relative to this root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_workspace_root: Option<String>,
}
