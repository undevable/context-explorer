use crate::parsers::{
    detect_tags, extract_calls, extract_doc_and_rationale, extract_signature, node_line_range,
    node_text, CodeParser, ParsedFile,
};
use cx_core::hash::block_hash;
use cx_core::symbol_id::{build_symbol_id, overload_disambiguator};
use cx_core::types::{Block, BlockKind};
use std::collections::HashMap;
use tree_sitter::{Node, Parser};

pub struct JavaParser;

impl CodeParser for JavaParser {
    fn name(&self) -> &'static str {
        "java"
    }

    fn supports_extension(&self, ext: &str) -> bool {
        ext == "java"
    }

    fn parse(&self, rel_path: &str, source: &str, file_hash: &str) -> ParsedFile {
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_java::LANGUAGE.into())
            .is_err()
        {
            return ParsedFile::default();
        }
        let Some(tree) = parser.parse(source, None) else {
            return ParsedFile::default();
        };

        let mut out = ParsedFile::default();
        let mut scope: Vec<String> = Vec::new();
        walk_java(
            tree.root_node(),
            rel_path,
            source,
            file_hash,
            &mut scope,
            &mut out,
        );
        out
    }
}

fn walk_java(
    node: Node<'_>,
    rel_path: &str,
    source: &str,
    file_hash: &str,
    scope: &mut Vec<String>,
    out: &mut ParsedFile,
) {
    match node.kind() {
        "import_declaration" => {
            let text = node_text(node, source)
                .trim_start_matches("import")
                .trim()
                .trim_end_matches(';')
                .trim()
                .to_string();
            if !text.is_empty() {
                out.imports.push(text);
            }
            return;
        }
        "class_declaration" | "interface_declaration" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source).to_string();
                let kind = if node.kind() == "interface_declaration" {
                    BlockKind::Interface
                } else {
                    BlockKind::Class
                };
                let text = node_text(node, source);
                let implements = extract_java_implements(text);
                let di_bindings = extract_java_di(text);
                push_java_block(
                    node,
                    rel_path,
                    source,
                    file_hash,
                    scope,
                    &name,
                    None,
                    kind,
                    implements,
                    di_bindings,
                    out,
                );

                if let Some(body) = node.child_by_field_name("body") {
                    scope.push(name);
                    // Count method names in this class body to detect overloads (§7.2).
                    let mut counts: HashMap<String, usize> = HashMap::new();
                    let mut c1 = body.walk();
                    for ch in body.children(&mut c1) {
                        if ch.kind() == "method_declaration" {
                            if let Some(mn) = ch.child_by_field_name("name") {
                                *counts.entry(node_text(mn, source).to_string()).or_insert(0) += 1;
                            }
                        }
                    }

                    let mut c2 = body.walk();
                    for ch in body.children(&mut c2) {
                        if ch.kind() == "method_declaration" {
                            if let Some(mn) = ch.child_by_field_name("name") {
                                let mname = node_text(mn, source).to_string();
                                let overloaded = counts.get(&mname).copied().unwrap_or(0) > 1;
                                let dis = if overloaded {
                                    let params = ch
                                        .child_by_field_name("parameters")
                                        .map(|p| normalize_java_params(node_text(p, source)))
                                        .unwrap_or_default();
                                    Some(overload_disambiguator(&params))
                                } else {
                                    None
                                };
                                let mtext = node_text(ch, source);
                                let di = extract_java_di(mtext);
                                push_java_block(
                                    ch,
                                    rel_path,
                                    source,
                                    file_hash,
                                    scope,
                                    &mname,
                                    dis.as_deref(),
                                    BlockKind::Method,
                                    Vec::new(),
                                    di,
                                    out,
                                );
                            }
                        } else {
                            walk_java(ch, rel_path, source, file_hash, scope, out);
                        }
                    }
                    scope.pop();
                }
            }
            return;
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk_java(child, rel_path, source, file_hash, scope, out);
    }
}

#[allow(clippy::too_many_arguments)]
fn push_java_block(
    node: Node<'_>,
    rel_path: &str,
    source: &str,
    file_hash: &str,
    scope: &[String],
    name: &str,
    disambiguator: Option<&str>,
    kind: BlockKind,
    implements: Vec<String>,
    di_bindings: Vec<String>,
    out: &mut ParsedFile,
) {
    let text = node_text(node, source);
    let (symbol_id, id_stability) = build_symbol_id(rel_path, scope, name, disambiguator);
    let bhash = block_hash(text);
    let signature = extract_signature(text);
    let doc = extract_doc_and_rationale(node, source);
    let calls = extract_calls(node, source);
    let tags = detect_tags(rel_path, name, text);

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
        implements,
        di_bindings,
    });
}

fn normalize_java_params(params: &str) -> String {
    let inner = params.trim().trim_matches(|c| c == '(' || c == ')');
    inner
        .split(',')
        .map(|p| {
            let tokens: Vec<&str> = p.split_whitespace().collect();
            if tokens.len() >= 2 {
                tokens[..tokens.len() - 1].join(" ")
            } else {
                p.trim().to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn extract_java_implements(class_text: &str) -> Vec<String> {
    let header = class_text.split('{').next().unwrap_or("");
    let mut out = Vec::new();
    if let Some((_, after)) = header.split_once("implements ") {
        for part in after.split(',') {
            let ident = part
                .trim()
                .split('<')
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if !ident.is_empty() {
                out.push(ident);
            }
        }
    }
    out
}

fn extract_java_di(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for ann in [
        "@Bean",
        "@Service",
        "@Component",
        "@Repository",
        "@Injectable",
    ] {
        if text.contains(ann) {
            out.push(ann.trim_start_matches('@').to_string());
        }
    }
    out
}
