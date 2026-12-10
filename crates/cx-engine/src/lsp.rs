use crate::relevance::ScoredBlock;
use cx_core::config::LspConfig;
use cx_core::security::resolve_confined_path;
use cx_core::types::{Block, BlockKind, Level};
use cx_index::store::WorktreeSnapshot;
use dashmap::{DashMap, DashSet};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, Mutex};
use tracing::{debug, warn};

const MAX_LSP_ENRICH_TARGETS: usize = 2;
const MAX_LSP_RELATED_PER_REQUEST: usize = 6;

/// Maps a workspace-relative file path to its LSP `languageId` if supported.
pub fn language_for_path(rel_path: &str) -> Option<&'static str> {
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())?
        .to_ascii_lowercase();
    match ext.as_str() {
        "rs" => Some("rust"),
        "ts" | "tsx" => Some("typescript"),
        "js" | "jsx" | "mjs" | "cjs" => Some("javascript"),
        "py" | "pyi" => Some("python"),
        "go" => Some("go"),
        "c" | "h" => Some("c"),
        "cpp" | "cc" | "cxx" | "hpp" => Some("cpp"),
        "swift" => Some("swift"),
        _ => None,
    }
}

fn default_command_for_lang(lang: &str) -> Option<Vec<String>> {
    let cmd = match lang {
        "rust" => vec!["rust-analyzer"],
        "typescript" | "javascript" => vec!["typescript-language-server", "--stdio"],
        "python" => vec!["pyright-langserver", "--stdio"],
        "go" => vec!["gopls"],
        "c" | "cpp" => vec!["clangd"],
        "swift" => vec!["sourcekit-lsp"],
        _ => return None,
    };
    Some(cmd.into_iter().map(ToString::to_string).collect())
}

/// Async JSON-RPC (`Content-Length`) client for a single language server process.
pub struct LspClient {
    canonical_root: PathBuf,
    language_id: String,
    stdin: Arc<Mutex<ChildStdin>>,
    child: Mutex<Option<Child>>,
    pending: Arc<DashMap<i64, oneshot::Sender<Value>>>,
    next_id: AtomicI64,
    ready: AtomicBool,
    alive: AtomicBool,
    opened_files: DashSet<String>,
}

impl LspClient {
    pub fn spawn(
        canonical_root: PathBuf,
        language_id: String,
        cmd_parts: &[String],
    ) -> anyhow::Result<Arc<Self>> {
        let Some((program, args)) = cmd_parts.split_first() else {
            anyhow::bail!("empty LSP command");
        };

        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(&canonical_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing LSP stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing LSP stdout"))?;

        let stdin_arc = Arc::new(Mutex::new(stdin));
        let pending: Arc<DashMap<i64, oneshot::Sender<Value>>> = Arc::new(DashMap::new());

        let client = Arc::new(Self {
            canonical_root,
            language_id,
            stdin: Arc::clone(&stdin_arc),
            child: Mutex::new(Some(child)),
            pending: Arc::clone(&pending),
            next_id: AtomicI64::new(1),
            ready: AtomicBool::new(false),
            alive: AtomicBool::new(true),
            opened_files: DashSet::new(),
        });

        let reader_client = Arc::downgrade(&client);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            while let Some(msg) = read_lsp_message(&mut reader).await {
                let Some(c) = reader_client.upgrade() else {
                    break;
                };
                if let Some(id_val) = msg.get("id") {
                    if msg.get("method").is_some() {
                        // Server-initiated request: acknowledge with null result so server never stalls.
                        let ack = json!({
                            "jsonrpc": "2.0",
                            "id": id_val,
                            "result": Value::Null,
                        });
                        let _ = c.write_frame(&ack).await;
                    } else if let Some(id) = id_val.as_i64() {
                        if let Some((_, tx)) = c.pending.remove(&id) {
                            let _ = tx.send(msg);
                        }
                    }
                }
            }
            if let Some(c) = reader_client.upgrade() {
                c.alive.store(false, Ordering::SeqCst);
                c.ready.store(false, Ordering::SeqCst);
                c.pending.clear();
            }
        });

