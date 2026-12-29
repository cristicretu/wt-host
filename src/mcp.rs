use crate::config::WtHostConfig;
use crate::cookie_graph::CookieFilter;
use crate::git::detect_git_context;
use crate::state::{DaemonState, RegisterWorktreeRequest};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

static TOOLS_ARRAY_JSON: OnceLock<String> = OnceLock::new();

fn tools_array_json() -> &'static str {
    TOOLS_ARRAY_JSON.get_or_init(|| {
        serde_json::to_string(&tool_definitions()).expect("serialize static MCP tools")
    })
}

fn fast_initialize_json(id: &Value) -> String {
    let id_str = serde_json::to_string(id).unwrap_or_else(|_| "null".to_string());
    format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{id_str},\"result\":{{\"protocolVersion\":\"{ver}\",\"capabilities\":{{\"tools\":{{}}}},\"serverInfo\":{{\"name\":\"wt-host\",\"version\":\"{pkg}\"}}}}}}",
        ver = MCP_PROTOCOL_VERSION,
        pkg = env!("CARGO_PKG_VERSION")
    )
}

fn fast_ping_json(id: &Value) -> String {
    let id_str = serde_json::to_string(id).unwrap_or_else(|_| "null".to_string());
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{id_str},\"result\":{{}}}}")
}

fn fast_tools_list_json(id: &Value) -> String {
    let id_str = serde_json::to_string(id).unwrap_or_else(|_| "null".to_string());
    let tools = tools_array_json();
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{id_str},\"result\":{{\"tools\":{tools}}}}}")
}

fn tool_call_ok_json(id: &Value, text: &str) -> String {
    let id_str = serde_json::to_string(id).unwrap_or_else(|_| "null".to_string());
    let escaped = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{id_str},\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":{escaped}}}],\"isError\":false}}}}"
    )
}

fn tool_call_err_json(id: &Value, err: &str) -> String {
    let id_str = serde_json::to_string(id).unwrap_or_else(|_| "null".to_string());
    let escaped = serde_json::to_string(err).unwrap_or_else(|_| "\"error\"".to_string());
    format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{id_str},\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":{escaped}}}],\"isError\":true}}}}"
    )
}

/// Handle a Streamable HTTP MCP JSON-RPC 2.0 request (single object OR batch array)
/// directly in-process inside the shared `wt-host daemon` — ZERO extra processes for 50 agents
/// and ZERO internal HTTP hop!
/// Returns `None` for pure JSON-RPC notifications (HTTP 202 Accepted).
pub async fn handle_mcp_in_process(state: &Arc<DaemonState>, body: &[u8]) -> Option<Bytes> {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => {
            let err = json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": format!("parse error: {e}") }
            });
            return Some(Bytes::from(serde_json::to_vec(&err).unwrap_or_default()));
        }
    };

    if let Some(arr) = parsed.as_array() {
        let mut out_items = Vec::with_capacity(arr.len());
        for item in arr {
            if let Some(resp_str) = handle_single_in_process(state, item).await {
                out_items.push(resp_str);
            }
        }
        if out_items.is_empty() {
            return None;
        }
        let mut buf = String::with_capacity(out_items.iter().map(|s| s.len() + 2).sum::<usize>() + 2);
        buf.push('[');
        for (i, s) in out_items.iter().enumerate() {
            if i > 0 {
                buf.push(',');
            }
            buf.push_str(s);
        }
        buf.push(']');
        return Some(Bytes::from(buf));
    }

    handle_single_in_process(state, &parsed)
        .await
        .map(Bytes::from)
}

