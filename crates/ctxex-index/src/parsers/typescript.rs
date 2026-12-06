use crate::parsers::{
    detect_tags, extract_calls, extract_doc_and_rationale, extract_signature, node_line_range,
    node_text, CodeParser, ParsedFile,
};
use ctxex_core::hash::block_hash;
use ctxex_core::symbol_id::{build_symbol_id, ordinal_disambiguator};
use ctxex_core::types::{Block, BlockKind};
use std::collections::HashMap;
use tree_sitter::{Language, Node, Parser};

pub struct TypeScriptParser;
pub struct JavaScriptParser;

impl CodeParser for TypeScriptParser {
    fn name(&self) -> &'static str {
        "typescript"
    }

    fn supports_extension(&self, ext: &str) -> bool {
        matches!(ext, "ts" | "tsx" | "mts" | "cts")
    }

    fn parse(&self, rel_path: &str, source: &str, file_hash: &str) -> ParsedFile {
        let lang: Language = if rel_path.ends_with(".tsx") {
            tree_sitter_typescript::LANGUAGE_TSX.into()
        } else {
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()
        };
        parse_ts_js(lang, rel_path, source, file_hash)
    }
}

impl CodeParser for JavaScriptParser {
    fn name(&self) -> &'static str {
        "javascript"
    }

    fn supports_extension(&self, ext: &str) -> bool {
        matches!(ext, "js" | "jsx" | "mjs" | "cjs")
    }

    fn parse(&self, rel_path: &str, source: &str, file_hash: &str) -> ParsedFile {
        parse_ts_js(
            tree_sitter_javascript::LANGUAGE.into(),
            rel_path,
            source,
            file_hash,
        )
    }
}

fn parse_ts_js(lang: Language, rel_path: &str, source: &str, file_hash: &str) -> ParsedFile {
    let mut parser = Parser::new();
    if parser.set_language(&lang).is_err() {
        return ParsedFile::default();
    }
    let Some(tree) = parser.parse(source, None) else {
        return ParsedFile::default();
    };

    let mut out = ParsedFile::default();
    let mut scope: Vec<String> = Vec::new();
    let mut pending_overloads: HashMap<(Vec<String>, String), Vec<String>> = HashMap::new();
    let mut closure_ord = 0usize;

    walk_ts(
        tree.root_node(),
        rel_path,
        source,
        file_hash,
        &mut scope,
        &mut pending_overloads,
        &mut closure_ord,
        &mut out,
    );
    out
}

#[allow(clippy::too_many_arguments)]
fn walk_ts(
    node: Node<'_>,
    rel_path: &str,
    source: &str,
    file_hash: &str,
    scope: &mut Vec<String>,
    pending_overloads: &mut HashMap<(Vec<String>, String), Vec<String>>,
    closure_ord: &mut usize,
    out: &mut ParsedFile,
) {
    match node.kind() {
        "import_statement" => {
            if let Some(src_node) = node.child_by_field_name("source") {
                let raw = node_text(src_node, source)
                    .trim_matches(|c| c == '\'' || c == '"')
                    .to_string();
                if !raw.is_empty() {
                    out.imports.push(raw);
                }
            }
            return;
        }
        "interface_declaration" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source).to_string();
                push_ts_block(
                    node,
                    rel_path,
                    source,
                    file_hash,
                    scope,
                    &name,
                    None,
                    BlockKind::Interface,
                    Vec::new(),
                    Vec::new(),
                    None,
                    out,
                );
            }
            return;
        }
        "class_declaration" | "abstract_class_declaration" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source).to_string();
                let text = node_text(node, source);
                let implements = extract_ts_implements(text);
                let di_bindings = extract_ts_di(node, source);
                push_ts_block(
                    node,
                    rel_path,
                    source,
                    file_hash,
                    scope,
                    &name,
                    None,
                    BlockKind::Class,
                    implements,
                    di_bindings,
                    None,
                    out,
                );
                scope.push(name);
                if let Some(body) = node.child_by_field_name("body") {
                    let mut cursor = body.walk();
                    for child in body.children(&mut cursor) {
                        walk_ts(
                            child,
                            rel_path,
                            source,
                            file_hash,
                            scope,
                            pending_overloads,
                            closure_ord,
                            out,
                        );
                    }
                }
                scope.pop();
            }
            return;
        }
        // TypeScript overload declarations: attach to the following implementation (§7.2).
        "function_signature" | "method_signature" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source).to_string();
                let sig = node_text(node, source).trim().to_string();
                pending_overloads
                    .entry((scope.clone(), name))
                    .or_default()
                    .push(sig);
            }
            return;
        }
        "function_declaration" | "method_definition" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source).to_string();
                let kind = if node.kind() == "method_definition" {
                    BlockKind::Method
                } else {
                    BlockKind::Function
                };
                let extra_sigs = pending_overloads.remove(&(scope.clone(), name.clone()));
                push_ts_block(
                    node,
                    rel_path,
                    source,
                    file_hash,
                    scope,
                    &name,
                    None,
                    kind,
                    Vec::new(),
                    Vec::new(),
                    extra_sigs,
                    out,
                );
            }
            return;
        }
        "variable_declarator" => {
            // Function bound to a name: `const handler = (...) => { ... }` (§7.2)
            if let (Some(name_node), Some(val_node)) = (
                node.child_by_field_name("name"),
                node.child_by_field_name("value"),
            ) {
                if matches!(val_node.kind(), "arrow_function" | "function_expression") {
                    let name = node_text(name_node, source).to_string();
                    push_ts_block(
                        node,
                        rel_path,
                        source,
                        file_hash,
                        scope,
                        &name,
                        None,
                        BlockKind::Function,
                        Vec::new(),
                        Vec::new(),
                        None,
                        out,
                    );
                    return;
                }
            }
        }
        "export_statement" => {
            // Default export anonymous function/arrow: `closure#ordN` (§7.2)
            let text = node_text(node, source);
            if text.starts_with("export default") {
                let mut cursor = node.walk();
                for child in node.children(&mut cursor) {
                    if matches!(child.kind(), "arrow_function" | "function_expression") {
                        *closure_ord += 1;
                        let dis = ordinal_disambiguator(*closure_ord);
                        push_ts_block(
                            node,
                            rel_path,
                            source,
                            file_hash,
                            scope,
                            "closure",
                            Some(&dis),
                            BlockKind::Function,
                            Vec::new(),
                            Vec::new(),
                            None,
                            out,
                        );
                        return;
                    }
                }
            }
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk_ts(
            child,
            rel_path,
            source,
            file_hash,
            scope,
            pending_overloads,
            closure_ord,
            out,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn push_ts_block(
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
    overload_sigs: Option<Vec<String>>,
    out: &mut ParsedFile,
) {
    let text = node_text(node, source);
    let (symbol_id, id_stability) = build_symbol_id(rel_path, scope, name, disambiguator);
    let bhash = block_hash(text);
    let mut signature = extract_signature(text);
    if let Some(sigs) = overload_sigs {
        if !sigs.is_empty() {
            signature = format!("{}\n{}", sigs.join("\n"), signature);
        }
    }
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

fn extract_ts_implements(class_text: &str) -> Vec<String> {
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

fn extract_ts_di(node: Node<'_>, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let text = node_text(node, source);
    if text.contains("@Injectable") || text.contains("@Controller") || text.contains("@Service") {
        out.push("Injectable".to_string());
    }
    if let Some(prev) = node.prev_sibling() {
        let pt = node_text(prev, source);
        if pt.contains("@Injectable") {
            out.push("Injectable".to_string());
        }
    }
    out
}
