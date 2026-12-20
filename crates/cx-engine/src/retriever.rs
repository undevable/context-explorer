use crate::normalizer::NormalizedQuery;
use cx_core::types::{Block, BlockKind, BlockTag, Reason, TaskType};
use cx_index::store::WorktreeSnapshot;
use std::collections::{BTreeSet, HashMap, HashSet};

pub const MAX_CANDIDATES: usize = 64;
pub const MAX_PINNED: usize = 8;
pub const MAX_BODY_BYPASS: usize = 4;
/// Prose sections (Markdown, translated docs) may not crowd code out of the candidate list.
pub const MAX_DOC_CANDIDATES: usize = 12;

/// Output candidate emitted by `CandidateRetriever` (§8.1).
#[derive(Debug, Clone)]
pub struct Candidate {
    pub block: Block,
    pub rrf_score: f32,
    pub reasons: BTreeSet<Reason>,
    pub pinned: bool,
    pub body_bypass: bool,
}

/// Extensible retrieval signal plug-in (§8.1, §11.5).
pub trait RetrieverSignal: Send + Sync {
    fn reason(&self) -> Reason;
    fn weight(&self, task_type: TaskType) -> f32;
    fn rank(
        &self,
        query: &NormalizedQuery,
        snapshot: &WorktreeSnapshot,
        seeds: &[String],
    ) -> Vec<String>;
}

pub struct CandidateRetriever {
    extra_signals: Vec<Box<dyn RetrieverSignal>>,
}

impl Default for CandidateRetriever {
    fn default() -> Self {
        Self::new()
    }
}

impl CandidateRetriever {
    pub fn new() -> Self {
        Self {
            extra_signals: Vec::new(),
        }
    }

    pub fn register_signal(&mut self, signal: Box<dyn RetrieverSignal>) {
        self.extra_signals.push(signal);
    }

