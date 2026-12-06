use clef_core::config::Config;
use clef_core::protocol::{
    mcp_tool_error, HelloParams, HelloResult, JsonRpcRequest, JsonRpcResponse, PROTOCOL_VERSION,
};
use fs2::FileExt;
use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tracing::{info, warn};

/// Stateless stdio <-> Unix-socket MCP bridge (§6.2, §8.5, §9.5).
pub async fn run_mcp_bridge(
    config: &Config,
    config_path: Option<&Path>,
    daemon_bin: Option<&Path>,
    client_name: String,
) -> anyhow::Result<()> {
    let mut stream = connect_and_handshake(config, config_path, daemon_bin, &client_name).await?;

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

        // Forward verbatim; on unexpected socket close, restart daemon and retry once (§8.5).
        match forward_once(&mut stream, trimmed, is_notification).await {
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
                match connect_and_handshake(config, config_path, daemon_bin, &client_name).await {
                    Ok(new_stream) => {
                        stream = new_stream;
                        match forward_once(&mut stream, trimmed, is_notification).await {
                            Ok(Some(resp_line)) => {
                                stdout.write_all(resp_line.as_bytes()).await?;
                                if !resp_line.ends_with('\n') {
                                    stdout.write_all(b"\n").await?;
                                }
                                stdout.flush().await?;
                            }
                            Ok(None) => {}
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

/// Send a single control RPC (`clef/status` or `clef/shutdown`) to the running daemon.
pub async fn send_control_rpc(socket_path: &Path, method: &str) -> anyhow::Result<Value> {
    let mut stream = UnixStream::connect(socket_path).await?;
    let req = JsonRpcRequest {
        jsonrpc: "2.0".to_string(),
        id: Some(json!(1)),
        method: method.to_string(),
        params: json!({}),
    };
    let line = serde_json::to_string(&req)?;
    let resp_line = forward_once(&mut stream, &line, false)
        .await?
        .ok_or_else(|| anyhow::anyhow!("empty response from daemon"))?;
    let resp: JsonRpcResponse = serde_json::from_str(&resp_line)?;
    if let Some(err) = resp.error {
        anyhow::bail!("daemon error {}: {}", err.code, err.message);
    }
    Ok(resp.result.unwrap_or(Value::Null))
}

async fn forward_once(
    stream: &mut UnixStream,
    raw_line: &str,
    is_notification: bool,
) -> anyhow::Result<Option<String>> {
    stream.write_all(raw_line.as_bytes()).await?;
    stream.write_all(b"\n").await?;
    stream.flush().await?;

    if is_notification {
        return Ok(None);
    }

    let mut reader = BufReader::new(stream);
    let mut out = String::new();
    let n = reader.read_line(&mut out).await?;
    if n == 0 {
        anyhow::bail!("daemon closed socket");
    }
    Ok(Some(out))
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
            Some(json!({ "code": "ENGINE_UNAVAILABLE" })),
        )
    };
    let mut line = serde_json::to_string(&resp)?;
    line.push('\n');
    stdout.write_all(line.as_bytes()).await?;
    stdout.flush().await?;
    Ok(())
}

/// Connect to `clef-flashd`, starting it under an exclusive start lock if needed,
/// and verify protocol version via `clef/hello` (§8.5, §9.5).
pub async fn connect_and_handshake(
    config: &Config,
    config_path: Option<&Path>,
    daemon_bin: Option<&Path>,
    client_name: &str,
) -> anyhow::Result<UnixStream> {
    let socket_path = config.resolved_socket_path();
    let lock_path = config.start_lock_path();

    let mut stream = match UnixStream::connect(&socket_path).await {
        Ok(s) => s,
        Err(_) => ensure_daemon_started(&socket_path, &lock_path, config_path, daemon_bin).await?,
    };

    match perform_hello(&mut stream, client_name).await {
        Ok(hello) if hello.protocol_version == PROTOCOL_VERSION => {
            info!(
                session_id = %hello.session_id,
                daemon_version = %hello.daemon_version,
                "connected to clef-flashd"
            );
            Ok(stream)
        }
        Ok(hello) => {
            warn!(
                daemon_proto = hello.protocol_version,
                bridge_proto = PROTOCOL_VERSION,
                "protocol version mismatch; requesting graceful daemon restart"
            );
            let _ = request_shutdown(&mut stream).await;
            drop(stream);
            tokio::time::sleep(Duration::from_millis(150)).await;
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

async fn perform_hello(stream: &mut UnixStream, client_name: &str) -> anyhow::Result<HelloResult> {
    let params = HelloParams {
        protocol_version: PROTOCOL_VERSION,
        bridge_version: env!("CARGO_PKG_VERSION").to_string(),
        client_name: client_name.to_string(),
        pid: std::process::id(),
    };
    let req = JsonRpcRequest {
        jsonrpc: "2.0".to_string(),
        id: Some(json!("clef-hello")),
        method: "clef/hello".to_string(),
        params: serde_json::to_value(params)?,
    };
    let raw = serde_json::to_string(&req)?;
    let resp_line = forward_once(stream, &raw, false)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no hello response"))?;
    let resp: JsonRpcResponse = serde_json::from_str(&resp_line)?;
    if let Some(err) = resp.error {
        anyhow::bail!("hello failed: {}", err.message);
    }
    let res: HelloResult = serde_json::from_value(resp.result.unwrap_or(Value::Null))?;
    Ok(res)
}

async fn request_shutdown(stream: &mut UnixStream) -> anyhow::Result<()> {
    let req = JsonRpcRequest {
        jsonrpc: "2.0".to_string(),
        id: Some(json!("clef-shutdown")),
        method: "clef/shutdown".to_string(),
        params: json!({}),
    };
    let raw = serde_json::to_string(&req)?;
    let _ = forward_once(stream, &raw, false).await;
    Ok(())
}

async fn ensure_daemon_started(
    socket_path: &Path,
    lock_path: &Path,
    config_path: Option<&Path>,
    daemon_bin: Option<&Path>,
) -> anyhow::Result<UnixStream> {
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }

    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(lock_path)?;

    // Acquire exclusive start lock (§8.5).
    lock_file.lock_exclusive()?;

    // Re-check connect after acquiring lock (another bridge may have started it).
    if let Ok(s) = UnixStream::connect(socket_path).await {
        let _ = lock_file.unlock();
        return Ok(s);
    }

    let bin = resolve_daemon_binary(daemon_bin);
    let mut cmd = Command::new(&bin);
    cmd.arg("--socket").arg(socket_path);
    if let Some(cfg_p) = config_path {
        cmd.arg("--config").arg(cfg_p);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    cmd.spawn().map_err(|e| {
        let _ = lock_file.unlock();
        anyhow::anyhow!("failed to spawn {}: {e}", bin.display())
    })?;

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(s) = UnixStream::connect(socket_path).await {
            let _ = lock_file.unlock();
            return Ok(s);
        }
        if Instant::now() >= deadline {
            let _ = lock_file.unlock();
            anyhow::bail!("timed out waiting for clef-flashd socket {}", socket_path.display());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn resolve_daemon_binary(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Ok(exe) = std::env::current_exe() {
        let sibling = exe.with_file_name("clef-flashd");
        if sibling.exists() {
            return sibling;
        }
    }
    PathBuf::from("clef-flashd")
}
