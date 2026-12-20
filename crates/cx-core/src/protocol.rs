use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Bridge <-> Daemon protocol version (§8.5, §9.5).
pub const PROTOCOL_VERSION: u32 = 1;
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Handshake request sent from `cx mcp` bridge to `cxd` (§9.5).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloParams {
    pub protocol_version: u32,
    pub bridge_version: String,
    pub client_name: String,
    pub pid: u32,
}

/// Handshake response from `cxd` (§9.5).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloResult {
    pub protocol_version: u32,
    pub daemon_version: String,
    pub session_id: String,
}

/// Generic JSON-RPC 2.0 request/notification envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// Generic JSON-RPC 2.0 response envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl JsonRpcResponse {
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Value, code: i64, message: impl Into<String>, data: Option<Value>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data,
            }),
        }
    }
}

/// Build an MCP `tools/call` success content payload carrying structured JSON text.
pub fn mcp_tool_ok(payload: &Value) -> Value {
    json!({
        "content": [
            {
                "type": "text",
                "text": serde_json::to_string_pretty(payload).unwrap_or_else(|_| "{}".to_string())
            }
        ],
        "isError": false
    })
}

pub fn error_suggestion(code: &str) -> &'static str {
    match code {
        "WORKSPACE_NOT_ALLOWED" => "Use `cx list` and retry with the intended allowed root. Ask the owner before registering a new repository.",
        "PATH_OUTSIDE_ROOT" => "Use a repository-relative file path from explore_codebase. Do not follow symlinks outside the root.",
        "WORKSPACE_NOT_INDEXED" => "Check the workspace and ignore rules. If indexing is in progress, retry once after it finishes.",
        "INVALID_INPUT" => "Check tools/list for required arguments and limits. Pass an absolute directory as workspace_root.",
        "ENGINE_UNAVAILABLE" => "Check `cx status` and `cxd --version`. Ensure cx and cxd are installed together, then reconnect the MCP client.",
        _ => "Check `cx status`. If the problem persists, report the error code and a minimal reproduction without secrets.",
    }
}

/// Build an MCP `tools/call` tool error payload (§9.4).
pub fn mcp_tool_error(code: &str, message: &str) -> Value {
    let body = json!({
        "error": {
            "code": code,
            "message": message,
            "suggestion": error_suggestion(code)
        }
    });
    json!({
        "content": [
            {
                "type": "text",
                "text": serde_json::to_string_pretty(&body).unwrap_or_else(|_| message.to_string())
            }
        ],
        "isError": true
    })
}

/// Canonical MCP tool schemas for `explore_codebase` (§9.1), `resolve_symbol` (§9.2),
/// and optional `workspace_overview`.
pub fn mcp_tools_list() -> Value {
    json!({
        "tools": [
            {
                "name": "explore_codebase",
                "description": "Primary entry point for all code tasks. Find the code relevant to a task in this workspace in a single call without needing to list files or know paths beforehand. Returns full bodies for core logic and signatures for related code, read directly from disk. Put exact identifiers you already know in `keywords_or_symbols`. Use `resolve_symbol` to get the current version of a block, to expand a skeleton, or after an edit fails.",
                "inputSchema": {
                    "type": "object",
                    "required": ["intent", "workspace_root"],
                    "properties": {
                        "intent": {
                            "type": "string",
                            "maxLength": 500,
                            "description": "One or two sentences on what you need to understand or change."
                        },
                        "keywords_or_symbols": {
                            "type": "array",
                            "items": { "type": "string" },
                            "maxItems": 20,
                            "description": "Exact identifiers, error codes, routes or file names you already know."
                        },
                        "task_type": {
                            "type": "string",
                            "enum": ["bugfix", "feature", "refactor", "architecture", "explain", "test"],
                            "default": "explain"
                        },
                        "scope_hints": {
                            "type": "array",
                            "items": { "type": "string" },
                            "maxItems": 10,
                            "description": "Paths likely involved. Boosts ranking; does not filter."
                        },
                        "workspace_root": {
                            "type": "string",
                            "description": "Absolute path of the repository or worktree root."
                        },
                        "token_budget": {
                            "type": "integer",
                            "minimum": 1000,
                            "maximum": 20000,
                            "default": 6000
                        }
                    }
                }
            },
            {
                "name": "resolve_symbol",
                "description": "Get the current version of a code block by `symbol_id`. Use it when an edit fails because the text no longer matches, to get the full body of a block returned as a skeleton, or before line-based edits. Pass the `block_hash` you last saw to learn whether the block changed.",
                "inputSchema": {
                    "type": "object",
                    "required": ["workspace_root", "symbol_id"],
                    "properties": {
                        "workspace_root": { "type": "string" },
                        "symbol_id": { "type": "string" },
                        "block_hash": { "type": "string" },
                        "include_content": { "type": "boolean", "default": true }
                    }
                }
            },
            {
                "name": "workspace_overview",
                "description": "Optional high-level repository map (directories, file/block counts, languages, hub files). Do NOT call this before explore_codebase for normal bugfix, feature, refactor, or explain tasks - explore_codebase already locates relevant code in a single call without needing scope_hints. Only use workspace_overview when the user explicitly asks for overall repository structure/architecture, or after explore_codebase returns low_confidence_hint in a large monorepo.",
                "inputSchema": {
                    "type": "object",
                    "required": ["workspace_root"],
                    "properties": {
                        "workspace_root": {
                            "type": "string",
                            "description": "Absolute path of the repository or worktree root."
                        },
                        "max_depth": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 6,
                            "default": 2,
                            "description": "Maximum directory depth to group files into."
                        },
                        "max_entries": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 200,
                            "default": 40,
                            "description": "Maximum number of directory summaries to return."
                        }
                    }
                }
            }
        ]
    })
}
