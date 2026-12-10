use crate::parsers::ParsedFile;
use cx_core::hash::block_hash;
use cx_core::symbol_id::{jsonpath_symbol_id, markdown_symbol_id, sql_symbol_id, window_symbol_id};
use cx_core::types::{Block, BlockKind, IdStability};
use regex::Regex;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::OnceLock;

/// Extensible non-code chunker plug-in (§7.1, §11.5).
pub trait NonCodeChunker: Send + Sync {
    fn name(&self) -> &'static str;
    fn supports(&self, rel_path: &str) -> bool;
    fn chunk(&self, rel_path: &str, source: &str, file_hash: &str) -> ParsedFile;
}

pub struct ChunkerRegistry {
    chunkers: Vec<Box<dyn NonCodeChunker>>,
}

impl Default for ChunkerRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ChunkerRegistry {
    pub fn new() -> Self {
        Self {
            chunkers: vec![
                Box::new(MarkdownChunker),
                Box::new(YamlJsonTomlChunker),
                Box::new(SqlChunker),
                Box::new(DockerfileChunker),
                Box::new(FallbackWindowChunker),
            ],
        }
    }

    pub fn register(&mut self, chunker: Box<dyn NonCodeChunker>) {
        // Insert before the catch-all fallback.
        let pos = self.chunkers.len().saturating_sub(1);
        self.chunkers.insert(pos, chunker);
    }

    pub fn chunk(&self, rel_path: &str, source: &str, file_hash: &str) -> ParsedFile {
        for c in &self.chunkers {
            if c.supports(rel_path) {
                let res = c.chunk(rel_path, source, file_hash);
                if !res.blocks.is_empty() {
                    return res;
                }
            }
        }
        FallbackWindowChunker.chunk(rel_path, source, file_hash)
    }
}

fn line_offsets(source: &str) -> Vec<usize> {
    let mut offsets = vec![0usize];
    for (i, b) in source.bytes().enumerate() {
        if b == b'\n' {
            offsets.push(i + 1);
        }
    }
    offsets
}

fn slice_lines<'a>(
    source: &'a str,
    offsets: &[usize],
    start_1: usize,
    end_1: usize,
) -> (&'a str, [usize; 2]) {
    let s_idx = start_1
        .saturating_sub(1)
        .min(offsets.len().saturating_sub(1));
    let start_byte = offsets[s_idx];
    let end_byte = if end_1 < offsets.len() {
        offsets[end_1]
    } else {
        source.len()
    };
    let text = source.get(start_byte..end_byte).unwrap_or("");
    (text, [start_byte, end_byte])
}

/// Markdown chunker by heading hierarchy (§7.1, §7.2: `docs/auth.md::#authentication/refresh-tokens`).
pub struct MarkdownChunker;

impl NonCodeChunker for MarkdownChunker {
    fn name(&self) -> &'static str {
        "markdown"
    }

    fn supports(&self, rel_path: &str) -> bool {
        let lower = rel_path.to_ascii_lowercase();
        lower.ends_with(".md") || lower.ends_with(".mdx") || lower.ends_with(".markdown")
    }

    fn chunk(&self, rel_path: &str, source: &str, file_hash: &str) -> ParsedFile {
        let lines: Vec<&str> = source.lines().collect();
        let offsets = line_offsets(source);
        let mut stack: Vec<(usize, String)> = Vec::new();
        let mut sections: Vec<(Vec<String>, usize, usize)> = Vec::new();

        let mut in_fence = false;
        let mut cur_start: Option<usize> = None;
        let mut cur_headings: Vec<String> = Vec::new();

        for (idx, line) in lines.iter().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                in_fence = !in_fence;
                continue;
            }
            if !in_fence && trimmed.starts_with('#') {
                let level = trimmed.chars().take_while(|c| *c == '#').count();
                let title = trimmed[level..].trim().trim_end_matches('#').trim();
                if level <= 6 && !title.is_empty() {
                    if let Some(start) = cur_start {
                        sections.push((cur_headings.clone(), start, idx));
                    }
                    while let Some((top_lvl, _)) = stack.last() {
                        if *top_lvl >= level {
                            stack.pop();
                        } else {
                            break;
                        }
                    }
                    stack.push((level, title.to_string()));
                    cur_headings = stack.iter().map(|(_, t)| t.clone()).collect();
                    cur_start = Some(idx + 1);
                }
            }
        }
        if let Some(start) = cur_start {
            sections.push((cur_headings, start, lines.len()));
        }

        let mut out = ParsedFile::default();
        let mut seen: HashMap<String, usize> = HashMap::new();
        for (headings, start, end) in sections {
            if start > end || end == 0 {
                continue;
            }
            let (text, byte_range) = slice_lines(source, &offsets, start, end);
            if text.trim().is_empty() {
                continue;
            }
            let (mut symbol_id, mut stab) = markdown_symbol_id(rel_path, &headings);
            let count = seen.entry(symbol_id.clone()).or_insert(0);
            *count += 1;
            if *count > 1 {
                symbol_id = format!("{symbol_id}#ord{}", *count);
                stab = IdStability::Positional;
            }
            let name = headings.last().cloned().unwrap_or_else(|| "section".into());
            let sig = text.lines().next().unwrap_or("").trim().to_string();
            out.blocks.push(Block {
                symbol_id,
                id_stability: stab,
                kind: BlockKind::DocBlock,
                name,
                scope_chain: headings,
                file_path: rel_path.to_string(),
                line_range: [start, end],
                byte_range,
                file_hash: file_hash.to_string(),
                block_hash: block_hash(text),
                signature: sig,
                doc: String::new(),
                body: text.to_string(),
                tags: BTreeSet::new(),
                calls: Vec::new(),
                implements: Vec::new(),
                di_bindings: Vec::new(),
            });
        }
        out
    }
}