        Ok(client)
    }

    pub fn is_ready(&self) -> bool {
        self.alive.load(Ordering::SeqCst) && self.ready.load(Ordering::SeqCst)
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    async fn write_frame(&self, payload: &Value) -> anyhow::Result<()> {
        let body = serde_json::to_vec(payload)?;
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        let mut guard = self.stdin.lock().await;
        guard.write_all(header.as_bytes()).await?;
        guard.write_all(&body).await?;
        guard.flush().await?;
        Ok(())
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        if !self.is_alive() {
            anyhow::bail!("LSP server not alive");
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.insert(id, tx);

        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(e) = self.write_frame(&req).await {
            self.pending.remove(&id);
            return Err(e);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(msg)) => {
                if let Some(err) = msg.get("error") {
                    anyhow::bail!("LSP error: {err}");
                }
                Ok(msg.get("result").cloned().unwrap_or(Value::Null))
            }
            Ok(Err(_)) => anyhow::bail!("LSP channel closed"),
            Err(_) => {
                self.pending.remove(&id);
                anyhow::bail!("LSP request {method} timed out");
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> anyhow::Result<()> {
        if !self.is_alive() {
            return Ok(());
        }
        let note = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.write_frame(&note).await
    }

    pub async fn initialize(&self) -> anyhow::Result<()> {
        let root_uri = path_to_file_uri(&self.canonical_root);
        let params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "capabilities": {
                "textDocument": {
                    "references": {},
                    "implementation": {},
                    "definition": {}
                }
            }
        });
        let _ = self
            .request("initialize", params, Duration::from_secs(15))
            .await?;
        self.notify("initialized", json!({})).await?;
        self.ready.store(true, Ordering::SeqCst);
        debug!(
            lang = %self.language_id,
            root = %self.canonical_root.display(),
            "LSP server initialized"
        );
        Ok(())
    }

    pub async fn ensure_file_opened(&self, rel_path: &str) -> anyhow::Result<()> {
        if self.opened_files.contains(rel_path) {
            return Ok(());
        }
        let resolved = resolve_confined_path(&self.canonical_root, rel_path)?;
        let text = tokio::fs::read_to_string(&resolved).await?;
        let uri = path_to_file_uri(&resolved);
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": self.language_id,
                    "version": 1,
                    "text": text
                }
            }),
        )
        .await?;
        self.opened_files.insert(rel_path.to_string());
        Ok(())
    }

    pub async fn references(
        &self,
        rel_path: &str,
        line_0: usize,
        col_0: usize,
        timeout: Duration,
    ) -> anyhow::Result<Vec<(String, usize)>> {
        if !self.is_ready() {
            return Ok(Vec::new());
        }
        self.ensure_file_opened(rel_path).await?;
        let resolved = resolve_confined_path(&self.canonical_root, rel_path)?;
        let uri = path_to_file_uri(&resolved);
        let res = self
            .request(
                "textDocument/references",
                json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": line_0, "character": col_0 },
                    "context": { "includeDeclaration": false }
                }),
                timeout,
            )
            .await?;
        Ok(parse_locations(&self.canonical_root, &res))
    }

    pub async fn implementations(
        &self,
        rel_path: &str,
        line_0: usize,
        col_0: usize,
        timeout: Duration,
    ) -> anyhow::Result<Vec<(String, usize)>> {
        if !self.is_ready() {
            return Ok(Vec::new());
        }
        self.ensure_file_opened(rel_path).await?;
        let resolved = resolve_confined_path(&self.canonical_root, rel_path)?;
        let uri = path_to_file_uri(&resolved);
        let res = self
            .request(
                "textDocument/implementation",
                json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": line_0, "character": col_0 }
                }),
                timeout,
            )
            .await?;
        Ok(parse_locations(&self.canonical_root, &res))
    }

    pub async fn shutdown(&self) {
        if self.is_alive() {
            let _ = self
                .request("shutdown", Value::Null, Duration::from_millis(500))
                .await;
            let _ = self.notify("exit", Value::Null).await;
        }
        self.alive.store(false, Ordering::SeqCst);
        self.ready.store(false, Ordering::SeqCst);
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

/// Manages per-(workspace, language) LSP servers with non-blocking startup and strict timeouts.
pub struct LspManager {
    config: parking_lot::RwLock<LspConfig>,
    clients: DashMap<(PathBuf, String), Arc<LspClient>>,
    unavailable: DashSet<(PathBuf, String)>,
}

impl LspManager {
    pub fn new(config: LspConfig) -> Self {
        Self {
            config: parking_lot::RwLock::new(config),
            clients: DashMap::new(),
            unavailable: DashSet::new(),
        }
    }

    /// Replace LSP settings at runtime; servers that failed before are retried.
    pub fn set_config(&self, config: LspConfig) {
        *self.config.write() = config;
        self.unavailable.clear();
    }

    pub fn active_server_count(&self) -> usize {
        self.clients.iter().filter(|e| e.value().is_alive()).count()
    }

    /// Lazily start an LSP server for `(canonical_root, lang)` in the background.
    pub fn ensure_started(&self, canonical_root: &Path, lang: &str) -> Option<Arc<LspClient>> {
        if !self.config.read().enabled {
            return None;
        }
        let key = (canonical_root.to_path_buf(), lang.to_string());
        if let Some(existing) = self.clients.get(&key) {
            if existing.is_alive() {
                return Some(Arc::clone(existing.value()));
            }
            drop(existing);
            self.clients.remove(&key);
        }
        if self.unavailable.contains(&key) {
            return None;
        }

        let cmd_parts = self
            .config
            .read()
            .servers
            .get(lang)
            .cloned()
            .or_else(|| default_command_for_lang(lang))?;

        match LspClient::spawn(canonical_root.to_path_buf(), lang.to_string(), &cmd_parts) {
            Ok(client) => {
                self.clients.insert(key.clone(), Arc::clone(&client));
                let init_client = Arc::clone(&client);
                let unavail = self.unavailable.clone();
                let clients = self.clients.clone();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        if let Err(e) = init_client.initialize().await {
                            warn!(error = %e, lang = %init_client.language_id, "LSP initialize failed");
                            unavail.insert(key.clone());
                            clients.remove(&key);
                            init_client.shutdown().await;
                        }
                    });
                }
                Some(client)
            }
            Err(e) => {
                debug!(error = %e, lang, "LSP server binary unavailable; skipping");
                self.unavailable.insert(key);
                None
            }
        }
    }

    /// Enrich top `Level::Full` blocks with LSP references/implementations within `remaining`.
    pub async fn enrich_blocks(
        &self,
        canonical_root: &Path,
        snapshot: &WorktreeSnapshot,
        scored: &[ScoredBlock],
        remaining: Duration,
    ) -> Vec<(Block, String)> {
        let (enabled, timeout_ms) = {
            let cfg = self.config.read();
            (cfg.enabled, cfg.request_timeout_ms)
        };
        if !enabled || remaining <= Duration::from_millis(200) {
            return Vec::new();
        }

        let per_req_timeout = Duration::from_millis(timeout_ms.max(100)).min(remaining / 3);
        if per_req_timeout.is_zero() {
            return Vec::new();
        }

        let mut out: Vec<(Block, String)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        for sb in scored
            .iter()
            .filter(|s| s.level == Level::Full)
            .take(MAX_LSP_ENRICH_TARGETS)
        {
            let Some(lang) = language_for_path(&sb.block.file_path) else {
                continue;
            };
            let Some(client) = self.ensure_started(canonical_root, lang) else {
                continue;
            };
            if !client.is_ready() {
                continue;
            }
            let Some((line_0, col_0)) = find_symbol_position(&sb.block) else {
                continue;
            };

            let mut locs = client
                .references(&sb.block.file_path, line_0, col_0, per_req_timeout)
                .await
                .unwrap_or_default();

            if matches!(sb.block.kind, BlockKind::Trait | BlockKind::Interface) {
                if let Ok(impls) = client
                    .implementations(&sb.block.file_path, line_0, col_0, per_req_timeout)
                    .await
                {
                    locs.extend(impls);
                }
            }

            for (rel_path, line_1) in locs {
                if let Some(enclosing) = find_enclosing_block(snapshot, &rel_path, line_1) {
                    if enclosing.symbol_id != sb.block.symbol_id
                        && seen.insert(enclosing.symbol_id.clone())
                    {
                        out.push((enclosing.clone(), sb.block.symbol_id.clone()));
                        if out.len() >= MAX_LSP_RELATED_PER_REQUEST {
                            return out;
                        }
                    }
                }
            }
        }

        out
    }

    pub async fn evict_workspace(&self, canonical_root: &Path) {
        let keys: Vec<(PathBuf, String)> = self
            .clients
            .iter()
            .filter(|e| e.key().0 == canonical_root)
            .map(|e| e.key().clone())
            .collect();
        for k in keys {
            if let Some((_, client)) = self.clients.remove(&k) {
                client.shutdown().await;
            }
        }
    }

    pub async fn shutdown_all(&self) {
        let keys: Vec<(PathBuf, String)> = self.clients.iter().map(|e| e.key().clone()).collect();
        for k in keys {
            if let Some((_, client)) = self.clients.remove(&k) {
                client.shutdown().await;
            }
        }
    }
}

