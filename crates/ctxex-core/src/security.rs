use std::path::{Path, PathBuf};
use thiserror::Error;

/// Structured error codes per §9.4.
#[derive(Debug, Error)]
pub enum CtxexError {
    #[error("workspace_root is not in the configured allowlist: {0}")]
    WorkspaceNotAllowed(String),

    #[error("resolved path escapes workspace root: {0}")]
    PathOutsideRoot(String),

    #[error("workspace has not produced any indexed blocks yet: {0}")]
    WorkspaceNotIndexed(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("engine daemon unavailable: {0}")]
    EngineUnavailable(String),

    #[error("internal error: {0}")]
    Internal(String),
}

impl CtxexError {
    pub fn code(&self) -> &'static str {
        match self {
            CtxexError::WorkspaceNotAllowed(_) => "WORKSPACE_NOT_ALLOWED",
            CtxexError::PathOutsideRoot(_) => "PATH_OUTSIDE_ROOT",
            CtxexError::WorkspaceNotIndexed(_) => "WORKSPACE_NOT_INDEXED",
            CtxexError::InvalidInput(_) => "INVALID_INPUT",
            CtxexError::EngineUnavailable(_) => "ENGINE_UNAVAILABLE",
            CtxexError::Internal(_) => "INTERNAL_ERROR",
        }
    }
}

/// Validate that `workspace_root` exists, is a directory, and falls within one of `allowlist`
/// (resolved via `realpath` / `canonicalize`) per §11.1.
pub fn validate_workspace_root(
    workspace_root: &str,
    allowlist: &[PathBuf],
) -> Result<PathBuf, CtxexError> {
    let raw = Path::new(workspace_root);
    if !raw.is_absolute() {
        return Err(CtxexError::InvalidInput(
            "workspace_root must be an absolute path".to_string(),
        ));
    }
    let canonical = std::fs::canonicalize(raw)
        .map_err(|e| CtxexError::InvalidInput(format!("cannot resolve workspace_root: {e}")))?;
    if !canonical.is_dir() {
        return Err(CtxexError::InvalidInput(
            "workspace_root is not a directory".to_string(),
        ));
    }

    if allowlist.is_empty() {
        return Err(CtxexError::WorkspaceNotAllowed(
            canonical.display().to_string(),
        ));
    }

    for allowed in allowlist {
        if let Ok(allowed_canon) = std::fs::canonicalize(allowed) {
            if canonical == allowed_canon || canonical.starts_with(&allowed_canon) {
                return Ok(canonical);
            }
        }
    }

    Err(CtxexError::WorkspaceNotAllowed(
        canonical.display().to_string(),
    ))
}

/// Resolve a relative file path inside `canonical_root`, verifying via `realpath`
/// that it does not escape the root (e.g., via `..` or symlinks) (§11.1).
pub fn resolve_confined_path(
    canonical_root: &Path,
    relative_path: &str,
) -> Result<PathBuf, CtxexError> {
    if Path::new(relative_path).is_absolute() {
        return Err(CtxexError::PathOutsideRoot(relative_path.to_string()));
    }
    let candidate = canonical_root.join(relative_path);
    let resolved = std::fs::canonicalize(&candidate)
        .map_err(|_| CtxexError::PathOutsideRoot(relative_path.to_string()))?;
    if !resolved.starts_with(canonical_root) {
        return Err(CtxexError::PathOutsideRoot(relative_path.to_string()));
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_allowlist_and_accepts_subdir() {
        let dir = std::env::temp_dir().join(format!("ctxex_sec_test_{}", std::process::id()));
        let sub = dir.join("repo");
        std::fs::create_dir_all(&sub).unwrap();

        assert!(matches!(
            validate_workspace_root(sub.to_str().unwrap(), &[]),
            Err(CtxexError::WorkspaceNotAllowed(_))
        ));

        let ok = validate_workspace_root(sub.to_str().unwrap(), std::slice::from_ref(&dir)).unwrap();
        assert_eq!(ok, std::fs::canonicalize(&sub).unwrap());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
