use cx_core::types::ExploreCodebaseInput;
use cx_index::lexical::tokenize;
use std::collections::{HashMap, HashSet};

/// Normalised query emitted by `QueryNormalizer` (§6.2).
#[derive(Debug, Clone)]
pub struct NormalizedQuery {
    pub raw_intent: String,
    pub terms: Vec<String>,
    pub exact_symbols: Vec<String>,
    /// Identifier-shaped words found in the intent itself; pinned only on a case-sensitive
    /// match against a code block name.
    pub intent_symbols: Vec<String>,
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
    // Task verbs that describe the request rather than the code; exact identifiers with these
    // names still match when passed via `keywords_or_symbols`.
    "add",
    "bug",
    "ensure",
    "explain",
    "implement",
    "inspect",
    "new",
    "refactor",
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

/// `snake_case`, `camelCase` or multi-hump `PascalCase` words, but not plain words, acronyms
/// (`HTTP`) or capitalised sentence starts (`Fix`).
fn is_identifier_shaped(word: &str) -> bool {
    let w = word.trim_matches('_');
    if w.len() < 4 || !w.chars().any(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    if w.contains('_') {
        return true;
    }
    let chars: Vec<char> = w.chars().collect();
    chars
        .windows(2)
        .skip(1)
        .any(|p| p[0].is_lowercase() && p[1].is_uppercase())
        || (chars[0].is_lowercase() && chars.iter().any(|c| c.is_uppercase()))
}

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

        let mut push_term = |t: String, keep_stop_word: bool| {
            if t.len() >= 2
                && (keep_stop_word || !self.stop_words.contains(t.as_str()))
                && seen.insert(t.clone())
            {
                terms.push(t);
            }
        };

        for tok in tokenize(&input.intent) {
            if let Some(exps) = self.abbrev.get(tok.as_str()) {
                for &e in *exps {
                    push_term(e.to_string(), false);
                }
            }
            push_term(tok, false);
        }

        let mut exact_symbols = Vec::new();
        for kw in &input.keywords_or_symbols {
            let trimmed = kw.trim();
            if !trimmed.is_empty() {
                exact_symbols.push(trimmed.to_string());
                for tok in tokenize(trimmed) {
                    push_term(tok, true);
                }
            }
        }

        // Identifier-shaped words in the intent (`jsonable_encoder`, `OAuth2PasswordBearer`,
        // `getCookie`) are exact symbol references even when not repeated in
        // `keywords_or_symbols`; pinning still requires an exact block-name match.
        let mut intent_symbols: Vec<String> = Vec::new();
        for word in input
            .intent
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|w| is_identifier_shaped(w))
        {
            if !exact_symbols.iter().any(|s| s == word) && !intent_symbols.iter().any(|s| s == word)
            {
                intent_symbols.push(word.to_string());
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
            intent_symbols,
            scope_hints,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(intent: &str, keywords: &[&str]) -> ExploreCodebaseInput {
        ExploreCodebaseInput {
            intent: intent.into(),
            keywords_or_symbols: keywords.iter().map(|s| s.to_string()).collect(),
            task_type: Default::default(),
            scope_hints: vec![],
            workspace_root: "/tmp".into(),
            token_budget: 6000,
        }
    }

    #[test]
    fn task_verbs_are_dropped_unless_given_as_keywords() {
        let q = QueryNormalizer::new().normalize(&input("Explain how to add a new parser", &[]));
        for verb in ["explain", "add", "new"] {
            assert!(!q.terms.contains(&verb.to_string()), "{:?}", q.terms);
        }
        assert!(q.terms.contains(&"parser".to_string()));

        let q = QueryNormalizer::new().normalize(&input("Explain add", &["add"]));
        assert!(q.terms.contains(&"add".to_string()), "{:?}", q.terms);
    }

    #[test]
    fn identifier_shaped_intent_words_become_intent_symbols() {
        let q = QueryNormalizer::new().normalize(&input(
            "Fix jsonable_encoder and getCookie in OAuth2PasswordBearer, not HTTP or Fix",
            &["getCookie"],
        ));
        assert_eq!(
            q.intent_symbols,
            vec!["jsonable_encoder", "OAuth2PasswordBearer"]
        );
        assert_eq!(q.exact_symbols, vec!["getCookie"]);
    }
}
