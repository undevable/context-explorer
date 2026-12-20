use cx_core::protocol::{
    mcp_tool_error, mcp_tool_ok, mcp_tools_list, HelloParams, HelloResult, JsonRpcRequest,
    JsonRpcResponse, MCP_PROTOCOL_VERSION, PROTOCOL_VERSION,
};
use cx_core::types::{
    DegradedReason, ExploreCodebaseInput, ResolveStatus, ResolveSymbolInput, WorkspaceOverviewInput,
};
use cx_engine::scheduler::EngineService;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;
use tracing::{error, info, warn};

use crate::reload::ConfigWatcher;

const CONFIG_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Run `cxd` bound to `socket_path` until shutdown or idle exit (§8.5, §11.1).
pub async fn run_daemon(
    service: Arc<EngineService>,
    socket_path: PathBuf,
    shutdown_notify: Arc<Notify>,
) -> anyhow::Result<()> {
    run_daemon_with_config(service, socket_path, shutdown_notify, None).await
}

/// Like [`run_daemon`], additionally hot-reloading config changes from `watcher`
/// (polled every second and on demand via `cx/reload`).
pub async fn run_daemon_with_config(
    service: Arc<EngineService>,
    socket_path: PathBuf,
    shutdown_notify: Arc<Notify>,
    watcher: Option<Arc<ConfigWatcher>>,
) -> anyhow::Result<()> {
    prepare_socket_dir(&socket_path)?;
    if socket_path.exists() {
        if UnixStream::connect(&socket_path).await.is_ok() {
            anyhow::bail!(
                "another cxd instance is already listening on {}",
                socket_path.display()
            );
        }
        let _ = std::fs::remove_file(&socket_path);
    }

    let listener = UnixListener::bind(&socket_path)?;
    std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;

    info!(socket = %socket_path.display(), "cxd listening");

    // Background housekeeping: evict idle worktrees and exit on daemon idle timeout (§6.2, §10).
    let house_service = Arc::clone(&service);
    let house_shutdown = Arc::clone(&shutdown_notify);
    let house_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(15));
        loop {
            interval.tick().await;
            let evicted = house_service.evict_idle_worktrees();
            if evicted > 0 {
                info!(evicted, "evicted idle worktrees");
            }
            if house_service.should_idle_exit() {
                info!("no connected sessions past idle_exit; shutting down daemon");
                house_shutdown.notify_one();
                break;
            }
        }
    });

    let reload_task = watcher.clone().map(|w| {
        let svc = Arc::clone(&service);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(CONFIG_POLL_INTERVAL);
            loop {
                interval.tick().await;
                match w.poll(&svc) {
                    Some(Err(e)) => {
                        warn!(error = %e, path = %w.path().display(), "config change rejected; keeping previous config")
                    }
                    Some(Ok(report)) if !report.restart_required.is_empty() => {
                        warn!(keys = ?report.restart_required, "config keys changed that need a cxd restart")
                    }
                    _ => {}
                }
            }
        })
    });

    let my_uid = unsafe { libc::geteuid() };
    let mut active_conns: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();

    loop {
        tokio::select! {
            _ = shutdown_notify.notified() => {
                info!("shutdown signal received; draining active connections");
                break;
            }
            Some(_) = active_conns.join_next(), if !active_conns.is_empty() => {}
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _addr)) => {
                        // Peer UID check (§11.1: getpeereid / SO_PEERCRED).
                        match stream.peer_cred() {
                            Ok(cred) if cred.uid() == my_uid => {}
                            Ok(cred) => {
                                warn!(peer_uid = cred.uid(), expected_uid = my_uid, "rejecting peer with mismatched UID");
                                continue;
                            }
                            Err(e) => {
                                warn!(error = %e, "failed to verify peer UID; rejecting connection");
                                continue;
                            }
                        }

                        let svc = Arc::clone(&service);
                        let sd = Arc::clone(&shutdown_notify);
                        let w = watcher.clone();
                        active_conns.spawn(async move {
                            if let Err(e) = handle_connection(stream, svc, sd, w).await {
                                warn!(error = %e, "connection closed with error");
                            }
                        });
                    }
                    Err(e) => {
                        error!(error = %e, "socket accept failed");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }

    house_task.abort();
    if let Some(t) = reload_task {
        t.abort();
    }
    let _ = std::fs::remove_file(&socket_path);
    let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !active_conns.is_empty() {
        match tokio::time::timeout_at(drain_deadline, active_conns.join_next()).await {
            Ok(Some(_)) => {}
            _ => {
                active_conns.abort_all();
                break;
            }
        }
    }
    service.lsp.shutdown_all().await;
    Ok(())
}

