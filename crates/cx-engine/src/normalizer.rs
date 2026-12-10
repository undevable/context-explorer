use cx_core::types::ExploreCodebaseInput;
use cx_index::lexical::tokenize;
use std::collections::{HashMap, HashSet};

/// Normalised query emitted by `QueryNormalizer` (§6.2).
#[derive(Debug, Clone)]
pub struct NormalizedQuery {
    pub raw_intent: String,
    pub terms: Vec<String>,
    pub exact_symbols: Vec<String>,
    pub scope_hints: Vec<String>,
}

const STOP_WORDS: &[&str] = &[
    "a",
    "an",
    "and",
    "are",
    "as",
    "at",
    "be",
    "by",
    "can",
    "do",
    "does",
    "for",
    "from",
    "how",
    "in",
    "into",
    "is",
    "it",
    "its",
    "need",
    "of",
    "on",
    "or",
    "should",
    "that",
    "the",
    "their",
    "this",
    "to",
    "understand",
    "change",
    "fix",
    "we",
    "what",
    "when",
    "where",
    "which",
    "why",
    "with",
    "want",
    "please",
    "code",
    "file",
    "files",
];

/// Bidirectional abbreviation expansion dictionary (§6.2).
const ABBREVIATIONS: &[(&str, &[&str])] = &[
    ("auth", &["authentication", "authorize", "authorization"]),
    ("authentication", &["auth"]),
    ("cfg", &["config", "configuration"]),
    ("config", &["cfg", "configuration"]),
    ("db", &["database", "sql", "repo", "repository"]),
    ("database", &["db"]),
    ("err", &["error", "errors"]),
    ("error", &["err"]),
    ("req", &["request"]),
    ("request", &["req"]),
    ("res", &["response", "result"]),
    ("resp", &["response"]),
    ("response", &["res", "resp"]),
    ("msg", &["message"]),
    ("message", &["msg"]),
    ("ctx", &["context"]),
    ("context", &["ctx"]),
    ("svc", &["service"]),
    ("service", &["svc"]),
    ("repo", &["repository"]),
    ("repository", &["repo"]),
    ("impl", &["implementation"]),
    ("jwt", &["token", "claims"]),
    ("di", &["inject", "injectable", "provider", "dependency"]),
];

pub struct QueryNormalizer {
    stop_words: HashSet<&'static str>,
    abbrev: HashMap<&'static str, &'static [&'static str]>,
}

impl Default for QueryNormalizer {
    fn default() -> Self {
        Self::new()
    }
}

impl QueryNormalizer {
    pub fn new() -> Self {
        let stop_words = STOP_WORDS.iter().copied().collect();
        let abbrev = ABBREVIATIONS.iter().copied().collect();
        Self { stop_words, abbrev }
    }

    pub fn normalize(&self, input: &ExploreCodebaseInput) -> NormalizedQuery {
        let mut seen = HashSet::new();
        let mut terms = Vec::new();

        let mut push_term = |t: String| {
            if t.len() >= 2 && !self.stop_words.contains(t.as_str()) && seen.insert(t.clone()) {
                terms.push(t);
            }
        };

        for tok in tokenize(&input.intent) {
            if let Some(exps) = self.abbrev.get(tok.as_str()) {
                for &e in *exps {
                    push_term(e.to_string());
                }
            }
            push_term(tok);
        }

        let mut exact_symbols = Vec::new();
        for kw in &input.keywords_or_symbols {
            let trimmed = kw.trim();
            if !trimmed.is_empty() {
                exact_symbols.push(trimmed.to_string());
                for tok in tokenize(trimmed) {
                    push_term(tok);
                }
            }
        }

        let scope_hints = input
            .scope_hints
            .iter()
            .map(|s| {
                s.trim()
                    .replace('\\', "/")
                    .trim_start_matches("./")
                    .to_string()
            })
            .filter(|s| !s.is_empty())
            .collect();

        NormalizedQuery {
            raw_intent: input.intent.clone(),
            terms,
            exact_symbols,
            scope_hints,
        }
    }
}
