use crate::assembler::read_block_from_disk;
use cx_core::symbol_id::{parse_symbol_id, strip_disambiguator};
use cx_core::types::{
    AmbiguousCandidate, Block, ResolveStatus, ResolveSymbolInput, ResolveSymbolOutput,
};
use cx_index::lexical::tokenize;
use cx_index::store::WorktreeSnapshot;
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Symbol Resolver (§6.2, §8.3, §9.2):
/// Locates the current version of a block by `symbol_id`, detects changes via `block_hash`,
/// and re-locates moved blocks through fallback matching.
pub struct SymbolResolver;

impl SymbolResolver {
    pub fn resolve(
        canonical_root: &Path,
        snapshot: &WorktreeSnapshot,
        input: &ResolveSymbolInput,
    ) -> ResolveSymbolOutput {
        let mut file_cache = HashMap::new();

        // 1. Exact lookup (base + delta - tombstones) (§8.3).
        if let Some(block) = snapshot.block(&input.symbol_id) {
            let Some((fhash, content, actual_bhash)) =
                read_block_from_disk(canonical_root, block, &mut file_cache)
            else {
                return ResolveSymbolOutput {
                    resolved_workspace_root: None,
                    status: ResolveStatus::Deleted,
                    symbol_id: block.symbol_id.clone(),
                    file_path: None,
                    file_hash: None,
                    block_hash: None,
                    line_range: None,
                    content: None,
                    candidates: None,
                };
            };

            let status = match &input.block_hash {
                Some(prev) if prev == &actual_bhash => ResolveStatus::Unchanged,
                Some(_) => ResolveStatus::Modified,
                None => ResolveStatus::Unchanged,
            };

            return ResolveSymbolOutput {
                resolved_workspace_root: None,
                status,
                symbol_id: block.symbol_id.clone(),
                file_path: Some(block.file_path.clone()),
                file_hash: Some(fhash),
                block_hash: Some(actual_bhash),
                line_range: Some(block.line_range),
                content: if input.include_content {
                    Some(content)
                } else {
                    None
                },
                candidates: None,
            };
        }

        // 2. Fallback chain (§8.3):
        //    (a) same file, name without disambiguator
        //    (b) renamed file via Git rename detection
        //    (c) repo-wide by name
        let parsed = parse_symbol_id(&input.symbol_id);
        let stripped = strip_disambiguator(&input.symbol_id);

        let mut pool: Vec<&Block> = Vec::new();
        let mut seen = HashSet::new();

        if let Some(ref p) = parsed {
            // (a) Same file, matching stripped ID or same symbol name.
            if let Some(syms) = snapshot.file_to_symbols.get(&p.file_path) {
                for s in syms {
                    if let Some(b) = snapshot.block(s) {
                        if (strip_disambiguator(&b.symbol_id) == stripped || b.name == p.name)
                            && seen.insert(b.symbol_id.clone())
                        {
                            pool.push(b);
                        }
                    }
                }
            }

            // (b) Renamed file via Git rename history.
            if pool.is_empty() {
                if let Some(new_path) = snapshot.history.renames.get(&p.file_path) {
                    if let Some(syms) = snapshot.file_to_symbols.get(new_path) {
                        for s in syms {
                            if let Some(b) = snapshot.block(s) {
                                if b.name == p.name && seen.insert(b.symbol_id.clone()) {
                                    pool.push(b);
                                }
                            }
                        }
                    }
                }
            }

            // (c) Repo-wide by symbol name.
            if pool.is_empty() {
                for (id, b) in snapshot.blocks.iter() {
                    if snapshot.tombstones.contains(id) {
                        continue;
                    }
                    if b.name == p.name && seen.insert(b.symbol_id.clone()) {
                        pool.push(b);
                    }
                }
            }
        }

        if pool.is_empty() {
            return ResolveSymbolOutput {
                resolved_workspace_root: None,
                status: ResolveStatus::Deleted,
                symbol_id: input.symbol_id.clone(),
                file_path: None,
                file_hash: None,
                block_hash: None,
                line_range: None,
                content: None,
                candidates: None,
            };
        }

        // Rank fallback pool: exact block_hash match > scope similarity > name match.
        let mut ranked: Vec<(&Block, f32)> = pool
            .into_iter()
            .map(|b| {
                let sim = match (&input.block_hash, &parsed) {
                    (Some(bh), _) if *bh == b.block_hash => 1.0,
                    (_, Some(p)) => structural_similarity(p, b),
                    _ => 0.5,
                };
                (b, sim)
            })
            .collect();

        ranked.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.symbol_id.cmp(&b.0.symbol_id))
        });

        let clear_winner = ranked.len() == 1
            || (ranked[0].1 >= 0.99 && ranked[1].1 < 0.99)
            || (ranked[0].1 - ranked[1].1 >= 0.25);

        if clear_winner {
            let winner = ranked[0].0;
            let Some((fhash, content, actual_bhash)) =
                read_block_from_disk(canonical_root, winner, &mut file_cache)
            else {
                return ResolveSymbolOutput {
                    resolved_workspace_root: None,
                    status: ResolveStatus::Deleted,
                    symbol_id: input.symbol_id.clone(),
                    file_path: None,
                    file_hash: None,
                    block_hash: None,
                    line_range: None,
                    content: None,
                    candidates: None,
                };
            };
            ResolveSymbolOutput {
                resolved_workspace_root: None,
                status: ResolveStatus::Moved,
                symbol_id: winner.symbol_id.clone(),
                file_path: Some(winner.file_path.clone()),
                file_hash: Some(fhash),
                block_hash: Some(actual_bhash),
                line_range: Some(winner.line_range),
                content: if input.include_content {
                    Some(content)
                } else {
                    None
                },
                candidates: None,
            }
        } else {
            let candidates = ranked
                .into_iter()
                .take(8)
                .map(|(b, sim)| AmbiguousCandidate {
                    symbol_id: b.symbol_id.clone(),
                    file_path: b.file_path.clone(),
                    line_range: b.line_range,
                    block_hash: b.block_hash.clone(),
                    similarity: sim,
                })
                .collect();
            ResolveSymbolOutput {
                resolved_workspace_root: None,
                status: ResolveStatus::Ambiguous,
                symbol_id: input.symbol_id.clone(),
                file_path: None,
                file_hash: None,
                block_hash: None,
                line_range: None,
                content: None,
                candidates: Some(candidates),
            }
        }
    }
}

fn structural_similarity(parsed: &cx_core::symbol_id::ParsedSymbolId, block: &Block) -> f32 {
    let mut score = 0.4_f32;
    if parsed.file_path == block.file_path {
        score += 0.35;
    } else {
        // Jaccard on path tokens.
        let a: HashSet<String> = tokenize(&parsed.file_path).into_iter().collect();
        let b: HashSet<String> = tokenize(&block.file_path).into_iter().collect();
        let inter = a.intersection(&b).count() as f32;
        let union = a.union(&b).count().max(1) as f32;
        score += 0.25 * (inter / union);
    }
    if parsed.scope_chain == block.scope_chain {
        score += 0.20;
    }
    score.clamp(0.0, 0.98)
}