async fn handle_single_in_process(state: &Arc<DaemonState>, req: &Value) -> Option<String> {
    let id = req.get("id")?;
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");

    match method {
        "initialize" => Some(fast_initialize_json(id)),
        "ping" => Some(fast_ping_json(id)),
        "tools/list" => Some(fast_tools_list_json(id)),
        "tools/call" => {
            let params = req.get("params");
            let tool_name = params
                .and_then(|p| p.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let args = params
                .and_then(|p| p.get("arguments"))
                .cloned()
                .unwrap_or_else(|| json!({}));

            match dispatch_tool_in_process(state, tool_name, args).await {
                Ok(text) => Some(tool_call_ok_json(id, &text)),
                Err(err) => Some(tool_call_err_json(id, &err)),
            }
        }
        _ => Some(
            serde_json::to_string(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("unknown method: {method}") }
            }))
            .unwrap_or_default(),
        ),
    }
}

async fn dispatch_tool_in_process(
    state: &Arc<DaemonState>,
    name: &str,
    args: Value,
) -> Result<String, String> {
    match name {
        "wt_status" => {
            let snap = state.status_snapshot().await;
            serde_json::to_string(&snap).map_err(|e| e.to_string())
        }
        "wt_worktree_info" => {
            let cwd = args
                .get("cwd")
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
                .or_else(|| std::env::current_dir().ok())
                .ok_or_else(|| "cannot resolve cwd".to_string())?;
            let git = detect_git_context(&cwd);
            let cfg = WtHostConfig::discover(&cwd);
            let live_route = match &git {
                Some(g) => match state.get_worktree(&g.worktree).await {
                    Some(entry) => Some(state.snapshot_entry(&entry).await),
                    None => None,
                },
                None => None,
            };
            let val = json!({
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
                "live_route": live_route
            });
            serde_json::to_string(&val).map_err(|e| e.to_string())
        }
        "wt_register" => {
            let req: RegisterWorktreeRequest =
                serde_json::from_value(args).map_err(|e| format!("invalid register args: {e}"))?;
            let snap = state.register_worktree(req).await?;
            serde_json::to_string(&snap).map_err(|e| e.to_string())
        }
        "wt_remove" => {
            let wt = req_str(&args, "worktree")?;
            let removed = state.remove_worktree(wt).await;
            Ok(format!("{{\"removed\":{removed}}}"))
        }
        "wt_wake" => {
            let wt = req_str(&args, "worktree")?;
            let entry = state
                .get_worktree(wt)
                .await
                .ok_or_else(|| format!("worktree '{wt}' not found"))?;
            state.ensure_awake(&entry).await?;
            let snap = state.snapshot_entry(&entry).await;
            serde_json::to_string(&snap).map_err(|e| e.to_string())
        }
        "wt_sleep" => {
            let wt = req_str(&args, "worktree")?;
            let entry = state
                .get_worktree(wt)
                .await
                .ok_or_else(|| format!("worktree '{wt}' not found"))?;
            let slept = state.stop_entry(&entry).await;
            let snap = state.snapshot_entry(&entry).await;
            serde_json::to_string(&json!({ "slept": slept, "worktree": snap }))
                .map_err(|e| e.to_string())
        }
        "wt_logs" => {
            let wt = req_str(&args, "worktree")?;
            let entry = state
                .get_worktree(wt)
                .await
                .ok_or_else(|| format!("worktree '{wt}' not found"))?;
            let lines: Vec<String> = entry.logs.lock().await.iter().cloned().collect();
            serde_json::to_string(&json!({ "worktree": entry.name, "lines": lines }))
                .map_err(|e| e.to_string())
        }
        "wt_cookie_group" => {
            let group_name = req_str(&args, "name")?.to_string();
            let members: Vec<String> = args
                .get("members")
                .and_then(|v| v.as_array())
                .ok_or_else(|| "missing required array 'members'".to_string())?
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();
            let filter = parse_filter(&args);
            let mut g = state.cookie_graph.write().await;
            g.upsert_group(group_name, members, filter);
            let snap = g.snapshot();
            drop(g);
            state.mark_persist_dirty();
            serde_json::to_string(&snap).map_err(|e| e.to_string())
        }
        "wt_cookie_link" => {
            let from = req_str(&args, "from")?.to_string();
            let to = req_str(&args, "to")?.to_string();
            let bidirectional = args
                .get("bidirectional")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let transitive = args.get("transitive").and_then(|v| v.as_bool());
            let filter = parse_filter(&args);
            let mut g = state.cookie_graph.write().await;
            g.add_link(from, to, bidirectional, transitive, filter);
            let snap = g.snapshot();
            drop(g);
            state.mark_persist_dirty();
            serde_json::to_string(&snap).map_err(|e| e.to_string())
        }
        "wt_cookie_isolate" => {
            if let Some(wt) = args.get("clear_worktree").and_then(|v| v.as_str()) {
                state.clear_worktree_jar(wt).await;
                serde_json::to_string(&json!({ "cleared": wt })).map_err(|e| e.to_string())
            } else {
                let mut g = state.cookie_graph.write().await;
                g.set_isolated();
                let snap = g.snapshot();
                drop(g);
                state.mark_persist_dirty();
                serde_json::to_string(&snap).map_err(|e| e.to_string())
            }
        }
        _ => Err(format!("unknown tool: {name}")),
    }
}

