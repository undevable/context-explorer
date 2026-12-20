use cx_core::config::{Config, ModelBackend};
use cx_core::protocol::{JsonRpcResponse, PROTOCOL_VERSION};
use cx_daemon::server::run_daemon;
use cx_engine::scheduler::EngineService;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::Notify;

async fn rpc_call(
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    payload: serde_json::Value,
) -> JsonRpcResponse {
    let mut s = serde_json::to_string(&payload).unwrap();
    s.push('\n');
    writer.write_all(s.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();

    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    serde_json::from_str(&line).unwrap()
}

#[tokio::test]
async fn daemon_unix_socket_permissions_handshake_and_mcp_tools_roundtrip() {
    let ws = TempDir::new().unwrap();
    std::fs::create_dir_all(ws.path().join("src")).unwrap();
    std::fs::write(
        ws.path().join("src/lib.rs"),
        "pub fn greet_user(name: &str) -> String { format!(\"hello {name}\") }\n",
    )
    .unwrap();

    let run_dir = TempDir::new().unwrap();
    let sock_dir = run_dir.path().join("sock");
    let sock_path = sock_dir.join("cxd.sock");

    let mut cfg = Config::default();
    cfg.daemon.socket = sock_path.display().to_string();
    cfg.workspaces.allow = vec![ws.path().to_path_buf()];
    cfg.model.backend = ModelBackend::Mock;
    cfg.model.warmup_on_start = false;

    let svc = Arc::new(EngineService::new(cfg));
    let shutdown = Arc::new(Notify::new());

    let daemon_sock = sock_path.clone();
    let daemon_sd = Arc::clone(&shutdown);
    let daemon_task = tokio::spawn(async move {
        run_daemon(svc, daemon_sock, daemon_sd).await.unwrap();
    });

    // Wait for socket to appear.
    for _ in 0..50 {
        if sock_path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Verify security permissions: 0700 dir, 0600 socket (§11.1).
    let dir_mode = std::fs::metadata(&sock_dir).unwrap().permissions().mode() & 0o777;
    let sock_mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert_eq!(sock_mode, 0o600);

    let stream = UnixStream::connect(&sock_path).await.unwrap();
    let (rh, mut wh) = stream.into_split();
    let mut reader = BufReader::new(rh);

    // 1. Handshake (`cx/hello`)
    let hello = rpc_call(
        &mut reader,
        &mut wh,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "cx/hello",
            "params": {
                "protocol_version": PROTOCOL_VERSION,
                "bridge_version": "0.1.0",
                "client_name": "test-client",
                "pid": 12345
            }
        }),
    )
    .await;
    assert!(hello.error.is_none());
    let hello_res = hello.result.unwrap();
    assert_eq!(hello_res["protocol_version"], PROTOCOL_VERSION);
    assert!(hello_res["session_id"].as_str().is_some());

    // 2. MCP `initialize` & `tools/list`
    let init = rpc_call(
        &mut reader,
        &mut wh,
        json!({"jsonrpc": "2.0", "id": 2, "method": "initialize", "params": {}}),
    )
    .await;
    assert!(init.error.is_none());

    let tools = rpc_call(
        &mut reader,
        &mut wh,
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}}),
    )
    .await;
    let list = tools.result.unwrap()["tools"].as_array().unwrap().clone();
    assert_eq!(list.len(), 3);
    assert_eq!(list[0]["name"], "explore_codebase");
    assert_eq!(list[1]["name"], "resolve_symbol");
    assert_eq!(list[2]["name"], "workspace_overview");
    assert!(list[2]["description"]
        .as_str()
        .unwrap()
        .contains("Do NOT call this before explore_codebase"));

    // 3. MCP `tools/call` -> `explore_codebase`
    let explore = rpc_call(
        &mut reader,
        &mut wh,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "explore_codebase",
                "arguments": {
                    "intent": "Find greet_user function",
                    "keywords_or_symbols": ["greet_user"],
                    "workspace_root": ws.path().display().to_string()
                }
            }
        }),
    )
    .await;
    let res = explore.result.unwrap();
    assert_eq!(res["isError"], false);
    let body_text = res["content"][0]["text"].as_str().unwrap();
    let parsed: serde_json::Value = serde_json::from_str(body_text).unwrap();
    assert_eq!(parsed["blocks"][0]["symbol_id"], "src/lib.rs::greet_user");

    for (root, code, action) in [
        ("relative", "INVALID_INPUT", "workspace_root"),
        (
            sock_dir.to_str().unwrap(),
            "WORKSPACE_NOT_ALLOWED",
            "cx list",
        ),
    ] {
        let response = rpc_call(
            &mut reader,
            &mut wh,
            json!({
                "jsonrpc": "2.0", "id": 40, "method": "tools/call",
                "params": {"name": "workspace_overview", "arguments": {"workspace_root": root}}
            }),
        )
        .await
        .result
        .unwrap();
        assert_eq!(response["isError"], true);
        let payload: serde_json::Value =
            serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload["error"]["code"], code);
        assert!(payload["error"]["suggestion"]
            .as_str()
            .unwrap()
            .contains(action));
    }

    // 4. `ping`, `resolve_symbol`, `cx/status`, `cx/shutdown`
    let ping = rpc_call(
        &mut reader,
        &mut wh,
        json!({"jsonrpc": "2.0", "id": 5, "method": "ping", "params": {}}),
    )
    .await;
    assert!(ping.error.is_none());

    let resolve = rpc_call(
        &mut reader,
        &mut wh,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "resolve_symbol",
                "arguments": {
                    "symbol_id": "src/lib.rs::greet_user",
                    "workspace_root": ws.path().display().to_string()
                }
            }
        }),
    )
    .await;
    let res_r = resolve.result.unwrap();
    assert_eq!(res_r["isError"], false);

    let overview = rpc_call(
        &mut reader,
        &mut wh,
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "workspace_overview",
                "arguments": {
                    "workspace_root": ws.path().display().to_string()
                }
            }
        }),
    )
    .await;
    let ov_r = overview.result.unwrap();
    assert_eq!(ov_r["isError"], false);
    let ov_parsed: serde_json::Value =
        serde_json::from_str(ov_r["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(ov_parsed["total_files"], 1);
    assert_eq!(ov_parsed["directories"][0]["path"], "src");

    let status = rpc_call(
        &mut reader,
        &mut wh,
        json!({"jsonrpc": "2.0", "id": 7, "method": "cx/status", "params": {}}),
    )
    .await;
    assert_eq!(status.result.unwrap()["sessions"], 1);

    let sd = rpc_call(
        &mut reader,
        &mut wh,
        json!({"jsonrpc": "2.0", "id": 8, "method": "cx/shutdown", "params": {}}),
    )
    .await;
    assert_eq!(sd.result.unwrap()["shutting_down"], true);

    daemon_task.await.unwrap();
}

#[tokio::test]
async fn config_changes_hot_reload_without_restart() {
    use cx_core::config_edit::ConfigDocument;
    use cx_daemon::reload::ConfigWatcher;
    use cx_daemon::server::run_daemon_with_config;

    let ws = TempDir::new().unwrap();
    std::fs::write(ws.path().join("lib.rs"), "pub fn hot_reload_marker() {}\n").unwrap();

    let run_dir = TempDir::new().unwrap();
    let sock_path = run_dir.path().join("sock").join("cxd.sock");
    let cfg_path = run_dir.path().join("config.yaml");

    let mut doc = ConfigDocument::load(&cfg_path).unwrap();
    doc.set("daemon.socket", &sock_path.display().to_string())
        .unwrap();
    doc.set("model.backend", "mock").unwrap();
    doc.set("model.warmup_on_start", "false").unwrap();
    doc.save().unwrap();

    let cfg = Config::load(Some(&cfg_path)).unwrap();
    let svc = Arc::new(EngineService::new(cfg));
    let watcher = Arc::new(ConfigWatcher::new(cfg_path.clone(), None));
    let shutdown = Arc::new(Notify::new());
    let (s, sd) = (sock_path.clone(), Arc::clone(&shutdown));
    let daemon_task = tokio::spawn(async move {
        run_daemon_with_config(svc, s, sd, Some(watcher))
            .await
            .unwrap();
    });
    for _ in 0..50 {
        if sock_path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let stream = UnixStream::connect(&sock_path).await.unwrap();
    let (rh, mut wh) = stream.into_split();
    let mut reader = BufReader::new(rh);
    let overview = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "workspace_overview", "arguments": {"workspace_root": ws.path().display().to_string()}}
    });

    let denied = rpc_call(&mut reader, &mut wh, overview.clone()).await;
    assert_eq!(denied.result.unwrap()["isError"], true);

    // `cx add` path: edit the file only; the daemon's poller must pick it up.
    let mut doc = ConfigDocument::load(&cfg_path).unwrap();
    assert!(doc.add_workspace(ws.path()).unwrap());
    doc.save().unwrap();
    let mut allowed = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let r = rpc_call(&mut reader, &mut wh, overview.clone()).await;
        if r.result.unwrap()["isError"] == false {
            allowed = true;
            break;
        }
    }
    assert!(allowed, "workspace added to config was not hot-reloaded");

    // Explicit `cx/reload` reports live vs restart-only changes.
    let mut doc = ConfigDocument::load(&cfg_path).unwrap();
    doc.set("limits.deadline_ms", "4500").unwrap();
    doc.set("index.max_file_bytes", "2048").unwrap();
    doc.save().unwrap();
    let reload = rpc_call(
        &mut reader,
        &mut wh,
        json!({"jsonrpc": "2.0", "id": 2, "method": "cx/reload", "params": {}}),
    )
    .await
    .result
    .unwrap();
    let changed: Vec<String> = serde_json::from_value(reload["changed"].clone()).unwrap();
    let restart: Vec<String> = serde_json::from_value(reload["restart_required"].clone()).unwrap();
    assert!(changed.contains(&"limits".to_string()));
    assert_eq!(restart, vec!["index".to_string()]);

    // Invalid edits are rejected and the previous config stays active.
    std::fs::write(&cfg_path, "limits: [not, a, mapping]\n").unwrap();
    let bad = rpc_call(
        &mut reader,
        &mut wh,
        json!({"jsonrpc": "2.0", "id": 3, "method": "cx/reload", "params": {}}),
    )
    .await;
    assert!(bad.error.is_some());
    let still = rpc_call(&mut reader, &mut wh, overview.clone()).await;
    assert_eq!(still.result.unwrap()["isError"], false);

    shutdown.notify_one();
    let _ = tokio::time::timeout(Duration::from_secs(5), daemon_task).await;
}
