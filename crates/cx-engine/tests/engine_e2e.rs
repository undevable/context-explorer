use cx_core::config::{Config, ModelBackend};
use cx_core::security::CxError;
use cx_core::types::{
    DegradedReason, ExploreCodebaseInput, IdStability, Level, ResolveStatus, ResolveSymbolInput,
    TaskType,
};
use cx_engine::model_port::MockDecisionModel;
use cx_engine::scheduler::EngineService;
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
        "database:\n  host: localhost\n  pool: 16\nauth:\n  issuer: cx\n",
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
    write_file(
        root,
        "node_modules/pkg/index.js",
        "function verify_token() {}\n",
    );

    dir
}

fn make_config(allow_root: &Path) -> Config {
    let mut cfg = Config::default();
    cfg.index.persist = false;
    cfg.workspaces.allow = vec![allow_root.to_path_buf()];
    cfg.model.backend = ModelBackend::Mock;
    cfg.model.warmup_on_start = false;
    cfg
}

#[tokio::test]
async fn shared_service_keeps_roots_and_rebuilt_indexes_distinct() {
    let parent = TempDir::new().unwrap();
    let root = parent.path().canonicalize().unwrap();
    let a = root.join("a");
    let b = root.join("b");
    let write = |dir: &Path, n: u32| {
        write_file(
            dir,
            "src/lib.rs",
            &format!("pub fn branch_value() -> u32 {{ {n} }}\n"),
        );
    };
    write(&a, 11);
    write(&b, 22);
    let svc = EngineService::new(make_config(&root));
    let query = |dir: &Path| ExploreCodebaseInput {
        workspace_root: dir.display().to_string(),
        intent: "Explain branch_value".into(),
        task_type: TaskType::Explain,
        keywords_or_symbols: vec![],
        scope_hints: vec![],
        token_budget: 2000,
    };
    let (left, right) = tokio::join!(
        svc.explore_codebase(None, query(&a)),
        svc.explore_codebase(None, query(&b)),
    );
    assert!(left.unwrap().blocks[0].content.contains("11"));
    assert!(right.unwrap().blocks[0].content.contains("22"));
    write(&a, 33);
    svc.indexer.index_workspace_full(&a);
    let changed = svc.explore_codebase(None, query(&a)).await.unwrap();
    assert!(
        changed.blocks[0].content.contains("33"),
        "stale after rebuilding at the same HEAD"
    );
    let unchanged = svc.explore_codebase(None, query(&b)).await.unwrap();
    assert!(unchanged.blocks[0].content.contains("22"));
    assert_eq!(svc.metrics.snapshot().cache_hits, 1);
}

#[tokio::test]
async fn adaptive_lookup_bypasses_only_unambiguous_definition_requests() {
    let dir = TempDir::new().unwrap();
    write_file(
        dir.path(),
        "one.rs",
        "fn invoice_total() -> u32 { 11 }\nfn compute_tax() {}\n",
    );
    write_file(dir.path(), "two.rs", "fn compute_tax() {}\n");
    let mut cfg = make_config(dir.path());
    let svc = EngineService::with_model(
        cfg.clone(),
        Arc::new(MockDecisionModel {
            fail_with: Some(DegradedReason::ModelUnavailable),
            ..Default::default()
        }),
    );
    let query = |intent: &str| ExploreCodebaseInput {
        workspace_root: dir.path().display().to_string(),
        intent: intent.into(),
        task_type: TaskType::Explain,
        keywords_or_symbols: vec![],
        scope_hints: vec![],
        token_budget: 2000,
    };
    let out = svc
        .explore_codebase(None, query("Find invoice_total"))
        .await
        .unwrap();
    assert!(out.stats.exact_lookup && !out.stats.degraded);
    assert_eq!(out.stats.scored, 0);
    assert_eq!(out.blocks[0].symbol_id, "one.rs::invoice_total");
    for intent in [
        "Find compute_tax",
        "Find callers of invoice_total",
        "Explain invoice_total",
    ] {
        let result = svc.explore_codebase(None, query(intent)).await.unwrap();
        assert!(
            result.stats.degraded && !result.stats.exact_lookup,
            "{intent}"
        );
    }
    cfg.limits.adaptive_reranking = false;
    svc.apply_config(cfg);
    let forced = svc
        .explore_codebase(None, query("Find invoice_total"))
        .await
        .unwrap();
    assert!(forced.stats.degraded && !forced.stats.exact_lookup);
}

