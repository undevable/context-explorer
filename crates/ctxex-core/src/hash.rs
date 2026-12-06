use sha2::{Digest, Sha256};

/// SHA-256 hex digest of raw file bytes (§7.1, §7.3).
pub fn file_hash(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Normalise block text per §7.3:
/// - Line endings converted to LF (`\r\n` and `\r` -> `\n`)
/// - Trailing whitespace removed on each line
/// - Common leading indentation removed across non-empty lines
/// - Comments and blank lines inside the block are kept
pub fn normalize_block_text(text: &str) -> String {
    let lf = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = lf.split('\n').map(|l| l.trim_end()).collect();

    let min_indent = lines
        .iter()
        .filter(|l| !l.is_empty())
        .map(|l| l.chars().take_while(|c| *c == ' ' || *c == '\t').count())
        .min()
        .unwrap_or(0);

    let normalized: Vec<String> = lines
        .into_iter()
        .map(|l| {
            if l.is_empty() {
                String::new()
            } else {
                l.chars().skip(min_indent).collect()
            }
        })
        .collect();

    normalized.join("\n")
}

/// SHA-256 hex digest of a block's normalised text (§7.1, §7.3).
pub fn block_hash(text: &str) -> String {
    let normalized = normalize_block_text(text);
    let mut hasher = Sha256::new();
    hasher.update(normalized.as_bytes());
    hex::encode(hasher.finalize())
}

/// Short 6-hex-char hash of normalised parameter types for overload disambiguation (§7.2).
pub fn short_sig_hash(normalized_params: &str) -> String {
    let compact: String = normalized_params
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut hasher = Sha256::new();
    hasher.update(compact.as_bytes());
    let full = hex::encode(hasher.finalize());
    full[..6].to_string()
}

/// Conservative token estimator (§8.1: token estimates are deliberately conservative).
/// Approximates ~3.3 characters per token plus a small structural overhead.
pub fn estimate_tokens(text: &str) -> usize {
    let chars = text.chars().count();
    chars.saturating_mul(10).div_ceil(33)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_hash_ignores_crlf_trailing_ws_and_common_indent() {
        let a = "    fn foo() {\n        // keep comment\n\n        bar();\n    }";
        let b = "  fn foo() {   \r\n      // keep comment\t\r\n\r\n      bar();\r\n  }";
        assert_eq!(block_hash(a), block_hash(b));
    }

    #[test]
    fn block_hash_preserves_comments_and_blank_lines() {
        let a = "fn foo() {\n    // comment A\n    bar();\n}";
        let b = "fn foo() {\n    // comment B\n    bar();\n}";
        assert_ne!(block_hash(a), block_hash(b));
    }
}