fn prepare_socket_dir(socket_path: &Path) -> anyhow::Result<()> {
    if let Some(parent) = socket_path.parent() {
        let existed = parent.exists();
        std::fs::create_dir_all(parent)?;
        let is_dedicated = parent
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.starts_with("cx-") || n == "sock")
            .unwrap_or(false);
        if !existed || is_dedicated {
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

async fn handle_connection(
    stream: UnixStream,
    service: Arc<EngineService>,
    shutdown_notify: Arc<Notify>,
    watcher: Option<Arc<ConfigWatcher>>,
) -> anyhow::Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let mut session_id: Option<String> = None;

    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: JsonRpcRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                let resp =
                    JsonRpcResponse::err(Value::Null, -32700, format!("parse error: {e}"), None);
                write_json_line(&mut write_half, &resp).await?;
                continue;
            }
        };

        // Notifications have no `id` and expect no response.
        let Some(id) = req.id.clone() else {
            if req.method == "notifications/initialized" {
                continue;
            }
            continue;
        };

        let resp = match req.method.as_str() {
            "cx/hello" => match serde_json::from_value::<HelloParams>(req.params) {
                Ok(hello) => {
                    if let Some(old_sid) = session_id.take() {
                        service.unregister_session(&old_sid);
                    }
                    let sid = service.register_session(hello.client_name, hello.pid);
                    session_id = Some(sid.clone());
                    let result = HelloResult {
                        protocol_version: PROTOCOL_VERSION,
                        daemon_version: env!("CARGO_PKG_VERSION").to_string(),
                        session_id: sid,
                    };
                    JsonRpcResponse::ok(id, serde_json::to_value(result).unwrap())
                }
                Err(e) => JsonRpcResponse::err(id, -32602, format!("invalid hello: {e}"), None),
            },
            "cx/shutdown" => {
                shutdown_notify.notify_one();
                let resp = JsonRpcResponse::ok(id, json!({ "shutting_down": true }));
                write_json_line(&mut write_half, &resp).await?;
                break;
            }
            "cx/reload" => match &watcher {
                Some(w) => match w.reload(&service) {
                    Ok(report) => JsonRpcResponse::ok(
                        id,
                        json!({
                            "config_path": w.path(),
                            "changed": report.changed,
                            "restart_required": report.restart_required,
                        }),
                    ),
                    Err(e) => JsonRpcResponse::err(id, -32602, format!("{e:#}"), None),
                },
                None => JsonRpcResponse::err(
                    id,
                    -32601,
                    "config hot reload is not enabled for this daemon",
                    None,
                ),
            },
            "cx/status" => {
                let status = json!({
                    "protocol_version": PROTOCOL_VERSION,
                    "daemon_version": env!("CARGO_PKG_VERSION"),
                    "config_path": watcher.as_ref().map(|w| w.path()),
                    "workspaces": service.config().workspaces.allow.clone(),
                    "sessions": service.session_count(),
                    "worktrees": service.indexer.store().worktree_count(),
                    "restored_indexes": service.indexer.restored_indexes(),
                    "lsp_servers": service.lsp.active_server_count(),
                    "metrics": service.metrics.snapshot(),
                });
                JsonRpcResponse::ok(id, status)
            }
            "initialize" => JsonRpcResponse::ok(
                id,
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "cxd",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            ),
            "ping" => JsonRpcResponse::ok(id, json!({})),
            "tools/list" => JsonRpcResponse::ok(id, mcp_tools_list()),
            "tools/call" => handle_tool_call(id, req.params, session_id.as_deref(), &service).await,
            other => JsonRpcResponse::err(id, -32601, format!("method not found: {other}"), None),
        };

        write_json_line(&mut write_half, &resp).await?;
    }

    if let Some(sid) = session_id {
        service.unregister_session(&sid);
    }
    Ok(())
}

