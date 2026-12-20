use crate::relevance::ScoredBlock;
use cx_core::hash::{block_hash, estimate_tokens, file_hash};
use cx_core::security::resolve_confined_path;
use cx_core::types::{Block, BlockKind, Level, OutputBlock, Reason};
use cx_index::store::WorktreeSnapshot;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

const MAX_RELATED_DEFS: usize = 6;
const RESPONSE_METADATA_OVERHEAD_TOKENS: usize = 160;
const PER_BLOCK_METADATA_TOKENS: usize = 55;

pub struct AssemblyResult {
    pub blocks: Vec<OutputBlock>,
    pub estimated_tokens: usize,
    pub baseline_file_tokens: usize,
    pub budget_exhausted: bool,
}

/// Context Assembler (§6.2, §8.1):
/// - Resolves related definitions for `full` blocks (local -> imports -> unique repo-wide)
/// - Adds non-destructive DI implementation groups (`ambiguous_di: true`, shared `di_group`)
/// - Packs within `token_budget` conservatively
/// - Reads exact code bytes from disk with `realpath` check and fresh hashes
pub struct ContextAssembler;

impl ContextAssembler {
    pub fn assemble(
        canonical_root: &Path,
        snapshot: &WorktreeSnapshot,
        scored: &[ScoredBlock],
        token_budget: usize,
    ) -> AssemblyResult {
        Self::assemble_with_lsp(canonical_root, snapshot, scored, token_budget, &[])
    }

