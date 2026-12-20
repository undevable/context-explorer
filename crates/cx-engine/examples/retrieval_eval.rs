//! Deterministic retrieval-only evaluation: indexes a workspace, runs `QueryNormalizer` +
//! `CandidateRetriever` (no daemon, no decision model) and reports where ground-truth symbols
//! land in the candidate list.
//!
//! Usage: `cargo run --release -p cx-engine --example retrieval_eval -- [-v] SUITE.json WORKSPACE [SUITE.json WORKSPACE ...]`
//! Suites use the `bench/suites/*.json` format.

use cx_core::config::IndexConfig;
use cx_core::types::ExploreCodebaseInput;
use cx_engine::normalizer::QueryNormalizer;
use cx_engine::retriever::{CandidateRetriever, MAX_CANDIDATES};
use cx_index::indexer::WorkspaceIndexer;
use cx_index::store::IndexStore;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

const KS: [usize; 3] = [5, 12, MAX_CANDIDATES];

fn main() -> anyhow::Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let verbose = args.first().is_some_and(|a| a == "-v");
    if verbose {
        args.remove(0);
    }
    anyhow::ensure!(
        !args.is_empty() && args.len().is_multiple_of(2),
        "usage: retrieval_eval [-v] SUITE.json WORKSPACE [SUITE.json WORKSPACE ...]"
    );

    let normalizer = QueryNormalizer::new();
    let retriever = CandidateRetriever::new();
    let (mut total, mut mrr_sum, mut tasks) = (0usize, 0.0f64, 0usize);
    let mut hits = [0usize; KS.len()];

    for pair in args.chunks(2) {
        let suite: Value = serde_json::from_str(&std::fs::read_to_string(&pair[0])?)?;
        let root = std::fs::canonicalize(PathBuf::from(&pair[1]))?;
        let indexer = Arc::new(WorkspaceIndexer::new(
            Arc::new(IndexStore::new()),
            &IndexConfig::default(),
        ));
        indexer.index_workspace_full(&root);
        let snapshot = indexer
            .store()
            .snapshot(&root)
            .ok_or_else(|| anyhow::anyhow!("no snapshot for {}", root.display()))?;

        for task in suite["tasks"].as_array().into_iter().flatten() {
            let mut input_v = task["input"].clone();
            input_v["workspace_root"] = Value::String(root.display().to_string());
            let input: ExploreCodebaseInput = serde_json::from_value(input_v)?;
            let query = normalizer.normalize(&input);
            let cands = retriever.retrieve(&query, input.task_type, &snapshot, MAX_CANDIDATES);
            let ids: Vec<&str> = cands.iter().map(|c| c.block.symbol_id.as_str()).collect();

            let id = task["id"].as_str().unwrap_or("?");
            let mut ranks = Vec::new();
            let mut first = None::<usize>;
            for sym in task["expected_symbols"].as_array().into_iter().flatten() {
                let sym = sym.as_str().unwrap_or_default();
                let rank = ids.iter().position(|s| *s == sym).map(|p| p + 1);
                total += 1;
                for (i, k) in KS.iter().enumerate() {
                    if rank.is_some_and(|r| r <= *k) {
                        hits[i] += 1;
                    }
                }
                if let Some(r) = rank {
                    first = Some(first.map_or(r, |f| f.min(r)));
                }
                ranks.push(rank.map_or("-".to_string(), |r| r.to_string()));
            }
            tasks += 1;
            mrr_sum += first.map_or(0.0, |r| 1.0 / r as f64);
            println!("{id:8} ranks=[{}]", ranks.join(","));
            if verbose {
                println!("         terms={:?}", query.terms);
                for c in cands.iter().take(8) {
                    println!(
                        "         {:.4} {}{} {}",
                        c.rrf_score,
                        if c.pinned { "P" } else { " " },
                        if c.body_bypass { "B" } else { " " },
                        c.block.symbol_id
                    );
                }
            }
        }
    }

    let pct = |h: usize| 100.0 * h as f64 / total.max(1) as f64;
    println!(
        "TOTAL symbols={total} tasks={tasks} R@5={:.1}% R@12={:.1}% R@64={:.1}% MRR={:.3}",
        pct(hits[0]),
        pct(hits[1]),
        pct(hits[2]),
        mrr_sum / tasks.max(1) as f64
    );
    Ok(())
}