    /// Run seed signals + expansion signals, fuse with weighted RRF, apply scope boosts,
    /// exact-symbol pinning, and body-match bypass (§8.1).
    pub fn retrieve(
        &self,
        query: &NormalizedQuery,
        task_type: TaskType,
        snapshot: &WorktreeSnapshot,
        limit: usize,
    ) -> Vec<Candidate> {
        let cap = limit.min(MAX_CANDIDATES);
        const RRF_K: f32 = 60.0;
        let expanded = expand_inflections(query, snapshot);
        let query = expanded.as_ref().unwrap_or(query);

        let mut scores: HashMap<String, f32> = HashMap::new();
        let mut reasons: HashMap<String, BTreeSet<Reason>> = HashMap::new();
        let mut body_bypass_candidates: Vec<(String, f32)> = Vec::new();

        // 1. Seed signal: field-weighted lexical search.
        let lex_hits = snapshot.search_lexical(&query.terms, 80);
        let w_lex = 1.6_f32;
        for (rank, hit) in lex_hits.iter().enumerate() {
            *scores.entry(hit.symbol_id.clone()).or_insert(0.0) +=
                w_lex / (RRF_K + (rank as f32) + 1.0);
            reasons
                .entry(hit.symbol_id.clone())
                .or_default()
                .insert(Reason::Lexical);
            if hit.body_score > 1.5 {
                body_bypass_candidates.push((hit.symbol_id.clone(), hit.body_score));
            }
        }

        // 1b. Seed signal: body-only lexical rank, so long implementations whose names do not
        // repeat the query words (the usual answer to a behavioural intent) can still rise.
        let mut body_ranked: Vec<&cx_index::lexical::LexicalHit> =
            lex_hits.iter().filter(|h| h.body_score > 0.0).collect();
        body_ranked.sort_by(|a, b| {
            b.body_score
                .partial_cmp(&a.body_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.symbol_id.cmp(&b.symbol_id))
        });
        let w_body = 0.8_f32;
        for (rank, hit) in body_ranked.iter().enumerate() {
            *scores.entry(hit.symbol_id.clone()).or_insert(0.0) +=
                w_body / (RRF_K + (rank as f32) + 1.0);
        }

        // 2. Seed signal: fuzzy matching on paths and symbol names.
        let fuzzy_ranked = fuzzy_match_signal(query, snapshot, 60);
        let w_fuzzy = 1.2_f32;
        for (rank, sym_id) in fuzzy_ranked.iter().enumerate() {
            *scores.entry(sym_id.clone()).or_insert(0.0) += w_fuzzy / (RRF_K + (rank as f32) + 1.0);
            reasons
                .entry(sym_id.clone())
                .or_default()
                .insert(Reason::Fuzzy);
        }

        // Top seeds for expansion signals.
        let mut seed_files: Vec<String> = Vec::new();
        let mut seed_symbols: Vec<String> = Vec::new();
        let mut seen_files = HashSet::new();
        for hit in lex_hits.iter().take(12) {
            seed_symbols.push(hit.symbol_id.clone());
            if let Some(b) = snapshot.block(&hit.symbol_id) {
                if seen_files.insert(b.file_path.clone()) {
                    seed_files.push(b.file_path.clone());
                }
            }
        }
        for sym in fuzzy_ranked.iter().take(8) {
            if !seed_symbols.contains(sym) {
                seed_symbols.push(sym.clone());
            }
            if let Some(b) = snapshot.block(sym) {
                if seen_files.insert(b.file_path.clone()) {
                    seed_files.push(b.file_path.clone());
                }
            }
        }

        // 3. Expansion signal: Git co-change (§8.1).
        let cochange_ranked = cochange_signal(&seed_files, snapshot, 30);
        let w_cochange = 0.7_f32;
        for (rank, sym_id) in cochange_ranked.iter().enumerate() {
            *scores.entry(sym_id.clone()).or_insert(0.0) +=
                w_cochange / (RRF_K + (rank as f32) + 1.0);
            reasons
                .entry(sym_id.clone())
                .or_default()
                .insert(Reason::Cochange);
        }

        // 4. Expansion signal: recent edits from file watcher (§8.1).
        let recent_ranked = recent_edit_signal(snapshot, 20);
        let w_recent = match task_type {
            TaskType::Bugfix => 0.85,
            _ => 0.5,
        };
        for (rank, sym_id) in recent_ranked.iter().enumerate() {
            *scores.entry(sym_id.clone()).or_insert(0.0) +=
                w_recent / (RRF_K + (rank as f32) + 1.0);
            reasons
                .entry(sym_id.clone())
                .or_default()
                .insert(Reason::Recent);
        }

        // 5. Expansion signal: import-graph neighbours (§8.1).
        let import_ranked = import_neighbour_signal(&seed_files, snapshot, 30);
        let w_import = 0.75_f32;
        for (rank, sym_id) in import_ranked.iter().enumerate() {
            *scores.entry(sym_id.clone()).or_insert(0.0) +=
                w_import / (RRF_K + (rank as f32) + 1.0);
            reasons
                .entry(sym_id.clone())
                .or_default()
                .insert(Reason::Import);
        }

        // 6. Expansion signal: hub modules when task is architectural (§8.1).
        if task_type == TaskType::Architecture {
            let hub_ranked = hub_signal(snapshot, 20);
            let w_hub = 0.8_f32;
            for (rank, sym_id) in hub_ranked.iter().enumerate() {
                *scores.entry(sym_id.clone()).or_insert(0.0) +=
                    w_hub / (RRF_K + (rank as f32) + 1.0);
                reasons
                    .entry(sym_id.clone())
                    .or_default()
                    .insert(Reason::Hub);
            }
        }

        // 7. Custom plug-in signals (§11.5).
        for sig in &self.extra_signals {
            let w = sig.weight(task_type);
            if w <= 0.0 {
                continue;
            }
            let ranked = sig.rank(query, snapshot, &seed_symbols);
            let r = sig.reason();
            for (rank, sym_id) in ranked.into_iter().enumerate() {
                *scores.entry(sym_id.clone()).or_insert(0.0) += w / (RRF_K + (rank as f32) + 1.0);
                reasons.entry(sym_id).or_default().insert(r);
            }
        }

        // Exact-symbol pinning (§8.1): matches block *name* (never body text), capped.
        let mut pinned_ids: HashSet<String> = HashSet::new();
        if !query.exact_symbols.is_empty() || !query.intent_symbols.is_empty() {
            let exact_lower: HashSet<String> = query
                .exact_symbols
                .iter()
                .map(|s| s.to_ascii_lowercase())
                .collect();
            let intent_exact: HashSet<&str> =
                query.intent_symbols.iter().map(String::as_str).collect();
            let mut matched: Vec<&Block> = snapshot
                .blocks
                .values()
                .filter(|b| !snapshot.tombstones.contains(&b.symbol_id))
                .filter(|b| {
                    let bn = b.name.to_ascii_lowercase();
                    let full_scoped = if b.scope_chain.is_empty() {
                        bn.clone()
                    } else {
                        format!("{}::{}", b.scope_chain.join("::").to_ascii_lowercase(), bn)
                    };
                    exact_lower.contains(&bn)
                        || exact_lower.contains(&full_scoped)
                        || exact_lower.contains(&b.symbol_id.to_ascii_lowercase())
                        || (intent_exact.contains(b.name.as_str())
                            && !matches!(b.kind, BlockKind::DocBlock | BlockKind::ConfigBlock))
                })
                .collect();
            matched.sort_by(|a, b| {
                let sa = scores.get(&a.symbol_id).copied().unwrap_or(0.0);
                let sb = scores.get(&b.symbol_id).copied().unwrap_or(0.0);
                sb.partial_cmp(&sa)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.symbol_id.cmp(&b.symbol_id))
            });
            for b in matched.into_iter().take(MAX_PINNED) {
                pinned_ids.insert(b.symbol_id.clone());
                *scores.entry(b.symbol_id.clone()).or_insert(0.0) += 0.25;
                reasons
                    .entry(b.symbol_id.clone())
                    .or_default()
                    .insert(Reason::Pinned);
            }
        }

