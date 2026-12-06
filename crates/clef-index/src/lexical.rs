use clef_core::types::Block;
use std::collections::{HashMap, HashSet};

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
    // Split on underscores and camelCase boundaries.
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

    pub fn unique_terms(&self) -> HashSet<&str> {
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

/// In-memory field-weighted BM25 inverted index (§7.4).
#[derive(Debug, Clone, Default)]
pub struct LexicalIndex {
    /// symbol_id -> DocTerms
    pub docs: HashMap<String, DocTerms>,
    /// term -> set of symbol_ids containing the term in any field
    pub postings: HashMap<String, HashSet<String>>,
    pub total_doc_len: usize,
}

#[derive(Debug, Clone)]
pub struct LexicalHit {
    pub symbol_id: String,
    pub total_score: f32,
    pub body_score: f32,
}

impl LexicalIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn upsert(&mut self, block: &Block) {
        self.remove(&block.symbol_id);
        let dt = DocTerms::from_block(block);
        self.total_doc_len += dt.total_len;
        for term in dt.unique_terms() {
            self.postings
                .entry(term.to_string())
                .or_default()
                .insert(block.symbol_id.clone());
        }
        self.docs.insert(block.symbol_id.clone(), dt);
    }

    pub fn remove(&mut self, symbol_id: &str) {
        if let Some(old) = self.docs.remove(symbol_id) {
            self.total_doc_len = self.total_doc_len.saturating_sub(old.total_len);
            for term in old.unique_terms() {
                if let Some(set) = self.postings.get_mut(term) {
                    set.remove(symbol_id);
                    if set.is_empty() {
                        self.postings.remove(term);
                    }
                }
            }
        }
    }

    /// Search across base + delta respecting tombstones (§7.4).
    pub fn search_layered(
        base: &LexicalIndex,
        delta: &LexicalIndex,
        tombstones: &HashSet<String>,
        query_terms: &[String],
        limit: usize,
    ) -> Vec<LexicalHit> {
        if query_terms.is_empty() {
            return Vec::new();
        }

        let num_docs = (base.docs.len() + delta.docs.len()).saturating_sub(tombstones.len()).max(1) as f32;
        let avg_len = ((base.total_doc_len + delta.total_doc_len) as f32 / num_docs).max(1.0);
        let k1 = 1.2_f32;
        let b = 0.75_f32;

        // Field weights: symbol name > signature > doc/rationale > body (§8.1).
        const W_NAME: f32 = 4.0;
        const W_SIG: f32 = 2.5;
        const W_DOC: f32 = 1.8;
        const W_BODY: f32 = 1.0;

        // Collect candidate symbol_ids from postings.
        let mut candidate_ids: HashSet<&str> = HashSet::new();
        for term in query_terms {
            if let Some(set) = base.postings.get(term) {
                for id in set {
                    if !tombstones.contains(id) && !delta.docs.contains_key(id) {
                        candidate_ids.insert(id.as_str());
                    }
                }
            }
            if let Some(set) = delta.postings.get(term) {
                for id in set {
                    if !tombstones.contains(id) {
                        candidate_ids.insert(id.as_str());
                    }
                }
            }
        }

        let mut hits = Vec::with_capacity(candidate_ids.len());
        for id in candidate_ids {
            let doc = match delta.docs.get(id).or_else(|| base.docs.get(id)) {
                Some(d) => d,
                None => continue,
            };
            let mut total = 0.0_f32;
            let mut body_only = 0.0_f32;
            let norm = 1.0 - b + b * (doc.total_len as f32 / avg_len);

            for term in query_terms {
                let df_base = base.postings.get(term).map(|s| s.len()).unwrap_or(0);
                let df_delta = delta.postings.get(term).map(|s| s.len()).unwrap_or(0);
                let df = (df_base + df_delta).max(1) as f32;
                let idf = ((num_docs - df + 0.5) / (df + 0.5) + 1.0).ln().max(0.1);

                let tf_name = *doc.name_tf.get(term).unwrap_or(&0) as f32;
                let tf_sig = *doc.sig_tf.get(term).unwrap_or(&0) as f32;
                let tf_doc = *doc.doc_tf.get(term).unwrap_or(&0) as f32;
                let tf_body = *doc.body_tf.get(term).unwrap_or(&0) as f32;

                let weighted_tf =
                    W_NAME * tf_name + W_SIG * tf_sig + W_DOC * tf_doc + W_BODY * tf_body;
                if weighted_tf > 0.0 {
                    total += idf * (weighted_tf * (k1 + 1.0)) / (weighted_tf + k1 * norm);
                }
                if tf_body > 0.0 && tf_name == 0.0 {
                    body_only += idf * (tf_body * (k1 + 1.0)) / (tf_body + k1 * norm);
                }
            }

            if total > 0.0 {
                hits.push(LexicalHit {
                    symbol_id: id.to_string(),
                    total_score: total,
                    body_score: body_only,
                });
            }
        }

        hits.sort_by(|a, b| {
            b.total_score
                .partial_cmp(&a.total_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.symbol_id.cmp(&b.symbol_id))
        });
        hits.truncate(limit);
        hits
    }
}
