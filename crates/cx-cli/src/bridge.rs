use cx_core::config::Config;
use cx_core::protocol::{
    mcp_tool_error, HelloParams, HelloResult, JsonRpcRequest, JsonRpcResponse, PROTOCOL_VERSION,
};
use fs2::FileExt;
use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tracing::{info, warn};

struct DaemonConn {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl DaemonConn {
    fn from_stream(stream: UnixStream) -> Self {
        let (rh, wh) = stream.into_split();
        Self {
            reader: BufReader::new(rh),
            writer: wh,
        }
    }

    async fn forward_once(
        &mut self,
        raw_line: &str,
        is_notification: bool,
    ) -> anyhow::Result<Option<String>> {
        self.writer.write_all(raw_line.as_bytes()).await?;
        self.writer.write_all(b"\n").await?;
        self.writer.flush().await?;

        if is_notification {
            return Ok(None);
        }

        let mut out = String::new();
        let n = self.reader.read_line(&mut out).await?;
        if n == 0 {
            anyhow::bail!("daemon closed socket");
        }
        Ok(Some(out))
    }
}

/// Stateless stdio <-> Unix-socket MCP bridge (§6.2, §8.5, §9.5).
pub async fn run_mcp_bridge(
    config: &Config,
    config_path: Option<&Path>,
    daemon_bin: Option<&Path>,
    client_name: String,
) -> anyhow::Result<()> {
    let mut conn: Option<DaemonConn> = match connect_and_handshake(
        config,
        config_path,
        daemon_bin,
        &client_name,
    )
    .await
    {
        Ok(c) => Some(c),
        Err(e) => {
            warn!(error = %e, "initial cxd connection failed; bridge staying alive with ENGINE_UNAVAILABLE fallback");
            None
        }
    };

    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut stdin_reader = BufReader::new(stdin);
    let mut in_line = String::new();

    loop {
        in_line.clear();
        let n = stdin_reader.read_line(&mut in_line).await?;
        if n == 0 {
            break;
        }
        let trimmed = in_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let parsed: Option<JsonRpcRequest> = serde_json::from_str(trimmed).ok();
        let is_notification = parsed.as_ref().map(|r| r.id.is_none()).unwrap_or(false);

        if conn.is_none() {
            match connect_and_handshake(config, config_path, daemon_bin, &client_name).await {
                Ok(c) => conn = Some(c),
                Err(e) => {
                    emit_engine_unavailable(&mut stdout, parsed.as_ref(), &e.to_string()).await?;
                    continue;
                }
            }
        }

        // Forward verbatim; on unexpected socket close, restart daemon and retry once (§8.5).
        let first_res = conn
            .as_mut()
            .expect("conn is Some")
            .forward_once(trimmed, is_notification)
            .await;

        match first_res {
            Ok(Some(resp_line)) => {
                stdout.write_all(resp_line.as_bytes()).await?;
                if !resp_line.ends_with('\n') {
                    stdout.write_all(b"\n").await?;
                }
                stdout.flush().await?;
            }
            Ok(None) => {}
            Err(e) => {
                warn!(error = %e, "daemon connection lost; attempting restart and single retry");
                conn = None;
                match connect_and_handshake(config, config_path, daemon_bin, &client_name).await {
                    Ok(mut new_conn) => {
                        match new_conn.forward_once(trimmed, is_notification).await {
                            Ok(Some(resp_line)) => {
                                stdout.write_all(resp_line.as_bytes()).await?;
                                if !resp_line.ends_with('\n') {
                                    stdout.write_all(b"\n").await?;
                                }
                                stdout.flush().await?;
                                conn = Some(new_conn);
                            }
                            Ok(None) => {
                                conn = Some(new_conn);
                            }
                            Err(retry_err) => {
                                emit_engine_unavailable(
                                    &mut stdout,
                                    parsed.as_ref(),
                                    &retry_err.to_string(),
                                )
                                .await?;
                            }
                        }
                    }
                    Err(start_err) => {
                        emit_engine_unavailable(
                            &mut stdout,
                            parsed.as_ref(),
                            &start_err.to_string(),
                        )
                        .await?;
                    }
                }
            }
        }
    }

    Ok(())
}

/// Send a single control RPC (`cx/status` or `cx/shutdown`) to the running daemon.
pub async fn send_control_rpc(socket_path: &Path, method: &str) -> anyhow::Result<Value> {
    let stream = UnixStream::connect(socket_path).await?;
    let mut conn = DaemonConn::from_stream(stream);
    let req = JsonRpcRequest {
        jsonrpc: "2.0".to_string(),
        id: Some(json!(1)),
        method: method.to_string(),
        params: json!({}),
    };
    let line = serde_json::to_string(&req)?;
    let resp_line = conn
        .forward_once(&line, false)
        .await?
        .ok_or_else(|| anyhow::anyhow!("empty response from daemon"))?;
    let resp: JsonRpcResponse = serde_json::from_str(&resp_line)?;
    if let Some(err) = resp.error {
        anyhow::bail!("daemon error {}: {}", err.code, err.message);
    }
    Ok(resp.result.unwrap_or(Value::Null))
}

async fn emit_engine_unavailable<W: AsyncWriteExt + Unpin>(
    stdout: &mut W,
    req: Option<&JsonRpcRequest>,
    detail: &str,
) -> anyhow::Result<()> {
    let Some(r) = req else {
        return Ok(());
    };
    let Some(id) = r.id.clone() else {
        return Ok(());
    };

    let resp = if r.method == "tools/call" {
        JsonRpcResponse::ok(id, mcp_tool_error("ENGINE_UNAVAILABLE", detail))
    } else {
        JsonRpcResponse::err(
            id,
            -32000,
            format!("ENGINE_UNAVAILABLE: {detail}"),
            Some(json!({
                "code": "ENGINE_UNAVAILABLE",
                "suggestion": cx_core::protocol::error_suggestion("ENGINE_UNAVAILABLE")
            })),
        )
    };
    let mut line = serde_json::to_string(&resp)?;
    line.push('\n');
    stdout.write_all(line.as_bytes()).await?;
    stdout.flush().await?;
    Ok(())
}

/// Connect to `cxd`, starting it under an exclusive start lock if needed,
/// and verify protocol version via `cx/hello` (§8.5, §9.5).
async fn connect_and_handshake(
    config: &Config,
    config_path: Option<&Path>,
    daemon_bin: Option<&Path>,
    client_name: &str,
) -> anyhow::Result<DaemonConn> {
    let socket_path = config.resolved_socket_path();
    let lock_path = config.start_lock_path();

    let mut conn = match UnixStream::connect(&socket_path).await {
        Ok(s) => DaemonConn::from_stream(s),
        Err(_) => ensure_daemon_started(&socket_path, &lock_path, config_path, daemon_bin).await?,
    };

    match perform_hello(&mut conn, client_name).await {
        Ok(hello) if hello.protocol_version == PROTOCOL_VERSION => {
            info!(
                session_id = %hello.session_id,
                daemon_version = %hello.daemon_version,
                "connected to cxd"
            );
            Ok(conn)
        }
        Ok(hello) => {
            warn!(
                daemon_proto = hello.protocol_version,
                bridge_proto = PROTOCOL_VERSION,
                "protocol version mismatch; requesting graceful daemon restart"
            );
            let _ = request_shutdown(&mut conn).await;
            drop(conn);
            let wait_deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < wait_deadline {
                if UnixStream::connect(&socket_path).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let mut restarted =
                ensure_daemon_started(&socket_path, &lock_path, config_path, daemon_bin).await?;
            let hello2 = perform_hello(&mut restarted, client_name).await?;
            if hello2.protocol_version != PROTOCOL_VERSION {
                anyhow::bail!(
                    "daemon protocol mismatch persists ({} != {})",
                    hello2.protocol_version,
                    PROTOCOL_VERSION
                );
            }
            Ok(restarted)
        }
        Err(e) => Err(e),
    }
}

async fn perform_hello(conn: &mut DaemonConn, client_name: &str) -> anyhow::Result<HelloResult> {
    let params = HelloParams {
        protocol_version: PROTOCOL_VERSION,
        bridge_version: env!("CARGO_PKG_VERSION").to_string(),
        client_name: client_name.to_string(),
        pid: std::process::id(),
    };
    let req = JsonRpcRequest {
        jsonrpc: "2.0".to_string(),
        id: Some(json!("cx-hello")),
        method: "cx/hello".to_string(),
        params: serde_json::to_value(params)?,
    };
    let raw = serde_json::to_string(&req)?;
    let resp_line = conn
        .forward_once(&raw, false)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no hello response"))?;
    let resp: JsonRpcResponse = serde_json::from_str(&resp_line)?;
    if let Some(err) = resp.error {
        anyhow::bail!("hello failed: {}", err.message);
    }
    let res: HelloResult = serde_json::from_value(resp.result.unwrap_or(Value::Null))?;
    Ok(res)
}

async fn request_shutdown(conn: &mut DaemonConn) -> anyhow::Result<()> {
    let req = JsonRpcRequest {
        jsonrpc: "2.0".to_string(),
        id: Some(json!("cx-shutdown")),
        method: "cx/shutdown".to_string(),
        params: json!({}),
    };
    let raw = serde_json::to_string(&req)?;
    let _ = conn.forward_once(&raw, false).await;
    Ok(())
}

async fn ensure_daemon_started(
    socket_path: &Path,
    lock_path: &Path,
    config_path: Option<&Path>,
    daemon_bin: Option<&Path>,
) -> anyhow::Result<DaemonConn> {
    if let Some(parent) = lock_path.parent() {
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

    let lock_path_owned = lock_path.to_path_buf();
    let lock_file = tokio::task::spawn_blocking(move || -> anyhow::Result<std::fs::File> {
        let f = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path_owned)?;
        f.lock_exclusive()?;
        Ok(f)
    })
    .await??;

    // Re-check connect after acquiring lock (another bridge may have started it).
    if let Ok(s) = UnixStream::connect(socket_path).await {
        let _ = lock_file.unlock();
        return Ok(DaemonConn::from_stream(s));
    }

    let bin = resolve_daemon_binary(daemon_bin);
    let mut cmd = Command::new(&bin);
    cmd.arg("--socket").arg(socket_path);
    if let Some(cfg_p) = config_path {
        cmd.arg("--config").arg(cfg_p);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);

    cmd.spawn().map_err(|e| {
        let _ = lock_file.unlock();
        anyhow::anyhow!("failed to spawn {}: {e}", bin.display())
    })?;

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(s) = UnixStream::connect(socket_path).await {
            let _ = lock_file.unlock();
            return Ok(DaemonConn::from_stream(s));
        }
        if Instant::now() >= deadline {
            let _ = lock_file.unlock();
            anyhow::bail!("timed out waiting for cxd socket {}", socket_path.display());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn resolve_daemon_binary(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Ok(exe) = std::env::current_exe() {
        let sibling = exe.with_file_name("cxd");
        if sibling.exists() {
            return sibling;
        }
    }
    PathBuf::from("cxd")
}