#[tokio::test]
async fn indexes_all_languages_chunkers_and_excludes_secrets() {
    let dir = setup_sample_workspace();
    let cfg = make_config(dir.path());
    let svc = EngineService::new(cfg);

    let root_canon = fs::canonicalize(dir.path()).unwrap();
    let snap = svc.indexer.ensure_indexed_sync(&root_canon);

    // Rust symbol IDs per §7.2.
    assert!(snap
        .block("src/auth/jwt.rs::JwtService::verify_token")
        .is_some());
    assert!(snap
        .block("src/auth/jwt.rs::JwtService::<fmt::Display>::fmt")
        .is_some());
    assert!(snap
        .block("src/auth/jwt.rs::Wrapper::<String>::new")
        .is_some());

    // TS bound arrow function.
    assert!(snap.block("src/payments/gateway.ts::handler").is_some());

    // Java overloaded methods get `#sig_hash` and Positional stability.
    let java_saves: Vec<_> = snap
        .blocks
        .values()
        .filter(|b| b.file_path == "src/UserRepo.java" && b.name == "save")
        .collect();
    assert_eq!(java_saves.len(), 2);
    assert!(java_saves
        .iter()
        .all(|b| b.id_stability == IdStability::Positional));
    assert_ne!(java_saves[0].symbol_id, java_saves[1].symbol_id);

    // Python & Go.
    assert!(snap.block("api/routes.py::health_check").is_some());
    assert!(snap.block("pkg/cache/store.go::Store::Get").is_some());

    // Non-code chunkers.
    assert!(snap
        .block("docs/auth.md::#authentication/refresh-tokens")
        .is_some());
    assert!(snap.block("config/app.yaml::$.database").is_some());
    assert!(snap
        .block("migrations/001.sql::create_table:users")
        .is_some());
    assert!(snap.block("Dockerfile::stage:builder").is_some());

    // Secrets & vendored code must be completely invisible.
    assert!(snap.blocks.values().all(|b| !b.file_path.contains(".env")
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
    assert_eq!(out.blocks[0].symbol_id, jwt.symbol_id);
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
    assert_eq!(
        di_impls.len(),
        2,
        "both PaymentGateway implementations must be included"
    );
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
    assert_eq!(
        out.stats.degraded_reason,
        Some(DegradedReason::ModelUnavailable)
    );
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

    assert!(matches!(err, CxError::WorkspaceNotAllowed(_)));
    assert_eq!(err.code(), "WORKSPACE_NOT_ALLOWED");
}

#[tokio::test]
async fn symlink_escape_excluded_and_deleted_file_never_serves_stale_ram() {
    let outside = TempDir::new().unwrap();
    write_file(outside.path(), "secret.rs", "pub fn top_secret_key() {}\n");

    let dir = setup_sample_workspace();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            outside.path().join("secret.rs"),
            dir.path().join("src/escaped.rs"),
        )
        .unwrap();
    }

    let cfg = make_config(dir.path());
    let svc = EngineService::new(cfg);
    let root_canon = fs::canonicalize(dir.path()).unwrap();
    let snap = svc.indexer.ensure_indexed_sync(&root_canon);

    // Escaping symlink must never be indexed.
    assert!(!snap
        .blocks
        .keys()
        .any(|k| k.contains("escaped.rs") || k.contains("top_secret_key")));
    // Rust struct + trait impl must both exist without overwriting each other.
    assert!(snap.block("src/auth/jwt.rs::JwtService").is_some());
    assert!(snap
        .block("src/auth/jwt.rs::JwtService::<fmt::Display>::impl")
        .is_some());

    // Removing a file on disk before watcher updates must return Deleted (never stale RAM content).
    fs::remove_file(dir.path().join("pkg/cache/store.go")).unwrap();
    let res = svc
        .resolve_symbol(
            None,
            ResolveSymbolInput {
                workspace_root: root_canon.display().to_string(),
                symbol_id: "pkg/cache/store.go::Store::Get".into(),
                block_hash: None,
                include_content: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(res.status, ResolveStatus::Deleted);
    assert!(res.content.is_none());
}

#[tokio::test]
async fn cancelled_request_does_not_leak_queue_and_degraded_is_not_cached() {
    let dir = setup_sample_workspace();
    let cfg = make_config(dir.path());
    let slow_model = Arc::new(MockDecisionModel {
        simulated_latency: std::time::Duration::from_millis(200),
        ..Default::default()
    });
    let svc = Arc::new(EngineService::with_model(cfg.clone(), slow_model));

    // Drop an in-flight explore_codebase future mid-flight.
    let svc_clone = Arc::clone(&svc);
    let root_str = dir.path().display().to_string();
    let _ = tokio::time::timeout(
        std::time::Duration::from_millis(10),
        svc_clone.explore_codebase(
            None,
            ExploreCodebaseInput {
                intent: "verify_token".into(),
                keywords_or_symbols: vec![],
                task_type: TaskType::Explain,
                scope_hints: vec![],
                workspace_root: root_str.clone(),
                token_budget: 2000,
            },
        ),
    )
    .await;
    assert_eq!(svc.queued_request_count(), 0);

    // Degraded response (ModelLoading) must NOT be cached across calls.
    let loading_model = Arc::new(MockDecisionModel {
        fail_with: Some(DegradedReason::ModelLoading),
        ..Default::default()
    });
    let svc2 = EngineService::with_model(cfg, loading_model);
    let out1 = svc2
        .explore_codebase(
            None,
            ExploreCodebaseInput {
                intent: "verify_token".into(),
                keywords_or_symbols: vec![],
                task_type: TaskType::Explain,
                scope_hints: vec![],
                workspace_root: root_str.clone(),
                token_budget: 2000,
            },
        )
        .await
        .unwrap();
    assert!(out1.stats.degraded);

    let out2 = svc2
        .explore_codebase(
            None,
            ExploreCodebaseInput {
                intent: "verify_token".into(),
                keywords_or_symbols: vec![],
                task_type: TaskType::Explain,
                scope_hints: vec![],
                workspace_root: root_str,
                token_budget: 2000,
            },
        )
        .await
        .unwrap();
    assert!(out2.stats.degraded);
    assert_eq!(svc2.metrics.snapshot().cache_hits, 0);
}

#[tokio::test]
async fn ollama_http_adapter_parses_valid_and_rejects_malformed_json() {
    use cx_engine::model_port::{DecisionModelPort, OllamaAdapter, Question};
    use std::collections::BTreeMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        for idx in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let body = if idx == 0 {
                r#"{"model":"clef-flash:latest","answers":{"B00":{"type":"noul","noul":0.9},"B01":{"type":"score","score":0.8,"legend":{"0":"drop","1":"skeleton","2":"full"},"probabilities":{"0":0.05,"1":0.15,"2":0.8},"confidence":0.8}}}"#
            } else {
                r#"{"choices":[{"text":"unexpected"}]}"#
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });

    let adapter = OllamaAdapter::new(format!("http://{addr}"), "clef-flash:latest".into());
    let mut qs = BTreeMap::new();
    qs.insert(
        "B00".to_string(),
        Question::Noul {
            instructions: "needed?".to_string(),
        },
    );
    qs.insert(
        "B01".to_string(),
        Question::Score {
            instructions: "how much?".to_string(),
            levels: vec!["drop".into(), "skeleton".into(), "full".into()],
        },
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);

    let ok = adapter
        .score("[B00] fn a() [/B00]", &qs, deadline)
        .await
        .unwrap();
    assert!((ok["B00"].prob("yes") - 0.9).abs() < 1e-4);
    assert!((ok["B01"].prob("full") - 0.8).abs() < 1e-4);

    let err = adapter.score("[B00] fn a() [/B00]", &qs, deadline).await;
    assert!(err.is_err());

    server.await.unwrap();
}

#[tokio::test]
async fn remote_adapter_sends_bearer_auth_and_parses_envelopes() {
    use cx_core::config::ModelConfig;
    use cx_engine::model_port::{build_model_adapter, Question};
    use std::collections::BTreeMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        for idx in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req_text = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            assert!(req_text.contains("authorization: bearer remote-test-key"));
            let body = if idx == 0 {
                r#"{"answers":{"B00":{"type":"noul","noul":0.77}}}"#
            } else {
                r#"{"result":{"answers":{"B00":{"type":"noul","noul":0.88}}}}"#
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });

    let mut qs = BTreeMap::new();
    qs.insert(
        "B00".to_string(),
        Question::Noul {
            instructions: "needed?".to_string(),
        },
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);

    let remote_cfg = ModelConfig {
        backend: ModelBackend::Remote,
        url: format!("http://{addr}/v1/systemone"),
        model: "clef-flash".into(),
        api_key: Some("remote-test-key".into()),
        ..Default::default()
    };
    let remote_adapter = build_model_adapter(&remote_cfg);
    remote_adapter.warmup().await.unwrap();

    let ans1 = remote_adapter
        .score("[B00] fn a() [/B00]", &qs, deadline)
        .await
        .unwrap();
    assert!((ans1["B00"].prob("yes") - 0.77).abs() < 1e-4);

    let ans2 = remote_adapter
        .score("[B00] fn a() [/B00]", &qs, deadline)
        .await
        .unwrap();
    assert!((ans2["B00"].prob("yes") - 0.88).abs() < 1e-4);

    server.await.unwrap();
}

