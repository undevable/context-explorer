use ctxex_core::config::{Config, ModelBackend};
use ctxex_core::security::CtxexError;
use ctxex_core::types::{
    DegradedReason, ExploreCodebaseInput, IdStability, Level, ResolveStatus, ResolveSymbolInput,
    TaskType,
};
use ctxex_engine::model_port::MockDecisionModel;
use ctxex_engine::scheduler::EngineService;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;

fn write_file(root: &Path, rel: &str, content: &str) {
    let full = root.join(rel);
    if let Some(p) = full.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(full, content).unwrap();
}

fn setup_sample_workspace() -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    // Rust file with struct, impl, trait impl, concrete generic impl, rationale comments.
    write_file(
        root,
        "src/auth/jwt.rs",
        r#"use std::fmt;

pub struct JwtService {
    secret: String,
}

impl JwtService {
    /// Verifies an incoming JWT token and extracts claims.
    pub fn verify_token(&self, token: &str) -> Result<String, String> {
        // WHY: reject empty tokens before signature check
        if token.is_empty() {
            return Err("empty token".to_string());
        }
        decode_claims(token, &self.secret)
    }
}

fn decode_claims(token: &str, _secret: &str) -> Result<String, String> {
    Ok(token.to_string())
}

pub struct Wrapper<T>(pub T);

impl fmt::Display for JwtService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "JwtService")
    }
}

impl Wrapper<String> {
    pub fn new(val: String) -> Self {
        Self(val)
    }
}
"#,
    );

    // TypeScript file with interface + two DI implementations + overloads + bound arrow.
    write_file(
        root,
        "src/payments/gateway.ts",
        r#"export interface PaymentGateway {
    charge(amount: number): Promise<boolean>;
}

export class StripeGateway implements PaymentGateway {
    async charge(amount: number): Promise<boolean> {
        return amount > 0;
    }
}

export class AdyenGateway implements PaymentGateway {
    async charge(amount: number): Promise<boolean> {
        return amount > 0;
    }
}

export function processOrder(amount: number) {
    return PaymentGateway(amount);
}

export const handler = (req: string) => {
    return processOrder(10);
};
"#,
    );

    // Java file with overloaded methods.
    write_file(
        root,
        "src/UserRepo.java",
        r#"public class UserRepo {
    public void save(String id) {}
    public void save(String id, int version) {}
}
"#,
    );

    // Python file with route decorator.
    write_file(
        root,
        "api/routes.py",
        r#"from auth.jwt import verify_token

@app.get("/health")
def health_check():
    return {"ok": True}
"#,
    );

    // Go file with receiver method.
    write_file(
        root,
        "pkg/cache/store.go",
        r#"package cache

type Store struct{}

func (s *Store) Get(key string) string {
    return key
}
"#,
    );

    // Non-code files: Markdown, YAML, SQL, Dockerfile.
    write_file(
        root,
        "docs/auth.md",
        "# Authentication\n\nOverview of auth.\n\n## Refresh Tokens\n\nHow refresh tokens rotate.\n",
    );
    write_file(
        root,
        "config/app.yaml",
        "database:\n  host: localhost\n  pool: 16\nauth:\n  issuer: ctxex\n",
    );
    write_file(
        root,
        "migrations/001.sql",
        "CREATE TABLE users (\n  id INT PRIMARY KEY\n);\n",
    );
    write_file(
        root,
        "Dockerfile",
        "FROM rust:1.80 AS builder\nRUN cargo build\nFROM debian:bookworm-slim AS runtime\nCMD [\"app\"]\n",
    );

    // Secret & generated files that MUST be excluded (§7.5).
    write_file(root, ".env", "JWT_SECRET=super-secret-value\n");
    write_file(root, "secrets/private.pem", "-----BEGIN PRIVATE KEY-----\n");
    write_file(root, "node_modules/pkg/index.js", "function verify_token() {}\n");

    dir
}

fn make_config(allow_root: &Path) -> Config {
    let mut cfg = Config::default();
    cfg.workspaces.allow = vec![allow_root.to_path_buf()];
    cfg.model.backend = ModelBackend::Mock;
    cfg.model.warmup_on_start = false;
    cfg
}