fn parse_filter(args: &Value) -> CookieFilter {
    let only = args
        .get("only")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let exclude = args
        .get("exclude")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    CookieFilter { only, exclude }
}

/// High-speed stdio MCP bridge for clients that only support stdio transport.
/// - Handles `initialize`, `ping`, and `tools/list` locally in <5 µs (zero IPC).
/// - Maintains ONE persistent keep-alive TCP (`TCP_NODELAY`) connection to the single shared
///   `wt-host daemon`'s `/mcp` endpoint for all `tools/call` requests.
pub async fn run_mcp_stdio(control_url: String) -> Result<(), String> {
    let mcp_url: http::Uri = format!("{}/mcp", control_url.trim_end_matches('/'))
        .parse()
        .map_err(|e| format!("invalid control URL: {e}"))?;

    let mut connector = HttpConnector::new();
    connector.set_nodelay(true);
    let client: Client<HttpConnector, Full<Bytes>> = Client::builder(TokioExecutor::new())
        .pool_idle_timeout(Duration::from_secs(300))
        .pool_max_idle_per_host(8)
        .build(connector);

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
                write_raw_line(&mut stdout, &serde_json::to_string(&err).unwrap_or_default()).await?;
                continue;
            }
        };

        let Some(id) = req.get("id") else {
            // Notification: no response
            continue;
        };
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");

        // Local zero-IPC fast path for metadata methods
        match method {
            "initialize" => {
                write_raw_line(&mut stdout, &fast_initialize_json(id)).await?;
                continue;
            }
            "ping" => {
                write_raw_line(&mut stdout, &fast_ping_json(id)).await?;
                continue;
            }
            "tools/list" => {
                write_raw_line(&mut stdout, &fast_tools_list_json(id)).await?;
                continue;
            }
            _ => {}
        }

        // Forward `tools/call` directly to shared daemon `/mcp` over persistent keep-alive socket!
        let http_req = http::Request::builder()
            .method("POST")
            .uri(mcp_url.clone())
            .header("content-type", "application/json")
            .body(Full::new(Bytes::copy_from_slice(trimmed.as_bytes())))
            .map_err(|e| e.to_string())?;

        match client.request(http_req).await {
            Ok(resp) => {
                let bytes = resp
                    .into_body()
                    .collect()
                    .await
                    .map_err(|e| e.to_string())?
                    .to_bytes();
                let resp_str = String::from_utf8_lossy(&bytes);
                write_raw_line(&mut stdout, resp_str.trim()).await?;
            }
            Err(e) => {
                let err_line = tool_call_err_json(
                    id,
                    &format!("wt-host daemon unreachable at {mcp_url}: {e}"),
                );
                write_raw_line(&mut stdout, &err_line).await?;
            }
        }
    }

    Ok(())
}

async fn write_raw_line(stdout: &mut tokio::io::Stdout, line: &str) -> Result<(), String> {
    stdout
        .write_all(line.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stdout.write_all(b"\n").await.map_err(|e| e.to_string())?;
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

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing required string argument '{key}'"))
}
