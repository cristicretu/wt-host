use crate::config::WtHostConfig;
use crate::git::detect_git_context;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde_json::{json, Value};
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const PROTOCOL_VERSION: &str = "2024-11-05";

/// Run the zero-dependency JSON-RPC 2.0 MCP server over stdio.
/// Gives Claude Code, Codex, Cursor, and Diri native structured tools to inspect and control
/// `wt-host` worktrees, logs, wake/sleep, and cookie-sharing topologies.
pub async fn run_mcp_stdio(control_url: String) -> Result<(), String> {
    let ctrl = control_url.trim_end_matches('/').to_string();
    let stdin = BufReader::new(tokio::io::stdin());
    let mut lines = stdin.lines();
    let mut stdout = tokio::io::stdout();

    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                });
                write_json_line(&mut stdout, &err).await?;
                continue;
            }
        };

        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        // JSON-RPC notifications have no `id` and expect no response.
        if id.is_none() {
            continue;
        }
        let id = id.unwrap();

        let response = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "wt-host",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }),
            "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tool_definitions() }
            }),
            "tools/call" => {
                let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                match dispatch_tool(&ctrl, tool_name, args).await {
                    Ok(val) => {
                        let text = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": text }],
                                "isError": false
                            }
                        })
                    }
                    Err(err_msg) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": err_msg }],
                            "isError": true
                        }
                    }),
                }
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("unknown method: {method}") }
            }),
        };

        write_json_line(&mut stdout, &response).await?;
    }

    Ok(())
}

async fn write_json_line(stdout: &mut tokio::io::Stdout, val: &Value) -> Result<(), String> {
    let mut line = serde_json::to_string(val).map_err(|e| e.to_string())?;
    line.push('\n');
    stdout
        .write_all(line.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stdout.flush().await.map_err(|e| e.to_string())
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "wt_status",
            "description": "Return full live wt-host daemon state: registered worktrees, HTTP/HTTPS URLs, virtual->real port maps, cookie-sharing graph, and metrics.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "wt_worktree_info",
            "description": "Auto-detect git worktree, repo, and discovered wt-host.toml for a directory, and include its live route if registered.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cwd": { "type": "string", "description": "Directory path inside a git worktree (defaults to current working directory)" }
                }
            }
        },
        {
            "name": "wt_register",
            "description": "Register a managed lazy wake-on-request dev server worktree with wt-host (virtualizes localhost:3000 + optional extra ports).",
            "inputSchema": {
                "type": "object",
                "required": ["name", "command"],
                "properties": {
                    "name": { "type": "string" },
                    "repo": { "type": "string" },
                    "cwd": { "type": "string" },
                    "command": { "type": "array", "items": { "type": "string" } },
                    "virtual_port": { "type": "integer", "default": 3000 },
                    "extra_virtual_ports": { "type": "array", "items": { "type": "integer" } },
                    "idle_timeout_secs": { "type": "integer", "default": 300 },
                    "start_now": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "wt_remove",
            "description": "Stop and unregister a worktree from wt-host.",
            "inputSchema": {
                "type": "object",
                "required": ["worktree"],
                "properties": { "worktree": { "type": "string" } }
            }
        },
        {
            "name": "wt_wake",
            "description": "Wake a sleeping managed worktree immediately and wait until its port accepts connections.",
            "inputSchema": {
                "type": "object",
                "required": ["worktree"],
                "properties": { "worktree": { "type": "string" } }
            }
        },
        {
            "name": "wt_sleep",
            "description": "Stop a running managed worktree process group (0 idle RAM/CPU) while keeping its route and cookie jar intact.",
            "inputSchema": {
                "type": "object",
                "required": ["worktree"],
                "properties": { "worktree": { "type": "string" } }
            }
        },
        {
            "name": "wt_logs",
            "description": "Return recent stdout/stderr log lines captured for a managed worktree.",
            "inputSchema": {
                "type": "object",
                "required": ["worktree"],
                "properties": { "worktree": { "type": "string" } }
            }
        },
        {
            "name": "wt_cookie_group",
            "description": "Create or update a symmetric cookie-sharing group among worktrees.",
            "inputSchema": {
                "type": "object",
                "required": ["name", "members"],
                "properties": {
                    "name": { "type": "string" },
                    "members": { "type": "array", "items": { "type": "string" } },
                    "only": { "type": "array", "items": { "type": "string" } },
                    "exclude": { "type": "array", "items": { "type": "string" } }
                }
            }
        },
        {
            "name": "wt_cookie_link",
            "description": "Add a directed or bidirectional cookie-sharing link between two worktrees (configurable transitivity and glob filters).",
            "inputSchema": {
                "type": "object",
                "required": ["from", "to"],
                "properties": {
                    "from": { "type": "string" },
                    "to": { "type": "string" },
                    "bidirectional": { "type": "boolean", "default": true },
                    "transitive": { "type": "boolean" },
                    "only": { "type": "array", "items": { "type": "string" } },
                    "exclude": { "type": "array", "items": { "type": "string" } }
                }
            }
        },
        {
            "name": "wt_cookie_isolate",
            "description": "Reset all cookie-sharing groups and links so every worktree is isolated, or optionally clear one worktree's cookie jar.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "clear_worktree": { "type": "string", "description": "If set, clear only this worktree's cookie jar instead of resetting the whole graph." }
                }
            }
        }
    ])
}

