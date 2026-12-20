use cx_core::types::Block;
use std::collections::{HashMap, HashSet};

/// BM25S scoring variant (per Lù 2024, "BM25S: Orders of magnitude faster lexical search
/// via eager sparse scoring").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Bm25sMethod {
    /// Lucene BM25 (default in BM25S): `idf = ln(1 + (N - df + 0.5) / (df + 0.5))`.
    #[default]
    Lucene,
    /// Robertson/Okapi BM25: `idf = ln((N - df + 0.5) / (df + 0.5))` clamped >= 0.
    Okapi,
    /// BM25+ with delta shift (`delta = 0.5`).
    Bm25Plus,
}

/// Tokenize code/text into lowercase terms, splitting camelCase and snake_case identifiers
/// while also keeping the full identifier token for exact matches.
pub fn tokenize(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();

    for ch in input.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            cur.push(ch);
        } else if !cur.is_empty() {
            emit_identifier_tokens(&cur, &mut tokens);
            cur.clear();
        }
    }
    if !cur.is_empty() {
        emit_identifier_tokens(&cur, &mut tokens);
    }
    tokens
}

fn emit_identifier_tokens(ident: &str, out: &mut Vec<String>) {
    let lower = ident.to_ascii_lowercase();
    if lower.len() >= 2 {
        out.push(lower.clone());
    }
    for part in ident.split('_') {
        if part.is_empty() {
            continue;
        }
        let mut sub = String::new();
        let chars: Vec<char> = part.chars().collect();
        for (i, &c) in chars.iter().enumerate() {
            let prev_lower = i > 0 && chars[i - 1].is_lowercase();
            let next_lower = i + 1 < chars.len() && chars[i + 1].is_lowercase();
            if i > 0 && c.is_uppercase() && (prev_lower || next_lower) && !sub.is_empty() {
                let s = sub.to_ascii_lowercase();
                if s.len() >= 2 && s != lower {
                    out.push(s);
                }
                sub.clear();
            }
            sub.push(c);
        }
        if !sub.is_empty() {
            let s = sub.to_ascii_lowercase();
            if s.len() >= 2 && s != lower {
                out.push(s);
            }
        }
    }
}

/// Per-field term frequency vector for a single indexed block.
#[derive(Debug, Clone, Default)]
pub struct DocTerms {
    pub name_tf: HashMap<String, u32>,
    pub sig_tf: HashMap<String, u32>,
    pub doc_tf: HashMap<String, u32>,
    pub body_tf: HashMap<String, u32>,
    pub total_len: usize,
}

impl DocTerms {
    pub fn from_block(block: &Block) -> Self {
        let mut dt = Self::default();
        for t in tokenize(&block.name) {
            *dt.name_tf.entry(t).or_insert(0) += 1;
        }
        for s in &block.scope_chain {
            for t in tokenize(s) {
                *dt.name_tf.entry(t).or_insert(0) += 1;
            }
        }
        for t in tokenize(&block.signature) {
            *dt.sig_tf.entry(t).or_insert(0) += 1;
        }
        for t in tokenize(&block.doc) {
            *dt.doc_tf.entry(t).or_insert(0) += 1;
        }
        let body_toks = tokenize(&block.body);
        dt.total_len = body_toks.len().max(1);
        for t in body_toks {
            *dt.body_tf.entry(t).or_insert(0) += 1;
        }
        dt
    }

    fn unique_terms(&self) -> HashSet<&str> {
        let mut s = HashSet::new();
        for k in self.name_tf.keys() {
            s.insert(k.as_str());
        }
        for k in self.sig_tf.keys() {
            s.insert(k.as_str());
        }
        for k in self.doc_tf.keys() {
            s.insert(k.as_str());
        }
        for k in self.body_tf.keys() {
            s.insert(k.as_str());
        }
        s
    }
}

/// Compiled BM25S eager sparse score matrix in CSC (Compressed Sparse Column) layout.
///
/// Every `(term, doc)` BM25S score is precomputed at index time so query execution is
/// purely contiguous slice gather + sum (zero `ln`/division at query time).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CompiledBm25s {
    /// Corpus statistics needed by deltas even when only the compiled base was restored.
    pub total_len: usize,
    /// Dense doc_id -> symbol_id mapping.
    pub doc_symbols: Vec<String>,
    /// Vocabulary: term -> column index into `indptr`.
    pub vocab: HashMap<String, usize>,
    /// CSC column pointers of length `vocab.len() + 1`.
    pub indptr: Vec<usize>,
    /// CSC row indices (dense `doc_id`s).
    pub indices: Vec<u32>,
    /// Precomputed field-weighted BM25S scores aligned with `indices`.
    pub scores: Vec<f32>,
    /// Precomputed body-only BM25S scores (for body-match bypass §8.1) aligned with `indices`.
    pub body_scores: Vec<f32>,
}