/// YAML / JSON / TOML chunker by top-level (and TOML table) key (§7.1, §7.2: `config/app.yaml::$.database.pool`).
pub struct YamlJsonTomlChunker;

impl NonCodeChunker for YamlJsonTomlChunker {
    fn name(&self) -> &'static str {
        "config"
    }

    fn supports(&self, rel_path: &str) -> bool {
        let lower = rel_path.to_ascii_lowercase();
        lower.ends_with(".yaml")
            || lower.ends_with(".yml")
            || lower.ends_with(".json")
            || lower.ends_with(".toml")
    }

    fn chunk(&self, rel_path: &str, source: &str, file_hash: &str) -> ParsedFile {
        let lower = rel_path.to_ascii_lowercase();
        let lines: Vec<&str> = source.lines().collect();
        let offsets = line_offsets(source);
        let mut sections: Vec<(Vec<String>, usize, usize)> = Vec::new();

        if lower.ends_with(".toml") {
            let mut cur_path: Vec<String> = Vec::new();
            let mut cur_start = 1usize;
            for (idx, line) in lines.iter().enumerate() {
                let t = line.trim();
                if t.starts_with('[') && t.ends_with(']') {
                    if idx + 1 > cur_start && !cur_path.is_empty() {
                        sections.push((cur_path.clone(), cur_start, idx));
                    }
                    let table = t.trim_matches(|c| c == '[' || c == ']').trim();
                    cur_path = table.split('.').map(|s| s.trim().to_string()).collect();
                    cur_start = idx + 1;
                }
            }
            if !cur_path.is_empty() && cur_start <= lines.len() {
                sections.push((cur_path, cur_start, lines.len()));
            }
        } else if lower.ends_with(".yaml") || lower.ends_with(".yml") {
            let mut cur_key: Option<String> = None;
            let mut cur_start = 1usize;
            for (idx, line) in lines.iter().enumerate() {
                if !line.starts_with(' ')
                    && !line.starts_with('\t')
                    && !line.trim().is_empty()
                    && !line.trim_start().starts_with('#')
                {
                    if let Some((k, _)) = line.split_once(':') {
                        let key = k.trim().trim_matches('"').trim_matches('\'').to_string();
                        if !key.is_empty() {
                            if let Some(prev) = cur_key.take() {
                                sections.push((vec![prev], cur_start, idx));
                            }
                            cur_key = Some(key);
                            cur_start = idx + 1;
                        }
                    }
                }
            }
            if let Some(prev) = cur_key {
                sections.push((vec![prev], cur_start, lines.len()));
            }
        } else {
            // JSON top-level object keys by line scan.
            let mut cur_key: Option<String> = None;
            let mut cur_start = 1usize;
            let mut depth = 0i32;
            for (idx, line) in lines.iter().enumerate() {
                let trimmed = line.trim();
                if depth == 1 && trimmed.starts_with('"') {
                    if let Some((k_raw, rest)) = trimmed[1..].split_once('"') {
                        if rest.trim_start().starts_with(':') {
                            if let Some(prev) = cur_key.take() {
                                sections.push((vec![prev], cur_start, idx));
                            }
                            cur_key = Some(k_raw.to_string());
                            cur_start = idx + 1;
                        }
                    }
                }
                for ch in trimmed.chars() {
                    match ch {
                        '{' => depth += 1,
                        '}' => depth -= 1,
                        _ => {}
                    }
                }
            }
            if let Some(prev) = cur_key {
                sections.push((vec![prev], cur_start, lines.len()));
            }
        }

        let mut out = ParsedFile::default();
        let mut seen_ids: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for (path, start, end) in sections {
            if start > end || end == 0 {
                continue;
            }
            let (text, byte_range) = slice_lines(source, &offsets, start, end);
            if text.trim().is_empty() {
                continue;
            }
            let (base_id, stab) = jsonpath_symbol_id(rel_path, &path);
            let count = seen_ids.entry(base_id.clone()).or_insert(0);
            *count += 1;
            let symbol_id = if *count == 1 {
                base_id
            } else {
                format!("{base_id}#ord{count}")
            };
            let name = path.last().cloned().unwrap_or_else(|| "$".into());
            let sig = text.lines().next().unwrap_or("").trim().to_string();
            out.blocks.push(Block {
                symbol_id,
                id_stability: stab,
                kind: BlockKind::ConfigBlock,
                name,
                scope_chain: path,
                file_path: rel_path.to_string(),
                line_range: [start, end],
                byte_range,
                file_hash: file_hash.to_string(),
                block_hash: block_hash(text),
                signature: sig,
                doc: String::new(),
                body: text.to_string(),
                tags: BTreeSet::new(),
                calls: Vec::new(),
                implements: Vec::new(),
                di_bindings: Vec::new(),
            });
        }
        out
    }
}

