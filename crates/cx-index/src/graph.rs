use cx_core::types::Block;
use std::collections::{BTreeSet, HashMap, HashSet};

/// Per-worktree code graph derived from parsed blocks (§7.4).
#[derive(Debug, Clone, Default)]
pub struct CodeGraph {
    /// file_path -> imported file_paths (resolved within the repo)
    pub imports: HashMap<String, HashSet<String>>,
    /// file_path -> files that import it (reverse import edges)
    pub imported_by: HashMap<String, HashSet<String>>,
    /// interface/trait name -> list of implementing block symbol_ids
    pub interface_impls: HashMap<String, Vec<String>>,
    /// callee symbol name -> sorted caller symbol_ids (deterministic reverse call index)
    pub called_by: HashMap<String, Vec<String>>,
    /// symbol_id -> DI bindings declared on it
    pub di_bindings: HashMap<String, Vec<String>>,
    /// file_path -> centrality score (in-degree + out-degree)
    pub module_centrality: HashMap<String, usize>,
    /// top hub files (high centrality)
    pub hub_files: HashSet<String>,
}

impl CodeGraph {
    pub fn rebuild<'a>(
        blocks: impl Iterator<Item = &'a Block>,
        file_imports: &HashMap<String, Vec<String>>,
        all_files: &HashSet<String>,
    ) -> Self {
        let mut graph = Self::default();

        // Pre-index file stems/last segments in sorted order for O(1) deterministic import lookup.
        let sorted_files: BTreeSet<String> = all_files.iter().cloned().collect();
        let mut by_last_seg: HashMap<String, Vec<String>> = HashMap::new();
        for f in &sorted_files {
            let stem = f.rsplit_once('.').map(|(s, _)| s).unwrap_or(f.as_str());
            if let Some(seg) = stem.rsplit('/').next() {
                by_last_seg
                    .entry(seg.to_string())
                    .or_default()
                    .push(f.clone());
            }
        }

        // Resolve import strings to repo-relative files where possible.
        for (file, raw_imports) in file_imports {
            for imp in raw_imports {
                if let Some(target) = resolve_import_to_file(file, imp, all_files, &by_last_seg) {
                    if target != *file {
                        graph
                            .imports
                            .entry(file.clone())
                            .or_default()
                            .insert(target.clone());
                        graph
                            .imported_by
                            .entry(target)
                            .or_default()
                            .insert(file.clone());
                    }
                }
            }
        }

        // Index interface -> implementations, reverse calls, and DI bindings.
        let mut called_by_sets: HashMap<String, BTreeSet<String>> = HashMap::new();
        for block in blocks {
            for iface in &block.implements {
                graph
                    .interface_impls
                    .entry(iface.clone())
                    .or_default()
                    .push(block.symbol_id.clone());
            }
            for callee in &block.calls {
                if callee != &block.name {
                    called_by_sets
                        .entry(callee.clone())
                        .or_default()
                        .insert(block.symbol_id.clone());
                }
            }
            if !block.di_bindings.is_empty() {
                graph
                    .di_bindings
                    .insert(block.symbol_id.clone(), block.di_bindings.clone());
            }
        }
        for (callee, callers) in called_by_sets {
            graph
                .called_by
                .insert(callee, callers.into_iter().collect());
        }

        // Compute module centrality and mark top hubs.
        let mut scores: Vec<(String, usize)> = all_files
            .iter()
            .map(|f| {
                let in_deg = graph.imported_by.get(f).map(|s| s.len()).unwrap_or(0);
                let out_deg = graph.imports.get(f).map(|s| s.len()).unwrap_or(0);
                let score = in_deg * 2 + out_deg;
                (f.clone(), score)
            })
            .collect();

        for (f, sc) in &scores {
            graph.module_centrality.insert(f.clone(), *sc);
        }

        scores.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let hub_count = (all_files.len() / 10).clamp(1, 10);
        for (f, sc) in scores.into_iter().take(hub_count) {
            if sc >= 2 {
                graph.hub_files.insert(f);
            }
        }

        graph
    }

    /// Immediate import neighbours (both imported and importing) of a file, sorted deterministically.
    pub fn neighbours(&self, file: &str) -> Vec<String> {
        let mut out = BTreeSet::new();
        if let Some(s) = self.imports.get(file) {
            out.extend(s.iter().cloned());
        }
        if let Some(s) = self.imported_by.get(file) {
            out.extend(s.iter().cloned());
        }
        out.into_iter().collect()
    }
}

fn resolve_import_to_file(
    from_file: &str,
    raw_import: &str,
    all_files: &HashSet<String>,
    by_last_seg: &HashMap<String, Vec<String>>,
) -> Option<String> {
    let cleaned = raw_import.trim().replace("::", "/").replace('.', "/");

    // Relative TS/JS import (e.g. `./jwt` or `../auth/jwt`).
    if raw_import.starts_with("./") || raw_import.starts_with("../") {
        let parent = std::path::Path::new(from_file)
            .parent()
            .unwrap_or(std::path::Path::new(""));
        let joined = normalize_rel_path(&parent.join(raw_import));
        for ext in ["", ".ts", ".tsx", ".js", ".jsx", "/index.ts", "/index.js"] {
            let candidate = format!("{joined}{ext}");
            if all_files.contains(&candidate) {
                return Some(candidate);
            }
        }
    }

    // Match by suffix token (works across Rust `crate::auth::jwt`, Python `from auth.jwt`, Go, Java).
    let tail = cleaned
        .trim_start_matches("crate/")
        .trim_start_matches("super/")
        .trim_start_matches("self/");
    let last_seg = tail.rsplit('/').next().unwrap_or(tail);
    if last_seg.len() < 2 {
        return None;
    }

    let candidates = by_last_seg.get(last_seg)?;
    let tail_with_slash = format!("/{tail}");
    for f in candidates {
        let stem = f.rsplit_once('.').map(|(s, _)| s).unwrap_or(f.as_str());
        if stem == tail || stem.ends_with(&tail_with_slash) {
            return Some(f.clone());
        }
    }
    if candidates.len() == 1 {
        return Some(candidates[0].clone());
    }
    None
}

fn normalize_rel_path(path: &std::path::Path) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for comp in path.components() {
        match comp {
            std::path::Component::Normal(s) => {
                if let Some(st) = s.to_str() {
                    parts.push(st);
                }
            }
            std::path::Component::ParentDir => {
                parts.pop();
            }
            _ => {}
        }
    }
    parts.join("/")
}