async fn dispatch_tool(ctrl: &str, name: &str, args: Value) -> Result<Value, String> {
    match name {
        "wt_status" => ctrl_req("GET", &format!("{ctrl}/api/status"), None).await,
        "wt_worktree_info" => {
            let cwd = args
                .get("cwd")
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
                .or_else(|| std::env::current_dir().ok())
                .ok_or_else(|| "cannot resolve cwd".to_string())?;
            let git = detect_git_context(&cwd);
            let cfg = WtHostConfig::discover(&cwd);
            let live = ctrl_req("GET", &format!("{ctrl}/api/status"), None).await.ok();
            let matched_route = match (&git, &live) {
                (Some(g), Some(st)) => st["worktrees"]
                    .as_array()
                    .and_then(|arr| arr.iter().find(|w| w["name"] == g.worktree))
                    .cloned(),
                _ => None,
            };
            Ok(json!({
                "cwd": cwd.display().to_string(),
                "git": git.map(|g| json!({
                    "repo": g.repo,
                    "worktree": g.worktree,
                    "toplevel": g.toplevel.display().to_string()
                })),
                "discovered_config": cfg.map(|(p, c)| json!({
                    "path": p.display().to_string(),
                    "repo": c.repo,
                    "default_virtual_port": c.default_virtual_port,
                    "extra_virtual_ports": c.extra_virtual_ports,
                    "https_port": c.https_port
                })),
                "live_route": matched_route
            }))
        }
        "wt_register" => ctrl_req("POST", &format!("{ctrl}/api/worktrees"), Some(&args)).await,
        "wt_remove" => {
            let wt = req_str(&args, "worktree")?;
            ctrl_req("DELETE", &format!("{ctrl}/api/worktrees/{wt}"), None).await
        }
        "wt_wake" => {
            let wt = req_str(&args, "worktree")?;
            ctrl_req("POST", &format!("{ctrl}/api/worktrees/{wt}/wake"), None).await
        }
        "wt_sleep" => {
            let wt = req_str(&args, "worktree")?;
            ctrl_req("POST", &format!("{ctrl}/api/worktrees/{wt}/sleep"), None).await
        }
        "wt_logs" => {
            let wt = req_str(&args, "worktree")?;
            ctrl_req("GET", &format!("{ctrl}/api/logs/{wt}"), None).await
        }
        "wt_cookie_group" => ctrl_req("POST", &format!("{ctrl}/api/cookies/group"), Some(&args)).await,
        "wt_cookie_link" => {
            let mut body = args;
            if body.get("bidirectional").is_none() {
                body["bidirectional"] = json!(true);
            }
            ctrl_req("POST", &format!("{ctrl}/api/cookies/link"), Some(&body)).await
        }
        "wt_cookie_isolate" => {
            if let Some(wt) = args.get("clear_worktree").and_then(|v| v.as_str()) {
                ctrl_req("DELETE", &format!("{ctrl}/api/cookies/jar/{wt}"), None).await
            } else {
                ctrl_req(
                    "POST",
                    &format!("{ctrl}/api/cookies/mode"),
                    Some(&json!({ "isolated": true })),
                )
                .await
            }
        }
        _ => Err(format!("unknown tool: {name}")),
    }
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing required string argument '{key}'"))
}

async fn ctrl_req(method: &str, url: &str, body: Option<&Value>) -> Result<Value, String> {
    let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new()).build_http();
    let payload = match body {
        Some(v) => Bytes::from(serde_json::to_vec(v).map_err(|e| e.to_string())?),
        None => Bytes::new(),
    };
    let req = http::Request::builder()
        .method(method)
        .uri(url)
        .header("content-type", "application/json")
        .body(Full::new(payload))
        .map_err(|e| e.to_string())?;
    let resp = client
        .request(req)
        .await
        .map_err(|e| format!("wt-host daemon unreachable at {url}: {e}"))?;
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| e.to_string())?
        .to_bytes();
    let val: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes) }));
    if !status.is_success() {
        return Err(format!("HTTP {}: {}", status.as_u16(), val));
    }
    Ok(val)
}
