use crate::model_port::{DecisionModelPort, ModelError, Question};
use crate::normalizer::NormalizedQuery;
use crate::retriever::{Candidate, CandidateRetriever};
use cx_core::hash::estimate_tokens;
use cx_core::types::{Block, Level, LowConfidenceHint, Reason, TaskType};
use cx_index::store::WorktreeSnapshot;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

/// Configurable probability thresholds calibrated for coarse-to-fine scoring (§8.1).
#[derive(Debug, Clone)]
pub struct ScoringThresholds {
    pub coarse_keep: f32,
    pub fine_full: f32,
    pub fine_skeleton: f32,
    pub low_confidence_max_p_full: f32,
    pub max_fine_candidates: usize,
    pub window_line_limit: usize,
}

impl Default for ScoringThresholds {
    fn default() -> Self {
        Self {
            coarse_keep: 0.30,
            fine_full: 0.52,
            fine_skeleton: 0.25,
            low_confidence_max_p_full: 0.30,
            max_fine_candidates: 12,
            window_line_limit: 80,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScoredBlock {
    pub block: Block,
    pub level: Level,
    pub p_full: f32,
    pub reasons: BTreeSet<Reason>,
    pub pinned: bool,
}

#[derive(Debug, Clone)]
pub struct RelevanceOutcome {
    pub scored_blocks: Vec<ScoredBlock>,
    pub scored_count: usize,
    pub widened_query: bool,
    pub max_p_full: f32,
    pub low_confidence_hint: Option<LowConfidenceHint>,
}

pub struct ScoreRequest<'a> {
    pub adaptive: bool,
    pub model: &'a dyn DecisionModelPort,
    pub retriever: &'a CandidateRetriever,
    pub query: &'a NormalizedQuery,
    pub task_type: TaskType,
    pub snapshot: &'a WorktreeSnapshot,
    pub candidates: &'a [Candidate],
    pub deadline: Instant,
    pub trace_dir: Option<&'a Path>,
}

pub struct RelevanceEngine {
    thresholds: ScoringThresholds,
}

impl Default for RelevanceEngine {
    fn default() -> Self {
        Self::new(ScoringThresholds::default())
    }
}

impl RelevanceEngine {
    pub fn new(thresholds: ScoringThresholds) -> Self {
        Self { thresholds }
    }

    /// Only a literal lookup is safe to answer from a pin. Behavioural questions,
    /// ambiguous names and requests for callers still need the model.
    pub fn exact_lookup(
        query: &NormalizedQuery,
        task: TaskType,
        candidates: &[Candidate],
    ) -> Option<RelevanceOutcome> {
        if task != TaskType::Explain || query.exact_symbols.len() > 1 {
            return None;
        }
        let mut pins = candidates.iter().filter(|c| c.pinned);
        let candidate = pins.next()?;
        let block = &candidate.block;
        if pins.next().is_some()
            || !query.scope_hints.is_empty()
            || matches!(
                block.kind,
                cx_core::types::BlockKind::DocBlock | cx_core::types::BlockKind::ConfigBlock
            )
        {
            return None;
        }
        let intent = query.raw_intent.trim().trim_end_matches(['?', '.']);
        let (verb, target) = intent.split_once(char::is_whitespace)?;
        if !matches!(
            verb.to_ascii_lowercase().as_str(),
            "find" | "show" | "locate"
        ) {
            return None;
        }
        let target = target.trim().trim_matches('`').trim_end_matches("()");
        let matches = |s: &str| s == block.name || s == block.symbol_id;
        if !matches(target) || query.exact_symbols.iter().any(|s| !matches(s)) {
            return None;
        }
        Some(RelevanceOutcome {
            scored_blocks: vec![ScoredBlock {
                block: block.clone(),
                level: Level::Full,
                p_full: 1.0,
                reasons: candidate.reasons.clone(),
                pinned: true,
            }],
            scored_count: 0,
            widened_query: false,
            max_p_full: 1.0,
            low_confidence_hint: None,
        })
    }

    /// Run coarse-to-fine scoring via `DecisionModelPort` (§8.1).
    pub async fn score_candidates(
        &self,
        req: ScoreRequest<'_>,
    ) -> Result<RelevanceOutcome, ModelError> {
        let model = req.model;
        let retriever = req.retriever;
        let query = req.query;
        let task_type = req.task_type;
        let snapshot = req.snapshot;
        let candidates = req.candidates;
        let deadline = req.deadline;
        let trace_dir = req.trace_dir;
        if candidates.is_empty() {
            return Ok(RelevanceOutcome {
                scored_blocks: Vec::new(),
                scored_count: 0,
                widened_query: false,
                max_p_full: 0.0,
                low_confidence_hint: Some(build_low_confidence_hint(snapshot, &[])),
            });
        }

        let caps = model.capabilities();
        let max_q = caps.max_questions.min(64);
        let fine_cap = self
            .thresholds
            .max_fine_candidates
            .min(if caps.supports_score {
                max_q
            } else {
                max_q / 2
            });
        let skip_coarse = req.adaptive && candidates.len() <= fine_cap;

        // 1. Coarse pass: signatures of non-pinned, non-bypass candidates (§8.1).
        let coarse_pool: Vec<&Candidate> = candidates
            .iter()
            .filter(|c| !c.pinned && !c.body_bypass)
            .take(max_q)
            .collect();

        let mut coarse_scores: HashMap<String, f32> = HashMap::new();
        if !skip_coarse && !coarse_pool.is_empty() {
            let (state, questions, tag_to_sym) =
                build_coarse_request(query, &coarse_pool, caps.context_window);
            if !questions.is_empty() {
                maybe_write_trace(trace_dir, "coarse", &state);
                let answers = model.score(&state, &questions, deadline).await?;
                for (tag, sym_id) in tag_to_sym {
                    let p_yes = answers.get(&tag).map(|a| a.prob("yes")).unwrap_or(0.0);
                    coarse_scores.insert(sym_id, p_yes);
                }
            }
        }

        // Select fine-pass set: pinned + body_bypass + top coarse survivors.
        let mut fine_set: Vec<&Candidate> = Vec::new();
        let mut seen_fine = HashSet::new();

        for c in candidates.iter().filter(|c| c.pinned) {
            if seen_fine.insert(c.block.symbol_id.clone()) {
                fine_set.push(c);
            }
        }
        for c in candidates.iter().filter(|c| c.body_bypass) {
            if seen_fine.insert(c.block.symbol_id.clone()) {
                fine_set.push(c);
            }
        }

        let mut survivors: Vec<(&Candidate, f32)> = coarse_pool
            .iter()
            .filter_map(|c| {
                let p = coarse_scores
                    .get(&c.block.symbol_id)
                    .copied()
                    .unwrap_or(0.0);
                if skip_coarse || p >= self.thresholds.coarse_keep {
                    Some((*c, p))
                } else {
                    None
                }
            })
            .collect();
        survivors.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        for (c, _) in survivors {
            if fine_set.len() >= fine_cap {
                break;
            }
            if seen_fine.insert(c.block.symbol_id.clone()) {
                fine_set.push(c);
            }
        }
        // Ensure at least top-6 candidates reach fine pass even if coarse scores are modest.
        if fine_set.len() < 6.min(fine_cap) {
            for c in candidates {
                if fine_set.len() >= 6.min(fine_cap) {
                    break;
                }
                if seen_fine.insert(c.block.symbol_id.clone()) {
                    fine_set.push(c);
                }
            }
        }
        fine_set.truncate(fine_cap);

        // 2. Fine pass: bodies (keyword-centred windows for long blocks) (§8.1).
        let (fine_state, fine_questions, fine_tag_map) = build_fine_request(
            query,
            &fine_set,
            caps.supports_score,
            self.thresholds.window_line_limit,
            caps.context_window,
        );
        let fine_answers = if fine_questions.is_empty() {
            HashMap::new()
        } else {
            maybe_write_trace(trace_dir, "fine", &fine_state);
            model.score(&fine_state, &fine_questions, deadline).await?
        };

        let mut scored_blocks = Vec::new();
        let mut max_p_full = 0.0_f32;

        for (tag, cand) in fine_tag_map {
            let (p_full, p_skel) = if caps.supports_score {
                let ans = fine_answers.get(&tag);
                (
                    ans.map(|a| a.prob("full")).unwrap_or(0.0),
                    ans.map(|a| a.prob("skeleton")).unwrap_or(0.0),
                )
            } else {
                let p_rel = fine_answers
                    .get(&format!("{tag}:rel"))
                    .map(|a| a.prob("yes"))
                    .unwrap_or(0.0);
                let p_body = fine_answers
                    .get(&format!("{tag}:full"))
                    .map(|a| a.prob("yes"))
                    .unwrap_or(0.0);
                (p_rel * p_body, p_rel * (1.0 - p_body))
            };

            max_p_full = max_p_full.max(p_full);

            let level = if p_full >= self.thresholds.fine_full {
                Some(Level::Full)
            } else if p_full + p_skel >= self.thresholds.fine_skeleton || cand.pinned {
                Some(Level::Skeleton)
            } else {
                None
            };

            if let Some(lvl) = level {
                scored_blocks.push(ScoredBlock {
                    block: cand.block.clone(),
                    level: lvl,
                    p_full,
                    reasons: cand.reasons.clone(),
                    pinned: cand.pinned,
                });
            }
        }

        // 3. Optional one-shot query widening on low confidence if time remains (§8.1).
        let mut widened_query = false;
        let mut scored_syms: HashSet<String> = coarse_pool
            .iter()
            .map(|c| c.block.symbol_id.clone())
            .chain(fine_set.iter().map(|c| c.block.symbol_id.clone()))
            .collect();
        let time_left = deadline.saturating_duration_since(Instant::now());
        if max_p_full < self.thresholds.low_confidence_max_p_full
            && time_left > Duration::from_millis(500)
        {
            if let Some(widened_q) = build_widened_query(query, candidates, snapshot) {
                let existing: HashSet<String> = candidates
                    .iter()
                    .map(|c| c.block.symbol_id.clone())
                    .collect();
                let new_cands: Vec<Candidate> = retriever
                    .retrieve(&widened_q, task_type, snapshot, 32)
                    .into_iter()
                    .filter(|c| !existing.contains(&c.block.symbol_id))
                    .take(max_q)
                    .collect();

                if !new_cands.is_empty() {
                    let refs: Vec<&Candidate> = new_cands.iter().collect();
                    let (w_state, w_qs, w_map) =
                        build_coarse_request(&widened_q, &refs, caps.context_window);
                    if !w_qs.is_empty() {
                        maybe_write_trace(trace_dir, "widened_coarse", &w_state);
                        if let Ok(w_ans) = model.score(&w_state, &w_qs, deadline).await {
                            widened_query = true;
                            for (tag, sym_id) in w_map {
                                scored_syms.insert(sym_id.clone());
                                let p = w_ans.get(&tag).map(|a| a.prob("yes")).unwrap_or(0.0);
                                if p >= self.thresholds.coarse_keep {
                                    if let Some(c) =
                                        new_cands.iter().find(|c| c.block.symbol_id == sym_id)
                                    {
                                        let mut r = c.reasons.clone();
                                        r.insert(Reason::Widened);
                                        let lvl = if p >= self.thresholds.fine_full {
                                            Level::Full
                                        } else {
                                            Level::Skeleton
                                        };
                                        max_p_full = max_p_full.max(p);
                                        scored_blocks.push(ScoredBlock {
                                            block: c.block.clone(),
                                            level: lvl,
                                            p_full: p,
                                            reasons: r,
                                            pinned: false,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let scored_count = scored_syms.len();

        scored_blocks.sort_by(|a, b| {
            b.p_full
                .partial_cmp(&a.p_full)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.block.symbol_id.cmp(&b.block.symbol_id))
        });

        let low_confidence_hint = if max_p_full < self.thresholds.low_confidence_max_p_full {
            Some(build_low_confidence_hint(snapshot, candidates))
        } else {
            None
        };

        Ok(RelevanceOutcome {
            scored_blocks,
            scored_count,
            widened_query,
            max_p_full,
            low_confidence_hint,
        })
    }

    /// Degraded ranking when the decision model is unavailable/loading/slow (§8.2).
    pub fn degraded_from_candidates(candidates: &[Candidate]) -> RelevanceOutcome {
        let mut scored_blocks = Vec::new();
        let max_rrf = candidates
            .first()
            .map(|c| c.rrf_score)
            .unwrap_or(1.0)
            .max(1e-6);

        for (idx, c) in candidates.iter().take(24).enumerate() {
            let norm = (c.rrf_score / max_rrf).clamp(0.1, 0.9);
            let level = if idx < 5 || c.pinned {
                Level::Full
            } else {
                Level::Skeleton
            };
            scored_blocks.push(ScoredBlock {
                block: c.block.clone(),
                level,
                p_full: norm,
                reasons: c.reasons.clone(),
                pinned: c.pinned,
            });
        }

        let max_p_full = scored_blocks
            .iter()
            .map(|b| b.p_full)
            .fold(0.0_f32, f32::max);

        RelevanceOutcome {
            scored_blocks,
            scored_count: 0,
            widened_query: false,
            max_p_full,
            low_confidence_hint: None,
        }
    }
}

/// Sanitize `[B..]` / `[/B..]` tags inside prompt views so they cannot collide with block delimiters.
fn sanitize_delimiters(text: &str) -> String {
    text.replace("[B", "[ B").replace("[/B", "[/ B")
}

fn model_task(query: &NormalizedQuery) -> String {
    let mut task = sanitize_delimiters(&query.raw_intent);
    for (label, hints) in [
        ("Identifiers", &query.exact_symbols),
        ("Preferred paths", &query.scope_hints),
    ] {
        if !hints.is_empty() {
            let value: String = hints.join(", ").chars().take(512).collect();
            task.push_str(&format!("\n{label}: {}", sanitize_delimiters(&value)));
        }
    }
    task
}

fn model_location(block: &Block) -> String {
    if block.scope_chain.is_empty() {
        sanitize_delimiters(&block.file_path)
    } else {
        sanitize_delimiters(&block.symbol_id)
    }
}

/// Build request-local `[B00]...[/B00]` coarse pass state (§8.1).
fn build_coarse_request(
    query: &NormalizedQuery,
    candidates: &[&Candidate],
    context_window: usize,
) -> (String, BTreeMap<String, Question>, Vec<(String, String)>) {
    let token_cap = (context_window * 85) / 100;
    let mut state = format!("Task: {}\n\nCandidates:\n", model_task(query));
    let mut used_tokens = estimate_tokens(&state);
    let mut questions = BTreeMap::new();
    let mut tag_map = Vec::with_capacity(candidates.len());

    for (idx, cand) in candidates.iter().enumerate() {
        let tag = format!("B{idx:02}");
        let mut entry = format!(
            "[{tag}] {} ({:?}) - {}\n",
            model_location(&cand.block),
            cand.block.kind,
            sanitize_delimiters(&cand.block.signature)
        );
        if !cand.block.doc.is_empty() {
            let first_doc = cand.block.doc.lines().take(2).collect::<Vec<_>>().join(" ");
            entry.push_str(&format!("  doc: {}\n", sanitize_delimiters(&first_doc)));
        }
        entry.push_str(&format!("[/{tag}]\n"));

        let entry_tokens = estimate_tokens(&entry);
        if !questions.is_empty() && used_tokens + entry_tokens > token_cap {
            break;
        }
        used_tokens += entry_tokens;
        state.push_str(&entry);

        questions.insert(
            tag.clone(),
            Question::Noul {
                instructions: format!(
                    "Is block [{tag}] likely needed to answer or implement the task?"
                ),
            },
        );
        tag_map.push((tag, cand.block.symbol_id.clone()));
    }

    (state, questions, tag_map)
}

/// Build request-local `[B00]...[/B00]` fine pass state with keyword-centred windows (§8.1).
fn build_fine_request<'a>(
    query: &NormalizedQuery,
    candidates: &[&'a Candidate],
    supports_score: bool,
    line_limit: usize,
    context_window: usize,
) -> (
    String,
    BTreeMap<String, Question>,
    Vec<(String, &'a Candidate)>,
) {
    let token_cap = (context_window * 85) / 100;
    let mut state = format!("Task: {}\n\nCandidate Bodies:\n", model_task(query));
    let mut used_tokens = estimate_tokens(&state);
    let mut questions = BTreeMap::new();
    let mut tag_map = Vec::with_capacity(candidates.len());

    for (idx, cand) in candidates.iter().enumerate() {
        let tag = format!("B{idx:02}");
        let view = sanitize_delimiters(&keyword_centred_window(
            &cand.block,
            &query.terms,
            line_limit,
        ));
        let entry = format!(
            "[{tag}] {}\n{view}\n[/{tag}]\n",
            model_location(&cand.block)
        );
        let entry_tokens = estimate_tokens(&entry);
        if !questions.is_empty() && used_tokens + entry_tokens > token_cap {
            break;
        }
        used_tokens += entry_tokens;
        state.push_str(&entry);

        if supports_score {
            questions.insert(
                tag.clone(),
                Question::Score {
                    instructions: format!(
                        "How much of block [{tag}] does the coding agent need for the task?"
                    ),
                    levels: vec![
                        "drop: unrelated to the task".into(),
                        "skeleton: supporting context where signature or overview is enough".into(),
                        "full: core implementation body needed to understand, explain, or edit"
                            .into(),
                    ],
                },
            );
        } else {
            questions.insert(
                format!("{tag}:rel"),
                Question::Noul {
                    instructions: format!("Is block [{tag}] relevant to the task?"),
                },
            );
            questions.insert(
                format!("{tag}:full"),
                Question::Noul {
                    instructions: format!(
                        "Does the coding agent need the full body of [{tag}] (not just its signature)?"
                    ),
                },
            );
        }
        tag_map.push((tag, *cand));
    }

    (state, questions, tag_map)
}

/// Keyword-centred window for bodies exceeding `line_limit` (§8.1):
/// signature, rationale comments, a few lines around each query-term match, head & tail with omission markers.
pub fn keyword_centred_window(block: &Block, terms: &[String], line_limit: usize) -> String {
    let lines: Vec<&str> = block.body.lines().collect();
    if lines.len() <= line_limit {
        return block.body.clone();
    }

    let mut keep = vec![false; lines.len()];
    // Always keep head (signature + top lines) and tail.
    for flag in keep.iter_mut().take(10.min(lines.len())) {
        *flag = true;
    }
    let tail_start = lines.len().saturating_sub(6);
    for flag in keep.iter_mut().skip(tail_start) {
        *flag = true;
    }

    // Keep rationale comments and +/- 3 lines around query-term matches.
    for (i, line) in lines.iter().enumerate() {
        let lower = line.to_ascii_lowercase();
        let is_rationale = line.contains("WHY:")
            || line.contains("NOTE:")
            || line.contains("INVARIANT:")
            || line.contains("HACK:");
        let is_match = terms.iter().any(|t| t.len() >= 3 && lower.contains(t));
        if is_rationale || is_match {
            let lo = i.saturating_sub(3);
            let hi = (i + 3).min(lines.len() - 1);
            for flag in keep.iter_mut().take(hi + 1).skip(lo) {
                *flag = true;
            }
        }
    }

    let tail_count = 6.min(lines.len());
    let tail_start = lines.len().saturating_sub(tail_count);
    let body_budget = line_limit.saturating_sub(tail_count + 1);

    let mut out = Vec::new();
    let mut skipping = false;
    let mut skipped_count = 0usize;
    for (i, line) in lines.iter().enumerate().take(tail_start) {
        if keep[i] {
            if skipping {
                out.push(format!("// ... ({skipped_count} lines omitted) ..."));
                skipping = false;
                skipped_count = 0;
            }
            let truncated: String = if line.chars().count() > 300 {
                let prefix: String = line.chars().take(297).collect();
                format!("{prefix}...")
            } else {
                (*line).to_string()
            };
            out.push(truncated);
            if out.len() >= body_budget {
                let omitted = tail_start.saturating_sub(i + 1);
                if omitted > 0 {
                    out.push(format!("// ... ({omitted} lines omitted) ..."));
                }
                skipping = false;
                break;
            }
        } else {
            skipping = true;
            skipped_count += 1;
        }
    }
    if skipping && skipped_count > 0 {
        out.push(format!("// ... ({skipped_count} lines omitted) ..."));
    }
    for line in &lines[tail_start..] {
        let truncated: String = if line.chars().count() > 300 {
            let prefix: String = line.chars().take(297).collect();
            format!("{prefix}...")
        } else {
            (*line).to_string()
        };
        out.push(truncated);
    }
    out.join("\n")
}

fn build_widened_query(
    orig: &NormalizedQuery,
    candidates: &[Candidate],
    snapshot: &WorktreeSnapshot,
) -> Option<NormalizedQuery> {
    let mut terms = orig.terms.clone();
    let mut seen: HashSet<String> = terms.iter().cloned().collect();
    let mut added = 0usize;

    for c in candidates.iter().take(4) {
        if let Some(syms) = snapshot.file_to_symbols.get(&c.block.file_path) {
            for s in syms.iter().take(4) {
                if let Some(b) = snapshot.block(s) {
                    let t = b.name.to_ascii_lowercase();
                    if t.len() >= 3 && seen.insert(t.clone()) {
                        terms.push(t);
                        added += 1;
                    }
                }
            }
        }
        for nfile in snapshot
            .graph
            .neighbours(&c.block.file_path)
            .into_iter()
            .take(3)
        {
            if let Some(stem) = Path::new(&nfile).file_stem().and_then(|s| s.to_str()) {
                let t = stem.to_ascii_lowercase();
                if t.len() >= 3 && seen.insert(t.clone()) {
                    terms.push(t);
                    added += 1;
                }
            }
        }
    }

    if added == 0 {
        return None;
    }

    Some(NormalizedQuery {
        raw_intent: orig.raw_intent.clone(),
        terms,
        exact_symbols: orig.exact_symbols.clone(),
        intent_symbols: orig.intent_symbols.clone(),
        scope_hints: orig.scope_hints.clone(),
    })
}

fn build_low_confidence_hint(
    snapshot: &WorktreeSnapshot,
    candidates: &[Candidate],
) -> LowConfidenceHint {
    let mut scopes = BTreeSet::new();
    let mut symbols = BTreeSet::new();
    for c in candidates.iter().take(6) {
        if let Some(parent) = Path::new(&c.block.file_path)
            .parent()
            .and_then(|p| p.to_str())
        {
            if !parent.is_empty() {
                scopes.insert(parent.to_string());
            }
        }
        symbols.insert(c.block.name.clone());
    }
    if scopes.is_empty() {
        for f in snapshot.graph.hub_files.iter().take(5) {
            scopes.insert(f.clone());
        }
    }
    LowConfidenceHint {
        suggested_scopes: scopes.into_iter().take(5).collect(),
        suggested_symbols: symbols.into_iter().take(8).collect(),
        message: "Confidence was low across candidates. Try refining `intent`, supplying exact identifiers in `keywords_or_symbols`, or narrowing `scope_hints`.".to_string(),
    }
}

fn maybe_write_trace(trace_dir: Option<&Path>, pass: &str, state: &str) {
    let Some(dir) = trace_dir else {
        return;
    };
    if std::fs::create_dir_all(dir).is_ok() {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let path = dir.join(format!("trace_{ts}_{pass}.txt"));
        let _ = std::fs::write(path, state);
    }
}