    pub fn assemble_with_lsp(
        canonical_root: &Path,
        snapshot: &WorktreeSnapshot,
        scored: &[ScoredBlock],
        token_budget: usize,
        lsp_related: &[(Block, String)],
    ) -> AssemblyResult {
        let mut already_included: HashSet<String> =
            scored.iter().map(|s| s.block.symbol_id.clone()).collect();

        // 1. Expand related definitions (LSP-resolved -> local/import calls -> called_by fallback)
        //    & non-destructive DI groups for `full` blocks (§8.1).
        let mut related_blocks: Vec<(Block, String)> = Vec::new();
        for (block, parent_sym) in lsp_related {
            if related_blocks.len() >= MAX_RELATED_DEFS {
                break;
            }
            if already_included.insert(block.symbol_id.clone()) {
                related_blocks.push((block.clone(), parent_sym.clone()));
            }
        }
        let mut di_groups: Vec<(String, Vec<Block>)> = Vec::new();
        let mut di_group_by_sym: HashMap<String, String> = HashMap::new();

        for sb in scored.iter().filter(|s| s.level == Level::Full) {
            // Check DI ambiguity: if block calls or references an interface with >1 live implementations
            // and no single static wiring resolves it, include ALL implementations as skeleton
            // and tag any already-present implementations with `ambiguous_di` + `di_group`.
            for callee in &sb.block.calls {
                if let Some(impl_ids) = snapshot.graph.interface_impls.get(callee) {
                    let live_impls: Vec<&String> = impl_ids
                        .iter()
                        .filter(|id| {
                            !snapshot.tombstones.contains(*id) && snapshot.block(id).is_some()
                        })
                        .collect();
                    if live_impls.len() > 1 {
                        // Check if static DI binding narrows it to a single implementation.
                        let wired: Vec<&String> = live_impls
                            .iter()
                            .copied()
                            .filter(|id| snapshot.graph.di_bindings.contains_key(*id))
                            .collect();
                        if wired.len() == 1 {
                            let wired_id = wired[0];
                            if related_blocks.len() < MAX_RELATED_DEFS
                                && already_included.insert(wired_id.clone())
                            {
                                if let Some(b) = snapshot.block(wired_id) {
                                    related_blocks.push((b.clone(), sb.block.symbol_id.clone()));
                                }
                            }
                            continue;
                        }
                        let group = format!("di:{callee}");
                        let mut group_blocks = Vec::new();
                        for impl_id in live_impls {
                            di_group_by_sym
                                .entry(impl_id.clone())
                                .or_insert_with(|| group.clone());
                            if already_included.insert(impl_id.clone()) {
                                if let Some(b) = snapshot.block(impl_id) {
                                    group_blocks.push(b.clone());
                                }
                            }
                        }
                        if !group_blocks.is_empty() {
                            di_groups.push((group, group_blocks));
                        }
                        continue;
                    }
                }

                // Resolve related definitions: local file -> imports -> unique repo-wide (§8.1).
                if related_blocks.len() < MAX_RELATED_DEFS {
                    if let Some(target) = resolve_related_def(&sb.block, callee, snapshot) {
                        if already_included.insert(target.symbol_id.clone()) {
                            related_blocks.push((target.clone(), sb.block.symbol_id.clone()));
                        }
                    }
                }
            }

            // Deterministic reverse-call (`called_by`) fallback when LSP is unavailable/warming.
            if related_blocks.len() < MAX_RELATED_DEFS {
                if let Some(callers) = snapshot.graph.called_by.get(&sb.block.name) {
                    for caller_id in callers.iter().take(2) {
                        if related_blocks.len() >= MAX_RELATED_DEFS {
                            break;
                        }
                        if already_included.insert(caller_id.clone()) {
                            if let Some(b) = snapshot.block(caller_id) {
                                related_blocks.push((b.clone(), sb.block.symbol_id.clone()));
                            }
                        }
                    }
                }
            }
        }

        // 2. Partition into packing priority tiers (§8.1):
        //    Order: full by p_full (demoted to skeleton if full doesn't fit) -> pinned -> other skeleton -> DI groups -> related defs.
        let mut full_tier: Vec<&ScoredBlock> =
            scored.iter().filter(|s| s.level == Level::Full).collect();
        full_tier.sort_by(|a, b| {
            b.p_full
                .partial_cmp(&a.p_full)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let pinned_skel: Vec<&ScoredBlock> = scored
            .iter()
            .filter(|s| s.level == Level::Skeleton && s.pinned)
            .collect();

        let other_skel: Vec<&ScoredBlock> = scored
            .iter()
            .filter(|s| s.level == Level::Skeleton && !s.pinned)
            .collect();

        let mut packer = PackState {
            canonical_root,
            token_budget,
            file_cache: HashMap::new(),
            used_tokens: RESPONSE_METADATA_OVERHEAD_TOKENS,
            budget_exhausted: false,
            output_blocks: Vec::new(),
        };

        for sb in full_tier {
            let dg = di_group_by_sym.get(&sb.block.symbol_id).cloned();
            packer.try_pack(
                &sb.block,
                Level::Full,
                true,
                sb.p_full,
                sb.reasons.iter().copied().collect(),
                sb.pinned,
                dg.is_some(),
                dg,
                None,
            );
        }
        for sb in pinned_skel {
            let dg = di_group_by_sym.get(&sb.block.symbol_id).cloned();
            packer.try_pack(
                &sb.block,
                Level::Skeleton,
                false,
                sb.p_full,
                sb.reasons.iter().copied().collect(),
                true,
                dg.is_some(),
                dg,
                None,
            );
        }
        for sb in other_skel {
            let dg = di_group_by_sym.get(&sb.block.symbol_id).cloned();
            packer.try_pack(
                &sb.block,
                Level::Skeleton,
                false,
                sb.p_full,
                sb.reasons.iter().copied().collect(),
                false,
                dg.is_some(),
                dg,
                None,
            );
        }
        for (group, group_blocks) in di_groups {
            // Pack DI disambiguation groups atomically: either all implementations fit or none are partially dropped.
            let group_cost: usize = group_blocks
                .iter()
                .map(|b| PER_BLOCK_METADATA_TOKENS + estimate_tokens(&format_skeleton(b)))
                .sum();
            if packer.used_tokens + group_cost > packer.token_budget {
                packer.budget_exhausted = true;
                continue;
            }
            for block in group_blocks {
                packer.try_pack(
                    &block,
                    Level::Skeleton,
                    false,
                    0.0,
                    vec![Reason::DiImpl],
                    false,
                    true,
                    Some(group.clone()),
                    None,
                );
            }
        }
        for (block, parent_sym) in related_blocks {
            packer.try_pack(
                &block,
                Level::Skeleton,
                false,
                0.0,
                vec![Reason::Related],
                false,
                false,
                None,
                Some(parent_sym),
            );
        }

        let block_by_sym: HashMap<&str, &Block> = scored
            .iter()
            .map(|sb| (sb.block.symbol_id.as_str(), &sb.block))
            .collect();
        packer.promote_skeletons_within_budget(&block_by_sym);
        // A pinned definition may have been promoted after packing. Show it before
        // indirect matches without changing which blocks fit the budget.
        packer
            .output_blocks
            .sort_by_key(|b| !(b.pinned && b.level == Level::Full));

        let unique_files: HashSet<&str> = packer
            .output_blocks
            .iter()
            .map(|b| b.file_path.as_str())
            .collect();
        let baseline_file_tokens: usize = unique_files
            .into_iter()
            .filter_map(|fp| packer.file_cache.get(fp).and_then(|e| e.as_ref()))
            .map(|(_, text)| estimate_tokens(text))
            .sum();

        AssemblyResult {
            blocks: packer.output_blocks,
            estimated_tokens: packer.used_tokens,
            baseline_file_tokens,
            budget_exhausted: packer.budget_exhausted,
        }
    }
}

struct PackState<'a> {
    canonical_root: &'a Path,
    token_budget: usize,
    file_cache: HashMap<String, Option<(String, String)>>,
    used_tokens: usize,
    budget_exhausted: bool,
    output_blocks: Vec<OutputBlock>,
}

impl<'a> PackState<'a> {
    #[allow(clippy::too_many_arguments)]
    fn try_pack(
        &mut self,
        block: &Block,
        desired_level: Level,
        allow_demote: bool,
        p_full: f32,
        reasons: Vec<Reason>,
        pinned: bool,
        ambiguous_di: bool,
        di_group: Option<String>,
        related_to: Option<String>,
    ) {
        let Some((fhash, full_content, actual_bhash)) =
            read_block_from_disk(self.canonical_root, block, &mut self.file_cache)
        else {
            return;
        };

        let skel_content = format_skeleton(block);
        let chosen = match desired_level {
            Level::Full => {
                let full_cost = PER_BLOCK_METADATA_TOKENS + estimate_tokens(&full_content);
                if self.used_tokens + full_cost <= self.token_budget {
                    Some((Level::Full, full_content, full_cost))
                } else if allow_demote {
                    let skel_cost = PER_BLOCK_METADATA_TOKENS + estimate_tokens(&skel_content);
                    if self.used_tokens + skel_cost <= self.token_budget || pinned {
                        self.budget_exhausted = true;
                        Some((Level::Skeleton, skel_content, skel_cost))
                    } else {
                        self.budget_exhausted = true;
                        None
                    }
                } else {
                    self.budget_exhausted = true;
                    None
                }
            }
            Level::Skeleton => {
                let skel_cost = PER_BLOCK_METADATA_TOKENS + estimate_tokens(&skel_content);
                if self.used_tokens + skel_cost <= self.token_budget {
                    Some((Level::Skeleton, skel_content, skel_cost))
                } else if pinned {
                    self.budget_exhausted = true;
                    Some((Level::Skeleton, skel_content, skel_cost))
                } else {
                    self.budget_exhausted = true;
                    None
                }
            }
        };

        if let Some((lvl, content, cost)) = chosen {
            self.used_tokens += cost;
            self.output_blocks.push(OutputBlock {
                symbol_id: block.symbol_id.clone(),
                id_stability: block.id_stability,
                kind: block.kind,
                file_path: block.file_path.clone(),
                file_hash: fhash,
                block_hash: actual_bhash,
                line_range: block.line_range,
                level: lvl,
                p_full,
                reasons,
                pinned,
                ambiguous_di,
                di_group,
                related_to,
                content,
            });
        }
    }