        // Reverse call edges are name-based, not proof of type resolution. Only promote
        // callers for explicit usage questions, and let the model check their bodies.
        if query.terms.iter().any(|t| {
            matches!(
                t.as_str(),
                "caller" | "callers" | "calls" | "invokes" | "usages" | "references"
            )
        }) {
            let names: BTreeSet<_> = pinned_ids
                .iter()
                .filter_map(|id| snapshot.block(id))
                .map(|b| &b.name)
                .collect();
            for name in names {
                if let Some(callers) = snapshot.graph.called_by.get(name) {
                    for id in callers.iter().take(32) {
                        if !pinned_ids.contains(id) && snapshot.block(id).is_some() {
                            *scores.entry(id.clone()).or_default() += 1.6 / (RRF_K + 1.0);
                            reasons
                                .entry(id.clone())
                                .or_default()
                                .insert(Reason::Related);
                        }
                    }
                }
            }
        }

        // Body-match bypass (§8.1): strong lexical body match on code blocks skips coarse pass,
        // capped so coarse survivors always retain the majority of fine-pass slots.
        body_bypass_candidates.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        let bypass_ids: HashSet<String> = body_bypass_candidates
            .into_iter()
            .filter(|(id, _)| {
                if pinned_ids.contains(id) {
                    return false;
                }
                let Some(b) = snapshot.block(id) else {
                    return false;
                };
                if matches!(b.kind, BlockKind::DocBlock | BlockKind::ConfigBlock) {
                    return false;
                }
                if task_type != TaskType::Test && b.tags.contains(&BlockTag::Test) {
                    return false;
                }
                true
            })
            .take(MAX_BODY_BYPASS)
            .map(|(id, _)| {
                reasons
                    .entry(id.clone())
                    .or_default()
                    .insert(Reason::BodyMatch);
                id
            })
            .collect();

        // Apply soft scope_hints boost (§8.1, §9.1: boosts ranking; does not filter).
        if !query.scope_hints.is_empty() {
            for (sym_id, sc) in scores.iter_mut() {
                if let Some(b) = snapshot.block(sym_id) {
                    let matched_scope = query
                        .scope_hints
                        .iter()
                        .any(|hint| b.file_path.starts_with(hint) || b.file_path.contains(hint));
                    if matched_scope {
                        *sc *= 1.35;
                    }
                }
            }
        }