#[tokio::test]
async fn lsp_enrichment_resolves_cross_file_references_within_deadline() {
    let dir = TempDir::new().unwrap();
    write_file(
        dir.path(),
        "src/core.rs",
        "pub fn compute_secret_hash(input: &str) -> usize {\n    input.len()\n}\n",
    );
    write_file(
        dir.path(),
        "src/caller.rs",
        "pub fn entry_point() -> usize {\n    let x = 1;\n    x + 2\n}\n",
    );

    let root_canon = fs::canonicalize(dir.path()).unwrap();
    let caller_uri = format!("file://{}/src/caller.rs", root_canon.display());

    // Minimal Content-Length JSON-RPC mock LSP server in Python.
    let py_server = format!(
        r#"
import json, sys
def read_msg():
    cl = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode().strip()
        if not s:
            break
        if s.lower().startswith("content-length:"):
            cl = int(s.split(":", 1)[1].strip())
    if cl is None:
        return None
    return json.loads(sys.stdin.buffer.read(cl).decode())
def send_msg(obj):
    data = json.dumps(obj).encode()
    sys.stdout.buffer.write(f"Content-Length: {{len(data)}}\r\n\r\n".encode() + data)
    sys.stdout.buffer.flush()
while True:
    m = read_msg()
    if m is None:
        break
    method = m.get("method")
    if method == "initialize":
        send_msg({{"jsonrpc": "2.0", "id": m["id"], "result": {{"capabilities": {{"referencesProvider": True}}}}}})
    elif method == "textDocument/references":
        send_msg({{"jsonrpc": "2.0", "id": m["id"], "result": [{{"uri": "{caller_uri}", "range": {{"start": {{"line": 1, "character": 4}}, "end": {{"line": 1, "character": 5}}}}}}]}})
    elif method == "shutdown":
        send_msg({{"jsonrpc": "2.0", "id": m["id"], "result": None}})
    elif method == "exit":
        break
"#
    );

    let mut cfg = make_config(dir.path());
    cfg.lsp.enabled = true;
    cfg.lsp.request_timeout_ms = 2000;
    cfg.lsp.servers.insert(
        "rust".to_string(),
        vec!["python3".into(), "-u".into(), "-c".into(), py_server],
    );

    let svc = EngineService::new(cfg);
    svc.indexer.ensure_indexed_sync(&root_canon);
    svc.lsp.ensure_started(&root_canon, "rust");

    // Wait briefly for mock LSP initialize handshake.
    for _ in 0..40 {
        if let Some(c) = svc.lsp.ensure_started(&root_canon, "rust") {
            if c.is_ready() {
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    let out = svc
        .explore_codebase(
            None,
            ExploreCodebaseInput {
                intent: "compute_secret_hash".into(),
                keywords_or_symbols: vec!["compute_secret_hash".into()],
                task_type: TaskType::Explain,
                scope_hints: vec![],
                workspace_root: root_canon.display().to_string(),
                token_budget: 4000,
            },
        )
        .await
        .unwrap();

    let caller = out
        .blocks
        .iter()
        .find(|b| b.symbol_id == "src/caller.rs::entry_point")
        .expect("LSP references must include src/caller.rs::entry_point");
    assert_eq!(
        caller.related_to.as_deref(),
        Some("src/core.rs::compute_secret_hash")
    );

    svc.lsp.shutdown_all().await;
}

#[tokio::test]
async fn workspace_overview_excludes_secrets_and_summarizes_directories() {
    use cx_core::types::WorkspaceOverviewInput;

    let dir = setup_sample_workspace();
    let cfg = make_config(dir.path());
    let svc = EngineService::new(cfg);

    let ov = svc
        .workspace_overview(
            None,
            WorkspaceOverviewInput {
                workspace_root: dir.path().display().to_string(),
                max_depth: 2,
                max_entries: 20,
            },
        )
        .await
        .unwrap();

    assert!(ov.total_files >= 8);
    assert!(ov.total_blocks >= 8);
    assert!(!ov
        .directories
        .iter()
        .any(|d| d.path.contains("secrets") || d.path.contains("node_modules")));
}

#[tokio::test]
async fn body_bypass_excludes_non_code_and_caps_slots() {
    use cx_core::types::BlockKind;
    use cx_engine::normalizer::QueryNormalizer;
    use cx_engine::retriever::{CandidateRetriever, MAX_BODY_BYPASS};

    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::create_dir_all(dir.path().join("doc")).unwrap();

    // Create many doc/manpage sections with heavy repetition of query terms.
    let mut doc_body = String::new();
    for i in 0..8 {
        doc_body.push_str(&format!(
            "## Section {i}\nThe gitignore hidden walker flag controls gitignore hidden files traversal.\n\n"
        ));
    }
    fs::write(dir.path().join("doc/guide.md"), &doc_body).unwrap();
    fs::write(
        dir.path().join("doc/manual.1"),
        "gitignore hidden files traversal\n".repeat(120),
    )
    .unwrap();

    // Create background code so IDF for target terms is realistic (> 1.5).
    let mut bg = String::new();
    for i in 0..25 {
        bg.push_str(&format!(
            "pub fn unrelated_helper_{i}(x: i32) -> i32 {{ x + {i} }}\n"
        ));
    }
    fs::write(dir.path().join("src/bg.rs"), &bg).unwrap();

    // Create actual code functions.
    let mut code = String::new();
    for i in 0..6 {
        code.push_str(&format!(
            "pub fn walker_step_{i}(gitignore: bool, hidden: bool) -> bool {{ let traversal = gitignore && hidden; traversal }}\n"
        ));
    }
    fs::write(dir.path().join("src/walk.rs"), &code).unwrap();

    let cfg = make_config(dir.path());
    let svc = EngineService::new(cfg);
    let canonical = fs::canonicalize(dir.path()).unwrap();
    let snap = svc.indexer.ensure_indexed_sync(&canonical);

    let input = ExploreCodebaseInput {
        workspace_root: dir.path().display().to_string(),
        intent: "Fix bug where hidden files or gitignore rules are ignored during traversal".into(),
        task_type: TaskType::Bugfix,
        scope_hints: vec![],
        keywords_or_symbols: vec![],
        token_budget: 4000,
    };
    let q = QueryNormalizer::new().normalize(&input);
    let cands = CandidateRetriever::new().retrieve(&q, TaskType::Bugfix, &snap, 64);

    let bypasses: Vec<_> = cands.iter().filter(|c| c.body_bypass).collect();
    assert!(
        bypasses.len() <= MAX_BODY_BYPASS,
        "body_bypass must be capped at {MAX_BODY_BYPASS}, got {}",
        bypasses.len()
    );
    assert!(
        !bypasses.is_empty(),
        "expected code functions to qualify for body_bypass"
    );
    for c in &bypasses {
        assert!(
            !matches!(c.block.kind, BlockKind::DocBlock | BlockKind::ConfigBlock),
            "non-code block {} ({:?}) must not bypass coarse pass",
            c.block.symbol_id,
            c.block.kind
        );
    }
}

#[tokio::test]
async fn parent_folder_resolves_to_single_allowed_repo_without_extra_setup() {
    use cx_core::types::WorkspaceOverviewInput;

    let parent = TempDir::new().unwrap();
    let repo = parent.path().join("repo");
    write_file(
        &repo,
        "src/billing.rs",
        "pub fn compute_invoice_total(lines: &[u64]) -> u64 { lines.iter().sum() }\n",
    );
    write_file(
        parent.path(),
        "notes/other.rs",
        "pub fn outside_repo() {}\n",
    );
    let svc = EngineService::new(make_config(&repo));
    let repo_canon = fs::canonicalize(&repo).unwrap();

    let input = |root: &Path| ExploreCodebaseInput {
        intent: "how is the invoice total computed".into(),
        keywords_or_symbols: vec![],
        task_type: TaskType::Explain,
        scope_hints: vec![],
        workspace_root: root.display().to_string(),
        token_budget: 2000,
    };

    let out = svc
        .explore_codebase(None, input(parent.path()))
        .await
        .expect("parent folder of a single allowed repo must not be rejected");
    assert_eq!(
        out.resolved_workspace_root.as_deref(),
        Some(repo_canon.to_str().unwrap())
    );
    assert!(out
        .blocks
        .iter()
        .any(|b| b.symbol_id == "src/billing.rs::compute_invoice_total"));
    assert!(out.blocks.iter().all(|b| !b.file_path.contains("notes/")));

    let resolved = svc
        .resolve_symbol(
            None,
            ResolveSymbolInput {
                workspace_root: parent.path().display().to_string(),
                symbol_id: "src/billing.rs::compute_invoice_total".into(),
                block_hash: None,
                include_content: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        resolved.resolved_workspace_root.as_deref(),
        Some(repo_canon.to_str().unwrap())
    );

    let direct = svc.explore_codebase(None, input(&repo)).await.unwrap();
    assert!(direct.resolved_workspace_root.is_none());

    let overview = svc
        .workspace_overview(
            None,
            WorkspaceOverviewInput {
                workspace_root: parent.path().display().to_string(),
                max_depth: 2,
                max_entries: 10,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        overview.resolved_workspace_root.as_deref(),
        Some(repo_canon.to_str().unwrap())
    );

    // The non-allowed sibling folder stays rejected, with a hint on how to allow it.
    let err = svc
        .explore_codebase(None, input(&parent.path().join("notes")))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "WORKSPACE_NOT_ALLOWED");
    assert!(err.to_string().contains("cx add"), "{err}");
}

fn retrieve_ids(
    root: &Path,
    intent: &str,
    task_type: TaskType,
) -> Vec<cx_engine::retriever::Candidate> {
    use cx_engine::normalizer::QueryNormalizer;
    use cx_engine::retriever::CandidateRetriever;

    let svc = EngineService::new(make_config(root));
    let snap = svc
        .indexer
        .ensure_indexed_sync(&fs::canonicalize(root).unwrap());
    let input = ExploreCodebaseInput {
        workspace_root: root.display().to_string(),
        intent: intent.into(),
        task_type,
        scope_hints: vec![],
        keywords_or_symbols: vec![],
        token_budget: 4000,
    };
    let q = QueryNormalizer::new().normalize(&input);
    CandidateRetriever::new().retrieve(&q, task_type, &snap, 64)
}

#[tokio::test]
async fn usage_queries_promote_real_calls_not_text_mentions() {
    use cx_core::types::Reason;

    let dir = TempDir::new().unwrap();
    write_file(
        dir.path(),
        "src/billing.rs",
        r#"
fn invoice_total() -> u32 { 10 }
fn receipt() -> u32 { invoice_total() }
fn unrelated() -> &'static str { "invoice_total" }
"#,
    );
    let hits = retrieve_ids(
        dir.path(),
        "Find callers of invoice_total",
        TaskType::Explain,
    );
    let related: Vec<_> = hits
        .iter()
        .filter(|h| h.reasons.contains(&Reason::Related))
        .map(|h| h.block.name.as_str())
        .collect();
    assert_eq!(related, ["receipt"]);
    let plain = retrieve_ids(dir.path(), "Explain invoice_total", TaskType::Explain);
    assert!(!plain.iter().any(|h| h.reasons.contains(&Reason::Related)));
}

#[tokio::test]
async fn retrieval_matches_inflected_intent_words_and_intent_identifiers() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let mut bg = String::new();
    for i in 0..30 {
        bg.push_str(&format!(
            "pub fn helper_{i}(x: i32) -> i32 {{ let incoming = x; incoming + {i} }}\n"
        ));
    }
    write_file(root, "src/bg.rs", &bg);
    write_file(
        root,
        "src/router.rs",
        "pub struct Router;\nimpl Router {\n    pub fn dispatch(&self, path: &str) -> bool { path.is_empty() }\n    pub fn register(&self, path: &str) {}\n}\n",
    );
    write_file(
        root,
        "src/encode.rs",
        "pub fn jsonable_encoder(v: &str) -> String { v.to_string() }\npub fn other_encoder(v: &str) -> String { v.to_string() }\n",
    );
    write_file(
        root,
        "docs/encoder.md",
        "# jsonable_encoder\nThe jsonable_encoder converts values.\n",
    );

    // "dispatches"/"registered" only match identifiers through their base forms.
    let cands = retrieve_ids(
        root,
        "Refactor how incoming paths are dispatches and registered",
        TaskType::Refactor,
    );
    let rank = |id: &str| cands.iter().position(|c| c.block.symbol_id == id);
    assert!(
        rank("src/router.rs::Router::dispatch").is_some_and(|r| r < 3),
        "dispatch should rank in the top 3: {:?}",
        cands
            .iter()
            .take(5)
            .map(|c| &c.block.symbol_id)
            .collect::<Vec<_>>()
    );
    assert!(rank("src/router.rs::Router::register").is_some_and(|r| r < 5));

    // An identifier written in the intent pins the matching code block, not the doc section.
    let cands = retrieve_ids(
        root,
        "Fix bug in jsonable_encoder when serializing nested values",
        TaskType::Bugfix,
    );
    let pinned: Vec<_> = cands.iter().filter(|c| c.pinned).collect();
    assert_eq!(pinned.len(), 1, "{pinned:?}");
    assert_eq!(pinned[0].block.symbol_id, "src/encode.rs::jsonable_encoder");
    assert_eq!(cands[0].block.symbol_id, "src/encode.rs::jsonable_encoder");

    // Body-bypass blocks keep their fused-score position instead of jumping ahead, so the
    // degraded fallback ranks by relevance.
    for w in cands.windows(2) {
        assert!(
            (w[0].pinned && !w[1].pinned)
                || (w[0].pinned == w[1].pinned && w[0].rrf_score >= w[1].rrf_score),
            "candidates must be ordered by pinned, then fused score"
        );
    }
}

#[tokio::test]
async fn doc_sections_cannot_crowd_code_out_of_candidates() {
    use cx_core::types::BlockKind;
    use cx_engine::retriever::MAX_DOC_CANDIDATES;

    let dir = TempDir::new().unwrap();
    let root = dir.path();
    for lang in ["en", "de", "fr", "es", "ja", "ko", "pt", "ru", "tr", "zh"] {
        let mut md = String::new();
        for i in 0..4 {
            md.push_str(&format!(
                "## Request handler {i}\nThe request handler validates and serializes the endpoint response.\n\n"
            ));
        }
        write_file(root, &format!("docs/{lang}/handler.md"), &md);
    }
    write_file(
        root,
        "src/routing.rs",
        "pub fn get_request_handler() {}\npub fn serialize_response() {}\n",
    );

    let cands = retrieve_ids(
        root,
        "Refactor how the request handler validates and serializes endpoint responses",
        TaskType::Refactor,
    );
    let docs = cands
        .iter()
        .filter(|c| matches!(c.block.kind, BlockKind::DocBlock))
        .count();
    assert!(docs <= MAX_DOC_CANDIDATES, "{docs} doc candidates");
    for id in [
        "src/routing.rs::get_request_handler",
        "src/routing.rs::serialize_response",
    ] {
        assert!(
            cands.iter().any(|c| c.block.symbol_id == id),
            "{id} missing"
        );
    }
}