/// SQL chunker by statement (§7.1, §7.2: `migrations/003.sql::create_table:users`).
pub struct SqlChunker;

fn sql_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)^\s*(CREATE|ALTER|DROP)\s+(?:OR\s+REPLACE\s+)?(?:UNIQUE\s+)?(TABLE|INDEX|VIEW|FUNCTION|TRIGGER|TYPE|SCHEMA)\s+(?:IF\s+(?:NOT\s+)?EXISTS\s+)?[`"']?([a-zA-Z0-9_\.]+)[`"']?"#,
        )
        .unwrap()
    })
}

impl NonCodeChunker for SqlChunker {
    fn name(&self) -> &'static str {
        "sql"
    }

    fn supports(&self, rel_path: &str) -> bool {
        rel_path.to_ascii_lowercase().ends_with(".sql")
    }

    fn chunk(&self, rel_path: &str, source: &str, file_hash: &str) -> ParsedFile {
        let lines: Vec<&str> = source.lines().collect();
        let offsets = line_offsets(source);
        let mut out = ParsedFile::default();
        let mut seen_ids: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let mut cur_start = 1usize;
        let mut ord = 0usize;

        for (idx, line) in lines.iter().enumerate() {
            if line.trim_end().ends_with(';') || idx + 1 == lines.len() {
                let end = idx + 1;
                let (text, byte_range) = slice_lines(source, &offsets, cur_start, end);
                if !text.trim().is_empty() {
                    ord += 1;
                    let (base_id, stab, name) = if let Some(caps) = sql_header_re().captures(text) {
                        let kind = format!(
                            "{}_{}",
                            caps[1].to_ascii_lowercase(),
                            caps[2].to_ascii_lowercase()
                        );
                        let obj = caps[3].to_string();
                        let (id, s) = sql_symbol_id(rel_path, &kind, &obj, None);
                        (id, s, format!("{kind}:{obj}"))
                    } else {
                        let (id, s) = sql_symbol_id(rel_path, "stmt", "sql", Some(ord));
                        (id, s, format!("stmt#ord{ord}"))
                    };
                    let count = seen_ids.entry(base_id.clone()).or_insert(0);
                    *count += 1;
                    let symbol_id = if *count == 1 {
                        base_id
                    } else {
                        format!("{base_id}#ord{count}")
                    };
                    let sig = text.lines().next().unwrap_or("").trim().to_string();
                    out.blocks.push(Block {
                        symbol_id,
                        id_stability: stab,
                        kind: BlockKind::ConfigBlock,
                        name,
                        scope_chain: Vec::new(),
                        file_path: rel_path.to_string(),
                        line_range: [cur_start, end],
                        byte_range,
                        file_hash: file_hash.to_string(),
                        block_hash: block_hash(text),
                        signature: sig,
                        doc: String::new(),
                        body: text.to_string(),
                        tags: BTreeSet::new(),
                        calls: Vec::new(),
                        implements: Vec::new(),
                        di_bindings: Vec::new(),
                    });
                }
                cur_start = end + 1;
            }
        }
        out
    }
}

