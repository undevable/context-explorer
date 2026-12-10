use crate::parsers::{
    detect_tags, extract_calls, extract_doc_and_rationale, extract_signature, node_line_range,
    node_text, CodeParser, ParsedFile,
};
use cx_core::hash::block_hash;
use cx_core::symbol_id::build_symbol_id;
use cx_core::types::{Block, BlockKind};
use tree_sitter::{Node, Parser};

pub struct RustParser;

impl CodeParser for RustParser {
    fn name(&self) -> &'static str {
        "rust"
    }

    fn supports_extension(&self, ext: &str) -> bool {
        ext == "rs"
    }

    fn parse(&self, rel_path: &str, source: &str, file_hash: &str) -> ParsedFile {
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .is_err()
        {
            return ParsedFile::default();
        }
        let Some(tree) = parser.parse(source, None) else {
            return ParsedFile::default();
        };

        let mut out = ParsedFile::default();
        let mut scope: Vec<String> = Vec::new();
        walk_rust(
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

fn walk_rust(
    node: Node<'_>,
    rel_path: &str,
    source: &str,
    file_hash: &str,
    scope: &mut Vec<String>,
    out: &mut ParsedFile,
) {
    match node.kind() {
        "use_declaration" => {
            let text = node_text(node, source)
                .trim_start_matches("pub")
                .trim()
                .trim_start_matches("use")
                .trim()
                .trim_end_matches(';')
                .trim()
                .to_string();
            if !text.is_empty() {
                out.imports.push(text);
            }
            return;
        }
        "mod_item" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source).to_string();
                if let Some(body) = node.child_by_field_name("body") {
                    scope.push(name);
                    let mut cursor = body.walk();
                    for child in body.children(&mut cursor) {
                        walk_rust(child, rel_path, source, file_hash, scope, out);
                    }
                    scope.pop();
                } else {
                    out.imports.push(name);
                }
            }
            return;
        }
        "struct_item" | "enum_item" | "trait_item" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source).to_string();
                let kind = match node.kind() {
                    "trait_item" => BlockKind::Trait,
                    _ => BlockKind::Struct,
                };
                push_block(
                    node,
                    rel_path,
                    source,
                    file_hash,
                    scope,
                    &name,
                    kind,
                    Vec::new(),
                    out,
                );
            }
            return;
        }
        "impl_item" => {
            let type_text = node
                .child_by_field_name("type")
                .map(|n| clean_type_name(node_text(n, source)))
                .unwrap_or_else(|| "Impl".to_string());
            let trait_text = node
                .child_by_field_name("trait")
                .map(|n| clean_type_name(node_text(n, source)));

            // Per §7.2:
            // Rust trait impl: `Foo::<Display>::fmt`
            // Rust impl on concrete generic: `Foo::<String>::new`
            let mut pushed = 0usize;
            if let Some((base, generics)) = split_generic_type(&type_text) {
                scope.push(base);
                pushed += 1;
                if let Some(tr) = &trait_text {
                    scope.push(format!("<{tr}>"));
                    pushed += 1;
                } else if let Some(gen_args) = generics {
                    scope.push(format!("<{gen_args}>"));
                    pushed += 1;
                }
            } else {
                scope.push(type_text.clone());
                pushed += 1;
                if let Some(tr) = &trait_text {
                    scope.push(format!("<{tr}>"));
                    pushed += 1;
                }
            }

            let impl_targets = trait_text.into_iter().collect::<Vec<_>>();
            // Also record impl block itself for trait->impl graph resolution without colliding with `struct`/`enum`.
            if !impl_targets.is_empty() {
                push_block(
                    node,
                    rel_path,
                    source,
                    file_hash,
                    scope,
                    "impl",
                    BlockKind::Impl,
                    impl_targets,
                    out,
                );
            }

            if let Some(body) = node.child_by_field_name("body") {
                let mut cursor = body.walk();
                for child in body.children(&mut cursor) {
                    if child.kind() == "function_item" {
                        if let Some(fn_name) = child.child_by_field_name("name") {
                            let name = node_text(fn_name, source).to_string();
                            push_block(
                                child,
                                rel_path,
                                source,
                                file_hash,
                                scope,
                                &name,
                                BlockKind::Method,
                                Vec::new(),
                                out,
                            );
                        }
                    }
                }
            }

            for _ in 0..pushed {
                scope.pop();
            }
            return;
        }
        "function_item" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(name_node, source).to_string();
                let kind = if scope.is_empty() {
                    BlockKind::Function
                } else {
                    BlockKind::Method
                };
                push_block(
                    node,
                    rel_path,
                    source,
                    file_hash,
                    scope,
                    &name,
                    kind,
                    Vec::new(),
                    out,
                );
            }
            return;
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk_rust(child, rel_path, source, file_hash, scope, out);
    }
}

#[allow(clippy::too_many_arguments)]
fn push_block(
    node: Node<'_>,
    rel_path: &str,
    source: &str,
    file_hash: &str,
    scope: &[String],
    name: &str,
    kind: BlockKind,
    implements: Vec<String>,
    out: &mut ParsedFile,
) {
    let text = node_text(node, source);
    let (symbol_id, id_stability) = build_symbol_id(rel_path, scope, name, None);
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
        di_bindings: Vec::new(),
    });
}

fn clean_type_name(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join("")
}

fn split_generic_type(ty: &str) -> Option<(String, Option<String>)> {
    if let Some(idx) = ty.find('<') {
        let base = ty[..idx].to_string();
        let rest = ty[idx + 1..].trim_end_matches('>').to_string();
        let is_concrete = !rest.is_empty()
            && !rest
                .chars()
                .all(|c| c.is_ascii_uppercase() && rest.len() == 1);
        Some((base, if is_concrete { Some(rest) } else { None }))
    } else {
        None
    }
}