async fn handle_tool_call(
    id: Value,
    params: Value,
    session_id: Option<&str>,
    service: &EngineService,
) -> JsonRpcResponse {
    let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    match tool_name {
        "explore_codebase" => match serde_json::from_value::<ExploreCodebaseInput>(arguments) {
            Ok(input) => match service.explore_codebase(session_id, input).await {
                Ok(out) => {
                    let suggestion = match out.stats.degraded_reason {
                        Some(DegradedReason::ModelUnavailable) => Some("Use the retrieval results now. Check `cx config get model.backend` and model availability before retrying."),
                        Some(DegradedReason::ModelLoading | DegradedReason::IndexWarming) => Some("Use the available results and retry once after warm-up."),
                        Some(DegradedReason::QueueTimeout) => Some("Use the available results. Send the next request sequentially instead of in parallel."),
                        Some(DegradedReason::Deadline) => Some("Use the available results. Retry with a narrower workspace or check `cx config get limits.deadline_ms`."),
                        None if out.blocks.is_empty() => Some("Retry with exact identifiers in keywords_or_symbols or use workspace_overview to choose a scope."),
                        None => None,
                    };
                    let mut val = serde_json::to_value(out).unwrap_or_else(|_| json!({}));
                    if let Some(hint) = suggestion {
                        val["suggestion"] = json!(hint);
                    }
                    JsonRpcResponse::ok(id, mcp_tool_ok(&val))
                }
                Err(err) => JsonRpcResponse::ok(id, mcp_tool_error(err.code(), &err.to_string())),
            },
            Err(e) => JsonRpcResponse::ok(
                id,
                mcp_tool_error(
                    "INVALID_INPUT",
                    &format!("invalid explore_codebase arguments: {e}"),
                ),
            ),
        },
        "resolve_symbol" => match serde_json::from_value::<ResolveSymbolInput>(arguments) {
            Ok(input) => match service.resolve_symbol(session_id, input).await {
                Ok(out) => {
                    let status = out.status;
                    let mut val = serde_json::to_value(out).unwrap_or_else(|_| json!({}));
                    match status {
                        ResolveStatus::Ambiguous => val["suggestion"] = json!("Compare candidates by path and line range. Call resolve_symbol with the chosen symbol_id before editing."),
                        ResolveStatus::Deleted => val["suggestion"] = json!("Run explore_codebase with the previous symbol name in keywords_or_symbols to find its replacement."),
                        _ => {}
                    }
                    JsonRpcResponse::ok(id, mcp_tool_ok(&val))
                }
                Err(err) => JsonRpcResponse::ok(id, mcp_tool_error(err.code(), &err.to_string())),
            },
            Err(e) => JsonRpcResponse::ok(
                id,
                mcp_tool_error(
                    "INVALID_INPUT",
                    &format!("invalid resolve_symbol arguments: {e}"),
                ),
            ),
        },
        "workspace_overview" => match serde_json::from_value::<WorkspaceOverviewInput>(arguments) {
            Ok(input) => match service.workspace_overview(session_id, input).await {
                Ok(out) => {
                    let val = serde_json::to_value(out).unwrap_or_else(|_| json!({}));
                    JsonRpcResponse::ok(id, mcp_tool_ok(&val))
                }
                Err(err) => JsonRpcResponse::ok(id, mcp_tool_error(err.code(), &err.to_string())),
            },
            Err(e) => JsonRpcResponse::ok(
                id,
                mcp_tool_error(
                    "INVALID_INPUT",
                    &format!("invalid workspace_overview arguments: {e}"),
                ),
            ),
        },
        other => JsonRpcResponse::ok(
            id,
            mcp_tool_error("INVALID_INPUT", &format!("unknown tool: {other}")),
        ),
    }
}

async fn write_json_line<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    resp: &JsonRpcResponse,
) -> anyhow::Result<()> {
    let mut buf = serde_json::to_string(resp)?;
    buf.push('\n');
    writer.write_all(buf.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}