/// In-memory field-weighted BM25S lexical index (§7.4).
#[derive(Debug, Clone)]
pub struct LexicalIndex {
    pub method: Bm25sMethod,
    pub k1: f32,
    pub b: f32,
    pub delta: f32,
    /// symbol_id -> DocTerms (source of truth for incremental delta updates & recompilation).
    pub docs: HashMap<String, DocTerms>,
    /// Eagerly precomputed BM25S CSC matrix.
    pub compiled: CompiledBm25s,
    dirty: bool,
}

impl Default for LexicalIndex {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct LexicalHit {
    pub symbol_id: String,
    pub total_score: f32,
    pub body_score: f32,
}

impl LexicalIndex {
    pub fn new() -> Self {
        Self::with_params(Bm25sMethod::Lucene, 1.5, 0.75, 0.5)
    }

    pub fn with_params(method: Bm25sMethod, k1: f32, b: f32, delta: f32) -> Self {
        Self {
            method,
            k1,
            b,
            delta,
            docs: HashMap::new(),
            compiled: CompiledBm25s::default(),
            dirty: false,
        }
    }

    pub fn upsert(&mut self, block: &Block) {
        let dt = DocTerms::from_block(block);
        self.docs.insert(block.symbol_id.clone(), dt);
        self.dirty = true;
    }

    pub fn remove(&mut self, symbol_id: &str) {
        if self.docs.remove(symbol_id).is_some() {
            self.dirty = true;
        }
    }

    /// Eagerly precompute the BM25S CSC sparse score matrix over all documents in this index.
    pub fn compile(&mut self) {
        self.compile_with_corpus_stats(None);
    }

    /// Compile BM25S CSC matrix, optionally borrowing corpus-level `N`, `avg_dl`, and `df`
    /// from `base` so delta documents do not suffer an IDF penalty against a large base index.
    pub fn compile_with_corpus_stats(&mut self, base: Option<&LexicalIndex>) {
        if !self.dirty {
            return;
        }
        self.dirty = false;

        let n_docs = self.docs.len();
        if n_docs == 0 {
            self.compiled = CompiledBm25s::default();
            return;
        }

        // Field weights: symbol name > signature > doc/rationale > body (§8.1).
        const W_NAME: f32 = 4.0;
        const W_SIG: f32 = 2.5;
        const W_DOC: f32 = 1.8;
        const W_BODY: f32 = 1.0;

        let mut doc_symbols: Vec<String> = self.docs.keys().cloned().collect();
        doc_symbols.sort();

        let delta_total_len: usize = doc_symbols.iter().map(|s| self.docs[s].total_len).sum();

        let (n_f, avg_dl) = match base {
            Some(b) if !b.compiled.doc_symbols.is_empty() => {
                let b_len = b.compiled.total_len;
                let total_docs = b.compiled.doc_symbols.len() + n_docs;
                let avg = ((b_len + delta_total_len) as f32 / total_docs as f32).max(1.0);
                (total_docs as f32, avg)
            }
            _ => (
                n_docs as f32,
                (delta_total_len as f32 / n_docs as f32).max(1.0),
            ),
        };

        // Collect postings per term: term -> Vec<(doc_idx, weighted_tf, body_only_tf)>
        let mut columns: HashMap<String, Vec<(u32, f32, f32)>> = HashMap::new();

        for (doc_idx, sym) in doc_symbols.iter().enumerate() {
            let dt = &self.docs[sym];
            let norm = 1.0 - self.b + self.b * (dt.total_len as f32 / avg_dl);
            let k1_norm = self.k1 * norm;

            for term in dt.unique_terms() {
                let tf_name = *dt.name_tf.get(term).unwrap_or(&0) as f32;
                let tf_sig = *dt.sig_tf.get(term).unwrap_or(&0) as f32;
                let tf_doc = *dt.doc_tf.get(term).unwrap_or(&0) as f32;
                let tf_body = *dt.body_tf.get(term).unwrap_or(&0) as f32;

                let weighted_tf =
                    W_NAME * tf_name + W_SIG * tf_sig + W_DOC * tf_doc + W_BODY * tf_body;
                let tfc = self.tf_component(weighted_tf, k1_norm);
                let body_tfc = if tf_body > 0.0 && tf_name == 0.0 {
                    self.tf_component(tf_body, k1_norm)
                } else {
                    0.0
                };

                columns
                    .entry(term.to_string())
                    .or_default()
                    .push((doc_idx as u32, tfc, body_tfc));
            }
        }

        // Materialize CSC arrays with eager `idf * tfc` scores.
        let mut vocab = HashMap::with_capacity(columns.len());
        let mut indptr = Vec::with_capacity(columns.len() + 1);
        let nnz: usize = columns.values().map(|v| v.len()).sum();
        let mut indices = Vec::with_capacity(nnz);
        let mut scores = Vec::with_capacity(nnz);
        let mut body_scores = Vec::with_capacity(nnz);

        indptr.push(0);
        for (term, entries) in columns {
            let base_df = base
                .and_then(|b| b.compiled.vocab.get(&term).copied())
                .map(|col| (b_indptr_len(base.unwrap(), col)) as f32)
                .unwrap_or(0.0);
            let df = (entries.len() as f32 + base_df).clamp(1.0, n_f);
            let idf = self.idf_component(n_f, df);
            let col_idx = vocab.len();
            vocab.insert(term, col_idx);

            for (doc_idx, tfc, body_tfc) in entries {
                indices.push(doc_idx);
                scores.push(idf * tfc);
                body_scores.push(idf * body_tfc);
            }
            indptr.push(indices.len());
        }

        self.compiled = CompiledBm25s {
            total_len: delta_total_len,
            doc_symbols,
            vocab,
            indptr,
            indices,
            scores,
            body_scores,
        };
    }