        // Demote test blocks (unless task_type == Test) and unstructured doc/window chunks
        // slightly so implementation code is not crowded out by manpages/changelogs/tests.
        for (sym_id, sc) in scores.iter_mut() {
            if pinned_ids.contains(sym_id) {
                continue;
            }
            if let Some(b) = snapshot.block(sym_id) {
                if task_type != TaskType::Test && b.tags.contains(&BlockTag::Test) {
                    *sc *= 0.7;
                } else if matches!(b.kind, BlockKind::DocBlock) {
                    *sc *= match task_type {
                        TaskType::Explain | TaskType::Architecture => 0.75,
                        _ => 0.6,
                    };
                }
            }
        }

        // Materialize and sort candidates. Body-bypass only changes which pass scores a block,
        // so it does not affect ordering (the degraded fallback ranks by this order).
        let mut candidates: Vec<Candidate> = scores
            .into_iter()
            .filter_map(|(sym_id, rrf_score)| {
                let block = snapshot.block(&sym_id)?.clone();
                let pinned = pinned_ids.contains(&sym_id);
                let body_bypass = bypass_ids.contains(&sym_id);
                let r = reasons.remove(&sym_id).unwrap_or_default();
                Some(Candidate {
                    block,
                    rrf_score,
                    reasons: r,
                    pinned,
                    body_bypass,
                })
            })
            .collect();

        candidates.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| {
                    b.rrf_score
                        .partial_cmp(&a.rrf_score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.block.symbol_id.cmp(&b.block.symbol_id))
        });

        let mut docs = 0usize;
        candidates.retain(|c| {
            if c.pinned || !matches!(c.block.kind, BlockKind::DocBlock) {
                return true;
            }
            docs += 1;
            docs <= MAX_DOC_CANDIDATES
        });
        candidates.truncate(cap);
        candidates
    }
}

fn fuzzy_match_signal(
    query: &NormalizedQuery,
    snapshot: &WorktreeSnapshot,
    limit: usize,
) -> Vec<String> {
    let mut seen_needles: HashSet<String> = HashSet::new();
    let mut needles: Vec<String> = Vec::new();
    for s in &query.exact_symbols {
        let low = s.to_ascii_lowercase();
        if seen_needles.insert(low.clone()) {
            needles.push(low);
        }
    }
    for t in &query.terms {
        if t.len() >= 3 && seen_needles.insert(t.clone()) {
            needles.push(t.clone());
        }
    }
    if needles.is_empty() {
        return Vec::new();
    }

    let mut scored: Vec<(String, f32)> = Vec::new();
    for (id, block) in snapshot.blocks.iter() {
        if snapshot.tombstones.contains(id) {
            continue;
        }
        let name_l = block.name.to_ascii_lowercase();
        let path_l = block.file_path.to_ascii_lowercase();
        let mut sc = 0.0_f32;
        for needle in &needles {
            if name_l == *needle {
                sc += 6.0;
            } else if name_l.contains(needle) {
                sc += 3.0;
            } else if is_subsequence(needle, &name_l) {
                sc += 1.2;
            }
            if path_l.contains(needle) {
                sc += 1.5;
            }
        }
        if sc > 0.0 {
            scored.push((id.clone(), sc));
        }
    }

    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    scored.into_iter().take(limit).map(|(id, _)| id).collect()
}

/// Add vocabulary-verified base forms of inflected intent words ("dispatches" -> "dispatch",
/// "dependencies" -> "dependency", "parsing" -> "parse") so natural-language intents match
/// identifiers, which are usually written in their base form. Returns `None` when nothing was
/// added.
fn expand_inflections(
    query: &NormalizedQuery,
    snapshot: &WorktreeSnapshot,
) -> Option<NormalizedQuery> {
    let mut seen: HashSet<String> = query.terms.iter().cloned().collect();
    let mut extra: Vec<String> = Vec::new();
    for term in &query.terms {
        if let Some(v) = inflection_variants(term)
            .into_iter()
            .find(|v| v.len() >= 3 && !seen.contains(v) && snapshot.has_term(v))
        {
            seen.insert(v.clone());
            extra.push(v);
        }
    }
    if extra.is_empty() {
        return None;
    }
    let mut q = query.clone();
    q.terms.extend(extra);
    Some(q)
}