#[tokio::test]
async fn indexes_all_languages_chunkers_and_excludes_secrets() {
    let dir = setup_sample_workspace();
    let cfg = make_config(dir.path());
    let svc = EngineService::new(cfg);

    let root_canon = fs::canonicalize(dir.path()).unwrap();
    let snap = svc.indexer.ensure_indexed_sync(&root_canon);

    // Rust symbol IDs per §7.2.
    assert!(snap.block("src/auth/jwt.rs::JwtService::verify_token").is_some());
    assert!(snap.block("src/auth/jwt.rs::JwtService::<fmt::Display>::fmt").is_some());
    assert!(snap.block("src/auth/jwt.rs::Wrapper::<String>::new").is_some());

    // TS bound arrow function.
    assert!(snap.block("src/payments/gateway.ts::handler").is_some());

    // Java overloaded methods get `#sig_hash` and Positional stability.
    let java_saves: Vec<_> = snap
        .blocks
        .values()
        .filter(|b| b.file_path == "src/UserRepo.java" && b.name == "save")
        .collect();
    assert_eq!(java_saves.len(), 2);
    assert!(java_saves.iter().all(|b| b.id_stability == IdStability::Positional));
    assert_ne!(java_saves[0].symbol_id, java_saves[1].symbol_id);

    // Python & Go.
    assert!(snap.block("api/routes.py::health_check").is_some());
    assert!(snap.block("pkg/cache/store.go::Store::Get").is_some());

    // Non-code chunkers.
    assert!(snap
        .block("docs/auth.md::#authentication/refresh-tokens")
        .is_some());
    assert!(snap.block("config/app.yaml::$.database").is_some());
    assert!(snap.block("migrations/001.sql::create_table:users").is_some());
    assert!(snap.block("Dockerfile::stage:builder").is_some());

    // Secrets & vendored code must be completely invisible.
    assert!(snap
        .blocks
        .values()
        .all(|b| !b.file_path.contains(".env")
            && !b.file_path.contains("private.pem")
            && !b.file_path.contains("node_modules")));
}

#[tokio::test]
async fn explore_codebase_pins_symbols_reads_disk_and_resolves_di_nondestructively() {
    let dir = setup_sample_workspace();
    let cfg = make_config(dir.path());
    let svc = EngineService::new(cfg);

    let out = svc
        .explore_codebase(
            None,
            ExploreCodebaseInput {
                intent: "Fix JWT verify_token rejection for empty tokens".into(),
                keywords_or_symbols: vec!["verify_token".into()],
                task_type: TaskType::Bugfix,
                scope_hints: vec!["src/auth".into()],
                workspace_root: dir.path().display().to_string(),
                token_budget: 6000,
            },
        )
        .await
        .unwrap();

    assert!(!out.stats.degraded);
    assert!(out.stats.pinned >= 1);
    let jwt = out
        .blocks
        .iter()
        .find(|b| b.symbol_id == "src/auth/jwt.rs::JwtService::verify_token")
        .expect("pinned verify_token must be returned");
    assert!(jwt.pinned);
    assert_eq!(jwt.level, Level::Full);
    assert!(jwt.content.contains("decode_claims"));

    // Test non-destructive DI expansion on PaymentGateway (two implementations).
    let di_out = svc
        .explore_codebase(
            None,
            ExploreCodebaseInput {
                intent: "processOrder PaymentGateway".into(),
                keywords_or_symbols: vec!["processOrder".into()],
                task_type: TaskType::Explain,
                scope_hints: vec!["src/payments".into()],
                workspace_root: dir.path().display().to_string(),
                token_budget: 6000,
            },
        )
        .await
        .unwrap();

    let di_impls: Vec<_> = di_out
        .blocks
        .iter()
        .filter(|b| b.ambiguous_di && b.di_group.as_deref() == Some("di:PaymentGateway"))
        .collect();
    assert_eq!(di_impls.len(), 2, "both PaymentGateway implementations must be included");
    assert!(di_impls.iter().all(|b| b.level == Level::Skeleton));
}

#[tokio::test]
async fn degraded_mode_serves_results_when_model_unavailable_or_two_noul() {
    let dir = setup_sample_workspace();
    let cfg = make_config(dir.path());

    // 1. Model unavailable -> degraded response, never an error (§8.2, §9.4).
    let down_model = Arc::new(MockDecisionModel {
        fail_with: Some(DegradedReason::ModelUnavailable),
        ..Default::default()
    });
    let svc_down = EngineService::with_model(cfg.clone(), down_model);
    let out = svc_down
        .explore_codebase(
            None,
            ExploreCodebaseInput {
                intent: "verify_token jwt claims".into(),
                keywords_or_symbols: vec!["verify_token".into()],
                task_type: TaskType::Explain,
                scope_hints: vec![],
                workspace_root: dir.path().display().to_string(),
                token_budget: 4000,
            },
        )
        .await
        .unwrap();

    assert!(out.stats.degraded);
    assert_eq!(out.stats.degraded_reason, Some(DegradedReason::ModelUnavailable));
    assert!(!out.blocks.is_empty());

    // 2. Runtime lacking `score` falls back to two-`noul` questions (§8.1, §9.3).
    let noul_only = Arc::new(MockDecisionModel {
        supports_score: false,
        ..Default::default()
    });
    let svc_noul = EngineService::with_model(cfg, noul_only);
    let out2 = svc_noul
        .explore_codebase(
            None,
            ExploreCodebaseInput {
                intent: "verify_token jwt".into(),
                keywords_or_symbols: vec!["verify_token".into()],
                task_type: TaskType::Explain,
                scope_hints: vec![],
                workspace_root: dir.path().display().to_string(),
                token_budget: 4000,
            },
        )
        .await
        .unwrap();
    assert!(!out2.stats.degraded);
    assert!(!out2.blocks.is_empty());
}

