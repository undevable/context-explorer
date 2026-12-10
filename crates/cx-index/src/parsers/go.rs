use crate::parsers::{
    detect_tags, extract_calls, extract_doc_and_rationale, extract_signature, node_line_range,
    node_text, CodeParser, ParsedFile,
};
use cx_core::hash::block_hash;
use cx_core::symbol_id::build_symbol_id;
use cx_core::types::{Block, BlockKind};
use tree_sitter::{Node, Parser};

pub struct GoParser;

impl CodeParser for GoParser {
    fn name(&self) -> &'static str {
        "go"
    }

    fn supports_extension(&self, ext: &str) -> bool {
        ext == "go"
    }

    fn parse(&self, rel_path: &str, source: &str, file_hash: &str) -> ParsedFile {
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_go::LANGUAGE.into())
            .is_err()
        {
            return ParsedFile::default();
        }
        let Some(tree) = parser.parse(source, None) else {
            return ParsedFile::default();
        };

        let mut out = ParsedFile::default();
        walk_go(tree.root_node(), rel_path, source, file_hash, &mut out);
        out
    }
}

fn walk_go(node: Node<'_>, rel_path: &str, source: &str, file_hash: &str, out: &mut ParsedFile) {
    match node.kind() {
        "import_spec" => {
            if let Some(path_node) = node.child_by_field_name("path") {
                let raw = node_text(path_node, source).trim_matches('"').to_string();
                if !raw.is_empty() {
                    out.imports.push(raw);
                }
            }
            return;
        }
        "function_declaration" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source).to_string();
                push_go_block(
                    node,
                    rel_path,
                    source,
                    file_hash,
                    &[],
                    &name,
                    BlockKind::Function,
                    out,
                );
            }
            return;
        }
        "method_declaration" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source).to_string();
                let receiver_scope = node
                    .child_by_field_name("receiver")
                    .map(|r| extract_go_receiver_type(node_text(r, source)))
                    .filter(|s| !s.is_empty())
                    .map(|s| vec![s])
                    .unwrap_or_default();
                push_go_block(
                    node,
                    rel_path,
                    source,
                    file_hash,
                    &receiver_scope,
                    &name,
                    BlockKind::Method,
                    out,
                );
            }
            return;
        }
        "type_spec" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source).to_string();
                let kind = node
                    .child_by_field_name("type")
                    .map(|t| match t.kind() {
                        "interface_type" => BlockKind::Interface,
                        _ => BlockKind::Struct,
                    })
                    .unwrap_or(BlockKind::Struct);
                push_go_block(node, rel_path, source, file_hash, &[], &name, kind, out);
            }
            return;
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk_go(child, rel_path, source, file_hash, out);
    }
}

#[allow(clippy::too_many_arguments)]
fn push_go_block(
    node: Node<'_>,
    rel_path: &str,
    source: &str,
    file_hash: &str,
    scope: &[String],
    name: &str,
    kind: BlockKind,
    out: &mut ParsedFile,
) {
    let text = node_text(node, source);
    let (symbol_id, id_stability) = build_symbol_id(rel_path, scope, name, None);
    let bhash = block_hash(text);
    let signature = extract_signature(text);
    let doc = extract_doc_and_rationale(node, source);
    let calls = extract_calls(node, source);
    let tags = detect_tags(rel_path, name, text);
    let mut di_bindings = Vec::new();
    if text.contains("fx.Provide") || text.contains("wire.Build") {
        di_bindings.push("fx.Provide".to_string());
    }

    out.blocks.push(Block {
        symbol_id,
        id_stability,
        kind,
        name: name.to_string(),
        scope_chain: scope.to_vec(),
        file_path: rel_path.to_string(),
        line_range: node_line_range(node),
        byte_range: [node.start_byte(), node.end_byte()],
        file_hash: file_hash.to_string(),
        block_hash: bhash,
        signature,
        doc,
        body: text.to_string(),
        tags,
        calls,
        implements: Vec::new(),
        di_bindings,
    });
}

fn extract_go_receiver_type(receiver: &str) -> String {
    let inner = receiver.trim().trim_matches(|c| c == '(' || c == ')');
    inner
        .split_whitespace()
        .last()
        .unwrap_or("")
        .trim_start_matches('*')
        .split('[')
        .next()
        .unwrap_or("")
        .to_string()
}