/// Dockerfile chunker by `FROM` stage (§7.1).
pub struct DockerfileChunker;

impl NonCodeChunker for DockerfileChunker {
    fn name(&self) -> &'static str {
        "dockerfile"
    }

    fn supports(&self, rel_path: &str) -> bool {
        let name = Path::new(rel_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        name == "dockerfile" || name.starts_with("dockerfile.") || name.ends_with(".dockerfile")
    }

    fn chunk(&self, rel_path: &str, source: &str, file_hash: &str) -> ParsedFile {
        let lines: Vec<&str> = source.lines().collect();
        let offsets = line_offsets(source);
        let mut stages: Vec<(String, IdStability, usize, usize)> = Vec::new();

        let mut cur_name: Option<(String, IdStability)> = None;
        let mut cur_start = 1usize;
        let mut stage_ord = 0usize;

        for (idx, line) in lines.iter().enumerate() {
            let trimmed = line.trim();
            if trimmed.to_ascii_uppercase().starts_with("FROM ") {
                if let Some((n, st)) = cur_name.take() {
                    stages.push((n, st, cur_start, idx));
                }
                stage_ord += 1;
                let parts: Vec<&str> = trimmed.split_whitespace().collect();
                let alias = parts
                    .windows(2)
                    .find(|w| w[0].eq_ignore_ascii_case("AS"))
                    .map(|w| w[1].to_string());
                cur_name = match alias {
                    Some(a) => Some((format!("stage:{a}"), IdStability::Stable)),
                    None => Some((format!("stage#ord{stage_ord}"), IdStability::Positional)),
                };
                cur_start = idx + 1;
            }
        }
        if let Some((n, st)) = cur_name {
            stages.push((n, st, cur_start, lines.len()));
        }

        let mut out = ParsedFile::default();
        for (name, stab, start, end) in stages {
            if start > end || end == 0 {
                continue;
            }
            let (text, byte_range) = slice_lines(source, &offsets, start, end);
            let sig = text.lines().next().unwrap_or("").trim().to_string();
            out.blocks.push(Block {
                symbol_id: format!("{rel_path}::{name}"),
                id_stability: stab,
                kind: BlockKind::ConfigBlock,
                name,
                scope_chain: Vec::new(),
                file_path: rel_path.to_string(),
                line_range: [start, end],
                byte_range,
                file_hash: file_hash.to_string(),
                block_hash: block_hash(text),
                signature: sig,
                doc: String::new(),
                body: text.to_string(),
                tags: BTreeSet::new(),
                calls: Vec::new(),
                implements: Vec::new(),
                di_bindings: Vec::new(),
            });
        }
        out
    }
}

/// Fixed overlapping line windows for unstructured files (§7.1, §7.2: `scripts/deploy.sh::lines#ord3`).
pub struct FallbackWindowChunker;

impl NonCodeChunker for FallbackWindowChunker {
    fn name(&self) -> &'static str {
        "window"
    }

    fn supports(&self, _rel_path: &str) -> bool {
        true
    }

    fn chunk(&self, rel_path: &str, source: &str, file_hash: &str) -> ParsedFile {
        let lines: Vec<&str> = source.lines().collect();
        if lines.is_empty() {
            return ParsedFile::default();
        }
        let offsets = line_offsets(source);
        const WINDOW_LINES: usize = 60;
        const OVERLAP_LINES: usize = 10;
        let step = WINDOW_LINES - OVERLAP_LINES;

        let mut out = ParsedFile::default();
        let mut start = 1usize;
        let mut ord = 0usize;
        while start <= lines.len() {
            let end = (start + WINDOW_LINES - 1).min(lines.len());
            ord += 1;
            let (text, byte_range) = slice_lines(source, &offsets, start, end);
            let (symbol_id, stab) = window_symbol_id(rel_path, ord);
            let sig = text.lines().next().unwrap_or("").trim().to_string();
            out.blocks.push(Block {
                symbol_id,
                id_stability: stab,
                kind: BlockKind::DocBlock,
                name: format!("lines#ord{ord}"),
                scope_chain: Vec::new(),
                file_path: rel_path.to_string(),
                line_range: [start, end],
                byte_range,
                file_hash: file_hash.to_string(),
                block_hash: block_hash(text),
                signature: sig,
                doc: String::new(),
                body: text.to_string(),
                tags: BTreeSet::new(),
                calls: Vec::new(),
                implements: Vec::new(),
                di_bindings: Vec::new(),
            });
            if end == lines.len() {
                break;
            }
            start += step;
        }
        out
    }
}