    #[inline]
    fn tf_component(&self, tf: f32, k1_norm: f32) -> f32 {
        if tf <= 0.0 {
            return 0.0;
        }
        match self.method {
            Bm25sMethod::Lucene => tf / (k1_norm + tf),
            Bm25sMethod::Okapi => (tf * (self.k1 + 1.0)) / (k1_norm + tf),
            Bm25sMethod::Bm25Plus => ((tf * (self.k1 + 1.0)) / (k1_norm + tf)) + self.delta,
        }
    }

    #[inline]
    fn idf_component(&self, n: f32, df: f32) -> f32 {
        match self.method {
            Bm25sMethod::Lucene => (1.0 + (n - df + 0.5) / (df + 0.5)).ln().max(0.05),
            Bm25sMethod::Okapi => ((n - df + 0.5) / (df + 0.5)).ln().max(0.05),
            Bm25sMethod::Bm25Plus => ((n + 1.0) / df).ln().max(0.05),
        }
    }

    /// Gather precomputed BM25S scores across base + delta respecting tombstones (§7.4).
    /// Zero `ln`/division at query time: purely sparse CSC slice accumulation.
    pub fn search_layered(
        base: &LexicalIndex,
        delta: &LexicalIndex,
        tombstones: &HashSet<String>,
        query_terms: &[String],
        limit: usize,
    ) -> Vec<LexicalHit> {
        if query_terms.is_empty() || limit == 0 {
            return Vec::new();
        }

        let mut acc: HashMap<&str, (f32, f32)> = HashMap::new();

        // 1. Gather from compiled base CSC matrix (skipping tombstoned or delta-overridden docs).
        accumulate_compiled(
            &base.compiled,
            query_terms,
            |sym| !tombstones.contains(sym) && !delta.docs.contains_key(sym),
            &mut acc,
        );

        // 2. Gather from compiled delta CSC matrix (skipping tombstoned docs).
        accumulate_compiled(
            &delta.compiled,
            query_terms,
            |sym| !tombstones.contains(sym),
            &mut acc,
        );

        let mut hits: Vec<LexicalHit> = acc
            .into_iter()
            .filter(|(_, (total, _))| *total > 0.0)
            .map(|(sym, (total_score, body_score))| LexicalHit {
                symbol_id: sym.to_string(),
                total_score,
                body_score,
            })
            .collect();

        let cmp = |a: &LexicalHit, b: &LexicalHit| {
            b.total_score
                .partial_cmp(&a.total_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.symbol_id.cmp(&b.symbol_id))
        };

        if hits.len() > limit {
            hits.select_nth_unstable_by(limit, cmp);
            hits.truncate(limit);
        }
        hits.sort_by(cmp);
        hits
    }
}

#[inline]
fn b_indptr_len(base: &LexicalIndex, col: usize) -> usize {
    base.compiled.indptr[col + 1] - base.compiled.indptr[col]
}

#[inline]
fn accumulate_compiled<'a, F>(
    c: &'a CompiledBm25s,
    query_terms: &[String],
    include_doc: F,
    acc: &mut HashMap<&'a str, (f32, f32)>,
) where
    F: Fn(&str) -> bool,
{
    if c.doc_symbols.is_empty() {
        return;
    }
    for term in query_terms {
        let Some(&col) = c.vocab.get(term) else {
            continue;
        };
        let start = c.indptr[col];
        let end = c.indptr[col + 1];
        let doc_slice = &c.indices[start..end];
        let score_slice = &c.scores[start..end];
        let body_slice = &c.body_scores[start..end];

        for i in 0..doc_slice.len() {
            let sym = c.doc_symbols[doc_slice[i] as usize].as_str();
            if !include_doc(sym) {
                continue;
            }
            let entry = acc.entry(sym).or_insert((0.0, 0.0));
            entry.0 += score_slice[i];
            entry.1 += body_slice[i];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cx_core::types::{BlockKind, IdStability};
    use std::collections::BTreeSet;

    fn make_block(id: &str, name: &str, body: &str) -> Block {
        Block {
            symbol_id: id.into(),
            id_stability: IdStability::Stable,
            kind: BlockKind::Function,
            name: name.into(),
            scope_chain: vec![],
            file_path: "src/test.rs".into(),
            line_range: [1, 3],
            byte_range: [0, body.len()],
            file_hash: "fh".into(),
            block_hash: "bh".into(),
            signature: format!("fn {name}()"),
            doc: String::new(),
            body: body.into(),
            tags: BTreeSet::new(),
            calls: vec![],
            implements: vec![],
            di_bindings: vec![],
        }
    }

    #[test]
    fn bm25s_eager_csc_ranks_name_above_body_and_respects_tombstones() {
        let mut base = LexicalIndex::new();
        base.upsert(&make_block(
            "a::verify_token",
            "verify_token",
            "fn verify_token() { check(); }",
        ));
        base.upsert(&make_block(
            "b::handle",
            "handle",
            "fn handle() { verify_token(); verify_token(); }",
        ));
        base.compile();

        let delta = LexicalIndex::new();
        let tombstones = HashSet::new();
        let hits = LexicalIndex::search_layered(
            &base,
            &delta,
            &tombstones,
            &["verify".into(), "token".into()],
            5,
        );
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].symbol_id, "a::verify_token");
        assert!(hits[1].body_score > 0.0);

        let mut tombs = HashSet::new();
        tombs.insert("a::verify_token".to_string());
        let hits2 = LexicalIndex::search_layered(
            &base,
            &delta,
            &tombs,
            &["verify".into(), "token".into()],
            5,
        );
        assert_eq!(hits2.len(), 1);
        assert_eq!(hits2[0].symbol_id, "b::handle");
    }

    #[test]
    fn delta_idf_stays_comparable_to_large_base() {
        let mut base = LexicalIndex::new();
        for i in 0..100 {
            base.upsert(&make_block(
                &format!("mod{i}::fn_{i}"),
                &format!("fn_{i}"),
                "fn helper() { do_work(); }",
            ));
        }
        base.upsert(&make_block(
            "auth::old_verify",
            "old_verify",
            "fn old_verify() { check_signature(); }",
        ));
        base.compile();

        let mut delta = LexicalIndex::new();
        delta.upsert(&make_block(
            "auth::new_verify",
            "new_verify",
            "fn new_verify() { check_signature(); }",
        ));
        delta.compile_with_corpus_stats(Some(&base));

        let mut tombs = HashSet::new();
        tombs.insert("auth::old_verify".to_string());
        let hits = LexicalIndex::search_layered(
            &base,
            &delta,
            &tombs,
            &["check".into(), "signature".into()],
            5,
        );
        assert!(!hits.is_empty());
        assert_eq!(hits[0].symbol_id, "auth::new_verify");
        assert!(hits[0].total_score > 1.0);
    }
}
