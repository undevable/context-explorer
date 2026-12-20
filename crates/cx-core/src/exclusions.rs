use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use std::path::Path;

/// Indexing exclusion filter (§7.5):
/// - Secrets by default: `.env*`, `*.pem`, `*.key`, `*.p12`, `id_rsa*`, `*.keystore`,
///   `**/secrets/**`, `**/credentials*`
/// - Generated/vendored: `node_modules/`, `vendor/`, `dist/`, `build/`, `target/`,
///   lockfiles, minified files, source maps
/// - Binary files and files above `max_file_bytes`
pub struct ExclusionFilter {
    secret_globs: GlobSet,
    generated_globs: GlobSet,
    max_file_bytes: usize,
}

const SECRET_PATTERNS: &[&str] = &[
    "**/.env*",
    ".env*",
    "**/*.pem",
    "**/*.key",
    "**/*.p12",
    "**/*.pfx",
    "**/id_rsa",
    "**/id_rsa*",
    "**/id_ed25519",
    "**/id_ed25519*",
    "**/*.keystore",
    "**/secrets/**",
    "secrets/**",
    "**/credentials*",
    "credentials*",
];

const GENERATED_PATTERNS: &[&str] = &[
    ".git",
    "**/.git",
    "**/cx-index-cache/**",
    "node_modules/**",
    "**/node_modules/**",
    "vendor/**",
    "**/vendor/**",
    "dist/**",
    "**/dist/**",
    "build/**",
    "**/build/**",
    "target/**",
    "**/target/**",
    ".git/**",
    "**/.git/**",
    "**/package-lock.json",
    "**/yarn.lock",
    "**/pnpm-lock.yaml",
    "**/Cargo.lock",
    "**/poetry.lock",
    "**/Gemfile.lock",
    "**/composer.lock",
    "**/go.sum",
    "**/*.min.js",
    "**/*.min.css",
    "**/*.map",
    "**/*.pb.go",
    "**/*.generated.*",
];

impl ExclusionFilter {
    pub fn new(max_file_bytes: usize) -> Self {
        Self {
            secret_globs: build_globset(SECRET_PATTERNS),
            generated_globs: build_globset(GENERATED_PATTERNS),
            max_file_bytes,
        }
    }

    pub fn max_file_bytes(&self) -> usize {
        self.max_file_bytes
    }

    /// Returns true if a relative path should be excluded from indexing and all tools.
    pub fn is_excluded_path(&self, rel_path: &Path) -> bool {
        self.secret_globs.is_match(rel_path) || self.generated_globs.is_match(rel_path)
    }

    /// Returns true if raw bytes appear to be binary (NUL byte in first 8 KiB) or exceed size limit.
    pub fn is_excluded_content(&self, bytes: &[u8]) -> bool {
        if bytes.len() > self.max_file_bytes {
            return true;
        }
        let sample_len = bytes.len().min(8192);
        bytes[..sample_len].contains(&0)
    }
}

fn build_globset(patterns: &[&str]) -> GlobSet {
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        if let Ok(g) = GlobBuilder::new(pat).case_insensitive(true).build() {
            builder.add(g);
        }
    }
    builder.build().expect("valid built-in globset")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excludes_secrets_and_generated() {
        let f = ExclusionFilter::new(1_048_576);
        assert!(f.is_excluded_path(Path::new(".env")));
        assert!(f.is_excluded_path(Path::new(".env.production")));
        assert!(f.is_excluded_path(Path::new(".envrc")));
        assert!(f.is_excluded_path(Path::new(".ENV")));
        assert!(f.is_excluded_path(Path::new("config/tls/Server.PEM")));
        assert!(f.is_excluded_path(Path::new("deploy/secrets/api.yaml")));
        assert!(f.is_excluded_path(Path::new("credentials.json")));
        assert!(f.is_excluded_path(Path::new("node_modules/foo/index.js")));
        assert!(f.is_excluded_path(Path::new("target/debug/app")));
        assert!(f.is_excluded_path(Path::new("web/bundle.min.js")));
        assert!(f.is_excluded_path(Path::new("web/bundle.js.map")));
        assert!(!f.is_excluded_path(Path::new("src/auth/jwt.rs")));
    }

    #[test]
    fn excludes_binary_and_oversized() {
        let f = ExclusionFilter::new(16);
        assert!(f.is_excluded_content(&[0u8, 1, 2]));
        assert!(f.is_excluded_content(&[b'a'; 17]));
        assert!(!f.is_excluded_content(b"fn main() {}"));
    }
}
