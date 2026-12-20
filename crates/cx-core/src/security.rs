use std::path::{Path, PathBuf};
use thiserror::Error;

/// Structured error codes per §9.4.
#[derive(Debug, Error)]
pub enum CxError {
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

impl CxError {
    pub fn code(&self) -> &'static str {
        match self {
            CxError::WorkspaceNotAllowed(_) => "WORKSPACE_NOT_ALLOWED",
            CxError::PathOutsideRoot(_) => "PATH_OUTSIDE_ROOT",
            CxError::WorkspaceNotIndexed(_) => "WORKSPACE_NOT_INDEXED",
            CxError::InvalidInput(_) => "INVALID_INPUT",
            CxError::EngineUnavailable(_) => "ENGINE_UNAVAILABLE",
            CxError::Internal(_) => "INTERNAL_ERROR",
        }
    }
}

/// Validate that `workspace_root` exists, is a directory, and falls within one of `allowlist`
/// (resolved via `realpath` / `canonicalize`) per §11.1, returning the root to index.
///
/// When `workspace_root` is not itself allowed but is a parent folder that contains exactly one
/// allowed root (e.g. an editor workspace folder wrapping a single checkout), that allowed root
/// is returned instead, so callers need no extra round trip. Nothing outside the allowlist is
/// ever returned; several allowed roots below the path is an error that names them.
pub fn validate_workspace_root(
    workspace_root: &str,
    allowlist: &[PathBuf],
) -> Result<PathBuf, CxError> {
    let raw = Path::new(workspace_root);
    if !raw.is_absolute() {
        return Err(CxError::InvalidInput(format!(
            "workspace_root must be an absolute path, got `{workspace_root}`"
        )));
    }
    let canonical = std::fs::canonicalize(raw).map_err(|e| {
        CxError::InvalidInput(format!(
            "cannot resolve workspace_root `{workspace_root}`: {e}"
        ))
    })?;
    if !canonical.is_dir() {
        return Err(CxError::InvalidInput(format!(
            "workspace_root is not a directory: {}",
            canonical.display()
        )));
    }

    let allowed: Vec<PathBuf> = allowlist
        .iter()
        .filter_map(|a| std::fs::canonicalize(a).ok())
        .collect();
    if allowed.iter().any(|a| canonical.starts_with(a)) {
        return Ok(canonical);
    }

    let mut nested: Vec<&PathBuf> = allowed
        .iter()
        .filter(|a| a.starts_with(&canonical) && a.is_dir())
        .collect();
    nested.sort();
    nested.dedup();
    match nested.as_slice() {
        [only] => Ok((*only).clone()),
        [] => Err(CxError::WorkspaceNotAllowed(format!(
            "{} (ask the owner to run `cx add` from the intended repository; no restart needed)",
            canonical.display()
        ))),
        many => Err(CxError::WorkspaceNotAllowed(format!(
            "{} contains several allowed workspaces; pass one of them as workspace_root: {}",
            canonical.display(),
            many.iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// Resolve a relative file path inside `canonical_root`, verifying via `realpath`
/// that it does not escape the root (e.g., via `..` or symlinks) (§11.1).
pub fn resolve_confined_path(
    canonical_root: &Path,
    relative_path: &str,
) -> Result<PathBuf, CxError> {
    if Path::new(relative_path).is_absolute() {
        return Err(CxError::PathOutsideRoot(relative_path.to_string()));
    }
    let candidate = canonical_root.join(relative_path);
    let resolved = std::fs::canonicalize(&candidate)
        .map_err(|_| CxError::PathOutsideRoot(relative_path.to_string()))?;
    if !resolved.starts_with(canonical_root) {
        return Err(CxError::PathOutsideRoot(relative_path.to_string()));
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_allowlist_and_accepts_subdir() {
        let dir = std::env::temp_dir().join(format!("cx_sec_test_{}", std::process::id()));
        let sub = dir.join("repo");
        std::fs::create_dir_all(&sub).unwrap();

        assert!(matches!(
            validate_workspace_root(sub.to_str().unwrap(), &[]),
            Err(CxError::WorkspaceNotAllowed(_))
        ));

        let ok =
            validate_workspace_root(sub.to_str().unwrap(), std::slice::from_ref(&dir)).unwrap();
        assert_eq!(ok, std::fs::canonicalize(&sub).unwrap());

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_tree(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cx_sec_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }

    #[test]
    fn parent_folder_with_single_allowed_repo_resolves_to_that_repo() {
        let dir = temp_tree("parent");
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("other")).unwrap();

        let got =
            validate_workspace_root(dir.to_str().unwrap(), std::slice::from_ref(&repo)).unwrap();
        assert_eq!(got, repo);

        // Subdirectories of an allowed root keep their own scope.
        let sub = repo.join("src");
        assert_eq!(
            validate_workspace_root(sub.to_str().unwrap(), std::slice::from_ref(&repo)).unwrap(),
            sub
        );

        // A sibling that is not allowed stays rejected with an actionable hint.
        let other = dir.join("other");
        let err = validate_workspace_root(other.to_str().unwrap(), std::slice::from_ref(&repo))
            .unwrap_err();
        assert!(matches!(err, CxError::WorkspaceNotAllowed(_)));
        assert!(err.to_string().contains("cx add"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parent_folder_with_several_allowed_repos_lists_them() {
        let dir = temp_tree("multi");
        let a = dir.join("a");
        let b = dir.join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();

        let err =
            validate_workspace_root(dir.to_str().unwrap(), &[a.clone(), b.clone()]).unwrap_err();
        assert!(matches!(err, CxError::WorkspaceNotAllowed(_)));
        let msg = err.to_string();
        assert!(
            msg.contains(a.to_str().unwrap()) && msg.contains(b.to_str().unwrap()),
            "{msg}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_paths_report_the_offending_value() {
        let err = validate_workspace_root("relative/path", &[]).unwrap_err();
        assert!(matches!(err, CxError::InvalidInput(_)));
        assert!(err.to_string().contains("relative/path"));

        let missing = std::env::temp_dir().join("cx_sec_definitely_missing_dir");
        let err = validate_workspace_root(missing.to_str().unwrap(), &[]).unwrap_err();
        assert!(matches!(err, CxError::InvalidInput(_)));
        assert!(err.to_string().contains("cx_sec_definitely_missing_dir"));
    }
}