/// Candidate base forms for an English inflection, most specific first.
fn inflection_variants(term: &str) -> Vec<String> {
    if !term.bytes().all(|b| b.is_ascii_lowercase()) {
        return Vec::new();
    }
    let n = term.len();
    let mut out = Vec::new();
    let undouble = |stem: &str| -> Option<String> {
        let b = stem.as_bytes();
        let l = b.len();
        (l >= 3 && b[l - 1] == b[l - 2] && !b"aeiouls".contains(&b[l - 1]))
            .then(|| stem[..l - 1].to_string())
    };
    if n > 4 && term.ends_with("ies") {
        out.push(format!("{}y", &term[..n - 3]));
    } else if n > 5 && term.ends_with("ing") {
        let stem = &term[..n - 3];
        out.extend(undouble(stem));
        out.push(stem.to_string());
        out.push(format!("{stem}e"));
    } else if n > 4 && term.ends_with("ed") {
        let stem = &term[..n - 2];
        out.extend(undouble(stem));
        out.push(stem.to_string());
        out.push(term[..n - 1].to_string());
    } else if n > 3 && term.ends_with('s') && !term.ends_with("ss") && !term.ends_with("us") {
        out.push(term[..n - 1].to_string());
        if term.ends_with("es") {
            out.push(term[..n - 2].to_string());
        }
    }
    out
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    if needle.len() < 3 || needle.len() > haystack.len() {
        return false;
    }
    let mut h_chars = haystack.chars();
    for nc in needle.chars() {
        if !h_chars.any(|hc| hc == nc) {
            return false;
        }
    }
    true
}

fn cochange_signal(
    seed_files: &[String],
    snapshot: &WorktreeSnapshot,
    limit: usize,
) -> Vec<String> {
    let mut file_scores: HashMap<String, u32> = HashMap::new();
    for sf in seed_files {
        for (peer, count) in snapshot.history.cochanged_with(sf, 8) {
            *file_scores.entry(peer).or_insert(0) += count;
        }
    }
    let mut ranked_files: Vec<(String, u32)> = file_scores.into_iter().collect();
    ranked_files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut out = Vec::new();
    for (file, _) in ranked_files {
        if let Some(syms) = snapshot.file_to_symbols.get(&file) {
            for s in syms.iter().take(4) {
                if !snapshot.tombstones.contains(s) {
                    out.push(s.clone());
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
    }
    out
}

fn recent_edit_signal(snapshot: &WorktreeSnapshot, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut files: Vec<&String> = snapshot.recent_edits.iter().collect();
    files.sort();
    for file in files {
        if let Some(syms) = snapshot.file_to_symbols.get(file) {
            for s in syms.iter().take(4) {
                if !snapshot.tombstones.contains(s) {
                    out.push(s.clone());
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
    }
    out
}

fn import_neighbour_signal(
    seed_files: &[String],
    snapshot: &WorktreeSnapshot,
    limit: usize,
) -> Vec<String> {
    let mut neighbour_files = Vec::new();
    let mut seen = HashSet::new();
    for sf in seed_files {
        seen.insert(sf.clone());
    }
    for sf in seed_files {
        for n in snapshot.graph.neighbours(sf) {
            if seen.insert(n.clone()) {
                neighbour_files.push(n);
            }
        }
    }

    let mut out = Vec::new();
    for file in neighbour_files {
        if let Some(syms) = snapshot.file_to_symbols.get(&file) {
            for s in syms.iter().take(4) {
                if !snapshot.tombstones.contains(s) {
                    out.push(s.clone());
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
    }
    out
}

fn hub_signal(snapshot: &WorktreeSnapshot, limit: usize) -> Vec<String> {
    let mut hub_files: Vec<(&String, usize)> = snapshot
        .graph
        .hub_files
        .iter()
        .map(|f| {
            (
                f,
                snapshot
                    .graph
                    .module_centrality
                    .get(f)
                    .copied()
                    .unwrap_or(0),
            )
        })
        .collect();
    hub_files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));

    let mut out = Vec::new();
    for (file, _) in hub_files {
        if let Some(syms) = snapshot.file_to_symbols.get(file) {
            for s in syms.iter().take(4) {
                if !snapshot.tombstones.contains(s) {
                    out.push(s.clone());
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
    }
    out
}