async fn read_lsp_message<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> Option<Value> {
    let mut content_length: Option<usize> = None;
    let mut header_line = String::new();

    loop {
        header_line.clear();
        let n = reader.read_line(&mut header_line).await.ok()?;
        if n == 0 {
            return None;
        }
        let trimmed = header_line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse::<usize>().ok();
            }
        }
    }

    let len = content_length?;
    if len == 0 || len > 16 * 1024 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await.ok()?;
    serde_json::from_slice(&buf).ok()
}

fn find_symbol_position(block: &Block) -> Option<(usize, usize)> {
    let start_line_1 = block.line_range[0].max(1);
    for (offset, line) in block.body.lines().take(4).enumerate() {
        if let Some(byte_col) = line.find(&block.name) {
            let char_col = line[..byte_col].chars().count();
            return Some((start_line_1 - 1 + offset, char_col));
        }
    }
    None
}

fn find_enclosing_block<'a>(
    snapshot: &'a WorktreeSnapshot,
    rel_path: &str,
    line_1: usize,
) -> Option<&'a Block> {
    let syms = snapshot.file_to_symbols.get(rel_path)?;
    let mut best: Option<&Block> = None;
    let mut best_span = usize::MAX;
    for sym_id in syms {
        if let Some(b) = snapshot.block(sym_id) {
            if line_1 >= b.line_range[0] && line_1 <= b.line_range[1] {
                let span = b.line_range[1].saturating_sub(b.line_range[0]);
                if span < best_span {
                    best_span = span;
                    best = Some(b);
                }
            }
        }
    }
    best
}

