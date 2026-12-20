pub mod go;
pub mod java;
pub mod python;
pub mod rust;
pub mod typescript;

use cx_core::types::{Block, BlockTag};
use std::collections::BTreeSet;
use std::path::Path;
use tree_sitter::Node;

/// Result of parsing a single source or non-code file.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ParsedFile {
    pub blocks: Vec<Block>,
    pub imports: Vec<String>,
}

/// Extensible parser plug-in interface (§11.5).
pub trait CodeParser: Send + Sync {
    fn name(&self) -> &'static str;
    fn supports_extension(&self, ext: &str) -> bool;
    fn parse(&self, rel_path: &str, source: &str, file_hash: &str) -> ParsedFile;
}

/// Registry of language parsers; new languages plug in here without changing other components.
pub struct ParserRegistry {
    parsers: Vec<Box<dyn CodeParser>>,
}

impl Default for ParserRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ParserRegistry {
    pub fn new() -> Self {
        Self {
            parsers: vec![
                Box::new(rust::RustParser),
                Box::new(typescript::TypeScriptParser),
                Box::new(typescript::JavaScriptParser),
                Box::new(python::PythonParser),
                Box::new(go::GoParser),
                Box::new(java::JavaParser),
            ],
        }
    }

    pub fn register(&mut self, parser: Box<dyn CodeParser>) {
        self.parsers.push(parser);
    }

    pub fn parser_for(&self, rel_path: &str) -> Option<&dyn CodeParser> {
        let ext = Path::new(rel_path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())?;
        self.parsers
            .iter()
            .find(|p| p.supports_extension(&ext))
            .map(|p| p.as_ref())
    }
}

/// Extract text slice for a tree-sitter node safely.
pub fn node_text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    source.get(node.byte_range()).unwrap_or("")
}

/// 1-based inclusive line range for a node.
pub fn node_line_range(node: Node<'_>) -> [usize; 2] {
    let start = node.start_position().row + 1;
    let end = node.end_position().row + 1;
    [start, end.max(start)]
}

/// Extract the declaration signature (lines up to the opening `{` or `:` body).
pub fn extract_signature(text: &str) -> String {
    let mut sig = String::new();
    for line in text.lines() {
        let trimmed = line.trim_end();
        if let Some(idx) = trimmed.find('{') {
            let prefix = trimmed[..idx].trim_end();
            if !prefix.is_empty() {
                if !sig.is_empty() {
                    sig.push('\n');
                }
                sig.push_str(prefix);
            }
            break;
        }
        if !sig.is_empty() {
            sig.push('\n');
        }
        sig.push_str(trimmed);
        if trimmed.ends_with(':') || trimmed.ends_with(';') || sig.lines().count() >= 4 {
            break;
        }
    }
    sig.trim().to_string()
}

/// Extract preceding doc comments and any rationale comments (`WHY:`, `NOTE:`, `INVARIANT:`, `HACK:`)
/// inside the block (§7.1).
pub fn extract_doc_and_rationale(node: Node<'_>, source: &str) -> String {
    let mut parts = Vec::new();

    // Collect contiguous comment siblings directly preceding this node.
    let mut prev = node.prev_sibling();
    let mut leading = Vec::new();
    while let Some(sib) = prev {
        let k = sib.kind();
        if k.contains("comment") || k == "attribute_item" || k == "decorator" {
            if k.contains("comment") {
                leading.push(node_text(sib, source).trim().to_string());
            }
            prev = sib.prev_sibling();
        } else {
            break;
        }
    }
    leading.reverse();
    parts.extend(leading);

    // Collect rationale comments inside the node text.
    let body = node_text(node, source);
    for line in body.lines() {
        let trimmed = line.trim();
        if (trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with('*'))
            && (trimmed.contains("WHY:")
                || trimmed.contains("NOTE:")
                || trimmed.contains("INVARIANT:")
                || trimmed.contains("HACK:"))
        {
            parts.push(trimmed.to_string());
        }
    }

    parts.join("\n")
}

/// Extract simple identifier call targets inside a node by walking call expressions.
pub fn extract_calls(node: Node<'_>, source: &str) -> Vec<String> {
    let mut calls = BTreeSet::new();
    let mut stack = vec![node];
    while let Some(cur) = stack.pop() {
        let kind = cur.kind();
        if kind == "call_expression"
            || kind == "call"
            || kind == "method_invocation"
            || kind == "invocation_expression"
        {
            if let Some(func) = cur
                .child_by_field_name("function")
                .or_else(|| cur.child_by_field_name("name"))
                .or_else(|| cur.child(0))
            {
                let raw = node_text(func, source).trim();
                let ident = raw
                    .rsplit(|c: char| c == '.' || c == ':' || c == '?' || c.is_whitespace())
                    .next()
                    .unwrap_or("")
                    .trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
                if !ident.is_empty() && ident.len() <= 64 {
                    calls.insert(ident.to_string());
                }
            }
        }
        let mut cursor = cur.walk();
        for child in cur.children(&mut cursor) {
            stack.push(child);
        }
    }
    calls.into_iter().collect()
}

/// Detect standard tags (`test`, `generated`) from path/name/source.
pub fn detect_tags(rel_path: &str, name: &str, text: &str) -> BTreeSet<BlockTag> {
    let mut tags = BTreeSet::new();
    let lower_path = rel_path.to_ascii_lowercase();
    if lower_path.contains("/test/")
        || lower_path.contains("/tests/")
        || lower_path.contains("__tests__")
        || lower_path.ends_with("_test.go")
        || lower_path.ends_with("_test.rs")
        || lower_path.ends_with(".test.ts")
        || lower_path.ends_with(".spec.ts")
        || lower_path.ends_with(".test.js")
        || lower_path.contains("test_")
        || name.starts_with("test_")
        || name.starts_with("Test")
        || text.contains("#[test]")
        || text.contains("@Test")
    {
        tags.insert(BlockTag::Test);
    }
    if text.contains("@generated") || text.contains("DO NOT EDIT") {
        tags.insert(BlockTag::Generated);
    }
    tags
}
