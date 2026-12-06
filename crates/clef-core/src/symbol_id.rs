use crate::hash::short_sig_hash;
use crate::types::IdStability;

/// Parsed representation of a `symbol_id` (§7.2).
///
/// Grammar:
/// `symbol_id := relative_path "::" scope_chain "::" symbol_name [ disambiguator ]`
/// `disambiguator := "#" sig_hash | "#ord" N`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSymbolId {
    pub file_path: String,
    pub scope_chain: Vec<String>,
    pub name: String,
    pub disambiguator: Option<String>,
}

/// Build a canonical symbol ID and its stability flag (§7.2).
pub fn build_symbol_id(
    relative_path: &str,
    scope_chain: &[String],
    symbol_name: &str,
    disambiguator: Option<&str>,
) -> (String, IdStability) {
    let mut parts = Vec::with_capacity(scope_chain.len() + 2);
    parts.push(relative_path.to_string());
    for scope in scope_chain {
        if !scope.is_empty() {
            parts.push(scope.clone());
        }
    }
    let mut tail = symbol_name.to_string();
    let stability = if let Some(d) = disambiguator {
        if d.starts_with('#') {
            tail.push_str(d);
        } else {
            tail.push('#');
            tail.push_str(d);
        }
        IdStability::Positional
    } else {
        IdStability::Stable
    };
    parts.push(tail);
    (parts.join("::"), stability)
}

/// Build an overload disambiguator `#<6-hex-sig-hash>`.
pub fn overload_disambiguator(normalized_params: &str) -> String {
    format!("#{}", short_sig_hash(normalized_params))
}

/// Build an ordinal disambiguator `#ord<N>`.
pub fn ordinal_disambiguator(ord: usize) -> String {
    format!("#ord{ord}")
}

/// Build a Markdown heading slug path ID: `docs/auth.md::#authentication/refresh-tokens`.
pub fn markdown_symbol_id(relative_path: &str, heading_stack: &[String]) -> (String, IdStability) {
    let slugs: Vec<String> = heading_stack.iter().map(|h| slugify(h)).collect();
    let slug_path = format!("#{}", slugs.join("/"));
    (format!("{relative_path}::{slug_path}"), IdStability::Stable)
}

/// Build a JSONPath key ID: `config/app.yaml::$.database.pool`.
pub fn jsonpath_symbol_id(relative_path: &str, path: &[String]) -> (String, IdStability) {
    let jp = if path.is_empty() {
        "$".to_string()
    } else {
        format!("$.{}", path.join("."))
    };
    (format!("{relative_path}::{jp}"), IdStability::Stable)
}

/// Build a SQL statement ID: `migrations/003.sql::create_table:users`.
pub fn sql_symbol_id(
    relative_path: &str,
    stmt_kind: &str,
    object_name: &str,
    ord: Option<usize>,
) -> (String, IdStability) {
    let base = format!("{stmt_kind}:{object_name}");
    match ord {
        Some(n) => (
            format!("{relative_path}::{base}#ord{n}"),
            IdStability::Positional,
        ),
        None => (format!("{relative_path}::{base}"), IdStability::Stable),
    }
}

/// Build an unstructured window ID: `scripts/deploy.sh::lines#ord3`.
pub fn window_symbol_id(relative_path: &str, ord: usize) -> (String, IdStability) {
    (
        format!("{relative_path}::lines#ord{ord}"),
        IdStability::Positional,
    )
}

/// Strip `#sig_hash` or `#ordN` disambiguator from a symbol_id, returning the base ID.
pub fn strip_disambiguator(symbol_id: &str) -> String {
    if let Some((prefix, last)) = symbol_id.rsplit_once("::") {
        // Markdown headings start with `#` — those are not disambiguators.
        if !last.starts_with('#') {
            if let Some((base, _)) = last.split_once('#') {
                return format!("{prefix}::{base}");
            }
        }
    }
    symbol_id.to_string()
}

/// Parse a symbol ID into its components.
pub fn parse_symbol_id(symbol_id: &str) -> Option<ParsedSymbolId> {
    let segments: Vec<&str> = symbol_id.split("::").collect();
    if segments.len() < 2 {
        return None;
    }
    let file_path = segments[0].to_string();
    let last = *segments.last()?;
    let scope_chain = segments[1..segments.len() - 1]
        .iter()
        .map(|s| (*s).to_string())
        .collect();

    let (name, disambiguator) = if !last.starts_with('#') {
        if let Some((base, dis)) = last.split_once('#') {
            (base.to_string(), Some(format!("#{dis}")))
        } else {
            (last.to_string(), None)
        }
    } else {
        (last.to_string(), None)
    };

    Some(ParsedSymbolId {
        file_path,
        scope_chain,
        name,
        disambiguator,
    })
}

pub fn slugify(input: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in input.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if (ch.is_whitespace() || ch == '-' || ch == '_') && !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_parses_symbol_ids() {
        let (id, stab) = build_symbol_id(
            "src/auth/jwt.rs",
            &["JwtService".into()],
            "verify_token",
            None,
        );
        assert_eq!(id, "src/auth/jwt.rs::JwtService::verify_token");
        assert_eq!(stab, IdStability::Stable);

        let parsed = parse_symbol_id(&id).unwrap();
        assert_eq!(parsed.file_path, "src/auth/jwt.rs");
        assert_eq!(parsed.scope_chain, vec!["JwtService"]);
        assert_eq!(parsed.name, "verify_token");
        assert_eq!(parsed.disambiguator, None);
    }

    #[test]
    fn strips_positional_disambiguators_only() {
        assert_eq!(
            strip_disambiguator("src/UserRepo.java::UserRepo::save#a1b2c3"),
            "src/UserRepo.java::UserRepo::save"
        );
        assert_eq!(
            strip_disambiguator("src/app.ts::setup::closure#ord2"),
            "src/app.ts::setup::closure"
        );
        assert_eq!(
            strip_disambiguator("docs/auth.md::#authentication/refresh-tokens"),
            "docs/auth.md::#authentication/refresh-tokens"
        );
    }
}