#[tokio::test]
async fn resolve_symbol_handles_unchanged_modified_moved_ambiguous_and_deleted() {
    let dir = setup_sample_workspace();
    let cfg = make_config(dir.path());
    let svc = EngineService::new(cfg);
    let root_str = dir.path().display().to_string();
    let root_canon = fs::canonicalize(dir.path()).unwrap();

    // 1. Unchanged
    let r1 = svc
        .resolve_symbol(
            None,
            ResolveSymbolInput {
                workspace_root: root_str.clone(),
                symbol_id: "src/auth/jwt.rs::JwtService::verify_token".into(),
                block_hash: None,
                include_content: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(r1.status, ResolveStatus::Unchanged);
    let orig_hash = r1.block_hash.clone().unwrap();

    let r1_same = svc
        .resolve_symbol(
            None,
            ResolveSymbolInput {
                workspace_root: root_str.clone(),
                symbol_id: "src/auth/jwt.rs::JwtService::verify_token".into(),
                block_hash: Some(orig_hash.clone()),
                include_content: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(r1_same.status, ResolveStatus::Unchanged);
    assert!(r1_same.content.is_none());

    // 2. Modified (edit file and apply delta)
    write_file(
        dir.path(),
        "src/auth/jwt.rs",
        r#"pub struct JwtService;
impl JwtService {
    pub fn verify_token(&self, token: &str) -> Result<String, String> {
        Ok(format!("v2:{token}"))
    }
}
"#,
    );
    svc.indexer
        .apply_file_change(&root_canon, &root_canon.join("src/auth/jwt.rs"));

    let r2 = svc
        .resolve_symbol(
            None,
            ResolveSymbolInput {
                workspace_root: root_str.clone(),
                symbol_id: "src/auth/jwt.rs::JwtService::verify_token".into(),
                block_hash: Some(orig_hash),
                include_content: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(r2.status, ResolveStatus::Modified);
    assert!(r2.content.unwrap().contains("v2:"));

    // 3. Moved (remove from old file, add to new file)
    write_file(dir.path(), "src/auth/jwt.rs", "pub struct JwtService;\n");
    write_file(
        dir.path(),
        "src/auth/verifier.rs",
        "pub fn verify_token(token: &str) -> bool { !token.is_empty() }\n",
    );
    svc.indexer
        .apply_file_change(&root_canon, &root_canon.join("src/auth/jwt.rs"));
    svc.indexer
        .apply_file_change(&root_canon, &root_canon.join("src/auth/verifier.rs"));

    let r3 = svc
        .resolve_symbol(
            None,
            ResolveSymbolInput {
                workspace_root: root_str.clone(),
                symbol_id: "src/auth/jwt.rs::JwtService::verify_token".into(),
                block_hash: None,
                include_content: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(r3.status, ResolveStatus::Moved);
    assert_eq!(r3.symbol_id, "src/auth/verifier.rs::verify_token");

    // 4. Ambiguous (add second file with same symbol name)
    write_file(
        dir.path(),
        "src/auth/verifier_alt.rs",
        "pub fn verify_token(token: &str) -> bool { token.len() > 3 }\n",
    );
    svc.indexer
        .apply_file_change(&root_canon, &root_canon.join("src/auth/verifier_alt.rs"));

    let r4 = svc
        .resolve_symbol(
            None,
            ResolveSymbolInput {
                workspace_root: root_str.clone(),
                symbol_id: "src/auth/jwt.rs::JwtService::verify_token".into(),
                block_hash: None,
                include_content: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(r4.status, ResolveStatus::Ambiguous);
    assert!(r4.candidates.unwrap().len() >= 2);

    // 5. Deleted
    let r5 = svc
        .resolve_symbol(
            None,
            ResolveSymbolInput {
                workspace_root: root_str,
                symbol_id: "src/auth/jwt.rs::nonexistent_symbol".into(),
                block_hash: None,
                include_content: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(r5.status, ResolveStatus::Deleted);
}

#[tokio::test]
async fn rejects_workspace_outside_allowlist() {
    let dir = setup_sample_workspace();
    let other = TempDir::new().unwrap();
    let cfg = make_config(other.path());
    let svc = EngineService::new(cfg);

    let err = svc
        .explore_codebase(
            None,
            ExploreCodebaseInput {
                intent: "test allowlist".into(),
                keywords_or_symbols: vec![],
                task_type: TaskType::Explain,
                scope_hints: vec![],
                workspace_root: dir.path().display().to_string(),
                token_budget: 2000,
            },
        )
        .await
        .unwrap_err();

    assert!(matches!(err, CtxexError::WorkspaceNotAllowed(_)));
    assert_eq!(err.code(), "WORKSPACE_NOT_ALLOWED");
}
