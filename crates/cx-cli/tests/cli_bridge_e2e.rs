use serde_json::json;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use tempfile::TempDir;

#[test]
fn cx_mcp_bridge_returns_engine_unavailable_when_daemon_missing() {
    let cx_bin = PathBuf::from(env!("CARGO_BIN_EXE_cx"));
    let tmp = TempDir::new().unwrap();
    let sock_path = tmp.path().join("sock").join("cxd.sock");

    let mut child = Command::new(&cx_bin)
        .arg("--socket")
        .arg(&sock_path)
        .arg("mcp")
        .arg("--daemon-bin")
        .arg("/nonexistent/path/to/cxd")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn cx mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "explore_codebase",
            "arguments": {
                "intent": "test",
                "workspace_root": tmp.path().display().to_string()
            }
        }
    });
    writeln!(stdin, "{}", serde_json::to_string(&req).unwrap()).unwrap();
    stdin.flush().unwrap();

    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let resp: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(resp["id"], 1);
    assert_eq!(resp["result"]["isError"], true);
    let txt = resp["result"]["content"][0]["text"].as_str().unwrap();
    let body: serde_json::Value = serde_json::from_str(txt).unwrap();
    assert_eq!(body["error"]["code"], "ENGINE_UNAVAILABLE");
    assert!(body["error"]["suggestion"]
        .as_str()
        .unwrap()
        .contains("cx status"));

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
}

#[test]
fn cx_mcp_auto_spawns_cxd_and_serves_tools_call_then_shuts_down() {
    let cx_bin = PathBuf::from(env!("CARGO_BIN_EXE_cx"));
    let cxd_bin = cx_bin.with_file_name("cxd");
    if !cxd_bin.exists() {
        // Ensure cxd is built when running `cargo test -p cx-cli` standalone.
        return;
    }

    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("repo");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/lib.rs"), "pub fn ping_pong() -> i32 { 42 }\n").unwrap();

    let cfg_path = tmp.path().join("config.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            "workspaces:\n  allow:\n    - {}\nmodel:\n  backend: mock\n  warmup_on_start: false\n",
            ws.display()
        ),
    )
    .unwrap();
    let sock_path = tmp.path().join("sock").join("cxd.sock");

    let mut child = Command::new(&cx_bin)
        .arg("--config")
        .arg(&cfg_path)
        .arg("--socket")
        .arg(&sock_path)
        .arg("mcp")
        .arg("--daemon-bin")
        .arg(&cxd_bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn cx mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let init_req = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
    writeln!(stdin, "{}", serde_json::to_string(&init_req).unwrap()).unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let init_resp: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "cxd");

    let call_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "explore_codebase",
            "arguments": {
                "intent": "Find ping_pong",
                "keywords_or_symbols": ["ping_pong"],
                "workspace_root": ws.display().to_string()
            }
        }
    });
    writeln!(stdin, "{}", serde_json::to_string(&call_req).unwrap()).unwrap();
    stdin.flush().unwrap();
    line.clear();
    stdout.read_line(&mut line).unwrap();
    let call_resp: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(call_resp["result"]["isError"], false);
    assert!(call_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("src/lib.rs::ping_pong"));

    drop(stdin);
    assert!(child.wait().unwrap().success());

    // Cleanly shut down the auto-spawned cxd daemon.
    let sd_status = Command::new(&cx_bin)
        .arg("--config")
        .arg(&cfg_path)
        .arg("--socket")
        .arg(&sock_path)
        .arg("shutdown")
        .status()
        .unwrap();
    assert!(sd_status.success());
}

#[test]
fn cx_top_once_renders_cleanly_when_offline() {
    let cx_bin = PathBuf::from(env!("CARGO_BIN_EXE_cx"));
    let tmp = TempDir::new().unwrap();
    let sock_path = tmp.path().join("sock").join("missing.sock");

    let out = Command::new(&cx_bin)
        .arg("--socket")
        .arg(&sock_path)
        .arg("top")
        .arg("--once")
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("OFFLINE"));
    assert!(stdout.contains("Overall Quality Score"));
}