    fn promote_skeletons_within_budget(&mut self, block_by_sym: &HashMap<&str, &Block>) {
        let mut candidates: Vec<usize> = self
            .output_blocks
            .iter()
            .enumerate()
            .filter_map(|(idx, b)| {
                if b.level == Level::Skeleton
                    && !b.ambiguous_di
                    && b.related_to.is_none()
                    && (b.pinned || b.p_full >= 0.20)
                {
                    Some(idx)
                } else {
                    None
                }
            })
            .collect();

        candidates.sort_by(|&a, &b| {
            let ba = &self.output_blocks[a];
            let bb = &self.output_blocks[b];
            let a_is_code = !matches!(ba.kind, BlockKind::DocBlock | BlockKind::ConfigBlock);
            let b_is_code = !matches!(bb.kind, BlockKind::DocBlock | BlockKind::ConfigBlock);
            bb.pinned
                .cmp(&ba.pinned)
                .then_with(|| b_is_code.cmp(&a_is_code))
                .then_with(|| {
                    bb.p_full
                        .partial_cmp(&ba.p_full)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        });

        let mut promoted = 0usize;
        for idx in candidates {
            if promoted >= 3 {
                break;
            }
            let sym_id = self.output_blocks[idx].symbol_id.clone();
            let Some(&block) = block_by_sym.get(sym_id.as_str()) else {
                continue;
            };
            let Some((fhash, full_content, actual_bhash)) =
                read_block_from_disk(self.canonical_root, block, &mut self.file_cache)
            else {
                continue;
            };
            let skel_cost = estimate_tokens(&self.output_blocks[idx].content);
            let full_cost = estimate_tokens(&full_content);
            let delta = full_cost.saturating_sub(skel_cost);
            if self.used_tokens + delta <= self.token_budget {
                let out = &mut self.output_blocks[idx];
                out.level = Level::Full;
                out.content = full_content;
                out.file_hash = fhash;
                out.block_hash = actual_bhash;
                self.used_tokens += delta;
                promoted += 1;
            }
        }
    }
}

/// Read exact block content from disk via `resolve_confined_path` (§2.1, §8.1, §11.1).
pub fn read_block_from_disk(
    canonical_root: &Path,
    block: &Block,
    cache: &mut HashMap<String, Option<(String, String)>>,
) -> Option<(String, String, String)> {
    let entry = cache.entry(block.file_path.clone()).or_insert_with(|| {
        let resolved = resolve_confined_path(canonical_root, &block.file_path).ok()?;
        let bytes = std::fs::read(&resolved).ok()?;
        let fh = file_hash(&bytes);
        let text = String::from_utf8(bytes).ok()?;
        Some((fh, text))
    });
    let (fhash, file_text) = entry.as_ref()?;

    // Prefer exact byte_range if file_hash matches; otherwise slice by 1-based line_range.
    let slice = if *fhash == block.file_hash {
        file_text
            .get(block.byte_range[0]..block.byte_range[1])
            .map(|s| s.to_string())
    } else {
        None
    }
    .unwrap_or_else(|| {
        let lines: Vec<&str> = file_text.lines().collect();
        let s = block.line_range[0].saturating_sub(1).min(lines.len());
        let e = block.line_range[1].min(lines.len()).max(s);
        lines[s..e].join("\n")
    });

    let bhash = block_hash(&slice);
    Some((fhash.clone(), slice, bhash))
}

fn format_skeleton(block: &Block) -> String {
    if block.doc.is_empty() {
        block.signature.clone()
    } else {
        format!("{}\n{}", block.doc, block.signature)
    }
}

fn resolve_related_def<'a>(
    caller: &Block,
    callee: &str,
    snapshot: &'a WorktreeSnapshot,
) -> Option<&'a Block> {
    if callee.len() < 3 {
        return None;
    }