fn path_to_file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let encoded = raw.replace(' ', "%20");
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

fn file_uri_to_rel_path(canonical_root: &Path, uri: &str) -> Option<String> {
    let raw_path = uri.strip_prefix("file://")?.replace("%20", " ");
    let p = Path::new(&raw_path);
    let rel = p.strip_prefix(canonical_root).ok()?;
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    resolve_confined_path(canonical_root, &rel_str).ok()?;
    Some(rel_str)
}

fn parse_locations(canonical_root: &Path, result: &Value) -> Vec<(String, usize)> {
    let items: Vec<&Value> = if let Some(arr) = result.as_array() {
        arr.iter().collect()
    } else if result.is_object() {
        vec![result]
    } else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for item in items {
        let uri = item
            .get("uri")
            .or_else(|| item.get("targetUri"))
            .and_then(|v| v.as_str());
        let line_0 = item
            .get("range")
            .or_else(|| item.get("targetSelectionRange"))
            .or_else(|| item.get("targetRange"))
            .and_then(|r| r.get("start"))
            .and_then(|s| s.get("line"))
            .and_then(|l| l.as_u64());

        if let (Some(u), Some(l0)) = (uri, line_0) {
            if let Some(rel) = file_uri_to_rel_path(canonical_root, u) {
                out.push((rel, (l0 as usize) + 1));
            }
        }
    }
    out
}
