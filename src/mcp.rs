use crate::config::WtHostConfig;
use crate::cookie_graph::CookieFilter;
use crate::git::detect_git_context;
use crate::state::{DaemonState, RegisterWorktreeRequest, WaitReadyOptions};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
pub const SKILL_RESOURCE_URI: &str = "skill://wt-host/SKILL.md";
const EMBEDDED_SKILL_MD: &str = include_str!("../SKILL.md");

static TOOLS_ARRAY_JSON: OnceLock<String> = OnceLock::new();
static RESOURCES_ARRAY_JSON: OnceLock<String> = OnceLock::new();

fn tools_array_json() -> &'static str {
    TOOLS_ARRAY_JSON.get_or_init(|| {
        serde_json::to_string(&tool_definitions()).expect("serialize static MCP tools")
    })
}

fn resources_array_json() -> &'static str {
    RESOURCES_ARRAY_JSON.get_or_init(|| {
        serde_json::to_string(&json!([
            {
                "uri": SKILL_RESOURCE_URI,
                "name": "wt-host",
                "title": "wt-host Agent Skill",
                "description": "Instructions for running zero-collision localhost:3000 dev servers, waiting for readiness, HTTPS/HTTP2, and cookie-sharing graphs across git worktrees.",
                "mimeType": "text/markdown"
            }
        ]))
        .expect("serialize static MCP resources")
    })
}

/// Zero-copy borrowed JSON-RPC 2.0 request envelope (`id`, `method`, `params` all borrow from input bytes).
#[derive(Deserialize)]
struct BorrowedRpcReq<'a> {
    #[serde(borrow)]
    id: Option<&'a RawValue>,
    #[serde(borrow)]
    method: &'a str,
    #[serde(borrow)]
    params: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct BorrowedToolCallParams<'a> {
    #[serde(borrow)]
    name: &'a str,
    #[serde(borrow)]
    arguments: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct BorrowedWorktreeInfoArgs<'a> {
    #[serde(borrow)]
    cwd: Option<&'a str>,
}

#[derive(Deserialize)]
struct BorrowedResourceReadParams<'a> {
    #[serde(borrow)]
    uri: &'a str,
}

/// Single-pass `std::io::Write` adapter that JSON-string-escapes bytes directly into the outer
/// MCP response buffer — eliminating intermediate String allocations and double-pass escaping!
struct JsonEscapedWriter<'a>(&'a mut Vec<u8>);