    // 1. Local file first.
    if let Some(syms) = snapshot.file_to_symbols.get(&caller.file_path) {
        for s in syms {
            if let Some(b) = snapshot.block(s) {
                if b.name == callee && b.symbol_id != caller.symbol_id {
                    return Some(b);
                }
            }
        }
    }

    // 2. Imported files next.
    if let Some(imports) = snapshot.graph.imports.get(&caller.file_path) {
        let mut matches = Vec::new();
        for imp_file in imports {
            if let Some(syms) = snapshot.file_to_symbols.get(imp_file) {
                for s in syms {
                    if let Some(b) = snapshot.block(s) {
                        if b.name == callee {
                            matches.push(b);
                        }
                    }
                }
            }
        }
        if matches.len() == 1 {
            return Some(matches[0]);
        }
    }

    // 3. Repo-wide only when exactly one candidate exists (§8.1).
    let mut repo_matches = Vec::new();
    let mut seen_ids = BTreeSet::new();
    for (id, b) in snapshot.blocks.iter() {
        if snapshot.tombstones.contains(id) {
            continue;
        }
        if b.name == callee && b.symbol_id != caller.symbol_id && seen_ids.insert(id) {
            repo_matches.push(b);
            if repo_matches.len() > 1 {
                return None;
            }
        }
    }
    if repo_matches.len() == 1 {
        Some(repo_matches[0])
    } else {
        None
    }
}
