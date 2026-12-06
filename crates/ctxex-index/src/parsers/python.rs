use crate::parsers::{
    detect_tags, extract_calls, extract_doc_and_rationale, extract_signature, node_line_range,
    node_text, CodeParser, ParsedFile,
};
use ctxex_core::hash::block_hash;
use ctxex_core::symbol_id::build_symbol_id;
use ctxex_core::types::{Block, BlockKind};
use tree_sitter::{Node, Parser};

pub struct PythonParser;

impl CodeParser for PythonParser {
    fn name(&self) -> &'static str {
        "python"
    }

    fn supports_extension(&self, ext: &str) -> bool {
        ext == "py"
    }

    fn parse(&self, rel_path: &str, source: &str, file_hash: &str) -> ParsedFile {
        let mut parser = Parser::new();
        if parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .is_err()
        {
            return ParsedFile::default();
        }
        let Some(tree) = parser.parse(source, None) else {
            return ParsedFile::default();
        };

        let mut out = ParsedFile::default();
        let mut scope: Vec<String> = Vec::new();
        walk_py(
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

fn walk_py(
    node: Node<'_>,
    rel_path: &str,
    source: &str,
    file_hash: &str,
    scope: &mut Vec<String>,
    out: &mut ParsedFile,
) {
    match node.kind() {
        "import_statement" | "import_from_statement" => {
            let text = node_text(node, source).trim().to_string();
            if !text.is_empty() {
                out.imports.push(text);
            }
            return;
        }
        "decorated_definition" => {
            let text = node_text(node, source);
            let is_route = text.contains(".get(")
                || text.contains(".post(")
                || text.contains(".put(")
                || text.contains(".delete(")
                || text.contains(".route(");
            if let Some(def) = node.child_by_field_name("definition") {
                handle_py_def(
                    node,
                    def,
                    rel_path,
                    source,
                    file_hash,
                    scope,
                    is_route,
                    out,
                );
            }
            return;
        }
        "class_definition" | "function_definition" => {
            handle_py_def(node, node, rel_path, source, file_hash, scope, false, out);
            return;
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk_py(child, rel_path, source, file_hash, scope, out);
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_py_def(
    outer: Node<'_>,
    def: Node<'_>,
    rel_path: &str,
    source: &str,
    file_hash: &str,
    scope: &mut Vec<String>,
    is_route: bool,
    out: &mut ParsedFile,
) {
    let Some(name_node) = def.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, source).to_string();
    let text = node_text(outer, source);

    let kind = if def.kind() == "class_definition" {
        BlockKind::Class
    } else if is_route {
        BlockKind::Route
    } else if scope.is_empty() {
        BlockKind::Function
    } else {
        BlockKind::Method
    };

    let implements = if def.kind() == "class_definition" {
        extract_py_bases(def, source)
    } else {
        Vec::new()
    };

    let mut di_bindings = Vec::new();
    if text.contains("Depends(") {
        di_bindings.push("Depends".to_string());
    }

    let (symbol_id, id_stability) = build_symbol_id(rel_path, scope, &name, None);
    let bhash = block_hash(text);
    let signature = extract_signature(text);
    let doc = extract_doc_and_rationale(outer, source);
    let calls = extract_calls(def, source);
    let tags = detect_tags(rel_path, &name, text);

    out.blocks.push(Block {
        symbol_id,
        id_stability,
        kind,
        name: name.clone(),
        scope_chain: scope.clone(),
        file_path: rel_path.to_string(),
        line_range: node_line_range(outer),
        byte_range: [outer.start_byte(), outer.end_byte()],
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

    if def.kind() == "class_definition" {
        if let Some(body) = def.child_by_field_name("body") {
            scope.push(name);
            let mut cursor = body.walk();
            for child in body.children(&mut cursor) {
                walk_py(child, rel_path, source, file_hash, scope, out);
            }
            scope.pop();
        }
    }
}

fn extract_py_bases(class_node: Node<'_>, source: &str) -> Vec<String> {
    let mut bases = Vec::new();
    if let Some(supers) = class_node.child_by_field_name("superclasses") {
        let raw = node_text(supers, source).trim_matches(|c| c == '(' || c == ')');
        for part in raw.split(',') {
            let ident = part
                .trim()
                .split('[')
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if !ident.is_empty() && ident != "object" && ident != "ABC" && ident != "Protocol" {
                bases.push(ident);
            }
        }
    }
    bases
}