impl<'a> Write for JsonEscapedWriter<'a> {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut start = 0;
        for (i, &b) in buf.iter().enumerate() {
            let esc: Option<&[u8]> = match b {
                b'"' => Some(br#"\""#),
                b'\\' => Some(br#"\\"#),
                b'\n' => Some(br#"\n"#),
                b'\r' => Some(br#"\r"#),
                b'\t' => Some(br#"\t"#),
                0x00..=0x1f => None, // handled below
                _ => continue,
            };
            if start < i {
                self.0.extend_from_slice(&buf[start..i]);
            }
            if let Some(seq) = esc {
                self.0.extend_from_slice(seq);
            } else {
                let hex = b"0123456789abcdef";
                self.0.extend_from_slice(&[
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    hex[(b >> 4) as usize],
                    hex[(b & 0x0f) as usize],
                ]);
            }
            start = i + 1;
        }
        if start < buf.len() {
            self.0.extend_from_slice(&buf[start..]);
        }
        Ok(buf.len())
    }

    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[inline]
fn write_initialize_bytes(out: &mut Vec<u8>, id_raw: &str) {
    out.extend_from_slice(br#"{"jsonrpc":"2.0","id":"#);
    out.extend_from_slice(id_raw.as_bytes());
    out.extend_from_slice(br#","result":{"protocolVersion":""#);
    out.extend_from_slice(MCP_PROTOCOL_VERSION.as_bytes());
    out.extend_from_slice(br#"","capabilities":{"tools":{},"resources":{}},"serverInfo":{"name":"wt-host","version":""#);
    out.extend_from_slice(env!("CARGO_PKG_VERSION").as_bytes());
    out.extend_from_slice(br#""}}}"#);
}

#[inline]
fn write_resources_list_bytes(out: &mut Vec<u8>, id_raw: &str) {
    let res = resources_array_json();
    out.reserve(id_raw.len() + res.len() + 64);
    out.extend_from_slice(br#"{"jsonrpc":"2.0","id":"#);
    out.extend_from_slice(id_raw.as_bytes());
    out.extend_from_slice(br#","result":{"resources":"#);
    out.extend_from_slice(res.as_bytes());
    out.extend_from_slice(br#"}}"#);
}

fn write_resources_read_bytes(out: &mut Vec<u8>, id_raw: &str, params_raw: Option<&RawValue>) {
    let uri = params_raw
        .and_then(|r| serde_json::from_str::<BorrowedResourceReadParams<'_>>(r.get()).ok())
        .map(|p| p.uri);
    match uri {
        Some(u) if u == SKILL_RESOURCE_URI || u == "skill://wt-host" => {
            out.reserve(id_raw.len() + EMBEDDED_SKILL_MD.len() + 256);
            out.extend_from_slice(br#"{"jsonrpc":"2.0","id":"#);
            out.extend_from_slice(id_raw.as_bytes());
            out.extend_from_slice(br#","result":{"contents":[{"uri":""#);
            out.extend_from_slice(SKILL_RESOURCE_URI.as_bytes());
            out.extend_from_slice(br#"","mimeType":"text/markdown","text":""#);
            let _ = JsonEscapedWriter(out).write_all(EMBEDDED_SKILL_MD.as_bytes());
            out.extend_from_slice(br#""}]}}"#);
        }
        Some(other) => {
            out.extend_from_slice(br#"{"jsonrpc":"2.0","id":"#);
            out.extend_from_slice(id_raw.as_bytes());
            out.extend_from_slice(br#","error":{"code":-32002,"message":"resource not found: "#);
            let _ = JsonEscapedWriter(out).write_all(other.as_bytes());
            out.extend_from_slice(br#""}}"#);
        }
        None => {
            out.extend_from_slice(br#"{"jsonrpc":"2.0","id":"#);
            out.extend_from_slice(id_raw.as_bytes());
            out.extend_from_slice(br#","error":{"code":-32602,"message":"missing resource uri"}}"#);
        }
    }
}

#[inline]
fn write_ping_bytes(out: &mut Vec<u8>, id_raw: &str) {
    out.extend_from_slice(br#"{"jsonrpc":"2.0","id":"#);
    out.extend_from_slice(id_raw.as_bytes());
    out.extend_from_slice(br#","result":{}}"#);
}

#[inline]
fn write_tools_list_bytes(out: &mut Vec<u8>, id_raw: &str) {
    let tools = tools_array_json();
    out.reserve(id_raw.len() + tools.len() + 64);
    out.extend_from_slice(br#"{"jsonrpc":"2.0","id":"#);
    out.extend_from_slice(id_raw.as_bytes());
    out.extend_from_slice(br#","result":{"tools":"#);
    out.extend_from_slice(tools.as_bytes());
    out.extend_from_slice(br#"}}"#);
}

#[inline]
fn begin_tool_ok(out: &mut Vec<u8>, id_raw: &str) {
    out.extend_from_slice(br#"{"jsonrpc":"2.0","id":"#);
    out.extend_from_slice(id_raw.as_bytes());
    out.extend_from_slice(br#","result":{"content":[{"type":"text","text":""#);
}

#[inline]
fn end_tool_ok(out: &mut Vec<u8>) {
    out.extend_from_slice(br#""}],"isError":false}}"#);
}

#[inline]
fn write_tool_err(out: &mut Vec<u8>, id_raw: &str, err: &str) {
    out.extend_from_slice(br#"{"jsonrpc":"2.0","id":"#);
    out.extend_from_slice(id_raw.as_bytes());
    out.extend_from_slice(br#","result":{"content":[{"type":"text","text":""#);
    let _ = JsonEscapedWriter(out).write_all(err.as_bytes());
    out.extend_from_slice(br#""}],"isError":true}}"#);
}

/// Handle a Streamable HTTP MCP JSON-RPC 2.0 request (single object OR batch array)
/// directly in-process inside the shared `wt-host daemon` — ZERO extra processes for 50 agents,
/// ZERO internal HTTP hop, zero-copy `RawValue` request parsing, and single-pass JSON-escaped
/// serialization directly into ONE `Vec<u8>` -> `Bytes`!
pub async fn handle_mcp_in_process(state: &Arc<DaemonState>, body: &[u8]) -> Option<Bytes> {
    let trimmed = trim_ascii_start(body);
    if trimmed.first() == Some(&b'[') {
        let items: Vec<&RawValue> = match serde_json::from_slice(trimmed) {
            Ok(v) => v,
            Err(e) => return Some(parse_error_bytes(&e.to_string())),
        };
        let mut out = Vec::with_capacity(items.len() * 256);
        out.push(b'[');
        let mut count = 0usize;
        for item in items {
            let before = out.len();
            if count > 0 {
                out.push(b',');
            }
            if handle_single_raw_in_process(state, item.get().as_bytes(), &mut out).await {
                count += 1;
            } else {
                out.truncate(before);
            }
        }
        if count == 0 {
            return None;
        }
        out.push(b']');
        return Some(Bytes::from(out));
    }

    let mut out = Vec::with_capacity(256);
    if handle_single_raw_in_process(state, trimmed, &mut out).await {
        Some(Bytes::from(out))
    } else {
        None
    }
}

fn parse_error_bytes(msg: &str) -> Bytes {
    let mut out = Vec::with_capacity(msg.len() + 96);
    out.extend_from_slice(br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error: "#);
    let _ = JsonEscapedWriter(&mut out).write_all(msg.as_bytes());
    out.extend_from_slice(br#""}}"#);
    Bytes::from(out)
}

#[inline]
fn trim_ascii_start(mut b: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = b.split_first() {
        if first.is_ascii_whitespace() {
            b = rest;
        } else {
            break;
        }
    }
    b
}

/// Returns `true` if a response was written into `out`, or `false` for JSON-RPC notifications.
async fn handle_single_raw_in_process(
    state: &Arc<DaemonState>,
    raw_bytes: &[u8],
    out: &mut Vec<u8>,
) -> bool {
    let req: BorrowedRpcReq<'_> = match serde_json::from_slice(raw_bytes) {
        Ok(r) => r,
        Err(e) => {
            out.extend_from_slice(&parse_error_bytes(&e.to_string()));
            return true;
        }
    };

    let Some(id_raw) = req.id.map(|r| r.get()) else {
        return false; // JSON-RPC notification
    };

    match req.method {
        "initialize" => {
            write_initialize_bytes(out, id_raw);
            true
        }
        "ping" => {
            write_ping_bytes(out, id_raw);
            true
        }
        "tools/list" => {
            write_tools_list_bytes(out, id_raw);
            true
        }
        "resources/list" => {
            write_resources_list_bytes(out, id_raw);
            true
        }
        "resources/read" => {
            write_resources_read_bytes(out, id_raw, req.params);
            true
        }
        "tools/call" => {
            let Some(params_raw) = req.params else {
                write_tool_err(out, id_raw, "missing params");
                return true;
            };
            let call: BorrowedToolCallParams<'_> = match serde_json::from_str(params_raw.get()) {
                Ok(c) => c,
                Err(e) => {
                    write_tool_err(out, id_raw, &format!("invalid tool call params: {e}"));
                    return true;
                }
            };
            dispatch_tool_streaming(state, id_raw, call.name, call.arguments, out).await;
            true
        }
        other => {
            out.extend_from_slice(br#"{"jsonrpc":"2.0","id":"#);
            out.extend_from_slice(id_raw.as_bytes());
            out.extend_from_slice(br#","error":{"code":-32601,"message":"unknown method: "#);
            let _ = JsonEscapedWriter(out).write_all(other.as_bytes());
            out.extend_from_slice(br#""}}"#);
            true
        }
    }
}

/// Dispatch MCP tool directly against in-memory `Arc<DaemonState>`, streaming the JSON payload
/// straight into `out` via `JsonEscapedWriter` (1 allocation, 1 pass, zero intermediate strings!).
async fn dispatch_tool_streaming(
    state: &Arc<DaemonState>,
    id_raw: &str,
    name: &str,
    args_raw: Option<&RawValue>,
    out: &mut Vec<u8>,
) {
    // Ultra-fast hot-path tools (avoid Value DOM parsing completely!)
    if name == "wt_status" {
        out.reserve(16_384);
        let rollback = out.len();
        begin_tool_ok(out, id_raw);
        if let Err(e) = state.write_status_json(JsonEscapedWriter(out)).await {
            out.truncate(rollback);
            write_tool_err(out, id_raw, &e.to_string());
        } else {
            end_tool_ok(out);
        }
        return;
    }

    if name == "wt_worktree_info" {
        let cwd = args_raw
            .and_then(|r| serde_json::from_str::<BorrowedWorktreeInfoArgs<'_>>(r.get()).ok())
            .and_then(|a| a.cwd.map(PathBuf::from))
            .or_else(|| std::env::current_dir().ok());
        let Some(cwd) = cwd else {
            write_tool_err(out, id_raw, "cannot resolve cwd");
            return;
        };

        let git = detect_git_context(&cwd);
        let canon_cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.clone());
        let stop_at = git.as_ref().map(|g| g.toplevel.as_path());
        let cfg = WtHostConfig::discover_bounded(&canon_cwd, stop_at);
        let live_route = match &git {
            Some(g) => match state.get_worktree(&g.worktree).await {
                Some(entry) => Some(state.snapshot_entry(&entry).await),
                None => None,
            },
            None => None,
        };

        let payload = json!({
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

        out.reserve(512);
        begin_tool_ok(out, id_raw);
        let _ = serde_json::to_writer(JsonEscapedWriter(out), &payload);
        end_tool_ok(out);
        return;
    }

    // Mutation/control tools (parse arguments once)
    let args: Value = match args_raw {
        Some(r) => match serde_json::from_str(r.get()) {
            Ok(v) => v,
            Err(e) => {
                write_tool_err(out, id_raw, &format!("invalid arguments: {e}"));
                return;
            }
        },
        None => json!({}),
    };

    let final_res: Result<Value, String> = match name {
        "wt_register" => match serde_json::from_value::<RegisterWorktreeRequest>(args) {
            Ok(req) => state
                .register_worktree(req)
                .await
                .and_then(|s| serde_json::to_value(s).map_err(|e| e.to_string())),
            Err(e) => Err(format!("invalid register args: {e}")),
        },
        "wt_remove" => match req_str(&args, "worktree") {
            Ok(wt) => Ok(json!({ "removed": state.remove_worktree(wt).await })),
            Err(e) => Err(e),
        },
        "wt_wait_ready" => match req_str(&args, "worktree") {
            Ok(wt) => {
                let path = args.get("path").and_then(|v| v.as_str()).map(|s| s.to_string());
                let expected_status = args
                    .get("expected_status")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as u16);
                let timeout_ms = args
                    .get("timeout_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(30_000);
                let wake = args.get("wake").and_then(|v| v.as_bool()).unwrap_or(true);
                let res = state
                    .wait_ready(WaitReadyOptions {
                        worktree: wt.to_string(),
                        path,
                        expected_status,
                        timeout_ms,
                        wake,
                    })
                    .await;
                serde_json::to_value(res).map_err(|e| e.to_string())
            }
            Err(e) => Err(e),
        },
        "wt_wake" => match req_str(&args, "worktree") {
            Ok(wt) => match state.get_worktree(wt).await {
                Some(entry) => match state.ensure_awake(&entry).await {
                    Ok(()) => serde_json::to_value(state.snapshot_entry(&entry).await)
                        .map_err(|e| e.to_string()),
                    Err(e) => Err(e),
                },
                None => Err(format!("worktree '{wt}' not found")),
            },
            Err(e) => Err(e),
        },
        "wt_sleep" => match req_str(&args, "worktree") {
            Ok(wt) => match state.get_worktree(wt).await {
                Some(entry) => {
                    let slept = state.stop_entry(&entry).await;
                    let snap = state.snapshot_entry(&entry).await;
                    Ok(json!({ "slept": slept, "worktree": snap }))
                }
                None => Err(format!("worktree '{wt}' not found")),
            },
            Err(e) => Err(e),
        },
        "wt_logs" => match req_str(&args, "worktree") {
            Ok(wt) => match state.get_worktree(wt).await {
                Some(entry) => {
                    let lines: Vec<String> = entry.logs.lock().await.iter().cloned().collect();
                    Ok(json!({ "worktree": entry.name, "lines": lines }))
                }
                None => Err(format!("worktree '{wt}' not found")),
            },
            Err(e) => Err(e),
        },
        "wt_cookie_group" => match req_str(&args, "name") {
            Ok(group_name) => match args.get("members").and_then(|v| v.as_array()) {
                Some(arr) => {
                    let members: Vec<String> = arr
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect();
                    let filter = parse_filter(&args);
                    let mut g = state.cookie_graph.write().await;
                    g.upsert_group(group_name.to_string(), members, filter);
                    let snap = g.snapshot();
                    drop(g);
                    state.mark_persist_dirty();
                    serde_json::to_value(snap).map_err(|e| e.to_string())
                }
                None => Err("missing required array 'members'".to_string()),
            },
            Err(e) => Err(e),
        },
        "wt_cookie_link" => match (req_str(&args, "from"), req_str(&args, "to")) {
            (Ok(from), Ok(to)) => {
                let bidirectional = args
                    .get("bidirectional")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let transitive = args.get("transitive").and_then(|v| v.as_bool());
                let filter = parse_filter(&args);
                let mut g = state.cookie_graph.write().await;
                g.add_link(from.to_string(), to.to_string(), bidirectional, transitive, filter);
                let snap = g.snapshot();
                drop(g);
                state.mark_persist_dirty();
                serde_json::to_value(snap).map_err(|e| e.to_string())
            }
            (Err(e), _) | (_, Err(e)) => Err(e),
        },
        "wt_cookie_isolate" => {
            if let Some(wt) = args.get("clear_worktree").and_then(|v| v.as_str()) {
                state.clear_worktree_jar(wt).await;
                Ok(json!({ "cleared": wt }))
            } else {
                let mut g = state.cookie_graph.write().await;
                g.set_isolated();
                let snap = g.snapshot();
                drop(g);
                state.mark_persist_dirty();
                serde_json::to_value(snap).map_err(|e| e.to_string())
            }
        }
        _ => Err(format!("unknown tool: {name}")),
    };

    match final_res {
        Ok(val) => {
            begin_tool_ok(out, id_raw);
            let _ = serde_json::to_writer(JsonEscapedWriter(out), &val);
            end_tool_ok(out);
        }
        Err(err) => write_tool_err(out, id_raw, &err),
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

/// High-speed stdio MCP bridge for stdio-only clients.
/// - Zero-copy `RawValue` envelope parse, zero-IPC fast path for `initialize`/`ping`/`tools/list`.
/// - Single `write_all` syscall per reply (newline appended in buffer).
/// - Single persistent `TCP_NODELAY` keep-alive connection to the shared daemon `/mcp`.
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
    let mut out_buf: Vec<u8> = Vec::with_capacity(4096);

    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: BorrowedRpcReq<'_> = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                out_buf.clear();
                out_buf.extend_from_slice(&parse_error_bytes(&e.to_string()));
                out_buf.push(b'\n');
                stdout.write_all(&out_buf).await.map_err(|e| e.to_string())?;
                stdout.flush().await.map_err(|e| e.to_string())?;
                continue;
            }
        };

        let Some(id_raw) = req.id.map(|r| r.get()) else {
            continue;
        };

        // Local zero-IPC fast path (single write syscall!)
        match req.method {
            "initialize" => {
                out_buf.clear();
                write_initialize_bytes(&mut out_buf, id_raw);
                out_buf.push(b'\n');
                stdout.write_all(&out_buf).await.map_err(|e| e.to_string())?;
                stdout.flush().await.map_err(|e| e.to_string())?;
                continue;
            }
            "ping" => {
                out_buf.clear();
                write_ping_bytes(&mut out_buf, id_raw);
                out_buf.push(b'\n');
                stdout.write_all(&out_buf).await.map_err(|e| e.to_string())?;
                stdout.flush().await.map_err(|e| e.to_string())?;
                continue;
            }
            "tools/list" => {
                out_buf.clear();
                write_tools_list_bytes(&mut out_buf, id_raw);
                out_buf.push(b'\n');
                stdout.write_all(&out_buf).await.map_err(|e| e.to_string())?;
                stdout.flush().await.map_err(|e| e.to_string())?;
                continue;
            }
            "resources/list" => {
                out_buf.clear();
                write_resources_list_bytes(&mut out_buf, id_raw);
                out_buf.push(b'\n');
                stdout.write_all(&out_buf).await.map_err(|e| e.to_string())?;
                stdout.flush().await.map_err(|e| e.to_string())?;
                continue;
            }
            "resources/read" => {
                out_buf.clear();
                write_resources_read_bytes(&mut out_buf, id_raw, req.params);
                out_buf.push(b'\n');
                stdout.write_all(&out_buf).await.map_err(|e| e.to_string())?;
                stdout.flush().await.map_err(|e| e.to_string())?;
                continue;
            }
            _ => {}
        }

        let http_req = http::Request::builder()
            .method("POST")
            .uri(mcp_url.clone())
            .header("content-type", "application/json")
            .body(Full::new(Bytes::copy_from_slice(trimmed.as_bytes())))
            .map_err(|e| e.to_string())?;

        out_buf.clear();
        match client.request(http_req).await {
            Ok(resp) => {
                let bytes = resp
                    .into_body()
                    .collect()
                    .await
                    .map_err(|e| e.to_string())?
                    .to_bytes();
                let mut slice = bytes.as_ref();
                while slice.ends_with(b"\n") || slice.ends_with(b"\r") {
                    slice = &slice[..slice.len() - 1];
                }
                out_buf.extend_from_slice(slice);
            }
            Err(e) => {
                write_tool_err(
                    &mut out_buf,
                    id_raw,
                    &format!("wt-host daemon unreachable at {mcp_url}: {e}"),
                );
            }
        }
        out_buf.push(b'\n');
        stdout.write_all(&out_buf).await.map_err(|e| e.to_string())?;
        stdout.flush().await.map_err(|e| e.to_string())?;
    }

    Ok(())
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
            "name": "wt_wait_ready",
            "description": "Wait for a worktree route to be registered, accepting TCP connections, and optionally returning a healthy HTTP status (eliminates blind sleep loops).",
            "inputSchema": {
                "type": "object",
                "required": ["worktree"],
                "properties": {
                    "worktree": { "type": "string" },
                    "path": { "type": "string", "description": "Optional HTTP path to probe (e.g. \"/\" or \"/api/health\")" },
                    "expected_status": { "type": "integer", "description": "Optional exact HTTP status code required (defaults to any status < 500 when path is set)" },
                    "timeout_ms": { "type": "integer", "default": 30000 },
                    "wake": { "type": "boolean", "default": true, "description": "Automatically wake a sleeping managed worktree while waiting" }
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::WtHostConfig;

    #[tokio::test]
    async fn borrowed_status_json_matches_owned_snapshot_byte_for_byte() {
        let cfg = WtHostConfig {
            repo: "anara".into(),
            proxy_port: 3000,
            https_port: Some(3443),
            control_port: 47300,
            persist: false,
            ..Default::default()
        };
        let state = DaemonState::from_config(cfg, None).unwrap();
        state
            .register_worktree(RegisterWorktreeRequest {
                name: "wt-a".into(),
                repo: Some("anara".into()),
                cwd: Some("/tmp/wt-a".into()),
                command: vec!["pnpm".into(), "dev".into()],
                virtual_port: 3000,
                extra_virtual_ports: vec![42069],
                real_port: None,
                port_map: vec![],
                idle_timeout_secs: 300,
                spoof_localhost: Some(true),
                env: Default::default(),
                start_now: false,
            })
            .await
            .unwrap();
        {
            let mut g = state.cookie_graph.write().await;
            g.add_link("wt-a".into(), "wt-b".into(), true, Some(false), CookieFilter::default());
            g.ingest_set_cookie("wt-a", "session=\"quoted\\val\"; Path=/; HttpOnly", false);
        }

        let owned = serde_json::to_vec(&state.status_snapshot().await).unwrap();
        let mut borrowed = Vec::new();
        state.write_status_json(&mut borrowed).await.unwrap();
        assert_eq!(
            String::from_utf8(borrowed).unwrap(),
            String::from_utf8(owned).unwrap(),
            "borrowed status serializer must be byte-for-byte identical to owned StatusResponse"
        );
    }

    #[test]
    fn json_escaped_writer_matches_serde_json_string_escaping() {
        let ugly = "hello \"world\" \\ line1\nline2\r\ttab\x00\x07\x1f unicode: 日本語 🚀";
        let mut out = Vec::new();
        out.push(b'"');
        JsonEscapedWriter(&mut out).write_all(ugly.as_bytes()).unwrap();
        out.push(b'"');
        let roundtrip: String = serde_json::from_slice(&out).expect("valid escaped JSON string");
        assert_eq!(roundtrip, ugly);
    }
}
